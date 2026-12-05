//! The StatefulSet: a fixed primary at ordinal 0 plus streaming replicas.

use std::collections::BTreeMap;

use k8s_openapi::{
    api::{
        apps::v1::{StatefulSet, StatefulSetSpec},
        core::v1::{
            ConfigMapVolumeSource, Container, ContainerPort, EmptyDirVolumeSource, EnvVar,
            EnvVarSource, ExecAction, PersistentVolumeClaim, PersistentVolumeClaimSpec,
            PodSecurityContext, PodSpec, PodTemplateSpec, Probe, SeccompProfile, SecretKeySelector,
            Volume, VolumeMount, VolumeResourceRequirements,
        },
    },
    apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta},
};

use super::{
    child_metadata, config_map_name, headless_service_name, labels, owner_name, primary_host,
    replication_secret_name,
    secrets::{password_env_name, PASSWORD_KEY, REPLICATION_USER, SUPERUSER},
    superuser_secret_name, user_secret_name, METRICS_PORT, METRICS_PORT_NAME, POSTGRES_PORT_NAME,
};
use crate::api::{BootstrapSpec, PostgresCluster, PostgresClusterSpec, UserPrivileges};
use crate::pgconfig::{CONFIG_DIR, POSTGRES_PORT};

/// Init container name.
pub const INIT_CONTAINER_NAME: &str = "bootstrap";

/// Postgres container name.
pub const CONTAINER_NAME: &str = "postgres";

/// Exporter sidecar name.
pub const METRICS_CONTAINER_NAME: &str = "metrics";

/// Name of the `volumeClaimTemplate`, and of its mount.
pub const DATA_VOLUME: &str = "data";

/// Where the `data` volume is mounted.
pub const DATA_MOUNT_PATH: &str = "/var/lib/postgresql/data";

/// PGDATA sits one level below the volume root: the image refuses to initdb
/// into a mount root that carries `lost+found`.
pub const PGDATA: &str = "/var/lib/postgresql/data/pgdata";

/// Name of the emptyDir shared with the init container.
pub const INITDB_VOLUME: &str = "initdb";

/// Where the init container drops the bootstrap SQL for the image to replay.
pub const INITDB_MOUNT_PATH: &str = "/docker-entrypoint-initdb.d";

/// Name of the config volume.
pub const CONFIG_VOLUME: &str = "config";

/// Uid and gid of `postgres` in the official image. A bare PVC arrives
/// root-owned, so the pod needs `fsGroup` before PGDATA is writable.
pub const POSTGRES_GID: i64 = 999;

/// Pinned exporter image; bump deliberately, never track a moving tag.
pub const DEFAULT_EXPORTER_IMAGE: &str = "quay.io/prometheuscommunity/postgres-exporter:v0.21.1";

/// Container image: the spec override, else the official one for the version.
pub fn postgres_image(spec: &PostgresClusterSpec) -> String {
    spec.image
        .clone()
        .unwrap_or_else(|| format!("postgres:{}", spec.postgres_version.as_str()))
}

/// The `<name>` StatefulSet, per the design's mechanism section.
pub fn stateful_set(cluster: &PostgresCluster) -> StatefulSet {
    let name = owner_name(cluster);
    let image = postgres_image(&cluster.spec);

    StatefulSet {
        metadata: child_metadata(cluster, name),
        spec: StatefulSetSpec {
            replicas: Some(cluster.spec.replicas as i32),
            service_name: Some(headless_service_name(name)),
            // Default, spelled out: replicas are only created after the primary
            // is Ready, so pg_basebackup never sees an uninitialised primary.
            pod_management_policy: Some("OrderedReady".to_string()),
            selector: LabelSelector {
                match_labels: Some(labels::common_labels(name)),
                ..Default::default()
            },
            template: pod_template(cluster, &image),
            volume_claim_templates: Some(vec![data_claim_template(cluster)]),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn pod_template(cluster: &PostgresCluster, image: &str) -> PodTemplateSpec {
    let mut containers = vec![postgres_container(cluster, image)];
    if cluster.spec.metrics.enabled {
        containers.push(metrics_container(cluster));
    }

    PodTemplateSpec {
        // Labels only. The role label is patched by the reconciler: putting it
        // here would label every new pod primary.
        metadata: Some(ObjectMeta {
            labels: Some(labels::common_labels(owner_name(cluster))),
            ..Default::default()
        }),
        spec: Some(PodSpec {
            // The postgres pods never talk to the API server.
            automount_service_account_token: Some(false),
            security_context: Some(PodSecurityContext {
                fs_group: Some(POSTGRES_GID),
                seccomp_profile: Some(SeccompProfile {
                    type_: "RuntimeDefault".to_string(),
                    ..Default::default()
                }),
                // No runAsNonRoot and no capability drops: the official
                // entrypoint starts as root to chown PGDATA and needs the
                // setuid-family caps for its own privilege drop.
                ..Default::default()
            }),
            init_containers: Some(vec![init_container(cluster, image)]),
            containers,
            volumes: Some(vec![config_volume(cluster), initdb_volume()]),
            ..Default::default()
        }),
    }
}

fn init_container(cluster: &PostgresCluster, image: &str) -> Container {
    let name = owner_name(cluster);
    let mut env = vec![
        env_value("PGDATA", PGDATA),
        env_secret(
            &password_env_name(REPLICATION_USER),
            &replication_secret_name(name),
            PASSWORD_KEY,
        ),
    ];
    env.extend(cluster.spec.bootstrap.users.iter().map(|user| {
        env_secret(
            &password_env_name(&user.name),
            &user_secret_name(name, &user.name),
            PASSWORD_KEY,
        )
    }));

    let host = primary_host(name, cluster.metadata.namespace.as_deref());
    Container {
        name: INIT_CONTAINER_NAME.to_string(),
        image: Some(image.to_string()),
        command: Some(vec!["/bin/sh".to_string(), "-c".to_string()]),
        args: Some(vec![init_script(
            &bootstrap_sql(&cluster.spec.bootstrap),
            &host,
        )]),
        env: Some(env),
        volume_mounts: Some(vec![
            data_mount(),
            mount(INITDB_VOLUME, INITDB_MOUNT_PATH, false),
        ]),
        ..Default::default()
    }
}

fn postgres_container(cluster: &PostgresCluster, image: &str) -> Container {
    Container {
        name: CONTAINER_NAME.to_string(),
        image: Some(image.to_string()),
        // Args only: the image's entrypoint runs initdb and the initdb.d phase,
        // and turns these into `postgres -c ...`.
        args: Some(vec![
            "-c".to_string(),
            format!("config_file={CONFIG_DIR}/postgresql.conf"),
        ]),
        env: Some(vec![
            env_value("PGDATA", PGDATA),
            env_secret(
                "POSTGRES_PASSWORD",
                &superuser_secret_name(owner_name(cluster)),
                PASSWORD_KEY,
            ),
        ]),
        ports: Some(vec![container_port(POSTGRES_PORT_NAME, POSTGRES_PORT)]),
        resources: cluster.spec.resources.clone(),
        volume_mounts: Some(vec![
            data_mount(),
            mount(CONFIG_VOLUME, CONFIG_DIR, true),
            mount(INITDB_VOLUME, INITDB_MOUNT_PATH, false),
        ]),
        // initdb plus the bootstrap SQL must finish before liveness may
        // restart the container.
        startup_probe: Some(probe(5, 60)),
        readiness_probe: Some(probe(5, 6)),
        liveness_probe: Some(probe(30, 6)),
        ..Default::default()
    }
}

fn metrics_container(cluster: &PostgresCluster) -> Container {
    let superuser = superuser_secret_name(owner_name(cluster));
    Container {
        name: METRICS_CONTAINER_NAME.to_string(),
        image: Some(DEFAULT_EXPORTER_IMAGE.to_string()),
        env: Some(vec![
            env_secret("POSTGRES_PASSWORD", &superuser, PASSWORD_KEY),
            EnvVar {
                name: "DATA_SOURCE_NAME".to_string(),
                // The kubelet expands $(POSTGRES_PASSWORD), so the pod spec
                // never carries the literal.
                value: Some(format!(
                    "postgresql://{SUPERUSER}:$(POSTGRES_PASSWORD)@localhost:{POSTGRES_PORT}/postgres?sslmode=disable"
                )),
                value_from: None,
            },
        ]),
        ports: Some(vec![container_port(METRICS_PORT_NAME, METRICS_PORT)]),
        ..Default::default()
    }
}

/// The per-pod claim. Owned by the StatefulSet, which creates it per pod, so
/// the template carries labels only.
fn data_claim_template(cluster: &PostgresCluster) -> PersistentVolumeClaim {
    PersistentVolumeClaim {
        metadata: ObjectMeta {
            name: Some(DATA_VOLUME.to_string()),
            labels: Some(labels::common_labels(owner_name(cluster))),
            ..Default::default()
        },
        spec: Some(PersistentVolumeClaimSpec {
            access_modes: Some(vec!["ReadWriteOnce".to_string()]),
            resources: Some(VolumeResourceRequirements {
                requests: Some(BTreeMap::from([(
                    "storage".to_string(),
                    cluster.spec.storage.size.clone(),
                )])),
                ..Default::default()
            }),
            storage_class_name: cluster.spec.storage.storage_class_name.clone(),
            ..Default::default()
        }),
        status: None,
    }
}

/// The bootstrap SQL the primary replays on an empty PGDATA.
///
/// Passwords stay as `$VARIABLE` references: the init container writes this
/// through an unquoted heredoc, so the shell expands them from the
/// secret-backed env at boot.
pub fn bootstrap_sql(bootstrap: &BootstrapSpec) -> String {
    let mut sql =
        String::from("-- Managed by postgres-operator. Applied once, while PGDATA is empty.\n");
    sql.push_str(&format!(
        "CREATE ROLE {REPLICATION_USER} LOGIN REPLICATION PASSWORD '${}';\n",
        password_env_name(REPLICATION_USER)
    ));

    for user in &bootstrap.users {
        sql.push_str(&format!(
            "CREATE ROLE \"{}\" LOGIN PASSWORD '${}';\n",
            user.name,
            password_env_name(&user.name)
        ));
    }

    for database in &bootstrap.databases {
        match &database.owner {
            Some(owner) => sql.push_str(&format!(
                "CREATE DATABASE \"{}\" OWNER \"{}\";\n",
                database.name, owner
            )),
            None => sql.push_str(&format!("CREATE DATABASE \"{}\";\n", database.name)),
        }
    }

    for user in &bootstrap.users {
        match user.privileges {
            // A cluster-wide role: covers every database, so no \c needed.
            UserPrivileges::ReadOnly => {
                sql.push_str(&format!("GRANT pg_read_all_data TO \"{}\";\n", user.name))
            }
            UserPrivileges::ReadWrite => {
                for database in &user.databases {
                    sql.push_str(&format!("\\c \"{database}\"\n"));
                    sql.push_str(&format!(
                        "-- privileges: {} (readwrite) on {database}\n",
                        user.name
                    ));
                    for statement in [
                        "GRANT ALL PRIVILEGES ON SCHEMA public",
                        "GRANT ALL PRIVILEGES ON ALL TABLES IN SCHEMA public",
                        "GRANT ALL PRIVILEGES ON ALL SEQUENCES IN SCHEMA public",
                    ] {
                        sql.push_str(&format!("{statement} TO \"{}\";\n", user.name));
                    }
                    // One object class per statement (`ON TABLES, SEQUENCES` is
                    // a syntax error), scoped to the owner's future objects:
                    // without FOR ROLE the defaults only cover objects created
                    // by the bootstrap superuser, of which there are none.
                    let owner = bootstrap
                        .databases
                        .iter()
                        .find(|d| d.name == *database)
                        .and_then(|d| d.owner.as_deref());
                    for object in ["TABLES", "SEQUENCES"] {
                        match owner {
                            Some(owner) => sql.push_str(&format!(
                                "ALTER DEFAULT PRIVILEGES FOR ROLE \"{owner}\" IN SCHEMA public GRANT ALL ON {object} TO \"{}\";\n",
                                user.name
                            )),
                            None => sql.push_str(&format!(
                                "ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT ALL ON {object} TO \"{}\";\n",
                                user.name
                            )),
                        }
                    }
                }
            }
        }
    }
    sql
}

/// The init container's script. It branches on the pod ordinal, so one
/// container definition covers primary and replicas. `$HOSTNAME` is unset in
/// the image's dash, hence the `hostname` call.
///
/// A successful `pg_basebackup -R` always ends with `standby.signal` present,
/// so on a replica an uninitialised `$PGDATA` without that marker is a clone
/// that died part-way: it must be discarded before retrying, or every later
/// attempt fails on the non-empty directory. Ordinal 0 never deletes: its
/// `PGDATA` check above only ever skips a real primary.
fn init_script(sql: &str, primary: &str) -> String {
    format!(
        r#"set -eu

if [ -f "$PGDATA/PG_VERSION" ]; then
  echo "PGDATA already initialised"
  exit 0
fi

name="$(hostname)"
ordinal="${{name##*-}}"

if [ "$ordinal" = "0" ]; then
  cat > {INITDB_MOUNT_PATH}/01-bootstrap.sql <<EOSQL
{sql}EOSQL
  echo "bootstrap SQL written for the primary"
else
  if [ ! -f "$PGDATA/standby.signal" ]; then
    echo "discarding an incomplete clone"
    rm -rf "$PGDATA"
    mkdir -p "$PGDATA"
  fi
  PGPASSWORD="$REPLICATION_PASSWORD" pg_basebackup -R -D "$PGDATA" -U {REPLICATION_USER} -h {primary} -P
fi
"#
    )
}

fn config_volume(cluster: &PostgresCluster) -> Volume {
    Volume {
        name: CONFIG_VOLUME.to_string(),
        config_map: Some(ConfigMapVolumeSource {
            name: config_map_name(owner_name(cluster)),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn initdb_volume() -> Volume {
    Volume {
        name: INITDB_VOLUME.to_string(),
        empty_dir: Some(EmptyDirVolumeSource::default()),
        ..Default::default()
    }
}

fn data_mount() -> VolumeMount {
    mount(DATA_VOLUME, DATA_MOUNT_PATH, false)
}

fn mount(name: &str, path: &str, read_only: bool) -> VolumeMount {
    VolumeMount {
        name: name.to_string(),
        mount_path: path.to_string(),
        read_only: read_only.then_some(true),
        ..Default::default()
    }
}

fn container_port(name: &str, port: i32) -> ContainerPort {
    ContainerPort {
        name: Some(name.to_string()),
        container_port: port,
        ..Default::default()
    }
}

fn env_value(name: &str, value: &str) -> EnvVar {
    EnvVar {
        name: name.to_string(),
        value: Some(value.to_string()),
        value_from: None,
    }
}

fn env_secret(name: &str, secret: &str, key: &str) -> EnvVar {
    EnvVar {
        name: name.to_string(),
        value: None,
        value_from: Some(EnvVarSource {
            secret_key_ref: Some(SecretKeySelector {
                name: secret.to_string(),
                key: key.to_string(),
                optional: Some(false),
            }),
            ..Default::default()
        }),
    }
}

fn probe(initial_delay_seconds: i32, failure_threshold: i32) -> Probe {
    Probe {
        exec: Some(ExecAction {
            command: Some(vec![
                "pg_isready".to_string(),
                "-U".to_string(),
                SUPERUSER.to_string(),
                "-d".to_string(),
                SUPERUSER.to_string(),
            ]),
        }),
        initial_delay_seconds: Some(initial_delay_seconds),
        timeout_seconds: Some(5),
        period_seconds: Some(10),
        success_threshold: Some(1),
        failure_threshold: Some(failure_threshold),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{BootstrapSpec, DatabaseSpec, UserPrivileges, UserSpec};
    use k8s_openapi::{
        api::core::v1::ResourceRequirements, apimachinery::pkg::api::resource::Quantity,
    };

    fn template(cluster: &PostgresCluster) -> PodTemplateSpec {
        stateful_set(cluster).spec.template
    }

    fn pod_spec(cluster: &PostgresCluster) -> PodSpec {
        template(cluster).spec.expect("a pod spec")
    }

    fn named_container(cluster: &PostgresCluster, name: &str) -> Container {
        pod_spec(cluster)
            .containers
            .into_iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("no container {name}"))
    }

    fn init_args(cluster: &PostgresCluster) -> String {
        pod_spec(cluster)
            .init_containers
            .expect("an init container")
            .into_iter()
            .next()
            .expect("one init container")
            .args
            .expect("a script")
            .join(" ")
    }

    fn env_names(env: &Option<Vec<EnvVar>>) -> Vec<String> {
        env.as_ref()
            .expect("env")
            .iter()
            .map(|e| e.name.clone())
            .collect()
    }

    #[test]
    fn stateful_set_identity_and_scheduling() {
        let set = stateful_set(&crate::fixtures::cluster());
        assert_eq!(set.metadata.name.as_deref(), Some("orders"));
        assert_eq!(set.metadata.namespace.as_deref(), Some("shop"));
        assert_eq!(set.metadata.labels, Some(labels::common_labels("orders")));
        assert_eq!(
            set.metadata.owner_references,
            Some(vec![labels::owner_reference(
                "orders",
                crate::fixtures::UID
            )])
        );

        let spec = &set.spec;
        assert_eq!(spec.replicas, Some(3));
        assert_eq!(spec.service_name.as_deref(), Some("orders-headless"));
        assert_eq!(spec.pod_management_policy.as_deref(), Some("OrderedReady"));
        assert_eq!(
            spec.selector.match_labels,
            Some(labels::common_labels("orders"))
        );
        assert_eq!(spec.update_strategy, None);
    }

    #[test]
    fn pod_template_carries_labels_but_no_identity() {
        let meta = template(&crate::fixtures::cluster())
            .metadata
            .expect("labels");
        assert_eq!(meta.name, None);
        assert_eq!(meta.namespace, None);
        assert_eq!(meta.owner_references, None);
        assert_eq!(meta.labels, Some(labels::common_labels("orders")));
        assert!(
            !meta
                .labels
                .unwrap_or_default()
                .contains_key(labels::LABEL_ROLE),
            "the reconciler owns the role label"
        );
    }

    #[test]
    fn pod_template_grants_the_postgres_group_the_data_volume() {
        let security = pod_spec(&crate::fixtures::cluster())
            .security_context
            .expect("pod security context");
        assert_eq!(security.fs_group, Some(POSTGRES_GID));
    }

    #[test]
    fn pod_template_is_hardened_without_breaking_the_official_entrypoint() {
        let pod = pod_spec(&crate::fixtures::cluster());
        assert_eq!(pod.automount_service_account_token, Some(false));
        // Asserted on the serialized form too: a field nested in the wrong
        // object is dropped by the API server without failing apply.
        let json = serde_json::to_value(&pod).expect("a serializable pod spec");
        assert_eq!(
            json["automountServiceAccountToken"],
            serde_json::json!(false),
            "{json}"
        );
        assert_eq!(
            json["securityContext"]["seccompProfile"]["type"],
            serde_json::json!("RuntimeDefault"),
            "{json}"
        );
        let security = pod.security_context.expect("pod security context");
        assert_eq!(
            security.seccomp_profile.expect("seccomp").type_,
            "RuntimeDefault"
        );
        // The entrypoint starts as root to chown PGDATA and drops privileges
        // itself, so neither of these may be set.
        assert_eq!(security.run_as_non_root, None);
        let init = pod
            .init_containers
            .expect("an init container")
            .into_iter()
            .next()
            .expect("one init container");
        let containers = vec![
            init,
            named_container(&crate::fixtures::cluster(), CONTAINER_NAME),
        ];
        for container in containers {
            let context = container.security_context.unwrap_or_default();
            assert_eq!(
                context.capabilities, None,
                "{} needs its default caps",
                container.name
            );
        }
    }

    #[test]
    fn postgres_container_only_overrides_args() {
        let container = named_container(&crate::fixtures::cluster(), CONTAINER_NAME);
        assert_eq!(container.command, None);
        assert_eq!(
            container.args,
            Some(vec![
                "-c".to_string(),
                "config_file=/etc/postgres-operator/postgresql.conf".to_string()
            ])
        );
        assert_eq!(container.image.as_deref(), Some("postgres:17"));
        assert_eq!(
            container.ports,
            Some(vec![container_port(POSTGRES_PORT_NAME, 5432)])
        );
        assert_eq!(
            env_names(&container.env),
            vec!["PGDATA".to_string(), "POSTGRES_PASSWORD".to_string()]
        );
        assert_eq!(
            container.volume_mounts,
            Some(vec![
                data_mount(),
                mount(CONFIG_VOLUME, CONFIG_DIR, true),
                mount(INITDB_VOLUME, INITDB_MOUNT_PATH, false),
            ])
        );
        assert_eq!(container.resources, None);
    }

    #[test]
    fn image_and_resources_come_from_the_spec() {
        let mut cluster = crate::fixtures::minimal_cluster();
        cluster.spec.image = Some("registry.internal/postgres:18.2".to_string());
        cluster.spec.resources = Some(ResourceRequirements {
            requests: Some(BTreeMap::from([
                ("cpu".to_string(), Quantity("500m".to_string())),
                ("memory".to_string(), Quantity("1Gi".to_string())),
            ])),
            limits: None,
            claims: None,
        });
        let container = named_container(&cluster, CONTAINER_NAME);
        assert_eq!(
            container.image.as_deref(),
            Some("registry.internal/postgres:18.2")
        );
        assert_eq!(
            container
                .resources
                .as_ref()
                .and_then(|r| r.requests.as_ref()),
            Some(&BTreeMap::from([
                ("cpu".to_string(), Quantity("500m".to_string())),
                ("memory".to_string(), Quantity("1Gi".to_string())),
            ]))
        );
        assert_eq!(
            stateful_set(&cluster)
                .spec
                .template
                .spec
                .expect("spec")
                .init_containers
                .expect("init containers")[0]
                .image
                .as_deref(),
            Some("registry.internal/postgres:18.2"),
            "the init container must run the same postgres version"
        );
    }

    #[test]
    fn passwords_reach_containers_only_through_secret_refs() {
        let container = named_container(&crate::fixtures::cluster(), CONTAINER_NAME);
        let password = &container.env.expect("env")[1];
        assert_eq!(password.name, "POSTGRES_PASSWORD");
        assert_eq!(password.value, None);
        assert_eq!(
            password
                .value_from
                .as_ref()
                .expect("valueFrom")
                .secret_key_ref,
            Some(SecretKeySelector {
                name: "orders-superuser".to_string(),
                key: "password".to_string(),
                optional: Some(false),
            })
        );

        let init = pod_spec(&crate::fixtures::cluster())
            .init_containers
            .expect("init")[0]
            .clone();
        assert_eq!(
            env_names(&init.env),
            vec![
                "PGDATA".to_string(),
                "REPLICATION_PASSWORD".to_string(),
                "ORDERS_APP_PASSWORD".to_string(),
                "REPORTING_PASSWORD".to_string(),
            ]
        );
        assert_eq!(
            init.env.expect("env")[2]
                .value_from
                .as_ref()
                .expect("valueFrom")
                .secret_key_ref
                .as_ref()
                .expect("secret")
                .name,
            "orders-orders-app"
        );
    }

    #[test]
    fn probes_all_run_pg_isready() {
        let container = named_container(&crate::fixtures::cluster(), CONTAINER_NAME);
        let expected = ExecAction {
            command: Some(vec![
                "pg_isready".to_string(),
                "-U".to_string(),
                "postgres".to_string(),
                "-d".to_string(),
                "postgres".to_string(),
            ]),
        };
        let probes = [
            ("startup", &container.startup_probe),
            ("readiness", &container.readiness_probe),
            ("liveness", &container.liveness_probe),
        ];
        for (name, probe) in probes {
            let probe = probe.as_ref().unwrap_or_else(|| panic!("no {name} probe"));
            assert_eq!(probe.exec, Some(expected.clone()), "{name} probe");
            assert_eq!(probe.timeout_seconds, Some(5), "{name} probe");
            assert_eq!(probe.period_seconds, Some(10), "{name} probe");
            assert_eq!(probe.success_threshold, Some(1), "{name} probe");
        }
        // initdb and the bootstrap SQL get ten minutes before liveness bites.
        assert_eq!(
            container.startup_probe.expect("startup").failure_threshold,
            Some(60)
        );
        assert_eq!(
            container.readiness_probe.expect("r").initial_delay_seconds,
            Some(5)
        );
        assert_eq!(
            container.liveness_probe.expect("l").initial_delay_seconds,
            Some(30)
        );
    }

    #[test]
    fn volumes_back_config_initdb_and_data() {
        assert_eq!(
            pod_spec(&crate::fixtures::cluster())
                .volumes
                .expect("volumes")
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>(),
            vec![CONFIG_VOLUME, INITDB_VOLUME]
        );
        let volumes = pod_spec(&crate::fixtures::cluster())
            .volumes
            .expect("volumes");
        assert_eq!(
            volumes[0].config_map.as_ref().expect("configMap").name,
            "orders-config"
        );
        assert_eq!(volumes[1].empty_dir, Some(EmptyDirVolumeSource::default()));
        assert_eq!(volumes[1].config_map, None);
    }

    #[test]
    fn data_claim_follows_the_storage_spec() {
        let claims = stateful_set(&crate::fixtures::cluster())
            .spec
            .volume_claim_templates
            .expect("claims");
        assert_eq!(claims.len(), 1);
        let claim = &claims[0];
        assert_eq!(claim.metadata.name.as_deref(), Some("data"));
        assert_eq!(claim.metadata.owner_references, None);
        let spec = claim.spec.as_ref().expect("claim spec");
        assert_eq!(spec.access_modes, Some(vec!["ReadWriteOnce".to_string()]));
        assert_eq!(spec.storage_class_name, None);
        assert_eq!(
            spec.resources
                .as_ref()
                .expect("resources")
                .requests
                .as_ref()
                .expect("requests"),
            &BTreeMap::from([("storage".to_string(), Quantity("10Gi".to_string()))])
        );

        let mut cluster = crate::fixtures::minimal_cluster();
        cluster.spec.storage.storage_class_name = Some("gp3-encrypted".to_string());
        cluster.spec.storage.size = Quantity("256Gi".to_string());
        let spec = stateful_set(&cluster)
            .spec
            .volume_claim_templates
            .expect("claims")[0]
            .spec
            .as_ref()
            .expect("spec")
            .clone();
        assert_eq!(spec.storage_class_name.as_deref(), Some("gp3-encrypted"));
        assert_eq!(
            spec.resources
                .expect("resources")
                .requests
                .expect("requests")["storage"],
            Quantity("256Gi".to_string())
        );
    }

    #[test]
    fn init_container_branches_on_the_pod_ordinal() {
        assert_eq!(
            init_args(&crate::fixtures::cluster()),
            r#"set -eu

if [ -f "$PGDATA/PG_VERSION" ]; then
  echo "PGDATA already initialised"
  exit 0
fi

name="$(hostname)"
ordinal="${name##*-}"

if [ "$ordinal" = "0" ]; then
  cat > /docker-entrypoint-initdb.d/01-bootstrap.sql <<EOSQL
-- Managed by postgres-operator. Applied once, while PGDATA is empty.
CREATE ROLE replication LOGIN REPLICATION PASSWORD '$REPLICATION_PASSWORD';
CREATE ROLE "orders_app" LOGIN PASSWORD '$ORDERS_APP_PASSWORD';
CREATE ROLE "reporting" LOGIN PASSWORD '$REPORTING_PASSWORD';
CREATE DATABASE "orders" OWNER "orders_app";
\c "orders"
-- privileges: orders_app (readwrite) on orders
GRANT ALL PRIVILEGES ON SCHEMA public TO "orders_app";
GRANT ALL PRIVILEGES ON ALL TABLES IN SCHEMA public TO "orders_app";
GRANT ALL PRIVILEGES ON ALL SEQUENCES IN SCHEMA public TO "orders_app";
ALTER DEFAULT PRIVILEGES FOR ROLE "orders_app" IN SCHEMA public GRANT ALL ON TABLES TO "orders_app";
ALTER DEFAULT PRIVILEGES FOR ROLE "orders_app" IN SCHEMA public GRANT ALL ON SEQUENCES TO "orders_app";
GRANT pg_read_all_data TO "reporting";
EOSQL
  echo "bootstrap SQL written for the primary"
else
  if [ ! -f "$PGDATA/standby.signal" ]; then
    echo "discarding an incomplete clone"
    rm -rf "$PGDATA"
    mkdir -p "$PGDATA"
  fi
  PGPASSWORD="$REPLICATION_PASSWORD" pg_basebackup -R -D "$PGDATA" -U replication -h orders-0.orders-headless.shop.svc -P
fi
"#
        );
    }

    #[test]
    fn the_replica_branch_resets_an_incomplete_clone_and_the_primary_never_deletes() {
        let script = init_args(&crate::fixtures::cluster());
        let (primary_branch, replica_branch) = script.split_once("\nelse\n").expect("ordinal else");
        assert!(
            !primary_branch.contains("rm -rf"),
            "the primary must never delete PGDATA: {primary_branch}"
        );
        assert!(
            replica_branch.contains("! -f \"$PGDATA/standby.signal\""),
            "a missing standby.signal marks the failed clone: {replica_branch}"
        );
        assert!(
            replica_branch.contains("rm -rf \"$PGDATA\""),
            "{replica_branch}"
        );
        assert!(
            replica_branch.contains("mkdir -p \"$PGDATA\""),
            "{replica_branch}"
        );
        assert!(
            replica_branch
                .find("rm -rf \"$PGDATA\"")
                .expect("the reset")
                < replica_branch.find("pg_basebackup").expect("the clone"),
            "the reset must precede the clone"
        );
    }

    #[test]
    fn init_container_streams_from_a_relative_host_without_a_namespace() {
        let mut cluster = crate::fixtures::minimal_cluster();
        cluster.metadata.namespace = None;
        let script = init_args(&cluster);
        assert!(
            script.contains("-h orders-0.orders-headless -P"),
            "{script}"
        );
    }

    #[test]
    fn init_container_uses_the_image_shell() {
        let init = &pod_spec(&crate::fixtures::cluster())
            .init_containers
            .expect("init")[0];
        assert_eq!(init.name, "bootstrap");
        assert_eq!(
            init.command,
            Some(vec!["/bin/sh".to_string(), "-c".to_string()])
        );
        assert_eq!(
            init.volume_mounts,
            Some(vec![
                data_mount(),
                mount(INITDB_VOLUME, INITDB_MOUNT_PATH, false),
            ])
        );
    }

    #[test]
    fn bootstrap_sql_without_a_database_owner() {
        let bootstrap = BootstrapSpec {
            databases: vec![DatabaseSpec {
                name: "audit".to_string(),
                owner: None,
            }],
            users: Vec::new(),
        };
        assert_eq!(
            bootstrap_sql(&bootstrap),
            "-- Managed by postgres-operator. Applied once, while PGDATA is empty.
CREATE ROLE replication LOGIN REPLICATION PASSWORD '$REPLICATION_PASSWORD';
CREATE DATABASE \"audit\";
"
        );
    }

    #[test]
    fn bootstrap_sql_without_any_bootstrap_still_creates_the_replication_role() {
        assert_eq!(
            bootstrap_sql(&BootstrapSpec::default()),
            "-- Managed by postgres-operator. Applied once, while PGDATA is empty.
CREATE ROLE replication LOGIN REPLICATION PASSWORD '$REPLICATION_PASSWORD';
"
        );
    }

    #[test]
    fn bootstrap_sql_grants_readwrite_per_database() {
        let bootstrap = BootstrapSpec {
            databases: vec![
                DatabaseSpec {
                    name: "a".to_string(),
                    owner: Some("app".to_string()),
                },
                DatabaseSpec {
                    name: "b".to_string(),
                    owner: None,
                },
            ],
            users: vec![UserSpec {
                name: "app".to_string(),
                databases: vec!["a".to_string(), "b".to_string()],
                privileges: UserPrivileges::ReadWrite,
            }],
        };
        let sql = bootstrap_sql(&bootstrap);
        assert_eq!(sql.matches("\\c ").count(), 2, "{sql}");
        assert!(sql.contains("\\c \"a\""), "{sql}");
        assert!(sql.contains("\\c \"b\""), "{sql}");
        assert_eq!(
            sql.matches("GRANT ALL PRIVILEGES ON SCHEMA public TO \"app\";")
                .count(),
            2
        );
        assert_eq!(sql.matches("ALTER DEFAULT PRIVILEGES").count(), 4, "{sql}");
        assert_eq!(sql.matches("FOR ROLE \"app\"").count(), 2, "{sql}");
    }

    #[test]
    fn metrics_sidecar_is_opt_in() {
        let minimal = pod_spec(&crate::fixtures::minimal_cluster())
            .containers
            .iter()
            .map(|c| c.name.clone())
            .collect::<Vec<_>>();
        assert_eq!(minimal, vec![CONTAINER_NAME.to_string()]);

        let with_metrics = pod_spec(&crate::fixtures::cluster())
            .containers
            .iter()
            .map(|c| c.name.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            with_metrics,
            vec![
                CONTAINER_NAME.to_string(),
                METRICS_CONTAINER_NAME.to_string()
            ]
        );

        let exporter = named_container(&crate::fixtures::cluster(), METRICS_CONTAINER_NAME);
        assert_eq!(
            exporter.image.as_deref(),
            Some("quay.io/prometheuscommunity/postgres-exporter:v0.21.1")
        );
        assert_eq!(
            exporter.ports,
            Some(vec![container_port(METRICS_PORT_NAME, 9187)])
        );
        let env = exporter.env.expect("env");
        assert_eq!(
            env[1].value,
            Some(
                "postgresql://postgres:$(POSTGRES_PASSWORD)@localhost:5432/postgres?sslmode=disable"
                    .to_string()
            )
        );
        assert_eq!(
            env[0]
                .value_from
                .as_ref()
                .expect("valueFrom")
                .secret_key_ref
                .as_ref()
                .expect("secret")
                .name,
            "orders-superuser"
        );
    }

    #[test]
    fn a_minimal_cluster_uses_every_design_default() {
        let cluster = crate::fixtures::minimal_cluster();
        let set = stateful_set(&cluster);
        assert_eq!(set.spec.replicas, Some(1));
        assert_eq!(postgres_image(&cluster.spec), "postgres:17".to_string());
        let script = init_args(&cluster);
        assert!(!script.contains("CREATE ROLE \"orders_app\""), "{script}");
        assert!(script.contains("pg_basebackup"), "{script}");
    }
}
