//! Prints the PostgresCluster CRD manifest to stdout as pretty JSON (valid
//! YAML). Regenerate `deploy/base/crd.yaml` with:
//! `cargo run --example crd-gen > deploy/base/crd.yaml`

use kube::core::CustomResourceExt;
use postgres_operator::api::PostgresCluster;

fn main() {
    println!(
        "{}",
        serde_json::to_string_pretty(&PostgresCluster::crd()).expect("crd serializes")
    );
}
