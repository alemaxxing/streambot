use super::{log_state, note, Meter, PublishError, SourceWatch, DEFAULT_FRAME, SOURCE_GAP};
use crate::model::{redact_stream_url, Destination, Phase};
use crate::rtmp;
use crate::session::{is_video_keyframe, is_video_sequence, Fanout, MediaKind, MediaPacket};
use crate::status::StatusSink;
use crate::timeouts::{self, WRITE_STALL};
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::sync::{broadcast, Mutex};

pub(super) async fn forward(
    dest: &Destination,
    weak: &mut Weak<Fanout>,
    packets: &mut broadcast::Receiver<MediaPacket>,
    sources: &mut SourceWatch,
    state: &mut Phase,
    sink: &Option<StatusSink>,
    tls: &crate::tls::Tls,
) -> Result<(), PublishError> {
    if weak.upgrade().is_none() {
        return Ok(());
    }
    // Resolve and connect while waiting for the first keyframe. Media stays
    // held until that keyframe, and a fast failure (bad name, refused port)
    // is not stuck behind the keyframe wait. The join lives in its own block
    // so the keyframe borrow ends before `pump` reads the same receiver.
    let (mut tcp, first_key) = {
        let dial = super::publish::dial(dest);
        tokio::pin!(dial);
        let key_wait = wait_for_keyframe(weak, packets);
        tokio::pin!(key_wait);
        let mut tcp = None;
        let mut first_key = None;
        loop {
            tokio::select! {
                biased;
                result = &mut dial, if tcp.is_none() => {
                    tcp = Some(result?);
                }
                result = &mut key_wait, if first_key.is_none() => {
                    first_key = Some(result?);
                }
            }
            if matches!(first_key, Some(None)) {
                return Ok(());
            }
            if tcp.is_some() && matches!(first_key, Some(Some(_))) {
                break;
            }
        }
        (
            tcp.expect("dial finished"),
            first_key
                .expect("keyframe wait finished")
                .expect("keyframe"),
        )
    };
    let meter = sink.as_ref().map(|sink| &sink.meter);
    if dest.tls() {
        let host = dest.host();
        let target = redact_stream_url(dest.url());
        let mut tls = crate::tls::connect(tls, host, tcp)
            .await
            .map_err(|err| PublishError::from_tls(&target, err))?;
        let (session, started) = super::publish::open_session(&mut tls, dest, meter).await?;
        let (reader, writer) = tokio::io::split(tls);
        pump(
            reader, writer, session, dest, weak, packets, sources, started, meter, state, sink,
            first_key,
        )
        .await
    } else {
        let (session, started) = super::publish::open_session(&mut tcp, dest, meter).await?;
        let (reader, writer) = tcp.into_split();
        pump(
            reader, writer, session, dest, weak, packets, sources, started, meter, state, sink,
            first_key,
        )
        .await
    }
}

/// Stay connecting until a video keyframe exists. Opening the RTMP session
/// earlier makes the platform show a connected encoder with a black picture.
/// A source that never sends one errors at [`timeouts::KEYFRAME`] and the
/// destination retries with backoff.
async fn wait_for_keyframe(
    weak: &Weak<Fanout>,
    packets: &mut broadcast::Receiver<MediaPacket>,
) -> Result<Option<MediaPacket>, PublishError> {
    ask_keyframe(weak);
    let deadline = tokio::time::sleep(timeouts::KEYFRAME);
    tokio::pin!(deadline);
    loop {
        if weak.upgrade().is_none() {
            return Ok(None);
        }
        tokio::select! {
            biased;
            _ = &mut deadline => {
                if weak.upgrade().is_none() {
                    return Ok(None);
                }
                return Err(timeouts::keyframe_error().into());
            }
            result = packets.recv() => {
                match result {
                    Ok(packet) if starts_at_keyframe(&packet) => return Ok(Some(packet)),
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => ask_keyframe(weak),
                    Err(broadcast::error::RecvError::Closed) => return Ok(None),
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn pump<R, W>(
    mut reader: R,
    writer: W,
    mut session: rtmp::Outbound,
    dest: &Destination,
    weak: &mut Weak<Fanout>,
    packets: &mut broadcast::Receiver<MediaPacket>,
    sources: &mut SourceWatch,
    started: Instant,
    meter: Option<&Meter>,
    state: &mut Phase,
    sink: &Option<StatusSink>,
    first_key: MediaPacket,
) -> Result<(), PublishError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let writer = Arc::new(Mutex::new(writer));
    let mut pace = Pace::new(first_key.timestamp);
    let mut stats = OutStats::default();
    let mut last_video = u32::MAX;
    let mut last_audio = u32::MAX;
    let mut video_step = DEFAULT_FRAME;
    {
        let mut writer = writer.lock().await;
        super::publish::send_prelude(&mut *writer, &mut session, weak, meter, &pace).await?;
        let packet = pace.stamp(first_key);
        note_video_step(&mut video_step, last_video, &packet);
        let _ = keep_timestamp(&mut last_video, &mut last_audio, &packet);
        stats.note_video(&packet);
        super::publish::write_media(&mut *writer, &mut session, &packet, meter).await?;
    }
    mark_live(state, meter);
    log_state(dest, state, sink);
    let mut buf = vec![0u8; 16 * 1024];
    let mut need_keyframe = false;
    let mut asked = false;
    // Bytes of one RTMP message. The next packet is pulled only after this
    // message is fully written, so a short socket pause sits in the 256-slot
    // broadcast queue instead of cutting a chunk short. `Lagged` is the queue
    // overflow. No write progress for `WRITE_STALL` (including a message that
    // has not sent its first byte) reconnects. That bound is longer than the
    // 8s pause-proxy test.
    let mut outgoing: Option<Outgoing> = None;
    loop {
        let write_timeout = outgoing
            .as_ref()
            .map(|out| WRITE_STALL.saturating_sub(out.progress.elapsed()));
        tokio::select! {
            biased;
            read = reader.read(&mut buf) => {
                let n = read.map_err(|err| {
                    PublishError::from_io(&err, format!("destination read: {err}"))
                })?;
                if n == 0 {
                    return Err(PublishError::Stopped);
                }
                let mut writer = writer.lock().await;
                super::publish::apply_input(&mut *writer, &mut session, started, &buf[..n], meter).await?;
                if !session.is_publishing() {
                    return Err(PublishError::Stopped);
                }
            }
            done = write_one(&writer, &mut outgoing, meter), if outgoing.is_some() => {
                done?;
            }
            _ = tokio::time::sleep(write_timeout.unwrap_or(WRITE_STALL)), if write_timeout.is_some() => {
                return Err(PublishError::WriteTimeout);
            }
            incoming = packets.recv(), if outgoing.is_none() => {
                match incoming {
                    Ok(packet) => {
                        let decision = admit(&pace, &packet, need_keyframe, asked);
                        need_keyframe = decision.need_keyframe;
                        asked = decision.asked;
                        if decision.ask {
                            ask_keyframe(weak);
                        }
                        if !decision.send {
                            continue;
                        }
                        let mut writer = writer.lock().await;
                        if need_keyframe && starts_at_keyframe(&packet) {
                            rebase_cut(
                                &mut pace,
                                packet.timestamp,
                                Instant::now(),
                                last_video,
                                video_step,
                            );
                            super::publish::send_prelude(&mut *writer, &mut session, weak, meter, &pace).await?;
                            need_keyframe = false;
                            asked = false;
                        }
                        let packet = pace.stamp(packet);
                        note_video_step(&mut video_step, last_video, &packet);
                        if !keep_timestamp(&mut last_video, &mut last_audio, &packet) {
                            continue;
                        }
                        stats.note_video(&packet);
                        queue_media(&mut outgoing, &mut session, &packet)?;
                        drive_now(&mut *writer, &mut outgoing, meter).await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        note(dest, "dropping to the next keyframe");
                        ask_keyframe(weak);
                        match latest_keyframe(packets) {
                            Some(key) => {
                                rebase_cut(
                                    &mut pace,
                                    key.timestamp,
                                    Instant::now(),
                                    last_video,
                                    video_step,
                                );
                                let mut writer = writer.lock().await;
                                super::publish::send_prelude(&mut *writer, &mut session, weak, meter, &pace).await?;
                                let packet = pace.stamp(key);
                                note_video_step(&mut video_step, last_video, &packet);
                                if keep_timestamp(&mut last_video, &mut last_audio, &packet) {
                                    stats.note_video(&packet);
                                    queue_media(&mut outgoing, &mut session, &packet)?;
                                    drive_now(&mut *writer, &mut outgoing, meter).await?;
                                    need_keyframe = false;
                                    asked = false;
                                } else {
                                    need_keyframe = true;
                                    asked = true;
                                }
                            }
                            None => {
                                need_keyframe = true;
                                asked = true;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        note(dest, "holding the publish across a source gap");
                        let Some((next_weak, next_packets)) =
                            wait_source(sources, weak, SOURCE_GAP).await
                        else {
                            return Ok(());
                        };
                        *weak = next_weak;
                        *packets = next_packets;
                        let Some(key) = wait_for_keyframe(weak, packets).await? else {
                            return Ok(());
                        };
                        if last_video != u32::MAX {
                            pace.resume_at(key.timestamp, last_video, video_step, Instant::now());
                        } else {
                            pace = Pace::new(key.timestamp);
                        }
                        let mut writer = writer.lock().await;
                        if let Some(buf) = outgoing.take() {
                            if buf.pos < buf.bytes.len() {
                                super::publish::write_all(&mut *writer, &buf.bytes[buf.pos..], meter).await?;
                            }
                        }
                        super::publish::send_prelude(&mut *writer, &mut session, weak, meter, &pace).await?;
                        let packet = pace.stamp(key);
                        note_video_step(&mut video_step, last_video, &packet);
                        if keep_timestamp(&mut last_video, &mut last_audio, &packet) {
                            stats.note_video(&packet);
                            super::publish::write_media(&mut *writer, &mut session, &packet, meter).await?;
                        }
                        need_keyframe = false;
                        asked = false;
                        outgoing = None;
                        note(dest, "resumed publish on a keyframe");
                    }
                }
            }
        }
        if stats.report(dest, state, meter) {
            log_state(dest, state, sink);
        }
    }
}

struct Outgoing {
    bytes: Vec<u8>,
    pos: usize,
    progress: Instant,
}

impl Outgoing {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            pos: 0,
            progress: Instant::now(),
        }
    }
}

fn queue_media(
    outgoing: &mut Option<Outgoing>,
    session: &mut rtmp::Outbound,
    packet: &MediaPacket,
) -> Result<(), PublishError> {
    let bytes = super::publish::encode_media(session, packet)?;
    if bytes.is_empty() {
        *outgoing = None;
        return Ok(());
    }
    *outgoing = Some(Outgoing::new(bytes));
    Ok(())
}

/// Write whatever the socket will take right now. A full window returns without
/// waiting, so a wedged destination cannot sit in `write_all`.
async fn drive_now<W>(
    sock: &mut W,
    outgoing: &mut Option<Outgoing>,
    meter: Option<&Meter>,
) -> Result<(), PublishError>
where
    W: AsyncWrite + Unpin,
{
    std::future::poll_fn(|cx| match poll_outgoing(sock, outgoing, meter, cx) {
        Poll::Pending => Poll::Ready(Ok(())),
        Poll::Ready(result) => Poll::Ready(result.map(|_| ())),
    })
    .await
}

/// Finish one step of the in-flight message. `true` means the message is fully
/// written. `false` means some bytes landed and the socket then blocked, so the
/// caller can restart the write timeout from that progress. A full window with
/// nothing written stays pending, and the socket's waker wakes this task. The
/// mutex is not held across that wait.
async fn write_one<W>(
    writer: &Mutex<W>,
    outgoing: &mut Option<Outgoing>,
    meter: Option<&Meter>,
) -> Result<bool, PublishError>
where
    W: AsyncWrite + Unpin,
{
    std::future::poll_fn(|cx| {
        let Ok(mut sock) = writer.try_lock() else {
            return Poll::Pending;
        };
        poll_outgoing(&mut *sock, outgoing, meter, cx)
    })
    .await
}

fn poll_outgoing<W>(
    sock: &mut W,
    outgoing: &mut Option<Outgoing>,
    meter: Option<&Meter>,
    cx: &mut Context<'_>,
) -> Poll<Result<bool, PublishError>>
where
    W: AsyncWrite + Unpin,
{
    let Some(buf) = outgoing.as_mut() else {
        return Poll::Ready(Ok(true));
    };
    if buf.bytes.is_empty() {
        *outgoing = None;
        return Poll::Ready(Ok(true));
    }
    let mut wrote = false;
    loop {
        if buf.pos >= buf.bytes.len() {
            *outgoing = None;
            return Poll::Ready(Ok(true));
        }
        match Pin::new(&mut *sock).poll_write(cx, &buf.bytes[buf.pos..]) {
            Poll::Pending => {
                if buf.progress.elapsed() > WRITE_STALL {
                    return Poll::Ready(Err(PublishError::WriteTimeout));
                }
                if wrote {
                    return Poll::Ready(Ok(false));
                }
                return Poll::Pending;
            }
            Poll::Ready(Ok(0)) => return Poll::Ready(Err(PublishError::Stopped)),
            Poll::Ready(Ok(n)) => {
                buf.pos += n;
                buf.progress = Instant::now();
                note_meter(meter, n);
                wrote = true;
            }
            Poll::Ready(Err(err)) => {
                return Poll::Ready(Err(PublishError::from_io(
                    &err,
                    format!("destination write: {err}"),
                )))
            }
        }
    }
}

/// Maps source timestamps onto the timestamps already sent to this destination.
/// Live packets go out when they arrive. A lag cut, a reconnect, or a source
/// gap rebases the mapping so the next timestamp stays monotonic.
pub(super) struct Pace {
    wall: Instant,
    input: u32,
    output: u32,
}

impl Pace {
    fn new(ts: u32) -> Self {
        Self {
            wall: Instant::now(),
            input: ts,
            output: ts,
        }
    }

    fn map(&self, ts: u32) -> u32 {
        self.output.saturating_add(ts.saturating_sub(self.input))
    }

    fn cut_to(&mut self, ts: u32, now: Instant) {
        let elapsed =
            u32::try_from(now.saturating_duration_since(self.wall).as_millis()).unwrap_or(u32::MAX);
        self.output = self.output.saturating_add(elapsed);
        self.input = ts;
        self.wall = now;
    }

    /// A new publish's timestamps start over. The next output dts is the last
    /// one this destination sent, plus one frame.
    fn resume_at(&mut self, input: u32, last_output: u32, frame: u32, now: Instant) {
        let step = frame.clamp(1, 1_000);
        self.output = last_output.saturating_add(step);
        self.input = input;
        self.wall = now;
    }

    pub(super) fn stamp(&self, mut packet: MediaPacket) -> MediaPacket {
        packet.timestamp = self.map(packet.timestamp);
        packet
    }
}

/// `cut_to` follows the wall clock. If this destination already sent a later
/// timestamp (the source ran ahead of the wall), continue from that timestamp
/// so the cut does not rewind the stream.
fn rebase_cut(pace: &mut Pace, ts: u32, now: Instant, last_video: u32, step: u32) {
    pace.cut_to(ts, now);
    if last_video != u32::MAX && pace.map(ts) <= last_video {
        pace.resume_at(ts, last_video, step, now);
    }
}

struct Admit {
    send: bool,
    ask: bool,
    need_keyframe: bool,
    asked: bool,
}

/// Drop packets from before the current timeline, and non-keyframes while this
/// destination is waiting for an IDR. Audio does not move the timeline: a mic
/// that leads the camera used to cut ahead of the next P-frame.
fn admit(pace: &Pace, packet: &MediaPacket, need_keyframe: bool, asked: bool) -> Admit {
    if packet.timestamp < pace.input {
        return Admit {
            send: false,
            ask: false,
            need_keyframe,
            asked,
        };
    }
    let video_key = starts_at_keyframe(packet);
    if need_keyframe && packet.kind == MediaKind::Video && !video_key {
        return Admit {
            send: false,
            ask: !asked,
            need_keyframe: true,
            asked: true,
        };
    }
    if need_keyframe && packet.kind == MediaKind::Audio {
        return Admit {
            send: false,
            ask: false,
            need_keyframe,
            asked,
        };
    }
    Admit {
        send: true,
        ask: false,
        need_keyframe,
        asked,
    }
}

fn note_video_step(step: &mut u32, previous: u32, packet: &MediaPacket) {
    if packet.kind != MediaKind::Video || is_video_sequence(&packet.payload) {
        return;
    }
    if previous != u32::MAX && packet.timestamp > previous {
        let delta = packet.timestamp - previous;
        if (1..1_000).contains(&delta) {
            *step = delta;
        }
    }
}

fn note_meter(meter: Option<&Meter>, n: usize) {
    if n == 0 {
        return;
    }
    if let Some(meter) = meter {
        meter
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .add(n as u64);
    }
}

pub(super) async fn wait_source(
    sources: &mut SourceWatch,
    current: &Weak<Fanout>,
    limit: Duration,
) -> Option<(Weak<Fanout>, broadcast::Receiver<MediaPacket>)> {
    let deadline = tokio::time::sleep(limit);
    tokio::pin!(deadline);
    loop {
        if let Some(next) = fresh_source(sources.borrow().as_ref(), current) {
            return Some(next);
        }
        tokio::select! {
            _ = &mut deadline => return None,
            changed = sources.changed() => {
                if changed.is_err() {
                    return None;
                }
            }
        }
    }
}

fn fresh_source(
    slot: Option<&Weak<Fanout>>,
    current: &Weak<Fanout>,
) -> Option<(Weak<Fanout>, broadcast::Receiver<MediaPacket>)> {
    let weak = slot?;
    if Weak::ptr_eq(weak, current) {
        return None;
    }
    let fanout = weak.upgrade()?;
    let packets = fanout.subscribe();
    Some((Arc::downgrade(&fanout), packets))
}

fn keep_timestamp(last_video: &mut u32, last_audio: &mut u32, packet: &MediaPacket) -> bool {
    let last = match packet.kind {
        MediaKind::Video => last_video,
        MediaKind::Audio => last_audio,
        MediaKind::Script => return true,
    };
    if *last != u32::MAX && packet.timestamp <= *last {
        return false;
    }
    *last = packet.timestamp;
    true
}

fn latest_keyframe(packets: &mut broadcast::Receiver<MediaPacket>) -> Option<MediaPacket> {
    let mut key = None;
    loop {
        match packets.try_recv() {
            Ok(packet) => {
                if starts_at_keyframe(&packet) {
                    key = Some(packet);
                }
            }
            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed) => {
                break
            }
        }
    }
    key
}

#[derive(Default)]
struct OutStats {
    since: Option<Instant>,
    frames: u64,
    keys: u64,
}

impl OutStats {
    fn note_video(&mut self, packet: &MediaPacket) {
        if self.since.is_none() {
            self.since = Some(Instant::now());
        }
        if packet.kind != MediaKind::Video || is_video_sequence(&packet.payload) {
            return;
        }
        self.frames = self.frames.saturating_add(1);
        if is_video_keyframe(&packet.payload) {
            self.keys = self.keys.saturating_add(1);
        }
    }

    /// Log about every 5s and refresh the live bitrate from bytes actually written.
    fn report(&mut self, dest: &Destination, state: &mut Phase, meter: Option<&Meter>) -> bool {
        let Some(since) = self.since else {
            return false;
        };
        if since.elapsed() < Duration::from_secs(5) {
            return false;
        }
        let rate = meter_bps(meter);
        note(
            dest,
            &format!(
                "out bps={rate} frames={} keyframes={} last_error=none",
                self.frames, self.keys
            ),
        );
        self.since = Some(Instant::now());
        self.frames = 0;
        self.keys = 0;
        mark_live(state, meter);
        true
    }
}

fn meter_bps(meter: Option<&Meter>) -> u64 {
    let Some(meter) = meter else {
        return 0;
    };
    meter
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .bits_per_sec()
}

fn mark_live(state: &mut Phase, meter: Option<&Meter>) {
    let bps = meter_bps(meter);
    if let Ok(next) = state.clone().live(bps) {
        *state = next;
    }
}

fn ask_keyframe(weak: &Weak<Fanout>) {
    if let Some(fanout) = weak.upgrade() {
        fanout.request_keyframe();
    }
}

fn starts_at_keyframe(packet: &MediaPacket) -> bool {
    packet.kind == MediaKind::Video && is_video_keyframe(&packet.payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex as StdMutex;
    use std::task::Waker;
    use tokio::io::AsyncWriteExt;
    use tokio::task::JoinHandle;

    #[test]
    fn a_cut_rebases_onto_elapsed_time_and_does_not_rewind() {
        let t0 = Instant::now();
        let mut pace = Pace::new(0);
        pace.wall = t0;
        assert_eq!(pace.map(1000), 1000);
        pace.cut_to(8000, t0 + Duration::from_secs(2));
        assert_eq!(pace.map(8000), 2000);
        assert_eq!(pace.map(8033), 2033);
        pace.resume_at(0, 5000, 33, t0);
        assert_eq!(pace.map(0), 5033);
        assert_eq!(pace.map(1000), 6033);

        let mut ahead = Pace::new(0);
        ahead.wall = t0;
        rebase_cut(&mut ahead, 9000, t0 + Duration::from_secs(1), 5000, 33);
        assert_eq!(ahead.map(9000), 5033);
        assert_eq!(ahead.map(9033), 5066);
    }

    #[test]
    fn a_frame_is_forwarded_when_its_timestamp_is_off_the_wall_clock() {
        let pace = Pace::new(0);
        let late = admit(&pace, &video_tag(33, false), false, false);
        assert!(late.send);
        assert!(!late.need_keyframe);
        let early = admit(&pace, &video_tag(2_000, false), false, false);
        assert!(early.send);
        assert_eq!(pace.input, 0);
        let held = admit(&pace, &video_tag(66, false), true, false);
        assert!(!held.send);
        assert!(held.ask);
        assert!(held.need_keyframe);
        let key = admit(&pace, &video_tag(2_000, true), true, true);
        assert!(key.send);
        assert!(key.need_keyframe);
        assert!(!key.ask);
    }

    #[tokio::test]
    async fn a_destination_does_not_proceed_without_a_keyframe() {
        let fanout = crate::session::Fanout::new();
        let weak = std::sync::Arc::downgrade(&fanout);
        let mut packets = fanout.subscribe();
        fanout.push(crate::session::MediaPacket {
            kind: crate::session::MediaKind::Script,
            timestamp: 0,
            payload: bytes::Bytes::from_static(b"meta"),
        });
        let pending = tokio::spawn(async move { wait_for_keyframe(&weak, &mut packets).await });
        tokio::pin!(pending);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(80)) => {}
            result = &mut pending => panic!("publish proceeded before a keyframe: {result:?}"),
        }
        fanout.push(crate::session::MediaPacket {
            kind: crate::session::MediaKind::Video,
            timestamp: 0,
            payload: bytes::Bytes::from_static(&[0x17, 0x01, 0x00, 0x00, 0x00, 0x65]),
        });
        let got = tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .expect("timed out")
            .expect("task")
            .expect("wait");
        assert!(got.is_some());
    }

    struct RelayRun {
        frames: u64,
        keys: u64,
        asks: u64,
        audio: u64,
        pace_input: u32,
        fed_video: u64,
        fed_audio: u64,
    }

    fn video_tag(timestamp: u32, key: bool) -> MediaPacket {
        let payload: &[u8] = if key {
            &[0x17, 0x01, 0x00, 0x00, 0x00, 0x65]
        } else {
            &[0x27, 0x01, 0x00, 0x00, 0x00, 0x41]
        };
        MediaPacket {
            kind: MediaKind::Video,
            timestamp,
            payload: bytes::Bytes::from_static(payload),
        }
    }

    fn audio_tag(timestamp: u32) -> MediaPacket {
        MediaPacket {
            kind: MediaKind::Audio,
            timestamp,
            payload: bytes::Bytes::from_static(&[0xaf, 0x01, 0x11]),
        }
    }

    /// Packets arrive on one queue. `lead_ms` is how far audio timestamps sit
    /// ahead of video. `admit` forwards on arrival, so audio leading the camera
    /// cannot drop the next P-frame or move the video timeline.
    fn relay_with_audio_lead(lead_ms: u32) -> RelayRun {
        const SPAN_MS: u32 = 5_000;
        let pace = Pace::new(0);
        let mut need_keyframe = false;
        let mut asked = false;
        let mut frames = 0u64;
        let mut keys = 0u64;
        let mut asks = 0u64;
        let mut audio = 0u64;
        struct Arrived {
            wall: u32,
            audio_first: u8,
            packet: MediaPacket,
        }
        let mut evs = Vec::new();
        let mut ts = 33u32;
        while ts <= SPAN_MS {
            let key = ts / 2_000 != ts.saturating_sub(33) / 2_000;
            evs.push(Arrived {
                wall: ts,
                audio_first: 1,
                packet: video_tag(ts, key),
            });
            ts += 33;
        }
        let fed_video = evs.len() as u64;
        let mut audio_ts = lead_ms;
        let mut fed_audio = 0u64;
        while audio_ts <= SPAN_MS + lead_ms {
            let wall = audio_ts - lead_ms;
            if wall <= SPAN_MS {
                evs.push(Arrived {
                    wall,
                    audio_first: 0,
                    packet: audio_tag(audio_ts),
                });
                fed_audio += 1;
            }
            audio_ts += 20;
        }
        evs.sort_by(|a, b| a.wall.cmp(&b.wall).then(a.audio_first.cmp(&b.audio_first)));
        for ev in evs {
            let decision = admit(&pace, &ev.packet, need_keyframe, asked);
            need_keyframe = decision.need_keyframe;
            asked = decision.asked;
            if decision.ask {
                asks += 1;
            }
            if !decision.send {
                continue;
            }
            if need_keyframe && starts_at_keyframe(&ev.packet) {
                need_keyframe = false;
                asked = false;
            }
            match ev.packet.kind {
                MediaKind::Video if !crate::session::is_video_sequence(&ev.packet.payload) => {
                    frames += 1;
                    if crate::session::is_video_keyframe(&ev.packet.payload) {
                        keys += 1;
                    }
                }
                MediaKind::Audio if !crate::session::is_audio_sequence(&ev.packet.payload) => {
                    audio += 1;
                }
                _ => {}
            }
        }
        RelayRun {
            frames,
            keys,
            asks,
            audio,
            pace_input: pace.input,
            fed_video,
            fed_audio,
        }
    }

    fn assert_full_video(run: &RelayRun) {
        assert!(
            run.frames * 10 >= run.fed_video * 9,
            "video thinned to {} of {} frames, {} keyframes, {} keyframe requests",
            run.frames,
            run.fed_video,
            run.keys,
            run.asks
        );
        assert!(
            run.keys * 4 < run.frames,
            "keyframes {} of {} frames",
            run.keys,
            run.frames
        );
        assert!(run.asks <= 1, "keyframe requests {} over 5s", run.asks);
        assert_eq!(
            run.pace_input, 0,
            "audio moved the video pace to {}",
            run.pace_input
        );
        assert!(
            run.audio * 10 >= run.fed_audio * 9,
            "audio thinned to {} of {}",
            run.audio,
            run.fed_audio
        );
    }

    #[test]
    fn audio_leading_by_1500ms_does_not_drop_video_to_keyframes() {
        let run = relay_with_audio_lead(1_500);
        assert_full_video(&run);
    }

    #[test]
    fn a_modest_audio_offset_still_relays_every_video_frame() {
        let run = relay_with_audio_lead(80);
        assert_full_video(&run);
    }

    #[derive(Clone, Debug)]
    struct Seen {
        ts: u32,
        key: bool,
    }

    struct Gate {
        pause: AtomicBool,
        waker: StdMutex<Option<Waker>>,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                pause: AtomicBool::new(false),
                waker: StdMutex::new(None),
            })
        }

        fn pause(&self) {
            self.pause.store(true, Ordering::Relaxed);
        }

        fn resume(&self) {
            self.pause.store(false, Ordering::Relaxed);
            if let Some(waker) = self.waker.lock().expect("gate").take() {
                waker.wake();
            }
        }

        fn park(&self, cx: &std::task::Context<'_>) {
            *self.waker.lock().expect("gate") = Some(cx.waker().clone());
        }
    }

    struct Gated<W> {
        inner: W,
        gate: Arc<Gate>,
    }

    impl<W: AsyncWrite + Unpin> AsyncWrite for Gated<W> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.gate.pause.load(Ordering::Relaxed) {
                self.gate.park(cx);
                return Poll::Pending;
            }
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    struct Peer {
        gate: Arc<Gate>,
        video: Arc<StdMutex<Vec<Seen>>>,
        error: Arc<StdMutex<Option<String>>>,
        pump: JoinHandle<Result<(), PublishError>>,
        server: JoinHandle<()>,
    }

    impl Drop for Peer {
        fn drop(&mut self) {
            self.pump.abort();
            self.server.abort();
        }
    }

    fn test_destination() -> crate::model::Destination {
        let url = crate::model::PublishUrl::parse("rtmp://127.0.0.1:1935/live").expect("url");
        crate::model::Destination::try_new(
            crate::model::DestId::cli(1),
            "sink",
            url,
            crate::model::Secret::new("test-key"),
            true,
        )
        .expect("dest")
    }

    async fn connect_peer(fanout: &Arc<Fanout>, first: MediaPacket) -> Peer {
        let (mut client, server_sock) = tokio::io::duplex(64 * 1024);
        let video = Arc::new(StdMutex::new(Vec::new()));
        let error = Arc::new(StdMutex::new(None));
        let server = tokio::spawn(run_sink(
            server_sock,
            Arc::clone(&video),
            Arc::clone(&error),
        ));
        let dest = test_destination();
        let opened = tokio::time::timeout(
            Duration::from_secs(3),
            super::super::publish::open_session(&mut client, &dest, None),
        )
        .await;
        let (session, started) = match opened {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => panic!("open session: {err}; sink {:?}", error.lock().expect("err")),
            Err(_) => panic!(
                "open session timed out; sink {:?}",
                error.lock().expect("err")
            ),
        };
        let (reader, writer) = tokio::io::split(client);
        let gate = Gate::new();
        let writer = Gated {
            inner: writer,
            gate: Arc::clone(&gate),
        };
        let mut packets = fanout.subscribe();
        let mut weak = Arc::downgrade(fanout);
        let (source_tx, mut sources) = tokio::sync::watch::channel(Some(Arc::downgrade(fanout)));
        let mut state = Phase::Connecting;
        let pump = tokio::spawn(async move {
            let _hold = source_tx;
            pump(
                reader,
                writer,
                session,
                &dest,
                &mut weak,
                &mut packets,
                &mut sources,
                started,
                None,
                &mut state,
                &None,
                first,
            )
            .await
        });
        Peer {
            gate,
            video,
            error,
            pump,
            server,
        }
    }

    async fn run_sink(
        mut sock: tokio::io::DuplexStream,
        video: Arc<StdMutex<Vec<Seen>>>,
        error: Arc<StdMutex<Option<String>>>,
    ) {
        if let Err(err) = sink_session(&mut sock, &video).await {
            *error.lock().expect("err") = Some(err);
        }
    }

    async fn sink_session(
        sock: &mut tokio::io::DuplexStream,
        video: &StdMutex<Vec<Seen>>,
    ) -> Result<(), String> {
        use kodecs_rtmp::handshake::PeerType;
        use kodecs_rtmp::sessions::{ServerSession, ServerSessionAny, ServerSessionConfig};
        let remaining = crate::rtmp::handshake(sock, PeerType::Server)
            .await
            .map_err(|err| err.to_string())?;
        let started = Instant::now();
        let (session, initial) =
            ServerSession::new(ServerSessionConfig::new()).map_err(|err| err.to_string())?;
        write_server(sock, initial).await?;
        let mut session = ServerSessionAny::Started(session);
        if !remaining.is_empty() {
            session = pump_server(sock, session, started, &remaining, video).await?;
        }
        let mut buf = vec![0u8; 8 * 1024];
        loop {
            let n = sock.read(&mut buf).await.map_err(|err| err.to_string())?;
            if n == 0 {
                return Ok(());
            }
            session = pump_server(sock, session, started, &buf[..n], video).await?;
        }
    }

    async fn pump_server(
        sock: &mut tokio::io::DuplexStream,
        session: kodecs_rtmp::sessions::ServerSessionAny,
        started: Instant,
        bytes: &[u8],
        video: &StdMutex<Vec<Seen>>,
    ) -> Result<kodecs_rtmp::sessions::ServerSessionAny, String> {
        use kodecs_rtmp::sessions::ServerSessionResult;
        let (mut session, results) = session
            .handle_input(bytes, started.elapsed())
            .map_err(|err| err.to_string())?;
        for result in results {
            match result {
                ServerSessionResult::OutboundResponse(packet) => {
                    sock.write_all(&packet.bytes)
                        .await
                        .map_err(|err| err.to_string())?;
                }
                ServerSessionResult::RaisedEvent(event) => {
                    session = on_server_event(sock, session, started, event, video).await?;
                }
                ServerSessionResult::UnhandleableMessageReceived(_) => {}
            }
        }
        Ok(session)
    }

    async fn on_server_event(
        sock: &mut tokio::io::DuplexStream,
        session: kodecs_rtmp::sessions::ServerSessionAny,
        started: Instant,
        event: kodecs_rtmp::sessions::ServerSessionEvent,
        video: &StdMutex<Vec<Seen>>,
    ) -> Result<kodecs_rtmp::sessions::ServerSessionAny, String> {
        use kodecs_rtmp::sessions::{ServerSessionAny, ServerSessionEvent};
        let elapsed = started.elapsed();
        let next = match (session, event) {
            (
                ServerSessionAny::ConnectRequested(session),
                ServerSessionEvent::ConnectionRequested { .. },
            ) => {
                let (session, results) = session
                    .accept_connect(elapsed)
                    .map_err(|err| err.to_string())?;
                write_server(sock, results).await?;
                ServerSessionAny::Connected(session)
            }
            (
                ServerSessionAny::PublishRequested(session),
                ServerSessionEvent::PublishStreamRequested { .. },
            ) => {
                let (session, results) = session
                    .accept_publish(elapsed)
                    .map_err(|err| err.to_string())?;
                write_server(sock, results).await?;
                ServerSessionAny::Publishing(session)
            }
            (
                session,
                ServerSessionEvent::VideoDataReceived {
                    data, timestamp, ..
                },
            ) => {
                video.lock().expect("video").push(Seen {
                    ts: timestamp.value,
                    key: is_video_keyframe(&data),
                });
                session
            }
            (session, _) => session,
        };
        Ok(next)
    }

    async fn write_server(
        sock: &mut tokio::io::DuplexStream,
        results: Vec<kodecs_rtmp::sessions::ServerSessionResult>,
    ) -> Result<(), String> {
        use kodecs_rtmp::sessions::ServerSessionResult;
        for result in results {
            if let ServerSessionResult::OutboundResponse(packet) = result {
                sock.write_all(&packet.bytes)
                    .await
                    .map_err(|err| err.to_string())?;
            }
        }
        Ok(())
    }

    async fn wait_ts(peer: &mut Peer, ts: u32) {
        wait_video(peer, |frames| frames.iter().any(|frame| frame.ts == ts)).await;
    }

    async fn wait_video(peer: &mut Peer, mut pred: impl FnMut(&[Seen]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if pred(&peer.video.lock().expect("video")) {
                return;
            }
            if Instant::now() > deadline {
                let err = peer.error.lock().expect("err").clone();
                let frames = peer.video.lock().expect("video").clone();
                panic!("timed out, frames {frames:?}, sink {err:?}");
            }
            tokio::select! {
                result = &mut peer.pump => panic!("pump ended: {result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
    }

    fn assert_sink_ok(peer: &Peer) {
        let err = peer.error.lock().expect("err").clone();
        assert!(err.is_none(), "rtmp parse failed: {err:?}");
    }

    #[tokio::test]
    async fn a_short_socket_pause_does_not_drop_the_gop() {
        let fanout = Fanout::new();
        let mut peer = connect_peer(&fanout, video_tag(0, true)).await;
        wait_ts(&mut peer, 0).await;
        peer.gate.pause();
        const N: u32 = 40;
        for i in 1..=N {
            fanout.push(video_tag(i * 33, false));
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let during = peer.video.lock().expect("video").len();
        assert!(
            during < N as usize,
            "paused socket still took the burst ({during} frames)"
        );
        peer.gate.resume();
        wait_ts(&mut peer, N * 33).await;
        let frames = peer.video.lock().expect("video").clone();
        assert_sink_ok(&peer);
        let got: Vec<u32> = frames.iter().map(|frame| frame.ts).collect();
        let want: Vec<u32> = (0..=N).map(|i| i * 33).collect();
        assert_eq!(got, want, "brief pause dropped or reordered video");
    }

    #[tokio::test]
    async fn a_full_queue_drops_to_the_next_keyframe_without_blocking_the_other_sink() {
        let fanout = Fanout::new();
        let first = video_tag(0, true);
        let mut slow = connect_peer(&fanout, first.clone()).await;
        let mut fast = connect_peer(&fanout, first).await;
        wait_ts(&mut slow, 0).await;
        wait_ts(&mut fast, 0).await;
        slow.gate.pause();
        const N: u32 = 300;
        for i in 1..=N {
            let ts = i * 33;
            fanout.push(video_tag(ts, i % 15 == 0));
            wait_ts(&mut fast, ts).await;
        }
        let slow_during = slow.video.lock().expect("video").len();
        assert!(
            slow_during < 40,
            "wedged sink kept consuming ({slow_during} frames)"
        );
        let fast_frames = fast.video.lock().expect("video").clone();
        assert_sink_ok(&fast);
        let fast_ts: Vec<u32> = fast_frames.iter().map(|frame| frame.ts).collect();
        let want: Vec<u32> = (0..=N).map(|i| i * 33).collect();
        assert_eq!(
            fast_ts, want,
            "fast sink missed frames while the other was wedged"
        );
        slow.gate.resume();
        let resume = Instant::now();
        loop {
            let frames = slow.video.lock().expect("video").clone();
            if frames.len() > slow_during
                && frames
                    .windows(2)
                    .any(|pair| pair[1].ts > pair[0].ts.saturating_add(33))
            {
                assert_sink_ok(&slow);
                let mut previous = None;
                for frame in &frames {
                    if let Some(earlier) = previous {
                        assert!(
                            frame.ts > earlier,
                            "timestamp rewound {earlier} -> {}",
                            frame.ts
                        );
                    }
                    previous = Some(frame.ts);
                }
                let mut resumed_on_key = false;
                for pair in frames.windows(2) {
                    if pair[1].ts > pair[0].ts.saturating_add(33) {
                        assert!(
                            pair[1].key,
                            "queue overflow resumed at ts {} on a non-keyframe",
                            pair[1].ts
                        );
                        resumed_on_key = true;
                    }
                }
                assert!(resumed_on_key, "wedged sink did not drop, got {frames:?}");
                break;
            }
            if resume.elapsed() > Duration::from_secs(3) {
                panic!("slow sink did not resume on a keyframe: {frames:?}");
            }
            tokio::select! {
                result = &mut slow.pump => panic!("slow pump ended: {result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
    }

    #[tokio::test]
    async fn ingest_jitter_over_300ms_is_forwarded() {
        let fanout = Fanout::new();
        let mut peer = connect_peer(&fanout, video_tag(0, true)).await;
        wait_ts(&mut peer, 0).await;
        let started = Instant::now();
        fanout.push(video_tag(700, false));
        wait_ts(&mut peer, 700).await;
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "a frame 700ms ahead of the wall clock was held for {:?}",
            started.elapsed()
        );

        let fanout = Fanout::new();
        let mut peer = connect_peer(&fanout, video_tag(0, true)).await;
        wait_ts(&mut peer, 0).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        fanout.push(video_tag(33, false));
        fanout.push(video_tag(66, false));
        fanout.push(video_tag(99, false));
        wait_ts(&mut peer, 99).await;
        assert_sink_ok(&peer);
        let got: Vec<u32> = peer
            .video
            .lock()
            .expect("video")
            .iter()
            .map(|frame| frame.ts)
            .collect();
        assert_eq!(
            got,
            vec![0, 33, 66, 99],
            "frames more than 300ms behind the wall clock were dropped"
        );
    }
}
