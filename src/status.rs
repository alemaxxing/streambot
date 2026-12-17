use crate::model::{redact_stream_url, DestId, Destination, Phase, SourceKind};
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
    video: Mutex<VideoStats>,
    dests: Mutex<HashMap<DestId, Entry>>,
    next_gen: AtomicU64,
}

/// Latest picture size from the video sequence header, and frame timestamps
/// from the last two seconds of video tags.
#[derive(Default)]
struct VideoStats {
    width: Option<u32>,
    height: Option<u32>,
    frames: VecDeque<u32>,
}

impl VideoStats {
    fn clear(&mut self) {
        *self = Self::default();
    }

    fn note(&mut self, timestamp: u32, payload: &[u8]) {
        if payload.len() < 2 || payload[0] & 0x0f != 7 {
            return;
        }
        if payload[1] == 0 {
            if let Some((width, height)) = crate::flv::avc_sequence_dimensions(payload) {
                self.width = Some(width);
                self.height = Some(height);
            }
            return;
        }
        if payload[1] != 1 {
            return;
        }
        if let Some(&last) = self.frames.back() {
            if timestamp < last || timestamp.saturating_sub(last) > 5_000 {
                self.frames.clear();
            } else if timestamp == last {
                return;
            }
        }
        self.frames.push_back(timestamp);
        while self.frames.len() > 2 {
            let first = self.frames.front().copied().unwrap_or(0);
            let last = self.frames.back().copied().unwrap_or(0);
            if last.saturating_sub(first) <= 2_000 {
                break;
            }
            self.frames.pop_front();
        }
    }

    fn fps(&self) -> Option<f64> {
        let (Some(&first), Some(&last)) = (self.frames.front(), self.frames.back()) else {
            return None;
        };
        let span = last.saturating_sub(first);
        if self.frames.len() < 4 || span < 500 {
            return None;
        }
        let fps = (self.frames.len() - 1) as f64 * 1000.0 / f64::from(span);
        if !(1.0..=120.0).contains(&fps) {
            return None;
        }
        Some((fps * 10.0).round() / 10.0)
    }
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
            video: Mutex::new(VideoStats::default()),
            dests: Mutex::new(HashMap::new()),
            next_gen: AtomicU64::new(1),
        }
    }

    pub(crate) fn set_source(&self, kind: Option<SourceKind>) {
        let prev = self.source.swap(kind);
        if prev != kind {
            self.video_stats().clear();
        }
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

    /// `payload` is one FLV video tag. A sequence header updates the size.
    /// A picture tag updates the frame-rate window.
    pub(crate) fn note_video(&self, timestamp: u32, payload: &[u8]) {
        if !self.publishing() {
            return;
        }
        self.video_stats().note(timestamp, payload);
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

    fn update(&self, id: DestId, gen: u64, state: &Phase) {
        let mut dests = self.dests();
        let Some(entry) = dests.get_mut(&id) else {
            return;
        };
        if entry.gen != gen {
            return;
        }
        match state {
            Phase::Disabled | Phase::WaitingForSource => {}
            Phase::Connecting => {
                entry.phase = Phase::Connecting;
                entry
                    .meter
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .clear();
            }
            Phase::Live { .. } => {
                entry.phase = Phase::Live { bitrate: 0 };
                entry.last_error = None;
            }
            Phase::Backoff { last_error, .. } => {
                entry.last_error = Some(last_error.clone());
                entry.phase = Phase::Backoff {
                    attempt: 0,
                    last_error: last_error.clone(),
                };
                entry
                    .meter
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .clear();
            }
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
        if matches!(entry.phase, Phase::Live { .. }) {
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
        let (width, height, fps) = if publishing {
            let video = self.video_stats();
            (video.width, video.height, video.fps())
        } else {
            (None, None, None)
        };
        Snapshot {
            relaying,
            ingest: IngestSnap {
                publishing,
                source: self.source_kind(),
                bitrate: ingest_bitrate,
                warnings,
                width,
                height,
                fps,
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

    fn video_stats(&self) -> std::sync::MutexGuard<'_, VideoStats> {
        self.video.lock().unwrap_or_else(|err| err.into_inner())
    }
}

impl StatusSink {
    pub(crate) fn set(&self, state: &Phase) {
        self.board.update(self.id, self.gen, state);
    }
}

fn dest_snap(
    dest: &Destination,
    relaying: bool,
    publishing: bool,
    entry: Option<&Entry>,
) -> DestSnap {
    let stored_error = entry.and_then(|entry| match entry.phase {
        Phase::Live { .. } => None,
        _ => entry.last_error.clone(),
    });
    let (state, bitrate, last_error) = if !dest.enabled() || !relaying {
        (Phase::Disabled, 0, stored_error)
    } else if !publishing {
        (Phase::WaitingForSource, 0, stored_error)
    } else {
        match entry {
            None => (Phase::Connecting, 0, None),
            Some(entry) => match &entry.phase {
                Phase::Connecting | Phase::Disabled | Phase::WaitingForSource => {
                    (Phase::Connecting, 0, entry.last_error.clone())
                }
                Phase::Live { .. } => {
                    let bitrate = entry
                        .meter
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .bits_per_sec();
                    (Phase::Live { bitrate }, bitrate, None)
                }
                Phase::Backoff { .. } => (
                    Phase::Backoff {
                        attempt: 0,
                        last_error: entry.last_error.clone().unwrap_or_default(),
                    },
                    0,
                    entry.last_error.clone(),
                ),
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
    /// From the latest AVC sequence header. Null when no header has arrived.
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Frames in the last 2 seconds of video timestamps. Null until a few frames.
    pub fps: Option<f64>,
}

#[derive(Serialize)]
pub(crate) struct DestSnap {
    pub id: DestId,
    pub name: String,
    pub url: String,
    pub enabled: bool,
    pub key_set: bool,
    pub state: Phase,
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
        assert!(json.contains("\"width\":null"), "{json}");
        assert!(json.contains("\"height\":null"), "{json}");
        assert!(json.contains("\"fps\":null"), "{json}");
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
        sink.set(&Phase::Backoff {
            attempt: 1,
            last_error: error.into(),
        });
        sink.set(&Phase::Connecting);
        let snap = board.snapshot(std::slice::from_ref(&dest));
        assert_eq!(snap.destinations[0].state.as_str(), "connecting");
        assert_eq!(snap.destinations[0].last_error.as_deref(), Some(error));

        relay.set(false);
        let paused = board.snapshot(std::slice::from_ref(&dest));
        assert_eq!(paused.destinations[0].state.as_str(), "disabled");
        assert_eq!(paused.destinations[0].last_error.as_deref(), Some(error));
        assert!(!paused.relaying);

        relay.set(true);
        board.set_source(None);
        let waiting = board.snapshot(std::slice::from_ref(&dest));
        assert_eq!(waiting.destinations[0].state.as_str(), "waiting_for_source");
        assert_eq!(waiting.destinations[0].last_error.as_deref(), Some(error));

        board.set_source(Some(SourceKind::Browser));
        let mut off = dest.clone();
        off.set_enabled(false);
        let disabled = board.snapshot(std::slice::from_ref(&off));
        assert_eq!(disabled.destinations[0].state.as_str(), "disabled");
        assert_eq!(disabled.destinations[0].last_error.as_deref(), Some(error));

        drop(sink);
        let kept = board.snapshot(std::slice::from_ref(&dest));
        assert_eq!(kept.destinations[0].last_error.as_deref(), Some(error));

        let sink = board.open(dest.id());
        sink.set(&Phase::Connecting);
        let again = board.snapshot(std::slice::from_ref(&dest));
        assert_eq!(again.destinations[0].state.as_str(), "connecting");
        assert_eq!(again.destinations[0].last_error.as_deref(), Some(error));

        sink.set(&Phase::Live { bitrate: 2_500_000 });
        let live = board.snapshot(std::slice::from_ref(&dest));
        assert_eq!(live.destinations[0].state.as_str(), "live");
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
        sink.set(&Phase::Live { bitrate: 100 });
        let other = board.open(cli.id());
        other.set(&Phase::Backoff {
            attempt: 1,
            last_error: "down".into(),
        });
        let snap = board.snapshot(&[stored, cli]);
        assert_eq!(snap.destinations.len(), 2);
        assert_eq!(snap.destinations[0].name, "saved");
        assert_eq!(snap.destinations[0].state.as_str(), "live");
        assert_eq!(snap.destinations[1].name, "flag");
        assert_eq!(snap.destinations[1].state.as_str(), "backoff");
        let json = serde_json::to_string(&snap).unwrap();
        assert!(json.contains("\"id\":1"), "{json}");
        assert!(json.contains("\"id\":\"cli-1\""), "{json}");
        assert!(!json.contains("stored-key-kept-out"), "{json}");
        assert!(!json.contains("cli-key-kept-out"), "{json}");
    }

    #[test]
    fn snapshot_reads_size_from_the_sequence_header_and_fps_from_frames() {
        let relay = Arc::new(RelaySwitch::new());
        let board = Board::new(relay);
        board.set_source(Some(SourceKind::Browser));
        let sps = [
            0x67, 0x42, 0xc0, 0x1f, 0xd9, 0x00, 0x50, 0x05, 0xbb, 0x01, 0x10, 0x00, 0x00, 0x03,
            0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x83, 0x24, 0x80,
        ];
        let pps = [0x68, 0xcb, 0x83, 0xcb, 0x20];
        let mut raw = vec![0, 0, 0, 1];
        raw.extend_from_slice(&sps);
        raw.extend_from_slice(&[0, 0, 0, 1]);
        raw.extend_from_slice(&pps);
        raw.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]);
        let mut video = crate::flv::VideoAssembler::new();
        let mut timeline = crate::flv::Timeline::new();
        for packet in video.push_at(
            &raw,
            crate::flv::RtpStamp::new(0, 90_000, true, None),
            true,
            &mut timeline,
        ) {
            board.note_video(packet.timestamp, &packet.payload);
        }
        let inter = [0, 0, 0, 1, 0x41, 0x9a, 0x00];
        for step in 1u32..45 {
            let stamp = crate::flv::RtpStamp::new(u64::from(step) * 33 * 90, 90_000, true, None);
            for packet in video.push_at(&inter, stamp, false, &mut timeline) {
                board.note_video(packet.timestamp, &packet.payload);
            }
        }
        let snap = board.snapshot(&[]);
        assert_eq!(snap.ingest.width, Some(1280));
        assert_eq!(snap.ingest.height, Some(720));
        let fps = snap.ingest.fps.expect("fps");
        assert!((27.0..=33.0).contains(&fps), "{fps}");

        board.set_source(None);
        let idle = board.snapshot(&[]);
        assert_eq!(idle.ingest.width, None);
        assert_eq!(idle.ingest.height, None);
        assert_eq!(idle.ingest.fps, None);
    }
}
