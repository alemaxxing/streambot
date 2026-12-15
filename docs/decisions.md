# Decisions

## RTMP layer

`kodecs-rtmp` 0.4 (MIT, maintained through December 2026) handles the handshake, chunk codec, AMF0, and both server and client sessions, including video, audio, and script publish. `rml_rtmp` 0.8.0 is the same design and speaks ffmpeg, but its last release was April 2023. `rtmp-rs` is maintained and does RTMPS, but its publisher sends audio only, so it cannot relay a video ingest. The xiu `rtmp` crate is maintained, but publishing goes through that server's hub rather than a session we drive. A handshake and chunk layer of our own would repeat digest and chunk-state work that already interoperates with ffmpeg; this step uses the maintained library and keeps reconnect, fanout, and destination state in streambot.
