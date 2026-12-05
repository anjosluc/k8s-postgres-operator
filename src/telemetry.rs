//! Telemetry: JSON logs to stdout, the metrics facade recorder, and the
//! health/metrics HTTP server.
//!
//! The address and paths are a contract with the deploy manifests: HTTP on
//! `0.0.0.0:8080`, serving `/healthz`, `/readyz` and `/metrics`.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use axum::{
    extract::State,
    http::{header::CONTENT_TYPE, StatusCode},
    response::IntoResponse,
    routing::get,
    Router,
};
use metrics_exporter_prometheus::{BuildError, PrometheusBuilder, PrometheusHandle};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

/// Pinned by the deploy manifests; changing it breaks the probes.
pub const LISTEN_ADDR: &str = "0.0.0.0:8080";

/// JSON logs, level from `RUST_LOG` and `info` by default.
pub fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(filter)
        .with_writer(std::io::stdout)
        .init();
}

/// Installs the Prometheus recorder as the global `metrics` recorder.
/// Everything recorded through the facade, ours or a dependency's, shows up
/// on `/metrics`.
pub fn install_metrics_recorder() -> Result<PrometheusHandle, BuildError> {
    PrometheusBuilder::new().install_recorder()
}

/// Binds the telemetry port and serves it until the process exits.
///
/// Binding here (not inside the task) lets startup fail fast on a port
/// conflict instead of silently running without telemetry.
pub async fn spawn_server(
    metrics: PrometheusHandle,
    ready: Arc<AtomicBool>,
) -> Result<(), std::io::Error> {
    let listener = TcpListener::bind(LISTEN_ADDR).await?;
    let app = Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(render_metrics))
        .with_state(ServerState { metrics, ready });
    tracing::info!(addr = LISTEN_ADDR, "telemetry server listening");
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::error!(%err, "telemetry server failed");
        }
    });
    Ok(())
}

#[derive(Clone)]
struct ServerState {
    metrics: PrometheusHandle,
    ready: Arc<AtomicBool>,
}

async fn healthz() -> &'static str {
    "ok"
}

async fn readyz(State(state): State<ServerState>) -> impl IntoResponse {
    if state.ready.load(Ordering::Relaxed) {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "controller not running")
    }
}

async fn render_metrics(State(state): State<ServerState>) -> impl IntoResponse {
    (
        [(CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
        state.metrics.render(),
    )
}
