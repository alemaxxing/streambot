use crate::flv::{metadata_packet, AudioAssembler, VideoAssembler};
use crate::session::Fanout;
use crate::source::{Claim, SourceKind, SourceSlot};
use crate::status::Board;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{KeyframeRequestKind, MediaKind as RtcKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

pub enum WhipError {
    Busy,
    Bad(String),
}

struct Running {
    gen: u64,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

pub struct WhipHub {
    sock: Arc<UdpSocket>,
    port: u16,
    slot: Arc<SourceSlot>,
    joins: mpsc::Sender<Weak<Fanout>>,
    board: Arc<Board>,
    advertise: Option<IpAddr>,
    gen: AtomicU64,
    live: Mutex<Option<Running>>,
}

impl WhipHub {
    pub fn new(
        sock: UdpSocket,
        slot: Arc<SourceSlot>,
        joins: mpsc::Sender<Weak<Fanout>>,
        board: Arc<Board>,
        advertise: Option<IpAddr>,
    ) -> Result<Arc<Self>, String> {
        let port = sock
            .local_addr()
            .map_err(|err| format!("whip udp: {err}"))?
            .port();
        Ok(Arc::new(Self {
            sock: Arc::new(sock),
            port,
            slot,
            joins,
            board,
            advertise,
            gen: AtomicU64::new(1),
            live: Mutex::new(None),
        }))
    }

    pub async fn start(
        self: &Arc<Self>,
        offer_sdp: &str,
        host: Option<&str>,
    ) -> Result<String, WhipError> {
        if self.slot.kind().is_some() {
            return Err(WhipError::Busy);
        }
        let ip = candidate_ip(host, self.advertise);
        let mut rtc = build_rtc();
        let local = SocketAddr::new(ip, self.port);
        let candidate = Candidate::host(local, "udp")
            .map_err(|err| WhipError::Bad(format!("whip candidate {local}: {err}")))?;
        if rtc.add_local_candidate(candidate).is_none() {
            return Err(WhipError::Bad(format!(
                "whip candidate {local} was rejected"
            )));
        }
        let offer = SdpOffer::from_sdp_string(&usable_offer(offer_sdp))
            .map_err(|err| WhipError::Bad(format!("sdp offer: {err}")))?;
        let answer = rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|err| WhipError::Bad(format!("sdp answer: {err}")))?;
        let sdp = answer.to_sdp_string();
        let lower = sdp.to_ascii_lowercase();
        if !lower.contains("h264") {
            return Err(WhipError::Bad(
                "offer has no H264; video is passed through and is not transcoded".into(),
            ));
        }
        if !lower.contains("opus") {
            return Err(WhipError::Bad(
                "offer has no Opus; audio is transcoded to AAC".into(),
            ));
        }
        let claim = self
            .slot
            .claim(SourceKind::Browser, &self.board)
            .ok_or(WhipError::Busy)?;
        let (stop_tx, stop_rx) = watch::channel(false);
        let gen = self.gen.fetch_add(1, Ordering::Relaxed);
        let hub = Arc::clone(self);
        let sock = Arc::clone(&self.sock);
        let joins = self.joins.clone();
        let board = Arc::clone(&self.board);
        let task = tokio::spawn(async move {
            let result = drive(rtc, sock, local, joins, board, claim, stop_rx).await;
            if let Err(err) = &result {
                eprintln!("streambot: browser source ended: {err}");
            } else {
                eprintln!("streambot: browser source ended");
            }
            hub.finish(gen);
        });
        {
            let mut live = self.lock();
            if live.is_some() {
                task.abort();
                return Err(WhipError::Busy);
            }
            *live = Some(Running {
                gen,
                stop: stop_tx,
                task,
            });
        }
        eprintln!("streambot: browser publish started");
        Ok(sdp)
    }

    pub async fn stop(&self) -> bool {
        let running = { self.lock().take() };
        let Some(running) = running else {
            return false;
        };
        let _ = running.stop.send(true);
        let mut task = running.task;
        tokio::select! {
            _ = &mut task => {}
            _ = tokio::time::sleep(Duration::from_secs(2)) => task.abort(),
        }
        let _ = task.await;
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Running>> {
        self.live.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn finish(&self, gen: u64) {
        let mut live = self.lock();
        if live.as_ref().is_some_and(|run| run.gen == gen) {
            if let Some(run) = live.take() {
                drop(run.stop);
                drop(run.task);
            }
        }
    }
}

fn build_rtc() -> Rtc {
    Rtc::builder()
        .set_ice_lite(true)
        .enable_vp8(false)
        .enable_vp9(false)
        .enable_av1(false)
        .enable_h265(false)
        .enable_h266(false)
        .enable_h264(true)
        .enable_opus(true, false)
        .enable_pcmu(false, false)
        .enable_pcma(false, false)
        .enable_g722(false, false)
        .enable_comfort_noise(false)
        .build(Instant::now())
}

/// Drop candidates whose address is not an IP. mDNS `.local` names are the usual case.
pub fn usable_offer(sdp: &str) -> String {
    let mut out = String::with_capacity(sdp.len());
    for line in sdp.split('\n') {
        let line = line.trim_end_matches('\r');
        if !keep_line(line) {
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    out
}

fn keep_line(line: &str) -> bool {
    let Some(rest) = line.trim().strip_prefix("a=candidate:") else {
        return true;
    };
    let mut parts = rest.split_whitespace();
    let _foundation = parts.next();
    let _component = parts.next();
    let _transport = parts.next();
    let _priority = parts.next();
    parts
        .next()
        .and_then(|addr| addr.parse::<IpAddr>().ok())
        .is_some()
}

pub fn candidate_ip(host: Option<&str>, advertise: Option<IpAddr>) -> IpAddr {
    if let Some(ip) = advertise {
        return ip;
    }
    if let Some(ip) = ip_from_host(host) {
        return ip;
    }
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn ip_from_host(host: Option<&str>) -> Option<IpAddr> {
    let host = host?.trim();
    if host.is_empty() {
        return None;
    }
    let host = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) if !name.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
                name
            }
            _ => host,
        }
    };
    if host.eq_ignore_ascii_case("localhost") {
        return Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    host.parse().ok()
}

struct Session {
    rtc: Rtc,
    sock: Arc<UdpSocket>,
    video_mid: Option<Mid>,
    video: VideoAssembler,
    audio: AudioAssembler,
    fanout: Arc<Fanout>,
    board: Arc<Board>,
    want_pli: bool,
    last_pli: Instant,
    sized: bool,
}

async fn drive(
    rtc: Rtc,
    sock: Arc<UdpSocket>,
    local: SocketAddr,
    joins: mpsc::Sender<Weak<Fanout>>,
    board: Arc<Board>,
    claim: Claim,
    mut stop: watch::Receiver<bool>,
) -> Result<(), String> {
    let fanout = Fanout::new();
    fanout.push(metadata_packet(None, None));
    if joins.try_send(Arc::downgrade(&fanout)).is_err() {
        eprintln!("streambot: relay is not receiving publishes");
    }
    let notify = fanout.keyframe_notify();
    let recv_sock = Arc::clone(&sock);
    let mut session = Session {
        rtc,
        sock,
        video_mid: None,
        video: VideoAssembler::new(),
        audio: AudioAssembler::new()?,
        fanout,
        board,
        want_pli: true,
        last_pli: Instant::now() - Duration::from_secs(1),
        sized: false,
    };
    let mut buf = vec![0u8; 2048];
    let result = loop {
        if !session.rtc.is_alive() {
            break Ok(());
        }
        let timeout = match session.drain().await {
            Ok(timeout) => timeout,
            Err(err) => break Err(err),
        };
        if session.want_pli && session.last_pli.elapsed() >= Duration::from_millis(200) {
            if let Some(mid) = session.video_mid {
                if send_pli(&mut session.rtc, mid) {
                    session.want_pli = false;
                    session.last_pli = Instant::now();
                    continue;
                }
                session.last_pli = Instant::now();
            }
        }
        if session.fanout.take_keyframe_request() {
            session.want_pli = true;
        }
        let sleep = timeout.saturating_duration_since(Instant::now());
        tokio::select! {
            biased;
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    session.rtc.disconnect();
                    break Ok(());
                }
            }
            _ = notify.notified() => {
                session.want_pli = true;
            }
            _ = tokio::time::sleep(sleep) => {
                if let Err(err) = session.rtc.handle_input(Input::Timeout(Instant::now())) {
                    break Err(err.to_string());
                }
            }
            recvd = recv_sock.recv_from(&mut buf) => {
                let (n, source) = match recvd {
                    Ok(pair) => pair,
                    Err(err) => break Err(format!("whip recv: {err}")),
                };
                let now = Instant::now();
                match Receive::new(Protocol::Udp, source, local, &buf[..n]) {
                    Ok(recv) => {
                        if let Err(err) = session.rtc.handle_input(Input::Receive(now, recv)) {
                            break Err(err.to_string());
                        }
                    }
                    Err(err) => {
                        eprintln!("streambot: whip datagram ignored: {err}");
                    }
                }
            }
        }
    };
    drop(session.fanout);
    drop(claim);
    result
}

impl Session {
    async fn drain(&mut self) -> Result<Instant, String> {
        loop {
            match self.rtc.poll_output().map_err(|err| err.to_string())? {
                Output::Timeout(at) => return Ok(at),
                Output::Transmit(transmit) => {
                    if let Err(err) = self
                        .sock
                        .send_to(&transmit.contents, transmit.destination)
                        .await
                    {
                        eprintln!("streambot: whip send: {err}");
                    }
                }
                Output::Event(event) => self.on_event(event),
            }
        }
    }

    fn on_event(&mut self, event: Event) {
        match event {
            Event::MediaAdded(added) => {
                if added.kind == RtcKind::Video {
                    self.video_mid = Some(added.mid);
                    self.want_pli = true;
                }
            }
            Event::MediaData(data) => {
                self.board.ingest_add(data.data.len() as u64);
                let codec = data.params.spec().codec;
                if codec == Codec::H264 && !data.contiguous {
                    self.want_pli = true;
                }
                let ms = (data.time.as_seconds() * 1000.0) as u32;
                let packets = if codec == Codec::H264 {
                    self.video.push(&data.data, ms, data.is_keyframe())
                } else if codec == Codec::Opus {
                    self.audio.push(&data.data)
                } else {
                    Vec::new()
                };
                if !self.sized {
                    if let Some((width, height)) = self.video.dimensions() {
                        self.fanout.push(metadata_packet(
                            Some(f64::from(width)),
                            Some(f64::from(height)),
                        ));
                        self.sized = true;
                    }
                }
                for packet in packets {
                    self.fanout.push(packet);
                }
            }
            Event::IceConnectionStateChange(state) => {
                eprintln!("streambot: browser ice {state:?}");
            }
            Event::Connected => {
                self.want_pli = true;
            }
            _ => {}
        }
    }
}

fn send_pli(rtc: &mut Rtc, mid: Mid) -> bool {
    let Some(mut writer) = rtc.writer(mid) else {
        return false;
    };
    if writer.is_request_keyframe_possible(KeyframeRequestKind::Pli) {
        return writer
            .request_keyframe(None, KeyframeRequestKind::Pli)
            .is_ok();
    }
    if writer.is_request_keyframe_possible(KeyframeRequestKind::Fir) {
        return writer
            .request_keyframe(None, KeyframeRequestKind::Fir)
            .is_ok();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mdns_candidates_are_removed_and_ip_candidates_stay() {
        let sdp = "v=0\r\na=candidate:1 1 udp 1 127.0.0.1 9 typ host\r\na=candidate:2 1 udp 1 abc.local 9 typ host\r\n";
        let cleaned = usable_offer(sdp);
        assert!(cleaned.contains("127.0.0.1"));
        assert!(!cleaned.contains("abc.local"));
        assert_eq!(
            candidate_ip(Some("127.0.0.1:8080"), None),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert_eq!(
            candidate_ip(Some("localhost:8080"), None),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert_eq!(
            candidate_ip(Some("[::1]:8080"), None),
            "::1".parse::<IpAddr>().unwrap()
        );
    }
}
