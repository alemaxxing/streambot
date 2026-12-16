use crate::flv::metadata_packet;
use crate::session::Fanout;
use crate::source::{SourceKind, SourceSlot};
use crate::status::Board;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use str0m::change::SdpOffer;
use str0m::{Candidate, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

mod candidates;
mod session;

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
        let dropped = candidates::non_ip_candidates(offer_sdp);
        if dropped > 0 {
            eprintln!("streambot: whip offer ignored {dropped} non-ip candidates");
        }
        let endpoints =
            candidates::bind_endpoints(Arc::clone(&self.sock), self.port, host, self.advertise)
                .await;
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
        let offer = SdpOffer::from_sdp_string(&candidates::usable_offer(offer_sdp))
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
            let result = session::drive(rtc, endpoints, fanout, board, claim, stop_rx).await;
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

/// Shared 720p profile, in bits per second. SDP google bitrates use kbps.
const TARGET_VIDEO_BPS: u64 = 3_500_000;
const TARGET_VIDEO_KBPS: u32 = (TARGET_VIDEO_BPS / 1000) as u32;

/// Chrome's delay controller treats ±50 ms of arrival jitter as a queue and
/// pins the encoder near 30 kbps. REMB cannot raise that estimate: the sender
/// uses min(GCC, REMB). `enable_bwe` estimates what we send, not what Chrome
/// sends. Drop transport-cc from the answer so Chrome follows REMB, which we
/// set from the measured receive rate. `x-google-*-bitrate` makes the H264
/// encoder start at 3.5 Mbps instead of climbing up from that low estimate.
fn answer_for_chrome(sdp: &str) -> String {
    let h264 = h264_payloads(sdp);
    let mut has_fmtp = Vec::new();
    for line in sdp.lines() {
        if let Some(pt) = fmtp_pt(line) {
            if h264.contains(&pt) {
                has_fmtp.push(pt);
            }
        }
    }
    let mut out = String::with_capacity(sdp.len() + 128);
    for line in sdp.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.contains("transport-cc") || trimmed.contains("transport-wide-cc") {
            continue;
        }
        if let Some(pt) = fmtp_pt(trimmed) {
            if h264.contains(&pt) && !trimmed.contains("x-google-start-bitrate=") {
                let (body, nl) = split_newline(line);
                out.push_str(body.trim_end_matches('\r'));
                out.push_str(&google_bitrate_suffix());
                out.push_str(nl);
                continue;
            }
        }
        out.push_str(line);
        if let Some(pt) = rtpmap_pt(trimmed) {
            if h264.contains(&pt) && !has_fmtp.contains(&pt) {
                let nl = if line.contains('\r') { "\r\n" } else { "\n" };
                out.push_str(&format!(
                    "a=fmtp:{pt} x-google-start-bitrate={TARGET_VIDEO_KBPS};x-google-min-bitrate={TARGET_VIDEO_KBPS};x-google-max-bitrate={TARGET_VIDEO_KBPS}{nl}"
                ));
            }
        }
    }
    out
}

fn h264_payloads(sdp: &str) -> Vec<u16> {
    let mut pts = Vec::new();
    for line in sdp.lines() {
        let Some(rest) = line.trim().strip_prefix("a=rtpmap:") else {
            continue;
        };
        let Some((pt, codec)) = rest.split_once(' ') else {
            continue;
        };
        let name = codec.split('/').next().unwrap_or("");
        if !name.eq_ignore_ascii_case("h264") {
            continue;
        }
        if let Ok(pt) = pt.parse() {
            if !pts.contains(&pt) {
                pts.push(pt);
            }
        }
    }
    pts
}

fn fmtp_pt(line: &str) -> Option<u16> {
    let rest = line.trim().strip_prefix("a=fmtp:")?;
    rest.split([' ', ';']).next()?.parse().ok()
}

fn rtpmap_pt(line: &str) -> Option<u16> {
    let rest = line.trim().strip_prefix("a=rtpmap:")?;
    rest.split([' ', '/']).next()?.parse().ok()
}

fn split_newline(line: &str) -> (&str, &str) {
    if let Some(body) = line.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = line.strip_suffix('\n') {
        (body, "\n")
    } else {
        (line, "")
    }
}

fn google_bitrate_suffix() -> String {
    format!(
        ";x-google-start-bitrate={TARGET_VIDEO_KBPS};x-google-min-bitrate={TARGET_VIDEO_KBPS};x-google-max-bitrate={TARGET_VIDEO_KBPS}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    fn route_v4() -> Option<std::net::Ipv4Addr> {
        let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
        sock.connect("8.8.8.8:80").ok()?;
        match sock.local_addr().ok()?.ip() {
            IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
            _ => None,
        }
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
    fn transport_cc_is_removed_and_rtx_stays() {
        let sdp = "a=rtpmap:102 H264/90000\r\na=rtcp-fb:102 transport-cc\r\na=rtcp-fb:102 nack\r\na=rtpmap:103 rtx/90000\r\na=fmtp:103 apt=102\r\na=extmap:3 urn:ietf:params:rtp-hdrext:sdes:transport-wide-cc\r\n";
        let out = answer_for_chrome(sdp);
        assert!(out.contains("rtx/90000"));
        assert!(out.contains("apt=102"));
        assert!(out.contains("nack"));
        assert!(!out.contains("transport-cc"));
        assert!(!out.contains("transport-wide-cc"));
        assert!(out.contains(
            "a=fmtp:102 x-google-start-bitrate=3500;x-google-min-bitrate=3500;x-google-max-bitrate=3500"
        ));
        assert!(!out.contains("apt=102;x-google"));
    }

    #[test]
    fn h264_fmtp_keeps_its_profile_and_gains_the_target_bitrate() {
        let sdp = "a=rtpmap:102 H264/90000\r\na=fmtp:102 profile-level-id=42e01f;packetization-mode=1\r\na=rtpmap:103 rtx/90000\r\na=fmtp:103 apt=102\r\n";
        let out = answer_for_chrome(sdp);
        assert!(out.contains(
            "a=fmtp:102 profile-level-id=42e01f;packetization-mode=1;x-google-start-bitrate=3500;x-google-min-bitrate=3500;x-google-max-bitrate=3500\r\n"
        ));
        assert!(out.contains("a=fmtp:103 apt=102\r\n"));
        assert!(!out.contains("apt=102;x-google"));
    }
}
