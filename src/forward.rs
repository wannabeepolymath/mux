use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::poll_immediate;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

use crate::backend::{BackendWs, ConnectionLoss};
use crate::client::router::ClientChannel;
use crate::dispatch::{DispatchEvent, PendingRequest};
use crate::metrics::Metrics;
use crate::protocol::backend::BackendMessage;
use crate::protocol::frame::encode_binary_frame;
use crate::types::{BackendId, ConnId, RequestId, StreamId};

/// Outcome of a forwarding attempt.
#[derive(Debug)]
pub enum ForwardOutcome {
    Success {
        ttfc: Duration,
        audio_duration: f64,
    },
    /// The connection was gone before `start` was sent: not the request's doing.
    SlotLost(ConnectionLoss),
    BackendCrashed,
    BackendHung,
    MalformedResponse(String),
    /// Backend accepted the connection but refused the start (contention).
    BackendBusy,
    BackendError(String),
    ClientGone,
    Cancelled,
}

/// Full result returned to the Dispatcher, carrying request data back for retries.
pub struct ForwardResult {
    pub backend_id: BackendId,
    pub conn_id: ConnId,
    pub request_id: RequestId,
    pub stream_id: StreamId,
    pub outcome: ForwardOutcome,
    pub channel: ClientChannel,
    pub text: String,
    pub speaker_id: u32,
    pub retries_remaining: u32,
    pub created_at: Instant,
    pub tried_backends: Vec<BackendId>,
}

impl ForwardResult {
    pub fn new(backend_id: BackendId, request: PendingRequest, outcome: ForwardOutcome) -> Self {
        Self {
            backend_id,
            conn_id: request.conn_id,
            request_id: request.request_id,
            stream_id: request.stream_id,
            outcome,
            channel: request.channel,
            text: request.text,
            speaker_id: request.speaker_id,
            retries_remaining: request.retries_remaining,
            created_at: request.created_at,
            tried_backends: request.tried_backends,
        }
    }

    /// The request exactly as it was dispatched.
    pub fn into_request(self) -> PendingRequest {
        PendingRequest {
            conn_id: self.conn_id,
            request_id: self.request_id,
            stream_id: self.stream_id,
            text: self.text,
            speaker_id: self.speaker_id,
            channel: self.channel,
            retries_remaining: self.retries_remaining,
            created_at: self.created_at,
            tried_backends: self.tried_backends,
        }
    }
}

/// Execute a single forwarding attempt using the warm `ws` connection passed in.
///
/// `cancel_rx` lets the dispatcher abort an in-flight stream on client request.
/// The dispatcher holds the sender until the attempt completes or it signals a
/// cancel, so a sender dropped without a send means the dispatcher itself is
/// gone. Nobody is left to act on a result, so that also ends the attempt as
/// `Cancelled` and frees the backend.
/// `drain_timeout` bounds the post-terminal read-to-EOF window.
/// `dispatch_tx` is used to fire `DispatchEvent::DrainStarted` immediately
/// before each drain so the dispatcher can flip backend state Busy → Draining.
#[allow(clippy::too_many_arguments)]
pub async fn run_forwarding(
    backend_id: BackendId,
    mut ws: BackendWs,
    request: PendingRequest,
    hang_timeout: Duration,
    drain_timeout: Duration,
    cancel_rx: oneshot::Receiver<()>,
    metrics: Arc<Metrics>,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
) -> ForwardResult {
    let outcome = do_forward(
        &mut ws,
        &request.stream_id,
        request.request_id,
        &request.text,
        request.speaker_id,
        &request.channel,
        hang_timeout,
        drain_timeout,
        cancel_rx,
        &metrics,
        backend_id,
        &dispatch_tx,
    )
    .await;

    // ws is dropped here — by this point either drain_close has consumed the
    // peer's FIN (passive-close path) or the peer never sent FIN (active-close
    // path: hang/cancel). Either way, the slot is consumed.
    drop(ws);

    ForwardResult::new(backend_id, request, outcome)
}

#[allow(clippy::too_many_arguments)]
async fn do_forward(
    ws: &mut BackendWs,
    stream_id: &StreamId,
    request_id: RequestId,
    text: &str,
    speaker_id: u32,
    channel: &ClientChannel,
    hang_timeout: Duration,
    drain_timeout: Duration,
    mut cancel_rx: oneshot::Receiver<()>,
    metrics: &Arc<Metrics>,
    backend_id: BackendId,
    dispatch_tx: &mpsc::Sender<DispatchEvent>,
) -> ForwardOutcome {
    let start_json = serde_json::json!({
        "type": "start",
        "text": text,
        "speaker_id": speaker_id,
    });
    let mut send = ws.send(Message::Text(start_json.to_string().into()));
    let sent = match poll_immediate(&mut send).await {
        // Failed on the first write: the connection was already dead.
        Some(Err(e)) => {
            return ForwardOutcome::SlotLost(ConnectionLoss::Closed(format!("send start: {e}")));
        }
        Some(Ok(())) => Ok(()),
        // Part of the frame is out, so a failure from here on is charged: a
        // `start` too big for every backend must run out of retries.
        None => send.await,
    };
    if let Err(e) = sent {
        tracing::warn!(stream = %stream_id, "send start failed: {e}");
        notify_drain_started(dispatch_tx, backend_id).await;
        drain_close(ws, drain_timeout).await;
        return ForwardOutcome::BackendCrashed;
    }

    let request_start = Instant::now();
    let mut first_chunk_time: Option<Instant> = None;

    loop {
        tokio::select! {
            biased;
            _ = &mut cancel_rx => {
                tracing::debug!(stream = %stream_id, "stream cancelled");
                // Best-effort: try to send WS Close, then short drain. Backend
                // doesn't support cancel, so we'll likely end as active closer.
                notify_drain_started(dispatch_tx, backend_id).await;
                active_close(ws, drain_timeout).await;
                return ForwardOutcome::Cancelled;
            }
            read = tokio::time::timeout(hang_timeout, ws.next()) => {
                match read {
                    Err(_elapsed) => {
                        tracing::warn!(stream = %stream_id, "hung — no data in {hang_timeout:?}");
                        // No drain — server is sleeping and won't FIN. Skip
                        // notify_drain_started: there is nothing to drain, so
                        // the slot transitions Busy → Disconnected directly.
                        return ForwardOutcome::BackendHung;
                    }
                    Ok(None) => {
                        tracing::warn!(stream = %stream_id, "connection closed without done");
                        // Peer already closed; drain is a no-op but cheap.
                        notify_drain_started(dispatch_tx, backend_id).await;
                        drain_close(ws, drain_timeout).await;
                        return ForwardOutcome::BackendCrashed;
                    }
                    Ok(Some(Err(e))) => {
                        tracing::warn!(stream = %stream_id, "ws error: {e}");
                        notify_drain_started(dispatch_tx, backend_id).await;
                        drain_close(ws, drain_timeout).await;
                        return ForwardOutcome::BackendCrashed;
                    }
                    Ok(Some(Ok(msg))) => match msg {
                        Message::Binary(data) => {
                            if first_chunk_time.is_none() {
                                first_chunk_time = Some(Instant::now());
                            }
                            // Cancel check first — non-blocking, no yield.
                            // Anything but Empty (a cancel, or the sender gone)
                            // completes the receiver, and polling it again in
                            // the select would panic: always return.
                            if !matches!(cancel_rx.try_recv(), Err(TryRecvError::Empty)) {
                                notify_drain_started(dispatch_tx, backend_id).await;
                                active_close(ws, drain_timeout).await;
                                return ForwardOutcome::Cancelled;
                            }
                            // Client-gone check.
                            if channel.is_closed() {
                                notify_drain_started(dispatch_tx, backend_id).await;
                                active_close(ws, drain_timeout).await;
                                return ForwardOutcome::ClientGone;
                            }
                            let chunk_start = Instant::now();
                            // None is unreachable: the client reader bounds the id.
                            if let Some(tagged) = encode_binary_frame(&stream_id.0, &data) {
                                // Non-blocking push; drop-oldest applied inside the buffer.
                                channel.push_chunk(stream_id, request_id, tagged);
                            }
                            metrics
                                .chunk_forward_seconds
                                .observe(chunk_start.elapsed().as_secs_f64());
                        }
                        Message::Text(text_data) => {
                            let backend_msg = BackendMessage::from_text(&text_data);
                            match backend_msg {
                                BackendMessage::Queued => {}
                                BackendMessage::Done { audio_duration } => {
                                    let ttfc = first_chunk_time
                                        .map(|t| t.duration_since(request_start))
                                        .unwrap_or_default();
                                    notify_drain_started(dispatch_tx, backend_id).await;
                                    drain_close(ws, drain_timeout).await;
                                    return ForwardOutcome::Success {
                                        ttfc,
                                        audio_duration,
                                    };
                                }
                                BackendMessage::Error { message } => {
                                    notify_drain_started(dispatch_tx, backend_id).await;
                                    drain_close(ws, drain_timeout).await;
                                    if message.to_lowercase().contains("busy") {
                                        return ForwardOutcome::BackendBusy;
                                    }
                                    return ForwardOutcome::BackendError(message);
                                }
                                BackendMessage::Unknown(raw) => {
                                    notify_drain_started(dispatch_tx, backend_id).await;
                                    drain_close(ws, drain_timeout).await;
                                    return ForwardOutcome::MalformedResponse(raw);
                                }
                            }
                        }
                        Message::Close(_) => {
                            notify_drain_started(dispatch_tx, backend_id).await;
                            drain_close(ws, drain_timeout).await;
                            return ForwardOutcome::BackendCrashed;
                        }
                        _ => {}
                    },
                }
            }
        }
    }
}

/// Best-effort active close: send WS Close frame (capped at 50ms), then drain.
/// Used on Cancel/ClientGone paths where we want to be polite even though the
/// server doesn't support cancellation and will likely keep producing frames,
/// and for a warm connection the dispatcher no longer wants.
pub async fn active_close(ws: &mut BackendWs, drain_timeout: Duration) {
    let _ = tokio::time::timeout(Duration::from_millis(50), ws.close(None)).await;
    drain_close(ws, drain_timeout).await;
}

/// Drain reads to EOF (or timeout) so the peer's FIN arrives before our drop
/// sends ours — making us the passive TCP closer.
pub async fn drain_close(ws: &mut BackendWs, deadline: Duration) {
    let _ = tokio::time::timeout(deadline, async {
        while ws.next().await.is_some() {}
    })
    .await;
}

/// Notify the dispatcher we're entering the post-terminal drain window so it
/// can flip backend state Busy → Draining. Use `send().await` (not `try_send`)
/// — back-pressuring the forward task briefly is preferable to letting the
/// gauge lie. The dispatcher channel is capped at 256; this send is at most
/// one per terminal outcome.
///
/// Call once per terminal path BEFORE `drain_close` / `active_close`. Do not
/// embed in `drain_close` itself — `active_close` calls `drain_close` and
/// double-firing would be a bug.
async fn notify_drain_started(
    dispatch_tx: &mpsc::Sender<DispatchEvent>,
    backend_id: BackendId,
) {
    let _ = dispatch_tx
        .send(DispatchEvent::DrainStarted { backend_id })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::request;
    use std::task::{Context, Wake, Waker};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    /// Run `text` against a backend that resets the connection after `delay`
    /// without reading; the attempt itself starts 50 ms after the handshake.
    async fn attempt_on_reset(text: String, delay: Duration) -> ForwardOutcome {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/v1/ws/speech", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            tokio::time::sleep(delay).await;
            // Dropping it now sends a reset. Deprecated because it blocks the
            // drop, which zero does not.
            #[allow(deprecated)]
            ws.get_ref().set_linger(Some(Duration::ZERO)).unwrap();
        });
        let (ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut request = request();
        request.text = text;
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        let (dispatch_tx, _dispatch_rx) = mpsc::channel(16);
        let metrics = Arc::new(Metrics::new().unwrap());
        let (hang, drain) = (Duration::from_secs(5), Duration::from_millis(1));
        let id = BackendId(0);
        run_forwarding(
            id,
            ws,
            request,
            hang,
            drain,
            cancel_rx,
            metrics,
            dispatch_tx,
        )
        .await
        .outcome
    }

    #[tokio::test]
    async fn only_a_connection_dead_before_start_is_a_lost_slot() {
        let dead = attempt_on_reset("hi".into(), Duration::ZERO).await;
        assert!(matches!(dead, ForwardOutcome::SlotLost(_)), "{dead:?}");

        // Reset while a `start` too big for the socket buffers is going out.
        let big = "x".repeat(16 << 20);
        let partial = attempt_on_reset(big, Duration::from_millis(150)).await;
        assert!(
            matches!(partial, ForwardOutcome::BackendCrashed),
            "{partial:?}"
        );
    }

    /// A waker that drops the cancel sender together with its last clone.
    struct SenderInWaker {
        _cancel_tx: oneshot::Sender<()>,
        woken: Arc<Notify>,
    }

    impl Wake for SenderInWaker {
        fn wake(self: Arc<Self>) {
            self.woken.notify_one();
        }
    }

    /// The sender goes away between the select's poll of the receiver and the
    /// check in the Binary arm. While the attempt waits for a chunk, the
    /// receiver, the socket and the hang timer each hold the waker above. The
    /// poll that finds the chunk replaces the receiver's clone first and lets
    /// go of the last one, and so of the sender, only after that.
    #[tokio::test]
    async fn dropped_cancel_sender_ends_the_attempt_without_panicking() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/v1/ws/speech", listener.local_addr().unwrap());
        let (ws, backend) = tokio::join!(tokio_tungstenite::connect_async(&url), async {
            let (tcp, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(tcp).await.unwrap()
        });
        let (ws, mut backend) = (ws.unwrap().0, backend);

        let metrics = Arc::new(Metrics::new().unwrap());
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let (dispatch_tx, _dispatch_rx) = mpsc::channel(16);
        let (hang, drain) = (Duration::from_secs(60), Duration::from_millis(1));
        let mut attempt = Box::pin(run_forwarding(
            BackendId(0),
            ws,
            request(),
            hang,
            drain,
            cancel_rx,
            metrics.clone(),
            dispatch_tx,
        ));
        assert!(poll_immediate(&mut attempt).await.is_none());
        let start = backend.next().await.unwrap().unwrap();
        assert!(start.is_text(), "the attempt is not waiting for a chunk");

        let woken = Arc::new(Notify::new());
        let waker = Waker::from(Arc::new(SenderInWaker {
            _cancel_tx: cancel_tx,
            woken: woken.clone(),
        }));
        let polled = attempt.as_mut().poll(&mut Context::from_waker(&waker));
        assert!(polled.is_pending());
        drop(waker);
        backend.send(Message::binary("chunk")).await.unwrap();
        woken.notified().await;

        let outcome = attempt.await.outcome;
        assert!(matches!(outcome, ForwardOutcome::Cancelled), "{outcome:?}");
        assert_eq!(metrics.chunk_forward_seconds.get_sample_count(), 0);
    }
}
