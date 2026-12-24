//! In-process fake backend, multiplexer and client shared by the test modules.
//! Everything listens on `127.0.0.1:0`.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{FutureExt, SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::backend::SlotJob;
use crate::client::router::{BinaryRouter, ClientChannel, WriteWork};
use crate::config::Config;
use crate::dispatch::{DispatchEvent, Dispatcher, PendingRequest};
use crate::forward::{ForwardOutcome, ForwardResult};
use crate::health::HealthSnapshot;
use crate::metrics::Metrics;
use crate::shutdown::{ShutdownPhase, begin_drain, run_shutdown};
use crate::types::{BackendId, ConnId, RequestId, StreamId};

/// How long the helpers wait for something that must happen. Only a failing
/// test waits this long, so it can be generous to a loaded machine.
pub const WAIT: Duration = Duration::from_secs(10);

/// The hang and queue timeouts are longer than `WAIT`: a test whose backend is
/// silent or missing cannot be rescued by them. No standby connections, unlike on
/// the command line: the tests script what a fake backend does by the number of
/// the connection. Those about the standby switch it on.
pub fn config(backend_addrs: Vec<SocketAddr>) -> Arc<Config> {
    let named = |addr: SocketAddr| addr.to_string().parse().unwrap();
    Arc::new(Config {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        metrics_addr: "127.0.0.1:0".parse().unwrap(),
        backend_addrs: backend_addrs.into_iter().map(named).collect(),
        hang_timeout: 6 * WAIT,
        circuit_threshold: 3,
        circuit_cooldown: Duration::from_secs(1),
        max_queue_depth: 64,
        queue_timeout: Some(6 * WAIT),
        max_streams_per_conn: 4,
        max_connections: 1024,
        max_retries: 3,
        drain_timeout: Duration::from_millis(100),
        connect_timeout: Duration::from_secs(3),
        standby: false,
        client_buffer_bytes: 262144,
        shutdown_timeout: Duration::from_secs(5),
    })
}

/// Keep the runtime busy for the rest of the test. A paused clock then moves
/// only when the test moves it, however long the kernel takes to deliver. A
/// test that takes longer than `WAIT` in real time is stuck: the clock then runs
/// by itself again, and the timeouts end the test.
pub fn hold_clock() {
    let since = Instant::now();
    tokio::spawn(async move {
        while since.elapsed() < WAIT {
            tokio::task::yield_now().await;
        }
    });
}

/// Let time pass on a paused clock. After each second everybody gets to react to
/// it, see `settle`.
pub async fn pass(seconds: u64) {
    for _ in 0..seconds {
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
    }
}

/// Let everybody handle what has been sent within the process and what is due:
/// each round lets every task that can go on do so. The kernel may take longer to
/// deliver; what must have come over a socket is waited for with `busy_until`.
pub async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

/// Wait without letting the runtime go idle. `WAIT` is real time here: the
/// paused clock would never end a test that is stuck.
pub async fn busy_until(mut reached: impl AsyncFnMut() -> bool) {
    let since = Instant::now();
    while !reached().await {
        assert!(since.elapsed() < WAIT, "stuck");
        tokio::task::yield_now().await;
    }
}

/// A request for stream "s1" of a new connection, with no retries.
pub fn request() -> PendingRequest {
    let metrics = Arc::new(Metrics::new().unwrap());
    PendingRequest {
        conn_id: ConnId::next(),
        request_id: RequestId::next(),
        stream_id: StreamId::from("s1"),
        text: "hello".into(),
        speaker_id: 0,
        channel: ClientChannel::new(BinaryRouter::new(4096), metrics),
        retries_remaining: 0,
        created_at: Instant::now(),
        tried_backends: Vec::new(),
        admission: 0,
        free_returns: 0,
    }
}

/// The same, and the router from which its client would be served.
pub fn routed_request() -> (PendingRequest, Arc<BinaryRouter>) {
    let router = BinaryRouter::new(1 << 20);
    let mut request = request();
    request.channel = ClientChannel::new(router.clone(), Arc::new(Metrics::new().unwrap()));
    let ack = "ack".into();
    (request.channel).open(&request.stream_id, request.request_id, ack);
    (request, router)
}

/// A running dispatcher with two backends, each busy with a request that has one
/// retry left. The test plays the backends; real connects to them are refused.
pub struct TwoInFlight {
    pub dispatch_tx: mpsc::Sender<DispatchEvent>,
    pub metrics: Arc<Metrics>,
    pub task: tokio::task::JoinHandle<()>,
    /// The name of each request, by backend, and what its client is sent.
    pub clients: [(ConnId, Arc<BinaryRouter>); 2],
    jobs: [Option<SlotJob>; 2],
}

impl TwoInFlight {
    pub async fn new(change: impl FnOnce(&mut Config)) -> Self {
        let mut config = config(vec!["127.0.0.1:1".parse().unwrap(); 2]);
        change(Arc::make_mut(&mut config));
        let metrics = Arc::new(Metrics::new().unwrap());
        let dispatcher = Dispatcher::new(config, metrics.clone());
        let dispatch_tx = dispatcher.sender();
        // All of it is handled before the first refused connect.
        let hand_over = |backend| {
            let (mut request, client) = routed_request();
            request.retries_remaining = 1;
            let conn_id = request.conn_id;
            let job_rx = announce(&dispatch_tx, backend, 1);
            let start = DispatchEvent::NewRequest(request);
            dispatch_tx.try_send(start).ok().unwrap();
            (job_rx, (conn_id, client))
        };
        let [(first, client_0), (second, client_1)] = [0, 1].map(hand_over);
        let task = tokio::spawn(dispatcher.run());
        Self {
            dispatch_tx,
            metrics,
            task,
            clients: [client_0, client_1],
            jobs: [first.await.ok(), second.await.ok()],
        }
    }

    pub fn send(&self, event: DispatchEvent) {
        self.dispatch_tx.try_send(event).ok().unwrap();
    }

    /// The attempt on this backend ends.
    pub fn end(&mut self, backend: usize, outcome: ForwardOutcome) {
        let request = self.jobs[backend].take().unwrap().request;
        let result = ForwardResult::new(BackendId(backend), request, outcome);
        self.send(DispatchEvent::StreamCompleted(result));
    }

    /// What `/health` would report once everything sent so far is handled.
    pub async fn health(&self) -> HealthSnapshot {
        let (tx, rx) = oneshot::channel();
        self.send(DispatchEvent::QueryHealth(tx));
        rx.await.unwrap()
    }
}

/// Tell the dispatcher that connection `epoch` of this backend is ready. The
/// test holds its other end.
pub fn announce(
    dispatch_tx: &mpsc::Sender<DispatchEvent>,
    backend: usize,
    epoch: u64,
) -> oneshot::Receiver<SlotJob> {
    let (slot, job_rx) = oneshot::channel();
    let ready = DispatchEvent::ConnectionEstablished {
        backend_id: BackendId(backend),
        epoch,
        slot,
    };
    dispatch_tx.try_send(ready).ok().unwrap();
    job_rx
}

pub fn success() -> ForwardOutcome {
    ForwardOutcome::Success {
        ttfc: Duration::from_millis(1),
        first_chunk_at: Instant::now(),
        audio_duration: 1.0,
    }
}

/// The messages of the errors that wait for a client.
pub fn waiting_errors(router: &Arc<BinaryRouter>) -> Vec<String> {
    let mut errors = Vec::new();
    while let Some(Some(work)) = router.next_work().now_or_never() {
        if let WriteWork::Terminal(end) = work {
            let end: Value = serde_json::from_str(&end).unwrap();
            assert_eq!(end["type"], "error", "{end}");
            errors.push(end["message"].as_str().unwrap().to_owned());
        }
    }
    errors
}

/// The chunks that wait for the client of stream "s1", without their tag.
pub fn waiting_audio(router: &Arc<BinaryRouter>) -> Vec<Bytes> {
    let mut audio = Vec::new();
    while let Some(Some(work)) = router.next_work().now_or_never() {
        if let WriteWork::Chunk(chunk) = work {
            audio.push(chunk.frame.slice(1 + "s1".len()..));
        }
    }
    audio
}

/// What a fake backend does with a connection it has just accepted.
#[derive(Clone, Copy)]
pub enum OnAccept {
    /// Stay silent until the `start`, then serve it.
    Serve,
    /// Take the TCP connection, and never answer the handshake.
    NoHandshake,
    /// Ping at this interval, as the mock's keepalive does, until the `start`;
    /// then serve it.
    PingEvery(Duration),
    /// Ping without a pause, and never read or serve anything.
    Flood,
    /// Serve, but close if no `start` came in time, as the mock's handler does.
    CloseIdleAfter(Duration),
    /// Serve, but close if no `start` came before the test released this gate.
    CloseIdleAt(&'static str),
    /// Send this `error` message and close, as the mock does when it is busy
    /// or restarting.
    Refuse(&'static str),
    /// Answer the `start` with this many frames of a normal answer (`queued`,
    /// then one chunk "chunk"), then with this `error` message, and close. If its
    /// text begins with "until:x", the error waits for gate x.
    ErrorAfter(usize, &'static str),
}

/// What a fake backend saw, over all its connections.
#[derive(Default)]
pub struct Seen {
    pub accepted: Vec<Instant>,
    /// When it closed a connection that had received no `start`.
    pub closed_idle: Vec<Instant>,
    /// Every `start` received, also one that arrived after a refusal or an
    /// idle close.
    pub starts: usize,
    /// The text of every `start` received.
    pub texts: Vec<String>,
    pub pongs: usize,
    /// Connections that the multiplexer closed with a Close before any `start`.
    pub closes: usize,
    /// Connections that the multiplexer closed or dropped while the backend,
    /// waiting at a gate, was not done with the request.
    pub cut_short: usize,
    /// The gates the test has opened, see `spawn_scripted_backend`.
    released: HashSet<String>,
}

pub struct FakeBackend {
    pub addr: SocketAddr,
    pub seen: Arc<Mutex<Seen>>,
}

impl FakeBackend {
    /// Wait until what the backend saw satisfies `reached`.
    pub async fn wait_for(&self, reached: impl Fn(&Seen) -> bool) {
        let poll = async {
            while !reached(&self.seen.lock().unwrap()) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let in_time = tokio::time::timeout(WAIT, poll).await;
        in_time.expect("backend did not see it in time");
    }

    /// Open a gate, see `spawn_scripted_backend`.
    pub fn release(&self, gate: &str) {
        let mut seen = self.seen.lock().unwrap();
        seen.released.insert(gate.to_owned());
    }

    /// The time between one connection attempt and the next.
    pub fn gaps(&self) -> Vec<Duration> {
        let accepted = &self.seen.lock().unwrap().accepted;
        accepted.windows(2).map(|w| w[1] - w[0]).collect()
    }
}

/// Backend that treats its n-th connection (from 0) as `script(n)` says. It
/// answers a `start` with one binary chunk per word of its text (the chunk is
/// the word itself), 20 ms apart, then `done` with the word count as
/// `audio_duration`, then closes. The text "hang" gets no answer. Three words
/// are not audio: "until:x" waits for the test to release gate x, "done" sends
/// the `done` there, so that what follows delays only the close, and "close"
/// closes there, without a `done`.
pub async fn spawn_scripted_backend(
    script: impl Fn(usize) -> OnAccept + Send + 'static,
) -> FakeBackend {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let backend = FakeBackend {
        addr,
        seen: seen.clone(),
    };
    tokio::spawn(async move {
        for n in 0.. {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            seen.lock().unwrap().accepted.push(Instant::now());
            tokio::spawn(serve_one_request(tcp, script(n), seen.clone()));
        }
    });
    backend
}

/// A chunk with this word: whole samples, as the multiplexer takes no others, so
/// a word of odd length gets a NUL that `TestClient` removes.
fn chunk_of(word: &str) -> Message {
    let mut chunk = word.as_bytes().to_vec();
    chunk.resize(chunk.len().next_multiple_of(2), 0);
    Message::binary(chunk)
}

async fn gate_opened(seen: &Mutex<Seen>, gate: &str) {
    while !seen.lock().unwrap().released.contains(gate) {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

async fn closed_by_peer(ws: &mut WebSocketStream<TcpStream>) {
    while matches!(ws.next().await, Some(Ok(msg)) if !msg.is_close()) {}
}

async fn serve_one_request(
    tcp: TcpStream,
    on_accept: OnAccept,
    seen: Arc<Mutex<Seen>>,
) -> Option<()> {
    if matches!(on_accept, OnAccept::NoHandshake) {
        let _open = tcp;
        return std::future::pending().await;
    }
    let mut ws = tokio_tungstenite::accept_async(tcp).await.ok()?;
    let idle_end = async {
        match on_accept {
            OnAccept::CloseIdleAfter(limit) => tokio::time::sleep(limit).await,
            OnAccept::CloseIdleAt(gate) => gate_opened(&seen, gate).await,
            _ => std::future::pending().await,
        }
    };
    tokio::pin!(idle_end);
    let mut ping = tokio::time::interval(match on_accept {
        OnAccept::PingEvery(interval) => interval,
        // Never, for a test. `MAX` overflows if the first tick comes late.
        _ => 6 * WAIT,
    });
    // A late ping does not make the next ones come faster.
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Before anything is awaited: on the test's only thread, the multiplexer then
    // sees the end of the handshake and the refusal together, however late.
    match on_accept {
        OnAccept::Flood => loop {
            ws.send(Message::Ping("flood".into())).await.ok()?;
        },
        OnAccept::Refuse(message) => {
            let error = json!({"type": "error", "message": message});
            ws.send(Message::text(error.to_string())).await.ok()?;
            ws.close(None).await.ok()?;
        }
        OnAccept::CloseIdleAfter(Duration::ZERO) => {
            seen.lock().unwrap().closed_idle.push(Instant::now());
            ws.close(None).await.ok()?;
        }
        _ => {}
    }
    ping.tick().await;

    let mut closed = matches!(
        on_accept,
        OnAccept::Refuse(_) | OnAccept::CloseIdleAfter(Duration::ZERO)
    );
    let text = loop {
        let msg = tokio::select! {
            msg = ws.next() => msg?.ok()?,
            _ = ping.tick() => {
                ws.send(Message::Ping("keepalive".into())).await.ok()?;
                continue;
            }
            _ = &mut idle_end, if !closed => {
                closed = true;
                seen.lock().unwrap().closed_idle.push(Instant::now());
                ws.close(None).await.ok()?;
                continue;
            }
        };
        match msg {
            Message::Text(start) => {
                let start: Value = serde_json::from_str(&start).ok()?;
                let text = start["text"].as_str()?.to_owned();
                let mut seen = seen.lock().unwrap();
                seen.starts += 1;
                seen.texts.push(text.clone());
                if !closed {
                    break text;
                }
            }
            Message::Pong(_) => seen.lock().unwrap().pongs += 1,
            Message::Close(_) if !closed => seen.lock().unwrap().closes += 1,
            _ => {}
        }
    };
    if text == "hang" {
        while ws.next().await?.is_ok() {}
        return None;
    }

    let queued = json!({"type": "queued", "queue_depth": 0});
    if let OnAccept::ErrorAfter(frames, message) = on_accept {
        let answer = [Message::text(queued.to_string()), chunk_of("chunk")];
        for frame in answer.into_iter().take(frames) {
            ws.send(frame).await.ok()?;
        }
        if let Some(gate) = text.split(' ').next()?.strip_prefix("until:") {
            gate_opened(&seen, gate).await;
        }
        let error = json!({"type": "error", "message": message});
        ws.send(Message::text(error.to_string())).await.ok()?;
        return ws.close(None).await.ok();
    }
    ws.send(Message::text(queued.to_string())).await.ok()?;
    let (mut chunks, mut ended) = (0.0, false);
    for word in text.split_whitespace().chain(["done"]) {
        if let Some(gate) = word.strip_prefix("until:") {
            tokio::select! {
                _ = gate_opened(&seen, gate) => {}
                _ = closed_by_peer(&mut ws) => {
                    seen.lock().unwrap().cut_short += usize::from(!ended);
                    return None;
                }
            }
        } else if word == "close" {
            break;
        } else if word != "done" {
            tokio::time::sleep(Duration::from_millis(20)).await;
            ws.send(chunk_of(word)).await.ok()?;
            chunks += 1.0;
        } else if !ended {
            let done = json!({"type": "done", "audio_duration": chunks});
            ws.send(Message::text(done.to_string())).await.ok()?;
            ended = true;
        }
    }
    ws.close(None).await.ok()
}

/// The real dispatcher and client server.
pub struct Mux {
    pub addr: SocketAddr,
    pub metrics: Arc<Metrics>,
    /// The fake backends, if it was started with `Mux::over` or `spawn_mux`.
    pub backends: Vec<FakeBackend>,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
    phase_tx: watch::Sender<ShutdownPhase>,
    finish_tx: watch::Sender<()>,
    shutdown_timeout: Duration,
}

impl Mux {
    pub async fn over(backends: Vec<FakeBackend>) -> Self {
        Self::over_with(backends, |_| {}).await
    }

    /// The same with changes to the test config.
    pub async fn over_with(backends: Vec<FakeBackend>, change: impl FnOnce(&mut Config)) -> Self {
        let mut config = config(backends.iter().map(|b| b.addr).collect());
        change(Arc::make_mut(&mut config));
        let mut mux = Self::spawn_with(config).await;
        mux.backends = backends;
        mux
    }

    pub async fn spawn_with(config: Arc<Config>) -> Self {
        let metrics = Arc::new(Metrics::new().unwrap());
        let dispatcher = Dispatcher::new(config.clone(), metrics.clone());
        let dispatch_tx = dispatcher.sender();
        tokio::spawn(dispatcher.run());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (phase_tx, phase_rx) = watch::channel(ShutdownPhase::Running);
        let (finish_tx, _) = watch::channel(());
        let mux = Self {
            addr: listener.local_addr().unwrap(),
            metrics: metrics.clone(),
            backends: Vec::new(),
            dispatch_tx: dispatch_tx.clone(),
            phase_tx: phase_tx.clone(),
            finish_tx: finish_tx.clone(),
            shutdown_timeout: config.shutdown_timeout,
        };
        tokio::spawn(async move {
            // Held for the server's lifetime: a closed phase channel would spin it.
            let _phase_tx = phase_tx;
            crate::server::run_server(listener, dispatch_tx, config, metrics, phase_rx, finish_tx)
                .await;
        });
        mux
    }

    /// What `/health` would report now.
    pub async fn health(&self) -> HealthSnapshot {
        let (tx, rx) = oneshot::channel();
        let query = DispatchEvent::QueryHealth(tx);
        self.dispatch_tx.send(query).await.ok().unwrap();
        rx.await.unwrap()
    }

    /// Wait until `/health` would report what `reached` looks for.
    pub async fn wait_for(&self, reached: impl Fn(&HealthSnapshot) -> bool) {
        let poll = async {
            while !reached(&self.health().await) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let in_time = tokio::time::timeout(WAIT, poll).await;
        in_time.expect("state not reached in time");
    }

    /// Wait until every backend is in state "ready".
    pub async fn all_ready(&self) {
        self.wait_for(|h| h.backends.iter().all(|b| b.state == "ready"))
            .await;
    }

    /// Wait until a backend has received a `start` with this text. The
    /// client's `queued` does not tell: it is sent before the dispatch.
    pub async fn started(&self, text: &str) {
        let received = |b: &FakeBackend| b.seen.lock().unwrap().texts.iter().any(|t| t == text);
        let poll = async {
            while !self.backends.iter().any(received) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let in_time = tokio::time::timeout(WAIT, poll).await;
        in_time.unwrap_or_else(|_| panic!("no backend received {text:?}"));
    }

    /// Open the gate on every backend: "until:x" waits for `release("x")`.
    pub fn release(&self, gate: &str) {
        for backend in &self.backends {
            backend.release(gate);
        }
    }

    /// Begin a shutdown as `run_shutdown` does. Whatever a client sends after
    /// this returns reaches the dispatcher after it.
    pub async fn begin_shutdown(&self) -> oneshot::Receiver<()> {
        begin_drain(&self.phase_tx, &self.dispatch_tx)
            .await
            .unwrap()
    }

    /// Shut down as `main` does after the first signal.
    pub fn shut_down(
        &self,
        second_signal: impl Future<Output = ()> + Send + 'static,
    ) -> JoinHandle<Result<(), String>> {
        tokio::spawn(run_shutdown(
            self.phase_tx.clone(),
            self.finish_tx.clone(),
            self.dispatch_tx.clone(),
            self.shutdown_timeout,
            second_signal,
        ))
    }

    /// Wait until the shutdown is published. The dispatcher knows of it then.
    pub async fn wait_for_draining(&self) {
        let mut phase_rx = self.phase_tx.subscribe();
        let draining = phase_rx.wait_for(|phase| *phase == ShutdownPhase::Draining);
        let in_time = tokio::time::timeout(WAIT, draining).await;
        in_time.expect("no shutdown").unwrap();
    }

    /// The shutdown deadline is over.
    pub async fn force_cancel_all(&self) {
        let force = DispatchEvent::ForceCancelAll;
        self.dispatch_tx.send(force).await.ok().unwrap();
    }
}

/// A multiplexer in front of `backends` well-behaved fake backends.
pub async fn spawn_mux(backends: usize) -> Mux {
    spawn_mux_with(backends, |_| {}).await
}

pub async fn spawn_mux_with(backends: usize, change: impl FnOnce(&mut Config)) -> Mux {
    let mut fakes = Vec::new();
    for _ in 0..backends {
        fakes.push(spawn_scripted_backend(|_| OnAccept::Serve).await);
    }
    Mux::over_with(fakes, change).await
}

/// What one stream received: its audio words in order, and its terminal frame.
#[derive(Debug)]
pub struct StreamResult {
    pub words: Vec<String>,
    pub terminal: Value,
}

pub struct TestClient {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    /// Audio read so far, by stream id, since the id's last `queued`.
    audio: HashMap<String, Vec<String>>,
}

impl TestClient {
    pub async fn connect(mux: SocketAddr) -> Self {
        let url = format!("ws://{mux}/v1/ws/speech");
        Self {
            ws: tokio_tungstenite::connect_async(url).await.unwrap().0,
            audio: HashMap::new(),
        }
    }

    /// Do the WebSocket handshake over a connection that is already there.
    pub async fn over(tcp: TcpStream) -> Self {
        let url = format!("ws://{}/v1/ws/speech", tcp.peer_addr().unwrap());
        let tcp = MaybeTlsStream::Plain(tcp);
        Self {
            ws: tokio_tungstenite::client_async(url, tcp).await.unwrap().0,
            audio: HashMap::new(),
        }
    }

    /// Send bytes past the WebSocket. Fails if the multiplexer closes the
    /// connection before it has read all of them.
    pub async fn send_bytes(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.ws.get_mut().write_all(bytes).await
    }

    /// Whether the multiplexer closes the connection in time.
    pub async fn is_closed_soon(&mut self) -> bool {
        let end = async { while matches!(self.ws.next().await, Some(Ok(_))) {} };
        tokio::time::timeout(WAIT, end).await.is_ok()
    }

    /// The code of the Close frame that ends the connection, without one if it
    /// just ends. Whatever comes before it is skipped.
    pub async fn close_code(&mut self) -> Option<u16> {
        let end = async {
            loop {
                match self.ws.next().await {
                    Some(Ok(Message::Close(frame))) => return frame.map(|f| f.code.into()),
                    Some(Ok(_)) => {}
                    _ => return None,
                }
            }
        };
        tokio::time::timeout(WAIT, end).await.expect("still open")
    }

    pub async fn send(&mut self, msg: impl Into<Message>) {
        self.ws.send(msg.into()).await.unwrap();
    }

    pub async fn start(&mut self, stream_id: &str, text: &str) {
        let msg = json!({"type": "start", "stream_id": stream_id, "text": text, "speaker_id": 0});
        self.ws.send(Message::text(msg.to_string())).await.unwrap();
    }

    pub async fn cancel(&mut self, stream_id: &str) {
        let msg = json!({"type": "cancel", "stream_id": stream_id});
        self.ws.send(Message::text(msg.to_string())).await.unwrap();
    }

    pub async fn send_close(&mut self) {
        let msg = json!({"type": "close"});
        self.ws.send(Message::text(msg.to_string())).await.unwrap();
    }

    /// Read one frame, and return it if it is a text frame; audio is added to
    /// `self.audio`. Panics if none arrives in time.
    async fn next(&mut self) -> Option<Value> {
        let msg = tokio::time::timeout(WAIT, self.ws.next())
            .await
            .expect("no frame from the multiplexer in time")
            .expect("multiplexer closed the connection")
            .unwrap();
        match msg {
            Message::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == "queued" {
                    self.audio.remove(v["stream_id"].as_str().unwrap());
                }
                Some(v)
            }
            Message::Binary(b) => {
                let (id, payload) = b[1..].split_at(b[0] as usize);
                let utf8 = |s: &[u8]| String::from_utf8(s.to_vec()).unwrap();
                let words = self.audio.entry(utf8(id)).or_default();
                words.push(utf8(payload).trim_end_matches('\0').to_owned());
                None
            }
            other => panic!("unexpected frame {other:?}"),
        }
    }

    /// Read past audio until the next text frame, which must have type `kind`.
    pub async fn expect_text(&mut self, kind: &str) -> Value {
        loop {
            if let Some(v) = self.next().await {
                assert_eq!(v["type"], kind, "unexpected frame {v}");
                return v;
            }
        }
    }

    /// The audio read so far for this stream.
    pub fn heard(&self, stream_id: &str) -> Vec<String> {
        self.audio.get(stream_id).cloned().unwrap_or_default()
    }

    /// Wait until the dispatcher has handled everything sent so far, and check
    /// that no other text frame was still on its way.
    pub async fn sync(&mut self) {
        self.start("sync", "").await;
        let err = self.expect_text("error").await;
        assert_eq!(err["stream_id"], "sync", "unexpected frame {err}");
    }

    /// Read until `n` streams have received their terminal frame: like the
    /// harness, takes any `done` or `error` that names a stream for its end.
    pub async fn finish(&mut self, n: usize) -> HashMap<String, StreamResult> {
        let mut results = HashMap::new();
        while results.len() < n {
            match self.next().await {
                Some(terminal) if terminal["type"] != "queued" => {
                    let id = terminal["stream_id"].as_str().unwrap().to_owned();
                    assert_ne!(id, "", "unexpected frame {terminal}");
                    let words = self.audio.remove(&id).unwrap_or_default();
                    results.insert(id, StreamResult { words, terminal });
                }
                _ => {}
            }
        }
        results
    }
}

/// Backend whose first connection, once the test has released the gate "lose",
/// gets an `error` nobody asked for, and then stays open until the multiplexer
/// closes it. The others are served.
pub async fn spawn_lingering_backend() -> FakeBackend {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let backend = FakeBackend {
        addr,
        seen: seen.clone(),
    };
    let accept = async move || {
        let (tcp, _) = listener.accept().await.ok()?;
        seen.lock().unwrap().accepted.push(Instant::now());
        Some((tcp, seen.clone()))
    };
    tokio::spawn(async move {
        let (tcp, seen) = accept().await?;
        tokio::spawn(async move {
            let mut ws = tokio_tungstenite::accept_async(tcp).await.ok()?;
            gate_opened(&seen, "lose").await;
            let error = json!({"type": "error", "message": "CUDA out of memory"});
            ws.send(Message::text(error.to_string())).await.ok()?;
            closed_by_peer(&mut ws).await;
            Some(())
        });
        loop {
            let (tcp, seen) = accept().await?;
            tokio::spawn(serve_one_request(tcp, OnAccept::Serve, seen));
        }
        #[allow(unreachable_code)]
        Some(())
    });
    backend
}

/// Backend that is busy by the rule of the mock: from a `start` until the end of
/// any connection that it did not refuse. The text "hang" gets a `queued` and
/// then nothing for this long, also if the multiplexer closes the connection.
pub async fn spawn_mock_worker(hang: Duration) -> FakeBackend {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let backend = FakeBackend {
        addr,
        seen: seen.clone(),
    };
    let busy = Arc::new(AtomicBool::new(false));
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            seen.lock().unwrap().accepted.push(Instant::now());
            let (seen, busy) = (seen.clone(), busy.clone());
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(tcp).await.ok()?;
                if busy.load(Ordering::Relaxed) {
                    let error = json!({"type": "error", "message": "Worker busy"});
                    ws.send(Message::text(error.to_string())).await.ok()?;
                    return ws.close(None).await.ok();
                }
                match ws.next().await {
                    Some(Ok(Message::Text(start))) => {
                        busy.store(true, Ordering::Relaxed);
                        seen.lock().unwrap().starts += 1;
                        let queued = json!({"type": "queued", "queue_depth": 0});
                        let _ = ws.send(Message::text(queued.to_string())).await;
                        if start.contains("hang") {
                            tokio::time::sleep(hang).await;
                        } else {
                            let _ = ws.send(chunk_of("word")).await;
                            let done = json!({"type": "done", "audio_duration": 1.0});
                            let _ = ws.send(Message::text(done.to_string())).await;
                        }
                    }
                    Some(Ok(Message::Close(_))) => seen.lock().unwrap().closes += 1,
                    _ => {}
                }
                busy.store(false, Ordering::Relaxed);
                ws.close(None).await.ok()
            });
        }
    });
    backend
}

/// What is logged on the thread of the test, at every level.
#[derive(Clone, Default)]
pub struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(line);
        Ok(line.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    /// Collect lines until the guard is dropped.
    pub fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let logs = Self::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        // With a single subscriber, a log statement that another test's thread
        // reaches first is switched off for all: that thread has none. This one
        // gets no lines, it only makes them two.
        static SECOND: OnceLock<tracing::Dispatch> = OnceLock::new();
        SECOND.get_or_init(|| {
            let all = tracing_subscriber::fmt().with_max_level(tracing::Level::TRACE);
            all.finish().into()
        });
        (logs, tracing::subscriber::set_default(subscriber))
    }

    /// The lines that contain `what`.
    pub fn lines(&self, what: &str) -> Vec<String> {
        let logs = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        let lines = logs.lines().filter(|line| line.contains(what));
        lines.map(str::to_owned).collect()
    }

    /// The numbers after `field=` in the lines of this level.
    pub fn counts(&self, level: &str, field: &str) -> Vec<u64> {
        let count = |line: &String| {
            let (_, rest) = line.split_once(&format!("{field}="))?;
            rest.split(' ').next()?.parse().ok()
        };
        let lines = self.lines(level);
        lines.iter().map(|line| count(line).unwrap_or(0)).collect()
    }
}
