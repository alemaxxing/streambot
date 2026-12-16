use super::pump::Pace;
use super::{Meter, PublishError};
use crate::model::{redact_stream_url, Destination};
use crate::rtmp;
use crate::session::{Fanout, MediaPacket};
use crate::timeouts::{IO, WRITE};
use std::sync::Weak;
use std::time::Instant;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

pub(super) async fn dial(dest: &Destination) -> Result<TcpStream, PublishError> {
    let target = redact_stream_url(dest.url());
    let addr = dest.resolve().await?;
    let tcp = tokio::time::timeout(IO, TcpStream::connect(addr))
        .await
        .map_err(|_| PublishError::Silent)?
        .map_err(|err| PublishError::from_io(&err, format!("connect to {target}: {err}")))?;
    let _ = tcp.set_nodelay(true);
    Ok(tcp)
}

pub(super) async fn open_session<S>(
    sock: &mut S,
    dest: &Destination,
    meter: Option<&Meter>,
) -> Result<(rtmp::Outbound, Instant), PublishError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let remaining = rtmp::client_handshake(sock)
        .await
        .map_err(PublishError::from_handshake)?;
    let started = Instant::now();
    let mut session = rtmp::Outbound::new(dest.url().to_string());
    if !remaining.is_empty() {
        apply_input(sock, &mut session, started, &remaining, meter).await?;
    }
    open_publish(sock, &mut session, started, dest, meter).await?;
    Ok((session, started))
}

pub(super) async fn send_prelude<W>(
    sock: &mut W,
    session: &mut rtmp::Outbound,
    weak: &Weak<Fanout>,
    meter: Option<&Meter>,
    pace: &Pace,
) -> Result<(), PublishError>
where
    W: AsyncWrite + Unpin,
{
    let bytes = prelude_bytes(weak, pace, session)?;
    write_all(sock, &bytes, meter).await
}

pub(super) fn prelude_bytes(
    weak: &Weak<Fanout>,
    pace: &Pace,
    session: &mut rtmp::Outbound,
) -> Result<Vec<u8>, PublishError> {
    let fanout = weak.upgrade().ok_or("publish ended")?;
    let prelude = fanout.headers.lock().expect("headers").prelude();
    drop(fanout);
    let mut bytes = Vec::new();
    for packet in prelude {
        let packet = pace.stamp(packet);
        bytes.extend(encode_media(session, &packet)?);
    }
    Ok(bytes)
}

async fn open_publish<S>(
    sock: &mut S,
    session: &mut rtmp::Outbound,
    started: Instant,
    dest: &Destination,
    meter: Option<&Meter>,
) -> Result<(), PublishError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut connect_sent = false;
    let mut publish_sent = false;
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        if session.is_publishing() {
            return Ok(());
        }
        if session.is_disconnected() && !connect_sent {
            let bytes = session
                .connect(dest.app(), started.elapsed())
                .map_err(|err| PublishError::Other(err.to_string()))?;
            write_all(sock, &bytes, meter).await?;
            connect_sent = true;
            continue;
        }
        if session.is_connected() && !publish_sent {
            let key = dest.key().expose().to_string();
            let bytes = session
                .publish(&key, started.elapsed())
                .map_err(|err| PublishError::Other(err.to_string()))?;
            write_all(sock, &bytes, meter).await?;
            publish_sent = true;
            continue;
        }
        let read = tokio::time::timeout(IO, sock.read(&mut buf))
            .await
            .map_err(|_| PublishError::Silent)?;
        let n =
            read.map_err(|err| PublishError::from_io(&err, format!("destination read: {err}")))?;
        if n == 0 {
            return Err(PublishError::Stopped);
        }
        apply_input(sock, session, started, &buf[..n], meter).await?;
    }
}

pub(super) async fn apply_input<W>(
    sock: &mut W,
    session: &mut rtmp::Outbound,
    started: Instant,
    bytes: &[u8],
    meter: Option<&Meter>,
) -> Result<(), PublishError>
where
    W: AsyncWrite + Unpin,
{
    let feeds = session
        .feed(bytes, started.elapsed())
        .map_err(|err| PublishError::Other(err.to_string()))?;
    for feed in feeds {
        match feed {
            rtmp::Feed::Bytes(bytes) => write_all(sock, &bytes, meter).await?,
            rtmp::Feed::ConnectRejected => return Err(PublishError::ConnectRejected),
            rtmp::Feed::PublishRejected => return Err(PublishError::Rejected),
        }
    }
    Ok(())
}

pub(super) fn encode_media(
    session: &mut rtmp::Outbound,
    packet: &MediaPacket,
) -> Result<Vec<u8>, PublishError> {
    session
        .encode(packet)
        .map_err(|err| PublishError::Other(err.to_string()))
}

pub(super) async fn write_media<W>(
    sock: &mut W,
    session: &mut rtmp::Outbound,
    packet: &MediaPacket,
    meter: Option<&Meter>,
) -> Result<(), PublishError>
where
    W: AsyncWrite + Unpin,
{
    let bytes = encode_media(session, packet)?;
    write_all(sock, &bytes, meter).await
}

pub(super) async fn write_all<W>(
    sock: &mut W,
    bytes: &[u8],
    meter: Option<&Meter>,
) -> Result<(), PublishError>
where
    W: AsyncWrite + Unpin,
{
    tokio::time::timeout(WRITE, sock.write_all(bytes))
        .await
        .map_err(|_| PublishError::WriteTimeout)?
        .map_err(|err| PublishError::from_io(&err, format!("destination write: {err}")))?;
    if let Some(meter) = meter {
        if !bytes.is_empty() {
            meter
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .add(bytes.len() as u64);
        }
    }
    Ok(())
}
