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
