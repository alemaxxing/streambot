# Architecture

Stream Bot is one process. It accepts one live source, copies that video to every destination you configured, and serves the dashboard from the same binary. This page explains how those parts connect and why they are shaped this way. Flags and files are in [Configuration](configuration.md). Routes are in [HTTP API](http-api.md). The threat boundary is in [Security](security.md). Crate history is in [Decisions](decisions.md). Platform ingest settings are in [Destinations](destinations.md).

## Data flow

```mermaid
flowchart TD
  obs["OBS or ffmpeg"]
  page[Browser]
  ingest["RTMP ingest"]
  whip[WHIP]
  slot["Source slot"]
  fanout["FLV fan-out"]
  relay[Relay]
  platforms["RTMP and RTMPS destinations"]
  disk["Data directory"]
  api["Dashboard HTTP"]

  obs -->|publish| ingest
  page -->|"SDP on HTTP"| whip
  page -->|"media on UDP"| whip
  ingest --> slot
  whip --> slot
  slot --> fanout
  fanout --> relay
  relay -->|"copy, then reconnect"| platforms
  disk --> relay
  api --> disk
  api --> relay
```

OBS or ffmpeg publishes RTMP to the ingest listener. A browser page posts an SDP offer to `POST /api/whip` and sends media to the UDP socket. Only one of those sources holds the slot. The slot feeds one fan-out of FLV tags. Each destination has its own task that reads that fan-out and writes RTMP or RTMPS. The dashboard reads and writes the same store the relay uses, and it starts or stops the relay without stopping ingest.

## One source

The first claim wins. An RTMP publisher that arrives second is rejected with `NetStream.Publish.BadName` and the description `a publisher is already connected`. When `STREAMBOT_INGEST_KEY` or `--ingest-key` is set, a publish with a different stream name is rejected with `NetStream.Publish.BadName` and the description `stream key rejected`. That rejection does not take the slot. A browser offer that arrives second gets HTTP 409 with `a publisher is already connected`. Play requests on the ingest socket are rejected. Dropping the publisher frees the slot.

Both sources push the same fan-out. The relay does not grow a second path for the browser. A saved destination with the relay running and no source shows `waiting_for_source`. `connecting` means a source is up and that destination is dialing.

## Video is copied

The relay does not transcode video. The H264 bitstream from OBS, ffmpeg, or the browser is what each destination receives. One encode serves every platform, and the CPU cost stays on the publisher. There is no flag that sets resolution, frame rate, bitrate, or B-frames.

The browser page asks the capture device for an ideal of 1280x720 at 30 frames per second. It then sets the video sender minimum and maximum bitrate to 3500000 bits per second (3.5 Mbps). Screen, area, and camera capture ask the browser to keep the resolution. If the browser rejects that sender update, the browser keeps its own bitrate. You set the OBS encode in OBS. This process does not rewrite it.

An RTMP publisher is watched, not rewritten. While that source is connected, `GET /api/status` can list `keyframe interval is over 4s`, `audio is not AAC`, `audio sample rate is not 44.1 or 48 kHz`, or `v1 only supports H.264/AVC. Set the encoder to H.264/AVC`. An interval of exactly 4 seconds does not warn. H.264/AVC tags are still forwarded. Enhanced RTMP and any other video codec are not relayed, and that codec warning is set instead of a keyframe-interval error. A browser source clears those warnings, because that path is not the RTMP watch.

## Browser audio becomes AAC

RTMP destinations need AAC. A browser sends Opus. Stream Bot decodes Opus to PCM at 48 kHz and encodes AAC-LC, stereo, 128 kbps CBR, in 1024-sample frames. Video RTP is depacketized and rewritten as length-prefixed AVCC NALs plus an `AVCDecoderConfigurationRecord`. The video frames are not decoded.

The server enables H264 and disables the other video codecs. The page prefers the browser's constrained-baseline profile when the browser offers several H264 profiles. The details are in [Decisions](decisions.md).

WebRTC sends a keyframe when it is asked. While a browser source is up, Stream Bot requests one about every 2 seconds, and also when a destination is waiting on a keyframe. Two requests are at least 200 milliseconds apart. The request is a PLI, and a FIR when the session can send one. That interval is fixed in the binary.

## RTMP library

Ingest and each outbound destination use `kodecs-rtmp` for the handshake, the chunk stream, and the publish session. Reconnect, fan-out, and destination state stay in this binary. The reason this crate is pinned, and the reason the session code calls fork-only APIs, is in [Decisions](decisions.md).

## WHIP stack

The browser session uses `str0m` as a recv-only, ice-lite peer. Crypto is `str0m-rust-crypto`. The answer carries host candidates gathered before the response, so there is no trickle. Candidates whose address is not an IP, including mDNS `.local` names, are removed from the offer. The browser sends the connectivity check, and the reply goes to that packet's source.

`STREAMBOT_WHIP_UDP` chooses the UDP bind. `STREAMBOT_WHIP_IP` chooses the address advertised in the candidate. On a loopback page with that variable unset, Stream Bot also binds the machine's other interfaces so a browser that does not gather `127.0.0.1` can still form a pair. Why this stack, rather than a larger WebRTC crate, is in [Decisions](decisions.md).

## Fan-out and reconnect

Each destination subscribes to the fan-out and waits for a video keyframe before it sends media. A destination that falls behind drops to the next keyframe and asks the browser source for one when the source is a browser.

A failed dial scrubs the stream key out of the error, records `backoff`, and waits. The waits in one series are about 1s, 2s, 4s, 8s, 16s, 32s, and then 60s. Each wait is moved by up to a quarter so destinations do not retry together. A failure while the destination is `live` starts the series again at about 1 second. The relay keeps trying while the source fan-out is alive and the relay switch is on. DNS lookup gives up after 10 seconds. A destination write gives up after 5 seconds. Both become a backoff error.

When the publisher disconnects, a live destination holds its RTMP session for up to 10 seconds. If a new source appears in that window, the destination continues from the next keyframe. If it does not, the publish ends without a backoff error.

The relay switch starts on. `POST /api/relay` with `relaying` false aborts every destination task and leaves ingest running. Saved rows then show `disabled` until you turn the relay back on. Disabling one destination stops that task only.

Destinations from `--dest` and `STREAMBOT_DEST` run in this same relay. They are not rows in the store. `GET /api/status` shows them with an id such as `cli-1`. Delete, enable, and key routes refuse that id.

## Store

The store is the data directory documented in [Configuration](configuration.md). Dashboard writes go to disk before the call returns, and the relay picks up the change on its subscription. Ingest does not restart.

The master key never leaves the data directory as part of an API response. The scheme and the cases that refuse to open the store are in [Security](security.md).

## Dashboard

The UI polls nothing on a timer of its own for status. It reads `GET /api/events`, which is a Server-Sent Events stream of the same JSON as `GET /api/status`. The first snapshot is immediate. Another follows about every 400 milliseconds. One snapshot keeps the page and the API on the same shape. There is no second status protocol.

The page, its CSS, its script, and its fonts are files under `src/` compiled into the binary with `include_str` and `include_bytes`. `cargo build` produces the dashboard. There is no Node build, no asset pipeline, and no separate frontend deploy for that UI. You rebuild the binary to change the page.

The HTTP server is `axum`, on the address from `--http`. It is the control plane: destinations, the relay switch, presets, status, and WHIP signaling. Media does not pass through that TCP port, except the SDP offer and answer.
