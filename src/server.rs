use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::accept_async;

use crate::client;
use crate::config::Config;
use crate::dispatch::DispatchEvent;
use crate::metrics::Metrics;
use crate::shutdown::ShutdownPhase;

/// Accept client WebSocket connections and spawn a handler for each.
pub async fn run_server(
    listener: TcpListener,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
    config: Arc<Config>,
    metrics: Arc<Metrics>,
    mut phase_rx: watch::Receiver<ShutdownPhase>,
) {
    tracing::info!("WebSocket server listening on {}", config.listen_addr);

    loop {
        tokio::select! {
            accept = listener.accept() => {
                let (tcp_stream, addr) = match accept {
                    Ok(conn) => conn,
                    Err(e) => {
                        tracing::error!("tcp accept error: {e}");
                        continue;
                    }
                };
                if let Err(e) = tcp_stream.set_nodelay(true) {
                    tracing::debug!(client = %addr, "set_nodelay on client: {e}");
                }

                let dispatch_tx = dispatch_tx.clone();
                let config = config.clone();
                let metrics = metrics.clone();
                let phase_rx = phase_rx.clone();

                tokio::spawn(async move {
                    match accept_async(tcp_stream).await {
                        Ok(ws) => {
                            client::handle_client(ws, dispatch_tx, config, metrics, addr, phase_rx).await;
                        }
                        Err(e) => {
                            tracing::debug!(client = %addr, "ws handshake failed: {e}");
                        }
                    }
                });
            }
            _ = phase_rx.changed() => {
                if matches!(*phase_rx.borrow(), ShutdownPhase::Draining) {
                    tracing::info!("accept loop closing: shutdown signal");
                    break;
                }
            }
        }
    }
    // Listener drops here, freeing the port.
}

/// Stream identity, end to end: real client sockets, reader, dispatcher and
/// forward tasks against in-process backends.
#[cfg(test)]
mod tests {
    use crate::test_support::{StreamResult, TestClient, spawn_mux};

    fn assert_done(result: &StreamResult, word: &str, n: usize) {
        assert_eq!(result.terminal["type"], "done", "{result:?}");
        assert_eq!(result.words, vec![word; n]);
    }

    #[tokio::test]
    async fn stream_id_length_is_validated_in_bytes() {
        let mux = spawn_mux(1).await;
        let mut c = TestClient::connect(mux).await;
        let longest = format!("a{}", "é".repeat(127));
        let too_long = "é".repeat(128);
        assert_eq!((longest.len(), too_long.len()), (255, 256));

        for bad in ["", &too_long] {
            c.start(bad, "x").await;
            c.cancel(bad).await;
            for _ in 0..2 {
                let err = c.expect_text("error").await;
                assert_eq!(err["stream_id"], "");
                let message = err["message"].as_str().unwrap();
                assert!(message.contains("1 to 255 bytes"), "{message}");
            }
        }

        // Rejected starts took no slot and the connection still works.
        for id in [longest.as_str(), "b", "c", "d"] {
            c.start(id, "x x").await;
        }
        let results = c.finish(4).await;
        for id in [longest.as_str(), "b", "c", "d"] {
            assert_done(&results[id], "x", 2);
        }
    }
}
