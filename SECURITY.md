# Security

## Reporting a vulnerability

Do not open a public issue for a security report.

Alexandros Avlastimidis: replace `CONTACT_PLACEHOLDER` with the email or form that should receive vulnerability reports. Until you replace it, this file has no working contact.

Send the report to CONTACT_PLACEHOLDER. Include the commit or version, what an attacker can reach, and what they gain. Leave stream keys and the dashboard token out of the report.

## Supported versions

No release is published. The maintained line is the `dev` branch. `Cargo.toml` says `0.1.0`.

## What this binary protects

Stream keys saved by the dashboard are encrypted at rest with XChaCha20-Poly1305. The key file is `master.key` in the data directory: 32 random bytes, mode `0600` on Unix. `destinations.json` stores ciphertext. If `master.key` is missing while `destinations.json` is still there, Stream Bot refuses to start and does not create a replacement key.

Logs and the status API replace a stream key with `[redacted]`.

The dashboard is the control plane. Anyone who can call it can add destinations. A bind outside loopback requires `STREAMBOT_DASHBOARD_TOKEN`. Send that token as `Authorization: Bearer`. An empty token counts as unset. The Docker image binds `0.0.0.0:8080` and exits when the token is empty.

RTMP ingest listens on `127.0.0.1:1935` by default. A listen address outside loopback requires `STREAMBOT_INGEST_KEY`. When that key is set, the stream name must match it. The ingest accepts one publisher.

RTMPS certificate checks stay on. `STREAMBOT_TLS_CA` is a PEM file of extra CA certificates. The public roots are always used.

The longer model, including what a token does not protect, is in [docs/security.md](docs/security.md).
