#!/usr/bin/env python3
"""Cold start of the release binary.

One sample is one process exec. The clock starts at Popen and stops at the
first HTTP 200 from GET / that contains the dashboard, and at the first
completed RTMP handshake (C0+C1 sent, S0+S1+S2 received).

Runs: 1 discarded warmup, then 5 fresh data dirs and 5 reused data dirs,
alternating fresh/warm. Fresh includes master-key creation.
"""

import http.client
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time

BIN = sys.argv[1] if len(sys.argv) > 1 else "target/release/streambot"
HTTP_PORT = int(os.environ.get("SB_HTTP", "18080"))
RTMP_PORT = int(os.environ.get("SB_RTMP", "19350"))
RUNS = 5


def wait_http(deadline):
    while time.perf_counter() < deadline:
        try:
            conn = http.client.HTTPConnection("127.0.0.1", HTTP_PORT, timeout=0.05)
            conn.request("GET", "/")
            resp = conn.getresponse()
            body = resp.read()
            conn.close()
            if resp.status == 200 and b"Stream Bot" in body:
                return time.perf_counter()
        except OSError:
            time.sleep(0.002)
    return None


def wait_rtmp(deadline):
    """Simple RTMP handshake. Ready = server wrote S0+S1+S2 (3073 bytes)."""
    payload = b"\x03" + b"\x00" * 8 + os.urandom(1528)
    while time.perf_counter() < deadline:
        try:
            sock = socket.create_connection(("127.0.0.1", RTMP_PORT), timeout=0.05)
        except OSError:
            time.sleep(0.002)
            continue
        try:
            sock.settimeout(0.2)
            sock.sendall(payload)
            got = b""
            while len(got) < 3073 and time.perf_counter() < deadline:
                chunk = sock.recv(4096)
                if not chunk:
                    break
                got += chunk
            if len(got) >= 3073:
                # C2 echoes S1.
                sock.sendall(got[1:1537])
                return time.perf_counter(), len(got)
        except OSError:
            pass
        finally:
            try:
                sock.close()
            except OSError:
                pass
        time.sleep(0.002)
    return None, 0


def one(data_dir):
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        [
            BIN,
            "--listen",
            f"127.0.0.1:{RTMP_PORT}",
            "--http",
            f"127.0.0.1:{HTTP_PORT}",
            "--data-dir",
            data_dir,
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    deadline = t0 + 5.0
    box = {}

    def http_job():
        box["http"] = wait_http(deadline)

    def rtmp_job():
        box["rtmp"] = wait_rtmp(deadline)

    threads = [
        threading.Thread(target=http_job),
        threading.Thread(target=rtmp_job),
    ]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    t_http = box.get("http")
    t_rtmp, nbytes = box.get("rtmp", (None, 0))
    err = b""
    proc.terminate()
    try:
        err = proc.stderr.read() if proc.stderr else b""
        proc.wait(timeout=2)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=2)
    if t_http is None or t_rtmp is None:
        sys.stderr.write(err.decode("utf-8", "replace")[-2000:])
        raise SystemExit(f"cold start failed http={t_http} rtmp={t_rtmp}")
    return {
        "dashboard_ms": round((t_http - t0) * 1000, 2),
        "rtmp_handshake_ms": round((t_rtmp - t0) * 1000, 2),
        "rtmp_bytes": nbytes,
        "exit": proc.returncode,
    }


def median(values):
    xs = sorted(values)
    n = len(xs)
    if n % 2:
        return xs[n // 2]
    return (xs[n // 2 - 1] + xs[n // 2]) / 2


def main():
    root = tempfile.mkdtemp(prefix="sb-cold-")
    warm = os.path.join(root, "warm")
    os.mkdir(warm)
    # Prime the warm dir so its samples do not include first-key creation,
    # then discard one extra start of each kind.
    one(warm)
    fresh0 = os.path.join(root, "warm0")
    os.mkdir(fresh0)
    one(fresh0)

    samples = []
    for i in range(RUNS):
        fresh = os.path.join(root, f"fresh-{i}")
        os.mkdir(fresh)
        for kind, path in (("fresh", fresh), ("warm", warm)):
            row = one(path)
            row["kind"] = kind
            row["i"] = i
            samples.append(row)
            print(json.dumps(row), flush=True)

    summary = {"bin": os.path.abspath(BIN), "runs_each": RUNS, "order": "alternating fresh/warm"}
    for kind in ("fresh", "warm"):
        rows = [s for s in samples if s["kind"] == kind]
        for metric in ("dashboard_ms", "rtmp_handshake_ms"):
            vals = [r[metric] for r in rows]
            summary[f"{kind}_{metric}"] = {
                "median": round(median(vals), 2),
                "min": min(vals),
                "max": max(vals),
                "n": len(vals),
            }
    out = os.environ.get("SB_OUT", "perf/results/cold-start.json")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    with open(out, "w", encoding="utf-8") as fh:
        json.dump({"summary": summary, "samples": samples}, fh, indent=2)
        fh.write("\n")
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
