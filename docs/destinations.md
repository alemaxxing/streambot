# Add a destination

You add one platform in the dashboard. Stream Bot stores the stream key encrypted and dials that server while a source is publishing. The server URL and the stream key are separate fields. Leave the key out of the server field.

Open http://127.0.0.1:8080. Choose the platform. The name fills in with the platform name. Paste the stream key. Click Add.

YouTube, Twitch, and Facebook fill in the server for you. The server line under the form is the URL that will be stored. Kick, X, LinkedIn, and Custom ask you for the server URL that platform shows you.

A new row says waiting for source until OBS or the browser is publishing. It then says connecting, then live. A failed dial says backoff, and the last error is on that row. Those states are in [Fix a failed stream](troubleshooting.md).

## Send one profile to every platform

Stream Bot does not transcode video. The encoder settings in [Send video from OBS](sources/obs.md) are what every row receives:

- H.264, 1280x720, 30 fps
- 3.5 Mbps CBR
- a keyframe every 2 seconds, and no B-frames
- AAC-LC stereo, 128 kbps, 48 kHz

The browser source asks for the same picture size, frame rate, and bitrate, and it sends 48 kHz AAC. Set OBS to that profile when a browser and OBS should be interchangeable.

2 seconds is the keyframe interval YouTube, Twitch, Facebook, and LinkedIn publish. YouTube and Facebook also say not to exceed 4 seconds. The dashboard warns with `keyframe interval is over 4s` when a passthrough breaks that limit. It also warns with `audio is not AAC` and `audio sample rate is not 44.1 or 48 kHz`.

LinkedIn tells you to use the Baseline profile, because a High or Main profile can introduce B-frames and fail ingest. That is why the shared profile has no B-frames, even where another platform lists 2 B-frames as a recommendation.

## YouTube

The preset server is `rtmps://a.rtmps.youtube.com:443/live2`.

Copy the stream key from YouTube Studio. Click Create, then Go Live, then the Stream tab. YouTube's steps are in [Create a YouTube live stream with an encoder](https://support.google.com/youtube/answer/2907883). The first time you enable live streaming can take up to 24 hours.

YouTube shows an RTMP URL until you click the lock icon in Stream URL. Click it and copy the RTMPS URL. That control is in [Encrypt your stream using RTMPS](https://support.google.com/youtube/answer/10364924). If the host YouTube shows is not `a.rtmps.youtube.com`, or the app is not `live2`, choose Custom and paste the server YouTube shows. Paste only the key in the stream key field.

[Choose live encoder settings, bitrates, and resolutions](https://support.google.com/youtube/answer/2853702) is the settings page:

- Protocol RTMP or RTMPS. YouTube recommends RTMPS.
- Video codec H.264. YouTube also lists H.265 and AV1. Stream Bot does not produce those, so send H.264.
- Frame rate up to 60 fps.
- Keyframe frequency 2 seconds. Do not exceed 4 seconds.
- Audio AAC or MP3, CBR.
- For H.264 at 720p30, the minimum bitrate on that page is 3 Mbps and the recommended bitrate is 8 Mbps. 3.5 Mbps is above the minimum and below the recommended figure.
- The advanced row lists 2 B-frames, 128 kbps stereo, and 44.1 kHz for stereo.

[Live streaming error messages](https://support.google.com/youtube/answer/3006768) says the ingestion stream must contain one audio stream, and that YouTube's pipeline requires audio on all videos. A video-only OBS output fails that check. The browser source sends a silent AAC track when the mic is off.

That same error list tells you to correct the audio sample rate to 44.1 kHz. The shared profile uses 48 kHz. If YouTube reports the sample rate and this stream goes only to YouTube, set OBS to 44.1 kHz. Keep 48 kHz when the same stream also goes to LinkedIn.

## Twitch

The preset server is `rtmps://ingest.global-contribute.live-video.net:443/app`.

That is the secure URL for the ingest named Default, with `/{stream_key}` removed. The list is [Get Ingest Servers](https://dev.twitch.tv/docs/video-broadcast/reference/ingest/) and the live document is [https://ingest.twitch.tv/ingests](https://ingest.twitch.tv/ingests). To use a regional server, choose Custom and paste the `url_template_secure` value with `/{stream_key}` removed.

Retrieve the stream key from the Creator Dashboard, Settings icon, then Stream. Twitch's page is the [Twitch Stream Key FAQ](https://help.twitch.tv/s/article/twitch-stream-key-faq). Resetting the key there means you paste the new key with Replace key on the Stream Bot row.

[Broadcasting Guidelines](https://help.twitch.tv/s/article/broadcasting-guidelines) for x264 at 720p30 lists 1280x720, 3000 kbps, CBR, 25 or 30 fps, a keyframe interval of 2 seconds, preset veryfast to medium, and profile Main or High. The NVENC rows on that page list 2 B-frames. The shared profile uses 3500 kbps and no B-frames so the same stream also fits LinkedIn. 3500 kbps is above Twitch's published 3000 kbps for 720p30 and below the 4500 kbps row for 720p60.

The audio section of that page lists AAC-LC, stereo or mono, a maximum of 160 kbps, and a recommended 96 kbps for maximum compatibility. 128 kbps is under the maximum. The sampling frequency line says any for AAC.

## Kick

Kick has no preset server. The creator dashboard issues the stream URL for your channel.

Log in, open the Streamer Dashboard, and click Channel, then Stream URL and Key. Copy the stream URL into Server. Copy the stream key into Stream key. Kick's page for a failed connect is [OBS or Streamlabs not connecting to KICK](https://help.kick.com/en/articles/14994318-obs-or-streamlabs-not-connecting-to-kick). If you click Reset, Kick does not keep the old key. Paste the new one with Replace key.

That page's requirements are:

- Encoder x264 or H.264 only. H.265 is not supported.
- CBR only. VBR is not supported.
- Maximum bitrate 8,000 kbps.
- Maximum resolution 1920x1080.
- Maximum frame rate 60 fps.
- Audio stereo, 48 kHz maximum.

The shared profile is inside those limits. Kick's page does not publish a keyframe interval. Keep the 2 second interval from the shared profile.

## X

X has no preset server. Live Studio creates a source and shows that source's RTMP URL and stream key. Open [studio.x.com](https://studio.x.com), create a source, and paste the RTMP URL into Server. If Live Studio also shows an RTMPS URL, you can paste that instead. Paste the stream key in the stream key field.

help.x.com did not return X's encoder page from the network this guide was checked on, so this page does not copy a bitrate or a keyframe number from a third party. Use the shared profile. The dashboard warns when the keyframe interval is over 4 seconds. A black picture on X, with the row still live, is in [Fix a failed stream](troubleshooting.md).

## LinkedIn

LinkedIn has no preset server. Each event has its own ingest URL.

Open the event in Events Admin, then Media Studio. Choose the key type and click Get key. Copy the Ingest URL into Server and the stream key into Stream key. LinkedIn's steps are [Go live to your LinkedIn Live Event using a custom stream (RTMP)](https://www.linkedin.com/help/linkedin/answer/a564446). Creating a Live event is limited to members who meet LinkedIn's access criteria. That page states the criteria.

[LinkedIn Live Video encoder settings](https://www.linkedin.com/help/linkedin/answer/a567498) lists:

- 16:9
- 720p recommended, 1080p maximum
- 30 fps
- a keyframe every 2 seconds
- 3.5 Mbps recommended, 6 Mbps maximum
- AAC at 128 kbps and 48 kHz
- H.264 video and AAC audio
- RTMP or RTMPS

The same page says to use the Baseline profile instead of High or Main. Higher profiles can introduce B-frames and timestamp issues that prevent ingest. The shared profile is this table, with Baseline and no B-frames.

If LinkedIn says the stream key expired, click Generate key in Media Studio and paste the new key with Replace key.

## Facebook

The preset server is `rtmps://rtmp-api.facebook.com:443/rtmp`.

That is the server half of `secure_stream_url` in [Get started with the Live Video API](https://developers.facebook.com/docs/live-video-api/getting-started). The page tells streaming software to split the URL into `rtmps://rtmp-api.facebook.com/rtmp/` and the key that follows `/rtmp/`.

In the product UI, go to [facebook.com/live/create](https://www.facebook.com/help/587160588142067), choose where to post, click Go live, and choose Streaming software. Copy the Server URL and the stream key Facebook shows. Those clicks are on [Go live on Facebook using streaming software](https://www.facebook.com/help/587160588142067). If the host or the path Facebook shows is not `rtmp-api.facebook.com` and `/rtmp`, choose Custom and paste the server Facebook shows. Facebook requires RTMPS.

[Live Video API reference](https://developers.facebook.com/docs/live-video-api/reference) says a live video must include both audio and video, must be H.264 and AAC, must not exceed 8 hours, and must not change settings mid-broadcast. The keyframe line is 2 seconds recommended, and do not exceed 4 seconds. For 720p at 30 fps the video bitrate range is 1,500 to 4,000 kbps. Audio is AAC low complexity, 44.1 kHz or 48 kHz, 128 kbps preferred and 256 kbps maximum, stereo. 3.5 Mbps and 48 kHz sit inside those ranges.

[Support for Live Video API](https://developers.facebook.com/docs/live-video-api/support/) says the API requires audio, and a video-only stream ends. The account also has to be at least 60 days old, and the Page or professional mode profile needs at least 100 followers. Both the reference and the getting-started page state that.

## Custom

Choose Custom when the platform gives you a server URL, or when you are sending to the local sink in [Get Stream Bot live](getting-started.md).

Paste an `rtmp://` or `rtmps://` URL of the form `host[:port]/app`. Stream Bot fills in port 1935 for `rtmp` and port 443 for `rtmps`. Paste the stream key in the stream key field. A URL that already contains the key is rejected. The error says to pass the stream key separately.

`--dest` accepts `rtmp://` and `rtmps://`. Use `name=url` and put the key in the environment variable described in [Configuration](configuration.md). The older form, with the key in the URL, still works.
