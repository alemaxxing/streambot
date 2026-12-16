#!/usr/bin/env python3
"""Byte size and response headers of dashboard assets. No browser."""

import http.client
import json
import os
import subprocess
import sys
import tempfile
import time

BIN = sys.argv[1] if len(sys.argv) > 1 else "target/release/streambot"
HTTP_PORT = int(os.environ.get("SB_HTTP", "18082"))
RTMP_PORT = int(os.environ.get("SB_RTMP", "19352"))

PATHS = [
    "/",
    "/favicon.svg",
    "/area-capture.js",
    "/assets/tokens.css",
    "/assets/components.css",
    "/assets/fonts/geist-sans-400.woff2",
    "/assets/fonts/geist-sans-500.woff2",
    "/assets/fonts/geist-sans-600.woff2",
    "/assets/fonts/geist-mono-400.woff2",
    "/assets/fonts/geist-mono-500.woff2",
    "/assets/fonts/OFL.txt",
    "/assets/logo.svg",
]


def main():
    data = tempfile.mkdtemp(prefix="sb-weight-")
    proc = subprocess.Popen(
        [
            BIN,
            "--listen",
            f"127.0.0.1:{RTMP_PORT}",
            "--http",
            f"127.0.0.1:{HTTP_PORT}",
            "--data-dir",
            data,
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        deadline = time.perf_counter() + 5
        while time.perf_counter() < deadline:
            try:
                conn = http.client.HTTPConnection("127.0.0.1", HTTP_PORT, timeout=0.2)
                conn.request("GET", "/")
                resp = conn.getresponse()
                resp.read()
                conn.close()
                if resp.status == 200:
                    break
            except OSError:
                time.sleep(0.02)
        rows = []
        for path in PATHS:
            conn = http.client.HTTPConnection("127.0.0.1", HTTP_PORT, timeout=2)
            conn.request("GET", path)
            resp = conn.getresponse()
            body = resp.read()
            headers = {k.lower(): v for k, v in resp.getheaders()}
            conn.close()
            rows.append(
                {
                    "path": path,
                    "status": resp.status,
                    "bytes": len(body),
                    "content_type": headers.get("content-type"),
                    "cache_control": headers.get("cache-control"),
                    "content_encoding": headers.get("content-encoding"),
                }
            )
            print(json.dumps(rows[-1]), flush=True)
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            proc.kill()
    initial = [
        "/",
        "/favicon.svg",
        "/assets/tokens.css",
        "/assets/components.css",
        "/assets/fonts/geist-sans-400.woff2",
        "/assets/fonts/geist-sans-500.woff2",
        "/assets/fonts/geist-sans-600.woff2",
        "/assets/fonts/geist-mono-400.woff2",
        "/assets/fonts/geist-mono-500.woff2",
    ]
    by = {r["path"]: r["bytes"] for r in rows}
    summary = {
        "initial_bytes": sum(by[p] for p in initial),
        "area_js_bytes": by["/area-capture.js"],
        "compressed": any(r["content_encoding"] for r in rows),
        "assets": rows,
    }
    out = os.environ.get("SB_OUT", "perf/results/page-weight.json")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    with open(out, "w", encoding="utf-8") as fh:
        json.dump(summary, fh, indent=2)
        fh.write("\n")
    print(json.dumps({k: summary[k] for k in ("initial_bytes", "area_js_bytes", "compressed")}))


if __name__ == "__main__":
    main()
