# Contributing

You can change Stream Bot and send a pull request to the `dev` branch. The display name is Stream Bot. The crate, the binary, and the image are `streambot`.

## Set up

Install a stable Rust toolchain, with rustfmt and clippy. `rust-toolchain.toml` names the channel.

Install ffmpeg and ffprobe. `cargo test` publishes a test pattern with ffmpeg.

For the area-capture tests, install Node.js 22 and Google Chrome, then run `npm ci` at the repo root.

## Check your change

From a clean checkout, run the same checks CI runs for Rust:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test -- --nocapture
```

When you change `tests/area-capture.test.mjs`, `tests/area-capture.browser.mjs`, or `src/area-capture.js`:

```bash
npm ci
npm run test:area
```

When you change the relay, ingest, or browser capture, also run the proof that covers that path. The commands and what each one checks are in [AGENTS.md](AGENTS.md).

## Rules that the code already enforces

Do not log a stream key or the dashboard token. `Secret` prints `[redacted]`.

Do not transcode video. An RTMP ingest is forwarded as sent. Browser video stays H264. Browser audio is the exception: Opus is encoded to AAC-LC, because RTMP destinations need AAC. Do not link fdk-aac.

Do not turn off TLS certificate checks. `STREAMBOT_TLS_CA` adds PEM roots. It does not disable verification.

A dashboard bind outside loopback requires a token. Keep that check.

New dependencies must be compatible with MIT OR Apache-2.0.

These are not features of this project: merged chat, recording, scenes or a compositor, video transcoding, analytics, and a hosted service.

## Pull requests

Branch from `dev`. Fill in the pull request template. Say what you ran.

By submitting a change you agree that it is licensed under MIT OR Apache-2.0, the same terms as the rest of the repository.

## Reports

Use the bug report or feature request form. Do not paste a stream key or the dashboard token into an issue.

Report a vulnerability through [SECURITY.md](SECURITY.md), not a public issue.

This project uses [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
