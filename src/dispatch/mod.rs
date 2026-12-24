pub mod connect;
pub mod queue;

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use tokio::sync::{mpsc, oneshot, watch};

use crate::backend::circuit::CircuitState;
use crate::backend::connection::BackendConn;
use crate::backend::state::BackendState;
use crate::backend::{ConnectionLoss, MIN_READY_TIME, SlotJob, WarmSlot};
use crate::client::router::ClientChannel;
use crate::config::Config;
use crate::forward::{ForwardOutcome, ForwardResult};
use crate::health::{BackendHealth, HealthSnapshot, UNAVAILABLE};
use crate::metrics::Metrics;
use crate::protocol::client::ServerMessage;
use crate::types::{BackendId, ConnId, RequestId, StreamId};

// ── Events sent TO the Dispatcher ───────────────────────────────────────

pub enum DispatchEvent {
    /// A client submitted a new TTS request.
    NewRequest(PendingRequest),
    /// An attempt ended (success or failure). Sent as soon as that is known: if
    /// the connection still has to be drained, the result says so, and the backend
    /// is Draining until the `DrainEnded`. That is after every end but a hang (the
    /// server is asleep and won't FIN), a stopped attempt, and a connection lost
    /// during the write of `start`; and after those too if the slot still had its
    /// standby, which is closed then.
    StreamCompleted(ForwardResult),
    /// The drain that a `StreamCompleted` or `ConnectionLost` announced is over,
    /// and the connection closed: the backend can reconnect.
    DrainEnded { backend_id: BackendId, epoch: u64 },
    /// A backend's circuit cooldown is over: time to probe it with a connect.
    BackendRecovered(BackendId),
    /// A client cancelled one of its own streams.
    CancelStream {
        conn_id: ConnId,
        stream_id: StreamId,
    },
    /// A client connection ended; no other event for it follows.
    ClientDisconnected(ConnId),
    /// Health endpoint requested a snapshot of the dispatcher's state.
    QueryHealth(oneshot::Sender<HealthSnapshot>),
    /// Connect task succeeded: it holds the connection and waits for a request.
    ConnectionEstablished {
        backend_id: BackendId,
        epoch: u64,
        slot: WarmSlot,
    },
    /// Connect task failed, or its warm connection was lost while idle. That one
    /// is still to be drained, and the backend is Draining until the `DrainEnded`.
    ConnectionLost {
        backend_id: BackendId,
        epoch: u64,
        loss: ConnectionLoss,
        draining: bool,
    },
    /// The connect task panicked. No other report of it follows, and the
    /// connection is gone, with the request if there was one on it.
    ConnectTaskPanicked { backend_id: BackendId, epoch: u64 },
    /// Begin graceful shutdown: drain queue with error frames, set
    /// shutting_down=true, and signal `done_tx` once the queue is empty AND
    /// no backend is Busy.
    BeginShutdown { done_tx: oneshot::Sender<()> },
    /// End every request that is still queued or in flight with a "deadline
    /// exceeded" error, and dispatch nothing after that. Sent when the shutdown
    /// deadline or a second signal comes before the drain is complete.
    ForceCancelAll,
}

// ── Request types ───────────────────────────────────────────────────────

pub struct PendingRequest {
    pub conn_id: ConnId,
    pub request_id: RequestId,
    pub stream_id: StreamId,
    pub text: String,
    pub speaker_id: u32,
    pub channel: ClientChannel,
    pub retries_remaining: u32,
    pub created_at: Instant,
    /// Backends this request failed on. A retry prefers any other one.
    pub tried_backends: Vec<BackendId>,
    /// Its place in the order in which the dispatcher admitted the requests, which
    /// sets it then. The ids are given out before that, and not in this order.
    pub admission: u64,
    /// How often it came back uncharged, see `MAX_FREE_RETURNS`.
    pub free_returns: u32,
}

/// A stream as the client names it: unique among live requests only.
type StreamKey = (ConnId, StreamId);

impl PendingRequest {
    fn key(&self) -> StreamKey {
        (self.conn_id, self.stream_id.clone())
    }
}

/// Dispatcher-side handle on a running forward task.
struct InFlight {
    key: StreamKey,
    backend_id: BackendId,
    /// Sending the time makes the task discard the rest of the backend's output,
    /// for no longer than the hang timeout from then on. Dropping this makes it
    /// stop at once.
    cancel_tx: watch::Sender<Option<tokio::time::Instant>>,
    channel: ClientChannel,
}

/// How often a request may come back from a backend that did not begin it
/// without being charged for it. That takes a request crossing a backend's
/// close, or a refusal, so more than a few in a row are no coincidence: from
/// then on each one costs a retry and counts for the backend, or a `start` that
/// nobody takes would go round forever.
const MAX_FREE_RETURNS: u32 = 3;

/// The error of a request that is not in flight while every circuit is open.
const NO_BACKEND: &str = "no backend available: every circuit is open";

// ── Dispatcher actor ────────────────────────────────────────────────────

pub struct Dispatcher {
    config: Arc<Config>,
    metrics: Arc<Metrics>,
    backends: Vec<BackendConn>,
    queue: queue::BoundedQueue<PendingRequest>,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
    dispatch_rx: mpsc::Receiver<DispatchEvent>,
    next_backend_idx: usize,
    /// In-flight requests with their cancellation handles.
    in_flight: HashMap<RequestId, InFlight>,
    /// Attempts whose client cancelled or is gone, until their backend is done:
    /// it cannot be interrupted, and refuses connects while it generates. One
    /// that takes longer than the hang timeout is dropped all the same.
    discarding: HashMap<RequestId, InFlight>,
    /// Every request that is queued or in flight, by the name its client knows
    /// it by. An entry goes away when the request reaches a terminal state; a
    /// cancel is terminal at once, so the id is reusable while the cancelled
    /// attempt is still draining. Also what the per-connection stream limit
    /// counts, so events are judged in the order the client sent them.
    live: HashMap<StreamKey, RequestId>,
    /// The last `PendingRequest::admission` that was given out.
    last_admission: u64,
    shutting_down: bool,
    drain_done_tx: Option<oneshot::Sender<()>>,
}

impl Dispatcher {
    pub fn new(config: Arc<Config>, metrics: Arc<Metrics>) -> Self {
        let (tx, rx) = mpsc::channel(256);

        let backends: Vec<BackendConn> = config
            .backend_addrs
            .iter()
            .enumerate()
            .map(|(i, a)| BackendConn::new(BackendId(i), a.clone(), config.circuit_threshold))
            .collect();

        for backend in &backends {
            metrics.set_backend_state(backend);
        }

        let queue = queue::BoundedQueue::new(config.max_queue_depth);

        Self {
            config,
            metrics,
            backends,
            queue,
            dispatch_tx: tx,
            dispatch_rx: rx,
            next_backend_idx: 0,
            in_flight: HashMap::new(),
            discarding: HashMap::new(),
            live: HashMap::new(),
            last_admission: 0,
            shutting_down: false,
            drain_done_tx: None,
        }
    }

    /// Get a cloneable sender handle for submitting events.
    pub fn sender(&self) -> mpsc::Sender<DispatchEvent> {
        self.dispatch_tx.clone()
    }

    /// Run the dispatcher event loop. It does not end by itself: the dispatcher
    /// holds a sender too, and goes on after a shutdown until the process ends.
    pub async fn run(mut self) {
        // Kick off initial connect for every backend.
        for backend in &mut self.backends {
            backend.state = BackendState::Connecting;
            self.metrics.set_backend_state(backend);
        }
        for i in 0..self.backends.len() {
            self.spawn_connect(BackendId(i));
        }

        tracing::info!("dispatcher started with {} backends", self.backends.len());

        loop {
            // Here for every way in which the last piece of work can go.
            self.maybe_signal_drain_complete();
            // And here for every way in which a request gets or leaves a backend.
            let active = self.in_flight.len() as i64;
            self.metrics.active_streams.set(active);
            let waited = self.queue.longest_wait();
            let wait_left = waited
                .zip(self.config.queue_timeout)
                .map_or(Duration::MAX, |(waited, limit)| {
                    limit.saturating_sub(waited)
                });
            let event = tokio::select! {
                event = self.dispatch_rx.recv() => Some(event),
                _ = tokio::time::sleep(wait_left) => None,
            };
            // Also before an event: that may dispatch them, and while there is
            // always another one waiting the sleep may never get its turn.
            self.fail_overdue_requests();
            let Some(event) = event else {
                continue;
            };
            let Some(event) = event else {
                break;
            };
            match event {
                DispatchEvent::NewRequest(req) => self.handle_new_request(req),
                DispatchEvent::StreamCompleted(result) => self.handle_stream_completed(result),
                DispatchEvent::DrainEnded { backend_id, epoch } => {
                    self.handle_drain_ended(backend_id, epoch);
                }
                DispatchEvent::BackendRecovered(id) => self.handle_backend_recovered(id),
                DispatchEvent::CancelStream { conn_id, stream_id } => {
                    self.handle_cancel((conn_id, stream_id));
                }
                DispatchEvent::ClientDisconnected(id) => self.handle_client_disconnected(id),
                DispatchEvent::QueryHealth(reply) => {
                    let _ = reply.send(self.snapshot());
                }
                DispatchEvent::ConnectionEstablished {
                    backend_id,
                    epoch,
                    slot,
                } => {
                    self.handle_connection_established(backend_id, epoch, slot);
                }
                DispatchEvent::ConnectionLost {
                    backend_id,
                    epoch,
                    loss,
                    draining,
                } => {
                    self.handle_connection_lost(backend_id, epoch, loss, draining);
                }
                DispatchEvent::ConnectTaskPanicked { backend_id, epoch } => {
                    self.handle_connect_task_panicked(backend_id, epoch);
                }
                DispatchEvent::BeginShutdown { done_tx } => {
                    self.handle_begin_shutdown(done_tx);
                }
                DispatchEvent::ForceCancelAll => self.handle_force_cancel_all(),
            }
        }
    }

    fn handle_new_request(&mut self, mut req: PendingRequest) {
        let key = req.key();
        let request_id = req.request_id;

        // Before any other rejection: those name the stream, and a client takes
        // an error that names a live stream for the end of that stream.
        if self.live.contains_key(&key) {
            self.count_ended("error", 1);
            let reason = "already active on this connection";
            tracing::debug!(stream = ?key.1.0, reason, "start rejected");
            let err = ServerMessage::Error {
                stream_id: String::new(),
                message: format!(
                    "duplicate start for stream_id {:?}: already active on this connection",
                    req.stream_id.0
                ),
            };
            req.channel.push_text(err.to_json());
            return;
        }

        if self.shutting_down {
            self.reject(key, &req.channel, "server shutting down".into());
            return;
        }

        let limit = self.config.max_streams_per_conn;
        let live = self.live.keys().filter(|(conn, _)| *conn == req.conn_id);
        if live.count() >= limit {
            let message = format!("stream limit exceeded ({limit} per connection)");
            self.reject(key, &req.channel, message);
            return;
        }

        if req.text.is_empty() {
            self.reject(key, &req.channel, "Missing 'text' field".into());
            return;
        }

        if !self.any_can_attempt() {
            self.reject(key, &req.channel, NO_BACKEND.into());
            return;
        }

        let channel = req.channel.clone();
        let queue_depth = self.queue.len();
        self.last_admission += 1;
        req.admission = self.last_admission;
        if self.queue.push_back(req).is_err() {
            let message = format!("queue full ({queue_depth}/{})", self.config.max_queue_depth);
            self.reject(key, &channel, message);
            return;
        }
        let ack = ServerMessage::Queued {
            stream_id: key.1.0.clone(),
            queue_depth,
        };
        channel.open(&key.1, request_id, ack.to_json());
        self.live.insert(key, request_id);

        self.metrics.queue_depth.set(self.queue.len() as i64);
        self.try_dispatch();
    }

    /// End a request that was never accepted, and names no live stream.
    fn reject(&mut self, key: StreamKey, channel: &ClientChannel, reason: String) {
        tracing::debug!(stream = ?key.1.0, reason, "start rejected");
        self.fail_request(key, channel, reason);
    }

    fn handle_stream_completed(&mut self, result: ForwardResult) {
        let backend_idx = result.backend_id.0;
        // Without an entry the request already ended for its client: cancelled,
        // force-cancelled or disconnected. The outcome then only counts for the
        // backend: no frame, no retry, no request metric, and the id may belong
        // to a newer request.
        self.discarding.remove(&result.request_id);
        let in_flight = self.in_flight.remove(&result.request_id);
        let wanted = in_flight.is_some();
        if let Some(in_flight) = in_flight {
            // Terminal unless an arm below requeues it.
            self.live.remove(&in_flight.key);
        }

        debug_assert!(
            matches!(
                self.backends[backend_idx].state,
                BackendState::Busy | BackendState::Draining,
            ),
            "StreamCompleted from backend in unexpected state {:?}",
            self.backends[backend_idx].state,
        );

        // The arms below reconnect it, unless it has to be drained first.
        self.backends[backend_idx].state = match result.draining {
            true => BackendState::Draining,
            false => BackendState::Disconnected,
        };
        if !matches!(result.outcome, ForwardOutcome::SlotLost(_)) {
            // The backend began the request, or at least did not refuse it.
            self.backends[backend_idx].reconnect_attempt = 0;
        }

        match &result.outcome {
            ForwardOutcome::Success {
                ttfc,
                first_chunk_at,
                audio_duration,
            } => {
                if wanted {
                    let waited = first_chunk_at.duration_since(result.created_at);
                    self.metrics.ttfc_seconds.observe(waited.as_secs_f64());
                    self.count_ended("success", 1);
                }

                {
                    let backend = &mut self.backends[backend_idx];
                    backend.scoring.record_ttfc(ttfc.as_secs_f64() * 1000.0);
                    backend.scoring.record_result(true);
                    let was_closed = backend.circuit.state() == CircuitState::Closed;
                    backend.circuit.record_success();
                    self.metrics.set_backend_state(backend);
                    if !was_closed {
                        tracing::info!(
                            backend = %result.backend_id,
                            addr = %backend.addr,
                            "circuit closed: the backend is back"
                        );
                    }
                }

                let elapsed = result.created_at.elapsed();
                let total_time = elapsed.as_secs_f64();
                let rtf = if total_time > 0.0 {
                    audio_duration / total_time
                } else {
                    0.0
                };

                let done = ServerMessage::Done {
                    stream_id: result.stream_id.0.clone(),
                    audio_duration: *audio_duration,
                    total_time: round_2(total_time),
                    rtf: round_2(rtf),
                };
                if wanted {
                    result
                        .channel
                        .push_terminal(&result.stream_id, done.to_json());
                }

                tracing::debug!(
                    stream = ?result.stream_id.0,
                    backend = %result.backend_id,
                    addr = %self.backends[backend_idx].addr,
                    ttfc_ms = ttfc.as_millis(),
                    "stream completed"
                );

                self.spawn_reconnect_if_circuit_allows(result.backend_id);
            }

            ForwardOutcome::SlotLost(loss) => {
                let loss = loss.clone();
                let backend_id = result.backend_id;
                if wanted {
                    self.return_request(backend_id, result.into_request());
                }
                match loss {
                    // Taking no `start` is a failed connect, however long the
                    // connection had idled before.
                    ConnectionLoss::Failed(e) => self.handle_connection_failed(backend_id, e),
                    closed => self.replace_connection(backend_id, closed),
                }
            }

            ForwardOutcome::BackendCrashed
            | ForwardOutcome::BackendHung
            | ForwardOutcome::MalformedResponse(_)
            | ForwardOutcome::BackendError(_) => {
                let reason = match &result.outcome {
                    ForwardOutcome::BackendCrashed => "crashed".to_string(),
                    ForwardOutcome::BackendHung => "hung".to_string(),
                    ForwardOutcome::MalformedResponse(s) => format!("malformed: {s}"),
                    ForwardOutcome::BackendError(s) => format!("error: {s}"),
                    _ => "unknown".to_string(),
                };
                let backend_id = result.backend_id;
                self.charge_failure(backend_id, result.into_request(), wanted, &reason);
                self.spawn_reconnect_after_failure(backend_id);
            }

            ForwardOutcome::Cancelled => {
                // Stopped by us: at shutdown, or because the backend went on for
                // too long after the cancel. Don't penalize the backend.
                // The backend connection has been consumed; reconnect.
                self.metrics.set_backend_state(&self.backends[backend_idx]);
                tracing::debug!(
                    stream = ?result.stream_id.0,
                    backend = %result.backend_id,
                    addr = %self.backends[backend_idx].addr,
                    "attempt stopped, released backend"
                );
                self.spawn_reconnect_if_circuit_allows(result.backend_id);
            }
        }

        self.try_dispatch();
    }

    /// Count a failed attempt against the backend, and against the request if
    /// its client still waits: that is retried, or ended with an error if it has
    /// no retries left or every circuit is open now. Reconnecting the backend is
    /// up to the caller.
    fn charge_failure(
        &mut self,
        backend_id: BackendId,
        mut request: PendingRequest,
        wanted: bool,
        reason: &str,
    ) {
        let backend = &mut self.backends[backend_id.0];
        backend.scoring.record_result(false);
        let circuit_just_opened = backend.circuit.record_failure();
        self.metrics.set_backend_state(backend);

        tracing::warn!(
            stream = ?request.stream_id.0,
            backend = %backend_id,
            addr = %backend.addr,
            retries_left = request.retries_remaining,
            ?reason,
            "forwarding failed"
        );

        if !wanted {
            tracing::debug!(stream = ?request.stream_id.0, "stream already ended, not retrying");
        } else if request.retries_remaining > 0 && self.any_can_attempt() {
            self.metrics
                .requests_total
                .with_label_values(&["retry"])
                .inc();
            if !request.tried_backends.contains(&backend_id) {
                request.tried_backends.push(backend_id);
            }
            request.retries_remaining -= 1;
            self.requeue(request);
        } else {
            let retries = self.config.max_retries;
            let message = match request.retries_remaining {
                0 => format!("backend unavailable after {retries} retries"),
                _ => NO_BACKEND.into(),
            };
            self.fail_request(request.key(), &request.channel, message);
        }

        if circuit_just_opened {
            self.spawn_circuit_cooldown_timer(backend_id);
        }
    }

    /// Count requests where it is decided how they end, each of them once.
    fn count_ended(&self, status: &str, requests: usize) {
        let counter = self.metrics.requests_total.with_label_values(&[status]);
        counter.inc_by(requests as u64);
    }

    /// End a request with an error: one that is neither queued nor in flight any
    /// more, or that is rejected and names no live stream.
    fn fail_request(&mut self, key: StreamKey, channel: &ClientChannel, message: String) {
        self.live.remove(&key);
        self.count_ended("error", 1);
        let err = ServerMessage::Error {
            stream_id: key.1.0.clone(),
            message,
        };
        channel.push_terminal(&key.1, err.to_json());
    }

    /// End the requests that were not dispatched within the queue timeout.
    fn fail_overdue_requests(&mut self) {
        let Some(limit) = self.config.queue_timeout else {
            return;
        };
        while let Some(request) = self.queue.remove_overdue(limit) {
            self.metrics.queue_depth.set(self.queue.len() as i64);
            tracing::warn!(stream = ?request.stream_id.0, ?limit, "queued for too long");
            let message = format!("not dispatched within {limit:?}");
            self.fail_request(request.key(), &request.channel, message);
        }
    }

    /// End the requests in the queue if every circuit is open: nobody will take
    /// them before a cooldown is over, and maybe not then.
    fn fail_queue_if_none_can_attempt(&mut self) {
        let requests = self.queue.len();
        if requests == 0 || self.any_can_attempt() {
            return;
        }
        while let Some(request) = self.queue.remove_at(0) {
            self.fail_request(request.key(), &request.channel, NO_BACKEND.into());
        }
        self.metrics.queue_depth.set(0);
        tracing::warn!(requests, "every circuit is open: ended the queued requests");
    }

    /// Take back a request that the backend cannot have begun: uncharged, or as
    /// a failure once it used up its `MAX_FREE_RETURNS`.
    fn return_request(&mut self, backend_id: BackendId, mut request: PendingRequest) {
        if request.free_returns < MAX_FREE_RETURNS {
            request.free_returns += 1;
            self.requeue(request);
        } else {
            self.charge_failure(backend_id, request, true, "not begun too often");
        }
    }

    /// Put a request back in the queue for another attempt, ahead of all that
    /// were admitted after it. Not at the head: newer retries would keep overtaking one
    /// that waits for a backend it has not tried.
    fn requeue(&mut self, retry: PendingRequest) {
        self.live.insert(retry.key(), retry.request_id);
        let admission = retry.admission;
        self.queue
            .put_back(retry, |other| other.admission > admission);
        self.metrics.queue_depth.set(self.queue.len() as i64);
    }

    fn handle_connection_established(&mut self, backend_id: BackendId, epoch: u64, slot: WarmSlot) {
        let current_state = self.backends[backend_id.0].state;
        let current = epoch == self.backends[backend_id.0].epoch;
        if !current || !matches!(current_state, BackendState::Connecting) {
            // Not the connection this backend is waiting for. Dropping the slot
            // makes its task close it, as the active closer: an idle backend
            // has no reason to close first.
            tracing::warn!(
                backend = %backend_id,
                addr = %self.backends[backend_id.0].addr,
                state = %current_state,
                "unexpected ConnectionEstablished; closing the connection"
            );
            return;
        }

        let backend = &mut self.backends[backend_id.0];
        debug_assert!(
            backend.conn.is_none(),
            "Connecting state must have empty slot, found {:?}",
            backend.conn.as_ref().map(|_| "Some"),
        );
        backend.conn = Some(slot);
        backend.circuit.record_connect();
        backend.state = BackendState::Ready;
        backend.ready_since = Some(Instant::now());
        self.metrics.set_backend_state(backend);
        tracing::debug!(
            backend = %backend_id,
            addr = %backend.addr,
            "connection ready (warm slot)"
        );
        self.try_dispatch();
    }

    fn handle_connection_lost(
        &mut self,
        backend_id: BackendId,
        epoch: u64,
        loss: ConnectionLoss,
        draining: bool,
    ) {
        let backend = &self.backends[backend_id.0];
        // Once a request is on the connection, only its StreamCompleted counts.
        let taken = matches!(backend.state, BackendState::Busy | BackendState::Draining);
        if epoch != backend.epoch || taken {
            tracing::debug!(
                backend = %backend_id,
                addr = %backend.addr,
                ?loss,
                "stale ConnectionLost; ignoring"
            );
            return;
        }
        let backend = &mut self.backends[backend_id.0];
        // As in `handle_stream_completed`.
        backend.state = match draining {
            true => BackendState::Draining,
            false => BackendState::Disconnected,
        };
        backend.conn = None;
        self.replace_connection(backend_id, loss);
        // For a retry that was waiting for this backend.
        self.try_dispatch();
    }

    /// A failed connect, whatever the task was doing. The request it ran, if
    /// any, went with it, so there is nothing left to retry.
    fn handle_connect_task_panicked(&mut self, backend_id: BackendId, epoch: u64) {
        let backend = &mut self.backends[backend_id.0];
        if epoch != backend.epoch {
            tracing::debug!(
                backend = %backend_id,
                addr = %backend.addr,
                "stale ConnectTaskPanicked; ignoring"
            );
            return;
        }
        backend.state = BackendState::Disconnected;
        backend.conn = None;

        let on_it = |_: &RequestId, attempt: &mut InFlight| attempt.backend_id == backend_id;
        self.discarding.extract_if(on_it).for_each(drop);
        let lost = self.in_flight.extract_if(on_it).next();
        if let Some((_, InFlight { key, channel, .. })) = lost {
            let message = "internal error: the request was lost and cannot be retried";
            self.fail_request(key, &channel, message.into());
        }
        self.handle_connection_failed(backend_id, "connect task panicked".into());
        self.try_dispatch();
    }

    /// Reconnect a backend whose connection was lost with no request sent on
    /// it. Never a failed request, but a failed connect if the backend did more
    /// than close, or closed before it had been ready for `MIN_READY_TIME`.
    fn replace_connection(&mut self, backend_id: BackendId, loss: ConnectionLoss) {
        let backend = &mut self.backends[backend_id.0];
        let ready_for = backend.ready_since.map(|since| since.elapsed());
        let lasted = ready_for.is_some_and(|time| time >= MIN_READY_TIME);
        if lasted {
            backend.reconnect_attempt = 0;
        }
        match loss {
            ConnectionLoss::Failed(error) => self.handle_connection_failed(backend_id, error),
            ConnectionLoss::Closed(reason) if !lasted => {
                self.handle_connection_failed(backend_id, reason);
            }
            ConnectionLoss::Closed(reason) => {
                tracing::debug!(
                    backend = %backend_id,
                    addr = %backend.addr,
                    ?reason,
                    "warm slot closed"
                );
                self.metrics.set_backend_state(backend);
                self.spawn_reconnect_if_circuit_allows(backend_id);
            }
        }
    }

    /// Count a failed connect. The backend reconnects with backoff, or once the
    /// outage has outlasted that and opened the circuit, after its cooldown.
    fn handle_connection_failed(&mut self, backend_id: BackendId, error: String) {
        let backend = &mut self.backends[backend_id.0];
        backend.reconnect_attempt = backend.reconnect_attempt.saturating_add(1);
        let failures = backend.reconnect_attempt;
        let outlasted_backoff = failures >= connect::FAILED_CONNECTS_TO_OPEN;
        let circuit_just_opened = backend.circuit.record_failed_connect(outlasted_backoff);
        self.metrics.set_backend_state(backend);
        tracing::warn!(
            backend = %backend_id,
            addr = %backend.addr,
            attempt = failures,
            ?error,
            "connect failed"
        );
        if circuit_just_opened {
            self.spawn_circuit_cooldown_timer(backend_id);
        }
        self.spawn_reconnect_if_circuit_allows(backend_id);
    }

    /// The cooldown is over: half-open the circuit and probe the backend with a
    /// connect, at once. If that fails the circuit opens again; if not, the
    /// next request decides, and later failed connects back off until the one
    /// that is `FAILED_CONNECTS_TO_OPEN` in a row opens it as well.
    fn handle_backend_recovered(&mut self, backend_id: BackendId) {
        let backend = &mut self.backends[backend_id.0];
        // It may still be drained after the failure that opened the circuit.
        let waiting = matches!(
            backend.state,
            BackendState::Disconnected | BackendState::Draining
        );
        if !waiting || !backend.circuit.end_cooldown() {
            tracing::debug!(
                backend = %backend_id,
                addr = %backend.addr,
                "stale BackendRecovered; ignoring"
            );
            return;
        }
        backend.reconnect_attempt = 0;
        self.metrics.set_backend_state(backend);
        tracing::info!(
            backend = %backend_id,
            addr = %backend.addr,
            "circuit half-open: cooldown over, probing"
        );
        self.spawn_reconnect_if_circuit_allows(backend_id);
    }

    /// The backend has closed its last connection, or had its time for that. Only
    /// now it may take a new one.
    fn handle_drain_ended(&mut self, backend_id: BackendId, epoch: u64) {
        let backend = &mut self.backends[backend_id.0];
        if epoch != backend.epoch || !matches!(backend.state, BackendState::Draining) {
            tracing::debug!(
                backend = %backend_id,
                addr = %backend.addr,
                "stale DrainEnded; ignoring"
            );
            return;
        }
        backend.state = BackendState::Disconnected;
        self.metrics.set_backend_state(backend);
        self.spawn_reconnect_if_circuit_allows(backend_id);
        // For a retry that was waiting for this backend.
        self.try_dispatch();
    }

    /// Enter shutdown mode: flush pending queue with error frames and
    /// remember `done_tx` so we can fire it when the drain condition is met.
    /// Attempts that are only being discarded are stopped, not waited for; one
    /// that has just ended by itself still drains its connection first.
    fn handle_begin_shutdown(&mut self, done_tx: oneshot::Sender<()>) {
        if self.shutting_down {
            tracing::warn!("BeginShutdown received while already shutting down; ignoring");
            return;
        }
        self.shutting_down = true;
        self.drain_done_tx = Some(done_tx);
        self.discarding.clear();

        let mut flushed = 0;
        // Use the existing remove_at(0) API; BoundedQueue has no pop_front.
        while let Some(req) = self.queue.remove_at(0) {
            self.live.remove(&req.key());
            let err = ServerMessage::Error {
                stream_id: req.stream_id.0.clone(),
                message: "server shutting down".into(),
            };
            req.channel.push_terminal(&req.stream_id, err.to_json());
            flushed += 1;
        }
        self.count_ended("error", flushed);
        self.metrics.queue_depth.set(0);

        tracing::info!(flushed, "begin shutdown: queue drained, awaiting in-flight");
    }

    /// Fire `drain_done_tx` if (a) we are shutting down, (b) the queue is
    /// empty, and (c) no backend is Busy, as each one with a request in flight
    /// is. The others do NOT block. No client waits for one that is Draining: it had
    /// no request, its result was reported before that, or the attempt was given up.
    fn maybe_signal_drain_complete(&mut self) {
        if !self.shutting_down {
            return;
        }
        if self.queue.len() != 0 {
            return;
        }
        let mut backends = self.backends.iter();
        if backends.any(|b| matches!(b.state, BackendState::Busy)) {
            return;
        }
        if let Some(tx) = self.drain_done_tx.take() {
            tracing::info!("drain complete: signalling main");
            let _ = tx.send(());
        }
    }

    /// Dropping the handles stops the attempts. Those that were only being
    /// discarded were already stopped when the shutdown began, or go on until the
    /// process ends if its `BeginShutdown` never got here.
    fn handle_force_cancel_all(&mut self) {
        // The deadline may have come before the `BeginShutdown` got here.
        self.shutting_down = true;
        let running = self.in_flight.drain().map(|(_, f)| (f.key.1, f.channel));
        let queued = std::iter::from_fn(|| self.queue.remove_at(0));
        let queued = queued.map(|req| (req.stream_id, req.channel));
        let ended: Vec<_> = running.chain(queued).collect();
        self.live.clear();
        self.metrics.queue_depth.set(0);

        let count = ended.len();
        for (stream_id, channel) in ended {
            let err = ServerMessage::Error {
                stream_id: stream_id.0.clone(),
                message: "server shutting down: deadline exceeded".into(),
            };
            channel.push_terminal(&stream_id, err.to_json());
        }
        if count > 0 {
            self.count_ended("error", count);
            let forced = &self.metrics.shutdown_force_cancelled_total;
            forced.inc_by(count as u64);
            tracing::warn!(count, "force-cancelled the streams that were left");
        }
    }

    /// Nobody wants this attempt's audio any more. The backend generates on
    /// regardless, so it is taken for another request only when it is done, or
    /// has had the hang timeout for it.
    /// During shutdown there is no other request to wait for: stop at once.
    fn discard(&mut self, request_id: RequestId, in_flight: InFlight) {
        if self.shutting_down {
            return;
        }
        let _ = in_flight.cancel_tx.send(Some(tokio::time::Instant::now()));
        let backend = &mut self.backends[in_flight.backend_id.0];
        backend.state = BackendState::Draining;
        self.metrics.set_backend_state(backend);
        self.discarding.insert(request_id, in_flight);
    }

    fn handle_cancel(&mut self, key: StreamKey) {
        let Some(request_id) = self.live.remove(&key) else {
            return;
        };
        self.count_ended("cancelled", 1);
        let (_, stream_id) = key;

        // Try in-flight first.
        if let Some(in_flight) = self.in_flight.remove(&request_id) {
            in_flight.channel.discard(&stream_id);
            self.discard(request_id, in_flight);
            tracing::debug!(stream = ?stream_id.0, "cancelling in-flight stream");
        } else if let Some(req) = self.queue.remove_first(|r| r.request_id == request_id) {
            // Otherwise it is in the queue.
            req.channel.discard(&stream_id);
            self.metrics.queue_depth.set(self.queue.len() as i64);
            tracing::debug!(stream = ?stream_id.0, "cancelled queued request");
        }
        // A retry may have waited for the backend that now drains.
        self.try_dispatch();
    }

    /// Drop everything the connection still has queued or in flight. Nobody takes
    /// frames from its router any more, so none is sent.
    fn handle_client_disconnected(&mut self, conn_id: ConnId) {
        let before = self.live.len();
        self.live.retain(|(conn, _), _| *conn != conn_id);
        let released = before - self.live.len();
        if released == 0 {
            return;
        }
        self.count_ended("cancelled", released);
        while self.queue.remove_first(|r| r.conn_id == conn_id).is_some() {}
        self.metrics.queue_depth.set(self.queue.len() as i64);

        let gone = self.in_flight.extract_if(|_, f| f.key.0 == conn_id);
        for (request_id, in_flight) in gone.collect::<Vec<_>>() {
            self.discard(request_id, in_flight);
        }
        tracing::debug!(released, "client disconnected, streams released");
        // As after a cancel.
        self.try_dispatch();
    }

    /// Attempt to match queued requests with available backends, and end them if
    /// every circuit is open. Whatever may open one calls this afterwards.
    ///
    /// An available backend never waits while a request could use it. One that
    /// may not have it is skipped, not waited for: it is a retry that waits for
    /// another backend, or its connection already occupies as many backends as
    /// it may have streams. A discarded attempt frees its stream at once, but
    /// not its backend, and a client could take them all by starting and
    /// cancelling.
    fn try_dispatch(&mut self) {
        let mut idx = 0;

        while idx < self.queue.len() {
            let Some(next) = self.queue.peek_at(idx) else {
                break;
            };
            let attempts = self.in_flight.values().chain(self.discarding.values());
            let occupied = attempts.filter(|a| a.key.0 == next.conn_id).count();
            if occupied >= self.config.max_streams_per_conn {
                idx += 1;
                continue;
            }
            let Some(backend_id) = self.find_best_backend(next) else {
                idx += 1;
                continue;
            };
            self.next_backend_idx = (backend_id.0 + 1) % self.backends.len();

            let req = self
                .queue
                .remove_at(idx)
                .expect("peeked just above, must exist");

            self.metrics.queue_depth.set(self.queue.len() as i64);
            if !self.dispatch_to(backend_id, req) {
                // One backend fewer, and it may be back in the queue: scan again
                // from the head.
                idx = 0;
            }
            // Otherwise the next element shifted into our slot.
        }
        self.fail_queue_if_none_can_attempt();
    }

    /// Hand the request to the backend's warm connection. Returns false if that
    /// was already gone; the request is then back in the queue, or has ended if it
    /// came back too often and has no retries left.
    fn dispatch_to(&mut self, backend_id: BackendId, req: PendingRequest) -> bool {
        let slot = match self.backends[backend_id.0].take_for_dispatch() {
            Some(slot) => slot,
            None => {
                tracing::error!(
                    backend = %backend_id,
                    addr = %self.backends[backend_id.0].addr,
                    "dispatch_to called but no warm slot — re-queueing"
                );
                self.requeue(req);
                return false;
            }
        };

        let (cancel_tx, cancel_rx) = watch::channel(None);
        let request_id = req.request_id;
        let in_flight = InFlight {
            key: req.key(),
            backend_id,
            cancel_tx,
            channel: req.channel.clone(),
        };
        let job = SlotJob {
            request: req,
            cancel_rx,
        };
        if let Err(job) = slot.send(job) {
            // Its ConnectionLost, or ConnectTaskPanicked, is on the way. Only that
            // knows whether the backend refused, so it decides about the reconnect.
            let backend = &mut self.backends[backend_id.0];
            backend.state = BackendState::Disconnected;
            self.metrics.set_backend_state(backend);
            self.return_request(backend_id, job.request);
            return false;
        }

        // take_for_dispatch already set state to Busy; just sync the metric.
        self.metrics.set_backend_state(&self.backends[backend_id.0]);

        tracing::debug!(
            stream = ?in_flight.key.1.0,
            backend = %backend_id,
            addr = %self.backends[backend_id.0].addr,
            "dispatching"
        );
        self.in_flight.insert(request_id, in_flight);
        true
    }

    /// Pick the best available backend for a request: by the first of these that
    /// differs, and round-robin if none does. None also if the request failed on
    /// all of them, but not on another one that is in rotation: that is worth
    /// waiting for, as the retries would soon be used up on a broken backend.
    fn find_best_backend(&self, request: &PendingRequest) -> Option<BackendId> {
        let tried = |backend: &BackendConn| request.tried_backends.contains(&backend.id);
        let n = self.backends.len();
        let mut best = None;

        for offset in 0..n {
            let backend = &self.backends[(self.next_backend_idx + offset) % n];
            if !backend.is_available() {
                continue;
            }
            let rank = (
                tried(backend),
                // One request decides about its circuit. Better now than when the
                // others are all busy, which may be never. One that would end with
                // an error if the backend is still broken is not sent there for
                // that, but may still get it by the rest of the rank.
                request.retries_remaining == 0 || backend.circuit.state() != CircuitState::HalfOpen,
                // Under chaos all of them may: then it makes no difference.
                backend.scoring.fails_often(),
                // 0 without a sample: it comes first, so that it gets one.
                backend.scoring.ttfc_ewma_ms(),
            );
            if best.is_none_or(|(_, best_rank)| rank < best_rank) {
                best = Some((backend.id, rank));
            }
        }

        let (id, (only_tried, ..)) = best?;
        let mut backends = self.backends.iter();
        let waits = only_tried && backends.any(|b| !tried(b) && b.is_in_rotation());
        (!waits).then_some(id)
    }

    /// Spawn a connect task for the given backend with the current attempt
    /// counter, under a new epoch. Caller is responsible for setting state to
    /// Connecting.
    fn spawn_connect(&mut self, backend_id: BackendId) {
        let backend = &mut self.backends[backend_id.0];
        backend.epoch += 1;
        backend.ready_since = None;
        let epoch = backend.epoch;
        let dispatch_tx = self.dispatch_tx.clone();
        let task = connect::connect_task(
            backend.addr.clone(),
            backend.lookup.clone(),
            backend_id,
            epoch,
            backend.reconnect_attempt,
            self.config.clone(),
            dispatch_tx.clone(),
        );
        tokio::spawn(async move {
            // Nothing the task leaves behind is used again but the channels.
            if AssertUnwindSafe(task).catch_unwind().await.is_err() {
                let panicked = DispatchEvent::ConnectTaskPanicked { backend_id, epoch };
                let _ = dispatch_tx.send(panicked).await;
            }
        });
    }

    /// Transition backend to Connecting and spawn connect_task, but only if
    /// the circuit is closed/half-open. If circuit is open, leave the backend
    /// Disconnected — the cooldown timer will revive it via BackendRecovered.
    /// A backend that is Draining gets here again when that has ended.
    fn spawn_reconnect_if_circuit_allows(&mut self, backend_id: BackendId) {
        let backend = &mut self.backends[backend_id.0];
        if matches!(backend.state, BackendState::Draining) {
            return;
        }
        if !backend.circuit.can_attempt() {
            tracing::debug!(
                backend = %backend_id,
                addr = %backend.addr,
                "circuit open; not reconnecting"
            );
            return;
        }
        backend.state = BackendState::Connecting;
        self.metrics.set_backend_state(backend);
        self.spawn_connect(backend_id);
    }

    /// Same as spawn_reconnect_if_circuit_allows when the circuit did NOT just open.
    fn spawn_reconnect_after_failure(&mut self, backend_id: BackendId) {
        self.spawn_reconnect_if_circuit_allows(backend_id);
    }

    /// One-shot timer: when a backend's circuit just opened, schedule a
    /// BackendRecovered event after the cooldown elapses so the dispatcher
    /// can probe it. One per opening: nothing else ends a cooldown.
    fn spawn_circuit_cooldown_timer(&self, backend_id: BackendId) {
        let dispatch_tx = self.dispatch_tx.clone();
        let cooldown = self.config.circuit_cooldown;
        tracing::info!(
            backend = %backend_id,
            addr = %self.backends[backend_id.0].addr,
            ?cooldown,
            "circuit opened"
        );
        tokio::spawn(async move {
            tokio::time::sleep(cooldown).await;
            let _ = dispatch_tx
                .send(DispatchEvent::BackendRecovered(backend_id))
                .await;
        });
    }

    /// Whether any backend may get a connect or a request: not every circuit is
    /// open. What `/health` calls "ok".
    fn any_can_attempt(&self) -> bool {
        self.backends.iter().any(|b| b.circuit.can_attempt())
    }

    /// Build a snapshot of the dispatcher's state for the /health endpoint.
    fn snapshot(&self) -> HealthSnapshot {
        let backends = self
            .backends
            .iter()
            .map(|b| BackendHealth {
                addr: b.addr.to_string(),
                state: b.state.name().to_string(),
                ttfc_ewma_ms: round_2(b.scoring.ttfc_ewma_ms()),
                error_rate: round_2(b.scoring.error_rate()),
                total_requests: b.scoring.total_requests,
                consecutive_failures: b.circuit.consecutive_failures(),
                circuit: match b.circuit.state() {
                    CircuitState::Closed => "closed".to_string(),
                    CircuitState::Open => "open".to_string(),
                    CircuitState::HalfOpen => "half_open".to_string(),
                },
            })
            .collect();

        let usable = self.any_can_attempt();
        HealthSnapshot {
            status: if usable { "ok" } else { UNAVAILABLE },
            backends,
            queue_depth: self.queue.len(),
            active_streams: self.in_flight.len(),
            active_connections: self.metrics.active_connections.get(),
        }
    }
}

fn round_2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
impl Dispatcher {
    /// Whether the drain is complete, for a test that calls the handlers itself:
    /// looks as `run` does after every event.
    fn drained(&mut self, done_rx: &mut oneshot::Receiver<()>) -> bool {
        self.maybe_signal_drain_complete();
        done_rx.try_recv().is_ok()
    }
}

#[cfg(test)]
mod drain_tests {
    use super::*;
    use crate::test_support::{TwoInFlight, announce, success, waiting_errors};

    fn test_config() -> Arc<Config> {
        crate::test_support::config(vec!["127.0.0.1:9100".parse().unwrap()])
    }

    #[tokio::test]
    async fn begin_shutdown_with_only_ready_backend_signals_done_immediately() {
        let config = test_config();
        let metrics = Arc::new(Metrics::new().unwrap());
        let mut dispatcher = Dispatcher::new(config, metrics);

        // Backend in Ready (warm slot, idle) must not block done.
        dispatcher.backends[0].state = BackendState::Ready;

        let (done_tx, mut done_rx) = oneshot::channel();
        dispatcher.handle_begin_shutdown(done_tx);

        assert!(
            dispatcher.drained(&mut done_rx),
            "idle Ready backend must not block drain completion"
        );
    }

    #[tokio::test]
    async fn begin_shutdown_with_busy_backend_does_not_signal_done() {
        let config = test_config();
        let metrics = Arc::new(Metrics::new().unwrap());
        let mut dispatcher = Dispatcher::new(config, metrics);

        dispatcher.backends[0].state = BackendState::Busy;

        let (done_tx, mut done_rx) = oneshot::channel();
        dispatcher.handle_begin_shutdown(done_tx);

        assert!(
            !dispatcher.drained(&mut done_rx),
            "Busy backend must hold drain open"
        );
    }

    #[tokio::test]
    async fn begin_shutdown_drains_queue_with_error_frames() {
        let config = test_config();
        let metrics = Arc::new(Metrics::new().unwrap());
        let mut dispatcher = Dispatcher::new(config.clone(), metrics.clone());

        use crate::client::router::{BinaryRouter, ClientChannel, WriteWork};

        let router = BinaryRouter::new(4096);
        let channel = ClientChannel::new(router.clone(), metrics.clone());

        for (i, sid) in ["s1", "s2"].into_iter().enumerate() {
            let req = PendingRequest {
                conn_id: ConnId(1),
                request_id: RequestId(i as u64),
                stream_id: StreamId::from(sid),
                text: "hi".into(),
                speaker_id: 0,
                channel: channel.clone(),
                retries_remaining: 0,
                created_at: std::time::Instant::now(),
                tried_backends: Vec::new(),
                admission: 0,
                free_returns: 0,
            };
            dispatcher.live.insert(req.key(), req.request_id);
            dispatcher
                .queue
                .push_back(req)
                .ok()
                .expect("queue not full");
        }

        let (done_tx, mut done_rx) = oneshot::channel();
        dispatcher.handle_begin_shutdown(done_tx);

        // Queue must be empty and both streams released.
        assert_eq!(dispatcher.queue.len(), 0);
        assert!(dispatcher.live.is_empty());

        // Each request got exactly one error terminal frame on its stream.
        let mut terminals: Vec<String> = Vec::new();
        while let Some(work) =
            tokio::time::timeout(std::time::Duration::from_millis(10), router.next_work())
                .await
                .ok()
                .flatten()
        {
            if let WriteWork::Terminal(t) = work {
                terminals.push(t);
            }
        }
        assert_eq!(terminals.len(), 2);
        assert!(terminals.iter().all(|t| t.contains("\"type\":\"error\"")));
        assert!(terminals.iter().all(|t| t.contains("server shutting down")));

        // done_tx fired immediately because no in-flight streams.
        assert!(dispatcher.drained(&mut done_rx));
    }

    #[tokio::test]
    async fn force_cancel_all_pushes_error_and_signals_cancel() {
        let config = test_config();
        let metrics = Arc::new(Metrics::new().unwrap());
        let mut dispatcher = Dispatcher::new(config, metrics.clone());

        use crate::client::router::{BinaryRouter, ClientChannel, WriteWork};

        let router = BinaryRouter::new(4096);
        let channel = ClientChannel::new(router.clone(), metrics.clone());

        let (tx1, rx1) = watch::channel(None);
        let (tx2, rx2) = watch::channel(None);
        for (i, sid, cancel_tx) in [(1, "s1", tx1), (2, "s2", tx2)] {
            let in_flight = InFlight {
                key: (ConnId(1), StreamId::from(sid)),
                backend_id: BackendId(0),
                cancel_tx,
                channel: channel.clone(),
            };
            dispatcher.live.insert(in_flight.key.clone(), RequestId(i));
            dispatcher.in_flight.insert(RequestId(i), in_flight);
        }

        dispatcher.handle_force_cancel_all();

        // Both attempts were told to stop.
        assert!(rx1.has_changed().is_err());
        assert!(rx2.has_changed().is_err());

        // in_flight is drained.
        assert!(dispatcher.in_flight.is_empty());
        assert!(dispatcher.live.is_empty());

        // Each stream got one error terminal frame mentioning the deadline.
        let mut terminals = Vec::new();
        while let Some(work) =
            tokio::time::timeout(std::time::Duration::from_millis(10), router.next_work())
                .await
                .ok()
                .flatten()
        {
            if let WriteWork::Terminal(t) = work {
                terminals.push(t);
            }
        }
        assert_eq!(terminals.len(), 2);
        assert!(terminals.iter().all(|t| t.contains("deadline exceeded")));

        // Counter incremented by 2.
        assert_eq!(metrics.shutdown_force_cancelled_total.get(), 2);
    }

    #[tokio::test]
    async fn new_request_during_shutdown_is_rejected_with_error() {
        let config = test_config();
        let metrics = Arc::new(Metrics::new().unwrap());
        let mut dispatcher = Dispatcher::new(config, metrics.clone());

        use crate::client::router::{BinaryRouter, ClientChannel, WriteWork};

        // Put the dispatcher in shutdown mode (no in-flight, no queue).
        let (done_tx, _done_rx) = oneshot::channel();
        dispatcher.handle_begin_shutdown(done_tx);

        let router = BinaryRouter::new(4096);
        let channel = ClientChannel::new(router.clone(), metrics.clone());

        let req = PendingRequest {
            conn_id: ConnId(1),
            request_id: RequestId(1),
            stream_id: StreamId::from("late"),
            text: "still trying".into(),
            speaker_id: 0,
            channel,
            retries_remaining: 0,
            created_at: std::time::Instant::now(),
            tried_backends: Vec::new(),
            admission: 0,
            free_returns: 0,
        };
        dispatcher.handle_new_request(req);

        // The stream takes no slot.
        assert!(dispatcher.live.is_empty());

        // Queue still empty (request was not enqueued).
        assert_eq!(dispatcher.queue.len(), 0);

        // Client got exactly one error terminal frame.
        let mut terminals = Vec::new();
        while let Some(work) =
            tokio::time::timeout(std::time::Duration::from_millis(10), router.next_work())
                .await
                .ok()
                .flatten()
        {
            if let WriteWork::Terminal(t) = work {
                terminals.push(t);
            }
        }
        assert_eq!(terminals.len(), 1);
        assert!(terminals[0].contains("server shutting down"));
    }

    #[tokio::test]
    async fn stream_completion_during_shutdown_signals_done() {
        // Through-path: BeginShutdown arrives while a backend is Busy,
        // then the StreamCompleted callback flips the backend out of Busy.
        // maybe_signal_drain_complete must fire done_tx via that path.
        let config = test_config();
        let metrics = Arc::new(Metrics::new().unwrap());
        let mut dispatcher = Dispatcher::new(config.clone(), metrics.clone());

        dispatcher.backends[0].state = BackendState::Busy;

        let (done_tx, mut done_rx) = oneshot::channel();
        dispatcher.handle_begin_shutdown(done_tx);

        // Busy backend should hold drain open.
        assert!(
            !dispatcher.drained(&mut done_rx),
            "done must not fire while a backend is Busy"
        );

        // Synthesise a Cancelled outcome to flip the backend out of Busy
        // without going through retry/penalty paths.
        use crate::client::router::{BinaryRouter, ClientChannel};
        use crate::forward::{ForwardOutcome, ForwardResult};

        let router = BinaryRouter::new(1024);
        let channel = ClientChannel::new(router, dispatcher.metrics.clone());
        let result = ForwardResult {
            backend_id: BackendId(0),
            conn_id: ConnId(1),
            request_id: RequestId(1),
            stream_id: StreamId::from("s1"),
            outcome: ForwardOutcome::Cancelled,
            draining: false,
            channel,
            text: "hello".into(),
            speaker_id: 0,
            retries_remaining: 0,
            created_at: std::time::Instant::now(),
            tried_backends: Vec::new(),
            admission: 0,
            free_returns: 0,
        };
        dispatcher.handle_stream_completed(result);

        // Backend is no longer Busy, queue empty, shutting_down=true:
        // maybe_signal_drain_complete should have fired.
        assert!(
            dispatcher.drained(&mut done_rx),
            "done must fire after the last in-flight stream completes during shutdown"
        );
    }

    /// A retry is queued when the shutdown has begun, and goes away without
    /// another attempt.
    #[tokio::test(start_paused = true)]
    async fn drain_is_complete_when_the_last_queued_request_goes_whatever_its_way() {
        let limit = Duration::from_secs(30);
        for way in ["cancelled", "disconnected", "overdue"] {
            for is_last in [true, false] {
                let label = format!("{way}, last: {is_last}");
                let mut mux = TwoInFlight::new(|c| c.queue_timeout = Some(limit)).await;
                let (done_tx, mut done_rx) = oneshot::channel();
                mux.send(DispatchEvent::BeginShutdown { done_tx });
                mux.end(0, ForwardOutcome::BackendCrashed);
                if is_last {
                    mux.end(1, success());
                }
                assert_eq!(mux.health().await.queue_depth, 1, "{label}");
                assert!(done_rx.try_recv().is_err(), "{label}: a retry is left");

                let conn_id = mux.clients[0].0;
                match way {
                    "cancelled" => mux.send(DispatchEvent::CancelStream {
                        conn_id,
                        stream_id: StreamId::from("s1"),
                    }),
                    "disconnected" => mux.send(DispatchEvent::ClientDisconnected(conn_id)),
                    _ => tokio::time::sleep(limit).await,
                }
                assert_eq!(mux.health().await.queue_depth, 0, "{label}");
                assert_eq!(done_rx.try_recv().is_ok(), is_last, "{label}");
                if !is_last {
                    mux.end(1, success());
                    mux.health().await;
                    assert!(done_rx.try_recv().is_ok(), "{label}: never done");
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn force_cancel_ends_queued_and_running_requests_and_nothing_is_dispatched_after_it() {
        let mut mux = TwoInFlight::new(|_| {}).await;
        let (done_tx, _done_rx) = oneshot::channel();
        mux.send(DispatchEvent::BeginShutdown { done_tx });
        // The retry waits for backend 1.
        mux.end(0, ForwardOutcome::BackendCrashed);
        assert_eq!(mux.health().await.queue_depth, 1);

        mux.send(DispatchEvent::ForceCancelAll);
        mux.end(1, ForwardOutcome::Cancelled);
        let mut job_rx = announce(&mux.dispatch_tx, 1, 2);
        let health = mux.health().await;
        assert_eq!(health.backends[1].state, "ready");
        assert!(job_rx.try_recv().is_err(), "dispatched after it");
        assert_eq!((health.queue_depth, mux.metrics.queue_depth.get()), (0, 0));
        for (_, client) in &mux.clients {
            let errors = waiting_errors(client);
            assert_eq!(errors, ["server shutting down: deadline exceeded"]);
        }
        let errors = mux.metrics.requests_total.with_label_values(&["error"]);
        let forced = &mux.metrics.shutdown_force_cancelled_total;
        assert_eq!((errors.get(), forced.get()), (2, 2));
    }

    /// The deadline can expire before the dispatcher got to the `BeginShutdown`.
    #[tokio::test]
    async fn force_cancel_alone_refuses_new_requests() {
        let mux = TwoInFlight::new(|_| {}).await;
        mux.send(DispatchEvent::ForceCancelAll);
        let (late, client) = crate::test_support::routed_request();
        mux.send(DispatchEvent::NewRequest(late));
        assert_eq!(mux.health().await.queue_depth, 0);
        assert_eq!(waiting_errors(&client), ["server shutting down"]);
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    use crate::client::router::{BinaryRouter, WriteWork};
    use futures_util::FutureExt;

    /// A dispatcher whose only backend is running request 1, stream "s1" of
    /// connection 1. Connections are created on first use.
    struct Fixture {
        dispatcher: Dispatcher,
        conns: HashMap<u64, (Arc<BinaryRouter>, ClientChannel)>,
        cancel_rx: watch::Receiver<Option<tokio::time::Instant>>,
        /// How many requests were submitted.
        starts: u64,
    }

    fn key(conn: u64) -> StreamKey {
        (ConnId(conn), StreamId::from("s1"))
    }

    impl Fixture {
        fn new() -> Self {
            let config = crate::test_support::config(vec!["127.0.0.1:9100".parse().unwrap()]);
            let metrics = Arc::new(Metrics::new().unwrap());
            let mut f = Self {
                dispatcher: Dispatcher::new(config, metrics),
                conns: HashMap::new(),
                cancel_rx: watch::channel(None).1,
                starts: 0,
            };
            f.start(1, 1);
            f.run_next();
            assert_eq!(f.frames(1), ["queued"]);
            f
        }

        fn channel(&mut self, conn: u64) -> ClientChannel {
            let metrics = self.dispatcher.metrics.clone();
            let (_, channel) = self.conns.entry(conn).or_insert_with(|| {
                let router = BinaryRouter::new(4096);
                (router.clone(), ClientChannel::new(router, metrics))
            });
            channel.clone()
        }

        /// Submit a request the way the client reader does.
        fn submit(&mut self, conn: u64, request: u64, stream: &str, text: &str) {
            let channel = self.channel(conn);
            self.starts += 1;
            self.dispatcher.handle_new_request(PendingRequest {
                conn_id: ConnId(conn),
                request_id: RequestId(request),
                stream_id: StreamId::from(stream),
                text: text.into(),
                speaker_id: 0,
                channel,
                retries_remaining: 1,
                created_at: Instant::now(),
                tried_backends: Vec::new(),
                admission: 0,
                free_returns: 0,
            });
        }

        fn start(&mut self, conn: u64, request: u64) {
            self.submit(conn, request, "s1", "hi");
        }

        /// Put the request at the head of the queue on the backend, without a
        /// forward task: the test plays that part.
        fn run_next(&mut self) {
            let req = self.dispatcher.queue.remove_at(0).unwrap();
            let (cancel_tx, cancel_rx) = watch::channel(None);
            self.cancel_rx = cancel_rx;
            self.dispatcher.backends[0].state = BackendState::Busy;
            let in_flight = InFlight {
                key: req.key(),
                backend_id: BackendId(0),
                cancel_tx,
                channel: req.channel,
            };
            self.dispatcher.in_flight.insert(req.request_id, in_flight);
        }

        /// The forward task of stream "s1" passes on one chunk.
        fn audio(&mut self, conn: u64, request: u64, word: &str) {
            let chunk = bytes::Bytes::copy_from_slice(word.as_bytes());
            self.channel(conn).push_chunk(
                &"s1".into(),
                RequestId(request),
                chunk,
                tokio::time::Instant::now(),
            );
        }

        /// The forward task of stream "s1" reports `outcome`.
        fn complete(&mut self, conn: u64, request: u64, outcome: ForwardOutcome, retries: u32) {
            let channel = self.channel(conn);
            self.dispatcher.backends[0].state = BackendState::Busy;
            self.dispatcher.handle_stream_completed(ForwardResult {
                backend_id: BackendId(0),
                conn_id: ConnId(conn),
                request_id: RequestId(request),
                stream_id: StreamId::from("s1"),
                outcome,
                draining: false,
                channel,
                text: "hi".into(),
                speaker_id: 0,
                retries_remaining: retries,
                created_at: Instant::now(),
                tried_backends: Vec::new(),
                admission: 0,
                free_returns: 0,
            });
        }

        /// What waits for the client, in the order the writer would send it:
        /// text frames by type and stream id, chunks by payload.
        fn tagged_frames(&self, conn: u64) -> Vec<String> {
            let mut frames = Vec::new();
            while let Some(Some(work)) = self.conns[&conn].0.next_work().now_or_never() {
                frames.push(match work {
                    WriteWork::Chunk(b) => String::from_utf8(b.frame.to_vec()).unwrap(),
                    WriteWork::Text(json) | WriteWork::Terminal(json) => {
                        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
                        let field = |name: &str| v[name].as_str().unwrap().to_owned();
                        format!("{} {}", field("type"), field("stream_id"))
                    }
                });
            }
            frames
        }

        /// The same without the stream ids.
        fn frames(&self, conn: u64) -> Vec<String> {
            let mut frames = self.tagged_frames(conn);
            for frame in &mut frames {
                frame.truncate(frame.find(' ').unwrap_or(frame.len()));
            }
            frames
        }

        /// Requests counted as (success, retry, error), and TTFC observations.
        fn counted(&self) -> ([u64; 3], u64) {
            let metrics = &self.dispatcher.metrics;
            let count = |status| metrics.requests_total.with_label_values(&[status]).get();
            let ttfc = metrics.ttfc_seconds.get_sample_count();
            (["success", "retry", "error"].map(count), ttfc)
        }

        /// The backend's requests, error rate and consecutive failures.
        fn scored(&self) -> (u64, f64, u32) {
            let b = &self.dispatcher.backends[0];
            let failures = b.circuit.consecutive_failures();
            (b.scoring.total_requests, b.scoring.error_rate(), failures)
        }
    }

    fn success() -> ForwardOutcome {
        ForwardOutcome::Success {
            ttfc: std::time::Duration::from_millis(1),
            first_chunk_at: Instant::now(),
            audio_duration: 1.0,
        }
    }

    fn refused() -> ForwardOutcome {
        ForwardOutcome::SlotLost(ConnectionLoss::Failed("Worker busy".into()))
    }

    #[tokio::test]
    async fn completion_and_cancel_touch_only_their_own_connection() {
        let mut f = Fixture::new();
        f.start(2, 2); // same stream_id, other connection, queued
        assert_eq!(f.dispatcher.live.len(), 2);

        f.dispatcher.handle_cancel(key(3));
        assert_eq!(f.dispatcher.queue.len(), 1);

        f.dispatcher.handle_cancel(key(2));
        assert_eq!(f.dispatcher.queue.len(), 0);
        assert!(!f.cancel_rx.has_changed().unwrap());
        assert!(f.dispatcher.in_flight.contains_key(&RequestId(1)));

        f.start(2, 3);
        f.complete(1, 1, success(), 1);
        assert_eq!(f.dispatcher.live, HashMap::from([(key(2), RequestId(3))]));
    }

    #[tokio::test]
    async fn late_completion_after_reuse_sends_nothing_and_is_not_retried() {
        // Outcome of the old attempt, and what the backend's record shows for
        // it alone and after the replacement's success.
        for (outcome, alone, after_success) in [
            (success as fn() -> _, (1, 0.0, 0), (2, 0.0, 0)),
            (|| ForwardOutcome::BackendCrashed, (1, 1.0, 1), (2, 0.5, 1)),
            (refused, (0, 0.0, 0), (1, 0.0, 0)),
        ] {
            let label = format!("{:?}", outcome());

            // While the replacement is live.
            let mut f = Fixture::new();
            f.dispatcher.handle_cancel(key(1));
            f.start(1, 2);
            assert_eq!(f.frames(1), ["queued"]);
            f.complete(1, 1, outcome(), 1);
            assert!(f.frames(1).is_empty(), "{label}");
            assert_eq!(f.dispatcher.queue.len(), 1, "only the new request");
            assert_eq!(f.dispatcher.live, HashMap::from([(key(1), RequestId(2))]));
            assert_eq!(f.scored(), alone, "{label}");

            // After the replacement ended.
            let mut f = Fixture::new();
            f.dispatcher.handle_cancel(key(1));
            f.start(1, 2);
            f.run_next();
            f.complete(1, 2, success(), 1);
            assert_eq!(f.frames(1), ["queued", "done"]);
            f.complete(1, 1, outcome(), 1);
            assert!(f.frames(1).is_empty(), "{label}");
            assert_eq!(f.dispatcher.queue.len(), 0, "retried after {label}");
            assert!(f.dispatcher.live.is_empty(), "{label}");
            assert_eq!(f.scored(), after_success, "{label}");
        }
    }

    /// A rejection the client has not read yet must not follow the ack of the
    /// accepted start that came after it.
    #[tokio::test]
    async fn unsent_rejection_precedes_the_ack_of_the_next_start_with_that_id() {
        let mut f = Fixture::new();
        for (i, id) in ["a", "b", "c", "d"].into_iter().enumerate() {
            f.submit(2, 10 + i as u64, id, "hi");
        }
        f.start(2, 20); // over the stream limit
        f.dispatcher.handle_cancel((ConnId(2), StreamId::from("a")));
        f.start(2, 21);
        (0..4).for_each(|_| f.run_next());
        f.audio(2, 21, "audio");
        f.complete(2, 21, success(), 1);

        let expected = [
            "queued b",
            "queued c",
            "queued d",
            "error s1",
            "queued s1",
            "audio",
            "done s1",
        ];
        assert_eq!(f.tagged_frames(2), expected);
    }

    #[tokio::test]
    async fn unsent_tail_of_a_finished_stream_precedes_the_ack_of_its_successor() {
        let mut f = Fixture::new();
        f.audio(1, 1, "old");
        f.complete(1, 1, success(), 1);
        f.start(1, 2);
        f.run_next();
        f.audio(1, 2, "new");
        f.complete(1, 2, success(), 1);
        assert_eq!(f.frames(1), ["old", "done", "queued", "new", "done"]);
    }

    /// With nothing sent yet, a cancel takes back the ack and audio of its own
    /// request, not the earlier rejection, other streams or a later request.
    #[tokio::test]
    async fn cancel_takes_back_exactly_its_own_unsent_frames() {
        let mut f = Fixture::new();
        for (i, id) in ["a", "b", "c", "d"].into_iter().enumerate() {
            f.submit(2, 10 + i as u64, id, "hi");
        }
        f.start(2, 20); // over the stream limit
        f.dispatcher.handle_cancel((ConnId(2), StreamId::from("a")));
        f.start(2, 21);
        f.audio(2, 21, "cancelled");
        f.dispatcher.handle_cancel(key(2));
        f.start(2, 22);
        f.audio(2, 21, "late");
        f.audio(2, 22, "audio");

        let expected = [
            "queued b",
            "queued c",
            "queued d",
            "error s1",
            "queued s1",
            "audio",
        ];
        assert_eq!(f.tagged_frames(2), expected);
    }

    #[tokio::test]
    async fn duplicate_start_is_answered_without_naming_the_live_stream() {
        // The empty text must not get its own rejection, which ends the stream.
        for text in ["hi", ""] {
            let mut f = Fixture::new();
            f.audio(1, 1, "one");
            f.submit(1, 2, "s1", text);
            f.audio(1, 1, "two");
            f.complete(1, 1, success(), 1);
            assert_eq!(f.tagged_frames(1), ["error ", "one", "two", "done s1"]);
        }
    }

    /// The request metrics describe what the client saw, the backend's record
    /// what the attempt did.
    #[tokio::test]
    async fn completion_nobody_waits_for_counts_only_for_the_backend() {
        type Ending = fn(&mut Fixture);
        // How the request ended for the client, and the error frames it got.
        let endings: [(&str, Ending, u64); 3] = [
            ("cancel", |f| f.dispatcher.handle_cancel(key(1)), 0),
            (
                "disconnect",
                |f| f.dispatcher.handle_client_disconnected(ConnId(1)),
                0,
            ),
            (
                "force-cancel",
                |f| f.dispatcher.handle_force_cancel_all(),
                1,
            ),
        ];
        for (label, end, errors) in endings {
            let mut f = Fixture::new();
            end(&mut f);
            f.complete(1, 1, success(), 1);
            assert_eq!(f.counted(), ([0, 0, errors], 0), "{label}, success");
            assert_eq!(f.scored(), (1, 0.0, 0), "{label}, success");
            assert!(f.dispatcher.backends[0].scoring.ttfc_ewma_ms() > 0.0);

            for retries in [1, 0] {
                let mut f = Fixture::new();
                end(&mut f);
                f.complete(1, 1, ForwardOutcome::BackendCrashed, retries);
                assert_eq!(f.counted(), ([0, 0, errors], 0), "{label}, crash");
                assert_eq!(f.scored(), (1, 1.0, 1), "{label}, crash");
            }
        }

        // A client that still waits is counted.
        let mut f = Fixture::new();
        f.complete(1, 1, ForwardOutcome::BackendCrashed, 1);
        assert_eq!(f.counted(), ([0, 1, 0], 0));
        f.run_next();
        f.complete(1, 1, success(), 0);
        assert_eq!(f.counted(), ([1, 1, 0], 1));
    }

    /// Request 1 is in flight. The counts are those of success, error, cancelled
    /// and retry, and then come the requests that are still in flight.
    #[tokio::test(start_paused = true)]
    async fn every_start_is_counted_once_by_how_it_ended() {
        const CRASHED: ForwardOutcome = ForwardOutcome::BackendCrashed;
        for (ending, counts, active) in [
            ("done", [1, 0, 0, 0], 0),
            ("no retries left", [0, 1, 0, 1], 0),
            ("queued for too long", [0, 1, 0, 0], 1),
            ("lost with its task", [0, 1, 0, 0], 0),
            ("queued at the shutdown", [0, 1, 0, 0], 1),
            ("in flight at the deadline", [0, 1, 0, 0], 0),
            ("retry waits at the deadline", [0, 1, 0, 1], 0),
            ("duplicate id", [0, 1, 0, 0], 1),
            ("empty text", [0, 1, 0, 0], 1),
            ("stream limit", [0, 1, 0, 0], 1),
            ("queue full", [0, 1, 0, 0], 1),
            ("after the shutdown", [0, 1, 0, 0], 1),
            ("cancelled in flight", [0, 0, 1, 0], 0),
            ("cancelled in flight, then done", [0, 0, 1, 0], 0),
            ("cancelled in the queue", [0, 0, 1, 0], 1),
            ("client gone, in flight", [0, 0, 1, 0], 0),
            ("client gone, in the queue", [0, 0, 1, 0], 1),
            ("cancelled in the shutdown", [0, 0, 1, 0], 0),
        ] {
            let mut f = Fixture::new();
            if ending.contains("queue") && ending != "queue full" {
                f.start(2, 2);
            }
            if ending.contains("shutdown") {
                f.dispatcher.handle_begin_shutdown(oneshot::channel().0);
            }
            match ending {
                "done" => f.complete(1, 1, success(), 1),
                "no retries left" => {
                    f.complete(1, 1, CRASHED, 1);
                    f.run_next();
                    f.complete(1, 1, CRASHED, 0);
                }
                "queued for too long" => {
                    Arc::make_mut(&mut f.dispatcher.config).queue_timeout = Some(Duration::ZERO);
                    f.dispatcher.fail_overdue_requests();
                }
                "lost with its task" => {
                    f.dispatcher.handle_connect_task_panicked(BackendId(0), 0);
                }
                "queued at the shutdown" => {}
                "in flight at the deadline" => f.dispatcher.handle_force_cancel_all(),
                "retry waits at the deadline" => {
                    f.complete(1, 1, CRASHED, 1);
                    f.dispatcher.handle_force_cancel_all();
                }
                "duplicate id" => f.start(1, 2),
                "empty text" => f.submit(1, 2, "s2", ""),
                "stream limit" => {
                    let ids = ["a", "b", "c", "d"].into_iter();
                    ids.for_each(|id| f.submit(1, 2, id, "hi"));
                }
                "queue full" => (2..=66).for_each(|i| f.start(i, i)),
                "after the shutdown" => f.start(2, 2),
                "cancelled in the queue" => f.dispatcher.handle_cancel(key(2)),
                "client gone, in flight" => f.dispatcher.handle_client_disconnected(ConnId(1)),
                "client gone, in the queue" => f.dispatcher.handle_client_disconnected(ConnId(2)),
                _ => f.dispatcher.handle_cancel(key(1)),
            }
            if ending.ends_with("then done") {
                f.complete(1, 1, success(), 1);
            }
            let counted = |f: &Fixture| {
                let requests = &f.dispatcher.metrics.requests_total;
                ["success", "error", "cancelled", "retry"]
                    .map(|status| requests.with_label_values(&[status]).get())
            };
            assert_eq!(counted(&f), counts, "{ending}");
            assert_eq!(f.dispatcher.snapshot().active_streams, active, "{ending}");

            // Whatever is left ends with its client, and nothing ends twice.
            for conn in f.conns.keys().chain(f.conns.keys()) {
                f.dispatcher.handle_client_disconnected(ConnId(*conn));
            }
            let ended = counted(&f)[..3].iter().sum::<u64>();
            assert_eq!(ended, f.starts, "{ending}: all");
            assert_eq!(f.dispatcher.snapshot().active_streams, 0, "{ending}: all");
        }
    }

    #[tokio::test]
    async fn id_stays_live_between_retries_and_is_freed_by_the_final_error() {
        let mut f = Fixture::new();
        f.complete(1, 1, ForwardOutcome::BackendCrashed, 1);
        f.start(1, 2);
        assert_eq!(f.frames(1), ["error"], "duplicate while awaiting retry");
        f.dispatcher.handle_cancel(key(1));
        assert_eq!(f.dispatcher.queue.len(), 0);
        assert!(f.dispatcher.live.is_empty());

        let mut f = Fixture::new();
        f.complete(1, 1, ForwardOutcome::BackendCrashed, 0);
        assert_eq!(f.frames(1), ["error"]);
        assert!(f.dispatcher.live.is_empty());
    }

    #[tokio::test]
    async fn retry_survives_a_full_queue_and_admission_stays_bounded() {
        let mut f = Fixture::new();
        let depth = f.dispatcher.config.max_queue_depth as u64;
        for i in 2..2 + depth {
            f.start(i, i);
            assert_eq!(f.frames(i), ["queued"]);
        }
        f.start(100, 100);
        assert_eq!(f.frames(100), ["error"], "rejected, so no ack");

        f.complete(1, 1, ForwardOutcome::BackendCrashed, 1);
        assert_eq!(f.dispatcher.queue.len() as u64, depth + 1);
        f.start(101, 101);
        assert_eq!(f.frames(101), ["error"]);
        assert_eq!(f.dispatcher.live.len() as u64, depth + 1);

        f.run_next();
        f.complete(1, 1, success(), 0);
        assert_eq!(f.frames(1), ["done"]);
    }

    /// However streams end, the connection can then open exactly
    /// `max_streams_per_conn` new ones.
    #[tokio::test]
    async fn stream_slots_are_exact_after_every_ending() {
        type Ending = fn(&mut Fixture);
        let endings: [(&str, Ending); 8] = [
            ("done", |f| f.complete(1, 1, success(), 1)),
            ("retries exhausted", |f| {
                f.complete(1, 1, ForwardOutcome::BackendCrashed, 1);
                f.run_next();
                f.complete(1, 1, ForwardOutcome::BackendCrashed, 0);
            }),
            ("cancel while queued for a retry", |f| {
                f.complete(1, 1, ForwardOutcome::BackendCrashed, 1);
                f.dispatcher.handle_cancel(key(1));
            }),
            ("cancel in flight, still draining", |f| {
                f.dispatcher.handle_cancel(key(1));
            }),
            ("cancel in flight, drained", |f| {
                f.dispatcher.handle_cancel(key(1));
                f.dispatcher.handle_cancel(key(1));
                f.complete(1, 1, ForwardOutcome::Cancelled, 1);
            }),
            ("duplicate id", |f| {
                f.start(1, 2);
                f.complete(1, 1, success(), 1);
            }),
            ("queue full", |f| {
                let depth = f.dispatcher.config.max_queue_depth as u64;
                (2..2 + depth).for_each(|i| f.start(i, i));
                f.submit(1, 100, "s2", "hi");
                (2..2 + depth).for_each(|i| f.dispatcher.handle_cancel(key(i)));
                f.complete(1, 1, success(), 1);
            }),
            ("empty text", |f| {
                f.submit(1, 2, "s2", "");
                f.complete(1, 1, success(), 1);
            }),
        ];
        for (label, end) in endings {
            let mut f = Fixture::new();
            end(&mut f);
            f.frames(1);
            for (i, id) in ["a", "b", "c", "d", "e"].into_iter().enumerate() {
                f.submit(1, 200 + i as u64, id, "hi");
            }
            let expected = ["queued", "queued", "queued", "queued", "error"];
            assert_eq!(f.frames(1), expected, "after {label}");
        }
    }

    #[tokio::test]
    async fn cancel_just_before_the_end_of_the_attempt_is_final() {
        // Outcome, and whether it counts as a failure of the backend.
        for (outcome, failures) in [
            (ForwardOutcome::BackendCrashed, 1),
            (ForwardOutcome::BackendHung, 1),
            (ForwardOutcome::MalformedResponse("x".into()), 1),
            (refused(), 0),
            (success(), 0),
        ] {
            let label = format!("{outcome:?}");
            let mut f = Fixture::new();
            f.dispatcher.handle_cancel(key(1));
            f.complete(1, 1, outcome, 1);

            assert!(f.frames(1).is_empty(), "{label}");
            assert_eq!(f.dispatcher.queue.len(), 0, "retried after {label}");
            assert!(f.dispatcher.live.is_empty(), "{label}");
            let backend = &f.dispatcher.backends[0];
            assert_eq!(backend.circuit.consecutive_failures(), failures, "{label}");
            assert_eq!(backend.state, BackendState::Connecting, "{label}");
        }
    }

    #[tokio::test]
    async fn cancel_discards_buffered_frames_and_shuts_out_the_old_attempt() {
        let mut f = Fixture::new();
        f.audio(1, 1, "old");
        f.dispatcher.handle_cancel(key(1));
        f.audio(1, 1, "late");
        assert!(f.frames(1).is_empty());

        // Same id again while the old attempt has still not seen the cancel.
        f.start(1, 2);
        f.audio(1, 1, "later");
        f.complete(1, 1, success(), 1);
        f.run_next();
        f.audio(1, 2, "new");
        f.complete(1, 2, success(), 1);
        assert_eq!(f.frames(1), ["queued", "new", "done"]);

        // Cancelled before the writer got to its ack.
        f.start(1, 3);
        f.dispatcher.handle_cancel(key(1));
        assert!(f.frames(1).is_empty());
    }

    #[tokio::test]
    async fn cancel_keeps_the_unsent_tail_of_a_finished_stream_with_the_same_id() {
        let mut f = Fixture::new();
        f.audio(1, 1, "tail");
        f.complete(1, 1, success(), 1);
        f.start(1, 2);
        f.run_next();
        f.audio(1, 2, "cancelled");
        f.dispatcher.handle_cancel(key(1));
        assert_eq!(f.frames(1), ["tail", "done"]);
    }

    #[tokio::test]
    async fn force_cancel_then_success_sends_one_terminal() {
        let mut f = Fixture::new();
        f.dispatcher.handle_force_cancel_all();
        f.audio(1, 1, "late");
        f.complete(1, 1, success(), 1);
        assert_eq!(f.frames(1), ["error"]);
    }

    #[tokio::test]
    async fn disconnect_releases_only_that_connections_requests() {
        let mut f = Fixture::new();
        f.start(3, 4);
        f.dispatcher.handle_client_disconnected(ConnId(3));
        assert!(!f.cancel_rx.has_changed().unwrap());
        assert!(f.dispatcher.in_flight.contains_key(&RequestId(1)));

        f.submit(1, 2, "s2", "hi");
        f.start(2, 3); // same stream_id as the in-flight one
        f.dispatcher.handle_client_disconnected(ConnId(1));

        assert!(f.cancel_rx.has_changed().unwrap() && f.cancel_rx.borrow().is_some());
        assert!(f.dispatcher.in_flight.is_empty());
        assert_eq!(f.dispatcher.queue.len(), 1);
        assert_eq!(f.dispatcher.live, HashMap::from([(key(2), RequestId(3))]));

        // Its failure was already on the way: still no retry.
        f.complete(1, 1, ForwardOutcome::BackendCrashed, 1);
        assert_eq!(f.dispatcher.queue.len(), 1);
        f.run_next();
        f.complete(2, 3, success(), 1);
        assert_eq!(f.frames(2), ["queued", "done"]);
    }

    #[tokio::test]
    async fn disconnect_of_the_last_queued_retry_completes_the_shutdown_drain() {
        let mut f = Fixture::new();
        let (done_tx, mut done_rx) = oneshot::channel();
        f.dispatcher.handle_begin_shutdown(done_tx);
        f.complete(1, 1, ForwardOutcome::BackendCrashed, 1);
        assert_eq!(f.dispatcher.queue.len(), 1);
        let retry = f.dispatcher.queue.peek_at(0).unwrap();
        assert_eq!((retry.conn_id, retry.request_id), (ConnId(1), RequestId(1)));
        assert!(
            !f.dispatcher.drained(&mut done_rx),
            "a retry is still queued"
        );

        f.dispatcher.handle_client_disconnected(ConnId(1));
        assert_eq!(f.dispatcher.queue.len(), 0);
        assert!(f.dispatcher.drained(&mut done_rx));
    }
}

#[cfg(test)]
mod warm_slot_tests {
    use super::connect::FAILED_CONNECTS_TO_OPEN;
    use super::*;
    use crate::backend::circuit::CircuitBreaker;
    use crate::client::router::BinaryRouter;
    use crate::test_support::{
        FakeBackend, Logs, Mux, OnAccept, Seen, TestClient, WAIT, busy_until, hold_clock,
        routed_request, settle, spawn_lingering_backend, spawn_scripted_backend, waiting_errors,
    };
    use std::net::SocketAddr;
    use std::time::Duration;
    use tokio::time::advance;

    const MS: Duration = Duration::from_millis(1);

    /// The bounds of the first two backoffs: 100 and 250 ms, less the jitter. A
    /// connect after a backoff never comes sooner, however loaded the machine
    /// is. The later ones are left out only because they take long.
    const BACKOFFS: [Duration; 2] = [Duration::from_millis(75), Duration::from_millis(187)];

    /// A dispatcher the test drives by hand, all backends `Connecting` with
    /// their first connection. The addresses refuse connects.
    fn dispatcher(backends: usize) -> Dispatcher {
        dispatcher_for(vec!["127.0.0.1:1".parse().unwrap(); backends])
    }

    fn dispatcher_for(addrs: Vec<SocketAddr>) -> Dispatcher {
        let metrics = Arc::new(Metrics::new().unwrap());
        let mut d = Dispatcher::new(crate::test_support::config(addrs), metrics);
        for b in &mut d.backends {
            b.state = BackendState::Connecting;
            b.epoch = 1;
        }
        d
    }

    /// Announce the backend's current connection; the test holds its other end.
    fn announce_now(d: &mut Dispatcher, backend: usize) -> oneshot::Receiver<SlotJob> {
        let (slot, job_rx) = oneshot::channel();
        let epoch = d.backends[backend].epoch;
        d.handle_connection_established(BackendId(backend), epoch, slot);
        job_rx
    }

    /// The same for a connection that has been ready for a while.
    fn announce(d: &mut Dispatcher, backend: usize) -> oneshot::Receiver<SlotJob> {
        let job_rx = announce_now(d, backend);
        d.backends[backend].ready_since = Instant::now().checked_sub(MIN_READY_TIME);
        job_rx
    }

    fn assert_clean(d: &Dispatcher, backend: usize) {
        let b = &d.backends[backend];
        assert_eq!(b.scoring.total_requests, 0);
        assert_eq!(b.scoring.ttfc_ewma_ms(), 0.0);
        assert_eq!(b.circuit.consecutive_failures(), 0);
        assert_eq!(b.reconnect_attempt, 0);
        b.assert_invariants();
    }

    fn request_with_retries(retries: u32) -> PendingRequest {
        let mut request = crate::test_support::request();
        request.retries_remaining = retries;
        request
    }

    fn closed() -> ConnectionLoss {
        ConnectionLoss::Closed("test".into())
    }

    fn failed() -> ConnectionLoss {
        ConnectionLoss::Failed("test".into())
    }

    /// The attempt that took this job ends with `outcome`.
    fn complete(d: &mut Dispatcher, backend: usize, job: SlotJob, outcome: ForwardOutcome) {
        let result = ForwardResult::new(BackendId(backend), job.request, outcome);
        d.handle_stream_completed(result);
    }

    /// The same, and the connection is still to be drained.
    fn complete_draining(
        d: &mut Dispatcher,
        backend: usize,
        job: SlotJob,
        outcome: ForwardOutcome,
    ) {
        let mut result = ForwardResult::new(BackendId(backend), job.request, outcome);
        result.draining = true;
        d.handle_stream_completed(result);
    }

    #[tokio::test]
    async fn backend_is_draining_from_the_result_until_the_end_of_the_drain() {
        // Outcome, whether the request is retried, and the failed connects in a
        // row after it.
        for (outcome, retried, failed_connects) in [
            (success(), false, 0),
            (ForwardOutcome::BackendCrashed, true, 0),
            (ForwardOutcome::MalformedResponse("x".into()), true, 0),
            (ForwardOutcome::BackendError("x".into()), true, 0),
            (ForwardOutcome::SlotLost(failed()), true, 1),
            // These only if the slot has a standby.
            (ForwardOutcome::SlotLost(closed()), true, 0),
            (ForwardOutcome::BackendHung, true, 0),
            (ForwardOutcome::Cancelled, false, 0),
        ] {
            let label = format!("{outcome:?}");
            let mut d = dispatcher(1);
            let mut job_rx = announce(&mut d, 0);
            d.handle_new_request(request_with_retries(3));
            complete_draining(&mut d, 0, job_rx.try_recv().unwrap(), outcome);
            let queued = usize::from(retried);
            assert_eq!((d.queue.len(), d.live.len()), (queued, queued), "{label}");
            assert_eq!(d.in_flight.len(), 0, "{label}");

            // Neither a request nor the end of another connection changes that.
            d.handle_new_request(request_with_retries(3));
            d.handle_drain_ended(BackendId(0), 0);
            assert_eq!(d.queue.len(), queued + 1, "{label}");
            assert_shown(&d, "closed", "draining");
            assert_eq!(d.backends[0].epoch, 1, "{label}: reconnected");

            d.handle_drain_ended(BackendId(0), 1);
            assert_shown(&d, "closed", "connecting");
            assert_eq!(d.backends[0].epoch, 2, "{label}");
            assert_eq!(d.backends[0].reconnect_attempt, failed_connects, "{label}");
        }
    }

    /// The same event again, in every state of the connection that came after; and
    /// one for that connection when it is not being drained.
    #[tokio::test]
    async fn stale_end_of_a_drain_changes_nothing() {
        type Setup = fn(&mut Dispatcher, &mut oneshot::Receiver<SlotJob>);
        let setups: [(Setup, BackendState); 5] = [
            (|_, _| {}, BackendState::Connecting),
            (|d, job_rx| *job_rx = announce(d, 0), BackendState::Ready),
            (
                |d, _| d.handle_new_request(request_with_retries(3)),
                BackendState::Busy,
            ),
            (
                |d, _| {
                    let key = d.live.keys().next().unwrap().clone();
                    d.handle_cancel(key);
                },
                BackendState::Draining,
            ),
            (
                |d, _| {
                    let _ = d.backends[0].circuit.record_failed_connect(true);
                    d.backends[0].state = BackendState::Disconnected;
                },
                BackendState::Disconnected,
            ),
        ];
        let mut d = dispatcher(1);
        let mut job_rx = announce(&mut d, 0);
        d.handle_new_request(request_with_retries(3));
        complete_draining(&mut d, 0, job_rx.try_recv().unwrap(), success());
        d.handle_drain_ended(BackendId(0), 1);
        for (setup, state) in setups {
            setup(&mut d, &mut job_rx);
            let epoch = d.backends[0].epoch;
            assert_eq!(d.backends[0].state, state);
            d.handle_drain_ended(BackendId(0), 1);
            assert_eq!((d.backends[0].state, d.backends[0].epoch), (state, epoch));
            if state != BackendState::Draining {
                d.handle_drain_ended(BackendId(0), epoch);
                assert_eq!((d.backends[0].state, d.backends[0].epoch), (state, epoch));
            }
        }
    }

    /// Whichever ends first.
    #[tokio::test]
    async fn backend_is_probed_after_both_the_cooldown_and_the_drain() {
        for drain_first in [true, false] {
            let mut d = dispatcher(1);
            d.backends[0].circuit = CircuitBreaker::new(1);
            let mut job_rx = announce(&mut d, 0);
            d.handle_new_request(request_with_retries(0));
            let crashed = ForwardOutcome::BackendCrashed;
            complete_draining(&mut d, 0, job_rx.try_recv().unwrap(), crashed);
            assert_shown(&d, "open", "circuit_open");
            assert_eq!(d.snapshot().backends[0].state, "draining");
            if drain_first {
                d.handle_drain_ended(BackendId(0), 1);
                assert_shown(&d, "open", "circuit_open");
                assert_eq!(d.backends[0].state, BackendState::Disconnected);
            } else {
                d.handle_backend_recovered(BackendId(0));
                assert_shown(&d, "half_open", "draining");
            }
            assert_eq!(d.backends[0].epoch, 1, "reconnected");
            if drain_first {
                d.handle_backend_recovered(BackendId(0));
            } else {
                d.handle_drain_ended(BackendId(0), 1);
            }
            assert_shown(&d, "half_open", "connecting");
            assert_eq!(d.backends[0].epoch, 2);
        }
    }

    /// The retry is one more request to wait for, the drains are not.
    #[tokio::test]
    async fn shutdown_waits_for_the_last_result_but_not_for_the_drain_after_it() {
        for outcome in [success(), ForwardOutcome::BackendCrashed] {
            let label = format!("{outcome:?}");
            let mut d = dispatcher(1);
            let mut job_rx = announce(&mut d, 0);
            d.handle_new_request(request_with_retries(1));
            let (done_tx, mut done_rx) = oneshot::channel();
            d.handle_begin_shutdown(done_tx);
            assert!(!d.drained(&mut done_rx), "{label}: in flight");
            let crashed = ForwardOutcome::BackendCrashed;
            complete_draining(&mut d, 0, job_rx.try_recv().unwrap(), crashed);
            assert!(!d.drained(&mut done_rx), "{label}: a retry is queued");
            d.handle_drain_ended(BackendId(0), 1);
            let mut job_rx = announce(&mut d, 0);
            assert!(!d.drained(&mut done_rx), "{label}: the retry is in flight");

            complete_draining(&mut d, 0, job_rx.try_recv().unwrap(), outcome);
            assert!(d.live.is_empty(), "{label}");
            assert_eq!(d.backends[0].state, BackendState::Draining, "{label}");
            assert!(d.drained(&mut done_rx), "{label}: waits for the drain");
        }
    }

    #[tokio::test]
    async fn request_handed_to_a_dead_slot_moves_on_unchanged() {
        let mut d = dispatcher(2);
        drop(announce(&mut d, 0));
        let mut live = announce(&mut d, 1);
        d.handle_new_request(request_with_retries(3));

        let job = live.try_recv().expect("not dispatched to the live backend");
        assert_eq!(job.request.retries_remaining, 3);
        assert!(job.request.tried_backends.is_empty());
        assert_eq!((d.queue.len(), d.in_flight.len(), d.live.len()), (0, 1, 1));
        assert_eq!(d.in_flight.len(), 1);
        assert_eq!(d.backends[0].state, BackendState::Disconnected);

        // The dead slot's own report crossed with the dispatch.
        lose(&mut d, closed());
        assert_eq!(d.backends[0].state, BackendState::Connecting);
        assert_eq!(d.backends[0].epoch, 2, "not reconnected");
        assert_clean(&d, 0);
        d.handle_connection_lost(BackendId(0), 1, closed(), true);
        assert_eq!(d.backends[0].epoch, 2, "reconnected twice");
    }

    /// The idle task saw the backend refuse and gave the slot up, and a request
    /// gets to the dispatcher before that report does.
    #[tokio::test]
    async fn refusal_that_crosses_with_a_hand_off_still_backs_off() {
        let refusing = spawn_scripted_backend(|_| OnAccept::Serve).await;
        let mut d = dispatcher_for(vec![refusing.addr, "127.0.0.1:1".parse().unwrap()]);
        drop(announce(&mut d, 0));
        let mut live = announce(&mut d, 1);
        d.handle_new_request(request_with_retries(3));

        let lost_at = Instant::now();
        lose(&mut d, failed());
        assert_eq!(d.backends[0].state, BackendState::Connecting);
        assert_eq!(d.backends[0].reconnect_attempt, 1);
        assert_eq!(d.backends[0].circuit.consecutive_failures(), 0);
        assert_eq!(d.backends[0].scoring.total_requests, 0);

        let job = live.try_recv().expect("not dispatched to the live backend");
        assert_eq!(job.request.retries_remaining, 3);
        assert!(job.request.tried_backends.is_empty());
        let success = ForwardOutcome::Success {
            ttfc: MS,
            first_chunk_at: Instant::now(),
            audio_duration: 1.0,
        };
        complete(&mut d, 1, job, success);
        assert!(d.live.is_empty() && d.queue.len() == 0);
        let retries = d.metrics.requests_total.with_label_values(&["retry"]);
        assert_eq!(retries.get(), 0);

        refusing.wait_for(|seen| !seen.accepted.is_empty()).await;
        let accepted = refusing.seen.lock().unwrap().accepted[0];
        assert!(accepted - lost_at >= BACKOFFS[0], "no backoff");
    }

    /// Lose backend 0's slot with the only queued request: after the hand-off,
    /// or found dead at it.
    fn lose_slot(d: &mut Dispatcher, after_hand_off: bool) {
        if after_hand_off {
            let job = announce(d, 0).try_recv().unwrap();
            complete(d, 0, job, ForwardOutcome::SlotLost(closed()));
        } else {
            let epoch = d.backends[0].epoch;
            let (dead, _) = oneshot::channel();
            d.handle_connection_established(BackendId(0), epoch, dead);
            d.backends[0].ready_since = Instant::now().checked_sub(MIN_READY_TIME);
            lose(d, closed());
        }
    }

    #[tokio::test]
    async fn lost_slots_are_free_up_to_the_limit_and_then_cost_a_retry_each() {
        for after_hand_off in [true, false] {
            let mut d = dispatcher(1);
            d.handle_new_request(request_with_retries(2));
            for n in 1..=MAX_FREE_RETURNS {
                lose_slot(&mut d, after_hand_off);
                let head = d.queue.peek_at(0).unwrap();
                assert_eq!(head.retries_remaining, 2, "charged for loss {n}");
                assert!(head.tried_backends.is_empty());
                assert_clean(&d, 0);
            }
            for charged in 1..=2 {
                lose_slot(&mut d, after_hand_off);
                let head = d.queue.peek_at(0).unwrap();
                assert_eq!(head.retries_remaining, 2 - charged);
                assert_eq!(head.tried_backends, [BackendId(0)]);
                assert_eq!(d.backends[0].circuit.consecutive_failures(), charged);
                assert_eq!(d.backends[0].scoring.total_requests, charged as u64);
                assert_eq!(d.backends[0].state, BackendState::Connecting);
            }
            lose_slot(&mut d, after_hand_off);
            assert_eq!((d.queue.len(), d.live.len(), d.in_flight.len()), (0, 0, 0));
            let count = |status| d.metrics.requests_total.with_label_values(&[status]).get();
            assert_eq!((count("retry"), count("error")), (2, 1));
            // The third failure in a row opened the circuit.
            assert_eq!(d.backends[0].circuit.state(), CircuitState::Open);
            assert_eq!(d.backends[0].state, BackendState::Disconnected);
        }
    }

    /// The last request can end at a hand-off, with no attempt left to complete.
    #[tokio::test]
    async fn request_that_ends_at_a_hand_off_completes_the_shutdown_drain() {
        let mut d = dispatcher(1);
        let mut job_rx = announce(&mut d, 0);
        d.handle_new_request(request_with_retries(0));
        let (done_tx, mut done_rx) = oneshot::channel();
        d.handle_begin_shutdown(done_tx);
        let job = job_rx.try_recv().unwrap();
        complete(&mut d, 0, job, ForwardOutcome::SlotLost(closed()));
        for _ in 1..MAX_FREE_RETURNS {
            lose_slot(&mut d, false);
        }
        assert!(!d.drained(&mut done_rx), "a request is still queued");
        lose_slot(&mut d, false);
        assert_eq!(d.live.len(), 0);
        assert!(d.drained(&mut done_rx));
    }

    #[tokio::test]
    async fn every_request_has_its_own_free_returns() {
        let mut d = dispatcher(1);
        for _ in 0..3 {
            d.handle_new_request(request_with_retries(3));
            for _ in 0..MAX_FREE_RETURNS {
                lose_slot(&mut d, true);
            }
            assert_eq!(d.queue.peek_at(0).unwrap().retries_remaining, 3);
            assert_clean(&d, 0);
            let job = announce(&mut d, 0).try_recv().unwrap();
            let outcome = ForwardOutcome::Cancelled;
            complete(&mut d, 0, job, outcome);
        }
    }

    /// Its connection has as many attempts on backends as it may have streams.
    fn occupy_all_it_may(d: &mut Dispatcher, request: &PendingRequest) {
        for _ in 0..d.config.max_streams_per_conn {
            let discarded = InFlight {
                key: request.key(),
                backend_id: BackendId(2),
                cancel_tx: watch::channel(Some(tokio::time::Instant::now())).0,
                channel: request.channel.clone(),
            };
            d.discarding.insert(RequestId::next(), discarded);
        }
    }

    #[tokio::test]
    async fn request_behind_a_blocked_one_also_moves_on_from_a_dead_slot() {
        let mut d = dispatcher(3);
        let blocked = request_with_retries(3);
        occupy_all_it_may(&mut d, &blocked);
        d.handle_new_request(blocked);
        let request = request_with_retries(3);
        let id = request.request_id;
        d.handle_new_request(request);

        // Announce backend 0 without dispatching, then backend 1, which does.
        let (dead, _) = oneshot::channel();
        d.backends[0].conn = Some(dead);
        d.backends[0].state = BackendState::Ready;
        let mut live = announce(&mut d, 1);
        let tried = d.backends[0].state == BackendState::Disconnected;
        assert!(tried, "the dead slot was not tried");
        assert_eq!(live.try_recv().unwrap().request.request_id, id);
        assert_eq!(d.queue.len(), 1);
    }

    /// It failed on the first backend, the second refused it and is gone since.
    #[tokio::test]
    async fn retry_is_served_by_the_tried_backend_when_the_other_is_gone() {
        let failing_once = |n| match n {
            0 => OnAccept::ErrorAfter(1, "GPU on fire"),
            _ => OnAccept::Serve,
        };
        let refusing = |n| match n {
            0 => OnAccept::ErrorAfter(0, "Worker busy — one request at a time"),
            _ => OnAccept::Refuse("Worker unavailable (restarting)"),
        };
        let backends = vec![
            spawn_scripted_backend(failing_once).await,
            spawn_scripted_backend(refusing).await,
        ];
        let mux = Mux::over(backends).await;
        mux.all_ready().await;
        let mut client = TestClient::connect(mux.addr).await;
        client.start("s1", "one two").await;
        let s1 = client.finish(1).await.remove("s1").unwrap();
        assert_eq!(s1.terminal["type"], "done", "{:?}", s1.terminal);
        let starts = |b: &FakeBackend| b.seen.lock().unwrap().starts;
        assert_eq!([0, 1].map(|b| starts(&mux.backends[b])), [2, 1]);
    }

    /// The other one keeps the connection it lost open for the whole test.
    #[tokio::test]
    async fn retry_is_served_by_the_tried_backend_while_the_other_drains_a_lost_connection() {
        let failing_once = |n| match n {
            0 => OnAccept::ErrorAfter(1, "GPU on fire"),
            _ => OnAccept::Serve,
        };
        let backends = vec![
            spawn_scripted_backend(failing_once).await,
            spawn_lingering_backend().await,
        ];
        let mux = Mux::over_with(backends, |c| c.drain_timeout = 6 * WAIT).await;
        mux.all_ready().await;
        mux.release("lose");
        mux.wait_for(|h| h.backends[1].state == "draining").await;
        let mut client = TestClient::connect(mux.addr).await;
        client.start("s1", "one two").await;
        let s1 = client.finish(1).await.remove("s1").unwrap();
        assert_eq!(s1.terminal["type"], "done", "{:?}", s1.terminal);
        assert_eq!(mux.backends[0].seen.lock().unwrap().starts, 2);
        assert_eq!(mux.health().await.backends[1].state, "draining");
    }

    #[tokio::test]
    async fn retry_charged_for_lost_slots_does_not_wait_for_an_unreachable_backend() {
        let mut d = dispatcher(2);
        d.handle_new_request(request_with_retries(3));
        for _ in 0..=MAX_FREE_RETURNS {
            lose_slot(&mut d, true);
        }
        assert_eq!(d.queue.peek_at(0).unwrap().tried_backends, [BackendId(0)]);
        let job = announce(&mut d, 0).try_recv().expect("waits next to it");
        complete(&mut d, 0, job, success());
        assert!(d.live.is_empty() && d.queue.len() == 0);
    }

    /// A request that has failed on backend 0.
    fn retry_after_backend_0() -> PendingRequest {
        let mut retry = request_with_retries(2);
        retry.tried_backends = vec![BackendId(0)];
        retry
    }

    /// Backend 0 is ready, and a request that failed on it is queued. Backend 1
    /// runs the returned job, and has served a request before.
    fn retry_next_to_a_busy_backend() -> (Dispatcher, oneshot::Receiver<SlotJob>, SlotJob) {
        let mut d = dispatcher(2);
        let occupy = |d: &mut Dispatcher| {
            let mut job_rx = announce(d, 1);
            d.handle_new_request(retry_after_backend_0());
            job_rx.try_recv().unwrap()
        };
        let served = occupy(&mut d);
        complete(&mut d, 1, served, success());
        let occupying = occupy(&mut d);
        let tried = announce(&mut d, 0);
        d.handle_new_request(retry_after_backend_0());
        (d, tried, occupying)
    }

    #[tokio::test]
    async fn retry_prefers_an_untried_backend() {
        let mut d = dispatcher(2);
        // By score alone it would be the first.
        d.backends[0].scoring.record_ttfc(100.0);
        d.backends[1].scoring.record_ttfc(900.0);
        let mut jobs = [announce(&mut d, 0), announce(&mut d, 1)];
        d.handle_new_request(retry_after_backend_0());
        assert!(jobs[1].try_recv().is_ok());
        assert!(jobs[0].try_recv().is_err());
    }

    /// Also while that backend drains and reconnects after its request, and
    /// without keeping the available one from the requests behind.
    #[tokio::test]
    async fn retry_waits_for_an_occupied_untried_backend_and_lets_others_pass() {
        let (mut d, mut tried, occupying) = retry_next_to_a_busy_backend();
        let retry = d.queue.peek_at(0).unwrap().request_id;
        let mut another_passes = |d: &mut Dispatcher, state| {
            assert_eq!(d.backends[1].state, state);
            assert!(tried.try_recv().is_err(), "did not wait: {state}");
            let other = request_with_retries(2);
            let id = other.request_id;
            d.handle_new_request(other);
            let job = tried.try_recv().expect("held up by the retry");
            assert_eq!(job.request.request_id, id);
            complete(d, 0, job, success());
            tried = announce(d, 0);
        };

        another_passes(&mut d, BackendState::Busy);
        complete_draining(&mut d, 1, occupying, success());
        another_passes(&mut d, BackendState::Draining);
        let epoch = d.backends[1].epoch;
        d.handle_drain_ended(BackendId(1), epoch);
        another_passes(&mut d, BackendState::Connecting);
        let job = announce(&mut d, 1).try_recv().expect("not served");
        assert_eq!(job.request.request_id, retry);
        assert_eq!(d.queue.len(), 0);
    }

    /// The wait is over when the other backend loses its first request to its
    /// client: no event follows that would send the retry to the free backend.
    #[tokio::test]
    async fn retry_stops_waiting_when_the_request_on_the_untried_backend_goes() {
        for by_disconnect in [false, true] {
            let mut d = dispatcher(2);
            let mut occupied = announce(&mut d, 1);
            d.handle_new_request(retry_after_backend_0());
            let occupying = occupied.try_recv().unwrap().request.key();
            let mut tried = announce(&mut d, 0);
            let retry = retry_after_backend_0();
            let id = retry.request_id;
            d.handle_new_request(retry);
            assert!(tried.try_recv().is_err(), "did not wait");
            match by_disconnect {
                true => d.handle_client_disconnected(occupying.0),
                false => d.handle_cancel(occupying),
            }
            let job = tried.try_recv().expect("waits on");
            assert_eq!(job.request.request_id, id, "disconnect: {by_disconnect}");
        }
    }

    /// A new request that backend 0 takes, and fails.
    fn fail_on_backend_0(d: &mut Dispatcher) -> RequestId {
        let request = request_with_retries(2);
        let id = request.request_id;
        let mut job_rx = announce(d, 0);
        d.handle_new_request(request);
        let job = job_rx.try_recv().unwrap();
        assert_eq!(job.request.request_id, id);
        complete(d, 0, job, ForwardOutcome::BackendCrashed);
        id
    }

    /// Two retries wait for backend 1, and two requests that came after them. The
    /// newer retry failed last, shortly before that backend is free.
    #[tokio::test]
    async fn waiting_requests_are_served_in_the_order_of_their_arrival() {
        let mut d = dispatcher(2);
        let mut job_rx = announce(&mut d, 1);
        d.handle_new_request(request_with_retries(2));
        let long = job_rx.try_recv().unwrap();
        let older = fail_on_backend_0(&mut d);
        let newer = fail_on_backend_0(&mut d);
        let last = [request_with_retries(2), request_with_retries(2)];
        let expected = [older, newer, last[0].request_id, last[1].request_id];
        last.into_iter().for_each(|r| d.handle_new_request(r));

        complete(&mut d, 1, long, success());
        let served = expected.map(|_| {
            let job = announce(&mut d, 1).try_recv().unwrap();
            let id = job.request.request_id;
            complete(&mut d, 1, job, success());
            id
        });
        assert_eq!(served, expected);
    }

    /// Uncharged or charged, and whichever of the two comes back first.
    #[tokio::test]
    async fn returned_requests_go_between_those_before_and_after_them() {
        for older_first in [true, false] {
            let mut d = dispatcher(3);
            // Skipped, so it is still queued when the others come back.
            let blocked = request_with_retries(3);
            occupy_all_it_may(&mut d, &blocked);
            let mut expected = vec![blocked.request_id];
            d.handle_new_request(blocked);
            let mut returns = Vec::new();
            let outcomes = [
                ForwardOutcome::SlotLost(closed()),
                ForwardOutcome::BackendCrashed,
            ];
            for (backend, outcome) in outcomes.into_iter().enumerate() {
                let mut job_rx = announce(&mut d, backend);
                d.handle_new_request(request_with_retries(3));
                let job = job_rx.try_recv().unwrap();
                expected.push(job.request.request_id);
                returns.push((backend, job, outcome));
            }
            let last = request_with_retries(3);
            expected.push(last.request_id);
            d.handle_new_request(last);

            if !older_first {
                returns.reverse();
            }
            for (backend, job, outcome) in returns {
                complete(&mut d, backend, job, outcome);
            }
            let queued = (0..d.queue.len()).map(|i| d.queue.peek_at(i).unwrap().request_id);
            assert_eq!(queued.collect::<Vec<_>>(), expected, "{older_first}");
        }
    }

    #[tokio::test]
    async fn waiting_retry_takes_the_tried_backend_once_the_other_is_not_coming() {
        // The last ones are still to be drained, which makes no difference.
        type End = fn(&mut Dispatcher, usize, SlotJob, ForwardOutcome);
        for (end, outcome) in [
            (complete as End, ForwardOutcome::BackendCrashed),
            (complete, ForwardOutcome::BackendHung),
            (complete, ForwardOutcome::SlotLost(failed())),
            (complete_draining, ForwardOutcome::BackendCrashed),
            (complete_draining, ForwardOutcome::SlotLost(failed())),
        ] {
            let label = format!("{outcome:?}");
            let (mut d, mut tried, occupying) = retry_next_to_a_busy_backend();
            assert!(tried.try_recv().is_err(), "did not wait");
            let retry = d.queue.peek_at(0).unwrap().request_id;
            d.handle_cancel(occupying.request.key());
            end(&mut d, 1, occupying, outcome);
            let job = tried.try_recv().expect(&label);
            assert_eq!(job.request.request_id, retry, "{label}");
        }

        // It served the request, but cannot be reached any more.
        let (mut d, mut tried, occupying) = retry_next_to_a_busy_backend();
        complete(&mut d, 1, occupying, success());
        assert!(tried.try_recv().is_err(), "did not wait");
        let epoch = d.backends[1].epoch;
        d.handle_connection_lost(BackendId(1), epoch, failed(), false);
        assert!(tried.try_recv().is_ok(), "waits for a failed connect");
    }

    #[tokio::test]
    async fn retry_does_not_wait_for_a_backend_out_of_rotation() {
        type Setup = fn(&mut Dispatcher);
        let setups: [(&str, u32, Setup); 6] = [
            ("draining a lost idle connection", 0, |d| {
                let _job_rx = announce(d, 1);
                let epoch = d.backends[1].epoch;
                d.handle_connection_lost(BackendId(1), epoch, failed(), true);
                assert_eq!(d.backends[1].state, BackendState::Draining);
            }),
            ("backing off", 1, |_| {}),
            ("circuit open", FAILED_CONNECTS_TO_OPEN, |_| {}),
            ("probe running", FAILED_CONNECTS_TO_OPEN, |d| {
                d.handle_backend_recovered(BackendId(1));
                assert_eq!(d.backends[1].state, BackendState::Connecting);
            }),
            ("circuit open, draining", FAILED_CONNECTS_TO_OPEN, |d| {
                d.backends[1].state = BackendState::Draining;
            }),
            // Cannot happen: an open circuit takes no request.
            ("circuit open, busy", FAILED_CONNECTS_TO_OPEN, |d| {
                d.backends[1].state = BackendState::Busy;
            }),
        ];
        for (label, failed_connects, setup) in setups {
            let mut d = dispatcher(2);
            // It served a request before that.
            let mut job_rx = announce(&mut d, 1);
            d.handle_new_request(request_with_retries(2));
            let job = job_rx.try_recv().unwrap();
            complete(&mut d, 1, job, success());
            for _ in 0..failed_connects {
                let epoch = d.backends[1].epoch;
                d.handle_connection_lost(BackendId(1), epoch, failed(), false);
            }
            setup(&mut d);
            let mut tried = announce(&mut d, 0);
            d.handle_new_request(retry_after_backend_0());
            assert!(tried.try_recv().is_ok(), "{label}");
        }
    }

    /// The first backend fails every request; the other is healthy, but has a
    /// long one when the first is ready again.
    #[tokio::test]
    async fn retry_is_not_used_up_on_the_failing_backend_while_the_other_is_occupied() {
        let failing = spawn_scripted_backend(|_| OnAccept::ErrorAfter(1, "GPU on fire")).await;
        let healthy = spawn_scripted_backend(|_| OnAccept::Serve).await;
        let mux = Mux::over_with(vec![failing, healthy], |c| {
            c.max_retries = 2;
            // The circuit is not what saves the request.
            c.circuit_threshold = 20;
        })
        .await;
        mux.all_ready().await;
        let mut client = TestClient::connect(mux.addr).await;
        client.start("long", "long until:go").await;
        mux.wait_for(|h| h.backends[0].total_requests == 1 && h.backends[0].state == "ready")
            .await;
        client.start("s1", "one two").await;
        mux.wait_for(|h| {
            let failing = &h.backends[0];
            let waits = failing.state == "ready" && h.queue_depth == 1;
            failing.total_requests > 2 || failing.total_requests == 2 && waits
        })
        .await;
        mux.release("go");
        let results = client.finish(2).await;
        assert_eq!(results["s1"].terminal["type"], "done", "{results:?}");
        assert_eq!(results["s1"].words, ["one", "two"]);
        assert_eq!(results["long"].terminal["type"], "done");
        // One failure for each of the two.
        assert_eq!(mux.health().await.backends[0].total_requests, 2);
    }

    #[tokio::test]
    async fn light_traffic_reaches_every_backend() {
        let mux = crate::test_support::spawn_mux(8).await;
        mux.all_ready().await;
        for _ in 0..8 {
            request_succeeds_first_time(&mux).await;
            mux.all_ready().await;
        }
        let starts = mux.backends.iter().map(|b| b.seen.lock().unwrap().starts);
        assert_eq!(starts.collect::<Vec<_>>(), [1; 8]);
    }

    /// The order in which backends with these scores, in ms, get the next
    /// requests. 0 is for one without a sample.
    fn order(ttfc: &[f64]) -> Vec<usize> {
        let mut d = dispatcher(ttfc.len());
        let mut jobs = Vec::new();
        for (i, ms) in ttfc.iter().enumerate() {
            if *ms > 0.0 {
                d.backends[i].scoring.record_ttfc(*ms);
            }
            jobs.push(announce(&mut d, i));
        }
        let next = |_| {
            d.handle_new_request(request_with_retries(0));
            jobs.iter_mut().position(|j| j.try_recv().is_ok()).unwrap()
        };
        ttfc.iter().map(next).collect()
    }

    #[tokio::test]
    async fn unmeasured_backends_come_first_and_then_the_fastest() {
        assert_eq!(order(&[900.0, 0.0]), [1, 0]);
        assert_eq!(order(&[1.0, 0.0, 900.0, 0.0]), [1, 3, 0, 2]);
        assert_eq!(order(&[300.0, 200.0, 100.0, 250.0]), [2, 1, 3, 0]);
        assert_eq!(order(&[200.0, 200.0, 200.0]), [0, 1, 2]);
    }

    #[tokio::test]
    async fn equal_backends_take_turns_though_all_are_ready_each_time() {
        let mut d = dispatcher(3);
        let mut jobs: Vec<_> = (0..3).map(|i| announce(&mut d, i)).collect();
        for expected in [0, 1, 2, 0] {
            d.handle_new_request(request_with_retries(0));
            let job = jobs[expected].try_recv().expect("not its turn");
            // Leaves no sample.
            complete(&mut d, expected, job, ForwardOutcome::Cancelled);
            jobs[expected] = announce(&mut d, expected);
        }
    }

    #[tokio::test]
    async fn error_rate_rules_a_backend_out_only_with_enough_results() {
        const BAD: &[bool] = &[true, true, true, false, false];
        for (fast, slow, expected) in [
            (&[false][..], &[][..], 0),
            (&[true, true, false, false], &[], 0),
            (&[true, true, true, true, false], &[], 0),
            (BAD, &[], 1),
            // There is none better.
            (BAD, BAD, 0),
        ] {
            let mut d = dispatcher(2);
            d.backends[0].scoring.record_ttfc(100.0);
            d.backends[1].scoring.record_ttfc(900.0);
            for (backend, results) in [fast, slow].into_iter().enumerate() {
                let scoring = &mut d.backends[backend].scoring;
                results.iter().for_each(|ok| scoring.record_result(*ok));
            }
            let mut jobs = [announce(&mut d, 0), announce(&mut d, 1)];
            d.handle_new_request(request_with_retries(0));
            assert!(jobs[expected].try_recv().is_ok(), "{fast:?}, {slow:?}");
            // The other one is still good enough for the next.
            d.handle_new_request(request_with_retries(0));
            assert!(jobs[1 - expected].try_recv().is_ok());
        }
    }

    #[tokio::test]
    async fn slot_lost_after_the_hand_off_requeues_unchanged_and_keeps_its_place() {
        let mut d = dispatcher(1);
        let mut job_rx = announce(&mut d, 0);
        d.handle_new_request(request_with_retries(3));
        d.handle_new_request(request_with_retries(3));
        let request = job_rx.try_recv().unwrap().request;
        let id = request.request_id;
        let outcome = ForwardOutcome::SlotLost(closed());
        d.handle_stream_completed(ForwardResult::new(BackendId(0), request, outcome));

        let head = d.queue.peek_at(0).unwrap();
        assert_eq!((head.request_id, head.retries_remaining), (id, 3));
        assert!(head.tried_backends.is_empty());
        assert_eq!((d.queue.len(), d.in_flight.len(), d.live.len()), (2, 0, 2));
        assert_eq!(d.in_flight.len(), 0);
        assert_eq!(d.backends[0].state, BackendState::Connecting);
        assert_clean(&d, 0);
    }

    /// Two readers took their ids in one order, and their requests got to the
    /// dispatcher in the other.
    #[tokio::test]
    async fn returned_request_keeps_the_place_it_was_admitted_to() {
        for outcome in [
            ForwardOutcome::SlotLost(closed()),
            ForwardOutcome::BackendCrashed,
        ] {
            let mut d = dispatcher(1);
            let mut job_rx = announce(&mut d, 0);
            let [second, first, third] = [3; 3].map(request_with_retries);
            let ids = [&first, &second, &third].map(|r| r.request_id);
            assert!(ids[1].0 < ids[0].0);
            let requests = [first, second, third].into_iter();
            requests.for_each(|r| d.handle_new_request(r));
            let job = job_rx.try_recv().unwrap();
            assert_eq!(job.request.request_id, ids[0]);
            complete(&mut d, 0, job, outcome);
            let queued = [0, 1, 2].map(|i| d.queue.peek_at(i).unwrap().request_id);
            assert_eq!(queued, ids);
        }
    }

    #[tokio::test]
    async fn cancelled_request_is_not_requeued_by_a_lost_slot() {
        let mut d = dispatcher(1);
        let mut job_rx = announce(&mut d, 0);
        d.handle_new_request(request_with_retries(3));
        let request = job_rx.try_recv().unwrap().request;
        d.handle_cancel(request.key());
        let outcome = ForwardOutcome::SlotLost(closed());
        d.handle_stream_completed(ForwardResult::new(BackendId(0), request, outcome));
        assert_eq!((d.queue.len(), d.live.len()), (0, 0));
        assert_clean(&d, 0);
    }

    /// Not before the backend is done, and then without any backoff.
    #[tokio::test]
    async fn backend_of_a_discarded_attempt_reconnects_when_that_has_ended() {
        for (disconnect, stopped) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut d = dispatcher(1);
            d.backends[0].reconnect_attempt = 3;
            let mut job_rx = announce_now(&mut d, 0);
            d.handle_new_request(request_with_retries(3));
            let job = job_rx.try_recv().unwrap();
            if disconnect {
                d.handle_client_disconnected(job.request.conn_id);
            } else {
                d.handle_cancel(job.request.key());
            }
            assert_shown(&d, "closed", "draining");
            assert_eq!(d.backends[0].epoch, 1, "reconnected");
            // Told to discard, not to stop.
            assert!(job.cancel_rx.has_changed().unwrap() && job.cancel_rx.borrow().is_some());

            // Or the backend went on for too long, which is not held against it.
            let outcome = match stopped {
                true => ForwardOutcome::Cancelled,
                false => success(),
            };
            complete(&mut d, 0, job, outcome);
            assert_shown(&d, "closed", "connecting");
            assert_eq!(
                (d.backends[0].epoch, d.backends[0].reconnect_attempt),
                (2, 0)
            );
            assert_eq!(d.backends[0].circuit.consecutive_failures(), 0);
            let samples = d.backends[0].scoring.total_requests;
            assert_eq!(samples, u64::from(!stopped));
            assert_eq!(d.in_flight.len(), 0);
            assert!(d.discarding.is_empty() && d.live.is_empty());
        }
    }

    #[tokio::test]
    async fn stale_reports_change_nothing() {
        let mut d = dispatcher(1);
        let _first = announce(&mut d, 0);
        lose(&mut d, closed());
        assert_eq!(d.backends[0].epoch, 2);

        // The first connection again, while its replacement is connecting.
        d.handle_connection_lost(BackendId(0), 1, failed(), true);
        let (old_slot, mut old_rx) = oneshot::channel();
        d.handle_connection_established(BackendId(0), 1, old_slot);
        let dropped = oneshot::error::TryRecvError::Closed;
        assert_eq!(old_rx.try_recv().err(), Some(dropped));
        assert_eq!(d.backends[0].state, BackendState::Connecting);

        // While the replacement is ready.
        let mut second = announce(&mut d, 0);
        d.handle_connection_lost(BackendId(0), 1, failed(), true);
        assert_eq!(d.backends[0].state, BackendState::Ready);

        // While it is busy, for the old connection and for its own.
        d.handle_new_request(request_with_retries(3));
        assert!(second.try_recv().is_ok());
        for epoch in [1, 2] {
            d.handle_connection_lost(BackendId(0), epoch, failed(), true);
            assert_eq!(d.backends[0].state, BackendState::Busy);
        }
        assert_eq!((d.backends[0].epoch, d.in_flight.len()), (2, 1));
        assert_clean(&d, 0);
    }

    /// Refused, or closed at once: either way each connect waits longer than the
    /// last, though every connection was announced ready, until the circuit opens.
    #[tokio::test]
    async fn loss_soon_after_the_announcement_backs_off_further_each_time() {
        for loss in [failed, closed] {
            let mut d = dispatcher(1);
            for attempt in 1..=FAILED_CONNECTS_TO_OPEN {
                let _job_rx = announce_now(&mut d, 0);
                lose(&mut d, loss());
                assert_eq!(d.backends[0].reconnect_attempt, attempt, "{:?}", loss());
                let (circuit, state) = match attempt {
                    FAILED_CONNECTS_TO_OPEN => (CircuitState::Open, BackendState::Disconnected),
                    _ => (CircuitState::Closed, BackendState::Connecting),
                };
                assert_eq!(d.backends[0].circuit.state(), circuit);
                assert_eq!(d.backends[0].state, state);
                assert_eq!(d.backends[0].circuit.consecutive_failures(), 0);
                assert_eq!(d.backends[0].scoring.total_requests, 0);
            }
        }
    }

    #[tokio::test]
    async fn connection_that_proved_good_ends_the_backoff() {
        // It stayed ready for long enough. Then a close is ordinary, and a
        // refusal starts from the first step.
        for (loss, attempt) in [(closed(), 0), (failed(), 1)] {
            let mut d = dispatcher(1);
            d.backends[0].reconnect_attempt = 3;
            let _job_rx = announce(&mut d, 0);
            lose(&mut d, loss);
            assert_eq!(d.backends[0].reconnect_attempt, attempt);
            assert_eq!(d.backends[0].state, BackendState::Connecting);
        }

        // It took a `start`, whatever came of it.
        for outcome in [ForwardOutcome::Cancelled, ForwardOutcome::BackendCrashed] {
            let mut d = dispatcher(1);
            d.backends[0].reconnect_attempt = 3;
            let mut job_rx = announce_now(&mut d, 0);
            d.handle_new_request(request_with_retries(3));
            complete(&mut d, 0, job_rx.try_recv().unwrap(), outcome);
            assert_eq!(d.backends[0].reconnect_attempt, 0);
            assert_eq!(d.backends[0].state, BackendState::Connecting);
        }
    }

    /// Run one request to its `done`. Checks that a single `start` was sent, to
    /// one backend, and that it left one good sample and nothing else.
    async fn request_succeeds_first_time(mux: &Mux) {
        let before = totals(mux).await;
        let mut client = TestClient::connect(mux.addr).await;
        client.start("s1", "one two").await;
        let s1 = client.finish(1).await.remove("s1").unwrap();
        assert_eq!(s1.terminal["type"], "done", "{:?}", s1.terminal);
        assert_eq!(s1.words, ["one", "two"]);
        let (starts, samples) = totals(mux).await;
        assert_eq!((starts, samples), (before.0 + 1, before.1 + 1));
        assert_no_penalty(mux).await;
    }

    /// The `start`s all backends received, and the results they are scored on.
    async fn totals(mux: &Mux) -> (usize, u64) {
        assert!(!mux.backends.is_empty());
        let starts = |b: &FakeBackend| b.seen.lock().unwrap().starts;
        let health = mux.health().await;
        let samples = health.backends.iter().map(|b| b.total_requests);
        (mux.backends.iter().map(starts).sum(), samples.sum())
    }

    async fn assert_no_penalty(mux: &Mux) {
        let retries = mux.metrics.requests_total.with_label_values(&["retry"]);
        assert_eq!(retries.get(), 0, "a retry was consumed");
        for b in mux.health().await.backends {
            assert_eq!((b.error_rate, b.consecutive_failures), (0.0, 0), "{b:?}");
        }
    }

    /// Wait for enough connects to see that each one backed off further.
    async fn assert_backs_off(backend: &FakeBackend) {
        let enough = |seen: &Seen| seen.accepted.len() > BACKOFFS.len();
        backend.wait_for(enough).await;
        let gaps = backend.gaps();
        let backed_off = gaps.iter().zip(BACKOFFS).all(|(gap, min)| *gap >= min);
        assert!(backed_off, "{gaps:?}");
    }

    #[tokio::test]
    async fn fresh_slot_serves_and_the_backend_returns_to_ready() {
        let backend = spawn_scripted_backend(|_| OnAccept::Serve).await;
        let mux = Mux::over(vec![backend]).await;
        for n in 1..=3 {
            mux.all_ready().await;
            request_succeeds_first_time(&mux).await;
            assert_eq!(mux.backends[0].seen.lock().unwrap().starts, n);
        }
    }

    /// Longer than a test waits for anything: nothing it waits for may depend on
    /// the end of the drain time.
    const LONG_DRAIN: Duration = Duration::from_secs(60);

    /// The first connection stays open after the `done`, until the backend closes
    /// it or the drain time is over.
    #[tokio::test]
    async fn done_is_sent_before_the_drain_and_the_backend_is_used_again_after_it() {
        for (drain_timeout, closes) in [(LONG_DRAIN, true), (500 * MS, false)] {
            let backend = spawn_scripted_backend(|_| OnAccept::Serve).await;
            let mux = Mux::over_with(vec![backend], |c| c.drain_timeout = drain_timeout).await;
            mux.all_ready().await;
            let mut client = TestClient::connect(mux.addr).await;
            let sent = Instant::now();
            client.start("s1", "one done until:closed").await;
            let s1 = client.finish(1).await.remove("s1").unwrap();
            assert_eq!(s1.terminal["type"], "done", "{:?}", s1.terminal);
            assert_eq!(s1.words, ["one"]);

            client.start("s2", "two").await;
            client.expect_text("queued").await;
            if closes {
                tokio::time::sleep(50 * MS).await;
                let health = mux.health().await;
                assert_eq!(health.backends[0].state, "draining");
                assert_eq!((health.active_streams, health.queue_depth), (0, 1));
                let seen = mux.backends[0].seen.lock().unwrap();
                assert_eq!((seen.accepted.len(), seen.starts), (1, 1));
                drop(seen);
                mux.release("closed");
            }
            let s2 = client.finish(1).await.remove("s2").unwrap();
            assert_eq!(s2.terminal["type"], "done", "{:?}", s2.terminal);
            if !closes {
                let reconnected = mux.backends[0].seen.lock().unwrap().accepted[1];
                assert!(reconnected - sent >= drain_timeout, "did not drain");
            }
            assert_eq!(totals(&mux).await, (2, 2));
            assert_no_penalty(&mux).await;
        }
    }

    /// Both backends send a `done` without audio, and keep the connection open.
    #[tokio::test]
    async fn retry_and_final_error_do_not_wait_for_the_drain() {
        let mut backends = Vec::new();
        for _ in 0..2 {
            backends.push(spawn_scripted_backend(|_| OnAccept::Serve).await);
        }
        let mux = Mux::over_with(backends, |c| {
            c.drain_timeout = LONG_DRAIN;
            c.max_retries = 1;
        })
        .await;
        mux.all_ready().await;
        let mut client = TestClient::connect(mux.addr).await;
        client.start("s1", "done until:closed").await;
        let s1 = client.finish(1).await.remove("s1").unwrap();
        assert_eq!(s1.terminal["type"], "error", "{:?}", s1.terminal);
        for backend in &mux.backends {
            let seen = backend.seen.lock().unwrap();
            assert_eq!((seen.accepted.len(), seen.starts), (1, 1));
        }
        for backend in mux.health().await.backends {
            assert_eq!((&*backend.state, backend.total_requests), ("draining", 1));
        }
    }

    /// The client may use one backend at a time.
    #[tokio::test]
    async fn given_up_attempt_makes_room_for_the_next_before_the_drain() {
        let mux = crate::test_support::spawn_mux_with(2, |c| {
            c.drain_timeout = LONG_DRAIN;
            c.max_streams_per_conn = 1;
        })
        .await;
        mux.all_ready().await;
        let mut client = TestClient::connect(mux.addr).await;
        let given_up = "a until:go done until:closed";
        client.start("s1", given_up).await;
        client.expect_text("queued").await;
        mux.started(given_up).await;
        client.cancel("s1").await;
        client.start("s2", "two").await;
        client.expect_text("queued").await;
        assert_eq!(mux.health().await.queue_depth, 1);

        mux.release("go");
        let s2 = client.finish(1).await.remove("s2").unwrap();
        assert_eq!(s2.terminal["type"], "done", "{:?}", s2.terminal);
        let backends = mux.health().await.backends;
        assert!(backends.iter().any(|b| b.state == "draining"));
        assert_no_penalty(&mux).await;
    }

    /// More pings than an idle connection may send in a second, but not faster.
    #[tokio::test]
    async fn keepalive_pings_on_an_idle_slot_are_answered_and_harmless() {
        let backend = spawn_scripted_backend(|_| OnAccept::PingEvery(60 * MS)).await;
        let mux = Mux::over(vec![backend]).await;
        mux.backends[0].wait_for(|seen| seen.pongs >= 25).await;
        mux.all_ready().await;
        assert_eq!(mux.backends[0].seen.lock().unwrap().accepted.len(), 1);
        request_succeeds_first_time(&mux).await;
    }

    #[tokio::test]
    async fn backend_that_floods_or_closes_an_idle_slot_at_once_backs_off() {
        for on_accept in [OnAccept::Flood, OnAccept::CloseIdleAfter(30 * MS)] {
            let backend = spawn_scripted_backend(move |_| on_accept).await;
            let mux = Mux::over(vec![backend]).await;
            assert_backs_off(&mux.backends[0]).await;
            assert_no_penalty(&mux).await;
        }
    }

    /// One reconnect faster than the shortest backoff proves that there was
    /// none; on a loaded machine others may take longer.
    #[tokio::test]
    async fn slot_closed_after_a_while_is_replaced_without_backoff_or_penalty() {
        let limit = MIN_READY_TIME + 100 * MS;
        let backend = spawn_scripted_backend(move |_| OnAccept::CloseIdleAfter(limit)).await;
        let mux = Mux::over_with(vec![backend], |c| c.drain_timeout = LONG_DRAIN).await;
        let at_once = |(closed, next): (&Instant, &Instant)| *next - *closed < BACKOFFS[0];
        mux.backends[0]
            .wait_for(|seen| {
                let next = seen.accepted.iter().skip(1);
                seen.closed_idle.iter().zip(next).any(at_once)
            })
            .await;
        request_succeeds_first_time(&mux).await;
    }

    /// Whatever the task was doing. A request is lost with it only if it ran.
    #[tokio::test]
    async fn panicked_task_is_a_failed_connect_and_a_stale_report_of_it_is_nothing() {
        type Setup = fn(&mut Dispatcher, PendingRequest) -> Option<oneshot::Receiver<SlotJob>>;
        let setups: [(&str, Setup, usize, usize); 7] = [
            // The errors its client is sent, and the requests left in the queue.
            ("connecting", |_, _| None, 0, 0),
            ("idle", |d, _| Some(announce(d, 0)), 0, 0),
            (
                "gone at the hand-off",
                |d, request| {
                    drop(announce(d, 0));
                    d.handle_new_request(request);
                    None
                },
                0,
                1,
            ),
            (
                "busy",
                |d, request| {
                    let job_rx = announce(d, 0);
                    d.handle_new_request(request);
                    Some(job_rx)
                },
                1,
                0,
            ),
            (
                "discarding",
                |d, request| {
                    let (key, job_rx) = (request.key(), announce(d, 0));
                    d.handle_new_request(request);
                    d.handle_cancel(key);
                    Some(job_rx)
                },
                0,
                0,
            ),
            (
                "draining after an idle loss",
                |d, _| {
                    let job_rx = announce(d, 0);
                    d.handle_connection_lost(BackendId(0), 1, closed(), true);
                    Some(job_rx)
                },
                0,
                0,
            ),
            (
                "draining after a retried request",
                |d, request| {
                    let mut job_rx = announce(d, 0);
                    d.handle_new_request(request);
                    let job = job_rx.try_recv().unwrap();
                    complete_draining(d, 0, job, ForwardOutcome::SlotLost(closed()));
                    None
                },
                0,
                1,
            ),
        ];
        for (label, setup, errors, queued) in setups {
            let mut d = dispatcher(1);
            let (mut request, client) = crate::test_support::routed_request();
            request.retries_remaining = 3;
            let _job_rx = setup(&mut d, request);
            let now = |d: &Dispatcher| {
                let b = &d.backends[0];
                b.assert_invariants();
                let requests = (d.queue.len(), d.live.len(), d.in_flight.len());
                (b.state, b.epoch, b.reconnect_attempt, requests)
            };
            let before = now(&d);
            d.handle_connect_task_panicked(BackendId(0), 0);
            assert_eq!(now(&d), before, "{label}: stale");

            d.handle_connect_task_panicked(BackendId(0), 1);
            let after = (BackendState::Connecting, 2, 1, (queued, queued, 0));
            assert_eq!(now(&d), after, "{label}");
            assert!(d.in_flight.is_empty() && d.discarding.is_empty(), "{label}");
            assert_eq!(d.backends[0].circuit.consecutive_failures(), 0, "{label}");
            assert_eq!(waiting_errors(&client).len(), errors, "{label}");
            let counted = d.metrics.requests_total.with_label_values(&["error"]);
            assert_eq!(counted.get(), errors as u64, "{label}");

            // The same report again, and then as many as open the circuit.
            d.handle_connect_task_panicked(BackendId(0), 1);
            assert_eq!(now(&d), after, "{label}: again");
            for epoch in 2..=u64::from(FAILED_CONNECTS_TO_OPEN) {
                assert_eq!(d.backends[0].circuit.state(), CircuitState::Closed);
                d.handle_connect_task_panicked(BackendId(0), epoch);
            }
            assert_shown(&d, "open", "circuit_open");
        }
    }

    /// Only the moment of the reconnect depends on the drain.
    #[tokio::test]
    async fn idle_loss_is_judged_at_once_and_the_backend_reconnects_after_the_drain() {
        const LAST: u32 = FAILED_CONNECTS_TO_OPEN - 1;
        // The loss, whether the connection had been ready for a while, and the
        // failed connects in a row before and after it.
        for (loss, lasted, before, after) in [
            (closed(), true, 3, 0),
            (closed(), false, 3, 4),
            (failed(), true, 3, 1),
            (failed(), false, 3, 4),
            (failed(), false, LAST, FAILED_CONNECTS_TO_OPEN),
        ] {
            let label = format!("{loss:?}, {lasted}, {before}");
            let mut d = dispatcher(1);
            d.backends[0].reconnect_attempt = before;
            let _job_rx = match lasted {
                true => announce(&mut d, 0),
                false => announce_now(&mut d, 0),
            };
            d.handle_connection_lost(BackendId(0), 1, loss, true);
            let judged = |d: &Dispatcher| {
                let b = &d.backends[0];
                b.assert_invariants();
                assert_eq!(b.reconnect_attempt, after, "{label}");
                let opened = b.circuit.state() == CircuitState::Open;
                assert_eq!(opened, after == FAILED_CONNECTS_TO_OPEN, "{label}");
                assert_eq!(b.circuit.consecutive_failures(), 0, "{label}");
                assert_eq!(b.scoring.total_requests, 0, "{label}");
                (b.state, b.epoch)
            };
            assert_eq!(judged(&d), (BackendState::Draining, 1), "{label}");
            d.handle_drain_ended(BackendId(0), 0);
            assert_eq!(judged(&d), (BackendState::Draining, 1), "{label}");
            d.handle_drain_ended(BackendId(0), 1);
            let end = match after {
                FAILED_CONNECTS_TO_OPEN => (BackendState::Disconnected, 1),
                _ => (BackendState::Connecting, 2),
            };
            assert_eq!(judged(&d), end, "{label}");
        }
    }

    /// On a clock held by `hold_clock`, which goes on by `step` at a time.
    async fn wait_for_state(mux: &Mux, state: &str, step: Duration) {
        busy_until(async || {
            advance(step).await;
            settle().await;
            mux.health().await.backends[0].state == state
        })
        .await;
    }

    /// The backoff counts from the end of the drain, not from the loss.
    #[tokio::test(start_paused = true)]
    async fn idle_connection_that_the_backend_keeps_open_is_replaced_after_its_drain() {
        const DRAIN: Duration = Duration::from_secs(5);
        hold_clock();
        let backend = spawn_lingering_backend().await;
        let mux = Mux::over_with(vec![backend], |c| {
            c.drain_timeout = DRAIN;
            // The clock goes on while the kernel delivers the handshake.
            c.connect_timeout = 6 * WAIT;
        })
        .await;
        let accepted = || mux.backends[0].seen.lock().unwrap().accepted.len();
        wait_for_state(&mux, "ready", MS).await;

        mux.release("lose");
        advance(MS).await;
        wait_for_state(&mux, "draining", Duration::ZERO).await;
        advance(DRAIN - 2 * MS).await;
        settle().await;
        assert_eq!(mux.health().await.backends[0].state, "draining");
        assert_eq!(accepted(), 1, "connected before the end of the drain");

        advance(4 * MS).await;
        wait_for_state(&mux, "connecting", Duration::ZERO).await;
        advance(BACKOFFS[0] - 5 * MS).await;
        settle().await;
        assert_eq!(accepted(), 1, "no backoff after the drain");
        // The rest of the longest first backoff.
        advance(60 * MS).await;
        busy_until(async || accepted() == 2).await;
        wait_for_state(&mux, "ready", MS).await;
        assert_eq!(mux.health().await.backends[0].circuit, "closed");
        assert_no_penalty(&mux).await;
    }

    /// The longest hang timeout overflows the clock once the `start` is sent, so
    /// the task panics with the request.
    #[tokio::test]
    async fn panic_during_a_request_ends_that_with_one_error_and_the_backend_reconnects() {
        let backend = spawn_scripted_backend(|_| OnAccept::Serve).await;
        let mux = Mux::over_with(vec![backend], |c| {
            c.hang_timeout = Duration::MAX;
            c.max_streams_per_conn = 1;
        })
        .await;
        let mut client = TestClient::connect(mux.addr).await;
        // The second one needs the id, the only stream and the backend again.
        for n in 1..=2 {
            client.start("s1", "one two").await;
            let s1 = client.finish(1).await.remove("s1").unwrap();
            assert_eq!(s1.terminal["type"], "error", "{:?}", s1.terminal);
            let message = s1.terminal["message"].as_str().unwrap();
            assert!(message.contains("cannot be retried"), "{message}");
            client.sync().await;
            let health = mux.health().await;
            assert_eq!((health.active_streams, health.queue_depth), (0, 0));
            let errors = mux.metrics.requests_total.with_label_values(&["error"]);
            // The other one is the `start` that `sync` has rejected.
            assert_eq!(errors.get(), 2 * n);
        }
        assert_backs_off(&mux.backends[0]).await;
        assert_eq!(mux.health().await.backends[0].circuit, "closed");
        assert_no_penalty(&mux).await;
    }

    #[tokio::test]
    async fn request_after_every_slot_went_stale_consumes_no_retry() {
        let mut backends = Vec::new();
        // One more backend than a request has attempts.
        for _ in 0..5 {
            let script = |n| match n {
                0 => OnAccept::CloseIdleAt("stale"),
                _ => OnAccept::Serve,
            };
            backends.push(spawn_scripted_backend(script).await);
        }
        let mux = Mux::over(backends).await;
        mux.all_ready().await;
        mux.release("stale");
        for backend in &mux.backends {
            let replaced = |seen: &Seen| (seen.closed_idle.len(), seen.accepted.len()) == (1, 2);
            backend.wait_for(replaced).await;
        }
        request_succeeds_first_time(&mux).await;
    }

    /// The other backend is kept busy with a request waiting behind it, so the
    /// refusing one would be given that as soon as it was announced.
    #[tokio::test]
    async fn backend_that_refuses_on_connect_gets_no_request_and_backs_off() {
        for refusal in [
            OnAccept::Refuse("Worker unavailable (restarting)"),
            OnAccept::Refuse("Worker busy — one request at a time"),
            // The mock's "refusing" toggle closes without a word.
            OnAccept::CloseIdleAfter(Duration::ZERO),
        ] {
            let serving = spawn_scripted_backend(|_| OnAccept::Serve).await;
            let refusing = spawn_scripted_backend(move |_| refusal).await;
            let mux = Mux::over(vec![serving, refusing]).await;
            let mut client = TestClient::connect(mux.addr).await;
            client.start("s1", "one until:go").await;
            mux.started("one until:go").await;
            client.start("s2", "two").await;

            assert_backs_off(&mux.backends[1]).await;
            assert_eq!(mux.backends[0].seen.lock().unwrap().starts, 1);
            mux.release("go");
            let results = client.finish(2).await;
            assert!(results.values().all(|r| r.terminal["type"] == "done"));
            let texts = mux.backends[0].seen.lock().unwrap().texts.clone();
            assert_eq!(texts, ["one until:go", "two"]);
            assert_eq!(mux.backends[1].seen.lock().unwrap().starts, 0);
            assert_eq!(totals(&mux).await, (2, 2));
            assert_no_penalty(&mux).await;
        }
    }

    const COOLDOWN: Duration = Duration::from_millis(20);

    /// A dispatcher with one backend and a short cooldown.
    fn dispatcher_with_short_cooldown() -> Dispatcher {
        let mut d = dispatcher(1);
        Arc::make_mut(&mut d.config).circuit_cooldown = COOLDOWN;
        d
    }

    /// Wait for the end of a cooldown, and count how many ended.
    async fn cooldowns_ended(d: &mut Dispatcher) -> usize {
        let is_end = |e: &DispatchEvent| matches!(e, DispatchEvent::BackendRecovered(_));
        let first = async { while !is_end(&d.dispatch_rx.recv().await.unwrap()) {} };
        let in_time = tokio::time::timeout(crate::test_support::WAIT, first).await;
        in_time.expect("no cooldown ended");
        1 + further_cooldowns_ended(d).await
    }

    async fn further_cooldowns_ended(d: &mut Dispatcher) -> usize {
        tokio::time::sleep(3 * COOLDOWN).await;
        let events = std::iter::from_fn(|| d.dispatch_rx.try_recv().ok());
        let is_end = |e: &DispatchEvent| matches!(e, DispatchEvent::BackendRecovered(_));
        events.filter(is_end).count()
    }

    /// What is shown for the only backend: the circuit in `/health`, and every
    /// state whose `mux_backend_state` is 1.
    fn shown(d: &Dispatcher) -> (String, Vec<String>) {
        let families = d.metrics.registry.gather();
        let mut states = families.iter();
        let states = states.find(|f| f.get_name() == "mux_backend_state");
        let on = |m: &&prometheus::proto::Metric| m.get_gauge().get_value() == 1.0;
        let state = |m: &prometheus::proto::Metric| {
            let label = m.get_label().iter().find(|l| l.get_name() == "state");
            label.unwrap().get_value().to_owned()
        };
        let states = states.unwrap().get_metric().iter().filter(on).map(state);
        (d.snapshot().backends[0].circuit.clone(), states.collect())
    }

    #[track_caller]
    fn assert_shown(d: &Dispatcher, circuit: &str, state: &str) {
        assert_eq!(shown(d), (circuit.to_owned(), vec![state.to_owned()]));
    }

    /// The connect that is running, or the idle connection, is lost. That one is
    /// drained then, also if a hand-off has already found it dead.
    fn lose(d: &mut Dispatcher, loss: ConnectionLoss) {
        let epoch = d.backends[0].epoch;
        let established = d.backends[0].state != BackendState::Connecting;
        d.handle_connection_lost(BackendId(0), epoch, loss, established);
        if established {
            assert_eq!(d.backends[0].state, BackendState::Draining);
            d.handle_drain_ended(BackendId(0), epoch);
        }
    }

    /// Run a request on a connection that is announced now.
    fn run_one(d: &mut Dispatcher, outcome: ForwardOutcome) {
        d.handle_new_request(request_with_retries(0));
        let job = announce_now(d, 0).try_recv().unwrap();
        assert_eq!(d.backends[0].state, BackendState::Busy);
        complete(d, 0, job, outcome);
    }

    fn success() -> ForwardOutcome {
        ForwardOutcome::Success {
            ttfc: MS,
            first_chunk_at: Instant::now(),
            audio_duration: 1.0,
        }
    }

    /// Open the circuit by failed connects and let the cooldown end.
    fn half_open(d: &mut Dispatcher) {
        for _ in 0..FAILED_CONNECTS_TO_OPEN {
            lose(d, failed());
        }
        assert_shown(d, "open", "circuit_open");
        d.handle_backend_recovered(BackendId(0));
        assert_shown(d, "half_open", "connecting");
    }

    /// Whatever the threshold for failed requests is.
    #[tokio::test]
    async fn failed_connects_open_the_circuit_only_after_the_longest_backoff() {
        for threshold in [1, 3, 20] {
            let mut d = dispatcher_with_short_cooldown();
            d.backends[0].circuit = CircuitBreaker::new(threshold);
            for failures in 1..FAILED_CONNECTS_TO_OPEN {
                let epoch = d.backends[0].epoch;
                lose(&mut d, failed());
                assert_shown(&d, "closed", "connecting");
                assert_eq!(d.backends[0].reconnect_attempt, failures);
                assert_eq!(d.backends[0].epoch, epoch + 1, "not reconnected");
            }
            assert_eq!(further_cooldowns_ended(&mut d).await, 0);

            let epoch = d.backends[0].epoch;
            lose(&mut d, failed());
            assert_shown(&d, "open", "circuit_open");
            assert_eq!(d.backends[0].state, BackendState::Disconnected);
            assert_eq!(d.backends[0].circuit.consecutive_failures(), 0);
            assert_eq!(d.backends[0].scoring.total_requests, 0);
            assert_eq!(d.backends[0].scoring.ttfc_ewma_ms(), 0.0);
            assert_eq!(cooldowns_ended(&mut d).await, 1);
            assert_eq!(d.backends[0].epoch, epoch, "reconnected");
        }
    }

    /// The mock's restart takes 1 to 5 s: at most six connects fail.
    #[tokio::test]
    async fn short_outage_is_ridden_out_with_the_circuit_closed() {
        let mut d = dispatcher_with_short_cooldown();
        for _ in 0..6 {
            lose(&mut d, failed());
            assert_shown(&d, "closed", "connecting");
        }
        run_one(&mut d, success());
        assert_shown(&d, "closed", "connecting");
        assert_eq!(d.backends[0].reconnect_attempt, 0);
        assert_eq!(d.backends[0].scoring.total_requests, 1);
        assert_eq!(d.backends[0].scoring.error_rate(), 0.0);
        assert_eq!(further_cooldowns_ended(&mut d).await, 0);
    }

    /// Good is a connection that served, or that stayed ready for a while.
    #[tokio::test]
    async fn good_connection_restarts_the_count_of_failed_connects() {
        for served in [true, false] {
            let mut d = dispatcher(1);
            for _ in 0..3 {
                for _ in 1..FAILED_CONNECTS_TO_OPEN {
                    lose(&mut d, failed());
                }
                if served {
                    run_one(&mut d, success());
                } else {
                    let _job_rx = announce(&mut d, 0);
                    lose(&mut d, closed());
                }
                assert_shown(&d, "closed", "connecting");
                assert_eq!(d.backends[0].reconnect_attempt, 0);
                assert_eq!(d.backends[0].circuit.consecutive_failures(), 0);
            }
        }
    }

    /// The mock closes a connection that stayed idle for 30 s.
    #[tokio::test]
    async fn ordinary_idle_closes_never_count_toward_the_circuit() {
        let mut d = dispatcher_with_short_cooldown();
        for _ in 0..3 * d.config.circuit_threshold {
            let _job_rx = announce(&mut d, 0);
            assert_shown(&d, "closed", "ready");
            lose(&mut d, closed());
            assert_shown(&d, "closed", "connecting");
            assert_clean(&d, 0);
        }
        assert_eq!(further_cooldowns_ended(&mut d).await, 0);

        half_open(&mut d);
        let _job_rx = announce(&mut d, 0);
        lose(&mut d, closed());
        assert_shown(&d, "half_open", "connecting");
    }

    /// The backend keeps every connection for a while and refuses every `start`,
    /// each of another request: one alone would use up its free returns.
    #[tokio::test]
    async fn refused_starts_count_as_failed_connects_however_long_the_slot_idled() {
        let mut d = dispatcher(1);
        for refusals in 1..=FAILED_CONNECTS_TO_OPEN {
            d.handle_new_request(request_with_retries(3));
            assert_eq!(d.backends[0].circuit.state(), CircuitState::Closed);
            assert_eq!(d.backends[0].state, BackendState::Connecting);
            let job = announce(&mut d, 0).try_recv().unwrap();
            complete(&mut d, 0, job, ForwardOutcome::SlotLost(failed()));
            assert_eq!(d.backends[0].reconnect_attempt, refusals);
            assert_eq!(d.backends[0].scoring.total_requests, 0);
            let Some(head) = d.queue.peek_at(0) else {
                assert_eq!(refusals, FAILED_CONNECTS_TO_OPEN);
                break;
            };
            assert_eq!(head.retries_remaining, 3);
            let key = head.key();
            d.handle_cancel(key);
        }
        assert_shown(&d, "open", "circuit_open");
    }

    #[tokio::test]
    async fn failed_probe_connect_opens_the_circuit_for_another_cooldown() {
        let mut d = dispatcher_with_short_cooldown();
        half_open(&mut d);
        assert_eq!(cooldowns_ended(&mut d).await, 1);
        for _ in 0..2 {
            assert_eq!(d.backends[0].reconnect_attempt, 0, "probe backs off");
            let epoch = d.backends[0].epoch;
            lose(&mut d, failed());
            assert_shown(&d, "open", "circuit_open");
            assert_eq!(d.backends[0].epoch, epoch, "reconnected");
            assert_eq!(cooldowns_ended(&mut d).await, 1);
            d.handle_backend_recovered(BackendId(0));
            assert_eq!(d.backends[0].epoch, epoch + 1, "no probe");
            assert_shown(&d, "half_open", "connecting");
        }
    }

    /// The probe connect succeeded; then the connection was lost, or used, and
    /// the backend cannot be reached for a moment.
    #[tokio::test]
    async fn failed_connects_after_a_good_probe_open_the_circuit_only_after_the_longest_backoff() {
        type Setup = fn(&mut Dispatcher);
        let setups: [(&str, u32, Setup); 4] = [
            ("lost soon", 1, |d| {
                let _job_rx = announce_now(d, 0);
                lose(d, closed());
            }),
            ("closed when idle", 0, |d| {
                let _job_rx = announce(d, 0);
                lose(d, closed());
            }),
            ("attempt stopped", 0, |d| {
                run_one(d, ForwardOutcome::Cancelled)
            }),
            ("start refused", 1, |d| {
                run_one(d, ForwardOutcome::SlotLost(failed()));
                let key = d.queue.peek_at(0).unwrap().key();
                d.handle_cancel(key);
            }),
        ];
        for (label, already, setup) in setups {
            let mut d = dispatcher_with_short_cooldown();
            half_open(&mut d);
            assert_eq!(cooldowns_ended(&mut d).await, 1);
            setup(&mut d);
            assert_eq!(d.backends[0].reconnect_attempt, already, "{label}");
            for failures in already + 1..FAILED_CONNECTS_TO_OPEN {
                let epoch = d.backends[0].epoch;
                lose(&mut d, failed());
                assert_shown(&d, "half_open", "connecting");
                assert_eq!(d.backends[0].reconnect_attempt, failures, "{label}");
                assert_eq!(d.backends[0].epoch, epoch + 1, "{label}: not reconnected");
            }
            lose(&mut d, failed());
            assert_shown(&d, "open", "circuit_open");
            assert_eq!(cooldowns_ended(&mut d).await, 1, "{label}");

            // The next cooldown has a probe of its own.
            d.handle_backend_recovered(BackendId(0));
            lose(&mut d, failed());
            assert_shown(&d, "open", "circuit_open");
            assert_eq!(cooldowns_ended(&mut d).await, 1, "{label}");
        }
    }

    #[tokio::test]
    async fn request_still_decides_after_a_good_probe_and_a_failed_connect() {
        for (outcome, circuit, state) in [
            (success(), "closed", "connecting"),
            (ForwardOutcome::BackendCrashed, "open", "circuit_open"),
        ] {
            let mut d = dispatcher_with_short_cooldown();
            half_open(&mut d);
            assert_eq!(cooldowns_ended(&mut d).await, 1);
            let _job_rx = announce(&mut d, 0);
            lose(&mut d, closed());
            lose(&mut d, failed());
            assert_shown(&d, "half_open", "connecting");
            run_one(&mut d, outcome);
            assert_shown(&d, circuit, state);
            let ended = match circuit {
                "open" => cooldowns_ended(&mut d).await,
                _ => further_cooldowns_ended(&mut d).await,
            };
            assert_eq!(ended, usize::from(circuit == "open"));
        }
    }

    #[tokio::test]
    async fn next_request_decides_about_a_half_open_circuit() {
        let mut d = dispatcher(1);
        half_open(&mut d);
        run_one(&mut d, success());
        assert_shown(&d, "closed", "connecting");

        // Whatever the failure count: it is 1 here.
        for outcome in [
            ForwardOutcome::BackendCrashed,
            ForwardOutcome::BackendHung,
            ForwardOutcome::MalformedResponse("x".into()),
            ForwardOutcome::BackendError("x".into()),
        ] {
            let mut d = dispatcher_with_short_cooldown();
            half_open(&mut d);
            assert_eq!(cooldowns_ended(&mut d).await, 1);
            run_one(&mut d, outcome);
            assert_eq!(d.backends[0].circuit.consecutive_failures(), 1);
            assert_shown(&d, "open", "circuit_open");
            assert_eq!(d.backends[0].state, BackendState::Disconnected);
            assert_eq!(cooldowns_ended(&mut d).await, 1);
        }

        // A cancel says nothing about the backend.
        let mut d = dispatcher(1);
        half_open(&mut d);
        run_one(&mut d, ForwardOutcome::Cancelled);
        assert_shown(&d, "half_open", "connecting");
    }

    #[tokio::test]
    async fn only_measured_times_to_the_first_chunk_enter_the_score() {
        let shown = |d: &Dispatcher| d.snapshot().backends[0].ttfc_ewma_ms;
        let served = |ms: u32, audio_duration| ForwardOutcome::Success {
            ttfc: ms * MS,
            first_chunk_at: Instant::now(),
            audio_duration,
        };
        let failures = [
            ForwardOutcome::BackendHung,
            ForwardOutcome::BackendCrashed,
            ForwardOutcome::MalformedResponse("x".into()),
            ForwardOutcome::BackendError("x".into()),
        ];
        for failure in failures {
            let label = format!("{failure:?}");
            let mut d = dispatcher(1);
            run_one(&mut d, failure);
            assert_eq!(shown(&d), 0.0, "{label}");
            run_one(&mut d, served(300, 1.0));
            assert_eq!(shown(&d), 300.0, "{label}");
        }

        let mut d = dispatcher(1);
        run_one(&mut d, served(300, 1.0));
        run_one(&mut d, ForwardOutcome::BackendHung);
        assert_eq!(shown(&d), 300.0);
        run_one(&mut d, served(400, 1.0));
        assert_eq!(shown(&d), 330.0);
        assert_eq!(d.backends[0].scoring.total_requests, 3);
    }

    /// Two ready backends. The first is half-open after five failed requests and
    /// has been slow; the second has a clean record and is fast.
    fn half_open_next_to_a_better_one() -> (Dispatcher, [oneshot::Receiver<SlotJob>; 2]) {
        let mut d = dispatcher(2);
        d.backends[0].scoring.record_ttfc(900.0);
        d.backends[1].scoring.record_ttfc(100.0);
        for _ in 0..5 {
            d.backends[0].scoring.record_result(false);
            let _ = d.backends[0].circuit.record_failure();
        }
        d.backends[0].state = BackendState::Disconnected;
        d.handle_backend_recovered(BackendId(0));
        assert_eq!(d.backends[0].circuit.state(), CircuitState::HalfOpen);
        let jobs = [announce(&mut d, 0), announce(&mut d, 1)];
        (d, jobs)
    }

    #[tokio::test]
    async fn half_open_backend_gets_the_next_request_whatever_its_score() {
        let (mut d, mut jobs) = half_open_next_to_a_better_one();
        d.handle_new_request(request_with_retries(3));
        let trial = jobs[0].try_recv().expect("passed over");
        // One request decides: the next does not wait for it.
        d.handle_new_request(request_with_retries(3));
        let other = jobs[1].try_recv().unwrap();

        complete(&mut d, 0, trial, success());
        assert_eq!(d.backends[0].circuit.state(), CircuitState::Closed);
        complete(&mut d, 1, other, success());
        // From here on the score counts again.
        let mut jobs = [announce(&mut d, 0), announce(&mut d, 1)];
        d.handle_new_request(request_with_retries(3));
        assert!(jobs[1].try_recv().is_ok());
    }

    #[tokio::test]
    async fn half_open_backend_gets_no_request_that_failed_on_it_if_another_can() {
        let (mut d, mut jobs) = half_open_next_to_a_better_one();
        let requests = [retry_after_backend_0(), retry_after_backend_0()];
        let [first, second] = requests.each_ref().map(|r| r.request_id);
        requests.into_iter().for_each(|r| d.handle_new_request(r));
        let job = jobs[1].try_recv().unwrap();
        assert_eq!(job.request.request_id, first);
        assert!(jobs[0].try_recv().is_err(), "the second did not wait");
        // Now no other can: the first has failed on both.
        complete(&mut d, 1, job, ForwardOutcome::BackendCrashed);
        let job = jobs[0].try_recv().unwrap();
        assert_eq!(job.request.request_id, first);
        assert_eq!(d.queue.peek_at(0).unwrap().request_id, second);
    }

    #[tokio::test]
    async fn half_open_backend_is_not_tried_with_the_last_attempt_of_a_request() {
        for (retries, expected) in [(0, 1), (1, 0)] {
            let (mut d, mut jobs) = half_open_next_to_a_better_one();
            d.handle_new_request(request_with_retries(retries));
            assert!(jobs[expected].try_recv().is_ok(), "{retries} retries left");
        }
        // It is not shut out: here the scores speak for it.
        let (mut d, mut jobs) = half_open_next_to_a_better_one();
        d.backends[1].scoring.record_ttfc(9000.0);
        for _ in 0..5 {
            d.backends[1].scoring.record_result(false);
        }
        d.handle_new_request(request_with_retries(0));
        assert!(jobs[0].try_recv().is_ok());
    }

    #[tokio::test]
    async fn failed_requests_open_the_circuit_at_the_threshold() {
        let mut d = dispatcher_with_short_cooldown();
        for _ in 1..d.config.circuit_threshold {
            run_one(&mut d, ForwardOutcome::BackendCrashed);
            assert_shown(&d, "closed", "connecting");
        }
        run_one(&mut d, ForwardOutcome::BackendCrashed);
        assert_shown(&d, "open", "circuit_open");
        assert_eq!(cooldowns_ended(&mut d).await, 1);
    }

    /// Submit a request with retries left, and return what its client is sent.
    fn submit(d: &mut Dispatcher) -> Arc<BinaryRouter> {
        let (mut request, client) = routed_request();
        request.retries_remaining = 3;
        d.handle_new_request(request);
        client
    }

    /// How many requests are queued, by the metric, and how many ended so.
    fn queued_and(d: &Dispatcher, status: &str) -> (i64, u64) {
        let ended = d.metrics.requests_total.with_label_values(&[status]);
        assert_eq!(d.metrics.queue_depth.get(), d.queue.len() as i64);
        (d.metrics.queue_depth.get(), ended.get())
    }

    #[tokio::test(start_paused = true)]
    async fn queued_requests_end_when_the_last_circuit_opens_and_new_ones_at_once() {
        for backends in [1, 2] {
            let (logs, _guard) = Logs::capture();
            let mut d = dispatcher(backends);
            // Not over before the last circuit opens.
            Arc::make_mut(&mut d.config).circuit_cooldown = Duration::from_secs(3600);
            (0..backends).for_each(|b| d.spawn_connect(BackendId(b)));
            let clients = [submit(&mut d), submit(&mut d)];
            while d.snapshot().status == "ok" {
                assert_eq!(queued_and(&d, "error"), (2, 0));
                match d.dispatch_rx.recv().await.unwrap() {
                    DispatchEvent::ConnectionLost {
                        backend_id,
                        epoch,
                        loss,
                        draining,
                    } => d.handle_connection_lost(backend_id, epoch, loss, draining),
                    _ => panic!("not a refused connect"),
                }
            }
            for client in clients {
                assert_eq!(waiting_errors(&client), [NO_BACKEND]);
            }
            assert_eq!(queued_and(&d, "error"), (0, 2));

            assert_eq!(waiting_errors(&submit(&mut d)), [NO_BACKEND]);
            assert_eq!(queued_and(&d, "error"), (0, 3));
            assert!(d.live.is_empty());
            // The new one was refused: it was never in the queue.
            let emptied = logs.lines("ended the queued requests");
            assert_eq!(emptied.len(), 1, "{emptied:?}");
            assert!(emptied[0].contains(" WARN ") && emptied[0].contains("requests=2"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn open_circuit_ends_nothing_while_the_other_backend_is_only_busy() {
        let mut d = dispatcher(2);
        let mut running = announce(&mut d, 1);
        let first = submit(&mut d);
        let second = submit(&mut d);
        for _ in 0..FAILED_CONNECTS_TO_OPEN {
            lose(&mut d, failed());
        }
        assert_shown(&d, "open", "circuit_open");
        let third = submit(&mut d);
        advance(Duration::from_secs(3600)).await;
        assert_eq!(queued_and(&d, "error"), (2, 0));
        assert_eq!(d.in_flight.len(), 1);
        for client in [&first, &second, &third] {
            assert!(waiting_errors(client).is_empty());
        }
        for served in 1..=3 {
            complete(&mut d, 1, running.try_recv().unwrap(), success());
            assert_eq!(queued_and(&d, "success").1, served);
            running = announce(&mut d, 1);
        }
        assert_eq!(queued_and(&d, "error"), (0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn request_waits_for_a_probe_and_ends_if_that_fails() {
        for reached in [true, false] {
            let mut d = dispatcher(1);
            half_open(&mut d);
            let client = submit(&mut d);
            assert_eq!(queued_and(&d, "error"), (1, 0));
            assert!(waiting_errors(&client).is_empty());
            if reached {
                let job = announce(&mut d, 0).try_recv().unwrap();
                complete(&mut d, 0, job, success());
                assert_eq!(queued_and(&d, "success"), (0, 1));
            } else {
                lose(&mut d, failed());
                assert_eq!(waiting_errors(&client), [NO_BACKEND]);
                assert_eq!(queued_and(&d, "error"), (0, 1));
            }
        }
    }

    /// A failed request, and a refused one that would come back uncharged.
    #[tokio::test(start_paused = true)]
    async fn request_whose_attempt_opens_the_last_circuit_ends_with_retries_left() {
        for outcome in [
            ForwardOutcome::BackendCrashed,
            ForwardOutcome::SlotLost(failed()),
        ] {
            let mut d = dispatcher(2);
            for _ in 0..FAILED_CONNECTS_TO_OPEN {
                lose(&mut d, failed());
            }
            d.backends[1].circuit = CircuitBreaker::new(1);
            d.backends[1].reconnect_attempt = FAILED_CONNECTS_TO_OPEN - 1;
            let mut job_rx = announce(&mut d, 1);
            let client = submit(&mut d);
            complete(&mut d, 1, job_rx.try_recv().unwrap(), outcome);
            assert_eq!(waiting_errors(&client), [NO_BACKEND]);
            assert_eq!(queued_and(&d, "error"), (0, 1));
            assert_eq!(queued_and(&d, "retry"), (0, 0));
            assert!(d.live.is_empty());
        }
    }

    /// The hand-off is charged and opens the circuit; the report about the dead
    /// slot comes after that.
    #[tokio::test]
    async fn loss_reported_after_the_circuit_opened_starts_no_second_cooldown() {
        for loss in [failed, closed] {
            let mut d = dispatcher_with_short_cooldown();
            let mut request = request_with_retries(3);
            request.free_returns = MAX_FREE_RETURNS;
            half_open(&mut d);
            assert_eq!(cooldowns_ended(&mut d).await, 1);
            d.handle_new_request(request);
            announce_dead(&mut d);
            assert_shown(&d, "open", "circuit_open");
            lose(&mut d, loss());
            assert_shown(&d, "open", "circuit_open");
            assert_eq!(d.backends[0].state, BackendState::Disconnected);
            assert_eq!(cooldowns_ended(&mut d).await, 1);
        }
    }

    /// Announce a connection whose task has already given it up.
    fn announce_dead(d: &mut Dispatcher) {
        let epoch = d.backends[0].epoch;
        let (dead, _) = oneshot::channel();
        d.handle_connection_established(BackendId(0), epoch, dead);
    }

    #[tokio::test]
    async fn recovery_nobody_waits_for_changes_nothing() {
        // Returns the other end of the connection, if there is one.
        type Setup = fn(&mut Dispatcher) -> Option<oneshot::Receiver<SlotJob>>;
        let setups: [(&str, Setup); 6] = [
            // Cannot happen: an open circuit takes no request.
            ("open, not disconnected", |d| {
                half_open(d);
                lose(d, failed());
                d.backends[0].state = BackendState::Busy;
                None
            }),
            ("closed, connecting", |_| None),
            ("closed, dead slot not reported yet", |d| {
                d.handle_new_request(request_with_retries(3));
                announce_dead(d);
                None
            }),
            ("half-open, probe running", |d| {
                half_open(d);
                None
            }),
            ("half-open, ready", |d| {
                half_open(d);
                Some(announce_now(d, 0))
            }),
            ("half-open, busy", |d| {
                half_open(d);
                d.handle_new_request(request_with_retries(3));
                Some(announce_now(d, 0))
            }),
        ];
        for (label, setup) in setups {
            let mut d = dispatcher(1);
            let _job_rx = setup(&mut d);
            d.backends[0].reconnect_attempt = 2;
            let now = |d: &Dispatcher| {
                let b = &d.backends[0];
                let circuit = (b.circuit.state(), b.circuit.consecutive_failures());
                (b.state, b.epoch, b.reconnect_attempt, circuit, shown(d))
            };
            let before = now(&d);
            d.handle_backend_recovered(BackendId(0));
            assert_eq!(now(&d), before, "{label}");
        }
    }

    #[tokio::test]
    async fn refused_start_moves_on_uncharged_and_the_backend_backs_off() {
        for text in [
            "Worker busy — one request at a time",
            "Worker unavailable (restarting)",
        ] {
            let script = move |n| match n {
                0 => OnAccept::ErrorAfter(0, text),
                _ => OnAccept::Serve,
            };
            let refusing = spawn_scripted_backend(script).await;
            let serving = spawn_scripted_backend(|_| OnAccept::Serve).await;
            let mux = Mux::over(vec![refusing, serving]).await;
            mux.all_ready().await;
            let sent = Instant::now();
            let mut client = TestClient::connect(mux.addr).await;
            client.start("s1", "one two").await;
            let s1 = client.finish(1).await.remove("s1").unwrap();
            assert_eq!(s1.terminal["type"], "done", "{:?}", s1.terminal);
            assert_eq!(s1.words, ["one", "two"]);
            // Two starts, but only the one that was served is a sample.
            assert_eq!(totals(&mux).await, (2, 1));
            assert_eq!(mux.health().await.backends[0].total_requests, 0);
            assert_no_penalty(&mux).await;

            mux.backends[0].wait_for(|s| s.accepted.len() == 2).await;
            let reconnected = mux.backends[0].seen.lock().unwrap().accepted[1];
            assert!(reconnected - sent >= BACKOFFS[0], "no backoff");
            // It serves again, and nothing is held against it.
            mux.all_ready().await;
            request_succeeds_first_time(&mux).await;
            let backends = mux.health().await.backends;
            assert!(backends.iter().all(|b| b.circuit == "closed"));
        }
    }

    #[tokio::test]
    async fn request_that_every_backend_refuses_ends_with_an_error() {
        let mut backends = Vec::new();
        // Enough that none has to back off for long.
        for _ in 0..4 {
            let refuse = OnAccept::ErrorAfter(0, "Worker busy — one request at a time");
            backends.push(spawn_scripted_backend(move |_| refuse).await);
        }
        let mux = Mux::over(backends).await;
        let mut client = TestClient::connect(mux.addr).await;
        client.start("s1", "one two").await;
        let s1 = client.finish(1).await.remove("s1").unwrap();
        assert_eq!(s1.terminal["type"], "error");
        // The free returns, then the first attempt that counts and 3 retries.
        let (starts, samples) = totals(&mux).await;
        assert_eq!((starts, samples), (MAX_FREE_RETURNS as usize + 4, 4));
    }

    #[tokio::test]
    async fn error_after_the_backend_began_costs_a_retry_whatever_it_says() {
        for (frames, words) in [(1, &["one", "two"][..]), (2, &["chunk", "one", "two"])] {
            let script = move |n| match n {
                0 => OnAccept::ErrorAfter(frames, "GPU busy, giving up"),
                _ => OnAccept::Serve,
            };
            let failing = spawn_scripted_backend(script).await;
            let serving = spawn_scripted_backend(|_| OnAccept::Serve).await;
            let mux = Mux::over(vec![failing, serving]).await;
            mux.all_ready().await;
            let mut client = TestClient::connect(mux.addr).await;
            client.start("s1", "one two").await;
            let s1 = client.finish(1).await.remove("s1").unwrap();
            assert_eq!(s1.terminal["type"], "done", "{:?}", s1.terminal);
            assert_eq!(s1.words, words);
            let retries = mux.metrics.requests_total.with_label_values(&["retry"]);
            assert_eq!(retries.get(), 1);
            let backends = mux.health().await.backends;
            let record = |b: &crate::health::BackendHealth| (b.total_requests, b.error_rate);
            assert_eq!(record(&backends[0]), (1, 1.0));
            assert_eq!(record(&backends[1]), (1, 0.0));
            assert_eq!(backends[0].consecutive_failures, 1);
        }
    }

    /// The first answer is only `queued` and `done`.
    #[tokio::test]
    async fn done_without_audio_is_charged_and_a_normal_one_is_not() {
        let backend = spawn_scripted_backend(|_| OnAccept::Serve).await;
        let mux = Mux::over_with(vec![backend], |c| c.max_retries = 0).await;
        let mut client = TestClient::connect(mux.addr).await;
        for (text, end, failures, served) in [("done", "error", 1, 0), ("one", "done", 0, 1)] {
            client.start("s1", text).await;
            let s1 = client.finish(1).await.remove("s1").unwrap();
            assert_eq!(s1.terminal["type"], end, "{:?}", s1.terminal);
            let backend = &mux.health().await.backends[0];
            assert_eq!(backend.consecutive_failures, failures, "{text}");
            assert_eq!(mux.metrics.ttfc_seconds.get_sample_count(), served);
        }
    }

    /// Three failed requests open the circuit: failed connects would take the
    /// whole backoff schedule. The probe after the first cooldown is refused.
    #[tokio::test]
    async fn backend_that_comes_back_is_probed_and_readmitted_by_a_request() {
        let script = |n| match n {
            0..3 => OnAccept::ErrorAfter(1, "GPU on fire"),
            3 => OnAccept::Refuse("Worker unavailable (restarting)"),
            _ => OnAccept::Serve,
        };
        let (logs, _guard) = Logs::capture();
        let backend = spawn_scripted_backend(script).await;
        let mut config = crate::test_support::config(vec![backend.addr]);
        Arc::make_mut(&mut config).circuit_cooldown = COOLDOWN;
        Arc::make_mut(&mut config).max_retries = 0;
        let mut mux = Mux::spawn_with(config).await;
        mux.backends = vec![backend];
        let mut client = TestClient::connect(mux.addr).await;
        for _ in 0..3 {
            client.start("s1", "one").await;
            let s1 = client.finish(1).await.remove("s1").unwrap();
            assert_eq!(s1.terminal["type"], "error");
        }
        // With no request to make anyone ask.
        mux.all_ready().await;
        assert_eq!(mux.health().await.backends[0].circuit, "half_open");
        let gaps = mux.backends[0].gaps();
        assert_eq!(gaps.len(), 4);
        assert!(gaps[2..].iter().all(|gap| *gap >= COOLDOWN), "{gaps:?}");
        client.start("s1", "one").await;
        let s1 = client.finish(1).await.remove("s1").unwrap();
        assert_eq!(s1.terminal["type"], "done", "{:?}", s1.terminal);
        assert_eq!(mux.health().await.backends[0].circuit, "closed");

        let circuit = logs.lines(" INFO tts_multiplexer::dispatch: circuit ");
        let transitions = ["opened", "half-open", "opened", "half-open", "closed"];
        assert_eq!(circuit.len(), transitions.len(), "{circuit:#?}");
        let addr = format!("addr={}", mux.backends[0].addr);
        for (line, transition) in circuit.iter().zip(transitions) {
            assert!(line.contains(&format!("circuit {transition}")), "{line}");
            assert!(line.contains(&addr), "{line}");
        }
    }

    /// What the dispatcher logs about a backend stays short, however much text
    /// the backend sent.
    #[tokio::test]
    async fn huge_refusal_is_logged_only_up_to_the_limit() {
        let (logs, _guard) = Logs::capture();
        let huge: &str = Box::leak("x".repeat(4 << 20).into_boxed_str());
        let backend = spawn_scripted_backend(move |_| OnAccept::Refuse(huge)).await;
        let mux = Mux::over(vec![backend]).await;
        let connects = |n| move |seen: &Seen| seen.accepted.len() >= n;
        mux.backends[0].wait_for(connects(3)).await;
        assert!(
            !logs.lines("before start: {").is_empty(),
            "refusal not logged"
        );
        assert!(logs.lines("").iter().all(|line| line.len() < 1000));
    }
}

#[cfg(test)]
mod queue_wait_tests {
    use super::*;
    use crate::client::router::{BinaryRouter, WriteWork};
    use crate::test_support::{config, request};
    use std::time::Duration;
    use tokio::time::{Instant as Clock, advance, sleep};

    const LIMIT: Duration = Duration::from_secs(30);
    const SECOND: Duration = Duration::from_secs(1);

    /// The resolution of tokio's timer. On a real clock the time is between two
    /// ticks, and even a sleep of no length lasts until the next.
    const TICK: Duration = Duration::from_millis(1);

    fn dispatcher(backends: usize) -> Dispatcher {
        let mut config = config(vec!["127.0.0.1:1".parse().unwrap(); backends]);
        Arc::make_mut(&mut config).queue_timeout = Some(LIMIT);
        Dispatcher::new(config, Arc::new(Metrics::new().unwrap()))
    }

    /// A request, and what its client is sent.
    fn watched() -> (PendingRequest, Arc<BinaryRouter>) {
        let router = BinaryRouter::new(4096);
        let mut request = request();
        let metrics = Arc::new(Metrics::new().unwrap());
        request.channel = ClientChannel::new(router.clone(), metrics);
        request.retries_remaining = 1;
        (request, router)
    }

    /// When the stream ended, which must be with the error for a wait too long.
    async fn gave_up(client: &Arc<BinaryRouter>) -> Clock {
        loop {
            match client.next_work().await.expect("closed") {
                WriteWork::Terminal(end) => {
                    assert!(end.contains("not dispatched within 30s"), "{end}");
                    return Clock::now();
                }
                WriteWork::Text(ack) => assert!(ack.contains("queued"), "{ack}"),
                WriteWork::Chunk(_) => panic!("audio from nowhere"),
            }
        }
    }

    /// Other events must not put the end off, and each request has its own.
    #[tokio::test(start_paused = true)]
    async fn every_queued_request_ends_when_its_own_time_is_up() {
        let d = dispatcher(1);
        let _busy = occupy(&d);
        let tx = d.sender();
        tokio::spawn(d.run());
        let begin = Clock::now();
        let (first, first_client) = watched();
        let (second, second_client) = watched();
        let start = DispatchEvent::NewRequest(first);
        tx.send(start).await.ok().unwrap();
        sleep(20 * SECOND).await;
        let start = DispatchEvent::NewRequest(second);
        tx.send(start).await.ok().unwrap();
        for (client, due) in [(first_client, LIMIT), (second_client, LIMIT + 20 * SECOND)] {
            let gave_up = tokio::time::timeout(2 * LIMIT, gave_up(&client)).await;
            let waited = gave_up.expect("waits for ever") - begin;
            assert!(waited >= due && waited < due + SECOND, "{waited:?}");
        }
    }

    /// Without a limit a queued request stays queued: a day later it has its
    /// ack and nothing else.
    #[tokio::test(start_paused = true)]
    async fn queued_request_waits_on_when_no_limit_is_set() {
        let mut d = dispatcher(1);
        Arc::make_mut(&mut d.config).queue_timeout = None;
        let _busy = occupy(&d);
        let tx = d.sender();
        tokio::spawn(d.run());
        let (request, client) = watched();
        tx.send(DispatchEvent::NewRequest(request))
            .await
            .ok()
            .unwrap();
        sleep(24 * 3600 * SECOND).await;
        match client.next_work().await.expect("closed") {
            WriteWork::Text(ack) => assert!(ack.contains("queued"), "{ack}"),
            _ => panic!("more than the ack"),
        }
        let more = tokio::time::timeout(SECOND, client.next_work()).await;
        assert!(more.is_err(), "the request ended");
    }

    /// Backend 0 gets ready: the first event that `run` will see, if this comes
    /// before any other.
    fn announce(d: &Dispatcher) -> oneshot::Receiver<SlotJob> {
        let (slot, job_rx) = oneshot::channel();
        let ready = DispatchEvent::ConnectionEstablished {
            backend_id: BackendId(0),
            epoch: 1,
            slot,
        };
        d.dispatch_tx.try_send(ready).ok().unwrap();
        job_rx
    }

    /// The same, and a request that keeps it busy for as long as this is held.
    fn occupy(d: &Dispatcher) -> oneshot::Receiver<SlotJob> {
        let job_rx = announce(d);
        let start = DispatchEvent::NewRequest(watched().0);
        d.dispatch_tx.try_send(start).ok().unwrap();
        job_rx
    }

    /// The dispatcher learns of the backend before it notices the time.
    #[tokio::test(start_paused = true)]
    async fn overdue_request_is_not_dispatched_even_if_a_backend_is_ready_first() {
        for (waited, in_time) in [(LIMIT - TICK, true), (LIMIT + TICK / 2, false)] {
            let mut d = dispatcher(1);
            let (request, client) = watched();
            d.handle_new_request(request);
            advance(waited).await;
            let job_rx = announce(&d);
            tokio::spawn(d.run());
            let dispatched = tokio::select! {
                job = job_rx => job.is_ok(),
                _ = gave_up(&client) => false,
            };
            assert_eq!(dispatched, in_time, "after {waited:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn request_that_need_not_wait_is_served_whatever_the_limit() {
        let mut d = dispatcher(1);
        Arc::make_mut(&mut d.config).queue_timeout = Some(Duration::ZERO);
        let job_rx = announce(&d);
        let start = DispatchEvent::NewRequest(watched().0);
        d.dispatch_tx.try_send(start).ok().unwrap();
        tokio::spawn(d.run());
        assert!(job_rx.await.is_ok(), "not dispatched");
    }

    /// Events that dispatch nothing, and there is always another one waiting.
    #[tokio::test(start_paused = true)]
    async fn overdue_request_ends_however_many_events_are_waiting() {
        let mut d = dispatcher(1);
        d.handle_new_request(watched().0);
        advance(LIMIT + TICK / 2).await;
        let tx = d.sender();
        let query = |_| {
            let (reply, health) = oneshot::channel();
            tx.try_send(DispatchEvent::QueryHealth(reply)).ok().unwrap();
            health
        };
        let queries: Vec<_> = (0..200).map(query).collect();
        tokio::spawn(d.run());
        let mut still_queued = 0;
        for health in queries {
            still_queued += health.await.unwrap().queue_depth;
        }
        assert_eq!(still_queued, 0, "events handled before it ended");
    }

    /// Let backend 0 take the next request in the queue.
    fn take(d: &mut Dispatcher) -> PendingRequest {
        let (slot, mut job_rx) = oneshot::channel();
        d.backends[0].state = BackendState::Connecting;
        let epoch = d.backends[0].epoch;
        d.handle_connection_established(BackendId(0), epoch, slot);
        job_rx.try_recv().expect("nothing dispatched").request
    }

    fn end(d: &mut Dispatcher, request: PendingRequest, outcome: ForwardOutcome) {
        d.handle_stream_completed(ForwardResult::new(BackendId(0), request, outcome));
    }

    #[tokio::test(start_paused = true)]
    async fn only_time_in_the_queue_counts_and_a_retry_waits_anew() {
        let mut d = dispatcher(1);
        let (request, client) = watched();
        d.handle_new_request(request);
        advance(LIMIT - SECOND).await;
        d.fail_overdue_requests();

        // On the backend for longer than any request may wait.
        let request = take(&mut d);
        advance(2 * LIMIT).await;
        d.fail_overdue_requests();
        assert_eq!((d.in_flight.len(), d.live.len()), (1, 1));

        end(&mut d, request, ForwardOutcome::BackendCrashed);
        advance(LIMIT - SECOND).await;
        d.fail_overdue_requests();
        assert_eq!((d.queue.len(), d.live.len()), (1, 1));
        advance(SECOND).await;
        d.fail_overdue_requests();
        assert_eq!((d.queue.len(), d.live.len()), (0, 0));
        gave_up(&client).await;
    }

    /// The retry at the head entered last, so what is overdue is behind it.
    #[tokio::test(start_paused = true)]
    async fn overdue_requests_leave_the_others_in_their_order() {
        let mut d = dispatcher(1);
        let mut requests: Vec<_> = (0..5).map(|_| watched().0).collect();
        let ids: Vec<_> = requests.iter().map(|r| r.request_id).collect();
        let later = requests.split_off(3);
        requests.into_iter().for_each(|r| d.handle_new_request(r));
        let retry = take(&mut d);
        advance(LIMIT / 2).await;
        later.into_iter().for_each(|r| d.handle_new_request(r));
        end(&mut d, retry, ForwardOutcome::BackendCrashed);

        advance(LIMIT / 2).await;
        d.fail_overdue_requests();
        let errors = d.metrics.requests_total.with_label_values(&["error"]);
        assert_eq!((errors.get(), d.metrics.queue_depth.get()), (2, 3));
        let left = (0..3).map(|i| d.queue.peek_at(i).unwrap().request_id);
        assert_eq!(left.collect::<Vec<_>>(), [ids[0], ids[3], ids[4]]);
    }

    #[tokio::test(start_paused = true)]
    async fn overdue_retry_completes_the_shutdown_drain() {
        let mut d = dispatcher(1);
        let (request, client) = watched();
        d.handle_new_request(request);
        let request = take(&mut d);
        let (done_tx, mut done_rx) = oneshot::channel();
        d.handle_begin_shutdown(done_tx);
        end(&mut d, request, ForwardOutcome::BackendCrashed);
        assert!(!d.drained(&mut done_rx), "a retry is still queued");
        advance(LIMIT).await;
        d.fail_overdue_requests();
        gave_up(&client).await;
        assert!(d.drained(&mut done_rx));
    }
}

#[cfg(test)]
mod metrics_tests {
    use super::*;
    use crate::test_support::{
        Mux, OnAccept, TestClient, TwoInFlight, spawn_scripted_backend, success,
    };

    /// The attempt of a request that was cancelled goes on, and its task may even
    /// be lost in the shutdown.
    #[tokio::test(start_paused = true)]
    async fn only_requests_that_a_client_waits_for_are_active() {
        let mut mux = TwoInFlight::new(|_| {}).await;
        let active = async |mux: &TwoInFlight| {
            let health = mux.health().await.active_streams;
            (health, mux.metrics.active_streams.get())
        };
        assert_eq!(active(&mux).await, (2, 2));
        let (conn_id, stream_id) = (mux.clients[0].0, "s1".into());
        mux.send(DispatchEvent::CancelStream { conn_id, stream_id });
        assert_eq!(active(&mux).await, (1, 1), "still discarding");
        let (done_tx, _done_rx) = oneshot::channel();
        mux.send(DispatchEvent::BeginShutdown { done_tx });
        let (backend_id, epoch) = (BackendId(0), 1);
        mux.send(DispatchEvent::ConnectTaskPanicked { backend_id, epoch });
        assert_eq!(active(&mux).await, (1, 1));
        mux.end(1, success());
        assert_eq!(active(&mux).await, (0, 0));
    }

    /// The only backend is busy at first, and then fails the request once, some
    /// time after a first chunk.
    #[tokio::test]
    async fn ttfc_is_what_the_client_waited_and_the_score_what_the_attempt_took() {
        const PAUSE: Duration = Duration::from_millis(300);
        let script = |n| match n {
            1 => OnAccept::ErrorAfter(2, "CUDA out of memory"),
            _ => OnAccept::Serve,
        };
        let mux = Mux::over(vec![spawn_scripted_backend(script).await]).await;
        let mut other = TestClient::connect(mux.addr).await;
        other.start("s1", "a until:go").await;
        mux.started("a until:go").await;

        let mut client = TestClient::connect(mux.addr).await;
        let sent = Instant::now();
        client.start("s1", "until:fail b").await;
        client.expect_text("queued").await;
        let queued = Instant::now();
        tokio::time::sleep(PAUSE).await;
        mux.release("go");
        other.finish(1).await;
        let ttfc = &mux.metrics.ttfc_seconds;
        assert_eq!(ttfc.get_sample_count(), 1);
        let others = ttfc.get_sample_sum();
        let others_score = mux.health().await.backends[0].ttfc_ewma_ms;
        mux.started("until:fail b").await;
        tokio::time::sleep(PAUSE).await;
        mux.release("fail");

        let s1 = client.finish(1).await.remove("s1").unwrap();
        let ended = Instant::now();
        assert_eq!(s1.terminal["type"], "done", "{:?}", s1.terminal);
        assert_eq!(s1.words, ["chunk", "b"]);
        let retries = mux.metrics.requests_total.with_label_values(&["retry"]);
        assert_eq!((ttfc.get_sample_count(), retries.get()), (2, 1));
        // The connection for the second attempt, made after the first had failed.
        let retried = mux.backends[0].seen.lock().unwrap().accepted[2];
        let seen = Duration::from_secs_f64(ttfc.get_sample_sum() - others);
        let bounds = retried - queued..ended - sent;
        assert!(bounds.contains(&seen), "{seen:?}, not in {bounds:?}");
        // The newest sample counts 0.3. The backend takes 20 ms for a chunk.
        let score = mux.health().await.backends[0].ttfc_ewma_ms;
        let attempt = (score - 0.7 * others_score) / 0.3;
        let bounds = 19.9..(ended - retried).as_secs_f64() * 1000.0 + 0.1;
        assert!(bounds.contains(&attempt), "{attempt} ms, not in {bounds:?}");
    }
}

#[cfg(test)]
mod log_tests {
    use super::*;
    use crate::test_support::{
        Logs, Mux, OnAccept, TestClient, config, request, spawn_scripted_backend,
    };

    #[tokio::test]
    async fn rejected_start_is_one_debug_line_with_its_reason() {
        let (logs, _guard) = Logs::capture();
        let mut config = config(vec!["127.0.0.1:1".parse().unwrap()]);
        Arc::make_mut(&mut config).max_streams_per_conn = 1;
        Arc::make_mut(&mut config).max_queue_depth = 1;
        let mut d = Dispatcher::new(config, Arc::new(Metrics::new().unwrap()));
        let accepted = request();
        let (same, other) = (accepted.conn_id, ConnId::next());
        d.handle_new_request(accepted);
        assert!(logs.lines("rejected").is_empty());

        for (conn_id, id, text, reason) in [
            (same, "s1", "hello", "already active"),
            (
                same,
                "s\n2",
                "hello",
                "stream limit exceeded (1 per connection)",
            ),
            (other, "s\n3", "", "Missing 'text' field"),
            (other, "s\n4", "hello", "queue full (1/1)"),
            (other, "s\n5", "hello", "server shutting down"),
        ] {
            d.shutting_down = reason.contains("shutting down");
            let before = logs.lines("").len();
            let (stream_id, text) = (id.into(), text.into());
            d.handle_new_request(PendingRequest {
                conn_id,
                stream_id,
                text,
                ..request()
            });
            let lines = &logs.lines("")[before..];
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].contains(" DEBUG "), "{lines:?}");
            assert!(lines[0].contains(&format!("stream={id:?}")), "{lines:?}");
            assert!(lines[0].contains(reason), "{lines:?}");
        }
    }

    #[tokio::test]
    async fn failed_attempt_is_one_warning_and_backends_are_named_by_address() {
        const NEVER: Duration = Duration::from_secs(60);
        let failing = |n| match n {
            0 => OnAccept::ErrorAfter(1, "GPU\non fire"),
            _ => OnAccept::Serve,
        };
        let failed = |reason| vec![r#"stream="s1""#, "retries_left=0", reason];
        for (text, hang_timeout, fields) in [
            (
                "hang",
                Duration::from_millis(200),
                failed(r#"reason="hung""#),
            ),
            ("one", NEVER, failed(r#"reason="error: GPU\non fire""#)),
            ("close", NEVER, failed(r#"reason="crashed""#)),
            // It overflows the clock, so the task panics once the `start` is sent.
            (
                "two",
                Duration::MAX,
                vec![r#"error="connect task panicked""#],
            ),
        ] {
            let (logs, _guard) = Logs::capture();
            let backend = match text {
                "one" => spawn_scripted_backend(failing).await,
                _ => spawn_scripted_backend(|_| OnAccept::Serve).await,
            };
            let mux = Mux::over_with(vec![backend], |c| {
                c.max_retries = 0;
                c.hang_timeout = hang_timeout;
            });
            let mux = mux.await;
            let mut client = TestClient::connect(mux.addr).await;
            client.start("s1", text).await;
            client.expect_text("queued").await;
            client.expect_text("error").await;
            mux.all_ready().await;

            let warnings = logs.lines(" WARN ");
            assert_eq!(warnings.len(), 1, "{warnings:#?}");
            for field in fields {
                assert!(warnings[0].contains(field), "{field}: {warnings:?}");
            }
            let addr = format!("addr={}", mux.backends[0].addr);
            for line in logs.lines("") {
                let about_backend = line.contains("backend=") || line.contains("forward:");
                assert!(!about_backend || line.contains(&addr), "{line}");
            }
        }
    }
}
