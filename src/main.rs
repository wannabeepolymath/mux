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
use tokio::sync::watch;

use shutdown::{ShutdownPhase, exit_status, run_shutdown, wait_for_signal};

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

    let listener = match server::bind(config.listen_addr) {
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

    let end = run_shutdown(
        phase_tx,
        dispatch_tx,
        config.shutdown_timeout,
        // This one waits for the second signal.
        wait_for_signal(),
    )
    .await;

    // The Dispatcher holds a sender to itself, so its loop does not end when ours
    // are dropped. There is no useful work left that any of the tasks can do.
    dispatcher_handle.abort();
    server_handle.abort();
    health_handle.abort();

    let status = exit_status(&end);
    if status != 0 {
        // Returning would wait for tasks, and one that hangs may be the reason.
        std::process::exit(status);
    }
}
