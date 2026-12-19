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

use shutdown::{ShutdownPhase, exit_status, run_shutdown, supervise, wait_for_signal};

/// Listen for clients and for `/health` and `/metrics`.
async fn bind_listeners(config: &Config) -> Result<(TcpListener, TcpListener), String> {
    let (clients, http) = (config.listen_addr, config.metrics_addr);
    let failed = |addr, e| format!("failed to bind {addr}: {e}");
    Ok((
        server::bind(clients).map_err(|e| failed(clients, e))?,
        (TcpListener::bind(http).await).map_err(|e| failed(http, e))?,
    ))
}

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

    let (listener, http_listener) = match bind_listeners(&config).await {
        Ok(listeners) => listeners,
        Err(e) => {
            tracing::error!("{e}");
            std::process::exit(1);
        }
    };

    let (phase_tx, phase_rx) = watch::channel(ShutdownPhase::Running);
    let (finish_tx, finish_rx) = watch::channel(());

    let dispatcher = Dispatcher::new(config.clone(), metrics.clone());
    let dispatch_tx = dispatcher.sender();

    let dispatcher_handle = tokio::spawn(dispatcher.run());

    let health_handle = tokio::spawn(health::run_http_server(
        http_listener,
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
        finish_rx,
    ));

    let tasks = [
        ("dispatcher", dispatcher_handle),
        ("accept loop", server_handle),
        ("HTTP server", health_handle),
    ];
    let shutdown = run_shutdown(
        phase_tx,
        finish_tx,
        dispatch_tx,
        config.shutdown_timeout,
        // Awaited only after the first signal, so this waits for the second.
        wait_for_signal(),
    );
    let end = supervise(tasks, wait_for_signal(), shutdown).await;

    let status = exit_status(&end);
    if status != 0 {
        // Returning would wait for tasks, and one that hangs may be the reason.
        std::process::exit(status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn port_that_is_taken_is_a_startup_error() {
        let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let taken = (taken.local_addr().unwrap(), taken);
        let free = test_support::config(Vec::new());
        assert!(bind_listeners(&free).await.is_ok());

        let mut no_http = Config::clone(&free);
        no_http.metrics_addr = taken.0;
        let mut no_clients = Config::clone(&free);
        no_clients.listen_addr = taken.0;
        for config in [no_http, no_clients] {
            let error = bind_listeners(&config).await.unwrap_err();
            assert!(error.contains(&taken.0.to_string()), "{error}");
        }
    }
}
