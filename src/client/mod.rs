mod buffer;
pub mod router;

use std::sync::Arc;
use std::time::Instant;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::config::Config;
use crate::dispatch::{DispatchEvent, PendingRequest};
use crate::metrics::Metrics;
use crate::protocol::client::ClientMessage;
use crate::protocol::frame::MAX_STREAM_ID_BYTES;
use crate::shutdown::ShutdownPhase;
use crate::types::{ConnId, RequestId, StreamId};

use router::{BinaryRouter, ClientChannel, WriteWork};

/// Handle a single client WebSocket connection.
pub async fn handle_client(
    ws: WebSocketStream<TcpStream>,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
    config: Arc<Config>,
    metrics: Arc<Metrics>,
    client_addr: std::net::SocketAddr,
    phase_rx: watch::Receiver<ShutdownPhase>,
) {
    metrics.active_connections.inc();
    let conn_id = ConnId::next();
    let (ws_sink, mut ws_stream) = ws.split();

    let router = BinaryRouter::new(config.client_buffer_bytes);
    let channel = ClientChannel::new(router.clone(), metrics.clone());

    let mut writer_handle = tokio::spawn(client_writer(ws_sink, router.clone()));

    tracing::debug!(client = %client_addr, "client connected");

    loop {
        let msg_result = tokio::select! {
            msg_result = ws_stream.next() => msg_result,
            // Only a failed write ends the writer before the router is closed.
            _ = &mut writer_handle => break,
        };
        let msg = match msg_result {
            None => break,
            Some(Ok(m)) => m,
            Some(Err(e)) => {
                tracing::debug!(client = %client_addr, "ws read error: {e}");
                break;
            }
        };

        match msg {
            Message::Text(text) => {
                let parsed: ClientMessage = match serde_json::from_str(&text) {
                    Ok(m) => m,
                    Err(e) => {
                        tracing::warn!(client = %client_addr, "invalid message: {e}");
                        let err_json = serde_json::json!({
                            "type": "error",
                            "stream_id": "",
                            "message": format!("invalid message: {e}"),
                        });
                        channel.push_text(err_json.to_string());
                        continue;
                    }
                };

                match parsed {
                    // The id is not echoed: "" and over-long ids cannot tag a frame.
                    ClientMessage::Start { stream_id, .. }
                    | ClientMessage::Cancel { stream_id }
                        if !(1..=MAX_STREAM_ID_BYTES).contains(&stream_id.len()) =>
                    {
                        let err_json = serde_json::json!({
                            "type": "error",
                            "stream_id": "",
                            "message": format!(
                                "invalid stream_id: must be 1 to {MAX_STREAM_ID_BYTES} bytes of UTF-8, got {}",
                                stream_id.len()
                            ),
                        });
                        channel.push_text(err_json.to_string());
                    }
                    ClientMessage::Start {
                        stream_id,
                        text,
                        speaker_id,
                    } => {
                        if matches!(*phase_rx.borrow(), ShutdownPhase::Draining) {
                            let err_json = serde_json::json!({
                                "type": "error",
                                "stream_id": stream_id,
                                "message": "server shutting down",
                            });
                            channel.push_text(err_json.to_string());
                            continue;
                        }

                        let req = PendingRequest {
                            conn_id,
                            request_id: RequestId::next(),
                            stream_id: StreamId(stream_id),
                            text,
                            speaker_id,
                            channel: channel.clone(),
                            retries_remaining: config.max_retries,
                            created_at: Instant::now(),
                            tried_backends: Vec::new(),
                        };

                        if let Err(e) = dispatch_tx.try_send(DispatchEvent::NewRequest(req)) {
                            if dispatch_tx.send(e.into_inner()).await.is_err() {
                                tracing::error!("dispatcher channel closed");
                                break;
                            }
                        }
                    }
                    ClientMessage::Cancel { stream_id } => {
                        if dispatch_tx
                            .send(DispatchEvent::CancelStream {
                                conn_id,
                                stream_id: StreamId(stream_id),
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    ClientMessage::Close => {
                        tracing::debug!(client = %client_addr, "client sent close");
                        break;
                    }
                }
            }
            Message::Close(_) => {
                tracing::debug!(client = %client_addr, "client closed connection");
                break;
            }
            _ => {}
        }
    }

    router.close();
    // Before waiting for the writer, which a slow client can hold up.
    let _ = dispatch_tx
        .send(DispatchEvent::ClientDisconnected(conn_id))
        .await;
    // A handle that the select already took the result of must not be polled.
    if !writer_handle.is_finished() {
        let _ = writer_handle.await;
    }
    metrics.active_connections.dec();
    tracing::debug!(client = %client_addr, "client handler finished");
}

/// Dedicated writer task: drains the BinaryRouter and writes frames to the WS.
async fn client_writer(
    mut sink: futures_util::stream::SplitSink<WebSocketStream<TcpStream>, Message>,
    router: Arc<BinaryRouter>,
) {
    while let Some(work) = router.next_work().await {
        let msg = match work {
            WriteWork::Text(t) => Message::Text(t.into()),
            WriteWork::Chunk(b) => Message::Binary(b),
            WriteWork::Terminal(t) => Message::Text(t.into()),
        };

        if let Err(e) = sink.send(msg).await {
            tracing::debug!("client write error: {e}");
            router.close();
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    /// The server's write side is shut down while the client stays connected
    /// and silent, so only the failed write can end the connection.
    #[tokio::test]
    async fn failed_write_reports_the_disconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}/v1/ws/speech");
        let client = tokio::spawn(async move { tokio_tungstenite::connect_async(url).await });
        let server_side = listener.accept().await.unwrap().0.into_std().unwrap();
        let write_side = server_side.try_clone().unwrap();
        let server_side = TcpStream::from_std(server_side).unwrap();
        let ws = tokio_tungstenite::accept_async(server_side).await.unwrap();
        let (mut client, _) = client.await.unwrap().unwrap();

        let (dispatch_tx, mut dispatch_rx) = mpsc::channel(16);
        let (_phase_tx, phase_rx) = watch::channel(ShutdownPhase::Running);
        let config = crate::test_support::config(Vec::new());
        let metrics = Arc::new(Metrics::new().unwrap());
        let handler = handle_client(ws, dispatch_tx, config, metrics, addr, phase_rx);
        let handler = tokio::spawn(handler);

        let start = r#"{"type":"start","stream_id":"s1","text":"hi"}"#;
        client.send(Message::text(start)).await.unwrap();
        let Some(DispatchEvent::NewRequest(req)) = dispatch_rx.recv().await else {
            panic!("expected the request");
        };
        write_side.shutdown(std::net::Shutdown::Write).unwrap();
        req.channel.push_text("cannot be written".into());

        let event = timeout(Duration::from_secs(1), dispatch_rx.recv()).await;
        let Ok(Some(DispatchEvent::ClientDisconnected(conn_id))) = event else {
            panic!("no disconnect after a failed write");
        };
        assert_eq!(conn_id, req.conn_id);
        timeout(Duration::from_secs(1), handler)
            .await
            .unwrap()
            .unwrap();
    }
}
