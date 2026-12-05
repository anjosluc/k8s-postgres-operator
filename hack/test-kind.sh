#!/usr/bin/env bash
# End-to-end test for postgres-operator on a throwaway kind cluster.
#
#   ./hack/test-kind.sh            # host mode (default)
#   ./hack/test-kind.sh --image    # in-cluster mode, running the built image
#   KEEP=1 ./hack/test-kind.sh     # leave the cluster up for debugging
#
# Host mode runs the operator as a local process against the kind API server.
# Image mode builds the Dockerfile and loads it into the cluster. Prefer host
# mode locally: behind an SSL-inspecting corporate proxy, cargo inside
# rust:bookworm cannot verify the inspected certificate chain, so the image
# build fails on the first crates.io fetch while the network is fine for a host
# build. CI builds the image on a clean network.
#
# The cluster is named pgop-e2e and is deleted on exit. The script writes only
# to a temporary kubeconfig plus target/, and restores your kubectl context.
set -euo pipefail

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
CLUSTER_NAME="${CLUSTER_NAME:-pgop-e2e}"
NAMESPACE="${NAMESPACE:-demo}"
OPERATOR_NAMESPACE="${OPERATOR_NAMESPACE:-postgres-operator}"
OPERATOR_IMAGE="${OPERATOR_IMAGE:-postgres-operator:dev}"
CRD_NAME="postgresclusters.postgres.gympass.com"
LABEL_CLUSTER="postgres.gympass.com/cluster"
# The dots in the label key must be escaped for jsonpath to see one key.
JSONPATH_ROLE='jsonpath={.metadata.labels.postgres\.gympass\.com/role}'
# How long a cluster may take to report Ready. Cold postgres image pulls and
# initdb dominate this; the HA cluster pays them once and reuses the image.
CLUSTER_READY_TIMEOUT="${CLUSTER_READY_TIMEOUT:-420s}"
# Host mode pays a release build before the port opens.
HEALTHZ_TIMEOUT="${HEALTHZ_TIMEOUT:-1200}"
# The workspace kind-config.yml is a 3-node zone-labelled cluster for topology
# tests; a single-node kind cluster is enough here. Set KIND_CONFIG to override.
KIND_CONFIG="${KIND_CONFIG:-}"

MODE="host"
KEEP="${KEEP:-0}"
CLUSTER_CREATED=""
OPERATOR_PID=""
OPERATOR_LOG="${OPERATOR_LOG:-$REPO_ROOT/target/e2e-operator.log}"
KIND_KUBECONFIG=""
ORIGINAL_KUBECONFIG="${KUBECONFIG:-}"
ORIGINAL_CONTEXT=""
CHECKS=0
FAILURES=0

# --- reporting ---------------------------------------------------------------

log() { printf '\n==> %s\n' "$*"; }

pass() {
  CHECKS=$((CHECKS + 1))
  printf 'PASS  %s\n' "$1"
}

fail() {
  CHECKS=$((CHECKS + 1))
  FAILURES=$((FAILURES + 1))
  printf 'FAIL  %s\n' "$1"
}

# fail_if <description> <command...>: pass when the command exits 0.
fail_if() {
  local desc="$1"
  shift
  if "$@" >/dev/null 2>&1; then pass "$desc"; else fail "$desc"; fi
}

# fail_unless_absent <description> <get-args...>: pass when kubectl finds nothing.
fail_unless_absent() {
  local desc="$1"
  shift
  if ! kubectl "$@" >/dev/null 2>&1; then pass "$desc"; else fail "$desc"; fi
}

die() {
  printf '\nERROR: %s\n' "$*" >&2
  exit 2
}

usage() {
  sed -n '2,16p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

parse_args() {
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --image) MODE="image" ;;
      --host) MODE="host" ;;
      --keep) KEEP=1 ;;
      -h | --help)
        usage
        exit 0
        ;;
      *) die "unknown argument: $1 (try --help)" ;;
    esac
    shift
  done
}

# --- teardown ----------------------------------------------------------------

restore_kubeconfig() {
  if [[ -n "$ORIGINAL_KUBECONFIG" ]]; then
    export KUBECONFIG="$ORIGINAL_KUBECONFIG"
  else
    unset KUBECONFIG
  fi
  if [[ -n "$ORIGINAL_CONTEXT" ]] &&
    kubectl config get-contexts -o name 2>/dev/null | grep -Fxq "$ORIGINAL_CONTEXT"; then
    kubectl config use-context "$ORIGINAL_CONTEXT" >/dev/null 2>&1 ||
      printf 'WARNING: could not restore kubectl context %s\n' "$ORIGINAL_CONTEXT" >&2
  fi
}

stop_operator() {
  [[ -n "$OPERATOR_PID" ]] || return 0
  # `cargo run` is a parent process: its child is the operator itself, so the
  # whole subtree has to go.
  pkill -TERM -P "$OPERATOR_PID" >/dev/null 2>&1 || true
  kill -TERM "$OPERATOR_PID" >/dev/null 2>&1 || true
  local waited=0
  while kill -0 "$OPERATOR_PID" >/dev/null 2>&1 && ((waited < 10)); do
    sleep 1
    waited=$((waited + 1))
  done
  pkill -KILL -P "$OPERATOR_PID" >/dev/null 2>&1 || true
  kill -KILL "$OPERATOR_PID" >/dev/null 2>&1 || true
  # Last resort for an orphaned binary started by an earlier interrupted run.
  pkill -KILL -f "$REPO_ROOT/target/release/postgres-operator" >/dev/null 2>&1 || true
  OPERATOR_PID=""
}

cleanup() {
  local status=$?
  trap - EXIT INT TERM
  stop_operator
  if [[ "$KEEP" == "1" ]]; then
    printf '\nKEEP set: leaving cluster %s running (kind delete cluster --name %s)\n' \
      "$CLUSTER_NAME" "$CLUSTER_NAME"
    [[ -z "$KIND_KUBECONFIG" ]] || printf 'kubeconfig: %s\n' "$KIND_KUBECONFIG"
    KIND_KUBECONFIG=""
  elif [[ -n "$CLUSTER_CREATED" ]]; then
    # A failed delete must be visible: a leaked kind cluster is real state.
    kind delete cluster --name "$CLUSTER_NAME" >/dev/null 2>&1 ||
      printf 'WARNING: could not delete %s; run: kind delete cluster --name %s\n' \
        "$CLUSTER_NAME" "$CLUSTER_NAME" >&2
  fi
  restore_kubeconfig
  if [[ -n "$KIND_KUBECONFIG" ]]; then
    rm -f "$KIND_KUBECONFIG"
    KIND_KUBECONFIG=""
  fi
  printf '\n%d checks, %d failures (%ds)\n' "$CHECKS" "$FAILURES" \
    "$((SECONDS - START_SECONDS))"
  exit "$status"
}

# --- setup -------------------------------------------------------------------

require_tools() {
  local tool
  for tool in kind kubectl curl; do
    command -v "$tool" >/dev/null 2>&1 || die "$tool is not installed"
  done
  if [[ "$MODE" == "image" ]]; then
    command -v docker >/dev/null 2>&1 || die "docker is not installed"
  else
    command -v cargo >/dev/null 2>&1 || die "cargo is not installed"
  fi
}

save_kube_state() {
  CLUSTER_CREATED=""
  # Never act on the wrong cluster: kind switches the current context on create.
  ORIGINAL_CONTEXT="$(kubectl config current-context 2>/dev/null || true)"
  printf 'kubectl context before this run: %s\n' "${ORIGINAL_CONTEXT:-<none>}"
  trap cleanup EXIT
  trap 'cleanup' INT TERM
}

create_cluster() {
  log "Creating kind cluster $CLUSTER_NAME"
  if kind get clusters 2>/dev/null | grep -Fxq "$CLUSTER_NAME"; then
    die "cluster $CLUSTER_NAME already exists; delete it or set CLUSTER_NAME"
  fi
  # Create straight into the private kubeconfig: `kind create` otherwise
  # sets its context in the ambient one, leaving the user's current-context
  # pointing at a dead cluster after cleanup.
  KIND_KUBECONFIG="$(mktemp -t pgop-e2e-kubeconfig)"
  if [[ -n "$KIND_CONFIG" ]]; then
    kind create cluster --name "$CLUSTER_NAME" --config "$KIND_CONFIG" --wait 120s \
      --kubeconfig "$KIND_KUBECONFIG"
  else
    kind create cluster --name "$CLUSTER_NAME" --wait 120s \
      --kubeconfig "$KIND_KUBECONFIG"
  fi
  CLUSTER_CREATED="$CLUSTER_NAME"

  # Work from a private kubeconfig so no kubectl call can reach a real cluster,
  # whatever the ambient context says.
  export KUBECONFIG="$KIND_KUBECONFIG"
}

install_platform() {
  log "Installing the CRD and operator RBAC"
  kubectl apply -k "$REPO_ROOT/deploy/base"
  kubectl wait --for=condition=Established "crd/$CRD_NAME" --timeout=120s
  kubectl create namespace "$NAMESPACE" --dry-run=client -o yaml | kubectl apply -f -
}

start_operator_host() {
  log "Starting the operator on the host (log: $OPERATOR_LOG)"
  if curl -fsS -o /dev/null --max-time 2 http://127.0.0.1:8080/healthz; then
    die "something already answers on 127.0.0.1:8080; stop it and re-run"
  fi
  mkdir -p "$REPO_ROOT/target"
  (
    cd "$REPO_ROOT"
    exec env KUBECONFIG="$KIND_KUBECONFIG" RUST_LOG="${RUST_LOG:-info}" \
      cargo run --release
  ) >"$OPERATOR_LOG" 2>&1 &
  OPERATOR_PID=$!

  local waited=0
  until curl -fsS -o /dev/null --max-time 2 http://127.0.0.1:8080/healthz; do
    kill -0 "$OPERATOR_PID" >/dev/null 2>&1 || {
      tail -n 30 "$OPERATOR_LOG" >&2
      die "the operator exited before becoming healthy (log above)"
    }
    ((waited < HEALTHZ_TIMEOUT)) || {
      tail -n 30 "$OPERATOR_LOG" >&2
      die "the operator did not serve /healthz within ${HEALTHZ_TIMEOUT}s (log above)"
    }
    sleep 5
    waited=$((waited + 5))
  done
  printf 'operator healthy after %ds; log: %s\n' "$waited" "$OPERATOR_LOG"
}

install_operator_image() {
  log "Building $OPERATOR_IMAGE and loading it into the cluster"
  docker build -t "$OPERATOR_IMAGE" "$REPO_ROOT"
  kind load docker-image "$OPERATOR_IMAGE" --name "$CLUSTER_NAME"

  log "Deploying the operator"
  kubectl apply -k "$REPO_ROOT/deploy/operator"
  kubectl -n "$OPERATOR_NAMESPACE" rollout status \
    deployment/postgres-operator --timeout=300s
}

# --- assertions --------------------------------------------------------------

# Run SQL on the primary and print the single scalar it returns.
pg_scalar() {
  local pod="$1" sql="$2" db="${3:-postgres}"
  kubectl -n "$NAMESPACE" exec "$pod" -c postgres -- \
    psql -U postgres -d "$db" -tAc "$sql" 2>/dev/null | tr -d '[:space:]'
}

# scalar_is <description> <pod> <sql> <expected> [db]: polled, because a just-Ready
# pod may still be settling (the walsender registers a moment after start).
scalar_is() {
  local desc="$1" pod="$2" sql="$3" expected="$4" db="${5:-postgres}" actual="" attempt
  for attempt in 1 2 3 4 5 6; do
    actual="$(pg_scalar "$pod" "$sql" "$db" || true)"
    [[ "$actual" == "$expected" ]] && break
    sleep 5
  done
  if [[ "$actual" == "$expected" ]]; then
    pass "$desc"
  else
    fail "$desc (got '${actual:-nothing}', want '$expected')"
  fi
}

count_is() {
  local desc="$1" expected="$2" actual="$3"
  if [[ "$actual" == "$expected" ]]; then
    pass "$desc"
  else
    fail "$desc (got '${actual:-0}', want '$expected')"
  fi
}

# Ready endpoints across the EndpointSlices of one Service. In an EndpointSlice
# the conditions sit on the endpoint and addresses are plain strings inside it,
# and kubectl's jsonpath does not do nested ranges - hence one slice per call.
ready_endpoints() {
  local service="$1" ready=0 slice state
  # kubectl's jsonpath output carries no trailing newline, so without the
  # `|| [[ -n ... ]]` guard `read` silently drops the last slice name.
  while IFS= read -r slice || [[ -n "$slice" ]]; do
    [[ -n "$slice" ]] || continue
    for state in $(kubectl -n "$NAMESPACE" get endpointslice "$slice" \
      -o 'jsonpath={.endpoints[*].conditions.ready}' 2>/dev/null); do
      [[ "$state" == "true" ]] && ready=$((ready + 1))
    done
  done < <(kubectl -n "$NAMESPACE" get endpointslice \
    -l "kubernetes.io/service-name=$service" \
    -o 'jsonpath={.items[*].metadata.name}' 2>/dev/null | tr ' ' '\n')
  printf '%s' "$ready"
}

# Pods whose exporter container is ready, counted one pod at a time: kubectl's
# jsonpath handles a single filter reliably, nested ranges over status less so.
ready_exporters() {
  local name="$1" replicas="$2" ready=0 ordinal state
  for ((ordinal = 0; ordinal < replicas; ordinal++)); do
    state="$(kubectl -n "$NAMESPACE" get pod "$name-$ordinal" \
      -o 'jsonpath={.status.containerStatuses[?(@.name=="metrics")].ready}' 2>/dev/null || true)"
    [[ "$state" == "true" ]] && ready=$((ready + 1))
  done
  printf '%s' "$ready"
}

assert_cluster() {
  local name="$1" replicas="$2" metrics="$3"
  local primary="${name}-0"

  log "Asserting cluster $name ($replicas pods, metrics=$metrics)"

  fail_if "[$name] $replicas pods Ready" \
    kubectl -n "$NAMESPACE" wait --for=condition=Ready pods \
    -l "$LABEL_CLUSTER=$name" --timeout=120s

  # A restart means the one-shot bootstrap died mid-replay (ON_ERROR_STOP)
  # and the pod came back half-initialised: Ready, but missing grants.
  local ordinal restarts
  for ((ordinal = 0; ordinal < replicas; ordinal++)); do
    restarts="$(kubectl -n "$NAMESPACE" get pod "$name-$ordinal" \
      -o 'jsonpath={.status.containerStatuses[?(@.name=="postgres")].restartCount}' 2>/dev/null || true)"
    count_is "[$name] $name-$ordinal never restarted" "0" "${restarts:-unreadable}"
  done

  fail_if "[$name] pg_isready succeeds on the primary" \
    kubectl -n "$NAMESPACE" exec "$primary" -c postgres -- pg_isready -U postgres

  scalar_is "[$name] bootstrap database orders exists" \
    "$primary" "SELECT 1 FROM pg_database WHERE datname='orders'" "1"

  local streaming=$((replicas - 1))
  if ((streaming > 0)); then
    scalar_is "[$name] primary streams to $streaming replicas" \
      "$primary" "SELECT count(*) FROM pg_stat_replication" "$streaming"
  fi

  assert_user_writes "$name" "$primary"

  count_is "[$name] primary Service has exactly 1 ready endpoint" \
    "1" "$(ready_endpoints "$name")"

  if [[ "$metrics" == "yes" ]]; then
    fail_if "[$name] metrics Service exists" \
      kubectl -n "$NAMESPACE" get service "$name-metrics"
    count_is "[$name] exporter container ready on all $replicas pods" \
      "$replicas" "$(ready_exporters "$name" "$replicas")"
  else
    fail_unless_absent "[$name] no metrics Service while metrics are off" \
      -n "$NAMESPACE" get service "$name-metrics"
  fi
}

# The generated credentials must actually work, over TCP, from another container
# in the pod: a trust-any local hba line would hide a broken scram setup.
assert_user_writes() {
  local name="$1" primary="$2" user="orders_app"
  # The Secret name sanitizes `_` to `-`; the PostgreSQL role keeps the underscore.
  local secret="$name-${user//_/-}" sql password

  local encoded
  encoded="$(kubectl -n "$NAMESPACE" get secret "$secret" \
    -o jsonpath='{.data.password}' 2>/dev/null || true)"
  if [[ -z "$encoded" ]]; then
    fail "[$name] user Secret $secret exists with a password"
    return
  fi
  pass "[$name] user Secret $secret exists with a password"

  password="$(printf '%s' "$encoded" | base64 -d 2>/dev/null || true)"
  if [[ -z "$password" ]]; then
    fail "[$name] user Secret password decodes"
    return
  fi
  pass "[$name] user Secret password decodes"

  local host="$name.$NAMESPACE.svc"
  sql="CREATE TABLE IF NOT EXISTS e2e_probe(t text); INSERT INTO e2e_probe VALUES ('ok');"
  fail_if "[$name] $user authenticates and writes through Service $host" \
    kubectl -n "$NAMESPACE" exec "$primary" -c postgres -- \
    env "PGPASSWORD=$password" psql -h "$host" -U "$user" -d orders -v ON_ERROR_STOP=1 -qc "$sql"

  scalar_is "[$name] the probe row landed in orders" \
    "$primary" "SELECT count(*) > 0 FROM e2e_probe" "t" orders
}

assert_role_labels() {
  local name="$1" replicas="$2" ordinal pod role
  log "Asserting pod role labels on $name"

  role="$(kubectl -n "$NAMESPACE" get pod "$name-0" -o "$JSONPATH_ROLE" 2>/dev/null || true)"
  count_is "[$name] $name-0 is labelled role=primary" "primary" "$role"

  for ((ordinal = 1; ordinal < replicas; ordinal++)); do
    pod="$name-$ordinal"
    role="$(kubectl -n "$NAMESPACE" get pod "$pod" -o "$JSONPATH_ROLE" 2>/dev/null || true)"
    count_is "[$name] $pod is labelled role=replica" "replica" "$role"
  done
}

# --- cluster lifecycle under test --------------------------------------------

# children_of <cluster>: every child the operator is expected to have created.
children_of() {
  local name="$1" metrics="$2"
  printf '%s\n' \
    "statefulset/$name" \
    "service/$name" \
    "service/$name-headless" \
    "configmap/$name-config" \
    "secret/$name-superuser" \
    "secret/$name-replication" \
    "secret/$name-orders-app"
  if [[ "$metrics" == "yes" ]]; then
    printf '%s\n' "service/$name-metrics"
  fi
}

assert_garbage_collected() {
  local name="$1" metrics="$2" child
  log "Deleting $name and asserting ownerReference garbage collection"

  kubectl -n "$NAMESPACE" delete postgrescluster "$name" --wait=true --timeout=180s \
    >/dev/null 2>&1 || fail "[$name] deletion completed"

  # GC is asynchronous: give it a minute before calling a leftover a leak.
  sleep 5
  while IFS= read -r child; do
    local attempt=0
    while kubectl -n "$NAMESPACE" get "$child" >/dev/null 2>&1 && ((attempt < 12)); do
      sleep 5
      attempt=$((attempt + 1))
    done
    if kubectl -n "$NAMESPACE" get "$child" >/dev/null 2>&1; then
      fail "[$name] $child was garbage collected"
    else
      pass "[$name] $child was garbage collected"
    fi
  done < <(children_of "$name" "$metrics")

  if kubectl -n "$NAMESPACE" wait --for=delete pods \
    -l "$LABEL_CLUSTER=$name" --timeout=120s >/dev/null 2>&1; then
    pass "[$name] pods are gone"
  else
    fail "[$name] pods are gone"
  fi
}

exercise_cluster() {
  local file="$1" name="$2" replicas="$3" metrics="$4"

  log "Applying examples/$file"
  kubectl apply -f "$REPO_ROOT/examples/$file"

  if ! kubectl -n "$NAMESPACE" wait --for=condition=Ready \
    "postgrescluster/$name" --timeout="$CLUSTER_READY_TIMEOUT"; then
    fail "[$name] reached Ready within $CLUSTER_READY_TIMEOUT"
    kubectl -n "$NAMESPACE" describe "postgrescluster/$name" >&2 || true
    kubectl -n "$NAMESPACE" get pods -l "$LABEL_CLUSTER=$name" >&2 || true
  else
    pass "[$name] reached Ready within $CLUSTER_READY_TIMEOUT"
  fi

  assert_cluster "$name" "$replicas" "$metrics"
  assert_role_labels "$name" "$replicas"
  assert_garbage_collected "$name" "$metrics"
}

# --- main --------------------------------------------------------------------

main() {
  parse_args "$@"
  require_tools
  save_kube_state

  log "postgres-operator e2e ($MODE mode, cluster $CLUSTER_NAME)"
  create_cluster
  install_platform

  if [[ "$MODE" == "image" ]]; then
    install_operator_image
  else
    start_operator_host
  fi

  exercise_cluster cluster-single.yaml single 1 no
  exercise_cluster cluster-ha.yaml ha 3 yes

  if ((FAILURES > 0)); then
    printf '\n%s\n' "e2e FAILED: $FAILURES of $CHECKS checks failed"
    exit 1
  fi
  printf '\n%s\n' "e2e PASSED: $CHECKS checks"
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
  START_SECONDS=$SECONDS
  main "$@"
fi
