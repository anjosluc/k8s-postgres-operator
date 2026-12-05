# postgres-operator — v1 Design Spec

> Binding spec for all implementation slices. Rust (kube-rs) Kubernetes operator
> managing the full lifecycle of PostgreSQL clusters on Kubernetes.
> Local-only repo for now (no remote); validated against a local `kind` cluster.

## Scope

**In (v1):**
- `PostgresCluster` CRD. The operator creates and converges: Secrets (generated
  credentials), ConfigMap (`postgresql.conf` + `pg_hba.conf`), StatefulSet
  (primary + streaming replicas), Services (headless + primary), optional
  postgres_exporter sidecar + metrics Service, and Status (Ready condition,
  `currentPrimary`, `readyReplicas`).
- Bootstrap of databases/users with `readonly` | `readwrite` privileges.
- Streaming replication: pod ordinal 0 = primary; replicas bootstrap via
  `pg_basebackup -R` and run as hot standbys.

**Out of v1 (documented in README, not implemented):**
- Automated failover — the primary is FIXED at pod 0; if pod 0 is lost the
  cluster is down until it returns (the PVC makes that durable).
- Major-version upgrades (`pg_upgrade`), backups/PITR, synchronous
  replication, CRD conversion webhooks, operator leader election
  (single-replica Deployment).

## CRD

Group `postgres.gympass.com`, version `v1alpha1`, kind `PostgresCluster`,
namespaced, short name `pgc`.

Example:

```yaml
apiVersion: postgres.gympass.com/v1alpha1
kind: PostgresCluster
metadata:
  name: orders
spec:
  replicas: 3
  postgresVersion: "17"
  storage:
    size: 10Gi
    # storageClassName: standard   # omit -> cluster default SC
  parameters:
    max_connections: "200"
  bootstrap:
    databases:
      - {name: orders, owner: orders_app}
    users:
      - {name: orders_app, databases: [orders], privileges: readwrite}
  metrics:
    enabled: true
```

### spec

| field | type | default | notes |
|---|---|---|---|
| `replicas` | u32 | 1 | total pods (primary + replicas) |
| `postgresVersion` | string | `"17"` | one of `16`, `17`, `18` |
| `image` | string? | `postgres:<postgresVersion>` | full image override |
| `storage.size` | Quantity | `10Gi` | per-pod PVC |
| `storage.storageClassName` | string? | — | omit -> default SC |
| `resources` | ResourceRequirements? | — | postgres container |
| `parameters` | map<string,string> | {} | extra postgresql.conf settings; may NOT override operator-owned keys (reject in `validate()`) |
| `bootstrap.databases[]` | {name, owner} | [] | applied on first primary boot only |
| `bootstrap.users[]` | {name, databases[], privileges: readonly\|readwrite} | [] | LOGIN role + generated password |
| `metrics.enabled` | bool | false | exporter sidecar + Service |

Reuse `k8s_openapi` `Quantity` and
`k8s_openapi::api::core::v1::ResourceRequirements` (free serde + schema).

### status

```yaml
status:
  currentPrimary: orders-0
  readyReplicas: 3
  conditions:   # standard metav1.Condition; Ready=True iff readyReplicas == spec.replicas
    - {type: Ready, status: "True", reason: ClusterReady, message: "3/3 replicas ready"}
```

## Child resources

All carry ownerReferences -> the CR, and labels:
`app.kubernetes.io/name: postgres-operator`,
`app.kubernetes.io/instance: <name>`,
`app.kubernetes.io/managed-by: postgres-operator`,
`postgres.gympass.com/cluster: <name>`.

1. **Secret `<name>-superuser`** — `username: postgres`, `password` (generated
   32-char alphanumeric; create once, never overwrite an existing one).
2. **Secret `<name>-replication`** — `username: replication`, generated password.
3. **Secret `<name>-<user>`** per bootstrap user — `username`, `password`,
   `host: <name>` (the primary Service), `port: "5432"`, `database` (first of
   the user's databases).
4. **ConfigMap `<name>-config`** — `postgresql.conf`, `pg_hba.conf` (rendered
   by `pgconfig.rs`).
5. **StatefulSet `<name>`** — mechanism below.
6. **Service `<name>-headless`** — clusterIP: None, selects all pods.
7. **Service `<name>`** (primary) — selector
   `postgres.gympass.com/role: primary`; the operator patches pod labels each
   reconcile (pod 0 -> `primary`, others -> `replica`).
8. **Service `<name>-metrics`** — only when `metrics.enabled`.

## StatefulSet mechanism (v1)

- `serviceName: <name>-headless`, default `podManagementPolicy: OrderedReady`
  — replicas start only after the primary is Ready.
- **Init container** (same postgres image; branches on the pod ordinal parsed
  from `$HOSTNAME`):
  - PGDATA already initialized (`$PGDATA/PG_VERSION` exists) -> exit 0.
  - ordinal 0 -> write `/docker-entrypoint-initdb.d/01-bootstrap.sql` (emptyDir
    `initdb`) with the bootstrap SQL for the spec's users/databases and the
    replication role; passwords interpolated at runtime from secret-backed
    env (`$REPLICATION_PASSWORD`, `$<USER>_PASSWORD`) — generated passwords
    are alphanumeric only, safe inside single-quoted SQL literals.
  - ordinal > 0 -> `pg_basebackup -R -D $PGDATA` connecting to
    `host=<name>-0.<name>-headless.<ns>.svc user=replication`.
- **postgres container** — keep the official image entrypoint (override
  `args`, NOT `command`): `["-c",
  "config_file=/etc/postgres-operator/postgresql.conf"]`; `POSTGRES_PASSWORD`
  from the superuser secret (used by initdb and the initdb.d phase);
  `PGDATA` on the `data` volumeClaimTemplate (`spec.storage`);
  probes `pg_isready`; port 5432.
- **Volumes**: ConfigMap `<name>-config` -> `/etc/postgres-operator` (conf +
  hba; `hba_file` is set inside the conf); emptyDir `initdb` ->
  `/docker-entrypoint-initdb.d`; passwords passed as env from Secrets
  (not as files).
- **postgresql.conf** (operator-owned keys; spec `parameters` merged after):
  `listen_addresses='*'`, `port=5432`,
  `hba_file=/etc/postgres-operator/pg_hba.conf`, `wal_level=replica`,
  `max_wal_senders=10`, `hot_standby=on`. Spec `parameters` may not override
  these keys — `validate()` rejects the CR.
- **pg_hba.conf**: `local all all trust` (required by the image's initdb.d
  phase over the unix socket), `host replication replication all
  scram-sha-256`, `host all all all scram-sha-256`.
- `primary_conninfo` is written by `pg_basebackup -R` into PGDATA's
  `postgresql.auto.conf` — no operator management needed.
- **metrics sidecar** (`metrics.enabled`): postgres_exporter
  (`quay.io/prometheuscommunity/postgres-exporter`, pin a recent tag),
  `DATA_SOURCE_NAME` from the superuser secret, port 9187.
- Bootstrap spec changes after first init have no effect (initdb.d runs only
  on empty PGDATA) — documented limitation.

## Reconcile (wave 2) — idempotent

1. `spec.validate()`.
2. Ensure Secrets (create if missing; never regenerate existing passwords).
3. Ensure ConfigMap (re-render; update on drift).
4. Ensure StatefulSet (create; template updates roll normally;
   `volumeClaimTemplates` are immutable — storage resize requires
   delete+recreate, document in README).
5. Ensure Services (headless, primary, metrics).
6. Patch pod labels (`role=primary` on `<name>-0`, `role=replica` on the rest).
7. Patch status via SSA: `currentPrimary: <name>-0`, `readyReplicas` from the
   STS status, Ready condition (True iff readyReplicas == spec.replicas).
- No finalizer in v1 — deletion relies on ownerReference GC; PVCs follow the
  StorageClass reclaim policy.
- Controller wiring: `Controller::new(...)` on PostgresCluster with `.owns()`
  for Secret, ConfigMap, StatefulSet and Service. Error policy: log + default
  backoff requeue.
- Telemetry: `tracing` JSON to stdout; `/healthz`, `/readyz`, `/metrics`
  (axum); graceful shutdown on SIGTERM/SIGINT.
- RBAC (deploy): ClusterRole — postgresclusters get/list/watch/create/update/
  patch/delete; secrets, configmaps, services, statefulsets full CRUD in all
  namespaces; pods get/list/patch (role labels).

## Repo layout + slice ownership

```
Cargo.toml            # wave 1 (lib-only), wave 2 adds [[bin]]
src/lib.rs            # wave 1
src/api.rs            # wave 1
src/pgconfig.rs       # wave 1
src/templates/*.rs    # wave 1 (labels, secrets, configmap, statefulset, services)
src/controller.rs     # wave 2a
src/main.rs           # wave 2a
src/telemetry.rs      # wave 2a
deploy/               # wave 2b (kustomize: CRD, RBAC, Deployment, metrics component)
examples/             # wave 2b
hack/test-kind.sh     # wave 2b (ephemeral kind cluster end-to-end test)
Dockerfile            # wave 2b
.github/workflows/    # wave 2b (fmt, clippy -D warnings, test, docker build)
README.md             # wave 2b
```

## Conventions

- `cargo fmt` + `cargo clippy --all-targets -- -D warnings` must pass.
- Deps: `kube` (features `runtime, derive, client, rustls-tls` — no openssl
  anywhere), `k8s-openapi` with exactly ONE recent version feature, `tokio`,
  `serde`, `serde_json`, `serde_yaml`, `schemars` (the version the pinned
  kube requires), `thiserror`, `tracing`, `tracing-subscriber`
  (json, env-filter), `rand` (password generation), `axum` (wave 2a).
- Golden unit tests for every builder: fixture CR -> built object -> assert
  exact expected fields (names, labels, ownerRefs, conf/hba content,
  init-container branching, defaults, parameter merge precedence). Unit tests
  must never need a cluster.
- Comments in English, minimal, non-obvious constraints only.
- The coordinator owns git; implementers never run git commands.
