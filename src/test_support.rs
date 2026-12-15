//! In-process fake backend, multiplexer and client shared by the test modules.
//! Everything listens on `127.0.0.1:0`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::config::Config;
use crate::dispatch::Dispatcher;
use crate::metrics::Metrics;
use crate::shutdown::ShutdownPhase;

pub fn config(backend_addrs: Vec<SocketAddr>) -> Arc<Config> {
    Arc::new(Config {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        metrics_addr: "127.0.0.1:0".parse().unwrap(),
        backend_addrs,
        hang_timeout: Duration::from_secs(5),
        circuit_threshold: 3,
        circuit_cooldown: Duration::from_secs(1),
        max_queue_depth: 64,
        max_streams_per_conn: 4,
        max_retries: 3,
        drain_timeout: Duration::from_millis(100),
        connect_timeout: Duration::from_secs(3),
        client_buffer_bytes: 262144,
        shutdown_timeout: Duration::from_secs(5),
    })
}

/// Backend that answers a `start` with one binary chunk per word of its text
/// (the chunk is the word itself), 20 ms apart, then `done` with the word
/// count as `audio_duration`, then closes. The text "hang" gets no answer.
pub async fn spawn_backend() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            tokio::spawn(serve_one_request(tcp));
        }
    });
    addr
}

async fn serve_one_request(tcp: TcpStream) -> Option<()> {
    let mut ws = tokio_tungstenite::accept_async(tcp).await.ok()?;
    let start = ws.next().await?.ok()?.into_text().ok()?;
    let start: Value = serde_json::from_str(&start).ok()?;
    let words: Vec<&str> = start["text"].as_str()?.split_whitespace().collect();
    if words == ["hang"] {
        while ws.next().await?.is_ok() {}
        return None;
    }

    let queued = json!({"type": "queued", "queue_depth": 0});
    ws.send(Message::text(queued.to_string())).await.ok()?;
    for word in &words {
        tokio::time::sleep(Duration::from_millis(20)).await;
        ws.send(Message::binary(word.as_bytes().to_vec()))
            .await
            .ok()?;
    }
    let done = json!({"type": "done", "audio_duration": words.len() as f64});
    ws.send(Message::text(done.to_string())).await.ok()?;
    ws.close(None).await.ok()
}

/// Run the real dispatcher and client server against `backends` fake backends.
pub async fn spawn_mux(backends: usize) -> SocketAddr {
    let mut addrs = Vec::new();
    for _ in 0..backends {
        addrs.push(spawn_backend().await);
    }
    let config = config(addrs);
    let metrics = Arc::new(Metrics::new().unwrap());
    let dispatcher = Dispatcher::new(config.clone(), metrics.clone());
    let dispatch_tx = dispatcher.sender();
    tokio::spawn(dispatcher.run());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        // Held for the server's lifetime: a closed phase channel would spin it.
        let (_phase_tx, phase_rx) = watch::channel(ShutdownPhase::Running);
        crate::server::run_server(listener, dispatch_tx, config, metrics, phase_rx).await;
    });
    addr
}

#[derive(Debug)]
pub enum Frame {
    Text(Value),
    /// Stream id from the frame header, and the payload (a word of the text).
    Audio(String, String),
}

/// What one stream received: its audio words in order, and its terminal frame.
#[derive(Debug)]
pub struct StreamResult {
    pub words: Vec<String>,
    pub terminal: Value,
}

pub struct TestClient(WebSocketStream<MaybeTlsStream<TcpStream>>);

impl TestClient {
    pub async fn connect(mux: SocketAddr) -> Self {
        let url = format!("ws://{mux}/v1/ws/speech");
        Self(tokio_tungstenite::connect_async(url).await.unwrap().0)
    }

    pub async fn start(&mut self, stream_id: &str, text: &str) {
        let msg = json!({"type": "start", "stream_id": stream_id, "text": text, "speaker_id": 0});
        self.0.send(Message::text(msg.to_string())).await.unwrap();
    }

    pub async fn cancel(&mut self, stream_id: &str) {
        let msg = json!({"type": "cancel", "stream_id": stream_id});
        self.0.send(Message::text(msg.to_string())).await.unwrap();
    }

    pub async fn send_close(&mut self) {
        let msg = json!({"type": "close"});
        self.0.send(Message::text(msg.to_string())).await.unwrap();
    }

    /// Next frame from the multiplexer; panics if none arrives in 3 s.
    pub async fn next(&mut self) -> Frame {
        let msg = tokio::time::timeout(Duration::from_secs(3), self.0.next())
            .await
            .expect("no frame from the multiplexer within 3s")
            .expect("multiplexer closed the connection")
            .unwrap();
        match msg {
            Message::Text(t) => Frame::Text(serde_json::from_str(&t).unwrap()),
            Message::Binary(b) => {
                let (id, payload) = b[1..].split_at(b[0] as usize);
                let utf8 = |s: &[u8]| String::from_utf8(s.to_vec()).unwrap();
                Frame::Audio(utf8(id), utf8(payload))
            }
            other => panic!("unexpected frame {other:?}"),
        }
    }

    /// Skip audio until the next text frame, which must have type `kind`.
    pub async fn expect_text(&mut self, kind: &str) -> Value {
        loop {
            if let Frame::Text(v) = self.next().await {
                assert_eq!(v["type"], kind, "unexpected frame {v}");
                return v;
            }
        }
    }

    /// Read until `n` streams have received their terminal frame.
    pub async fn finish(&mut self, n: usize) -> HashMap<String, StreamResult> {
        let mut audio: HashMap<String, Vec<String>> = HashMap::new();
        let mut results = HashMap::new();
        while results.len() < n {
            match self.next().await {
                Frame::Audio(id, word) => audio.entry(id).or_default().push(word),
                Frame::Text(v) if v["type"] == "queued" => {}
                Frame::Text(terminal) => {
                    let id = terminal["stream_id"].as_str().unwrap().to_owned();
                    let words = audio.remove(&id).unwrap_or_default();
                    results.insert(id, StreamResult { words, terminal });
                }
            }
        }
        results
    }
}
