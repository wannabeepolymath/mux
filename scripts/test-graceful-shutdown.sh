#!/usr/bin/env bash
set -euo pipefail

# Starts mock backends, then for each case a mux and the client in shutdown_test.py. A case
# passes if the client saw what it should and the mux exited with the right status.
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

mux_pid=""
failed=0

fail() {  # fail CASE WHY
    echo "FAIL: $1: $2"
    failed=$((failed + 1))
}

run_case() {  # run_case CASE SHUTDOWN_TIMEOUT_SECS EXPECTED_STATUS
    local client=0 status=0 t=0
    # It has the ports. The cleanup kills it.
    if kill -0 "$mux_pid" 2>/dev/null; then
        fail "$1" "not run, the mux of an earlier case is still running"
        return
    fi

    echo ">> $1: starting mux on :$MUX_PORT (metrics :$METRICS_PORT)..."
    "$MUX_BIN" \
        --port "$MUX_PORT" \
        --metrics-port "$METRICS_PORT" \
        --backends "$backend_csv" \
        --shutdown-timeout-secs "$2" &
    mux_pid=$!
    wait_ports "$mux_pid" 15 "$MUX_PORT" "$METRICS_PORT" || { fail "$1" "the mux did not start"; return; }

    # In the background so that a signal interrupts `wait`.
    MUX_PID=$mux_pid "$PY" "$ROOT/scripts/shutdown_test.py" "$1" "ws://127.0.0.1:$MUX_PORT/v1/ws/speech" "$2" &
    wait $! || client=$?

    while kill -0 "$mux_pid" 2>/dev/null && (( t++ < 25 )); do sleep 0.2; done
    if kill -0 "$mux_pid" 2>/dev/null; then
        fail "$1" "the mux is still running 5 s after the client ended (client check: $client)"
        return
    fi
    wait "$mux_pid" || status=$?
    if (( client == 0 && status == $3 )); then
        echo "PASS: $1"
    else
        fail "$1" "client check: $client, mux exit status: $status, expected 0 and $3"
    fi
}

run_case clean-drain 30 0
run_case idle 30 0
run_case second-signal 30 1
run_case deadline 1 1

if (( failed > 0 )); then
    echo "FAIL: graceful shutdown: $failed of the 4 cases failed"
    exit 1
fi
echo "PASS: graceful shutdown verified"
