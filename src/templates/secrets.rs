//! Secret builders and password generation.

use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::Secret;
use rand::{distr::Alphanumeric, Rng};

use super::{
    child_metadata, owner_name, replication_secret_name, superuser_secret_name, user_secret_name,
};
use crate::api::{PostgresCluster, UserSpec};
use crate::pgconfig::POSTGRES_PORT;

/// Bootstrap superuser; created by `initdb` from `POSTGRES_PASSWORD`.
pub const SUPERUSER: &str = "postgres";

/// Streaming replication role, created by the bootstrap SQL.
pub const REPLICATION_USER: &str = "replication";

/// Secret key holding the password.
pub const PASSWORD_KEY: &str = "password";

/// Secret key holding the username.
pub const USERNAME_KEY: &str = "username";

const PASSWORD_LENGTH: usize = 32;

/// 32 alphanumeric characters: safe inside single-quoted SQL literals and in
/// every connection-string position, so nothing has to be escaped.
pub fn generate_password() -> String {
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(PASSWORD_LENGTH)
        .map(char::from)
        .collect()
}

/// Environment variable a user's password is exposed as in the init container.
/// User names are `[a-z_][a-z0-9_]*`, so uppercasing yields a valid var name.
pub fn password_env_name(user: &str) -> String {
    format!("{}_PASSWORD", user.to_uppercase())
}

/// The superuser credential. Create once: overwriting an existing one makes
/// the stored data unreachable.
pub fn superuser_secret(cluster: &PostgresCluster, password: &str) -> Secret {
    secret(
        cluster,
        &superuser_secret_name(owner_name(cluster)),
        BTreeMap::from([
            (USERNAME_KEY.to_string(), SUPERUSER.to_string()),
            (PASSWORD_KEY.to_string(), password.to_string()),
        ]),
    )
}

/// The credential replicas authenticate with for streaming replication.
pub fn replication_secret(cluster: &PostgresCluster, password: &str) -> Secret {
    secret(
        cluster,
        &replication_secret_name(owner_name(cluster)),
        BTreeMap::from([
            (USERNAME_KEY.to_string(), REPLICATION_USER.to_string()),
            (PASSWORD_KEY.to_string(), password.to_string()),
        ]),
    )
}

/// A bootstrap user's credential, with everything a client needs to connect.
/// The `database` key is the user's first database; omitted when it has none.
pub fn user_secret(cluster: &PostgresCluster, user: &UserSpec, password: &str) -> Secret {
    let mut data = BTreeMap::from([
        (USERNAME_KEY.to_string(), user.name.clone()),
        (PASSWORD_KEY.to_string(), password.to_string()),
        ("host".to_string(), owner_name(cluster).to_string()),
        ("port".to_string(), POSTGRES_PORT.to_string()),
    ]);
    if let Some(database) = user.databases.first() {
        data.insert("database".to_string(), database.clone());
    }
    secret(
        cluster,
        &user_secret_name(owner_name(cluster), &user.name),
        data,
    )
}

fn secret(cluster: &PostgresCluster, name: &str, data: BTreeMap<String, String>) -> Secret {
    Secret {
        metadata: child_metadata(cluster, name),
        type_: Some("Opaque".to_string()),
        string_data: Some(data),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::UserPrivileges;
    use crate::templates::labels::owner_reference;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    fn expected_metadata(name: &str) -> ObjectMeta {
        ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some("shop".to_string()),
            labels: Some(BTreeMap::from([
                (
                    "app.kubernetes.io/name".to_string(),
                    "postgres-operator".to_string(),
                ),
                (
                    "app.kubernetes.io/instance".to_string(),
                    "orders".to_string(),
                ),
                (
                    "app.kubernetes.io/managed-by".to_string(),
                    "postgres-operator".to_string(),
                ),
                (
                    "postgres.gympass.com/cluster".to_string(),
                    "orders".to_string(),
                ),
            ])),
            owner_references: Some(vec![owner_reference(
                "orders",
                "9b1deb4d-3b77-4ade-9dbe-0b37c1629999",
            )]),
            ..Default::default()
        }
    }

    #[test]
    fn superuser_secret_has_only_a_username_and_password() {
        let cluster = crate::fixtures::cluster();
        let secret = superuser_secret(&cluster, "s3cret");
        assert_eq!(secret.metadata, expected_metadata("orders-superuser"));
        assert_eq!(secret.type_.as_deref(), Some("Opaque"));
        assert_eq!(
            secret.string_data,
            Some(BTreeMap::from([
                ("username".to_string(), "postgres".to_string()),
                ("password".to_string(), "s3cret".to_string()),
            ]))
        );
        assert!(secret.data.is_none());
    }

    #[test]
    fn replication_secret_carries_the_replication_role() {
        let cluster = crate::fixtures::cluster();
        let secret = replication_secret(&cluster, "r3pl");
        assert_eq!(secret.metadata, expected_metadata("orders-replication"));
        assert_eq!(
            secret.string_data,
            Some(BTreeMap::from([
                ("username".to_string(), "replication".to_string()),
                ("password".to_string(), "r3pl".to_string()),
            ]))
        );
    }

    #[test]
    fn user_secret_is_a_complete_client_credential() {
        let cluster = crate::fixtures::cluster();
        let user = UserSpec {
            name: "orders_app".to_string(),
            databases: vec!["orders".to_string(), "archive".to_string()],
            privileges: UserPrivileges::ReadWrite,
        };
        let secret = user_secret(&cluster, &user, "app-pw");
        assert_eq!(secret.metadata, expected_metadata("orders-orders_app"));
        assert_eq!(
            secret.string_data,
            Some(BTreeMap::from([
                ("username".to_string(), "orders_app".to_string()),
                ("password".to_string(), "app-pw".to_string()),
                ("host".to_string(), "orders".to_string()),
                ("port".to_string(), "5432".to_string()),
                ("database".to_string(), "orders".to_string()),
            ]))
        );
    }

    #[test]
    fn user_secret_omits_the_database_when_the_user_has_none() {
        let cluster = crate::fixtures::cluster();
        let user = UserSpec {
            name: "reporting".to_string(),
            databases: Vec::new(),
            privileges: UserPrivileges::ReadOnly,
        };
        let secret = user_secret(&cluster, &user, "pw");
        let data = secret.string_data.expect("string data");
        assert!(!data.contains_key("database"), "{data:?}");
        assert_eq!(secret.metadata.name.as_deref(), Some("orders-reporting"));
    }

    #[test]
    fn password_env_names_are_valid_shell_variables() {
        assert_eq!(password_env_name("orders_app"), "ORDERS_APP_PASSWORD");
        assert_eq!(password_env_name("replication"), "REPLICATION_PASSWORD");
    }

    #[test]
    fn generated_passwords_are_32_alphanumeric_characters() {
        let first = generate_password();
        let second = generate_password();
        assert_eq!(first.len(), 32);
        assert!(first.chars().all(|c| c.is_ascii_alphanumeric()), "{first}");
        assert_ne!(first, second, "two draws must differ");
    }

    #[test]
    fn secrets_of_an_unpublished_cluster_have_no_owner_reference() {
        let mut cluster = crate::fixtures::cluster();
        cluster.metadata.uid = None;
        let secret = superuser_secret(&cluster, "pw");
        assert_eq!(secret.metadata.name.as_deref(), Some("orders-superuser"));
        assert!(secret.metadata.owner_references.is_none());
    }
}
