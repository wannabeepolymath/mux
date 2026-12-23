> **Historical document.** This records the plan of 2026-05-19. The code has changed since;
> `DESIGN.md` describes the present state.

# Graceful Shutdown Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add graceful SIGINT/SIGTERM shutdown to the TTS multiplexer: drain in-flight streams within a bounded deadline, reject queued + new requests with `error` frames, and report `503 draining` on `/health` during the drain.

**Architecture:** A `tokio::sync::watch<ShutdownPhase>` carries the drain signal to the accept loop, client readers, and the `/health` handler. The dispatcher learns about drain via two new `DispatchEvent` variants (`BeginShutdown { done_tx }`, `ForceCancelAll`) so its state mutations stay serialised in the actor. `main` orchestrates: flip watch → send `BeginShutdown` → race `done_tx` vs sleep(timeout) → on timeout send `ForceCancelAll` and grace-flush for 500 ms → drop sender → exit.

**Tech Stack:** Rust 2024 / tokio 1 (full features — `signal` and `sync::watch` already available), axum 0.8, clap 4, prometheus 0.13. No new dependencies.

**Spec:** `docs/superpowers/specs/2026-05-19-graceful-shutdown-design.md`

---

## File map

- **Create** `src/shutdown.rs` — `ShutdownPhase` enum, `signal_task`, and the orchestration function called from `main`.
- **Modify** `src/main.rs` — wire watch, signal task, orchestration call.
- **Modify** `src/config.rs` — add `--shutdown-timeout-secs` CLI flag and `Config.shutdown_timeout` field.
- **Modify** `src/dispatch/mod.rs` — add `BeginShutdown` + `ForceCancelAll` events, `shutting_down` + `drain_done_tx` fields, change `in_flight` map value type, new handlers, hook into `handle_new_request` and `handle_stream_completed`.
- **Modify** `src/server.rs` — accept `phase_rx`, wrap accept in `select!`, plumb into `handle_client`.
- **Modify** `src/client/mod.rs` — accept `phase_rx`, reject new Starts when Draining.
- **Modify** `src/health.rs` — accept `phase_rx`, return 503 when Draining.
- **Modify** `src/metrics.rs` — add `mux_shutdown_force_cancelled_total` counter.
- **Modify** `assignment/test_client.py` — add `--shutdown-test` mode for end-to-end verification.

Estimated diff size: ~80 LOC of production code, ~120 LOC of tests.

---

## Task 1: Add ShutdownPhase + Config flag + force-cancel metric

Foundation types and config wiring. No behavior change yet — code still compiles and existing tests pass.

**Files:**
- Create: `src/shutdown.rs`
- Modify: `src/main.rs:1-10` (mod declaration)
- Modify: `src/config.rs:1-100`
- Modify: `src/metrics.rs:1-135`

- [ ] **Step 1.1: Create the shutdown module skeleton**

Create `src/shutdown.rs`:

```rust
//! Graceful-shutdown orchestration: signal handling, phase watch, and the
//! sequence main runs after a signal is received. See
//! `docs/superpowers/specs/2026-05-19-graceful-shutdown-design.md`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownPhase {
    Running,
    Draining,
}
```

- [ ] **Step 1.2: Register the module in main.rs**

In `src/main.rs`, add `mod shutdown;` alongside the other `mod` lines (after `mod server;`).

- [ ] **Step 1.3: Add CLI flag and config field**

In `src/config.rs`, inside `CliArgs`, after the `client_buffer_bytes` field:

```rust
    /// Maximum time to wait for in-flight streams during graceful shutdown.
    /// After this, in-flight streams are force-cancelled and the process exits.
    #[arg(long, default_value = "30")]
    pub shutdown_timeout_secs: u64,
```

Inside `Config`, after the `client_buffer_bytes` field:

```rust
    pub shutdown_timeout: Duration,
```

Inside `Config::from_cli`, after the `client_buffer_bytes` assignment:

```rust
            shutdown_timeout: Duration::from_secs(args.shutdown_timeout_secs),
```

- [ ] **Step 1.4: Add the force-cancel counter to Metrics**

In `src/metrics.rs`, inside the `Metrics` struct (after `backpressure_drops_total`):

```rust
    /// Lifetime count of in-flight streams force-cancelled because the
    /// graceful-shutdown deadline expired. Should normally be 0.
    pub shutdown_force_cancelled_total: IntCounter,
```

Inside `Metrics::new`, after the `backpressure_drops_total` registration:

```rust
        let shutdown_force_cancelled_total = IntCounter::with_opts(Opts::new(
            "mux_shutdown_force_cancelled_total",
            "In-flight streams force-cancelled by graceful-shutdown deadline",
        ))?;
        registry.register(Box::new(shutdown_force_cancelled_total.clone()))?;
```

In the `Ok(Self { ... })` block, add `shutdown_force_cancelled_total,`.

In the existing test config in `src/dispatch/mod.rs:830-847` and any other test config helpers, add `shutdown_timeout: Duration::from_secs(5),` to keep tests compiling.

- [ ] **Step 1.5: Verify compiles and existing tests still pass**

Run: `cargo test --release`
Expected: PASS (all existing tests, no new tests yet).

- [ ] **Step 1.6: Commit**

```bash
git add src/shutdown.rs src/main.rs src/config.rs src/metrics.rs src/dispatch/mod.rs
git commit -m "graceful shutdown: ShutdownPhase, --shutdown-timeout-secs, force-cancel counter"
```

---

## Task 2: Extend dispatcher's in_flight map to carry ClientChannel

The dispatcher's `in_flight` currently stores only the cancel oneshot. For force-cancel we need the `ClientChannel` so we can push the shutdown-error frame directly. Pure refactor; no behavior change.

**Files:**
- Modify: `src/dispatch/mod.rs:80-91, 619-672` (struct definition + `dispatch_to` insert site + `handle_stream_completed` remove site + `handle_cancel`)

- [ ] **Step 2.1: Change the map's value type**

In `src/dispatch/mod.rs`, change the field:

```rust
    in_flight: HashMap<StreamId, (oneshot::Sender<()>, ClientChannel)>,
```

- [ ] **Step 2.2: Update the insert site in `dispatch_to`**

In `src/dispatch/mod.rs` around line 649, change:

```rust
        self.in_flight.insert(req.stream_id.clone(), cancel_tx);
```

to:

```rust
        self.in_flight
            .insert(req.stream_id.clone(), (cancel_tx, req.channel.clone()));
```

- [ ] **Step 2.3: Update remove sites**

In `handle_cancel` (around line 564), the existing pattern:

```rust
        if let Some(cancel_tx) = self.in_flight.remove(stream_id) {
            let _ = cancel_tx.send(());
```

becomes:

```rust
        if let Some((cancel_tx, _channel)) = self.in_flight.remove(stream_id) {
            let _ = cancel_tx.send(());
```

In `handle_stream_completed` (around line 216), the existing `self.in_flight.remove(&result.stream_id);` line needs no change — `HashMap::remove` returns `Option<V>` and the result is discarded.

- [ ] **Step 2.4: Run tests**

Run: `cargo test --release`
Expected: PASS (existing `drain_tests` and cancellation tests).

- [ ] **Step 2.5: Commit**

```bash
git add src/dispatch/mod.rs
git commit -m "graceful shutdown: store ClientChannel alongside cancel oneshot in in_flight"
```

---

## Task 3: Add BeginShutdown event + handle_begin_shutdown (TDD)

Dispatcher learns to begin draining: flush queue with error frames, mark `shutting_down`, store `done_tx`, fire it immediately if nothing is in flight.

**Files:**
- Modify: `src/dispatch/mod.rs:26-54` (DispatchEvent enum)
- Modify: `src/dispatch/mod.rs:80-128` (Dispatcher struct + `new` + run match arm)
- Modify: `src/dispatch/mod.rs:825-931` (drain_tests module — add new tests)

- [ ] **Step 3.1: Write the failing test for queue-flush behavior**

Append to the `drain_tests` module at the bottom of `src/dispatch/mod.rs`:

```rust
    #[tokio::test]
    async fn begin_shutdown_drains_queue_with_error_frames() {
        let config = test_config();
        let metrics = Arc::new(Metrics::new().unwrap());
        let mut dispatcher = Dispatcher::new(config.clone(), metrics.clone());

        use crate::client::router::{BinaryRouter, ClientChannel, WriteWork};
        use std::sync::atomic::AtomicUsize;

        let router = BinaryRouter::new(4096);
        let channel = ClientChannel::new(router.clone(), metrics.clone());
        let active_count = Arc::new(AtomicUsize::new(2));

        for sid in ["s1", "s2"] {
            let req = PendingRequest {
                stream_id: StreamId::from(sid),
                text: "hi".into(),
                speaker_id: 0,
                channel: channel.clone(),
                retries_remaining: 0,
                created_at: std::time::Instant::now(),
                active_count: active_count.clone(),
                tried_backends: Vec::new(),
            };
            dispatcher.queue.push_back(req).unwrap();
        }

        let (done_tx, mut done_rx) = oneshot::channel();
        dispatcher.handle_begin_shutdown(done_tx);

        // Queue must be empty and active_count decremented twice.
        assert_eq!(dispatcher.queue.len(), 0);
        assert_eq!(active_count.load(std::sync::atomic::Ordering::Relaxed), 0);

        // Each request got exactly one error terminal frame on its stream.
        // Drain the router and check.
        let mut terminals: Vec<String> = Vec::new();
        while let Some(work) = tokio::time::timeout(
            std::time::Duration::from_millis(10),
            router.next_work(),
        )
        .await
        .ok()
        .flatten()
        {
            if let WriteWork::Terminal(t) = work {
                terminals.push(t);
            }
        }
        assert_eq!(terminals.len(), 2);
        assert!(terminals.iter().all(|t| t.contains("\"type\":\"error\"")));
        assert!(terminals.iter().all(|t| t.contains("server shutting down")));

        // done_tx fired immediately because no in-flight streams.
        assert!(done_rx.try_recv().is_ok());
    }
```

- [ ] **Step 3.2: Run test to verify it fails**

Run: `cargo test --release drain_tests::begin_shutdown_drains_queue_with_error_frames`
Expected: FAIL with "no method named `handle_begin_shutdown`".

- [ ] **Step 3.3: Add the DispatchEvent variant**

In `src/dispatch/mod.rs`, inside the `DispatchEvent` enum (after `DrainStarted`):

```rust
    /// Begin graceful shutdown: drain queue with error frames, set
    /// shutting_down=true, and signal `done_tx` once the queue is empty AND
    /// no backend is in Busy/Draining.
    BeginShutdown { done_tx: oneshot::Sender<()> },
```

- [ ] **Step 3.4: Add the new fields to Dispatcher**

In the `Dispatcher` struct definition:

```rust
    shutting_down: bool,
    drain_done_tx: Option<oneshot::Sender<()>>,
```

In `Dispatcher::new` (the `Self { ... }` block):

```rust
            shutting_down: false,
            drain_done_tx: None,
```

- [ ] **Step 3.5: Implement `handle_begin_shutdown` and `maybe_signal_drain_complete`**

Add these methods to `impl Dispatcher` (place after `handle_drain_started`):

```rust
    /// Enter shutdown mode: flush pending queue with error frames and
    /// remember `done_tx` so we can fire it when the drain condition is met.
    /// If no streams are in flight when called, fires `done_tx` immediately.
    fn handle_begin_shutdown(&mut self, done_tx: oneshot::Sender<()>) {
        if self.shutting_down {
            tracing::warn!("BeginShutdown received while already shutting down; ignoring");
            return;
        }
        self.shutting_down = true;
        self.drain_done_tx = Some(done_tx);

        let mut flushed = 0u64;
        // Use the existing remove_at(0) API; BoundedQueue has no pop_front.
        while let Some(req) = self.queue.remove_at(0) {
            req.active_count.fetch_sub(1, Ordering::Relaxed);
            let err = ServerMessage::Error {
                stream_id: req.stream_id.0.clone(),
                message: "server shutting down".into(),
            };
            req.channel.push_terminal(&req.stream_id, err.to_json());
            flushed += 1;
        }
        if flushed > 0 {
            self.metrics
                .requests_total
                .with_label_values(&["error"])
                .inc_by(flushed);
        }
        self.metrics.queue_depth.set(0);

        tracing::info!(flushed, "begin shutdown: queue drained, awaiting in-flight");
        self.maybe_signal_drain_complete();
    }

    /// Fire `drain_done_tx` if (a) we are shutting down, (b) the queue is
    /// empty, and (c) no backend is in Busy or Draining. Idle Ready/Connecting/
    /// Disconnected backends do NOT block — they will be dropped when main
    /// drops the dispatcher sender.
    fn maybe_signal_drain_complete(&mut self) {
        if !self.shutting_down {
            return;
        }
        if self.queue.len() != 0 {
            return;
        }
        let any_in_use = self.backends.iter().any(|b| {
            matches!(b.state, BackendState::Busy | BackendState::Draining)
        });
        if any_in_use {
            return;
        }
        if let Some(tx) = self.drain_done_tx.take() {
            tracing::info!("drain complete: signalling main");
            let _ = tx.send(());
        }
    }
```

- [ ] **Step 3.6: Wire the new variant into the run loop**

In the `match event { ... }` block inside `Dispatcher::run`, add:

```rust
                DispatchEvent::BeginShutdown { done_tx } => {
                    self.handle_begin_shutdown(done_tx);
                }
```

- [ ] **Step 3.7: Run the test to verify it passes**

Run: `cargo test --release drain_tests::begin_shutdown_drains_queue_with_error_frames`
Expected: PASS.

- [ ] **Step 3.8: Add the second test: ready backend does NOT block done**

Append to `drain_tests`:

```rust
    #[tokio::test]
    async fn begin_shutdown_with_only_ready_backend_signals_done_immediately() {
        let config = test_config();
        let metrics = Arc::new(Metrics::new().unwrap());
        let mut dispatcher = Dispatcher::new(config, metrics);

        // Backend in Ready (warm slot, idle) must not block done.
        dispatcher.backends[0].state = BackendState::Ready;

        let (done_tx, mut done_rx) = oneshot::channel();
        dispatcher.handle_begin_shutdown(done_tx);

        assert!(
            done_rx.try_recv().is_ok(),
            "idle Ready backend must not block drain completion"
        );
    }

    #[tokio::test]
    async fn begin_shutdown_with_busy_backend_does_not_signal_done() {
        let config = test_config();
        let metrics = Arc::new(Metrics::new().unwrap());
        let mut dispatcher = Dispatcher::new(config, metrics);

        dispatcher.backends[0].state = BackendState::Busy;

        let (done_tx, mut done_rx) = oneshot::channel();
        dispatcher.handle_begin_shutdown(done_tx);

        assert!(
            done_rx.try_recv().is_err(),
            "Busy backend must hold drain open"
        );
    }
```

- [ ] **Step 3.9: Run all dispatcher tests**

Run: `cargo test --release dispatch`
Expected: PASS.

- [ ] **Step 3.10: Commit**

```bash
git add src/dispatch/mod.rs
git commit -m "graceful shutdown: dispatcher BeginShutdown drains queue and signals done"
```

---

## Task 4: Add ForceCancelAll event + handler (TDD)

Dispatcher learns to terminate everything on deadline expiry: push shutdown-error to each in-flight stream's channel and fire its cancel oneshot.

**Files:**
- Modify: `src/dispatch/mod.rs` (DispatchEvent + run match + new handler + drain_tests)

- [ ] **Step 4.1: Write the failing test**

Append to `drain_tests`:

```rust
    #[tokio::test]
    async fn force_cancel_all_pushes_error_and_signals_cancel() {
        let config = test_config();
        let metrics = Arc::new(Metrics::new().unwrap());
        let mut dispatcher = Dispatcher::new(config, metrics.clone());

        use crate::client::router::{BinaryRouter, ClientChannel, WriteWork};

        let router = BinaryRouter::new(4096);
        let channel = ClientChannel::new(router.clone(), metrics.clone());

        let (tx1, mut rx1) = oneshot::channel();
        let (tx2, mut rx2) = oneshot::channel();
        dispatcher
            .in_flight
            .insert(StreamId::from("s1"), (tx1, channel.clone()));
        dispatcher
            .in_flight
            .insert(StreamId::from("s2"), (tx2, channel.clone()));

        dispatcher.handle_force_cancel_all();

        // Both cancel oneshots fired.
        assert!(rx1.try_recv().is_ok());
        assert!(rx2.try_recv().is_ok());

        // in_flight is drained.
        assert!(dispatcher.in_flight.is_empty());

        // Each stream got one error terminal frame mentioning the deadline.
        let mut terminals = Vec::new();
        while let Some(work) = tokio::time::timeout(
            std::time::Duration::from_millis(10),
            router.next_work(),
        )
        .await
        .ok()
        .flatten()
        {
            if let WriteWork::Terminal(t) = work {
                terminals.push(t);
            }
        }
        assert_eq!(terminals.len(), 2);
        assert!(terminals.iter().all(|t| t.contains("deadline exceeded")));

        // Counter incremented by 2.
        assert_eq!(metrics.shutdown_force_cancelled_total.get(), 2);
    }
```

- [ ] **Step 4.2: Run test, verify it fails**

Run: `cargo test --release drain_tests::force_cancel_all_pushes_error_and_signals_cancel`
Expected: FAIL with "no method named `handle_force_cancel_all`".

- [ ] **Step 4.3: Add the event variant**

In `DispatchEvent`:

```rust
    /// Force-cancel every in-flight stream and push a "deadline exceeded"
    /// error frame to each client channel. Fired by main when the shutdown
    /// timer expires before the dispatcher signals drain-complete.
    ForceCancelAll,
```

- [ ] **Step 4.4: Implement the handler**

Add to `impl Dispatcher` (after `handle_begin_shutdown`):

```rust
    fn handle_force_cancel_all(&mut self) {
        let drained: Vec<_> = self.in_flight.drain().collect();
        let count = drained.len() as u64;
        for (stream_id, (cancel_tx, channel)) in drained {
            let err = ServerMessage::Error {
                stream_id: stream_id.0.clone(),
                message: "server shutting down: deadline exceeded".into(),
            };
            channel.push_terminal(&stream_id, err.to_json());
            let _ = cancel_tx.send(());
        }
        if count > 0 {
            self.metrics.shutdown_force_cancelled_total.inc_by(count);
            tracing::warn!(count, "shutdown deadline expired; force-cancelled in-flight streams");
        }
    }
```

- [ ] **Step 4.5: Wire into the run loop**

In the `match event { ... }`:

```rust
                DispatchEvent::ForceCancelAll => self.handle_force_cancel_all(),
```

- [ ] **Step 4.6: Run the test, verify it passes**

Run: `cargo test --release drain_tests::force_cancel_all_pushes_error_and_signals_cancel`
Expected: PASS.

- [ ] **Step 4.7: Commit**

```bash
git add src/dispatch/mod.rs
git commit -m "graceful shutdown: dispatcher ForceCancelAll terminates and notifies in-flight"
```

---

## Task 5: Reject new requests during shutdown + hook into stream-completion (TDD)

Two dispatcher edits: (a) `handle_new_request` rejects when `shutting_down` so events already in flight on the mpsc when the watch flipped get a clean error; (b) `handle_stream_completed` calls `maybe_signal_drain_complete` so the drain finishes naturally as in-flight streams resolve.

**Files:**
- Modify: `src/dispatch/mod.rs:171-210, 212-452` (`handle_new_request`, `handle_stream_completed`)

- [ ] **Step 5.1: Write the failing test for new-request rejection**

Append to `drain_tests`:

```rust
    #[tokio::test]
    async fn new_request_during_shutdown_is_rejected_with_error() {
        let config = test_config();
        let metrics = Arc::new(Metrics::new().unwrap());
        let mut dispatcher = Dispatcher::new(config, metrics.clone());

        use crate::client::router::{BinaryRouter, ClientChannel, WriteWork};
        use std::sync::atomic::AtomicUsize;

        // Put the dispatcher in shutdown mode (no in-flight, no queue).
        let (done_tx, _done_rx) = oneshot::channel();
        dispatcher.handle_begin_shutdown(done_tx);

        let router = BinaryRouter::new(4096);
        let channel = ClientChannel::new(router.clone(), metrics.clone());
        let active_count = Arc::new(AtomicUsize::new(1));

        let req = PendingRequest {
            stream_id: StreamId::from("late"),
            text: "still trying".into(),
            speaker_id: 0,
            channel,
            retries_remaining: 0,
            created_at: std::time::Instant::now(),
            active_count: active_count.clone(),
            tried_backends: Vec::new(),
        };
        dispatcher.handle_new_request(req);

        // Active count decremented.
        assert_eq!(active_count.load(std::sync::atomic::Ordering::Relaxed), 0);

        // Queue still empty (request was not enqueued).
        assert_eq!(dispatcher.queue.len(), 0);

        // Client got exactly one error terminal frame.
        let mut terminals = Vec::new();
        while let Some(work) = tokio::time::timeout(
            std::time::Duration::from_millis(10),
            router.next_work(),
        )
        .await
        .ok()
        .flatten()
        {
            if let WriteWork::Terminal(t) = work {
                terminals.push(t);
            }
        }
        assert_eq!(terminals.len(), 1);
        assert!(terminals[0].contains("server shutting down"));
    }
```

- [ ] **Step 5.2: Run, verify it fails**

Run: `cargo test --release drain_tests::new_request_during_shutdown_is_rejected_with_error`
Expected: FAIL (current `handle_new_request` doesn't know about shutdown — it would enqueue, then never dispatch because no backend is available, but the request would just sit in queue).

- [ ] **Step 5.3: Add the early-return path in `handle_new_request`**

In `src/dispatch/mod.rs`, at the very top of `handle_new_request` (before the empty-text check):

```rust
        if self.shutting_down {
            req.active_count.fetch_sub(1, Ordering::Relaxed);
            self.metrics
                .requests_total
                .with_label_values(&["error"])
                .inc();
            let err = ServerMessage::Error {
                stream_id: req.stream_id.0.clone(),
                message: "server shutting down".into(),
            };
            req.channel.push_terminal(&req.stream_id, err.to_json());
            return;
        }
```

- [ ] **Step 5.4: Run, verify it passes**

Run: `cargo test --release drain_tests::new_request_during_shutdown_is_rejected_with_error`
Expected: PASS.

- [ ] **Step 5.5: Hook `maybe_signal_drain_complete` into `handle_stream_completed`**

At the very bottom of `handle_stream_completed` (after `self.try_dispatch();` at the end of the method, around line 451):

```rust
        self.maybe_signal_drain_complete();
```

This is needed so a stream resolving via the natural happy path (Success, Cancelled, etc.) progresses the drain.

- [ ] **Step 5.6: Run all dispatcher tests**

Run: `cargo test --release dispatch`
Expected: PASS.

- [ ] **Step 5.7: Commit**

```bash
git add src/dispatch/mod.rs
git commit -m "graceful shutdown: reject new requests during drain, progress on stream completion"
```

---

## Task 6: Plumb watch::Receiver<ShutdownPhase> into server, client, health (TDD where feasible)

Wire the watch through the three subsystems that need it. The accept loop's `select!` and the client's Start-rejection are simplest exercised in the e2e test; the health-handler 503 path is unit-testable in isolation.

**Files:**
- Modify: `src/server.rs:1-48`
- Modify: `src/client/mod.rs:1-136`
- Modify: `src/health.rs:1-107`

- [ ] **Step 6.1: Update `health::run_http_server` signature and `AppState`**

In `src/health.rs`:

```rust
use tokio::sync::watch;

use crate::shutdown::ShutdownPhase;

#[derive(Clone)]
struct AppState {
    dispatch_tx: mpsc::Sender<DispatchEvent>,
    metrics: Arc<Metrics>,
    phase_rx: watch::Receiver<ShutdownPhase>,
}

pub async fn run_http_server(
    addr: SocketAddr,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
    metrics: Arc<Metrics>,
    phase_rx: watch::Receiver<ShutdownPhase>,
) {
    let state = AppState {
        dispatch_tx,
        metrics,
        phase_rx,
    };
    // … rest unchanged …
}
```

In `health_handler`, add the 503 branch at the top:

```rust
async fn health_handler(State(state): State<AppState>) -> Response {
    if matches!(*state.phase_rx.borrow(), ShutdownPhase::Draining) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "status": "draining" })),
        )
            .into_response();
    }
    // … existing dispatcher query unchanged …
}
```

- [ ] **Step 6.2: Update `server::run_server` signature and accept loop**

In `src/server.rs`:

```rust
use tokio::sync::watch;

use crate::shutdown::ShutdownPhase;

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
```

- [ ] **Step 6.3: Update `client::handle_client` signature and Start arm**

In `src/client/mod.rs`:

```rust
use tokio::sync::watch;

use crate::shutdown::ShutdownPhase;

pub async fn handle_client(
    ws: WebSocketStream<TcpStream>,
    dispatch_tx: mpsc::Sender<DispatchEvent>,
    config: Arc<Config>,
    metrics: Arc<Metrics>,
    client_addr: std::net::SocketAddr,
    phase_rx: watch::Receiver<ShutdownPhase>,
) {
    // … unchanged setup …
```

Inside the `ClientMessage::Start { stream_id, text, speaker_id } => { ... }` arm, at the very top (before the `current = active_count.load` line):

```rust
                        if matches!(*phase_rx.borrow(), ShutdownPhase::Draining) {
                            let err_json = serde_json::json!({
                                "type": "error",
                                "stream_id": stream_id,
                                "message": "server shutting down",
                            });
                            channel.push_text(err_json.to_string());
                            continue;
                        }
```

Note: do **not** break out of the read loop. Existing in-flight streams on this connection still need to complete; the writer task can only drain while the sink is alive.

- [ ] **Step 6.4: Write a unit test for the health 503 path**

Append to `src/health.rs` (or create `#[cfg(test)] mod tests` if none exists):

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::shutdown::ShutdownPhase;
    use axum::body::Body;
    use axum::http::Request;
    use tokio::sync::watch;
    use tower::ServiceExt;

    fn build_router(phase: ShutdownPhase) -> Router {
        let (_tx, rx) = watch::channel(phase);
        let (dispatch_tx, _dispatch_rx) = mpsc::channel(8);
        let metrics = Arc::new(Metrics::new().unwrap());
        let state = AppState {
            dispatch_tx,
            metrics,
            phase_rx: rx,
        };
        Router::new()
            .route("/health", get(health_handler))
            .with_state(state)
    }

    #[tokio::test]
    async fn health_returns_503_during_draining() {
        let app = build_router(ShutdownPhase::Draining);
        let response = app
            .oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("\"status\":\"draining\""));
    }
}
```

If `tower` is not in `Cargo.toml`, add to `[dev-dependencies]`:

```toml
[dev-dependencies]
tower = "0.5"
```

(Verify by `cargo test --release health::tests::health_returns_503_during_draining` — if it fails on a missing import, add the dep.)

- [ ] **Step 6.5: Run the health test**

Run: `cargo test --release health::tests::health_returns_503_during_draining`
Expected: PASS.

- [ ] **Step 6.6: Verify the whole project still compiles**

Run: `cargo build --release`
Expected: compilation fails until main.rs is updated in Task 7 to pass `phase_rx`. That's OK — fix in next task.

- [ ] **Step 6.7: Commit (skip the build-passes check; main.rs is next)**

```bash
git add src/server.rs src/client/mod.rs src/health.rs Cargo.toml
git commit -m "graceful shutdown: plumb ShutdownPhase watch into server, client, health"
```

---

## Task 7: signal_task + main orchestration

Glue: create the watch, spawn the signal task, run the shutdown sequence, exit cleanly.

**Files:**
- Modify: `src/shutdown.rs`
- Modify: `src/main.rs:1-87`

- [ ] **Step 7.1: Implement signal_task and the orchestration helper**

Add to `src/shutdown.rs`:

```rust
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};

use crate::dispatch::DispatchEvent;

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
```

Also export the `ShutdownPhase` use line as needed; it's already public.

(Hold `Arc<Config>` in the call site, not here — keep `run_shutdown` parameter shape narrow.)

- [ ] **Step 7.2: Rewrite the tail of main.rs**

Replace the existing tail of `src/main.rs` (the part after `let dispatcher = Dispatcher::new(...)`) with:

```rust
    use tokio::sync::watch;
    use shutdown::{run_shutdown, wait_for_signal, ShutdownPhase};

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

    // Drop our reference to the dispatch_tx clone we kept above and to the
    // original sender returned by Dispatcher::sender. When all senders are
    // dropped, dispatcher.run()'s recv() returns None and the actor exits.
    drop(dispatch_tx);

    // Best-effort join with a short timeout. We do not want to block exit on
    // a stuck task — the OS will clean up open sockets.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        let _ = dispatcher_handle.await;
    })
    .await;
    server_handle.abort();
    health_handle.abort();

    tracing::info!("multiplexer exited cleanly");
}
```

Adjust imports at the top of main.rs:

```rust
use std::sync::Arc;
use std::time::Duration;
```

If `Duration` is not yet imported, add it.

- [ ] **Step 7.3: Verify the project builds**

Run: `cargo build --release`
Expected: SUCCESS.

- [ ] **Step 7.4: Run the full test suite**

Run: `cargo test --release`
Expected: all tests PASS, including the new drain_tests cases.

- [ ] **Step 7.5: Commit**

```bash
git add src/shutdown.rs src/main.rs
git commit -m "graceful shutdown: signal task, watch wiring, main orchestration"
```

---

## Task 8: End-to-end integration test

Verify the full path: start the mux + mocks, open a connection, start a stream, send SIGTERM mid-stream, assert the in-flight stream still finishes, new starts get error, and the listen port is freed.

**Files:**
- Modify: `assignment/test_client.py` (add a `--shutdown-test` mode)

- [ ] **Step 8.1: Add the test mode skeleton to test_client.py**

In `assignment/test_client.py`, add to the argparse setup (alongside the other test flags):

```python
    parser.add_argument(
        "--shutdown-test",
        action="store_true",
        help="Verify graceful SIGTERM shutdown drains in-flight streams.",
    )
```

In the main dispatch (where other modes are checked), add:

```python
    if args.shutdown_test:
        return asyncio.run(run_shutdown_test(args.ws_url))
```

- [ ] **Step 8.2: Implement `run_shutdown_test`**

Append to `assignment/test_client.py` (above the `if __name__ == "__main__":` line):

```python
async def run_shutdown_test(ws_url: str) -> int:
    """
    Verify graceful shutdown:
      1) Start a long-text stream on connection A.
      2) Find the mux PID (parent of this process must export it via env, OR
         the caller must orchestrate; see scripts/test-graceful-shutdown.sh).
      3) Send SIGTERM.
      4) Assert A receives at least one chunk + a `done` frame (not `error`).
      5) Try opening connection B — expect TCP refused (port released).
      6) Try sending a new `start` on A after SIGTERM — expect `error` with
         "server shutting down".

    This function only orchestrates the client side; the caller (a shell
    script or the tmux runner) is responsible for starting the mux and
    capturing its PID into MUX_PID.
    """
    import os, signal
    mux_pid = os.environ.get("MUX_PID")
    if not mux_pid:
        print("MUX_PID not set; run via scripts/test-graceful-shutdown.sh")
        return 2
    mux_pid = int(mux_pid)

    long_text = "The quick brown fox jumps over the lazy dog. " * 8

    async with websockets.connect(ws_url) as ws_a:
        # Start a long stream.
        await ws_a.send(json.dumps({
            "type": "start",
            "stream_id": "drain-me",
            "text": long_text,
            "speaker_id": 0,
        }))

        # Wait for `queued` ack.
        ack = json.loads(await ws_a.recv())
        assert ack["type"] == "queued", f"expected queued, got {ack}"

        # Wait for first chunk so we know the stream is dispatched.
        while True:
            msg = await ws_a.recv()
            if isinstance(msg, (bytes, bytearray)):
                break
            parsed = json.loads(msg)
            if parsed.get("type") == "error":
                print(f"FAIL: pre-shutdown error: {parsed}")
                return 1

        # Stream is in flight. Send SIGTERM to the mux.
        os.kill(mux_pid, signal.SIGTERM)

        # Try a new connection — should be refused (listener dropped).
        try:
            await asyncio.wait_for(websockets.connect(ws_url), timeout=2.0)
            print("FAIL: mux still accepting new connections after SIGTERM")
            return 1
        except (ConnectionRefusedError, OSError, asyncio.TimeoutError):
            pass  # expected

        # Try a new `start` on A — should get error.
        await ws_a.send(json.dumps({
            "type": "start",
            "stream_id": "after-sig",
            "text": "should fail",
            "speaker_id": 0,
        }))

        got_after_sig_error = False
        got_done_for_drain = False

        # Drain the connection until the server closes it.
        try:
            while True:
                msg = await asyncio.wait_for(ws_a.recv(), timeout=60.0)
                if isinstance(msg, (bytes, bytearray)):
                    continue
                parsed = json.loads(msg)
                if parsed.get("type") == "done" and parsed.get("stream_id") == "drain-me":
                    got_done_for_drain = True
                elif parsed.get("type") == "error" and parsed.get("stream_id") == "after-sig":
                    got_after_sig_error = True
        except (websockets.ConnectionClosed, asyncio.TimeoutError):
            pass

        if not got_done_for_drain:
            print("FAIL: in-flight stream did not receive done after SIGTERM")
            return 1
        if not got_after_sig_error:
            print("FAIL: post-SIGTERM start did not receive error frame")
            return 1
        print("PASS: graceful shutdown verified")
        return 0
```

- [ ] **Step 8.3: Add the orchestration shell script**

Create `scripts/test-graceful-shutdown.sh` (the `scripts/` directory doesn't currently exist — `mkdir -p scripts` first):

```bash
#!/usr/bin/env bash
set -euo pipefail

# Start mock backends, start the mux, run the python test against it.
# Cleans up on exit.

MUX_BIN="${MUX_BIN:-./target/release/tts-multiplexer}"
MOCK="${MOCK:-python3 assignment/mock_backend.py}"
BACKEND_PORTS=(9100 9101 9102)

pids=()
cleanup() {
    for pid in "${pids[@]:-}"; do
        kill "$pid" 2>/dev/null || true
    done
    wait 2>/dev/null || true
}
trap cleanup EXIT

# Start backends.
for port in "${BACKEND_PORTS[@]}"; do
    $MOCK --port "$port" &
    pids+=($!)
done

# Wait for backends to come up.
sleep 1

# Start mux.
backend_csv=$(IFS=,; echo "${BACKEND_PORTS[*]/#/127.0.0.1:}")
$MUX_BIN \
    --port 9000 \
    --metrics-port 9001 \
    --backends "$backend_csv" \
    --shutdown-timeout-secs 30 &
mux_pid=$!
pids+=($mux_pid)

# Wait for the mux to come up.
sleep 1

# Run the python test.
export MUX_PID=$mux_pid
python3 assignment/test_client.py ws://localhost:9000/v1/ws/speech --shutdown-test
```

```bash
chmod +x scripts/test-graceful-shutdown.sh
```

- [ ] **Step 8.4: Run the script**

Run: `./scripts/test-graceful-shutdown.sh`
Expected: `PASS: graceful shutdown verified`

If the test reports `FAIL: mux still accepting new connections after SIGTERM`, check the accept loop's select! in `src/server.rs` — the listener must be dropped before the next connect attempt.

If the test reports `FAIL: in-flight stream did not receive done after SIGTERM`, check that:
- `handle_new_request` does NOT short-circuit a request that was already enqueued before shutdown (it should keep flowing through dispatch — the early-return only catches NEW arrivals).
- The forward task is not being cancelled by something other than the explicit cancel oneshot.

- [ ] **Step 8.5: Commit**

```bash
git add assignment/test_client.py scripts/test-graceful-shutdown.sh
git commit -m "graceful shutdown: end-to-end SIGTERM verification harness"
```

---

## Final verification

- [ ] **Step F.1: Full test suite**

Run: `cargo test --release && ./scripts/test-graceful-shutdown.sh`
Expected: every test PASSes.

- [ ] **Step F.2: Manual smoke**

Run two terminals.

Terminal 1:
```bash
python3 assignment/mock_backend.py --port 9100 &
python3 assignment/mock_backend.py --port 9101 &
./target/release/tts-multiplexer --port 9000 --metrics-port 9001 \
    --backends 127.0.0.1:9100,127.0.0.1:9101
```

Terminal 2 (while a stream is running):
```bash
curl -i http://localhost:9001/health     # expect 200
kill -TERM $(pgrep tts-multiplexer)
curl -i http://localhost:9001/health     # expect 503 with status:draining (very brief window)
```

- [ ] **Step F.3: Update DESIGN.md to remove the "no graceful shutdown" limitation**

In `DESIGN.md` §10, remove or rewrite item 4 to reflect the new capability. Suggested replacement:

> **Graceful shutdown.** SIGINT/SIGTERM trigger a bounded drain (`--shutdown-timeout-secs`, default 30s). The accept loop closes immediately, the queue is flushed with `error` frames, in-flight streams finish or are force-cancelled at the deadline, `/health` returns 503 during the drain. See `docs/superpowers/specs/2026-05-19-graceful-shutdown-design.md`.

- [ ] **Step F.4: Final commit**

```bash
git add DESIGN.md
git commit -m "docs: mark graceful shutdown shipped in DESIGN.md §10"
```

---

## Self-review notes

**Spec coverage check:**
- Spec §1 goals 1–5: Task 6 (accept loop break + /health 503), Task 5 (new-request reject), Task 3 (in-flight drain + queue flush), Task 7 (deadline + force-cancel + grace), Task 6 (/health 503). ✓
- Spec §3 architecture (signal task, watch, dispatch events): Tasks 3, 4, 7. ✓
- Spec §4 types: Tasks 1, 2. ✓
- Spec §5.1–5.5 per-subsystem changes: Tasks 7, 6, 6, 6, 3+4+5. ✓
- Spec §6 main sequence: Task 7. ✓
- Spec §7 observability (counter + tracing): Task 1 (counter), Tasks 3/4/7 (tracing). ✓
- Spec §8 configuration: Task 1. ✓
- Spec §9 tests: Tasks 3, 4, 5 (dispatcher unit), Task 6 (health unit), Task 8 (e2e). ✓
- Spec §11 out-of-scope: deliberately not implemented. ✓

**Placeholder scan:** No "TBD", no "add appropriate handling" — every step contains executable code or commands.

**Type consistency:** `BeginShutdown { done_tx }` and `ForceCancelAll` used identically across Tasks 3, 4, 7. `handle_begin_shutdown` / `handle_force_cancel_all` / `maybe_signal_drain_complete` named consistently. `ShutdownPhase::{Running, Draining}` used identically across Tasks 1, 6, 7. `in_flight` value type `(oneshot::Sender<()>, ClientChannel)` consistent in Tasks 2, 4.

**Risks called out in the plan:** Step 6.6 build failure is *expected* until Task 7 completes — the plan flags this explicitly so the executor doesn't panic. Step 8.4 includes diagnostic hints for the two likeliest failure modes.
