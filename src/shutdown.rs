//! Graceful-shutdown orchestration: signal handling, phase watch, and the
//! sequence main runs after a signal is received. See
//! `docs/superpowers/specs/2026-05-19-graceful-shutdown-design.md`.

use std::pin::pin;
use std::time::Duration;

use futures_util::future::{BoxFuture, FusedFuture, FutureExt, select_all};
use futures_util::stream::{self, Stream, StreamExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::dispatch::DispatchEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownPhase {
    Running,
    Draining,
}

/// The SIGINT (Ctrl-C) and SIGTERM that arrive from now on. Listened for once
/// only: what arrives while nobody waits is delivered to the next who does, but
/// several of the same kind may be delivered as one.
#[cfg(unix)]
pub fn signals() -> impl Stream<Item = ()> + Send + Unpin + 'static {
    use tokio::signal::unix::{SignalKind, signal};
    let listen = |kind, name| match signal(kind) {
        Ok(mut signal) => stream::poll_fn(move |cx| signal.poll_recv(cx))
            .inspect(move |()| tracing::info!("{name} received"))
            .boxed(),
        Err(e) => {
            tracing::warn!("failed to install {name} handler: {e}; going on without");
            stream::pending().boxed()
        }
    };
    stream::select(
        listen(SignalKind::interrupt(), "SIGINT"),
        listen(SignalKind::terminate(), "SIGTERM"),
    )
}

/// On Windows, only Ctrl-C is supported.
#[cfg(windows)]
pub fn signals() -> impl Stream<Item = ()> + Send + Unpin + 'static {
    match tokio::signal::windows::ctrl_c() {
        Ok(mut signal) => stream::poll_fn(move |cx| signal.poll_recv(cx))
            .inspect(|()| tracing::info!("Ctrl-C received"))
            .boxed(),
        Err(e) => {
            tracing::warn!("failed to install Ctrl-C handler: {e}; going on without");
            stream::pending().boxed()
        }
    }
}

/// How long clients have at least to take what waits for them. After a second
/// signal they have no more than this.
const FLUSH_TIME: Duration = Duration::from_millis(500);

/// Tell the dispatcher of the shutdown, and then everybody else. Returns what
/// receives the end of the drain, or nothing if the dispatcher is gone.
pub async fn begin_drain(
    phase_tx: &watch::Sender<ShutdownPhase>,
    dispatch_tx: &mpsc::Sender<DispatchEvent>,
) -> Option<oneshot::Receiver<()>> {
    let (done_tx, done_rx) = oneshot::channel();
    let begin = DispatchEvent::BeginShutdown { done_tx };
    dispatch_tx.send(begin).await.ok()?;
    // Only now: whoever sees it can rely on every later start being refused.
    phase_tx.send_replace(ShutdownPhase::Draining);
    Some(done_rx)
}

const DISPATCHER_GONE: &str = "the dispatcher was gone";

/// Force-cancel the streams that are left. Returns when the last frames for
/// their clients are queued, or after `FLUSH_TIME`: a dispatcher that hangs may
/// have left its channel full. The result is why the drain was not completed.
async fn cut_short(dispatch_tx: &mpsc::Sender<DispatchEvent>, by: String) -> String {
    tracing::warn!("drain cut short by {by}; force-cancelling");
    let handled = async {
        dispatch_tx.send(DispatchEvent::ForceCancelAll).await?;
        // It takes its events in order, so its answer shows that it is done.
        let (reply_tx, reply_rx) = oneshot::channel();
        let query = DispatchEvent::QueryHealth(reply_tx);
        dispatch_tx.send(query).await?;
        let _ = reply_rx.await;
        Ok::<_, mpsc::error::SendError<_>>(())
    };
    match tokio::time::timeout(FLUSH_TIME, handled).await {
        Ok(Err(_)) => DISPATCHER_GONE.to_owned(),
        _ => format!("the drain was cut short by {by}"),
    }
}

/// Run the full shutdown sequence after a signal has been observed.
///
/// First the streams: begins the drain and waits for its end. If the timeout or
/// a second signal comes first, force-cancels what is left. Then the clients:
/// `finish_tx` tells their connections to write out what waits and to end. Each
/// holds a receiver of it until then. What is left of the timeout is for them.
///
/// Returns why the drain or a connection was not completed, if so.
pub async fn run_shutdown(
    phase_tx: watch::Sender<ShutdownPhase>,
    finish_tx: watch::Sender<()>,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
    timeout: Duration,
    second_signal: impl Future<Output = ()>,
) -> Result<(), String> {
    let begun = Instant::now();
    // Fused, as it is polled again after it came.
    let mut second_signal = pin!(second_signal.fuse());
    let drain = async { begin_drain(&phase_tx, &dispatch_tx).await?.await.ok() };
    let drained = tokio::select! {
        biased;
        drained = drain => drained.ok_or(DISPATCHER_GONE.to_owned()),
        _ = &mut second_signal => {
            Err(cut_short(&dispatch_tx, "a second signal".to_owned()).await)
        }
        _ = tokio::time::sleep(timeout) => {
            Err(cut_short(&dispatch_tx, format!("the deadline of {timeout:?}")).await)
        }
    };

    // Again, for the accept loop: a drain that was cut short may not have got to
    // it. It may still be running after this, but adds no connection any more, see
    // `run_server`.
    phase_tx.send_replace(ShutdownPhase::Draining);
    finish_tx.send_replace(());
    let left = match second_signal.is_terminated() {
        true => FLUSH_TIME,
        false => timeout.saturating_sub(begun.elapsed()).max(FLUSH_TIME),
    };
    let open = tokio::select! {
        _ = finish_tx.closed() => 0,
        _ = tokio::time::sleep(left) => finish_tx.receiver_count(),
        _ = async { second_signal.await; tokio::time::sleep(FLUSH_TIME).await } => {
            finish_tx.receiver_count()
        }
    };
    match open {
        0 => drained,
        open => {
            let why = drained.err().map_or_else(String::new, |why| why + "; ");
            Err(format!("{why}client connections still open: {open}"))
        }
    }
}

/// Run until the first of the `signals`, and then the `shutdown`, which is given
/// the second. No task ends before the signal unless something is wrong: the
/// process is of no use without it then, and the error says which one it was and
/// why.
pub async fn supervise<const N: usize, F: Future<Output = Result<(), String>>>(
    tasks: [(&'static str, JoinHandle<()>); N],
    mut signals: impl Stream<Item = ()> + Send + Unpin + 'static,
    shutdown: impl FnOnce(BoxFuture<'static, ()>) -> F,
) -> Result<(), String> {
    let mut ends = select_all(tasks.map(|(name, task)| {
        Box::pin(async move {
            match task.await {
                Ok(()) => format!("the {name} ended while the service was running"),
                Err(e) => format!("the {name} failed: {e}"),
            }
        })
    }));
    tokio::select! {
        // The tasks first: a signal must not hide that one has ended.
        biased;
        (why, ..) = &mut ends => return Err(why),
        _ = signals.next() => {}
    }
    // One may have ended since. Once the shutdown has begun, they are free to.
    let ended = ends.now_or_never();
    tracing::info!("shutdown signal received; starting graceful drain");
    let second_signal = signals.into_future().map(|_| ()).boxed();
    match (ended, shutdown(second_signal).await) {
        (Some((why, ..)), Err(e)) => Err(format!("{why}; {e}")),
        (Some((why, ..)), Ok(())) => Err(why),
        (None, end) => end,
    }
}

/// Log how the process ends, and return its exit status. Only a task that still
/// runs may log anything after that.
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

    use super::*;
    use crate::test_support::{
        Mux, TwoInFlight, WAIT, routed_request, spawn_lingering_backend, success, waiting_errors,
    };

    const DEADLINE: Duration = Duration::from_secs(30);

    /// So many signals have arrived, and no more will.
    fn signals(n: usize) -> impl Stream<Item = ()> + Send + Unpin + 'static {
        stream::iter(vec![(); n]).chain(stream::pending())
    }

    /// The dispatcher's channel is full, so that it learns of the shutdown late.
    #[tokio::test]
    async fn nobody_sees_the_shutdown_before_the_dispatcher_refuses_requests() {
        let mut mux = TwoInFlight::new(|_| {}).await;
        let query = || DispatchEvent::QueryHealth(oneshot::channel().0);
        while mux.dispatch_tx.try_send(query()).is_ok() {}
        let (phase_tx, mut phase_rx) = watch::channel(ShutdownPhase::Running);
        let (finish_tx, _) = watch::channel(());
        let tx = mux.dispatch_tx.clone();
        let mut shutdown = Box::pin(run_shutdown(phase_tx, finish_tx, tx, DEADLINE, pending()));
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
        // How it ends, when, with which status, what the reason names, and how
        // many streams are cancelled. There are no clients to wait for.
        for (ending, after, status, reason, cancelled) in [
            ("drained", second, 0, "", 0),
            ("deadline", DEADLINE, 1, "deadline", 2),
            ("second signal", second, 1, "second signal", 2),
            ("dispatcher dies", second, 1, "dispatcher", 0),
            ("dispatcher is dead", Duration::ZERO, 1, "dispatcher", 0),
        ] {
            let mut mux = TwoInFlight::new(|_| {}).await;
            if ending == "dispatcher is dead" {
                mux.task.abort();
                mux.dispatch_tx.closed().await;
            }
            let (phase_tx, _phase_rx) = watch::channel(ShutdownPhase::Running);
            let (finish_tx, _) = watch::channel(());
            let (signal_tx, signal_rx) = oneshot::channel::<()>();
            let second_signal = async { signal_rx.await.unwrap() };
            let begin = Instant::now();
            let tx = mux.dispatch_tx.clone();
            let shutdown = tokio::spawn(async move {
                let end = run_shutdown(phase_tx, finish_tx, tx, DEADLINE, second_signal).await;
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
            assert!(
                took >= after && late < FLUSH_TIME,
                "{ending}: after {took:?}"
            );
            let forced = mux.metrics.shutdown_force_cancelled_total.get();
            assert_eq!(forced, cancelled, "{ending}");
        }
    }

    /// The backend keeps the connection it lost open until long after the deadline.
    #[tokio::test]
    async fn drain_of_a_lost_idle_connection_does_not_hold_the_shutdown_up() {
        let backends = vec![spawn_lingering_backend().await];
        let mux = Mux::over_with(backends, |c| c.drain_timeout = 6 * WAIT).await;
        mux.all_ready().await;
        mux.release("lose");
        mux.wait_for(|h| h.backends[0].state == "draining").await;
        let end = mux.shut_down(pending()).await.unwrap();
        assert_eq!(exit_status(&end), 0, "{end:?}");
    }

    /// The second one is there before anybody waits for it.
    #[tokio::test(start_paused = true)]
    async fn second_signal_that_comes_early_cuts_the_drain_short() {
        let second = Duration::from_secs(2);
        for (arrived, status, cancelled) in [(1, 0, 0), (2, 1, 2)] {
            let mut mux = TwoInFlight::new(|_| {}).await;
            let (phase_tx, _phase_rx) = watch::channel(ShutdownPhase::Running);
            let (finish_tx, _) = watch::channel(());
            let tx = mux.dispatch_tx.clone();
            let end = tokio::spawn(supervise(
                [("HTTP server", tokio::spawn(pending()))],
                signals(arrived),
                |second_signal| run_shutdown(phase_tx, finish_tx, tx, DEADLINE, second_signal),
            ));
            tokio::time::sleep(second).await;
            assert_eq!(end.is_finished(), arrived == 2);
            if arrived == 1 {
                (0..2).for_each(|backend| mux.end(backend, success()));
            }
            let end = end.await.unwrap();
            assert_eq!(exit_status(&end), status, "{end:?}");
            let forced = mux.metrics.shutdown_force_cancelled_total.get();
            assert_eq!(forced, cancelled);
        }
    }

    /// Not even the force-cancel gets through to a dispatcher that hangs.
    #[tokio::test(start_paused = true)]
    async fn second_signal_ends_the_wait_for_a_dispatcher_that_takes_no_events() {
        let (dispatch_tx, _dispatch_rx) = mpsc::channel(1);
        let filler = DispatchEvent::ForceCancelAll;
        dispatch_tx.try_send(filler).ok().unwrap();
        let (phase_tx, phase_rx) = watch::channel(ShutdownPhase::Running);
        let (finish_tx, _) = watch::channel(());
        let shutdown = run_shutdown(phase_tx, finish_tx, dispatch_tx, DEADLINE, ready(()));
        let begin = Instant::now();
        let end = tokio::time::timeout(WAIT, shutdown).await;
        let why = "the drain was cut short by a second signal";
        assert_eq!(end.expect("still waits"), Err(why.to_owned()));
        assert_eq!(begin.elapsed(), FLUSH_TIME);
        // The accept loop has to end all the same.
        assert_eq!(*phase_rx.borrow(), ShutdownPhase::Draining);
    }

    #[tokio::test(start_paused = true)]
    async fn task_that_ends_before_the_shutdown_is_a_failure() {
        let panics = tokio::spawn(async { panic!("boom") });
        let returns = tokio::spawn(async {});
        for (task, reason) in [(panics, "boom"), (returns, "ended")] {
            let tasks = [("first", tokio::spawn(pending())), ("second", task)];
            let end = supervise(tasks, signals(0), |_| ready(Ok(())));
            let end = tokio::time::timeout(WAIT, end).await.expect("goes on");
            assert_eq!(exit_status(&end), 1);
            let why = end.unwrap_err();
            assert!(why.contains("second") && why.contains(reason), "{why}");
        }
    }

    /// Which of the two is seen first must not be left to chance.
    #[tokio::test]
    async fn task_that_ends_together_with_the_signal_is_a_failure() {
        for _ in 0..32 {
            let task = tokio::spawn(async { panic!("boom") });
            while !task.is_finished() {
                tokio::task::yield_now().await;
            }
            let end = supervise([("HTTP server", task)], signals(1), |_| ready(Ok(()))).await;
            assert_eq!(exit_status(&end), 1);
            assert!(end.unwrap_err().contains("boom"));
        }
    }

    /// It is still running when the tasks are looked at, and has ended when the
    /// signal is taken.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn task_that_ends_just_before_the_shutdown_is_a_failure() {
        for (drain, reason) in [(Ok(()), "HTTP server"), (Err("late".to_owned()), "; late")] {
            let (stop_tx, stop_rx) = oneshot::channel::<()>();
            let task = tokio::spawn(async { stop_rx.await.unwrap() });
            let handle = task.abort_handle();
            let signal = async move {
                stop_tx.send(()).unwrap();
                let since = Instant::now();
                // Without an await, so that `supervise` is not polled again.
                while !handle.is_finished() {
                    assert!(since.elapsed() < WAIT, "the task goes on");
                    std::thread::yield_now();
                }
            };
            let mut drained = false;
            let shutdown = |_| {
                drained = true;
                ready(drain)
            };
            let signals = stream::once(signal).boxed();
            let end = supervise([("HTTP server", task)], signals, shutdown).await;
            assert_eq!(exit_status(&end), 1);
            assert!(end.unwrap_err().contains(reason));
            assert!(drained);
        }
    }

    /// The accept loop ends when the shutdown begins, as it should.
    #[tokio::test(start_paused = true)]
    async fn task_that_ends_during_the_shutdown_is_no_failure() {
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let accept_loop = tokio::spawn(async { stop_rx.await.unwrap() });
        let shutdown = async |_| {
            stop_tx.send(()).unwrap();
            tokio::time::sleep(DEADLINE).await;
            Ok(())
        };
        let end = supervise([("accept loop", accept_loop)], signals(1), shutdown).await;
        assert_eq!(end, Ok(()));
    }
}
