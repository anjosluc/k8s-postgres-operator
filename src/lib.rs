//! Library half of the postgres operator: the `PostgresCluster` v1alpha1 API,
//! the config renderers, and pure builders for every child resource.
//!
//! Nothing here talks to the API server: the builders in [`templates`] take the
//! cluster plus any generated passwords and return the object the reconciler
//! should apply, which keeps them testable without a cluster.

pub mod api;
pub mod pgconfig;
pub mod templates;

#[cfg(test)]
pub(crate) mod fixtures {
    use crate::api::{PostgresCluster, PostgresClusterSpec};

    /// Owner uid every fixture pretends to have been created with.
    pub(crate) const UID: &str = "9b1deb4d-3b77-4ade-9dbe-0b37c1629999";

    /// The design document's example, plus a readonly user, in namespace `shop`.
    pub(crate) fn cluster() -> PostgresCluster {
        published(
            serde_json::from_str::<PostgresClusterSpec>(
                r#"{
                    "replicas": 3,
                    "postgresVersion": "17",
                    "storage": { "size": "10Gi" },
                    "parameters": { "max_connections": "200" },
                    "bootstrap": {
                        "databases": [{ "name": "orders", "owner": "orders_app" }],
                        "users": [
                            {
                                "name": "orders_app",
                                "databases": ["orders"],
                                "privileges": "readwrite"
                            },
                            {
                                "name": "reporting",
                                "databases": ["orders"],
                                "privileges": "readonly"
                            }
                        ]
                    },
                    "metrics": { "enabled": true }
                }"#,
            )
            .expect("fixture spec"),
        )
    }

    /// Nothing optional set: one replica, defaults everywhere, no metrics, no
    /// bootstrap objects.
    pub(crate) fn minimal_cluster() -> PostgresCluster {
        published(serde_json::from_str::<PostgresClusterSpec>("{}").expect("empty spec parses"))
    }

    fn published(spec: PostgresClusterSpec) -> PostgresCluster {
        let mut cluster = PostgresCluster::new("orders", spec);
        cluster.metadata.namespace = Some("shop".to_string());
        cluster.metadata.uid = Some(UID.to_string());
        cluster
    }
}
