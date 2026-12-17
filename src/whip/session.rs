use super::candidates::Endpoint;
use crate::flv::{metadata_packet, AudioAssembler, RtpStamp, Timeline, VideoAssembler};
use crate::session::Fanout;
use crate::source::Claim;
use crate::status::Board;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};
use str0m::bwe::Bitrate;
use str0m::format::Codec;
use str0m::media::{KeyframeRequestKind, MediaKind as RtcKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};

struct Inbound {
    source: SocketAddr,
    destination: SocketAddr,
    bytes: Vec<u8>,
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

struct Session {
    rtc: Rtc,
    endpoints: Vec<Endpoint>,
    video_mid: Option<Mid>,
    video: VideoAssembler,
    audio: Option<AudioAssembler>,
    timeline: Timeline,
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

pub(super) async fn drive(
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
        timeline: Timeline::new(),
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
        let bps = clamp_remb(self.remb_bps);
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
        let want = clamp_remb(rate.saturating_mul(2));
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
    async fn run_audio(&mut self, job: AudioJob) -> Vec<crate::session::MediaPacket> {
        let Some(mut audio) = self.audio.take() else {
            return Vec::new();
        };
        let mut timeline = self.timeline.clone();
        match tokio::task::spawn_blocking(move || {
            let packets = match job {
                AudioJob::Packet(packet, stamp) => audio.push(&packet, stamp, &mut timeline),
                AudioJob::Flush => audio.flush(&mut timeline),
            };
            (audio, timeline, packets)
        })
        .await
        {
            Ok((audio, timeline, packets)) => {
                self.audio = Some(audio);
                self.timeline = timeline;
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
                let stamp = rtp_stamp(&data);
                let packets = if codec == Codec::H264 {
                    let mut packets = self.video.push_at(
                        &data.data,
                        stamp,
                        data.is_keyframe(),
                        &mut self.timeline,
                    );
                    if self.timeline.video_started()
                        && self.audio.as_ref().is_some_and(|audio| audio.has_early())
                    {
                        packets.extend(self.run_audio(AudioJob::Flush).await);
                    }
                    packets
                } else if codec == Codec::Opus {
                    if !self.timeline.video_started() {
                        self.timeline.note_audio(&stamp);
                        if let Some(audio) = self.audio.as_mut() {
                            audio.hold(&data.data, stamp);
                        }
                        Vec::new()
                    } else {
                        self.run_audio(AudioJob::Packet(data.data.to_vec(), stamp))
                            .await
                    }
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
                    if packet.kind == crate::session::MediaKind::Video {
                        self.board.note_video(packet.timestamp, &packet.payload);
                    }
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

/// REMB is a ceiling Chrome treats as available bandwidth. The floor is the
/// 3.5 Mbps target so a slow first sample cannot pull the encoder down.
const REMB_FLOOR_BPS: u64 = super::TARGET_VIDEO_BPS;
const REMB_CEILING_BPS: u64 = 4_000_000;

fn clamp_remb(bps: u64) -> u64 {
    bps.clamp(REMB_FLOOR_BPS, REMB_CEILING_BPS)
}

enum AudioJob {
    Packet(Vec<u8>, RtpStamp),
    Flush,
}

fn rtp_stamp(data: &str0m::media::MediaData) -> RtpStamp {
    let sender = data.last_sender_info.as_ref().map(|info| {
        let ntp_ms = match info.ntp_time.duration_since(UNIX_EPOCH) {
            Ok(dur) => i64::try_from(dur.as_millis()).unwrap_or(i64::MAX),
            Err(err) => -i64::try_from(err.duration().as_millis()).unwrap_or(i64::MAX),
        };
        (info.rtp_time.numer(), ntp_ms)
    });
    RtpStamp::new(
        data.time.numer(),
        data.time.denom(),
        data.contiguous,
        sender,
    )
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
    use super::clamp_remb;

    #[test]
    fn remb_stays_at_the_target_bitrate() {
        assert_eq!(clamp_remb(0), 3_500_000);
        assert_eq!(clamp_remb(1_000_000), 3_500_000);
        assert_eq!(clamp_remb(3_500_000), 3_500_000);
        assert_eq!(clamp_remb(3_800_000), 3_800_000);
        assert_eq!(clamp_remb(8_000_000), 4_000_000);
    }
}
