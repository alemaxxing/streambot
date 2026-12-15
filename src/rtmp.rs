use kodecs_rtmp::handshake::Initial;
use kodecs_rtmp::handshake::{Handshake, HandshakeInProgress, HandshakeStep, PeerType};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

enum Phase {
    Server(Handshake<Initial>),
    Going(HandshakeInProgress),
}

/// Complete an RTMP handshake. Bytes after the handshake belong to the chunk stream.
pub async fn handshake(sock: &mut TcpStream, peer: PeerType) -> Result<Vec<u8>, String> {
    let _ = sock.set_nodelay(true);
    let mut phase = match peer {
        PeerType::Server => Phase::Server(Handshake::new(PeerType::Server)),
        PeerType::Client => {
            let (handshake, first) = Handshake::new(PeerType::Client).generate_outbound_p0_and_p1();
            sock.write_all(&first)
                .await
                .map_err(|e| format!("handshake write: {e}"))?;
            Phase::Going(HandshakeInProgress::WaitingForP0(handshake))
        }
    };
    let mut buf = [0u8; 4096];
    loop {
        let n = sock
            .read(&mut buf)
            .await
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
                    sock.write_all(&response_bytes)
                        .await
                        .map_err(|e| format!("handshake write: {e}"))?;
                }
                phase = Phase::Going(handshake);
            }
            HandshakeStep::Completed {
                response_bytes,
                remaining_bytes,
            } => {
                if !response_bytes.is_empty() {
                    sock.write_all(&response_bytes)
                        .await
                        .map_err(|e| format!("handshake write: {e}"))?;
                }
                return Ok(remaining_bytes);
            }
        }
    }
}
