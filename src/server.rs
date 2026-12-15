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
    use crate::test_support::{Frame, StreamResult, TestClient, spawn_mux};

    fn text(word: &str, n: usize) -> String {
        vec![word; n].join(" ")
    }

    fn assert_done(result: &StreamResult, word: &str, n: usize) {
        assert_eq!(result.terminal["type"], "done", "{result:?}");
        assert_eq!(result.words, vec![word; n]);
    }

    #[tokio::test]
    async fn eight_connections_with_the_same_stream_id_all_complete() {
        let mux = spawn_mux(8).await;
        let mut clients = Vec::new();
        for i in 0..8 {
            let mut c = TestClient::connect(mux).await;
            c.start("soak-0", &text(&format!("conn{i}"), 10)).await;
            clients.push(c);
        }
        for (i, c) in clients.iter_mut().enumerate() {
            assert_done(&c.finish(1).await["soak-0"], &format!("conn{i}"), 10);
        }
    }

    #[tokio::test]
    async fn completion_leaves_same_id_on_another_connection_running() {
        let mux = spawn_mux(2).await;
        let mut short = TestClient::connect(mux).await;
        let mut long = TestClient::connect(mux).await;
        short.start("req-1", "a").await;
        short.expect_text("queued").await;
        long.start("req-1", &text("b", 25)).await;

        // `short` completes about 400 ms before `long` does.
        assert_done(&long.finish(1).await["req-1"], "b", 25);
        assert_done(&short.finish(1).await["req-1"], "a", 1);
    }

    #[tokio::test]
    async fn cancel_does_not_reach_another_connections_in_flight_stream() {
        let mux = spawn_mux(2).await;
        let mut victim = TestClient::connect(mux).await;
        let mut other = TestClient::connect(mux).await;
        victim.start("s1", &text("v", 20)).await;
        victim.expect_text("queued").await;

        other.cancel("s1").await;
        assert_done(&victim.finish(1).await["s1"], "v", 20);
    }

    #[tokio::test]
    async fn cancel_of_a_queued_request_removes_only_that_connections() {
        let mux = spawn_mux(1).await;
        let mut holder = TestClient::connect(mux).await;
        let mut first = TestClient::connect(mux).await;
        let mut second = TestClient::connect(mux).await;
        holder.start("hold", &text("h", 15)).await;
        while !matches!(holder.next().await, Frame::Audio(..)) {}
        first.start("s1", "a a").await;
        first.expect_text("queued").await;
        second.start("s1", "b b").await;
        second.expect_text("queued").await;

        second.cancel("s1").await;
        // Accepted only if the cancel removed `second`'s own request.
        second.start("s1", "c c c").await;

        assert_done(&first.finish(1).await["s1"], "a", 2);
        assert_done(&second.finish(1).await["s1"], "c", 3);
    }

    #[tokio::test]
    async fn duplicate_live_id_is_rejected_and_slots_stay_exact() {
        let mux = spawn_mux(4).await;
        let mut c = TestClient::connect(mux).await;
        c.start("s1", &text("one", 15)).await;
        c.expect_text("queued").await;

        // The empty text must not route its error through the live stream.
        for dup in ["dup dup", ""] {
            c.start("s1", dup).await;
            let err = c.expect_text("error").await;
            assert_eq!(err["stream_id"], "s1");
            let message = err["message"].as_str().unwrap();
            assert!(message.contains("already active"), "{message}");
        }
        let done = c.expect_text("done").await;
        assert_eq!(done["audio_duration"], 15.0, "first stream must finish");

        // Exactly four slots are free again, and the id is reusable.
        for id in ["s1", "s2", "s3", "s4", "s5"] {
            c.start(id, &text(id, 10)).await;
        }
        let results = c.finish(5).await;
        for id in ["s1", "s2", "s3", "s4"] {
            assert_done(&results[id], id, 10);
        }
        let fifth = &results["s5"].terminal;
        assert_eq!(fifth["type"], "error");
        assert!(fifth["message"].as_str().unwrap().contains("stream limit"));
    }

    #[tokio::test]
    async fn id_reused_after_cancel_survives_the_old_completion() {
        let mux = spawn_mux(2).await;
        let mut c = TestClient::connect(mux).await;
        c.start("s1", &text("old", 50)).await;
        while !matches!(c.next().await, Frame::Audio(..)) {}

        c.cancel("s1").await;
        // Runs well past the old request's drain, so its completion lands
        // while the new one is live.
        c.start("s1", &text("new", 20)).await;

        // Old audio may already be on the wire, but none follows the new ack.
        c.expect_text("queued").await;
        let result = &c.finish(1).await["s1"];
        assert_done(result, "new", 20);
        assert_eq!(result.terminal["audio_duration"], 20.0);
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

    #[tokio::test]
    async fn cancel_then_start_at_the_stream_limit_is_accepted() {
        let mux = spawn_mux(5).await;
        let mut c = TestClient::connect(mux).await;
        for id in ["s1", "s2", "s3", "s4"] {
            c.start(id, &text(id, 15)).await;
        }
        while !matches!(c.next().await, Frame::Audio(..)) {}

        c.cancel("s1").await;
        c.start("s5", "five").await;
        c.start("s6", "six").await;

        let results = c.finish(5).await;
        assert_done(&results["s5"], "five", 1);
        assert_eq!(results["s6"].terminal["type"], "error");
        for id in ["s2", "s3", "s4"] {
            assert_eq!(results[id].terminal["type"], "done");
        }
    }

    #[tokio::test]
    async fn disconnect_frees_a_silent_backend_for_other_connections() {
        for close_message in [false, true] {
            let mux = spawn_mux(1).await;
            let mut gone = TestClient::connect(mux).await;
            let mut other = TestClient::connect(mux).await;
            gone.start("s1", "hang").await;
            gone.start("s2", "hang").await;
            gone.expect_text("queued").await;
            gone.expect_text("queued").await;
            other.start("s1", "b b").await;
            other.expect_text("queued").await;

            // The 3 s limit on each frame is well inside the 5 s hang timeout,
            // and "s2" must not take the backend first.
            if close_message {
                gone.send_close().await;
            } else {
                drop(gone);
            }
            assert_done(&other.finish(1).await["s1"], "b", 2);
        }
    }
}
