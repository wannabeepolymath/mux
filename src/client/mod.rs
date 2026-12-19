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
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error, Message};

use crate::config::Config;
use crate::dispatch::{DispatchEvent, PendingRequest};
use crate::metrics::Metrics;
use crate::protocol::client::{ClientMessage, ServerMessage};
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
///
/// It runs on while reading is paused. What the client sent meanwhile is read
/// first, and counts, even if the time is over by then.
const IDLE_TIMEOUT: Duration = Duration::from_secs(75);

/// How long a client may take for the Close frame, for the rest of a frame that
/// was being written, and to close in turn.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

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
    let (mut ws_sink, mut ws_stream) = ws.split();

    let router = BinaryRouter::new(config.client_buffer_bytes);
    let channel = ClientChannel::new(router.clone(), metrics.clone());

    let (written_tx, written) = watch::channel(tokio::time::Instant::now());

    tracing::debug!(client = %client_addr, "client connected");

    // Ends with the code for the Close frame, or without one if the dispatcher
    // is gone: then the process is shutting down.
    let reader = async {
        let mut alive = tokio::time::Instant::now();
        loop {
            let read = async {
                if timeout(PAUSE_LIMIT, router.room()).await.is_err() {
                    return Err(format!("replies not taken in {PAUSE_LIMIT:?}"));
                }
                loop {
                    match timeout_at(alive + IDLE_TIMEOUT, ws_stream.next()).await {
                        Ok(msg_result) => {
                            alive = tokio::time::Instant::now();
                            return Ok(msg_result);
                        }
                        Err(_) if *written.borrow() > alive => alive = *written.borrow(),
                        Err(_) => return Err(format!("nothing received in {IDLE_TIMEOUT:?}")),
                    }
                }
            };
            let msg = match read.await {
                Ok(Some(Ok(m))) => m,
                Ok(None) => break Some(CloseCode::Normal),
                Ok(Some(Err(e))) => {
                    tracing::debug!(client = %client_addr, "ws read error: {e}");
                    break Some(match e {
                        Error::Capacity(_) => CloseCode::Size,
                        _ => CloseCode::Protocol,
                    });
                }
                Err(reason) => {
                    tracing::debug!(client = %client_addr, "client given up: {reason}");
                    break Some(CloseCode::Policy);
                }
            };

            let parsed = match msg {
                Message::Text(text) => ClientMessage::parse(&text),
                Message::Binary(_) => {
                    Err("invalid message: binary frames are not accepted".to_owned())
                }
                Message::Close(_) => {
                    tracing::debug!(client = %client_addr, "client closed connection");
                    break Some(CloseCode::Normal);
                }
                _ => continue,
            };
            let error = match parsed {
                // The id is not echoed: "" and over-long ids cannot tag a frame.
                Ok(
                    ClientMessage::Start { stream_id, .. } | ClientMessage::Cancel { stream_id },
                ) if !(1..=MAX_STREAM_ID_BYTES).contains(&stream_id.len()) => {
                    format!(
                        "invalid stream_id: must be 1 to {MAX_STREAM_ID_BYTES} bytes of UTF-8, got {}",
                        stream_id.len()
                    )
                }
                Ok(ClientMessage::Start {
                    stream_id,
                    text,
                    speaker_id,
                }) => {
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
                            break None;
                        }
                    }
                    continue;
                }
                Ok(ClientMessage::Cancel { stream_id }) => {
                    let cancel = DispatchEvent::CancelStream {
                        conn_id,
                        stream_id: StreamId(stream_id),
                    };
                    if dispatch_tx.send(cancel).await.is_err() {
                        break None;
                    }
                    continue;
                }
                Ok(ClientMessage::Close) => {
                    tracing::debug!(client = %client_addr, "client sent close");
                    break Some(CloseCode::Normal);
                }
                Err(e) => {
                    tracing::warn!(client = %client_addr, "{e}");
                    e
                }
            };
            // An error that carried the id would end the stream, if it is live.
            let error = ServerMessage::Error {
                stream_id: String::new(),
                message: error,
            };
            channel.push_text(error.to_json());
        }
    };
    let code = tokio::select! {
        code = reader => code,
        // It ends only if the client was given up.
        _ = client_writer(&mut ws_sink, &router, &written_tx) => Some(CloseCode::Policy),
    };

    if code.is_none() {
        router.close();
        client_writer(&mut ws_sink, &router, &written_tx).await;
    }
    router.abandon();
    let close = async {
        let Some(code) = code else { return };
        let reason = "".into();
        let frame = Message::Close(Some(CloseFrame { code, reason }));
        // Fails if the client sent a Close frame. The reply to that one is
        // already queued, and `close` writes it out.
        let sent = ws_sink.send(frame).await;
        let _ = ws_sink.close().await;
        if code == CloseCode::Normal || sent.is_err() {
            return;
        }
        // Closing a socket with unread input resets the connection, and then the
        // client may not get to see the Close frame. So read until it closes.
        let mut broken = matches!(code, CloseCode::Size | CloseCode::Protocol);
        while !broken {
            match ws_stream.next().await {
                Some(Ok(Message::Close(_))) | None => return,
                Some(msg) => broken = msg.is_err(),
            }
        }
        // It hands out no more messages after an error.
        if let Ok(mut ws) = ws_stream.reunite(ws_sink) {
            let _ = tokio::io::copy(ws.get_mut(), &mut tokio::io::sink()).await;
        }
    };
    // Together, because either can be held up.
    let _ = tokio::join!(
        dispatch_tx.send(DispatchEvent::ClientDisconnected(conn_id)),
        timeout(CLOSE_TIMEOUT, close),
    );
    metrics.active_connections.dec();
    tracing::debug!(client = %client_addr, "client handler finished");
}

/// Drains the BinaryRouter and writes frames to the WS, with a Ping between them
/// now and then. Ends when the router is closed, or early if the client is gone.
/// It may be dropped at any time: a frame that it was writing stays in the sink.
/// `written` is when it last completed the write of a frame other than a Ping.
async fn client_writer<S: AsyncRead + AsyncWrite + Unpin>(
    sink: &mut futures_util::stream::SplitSink<WebSocketStream<S>, Message>,
    router: &Arc<BinaryRouter>,
    written: &watch::Sender<tokio::time::Instant>,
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
        break;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{FutureExt, Sink};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, DuplexStream};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc::error::TryRecvError;
    use tokio::task::JoinHandle;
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
        /// and check that the connection ends then, also if the client does not
        /// take the Close frame. Returns how long it took.
        async fn given_up(&mut self) -> Duration {
            let since = tokio::time::Instant::now();
            while self.dispatch_rx.try_recv().is_err() {
                assert!(since.elapsed() < 2 * IDLE_TIMEOUT, "never given up");
                pass(1).await;
            }
            let took = since.elapsed();
            pass(1).await;
            self.assert_ended();
            took
        }

        /// The dispatcher was told once, and nothing is held any longer.
        fn assert_ended(&mut self) {
            assert!(self.handler.is_finished(), "the connection is still open");
            assert_eq!(self.metrics.active_connections.get(), 0);
            let event = self.dispatch_rx.try_recv();
            assert!(matches!(event, Err(TryRecvError::Disconnected)));
        }

        /// Read what is left for the client, and answer the Close frame. Returns
        /// the number of frames before it, and its code.
        async fn rest(&mut self, client: &mut Client) -> (usize, Option<CloseCode>) {
            for frames in 0.. {
                let msg = timeout(WAIT, client.next()).await.unwrap();
                match msg.expect("no Close frame").expect("no Close frame") {
                    Message::Close(frame) => {
                        let _ = client.flush().await;
                        return (frames, frame.map(|f| f.code));
                    }
                    _ => settle().await,
                }
            }
            unreachable!()
        }

        fn assert_told(&mut self) {
            let event = self.dispatch_rx.try_recv();
            assert!(matches!(event, Ok(DispatchEvent::ClientDisconnected(_))));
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
        pass(1).await;
        conn.assert_told();
        let (_, code) = conn.rest(&mut client).await;
        assert_eq!(code, Some(CloseCode::Policy));
        settle().await;
        conn.assert_ended();
    }

    /// Queue audio and replies for the client, more than it is sent at once.
    fn queue_frames(req: &PendingRequest) {
        for _ in 0..4 {
            let chunk = vec![0; 40_000].into();
            req.channel
                .push_chunk(&req.stream_id, req.request_id, chunk);
            req.channel.push_text("x".repeat(40_000));
        }
    }

    const CLOSE: &str = r#"{"type":"close"}"#;

    /// The client says goodbye in both ways, reads on or not, or just goes.
    #[tokio::test(start_paused = true)]
    async fn client_that_ends_the_connection_is_not_sent_what_still_waits() {
        for (goodbye, reads) in [
            (Some(Message::Close(None)), true),
            (Some(CLOSE.into()), true),
            (Some(Message::Close(None)), false),
            (Some(CLOSE.into()), false),
            (None, false),
        ] {
            let (mut conn, mut client) = Handled::connect().await;
            let req = conn.start(&mut client).await;
            queue_frames(&req);
            settle().await;
            let Some(goodbye) = goodbye else {
                drop(client);
                settle().await;
                conn.assert_told();
                conn.assert_ended();
                continue;
            };
            client.send(goodbye).await.unwrap();
            settle().await;
            conn.assert_told();
            assert_eq!(req.channel.waiting(), 0);
            if reads {
                // The acknowledgment, and the frame that was being written.
                let (frames, _) = conn.rest(&mut client).await;
                assert!(frames <= 2, "{frames} frames before the Close frame");
                settle().await;
            } else {
                pass(1).await;
            }
            conn.assert_ended();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn client_that_reads_and_then_closes_has_received_everything() {
        let (mut conn, mut client) = Handled::connect().await;
        let req = conn.start(&mut client).await;
        queue_frames(&req);
        req.channel.push_terminal(&req.stream_id, "done".into());
        let mut frames = 1;
        while timeout(WAIT, client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            != "done".into()
        {
            frames += 1;
        }
        assert_eq!(frames, 1 + 2 * 4 + 1);
        client.send(CLOSE.into()).await.unwrap();
        assert_eq!(conn.rest(&mut client).await, (0, Some(CloseCode::Normal)));
        settle().await;
        conn.assert_told();
        conn.assert_ended();
    }

    /// It reads, but does not answer the Pings.
    #[tokio::test(start_paused = true)]
    async fn silent_client_is_sent_the_reason() {
        let (mut conn, mut client) = Handled::connect().await;
        pass((IDLE_TIMEOUT + CLOSE_TIMEOUT).as_secs()).await;
        let mut bytes = Vec::new();
        client.get_mut().read_to_end(&mut bytes).await.unwrap();
        let [high, low] = u16::from(CloseCode::Policy).to_be_bytes();
        assert_eq!(bytes, [0x89, 0, 0x89, 0, 0x88, 2, high, low]);
        conn.assert_told();
        conn.assert_ended();
    }

    /// The limit is reached in the middle of a write.
    #[tokio::test(start_paused = true)]
    async fn client_that_lets_too_many_frames_wait_is_sent_the_reason() {
        let (mut conn, mut client) = Handled::connect().await;
        let req = conn.start(&mut client).await;
        for _ in 0..600 {
            req.channel.push_text("x".repeat(40_000));
        }
        settle().await;
        let (frames, code) = conn.rest(&mut client).await;
        assert!(frames <= 2, "{frames}");
        assert_eq!(code, Some(CloseCode::Policy));
        settle().await;
        conn.assert_told();
        conn.assert_ended();
    }

    /// Not an end of this connection alone: the process is shutting down.
    #[tokio::test(start_paused = true)]
    async fn frames_that_wait_when_the_dispatcher_is_gone_are_still_sent() {
        let (mut conn, mut client) = Handled::connect().await;
        let req = conn.start(&mut client).await;
        queue_frames(&req);
        let (_, gone) = mpsc::channel(1);
        conn.dispatch_rx = gone;
        let cancel = r#"{"type":"cancel","stream_id":"s1"}"#;
        client.send(Message::text(cancel)).await.unwrap();
        let mut frames = 0;
        while let Some(Ok(_)) = timeout(WAIT, client.next()).await.unwrap() {
            frames += 1;
        }
        assert_eq!(frames, 1 + 2 * 4);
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

    /// A Ping is being written when reading pauses, and the frames that caused
    /// the pause are discarded. So no other write shows that the client lives.
    #[tokio::test(start_paused = true)]
    async fn silence_goes_on_while_reading_is_paused() {
        const PAUSE: Duration = Duration::from_secs(20);
        for (sends_in_the_pause, given_up) in [(false, IDLE_TIMEOUT), (true, PAUSE + IDLE_TIMEOUT)]
        {
            let (mut conn, mut client) = Handled::connect().await;
            let req = conn.start(&mut client).await;
            client.next().await.unwrap().unwrap();
            // With its header this fills the pipe.
            let chunk = vec![0; (1 << 14) - 4].into();
            req.channel
                .push_chunk(&req.stream_id, req.request_id, chunk);
            pass(PING_INTERVAL.as_secs() + 1).await;

            let ids = Vec::from_iter((0..64).map(|n| StreamId(n.to_string())));
            for id in &ids {
                req.channel.open(id, req.request_id, "ack".into());
            }
            client.send(Message::Pong(Bytes::new())).await.unwrap();
            settle().await;
            pass(PAUSE.as_secs()).await;
            if sends_in_the_pause {
                client.send(Message::Pong(Bytes::new())).await.unwrap();
            }
            ids.iter().for_each(|id| req.channel.discard(id));
            assert!(client.next().await.unwrap().unwrap().is_binary());
            settle().await;
            conn.assert_open();
            assert_took(PAUSE + conn.given_up().await, given_up);
        }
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
