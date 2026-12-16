# Decisions

## RTMP layer

Keep `kodecs-rtmp` 0.4.0 (locked). Moving to `rml_rtmp` 0.8.0 is not cheap and drops behavior this relay uses.

Both crates are MIT. `rml_rtmp` 0.8.0 was published 2023-04-29 by Matthew Shapiro (`a25df6bc` on [KallDrexx/rust-media-libs](https://github.com/KallDrexx/rust-media-libs)). The four later commits, through `953fc41` on 2023-05-31, were never released. No commits since. One person authored nearly all of that history.

`kodecs-rtmp` is that library forked into [moq-dev/kodecs](https://github.com/moq-dev/kodecs). 0.1.0 shipped 2026-12-01 and 0.4.0 shipped 2026-12-14 (`58047782`, MSRV 1.91). Eight releases in those two weeks, so the API is still moving; Cargo.lock pins 0.4.0. The crate's own docs say upstream was checked on 2026-10-31 through `953fc41` and those four commits needed no port. The fork bounds chunk assembly and AMF0 nesting (64 levels) and rejects a zero chunk size. Maintenance is real and recent, and still one person: Luke Curley (`kixelated`) authored almost every commit, with a handful from others.

This binary calls fork-only API, so a swap is a rewrite of the session driver:

- `publish_data` sends raw script tags. `rml_rtmp` 0.8.0 only has `publish_metadata`, which takes a parsed struct.
- `handle_input`, `request_connection`, and `request_publishing` take the elapsed time since the session was created. Upstream reads a clock inside the session and does not take that argument.
- `ClientSessionAny` and `ServerSessionAny` are the typestate enum the read loop matches on. Upstream keeps one struct and mutates it.

`rtmp-rs` is maintained and speaks RTMPS, but its publisher sends audio only, so it cannot relay a video ingest. The xiu `rtmp` crate is maintained, but publishing goes through that server's hub rather than a session we drive. Handshake and chunking stay in `kodecs-rtmp`. Reconnect, fanout, and destination state stay here.

## One source

A source is `rtmp` or `browser`, and `SourceSlot` owns whichever one is active. The first claim wins. The loser gets `NetStream.Publish.BadName` on RTMP or HTTP 409 on WHIP, and dropping the claim frees the slot. Both claims push the same `Fanout` of FLV tags, so the relay does not grow a second path.

WHIP is `POST /api/whip` (SDP offer, SDP answer) and `DELETE /api/whip`. The answer is ice-lite with one host candidate, gathered before the response, so there is no trickle. Candidates whose address is not an IP (mDNS `.local` names) are removed from the offer. The browser sends the connectivity check, and the reply goes to that packet's source.

A saved destination with the relay running and no source shows `waiting_for_source`. `connecting` means a source is up and that destination is dialing.

## WebRTC crate

`str0m` 0.26.0 (MIT OR Apache-2.0). `webrtc` 0.21.4 is the same license and was released later (2026-12-14 versus 2026-11-22), and it is the larger stack: ICE, DTLS, SRTP, SCTP, interceptors, and data channels for one recv-only session. `str0m` is sans-io and the path it actually tests is a server receiving media from a browser. Crypto is `str0m-rust-crypto` 0.7 (RustCrypto, MIT OR Apache-2.0) rather than the default aws-lc-rs build, which compiles C and is the one that would put a new toolchain into the image.

## Opus to AAC

Video stays H264. The server enables H264 and disables VP8, VP9, AV1, H.265, and H.266. The page ranks the browser's H264 profiles as `42e01f`, then `42001f`, then `4d001f`, then `640c1f`. RTP is depacketized to Annex B and rewritten as length-prefixed AVCC NALs plus an `AVCDecoderConfigurationRecord`. A destination that needs a keyframe sends PLI, and FIR when the session can send that request.

Audio cannot stay Opus. RTMP destinations need AAC. `opus-decoder` 0.1.1 (MIT OR Apache-2.0) turns each Opus packet into 48 kHz PCM, and `filmcraft-aac` 0.9.0 (MIT OR Apache-2.0) encodes AAC-LC access units. fdk-aac is not linked: the Fraunhofer license is neither MIT nor Apache-2.0, it grants no patent license, and Debian keeps the library in non-free. `opus-decoder` is a Rust implementation of the Opus specification, so the image does not build libopus. libopus itself is BSD-3-Clause, which can be shipped beside this license, and it was the fallback if the Rust decoder had failed a browser packet. AAC-LC patents in the old MPEG-4 pool are expired; the encoder's copyright license is the one this binary distributes under.
