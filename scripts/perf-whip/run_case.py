#!/usr/bin/env python3
"""One WHIP measurement: stock streambot, one local RTMP sink, headless Chromium
publishing a fake-camera Y4M. Prints a JSON object.
"""
import argparse
import json
import os
import shutil
import signal
import socket
import subprocess
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PLAY = ROOT / "target" / "browser-proof-npm"
NODE = "node"
CLK = os.sysconf("SC_CLK_TCK")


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
            lines = Path(name).read_text().splitlines()
        except FileNotFoundError:
            continue
        for line in lines[1:]:
            parts = line.split()
            if len(parts) > 3 and parts[1].upper().endswith(needle) and parts[3] == "0A":
                return True
    return False


def parse_stat(text):
    r = text.rfind(")")
    rest = text[r + 2 :].split()
    return int(rest[11]), int(rest[12])


def thread_cpu(pid):
    out = {}
    task = Path(f"/proc/{pid}/task")
    if not task.is_dir():
        return out
    for tid in task.iterdir():
        try:
            comm = (tid / "comm").read_text().strip()
            ut, st = parse_stat((tid / "stat").read_text())
        except (FileNotFoundError, ProcessLookupError, IndexError, ValueError):
            continue
        out[f"{comm}:{tid.name}"] = ut + st
    return out


def rss_kb(pid):
    rss = hwm = None
    try:
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                rss = int(line.split()[1])
            elif line.startswith("VmHWM:"):
                hwm = int(line.split()[1])
    except (FileNotFoundError, ProcessLookupError):
        pass
    return rss, hwm


def udp_drops(port):
    needle = f":{port:04X}"
    try:
        lines = Path("/proc/net/udp").read_text().splitlines()
    except FileNotFoundError:
        return None
    for line in lines[1:]:
        parts = line.split()
        if len(parts) > 1 and parts[1].upper().endswith(needle):
            try:
                return int(parts[-1])
            except ValueError:
                return None
    return None


def snmp_udp():
    text = Path("/proc/net/snmp").read_text().splitlines()
    for i, line in enumerate(text):
        if line.startswith("Udp:") and i + 1 < len(text) and text[i + 1].startswith("Udp:"):
            keys = line.split()[1:]
            vals = text[i + 1].split()[1:]
            return {k: int(v) for k, v in zip(keys, vals)}
    return {}


class FlvTail(threading.Thread):
    def __init__(self, path):
        super().__init__(daemon=True)
        self.path = Path(path)
        self.stop = threading.Event()
        self.records = []  # wall, ts_ms, size, key

    def run(self):
        buf = b""
        last = 0
        header = False
        while not self.stop.is_set() or (self.path.exists() and self.path.stat().st_size > last):
            if not self.path.exists():
                time.sleep(0.02)
                continue
            sz = self.path.stat().st_size
            if sz < last:
                last = 0
                buf = b""
                header = False
            if sz == last:
                time.sleep(0.002)
                continue
            with self.path.open("rb") as f:
                f.seek(last)
                chunk = f.read(sz - last)
            last = sz
            wall = time.time()
            buf += chunk
            if not header:
                if len(buf) < 13:
                    continue
                data_off = int.from_bytes(buf[5:9], "big")
                if len(buf) < data_off + 4:
                    continue
                buf = buf[data_off + 4 :]
                header = True
            while len(buf) >= 11:
                size = int.from_bytes(buf[1:4], "big")
                total = 11 + size + 4
                if len(buf) < total:
                    break
                if buf[0] == 9 and size >= 5 and buf[12] == 1:
                    ts = int.from_bytes(buf[4:7], "big") | (buf[7] << 24)
                    key = (buf[11] >> 4) == 1
                    self.records.append((wall, ts, size, key))
                buf = buf[total:]
        # one more drain
        return


def start_sink(port, key, path, log):
    url = f"rtmp://127.0.0.1:{port}/live/{key}"
    script = f"""
trap 'kill 0; exit 0' TERM
while true; do
  ffmpeg -nostdin -hide_banner -loglevel warning -listen 1 -tcp_nodelay 1 -fflags +genpts \
    -i "{url}" -c copy -flush_packets 1 -y "{path}" >>"{log}" 2>&1 || true
  size=$(stat -c %s "{path}" 2>/dev/null || echo 0)
  if [ "$size" -gt 4096 ]; then exit 0; fi
  sleep 0.2
done
"""
    proc = subprocess.Popen(["bash", "-c", script], start_new_session=True)
    for _ in range(30):
        if port_listening(port) and proc.poll() is None:
            return proc
        time.sleep(0.1)
    raise SystemExit(f"sink did not listen on {port}: {Path(log).read_text()[-500:]}")


def wait_http(url, pid, err_path):
    import urllib.request
    for _ in range(50):
        try:
            with urllib.request.urlopen(url, timeout=0.5) as r:
                if r.status == 200:
                    return
        except Exception:
            pass
        if pid.poll() is not None:
            raise SystemExit("streambot exited\n" + Path(err_path).read_text()[-2000:])
        time.sleep(0.1)
    raise SystemExit("dashboard did not answer")


def add_dest(http, name, port, key):
    import urllib.request
    body = json.dumps({"name": name, "url": f"rtmp://127.0.0.1:{port}/live", "key": key}).encode()
    req = urllib.request.Request(
        f"{http}/api/destinations",
        data=body,
        headers={"content-type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=2) as r:
        if r.status != 201:
            raise SystemExit(f"add dest {r.status}")


def ffprobe(path):
    proc = subprocess.run(
        [
            "ffprobe", "-v", "error", "-count_frames", "-show_streams", "-of", "json", str(path),
        ],
        capture_output=True, text=True,
    )
    if proc.returncode != 0:
        return {"error": proc.stderr[-500:]}
    data = json.loads(proc.stdout or "{}")
    out = {}
    for stream in data.get("streams", []):
        kind = stream.get("codec_type")
        out[kind] = {
            "codec": stream.get("codec_name"),
            "width": stream.get("width"),
            "height": stream.get("height"),
            "profile": stream.get("profile"),
            "frames": int(stream.get("nb_read_frames") or 0),
            "duration": float(stream.get("duration") or 0),
            "rate": stream.get("avg_frame_rate"),
            "sample_rate": stream.get("sample_rate"),
            "channels": stream.get("channels"),
        }
    return out


def decode_errors(path):
    proc = subprocess.run(
        ["ffmpeg", "-nostdin", "-v", "error", "-i", str(path), "-f", "null", "-"],
        capture_output=True, text=True,
    )
    lines = [ln for ln in (proc.stderr or "").splitlines() if ln.strip()]
    return len(lines), lines[:8]


def grey_and_freeze(path):
    proc = subprocess.run(
        [
            "ffmpeg", "-nostdin", "-v", "error", "-i", str(path), "-an",
            "-fps_mode", "passthrough", "-vf", "scale=16:16,format=gray", "-f", "rawvideo", "-",
        ],
        capture_output=True,
    )
    raw = proc.stdout
    n = 16 * 16
    frames = len(raw) // n if n else 0
    grey = freeze = 0
    prev = None
    for i in range(frames):
        block = raw[i * n : (i + 1) * n]
        if prev is not None and block == prev:
            freeze += 1
        acc = sum(block)
        mean = acc / n
        var = sum((b - mean) ** 2 for b in block) / n
        if var < 8 and 70 <= mean <= 190:
            grey += 1
        prev = block
    return {"frames16": frames, "grey": grey, "freeze": freeze}


def keyframe_stats(records):
    keys = [(w, ts, size) for (w, ts, size, key) in records if key]
    if len(keys) < 2:
        return {"keyframes": len(keys), "intervals_ms": [], "key_bytes_median": None}
    intervals = [keys[i][1] - keys[i - 1][1] for i in range(1, len(keys))]
    sizes = sorted(k[2] for k in keys)
    deltas = [size for (_w, _ts, size, key) in records if not key]
    deltas.sort()
    def med(xs):
        if not xs:
            return None
        return xs[len(xs) // 2]
    return {
        "keyframes": len(keys),
        "interval_ms_median": med(sorted(intervals)),
        "interval_ms_min": min(intervals),
        "interval_ms_max": max(intervals),
        "key_bytes_median": med(sizes),
        "key_bytes_max": sizes[-1],
        "delta_bytes_median": med(deltas),
    }


def barcode_latency(path, records, stamps, width):
    if not stamps or width <= 0:
        return None
    proc = subprocess.run(
        [
            "ffmpeg", "-nostdin", "-v", "error", "-i", str(path), "-an",
            "-vf", "crop=iw:64:0:0,format=gray", "-f", "rawvideo", "-",
        ],
        capture_output=True,
    )
    if proc.returncode != 0:
        return {"error": (proc.stderr or b"").decode()[-300:], "bytes": len(proc.stdout)}
    raw = proc.stdout
    fb = width * 64
    if fb <= 0 or len(raw) < fb:
        return {"error": "no decoded barcode", "bytes": len(raw)}
    frames = []
    for i in range(len(raw) // fb):
        y = raw[i * fb : (i + 1) * fb]
        # sample center row
        row = y[32 * width : 33 * width]
        def sample(x):
            return row[x] if x < len(row) else 0
        if sample(32) < 180 or sample(64 + 32) > 80:
            frames.append(-1)
            continue
        n = 0
        bad = False
        for b in range(16):
            x = (2 + b) * 64 + 32
            if x >= width:
                bad = True
                break
            n = (n << 1) | (1 if sample(x) >= 128 else 0)
        frames.append(-1 if bad else n)
    # Align decoded frames with FLV video tags in order.
    tags = records
    m = min(len(tags), len(frames))
    sink = []
    for i in range(m):
        if frames[i] >= 0:
            sink.append((tags[i][0], frames[i]))
    # Browser stamps: wall seconds, frame
    brow = [(s["wall"] / 1000.0, s["frame"]) for s in stamps if s.get("frame", -1) >= 0]
    lats = []
    bi = 0
    for wall, frame in sink:
        # find browser sample of this frame in (wall-1.5s, wall)
        best = None
        while bi < len(brow) and brow[bi][0] < wall - 1.5:
            bi += 1
        j = bi
        while j < len(brow) and brow[j][0] <= wall:
            if brow[j][1] == frame:
                best = wall - brow[j][0]
            j += 1
        if best is not None and 0 <= best < 1.5:
            lats.append(best * 1000.0)
    lats.sort()
    bad = sum(1 for f in frames if f < 0)
    if not lats:
        return {"decoded": len(frames), "unread": bad, "matched": 0}
    def pct(p):
        return lats[min(len(lats) - 1, int(p * (len(lats) - 1)))]
    return {
        "decoded": len(frames),
        "unread": bad,
        "matched": len(lats),
        "ms_p50": round(pct(0.50), 1),
        "ms_p10": round(pct(0.10), 1),
        "ms_p90": round(pct(0.90), 1),
        "ms_min": round(lats[0], 1),
        "ms_max": round(lats[-1], 1),
    }


def pts_drift(path):
    proc = subprocess.run(
        [
            "ffprobe", "-v", "error", "-show_packets", "-show_entries", "packet=codec_type,pts_time",
            "-of", "csv=p=0", str(path),
        ],
        capture_output=True, text=True,
    )
    video, audio = [], []
    for line in proc.stdout.splitlines():
        parts = line.split(",")
        if len(parts) < 2 or parts[1] in ("", "N/A"):
            continue
        try:
            pts = float(parts[1])
        except ValueError:
            continue
        if parts[0] == "video":
            video.append(pts)
        elif parts[0] == "audio":
            audio.append(pts)
    if len(video) < 2 or len(audio) < 2:
        return {"video_packets": len(video), "audio_packets": len(audio)}
    def at(series, t):
        # last packet with pts <= t
        lo, hi = 0, len(series) - 1
        if t < series[0]:
            return series[0]
        while lo < hi:
            mid = (lo + hi + 1) // 2
            if series[mid] <= t:
                lo = mid
            else:
                hi = mid - 1
        return series[lo]
    span = min(video[-1], audio[-1]) - max(video[0], audio[0])
    samples = []
    t = max(video[0], audio[0])
    end = min(video[-1], audio[-1])
    step = 30.0
    while t <= end:
        samples.append(round((at(audio, t) - at(video, t)) * 1000.0, 2))
        t += step
    dur_v = video[-1] - video[0]
    dur_a = audio[-1] - audio[0]
    return {
        "video_packets": len(video),
        "audio_packets": len(audio),
        "video_span_s": round(dur_v, 3),
        "audio_span_s": round(dur_a, 3),
        "drift_ms": round((dur_a - dur_v) * 1000.0, 2),
        "offset_samples_ms": samples[:21],
    }


def median(xs):
    if not xs:
        return None
    ys = sorted(xs)
    return ys[len(ys) // 2]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--label", required=True)
    ap.add_argument("--video", required=True)
    ap.add_argument("--width", type=int, required=True)
    ap.add_argument("--height", type=int, required=True)
    ap.add_argument("--hold-ms", type=int, default=20000)
    ap.add_argument("--stamp", action="store_true")
    ap.add_argument("--loss", type=int, default=0)
    ap.add_argument("--delay-ms", type=int, default=0)
    ap.add_argument("--jitter-ms", type=int, default=0)
    ap.add_argument("--pcap", action="store_true")
    ap.add_argument("--drift", action="store_true")
    ap.add_argument("--grey", action="store_true")
    ap.add_argument("--out", required=True)
    ap.add_argument("--bin", default="/tmp/streambot-stock")
    ap.add_argument("--lock-res", action="store_true")
    ap.add_argument("--pli-secs", default="")
    ap.add_argument("--perf", action="store_true")
    ap.add_argument("--latency", action="store_true")
    ap.add_argument("--work", default="")
    args = ap.parse_args()

    work = Path(args.work) if args.work else Path(f"/tmp/whip-runs/{args.label}")
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True)
    http_port = free_port()
    rtmp_port = free_port()
    sink_port = free_port()
    key = "perf-whip-" + args.label.replace("/", "-")
    flv = work / "sink.flv"
    bot_out = work / "bot.out"
    bot_err = work / "bot.err"
    env = os.environ.copy()
    env["STREAMBOT_WHIP_UDP"] = "127.0.0.1:0"
    env["STREAMBOT_WHIP_IP"] = "127.0.0.1"
    if args.pli_secs:
        env["STREAMBOT_PLI_SECS"] = str(args.pli_secs)
    if args.latency:
        env["STREAMBOT_LATENCY"] = "1"
    if args.loss or args.delay_ms or args.jitter_ms:
        env["LD_PRELOAD"] = str(ROOT / "scripts" / "perf-whip" / "netem.so")
        env["NETEM_LOSS_PCT"] = str(args.loss)
        env["NETEM_DELAY_MS"] = str(args.delay_ms)
        env["NETEM_JITTER_MS"] = str(args.jitter_ms)
        env["NETEM_STATS"] = str(work / "netem.txt")

    sink_log = work / "sink.log"
    sink = start_sink(sink_port, key, flv, sink_log)
    bot = subprocess.Popen(
        [
            args.bin,
            "--listen", f"127.0.0.1:{rtmp_port}",
            "--http", f"127.0.0.1:{http_port}",
            "--data-dir", str(work / "data"),
        ],
        stdout=open(bot_out, "w"),
        stderr=open(bot_err, "w"),
        env=env,
        start_new_session=True,
    )
    base = f"http://127.0.0.1:{http_port}"
    tail = FlvTail(flv)
    tail.start()
    pcap = None
    node = None
    perf = None
    samples = []
    result = {"label": args.label, "error": None}
    try:
        wait_http(base + "/api/status", bot, bot_err)
        perf = None
        if args.perf:
            perf = subprocess.Popen(
                [
                    "sudo", "-n", "/usr/lib/linux-tools-6.8.0-155/perf", "record",
                    "-e", "cpu-clock", "-F", "199", "-g", "--call-graph", "dwarf",
                    "-p", str(bot.pid), "-o", str(work / "perf.data"), "--", "sleep", "12",
                ],
                stdout=subprocess.DEVNULL, stderr=open(work / "perf.err", "w"),
            )
        add_dest(base, "perf", sink_port, key)
        # whip port
        whip_port = None
        for _ in range(30):
            text = bot_out.read_text() if bot_out.exists() else ""
            for line in text.splitlines():
                if "whip udp" in line:
                    whip_port = int(line.strip().rsplit(":", 1)[-1])
            if whip_port:
                break
            time.sleep(0.05)
        result["whip_port"] = whip_port
        if args.pcap and whip_port:
            pcap_path = work / "whip.pcap"
            pcap = subprocess.Popen(
                ["sudo", "-n", "tcpdump", "-n", "-i", "lo", "-s", "128", "-w", str(pcap_path),
                 "udp", "and", "port", str(whip_port)],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
        stats_path = work / "stats.json"
        node_env = os.environ.copy()
        node_env["NODE_PATH"] = str(PLAY / "node_modules")
        node_env["STREAMBOT_FAKE_VIDEO"] = args.video
        node_env["STREAMBOT_STATS"] = str(stats_path)
        node_env["STREAMBOT_STAMP"] = "1" if args.stamp else "0"
        node_env["STREAMBOT_W"] = str(args.width)
        node_env["STREAMBOT_H"] = str(args.height)
        if args.lock_res:
            node_env["STREAMBOT_LOCK_RES"] = "1"
        node_log = open(work / "browser.log", "w")
        node = subprocess.Popen(
            ["node", str(ROOT / "scripts" / "perf-whip" / "browser-measure.cjs"), base + "/", str(args.hold_ms)],
            env=node_env, stdout=node_log, stderr=subprocess.STDOUT, start_new_session=True,
        )
        snmp0 = snmp_udp()
        drops0 = udp_drops(whip_port) if whip_port else None
        t_prev = time.time()
        cpu_prev = thread_cpu(bot.pid)
        # sample until node exits, plus a short tail
        deadline = time.time() + args.hold_ms / 1000 + 40
        while time.time() < deadline:
            if node.poll() is not None:
                break
            time.sleep(0.5)
            now = time.time()
            cpu_now = thread_cpu(bot.pid)
            rss, hwm = rss_kb(bot.pid)
            dt = now - t_prev
            threads = {}
            total = 0.0
            hottest = 0.0
            hottest_name = ""
            for name, ticks in cpu_now.items():
                d = ticks - cpu_prev.get(name, ticks)
                cores = (d / CLK) / dt if dt > 0 else 0
                comm = name.split(":")[0]
                threads[comm] = threads.get(comm, 0) + cores
                total += cores
                if cores > hottest:
                    hottest = cores
                    hottest_name = name
            samples.append({
                "t": now, "cpu": total, "threads": threads, "rss_kb": rss, "hwm_kb": hwm,
                "hottest": hottest, "hottest_name": hottest_name,
            })
            t_prev = now
            cpu_prev = cpu_now
        if node.poll() is None:
            os.killpg(node.pid, signal.SIGTERM)
            node.wait(timeout=5)
        node_rc = node.returncode
        time.sleep(0.4)
        snmp1 = snmp_udp()
        drops1 = udp_drops(whip_port) if whip_port else None
        result["node_rc"] = node_rc
        result["udp_socket_drops"] = None if drops0 is None or drops1 is None else drops1 - drops0
        result["snmp_delta"] = {k: snmp1.get(k, 0) - snmp0.get(k, 0) for k in snmp1}
    finally:
        if node and node.poll() is None:
            try:
                os.killpg(node.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        if pcap and pcap.poll() is None:
            pcap.send_signal(signal.SIGINT)
            try:
                pcap.wait(timeout=3)
            except subprocess.TimeoutExpired:
                pcap.kill()
        if perf and perf.poll() is None:
            try:
                perf.wait(timeout=15)
            except subprocess.TimeoutExpired:
                perf.kill()
        if bot.poll() is None:
            os.killpg(bot.pid, signal.SIGTERM)
            try:
                bot.wait(timeout=3)
            except subprocess.TimeoutExpired:
                os.killpg(bot.pid, signal.SIGKILL)
        if sink.poll() is None:
            os.killpg(sink.pid, signal.SIGINT)
            try:
                sink.wait(timeout=5)
            except subprocess.TimeoutExpired:
                os.killpg(sink.pid, signal.SIGKILL)
        tail.stop.set()
        tail.join(timeout=2)

    browser_log = (work / "browser.log").read_text(errors="replace") if (work / "browser.log").exists() else ""
    bot_err_text = bot_err.read_text(errors="replace") if bot_err.exists() else ""
    result["browser_tail"] = browser_log[-2500:]
    result["live_marker"] = None
    for line in browser_log.splitlines():
        if line.startswith("LIVE "):
            try:
                result["live_marker"] = int(line.split()[1])
            except ValueError:
                pass
        if line.startswith("camera "):
            result["camera"] = line[len("camera ") :]
        if line.startswith("ANSWER "):
            result.setdefault("answer", []).append(line[len("ANSWER ") :])
    result["bot_notes"] = [
        ln for ln in bot_err_text.splitlines()
        if any(s in ln for s in ("whip ", "browser ", "error", "panic", "opus packet"))
    ][-40:]
    result["opus_drops"] = sum(1 for ln in bot_err_text.splitlines() if "opus packet dropped" in ln)
    pushes = {}
    writes = []
    for ln in bot_err_text.splitlines():
        if "LAT push " in ln:
            parts = dict(tok.split("=", 1) for tok in ln.split() if "=" in tok)
            if "ts" in parts and "udp_us" in parts:
                pushes[parts["ts"]] = int(parts["udp_us"])
        elif "LAT write " in ln:
            parts = dict(tok.split("=", 1) for tok in ln.split() if "=" in tok)
            if "ts" in parts and "write_us" in parts and parts["ts"] in pushes:
                writes.append((int(parts["write_us"]) - pushes[parts["ts"]]) / 1000.0)
    if writes:
        writes.sort()
        result["rtp_to_rtmp_ms_p50"] = round(writes[len(writes) // 2], 2)
        result["rtp_to_rtmp_ms_min"] = round(writes[0], 2)
        result["rtp_to_rtmp_ms_max"] = round(writes[-1], 2)
        result["rtp_to_rtmp_n"] = len(writes)

    # CPU over the steady window: drop first 5s after LIVE and last 1s.
    live = (result["live_marker"] or 0) / 1000.0
    steady = [s for s in samples if live and live + 5 <= s["t"] <= (samples[-1]["t"] - 1 if samples else 0)]
    if not steady:
        steady = samples[2:-1] if len(samples) > 4 else samples
    result["cpu_samples"] = len(steady)
    result["cpu_cores_median"] = median([s["cpu"] for s in steady])
    result["cpu_cores_min"] = min((s["cpu"] for s in steady), default=None)
    result["cpu_cores_max"] = max((s["cpu"] for s in steady), default=None)
    # hottest thread name by median
    names = set()
    for s in steady:
        names.update(s["threads"])
    thread_med = {name: median([s["threads"].get(name, 0) for s in steady]) for name in names}
    result["thread_cpu_median"] = dict(sorted(thread_med.items(), key=lambda kv: kv[1], reverse=True)[:6])
    result["hottest_cpu_median"] = median([s.get("hottest", 0) for s in steady])
    names_h = [s.get("hottest_name", "") for s in steady if s.get("hottest")]
    result["hottest_thread"] = max(set(names_h), key=names_h.count) if names_h else None
    result["rss_kb_median"] = median([s["rss_kb"] for s in steady if s["rss_kb"]])
    result["rss_kb_max"] = max((s["hwm_kb"] or 0 for s in samples), default=None)
    result["rss_kb_first"] = next((s["rss_kb"] for s in samples if s["rss_kb"]), None)
    result["rss_kb_last"] = next((s["rss_kb"] for s in reversed(samples) if s["rss_kb"]), None)

    if (work / "netem.txt").exists():
        result["netem"] = (work / "netem.txt").read_text().strip()
    if flv.exists() and flv.stat().st_size > 4096:
        result["sink_bytes"] = flv.stat().st_size
        result["probe"] = ffprobe(flv)
        nerr, errlines = decode_errors(flv)
        result["decode_errors"] = nerr
        result["decode_error_lines"] = errlines
        result["keyframes"] = keyframe_stats(tail.records)
        result["flv_video_tags"] = len(tail.records)
        if len(tail.records) >= 2:
            def sink_rate(records):
                span_ms = records[-1][1] - records[0][1]
                if span_ms <= 0:
                    return None, None
                payload = sum(size for (_w, _ts, size, _k) in records)
                return round(payload * 8 * 1000 / span_ms), round((len(records) - 1) * 1000 / span_ms, 2)
            result["sink_video_bps"], result["sink_video_fps"] = sink_rate(tail.records)
            start_ts = tail.records[0][1]
            steady_recs = [r for r in tail.records if r[1] >= start_ts + 5000]
            if len(steady_recs) >= 2:
                result["sink_video_bps_steady"], result["sink_video_fps_steady"] = sink_rate(steady_recs)
        if args.grey:
            result["picture"] = grey_and_freeze(flv)
        if args.stamp:
            width = (result.get("probe") or {}).get("video", {}).get("width") or args.width
            stats = {}
            if (work / "stats.json").exists():
                stats = json.loads((work / "stats.json").read_text() or "{}")
            result["glass"] = barcode_latency(flv, tail.records, stats.get("stamps") or [], width)
        if args.drift:
            result["drift"] = pts_drift(flv)
        if (work / "stats.json").exists():
            stats = json.loads((work / "stats.json").read_text() or "{}")
            series = []
            prev = None
            for row in stats.get("stats") or []:
                v = row.get("video") or {}
                if prev and row["t"] > prev["t"]:
                    dt = (row["t"] - prev["t"]) / 1000.0
                    vb = (v.get("bytesSent", 0) - prev["vbytes"]) * 8 / dt
                    series.append({
                        "t": row["t"],
                        "video_bps": vb,
                        "nack": v.get("nackCount", 0),
                        "rtx": v.get("retransmittedPacketsSent", 0),
                        "pli": v.get("pliCount", 0),
                        "kf": v.get("keyFramesEncoded", 0),
                        "fps": v.get("framesPerSecond", 0),
                        "wh": f"{v.get('frameWidth', 0)}x{v.get('frameHeight', 0)}",
                        "limit": v.get("qualityLimitationReason", ""),
                        "target": v.get("targetBitrate", 0),
                        "bwe": (row.get("pair") or {}).get("availableOutgoingBitrate"),
                        "encode_s": v.get("totalEncodeTime", 0),
                        "frames": v.get("framesEncoded", 0),
                        "audio_bytes": (row.get("audio") or {}).get("bytesSent", 0),
                        "remote_lost": (row.get("remote_video") or {}).get("packetsLost", 0),
                    })
                prev = {"t": row["t"], "vbytes": v.get("bytesSent", 0)}
            if live:
                series = [s for s in series if s["t"] >= live * 1000 + 5000]
            result["stat_samples"] = len(series)
            result["video_bps_median"] = median([s["video_bps"] for s in series])
            result["video_bps_min"] = min((s["video_bps"] for s in series), default=None)
            result["video_bps_max"] = max((s["video_bps"] for s in series), default=None)
            settled = [s for s in series if s["wh"] == series[-1]["wh"]]
            result["video_bps_settled"] = median([s["video_bps"] for s in settled]) if settled else None
            result["settled_samples"] = len(settled)
            result["settled_fps"] = median([s["fps"] for s in settled if isinstance(s["fps"], (int, float))]) if settled else None
            if series:
                last = series[-1]
                result["final_nack"] = last["nack"]
                result["final_rtx"] = last["rtx"]
                result["final_pli"] = last["pli"]
                result["final_kf"] = last["kf"]
                result["final_wh"] = last["wh"]
                result["final_limit"] = last["limit"]
                result["final_target"] = last["target"]
                result["final_remote_lost"] = last["remote_lost"]
                bwes = [s["bwe"] for s in series if isinstance(s["bwe"], (int, float))]
                result["bwe_median"] = median(bwes)
                result["bwe_samples"] = len(bwes)
                enc = last["encode_s"]
                fr = last["frames"] or 1
                result["chrome_encode_ms"] = round(enc / fr * 1000.0, 2)
                result["audio_bytes_sent"] = last["audio_bytes"]
    else:
        result["error"] = "sink file missing or tiny"
        result["sink_log"] = sink_log.read_text(errors="replace")[-800:] if sink_log.exists() else ""

    # pcap burst sizes (packets per ~8ms cluster)
    pcap_path = work / "whip.pcap"
    if pcap_path.exists():
        subprocess.run(["sudo", "-n", "chmod", "a+r", str(pcap_path)], check=False)
    if pcap_path.exists() and pcap_path.stat().st_size > 24:
        text = subprocess.run(
            ["tcpdump", "-n", "-tt", "-r", str(pcap_path), "udp"],
            capture_output=True, text=True,
        ).stdout
        times = []
        for line in text.splitlines():
            try:
                times.append(float(line.split()[0]))
            except ValueError:
                continue
        bursts = []
        if times:
            cur = 1
            start = times[0]
            prev = times[0]
            for t in times[1:]:
                if t - prev > 0.008:
                    bursts.append((cur, prev - start))
                    cur = 1
                    start = t
                else:
                    cur += 1
                prev = t
            bursts.append((cur, prev - start))
        sizes = sorted(b[0] for b in bursts)
        result["udp_bursts"] = len(sizes)
        result["udp_burst_pkts_p50"] = sizes[len(sizes) // 2] if sizes else None
        result["udp_burst_pkts_p99"] = sizes[min(len(sizes) - 1, int(0.99 * (len(sizes) - 1)))] if sizes else None
        result["udp_burst_pkts_max"] = sizes[-1] if sizes else None

    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    # Drop bulky logs from the json we keep, but leave browser_tail for failures.
    if result.get("error") is None and result.get("node_rc") == 0:
        result.pop("browser_tail", None)
    out.write_text(json.dumps(result))
    brief = {
        k: result.get(k)
        for k in (
            "label", "node_rc", "error", "cpu_cores_median", "rss_kb_median", "rss_kb_max",
            "video_bps_median", "final_wh", "final_nack", "final_rtx", "final_pli", "final_kf",
            "bwe_median", "decode_errors", "glass", "keyframes", "udp_burst_pkts_max",
            "udp_socket_drops", "opus_drops", "chrome_encode_ms", "drift",
            "rtp_to_rtmp_ms_p50", "hottest_cpu_median", "flv_video_tags",
        )
    }
    print(json.dumps(brief, indent=2))


if __name__ == "__main__":
    main()
