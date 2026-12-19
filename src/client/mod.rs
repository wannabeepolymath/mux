mod buffer;
pub mod router;

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio::time::{MissedTickBehavior, interval_at, timeout, timeout_at};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::config::Config;
use crate::dispatch::{DispatchEvent, PendingRequest};
use crate::metrics::Metrics;
use crate::protocol::client::ClientMessage;
use crate::protocol::frame::MAX_STREAM_ID_BYTES;
use crate::types::{ConnId, RequestId, StreamId};

use router::{BinaryRouter, ClientChannel, WriteWork};

/// How long the write of one frame to a client may take. A client that takes
/// longer is gone or stuck.
///
/// Linux reports a full socket writable again only when a third of its send
/// buffer is free. That is 175 KB of the 512 KiB that `server::SEND_BUFFER`
/// makes at most, and more than a usual chunk, 77 KB for 1.6 s of audio. At
/// 24 KB/s, half the speed of playback, it takes 7.3 s. A client is given up
/// if it reads less than 175 KB in this time: below 5.8 KB/s, an eighth of the
/// speed of playback.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long reading from a client may be paused because it does not take its
/// replies. A `cancel` or `close` that it sent stays unread meanwhile.
const PAUSE_LIMIT: Duration = Duration::from_secs(30);

/// How often a client is pinged. Its Pong shows that it is still there.
const PING_INTERVAL: Duration = Duration::from_secs(30);

/// A client that sent nothing for this long, not even a Pong, is gone. Two
/// Pings and some time to answer.
///
/// The time starts again with each completed write of a frame other than a
/// Ping: a slow client gets to a Ping only after the audio ahead of it. A write
/// completes only while the kernel still takes data. A client that is gone
/// fills the send buffer, and then runs into `WRITE_TIMEOUT`; if there are only
/// Pings to write, this limit applies.
const IDLE_TIMEOUT: Duration = Duration::from_secs(75);

/// Handle a single client WebSocket connection.
pub async fn handle_client<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    ws: WebSocketStream<S>,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
    config: Arc<Config>,
    metrics: Arc<Metrics>,
    client_addr: std::net::SocketAddr,
) {
    metrics.active_connections.inc();
    let conn_id = ConnId::next();
    let (ws_sink, mut ws_stream) = ws.split();

    let router = BinaryRouter::new(config.client_buffer_bytes);
    let channel = ClientChannel::new(router.clone(), metrics.clone());

    let (written_tx, written) = watch::channel(tokio::time::Instant::now());
    let mut writer_handle = tokio::spawn(client_writer(ws_sink, router.clone(), written_tx));

    tracing::debug!(client = %client_addr, "client connected");

    loop {
        let read = async {
            if timeout(PAUSE_LIMIT, router.room()).await.is_err() {
                return Err(format!("replies not taken in {PAUSE_LIMIT:?}"));
            }
            let mut alive = tokio::time::Instant::now();
            loop {
                match timeout_at(alive + IDLE_TIMEOUT, ws_stream.next()).await {
                    Ok(msg_result) => return Ok(msg_result),
                    Err(_) if *written.borrow() > alive => alive = *written.borrow(),
                    Err(_) => return Err(format!("nothing received in {IDLE_TIMEOUT:?}")),
                }
            }
        };
        let msg_result = tokio::select! {
            read = read => match read {
                Ok(msg_result) => msg_result,
                Err(reason) => {
                    tracing::debug!(client = %client_addr, "client given up: {reason}");
                    // It may be in the middle of a write, for `WRITE_TIMEOUT`.
                    writer_handle.abort();
                    router.abandon();
                    break;
                }
            },
            // Until the router is closed below, the writer ends only if the
            // client was given up.
            _ = &mut writer_handle => break,
        };
        let msg = match msg_result {
            None => break,
            Some(Ok(m)) => m,
            Some(Err(e)) => {
                tracing::debug!(client = %client_addr, "ws read error: {e}");
                break;
            }
        };

        match msg {
            Message::Text(text) => {
                let parsed: ClientMessage = match serde_json::from_str(&text) {
                    Ok(m) => m,
                    Err(e) => {
                        tracing::warn!(client = %client_addr, "invalid message: {e}");
                        let err_json = serde_json::json!({
                            "type": "error",
                            "stream_id": "",
                            "message": format!("invalid message: {e}"),
                        });
                        channel.push_text(err_json.to_string());
                        continue;
                    }
                };

                match parsed {
                    // The id is not echoed: "" and over-long ids cannot tag a frame.
                    ClientMessage::Start { stream_id, .. }
                    | ClientMessage::Cancel { stream_id }
                        if !(1..=MAX_STREAM_ID_BYTES).contains(&stream_id.len()) =>
                    {
                        let err_json = serde_json::json!({
                            "type": "error",
                            "stream_id": "",
                            "message": format!(
                                "invalid stream_id: must be 1 to {MAX_STREAM_ID_BYTES} bytes of UTF-8, got {}",
                                stream_id.len()
                            ),
                        });
                        channel.push_text(err_json.to_string());
                    }
                    ClientMessage::Start {
                        stream_id,
                        text,
                        speaker_id,
                    } => {
                        let req = PendingRequest {
                            conn_id,
                            request_id: RequestId::next(),
                            stream_id: StreamId(stream_id),
                            text,
                            speaker_id,
                            channel: channel.clone(),
                            retries_remaining: config.max_retries,
                            created_at: Instant::now(),
                            tried_backends: Vec::new(),
                        };

                        if let Err(e) = dispatch_tx.try_send(DispatchEvent::NewRequest(req)) {
                            if dispatch_tx.send(e.into_inner()).await.is_err() {
                                tracing::error!("dispatcher channel closed");
                                break;
                            }
                        }
                    }
                    ClientMessage::Cancel { stream_id } => {
                        if dispatch_tx
                            .send(DispatchEvent::CancelStream {
                                conn_id,
                                stream_id: StreamId(stream_id),
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    ClientMessage::Close => {
                        tracing::debug!(client = %client_addr, "client sent close");
                        break;
                    }
                }
            }
            Message::Close(_) => {
                tracing::debug!(client = %client_addr, "client closed connection");
                break;
            }
            _ => {}
        }
    }

    router.close();
    // Before waiting for the writer, which a slow client can hold up.
    let _ = dispatch_tx
        .send(DispatchEvent::ClientDisconnected(conn_id))
        .await;
    // A handle that the select already took the result of must not be polled.
    if !writer_handle.is_finished() {
        let _ = writer_handle.await;
    }
    metrics.active_connections.dec();
    tracing::debug!(client = %client_addr, "client handler finished");
}

/// Dedicated writer task: drains the BinaryRouter and writes frames to the WS,
/// with a Ping between them now and then. Ends early if the client is gone.
/// `written` is when it last completed the write of a frame other than a Ping.
async fn client_writer<S: AsyncRead + AsyncWrite + Unpin>(
    mut sink: futures_util::stream::SplitSink<WebSocketStream<S>, Message>,
    router: Arc<BinaryRouter>,
    written: watch::Sender<tokio::time::Instant>,
) {
    let mut ping = interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let msg = tokio::select! {
            // A due Ping first: behind the frames of a busy stream its Pong
            // could come too late.
            biased;
            _ = ping.tick() => Message::Ping(Bytes::new()),
            work = router.next_work() => match work {
                Some(WriteWork::Text(t) | WriteWork::Terminal(t)) => Message::Text(t.into()),
                Some(WriteWork::Chunk(b)) => Message::Binary(b),
                None => break,
            },
        };

        let is_ping = msg.is_ping();
        let error = match timeout(WRITE_TIMEOUT, sink.send(msg)).await {
            Ok(Ok(())) => {
                if !is_ping {
                    written.send_replace(tokio::time::Instant::now());
                }
                continue;
            }
            Ok(Err(e)) => e.to_string(),
            Err(_) => format!("frame not taken in {WRITE_TIMEOUT:?}"),
        };
        tracing::debug!("client write error: {error}");
        router.abandon();
        break;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{FutureExt, Sink};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::DuplexStream;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;
    use tokio_tungstenite::tungstenite::Error;
    use tokio_tungstenite::tungstenite::protocol::Role;

    use crate::test_support::{WAIT, hold_clock, pass, settle};

    /// The server's write side is shut down while the client stays connected
    /// and silent, so only the failed write can end the connection.
    #[tokio::test]
    async fn failed_write_reports_the_disconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}/v1/ws/speech");
        let client = tokio::spawn(async move { tokio_tungstenite::connect_async(url).await });
        let server_side = listener.accept().await.unwrap().0.into_std().unwrap();
        let write_side = server_side.try_clone().unwrap();
        let server_side = TcpStream::from_std(server_side).unwrap();
        let ws = tokio_tungstenite::accept_async(server_side).await.unwrap();
        let (mut client, _) = client.await.unwrap().unwrap();

        let (dispatch_tx, mut dispatch_rx) = mpsc::channel(16);
        let config = crate::test_support::config(Vec::new());
        let metrics = Arc::new(Metrics::new().unwrap());
        let handler = handle_client(ws, dispatch_tx, config, metrics, addr);
        let handler = tokio::spawn(handler);

        let start = r#"{"type":"start","stream_id":"s1","text":"hi"}"#;
        client.send(Message::text(start)).await.unwrap();
        let Some(DispatchEvent::NewRequest(req)) = dispatch_rx.recv().await else {
            panic!("expected the request");
        };
        write_side.shutdown(std::net::Shutdown::Write).unwrap();
        req.channel.push_text("cannot be written".into());

        let event = timeout(Duration::from_secs(1), dispatch_rx.recv()).await;
        let Ok(Some(DispatchEvent::ClientDisconnected(conn_id))) = event else {
            panic!("no disconnect after a failed write");
        };
        assert_eq!(conn_id, req.conn_id);
        timeout(Duration::from_secs(1), handler)
            .await
            .unwrap()
            .unwrap();
    }

    type Client = WebSocketStream<DuplexStream>;

    /// The multiplexer's end of a connection, on a clock that only the test
    /// moves.
    struct Handled {
        dispatch_rx: mpsc::Receiver<DispatchEvent>,
        handler: JoinHandle<()>,
        metrics: Arc<Metrics>,
    }

    impl Handled {
        /// Connected by a pipe that holds less than one chunk. The kernel would
        /// need real time to deliver, and hold an amount of its own choice.
        async fn connect() -> (Self, Client) {
            Self::connect_over(1 << 14).await
        }

        async fn connect_over(pipe: usize) -> (Self, Client) {
            hold_clock();
            let (client, server) = tokio::io::duplex(pipe);
            let (client, ws) = tokio::join!(
                WebSocketStream::from_raw_socket(client, Role::Client, None),
                WebSocketStream::from_raw_socket(server, Role::Server, None)
            );
            let addr = "127.0.0.1:1".parse().unwrap();
            let (dispatch_tx, dispatch_rx) = mpsc::channel(16);
            let config = crate::test_support::config(Vec::new());
            let metrics = Arc::new(Metrics::new().unwrap());
            let handler = handle_client(ws, dispatch_tx, config, metrics.clone(), addr);
            let conn = Self {
                dispatch_rx,
                handler: tokio::spawn(handler),
                metrics,
            };
            settle().await;
            (conn, client)
        }

        /// Take the request for a stream that the client starts, and
        /// acknowledge it.
        async fn start(
            &mut self,
            client: &mut (impl Sink<Message, Error = Error> + Unpin),
        ) -> PendingRequest {
            let start = r#"{"type":"start","stream_id":"s1","text":"hi"}"#;
            client.send(Message::text(start)).await.unwrap();
            let Some(DispatchEvent::NewRequest(req)) = self.dispatch_rx.recv().await else {
                panic!("expected the request");
            };
            req.channel
                .open(&req.stream_id, req.request_id, "ack".into());
            req
        }

        /// Let time pass until the dispatcher is told that the client is gone,
        /// and check that the connection ends then. Returns how long it took.
        async fn given_up(&mut self) -> Duration {
            let since = tokio::time::Instant::now();
            while self.dispatch_rx.try_recv().is_err() {
                assert!(since.elapsed() < 2 * IDLE_TIMEOUT, "never given up");
                pass(1).await;
            }
            let took = since.elapsed();
            settle().await;
            assert!(self.handler.is_finished(), "the connection is still open");
            assert_eq!(self.metrics.active_connections.get(), 0);
            took
        }

        fn assert_open(&mut self) {
            assert!(self.dispatch_rx.try_recv().is_err(), "given up");
            assert!(!self.handler.is_finished());
        }
    }

    /// The clock moves in seconds, and one more may be over when it is noticed.
    fn assert_took(took: Duration, limit: Duration) {
        let late = limit + Duration::from_secs(1);
        assert!((limit..=late).contains(&took), "{took:?}, not {limit:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn client_that_stops_reading_is_given_up() {
        let (mut conn, mut client) = Handled::connect().await;
        let req = conn.start(&mut client).await;
        let chunk = Bytes::from(vec![0; 60_000]);
        for _ in 0..4 {
            req.channel
                .push_chunk(&req.stream_id, req.request_id, chunk.clone());
        }
        settle().await;
        assert_took(conn.given_up().await, WRITE_TIMEOUT);
        // `req` still holds the channel, as an attempt that is discarded does.
        assert!(chunk.is_unique(), "the unsent audio is still in memory");
        drop(req);
    }

    /// Almost too slow, for longer than either timeout. The Pings that come in
    /// between change nothing about the order.
    #[tokio::test(start_paused = true)]
    async fn slow_but_steady_client_receives_everything_in_order() {
        const CHUNKS: u8 = 15;
        let (mut conn, mut client) = Handled::connect().await;
        let req = conn.start(&mut client).await;
        let push = |n| {
            let chunk = vec![n; 40_000].into();
            req.channel
                .push_chunk(&req.stream_id, req.request_id, chunk);
        };
        let mut chunks = 0..CHUNKS;
        chunks.by_ref().take(5).for_each(push);
        let (mut received, mut pings) = (Vec::new(), 0);
        for _ in 0..CHUNKS {
            pass(WRITE_TIMEOUT.as_secs() - 1).await;
            let chunk = loop {
                match timeout(WAIT, client.next()).await.unwrap() {
                    Some(Ok(Message::Binary(chunk))) => break chunk,
                    Some(Ok(Message::Ping(_))) => pings += 1,
                    Some(Ok(Message::Text(_))) if received.is_empty() => {}
                    other => panic!("{other:?} after {received:?}"),
                }
            };
            assert_eq!(chunk.len(), 40_000);
            received.push(chunk[0]);
            chunks.next().into_iter().for_each(push);
        }
        assert_eq!(received, Vec::from_iter(0..CHUNKS));
        assert!(pings >= 2, "{pings}");
        assert_eq!(conn.metrics.backpressure_drops_total.get(), 0);
        conn.assert_open();
    }

    const INVALID: usize = 20_000;

    #[tokio::test(start_paused = true)]
    async fn client_that_does_not_read_its_errors_is_given_up() {
        let (mut conn, client) = Handled::connect().await;
        let (mut sink, _unread) = client.split();
        let sent = Arc::new(AtomicUsize::new(0));
        let count = sent.clone();
        let flood = tokio::spawn(async move {
            for _ in 0..INVALID {
                sink.send("x".into()).await.unwrap();
                count.fetch_add(1, Ordering::Relaxed);
            }
        });
        assert_took(conn.given_up().await, WRITE_TIMEOUT);
        let sent = sent.load(Ordering::Relaxed);
        assert!(sent < INVALID, "answered all of them, into memory");
        flood.abort();
    }

    /// As many, and sent as fast.
    #[tokio::test(start_paused = true)]
    async fn client_that_reads_its_errors_gets_all_of_them() {
        let (mut conn, client) = Handled::connect().await;
        let (mut sink, mut stream) = client.split();
        let flood = async {
            for _ in 0..INVALID {
                sink.feed("x".into()).await.unwrap();
            }
            sink.flush().await.unwrap();
        };
        tokio::join!(flood, async {
            for n in 0..INVALID {
                let error = timeout(WAIT, stream.next()).await.unwrap();
                let Some(Ok(Message::Text(error))) = error else {
                    panic!("{error:?} after {n} errors");
                };
                assert!(error.contains("invalid message"), "{error}");
            }
        });
        conn.start(&mut sink).await;
        conn.assert_open();
    }

    /// Each start has an id of its own. Half of them are rejected, the others are
    /// short streams.
    #[tokio::test(start_paused = true)]
    async fn replies_to_a_slow_reader_do_not_pile_up() {
        const STARTS: usize = 2000;
        // One below the pause, and two for each start that was already read:
        // 16 in the channel, one in the reader and one here.
        const BOUND: usize = 63 + 2 * 18;
        let (mut conn, client) = Handled::connect().await;
        let (mut sink, mut stream) = client.split();
        let flood = tokio::spawn(async move {
            for n in 0..STARTS {
                let start = format!(r#"{{"type":"start","stream_id":"{n}","text":"hi"}}"#);
                sink.send(Message::text(start)).await.unwrap();
            }
            sink
        });
        let frame = |id: &StreamId, kind: &str| format!("{id} {kind} {}", "x".repeat(200));
        let mut received = vec![Vec::new(); STARTS];
        let mut left = STARTS / 2 * (1 + 3);
        while left > 0 {
            for _ in 0..20 {
                tokio::task::yield_now().await;
                let Ok(event) = conn.dispatch_rx.try_recv() else {
                    continue;
                };
                let DispatchEvent::NewRequest(req) = event else {
                    panic!("given up");
                };
                let (channel, id) = (&req.channel, &req.stream_id);
                if id.0.parse::<usize>().unwrap() % 2 == 0 {
                    channel.push_terminal(id, frame(id, "rejected"));
                } else {
                    channel.open(id, req.request_id, frame(id, "ack"));
                    channel.push_chunk(id, req.request_id, frame(id, "audio").into());
                    channel.push_terminal(id, frame(id, "done"));
                }
                let waiting = channel.waiting();
                assert!(waiting <= BOUND, "{waiting} frames wait");
            }
            for _ in 0..10 {
                let Some(msg) = stream.next().now_or_never() else {
                    break;
                };
                let msg = msg.unwrap().unwrap().into_text().unwrap();
                let mut words = msg.split(' ').map(str::to_owned);
                let id: usize = words.next().unwrap().parse().unwrap();
                received[id].push(words.next().unwrap());
                left -= 1;
            }
        }
        for replies in received.chunks(2) {
            assert_eq!(replies[0], ["rejected"]);
            assert_eq!(replies[1], ["ack", "audio", "done"]);
        }
        conn.start(&mut flood.await.unwrap()).await;
        conn.assert_open();
    }

    /// Queue replies that the client has not read, and let the multiplexer
    /// notice that there are too many to read on.
    async fn pause_reading(client: &mut Client, req: &PendingRequest, replies: usize) {
        for n in 0..replies {
            let reply = format!("{n} {}", "x".repeat(10_000));
            req.channel.push_text(reply);
        }
        // The one message that it was already waiting for.
        client.send(Message::Pong(Bytes::new())).await.unwrap();
        settle().await;
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_sent_while_reading_is_paused_is_acted_on_after_the_backlog() {
        let (mut conn, mut client) = Handled::connect().await;
        let req = conn.start(&mut client).await;
        pause_reading(&mut client, &req, 100).await;
        let cancel = r#"{"type":"cancel","stream_id":"s1"}"#;
        client.send(Message::text(cancel)).await.unwrap();
        pass(PAUSE_LIMIT.as_secs() - 1).await;
        conn.assert_open();

        let mut replies = 0;
        while replies < 100 {
            let msg = timeout(WAIT, client.next()).await.unwrap();
            if let Message::Text(reply) = msg.unwrap().unwrap()
                && reply != "ack"
            {
                assert!(reply.starts_with(&format!("{replies} ")), "{reply:.9}");
                replies += 1;
            }
        }
        settle().await;
        let event = conn.dispatch_rx.try_recv();
        assert!(matches!(event, Ok(DispatchEvent::CancelStream { .. })));
        conn.assert_open();
    }

    /// It takes a frame each second, so no write ever takes long.
    #[tokio::test(start_paused = true)]
    async fn client_that_keeps_reading_paused_is_given_up() {
        let (mut conn, mut client) = Handled::connect().await;
        let req = conn.start(&mut client).await;
        pause_reading(&mut client, &req, 200).await;
        for _ in 1..PAUSE_LIMIT.as_secs() {
            pass(1).await;
            timeout(WAIT, client.next()).await.unwrap();
        }
        conn.assert_open();
        assert!(conn.given_up().await <= Duration::from_secs(2));
    }

    /// Reading is what makes the client answer a Ping.
    #[tokio::test(start_paused = true)]
    async fn idle_client_that_answers_pings_stays_connected() {
        let (mut conn, client) = Handled::connect().await;
        let (mut sink, mut stream) = client.split();
        let pings = Arc::new(AtomicUsize::new(0));
        let count = pings.clone();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                count.fetch_add(usize::from(msg.is_ping()), Ordering::Relaxed);
            }
        });
        pass(4 * IDLE_TIMEOUT.as_secs()).await;
        assert_eq!(pings.load(Ordering::Relaxed), 10);
        conn.start(&mut sink).await;
        conn.assert_open();
    }

    #[tokio::test(start_paused = true)]
    async fn silent_client_is_given_up() {
        let (mut conn, _client) = Handled::connect().await;
        assert_took(conn.given_up().await, IDLE_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn client_silent_since_its_last_audio_is_given_up() {
        let (mut conn, mut client) = Handled::connect().await;
        let req = conn.start(&mut client).await;
        pass(40).await;
        req.channel
            .push_chunk(&req.stream_id, req.request_id, "a".into());
        settle().await;
        assert_took(conn.given_up().await, IDLE_TIMEOUT);
    }

    /// The first Ping is behind 2 MiB of audio, which takes the client over 100 s
    /// to read. No single write takes long.
    #[tokio::test(start_paused = true)]
    async fn slow_reader_whose_pong_comes_late_stays_connected() {
        const PIPE: usize = 2 << 20;
        const CHUNK: usize = 40_000;
        let (mut conn, mut client) = Handled::connect_over(PIPE).await;
        let req = conn.start(&mut client).await;
        let push = || {
            let chunk = vec![0; CHUNK].into();
            req.channel
                .push_chunk(&req.stream_id, req.request_id, chunk);
        };
        for _ in 0..PIPE / CHUNK + 3 {
            push();
            settle().await;
        }
        let mut first_ping = None;
        let since = tokio::time::Instant::now();
        while since.elapsed() < 3 * IDLE_TIMEOUT {
            pass(2).await;
            conn.assert_open();
            loop {
                match timeout(WAIT, client.next()).await.unwrap() {
                    Some(Ok(Message::Binary(_))) => break,
                    Some(Ok(Message::Ping(_))) => {
                        first_ping = first_ping.or(Some(since.elapsed()));
                    }
                    other => assert!(matches!(other, Some(Ok(Message::Text(_))))),
                }
            }
            push();
        }
        assert!(first_ping.unwrap() > IDLE_TIMEOUT, "{first_ping:?}");
        assert_eq!(conn.metrics.backpressure_drops_total.get(), 0);
    }
}
