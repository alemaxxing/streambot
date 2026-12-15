use crate::model::{ConnectionState, Destination};
use crate::rtmp;
use crate::session::{is_video_keyframe, Fanout, MediaKind, MediaPacket};
use kodecs_rtmp::handshake::PeerType;
use kodecs_rtmp::sessions::{
    ClientSession, ClientSessionAny, ClientSessionConfig, ClientSessionEvent, ClientSessionResult,
    PublishMode,
};
use kodecs_rtmp::time::RtmpTimestamp;
use std::sync::Arc;
use std::sync::Weak;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio::sync::{mpsc, Mutex};

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// 1s, 2s, 4s, then 8s. `attempt` starts at 1.
pub(crate) fn backoff_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(3);
    Duration::from_secs(1u64 << shift)
}

pub async fn run(destinations: Vec<Destination>, mut joins: mpsc::Receiver<Weak<Fanout>>) {
    while let Some(weak) = joins.recv().await {
        let Some(fanout) = weak.upgrade() else {
            continue;
        };
        let mut tasks = Vec::with_capacity(destinations.len());
        for dest in destinations.clone() {
            let packets = fanout.subscribe();
            let weak = Weak::clone(&weak);
            tasks.push(tokio::spawn(
                async move { drive(dest, weak, packets).await },
            ));
        }
        drop(fanout);
        for task in tasks {
            if let Err(err) = task.await {
                eprintln!("streambot: destination task stopped: {err}");
            }
        }
    }
}

async fn drive(
    dest: Destination,
    weak: Weak<Fanout>,
    mut packets: broadcast::Receiver<MediaPacket>,
) {
    let mut state = ConnectionState::Connecting;
    if !dest.enabled {
        state = state.disable();
        log_state(&dest, &state);
        return;
    }
    let mut attempt = 0u32;
    loop {
        if weak.upgrade().is_none() {
            break;
        }
        state = match state.begin() {
            Ok(next) => next,
            Err(current) => {
                log_state(&dest, &current);
                break;
            }
        };
        log_state(&dest, &state);
        match forward(&dest, &weak, &mut packets, &mut state).await {
            Ok(()) => {
                state = match state.publish_ended() {
                    Ok(next) => next,
                    Err(current) => current,
                };
                log_state(&dest, &state);
                break;
            }
            Err(error) => {
                if weak.upgrade().is_none() {
                    break;
                }
                if matches!(state, ConnectionState::Live { .. }) {
                    attempt = 0;
                }
                attempt = attempt.saturating_add(1);
                state = match state.fail(attempt, error) {
                    Ok(next) => next,
                    Err(current) => current,
                };
                log_state(&dest, &state);
                tokio::time::sleep(backoff_delay(attempt)).await;
            }
        }
    }
}

fn log_state(dest: &Destination, state: &ConnectionState) {
    eprintln!("streambot: destination {} {state}", dest.name);
}

async fn forward(
    dest: &Destination,
    weak: &Weak<Fanout>,
    packets: &mut broadcast::Receiver<MediaPacket>,
    state: &mut ConnectionState,
) -> Result<(), String> {
    if weak.upgrade().is_none() {
        return Ok(());
    }
    let addr = dest.resolve().await?;
    let mut sock = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(addr))
        .await
        .map_err(|_| format!("connect to {} timed out", dest.url))?
        .map_err(|e| format!("connect to {}: {e}", dest.url))?;
    let remaining = rtmp::handshake(&mut sock, PeerType::Client).await?;
    let started = Instant::now();
    let mut config = ClientSessionConfig::new();
    config.tc_url = Some(dest.url.clone());
    let mut session = ClientSessionAny::Disconnected(ClientSession::new(config));
    if !remaining.is_empty() {
        session = apply_input(&mut sock, session, started, &remaining).await?;
    }
    session = open_publish(&mut sock, session, started, dest).await?;
    *state = state
        .clone()
        .live(0)
        .map_err(|_| "destination was not connecting".to_string())?;
    log_state(dest, state);

    let (mut reader, writer) = sock.into_split();
    let writer = Arc::new(Mutex::new(writer));
    let mut buf = vec![0u8; 16 * 1024];
    let mut meter = ByteMeter::default();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let _ = tick.tick().await;
    let mut need_keyframe = true;
    loop {
        tokio::select! {
            biased;
            read = reader.read(&mut buf) => {
                let n = read.map_err(|e| format!("destination read: {e}"))?;
                if n == 0 {
                    return Err("destination closed".into());
                }
                let mut writer = writer.lock().await;
                session = apply_input(&mut *writer, session, started, &buf[..n]).await?;
                if !matches!(session, ClientSessionAny::Publishing(_)) {
                    return Err("destination ended the publish".into());
                }
            }
            incoming = packets.recv() => {
                match incoming {
                    Ok(packet) => {
                        if need_keyframe && !starts_at_keyframe(&packet) {
                            continue;
                        }
                        let mut writer = writer.lock().await;
                        if need_keyframe {
                            send_prelude(&mut *writer, &mut session, weak).await?;
                            need_keyframe = false;
                        }
                        meter.add(packet.payload.len() as u64);
                        write_media(&mut *writer, &mut session, &packet).await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if !need_keyframe {
                            eprintln!(
                                "streambot: destination {} dropping to the next keyframe",
                                dest.name
                            );
                        }
                        need_keyframe = true;
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
            _ = tick.tick() => {
                if let Ok(next) = state.clone().live(meter.take_bits()) {
                    *state = next;
                }
            }
        }
    }
}

fn starts_at_keyframe(packet: &MediaPacket) -> bool {
    packet.kind == MediaKind::Video && is_video_keyframe(&packet.payload)
}

async fn send_prelude<W>(
    sock: &mut W,
    session: &mut ClientSessionAny,
    weak: &Weak<Fanout>,
) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    let fanout = weak.upgrade().ok_or("publish ended")?;
    let prelude = fanout.headers.lock().expect("headers").prelude();
    drop(fanout);
    for packet in prelude {
        write_media(sock, session, &packet).await?;
    }
    Ok(())
}

async fn open_publish(
    sock: &mut TcpStream,
    mut session: ClientSessionAny,
    started: Instant,
    dest: &Destination,
) -> Result<ClientSessionAny, String> {
    let mut connect_sent = false;
    let mut publish_sent = false;
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        if matches!(session, ClientSessionAny::Publishing(_)) {
            return Ok(session);
        }
        if matches!(session, ClientSessionAny::Disconnected(_)) && !connect_sent {
            let bytes = send_connect(&mut session, dest.app(), started.elapsed())?;
            write_all(sock, &bytes).await?;
            connect_sent = true;
            continue;
        }
        if matches!(session, ClientSessionAny::Connected(_)) && !publish_sent {
            let key = dest.key.expose().to_string();
            let bytes = command_publish(&mut session, &key, started.elapsed())?;
            write_all(sock, &bytes).await?;
            publish_sent = true;
            continue;
        }
        let read = tokio::time::timeout(Duration::from_secs(10), sock.read(&mut buf))
            .await
            .map_err(|_| "timed out waiting for the destination".to_string())?;
        let n = read.map_err(|e| format!("destination read: {e}"))?;
        if n == 0 {
            return Err("destination closed before publish".into());
        }
        session = apply_input(sock, session, started, &buf[..n]).await?;
    }
}

fn send_connect(
    session: &mut ClientSessionAny,
    app: &str,
    elapsed: std::time::Duration,
) -> Result<Vec<u8>, String> {
    let ClientSessionAny::Disconnected(inner) = session else {
        return Err("client session is not disconnected".into());
    };
    outbound(
        inner
            .request_connection(app.to_string(), elapsed)
            .map_err(|e| e.to_string())?,
    )
}

fn command_publish(
    session: &mut ClientSessionAny,
    key: &str,
    elapsed: std::time::Duration,
) -> Result<Vec<u8>, String> {
    let ClientSessionAny::Connected(inner) = session else {
        return Err("client session is not connected".into());
    };
    outbound(
        inner
            .request_publishing(key.to_string(), PublishMode::Live, elapsed)
            .map_err(|e| e.to_string())?,
    )
}

fn outbound(result: ClientSessionResult) -> Result<Vec<u8>, String> {
    match result {
        ClientSessionResult::OutboundResponse(packet) => Ok(packet.bytes),
        _ => Ok(Vec::new()),
    }
}

async fn apply_input<W>(
    sock: &mut W,
    session: ClientSessionAny,
    started: Instant,
    bytes: &[u8],
) -> Result<ClientSessionAny, String>
where
    W: AsyncWrite + Unpin,
{
    let (session, results) = session
        .handle_input(bytes, started.elapsed())
        .map_err(|e| e.to_string())?;
    for result in results {
        match result {
            ClientSessionResult::OutboundResponse(packet) => {
                write_all(sock, &packet.bytes).await?;
            }
            ClientSessionResult::RaisedEvent(ClientSessionEvent::ConnectionRequestRejected {
                code,
                ..
            }) => return Err(format!("connect rejected ({code})")),
            ClientSessionResult::RaisedEvent(ClientSessionEvent::PublishRequestRejected {
                code,
                ..
            }) => return Err(format!("publish rejected ({code})")),
            ClientSessionResult::RaisedEvent(_)
            | ClientSessionResult::UnhandleableMessageReceived(_) => {}
        }
    }
    Ok(session)
}

async fn write_media<W>(
    sock: &mut W,
    session: &mut ClientSessionAny,
    packet: &MediaPacket,
) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    let ClientSessionAny::Publishing(inner) = session else {
        return Err("client session is not publishing".into());
    };
    let timestamp = RtmpTimestamp::new(packet.timestamp);
    let result = match packet.kind {
        MediaKind::Video => inner.publish_video_data(packet.payload.clone(), timestamp, false),
        MediaKind::Audio => inner.publish_audio_data(packet.payload.clone(), timestamp, false),
        MediaKind::Script => inner.publish_data(packet.payload.clone(), timestamp),
    }
    .map_err(|e| e.to_string())?;
    let bytes = outbound(result)?;
    write_all(sock, &bytes).await
}

async fn write_all<W>(sock: &mut W, bytes: &[u8]) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    tokio::time::timeout(WRITE_TIMEOUT, sock.write_all(bytes))
        .await
        .map_err(|_| "destination write timed out".to_string())?
        .map_err(|e| format!("destination write: {e}"))
}

#[derive(Default)]
struct ByteMeter {
    bytes: u64,
}

impl ByteMeter {
    fn add(&mut self, n: u64) {
        self.bytes = self.bytes.saturating_add(n);
    }

    fn take_bits(&mut self) -> u64 {
        let bits = self.bytes.saturating_mul(8);
        self.bytes = 0;
        bits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_caps_at_eight_seconds() {
        assert_eq!(backoff_delay(1), Duration::from_secs(1));
        assert_eq!(backoff_delay(2), Duration::from_secs(2));
        assert_eq!(backoff_delay(3), Duration::from_secs(4));
        assert_eq!(backoff_delay(4), Duration::from_secs(8));
        assert_eq!(backoff_delay(5), Duration::from_secs(8));
        assert_eq!(backoff_delay(30), Duration::from_secs(8));
    }
}
