use bytes::Bytes;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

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

/// Fanout for one ingest publish. The held receiver keeps packets until the relay takes it.
pub struct Fanout {
    pub tx: broadcast::Sender<MediaPacket>,
    pub hold: Mutex<Option<broadcast::Receiver<MediaPacket>>>,
    pub headers: Mutex<Headers>,
}

impl Fanout {
    pub fn new() -> Arc<Self> {
        let (tx, rx) = broadcast::channel(2048);
        Arc::new(Self {
            tx,
            hold: Mutex::new(Some(rx)),
            headers: Mutex::new(Headers::default()),
        })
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
}
