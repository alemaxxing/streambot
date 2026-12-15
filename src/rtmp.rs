use kodecs_rtmp::handshake::Initial;
use kodecs_rtmp::handshake::{Handshake, HandshakeInProgress, HandshakeStep, PeerType};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const IO_TIMEOUT: Duration = Duration::from_secs(10);

enum Phase {
    Server(Handshake<Initial>),
    Going(HandshakeInProgress),
}

/// Complete an RTMP handshake. Bytes after the handshake belong to the chunk stream.
pub async fn handshake<S>(sock: &mut S, peer: PeerType) -> Result<Vec<u8>, String>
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
        let n = tokio::time::timeout(IO_TIMEOUT, sock.read(&mut buf))
            .await
            .map_err(|_| "handshake timed out".to_string())?
            .map_err(|e| format!("handshake read: {e}"))?;
        if n == 0 {
            return Err("peer closed during handshake".into());
        }
        let step = match phase {
            Phase::Server(handshake) => handshake
                .process_bytes(&buf[..n])
                .map_err(|e| format!("handshake: {e}"))?,
            Phase::Going(handshake) => handshake
                .process_bytes(&buf[..n])
                .map_err(|e| format!("handshake: {e}"))?,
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

async fn write_all<S>(sock: &mut S, bytes: &[u8]) -> Result<(), String>
where
    S: AsyncWrite + Unpin,
{
    tokio::time::timeout(IO_TIMEOUT, sock.write_all(bytes))
        .await
        .map_err(|_| "handshake timed out".to_string())?
        .map_err(|e| format!("handshake write: {e}"))
}
