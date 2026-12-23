> **Historical document.** This records the plan of 2026-05-19. The code has changed since;
> `DESIGN.md` describes the present state.

# Graceful Shutdown — Design

Status: approved-pending-spec-review
Date: 2026-05-19
Scope: implements the gap flagged in `DESIGN.md` §10.4 ("No graceful shutdown")

## 1. Goal

On SIGINT or SIGTERM, the multiplexer must:

1. Stop accepting new client TCP connections and free the listen port immediately.
2. Reject new `start` requests (both queued and freshly arriving on existing
   connections) with a terminal `error` text frame.
3. Allow streams that are already dispatched (backend in `Busy` or `Draining`)
   to finish normally — clients keep receiving chunks and `done`/`error` frames.
4. Enforce a bounded deadline (`--shutdown-timeout`, default 30s). On deadline
   expiry, force-cancel in-flight streams, flush the resulting `error` frames
   to clients (~500 ms grace), and exit.
5. While shutting down, report `503 draining` on `/health` so an upstream LB
   can pull the instance from rotation.

Non-goals: TLS-aware shutdown, graceful close handshake to clients (the WS
close is driven by the in-flight stream's natural end or by the deadline).

## 2. Out-of-band context

The multiplexer is intended to replace nginx in the sesame deployment.
That target runs under
`docker compose` with `restart: unless-stopped`. The default `docker stop`
grace period is 10 s — shorter than our 30 s shutdown timeout. The compose
file the deployment generator emits must set `stop_grace_period: 35s` on the
mux service; this is a deployment concern, not a mux concern, but is called
out here so the default isn't silently truncated by Docker.

## 3. Architecture

```
                       ┌──────────────┐
       SIGINT/SIGTERM ─►  signal_task │
                       └──────┬───────┘
                              │
            ┌─────────────────┼──────────────────────┐
            ▼                 ▼                      ▼
    watch::Sender    DispatchEvent::BeginShutdown    (main awaits
    Running →        { done_tx }                     done_tx OR
    Draining                                         sleep(timeout))
            │
   ┌────────┼────────┐                  ┌───────────────────────┐
   ▼        ▼        ▼                  │     Dispatcher        │
 accept  /health  client reader         │  • drains queue       │
 loop    handler  (Start arm)           │  • refuses new req    │
 (break) (503)    (push err, keep       │  • on done condition: │
                   conn alive)          │      done_tx.send()   │
                                        │  • on ForceCancelAll: │
                                        │      err+cancel each  │
                                        └───────────────────────┘
```

Three new artefacts:

- `tokio::sync::watch::Sender<ShutdownPhase>` — single source of truth for
  "are we draining?", with cheap synchronous reads.
- `DispatchEvent::BeginShutdown { done_tx: oneshot::Sender<()> }` — tells
  the dispatcher to enter drain mode and signal when complete.
- `DispatchEvent::ForceCancelAll` — fires all in-flight cancel oneshots and
  pushes shutdown-error frames to their client channels.

No new channel, no new long-lived task beyond `signal_task`. The dispatcher
remains the sole owner of mutable backend/queue state. Per-stream invariants
(`conn.is_some() ⇔ state == Ready`; ordering of chunks vs terminal text) are
untouched.

## 4. State and types

`src/main.rs` (or a new `src/shutdown.rs` if it grows past ~30 LOC):

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownPhase {
    Running,
    Draining,
}
```

The watch channel is created in `main`, before any subsystem is spawned. The
`watch::Receiver<ShutdownPhase>` is cloned into:

- `server::run_server`
- `client::handle_client` (passed through `server.rs` per accept)
- `health::run_http_server`

The dispatcher does **not** hold a `watch::Receiver`. It learns about drain
exclusively via `DispatchEvent::BeginShutdown` so its state transitions stay
serialised through the actor's mpsc.

`DispatchEvent` (in `src/dispatch/mod.rs`) gains two variants:

```rust
pub enum DispatchEvent {
    // … existing variants …
    BeginShutdown { done_tx: oneshot::Sender<()> },
    ForceCancelAll,
}
```

Dispatcher gains two fields:

```rust
pub struct Dispatcher {
    // … existing fields …
    shutting_down: bool,
    drain_done_tx: Option<oneshot::Sender<()>>,
}
```

`in_flight` changes from `HashMap<StreamId, oneshot::Sender<()>>` to
`HashMap<StreamId, (oneshot::Sender<()>, ClientChannel)>` so that
`ForceCancelAll` can push an `error` frame to each affected stream without
waiting for the eventual `StreamCompleted`. `ClientChannel` is already a
cheap `Arc`-clone (see `DESIGN.md` §7), so the storage cost is negligible.

Config gains:

```rust
pub struct Config {
    // … existing fields …
    pub shutdown_timeout: Duration, // CLI: --shutdown-timeout-secs, default 30
}
```

## 5. Per-subsystem changes

### 5.1 main.rs

Replace the bare `server::run_server(...).await` at the end with:

1. Create the watch channel: `let (phase_tx, phase_rx) = watch::channel(ShutdownPhase::Running);`
2. Spawn the server and the HTTP/health server with their own `phase_rx.clone()`s.
3. Spawn the dispatcher (unchanged).
4. Spawn a small `signal_task` that selects on `ctrl_c()` and `SignalKind::terminate()`.
5. Await the signal, then run the sequence in §6.

### 5.2 server.rs (server.rs:21-47)

Wrap the `accept().await` in a `select!` against `phase_rx.changed()`:

```rust
loop {
    tokio::select! {
        accept = listener.accept() => { /* existing accept handling, but
            also pass phase_rx.clone() into handle_client */ }
        _ = phase_rx.changed() => {
            if matches!(*phase_rx.borrow(), ShutdownPhase::Draining) {
                tracing::info!("accept loop closing on Draining");
                break;
            }
        }
    }
}
// Drop the listener so the port is released immediately. Existing client
// handlers continue to run on their own tasks.
```

### 5.3 client/mod.rs (Start arm, client/mod.rs:67-106)

`handle_client` gains a `phase_rx: watch::Receiver<ShutdownPhase>` parameter.

In the `ClientMessage::Start` arm, before incrementing `active_count`:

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

Important: do **not** break out of the read loop. Existing in-flight streams
on this connection still need to deliver their chunks and `done` frames, and
the writer task can only drain the per-stream router for as long as the
sink (`ws_sink`) is alive. Cancel arms and Close arms are unchanged.

### 5.4 health.rs (health_handler, health.rs:75-90)

`run_http_server` accepts `phase_rx: watch::Receiver<ShutdownPhase>` and
stuffs it into `AppState`. `health_handler` reads it first:

```rust
if matches!(*state.phase_rx.borrow(), ShutdownPhase::Draining) {
    return (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({ "status": "draining" })),
    ).into_response();
}
// … existing dispatcher query …
```

The 503 path does not query the dispatcher. This is deliberate: during drain
the dispatcher's mpsc may be busy with queue-cleanup or force-cancel work,
and we don't want a 2-second `QueryHealth` timeout on every `/health` poll.

The full JSON snapshot is still available via `/metrics` (Prometheus is
unaffected — we keep serving the gauge values that already include
`mux_backend_state{state="draining"}`).

### 5.5 dispatch/mod.rs

New handlers:

```rust
fn handle_begin_shutdown(&mut self, done_tx: oneshot::Sender<()>) {
    self.shutting_down = true;
    self.drain_done_tx = Some(done_tx);

    // Flush the queue: every pending request gets an error frame.
    // Uses the existing `remove_at(0)` API on BoundedQueue; no new method
    // needed.
    while let Some(req) = self.queue.remove_at(0) {
        req.active_count.fetch_sub(1, Ordering::Relaxed);
        let err = ServerMessage::Error {
            stream_id: req.stream_id.0.clone(),
            message: "server shutting down".into(),
        };
        req.channel.push_terminal(&req.stream_id, err.to_json());
        self.metrics
            .requests_total
            .with_label_values(&["error"])
            .inc();
    }
    self.metrics.queue_depth.set(0);
    self.maybe_signal_drain_complete();
}

fn handle_force_cancel_all(&mut self) {
    let drained: Vec<_> = self.in_flight.drain().collect();
    for (stream_id, (cancel_tx, channel)) in drained {
        let err = ServerMessage::Error {
            stream_id: stream_id.0.clone(),
            message: "server shutting down: deadline exceeded".into(),
        };
        channel.push_terminal(&stream_id, err.to_json());
        let _ = cancel_tx.send(());
    }
    // The actual StreamCompleted callbacks will arrive and run through the
    // normal Cancelled path. maybe_signal_drain_complete fires then.
}

/// Done = queue empty AND no backend in Busy/Draining.
/// Explicitly NOT keyed on active_connections — idle clients holding open
/// WSes would block forever otherwise.
fn maybe_signal_drain_complete(&mut self) {
    if !self.shutting_down { return; }
    if self.queue.len() != 0 { return; }
    let any_in_use = self.backends.iter().any(|b| matches!(
        b.state,
        BackendState::Busy | BackendState::Draining,
    ));
    if any_in_use { return; }
    if let Some(tx) = self.drain_done_tx.take() {
        let _ = tx.send(());
    }
}
```

Existing handlers gain a small change:

- `handle_new_request`: at the top, if `self.shutting_down`, push an
  `error` text frame, decrement `active_count`, increment the error counter,
  and return. This covers `NewRequest` events that were in-flight on the
  mpsc when the watch flipped (client reader had observed `Running` but the
  event hadn't been processed yet — fine, the dispatcher rejects them).
- `handle_stream_completed`: call `self.maybe_signal_drain_complete()` at
  the bottom, after `try_dispatch` (the queue is empty during shutdown so
  `try_dispatch` is a no-op).
- `handle_connection_established`, `handle_connection_failed`,
  `handle_backend_recovered`: no change. A backend that successfully connects
  during drain just sits idle in `Ready`. It does not block the done
  condition because `Ready` is excluded.

In the `match event { … }` switch in `run`, add:

```rust
DispatchEvent::BeginShutdown { done_tx } => self.handle_begin_shutdown(done_tx),
DispatchEvent::ForceCancelAll => self.handle_force_cancel_all(),
```

### 5.6 BackendState::Draining

The `Draining` variant was wired up in commit 50d6588 ("Implement drain
state transition: Notify dispatcher on drain start"); `DESIGN.md` §3.1's
note about it being dead code is stale. The shutdown-done condition uses
`BackendState::Busy | BackendState::Draining` so a backend mid-passive-close
delays drain-complete by at most `drain_timeout` (default 100 ms). This is
intentional — exiting while a forward task is still in `drain_close` would
either truncate a `Success` outcome's accounting or make the multiplexer
the active TCP closer (defeating the purpose of §5 of `DESIGN.md`).

## 6. Main shutdown sequence

```text
1. Signal received (SIGINT or SIGTERM).
2. phase_tx.send(ShutdownPhase::Draining).
     → accept loop breaks → listener dropped → port freed.
     → /health flips to 503.
     → client readers reject new Starts with error frames.
3. dispatch_tx.send(BeginShutdown { done_tx }).await.
     → dispatcher flushes queue with error frames, sets shutting_down = true.
     → if no in-flight streams: done_tx fires immediately.
4. select! {
       _ = done_rx        => clean exit
       _ = sleep(timeout) => deadline path
   }
5. Deadline path only:
     dispatch_tx.send(ForceCancelAll).await.
     sleep(500ms).  // grace for client_writer to flush error frames
6. drop(dispatch_tx).
     → dispatcher's recv() returns None → dispatcher.run() exits.
     → server task already exited at step 2.
     → health server task is dropped on process exit.
7. main returns; tokio runtime shuts down; process exits 0.
```

Step 5's 500 ms grace is the only "magic" number outside the configurable
timeout. Justification: the `error` frame is pushed into the per-stream
`StreamBuffer` (cap 256 KB, default), the writer task pops one frame at a
time and `await`s the WS sink. Under normal conditions one frame flushes
in under a millisecond; 500 ms gives ~500× headroom for slow consumers
without meaningfully extending shutdown.

## 7. Observability

- `tracing` info events at: signal received, accept loop break, queue
  flushed (with count), drain-complete signal fired, deadline hit (with
  count of forced cancellations), process about to exit.
- `mux_backend_state{state="draining"}` gauge is already populated — no
  change.
- New counter: `mux_shutdown_force_cancelled_total` (single counter, no
  labels) incremented once per force-cancel event. Lets us tell post-hoc
  whether a shutdown finished in the deadline window or had to be forced.

## 8. Configuration

CLI flag added to `src/config.rs`:

```rust
/// Maximum time to wait for in-flight streams during graceful shutdown.
/// After this, in-flight streams are force-cancelled and the process exits.
#[arg(long, default_value = "30")]
pub shutdown_timeout_secs: u64,
```

Stored in `Config` as `shutdown_timeout: Duration`.

## 9. Testing

Three new dispatcher unit tests (mirroring the existing `drain_tests` module
in `src/dispatch/mod.rs`):

1. `begin_shutdown_drains_queue_with_error_frames` — push N pending requests
   into the queue, call `handle_begin_shutdown`, assert: queue is empty,
   each client channel received exactly one terminal `error`, `requests_total{status=error}`
   incremented by N, `active_count` decremented for each.

2. `begin_shutdown_with_no_in_flight_signals_done_immediately` — empty queue,
   no in-flight, all backends idle (`Disconnected`/`Ready`/`Connecting`).
   Call `handle_begin_shutdown`; `done_tx` fires on the same tick.

3. `force_cancel_all_pushes_error_and_signals_cancel_tx` — synthesise two
   in-flight entries (with paired `oneshot::channel()`s and `ClientChannel`s).
   Call `handle_force_cancel_all`. Assert each `oneshot::Receiver` saw a `()`
   and each `ClientChannel` saw exactly one terminal `error` frame containing
   "deadline exceeded".

End-to-end test (Python harness in `assignment/test_client.py`):

- `test_graceful_shutdown.py` — start the mux + mock backends, open one
  connection, start one stream (long-text speaker), send SIGTERM mid-stream,
  assert: the in-flight stream completes with `done`, a freshly attempted
  `start` after SIGTERM gets `error`, a brand-new TCP connection attempt is
  refused (port released).

Deadline-expiry path is covered by setting `--shutdown-timeout-secs 1` and
asserting the in-flight stream receives `error` with "deadline exceeded".

## 10. Impact and risk

Roughly 50–80 LOC of new code, mostly in `main.rs` and `dispatch/mod.rs`,
plus parameter plumbing in `server.rs`, `client/mod.rs`, and `health.rs`.

No invariant changes. The actor model and the
`conn.is_some() ⇔ state == Ready` invariant are unaffected. The
`in_flight` map type change is the only signature touched on a hot path;
the extra `ClientChannel` is one additional `Arc` clone per dispatch.

The chief risk is the deadline-expiry → 500 ms grace window: if a client
writer is wedged (e.g. blocked on a slow TLS sink — not currently a thing
since there is no TLS, but a future concern), the error frame for that
stream is silently dropped. Acceptable: the process must exit; we cannot
wait forever for a slow consumer at shutdown time.

## 11. Out of scope (deferred)

- Notifying clients with a new `shutting_down` server-message type
  (option 3 in the brainstorm). Could be added later if a client needs
  to distinguish "your request was rejected because we're shutting down"
  from "your request was rejected because the queue is full" — at the
  moment both surface as `error` text frames, which is consistent with
  the existing protocol.
- Second-signal escalation ("Ctrl-C twice to skip the deadline"). Easy
  to add later in `signal_task`; not implemented now because the bounded
  `--shutdown-timeout` already caps the wait at a known value.
