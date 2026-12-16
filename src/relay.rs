use crate::model::{redact_stream_url, scrub, ConnectionState, Destination};
use crate::rtmp;
use crate::session::{is_video_keyframe, is_video_sequence, Fanout, MediaKind, MediaPacket};
use crate::status::{Board, SlidingBytes, StatusSink};
use crate::store::Store;
use kodecs_rtmp::handshake::PeerType;
use kodecs_rtmp::sessions::{
    ClientSession, ClientSessionAny, ClientSessionConfig, ClientSessionEvent, ClientSessionResult,
    PublishMode,
};
use kodecs_rtmp::time::RtmpTimestamp;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio::sync::{mpsc, Mutex};
use tokio::task::AbortHandle;

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

type Meter = Arc<StdMutex<SlidingBytes>>;

/// 1s, 2s, 4s, then 8s. `attempt` starts at 1.
pub(crate) fn backoff_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(3);
    Duration::from_secs(1u64 << shift)
}

pub(crate) async fn run(
    store: Arc<Store>,
    ephemeral: Vec<Destination>,
    mut joins: mpsc::Receiver<Weak<Fanout>>,
    board: Arc<Board>,
    mut relayed: tokio::sync::watch::Receiver<bool>,
) {
    let mut changes = store.subscribe();
    while let Some(weak) = joins.recv().await {
        let Some(fanout) = weak.upgrade() else {
            continue;
        };
        let finished = fanout.finished();
        let mut live = Live::new(*relayed.borrow());
        drop(fanout);
        loop {
            if weak.upgrade().is_none() {
                break;
            }
            let relaying = *relayed.borrow();
            if let Err(err) = live.sync(&store, &ephemeral, &weak, &board, relaying) {
                eprintln!("streambot: {err}");
            }
            tokio::select! {
                biased;
                _ = finished.wait() => break,
                changed = changes.recv() => {
                    match changed {
                        Err(broadcast::error::RecvError::Closed) => break,
                        Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    }
                }
                result = relayed.changed() => {
                    if result.is_err() {
                        break;
                    }
                }
            }
        }
        live.stop_all();
    }
}

struct Running {
    dest: Destination,
    abort: AbortHandle,
}

struct Live {
    stored: HashMap<u64, Running>,
    ephemeral: Vec<AbortHandle>,
    relaying: bool,
}

impl Live {
    fn new(relaying: bool) -> Self {
        Self {
            stored: HashMap::new(),
            ephemeral: Vec::new(),
            relaying,
        }
    }

    fn stop_all(&mut self) {
        for handle in self.ephemeral.drain(..) {
            handle.abort();
        }
        for (_, running) in self.stored.drain() {
            running.abort.abort();
        }
    }

    fn sync(
        &mut self,
        store: &Store,
        ephemeral: &[Destination],
        weak: &Weak<Fanout>,
        board: &Arc<Board>,
        relaying: bool,
    ) -> Result<(), String> {
        if self.relaying != relaying {
            self.relaying = relaying;
            eprintln!(
                "streambot: relay {}",
                if relaying { "started" } else { "stopped" }
            );
        }
        if !relaying {
            self.stop_all();
            return Ok(());
        }
        if self.ephemeral.is_empty() {
            for dest in ephemeral {
                let Some(abort) = spawn_dest(dest.clone(), weak, None) else {
                    for started in self.ephemeral.drain(..) {
                        started.abort();
                    }
                    return Ok(());
                };
                self.ephemeral.push(abort);
            }
        }
        let desired = store.list()?;
        let stale: Vec<u64> = self
            .stored
            .iter()
            .filter_map(
                |(id, running)| match desired.iter().find(|dest| dest.id == *id) {
                    Some(next) if next.enabled && next == &running.dest => None,
                    _ => Some(*id),
                },
            )
            .collect();
        for id in stale {
            let Some(running) = self.stored.remove(&id) else {
                continue;
            };
            match desired.iter().find(|dest| dest.id == id) {
                None => note(&running.dest, "removed"),
                Some(next) if !next.enabled => {
                    note(&running.dest, &ConnectionState::Disabled.to_string());
                }
                Some(_) => {}
            }
            running.abort.abort();
        }
        for dest in desired {
            if !dest.enabled || self.stored.contains_key(&dest.id) {
                continue;
            }
            if let Some(abort) = spawn_dest(dest.clone(), weak, Some(Arc::clone(board))) {
                self.stored.insert(dest.id, Running { dest, abort });
            }
        }
        Ok(())
    }
}

fn note(dest: &Destination, rest: &str) {
    let line = format!("streambot: destination {} {rest}", dest.name);
    eprintln!("{}", scrub(&line, &dest.key));
}

fn spawn_dest(
    dest: Destination,
    weak: &Weak<Fanout>,
    board: Option<Arc<Board>>,
) -> Option<AbortHandle> {
    let fanout = weak.upgrade()?;
    let packets = fanout.subscribe();
    drop(fanout);
    let sink = board.map(|board| board.open(dest.id));
    let weak = Weak::clone(weak);
    let name = dest.name.clone();
    let key = dest.key.clone();
    let handle = tokio::spawn(async move {
        drive(dest, weak, packets, sink).await;
    });
    let abort = handle.abort_handle();
    tokio::spawn(async move {
        if let Err(err) = handle.await {
            if !err.is_cancelled() {
                let text = scrub(&err.to_string(), &key);
                eprintln!("streambot: destination {name} task stopped: {text}");
            }
        }
    });
    Some(abort)
}

async fn drive(
    dest: Destination,
    weak: Weak<Fanout>,
    mut packets: broadcast::Receiver<MediaPacket>,
    sink: Option<StatusSink>,
) {
    let mut state = ConnectionState::Connecting;
    if !dest.enabled {
        state = state.disable();
        log_state(&dest, &state, &sink);
        return;
    }
    let mut attempt = 0u32;
    loop {
        if weak.upgrade().is_none() {
            break;
        }
        state = match state.begin() {
            Ok(next) => next,
            Err(current) => {
                log_state(&dest, &current, &sink);
                break;
            }
        };
        log_state(&dest, &state, &sink);
        match forward(&dest, &weak, &mut packets, &mut state, &sink).await {
            Ok(()) => {
                state = match state.publish_ended() {
                    Ok(next) => next,
                    Err(current) => current,
                };
                log_state(&dest, &state, &sink);
                break;
            }
            Err(error) => {
                let error = scrub(&error, &dest.key);
                if weak.upgrade().is_none() {
                    break;
                }
                if matches!(state, ConnectionState::Live { .. }) {
                    attempt = 0;
                }
                attempt = attempt.saturating_add(1);
                state = match state.fail(attempt, error) {
                    Ok(next) => next,
                    Err(current) => current,
                };
                log_state(&dest, &state, &sink);
                tokio::time::sleep(backoff_delay(attempt)).await;
            }
        }
    }
}

fn log_state(dest: &Destination, state: &ConnectionState, sink: &Option<StatusSink>) {
    note(dest, &state.to_string());
    if let Some(sink) = sink {
        sink.set(state);
    }
}

async fn forward(
    dest: &Destination,
    weak: &Weak<Fanout>,
    packets: &mut broadcast::Receiver<MediaPacket>,
    state: &mut ConnectionState,
    sink: &Option<StatusSink>,
) -> Result<(), String> {
    if weak.upgrade().is_none() {
        return Ok(());
    }
    let Some(first_key) = wait_for_keyframe(weak, packets).await? else {
        return Ok(());
    };
    let addr = dest.resolve().await?;
    let target = redact_stream_url(&dest.url);
    let mut tcp = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(addr))
        .await
        .map_err(|_| format!("connect to {target} timed out"))?
        .map_err(|e| format!("connect to {target}: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let meter = sink.as_ref().map(|sink| &sink.meter);
    if dest.tls() {
        let host = dest.host()?;
        let mut tls = crate::tls::connect(&host, tcp)
            .await
            .map_err(|err| format!("connect to {target}: {err}"))?;
        let (session, started) = open_session(&mut tls, dest, meter).await?;
        let (reader, writer) = tokio::io::split(tls);
        pump(
            reader, writer, session, dest, weak, packets, started, meter, state, sink, first_key,
        )
        .await
    } else {
        let (session, started) = open_session(&mut tcp, dest, meter).await?;
        let (reader, writer) = tcp.into_split();
        pump(
            reader, writer, session, dest, weak, packets, started, meter, state, sink, first_key,
        )
        .await
    }
}

async fn open_session<S>(
    sock: &mut S,
    dest: &Destination,
    meter: Option<&Meter>,
) -> Result<(ClientSessionAny, Instant), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let remaining = rtmp::handshake(sock, PeerType::Client).await?;
    let started = Instant::now();
    let mut config = ClientSessionConfig::new();
    config.tc_url = Some(dest.url.clone());
    let mut session = ClientSessionAny::Disconnected(ClientSession::new(config));
    if !remaining.is_empty() {
        session = apply_input(sock, session, started, &remaining, meter).await?;
    }
    session = open_publish(sock, session, started, dest, meter).await?;
    Ok((session, started))
}

/// Stay connecting until a video keyframe exists. Opening the RTMP session
/// earlier makes the platform show a connected encoder with a black picture.
async fn wait_for_keyframe(
    weak: &Weak<Fanout>,
    packets: &mut broadcast::Receiver<MediaPacket>,
) -> Result<Option<MediaPacket>, String> {
    ask_keyframe(weak);
    loop {
        if weak.upgrade().is_none() {
            return Ok(None);
        }
        match packets.recv().await {
            Ok(packet) if starts_at_keyframe(&packet) => return Ok(Some(packet)),
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => ask_keyframe(weak),
            Err(broadcast::error::RecvError::Closed) => return Ok(None),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn pump<R, W>(
    mut reader: R,
    writer: W,
    mut session: ClientSessionAny,
    dest: &Destination,
    weak: &Weak<Fanout>,
    packets: &mut broadcast::Receiver<MediaPacket>,
    started: Instant,
    meter: Option<&Meter>,
    state: &mut ConnectionState,
    sink: &Option<StatusSink>,
    first_key: MediaPacket,
) -> Result<(), String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let writer = Arc::new(Mutex::new(writer));
    let mut pace = Pace::new(first_key.timestamp);
    let mut stats = OutStats::default();
    let mut last_video = u32::MAX;
    let mut last_audio = u32::MAX;
    {
        let mut writer = writer.lock().await;
        send_prelude(&mut *writer, &mut session, weak, meter).await?;
        let packet = pace.stamp(first_key);
        let _ = keep_timestamp(&mut last_video, &mut last_audio, &packet);
        stats.note_video(&packet);
        write_media(&mut *writer, &mut session, &packet, meter).await?;
    }
    mark_live(state, meter);
    log_state(dest, state, sink);
    let mut buf = vec![0u8; 16 * 1024];
    let mut need_keyframe = false;
    let mut asked = false;
    loop {
        tokio::select! {
            biased;
            read = reader.read(&mut buf) => {
                let n = read.map_err(|e| format!("destination read: {e}"))?;
                if n == 0 {
                    return Err("destination closed".into());
                }
                let mut writer = writer.lock().await;
                session = apply_input(&mut *writer, session, started, &buf[..n], meter).await?;
                if !matches!(session, ClientSessionAny::Publishing(_)) {
                    return Err("destination ended the publish".into());
                }
            }
            incoming = packets.recv() => {
                match incoming {
                    Ok(packet) => {
                        // A backlog is not flushed. Video resumes on the next IDR and audio
                        // older than that cut is dropped, then both continue at 1x.
                        // Packets from before the cut share one output timestamp if stamped.
                        if packet.timestamp < pace.input {
                            continue;
                        }
                        let late = pace.behind(packet.timestamp, Instant::now());
                        let video_key = starts_at_keyframe(&packet);
                        if (need_keyframe || late) && packet.kind == MediaKind::Video && !video_key {
                            if !asked {
                                ask_keyframe(weak);
                                asked = true;
                            }
                            need_keyframe = true;
                            continue;
                        }
                        if (need_keyframe || late) && packet.kind == MediaKind::Audio {
                            continue;
                        }
                        if video_key && (need_keyframe || late) {
                            pace.cut_to(packet.timestamp, Instant::now());
                        }
                        let delay = pace.delay(packet.timestamp, Instant::now());
                        if delay > Duration::from_secs(1) {
                            pace.cut_to(packet.timestamp, Instant::now());
                        } else if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        let mut writer = writer.lock().await;
                        if need_keyframe && starts_at_keyframe(&packet) {
                            send_prelude(&mut *writer, &mut session, weak, meter).await?;
                            need_keyframe = false;
                            asked = false;
                        }
                        let packet = pace.stamp(packet);
                        if !keep_timestamp(&mut last_video, &mut last_audio, &packet) {
                            continue;
                        }
                        stats.note_video(&packet);
                        write_media(&mut *writer, &mut session, &packet, meter).await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        note(dest, "dropping to the next keyframe");
                        ask_keyframe(weak);
                        match latest_keyframe(packets) {
                            Some(key) => {
                                pace.cut_to(key.timestamp, Instant::now());
                                let mut writer = writer.lock().await;
                                send_prelude(&mut *writer, &mut session, weak, meter).await?;
                                let packet = pace.stamp(key);
                                if keep_timestamp(&mut last_video, &mut last_audio, &packet) {
                                    stats.note_video(&packet);
                                    write_media(&mut *writer, &mut session, &packet, meter).await?;
                                }
                                need_keyframe = false;
                                asked = false;
                            }
                            None => {
                                need_keyframe = true;
                                asked = true;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
        }
        if stats.report(dest, state, meter) {
            log_state(dest, state, sink);
        }
    }
}

/// Holds output to the media clock. A catch-up after a stall rebases instead of
/// flushing several seconds of timestamps in one wall-clock second.
struct Pace {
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

    fn stamp(&self, mut packet: MediaPacket) -> MediaPacket {
        packet.timestamp = self.map(packet.timestamp);
        packet
    }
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
    fn report(
        &mut self,
        dest: &Destination,
        state: &mut ConnectionState,
        meter: Option<&Meter>,
    ) -> bool {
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

fn mark_live(state: &mut ConnectionState, meter: Option<&Meter>) {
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

async fn send_prelude<W>(
    sock: &mut W,
    session: &mut ClientSessionAny,
    weak: &Weak<Fanout>,
    meter: Option<&Meter>,
) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    let fanout = weak.upgrade().ok_or("publish ended")?;
    let prelude = fanout.headers.lock().expect("headers").prelude();
    drop(fanout);
    for packet in prelude {
        write_media(sock, session, &packet, meter).await?;
    }
    Ok(())
}

async fn open_publish<S>(
    sock: &mut S,
    mut session: ClientSessionAny,
    started: Instant,
    dest: &Destination,
    meter: Option<&Meter>,
) -> Result<ClientSessionAny, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut connect_sent = false;
    let mut publish_sent = false;
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        if matches!(session, ClientSessionAny::Publishing(_)) {
            return Ok(session);
        }
        if matches!(session, ClientSessionAny::Disconnected(_)) && !connect_sent {
            let bytes = send_connect(&mut session, dest.app(), started.elapsed())?;
            write_all(sock, &bytes, meter).await?;
            connect_sent = true;
            continue;
        }
        if matches!(session, ClientSessionAny::Connected(_)) && !publish_sent {
            let key = dest.key.expose().to_string();
            let bytes = command_publish(&mut session, &key, started.elapsed())?;
            write_all(sock, &bytes, meter).await?;
            publish_sent = true;
            continue;
        }
        let read = tokio::time::timeout(Duration::from_secs(10), sock.read(&mut buf))
            .await
            .map_err(|_| "timed out waiting for the destination".to_string())?;
        let n = read.map_err(|e| format!("destination read: {e}"))?;
        if n == 0 {
            return Err("destination closed before publish".into());
        }
        session = apply_input(sock, session, started, &buf[..n], meter).await?;
    }
}

fn send_connect(
    session: &mut ClientSessionAny,
    app: &str,
    elapsed: std::time::Duration,
) -> Result<Vec<u8>, String> {
    let ClientSessionAny::Disconnected(inner) = session else {
        return Err("client session is not disconnected".into());
    };
    outbound(
        inner
            .request_connection(app.to_string(), elapsed)
            .map_err(|e| e.to_string())?,
    )
}

fn command_publish(
    session: &mut ClientSessionAny,
    key: &str,
    elapsed: std::time::Duration,
) -> Result<Vec<u8>, String> {
    let ClientSessionAny::Connected(inner) = session else {
        return Err("client session is not connected".into());
    };
    outbound(
        inner
            .request_publishing(key.to_string(), PublishMode::Live, elapsed)
            .map_err(|e| e.to_string())?,
    )
}

fn outbound(result: ClientSessionResult) -> Result<Vec<u8>, String> {
    match result {
        ClientSessionResult::OutboundResponse(packet) => Ok(packet.bytes),
        _ => Ok(Vec::new()),
    }
}

async fn apply_input<W>(
    sock: &mut W,
    session: ClientSessionAny,
    started: Instant,
    bytes: &[u8],
    meter: Option<&Meter>,
) -> Result<ClientSessionAny, String>
where
    W: AsyncWrite + Unpin,
{
    let (session, results) = session
        .handle_input(bytes, started.elapsed())
        .map_err(|e| e.to_string())?;
    for result in results {
        match result {
            ClientSessionResult::OutboundResponse(packet) => {
                write_all(sock, &packet.bytes, meter).await?;
            }
            ClientSessionResult::RaisedEvent(ClientSessionEvent::ConnectionRequestRejected {
                code,
                ..
            }) => return Err(format!("connect rejected ({code})")),
            ClientSessionResult::RaisedEvent(ClientSessionEvent::PublishRequestRejected {
                code,
                ..
            }) => return Err(format!("publish rejected ({code})")),
            ClientSessionResult::RaisedEvent(_)
            | ClientSessionResult::UnhandleableMessageReceived(_) => {}
        }
    }
    Ok(session)
}

async fn write_media<W>(
    sock: &mut W,
    session: &mut ClientSessionAny,
    packet: &MediaPacket,
    meter: Option<&Meter>,
) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    let ClientSessionAny::Publishing(inner) = session else {
        return Err("client session is not publishing".into());
    };
    let timestamp = RtmpTimestamp::new(packet.timestamp);
    let result = match packet.kind {
        MediaKind::Video => inner.publish_video_data(packet.payload.clone(), timestamp, false),
        MediaKind::Audio => inner.publish_audio_data(packet.payload.clone(), timestamp, false),
        MediaKind::Script => inner.publish_data(packet.payload.clone(), timestamp),
    }
    .map_err(|e| e.to_string())?;
    let bytes = outbound(result)?;
    write_all(sock, &bytes, meter).await
}

async fn write_all<W>(sock: &mut W, bytes: &[u8], meter: Option<&Meter>) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    tokio::time::timeout(WRITE_TIMEOUT, sock.write_all(bytes))
        .await
        .map_err(|_| "destination write timed out".to_string())?
        .map_err(|e| format!("destination write: {e}"))?;
    if let Some(meter) = meter {
        if !bytes.is_empty() {
            meter
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .add(bytes.len() as u64);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_scrub_the_stream_key() {
        let dest =
            crate::model::parse_destination("rtmp://127.0.0.1/live/super-secret-key").unwrap();
        let err = scrub(
            "connect to rtmp://127.0.0.1:1935/live/super-secret-key timed out",
            &dest.key,
        );
        assert!(!err.contains("super-secret-key"));
        assert!(err.contains("[redacted]"));
    }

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

    #[test]
    fn backoff_caps_at_eight_seconds() {
        assert_eq!(backoff_delay(1), Duration::from_secs(1));
        assert_eq!(backoff_delay(2), Duration::from_secs(2));
        assert_eq!(backoff_delay(3), Duration::from_secs(4));
        assert_eq!(backoff_delay(4), Duration::from_secs(8));
        assert_eq!(backoff_delay(5), Duration::from_secs(8));
        assert_eq!(backoff_delay(30), Duration::from_secs(8));
    }
}
