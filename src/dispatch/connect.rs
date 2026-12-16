use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::MaybeTlsStream;
use tokio_tungstenite::tungstenite::Message;

use super::DispatchEvent;
use crate::backend::{BackendWs, ConnectionLoss, SlotJob};
use crate::config::Config;
use crate::forward::{self, ForwardOutcome, ForwardResult};
use crate::metrics::Metrics;
use crate::types::BackendId;

/// Compute the reconnect backoff for a given attempt number.
///
/// Attempt 0 is the immediate first try (no delay). Subsequent attempts
/// follow an exponential schedule with ±25% jitter, capped at 5s.
///
/// Schedule (center values, before jitter):
///   0 → 0ms,  1 → 100ms,  2 → 250ms,  3 → 500ms,
///   4 → 1000ms, 5 → 2000ms, 6+ → 5000ms (capped)
pub fn backoff_for_attempt(attempt: u32) -> Duration {
    if attempt == 0 {
        return Duration::ZERO;
    }
    let center_ms: u64 = match attempt {
        1 => 100,
        2 => 250,
        3 => 500,
        4 => 1000,
        5 => 2000,
        _ => 5000,
    };
    let jitter_ms = jitter_pct(center_ms, 25);
    Duration::from_millis(center_ms.saturating_add_signed(jitter_ms))
}

/// Symmetric jitter: returns a value in [-pct%, +pct%] of `center_ms`.
fn jitter_pct(center_ms: u64, pct: u64) -> i64 {
    use std::time::SystemTime;
    let max = (center_ms * pct / 100) as i64;
    if max == 0 {
        return 0;
    }
    // Cheap pseudo-random based on nanos (good enough for jitter — we don't
    // need cryptographic quality here).
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as i64)
        .unwrap_or(0);
    (nanos % (2 * max + 1)) - max
}

/// How long a new connection is watched before it is announced ready. A
/// backend that is busy or restarting accepts, sends an `error` and closes
/// straight away; this only has to outlast that.
const SETTLE_WINDOW: Duration = Duration::from_millis(10);

/// Own one connection to a backend for its whole life: connect, announce the
/// warm slot, keep the idle connection alive, then run the one request it gets.
/// Reports exactly one of `ConnectionLost` (it never got a request) and
/// `StreamCompleted` (it did), unless the dispatcher dropped the slot.
///
/// `attempt` controls the backoff delay (0 = immediate, higher = exponential).
/// `epoch` is echoed in every report about the connection.
pub async fn connect_task(
    addr: SocketAddr,
    backend_id: BackendId,
    epoch: u64,
    attempt: u32,
    config: Arc<Config>,
    metrics: Arc<Metrics>,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
) {
    let backoff = backoff_for_attempt(attempt);
    if !backoff.is_zero() {
        tokio::time::sleep(backoff).await;
    }

    let url = format!("ws://{addr}/v1/ws/speech");
    let connect = tokio_tungstenite::connect_async(&url);
    let error = match tokio::time::timeout(config.connect_timeout, connect).await {
        Ok(Ok((mut ws, _resp))) => {
            // Disable Nagle for low TTFC.
            nodelay_backend_stream(ws.get_ref());
            let settle = tokio::time::timeout(SETTLE_WINDOW, watch_idle(&mut ws));
            let Ok(loss) = settle.await else {
                let (slot, job_rx) = oneshot::channel();
                let ready = DispatchEvent::ConnectionEstablished {
                    backend_id,
                    epoch,
                    slot,
                };
                let _ = dispatch_tx.send(ready).await;
                run_slot(ws, job_rx, backend_id, epoch, &config, metrics, dispatch_tx).await;
                return;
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
    };
    let _ = dispatch_tx.send(lost).await;
}

/// Hold a warm connection until it gets a request, and run that; or until it is
/// lost, and report that.
async fn run_slot(
    mut ws: BackendWs,
    mut job_rx: oneshot::Receiver<SlotJob>,
    backend_id: BackendId,
    epoch: u64,
    config: &Config,
    metrics: Arc<Metrics>,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
) {
    let job = tokio::select! {
        // The socket first: a loss that is already visible beats a request.
        biased;
        loss = watch_idle(&mut ws) => {
            // Closing the channel settles the race with a dispatch: either the
            // job is already here and goes back, or the dispatcher's send fails.
            job_rx.close();
            let report = match job_rx.try_recv() {
                Ok(job) => DispatchEvent::StreamCompleted(ForwardResult::new(
                    backend_id,
                    job.request,
                    ForwardOutcome::SlotLost(loss),
                )),
                Err(_) => DispatchEvent::ConnectionLost { backend_id, epoch, loss },
            };
            let _ = dispatch_tx.send(report).await;
            forward::drain_close(&mut ws, config.drain_timeout).await;
            return;
        }
        job = &mut job_rx => job,
    };
    let Ok(SlotJob { request, cancel_rx }) = job else {
        // The dispatcher dropped the slot, or is gone itself.
        forward::active_close(&mut ws, config.drain_timeout).await;
        return;
    };

    let result = forward::run_forwarding(
        backend_id,
        ws,
        request,
        config.hang_timeout,
        config.drain_timeout,
        cancel_rx,
        metrics,
        dispatch_tx.clone(),
    )
    .await;
    let _ = dispatch_tx
        .send(DispatchEvent::StreamCompleted(result))
        .await;
}

/// Read a connection that has no request yet until it is lost. Reading is also
/// what answers a Ping: tungstenite queues the Pong and writes it on the next
/// read. Cancel-safe.
async fn watch_idle(ws: &mut BackendWs) -> ConnectionLoss {
    loop {
        return match ws.next().await {
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Ok(Message::Text(text))) => {
                ConnectionLoss::Failed(format!("before start: {text}"))
            }
            Some(Ok(Message::Close(_))) | None => {
                ConnectionLoss::Closed("closed by backend".into())
            }
            Some(Ok(_)) => ConnectionLoss::Failed("before start: binary frame".into()),
            Some(Err(e)) => ConnectionLoss::Closed(format!("ws error: {e}")),
        };
    }
}

fn nodelay_backend_stream(stream: &MaybeTlsStream<TcpStream>) {
    if let MaybeTlsStream::Plain(tcp) = stream {
        let _ = tcp.set_nodelay(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{OnAccept, config, request, spawn_scripted_backend};

    /// Both ends of the hand-off race, on a socket whose close has already
    /// arrived: the task must notice it before it sends `start`.
    #[tokio::test]
    async fn slot_found_dead_reports_the_job_if_it_has_one_and_the_loss_if_not() {
        for with_job in [true, false] {
            let idle = OnAccept::CloseIdleAfter(Duration::from_millis(1));
            let backend = spawn_scripted_backend(move |_| idle).await;
            let url = format!("ws://{}/v1/ws/speech", backend.addr);
            let (ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;

            let (slot, job_rx) = oneshot::channel::<SlotJob>();
            let (_cancel_tx, cancel_rx) = oneshot::channel();
            let mut request = request();
            request.retries_remaining = 2;
            let request_id = request.request_id;
            if with_job {
                assert!(slot.send(SlotJob { request, cancel_rx }).is_ok());
            }
            let config = config(vec![backend.addr]);
            let metrics = Arc::new(Metrics::new().unwrap());
            let (tx, mut rx) = mpsc::channel(8);
            run_slot(ws, job_rx, BackendId(0), 7, &config, metrics, tx).await;

            match rx.recv().await.unwrap() {
                DispatchEvent::StreamCompleted(r) if with_job => {
                    let lost = ForwardOutcome::SlotLost(ConnectionLoss::Closed(String::new()));
                    let same = std::mem::discriminant(&lost) == std::mem::discriminant(&r.outcome);
                    assert!(same, "{:?}", r.outcome);
                    let request = r.into_request();
                    assert_eq!(request.request_id, request_id);
                    assert_eq!(request.retries_remaining, 2);
                    assert!(request.tried_backends.is_empty());
                }
                DispatchEvent::ConnectionLost { epoch, loss, .. } if !with_job => {
                    assert_eq!(epoch, 7);
                    assert!(matches!(loss, ConnectionLoss::Closed(_)), "{loss:?}");
                }
                _ => panic!("wrong report, with_job={with_job}"),
            }
            assert!(rx.recv().await.is_none(), "exactly one report");
            assert_eq!(backend.seen.lock().unwrap().starts, 0);
        }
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
            // Tiny sleep so jitter source advances.
            std::thread::sleep(Duration::from_micros(50));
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
}
