//! The reconciler: converges every child of a `PostgresCluster`, then
//! reports the observed state on the status subresource.
//!
//! Error taxonomy: anything that could succeed on a retry (an API blip) is
//! an [`Error`] and reaches [`error_policy`]. Expected terminal outcomes —
//! an invalid spec, a storage resize against an existing StatefulSet — are
//! written to the Ready condition and reconciled as `Ok`.

use std::{fmt::Debug, sync::Arc, time::Duration};

use futures::StreamExt;
use jiff::Timestamp;
use k8s_openapi::{
    api::{
        apps::v1::StatefulSet,
        core::v1::{ConfigMap, Pod, Secret, Service},
    },
    apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition,
    apimachinery::pkg::apis::meta::v1::{Condition, Time},
};
use kube::{
    api::{Api, DeleteParams, Patch, PatchParams, PostParams},
    core::CustomResourceExt,
    runtime::{controller::Action, watcher::Config as WatcherConfig, Controller},
    Client, Resource, ResourceExt,
};
use postgres_operator::api::{
    validate_cluster_name, PostgresCluster, PostgresClusterSpec, PostgresClusterStatus,
};
use postgres_operator::templates::{self, labels, secrets::generate_password};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::json;
use thiserror::Error;
use tracing::{debug, error, info, instrument, warn};

/// Server-side-apply field manager; renaming it hands ownership of every
/// applied field to a new manager.
pub const FIELD_MANAGER: &str = "postgres-operator";

/// kube 5 ships no default_backoff helper; transient failures retry on this
/// fixed timer through [`error_policy`].
const ERROR_REQUEUE: Duration = Duration::from_secs(30);

/// Resync fallback for missed events (the kube-rs recommended hourly safety).
const FALLBACK_REQUEUE: Duration = Duration::from_secs(3600);

const READY_CONDITION: &str = "Ready";

/// Explains the only drift the operator cannot correct; verbatim in the
/// Ready condition.
pub const STORAGE_IMMUTABLE_HINT: &str =
    "spec.storage cannot be changed on an existing StatefulSet (volumeClaimTemplates are \
     immutable): delete and recreate the cluster to resize";

/// Errors worth a backoff retry. Everything expected is a status condition.
#[derive(Debug, Error)]
pub enum Error {
    #[error("kubernetes api: {0}")]
    Kube(#[from] kube::Error),
}

/// Shared reconciler state handed to every call by the controller.
pub struct Context {
    pub client: Client,
}

/// Ready-condition reasons the operator sets without erroring out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureReason {
    /// `spec.validate()` rejected the cluster; no children were touched.
    InvalidSpec,
    /// The spec's storage differs from the StatefulSet's immutable claims.
    StorageImmutable,
}

impl FailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidSpec => "InvalidSpec",
            Self::StorageImmutable => "StorageImmutable",
        }
    }
}

pub struct Failure {
    pub reason: FailureReason,
    pub message: String,
}

/// The GET-before-create rule for credential Secrets: an existing Secret
/// keeps its generated password forever.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SecretDecision {
    Keep,
    Create,
}

fn secret_decision(existing: Option<&Secret>) -> SecretDecision {
    if existing.is_some() {
        SecretDecision::Keep
    } else {
        SecretDecision::Create
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServiceKind {
    Headless,
    Primary,
    Metrics,
}

/// The metrics Service exists iff `spec.metrics.enabled`; the headless and
/// primary Services always do.
fn desired_services(metrics_enabled: bool) -> Vec<ServiceKind> {
    let mut kinds = vec![ServiceKind::Headless, ServiceKind::Primary];
    if metrics_enabled {
        kinds.push(ServiceKind::Metrics);
    }
    kinds
}

/// Maps the API server's rejection of a `volumeClaimTemplates` change onto
/// [`FailureReason::StorageImmutable`]; any other apply failure retries.
///
/// 422 alone is too broad — a webhook rejection or an admission timeout also
/// carries the field name — so it must also state the immutability. A 403
/// from the API server is not a validation verdict, so it only needs the
/// field name.
fn is_storage_immutable(err: &kube::Error) -> bool {
    matches!(err, kube::Error::Api(status)
        if (status.code == 403 && status.message.contains("volumeClaimTemplates"))
            || (status.code == 422
                && status.message.contains("volumeClaimTemplates")
                && status.message.contains("immutable")))
}

/// kube 5.2 moved these predicates onto `kube_core::Status`.
fn is_not_found(err: &kube::Error) -> bool {
    matches!(err, kube::Error::Api(status) if status.is_not_found())
}

fn is_already_exists(err: &kube::Error) -> bool {
    matches!(err, kube::Error::Api(status) if status.is_already_exists())
}

/// Status per DESIGN: primary fixed at ordinal 0, Ready true iff every
/// replica is ready, failures reported verbatim.
///
/// `last_transition_time` is kept while status/reason/message are unchanged:
/// a fresh timestamp every pass would bump resourceVersion on every SSA
/// write and re-trigger this controller forever.
fn compute_status(
    name: &str,
    spec: &PostgresClusterSpec,
    observed_ready: Option<u32>,
    failure: Option<&Failure>,
    previous: &[Condition],
    generation: Option<i64>,
    now: Timestamp,
) -> PostgresClusterStatus {
    let (status, reason, message) = match failure {
        Some(failure) => ("False", failure.reason.as_str(), failure.message.clone()),
        None => {
            let ready = observed_ready.unwrap_or(0);
            let message = format!("{}/{} replicas ready", ready, spec.replicas);
            if ready == spec.replicas {
                ("True", "ClusterReady", message)
            } else {
                ("False", "ClusterDegraded", message)
            }
        }
    };
    let last_transition_time = previous
        .iter()
        .find(|condition| {
            condition.type_ == READY_CONDITION
                && condition.status == status
                && condition.reason == reason
                && condition.message == message
        })
        .map(|condition| condition.last_transition_time.clone())
        .unwrap_or_else(|| Time(now));
    PostgresClusterStatus {
        current_primary: Some(templates::primary_pod_name(name)),
        ready_replicas: observed_ready,
        conditions: vec![Condition {
            type_: READY_CONDITION.to_string(),
            status: status.to_string(),
            reason: reason.to_string(),
            message,
            last_transition_time,
            observed_generation: generation,
        }],
    }
}

fn ready_replicas(set: &StatefulSet) -> Option<u32> {
    set.status
        .as_ref()
        .and_then(|status| status.ready_replicas)
        .map(|ready| ready.max(0) as u32)
}

/// SSA with the operator's field manager: idempotent and drift-correcting.
async fn apply<K>(api: &Api<K>, name: &str, desired: &K) -> Result<K, kube::Error>
where
    K: Clone + DeserializeOwned + Debug + Serialize,
{
    api.patch(
        name,
        &PatchParams::apply(FIELD_MANAGER),
        &Patch::Apply(desired),
    )
    .await
}

fn merge_params() -> PatchParams {
    PatchParams {
        field_manager: Some(FIELD_MANAGER.to_string()),
        ..Default::default()
    }
}

#[instrument(skip(ctx), fields(name = %obj.name_unchecked(), namespace = %obj.namespace().unwrap_or_default()))]
pub async fn reconcile(obj: Arc<PostgresCluster>, ctx: Arc<Context>) -> Result<Action, Error> {
    let started = std::time::Instant::now();
    let outcome = reconcile_inner(&obj, &ctx.client).await;
    let result: &'static str = if outcome.is_ok() { "ok" } else { "error" };
    metrics::counter!("pgc_reconcile_requests_total", "result" => result).increment(1);
    metrics::histogram!("pgc_reconcile_duration_seconds").record(started.elapsed().as_secs_f64());
    outcome
}

async fn reconcile_inner(obj: &PostgresCluster, client: &Client) -> Result<Action, Error> {
    let namespace = obj.namespace().unwrap_or_default();

    let mut failure: Option<Failure> = None;
    let mut observed_ready: Option<u32> = None;

    let check = validate_cluster_name(&obj.name_unchecked()).and_then(|()| obj.spec.validate());
    if let Err(message) = check {
        warn!(%message, "spec rejected; no children were created");
        failure = Some(Failure {
            reason: FailureReason::InvalidSpec,
            message,
        });
    } else {
        ensure_secrets(obj, client, &namespace).await?;

        let config_maps: Api<ConfigMap> = Api::namespaced(client.clone(), &namespace);
        let config_map = templates::configmap::config_map(obj);
        apply(&config_maps, &config_map.name_unchecked(), &config_map).await?;

        let stateful_sets: Api<StatefulSet> = Api::namespaced(client.clone(), &namespace);
        let stateful_set = templates::statefulset::stateful_set(obj);
        let sts_name = stateful_set.name_unchecked();
        match apply(&stateful_sets, &sts_name, &stateful_set).await {
            Ok(applied) => observed_ready = ready_replicas(&applied),
            Err(err) if is_storage_immutable(&err) => {
                warn!(error = %err, "volumeClaimTemplates changed; resize needs delete+recreate");
                failure = Some(Failure {
                    reason: FailureReason::StorageImmutable,
                    message: format!("{STORAGE_IMMUTABLE_HINT} ({err})"),
                });
                // Report the live replica count even though the update stuck.
                observed_ready = stateful_sets
                    .get_opt(&sts_name)
                    .await?
                    .and_then(|set| ready_replicas(&set));
            }
            Err(err) => return Err(err.into()),
        }

        if failure.is_none() {
            ensure_services(obj, client, &namespace).await?;
            ensure_pod_roles(obj, client, &namespace).await?;
        }
    }

    write_status(obj, client, &namespace, observed_ready, failure.as_ref()).await?;
    Ok(Action::requeue(FALLBACK_REQUEUE))
}

async fn ensure_secrets(
    cluster: &PostgresCluster,
    client: &Client,
    namespace: &str,
) -> Result<(), Error> {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let name = cluster.name_unchecked();
    ensure_secret(
        &secrets,
        &templates::superuser_secret_name(&name),
        |password| templates::secrets::superuser_secret(cluster, password),
    )
    .await?;
    ensure_secret(
        &secrets,
        &templates::replication_secret_name(&name),
        |password| templates::secrets::replication_secret(cluster, password),
    )
    .await?;
    for user in &cluster.spec.bootstrap.users {
        ensure_secret(
            &secrets,
            &templates::user_secret_name(&name, &user.name),
            |password| templates::secrets::user_secret(cluster, user, password),
        )
        .await?;
    }
    Ok(())
}

/// GET, then create only when absent. Deliberately not SSA: an apply would
/// overwrite the password stored on the first create.
async fn ensure_secret(
    secrets: &Api<Secret>,
    name: &str,
    build: impl FnOnce(&str) -> Secret,
) -> Result<(), Error> {
    match secret_decision(secrets.get_opt(name).await?.as_ref()) {
        SecretDecision::Keep => Ok(()),
        SecretDecision::Create => {
            let secret = build(&generate_password());
            match secrets.create(&PostParams::default(), &secret).await {
                Ok(_) => {
                    info!(secret = name, "generated credentials");
                    Ok(())
                }
                // Lost the race with a parallel writer; their password wins.
                Err(err) if is_already_exists(&err) => Ok(()),
                Err(err) => Err(err.into()),
            }
        }
    }
}

async fn ensure_services(
    cluster: &PostgresCluster,
    client: &Client,
    namespace: &str,
) -> Result<(), Error> {
    let services: Api<Service> = Api::namespaced(client.clone(), namespace);
    for kind in desired_services(cluster.spec.metrics.enabled) {
        let service = match kind {
            ServiceKind::Headless => templates::services::headless_service(cluster),
            ServiceKind::Primary => templates::services::primary_service(cluster),
            ServiceKind::Metrics => templates::services::metrics_service(cluster),
        };
        apply(&services, &service.name_unchecked(), &service).await?;
    }
    if !cluster.spec.metrics.enabled {
        // SSA never retires: delete a metrics Service left by an enabled spec.
        let name = templates::metrics_service_name(&cluster.name_unchecked());
        services.delete_opt(&name, &DeleteParams::default()).await?;
    }
    Ok(())
}

/// The primary Service selects on the role label; v1 fixes the primary at
/// ordinal 0, so the mapping is static per reconcile.
async fn ensure_pod_roles(
    cluster: &PostgresCluster,
    client: &Client,
    namespace: &str,
) -> Result<(), Error> {
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let name = cluster.name_unchecked();
    for ordinal in 0..cluster.spec.replicas {
        let role = if ordinal == 0 {
            labels::ROLE_PRIMARY
        } else {
            labels::ROLE_REPLICA
        };
        let patch = json!({ "metadata": { "labels": { labels::LABEL_ROLE: role } } });
        match pods
            .patch(
                &format!("{name}-{ordinal}"),
                &merge_params(),
                &Patch::Merge(&patch),
            )
            .await
        {
            Ok(_) => {}
            // The StatefulSet has not created the pod yet; its watch retriggers.
            Err(err) if is_not_found(&err) => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

async fn write_status(
    cluster: &PostgresCluster,
    client: &Client,
    namespace: &str,
    observed_ready: Option<u32>,
    failure: Option<&Failure>,
) -> Result<(), Error> {
    let name = cluster.name_unchecked();
    let previous = cluster
        .status
        .as_ref()
        .map(|status| status.conditions.as_slice())
        .unwrap_or_default();
    let status = compute_status(
        &name,
        &cluster.spec,
        observed_ready,
        failure,
        previous,
        cluster.metadata.generation,
        Timestamp::now(),
    );
    let payload = json!({
        "apiVersion": format!(
            "{}/{}",
            PostgresCluster::group(&()),
            PostgresCluster::version(&())
        ),
        "kind": PostgresCluster::kind(&()),
        "metadata": { "name": name },
        "status": status,
    });
    let clusters: Api<PostgresCluster> = Api::namespaced(client.clone(), namespace);
    match clusters
        .patch_status(
            &name,
            &PatchParams::apply(FIELD_MANAGER),
            &Patch::Apply(&payload),
        )
        .await
    {
        Ok(_) => Ok(()),
        // Deleted mid-reconcile; ownerReference GC owns the children now.
        Err(err) if is_not_found(&err) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Startup probe: without the CRD the watch backs off silently forever.
pub async fn crd_is_installed(client: &Client) -> Result<bool, kube::Error> {
    let crds: Api<CustomResourceDefinition> = Api::all(client.clone());
    Ok(crds.get_opt(PostgresCluster::crd_name()).await?.is_some())
}

/// Runs the controller over all namespaces until a shutdown signal arrives.
pub async fn run(client: Client) {
    let context = Arc::new(Context {
        client: client.clone(),
    });
    Controller::new(
        Api::<PostgresCluster>::all(client.clone()),
        WatcherConfig::default(),
    )
    .owns(Api::<Secret>::all(client.clone()), WatcherConfig::default())
    .owns(
        Api::<ConfigMap>::all(client.clone()),
        WatcherConfig::default(),
    )
    .owns(
        Api::<StatefulSet>::all(client.clone()),
        WatcherConfig::default(),
    )
    .owns(
        Api::<Service>::all(client.clone()),
        WatcherConfig::default(),
    )
    .shutdown_on_signal()
    .run(reconcile, error_policy, context)
    .for_each(|result| async move {
        match result {
            Ok((object, action)) => debug!(%object, ?action, "reconciled"),
            Err(err) => error!(%err, "controller stream error"),
        }
    })
    .await;
}

/// Log and requeue on the fixed stand-in for the removed default backoff.
fn error_policy(cluster: Arc<PostgresCluster>, err: &Error, _: Arc<Context>) -> Action {
    error!(cluster = %cluster.name_unchecked(), error = %err, "reconcile failed, requeueing");
    Action::requeue(ERROR_REQUEUE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kube::core::Status;

    fn condition(status: &str, reason: &str, message: &str, transitioned: Timestamp) -> Condition {
        Condition {
            type_: READY_CONDITION.to_string(),
            status: status.to_string(),
            reason: reason.to_string(),
            message: message.to_string(),
            last_transition_time: Time(transitioned),
            observed_generation: Some(4),
        }
    }

    fn spec(replicas: u32) -> PostgresClusterSpec {
        serde_json::from_str(&format!(r#"{{"replicas": {replicas}}}"#)).expect("spec parses")
    }

    fn ready_of(status: &PostgresClusterStatus) -> &Condition {
        assert_eq!(status.conditions.len(), 1);
        &status.conditions[0]
    }

    #[test]
    fn status_table_maps_replicas_to_the_ready_condition() {
        struct Case {
            name: &'static str,
            replicas: u32,
            observed: Option<u32>,
            failure: Option<Failure>,
            want_status: &'static str,
            want_reason: &'static str,
            want_message: &'static str,
        }

        let cases = [
            Case {
                name: "all replicas ready",
                replicas: 3,
                observed: Some(3),
                failure: None,
                want_status: "True",
                want_reason: "ClusterReady",
                want_message: "3/3 replicas ready",
            },
            Case {
                name: "one replica missing",
                replicas: 3,
                observed: Some(2),
                failure: None,
                want_status: "False",
                want_reason: "ClusterDegraded",
                want_message: "2/3 replicas ready",
            },
            Case {
                name: "statefulset not created yet",
                replicas: 2,
                observed: None,
                failure: None,
                want_status: "False",
                want_reason: "ClusterDegraded",
                want_message: "0/2 replicas ready",
            },
            Case {
                name: "single replica defaults",
                replicas: 1,
                observed: Some(1),
                failure: None,
                want_status: "True",
                want_reason: "ClusterReady",
                want_message: "1/1 replicas ready",
            },
            Case {
                name: "invalid spec wins over a ready statefulset",
                replicas: 1,
                observed: Some(1),
                failure: Some(Failure {
                    reason: FailureReason::InvalidSpec,
                    message: "spec.replicas must be at least 1".to_string(),
                }),
                want_status: "False",
                want_reason: "InvalidSpec",
                want_message: "spec.replicas must be at least 1",
            },
            Case {
                name: "storage resize reported verbatim",
                replicas: 3,
                observed: Some(3),
                failure: Some(Failure {
                    reason: FailureReason::StorageImmutable,
                    message: "resize requires delete+recreate".to_string(),
                }),
                want_status: "False",
                want_reason: "StorageImmutable",
                want_message: "resize requires delete+recreate",
            },
        ];

        for case in cases {
            let status = compute_status(
                "orders",
                &spec(case.replicas),
                case.observed,
                case.failure.as_ref(),
                &[],
                Some(4),
                Timestamp::UNIX_EPOCH,
            );
            let condition = ready_of(&status);
            assert_eq!(condition.status, case.want_status, "{}", case.name);
            assert_eq!(condition.reason, case.want_reason, "{}", case.name);
            assert_eq!(condition.message, case.want_message, "{}", case.name);
            assert_eq!(
                status.current_primary.as_deref(),
                Some("orders-0"),
                "{}",
                case.name
            );
            assert_eq!(status.ready_replicas, case.observed, "{}", case.name);
            assert_eq!(
                condition.observed_generation,
                Some(4),
                "{}: generation is stamped on the condition",
                case.name
            );
        }
    }

    #[test]
    fn unchanged_condition_keeps_its_transition_time() {
        let previous = [condition(
            "True",
            "ClusterReady",
            "3/3 replicas ready",
            Timestamp::UNIX_EPOCH,
        )];
        let status = compute_status(
            "orders",
            &spec(3),
            Some(3),
            None,
            &previous,
            Some(1),
            Timestamp::UNIX_EPOCH + jiff::SignedDuration::from_secs(60),
        );
        assert_eq!(
            ready_of(&status).last_transition_time,
            previous[0].last_transition_time,
            "identical condition must not bump the timestamp"
        );

        // A changed message is a transition and must take the new time.
        let status = compute_status(
            "orders",
            &spec(3),
            Some(2),
            None,
            &previous,
            Some(1),
            Timestamp::UNIX_EPOCH + jiff::SignedDuration::from_secs(60),
        );
        assert_ne!(
            ready_of(&status).last_transition_time,
            previous[0].last_transition_time
        );
    }

    #[test]
    fn secrets_are_created_only_when_absent() {
        let existing = Secret::default();
        assert_eq!(secret_decision(Some(&existing)), SecretDecision::Keep);
        assert_eq!(secret_decision(None), SecretDecision::Create);
    }

    #[test]
    fn metrics_service_follows_the_flag() {
        assert_eq!(
            desired_services(false),
            vec![ServiceKind::Headless, ServiceKind::Primary]
        );
        assert_eq!(
            desired_services(true),
            vec![
                ServiceKind::Headless,
                ServiceKind::Primary,
                ServiceKind::Metrics
            ]
        );
    }

    #[test]
    fn only_volumeclaimtemplate_rejections_map_to_storage_immutable() {
        let api_error = |code: u16, message: &str| {
            kube::Error::Api(Box::new(Status {
                code,
                message: message.to_string(),
                ..Default::default()
            }))
        };
        let cases: [(&str, kube::Error, bool); 8] = [
            (
                "422 naming an immutable volumeClaimTemplates field",
                api_error(
                    422,
                    r#"statefulset.apps "orders" is invalid: spec.volumeClaimTemplates[0].spec.resources.requests.storage: Invalid value: "20Gi": field is immutable"#,
                ),
                true,
            ),
            (
                "403 naming volumeClaimTemplates",
                api_error(403, "spec.volumeClaimTemplates: Forbidden"),
                true,
            ),
            (
                "422 naming volumeClaimTemplates without a verdict",
                api_error(
                    422,
                    "admission webhook denied the request: spec.volumeClaimTemplates must not use the default storage class",
                ),
                false,
            ),
            (
                "422 about another immutable field",
                api_error(
                    422,
                    "statefulset.apps \"orders\" is invalid: spec.selector: Invalid value: field is immutable",
                ),
                false,
            ),
            (
                "422 about another field",
                api_error(
                    422,
                    "statefulset.apps \"orders\" is invalid: spec.serviceName: Invalid value",
                ),
                false,
            ),
            (
                "404 missing statefulset",
                api_error(404, "statefulsets.apps \"orders\" not found"),
                false,
            ),
            (
                "409 conflict",
                api_error(409, "the object has been modified"),
                false,
            ),
            (
                "non-api error",
                kube::Error::SerdeError(serde_json::from_str::<bool>("not json").unwrap_err()),
                false,
            ),
        ];
        for (name, err, expected) in cases {
            assert_eq!(is_storage_immutable(&err), expected, "{name}");
        }
    }

    #[test]
    fn storage_immutable_hint_names_the_recovery() {
        assert!(STORAGE_IMMUTABLE_HINT.contains("delete and recreate"));
        assert!(STORAGE_IMMUTABLE_HINT.contains("volumeClaimTemplates"));
    }
}
