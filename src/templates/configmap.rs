//! The ConfigMap holding the rendered config files.

use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::ConfigMap;

use super::{child_metadata, config_map_name, owner_name};
use crate::api::PostgresCluster;
use crate::pgconfig;

/// Key of the rendered `postgresql.conf`.
pub const POSTGRESQL_CONF_KEY: &str = "postgresql.conf";

/// Key of the rendered `pg_hba.conf`.
pub const PG_HBA_CONF_KEY: &str = "pg_hba.conf";

/// `<name>-config`, re-rendered on every reconcile so spec drift converges.
pub fn config_map(cluster: &PostgresCluster) -> ConfigMap {
    ConfigMap {
        metadata: child_metadata(cluster, &config_map_name(owner_name(cluster))),
        data: Some(BTreeMap::from([
            (
                POSTGRESQL_CONF_KEY.to_string(),
                pgconfig::postgresql_conf(&cluster.spec),
            ),
            (PG_HBA_CONF_KEY.to_string(), pgconfig::pg_hba_conf()),
        ])),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::labels::owner_reference;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    #[test]
    fn config_map_holds_both_renders() {
        let cluster = crate::fixtures::cluster();
        let map = config_map(&cluster);

        assert_eq!(
            map.metadata,
            ObjectMeta {
                name: Some("orders-config".to_string()),
                namespace: Some("shop".to_string()),
                labels: Some(BTreeMap::from([
                    (
                        "app.kubernetes.io/name".to_string(),
                        "postgres-operator".to_string(),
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
                        "postgres.gympass.com/cluster".to_string(),
                        "orders".to_string()
                    ),
                ])),
                owner_references: Some(vec![owner_reference(
                    "orders",
                    "9b1deb4d-3b77-4ade-9dbe-0b37c1629999",
                )]),
                ..Default::default()
            }
        );

        let data = map.data.expect("config keys");
        assert_eq!(
            data.keys().collect::<Vec<_>>(),
            vec![PG_HBA_CONF_KEY, POSTGRESQL_CONF_KEY]
        );
        assert_eq!(
            data[POSTGRESQL_CONF_KEY],
            pgconfig::postgresql_conf(&cluster.spec)
        );
        assert_eq!(data[PG_HBA_CONF_KEY], pgconfig::pg_hba_conf());
        assert!(data[POSTGRESQL_CONF_KEY].contains("max_connections = 200"));
    }
}
