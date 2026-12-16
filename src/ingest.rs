use crate::model::{constant_time_eq, Secret};
use crate::rtmp;
use crate::session::{is_video_keyframe, Fanout, MediaKind};
use crate::source::{Claim, SourceKind, SourceSlot};
use crate::status::Board;
use crate::timeouts::{self, INGEST_PRE_PUBLISH_IDLE, INGEST_READ_IDLE};
use bytes::Bytes;
use kodecs_rtmp::handshake::PeerType;
use kodecs_rtmp::sessions::{
    ServerSession, ServerSessionAny, ServerSessionConfig, ServerSessionEvent, ServerSessionResult,
};
use kodecs_rtmp::time::RtmpTimestamp;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

struct Conn {
    sock: TcpStream,
    started: Instant,
    session: Option<ServerSessionAny>,
    slot: Arc<SourceSlot>,
    held: Option<Claim>,
    joins: mpsc::Sender<Weak<Fanout>>,
    fanout: Option<Arc<Fanout>>,
    board: Arc<Board>,
    watch: PlatformWatch,
    key: Option<Secret>,
}

pub async fn serve(
    listener: TcpListener,
    joins: mpsc::Sender<Weak<Fanout>>,
    board: Arc<Board>,
    slot: Arc<SourceSlot>,
    ingest_key: Option<Secret>,
) -> Result<(), String> {
    let pending = Arc::new(AtomicUsize::new(0));
    loop {
        let (sock, _) = listener
            .accept()
            .await
            .map_err(|e| format!("accept: {e}"))?;
        if pending.load(Ordering::Acquire) >= timeouts::PENDING_ACCEPTS {
            eprintln!("streambot: ingest dropped a connection: too many waiting to publish");
            drop(sock);
            continue;
        }
        pending.fetch_add(1, Ordering::AcqRel);
        let mut hold = PendingAccept::held(Arc::clone(&pending));
        let slot = Arc::clone(&slot);
        let joins = joins.clone();
        let board = Arc::clone(&board);
        let ingest_key = ingest_key.clone();
        tokio::spawn(async move {
            if let Err(err) = connection(sock, slot, joins, board, ingest_key, &mut hold).await {
                eprintln!("streambot: ingest connection closed: {err}");
            }
        });
    }
}

/// One accepted socket that has not published yet. Drop, or [`PendingAccept::release`]
/// on a successful publish, frees the slot.
struct PendingAccept {
    count: Arc<AtomicUsize>,
    held: bool,
}

impl PendingAccept {
    fn held(count: Arc<AtomicUsize>) -> Self {
        Self { count, held: true }
    }

    fn release(&mut self) {
        if self.held {
            self.count.fetch_sub(1, Ordering::AcqRel);
            self.held = false;
        }
    }
}

impl Drop for PendingAccept {
    fn drop(&mut self) {
        self.release();
    }
}

async fn connection(
    sock: TcpStream,
    slot: Arc<SourceSlot>,
    joins: mpsc::Sender<Weak<Fanout>>,
    board: Arc<Board>,
    ingest_key: Option<Secret>,
    pending: &mut PendingAccept,
) -> Result<(), String> {
    let mut sock = sock;
    let _ = sock.set_nodelay(true);
    let remaining = rtmp::handshake(&mut sock, PeerType::Server).await?;
    let (session, initial) =
        ServerSession::new(ServerSessionConfig::new()).map_err(|e| e.to_string())?;
    let mut conn = Conn {
        sock,
        started: Instant::now(),
        session: Some(ServerSessionAny::Started(session)),
        slot,
        held: None,
        joins,
        fanout: None,
        board,
        watch: PlatformWatch::new(),
        key: ingest_key,
    };
    conn.write_results(initial).await?;
    if !remaining.is_empty() {
        conn.pump(&remaining).await?;
    }
    if conn.fanout.is_some() {
        pending.release();
    }
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        if matches!(conn.session, Some(ServerSessionAny::Completed(_))) {
            break;
        }
        let idle = if conn.fanout.is_some() {
            INGEST_READ_IDLE
        } else {
            INGEST_PRE_PUBLISH_IDLE
        };
        let n = match tokio::time::timeout(idle, conn.sock.read(&mut buf)).await {
            Ok(Ok(n)) => n,
            Ok(Err(err)) => return Err(format!("ingest read: {err}")),
            Err(_) => {
                return Err(if conn.fanout.is_some() {
                    "ingest idle: no media".into()
                } else {
                    "ingest idle: publish did not start".into()
                });
            }
        };
        if n == 0 {
            break;
        }
        conn.pump(&buf[..n]).await?;
        if conn.fanout.is_some() {
            pending.release();
            conn.board.ingest_add(n as u64);
        }
    }
    Ok(())
}

impl Conn {
    async fn pump(&mut self, bytes: &[u8]) -> Result<(), String> {
        let elapsed = self.started.elapsed();
        let session = self.session.take().ok_or("ingest session ended")?;
        let (next, results) = session
            .handle_input(bytes, elapsed)
            .map_err(|e| e.to_string())?;
        self.session = Some(next);
        for result in results {
            match result {
                ServerSessionResult::OutboundResponse(packet) => {
                    self.sock
                        .write_all(&packet.bytes)
                        .await
                        .map_err(|e| format!("ingest write: {e}"))?;
                }
                ServerSessionResult::RaisedEvent(event) => self.on_event(event).await?,
                ServerSessionResult::UnhandleableMessageReceived(_) => {}
            }
        }
        Ok(())
    }

    async fn on_event(&mut self, event: ServerSessionEvent) -> Result<(), String> {
        let elapsed = self.started.elapsed();
        let session = self.session.take().ok_or("ingest session ended")?;
        let session = match (session, event) {
            (
                ServerSessionAny::ConnectRequested(session),
                ServerSessionEvent::ConnectionRequested { .. },
            ) => {
                eprintln!("streambot: ingest connect");
                let (session, results) =
                    session.accept_connect(elapsed).map_err(|e| e.to_string())?;
                self.write_results(results).await?;
                ServerSessionAny::Connected(session)
            }
            (
                ServerSessionAny::PublishRequested(session),
                ServerSessionEvent::PublishStreamRequested { stream_key, .. },
            ) => {
                if self
                    .key
                    .as_ref()
                    .is_some_and(|key| !constant_time_eq(key.expose(), &stream_key))
                {
                    eprintln!("streambot: ingest publish rejected");
                    let (session, results) = session
                        .reject_publish("NetStream.Publish.BadName", "stream key rejected", elapsed)
                        .map_err(|e| e.to_string())?;
                    self.write_results(results).await?;
                    ServerSessionAny::Completed(session)
                } else {
                    let claim = self.slot.claim(SourceKind::Rtmp, &self.board);
                    if self.fanout.is_some() || claim.is_none() {
                        let (session, results) = session
                            .reject_publish(
                                "NetStream.Publish.BadName",
                                "a publisher is already connected",
                                elapsed,
                            )
                            .map_err(|e| e.to_string())?;
                        self.write_results(results).await?;
                        ServerSessionAny::Completed(session)
                    } else {
                        self.held = claim;
                        let (session, results) =
                            session.accept_publish(elapsed).map_err(|e| e.to_string())?;
                        self.write_results(results).await?;
                        let fanout = Fanout::new();
                        if self.joins.try_send(Arc::downgrade(&fanout)).is_err() {
                            eprintln!("streambot: relay is not receiving publishes");
                        }
                        self.fanout = Some(fanout);
                        eprintln!("streambot: ingest publish started");
                        ServerSessionAny::Publishing(session)
                    }
                }
            }
            (
                ServerSessionAny::PlayRequested(session),
                ServerSessionEvent::PlayStreamRequested { .. },
            ) => {
                let (session, results) = session
                    .reject_play(
                        "NetStream.Play.Failed",
                        "this server accepts publish only",
                        elapsed,
                    )
                    .map_err(|e| e.to_string())?;
                self.write_results(results).await?;
                ServerSessionAny::Completed(session)
            }
            (session, ServerSessionEvent::PublishStreamFinished { .. }) => {
                self.fanout = None;
                self.held = None;
                eprintln!("streambot: ingest publish finished");
                session
            }
            (
                session,
                ServerSessionEvent::VideoDataReceived {
                    data, timestamp, ..
                },
            ) => {
                self.push(MediaKind::Video, timestamp, data);
                session
            }
            (
                session,
                ServerSessionEvent::AudioDataReceived {
                    data, timestamp, ..
                },
            ) => {
                self.push(MediaKind::Audio, timestamp, data);
                session
            }
            (
                session,
                ServerSessionEvent::DataReceived {
                    data, timestamp, ..
                },
            ) => {
                self.push(MediaKind::Script, timestamp, data);
                session
            }
            (session, _) => session,
        };
        self.session = Some(session);
        Ok(())
    }

    fn push(&mut self, kind: MediaKind, timestamp: RtmpTimestamp, payload: Bytes) {
        let Some(fanout) = &self.fanout else {
            return;
        };
        if self.watch.observe(kind, timestamp.value, &payload) {
            self.board.set_ingest_warnings(self.watch.messages());
        }
        fanout.push(crate::session::MediaPacket {
            kind,
            timestamp: timestamp.value,
            payload,
        });
    }

    async fn write_results(&mut self, results: Vec<ServerSessionResult>) -> Result<(), String> {
        for result in results {
            if let ServerSessionResult::OutboundResponse(packet) = result {
                self.sock
                    .write_all(&packet.bytes)
                    .await
                    .map_err(|e| format!("ingest write: {e}"))?;
            }
        }
        Ok(())
    }
}

/// Platform rules for an RTMP passthrough. Warn only; the bytes are not rewritten.
struct PlatformWatch {
    last_key: Option<u32>,
    long_gop: bool,
    not_aac: bool,
    bad_rate: bool,
}

impl PlatformWatch {
    fn new() -> Self {
        Self {
            last_key: None,
            long_gop: false,
            not_aac: false,
            bad_rate: false,
        }
    }

    fn observe(&mut self, kind: MediaKind, timestamp: u32, payload: &[u8]) -> bool {
        let before = (self.long_gop, self.not_aac, self.bad_rate);
        match kind {
            MediaKind::Video => self.note_video(timestamp, payload),
            MediaKind::Audio => self.note_audio(payload),
            MediaKind::Script => {}
        }
        before != (self.long_gop, self.not_aac, self.bad_rate)
    }

    fn note_video(&mut self, timestamp: u32, payload: &[u8]) {
        if !is_video_keyframe(payload) {
            return;
        }
        if let Some(prev) = self.last_key {
            if timestamp > prev && timestamp - prev > 4_000 {
                self.long_gop = true;
            }
        }
        self.last_key = Some(timestamp);
    }

    fn note_audio(&mut self, payload: &[u8]) {
        if payload.len() < 2 {
            return;
        }
        let format = payload[0] >> 4;
        if format != 10 {
            self.not_aac = true;
            return;
        }
        if payload[1] != 0 || payload.len() < 4 {
            return;
        }
        match aac_sample_rate(&payload[2..]) {
            Some(44_100) | Some(48_000) => {}
            Some(_) => self.bad_rate = true,
            None => {}
        }
    }

    fn messages(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.long_gop {
            out.push("keyframe interval is over 4s".into());
        }
        if self.not_aac {
            out.push("audio is not AAC".into());
        }
        if self.bad_rate {
            out.push("audio sample rate is not 44.1 or 48 kHz".into());
        }
        out
    }
}

fn aac_sample_rate(asc: &[u8]) -> Option<u32> {
    if asc.len() < 2 {
        return None;
    }
    let bits = (u16::from(asc[0]) << 8) | u16::from(asc[1]);
    let index = (bits >> 7) & 0x0f;
    const RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    RATES.get(index as usize).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video_key() -> Vec<u8> {
        vec![0x17, 0x01, 0, 0, 0, 0x65]
    }

    #[test]
    fn a_long_gop_and_bad_audio_are_warnings_only() {
        let mut watch = PlatformWatch::new();
        assert!(!watch.observe(MediaKind::Video, 0, &video_key()));
        assert!(!watch.observe(MediaKind::Video, 2_000, &video_key()));
        assert!(watch.messages().is_empty());
        assert!(watch.observe(MediaKind::Video, 7_000, &video_key()));
        assert_eq!(
            watch.messages(),
            vec!["keyframe interval is over 4s".to_string()]
        );
        // MP3, 44 kHz, 16-bit, stereo.
        assert!(watch.observe(MediaKind::Audio, 0, &[0x2f, 0x01]));
        assert!(watch.messages().iter().any(|m| m == "audio is not AAC"));
        let mut aac = PlatformWatch::new();
        // AAC-LC, 48 kHz, stereo sequence header.
        assert!(!aac.observe(MediaKind::Audio, 0, &[0xaf, 0x00, 0x11, 0x90]));
        assert!(aac.messages().is_empty());
        // AAC-LC, 22.05 kHz.
        assert!(aac.observe(MediaKind::Audio, 0, &[0xaf, 0x00, 0x13, 0x90]));
        assert_eq!(
            aac.messages(),
            vec!["audio sample rate is not 44.1 or 48 kHz".to_string()]
        );
    }
}
