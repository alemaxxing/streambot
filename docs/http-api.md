# HTTP API

The dashboard and this API are the same process. The default base URL is `http://127.0.0.1:8080`. Bind and token settings are in [Configuration](configuration.md). What the token does and does not cover is in [Security](security.md).

Routes that return JSON use `Content-Type: application/json`. `GET /api/status`, `GET /api/destinations`, and `GET /api/presets` send `Cache-Control: no-store`.

## Authentication

You set a token with `--dashboard-token` or `STREAMBOT_DASHBOARD_TOKEN`. When a token is set, every route under the API section below requires this header:

```text
Authorization: Bearer TOKEN
```

The scheme is the exact prefix `Bearer `, including the space and that capitalization. A missing header, a wrong token, and a different scheme all return 401:

```json
{"error":"unauthorized"}
```

The response does not echo the token. `/`, `/favicon.svg`, `/area-capture.js`, and `/assets/{*path}` do not require the token.

When no token is set, those API routes accept requests with no `Authorization` header. A non-loopback dashboard refuses to start without a token, so this only happens on loopback.

Every route, including `/`, `/favicon.svg`, `/area-capture.js`, `/assets/{*path}`, `/api/events`, and `/api/whip`, requires a `Host` header on the allowlist. The allowlist is `localhost`, `127.0.0.1`, `[::1]`, the bound address on the bound port, and `STREAMBOT_ALLOWED_HOSTS`. Anything else returns 421 and a plain body:

```text
unrecognized host
```

This check runs first. The names and the Docker LAN case are in [Configuration](configuration.md).

Writes are `POST`, `PUT`, `PATCH`, and `DELETE`. A write is rejected with 403 when `Sec-Fetch-Site` is present and is not `same-origin` or `none`. A write is also rejected when `Origin` is present and its host is not on that same allowlist. A missing `Origin` is allowed. The body is:

```json
{"error":"cross-origin request rejected"}
```

This origin check runs after the host check and before the token check. `GET` does not use it. Responses do not send `Access-Control-Allow-Origin`.

A request that does not match a route returns 404 with an empty body. A known route with the wrong method returns 405.

Validation errors from Stream Bot return JSON `{"error":"MESSAGE"}`. The status is 400 for a bad request, 404 when the destination id is unknown (`unknown destination ID`), and 500 when the store lock is poisoned. A body that is not JSON returns 400 and a plain text body that starts with `Failed to parse the request body as JSON`. A JSON object that is missing a required field returns 422 and a plain text body that starts with `Failed to deserialize the JSON body into the target type`. A path id `cli-N` returns 409 and JSON `{"error":"command-line destinations cannot be changed"}`. Any other id that is not an integer returns 400 and a plain text body that starts with `Invalid URL:`.

Extra JSON fields are ignored.

## Pages and files

### GET /

The dashboard HTML. `Content-Type` is `text/html; charset=utf-8`. `Cache-Control` is `no-store`. The token is not required.

### GET /area-capture.js

The area-capture script. `Content-Type` is `text/javascript; charset=utf-8`. `Cache-Control` is `no-store`.

### GET /favicon.svg

The favicon. `Content-Type` is `image/svg+xml`. `Cache-Control` is `no-store`. The page requests this path with query `v=3`. The query is not required.

### GET /assets/{*path}

One embedded file. Any other path, including a path that climbs out of the directory, returns 404 with an empty body.

| Path | Content-Type | Cache-Control |
| --- | --- | --- |
| `/assets/tokens.css` | `text/css; charset=utf-8` | `no-store` |
| `/assets/components.css` | `text/css; charset=utf-8` | `no-store` |
| `/assets/logo.svg` | `image/svg+xml` | `no-store` |
| `/assets/logos/option-3.svg` | `image/svg+xml` | `no-store` |
| `/assets/logos/option-3-mark.svg` | `image/svg+xml` | `no-store` |
| `/assets/fonts/geist-sans-400.woff2` | `font/woff2` | `public, max-age=86400` |
| `/assets/fonts/geist-sans-500.woff2` | `font/woff2` | `public, max-age=86400` |
| `/assets/fonts/geist-sans-600.woff2` | `font/woff2` | `public, max-age=86400` |
| `/assets/fonts/geist-mono-400.woff2` | `font/woff2` | `public, max-age=86400` |
| `/assets/fonts/OFL.txt` | `text/plain; charset=utf-8` | `public, max-age=86400` |

## Status

### GET /api/status

The current snapshot. The shape is the same object sent on `GET /api/events`.

```bash
curl -sS http://127.0.0.1:8080/api/status
```

With a token:

```bash
curl -sS http://127.0.0.1:8080/api/status \
  -H "authorization: Bearer $STREAMBOT_DASHBOARD_TOKEN"
```

```json
{
  "relaying": true,
  "ingest": {
    "publishing": false,
    "source": null,
    "bitrate": 0,
    "warnings": [],
    "width": null,
    "height": null,
    "fps": null
  },
  "destinations": [],
  "listen": {
    "host": "127.0.0.1",
    "port": 1935,
    "url": "rtmp://127.0.0.1:1935/live",
    "key_required": false,
    "key": "live"
  }
}
```

`relaying` is the relay switch. It starts `true`. `false` means destination tasks are stopped. Ingest still accepts a publisher.

`ingest.publishing` is `true` while a publisher holds the source slot. `ingest.source` is `rtmp`, `browser`, or `null`. `ingest.bitrate` is bits per second over the last 2 seconds of bytes read from the RTMP publisher. It is 0 when nothing is publishing. Browser bytes are not added to this meter.

`ingest.width` and `ingest.height` are the picture size from the latest video sequence header. `ingest.fps` is the video frame rate over the last 2 seconds of frame timestamps. Each is `null` when nothing is publishing, or before that value is known.

`ingest.warnings` is a list of strings. Stream Bot sets it only while the source is `rtmp`, and clears it otherwise. H.264/AVC tags are still forwarded. A video tag that is not H.264/AVC is not relayed. The strings are:

| Warning | When it appears |
| --- | --- |
| `keyframe interval is over 4s` | Two video keyframes are more than 4 seconds apart. An interval of exactly 4 seconds does not warn. |
| `audio is not AAC` | An audio tag's format is not AAC. |
| `audio sample rate is not 44.1 or 48 kHz` | An AAC sequence header names another sample rate. |
| `v1 only supports H.264/AVC. Set the encoder to H.264/AVC` | The video tag is Enhanced RTMP or a codec other than AVC. |

`destinations` lists saved destinations, then command-line destinations from `--dest` and `STREAMBOT_DEST`. Each row is:

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | number or string | A saved id is a number. The first saved destination is 1. A command-line id is `cli-` plus its number, for example `cli-1`. |
| `name` | string | The name you set. |
| `url` | string | Server URL with the port filled in. The stream key is not included. |
| `enabled` | bool | The stored enabled flag. This stays as you set it when the relay is stopped. |
| `key_set` | bool | `true` when a stream key is stored. The key is never returned. |
| `state` | string | One of the states below. |
| `bitrate` | number | Bits per second over the last 2 seconds of bytes written to that destination. 0 unless `state` is `live`. |
| `last_error` | string or null | Set only while `state` is `backoff`. The stream key text is replaced with `[redacted]`. |

`state` is derived in this order:

| State | Condition |
| --- | --- |
| `disabled` | The destination is disabled, or `relaying` is false. |
| `waiting_for_source` | Enabled, relay running, no publisher. |
| `connecting` | A publisher is up and this destination is dialing, or it is waiting for the first keyframe. |
| `live` | Bytes are being written. |
| `backoff` | The last dial failed and the relay is waiting to try again. |

Delete, enable, and key replacement accept a saved number. A `cli-N` id returns 409. The dashboard omits those buttons on a command-line row.

`listen` is the RTMP address to paste into OBS. `host` is the bound address, or `127.0.0.1` when the bind is `0.0.0.0` or `::`. `port` is the bound port. `url` is `rtmp://` plus that host, the port, and `/live`. `key_required` is true when `--ingest-key` or `STREAMBOT_INGEST_KEY` is set. `key` is `live` when no ingest key is set. When an ingest key is set, `key` is omitted. The value is not in this object and not in `GET /api/events`.

### GET /api/ingest-key

Returns the ingest stream key for the OBS field. The TCP peer must be a loopback address. Any other peer gets 403:

```json
{"error":"ingest key is only shown on loopback"}
```

```json
{"key":"live"}
```

`Cache-Control` is `no-store`. The token rules match the other API routes. The response is the configured ingest key when one is set, and `live` when it is not.

### GET /api/events

Server-Sent Events of the same snapshot as `GET /api/status`. The event has no name. The payload is one `data:` line of compact JSON. The first event is sent immediately. The next event follows about every 400 milliseconds. If 15 seconds pass without an event, the server writes an empty SSE comment (`:`).

The response is `text/event-stream` and `Cache-Control: no-cache`. The token rules match the other API routes. The stream stays open.

```bash
curl -sS -N -H "accept: text/event-stream" http://127.0.0.1:8080/api/events
```

A store failure on a later tick sends `data:` with `{"error":"MESSAGE"}` instead of a snapshot.

## Presets

### GET /api/presets

The seven platform presets, in this order. `key_label` is `Stream key` for each of them. `url` is the server with the default port filled in, or `null` when you must send a server URL. `server_label` is `null` when `url` is set.

```bash
curl -sS http://127.0.0.1:8080/api/presets
```

| `id` | `name` | `url` | `server_label` |
| --- | --- | --- | --- |
| `youtube` | YouTube | `rtmps://a.rtmps.youtube.com:443/live2` | `null` |
| `twitch` | Twitch | `rtmps://ingest.global-contribute.live-video.net:443/app` | `null` |
| `kick` | Kick | `null` | `Stream URL` |
| `x` | X | `null` | `RTMP URL` |
| `linkedin` | LinkedIn | `null` | `Ingest URL` |
| `facebook` | Facebook | `rtmps://rtmp-api.facebook.com:443/rtmp` | `null` |
| `custom` | Custom | `null` | `Server URL` |

The response object is `{"presets":[...]}`. Each preset has `id`, `name`, `url`, `server_label`, and `key_label`.

## Destinations

Saved destinations live in the data directory. The stream key is encrypted at rest. The JSON below never includes it.

A destination URL you supply is `rtmp://` or `rtmps://`, then `host[:port]/app`. One path segment. No stream key in the URL. The default port is 1935 for `rtmp` and 443 for `rtmps`. A query string is discarded.

### GET /api/destinations

```json
{"destinations":[]}
```

Each item has `id`, `name`, `url`, `enabled`, and `key_set`.

```bash
curl -sS http://127.0.0.1:8080/api/destinations
```

### POST /api/destinations

Creates a destination and returns 201 with that object. The body is:

| Field | Required | Meaning |
| --- | --- | --- |
| `name` | yes | Trimmed. Empty is rejected. Control characters are rejected. |
| `key` | yes | The stream key. Empty is rejected. It is not returned. |
| `preset` | no | A preset `id`. An unknown id returns 400 `unknown preset ID`. |
| `url` | when the preset has no server | Ignored when the preset has a fixed server. |

YouTube, Twitch, and Facebook ignore `url` and store their preset server. Kick, X, LinkedIn, and Custom require `url`. If you omit `preset`, `url` is required and the error names `destination url`. If you set a preset that needs a server and omit `url`, the error names that preset's `server_label` (`Stream URL`, `RTMP URL`, `Ingest URL`, or `Server URL`).

```bash
curl -sS -X POST http://127.0.0.1:8080/api/destinations \
  -H "content-type: application/json" \
  -d '{"name":"Example","key":"docs-example-key","preset":"custom","url":"rtmp://127.0.0.1/live"}'
```

```json
{"id":1,"name":"Example","url":"rtmp://127.0.0.1:1935/live","enabled":true,"key_set":true}
```

A fixed preset:

```bash
curl -sS -X POST http://127.0.0.1:8080/api/destinations \
  -H "content-type: application/json" \
  -d '{"name":"YouTube","key":"docs-example-key","preset":"youtube"}'
```

The stored `url` is `rtmps://a.rtmps.youtube.com:443/live2`.

### DELETE /api/destinations/{id}

Deletes that saved destination. Returns 204 with an empty body. An unknown id returns 404. A command-line id such as `cli-1` returns 409 `command-line destinations cannot be changed`.

```bash
curl -sS -X DELETE http://127.0.0.1:8080/api/destinations/1
```

### POST /api/destinations/{id}/enabled

Body: `{"enabled":true}` or `{"enabled":false}`. Returns 204. The relay applies the change without a restart. An unknown id returns 404. A command-line id returns 409 `command-line destinations cannot be changed`.

```bash
curl -sS -X POST http://127.0.0.1:8080/api/destinations/1/enabled \
  -H "content-type: application/json" \
  -d '{"enabled":false}'
```

### POST /api/destinations/{id}/key

Body: `{"key":"NEW"}`. Returns 204. An empty key returns 400 `stream key is empty`. An unknown id returns 404. A command-line id returns 409 `command-line destinations cannot be changed`. The new key is encrypted and the previous ciphertext is replaced.

```bash
curl -sS -X POST http://127.0.0.1:8080/api/destinations/1/key \
  -H "content-type: application/json" \
  -d '{"key":"docs-example-key"}'
```

## Relay switch

### POST /api/relay

Body: `{"relaying":true}` or `{"relaying":false}`. Returns 200 and the same shape. `false` drops every destination connection and stops new dials. Ingest keeps running. `true` lets destinations dial again while a publisher is connected. The switch starts `true`.

```bash
curl -sS -X POST http://127.0.0.1:8080/api/relay \
  -H "content-type: application/json" \
  -d '{"relaying":false}'
```

```json
{"relaying":false}
```

## Browser source

### POST /api/whip

WHIP offer. The body is the SDP, as bytes. It must be UTF-8 and it must contain `v=0`. `Content-Type` on the request is not required.

Success is 201. `Content-Type` is `application/sdp`. `Location` is `/api/whip`. `Cache-Control` is `no-store`. The body is the SDP answer.

A body that is not an SDP offer returns 400 `{"error":"expected an SDP offer"}`. When a publisher already holds the slot, RTMP or browser, the response is 409 `{"error":"a publisher is already connected"}`. Other rejections return 400 and `{"error":"MESSAGE"}`.

There is one session. The location does not include an id.

### DELETE /api/whip

Stops the browser session. Returns 204 when a session was stopped. Returns 404 with an empty body when none is running.
