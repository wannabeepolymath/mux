use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::TcpStream;
use tokio::sync::{Semaphore, oneshot, watch};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::config::BackendAddr;
use crate::dispatch::PendingRequest;
use crate::types::BackendId;

use super::circuit::{CircuitBreaker, CircuitState};
use super::scoring::BackendScoring;
use super::state::BackendState;

/// A WebSocket connection to a backend, owned by its connect task for life.
pub type BackendWs = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The dispatcher's handle on a warm connection: sending the job hands the
/// request to the task that owns the socket. The send fails, returning the
/// job, once that task has given the connection up.
pub type WarmSlot = oneshot::Sender<SlotJob>;

/// One request for a warm connection to run.
pub struct SlotJob {
    pub request: PendingRequest,
    /// See `forward::run_forwarding`.
    pub cancel_rx: watch::Receiver<Option<tokio::time::Instant>>,
}

/// Why a connection was lost before the backend can have begun a request on it.
#[derive(Debug, Clone)]
pub enum ConnectionLoss {
    /// The connect failed, or the backend refused, misbehaved or did not take the
    /// `start` in time: back off.
    Failed(String),
    /// Closed by the backend after it was announced ready, normally by its idle
    /// policy, or the write of the `start` failed: reconnect at once, unless that
    /// came within `MIN_READY_TIME`.
    Closed(String),
}

/// Longest piece of text from a backend that is kept or logged, in bytes. Enough
/// for any error message worth reading; a frame may carry 16 MiB.
pub const MAX_DETAIL_BYTES: usize = 256;

/// The start of `text`, at most `MAX_DETAIL_BYTES` of it.
pub fn clip(text: &str) -> &str {
    &text[..text.floor_char_boundary(MAX_DETAIL_BYTES)]
}

/// How long a connection must have been ready for its close to count as
/// ordinary recycling. Idle policies run for seconds (the mock's for 30), so a
/// backend that closes sooner is not recycling but turning us away, and backs
/// off. Just above this limit it costs at most one connect per second.
pub const MIN_READY_TIME: Duration = Duration::from_secs(1);

/// Represents a single backend worker and all its associated metadata.
pub struct BackendConn {
    pub id: BackendId,
    pub addr: BackendAddr,
    /// One permit, held by a lookup of the name in `addr` until it returns. That
    /// may be long after the connect that started it gave up: it cannot be
    /// interrupted, and without this each connect would add another one.
    pub lookup: Arc<Semaphore>,
    pub state: BackendState,
    pub circuit: CircuitBreaker,
    pub scoring: BackendScoring,
    /// Handle on the warm connection. Populated iff `state == Ready`.
    pub conn: Option<WarmSlot>,
    /// Identifies the current connection, from its connect attempt on. A
    /// report that carries another epoch is about a connection already replaced.
    pub epoch: u64,
    /// When the current connection was announced ready, if it was.
    pub ready_since: Option<Instant>,
    /// Consecutive failed connect attempts, counting a connection on which the
    /// backend refused the `start`; drives backoff schedule and circuit. Reset
    /// to 0 once a connection proved good: it took a `start`, or stayed ready
    /// for `MIN_READY_TIME`. Being announced is not enough, or a backend that
    /// refuses just after that would never get past the first step. Also reset
    /// for the probe after a cooldown, which must not wait any longer.
    pub reconnect_attempt: u32,
}

impl BackendConn {
    pub fn new(id: BackendId, addr: BackendAddr, circuit_threshold: u32) -> Self {
        Self {
            id,
            addr,
            lookup: Arc::new(Semaphore::new(1)),
            state: BackendState::Disconnected,
            circuit: CircuitBreaker::new(circuit_threshold),
            scoring: BackendScoring::new(),
            conn: None,
            epoch: 0,
            ready_since: None,
            reconnect_attempt: 0,
        }
    }

    /// Whether this backend can accept a new request right now.
    /// Requires both a warm slot (state == Ready) and a closed/half-open circuit.
    pub fn is_available(&self) -> bool {
        #[cfg(debug_assertions)]
        self.assert_invariants();
        self.state.is_ready() && self.conn.is_some() && self.circuit.can_attempt()
    }

    /// Whether this backend can be expected to take a new request once it is done
    /// with what it is doing. That includes the drain and the reconnect after a
    /// request it served, as every request ends with them, but only until
    /// anything fails.
    pub fn is_in_rotation(&self) -> bool {
        match self.state {
            BackendState::Ready | BackendState::Busy => self.circuit.can_attempt(),
            BackendState::Draining | BackendState::Connecting => {
                let served_last =
                    self.scoring.total_requests > 0 && self.circuit.consecutive_failures() == 0;
                let closed = self.circuit.state() == CircuitState::Closed;
                served_last && closed && self.reconnect_attempt == 0
            }
            BackendState::Disconnected => false,
        }
    }

    /// Atomically transition Ready → Busy and take the warm slot.
    /// Returns None if no warm slot was available (caller should re-queue).
    /// The state mutation and slot take happen together so the invariant
    /// `conn.is_some() ⇔ state == Ready` is never transiently violated.
    pub fn take_for_dispatch(&mut self) -> Option<WarmSlot> {
        if !matches!(self.state, BackendState::Ready) || self.conn.is_none() {
            return None;
        }
        self.state = BackendState::Busy;
        self.conn.take()
    }

    /// Debug and test check: warm slot must be present iff state is Ready.
    /// The spec invariant — `conn.is_some() ⇔ state == Ready` — is documented
    /// in §3.1 of the design doc; this is the runtime guard.
    #[cfg(any(debug_assertions, test))]
    pub fn assert_invariants(&self) {
        assert_eq!(
            self.conn.is_some(),
            matches!(self.state, BackendState::Ready),
            "BackendConn invariant violated: conn.is_some()={}, state={:?}",
            self.conn.is_some(),
            self.state,
        );
    }
}
