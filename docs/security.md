# Security

This page states how stream keys are stored, how the dashboard token works, what a non-loopback bind requires, and the boundary around those controls. Flag names and paths are in [Configuration](configuration.md). Routes are in [HTTP API](http-api.md). How the pieces connect is in [Architecture](architecture.md).

## Stream keys at rest

A saved stream key is encrypted with XChaCha20-Poly1305 before it is written. The implementation is the `chacha20poly1305` crate. The master key is 32 bytes from the operating system random source (`rand` `SysRng`). It is stored raw in `master.key` in the data directory. It is not a passphrase, and it is not wrapped by another key.

Each write uses a new 24-byte nonce. The file stores that nonce as standard base64 in `nonce`. The ciphertext is standard base64 of the AEAD output: the UTF-8 stream key plus a 16-byte tag. Version `2` binds the associated data to the destination id, the canonical server URL, the name, and the enabled flag. A ciphertext moved to another id, or a row whose URL, name, or enabled flag was edited on disk, does not decrypt. `enabled` is included because a toggle already writes a new nonce and ciphertext. Version `1` bound only the destination id. Stream Bot still opens a version `1` file, then rewrites it as version `2`.

`destinations.json` stores `version` (`2` for a file this process writes), `next_id`, and for each destination `id`, `name`, `url`, and `enabled`. Those fields are plaintext. The URL is `rtmp://` or `rtmps://`, the host, the port, and the application. It has no userinfo and no stream key.

On Unix, `master.key` is mode 0600 when it is created and again each time the store opens. `destinations.json` is mode 0600 each time it is written. The write goes to a temporary file in the same directory, is synced, and is then renamed into place. On Windows the mode bits are not set. The files keep the creating user's access list.

If `destinations.json` is present and `master.key` is missing, Stream Bot refuses to open the store and does not mint a new master key. If `master.key` is not 32 bytes, it refuses. If every row fails the tag check, it refuses, leaves the file in place, and the error does not contain the stream key. A wrong master key takes that path. On a version `2` file, one row that fails the tag check is skipped when another row decrypts. The warning names the destination id and does not include the URL or the key. A version `1` file with any failed tag check is refused and is not rewritten.

You need both files to recover saved destinations. Copy them together. A new `master.key` cannot decrypt an old `destinations.json`.

Keys you pass inside `--dest` or `STREAMBOT_DEST` are not written to this directory. They stay in process memory for the life of the process. A key inside a `--dest` value is part of the process arguments. A key inside `STREAMBOT_DEST` is part of the process environment. `--dest name=url` does not contain the key. The key is the environment variable described in [Configuration](configuration.md). The first use of the older URL form logs one warning that other local users can read the key.

## What the API and logs show

`Secret` formats as `[redacted]` in `Debug` and `Display`. Destination list and status JSON include `key_set` and the server URL, and they do not include the stream key. The stored and displayed URL is `scheme://host:port/app`. A URL with userinfo, a space, a control character, or an extra path segment is rejected. `Debug` output and error strings do not include userinfo. If a URL that is not a saved destination still has an extra path segment, the response shows `[redacted]` after the application name.

Error strings that Stream Bot builds for a destination pass through a replace of that destination's key text with `[redacted]`. The relay log line is scrubbed the same way. The dashboard token is not written to the data directory. A 401 body is `{"error":"unauthorized"}` and does not contain the token you sent.

The dashboard token is a `Secret`. The bearer check and the ingest key check each hash both strings with SHA-256 and compare those equal-length digests with `subtle` `ConstantTimeEq`. The comparison does not return at the first differing byte.

## Dashboard token

The token is the string you pass at startup. Stream Bot trims both ends. An empty result means you did not set a token. The flag `--dashboard-token` replaces `STREAMBOT_DASHBOARD_TOKEN`.

When a token is set, every `/api/` route requires `Authorization: Bearer` and that exact prefix. The HTML page, the favicon, the area-capture script, and files under `/assets/{*path}` load without it, so the browser can show the token field. The page keeps the token in `sessionStorage` under the key `streambot-token` for that tab. It sends the token on later API calls from that tab.

Anyone who can call the API can add a destination, replace a key, or read status. Treat the token as a bearer secret.

## Host header

Every request is rejected unless `Host` is on the allowlist. The built-in names are `localhost`, `127.0.0.1`, and `[::1]`, on any port, plus the bound address on the bound port. `STREAMBOT_ALLOWED_HOSTS` adds names. The list, and how a LAN name is added for Docker, is in [Configuration](configuration.md).

A rejected request gets 421 and the plain body `unrecognized host`. This runs before the token check, on pages, assets, `/api/events`, and `/api/whip`.

A page whose name resolves to `127.0.0.1` can send `Origin` and `Host` that match each other. The allowlist rejects that name unless you added it. Loopback names stay allowed so the published Docker port `127.0.0.1:8080` and `localhost:8080` open without an extra name. Those names match any port because Docker can publish a host port that is not the port inside the container.

Writes still require `Origin` to be absent or to name an allowed host. `GET` does not use that rule. The status codes are in [HTTP API](http-api.md). Responses do not send CORS headers.

## Binding beyond loopback

Loopback is an address whose IP is loopback: `127.0.0.1`, the rest of `127.0.0.0/8`, and `::1`. A loopback dashboard bind starts without a token.

Any other dashboard address, including `0.0.0.0` and `::`, requires a non-empty token. Stream Bot checks this before it listens, and exits if the token is missing. The Docker image sets `STREAMBOT_HTTP=0.0.0.0:8080`, so the container exits until you set `STREAMBOT_DASHBOARD_TOKEN`.

The default RTMP listen address is `127.0.0.1:1935`. A loopback address starts without an ingest key. When `STREAMBOT_INGEST_KEY` or `--ingest-key` is set, a publish is accepted only when the stream name matches that key. A mismatch is rejected with `NetStream.Publish.BadName` and the description `stream key rejected`. The log line is `streambot: ingest publish rejected`. The presented stream name is not written to the log. The connect log is `streambot: ingest connect` and does not include the application name.

Any other listen address, including `0.0.0.0` and `::`, requires a non-empty ingest key. Stream Bot checks this before it listens, and exits if the key is missing. The Docker image sets `STREAMBOT_LISTEN=0.0.0.0:1935`, so the container exits until you set `STREAMBOT_INGEST_KEY`.

A second publisher is rejected while the first one is connected. The usual publish URL on the same machine is `rtmp://127.0.0.1:1935/live`. With no ingest key, any stream name is accepted. The application name is not checked.

Browser media uses the UDP port from `STREAMBOT_WHIP_UDP`. Signaling is `POST /api/whip` on the dashboard port, which is plain HTTP. The WebRTC session then runs DTLS-SRTP through `str0m`. The SDP itself travels on the dashboard connection.

## RTMPS

Outbound RTMPS verifies the server certificate against the built-in public roots. `STREAMBOT_TLS_CA` adds PEM certificates from a file you choose. Verification is not optional. The file is read at startup and reused until restart. A bad file aborts startup. Stream Bot does not send a client certificate.

The operating system CA bundle, and the `ca-certificates` package in the image, are not that trust store.

## Limits

Saved destination names and server URLs are plaintext on disk.

The master key is a file. A user who can read the data directory can decrypt the saved stream keys.

Keys in `--dest`, `--ingest-key`, and `STREAMBOT_DASHBOARD_TOKEN` on the command line are visible to processes that can read process arguments. A key passed only in the environment, including `STREAMBOT_DEST`, `STREAMBOT_INGEST_KEY`, the per-name destination key variable, and a dashboard token, is visible to processes that can read that environment. `name=url` keeps the destination key out of the command line.

The dashboard does not speak TLS. On a network path, the bearer token and the WHIP SDP are on that HTTP connection.

RTMP ingest on a non-loopback address requires `STREAMBOT_INGEST_KEY`. On loopback the key is optional. A publisher who can open the port and who knows the key can publish. The application name is not checked.

A destination URL is dialed by this process. A caller who can use the API can point a destination at an address the process can reach.

The data directory is created without a forced private mode. The key files are mode 0600 on Unix. A data directory that sits inside a world-readable parent still relies on those file modes.

There is no key-rotation command. You replace a stream key with `POST /api/destinations/{id}/key`, which writes a new nonce and ciphertext. Replacing `master.key` makes the existing file undecryptable.
