#!/usr/bin/env bash
# Run mock backend + tts-multiplexer + test client in one tmux session.
#
# Usage:
#   ./run-all.sh                 # default: chaos backends, basic correctness tests
#   ./run-all.sh --calm          # backends without chaos
#   ./run-all.sh --all           # full test suite
#   ./run-all.sh --chaos --requests 200
#   ./run-all.sh --no-tmux       # run inline (background procs + foreground tests)
#
# Anything after `--` is forwarded verbatim to test_client.py.
#   ./run-all.sh -- --soak 120
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
WORKERS=8
BASE_PORT=9100
HEALTH_PORT=9099
MUX_PORT=9000
METRICS_PORT=9001
SESSION="tts-mux"
USE_TMUX=1
BACKEND_FLAGS=()
TEST_FLAGS=()

# Split args at `--`: before goes to backend/test heuristics, after goes only to test client.
forwarding=0
for arg in "$@"; do
    if [[ $forwarding -eq 1 ]]; then
        TEST_FLAGS+=("$arg")
        continue
    fi
    case "$arg" in
        --)         forwarding=1 ;;
        --no-tmux)  USE_TMUX=0 ;;
        --calm)     BACKEND_FLAGS+=("--calm") ;;
        --heterogeneous) BACKEND_FLAGS+=("--heterogeneous") ;;
        *)          TEST_FLAGS+=("$arg") ;;
    esac
done

BACKENDS=""
for ((i=0; i<WORKERS; i++)); do
    p=$((BASE_PORT + i))
    BACKENDS+="${BACKENDS:+,}127.0.0.1:${p}"
done

ASSIGN="$ROOT/assignment"
MUX_BIN="$ROOT/target/release/tts-multiplexer"
MUX_URL="ws://localhost:${MUX_PORT}/v1/ws/speech"

# --- Pre-flight ---
command -v cargo >/dev/null || { echo "cargo not found"; exit 1; }

# Pick a Python that (a) actually runs and (b) has the websockets module.
# Skips broken interpreters (e.g. Homebrew 3.14 with the pyexpat ABI break).
pick_python() {
    local candidates=()
    [[ -n "${PYTHON:-}" ]] && candidates+=("$PYTHON")
    candidates+=(python3 python3.13 python3.12 python3.11 python3.10 /usr/bin/python3)
    local p
    # First pass: prefer one that already has websockets installed.
    for p in "${candidates[@]}"; do
        command -v "$p" >/dev/null 2>&1 || continue
        if "$p" -c "import websockets" >/dev/null 2>&1; then
            command -v "$p"; return 0
        fi
    done
    # Second pass: any interpreter that at least imports stdlib cleanly.
    for p in "${candidates[@]}"; do
        command -v "$p" >/dev/null 2>&1 || continue
        if "$p" -c "import sys, xml.parsers.expat" >/dev/null 2>&1; then
            command -v "$p"; return 0
        fi
    done
    return 1
}

PY=$(pick_python) || { echo "No working Python 3 with websockets found. Install: pip install websockets"; exit 1; }
echo ">> Using Python: $PY"

if ! "$PY" -c "import websockets" 2>/dev/null; then
    echo ">> Installing websockets into $PY..."
    "$PY" -m pip install -q -r "$ROOT/requirements.txt" || {
        echo "pip install failed under $PY. Try: $PY -m pip install -r requirements.txt"; exit 1;
    }
fi

echo ">> Building multiplexer (release)..."
(cd "$ROOT" && cargo build --release -p tts-multiplexer)

# One definition of each command, shared by the tmux and inline modes.
BACK_CMD=("$PY" "$ASSIGN/mock_backend.py" --workers "$WORKERS" --base-port "$BASE_PORT"
    --health-port "$HEALTH_PORT" ${BACKEND_FLAGS[@]+"${BACKEND_FLAGS[@]}"})
MUX_CMD=("$MUX_BIN" --port "$MUX_PORT" --metrics-port "$METRICS_PORT" --backends "$BACKENDS")
TEST_CMD=("$PY" "$ASSIGN/test_client.py" "$MUX_URL" ${TEST_FLAGS[@]+"${TEST_FLAGS[@]}"})

port_in_use() {  # port_in_use PORT  (localhost: checks both 127.0.0.1 and ::1)
    (: </dev/tcp/localhost/"$1") 2>/dev/null
}

# A listener left over from an earlier run would be tested instead of this build.
require_free_ports() {
    local port busy=0
    for port in "$@"; do
        if port_in_use "$port"; then
            echo "port $port is already in use (find the owner: lsof -nP -iTCP:$port -sTCP:LISTEN)" >&2
            busy=1
        fi
    done
    (( busy == 0 )) || { echo "Stop the processes above and retry." >&2; exit 1; }
}

# Prefer lsof to connecting: it proves the listener is the process we started, and a bare
# TCP connect makes the mock backend log a handshake traceback per port.
owns_port() {  # owns_port PID PORT
    if command -v lsof >/dev/null; then
        lsof -nP -a -p "$1" -iTCP:"$2" -sTCP:LISTEN >/dev/null 2>&1
    else
        port_in_use "$2"
    fi
}

wait_port() {  # wait_port PID PORT TIMEOUT_SEC
    local pid=$1 port=$2 deadline=$((SECONDS + $3))
    until owns_port "$pid" "$port"; do
        kill -0 "$pid" 2>/dev/null || { echo "process $pid exited before opening port $port" >&2; return 1; }
        (( SECONDS < deadline )) || { echo "timed out waiting for port $port" >&2; return 1; }
        sleep 0.2
    done
}

wait_backends() {  # wait_backends PID
    local i
    echo ">> Waiting for backends..."
    for ((i=0; i<WORKERS; i++)); do wait_port "$1" $((BASE_PORT+i)) 30; done
}

# Stop this shell's own children and wait for them. SIGKILL after 5s: in chaos mode the mock
# backend can take from several seconds to minutes to finish its own shutdown.
stop_children() {
    local t=0
    trap '' INT TERM
    echo ">> Cleaning up"
    kill $(jobs -pr) 2>/dev/null || true
    while [[ -n "$(jobs -pr)" ]] && (( t++ < 25 )); do sleep 0.2; done
    kill -9 $(jobs -pr) 2>/dev/null || true
    wait 2>/dev/null
}

run_inline() {
    local logdir="$ROOT/.run-logs" back_pid mux_pid
    mkdir -p "$logdir"
    trap stop_children EXIT

    echo ">> Starting backend (logs: $logdir/backend.log)"
    "${BACK_CMD[@]}" >"$logdir/backend.log" 2>&1 &
    back_pid=$!
    wait_backends "$back_pid"

    echo ">> Starting multiplexer (logs: $logdir/mux.log)"
    "${MUX_CMD[@]}" >"$logdir/mux.log" 2>&1 &
    mux_pid=$!
    wait_port "$mux_pid" "$MUX_PORT" 15

    echo ">> Running tests"
    # In the background so that a signal to this script interrupts `wait` and cleanup runs.
    "${TEST_CMD[@]}" &
    wait $!
}

# Kill our tmux session, if there is one, and wait for its panes' processes to exit.
stop_session() {
    local pids t=0
    pids=$(tmux list-panes -s -t "=$SESSION" -F '#{pane_pid}' 2>/dev/null) || return 0
    tmux kill-session -t "=$SESSION"
    while kill -0 $pids 2>/dev/null && (( t++ < 25 )); do sleep 0.2; done
}

tmux_start_failed() {
    local pane
    for pane in $(tmux list-panes -s -t "=$SESSION" -F '#{pane_id}' 2>/dev/null); do
        tmux capture-pane -p -S - -t "$pane" | grep -v '^$' || true
    done
    stop_session
}

run_tmux() {
    local window="=$SESSION:" back_pid mux_pid
    trap tmux_start_failed EXIT

    # Commands are passed to tmux as separate arguments, so no shell re-parses them.
    # remain-on-exit keeps the output of a process that dies.
    back_pid=$(tmux new-session -d -P -F '#{pane_pid}' -s "$SESSION" -n backend "${BACK_CMD[@]}" \; \
        set-option -w -t "$window" remain-on-exit on)
    wait_backends "$back_pid"
    mux_pid=$(tmux split-window -P -F '#{pane_pid}' -t "$window" -v "${MUX_CMD[@]}")
    wait_port "$mux_pid" "$MUX_PORT" 15
    tmux split-window -t "$window" -h bash -c \
        '"$@"; echo; echo "[tests done — Ctrl-b d to detach, or: tmux kill-session -t $0]"; exec bash' \
        "$SESSION" "${TEST_CMD[@]}"
    tmux select-layout -t "$window" tiled
    tmux set-option   -t "$window" mouse on >/dev/null

    echo ">> tmux session '$SESSION' started (backend / mux / tests)"
    echo ">> Attaching. Detach with Ctrl-b d. Kill with: tmux kill-session -t $SESSION"
    exec tmux attach -t "=$SESSION"
}

if [[ $USE_TMUX -eq 1 ]]; then
    command -v tmux >/dev/null || { echo "tmux not found, retry with --no-tmux"; exit 1; }
    stop_session
fi
require_free_ports "$MUX_PORT" "$METRICS_PORT" "$HEALTH_PORT" $(seq "$BASE_PORT" $((BASE_PORT+WORKERS-1)))
if [[ $USE_TMUX -eq 1 ]]; then run_tmux; else run_inline; fi
