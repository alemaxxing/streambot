# Stream Bot

Stream Bot is a free, self-hosted multistreaming relay. One RTMP ingest, or a browser capture, goes live to many RTMP and RTMPS destinations. Video is not transcoded.

There is no dashboard screenshot in the repo yet. The path for one is `docs/images/dashboard.png`.

## Quick start

### Binary

You need a stable Rust toolchain. The channel is in `rust-toolchain.toml`.

Build the release binary:

```bash
cargo build --release
```

Start it:

```bash
./target/release/streambot
```

`cargo run --release` builds and starts that same binary.

Open http://127.0.0.1:8080. RTMP ingest listens on `127.0.0.1:1935`. OBS on the same machine publishes to `rtmp://127.0.0.1:1935/live`. With no ingest key, any stream name is accepted. Set `STREAMBOT_INGEST_KEY` when you want that name checked. A listen address outside loopback requires that key.

Read status from the shell:

```bash
curl -sS http://127.0.0.1:8080/api/status
```

A loopback dashboard does not need a token. Point OBS at the ingest with [OBS](docs/sources/obs.md).

### Docker

The image binds the dashboard and RTMP ingest on every interface. It exits when `STREAMBOT_DASHBOARD_TOKEN` is empty, and it exits when `STREAMBOT_INGEST_KEY` is empty. Publish the ports on `127.0.0.1`.

Replace `choose-a-long-token` and `choose-an-ingest-key` with long random strings before you start.

```bash
export STREAMBOT_DASHBOARD_TOKEN=choose-a-long-token
export STREAMBOT_INGEST_KEY=choose-an-ingest-key
docker build -t streambot .
docker run --name streambot --rm \
  -e STREAMBOT_DASHBOARD_TOKEN \
  -e STREAMBOT_INGEST_KEY \
  -p 127.0.0.1:1935:1935 \
  -p 127.0.0.1:8080:8080 \
  -p 127.0.0.1:5004:5004/udp \
  -v streambot-data:/data \
  streambot
```

Saved keys and `master.key` stay in the `streambot-data` volume. The process runs as uid 65532.

From this directory, with the token and the ingest key exported, Compose builds and runs the same image:

```bash
docker compose up --build
```

## What it does

- Relays one live ingest to every enabled RTMP or RTMPS destination.
- Forwards an OBS or ffmpeg ingest as sent. It does not decode or re-encode that video.
- Captures a camera, a screen, or an area of a shared screen in the browser, over WHIP. Video stays H264. Opus audio is encoded to AAC-LC.
- Accepts one source at a time. A second publisher is rejected until the first disconnects.
- Turns one destination off without stopping the others.
- Retries a failed destination after 1 second, then every 2 seconds, while a source is publishing and the relay is running.
- Encrypts stream keys at rest. Logs and the status API show `[redacted]` instead of a key.
- Serves the dashboard from the same binary. A dashboard bind outside loopback requires `STREAMBOT_DASHBOARD_TOKEN`.
- Listens for RTMP on `127.0.0.1:1935` unless you set `--listen`. A listen address outside loopback requires `STREAMBOT_INGEST_KEY`.

Use this profile for the shared stream: H264, 1280x720, 30 fps, 3.5 Mbps CBR, a keyframe every 2 seconds, no B-frames, and AAC-LC stereo at 128 kbps and 48 kHz. The browser source asks for that resolution, frame rate, and bitrate. The dashboard warns when an RTMP ingest has a keyframe interval over 4 seconds, audio that is not AAC, or an AAC sample rate other than 44.1 or 48 kHz.

## Platforms

| Platform | Server |
| --- | --- |
| YouTube | `rtmps://a.rtmps.youtube.com:443/live2` |
| Twitch | `rtmps://ingest.global-contribute.live-video.net:443/app` |
| Facebook | `rtmps://rtmp-api.facebook.com:443/rtmp` |
| Kick | The stream URL Kick shows you |
| X | The RTMP URL X shows you |
| LinkedIn | The ingest URL LinkedIn shows you |
| Custom | Any RTMP or RTMPS server URL |

Paste the stream key in its own field. Leave the key out of the server URL. Where to copy each key is in [Destinations](docs/destinations.md).

A command-line destination can omit the key from the process arguments:

```bash
export STREAMBOT_DEST_TWITCH_KEY='the-key'
./target/release/streambot --dest twitch=rtmps://live.example/app
```

The older `--dest rtmp://host/app/key` form still works. That form puts the key in the process arguments, and Stream Bot prints one warning.

## Documentation

- [Docs index](docs/README.md)
- [Getting started](docs/getting-started.md)
- [OBS](docs/sources/obs.md)
- [Browser capture](docs/sources/browser.md)
- [Destinations](docs/destinations.md)
- [Docker](docs/docker.md)
- [Configuration](docs/configuration.md)
- [HTTP API](docs/http-api.md)
- [Security](docs/security.md)
- [Architecture](docs/architecture.md)
- [Troubleshooting](docs/troubleshooting.md)
- [FAQ](docs/faq.md)
- [Decisions](docs/decisions.md)
- [v1 proof](docs/v1-proof.md)

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md). Report a vulnerability through [SECURITY.md](SECURITY.md). The code of conduct is [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

## License

MIT OR Apache-2.0. Copyright Alexandros Avlastimidis. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).
