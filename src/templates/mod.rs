//! Pure builders for the child resources: no client, no clock, no I/O.

pub mod configmap;
pub mod labels;
pub mod secrets;
pub mod services;
pub mod statefulset;

use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

use crate::api::PostgresCluster;

/// Port of the postgres_exporter sidecar.
pub const METRICS_PORT: i32 = 9187;

/// Name shared by the postgres container port and its Service ports.
pub const POSTGRES_PORT_NAME: &str = "postgres";

/// Name shared by the exporter container port and the metrics Service.
pub const METRICS_PORT_NAME: &str = "metrics";

/// The owning CR's name; empty for an object that was never persisted.
pub(crate) fn owner_name(cluster: &PostgresCluster) -> &str {
    cluster.metadata.name.as_deref().unwrap_or_default()
}

/// Metadata shared by every child: name, namespace, labels, ownerReferences.
pub(crate) fn child_metadata(cluster: &PostgresCluster, name: &str) -> ObjectMeta {
    let owners = labels::owner_references(cluster);
    ObjectMeta {
        name: Some(name.to_string()),
        namespace: cluster.metadata.namespace.clone(),
        labels: Some(labels::common_labels(owner_name(cluster))),
        owner_references: (!owners.is_empty()).then_some(owners),
        ..Default::default()
    }
}

/// Name of the superuser Secret.
pub fn superuser_secret_name(name: &str) -> String {
    format!("{name}-superuser")
}

/// Name of the replication Secret.
pub fn replication_secret_name(name: &str) -> String {
    format!("{name}-replication")
}

/// Name of a bootstrap user's Secret.
pub fn user_secret_name(name: &str, user: &str) -> String {
    format!("{name}-{user}")
}

/// Name of the ConfigMap holding `postgresql.conf` and `pg_hba.conf`.
pub fn config_map_name(name: &str) -> String {
    format!("{name}-config")
}

/// Name of the headless Service, which is also the StatefulSet's governing one.
pub fn headless_service_name(name: &str) -> String {
    format!("{name}-headless")
}

/// Name of the primary Service, which clients connect to.
pub fn primary_service_name(name: &str) -> String {
    name.to_string()
}

/// Name of the metrics Service.
pub fn metrics_service_name(name: &str) -> String {
    format!("{name}-metrics")
}

/// Name of the primary pod, which v1 fixes at ordinal 0.
pub fn primary_pod_name(name: &str) -> String {
    format!("{name}-0")
}

/// Hostname the replicas stream from: the primary pod through the headless
/// Service. Falls back to the namespace-relative name when the CR has none.
pub fn primary_host(name: &str, namespace: Option<&str>) -> String {
    match namespace {
        Some(namespace) => format!(
            "{}.{}.{}.svc",
            primary_pod_name(name),
            headless_service_name(name),
            namespace
        ),
        None => format!("{}.{}", primary_pod_name(name), headless_service_name(name)),
    }
}
