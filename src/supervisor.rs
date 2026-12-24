//! The process that the user starts, unless `--no-supervisor` is given. It binds
//! the listening sockets and runs the service in a child process, the worker,
//! which inherits them. A worker that is killed or crashes is replaced, and the
//! connections made in between wait in the backlog of the sockets. The supervisor
//! has no connection to a backend, so what kills all who have one spares it.
//!
//! A worker ignores SIGINT and SIGTERM. The supervisor writes one byte to its
//! standard input for each that it receives itself, so one that is sent to both
//! counts once, and none comes too early.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::ExitStatusExt;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use futures_util::stream::{self, Stream, StreamExt};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::config::Config;
use crate::shutdown::signals;

/// Tells a worker the descriptors of its two listening sockets, as `3,4`: the one
/// for clients, then the one for HTTP. Only a supervisor sets it.
pub const LISTEN_FDS: &str = "TTS_MULTIPLEXER_LISTEN_FDS";

/// The pause before a new worker, and what it grows to while they die early.
const MIN_RESTART_DELAY: Duration = Duration::from_millis(100);
const MAX_RESTART_DELAY: Duration = Duration::from_secs(5);

/// A worker that lived this long did not die early.
const STABLE_AFTER: Duration = Duration::from_secs(10);

/// The pause after a worker that `lived` so long. `last` is the pause before it.
fn restart_delay(last: Duration, lived: Duration) -> Duration {
    match lived < STABLE_AFTER {
        true => (last * 2).clamp(MIN_RESTART_DELAY, MAX_RESTART_DELAY),
        false => MIN_RESTART_DELAY,
    }
}

/// The status to exit with after the worker ended, or nothing if it has to be
/// replaced: a signal that is no part of a shutdown ended it.
fn final_status(worker: ExitStatus, shutting_down: bool) -> Option<i32> {
    worker.code().or(shutting_down.then_some(1))
}

/// Supervise workers until one exits or a shutdown is over. Returns the status to
/// exit with.
#[tokio::main(flavor = "current_thread")]
pub async fn run(config: &Config) -> i32 {
    supervise(config).await.unwrap_or_else(|e| {
        tracing::error!("{e}");
        1
    })
}

async fn supervise(config: &Config) -> Result<i32, String> {
    let (clients, http) = crate::bind_listeners(config).await?;
    let failed = |what| move |e: io::Error| format!("failed to {what}: {e}");
    let mut fds = Vec::new();
    for listener in [clients, http] {
        // Out of the runtime: only workers accept.
        let listener = listener.into_std().map_err(failed("release a listener"))?;
        set_cloexec(listener.as_raw_fd(), false).map_err(failed("share a listener"))?;
        fds.push(listener);
    }

    let exe = std::env::current_exe().map_err(failed("find the executable"))?;
    let mut worker = Command::new(exe);
    worker
        .args(std::env::args_os().skip(1))
        .env(
            LISTEN_FDS,
            format!("{},{}", fds[0].as_raw_fd(), fds[1].as_raw_fd()),
        )
        .stdin(Stdio::piped());
    // Before the exec, so that there is no moment at which one would end it.
    let ignore_signals = || {
        for kind in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: `SIG_IGN` is no handler that could be called.
            if unsafe { libc::signal(kind, libc::SIG_IGN) } == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    };
    // SAFETY: it calls only `signal`, which is safe between fork and exec, and
    // does not allocate.
    unsafe { worker.pre_exec(ignore_signals) };

    // From before the first worker, so that no signal leaves one behind.
    let mut signals = signals();
    let mut shutting_down = false;
    let mut delay = Duration::ZERO;
    loop {
        let started = Instant::now();
        match worker.spawn() {
            Ok(mut child) => {
                let pid = child.id();
                tracing::info!(pid, "worker started");
                // The worker takes its end for the end of this process, and
                // `wait` would close it.
                let mut stdin = child.stdin.take();
                let status = loop {
                    tokio::select! {
                        status = child.wait() => break status.map_err(failed("wait for the worker"))?,
                        _ = signals.next() => {
                            shutting_down = true;
                            // From now on it is for the worker to refuse clients.
                            fds.clear();
                            if let Some(stdin) = &mut stdin {
                                // It fails if the worker is gone, which `wait` tells.
                                let _ = stdin.write_all(b"\n").await;
                            }
                        }
                    }
                };
                if let Some(status) = final_status(status, shutting_down) {
                    return Ok(status);
                }
                let signal = status.signal();
                tracing::warn!(pid, signal, "worker was ended by a signal; restarting it");
            }
            // There was no pause yet, so it is the first.
            Err(e) if delay.is_zero() => return Err(format!("failed to start a worker: {e}")),
            Err(e) => tracing::error!("failed to start a worker: {e}"),
        }
        delay = restart_delay(delay, started.elapsed());
        tokio::select! {
            // The signal first: no worker is started after it.
            biased;
            // There is nothing to drain.
            _ = signals.next() => return Ok(0),
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

/// Set whether a descriptor is closed on exec. Fails if it is not open.
fn set_cloexec(fd: RawFd, on: bool) -> io::Result<()> {
    let flags = if on { libc::FD_CLOEXEC } else { 0 };
    // SAFETY: `F_SETFD` takes an int, and any `fd`: it fails for one not open.
    match unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// The two descriptors in the value of `LISTEN_FDS`: distinct, and none of the
/// standard streams.
fn parse_fds(value: &str) -> Option<(RawFd, RawFd)> {
    let (clients, http) = value.split_once(',')?;
    let (clients, http) = (clients.parse().ok()?, http.parse().ok()?);
    (clients > 2 && http > 2 && clients != http).then_some((clients, http))
}

/// In a worker: the listening sockets for clients and for HTTP that the supervisor
/// has bound, from the value of `LISTEN_FDS`.
pub fn inherited_listeners(value: &str) -> Result<(TcpListener, TcpListener), String> {
    let (clients, http) =
        parse_fds(value).ok_or_else(|| format!("invalid {LISTEN_FDS}: '{value}'"))?;
    let adopt =
        |fd| adopt(fd).map_err(|e| format!("{LISTEN_FDS}: {fd} is no listening socket: {e}"));
    Ok((adopt(clients)?, adopt(http)?))
}

/// Whether a descriptor is a TCP socket that listens. Fails if it is no socket.
fn listens(fd: RawFd) -> io::Result<bool> {
    // macOS has `SO_ACCEPTCONN` but does not let it be read. The first byte of what
    // it tells of a TCP socket is the state, and 1 is `TCPS_LISTEN`.
    #[cfg(target_vendor = "apple")]
    let (level, name) = (libc::IPPROTO_TCP, libc::TCP_CONNECTION_INFO);
    #[cfg(not(target_vendor = "apple"))]
    let (level, name) = (libc::SOL_SOCKET, libc::SO_ACCEPTCONN);
    let mut value = [0u8; size_of::<libc::c_int>()];
    let mut len = value.len() as libc::socklen_t;
    // SAFETY: the pointers are to `len` bytes and to `len`, which outlive the call.
    // It fails for an `fd` that is not open or no socket.
    match unsafe { libc::getsockopt(fd, level, name, value.as_mut_ptr().cast(), &mut len) } {
        0 if cfg!(target_vendor = "apple") => Ok(value[0] == 1),
        0 => Ok(value != [0; 4]),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Take over a socket that listens. Any other descriptor is left as it is: what
/// it belongs to may still use it.
fn adopt(fd: RawFd) -> io::Result<TcpListener> {
    if !listens(fd)? {
        return Err(io::Error::other("it does not listen"));
    }
    set_cloexec(fd, true)?;
    // SAFETY: it is open and listens, as `listens` has shown. This process has
    // opened no such socket itself, so it is the one that was passed on to it, and
    // `parse_fds` has seen to it that none is taken over twice.
    let listener = unsafe { std::net::TcpListener::from_raw_fd(fd) };
    listener.set_nonblocking(true)?;
    TcpListener::from_std(listener)
}

/// In a worker: what the supervisor wants, in place of signals. One item for each
/// byte in the `pipe`. The end of the pipe is the end of the supervisor. It counts
/// as an item only if no byte came before it: that began the shutdown, and a second
/// item would cut it short. The pipe is read on a thread, as the runtime cannot
/// stop a read of the standard input.
pub fn orders(
    mut pipe: impl io::Read + Send + 'static,
) -> impl Stream<Item = ()> + Send + Unpin + 'static {
    let (tx, mut rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let mut ordered = false;
        while pipe.read_exact(&mut [0]).is_ok() {
            ordered = true;
            let _ = tx.send(());
        }
        if !ordered {
            tracing::warn!("the supervisor is gone");
            let _ = tx.send(());
        }
    });
    // It must not end: whoever waits for the next item would take that for one.
    stream::poll_fn(move |cx| rx.poll_recv(cx)).chain(stream::pending())
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::fd::IntoRawFd;

    use super::*;

    #[test]
    fn restart_delay_doubles_while_workers_die_early() {
        let mut delay = Duration::ZERO;
        let early = STABLE_AFTER - Duration::from_millis(1);
        for ms in [100, 200, 400, 800, 1600, 3200, 5000, 5000] {
            delay = restart_delay(delay, early);
            assert_eq!(delay, Duration::from_millis(ms));
        }
        delay = restart_delay(delay, STABLE_AFTER);
        assert_eq!(delay, MIN_RESTART_DELAY);
        assert_eq!(restart_delay(delay, early), 2 * MIN_RESTART_DELAY);
    }

    #[test]
    fn only_a_signal_outside_a_shutdown_leads_to_a_restart() {
        let exited = |code| ExitStatus::from_raw(code << 8);
        for code in [0, 1, 101] {
            for shutting_down in [false, true] {
                assert_eq!(final_status(exited(code), shutting_down), Some(code));
            }
        }
        for signal in [libc::SIGKILL, libc::SIGSEGV, libc::SIGABRT, libc::SIGTERM] {
            assert_eq!(final_status(ExitStatus::from_raw(signal), false), None);
            assert_eq!(final_status(ExitStatus::from_raw(signal), true), Some(1));
        }
    }

    #[test]
    fn descriptors_are_two_distinct_numbers_above_the_standard_streams() {
        assert_eq!(parse_fds("3,14"), Some((3, 14)));
        for value in ["", "3", "3,", "3,4,5", "3,x", "3, 4", "-1,3", "2,3", "3,3"] {
            assert_eq!(parse_fds(value), None, "{value}");
        }
    }

    #[tokio::test]
    async fn adopted_socket_keeps_its_port_and_what_waits_for_it() {
        // Blocking, which tokio would refuse.
        let bound = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = bound.local_addr().unwrap();
        let client = std::net::TcpStream::connect(addr).unwrap();
        let adopted = adopt(bound.into_raw_fd()).unwrap();
        assert_eq!(adopted.local_addr().unwrap(), addr);
        let (_, peer) = adopted.accept().await.unwrap();
        assert_eq!(peer, client.local_addr().unwrap());
    }

    #[tokio::test]
    async fn descriptor_that_is_no_listening_socket_is_refused_and_left_open() {
        let file = std::fs::File::open("/dev/null").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let bound = tokio::net::TcpSocket::new_v4().unwrap();
        bound.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        for fd in [file.as_raw_fd(), client.as_raw_fd(), bound.as_raw_fd()] {
            assert!(adopt(fd).is_err());
            set_cloexec(fd, true).expect("it was closed");
        }
        let not_open = RawFd::MAX;
        let error = inherited_listeners(&format!("{not_open},3")).unwrap_err();
        assert!(error.contains(&not_open.to_string()), "{error}");
    }

    #[tokio::test]
    async fn each_byte_is_an_order_and_the_end_is_one_only_without_any() {
        for (bytes, orders_seen) in [(0, 1), (1, 1), (2, 2)] {
            let mut orders = orders(io::repeat(0).take(bytes));
            for _ in 0..orders_seen {
                orders.next().await.unwrap();
            }
            let more = tokio::time::timeout(Duration::from_millis(50), orders.next());
            assert!(more.await.is_err());
        }
    }
}
