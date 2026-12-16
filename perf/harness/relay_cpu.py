#!/usr/bin/env python3
"""3-destination 1080p30 passthrough relay CPU.

One sample publishes testsrc 1920x1080@30 + sine for `--seconds` (default 12)
through streambot to 3 local ffmpeg copy-sinks. CPU is sampled from t=2s to
t=10s of the publish (the middle), so startup is not in the number.

Sinks are checked with ffprobe -count_frames. A sample with a sink under
250 decodable video frames, a non-zero ffmpeg/streambot error, or a missing
h264 stream is recorded and flagged.

`--alternate a=bin b=bin` repeats the list `--runs` times (default 5).
"""

import json
import os
import socket
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from cpu import ProcSample  # noqa: E402


def free_port():
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


def wait_listen(port, timeout=5):
    deadline = time.perf_counter() + timeout
    needle = f":{port:04X}"
    while time.perf_counter() < deadline:
        for path in ("/proc/net/tcp", "/proc/net/tcp6"):
            try:
                lines = open(path, encoding="ascii").read().splitlines()
            except FileNotFoundError:
                continue
            for line in lines[1:]:
                parts = line.split()
                if len(parts) > 3 and parts[1].upper().endswith(needle) and parts[3] == "0A":
                    return True
        time.sleep(0.05)
    return False


def pids_of(proc):
    if proc.poll() is not None:
        return []
    return [proc.pid]


def run_sample(binary, seconds, label, index):
    root = tempfile.mkdtemp(prefix="sb-relay-")
    sink_ports = [free_port() for _ in range(3)]
    ingest = free_port()
    http = free_port()
    data = os.path.join(root, "data")
    os.mkdir(data)
    sinks = []
    errors = []
    for i, port in enumerate(sink_ports):
        path = os.path.join(root, f"sink{i}.flv")
        log = open(os.path.join(root, f"sink{i}.log"), "w")
        proc = subprocess.Popen(
            [
                "ffmpeg",
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "warning",
                "-timeout",
                "30",
                "-listen",
                "1",
                "-i",
                f"rtmp://127.0.0.1:{port}/live/k{i}",
                "-c",
                "copy",
                "-y",
                path,
            ],
            stdout=log,
            stderr=subprocess.STDOUT,
        )
        sinks.append((proc, path, log))
    for port in sink_ports:
        if not wait_listen(port):
            errors.append(f"sink {port} did not listen")
    bot_log = open(os.path.join(root, "bot.log"), "w")
    bot = subprocess.Popen(
        [binary, "--listen", f"127.0.0.1:{ingest}", "--http", f"127.0.0.1:{http}", "--data-dir", data]
        + sum(
            [["--dest", f"rtmp://127.0.0.1:{port}/live/k{i}"] for i, port in enumerate(sink_ports)],
            [],
        ),
        stdout=bot_log,
        stderr=subprocess.STDOUT,
    )
    if not wait_listen(ingest) or not wait_listen(http):
        errors.append("streambot did not listen")
    pub_log = open(os.path.join(root, "pub.log"), "w")
    pub = subprocess.Popen(
        [
            "ffmpeg",
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "warning",
            "-re",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=1920x1080:rate=30",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
            "-t",
            str(seconds),
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-g",
            "60",
            "-b:v",
            "4500k",
            "-c:a",
            "aac",
            "-ar",
            "44100",
            "-ac",
            "2",
            "-b:a",
            "128k",
            "-f",
            "flv",
            f"rtmp://127.0.0.1:{ingest}/live/cam",
        ],
        stdout=pub_log,
        stderr=subprocess.STDOUT,
    )
    time.sleep(2.0)
    bot_cpu = ProcSample(bot.pid) if bot.poll() is None else None
    pub_cpu = ProcSample(pub.pid) if pub.poll() is None else None
    sink_cpus = [ProcSample(proc.pid) for proc, _, _ in sinks if proc.poll() is None]
    time.sleep(max(0.5, seconds - 4))
    bot_stats = bot_cpu.finish() if bot_cpu else None
    pub_stats = pub_cpu.finish() if pub_cpu else None
    sink_stats = [s.finish() for s in sink_cpus]
    pub.wait(timeout=seconds + 15)
    # Give sinks a moment to flush the tail.
    time.sleep(1.0)
    bot.terminate()
    for proc, _, log in sinks:
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
        log.close()
    try:
        bot.wait(timeout=2)
    except subprocess.TimeoutExpired:
        bot.kill()
    bot_log.close()
    pub_log.close()
    if pub.returncode not in (0, None):
        errors.append(f"publisher exit {pub.returncode}")
    frames = []
    for i, (_, path, _) in enumerate(sinks):
        probe = subprocess.run(
            [
                "ffprobe",
                "-v",
                "error",
                "-count_frames",
                "-show_entries",
                "stream=codec_name,codec_type,nb_read_frames,width,height",
                "-of",
                "json",
                path,
            ],
            capture_output=True,
            text=True,
        )
        info = {"sink": i, "ffprobe_exit": probe.returncode}
        try:
            parsed = json.loads(probe.stdout or "{}")
        except json.JSONDecodeError:
            parsed = {}
        videos = [s for s in parsed.get("streams", []) if s.get("codec_type") == "video"]
        audios = [s for s in parsed.get("streams", []) if s.get("codec_type") == "audio"]
        info["video_frames"] = int(videos[0].get("nb_read_frames", 0)) if videos else 0
        info["video_codec"] = videos[0].get("codec_name") if videos else None
        info["width"] = videos[0].get("width") if videos else None
        info["height"] = videos[0].get("height") if videos else None
        info["audio_codec"] = audios[0].get("codec_name") if audios else None
        info["audio_frames"] = int(audios[0].get("nb_read_frames", 0)) if audios else 0
        if info["video_codec"] != "h264" or info["video_frames"] < 250:
            errors.append(f"sink{i} frames={info['video_frames']} codec={info['video_codec']}")
        if info["audio_codec"] != "aac":
            errors.append(f"sink{i} audio={info['audio_codec']}")
        frames.append(info)
    bot_text = open(os.path.join(root, "bot.log"), encoding="utf-8", errors="replace").read()
    # Periodic stats include the text "last_error=none". Only real failures count.
    bot_errors = [
        line
        for line in bot_text.splitlines()
        if "connection closed:" in line or "task stopped:" in line
    ]
    if bot_errors:
        errors.append(f"bot log lines {len(bot_errors)}")
    row = {
        "label": label,
        "i": index,
        "seconds": seconds,
        "errors": errors,
        "ok": not errors,
        "bot": bot_stats,
        "publisher_cpu_pct": None if not pub_stats else pub_stats["cpu_pct_one_core"],
        "sink_cpu_pct_sum": round(sum(s["cpu_pct_one_core"] for s in sink_stats), 2),
        "frames": frames,
        "bot_log_tail": bot_errors[:5],
    }
    # Drop the files. Frame counts are already recorded.
    subprocess.run(["rm", "-rf", root], check=False)
    return row


def median(values):
    xs = sorted(values)
    return xs[len(xs) // 2]


def parse_bins(argv):
    """--alternate name=path name=path --runs 5 --seconds 12"""
    runs = 5
    seconds = 12
    pairs = []
    i = 0
    while i < len(argv):
        arg = argv[i]
        if arg == "--runs":
            runs = int(argv[i + 1])
            i += 2
        elif arg == "--seconds":
            seconds = float(argv[i + 1])
            i += 2
        elif arg == "--alternate":
            i += 1
            while i < len(argv) and not argv[i].startswith("--"):
                name, path = argv[i].split("=", 1)
                pairs.append((name, path))
                i += 1
        else:
            raise SystemExit(f"unknown arg {arg}")
    if not pairs:
        raise SystemExit("pass --alternate name=path ...")
    return pairs, runs, seconds


def main():
    pairs, runs, seconds = parse_bins(sys.argv[1:])
    rows = []
    for i in range(runs):
        for name, path in pairs:
            row = run_sample(path, seconds, name, i)
            rows.append(row)
            brief = {
                "label": name,
                "i": i,
                "ok": row["ok"],
                "cpu": None if not row["bot"] else row["bot"]["cpu_pct_one_core"],
                "thread": None if not row["bot"] else row["bot"]["hottest_thread"],
                "thread_cpu": None if not row["bot"] else row["bot"]["hottest_thread_cpu_pct"],
                "pub": row["publisher_cpu_pct"],
                "frames": [f["video_frames"] for f in row["frames"]],
                "errors": row["errors"],
            }
            print(json.dumps(brief), flush=True)
    summary = {}
    for name, _ in pairs:
        group = [r for r in rows if r["label"] == name and r["ok"] and r["bot"]]
        vals = [r["bot"]["cpu_pct_one_core"] for r in group]
        summary[name] = {
            "median_cpu_pct": None if not vals else median(vals),
            "min": None if not vals else min(vals),
            "max": None if not vals else max(vals),
            "ok_runs": len(group),
            "failed_runs": sum(1 for r in rows if r["label"] == name and not r["ok"]),
        }
    out = os.environ.get("SB_OUT", "perf/results/relay-cpu.json")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    with open(out, "w", encoding="utf-8") as fh:
        json.dump({"summary": summary, "samples": rows}, fh, indent=2)
        fh.write("\n")
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
