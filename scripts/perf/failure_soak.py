#!/usr/bin/env python3
"""Failure, recovery, and soak measurements for a release streambot binary.

One sample is one completed trial (one outage, one handshake, one ingest
restart, or one unhappy add). Trials of a case run back to back. The median
is the middle of the sorted samples (index 2 of 5). Profile runs are separate
and are not part of the reported timings.

Usage: failure_soak.py {reconnect,ingest,browser,unhappy,handshake,soak,profile,summarize}
"""

import json
import os
import queue
import shutil
import signal
import socket
import ssl
import statistics
import struct
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get("BIN", ROOT / "target/release/streambot"))
OUT = Path(os.environ.get("PERF_OUT", "/tmp/streambot-perf-failure"))
RUNS = int(os.environ.get("RUNS", "5"))
DOWNS = [float(x) for x in os.environ.get("DOWNS", "1,5,30").split(",") if x]
SOAK_SECONDS = int(os.environ.get("SOAK_SECONDS", "1920"))
PERF = os.environ.get("PERF", "/usr/lib/linux-tools/6.8.0-155-generic/perf")
CHROME = os.environ.get("CHROME", "/usr/local/bin/google-chrome")

OUT.mkdir(parents=True, exist_ok=True)
RESULTS = OUT / "results.jsonl"


def now():
    return time.time()


def log(msg):
    print(f"{now():.3f} {msg}", flush=True)


def rec(obj):
    obj["t"] = now()
    with RESULTS.open("a") as f:
        f.write(json.dumps(obj) + "\n")
    log(json.dumps(obj, sort_keys=True)[:500])


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def port_listening(port):
    needle = f":{port:04X}"
    for name in ("/proc/net/tcp", "/proc/net/tcp6"):
        try:
            lines = open(name, encoding="ascii").read().splitlines()
        except FileNotFoundError:
            continue
        for line in lines[1:]:
            parts = line.split()
            if len(parts) > 3 and parts[1].upper().endswith(needle) and parts[3] == "0A":
                return True
    return False


def wait_listen(port, timeout=5):
    end = now() + timeout
    while now() < end:
        if port_listening(port):
            return now()
        time.sleep(0.01)
    raise TimeoutError(f"port {port} did not listen")


def wait_quiet(port, timeout=3):
    end = now() + timeout
    while now() < end:
        if not port_listening(port):
            return
        time.sleep(0.01)
    raise TimeoutError(f"port {port} stayed up")


class Proc:
    def __init__(self, args, log_path, env=None, stamp=False):
        self.log_path = Path(log_path)
        self.log_path.parent.mkdir(parents=True, exist_ok=True)
        self.stamp = stamp
        if env is None:
            env = os.environ.copy()
        else:
            env = env.copy()
        # The tmux session injects a libncurses that makes ffmpeg warn on stderr.
        if "tmux" in env.get("LD_LIBRARY_PATH", ""):
            env.pop("LD_LIBRARY_PATH", None)
        if stamp:
            self.p = subprocess.Popen(
                args,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=env,
                start_new_session=True,
                text=True,
            )
            self._threads = [
                threading.Thread(target=self._copy, args=(self.p.stdout, self.log_path.with_suffix(".out")), daemon=True),
                threading.Thread(target=self._stamp, args=(self.p.stderr,), daemon=True),
            ]
            for t in self._threads:
                t.start()
        else:
            self.logf = open(self.log_path, "w")
            self.p = subprocess.Popen(
                args,
                stdout=self.logf,
                stderr=subprocess.STDOUT,
                env=env,
                start_new_session=True,
            )

    def _stamp(self, pipe):
        with open(self.log_path, "w") as f:
            for line in pipe:
                f.write(f"{now():.6f} {line}")
                f.flush()

    def _copy(self, pipe, path):
        with open(path, "w") as f:
            for line in pipe:
                f.write(line)
                f.flush()

    def alive(self):
        return self.p.poll() is None

    def kill(self, sig=signal.SIGKILL):
        if self.p.poll() is not None:
            return
        try:
            os.killpg(self.p.pid, sig)
        except ProcessLookupError:
            return
        try:
            self.p.wait(timeout=3)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(self.p.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            self.p.wait(timeout=3)


def read_proc(pid, key):
    text = Path(f"/proc/{pid}/status").read_text()
    for line in text.splitlines():
        if line.startswith(key + ":"):
            return line.split()[1]
    return None


def rss_kb(pid):
    return int(read_proc(pid, "VmRSS"))


def nthreads(pid):
    return int(read_proc(pid, "Threads"))


def fd_count(pid):
    return len(os.listdir(f"/proc/{pid}/fd"))


def cpu_ticks(pid):
    text = Path(f"/proc/{pid}/stat").read_text()
    rest = text.rsplit(")", 1)[1].split()
    return int(rest[11]) + int(rest[12])


class FlvWatch:
    """Tail an FLV and record complete video tags."""

    def __init__(self, path):
        self.path = Path(path)
        self.frames = []
        self.complete = 0
        self.lock = threading.Lock()
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _run(self):
        buf = b""
        pos = 0
        header = False
        while not self.stop.is_set():
            try:
                size = self.path.stat().st_size
            except OSError:
                time.sleep(0.01)
                continue
            if size < pos:
                pos = 0
                buf = b""
                header = False
            if size > pos:
                with open(self.path, "rb") as f:
                    f.seek(pos)
                    chunk = f.read(size - pos)
                pos += len(chunk)
                buf += chunk
                buf, header = self._consume(buf, header, pos)
            else:
                time.sleep(0.005)

    def _consume(self, buf, header, pos):
        if not header:
            if len(buf) < 13 or buf[:3] != b"FLV":
                return buf, False
            off = int.from_bytes(buf[5:9], "big")
            if len(buf) < off + 4:
                return buf, False
            buf = buf[off + 4 :]
            header = True
        while len(buf) >= 11:
            size = int.from_bytes(buf[1:4], "big")
            total = 11 + size + 4
            if len(buf) < total:
                break
            tag = buf[0]
            ts = int.from_bytes(buf[4:7], "big") | (buf[7] << 24)
            body = buf[11 : 11 + size]
            wall = now()
            if tag == 9 and size >= 2:
                ft = body[0] >> 4
                codec = body[0] & 0x0F
                avc = body[1]
                picture = codec == 7 and avc == 1
                key = picture and ft == 1
                with self.lock:
                    self.frames.append(
                        {"wall": wall, "dts": ts, "key": key, "picture": picture, "avc": avc, "ft": ft}
                    )
                    self.complete = pos - len(buf) + total
            elif tag in (8, 18):
                with self.lock:
                    self.complete = pos - len(buf) + total
            buf = buf[total:]
        return buf, header

    def copy_frames(self):
        with self.lock:
            return list(self.frames)

    def snapshot(self, dest):
        with self.lock:
            n = self.complete
        if n <= 0:
            raise RuntimeError(f"no complete flv tags in {self.path}")
        data = self.path.read_bytes()[:n]
        Path(dest).write_bytes(data)
        return n

    def close(self):
        self.stop.set()
        self.thread.join(timeout=1)


def publisher_cmd(url, scale, bitrate, gop, seconds=None, audio="64k", x264=None):
    cmd = [
        "ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "warning",
        "-re", "-f", "lavfi", "-i", f"testsrc2=size={scale}:rate=30",
        "-re", "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
        "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
        "-b:v", bitrate, "-maxrate", bitrate, "-bufsize", bitrate,
        "-g", str(gop), "-keyint_min", str(gop), "-bf", "0", "-sc_threshold", "0",
    ]
    if x264:
        cmd += ["-x264-params", x264]
    cmd += [
        "-c:a", "aac", "-b:a", audio, "-ar", "48000", "-ac", "2",
    ]
    if seconds:
        cmd += ["-t", str(seconds)]
    cmd += ["-f", "flv", url]
    return cmd


def sink_cmd(port, key, path, timeout=60):
    return [
        "ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "warning",
        "-listen", "1", "-timeout", str(timeout), "-tcp_nodelay", "1",
        "-rtmp_buffer", "0", "-fflags", "nobuffer",
        "-analyzeduration", "0", "-probesize", "32",
        "-i", f"rtmp://127.0.0.1:{port}/live/{key}",
        "-c", "copy", "-flush_packets", "1",
        "-y", str(path),
    ]


def ffprobe(path):
    r = subprocess.run(
        [
            "ffprobe", "-v", "error", "-count_frames",
            "-show_entries", "stream=codec_name,codec_type,nb_read_frames,width,height",
            "-of", "json", str(path),
        ],
        capture_output=True, text=True,
    )
    if r.returncode != 0:
        return {"error": r.stderr.strip(), "streams": []}
    return json.loads(r.stdout or "{}")


def first_pict(path):
    r = subprocess.run(
        [
            "ffprobe", "-v", "error", "-select_streams", "v:0",
            "-show_frames", "-show_entries", "frame=key_frame,pict_type,pkt_dts_time",
            "-read_intervals", "%+#1", "-of", "json", str(path),
        ],
        capture_output=True, text=True,
    )
    if r.returncode != 0:
        return {"error": r.stderr.strip()}
    frames = json.loads(r.stdout or "{}").get("frames") or []
    return frames[0] if frames else {"error": "no frame"}


def decode_errors(path):
    r = subprocess.run(
        ["ffmpeg", "-v", "error", "-i", str(path), "-f", "null", "-"],
        capture_output=True, text=True,
    )
    return r.stderr.strip()


def media_summary(info):
    out = {}
    for stream in info.get("streams", []):
        out[stream.get("codec_type", "?")] = {
            "codec": stream.get("codec_name"),
            "frames": int(stream.get("nb_read_frames") or 0),
            "w": stream.get("width"),
            "h": stream.get("height"),
        }
    return out


class Bot:
    def __init__(self, tag, env=None):
        self.ingest = free_port()
        self.http = free_port()
        self.data = OUT / f"data-{tag}-{self.http}"
        self.data.mkdir(parents=True, exist_ok=True)
        penv = os.environ.copy()
        penv.pop("STREAMBOT_DEST", None)
        penv.pop("STREAMBOT_TLS_CA", None)
        if env:
            penv.update(env)
        self.proc = Proc(
            [
                str(BIN),
                "--listen", f"127.0.0.1:{self.ingest}",
                "--http", f"127.0.0.1:{self.http}",
                "--data-dir", str(self.data),
            ],
            OUT / f"bot-{tag}.log",
            env=penv,
            stamp=True,
        )
        self.base = f"http://127.0.0.1:{self.http}"
        self._wait_up()

    def _wait_up(self):
        end = now() + 8
        last = None
        while now() < end:
            if not self.proc.alive():
                raise RuntimeError(f"bot exited\n{self.proc.log_path.read_text()[-1000:]}")
            try:
                with urllib.request.urlopen(self.base + "/api/status", timeout=1) as r:
                    if r.status == 200:
                        return
            except Exception as exc:
                last = exc
            time.sleep(0.05)
        raise TimeoutError(f"dashboard did not answer: {last}")

    def status(self):
        with urllib.request.urlopen(self.base + "/api/status", timeout=2) as r:
            return json.load(r)

    def add(self, name, url, key):
        body = json.dumps({"name": name, "url": url, "key": key}).encode()
        req = urllib.request.Request(
            self.base + "/api/destinations",
            data=body,
            headers={"content-type": "application/json"},
        )
        with urllib.request.urlopen(req, timeout=3) as r:
            return json.load(r)

    def remove(self, ident):
        req = urllib.request.Request(
            self.base + f"/api/destinations/{ident}", method="DELETE"
        )
        try:
            with urllib.request.urlopen(req, timeout=3) as r:
                return r.status
        except urllib.error.HTTPError as exc:
            return exc.code

    def latency(self):
        t0 = time.perf_counter()
        try:
            with urllib.request.urlopen(self.base + "/api/status", timeout=3) as r:
                raw = r.read()
                code = r.status
        except Exception as exc:
            return time.perf_counter() - t0, str(exc), 0
        return time.perf_counter() - t0, code, len(raw)

    def stop(self):
        self.proc.kill()


def dest_state(status, name):
    for dest in status.get("destinations", []):
        if dest.get("name") == name:
            return dest
    return None


def wait_live(bot, name, timeout=15):
    end = now() + timeout
    last = None
    while now() < end:
        last = bot.status()
        row = dest_state(last, name)
        if row and row.get("state") == "live" and (row.get("bitrate") or 0) > 0:
            return last
        time.sleep(0.1)
    raise TimeoutError(json.dumps(last)[:800])


def start_sink(port, key, path, timeout=60):
    proc = Proc(sink_cmd(port, key, path, timeout), str(path) + ".log")
    try:
        wait_listen(port, 5)
    except Exception:
        if not proc.alive():
            raise RuntimeError(Path(str(path) + ".log").read_text()[-800:])
        raise
    if not proc.alive():
        raise RuntimeError(Path(str(path) + ".log").read_text()[-800:])
    return proc


def log_between(path, t0, t1, needle):
    rows = []
    if not Path(path).exists():
        return rows
    for line in Path(path).read_text(errors="replace").splitlines():
        parts = line.split(" ", 1)
        if len(parts) != 2:
            continue
        try:
            ts = float(parts[0])
        except ValueError:
            continue
        if t0 <= ts <= t1 and needle in parts[1]:
            rows.append((ts, parts[1].strip()))
    return rows


def make_ca(directory):
    directory.mkdir(parents=True, exist_ok=True)
    ext = directory / "leaf.ext"
    ext.write_text(
        "subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\n"
        "extendedKeyUsage=serverAuth\nkeyUsage=digitalSignature,keyEncipherment\n"
    )
    subprocess.check_call(
        [
            "openssl", "req", "-x509", "-newkey", "rsa:2048",
            "-keyout", str(directory / "ca.key"), "-out", str(directory / "ca.pem"),
            "-days", "1", "-nodes", "-subj", "/CN=streambot-perf-ca",
            "-addext", "basicConstraints=critical,CA:TRUE",
        ],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    subprocess.check_call(
        [
            "openssl", "req", "-newkey", "rsa:2048",
            "-keyout", str(directory / "leaf.key"), "-out", str(directory / "leaf.csr"),
            "-nodes", "-subj", "/CN=127.0.0.1",
        ],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    subprocess.check_call(
        [
            "openssl", "x509", "-req", "-in", str(directory / "leaf.csr"),
            "-CA", str(directory / "ca.pem"), "-CAkey", str(directory / "ca.key"),
            "-CAcreateserial", "-out", str(directory / "leaf.pem"),
            "-days", "1", "-extfile", str(ext),
        ],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )


class TlsProxy:
    def __init__(self, listen_port, sink_port, cert, key, log_path):
        self.listen_port = listen_port
        self.sink_port = sink_port
        self.cert = cert
        self.key = key
        self.log_path = Path(log_path)
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()
        wait_listen(listen_port, 5)

    def _run(self):
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.minimum_version = ssl.TLSVersion.TLSv1_2
        ctx.load_cert_chain(self.cert, self.key)
        srv = socket.socket()
        srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        srv.bind(("127.0.0.1", self.listen_port))
        srv.listen(16)
        srv.settimeout(0.3)
        self.srv = srv
        with self.log_path.open("a") as logf:
            logf.write(f"{now():.6f} ready\n")
            logf.flush()
            while not self.stop.is_set():
                try:
                    client, _ = srv.accept()
                except socket.timeout:
                    continue
                except OSError:
                    break
                threading.Thread(target=self._handle, args=(ctx, client, logf), daemon=True).start()
        srv.close()

    def _handle(self, ctx, client, logf):
        t0 = time.perf_counter()
        try:
            tls = ctx.wrap_socket(client, server_side=True)
        except Exception as exc:
            logf.write(f"{now():.6f} handshake_fail {time.perf_counter()-t0:.6f} {exc}\n")
            logf.flush()
            client.close()
            return
        dt = time.perf_counter() - t0
        reused = int(bool(tls.session_reused))
        logf.write(f"{now():.6f} handshake {dt:.6f} reused={reused}\n")
        logf.flush()
        try:
            plain = socket.create_connection(("127.0.0.1", self.sink_port), timeout=2)
            plain.settimeout(None)
            tls.settimeout(None)
        except Exception as exc:
            try:
                logf.write(f"{now():.6f} upstream_fail {exc}\n")
                logf.flush()
            except ValueError:
                pass
            tls.close()
            return
        stop = threading.Event()

        def pipe(src, dst):
            try:
                while not stop.is_set():
                    data = src.recv(65536)
                    if not data:
                        break
                    dst.sendall(data)
            except Exception:
                pass
            stop.set()
            try:
                dst.shutdown(socket.SHUT_WR)
            except Exception:
                pass

        a = threading.Thread(target=pipe, args=(tls, plain), daemon=True)
        b = threading.Thread(target=pipe, args=(plain, tls), daemon=True)
        a.start()
        b.start()
        a.join()
        b.join()
        tls.close()
        plain.close()

    def close(self):
        self.stop.set()
        srv = getattr(self, "srv", None)
        if srv is not None:
            try:
                srv.close()
            except OSError:
                pass
        self.thread.join(timeout=2)


def gaps_of(frames, t0, t1):
    pics = [f for f in frames if f["picture"] and t0 <= f["wall"] <= t1]
    max_gap = 0.0
    max_dts = 0.0
    back = 0
    for a, b in zip(pics, pics[1:]):
        max_gap = max(max_gap, b["wall"] - a["wall"])
        if b["dts"] + 5 < a["dts"]:
            back += 1
        elif b["dts"] >= a["dts"]:
            max_dts = max(max_dts, (b["dts"] - a["dts"]) / 1000)
    return {
        "frames": len(pics),
        "max_wall_gap_s": round(max_gap, 4),
        "max_dts_gap_s": round(max_dts, 4),
        "dts_backwards": back,
    }


def backoff_schedule(lines):
    """Sleeps inferred from a backoff log line to the next connecting line."""
    sleeps = []
    pending = None
    for ts, text in lines:
        if " backoff attempt=" in text:
            attempt = int(text.split("attempt=", 1)[1].split()[0])
            err = text.split("error=", 1)[1] if "error=" in text else ""
            pending = (ts, attempt, err)
        elif " connecting" in text and pending:
            sleeps.append(
                {
                    "attempt": pending[1],
                    "sleep_s": round(ts - pending[0], 4),
                    "error": pending[2][:180],
                }
            )
            pending = None
    return sleeps


def verify_snapshot(watch, dest):
    n = watch.snapshot(dest)
    info = ffprobe(dest)
    first = first_pict(dest)
    decoded = decode_errors(dest)
    return {
        "bytes": n,
        "media": media_summary(info),
        "first": first,
        "decode_errors": decoded,
    }


def gop_seconds(frames):
    keys = [f["dts"] for f in frames if f["key"]]
    diffs = [(b - a) / 1000 for a, b in zip(keys, keys[1:]) if b > a]
    if not diffs:
        return None
    return round(statistics.median(diffs), 3)


def phase_reconnect(proto):
    tag = f"reconnect-{proto}"
    work = OUT / tag
    if work.exists():
        shutil.rmtree(work)
    work.mkdir()
    env = {}
    proxy = None
    ca = None
    if proto == "rtmps":
        ca = work / "tls"
        make_ca(ca)
        env["STREAMBOT_TLS_CA"] = str(ca / "ca.pem")
    bot = Bot(tag, env)
    control_port = free_port()
    victim_port = free_port()
    tls_port = free_port() if proto == "rtmps" else None
    key_c = "perf-control-key"
    key_v = "perf-victim-key"
    control_path = work / "control.flv"
    control = start_sink(control_port, key_c, control_path, timeout=600)
    watch_c = FlvWatch(control_path)
    victim = None
    watch_v = None
    pub = None
    fd0 = fd_count(bot.proc.p.pid)
    try:
        if proto == "rtmp":
            victim = start_sink(victim_port, key_v, work / "victim-0.flv", timeout=30)
            watch_v = FlvWatch(work / "victim-0.flv")
            bot.add("control", f"rtmp://127.0.0.1:{control_port}/live", key_c)
            bot.add("victim", f"rtmp://127.0.0.1:{victim_port}/live", key_v)
        else:
            victim = start_sink(victim_port, key_v, work / "victim-0.flv", timeout=30)
            watch_v = FlvWatch(work / "victim-0.flv")
            proxy = TlsProxy(tls_port, victim_port, ca / "leaf.pem", ca / "leaf.key", work / "proxy.log")
            bot.add("control", f"rtmp://127.0.0.1:{control_port}/live", key_c)
            bot.add("victim", f"rtmps://127.0.0.1:{tls_port}/live", key_v)
        pub = Proc(
            publisher_cmd(f"rtmp://127.0.0.1:{bot.ingest}/live/live", "640x360", "800k", 30),
            work / "pub.log",
        )
        wait_live(bot, "control", 20)
        wait_live(bot, "victim", 20)
        time.sleep(2.5)
        gop = gop_seconds(watch_c.copy_frames())
        rec({"phase": tag, "event": "ready", "gop_s": gop, "ingest": bot.ingest, "http": bot.http})
        for down in DOWNS:
            for i in range(RUNS):
                row = wait_live(bot, "victim", 20)
                if row is None:
                    raise TimeoutError("victim not live before kill")
                t_kill = now()
                if proto == "rtmps":
                    proxy.close()
                    proxy = None
                victim.kill()
                watch_v.close()
                wait_quiet(victim_port, 3)
                if tls_port:
                    wait_quiet(tls_port, 3)
                target = t_kill + down
                lead = 0.15 if proto == "rtmps" else 0.12
                while now() < target - lead:
                    time.sleep(0.02)
                vpath = work / f"victim-{down}-{i}.flv"
                victim = start_sink(victim_port, key_v, vpath, timeout=30)
                if proto == "rtmps":
                    proxy = TlsProxy(
                        tls_port, victim_port, ca / "leaf.pem", ca / "leaf.key", work / "proxy.log"
                    )
                    t_up = now()
                else:
                    t_up = now()
                watch_v = FlvWatch(vpath)
                end = now() + 20
                first = None
                while now() < end:
                    frames = watch_v.copy_frames()
                    keys = [f for f in frames if f["key"]]
                    if keys:
                        first = keys[0]
                        break
                    time.sleep(0.02)
                if first is None:
                    tail = (work / "proxy.log").read_text()[-400:] if proto == "rtmps" else ""
                    blog = log_between(bot.proc.log_path, t_kill, now(), "victim")
                    rec({
                        "phase": tag, "event": "fail", "down_s": down, "run": i,
                        "error": "no keyframe", "log": [x[1] for x in blog[-8:]], "proxy": tail,
                    })
                    continue
                # Let a few more pictures land so ffprobe has a decodable run.
                settle = now() + 0.8
                while now() < settle:
                    time.sleep(0.05)
                t_frame = first["wall"]
                lines = log_between(bot.proc.log_path, t_kill - 0.05, t_frame + 0.5, "destination victim")
                schedule = backoff_schedule(lines)
                live_at = [ts for ts, text in lines if " live bitrate=" in text and ts >= t_up - 0.05]
                recover_log = round(live_at[0] - t_up, 4) if live_at else None
                control_frames = watch_c.copy_frames()
                unaffected = gaps_of(control_frames, t_kill, t_frame)
                try:
                    proof = verify_snapshot(watch_v, work / f"snap-{down}-{i}.flv")
                except Exception as exc:
                    proof = {"error": str(exc)}
                hs = []
                if proto == "rtmps":
                    for ts, text in [
                        (float(line.split()[0]), line)
                        for line in (work / "proxy.log").read_text().splitlines()
                        if "handshake " in line
                    ]:
                        if t_up - 0.1 <= ts <= t_frame + 0.5:
                            parts = text.split()
                            hs.append({"s": float(parts[2]), "reused": parts[3]})
                rec({
                    "phase": tag,
                    "event": "sample",
                    "down_s": down,
                    "run": i,
                    "down_actual_s": round(t_up - t_kill, 4),
                    "recover_s": round(t_frame - t_up, 4),
                    "recover_log_s": recover_log,
                    "first_dts_ms": first["dts"],
                    "first_is_key": True,
                    "schedule": schedule,
                    "control": unaffected,
                    "proof": proof,
                    "handshake": hs,
                    "bot_cpu_ticks": cpu_ticks(bot.proc.p.pid),
                })
        fd1 = fd_count(bot.proc.p.pid)
        rec({"phase": tag, "event": "fds", "before": fd0, "after": fd1, "gop_s": gop})
    finally:
        if pub:
            pub.kill()
        if watch_v:
            watch_v.close()
        if victim:
            victim.kill()
        if proxy:
            proxy.close()
        watch_c.close()
        control.kill(signal.SIGINT)
        bot.stop()


def dts_stats(frames):
    pics = [f for f in frames if f["picture"]]
    if not pics:
        return {"frames": 0}
    back = sum(1 for a, b in zip(pics, pics[1:]) if b["dts"] + 5 < a["dts"])
    return {
        "frames": len(pics),
        "first_dts_ms": pics[0]["dts"],
        "last_dts_ms": pics[-1]["dts"],
        "backwards": back,
        "keys": sum(1 for f in pics if f["key"]),
    }


def phase_ingest():
    tag = "ingest-ffmpeg"
    work = OUT / tag
    if work.exists():
        shutil.rmtree(work)
    work.mkdir()
    bot = Bot(tag)
    ports = [free_port(), free_port()]
    keys = ["perf-a-key", "perf-b-key"]
    sinks = []
    watches = []
    pub = None

    def open_pair(gen):
        opened_s = []
        opened_w = []
        for n, (port, key) in enumerate(zip(ports, keys)):
            if port_listening(port):
                wait_quiet(port, 3)
            path = work / f"s{n}-{gen}.flv"
            opened_s.append(start_sink(port, key, path, timeout=60))
            opened_w.append(FlvWatch(path))
        return opened_s, opened_w

    try:
        for n, (port, key) in enumerate(zip(ports, keys)):
            bot.add(f"d{n}", f"rtmp://127.0.0.1:{port}/live", key)
        sinks, watches = open_pair(0)
        for i in range(RUNS):
            if not sinks:
                sinks, watches = open_pair(i)
            pub = Proc(
                publisher_cmd(
                    f"rtmp://127.0.0.1:{bot.ingest}/live/live", "640x360", "800k", 30, seconds=None
                ),
                work / f"pub-{i}.log",
            )
            t_pub = now()
            wait_live(bot, "d0", 15)
            wait_live(bot, "d1", 15)
            time.sleep(2.0)
            before = [dts_stats(w.copy_frames()) for w in watches]
            st_before = bot.status()
            t_kill = now()
            pub.kill()
            # Destinations drop because the fanout is dropped with the ingest.
            end = now() + 8
            sink_exit = [None, None]
            while now() < end and (sink_exit[0] is None or sink_exit[1] is None):
                for n, sink in enumerate(sinks):
                    if sink_exit[n] is None and not sink.alive():
                        sink_exit[n] = now()
                time.sleep(0.02)
            st_mid = bot.status()
            for w in watches:
                w.close()
            for sink in sinks:
                sink.kill()
            # New sinks must be listening before the new publisher, or the
            # first retry hits connection refused and pays a backoff.
            sinks, watches = open_pair(i + 1)
            t_sinks = now()
            pub = Proc(
                publisher_cmd(
                    f"rtmp://127.0.0.1:{bot.ingest}/live/live", "640x360", "800k", 30
                ),
                work / f"pub-{i}-b.log",
            )
            t_restart = now()
            resumes = []
            proofs = []
            ok = True
            for n, watch in enumerate(watches):
                end = now() + 15
                first = None
                while now() < end:
                    keys_f = [f for f in watch.copy_frames() if f["key"]]
                    if keys_f:
                        first = keys_f[0]
                        break
                    time.sleep(0.02)
                if first is None:
                    ok = False
                    resumes.append(None)
                    proofs.append({"error": "no keyframe"})
                    continue
                time.sleep(0.6)
                resumes.append(round(first["wall"] - t_restart, 4))
                proofs.append(verify_snapshot(watch, work / f"snap-{i}-{n}.flv"))
            after = [dts_stats(w.copy_frames()) for w in watches]
            st_after = bot.status()
            jumps = []
            for b, a in zip(before, after):
                if b.get("frames") and a.get("frames"):
                    jumps.append(a["first_dts_ms"] - b["last_dts_ms"])
            dash = []
            for _ in range(3):
                dt, code, _ = bot.latency()
                dash.append(round(dt, 4))
            rec({
                "phase": tag,
                "event": "sample",
                "run": i,
                "ok": ok,
                "kill_to_sink_exit_s": [
                    None if t is None else round(t - t_kill, 4) for t in sink_exit
                ],
                "resume_s": resumes,
                "status_before": _brief(st_before),
                "status_mid": _brief(st_mid),
                "status_after": _brief(st_after),
                "before": before,
                "after": after,
                "dts_jump_ms": jumps,
                "proof": proofs,
                "dash_s": dash,
                "restart_overhead_s": round(t_restart - t_sinks, 4),
                "pub_start_s": round(t_pub, 3),
            })
            pub.kill()
            pub = None
            # Drop the session so the next run starts clean.
            time.sleep(0.4)
            for w in watches:
                w.close()
            for sink in sinks:
                sink.kill()
            sinks, watches = [], []
    finally:
        if pub:
            pub.kill()
        for w in watches:
            w.close()
        for sink in sinks:
            sink.kill()
        bot.stop()


def _brief(status):
    return {
        "publishing": status.get("ingest", {}).get("publishing"),
        "source": status.get("ingest", {}).get("source"),
        "dests": [
            {"name": d.get("name"), "state": d.get("state"), "bitrate": d.get("bitrate"),
             "err": d.get("last_error")}
            for d in status.get("destinations", [])
        ],
    }


def phase_browser():
    tag = "ingest-browser"
    work = OUT / tag
    if work.exists():
        shutil.rmtree(work)
    work.mkdir()
    bot = Bot(tag)
    ports = [free_port(), free_port()]
    keys = ["perf-br-a", "perf-br-b"]
    sinks = []
    watches = []
    node = None
    try:
        for i, (port, key) in enumerate(zip(ports, keys)):
            path = work / f"b{i}-0.flv"
            sinks.append(start_sink(port, key, path, timeout=90))
            watches.append(FlvWatch(path))
            bot.add(f"d{i}", f"rtmp://127.0.0.1:{port}/live", key)
        node = subprocess.Popen(
            ["node", str(ROOT / "scripts/perf/browser_rejoin.cjs"), bot.base + "/", CHROME],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            bufsize=1,
        )
        lines = queue.Queue()

        def pump_node():
            for line in node.stdout:
                lines.put(line)

        threading.Thread(target=pump_node, daemon=True).start()

        def read_node(timeout=30):
            end = now() + timeout
            while now() < end:
                try:
                    line = lines.get(timeout=max(0.1, end - now())).strip()
                except queue.Empty:
                    break
                log("browser " + line[:200])
                if line.startswith("PAGE"):
                    continue
                return line
            if node.poll() is not None:
                raise RuntimeError("browser helper exited")
            raise TimeoutError("browser helper silent")

        ready = read_node(40)
        if ready != "READY":
            raise RuntimeError(ready)
        node.stdin.write("START\n")
        node.stdin.flush()
        up = read_node(25)
        if not up.startswith("UP"):
            raise RuntimeError(up)
        wait_live(bot, "d0", 20)
        wait_live(bot, "d1", 20)
        time.sleep(1.5)
        for i in range(RUNS):
            before = [dts_stats(w.copy_frames()) for w in watches]
            node.stdin.write("DROP\n")
            node.stdin.flush()
            t_drop = now()
            down = read_node(15)
            end = now() + 8
            exits = [None, None]
            while now() < end and (exits[0] is None or exits[1] is None):
                for n, sink in enumerate(sinks):
                    if exits[n] is None and not sink.alive():
                        exits[n] = now()
                time.sleep(0.02)
            st_mid = bot.status()
            for w in watches:
                w.close()
            for sink in sinks:
                sink.kill()
            sinks = []
            watches = []
            for n, (port, key) in enumerate(zip(ports, keys)):
                if port_listening(port):
                    wait_quiet(port, 3)
                path = work / f"b{n}-{i+1}.flv"
                sinks.append(start_sink(port, key, path, timeout=30))
                watches.append(FlvWatch(path))
            node.stdin.write("JOIN\n")
            node.stdin.flush()
            t_join = now()
            up2 = read_node(25)
            resumes = []
            proofs = []
            for n, watch in enumerate(watches):
                end = now() + 20
                first = None
                while now() < end:
                    keys_f = [f for f in watch.copy_frames() if f["key"]]
                    if keys_f:
                        first = keys_f[0]
                        break
                    time.sleep(0.02)
                if first is None:
                    resumes.append(None)
                    proofs.append({"error": "no keyframe"})
                    continue
                time.sleep(0.5)
                resumes.append(round(first["wall"] - t_join, 4))
                proofs.append(verify_snapshot(watch, work / f"bsnap-{i}-{n}.flv"))
            after = [dts_stats(w.copy_frames()) for w in watches]
            jumps = []
            for b, a in zip(before, after):
                if b.get("frames") and a.get("frames"):
                    jumps.append(a["first_dts_ms"] - b["last_dts_ms"])
            rec({
                "phase": tag,
                "event": "sample",
                "run": i,
                "drop_line": down,
                "rejoin_line": up2,
                "kill_to_sink_exit_s": [
                    None if t is None else round(t - t_drop, 4) for t in exits
                ],
                "resume_s": resumes,
                "status_mid": _brief(st_mid),
                "before": before,
                "after": after,
                "dts_jump_ms": jumps,
                "proof": proofs,
            })
        node.stdin.write("QUIT\n")
        node.stdin.flush()
    finally:
        if node and node.poll() is None:
            node.kill()
        for w in watches:
            w.close()
        for sink in sinks:
            sink.kill()
        bot.stop()


def phase_handshake():
    """Full handshakes from a fresh process, then resumed handshakes in one process."""
    tag = "tls-handshake"
    work = OUT / tag
    if work.exists():
        shutil.rmtree(work)
    work.mkdir()
    ca = work / "tls"
    make_ca(ca)
    sink_port = free_port()
    tls_port = free_port()
    key = "perf-tls-key"
    path = work / "sink.flv"
    sink = start_sink(sink_port, key, path, timeout=180)
    proxy = TlsProxy(tls_port, sink_port, ca / "leaf.pem", ca / "leaf.key", work / "proxy.log")
    try:
        for i in range(RUNS + 3):
            if not (sink.alive() and port_listening(sink_port)):
                if sink.alive():
                    sink.kill()
                path = work / f"sink-full-{i}.flv"
                sink = start_sink(sink_port, key, path, timeout=60)
            bot = Bot(tag + str(i), {"STREAMBOT_TLS_CA": str(ca / "ca.pem")})
            bot.add("edge", f"rtmps://127.0.0.1:{tls_port}/live", key)
            pub = Proc(
                publisher_cmd(f"rtmp://127.0.0.1:{bot.ingest}/live/live", "320x180", "400k", 15),
                work / f"pub-{i}.log",
            )
            t0 = now()
            try:
                wait_live(bot, "edge", 15)
                ok = True
            except Exception as exc:
                ok = False
                rec({"phase": tag, "event": "fail", "run": i, "error": str(exc)[:300]})
            t1 = now()
            hs = _handshakes_since(work / "proxy.log", t0 - 0.2, t1 + 0.2)
            rec({
                "phase": tag, "event": "full", "run": i, "ok": ok,
                "to_live_s": round(t1 - t0, 4), "handshake": hs,
            })
            pub.kill()
            bot.stop()
            time.sleep(0.2)
        # Resumed: one process, drop the inner sink, bring it back.
        if not (sink.alive() and port_listening(sink_port)):
            if sink.alive():
                sink.kill()
            sink = start_sink(sink_port, key, work / "sink-resume.flv", timeout=60)
        bot = Bot(tag + "-resume", {"STREAMBOT_TLS_CA": str(ca / "ca.pem")})
        bot.add("edge", f"rtmps://127.0.0.1:{tls_port}/live", key)
        pub = Proc(
            publisher_cmd(f"rtmp://127.0.0.1:{bot.ingest}/live/live", "320x180", "400k", 15),
            work / "pub-resume.log",
        )
        wait_live(bot, "edge", 15)
        for i in range(RUNS):
            t_kill = now()
            sink.kill()
            wait_quiet(sink_port, 3)
            time.sleep(1.0)
            path = work / f"sink-{i}.flv"
            t_before = now()
            sink = start_sink(sink_port, key, path, timeout=30)
            watch = FlvWatch(path)
            t_up = now()
            end = now() + 15
            first = None
            while now() < end:
                keys_f = [f for f in watch.copy_frames() if f["key"]]
                if keys_f:
                    first = keys_f[0]
                    break
                time.sleep(0.02)
            hs = _handshakes_since(work / "proxy.log", t_before - 0.1, now())
            rec({
                "phase": tag, "event": "resumed", "run": i,
                "recover_s": None if first is None else round(first["wall"] - t_up, 4),
                "down_actual_s": round(t_up - t_kill, 4),
                "handshake": hs,
            })
            watch.close()
        pub.kill()
        bot.stop()
    finally:
        proxy.close()
        sink.kill()


def _handshakes_since(path, t0, t1):
    rows = []
    for line in Path(path).read_text(errors="replace").splitlines():
        parts = line.split()
        if len(parts) < 3 or parts[1] != "handshake":
            continue
        try:
            ts = float(parts[0])
        except ValueError:
            continue
        if t0 <= ts <= t1:
            rows.append({"s": float(parts[2]), "reused": parts[3] if len(parts) > 3 else ""})
    return rows


def phase_unhappy():
    tag = "unhappy"
    work = OUT / tag
    if work.exists():
        shutil.rmtree(work)
    work.mkdir()
    bot = Bot(tag)
    port = free_port()
    key = "perf-good-key"
    path = work / "good.flv"
    sink = start_sink(port, key, path, timeout=300)
    watch = FlvWatch(path)
    reject_port = free_port()
    stop_reject = threading.Event()
    reject_log = work / "reject.log"
    reject_thread = threading.Thread(
        target=_reject_server, args=(reject_port, "wrong-key-7f3a", reject_log, stop_reject), daemon=True
    )
    reject_thread.start()
    wait_listen(reject_port, 3)
    pub = Proc(
        publisher_cmd(f"rtmp://127.0.0.1:{bot.ingest}/live/live", "640x360", "800k", 30),
        work / "pub.log",
    )
    try:
        bot.add("good", f"rtmp://127.0.0.1:{port}/live", key)
        wait_live(bot, "good", 15)
        time.sleep(1.0)
        base = []
        for _ in range(10):
            dt, code, _ = bot.latency()
            base.append(dt)
            time.sleep(0.05)
        rec({"phase": tag, "event": "dash_baseline", "median_s": round(statistics.median(base), 4),
             "max_s": round(max(base), 4)})
        cases = [
            ("blackhole", "rtmp://192.0.2.1:1935/live", "blackhole-key", 15),
            ("dns", "rtmp://streambot-missing.invalid:1935/live", "dns-key", 5),
            ("wrongkey", f"rtmp://127.0.0.1:{reject_port}/live", "wrong-key-7f3a", 5),
        ]
        for name, url, dkey, limit in cases:
            for i in range(RUNS):
                t0 = now()
                added = bot.add(name, url, dkey)
                lats = []
                end = now() + limit
                seen = None
                while now() < end:
                    dt, code, _ = bot.latency()
                    lats.append(dt)
                    st = bot.status()
                    row = dest_state(st, name)
                    good = dest_state(st, "good")
                    if row and row.get("state") == "backoff":
                        seen = row
                        break
                    if good and good.get("state") != "live":
                        seen = {"error": "good dest left live", "good": good, "bad": row}
                        break
                    time.sleep(0.1)
                t1 = now()
                window = gaps_of(watch.copy_frames(), t0, t1)
                good = dest_state(bot.status(), "good")
                bot.remove(added["id"])
                # Wait until the bad row is gone so the next add is a fresh task.
                end = now() + 3
                while now() < end:
                    if dest_state(bot.status(), name) is None:
                        break
                    time.sleep(0.05)
                rec({
                    "phase": tag,
                    "event": "sample",
                    "case": name,
                    "run": i,
                    "to_backoff_s": None if not seen or "error" in (seen or {}) else round(t1 - t0, 4),
                    "error": None if not seen else seen.get("last_error") or seen.get("error"),
                    "state": None if not seen else seen.get("state"),
                    "good_state": None if not good else good.get("state"),
                    "good_bitrate": None if not good else good.get("bitrate"),
                    "dash_median_s": round(statistics.median(lats), 4) if lats else None,
                    "dash_max_s": round(max(lats), 4) if lats else None,
                    "dash_samples": len(lats),
                    "control": window,
                })
    finally:
        stop_reject.set()
        pub.kill()
        watch.close()
        sink.kill()
        bot.stop()


def _amf_str(text):
    raw = text.encode()
    return b"\x02" + struct.pack(">H", len(raw)) + raw


def _amf_num(value):
    return b"\x00" + struct.pack(">d", value)


def _amf_obj(items):
    out = b"\x03"
    for key, value in items:
        out += struct.pack(">H", len(key)) + key.encode() + value
    return out + b"\x00\x00\x09"


def _rtmp_msg(csid, mtype, body, msid=0):
    return (
        bytes([csid])
        + b"\x00\x00\x00"
        + len(body).to_bytes(3, "big")
        + bytes([mtype])
        + msid.to_bytes(4, "little")
        + body
    )


def _reject_server(port, bad_key, log_path, stop):
    """Accept connect, then close once the publish name is the wrong key."""
    srv = socket.socket()
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", port))
    srv.listen(16)
    srv.settimeout(0.3)
    needle = bad_key.encode()
    connect_result = _amf_str("_result") + _amf_num(1) + _amf_obj([
        ("fmsVer", _amf_str("FMS/3,0,1,123")),
        ("capabilities", _amf_num(31)),
    ]) + _amf_obj([
        ("level", _amf_str("status")),
        ("code", _amf_str("NetConnection.Connect.Success")),
        ("description", _amf_str("OK")),
        ("objectEncoding", _amf_num(0)),
    ])
    create_result = _amf_str("_result") + _amf_num(2) + b"\x05" + _amf_num(1)
    with open(log_path, "w") as logf:
        logf.write("ready\n")
        logf.flush()
        while not stop.is_set():
            try:
                conn, _ = srv.accept()
            except socket.timeout:
                continue
            t0 = now()
            try:
                c0 = _recvn(conn, 1)
                c1 = _recvn(conn, 1536)
                if c0 != b"\x03":
                    conn.close()
                    continue
                conn.sendall(b"\x03" + b"\x00" * 8 + os.urandom(1528) + c1)
                _recvn(conn, 1536)
                data = b""
                conn.settimeout(2)
                sent_connect = False
                sent_create = False
                while needle not in data and len(data) < 65536:
                    chunk = conn.recv(4096)
                    if not chunk:
                        break
                    data += chunk
                    if not sent_connect and b"connect" in data:
                        conn.sendall(
                            _rtmp_msg(2, 1, (4096).to_bytes(4, "big"))
                            + _rtmp_msg(2, 5, (2_500_000).to_bytes(4, "big"))
                            + _rtmp_msg(2, 6, (2_500_000).to_bytes(4, "big") + b"\x02")
                            + _rtmp_msg(3, 0x14, connect_result)
                        )
                        sent_connect = True
                    if sent_connect and not sent_create and b"createStream" in data:
                        conn.sendall(_rtmp_msg(3, 0x14, create_result))
                        sent_create = True
                conn.close()
                logf.write(
                    f"{now():.6f} closed seen={needle in data} bytes={len(data)} dt={now()-t0:.4f}\n"
                )
                logf.flush()
            except Exception as exc:
                logf.write(f"{now():.6f} err {exc}\n")
                logf.flush()
                try:
                    conn.close()
                except Exception:
                    pass
    srv.close()


def _recvn(conn, n):
    buf = b""
    while len(buf) < n:
        chunk = conn.recv(n - len(buf))
        if not chunk:
            raise EOFError("short handshake")
        buf += chunk
    return buf


def slope(xs, ys):
    n = len(xs)
    if n < 2:
        return 0.0
    mx = sum(xs) / n
    my = sum(ys) / n
    num = sum((x - mx) * (y - my) for x, y in zip(xs, ys))
    den = sum((x - mx) ** 2 for x in xs)
    return num / den if den else 0.0


def phase_soak():
    tag = "soak"
    work = OUT / tag
    work.mkdir(parents=True, exist_ok=True)
    bot = Bot(tag)
    ports = [free_port() for _ in range(3)]
    keys = ["perf-soak-a", "perf-soak-b", "perf-soak-c"]
    sinks = []
    paths = []
    pub = None
    try:
        for i, (port, key) in enumerate(zip(ports, keys)):
            path = work / f"soak{i}.flv"
            paths.append(path)
            sinks.append(start_sink(port, key, path, timeout=120))
            bot.add(f"s{i}", f"rtmp://127.0.0.1:{port}/live", key)
        pub = Proc(
            publisher_cmd(
                f"rtmp://127.0.0.1:{bot.ingest}/live/live",
                "1920x1080", "6000k", 60, seconds=SOAK_SECONDS + 60, audio="128k",
                x264="nal-hrd=cbr:filler=1",
            ),
            work / "pub.log",
        )
        for i in range(3):
            wait_live(bot, f"s{i}", 25)
        log(f"soak live for {SOAK_SECONDS}s")
        clk = os.sysconf(os.sysconf_names["SC_CLK_TCK"])
        t0 = now()
        prev_ticks = cpu_ticks(bot.proc.p.pid)
        prev_t = t0
        samples = []
        next_sample = t0
        while now() - t0 < SOAK_SECONDS:
            if now() >= next_sample:
                pid = bot.proc.p.pid
                ticks = cpu_ticks(pid)
                t = now()
                cpu = (ticks - prev_ticks) / clk / max(t - prev_t, 1e-3)
                sizes = []
                for path in paths:
                    try:
                        sizes.append(path.stat().st_size)
                    except OSError:
                        sizes.append(0)
                row = {
                    "elapsed_s": round(t - t0, 1),
                    "rss_kb": rss_kb(pid),
                    "fds": fd_count(pid),
                    "threads": nthreads(pid),
                    "cpu_cores": round(cpu, 4),
                    "sink_bytes": sizes,
                    "publishing": bot.status().get("ingest", {}).get("publishing"),
                }
                samples.append(row)
                if len(samples) % 6 == 1:
                    rec({"phase": tag, "event": "sample", **row})
                else:
                    with (work / "samples.jsonl").open("a") as f:
                        f.write(json.dumps(row) + "\n")
                prev_ticks = ticks
                prev_t = t
                next_sample += 10
                if len(samples) == 3:
                    grew = sizes[0]
                    if grew < 200_000:
                        raise RuntimeError(f"sink not growing: {sizes}")
            if not pub.alive() or not bot.proc.alive():
                raise RuntimeError("publisher or bot died during soak")
            time.sleep(0.2)
        # Final ffprobe on a byte-limited copy would be huge. Probe the header
        # and a short decode of the start, plus the byte slope.
        proof = []
        for path in paths:
            # Copy the first 8 MiB, which is a few seconds at 6 Mbps, and probe that.
            blob = path.read_bytes()[: 8 * 1024 * 1024]
            snap = path.with_suffix(".head.flv")
            # Trim to a complete file is unnecessary for ffprobe of the start.
            snap.write_bytes(blob)
            info = ffprobe(snap)
            proof.append({"bytes": path.stat().st_size, "media": media_summary(info),
                          "decode_errors": decode_errors(snap)[:300]})
        xs = [s["elapsed_s"] for s in samples]
        rss = [s["rss_kb"] for s in samples]
        fds = [s["fds"] for s in samples]
        threads = [s["threads"] for s in samples]
        # Slope after 60s, in units per minute.
        cut = [i for i, x in enumerate(xs) if x >= 60]
        def per_min(values):
            if len(cut) < 3:
                return None
            sl = slope([xs[i] for i in cut], [values[i] for i in cut])
            return round(sl * 60, 4)
        rates = []
        if len(samples) >= 3:
            dt = samples[-1]["elapsed_s"] - samples[2]["elapsed_s"]
            for i in range(3):
                db = samples[-1]["sink_bytes"][i] - samples[2]["sink_bytes"][i]
                rates.append(round(db * 8 / max(dt, 1) / 1e6, 3))
        rec({
            "phase": tag,
            "event": "summary",
            "seconds": round(samples[-1]["elapsed_s"], 1) if samples else 0,
            "n": len(samples),
            "rss_kb_first": rss[0] if rss else None,
            "rss_kb_last": rss[-1] if rss else None,
            "rss_kb_min": min(rss) if rss else None,
            "rss_kb_max": max(rss) if rss else None,
            "rss_kb_per_min_after_60s": per_min(rss),
            "fds_first": fds[0] if fds else None,
            "fds_last": fds[-1] if fds else None,
            "fds_per_min_after_60s": per_min(fds),
            "threads_first": threads[0] if threads else None,
            "threads_last": threads[-1] if threads else None,
            "threads_per_min_after_60s": per_min(threads),
            "cpu_cores_median": round(statistics.median(s["cpu_cores"] for s in samples[1:]), 4) if len(samples) > 2 else None,
            "cpu_cores_max": max(s["cpu_cores"] for s in samples[1:]) if len(samples) > 2 else None,
            "sink_mbps": rates,
            "proof": proof,
        })
        (work / "samples.jsonl").write_text("".join(json.dumps(s) + "\n" for s in samples))
    finally:
        if pub:
            pub.kill()
        for sink in sinks:
            sink.kill()
        bot.stop()


def phase_profile():
    tag = "profile"
    work = OUT / tag
    work.mkdir(parents=True, exist_ok=True)
    bot = Bot(tag)
    port = free_port()
    path = work / "p.flv"
    sink = start_sink(port, "perf-profile-key", path, timeout=60)
    pub = None
    try:
        bot.add("p", f"rtmp://127.0.0.1:{port}/live", "perf-profile-key")
        pub = Proc(
            publisher_cmd(
                f"rtmp://127.0.0.1:{bot.ingest}/live/live",
                "1920x1080", "6000k", 60, audio="128k",
            ),
            work / "pub.log",
        )
        wait_live(bot, "p", 20)
        time.sleep(1)
        data = work / "perf.data"
        r = subprocess.run(
            [PERF, "record", "-g", "-F", "99", "-p", str(bot.proc.p.pid), "-o", str(data), "--", "sleep", "12"],
            capture_output=True, text=True,
        )
        (work / "perf-record.err").write_text(r.stderr + r.stdout)
        if r.returncode != 0:
            r = subprocess.run(
                ["sudo", PERF, "record", "-g", "-F", "99", "-p", str(bot.proc.p.pid), "-o", str(data), "--", "sleep", "12"],
                capture_output=True, text=True,
            )
            (work / "perf-record.err").write_text(r.stderr + r.stdout)
        report = subprocess.run(
            [PERF, "report", "-i", str(data), "--stdio", "-n", "--percent-limit", "1", "--no-children"],
            capture_output=True, text=True,
        )
        text = report.stdout or report.stderr
        (work / "perf-report.txt").write_text(text)
        rec({"phase": tag, "event": "report", "rc": r.returncode, "head": "\n".join(text.splitlines()[:40])})
    finally:
        if pub:
            pub.kill()
        sink.kill()
        bot.stop()


def host_info():
    up = Path("/proc/uptime").read_text().split()[0]
    load = Path("/proc/loadavg").read_text().strip()
    sha = subprocess.check_output(["git", "-C", str(ROOT), "rev-parse", "HEAD"], text=True).strip()
    info = {
        "sha": sha,
        "nproc": os.cpu_count(),
        "uptime_s": float(up),
        "load": load,
        "bin": str(BIN),
        "runs": RUNS,
        "downs": DOWNS,
        "soak_s": SOAK_SECONDS,
    }
    (OUT / "host.json").write_text(json.dumps(info, indent=2) + "\n")
    log(json.dumps(info))
    return info


def main():
    if not BIN.exists():
        raise SystemExit(f"missing binary {BIN}")
    cmd = sys.argv[1] if len(sys.argv) > 1 else "reconnect"
    host_info()
    if cmd == "reconnect":
        phase_reconnect("rtmp")
        phase_reconnect("rtmps")
    elif cmd == "rtmp":
        phase_reconnect("rtmp")
    elif cmd == "rtmps":
        phase_reconnect("rtmps")
    elif cmd == "ingest":
        phase_ingest()
    elif cmd == "browser":
        phase_browser()
    elif cmd == "unhappy":
        phase_unhappy()
    elif cmd == "handshake":
        phase_handshake()
    elif cmd == "soak":
        phase_soak()
    elif cmd == "profile":
        phase_profile()
    elif cmd == "summarize":
        pass
    else:
        raise SystemExit(f"unknown {cmd}")
    log("done " + cmd)


if __name__ == "__main__":
    main()
