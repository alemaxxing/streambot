use crate::model::{redact_stream_url, scrub, CliId, Destination, Phase, StoredId};
use crate::rtmp;
use crate::session::{is_video_keyframe, is_video_sequence, Fanout, MediaKind, MediaPacket};
use crate::status::{Board, SlidingBytes, StatusSink};
use crate::store::Store;
use crate::timeouts::{self, IO, WRITE, WRITE_STALL};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::AbortHandle;

/// How long a live destination keeps its RTMP session after the source drops.
const SOURCE_GAP: Duration = Duration::from_secs(10);
/// One video frame when the stream has not shown a step yet. 30 fps.
const DEFAULT_FRAME: u32 = 33;

type SourceWatch = watch::Receiver<Option<Weak<Fanout>>>;

/// A destination failure. `Display` is the sentence the dashboard shows.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PublishError {
    #[error("Can't find {0}. Check the server URL.")]
    Dns(String),
    #[error("The server didn't answer. Check the server URL and port.")]
    Silent,
    #[error("Can't reach the server. Check the URL and port.")]
    Refused,
    #[error("The server stopped accepting the stream. Stream Bot is retrying.")]
    Stopped,
    #[error("The destination rejected the stream key. Check the key. Stream Bot keeps retrying.")]
    Rejected,
    #[error("The server refused the connection. Stream Bot is retrying.")]
    ConnectRejected,
    #[error("The server closed the secure connection. Check the key and server.")]
    ClosedSecure,
    #[error("destination write timed out")]
    WriteTimeout,
    #[error("{0}")]
    Other(String),
}

impl From<String> for PublishError {
    fn from(text: String) -> Self {
        Self::Other(text)
    }
}

impl From<&str> for PublishError {
    fn from(text: &str) -> Self {
        Self::Other(text.to_string())
    }
}

impl From<crate::model::ResolveError> for PublishError {
    fn from(err: crate::model::ResolveError) -> Self {
        match err {
            crate::model::ResolveError::Dns(host) => Self::Dns(host),
        }
    }
}

impl PublishError {
    fn redact(self, key: &crate::model::Secret) -> Self {
        match self {
            Self::Dns(host) => Self::Dns(scrub(&host, key)),
            Self::Other(text) => Self::Other(scrub(&text, key)),
            other => other,
        }
    }

    fn from_io(err: &std::io::Error, other: String) -> Self {
        match err.kind() {
            std::io::ErrorKind::ConnectionRefused => Self::Refused,
            std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::UnexpectedEof => Self::Stopped,
            std::io::ErrorKind::TimedOut => Self::Silent,
            _ => Self::Other(other),
        }
    }

    fn from_tls(target: &str, err: crate::tls::Error) -> Self {
        match err {
            crate::tls::Error::Timeout => Self::Silent,
            crate::tls::Error::Handshake(io) if io.kind() == std::io::ErrorKind::UnexpectedEof => {
                Self::ClosedSecure
            }
            crate::tls::Error::Handshake(io) => {
                let other = format!("connect to {target}: tls handshake: {io}");
                Self::from_io(&io, other)
            }
            other => Self::Other(format!("connect to {target}: {other}")),
        }
    }

    fn from_handshake(err: crate::rtmp::HandshakeError) -> Self {
        match err {
            crate::rtmp::HandshakeError::Timeout => Self::Silent,
            crate::rtmp::HandshakeError::PeerClosed => Self::Stopped,
            crate::rtmp::HandshakeError::Read(io) => {
                let other = format!("handshake read: {io}");
                Self::from_io(&io, other)
            }
            crate::rtmp::HandshakeError::Write(io) => {
                let other = format!("handshake write: {io}");
                Self::from_io(&io, other)
            }
            crate::rtmp::HandshakeError::Protocol(text) => {
                Self::Other(format!("handshake: {text}"))
            }
        }
    }
}

type Meter = Arc<StdMutex<SlidingBytes>>;

/// 1s, then 2s. A long outage is probed every 2s. `attempt` starts at 1.
pub(crate) fn backoff_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(1);
    Duration::from_secs(1u64 << shift)
}

pub(crate) async fn run(
    store: Arc<Store>,
    ephemeral: Vec<Destination>,
    mut joins: mpsc::Receiver<Weak<Fanout>>,
    board: Arc<Board>,
    mut relayed: tokio::sync::watch::Receiver<bool>,
    tls: crate::tls::Tls,
    panic_dest: Option<String>,
) {
    let mut changes = store.subscribe();
    let (source_tx, source_rx) = watch::channel(None::<Weak<Fanout>>);
    let mut live = Live::new(*relayed.borrow(), tls, panic_dest);
    loop {
        let relaying = *relayed.borrow();
        let current = source_rx.borrow().clone();
        if let Err(err) = live.sync(&store, &ephemeral, current, &source_rx, &board, relaying) {
            eprintln!("streambot: {err}");
        }
        tokio::select! {
            biased;
            joined = joins.recv() => {
                match joined {
                    Some(weak) => {
                        let _ = source_tx.send(Some(weak));
                    }
                    None => break,
                }
            }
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

struct Running {
    dest: Destination,
    abort: AbortHandle,
    alive: Arc<AtomicBool>,
}

struct Live {
    stored: HashMap<StoredId, Running>,
    ephemeral: HashMap<CliId, Running>,
    relaying: bool,
    tls: crate::tls::Tls,
    panic_dest: Option<String>,
}

impl Live {
    fn new(relaying: bool, tls: crate::tls::Tls, panic_dest: Option<String>) -> Self {
        Self {
            stored: HashMap::new(),
            ephemeral: HashMap::new(),
            relaying,
            tls,
            panic_dest,
        }
    }

    fn stop_all(&mut self) {
        for (_, running) in self.ephemeral.drain() {
            running.abort.abort();
        }
        for (_, running) in self.stored.drain() {
            running.abort.abort();
        }
    }

    fn sync(
        &mut self,
        store: &Store,
        ephemeral: &[Destination],
        source: Option<Weak<Fanout>>,
        sources: &SourceWatch,
        board: &Arc<Board>,
        relaying: bool,
    ) -> Result<(), PublishError> {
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
        self.ephemeral.retain(|_, running| running.alive());
        for dest in ephemeral {
            let Some(id) = dest.id().as_cli() else {
                continue;
            };
            if self.ephemeral.contains_key(&id) {
                continue;
            }
            let Some(running) = spawn_dest(
                dest.clone(),
                source.clone(),
                sources,
                Some(Arc::clone(board)),
                self.tls.clone(),
                self.panic_dest.clone(),
            ) else {
                continue;
            };
            self.ephemeral.insert(id, running);
        }
        self.stored.retain(|_, running| running.alive());
        let desired = store.list().map_err(|err| err.to_string())?;
        let stale: Vec<StoredId> = self
            .stored
            .iter()
            .filter_map(|(id, running)| {
                match desired.iter().find(|dest| dest.stored_id() == Some(*id)) {
                    Some(next) if next.enabled() && next == &running.dest => None,
                    _ => Some(*id),
                }
            })
            .collect();
        for id in stale {
            let Some(running) = self.stored.remove(&id) else {
                continue;
            };
            match desired.iter().find(|dest| dest.stored_id() == Some(id)) {
                None => note(&running.dest, "removed"),
                Some(next) if !next.enabled() => {
                    note(&running.dest, &Phase::Disabled.to_string());
                }
                Some(_) => {}
            }
            running.abort.abort();
        }
        for dest in desired {
            let Some(id) = dest.stored_id() else {
                continue;
            };
            if !dest.enabled() || self.stored.contains_key(&id) {
                continue;
            }
            if let Some(running) = spawn_dest(
                dest.clone(),
                source.clone(),
                sources,
                Some(Arc::clone(board)),
                self.tls.clone(),
                self.panic_dest.clone(),
            ) {
                self.stored.insert(id, running);
            }
        }
        Ok(())
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn note(dest: &Destination, rest: &str) {
    let line = format!("streambot: destination {} {rest}", dest.name());
    eprintln!("{}", scrub(&line, dest.key()));
}

impl Running {
    fn alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }
}

fn spawn_dest(
    dest: Destination,
    source: Option<Weak<Fanout>>,
    sources: &SourceWatch,
    board: Option<Arc<Board>>,
    tls: crate::tls::Tls,
    panic_dest: Option<String>,
) -> Option<Running> {
    let weak = source?;
    weak.upgrade()?;
    let sink = board.map(|board| board.open(dest.id()));
    let sources = sources.clone();
    let alive = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&alive);
    let stored = dest.clone();
    let handle = tokio::spawn(async move {
        supervise(dest, weak, sources, sink, flag, tls, panic_dest).await;
    });
    Some(Running {
        dest: stored,
        abort: handle.abort_handle(),
        alive,
    })
}

async fn supervise(
    dest: Destination,
    weak: Weak<Fanout>,
    sources: SourceWatch,
    sink: Option<StatusSink>,
    alive: Arc<AtomicBool>,
    tls: crate::tls::Tls,
    panic_dest: Option<String>,
) {
    let mut attempt = 0u32;
    loop {
        let Some(fanout) = weak.upgrade() else {
            break;
        };
        let packets = fanout.subscribe();
        drop(fanout);
        let name = dest.name().to_string();
        let mut child = crate::task::AbortOnDrop::spawn({
            let dest = dest.clone();
            let weak = weak.clone();
            let sources = sources.clone();
            let sink = sink.clone();
            let tls = tls.clone();
            let panic_dest = panic_dest.clone();
            async move {
                panic_for_test(&name, panic_dest.as_deref());
                drive(dest, weak, packets, sources, sink, tls).await;
            }
        });
        match child.wait().await {
            Ok(()) => break,
            Err(err) if err.is_panic() => {
                attempt = attempt.saturating_add(1);
                let message = "destination task panicked";
                eprintln!("streambot: destination {} {message}", dest.name());
                let Ok(state) = Phase::Connecting.fail(attempt, message) else {
                    break;
                };
                log_state(&dest, &state, &sink);
                tokio::time::sleep(backoff_delay(attempt)).await;
            }
            Err(err) => {
                if !err.is_cancelled() {
                    let text = scrub(&err.to_string(), dest.key());
                    eprintln!(
                        "streambot: destination {} task stopped: {text}",
                        dest.name()
                    );
                }
                break;
            }
        }
    }
    alive.store(false, Ordering::Release);
}

#[cfg(any(debug_assertions, feature = "test-hooks"))]
fn panic_for_test(name: &str, target: Option<&str>) {
    let Some(target) = target else {
        return;
    };
    if target != name {
        return;
    }
    static FIRED: AtomicBool = AtomicBool::new(false);
    if FIRED.swap(true, Ordering::AcqRel) {
        return;
    }
    panic!("destination task panicked");
}

#[cfg(not(any(debug_assertions, feature = "test-hooks")))]
fn panic_for_test(_name: &str, _target: Option<&str>) {}

async fn drive(
    dest: Destination,
    mut weak: Weak<Fanout>,
    mut packets: broadcast::Receiver<MediaPacket>,
    mut sources: SourceWatch,
    sink: Option<StatusSink>,
    tls: crate::tls::Tls,
) {
    let mut state = Phase::Connecting;
    if !dest.enabled() {
        state = state.disable();
        log_state(&dest, &state, &sink);
        return;
    }
    let mut attempt = 0u32;
    loop {
        if weak.upgrade().is_none() {
            // The source went away before this destination was live. A new
            // publisher in the hold window is the same source the live path keeps.
            let Some((next_weak, next_packets)) =
                wait_source(&mut sources, &weak, SOURCE_GAP).await
            else {
                break;
            };
            weak = next_weak;
            packets = next_packets;
            continue;
        }
        state = match state.begin() {
            Ok(next) => next,
            Err(current) => {
                log_state(&dest, &current, &sink);
                break;
            }
        };
        log_state(&dest, &state, &sink);
        match forward(
            &dest,
            &mut weak,
            &mut packets,
            &mut sources,
            &mut state,
            &sink,
            &tls,
        )
        .await
        {
            Ok(()) => {
                state = match state.publish_ended() {
                    Ok(next) => next,
                    Err(current) => current,
                };
                log_state(&dest, &state, &sink);
                break;
            }
            Err(error) => {
                let error = error.redact(dest.key()).to_string();
                if weak.upgrade().is_none() {
                    continue;
                }
                if matches!(state, Phase::Live { .. }) {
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

fn log_state(dest: &Destination, state: &Phase, sink: &Option<StatusSink>) {
    note(dest, &state.to_string());
    if let Some(sink) = sink {
        sink.set(state);
    }
}

async fn dial(dest: &Destination) -> Result<TcpStream, PublishError> {
    let target = redact_stream_url(dest.url());
    let addr = dest.resolve().await?;
    let tcp = tokio::time::timeout(IO, TcpStream::connect(addr))
        .await
        .map_err(|_| PublishError::Silent)?
        .map_err(|err| PublishError::from_io(&err, format!("connect to {target}: {err}")))?;
    let _ = tcp.set_nodelay(true);
    Ok(tcp)
}

async fn forward(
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
        let dial = dial(dest);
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
        let (session, started) = open_session(&mut tls, dest, meter).await?;
        let (reader, writer) = tokio::io::split(tls);
        pump(
            reader, writer, session, dest, weak, packets, sources, started, meter, state, sink,
            first_key,
        )
        .await
    } else {
        let (session, started) = open_session(&mut tcp, dest, meter).await?;
        let (reader, writer) = tcp.into_split();
        pump(
            reader, writer, session, dest, weak, packets, sources, started, meter, state, sink,
            first_key,
        )
        .await
    }
}

async fn open_session<S>(
    sock: &mut S,
    dest: &Destination,
    meter: Option<&Meter>,
) -> Result<(rtmp::Outbound, Instant), PublishError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let remaining = rtmp::client_handshake(sock)
        .await
        .map_err(PublishError::from_handshake)?;
    let started = Instant::now();
    let mut session = rtmp::Outbound::new(dest.url().to_string());
    if !remaining.is_empty() {
        apply_input(sock, &mut session, started, &remaining, meter).await?;
    }
    open_publish(sock, &mut session, started, dest, meter).await?;
    Ok((session, started))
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
        send_prelude(&mut *writer, &mut session, weak, meter, &pace).await?;
        let packet = pace.stamp(first_key);
        note_video_step(&mut video_step, last_video, &packet);
        let _ = keep_timestamp(&mut last_video, &mut last_audio, &packet);
        stats.note_video(&packet);
        write_media(&mut *writer, &mut session, &packet, meter).await?;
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
                let mut bytes = prelude_bytes(weak, &pace, &mut session)?;
                bytes.extend(encode_media(&mut session, &packet)?);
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
                apply_input(&mut *writer, &mut session, started, &buf[..n], meter).await?;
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
                            send_prelude(&mut *writer, &mut session, weak, meter, &pace).await?;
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
                                send_prelude(&mut *writer, &mut session, weak, meter, &pace).await?;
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
                                write_all(&mut *writer, &buf.bytes[buf.pos..], meter).await?;
                            }
                        }
                        wrote_key = false;
                        send_prelude(&mut *writer, &mut session, weak, meter, &pace).await?;
                        let packet = pace.stamp(key);
                        note_video_step(&mut video_step, last_video, &packet);
                        if keep_timestamp(&mut last_video, &mut last_audio, &packet) {
                            stats.note_video(&packet);
                            write_media(&mut *writer, &mut session, &packet, meter).await?;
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
    let bytes = encode_media(session, packet)?;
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

    /// A new publish's timestamps start over. The next output dts is the last
    /// one this destination sent, plus one frame.
    fn resume_at(&mut self, input: u32, last_output: u32, frame: u32, now: Instant) {
        let step = frame.clamp(1, 1_000);
        self.output = last_output.saturating_add(step);
        self.input = input;
        self.wall = now;
    }

    fn stamp(&self, mut packet: MediaPacket) -> MediaPacket {
        packet.timestamp = self.map(packet.timestamp);
        packet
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

async fn wait_source(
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

async fn send_prelude<W>(
    sock: &mut W,
    session: &mut rtmp::Outbound,
    weak: &Weak<Fanout>,
    meter: Option<&Meter>,
    pace: &Pace,
) -> Result<(), PublishError>
where
    W: AsyncWrite + Unpin,
{
    let bytes = prelude_bytes(weak, pace, session)?;
    write_all(sock, &bytes, meter).await
}

fn prelude_bytes(
    weak: &Weak<Fanout>,
    pace: &Pace,
    session: &mut rtmp::Outbound,
) -> Result<Vec<u8>, PublishError> {
    let fanout = weak.upgrade().ok_or("publish ended")?;
    let prelude = fanout.headers.lock().expect("headers").prelude();
    drop(fanout);
    let mut bytes = Vec::new();
    for packet in prelude {
        let packet = pace.stamp(packet);
        bytes.extend(encode_media(session, &packet)?);
    }
    Ok(bytes)
}

async fn open_publish<S>(
    sock: &mut S,
    session: &mut rtmp::Outbound,
    started: Instant,
    dest: &Destination,
    meter: Option<&Meter>,
) -> Result<(), PublishError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut connect_sent = false;
    let mut publish_sent = false;
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        if session.is_publishing() {
            return Ok(());
        }
        if session.is_disconnected() && !connect_sent {
            let bytes = session
                .connect(dest.app(), started.elapsed())
                .map_err(|err| PublishError::Other(err.to_string()))?;
            write_all(sock, &bytes, meter).await?;
            connect_sent = true;
            continue;
        }
        if session.is_connected() && !publish_sent {
            let key = dest.key().expose().to_string();
            let bytes = session
                .publish(&key, started.elapsed())
                .map_err(|err| PublishError::Other(err.to_string()))?;
            write_all(sock, &bytes, meter).await?;
            publish_sent = true;
            continue;
        }
        let read = tokio::time::timeout(IO, sock.read(&mut buf))
            .await
            .map_err(|_| PublishError::Silent)?;
        let n =
            read.map_err(|err| PublishError::from_io(&err, format!("destination read: {err}")))?;
        if n == 0 {
            return Err(PublishError::Stopped);
        }
        apply_input(sock, session, started, &buf[..n], meter).await?;
    }
}

async fn apply_input<W>(
    sock: &mut W,
    session: &mut rtmp::Outbound,
    started: Instant,
    bytes: &[u8],
    meter: Option<&Meter>,
) -> Result<(), PublishError>
where
    W: AsyncWrite + Unpin,
{
    let feeds = session
        .feed(bytes, started.elapsed())
        .map_err(|err| PublishError::Other(err.to_string()))?;
    for feed in feeds {
        match feed {
            rtmp::Feed::Bytes(bytes) => write_all(sock, &bytes, meter).await?,
            rtmp::Feed::ConnectRejected => return Err(PublishError::ConnectRejected),
            rtmp::Feed::PublishRejected => return Err(PublishError::Rejected),
        }
    }
    Ok(())
}

fn encode_media(
    session: &mut rtmp::Outbound,
    packet: &MediaPacket,
) -> Result<Vec<u8>, PublishError> {
    session
        .encode(packet)
        .map_err(|err| PublishError::Other(err.to_string()))
}

async fn write_media<W>(
    sock: &mut W,
    session: &mut rtmp::Outbound,
    packet: &MediaPacket,
    meter: Option<&Meter>,
) -> Result<(), PublishError>
where
    W: AsyncWrite + Unpin,
{
    let bytes = encode_media(session, packet)?;
    write_all(sock, &bytes, meter).await
}

async fn write_all<W>(sock: &mut W, bytes: &[u8], meter: Option<&Meter>) -> Result<(), PublishError>
where
    W: AsyncWrite + Unpin,
{
    tokio::time::timeout(WRITE, sock.write_all(bytes))
        .await
        .map_err(|_| PublishError::WriteTimeout)?
        .map_err(|err| PublishError::from_io(&err, format!("destination write: {err}")))?;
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
            dest.key(),
        );
        assert!(!err.contains("super-secret-key"));
        assert!(err.contains("[redacted]"));
    }

    #[test]
    fn publish_errors_are_plain_sentences_without_the_key() {
        let key = "super-secret-key";
        let secret = crate::model::Secret::new(key);
        let rejected =
            "The destination rejected the stream key. Check the key. Stream Bot keeps retrying.";
        let silent = "The server didn't answer. Check the server URL and port.";
        let stopped = "The server stopped accepting the stream. Stream Bot is retrying.";
        let secure = "The server closed the secure connection. Check the key and server.";
        let refused = "Can't reach the server. Check the URL and port.";
        let cases = [
            (
                PublishError::Dns("cdn.example".into()),
                "Can't find cdn.example. Check the server URL.",
            ),
            (PublishError::Rejected, rejected),
            (PublishError::Silent, silent),
            (PublishError::Stopped, stopped),
            (PublishError::ClosedSecure, secure),
            (PublishError::Refused, refused),
            (
                PublishError::ConnectRejected,
                "The server refused the connection. Stream Bot is retrying.",
            ),
            (PublishError::WriteTimeout, "destination write timed out"),
            (
                PublishError::from_handshake(crate::rtmp::HandshakeError::Timeout),
                silent,
            ),
            (
                PublishError::from_handshake(crate::rtmp::HandshakeError::PeerClosed),
                stopped,
            ),
            (
                PublishError::from_tls("rtmps://127.0.0.1:9/live", crate::tls::Error::Timeout),
                silent,
            ),
            (
                PublishError::Other(timeouts::keyframe_error()),
                "No keyframe from the source in 10s. Set OBS keyframe interval to 2s.",
            ),
        ];
        for (err, want) in cases {
            let got = err.redact(&secret);
            assert_eq!(got.to_string(), want);
            assert!(!got.to_string().contains(key));
        }
        let noisy = std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            format!("Connection refused (os error 111) {key}"),
        );
        let got =
            PublishError::from_io(&noisy, format!("connect to example: {key}")).redact(&secret);
        assert_eq!(got.to_string(), refused);
        assert!(!got.to_string().contains(key));
        let eof = std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("close_notify {key} https://docs.rs/rustls"),
        );
        let got = PublishError::from_tls(
            "rtmps://127.0.0.1:9/live",
            crate::tls::Error::Handshake(eof),
        )
        .redact(&secret);
        assert_eq!(got.to_string(), secure);
        assert!(!got.to_string().contains(key));
        assert!(!got.to_string().contains("docs.rs"));
        assert!(!PublishError::WriteTimeout
            .to_string()
            .contains("didn't answer"));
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

    #[test]
    fn backoff_probes_every_two_seconds_after_the_first() {
        assert_eq!(backoff_delay(1), Duration::from_secs(1));
        assert_eq!(backoff_delay(2), Duration::from_secs(2));
        assert_eq!(backoff_delay(3), Duration::from_secs(2));
        assert_eq!(backoff_delay(30), Duration::from_secs(2));
    }
}
