use crate::model::{ConnectionState, Destination};
use crate::rtmp;
use crate::session::{Fanout, MediaKind, MediaPacket};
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

pub async fn run(dest: Destination, mut joins: mpsc::Receiver<Weak<Fanout>>) {
    let mut state = match ConnectionState::Disabled.begin() {
        Ok(connecting) => connecting,
        Err(current) => current,
    };
    if !dest.enabled {
        state = state.disable();
    }
    let mut attempt = 0u32;
    log_state(&dest, &state);
    while let Some(weak) = joins.recv().await {
        if !dest.enabled {
            state = state.disable();
            log_state(&dest, &state);
            continue;
        }
        loop {
            if weak.upgrade().is_none() {
                break;
            }
            state = match state.begin() {
                Ok(next) => next,
                Err(current) => current,
            };
            if !matches!(state, ConnectionState::Connecting) {
                state = ConnectionState::Connecting;
            }
            log_state(&dest, &state);
            match forward(&dest, &weak, &mut state).await {
                Ok(()) => {
                    if let ConnectionState::Live { bitrate } = &state {
                        eprintln!(
                            "streambot: destination {} stopped at {bitrate} bps",
                            dest.name
                        );
                    }
                    state = match state.publish_ended() {
                        Ok(next) => next,
                        Err(current) => current,
                    };
                    attempt = 0;
                    break;
                }
                Err(error) => {
                    if weak.upgrade().is_none() {
                        break;
                    }
                    attempt = attempt.saturating_add(1);
                    state = match state.fail(attempt, error) {
                        Ok(next) => next,
                        Err(current) => current,
                    };
                    log_state(&dest, &state);
                    let shift = attempt.saturating_sub(1).min(3);
                    tokio::time::sleep(Duration::from_secs(1 << shift)).await;
                }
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
    state: &mut ConnectionState,
) -> Result<(), String> {
    let (mut packets, late) = {
        let fanout = weak.upgrade().ok_or("publish ended")?;
        let mut hold = fanout.hold.lock().expect("hold");
        match hold.take() {
            Some(rx) => (rx, false),
            None => (fanout.tx.subscribe(), true),
        }
    };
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

    if late {
        if let Some(fanout) = weak.upgrade() {
            let prelude = fanout.headers.lock().expect("headers").prelude();
            drop(fanout);
            for packet in prelude {
                write_media(&mut sock, &mut session, &packet).await?;
            }
        }
    }

    let (mut reader, writer) = sock.into_split();
    let writer = Arc::new(Mutex::new(writer));
    let mut buf = vec![0u8; 16 * 1024];
    let mut meter = ByteMeter::default();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let _ = tick.tick().await;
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
                        meter.add(packet.payload.len() as u64);
                        let mut writer = writer.lock().await;
                        write_media(&mut *writer, &mut session, &packet).await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if let Some(fanout) = weak.upgrade() {
                            let prelude = fanout.headers.lock().expect("headers").prelude();
                            drop(fanout);
                            let mut writer = writer.lock().await;
                            for packet in prelude {
                                write_media(&mut *writer, &mut session, &packet).await?;
                            }
                        }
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
            sock.write_all(&bytes)
                .await
                .map_err(|e| format!("destination write: {e}"))?;
            connect_sent = true;
            continue;
        }
        if matches!(session, ClientSessionAny::Connected(_)) && !publish_sent {
            let key = dest.key.expose().to_string();
            let bytes = command_publish(&mut session, &key, started.elapsed())?;
            sock.write_all(&bytes)
                .await
                .map_err(|e| format!("destination write: {e}"))?;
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
                sock.write_all(&packet.bytes)
                    .await
                    .map_err(|e| format!("destination write: {e}"))?;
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
    sock.write_all(&bytes)
        .await
        .map_err(|e| format!("destination write: {e}"))?;
    Ok(())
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
