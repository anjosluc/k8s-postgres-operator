# postgres-operator

A Kubernetes operator, written in Rust with [kube-rs](https://kube.rs), that
manages the full lifecycle of a PostgreSQL cluster from a single
`PostgresCluster` resource. Give it a replica count, a size and the databases
and users you want, and it converges the Secrets, the `postgresql.conf`
ConfigMap, the StatefulSet, the Services and the Status that make a working
primary-plus-streaming-replicas cluster — with credentials it generated for you
and replication wiring you do not have to hand-write. It is deliberately small:
one fixed primary, vanilla streaming replication, no magic.

## What v1 does not do

The v1 scope boundaries are load-bearing. Read them before relying on this in
production:

- **No automated failover.** The primary is **fixed at pod 0**. If pod 0 is lost
  the cluster is down until it returns — the PVC makes that durable, but nothing
  promotes a replica.
- **No major-version upgrades** (`pg_upgrade`). `spec.postgresVersion` picks the
  image for a new cluster; changing it on a live one does not migrate data.
- **No backups / PITR.** Bring your own; the PVC is not a backup.
- **No synchronous replication.** Replicas are async hot standbys and can lose
  committed transactions if the primary's node is lost.
- **No CRD conversion webhooks** (one stored version, `v1alpha1`) and **no
  operator leader election** — the Deployment is single-replica.

Three more limits that follow from the mechanism:

- `spec.bootstrap` creates roles and databases only while `PGDATA` is empty
  (`initdb.d` semantics), and never alters or drops one that exists. Adding a
  user later *does* create its Secret, but never the role behind it, so that
  Secret authenticates nothing; removing a user leaves its Secret in place and
  the live role keeps working with its old password. Settle `bootstrap` before
  the first boot, or expect a new cluster.
- `volumeClaimTemplates` are immutable, so growing `spec.storage.size` on a live
  cluster requires deleting and recreating the StatefulSet (or expanding the
  PVCs directly if the StorageClass supports it).
- `pg_basebackup -R` writes the replication password in plaintext into each
  replica's `postgresql.auto.conf` (mode `0600`, the data volume). Rotating that
  password means re-cloning every replica, not editing the Secret.

## Quickstart

End to end on a throwaway [kind](https://kind.sigs.k8s.io) cluster — installs
the CRD, runs the operator, creates both example clusters, checks replication
and the generated credentials, then tears everything down:

```sh
make kind-e2e
```

Host mode is the default and the reliable one locally: the operator runs as a
local process against the kind API server. `./hack/test-kind.sh --image` builds
the Dockerfile and runs the operator in the cluster instead; behind an
SSL-inspecting proxy that build fails on crates.io, which is why it is not the
default. `KEEP=1 make kind-e2e` leaves the cluster up for debugging.

By hand, on any cluster you already have:

```sh
kubectl apply -k deploy/operator        # CRD + RBAC + Deployment + metrics Service
kubectl create namespace demo
kubectl apply -f examples/cluster-ha.yaml

kubectl -n demo wait --for=condition=Ready pgc/ha --timeout=420s
kubectl -n demo get pgc ha -o jsonpath='{.status}{"\n"}'

# The generated credentials live in a Secret named <cluster>-<user>, with `_` in
# the user name written as `-`: the user `orders_app` is in `ha-orders-app`.
PASS=$(kubectl -n demo get secret ha-orders-app -o jsonpath='{.data.password}' | base64 -d)
kubectl -n demo port-forward svc/ha 5432:5432 &
psql "host=127.0.0.1 port=5432 user=orders_app dbname=orders password=$PASS"
```

In-cluster clients connect to `<cluster>.<namespace>.svc:5432`; that Service
selects the primary by its role label, so it always points at the pod that
accepts writes. `deploy/base` is the same install without the Deployment, for
when you want to run the operator yourself:

```sh
kubectl apply -k deploy/base
KUBECONFIG=~/.kube/config RUST_LOG=info cargo run --release
```

## The resource

```yaml
apiVersion: postgres.example.com/v1alpha1
kind: PostgresCluster
metadata:
  name: ha
  namespace: demo
spec:
  replicas: 3
  postgresVersion: "17"
  storage:
    size: 1Gi
  parameters:
    max_connections: "200"
  bootstrap:
    databases:
      - name: orders
        owner: orders_app
    users:
      - name: orders_app
        databases: [orders]
        privileges: readwrite
  metrics:
    enabled: true
```

Short name `pgc`. `metadata.name` must match `^[a-z]([a-z0-9-]*[a-z0-9])?$` and
be at most 54 characters, so every name derived from it stays a valid DNS label
— a CR name may legally contain dots, so the operator rejects them here rather
than letting the derived Service fail. `replicas` counts pods, primary included,
and must be at least 1. `postgresVersion` is a closed set (`16`, `17`, `18`;
default `17`) — an unsupported major is refused at `kubectl apply`, not at the
first reconcile. `parameters` are extra `postgresql.conf` settings, written
verbatim: a key must match `^[A-Za-z_][A-Za-z0-9_.]{0,62}$`, a value may not
contain a newline, and neither may override a key the operator owns
(`listen_addresses`, `port`, `hba_file`, `wal_level`, `max_wal_senders`,
`hot_standby`). The owned-key comparison is case-insensitive and values are
checked for control characters because Postgres treats GUC names
case-insensitively and keeps the **last** occurrence of a key, so `PORT` or an
embedded newline would otherwise win. `bootstrap` rejects the reserved roles
`postgres`, `replication` and `superuser`, the reserved databases `postgres`,
`template0` and `template1`, and any name declared twice. `privileges` is
`readonly` (`pg_read_all_data`) or `readwrite` (full rights on `public`). Status
carries `currentPrimary`, `readyReplicas` and a `Ready` condition that is true
only when every replica is ready.

## How it works

One reconcile loop per `PostgresCluster`, idempotent, in this order:

1. Validate `metadata.name` and the spec (name pattern and length, replica
   count, parameter keys and values, operator-owned parameters, database owners
   declared, reserved and duplicate bootstrap names, Postgres identifiers).
2. Ensure the Secrets: `<name>-superuser`, `<name>-replication`, and
   `<name>-<user>` per bootstrap user, with `_` in the user name written as `-`.
   Passwords are generated once and never regenerated, so a lost Secret copy
   means a new cluster, not a rotated one.
3. Ensure the `<name>-config` ConfigMap: rendered `postgresql.conf` and
   `pg_hba.conf`.
4. Ensure the StatefulSet `<name>`. An init container branches on the pod
   ordinal parsed from `$HOSTNAME`: already-initialized data wins, ordinal 0
   writes the bootstrap SQL for `initdb.d`, and any other ordinal runs
   `pg_basebackup -R` against the primary through the headless Service — after
   discarding a `PGDATA` that carries no `standby.signal`, the marker a
   completed clone leaves. Without that reset a clone killed part-way would
   fail every later retry on the non-empty directory. Ordinal 0 never deletes.
   The postgres container keeps the official image's entrypoint and only
   appends `-c config_file=...`.
5. Ensure the Services: `<name>-headless` (governing, all pods), `<name>` (the
   primary: it selects `postgres.example.com/role: primary`), and
   `<name>-metrics` when `metrics.enabled`.
6. Patch pod role labels — `role=primary` on `<name>-0`, `role=replica` on the
   rest. That is the whole of v1's "routing": the primary Service follows the
   label, and the label follows pod 0.
7. Patch status with server-side apply: `currentPrimary`, `readyReplicas` from
   the StatefulSet, and the `Ready` condition.

Every child carries a controller ownerReference, so deleting the CR garbage
collects the whole cluster; there is no finalizer. PVCs then follow the
StorageClass reclaim policy. Controllers watch the CR and `.owns()` Secrets,
ConfigMaps, StatefulSets and Services, so a hand-edited child is corrected
without waiting for the next resync. Errors log and requeue with backoff.
Telemetry is `tracing` JSON on stdout plus `/healthz`, `/readyz` and `/metrics`
on `:8080`.

## Monitoring

The operator exposes Prometheus metrics on `:8080/metrics`, and `deploy/operator`
ships a Service for it. Scraping is opt-in and lives in a separate kustomize
component, so neither the base nor the operator overlay needs the Prometheus
CRDs to render or apply. To turn it on, add to `deploy/operator/kustomization.yaml`:

```yaml
components:
  - ../components/metrics
```

Cluster-level metrics come from the exporter sidecar: set `metrics.enabled: true`
and Prometheus can scrape `<name>-metrics` (port 9187).

## Development

```sh
make lint       # cargo fmt --check + cargo clippy --all-targets -- -D warnings
make test       # unit tests; the builders are pure, so no cluster is needed
make crd        # regenerate deploy/base/crd.yaml from the Rust types
make docker     # build the operator image
make kind-e2e   # the end-to-end test
```

`deploy/base/crd.yaml` is **generated**, not hand-written: it is the CRD
serialized as pretty JSON, which is also valid YAML, so diffs stay readable and
never reflow comments. Change the types in `src/api.rs`, then run `make crd` and
commit the result; CI fails if the two drift.

Unit tests cover every builder by fixture (exact names, labels, ownerReferences,
rendered conf and hba, init-container branching, defaults, parameter merge
precedence) and never need a cluster. The end-to-end test in `hack/test-kind.sh`
is the only thing that talks to a cluster, and it only ever talks to its own.
