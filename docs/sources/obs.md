# Send video from OBS

You point OBS Studio at Stream Bot and send one H.264 stream. Stream Bot copies that video to every destination. It does not transcode video, so the settings below are the settings every platform receives.

Start Stream Bot first. The steps are in [Get Stream Bot live](../getting-started.md). Add each platform with [Add a destination](../destinations.md) before you click Start Streaming.

## Set the ingest

Open Settings, then Stream.

Set Service to Custom.

Set Server to `rtmp://127.0.0.1:1935/live`.

Set Stream Key to `live`.

Click OK.

Use that server when OBS is on the same machine as Stream Bot. The default listen address is `127.0.0.1:1935`. On that loopback address Stream Bot does not require an ingest key, so stream key `live` is accepted. Set `STREAMBOT_INGEST_KEY` when you want the stream name checked, and put the same value in Stream Key. A second publisher is rejected until the first one disconnects. OBS on another machine is in [Fix a failed stream](../troubleshooting.md).

## Set the shared profile

One ingest feeds every destination. Use this profile:

- H.264
- 1280x720
- 30 fps
- 3.5 Mbps CBR
- a keyframe every 2 seconds
- no B-frames
- AAC-LC stereo at 128 kbps and 48 kHz

YouTube, Twitch, Facebook, and LinkedIn each publish a 2 second keyframe interval. YouTube and Facebook say not to go past 4 seconds. The dashboard warns with `keyframe interval is over 4s` when OBS sends a longer interval. Per-platform bitrate and audio notes are in [Add a destination](../destinations.md).

## Set Output

Open Settings, then Output.

Set Output Mode to Advanced.

Open the Streaming tab.

Check audio track 1.

Set the encoder to x264.

Set Rate Control to CBR.

Set Bitrate to `3500`.

Set Keyframe Interval to `2`. The unit in this field is seconds.

Set CPU Usage Preset to veryfast.

Set Profile to baseline.

Set Tune to zerolatency.

In x264 Options, enter `bframes=0`.

Open the Audio tab on the same Output page.

Set the bitrate for track 1 to 128.

Click Apply.

A hardware H.264 encoder can replace x264. Set it to CBR, 3500 kbps, a 2 second keyframe interval, and 0 B-frames. Pick a baseline profile when the encoder offers one. LinkedIn tells you to use Baseline, because a High or Main profile can fail ingest. That page is linked from [Add a destination](../destinations.md).

## Set Video

Open Settings, then Video.

Set Output (Scaled) Resolution to `1280x720`.

Set Common FPS Values to `30`.

Click Apply.

## Set Audio

Open Settings, then Audio.

Set Sample Rate to 48 kHz.

Set Channels to Stereo.

Click OK.

YouTube's encoder page lists 44.1 kHz for stereo. The shared profile stays at 48 kHz because the browser source sends 48 kHz and LinkedIn asks for 48 kHz. Both rates pass the dashboard check. The YouTube note is in [Add a destination](../destinations.md).

## Go live

Click Start Streaming.

The Stream Bot status line changes to `Publishing · rtmp ·` and a bitrate. Each enabled destination leaves waiting for source, shows connecting, then shows live.

Click Stop Streaming when you are done. The status line returns to Idle.
