# Stream Bot

Stream Bot is a self-hosted RTMP relay. It takes one incoming stream and forwards that stream, unchanged, to each RTMP or RTMPS destination you add.

## Run it with Docker

Build the image:

```bash
docker build -t streambot .
```

Pick a token and start the container. Inside the image the dashboard binds `0.0.0.0:8080`, and Stream Bot exits if `STREAMBOT_DASHBOARD_TOKEN` is empty. Publish both ports on `127.0.0.1` so other machines cannot open the dashboard.

```bash
export STREAMBOT_DASHBOARD_TOKEN=choose-a-long-token
docker run --name streambot --rm \
  -e STREAMBOT_DASHBOARD_TOKEN \
  -p 127.0.0.1:1935:1935 \
  -p 127.0.0.1:8080:8080 \
  -v streambot-data:/data \
  streambot
```

Replace `choose-a-long-token` with a long random string before you start. Leave this terminal open. Saved keys and `master.key` stay in the `streambot-data` volume.

From this directory, with the token exported, Compose builds and runs the same image:

```bash
docker compose up --build
```

## Run the binary

```bash
cargo build --release
./target/release/streambot
```

RTMP ingest listens on `0.0.0.0:1935`. The dashboard listens on `127.0.0.1:8080`. A loopback dashboard does not need a token.

## Open the dashboard

Open http://127.0.0.1:8080.

If you set a token, paste it into the token field and click Save token. The token stays in that tab until you close it.

## Add a destination

Choose the platform in the menu, paste the stream key, and click Add.

Choose YouTube. The server is `rtmps://a.rtmps.youtube.com:443/live2`. Paste the stream key from YouTube Studio.

Choose Twitch. The server is `rtmps://ingest.global-contribute.live-video.net:443/app`. Paste the stream key from your Twitch dashboard.

Choose Facebook. The server is `rtmps://rtmp-api.facebook.com:443/rtmp`. Paste the stream key Facebook shows you.

Choose Kick, X, or LinkedIn. Paste the server URL that platform shows you, then paste the stream key. Leave the stream key out of the server field.

The same YouTube add from the shell:

```bash
curl -sS -X POST http://127.0.0.1:8080/api/destinations \
  -H "authorization: Bearer $STREAMBOT_DASHBOARD_TOKEN" \
  -H "content-type: application/json" \
  -d '{"name":"YouTube","key":"YOUR_STREAM_KEY","preset":"youtube"}'
```

Drop the authorization header when you started the binary and did not set a token.

## Go live from your browser

Open the dashboard on http://127.0.0.1:8080 or http://localhost:8080. Camera and screen capture need a secure page. Those two names count. A plain `http://` address that is not loopback does not, and the browser will refuse the capture.

Click Camera, or click Screen and pick the entire screen, a window, or a tab in the browser's picker. Click Area for the same share, then drag a rectangle on the preview. Screen and Area include system or tab audio when the browser offers it. The Mic box adds the microphone. A preview plays in the page. Click Go live to send that preview to the destinations. Area sends the rectangle instead of the whole share. Click Stop to end it.

The page sends the video as H264 and the audio as Opus. Stream Bot passes the video through and transcodes the audio to AAC. One source can publish at a time. Starting the browser while OBS is publishing is rejected, and the other way around is rejected too. Disconnect the one you are not using, then start the other.

The browser reaches Stream Bot over UDP as well as the dashboard port. The binary binds that UDP port on an ephemeral port and prints `whip udp` at startup. `STREAMBOT_WHIP_UDP` sets the bind address, for example `0.0.0.0:5004`. The image sets that value. Publish `5004/udp` on the same address as the dashboard. `STREAMBOT_WHIP_IP` is the address put in the ICE candidate when the browser's Host header is not already an IP.

## Point OBS at the ingest

Open Settings, then Stream.

Set Service to Custom.

Set Server to `rtmp://127.0.0.1:1935/live`.

Set Stream Key to `live`.

Click OK. Use that server when OBS is on the same machine. If OBS is on another machine, publish port 1935 on an address that machine can reach. Stream Bot accepts one publisher and does not check this stream key. A second publisher is rejected until the first one disconnects.

## Go live

Click Start Streaming.

## Check status

The status line changes from Idle to Publishing and shows whether the source is `rtmp` or `browser`, plus a bitrate.

Before a source is publishing, a saved destination shows waiting for source. It is not dialing yet. It connects after a publisher connects. A destination row then shows connecting while it dials, then live and a bitrate while Stream Bot is sending to it. Backoff means that row is retrying, and the last error is in the row. Stopped means the relay is stopped. Click Resume next to the destinations.

From the shell:

```bash
curl -sS http://127.0.0.1:8080/api/status \
  -H "authorization: Bearer $STREAMBOT_DASHBOARD_TOKEN"
```

Drop the authorization header when you did not set a token.

## Reference

### Flags and environment variables

`--listen` or `STREAMBOT_LISTEN` is the RTMP ingest address. The default is `0.0.0.0:1935`.

`--http` or `STREAMBOT_HTTP` is the dashboard address. The default is `127.0.0.1:8080`.

`--dashboard-token` or `STREAMBOT_DASHBOARD_TOKEN` is the dashboard token. An empty value counts as unset. A dashboard address that is not loopback requires a token.

`--data-dir` or `STREAMBOT_DATA_DIR` is the data directory. The default is the `streambot` folder in your user data directory. On Linux that is `$XDG_DATA_HOME/streambot`, or `~/.local/share/streambot` when `XDG_DATA_HOME` is unset.

`--dest` may be repeated. `STREAMBOT_DEST` is a comma-separated list of `rtmp://host[:port]/app/key` entries. Those destinations are not saved. When you pass `--dest`, the environment list is ignored. `--dest` does not accept `rtmps://`. Add RTMPS destinations in the dashboard.

`STREAMBOT_TLS_CA` is a PEM file of extra CA certificates for RTMPS. The public roots are always used. Certificate checks stay on. Stream Bot reads the file on the first RTMPS connection and keeps that result until you restart it.

The image sets `STREAMBOT_LISTEN=0.0.0.0:1935`, `STREAMBOT_HTTP=0.0.0.0:8080`, `STREAMBOT_WHIP_UDP=0.0.0.0:5004`, and `STREAMBOT_DATA_DIR=/data`.

`STREAMBOT_WHIP_UDP` is the UDP address for a browser source. Unset, the binary binds `0.0.0.0` on an ephemeral port. `STREAMBOT_WHIP_IP` overrides the ICE candidate address. Leave it unset when the dashboard Host header is already the address the browser can reach.

### Ports

Port 1935 is the RTMP ingest. Port 8080 is the dashboard. Port 5004 in the image is the browser UDP port. Publish the dashboard and the UDP port on `127.0.0.1` unless other machines should open them.

### Data directory

`master.key` is 32 random bytes, mode 0600. It encrypts stream keys. Back it up. If you lose it, saved destinations cannot be decrypted. Stream Bot will not create a new master key while `destinations.json` is still there.

`destinations.json` holds the saved destinations. The stream keys in that file are ciphertext.

`--dest` and `STREAMBOT_DEST` are not written here.

In Docker this directory is `/data` on the `streambot-data` volume. The process runs as uid 65532. A directory you bind-mount must be writable by that user.

### Security

Stream keys are encrypted at rest with XChaCha20-Poly1305. Logs and the status API replace a key with `[redacted]`.

Set a dashboard token whenever the dashboard is not bound to loopback. The image binds `0.0.0.0` and will not start without a token. Prefer `-p 127.0.0.1:8080:8080`.

Anyone who can open the dashboard can add destinations. Send the token as `Authorization: Bearer`.

Back up `master.key` with the data directory. Keep that file as private as the stream keys it protects.

### Troubleshooting

If a destination's last error contains `tls handshake`, the RTMPS certificate did not verify. Stream Bot trusts the built-in public CAs, plus the PEM in `STREAMBOT_TLS_CA` when that variable is set. A private CA, a wrong hostname, or a proxy that substitutes certificates fails this check. Set `STREAMBOT_TLS_CA` to your CA's PEM file and restart. The CA bundle in the image is not the store Stream Bot reads.

If a destination stays on backoff, read the last error on that row. Stream Bot waits 1 second, then 2, then 4, then 8 seconds between tries, and keeps retrying while you are publishing and the relay is running. Check the server URL and the stream key. Click Replace key on that row if the key is wrong. Click Resume if the relay says stopped. Destinations connect only while a publisher is connected.

## License

MIT OR Apache-2.0. See `LICENSE-MIT` and `LICENSE-APACHE`.
