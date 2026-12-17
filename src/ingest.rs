use crate::model::Secret;
use crate::rtmp;
use crate::session::{is_unsupported_video, is_video_keyframe, Fanout, MediaKind};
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

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("accept: {0}")]
    Accept(std::io::Error),
    #[error("ingest read: {0}")]
    Read(std::io::Error),
    #[error("ingest write: {0}")]
    Write(std::io::Error),
    #[error("ingest idle: no media")]
    IdleMedia,
    #[error("ingest idle: publish did not start")]
    IdlePublish,
    #[error("ingest session ended")]
    Ended,
    #[error("{0}")]
    Session(String),
}

impl From<String> for Error {
    fn from(value: String) -> Self {
        Self::Session(value)
    }
}

impl From<&str> for Error {
    fn from(value: &str) -> Self {
        Self::Session(value.to_string())
    }
}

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

pub(crate) async fn serve(
    listener: TcpListener,
    joins: mpsc::Sender<Weak<Fanout>>,
    board: Arc<Board>,
    slot: Arc<SourceSlot>,
    ingest_key: Option<Secret>,
) -> Result<(), Error> {
    let pending = Arc::new(AtomicUsize::new(0));
    let mut conns = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            biased;
            accepted = listener.accept() => {
                let (sock, _) = accepted.map_err(Error::Accept)?;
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
                conns.spawn(async move {
                    if let Err(err) =
                        connection(sock, slot, joins, board, ingest_key, &mut hold).await
                    {
                        eprintln!("streambot: ingest connection closed: {err}");
                    }
                });
            }
            Some(joined) = conns.join_next(), if !conns.is_empty() => {
                if let Err(err) = joined {
                    if err.is_panic() {
                        eprintln!("streambot: ingest connection task panicked");
                    }
                }
            }
        }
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
) -> Result<(), Error> {
    let mut sock = sock;
    let _ = sock.set_nodelay(true);
    let remaining = rtmp::handshake(&mut sock, PeerType::Server)
        .await
        .map_err(|err| err.to_string())?;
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
            Ok(Err(err)) => return Err(Error::Read(err)),
            Err(_) => {
                return Err(if conn.fanout.is_some() {
                    Error::IdleMedia
                } else {
                    Error::IdlePublish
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
    async fn pump(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let elapsed = self.started.elapsed();
        let session = self.session.take().ok_or(Error::Ended)?;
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
                        .map_err(Error::Write)?;
                }
                ServerSessionResult::RaisedEvent(event) => self.on_event(event).await?,
                ServerSessionResult::UnhandleableMessageReceived(_) => {}
            }
        }
        Ok(())
    }

    async fn on_event(&mut self, event: ServerSessionEvent) -> Result<(), Error> {
        let elapsed = self.started.elapsed();
        let session = self.session.take().ok_or(Error::Ended)?;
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
                    .is_some_and(|key| !key.matches(&stream_key))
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
                        let fanout = Fanout::new();
                        if crate::session::enqueue_publish(&self.joins, &fanout).is_err() {
                            drop(claim);
                            eprintln!("streambot: relay is not receiving publishes");
                            let (session, results) = session
                                .reject_publish(
                                    "NetStream.Publish.Failed",
                                    "relay is not receiving publishes",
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
                            self.fanout = Some(fanout);
                            eprintln!("streambot: ingest publish started");
                            ServerSessionAny::Publishing(session)
                        }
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
        if self.fanout.is_none() {
            return;
        }
        let unsupported = kind == MediaKind::Video && is_unsupported_video(&payload);
        if self.watch.observe(kind, timestamp.value, &payload) {
            self.board.set_ingest_warnings(self.watch.messages());
            if unsupported {
                eprintln!("streambot: {NOT_AVC}");
            }
        }
        if unsupported {
            // Destinations only start on an AVC keyframe. Leaving this fan-out
            // up makes them report a keyframe-interval error. Drop it. The
            // claim stays, so the warning remains while this publisher is up.
            self.fanout = None;
            return;
        }
        let Some(fanout) = &self.fanout else {
            return;
        };
        if kind == MediaKind::Video {
            self.board.note_video(timestamp.value, &payload);
        }
        fanout.push(crate::session::MediaPacket {
            kind,
            timestamp: timestamp.value,
            payload,
        });
    }

    async fn write_results(&mut self, results: Vec<ServerSessionResult>) -> Result<(), Error> {
        for result in results {
            if let ServerSessionResult::OutboundResponse(packet) = result {
                self.sock
                    .write_all(&packet.bytes)
                    .await
                    .map_err(Error::Write)?;
            }
        }
        Ok(())
    }
}

/// Shown on the dashboard and in the log when the publish is not H.264/AVC.
const NOT_AVC: &str = "v1 only supports H.264/AVC. Set the encoder to H.264/AVC";

/// Platform rules for an RTMP passthrough. Warn only; AVC bytes are not rewritten.
struct PlatformWatch {
    last_key: Option<u32>,
    long_gop: bool,
    not_aac: bool,
    bad_rate: bool,
    not_avc: bool,
}

impl PlatformWatch {
    fn new() -> Self {
        Self {
            last_key: None,
            long_gop: false,
            not_aac: false,
            bad_rate: false,
            not_avc: false,
        }
    }

    fn observe(&mut self, kind: MediaKind, timestamp: u32, payload: &[u8]) -> bool {
        let before = (self.long_gop, self.not_aac, self.bad_rate, self.not_avc);
        match kind {
            MediaKind::Video => self.note_video(timestamp, payload),
            MediaKind::Audio => self.note_audio(payload),
            MediaKind::Script => {}
        }
        before != (self.long_gop, self.not_aac, self.bad_rate, self.not_avc)
    }

    fn note_video(&mut self, timestamp: u32, payload: &[u8]) {
        if is_unsupported_video(payload) {
            self.not_avc = true;
            return;
        }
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
        if self.not_avc {
            out.push(NOT_AVC.into());
        }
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

    fn enhanced(header: u8, fourcc: &[u8; 4]) -> Vec<u8> {
        let mut tag = vec![header];
        tag.extend_from_slice(fourcc);
        tag
    }

    #[test]
    fn enhanced_rtmp_hevc_and_av1_ask_for_h264_and_skip_the_gop_warning() {
        let mut watch = PlatformWatch::new();
        let hevc_seq = enhanced(0x90, b"hvc1");
        assert!(watch.observe(MediaKind::Video, 0, &hevc_seq));
        assert_eq!(watch.messages(), vec![NOT_AVC.to_string()]);
        // A later enhanced keyframe is not an AVC keyframe, so it must not
        // turn into "keyframe interval is over 4s".
        let hevc_key = enhanced(0x91, b"hvc1");
        assert!(!watch.observe(MediaKind::Video, 8_000, &hevc_key));
        assert_eq!(watch.messages(), vec![NOT_AVC.to_string()]);
        assert!(!watch.messages().iter().any(|m| m.contains("keyframe")));

        let mut av1 = PlatformWatch::new();
        assert!(av1.observe(MediaKind::Video, 0, &enhanced(0x91, b"av01")));
        assert_eq!(av1.messages(), vec![NOT_AVC.to_string()]);
        assert!(!av1.observe(MediaKind::Video, 5_000, &enhanced(0xA1, b"av01")));

        let mut avc = PlatformWatch::new();
        assert!(!avc.observe(MediaKind::Video, 0, &video_key()));
        assert!(avc.messages().is_empty());
    }

    #[tokio::test]
    async fn a_full_publish_channel_rejects_the_publish() {
        let (tx, rx) = mpsc::channel(1);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = Arc::new(crate::status::RelaySwitch::new());
        let board = Arc::new(Board::new(relay));
        let slot = SourceSlot::new();
        let watch = Arc::clone(&slot);
        let serve_task = tokio::spawn(async move {
            let _ = serve(listener, tx, board, slot, None).await;
        });
        client_publish(addr)
            .await
            .expect("first publish should be accepted");
        let start = Instant::now();
        while watch.kind().is_some() {
            if start.elapsed() > std::time::Duration::from_secs(2) {
                panic!("first publisher did not release the slot");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let err = client_publish(addr)
            .await
            .expect_err("a full publish channel was accepted");
        let err = err.to_string();
        assert!(
            err.contains("Publish.Failed") || err.contains("not receiving"),
            "{err}"
        );
        drop(rx);
        serve_task.abort();
    }

    async fn client_publish(addr: std::net::SocketAddr) -> Result<(), Error> {
        use kodecs_rtmp::handshake::PeerType;
        use kodecs_rtmp::sessions::{
            ClientSession, ClientSessionAny, ClientSessionConfig, PublishMode,
        };
        let mut sock = TcpStream::connect(addr)
            .await
            .map_err(|err| err.to_string())?;
        let remaining = crate::rtmp::handshake(&mut sock, PeerType::Client)
            .await
            .map_err(|err| err.to_string())?;
        let started = Instant::now();
        let mut config = ClientSessionConfig::new();
        config.tc_url = Some(format!("rtmp://{addr}/live"));
        let mut session = ClientSessionAny::Disconnected(ClientSession::new(config));
        if !remaining.is_empty() {
            session = client_feed(&mut sock, session, started, &remaining).await?;
        }
        let mut connect_sent = false;
        let mut publish_sent = false;
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            if matches!(session, ClientSessionAny::Publishing(_)) {
                return Ok(());
            }
            if matches!(session, ClientSessionAny::Disconnected(_)) && !connect_sent {
                let ClientSessionAny::Disconnected(inner) = &mut session else {
                    return Err("client session is not disconnected".into());
                };
                let result = inner
                    .request_connection("live".into(), started.elapsed())
                    .map_err(|err| err.to_string())?;
                client_write(&mut sock, result).await?;
                connect_sent = true;
                continue;
            }
            if matches!(session, ClientSessionAny::Connected(_)) && !publish_sent {
                let ClientSessionAny::Connected(inner) = &mut session else {
                    return Err("client session is not connected".into());
                };
                let result = inner
                    .request_publishing("cam".into(), PublishMode::Live, started.elapsed())
                    .map_err(|err| err.to_string())?;
                client_write(&mut sock, result).await?;
                publish_sent = true;
                continue;
            }
            let n = tokio::time::timeout(std::time::Duration::from_secs(5), sock.read(&mut buf))
                .await
                .map_err(|_| "timed out waiting for ingest".to_string())?
                .map_err(|err| err.to_string())?;
            if n == 0 {
                return Err("ingest closed before publish".into());
            }
            session = client_feed(&mut sock, session, started, &buf[..n]).await?;
        }
    }

    async fn client_write(
        sock: &mut TcpStream,
        result: kodecs_rtmp::sessions::ClientSessionResult,
    ) -> Result<(), Error> {
        use kodecs_rtmp::sessions::ClientSessionResult;
        if let ClientSessionResult::OutboundResponse(packet) = result {
            sock.write_all(&packet.bytes)
                .await
                .map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    async fn client_feed(
        sock: &mut TcpStream,
        session: kodecs_rtmp::sessions::ClientSessionAny,
        started: Instant,
        bytes: &[u8],
    ) -> Result<kodecs_rtmp::sessions::ClientSessionAny, String> {
        use kodecs_rtmp::sessions::{ClientSessionEvent, ClientSessionResult};
        let (session, results) = session
            .handle_input(bytes, started.elapsed())
            .map_err(|err| err.to_string())?;
        for result in results {
            match result {
                ClientSessionResult::OutboundResponse(packet) => {
                    sock.write_all(&packet.bytes)
                        .await
                        .map_err(|err| err.to_string())?;
                }
                ClientSessionResult::RaisedEvent(ClientSessionEvent::PublishRequestRejected {
                    code,
                    ..
                }) => return Err(format!("publish rejected ({code})")),
                ClientSessionResult::RaisedEvent(
                    ClientSessionEvent::ConnectionRequestRejected { code, .. },
                ) => return Err(format!("connect rejected ({code})")),
                _ => {}
            }
        }
        Ok(session)
    }
}
