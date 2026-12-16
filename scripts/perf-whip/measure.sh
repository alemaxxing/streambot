#!/usr/bin/env bash
# Five-run WHIP check: clean 720p30, then 1% and 3% loss with 50 ms ± 50 ms jitter.
# Builds scripts/udp-netem.c because this kernel has no sch_netem.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
if [[ ! -x "$ROOT/target/release/streambot" ]]; then
  cargo build --release
fi
gcc -shared -fPIC -O2 -o "$ROOT/scripts/perf-whip/netem.so" "$ROOT/scripts/udp-netem.c" -ldl
OUT="${1:-/tmp/whip-after}"
mkdir -p "$OUT"
VID="${STREAMBOT_FAKE_VIDEO:-/tmp/whip-media/stamp-1280x720.y4m}"
if [[ ! -f "$VID" ]]; then
  mkdir -p "$(dirname "$VID")"
  ffmpeg -nostdin -hide_banner -loglevel error \
    -f lavfi -i "testsrc2=size=1280x720:rate=30:duration=6" \
    -pix_fmt yuv420p -f yuv4mpegpipe "$VID"
fi
PY="$ROOT/scripts/perf-whip/run_case.py"
BIN="$ROOT/target/release/streambot"
for i in 0 1 2 3 4; do
  python3 "$PY" --label "clean-r$i" --video "$VID" --width 1280 --height 720 \
    --bin "$BIN" --lock-res --hold-ms 20000 --stamp \
    --out "$OUT/clean-r$i.json" --work "/tmp/whip-runs/after-clean-r$i"
done
for loss in 1 3; do
  for i in 0 1 2 3 4; do
    python3 "$PY" --label "loss${loss}-r$i" --video "$VID" --width 1280 --height 720 \
      --bin "$BIN" --lock-res --hold-ms 60000 --loss "$loss" --delay-ms 50 --jitter-ms 50 --grey \
      --out "$OUT/loss${loss}-r$i.json" --work "/tmp/whip-runs/after-loss${loss}-r$i"
  done
done
echo "measure done"
