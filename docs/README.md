# Stream Bot docs

Stream Bot is a self-hosted relay. One RTMP ingest, or one browser capture, is sent live to many RTMP or RTMPS destinations. Video is not transcoded. The same binary serves the dashboard.

These pages are the place to learn that without reading the source. Open the one row that matches what you are doing.

## Open this page

| You are doing this | Page | Kind |
| --- | --- | --- |
| Install it and see a destination go live | [Get Stream Bot live](getting-started.md) | Tutorial |
| Send video from OBS | [Send video from OBS](sources/obs.md) | How-to |
| Send a camera, a screen, or an area from the browser | [Send video from the browser](sources/browser.md) | How-to |
| Add YouTube, Twitch, Kick, X, LinkedIn, Facebook, or a custom URL | [Add a destination](destinations.md) | How-to |
| Run the Docker image or Compose | [Run Stream Bot with Docker](docker.md) | How-to |
| A row says backoff, the picture is black, or there is no audio | [Fix a failed stream](troubleshooting.md) | How-to |
| A short answer, including what Stream Bot does not do | [Questions](faq.md) | How-to |
| Every flag, `STREAMBOT_` variable, file path, port, and default | [Configuration](configuration.md) | Reference |
| Every HTTP route and SSE event | [HTTP API](http-api.md) | Reference |
| Stream key encryption, `master.key`, the dashboard token, and the threat model | [Security](security.md) | Explanation |
| How ingest, WHIP, the relay, the store, and the dashboard fit | [Architecture](architecture.md) | Explanation |
| Why a dependency or a behavior was chosen | [Decisions](decisions.md) | Explanation |
| The recorded v1 run | [v1 proof](v1-proof.md) | Explanation |

## Names

The display name is Stream Bot. The binary, the crate, the image, and the data directory are `streambot`.

## Not in this binary

Merged chat, recording, scenes, a compositor, video transcoding, analytics, and a hosted service are not features. Do not look for pages about them.
