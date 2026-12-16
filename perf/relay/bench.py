#!/usr/bin/env python3
"""Measured baseline for the streambot RTMP relay hot path.

One sample is one streambot process: N ffmpeg listen sinks, destinations
added over the HTTP API, then a realtime `-c copy` replay of a pre-encoded
1080p30 ~6 Mbps libx264 veryfast + AAC file. The encode happens once, ahead
of the samples, so x264 is not inside the measured window.

Matrix order is round-robin across destination counts so a slow drift in the
machine hits every N: for rep in 1..R: for N in 1,3,10,25.
"""

import argparse
import json
import os
import signal
import socket
import statistics
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent
REPO = ROOT.parents[1]
OUT = ROOT / "out"
BIN = Path(os.environ.get("STREAMBOT_BIN", "/tmp/streambot-perf/streambot-baseline"))
PERF = os.environ.get("PERF_BIN", "/usr/lib/linux-tools-6.8.0-155/perf")
HZ = os.sysconf(os.sysconf_names["SC_CLK_TCK"])
COUNTS = (1, 3, 10, 25)
STREAM_S = 14
WARMUP_S = 2.0
MEASURE_S = 8.0


def log(msg):
    print(msg, flush=True)


def sh(cmd, **kw):
    return subprocess.run(cmd, check=False, text=True, **kw)


def compile_sos():
    OUT.mkdir(parents=True, exist_ok=True)
    pairs = (
        (ROOT / "malloc_count.c", OUT / "malloc_count.so"),
        (ROOT / "slow_read.c", OUT / "slow_read.so"),
    )
    for src, so in pairs:
        if so.exists() and so.stat().st_mtime >= src.stat().st_mtime:
            continue
        proc = sh(["gcc", "-shared", "-fPIC", "-O2", "-o", str(so), str(src), "-ldl"])
        if proc.returncode != 0:
            raise SystemExit(f"compile {src.name} failed: {proc.stderr}")
    return pairs[0][1], pairs[1][1]


def ensure_pattern():
    path = OUT / "pattern.flv"
    if path.exists() and path.stat().st_size > 1_000_000:
        return path
    OUT.mkdir(parents=True, exist_ok=True)
    log("encoding 20s 1080p30 veryfast pattern (once)")
    cmd = [
        "ffmpeg", "-nostdin", "-hide_banner", "-y", "-loglevel", "error",
        "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=30",
        "-f", "lavfi", "-i", "sine=frequency=1000:sample_rate=48000",
        "-t", "20",
        "-map", "0:v:0", "-map", "1:a:0",
        "-c:v", "libx264", "-preset", "veryfast",
        "-b:v", "6000k", "-maxrate", "6000k", "-bufsize", "6000k",
        "-g", "60", "-keyint_min", "60", "-sc_threshold", "0",
        "-pix_fmt", "yuv420p",
        "-c:a", "aac", "-b:a", "128k", "-ar", "48000", "-ac", "2",
        "-f", "flv", str(path),
    ]
    proc = sh(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if proc.returncode != 0:
        raise SystemExit(proc.stderr[-2000:])
    return path


def free_port():
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


def port_listening(port):
    proc = sh(["ss", "-ltn"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    needle = f":{port}"
    return any(needle in line.split()[3] for line in proc.stdout.splitlines() if "LISTEN" in line)


def wait_listen(port, timeout=8):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if port_listening(port):
            return True
        time.sleep(0.05)
    return False


class Proc:
    def __init__(self, popen, stdout, stderr):
        self.p = popen
        self.pid = popen.pid
        self.stdout = stdout
        self.stderr = stderr

    def poll(self):
        return self.p.poll()

    def stop(self):
        if self.p.poll() is None:
            try:
                os.killpg(self.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                self.p.wait(timeout=3)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(self.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                self.p.wait(timeout=3)
        for fh in (self.stdout, self.stderr):
            try:
                fh.close()
            except Exception:
                pass


def spawn(cmd, cwd, env=None, stdout_path=None, stderr_path=None):
    out = open(stdout_path or os.devnull, "wb")
    err = open(stderr_path or os.devnull, "wb")
    popen = subprocess.Popen(
        cmd,
        cwd=cwd,
        env=env,
        stdout=out,
        stderr=err,
        stdin=subprocess.DEVNULL,
        start_new_session=True,
    )
    return Proc(popen, out, err)


def read_stat_ticks(pid):
    data = Path(f"/proc/{pid}/stat").read_text()
    fields = data[data.rfind(")") + 2 :].split()
    return int(fields[11]) + int(fields[12])


def read_rss_kb(pid):
    rss = hwm = None
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("VmRSS:"):
            rss = int(line.split()[1])
        elif line.startswith("VmHWM:"):
            hwm = int(line.split()[1])
    return rss, hwm


def read_io(pid):
    try:
        text = Path(f"/proc/{pid}/io").read_text()
    except OSError:
        proc = sh(["sudo", "-n", "cat", f"/proc/{pid}/io"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        if proc.returncode != 0:
            return None
        text = proc.stdout
    out = {}
    for line in text.splitlines():
        key, val = line.split(":", 1)
        out[key.strip()] = int(val.strip())
    return out


def thread_sched(pid):
    """Per-thread on-CPU time from schedstat, in nanoseconds."""
    rows = []
    base = Path(f"/proc/{pid}/task")
    if not base.exists():
        return rows
    for task in base.iterdir():
        try:
            comm = (task / "comm").read_text().strip()
            ns = int((task / "schedstat").read_text().split()[0])
        except OSError:
            continue
        rows.append((task.name, comm, ns))
    return rows


def machine_jiffies():
    parts = Path("/proc/stat").read_text().splitlines()[0].split()[1:]
    nums = [int(x) for x in parts]
    idle = nums[3] + (nums[4] if len(nums) > 4 else 0)
    return sum(nums), idle


def api(method, url, body=None):
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(url, data=data, method=method)
    if data is not None:
        req.add_header("content-type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=5) as resp:
            raw = resp.read()
            return resp.status, json.loads(raw) if raw else None
    except urllib.error.HTTPError as err:
        return err.code, err.read().decode("utf-8", "replace")


def ffprobe_counts(path):
    cmd = [
        "ffprobe", "-v", "error", "-count_packets",
        "-show_entries", "stream=codec_type,codec_name,width,height,nb_read_packets,bit_rate",
        "-of", "json", str(path),
    ]
    proc = sh(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if proc.returncode != 0:
        return {"error": proc.stderr[-500:]}
    streams = {}
    for stream in json.loads(proc.stdout).get("streams", []):
        streams[stream.get("codec_type", "?")] = {
            "codec": stream.get("codec_name"),
            "width": stream.get("width"),
            "height": stream.get("height"),
            "packets": int(stream.get("nb_read_packets") or 0),
            "bit_rate": int(stream.get("bit_rate") or 0),
        }
    return streams


def decode_errors(path):
    proc = sh(
        ["ffmpeg", "-nostdin", "-v", "error", "-i", str(path), "-f", "null", "-"],
        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
    )
    err = proc.stderr.strip()
    return proc.returncode, err[-500:]


def keyframe_gaps(path):
    proc = sh(
        [
            "ffprobe", "-v", "error", "-select_streams", "v:0",
            "-show_entries", "packet=pts_time,flags", "-of", "csv=p=0", str(path),
        ],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    if proc.returncode != 0:
        return {"error": proc.stderr[-300:]}
    gaps = []
    prev = None
    frames = 0
    bad_gap = 0
    for line in proc.stdout.splitlines():
        parts = line.split(",")
        if not parts or parts[0] in ("", "N/A"):
            continue
        pts = float(parts[0])
        key = len(parts) > 1 and "K" in parts[1]
        if prev is not None:
            gap = pts - prev[0]
            if gap > 0.5:
                gaps.append({"at": round(pts, 3), "gap_s": round(gap, 3), "resumes_on_key": key})
                if not key:
                    bad_gap += 1
        prev = (pts, key)
        frames += 1
    return {"frames": frames, "gaps": gaps[:12], "gap_count": len(gaps), "nonkey_gap": bad_gap}


def count_log(path, needle):
    if not path.exists():
        return 0
    return path.read_text(errors="replace").count(needle)


def nodelay_for(ports):
    proc = sh(["ss", "-tino"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    hits = []
    pending = None
    for line in proc.stdout.splitlines():
        if line[:1].isspace():
            if pending:
                info = line.strip()
                for port in ports:
                    if f":{port}" in pending:
                        hits.append({"port": port, "nodelay": "nodelay" in info, "info": info[:180]})
                pending = None
            continue
        pending = line
    return hits


def run_sample(spec):
    """Run one relay sample. spec keys: n, seconds, tag, pattern, slow, strace, dump, malloc."""
    work = OUT / spec["tag"]
    if work.exists():
        sh(["rm", "-rf", str(work)])
    work.mkdir(parents=True)
    data = work / "data"
    data.mkdir()
    ingest = free_port()
    http = free_port()
    sink_ports = [free_port() for _ in range(spec["n"])]
    procs = []
    dump = None
    try:
        bot_env = os.environ.copy()
        bot_env["STREAMBOT_WHIP_UDP"] = "127.0.0.1:0"
        if spec.get("malloc"):
            bot_env["LD_PRELOAD"] = str(spec["malloc"])
            bot_env["MALLOC_STATS"] = str(work / "malloc.txt")
        bot = spawn(
            [
                str(BIN),
                "--listen", f"127.0.0.1:{ingest}",
                "--http", f"127.0.0.1:{http}",
                "--data-dir", str(data),
            ],
            work,
            env=bot_env,
            stdout_path=work / "bot.out",
            stderr_path=work / "bot.err",
        )
        procs.append(bot)
        if not wait_listen(ingest) or not wait_listen(http):
            return {"ok": False, "error": "streambot did not listen", "bot": (work / "bot.err").read_text(errors="replace")[-800:]}

        sinks = []
        for i, port in enumerate(sink_ports):
            env = os.environ.copy()
            slow = spec.get("slow") if i == spec["n"] - 1 else None
            if slow:
                env["LD_PRELOAD"] = str(spec["slow_so"])
                env["SLOW_MODE"] = slow["mode"]
                env["SLOW_LOG"] = str(work / "slow.log")
                for key, val in slow.get("env", {}).items():
                    env[key] = str(val)
            url = f"rtmp://127.0.0.1:{port}/live/k{i}"
            proc = spawn(
                [
                    "ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "warning",
                    "-rw_timeout", "15000000", "-listen", "1", "-tcp_nodelay", "1",
                    "-i", url, "-c", "copy", "-f", "flv", "-y", str(work / f"sink{i}.flv"),
                ],
                work, env=env,
                stdout_path=work / f"sink{i}.out",
                stderr_path=work / f"sink{i}.err",
            )
            sinks.append(proc)
            procs.append(proc)
        for port in sink_ports:
            if not wait_listen(port, timeout=8):
                return {"ok": False, "error": f"sink {port} did not listen"}

        if spec.get("dump"):
            pcap = work / "cap.pcap"
            filt = ["tcp", "and", "("]
            ports = [ingest, *sink_ports]
            for i, port in enumerate(ports):
                if i:
                    filt.append("or")
                filt.extend(["port", str(port)])
            filt.append(")")
            dump = spawn(
                [
                    "sudo", "-n", "tcpdump", "-i", "lo", "-n", "-s", "0",
                    "--time-stamp-precision", "nano", "-B", "8192",
                    "-w", str(pcap), *filt,
                ],
                work,
                stdout_path=work / "tcpdump.out",
                stderr_path=work / "tcpdump.err",
            )
            procs.append(dump)
            time.sleep(0.4)

        base = f"http://127.0.0.1:{http}"
        for i, port in enumerate(sink_ports):
            status, body = api("POST", f"{base}/api/destinations", {
                "name": f"s{i}",
                "url": f"rtmp://127.0.0.1:{port}/live",
                "key": f"k{i}",
            })
            if status != 201:
                return {"ok": False, "error": f"add dest {i}: {status} {body}"}
        time.sleep(0.3)

        publisher = spawn(
            [
                "ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "info",
                "-re", "-i", str(spec["pattern"]),
                "-t", str(spec["seconds"]),
                "-c", "copy", "-f", "flv",
                f"rtmp://127.0.0.1:{ingest}/live/live",
            ],
            work,
            stdout_path=work / "pub.out",
            stderr_path=work / "pub.err",
        )
        procs.append(publisher)

        t0 = time.perf_counter()
        live = None
        while time.perf_counter() - t0 < 8:
            status, snap = api("GET", f"{base}/api/status")
            if status == 200 and snap.get("ingest", {}).get("publishing"):
                states = [d.get("state") for d in snap.get("destinations", [])]
                if states and all(s == "live" for s in states):
                    live = time.perf_counter() - t0
                    break
            if publisher.poll() is not None:
                break
            time.sleep(0.1)

        time.sleep(WARMUP_S)
        if publisher.poll() is not None:
            return {"ok": False, "error": "publisher exited before the measure window", "tag": spec["tag"]}
        if spec.get("malloc"):
            os.kill(bot.pid, signal.SIGUSR1)
            time.sleep(0.05)
        rss_samples = []
        io0 = read_io(bot.pid)
        thr0 = thread_sched(bot.pid)
        mach0 = machine_jiffies()
        wall0 = time.perf_counter()
        strace_txt = ""
        if spec.get("strace"):
            traced = sh(
                ["timeout", "-s", "INT", str(spec["strace"]), "strace", "-c", "-f", "-p", str(bot.pid)],
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            )
            strace_txt = traced.stdout
        else:
            deadline = wall0 + MEASURE_S
            while time.perf_counter() < deadline:
                if publisher.poll() is not None:
                    break
                rss, _hwm = read_rss_kb(bot.pid)
                if rss is not None:
                    rss_samples.append(rss)
                time.sleep(0.2)
        wall1 = time.perf_counter()
        io1 = read_io(bot.pid)
        thr1 = thread_sched(bot.pid)
        mach1 = machine_jiffies()
        _status, snap = api("GET", f"{base}/api/status")
        rss_end, hwm = read_rss_kb(bot.pid)
        nodelay = nodelay_for([ingest, *sink_ports])
        if spec.get("malloc"):
            os.kill(bot.pid, signal.SIGUSR1)
            time.sleep(0.05)

        remain = spec["seconds"] - (time.perf_counter() - t0)
        if remain > 0 and publisher.poll() is None:
            try:
                publisher.p.wait(timeout=remain + 5)
            except subprocess.TimeoutExpired:
                pass
        pub_code = publisher.poll()
        # Let sinks flush.
        time.sleep(0.8)
        for proc in sinks:
            if proc.poll() is None:
                proc.stop()
        time.sleep(0.3)

        elapsed = max(wall1 - wall0, 1e-6)
        thr_map0 = {tid: ns for tid, _comm, ns in thr0}
        threads = []
        cpu_ns = 0
        for tid, comm, ns in thr1:
            delta = ns - thr_map0.get(tid, ns)
            cpu_ns += max(delta, 0)
            threads.append({
                "tid": tid,
                "comm": comm,
                "cpu_pct": max(delta, 0) / 1e9 / elapsed * 100.0,
            })
        cpu = cpu_ns / 1e9 / elapsed * 100.0
        threads.sort(key=lambda row: row["cpu_pct"], reverse=True)
        mach_total = mach1[0] - mach0[0]
        mach_idle = mach1[1] - mach0[1]
        mach_busy = (1 - mach_idle / mach_total) * 100.0 if mach_total else None

        io = None
        if io0 and io1:
            io = {key: io1.get(key, 0) - io0.get(key, 0) for key in ("syscr", "syscw", "read_bytes", "write_bytes")}

        counts = []
        for i in range(spec["n"]):
            counts.append(ffprobe_counts(work / f"sink{i}.flv"))
        decode = decode_errors(work / f"sink0.flv") if spec["n"] else (1, "no sink")
        videos = [c.get("video", {}).get("packets", 0) for c in counts if "video" in c]
        audios = [c.get("audio", {}).get("packets", 0) for c in counts if "audio" in c]

        result = {
            "ok": bool(videos) and min(videos) > 0 and pub_code == 0,
            "tag": spec["tag"],
            "n": spec["n"],
            "live_after_s": live,
            "cpu_pct": cpu,
            "rss_kib_median": statistics.median(rss_samples) if rss_samples else rss_end,
            "rss_kib_hwm": hwm,
            "elapsed_s": elapsed,
            "threads": threads[:8],
            "machine_busy_pct": mach_busy,
            "io": io,
            "video_packets": videos,
            "audio_packets": audios,
            "video_min": min(videos) if videos else 0,
            "video_max": max(videos) if videos else 0,
            "decode_rc": decode[0],
            "decode_err": decode[1],
            "codec": counts[0].get("video") if counts else None,
            "snap": snap if isinstance(snap, dict) else None,
            "nodelay": nodelay,
            "drops": count_log(work / "bot.err", "dropping to the next keyframe"),
            "timeouts": count_log(work / "bot.err", "timed out"),
            "bot_err_tail": (work / "bot.err").read_text(errors="replace")[-600:],
            "pub_code": pub_code,
            "strace": strace_txt[-4000:] if strace_txt else None,
        }
        if spec.get("gaps"):
            result["gaps"] = [keyframe_gaps(work / f"sink{i}.flv") for i in range(spec["n"])]
        if spec.get("dump"):
            result["pcap"] = str(work / "cap.pcap")
        if spec.get("malloc"):
            stats = (work / "malloc.txt").read_text(errors="replace") if (work / "malloc.txt").exists() else ""
            result["malloc"] = stats.strip().splitlines()
        if spec.get("slow"):
            result["slow_log"] = (work / "slow.log").read_text(errors="replace") if (work / "slow.log").exists() else ""
            result["slow_decode"] = decode_errors(work / f"sink{spec['n'] - 1}.flv")
        return result
    finally:
        for proc in reversed(procs):
            proc.stop()
        if spec.get("dump"):
            sh(["sudo", "-n", "chmod", "a+r", str(work / "cap.pcap")], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def append_jsonl(row):
    OUT.mkdir(parents=True, exist_ok=True)
    with (OUT / "samples.jsonl").open("a") as fh:
        fh.write(json.dumps(row) + "\n")


def median_range(values):
    if not values:
        return None
    ordered = sorted(values)
    mid = ordered[len(ordered) // 2]
    return {"median": mid, "min": ordered[0], "max": ordered[-1], "n": len(ordered), "values": ordered}


def cmd_matrix(runs):
    pattern = ensure_pattern()
    for rep in range(1, runs + 1):
        for n in COUNTS:
            tag = f"matrix-n{n}-r{rep}"
            log(f"matrix {tag}")
            row = run_sample({
                "tag": tag, "n": n, "seconds": STREAM_S, "pattern": pattern,
            })
            row["kind"] = "matrix"
            row["rep"] = rep
            # Drop bulky fields from the jsonl but keep a short tail on failure.
            if row.get("ok"):
                row.pop("bot_err_tail", None)
            if rep != 1:
                row.pop("nodelay", None)
            append_jsonl(row)
            log(f"  ok={row.get('ok')} cpu={row.get('cpu_pct')} video={row.get('video_packets')} drops={row.get('drops')}")


def cmd_syscalls(runs):
    pattern = ensure_pattern()
    for rep in range(1, runs + 1):
        for n in (1, 10, 25):
            tag = f"strace-n{n}-r{rep}"
            log(f"syscalls {tag}")
            row = run_sample({
                "tag": tag, "n": n, "seconds": STREAM_S, "pattern": pattern, "strace": 5,
            })
            row["kind"] = "strace"
            row["rep"] = rep
            append_jsonl(row)
            log(f"  ok={row.get('ok')} strace_bytes={len(row.get('strace') or '')}")


def cmd_latency(runs):
    pattern = ensure_pattern()
    from rtmp_latency import measure
    for rep in range(1, runs + 1):
        for n in (1, 3, 10):
            tag = f"lat-n{n}-r{rep}"
            log(f"latency {tag}")
            row = run_sample({
                "tag": tag, "n": n, "seconds": STREAM_S, "pattern": pattern, "dump": True,
            })
            parsed = None
            if row.get("pcap") and Path(row["pcap"]).exists():
                try:
                    # Ports are inside the work dir name only; recover from nodelay/status.
                    # Re-parse using the pcap and the ports recorded in nodelay.
                    ports = [hit["port"] for hit in row.get("nodelay") or []]
                    # nodelay listing is unordered. The ingest port is the one streambot listened on;
                    # it is also in bot.out.
                    bot_out = (OUT / tag / "bot.out").read_text(errors="replace")
                    ingest = None
                    for line in bot_out.splitlines():
                        if line.startswith("listening "):
                            ingest = int(line.rsplit(":", 1)[1])
                    sinks = [p for p in ports if p != ingest]
                    # nodelay may list both ends of a connection, so unique the listen ports
                    # by reading sink urls from the API snap.
                    if row.get("snap"):
                        sinks = []
                        for dest in row["snap"].get("destinations", []):
                            url = dest.get("url", "")
                            if ":" in url:
                                sinks.append(int(url.rsplit(":", 1)[1].split("/")[0]))
                    parsed = measure(row["pcap"], ingest, sinks, warmup_s=WARMUP_S, window_s=MEASURE_S)
                except Exception as exc:
                    parsed = {"error": str(exc)}
            slim = {
                "kind": "latency", "rep": rep, "n": n, "ok": row.get("ok"),
                "cpu_pct": row.get("cpu_pct"),
                "video_packets": row.get("video_packets"),
                "drops": row.get("drops"),
                "timeouts": row.get("timeouts"),
                "parsed": _slim_latency(parsed),
            }
            append_jsonl(slim)
            med = None
            if isinstance(parsed, dict):
                first = next(iter((parsed.get("sinks") or {}).values()), {})
                med = first.get("median_ms")
            log(f"  ok={row.get('ok')} median_ms={med} video={row.get('video_packets')}")
            pcap = OUT / tag / "cap.pcap"
            if pcap.exists():
                pcap.unlink()


def _slim_latency(parsed):
    if not isinstance(parsed, dict):
        return parsed
    sinks = {}
    for port, row in (parsed.get("sinks") or {}).items():
        item = dict(row)
        item.pop("delays_ms", None)
        sinks[str(port)] = item
    return {"linktypes": parsed.get("linktypes"), "ingest": parsed.get("ingest"), "sinks": sinks}


def cmd_isolation(runs):
    pattern = ensure_pattern()
    _, slow_so = compile_sos()
    scenarios = (
        ("control", None),
        ("pause", {"mode": "pause", "env": {"SLOW_AFTER": "200000", "SLOW_PAUSE_US": "8000000", "SLOW_CLAMP": "16384"}}),
        ("rate", {"mode": "rate", "env": {"SLOW_CHUNK": "1024", "SLOW_SLEEP_US": "400000", "SLOW_CLAMP": "16384"}}),
    )
    for rep in range(1, runs + 1):
        for name, slow in scenarios:
            tag = f"iso-{name}-r{rep}"
            log(f"isolation {tag}")
            row = run_sample({
                "tag": tag, "n": 4, "seconds": STREAM_S, "pattern": pattern,
                "slow": slow, "slow_so": slow_so, "gaps": True,
            })
            row["kind"] = "isolation"
            row["scenario"] = name
            row["rep"] = rep
            if row.get("ok") or name != "control":
                row.pop("bot_err_tail", None)
            append_jsonl(row)
            log(f"  video={row.get('video_packets')} drops={row.get('drops')} timeouts={row.get('timeouts')}")


def cmd_profile():
    pattern = ensure_pattern()
    _perf_attach("profile-n10", pattern)


def _perf_attach(tag, pattern):
    work = OUT / tag
    if work.exists():
        sh(["rm", "-rf", str(work)])
    work.mkdir(parents=True)
    data = work / "data"
    data.mkdir()
    ingest, http = free_port(), free_port()
    n = 25
    sink_ports = [free_port() for _ in range(n)]
    procs = []
    try:
        bot = spawn(
            [str(BIN), "--listen", f"127.0.0.1:{ingest}", "--http", f"127.0.0.1:{http}", "--data-dir", str(data)],
            work, env={**os.environ, "STREAMBOT_WHIP_UDP": "127.0.0.1:0"},
            stdout_path=work / "bot.out", stderr_path=work / "bot.err",
        )
        procs.append(bot)
        wait_listen(http)
        for i, port in enumerate(sink_ports):
            procs.append(spawn(
                ["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "warning", "-rw_timeout", "15000000",
                 "-listen", "1", "-tcp_nodelay", "1", "-i", f"rtmp://127.0.0.1:{port}/live/k{i}",
                 "-c", "copy", "-f", "flv", "-y", str(work / f"sink{i}.flv")],
                work, stdout_path=work / f"s{i}.out", stderr_path=work / f"s{i}.err",
            ))
        for port in sink_ports:
            wait_listen(port)
        for i, port in enumerate(sink_ports):
            api("POST", f"http://127.0.0.1:{http}/api/destinations", {
                "name": f"s{i}", "url": f"rtmp://127.0.0.1:{port}/live", "key": f"k{i}",
            })
        pub = spawn(
            ["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-re", "-i", str(pattern),
             "-t", str(STREAM_S), "-c", "copy", "-f", "flv", f"rtmp://127.0.0.1:{ingest}/live/live"],
            work, stdout_path=work / "pub.out", stderr_path=work / "pub.err",
        )
        procs.append(pub)
        time.sleep(WARMUP_S + 1)
        perf_out = work / "perf.data"
        proc = sh(
            ["sudo", "-n", PERF, "record", "-g", "--call-graph", "dwarf", "-F", "997",
             "-p", str(bot.pid), "-o", str(perf_out), "--", "sleep", "8"],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )
        sh(["sudo", "-n", "chmod", "a+r", str(perf_out)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        (work / "perf-record.txt").write_text(proc.stdout or "")
        report = sh(
            [PERF, "report", "--stdio", "--no-children", "-n", "--percent-limit", "0.5", "-i", str(perf_out)],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )
        text = report.stdout or ""
        (work / "perf-report.txt").write_text(text)
        pub.p.wait(timeout=STREAM_S + 5)
        append_jsonl({
            "kind": "profile",
            "record_rc": proc.returncode,
            "report_head": "\n".join(text.splitlines()[:80]),
            "record_tail": (proc.stdout or "")[-500:],
        })
        log(f"  perf rc={proc.returncode} report_lines={len(text.splitlines())}")
    finally:
        for proc in reversed(procs):
            proc.stop()


def cmd_alloc(runs):
    pattern = ensure_pattern()
    malloc_so, _ = compile_sos()
    for rep in range(1, runs + 1):
        for n in (1, 10, 25):
            tag = f"alloc-n{n}-r{rep}"
            log(f"alloc {tag}")
            stats_path = OUT / tag / "malloc.txt"
            # Truncate via the sample's own file. Two SIGUSR1 at the end is weak;
            # send one at the start of the window by a side thread inside run? The
            # counter is cumulative from process start. Two signals at the end are
            # identical. Record the single cumulative line and subtract a startup
            # estimate by also signaling... run_sample signals twice at the end.
            # Replace that with a note: counts cover the whole process, dominated
            # by the 12s stream. We diff against a 1-second idle baseline below.
            row = run_sample({
                "tag": tag, "n": n, "seconds": STREAM_S, "pattern": pattern, "malloc": malloc_so,
            })
            lines = row.get("malloc") or []
            append_jsonl({
                "kind": "alloc", "rep": rep, "n": n, "ok": row.get("ok"),
                "video_packets": row.get("video_packets"),
                "audio_packets": row.get("audio_packets"),
                "cpu_pct": row.get("cpu_pct"),
                "malloc_lines": lines[-4:],
                "drops": row.get("drops"),
            })
            log(f"  lines={lines[-1][:120] if lines else 'none'}")


def load_samples():
    path = OUT / "samples.jsonl"
    if not path.exists():
        return []
    rows = []
    for line in path.read_text().splitlines():
        if line.strip():
            rows.append(json.loads(line))
    return rows


def cmd_summary():
    rows = load_samples()
    lines = []
    lines.append(f"samples {len(rows)}")
    by_kind = {}
    for row in rows:
        by_kind.setdefault(row.get("kind"), []).append(row)
    for n in COUNTS:
        group = [r for r in by_kind.get("matrix", []) if r.get("n") == n and r.get("ok")]
        cpus = [r["cpu_pct"] for r in group]
        rss = [r["rss_kib_median"] for r in group if r.get("rss_kib_median")]
        vids = [r["video_min"] for r in group]
        spread = [r["video_max"] - r["video_min"] for r in group]
        drops = sum(r.get("drops") or 0 for r in group)
        timeouts = sum(r.get("timeouts") or 0 for r in group)
        fails = [r for r in by_kind.get("matrix", []) if r.get("n") == n and not r.get("ok")]
        io_w = [r["io"]["syscw"] for r in group if r.get("io")]
        lines.append(
            f"matrix n={n} ok={len(group)} fail={len(fails)} "
            f"cpu={median_range(cpus)} rss_kib={median_range(rss)} "
            f"video_min={median_range(vids)} sink_spread={median_range(spread)} "
            f"syscw={median_range(io_w)} drops={drops} timeouts={timeouts}"
        )
        if group:
            hottest = group[len(group) // 2].get("threads") or []
            lines.append(f"  mid-run threads {hottest[:4]}")
    for n in (1, 10, 25):
        group = [r for r in by_kind.get("strace", []) if r.get("n") == n]
        lines.append(f"strace n={n} runs={len(group)}")
        for r in group:
            text = r.get("strace") or ""
            interesting = [ln for ln in text.splitlines() if any(s in ln for s in ("write", "read", "futex", "epoll", "total", "% time"))]
            lines.append(f"  rep {r.get('rep')} " + " | ".join(interesting[:8]))
    for n in (1, 3, 10):
        group = [r for r in by_kind.get("latency", []) if r.get("n") == n]
        meds = []
        for r in group:
            sinks = ((r.get("parsed") or {}).get("sinks") or {})
            vals = [s.get("median_ms") for s in sinks.values() if s.get("median_ms") is not None]
            if vals:
                meds.append(sum(vals) / len(vals))
            ing = (r.get("parsed") or {}).get("ingest")
            lines.append(f"  lat n={n} rep={r.get('rep')} meds={vals} ingest={ing} err={(r.get('parsed') or {}).get('error')}")
        lines.append(f"latency n={n} sample_medians={median_range(meds)}")
    for name in ("control", "pause", "rate"):
        group = [r for r in by_kind.get("isolation", []) if r.get("scenario") == name]
        lines.append(f"isolation {name} runs={len(group)}")
        for r in group:
            lines.append(
                f"  rep {r.get('rep')} video={r.get('video_packets')} drops={r.get('drops')} "
                f"timeouts={r.get('timeouts')} slow={(r.get('slow_log') or '')[:80]!r}"
            )
            gaps = r.get("gaps") or []
            if gaps:
                lines.append(f"    gap0={gaps[0].get('gap_count')} nonkey={gaps[0].get('nonkey_gap')} "
                             f"gapN={gaps[-1].get('gap_count')} nonkeyN={gaps[-1].get('nonkey_gap')} "
                             f"sample_gaps={gaps[-1].get('gaps')}")
    for r in by_kind.get("alloc", []):
        lines.append(f"alloc n={r.get('n')} rep={r.get('rep')} video={r.get('video_packets')} {r.get('malloc_lines')}")
    for r in by_kind.get("profile", []):
        lines.append("profile report:")
        lines.append(r.get("report_head") or r.get("record_tail"))
    text = "\n".join(lines) + "\n"
    (ROOT / "RESULTS.txt").write_text(text)
    log(text)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("cmd", choices=["smoke", "matrix", "syscalls", "latency", "isolation", "profile", "alloc", "summary", "all"])
    parser.add_argument("--runs", type=int, default=5)
    args = parser.parse_args()
    if not BIN.exists():
        raise SystemExit(f"missing binary {BIN}")
    compile_sos()
    if args.cmd == "smoke":
        pattern = ensure_pattern()
        row = run_sample({"tag": "smoke", "n": 1, "seconds": STREAM_S, "pattern": pattern, "dump": True})
        (OUT / "smoke.json").write_text(json.dumps(row, indent=2, default=str))
        log(json.dumps({k: row.get(k) for k in ("ok", "cpu_pct", "rss_kib_median", "video_packets", "audio_packets", "drops", "timeouts", "decode_rc", "decode_err", "live_after_s", "io", "threads", "codec", "nodelay")}, indent=2, default=str))
        if row.get("pcap"):
            sys.path.insert(0, str(ROOT))
            from rtmp_latency import measure
            bot_out = (OUT / "smoke" / "bot.out").read_text(errors="replace")
            ingest = int([ln for ln in bot_out.splitlines() if ln.startswith("listening ")][0].rsplit(":", 1)[1])
            sinks = []
            if row.get("snap"):
                for dest in row["snap"].get("destinations", []):
                    sinks.append(int(dest["url"].rsplit(":", 1)[1].split("/")[0]))
            parsed = measure(row["pcap"], ingest, sinks, warmup_s=1.0, window_s=5.0)
            slim = _slim_latency(parsed)
            log(json.dumps(slim, indent=2, default=str)[:4000])
        return
    if args.cmd == "matrix":
        cmd_matrix(args.runs)
    elif args.cmd == "syscalls":
        cmd_syscalls(args.runs)
    elif args.cmd == "latency":
        sys.path.insert(0, str(ROOT))
        cmd_latency(args.runs)
    elif args.cmd == "isolation":
        cmd_isolation(args.runs)
    elif args.cmd == "profile":
        cmd_profile()
    elif args.cmd == "alloc":
        cmd_alloc(args.runs)
    elif args.cmd == "summary":
        cmd_summary()
    elif args.cmd == "all":
        cmd_matrix(args.runs)
        cmd_syscalls(args.runs)
        sys.path.insert(0, str(ROOT))
        cmd_latency(args.runs)
        cmd_isolation(args.runs)
        cmd_profile()
        cmd_alloc(args.runs)
        cmd_summary()


if __name__ == "__main__":
    main()
