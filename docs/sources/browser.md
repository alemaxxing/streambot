# Send video from the browser

You capture a camera, a screen, or a rectangle in the dashboard, and you send it to the destinations you already added. Stream Bot passes the H.264 video through. It transcodes the audio from Opus to AAC-LC at 48 kHz stereo.

Start Stream Bot first. Add destinations with [Add a destination](../destinations.md).

## Open a page the browser will capture from

Open http://127.0.0.1:8080 or http://localhost:8080.

Camera and screen capture need a secure page. Those two names count. A plain `http://` address that is not loopback does not, and the page says `open this page on http://127.0.0.1 or http://localhost`.

If the page shows a token field, paste the dashboard token and click Save token. The token stays in that tab until you close it.

## Pick a source

Click Camera to preview the camera. The Mic box is checked by default. Clear it when you do not want the microphone.

Click Screen, then pick the entire screen, a window, or a tab in the browser picker. Screen includes system or tab audio when the browser offers it.

Click Area for the same share. The page says `Drag a rectangle on the preview, then Go live.` Drag that rectangle. Area sends the rectangle instead of the whole share. The width and height are forced to even numbers, because H.264 rejects odd dimensions.

The preview plays in the page. Go live stays disabled until the preview has a video track.

The page asks the camera or the display for 1280x720 at 30 fps. On Go live it asks the encoder for 3.5 Mbps. A screen or an area is marked as detail. A camera is marked as motion.

## Go live

Click Go live.

The status line changes to `Publishing · browser ·` and a bitrate. A Live badge appears on the preview. Each enabled destination moves from waiting for source to connecting, then to live.

Click Stop to end it. The status line returns to Idle.

If the microphone is off, or the screen share has no audio, the page still sends a silent audio track. YouTube and Facebook require an audio track. That silent track is how a browser publish satisfies them. OBS does not add one for you. See [Fix a failed stream](../troubleshooting.md).

## One publisher

One source can publish at a time. Starting the browser while OBS is publishing shows `a publisher is already connected`. Starting OBS while the browser is live is rejected the same way. Click Stop, or disconnect OBS, and then start the other one.

A browser that offers no H.264 is rejected. The page shows `offer has no H264; video is passed through and is not transcoded`. A browser that offers no Opus shows `offer has no Opus; audio is transcoded to AAC`.

## UDP

The browser reaches Stream Bot over UDP as well as the dashboard port. The binary binds that UDP port on `0.0.0.0` and an ephemeral port, and it prints `whip udp` at startup.

`STREAMBOT_WHIP_UDP` sets the bind address, for example `0.0.0.0:5004`. The Docker image sets that value. Publish `5004/udp` on the same address as the dashboard. [Run Stream Bot with Docker](../docker.md) does that.

`STREAMBOT_WHIP_IP` is the address put in the ICE candidate when you set it. Leave it unset when the dashboard Host header is already an address the browser can reach. On a loopback page, Stream Bot also advertises the machine's other interfaces, because a loopback-only candidate does not connect from Chrome.

There is no environment variable for how often Stream Bot asks the browser for a keyframe. It asks about every 2 seconds, and also when a destination is waiting on a keyframe. Two requests are at least 200 milliseconds apart. The request is a PLI, or a FIR when the session can send one. A browser only emits a keyframe when asked. One keyframe at the start leaves a player that joins later on a black frame.

The full list of variables is in [Configuration](../configuration.md).
