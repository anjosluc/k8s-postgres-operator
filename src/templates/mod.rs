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

/// Name of a bootstrap user's Secret: `<name>-<user>` with `_` sanitized to
/// `-` (Kubernetes object names are DNS subdomains; PG identifiers allow `_`).
/// The sanitization is bijective: the PG identifier charset excludes `-`, and
/// the reserved-name rejection in [`crate::api::PostgresClusterSpec::validate`]
/// keeps sanitized names clear of the `-superuser` and `-replication` Secrets.
pub fn user_secret_name(name: &str, user: &str) -> String {
    format!("{name}-{}", user.replace('_', "-"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use kube::ResourceExt;

    /// DNS-1123 label: `^[a-z0-9]([-a-z0-9]*[a-z0-9])?$`, at most 63 chars.
    fn is_dns_label(name: &str) -> bool {
        let bytes = name.as_bytes();
        !bytes.is_empty()
            && bytes.len() <= 63
            && bytes
                .first()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && bytes
                .last()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    }

    /// DNS-1123 subdomain: dot-separated labels, at most 253 chars.
    fn is_dns_subdomain(name: &str) -> bool {
        !name.is_empty() && name.len() <= 253 && name.split('.').all(is_dns_label)
    }

    #[test]
    fn user_secret_names_replace_underscores_with_dashes() {
        assert_eq!(
            user_secret_name("single", "orders_app"),
            "single-orders-app"
        );
        assert_eq!(user_secret_name("single", "reporting"), "single-reporting");
    }

    #[test]
    fn every_generated_child_name_survives_name_validation() {
        // The fixture carries the user `orders_app`: no derived name may keep
        // an underscore, and none may exceed its DNS limit.
        let cluster = crate::fixtures::cluster();
        let name = owner_name(&cluster);

        let objects = vec![
            config_map_name(name),
            headless_service_name(name),
            primary_service_name(name),
            metrics_service_name(name),
            primary_pod_name(name),
            configmap::config_map(&cluster).name_unchecked(),
            services::headless_service(&cluster).name_unchecked(),
            services::primary_service(&cluster).name_unchecked(),
            services::metrics_service(&cluster).name_unchecked(),
            statefulset::stateful_set(&cluster).name_unchecked(),
        ];
        let mut secret_names = vec![
            superuser_secret_name(name),
            replication_secret_name(name),
            secrets::superuser_secret(&cluster, "pw").name_unchecked(),
            secrets::replication_secret(&cluster, "pw").name_unchecked(),
        ];
        for user in &cluster.spec.bootstrap.users {
            secret_names.push(user_secret_name(name, &user.name));
            secret_names.push(secrets::user_secret(&cluster, user, "pw").name_unchecked());
        }
        assert!(
            secret_names.contains(&"orders-orders-app".to_string()),
            "sanitization must reach the built Secret names: {secret_names:?}"
        );

        for object in &objects {
            assert!(is_dns_label(object), "{object} is not a valid DNS label");
        }
        for secret_name in &secret_names {
            assert!(
                is_dns_subdomain(secret_name),
                "{secret_name} is not a valid DNS subdomain"
            );
        }
    }
}
