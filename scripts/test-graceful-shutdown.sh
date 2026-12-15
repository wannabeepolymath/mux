#!/usr/bin/env bash
set -euo pipefail

# Starts mock backends + the mux, then runs the python shutdown test.
# Cleans up everything on exit.

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
MUX_BIN="${MUX_BIN:-$ROOT/target/release/tts-multiplexer}"
# mock_backend.py uses --workers N --base-port PORT; run one instance with 3 workers.
BACKEND_BASE_PORT=9100
BACKEND_WORKERS=3
MUX_PORT=9000
METRICS_PORT=9199   # avoid clash with mock_backend health server (9099) and default 9001

pids=()
cleanup() {
    for pid in "${pids[@]:-}"; do
        kill "$pid" 2>/dev/null || true
    done
    wait 2>/dev/null || true
}
trap cleanup EXIT INT TERM

# Pick a working Python with websockets.
pick_python() {
    local candidates=()
    [[ -n "${PYTHON:-}" ]] && candidates+=("$PYTHON")
    candidates+=(python3 python3.13 python3.12 python3.11 python3.10 /usr/bin/python3)
    local p
    for p in "${candidates[@]}"; do
        command -v "$p" >/dev/null 2>&1 || continue
        if "$p" -c "import websockets" >/dev/null 2>&1; then
            echo "$p"; return 0
        fi
    done
    # Fallback: any working python3.
    for p in "${candidates[@]}"; do
        command -v "$p" >/dev/null 2>&1 || continue
        if "$p" -c "import sys" >/dev/null 2>&1; then
            echo "$p"; return 0
        fi
    done
    return 1
}

PY=$(pick_python) || { echo "No working Python 3 found."; exit 1; }
echo ">> Using Python: $PY"

# Ensure websockets is available.
if ! "$PY" -c "import websockets" 2>/dev/null; then
    echo ">> Installing websockets..."
    "$PY" -m pip install -q -r "$ROOT/requirements.txt"
fi

# A listener left over from an earlier run would be tested instead of this build.
for port in "$MUX_PORT" "$METRICS_PORT" 9099 $(seq "$BACKEND_BASE_PORT" $((BACKEND_BASE_PORT + BACKEND_WORKERS - 1))); do
    if (: </dev/tcp/localhost/"$port") 2>/dev/null; then
        echo "port $port is already in use (find the owner: lsof -nP -iTCP:$port -sTCP:LISTEN)" >&2
        exit 1
    fi
done

# Start 3 mock backends (one mock_backend.py process with --workers 3).
echo ">> Starting $BACKEND_WORKERS mock backends on ports $BACKEND_BASE_PORT-$((BACKEND_BASE_PORT + BACKEND_WORKERS - 1))..."
"$PY" "$ROOT/assignment/mock_backend.py" \
    --workers "$BACKEND_WORKERS" \
    --base-port "$BACKEND_BASE_PORT" \
    --calm &
backend_pid=$!
pids+=($backend_pid)

# Prefer lsof to connecting: it proves the listener is the process we started, and a bare
# TCP connect makes the mock backend log a handshake traceback per port.
owns_port() {  # owns_port PID PORT
    if command -v lsof >/dev/null; then
        lsof -nP -a -p "$1" -iTCP:"$2" -sTCP:LISTEN >/dev/null 2>&1
    else
        (: </dev/tcp/127.0.0.1/"$2") 2>/dev/null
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

# Wait for all backend ports to open.
for ((i=0; i<BACKEND_WORKERS; i++)); do
    wait_port "$backend_pid" $((BACKEND_BASE_PORT + i)) 15
done
echo ">> Backends ready."

# Build the comma-separated backend list.
backend_csv=""
for ((i=0; i<BACKEND_WORKERS; i++)); do
    p=$((BACKEND_BASE_PORT + i))
    backend_csv="${backend_csv:+$backend_csv,}127.0.0.1:$p"
done

# Start mux.
echo ">> Starting mux on :$MUX_PORT (metrics :$METRICS_PORT)..."
"$MUX_BIN" \
    --port "$MUX_PORT" \
    --metrics-port "$METRICS_PORT" \
    --backends "$backend_csv" \
    --shutdown-timeout-secs 30 &
mux_pid=$!
pids+=($mux_pid)

wait_port "$mux_pid" "$MUX_PORT" 15
echo ">> Mux ready (PID=$mux_pid)."

# Run the python shutdown test.
export MUX_PID=$mux_pid
"$PY" "$ROOT/scripts/shutdown_test.py" "ws://localhost:$MUX_PORT/v1/ws/speech"
