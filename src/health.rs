use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use prometheus::Encoder;
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};

use crate::dispatch::DispatchEvent;
use crate::metrics::Metrics;
use crate::shutdown::ShutdownPhase;

/// The status while the circuit of every backend is open.
pub const UNAVAILABLE: &str = "unavailable";

/// Snapshot of multiplexer health, returned to /health.
#[derive(Debug, Serialize)]
pub struct HealthSnapshot {
    pub status: &'static str,
    pub backends: Vec<BackendHealth>,
    pub queue_depth: usize,
    pub active_streams: usize,
    pub active_connections: i64,
}

#[derive(Debug, Serialize)]
pub struct BackendHealth {
    pub addr: String,
    pub state: String,
    pub ttfc_ewma_ms: f64,
    pub error_rate: f64,
    pub total_requests: u64,
    pub consecutive_failures: u32,
    pub circuit: String,
}

#[derive(Clone)]
struct AppState {
    dispatch_tx: mpsc::Sender<DispatchEvent>,
    metrics: Arc<Metrics>,
    phase_rx: watch::Receiver<ShutdownPhase>,
}

/// Run the HTTP server for /health and /metrics.
pub async fn run_http_server(
    listener: TcpListener,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
    metrics: Arc<Metrics>,
    phase_rx: watch::Receiver<ShutdownPhase>,
) {
    let state = AppState {
        dispatch_tx,
        metrics,
        phase_rx,
    };

    let app = Router::new()
        .route("/health", get(health_handler))
        .route("/metrics", get(metrics_handler))
        .with_state(state);

    if let Ok(addr) = listener.local_addr() {
        tracing::info!("HTTP server listening on {addr} (/health, /metrics)");
    }

    if let Err(e) = axum::serve(listener, app).await {
        tracing::error!("axum server error: {e}");
    }
}

async fn health_handler(State(state): State<AppState>) -> Response {
    if matches!(*state.phase_rx.borrow(), ShutdownPhase::Draining) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "status": "draining" })),
        )
            .into_response();
    }

    // One limit for the way in and the answer: the channel of a dispatcher that
    // is behind may be full.
    let (tx, rx) = oneshot::channel();
    let query = async {
        let sent = state.dispatch_tx.send(DispatchEvent::QueryHealth(tx)).await;
        sent.ok()?;
        rx.await.ok()
    };
    match tokio::time::timeout(Duration::from_secs(2), query).await {
        Ok(Some(snapshot)) => {
            let code = match snapshot.status {
                UNAVAILABLE => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::OK,
            };
            (code, Json(snapshot)).into_response()
        }
        Ok(None) => (StatusCode::SERVICE_UNAVAILABLE, "dispatcher gone").into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "health query timed out").into_response(),
    }
}

async fn metrics_handler(State(state): State<AppState>) -> Response {
    let encoder = prometheus::TextEncoder::new();
    let metric_families = state.metrics.registry.gather();
    let mut buffer = Vec::new();
    if let Err(e) = encoder.encode(&metric_families, &mut buffer) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("encode error: {e}"),
        )
            .into_response();
    }

    (
        StatusCode::OK,
        [("Content-Type", encoder.format_type())],
        buffer,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::Dispatcher;
    use crate::forward::ForwardOutcome;
    use crate::test_support::{TwoInFlight, config};
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    /// The status code and the JSON of `GET /health`.
    async fn get_health(
        phase: ShutdownPhase,
        dispatch_tx: mpsc::Sender<DispatchEvent>,
    ) -> (StatusCode, Value) {
        let state = AppState {
            dispatch_tx,
            metrics: Arc::new(Metrics::new().unwrap()),
            phase_rx: watch::channel(phase).1,
        };
        let app = Router::new()
            .route("/health", get(health_handler))
            .with_state(state);
        let request = Request::builder().uri("/health").body(Body::empty());
        let response = app.oneshot(request.unwrap()).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 4096).await;
        (status, serde_json::from_slice(&body.unwrap()).unwrap())
    }

    #[tokio::test]
    async fn health_returns_503_during_draining() {
        let (dispatch_tx, _dispatch_rx) = mpsc::channel(8);
        let (code, body) = get_health(ShutdownPhase::Draining, dispatch_tx).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, json!({"status": "draining"}));
    }

    /// A dispatcher that does not even take the query: its channel is full.
    #[tokio::test(start_paused = true)]
    async fn health_gives_up_on_a_dispatcher_whose_channel_is_full() {
        let (dispatch_tx, _dispatch_rx) = mpsc::channel(1);
        let filler = DispatchEvent::ForceCancelAll;
        dispatch_tx.try_send(filler).ok().unwrap();
        let state = AppState {
            dispatch_tx,
            metrics: Arc::new(Metrics::new().unwrap()),
            phase_rx: watch::channel(ShutdownPhase::Running).1,
        };
        let begun = tokio::time::Instant::now();
        let response = health_handler(State(state)).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(begun.elapsed(), Duration::from_secs(2));
    }

    #[tokio::test]
    async fn health_is_ok_until_the_circuit_of_every_backend_is_open() {
        let mut mux = TwoInFlight::new(|c| c.circuit_threshold = 1).await;
        let mut circuits = ["closed", "closed"];
        for (failing, code, status) in [
            (None, StatusCode::OK, "ok"),
            (Some(0), StatusCode::OK, "ok"),
            (Some(1), StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        ] {
            if let Some(backend) = failing {
                mux.end(backend, ForwardOutcome::BackendCrashed);
                circuits[backend] = "open";
            }
            let (got, body) = get_health(ShutdownPhase::Running, mux.dispatch_tx.clone()).await;
            assert_eq!((got, &body["status"]), (code, &json!(status)), "{body}");
            let shown = [0, 1].map(|i| body["backends"][i]["circuit"].clone());
            assert_eq!(shown, circuits);

            // Every field of the README's example, and no other.
            let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
            let top = [
                "active_connections",
                "active_streams",
                "backends",
                "queue_depth",
                "status",
            ];
            assert_eq!(keys(&body), top);
            let backend = [
                "addr",
                "circuit",
                "consecutive_failures",
                "error_rate",
                "state",
                "total_requests",
                "ttfc_ewma_ms",
            ];
            assert_eq!(keys(&body["backends"][1]), backend);
        }
    }

    /// The names, labels and buckets that the README lists, and all at 0 but the
    /// state in which a backend starts.
    #[tokio::test]
    async fn metrics_show_every_series_from_the_start() {
        let addrs = ["127.0.0.1:9100", "127.0.0.1:9101"];
        let metrics = Arc::new(Metrics::new().unwrap());
        let config = config(addrs.map(|addr| addr.parse().unwrap()).to_vec());
        let dispatcher = Dispatcher::new(config, metrics.clone());
        let state = AppState {
            dispatch_tx: dispatcher.sender(),
            metrics,
            phase_rx: watch::channel(ShutdownPhase::Running).1,
        };
        let response = metrics_handler(State(state)).await;
        let body = axum::body::to_bytes(response.into_body(), 1 << 16).await;
        let text = String::from_utf8(body.unwrap().to_vec()).unwrap();

        let mut expected = Vec::new();
        for status in ["success", "error", "cancelled", "retry"] {
            expected.push(format!("mux_requests_total{{status=\"{status}\"}} 0"));
        }
        let ttfc = &["0.1", "0.25", "0.5", "1", "2.5", "5", "+Inf"][..];
        let forward = &[
            "0.0001", "0.0005", "0.001", "0.002", "0.005", "0.01", "0.025", "0.1", "0.5", "2.5",
            "+Inf",
        ];
        for (name, buckets) in [("ttfc", ttfc), ("chunk_forward", forward)] {
            for le in buckets {
                expected.push(format!("mux_{name}_seconds_bucket{{le=\"{le}\"}} 0"));
            }
            expected.push(format!("mux_{name}_seconds_sum 0"));
            expected.push(format!("mux_{name}_seconds_count 0"));
        }
        for name in [
            "queue_depth",
            "active_streams",
            "active_connections",
            "backpressure_drops_total",
            "shutdown_force_cancelled_total",
        ] {
            expected.push(format!("mux_{name} 0"));
        }
        for addr in addrs {
            for (state, value) in [
                ("ready", 0),
                ("busy", 0),
                ("circuit_open", 0),
                ("connecting", 0),
                ("draining", 0),
                ("disconnected", 1),
            ] {
                let labels = format!("backend=\"{addr}\",state=\"{state}\"");
                expected.push(format!("mux_backend_state{{{labels}}} {value}"));
            }
        }
        expected.sort();
        let mut series: Vec<_> = text.lines().filter(|l| !l.starts_with('#')).collect();
        series.sort();
        assert_eq!(series, expected);

        let help = "# HELP mux_shutdown_force_cancelled_total ";
        let help = text.lines().find(|l| l.starts_with(help));
        assert!(help.unwrap().contains("queued"), "{help:?}");
    }
}
