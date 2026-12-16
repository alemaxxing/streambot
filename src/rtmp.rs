use crate::timeouts::IO;
use kodecs_rtmp::handshake::Initial;
use kodecs_rtmp::handshake::{Handshake, HandshakeInProgress, HandshakeStep, PeerType};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

enum Phase {
    Server(Handshake<Initial>),
    Going(HandshakeInProgress),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HandshakeError {
    #[error("handshake timed out")]
    Timeout,
    #[error("peer closed during handshake")]
    PeerClosed,
    #[error("handshake read: {0}")]
    Read(std::io::Error),
    #[error("handshake write: {0}")]
    Write(std::io::Error),
    #[error("handshake: {0}")]
    Protocol(String),
}

pub(crate) async fn client_handshake<S>(sock: &mut S) -> Result<Vec<u8>, HandshakeError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    handshake(sock, PeerType::Client).await
}

/// Complete an RTMP handshake. Bytes after the handshake belong to the chunk stream.
pub(crate) async fn handshake<S>(sock: &mut S, peer: PeerType) -> Result<Vec<u8>, HandshakeError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut phase = match peer {
        PeerType::Server => Phase::Server(Handshake::new(PeerType::Server)),
        PeerType::Client => {
            let (handshake, first) = Handshake::new(PeerType::Client).generate_outbound_p0_and_p1();
            write_all(sock, &first).await?;
            Phase::Going(HandshakeInProgress::WaitingForP0(handshake))
        }
    };
    let mut buf = [0u8; 4096];
    loop {
        let n = tokio::time::timeout(IO, sock.read(&mut buf))
            .await
            .map_err(|_| HandshakeError::Timeout)?
            .map_err(HandshakeError::Read)?;
        if n == 0 {
            return Err(HandshakeError::PeerClosed);
        }
        let step = match phase {
            Phase::Server(handshake) => handshake
                .process_bytes(&buf[..n])
                .map_err(|e| HandshakeError::Protocol(e.to_string()))?,
            Phase::Going(handshake) => handshake
                .process_bytes(&buf[..n])
                .map_err(|e| HandshakeError::Protocol(e.to_string()))?,
        };
        match step {
            HandshakeStep::InProgress {
                handshake,
                response_bytes,
            } => {
                if !response_bytes.is_empty() {
                    write_all(sock, &response_bytes).await?;
                }
                phase = Phase::Going(handshake);
            }
            HandshakeStep::Completed {
                response_bytes,
                remaining_bytes,
            } => {
                if !response_bytes.is_empty() {
                    write_all(sock, &response_bytes).await?;
                }
                return Ok(remaining_bytes);
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionError {
    #[error("client session is not disconnected")]
    NotDisconnected,
    #[error("client session is not connected")]
    NotConnected,
    #[error("client session is not publishing")]
    NotPublishing,
    #[error("{0}")]
    Protocol(String),
}

pub(crate) enum Feed {
    Bytes(Vec<u8>),
    ConnectRejected,
    PublishRejected,
}

/// Outbound RTMP publish session. Relay code talks to this, not to kodecs.
pub(crate) struct Outbound {
    session: kodecs_rtmp::sessions::ClientSessionAny,
}

impl Outbound {
    pub(crate) fn new(tc_url: String) -> Self {
        use kodecs_rtmp::sessions::{ClientSession, ClientSessionAny, ClientSessionConfig};
        let mut config = ClientSessionConfig::new();
        config.tc_url = Some(tc_url);
        Self {
            session: ClientSessionAny::Disconnected(ClientSession::new(config)),
        }
    }

    pub(crate) fn is_publishing(&self) -> bool {
        matches!(
            self.session,
            kodecs_rtmp::sessions::ClientSessionAny::Publishing(_)
        )
    }

    pub(crate) fn is_disconnected(&self) -> bool {
        matches!(
            self.session,
            kodecs_rtmp::sessions::ClientSessionAny::Disconnected(_)
        )
    }

    pub(crate) fn is_connected(&self) -> bool {
        matches!(
            self.session,
            kodecs_rtmp::sessions::ClientSessionAny::Connected(_)
        )
    }

    pub(crate) fn connect(
        &mut self,
        app: &str,
        elapsed: std::time::Duration,
    ) -> Result<Vec<u8>, SessionError> {
        use kodecs_rtmp::sessions::ClientSessionAny;
        let ClientSessionAny::Disconnected(inner) = &mut self.session else {
            return Err(SessionError::NotDisconnected);
        };
        bytes_of(
            inner
                .request_connection(app.to_string(), elapsed)
                .map_err(|err| SessionError::Protocol(err.to_string()))?,
        )
    }

    pub(crate) fn publish(
        &mut self,
        key: &str,
        elapsed: std::time::Duration,
    ) -> Result<Vec<u8>, SessionError> {
        use kodecs_rtmp::sessions::{ClientSessionAny, PublishMode};
        let ClientSessionAny::Connected(inner) = &mut self.session else {
            return Err(SessionError::NotConnected);
        };
        bytes_of(
            inner
                .request_publishing(key.to_string(), PublishMode::Live, elapsed)
                .map_err(|err| SessionError::Protocol(err.to_string()))?,
        )
    }

    pub(crate) fn feed(
        &mut self,
        bytes: &[u8],
        elapsed: std::time::Duration,
    ) -> Result<Vec<Feed>, SessionError> {
        use kodecs_rtmp::sessions::{ClientSessionEvent, ClientSessionResult};
        let (session, results) = std::mem::replace(
            &mut self.session,
            kodecs_rtmp::sessions::ClientSessionAny::Disconnected(
                kodecs_rtmp::sessions::ClientSession::new(
                    kodecs_rtmp::sessions::ClientSessionConfig::new(),
                ),
            ),
        )
        .handle_input(bytes, elapsed)
        .map_err(|err| SessionError::Protocol(err.to_string()))?;
        self.session = session;
        let mut out = Vec::new();
        for result in results {
            match result {
                ClientSessionResult::OutboundResponse(packet) => {
                    out.push(Feed::Bytes(packet.bytes))
                }
                ClientSessionResult::RaisedEvent(
                    ClientSessionEvent::ConnectionRequestRejected { .. },
                ) => {
                    out.push(Feed::ConnectRejected);
                }
                ClientSessionResult::RaisedEvent(ClientSessionEvent::PublishRequestRejected {
                    ..
                }) => {
                    out.push(Feed::PublishRejected);
                }
                ClientSessionResult::RaisedEvent(_)
                | ClientSessionResult::UnhandleableMessageReceived(_) => {}
            }
        }
        Ok(out)
    }

    pub(crate) fn encode(
        &mut self,
        packet: &crate::session::MediaPacket,
    ) -> Result<Vec<u8>, SessionError> {
        use kodecs_rtmp::sessions::ClientSessionAny;
        use kodecs_rtmp::time::RtmpTimestamp;
        let ClientSessionAny::Publishing(inner) = &mut self.session else {
            return Err(SessionError::NotPublishing);
        };
        let timestamp = RtmpTimestamp::new(packet.timestamp);
        let result = match packet.kind {
            crate::session::MediaKind::Video => {
                inner.publish_video_data(packet.payload.clone(), timestamp, false)
            }
            crate::session::MediaKind::Audio => {
                inner.publish_audio_data(packet.payload.clone(), timestamp, false)
            }
            crate::session::MediaKind::Script => {
                inner.publish_data(packet.payload.clone(), timestamp)
            }
        }
        .map_err(|err| SessionError::Protocol(err.to_string()))?;
        bytes_of(result)
    }
}

fn bytes_of(result: kodecs_rtmp::sessions::ClientSessionResult) -> Result<Vec<u8>, SessionError> {
    match result {
        kodecs_rtmp::sessions::ClientSessionResult::OutboundResponse(packet) => Ok(packet.bytes),
        _ => Ok(Vec::new()),
    }
}

async fn write_all<S>(sock: &mut S, bytes: &[u8]) -> Result<(), HandshakeError>
where
    S: AsyncWrite + Unpin,
{
    tokio::time::timeout(IO, sock.write_all(bytes))
        .await
        .map_err(|_| HandshakeError::Timeout)?
        .map_err(HandshakeError::Write)
}
