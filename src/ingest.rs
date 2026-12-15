use crate::rtmp;
use crate::session::{Fanout, MediaKind};
use bytes::Bytes;
use kodecs_rtmp::handshake::PeerType;
use kodecs_rtmp::sessions::{
    ServerSession, ServerSessionAny, ServerSessionConfig, ServerSessionEvent, ServerSessionResult,
};
use kodecs_rtmp::time::RtmpTimestamp;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

struct Gate(Arc<AtomicBool>);

impl Drop for Gate {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct Conn {
    sock: TcpStream,
    started: Instant,
    session: Option<ServerSessionAny>,
    gate: Arc<AtomicBool>,
    held: Option<Gate>,
    joins: mpsc::Sender<Weak<Fanout>>,
    fanout: Option<Arc<Fanout>>,
}

pub async fn serve(listen: SocketAddr, joins: mpsc::Sender<Weak<Fanout>>) -> Result<(), String> {
    let listener = TcpListener::bind(listen)
        .await
        .map_err(|e| format!("bind {listen}: {e}"))?;
    let local = listener.local_addr().map_err(|e| e.to_string())?;
    println!("listening {local}");
    let gate = Arc::new(AtomicBool::new(false));
    loop {
        let (sock, _) = listener
            .accept()
            .await
            .map_err(|e| format!("accept: {e}"))?;
        let gate = Arc::clone(&gate);
        let joins = joins.clone();
        tokio::spawn(async move {
            if let Err(err) = connection(sock, gate, joins).await {
                eprintln!("streambot: ingest connection closed: {err}");
            }
        });
    }
}

async fn connection(
    sock: TcpStream,
    gate: Arc<AtomicBool>,
    joins: mpsc::Sender<Weak<Fanout>>,
) -> Result<(), String> {
    let mut sock = sock;
    let remaining = rtmp::handshake(&mut sock, PeerType::Server).await?;
    let (session, initial) =
        ServerSession::new(ServerSessionConfig::new()).map_err(|e| e.to_string())?;
    let mut conn = Conn {
        sock,
        started: Instant::now(),
        session: Some(ServerSessionAny::Started(session)),
        gate,
        held: None,
        joins,
        fanout: None,
    };
    conn.write_results(initial).await?;
    if !remaining.is_empty() {
        conn.pump(&remaining).await?;
    }
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        if matches!(conn.session, Some(ServerSessionAny::Completed(_))) {
            break;
        }
        let n = conn
            .sock
            .read(&mut buf)
            .await
            .map_err(|e| format!("ingest read: {e}"))?;
        if n == 0 {
            break;
        }
        conn.pump(&buf[..n]).await?;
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
                ServerSessionEvent::ConnectionRequested { app_name, .. },
            ) => {
                eprintln!("streambot: ingest connect app={app_name}");
                let (session, results) =
                    session.accept_connect(elapsed).map_err(|e| e.to_string())?;
                self.write_results(results).await?;
                ServerSessionAny::Connected(session)
            }
            (
                ServerSessionAny::PublishRequested(session),
                ServerSessionEvent::PublishStreamRequested { .. },
            ) => {
                if self.fanout.is_some()
                    || self
                        .gate
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_err()
                {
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
                    self.held = Some(Gate(Arc::clone(&self.gate)));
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

    fn push(&self, kind: MediaKind, timestamp: RtmpTimestamp, payload: Bytes) {
        let Some(fanout) = &self.fanout else {
            return;
        };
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
