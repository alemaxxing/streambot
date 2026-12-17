# Agents

How to build, test, and change this repository. The display name is Stream Bot. The crate, binary, Docker image, and repository name are `streambot`.

## Layout

- `src/main.rs` parses flags and environment variables and starts the process.
- `src/lib.rs` binds RTMP, the dashboard, and the WHIP UDP socket.
- `src/ingest.rs` accepts one RTMP publisher.
- `src/relay/` fans that publish out to destinations.
- `src/whip/` accepts one browser publish over WHIP.
- `src/flv.rs` turns browser H264 and Opus into FLV. Opus is encoded to AAC-LC here.
- `src/http.rs` is the dashboard and the HTTP API.
- `src/store.rs` encrypts saved stream keys.
- `src/presets.rs` is the platform list.
- `src/model.rs` holds `Secret`, destination URLs, and redaction.
- `src/tls.rs` dials RTMPS.
- `tests/fanout.rs`, `tests/reconnect.rs`, `tests/ingest.rs`, and `tests/destinations.rs` are the ffmpeg integration tests. Shared helpers are in `tests/common/mod.rs`.
- `tests/area-capture.test.mjs` and `tests/area-capture.browser.mjs` cover area capture.
- `scripts/` holds the end-to-end proofs.
- `site/` is the landing page. `docs/` is the user documentation.
- `Dockerfile` and `docker-compose.yml` build and run the image.

## Commands

CI is `.github/workflows/ci.yml`. Match it locally.

Rust, on Ubuntu, after ffmpeg and ffprobe are installed:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test -- --nocapture
```

Release binary:

```bash
cargo build --release
./target/release/streambot
```

`cargo run --release` builds and starts that same binary.

Area capture, with Node.js 22 and Google Chrome:

```bash
npm ci
npm run test:area
```

Landing page, from `site/`, with Node.js 22.24.0:

```bash
npm ci
npm run build
npm run check
```

## Invariants

Never log a stream key or the dashboard token. `Secret` implements `Display` and `Debug` as `[redacted]`. `scrub` replaces a key inside an error string. Do not print `Secret::expose` except on the RTMP publish path that has to send the key.

Do not transcode video. An RTMP ingest is copied through as FLV tags. A browser offer without H264 is rejected. Browser audio cannot stay Opus: `flv.rs` decodes it and encodes AAC-LC at 48 kHz, stereo, 128 kbps. Do not link fdk-aac. Its license is not MIT or Apache-2.0.

One source at a time. The second claim loses. RTMP gets `NetStream.Publish.BadName`. WHIP gets HTTP 409.

A non-loopback dashboard requires a token. `dashboard_bind_allowed` is that check. An empty token counts as unset. Do not weaken it.

TLS verification stays on. `STREAMBOT_TLS_CA` adds PEM roots on top of the public roots. There is no flag to skip certificate checks.

Do not mint a new `master.key` when `destinations.json` exists and the key file is missing. `store.rs` already refuses.

`--dest` and `STREAMBOT_DEST` are not written to the store. `--dest` accepts `rtmp://` and `rtmps://`. Prefer `name=url` and the per-name key variable in `docs/configuration.md`. The older URL-with-key form still works and logs one warning.

Keep the license MIT OR Apache-2.0. `publish` in `Cargo.toml` stays false until a release exists.

Do not add merged chat, recording, scenes or a compositor, video transcoding, analytics, or a hosted service.

The recommended shared profile is H264, 1280x720, 30 fps, 3.5 Mbps CBR, a keyframe every 2 seconds, no B-frames, and AAC-LC stereo at 128 kbps and 48 kHz. The browser asks for 1280x720, 30 fps, and 3.5 Mbps. The dashboard warning strings are exactly `keyframe interval is over 4s`, `audio is not AAC`, `audio sample rate is not 44.1 or 48 kHz`, and `v1 only supports H.264/AVC. Set the encoder to H.264/AVC`.

## What the binary reads

Flags: `--listen`, `--ingest-key`, `--http`, `--dashboard-token`, `--data-dir`, `--dest` (repeatable), `--help`, `-h`.

`--help` and `-h` print `streambot: show usage` and the usage line, then exit 2.

Environment variables the binary reads:

- `STREAMBOT_LISTEN` (default `127.0.0.1:1935`)
- `STREAMBOT_INGEST_KEY` (optional on a loopback bind; required when `--listen` is not loopback)
- `STREAMBOT_HTTP` (default `127.0.0.1:8080`)
- `STREAMBOT_DASHBOARD_TOKEN`
- `STREAMBOT_ALLOWED_HOSTS` (comma-separated extra dashboard `Host` names. `localhost`, `127.0.0.1`, and `[::1]` are always allowed)
- `STREAMBOT_DATA_DIR` (default is the `streambot` directory from the `dirs` crate user data dir; on Linux that is `$XDG_DATA_HOME/streambot` or `~/.local/share/streambot`)
- `STREAMBOT_DEST` (comma-separated destinations, ignored when `--dest` is set). A `name=url` entry keeps the key out of this value. The key variable is described in `docs/configuration.md`.
- `STREAMBOT_TLS_CA`
- `STREAMBOT_WHIP_UDP` (unset binds `0.0.0.0` on an ephemeral port)
- `STREAMBOT_WHIP_IP`

There is no `STREAMBOT_PLI_SECS`. A browser source asks for a keyframe every 2 seconds in `src/whip/session.rs`.

The image sets `STREAMBOT_LISTEN=0.0.0.0:1935`, `STREAMBOT_HTTP=0.0.0.0:8080`, `STREAMBOT_WHIP_UDP=0.0.0.0:5004`, and `STREAMBOT_DATA_DIR=/data`. The image does not set `STREAMBOT_INGEST_KEY`. A container exits until that variable is set.

Proof scripts set their own `STREAMBOT_*` names (`STREAMBOT_FAKE_VIDEO`, `STREAMBOT_MIC`, and others). Those names are not read by `src/`. Do not document them as product configuration.

HTTP routes are in `src/http.rs`: `/`, `/area-capture.js`, `/favicon.svg`, `/assets/{*path}`, `/api/status`, `/api/events`, `/api/ingest-key`, `/api/presets`, `/api/destinations`, `/api/destinations/{id}`, `/api/destinations/{id}/enabled`, `/api/destinations/{id}/key`, `/api/relay`, `/api/whip`.

When you add a flag, a `STREAMBOT_` variable that `src/` reads, or a route, update `docs/configuration.md` or `docs/http-api.md` in the same change.

## Proofs

Each script builds `target/release/streambot` if it is missing, except `scripts/docker-smoke.sh`, which takes an image tag.

| Script | Needs | What it checks |
| --- | --- | --- |
| `scripts/v1-proof.sh` | cargo, ffmpeg, ffprobe, curl, jq, python3, openssl | Fan-out, reconnect, toggle, RTMPS with `STREAMBOT_TLS_CA`, and that keys stay out of logs, the API, SSE, and the data directory |
| `scripts/browser-proof.sh` | cargo, ffmpeg, ffprobe, curl, jq, python3, node, npm | Headless Chromium publishes a camera and an area crop to local RTMP sinks as playable H264 and AAC |
| `scripts/platform-proof.sh` | cargo, ffmpeg, ffprobe, curl, python3, node, npm | A camera publish with the mic off is AAC-LC 48 kHz stereo, and the sender asks for 720p30 at 3.5 Mbps |
| `scripts/whip-nack-proof.sh` | cargo, ffmpeg, gcc, curl, python3, node, npm | The answer carries H264 RTX, and a lossy publish reports a NACK |
| `scripts/docker-smoke.sh streambot:ci` | docker, ffmpeg | The image relays one API-added RTMP sink, and the container logs do not contain the test key |

`scripts/perf-whip/measure.sh` is a manual latency check. CI does not run it.

Docker image:

```bash
docker build -t streambot .
```

`docker-compose.yml` expects `STREAMBOT_DASHBOARD_TOKEN` in the environment and publishes `127.0.0.1:1935`, `127.0.0.1:8080`, and `127.0.0.1:5004/udp`.
