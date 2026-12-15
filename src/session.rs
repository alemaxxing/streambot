use bytes::Bytes;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, Notify};

/// How many media packets a destination may have unread before it has lagged.
/// Push never waits on a destination. A lagged destination drops to the next
/// keyframe instead of stalling ingest or any other destination.
pub const DEST_BUFFER: usize = 256;

/// One media message from the ingest, already a raw RTMP/FLV payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaPacket {
    pub kind: MediaKind,
    pub timestamp: u32,
    pub payload: Bytes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Audio,
    Script,
}

/// Codec sequence headers and the latest script-data tag for a publish.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Headers {
    pub script: Option<MediaPacket>,
    pub video_sequence: Option<MediaPacket>,
    pub audio_sequence: Option<MediaPacket>,
}

impl Headers {
    pub fn note(&mut self, packet: &MediaPacket) {
        match packet.kind {
            MediaKind::Script => self.script = Some(packet.clone()),
            MediaKind::Video if is_video_sequence(&packet.payload) => {
                self.video_sequence = Some(packet.clone());
            }
            MediaKind::Audio if is_audio_sequence(&packet.payload) => {
                self.audio_sequence = Some(packet.clone());
            }
            MediaKind::Video | MediaKind::Audio => {}
        }
    }

    /// Metadata, then video sequence header, then audio sequence header.
    pub fn prelude(&self) -> Vec<MediaPacket> {
        let mut packets = Vec::new();
        if let Some(packet) = &self.script {
            packets.push(packet.clone());
        }
        if let Some(packet) = &self.video_sequence {
            packets.push(packet.clone());
        }
        if let Some(packet) = &self.audio_sequence {
            packets.push(packet.clone());
        }
        packets
    }
}

pub fn is_video_sequence(data: &[u8]) -> bool {
    data.len() >= 2 && data[0] & 0x0f == 7 && data[1] == 0
}

pub fn is_audio_sequence(data: &[u8]) -> bool {
    data.len() >= 2 && data[0] >> 4 == 10 && data[1] == 0
}

/// An AVC keyframe that a destination can start (or restart) playback on.
/// Sequence headers use the keyframe frame-type too, and those ride in the prelude.
pub fn is_video_keyframe(data: &[u8]) -> bool {
    data.len() >= 2 && data[0] >> 4 == 1 && data[0] & 0x0f == 7 && data[1] == 1
}

/// Fanout for one ingest publish. Each destination subscribes on its own.
pub struct Fanout {
    tx: broadcast::Sender<MediaPacket>,
    pub headers: Mutex<Headers>,
    stopped: Arc<AtomicBool>,
    notify: Arc<Notify>,
    need_key: AtomicBool,
    key_notify: Arc<Notify>,
}

impl Drop for Fanout {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.notify.notify_one();
    }
}

/// Wakes when the ingest drops the [`Fanout`].
pub struct Finish {
    stopped: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl Finish {
    pub async fn wait(&self) {
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            self.notify.notified().await;
        }
    }
}

impl Fanout {
    pub fn new() -> Arc<Self> {
        let (tx, _) = broadcast::channel(DEST_BUFFER);
        Arc::new(Self {
            tx,
            headers: Mutex::new(Headers::default()),
            stopped: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
            need_key: AtomicBool::new(false),
            key_notify: Arc::new(Notify::new()),
        })
    }

    /// A destination is waiting on a keyframe. The browser source sends PLI.
    /// An RTMP publisher ignores this and keeps its own GOP.
    pub fn request_keyframe(&self) {
        self.need_key.store(true, Ordering::Release);
        self.key_notify.notify_waiters();
    }

    pub fn take_keyframe_request(&self) -> bool {
        self.need_key.swap(false, Ordering::AcqRel)
    }

    pub fn keyframe_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.key_notify)
    }

    pub fn finished(&self) -> Finish {
        Finish {
            stopped: Arc::clone(&self.stopped),
            notify: Arc::clone(&self.notify),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<MediaPacket> {
        self.tx.subscribe()
    }

    pub fn push(&self, packet: MediaPacket) {
        self.headers.lock().expect("headers").note(&packet);
        let _ = self.tx.send(packet);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_headers_are_cached_and_media_is_not() {
        let mut headers = Headers::default();
        let script = MediaPacket {
            kind: MediaKind::Script,
            timestamp: 0,
            payload: Bytes::from_static(b"onMetaData"),
        };
        let video_seq = MediaPacket {
            kind: MediaKind::Video,
            timestamp: 0,
            payload: Bytes::from_static(&[0x17, 0x00, 0x00, 0x00, 0x00]),
        };
        let video = MediaPacket {
            kind: MediaKind::Video,
            timestamp: 33,
            payload: Bytes::from_static(&[0x27, 0x01, 0x00, 0x00, 0x00, 0xff]),
        };
        let audio_seq = MediaPacket {
            kind: MediaKind::Audio,
            timestamp: 0,
            payload: Bytes::from_static(&[0xaf, 0x00, 0x12, 0x10]),
        };
        let audio = MediaPacket {
            kind: MediaKind::Audio,
            timestamp: 23,
            payload: Bytes::from_static(&[0xaf, 0x01, 0x11]),
        };
        for packet in [&script, &video_seq, &video, &audio_seq, &audio] {
            headers.note(packet);
        }
        assert_eq!(headers.prelude(), vec![script, video_seq, audio_seq]);
    }

    #[test]
    fn video_keyframe_is_an_avc_nalu_not_a_sequence_header() {
        assert!(is_video_keyframe(&[0x17, 0x01, 0x00, 0x00, 0x00, 0x01]));
        assert!(!is_video_keyframe(&[0x17, 0x00, 0x00, 0x00, 0x00]));
        assert!(!is_video_keyframe(&[0x27, 0x01, 0x00, 0x00, 0x00]));
        assert!(!is_video_keyframe(&[0xaf, 0x01, 0x11]));
    }

    #[test]
    fn a_slow_subscriber_does_not_block_push_or_a_kept_up_subscriber() {
        let fanout = Fanout::new();
        let mut slow = fanout.subscribe();
        let mut fast = fanout.subscribe();
        let mut got = 0usize;
        for timestamp in 0..1_000u32 {
            fanout.push(MediaPacket {
                kind: MediaKind::Video,
                timestamp,
                payload: Bytes::from_static(&[0x17, 0x01, 0x00, 0x00, 0x00]),
            });
            loop {
                match fast.try_recv() {
                    Ok(packet) => {
                        got += 1;
                        assert_eq!(packet.timestamp, (got - 1) as u32);
                    }
                    Err(broadcast::error::TryRecvError::Empty) => break,
                    Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                    Err(broadcast::error::TryRecvError::Closed) => panic!("fanout closed"),
                }
            }
        }
        assert_eq!(got, 1_000);
        assert!(matches!(
            slow.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
    }
}
