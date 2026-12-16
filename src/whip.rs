use crate::flv::{metadata_packet, AudioAssembler, VideoAssembler};
use crate::session::Fanout;
use crate::source::{Claim, SourceKind, SourceSlot};
use crate::status::Board;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use str0m::bwe::Bitrate;
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{KeyframeRequestKind, MediaKind as RtcKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

#[derive(Debug, thiserror::Error)]
pub(crate) enum WhipError {
    #[error("a publisher is already connected")]
    Busy,
    #[error("{0}")]
    Bad(String),
}

struct Running {
    gen: u64,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

pub(crate) struct WhipHub {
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
    pub(crate) fn new(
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

    pub(crate) async fn start(
        self: &Arc<Self>,
        offer_sdp: &str,
        host: Option<&str>,
    ) -> Result<String, WhipError> {
        if self.slot.kind().is_some() {
            return Err(WhipError::Busy);
        }
        let dropped = non_ip_candidates(offer_sdp);
        if dropped > 0 {
            eprintln!("streambot: whip offer ignored {dropped} non-ip candidates");
        }
        let endpoints =
            bind_endpoints(Arc::clone(&self.sock), self.port, host, self.advertise).await;
        if endpoints.is_empty() {
            return Err(WhipError::Bad("whip has no local candidate".into()));
        }
        let mut rtc = build_rtc();
        let mut added = 0u32;
        for endpoint in &endpoints {
            let local = endpoint.candidate;
            let candidate = match Candidate::host(local, "udp") {
                Ok(candidate) => candidate,
                Err(err) => {
                    eprintln!("streambot: whip candidate {local} skipped: {err}");
                    continue;
                }
            };
            if rtc.add_local_candidate(candidate).is_none() {
                eprintln!("streambot: whip candidate {local} was rejected");
                continue;
            }
            added += 1;
        }
        if added == 0 {
            return Err(WhipError::Bad("whip candidates were rejected".into()));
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
        let fanout = Fanout::new();
        fanout.push(metadata_packet(None, None));
        if crate::session::enqueue_publish(&self.joins, &fanout).is_err() {
            drop(claim);
            return Err(WhipError::Bad("relay is not receiving publishes".into()));
        }
        let (stop_tx, stop_rx) = watch::channel(false);
        let gen = self.gen.fetch_add(1, Ordering::Relaxed);
        for line in sdp.lines() {
            let line = line.trim();
            if line.starts_with("a=candidate:")
                || line.starts_with("a=rtpmap:")
                || line.starts_with("a=fmtp:")
            {
                eprintln!("streambot: whip answer {line}");
            }
        }
        let hub = Arc::downgrade(self);
        let board = Arc::clone(&self.board);
        let task = tokio::spawn(async move {
            let result = drive(rtc, endpoints, fanout, board, claim, stop_rx).await;
            if let Err(err) = &result {
                eprintln!("streambot: browser source ended: {err}");
            } else {
                eprintln!("streambot: browser source ended");
            }
            if let Some(hub) = hub.upgrade() {
                hub.finish(gen);
            }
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
        Ok(answer_for_chrome(&sdp))
    }

    pub(crate) async fn stop(&self) -> bool {
        let running = { self.lock().take() };
        let Some(running) = running else {
            return false;
        };
        let _ = running.stop.send(true);
        let mut task = running.task;
        tokio::select! {
            result = &mut task => {
                let _ = result;
            }
            _ = tokio::time::sleep(Duration::from_secs(2)) => {
                task.abort();
                let _ = task.await;
            }
        }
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

impl Drop for WhipHub {
    fn drop(&mut self) {
        if let Some(running) = self.lock().take() {
            running.task.abort();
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
pub(crate) fn usable_offer(sdp: &str) -> String {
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

pub(crate) fn candidate_ip(host: Option<&str>, advertise: Option<IpAddr>) -> IpAddr {
    if let Some(ip) = advertise {
        return ip;
    }
    if let Some(ip) = ip_from_host(host) {
        return ip;
    }
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

/// Addresses to put in the answer. A public `STREAMBOT_WHIP_IP`, or a
/// non-loopback Host, is used alone. A loopback page (127.0.0.1 or localhost)
/// also advertises the machine's other interfaces: real Chrome does not gather
/// 127.0.0.1, so a loopback-only answer never forms a candidate pair.
pub(crate) fn host_candidates(host: Option<&str>, advertise: Option<IpAddr>) -> Vec<IpAddr> {
    if let Some(ip) = advertise {
        return vec![ip];
    }
    if ip_from_host(host).is_some_and(|ip| !ip.is_loopback()) {
        return vec![candidate_ip(host, None)];
    }
    let mut ips = interface_ips();
    if let Some(ip) = ip_from_host(host) {
        if !ips.contains(&ip) {
            ips.push(ip);
        }
    }
    if ips.is_empty() {
        ips.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    ips.sort_by_key(|ip| match ip {
        IpAddr::V4(addr) if !addr.is_loopback() => 0,
        IpAddr::V4(_) => 1,
        IpAddr::V6(addr) if addr.is_loopback() => 2,
        IpAddr::V6(_) => 3,
    });
    ips.dedup();
    ips.truncate(8);
    ips
}

fn non_ip_candidates(sdp: &str) -> usize {
    sdp.lines()
        .map(str::trim)
        .filter(|line| line.starts_with("a=candidate:") && !keep_line(line))
        .count()
}

fn interface_ips() -> Vec<IpAddr> {
    let mut ips = Vec::new();
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return Vec::new();
        }
        let mut cur = head;
        while !cur.is_null() {
            let ifa = &*cur;
            if !ifa.ifa_addr.is_null() && ifa.ifa_flags & (libc::IFF_UP as libc::c_uint) != 0 {
                push_ifa(ifa.ifa_addr, &mut ips);
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(head);
    }
    ips
}

fn push_ifa(addr: *const libc::sockaddr, ips: &mut Vec<IpAddr>) {
    let family = unsafe { (*addr).sa_family as i32 };
    if family == libc::AF_INET {
        let sin = unsafe { &*(addr.cast::<libc::sockaddr_in>()) };
        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
        if !ip.is_unspecified() && !ip.is_broadcast() && !ip.is_multicast() && !ip.is_link_local() {
            ips.push(IpAddr::V4(ip));
        }
    } else if family == libc::AF_INET6 {
        let sin6 = unsafe { &*(addr.cast::<libc::sockaddr_in6>()) };
        let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
        let oct = ip.octets();
        let link_local = oct[0] == 0xfe && oct[1] & 0xc0 == 0x80;
        if !ip.is_unspecified() && !ip.is_multicast() && !link_local {
            ips.push(IpAddr::V6(ip));
        }
    }
}

#[derive(Clone)]
struct Endpoint {
    sock: Arc<UdpSocket>,
    candidate: SocketAddr,
}

struct Inbound {
    source: SocketAddr,
    destination: SocketAddr,
    bytes: Vec<u8>,
}

/// Chrome's delay controller treats ±50 ms of arrival jitter as a queue and
/// pins the encoder near 30 kbps. REMB cannot raise that estimate: the sender
/// uses min(GCC, REMB). `enable_bwe` estimates what we send, not what Chrome
/// sends. Drop transport-cc from the answer so Chrome follows REMB, which we
/// set from the measured receive rate.
fn answer_for_chrome(sdp: &str) -> String {
    let mut out = String::with_capacity(sdp.len());
    for line in sdp.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.contains("transport-cc") || trimmed.contains("transport-wide-cc") {
            continue;
        }
        out.push_str(line);
    }
    out
}

async fn bind_endpoints(
    primary: Arc<UdpSocket>,
    port: u16,
    host: Option<&str>,
    advertise: Option<IpAddr>,
) -> Vec<Endpoint> {
    let ips = host_candidates(host, advertise);
    let Some(first) = ips.first().copied() else {
        return Vec::new();
    };
    // One advertised address stays on the process socket. That is the published
    // UDP port (STREAMBOT_WHIP_UDP / STREAMBOT_WHIP_IP) and any non-loopback Host.
    if advertise.is_some() || (ips.len() == 1 && !first.is_loopback()) {
        return vec![Endpoint {
            sock: primary,
            candidate: SocketAddr::new(first, port),
        }];
    }
    let mut endpoints = Vec::new();
    for ip in &ips {
        if ip.is_ipv4() && ip.is_loopback() {
            continue;
        }
        match tokio::net::UdpSocket::bind(SocketAddr::new(*ip, 0)).await {
            Ok(sock) => match sock.local_addr() {
                Ok(candidate) => endpoints.push(Endpoint {
                    sock: Arc::new(sock),
                    candidate,
                }),
                Err(err) => eprintln!("streambot: whip bind {ip} skipped: {err}"),
            },
            Err(err) => eprintln!("streambot: whip bind {ip} skipped: {err}"),
        }
    }
    endpoints.push(Endpoint {
        sock: primary,
        candidate: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
    });
    endpoints.sort_by_key(|endpoint| endpoint.candidate.ip().is_loopback());
    endpoints
}

fn sock_for(endpoints: &[Endpoint], source: SocketAddr) -> &UdpSocket {
    if let Some(endpoint) = endpoints
        .iter()
        .find(|endpoint| endpoint.candidate == source)
    {
        return &endpoint.sock;
    }
    if let Some(endpoint) = endpoints
        .iter()
        .find(|endpoint| endpoint.candidate.ip() == source.ip())
    {
        return &endpoint.sock;
    }
    &endpoints[0].sock
}

fn is_stun(buf: &[u8]) -> bool {
    buf.len() >= 20 && buf[4..8] == [0x21, 0x12, 0xa4, 0x42]
}

fn spawn_readers(
    endpoints: &[Endpoint],
) -> (mpsc::Receiver<Inbound>, Vec<crate::task::AbortOnDrop<()>>) {
    let (tx, rx) = mpsc::channel(256);
    let mut tasks = Vec::new();
    for endpoint in endpoints {
        let sock = Arc::clone(&endpoint.sock);
        let destination = endpoint.candidate;
        let tx = tx.clone();
        tasks.push(crate::task::AbortOnDrop::spawn(async move {
            let mut buf = vec![0u8; 2048];
            while let Ok((n, source)) = sock.recv_from(&mut buf).await {
                if tx
                    .send(Inbound {
                        source,
                        destination,
                        bytes: buf[..n].to_vec(),
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }));
    }
    (rx, tasks)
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
    endpoints: Vec<Endpoint>,
    video_mid: Option<Mid>,
    video: VideoAssembler,
    audio: Option<AudioAssembler>,
    fanout: Arc<Fanout>,
    board: Arc<Board>,
    want_pli: bool,
    last_pli: Instant,
    sized: bool,
    video_bytes: u64,
    audio_bytes: u64,
    logged_video: bool,
    logged_audio: bool,
    logged_key: bool,
    last_rate: Instant,
    last_stun: Option<(SocketAddr, SocketAddr)>,
    remb_bytes: u64,
    remb_at: Instant,
    remb_bps: u64,
}

async fn drive(
    rtc: Rtc,
    endpoints: Vec<Endpoint>,
    fanout: Arc<Fanout>,
    board: Arc<Board>,
    claim: Claim,
    mut stop: watch::Receiver<bool>,
) -> Result<(), String> {
    let notify = fanout.keyframe_notify();
    let (mut inbound, readers) = spawn_readers(&endpoints);
    let mut session = Session {
        rtc,
        endpoints,
        video_mid: None,
        video: VideoAssembler::new(),
        audio: Some(AudioAssembler::new()?),
        fanout,
        board,
        want_pli: true,
        last_pli: Instant::now() - Duration::from_secs(1),
        sized: false,
        video_bytes: 0,
        audio_bytes: 0,
        logged_video: false,
        logged_audio: false,
        logged_key: false,
        last_rate: Instant::now(),
        last_stun: None,
        remb_bytes: 0,
        remb_at: Instant::now(),
        remb_bps: 4_000_000,
    };
    let result = loop {
        if !session.rtc.is_alive() {
            break Ok(());
        }
        session.note_rate();
        let timeout = match session.drain().await {
            Ok(timeout) => timeout,
            Err(err) => break Err(err),
        };
        // WebRTC only emits an IDR when asked. One request at the start leaves a
        // single keyframe at t=0, and a player that needs a later IDR stays black.
        if session.last_pli.elapsed() >= Duration::from_secs(2) {
            session.want_pli = true;
        }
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
            recvd = inbound.recv() => {
                let Some(pkt) = recvd else {
                    break Err("whip socket closed".into());
                };
                if is_stun(&pkt.bytes) {
                    eprintln!(
                        "streambot: whip stun from {} to {}",
                        pkt.source, pkt.destination
                    );
                    session.last_stun = Some((pkt.source, pkt.destination));
                }
                let now = Instant::now();
                match Receive::new(Protocol::Udp, pkt.source, pkt.destination, &pkt.bytes) {
                    Ok(recv) => {
                        if let Err(err) = session.rtc.handle_input(Input::Receive(now, recv)) {
                            break Err(err.to_string());
                        }
                    }
                    Err(err) => {
                        eprintln!(
                            "streambot: whip datagram ignored from {} to {}: {err}",
                            pkt.source, pkt.destination
                        );
                    }
                }
            }
        }
    };
    drop(readers);
    drop(session.fanout);
    drop(claim);
    result
}

impl Session {
    fn emit_remb(&mut self) {
        let Some(mid) = self.video_mid else {
            return;
        };
        let bps = self.remb_bps.clamp(1_000_000, 4_000_000);
        if let Some(stream) = self.rtc.direct_api().stream_rx_by_mid(mid, None) {
            stream.request_remb(Bitrate::bps(bps));
        }
    }

    fn note_receive(&mut self, video_len: u64) {
        self.remb_bytes = self.remb_bytes.saturating_add(video_len);
        if self.remb_at.elapsed() < Duration::from_millis(500) {
            return;
        }
        let elapsed = self.remb_at.elapsed().as_millis().max(1) as u64;
        let rate = self.remb_bytes.saturating_mul(8).saturating_mul(1000) / elapsed;
        let want = rate.saturating_mul(2).clamp(1_000_000, 4_000_000);
        self.remb_bps = if self.remb_bytes == 0 {
            self.remb_bps
        } else {
            (self.remb_bps.saturating_mul(3).saturating_add(want)) / 4
        };
        self.remb_bytes = 0;
        self.remb_at = Instant::now();
        self.emit_remb();
    }

    async fn drain(&mut self) -> Result<Instant, String> {
        loop {
            match self.rtc.poll_output().map_err(|err| err.to_string())? {
                Output::Timeout(at) => return Ok(at),
                Output::Transmit(transmit) => {
                    let sock = sock_for(&self.endpoints, transmit.source);
                    if let Err(err) = sock.send_to(&transmit.contents, transmit.destination).await {
                        eprintln!("streambot: whip send: {err}");
                    }
                }
                Output::Event(event) => self.on_event(event).await,
            }
        }
    }

    fn note_rate(&mut self) {
        if self.last_rate.elapsed() < Duration::from_secs(2) {
            return;
        }
        if self.video_bytes > 0 || self.audio_bytes > 0 {
            let video = self.video_bytes.saturating_mul(8) / 2;
            let audio = self.audio_bytes.saturating_mul(8) / 2;
            eprintln!("streambot: whip rate video_bps={video} audio_bps={audio}");
        }
        self.video_bytes = 0;
        self.audio_bytes = 0;
        self.last_rate = Instant::now();
    }

    /// Opus decode and AAC encode run on the blocking pool.
    async fn transcode_opus(&mut self, packet: &[u8]) -> Vec<crate::session::MediaPacket> {
        let Some(mut audio) = self.audio.take() else {
            return Vec::new();
        };
        let owned = packet.to_vec();
        match tokio::task::spawn_blocking(move || {
            let packets = audio.push(&owned);
            (audio, packets)
        })
        .await
        {
            Ok((audio, packets)) => {
                self.audio = Some(audio);
                packets
            }
            Err(_) => {
                eprintln!("streambot: opus packet dropped");
                self.audio = AudioAssembler::new().ok();
                Vec::new()
            }
        }
    }

    async fn on_event(&mut self, event: Event) {
        match event {
            Event::MediaAdded(added) => {
                if added.kind == RtcKind::Video {
                    self.video_mid = Some(added.mid);
                    self.want_pli = true;
                    self.emit_remb();
                }
            }
            Event::MediaData(data) => {
                self.board.ingest_add(data.data.len() as u64);
                let codec = data.params.spec().codec;
                if codec == Codec::H264 {
                    let len = data.data.len() as u64;
                    self.video_bytes = self.video_bytes.saturating_add(len);
                    self.note_receive(len);
                    if !self.logged_video {
                        self.logged_video = true;
                        eprintln!(
                            "streambot: whip first rtp video codec=H264 bytes={}",
                            data.data.len()
                        );
                    }
                    if data.is_keyframe() && !self.logged_key {
                        self.logged_key = true;
                        eprintln!("streambot: whip first keyframe");
                    }
                    if !data.contiguous {
                        self.want_pli = true;
                    }
                } else if codec == Codec::Opus {
                    self.audio_bytes = self.audio_bytes.saturating_add(data.data.len() as u64);
                    if !self.logged_audio {
                        self.logged_audio = true;
                        eprintln!(
                            "streambot: whip first rtp audio codec=Opus bytes={}",
                            data.data.len()
                        );
                    }
                }
                let ms = (data.time.as_seconds() * 1000.0) as u32;
                let packets = if codec == Codec::H264 {
                    self.video.push(&data.data, ms, data.is_keyframe())
                } else if codec == Codec::Opus {
                    self.transcode_opus(&data.data).await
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
                eprintln!("streambot: whip ice {state:?}");
                if matches!(
                    state,
                    IceConnectionState::Connected | IceConnectionState::Completed
                ) {
                    if let Some((remote, local)) = self.last_stun {
                        eprintln!("streambot: whip ice selected remote={remote} local={local}");
                    }
                }
            }
            Event::Connected => {
                self.want_pli = true;
                self.emit_remb();
                eprintln!("streambot: whip dtls connected");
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

    fn route_v4() -> Option<std::net::Ipv4Addr> {
        let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
        sock.connect("8.8.8.8:80").ok()?;
        match sock.local_addr().ok()?.ip() {
            IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
            _ => None,
        }
    }

    #[test]
    fn localhost_and_loopback_also_advertise_the_interface() {
        let route = route_v4().expect("non-loopback ipv4");
        for host in ["127.0.0.1:8080", "localhost:8080", "localhost"] {
            let ips = host_candidates(Some(host), None);
            assert!(
                ips.iter().any(|ip| ip.is_loopback()),
                "{host} dropped loopback: {ips:?}"
            );
            assert!(
                ips.contains(&IpAddr::V4(route)),
                "{host} did not name {route}: {ips:?}"
            );
        }
        assert_eq!(
            host_candidates(Some("203.0.113.9:8080"), None),
            vec![IpAddr::from([203, 0, 113, 9])]
        );
        assert_eq!(
            host_candidates(
                Some("127.0.0.1:8080"),
                Some(IpAddr::from([198, 51, 100, 8]))
            ),
            vec![IpAddr::from([198, 51, 100, 8])]
        );
    }

    fn candidate_lines(sdp: &str) -> Vec<String> {
        sdp.lines()
            .filter(|line| line.trim().starts_with("a=candidate:"))
            .map(|line| line.trim().to_string())
            .collect()
    }

    /// macOS Chrome does not gather 127.0.0.1 and hides its LAN address as
    /// `.local`. A wildcard socket that answers with only a loopback candidate
    /// never leaves ICE Checking. The answer has to name a real interface, and
    /// a check sent only to that interface (loopback lines removed, the way
    /// Chrome drops them) has to complete.
    #[tokio::test]
    async fn wildcard_bind_reaches_a_browser_that_cannot_use_loopback() {
        use str0m::change::SdpAnswer;
        use str0m::media::{Direction, MediaKind};
        use str0m::net::{Protocol, Receive};
        use str0m::{Event, IceConnectionState, Input, Output, Rtc};

        let route = route_v4().expect("this host has a non-loopback ipv4");
        let relay = crate::status::RelaySwitch::new();
        let board = Arc::new(crate::status::Board::new(Arc::new(relay)));
        let slot = crate::source::SourceSlot::new();
        let (joins, _rx) = mpsc::channel(4);
        let server_sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await.unwrap();
        assert!(server_sock.local_addr().unwrap().ip().is_unspecified());
        let hub = WhipHub::new(server_sock, slot, joins, board, None).unwrap();

        let client_sock = tokio::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(route), 0))
            .await
            .unwrap();
        let client_addr = client_sock.local_addr().unwrap();
        let mut client = Rtc::builder()
            .set_ice_lite(false)
            .enable_h264(true)
            .enable_opus(true, false)
            .build(Instant::now());
        let candidate = Candidate::host(client_addr, "udp").unwrap();
        client.add_local_candidate(candidate);
        let mut change = client.sdp_api();
        change.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
        change.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
        let (offer, pending) = change.apply().expect("client offer");
        let mut offered = offer.to_sdp_string();
        offered = offered
            .lines()
            .map(|line| {
                if line.trim().starts_with("a=candidate:") {
                    let mut parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() > 4 {
                        parts[4] = "chrome-host.local";
                    }
                    return parts.join(" ");
                }
                line.to_string()
            })
            .collect::<Vec<_>>()
            .join("\r\n")
            + "\r\n";

        let answer = match hub.start(&offered, Some("127.0.0.1:8080")).await {
            Ok(answer) => answer,
            Err(WhipError::Busy) => panic!("whip was busy"),
            Err(WhipError::Bad(err)) => panic!("whip rejected the offer: {err}"),
        };
        let lines = candidate_lines(&answer);
        assert!(
            lines.iter().any(|line| line.contains(&route.to_string())),
            "wildcard answer did not name the interface {route}: {lines:?}"
        );
        assert!(
            lines.iter().all(|line| !line
                .split_whitespace()
                .nth(4)
                .is_some_and(|ip| ip == "0.0.0.0")),
            "answer candidate used the wildcard address: {lines:?}"
        );
        let reachable = answer
            .lines()
            .filter(|line| {
                let line = line.trim();
                if !line.starts_with("a=candidate:") {
                    return true;
                }
                let ip = line.split_whitespace().nth(4).unwrap_or("");
                ip.parse::<IpAddr>().is_ok_and(|ip| !ip.is_loopback())
            })
            .collect::<Vec<_>>()
            .join("\r\n")
            + "\r\n";
        client
            .sdp_api()
            .accept_answer(pending, SdpAnswer::from_sdp_string(&reachable).unwrap())
            .expect("accept answer");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        let mut buf = vec![0u8; 2048];
        let mut connected = false;
        while tokio::time::Instant::now() < deadline && !connected {
            let timeout = loop {
                match client.poll_output().expect("client poll") {
                    Output::Timeout(at) => break at,
                    Output::Transmit(packet) => {
                        client_sock
                            .send_to(&packet.contents, packet.destination)
                            .await
                            .expect("client send");
                    }
                    Output::Event(Event::IceConnectionStateChange(state)) => {
                        if matches!(
                            state,
                            IceConnectionState::Connected | IceConnectionState::Completed
                        ) {
                            connected = true;
                        }
                    }
                    Output::Event(_) => {}
                }
            };
            if connected {
                break;
            }
            let wait = timeout
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(100));
            tokio::select! {
                _ = tokio::time::sleep(wait) => {
                    client
                        .handle_input(Input::Timeout(Instant::now()))
                        .expect("timeout");
                }
                recvd = client_sock.recv_from(&mut buf) => {
                    let (n, source) = recvd.expect("client recv");
                    let recv = Receive::new(Protocol::Udp, source, client_addr, &buf[..n])
                        .expect("parse");
                    client
                        .handle_input(Input::Receive(Instant::now(), recv))
                        .expect("input");
                }
            }
        }
        hub.stop().await;
        assert!(
            connected,
            "ICE did not complete toward {route}; candidates were {lines:?}"
        );
    }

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

    #[test]
    fn transport_cc_is_removed_and_rtx_stays() {
        let sdp = "a=rtpmap:102 H264/90000\r\na=rtcp-fb:102 transport-cc\r\na=rtcp-fb:102 nack\r\na=rtpmap:103 rtx/90000\r\na=fmtp:103 apt=102\r\na=extmap:3 urn:ietf:params:rtp-hdrext:sdes:transport-wide-cc\r\n";
        let out = answer_for_chrome(sdp);
        assert!(out.contains("rtx/90000"));
        assert!(out.contains("apt=102"));
        assert!(out.contains("nack"));
        assert!(!out.contains("transport-cc"));
        assert!(!out.contains("transport-wide-cc"));
    }
}
