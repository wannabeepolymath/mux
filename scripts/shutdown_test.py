"""The client's side of one end-to-end graceful-shutdown case. Run it via
scripts/test-graceful-shutdown.sh, which starts the backends and the multiplexer, sets
MUX_PID, and checks the multiplexer's exit status."""

import argparse
import asyncio
import json
import os
import signal
import sys

try:
    import websockets
except ImportError:
    print("Install websockets: pip install -r requirements.txt")
    sys.exit(1)

# The longest answer the mock gives: 12 chunks. From the first one to `done` it takes 2.2 to
# 3.6 s in calm mode. A signal or deadline that is to cut it short must come well before that.
LONG_TEXT = "The quick brown fox jumps over the lazy dog. " * 8

# Between two signals, and before the effect of one is checked.
PAUSE = 0.3

# The signals to send, how each stream ends, in this order, and how many seconds the
# multiplexer may take after the last signal until it has closed the connection.
CASES = {
    "clean-drain": ([signal.SIGTERM], [("late", "error"), ("running", "done")], 10),
    "idle": ([signal.SIGINT], [], 5),
    "second-signal": ([signal.SIGTERM, signal.SIGTERM], [("running", "error")], 5),
    "deadline": ([signal.SIGTERM], [("running", "error")], 5),
}
GOING_AWAY = 1001


async def start(ws, stream_id: str) -> None:
    await ws.send(json.dumps({
        "type": "start", "stream_id": stream_id, "text": LONG_TEXT, "speaker_id": 0,
    }))


async def read_to_close(ws, ends: list) -> int:
    """Adds how each stream ends to `ends`. Returns the code of the Close frame, or None if
    the connection ended without one."""
    try:
        while True:
            msg = await ws.recv()
            if isinstance(msg, str):
                msg = json.loads(msg)
                if msg["type"] in ("done", "error"):
                    ends.append((msg["stream_id"], msg["type"]))
    except websockets.ConnectionClosed as e:
        return e.rcvd.code if e.rcvd else None


async def run_case(case: str, url: str, mux_pid: int) -> str:
    """Returns what is wrong, or an empty string."""
    signals, expected_ends, limit = CASES[case]
    async with websockets.connect(url) as ws:
        if expected_ends:
            await start(ws, "running")
            # Audio shows that a backend has it.
            while isinstance(msg := await ws.recv(), str):
                if json.loads(msg)["type"] != "queued":
                    return f"before the signal: {msg}"

        for sig in signals:
            os.kill(mux_pid, sig)
            await asyncio.sleep(PAUSE)

        if case == "clean-drain":
            try:
                async with websockets.connect(url):
                    return "a new connection is accepted after the signal"
            except ConnectionRefusedError:
                pass
            await start(ws, "late")

        ends = []
        try:
            code = await asyncio.wait_for(read_to_close(ws, ends), limit)
        except asyncio.TimeoutError:
            return f"connection still open {limit} s after the signal; streams ended: {ends}"
        if ends != expected_ends:
            return f"streams ended: {ends}, expected: {expected_ends}"
        if code != GOING_AWAY:
            return f"close code {code}, expected {GOING_AWAY}"
        return ""


async def main(case: str, url: str, mux_pid: int) -> int:
    try:
        wrong = await asyncio.wait_for(run_case(case, url, mux_pid), 30)
    except (OSError, asyncio.TimeoutError, websockets.WebSocketException) as e:
        wrong = repr(e)
    if wrong:
        print(f"{case}: {wrong}")
    return 1 if wrong else 0


if __name__ == "__main__":
    parser = argparse.ArgumentParser(
        description="Shut the multiplexer down and check what a client sees.")
    parser.add_argument("case", choices=CASES)
    parser.add_argument("url", help="Multiplexer WebSocket URL")
    args = parser.parse_args()
    if not os.environ.get("MUX_PID"):
        print("MUX_PID not set; run via scripts/test-graceful-shutdown.sh")
        sys.exit(2)
    sys.exit(asyncio.run(main(args.case, args.url, int(os.environ["MUX_PID"]))))
