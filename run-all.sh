#!/usr/bin/env bash
# Run mock backend + tts-multiplexer + test client in one tmux session.
#
# Usage:
#   ./run-all.sh                 # default: chaos backends, basic correctness tests
#   ./run-all.sh --calm          # backends without chaos
#   ./run-all.sh --all           # full test suite
#   ./run-all.sh --chaos --requests 200
#   ./run-all.sh --no-tmux       # no tmux: test output here, the rest in .run-logs/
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

. "$ROOT/scripts/lib.sh"
require_port_tool
stop_on_exit stop_children
require_python

echo ">> Building multiplexer (release)..."
(cd "$ROOT" && exec cargo build --release -p tts-multiplexer) &
wait $!

# One definition of each command, shared by the tmux and inline modes.
BACK_CMD=("$PY" "$ASSIGN/mock_backend.py" --workers "$WORKERS" --base-port "$BASE_PORT"
    --health-port "$HEALTH_PORT" ${BACKEND_FLAGS[@]+"${BACKEND_FLAGS[@]}"})
BACK_PORTS=($(seq "$BASE_PORT" $((BASE_PORT+WORKERS-1))) "$HEALTH_PORT")
MUX_CMD=("$MUX_BIN" --port "$MUX_PORT" --metrics-port "$METRICS_PORT" --backends "$BACKENDS")
TEST_CMD=("$PY" "$ASSIGN/test_client.py" "$MUX_URL" ${TEST_FLAGS[@]+"${TEST_FLAGS[@]}"})

run_inline() {
    local logdir="$ROOT/.run-logs" back_pid mux_pid
    mkdir -p "$logdir"

    echo ">> Starting backend (logs: $logdir/backend.log)"
    "${BACK_CMD[@]}" >"$logdir/backend.log" 2>&1 &
    back_pid=$!
    echo ">> Waiting for backends..."
    wait_ports "$back_pid" 30 "${BACK_PORTS[@]}"

    echo ">> Starting multiplexer (logs: $logdir/mux.log)"
    "${MUX_CMD[@]}" >"$logdir/mux.log" 2>&1 &
    mux_pid=$!
    wait_ports "$mux_pid" 15 "$MUX_PORT" "$METRICS_PORT"

    echo ">> Running tests"
    # In the background so that a signal to this script interrupts `wait` and cleanup runs.
    "${TEST_CMD[@]}" &
    wait $!
}

# Kill the tmux session, if there is one, and wait for its panes' processes to exit.
stop_session() {
    local pids t=0
    pids=$(tmux list-panes -s -t "=$SESSION" -F '#{pane_pid}' 2>/dev/null) || return 0
    tmux kill-session -t "=$SESSION"
    while kill -0 $pids 2>/dev/null && (( t++ < 25 )); do sleep 0.2; done
}

# Runs on every exit from tmux mode. @owner is our PID from the moment we create the session
# until someone attaches to it. Otherwise the session belongs to another run, or to the user.
stop_unattached_session() {
    local pane
    [[ "$(tmux show-options -qv -t "=$SESSION:" @owner 2>/dev/null)" == "$$" ]] || return 0
    for pane in $(tmux list-panes -s -t "=$SESSION" -F '#{pane_id}' 2>/dev/null); do
        tmux capture-pane -p -S - -t "$pane" | grep -v '^$' || true
    done
    stop_session
}

run_tmux() {
    local window="=$SESSION:" back_pid mux_pid attach=attach-session
    stop_on_exit stop_unattached_session

    # Commands are passed to tmux as separate arguments, so no shell re-parses them.
    # remain-on-exit keeps the output of a process that dies.
    back_pid=$(tmux new-session -d -P -F '#{pane_pid}' -s "$SESSION" -n backend "${BACK_CMD[@]}" \; \
        set-option -t "$window" @owner "$$" \; \
        set-option -w -t "$window" remain-on-exit on)
    echo ">> Waiting for backends..."
    wait_ports "$back_pid" 30 "${BACK_PORTS[@]}"
    mux_pid=$(tmux split-window -P -F '#{pane_pid}' -t "$window" -v "${MUX_CMD[@]}")
    wait_ports "$mux_pid" 15 "$MUX_PORT" "$METRICS_PORT"
    tmux split-window -t "$window" -h bash -c \
        '"$@"; echo; echo "[tests done — Ctrl-b d to detach, or: tmux kill-session -t $0]"; exec bash' \
        "$SESSION" "${TEST_CMD[@]}"
    tmux select-layout -t "$window" tiled
    tmux set-option   -t "$window" mouse on >/dev/null

    echo ">> tmux session '$SESSION' started (backend / mux / tests)"
    echo ">> Attaching (without a terminal, use --no-tmux). Detach with Ctrl-b d. Kill with: tmux kill-session -t $SESSION"
    # Not `exec`: if attaching fails, the exit handler has to stop the session. tmux skips the
    # second command in that case. Inside tmux, attaching is refused and switching works.
    [[ -z "${TMUX:-}" ]] || attach=switch-client
    tmux "$attach" -t "=$SESSION" \; set-option -u -t "$window" @owner
}

if [[ $USE_TMUX -eq 1 ]]; then
    command -v tmux >/dev/null || { echo "tmux not found, retry with --no-tmux"; exit 1; }
    stop_session
fi
require_free_ports "$MUX_PORT" "$METRICS_PORT" "${BACK_PORTS[@]}"
if [[ $USE_TMUX -eq 1 ]]; then run_tmux; else run_inline; fi
