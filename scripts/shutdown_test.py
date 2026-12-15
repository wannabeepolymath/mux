"""End-to-end graceful-shutdown test. Run it via scripts/test-graceful-shutdown.sh,
which starts the backends and the multiplexer and sets MUX_PID."""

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


async def run_shutdown_test(ws_url: str) -> int:
    """
    Verify graceful shutdown by:
      1) Starting a long-text stream on connection A.
      2) Reading MUX_PID from env (orchestrator script sets this).
      3) Sending SIGTERM to the mux.
      4) Asserting connection A receives at least one chunk + a `done` frame
         (not `error`), proving the in-flight stream completes naturally.
      5) Trying to open a brand-new connection B — expecting refused
         (listener dropped, port freed).
      6) Sending a new `start` on A after SIGTERM — expecting an `error` text
         frame mentioning "server shutting down".

    Returns 0 on PASS, 1 on FAIL, 2 on misconfiguration (no MUX_PID).
    """
    mux_pid = os.environ.get("MUX_PID")
    if not mux_pid:
        print("MUX_PID not set; run via scripts/test-graceful-shutdown.sh")
        return 2
    mux_pid = int(mux_pid)

    long_text = "The quick brown fox jumps over the lazy dog. " * 8

    async with websockets.connect(ws_url) as ws_a:
        # Start a long stream.
        await ws_a.send(json.dumps({
            "type": "start",
            "stream_id": "drain-me",
            "text": long_text,
            "speaker_id": 0,
        }))

        # Wait for `queued` ack.
        ack = json.loads(await ws_a.recv())
        assert ack["type"] == "queued", f"expected queued, got {ack}"

        # Wait for the first audio chunk so we know the stream is dispatched.
        while True:
            msg = await ws_a.recv()
            if isinstance(msg, (bytes, bytearray)):
                break
            parsed = json.loads(msg)
            if parsed.get("type") == "error":
                print(f"FAIL: pre-shutdown error: {parsed}")
                return 1

        # Stream is in flight. Send SIGTERM to the mux.
        os.kill(mux_pid, signal.SIGTERM)

        # Try a new connection — should be refused (listener dropped).
        try:
            await asyncio.wait_for(websockets.connect(ws_url), timeout=2.0)
            print("FAIL: mux still accepting new connections after SIGTERM")
            return 1
        except (ConnectionRefusedError, OSError, asyncio.TimeoutError, websockets.WebSocketException):
            pass  # expected

        # Try a new `start` on connection A — should get error.
        await ws_a.send(json.dumps({
            "type": "start",
            "stream_id": "after-sig",
            "text": "should fail",
            "speaker_id": 0,
        }))

        got_after_sig_error = False
        got_done_for_drain = False

        # Drain the connection until the server closes it.
        try:
            while True:
                msg = await asyncio.wait_for(ws_a.recv(), timeout=60.0)
                if isinstance(msg, (bytes, bytearray)):
                    continue
                parsed = json.loads(msg)
                if parsed.get("type") == "done" and parsed.get("stream_id") == "drain-me":
                    got_done_for_drain = True
                elif parsed.get("type") == "error" and parsed.get("stream_id") == "after-sig":
                    got_after_sig_error = True
        except (websockets.ConnectionClosed, asyncio.TimeoutError):
            pass

        if not got_done_for_drain:
            print("FAIL: in-flight stream did not receive done after SIGTERM")
            return 1
        if not got_after_sig_error:
            print("FAIL: post-SIGTERM start did not receive error frame")
            return 1
        print("PASS: graceful shutdown verified")
        return 0


if __name__ == "__main__":
    parser = argparse.ArgumentParser(
        description="Verify graceful SIGTERM shutdown drains in-flight streams.")
    parser.add_argument("url", help="Multiplexer WebSocket URL")
    sys.exit(asyncio.run(run_shutdown_test(parser.parse_args().url)))
