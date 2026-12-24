//! The real binary, with and without its supervisor. See `src/supervisor.rs`.
#![cfg(unix)]

use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, accept_async, connect_async};

const BIN: &str = env!("CARGO_BIN_EXE_tts-multiplexer");

/// Longer than anything here takes, unless it hangs.
const WAIT: Duration = Duration::from_secs(8);

/// Nobody listens there.
const NO_BACKEND: u16 = 1;

/// Fails also if what is looked for comes, but after the `limit`.
fn poll<T>(what: &str, limit: Duration, mut look: impl FnMut() -> Option<T>) -> T {
    let begin = Instant::now();
    loop {
        let found = look();
        assert!(begin.elapsed() < limit, "not in {limit:?}: {what}");
        if let Some(found) = found {
            return found;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// With one `kill`, so that all get it at the same moment. A negative number is a
/// process group.
fn kill(signal: &str, pids: &[i64]) {
    let pids = pids.iter().map(i64::to_string);
    let mut kill = Command::new("kill");
    let status = kill.args(["-s", signal, "--"]).args(pids).status();
    assert!(status.unwrap().success());
}

fn children(pid: u32) -> Vec<u32> {
    let out = Command::new("pgrep")
        .args(["-P", &pid.to_string()])
        .output();
    let pids = String::from_utf8(out.unwrap().stdout).unwrap();
    pids.lines().map(|pid| pid.parse().unwrap()).collect()
}

/// Whether it still runs. The name is for a pid that is another's by now.
fn runs(pid: u32) -> bool {
    let args = ["-o", "stat=", "-o", "command=", "-p", &pid.to_string()];
    let out = Command::new("ps").args(args).output().unwrap();
    let line = String::from_utf8_lossy(&out.stdout).into_owned();
    line.contains("tts-multiplexer") && !line.trim_start().starts_with('Z')
}

fn connect(port: u16) -> io::Result<TcpStream> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_secs(1))
}

fn command(program: &str, port: u16, backend: u16, flags: &[&str]) -> Command {
    let mut command = Command::new(program);
    command
        .args(["--bind", "127.0.0.1", "--port", &port.to_string()])
        .args(["--metrics-port", "0"])
        .args(["--backends", &format!("127.0.0.1:{backend}")])
        .args(flags);
    command
}

/// A started multiplexer. Kills all its processes when dropped.
struct Mux {
    process: Child,
    /// The lines that all its processes have printed.
    log: Arc<Mutex<String>>,
    /// Ends when none of them is left that could print any more.
    reader: JoinHandle<()>,
}

impl Mux {
    fn start(flags: &[&str]) -> Self {
        Self::spawn(command(BIN, 0, NO_BACKEND, flags))
    }

    fn spawn(mut command: Command) -> Self {
        // One at a time. Between the creation of a pipe and the flag that closes it
        // on exec, a process that another test starts would inherit it.
        static ONE: Mutex<()> = Mutex::new(());
        let one = ONE.lock().unwrap();
        let (output, writer) = io::pipe().unwrap();
        let process = command
            .env("NO_COLOR", "1")
            // The ports and the workers are read from lines at this level.
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(writer.try_clone().unwrap())
            .stderr(writer)
            .spawn()
            .unwrap();
        drop(one);
        // It holds the write end.
        drop(command);
        let log = Arc::new(Mutex::new(String::new()));
        let lines = log.clone();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                *lines.lock().unwrap() += &(line + "\n");
            }
        });
        Self {
            process,
            log,
            reader,
        }
    }

    fn pid(&self) -> i64 {
        self.process.id().into()
    }

    fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    fn logged(&self, text: &str) -> usize {
        self.log().matches(text).count()
    }

    fn wait_log(&self, text: &str, times: usize) {
        poll(text, WAIT, || (self.logged(text) >= times).then_some(()));
    }

    /// The port that one of the servers says it listens on.
    fn port(&self, server: &str) -> u16 {
        let text = format!("{server} listening on 127.0.0.1:");
        poll(&text, WAIT, || {
            let log = self.log();
            let (_, port) = log.split_once(&text)?;
            port.split([' ', '\n']).next()?.parse().ok()
        })
    }

    fn client_port(&self) -> u16 {
        self.port("WebSocket server")
    }

    /// The pids of all workers so far, the last one last.
    fn workers(&self) -> Vec<u32> {
        let log = self.log();
        let started = log.lines().filter(|line| line.contains("worker started"));
        let pid = |line: &str| line.rsplit_once("pid=").unwrap().1.parse().unwrap();
        started.map(pid).collect()
    }

    fn wait_worker(&self, nth: usize) -> i64 {
        self.wait_log("worker started", nth);
        self.workers()[nth - 1].into()
    }

    /// Kills one worker after the other, so many. The pause after the 4th is 800 ms.
    fn kill_workers(&self, n: usize) {
        for nth in 1..=n {
            kill("KILL", &[self.wait_worker(nth)]);
        }
        self.wait_log("restarting it", n);
    }

    /// What `/health` answers, if it does.
    fn health(&self, port: u16) -> Option<String> {
        let mut http = connect(port).ok()?;
        http.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let request = "GET /health HTTP/1.1\r\nHost: mux\r\nConnection: close\r\n\r\n";
        http.write_all(request.as_bytes()).ok()?;
        let mut answer = String::new();
        http.read_to_string(&mut answer).ok()?;
        answer.contains("status").then_some(answer)
    }

    /// Returns the port of `/health`, once it answers.
    fn wait_healthy(&self) -> u16 {
        let port = self.port("HTTP server");
        poll("an answer of /health", WAIT, || self.health(port));
        port
    }

    /// Waits for the end of the process that was started.
    fn exit(&mut self) -> ExitStatus {
        poll("the exit", WAIT, || self.process.try_wait().unwrap())
    }

    /// Waits for the end of all others.
    fn wait_nothing_left(&self, limit: Duration) {
        poll("the end of all processes", limit, || {
            let gone = self.reader.is_finished() && !self.workers().into_iter().any(runs);
            gone.then_some(())
        });
    }
}

impl Drop for Mux {
    fn drop(&mut self) {
        // The supervisor first, or it would start another worker. One that is not
        // in the log yet ends without it.
        let _ = self.process.kill();
        let _ = self.process.wait();
        for pid in self.workers().into_iter().filter(|pid| runs(*pid)) {
            let mut kill = Command::new("kill");
            // It may have ended since.
            let _ = kill.args(["-9", &pid.to_string()]).output();
        }
        if std::thread::panicking() {
            eprintln!("{}", self.log());
        } else {
            self.wait_nothing_left(WAIT);
        }
    }
}

type Client = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// A multiplexer with a request that its backend has taken, and the client of it.
/// The backend answers when it is told to.
async fn mux_with_request(change: impl FnOnce(&mut Command)) -> (Mux, Client, oneshot::Sender<()>) {
    let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = backend.local_addr().unwrap().port();
    let (taken_tx, mut taken) = mpsc::unbounded_channel();
    let (answer_tx, answer_rx) = oneshot::channel();
    let answer_rx = Arc::new(Mutex::new(Some(answer_rx)));
    tokio::spawn(async move {
        while let Ok((tcp, _)) = backend.accept().await {
            let (taken_tx, answer_rx) = (taken_tx.clone(), answer_rx.clone());
            tokio::spawn(async move {
                let mut ws = accept_async(tcp).await.unwrap();
                // Of the two connections, the standby gets no text.
                while let Some(Ok(message)) = ws.next().await {
                    if !message.is_text() {
                        continue;
                    }
                    taken_tx.send(()).unwrap();
                    let answer = answer_rx.lock().unwrap().take().unwrap();
                    if answer.await.is_err() {
                        return;
                    }
                    let queued = r#"{"type":"queued","queue_depth":0}"#;
                    let done = r#"{"type":"done","audio_duration":0.1}"#;
                    for message in [queued.into(), Message::binary(vec![0; 640]), done.into()] {
                        ws.send(message).await.unwrap();
                    }
                }
            });
        }
    });

    let mut command = command(BIN, 0, port, &["--hang-timeout-secs", "60"]);
    change(&mut command);
    let mux = Mux::spawn(command);
    let url = format!("ws://127.0.0.1:{}/v1/ws/speech", mux.client_port());
    let connected = tokio::time::timeout(WAIT, connect_async(&url)).await;
    let (mut client, _) = connected.expect("no handshake").unwrap();
    let start = r#"{"type":"start","stream_id":"a","text":"hello","speaker_id":0}"#;
    client.send(start.into()).await.unwrap();
    let request = tokio::time::timeout(WAIT, taken.recv()).await;
    request.expect("no request at the backend").unwrap();
    (mux, client, answer_tx)
}

#[test]
fn killed_worker_is_replaced() {
    let mut mux = Mux::start(&[]);
    let port = mux.wait_healthy();
    let old = mux.wait_worker(1);
    assert_eq!(children(mux.process.id()), mux.workers());

    kill("KILL", &[old]);
    // The old one is dead, so whatever answers is new.
    let limit = Duration::from_secs(2);
    poll("an answer of the new worker", limit, || mux.health(port));
    assert_ne!(mux.wait_worker(2), old);
    assert_eq!(children(mux.process.id()), mux.workers()[1..]);
    assert!(mux.process.try_wait().unwrap().is_none());
}

#[test]
fn client_that_comes_while_no_worker_runs_is_served_by_the_next() {
    let mux = Mux::start(&[]);
    let port = mux.client_port();
    mux.kill_workers(4);
    let mut client = connect(port).unwrap();
    assert_eq!(mux.workers().len(), 4, "a worker was there");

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
fn signal_while_no_worker_runs_ends_the_supervisor() {
    let mut mux = Mux::start(&[]);
    mux.kill_workers(4);
    kill("TERM", &[mux.pid()]);
    assert_eq!(mux.exit().code(), Some(0));
    mux.wait_nothing_left(WAIT);
    assert_eq!(mux.workers().len(), 4);
}

#[test]
fn signal_ends_the_supervisor_and_the_worker_with_status_0() {
    for signal in ["TERM", "INT"] {
        let mut mux = Mux::start(&[]);
        mux.wait_healthy();
        kill(signal, &[mux.pid()]);
        assert_eq!(mux.exit().code(), Some(0), "{signal}");
        mux.wait_nothing_left(WAIT);
    }
}

/// The worker has not even got to its `main`.
#[test]
fn signal_right_after_the_start_ends_with_status_0() {
    let mut mux = Mux::start(&[]);
    mux.wait_worker(1);
    kill("TERM", &[mux.pid()]);
    assert_eq!(mux.exit().code(), Some(0));
    mux.wait_nothing_left(WAIT);
    assert_eq!(mux.logged("exited cleanly"), 1);
}

#[test]
fn signal_to_the_worker_alone_does_nothing() {
    let mux = Mux::start(&[]);
    let port = mux.wait_healthy();
    for signal in ["TERM", "INT"] {
        kill(signal, &[mux.wait_worker(1)]);
    }
    // It would drain and be gone well before this is over.
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(30));
        let health = mux.health(port).expect("no answer");
        assert!(!health.contains("draining"), "{health}");
    }
    assert_eq!(mux.workers().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_to_both_processes_counts_once() {
    let (mut mux, mut client, answer) = mux_with_request(|_| {}).await;
    kill("TERM", &[mux.wait_worker(1), mux.pid()]);
    mux.wait_log("starting graceful drain", 1);
    // Time for a second signal to cut the drain short.
    tokio::time::sleep(Duration::from_millis(300)).await;
    answer.send(()).unwrap();
    let done = async {
        while let Some(Ok(message)) = client.next().await {
            if message.to_text().is_ok_and(|text| text.contains("done")) {
                return true;
            }
        }
        false
    };
    let done = tokio::time::timeout(WAIT, done).await;
    assert_eq!(done, Ok(true), "the request was not completed");
    assert_eq!(mux.exit().code(), Some(0));
    mux.wait_nothing_left(WAIT);
    assert_eq!(mux.logged("starting graceful drain"), 1);
    assert_eq!(mux.logged("cut short"), 0);
}

/// The backend never answers, so only the second signal can end the drain in time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_signal_cuts_the_drain_short() {
    let (mut mux, _client, _answer) = mux_with_request(|_| {}).await;
    let port = mux.client_port();
    kill("TERM", &[mux.pid()]);
    mux.wait_log("accept loop closing", 1);
    // The supervisor has closed its socket for clients as well. No more tries than
    // fit the backlog of 128: a full one refuses clients too.
    poll("a refused client", Duration::from_secs(1), || {
        let error = connect(port).err()?;
        (error.kind() == ErrorKind::ConnectionRefused).then_some(())
    });
    assert!(mux.process.try_wait().unwrap().is_none());

    kill("TERM", &[mux.pid()]);
    assert_eq!(mux.exit().code(), Some(1));
    mux.wait_nothing_left(WAIT);
    assert_eq!(mux.logged("cut short by a second signal"), 2);
}

/// As when the terminal is closed. The backend never answers, so a worker that
/// drains would stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hangup_ends_the_whole_group_at_once() {
    let own_group = |command: &mut Command| {
        command.process_group(0);
    };
    let (mut mux, _client, _answer) = mux_with_request(own_group).await;
    kill("HUP", &[-mux.pid()]);
    assert_eq!(mux.exit().signal(), Some(1));
    mux.wait_nothing_left(Duration::from_secs(2));
}

#[test]
fn worker_ends_when_its_supervisor_is_killed() {
    let mut mux = Mux::start(&[]);
    mux.wait_healthy();
    kill("KILL", &[mux.pid()]);
    assert_eq!(mux.exit().signal(), Some(9));
    mux.wait_nothing_left(WAIT);
    for text in ["the supervisor is gone", "exited cleanly"] {
        assert_eq!(mux.logged(text), 1, "{text}");
    }
}

#[test]
fn port_that_is_taken_is_reported_once_with_status_1() {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let mut mux = Mux::spawn(command(BIN, port, NO_BACKEND, &[]));
    assert_eq!(mux.exit().code(), Some(1));
    mux.wait_nothing_left(WAIT);
    assert_eq!(mux.logged("failed to bind"), 1);
    assert_eq!(mux.workers(), []);
}

/// The limit is on the processes of the user, who has more than one already. Root
/// has no such limit.
#[test]
fn first_worker_that_cannot_be_started_is_a_startup_error() {
    let limited = "[ $EUID != 0 ] && ulimit -u 1 || exit 77; exec \"$0\" \"$@\"";
    let mut bash = Command::new("bash");
    bash.args(["-c", limited, BIN]);
    bash.args(command(BIN, 0, NO_BACKEND, &[]).get_args());
    let mut mux = Mux::spawn(bash);
    let code = mux.exit().code();
    if code == Some(77) {
        return eprintln!("skipped: the limit could not be set");
    }
    assert_eq!(code, Some(1));
    mux.wait_nothing_left(WAIT);
    assert_eq!(mux.logged("failed to start a worker"), 1);
    assert_eq!(mux.workers(), []);
}

#[test]
fn without_a_supervisor_there_is_one_process() {
    let mut mux = Mux::start(&["--no-supervisor"]);
    mux.wait_healthy();
    assert_eq!(children(mux.process.id()), []);
    kill("TERM", &[mux.pid()]);
    assert_eq!(mux.exit().code(), Some(0));
    mux.wait_nothing_left(WAIT);
    assert_eq!(mux.workers(), []);
}

#[test]
fn bad_flag_is_refused_with_status_2_before_a_worker_starts() {
    let mut mux = Mux::start(&["--max-connections", "0"]);
    assert_eq!(mux.exit().code(), Some(2));
    mux.wait_nothing_left(WAIT);
    assert_eq!(mux.workers(), []);
    assert_eq!(mux.logged("--max-connections"), 1);
}

/// Only a supervisor sets the variable, but what it says is still checked.
#[test]
fn worker_without_its_sockets_exits_with_status_1() {
    for fds in ["", "3", "900,901"] {
        let mut worker = command(BIN, 0, NO_BACKEND, &[]);
        worker.env("TTS_MULTIPLEXER_LISTEN_FDS", fds);
        let mut mux = Mux::spawn(worker);
        assert_eq!(mux.exit().code(), Some(1), "{fds}");
        mux.wait_nothing_left(WAIT);
        assert_eq!(mux.logged("TTS_MULTIPLEXER_LISTEN_FDS"), 1);
    }
}
