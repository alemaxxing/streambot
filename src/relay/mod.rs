use crate::model::{scrub, CliId, Destination, Phase, StoredId};
use crate::session::{Fanout, MediaPacket};
use crate::status::{Board, SlidingBytes, StatusSink};
use crate::store::Store;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;

mod publish;
mod pump;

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

/// Base wait for `attempt`, which starts at 1: 1s, 2s, 4s, 8s, 16s, 32s, then 60s.
fn backoff_base_ms(attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(6);
    (1_000u64 << shift).min(60_000)
}

/// ±25% of [`backoff_base_ms`], capped at 60s. `salt` is mixed with `attempt`
/// so two destinations that fail together do not dial on the same tick.
/// The same pair of inputs always waits the same length.
pub(crate) fn backoff_delay(attempt: u32, salt: u64) -> Duration {
    let base = backoff_base_ms(attempt);
    let swing = base / 4;
    if swing == 0 {
        return Duration::from_millis(base);
    }
    let span = swing.saturating_mul(2);
    let offset = backoff_mix(salt, attempt) % span;
    let ms = if offset < swing {
        base - swing + offset
    } else {
        base.saturating_add(offset - swing).min(60_000)
    };
    Duration::from_millis(ms.max(1))
}

fn backoff_mix(salt: u64, attempt: u32) -> u64 {
    let mut z = salt
        .wrapping_add(u64::from(attempt))
        .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn backoff_salt(name: &str) -> u64 {
    let mut hash = 0xCBF2_9CE4_8422_2325u64;
    for byte in name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01B3);
    }
    hash
}

/// A failure while `live` starts the series over at attempt 1.
fn next_backoff_attempt(was_live: bool, attempt: u32) -> u32 {
    let base = if was_live { 0 } else { attempt };
    base.saturating_add(1)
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
                tokio::time::sleep(backoff_delay(attempt, backoff_salt(dest.name()))).await;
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
                pump::wait_source(&mut sources, &weak, SOURCE_GAP).await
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
        match pump::forward(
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
                attempt = next_backoff_attempt(matches!(state, Phase::Live { .. }), attempt);
                state = match state.fail(attempt, error) {
                    Ok(next) => next,
                    Err(current) => current,
                };
                log_state(&dest, &state, &sink);
                tokio::time::sleep(backoff_delay(attempt, backoff_salt(dest.name()))).await;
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
                PublishError::Other(crate::timeouts::keyframe_error()),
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
    fn backoff_doubles_until_a_minute_and_a_live_failure_starts_over() {
        assert_eq!(backoff_base_ms(1), 1_000);
        assert_eq!(backoff_base_ms(2), 2_000);
        assert_eq!(backoff_base_ms(3), 4_000);
        assert_eq!(backoff_base_ms(4), 8_000);
        assert_eq!(backoff_base_ms(5), 16_000);
        assert_eq!(backoff_base_ms(6), 32_000);
        assert_eq!(backoff_base_ms(7), 60_000);
        assert_eq!(backoff_base_ms(30), 60_000);

        let mut distinct = std::collections::BTreeSet::new();
        for salt in 0..32u64 {
            for attempt in 1..8 {
                let delay = backoff_delay(attempt, salt);
                let base = backoff_base_ms(attempt);
                let low = u128::from(base - base / 4);
                let high = u128::from((base + base / 4).min(60_000));
                let ms = delay.as_millis();
                assert!(
                    (low..=high).contains(&ms),
                    "attempt {attempt} salt {salt} waited {ms}ms, want {low}..={high}"
                );
                assert!(delay <= Duration::from_secs(60));
                distinct.insert(delay);
            }
            assert_eq!(backoff_delay(4, salt), backoff_delay(4, salt));
        }
        assert!(
            distinct.len() > 8,
            "jitter did not spread retries: {distinct:?}"
        );

        assert_eq!(next_backoff_attempt(true, 12), 1);
        assert_eq!(next_backoff_attempt(false, 3), 4);
        let again = backoff_delay(next_backoff_attempt(true, 40), 3);
        assert!(again >= Duration::from_millis(750));
        assert!(again <= Duration::from_millis(1_250));
        let names = ["twitch", "youtube", "kick"];
        let mut by_name = std::collections::BTreeSet::new();
        for name in names {
            by_name.insert(backoff_delay(2, backoff_salt(name)));
        }
        assert!(
            by_name.len() > 1,
            "destinations shared one retry delay: {by_name:?}"
        );
    }
}
