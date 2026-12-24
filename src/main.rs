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
#[cfg(unix)]
mod supervisor;
#[cfg(test)]
mod test_support;
mod types;

use std::sync::Arc;

use clap::Parser;
use config::{CliArgs, Config};
use dispatch::Dispatcher;
#[cfg(unix)]
use futures_util::StreamExt;
use metrics::Metrics;
use tokio::net::TcpListener;
use tokio::sync::watch;

use shutdown::{ShutdownPhase, exit_status, run_shutdown, signals, supervise};

/// Listen for clients and for `/health` and `/metrics`.
async fn bind_listeners(config: &Config) -> Result<(TcpListener, TcpListener), String> {
    let (clients, http) = (config.listen_addr, config.metrics_addr);
    let failed = |addr, e| format!("failed to bind {addr}: {e}");
    Ok((
        server::bind(clients).map_err(|e| failed(clients, e))?,
        (TcpListener::bind(http).await).map_err(|e| failed(http, e))?,
    ))
}

fn main() {
    let args = CliArgs::parse();
    #[cfg(unix)]
    let supervised = !args.no_supervisor;
    let config = Config::from_cli(args).unwrap_or_else(|e| e.exit());

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    #[cfg(unix)]
    if supervised {
        match std::env::var_os(supervisor::LISTEN_FDS) {
            Some(fds) => serve(config, Some(fds.to_string_lossy().into_owned())),
            None => std::process::exit(supervisor::run(&config)),
        }
    }
    serve(config, None)
}

/// Run the service in this process until it ends. In a worker, `inherited` says
/// where the supervisor put the listening sockets.
#[tokio::main]
async fn serve(config: Config, inherited: Option<String>) -> ! {
    tracing::info!(?config, "TTS Multiplexer starting");

    let config = Arc::new(config);

    let metrics = match Metrics::new() {
        Ok(m) => Arc::new(m),
        Err(e) => {
            tracing::error!("failed to create metrics: {e}");
            std::process::exit(1);
        }
    };

    let listeners = match &inherited {
        #[cfg(unix)]
        Some(fds) => supervisor::inherited_listeners(fds),
        _ => bind_listeners(&config).await,
    };
    let (listener, http_listener) = match listeners {
        Ok(listeners) => listeners,
        Err(e) => {
            tracing::error!("{e}");
            std::process::exit(1);
        }
    };

    #[cfg(unix)]
    let signals = match inherited {
        Some(_) => supervisor::orders(std::io::stdin()).boxed(),
        None => signals().boxed(),
    };
    #[cfg(not(unix))]
    let signals = signals();
    let (phase_tx, phase_rx) = watch::channel(ShutdownPhase::Running);
    let (finish_tx, _) = watch::channel(());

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
        finish_tx.clone(),
    ));

    let tasks = [
        ("dispatcher", dispatcher_handle),
        ("accept loop", server_handle),
        ("HTTP server", health_handle),
    ];
    let end = supervise(tasks, signals, |second_signal| {
        let timeout = config.shutdown_timeout;
        run_shutdown(phase_tx, finish_tx, dispatch_tx, timeout, second_signal)
    })
    .await;

    // Returning would wait for tasks. One that hangs may be the reason for a
    // failure, and a name lookup that hangs would hold up a clean exit.
    std::process::exit(exit_status(&end));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bind_applies_to_both_listeners() {
        let line = "mux --backends 127.0.0.1:1 --port 0 --metrics-port 0";
        for (bind, ip) in [("", "0.0.0.0"), (" --bind 127.0.0.1", "127.0.0.1")] {
            let line = format!("{line}{bind}");
            let args = CliArgs::try_parse_from(line.split(' ')).unwrap();
            let config = Config::from_cli(args).unwrap();
            let (clients, http) = bind_listeners(&config).await.unwrap();
            for listener in [clients, http] {
                assert_eq!(listener.local_addr().unwrap().ip().to_string(), ip);
            }
        }
    }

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
