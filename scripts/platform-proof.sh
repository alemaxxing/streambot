#!/usr/bin/env bash
# Camera publish with the mic off must still put AAC-LC 48 kHz stereo on the
# sink, and the sender must ask for 720p30 at 3.5 Mbps.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

for cmd in cargo ffmpeg ffprobe curl python3 node npm; do
  command -v "$cmd" >/dev/null || { echo "missing $cmd" >&2; exit 1; }
done

if [[ ! -x "$ROOT/target/release/streambot" ]]; then
  cargo build --release
fi
BIN="$ROOT/target/release/streambot"

WORK="$(mktemp -d /tmp/streambot-platform.XXXXXX)"
PLAY="${PLAYWRIGHT_DIR:-$ROOT/target/browser-proof-npm}"
if ! node -e 'require(process.argv[1])' "$PLAY/node_modules/playwright" >/dev/null 2>&1; then
  mkdir -p "$PLAY"
  npm install --prefix "$PLAY" playwright
fi
npx --prefix "$PLAY" playwright install chromium

VIDEO="$WORK/camera.y4m"
ffmpeg -nostdin -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=1280x720:rate=30" \
  -t 3 -pix_fmt yuv420p -f yuv4mpegpipe "$VIDEO"

free_port() {
  python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()'
}
HTTP="$(free_port)"
INGEST="$(free_port)"
SINK="$(free_port)"
mkdir -p "$WORK/data"
FLV="$WORK/sink.flv"

# A static ffmpeg can ignore SIGINT while a socket is open. Do not wait forever.
stop_one() {
  local pid=$1 i
  [[ -n "$pid" ]] || return 0
  kill "$pid" 2>/dev/null || true
  for i in 1 2 3 4 5; do
    if ! kill -0 "$pid" 2>/dev/null; then
      wait "$pid" 2>/dev/null || true
      return 0
    fi
    sleep 0.2
  done
  kill -KILL "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
}

cleanup() {
  stop_one "${NODE_PID:-}"
  stop_one "${SINK_PID:-}"
  stop_one "${BOT_PID:-}"
  NODE_PID=""
  SINK_PID=""
  BOT_PID=""
}
trap cleanup EXIT

ffmpeg -nostdin -hide_banner -loglevel warning -listen 1 -i "rtmp://127.0.0.1:${SINK}/live/platform-key" \
  -c copy -y "$FLV" >"$WORK/sink.log" 2>&1 &
SINK_PID=$!

STREAMBOT_WHIP_UDP=127.0.0.1:0 STREAMBOT_WHIP_IP=127.0.0.1 \
  "$BIN" --listen "127.0.0.1:${INGEST}" --http "127.0.0.1:${HTTP}" --data-dir "$WORK/data" \
  >"$WORK/bot.out" 2>"$WORK/bot.err" &
BOT_PID=$!

for _ in $(seq 1 50); do
  if curl -sf "http://127.0.0.1:${HTTP}/api/status" >/dev/null; then
    break
  fi
  sleep 0.1
done

curl -sf -X POST "http://127.0.0.1:${HTTP}/api/destinations" \
  -H 'content-type: application/json' \
  -d "{\"name\":\"platform\",\"url\":\"rtmp://127.0.0.1:${SINK}/live\",\"key\":\"platform-key\"}" \
  >/dev/null

NODE_PATH="$PLAY/node_modules" STREAMBOT_FAKE_VIDEO="$VIDEO" STREAMBOT_MIC=0 STREAMBOT_SETTINGS=1 \
  node "$ROOT/scripts/whip-nack-browser.cjs" "http://127.0.0.1:${HTTP}/" 6000 \
  >"$WORK/browser.log" 2>&1 || true

echo "===== browser ====="
cat "$WORK/browser.log"

python3 - "$WORK/browser.log" << 'PY'
import json, sys
text = open(sys.argv[1], encoding="utf-8").read().splitlines()
line = next(l for l in text if l.startswith("SETTINGS "))
body = json.loads(line[len("SETTINGS "):])
assert body["maxBitrate"] == 3500000, body
assert body["askedMaxBitrate"] == 3500000, body
assert body["askedScaleResolutionDownBy"] == 1, body
assert body["scaleResolutionDownBy"] == 1, body
assert body["contentHint"] == "motion", body
assert body["degradationPreference"] == "maintain-resolution", body
assert body["width"] == 1280 and body["height"] == 720, body
answers = [line[len("ANSWER "):] for line in text if line.startswith("ANSWER ")]
pinned = [
    line for line in answers
    if "x-google-start-bitrate=3000" in line
    and "x-google-min-bitrate=300" in line
    and "x-google-max-bitrate=3500" in line
]
assert any("transport-cc" in line for line in answers), answers
assert pinned, answers
assert all("apt=" not in line for line in pinned), pinned
print("sender settings ok", body)
PY

# Close the bot so the sink is not held open, then stop ffmpeg.
sleep 0.5
stop_one "${BOT_PID:-}"
BOT_PID=""
stop_one "${SINK_PID:-}"
SINK_PID=""

ffprobe -v error -show_streams -of json "$FLV" >"$WORK/probe.json"
python3 - "$WORK/probe.json" << 'PY'
import json, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
audio = next(s for s in data["streams"] if s.get("codec_type") == "audio")
assert audio["codec_name"] == "aac", audio
assert audio["sample_rate"] == "48000", audio
assert audio.get("channels") == 2, audio
print("silent aac ok", audio["codec_name"], audio["sample_rate"], audio["channels"])
PY
echo "platform proof ok"
