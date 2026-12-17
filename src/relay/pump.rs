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
    // Bytes of one RTMP message. A full socket window abandons a message that
    // has not hit the wire and waits for a keyframe. No progress for
    // `WRITE_STALL` (including a message that has not sent its first byte)
    // reconnects. That bound is longer than the 8s pause-proxy test.
    let mut outgoing: Option<Outgoing> = None;
    let mut stalled = false;
    let mut wrote_key = false;
    let mut held_key: Option<MediaPacket> = None;
    loop {
        if outgoing.is_none() {
            if let Some(key) = held_key.take() {
                pace.cut_to(key.timestamp, Instant::now());
                let packet = pace.stamp(key);
                let mut bytes = super::publish::prelude_bytes(weak, &pace, &mut session)?;
                bytes.extend(super::publish::encode_media(&mut session, &packet)?);
                outgoing = Some(Outgoing::new(bytes));
                wrote_key = true;
                note_video_step(&mut video_step, last_video, &packet);
                let _ = keep_timestamp(&mut last_video, &mut last_audio, &packet);
                stats.note_video(&packet);
            }
        }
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
                if done? {
                    let was_key = wrote_key;
                    wrote_key = false;
                    if held_key.is_none() {
                        stalled = false;
                        if was_key {
                            need_keyframe = false;
                            asked = false;
                        }
                    }
                }
            }
            _ = tokio::time::sleep(write_timeout.unwrap_or(WRITE_STALL)), if write_timeout.is_some() => {
                return Err(PublishError::WriteTimeout);
            }
            incoming = packets.recv() => {
                match incoming {
                    Ok(packet) => {
                        if stalled || outgoing.is_some() {
                            if !stalled {
                                note(dest, "socket stalled, waiting for a keyframe");
                                stalled = true;
                            }
                            if starts_at_keyframe(&packet) {
                                held_key = Some(packet);
                            } else if !asked {
                                ask_keyframe(weak);
                                asked = true;
                            }
                            need_keyframe = true;
                            continue;
                        }
                        // A backlog is not flushed. Video resumes on the next IDR and audio
                        // older than that cut is dropped, then both continue at 1x.
                        let decision = admit(
                            &mut pace,
                            &packet,
                            Instant::now(),
                            need_keyframe,
                            asked,
                        );
                        need_keyframe = decision.need_keyframe;
                        asked = decision.asked;
                        if decision.ask {
                            ask_keyframe(weak);
                        }
                        if !decision.send {
                            continue;
                        }
                        if !decision.sleep.is_zero() {
                            tokio::time::sleep(decision.sleep).await;
                        }
                        let mut writer = writer.lock().await;
                        if need_keyframe && starts_at_keyframe(&packet) {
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
                        // Finish a writable packet before the next one is read, or
                        // that next packet is treated as a stall.
                        drive_now(&mut *writer, &mut outgoing, meter).await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        note(dest, "dropping to the next keyframe");
                        ask_keyframe(weak);
                        match latest_keyframe(packets) {
                            Some(key) if outgoing.is_some() => {
                                held_key = Some(key);
                                stalled = true;
                                need_keyframe = true;
                                asked = true;
                            }
                            Some(key) => {
                                pace.cut_to(key.timestamp, Instant::now());
                                let mut writer = writer.lock().await;
                                super::publish::send_prelude(&mut *writer, &mut session, weak, meter, &pace).await?;
                                let packet = pace.stamp(key);
                                note_video_step(&mut video_step, last_video, &packet);
                                if keep_timestamp(&mut last_video, &mut last_audio, &packet) {
                                    stats.note_video(&packet);
                                    queue_media(&mut outgoing, &mut session, &packet)?;
                                    wrote_key = true;
                                    drive_now(&mut *writer, &mut outgoing, meter).await?;
                                    if outgoing.is_none() {
                                        wrote_key = false;
                                        need_keyframe = false;
                                        asked = false;
                                    }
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
                        wrote_key = false;
                        super::publish::send_prelude(&mut *writer, &mut session, weak, meter, &pace).await?;
                        let packet = pace.stamp(key);
                        note_video_step(&mut video_step, last_video, &packet);
                        if keep_timestamp(&mut last_video, &mut last_audio, &packet) {
                            stats.note_video(&packet);
                            super::publish::write_media(&mut *writer, &mut session, &packet, meter).await?;
                        }
                        need_keyframe = false;
                        asked = false;
                        stalled = false;
                        held_key = None;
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

/// Holds output to the media clock. A catch-up after a stall rebases instead of
/// flushing several seconds of timestamps in one wall-clock second.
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

    fn delay(&self, ts: u32, now: Instant) -> Duration {
        let delta = u64::from(ts.saturating_sub(self.input));
        let due = self.wall + Duration::from_millis(delta);
        due.saturating_duration_since(now)
    }

    /// The packet's media time is more than 300ms behind the wall clock, so writing
    /// it now would dump a backlog faster than real time.
    fn behind(&self, ts: u32, now: Instant) -> bool {
        let elapsed =
            u32::try_from(now.saturating_duration_since(self.wall).as_millis()).unwrap_or(u32::MAX);
        let media = ts.saturating_sub(self.input);
        elapsed > media.saturating_add(300)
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

struct Admit {
    send: bool,
    ask: bool,
    need_keyframe: bool,
    asked: bool,
    sleep: Duration,
}

/// Decide whether this packet is written, dropped, or held to the media clock.
/// Only a video packet sleeps or cuts `Pace`. Audio is written on that clock
/// and cannot move it: a mic that leads the camera used to sleep or cut ahead
/// of the next P-frame, which then looked late and was dropped.
fn admit(
    pace: &mut Pace,
    packet: &MediaPacket,
    now: Instant,
    need_keyframe: bool,
    asked: bool,
) -> Admit {
    if packet.timestamp < pace.input {
        return Admit {
            send: false,
            ask: false,
            need_keyframe,
            asked,
            sleep: Duration::ZERO,
        };
    }
    let late = pace.behind(packet.timestamp, now);
    let video_key = starts_at_keyframe(packet);
    if (need_keyframe || late) && packet.kind == MediaKind::Video && !video_key {
        return Admit {
            send: false,
            ask: !asked,
            need_keyframe: true,
            asked: true,
            sleep: Duration::ZERO,
        };
    }
    if (need_keyframe || late) && packet.kind == MediaKind::Audio {
        return Admit {
            send: false,
            ask: false,
            need_keyframe,
            asked,
            sleep: Duration::ZERO,
        };
    }
    if packet.kind == MediaKind::Audio {
        return Admit {
            send: true,
            ask: false,
            need_keyframe,
            asked,
            sleep: Duration::ZERO,
        };
    }
    if video_key && (need_keyframe || late) {
        pace.cut_to(packet.timestamp, now);
    }
    let delay = pace.delay(packet.timestamp, now);
    let sleep = if delay > Duration::from_secs(1) {
        pace.cut_to(packet.timestamp, now);
        Duration::ZERO
    } else {
        delay
    };
    Admit {
        send: true,
        ask: false,
        need_keyframe,
        asked,
        sleep,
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

    #[test]
    fn pace_stays_on_the_clock_and_a_cut_does_not_jump_ahead() {
        let t0 = Instant::now();
        let mut pace = Pace::new(0);
        pace.wall = t0;
        assert_eq!(pace.map(1000), 1000);
        assert_eq!(pace.delay(1000, t0), Duration::from_secs(1));
        assert!(!pace.behind(1800, t0 + Duration::from_secs(2)));
        assert!(pace.behind(100, t0 + Duration::from_secs(2)));
        pace.cut_to(8000, t0 + Duration::from_secs(2));
        assert_eq!(pace.map(8000), 2000);
        assert_eq!(
            pace.delay(8033, t0 + Duration::from_secs(2)),
            Duration::from_millis(33)
        );
        assert!(!pace.behind(8033, t0 + Duration::from_secs(2)));
        pace.resume_at(0, 5000, 33, t0);
        assert_eq!(pace.map(0), 5033);
        assert_eq!(pace.map(1000), 6033);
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
    /// ahead of video. The pump sleeps only inside `admit`, so this clock is
    /// the same wait the relay would take.
    fn relay_with_audio_lead(lead_ms: u32) -> RelayRun {
        const SPAN_MS: u32 = 5_000;
        let t0 = Instant::now();
        let mut pace = Pace::new(0);
        pace.wall = t0;
        let mut now = t0;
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
            let arrival = t0 + Duration::from_millis(u64::from(ev.wall));
            if arrival > now {
                now = arrival;
            }
            let decision = admit(&mut pace, &ev.packet, now, need_keyframe, asked);
            need_keyframe = decision.need_keyframe;
            asked = decision.asked;
            if decision.ask {
                asks += 1;
            }
            if !decision.send {
                continue;
            }
            now += decision.sleep;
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
}
