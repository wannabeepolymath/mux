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
    "$PY" -m pip install -q websockets
fi

# Start 3 mock backends (one mock_backend.py process with --workers 3).
echo ">> Starting $BACKEND_WORKERS mock backends on ports $BACKEND_BASE_PORT-$((BACKEND_BASE_PORT + BACKEND_WORKERS - 1))..."
"$PY" "$ROOT/assignment/mock_backend.py" \
    --workers "$BACKEND_WORKERS" \
    --base-port "$BACKEND_BASE_PORT" \
    --calm &
pids+=($!)

# Wait for all backend ports to open.
wait_port() {
    local host=$1 port=$2 timeout=${3:-15} t=0
    until (echo >/dev/tcp/"$host"/"$port") 2>/dev/null; do
        sleep 0.2
        t=$((t+1))
        if (( t > timeout*5 )); then
            echo "timed out waiting for $host:$port"; return 1
        fi
    done
}

for ((i=0; i<BACKEND_WORKERS; i++)); do
    wait_port 127.0.0.1 $((BACKEND_BASE_PORT + i)) 15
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

wait_port 127.0.0.1 "$MUX_PORT" 15
echo ">> Mux ready (PID=$mux_pid)."

# Run the python shutdown test.
export MUX_PID=$mux_pid
"$PY" "$ROOT/assignment/test_client.py" "ws://localhost:$MUX_PORT/v1/ws/speech" --shutdown-test
