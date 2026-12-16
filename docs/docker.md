# Run Stream Bot with Docker

You build the image in this repository and run it with a dashboard token and an ingest key. The container listens on every interface, so it exits when either value is missing. Publish the ports on `127.0.0.1` when other machines should not open the dashboard.

You need Docker. The commands below are run from the repository directory.

## Build and run

Pick a long token and a long ingest key, then start the container:

```bash
export STREAMBOT_DASHBOARD_TOKEN=choose-a-long-token
export STREAMBOT_INGEST_KEY=choose-an-ingest-key
docker build -t streambot .
docker run --name streambot --rm \
  -e STREAMBOT_DASHBOARD_TOKEN \
  -e STREAMBOT_INGEST_KEY \
  -p 127.0.0.1:1935:1935 \
  -p 127.0.0.1:8080:8080 \
  -p 127.0.0.1:5004:5004/udp \
  -v streambot-data:/data \
  streambot
```

Replace `choose-a-long-token` and `choose-an-ingest-key` with long random strings before you start. Leave this terminal open. OBS on the host uses that ingest key as its stream key.

The image sets `STREAMBOT_LISTEN=0.0.0.0:1935`, `STREAMBOT_HTTP=0.0.0.0:8080`, `STREAMBOT_WHIP_UDP=0.0.0.0:5004`, and `STREAMBOT_DATA_DIR=/data`. The process log shows:

```text
listening 0.0.0.0:1935
dashboard http://0.0.0.0:8080
whip udp 0.0.0.0:5004
```

An empty `STREAMBOT_DASHBOARD_TOKEN` makes the process exit. The error says a non-loopback address requires `--dashboard-token` or `STREAMBOT_DASHBOARD_TOKEN`. An empty `STREAMBOT_INGEST_KEY` also makes the process exit. That error says a non-loopback address requires `--ingest-key` or `STREAMBOT_INGEST_KEY`.

## Open the dashboard

Open http://127.0.0.1:8080.

`127.0.0.1` and `localhost` are allowed `Host` names, on the published port, so this command does not need `STREAMBOT_ALLOWED_HOSTS`. A LAN hostname is not in that list. Set `STREAMBOT_ALLOWED_HOSTS` to the name the browser uses. When the published dashboard port is not 8080, put that port on the entry. The forms are in [Configuration](configuration.md).

The page shows a token field because the process inside the container binds `0.0.0.0`. Paste the token and click Save token. The token stays in that tab until you close it.

Requests without the token get HTTP 401 and `unauthorized`.

OBS on the host uses server `rtmp://127.0.0.1:1935/live` and the ingest key you set. The browser on the host uses the same dashboard URL. Port 5004/udp is the browser media port. [Send video from the browser](sources/browser.md) explains that path.

## Compose

With `STREAMBOT_DASHBOARD_TOKEN` and `STREAMBOT_INGEST_KEY` exported, Compose builds and runs the same image. The Compose file sets `STREAMBOT_LISTEN` to `0.0.0.0:1935`, publishes `1935/tcp`, `8080/tcp`, and `5004/udp` on `127.0.0.1`, and mounts the `streambot-data` volume at `/data`.

```bash
export STREAMBOT_DASHBOARD_TOKEN=choose-a-long-token
export STREAMBOT_INGEST_KEY=choose-an-ingest-key
docker compose up --build
```

Compose refuses to start when `STREAMBOT_DASHBOARD_TOKEN` or `STREAMBOT_INGEST_KEY` is unset.

## Where the files go

Saved destinations and `master.key` stay in the `streambot-data` volume, on `/data` inside the container. The process runs as uid 65532 and gid 65532. A directory you bind-mount in place of the volume must be writable by that user.

`master.key` is the encryption key for stream keys. Back it up with the volume. Losing it means saved destinations cannot be decrypted. Details are in [Security](security.md).

## A sink on the host

From inside the container, `127.0.0.1` is the container, not the host. OBS on the host still publishes to `rtmp://127.0.0.1:1935/live`, because that port is published on the host. A destination Stream Bot dials, such as the local sink in [Get Stream Bot live](getting-started.md), needs an address the container can route to. Do not point that destination at the container's own `127.0.0.1`.

## Stop

Press Ctrl+C in the `docker run` or `docker compose` terminal. `docker run --rm` removes the container and leaves the volume. Start the same command again and the saved destinations are still there.
