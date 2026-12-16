# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

No release is published. The entries below are merged pull requests on `dev`, newest first inside each group. Titles come from `gh pr list --state merged --base dev`.

## [Unreleased]

### Added

- feat(capture): match the platform 720p stream profile ([#18](https://github.com/alemaxxing/streambot/pull/18))
- feat(dashboard): restyle the live page ([#12](https://github.com/alemaxxing/streambot/pull/12))
- feat(site): add the Stream Bot landing page ([#11](https://github.com/alemaxxing/streambot/pull/11))
- feat(dashboard): add area capture for a shared screen ([#9](https://github.com/alemaxxing/streambot/pull/9))
- feat(ingest): go live from the browser ([#10](https://github.com/alemaxxing/streambot/pull/10))
- feat(dashboard): dark design system and mockup ([#8](https://github.com/alemaxxing/streambot/pull/8))
- test(e2e): v1 proof run ([#7](https://github.com/alemaxxing/streambot/pull/7))
- feat(packaging): add a Docker image and a start-to-live README ([#6](https://github.com/alemaxxing/streambot/pull/6))
- feat(destinations): add platform presets and prove RTMPS ([#5](https://github.com/alemaxxing/streambot/pull/5))
- feat(dashboard): serve a local web dashboard ([#4](https://github.com/alemaxxing/streambot/pull/4))
- feat(store): encrypt saved destination keys at rest ([#3](https://github.com/alemaxxing/streambot/pull/3))
- feat(relay): fan one ingest out to many destinations ([#2](https://github.com/alemaxxing/streambot/pull/2))
- feat(relay): ingest one RTMP publish and relay it ([#1](https://github.com/alemaxxing/streambot/pull/1))

### Fixed

- fix(relay): faster failure detection and recovery ([#19](https://github.com/alemaxxing/streambot/pull/19))
- fix(relay): survive source restarts and stalls ([#17](https://github.com/alemaxxing/streambot/pull/17))
- fix(whip): negotiate RTX and follow a receive-rate REMB ([#16](https://github.com/alemaxxing/streambot/pull/16))
- fix(relay): pace each destination to the media clock ([#15](https://github.com/alemaxxing/streambot/pull/15))
- fix(whip): request a keyframe every two seconds ([#14](https://github.com/alemaxxing/streambot/pull/14))
- fix(whip): advertise reachable ICE candidates on a wildcard bind ([#13](https://github.com/alemaxxing/streambot/pull/13))
