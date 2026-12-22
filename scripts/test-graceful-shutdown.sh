#!/usr/bin/env bash
set -euo pipefail

# Starts mock backends + the mux, then runs the python shutdown test.
# Cleans up everything on exit. To run beside something else, set the ports below.

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
MUX_BIN="${MUX_BIN:-$ROOT/target/release/tts-multiplexer}"
# mock_backend.py uses --workers N --base-port PORT; run one instance with 3 workers.
BACKEND_BASE_PORT="${BACKEND_BASE_PORT:-9100}"
BACKEND_WORKERS=3
MUX_PORT="${MUX_PORT:-9000}"
HEALTH_PORT="${HEALTH_PORT:-9099}"      # mock_backend.py's own health server
METRICS_PORT="${METRICS_PORT:-9199}"    # avoid clash with HEALTH_PORT and default 9001

. "$ROOT/scripts/lib.sh"
require_port_tool
stop_on_exit stop_children
require_python

BACKEND_PORTS=($(seq "$BACKEND_BASE_PORT" $((BACKEND_BASE_PORT + BACKEND_WORKERS - 1))) "$HEALTH_PORT")
require_free_ports "$MUX_PORT" "$METRICS_PORT" "${BACKEND_PORTS[@]}"

# Start 3 mock backends (one mock_backend.py process with --workers 3).
echo ">> Starting $BACKEND_WORKERS mock backends on ports $BACKEND_BASE_PORT-$((BACKEND_BASE_PORT + BACKEND_WORKERS - 1))..."
"$PY" "$ROOT/assignment/mock_backend.py" \
    --workers "$BACKEND_WORKERS" \
    --base-port "$BACKEND_BASE_PORT" \
    --health-port "$HEALTH_PORT" \
    --calm &
backend_pid=$!
wait_ports "$backend_pid" 15 "${BACKEND_PORTS[@]}"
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
wait_ports "$mux_pid" 15 "$MUX_PORT" "$METRICS_PORT"
echo ">> Mux ready (PID=$mux_pid)."

# Run the python shutdown test, in the background so that a signal interrupts `wait`.
export MUX_PID=$mux_pid
"$PY" "$ROOT/scripts/shutdown_test.py" "ws://localhost:$MUX_PORT/v1/ws/speech" &
wait $!
