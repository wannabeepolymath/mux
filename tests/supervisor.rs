//! The real binary, with and without its supervisor. See `src/supervisor.rs`.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::{accept_async, connect_async};

/// Longer than anything here takes, unless it hangs.
const WAIT: Duration = Duration::from_secs(8);

/// A port that nobody listens on.
fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn poll<T>(what: &str, limit: Duration, mut look: impl FnMut() -> Option<T>) -> T {
    let begin = Instant::now();
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(begin.elapsed() < limit, "not in {limit:?}: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The pids that `pgrep` prints.
fn pgrep(args: &[&str]) -> Vec<u32> {
    let out = Command::new("pgrep").args(args).output().unwrap();
    let pids = String::from_utf8(out.stdout).unwrap();
    pids.lines().map(|pid| pid.parse().unwrap()).collect()
}

fn kill(signal: &str, pid: u32) {
    let args = [signal, &pid.to_string()];
    let status = Command::new("kill").args(args).status().unwrap();
    assert!(status.success());
}

/// A started multiplexer. Kills all its processes when dropped.
struct Mux {
    process: Child,
    port: u16,
    metrics_port: u16,
}

impl Mux {
    fn start(flags: &[&str]) -> Self {
        Self::start_on(free_port(), free_port(), flags)
    }

    fn start_on(port: u16, backend: u16, flags: &[&str]) -> Self {
        let metrics_port = free_port();
        let process = Command::new(env!("CARGO_BIN_EXE_tts-multiplexer"))
            .args(["--bind", "127.0.0.1", "--port", &port.to_string()])
            .args(["--metrics-port", &metrics_port.to_string()])
            .args(["--backends", &format!("127.0.0.1:{backend}")])
            .args(flags)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            process,
            port,
            metrics_port,
        }
    }

    /// Found by the port, so also those that lost their parent.
    fn pattern(&self) -> String {
        format!("--port {} --metrics-port {}", self.port, self.metrics_port)
    }

    fn processes(&self) -> Vec<u32> {
        pgrep(&["-f", "--", &self.pattern()])
    }

    fn children(&self) -> Vec<u32> {
        pgrep(&["-P", &self.process.id().to_string()])
    }

    /// Waits for a worker that is not `old`.
    fn worker(&self, old: Option<u32>) -> u32 {
        poll("a new worker", WAIT, || {
            self.children().into_iter().find(|pid| Some(*pid) != old)
        })
    }

    /// What `/health` answers, if it does.
    fn health(&self) -> Option<String> {
        let mut http = TcpStream::connect(("127.0.0.1", self.metrics_port)).ok()?;
        http.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let request = "GET /health HTTP/1.1\r\nHost: mux\r\nConnection: close\r\n\r\n";
        http.write_all(request.as_bytes()).ok()?;
        let mut answer = String::new();
        http.read_to_string(&mut answer).ok()?;
        answer.contains("status").then_some(answer)
    }

    fn wait_healthy(&self, limit: Duration) {
        poll("an answer of /health", limit, || self.health());
    }

    fn exit_code(&mut self) -> Option<i32> {
        poll("the exit", WAIT, || self.process.try_wait().unwrap()).code()
    }

    /// All that was logged. Only for when no process is left that may log.
    fn log(&mut self) -> String {
        let mut log = String::new();
        let mut stdout = self.process.stdout.take().unwrap();
        stdout.read_to_string(&mut log).unwrap();
        log
    }

    fn assert_nothing_left(&self) {
        assert_eq!(self.processes(), []);
    }
}

impl Drop for Mux {
    fn drop(&mut self) {
        // The supervisor first, or it would start another worker.
        let _ = self.process.kill();
        let _ = self.process.wait();
        let all = ["-9", "-f", "--", &self.pattern()];
        let _ = Command::new("pkill").args(all).status();
    }
}

#[test]
fn killed_worker_is_replaced() {
    let mut mux = Mux::start(&[]);
    mux.wait_healthy(WAIT);
    let old = mux.worker(None);
    assert_eq!(mux.children(), [old]);
    let group = pgrep(&["-g", &old.to_string()]);
    assert_eq!(group, [old], "not in its own group");

    kill("-9", old);
    let killed = Instant::now();
    let new = mux.worker(Some(old));
    mux.wait_healthy(Duration::from_secs(2).saturating_sub(killed.elapsed()));
    assert_eq!(mux.children(), [new]);
    assert!(mux.process.try_wait().unwrap().is_none());
}

#[test]
fn client_that_comes_while_no_worker_runs_is_served_by_the_next() {
    let mux = Mux::start(&[]);
    let mut worker = None;
    // The pause after the last of them is 800 ms.
    for _ in 0..4 {
        worker = Some(mux.worker(worker));
        kill("-9", worker.unwrap());
    }
    poll("the end of the worker", WAIT, || {
        mux.children().is_empty().then_some(())
    });
    let mut client = TcpStream::connect(("127.0.0.1", mux.port)).unwrap();
    assert_eq!(mux.children(), [], "a worker was there");

    let upgrade = "GET /v1/ws/speech HTTP/1.1\r\nHost: mux\r\nConnection: Upgrade\r\n\
                   Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
                   Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
    client.write_all(upgrade.as_bytes()).unwrap();
    client.set_read_timeout(Some(WAIT)).unwrap();
    let mut answer = [0; 12];
    client.read_exact(&mut answer).unwrap();
    assert_eq!(&answer, b"HTTP/1.1 101");
}

#[test]
fn signal_ends_the_supervisor_and_the_worker_with_status_0() {
    for signal in ["-TERM", "-INT"] {
        let mut mux = Mux::start(&[]);
        mux.wait_healthy(WAIT);
        kill(signal, mux.process.id());
        assert_eq!(mux.exit_code(), Some(0), "{signal}");
        mux.assert_nothing_left();
    }
}

/// The backend takes a request and never answers, so only the second signal can
/// end the drain in time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_signal_is_forwarded_and_cuts_the_drain_short() {
    let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_port = backend.local_addr().unwrap().port();
    let (taken_tx, mut taken) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = backend.accept().await {
            let taken_tx = taken_tx.clone();
            tokio::spawn(async move {
                let mut ws = accept_async(tcp).await.unwrap();
                while let Some(Ok(message)) = ws.next().await {
                    if message.is_text() {
                        let _ = taken_tx.send(());
                    }
                }
            });
        }
    });

    let mut mux = Mux::start_on(free_port(), backend_port, &["--hang-timeout-secs", "60"]);
    mux.wait_healthy(WAIT);
    let url = format!("ws://127.0.0.1:{}/v1/ws/speech", mux.port);
    let (mut client, _) = connect_async(&url).await.unwrap();
    let start = r#"{"type":"start","stream_id":"a","text":"hello","speaker_id":0}"#;
    client.send(start.into()).await.unwrap();
    let request = tokio::time::timeout(WAIT, taken.recv()).await;
    request.expect("no request at the backend").unwrap();

    kill("-TERM", mux.process.id());
    poll("the drain", WAIT, || {
        mux.health().filter(|health| health.contains("draining"))
    });
    // The supervisor has closed its socket for clients as well. No more tries than
    // fit the backlog of 128: a full one refuses clients too.
    poll("a refused client", Duration::from_secs(1), || {
        TcpStream::connect(("127.0.0.1", mux.port)).err()
    });
    assert!(mux.process.try_wait().unwrap().is_none());

    kill("-TERM", mux.process.id());
    assert_eq!(mux.exit_code(), Some(1));
    mux.assert_nothing_left();
}

#[test]
fn worker_ends_when_its_supervisor_is_killed() {
    let mut mux = Mux::start(&[]);
    mux.wait_healthy(WAIT);
    let worker = mux.worker(None);
    kill("-9", mux.process.id());
    assert_eq!(mux.exit_code(), None);
    poll("the end of the worker", WAIT, || {
        (!mux.processes().contains(&worker)).then_some(())
    });
    mux.assert_nothing_left();
    let log = mux.log();
    assert!(log.contains("the supervisor is gone"), "{log}");
    assert!(log.contains("exited cleanly"), "{log}");
}

#[test]
fn port_that_is_taken_is_reported_once_with_status_1() {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let mut mux = Mux::start_on(port, free_port(), &[]);
    assert_eq!(mux.exit_code(), Some(1));
    mux.assert_nothing_left();
    let log = mux.log();
    assert_eq!(log.matches("failed to bind").count(), 1, "{log}");
    assert!(!log.contains("worker started"), "{log}");
}

#[test]
fn without_a_supervisor_there_is_one_process() {
    let mut mux = Mux::start(&["--no-supervisor"]);
    mux.wait_healthy(WAIT);
    assert_eq!(mux.processes(), [mux.process.id()]);
    assert_eq!(mux.children(), []);
    kill("-TERM", mux.process.id());
    assert_eq!(mux.exit_code(), Some(0));
}

#[test]
fn bad_flag_is_refused_with_status_2_before_a_worker_starts() {
    let mut mux = Mux::start(&["--max-connections", "0"]);
    assert_eq!(mux.exit_code(), Some(2));
    mux.assert_nothing_left();
    let log = mux.log();
    assert_eq!(log, "");
}

/// Only a supervisor sets the variable, but what it says is still checked.
#[test]
fn worker_without_its_sockets_exits_with_status_1() {
    for fds in ["", "3", "900,901"] {
        let out = Command::new(env!("CARGO_BIN_EXE_tts-multiplexer"))
            .args(["--backends", "127.0.0.1:1"])
            .env("TTS_MULTIPLEXER_LISTEN_FDS", fds)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{fds}");
        let log = String::from_utf8(out.stdout).unwrap();
        assert!(log.contains("TTS_MULTIPLEXER_LISTEN_FDS"), "{log}");
    }
}
