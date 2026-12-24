#!/usr/bin/env python3
"""Throughput at saturation against the theoretical maximum.

    python3 scripts/throughput.py target/release/tts-multiplexer [multiplexer flags...]

Starts the mock (8 workers, --calm --no-jitter) and the multiplexer on ports of its own, keeps
2N = 16 clients sending the texts of the harness one after another, and counts the requests that
`/metrics` reports as successful in a window of 90 s after a warm-up of 15 s. Without jitter a
request occupies its worker for 0.3 s + (chunks - 1) * 0.25 s, so the maximum is N / mean of that.
"""
import asyncio, importlib.util, pathlib, re, subprocess, sys, threading, time, urllib.request

REPO = pathlib.Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location("tc", REPO / "assignment/test_client.py")
tc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(tc)
N, BASE, PORT, MPORT = 8, 9900, 9190, 9191
WARM, WINDOW = 15, 90


def successes():
    m = urllib.request.urlopen(f"http://127.0.0.1:{MPORT}/metrics", timeout=3).read().decode()
    return int(float(re.search(r'mux_requests_total\{status="success"\} (\S+)', m).group(1)))


def service_time(text):
    # mock_backend.py: num_chunks, --first-chunk-delay and --chunk-interval
    return 0.3 + (max(2, min(12, len(text) // 10)) - 1) * 0.25


async def load(url, stop):
    idx = 0

    async def client():
        nonlocal idx
        while time.monotonic() < stop:
            text = tc.TEST_TEXTS[idx % len(tc.TEST_TEXTS)]
            idx += 1
            await tc.send_single_request(url, text, stream_id=f"t-{idx}")

    await asyncio.gather(*[client() for _ in range(2 * N)])


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    mock = subprocess.Popen(
        [sys.executable, REPO / "assignment/mock_backend.py", "--workers", str(N), "--base-port", str(BASE),
         "--health-port", str(BASE - 1), "--calm", "--no-jitter"], stdout=subprocess.DEVNULL)
    time.sleep(1.5)
    backends = ",".join(f"127.0.0.1:{BASE + i}" for i in range(N))
    mux = subprocess.Popen(
        [sys.argv[1], "--port", str(PORT), "--metrics-port", str(MPORT), "--backends", backends, *sys.argv[2:]],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(1.5)
    try:
        out = {}

        def window():
            time.sleep(WARM)
            a, ta = successes(), time.monotonic()
            time.sleep(WINDOW)
            out["n"], out["secs"] = successes() - a, time.monotonic() - ta

        t = threading.Thread(target=window)
        t.start()
        asyncio.run(load(f"ws://127.0.0.1:{PORT}/v1/ws/speech", time.monotonic() + WARM + WINDOW + 3))
        t.join()
        rate = out["n"] / out["secs"]
        theory = N / (sum(map(service_time, tc.TEST_TEXTS)) / len(tc.TEST_TEXTS))
        print(f"served {out['n']} in {out['secs']:.0f} s = {rate:.3f} req/s; "
              f"theoretical {theory:.3f} req/s; ratio {100 * rate / theory:.1f} %")
    finally:
        mux.terminate()
        mock.kill()
        try:
            mux.wait(timeout=10)
        except subprocess.TimeoutExpired:
            mux.kill()


if __name__ == "__main__":
    main()
