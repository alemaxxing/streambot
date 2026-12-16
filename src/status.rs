use crate::model::{redact_stream_url, ConnectionState, DestId, Destination, SourceKind};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

const WINDOW: Duration = Duration::from_secs(2);

/// Bytes actually written, averaged over [`WINDOW`].
#[derive(Default)]
pub(crate) struct SlidingBytes {
    samples: VecDeque<(Instant, u64)>,
}

impl SlidingBytes {
    pub(crate) fn add(&mut self, n: u64) {
        self.record(Instant::now(), n);
    }

    fn record(&mut self, at: Instant, n: u64) {
        if n == 0 {
            return;
        }
        self.samples.push_back((at, n));
        self.prune(at);
    }

    pub(crate) fn bits_per_sec(&mut self) -> u64 {
        self.bits_per_sec_at(Instant::now())
    }

    fn bits_per_sec_at(&mut self, now: Instant) -> u64 {
        self.prune(now);
        let bytes = self
            .samples
            .iter()
            .fold(0u64, |sum, (_, n)| sum.saturating_add(*n));
        bytes.saturating_mul(8) / WINDOW.as_secs().max(1)
    }

    pub(crate) fn clear(&mut self) {
        self.samples.clear();
    }

    fn prune(&mut self, now: Instant) {
        while self
            .samples
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= WINDOW)
        {
            self.samples.pop_front();
        }
    }
}

/// Process-wide start/stop. Stop drops every destination connection.
/// Ingest keeps accepting.
pub(crate) struct RelaySwitch {
    tx: watch::Sender<bool>,
}

impl RelaySwitch {
    pub(crate) fn new() -> Self {
        let (tx, _) = watch::channel(true);
        Self { tx }
    }

    pub(crate) fn set(&self, on: bool) {
        let _ = self.tx.send(on);
    }

    pub(crate) fn get(&self) -> bool {
        *self.tx.borrow()
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<bool> {
        self.tx.subscribe()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Connecting,
    Live,
    Backoff,
}

struct Entry {
    gen: u64,
    phase: Phase,
    last_error: Option<String>,
    meter: Arc<Mutex<SlidingBytes>>,
}

pub(crate) struct Board {
    relay: Arc<RelaySwitch>,
    source: AtomicSource,
    ingest_meter: Mutex<SlidingBytes>,
    ingest_warnings: Mutex<Vec<String>>,
    dests: Mutex<HashMap<DestId, Entry>>,
    next_gen: AtomicU64,
}

struct StatusLease {
    board: Arc<Board>,
    id: DestId,
    gen: u64,
}

impl Drop for StatusLease {
    fn drop(&mut self) {
        self.board.clear(self.id, self.gen);
    }
}

/// Clones share one lease. The board row clears when the last clone drops.
#[derive(Clone)]
pub(crate) struct StatusSink {
    board: Arc<Board>,
    id: DestId,
    gen: u64,
    pub(crate) meter: Arc<Mutex<SlidingBytes>>,
    _lease: Arc<StatusLease>,
}

/// `SourceKind` stored in an atomic byte. Callers pass [`SourceKind`].
struct AtomicSource(AtomicU8);

impl AtomicSource {
    fn new() -> Self {
        Self(AtomicU8::new(0))
    }

    fn swap(&self, kind: Option<SourceKind>) -> Option<SourceKind> {
        let prev = self.0.swap(encode_source(kind), Ordering::AcqRel);
        decode_source(prev)
    }

    fn load(&self) -> Option<SourceKind> {
        decode_source(self.0.load(Ordering::Acquire))
    }
}

fn encode_source(kind: Option<SourceKind>) -> u8 {
    match kind {
        None => 0,
        Some(SourceKind::Rtmp) => 1,
        Some(SourceKind::Browser) => 2,
    }
}

fn decode_source(tag: u8) -> Option<SourceKind> {
    match tag {
        1 => Some(SourceKind::Rtmp),
        2 => Some(SourceKind::Browser),
        _ => None,
    }
}

impl Board {
    pub(crate) fn new(relay: Arc<RelaySwitch>) -> Self {
        Self {
            relay,
            source: AtomicSource::new(),
            ingest_meter: Mutex::new(SlidingBytes::default()),
            ingest_warnings: Mutex::new(Vec::new()),
            dests: Mutex::new(HashMap::new()),
            next_gen: AtomicU64::new(1),
        }
    }

    pub(crate) fn set_source(&self, kind: Option<SourceKind>) {
        let prev = self.source.swap(kind);
        if prev.is_some() && kind.is_none() {
            self.ingest_meter().clear();
        }
        if kind != Some(SourceKind::Rtmp) {
            self.set_ingest_warnings(Vec::new());
        }
    }

    pub(crate) fn set_ingest_warnings(&self, warnings: Vec<String>) {
        *self
            .ingest_warnings
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = warnings;
    }

    fn publishing(&self) -> bool {
        self.source.load().is_some()
    }

    fn source_kind(&self) -> Option<SourceKind> {
        self.source.load()
    }

    pub(crate) fn ingest_add(&self, n: u64) {
        if n == 0 || !self.publishing() {
            return;
        }
        self.ingest_meter().add(n);
    }

    pub(crate) fn open(self: &Arc<Self>, id: DestId) -> StatusSink {
        let gen = self.next_gen.fetch_add(1, Ordering::Relaxed);
        let meter = Arc::new(Mutex::new(SlidingBytes::default()));
        let mut dests = self.dests();
        let last_error = dests.get(&id).and_then(|entry| entry.last_error.clone());
        dests.insert(
            id,
            Entry {
                gen,
                phase: Phase::Connecting,
                last_error,
                meter: Arc::clone(&meter),
            },
        );
        StatusSink {
            board: Arc::clone(self),
            id,
            gen,
            meter,
            _lease: Arc::new(StatusLease {
                board: Arc::clone(self),
                id,
                gen,
            }),
        }
    }

    fn update(
        &self,
        id: DestId,
        gen: u64,
        phase: Phase,
        last_error: Option<String>,
        clear_meter: bool,
    ) {
        let mut dests = self.dests();
        let Some(entry) = dests.get_mut(&id) else {
            return;
        };
        if entry.gen != gen {
            return;
        }
        entry.phase = phase;
        match phase {
            Phase::Live => entry.last_error = None,
            Phase::Backoff => entry.last_error = last_error,
            Phase::Connecting => {}
        }
        if clear_meter {
            entry
                .meter
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .clear();
        }
    }

    fn clear(&self, id: DestId, gen: u64) {
        let mut dests = self.dests();
        let Some(entry) = dests.get_mut(&id) else {
            return;
        };
        if entry.gen != gen {
            return;
        }
        if entry.phase == Phase::Live {
            dests.remove(&id);
            return;
        }
        entry.gen = 0;
    }

    pub(crate) fn snapshot(&self, destinations: &[Destination]) -> Snapshot {
        let relaying = self.relay.get();
        let publishing = self.publishing();
        let ingest_bitrate = if publishing {
            self.ingest_meter().bits_per_sec()
        } else {
            0
        };
        let mut dests = self.dests();
        dests.retain(|id, _| destinations.iter().any(|dest| dest.id() == *id));
        let destinations = destinations
            .iter()
            .map(|dest| dest_snap(dest, relaying, publishing, dests.get(&dest.id())))
            .collect();
        let warnings = self
            .ingest_warnings
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        Snapshot {
            relaying,
            ingest: IngestSnap {
                publishing,
                source: self.source_kind(),
                bitrate: ingest_bitrate,
                warnings,
            },
            destinations,
        }
    }

    fn dests(&self) -> std::sync::MutexGuard<'_, HashMap<DestId, Entry>> {
        self.dests.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn ingest_meter(&self) -> std::sync::MutexGuard<'_, SlidingBytes> {
        self.ingest_meter
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }
}

impl StatusSink {
    pub(crate) fn set(&self, state: &ConnectionState) {
        let (phase, last_error, clear_meter) = match state {
            ConnectionState::Disabled => return,
            ConnectionState::Connecting => (Phase::Connecting, None, true),
            ConnectionState::Live { .. } => (Phase::Live, None, false),
            ConnectionState::Backoff { last_error, .. } => {
                (Phase::Backoff, Some(last_error.clone()), true)
            }
        };
        self.board
            .update(self.id, self.gen, phase, last_error, clear_meter);
    }
}

fn dest_snap(
    dest: &Destination,
    relaying: bool,
    publishing: bool,
    entry: Option<&Entry>,
) -> DestSnap {
    let stored_error = entry.and_then(|entry| match entry.phase {
        Phase::Live => None,
        _ => entry.last_error.clone(),
    });
    let (state, bitrate, last_error) = if !dest.enabled() || !relaying {
        ("disabled", 0, stored_error)
    } else if !publishing {
        ("waiting_for_source", 0, stored_error)
    } else {
        match entry {
            None => ("connecting", 0, None),
            Some(entry) => match entry.phase {
                Phase::Connecting => ("connecting", 0, entry.last_error.clone()),
                Phase::Live => {
                    let bitrate = entry
                        .meter
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .bits_per_sec();
                    ("live", bitrate, None)
                }
                Phase::Backoff => ("backoff", 0, entry.last_error.clone()),
            },
        }
    };
    DestSnap {
        id: dest.id(),
        name: dest.name().to_string(),
        url: redact_stream_url(dest.url()),
        enabled: dest.enabled(),
        key_set: !dest.key().expose().is_empty(),
        state,
        bitrate,
        last_error,
    }
}

#[derive(Serialize)]
pub(crate) struct Snapshot {
    pub relaying: bool,
    pub ingest: IngestSnap,
    pub destinations: Vec<DestSnap>,
}

#[derive(Serialize)]
pub(crate) struct IngestSnap {
    pub publishing: bool,
    pub source: Option<SourceKind>,
    pub bitrate: u64,
    pub warnings: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct DestSnap {
    pub id: DestId,
    pub name: String,
    pub url: String,
    pub enabled: bool,
    pub key_set: bool,
    pub state: &'static str,
    pub bitrate: u64,
    pub last_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DestId, Secret};
    use crate::source::SourceKind;

    #[test]
    fn sliding_window_averages_bytes_over_two_seconds() {
        let mut meter = SlidingBytes::default();
        let t0 = Instant::now();
        meter.record(t0, 1000);
        meter.record(t0 + Duration::from_millis(500), 500);
        assert_eq!(
            meter.bits_per_sec_at(t0 + Duration::from_secs(1)),
            1500 * 8 / 2
        );
        assert_eq!(meter.bits_per_sec_at(t0 + Duration::from_secs(3)), 0);
    }

    #[test]
    fn snapshot_never_contains_the_stream_key() {
        let relay = Arc::new(RelaySwitch::new());
        let board = Board::new(Arc::clone(&relay));
        let key = "snapshot-secret-key-77aa19";
        let dest = crate::model::Destination::try_new(
            DestId::stored(7),
            "one",
            crate::model::PublishUrl::parse("rtmp://127.0.0.1:9/live").unwrap(),
            Secret::new(key),
            true,
        )
        .unwrap();
        let json = serde_json::to_string(&board.snapshot(std::slice::from_ref(&dest))).unwrap();
        assert!(!json.contains(key), "{json}");
        assert!(json.contains("rtmp://127.0.0.1:9/live"));
        assert!(json.contains("\"key_set\":true"));
        assert!(json.contains("\"relaying\":true"));
        assert!(json.contains("waiting_for_source"), "{json}");
        assert!(json.contains("\"source\":null"), "{json}");

        board.set_source(Some(SourceKind::Browser));
        let json = serde_json::to_string(&board.snapshot(std::slice::from_ref(&dest))).unwrap();
        assert!(json.contains("\"source\":\"browser\""), "{json}");
        assert!(json.contains("\"publishing\":true"), "{json}");
        assert!(json.contains("connecting"), "{json}");
        assert!(!json.contains("waiting_for_source"), "{json}");
    }

    #[test]
    fn last_error_stays_until_the_destination_is_live() {
        let relay = Arc::new(RelaySwitch::new());
        let _rx = relay.subscribe();
        let board = Arc::new(Board::new(Arc::clone(&relay)));
        let error = "Can't reach the server. Check the URL and port.";
        let dest = crate::model::Destination::try_new(
            DestId::stored(7),
            "one",
            crate::model::PublishUrl::parse("rtmp://127.0.0.1:9/live").unwrap(),
            Secret::new("kept-out-of-status"),
            true,
        )
        .unwrap();
        board.set_source(Some(SourceKind::Browser));
        let sink = board.open(dest.id());
        sink.set(&ConnectionState::Backoff {
            attempt: 1,
            last_error: error.into(),
        });
        sink.set(&ConnectionState::Connecting);
        let snap = board.snapshot(std::slice::from_ref(&dest));
        assert_eq!(snap.destinations[0].state, "connecting");
        assert_eq!(snap.destinations[0].last_error.as_deref(), Some(error));

        relay.set(false);
        let paused = board.snapshot(std::slice::from_ref(&dest));
        assert_eq!(paused.destinations[0].state, "disabled");
        assert_eq!(paused.destinations[0].last_error.as_deref(), Some(error));
        assert!(!paused.relaying);

        relay.set(true);
        board.set_source(None);
        let waiting = board.snapshot(std::slice::from_ref(&dest));
        assert_eq!(waiting.destinations[0].state, "waiting_for_source");
        assert_eq!(waiting.destinations[0].last_error.as_deref(), Some(error));

        board.set_source(Some(SourceKind::Browser));
        let mut off = dest.clone();
        off.set_enabled(false);
        let disabled = board.snapshot(std::slice::from_ref(&off));
        assert_eq!(disabled.destinations[0].state, "disabled");
        assert_eq!(disabled.destinations[0].last_error.as_deref(), Some(error));

        drop(sink);
        let kept = board.snapshot(std::slice::from_ref(&dest));
        assert_eq!(kept.destinations[0].last_error.as_deref(), Some(error));

        let sink = board.open(dest.id());
        sink.set(&ConnectionState::Connecting);
        let again = board.snapshot(std::slice::from_ref(&dest));
        assert_eq!(again.destinations[0].state, "connecting");
        assert_eq!(again.destinations[0].last_error.as_deref(), Some(error));

        sink.set(&ConnectionState::Live { bitrate: 2_500_000 });
        let live = board.snapshot(std::slice::from_ref(&dest));
        assert_eq!(live.destinations[0].state, "live");
        assert!(live.destinations[0].last_error.is_none());
        let json = serde_json::to_string(&live).unwrap();
        assert!(json.contains("\"state\":\"live\""));
        assert!(!json.contains("Reconnecting"));
        assert!(!json.contains("kept-out-of-status"));
    }

    #[test]
    fn stored_and_cli_rows_do_not_overwrite_each_other() {
        let relay = Arc::new(RelaySwitch::new());
        let board = Arc::new(Board::new(Arc::clone(&relay)));
        board.set_source(Some(SourceKind::Rtmp));
        let stored = crate::model::Destination::try_new(
            DestId::stored(1),
            "saved",
            crate::model::PublishUrl::parse("rtmp://127.0.0.1:9/live").unwrap(),
            Secret::new("stored-key-kept-out"),
            true,
        )
        .unwrap();
        let cli = crate::model::Destination::try_new(
            DestId::cli(1),
            "flag",
            crate::model::PublishUrl::parse("rtmp://127.0.0.1:10/live").unwrap(),
            Secret::new("cli-key-kept-out"),
            true,
        )
        .unwrap();
        let sink = board.open(stored.id());
        sink.set(&ConnectionState::Live { bitrate: 100 });
        let other = board.open(cli.id());
        other.set(&ConnectionState::Backoff {
            attempt: 1,
            last_error: "down".into(),
        });
        let snap = board.snapshot(&[stored, cli]);
        assert_eq!(snap.destinations.len(), 2);
        assert_eq!(snap.destinations[0].name, "saved");
        assert_eq!(snap.destinations[0].state, "live");
        assert_eq!(snap.destinations[1].name, "flag");
        assert_eq!(snap.destinations[1].state, "backoff");
        let json = serde_json::to_string(&snap).unwrap();
        assert!(json.contains("\"id\":1"), "{json}");
        assert!(json.contains("\"id\":\"cli-1\""), "{json}");
        assert!(!json.contains("stored-key-kept-out"), "{json}");
        assert!(!json.contains("cli-key-kept-out"), "{json}");
    }
}
