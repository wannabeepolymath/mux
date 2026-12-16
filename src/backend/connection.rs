use std::net::SocketAddr;

use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::dispatch::PendingRequest;
use crate::types::BackendId;

use super::circuit::CircuitBreaker;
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
    pub cancel_rx: oneshot::Receiver<()>,
}

/// Why a connection was lost before a request was sent on it.
#[derive(Debug, Clone)]
pub enum ConnectionLoss {
    /// The connect failed, or the backend refused or misbehaved: back off.
    Failed(String),
    /// Closed after it was announced ready, normally by the backend's idle
    /// policy: reconnect at once.
    Closed(String),
}

/// Longest piece of text from a backend that is kept or logged, in bytes. Enough
/// for any error message worth reading; a frame may carry 64 MiB.
pub const MAX_DETAIL_BYTES: usize = 256;

/// The start of `text`, at most `MAX_DETAIL_BYTES` of it.
pub fn clip(text: &str) -> &str {
    &text[..text.floor_char_boundary(MAX_DETAIL_BYTES)]
}

/// Represents a single backend worker and all its associated metadata.
pub struct BackendConn {
    pub id: BackendId,
    pub addr: SocketAddr,
    pub state: BackendState,
    pub circuit: CircuitBreaker,
    pub scoring: BackendScoring,
    /// Handle on the warm connection. Populated iff `state == Ready`.
    pub conn: Option<WarmSlot>,
    /// Identifies the current connection, from its connect attempt on. A
    /// report that carries another epoch is about a connection already replaced.
    pub epoch: u64,
    /// Consecutive failed connect attempts; drives backoff schedule.
    /// Reset to 0 on every successful ConnectionEstablished.
    pub reconnect_attempt: u32,
}

impl BackendConn {
    pub fn new(
        id: BackendId,
        addr: SocketAddr,
        circuit_threshold: u32,
        circuit_cooldown: std::time::Duration,
    ) -> Self {
        Self {
            id,
            addr,
            state: BackendState::Disconnected,
            circuit: CircuitBreaker::new(circuit_threshold, circuit_cooldown),
            scoring: BackendScoring::new(),
            conn: None,
            epoch: 0,
            reconnect_attempt: 0,
        }
    }

    /// Whether this backend can accept a new request right now.
    /// Requires both a warm slot (state == Ready) and a closed/half-open circuit.
    pub fn is_available(&mut self) -> bool {
        #[cfg(debug_assertions)]
        self.assert_invariants();
        self.state.is_ready() && self.conn.is_some() && self.circuit.can_attempt()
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
