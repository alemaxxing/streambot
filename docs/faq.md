# Questions

Short answers. The steps live on the linked page.

## What do I install?

Rust and ffmpeg, then `cargo run --release` from this repository. The pass that ends with a live local recording is [Get Stream Bot live](getting-started.md). The Docker image is [Run Stream Bot with Docker](docker.md).

## Where do I point OBS?

Server `rtmp://127.0.0.1:1935/live`, stream key `live`, on the same machine. The encoder profile is in [Send video from OBS](sources/obs.md).

## Where do I get a platform stream key?

Each platform section in [Add a destination](destinations.md) links to that platform's own page. YouTube, Twitch, and Facebook fill in the server. Kick, X, LinkedIn, and Custom ask you to paste the server they show.

## Does Stream Bot transcode?

Video is copied through. A browser source is the exception on audio: the page sends Opus, and Stream Bot encodes AAC-LC. An OBS stream is copied as OBS sent it, audio included. There is no video transcoding, so one encoder profile has to satisfy every destination.

## Why is the profile 720p at 3.5 Mbps?

That is the profile in [Send video from OBS](sources/obs.md). The browser source asks for 1280x720, 30 fps, and 3.5 Mbps. LinkedIn's encoder page recommends those figures. The other platforms' published ranges are next to each preset in [Add a destination](destinations.md).

## Why does the dashboard warn about my OBS settings?

The status line appends `keyframe interval is over 4s`, `audio is not AAC`, or `audio sample rate is not 44.1 or 48 kHz` when a passthrough breaks one of those checks. Stream Bot still forwards the bytes. The fix is in [Send video from OBS](sources/obs.md).

## Can two encoders publish at once?

No. The first publisher wins. The other gets `a publisher is already connected` in the browser, or `NetStream.Publish.BadName` on RTMP. Disconnect the one you are not using.

## Does Stream Bot check the ingest stream key?

On the default loopback address, no. Any stream name is accepted, and the application name is not checked. The documented server is `rtmp://127.0.0.1:1935/live` and the documented key is `live`, so OBS, ffmpeg, and these pages match. Set `STREAMBOT_INGEST_KEY` when you want the stream name checked. A listen address outside loopback requires that key. A mismatch is rejected and does not take the publisher slot.

## Where are stream keys stored?

In the data directory, encrypted, in `destinations.json`. The key that decrypts them is `master.key`. Back that file up. The threat model is in [Security](security.md). Paths and defaults are in [Configuration](configuration.md).

## The dashboard asks for a token. Did I set one?

A loopback bind does not need a token. The Docker image binds `0.0.0.0:8080` and exits without `STREAMBOT_DASHBOARD_TOKEN`. Paste that token into the field and click Save token. See [Run Stream Bot with Docker](docker.md).

## What is `STREAMBOT_PLI_SECS`?

The binary does not read `STREAMBOT_PLI_SECS`. Nothing in `src/` loads that name. Stream Bot asks a browser source for a keyframe about every 2 seconds, and that interval is fixed. The variables the binary does read are in [Configuration](configuration.md).

## What does Stream Bot not do?

It does not merge chat, record, composite scenes, transcode video, show analytics, or host the relay for you. One binary on your machine takes one source and relays it.

## Which license is this?

MIT OR Apache-2.0. The copyright holder in `LICENSE-MIT` and `LICENSE-APACHE` is Alexandros Avlastimidis. You can use either license.
