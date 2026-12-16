#!/usr/bin/env python3
"""Dashboard SSE rate, payload size, and server CPU.

One sample is an 8 second read of N already-connected clients. The server
is started once. Order is 1, 10, 50 clients, repeated 5 times (alternating).
A separate single hold of 50 clients for 30s records RSS. Payload is also
measured once with 10 saved destinations.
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

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from cpu import ProcSample, rss_kib  # noqa: E402

BIN = sys.argv[1] if len(sys.argv) > 1 else "target/release/streambot"
HTTP_PORT = int(os.environ.get("SB_HTTP", "18081"))
RTMP_PORT = int(os.environ.get("SB_RTMP", "19351"))
WINDOW = 8.0
RUNS = 5
COUNTS = (1, 10, 50)


def start_server(data_dir):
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
    deadline = time.perf_counter() + 5
    while time.perf_counter() < deadline:
        try:
            conn = http.client.HTTPConnection("127.0.0.1", HTTP_PORT, timeout=0.2)
            conn.request("GET", "/api/status")
            resp = conn.getresponse()
            resp.read()
            conn.close()
            if resp.status == 200:
                return proc
        except OSError:
            time.sleep(0.02)
    err = proc.stderr.read() if proc.stderr else b""
    proc.kill()
    raise SystemExit(err.decode()[-2000:])


def add_destinations(n):
    for i in range(n):
        body = json.dumps(
            {
                "name": f"dest-{i}",
                "url": f"rtmp://127.0.0.1:{19000 + i}/live",
                "key": f"key-{i}-not-real",
            }
        ).encode()
        conn = http.client.HTTPConnection("127.0.0.1", HTTP_PORT, timeout=2)
        conn.request(
            "POST",
            "/api/destinations",
            body=body,
            headers={"content-type": "application/json"},
        )
        resp = conn.getresponse()
        raw = resp.read()
        conn.close()
        if resp.status != 201:
            raise SystemExit(f"add dest {i}: {resp.status} {raw[:200]!r}")


class Client(threading.Thread):
    def __init__(self):
        super().__init__(daemon=True)
        self.sock = None
        self.events = []
        self.errors = 0
        self.bytes = 0
        self.stop_flag = threading.Event()
        self.ready = threading.Event()

    def run(self):
        try:
            sock = socket.create_connection(("127.0.0.1", HTTP_PORT), timeout=3)
        except OSError:
            self.errors += 1
            self.ready.set()
            return
        self.sock = sock
        try:
            sock.sendall(
                (
                    f"GET /api/events HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{HTTP_PORT}\r\n"
                    f"Accept: text/event-stream\r\n"
                    f"Connection: keep-alive\r\n\r\n"
                ).encode()
            )
            sock.settimeout(0.3)
            buf = b""
            while b"\r\n\r\n" not in buf:
                if self.stop_flag.is_set():
                    return
                try:
                    chunk = sock.recv(4096)
                except (socket.timeout, TimeoutError):
                    continue
                if not chunk:
                    self.errors += 1
                    return
                buf += chunk
            head, buf = buf.split(b"\r\n\r\n", 1)
            if b" 200 " not in head.split(b"\r\n", 1)[0]:
                self.errors += 1
                return
            self.ready.set()
            body = b""
            if buf:
                self.bytes += len(buf)
                buf, body = drain_chunks(buf, body, self.events, time.perf_counter())
            while not self.stop_flag.is_set():
                try:
                    chunk = sock.recv(4096)
                except (socket.timeout, TimeoutError):
                    continue
                if not chunk:
                    break
                now = time.perf_counter()
                self.bytes += len(chunk)
                buf += chunk
                body = drain_chunks(buf, body, self.events, now)
                buf = body[0]
                body = body[1]
        except OSError:
            if not self.stop_flag.is_set():
                self.errors += 1
        finally:
            self.ready.set()
            try:
                sock.close()
            except OSError:
                pass

    def stop(self):
        self.stop_flag.set()
        if self.sock is not None:
            try:
                self.sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass


def drain_chunks(buf, body, events, now):
    """Decode chunked transfer bytes. Returns (leftover_chunk_buf, body_carry)."""
    while True:
        split = buf.find(b"\r\n")
        if split < 0:
            break
        line = buf[:split]
        try:
            size = int(line.split(b";", 1)[0], 16)
        except ValueError:
            break
        if len(buf) < split + 2 + size + 2:
            break
        data = buf[split + 2 : split + 2 + size]
        buf = buf[split + 2 + size + 2 :]
        if size == 0:
            break
        body += data
        while b"\n\n" in body:
            raw, body = body.split(b"\n\n", 1)
            if b"data:" in raw:
                events.append((now, raw))
    return buf, body


def payload_of(raw):
    body = []
    for line in raw.split(b"\n"):
        line = line.strip(b"\r")
        if line.startswith(b"data:"):
            body.append(line[5:].lstrip())
    return b"\n".join(body)


def sample(n, window):
    clients = [Client() for _ in range(n)]
    for c in clients:
        c.start()
    for c in clients:
        c.ready.wait(3)
    time.sleep(0.4)
    proc_pid = sample.pid
    cpu = ProcSample(proc_pid)
    t0 = time.perf_counter()
    time.sleep(window)
    t1 = time.perf_counter()
    stats = cpu.finish()
    for c in clients:
        c.stop()
    for c in clients:
        c.join(timeout=2)
    in_window = []
    errors = 0
    wire = 0
    for c in clients:
        errors += c.errors
        for ts, raw in c.events:
            if t0 <= ts <= t1:
                in_window.append(raw)
                wire += len(raw) + 2
    payloads = [len(payload_of(raw)) for raw in in_window if b"data:" in raw]
    elapsed = t1 - t0
    return {
        "clients": n,
        "window_sec": round(elapsed, 3),
        "events": len(in_window),
        "events_per_sec": round(len(in_window) / elapsed, 3),
        "events_per_client_per_sec": round(len(in_window) / elapsed / n, 3),
        "payload_bytes_median": sorted(payloads)[len(payloads) // 2] if payloads else 0,
        "payload_bytes_min": min(payloads) if payloads else 0,
        "payload_bytes_max": max(payloads) if payloads else 0,
        "wire_bytes": wire,
        "errors": errors,
        **stats,
    }


def median(values):
    xs = sorted(values)
    return xs[len(xs) // 2]


def hold_rss(n, seconds):
    clients = [Client() for _ in range(n)]
    for c in clients:
        c.start()
    for c in clients:
        c.ready.wait(3)
    points = []
    t0 = time.perf_counter()
    while time.perf_counter() - t0 < seconds:
        points.append({"t": round(time.perf_counter() - t0, 2), "rss_kib": rss_kib(sample.pid)})
        time.sleep(5)
    for c in clients:
        c.stop()
    for c in clients:
        c.join(timeout=2)
    return points


def main():
    data = tempfile.mkdtemp(prefix="sb-sse-")
    proc = start_server(data)
    sample.pid = proc.pid
    try:
        rows = []
        for i in range(RUNS):
            for n in COUNTS:
                row = sample(n, WINDOW)
                row["i"] = i
                row["destinations"] = 0
                rows.append(row)
                print(json.dumps(row), flush=True)
        rss = hold_rss(50, 30)
        print(json.dumps({"rss_hold_50": rss}), flush=True)
        add_destinations(10)
        wide = sample(1, WINDOW)
        wide["destinations"] = 10
        wide["note"] = "payload with 10 saved destinations, 1 client"
        print(json.dumps(wide), flush=True)
        wide50 = sample(50, WINDOW)
        wide50["destinations"] = 10
        print(json.dumps(wide50), flush=True)
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            proc.kill()

    summary = {}
    for n in COUNTS:
        group = [r for r in rows if r["clients"] == n and r.get("destinations") == 0]
        for key in ("events_per_client_per_sec", "payload_bytes_median", "cpu_pct_one_core"):
            vals = [r[key] for r in group]
            summary[f"n{n}_{key}"] = {
                "median": median(vals),
                "min": min(vals),
                "max": max(vals),
                "n": len(vals),
            }
        summary[f"n{n}_errors"] = sum(r["errors"] for r in group)
    out = os.environ.get("SB_OUT", "perf/results/sse.json")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    with open(out, "w", encoding="utf-8") as fh:
        json.dump(
            {
                "summary": summary,
                "samples": rows,
                "rss_hold_50": rss,
                "payload_10_dest_1_client": wide,
                "cpu_10_dest_50_client": wide50,
            },
            fh,
            indent=2,
        )
        fh.write("\n")
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
