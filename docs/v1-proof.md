# v1 proof

Recorded 2026-12-15 on this machine, from `dev` at `dc42c4f`. `scripts/v1-proof.sh` runs steps 1–4 and the process half of step 6 against `cargo build --release`. The Docker section is the README walk (steps 5 and 7) and the container half of step 6.

The status objects in the log below have no `ingest.source` and no `ingest.warnings`. The current snapshot includes both. `source` is `rtmp`, `browser`, or `null`. `warnings` is an array of strings. See [HTTP API](http-api.md).

## Results

| Step | Result | Evidence |
| --- | --- | --- |
| 1 Fan-out | PASS | Three dashboard-added RTMP sinks. ffprobe: h264 + aac, duration 8.011s, 401154 bytes each. ffmpeg decode succeeded. |
| 2 Reconnect | PASS | While sink three was down, sinks one and two grew `74270 → 179584 → 279522` bytes across two 2s windows. Status: `backoff`, last error `connect to rtmp://127.0.0.1:48905/live: Connection refused (os error 111)`. One and two stayed `live`. Restarted sink: playable h264+aac, 13.600s. Survivor timestamps: max gap 0.034s (255 and 558 video packets). |
| 3 Toggle | PASS | Disable: sink one stopped at 432719 bytes (no further growth), sink two grew `480701 → 580530`. Status `disabled`. Enable: resumed file playable, 5.600s, and two and three stayed `live`. |
| 4 RTMPS | PASS | Local TLS sink, `STREAMBOT_TLS_CA` set to a private CA, leaf SAN `IP:127.0.0.1`. Destination went `live`. Recording: h264+aac, 8.011s, 401154 bytes. |
| 5 Docker | PASS | `docker build -t streambot .` then the README `docker run`. Three host sinks added with the README curl. Each recording: h264+aac, 8.011s, 401154 bytes. |
| 6 Keys | PASS | Release-binary corpus (process stdout/stderr, API bodies, SSE): 25577 bytes, 0 hits. Data files, including `destinations.json` and `master.key`: 0 hits. ffmpeg/openssl logs: 0 hits. After restart, the same three destinations came back with `key_set: true` and relayed playable 8.011s again. `master.key` mode 600, 32 bytes. Container logs, API, SSE, dashboard HTML, and the volume `destinations.json`: 0 hits for the three stream keys and the dashboard token (22 files). After a container restart the same rows were listed and a second publish was playable, 6.014s on each sink. |
| 7 Time to live | PASS | About 5 minutes 42 seconds for the README Docker path through Check status, excluding the image build. Under 10 minutes. |

The release-binary script finished in 47.0s after the binary was already built. Step clocks inside that run: fan-out 9.2s, reconnect 9.1s, toggle 10.7s, restart relay 9.3s, RTMPS 8.6s.

## Image build

`docker build -t streambot .` as the README writes it.

The first attempt died in 0.11s. Docker Hub returned `429 Too Many Requests` for `rust:1-bookworm`. Four retries did the same. The base images were then pulled from `mirror.gcr.io` (the rust and debian pulls together took 12.1s) and tagged `rust:1-bookworm` and `debian:bookworm-slim`, so the Dockerfile `FROM` lines resolved locally.

The timed build, with those bases already present:

- start `1797366374.054`
- end `1797366429.583`
- **55.5s**, exit 0, tag `streambot:latest`

That 55.5s is compile and image assembly. A machine that can pull from Docker Hub also spends the base-image pull, which this run could not measure. The mirror fetch was 12.1s.

## Step 7, zero to live

This is the README Docker path from "Pick a token" through "Check status". The Reference section is not on that path. The binary section is read and not run. OBS is followed as the clicks the README lists; the publish itself was ffmpeg, which is what this proof uses instead of OBS.

Reading rate used: 150 words per minute. That is slower than ordinary prose, and it is the rate of someone following instructions. Word counts are of the README text.

| Section | Words | At 150 wpm |
| --- | ---: | ---: |
| Pick a token, docker run, compose note | 99 | 40s |
| Run the binary | 27 | 11s |
| Open the dashboard | 30 | 12s |
| Add a destination | 124 | 50s |
| Point OBS at the ingest | 71 | 28s |
| Go live | 5 | 2s |
| Check status | 98 | 39s |
| **Read** | **460** | **184s** |

Command entry, counted as a person copying the fences and editing them. Not the speed this run typed.

- Paste the docker run block (12s) and type a 32-character token over `choose-a-long-token` at about 4 characters a second (8s). **20s**.
- First destination: paste the YouTube curl (12s) and rewrite it to a name, URL, and key (30s). The next two are the same command with the name, port, and key changed (20s each). **82s**.
- OBS, first time through the menus: Settings → Stream (10s), Service Custom (5s), paste the server (8s), stream key `live` (5s), OK (2s), Start Streaming (3s), plus a few seconds to find Settings (12s). **45s**.
- Paste the status curl. **10s**.

Measured waits on this machine, from the walk below:

- `docker run` to a 200 from `/api/status`: **0.43s**
- ffmpeg start to all three destinations `live` with bitrate: **0.27s**

**Total: 184 + 20 + 82 + 45 + 10 + 0.43 + 0.27 = 342 seconds, 5 minutes 42 seconds.**

The 8 second test pattern is how long the recording ran so ffprobe had a duration. The dashboard was already live at 0.27s. That 8s is not added on top.

Same entry times, whole README (1007 words, including Reference) at 150 wpm: 403s of reading + 157s of entry + 1s of waits = 561s, 9 minutes 21 seconds. Still under 10 minutes.

The path through Check status stays under 10 minutes down to about 62 words per minute. 10 minutes is 600s, and entry plus waits are 158s, which leaves 442s for the 460 words. Typing the docker run block by hand instead of pasting it (215 characters) adds well under a minute.

The earlier "1 second" figure matches this machine's process start. Container up to the dashboard was 0.43s. Publish start to three live destinations was 0.27s. `docker run` to three live destinations, with the three API adds done at machine speed, was 0.73s. That is not the zero-to-live number above.

## Docker walk

Commands were the README ones. The foreground `docker run` was in another terminal. Sinks were ffmpeg on the host, listening on `0.0.0.0`, because a destination the container dials cannot use the container's own `127.0.0.1`. The bridge gateway on this machine is `172.17.0.1` (a container TCP connect to a host listener on that address succeeded). Ingest used the published port, `rtmp://127.0.0.1:1935/live` with stream key `live`, which is the OBS server and key from the README.

Token: `v1docker-dash-5f03aa91c0e74b18`. Stream keys: `v1docker-one-c91e0aa77b31f581`, `v1docker-two-c91e0aa77b31f582`, `v1docker-three-c91e0aa77b31f583`.

```
export STREAMBOT_DASHBOARD_TOKEN=v1docker-dash-5f03aa91c0e74b18
docker run --name streambot --rm \
  -e STREAMBOT_DASHBOARD_TOKEN \
  -p 127.0.0.1:1935:1935 \
  -p 127.0.0.1:8080:8080 \
  -v streambot-data:/data \
  streambot
```

`/api/status` without the token returned 401. Three `POST /api/destinations` calls returned 201. Live status had all three `state=live` with bitrate. SSE returned `data:` snapshots. ffprobe on `s1.flv`, `s2.flv`, `s3.flv`: h264, aac, duration 8.011s, 401154 bytes, and ffmpeg decoded each.

`docker stop` and the same `docker run` again. `/api/destinations` listed the same three ids, names, and urls, each `key_set: true` and `enabled: true`. Volume `master.key` was mode 600 and 32 bytes, owner uid 65532. A second 6s publish produced three playable files, duration 6.014s, 301369 bytes each.

Key scan of container logs (both process lifetimes), API JSON, SSE, the dashboard HTML, `destinations.json`, and the ffmpeg logs: **0 hits** for the three stream keys and for the dashboard token.

## Release-binary script output

```
building release binary
cargo build --release: ok
ingest=127.0.0.1:37881 dashboard=127.0.0.1:53243
sink ports 60565 39385 48905
test keys: v1proof-one-df9ca14211b40224 v1proof-two-9120a9ea3a4e957c v1proof-three-e1ba597ce267d4da v1proof-rtmps-b3a65ec4e7bdfcfc

---- step 1 fan-out ----
step 1 live status:
{
  "relaying": true,
  "ingest": {
    "publishing": true,
    "bitrate": 127972
  },
  "destinations": [
    {
      "name": "one",
      "state": "live",
      "enabled": true,
      "bitrate": 127512,
      "key_set": true,
      "url": "rtmp://127.0.0.1:60565/live",
      "last_error": null
    },
    {
      "name": "two",
      "state": "live",
      "enabled": true,
      "bitrate": 127512,
      "key_set": true,
      "url": "rtmp://127.0.0.1:39385/live",
      "last_error": null
    },
    {
      "name": "three",
      "state": "live",
      "enabled": true,
      "bitrate": 127520,
      "key_set": true,
      "url": "rtmp://127.0.0.1:48905/live",
      "last_error": null
    }
  ]
}
step1 one ffprobe:
codec_name=h264
codec_type=video
codec_name=aac
codec_type=audio
duration=8.010999
step1 one duration=8.010999s playable bytes=401154
step1 two ffprobe:
codec_name=h264
codec_type=video
codec_name=aac
codec_type=audio
duration=8.010999
step1 two duration=8.010999s playable bytes=401154
step1 three ffprobe:
codec_name=h264
codec_type=video
codec_name=aac
codec_type=audio
duration=8.010999
step1 three duration=8.010999s playable bytes=401154
step 1 PASS elapsed 9.2s

---- step 2 reconnect ----
step 2 bytes one: 74270 -> 179584 -> 279522
step 2 bytes two: 74270 -> 179584 -> 279522
step 2 backoff status:
{
  "relaying": true,
  "ingest": {
    "publishing": true,
    "bitrate": 395604
  },
  "destinations": [
    {
      "name": "one",
      "state": "live",
      "enabled": true,
      "bitrate": 395604,
      "key_set": true,
      "url": "rtmp://127.0.0.1:60565/live",
      "last_error": null
    },
    {
      "name": "two",
      "state": "live",
      "enabled": true,
      "bitrate": 395604,
      "key_set": true,
      "url": "rtmp://127.0.0.1:39385/live",
      "last_error": null
    },
    {
      "name": "three",
      "state": "backoff",
      "enabled": true,
      "bitrate": 0,
      "key_set": true,
      "url": "rtmp://127.0.0.1:48905/live",
      "last_error": "connect to rtmp://127.0.0.1:48905/live: Connection refused (os error 111)"
    }
  ]
}
step 2 PASS elapsed 9.1s

---- step 3 toggle ----
step 3 disabled status:
{
  "relaying": true,
  "ingest": {
    "publishing": true,
    "bitrate": 392848
  },
  "destinations": [
    {
      "name": "one",
      "state": "disabled",
      "enabled": false,
      "bitrate": 0,
      "key_set": true,
      "url": "rtmp://127.0.0.1:60565/live",
      "last_error": null
    },
    {
      "name": "two",
      "state": "live",
      "enabled": true,
      "bitrate": 392848,
      "key_set": true,
      "url": "rtmp://127.0.0.1:39385/live",
      "last_error": null
    },
    {
      "name": "three",
      "state": "live",
      "enabled": true,
      "bitrate": 725716,
      "key_set": true,
      "url": "rtmp://127.0.0.1:48905/live",
      "last_error": null
    }
  ]
}
step 3 one bytes: mark=431939 stalled=432719 after=432719
step 3 two bytes: 480701 -> 580530
step 3 resumed status:
{
  "relaying": true,
  "ingest": {
    "publishing": true,
    "bitrate": 405660
  },
  "destinations": [
    {
      "name": "one",
      "state": "live",
      "enabled": true,
      "bitrate": 1084,
      "key_set": true,
      "url": "rtmp://127.0.0.1:60565/live",
      "last_error": null
    },
    {
      "name": "two",
      "state": "live",
      "enabled": true,
      "bitrate": 405660,
      "key_set": true,
      "url": "rtmp://127.0.0.1:39385/live",
      "last_error": null
    },
    {
      "name": "three",
      "state": "live",
      "enabled": true,
      "bitrate": 405660,
      "key_set": true,
      "url": "rtmp://127.0.0.1:48905/live",
      "last_error": null
    }
  ]
}
step2 one continuous packets=255 max_gap=0.034s end=8.467s
step2 two continuous packets=558 max_gap=0.034s end=18.567s
step2 restarted three ffprobe:
codec_name=h264
codec_type=video
codec_name=aac
codec_type=audio
duration=13.600000
step2 restarted three duration=13.600000s playable bytes=691430
step3 resumed one ffprobe:
codec_name=h264
codec_type=video
codec_name=aac
codec_type=audio
duration=5.600000
step3 resumed one duration=5.600000s playable bytes=287494
step2 two ffprobe:
codec_name=h264
codec_type=video
codec_name=aac
codec_type=audio
duration=18.600000
step2 two duration=18.600000s playable bytes=941176
step 3 PASS elapsed 10.7s

---- step 6 store and logs ----
master.key mode=600 bytes=32
store view: {
  "version": 1,
  "next_id": 4,
  "destinations": [
    {
      "id": 1,
      "name": "one",
      "url": "rtmp://127.0.0.1:60565/live",
      "enabled": true,
      "nonce_len": 32,
      "ciphertext_len": 60
    },
    {
      "id": 2,
      "name": "two",
      "url": "rtmp://127.0.0.1:39385/live",
      "enabled": true,
      "nonce_len": 32,
      "ciphertext_len": 60
    },
    {
      "id": 3,
      "name": "three",
      "url": "rtmp://127.0.0.1:48905/live",
      "enabled": true,
      "nonce_len": 32,
      "ciphertext_len": 64
    }
  ]
}
destinations after restart:
{
  "destinations": [
    {
      "id": 1,
      "name": "one",
      "url": "rtmp://127.0.0.1:60565/live",
      "enabled": true,
      "key_set": true
    },
    {
      "id": 2,
      "name": "two",
      "url": "rtmp://127.0.0.1:39385/live",
      "enabled": true,
      "key_set": true
    },
    {
      "id": 3,
      "name": "three",
      "url": "rtmp://127.0.0.1:48905/live",
      "enabled": true,
      "key_set": true
    }
  ]
}
list taken at add time: {
  "destinations": [
    {
      "enabled": true,
      "id": 1,
      "key_set": true,
      "name": "one",
      "url": "rtmp://127.0.0.1:60565/live"
    },
    {
      "enabled": true,
      "id": 2,
      "key_set": true,
      "name": "two",
      "url": "rtmp://127.0.0.1:39385/live"
    },
    {
      "enabled": true,
      "id": 3,
      "key_set": true,
      "name": "three",
      "url": "rtmp://127.0.0.1:48905/live"
    }
  ]
}
restart one ffprobe:
codec_name=h264
codec_type=video
codec_name=aac
codec_type=audio
duration=8.010999
restart one duration=8.010999s playable bytes=401154
restart two ffprobe:
codec_name=h264
codec_type=video
codec_name=aac
codec_type=audio
duration=8.010999
restart two duration=8.010999s playable bytes=401154
restart three ffprobe:
codec_name=h264
codec_type=video
codec_name=aac
codec_type=audio
duration=8.010999
restart three duration=8.010999s playable bytes=401154
step 6 relay-after-restart PASS elapsed 9.3s

---- step 4 rtmps ----
leaf san: X509v3 Subject Alternative Name: 
    IP Address:127.0.0.1
step 4 live status:
{
  "relaying": true,
  "ingest": {
    "publishing": true,
    "bitrate": 158592
  },
  "destinations": [
    {
      "name": "edge",
      "state": "live",
      "enabled": true,
      "bitrate": 158144,
      "key_set": true,
      "url": "rtmps://127.0.0.1:58965/live",
      "last_error": null
    }
  ]
}
step4 rtmps ffprobe:
codec_name=h264
codec_type=video
codec_name=aac
codec_type=audio
duration=8.010999
step4 rtmps duration=8.010999s playable bytes=401154
step 4 PASS elapsed 8.6s

---- step 6 key scan ----
process+api+sse bytes=25577 hits=0
disk destinations.json bytes=815 hits=0
disk master.key bytes=32 hits=0
disk data-rtmps/destinations.json bytes=315 hits=0
disk data-rtmps/master.key bytes=32 hits=0
ffmpeg-and-tool-logs bytes=4668 hits=0
step 6 PASS elapsed 0.0s
total 47.0s
work dir: /tmp/streambot-v1-proof.gYJopr
v1-proof: ok
```
