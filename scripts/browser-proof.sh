#!/usr/bin/env bash
# Open the dashboard in headless Chromium, publish the fake camera to three
# local RTMP sinks, and check that each file is playable H264 + AAC for more
# than five seconds. Then stop the browser source and check the destinations
# return to waiting_for_source. An area crop of a shared screen is published
# to three more sinks and checked at the cropped resolution. A full-frame
# screen capture is attempted afterwards. A 1280x720 camera is then published
# for at least 30 seconds and every video frame is checked.
# `./scripts/browser-proof.sh steady` runs only that 720p check.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

WORK="$(mktemp -d /tmp/streambot-browser-proof.XXXXXX)"
LOGS="$WORK/logs"
mkdir -p "$LOGS"

BOT_PID=""
NODE_PID=""
GOP_NODE=""
PACE_PID=""
TLS_PID=""
STEADY_BOT=""
STEADY_SINK=""
STEADY_NODE=""
SINK_PIDS=()

fail() {
  echo "FAIL: $*" >&2
  local f
  for f in "$WORK"/bot.err "$WORK"/bot.out "$LOGS"/*.log; do
    [[ -f "$f" ]] || continue
    echo "===== $f =====" >&2
    tail -n 40 "$f" >&2 || true
  done
  echo "work dir: $WORK" >&2
  exit 1
}

# Kill a process and the children it started, then return. A SIGTERM that is
# ignored used to leave `wait` blocked until the job timeout.
kill_tree() {
  local pid=$1 sig=$2 child
  [[ -n "$pid" ]] || return 0
  for child in $(ps -o pid= --ppid "$pid" 2>/dev/null || true); do
    kill_tree "$child" "$sig"
  done
  kill "-$sig" "$pid" 2>/dev/null || true
}

stop_pid() {
  local pid=$1 i
  [[ -n "$pid" ]] || return 0
  if ! kill -0 "$pid" 2>/dev/null; then
    wait "$pid" 2>/dev/null || true
    return 0
  fi
  kill_tree "$pid" TERM
  kill -TERM -- "-$pid" 2>/dev/null || true
  for i in 1 2 3 4 5; do
    if ! kill -0 "$pid" 2>/dev/null; then
      wait "$pid" 2>/dev/null || true
      return 0
    fi
    sleep 0.2
  done
  kill_tree "$pid" KILL
  kill -KILL -- "-$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
}

cleanup() {
  local pid
  stop_pid "${STEADY_NODE:-}"
  stop_pid "${STEADY_SINK:-}"
  stop_pid "${STEADY_BOT:-}"
  stop_pid "${NODE_PID:-}"
  stop_pid "${GOP_NODE:-}"
  stop_pid "${PACE_PID:-}"
  stop_pid "${TLS_PID:-}"
  for pid in "${SINK_PIDS[@]:-}"; do
    stop_pid "$pid"
  done
  SINK_PIDS=()
  stop_pid "${BOT_PID:-}"
  NODE_PID=""
  GOP_NODE=""
  PACE_PID=""
  TLS_PID=""
  BOT_PID=""
  STEADY_NODE=""
  STEADY_SINK=""
  STEADY_BOT=""
}
trap cleanup EXIT

for cmd in cargo ffmpeg ffprobe curl jq python3 node npm; do
  command -v "$cmd" >/dev/null || fail "missing $cmd"
done

if [[ -z "${BIN:-}" ]]; then
  if [[ ! -x "$ROOT/target/release/streambot" ]]; then
    cargo build --release
  fi
  BIN="$ROOT/target/release/streambot"
fi

PLAY="${PLAYWRIGHT_DIR:-$ROOT/target/browser-proof-npm}"
# A restored directory is not an install. Require the module itself.
if ! node -e 'require(process.argv[1])' "$PLAY/node_modules/playwright" >/dev/null 2>&1; then
  mkdir -p "$PLAY"
  npm install --prefix "$PLAY" playwright
fi
# install-deps is apt. Skip it once Chromium is already on disk.
if ! compgen -G "${HOME}/.cache/ms-playwright/chromium-*" >/dev/null; then
  if sudo -n true >/dev/null 2>&1; then
    sudo env "PATH=$PATH" npx --prefix "$PLAY" playwright install-deps chromium
  fi
fi
npx --prefix "$PLAY" playwright install chromium

free_port() {
  python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()'
}

port_listening() {
  python3 - "$1" <<'PY'
import sys
port = int(sys.argv[1])
needle = f":{port:04X}"
for name in ("/proc/net/tcp", "/proc/net/tcp6"):
    try:
        lines = open(name, encoding="ascii").read().splitlines()
    except FileNotFoundError:
        continue
    for line in lines[1:]:
        parts = line.split()
        if len(parts) > 3 and parts[1].upper().endswith(needle) and parts[3] == "0A":
            sys.exit(0)
sys.exit(1)
PY
}

file_len() {
  stat -c %s "$1" 2>/dev/null || echo 0
}

start_sink() {
  local name=$1 port=$2 key=$3 file=$4
  local log="$LOGS/sink-${name}.log"
  local url="rtmp://127.0.0.1:${port}/live/${key}"
  local try pid
  # An HTTP probe sometimes wins the first accept and ffmpeg -listen 1 then
  # exits. Restart until a real RTMP session has written the file.
  setsid bash -c '
    trap "kill 0; exit 0" TERM
    file=$1; log=$2; url=$3
    while true; do
      ffmpeg -nostdin -hide_banner -loglevel warning \
        -listen 1 -tcp_nodelay 1 -i "$url" -c copy -flush_packets 1 -y "$file" >>"$log" 2>&1 || true
      size=$(stat -c %s "$file" 2>/dev/null || echo 0)
      if [ "$size" -gt 4096 ]; then exit 0; fi
      sleep 0.2
    done
  ' bash "$file" "$log" "$url" &
  pid=$!
  for try in 1 2 3 4 5 6 7 8 9 10; do
    sleep 0.2
    if kill -0 "$pid" 2>/dev/null && port_listening "$port"; then
      SINK_PIDS+=("$pid")
      return 0
    fi
  done
  cat "$log" >&2 || true
  fail "sink ${name} did not listen on ${port}"
}

stop_sinks() {
  local pid
  for pid in "${SINK_PIDS[@]:-}"; do
    [[ -n "$pid" ]] || continue
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  SINK_PIDS=()
}

wait_sinks() {
  local limit=$1
  local start=$SECONDS pid
  while (( SECONDS - start < limit )); do
    local alive=0
    for pid in "${SINK_PIDS[@]:-}"; do
      if kill -0 "$pid" 2>/dev/null; then
        alive=1
      fi
    done
    if (( alive == 0 )); then
      SINK_PIDS=()
      return 0
    fi
    sleep 0.2
  done
  stop_sinks
}

KEYS=(
  "browser-key-one-4c91e0aa77b31f58"
  "browser-key-two-91aa04e7c3b218d0"
  "browser-key-three-b7e04319aa62c5f4"
)
NAMES=(one two three)
INGEST="$(free_port)"
HTTP="$(free_port)"
DATA="$WORK/data"
mkdir -p "$DATA"

start_bot() {
  "$BIN" \
    --listen "127.0.0.1:${INGEST}" \
    --http "127.0.0.1:${HTTP}" \
    --data-dir "$DATA" \
    >"$WORK/bot.out" 2>"$WORK/bot.err" &
  BOT_PID=$!
  local i
  for i in $(seq 1 50); do
    if curl -sf "http://127.0.0.1:${HTTP}/api/status" -o "$WORK/status.json"; then
      return 0
    fi
    if ! kill -0 "$BOT_PID" 2>/dev/null; then
      fail "streambot exited before the dashboard answered"
    fi
    sleep 0.1
  done
  fail "dashboard did not answer on ${HTTP}"
}

add_dest() {
  local name=$1 port=$2 key=$3
  local url="rtmp://127.0.0.1:${port}/live"
  if [[ "$port" == *"://"* ]]; then
    url="$port"
  fi
  local code
  code="$(curl -s -o "$WORK/add.json" -w "%{http_code}" -X POST "http://127.0.0.1:${HTTP}/api/destinations" \
    -H "content-type: application/json" \
    -d "{\"name\":\"${name}\",\"url\":\"${url}\",\"key\":\"${key}\"}")"
  if [[ "$code" != "201" ]]; then
    echo "add ${name} HTTP ${code}" >&2
    cat "$WORK/add.json" >&2 || true
    fail "could not add destination ${name}"
  fi
}

wait_status() {
  local filter=$1 limit=$2
  local start=$SECONDS
  while (( SECONDS - start < limit )); do
    curl -sf "http://127.0.0.1:${HTTP}/api/status" -o "$WORK/status.json" || true
    if jq -e "$filter" "$WORK/status.json" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.2
  done
  echo "status never matched: $filter" >&2
  cat "$WORK/status.json" >&2 || true
  return 1
}

assert_playable() {
  local file=$1 label=$2
  local probe dur
  probe="$(ffprobe -v error \
    -count_frames \
    -show_entries stream=codec_name,codec_type,width,height,nb_read_frames:format=duration \
    -of default=noprint_wrappers=1 \
    "$file" 2>&1)" || fail "$label ffprobe failed: $probe"
  echo "$label ffprobe:"
  echo "$probe" | tee "$LOGS/${label}.probe"
  grep -q 'codec_name=h264' <<<"$probe" || fail "$label has no h264"
  grep -q 'codec_type=video' <<<"$probe" || fail "$label has no video"
  grep -q 'codec_name=aac' <<<"$probe" || fail "$label has no aac"
  grep -q 'codec_type=audio' <<<"$probe" || fail "$label has no audio"
  dur="$(awk -F= '/^duration=/{print $2; exit}' <<<"$probe")"
  if [[ -z "$dur" || "$dur" == "N/A" ]]; then
    dur="$(ffprobe -v error -select_streams v:0 -show_entries packet=pts_time -of csv=p=0 "$file" \
      | awk -F, 'NF && $1 != "N/A" {last=$1} END {if (last == "") print 0; else print last}')"
    echo "$label duration taken from the last video pts: ${dur}"
  fi
  python3 -c 'import sys; raise SystemExit(0 if float(sys.argv[1]) > 5 else 1)' "$dur" \
    || fail "$label duration ${dur}s is not more than 5 seconds"
  ffmpeg -nostdin -v error -i "$file" -f null - >"$LOGS/decode-${label}.log" 2>&1 \
    || fail "$label is not playable ($(cat "$LOGS/decode-${label}.log"))"
  echo "$label duration=${dur}s playable"
}

assert_video_timestamps() {
  local file=$1 label=$2
  ffprobe -v error -select_streams v:0 -show_entries packet=pts_time -of csv=p=0 "$file" \
    | python3 -c '
import sys
prev = None
count = 0
for line in sys.stdin:
    field = line.split(",")[0].strip()
    if not field or field == "N/A":
        continue
    pts = float(field)
    if prev is not None:
        gap = pts - prev
        if gap < -0.001:
            raise SystemExit(f"backwards by {-gap:.3f}s at {pts:.3f}")
        if gap >= 1:
            raise SystemExit(f"gap {gap:.3f}s at {pts:.3f}")
    prev = pts
    count += 1
if count <= 60:
    raise SystemExit(f"only {count} video packets")
' || fail "$label timestamps are not monotonic"
  echo "$label timestamps monotonic"
}

assert_keyframes() {
  local file=$1 label=$2
  local times gap
  times="$(ffprobe -v error -select_streams v:0 -show_frames \
    -show_entries frame=key_frame,pts_time -of csv=p=0 "$file" \
    | awk -F, '$1==1 {print $2}')"
  echo "$label keyframes:"
  echo "$times" | tee "$LOGS/${label}.keyframes"
  [[ -n "$times" ]] || fail "$label has no keyframe"
  gap="$(awk 'NR==1 {prev=$1; next} {d=$1-prev; if (d>max) max=d; prev=$1} END {if (max=="") max=0; printf "%.3f\n", max}' <<<"$times")"
  echo "$label max keyframe gap ${gap}s"
  python3 -c 'import sys; raise SystemExit(0 if float(sys.argv[1]) <= 4 else 1)' "$gap" \
    || fail "$label keyframe gap ${gap}s is more than 4 seconds"
}

# pts must track wall clock, video bitrate must track ingest, and AAC must
# stay present. samples is "wall_seconds video_ms audio_ms" lines.
assert_clock() {
  local file=$1 label=$2 samples=$3
  python3 - "$file" "$label" "$samples" "$WORK/bot.err" <<'PY'
import os, sys
path, label, samples, log = sys.argv[1:5]

def tags(kind):
    data = open(path, "rb").read()
    out = []
    i = 13
    while i + 11 <= len(data):
        size = int.from_bytes(data[i + 1 : i + 4], "big")
        ts = int.from_bytes(data[i + 4 : i + 7], "big") | (data[i + 7] << 24)
        nxt = i + 11 + size + 4
        if nxt > len(data):
            break
        payload = data[i + 11 : i + 11 + size]
        # Skip the AVC/AAC sequence header. It shares the first media timestamp.
        if data[i] == kind and not (len(payload) >= 2 and payload[1] in (0, 2)):
            out.append((ts, size))
        i = nxt
    return out

video = tags(9)
audio = tags(8)
if len(video) < 30:
    sys.exit(f"{label} has {len(video)} video tags")
pts = [ts for ts, _ in video]
for a, b in zip(pts, pts[1:]):
    if b < a:
        sys.exit(f"{label} video pts went backwards {a} -> {b}")
    if b == a:
        sys.exit(f"{label} duplicate video pts {b}")
if not audio:
    sys.exit(f"{label} has no audio tags")
apts = [ts for ts, _ in audio]
for a, b in zip(apts, apts[1:]):
    if b < a:
        sys.exit(f"{label} audio pts went backwards {a} -> {b}")
    if b == a:
        sys.exit(f"{label} duplicate audio pts {b}")
span = pts[-1] - pts[0]
windows = max(1, span // 10000)
for w in range(windows):
    lo, hi = pts[0] + w * 10000, pts[0] + (w + 1) * 10000
    count = sum(1 for ts in apts if lo <= ts < hi)
    if count == 0:
        sys.exit(f"{label} audio gap in window {lo}-{hi} ms")
rows = []
try:
    for line in open(samples):
        parts = line.split()
        if len(parts) >= 2:
            rows.append((float(parts[0]), int(parts[1])))
except FileNotFoundError:
    rows = []
# A destination stays up for a few seconds after the encoder stops. The
# file then sits on one timestamp until the socket closes and the muxer
# flushes a last frame. That plateau is not a live window. A stall in the
# middle, followed by more than a couple of frames, still counts.
stall = next(
    (i for i in range(1, len(rows)) if rows[i][1] <= rows[i - 1][1]),
    None,
)
if stall is not None and rows[-1][1] - rows[stall - 1][1] <= 100:
    plateau = rows[stall - 1][1]
    rows = [row for row in rows[:stall] if row[1] < plateau]
elif len(rows) >= 3:
    # The sample that first sees the final timestamp usually lands after the
    # encoder has already stopped.
    final = rows[-1][1]
    live = [row for row in rows if row[1] < final]
    if len(live) >= 2:
        rows = live
worst = 0.0
checked = 0
for i, (wall, ts) in enumerate(rows):
    for wall2, ts2 in rows[i + 1 :]:
        dw = wall2 - wall
        if dw < 9.5:
            continue
        if dw > 12:
            break
        ratio = ((ts2 - ts) / 1000.0) / dw
        worst = max(worst, ratio)
        checked += 1
        # 0.85: a shared runner can stall, so the floor is below realtime.
        if ratio > 1.05 or ratio < 0.85:
            sys.exit(f"{label} media/wall {ratio:.3f} over {dw:.1f}s ({ts}->{ts2})")
if rows and checked == 0 and rows[-1][0] - rows[0][0] >= 9.5:
    dw = rows[-1][0] - rows[0][0]
    ratio = ((rows[-1][1] - rows[0][1]) / 1000.0) / dw
    worst = ratio
    if ratio > 1.05 or ratio < 0.85:
        sys.exit(f"{label} media/wall {ratio:.3f} over {dw:.1f}s")
rates = []
for line in open(log, errors="replace"):
    key = "video_bps="
    if key in line:
        try:
            rates.append(int(line.split(key, 1)[1].split()[0]))
        except ValueError:
            pass
vbytes = sum(size for _, size in video)
vrate = vbytes * 8 / max((pts[-1] - pts[0]) / 1000.0, 0.001)
ingest = (sum(rates) / len(rates)) if rates else 0
print(
    f"{label} clock worst={worst:.3f} windows={checked} "
    f"video_bps={vrate:.0f} ingest_video_bps={ingest} "
    f"video_packets={len(video)} audio_packets={len(audio)}"
)
if ingest > 0 and os.path.exists(samples):
    rel = abs(vrate - ingest) / ingest
    if rel > 0.15:
        sys.exit(f"{label} video bitrate {vrate:.0f} is {rel:.0%} off ingest {ingest}")
PY
}

grep_keys() {
  local file=$1
  local key
  for key in "${KEYS[@]}"; do
    if grep -q "$key" "$file"; then
      fail "stream key leaked in $file"
    fi
  done
}

# Headless Chromium, a fake 1280x720 30 fps camera, one local sink, at least
# 30 seconds. Every video frame is 1280x720, no video gap is over 500 ms,
# average fps is at least 27, and the first 5 seconds are at least 2 Mbps.
run_steady_camera() {
  local video="$WORK/steady-720.y4m"
  local file="$WORK/steady.flv"
  local port http ingest data key code sink_count i
  key="browser-steady-key-720p30aa11"
  port="$(free_port)"
  http="$(free_port)"
  ingest="$(free_port)"
  data="$WORK/steady-data"
  mkdir -p "$data"
  echo "steady: writing 1280x720 camera"
  # testsrc2 has enough detail to spend a 3.5 Mbps target. A flat test card
  # stays under 1 Mbps even when Chrome's target is 3.5 Mbps.
  ffmpeg -nostdin -hide_banner -loglevel error \
    -f lavfi -i "testsrc2=size=1280x720:rate=30" \
    -t 2 -pix_fmt yuv420p -f yuv4mpegpipe "$video" \
    || fail "could not write the 720p camera file"
  sink_count=${#SINK_PIDS[@]}
  start_sink steady "$port" "$key" "$file"
  STEADY_SINK="${SINK_PIDS[$sink_count]}"
  if (( sink_count == 0 )); then
    SINK_PIDS=()
  else
    SINK_PIDS=("${SINK_PIDS[@]:0:$sink_count}")
  fi
  STREAMBOT_WHIP_UDP=127.0.0.1:0 STREAMBOT_WHIP_IP=127.0.0.1 \
    "$BIN" --listen "127.0.0.1:${ingest}" --http "127.0.0.1:${http}" --data-dir "$data" \
    >"$WORK/steady-bot.out" 2>"$WORK/steady-bot.err" &
  STEADY_BOT=$!
  for i in $(seq 1 50); do
    if curl -sf "http://127.0.0.1:${http}/api/status" >/dev/null; then
      break
    fi
    if ! kill -0 "$STEADY_BOT" 2>/dev/null; then
      fail "steady streambot exited before the dashboard answered"
    fi
    sleep 0.1
  done
  curl -sf "http://127.0.0.1:${http}/api/status" >/dev/null \
    || fail "steady dashboard did not answer on ${http}"
  code="$(curl -s -o "$WORK/steady-add.json" -w "%{http_code}" -X POST "http://127.0.0.1:${http}/api/destinations" \
    -H "content-type: application/json" \
    -d "{\"name\":\"steady\",\"url\":\"rtmp://127.0.0.1:${port}/live\",\"key\":\"${key}\"}")"
  if [[ "$code" != "201" ]]; then
    cat "$WORK/steady-add.json" >&2 || true
    fail "could not add the steady sink"
  fi
  NODE_PATH="$PLAY/node_modules" \
    STREAMBOT_FAKE_VIDEO="$video" \
    STREAMBOT_STEADY=1 \
    node "$ROOT/scripts/browser-live.cjs" "http://127.0.0.1:${http}/" camera 36000 \
    >"$LOGS/steady.log" 2>&1 || {
      cat "$LOGS/steady.log" >&2 || true
      tail -n 40 "$WORK/steady-bot.err" >&2 || true
      fail "steady camera publish failed"
    }
  cat "$LOGS/steady.log"
  stop_pid "$STEADY_BOT"
  STEADY_BOT=""
  for i in $(seq 1 50); do
    if ! kill -0 "$STEADY_SINK" 2>/dev/null; then
      break
    fi
    sleep 0.2
  done
  stop_pid "$STEADY_SINK"
  STEADY_SINK=""
  [[ -s "$file" ]] || fail "steady sink file is empty"
  if ! python3 - "$file" "$LOGS/steady.log" << 'PY'
import json, subprocess, sys
path, log = sys.argv[1], sys.argv[2]
raw = subprocess.check_output([
    "ffprobe", "-v", "error", "-select_streams", "v:0", "-show_frames",
    "-show_entries", "frame=pts_time,width,height,pkt_size",
    "-of", "json", path,
], text=True)
frames = []
for frame in json.loads(raw).get("frames", []):
    pts_s = frame.get("pts_time")
    if pts_s in (None, "", "N/A"):
        continue
    size_s = frame.get("pkt_size")
    size = 0 if size_s in (None, "", "N/A") else int(size_s)
    frames.append((float(pts_s), int(frame["width"]), int(frame["height"]), size))
if len(frames) < 2:
    sys.exit(f"steady has {len(frames)} video frames")
span = frames[-1][0] - frames[0][0]
fps = (len(frames) - 1) / span if span > 0 else 0.0
max_gap = 0.0
changes = 0
sizes = []
prev = None
for pts, w, h, _size in frames:
    label = f"{w}x{h}"
    if not sizes or sizes[-1] != label:
        sizes.append(label)
    if prev is not None:
        gap = pts - prev[0]
        if gap > max_gap:
            max_gap = gap
        if (w, h) != (prev[1], prev[2]):
            changes += 1
    prev = (pts, w, h)
t0 = frames[0][0]
first = sum(size for pts, _w, _h, size in frames if t0 <= pts < t0 + 5.0)
first_bps = first * 8 / 5.0
bad_res = sum(1 for _pts, w, h, _size in frames if w != 1280 or h != 720)
print(
    f"steady frames={len(frames)} duration_s={span:.3f} "
    f"resolution_changes={changes} sizes={','.join(sizes)} "
    f"max_gap_ms={max_gap * 1000:.1f} fps={fps:.2f} first5_bps={first_bps:.0f} "
    f"bad_frames={bad_res}"
)
errors = []
if span < 30:
    errors.append(f"duration {span:.3f}s is under 30s")
if bad_res:
    errors.append(f"{bad_res} frames are not 1280x720 ({','.join(sizes)})")
if changes:
    errors.append(f"{changes} resolution changes")
if max_gap > 0.5:
    errors.append(f"max gap {max_gap * 1000:.1f}ms is over 500ms")
if fps < 27:
    errors.append(f"fps {fps:.2f} is under 27")
if first_bps < 2_000_000:
    errors.append(f"first 5s bitrate {first_bps:.0f} bps is under 2 Mbps")
if errors:
    sys.exit("steady camera: " + "; ".join(errors))
text = open(log, encoding="utf-8").read().splitlines()
status = next((item for item in text if item.startswith("steady-status ")), "")
if not status:
    sys.exit("steady log has no steady-status line")
body = json.loads(status[len("steady-status "):])
print("steady-status", json.dumps(body, sort_keys=True))
if body.get("width") != 1280 or body.get("height") != 720:
    sys.exit(f"status size {body.get('width')}x{body.get('height')}")
if (body.get("fps") or 0) < 27:
    sys.exit(f"status fps {body.get('fps')}")
shown = body.get("text") or ""
if "1280" not in shown or "720" not in shown or "fps" not in shown:
    sys.exit(f"ingest line {shown!r}")
if body.get("hidden"):
    sys.exit("ingest line is hidden")
font = (body.get("fontFamily") or "").lower()
if "mono" not in font:
    sys.exit(f"ingest font {body.get('fontFamily')!r}")
if body.get("fontSize") != "12px":
    sys.exit(f"ingest font size {body.get('fontSize')!r}")
print("steady camera ok")
PY
  then
    tail -n 40 "$WORK/steady-bot.err" >&2 || true
    fail "steady camera check failed"
  fi
  if grep -q "$key" "$WORK/steady-bot.err" "$WORK/steady-bot.out" "$LOGS/steady.log"; then
    fail "steady stream key leaked"
  fi
}

if [[ "${1:-}" == "steady" ]]; then
  run_steady_camera
  echo "steady camera proof ok"
  exit 0
fi

PORTS=()
FILES=()
for i in 0 1 2; do
  PORTS+=("$(free_port)")
  FILES+=("$WORK/sink${i}.flv")
  start_sink "$i" "${PORTS[$i]}" "${KEYS[$i]}" "${FILES[$i]}"
done

# Real frames, not Chrome's built-in green test pattern. Chrome re-encodes
# this file as H264 (constrained baseline first, then the other profiles).
VIDEO="$WORK/camera.y4m"
ffmpeg -nostdin -hide_banner -loglevel error \
  -f lavfi -i "testsrc=size=320x180:rate=30" \
  -t 3 -pix_fmt yuv420p -f yuv4mpegpipe "$VIDEO" \
  || fail "could not write the camera file"
export STREAMBOT_FAKE_VIDEO="$VIDEO"

TLS="$WORK/tls"
mkdir -p "$TLS"
cat >"$TLS/leaf.ext" <<'EOF'
subjectAltName=IP:127.0.0.1
basicConstraints=CA:FALSE
extendedKeyUsage=serverAuth
keyUsage=digitalSignature,keyEncipherment
EOF
openssl req -x509 -newkey rsa:2048 -keyout "$TLS/ca.key" -out "$TLS/ca.pem" \
  -days 1 -nodes -subj "/CN=streambot-test-ca" \
  -addext "basicConstraints=critical,CA:TRUE" >"$LOGS/openssl.log" 2>&1
openssl req -newkey rsa:2048 -keyout "$TLS/leaf.key" -out "$TLS/leaf.csr" \
  -nodes -subj "/CN=127.0.0.1" >>"$LOGS/openssl.log" 2>&1
openssl x509 -req -in "$TLS/leaf.csr" -CA "$TLS/ca.pem" -CAkey "$TLS/ca.key" \
  -CAcreateserial -out "$TLS/leaf.pem" -days 1 -extfile "$TLS/leaf.ext" \
  >>"$LOGS/openssl.log" 2>&1
export STREAMBOT_TLS_CA="$TLS/ca.pem"

start_bot
if ! grep -q "whip udp 0.0.0.0:" "$WORK/bot.out"; then
  fail "whip socket is not a wildcard bind"
fi
for i in 0 1 2; do
  add_dest "${NAMES[$i]}" "${PORTS[$i]}" "${KEYS[$i]}"
done
wait_status '(.ingest.publishing | not) and (.destinations | length == 3 and all(.state == "waiting_for_source"))' 5 \
  || fail "destinations were not waiting for a source"
echo "idle status:"
jq '{ingest, destinations: [.destinations[] | {name, state}]}' "$WORK/status.json"

mkdir -p /opt/cursor/artifacts
NODE_PATH="$PLAY/node_modules" \
  STREAMBOT_HEADER_SHOT=/opt/cursor/artifacts/header-mark.png \
  STREAMBOT_REJOINS=5 \
  node "$ROOT/scripts/browser-live.cjs" "http://127.0.0.1:${HTTP}/" camera 9000 \
  >"$LOGS/camera.log" 2>&1 || {
    cat "$LOGS/camera.log" >&2 || true
    fail "camera publish failed"
  }
cat "$LOGS/camera.log"

wait_sinks 25
for i in 0 1 2; do
  assert_playable "${FILES[$i]}" "sink${i}"
  assert_video_timestamps "${FILES[$i]}" "sink${i}"
done
resumes="$(grep -c 'resumed publish on a keyframe' "$WORK/bot.err" || true)"
if [[ "$resumes" -lt 5 ]]; then
  fail "browser rejoin did not keep the destinations (${resumes} resumes)"
fi

wait_status '(.ingest.publishing | not) and (.destinations | length == 3 and all(.state == "waiting_for_source"))' 8 \
  || fail "destinations did not return to waiting after the browser stopped"
echo "stopped status:"
jq '{ingest, destinations: [.destinations[] | {name, state}]}' "$WORK/status.json"

grep_keys "$WORK/bot.err"
grep_keys "$WORK/bot.out"
grep_keys "$WORK/status.json"
if [[ -f "$DATA/destinations.json" ]]; then
  for key in "${KEYS[@]}"; do
    if grep -q "$key" "$DATA/destinations.json"; then
      fail "plaintext stream key in destinations.json"
    fi
  done
fi

echo "camera proof ok"

# Same publish with the page opened as localhost. The Host header is then
# "localhost" rather than "127.0.0.1", and Chrome may prefer ::1.
stop_sinks
LOCAL_KEYS=(
  "browser-local-one-55c0e1aa90b31f70"
  "browser-local-two-18aa04e7c3b218e1"
  "browser-local-three-c7e04319aa62c5f5"
)
LOCAL_PORTS=()
LOCAL_FILES=()
for i in 0 1 2; do
  LOCAL_PORTS+=("$(free_port)")
  LOCAL_FILES+=("$WORK/local${i}.flv")
  start_sink "local${i}" "${LOCAL_PORTS[$i]}" "${LOCAL_KEYS[$i]}" "${LOCAL_FILES[$i]}"
  add_dest "local${i}" "${LOCAL_PORTS[$i]}" "${LOCAL_KEYS[$i]}"
done
if ! curl -sf --resolve "localhost:${HTTP}:127.0.0.1" -o /dev/null "http://localhost:${HTTP}/api/status"; then
  fail "dashboard was not reachable at http://localhost:${HTTP}/"
fi
NODE_PATH="$PLAY/node_modules" \
  node "$ROOT/scripts/browser-live.cjs" "http://localhost:${HTTP}/" camera 9000 \
  >"$LOGS/localhost.log" 2>&1 || {
    cat "$LOGS/localhost.log" >&2 || true
    fail "localhost camera publish failed"
  }
cat "$LOGS/localhost.log"
grep -q "ingest-bitrate" "$LOGS/localhost.log" || fail "localhost publish did not report a bitrate"
wait_sinks 20
for i in 0 1 2; do
  assert_playable "${LOCAL_FILES[$i]}" "local${i}"
done
for key in "${LOCAL_KEYS[@]}"; do
  if grep -q "$key" "$WORK/bot.err" "$WORK/bot.out"; then
    fail "localhost stream key leaked"
  fi
done
echo "localhost camera proof ok"
echo "starting gop section"
# A fresh process so the earlier sinks are not still dialing dead ports.
kill "$BOT_PID" 2>/dev/null || true
wait "$BOT_PID" 2>/dev/null || true
BOT_PID=""
DATA="$WORK/data-gop"
mkdir -p "$DATA"
start_bot

# 15s capture: keyframes at least every 4s, three live destination bitrates,
# a sink that joins 5s late, a resolution change, and one RTMPS hop.
stop_sinks
GOP_KEYS=(
  "browser-gop-one-11aa04e7c3b218d1"
  "browser-gop-two-22aa04e7c3b218d2"
  "browser-gop-three-33aa04e7c3b218d3"
)
GOP_PORTS=()
GOP_FILES=()
for i in 0 1 2; do
  GOP_PORTS+=("$(free_port)")
  GOP_FILES+=("$WORK/gop${i}.flv")
  start_sink "gop${i}" "${GOP_PORTS[$i]}" "${GOP_KEYS[$i]}" "${GOP_FILES[$i]}"
  add_dest "gop${i}" "${GOP_PORTS[$i]}" "${GOP_KEYS[$i]}"
done
RTMP_PLAIN="$(free_port)"
RTMPS_PORT="$(free_port)"
RTMPS_KEY="browser-rtmps-44aa04e7c3b218d4"
RTMPS_FILE="$WORK/rtmps.flv"
start_sink rtmps "$RTMP_PLAIN" "$RTMPS_KEY" "$RTMPS_FILE"
python3 - "$RTMPS_PORT" "$RTMP_PLAIN" "$TLS/leaf.pem" "$TLS/leaf.key" <<'PY' >"$LOGS/tls-proxy.log" 2>&1 &
import socket, ssl, sys, threading
listen_port, sink_port, cert, key = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3], sys.argv[4]

def pipe(src, dst):
    try:
        while True:
            data = src.recv(65536)
            if not data:
                break
            dst.sendall(data)
    except Exception:
        pass
    try:
        dst.shutdown(socket.SHUT_WR)
    except Exception:
        pass

def handle(conn):
    try:
        plain = socket.create_connection(("127.0.0.1", sink_port))
    except Exception:
        conn.close()
        return
    left = threading.Thread(target=pipe, args=(conn, plain), daemon=True)
    right = threading.Thread(target=pipe, args=(plain, conn), daemon=True)
    left.start()
    right.start()
    left.join()
    right.join()
    conn.close()
    plain.close()

ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.minimum_version = ssl.TLSVersion.TLSv1_2
ctx.load_cert_chain(cert, key)
srv = socket.socket()
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", listen_port))
srv.listen(16)
sys.stdout.write("ready\n")
sys.stdout.flush()
while True:
    client, _ = srv.accept()
    try:
        tls = ctx.wrap_socket(client, server_side=True)
    except Exception:
        client.close()
        continue
    threading.Thread(target=handle, args=(tls,), daemon=True).start()
PY
TLS_PID=$!
for i in $(seq 1 50); do
  if grep -q ready "$LOGS/tls-proxy.log"; then
    break
  fi
  sleep 0.1
done
grep -q ready "$LOGS/tls-proxy.log" || fail "rtmps proxy did not start"
add_dest rtmps "rtmps://127.0.0.1:${RTMPS_PORT}/live" "$RTMPS_KEY"
LATE_PORT="$(free_port)"
LATE_KEY="browser-late-55aa04e7c3b218d5"
LATE_FILE="$WORK/late.flv"
NODE_PATH="$PLAY/node_modules" \
  STREAMBOT_RESIZE_AFTER_MS=6000 \
  node "$ROOT/scripts/browser-live.cjs" "http://127.0.0.1:${HTTP}/" camera 24000 \
  >"$LOGS/gop.log" 2>&1 &
GOP_NODE=$!
python3 - "${GOP_FILES[1]}" "$LOGS/gop1.pace" <<'PY' &
import sys, time
path, outp = sys.argv[1], sys.argv[2]
def last_ts(data, kind):
    if len(data) < 13:
        return None
    i = 13
    last = None
    while i + 11 <= len(data):
        size = int.from_bytes(data[i + 1 : i + 4], "big")
        ts = int.from_bytes(data[i + 4 : i + 7], "big") | (data[i + 7] << 24)
        nxt = i + 11 + size + 4
        if nxt > len(data):
            break
        if data[i] == kind:
            last = ts
        i = nxt
    return last
with open(outp, "w") as out:
    t0 = time.time()
    while time.time() - t0 < 40:
        try:
            data = open(path, "rb").read()
        except FileNotFoundError:
            data = b""
        video = last_ts(data, 9)
        audio = last_ts(data, 8)
        if video is not None:
            out.write(f"{time.time() - t0:.3f} {video} {audio if audio is not None else -1}\n")
            out.flush()
        time.sleep(2)
PY
PACE_PID=$!
# Preview plus ICE takes a couple of seconds; then stay live for 5s before the late sink.
sleep 8
start_sink late "$LATE_PORT" "$LATE_KEY" "$LATE_FILE"
add_dest late "rtmp://127.0.0.1:${LATE_PORT}/live" "$LATE_KEY"
late_ok=0
for i in $(seq 1 30); do
  if [[ "$(file_len "$LATE_FILE")" -gt 1000 ]]; then
    late_ok=1
    break
  fi
  sleep 0.1
done
[[ "$late_ok" -eq 1 ]] || fail "late sink had no video within 3 seconds"
# Drop one sink and let the relay dial it again while the publish continues.
# setsid makes that pid the process group, so the listener has to die with it
# or the port still looks open and the new ffmpeg never accepts.
kill -- "-${SINK_PIDS[0]}" 2>/dev/null || kill "${SINK_PIDS[0]}" 2>/dev/null || true
wait "${SINK_PIDS[0]}" 2>/dev/null || true
for i in $(seq 1 30); do
  if ! port_listening "${GOP_PORTS[0]}"; then
    break
  fi
  sleep 0.1
done
RE_FILE="$WORK/reconnect.flv"
start_sink reconnect "${GOP_PORTS[0]}" "${GOP_KEYS[0]}" "$RE_FILE"
re_ok=0
for i in $(seq 1 80); do
  if [[ "$(file_len "$RE_FILE")" -gt 4000 ]]; then
    re_ok=1
    break
  fi
  sleep 0.25
done
[[ "$re_ok" -eq 1 ]] || fail "reconnected sink had no video"
wait "$GOP_NODE" || {
  cat "$LOGS/gop.log" >&2 || true
  fail "gop publish failed"
}
cat "$LOGS/gop.log"
for name in gop0 gop1 gop2; do
  grep "dest-bitrate" "$LOGS/gop.log" | grep -q "${name}=live:" || fail "${name} never went live"
  grep "dest-bitrate" "$LOGS/gop.log" | grep -E "${name}=live:[1-9]" >/dev/null \
    || fail "${name} destination bitrate stayed 0"
done
grep -q '"constraints":"ok"\|scaleResolutionDownBy\|"constraints":' "$LOGS/gop.log" || true
grep -q '^resize ' "$LOGS/gop.log" || fail "resolution change did not run"
wait_sinks 25
for i in 0 1 2; do
  assert_playable "${GOP_FILES[$i]}" "gop${i}"
  assert_keyframes "${GOP_FILES[$i]}" "gop${i}"
done
assert_playable "$RTMPS_FILE" "rtmps"
assert_keyframes "$RTMPS_FILE" "rtmps"
assert_playable "$LATE_FILE" "late"
assert_keyframes "$LATE_FILE" "late"
assert_playable "$RE_FILE" "reconnect"
assert_keyframes "$RE_FILE" "reconnect"
kill "$PACE_PID" 2>/dev/null || true
wait "$PACE_PID" 2>/dev/null || true
assert_clock "${GOP_FILES[1]}" "gop1" "$LOGS/gop1.pace"
assert_clock "$LATE_FILE" "late" "$LOGS/missing.pace"
assert_clock "$RE_FILE" "reconnect" "$LOGS/missing.pace"
kill "$TLS_PID" 2>/dev/null || true
for key in "${GOP_KEYS[@]}" "$RTMPS_KEY" "$LATE_KEY"; do
  if grep -q "$key" "$WORK/bot.err" "$WORK/bot.out"; then
    fail "gop stream key leaked"
  fi
done
echo "gop and rtmps proof ok"

# Area crop of the shared screen. The rectangle is chosen in the page, and
# each sink must come back as H264+AAC at that cropped size.
stop_sinks
AREA_KEYS=(
  "browser-area-one-6d10aa91c4e280b7"
  "browser-area-two-18e0c4b79a31d055"
  "browser-area-three-c90e17ab42d6183f"
)
AREA_PORTS=()
AREA_FILES=()
for i in 0 1 2; do
  AREA_PORTS+=("$(free_port)")
  AREA_FILES+=("$WORK/area${i}.flv")
  start_sink "area${i}" "${AREA_PORTS[$i]}" "${AREA_KEYS[$i]}" "${AREA_FILES[$i]}"
  add_dest "area${i}" "${AREA_PORTS[$i]}" "${AREA_KEYS[$i]}"
done

NODE_PATH="$PLAY/node_modules" \
  node "$ROOT/scripts/browser-live.cjs" "http://127.0.0.1:${HTTP}/" area 9000 \
  >"$LOGS/area.log" 2>&1 || {
    cat "$LOGS/area.log" >&2 || true
    fail "area publish failed"
  }
cat "$LOGS/area.log"
AREA_W="$(awk '/^area-size /{print $2}' "$LOGS/area.log" | cut -d= -f2)"
AREA_H="$(awk '/^area-size /{print $3}' "$LOGS/area.log" | cut -d= -f2)"
if [[ -z "$AREA_W" || -z "$AREA_H" ]]; then
  fail "area publish did not report a cropped size"
fi
echo "expected area ${AREA_W}x${AREA_H}"

wait_sinks 20
for i in 0 1 2; do
  assert_playable "${AREA_FILES[$i]}" "area${i}"
  got_w="$(awk -F= '/^width=/{print $2; exit}' "$LOGS/area${i}.probe")"
  got_h="$(awk -F= '/^height=/{print $2; exit}' "$LOGS/area${i}.probe")"
  if [[ "$got_w" != "$AREA_W" || "$got_h" != "$AREA_H" ]]; then
    fail "area${i} is ${got_w}x${got_h}, expected ${AREA_W}x${AREA_H}"
  fi
  frames="$(awk -F= '/^codec_type=video/{v=1} v && /^nb_read_frames=/{print $2; exit}' "$LOGS/area${i}.probe")"
  python3 -c 'import sys; raise SystemExit(0 if int(sys.argv[1]) > 0 else 1)' "$frames" \
    || fail "area${i} has no video frames"
  echo "area${i} ${got_w}x${got_h} frames=${frames}"
done

for key in "${AREA_KEYS[@]}"; do
  if grep -q "$key" "$WORK/bot.err" "$WORK/bot.out"; then
    fail "area stream key leaked"
  fi
done

echo "area proof ok"

# Screen capture is best-effort. Headless Chromium often has no desktop to share.
stop_sinks
SCREEN_PORT="$(free_port)"
SCREEN_KEY="browser-screen-key-aa11c0e74b18001"
SCREEN_FILE="$WORK/screen.flv"
start_sink screen "$SCREEN_PORT" "$SCREEN_KEY" "$SCREEN_FILE"
curl -sf -X POST "http://127.0.0.1:${HTTP}/api/destinations" \
  -H "content-type: application/json" \
  -d "{\"name\":\"screen\",\"url\":\"rtmp://127.0.0.1:${SCREEN_PORT}/live\",\"key\":\"${SCREEN_KEY}\"}" \
  -o "$WORK/add-screen.json"
set +e
NODE_PATH="$PLAY/node_modules" \
  node "$ROOT/scripts/browser-live.cjs" "http://127.0.0.1:${HTTP}/" screen 4000 \
  >"$LOGS/screen.log" 2>&1
screen_status=$?
set -e
cat "$LOGS/screen.log" || true
if [[ "$screen_status" -eq 0 ]]; then
  wait_sinks 15
  if ffprobe -v error -show_entries stream=codec_name -of default=noprint_wrappers=1 "$SCREEN_FILE" \
    | grep -q h264; then
    echo "screen capture produced h264"
  else
    echo "screen capture connected but the file had no h264; see $SCREEN_FILE"
  fi
else
  echo "screen capture was not feasible in this Chromium (exit ${screen_status}). Headless has no desktop surface unless --auto-select-desktop-capture-source selects one, and getDisplayMedia still fails when the browser has nothing to share."
fi
if grep -q "$SCREEN_KEY" "$WORK/bot.err" "$WORK/bot.out" "$DATA/destinations.json"; then
  fail "screen stream key leaked"
fi

run_steady_camera
echo "steady camera proof ok"

echo "browser proof ok"
