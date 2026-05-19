//! Graceful-shutdown orchestration: signal handling, phase watch, and the
//! sequence main runs after a signal is received. See
//! `docs/superpowers/specs/2026-05-19-graceful-shutdown-design.md`.

use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};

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

/// Run the full shutdown sequence after a signal has been observed.
/// Flips the phase to Draining, sends BeginShutdown to the dispatcher,
/// races done_rx against the timeout, force-cancels on timeout, and
/// returns once the dispatch sender is safe to drop.
pub async fn run_shutdown(
    phase_tx: watch::Sender<ShutdownPhase>,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
    timeout: Duration,
) {
    let _ = phase_tx.send(ShutdownPhase::Draining);

    let (done_tx, done_rx) = oneshot::channel();
    if dispatch_tx
        .send(DispatchEvent::BeginShutdown { done_tx })
        .await
        .is_err()
    {
        tracing::warn!("dispatcher already gone at shutdown; exiting");
        return;
    }

    tokio::select! {
        result = done_rx => {
            match result {
                Ok(()) => tracing::info!("graceful drain complete"),
                Err(_) => tracing::warn!("done_tx dropped before signalling; dispatcher likely died"),
            }
        }
        _ = tokio::time::sleep(timeout) => {
            tracing::warn!(?timeout, "shutdown deadline expired; force-cancelling");
            let _ = dispatch_tx.send(DispatchEvent::ForceCancelAll).await;
            // Grace window so client_writer drains the just-pushed error frames.
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}
