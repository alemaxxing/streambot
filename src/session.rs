use bytes::Bytes;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{broadcast, Notify};

/// How many media packets a destination may have unread before it has lagged.
/// Push never waits on a destination. A lagged destination drops to the next
/// keyframe instead of stalling ingest or any other destination.
pub(crate) const DEST_BUFFER: usize = 256;

/// One media message from the ingest, already a raw RTMP/FLV payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MediaPacket {
    pub(crate) kind: MediaKind,
    pub(crate) timestamp: u32,
    pub(crate) payload: Bytes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaKind {
    Video,
    Audio,
    Script,
}

/// Codec sequence headers and the latest script-data tag for a publish.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Headers {
    pub(crate) script: Option<MediaPacket>,
    pub(crate) video_sequence: Option<MediaPacket>,
    pub(crate) audio_sequence: Option<MediaPacket>,
}

impl Headers {
    pub(crate) fn note(&mut self, packet: &MediaPacket) {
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
    pub(crate) fn prelude(&self) -> Vec<MediaPacket> {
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

pub(crate) fn is_video_sequence(data: &[u8]) -> bool {
    data.len() >= 2 && data[0] & 0x0f == 7 && data[1] == 0
}

pub(crate) fn is_audio_sequence(data: &[u8]) -> bool {
    data.len() >= 2 && data[0] >> 4 == 10 && data[1] == 0
}

/// An AVC keyframe that a destination can start (or restart) playback on.
/// Sequence headers use the keyframe frame-type too, and those ride in the prelude.
pub(crate) fn is_video_keyframe(data: &[u8]) -> bool {
    data.len() >= 2 && data[0] >> 4 == 1 && data[0] & 0x0f == 7 && data[1] == 1
}

/// Video this process cannot relay. Classic FLV AVC is codec id 7 with the
/// enhanced-RTMP bit clear. Enhanced RTMP sets bit 7 (`isExHeader`) and then a
/// FourCC such as `hvc1` or `av01`. v1 only forwards H.264/AVC.
pub(crate) fn is_unsupported_video(data: &[u8]) -> bool {
    let Some(&first) = data.first() else {
        return false;
    };
    if first & 0x80 != 0 {
        return true;
    }
    first & 0x0f != 7
}

/// Fanout for one ingest publish. Each destination subscribes on its own.
pub(crate) struct Fanout {
    tx: broadcast::Sender<MediaPacket>,
    pub(crate) headers: Mutex<Headers>,
    need_key: AtomicBool,
    key_notify: Arc<Notify>,
}

impl Fanout {
    pub(crate) fn new() -> Arc<Self> {
        let (tx, _) = broadcast::channel(DEST_BUFFER);
        Arc::new(Self {
            tx,
            headers: Mutex::new(Headers::default()),
            need_key: AtomicBool::new(false),
            key_notify: Arc::new(Notify::new()),
        })
    }

    /// A destination is waiting on a keyframe. The browser source sends PLI.
    /// An RTMP publisher ignores this and keeps its own GOP.
    pub(crate) fn request_keyframe(&self) {
        self.need_key.store(true, Ordering::Release);
        self.key_notify.notify_waiters();
    }

    pub(crate) fn take_keyframe_request(&self) -> bool {
        self.need_key.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn keyframe_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.key_notify)
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<MediaPacket> {
        self.tx.subscribe()
    }

    pub(crate) fn push(&self, packet: MediaPacket) {
        self.headers.lock().expect("headers").note(&packet);
        let _ = self.tx.send(packet);
    }
}

/// Queue the publish for the relay. `Err` means the channel is full or closed.
pub(crate) fn enqueue_publish(
    joins: &tokio::sync::mpsc::Sender<Weak<Fanout>>,
    fanout: &Arc<Fanout>,
) -> Result<(), &'static str> {
    joins
        .try_send(Arc::downgrade(fanout))
        .map(|_| ())
        .map_err(|_| "relay is not receiving publishes")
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

    fn enhanced(header: u8, fourcc: &[u8; 4]) -> Vec<u8> {
        let mut tag = vec![header];
        tag.extend_from_slice(fourcc);
        tag
    }

    #[test]
    fn enhanced_rtmp_hevc_and_av1_are_not_avc() {
        // Keyframe (frame type 1) with isExHeader and coded-frames packet type 1.
        let hevc_key = enhanced(0x91, b"hvc1");
        let hevc_seq = enhanced(0x90, b"hev1");
        let av1_key = enhanced(0x91, b"av01");
        let av1_inter = enhanced(0xA1, b"av01");
        for tag in [&hevc_key, &hevc_seq, &av1_key, &av1_inter] {
            assert!(is_unsupported_video(tag), "{tag:?}");
            assert!(!is_video_keyframe(tag), "{tag:?}");
        }
        // Legacy HEVC codec id 12, keyframe.
        assert!(is_unsupported_video(&[0x1c, 0x01]));
        assert!(!is_video_keyframe(&[0x1c, 0x01]));
        // VP6.
        assert!(is_unsupported_video(&[0x12]));
        let avc_key = [0x17, 0x01, 0x00, 0x00, 0x00, 0x01];
        let avc_seq = [0x17, 0x00, 0x00, 0x00, 0x00];
        let avc_inter = [0x27, 0x01, 0x00, 0x00, 0x00];
        assert!(!is_unsupported_video(&avc_key));
        assert!(is_video_keyframe(&avc_key));
        assert!(!is_unsupported_video(&avc_seq));
        assert!(!is_unsupported_video(&avc_inter));
        assert!(!is_unsupported_video(&[]));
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
