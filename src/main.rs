mod backend;
mod client;
mod config;
mod dispatch;
mod forward;
mod health;
mod metrics;
mod protocol;
mod server;
mod shutdown;
#[cfg(test)]
mod test_support;
mod types;

use std::sync::Arc;

use clap::Parser;
use config::{CliArgs, Config};
use dispatch::Dispatcher;
use metrics::Metrics;
use tokio::net::TcpListener;
use tokio::sync::watch;

use shutdown::{run_shutdown, wait_for_signal, ShutdownPhase};

#[tokio::main]
async fn main() {
    let args = CliArgs::parse();
    let config = match Config::from_cli(args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("configuration error: {e}");
            std::process::exit(1);
        }
    };

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    tracing::info!("TTS Multiplexer starting");
    tracing::info!("  listen: {}", config.listen_addr);
    tracing::info!("  metrics: {}", config.metrics_addr);
    tracing::info!(
        "  backends: {}",
        config
            .backend_addrs
            .iter()
            .map(|a| a.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    tracing::info!("  hang_timeout: {:?}", config.hang_timeout);
    tracing::info!("  max_retries: {}", config.max_retries);
    tracing::info!("  max_queue_depth: {}", config.max_queue_depth);
    tracing::info!("  queue_timeout: {:?}", config.queue_timeout);
    tracing::info!("  max_streams_per_conn: {}", config.max_streams_per_conn);
    tracing::info!("  max_connections: {}", config.max_connections);
    tracing::info!("  client_buffer_bytes: {}", config.client_buffer_bytes);

    let config = Arc::new(config);

    let metrics = match Metrics::new() {
        Ok(m) => Arc::new(m),
        Err(e) => {
            tracing::error!("failed to create metrics: {e}");
            std::process::exit(1);
        }
    };

    let listener = match TcpListener::bind(config.listen_addr).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("failed to bind {}: {e}", config.listen_addr);
            std::process::exit(1);
        }
    };

    let (phase_tx, phase_rx) = watch::channel(ShutdownPhase::Running);

    let dispatcher = Dispatcher::new(config.clone(), metrics.clone());
    let dispatch_tx = dispatcher.sender();

    let dispatcher_handle = tokio::spawn(dispatcher.run());

    let health_handle = tokio::spawn(health::run_http_server(
        config.metrics_addr,
        dispatch_tx.clone(),
        metrics.clone(),
        phase_rx.clone(),
    ));

    let server_handle = tokio::spawn(server::run_server(
        listener,
        dispatch_tx.clone(),
        config.clone(),
        metrics.clone(),
        phase_rx.clone(),
    ));

    wait_for_signal().await;
    tracing::info!("shutdown signal received; starting graceful drain");

    run_shutdown(phase_tx, dispatch_tx.clone(), config.shutdown_timeout).await;

    // Drain is complete (happy path) or force-cancelled with the 500ms
    // writer-flush grace already taken inside run_shutdown (deadline path).
    // The Dispatcher holds its own self.dispatch_tx (used to enqueue events
    // to itself, e.g. from connect tasks), so dropping our external senders
    // does NOT cause recv() to return None — the actor loop would hang and
    // only be torn down when the runtime exits. Abort the dispatcher handle
    // directly; at this point there is no useful work it can still do.
    drop(dispatch_tx);
    dispatcher_handle.abort();
    server_handle.abort();
    health_handle.abort();

    tracing::info!("multiplexer exited cleanly");
}
