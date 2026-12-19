use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

use crate::backend::{BackendWs, ConnectionLoss, clip};
use crate::client::router::ClientChannel;
use crate::dispatch::{DispatchEvent, PendingRequest};
use crate::metrics::Metrics;
use crate::protocol::backend::BackendMessage;
use crate::protocol::frame::encode_binary_frame;
use crate::types::{BackendId, ConnId, RequestId, StreamId};

/// Size of one sample of the audio, which is PCM int16, 24 kHz, mono.
const SAMPLE_BYTES: usize = 2;
const SAMPLE_RATE: f64 = 24_000.0;

/// Outcome of a forwarding attempt.
#[derive(Debug)]
pub enum ForwardOutcome {
    Success {
        ttfc: Duration,
        audio_duration: f64,
    },
    /// The backend cannot have begun the request: the connection was gone
    /// before all of `start` was written, that took longer than the hang
    /// timeout, or the first answer was an `error`.
    SlotLost(ConnectionLoss),
    BackendCrashed,
    BackendHung,
    MalformedResponse(String),
    /// An `error` after the backend had begun: after `queued`.
    BackendError(String),
    /// The dispatcher stopped the attempt, or had given it up and the backend did
    /// not end it in time. Says nothing about the backend.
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
/// `cancel_rx` tells since when nobody wants the audio any more. The backend
/// cannot be told, so the attempt goes on without forwarding anything until the
/// backend is done with it, and reports how that ended. If that takes until the
/// hang timeout after that moment, whatever audio still comes, it ends as
/// `Cancelled` and drops the connection. The dispatcher holds the sender until the
/// attempt completes. If it drops it before that, or is gone itself, the attempt
/// ends like that at once.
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
    cancel_rx: watch::Receiver<Option<tokio::time::Instant>>,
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
    // peer's FIN (passive-close path) or the peer never sent FIN (hung, or the
    // attempt was stopped). Either way, the slot is consumed.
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
    cancel_rx: watch::Receiver<Option<tokio::time::Instant>>,
    metrics: &Arc<Metrics>,
    backend_id: BackendId,
    dispatch_tx: &mpsc::Sender<DispatchEvent>,
) -> ForwardOutcome {
    let start_json = serde_json::json!({
        "type": "start",
        "text": text,
        "speaker_id": speaker_id,
    });
    let start = Message::Text(start_json.to_string().into());
    let mut stopped = pin!(stopped(cancel_rx.clone(), hang_timeout));
    // However much of it is out: no backend begins an incomplete message.
    let sent = tokio::select! {
        biased;
        _ = &mut stopped => return ForwardOutcome::Cancelled,
        sent = tokio::time::timeout(hang_timeout, ws.send(start)) => sent,
    };
    match sent {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            return ForwardOutcome::SlotLost(ConnectionLoss::Closed(format!("send start: {e}")));
        }
        Err(_) => {
            let error = format!("send start: not taken in {hang_timeout:?}");
            return ForwardOutcome::SlotLost(ConnectionLoss::Failed(error));
        }
    }

    let request_start = Instant::now();
    let mut first_chunk_time: Option<Instant> = None;
    let mut audio_bytes = 0;
    let mut queued = false;
    // Only audio moves it: a stuck worker's connection may still send Pings.
    let mut hung_at = tokio::time::Instant::now() + hang_timeout;

    loop {
        tokio::select! {
            biased;
            cut_off = &mut stopped => {
                // Both times may be up by now. The first one counts, and the hang
                // if the attempt was given up right after the last audio.
                if cut_off.is_some_and(|cut_off| hung_at <= cut_off) {
                    return ForwardOutcome::BackendHung;
                }
                return ForwardOutcome::Cancelled;
            }
            // Before the timer, so that audio that is already here still counts.
            // The condition keeps other frames from putting the timer off.
            read = ws.next(), if tokio::time::Instant::now() < hung_at => {
                match read {
                    None => {
                        tracing::warn!(stream = %stream_id, "connection closed without done");
                        // Peer already closed; drain is a no-op but cheap.
                        notify_drain_started(dispatch_tx, backend_id).await;
                        drain_close(ws, drain_timeout).await;
                        return ForwardOutcome::BackendCrashed;
                    }
                    Some(Err(e)) => {
                        tracing::warn!(stream = %stream_id, "ws error: {e}");
                        notify_drain_started(dispatch_tx, backend_id).await;
                        drain_close(ws, drain_timeout).await;
                        return ForwardOutcome::BackendCrashed;
                    }
                    Some(Ok(msg)) => match msg {
                        Message::Binary(data) => {
                            if data.is_empty() {
                                continue;
                            }
                            if !queued || data.len() % SAMPLE_BYTES != 0 {
                                notify_drain_started(dispatch_tx, backend_id).await;
                                drain_close(ws, drain_timeout).await;
                                let reason = if queued {
                                    format!("{} bytes are not whole samples", data.len())
                                } else {
                                    "binary frame before queued".into()
                                };
                                return ForwardOutcome::MalformedResponse(reason);
                            }
                            hung_at = tokio::time::Instant::now() + hang_timeout;
                            first_chunk_time.get_or_insert_with(Instant::now);
                            audio_bytes += data.len();
                            // Discarded, or stopped since the select looked.
                            if cancel_rx.borrow().is_some() || cancel_rx.has_changed().is_err() {
                                continue;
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
                                BackendMessage::Queued => queued = true,
                                BackendMessage::Done { audio_duration } => {
                                    notify_drain_started(dispatch_tx, backend_id).await;
                                    drain_close(ws, drain_timeout).await;
                                    let Some(first_chunk_time) = first_chunk_time else {
                                        let reason = "done without audio".into();
                                        return ForwardOutcome::MalformedResponse(reason);
                                    };
                                    let samples = (audio_bytes / SAMPLE_BYTES) as f64;
                                    return ForwardOutcome::Success {
                                        ttfc: first_chunk_time.duration_since(request_start),
                                        audio_duration: audio_duration
                                            .unwrap_or(samples / SAMPLE_RATE),
                                    };
                                }
                                BackendMessage::Error { message } => {
                                    notify_drain_started(dispatch_tx, backend_id).await;
                                    drain_close(ws, drain_timeout).await;
                                    let message = clip(&message).into();
                                    if queued {
                                        return ForwardOutcome::BackendError(message);
                                    }
                                    return ForwardOutcome::SlotLost(ConnectionLoss::Failed(message));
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
            _ = tokio::time::sleep_until(hung_at) => {
                tracing::warn!(stream = %stream_id, "hung — no audio in {hang_timeout:?}");
                // No drain — server is sleeping and won't FIN. Skip
                // notify_drain_started: there is nothing to drain, so
                // the slot transitions Busy → Disconnected directly.
                return ForwardOutcome::BackendHung;
            }
        }
    }
}

/// Wait until the attempt has to end: `limit` after the dispatcher gave it up,
/// however late that is noticed here, or as soon as it has dropped its end of the
/// cancel channel. Returns the time that was up, and none if the sender is gone.
async fn stopped(
    mut cancel_rx: watch::Receiver<Option<tokio::time::Instant>>,
    limit: Duration,
) -> Option<tokio::time::Instant> {
    let given_up = *cancel_rx.wait_for(Option::is_some).await.ok()?;
    let cut_off = given_up? + limit;
    // Nothing is sent after that: this ends early only if the sender is gone.
    let _ = tokio::time::timeout_at(cut_off, cancel_rx.changed()).await;
    cancel_rx.has_changed().is_ok().then_some(cut_off)
}

/// Best-effort active close: send WS Close frame (capped at 50ms), then drain.
/// Used for a warm connection the dispatcher no longer wants.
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
/// Call once per terminal path BEFORE `drain_close`. Not embedded there: a
/// connection without a request is drained as well.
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
    use crate::backend::connection::MAX_DETAIL_BYTES;
    use crate::test_support::{WAIT, request, routed_request, waiting_audio};
    use bytes::Bytes;
    use futures_util::future::poll_immediate;
    use std::os::fd::AsFd;
    use std::task::{Context, Wake, Waker};
    use tokio::io::AsyncReadExt;
    use tokio::net::{TcpListener, TcpSocket, TcpStream};
    use tokio::sync::Notify;
    use tokio::task::{consume_budget, yield_now};
    use tokio::time::advance;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    type BackendEnd = WebSocketStream<TcpStream>;

    /// A connection and the backend's end of it. The kernel holds little of
    /// what is written: the buffers have a fixed size, far below a megabyte.
    async fn connection() -> (BackendWs, BackendEnd) {
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(1 << 14).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1).unwrap();
        let addr = listener.local_addr().unwrap();
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_send_buffer_size(1 << 14).unwrap();
        let tcp = MaybeTlsStream::Plain(socket.connect(addr).await.unwrap());
        let url = format!("ws://{addr}/v1/ws/speech");
        let (ws, backend) = tokio::join!(tokio_tungstenite::client_async(&url, tcp), async {
            let (tcp, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(tcp).await.unwrap()
        });
        (ws.unwrap().0, backend)
    }

    fn reset(backend: BackendEnd) {
        backend.get_ref().set_zero_linger().unwrap();
    }

    async fn attempt(ws: BackendWs, text: &str) -> ForwardOutcome {
        let mut request = request();
        request.text = text.into();
        let (_cancel_tx, cancel_rx) = watch::channel(None);
        let (dispatch_tx, _dispatch_rx) = mpsc::channel(16);
        let metrics = Arc::new(Metrics::new().unwrap());
        let (hang, drain) = (Duration::from_secs(60), Duration::from_millis(1));
        let id = BackendId(0);
        let run = run_forwarding(
            id,
            ws,
            request,
            hang,
            drain,
            cancel_rx,
            metrics,
            dispatch_tx,
        );
        let result = tokio::time::timeout(WAIT, run).await;
        result.expect("attempt stuck").outcome
    }

    const HANG: Duration = Duration::from_secs(5);
    const STEP: Duration = Duration::from_secs(1);

    /// An attempt on a paused clock, and what the test controls and sees of it.
    struct Paused {
        cancel_tx: Option<watch::Sender<Option<tokio::time::Instant>>>,
        metrics: Arc<Metrics>,
    }

    impl Paused {
        /// Start an attempt with the hang timeout `HANG`. It yields the result
        /// and the time the attempt took. As long as it runs the runtime is
        /// never idle, so the clock moves only when the test advances it.
        fn run(
            ws: BackendWs,
            text: &str,
        ) -> (
            Self,
            impl Future<Output = (ForwardResult, Duration)> + use<>,
        ) {
            let mut request = request();
            request.text = text.into();
            request.retries_remaining = 3;
            let (cancel_tx, cancel_rx) = watch::channel(None);
            let metrics = Arc::new(Metrics::new().unwrap());
            let test = Self {
                cancel_tx: Some(cancel_tx),
                metrics: metrics.clone(),
            };
            let attempt = async move {
                let (dispatch_tx, _dispatch_rx) = mpsc::channel(16);
                let drain = Duration::from_millis(1);
                let id = BackendId(0);
                let started = tokio::time::Instant::now();
                let mut run = pin!(run_forwarding(
                    id,
                    ws,
                    request,
                    HANG,
                    drain,
                    cancel_rx,
                    metrics,
                    dispatch_tx,
                ));
                let mut result = None;
                busy_until(async || {
                    result = poll_immediate(&mut run).await;
                    result.is_some()
                })
                .await;
                (result.unwrap(), started.elapsed())
            };
            (test, attempt)
        }

        /// Give the attempt up now, as the dispatcher does.
        fn give_up(&self) {
            let now = Some(tokio::time::Instant::now());
            self.cancel_tx.as_ref().unwrap().send(now).unwrap();
        }

        /// Wait until the attempt has forwarded `n` chunks.
        async fn forwarded(&self, n: u64) {
            let count = || self.metrics.chunk_forward_seconds.get_sample_count();
            busy_until(async || count() >= n).await;
        }
    }

    /// Wait without letting the runtime go idle. `WAIT` is real time here: the
    /// paused clock would never end a test that is stuck.
    async fn busy_until(mut reached: impl AsyncFnMut() -> bool) {
        let since = Instant::now();
        while !reached().await {
            assert!(since.elapsed() < WAIT, "stuck");
            yield_now().await;
        }
    }

    fn queued() -> Message {
        Message::text(r#"{"type":"queued","queue_depth":0}"#)
    }

    fn audio() -> Message {
        Message::binary("sample")
    }

    fn done() -> Message {
        Message::text(r#"{"type":"done","audio_duration":1.0}"#)
    }

    fn ping() -> Message {
        Message::Ping("keepalive".into())
    }

    /// Answer the `start` with `queued`, and return once the attempt has read that
    /// and waits for more. It runs all the while, or a paused clock could move.
    async fn begin(backend: &mut BackendEnd, attempt: impl Future) {
        let answer = async {
            assert!(backend.next().await.unwrap().unwrap().is_text());
            backend.send(queued()).await.unwrap();
            backend.send(ping()).await.unwrap();
            assert!(backend.next().await.unwrap().unwrap().is_pong());
        };
        tokio::select! {
            _ = attempt => panic!("ended before any audio"),
            _ = answer => {}
        }
    }

    #[tokio::test(start_paused = true)]
    async fn backend_that_sends_anything_but_audio_is_hung() {
        for (label, chunks, frame) in [
            ("pings", 0, ping()),
            ("pongs", 0, Message::Pong("keepalive".into())),
            ("queued again", 0, queued()),
            ("empty chunks", 0, Message::binary("")),
            ("pings after audio", 1, ping()),
        ] {
            let (ws, mut backend) = connection().await;
            let (test, attempt) = Paused::run(ws, "hi");
            let ((result, took), ()) = tokio::join!(attempt, async {
                assert!(backend.next().await.unwrap().unwrap().is_text());
                backend.send(queued()).await.unwrap();
                for _ in 0..chunks {
                    backend.send(audio()).await.unwrap();
                }
                test.forwarded(chunks).await;
                for _ in 0..3 * HANG.as_secs() {
                    advance(STEP).await;
                    if backend.send(frame.clone()).await.is_err() {
                        break;
                    }
                }
                drop(backend);
            });
            let outcome = result.outcome;
            assert!(
                matches!(outcome, ForwardOutcome::BackendHung),
                "{label}: {outcome:?}"
            );
            assert!(took >= HANG && took <= HANG + STEP, "{label}: {took:?}");
        }
    }

    /// The attempt does not get to run until the time is up, and then finds
    /// these frames. Audio still counts, but no number of others puts it off.
    #[tokio::test(start_paused = true)]
    async fn frames_waiting_at_the_hang_timeout_count_only_if_they_are_audio() {
        for (label, frames, hung) in [
            ("pings", vec![ping(); 50], true),
            ("audio", vec![audio()], false),
        ] {
            let (ws, mut backend) = connection().await;
            let MaybeTlsStream::Plain(tcp) = ws.get_ref() else {
                unreachable!("not a plain connection");
            };
            let arrived = std::net::TcpStream::from(tcp.as_fd().try_clone_to_owned().unwrap());
            let (_test, attempt) = Paused::run(ws, "hi");
            let mut attempt = pin!(attempt);
            assert!(poll_immediate(&mut attempt).await.is_none());
            begin(&mut backend, &mut attempt).await;

            let last = done();
            // Every frame has a header of 2 bytes.
            let bytes = frames.iter().chain([&last]).map(|f| 2 + f.len()).sum();
            for frame in frames {
                backend.feed(frame).await.unwrap();
            }
            backend.send(last).await.unwrap();
            let mut buf = vec![0; bytes];
            busy_until(async || arrived.peek(&mut buf).is_ok_and(|n| n == bytes)).await;
            advance(HANG).await;
            drop(arrived); // or the backend would not see the end

            let ((result, _), ()) = tokio::join!(attempt, async {
                let _ = backend.close(None).await;
                while let Some(Ok(_)) = backend.next().await {}
                drop(backend);
            });
            let outcome = result.outcome;
            let as_expected = match outcome {
                ForwardOutcome::BackendHung => hung,
                ForwardOutcome::Success { .. } => !hung,
                _ => false,
            };
            assert!(as_expected, "{label}: {outcome:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_but_steady_audio_is_never_hung() {
        let (ws, mut backend) = connection().await;
        let (test, attempt) = Paused::run(ws, "hi");
        let ((result, took), ()) = tokio::join!(attempt, async {
            assert!(backend.next().await.unwrap().unwrap().is_text());
            backend.send(queued()).await.unwrap();
            for n in 1..=10 {
                advance(HANG / 2).await;
                backend.send(ping()).await.unwrap();
                assert!(backend.next().await.unwrap().unwrap().is_pong());
                advance(HANG / 2 - Duration::from_millis(1)).await;
                backend.send(audio()).await.unwrap();
                test.forwarded(n).await;
            }
            backend.send(done()).await.unwrap();
            backend.close(None).await.unwrap();
            while let Some(Ok(_)) = backend.next().await {}
            drop(backend);
        });
        let outcome = result.outcome;
        assert!(
            matches!(outcome, ForwardOutcome::Success { .. }),
            "{outcome:?}"
        );
        assert!(took > 9 * HANG);
    }

    /// The handshake is all this backend ever reads.
    #[tokio::test(start_paused = true)]
    async fn start_that_nobody_reads_is_given_up_after_the_hang_timeout() {
        let (ws, backend) = connection().await;
        let (_test, attempt) = Paused::run(ws, &"x".repeat(8 << 20));
        let ((result, took), ()) = tokio::join!(attempt, async {
            assert_eq!(backend.get_ref().peek(&mut [0]).await.unwrap(), 1);
            for _ in 0..3 * HANG.as_secs() {
                advance(STEP).await;
            }
            reset(backend);
        });
        assert!(took >= HANG && took <= HANG + STEP, "{took:?}");
        let ForwardOutcome::SlotLost(ConnectionLoss::Failed(e)) = &result.outcome else {
            panic!("{:?}", result.outcome);
        };
        assert!(e.starts_with("send start: "), "{e}");
        let request = result.into_request();
        assert_eq!(request.retries_remaining, 3);
        assert!(request.tried_backends.is_empty());
    }

    /// The backend takes most of the hang timeout to read the `start`, and then
    /// most of another to send the first chunk.
    #[tokio::test(start_paused = true)]
    async fn start_that_is_read_slowly_is_delivered() {
        const PART: usize = 1 << 14;
        let text = "x".repeat(64 * PART);
        let start = serde_json::json!({"type": "start", "text": text, "speaker_id": 0});
        // With the frame's header: 2 bytes, a 64-bit length and the mask.
        let mut left = 2 + 8 + 4 + start.to_string().len();
        let parts = left.div_ceil(PART) as u32;
        let (ws, mut backend) = connection().await;
        let (test, attempt) = Paused::run(ws, &text);
        let ((result, took), ()) = tokio::join!(attempt, async {
            while left > 0 {
                advance(HANG * 3 / 4 / parts).await;
                let mut part = vec![0; left.min(PART)];
                left -= backend.get_mut().read_exact(&mut part).await.unwrap();
            }
            backend.send(queued()).await.unwrap();
            advance(HANG * 3 / 4).await;
            backend.send(audio()).await.unwrap();
            test.forwarded(1).await;
            backend.send(done()).await.unwrap();
            drop(backend);
        });
        let outcome = result.outcome;
        assert!(
            matches!(outcome, ForwardOutcome::Success { .. }),
            "{outcome:?}"
        );
        assert!(took > HANG * 5 / 4);
    }

    /// When something happens to the attempt.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum When {
        WritingStart,
        BeforeAudio,
        MidStream,
    }

    /// An attempt that is at this point, and the backend's end of it.
    async fn attempt_at(
        when: When,
    ) -> (
        Paused,
        BackendEnd,
        impl Future<Output = (ForwardResult, Duration)>,
    ) {
        let (ws, mut backend) = connection().await;
        let size = if when == When::WritingStart {
            8 << 20
        } else {
            2
        };
        let (test, attempt) = Paused::run(ws, &"x".repeat(size));
        let mut attempt = Box::pin(attempt);
        let reached = async {
            if when == When::WritingStart {
                assert_eq!(backend.get_ref().peek(&mut [0]).await.unwrap(), 1);
                return;
            }
            assert!(backend.next().await.unwrap().unwrap().is_text());
            backend.send(queued()).await.unwrap();
            if when == When::MidStream {
                backend.send(audio()).await.unwrap();
                test.forwarded(1).await;
            }
        };
        tokio::select! {
            _ = &mut attempt => panic!("ended before {when:?}"),
            _ = reached => {}
        }
        (test, backend, attempt)
    }

    const POINTS: [When; 3] = [When::WritingStart, When::BeforeAudio, When::MidStream];

    #[tokio::test(start_paused = true)]
    async fn discarded_attempt_reads_on_unseen_and_reports_how_the_backend_ended() {
        for when in POINTS {
            let (test, mut backend, attempt) = attempt_at(when).await;
            test.give_up();
            let ((result, took), ()) = tokio::join!(attempt, async {
                if when == When::WritingStart {
                    assert!(backend.next().await.unwrap().unwrap().is_text());
                    backend.send(queued()).await.unwrap();
                }
                for _ in 0..3 {
                    advance(HANG / 4).await;
                    backend.send(audio()).await.unwrap();
                    // The Pong is all that comes back, and no Close.
                    backend.send(ping()).await.unwrap();
                    let answer = backend.next().await.unwrap().unwrap();
                    assert!(answer.is_pong(), "{when:?}: {answer:?}");
                }
                backend.send(done()).await.unwrap();
                backend.close(None).await.unwrap();
                while let Some(Ok(_)) = backend.next().await {}
                drop(backend);
            });
            let outcome = result.outcome;
            assert!(
                matches!(outcome, ForwardOutcome::Success { .. }),
                "{when:?}: {outcome:?}"
            );
            assert_eq!(took, HANG * 3 / 4, "{when:?}");
            let forwarded = test.metrics.chunk_forward_seconds.get_sample_count();
            assert_eq!(forwarded, u64::from(when == When::MidStream), "{when:?}");
        }
    }

    /// The backend sends audio for three times as long as it may. The time runs
    /// from the moment the attempt was given up, also if that was before the
    /// `start` was written, or if the attempt gets to run only later.
    #[tokio::test(start_paused = true)]
    async fn discarded_attempt_is_stopped_after_the_hang_timeout_whatever_audio_comes() {
        for (when, late) in POINTS.into_iter().flat_map(|w| [(w, false), (w, true)]) {
            let (test, mut backend, mut attempt) = attempt_at(when).await;
            advance(STEP).await;
            test.give_up();
            if late {
                advance(HANG / 4).await;
            }
            assert!(poll_immediate(&mut attempt).await.is_none());
            let ((result, took), ()) = tokio::join!(attempt, async {
                for n in 0..12 {
                    advance(HANG / 4).await;
                    if n == 0 && when == When::WritingStart {
                        assert!(backend.next().await.unwrap().unwrap().is_text());
                        backend.send(queued()).await.unwrap();
                    }
                    // The Pong tells that the attempt has read the audio.
                    let _ = backend.send(audio()).await;
                    let _ = backend.send(ping()).await;
                    if !matches!(backend.next().await, Some(Ok(msg)) if msg.is_pong()) {
                        break;
                    }
                }
                drop(backend);
            });
            let outcome = result.outcome;
            assert!(
                matches!(outcome, ForwardOutcome::Cancelled),
                "{when:?}, late={late}: {outcome:?} after {took:?}"
            );
            assert_eq!(took, STEP + HANG, "{when:?}, late={late}");
        }
    }

    /// The hang timeout runs from the last audio, or the `start`, and so is up
    /// first, or at the same time if the attempt was given up right then.
    #[tokio::test(start_paused = true)]
    async fn backend_that_is_silent_since_before_the_attempt_was_given_up_is_hung() {
        for when in [When::BeforeAudio, When::MidStream] {
            for silent_for in [Duration::ZERO, STEP] {
                let label = format!("{when:?}, silent for {silent_for:?}");
                let (test, backend, mut attempt) = attempt_at(when).await;
                advance(silent_for).await;
                test.give_up();
                assert!(poll_immediate(&mut attempt).await.is_none());
                let ((result, took), ()) = tokio::join!(attempt, async {
                    for _ in 0..4 * HANG.as_secs() {
                        advance(STEP / 2).await;
                    }
                });
                drop(backend);
                let outcome = result.outcome;
                assert!(
                    matches!(outcome, ForwardOutcome::BackendHung),
                    "{label}: {outcome:?}"
                );
                assert!(took >= HANG && took < HANG + STEP, "{label}: {took:?}");
            }
        }
    }

    /// The attempt was given up a second after the last audio, and gets to run
    /// again only when the time for both is up. The one that was up first counts.
    #[tokio::test(start_paused = true)]
    async fn attempt_that_runs_late_is_hung_only_if_the_backend_was_silent_for_too_long() {
        for audio_until_the_end in [true, false] {
            let (test, mut backend, mut attempt) = attempt_at(When::MidStream).await;
            advance(STEP).await;
            test.give_up();
            assert!(poll_immediate(&mut attempt).await.is_none());
            advance(HANG - 2 * STEP).await;
            if audio_until_the_end {
                backend.send(audio()).await.unwrap();
            }
            // The Pong tells that the attempt has read the audio.
            backend.send(ping()).await.unwrap();
            tokio::select! {
                _ = &mut attempt => panic!("ended too early"),
                pong = backend.next() => assert!(pong.unwrap().unwrap().is_pong()),
            }
            advance(2 * HANG).await;
            let outcome = attempt.await.0.outcome;
            let as_expected = match outcome {
                ForwardOutcome::Cancelled => audio_until_the_end,
                ForwardOutcome::BackendHung => !audio_until_the_end,
                _ => false,
            };
            assert!(as_expected, "{audio_until_the_end}: {outcome:?}");
        }
    }

    /// Also if it gets to run only when every other time is up.
    #[tokio::test(start_paused = true)]
    async fn stopped_attempt_ends_at_once() {
        let cases = POINTS.into_iter().flat_map(|w| [(w, false), (w, true)]);
        for ((when, discarding), late) in cases.flat_map(|c| [(c, Duration::ZERO), (c, 2 * HANG)]) {
            let (mut test, _backend, attempt) = attempt_at(when).await;
            if discarding {
                test.give_up();
            }
            drop(test.cancel_tx.take());
            advance(late).await;
            let (result, took) = attempt.await;
            let label = format!("{when:?}, discarding={discarding}, late={late:?}");
            let outcome = result.outcome;
            assert!(
                matches!(outcome, ForwardOutcome::Cancelled),
                "{label}: {outcome:?}"
            );
            assert_eq!(took, late, "{label}");
        }
    }

    /// Whether the first poll of the write fails, writes nothing or writes a
    /// part says nothing about the request: without its `start` complete, no
    /// backend has begun it.
    #[tokio::test]
    async fn start_that_cannot_be_written_is_a_lost_slot_whatever_the_first_poll_did() {
        // The reset has arrived: the first poll fails, or, with the task's
        // budget used up, does nothing.
        for budget_left in [true, false] {
            let (ws, backend) = connection().await;
            reset(backend);
            let MaybeTlsStream::Plain(tcp) = ws.get_ref() else {
                unreachable!("not a plain connection");
            };
            while tcp.peek(&mut [0]).await.is_ok() {}
            if !budget_left {
                while poll_immediate(pin!(consume_budget())).await.is_some() {}
            }
            let dead = attempt(ws, "hi").await;
            assert!(
                matches!(dead, ForwardOutcome::SlotLost(_)),
                "budget_left={budget_left}: {dead:?}"
            );
        }

        // Part of the `start` has arrived, and the rest does not fit.
        let (ws, backend) = connection().await;
        let big = "x".repeat(8 << 20);
        let (partial, ()) = tokio::join!(attempt(ws, &big), async {
            assert_eq!(backend.get_ref().peek(&mut [0]).await.unwrap(), 1);
            reset(backend);
        });
        assert!(
            matches!(partial, ForwardOutcome::SlotLost(_)),
            "{partial:?}"
        );
    }

    #[tokio::test]
    async fn connection_lost_after_a_complete_start_is_a_crash() {
        for size in [2, 1 << 20] {
            let (ws, mut backend) = connection().await;
            let text = "x".repeat(size);
            let (outcome, ()) = tokio::join!(attempt(ws, &text), async {
                let start = backend.next().await.unwrap().unwrap();
                assert!(start.is_text());
                reset(backend);
            });
            assert!(
                matches!(outcome, ForwardOutcome::BackendCrashed),
                "{size} bytes: {outcome:?}"
            );
        }
    }

    /// How an attempt ends that the backend answers with these frames.
    async fn answered(frames: Vec<Message>) -> ForwardOutcome {
        let (ws, mut backend) = connection().await;
        let (outcome, ()) = tokio::join!(attempt(ws, "hi"), async {
            backend.next().await.unwrap().unwrap();
            for frame in frames {
                backend.send(frame).await.unwrap();
            }
        });
        outcome
    }

    fn error(message: &str) -> Message {
        let error = serde_json::json!({"type": "error", "message": message});
        Message::text(error.to_string())
    }

    /// Where the `error` comes decides, not what it says.
    #[tokio::test]
    async fn error_is_a_refusal_only_as_the_first_answer() {
        for text in [
            "Worker busy — one request at a time",
            "Worker unavailable (restarting)",
        ] {
            for before in [vec![], vec![Message::Ping("keepalive".into())]] {
                let outcome = answered([before, vec![error(text)]].concat()).await;
                let refused = matches!(
                    &outcome,
                    ForwardOutcome::SlotLost(ConnectionLoss::Failed(e)) if e == text
                );
                assert!(refused, "{outcome:?}");
            }
            for before in [vec![queued()], vec![queued(), audio()]] {
                let outcome = answered([before, vec![error(text)]].concat()).await;
                let failed = matches!(&outcome, ForwardOutcome::BackendError(e) if e == text);
                assert!(failed, "{outcome:?}");
            }
        }
    }

    #[tokio::test]
    async fn backend_text_is_kept_only_up_to_the_limit() {
        let huge = "é".repeat(2 << 20);
        for frames in [
            vec![Message::text(huge.clone())],
            vec![error(&huge)],
            vec![queued(), error(&huge)],
        ] {
            match answered(frames).await {
                ForwardOutcome::MalformedResponse(s)
                | ForwardOutcome::BackendError(s)
                | ForwardOutcome::SlotLost(ConnectionLoss::Failed(s)) => {
                    assert!(s.starts_with("éé"));
                    assert!(s.len() <= MAX_DETAIL_BYTES, "{}", s.len());
                }
                outcome => panic!("{outcome:?}"),
            }
        }
    }

    /// A waker that drops the cancel sender together with its last clone.
    struct SenderInWaker {
        _cancel_tx: watch::Sender<Option<tokio::time::Instant>>,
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
        let (cancel_tx, cancel_rx) = watch::channel(None);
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
        begin(&mut backend, &mut attempt).await;

        let woken = Arc::new(Notify::new());
        let waker = Waker::from(Arc::new(SenderInWaker {
            _cancel_tx: cancel_tx,
            woken: woken.clone(),
        }));
        let polled = attempt.as_mut().poll(&mut Context::from_waker(&waker));
        assert!(polled.is_pending());
        drop(waker);
        backend.send(audio()).await.unwrap();
        woken.notified().await;

        let outcome = attempt.await.outcome;
        assert!(matches!(outcome, ForwardOutcome::Cancelled), "{outcome:?}");
        assert_eq!(metrics.chunk_forward_seconds.get_sample_count(), 0);
    }

    /// How an attempt ends that the backend answers with these frames, and the
    /// audio that its client gets.
    async fn judged(frames: Vec<Message>, discarded: bool) -> (ForwardOutcome, Vec<Bytes>) {
        let (ws, mut backend) = connection().await;
        let (request, router) = routed_request();
        let (_cancel_tx, cancel_rx) = watch::channel(discarded.then(tokio::time::Instant::now));
        let (dispatch_tx, _dispatch_rx) = mpsc::channel(16);
        let metrics = Arc::new(Metrics::new().unwrap());
        let (hang, drain) = (Duration::from_secs(60), Duration::from_millis(1));
        let id = BackendId(0);
        let run = run_forwarding(
            id,
            ws,
            request,
            hang,
            drain,
            cancel_rx,
            metrics,
            dispatch_tx,
        );
        let (result, ()) = tokio::join!(tokio::time::timeout(WAIT, run), async {
            backend.next().await.unwrap().unwrap();
            for frame in frames {
                // Fails if the attempt has already ended.
                let _ = backend.send(frame).await;
            }
            drop(backend);
        });
        let outcome = result.expect("attempt stuck").outcome;
        (outcome, waiting_audio(&router))
    }

    /// As many bytes as the mock sends at once.
    fn chunk() -> Message {
        Message::binary(vec![1; 76_800])
    }

    /// The `done` that the mock sends after two chunks.
    fn mock_done() -> Message {
        Message::text(
            r#"{"type":"done","audio_duration":3.2,"total_time":2.5,"rtf":1.28,"total_bytes":153600}"#,
        )
    }

    #[tokio::test]
    async fn answer_that_breaks_the_protocol_is_malformed_and_not_forwarded() {
        let garbage = |n| Message::binary(vec![7; n]);
        let empty = || Message::binary("");
        for (label, frames, forwarded) in [
            ("the mock's binary_instead", vec![garbage(64)], 0),
            ("the mock's partial", vec![queued(), garbage(13)], 0),
            ("half a sample", vec![queued(), chunk(), garbage(13)], 1),
            (
                "audio, then queued",
                vec![chunk(), queued(), mock_done()],
                0,
            ),
            ("done only", vec![mock_done()], 0),
            ("done without audio", vec![queued(), mock_done()], 0),
            ("no audio in it", vec![queued(), empty(), mock_done()], 0),
        ] {
            for discarded in [false, true] {
                let (outcome, heard) = judged(frames.clone(), discarded).await;
                assert!(
                    matches!(outcome, ForwardOutcome::MalformedResponse(_)),
                    "{label}, discarded={discarded}: {outcome:?}"
                );
                let forwarded = if discarded { 0 } else { forwarded };
                assert_eq!(heard.len(), forwarded, "{label}, discarded={discarded}");
            }
        }
    }

    #[tokio::test]
    async fn answer_of_the_mock_is_forwarded_as_it_came() {
        let empty = || Message::binary("");
        for (label, frames) in [
            ("normal", vec![queued(), chunk(), chunk(), mock_done()]),
            (
                "with empty frames",
                vec![
                    empty(),
                    queued(),
                    empty(),
                    chunk(),
                    empty(),
                    chunk(),
                    mock_done(),
                ],
            ),
        ] {
            for discarded in [false, true] {
                let (outcome, heard) = judged(frames.clone(), discarded).await;
                let ForwardOutcome::Success {
                    ttfc,
                    audio_duration,
                } = outcome
                else {
                    panic!("{label}, discarded={discarded}: {outcome:?}");
                };
                assert!(!ttfc.is_zero());
                assert_eq!(audio_duration, 3.2);
                let chunks = if discarded { 0 } else { 2 };
                // Not `assert_eq`, which would print the audio.
                assert!(heard == vec![chunk().into_data(); chunks], "{label}");
            }
        }
    }

    #[tokio::test]
    async fn done_after_audio_succeeds_whatever_its_other_fields_are() {
        // Two chunks are 3.2 s of audio.
        for (fields, expected) in [
            (r#""audio_duration":5.25"#, 5.25),
            (r#""audio_duration":4"#, 4.0),
            (r#""audio_duration":0"#, 0.0),
            (r#""audio_duration":null"#, 3.2),
            (r#""audio_duration":"5.25""#, 3.2),
            (r#""audio_duration":-1"#, 3.2),
            (r#""audio_duration":1e999"#, 3.2),
            (r#""audio_duration":{}"#, 3.2),
            (r#""total_bytes":153600"#, 3.2),
            (r#""message":5"#, 3.2),
        ] {
            let done = Message::text(format!(r#"{{"type":"done",{fields}}}"#));
            let frames = vec![queued(), chunk(), chunk(), done];
            let (outcome, heard) = judged(frames, false).await;
            let ForwardOutcome::Success { audio_duration, .. } = outcome else {
                panic!("{fields}: {outcome:?}");
            };
            assert_eq!(audio_duration, expected, "{fields}");
            assert_eq!(heard.len(), 2, "{fields}");
        }
    }
}
