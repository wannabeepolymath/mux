use prometheus::{
    Histogram, HistogramOpts, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, Opts, Registry,
};

use crate::backend::circuit::CircuitState;
use crate::backend::connection::BackendConn;

/// All Prometheus metrics exposed by the multiplexer.
pub struct Metrics {
    pub registry: Registry,

    /// Every `start` counts once, by how it ended: "success", "error" (also if it
    /// was rejected), or "cancelled" if its client cancelled it or left before
    /// that. "retry" counts each new attempt after a failed one, in addition.
    pub requests_total: IntCounterVec,

    /// From the arrival of a request that succeeded to the first chunk of the
    /// attempt that did, in seconds: with its wait and its failed attempts.
    pub ttfc_seconds: Histogram,

    /// From the read of a chunk from the backend to the end of its write to the
    /// client, in seconds. Chunks that are dropped do not count.
    pub chunk_forward_seconds: Histogram,

    /// Current depth of the global request queue.
    pub queue_depth: IntGauge,

    /// Number of requests in flight whose client still waits for them.
    pub active_streams: IntGauge,

    /// Per-backend state gauge. Labels: backend (addr), state.
    /// Value is 1 if backend is currently in that state, 0 otherwise. An open
    /// circuit shows as "circuit_open" instead of the connection's state.
    pub backend_state: IntGaugeVec,

    /// Number of connected client WebSocket sessions.
    pub active_connections: IntGauge,

    /// Lifetime count of audio chunks dropped due to per-stream backpressure
    /// (slow consumer + buffer at cap).
    pub backpressure_drops_total: IntCounter,

    /// Lifetime count of in-flight streams force-cancelled because the
    /// graceful-shutdown deadline expired. Should normally be 0.
    pub shutdown_force_cancelled_total: IntCounter,
}

/// The value of `mux_backend_state` while a backend's circuit is open.
const CIRCUIT_OPEN: &str = "circuit_open";

/// All states a backend can be shown in. The metrics endpoint emits a gauge for each
/// (addr, state) pair so consumers can count by state in queries.
const BACKEND_STATES: [&str; 6] = [
    "connecting",
    "ready",
    "busy",
    "draining",
    "disconnected",
    CIRCUIT_OPEN,
];

impl Metrics {
    pub fn new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();

        let requests_total = IntCounterVec::new(
            Opts::new("mux_requests_total", "Total requests by terminal status"),
            &["status"],
        )?;
        registry.register(Box::new(requests_total.clone()))?;

        let ttfc_seconds = Histogram::with_opts(
            HistogramOpts::new(
                "mux_ttfc_seconds",
                "Time from a request to its first chunk in seconds, with its wait and retries",
            )
            .buckets(vec![0.1, 0.25, 0.5, 1.0, 2.5, 5.0]),
        )?;
        registry.register(Box::new(ttfc_seconds.clone()))?;

        let chunk_forward_seconds = Histogram::with_opts(
            HistogramOpts::new(
                "mux_chunk_forward_seconds",
                "Time from the read of a chunk to the end of its write to the client \
                 in seconds, with any wait for a slow client",
            )
            .buckets(vec![
                0.0001, 0.0005, 0.001, 0.002, 0.005, 0.01, 0.025, 0.1, 0.5, 2.5,
            ]),
        )?;
        registry.register(Box::new(chunk_forward_seconds.clone()))?;

        let queue_depth = IntGauge::with_opts(Opts::new(
            "mux_queue_depth",
            "Current depth of the global request queue",
        ))?;
        registry.register(Box::new(queue_depth.clone()))?;

        let active_streams = IntGauge::with_opts(Opts::new(
            "mux_active_streams",
            "Number of requests in flight for a client",
        ))?;
        registry.register(Box::new(active_streams.clone()))?;

        let backend_state = IntGaugeVec::new(
            Opts::new(
                "mux_backend_state",
                "Per-backend state (1 if active, 0 otherwise)",
            ),
            &["backend", "state"],
        )?;
        registry.register(Box::new(backend_state.clone()))?;

        let active_connections = IntGauge::with_opts(Opts::new(
            "mux_active_connections",
            "Number of client WebSocket connections currently open",
        ))?;
        registry.register(Box::new(active_connections.clone()))?;

        let backpressure_drops_total = IntCounter::with_opts(Opts::new(
            "mux_backpressure_drops_total",
            "Audio chunks dropped due to per-stream backpressure (slow consumer)",
        ))?;
        registry.register(Box::new(backpressure_drops_total.clone()))?;

        let shutdown_force_cancelled_total = IntCounter::with_opts(Opts::new(
            "mux_shutdown_force_cancelled_total",
            "In-flight streams force-cancelled by graceful-shutdown deadline",
        ))?;
        registry.register(Box::new(shutdown_force_cancelled_total.clone()))?;

        Ok(Self {
            registry,
            requests_total,
            ttfc_seconds,
            chunk_forward_seconds,
            queue_depth,
            active_streams,
            backend_state,
            active_connections,
            backpressure_drops_total,
            shutdown_force_cancelled_total,
        })
    }

    /// Publish state for a single backend: set the gauge for its current state
    /// to 1 and all other states to 0. Call after changing state or circuit.
    pub fn set_backend_state(&self, backend: &BackendConn) {
        let backend_label = backend.addr.to_string();
        let current_state = match backend.circuit.state() {
            CircuitState::Open => CIRCUIT_OPEN,
            CircuitState::Closed | CircuitState::HalfOpen => backend.state.name(),
        };
        for state in &BACKEND_STATES {
            let value = if *state == current_state { 1 } else { 0 };
            if let Ok(g) = self
                .backend_state
                .get_metric_with_label_values(&[&backend_label, state])
            {
                g.set(value);
            }
        }
    }
}
