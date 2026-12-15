#!/usr/bin/env bash
# Prove streambot v1 against a release binary: fan-out, reconnect, live toggle,
# RTMPS with STREAMBOT_TLS_CA, and that stream keys stay out of logs, API
# responses, SSE, and the data directory. Restart and relay again to show the
# encrypted store still has the keys.
#
# Docker (README walk) is a separate run. Its logs are scanned the same way
# and written up in docs/v1-proof.md.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

WORK="$(mktemp -d /tmp/streambot-v1-proof.XXXXXX)"
EVID="$WORK/evid"
LOGS="$WORK/logs"
mkdir -p "$EVID" "$LOGS"

BOT_PID=""
PUB_PID=""
PROXY_PID=""
SINK_PIDS=()

fail() {
  echo "FAIL: $*" >&2
  local f
  for f in "$WORK"/bot-*.out "$WORK"/bot-*.err "$LOGS"/*.log; do
    [[ -f "$f" ]] || continue
    echo "===== $f =====" >&2
    tail -n 30 "$f" >&2 || true
  done
  echo "work dir: $WORK" >&2
  exit 1
}

cleanup() {
  if [[ -n "$PUB_PID" ]]; then
    kill -INT "$PUB_PID" 2>/dev/null || true
    wait "$PUB_PID" 2>/dev/null || true
    PUB_PID=""
  fi
  if [[ -n "$PROXY_PID" ]]; then
    kill "$PROXY_PID" 2>/dev/null || true
    wait "$PROXY_PID" 2>/dev/null || true
    PROXY_PID=""
  fi
  local pid
  for pid in "${SINK_PIDS[@]:-}"; do
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  SINK_PIDS=()
  if [[ -n "$BOT_PID" ]]; then
    kill "$BOT_PID" 2>/dev/null || true
    wait "$BOT_PID" 2>/dev/null || true
    BOT_PID=""
  fi
}
trap cleanup EXIT

for cmd in cargo ffmpeg ffprobe curl jq python3 openssl; do
  command -v "$cmd" >/dev/null || fail "missing $cmd"
done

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

wait_file() {
  local file=$1 min=$2 limit=$3
  local start=$SECONDS
  while (( SECONDS - start < limit )); do
    if (( $(file_len "$file") >= min )); then
      return 0
    fi
    sleep 0.2
  done
  fail "$file stayed at $(file_len "$file") bytes"
}

note_api() {
  cat "$1" >>"$EVID/api-body.txt"
  printf '\n' >>"$EVID/api-body.txt"
}

start_bot() {
  local tag=$1 data=$2
  shift 2
  local out="$WORK/bot-${tag}.out"
  local err="$WORK/bot-${tag}.err"
  # Remaining args are extra env assignments (KEY=VALUE).
  env "$@" "$BIN" \
    --listen "127.0.0.1:${INGEST}" \
    --http "127.0.0.1:${HTTP}" \
    --data-dir "$data" \
    >"$out" 2>"$err" &
  BOT_PID=$!
  local i
  for i in $(seq 1 50); do
    if curl -sf "http://127.0.0.1:${HTTP}/api/status" -o "$WORK/status.json"; then
      note_api "$WORK/status.json"
      return 0
    fi
    if ! kill -0 "$BOT_PID" 2>/dev/null; then
      fail "streambot exited before the dashboard answered"
    fi
    sleep 0.1
  done
  fail "dashboard did not answer on ${HTTP}"
}

stop_bot() {
  if [[ -n "$BOT_PID" ]]; then
    kill "$BOT_PID" 2>/dev/null || true
    wait "$BOT_PID" 2>/dev/null || true
    BOT_PID=""
  fi
}

start_sink() {
  local name=$1 port=$2 key=$3 file=$4
  local log="$LOGS/sink-${name}.log"
  local try pid
  for try in 1 2 3 4 5 6 7 8; do
    ffmpeg -nostdin -hide_banner -loglevel warning \
      -timeout 180 \
      -listen 1 \
      -tcp_nodelay 1 \
      -i "rtmp://127.0.0.1:${port}/live/${key}" \
      -c copy \
      -flush_packets 1 \
      -y "$file" >"$log" 2>&1 &
    pid=$!
    sleep 0.3
    if kill -0 "$pid" 2>/dev/null && port_listening "$port"; then
      SINK_PID=$pid
      SINK_PIDS+=("$pid")
      return 0
    fi
    wait "$pid" 2>/dev/null || true
  done
  echo "----- $log -----" >&2
  cat "$log" >&2 || true
  fail "sink ${name} did not listen on ${port}"
}

stop_sink_pid() {
  local pid=$1
  local kept=() one
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  for one in "${SINK_PIDS[@]:-}"; do
    if [[ -n "$one" && "$one" != "$pid" ]]; then
      kept+=("$one")
    fi
  done
  if ((${#kept[@]})); then
    SINK_PIDS=("${kept[@]}")
  else
    SINK_PIDS=()
  fi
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

# Reap sinks that exit on their own after the publisher closes.
# Anything still running is left for stop_sinks.
wait_sinks() {
  local limit=$1
  local start=$SECONDS pid state
  for pid in "${SINK_PIDS[@]:-}"; do
    [[ -n "$pid" ]] || continue
    while kill -0 "$pid" 2>/dev/null; do
      state="$(ps -o stat= -p "$pid" 2>/dev/null || true)"
      state="${state// /}"
      if [[ -z "$state" || "$state" == Z* ]]; then
        break
      fi
      if (( SECONDS - start >= limit )); then
        return 0
      fi
      sleep 0.2
    done
    wait "$pid" 2>/dev/null || true
  done
}

start_publisher() {
  local seconds=$1 log=$2
  ffmpeg -nostdin -hide_banner -loglevel warning \
    -re \
    -f lavfi -i "testsrc=size=640x360:rate=30" \
    -f lavfi -i "sine=frequency=440:sample_rate=44100" \
    -t "$seconds" \
    -map 0:v:0 -map 1:a:0 \
    -c:v libx264 -pix_fmt yuv420p -preset ultrafast -tune zerolatency -g 30 \
    -c:a aac -ar 44100 -ac 2 -b:a 128k \
    -f flv "rtmp://127.0.0.1:${INGEST}/live/live" \
    >"$log" 2>&1 &
  PUB_PID=$!
}

wait_publisher() {
  local limit=$1
  local start=$SECONDS status
  while kill -0 "$PUB_PID" 2>/dev/null; do
    if (( SECONDS - start >= limit )); then
      kill -INT "$PUB_PID" 2>/dev/null || true
      wait "$PUB_PID" 2>/dev/null || true
      PUB_PID=""
      fail "publisher still running after ${limit}s"
    fi
    sleep 0.2
  done
  status=0
  wait "$PUB_PID" || status=$?
  PUB_PID=""
  if [[ "$status" -ne 0 ]]; then
    fail "ffmpeg publish exited ${status}"
  fi
}

wait_filter() {
  local timeout=$1 filter=$2
  local start=$SECONDS
  while (( SECONDS - start < timeout )); do
    if curl -sf "http://127.0.0.1:${HTTP}/api/status" -o "$WORK/status.json"; then
      if jq -e "$filter" "$WORK/status.json" >/dev/null; then
        note_api "$WORK/status.json"
        return 0
      fi
    fi
    sleep 0.2
  done
  echo "status never matched: $filter" >&2
  cat "$WORK/status.json" >&2 || true
  return 1
}

show_status() {
  jq '{relaying, ingest, destinations: [.destinations[] | {name, state, enabled, bitrate, key_set, url, last_error}]}' \
    "$WORK/status.json"
}

assert_playable() {
  local file=$1 label=$2
  local probe dur
  probe="$(ffprobe -v error \
    -show_entries stream=codec_name,codec_type:format=duration \
    -of default=noprint_wrappers=1 \
    "$file" 2>&1)" || fail "$label ffprobe failed: $probe"
  echo "$label ffprobe:"
  echo "$probe"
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
  python3 -c 'import sys; raise SystemExit(0 if float(sys.argv[1]) > 3 else 1)' "$dur" \
    || fail "$label duration ${dur}s is not more than a few seconds"
  ffmpeg -nostdin -v error -i "$file" -f null - >"$LOGS/decode-$(basename "$file").log" 2>&1 \
    || fail "$label is not playable ($(cat "$LOGS/decode-$(basename "$file").log"))"
  echo "$label duration=${dur}s playable bytes=$(file_len "$file")"
}

assert_continuous() {
  local file=$1 label=$2
  local report
  if ! report="$(ffprobe -v error -select_streams v:0 -show_entries packet=pts_time -of csv=p=0 "$file" \
    | python3 -c '
import sys
prev = None
count = 0
max_gap = 0.0
for line in sys.stdin:
    field = line.strip().split(",")[0]
    if not field or field == "N/A":
        continue
    pts = float(field)
    if prev is not None:
        gap = pts - prev
        if gap < -0.001:
            print(f"timestamp went backwards by {-gap:.3f}s at {pts:.3f}")
            sys.exit(1)
        if gap >= 1.0:
            print(f"video timestamp gap {gap:.3f}s at {pts:.3f}")
            sys.exit(1)
        if gap > max_gap:
            max_gap = gap
    prev = pts
    count += 1
if count <= 60:
    print(f"only {count} video packets")
    sys.exit(1)
end = 0 if prev is None else prev
print(f"packets={count} max_gap={max_gap:.3f}s end={end:.3f}s")
')"; then
    fail "$label timestamps: ${report:-ffprobe failed}"
  fi
  echo "$label continuous ${report}"
}

add_dest() {
  local name=$1 url=$2 key=$3 outfile=$4
  local code
  code="$(curl -sS -o "$outfile" -w '%{http_code}' \
    -X POST "http://127.0.0.1:${HTTP}/api/destinations" \
    -H 'content-type: application/json' \
    -d "{\"name\":\"${name}\",\"url\":\"${url}\",\"key\":\"${key}\"}")"
  note_api "$outfile"
  if [[ "$code" != "201" ]]; then
    cat "$outfile" >&2
    fail "add ${name} returned ${code}"
  fi
}

capture_sse() {
  local out=$1 seconds=$2
  curl -sS -N --max-time "$seconds" \
    -H 'Accept: text/event-stream' \
    "http://127.0.0.1:${HTTP}/api/events" >"$out" 2>"$LOGS/sse.err" || true
  cat "$out" >>"$EVID/sse.txt"
  printf '\n' >>"$EVID/sse.txt"
  grep -q 'data:' "$out" || fail "SSE stream was empty"
}

scan_file() {
  local label=$1 file=$2
  local key hits=0 n
  if [[ ! -f "$file" ]]; then
    echo "$label: missing"
    return 0
  fi
  for key in "${KEYS[@]}"; do
    n="$(grep -a -F -o -c -- "$key" "$file" || true)"
    n="${n:-0}"
    hits=$((hits + n))
  done
  echo "$label bytes=$(wc -c <"$file") hits=${hits}"
  if [[ "$hits" -ne 0 ]]; then
    return 1
  fi
}

echo "building release binary"
if ! cargo build --release >"$LOGS/cargo-build.log" 2>&1; then
  tail -n 40 "$LOGS/cargo-build.log" >&2
  fail "cargo build --release failed"
fi
echo "cargo build --release: ok"
BIN="$ROOT/target/release/streambot"
[[ -x "$BIN" ]] || fail "release binary missing"

INGEST="$(free_port)"
HTTP="$(free_port)"
P1="$(free_port)"
P2="$(free_port)"
P3="$(free_port)"
KEY1="v1proof-one-$(openssl rand -hex 8)"
KEY2="v1proof-two-$(openssl rand -hex 8)"
KEY3="v1proof-three-$(openssl rand -hex 8)"
KEY4="v1proof-rtmps-$(openssl rand -hex 8)"
KEYS=("$KEY1" "$KEY2" "$KEY3" "$KEY4")
DATA="$WORK/data-main"
mkdir -p "$DATA"

echo "ingest=127.0.0.1:${INGEST} dashboard=127.0.0.1:${HTTP}"
echo "sink ports ${P1} ${P2} ${P3}"
echo "test keys: ${KEY1} ${KEY2} ${KEY3} ${KEY4}"

RUN_T="$(date +%s.%N)"
step_begin() {
  STEP_NAME=$1
  STEP_T="$(date +%s.%N)"
  echo
  echo "---- $1 ----"
}
step_elapsed() {
  python3 -c 'import sys; print("elapsed {:.1f}s".format(float(sys.argv[2]) - float(sys.argv[1])))' \
    "$STEP_T" "$(date +%s.%N)"
}

step_begin "step 1 fan-out"
start_bot main "$DATA"
start_sink step1-one "$P1" "$KEY1" "$WORK/step1-one.flv"
start_sink step1-two "$P2" "$KEY2" "$WORK/step1-two.flv"
start_sink step1-three "$P3" "$KEY3" "$WORK/step1-three.flv"
add_dest one "rtmp://127.0.0.1:${P1}/live" "$KEY1" "$WORK/add-one.json"
add_dest two "rtmp://127.0.0.1:${P2}/live" "$KEY2" "$WORK/add-two.json"
add_dest three "rtmp://127.0.0.1:${P3}/live" "$KEY3" "$WORK/add-three.json"
ID_ONE="$(jq -r '.id' "$WORK/add-one.json")"
curl -sS "http://127.0.0.1:${HTTP}/" -o "$WORK/index.html"
note_api "$WORK/index.html"
curl -sS "http://127.0.0.1:${HTTP}/api/destinations" -o "$WORK/list.json"
note_api "$WORK/list.json"
start_publisher 8 "$LOGS/pub-step1.log"
wait_filter 20 '[.destinations[] | select(.state=="live" and .bitrate>0)] | length == 3' \
  || fail "the three destinations did not go live"
echo "step 1 live status:"
show_status
capture_sse "$WORK/sse-live.txt" 2
wait_publisher 30
wait_sinks 20
stop_sinks
assert_playable "$WORK/step1-one.flv" "step1 one"
assert_playable "$WORK/step1-two.flv" "step1 two"
assert_playable "$WORK/step1-three.flv" "step1 three"
echo "step 1 PASS $(step_elapsed)"

step_begin "step 2 reconnect"
start_sink keep-one "$P1" "$KEY1" "$WORK/keep-one.flv"
KEEP_ONE_PID=$SINK_PID
start_sink keep-two "$P2" "$KEY2" "$WORK/keep-two.flv"
KEEP_TWO_PID=$SINK_PID
start_sink drop-three "$P3" "$KEY3" "$WORK/drop-three.flv"
DROP_PID=$SINK_PID
start_publisher 150 "$LOGS/pub-step2.log"
wait_filter 20 '[.destinations[] | select(.state=="live" and .bitrate>0)] | length == 3' \
  || fail "destinations did not go live for the reconnect run"
wait_file "$WORK/keep-one.flv" 20000 15
wait_file "$WORK/keep-two.flv" 20000 5
b0="$(file_len "$WORK/keep-one.flv")"
b1="$(file_len "$WORK/keep-two.flv")"
stop_sink_pid "$DROP_PID"
sleep 2
m0="$(file_len "$WORK/keep-one.flv")"
m1="$(file_len "$WORK/keep-two.flv")"
sleep 2
l0="$(file_len "$WORK/keep-one.flv")"
l1="$(file_len "$WORK/keep-two.flv")"
echo "step 2 bytes one: ${b0} -> ${m0} -> ${l0}"
echo "step 2 bytes two: ${b1} -> ${m1} -> ${l1}"
if (( m0 <= b0 || l0 <= m0 )); then
  fail "sink one stalled while sink three was down"
fi
if (( m1 <= b1 || l1 <= m1 )); then
  fail "sink two stalled while sink three was down"
fi
wait_filter 15 '
  (.destinations[] | select(.name=="three") | .state=="backoff" and ((.last_error // "") | length > 0))
  and (.destinations[] | select(.name=="one") | .state=="live")
  and (.destinations[] | select(.name=="two") | .state=="live")
' || fail "dashboard did not show backoff with an error"
echo "step 2 backoff status:"
show_status
start_sink back-three "$P3" "$KEY3" "$WORK/back-three.flv"
BACK_PID=$SINK_PID
wait_filter 20 '
  (.destinations[] | select(.name=="three") | .state=="live" and .bitrate>0)
  and (.destinations[] | select(.name=="one") | .state=="live")
  and (.destinations[] | select(.name=="two") | .state=="live")
' || fail "restarted sink did not go live"
# 20k is enough to know bytes are flowing; duration is checked after the file closes.
wait_file "$WORK/back-three.flv" 20000 20
echo "step 2 PASS $(step_elapsed)"

step_begin "step 3 toggle"
stalled_mark="$(file_len "$WORK/keep-one.flv")"
code="$(curl -sS -o "$WORK/disable.body" -w '%{http_code}' \
  -X POST "http://127.0.0.1:${HTTP}/api/destinations/${ID_ONE}/enabled" \
  -H 'content-type: application/json' \
  -d '{"enabled":false}')"
note_api "$WORK/disable.body"
[[ "$code" == "204" ]] || fail "disable returned ${code}"
wait_filter 10 '
  (.destinations[] | select(.name=="one") | .state=="disabled" and .enabled==false)
  and (.destinations[] | select(.name=="two") | .state=="live")
' || fail "toggle off did not show disabled"
echo "step 3 disabled status:"
show_status
quiet_start="$(date +%s.%N)"
last_len="$(file_len "$WORK/keep-one.flv")"
stable_at="$(date +%s.%N)"
while python3 -c 'import sys; raise SystemExit(0 if float(sys.argv[2])-float(sys.argv[1]) < float(sys.argv[3]) else 1)' \
  "$quiet_start" "$(date +%s.%N)" 8; do
  sleep 0.2
  now_len="$(file_len "$WORK/keep-one.flv")"
  if [[ "$now_len" != "$last_len" ]]; then
    last_len=$now_len
    stable_at="$(date +%s.%N)"
  fi
  if python3 -c 'import sys; raise SystemExit(0 if float(sys.argv[2])-float(sys.argv[1]) > 0.8 else 1)' \
    "$stable_at" "$(date +%s.%N)"; then
    break
  fi
done
stalled="$(file_len "$WORK/keep-one.flv")"
mid_two="$(file_len "$WORK/keep-two.flv")"
sleep 2
after_one="$(file_len "$WORK/keep-one.flv")"
later_two="$(file_len "$WORK/keep-two.flv")"
echo "step 3 one bytes: mark=${stalled_mark} stalled=${stalled} after=${after_one}"
echo "step 3 two bytes: ${mid_two} -> ${later_two}"
if (( later_two <= mid_two + 8000 )); then
  fail "sink two stalled while one was disabled"
fi
if (( after_one > stalled + 1000 )); then
  fail "disabled sink kept growing"
fi
# The disabled sink's ffmpeg exits when the relay drops it. Listen again, then enable.
# The other two sinks stay up; killing them would hide a stall.
stop_sink_pid "$KEEP_ONE_PID"
sleep 0.3
start_sink resume-one "$P1" "$KEY1" "$WORK/resume-one.flv"
code="$(curl -sS -o "$WORK/enable.body" -w '%{http_code}' \
  -X POST "http://127.0.0.1:${HTTP}/api/destinations/${ID_ONE}/enabled" \
  -H 'content-type: application/json' \
  -d '{"enabled":true}')"
note_api "$WORK/enable.body"
[[ "$code" == "204" ]] || fail "enable returned ${code}"
wait_filter 20 '
  (.destinations[] | select(.name=="one") | .state=="live" and .enabled==true and .bitrate>0)
  and (.destinations[] | select(.name=="two") | .state=="live")
  and (.destinations[] | select(.name=="three") | .state=="live")
' || fail "toggle on did not go live"
echo "step 3 resumed status:"
show_status
wait_file "$WORK/resume-one.flv" 20000 20
sleep 4
if [[ -n "$PUB_PID" ]]; then
  kill -INT "$PUB_PID" 2>/dev/null || true
  wait "$PUB_PID" 2>/dev/null || true
  PUB_PID=""
fi
wait_sinks 20
stop_sinks
assert_continuous "$WORK/keep-one.flv" "step2 one"
assert_continuous "$WORK/keep-two.flv" "step2 two"
assert_playable "$WORK/back-three.flv" "step2 restarted three"
assert_playable "$WORK/resume-one.flv" "step3 resumed one"
assert_playable "$WORK/keep-two.flv" "step2 two"
echo "step 3 PASS $(step_elapsed)"

step_begin "step 6 store and logs"
stop_bot
mode="$(stat -c %a "$DATA/master.key")"
key_bytes="$(stat -c %s "$DATA/master.key")"
echo "master.key mode=${mode} bytes=${key_bytes}"
[[ "$mode" == "600" ]] || fail "master.key mode is ${mode}"
[[ "$key_bytes" == "32" ]] || fail "master.key is ${key_bytes} bytes"
store_view="$(jq '{version, next_id, destinations: [.destinations[] | {id, name, url, enabled, nonce_len: (.nonce|length), ciphertext_len: (.ciphertext|length)}]}' \
  "$DATA/destinations.json")"
echo "store view: $store_view"
before_list="$(jq -S '{destinations: [.destinations[] | {id, name, url, enabled, key_set}]}' "$WORK/list.json")"
start_bot restart "$DATA"
curl -sS "http://127.0.0.1:${HTTP}/api/destinations" -o "$WORK/list-restart.json"
note_api "$WORK/list-restart.json"
echo "destinations after restart:"
jq '{destinations: [.destinations[] | {id, name, url, enabled, key_set}]}' "$WORK/list-restart.json"
jq -e '
  (.destinations | length) == 3
  and ([.destinations[] | select(.key_set==true and .enabled==true)] | length) == 3
  and ([.destinations[] | select(.name=="one" or .name=="two" or .name=="three")] | length) == 3
' "$WORK/list-restart.json" >/dev/null || fail "saved destinations did not survive restart"
# Same ids and urls as the add responses.
jq -e --slurpfile a "$WORK/add-one.json" --slurpfile b "$WORK/add-two.json" --slurpfile c "$WORK/add-three.json" '
  def want($row): .destinations[] | select(.id==$row[0].id and .url==$row[0].url and .name==$row[0].name and .key_set==true);
  (want($a) | .name) and (want($b) | .name) and (want($c) | .name)
' "$WORK/list-restart.json" >/dev/null || fail "restarted list does not match the saved destinations"
echo "list taken at add time: $before_list"
start_sink restart-one "$P1" "$KEY1" "$WORK/restart-one.flv"
start_sink restart-two "$P2" "$KEY2" "$WORK/restart-two.flv"
start_sink restart-three "$P3" "$KEY3" "$WORK/restart-three.flv"
start_publisher 8 "$LOGS/pub-restart.log"
wait_filter 20 '[.destinations[] | select(.state=="live" and .bitrate>0)] | length == 3' \
  || fail "saved keys did not relay after restart"
capture_sse "$WORK/sse-restart.txt" 2
wait_publisher 30
wait_sinks 20
stop_sinks
assert_playable "$WORK/restart-one.flv" "restart one"
assert_playable "$WORK/restart-two.flv" "restart two"
assert_playable "$WORK/restart-three.flv" "restart three"
stop_bot
echo "step 6 relay-after-restart PASS $(step_elapsed)"

step_begin "step 4 rtmps"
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
echo "leaf san: $(openssl x509 -in "$TLS/leaf.pem" -noout -ext subjectAltName)"
RTMP_SINK="$(free_port)"
TLS_PORT="$(free_port)"
INGEST="$(free_port)"
HTTP="$(free_port)"
start_sink rtmps "$RTMP_SINK" "$KEY4" "$WORK/rtmps.flv"
cat >"$WORK/tls_proxy.py" <<'PY'
import socket, ssl, sys, threading

listen_port = int(sys.argv[1])
sink_port = int(sys.argv[2])
cert = sys.argv[3]
key = sys.argv[4]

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
        tls_conn = ctx.wrap_socket(client, server_side=True)
    except Exception:
        client.close()
        continue
    threading.Thread(target=handle, args=(tls_conn,), daemon=True).start()
PY
python3 "$WORK/tls_proxy.py" "$TLS_PORT" "$RTMP_SINK" "$TLS/leaf.pem" "$TLS/leaf.key" \
  >"$LOGS/tls-proxy.log" 2>&1 &
PROXY_PID=$!
ready=0
for _ in $(seq 1 50); do
  if [[ "$(head -n 1 "$LOGS/tls-proxy.log" 2>/dev/null || true)" == "ready" ]] && port_listening "$TLS_PORT"; then
    ready=1
    break
  fi
  if ! kill -0 "$PROXY_PID" 2>/dev/null; then
    break
  fi
  sleep 0.1
done
[[ "$ready" == "1" ]] || fail "tls proxy did not listen"
DATA_TLS="$WORK/data-rtmps"
mkdir -p "$DATA_TLS"
start_bot rtmps "$DATA_TLS" "STREAMBOT_TLS_CA=${TLS}/ca.pem"
add_dest edge "rtmps://127.0.0.1:${TLS_PORT}/live" "$KEY4" "$WORK/add-edge.json"
start_publisher 8 "$LOGS/pub-rtmps.log"
wait_filter 20 '.destinations[] | select(.name=="edge") | .state=="live" and .bitrate>0' \
  || fail "rtmps destination did not go live"
echo "step 4 live status:"
show_status
capture_sse "$WORK/sse-rtmps.txt" 2
wait_publisher 30
wait_sinks 20
stop_sinks
assert_playable "$WORK/rtmps.flv" "step4 rtmps"
stop_bot
if [[ -n "$PROXY_PID" ]]; then
  kill "$PROXY_PID" 2>/dev/null || true
  wait "$PROXY_PID" 2>/dev/null || true
  PROXY_PID=""
fi
echo "step 4 PASS $(step_elapsed)"

step_begin "step 6 key scan"
: >"$EVID/corpus.txt"
cat "$WORK"/bot-*.out "$WORK"/bot-*.err "$EVID/api-body.txt" "$EVID/sse.txt" >"$EVID/corpus.txt"
scan_file "process+api+sse" "$EVID/corpus.txt" || fail "stream key appeared in process logs, API, or SSE"
disk_hits=0
while IFS= read -r path; do
  if ! scan_file "disk ${path#"$DATA"/}" "$path"; then
    disk_hits=1
  fi
done < <(find "$DATA" -type f)
# The RTMPS store holds KEY4. Scan it too.
if [[ -d "$DATA_TLS" ]]; then
  while IFS= read -r path; do
    if ! scan_file "disk ${path#"$WORK"/}" "$path"; then
      disk_hits=1
    fi
  done < <(find "$DATA_TLS" -type f)
fi
[[ "$disk_hits" == "0" ]] || fail "stream key appeared in the data directory"
# ffmpeg's own logs are not streambot, but record them so a leak is visible.
ff_hits=0
cat "$LOGS"/*.log >"$EVID/tool-logs.txt" 2>/dev/null || true
if ! scan_file "ffmpeg-and-tool-logs" "$EVID/tool-logs.txt"; then
  ff_hits=1
fi
if [[ "$ff_hits" != "0" ]]; then
  echo "note: a test key appeared in an ffmpeg or openssl log; streambot corpus above is the step 6 check"
fi
echo "step 6 PASS $(step_elapsed)"
python3 -c 'import sys; print("total {:.1f}s".format(float(sys.argv[2]) - float(sys.argv[1])))' \
  "$RUN_T" "$(date +%s.%N)"
echo "work dir: $WORK"
# Keep the work dir if the caller wants the files. Processes are stopped by EXIT.
echo "v1-proof: ok"
