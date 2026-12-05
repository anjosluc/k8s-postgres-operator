//! Rendering of the config files the operator owns.

use std::collections::BTreeMap;

use crate::api::PostgresClusterSpec;

/// Directory the config volume is mounted on, inside the postgres container.
pub const CONFIG_DIR: &str = "/etc/postgres-operator";

/// The port pinned by [`OPERATOR_OWNED_KEYS`]; services and probes use it.
pub const POSTGRES_PORT: i32 = 5432;

/// Settings the operator owns. A spec may not override them ([`crate::api`]),
/// and the renderer drops them if one slipped through.
pub const OPERATOR_OWNED_KEYS: [&str; 6] = [
    "listen_addresses",
    "port",
    "hba_file",
    "wal_level",
    "max_wal_senders",
    "hot_standby",
];

const MANAGED_HEADER: &str = "# Managed by postgres-operator - regenerated from the spec.";

fn operator_settings() -> [(&'static str, String); OPERATOR_OWNED_KEYS.len()] {
    [
        ("listen_addresses", "'*'".to_string()),
        ("port", POSTGRES_PORT.to_string()),
        ("hba_file", format!("'{CONFIG_DIR}/pg_hba.conf'")),
        ("wal_level", "replica".to_string()),
        ("max_wal_senders", "10".to_string()),
        ("hot_standby", "on".to_string()),
    ]
}

/// `postgresql.conf`: operator-owned settings first, then `spec.parameters`.
pub fn postgresql_conf(spec: &PostgresClusterSpec) -> String {
    render_postgresql_conf(&spec.parameters)
}

fn render_postgresql_conf(parameters: &BTreeMap<String, String>) -> String {
    let mut conf = String::from(MANAGED_HEADER);
    conf.push('\n');
    for (key, value) in operator_settings() {
        conf.push_str(&format!("{key} = {value}\n"));
    }

    // BTreeMap order, so the render is byte-stable across reconciles.
    let mut user_section = String::new();
    for (key, value) in parameters {
        if OPERATOR_OWNED_KEYS.contains(&key.as_str()) {
            continue;
        }
        user_section.push_str(&format!("{key} = {value}\n"));
    }
    if !user_section.is_empty() {
        conf.push_str("\n# spec.parameters\n");
        conf.push_str(&user_section);
    }
    conf
}

/// `pg_hba.conf`. `local ... trust` is what lets the image's initdb.d phase
/// connect over the unix socket before any password exists.
pub fn pg_hba_conf() -> String {
    format!(
        "{MANAGED_HEADER}
local all all trust
host replication replication all scram-sha-256
host all all all scram-sha-256
"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parameters(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn postgresql_conf_has_operator_settings_then_parameters() {
        let conf = render_postgresql_conf(&parameters(&[
            ("work_mem", "64MB"),
            ("max_connections", "200"),
        ]));
        assert_eq!(
            conf,
            "# Managed by postgres-operator - regenerated from the spec.
listen_addresses = '*'
port = 5432
hba_file = '/etc/postgres-operator/pg_hba.conf'
wal_level = replica
max_wal_senders = 10
hot_standby = on

# spec.parameters
max_connections = 200
work_mem = 64MB
"
        );
    }

    #[test]
    fn postgresql_conf_without_parameters_has_no_user_section() {
        let conf = render_postgresql_conf(&parameters(&[]));
        assert_eq!(
            conf,
            "# Managed by postgres-operator - regenerated from the spec.
listen_addresses = '*'
port = 5432
hba_file = '/etc/postgres-operator/pg_hba.conf'
wal_level = replica
max_wal_senders = 10
hot_standby = on
"
        );
    }

    #[test]
    fn operator_owned_parameters_never_reach_the_render() {
        // validate() rejects these; the renderer is the second line of defence,
        // so an operator-owned key can only ever appear once, with its own value.
        let conf = render_postgresql_conf(&parameters(&[
            ("port", "9999"),
            ("wal_level", "logical"),
            ("max_connections", "200"),
        ]));
        assert_eq!(conf.matches("\nport = ").count(), 1);
        assert!(conf.contains("\nport = 5432\n"), "{conf}");
        assert!(conf.contains("\nwal_level = replica\n"), "{conf}");
        assert!(!conf.contains("9999"), "{conf}");
        assert!(!conf.contains("logical"), "{conf}");
        assert!(conf.contains("\nmax_connections = 200\n"), "{conf}");
    }

    #[test]
    fn every_operator_owned_key_is_rendered_and_guarded() {
        let conf = render_postgresql_conf(&parameters(
            &OPERATOR_OWNED_KEYS
                .iter()
                .map(|k| (*k, "injected"))
                .collect::<Vec<_>>(),
        ));
        for key in OPERATOR_OWNED_KEYS {
            assert_eq!(
                conf.matches(&format!("\n{key} = ")).count(),
                1,
                "{key} must appear exactly once"
            );
        }
        assert!(!conf.contains("injected"), "{conf}");
    }

    #[test]
    fn pg_hba_has_the_three_design_lines() {
        assert_eq!(
            pg_hba_conf(),
            "# Managed by postgres-operator - regenerated from the spec.
local all all trust
host replication replication all scram-sha-256
host all all all scram-sha-256
"
        );
    }

    #[test]
    fn spec_entry_point_matches_the_parameter_map() {
        let cluster = crate::fixtures::cluster();
        assert_eq!(
            postgresql_conf(&cluster.spec),
            render_postgresql_conf(&cluster.spec.parameters)
        );
        assert!(postgresql_conf(&cluster.spec).contains("max_connections = 200"));
    }
}
