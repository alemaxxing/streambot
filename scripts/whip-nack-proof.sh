#!/usr/bin/env bash
# The answer must carry H264 RTX, and a short lossy publish must make Chrome
# report nackCount > 0. Loss is a UDP preload: this kernel has no sch_netem.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

for cmd in cargo ffmpeg gcc curl python3 node npm; do
  command -v "$cmd" >/dev/null || { echo "missing $cmd" >&2; exit 1; }
done

if [[ ! -x "$ROOT/target/release/streambot" ]]; then
  cargo build --release
fi
BIN="$ROOT/target/release/streambot"

WORK="$(mktemp -d /tmp/streambot-whip-nack.XXXXXX)"
gcc -shared -fPIC -O2 -o "$WORK/netem.so" "$ROOT/scripts/udp-netem.c" -ldl

PLAY="${PLAYWRIGHT_DIR:-$ROOT/target/browser-proof-npm}"
if ! node -e 'require(process.argv[1])' "$PLAY/node_modules/playwright" >/dev/null 2>&1; then
  mkdir -p "$PLAY"
  npm install --prefix "$PLAY" playwright
fi
npx --prefix "$PLAY" playwright install chromium

VIDEO="$WORK/camera.y4m"
ffmpeg -nostdin -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=1280x720:rate=30" \
  -t 4 -pix_fmt yuv420p -f yuv4mpegpipe "$VIDEO"

HTTP="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')"
INGEST="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')"
mkdir -p "$WORK/data"

cleanup() {
  if [[ -n "${NODE_PID:-}" ]]; then kill "$NODE_PID" 2>/dev/null || true; wait "$NODE_PID" 2>/dev/null || true; fi
  if [[ -n "${BOT_PID:-}" ]]; then kill "$BOT_PID" 2>/dev/null || true; wait "$BOT_PID" 2>/dev/null || true; fi
}
trap cleanup EXIT

NETEM_LOSS_PCT=10 NETEM_DELAY_MS=0 NETEM_JITTER_MS=0 \
  LD_PRELOAD="$WORK/netem.so" \
  STREAMBOT_WHIP_UDP=127.0.0.1:0 STREAMBOT_WHIP_IP=127.0.0.1 \
  "$BIN" --listen "127.0.0.1:${INGEST}" --http "127.0.0.1:${HTTP}" --data-dir "$WORK/data" \
  >"$WORK/bot.out" 2>"$WORK/bot.err" &
BOT_PID=$!

for _ in $(seq 1 50); do
  if curl -sf "http://127.0.0.1:${HTTP}/api/status" >/dev/null; then
    break
  fi
  if ! kill -0 "$BOT_PID" 2>/dev/null; then
    echo "streambot exited" >&2
    cat "$WORK/bot.err" >&2
    exit 1
  fi
  sleep 0.1
done

NODE_PATH="$PLAY/node_modules" STREAMBOT_FAKE_VIDEO="$VIDEO" STREAMBOT_REQUIRE_NACK=1 \
  node "$ROOT/scripts/whip-nack-browser.cjs" "http://127.0.0.1:${HTTP}/" 8000 \
  >"$WORK/browser.log" 2>&1 || true

echo "===== browser ====="
cat "$WORK/browser.log"
echo "===== bot ====="
tail -n 30 "$WORK/bot.err"

if ! grep -E '^ANSWER a=rtpmap:[0-9]+ rtx/90000$' "$WORK/browser.log" >/dev/null; then
  echo "answer has no H264 RTX" >&2
  exit 1
fi
if ! grep -E '^ANSWER a=fmtp:[0-9]+ apt=[0-9]+$' "$WORK/browser.log" >/dev/null; then
  echo "answer RTX has no apt" >&2
  exit 1
fi
if ! grep -E '^RESULT nack=[1-9][0-9]* rtx=[0-9]+$' "$WORK/browser.log" >/dev/null; then
  echo "nackCount did not rise under loss" >&2
  exit 1
fi
echo "whip nack proof ok"
