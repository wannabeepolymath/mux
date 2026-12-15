# Shared by run-all.sh and scripts/test-graceful-shutdown.sh, which source it after setting ROOT.

# What the mock backend imports. It first shipped in websockets 13.0, the minimum in
# requirements.txt, so an older install fails here instead of when the backend starts.
IMPORT_CHECK="import websockets.asyncio.server"

# Pick a Python that (a) actually runs and (b) has a new enough websockets module.
# Skips broken interpreters (e.g. Homebrew 3.14 with the pyexpat ABI break).
pick_python() {
    local candidates=()
    [[ -n "${PYTHON:-}" ]] && candidates+=("$PYTHON")
    candidates+=(python3 python3.13 python3.12 python3.11 python3.10 /usr/bin/python3)
    local p
    # First pass: prefer one that already has what we need.
    for p in "${candidates[@]}"; do
        command -v "$p" >/dev/null 2>&1 || continue
        if "$p" -c "$IMPORT_CHECK" >/dev/null 2>&1; then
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

# Sets PY. Call stop_on_exit first, so that a signal during the install stops pip.
require_python() {
    PY=$(pick_python) || { echo "No working Python 3 found." >&2; exit 1; }
    echo ">> Using Python: $PY"
    "$PY" -c "$IMPORT_CHECK" 2>/dev/null && return
    echo ">> Installing Python dependencies into $PY..."
    "$PY" -m pip install -q -r "$ROOT/requirements.txt" &
    wait $! || { echo "pip install failed. Try: $PY -m pip install -r requirements.txt" >&2; exit 1; }
}

# A listener left over from an earlier run would be tested instead of this build.
require_free_ports() {  # require_free_ports PORT...
    local port busy=0
    for port in "$@"; do
        if (: </dev/tcp/localhost/"$port") 2>/dev/null; then  # tries both 127.0.0.1 and ::1
            echo "port $port is already in use (find the owner: lsof -nP -iTCP:$port -sTCP:LISTEN)" >&2
            busy=1
        fi
    done
    (( busy == 0 )) || { echo "Stop the processes above and retry." >&2; exit 1; }
}

require_port_tool() {
    command -v lsof >/dev/null || command -v ss >/dev/null ||
        { echo "lsof (or ss, on Linux) is needed to check who owns a port. Install lsof." >&2; exit 1; }
}

# Never settle for a successful connect: any other process on the port would satisfy it.
owns_port() {  # owns_port PID PORT
    if command -v lsof >/dev/null; then
        lsof -nP -a -p "$1" -iTCP:"$2" -sTCP:LISTEN >/dev/null 2>&1
    else
        [[ "$(ss -ltnp "sport = :$2" 2>/dev/null)" == *"pid=$1,"* ]]
    fi
}

wait_ports() {  # wait_ports PID TIMEOUT_SEC PORT...
    local pid=$1 deadline=$((SECONDS + $2)) port
    shift 2
    for port in "$@"; do
        until owns_port "$pid" "$port"; do
            kill -0 "$pid" 2>/dev/null || { echo "process $pid exited before opening port $port" >&2; return 1; }
            (( SECONDS < deadline )) || { echo "timed out waiting for port $port" >&2; return 1; }
            sleep 0.2
        done
    done
}

# Run HANDLER once, on any exit. INT and TERM need their own traps: without one, bash drops a
# SIGINT that arrives while a foreground command such as `sleep` is running. A trap waits for
# the foreground command to finish, so run anything long in the background and `wait` for it.
stop_on_exit() {  # stop_on_exit HANDLER
    trap "trap '' INT TERM; $1" EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
}

# Stop this shell's own children and wait for them. SIGKILL after 5s: in chaos mode the mock
# backend can take from several seconds to minutes to finish its own shutdown.
stop_children() {
    local t=0
    echo ">> Cleaning up"
    kill $(jobs -pr) 2>/dev/null || true
    while [[ -n "$(jobs -pr)" ]] && (( t++ < 25 )); do sleep 0.2; done
    kill -9 $(jobs -pr) 2>/dev/null || true
    wait 2>/dev/null
}
