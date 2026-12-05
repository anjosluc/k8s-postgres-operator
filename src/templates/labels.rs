//! The label set every child resource carries, plus ownerReferences.

use std::collections::BTreeMap;

use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use kube::core::Resource;

use crate::api::PostgresCluster;

/// Value of `app.kubernetes.io/name` for everything this operator creates.
pub const APP_NAME: &str = "postgres-operator";

/// Owning operator.
pub const LABEL_NAME: &str = "app.kubernetes.io/name";
/// Name of the owning `PostgresCluster`.
pub const LABEL_INSTANCE: &str = "app.kubernetes.io/instance";
/// Tool that manages the object, so hand edits are recognisable.
pub const LABEL_MANAGED_BY: &str = "app.kubernetes.io/managed-by";
/// Cluster selector key; stable enough for a StatefulSet selector.
pub const LABEL_CLUSTER: &str = "postgres.example.com/cluster";
/// Role label the reconciler patches onto pods; the primary Service selects on it.
pub const LABEL_ROLE: &str = "postgres.example.com/role";
/// Value of [`LABEL_ROLE`] on the primary pod.
pub const ROLE_PRIMARY: &str = "primary";
/// Value of [`LABEL_ROLE`] on every other pod.
pub const ROLE_REPLICA: &str = "replica";

/// Labels shared by all child resources of a cluster.
pub fn common_labels(cluster: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (LABEL_NAME.to_string(), APP_NAME.to_string()),
        (LABEL_INSTANCE.to_string(), cluster.to_string()),
        (LABEL_MANAGED_BY.to_string(), APP_NAME.to_string()),
        (LABEL_CLUSTER.to_string(), cluster.to_string()),
    ])
}

/// Common labels plus the pod role label.
pub fn labels_with_role(cluster: &str, role: &str) -> BTreeMap<String, String> {
    let mut labels = common_labels(cluster);
    labels.insert(LABEL_ROLE.to_string(), role.to_string());
    labels
}

/// Controller ownerReference pointing at a `PostgresCluster`.
///
/// The caller supplies the uid: builders run before the object is persisted,
/// and tests build owners that do not exist yet.
pub fn owner_reference(name: &str, uid: &str) -> OwnerReference {
    OwnerReference {
        api_version: format!(
            "{}/{}",
            PostgresCluster::group(&()),
            PostgresCluster::version(&())
        ),
        kind: PostgresCluster::kind(&()).into_owned(),
        name: name.to_string(),
        uid: uid.to_string(),
        controller: Some(true),
        block_owner_deletion: Some(true),
    }
}

/// OwnerReferences for a child resource: empty unless the cluster has a uid,
/// which is the case for anything read back from the API server.
pub fn owner_references(cluster: &PostgresCluster) -> Vec<OwnerReference> {
    match (
        cluster.metadata.name.as_deref(),
        cluster.metadata.uid.as_deref(),
    ) {
        (Some(name), Some(uid)) => vec![owner_reference(name, uid)],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_labels_are_the_design_set() {
        assert_eq!(
            common_labels("orders"),
            BTreeMap::from([
                (
                    "app.kubernetes.io/name".to_string(),
                    "postgres-operator".to_string()
                ),
                (
                    "app.kubernetes.io/instance".to_string(),
                    "orders".to_string()
                ),
                (
                    "app.kubernetes.io/managed-by".to_string(),
                    "postgres-operator".to_string()
                ),
                (
                    "postgres.example.com/cluster".to_string(),
                    "orders".to_string()
                ),
            ])
        );
    }

    #[test]
    fn role_label_extends_the_common_set() {
        assert_eq!(
            labels_with_role("orders", ROLE_PRIMARY),
            BTreeMap::from([
                (
                    "app.kubernetes.io/name".to_string(),
                    "postgres-operator".to_string()
                ),
                (
                    "app.kubernetes.io/instance".to_string(),
                    "orders".to_string()
                ),
                (
                    "app.kubernetes.io/managed-by".to_string(),
                    "postgres-operator".to_string()
                ),
                (
                    "postgres.example.com/cluster".to_string(),
                    "orders".to_string()
                ),
                (
                    "postgres.example.com/role".to_string(),
                    "primary".to_string()
                ),
            ])
        );
    }

    #[test]
    fn owner_reference_points_at_the_cluster() {
        assert_eq!(
            owner_reference("orders", "9b1deb4d-3b77-4ade-9dbe-0b37c1629999"),
            OwnerReference {
                api_version: "postgres.example.com/v1alpha1".to_string(),
                kind: "PostgresCluster".to_string(),
                name: "orders".to_string(),
                uid: "9b1deb4d-3b77-4ade-9dbe-0b37c1629999".to_string(),
                controller: Some(true),
                block_owner_deletion: Some(true),
            }
        );
    }

    #[test]
    fn owner_references_need_a_uid_to_be_emitted() {
        let cluster = crate::fixtures::cluster();
        assert_eq!(
            owner_references(&cluster),
            vec![owner_reference(
                "orders",
                "9b1deb4d-3b77-4ade-9dbe-0b37c1629999"
            )]
        );

        let mut unpublished = crate::fixtures::cluster();
        unpublished.metadata.uid = None;
        assert!(owner_references(&unpublished).is_empty());
    }
}
