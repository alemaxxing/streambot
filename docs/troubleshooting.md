# Fix a failed stream

You match the dashboard text to one section below. The status line is the sentence at the top of the page. Each destination row has a state and a last error. Stream keys in those errors are replaced with `[redacted]`.

The row states are:

| What the row says | What it means |
| --- | --- |
| waiting for source | The relay is running and no publisher is connected. The row is not dialing. |
| connecting | A publisher is up and this row is dialing. |
| live | Stream Bot is sending media. The bitrate column is the send rate. |
| backoff | The last dial failed. Stream Bot retries while you are publishing and the relay is running. |
| stopped | The relay is paused. Click Resume next to Relay. |
| disabled | The row is off. Click Enable on that row. |

The status line says Idle when nothing is publishing. It says `Publishing · rtmp ·` or `Publishing · browser ·`, then a bitrate, while a source is up. Warnings are appended on that same line. The warnings are `keyframe interval is over 4s`, `audio is not AAC`, `audio sample rate is not 44.1 or 48 kHz`, and `v1 only supports H.264/AVC. Set the encoder to H.264/AVC`. They appear only while an RTMP publisher is connected. An interval of exactly 4 seconds does not warn. A browser source clears them.

## Bad stream key

Symptom. The row says backoff. Last error is `publish rejected` and a code in parentheses. The bitrate stays `0 kbps`.

Cause. TCP and the RTMP connect succeeded. The destination rejected the publish. The code is the one that server sent. A wrong or reset stream key is the usual case.

Fix. On that row, type the current key into the new-key field and click Replace key. Copy the key again from the platform page in [Add a destination](destinations.md). Kick and Twitch both drop the previous key when you reset it. LinkedIn expires an event key. The row dials again on its own. You do not restart Stream Bot.

## Bad host or server URL

Symptom. The row says backoff. Last error is one of these:

- `resolve <host> timed out`
- `resolve <host>:` and an operating-system message
- `no address for <host>`
- `connect to rtmp://…` or `connect to rtmps://…` and `timed out`
- `connect to rtmp://…` or `connect to rtmps://…` and `Connection refused`
- `connect rejected` and a code in parentheses
- `tls handshake:` and a certificate error

Cause. `resolve` and `no address` mean the host name did not resolve. `Connection refused` and `timed out` mean the host resolved and the TCP connection failed. The v1 run recorded a down sink as `connect to rtmp://127.0.0.1:<port>/live: Connection refused (os error 111)`. `connect rejected` means TCP worked and the server rejected the app name. `tls handshake` means the RTMPS certificate did not verify.

Fix. Read the server on the row. It is the app URL without the key. For YouTube, Twitch, and Facebook, compare it with the preset in [Add a destination](destinations.md). For Kick, X, LinkedIn, and Custom, paste the server the platform is showing today. Remove the row and add it again when the host changed. A key-only mistake is Replace key, not a new URL.

For `tls handshake`, Stream Bot trusts the built-in public CAs, plus the PEM file in `STREAMBOT_TLS_CA` when that variable is set. Certificate checks stay on. Set `STREAMBOT_TLS_CA` to your CA's PEM file and restart. Stream Bot reads that file at startup and keeps the result until the restart. A bad file aborts startup. The CA bundle in the Docker image is not the store Stream Bot reads.

## Reconnecting

Symptom. The row flips between connecting and backoff. Last error stays on the row while the state is backoff. Other rows can stay live.

Cause. That destination failed and Stream Bot is retrying it. The first wait is 1 second. Later waits are 2 seconds. It keeps retrying while a publisher is connected and the relay is running. A backoff on one row does not stop the others.

Fix. Read the last error and use the bad-key or bad-host section. Click Resume if the relay says stopped. Destinations dial only while a publisher is connected. A row that sits on waiting for source is not reconnecting. Start OBS or click Go live.

A source that drops does not immediately tear the publish down. Stream Bot holds the session for 10 seconds. The process log says `holding the publish across a source gap`, then `resumed publish on a keyframe` if the source returns.

## Faster than real time

Symptom. The row stays live. Viewers see a short jump forward, not a sped-up backlog. The process log contains `streambot: destination <name> dropping to the next keyframe`. A full socket window logs `socket stalled, waiting for a keyframe` and then continues from the next keyframe.

Cause. Sending a backlog in one burst would play it faster than real time. When media time is more than 300 ms behind the wall clock, Stream Bot drops to the next keyframe and continues at 1x. The dashboard does not print the words "faster than real time". The log line is the signal.

Fix. A single jump is the relay catching up. If the log line repeats, the path to that destination is too slow for the bitrate. Lower the encoder bitrate in [Send video from OBS](sources/obs.md). If the row then falls to backoff with `destination write timed out`, the socket made no progress for 5 seconds and the retry path above takes over.

## No audio

Symptom. YouTube or Facebook rejects the stream, or viewers hear nothing. The Stream Bot status line may include `audio is not AAC` or `audio sample rate is not 44.1 or 48 kHz`. A missing audio track does not by itself add a warning. The warning appears when audio packets arrive and break a rule.

Cause. [YouTube's error list](https://support.google.com/youtube/answer/3006768) says to provide one audio stream, and that YouTube's pipeline requires audio on all videos. [Facebook's reference](https://developers.facebook.com/docs/live-video-api/reference) says live video must include audio and video. [Facebook's support page](https://developers.facebook.com/docs/live-video-api/support/) says a video-only stream ends. OBS sends no audio when no audio track is selected. The browser source adds a silent AAC track when the mic is off, so a browser publish still has an audio track.

Fix. In OBS, check audio track 1, set the track bitrate to 128, set the sample rate to 48 kHz, and set channels to Stereo. The clicks are in [Send video from OBS](sources/obs.md). Confirm the status line no longer shows the audio warnings. For a YouTube-only stream, YouTube's error list asks for 44.1 kHz stereo. That note is in [Add a destination](destinations.md).

## Black picture on X

Symptom. The X row says live and has a bitrate. X shows a black picture. The status line may include `keyframe interval is over 4s`.

Cause. Stream Bot does not transcode video, and a player needs a keyframe before it can show a picture. Stream Bot waits for a keyframe before it sends media, because opening the RTMP session earlier leaves a connected encoder with a black picture. A browser only emits a keyframe when asked. Stream Bot asks about every 2 seconds. An OBS keyframe interval over 4 seconds trips the dashboard warning. YouTube and Facebook both say not to exceed 4 seconds.

Fix. In OBS, set Keyframe Interval to `2` and set the profile to baseline with `bframes=0`. The clicks are in [Send video from OBS](sources/obs.md). Publish again and confirm the status line has no keyframe warning. For a browser source, leave the page open so it can answer the keyframe request. The process log says `resumed publish on a keyframe` after a stall.

## The page will not capture

Symptom. Camera or Screen does nothing useful, and the note says `open this page on http://127.0.0.1 or http://localhost`. Or Go live shows `a publisher is already connected`.

Cause. Capture needs a secure page. `http://127.0.0.1` and `http://localhost` count. Any other plain `http://` host does not. `a publisher is already connected` means OBS, or another browser tab, already holds the one publisher slot.

Fix. Open http://127.0.0.1:8080. Click Stop, or stop OBS, and click Go live again. The browser path, including the UDP port, is in [Send video from the browser](sources/browser.md).

## OBS on another machine cannot connect

Symptom. OBS on a second machine fails to connect. Stream Bot on this machine is listening, and OBS on this machine works with `rtmp://127.0.0.1:1935/live`.

Cause. `127.0.0.1` on the second machine is that machine, not the one running Stream Bot. The default ingest bind is `127.0.0.1:1935`, so another machine cannot open it. A firewall can still block a bind you open on purpose. The dashboard stays on `127.0.0.1:8080` unless you set `--http` and a token.

Fix. Restart Stream Bot with `--listen 0.0.0.0:1935` and `--ingest-key` set to a long random string. In OBS, set Server to `rtmp://<this-machine>:1935/live` and set Stream Key to that same string. `<this-machine>` is an address the second machine can route to. Leave the dashboard on loopback unless you mean to expose it. Binding the dashboard beyond loopback requires `STREAMBOT_DASHBOARD_TOKEN`. Both rules are in [Security](security.md).
