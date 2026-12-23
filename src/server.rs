use std::future::poll_fn;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::time::{Instant, timeout_at};
use tokio_tungstenite::accept_async_with_config;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::client;
use crate::config::Config;
use crate::dispatch::DispatchEvent;
use crate::metrics::Metrics;
use crate::shutdown::ShutdownPhase;

/// Largest message a client may send. Text for speech is far smaller, and a
/// `start` of this size still fits what may wait to be written to a backend.
const MAX_MESSAGE: usize = 1 << 20;

/// Limit on what one client socket may have waiting to be written. By default
/// there is none, and every Ping of a client that does not read adds a Pong.
/// Room for the largest frame that a backend may send, 16 MiB, with its tag.
const MAX_WRITE_BUFFER: usize = 17 << 20;

/// Send buffer of a client socket. Without a fixed size Linux grows it to
/// several MiB, and a socket that was full is reported writable only when a
/// third of that is free: longer than a slow client may take for one write.
/// Linux caps this at `net.core.wmem_max` and doubles it for its own overhead,
/// so the buffer has at most 512 KiB.
const SEND_BUFFER: u32 = 256 << 10;

/// How long a client may take from the TCP accept to the end of the WebSocket
/// handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Pause after a failed accept. Most causes, such as a lack of file
/// descriptors, are still there at once, and the failure repeats.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
        .max_write_buffer_size(MAX_WRITE_BUFFER)
}

/// Counts events that may come at any rate, and lets one log line per second
/// speak for them.
#[derive(Default)]
struct LogLimit {
    logged: Option<Instant>,
    events: u64,
}

impl LogLimit {
    /// Count an event. If a line is due, returns how many it stands for.
    fn count(&mut self) -> Option<u64> {
        self.events += 1;
        if (self.logged).is_some_and(|at| at.elapsed() < Duration::from_secs(1)) {
            return None;
        }
        self.logged = Some(Instant::now());
        Some(std::mem::take(&mut self.events))
    }
}

/// Listen for clients, as `TcpListener::bind` does, on a socket that passes
/// `SEND_BUFFER` on to those it accepts.
pub fn bind(addr: SocketAddr) -> std::io::Result<TcpListener> {
    let socket = match addr {
        SocketAddr::V4(_) => TcpSocket::new_v4()?,
        SocketAddr::V6(_) => TcpSocket::new_v6()?,
    };
    socket.set_reuseaddr(true)?;
    socket.set_send_buffer_size(SEND_BUFFER)?;
    socket.bind(addr)?;
    socket.listen(128)
}

/// Accept client WebSocket connections and spawn a handler for each. Every
/// connection holds a receiver of `finish_tx` until it has ended. The accept loop
/// has none, or the shutdown would count it as a client.
pub async fn run_server(
    listener: TcpListener,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
    config: Arc<Config>,
    metrics: Arc<Metrics>,
    mut phase_rx: watch::Receiver<ShutdownPhase>,
    finish_tx: watch::Sender<()>,
) {
    // Not the configured address: with port 0 the system chose one.
    let addr = listener.local_addr().unwrap_or(config.listen_addr);
    tracing::info!("WebSocket server listening on {addr}");

    let slots = Arc::new(Semaphore::new(config.max_connections));
    let (mut refusals, mut failures) = (LogLimit::default(), LogLimit::default());

    loop {
        tokio::select! {
            accept = listener.accept() => {
                let (tcp_stream, addr) = match accept {
                    Ok(conn) => conn,
                    Err(e) => {
                        if let Some(errors) = failures.count() {
                            tracing::error!(errors, "tcp accept error: {e}");
                        }
                        tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                        continue;
                    }
                };
                let handshake_end = Instant::now() + HANDSHAKE_TIMEOUT;
                // Held until the connection ends, from before its handshake.
                let Ok(slot) = slots.clone().try_acquire_owned() else {
                    if let Some(refused) = refusals.count() {
                        let max = config.max_connections;
                        tracing::warn!(refused, max, "too many client connections");
                    }
                    continue;
                };
                if let Err(e) = tcp_stream.set_nodelay(true) {
                    tracing::debug!(client = %addr, "set_nodelay on client: {e}");
                }

                let dispatch_tx = dispatch_tx.clone();
                let config = config.clone();
                let metrics = metrics.clone();
                let mut finish = finish_tx.subscribe();
                // The phase changes before the `finish` is sent. So whoever goes on
                // from here subscribed before that: it is told, and counted.
                if matches!(*phase_rx.borrow(), ShutdownPhase::Draining) {
                    continue;
                }

                tokio::spawn(async move {
                    let _slot = slot;
                    let handshake = accept_async_with_config(tcp_stream, Some(websocket_config()));
                    let mut handshake = pin!(handshake);
                    // One poll may complete and answer it, so none when the time is over.
                    let handshake = poll_fn(|cx| match Instant::now() < handshake_end {
                        true => handshake.as_mut().poll(cx).map(Some),
                        false => Poll::Ready(None),
                    });
                    let handshake = tokio::select! {
                        done = timeout_at(handshake_end, handshake) => done,
                        _ = finish.changed() => return,
                    };
                    match handshake {
                        Ok(Some(Ok(ws))) => {
                            client::handle_client(ws, dispatch_tx, config, metrics, addr, finish)
                                .await;
                        }
                        Ok(Some(Err(e))) => {
                            tracing::debug!(client = %addr, "ws handshake failed: {e}");
                        }
                        _ => {
                            tracing::debug!(client = %addr, "no ws handshake in {HANDSHAKE_TIMEOUT:?}");
                        }
                    }
                });
            }
            _ = phase_rx.changed() => {
                if matches!(*phase_rx.borrow(), ShutdownPhase::Draining) {
                    tracing::info!("accept loop closing: shutdown signal");
                    break;
                }
            }
        }
    }
    // Listener drops here, freeing the port.
}

/// Stream identity, end to end: real client sockets, reader, dispatcher and
/// forward tasks against in-process backends.
#[cfg(test)]
mod tests {
    use std::os::fd::OwnedFd;
    use std::time::Instant;

    use futures_util::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role};

    use super::*;
    use crate::backend::connection::MAX_DETAIL_BYTES;
    use crate::shutdown::run_shutdown;
    use crate::test_support::{
        Logs, Mux, OnAccept, StreamResult, TestClient, WAIT, busy_until, config, hold_clock, pass,
        settle, spawn_mux, spawn_mux_with, spawn_scripted_backend,
    };

    fn text(word: &str, n: usize) -> String {
        vec![word; n].join(" ")
    }

    fn assert_done(result: &StreamResult, word: &str, n: usize) {
        assert_eq!(result.terminal["type"], "done", "{result:?}");
        assert_eq!(result.words, vec![word; n]);
    }

    #[tokio::test]
    async fn eight_connections_with_the_same_stream_id_all_complete() {
        let mux = spawn_mux(8).await;
        let mut clients = Vec::new();
        for i in 0..8 {
            let mut c = TestClient::connect(mux.addr).await;
            c.start("soak-0", &text(&format!("conn{i}"), 10)).await;
            clients.push(c);
        }
        for (i, c) in clients.iter_mut().enumerate() {
            assert_done(&c.finish(1).await["soak-0"], &format!("conn{i}"), 10);
        }
    }

    #[tokio::test]
    async fn completion_leaves_same_id_on_another_connection_running() {
        let mux = spawn_mux(2).await;
        let mut short = TestClient::connect(mux.addr).await;
        let mut long = TestClient::connect(mux.addr).await;
        short.start("req-1", "a until:short").await;
        long.start("req-1", "b until:long b").await;
        mux.started("a until:short").await;
        mux.started("b until:long b").await;

        mux.release("short");
        assert_done(&short.finish(1).await["req-1"], "a", 1);
        mux.release("long");
        assert_done(&long.finish(1).await["req-1"], "b", 2);
    }

    #[tokio::test]
    async fn cancel_does_not_reach_another_connections_in_flight_stream() {
        let mux = spawn_mux(1).await;
        let mut victim = TestClient::connect(mux.addr).await;
        let mut other = TestClient::connect(mux.addr).await;
        victim.start("s1", "v until:cancelled v").await;
        mux.started("v until:cancelled v").await;

        other.cancel("s1").await;
        other.sync().await;
        mux.release("cancelled");
        assert_done(&victim.finish(1).await["s1"], "v", 2);
    }

    #[tokio::test]
    async fn cancel_of_a_queued_request_removes_only_that_connections() {
        let mux = spawn_mux(1).await;
        let mut holder = TestClient::connect(mux.addr).await;
        let mut first = TestClient::connect(mux.addr).await;
        let mut second = TestClient::connect(mux.addr).await;
        holder.start("hold", "h until:cancelled").await;
        mux.started("h until:cancelled").await;
        first.start("s1", "a a").await;
        first.expect_text("queued").await;
        second.start("s1", "b b").await;
        second.expect_text("queued").await;
        assert_eq!(mux.health().await.queue_depth, 2);

        second.cancel("s1").await;
        second.sync().await;
        assert_eq!(mux.health().await.queue_depth, 1);
        // Accepted only if the cancel removed `second`'s own request.
        second.start("s1", "c c c").await;
        second.expect_text("queued").await;

        mux.release("cancelled");
        assert_done(&first.finish(1).await["s1"], "a", 2);
        assert_done(&second.finish(1).await["s1"], "c", 3);
        let texts = mux.backends[0].seen.lock().unwrap().texts.clone();
        assert_eq!(texts, ["h until:cancelled", "a a", "c c c"]);
    }

    #[tokio::test]
    async fn duplicate_live_id_is_rejected_and_slots_stay_exact() {
        let mux = spawn_mux(4).await;
        let mut c = TestClient::connect(mux.addr).await;
        c.start("s1", "one one until:rejected one").await;
        c.expect_text("queued").await;
        mux.started("one one until:rejected one").await;

        // The empty text must not route its error through the live stream.
        for dup in ["dup dup", ""] {
            c.start("s1", dup).await;
            let err = c.expect_text("error").await;
            assert_eq!(err["stream_id"], "", "ends the live stream: {err}");
            let message = err["message"].as_str().unwrap();
            assert!(message.contains(r#""s1": already active"#), "{message}");
        }
        mux.release("rejected");
        let result = &c.finish(1).await["s1"];
        assert_done(result, "one", 3);
        assert_eq!(result.terminal["audio_duration"], 3.0);

        // Exactly four slots are free again, and the id is reusable.
        for id in ["s1", "s2", "s3", "s4"] {
            c.start(id, &format!("{id} until:full {id}")).await;
            c.expect_text("queued").await;
        }
        c.start("s5", "five").await;
        let err = c.expect_text("error").await;
        assert_eq!(err["stream_id"], "s5");
        assert!(err["message"].as_str().unwrap().contains("stream limit"));
        mux.release("full");
        let results = c.finish(4).await;
        for id in ["s1", "s2", "s3", "s4"] {
            assert_done(&results[id], id, 2);
        }
    }

    /// The old attempt gets its `done`, and completes as a success, after the
    /// cancel.
    #[tokio::test]
    async fn id_reused_after_cancel_survives_the_old_completion() {
        let mux = spawn_mux(2).await;
        let mut c = TestClient::connect(mux.addr).await;
        c.start("s1", "old until:reused").await;
        mux.started("old until:reused").await;
        c.cancel("s1").await;
        c.start("s1", "new until:completed new").await;
        mux.started("new until:completed new").await;

        assert_eq!(states(&mux).await, ["busy", "draining"]);
        assert_eq!(mux.health().await.active_streams, 1);
        mux.release("reused");
        mux.wait_for(|h| h.backends.iter().any(|b| b.total_requests == 1))
            .await;
        mux.release("completed");

        let result = &c.finish(1).await["s1"];
        assert_done(result, "new", 2);
        assert_eq!(result.terminal["audio_duration"], 2.0);
        c.sync().await; // nothing followed the terminal
    }

    #[tokio::test]
    async fn stream_id_length_is_validated_in_bytes() {
        let mux = spawn_mux(1).await;
        let mut c = TestClient::connect(mux.addr).await;
        let longest = format!("a{}", "é".repeat(127));
        let too_long = "é".repeat(128);
        assert_eq!((longest.len(), too_long.len()), (255, 256));

        for bad in ["", &too_long] {
            c.start(bad, "x").await;
            c.cancel(bad).await;
            for _ in 0..2 {
                let err = c.expect_text("error").await;
                assert_eq!(err["stream_id"], "");
                let message = err["message"].as_str().unwrap();
                assert!(message.contains("1 to 255 bytes"), "{message}");
            }
        }

        // Rejected starts took no slot and the connection still works.
        for id in [longest.as_str(), "b", "c", "d"] {
            c.start(id, "x x").await;
        }
        let results = c.finish(4).await;
        for id in [longest.as_str(), "b", "c", "d"] {
            assert_done(&results[id], "x", 2);
        }
    }

    #[tokio::test]
    async fn cancel_then_start_at_the_stream_limit_is_accepted() {
        let mux = spawn_mux(5).await;
        let mut c = TestClient::connect(mux.addr).await;
        for id in ["s1", "s2", "s3", "s4"] {
            let text = format!("{id} until:judged");
            c.start(id, &text).await;
            c.expect_text("queued").await;
            mux.started(&text).await;
        }

        c.cancel("s1").await;
        c.start("s5", "s5 until:judged").await;
        assert_eq!(c.expect_text("queued").await["stream_id"], "s5");
        c.start("s6", "six").await;
        let err = c.expect_text("error").await;
        assert_eq!(err["stream_id"], "s6");
        assert!(err["message"].as_str().unwrap().contains("stream limit"));

        mux.release("judged");
        let results = c.finish(4).await;
        for id in ["s2", "s3", "s4", "s5"] {
            assert_done(&results[id], id, 1);
        }
    }

    /// The backend can be reached, but turns every connection away.
    #[tokio::test]
    async fn request_that_no_backend_takes_ends_with_an_error_and_frees_its_id() {
        let refuse = OnAccept::Refuse("Worker unavailable (restarting)");
        let backend = spawn_scripted_backend(move |_| refuse).await;
        let limit = Duration::from_millis(100);
        let mux = Mux::over_with(vec![backend], |c| c.queue_timeout = Some(limit)).await;
        let mut c = TestClient::connect(mux.addr).await;
        for n in 1..=2 {
            let sent = Instant::now();
            c.start("s1", "a").await;
            c.expect_text("queued").await;
            let err = c.expect_text("error").await;
            assert!(sent.elapsed() >= limit);
            assert_eq!(err["stream_id"], "s1");
            let message = err["message"].as_str().unwrap();
            assert!(message.contains("not dispatched within 100ms"), "{message}");
            assert_eq!(mux.health().await.queue_depth, 0);
            assert_eq!(mux.metrics.queue_depth.get(), 0);
            let requests = &mux.metrics.requests_total;
            assert_eq!(requests.with_label_values(&["error"]).get(), n);
        }
        c.sync().await; // no second terminal
    }

    /// How a client gives up a stream that is in flight.
    #[derive(Clone, Copy, Debug)]
    enum GiveUp {
        Cancel,
        CloseMessage,
        Disconnect,
    }

    impl GiveUp {
        /// Give up "s1", and return the client if it is still there.
        async fn act(self, mut client: TestClient) -> Option<TestClient> {
            match self {
                Self::Cancel => {
                    client.cancel("s1").await;
                    client.sync().await;
                    Some(client)
                }
                Self::CloseMessage => {
                    client.send_close().await;
                    None
                }
                Self::Disconnect => None,
            }
        }
    }

    const WAYS: [GiveUp; 3] = [GiveUp::Cancel, GiveUp::CloseMessage, GiveUp::Disconnect];

    /// Time for things that must not happen. Too little cannot fail a test.
    async fn a_while() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    /// Before any audio, and mid-stream.
    #[tokio::test]
    async fn given_up_stream_is_discarded_until_the_backend_is_done() {
        for (give_up, forwarded) in WAYS.into_iter().flat_map(|way| [(way, 0), (way, 1)]) {
            let label = format!("{give_up:?} after {forwarded} chunks");
            let short = |c: &mut Config| c.drain_timeout = Duration::from_millis(1);
            let mux = spawn_mux_with(1, short).await;
            let mut client = TestClient::connect(mux.addr).await;
            let mut other = TestClient::connect(mux.addr).await;
            let text = ["until:go b b", "a until:go b b"][forwarded];
            client.start("s1", text).await;
            client.expect_text("queued").await;
            mux.started(text).await;
            let chunks = || mux.metrics.chunk_forward_seconds.get_sample_count();
            while chunks() < forwarded as u64 {
                tokio::task::yield_now().await;
            }
            client.start("s2", "queued").await;
            client.expect_text("queued").await;

            let client = give_up.act(client).await;
            mux.wait_for(|h| h.backends[0].state == "draining").await;
            other.start("s1", "o o").await;
            other.expect_text("queued").await;
            a_while().await;
            assert_eq!(mux.health().await.backends[0].state, "draining", "{label}");
            {
                let seen = mux.backends[0].seen.lock().unwrap();
                assert_eq!((seen.cut_short, seen.accepted.len()), (0, 1), "{label}");
            }

            mux.release("go");
            let texts = match client {
                Some(mut client) => {
                    let s2 = &client.finish(1).await["s2"];
                    assert_done(s2, "queued", 1);
                    client.sync().await; // no terminal frame for "s1"
                    assert!(!client.heard("s1").contains(&"b".into()), "{label}");
                    vec![text, "queued", "o o"]
                }
                None => vec![text, "o o"],
            };
            assert_done(&other.finish(1).await["s1"], "o", 2);
            mux.all_ready().await;
            // Every connect was welcome, and every exchange a good sample.
            {
                let seen = mux.backends[0].seen.lock().unwrap();
                assert_eq!(seen.texts, texts, "{label}");
                assert_eq!(seen.accepted.len(), texts.len() + 1, "{label}");
            }
            let backend = &mux.health().await.backends[0];
            assert_eq!(backend.total_requests, texts.len() as u64, "{label}");
            assert_eq!((backend.error_rate, backend.consecutive_failures), (0.0, 0));
            // Only what a client was still there for.
            let served = texts.len() as u64 - 1;
            let count = |status| {
                let requests = &mux.metrics.requests_total;
                requests.with_label_values(&[status]).get()
            };
            // The errors are the `start`s that `sync` has rejected.
            let errors = 2 * u64::from(matches!(give_up, GiveUp::Cancel));
            assert_eq!(
                ["success", "retry", "error", "cancelled"].map(count),
                [served, 0, errors, 3 - served]
            );
            assert_eq!(mux.metrics.ttfc_seconds.get_sample_count(), served);
            let words: usize = texts[1..].iter().map(|t| t.split(' ').count()).sum();
            assert_eq!(chunks(), (forwarded + words) as u64, "{label}");
        }
    }

    #[tokio::test]
    async fn backend_that_falls_silent_after_the_client_gave_up_is_hung() {
        for give_up in WAYS {
            let hang = |c: &mut Config| c.hang_timeout = Duration::from_millis(400);
            let mux = spawn_mux_with(1, hang).await;
            let mut client = TestClient::connect(mux.addr).await;
            let mut other = TestClient::connect(mux.addr).await;
            client.start("s1", "hang").await;
            client.expect_text("queued").await;
            mux.started("hang").await;
            other.start("s1", "b b").await;
            let client = give_up.act(client).await;

            // The hang timeout frees the backend for others.
            assert_done(&other.finish(1).await["s1"], "b", 2);
            let texts = mux.backends[0].seen.lock().unwrap().texts.clone();
            assert_eq!(texts, ["hang", "b b"], "retried after {give_up:?}");
            let backend = &mux.health().await.backends[0];
            let record = (backend.total_requests, backend.error_rate);
            assert_eq!(record, (2, 0.5), "{give_up:?}");
            let retries = mux.metrics.requests_total.with_label_values(&["retry"]);
            assert_eq!(retries.get(), 0);
            if let Some(mut client) = client {
                client.sync().await; // no frame for "s1"
            }
        }
    }

    /// It sends audio for far longer than the hang timeout, and is still busy at
    /// the first reconnect. The client may use one backend at a time.
    #[tokio::test]
    async fn backend_that_never_ends_a_given_up_stream_is_reconnected_uncharged() {
        const HANG: Duration = Duration::from_millis(400);
        let mut backends = Vec::new();
        for _ in 0..2 {
            let script = |n| match n {
                1 => OnAccept::Refuse("Worker busy — one request at a time"),
                _ => OnAccept::Serve,
            };
            backends.push(spawn_scripted_backend(script).await);
        }
        let mux = Mux::over_with(backends, |c| {
            c.hang_timeout = HANG;
            c.max_streams_per_conn = 1;
        })
        .await;
        mux.all_ready().await;
        let mut client = TestClient::connect(mux.addr).await;
        let endless = text("a", 1000);
        client.start("s1", &endless).await;
        client.expect_text("queued").await;
        mux.started(&endless).await;
        let given_up = Instant::now();
        client.cancel("s1").await;
        client.start("s2", "b b").await;
        client.expect_text("queued").await;
        assert_eq!(states(&mux).await, ["draining", "ready"]);
        assert_eq!(mux.health().await.queue_depth, 1);

        assert_done(&client.finish(1).await["s2"], "b", 2);
        assert!(given_up.elapsed() >= HANG);
        mux.all_ready().await;
        let health = mux.health().await;
        assert_eq!(health.active_streams, 0);
        for (backend, shown) in mux.backends.iter().zip(health.backends) {
            let gave_up = backend.seen.lock().unwrap().texts == [endless.as_str()];
            // The stream that was given up is no sample.
            assert_eq!(shown.total_requests, u64::from(!gave_up));
            assert_eq!((shown.error_rate, shown.consecutive_failures), (0.0, 0));
            assert_eq!(shown.circuit, "closed");
            assert_eq!(backend.seen.lock().unwrap().accepted.len(), 3);
        }
    }

    /// The states of all backends, sorted.
    async fn states(mux: &Mux) -> Vec<String> {
        let backends = mux.health().await.backends;
        let mut states: Vec<_> = backends.into_iter().map(|b| b.state).collect();
        states.sort();
        states
    }

    #[tokio::test]
    async fn one_connection_occupies_no_more_backends_than_its_stream_limit() {
        let mux = spawn_mux_with(4, |c| c.max_streams_per_conn = 2).await;
        mux.all_ready().await;
        let mut greedy = TestClient::connect(mux.addr).await;
        let mut other = TestClient::connect(mux.addr).await;
        for i in 0..6 {
            greedy.start("s1", &format!("until:go{i} a")).await;
            greedy.expect_text("queued").await;
            greedy.cancel("s1").await;
        }
        greedy.start("s1", "x until:x x").await;
        greedy.expect_text("queued").await;
        greedy.start("s2", "y y").await;
        greedy.expect_text("queued").await;
        assert_eq!(
            states(&mux).await,
            ["draining", "draining", "ready", "ready"]
        );

        // Behind the skipped ones, and served at once.
        other.start("s1", "o o").await;
        assert_done(&other.finish(1).await["s1"], "o", 2);
        assert_eq!(mux.health().await.queue_depth, 2);
        let starts = || -> usize {
            let starts = mux.backends.iter().map(|b| b.seen.lock().unwrap().starts);
            starts.sum()
        };
        assert_eq!(starts(), 3, "a skipped request ran");

        // One discard ends, the other does not: the two run one by one.
        mux.release("go0");
        mux.started("x until:x x").await;
        mux.wait_for(|h| h.backends.iter().filter(|b| b.state == "ready").count() == 2)
            .await;
        assert_eq!((starts(), mux.health().await.queue_depth), (4, 1));
        mux.release("x");
        assert_done(&greedy.finish(1).await["s1"], "x", 2);
        assert_done(&greedy.finish(1).await["s2"], "y", 2);
        mux.wait_for(|h| h.backends.iter().filter(|b| b.state == "ready").count() == 3)
            .await;
        assert_eq!(states(&mux).await[0], "draining");
        let health = mux.health().await;
        assert_eq!(health.active_streams, 0);
        let errors = health.backends.iter().map(|b| b.error_rate);
        assert_eq!(errors.sum::<f64>(), 0.0, "an attempt failed");
    }

    #[tokio::test]
    async fn shutdown_waits_for_live_streams_but_not_for_discarded_ones() {
        // Only a discard.
        for give_up in WAYS {
            let mux = spawn_mux(1).await;
            let mut client = TestClient::connect(mux.addr).await;
            client.start("s1", "a until:never").await;
            client.expect_text("queued").await;
            mux.started("a until:never").await;
            let _client = give_up.act(client).await;
            mux.wait_for(|h| h.backends[0].state == "draining").await;
            let drained = mux.begin_shutdown().await;
            let drained = tokio::time::timeout(WAIT, drained).await;
            drained.expect("shutdown waits for the discard").unwrap();
        }

        // A stream given up before the shutdown, and one after, next to a live
        // one.
        for before in [true, false] {
            let mux = spawn_mux(2).await;
            let mut client = TestClient::connect(mux.addr).await;
            client.start("s1", "a until:never").await;
            client.expect_text("queued").await;
            mux.started("a until:never").await;
            client.start("live", "l until:live l").await;
            client.expect_text("queued").await;
            mux.started("l until:live l").await;
            let mut drained = if before {
                client.cancel("s1").await;
                client.sync().await;
                mux.begin_shutdown().await
            } else {
                let drained = mux.begin_shutdown().await;
                client.cancel("s1").await;
                client.sync().await;
                drained
            };
            mux.wait_for(|h| h.active_streams == 1).await;
            a_while().await;
            assert!(
                drained.try_recv().is_err(),
                "did not wait for the live stream"
            );
            mux.release("live");
            assert_done(&client.finish(1).await["live"], "l", 2);
            let drained = tokio::time::timeout(WAIT, drained).await;
            drained.expect("shutdown waits for the discard").unwrap();
        }
    }

    #[tokio::test]
    async fn shutdown_deadline_stops_the_live_streams() {
        let mux = spawn_mux(1).await;
        let mut client = TestClient::connect(mux.addr).await;
        client.start("s1", "a until:never").await;
        client.expect_text("queued").await;
        mux.started("a until:never").await;
        let drained = mux.begin_shutdown().await;
        mux.force_cancel_all().await;
        let s1 = client.finish(1).await.remove("s1").unwrap();
        let message = s1.terminal["message"].as_str().unwrap();
        assert!(message.contains("deadline exceeded"), "{message}");
        let drained = tokio::time::timeout(WAIT, drained).await;
        drained.expect("the attempt goes on").unwrap();
    }

    #[tokio::test]
    async fn starts_during_shutdown_are_rejected_without_ending_a_live_stream() {
        let mux = spawn_mux(2).await;
        let mut c = TestClient::connect(mux.addr).await;
        c.start("s1", "one until:rejected one").await;
        c.expect_text("queued").await;
        mux.started("one until:rejected one").await;
        let drained = mux.begin_shutdown().await;

        c.start("s1", "dup").await;
        let err = c.expect_text("error").await;
        assert_eq!(err["stream_id"], "", "ends the live stream: {err}");
        c.start("s2", "two").await;
        let err = c.expect_text("error").await;
        assert_eq!(err["stream_id"], "s2");
        assert_eq!(err["message"], "server shutting down");

        mux.release("rejected");
        assert_done(&c.finish(1).await["s1"], "one", 2);
        drained.await.unwrap();
    }

    /// The whole shutdown, with a client that is served, one that is idle and one
    /// that never got to its handshake.
    #[tokio::test]
    async fn shutdown_ends_when_every_client_has_been_told_goodbye() {
        let mux = spawn_mux(1).await;
        let mut busy = TestClient::connect(mux.addr).await;
        let mut idle = TestClient::connect(mux.addr).await;
        let mut silent = TcpStream::connect(mux.addr).await.unwrap();
        busy.start("s1", "a until:drained a").await;
        busy.expect_text("queued").await;
        mux.started("a until:drained a").await;
        mux.wait_for(|h| h.active_connections == 2).await;

        let begun = Instant::now();
        let shutdown = mux.shut_down(std::future::pending());
        mux.wait_for_draining().await;
        for client in [&mut idle, &mut busy] {
            client.start("s2", "late").await;
            let err = client.expect_text("error").await;
            assert_eq!(err["stream_id"], "s2");
            assert_eq!(err["message"], "server shutting down");
        }
        a_while().await;
        assert!(!shutdown.is_finished(), "a stream is in flight");

        mux.release("drained");
        assert_done(&busy.finish(1).await["s1"], "a", 2);
        for client in [&mut busy, &mut idle] {
            assert_eq!(client.close_code().await, Some(1001));
            assert!(client.is_closed_soon().await);
        }
        let read = tokio::time::timeout(WAIT, silent.read(&mut [0])).await;
        assert_eq!(read.expect("still open").unwrap_or(0), 0);
        assert_eq!(shutdown.await.unwrap(), Ok(()));
        assert!(begun.elapsed() < Duration::from_secs(2), "waited for more");
    }

    #[tokio::test]
    async fn client_of_a_stream_cut_short_gets_the_error_and_then_goodbye() {
        let mux = spawn_mux(1).await;
        let mut c = TestClient::connect(mux.addr).await;
        c.start("s1", "a until:never").await;
        c.expect_text("queued").await;
        mux.started("a until:never").await;
        let shutdown = mux.shut_down(std::future::ready(()));
        let s1 = c.finish(1).await.remove("s1").unwrap();
        let message = s1.terminal["message"].as_str().unwrap();
        assert!(message.contains("shutting down"), "{message}");
        assert_eq!(c.close_code().await, Some(1001));
        assert!(c.is_closed_soon().await);
        let why = shutdown.await.unwrap().unwrap_err();
        assert!(
            why.contains("second signal") && !why.contains("open"),
            "{why}"
        );
    }

    /// A `start` for stream "s1" whose message has this many bytes. Its text is
    /// one word.
    fn start_of(bytes: usize) -> String {
        start_with("x", bytes)
    }

    /// The same with this character, as JSON, over and over in its text.
    fn start_with(character: &str, bytes: usize) -> String {
        let frame = |text: &str| format!(r#"{{"type":"start","stream_id":"s1","text":"{text}"}}"#);
        let left = bytes - frame("").len();
        let text = character.repeat(left / character.len());
        frame(&(text + &"x".repeat(left % character.len())))
    }

    /// The largest ones also show that the limit fits the write buffer of a
    /// backend connection, or the `start` would not get through.
    #[tokio::test]
    async fn start_up_to_the_message_limit_is_served() {
        let mux = spawn_mux(1).await;
        let mut c = TestClient::connect(mux.addr).await;
        for (character, bytes) in [
            ("x", 512 << 10),
            ("x", MAX_MESSAGE),
            // Those that JSON has to escape.
            (r#"\""#, MAX_MESSAGE),
            (r"\u0001", MAX_MESSAGE),
        ] {
            let start = start_with(character, bytes);
            assert_eq!(start.len(), bytes);
            c.send_bytes(&frame(0x81, bytes, &start)).await.unwrap();
            let result = c.finish(1).await.remove("s1").unwrap();
            assert_eq!(result.terminal["type"], "done", "{character} {bytes}");
            let sent: serde_json::Value = serde_json::from_str(&start).unwrap();
            assert!(sent["text"] == result.words.concat(), "{character} {bytes}");
        }
    }

    /// The bytes of a masked frame that says it has `len` bytes of payload.
    fn frame(first_byte: u8, len: usize, payload: &str) -> Vec<u8> {
        let mut frame = vec![first_byte, 0x80 | 127];
        frame.extend((len as u64).to_be_bytes());
        frame.extend([0; 4]); // the mask
        frame.extend(payload.bytes());
        frame
    }

    #[tokio::test]
    async fn message_over_the_limit_ends_the_connection() {
        const TEXT: u8 = 1;
        const LAST: u8 = 0x80;
        let whole = |bytes| frame(LAST | TEXT, bytes, &start_of(bytes));
        let long = start_of(2 << 20);
        let (first, second) = long.split_at(1 << 20);
        let fragments = [
            frame(TEXT, first.len(), first),
            frame(LAST, second.len(), second),
        ];
        for (label, bytes) in [
            ("one byte too long", whole(MAX_MESSAGE + 1)),
            ("2 MiB", whole(2 << 20)),
            ("2 MiB announced", frame(LAST | TEXT, 2 << 20, "")),
            ("2 MiB in two fragments", fragments.concat()),
        ] {
            let mux = spawn_mux(1).await;
            let mut c = TestClient::connect(mux.addr).await;
            let _ = c.send_bytes(&bytes).await;
            assert_eq!(c.close_code().await, Some(1009), "{label}");
            assert!(c.is_closed_soon().await, "{label}: still open");
            mux.wait_for(|h| h.active_connections == 0).await;
            assert_eq!(mux.backends[0].seen.lock().unwrap().starts, 0, "{label}");
        }
    }

    /// It gets to read only when it has sent everything, far more than fits into
    /// the sockets.
    #[tokio::test]
    async fn client_that_sends_on_after_a_message_over_the_limit_gets_the_reason() {
        let mux = spawn_mux(1).await;
        let mut c = TestClient::connect(mux.addr).await;
        let long = frame(0x81, 8 << 20, &start_of(8 << 20));
        let sent = c.send_bytes(&long).await;
        assert!(sent.is_ok(), "cut off: {sent:?}");
        assert_eq!(c.close_code().await, Some(1009));
        assert!(c.is_closed_soon().await);
    }

    /// What the client sent is quoted in the reply and in the log.
    #[tokio::test]
    async fn unusable_message_is_quoted_in_bounded_size() {
        let (logs, _guard) = Logs::capture();
        let mux = spawn_mux(1).await;
        let mut c = TestClient::connect(mux.addr).await;
        let long = "é".repeat(MAX_MESSAGE / 2 - 1000);
        for message in [
            json!({"type": long}),
            json!({"type": "start", "stream_id": "s1", "text": "a", "speaker_id": long}),
        ] {
            c.send(message.to_string()).await;
            let err = c.expect_text("error").await;
            assert_eq!(err["stream_id"], "");
            let message = err["message"].as_str().unwrap();
            assert!(message.contains("éééé"), "{message:.300}");
            assert!(message.len() <= MAX_DETAIL_BYTES, "{}", message.len());
        }
        // The id is named in full or not at all, however it is escaped.
        for (id, named) in [
            ("s1".to_owned(), true),
            ("\u{1}".repeat(40), true),
            ("x".repeat(200), true),
            ("\u{1}".repeat(255), false),
            ("x".repeat(255), false),
        ] {
            c.send(json!({"type": long, "stream_id": id}).to_string())
                .await;
            let err = c.expect_text("error").await;
            let message = err["message"].as_str().unwrap();
            assert!(message.len() <= MAX_DETAIL_BYTES, "{}", message.len());
            let name = format!("(stream_id {id:?})");
            assert_eq!(message.contains(&name), named, "{message}");
            assert_eq!(message.contains("(stream_id"), named, "{message}");
        }
        let lines = logs.lines("unusable message");
        assert_eq!(lines.len(), 7);
        assert!(lines.iter().all(|line| line.len() < 600));
        c.start("s1", "a a").await;
        assert_done(&c.finish(1).await["s1"], "a", 2);
    }

    #[tokio::test]
    async fn start_with_an_unusable_id_is_one_debug_line_with_its_reason() {
        let (logs, _guard) = Logs::capture();
        let mux = spawn_mux(1).await;
        let mut c = TestClient::connect(mux.addr).await;
        for (id, shown) in [("", ""), (&*"\n".repeat(MAX_MESSAGE / 4), r"\n\n\n")] {
            let before = logs.lines("invalid stream_id").len();
            c.start(id, "a").await;
            assert_eq!(c.expect_text("error").await["stream_id"], "");
            let lines = logs.lines("invalid stream_id");
            assert_eq!(lines.len(), before + 1, "{lines:?}");
            let line = &lines[before];
            assert!(
                line.contains(" DEBUG ") && line.len() < 1000,
                "{line:.2000}"
            );
            assert!(line.contains(&format!("stream=\"{shown}")), "{line}");
            assert!(line.contains(&format!("got {}", id.len())), "{line}");
        }
        // It never was a request. The longest id that can be used is one.
        let count = |status| {
            mux.metrics
                .requests_total
                .with_label_values(&[status])
                .get()
        };
        assert_eq!((count("error"), count("success")), (0, 0));
        let longest = "x".repeat(255);
        c.start(&longest, "a").await;
        assert_done(&c.finish(1).await[&longest], "a", 1);
        assert_eq!((count("error"), count("success")), (0, 1));
        assert_eq!(logs.lines("invalid stream_id").len(), 2);
    }

    #[tokio::test]
    async fn binary_frame_is_refused_and_the_connection_goes_on() {
        let mux = spawn_mux(1).await;
        let mut c = TestClient::connect(mux.addr).await;
        for payload in [&b""[..], br#"{"type":"close"}"#] {
            c.send(payload.to_vec()).await;
            let err = c.expect_text("error").await;
            assert_eq!(err["stream_id"], "");
            let message = err["message"].as_str().unwrap();
            assert!(message.contains("binary"), "{message}");
        }
        c.send(r#"{"type":"start","stream_id":"s1","text":"hello","speaker_id":0}"#)
            .await;
        assert_done(&c.finish(1).await["s1"], "hello", 1);
    }

    /// The arrays hold the fields in their order, which serde would accept.
    #[tokio::test]
    async fn only_an_object_is_a_message() {
        let mux = spawn_mux(1).await;
        let mut c = TestClient::connect(mux.addr).await;
        for refused in [
            r#"["start","s1","hello",0]"#,
            r#"["cancel","s1"]"#,
            r#"["close"]"#,
            r#""close""#,
            "null",
        ] {
            c.send(refused).await;
            let err = c.expect_text("error").await;
            assert_eq!(err["stream_id"], "", "{refused}: {err}");
            let message = err["message"].as_str().unwrap();
            assert!(message.contains("invalid message"), "{message}");
        }
        for start in [
            r#"{"type":"start","stream_id":"s1","text":"hello","speaker_id":0}"#,
            r#" {"type":"start","stream_id":"s1","text":"hello","speaker_id":0,"priority":10}"#,
        ] {
            c.send(start).await;
            assert_done(&c.finish(1).await["s1"], "hello", 1);
        }
        c.start("s1", "until:never").await;
        c.expect_text("queued").await;
        mux.started("until:never").await;
        c.send(r#"{"type":"cancel","stream_id":"s1"}"#).await;
        c.sync().await;
        mux.wait_for(|h| h.backends[0].state == "draining").await;
        c.send(r#"{"type":"close"}"#).await;
        assert!(c.is_closed_soon().await);
    }

    #[tokio::test]
    async fn message_that_repeats_a_key_is_refused() {
        let mux = spawn_mux(1).await;
        let mut c = TestClient::connect(mux.addr).await;
        c.start("s1", "a until:repeated a").await;
        c.expect_text("queued").await;
        for repeats in [
            r#"{"type":"start","type":"cancel","stream_id":"s1"}"#,
            r#"{"type":"start","type":"close"}"#,
            r#"{"type":"cancel","stream_id":"s2","stream_id":"s1"}"#,
            r#"{"type":"start","stream_id":"s2","text":"b","text":"c"}"#,
        ] {
            c.send(repeats).await;
            let err = c.expect_text("error").await;
            assert_eq!(err["stream_id"], "", "{repeats}: {err}");
            let message = err["message"].as_str().unwrap();
            assert!(message.contains("duplicate field"), "{message}");
        }
        mux.release("repeated");
        assert_done(&c.finish(1).await["s1"], "a", 2);
        c.send(r#"{"text":"b","priority":10,"speaker_id":0,"stream_id":"s1","type":"start"}"#)
            .await;
        assert_done(&c.finish(1).await["s1"], "b", 1);

        // A key that the message does not use may be repeated.
        c.send(r#"{"type":"start","stream_id":"s1","text":"c","priority":1,"priority":2}"#)
            .await;
        assert_done(&c.finish(1).await["s1"], "c", 1);
        c.send(r#"{"type":"close","stream_id":"a","stream_id":"b"}"#)
            .await;
        assert_eq!(c.close_code().await, Some(1000));
    }

    #[tokio::test]
    async fn unusable_message_names_its_stream_but_does_not_end_it() {
        let mux = spawn_mux(1).await;
        let mut c = TestClient::connect(mux.addr).await;
        c.start("live", "a until:refused a").await;
        c.expect_text("queued").await;
        for unusable in [
            json!({"type": "start", "stream_id": "live"}),
            json!({"type": "start", "stream_id": "live", "text": 1}),
            json!({"type": "start", "stream_id": "live", "text": "b", "speaker_id": "0"}),
            json!({"type": "stop", "stream_id": "live"}),
            json!({"stream_id": "live"}),
        ] {
            c.send(unusable.to_string()).await;
            let err = c.expect_text("error").await;
            assert_eq!(err["stream_id"], "", "{unusable}: ends the live stream");
            let message = err["message"].as_str().unwrap();
            assert!(message.contains(r#"stream_id "live""#), "{message}");
        }
        // Without an id that can be named.
        for id in [json!(""), json!("x".repeat(256)), json!(7), json!(null)] {
            c.send(json!({"type": "start", "stream_id": id}).to_string())
                .await;
            let err = c.expect_text("error").await;
            assert_eq!(err["stream_id"], "");
            let message = err["message"].as_str().unwrap();
            assert!(!message.contains("(stream_id"), "{message}");
        }
        mux.release("refused");
        assert_done(&c.finish(1).await["live"], "a", 2);
    }

    /// As the harness ends each of its connections, here with a stream that is
    /// still running.
    #[tokio::test]
    async fn close_frame_of_a_client_is_answered_at_once() {
        let mux = spawn_mux(1).await;
        let mut c = TestClient::connect(mux.addr).await;
        c.start("s1", "a until:never").await;
        c.expect_text("queued").await;
        let sent = Instant::now();
        let normal = CloseFrame {
            code: CloseCode::Normal,
            reason: "".into(),
        };
        c.send(Message::Close(Some(normal))).await;
        assert_eq!(c.close_code().await, Some(1000));
        assert!(c.is_closed_soon().await);
        assert!(sent.elapsed() < Duration::from_millis(500));
        mux.wait_for(|h| h.active_connections == 0).await;
    }

    /// The client stops reading and pings on, with a frame of the largest size
    /// already waiting to be written.
    #[tokio::test]
    async fn unread_pongs_do_not_pile_up_without_limit() {
        const PIPE: usize = 1 << 16;
        const PINGS: usize = 20_000;
        let (near, far) = tokio::io::duplex(PIPE);
        let config = Some(websocket_config());
        let mut ws = WebSocketStream::from_raw_socket(near, Role::Server, config).await;
        let frame = 16 << 20;
        ws.feed(Message::binary(vec![0; frame])).await.unwrap();

        let (mut far_rx, mut far_tx) = tokio::io::split(far);
        // Masked, as a client must, with a key of zeros.
        let ping = [&[0x89, 0x80 | 125, 0, 0, 0, 0][..], &[b'p'; 125]].concat();
        let pings = ping.repeat(PINGS);
        let (written, ()) = tokio::join!(far_tx.write_all(&pings), async {
            for _ in 0..PINGS {
                assert!(ws.next().await.unwrap().unwrap().is_ping());
            }
        });
        written.unwrap();

        // Everything that was waiting, now that the client reads again.
        let mut waiting = Vec::new();
        let (read, ()) = tokio::join!(far_rx.read_to_end(&mut waiting), async {
            ws.flush().await.unwrap();
            drop(ws);
        });
        read.unwrap();
        assert!(waiting.len() > frame, "the frame did not fit");
        // One Pong more is held outside the buffer.
        let limit = MAX_WRITE_BUFFER + PIPE + 131;
        assert!(waiting.len() <= limit, "{}", waiting.len());
    }

    /// Each one gets its error, however fast they come: this client does read.
    #[tokio::test]
    async fn burst_of_duplicate_starts_does_not_end_the_connection() {
        let mux = spawn_mux(1).await;
        let mut c = TestClient::connect(mux.addr).await;
        c.start("s1", "a until:rejected a").await;
        c.expect_text("queued").await;
        for _ in 0..1000 {
            c.start("s1", "dup").await;
        }
        for _ in 0..1000 {
            assert_eq!(c.expect_text("error").await["stream_id"], "");
        }
        mux.release("rejected");
        assert_done(&c.finish(1).await["s1"], "a", 2);
    }

    /// The same for errors that name a stream.
    #[tokio::test]
    async fn burst_of_rejected_starts_gets_every_error_in_order() {
        let mux = spawn_mux(1).await;
        let mut c = TestClient::connect(mux.addr).await;
        for n in 0..1000 {
            c.start(&format!("r{n}"), "").await;
        }
        for n in 0..1000 {
            let err = c.expect_text("error").await;
            assert_eq!(err["stream_id"], format!("r{n}"));
        }
        c.start("s1", "a a").await;
        assert_done(&c.finish(1).await["s1"], "a", 2);
    }

    /// The kernel may double the size, cap it, or round it to whole segments.
    #[tokio::test]
    async fn accepted_socket_has_the_configured_send_buffer() {
        let listener = bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();
        let _client = TcpStream::connect(addr).await.unwrap();
        let accepted = listener.accept().await.unwrap().0.into_std().unwrap();
        let size = TcpSocket::from_std_stream(accepted).send_buffer_size();
        let size = size.unwrap();
        assert!((200 << 10..=512 << 10).contains(&size), "{size}");

        let listener = OwnedFd::from(listener.into_std().unwrap());
        let listener = TcpSocket::from_std_stream(listener.into());
        assert!(listener.reuseaddr().unwrap());
    }

    /// Whether the multiplexer has closed this connection. Takes nothing that it
    /// has sent: a test may still want to read that.
    fn is_closed(tcp: &TcpStream) -> bool {
        match futures_util::FutureExt::now_or_never(tcp.peek(&mut [0])) {
            Some(Ok(n)) => n == 0,
            Some(Err(_)) => true,
            None => false,
        }
    }

    /// Connect, and wait until the multiplexer has accepted that.
    async fn connect_accepted(mux: &Mux) -> TcpStream {
        let runtime = tokio::runtime::Handle::current().metrics();
        let before = runtime.num_alive_tasks();
        let tcp = TcpStream::connect(mux.addr).await.unwrap();
        // The new one is for the handshake.
        busy_until(async || runtime.num_alive_tasks() > before).await;
        tcp
    }

    #[tokio::test(start_paused = true)]
    async fn connection_without_a_handshake_is_dropped() {
        hold_clock();
        let mux = Mux::spawn_with(config(Vec::new())).await;
        let tcp = connect_accepted(&mux).await;
        pass(HANDSHAKE_TIMEOUT.as_secs() - 1).await;
        tcp.writable().await.unwrap();
        assert!(!is_closed(&tcp));
        pass(2).await;
        busy_until(async || is_closed(&tcp)).await;
    }

    /// Accept a client that has sent these bytes, and let time go by before the
    /// task for its handshake first runs. Returns its end, and how many clients
    /// are connected, once that one is or has been turned away.
    async fn first_run_after(delay: Duration, sent: &[u8]) -> (TcpStream, i64) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(sent).await.unwrap();
        let (dispatch_tx, _dispatch_rx) = mpsc::channel(1);
        let metrics = Arc::new(Metrics::new().unwrap());
        let (_phase_tx, phase_rx) = watch::channel(ShutdownPhase::Running);
        let (finish_tx, _) = watch::channel(());
        let server = run_server(
            listener,
            dispatch_tx,
            config(Vec::new()),
            metrics.clone(),
            phase_rx,
            finish_tx,
        );
        tokio::pin!(server);
        let runtime = tokio::runtime::Handle::current().metrics();
        let before = runtime.num_alive_tasks();
        while runtime.num_alive_tasks() == before {
            tokio::task::yield_now().await;
            assert!(futures_util::poll!(&mut server).is_pending());
        }
        tokio::time::advance(delay).await;
        let connected = || metrics.active_connections.get();
        busy_until(async || is_closed(&tcp) || connected() == 1).await;
        (tcp, connected())
    }

    #[tokio::test(start_paused = true)]
    async fn handshake_limit_runs_from_the_accept() {
        hold_clock();
        let (tcp, _) = first_run_after(HANDSHAKE_TIMEOUT, b"").await;
        assert!(is_closed(&tcp));
    }

    /// It could be completed at once, but the time for it may be over.
    #[tokio::test(start_paused = true)]
    async fn handshake_that_waits_in_the_socket_is_held_to_the_limit() {
        hold_clock();
        let request = "GET /v1/ws/speech HTTP/1.1\r\nHost: a\r\nConnection: Upgrade\r\n\
            Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
        let second = Duration::from_secs(1);
        for (delay, connected) in [(HANDSHAKE_TIMEOUT - second, 1), (HANDSHAKE_TIMEOUT, 0)] {
            let (_tcp, clients) = first_run_after(delay, request.as_bytes()).await;
            assert_eq!(clients, connected, "after {delay:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn handshake_is_not_answered_once_its_time_is_over() {
        hold_clock();
        let request = "GET /v1/ws/speech HTTP/1.1\r\nHost: a\r\nConnection: Upgrade\r\n\
            Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
        let second = Duration::from_secs(1);
        for (delay, answered) in [
            (HANDSHAKE_TIMEOUT - second, true),
            (HANDSHAKE_TIMEOUT, false),
        ] {
            let (tcp, _) = first_run_after(delay, request.as_bytes()).await;
            let mut answer = [0; 12];
            let read = tcp.try_read(&mut answer).unwrap_or(0);
            let expected = if answered { "HTTP/1.1 101" } else { "" };
            assert_eq!(&answer[..read], expected.as_bytes(), "after {delay:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_handshake_succeeds() {
        hold_clock();
        let mux = Mux::spawn_with(config(Vec::new())).await;
        let tcp = connect_accepted(&mux).await;
        pass(HANDSHAKE_TIMEOUT.as_secs() - 1).await;
        let mut c = TestClient::over(tcp).await;
        // The limit is for the handshake only.
        pass(HANDSHAKE_TIMEOUT.as_secs()).await;
        c.sync().await;
    }

    #[tokio::test]
    async fn connection_beyond_the_cap_is_closed_before_the_handshake() {
        let mux = spawn_mux_with(2, |c| c.max_connections = 2).await;
        let mut first = TestClient::connect(mux.addr).await;
        let mut second = TestClient::connect(mux.addr).await;
        second.sync().await;

        let mut third = TcpStream::connect(mux.addr).await.unwrap();
        let read = tokio::time::timeout(WAIT, third.read(&mut [0])).await;
        assert_eq!(read.expect("still open").unwrap_or(0), 0);
        assert_eq!(mux.health().await.active_connections, 2);
        for (c, word) in [(&mut first, "a"), (&mut second, "b")] {
            c.start("s1", word).await;
            assert_done(&c.finish(1).await["s1"], word, 1);
        }

        drop(first);
        mux.wait_for(|h| h.active_connections == 1).await;
        let mut fourth = TestClient::connect(mux.addr).await;
        fourth.start("s1", "d").await;
        assert_done(&fourth.finish(1).await["s1"], "d", 1);
        second.sync().await;
    }

    #[tokio::test(start_paused = true)]
    async fn refused_connections_are_logged_once_a_second() {
        let (logs, _guard) = Logs::capture();
        hold_clock();
        let mut config = config(Vec::new());
        Arc::get_mut(&mut config).unwrap().max_connections = 1;
        let mux = Mux::spawn_with(config).await;
        let mut only = TestClient::connect(mux.addr).await;
        let refused = async || {
            let tcp = TcpStream::connect(mux.addr).await.unwrap();
            busy_until(async || is_closed(&tcp)).await;
        };
        for _ in 0..5 {
            refused().await;
        }
        assert_eq!(logs.counts("WARN", "refused"), [1]);
        pass(1).await;
        refused().await;
        assert_eq!(logs.counts("WARN", "refused"), [1, 5]);
        only.sync().await;
    }

    /// A connection in the place of the listener: every accept fails at once,
    /// as it does when the file descriptors have run out.
    #[tokio::test(start_paused = true)]
    async fn failing_accept_is_retried_and_logged_at_a_low_rate() {
        let (logs, _guard) = Logs::capture();
        hold_clock();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        drop(listener.accept().unwrap());
        tcp.set_nonblocking(true).unwrap();
        let broken = std::net::TcpListener::from(OwnedFd::from(tcp));
        let broken = TcpListener::from_std(broken).unwrap();

        let (dispatch_tx, _dispatch_rx) = mpsc::channel(1);
        let metrics = Arc::new(Metrics::new().unwrap());
        let (phase_tx, phase_rx) = watch::channel(ShutdownPhase::Running);
        let (finish_tx, _) = watch::channel(());
        let config = config(Vec::new());
        let server = run_server(broken, dispatch_tx, config, metrics, phase_rx, finish_tx);
        let server = tokio::spawn(server);
        settle().await;
        for _ in 0..350 {
            tokio::time::advance(ACCEPT_RETRY_DELAY / 10).await;
            settle().await;
        }
        let errors = logs.counts("ERROR", "errors");
        assert_eq!(errors.len(), 4, "in 3.5 s: {errors:?}");
        let failed: u64 = errors.iter().sum();
        assert!((25..=31).contains(&failed), "in 3 s: {errors:?}");

        // Between two attempts it still notices the shutdown, sooner or later.
        phase_tx.send(ShutdownPhase::Draining).unwrap();
        pass(30).await;
        assert!(server.is_finished());
    }

    /// The accept loop does not get to run before the shutdown is over. A client
    /// that does not answer the Close frame is still there after half a second.
    #[tokio::test]
    async fn accept_loop_that_has_not_ended_is_not_counted_as_a_client() {
        for clients in [0, 1] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (dispatch_tx, mut dispatch_rx) = mpsc::channel(1);
            let metrics = Arc::new(Metrics::new().unwrap());
            let (phase_tx, phase_rx) = watch::channel(ShutdownPhase::Running);
            let (finish_tx, _) = watch::channel(());
            let (tx, config, finish) = (dispatch_tx.clone(), config(Vec::new()), finish_tx.clone());
            let server = run_server(listener, tx, config, metrics.clone(), phase_rx, finish);
            tokio::pin!(server);
            assert!(futures_util::poll!(&mut server).is_pending());
            let mut connected = Vec::new();
            for _ in 0..clients {
                tokio::select! {
                    _ = &mut server => unreachable!(),
                    client = TestClient::connect(addr) => connected.push(client),
                }
            }
            while metrics.active_connections.get() < clients {
                tokio::task::yield_now().await;
            }

            let never = std::future::pending();
            let shutdown = run_shutdown(phase_tx, finish_tx, dispatch_tx, Duration::ZERO, never);
            let (end, ()) = tokio::join!(shutdown, async {
                let Some(DispatchEvent::BeginShutdown { done_tx }) = dispatch_rx.recv().await
                else {
                    panic!("expected the shutdown");
                };
                done_tx.send(()).unwrap();
            });
            let expected = match clients {
                0 => Ok(()),
                _ => Err(format!("client connections still open: {clients}")),
            };
            assert_eq!(end, expected);
        }
    }

    /// It never sends anything, so only the `finish` can end it in time.
    #[tokio::test]
    async fn client_accepted_after_the_shutdown_has_begun_does_not_miss_the_end() {
        // Whether the loop sees the client or the shutdown first is up to chance.
        for _ in 0..32 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let _client = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (dispatch_tx, _dispatch_rx) = mpsc::channel(1);
            let metrics = Arc::new(Metrics::new().unwrap());
            let (phase_tx, phase_rx) = watch::channel(ShutdownPhase::Running);
            let (finish_tx, _) = watch::channel(());
            let (config, finish) = (config(Vec::new()), finish_tx.clone());
            let server = run_server(listener, dispatch_tx, config, metrics, phase_rx, finish);
            phase_tx.send_replace(ShutdownPhase::Draining);
            finish_tx.send_replace(());
            tokio::time::timeout(WAIT, server).await.expect("goes on");
            let ended = tokio::time::timeout(HANDSHAKE_TIMEOUT / 4, finish_tx.closed()).await;
            ended.expect("still connected");
        }
    }

    /// What one client does is of no interest at the default level, and cannot
    /// forge a line at any.
    #[tokio::test]
    async fn text_of_a_client_is_logged_escaped_and_at_debug() {
        let (logs, _guard) = Logs::capture();
        let mux = spawn_mux(1).await;
        mux.all_ready().await;
        let before = logs.lines("").len();
        let mut c = TestClient::connect(mux.addr).await;
        for id in ["a\n\u{1b}[31mb", "plain"] {
            c.start(id, "one").await;
            assert_done(&c.finish(1).await[id], "one", 1);
        }
        c.send(json!({"type": "un\nknown"}).to_string()).await;
        c.expect_text("error").await;
        // It ends without a Close frame.
        drop(c);
        mux.wait_for(|h| h.active_connections == 0).await;

        for id in [r"a\n\u{1b}[31mb", "plain"] {
            let named = logs.lines(&format!("stream=\"{id}\""));
            assert!(!named.is_empty(), "{:#?}", logs.lines(""));
        }
        assert_eq!(logs.lines(r"un\nknown").len(), 1);
        for line in &logs.lines("")[before..] {
            assert!(line.contains(" DEBUG "), "{line}");
        }
    }
}
