# Get Stream Bot live

You start Stream Bot, add one local RTMP destination, and send a test pattern. The dashboard row goes live, and a recording of that pattern has H.264 video and AAC audio. You do not need a platform account for this pass. Platform accounts are in [Add a destination](destinations.md).

You need Rust, with `cargo` on your `PATH`, and `ffmpeg` on your `PATH`. To use Docker instead of `cargo`, follow [Run Stream Bot with Docker](docker.md) and then come back to "Open the dashboard".

## Start Stream Bot

In the repository directory, run:

```bash
cargo run --release
```

The first run compiles the release binary before it listens. Cargo prints `Compiling` and `Finished` lines while it does that, then a `Running` line. Leave this terminal open. When Stream Bot is listening, its own lines are:

```text
listening 127.0.0.1:1935
dashboard http://127.0.0.1:8080
whip udp 0.0.0.0:<port>
```

`<port>` is chosen on each start. Ingest is `rtmp://127.0.0.1:1935/live`. The ingest stream key in this pass is `live`. The default loopback bind does not require an ingest key. Set `STREAMBOT_INGEST_KEY` when you want that stream name checked. A listen address outside loopback requires that key. Stream Bot accepts one publisher.

## Open the dashboard

Open http://127.0.0.1:8080.

You see the title Stream Bot. The status line says Idle. The destinations table says No destinations. Relay says running.

A loopback dashboard does not ask for a token. A token field means the dashboard is not bound to loopback. That case is in [Run Stream Bot with Docker](docker.md) and [Security](security.md).

## Start a local sink

In a second terminal, run:

```bash
mkdir -p "$HOME/streambot-tutorial"
ffmpeg -nostdin -hide_banner -loglevel warning \
  -listen 1 \
  -i "rtmp://127.0.0.1:1936/live/tutorial" \
  -c copy \
  -y "$HOME/streambot-tutorial/sink.flv"
```

ffmpeg waits. It writes the file when a publisher connects. Leave this terminal open.

## Add the destination

In a third terminal, run:

```bash
curl -sS -D - -o /tmp/streambot-add.json \
  -X POST http://127.0.0.1:8080/api/destinations \
  -H 'content-type: application/json' \
  -d '{"name":"Local","url":"rtmp://127.0.0.1:1936/live","key":"tutorial"}'
```

The status line of that response is `HTTP/1.1 201 Created`. The body has `"name":"Local"` and `"key_set":true`. The stream key is not in the body.

The same add in the dashboard is Platform Custom, Name `Local`, Server `rtmp://127.0.0.1:1936/live`, Stream key `tutorial`, then Add.

The new row says waiting for source. The URL column is `rtmp://127.0.0.1:1936/live`. Key says set. Last error is empty. The row is not dialing yet.

## Send the test pattern

```bash
ffmpeg -nostdin -hide_banner -loglevel warning \
  -re \
  -f lavfi -i "testsrc2=size=1280x720:rate=30" \
  -f lavfi -i "sine=frequency=440:sample_rate=48000" \
  -map 0:v:0 -map 1:a:0 \
  -c:v libx264 -pix_fmt yuv420p -preset veryfast -tune zerolatency -profile:v baseline \
  -b:v 3500k -maxrate 3500k -bufsize 7000k \
  -g 60 -keyint_min 60 -sc_threshold 0 -bf 0 \
  -c:a aac -b:a 128k -ar 48000 -ac 2 \
  -t 8 \
  -f flv "rtmp://127.0.0.1:1935/live/live"
```

`-t 8` sends 8 seconds and then exits. This is the shared profile from [Send video from OBS](sources/obs.md): H.264, 1280x720, 30 fps, 3.5 Mbps CBR, a keyframe every 2 seconds, no B-frames, and AAC-LC stereo at 128 kbps and 48 kHz. The URL ends in `/live/live` because the app is `live` and the ingest stream key is `live`.

While that command is still running, look at the dashboard.

The status line changes from Idle to `Publishing · rtmp ·` and a bitrate. The Local row changes from waiting for source to connecting, then to live. The bitrate column is not `0 kbps`. Last error stays empty.

From the shell, the same moment looks like this:

```bash
curl -sS http://127.0.0.1:8080/api/status
```

`ingest.publishing` is true, `ingest.source` is `rtmp`, and the Local destination has `"state":"live"` with a bitrate above 0.

The publisher command exits on its own. Stream Bot keeps that destination connected for 10 seconds after the source drops, so the sink command stays running for those 10 seconds and then returns to the prompt. The dashboard returns to Idle, and the row returns to waiting for source.

## Check the recording

```bash
ffprobe -hide_banner "$HOME/streambot-tutorial/sink.flv"
```

You see an `h264` video stream at 1280x720 and 30 fps, and an `aac` audio stream at 48000 Hz, stereo, 128 kb/s.

## Stop Stream Bot

Press Ctrl+C in the Stream Bot terminal.

## Next

Point OBS at the same ingest with [Send video from OBS](sources/obs.md). Or publish from the page with [Send video from the browser](sources/browser.md). Replace the local row with a platform from [Add a destination](destinations.md).
