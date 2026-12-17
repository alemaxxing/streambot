use crate::session::{MediaKind, MediaPacket};
use bytes::Bytes;
use filmcraft_aac::{Encoder, EncoderConfig};
use opus_decoder::OpusDecoder;
use std::collections::VecDeque;

const AAC_RATE: u32 = 48_000;
const AAC_FRAME: u64 = 1024;

/// Annex-B (start codes) or a bare NAL, into the NALs themselves.
pub(crate) fn annexb_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut codes = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            codes.push(i);
            i += 3;
            continue;
        }
        if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            codes.push(i);
            i += 4;
            continue;
        }
        i += 1;
    }
    if codes.is_empty() {
        return if data.is_empty() {
            Vec::new()
        } else {
            vec![data]
        };
    }
    let mut nalus = Vec::with_capacity(codes.len());
    for (index, at) in codes.iter().copied().enumerate() {
        let header = if data.get(at + 2) == Some(&1) { 3 } else { 4 };
        let begin = at + header;
        let end = codes.get(index + 1).copied().unwrap_or(data.len());
        if begin < end {
            nalus.push(&data[begin..end]);
        }
    }
    nalus
}

fn nalu_type(nalu: &[u8]) -> u8 {
    nalu.first().map(|b| b & 0x1f).unwrap_or(0)
}

const OPUS_RATE: u32 = 48_000;
/// PLC for a hole this short. A longer hole is silence of the same length.
const PLC_MAX_SAMPLES: usize = OPUS_RATE as usize / 10;
/// Opus that arrives before the first picture. Four seconds at 20 ms.
const EARLY_CAP: usize = 200;

/// One depayloaded frame's RTP clock, plus the latest RTCP sender report.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RtpStamp {
    rtp: u64,
    rate: u32,
    contiguous: bool,
    sender_rtp: Option<u64>,
    sender_ntp_ms: Option<i64>,
}

impl RtpStamp {
    pub(crate) fn new(rtp: u64, rate: u32, contiguous: bool, sender: Option<(u64, i64)>) -> Self {
        Self {
            rtp,
            rate,
            contiguous,
            sender_rtp: sender.map(|item| item.0),
            sender_ntp_ms: sender.map(|item| item.1),
        }
    }

    #[cfg(test)]
    fn video_millis(ms: u32) -> Self {
        Self::new(u64::from(ms).saturating_mul(90), 90_000, true, None)
    }

    #[cfg(test)]
    fn audio_rtp(rtp: u64, sender: Option<(u64, i64)>) -> Self {
        Self::new(rtp, OPUS_RATE, true, sender)
    }
}

/// NTP instant mapped from one RTP clock by an RTCP sender report.
#[derive(Clone, Copy, Debug)]
struct SrFix {
    rtp: u64,
    ntp_ms: i64,
}

/// Shared capture timeline for the browser's audio and video.
///
/// Before both tracks have a sender report, video is RTP-relative and audio
/// sample 0 sits on the first picture. After both reports exist, both tracks
/// use one NTP origin. That origin is chosen so a late report cannot move a
/// timestamp backwards.
#[derive(Clone, Debug)]
pub(crate) struct Timeline {
    video_sr: Option<SrFix>,
    audio_sr: Option<SrFix>,
    synced: bool,
    origin_ntp_ms: Option<i64>,
    video_origin_rtp: Option<u64>,
    video_rate: u32,
    last_video_ms: u32,
    last_video_rtp: Option<u64>,
    video_started: bool,
    fallback_audio_base: u32,
    audio_emitted: bool,
    last_audio_ms: u32,
    audio_zero_rtp: Option<u64>,
    audio_frame_sample: Option<u64>,
}

impl Timeline {
    pub(crate) fn new() -> Self {
        Self {
            video_sr: None,
            audio_sr: None,
            synced: false,
            origin_ntp_ms: None,
            video_origin_rtp: None,
            video_rate: 0,
            last_video_ms: 0,
            last_video_rtp: None,
            video_started: false,
            fallback_audio_base: 0,
            audio_emitted: false,
            last_audio_ms: 0,
            audio_zero_rtp: None,
            audio_frame_sample: None,
        }
    }

    pub(crate) fn video_started(&self) -> bool {
        self.video_started
    }

    pub(crate) fn note_audio(&mut self, stamp: &RtpStamp) {
        self.note_sr(true, stamp);
    }

    fn note_sr(&mut self, audio: bool, stamp: &RtpStamp) {
        let (Some(rtp), Some(ntp_ms)) = (stamp.sender_rtp, stamp.sender_ntp_ms) else {
            return;
        };
        let slot = if audio {
            &mut self.audio_sr
        } else {
            &mut self.video_sr
        };
        if slot.is_some_and(|sr| ntp_ms < sr.ntp_ms) {
            return;
        }
        *slot = Some(SrFix { rtp, ntp_ms });
        self.maybe_sync();
    }

    fn maybe_sync(&mut self) {
        if self.synced || self.video_sr.is_none() || self.audio_sr.is_none() {
            return;
        }
        let video_origin = self.video_sr.and_then(|sr| {
            let rtp = self.last_video_rtp?;
            if !self.video_started || self.video_rate == 0 {
                return None;
            }
            Some(map_ntp(rtp, self.video_rate, sr) - i64::from(self.last_video_ms))
        });
        let audio_origin = self.audio_sr.and_then(|sr| {
            if !self.audio_emitted {
                return None;
            }
            let rtp = self
                .audio_zero_rtp?
                .saturating_add(self.audio_frame_sample?);
            Some(map_ntp(rtp, OPUS_RATE, sr) - i64::from(self.last_audio_ms))
        });
        self.origin_ntp_ms = match (video_origin, audio_origin) {
            (Some(video), Some(audio)) => Some(video.min(audio)),
            (Some(video), None) => Some(video),
            (None, Some(audio)) => Some(audio),
            (None, None) => None,
        };
        self.synced = true;
    }

    fn stamp_video(&mut self, stamp: &RtpStamp) -> u32 {
        self.note_sr(false, stamp);
        let ms = if self.synced {
            match self.video_sr {
                Some(sr) if stamp.rate > 0 => {
                    let ntp = map_ntp(stamp.rtp, stamp.rate, sr);
                    let origin = *self.origin_ntp_ms.get_or_insert(ntp);
                    ntp_to_flv(ntp, origin)
                }
                _ => self.fallback_video_ms(stamp),
            }
        } else {
            self.fallback_video_ms(stamp)
        };
        let ms = if self.video_started && ms < self.last_video_ms {
            self.last_video_ms
        } else {
            ms
        };
        if !self.video_started {
            self.fallback_audio_base = ms;
        }
        self.video_started = true;
        self.last_video_ms = ms;
        self.last_video_rtp = Some(stamp.rtp);
        if stamp.rate > 0 {
            self.video_rate = stamp.rate;
        }
        ms
    }

    fn fallback_video_ms(&mut self, stamp: &RtpStamp) -> u32 {
        let origin = *self.video_origin_rtp.get_or_insert(stamp.rtp);
        let rate = u64::from(stamp.rate.max(1));
        let delta = stamp.rtp.saturating_sub(origin);
        u32::try_from(delta.saturating_mul(1000) / rate).unwrap_or(u32::MAX)
    }

    fn audio_base(&self, zero_rtp: u64) -> i64 {
        if self.synced {
            if let (Some(sr), Some(origin)) = (self.audio_sr, self.origin_ntp_ms) {
                return map_ntp(zero_rtp, OPUS_RATE, sr) - origin;
            }
        }
        i64::from(self.fallback_audio_base)
    }

    fn note_audio_frame(&mut self, ts: u32, zero_rtp: u64, sample: u64) {
        self.audio_emitted = true;
        self.last_audio_ms = ts;
        self.audio_zero_rtp = Some(zero_rtp);
        self.audio_frame_sample = Some(sample);
    }
}

impl Default for Timeline {
    fn default() -> Self {
        Self::new()
    }
}

fn map_ntp(rtp: u64, rate: u32, sr: SrFix) -> i64 {
    let rate = i64::from(rate.max(1));
    let delta = rtp as i64 - sr.rtp as i64;
    let ms = (i128::from(delta) * 1000) / i128::from(rate);
    let ms = i64::try_from(ms).unwrap_or(if ms > 0 { i64::MAX } else { i64::MIN });
    sr.ntp_ms.saturating_add(ms)
}

fn ntp_to_flv(ntp: i64, origin: i64) -> u32 {
    let delta = ntp.saturating_sub(origin);
    if delta <= 0 {
        0
    } else {
        u32::try_from(delta).unwrap_or(u32::MAX)
    }
}

/// H264 from the browser, turned into FLV AVC tags. Video bytes are not re-encoded.
pub(crate) struct VideoAssembler {
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    config: Option<Bytes>,
    sent: Option<Bytes>,
}

impl VideoAssembler {
    pub(crate) fn new() -> Self {
        Self {
            sps: None,
            pps: None,
            config: None,
            sent: None,
        }
    }

    pub(crate) fn push_at(
        &mut self,
        annexb: &[u8],
        stamp: RtpStamp,
        marked_key: bool,
        timeline: &mut Timeline,
    ) -> Vec<MediaPacket> {
        let nalus = annexb_nalus(annexb);
        for nalu in &nalus {
            match nalu_type(nalu) {
                7 => self.sps = Some((*nalu).to_vec()),
                8 => self.pps = Some((*nalu).to_vec()),
                _ => {}
            }
        }
        if let (Some(sps), Some(pps)) = (&self.sps, &self.pps) {
            let config = avc_decoder_config(sps, pps);
            if self.config.as_deref() != Some(config.as_ref()) {
                self.config = Some(config);
            }
        }
        let key = marked_key || nalus.iter().any(|nalu| nalu_type(nalu) == 5);
        let sample: Vec<&[u8]> = nalus
            .iter()
            .copied()
            .filter(|nalu| {
                let kind = nalu_type(nalu);
                kind != 9 && (key || (kind != 7 && kind != 8))
            })
            .collect();
        if sample.is_empty() {
            return Vec::new();
        }
        let ms = timeline.stamp_video(&stamp);
        let mut packets = Vec::new();
        if let Some(config) = &self.config {
            if self.sent.as_ref() != Some(config) {
                let config = config.clone();
                self.sent = Some(config.clone());
                packets.push(video_packet(ms, true, true, &config));
            }
        }
        let avcc = avcc(&sample);
        packets.push(video_packet(ms, key, false, &avcc));
        packets
    }

    pub(crate) fn dimensions(&self) -> Option<(u32, u32)> {
        self.sps.as_deref().and_then(sps_dimensions)
    }
}

impl Default for VideoAssembler {
    fn default() -> Self {
        Self::new()
    }
}

fn video_packet(timestamp: u32, key: bool, sequence: bool, body: &[u8]) -> MediaPacket {
    let frame = if key || sequence { 1 } else { 2 };
    let mut payload = Vec::with_capacity(5 + body.len());
    payload.push((frame << 4) | 7);
    payload.push(if sequence { 0 } else { 1 });
    payload.extend_from_slice(&[0, 0, 0]);
    payload.extend_from_slice(body);
    MediaPacket {
        kind: MediaKind::Video,
        timestamp,
        payload: Bytes::from(payload),
    }
}

fn avcc(nalus: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for nalu in nalus {
        let len = nalu.len() as u32;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(nalu);
    }
    out
}

fn avc_decoder_config(sps: &[u8], pps: &[u8]) -> Bytes {
    let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
    out.push(1);
    out.push(sps.get(1).copied().unwrap_or(0x42));
    out.push(sps.get(2).copied().unwrap_or(0));
    out.push(sps.get(3).copied().unwrap_or(0x1e));
    out.push(0xff);
    out.push(0xe1);
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1);
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    Bytes::from(out)
}

/// Opus RTP payloads to FLV AAC. One stereo AAC-LC frame is 1024 samples.
pub(crate) struct AudioAssembler {
    decoder: OpusDecoder,
    channels: usize,
    encoder: Encoder,
    /// Samples already emitted as AAC frames. Timestamps are `base + emitted * 1000 / 48000`.
    emitted: u64,
    header_sent: bool,
    zero_rtp: Option<u64>,
    next_rtp: Option<u64>,
    /// RTP ticks of the last decoded Opus frame. A sequence hole uses this length.
    span: u64,
    base_ms: i64,
    holding: bool,
    last_ts: Option<u32>,
    early: VecDeque<(Vec<u8>, RtpStamp)>,
}

impl AudioAssembler {
    pub(crate) fn new() -> Result<Self, String> {
        let decoder = OpusDecoder::new(AAC_RATE, 2).map_err(|err| err.to_string())?;
        let encoder = Encoder::new(EncoderConfig::cbr(AAC_RATE, 2, 128_000))
            .map_err(|err| err.to_string())?;
        Ok(Self {
            decoder,
            channels: 2,
            encoder,
            emitted: 0,
            header_sent: false,
            zero_rtp: None,
            next_rtp: None,
            span: 960,
            base_ms: 0,
            holding: false,
            last_ts: None,
            early: VecDeque::new(),
        })
    }

    pub(crate) fn sequence_packet(&self) -> MediaPacket {
        audio_packet(0, true, &self.encoder.audio_specific_config())
    }

    pub(crate) fn has_early(&self) -> bool {
        !self.early.is_empty()
    }

    /// Keep Opus that shows up before the first picture. The picture's capture
    /// time, not its arrival, decides which of these packets are early.
    pub(crate) fn hold(&mut self, packet: &[u8], stamp: RtpStamp) {
        if packet.is_empty() {
            return;
        }
        if self.early.len() >= EARLY_CAP {
            self.early.pop_front();
        }
        self.early.push_back((packet.to_vec(), stamp));
    }

    pub(crate) fn flush(&mut self, timeline: &mut Timeline) -> Vec<MediaPacket> {
        if !timeline.video_started() {
            return Vec::new();
        }
        let early = std::mem::take(&mut self.early);
        if early.is_empty() || !timeline.synced {
            return Vec::new();
        }
        let mut packets = Vec::new();
        for (packet, stamp) in early {
            packets.extend(self.push_one(&packet, &stamp, timeline));
        }
        packets
    }

    pub(crate) fn push(
        &mut self,
        packet: &[u8],
        stamp: RtpStamp,
        timeline: &mut Timeline,
    ) -> Vec<MediaPacket> {
        if packet.is_empty() {
            return Vec::new();
        }
        timeline.note_audio(&stamp);
        if !timeline.video_started() {
            self.hold(packet, stamp);
            return Vec::new();
        }
        let mut packets = self.flush(timeline);
        packets.extend(self.push_one(packet, &stamp, timeline));
        packets
    }

    fn push_one(
        &mut self,
        packet: &[u8],
        stamp: &RtpStamp,
        timeline: &mut Timeline,
    ) -> Vec<MediaPacket> {
        timeline.note_audio(stamp);
        if self.too_early(stamp, timeline) {
            return Vec::new();
        }
        if self.zero_rtp.is_none() {
            self.zero_rtp = Some(stamp.rtp);
            self.next_rtp = Some(stamp.rtp);
        }
        if stamp.rtp < self.next_rtp.unwrap_or(0) {
            return Vec::new();
        }
        let mut left = Vec::new();
        let mut right = Vec::new();
        if let Some(next) = self.next_rtp {
            let gap = self.hole(stamp, next);
            if gap > 0 {
                let (gap_left, gap_right) = self.conceal(gap);
                left = gap_left;
                right = gap_right;
            }
        }
        match self.decode(packet) {
            Some((decoded_left, decoded_right)) => {
                let samples = decoded_left.len() as u64;
                if samples > 0 {
                    self.span = samples;
                }
                left.extend(decoded_left);
                right.extend(decoded_right);
                self.next_rtp = Some(stamp.rtp.saturating_add(samples));
            }
            None => {
                if stamp.rtp > self.next_rtp.unwrap_or(0) {
                    self.next_rtp = Some(stamp.rtp);
                }
            }
        }
        self.emit_pcm(&left, &right, timeline)
    }

    /// RTP timestamp distance is the missing audio. A contiguous packet with a
    /// sub-frame jitter is not a hole.
    fn hole(&self, stamp: &RtpStamp, next: u64) -> usize {
        let delta = stamp.rtp.saturating_sub(next);
        if delta == 0 || (stamp.contiguous && delta < self.span / 2) {
            return 0;
        }
        gap_samples(delta, stamp.rate)
    }

    fn too_early(&self, stamp: &RtpStamp, timeline: &Timeline) -> bool {
        if !timeline.synced {
            return false;
        }
        let Some(origin) = timeline.origin_ntp_ms else {
            return false;
        };
        let Some(sr) = timeline.audio_sr else {
            return false;
        };
        let ntp = map_ntp(stamp.rtp, OPUS_RATE, sr);
        ntp + 20 < origin
    }

    fn conceal(&mut self, gap: usize) -> (Vec<f32>, Vec<f32>) {
        let mut left = Vec::with_capacity(gap.min(PLC_MAX_SAMPLES));
        let mut right = Vec::with_capacity(gap.min(PLC_MAX_SAMPLES));
        if gap <= PLC_MAX_SAMPLES {
            while left.len() < gap {
                let Some((plc_left, plc_right)) = self.decode_pcm(&[]) else {
                    break;
                };
                if plc_left.is_empty() {
                    break;
                }
                let room = gap - left.len();
                let take = plc_left.len().min(room);
                left.extend_from_slice(&plc_left[..take]);
                right.extend_from_slice(&plc_right[..take.min(plc_right.len())]);
                if right.len() < left.len() {
                    right.resize(left.len(), 0.0);
                }
                if take < plc_left.len() {
                    break;
                }
            }
        }
        if left.len() < gap {
            left.resize(gap, 0.0);
            right.resize(gap, 0.0);
        }
        (left, right)
    }

    fn emit_pcm(
        &mut self,
        left: &[f32],
        right: &[f32],
        timeline: &mut Timeline,
    ) -> Vec<MediaPacket> {
        if left.is_empty() {
            return Vec::new();
        }
        let aus = self.encoder.encode(&[left, right]);
        let mut packets = Vec::new();
        for au in aus {
            let Some(ts) = self.frame_timestamp(timeline) else {
                self.emitted = self.emitted.saturating_add(AAC_FRAME);
                continue;
            };
            if !self.header_sent {
                packets.push(self.sequence_packet());
                self.header_sent = true;
            }
            let sample = self.emitted;
            self.emitted = self.emitted.saturating_add(AAC_FRAME);
            self.last_ts = Some(ts);
            if let Some(zero) = self.zero_rtp {
                timeline.note_audio_frame(ts, zero, sample);
            }
            packets.push(audio_packet(ts, false, &au));
        }
        packets
    }

    /// `samples * 1000 / 48000` from an NTP anchor. A sender report that would
    /// step backwards keeps the previous slope instead.
    fn frame_timestamp(&mut self, timeline: &Timeline) -> Option<u32> {
        let zero = self.zero_rtp?;
        let sample = self.emitted;
        let desired = timeline.audio_base(zero);
        let desired_ts = desired + sample_ms(sample);
        if self.holding {
            let held = self.base_ms + sample_ms(sample);
            if desired_ts > held {
                self.base_ms = desired;
                self.holding = false;
                return non_negative(desired_ts);
            }
            return non_negative(held);
        }
        if let Some(last) = self.last_ts {
            if desired_ts <= i64::from(last) {
                let ts = i64::from(last) + 1;
                self.base_ms = ts - sample_ms(sample);
                self.holding = true;
                return non_negative(ts);
            }
        }
        self.base_ms = desired;
        non_negative(desired_ts)
    }

    fn decode(&mut self, packet: &[u8]) -> Option<(Vec<f32>, Vec<f32>)> {
        if let Some(pcm) = self.decode_pcm(packet) {
            return Some(pcm);
        }
        if self.channels != 2 || packet.is_empty() {
            return None;
        }
        let decoder = OpusDecoder::new(AAC_RATE, 1).ok()?;
        self.decoder = decoder;
        self.channels = 1;
        self.decode_pcm(packet)
    }

    fn decode_pcm(&mut self, packet: &[u8]) -> Option<(Vec<f32>, Vec<f32>)> {
        let mut pcm = vec![0f32; 5760 * self.channels];
        let samples = self.decoder.decode_float(packet, &mut pcm, false).ok()?;
        if samples == 0 {
            return None;
        }
        let mut left = Vec::with_capacity(samples);
        let mut right = Vec::with_capacity(samples);
        if self.channels == 1 {
            left.extend_from_slice(&pcm[..samples]);
            right.clone_from(&left);
        } else {
            for index in 0..samples {
                left.push(pcm[index * 2]);
                right.push(pcm[index * 2 + 1]);
            }
        }
        Some((left, right))
    }
}

fn sample_ms(sample: u64) -> i64 {
    i64::try_from(sample.saturating_mul(1000) / u64::from(AAC_RATE)).unwrap_or(i64::MAX)
}

fn non_negative(ts: i64) -> Option<u32> {
    u32::try_from(ts).ok()
}

fn gap_samples(delta_rtp: u64, rate: u32) -> usize {
    if rate == 0 || rate == OPUS_RATE {
        return delta_rtp as usize;
    }
    (delta_rtp as u128 * u128::from(OPUS_RATE) / u128::from(rate)) as usize
}

fn audio_packet(timestamp: u32, sequence: bool, body: &[u8]) -> MediaPacket {
    let mut payload = Vec::with_capacity(2 + body.len());
    // AAC, 44 kHz slot (FLV has no 48 kHz), 16-bit, stereo. The real rate is in the config.
    payload.push(0xaf);
    payload.push(if sequence { 0 } else { 1 });
    payload.extend_from_slice(body);
    MediaPacket {
        kind: MediaKind::Audio,
        timestamp,
        payload: Bytes::from(payload),
    }
}

/// AMF0 onMetaData. Width and height are omitted until an SPS gives them.
pub(crate) fn metadata_packet(width: Option<f64>, height: Option<f64>) -> MediaPacket {
    let mut body = Vec::new();
    amf_string(&mut body, "onMetaData");
    let mut count = 2u32;
    if width.is_some() {
        count += 1;
    }
    if height.is_some() {
        count += 1;
    }
    body.push(0x08);
    body.extend_from_slice(&count.to_be_bytes());
    if let Some(width) = width {
        amf_key(&mut body, "width");
        amf_number(&mut body, width);
    }
    if let Some(height) = height {
        amf_key(&mut body, "height");
        amf_number(&mut body, height);
    }
    amf_key(&mut body, "videocodecid");
    amf_number(&mut body, 7.0);
    amf_key(&mut body, "audiocodecid");
    amf_number(&mut body, 10.0);
    body.extend_from_slice(&[0, 0, 9]);
    MediaPacket {
        kind: MediaKind::Script,
        timestamp: 0,
        payload: Bytes::from(body),
    }
}

fn amf_string(out: &mut Vec<u8>, text: &str) {
    out.push(0x02);
    out.extend_from_slice(&(text.len() as u16).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn amf_key(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u16).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn amf_number(out: &mut Vec<u8>, value: f64) {
    out.push(0x00);
    out.extend_from_slice(&value.to_be_bytes());
}

/// Width and height from an FLV AVC sequence header (the codec config tag).
pub(crate) fn avc_sequence_dimensions(payload: &[u8]) -> Option<(u32, u32)> {
    if payload.len() < 11 || payload[0] & 0x0f != 7 || payload[1] != 0 {
        return None;
    }
    let rec = &payload[5..];
    if rec.first().copied() != Some(1) || rec.len() < 8 {
        return None;
    }
    let n_sps = (rec[5] & 0x1f) as usize;
    if n_sps == 0 {
        return None;
    }
    let len = u16::from_be_bytes([rec[6], rec[7]]) as usize;
    let sps = rec.get(8..8 + len)?;
    sps_dimensions(sps)
}

fn sps_dimensions(sps: &[u8]) -> Option<(u32, u32)> {
    let rbsp = rbsp_from(sps);
    if rbsp.len() < 4 {
        return None;
    }
    let mut bits = Bits {
        data: &rbsp,
        bit: 8,
    };
    let profile = bits.read_u8()?;
    let _constraints = bits.read_u8()?;
    let _level = bits.read_u8()?;
    let _id = bits.ue()?;
    let mut chroma = 1u32;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma = bits.ue()?;
        if chroma == 3 {
            let _separate = bits.bit()?;
        }
        let _luma = bits.ue()?;
        let _chroma_bits = bits.ue()?;
        let _bypass = bits.bit()?;
        if bits.bit()? == 1 {
            return None;
        }
    }
    let _log2_frame = bits.ue()?;
    let poc = bits.ue()?;
    if poc == 0 {
        let _lsb = bits.ue()?;
    } else if poc == 1 {
        return None;
    }
    let _refs = bits.ue()?;
    let _gaps = bits.bit()?;
    let width_mbs = bits.ue()?.saturating_add(1);
    let height_units = bits.ue()?.saturating_add(1);
    let frame_mbs_only = bits.bit()?;
    if frame_mbs_only == 0 {
        let _adaptive = bits.bit()?;
    }
    let _direct = bits.bit()?;
    let mut crop_x = 0u32;
    let mut crop_y = 0u32;
    if bits.bit()? == 1 {
        let (unit_x, unit_y) = match chroma {
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1),
        };
        let left = bits.ue()?;
        let right = bits.ue()?;
        let top = bits.ue()?;
        let bottom = bits.ue()?;
        crop_x = (left.saturating_add(right)).saturating_mul(unit_x);
        let y_scale = 2 - u32::from(frame_mbs_only);
        crop_y = (top.saturating_add(bottom)).saturating_mul(unit_y * y_scale);
    }
    let width = width_mbs.saturating_mul(16).saturating_sub(crop_x);
    let height = height_units
        .saturating_mul(16)
        .saturating_mul(2 - u32::from(frame_mbs_only))
        .saturating_sub(crop_y);
    if width == 0 || height == 0 {
        None
    } else {
        Some((width, height))
    }
}

fn rbsp_from(nalu: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nalu.len());
    let mut i = 0;
    while i < nalu.len() {
        if i + 2 < nalu.len() && nalu[i] == 0 && nalu[i + 1] == 0 && nalu[i + 2] == 3 {
            out.push(0);
            out.push(0);
            i += 3;
        } else {
            out.push(nalu[i]);
            i += 1;
        }
    }
    out
}

struct Bits<'a> {
    data: &'a [u8],
    bit: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<u8> {
        let index = self.bit / 8;
        let byte = *self.data.get(index)?;
        let shift = 7 - (self.bit % 8);
        self.bit += 1;
        Some((byte >> shift) & 1)
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..n {
            value = (value << 1) | u32::from(self.bit()?);
        }
        Some(value)
    }

    fn read_u8(&mut self) -> Option<u8> {
        self.bits(8).map(|value| value as u8)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let rest = self.bits(zeros)?;
        Some(((1u32 << zeros) - 1).saturating_add(rest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{is_audio_sequence, is_video_keyframe, is_video_sequence};

    #[test]
    fn annex_b_and_a_keyframe_become_avc_tags() {
        let sps = [0x67, 0x42, 0x00, 0x1e, 0xaa];
        let pps = [0x68, 0xce, 0x06, 0xe2];
        let idr = [0x65, 0x88, 0x84];
        let mut raw = vec![0, 0, 0, 1];
        raw.extend_from_slice(&sps);
        raw.extend_from_slice(&[0, 0, 0, 1]);
        raw.extend_from_slice(&pps);
        raw.extend_from_slice(&[0, 0, 1]);
        raw.extend_from_slice(&idr);
        let mut video = VideoAssembler::new();
        let mut timeline = Timeline::new();
        let packets = video.push_at(&raw, RtpStamp::video_millis(90), false, &mut timeline);
        assert!(packets.len() >= 2);
        assert!(is_video_sequence(&packets[0].payload));
        let frame = packets.last().unwrap();
        assert!(is_video_keyframe(&frame.payload));
        assert_eq!(frame.timestamp, 0);
        let inter = [0, 0, 0, 1, 0x41, 0x9a, 0x00];
        let later = video.push_at(&inter, RtpStamp::video_millis(180), false, &mut timeline);
        assert_eq!(later.len(), 1);
        assert!(!is_video_keyframe(&later[0].payload));
        assert_eq!(later[0].payload[0], 0x27);
        let mut wider = vec![0, 0, 0, 1, 0x67, 0x64, 0x00, 0x1f, 0xbb];
        wider.extend_from_slice(&[0, 0, 0, 1]);
        wider.extend_from_slice(&pps);
        wider.extend_from_slice(&[0, 0, 1]);
        wider.extend_from_slice(&idr);
        let changed = video.push_at(&wider, RtpStamp::video_millis(270), true, &mut timeline);
        assert!(
            changed
                .iter()
                .any(|packet| is_video_sequence(&packet.payload)),
            "a new SPS must send a new sequence header"
        );
        assert!(changed
            .iter()
            .any(|packet| is_video_keyframe(&packet.payload)));
    }

    #[test]
    fn a_720p_sequence_header_reports_1280x720() {
        let sps = [
            0x67, 0x42, 0xc0, 0x1f, 0xd9, 0x00, 0x50, 0x05, 0xbb, 0x01, 0x10, 0x00, 0x00, 0x03,
            0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x83, 0x24, 0x80,
        ];
        let pps = [0x68, 0xcb, 0x83, 0xcb, 0x20];
        let idr = [0x65, 0x88, 0x84];
        let mut raw = vec![0, 0, 0, 1];
        raw.extend_from_slice(&sps);
        raw.extend_from_slice(&[0, 0, 0, 1]);
        raw.extend_from_slice(&pps);
        raw.extend_from_slice(&[0, 0, 0, 1]);
        raw.extend_from_slice(&idr);
        let mut video = VideoAssembler::new();
        let mut timeline = Timeline::new();
        let packets = video.push_at(&raw, RtpStamp::video_millis(0), true, &mut timeline);
        let header = packets
            .iter()
            .find(|packet| is_video_sequence(&packet.payload))
            .expect("sequence header");
        assert_eq!(avc_sequence_dimensions(&header.payload), Some((1280, 720)));
        assert_eq!(video.dimensions(), Some((1280, 720)));
    }

    #[test]
    fn aac_lc_tags_match_the_relay_header_check() {
        let mut enc = Encoder::new(EncoderConfig::cbr(AAC_RATE, 2, 128_000)).unwrap();
        let left: Vec<f32> = (0..4096).map(|i| (i as f32 * 0.04).sin() * 0.2).collect();
        let right = left.clone();
        let aus = enc.encode(&[&left, &right]);
        assert!(!aus.is_empty(), "encoder produced no access unit");
        let header = audio_packet(0, true, &enc.audio_specific_config());
        assert!(
            is_audio_sequence(&header.payload),
            "{:02x?}",
            header.payload
        );
        let raw = audio_packet(21, false, &aus[0]);
        assert_eq!(raw.payload[0], 0xaf);
        assert_eq!(raw.payload[1], 1);
        assert!(!is_audio_sequence(&raw.payload));
    }

    /// Mono 20 ms Opus silence. The stereo decoder fails this packet, then the mono decoder accepts it.
    const WARM_OPUS: &[u8] = &[8, 11, 230, 59, 35, 171, 96];

    fn camera_idr() -> Vec<u8> {
        let sps = [0x67, 0x42, 0x00, 0x1e, 0xaa];
        let pps = [0x68, 0xce, 0x06, 0xe2];
        let idr = [0x65, 0x88, 0x84];
        let mut raw = vec![0, 0, 0, 1];
        raw.extend_from_slice(&sps);
        raw.extend_from_slice(&[0, 0, 0, 1]);
        raw.extend_from_slice(&pps);
        raw.extend_from_slice(&[0, 0, 1]);
        raw.extend_from_slice(&idr);
        raw
    }

    fn camera_pframe() -> Vec<u8> {
        vec![0, 0, 0, 1, 0x41, 0x9a, 0x00]
    }

    fn note_header(before_media: &mut bool, seen_media: &mut bool, packets: &[MediaPacket]) {
        for packet in packets {
            if is_audio_sequence(&packet.payload) {
                if !*seen_media {
                    *before_media = true;
                }
            } else if packet.kind == MediaKind::Audio {
                *seen_media = true;
            }
        }
    }

    fn opus_span() -> u64 {
        let mut dec = OpusDecoder::new(AAC_RATE, 1).unwrap();
        let mut pcm = vec![0f32; 5760];
        let samples = dec.decode_float(WARM_OPUS, &mut pcm, false).unwrap();
        samples as u64
    }

    fn audio_timestamps(packets: &[MediaPacket]) -> Vec<u32> {
        packets
            .iter()
            .filter(|packet| packet.kind == MediaKind::Audio && !is_audio_sequence(&packet.payload))
            .map(|packet| packet.timestamp)
            .collect()
    }

    fn open_picture(video: &mut VideoAssembler, timeline: &mut Timeline, rtp_ms: u32) -> u32 {
        let frames = if rtp_ms == 0 {
            video.push_at(&camera_idr(), RtpStamp::video_millis(0), true, timeline)
        } else {
            video.push_at(
                &camera_pframe(),
                RtpStamp::video_millis(rtp_ms),
                false,
                timeline,
            )
        };
        frames
            .iter()
            .rfind(|packet| !is_video_sequence(&packet.payload))
            .expect("picture")
            .timestamp
    }

    #[test]
    fn audio_that_starts_before_video_shares_the_video_clock() {
        let mut audio = AudioAssembler::new().unwrap();
        let mut video = VideoAssembler::new();
        let mut timeline = Timeline::new();
        let mut header_before_media = false;
        let mut seen_media = false;
        let span = opus_span();
        let mut rtp = 0u64;
        // 1.5s of mic audio before the camera's first frame. 20 ms Opus packets.
        for _ in 0..(1_500 / 20) {
            let packets = audio.push(WARM_OPUS, RtpStamp::audio_rtp(rtp, None), &mut timeline);
            rtp += span;
            assert!(packets.is_empty());
            note_header(&mut header_before_media, &mut seen_media, &packets);
        }
        let video_ts = open_picture(&mut video, &mut timeline, 0);
        let dropped = audio.flush(&mut timeline);
        assert!(
            dropped.is_empty(),
            "audio that arrived before the picture is not a head start"
        );

        let mut first_audio = None;
        let mut fed = 0u32;
        while fed < 6 && first_audio.is_none() {
            fed += 1;
            let packets = audio.push(WARM_OPUS, RtpStamp::audio_rtp(rtp, None), &mut timeline);
            rtp += span;
            for ts in audio_timestamps(&packets) {
                first_audio.get_or_insert(ts);
            }
            note_header(&mut header_before_media, &mut seen_media, &packets);
        }
        let first_audio = first_audio.expect("aac frame");
        let origin_gap = first_audio.abs_diff(video_ts);
        assert!(
            origin_gap <= 50,
            "audio timestamp {first_audio} and video timestamp {video_ts} differ by {origin_gap}ms"
        );
        assert!(
            header_before_media,
            "AAC sequence header follows an audio frame"
        );

        let mut last_audio = first_audio;
        let mut last_video = video_ts;
        let mut next_video = 33u32;
        let mut anchor = None;
        let mut max_gap = origin_gap;
        // 1_500 Opus packets is 30s at 20 ms. `fed` is how many of those are in.
        // An AAC tag is the start of a 21 ms frame and the encoder holds one
        // frame, so the tag sits a few dozen milliseconds behind the video tag.
        while fed < 1_500 {
            fed += 1;
            let fed_ms = fed * 20;
            while next_video <= fed_ms && next_video <= 30_000 {
                last_video = open_picture(&mut video, &mut timeline, next_video);
                next_video = next_video.saturating_add(33);
            }
            let packets = audio.push(WARM_OPUS, RtpStamp::audio_rtp(rtp, None), &mut timeline);
            rtp += span;
            if let Some(ts) = audio_timestamps(&packets).last().copied() {
                last_audio = ts;
            }
            if fed_ms.is_multiple_of(1_000) {
                let gap = last_audio.abs_diff(last_video);
                max_gap = max_gap.max(gap);
                match anchor {
                    None => anchor = Some(gap),
                    Some(start) => assert!(
                        gap.abs_diff(start) <= 40,
                        "gap moved from {start}ms at 1s to {gap}ms at {fed_ms}ms"
                    ),
                }
            }
        }
        assert!(
            max_gap <= 64,
            "audio and video differ by {max_gap}ms over 30s (audio {last_audio}, video {last_video})"
        );
    }

    /// `minutes` of 20 ms Opus. `lossy` drops a 5-packet burst about every
    /// two seconds, a bit over 5% of the packets. The first packet is kept,
    /// so the run has a shared RTP origin.
    fn drive_opus(lossy: bool, minutes: u32) -> Vec<u32> {
        let mut audio = AudioAssembler::new().unwrap();
        let mut video = VideoAssembler::new();
        let mut timeline = Timeline::new();
        let _ = open_picture(&mut video, &mut timeline, 0);
        let span = opus_span();
        let mut rtp = 0u64;
        let mut stamps = Vec::new();
        let packets = minutes * 60 * 50;
        for index in 0..packets {
            let drop = lossy && index > 0 && index % 97 < 5;
            if !drop {
                let pushed = audio.push(WARM_OPUS, RtpStamp::audio_rtp(rtp, None), &mut timeline);
                stamps.extend(audio_timestamps(&pushed));
            }
            rtp += span;
        }
        stamps
    }

    #[test]
    fn opus_loss_does_not_pull_the_aac_timeline_early() {
        let clean = drive_opus(false, 3);
        let lossy = drive_opus(true, 3);
        assert!(!clean.is_empty() && !lossy.is_empty());
        let mut previous = 0u32;
        for ts in &lossy {
            assert!(*ts >= previous, "timestamp went backwards to {ts}");
            previous = *ts;
        }
        let clean_last = *clean.last().unwrap();
        let lossy_last = *lossy.last().unwrap();
        let drift = clean_last.abs_diff(lossy_last);
        assert!(
            drift <= 22,
            "5% loss moved the 3 minute timestamp from {clean_last} to {lossy_last}"
        );
        // 9000 packets of 20 ms is 180s. The encoder holds one AAC frame.
        let elapsed = 3 * 60 * 1000;
        assert!(
            clean_last + 80 >= elapsed && lossy_last + 80 >= elapsed,
            "timeline stopped early at clean {clean_last} lossy {lossy_last}"
        );
        for second in 1..=180 {
            let mark = second * 1000;
            let clean_at = clean.iter().rfind(|ts| **ts <= mark).copied();
            let lossy_at = lossy.iter().rfind(|ts| **ts <= mark).copied();
            if let (Some(clean_at), Some(lossy_at)) = (clean_at, lossy_at) {
                assert!(
                    clean_at.abs_diff(lossy_at) <= 22,
                    "drift {clean_at} vs {lossy_at} at {mark}ms"
                );
            }
        }
    }

    #[test]
    fn sender_reports_align_different_rtp_epochs() {
        let mut audio = AudioAssembler::new().unwrap();
        let mut video = VideoAssembler::new();
        let mut timeline = Timeline::new();
        let span = opus_span();
        // Unrelated RTP epochs, one NTP clock. Video rtp 9_000_000 and audio
        // rtp 50_000_000 are the same capture instant.
        let ntp0 = 1_700_000_000_000i64;
        let video_epoch = 9_000_000u64;
        let audio_epoch = 50_000_000u64;
        let video_sr = (video_epoch, ntp0);
        let audio_sr = (audio_epoch, ntp0);
        // One second of audio arrives before the keyframe (encode delay).
        for index in 0..50 {
            let rtp = audio_epoch + index * span;
            let packets = audio.push(
                WARM_OPUS,
                RtpStamp::audio_rtp(rtp, Some(audio_sr)),
                &mut timeline,
            );
            assert!(packets.is_empty());
        }
        let reported = video.push_at(
            &camera_idr(),
            RtpStamp::new(video_epoch, 90_000, true, Some(video_sr)),
            true,
            &mut timeline,
        );
        let video_ts = reported
            .iter()
            .rfind(|packet| is_video_keyframe(&packet.payload))
            .expect("keyframe")
            .timestamp;
        let flushed = audio.flush(&mut timeline);
        let audio_ts = audio_timestamps(&flushed);
        let first_audio = audio_ts.first().copied().expect("aligned audio");
        let origin_gap = first_audio.abs_diff(video_ts);
        assert!(
            origin_gap <= 50,
            "arrival was 1s early but timestamps differ by {origin_gap}ms (audio {first_audio}, video {video_ts})"
        );
        let mut last_audio = *audio_ts.last().unwrap();
        let mut previous_audio = 0u32;
        for ts in &audio_ts {
            assert!(*ts >= previous_audio);
            previous_audio = *ts;
        }
        let mut last_video = video_ts;
        let mut previous_video = video_ts;
        // The held second is already flushed. Continue both clocks from 1s.
        for step in 50..150 {
            let rtp = video_epoch + step * span * 90 / 48;
            let frame = video.push_at(
                &camera_pframe(),
                RtpStamp::new(rtp, 90_000, true, Some(video_sr)),
                false,
                &mut timeline,
            );
            let ts = frame.last().expect("frame").timestamp;
            assert!(ts >= previous_video, "video went backwards to {ts}");
            previous_video = ts;
            last_video = ts;
            let packets = audio.push(
                WARM_OPUS,
                RtpStamp::audio_rtp(audio_epoch + step * span, Some(audio_sr)),
                &mut timeline,
            );
            for ts in audio_timestamps(&packets) {
                assert!(ts >= previous_audio, "audio went backwards to {ts}");
                previous_audio = ts;
                last_audio = ts;
            }
        }
        // Two seconds of capture. Both clocks share NTP, so the tags meet.
        let gap = last_audio.abs_diff(last_video);
        assert!(
            gap <= 64,
            "ntp clocks diverged by {gap}ms (audio {last_audio}, video {last_video})"
        );
    }

    #[test]
    fn a_late_sender_report_does_not_rewind_timestamps() {
        let mut audio = AudioAssembler::new().unwrap();
        let mut video = VideoAssembler::new();
        let mut timeline = Timeline::new();
        let span = opus_span();
        let mut audio_rtp = 0u64;
        let mut last_audio = 0u32;
        let mut last_video = 0u32;
        let mut saw_audio = false;
        for step in 0..50 {
            last_video = open_picture(&mut video, &mut timeline, step * 20);
            assert!(last_video >= last_audio || !saw_audio);
            let packets = audio.push(
                WARM_OPUS,
                RtpStamp::audio_rtp(audio_rtp, None),
                &mut timeline,
            );
            audio_rtp += span;
            for ts in audio_timestamps(&packets) {
                assert!(ts >= last_audio);
                last_audio = ts;
                saw_audio = true;
            }
        }
        // The report says this audio was captured 300ms before the video it was
        // pinned to. Following it would rewind the AAC timestamps.
        let ntp0 = 5_000_000i64;
        let video_sr = (0u64, ntp0);
        let audio_sr = (0u64, ntp0 - 300);
        let video_rtp = 50u64 * 20 * 90;
        let frame = video.push_at(
            &camera_pframe(),
            RtpStamp::new(video_rtp, 90_000, true, Some(video_sr)),
            false,
            &mut timeline,
        );
        let video_ts = frame.last().expect("frame").timestamp;
        assert!(
            video_ts >= last_video,
            "video rewound from {last_video} to {video_ts}"
        );
        last_video = video_ts;
        let packets = audio.push(
            WARM_OPUS,
            RtpStamp::audio_rtp(audio_rtp, Some(audio_sr)),
            &mut timeline,
        );
        audio_rtp += span;
        for ts in audio_timestamps(&packets) {
            assert!(
                ts >= last_audio,
                "sender report rewound audio from {last_audio} to {ts}"
            );
            last_audio = ts;
        }
        for step in 1u64..25 {
            let rtp = video_rtp + step * 20 * 90;
            let frame = video.push_at(
                &camera_pframe(),
                RtpStamp::new(rtp, 90_000, true, Some(video_sr)),
                false,
                &mut timeline,
            );
            let ts = frame.last().expect("frame").timestamp;
            assert!(ts >= last_video);
            last_video = ts;
            let packets = audio.push(
                WARM_OPUS,
                RtpStamp::audio_rtp(audio_rtp, Some(audio_sr)),
                &mut timeline,
            );
            audio_rtp += span;
            for ts in audio_timestamps(&packets) {
                assert!(ts >= last_audio);
                last_audio = ts;
            }
        }
    }

    #[test]
    fn metadata_names_the_codecs_and_hides_nothing_secret() {
        let packet = metadata_packet(Some(320.0), Some(240.0));
        let text = String::from_utf8_lossy(&packet.payload);
        assert!(text.contains("onMetaData"));
        assert!(text.contains("videocodecid"));
        assert!(text.contains("audiocodecid"));
        assert_eq!(packet.kind, MediaKind::Script);
    }
}
