"""The client's side of one end-to-end graceful-shutdown case. Run it via
scripts/test-graceful-shutdown.sh, which starts the backends and the multiplexer, sets
MUX_PID, and checks the multiplexer's exit status."""

import argparse
import asyncio
import json
import os
import signal
import sys
import time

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

# The part of the shutdown timeout that a stream the deadline cuts short must have been given.
# A loaded machine only makes its end later, never earlier, so this can be close to 1. The rest
# is for the clocks and timers of two processes.
MIN_OF_TIMEOUT = 0.9

# The signals to send, how each stream ends, in this order, and how many seconds the
# multiplexer may take until it has closed the connection. They count from PAUSE after the last
# signal, in clean-drain from when the late stream was sent.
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


def kind(msg):
    """The stream and type of a text message, or "audio"."""
    if not isinstance(msg, str):
        return "audio"
    msg = json.loads(msg)
    return msg.get("stream_id"), msg.get("type")


async def read_to_close(ws, texts: list) -> tuple:
    """Adds the kind of each text message to `texts`: after the first audio, only the end of a
    stream has one. Returns the code of the Close frame, or None if the connection ended
    without one, and when the last text came."""
    last = None
    try:
        while True:
            msg = await ws.recv()
            if isinstance(msg, str):
                last = time.monotonic()
                texts.append(kind(msg))
    except websockets.ConnectionClosed as e:
        return e.rcvd.code if e.rcvd else None, last


async def run_case(case: str, url: str, mux_pid: int, timeout: float) -> str:
    """Returns what is wrong, or an empty string."""
    signals, expected_ends, limit = CASES[case]
    async with websockets.connect(url) as ws:
        if expected_ends:
            await start(ws, "running")
            # Audio shows that a backend has it.
            for expected in (("running", "queued"), "audio"):
                msg = await ws.recv()
                if kind(msg) != expected:
                    came = msg if isinstance(msg, str) else "audio"
                    return f"before the signal: {came}, expected: {expected}"

        texts = []
        reader = asyncio.create_task(read_to_close(ws, texts))
        for n, sig in enumerate(signals, 1):
            if texts or reader.done():
                return (f"the stream did not run until signal {n}: texts: {texts}, "
                        f"connection closed: {reader.done()}")
            signalled = time.monotonic()
            os.kill(mux_pid, sig)
            await asyncio.sleep(PAUSE)

        if case == "clean-drain":
            try:
                async with websockets.connect(url):
                    return "a new connection is accepted after the signal"
            except ConnectionRefusedError:
                pass
            await start(ws, "late")

        try:
            code, ended = await asyncio.wait_for(reader, limit)
        except asyncio.TimeoutError:
            return f"connection still open {limit} s after the signal; texts: {texts}"
        if texts != expected_ends:
            return f"texts: {texts}, expected: {expected_ends}"
        if case == "deadline" and ended - signalled < MIN_OF_TIMEOUT * timeout:
            return (f"stream ended {ended - signalled:.2f} s after the signal, "
                    f"expected at least {MIN_OF_TIMEOUT} of the timeout of {timeout} s")
        if code != GOING_AWAY:
            return f"close code {code}, expected {GOING_AWAY}"
        return ""


async def main(case: str, url: str, mux_pid: int, timeout: float) -> int:
    try:
        wrong = await asyncio.wait_for(run_case(case, url, mux_pid, timeout), 30)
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
    parser.add_argument("timeout", type=float, help="Its --shutdown-timeout-secs")
    args = parser.parse_args()
    if not os.environ.get("MUX_PID"):
        print("MUX_PID not set; run via scripts/test-graceful-shutdown.sh")
        sys.exit(2)
    sys.exit(asyncio.run(main(args.case, args.url, int(os.environ["MUX_PID"]), args.timeout)))
