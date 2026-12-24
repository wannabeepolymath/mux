use std::convert::Infallible;
use std::hash::{BuildHasher, RandomState};
use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::future::poll_immediate;
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, client_async_with_config};

use super::DispatchEvent;
use crate::backend::{BackendWs, ConnectionLoss, SlotJob, clip};
use crate::config::{BackendAddr, Config};
use crate::forward::{self, ForwardOutcome, ForwardResult};
use crate::types::BackendId;

/// The failed connect in a row that opens a backend's circuit: the first one
/// made after the longest backoff. Backoff alone rides out a shorter outage; one
/// that outlasts the whole schedule, roughly 6 to 11 s with the jitter, is left
/// to the circuit. Not `circuit_threshold`, which counts failed requests.
pub const FAILED_CONNECTS_TO_OPEN: u32 = 7;

/// Compute the reconnect backoff for a given attempt number.
///
/// Attempt 0 is the immediate first try (no delay). Subsequent attempts
/// follow an exponential schedule up to 5s, with ±25% jitter on top of that. The
/// first that waits so long is also the last: if it fails, the circuit opens.
pub fn backoff_for_attempt(attempt: u32) -> Duration {
    let center_ms = backoff_center_ms(attempt);
    let jitter_ms = jitter_pct(center_ms, 25);
    Duration::from_millis(center_ms.saturating_add_signed(jitter_ms))
}

/// The backoff schedule, before jitter. `FAILED_CONNECTS_TO_OPEN` depends on it.
fn backoff_center_ms(attempt: u32) -> u64 {
    match attempt {
        0 => 0,
        1 => 100,
        2 => 250,
        3 => 500,
        4 => 1000,
        5 => 2000,
        _ => 5000,
    }
}

/// Symmetric jitter: returns a value in [-pct%, +pct%] of `center_ms`.
fn jitter_pct(center_ms: u64, pct: u64) -> i64 {
    let max = (center_ms * pct / 100) as i64;
    if max == 0 {
        return 0;
    }
    // Each `RandomState` has its own random keys, so the hash of anything will do.
    let random = RandomState::new().hash_one(());
    (random % (2 * max as u64 + 1)) as i64 - max
}

/// How long a new connection is watched before it is announced ready. A
/// backend that is busy or restarting accepts, sends an `error` and closes
/// straight away; this only has to outlast that.
const SETTLE_WINDOW: Duration = Duration::from_millis(10);

/// How often it is tried to open the standby of a slot, before the slot goes
/// without one. A refusal by chance is not repeated so often.
const STANDBY_TRIES: usize = 3;

/// How long all these tries may take together. The slot is not announced before
/// they are over, so a backend that leaves the handshake of a second connection
/// unanswered holds up a healthy first one no longer than this. The price is that
/// a backend too slow for it gets a slot without a standby, and such a slot is
/// not freed if its request hangs on the mock.
const STANDBY_BUDGET: Duration = Duration::from_millis(500);

/// Most Pings and Pongs an idle connection may send in one second. Keepalives
/// come seconds apart; this leaves room for a few that a stall held back.
const MAX_IDLE_FRAMES: u32 = 20;

/// Limit on what one backend socket may have waiting to be written. By default
/// there is none, and every Ping of a backend that does not read adds a Pong.
/// Room for the largest `start`, and 64 KiB for its frame header and for Pongs. A
/// client sends at most 1 MiB, see `MAX_MESSAGE` in `server.rs`, and its `start`
/// is not longer when it is encoded again: no character has a shorter form in
/// JSON, and the `speaker_id` that it may lack takes less than its `stream_id`.
const MAX_WRITE_BUFFER: usize = (1 << 20) + (64 << 10);

/// Largest message a backend may send, in one frame or in fragments. Must stay
/// below the write buffer of a client connection, see `MAX_WRITE_BUFFER` in
/// `server.rs`: audio that does not fit there with its tag ends that connection.
const MAX_MESSAGE: usize = 16 << 20;

/// Open a WebSocket connection to a backend. A name is looked up each time. Its
/// addresses are tried in the resolver's order, one after the other, until one
/// completes the handshake; if none does, the error is that of the last.
async fn open(addr: &BackendAddr, lookup: &Arc<Semaphore>) -> Result<BackendWs, WsError> {
    let mut error = io::Error::other("the name has no address").into();
    for address in addresses(addr, lookup).await? {
        match open_at(addr, address).await {
            Ok(ws) => return Ok(ws),
            Err(e) => error = e,
        }
    }
    Err(error)
}

/// Open a connection to the backend `addr` at this one of its addresses.
async fn open_at(addr: &BackendAddr, address: SocketAddr) -> Result<BackendWs, WsError> {
    let url = format!("ws://{addr}/v1/ws/speech");
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
        .max_write_buffer_size(MAX_WRITE_BUFFER);
    let tcp = TcpStream::connect(address).await?;
    // No Nagle, for low TTFC.
    tcp.set_nodelay(true)?;
    let tcp = MaybeTlsStream::Plain(tcp);
    let (ws, _response) = client_async_with_config(&url, tcp, Some(config)).await?;
    Ok(ws)
}

/// Open the standby of a slot whose connection is `primary`, and watch it as long
/// as that one before it counts as open. None if the slot has to do without.
///
/// It goes to the address of `primary`: another one of the same name may be
/// another worker, and a lookup that hangs would fail the next connect.
async fn open_standby(
    addr: &BackendAddr,
    primary: Option<SocketAddr>,
    config: &Config,
) -> Option<BackendWs> {
    let address = primary.filter(|_| config.standby)?;
    for _ in 0..STANDBY_TRIES {
        let attempt = tokio::time::timeout(config.connect_timeout, open_at(addr, address));
        let error = match attempt.await {
            Ok(Ok(mut ws)) => {
                let settle = tokio::time::timeout(SETTLE_WINDOW, watch_idle(&mut ws));
                match settle.await {
                    Ok(loss) => format!("{loss:?}"),
                    Err(_) => return Some(ws),
                }
            }
            Ok(Err(e)) => format!("connect: {e}"),
            Err(_) => "connect timeout".into(),
        };
        tracing::debug!(%addr, error, "standby connection not opened");
    }
    None
}

/// Read the standby, so that its Pings are answered, and drop it if it is lost.
/// Never ends. Cancel-safe.
async fn hold_standby(standby: &mut Option<BackendWs>, addr: &BackendAddr) -> Infallible {
    if let Some(ws) = standby {
        let loss = watch_idle(ws).await;
        tracing::debug!(%addr, ?loss, "standby connection lost");
        *standby = None;
    }
    std::future::pending().await
}

/// Where to connect to for `addr`. Fails at once if an earlier lookup of this
/// backend is still running, see `BackendConn::lookup`.
async fn addresses(addr: &BackendAddr, lookup: &Arc<Semaphore>) -> io::Result<Vec<SocketAddr>> {
    if let Some(address) = addr.ip_address() {
        return Ok(vec![address]);
    }
    let Ok(permit) = lookup.clone().try_acquire_owned() else {
        let error = "an earlier lookup of the backend's name is still running";
        return Err(io::Error::other(error));
    };
    let name = addr.to_string();
    let found = tokio::task::spawn_blocking(move || {
        // Kept until the lookup returns, also if nobody waits for it any more.
        let _permit = permit;
        resolve(&name)
    });
    found.await?
}

/// Look a name up as the system does. Blocks for as long as that takes.
fn resolve(name: &str) -> io::Result<Vec<SocketAddr>> {
    #[cfg(test)]
    if let Some(answer) = tests::fake_answer(name) {
        return Ok(answer);
    }
    Ok(name.to_socket_addrs()?.collect())
}

/// Own one connection to a backend for its whole life: connect, announce the
/// warm slot, keep the idle connection alive, then run the one request it gets.
/// Reports exactly one of `ConnectionLost` (it never got a request) and
/// `StreamCompleted` (it did), unless the dispatcher dropped the slot. If that
/// says that the connection is still to be drained, a `DrainEnded` follows.
///
/// With `Config::standby` it also holds a second connection to the backend, which
/// never gets a request, and closes it when the slot ends. The mock needs that: a
/// worker that hangs refuses connects, though the connection of the request was
/// closed, until the handler of any other connection it has accepted ends. It is
/// opened while the first one settles, and the slot is announced when that is
/// over, see `STANDBY_BUDGET`. Losing it, or not getting one, says nothing about
/// the backend.
///
/// `attempt` controls the backoff delay (0 = immediate, higher = exponential).
/// `epoch` is echoed in every report about the connection but `StreamCompleted`,
/// which needs none: the dispatcher does not replace a connection before that.
/// `lookup` is the backend's, see `BackendConn`.
#[allow(clippy::too_many_arguments)]
pub async fn connect_task(
    addr: BackendAddr,
    lookup: Arc<Semaphore>,
    backend_id: BackendId,
    epoch: u64,
    attempt: u32,
    config: Arc<Config>,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
) {
    let backoff = backoff_for_attempt(attempt);
    if !backoff.is_zero() {
        tokio::time::sleep(backoff).await;
    }

    let error = match tokio::time::timeout(config.connect_timeout, open(&addr, &lookup)).await {
        Ok(Ok(mut ws)) => {
            let address = match ws.get_ref() {
                MaybeTlsStream::Plain(tcp) => tcp.peer_addr().ok(),
                _ => None,
            };
            let standby = open_standby(&addr, address, &config);
            let standby = tokio::time::timeout(STANDBY_BUDGET, standby);
            let settle = async {
                let (standby, ()) = tokio::join!(standby, tokio::time::sleep(SETTLE_WINDOW));
                standby.unwrap_or_else(|_| {
                    tracing::debug!(%addr, "standby connection not opened in time");
                    None
                })
            };
            let loss = tokio::select! {
                biased;
                // Drops the standby, and so closes it.
                loss = watch_idle(&mut ws) => loss,
                standby = settle => {
                    let (slot, job_rx) = oneshot::channel();
                    let ready = DispatchEvent::ConnectionEstablished {
                        backend_id,
                        epoch,
                        slot,
                    };
                    let _ = dispatch_tx.send(ready).await;
                    run_slot(
                        ws, standby, job_rx, backend_id, &addr, epoch, &config, dispatch_tx,
                    )
                    .await;
                    return;
                }
            };
            forward::drain_close(&mut ws, config.drain_timeout).await;
            // Lost this early, even a plain close counts as a failed connect.
            match loss {
                ConnectionLoss::Failed(e) | ConnectionLoss::Closed(e) => e,
            }
        }
        Ok(Err(e)) => format!("connect: {e}"),
        Err(_) => "connect timeout".into(),
    };
    let lost = DispatchEvent::ConnectionLost {
        backend_id,
        epoch,
        loss: ConnectionLoss::Failed(error),
        draining: false,
    };
    let _ = dispatch_tx.send(lost).await;
}

/// Run a slot to its end and report that, then drain its connection and close its
/// standby. If the dispatcher dropped the slot, there is no report, and both are
/// closed. Either way the two end at the same time.
#[allow(clippy::too_many_arguments)]
async fn run_slot(
    ws: BackendWs,
    mut standby: Option<BackendWs>,
    job_rx: oneshot::Receiver<SlotJob>,
    backend_id: BackendId,
    addr: &BackendAddr,
    epoch: u64,
    config: &Config,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
) {
    let (report, ws) = tokio::select! {
        biased;
        ended = run_primary(ws, job_rx, backend_id, addr, epoch, config) => ended,
        never = hold_standby(&mut standby, addr) => match never {},
    };
    let reported = report.is_some();
    let draining = ws.is_some() || standby.is_some();
    // First, so that nobody waits for the drain but the next connect.
    if let Some(mut report) = report {
        // A `ConnectionLost` from here always says so.
        if let DispatchEvent::StreamCompleted(result) = &mut report {
            result.draining = draining;
        }
        let _ = dispatch_tx.send(report).await;
    }
    let drain = async {
        match ws {
            Some(mut ws) if reported => {
                forward::drain_close(&mut ws, config.drain_timeout).await;
            }
            Some(mut ws) => forward::active_close(&mut ws, config.drain_timeout).await,
            None => {}
        }
    };
    let close = async {
        if let Some(mut ws) = standby {
            forward::active_close(&mut ws, config.drain_timeout).await;
        }
    };
    tokio::join!(drain, close);
    if reported && draining {
        let ended = DispatchEvent::DrainEnded { backend_id, epoch };
        let _ = dispatch_tx.send(ended).await;
    }
}

/// Hold a warm connection until it gets a request, and run that; or until it is
/// lost. Returns the report of that, and the connection if it is to be drained.
/// No report if the dispatcher dropped the slot: then the connection is to be
/// closed.
async fn run_primary(
    mut ws: BackendWs,
    mut job_rx: oneshot::Receiver<SlotJob>,
    backend_id: BackendId,
    addr: &BackendAddr,
    epoch: u64,
    config: &Config,
) -> (Option<DispatchEvent>, Option<BackendWs>) {
    let (job, loss) = tokio::select! {
        // The request first: a backend that keeps the socket readable must not
        // keep it waiting. A loss that is already visible still beats it.
        biased;
        job = &mut job_rx => {
            let Ok(job) = job else {
                // The dispatcher dropped the slot, or is gone itself.
                return (None, Some(ws));
            };
            (Some(job), visible_loss(&mut ws).await)
        }
        loss = watch_idle(&mut ws) => {
            // Closing the channel settles the race with a dispatch: either the
            // job is already here and goes back, or the dispatcher's send fails.
            job_rx.close();
            (job_rx.try_recv().ok(), Some(loss))
        }
    };
    let (report, ws) = match (job, loss) {
        (Some(SlotJob { request, cancel_rx }), None) => {
            let hang_timeout = config.hang_timeout;
            let attempt =
                forward::run_forwarding(backend_id, addr, ws, request, hang_timeout, cancel_rx);
            let (result, ws) = attempt.await;
            (DispatchEvent::StreamCompleted(result), ws)
        }
        (job, loss) => {
            let loss = loss.expect("a slot without a job was lost");
            let report = match job {
                Some(job) => {
                    let outcome = ForwardOutcome::SlotLost(loss);
                    let mut result = ForwardResult::new(backend_id, job.request, outcome);
                    result.draining = true;
                    DispatchEvent::StreamCompleted(result)
                }
                None => DispatchEvent::ConnectionLost {
                    backend_id,
                    epoch,
                    loss,
                    draining: true,
                },
            };
            (report, Some(ws))
        }
    };
    (Some(report), ws)
}

/// Read a connection that has no request yet until it is lost. Reading is also
/// what answers a Ping: tungstenite queues the Pong and writes it on the next
/// read. Cancel-safe.
async fn watch_idle(ws: &mut BackendWs) -> ConnectionLoss {
    let (mut second, mut frames) = (Instant::now(), 0);
    loop {
        if let Some(loss) = loss_before_start(ws.next().await) {
            return loss;
        }
        if second.elapsed() >= Duration::from_secs(1) {
            (second, frames) = (Instant::now(), 0);
        }
        frames += 1;
        if frames > MAX_IDLE_FRAMES {
            return ConnectionLoss::Failed("before start: flood of control frames".into());
        }
    }
}

/// The loss among the frames that have already arrived, if there is one. Looks
/// at a limited number and never waits: a request does.
async fn visible_loss(ws: &mut BackendWs) -> Option<ConnectionLoss> {
    for _ in 0..=MAX_IDLE_FRAMES {
        let loss = loss_before_start(poll_immediate(ws.next()).await?);
        if loss.is_some() {
            return loss;
        }
    }
    None
}

/// What reading `frame` before `start` was sent says about the connection. Only
/// Pings and Pongs leave it usable, and only a Close or EOF is an ordinary end.
fn loss_before_start(frame: Option<Result<Message, WsError>>) -> Option<ConnectionLoss> {
    let error = match frame {
        Some(Ok(Message::Ping(_) | Message::Pong(_))) => return None,
        Some(Ok(Message::Close(_)))
        | Some(Err(WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake)))
        | None => return Some(ConnectionLoss::Closed("closed by backend".into())),
        Some(Ok(Message::Text(text))) => format!("before start: {}", clip(&text)),
        Some(Ok(_)) => "before start: binary frame".into(),
        Some(Err(e)) => format!("ws error: {e}"),
    };
    Some(ConnectionLoss::Failed(error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::WarmSlot;
    use crate::backend::circuit::CircuitState;
    use crate::backend::connection::MAX_DETAIL_BYTES;
    use crate::backend::state::BackendState;
    use crate::dispatch::{Dispatcher, PendingRequest};
    use crate::metrics::Metrics;
    use crate::test_support::{
        Logs, Mux, OnAccept, TestClient, WAIT, busy_until, config, hold_clock, request,
        routed_request, settle, spawn_mock_worker, spawn_scripted_backend, waiting_audio,
    };
    use futures_util::SinkExt;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time::advance;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::Role;
    use tokio_tungstenite::tungstenite::protocol::frame::Frame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};

    type Answer = Arc<dyn Fn() -> Vec<SocketAddr> + Send + Sync>;

    /// How `resolve` answers for the names that a test has made up, and how
    /// often it was asked. Each test has names of its own.
    static FAKES: Mutex<Option<HashMap<String, (Answer, usize)>>> = Mutex::new(None);

    fn fake_name(name: &str, answer: impl Fn() -> Vec<SocketAddr> + Send + Sync + 'static) {
        let mut fakes = FAKES.lock().unwrap();
        let fakes = fakes.get_or_insert_default();
        fakes.insert(name.into(), (Arc::new(answer), 0));
    }

    pub fn fake_answer(name: &str) -> Option<Vec<SocketAddr>> {
        let answer = {
            let mut fakes = FAKES.lock().unwrap();
            let (answer, asked) = fakes.as_mut()?.get_mut(name)?;
            *asked += 1;
            answer.clone()
        };
        Some(answer())
    }

    fn lookups(name: &str) -> usize {
        FAKES.lock().unwrap().as_ref().unwrap()[name].1
    }

    fn one_lookup() -> Arc<Semaphore> {
        Arc::new(Semaphore::new(1))
    }

    /// A connection opened as `connect_task` does, and the backend's end of it.
    /// It is given by address, so it needs no lookup, and is allowed none.
    async fn connection() -> (BackendWs, WebSocketStream<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string().parse().unwrap();
        let no_lookup = Arc::new(Semaphore::new(0));
        let ws = async { open(&addr, &no_lookup).await.unwrap() };
        tokio::join!(ws, async {
            let (tcp, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(tcp).await.unwrap()
        })
    }

    /// Wait until `bytes` from the backend, or its FIN, can be read.
    async fn arrived(ws: &BackendWs, bytes: usize) {
        let MaybeTlsStream::Plain(tcp) = ws.get_ref() else {
            unreachable!("not a plain connection");
        };
        let mut buf = vec![0; bytes];
        while !matches!(tcp.peek(&mut buf).await.unwrap(), n if n == 0 || n == bytes) {
            tokio::task::yield_now().await;
        }
    }

    /// Run the slot, with `request` already handed to it if there is one, and
    /// return its only report. The end of a drain must follow if that says so.
    async fn report(ws: BackendWs, request: Option<PendingRequest>) -> DispatchEvent {
        let (slot, job_rx) = oneshot::channel::<SlotJob>();
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(None);
        let mut slot = Some(slot);
        if let Some(request) = request {
            let slot = slot.take().unwrap();
            assert!(slot.send(SlotJob { request, cancel_rx }).is_ok());
        }
        let config = config(Vec::new());
        let addr = "127.0.0.1:1".parse().unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let run = run_slot(ws, None, job_rx, BackendId(0), &addr, 7, &config, tx);
        tokio::time::timeout(WAIT, run).await.expect("slot stuck");
        // A request that comes too late must bounce, not vanish.
        assert!(slot.is_none_or(|slot| slot.is_closed()));
        let report = rx.recv().await.expect("no report");
        let draining = match &report {
            DispatchEvent::StreamCompleted(result) => result.draining,
            DispatchEvent::ConnectionLost { draining, .. } => *draining,
            _ => false,
        };
        if draining {
            let ended = rx.recv().await.expect("drain did not end");
            assert!(matches!(ended, DispatchEvent::DrainEnded { epoch: 7, .. }));
        }
        assert!(rx.recv().await.is_none(), "more than one report");
        report
    }

    /// How the slot is lost while it has no request.
    async fn idle_loss(ws: BackendWs) -> ConnectionLoss {
        match report(ws, None).await {
            DispatchEvent::ConnectionLost { epoch: 7, loss, .. } => loss,
            _ => panic!("not reported as lost"),
        }
    }

    /// How the slot is lost if a request is there as well. Checks that the
    /// request comes back as it was.
    async fn loss_with_request(ws: BackendWs) -> ConnectionLoss {
        let mut request = request();
        request.retries_remaining = 2;
        let request_id = request.request_id;
        let DispatchEvent::StreamCompleted(result) = report(ws, Some(request)).await else {
            panic!("request not returned");
        };
        let ForwardOutcome::SlotLost(loss) = &result.outcome else {
            panic!("{:?}", result.outcome);
        };
        let loss = loss.clone();
        let request = result.into_request();
        assert_eq!(request.request_id, request_id);
        assert_eq!(request.retries_remaining, 2);
        assert!(request.tried_backends.is_empty());
        loss
    }

    /// Both ends of the hand-off race, on a socket whose end has already
    /// arrived: the task must notice it before it sends `start`, and say
    /// whether the backend refused or just closed.
    #[tokio::test]
    async fn slot_found_dead_reports_the_job_if_it_has_one_and_the_loss_if_not() {
        for refused in [false, true] {
            for with_job in [true, false] {
                let label = format!("refused={refused}, with_job={with_job}");
                let (ws, mut backend) = connection().await;
                if refused {
                    let error = r#"{"type":"error","message":"Worker busy"}"#;
                    backend.send(Message::text(error)).await.unwrap();
                }
                backend.close(None).await.unwrap();
                arrived(&ws, 1).await;

                let loss = match with_job {
                    true => loss_with_request(ws).await,
                    false => idle_loss(ws).await,
                };
                match loss {
                    ConnectionLoss::Failed(e) if refused => assert!(e.contains("Worker busy")),
                    ConnectionLoss::Closed(_) if !refused => {}
                    _ => panic!("{loss:?}, {label}"),
                }
                while let Some(Ok(msg)) = backend.next().await {
                    assert!(!msg.is_text(), "received {msg}, {label}");
                }
            }
        }
    }

    /// The backend refused and keeps the connection open, which the task finds
    /// out only when it is given a request.
    #[tokio::test]
    async fn request_handed_to_a_lost_connection_does_not_wait_for_its_drain() {
        let (ws, mut backend) = connection().await;
        let error = r#"{"type":"error","message":"Worker busy"}"#;
        backend.send(Message::text(error)).await.unwrap();
        arrived(&ws, 1).await;
        let config = config(vec!["127.0.0.1:1".parse().unwrap(); 2]);
        let metrics = Arc::new(Metrics::new().unwrap());
        let mut d = Dispatcher::new(config.clone(), metrics.clone());
        let [job_rx, mut other] = [0, 1].map(|backend| {
            d.backends[backend].state = BackendState::Connecting;
            d.backends[backend].epoch = 1;
            let (slot, job_rx) = oneshot::channel();
            d.handle_connection_established(BackendId(backend), 1, slot);
            job_rx
        });
        d.handle_new_request(request());
        let tx = d.sender();
        tokio::spawn(async move {
            let addr = &config.backend_addrs[0];
            run_slot(ws, None, job_rx, BackendId(0), addr, 1, &config, tx).await;
        });
        let shown = |d: &Dispatcher| {
            let b = &d.backends[0];
            assert_eq!(b.circuit.state(), CircuitState::Closed);
            assert_eq!(b.circuit.consecutive_failures(), 0);
            assert_eq!(b.scoring.total_requests, 0);
            (b.state, b.epoch, b.reconnect_attempt)
        };

        let Some(DispatchEvent::StreamCompleted(result)) = d.dispatch_rx.recv().await else {
            panic!("request not returned");
        };
        let loss = &result.outcome;
        let refused = matches!(loss, ForwardOutcome::SlotLost(ConnectionLoss::Failed(_)));
        assert!(refused, "{loss:?}");
        d.handle_stream_completed(result);
        let job = other.try_recv().expect("not given to the other backend");
        assert!(job.request.tried_backends.is_empty());
        assert_eq!(shown(&d), (BackendState::Draining, 1, 1));

        let Some(DispatchEvent::DrainEnded { backend_id, epoch }) = d.dispatch_rx.recv().await
        else {
            panic!("drain did not end");
        };
        let end = tokio::time::timeout(WAIT, backend.next()).await;
        assert!(!matches!(end.expect("still open"), Some(Ok(_))));
        d.handle_drain_ended(backend_id, epoch);
        assert_eq!(shown(&d), (BackendState::Connecting, 2, 1));
    }

    #[tokio::test]
    async fn only_a_close_or_eof_on_an_idle_slot_is_ordinary() {
        let over_the_limit = [&[0x82, 127][..], &(17u64 << 20).to_be_bytes()].concat();
        // What the backend sends before it closes the TCP connection.
        for (label, bytes, ordinary) in [
            ("eof", &[][..], true),
            ("close", &[0x88, 0], true),
            ("close 1000", &[0x88, 2, 0x03, 0xe8], true),
            ("pings, then close", &[0x89, 0, 0x89, 0, 0x88, 0], true),
            ("frame over the size limit", &over_the_limit, false),
            ("reserved opcode", &[0x83, 0], false),
            ("masked frame", &[0x89, 0x80, 0, 0, 0, 0], false),
            ("stray continuation", &[0x80, 0], false),
            ("invalid UTF-8", &[0x81, 1, 0xff], false),
            ("audio", &[0x82, 1, 0], false),
        ] {
            let (ws, mut backend) = connection().await;
            backend.get_mut().write_all(bytes).await.unwrap();
            backend.get_mut().shutdown().await.unwrap();
            let loss = idle_loss(ws).await;
            let as_ordinary = matches!(loss, ConnectionLoss::Closed(_));
            assert_eq!(as_ordinary, ordinary, "{label}: {loss:?}");
        }
    }

    /// The backend pings without a pause from before the hand-off on: far more
    /// than an idle connection may send are on their way until the `start` comes.
    #[tokio::test]
    async fn request_beats_a_flood_of_pings() {
        const PINGS: usize = 1000;
        let ping = || Message::Ping("flood".into());
        let (ws, mut backend) = connection().await;
        for _ in 0..PINGS {
            backend.feed(ping()).await.unwrap();
        }
        backend.flush().await.unwrap();
        arrived(&ws, 7 * PINGS).await;
        let backend = tokio::spawn(async move {
            let start = loop {
                match backend.next().await {
                    // One for each that was read. The multiplexer has to read all
                    // that are ahead of the `done`, so they must not pile up.
                    Some(Ok(Message::Pong(_))) => backend.send(ping()).await.unwrap(),
                    Some(Ok(Message::Text(start))) => break start,
                    other => panic!("{other:?} instead of the start"),
                }
            };
            for answer in [
                Message::text(r#"{"type":"queued","queue_depth":0}"#),
                Message::binary("sample"),
                Message::text(r#"{"type":"done","audio_duration":1.0}"#),
            ] {
                backend.send(answer).await.unwrap();
            }
            backend.close(None).await.unwrap();
            // Read to the end: closing with Pongs unread would send a reset,
            // which can overtake the `done`.
            while let Some(Ok(_)) = backend.next().await {}
            start
        });
        let DispatchEvent::StreamCompleted(result) = report(ws, Some(request())).await else {
            panic!("the request was not taken");
        };
        let outcome = result.outcome;
        assert!(
            matches!(outcome, ForwardOutcome::Success { .. }),
            "{outcome:?}"
        );
        assert!(backend.await.unwrap().contains("hello"));
    }

    #[tokio::test]
    async fn idle_slot_that_floods_is_lost_as_failed() {
        for ping in [true, false] {
            let (ws, mut backend) = connection().await;
            let frame = match ping {
                true => Message::Ping("flood".into()),
                false => Message::Pong("flood".into()),
            };
            let flood =
                tokio::spawn(async move { while backend.send(frame.clone()).await.is_ok() {} });
            let loss = idle_loss(ws).await;
            assert!(matches!(loss, ConnectionLoss::Failed(_)), "{loss:?}");
            flood.await.unwrap();
        }
    }

    #[tokio::test]
    async fn refusal_text_is_kept_only_up_to_the_limit() {
        // An odd offset, so that the limit falls inside a character.
        let huge = format!("x{}", "é".repeat(2 << 20));
        let (ws, mut backend) = connection().await;
        let refusal = tokio::spawn(async move { backend.send(Message::text(huge)).await });
        let loss = idle_loss(ws).await;
        refusal.await.unwrap().unwrap();
        let ConnectionLoss::Failed(e) = loss else {
            panic!("{loss:?}");
        };
        assert!(e.starts_with("before start: xéé"));
        assert!(
            e.len() <= "before start: ".len() + MAX_DETAIL_BYTES,
            "{}",
            e.len()
        );
    }

    /// The backend stops reading and pings on, with a `start` of the largest
    /// size already waiting to be written.
    #[tokio::test]
    async fn unread_pongs_do_not_pile_up_without_limit() {
        const PIPE: usize = 1 << 16;
        const PINGS: usize = 20_000;
        let config = *connection().await.0.get_config();
        let (near, far) = tokio::io::duplex(PIPE);
        let mut ws = WebSocketStream::from_raw_socket(near, Role::Client, Some(config)).await;
        let start = 1 << 20;
        ws.feed(Message::text("x".repeat(start))).await.unwrap();

        let (mut far_rx, mut far_tx) = tokio::io::split(far);
        let ping = [&[0x89, 125][..], &[b'p'; 125]].concat();
        let pings = ping.repeat(PINGS);
        let (written, ()) = tokio::join!(far_tx.write_all(&pings), async {
            for _ in 0..PINGS {
                assert!(ws.next().await.unwrap().unwrap().is_ping());
            }
        });
        written.unwrap();

        // Everything that was waiting, now that the backend reads again.
        let mut waiting = Vec::new();
        let (read, ()) = tokio::join!(far_rx.read_to_end(&mut waiting), async {
            ws.flush().await.unwrap();
            drop(ws);
        });
        read.unwrap();
        assert!(waiting.len() > start, "the start did not fit");
        // One Pong more is held outside the buffer.
        let limit = MAX_WRITE_BUFFER + PIPE + 131;
        assert!(waiting.len() <= limit, "{}", waiting.len());
    }

    /// Each fragment is well below the limit.
    #[tokio::test]
    async fn fragmented_message_is_taken_only_up_to_the_limit() {
        const LIMIT: usize = 16 << 20;
        // The first is the size of the mock's chunks.
        for (size, taken) in [(76_800, true), (LIMIT, true), (LIMIT + 2, false)] {
            let (ws, mut backend) = connection().await;
            let backend = tokio::spawn(async move {
                assert!(backend.next().await.unwrap().unwrap().is_text());
                let fragment = |kind, last| {
                    let half = vec![0; size / 2];
                    Message::Frame(Frame::message(half, OpCode::Data(kind), last))
                };
                for frame in [
                    Message::text(r#"{"type":"queued","queue_depth":0}"#),
                    fragment(Data::Binary, false),
                    fragment(Data::Continue, true),
                    Message::text(r#"{"type":"done","audio_duration":1.0}"#),
                ] {
                    // Fails if the message was refused.
                    let _ = backend.send(frame).await;
                }
            });
            let (request, router) = routed_request();
            let DispatchEvent::StreamCompleted(result) = report(ws, Some(request)).await else {
                panic!("the request was not taken");
            };
            backend.await.unwrap();
            let as_expected = match result.outcome {
                ForwardOutcome::Success { .. } => taken,
                ForwardOutcome::BackendCrashed => !taken,
                _ => false,
            };
            assert!(as_expected, "{size}: {:?}", result.outcome);
            let heard: Vec<_> = waiting_audio(&router).iter().map(|c| c.len()).collect();
            assert_eq!(heard, vec![size; usize::from(taken)]);
        }
    }

    /// The mock refuses with an error, or with a plain close, right after the
    /// handshake. Nobody accepts the standby, if there is one: that is not waited
    /// for.
    #[tokio::test]
    async fn refusal_on_connect_is_never_announced() {
        let error = Some("Worker unavailable (restarting)");
        for (message, standby) in [(error, false), (None, false), (error, true), (None, true)] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let backend = async {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                if let Some(message) = message {
                    ws.send(Message::text(message)).await.unwrap();
                }
                ws.close(None).await.unwrap();
                while let Some(Ok(_)) = ws.next().await {}
            };
            let mut config = config(vec![addr]);
            let c = Arc::make_mut(&mut config);
            (c.standby, c.connect_timeout) = (standby, 6 * WAIT);
            let (tx, mut rx) = mpsc::channel(8);
            let name = addr.to_string().parse().unwrap();
            let connect = connect_task(name, one_lookup(), BackendId(0), 7, 0, config, tx);
            let both = async { tokio::join!(connect, backend) };
            let in_time = tokio::time::timeout(WAIT, both).await;
            in_time.expect("waits for the standby");
            let Some(DispatchEvent::ConnectionLost { loss, .. }) = rx.recv().await else {
                panic!("announced, {message:?}");
            };
            assert!(matches!(loss, ConnectionLoss::Failed(_)), "{loss:?}");
            assert!(rx.recv().await.is_none());
        }
    }

    /// The standby on, and a drain that ends only when the backend closes.
    fn with_standby(c: &mut Config) {
        (c.standby, c.drain_timeout) = (true, WAIT);
    }

    /// The backend is busy until its hang is over, or another connection ends.
    #[tokio::test]
    async fn standby_frees_a_backend_that_hangs() {
        for standby in [true, false] {
            // The first is longer than any helper waits.
            let hang = [Duration::from_millis(600), 6 * WAIT][usize::from(standby)];
            let mux = Mux::over_with(vec![spawn_mock_worker(hang).await], |c| {
                with_standby(c);
                c.standby = standby;
                c.hang_timeout = Duration::from_millis(300);
                c.max_retries = 0;
            })
            .await;
            mux.all_ready().await;
            let since = Instant::now();
            let mut client = TestClient::connect(mux.addr).await;
            client.start("s1", "hang").await;
            let s1 = client.finish(1).await.remove("s1").unwrap();
            assert_eq!(s1.terminal["type"], "error", "{:?}", s1.terminal);
            mux.all_ready().await;
            if standby {
                let seen = mux.backends[0].seen.lock().unwrap();
                assert_eq!((seen.accepted.len(), seen.closes), (4, 1), "refused");
            } else {
                assert!(since.elapsed() >= hang, "not busy: {:?}", since.elapsed());
            }
            client.start("s2", "word").await;
            let s2 = client.finish(1).await.remove("s2").unwrap();
            assert_eq!(s2.terminal["type"], "done", "{:?}", s2.terminal);
        }
    }

    /// Wait until backend 0 is announced ready, and tell the dispatcher.
    async fn announced(d: &mut Dispatcher) {
        let ready = next_report(d).await;
        let DispatchEvent::ConnectionEstablished { epoch, slot, .. } = ready else {
            panic!("not announced");
        };
        d.handle_connection_established(BackendId(0), epoch, slot);
    }

    /// The backend refuses this many tries to open the standby, for each slot. The
    /// third is the last.
    #[tokio::test]
    async fn slot_serves_and_is_replaced_with_a_standby_or_without() {
        for (refused, connects, has_standby) in
            [(0, 2, true), (1, 3, true), (2, 4, true), (3, 4, false)]
        {
            let script = move |n| match n % connects {
                n if (1..=refused).contains(&n) => OnAccept::Refuse("Worker busy"),
                _ => OnAccept::Serve,
            };
            let backend = spawn_scripted_backend(script).await;
            let mut config = config(vec![backend.addr]);
            with_standby(Arc::make_mut(&mut config));
            let mut d = Dispatcher::new(config, Arc::new(Metrics::new().unwrap()));
            d.spawn_reconnect_if_circuit_allows(BackendId(0));
            announced(&mut d).await;
            let seen = || {
                let seen = backend.seen.lock().unwrap();
                (seen.accepted.len(), seen.starts, seen.closes)
            };
            assert_eq!(seen(), (connects, 0, 0), "{refused} refused");

            d.handle_new_request(request());
            let DispatchEvent::StreamCompleted(result) = next_report(&mut d).await else {
                panic!("the request did not end, {refused} refused");
            };
            let outcome = &result.outcome;
            let served = matches!(outcome, ForwardOutcome::Success { .. });
            assert!(served && result.draining, "{outcome:?}");
            d.handle_stream_completed(result);
            let ended = next_report(&mut d).await;
            let DispatchEvent::DrainEnded { backend_id, epoch } = ended else {
                panic!("drain did not end, {refused} refused");
            };
            // The backend has seen the end of the standby, and no new connect.
            let closed = usize::from(has_standby);
            assert_eq!(seen(), (connects, 1, closed), "{refused} refused");
            d.handle_drain_ended(backend_id, epoch);
            announced(&mut d).await;
            assert_eq!(seen(), (2 * connects, 1, closed), "{refused} refused");
            let b = &d.backends[0];
            assert_eq!(b.state, BackendState::Ready);
            assert_eq!(b.reconnect_attempt, 0);
            assert_eq!(b.circuit.state(), CircuitState::Closed);
        }
    }

    /// The clock stands still but for what the test lets pass.
    #[tokio::test(start_paused = true)]
    async fn slot_does_not_wait_long_for_a_standby_that_gets_no_handshake() {
        hold_clock();
        let script = |n| match n % 2 {
            1 => OnAccept::NoHandshake,
            _ => OnAccept::Serve,
        };
        let backend = spawn_scripted_backend(script).await;
        let mut config = config(vec![backend.addr]);
        with_standby(Arc::make_mut(&mut config));
        let mut d = Dispatcher::new(config, Arc::new(Metrics::new().unwrap()));
        d.spawn_reconnect_if_circuit_allows(BackendId(0));
        let accepted = || backend.seen.lock().unwrap().accepted.len();
        busy_until(async || accepted() == 2).await;
        advance(Duration::from_millis(490)).await;
        settle().await;
        assert!(d.dispatch_rx.is_empty(), "the standby was given up early");
        advance(Duration::from_millis(20)).await;
        settle().await;
        assert!(!d.dispatch_rx.is_empty(), "still waits for the standby");
        announced(&mut d).await;
        assert_eq!(accepted(), 2);

        tokio::time::resume();
        d.handle_new_request(request());
        let DispatchEvent::StreamCompleted(result) = next_report(&mut d).await else {
            panic!("the request did not end");
        };
        let outcome = &result.outcome;
        let served = matches!(outcome, ForwardOutcome::Success { .. });
        assert!(served, "{outcome:?}");
        d.handle_stream_completed(result);
        let b = &d.backends[0];
        assert_eq!(b.reconnect_attempt, 0);
        assert_eq!(b.circuit.state(), CircuitState::Closed);
    }

    #[tokio::test]
    async fn standby_that_closes_during_a_request_does_not_disturb_it() {
        let (logs, _guard) = Logs::capture();
        let script = |n| match n {
            1 => OnAccept::CloseIdleAt("standby"),
            _ => OnAccept::Serve,
        };
        let mux = Mux::over_with(vec![spawn_scripted_backend(script).await], with_standby).await;
        mux.all_ready().await;
        let mut client = TestClient::connect(mux.addr).await;
        let text = "one until:go two";
        client.start("s1", text).await;
        mux.started(text).await;
        mux.release("standby");
        let noticed = |_: &_| !logs.lines("standby connection lost").is_empty();
        mux.backends[0].wait_for(noticed).await;
        assert_eq!(mux.health().await.backends[0].state, "busy");
        mux.release("go");
        let s1 = client.finish(1).await.remove("s1").unwrap();
        assert_eq!(s1.terminal["type"], "done", "{:?}", s1.terminal);
        assert_eq!(s1.words, ["one", "two"]);
        mux.all_ready().await;
        let seen = mux.backends[0].seen.lock().unwrap();
        assert_eq!((seen.accepted.len(), seen.starts, seen.closes), (4, 1, 0));
    }

    /// A slot of backend 0 that is ready, and the reports about it.
    async fn announced_slot(config: Arc<Config>) -> (WarmSlot, mpsc::Receiver<DispatchEvent>) {
        let (tx, mut rx) = mpsc::channel(8);
        let name = config.backend_addrs[0].clone();
        let task = connect_task(name, one_lookup(), BackendId(0), 7, 0, config, tx);
        tokio::spawn(task);
        let Some(DispatchEvent::ConnectionEstablished { slot, .. }) = rx.recv().await else {
            panic!("not announced");
        };
        (slot, rx)
    }

    /// The connection of the request itself is not drained after these ends.
    #[tokio::test]
    async fn hung_or_stopped_attempt_has_a_drain_only_with_a_standby() {
        for (standby, stopped) in [(true, false), (true, true), (false, false), (false, true)] {
            let backend = spawn_mock_worker(6 * WAIT).await;
            let mut config = config(vec![backend.addr]);
            let c = Arc::make_mut(&mut config);
            with_standby(c);
            c.standby = standby;
            c.hang_timeout = [Duration::from_millis(100), 6 * WAIT][usize::from(stopped)];
            let (slot, mut rx) = announced_slot(config).await;
            let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(None);
            let mut request = request();
            request.text = "hang".into();
            assert!(slot.send(SlotJob { request, cancel_rx }).is_ok());
            backend.wait_for(|seen| seen.starts == 1).await;
            // Dropping the sender stops the attempt.
            let _running = (!stopped).then_some(cancel_tx);
            let Some(DispatchEvent::StreamCompleted(result)) = rx.recv().await else {
                panic!("the attempt did not end");
            };
            match result.outcome {
                ForwardOutcome::BackendHung => assert!(!stopped),
                ForwardOutcome::Cancelled => assert!(stopped),
                other => panic!("{other:?}"),
            }
            assert_eq!(result.draining, standby);
            if standby {
                let ended = rx.recv().await;
                assert!(matches!(ended, Some(DispatchEvent::DrainEnded { .. })));
                assert_eq!(backend.seen.lock().unwrap().closes, 1);
            }
            assert!(rx.recv().await.is_none(), "one report too many");
        }
    }

    /// The connection of the request takes no `start`, so only the standby is left
    /// to be closed. Its backend answers the Close when it is read from again.
    #[tokio::test]
    async fn drain_after_an_unsent_start_ends_with_the_close_of_the_standby() {
        let (mut ws, _backend) = connection().await;
        ws.get_mut().shutdown().await.unwrap();
        let (standby, mut standby_backend) = connection().await;
        let (slot, job_rx) = oneshot::channel();
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(None);
        let request = request();
        assert!(slot.send(SlotJob { request, cancel_rx }).is_ok());
        let mut config = config(Vec::new());
        with_standby(Arc::make_mut(&mut config));
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(async move {
            let addr = "127.0.0.1:1".parse().unwrap();
            let standby = Some(standby);
            run_slot(ws, standby, job_rx, BackendId(0), &addr, 7, &config, tx).await;
        });

        let Some(DispatchEvent::StreamCompleted(result)) = rx.recv().await else {
            panic!("the attempt did not end");
        };
        let ForwardOutcome::SlotLost(ConnectionLoss::Closed(loss)) = &result.outcome else {
            panic!("{:?}", result.outcome);
        };
        assert!(loss.starts_with("send start: "), "{loss}");
        assert!(result.draining);
        let close = standby_backend.next().await;
        assert!(matches!(close, Some(Ok(Message::Close(_)))), "{close:?}");
        settle().await;
        assert!(rx.is_empty(), "the standby is not closed yet");
        assert!(standby_backend.next().await.is_none());
        drop(standby_backend);
        let ended = tokio::time::timeout(WAIT, rx.recv()).await.unwrap();
        assert!(matches!(
            ended,
            Some(DispatchEvent::DrainEnded { epoch: 7, .. })
        ));
        assert!(rx.recv().await.is_none(), "one report too many");
    }

    /// Neither backend reads. The clock moves only when everybody waits for it.
    #[tokio::test(start_paused = true)]
    async fn dropped_slot_closes_both_connections_at_the_same_time() {
        let (ws, backend) = connection().await;
        let (standby, standby_backend) = connection().await;
        let (slot, job_rx) = oneshot::channel();
        drop(slot);
        let config = config(Vec::new());
        let addr = "127.0.0.1:1".parse().unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let since = tokio::time::Instant::now();
        let standby = Some(standby);
        run_slot(ws, standby, job_rx, BackendId(0), &addr, 7, &config, tx).await;
        let (took, drain) = (since.elapsed(), config.drain_timeout);
        assert!(took >= drain && took < 2 * drain, "{took:?}");
        assert!(rx.recv().await.is_none(), "reported");
        for mut backend in [backend, standby_backend] {
            let close = backend.next().await;
            assert!(matches!(close, Some(Ok(Message::Close(_)))), "{close:?}");
        }
    }

    /// The dispatcher drops the slot, or its first connection is lost.
    #[tokio::test]
    async fn standby_is_answered_while_idle_and_closed_with_an_unused_slot() {
        for dropped in [true, false] {
            let script = |n| match n {
                0 => OnAccept::CloseIdleAt("lose"),
                _ => OnAccept::PingEvery(Duration::from_millis(60)),
            };
            let backend = spawn_scripted_backend(script).await;
            let mut config = config(vec![backend.addr]);
            with_standby(Arc::make_mut(&mut config));
            let (slot, mut rx) = announced_slot(config).await;
            backend.wait_for(|seen| seen.pongs > 0).await;
            if dropped {
                drop(slot);
            } else {
                backend.release("lose");
                let lost = rx.recv().await;
                let Some(DispatchEvent::ConnectionLost { draining, .. }) = lost else {
                    panic!("not reported as lost");
                };
                assert!(draining);
                let ended = rx.recv().await;
                assert!(matches!(ended, Some(DispatchEvent::DrainEnded { .. })));
            }
            let end = tokio::time::timeout(WAIT, rx.recv()).await;
            assert!(end.expect("task stuck").is_none(), "one report too many");
            let closes = backend.seen.lock().unwrap().closes;
            assert_eq!(closes, 1 + usize::from(dropped));
        }
    }

    /// The connect that opens the circuit is the first after the longest delay.
    #[test]
    fn circuit_opens_after_the_first_longest_backoff() {
        // The first connect is attempt 0.
        let last = FAILED_CONNECTS_TO_OPEN - 1;
        let longest = backoff_center_ms(u32::MAX);
        assert_eq!(backoff_center_ms(last), longest);
        assert!(backoff_center_ms(last - 1) < longest);
        // The 6 to 11 s its comment speaks of, with 25% jitter either way.
        assert_eq!((0..=last).map(backoff_center_ms).sum::<u64>(), 8850);
    }

    #[test]
    fn attempt_zero_is_immediate() {
        assert_eq!(backoff_for_attempt(0), Duration::ZERO);
    }

    #[test]
    fn schedule_is_monotonic_at_center() {
        // Compare a small backoff with a larger one over many samples;
        // statistical: the larger one should be larger more often than not.
        let mut larger_count = 0;
        let trials = 100;
        for _ in 0..trials {
            let small = backoff_for_attempt(1);
            let large = backoff_for_attempt(4);
            if large > small {
                larger_count += 1;
            }
        }
        assert!(
            larger_count >= trials * 9 / 10,
            "expected attempt 4 > attempt 1 in ≥90% of {trials} trials, got {larger_count}",
        );
    }

    #[test]
    fn caps_at_five_seconds_plus_jitter() {
        // Even at attempt 100, must not exceed 5000ms + 25% jitter = 6250ms.
        for _ in 0..50 {
            let b = backoff_for_attempt(100);
            assert!(
                b <= Duration::from_millis(6250),
                "attempt 100 backoff {b:?} exceeds cap+jitter",
            );
            assert!(
                b >= Duration::from_millis(3750),
                "attempt 100 backoff {b:?} below cap-jitter",
            );
        }
    }

    /// Backends that fail together call this within the same microsecond.
    #[test]
    fn jitter_is_spread_over_its_whole_range() {
        for center in [100, 250, 500, 5000] {
            let max = center / 4;
            let mut eighths = [0; 8];
            for _ in 0..1000 {
                let jitter = jitter_pct(center as u64, 25);
                assert!((-max..=max).contains(&jitter), "{jitter} for {center}");
                eighths[((jitter + max) * 8 / (2 * max + 1)) as usize] += 1;
            }
            // 125 each if it is even.
            assert!(eighths.iter().all(|n| *n > 50), "{center}: {eighths:?}");
        }
    }

    #[test]
    fn jitter_within_bounds() {
        for _ in 0..50 {
            let b = backoff_for_attempt(2);
            // center 250ms ± 25% = [187, 312]
            assert!(
                b >= Duration::from_millis(187) && b <= Duration::from_millis(313),
                "attempt 2 backoff {b:?} outside [187, 313]",
            );
        }
    }

    /// The scripted backend listens on 127.0.0.1 only, and `localhost` may be
    /// `::1` first.
    #[tokio::test]
    async fn backend_given_by_name_is_resolved_and_shown_by_that_name() {
        let backend = spawn_scripted_backend(|_| OnAccept::Serve).await;
        let name = format!("LocalHost:{}", backend.addr.port());
        let named = |c: &mut Config| c.backend_addrs = vec![name.parse().unwrap()];
        let mux = Mux::over_with(vec![backend], named).await;
        mux.all_ready().await;
        assert_eq!(mux.health().await.backends[0].addr, name);
        let scrape = prometheus::TextEncoder::new()
            .encode_to_string(&mux.metrics.registry.gather())
            .unwrap();
        let ready = format!("mux_backend_state{{backend=\"{name}\",state=\"ready\"}} 1");
        assert!(scrape.contains(&ready), "{scrape}");

        let mut client = TestClient::connect(mux.addr).await;
        client.start("s1", "one two").await;
        let s1 = client.finish(1).await.remove("s1").unwrap();
        assert_eq!(s1.terminal["type"], "done", "{:?}", s1.terminal);
    }

    /// Whether the name is unknown or its lookup takes too long.
    #[tokio::test]
    async fn name_that_does_not_resolve_is_a_failed_connect() {
        let mut config = config(Vec::new());
        Arc::make_mut(&mut config).backend_addrs = vec!["nosuch.invalid:9100".parse().unwrap()];
        let mut d = Dispatcher::new(config, Arc::new(Metrics::new().unwrap()));
        d.spawn_connect(BackendId(0));
        for failures in 1..=2 {
            let lost = tokio::time::timeout(WAIT, d.dispatch_rx.recv()).await;
            let Some(DispatchEvent::ConnectionLost { epoch, loss, .. }) = lost.unwrap() else {
                panic!("not reported as lost");
            };
            let ConnectionLoss::Failed(error) = &loss else {
                panic!("not a failed connect: {loss:?}");
            };
            let reasons = [
                "failed to lookup address",
                "connect timeout",
                "earlier lookup",
            ];
            assert!(reasons.iter().any(|r| error.contains(r)), "{error}");
            d.handle_connection_lost(BackendId(0), epoch, loss, false);
            let b = &d.backends[0];
            assert_eq!(b.state, BackendState::Connecting);
            assert_eq!(b.reconnect_attempt, failures, "no backoff");
            assert_eq!(b.circuit.state(), CircuitState::Closed);
        }
    }

    /// The next report to the dispatcher of a connect made or lost.
    async fn next_report(d: &mut Dispatcher) -> DispatchEvent {
        let event = tokio::time::timeout(WAIT, d.dispatch_rx.recv()).await;
        event.expect("no report").unwrap()
    }

    /// The system resolver may take longer than any connect timeout.
    #[tokio::test]
    async fn blocked_lookup_is_the_only_one_of_its_backend() {
        const STUCK: &str = "stuck.test:9100";
        const OTHER: &str = "other.test:9100";
        let backend = spawn_scripted_backend(|_| OnAccept::Serve).await;
        let addr = backend.addr;
        // Dropped at the latest when the test ends, so the runtime can end too.
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        fake_name(STUCK, move || {
            let _ = released.lock().unwrap().recv();
            vec![addr]
        });
        fake_name(OTHER, move || vec![addr]);

        let mut config = config(Vec::new());
        let c = Arc::make_mut(&mut config);
        c.backend_addrs = [STUCK, OTHER].map(|name| name.parse().unwrap()).into();
        c.connect_timeout = Duration::from_secs(1);
        let mut d = Dispatcher::new(config, Arc::new(Metrics::new().unwrap()));
        d.spawn_connect(BackendId(0));
        for failures in 1..=3 {
            let DispatchEvent::ConnectionLost { epoch, loss, .. } = next_report(&mut d).await
            else {
                panic!("not reported as lost");
            };
            let ConnectionLoss::Failed(error) = &loss else {
                panic!("not a failed connect: {loss:?}");
            };
            // The first one waited for the lookup, the others end at once.
            let expected = ["connect timeout", "earlier lookup"][usize::from(failures > 1)];
            assert!(error.contains(expected), "{failures}: {error}");
            assert_eq!(lookups(STUCK), 1);
            if failures == 3 {
                // Before the next attempt, so that this one finds it over.
                d.spawn_connect(BackendId(1));
                let other = next_report(&mut d).await;
                let DispatchEvent::ConnectionEstablished { backend_id, .. } = other else {
                    panic!("held up by the lookup of another backend");
                };
                assert_eq!((backend_id, lookups(OTHER)), (BackendId(1), 1));
                drop(release);
                let over = d.backends[0].lookup.acquire();
                drop(tokio::time::timeout(WAIT, over).await.unwrap().unwrap());
                d.handle_connection_lost(BackendId(0), epoch, loss, false);
                break;
            }
            d.handle_connection_lost(BackendId(0), epoch, loss, false);
            assert_eq!(d.backends[0].reconnect_attempt, failures, "no backoff");
        }
        let DispatchEvent::ConnectionEstablished { epoch, slot, .. } = next_report(&mut d).await
        else {
            panic!("not connected once the lookup was over");
        };
        d.handle_connection_established(BackendId(0), epoch, slot);
        assert_eq!(d.backends[0].state, BackendState::Ready);
        assert_eq!(lookups(STUCK), 2);
    }

    /// Accepts TCP, and answers each handshake for `host` with an HTTP error.
    async fn spawn_http_only(host: &'static str) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(tcp.read_u8().await.unwrap());
                }
                let request = String::from_utf8(request).unwrap();
                assert!(request.contains(&format!("Host: {host}\r\n")), "{request}");
                let answer = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";
                tcp.write_all(answer).await.unwrap();
            }
        });
        addr
    }

    #[tokio::test]
    async fn addresses_of_a_name_are_tried_until_one_does_the_handshake() {
        const NAME: &str = "Two.test:9100";
        let nobody: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let http_only = spawn_http_only(NAME).await;
        let backend = spawn_scripted_backend(|_| OnAccept::Serve).await;
        let addr = NAME.parse().unwrap();
        for first in [nobody, http_only] {
            let answer = vec![first, backend.addr];
            fake_name(NAME, move || answer.clone());
            let ws = open(&addr, &one_lookup()).await.expect("second not tried");
            let MaybeTlsStream::Plain(tcp) = ws.get_ref() else {
                unreachable!("not a plain connection");
            };
            assert_eq!(tcp.peer_addr().unwrap(), backend.addr);
            assert!(tcp.nodelay().unwrap());
            let named = |c: &mut Config| c.backend_addrs = vec![NAME.parse().unwrap()];
            Mux::over_with(Vec::new(), named).await.all_ready().await;
        }
        // In the resolver's order, and the last one gives the error.
        for (answer, http_error) in [([nobody, http_only], true), ([http_only, nobody], false)] {
            fake_name(NAME, move || answer.to_vec());
            let error = open(&addr, &one_lookup()).await.unwrap_err();
            assert_eq!(matches!(error, WsError::Http(_)), http_error, "{error}");
        }
        fake_name(NAME, Vec::new);
        assert!(open(&addr, &one_lookup()).await.is_err());
    }

    /// No retries, no drain and no queue timeout: a free backend serves, and a
    /// request that would have to wait for one ends at once. (The command line
    /// takes no queue timeout below 1 s, see `MAX_WAITING` in the router.) The
    /// backend fails the last request, which gets no second attempt.
    #[tokio::test]
    async fn no_retries_no_queueing_and_no_drain_still_serve() {
        let script = |n| match n {
            3 => OnAccept::ErrorAfter(1, "GPU on fire"),
            _ => OnAccept::Serve,
        };
        let mux = Mux::over_with(vec![spawn_scripted_backend(script).await], |c| {
            c.max_retries = 0;
            c.queue_timeout = Some(Duration::ZERO);
            c.drain_timeout = Duration::ZERO;
        })
        .await;
        let mut client = TestClient::connect(mux.addr).await;
        for gate in ["a", "b", "c"] {
            mux.all_ready().await;
            let text = format!("until:{gate} word");
            client.start("s1", &text).await;
            mux.started(&text).await;
            client.start("s2", "two").await;
            let s2 = client.finish(1).await.remove("s2").unwrap();
            let message = s2.terminal["message"].as_str().unwrap();
            assert!(message.contains("not dispatched"), "{message}");
            mux.release(gate);
            let s1 = client.finish(1).await.remove("s1").unwrap();
            assert_eq!(s1.terminal["type"], "done", "{:?}", s1.terminal);
        }
        mux.all_ready().await;
        client.start("s1", "one").await;
        let s1 = client.finish(1).await.remove("s1").unwrap();
        let message = &s1.terminal["message"];
        assert_eq!(message, "backend unavailable after 0 retries");
        assert_eq!(mux.backends[0].seen.lock().unwrap().starts, 4);
        let retries = mux.metrics.requests_total.with_label_values(&["retry"]);
        assert_eq!(retries.get(), 0);
    }
}
