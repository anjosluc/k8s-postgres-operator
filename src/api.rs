//! `PostgresCluster` v1alpha1 API types and spec validation.

use std::collections::BTreeMap;

use k8s_openapi::{
    api::core::v1::ResourceRequirements,
    apimachinery::pkg::{api::resource::Quantity, apis::meta::v1::Condition},
};
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::pgconfig::OPERATOR_OWNED_KEYS;

/// Major versions this operator can run (no `pg_upgrade` in v1).
pub const SUPPORTED_POSTGRES_VERSIONS: [&str; 3] = ["16", "17", "18"];

/// Postgres identifier limit: 1 leading `[a-z_]` plus up to 62 `[a-z0-9_]`.
const MAX_IDENTIFIER_LEN: usize = 63;

/// A PostgreSQL cluster: one fixed primary (pod 0) plus streaming replicas.
#[derive(CustomResource, Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[kube(
    group = "postgres.gympass.com",
    version = "v1alpha1",
    kind = "PostgresCluster",
    plural = "postgresclusters",
    shortname = "pgc",
    namespaced,
    status = "PostgresClusterStatus"
)]
#[serde(rename_all = "camelCase")]
pub struct PostgresClusterSpec {
    /// Total pods: primary (ordinal 0) plus replicas.
    #[serde(default = "default_replicas")]
    pub replicas: u32,

    /// Major version, one of [`SUPPORTED_POSTGRES_VERSIONS`].
    #[serde(default = "default_postgres_version")]
    pub postgres_version: String,

    /// Full image override; defaults to `postgres:<postgresVersion>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,

    /// Per-pod storage.
    #[serde(default)]
    pub storage: StorageSpec,

    /// Resources for the postgres container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceRequirements>,

    /// Extra `postgresql.conf` settings. Values are written verbatim, so quote
    /// string settings yourself. Operator-owned keys are rejected.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parameters: BTreeMap<String, String>,

    /// Databases and users created on first primary boot only.
    #[serde(default)]
    pub bootstrap: BootstrapSpec,

    /// postgres_exporter sidecar and metrics Service.
    #[serde(default)]
    pub metrics: MetricsSpec,
}

/// Per-pod persistent storage.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StorageSpec {
    /// Size of each pod's PVC.
    #[serde(default = "default_storage_size")]
    pub size: Quantity,

    /// StorageClass; omitted means the cluster default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_class_name: Option<String>,
}

impl Default for StorageSpec {
    fn default() -> Self {
        Self {
            size: default_storage_size(),
            storage_class_name: None,
        }
    }
}

/// Bootstrap objects, applied only while PGDATA is empty.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BootstrapSpec {
    /// Databases to create.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<DatabaseSpec>,

    /// Login roles to create, each with a generated password.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub users: Vec<UserSpec>,
}

/// A database created by the bootstrap job.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseSpec {
    /// Database name.
    pub name: String,

    /// Owning role; must be one of `bootstrap.users`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// A login role created by the bootstrap job.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UserSpec {
    /// Role name.
    pub name: String,

    /// Databases this user is granted privileges on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<String>,

    /// Privilege set granted on those databases.
    pub privileges: UserPrivileges,
}

/// Grant template applied to a bootstrap user. The enum is the DESIGN's
/// `readonly | readwrite` rule: an unknown value is rejected by serde and by
/// the generated CRD enum, so `validate()` never sees one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum UserPrivileges {
    /// `pg_read_all_data` membership: reads every table and sequence.
    ReadOnly,
    /// Full rights on the `public` schema, existing and future objects.
    ReadWrite,
}

impl UserPrivileges {
    /// Canonical lowercase spelling, as it appears in the CR.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "readonly",
            Self::ReadWrite => "readwrite",
        }
    }
}

/// Whether the exporter sidecar and the metrics Service are rendered.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MetricsSpec {
    /// Enable the exporter.
    #[serde(default)]
    pub enabled: bool,
}

/// Observed cluster state, written by the reconciler.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PostgresClusterStatus {
    /// Name of the pod currently serving writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_primary: Option<String>,

    /// Ready replicas, taken from the StatefulSet status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_replicas: Option<u32>,

    /// Standard conditions; `Ready` is true iff `readyReplicas == spec.replicas`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
}

impl PostgresClusterSpec {
    /// Cross-field rules from the design spec. The message is user facing.
    pub fn validate(&self) -> Result<(), String> {
        if !SUPPORTED_POSTGRES_VERSIONS.contains(&self.postgres_version.as_str()) {
            return Err(format!(
                "spec.postgresVersion {:?} must be one of {}",
                self.postgres_version,
                SUPPORTED_POSTGRES_VERSIONS.join(", ")
            ));
        }

        for key in self.parameters.keys() {
            if OPERATOR_OWNED_KEYS.contains(&key.as_str()) {
                return Err(format!(
                    "spec.parameters may not override operator-owned key {key:?}"
                ));
            }
        }

        for db in &self.bootstrap.databases {
            validate_identifier("bootstrap.databases[].name", &db.name)?;
            if let Some(owner) = &db.owner {
                validate_identifier("bootstrap.databases[].owner", owner)?;
                if !self.bootstrap.users.iter().any(|u| u.name == *owner) {
                    return Err(format!(
                        "database {:?} owner {owner:?} is not declared in bootstrap.users",
                        db.name
                    ));
                }
            }
        }

        for user in &self.bootstrap.users {
            validate_identifier("bootstrap.users[].name", &user.name)?;
            for database in &user.databases {
                validate_identifier("bootstrap.users[].databases[]", database)?;
            }
        }

        Ok(())
    }
}

fn validate_identifier(field: &str, value: &str) -> Result<(), String> {
    let invalid = value.len() > MAX_IDENTIFIER_LEN
        || !value
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        || !value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if invalid {
        return Err(format!(
            "{field} {value:?} must match ^[a-z_][a-z0-9_]{{0,62}}$"
        ));
    }
    Ok(())
}

fn default_replicas() -> u32 {
    1
}

fn default_postgres_version() -> String {
    "17".to_string()
}

fn default_storage_size() -> Quantity {
    Quantity("10Gi".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec_from(json: &str) -> PostgresClusterSpec {
        serde_json::from_str(json).expect("spec json parses")
    }

    #[test]
    fn empty_spec_gets_design_defaults() {
        let spec = spec_from("{}");
        assert_eq!(spec.replicas, 1);
        assert_eq!(spec.postgres_version, "17");
        assert_eq!(spec.image, None);
        assert_eq!(spec.storage.size, Quantity("10Gi".to_string()));
        assert_eq!(spec.storage.storage_class_name, None);
        assert!(spec.resources.is_none());
        assert!(spec.parameters.is_empty());
        assert!(spec.bootstrap.databases.is_empty());
        assert!(spec.bootstrap.users.is_empty());
        assert!(!spec.metrics.enabled);
        assert_eq!(spec.validate(), Ok(()));
    }

    #[test]
    fn design_example_spec_round_trips() {
        let spec = spec_from(
            r#"{
                "replicas": 3,
                "postgresVersion": "17",
                "storage": { "size": "10Gi" },
                "parameters": { "max_connections": "200" },
                "bootstrap": {
                    "databases": [{ "name": "orders", "owner": "orders_app" }],
                    "users": [
                        { "name": "orders_app", "databases": ["orders"], "privileges": "readwrite" }
                    ]
                },
                "metrics": { "enabled": true }
            }"#,
        );
        assert_eq!(spec.replicas, 3);
        assert_eq!(
            spec.bootstrap.users[0].privileges,
            UserPrivileges::ReadWrite
        );
        assert_eq!(spec.bootstrap.users[0].privileges.as_str(), "readwrite");
        assert_eq!(spec.validate(), Ok(()));

        let json = serde_json::to_string(&spec).expect("spec serializes");
        let round_trip: PostgresClusterSpec =
            serde_json::from_str(&json).expect("serialized spec parses");
        assert_eq!(
            serde_json::to_string(&round_trip).expect("re-serializes"),
            json
        );
    }

    #[test]
    fn unknown_privilege_is_rejected_by_deserialization() {
        // The enum is stricter than validate(): an invalid value never reaches it.
        let err = serde_json::from_str::<PostgresClusterSpec>(
            r#"{"bootstrap":{"users":[{"name":"app","privileges":"superuser"}]}}"#,
        )
        .expect_err("privileges is closed");
        assert!(err
            .to_string()
            .contains("expected `readonly` or `readwrite`"));
    }

    #[test]
    fn validate_accepts_the_full_example() {
        let cluster = crate::fixtures::cluster();
        assert_eq!(cluster.spec.validate(), Ok(()));
    }

    #[test]
    fn validate_rejects_unsupported_version() {
        let mut spec = spec_from(r#"{"postgresVersion":"15"}"#);
        assert_eq!(
            spec.validate(),
            Err("spec.postgresVersion \"15\" must be one of 16, 17, 18".to_string())
        );
        spec.postgres_version = "18".to_string();
        assert_eq!(spec.validate(), Ok(()));
    }

    #[test]
    fn validate_rejects_operator_owned_parameters() {
        for key in OPERATOR_OWNED_KEYS {
            let spec = spec_from(&format!(r#"{{"parameters":{{"{key}":"1"}}}}"#));
            assert_eq!(
                spec.validate(),
                Err(format!(
                    "spec.parameters may not override operator-owned key {key:?}"
                )),
                "{key} must be protected"
            );
        }
        assert_eq!(
            spec_from(r#"{"parameters":{"work_mem":"64MB"}}"#).validate(),
            Ok(())
        );
    }

    #[test]
    fn validate_rejects_invalid_identifiers() {
        for name in [
            "Orders",
            "1orders",
            "orders-app",
            "orders app",
            "",
            &"a".repeat(64),
        ] {
            let spec = spec_from(&format!(
                r#"{{"bootstrap":{{"databases":[{{"name":"{name}"}}]}}}}"#
            ));
            assert!(
                spec.validate()
                    .unwrap_err()
                    .contains("must match ^[a-z_][a-z0-9_]{0,62}$"),
                "{name:?} must be rejected"
            );
        }

        let longest = "a".repeat(63);
        let spec = spec_from(&format!(
            r#"{{"bootstrap":{{"databases":[{{"name":"{longest}"}}]}}}}"#
        ));
        assert_eq!(spec.validate(), Ok(()), "63 chars is valid");

        let spec = spec_from(r#"{"bootstrap":{"users":[{"name":"App","privileges":"readonly"}]}}"#);
        assert!(spec.validate().is_err(), "user names use the same rule");
    }

    #[test]
    fn validate_requires_database_owner_to_be_a_declared_user() {
        let spec = spec_from(r#"{"bootstrap":{"databases":[{"name":"orders","owner":"ghost"}]}}"#);
        assert_eq!(
            spec.validate(),
            Err(
                "database \"orders\" owner \"ghost\" is not declared in bootstrap.users"
                    .to_string()
            )
        );

        let spec = spec_from(
            r#"{"bootstrap":{"databases":[{"name":"orders","owner":"app"}],
                "users":[{"name":"app","privileges":"readonly"}]}}"#,
        );
        assert_eq!(spec.validate(), Ok(()));

        let spec = spec_from(r#"{"bootstrap":{"databases":[{"name":"orders"}]}}"#);
        assert_eq!(spec.validate(), Ok(()), "owner is optional");
    }

    #[test]
    fn generated_crd_matches_the_design_contract() {
        use kube::core::CustomResourceExt;

        let crd = PostgresCluster::crd();
        assert_eq!(
            PostgresCluster::crd_name(),
            "postgresclusters.postgres.gympass.com"
        );
        assert_eq!(PostgresCluster::shortnames(), ["pgc"]);

        let spec = &crd.spec;
        assert_eq!(spec.group, "postgres.gympass.com");
        assert_eq!(spec.names.kind, "PostgresCluster");
        assert_eq!(spec.names.plural, "postgresclusters");
        assert_eq!(
            spec.names.short_names.as_deref(),
            Some(&["pgc".to_string()][..])
        );
        assert_eq!(spec.scope, "Namespaced");

        let version = &spec.versions[0];
        assert_eq!(version.name, "v1alpha1");
        assert!(version.served);
        assert!(version.storage);
        assert!(version.subresources.as_ref().unwrap().status.is_some());

        let schema =
            serde_json::to_value(version.schema.as_ref().unwrap()).expect("schema serializes");
        assert_eq!(
            schema["openAPIV3Schema"]["properties"]["spec"]["properties"]["metrics"]["properties"]
                ["enabled"]["type"],
            "boolean"
        );
        assert_eq!(
            schema["openAPIV3Schema"]["properties"]["spec"]["properties"]["bootstrap"]
                ["properties"]["users"]["items"]["properties"]["privileges"]["enum"],
            serde_json::json!(["readonly", "readwrite"])
        );
        assert_eq!(
            schema["openAPIV3Schema"]["properties"]["spec"]["properties"]["storage"]["properties"]
                ["size"]["x-kubernetes-int-or-string"],
            serde_json::json!(true),
            "Quantity keeps its k8s-openapi schema"
        );
    }
}
