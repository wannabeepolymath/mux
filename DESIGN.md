# TTS Multiplexer: Design

This document describes how the multiplexer works and why it is built that way: its tasks, its state
machines, what it does when a backend or a client misbehaves, and what it costs. The requirements
are in `assignment/README.md`. How to build and run the service is in `README.md`. Constants and
functions are named here as they are in `src/`.

## 1. Goals and non-goals

The multiplexer sits between WebSocket clients and a pool of TTS workers that each serve one request
at a time. It must:

- carry several concurrent streams on one client connection, with binary frames that are tagged with
  the stream id;
- survive backends that crash in the middle of a stream, hang, send garbage, refuse connections or
  run slowly;
- keep a warm connection to every backend, so that a request does not wait for a connect;
- prefer the backends that are fast and reliable;
- keep its memory bounded, whatever clients and backends do.

Not goals, as the assignment says: TLS, authentication, horizontal scaling, persistence, changes to
the backend protocol.

## 2. Architecture at a glance

```
   client TCP connections                       GET /health, /metrics
            │                                             │
            ▼                                             ▼
 ┌─────────────────────────┐                     ┌─────────────────┐
 │ client task             │                     │ HTTP server     │
 │ (one per connection)    │                     └────────┬────────┘
 │                         │ NewRequest, CancelStream,    │ QueryHealth
 │  reader ────────────────┼─ ClientDisconnected ─┐       │
 │                         │                      ▼       ▼
 │                         │   queued, done,  ┌───────────────────────┐
 │  writer ◄── router ◄────┼── error ─────────┤ dispatcher            │
 │               ▲         │                  │ (one task: queue,     │
 └───────────────┼─────────┘                  │  backends, circuits)  │
                 │                            └───┬───────────────▲───┘
                 │ audio                 SlotJob  │               │ ConnectionEstablished,
                 │                                ▼               │ ConnectionLost,
                 │                       ┌────────────────────────┴───┐ StreamCompleted,
                 └───────────────────────┤ connection task            │ DrainEnded
                                         │ (one per connection)       │
                                         └─────────────┬──────────────┘
                                                       ▼
                                                backend worker
```

The **dispatcher** is an actor: a single task that owns the queue, the record of every backend
(`BackendConn`) and the handles of the attempts in flight. Everybody else talks to it through one
bounded channel of `DispatchEvent`s (256 entries). Audio does not pass through it: the task that
owns the backend connection puts each chunk directly into the router of the client connection.

### Why an actor and not `Arc<Mutex<…>>`

The decisions are sequential by nature: choose a backend, mark it busy, hand the request over. A
lock would serialise the same work and add the risk of holding it across an `.await`. With one
owner, nobody can see a half-made change, and events of one client are judged in the order in which
it sent them. The cost is that all decisions share one task; each is a small amount of work without
I/O.

## 3. State machines

### 3.1 Backend connection (`src/backend/state.rs`)

```
          spawn_connect            ConnectionEstablished
 Disconnected ─────────► Connecting ─────────► Ready
     ▲  ▲  ▲                 │                 │   │
     │  │  └─────────────────┘                 │   │ request handed over
     │  │     connect failed                   │   ▼
     │  │                                      │  Busy
     │  └──────────────────────────────────────┼───┤ hung, stopped, or `start`
     │                                         │   │ could not be written
     │ DrainEnded              lost while idle │   │ any other end, lost at the
     │                                         ▼   ▼ hand-off, or client gone
     └──────────────────────────────────────── Draining
```

| State | Meaning |
|---|---|
| `Connecting` | Backoff, name lookup, TCP connect, WebSocket handshake, or the settle window after it. |
| `Ready` | A warm connection waits for a request. |
| `Busy` | An attempt runs whose client still waits for it. |
| `Draining` | The old connection is being read to its end. Or the client of the attempt is gone and the rest of the output is being discarded. |
| `Disconnected` | No connection. Passed through at once on the way to `Connecting`, unless the circuit is open. |

A connection that is lost while idle, or found lost when a request is handed to it, also goes
through `Draining`. A backend that has not finished with its old connection refuses a new one as
busy, and a refused connect costs a backoff. If the task had already given the connection up at the
hand-off, the backend is `Disconnected` until the `ConnectionLost` arrives, and `Draining` after
that.

**The result comes first, the drain second.** When an attempt ends, its task sends `StreamCompleted`
immediately. The result carries a flag, `draining`, that says whether the connection is still to be
read to its end. The client gets its `done` or `error`, and a retry goes back into the queue,
without waiting for that. The backend stays `Draining` until the task sends `DrainEnded`, and only
that lets it reconnect. `ConnectionLost` works the same way for a ready connection without a
request. A connection lost in its settle window is drained first and then reported as a failed
connect, with no `DrainEnded` after it.

**Invariant:** `conn.is_some()` if and only if the state is `Ready`. `conn` is the warm slot: the
sending end of a oneshot channel to the task that owns the socket. `BackendConn::take_for_dispatch`
changes the state and takes the slot in one step, and `assert_invariants` checks the rule in debug
builds.

**Epochs.** Each connect gets a new number, `BackendConn::epoch`, and its reports carry it, except
`StreamCompleted`: a connection is not replaced before that. The dispatcher ignores a report about a
connection that it has already replaced.

### 3.2 The life of one backend connection (`src/dispatch/connect.rs`)

`connect_task` owns a connection from the first connect attempt until the socket is closed. There is
always somebody who reads the socket.

1. **Backoff.** `backoff_for_attempt` waits 0, 100, 250, 500, 1000, 2000 and then 5000 ms, each with
   ±25% jitter, depending on the number of failed connects in a row. After a request that the
   backend began, that number is 0.
2. **Connect.** A backend given by name is looked up at every connect. The addresses are tried in
   the order of the resolver until one completes the handshake. Lookup, TCP connect and handshake
   share one limit, `--connect-timeout-secs`.
3. **Settle window.** The new connection is watched for 10 ms (`SETTLE_WINDOW`) before it is
   announced. A worker that is busy or restarting completes the handshake, then sends an `error` and
   closes. The window catches that before a request is spent on it. A connection lost here counts as
   a failed connect.
4. **Standby.** While the connection settles, a second one to the same address is opened and
   watched for the same 10 ms (`open_standby`). It never gets a request. Its only purpose is to be
   closed when the slot ends, see below. If it cannot be opened in 3 tries, or within 500 ms for
   all of them (`STANDBY_BUDGET`), the slot goes on without it; that, or losing it later, says
   nothing about the backend and counts nowhere.
   `--no-standby` leaves this step out.
5. **Idle.** `connect_task` sends `ConnectionEstablished` with the slot, and `run_slot` then reads
   the connection until a request arrives (`watch_idle`). Reading is what answers the Pings of the backend and what
   notices a close. Anything other than a Ping, a Pong or an ordinary close is a failure, as are
   more than 20 control frames in one second (`MAX_IDLE_FRAMES`).
6. **Hand-off.** Before the task writes `start`, it looks at the frames that have already arrived
   (`visible_loss`). If they show that the connection is lost, the request goes back untouched. If
   the task has already given the connection up, the dispatcher's send fails and the request stays
   with the dispatcher.
7. **Attempt.** `forward::run_forwarding` runs the one request (section 4).
8. **Report and drain.** `StreamCompleted` or `ConnectionLost`, then the drain of the connection
   and the close of the standby, then `DrainEnded`. The backend is reconnected only after that.

**Why the standby.** A worker of the mock that hangs keeps its busy flag for 300 s and turns every
new connection away, although the multiplexer has closed the connection of the request. The worker
clears the flag when the handler of any connection ends that it had admitted, so closing the
standby makes it take connections again at once. Without it the 8 workers are gone one after the
other, each for 300 s, and the chaos suite does not reach its 95 % (README, "Chaos survival").
This relies on that behaviour of the worker. A backend that stays busy until its hang is over is
not helped, and one that refuses a second connection costs up to 3 failed tries per slot before
it is used without a standby: `--no-standby` is for that one.

An idle connection that the backend closes after it was ready for at least 1 s (`MIN_READY_TIME`) is
ordinary recycling: the backend is reconnected at once. A close before that counts as a failed
connect, or a backend that turns every connection away would be reconnected in a tight loop.

If the task panics, the dispatcher gets `ConnectTaskPanicked`. The request that was on the
connection is lost with it and ends with an `error`, and the panic counts as a failed connect.

### 3.3 Circuit breaker (`src/backend/circuit.rs`)

```
          3 failed requests in a row, or
          7 failed connects in a row
   Closed ───────────────────────────────► Open
     ▲                                     │  ▲
     │                            cooldown │  │ the probing connect fails, or
     │ a request succeeds             over ▼  │ a request fails, or 7 failed
     └────────────────────────────────── HalfOpen    connects in a row
```

There are two separate counts, because they mean different things.

**Failed requests** open the circuit at `--circuit-threshold` in a row (default 3). A failed request
is one that the backend began and did not complete: it closed the connection without `done`, hung,
sent something malformed, or sent an `error` after `queued`. A request that came back unbegun too
often counts as well (section 5). Attempts whose client is gone count like any others, unless the
multiplexer itself stopped them. One success resets the count.

**Failed connects** open the circuit at 7 in a row (`FAILED_CONNECTS_TO_OPEN`): the first connect
after the longest backoff. A failed connect is a connect that is refused or times out, a connection
lost in the settle window or within 1 s of being ready, any misbehaviour on an idle connection, an
`error` as the first answer to `start`, and a `start` that the backend does not take within the hang
timeout. They have a threshold of their own because a backend that restarts refuses several quick
connects. The backoff steps, 6 to 11 s in sum with the jitter, ride that out. The count starts again
when a connection has taken a `start` that the backend began, or was ready for 1 s.

While the circuit is open, the backend gets no connect and no request. A timer that starts when the
circuit opens ends the cooldown (`--circuit-cooldown-secs`, default 30 s), so an idle backend
recovers without any traffic.

After the cooldown the circuit is half-open and **one trial** follows. The backend is connected at
once, or when its old connection is drained if that takes longer. If that connect fails, the circuit opens again. If it succeeds, the backend gets the next
suitable request ahead of all others, and that request decides: success closes the circuit, failure
opens it. The backend has only one connection that takes a request, so only one request is at risk. A request without
retries left is not put ahead for this purpose; it can still get that backend by the ordinary
ranking (section 7).

The connect is the health check that the assignment asks for. The backend protocol has no other one:
its only endpoint is `/v1/ws/speech`.

### 3.4 A stream, as its client sees it

```
 start ──► rejected: error
   │
   └─► queued ──► audio … ──► done
          │          │  └───► error      (retries used up, shutdown)
          │          └──────► (nothing)  (cancel, or the client left)
          └─────────────────► error      (queue timeout, shutdown)
```

The dispatcher keeps every live stream in one map, `live`, from connection and stream id to an
internal request id. The map enforces the stream limit and rejects a second `start` for a live id. A
cancel ends the stream at once, so the client can use the id again immediately, even while the
backend still works on the old attempt. Frames of that attempt are recognised by the request id and
dropped.

## 4. Request lifecycle

1. **Arrival.** The client reader parses `start`, notes the time of arrival, and sends `NewRequest`
   to the dispatcher.
2. **Admission** (`handle_new_request`). The dispatcher rejects, in this order: a duplicate of a
   live stream id, any request during a shutdown, one over `--max-streams-per-conn`, an empty
   `text`, and one that finds `--max-queue-depth` requests in the queue. Only a request that enters
   the queue is answered with `queued`.
3. **Dispatch** (`try_dispatch`). The queue is scanned from its head after every event that can free
   a backend. A request that may not use any available backend is skipped and does not block those
   behind it. That is a retry that waits for another backend (section 5), or a request whose
   connection already occupies `--max-streams-per-conn` backends, cancelled attempts included.
   Otherwise a client could occupy the whole pool by starting and cancelling.
4. **Attempt** (`do_forward`). The task writes `start`, reads the answer, tags every audio frame
   with the stream id and puts it into the client's router.
5. **End.** `handle_stream_completed` updates score and circuit, then sends `done`, queues a retry,
   or sends `error`.
6. **Reconnect.** The backend is reconnected as soon as its old connection is drained.

A request waits in the queue until a backend takes it. If `--queue-timeout-secs` is given, it
ends with an `error` after that time instead. The time counts from when it last entered the
queue, so each retry has a wait of its own.

The `done` that the client gets is made by the multiplexer. `audio_duration` is the backend's value
or, if that is missing or makes no sense, computed from the audio bytes. `total_time` runs from the
arrival of the `start`, with the wait and the retries, and `rtf` is the quotient of the two.

### What a backend may send

The expected answer is `queued`, audio, `done`, and then a close. An attempt fails if the backend

- sends audio before `queued`;
- sends a binary frame with an odd number of bytes (samples have 2 bytes);
- sends `done` before any audio;
- sends text that is not a JSON object with a known `type`;
- sends a message larger than 16 MiB (`MAX_MESSAGE` in `connect.rs`), which the WebSocket library
  reports as an error on the connection;
- closes the connection before `done`;
- sends an `error` after `queued`;
- sends no audio for `--hang-timeout-secs` (default 5 s).

An `error` before `queued` is different: the backend refused the request and never began it (section
5). Empty binary frames are ignored. A `done` is accepted whatever its other fields hold, because
all the audio has arrived by then.

The hang timeout starts when `start` is written, and only audio restarts it. Pings or repeated
`queued` messages from a stuck worker do not. Audio that has already arrived when the time is up
still counts.

## 5. Retries

**Charged.** A failed request uses one of the `--max-retries` retries (default 3, so 4 attempts).
The backend is noted in `tried_backends`. When no retry is left, the client gets
`backend unavailable after 3 retries`, with the configured number.

**Free.** A request that the backend cannot have begun comes back without a charge: the connection
was already lost at the hand-off, `start` could not be written completely, or the backend answered
it with an `error` before `queued`. It is free 3 times per request (`MAX_FREE_RETURNS`). After that,
each such return costs a retry and counts as a failed request of the backend. Otherwise a `start`
that nobody accepts would go round forever.

**Place in the queue.** A request that comes back goes ahead of everything that was admitted after
it (`requeue`), and not simply to the head. The order of arrival is therefore kept. It may exceed
the queue limit, because it was already admitted. The excess is at most the number of backends.

**Which backend.** A retry prefers a backend that it has not failed on. If only backends that it has
failed on are available, it still waits as long as another one is *in rotation*
(`BackendConn::is_in_rotation`), which means:

- `Ready` or `Busy`, with a circuit that is not open; or
- `Draining` or `Connecting` after a request that succeeded, with a closed circuit and no failed
  connect since.

The second case covers the short gap that follows every request. As soon as anything fails there,
the backend is out of rotation and the retry takes what is available. Without this rule, a backend
that fails quickly is quickly available again and could use up all the retries of a request while a
healthy backend finishes a long stream. A queue timeout, if one is set, limits the wait.

## 6. The end of a backend connection

The backend closes the connection after each request. The side that closes a TCP connection first
keeps its port in `TIME_WAIT` for a while. If that were the multiplexer, each request would leave a
local port unusable for that time, and under sustained load the ports could run out. So it lets the
backend close first:

- After the last message, `drain_close` reads until the backend closes, for at most
  `--drain-timeout-ms` (default 100 ms). Then the socket is dropped.
- With a value of 0 there is no wait, and the multiplexer usually closes first.

There is no drain when there is nothing to wait for: the backend hangs, the attempt was stopped, or
`start` could not be written. The socket is then dropped at once. The standby of the slot is closed
with a Close frame in every case (`active_close`), and the backend shows as `Draining` until that
is done. A warm connection that the
dispatcher does not want is closed with a Close frame, for which it has 50 ms, and then drained
(`active_close`).

**An attempt whose client is gone** goes on. The protocol has no cancellation: a worker keeps
generating, and it refuses connects as busy until it is done. The assignment therefore asks to drain
and discard the rest of the output (`assignment/README.md`, line 130). The task keeps reading and
discards the audio, the backend shows as `Draining`, and the way the attempt ends counts for the
backend. If the backend has not finished one hang timeout after the cancel, the connection is
dropped.

## 7. Adaptive routing

`BackendScoring` keeps for each backend:

- an average of the time from the written `start` to the first chunk (TTFC), as an EWMA with α =
  0.3, over successful attempts only. The first sample is taken as it is. A failure has no such time
  and does not enter it;
- the error rate over the last 20 results.

`find_best_backend` compares the available backends by these criteria, in this order, and the first
difference decides:

1. The request has not failed on it.
2. Its circuit is half-open, and the request has a retry left.
3. It does not fail often: fewer than 5 results, or an error rate below 30%.
4. The lower TTFC average. A backend without a sample has 0 and comes first, so that it gets one.
5. Round-robin, starting after the backend that was used last.

The error rate is a preference and not a filter. When every backend fails often, the criterion makes
no difference and requests are still served. It needs five results because one early failure would
otherwise be a rate of 100% and keep the backend out of light traffic for good.

## 8. Clients

### 8.1 One task per connection (`src/client/mod.rs`)

The accept loop spawns a task that performs the handshake and then runs a reader and a writer side
by side. The reader turns messages into events for the dispatcher. The writer takes frames from the
router and writes them. The task ends when either ends, or when the shutdown tells it to. However it
ends, by a panic too, the dispatcher gets `ClientDisconnected` and releases the streams of the
connection.

**Messages.** A message that cannot be used is answered with an `error` whose `stream_id` is empty,
and the connection stays open. That covers text that is not a JSON object, missing or repeated keys,
binary frames, and stream ids that are empty or longer than 255 bytes (the length prefix has one
byte). The `stream_id` is empty because clients take an error that names a live stream for the end
of that stream. The text names the stream if it can. A duplicate `start` is answered in the same
way. A rejection that concerns only the new stream carries its id. A `cancel` gets no answer: the
unsent frames of that stream are dropped, its `queued` included.

**Limits** (constants in `src/client/mod.rs` and `src/server.rs`):

| Limit | Value | When it is reached |
|---|---|---|
| Connections (`--max-connections`) | 1024 | closed after the accept, before the handshake |
| Handshake, from the accept | 10 s | closed |
| Size of a message | 1 MiB | Close code 1009 |
| Write of one frame | 30 s | Close code 1008 |
| Silence (a Ping is sent every 30 s) | 75 s | Close code 1008 |
| Reading paused | 30 s | Close code 1008 |
| Waiting frames that are not audio | 512 | Close code 1008 |
| Close handshake | 1 s | the socket is dropped |

The silence counts from the last message or Pong of the client, or the last completed write other
than a Ping. A slow client reaches a Ping only
after the audio ahead of it, so a write that completes counts as a sign of life. The write limit is
generous for the same reason: a client that reads at half the speed of playback stays well within
it.

**Close codes.** 1000: the client asked for the end by the `close` message. A Close frame of the
client is answered with the code that it carries. 1001: the service ends. 1002: the client broke the WebSocket protocol. 1008: the client was given up
at one of the limits above. 1009: a message was too large. After a Close frame with a code other
than 1000 the multiplexer reads on until the client closes, within the 1 s. A socket that is closed with unread input is
reset, and the client could miss the code.

### 8.2 The router: bounded buffers (`src/client/router.rs`, `buffer.rs`)

**Audio** waits in one buffer per stream, limited to `--client-buffer-bytes` (default 256 KiB). When
a chunk does not fit, the oldest chunks of that stream are dropped. The task that reads the backend
never waits for a client, so a slow client cannot hold a backend. The cost is that such a client
misses parts of the audio.

**`queued`, `done` and `error`** are never dropped to make room. (A cancel takes back what its
stream has not sent yet, and a client that is given up loses all that waits.) They wait in the same buffer as the audio of
their stream, so each stream arrives in the order in which it was produced, and `done` comes after
the last chunk. The writer takes one frame from each stream in turn. Frames that name no stream go
first.

Because these frames cannot be dropped, their number is bounded in two steps:

- From **64** waiting frames on (`PAUSE_READING`), no more messages of this client are read. Its
  replies are the only thing that can grow, and they grow only with its messages.
- At **512** (`MAX_WAITING`), the client is given up. A client that reads does not get there while
  the dispatcher keeps up. When its
  last message is read, at most 63 frames wait. Up to 257 earlier messages are still on their way
  through the dispatcher (256 in the channel, one in hand), and each of the 258 is answered with one
  frame at most. In addition, one ending each is possible for the live streams, for as many started
  by the earlier messages, and for one started by the last. That makes 63 + 258 + 4 + 4 + 1 = 330
  with the default of 4 streams per connection, and 450 with the maximum of 64.

**Locking.** The router is a `std::sync::Mutex` and a `Notify`. No critical section contains an
`.await` or writes a log line, so the lock is held only for a few queue operations. The dispatcher
takes this lock too, which is why a panic under it does not poison it for others.

## 9. Concurrency model summary

| Task | Spawned | Owns | Talks to |
|---|---|---|---|
| Dispatcher | at startup | queue, backend records, circuits, handles of the attempts | everybody, through its channel; the routers |
| Connection task | per connect of a backend | the backend socket, from connect to close | dispatcher; the router of the client it serves |
| Client task | per accepted connection | the client socket, its router | dispatcher |
| Accept loop | at startup | the listener | spawns client tasks |
| HTTP server | at startup | its listener | dispatcher (`QueryHealth`), metrics |
| Cooldown timer | when a circuit opens | nothing | dispatcher (`BackendRecovered`) |
| Name lookup | per connect to a name | one permit per backend | connection task |
| `main` | the process | signals, the order of the shutdown | dispatcher, accept loop, client tasks |

`main` watches the dispatcher, the accept loop and the HTTP server (`supervise`). If one of them
ends while the service runs, by a panic for example, the process exits with status 1. It would be of
no use without it, and whoever supervises it can restart it. A panic in a client task or a
connection task costs only that connection.

## 10. Operational surface

### 10.1 `GET /health`

| Status | HTTP code | When |
|---|---|---|
| `ok` | 200 | the circuit of at least one backend is not open |
| `unavailable` | 503 | the circuit of every backend is open |
| `draining` | 503 | a shutdown has begun; the body holds only the status |

`ok` does not say that a backend is connected, only that one may be tried. The body has the fields
that the assignment names. `state` is the connection state and `circuit` is `closed`, `open` or
`half_open`. `active_streams` counts the attempts whose client still waits, without the queue.
`error_rate` is shown from the first result on. `total_requests` counts the attempts that ended with
a result for the backend, so a retry counts once for each backend it ran on. If the dispatcher does
not answer the query within 2 s, the answer is 503 with a plain text.

### 10.2 `GET /metrics`

| Metric | What it measures |
|---|---|
| `mux_requests_total{status}` | Each `start` that reached the dispatcher, counted once by how it ended: `success`, `error` (rejections too) or `cancelled` (by a `cancel` or because the client left). `retry` counts in addition each time a failed request is queued again; free returns do not count. Messages that the client reader refuses are no requests. |
| `mux_ttfc_seconds` | Histogram, successful requests only: from the arrival of `start` at the multiplexer to the first chunk read from the backend that completed it. Includes the wait in the queue and failed attempts. |
| `mux_chunk_forward_seconds` | Histogram: from the read of a chunk from the backend to the end of its write to the client. Includes the wait behind a slow client. Dropped chunks do not count. |
| `mux_queue_depth` | Requests in the queue. |
| `mux_active_streams` | Attempts in flight whose client still waits. |
| `mux_backend_state{backend,state}` | 1 for the current state of each backend, 0 for the others: `connecting`, `ready`, `busy`, `draining`, `disconnected`, `circuit_open`. |
| `mux_active_connections` | Client connections after their handshake. |
| `mux_backpressure_drops_total` | Audio chunks dropped for slow clients. |
| `mux_shutdown_force_cancelled_total` | Requests that a shutdown ended at its deadline or at a second signal. |

`mux_ttfc_seconds` is close to what a client experiences: it ends when the chunk is read from the
backend, not when the client has it, and it has only the requests that succeeded. The TTFC average in `/health` is what a backend
does: it starts at the written `start` and has no wait in it.

### 10.3 Log

The log goes to standard output. `RUST_LOG` sets the filter; the default is `info`.

- **INFO**: the startup line `TTS Multiplexer starting` with every setting, the listeners, the steps
  of a shutdown, and the circuit lines: `circuit opened`,
  `circuit half-open: cooldown over, probing`, `circuit closed: the backend is back`.
- **WARN**: a failed attempt, a failed connect, a request that waited too long, the dropped chunks
  of a slow client, refused connections, a drain that was cut short.
- **ERROR**: a panic of a client task, failed accepts, a listener that cannot be opened, an exit
  with a failure.
- **DEBUG**: what one client does (connects, unusable messages, rejected starts, cancels, why it was
  given up) and the normal course of requests and connections. This is on purpose: otherwise any
  client could fill the log at the default level.

Lines that can come at any rate are limited to one per second and say how many events they stand
for: drops (per stream, and once more for the rest when the stream ends), refused connections,
failed accepts. What a peer chose, such as stream ids
and error texts, is written escaped, so it cannot forge a line or control a terminal. At most 256
bytes of a backend's text are kept (`MAX_DETAIL_BYTES`). Lines about a backend carry its address as
it was given on the command line.

### 10.4 Shutdown (`src/shutdown.rs`)

The first SIGINT or SIGTERM starts it:

1. **Refuse.** The dispatcher is told first: it ends the queued requests with `server shutting down`
   and rejects every later `start` in the same way (one that repeats a live stream id keeps the
   error for that, as in section 4). The message to the dispatcher is sent, not awaited: its
   channel keeps the order, so no `start` after it is admitted. Then `/health` changes to `draining`, and the
   accept loop closes its listener, which frees the port. Whoever sees the shutdown can rely on new
   requests being refused.
2. **Drain.** Requests in flight go on, with their retries. Connected clients stay connected. The
   drain is complete when the queue is empty and no backend is `Busy`. A `Draining` backend does not
   hold it up, because no client waits for it. Attempts whose client is gone are stopped.
3. **Force-cancel**, only if `--shutdown-timeout-secs` (default 30 s) or a second signal comes
   first. Every request that is left ends with `server shutting down: deadline exceeded`.
4. **Close.** Each client connection writes out what still waits for it and closes with code 1001.
   The time for that is what is left of the timeout, and at least 500 ms (`FLUSH_TIME`). After a
   second signal it is 500 ms.

| Exit status | Meaning |
|---|---|
| 0 | The drain was completed and every client connection was closed. |
| 1 | Anything else: the drain was cut short, client connections were still open, a listener could not be opened, or one of the main tasks ended. |
| 2 | The command line was refused. |

The last log line gives the reason for status 1. Whoever stops the process should allow it
`--shutdown-timeout-secs` plus about 1 s: up to 500 ms for the force-cancel and 500 ms for the
clients.

### 10.5 Supervisor and worker (`src/supervisor.rs`)

Unless `--no-supervisor` is given, the process that is started does not serve. It is the
**supervisor**: it checks the command line, binds the two listening sockets, and starts the same
executable as its one child, the **worker**, which inherits the sockets and is the service that
the rest of this document describes. The supervisor has a current-thread runtime, no connection to
a backend and 1 to 2 MB of resident memory.

- **Restart.** A worker that a signal ends which nobody asked for (SIGKILL, a crash) is replaced:
  after 100 ms, and after up to 5 s while workers die within 10 s of their start
  (`restart_delay`). The sockets stay open in the supervisor, so a client that connects in between
  waits in their backlog and is not refused. The streams that the dead worker ran are lost, and so
  are its counters and the scores and circuits of the backends. A worker that exits by itself,
  with any status, is not replaced: the supervisor exits with that status.
- **Sockets.** The descriptors keep their numbers across exec, and a private environment variable
  (`TTS_MULTIPLEXER_LISTEN_FDS`) names them. The worker takes one over only after it has checked
  that it is a listening socket. A port that is taken is reported once by the supervisor, with
  status 1, as before.
- **Shutdown.** The worker ignores SIGINT and SIGTERM, from before it runs. For each one that the
  supervisor receives it writes one byte to the worker's standard input, which is a pipe, and the
  worker takes the first byte as the first signal of section 10.4 and the second as the second. So
  a signal that is sent to both processes (`pkill`, Ctrl-C) counts once, and one that comes before
  the worker is ready is not lost. After the first signal the supervisor starts no worker, closes
  its copies of the sockets, so that new clients are refused as section 10.4 says, and exits with
  the worker's status.
- **A supervisor that is killed.** The pipe ends, and the worker takes that as a first signal: it
  drains and exits. No worker is left behind that nobody watches.

**Why.** The harness's backend-removal suite sends SIGKILL to every process that has a socket on
the port of the worker, at either end. That includes the multiplexer, which holds warm connections
to every worker. In one process the service was gone with the worker; now it is back before the
suite sends its next request, with the dead worker's circuit opening as intended. The same holds
for any other sudden end of the process. The cost is a second process, signals that must go to
the supervisor (a SIGTERM to the worker alone does nothing), and state that a restart loses.

## 11. Trade-offs and known limitations

**Backends and circuits**

1. **An open circuit stays open for the whole cooldown.** There is one trial after
   `--circuit-cooldown-secs`, 30 s by default as the assignment says, and none before. That keeps
   traffic away from a broken worker. The cost is that a worker that recovers after a second is
   still missing for the rest of the cooldown.
2. **An attempt whose client is gone keeps its backend** until the backend is done, or for one hang
   timeout after the cancel. Cutting the connection would not free the worker (section 6). The cost
   is that a cancel does not give capacity back at once.
3. **The settle window adds 10 ms to every new backend connection.** Normally that costs a request
   nothing: the backend reconnects right after the last request, and a new request finds a warm
   connection. Only when requests wait in the queue for exactly this backend does it add 10 ms
   between two of them.
4. **Backends given by name.** The name is looked up at every connect, so a change in DNS is
   followed without a restart. A lookup cannot be interrupted, so each backend has at most one
   running. While one stalls, further connects of that backend fail at once and back off. The same
   worker given twice is refused at startup if it is the same name or address in another spelling,
   but `localhost:9100` and `127.0.0.1:9100` are not recognised as one. The worker would then get
   two connections, and refuse one as busy while it serves the other.
5. **An address that accepts TCP and then stays silent uses up the whole connect timeout.** All
   addresses of a name share `--connect-timeout-secs`, and they are tried one after the other. The
   addresses behind the silent one are then not tried in that connect. The reason is that one limit
   covers the whole connect, so its duration is known.

**Requests**

6. **A queued request waits without a limit of time by default, as long as a backend is in
   service.** The assignment bounds the queue by its depth: the 65th request is refused at once,
   and the others wait for a backend. When the last circuit opens, nobody can serve: the queue is
   emptied with `no backend available: every circuit is open`, and new requests and retries get
   the same answer at once until a cooldown ends and a probe is under way (`any_can_attempt`,
   which also decides `unavailable` in `/health`). Without that, clients of a service whose
   backends are all gone would wait without end. The cost is for a single backend: a request that
   fails on it three times in a row ends with this error and does not wait for the cooldown. A
   client that will not wait cancels or disconnects, and its request leaves the queue. `--queue-timeout-secs` ends the wait with an `error`; to reach clients in time it has
   to be lower than their own limit. It is off by default because ending requests during an outage
   only helps a client that has something better to do than to wait, and in the chaos suite it
   cost requests that would have been served, measured before the standby connection existed
   (README, "Chaos survival").
7. **A retry starts the audio again.** The client gets the audio of the new attempt from its start,
   after whatever it already got from the failed one, and no message marks the change. The
   assignment allows it (`assignment/README.md`, line 48): "it's OK to restart from the beginning
   (the client handles the discontinuity)". Holding audio back until an attempt has succeeded would
   avoid it, at the price of the latency that streaming is for.
8. **Unknown fields are accepted and ignored**, also when repeated. The harness sends `priority`,
   for example, and the queue is a FIFO as the assignment asks. A key that the message uses may
   appear only once: with two values it is not clear which one the client means. The cost is that a
   misspelt optional key goes unnoticed.

**Clients and memory**

9. **Memory for one client connection.** Audio of finished streams waits together with that of live
   ones, so the bound is 72 stream buffers with the default settings: 63 with a finished stream, 4
   live ones, 4 that messages already read may start, and one for the last message. At 256 KiB each
   that is 18 MiB per connection. With `--max-streams-per-conn 64` it is 192 buffers, or 48 MiB. A
   single chunk that is larger than a buffer is held alone instead of being dropped, so with very
   large chunks (a backend may send up to 16 MiB) the bound is one chunk per buffer. All connections
   together can reach this times `--max-connections`. That flag and `--client-buffer-bytes` lower
   it. The figures are for the audio that waits in the router. Beside it a connection has the
   frame that is being written, the buffers of the WebSocket and of the socket, and one message
   of up to 1 MiB that is being read.
10. **`--queue-timeout-secs` cannot be 0 and `--max-streams-per-conn` cannot exceed 64.** The bound
    of 512 waiting frames relies on both (section 8.2). With a timeout of 0 every `start` could be
    answered twice, and with many more streams a client that reads its replies could be given up.
    With a timeout of a few seconds the same can happen to a client whose replies and whose
    messages in the dispatcher both stay untouched for that long; memory stays bounded.
11. **A Close frame is not seen while reading is paused.** The same holds for a `cancel` or a
    `close` message. The connection and its streams then live on until the client takes its replies
    or the 30 s of `PAUSE_LIMIT` are over. Reading on would need another bound for what is read.

**Operation**

12. **`/health` is a readiness probe.** It answers 503 when every circuit is open and while
    draining, which tells a load balancer to send traffic elsewhere. As a liveness probe it would be
    wrong: it would restart a process that works because its backends do not, or kill it in the
    middle of a drain. An open port or `/metrics` suits that better.
13. **At force-cancel the dispatcher has 500 ms to answer** (`FLUSH_TIME`, `cut_short`). If it
    hangs, the shutdown goes on without it, and clients are told to finish without the
    `deadline exceeded` error: they see only the Close frame with 1001. The process has to end even
    if one of its tasks does not work.
14. **`mux_backend_state` shows `circuit_open` in place of the connection state** while a circuit is
    open, as the assignment names it. Whether that backend is still draining is visible only in
    `/health`, which shows both.
15. **Signals are those of Unix.** On Windows the code listens for Ctrl-C only, so there is no
    graceful end by SIGTERM. The scripts need `bash`.
16. **`RUST_LOG=trace` logs every WebSocket frame.** The lines come from the WebSocket library. They
    contain the texts of clients and the audio, are not escaped, and are many.
    `RUST_LOG=tts_multiplexer=trace` leaves them out.
17. **The path of a client connection is not checked.** The server accepts a WebSocket handshake on
    any path, not only on `/v1/ws/speech`.

## 12. Testing

- **Unit and integration tests** (`cargo test`) are in the modules that they test. Those that need a
  peer use an in-process backend or client on a free local port (`src/test_support.rs`), and many of
  those about timeouts run on tokio's paused clock.
- **The acceptance harness** (`assignment/test_client.py`) runs against the real binary and the mock
  backends: correctness, multiplexing, chaos, slow consumer, soak, backend removal, and overhead.
- **`scripts/test-graceful-shutdown.sh`** checks four shutdowns of the real binary, with what the
  client sees and the exit status.
- **`tests/supervisor.rs`** runs the real binary as supervisor and worker: a killed worker is
  replaced and clients wait meanwhile, signals to one or both processes, a killed supervisor, a
  port that is taken, and `--no-supervisor`.

Measured results for the chaos, soak, backend removal and overhead suites, and what the chaos gate
of 95 % depends on, are in the README beside their commands. The five performance targets of the
assignment, with a CPU profile at saturation, are in its section "Performance targets of the
assignment".
