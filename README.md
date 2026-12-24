# TTS Multiplexer (Rust)

Chaos-resilient WebSocket multiplexer for streaming TTS.

This repo contains:
- `src/`: Rust multiplexer (client WebSocket server + backend dispatcher + forwarding + metrics/health)
- `assignment/`: `mock_backend.py` and `test_client.py` used for evaluation, unmodified
- `scripts/`: graceful-shutdown end-to-end test (`test-graceful-shutdown.sh`, which runs `shutdown_test.py`),
  and `lib.sh`, the start-up and cleanup code it shares with `run-all.sh`
- `DESIGN.md`: how the multiplexer works, and its trade-offs and known limitations
- `docs/superpowers/`: dated plans, specs and results, kept as a record

## Prereqs

- macOS or Linux, with `bash` for the scripts
- Rust (latest stable) + Cargo
- Python 3.10+
- `lsof` (or `ss` on Linux), used by the scripts to check which process owns a port. The
  `--kill-backend` suite of the harness needs `lsof`
- `tmux` (optional, only for the one-command runner below)

Python dependency:

```bash
python3 -m pip install -r requirements.txt
```

## Quick start (one command)

`run-all.sh` builds the multiplexer, starts the 8 mock backends, starts the
multiplexer, and runs the test client — each in its own tmux pane so logs stay
separated and you can detach without killing anything. The tmux session is
always named `tts-mux`: a session of that name that already runs is ended first,
with everything in its panes. `--no-tmux` does not touch it.

```bash
./run-all.sh                # chaos backends + correctness tests
./run-all.sh --calm         # backends without chaos
./run-all.sh --heterogeneous # some backends slower than others
./run-all.sh --all          # full test suite
./run-all.sh -- --soak 120  # forward anything after `--` to test_client.py
./run-all.sh --no-tmux      # no tmux: test output in this terminal, other logs in .run-logs/
```

Inside tmux: detach with `Ctrl-b d`, reattach with `tmux attach -t tts-mux`,
kill with `tmux kill-session -t tts-mux`. Without a terminal to attach to (CI,
for example) the script stops everything it started and fails; use `--no-tmux`
there. That mode waits for the tests, stops everything and exits with their status.

Before each stage the script waits until the process it started is itself
listening on all of its ports: the workers and the mock health port, then the
multiplexer's WebSocket and metrics ports. It does not request `/health` or
`/metrics`. It stops with an error if that process exits or takes too long, or
if a port it needs is already in use.

The script picks a Python that has the `websockets` module, and installs
`requirements.txt` if it finds none. `PYTHON` names the interpreter to try
first; another one that has the module is taken before one that lacks it.

If you'd rather run each piece by hand, the sections below cover that.

## Build

```bash
cargo build --release
```

The binary will be at:

```bash
./target/release/tts-multiplexer
```

## Run: mock backends

From repo root:

```bash
# Default: chaos mode ON
python3 assignment/mock_backend.py --workers 8 --base-port 9100

# Calm mode (no chaos) for initial development
python3 assignment/mock_backend.py --workers 8 --base-port 9100 --calm

# Custom chaos rates
python3 assignment/mock_backend.py --workers 8 --base-port 9100 --crash-rate 0.15 --hang-rate 0.10
```

This starts workers on `9100..9107` and a backend health endpoint on `9099` (mock backend’s own endpoint).
All workers run in one process.

## Run: multiplexer

In a separate terminal:

```bash
./target/release/tts-multiplexer \
  --port 9000 \
  --metrics-port 9001 \
  --backends 127.0.0.1:9100,127.0.0.1:9101,127.0.0.1:9102,127.0.0.1:9103,127.0.0.1:9104,127.0.0.1:9105,127.0.0.1:9106,127.0.0.1:9107
```

Endpoints:
- WebSocket: `ws://127.0.0.1:9000/v1/ws/speech`
- Health: `http://127.0.0.1:9001/health` (503 while every circuit is open and during a shutdown)
- Prometheus: `http://127.0.0.1:9001/metrics`

Quick checks:

```bash
curl -s http://127.0.0.1:9001/health | python3 -m json.tool
curl -s http://127.0.0.1:9001/metrics | head
```

### Flags

Only `--backends` is required. `--help` prints the same list.

| Flag | Default | Range | Meaning |
|---|---|---|---|
| `--backends` | none | at least one | Backends as `host:port`, comma-separated. See below. |
| `--bind` | `0.0.0.0` | an IP address | Address that both ports listen on. `127.0.0.1` keeps them on this machine. |
| `--port` | `9000` | 1 to 65535, or 0 for any free one | Port for client WebSocket connections. |
| `--metrics-port` | `9001` | 1 to 65535, or 0 for any free one | Port for `/health` and `/metrics`. Must differ from `--port` unless both are 0. |
| `--hang-timeout-secs` | `5` | 1 to 86400 | Longest time that a backend may send no audio during a request. |
| `--circuit-threshold` | `3` | 1 or more | Failed requests in a row that open a backend's circuit. |
| `--circuit-cooldown-secs` | `30` | 1 to 86400 | Time that a circuit stays open before the backend is probed. |
| `--max-queue-depth` | `64` | 1 to 1000000 | Requests in the global queue. |
| `--queue-timeout-secs` | none | 1 to 86400 | Longest wait in the queue. After that the request ends with an error. A retry waits anew. Without the flag a request waits until a backend takes it, or until every circuit is open: then it ends with an error at once. |
| `--max-streams-per-conn` | `4` | 1 to 64 | Concurrent streams per client connection. |
| `--max-connections` | `1024` | 1 or more | Client connections at the same time. One more is closed before the WebSocket handshake. |
| `--max-retries` | `3` | 0 or more | Retries per request after an attempt that failed. A request that a backend gives back before it began does not use one, up to 3 times. |
| `--drain-timeout-ms` | `100` | 0 to 86400000 | How long the multiplexer waits for a backend to close a used connection first. 0: it does not wait. |
| `--connect-timeout-secs` | `3` | 1 to 86400 | Limit for a connect to a backend, from the DNS lookup to the end of the handshake. |
| `--client-buffer-bytes` | `262144` | 1 or more | Audio buffer per stream. When it is full, the oldest chunks are dropped. A chunk that is larger than the buffer is kept alone. |
| `--shutdown-timeout-secs` | `30` | 1 to 86400 | How long a shutdown waits for running streams before it cancels them. The process ends within about one more second. |
| `--no-standby` | off | a switch | Without it, each backend slot keeps a second, idle connection to its backend and closes it when the request of the slot has ended. Give it for backends that do not accept a second connection. |

A backend is a DNS name, an IPv4 address or an IPv6 address in brackets, always with a port
from 1 to 65535: `tts-0.example:9100,10.0.0.5:9100,[::1]:9100`. A name is looked up at each
connect, so it need not resolve at startup.

The multiplexer refuses to start, with a message and exit status 2, if

- `--backends` is missing, or an entry is not a valid `host:port`;
- the same backend is given twice, also in another spelling (`localhost:9100,LocalHost.:9100`).
  `localhost` and `127.0.0.1` are not recognised as the same;
- `--port` and `--metrics-port` are equal and not 0;
- a value is outside its range.

It exits with status 1 if it cannot open one of its ports.

`RUST_LOG` sets the log level, `info` by default. `RUST_LOG=tts_multiplexer=debug` shows each
request and client connection.

### Stopping it

Ctrl-C (SIGINT) or SIGTERM starts a graceful shutdown: no new connections or requests, and
running streams may finish within `--shutdown-timeout-secs`. A second signal ends them at once
with an error. The exit status is 0 if everything was completed and all clients were
disconnected, and 1 otherwise.

## Run tests (Python harness)

All suites target the multiplexer WebSocket URL:

```bash
URL="ws://127.0.0.1:9000/v1/ws/speech"
```

### Correctness

```bash
python3 assignment/test_client.py "$URL"
# or explicitly:
python3 assignment/test_client.py "$URL" --correctness
```

### Chaos survival (the assignment requires >95%; the harness passes from 95%)

```bash
python3 assignment/test_client.py "$URL" --chaos --requests 200 --concurrency 16
```

**Measured:** 17 runs of this suite, 16 with this command and one inside `--all`, each against a
fresh mock with its default chaos and a fresh multiplexer with default settings: 14 runs
succeeded for all 200 requests and 3 for 199 (99.5 %). Each of the 3 failed requests had used up
its retries: four attempts in a row met a crash, a hang or a malformed answer. No run logged an
error or a panic, no worker refused connections at the end of a run, and the multiplexer ended
every run with status 0. The numbers are from a development machine that did other work at the
time.

What decides the result is the `hang` mode of the mock:

- A worker in this mode (5 % of its connections) sleeps for 300 s after `queued`. The multiplexer
  gives the attempt up after `--hang-timeout-secs` and sends the request to another worker, so
  the client gets its audio. But the worker keeps `active` set until its sleep is over and answers
  every new connection with `Worker busy`, although the connection of the request is closed.
- Left alone, each hang takes one of the 8 workers away for 300 s, and after 210 to 240 s all 8
  are gone. Requests then wait in the queue, and the harness counts a request as timed out when a
  message for it arrives later than 30 s after its `start`. Without the standby connection below,
  three runs on the same machine reached 75.5, 88 and 91.5 %.
- A worker clears `active` when the handler of any connection ends that it had admitted, not only
  the one that runs the request. So each backend slot holds a second connection, the standby: it
  is opened together with the first, never gets a request, and is closed when the request of the
  slot has ended. A worker that hangs takes connections again at once (DESIGN.md, section 3.2).

The standby relies on that behaviour of the worker. A backend that keeps its busy state until
the hang is over stays away for that long, as before, and the standby then costs one idle
connection per backend. `--no-standby` turns it off for backends that do not accept a second
connection.

Measured before the standby existed: `--queue-timeout-secs 30` made the result worse (29 to
50.5 % in 8 runs). The harness checks its timeout only when a message arrives, so an error after
30 s lets each client go on to its next request, and the 200 requests were used up while the
workers were still gone.

### Stream multiplexing

```bash
python3 assignment/test_client.py "$URL" --multiplex
```

### Slow consumer / backpressure

```bash
python3 assignment/test_client.py "$URL" --slow-consumer
```

### Soak test (memory stability)

```bash
# 10 minutes:
python3 assignment/test_client.py "$URL" --soak 600 --concurrency 8
```

The suite checks the success rate only. Watch the memory of the multiplexer beside it, for
example with `ps -o rss= -p "$(pgrep -x tts-multiplexer)"`.

**Measured:** `--soak 600` against the calm mock served 2184 requests, all of
them successfully, while the resident memory of the multiplexer went from 6.4 MB to 10.3 MB.

`--soak 600` with 16 clients against the mock with its default chaos served 1074 requests, 99.5 %
of them successfully. The resident memory was 4.9 MB before the first request and then moved
between 6.3 and 11.0 MB without a trend: it averaged 9.2 MB in the first minute and 10.0 MB in the
last.

### Backend removal mid-test (circuit-breaker behavior)

```bash
python3 assignment/test_client.py "$URL" --kill-backend 9107
```

The suite sends SIGKILL to every process that `lsof -ti :9107` lists. That is each process with
a socket on this port, at either end of a connection:

- the mock backend. All its workers run in one process, so all of them end. To lose only one,
  start that worker by itself: `--workers 7 --base-port 9100` in one process, and
  `--workers 1 --base-port 9107 --health-port 9098` in another;
- the multiplexer, if it runs on the same machine under the same user: it keeps warm connections
  to every worker, so it is nearly always on that list. A run here killed both, and none of the
  30 requests after it could succeed. To test the loss of a backend without this, stop the
  process of the worker yourself while another suite runs.

The verdict does not depend on the kill: the suite passes when 26 of the 30 requests after it
succeed, also when it found no process to kill. Look for its `Killed PID` line.

### Performance overhead comparison

Compares TTFC through the multiplexer vs direct-to-backend:

```bash
python3 assignment/test_client.py "$URL" --compare ws://127.0.0.1:9100/v1/ws/speech
```

Start the mock with `--calm --no-jitter` for this suite. It sends 10 requests each way and
compares the medians of those that succeeded; if one side has none, it prints `SKIP` and still
passes. With jitter the mock draws the delay before the first chunk from 240 to 390 ms, so the
difference of the two medians is mostly chance: two runs showed +45 and +53 ms, and one against
the mock with its default chaos showed -13.6 ms.

**Measured** without jitter, four runs: 306.8 to 307.8 ms direct and 302.4 to 303.4 ms through
the multiplexer, so it adds no delay that this suite can measure.

### Full suite

```bash
python3 assignment/test_client.py "$URL" --all
```

This runs correctness, multiplexing, chaos, slow consumer and a soak of 120 s. Backend removal
and the overhead comparison run only if their own flags are given as well.

## Run Rust unit tests

```bash
cargo test
```

They need neither the mock backend nor Python: the tests start what they need on free local ports.

## Run the graceful-shutdown test

```bash
cargo build --release
scripts/test-graceful-shutdown.sh
```

The script does not build. It starts three calm mock backends, and for each case a multiplexer
and a client. A case passes if the client saw what it should and the multiplexer exited with
the expected status:

| Case | What happens | Expected | Exit status |
|---|---|---|---|
| `clean-drain` | SIGTERM while a stream runs | The stream completes. A new connection and a new `start` are refused. | 0 |
| `idle` | SIGINT with a client but no stream | The client is disconnected. | 0 |
| `second-signal` | SIGTERM twice while a stream runs | The stream ends with an error. | 1 |
| `deadline` | SIGTERM while a stream runs that takes longer than the timeout of 1 s | The stream ends with an error, not before the timeout (the script allows 10 % less for its own timing). | 1 |

In each case the connection has to close with code 1001. The script itself exits with 0 if all
four cases pass, and with 1 if one fails.

These environment variables change what it uses, for example to run it beside something else:

| Variable | Default | Meaning |
|---|---|---|
| `MUX_BIN` | `target/release/tts-multiplexer` | The binary to test. |
| `PYTHON` | the first suitable one | The Python interpreter to try first. |
| `MUX_PORT` | `9000` | Client port of the multiplexer. |
| `METRICS_PORT` | `9199` | Its health and metrics port. |
| `BACKEND_BASE_PORT` | `9100` | First of the three backend ports. |
| `HEALTH_PORT` | `9099` | Health port of the mock backend. |
