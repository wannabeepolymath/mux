use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

use crate::backend::BackendWs;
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
    pub active_count: Arc<AtomicUsize>,
    pub tried_backends: Vec<BackendId>,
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
    let stream_id = request.stream_id.clone();

    let outcome = do_forward(
        &mut ws,
        &stream_id,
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

    ForwardResult {
        backend_id,
        conn_id: request.conn_id,
        request_id: request.request_id,
        stream_id,
        outcome,
        channel: request.channel,
        text: request.text,
        speaker_id: request.speaker_id,
        retries_remaining: request.retries_remaining,
        created_at: request.created_at,
        active_count: request.active_count,
        tried_backends: request.tried_backends,
    }
}

#[allow(clippy::too_many_arguments)]
async fn do_forward(
    ws: &mut BackendWs,
    stream_id: &StreamId,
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
    // Liveness check: if the warm slot already has buffered data (pre-start
    // error from REFUSE chaos, server crashed during the gap, etc.), handle it
    // before sending start.
    if let Some(early) = check_warm_slot_liveness(ws).await {
        notify_drain_started(dispatch_tx, backend_id).await;
        drain_close(ws, drain_timeout).await;
        return early;
    }

    let start_json = serde_json::json!({
        "type": "start",
        "text": text,
        "speaker_id": speaker_id,
    });
    if let Err(e) = ws
        .send(Message::Text(start_json.to_string().into()))
        .await
    {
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
                                channel.push_chunk(stream_id, tagged);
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

/// Non-blocking poll of the warm slot before sending start.
/// Returns Some(outcome) if the connection is dead or has buffered data,
/// None if Pending (slot is alive — proceed with start).
async fn check_warm_slot_liveness(ws: &mut BackendWs) -> Option<ForwardOutcome> {
    use futures_util::future::poll_immediate;
    match poll_immediate(ws.next()).await {
        None => None, // Pending: alive
        Some(None) => Some(ForwardOutcome::BackendCrashed),
        Some(Some(Err(_))) => Some(ForwardOutcome::BackendCrashed),
        Some(Some(Ok(Message::Close(_)))) => Some(ForwardOutcome::BackendCrashed),
        Some(Some(Ok(Message::Text(t)))) => {
            let m = BackendMessage::from_text(&t);
            Some(match m {
                BackendMessage::Error { message } => {
                    if message.to_lowercase().contains("busy") {
                        ForwardOutcome::BackendBusy
                    } else {
                        ForwardOutcome::BackendError(message)
                    }
                }
                BackendMessage::Unknown(raw) => ForwardOutcome::MalformedResponse(raw),
                BackendMessage::Done { .. } => {
                    tracing::warn!(
                        "pre-start `done` on warm slot — likely a warm-pool drain bug \
                         (previous request's done frame leaked into this slot)"
                    );
                    ForwardOutcome::MalformedResponse(format!("pre-start done: {t}"))
                }
                BackendMessage::Queued => {
                    ForwardOutcome::MalformedResponse(format!("pre-start queued: {t}"))
                }
            })
        }
        Some(Some(Ok(_))) => Some(ForwardOutcome::MalformedResponse(
            "pre-start binary".to_string(),
        )),
    }
}

/// Best-effort active close: send WS Close frame (capped at 50ms), then drain.
/// Used on Cancel/ClientGone paths where we want to be polite even though the
/// server doesn't support cancellation and will likely keep producing frames.
async fn active_close(ws: &mut BackendWs, drain_timeout: Duration) {
    let _ = tokio::time::timeout(Duration::from_millis(50), ws.close(None)).await;
    drain_close(ws, drain_timeout).await;
}

/// Drain reads to EOF (or timeout) so the peer's FIN arrives before our drop
/// sends ours — making us the passive TCP closer.
async fn drain_close(ws: &mut BackendWs, deadline: Duration) {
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
    use crate::client::router::BinaryRouter;
    use tokio::net::TcpListener;

    /// Backend that sends small binary frames back to back until the peer goes.
    async fn flooding_backend() -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    let _start = ws.next().await;
                    while ws.feed(Message::binary(vec![1u8; 64])).await.is_ok() {}
                });
            }
        });
        addr
    }

    /// Drops the cancel sender from another thread while frames are arriving,
    /// so the drop lands between the select's poll of the receiver and the
    /// check in the Binary arm. Without the fix about half the rounds panic.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropped_cancel_sender_ends_the_attempt_without_panicking() {
        let url = format!("ws://{}/v1/ws/speech", flooding_backend().await);
        let metrics = Arc::new(Metrics::new().unwrap());
        let (dispatch_tx, mut dispatch_rx) = mpsc::channel(16);
        tokio::spawn(async move { while dispatch_rx.recv().await.is_some() {} });

        let mut panics = 0;
        for round in 0..12u64 {
            let (ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
            let request = PendingRequest {
                conn_id: ConnId::next(),
                request_id: RequestId::next(),
                stream_id: StreamId::from("s1"),
                text: "hello".into(),
                speaker_id: 0,
                channel: ClientChannel::new(BinaryRouter::new(4096), metrics.clone()),
                retries_remaining: 0,
                created_at: Instant::now(),
                active_count: Arc::new(AtomicUsize::new(1)),
                tried_backends: Vec::new(),
            };
            let (cancel_tx, cancel_rx) = oneshot::channel();
            let attempt = tokio::spawn(run_forwarding(
                BackendId(0),
                ws,
                request,
                Duration::from_secs(5),
                Duration::from_millis(1),
                cancel_rx,
                metrics.clone(),
                dispatch_tx.clone(),
            ));
            tokio::time::sleep(Duration::from_micros(1000 + round * 100)).await;
            drop(cancel_tx);
            match attempt.await {
                Ok(result) => assert!(matches!(result.outcome, ForwardOutcome::Cancelled)),
                Err(_) => panics += 1,
            }
        }
        assert_eq!(panics, 0, "forward task panicked");
    }
}
