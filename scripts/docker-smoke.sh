#!/usr/bin/env bash
# Start the image, push a short test pattern through one API-added RTMP sink,
# and fail if the container logs contain the test stream key.
set -euo pipefail

IMAGE="${1:-streambot:ci}"
ROOT="$(mktemp -d)"
NAME="streambot-smoke-$$"
KEY="ci-smoke-key-7f3c9a1e"
INGEST_KEY="ci-ingest-key-b41e08c2"
TOKEN="ci-dashboard-token"
VOLUME="streambot-smoke-$$"
SINK_PID=""

fail() {
  echo "smoke: $*" >&2
  echo "----- container -----" >&2
  docker logs "$NAME" >&2 || true
  echo "----- sink -----" >&2
  cat "$ROOT/sink.log" >&2 || true
  echo "----- publish -----" >&2
  cat "$ROOT/pub.log" >&2 || true
  exit 1
}

cleanup() {
  local status=$?
  docker rm -f "$NAME" >/dev/null 2>&1 || true
  docker volume rm -f "$VOLUME" >/dev/null 2>&1 || true
  if [[ -n "$SINK_PID" ]]; then
    kill "$SINK_PID" >/dev/null 2>&1 || true
    wait "$SINK_PID" >/dev/null 2>&1 || true
  fi
  rm -rf "$ROOT"
  exit "$status"
}
trap cleanup EXIT

wait_listen() {
  python3 - "$1" <<'PY'
import sys, time
port = int(sys.argv[1])
needle = f":{port:04X}"
for _ in range(100):
    for name in ("/proc/net/tcp", "/proc/net/tcp6"):
        try:
            lines = open(name, encoding="ascii").read().splitlines()
        except FileNotFoundError:
            continue
        for line in lines[1:]:
            parts = line.split()
            if len(parts) > 3 and parts[1].upper().endswith(needle) and parts[3] == "0A":
                sys.exit(0)
    time.sleep(0.1)
sys.exit(1)
PY
}

echo "smoke: image refuses to start without a dashboard token"
set +e
docker run --rm "$IMAGE" >"$ROOT/notoken.out" 2>"$ROOT/notoken.err"
notoken=$?
set -e
if [[ "$notoken" -eq 0 ]]; then
  fail "container started without a token"
fi
if ! grep -q "non-loopback" "$ROOT/notoken.err"; then
  cat "$ROOT/notoken.err" >&2
  fail "missing-token error did not mention a non-loopback bind"
fi

echo "smoke: image refuses a public ingest without an ingest key"
set +e
docker run --rm -e STREAMBOT_DASHBOARD_TOKEN="$TOKEN" "$IMAGE" \
  >"$ROOT/nokey.out" 2>"$ROOT/nokey.err"
nokey=$?
set -e
if [[ "$nokey" -eq 0 ]]; then
  fail "container started without an ingest key"
fi
if ! grep -q "STREAMBOT_INGEST_KEY" "$ROOT/nokey.err"; then
  cat "$ROOT/nokey.err" >&2
  fail "missing-ingest-key error did not name STREAMBOT_INGEST_KEY"
fi

SINK_PORT="$(python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("0.0.0.0", 0))
print(s.getsockname()[1])
s.close()
PY
)"

ffmpeg -nostdin -hide_banner -loglevel warning \
  -timeout 90 \
  -listen 1 \
  -tcp_nodelay 1 \
  -i "rtmp://0.0.0.0:${SINK_PORT}/live/${KEY}" \
  -c copy \
  -flush_packets 1 \
  -y "$ROOT/sink.flv" \
  >"$ROOT/sink.log" 2>&1 &
SINK_PID=$!
if ! wait_listen "$SINK_PORT"; then
  fail "sink did not listen on ${SINK_PORT}"
fi

start_container() {
  docker rm -f "$NAME" >/dev/null 2>&1 || true
  docker run -d --name "$NAME" \
    --add-host=host.docker.internal:host-gateway \
    -e STREAMBOT_DASHBOARD_TOKEN="$TOKEN" \
    -e STREAMBOT_INGEST_KEY="$INGEST_KEY" \
    -p "127.0.0.1::1935" \
    -p "127.0.0.1::8080" \
    -v "${VOLUME}:/data" \
    "$IMAGE" >/dev/null
}

published_port() {
  docker port "$NAME" "$1/tcp" | awk -F: 'NR==1 {print $NF}'
}

wait_api() {
  local port i
  port="$(published_port 8080)"
  if [[ -z "$port" ]]; then
    fail "dashboard port was not published"
  fi
  for i in $(seq 1 50); do
    if curl -sf -H "authorization: Bearer ${TOKEN}" "http://127.0.0.1:${port}/api/status" >/dev/null; then
      HTTP_PORT="$port"
      INGEST_PORT="$(published_port 1935)"
      return 0
    fi
    sleep 0.2
  done
  fail "dashboard did not answer on ${port}"
}

start_container
wait_api
if [[ -z "$INGEST_PORT" ]]; then
  fail "ingest port was not published"
fi

uid="$(docker exec "$NAME" id -u)"
if [[ "$uid" == "0" ]]; then
  fail "process is root"
fi
mode="$(docker exec "$NAME" stat -c %a /data/master.key)"
if [[ "$mode" != "600" ]]; then
  fail "master.key mode is ${mode}"
fi

code="$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:${HTTP_PORT}/api/status")"
if [[ "$code" != "401" ]]; then
  fail "status without a token returned ${code}"
fi

add_code="$(curl -s -o "$ROOT/add.json" -w '%{http_code}' \
  -X POST "http://127.0.0.1:${HTTP_PORT}/api/destinations" \
  -H "authorization: Bearer ${TOKEN}" \
  -H "content-type: application/json" \
  -d "{\"name\":\"local\",\"url\":\"rtmp://host.docker.internal:${SINK_PORT}/live\",\"key\":\"${KEY}\"}")"
if [[ "$add_code" != "201" ]]; then
  cat "$ROOT/add.json" >&2
  fail "add destination returned ${add_code}"
fi

start_container
wait_api
list="$(curl -sf -H "authorization: Bearer ${TOKEN}" "http://127.0.0.1:${HTTP_PORT}/api/destinations")"
if ! grep -q '"name":"local"' <<<"$list"; then
  echo "$list" >&2
  fail "saved destination did not survive a restart"
fi

if ! timeout 40 ffmpeg -nostdin -hide_banner -loglevel warning \
  -re \
  -f lavfi -i "testsrc=size=640x360:rate=30" \
  -f lavfi -i "sine=frequency=440:sample_rate=44100" \
  -t 6 \
  -map 0:v:0 -map 1:a:0 \
  -c:v libx264 -pix_fmt yuv420p -preset ultrafast -tune zerolatency -g 30 \
  -c:a aac -ar 44100 -ac 2 -b:a 128k \
  -f flv "rtmp://127.0.0.1:${INGEST_PORT}/live/${INGEST_KEY}" \
  >"$ROOT/pub.log" 2>&1
then
  fail "ffmpeg publish failed"
fi

deadline=$((SECONDS + 25))
while kill -0 "$SINK_PID" 2>/dev/null; do
  if (( SECONDS > deadline )); then
    fail "sink did not finish"
  fi
  sleep 0.2
done
set +e
wait "$SINK_PID"
sink_status=$?
set -e
SINK_PID=""
if [[ "$sink_status" -ne 0 ]]; then
  fail "sink ffmpeg exited ${sink_status}"
fi

probe="$(ffprobe -v error \
  -show_entries stream=codec_name,codec_type \
  -of default=noprint_wrappers=1 \
  "$ROOT/sink.flv")"
echo "$probe"
if ! grep -q "codec_name=h264" <<<"$probe"; then
  fail "sink has no h264"
fi
if ! grep -q "codec_type=video" <<<"$probe"; then
  fail "sink has no video"
fi
if ! grep -q "codec_name=aac" <<<"$probe"; then
  fail "sink has no aac"
fi
if ! grep -q "codec_type=audio" <<<"$probe"; then
  fail "sink has no audio"
fi
if ! ffmpeg -nostdin -v error -i "$ROOT/sink.flv" -f null - >"$ROOT/decode.log" 2>&1; then
  cat "$ROOT/decode.log" >&2
  fail "sink is not playable"
fi
size="$(wc -c <"$ROOT/sink.flv")"
if [[ "$size" -le 20000 ]]; then
  fail "sink file is too small (${size} bytes)"
fi

logs="$(docker logs "$NAME" 2>&1 || true)"
if grep -F -q -- "$KEY" <<<"$logs"; then
  fail "container logs contain the test key"
fi
if grep -F -q -- "$INGEST_KEY" <<<"$logs"; then
  fail "container logs contain the ingest key"
fi

echo "smoke: ok (${size} bytes, uid ${uid})"
