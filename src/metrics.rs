use std::sync::{Arc, Mutex};

use prometheus::core::{Collector, Desc};
use prometheus::proto::MetricFamily;
use prometheus::{
    Histogram, HistogramOpts, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, Opts, Registry,
};

use crate::backend::circuit::CircuitState;
use crate::backend::connection::BackendConn;

/// All Prometheus metrics exposed by the multiplexer.
pub struct Metrics {
    pub registry: Registry,

    /// Every request counts once, by how it ended: "success", "error" (also if it
    /// was rejected), or "cancelled" if its client cancelled it or left before
    /// that. A request is a `start` that reached the dispatcher: a message that the
    /// client's reader refused is none. "retry" counts, in addition, each time that
    /// a failed request is put back for another attempt. It may be cancelled before
    /// that one starts.
    pub requests_total: IntCounterVec,

    /// From the arrival of a request that succeeded to the first chunk of the
    /// attempt that did, in seconds: with its wait and its failed attempts.
    pub ttfc_seconds: Histogram,

    /// From the read of a chunk from the backend to the end of its write to the
    /// client, in seconds. A chunk counts when the writer saw its write end: not if
    /// it was dropped, nor if the connection ended first.
    pub chunk_forward_seconds: Histogram,

    /// Current depth of the global request queue.
    pub queue_depth: IntGauge,

    /// Number of requests in flight whose client still waits for them.
    pub active_streams: IntGauge,

    /// Per-backend state gauge. Labels: backend (addr), state.
    /// Value is 1 if backend is currently in that state, 0 otherwise. An open
    /// circuit shows as "circuit_open" instead of the connection's state.
    backend_state: BackendStates,

    /// Number of connected client WebSocket sessions.
    pub active_connections: IntGauge,

    /// Lifetime count of audio chunks dropped due to per-stream backpressure
    /// (slow consumer + buffer at cap).
    pub backpressure_drops_total: IntCounter,

    /// Lifetime count of queued and in-flight requests ended because the
    /// graceful-shutdown deadline expired or a second signal came. Should normally
    /// be 0.
    pub shutdown_force_cancelled_total: IntCounter,
}

/// The values of the label of `mux_requests_total`.
const REQUEST_STATUSES: [&str; 4] = ["success", "error", "cancelled", "retry"];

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

/// `mux_backend_state`, which is not scraped in the middle of a change: the
/// series are read one by one, so no order of the writes would do.
#[derive(Clone)]
struct BackendStates {
    gauge: IntGaugeVec,
    changing: Arc<Mutex<()>>,
}

impl Collector for BackendStates {
    fn desc(&self) -> Vec<&Desc> {
        self.gauge.desc()
    }

    fn collect(&self) -> Vec<MetricFamily> {
        let _unchanged = self.changing.lock().expect("state mutex poisoned");
        self.gauge.collect()
    }
}

impl Metrics {
    pub fn new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();

        let requests_total = IntCounterVec::new(
            Opts::new(
                "mux_requests_total",
                "Requests by how they ended, and under retry the attempts that were retried",
            ),
            &["status"],
        )?;
        registry.register(Box::new(requests_total.clone()))?;
        for status in REQUEST_STATUSES {
            requests_total.with_label_values(&[status]);
        }

        let ttfc_seconds = Histogram::with_opts(
            HistogramOpts::new(
                "mux_ttfc_seconds",
                "Time from a start to the first chunk of the attempt that succeeded, in seconds",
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

        let gauge = IntGaugeVec::new(
            Opts::new(
                "mux_backend_state",
                "Per-backend state (1 if active, 0 otherwise)",
            ),
            &["backend", "state"],
        )?;
        let backend_state = BackendStates {
            gauge,
            changing: Arc::default(),
        };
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
            "Requests, in-flight or queued, force-cancelled by the graceful-shutdown \
             deadline or a second signal",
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
    /// to 1, and then the one it had to 0. Call after changing state or circuit.
    pub fn set_backend_state(&self, backend: &BackendConn) {
        let backend_label = backend.addr.to_string();
        let current_state = match backend.circuit.state() {
            CircuitState::Open => CIRCUIT_OPEN,
            CircuitState::Closed | CircuitState::HalfOpen => backend.state.name(),
        };
        let states = &self.backend_state;
        let gauge = |state| {
            let labels = [backend_label.as_str(), state];
            states.gauge.with_label_values(&labels)
        };
        let _change = states.changing.lock().expect("state mutex poisoned");
        gauge(current_state).set(1);
        for state in BACKEND_STATES {
            if state != current_state && gauge(state).get() != 0 {
                gauge(state).set(0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::state::BackendState;
    use crate::test_support::WAIT;
    use crate::types::BackendId;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{TryRecvError, channel};
    use std::time::Instant;

    /// Scrapes as fast as possible while the state changes as fast as possible,
    /// until it has changed during enough of the scrapes.
    #[test]
    fn scrape_during_a_state_change_shows_exactly_one_state() {
        const ENOUGH: usize = 200;
        let metrics = Metrics::new().unwrap();
        let mut backend = BackendConn::new(BackendId(0), "127.0.0.1:1".parse().unwrap(), 1);
        backend.state = BackendState::Busy;
        metrics.set_backend_state(&backend);
        let changes = AtomicUsize::new(0);
        // Dropped when the scrapes end, also by a panic.
        let (scraping, scrapes_over) = channel::<()>();
        std::thread::scope(|threads| {
            threads.spawn(|| {
                let scrapes_over = scrapes_over;
                let states = [BackendState::Ready, BackendState::Busy];
                for state in states.into_iter().cycle() {
                    backend.state = state;
                    metrics.set_backend_state(&backend);
                    changes.fetch_add(1, Ordering::Relaxed);
                    if scrapes_over.try_recv() == Err(TryRecvError::Disconnected) {
                        break;
                    }
                }
            });
            let _scraping = scraping;
            let shown = || {
                let families = metrics.registry.gather();
                let mut families = families.iter();
                let states = families.find(|f| f.get_name() == "mux_backend_state");
                let series = states.unwrap().get_metric().iter();
                let on = series.filter(|m| m.get_gauge().get_value() != 0.0);
                let state = |m: &prometheus::proto::Metric| {
                    let label = m.get_label().iter().find(|l| l.get_name() == "state");
                    label.unwrap().get_value().to_owned()
                };
                on.map(state).collect::<Vec<_>>()
            };
            let (since, mut during, mut seen) = (Instant::now(), 0, BTreeSet::new());
            while during < ENOUGH {
                assert!(
                    since.elapsed() < WAIT,
                    "changed during {during} scrapes only"
                );
                let before = changes.load(Ordering::Relaxed);
                let on = shown();
                during += usize::from(changes.load(Ordering::Relaxed) != before);
                assert_eq!(on.len(), 1, "{on:?}, in scrape {during}");
                seen.extend(on);
            }
            assert_eq!(Vec::from_iter(seen), ["busy", "ready"]);
        });
    }
}
