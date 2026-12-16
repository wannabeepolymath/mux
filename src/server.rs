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

                tokio::spawn(async move {
                    match accept_async(tcp_stream).await {
                        Ok(ws) => {
                            client::handle_client(ws, dispatch_tx, config, metrics, addr).await;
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
    use std::sync::Arc;
    use std::time::Duration;

    use crate::test_support::{Mux, StreamResult, TestClient, config, spawn_mux};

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
            let mut c = TestClient::connect(mux.addr).await;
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
        let mut short = TestClient::connect(mux.addr).await;
        let mut long = TestClient::connect(mux.addr).await;
        short.start("req-1", "a until:short").await;
        long.start("req-1", "b until:long b").await;
        mux.started("a until:short").await;
        mux.started("b until:long b").await;

        mux.release("short");
        assert_done(&short.finish(1).await["req-1"], "a", 1);
        mux.release("long");
        assert_done(&long.finish(1).await["req-1"], "b", 2);
    }

    #[tokio::test]
    async fn cancel_does_not_reach_another_connections_in_flight_stream() {
        let mux = spawn_mux(1).await;
        let mut victim = TestClient::connect(mux.addr).await;
        let mut other = TestClient::connect(mux.addr).await;
        victim.start("s1", "v until:cancelled v").await;
        mux.started("v until:cancelled v").await;

        other.cancel("s1").await;
        other.sync().await;
        mux.release("cancelled");
        assert_done(&victim.finish(1).await["s1"], "v", 2);
    }

    #[tokio::test]
    async fn cancel_of_a_queued_request_removes_only_that_connections() {
        let mux = spawn_mux(1).await;
        let mut holder = TestClient::connect(mux.addr).await;
        let mut first = TestClient::connect(mux.addr).await;
        let mut second = TestClient::connect(mux.addr).await;
        holder.start("hold", "h until:cancelled").await;
        mux.started("h until:cancelled").await;
        first.start("s1", "a a").await;
        first.expect_text("queued").await;
        second.start("s1", "b b").await;
        second.expect_text("queued").await;
        assert_eq!(mux.health().await.queue_depth, 2);

        second.cancel("s1").await;
        second.sync().await;
        assert_eq!(mux.health().await.queue_depth, 1);
        // Accepted only if the cancel removed `second`'s own request.
        second.start("s1", "c c c").await;
        second.expect_text("queued").await;

        mux.release("cancelled");
        assert_done(&first.finish(1).await["s1"], "a", 2);
        assert_done(&second.finish(1).await["s1"], "c", 3);
        let texts = mux.backends[0].seen.lock().unwrap().texts.clone();
        assert_eq!(texts, ["h until:cancelled", "a a", "c c c"]);
    }

    #[tokio::test]
    async fn duplicate_live_id_is_rejected_and_slots_stay_exact() {
        let mux = spawn_mux(4).await;
        let mut c = TestClient::connect(mux.addr).await;
        c.start("s1", "one one until:rejected one").await;
        c.expect_text("queued").await;
        mux.started("one one until:rejected one").await;

        // The empty text must not route its error through the live stream.
        for dup in ["dup dup", ""] {
            c.start("s1", dup).await;
            let err = c.expect_text("error").await;
            assert_eq!(err["stream_id"], "", "ends the live stream: {err}");
            let message = err["message"].as_str().unwrap();
            assert!(message.contains(r#""s1": already active"#), "{message}");
        }
        mux.release("rejected");
        let result = &c.finish(1).await["s1"];
        assert_done(result, "one", 3);
        assert_eq!(result.terminal["audio_duration"], 3.0);

        // Exactly four slots are free again, and the id is reusable.
        for id in ["s1", "s2", "s3", "s4"] {
            c.start(id, &format!("{id} until:full {id}")).await;
            c.expect_text("queued").await;
        }
        c.start("s5", "five").await;
        let err = c.expect_text("error").await;
        assert_eq!(err["stream_id"], "s5");
        assert!(err["message"].as_str().unwrap().contains("stream limit"));
        mux.release("full");
        let results = c.finish(4).await;
        for id in ["s1", "s2", "s3", "s4"] {
            assert_done(&results[id], id, 2);
        }
    }

    /// The old attempt has read its `done` and only waits for the backend to
    /// close, so it completes as a success after the cancel.
    #[tokio::test]
    async fn id_reused_after_cancel_survives_the_old_completion() {
        let mut mux = spawn_mux(2).await;
        let mut config = config(mux.backends.iter().map(|b| b.addr).collect());
        Arc::get_mut(&mut config).unwrap().drain_timeout = Duration::from_secs(60);
        let backends = mux.backends;
        mux = Mux::spawn_with(config).await;
        mux.backends = backends;

        let mut c = TestClient::connect(mux.addr).await;
        c.start("s1", "old done until:reused").await;
        mux.wait_for(|h| h.backends.iter().any(|b| b.state == "draining"))
            .await;
        c.cancel("s1").await;
        c.start("s1", "new until:completed new").await;
        mux.started("new until:completed new").await;

        assert_eq!(mux.health().await.active_streams, 2);
        mux.release("reused");
        mux.wait_for(|h| h.active_streams == 1).await;
        mux.release("completed");

        let result = &c.finish(1).await["s1"];
        assert_done(result, "new", 2);
        assert_eq!(result.terminal["audio_duration"], 2.0);
        c.sync().await; // nothing followed the terminal
    }

    #[tokio::test]
    async fn stream_id_length_is_validated_in_bytes() {
        let mux = spawn_mux(1).await;
        let mut c = TestClient::connect(mux.addr).await;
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
        let mut c = TestClient::connect(mux.addr).await;
        for id in ["s1", "s2", "s3", "s4"] {
            let text = format!("{id} until:judged");
            c.start(id, &text).await;
            c.expect_text("queued").await;
            mux.started(&text).await;
        }

        c.cancel("s1").await;
        c.start("s5", "s5 until:judged").await;
        assert_eq!(c.expect_text("queued").await["stream_id"], "s5");
        c.start("s6", "six").await;
        let err = c.expect_text("error").await;
        assert_eq!(err["stream_id"], "s6");
        assert!(err["message"].as_str().unwrap().contains("stream limit"));

        mux.release("judged");
        let results = c.finish(4).await;
        for id in ["s2", "s3", "s4", "s5"] {
            assert_done(&results[id], id, 1);
        }
    }

    #[tokio::test]
    async fn disconnect_frees_a_silent_backend_for_other_connections() {
        for close_message in [false, true] {
            let mux = spawn_mux(1).await;
            let mut gone = TestClient::connect(mux.addr).await;
            let mut other = TestClient::connect(mux.addr).await;
            gone.start("s1", "hang").await;
            mux.started("hang").await;
            gone.start("s2", "queued").await;
            gone.expect_text("queued").await;
            gone.expect_text("queued").await;
            other.start("s1", "b b").await;
            other.expect_text("queued").await;
            let health = mux.health().await;
            assert_eq!((health.active_streams, health.queue_depth), (1, 2));

            // Nothing but the disconnect frees the backend: the hang timeout
            // is longer than the client waits.
            if close_message {
                gone.send_close().await;
            } else {
                drop(gone);
            }
            assert_done(&other.finish(1).await["s1"], "b", 2);
            let texts = mux.backends[0].seen.lock().unwrap().texts.clone();
            assert_eq!(texts, ["hang", "b b"], "the queued request ran");
        }
    }

    #[tokio::test]
    async fn starts_during_shutdown_are_rejected_without_ending_a_live_stream() {
        let mux = spawn_mux(2).await;
        let mut c = TestClient::connect(mux.addr).await;
        c.start("s1", "one until:rejected one").await;
        c.expect_text("queued").await;
        mux.started("one until:rejected one").await;
        let drained = mux.begin_shutdown().await;

        c.start("s1", "dup").await;
        let err = c.expect_text("error").await;
        assert_eq!(err["stream_id"], "", "ends the live stream: {err}");
        c.start("s2", "two").await;
        let err = c.expect_text("error").await;
        assert_eq!(err["stream_id"], "s2");
        assert_eq!(err["message"], "server shutting down");

        mux.release("rejected");
        assert_done(&c.finish(1).await["s1"], "one", 2);
        drained.await.unwrap();
    }
}
