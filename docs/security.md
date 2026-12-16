# Security

This page states how stream keys are stored, how the dashboard token works, what a non-loopback bind requires, and the boundary around those controls. Flag names and paths are in [Configuration](configuration.md). Routes are in [HTTP API](http-api.md). How the pieces connect is in [Architecture](architecture.md).

## Stream keys at rest

A saved stream key is encrypted with XChaCha20-Poly1305 before it is written. The implementation is the `chacha20poly1305` crate. The master key is 32 bytes from the operating system random source (`rand` `SysRng`). It is stored raw in `master.key` in the data directory. It is not a passphrase, and it is not wrapped by another key.

Each write uses a new 24-byte nonce. The file stores that nonce as standard base64 in `nonce`. The ciphertext is standard base64 of the AEAD output: the UTF-8 stream key plus a 16-byte tag. The associated data is the destination id as 8 little-endian bytes, so a ciphertext cannot be moved to another id and still decrypt.

`destinations.json` also stores `version` (the number 1), `next_id`, and for each destination `id`, `name`, `url`, and `enabled`. Those fields are plaintext. The URL is the server and application, not the stream key.

On Unix, `master.key` is mode 0600 when it is created and again each time the store opens. `destinations.json` is mode 0600 each time it is written. The write goes to a temporary file in the same directory, is synced, and is then renamed into place. On Windows the mode bits are not set. The files keep the creating user's access list.

If `destinations.json` is present and `master.key` is missing, Stream Bot refuses to open the store and does not mint a new master key. If `master.key` is not 32 bytes, it refuses. If the tag check fails, it refuses, leaves the file in place, and the error does not contain the stream key. A wrong master key and a tampered ciphertext take the same path.

You need both files to recover saved destinations. Copy them together. A new `master.key` cannot decrypt an old `destinations.json`.

Keys you pass with `--dest` or `STREAMBOT_DEST` are not written to this directory. They stay in process memory for the life of the process. A `--dest` value is part of the process arguments. A `STREAMBOT_DEST` value is part of the process environment.

## What the API and logs show

`Secret` formats as `[redacted]` in `Debug` and `Display`. Destination list and status JSON include `key_set` and the server URL, and they do not include the stream key. If a URL ever carried an extra path segment, the response would show `[redacted]` after the application name. Saved URLs are rejected at write time when they contain the key, so the stored URL stops at the application.

Error strings that Stream Bot builds for a destination pass through a replace of that destination's key text with `[redacted]`. The relay log line is scrubbed the same way. The dashboard token is not written to the data directory. A 401 body is `{"error":"unauthorized"}` and does not contain the token you sent.

The comparison of the bearer token walks the full value, including a length difference, and does not return at the first byte that differs. The ingest key comparison walks the full value the same way.

## Dashboard token

The token is the string you pass at startup. Stream Bot trims both ends. An empty result means you did not set a token. The flag `--dashboard-token` replaces `STREAMBOT_DASHBOARD_TOKEN`.

When a token is set, every `/api/` route requires `Authorization: Bearer` and that exact prefix. The HTML page, the favicon, the area-capture script, and files under `/assets/{*path}` load without it, so the browser can show the token field. The page keeps the token in `sessionStorage` under the key `streambot-token` for that tab. It sends the token on later API calls from that tab.

Anyone who can call the API can add a destination, replace a key, or read status. Treat the token as a bearer secret.

Writes from another origin are rejected before the token is checked. The rule is in [HTTP API](http-api.md). Responses do not send CORS headers.

## Binding beyond loopback

Loopback is an address whose IP is loopback: `127.0.0.1`, the rest of `127.0.0.0/8`, and `::1`. A loopback dashboard bind starts without a token.

Any other dashboard address, including `0.0.0.0` and `::`, requires a non-empty token. Stream Bot checks this before it listens, and exits if the token is missing. The Docker image sets `STREAMBOT_HTTP=0.0.0.0:8080`, so the container exits until you set `STREAMBOT_DASHBOARD_TOKEN`.

The default RTMP listen address is `127.0.0.1:1935`. A loopback address starts without an ingest key. When `STREAMBOT_INGEST_KEY` or `--ingest-key` is set, a publish is accepted only when the stream name matches that key. A mismatch is rejected with `NetStream.Publish.BadName` and the description `stream key rejected`. The log line is `streambot: ingest publish rejected`. The presented stream name is not written to the log. The connect log is `streambot: ingest connect` and does not include the application name.

Any other listen address, including `0.0.0.0` and `::`, requires a non-empty ingest key. Stream Bot checks this before it listens, and exits if the key is missing. The Docker image sets `STREAMBOT_LISTEN=0.0.0.0:1935`, so the container exits until you set `STREAMBOT_INGEST_KEY`.

A second publisher is rejected while the first one is connected. The usual publish URL on the same machine is `rtmp://127.0.0.1:1935/live`. With no ingest key, any stream name is accepted. The application name is not checked.

Browser media uses the UDP port from `STREAMBOT_WHIP_UDP`. Signaling is `POST /api/whip` on the dashboard port, which is plain HTTP. The WebRTC session then runs DTLS-SRTP through `str0m`. The SDP itself travels on the dashboard connection.

## RTMPS

Outbound RTMPS verifies the server certificate against the built-in public roots. `STREAMBOT_TLS_CA` adds PEM certificates from a file you choose. Verification is not optional. The file is read on the first RTMPS connection and reused until restart. Stream Bot does not send a client certificate.

The operating system CA bundle, and the `ca-certificates` package in the image, are not that trust store.

## Limits

Saved destination names and server URLs are plaintext on disk.

The master key is a file. A user who can read the data directory can decrypt the saved stream keys.

Keys in `--dest`, `--ingest-key`, and `STREAMBOT_DASHBOARD_TOKEN` on the command line are visible to processes that can read process arguments. Keys in `STREAMBOT_DEST`, `STREAMBOT_INGEST_KEY`, and a token passed only in the environment are visible to processes that can read that environment.

The dashboard does not speak TLS. On a network path, the bearer token and the WHIP SDP are on that HTTP connection.

RTMP ingest on a non-loopback address requires `STREAMBOT_INGEST_KEY`. On loopback the key is optional. A publisher who can open the port and who knows the key can publish. The application name is not checked.

A destination URL is dialed by this process. A caller who can use the API can point a destination at an address the process can reach.

The data directory is created without a forced private mode. The key files are mode 0600 on Unix. A data directory that sits inside a world-readable parent still relies on those file modes.

There is no key-rotation command. You replace a stream key with `POST /api/destinations/{id}/key`, which writes a new nonce and ciphertext. Replacing `master.key` makes the existing file undecryptable.
