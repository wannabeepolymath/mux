//! Graceful-shutdown orchestration: signal handling, phase watch, and the
//! sequence main runs after a signal is received. See
//! `docs/superpowers/specs/2026-05-19-graceful-shutdown-design.md`.

use std::time::Duration;

use futures_util::future::select_all;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::dispatch::DispatchEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownPhase {
    Running,
    Draining,
}

/// Wait for SIGINT (Ctrl-C) or SIGTERM, whichever arrives first.
#[cfg(unix)]
pub async fn wait_for_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("failed to install SIGTERM handler: {e}; falling back to SIGINT only");
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("SIGINT received"),
        _ = sigterm.recv() => tracing::info!("SIGTERM received"),
    }
}

/// On non-Unix platforms (Windows), only Ctrl-C is supported.
#[cfg(not(unix))]
pub async fn wait_for_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("Ctrl-C received");
}

/// How long clients get to receive the errors of a force-cancel.
const FLUSH_TIME: Duration = Duration::from_millis(500);

/// Run the full shutdown sequence after a signal has been observed.
/// Sends BeginShutdown to the dispatcher, flips the phase to Draining and waits
/// for the end of the drain. If the timeout or a second signal comes first,
/// force-cancels what is left. Returns why the drain was not completed, if so.
pub async fn run_shutdown(
    phase_tx: watch::Sender<ShutdownPhase>,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
    timeout: Duration,
    second_signal: impl Future<Output = ()>,
) -> Result<(), String> {
    let gone = || "the dispatcher was gone".to_owned();
    let (done_tx, done_rx) = oneshot::channel();
    let drain = async {
        let begin = DispatchEvent::BeginShutdown { done_tx };
        dispatch_tx.send(begin).await.map_err(|_| gone())?;
        // Only now: whoever sees it can rely on every later start being refused.
        let _ = phase_tx.send(ShutdownPhase::Draining);
        done_rx.await.map_err(|_| gone())
    };
    let cut_short_by = tokio::select! {
        biased;
        drained = drain => return drained,
        _ = second_signal => "a second signal".to_owned(),
        _ = tokio::time::sleep(timeout) => format!("the deadline of {timeout:?}"),
    };

    tracing::warn!("drain cut short by {cut_short_by}; force-cancelling");
    let force_cancel = dispatch_tx.send(DispatchEvent::ForceCancelAll);
    // With a limit, as a dispatcher that hangs may have left its channel full.
    if let Ok(Err(_)) = tokio::time::timeout(FLUSH_TIME, force_cancel).await {
        return Err(gone());
    }
    // Grace window so client_writer drains the just-pushed error frames.
    tokio::time::sleep(FLUSH_TIME).await;
    Err(format!("the drain was cut short by {cut_short_by}"))
}

/// Run until the first `signal`, and then the `shutdown`. No task ends before the
/// signal unless something is wrong: the process is of no use without it then,
/// and the error says which one it was and why.
pub async fn supervise<const N: usize>(
    tasks: [(&'static str, JoinHandle<()>); N],
    signal: impl Future<Output = ()>,
    shutdown: impl Future<Output = Result<(), String>>,
) -> Result<(), String> {
    let ends = tasks.map(|(name, task)| Box::pin(async move { (name, task.await) }));
    tokio::select! {
        ((name, end), ..) = select_all(ends) => Err(match end {
            Ok(()) => format!("the {name} ended while the service was running"),
            Err(e) => format!("the {name} failed: {e}"),
        }),
        _ = signal => {
            tracing::info!("shutdown signal received; starting graceful drain");
            shutdown.await
        }
    }
}

/// Log how the process ends, as its last line, and return its exit status.
pub fn exit_status(end: &Result<(), String>) -> i32 {
    match end {
        Ok(()) => {
            tracing::info!("drain complete; multiplexer exited cleanly");
            0
        }
        Err(why) => {
            tracing::error!("multiplexer exits with a failure: {why}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use tokio::time::Instant;

    use super::*;
    use crate::test_support::{TwoInFlight, WAIT, routed_request, success, waiting_errors};

    const DEADLINE: Duration = Duration::from_secs(30);

    /// The dispatcher's channel is full, so that it learns of the shutdown late.
    #[tokio::test]
    async fn nobody_sees_the_shutdown_before_the_dispatcher_refuses_requests() {
        let mut mux = TwoInFlight::new(|_| {}).await;
        let query = || DispatchEvent::QueryHealth(oneshot::channel().0);
        while mux.dispatch_tx.try_send(query()).is_ok() {}
        let (phase_tx, mut phase_rx) = watch::channel(ShutdownPhase::Running);
        let tx = mux.dispatch_tx.clone();
        let mut shutdown = Box::pin(run_shutdown(phase_tx, tx, DEADLINE, pending()));
        assert!(futures_util::poll!(&mut shutdown).is_pending());
        assert_eq!(*phase_rx.borrow(), ShutdownPhase::Running);

        let shutdown = tokio::spawn(shutdown);
        phase_rx.changed().await.unwrap();
        assert_eq!(*phase_rx.borrow(), ShutdownPhase::Draining);
        let (late, late_client) = routed_request();
        let late = DispatchEvent::NewRequest(late);
        mux.dispatch_tx.send(late).await.ok().unwrap();
        mux.health().await;
        assert_eq!(waiting_errors(&late_client), ["server shutting down"]);

        // Those that came before it are served.
        for backend in [0, 1] {
            assert!(!shutdown.is_finished());
            mux.end(backend, success());
        }
        assert_eq!(shutdown.await.unwrap(), Ok(()));
        let served = mux.metrics.requests_total.with_label_values(&["success"]);
        assert_eq!(served.get(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_completed_drain_ends_with_status_0() {
        let second = Duration::from_secs(2);
        let pause = Duration::from_millis(500);
        // How it ends, when, with which status, and what the reason names.
        for (ending, after, status, reason) in [
            ("drained", second, 0, ""),
            ("deadline", DEADLINE + pause, 1, "deadline"),
            ("second signal", second + pause, 1, "second signal"),
            ("dispatcher dies", second, 1, "dispatcher"),
            ("dispatcher is dead", Duration::ZERO, 1, "dispatcher"),
        ] {
            let mut mux = TwoInFlight::new(|_| {}).await;
            if ending == "dispatcher is dead" {
                mux.task.abort();
                mux.dispatch_tx.closed().await;
            }
            let (phase_tx, _phase_rx) = watch::channel(ShutdownPhase::Running);
            let (signal_tx, signal_rx) = oneshot::channel::<()>();
            let second_signal = async { signal_rx.await.unwrap() };
            let begin = Instant::now();
            let tx = mux.dispatch_tx.clone();
            let shutdown = tokio::spawn(async move {
                let end = run_shutdown(phase_tx, tx, DEADLINE, second_signal).await;
                (end, begin.elapsed())
            });
            tokio::time::sleep(second).await;
            match ending {
                "drained" => (0..2).for_each(|backend| mux.end(backend, success())),
                "second signal" => signal_tx.send(()).unwrap(),
                "dispatcher dies" => mux.task.abort(),
                _ => {}
            }
            let (end, took) = shutdown.await.unwrap();
            assert_eq!(exit_status(&end), status, "{ending}: {end:?}");
            assert!(end.err().unwrap_or_default().contains(reason), "{ending}");
            let late = took.saturating_sub(after);
            assert!(took >= after && late < pause, "{ending}: after {took:?}");
            let forced = mux.metrics.shutdown_force_cancelled_total.get();
            let expected = if after.subsec_millis() == 500 { 2 } else { 0 };
            assert_eq!(forced, expected, "{ending}");
        }
    }

    /// Not even the force-cancel gets through to a dispatcher that hangs.
    #[tokio::test(start_paused = true)]
    async fn second_signal_ends_the_wait_for_a_dispatcher_that_takes_no_events() {
        let (dispatch_tx, _dispatch_rx) = mpsc::channel(1);
        let filler = DispatchEvent::ForceCancelAll;
        dispatch_tx.try_send(filler).ok().unwrap();
        let (phase_tx, _phase_rx) = watch::channel(ShutdownPhase::Running);
        let shutdown = run_shutdown(phase_tx, dispatch_tx, DEADLINE, ready(()));
        let end = tokio::time::timeout(WAIT, shutdown).await;
        assert_eq!(exit_status(&end.expect("still waits")), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn task_that_ends_before_the_shutdown_is_a_failure() {
        let panics = tokio::spawn(async { panic!("boom") });
        let returns = tokio::spawn(async {});
        for (task, reason) in [(panics, "boom"), (returns, "ended")] {
            let tasks = [("first", tokio::spawn(pending())), ("second", task)];
            let end = supervise(tasks, pending(), ready(Ok(())));
            let end = tokio::time::timeout(WAIT, end).await.expect("goes on");
            assert_eq!(exit_status(&end), 1);
            let why = end.unwrap_err();
            assert!(why.contains("second") && why.contains(reason), "{why}");
        }
    }

    /// The accept loop ends when the shutdown begins, as it should.
    #[tokio::test(start_paused = true)]
    async fn task_that_ends_during_the_shutdown_is_no_failure() {
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let accept_loop = tokio::spawn(async { stop_rx.await.unwrap() });
        let shutdown = async {
            stop_tx.send(()).unwrap();
            tokio::time::sleep(DEADLINE).await;
            Ok(())
        };
        let end = supervise([("accept loop", accept_loop)], ready(()), shutdown).await;
        assert_eq!(end, Ok(()));
    }
}
