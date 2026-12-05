//! postgres-operator: reconciles `PostgresCluster` resources into running
//! PostgreSQL clusters (fixed primary at pod 0, streaming replicas).

mod controller;
mod telemetry;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use kube::core::CustomResourceExt;
use postgres_operator::api::PostgresCluster;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    telemetry::init_tracing();
    let metrics = telemetry::install_metrics_recorder()?;
    let ready = Arc::new(AtomicBool::new(false));
    telemetry::spawn_server(metrics, ready.clone()).await?;

    // Works in-cluster (service account) and locally (KUBECONFIG).
    let config = kube::Config::infer().await.map_err(|err| {
        format!("cannot load kube client config (in-cluster or KUBECONFIG): {err}")
    })?;
    let client = kube::Client::try_from(config)?;

    // Without the CRD the watch would back off silently forever; say it once.
    if !controller::crd_is_installed(&client).await? {
        return Err(format!(
            "CRD {} is not installed: apply it with `kubectl apply -f deploy/base/crd.yaml` \
             (regenerate that file with `cargo run --example crd-gen`)",
            PostgresCluster::crd_name()
        )
        .into());
    }

    tracing::info!("starting postgres-operator controller");
    ready.store(true, Ordering::Relaxed);
    controller::run(client).await;
    tracing::info!("postgres-operator shut down");
    Ok(())
}
