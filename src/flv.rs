use crate::session::{MediaKind, MediaPacket};
use bytes::Bytes;
use filmcraft_aac::{Encoder, EncoderConfig};
use opus_decoder::OpusDecoder;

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

/// H264 from the browser, turned into FLV AVC tags. Video bytes are not re-encoded.
pub(crate) struct VideoAssembler {
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    config: Option<Bytes>,
    sent: Option<Bytes>,
    origin_ms: Option<u32>,
    last_ms: u32,
}

impl VideoAssembler {
    pub(crate) fn new() -> Self {
        Self {
            sps: None,
            pps: None,
            config: None,
            sent: None,
            origin_ms: None,
            last_ms: 0,
        }
    }

    pub(crate) fn push(
        &mut self,
        annexb: &[u8],
        rtp_ms: u32,
        marked_key: bool,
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
        let ms = self.timestamp(rtp_ms);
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

    fn timestamp(&mut self, rtp_ms: u32) -> u32 {
        let origin = *self.origin_ms.get_or_insert(rtp_ms);
        let ms = rtp_ms.wrapping_sub(origin);
        let ms = if ms < self.last_ms { self.last_ms } else { ms };
        self.last_ms = ms;
        ms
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
    samples: u64,
    header_sent: bool,
    /// False until the first video frame. Opus before that is not a clock.
    clock_started: bool,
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
            samples: 0,
            header_sent: false,
            clock_started: false,
        })
    }

    pub(crate) fn sequence_packet(&self) -> MediaPacket {
        audio_packet(0, true, &self.encoder.audio_specific_config())
    }

    pub(crate) fn clock_started(&self) -> bool {
        self.clock_started
    }

    /// The first video frame is the shared origin. Opus before this is dropped,
    /// and the sample counter restarts at 0 so audio cannot lead the camera.
    pub(crate) fn start_clock(&mut self) {
        if self.clock_started {
            return;
        }
        self.clock_started = true;
        self.samples = 0;
    }

    pub(crate) fn push(&mut self, packet: &[u8]) -> Vec<MediaPacket> {
        if packet.is_empty() || !self.clock_started {
            return Vec::new();
        }
        let decoded = self.decode(packet).or_else(|| {
            if self.channels != 2 {
                return None;
            }
            let Ok(decoder) = OpusDecoder::new(AAC_RATE, 1) else {
                return None;
            };
            self.decoder = decoder;
            self.channels = 1;
            self.decode(packet)
        });
        let Some((left, right)) = decoded else {
            return Vec::new();
        };
        let aus = self.encoder.encode(&[&left, &right]);
        let mut packets = Vec::new();
        if !self.header_sent && !aus.is_empty() {
            packets.push(self.sequence_packet());
            self.header_sent = true;
        }
        for au in aus {
            let timestamp = u32::try_from(self.samples.saturating_mul(1000) / u64::from(AAC_RATE))
                .unwrap_or(u32::MAX);
            self.samples = self.samples.saturating_add(AAC_FRAME);
            packets.push(audio_packet(timestamp, false, &au));
        }
        packets
    }

    fn decode(&mut self, packet: &[u8]) -> Option<(Vec<f32>, Vec<f32>)> {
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
        let packets = video.push(&raw, 90, false);
        assert!(packets.len() >= 2);
        assert!(is_video_sequence(&packets[0].payload));
        let frame = packets.last().unwrap();
        assert!(is_video_keyframe(&frame.payload));
        assert_eq!(frame.timestamp, 0);
        let inter = [0, 0, 0, 1, 0x41, 0x9a, 0x00];
        let later = video.push(&inter, 180, false);
        assert_eq!(later.len(), 1);
        assert!(!is_video_keyframe(&later[0].payload));
        assert_eq!(later[0].payload[0], 0x27);
        let mut wider = vec![0, 0, 0, 1, 0x67, 0x64, 0x00, 0x1f, 0xbb];
        wider.extend_from_slice(&[0, 0, 0, 1]);
        wider.extend_from_slice(&pps);
        wider.extend_from_slice(&[0, 0, 1]);
        wider.extend_from_slice(&idr);
        let changed = video.push(&wider, 270, true);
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
        let packets = video.push(&raw, 0, true);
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

    #[test]
    fn audio_that_starts_before_video_shares_the_video_clock() {
        let mut audio = AudioAssembler::new().unwrap();
        let mut video = VideoAssembler::new();
        let mut header_before_media = false;
        let mut seen_media = false;
        // 1.5s of mic audio before the camera's first frame. 20 ms Opus packets.
        for _ in 0..(1_500 / 20) {
            let packets = audio.push(WARM_OPUS);
            note_header(&mut header_before_media, &mut seen_media, &packets);
        }
        let opened = video.push(&camera_idr(), 0, true);
        let video_ts = opened
            .iter()
            .find(|packet| is_video_keyframe(&packet.payload))
            .expect("keyframe")
            .timestamp;
        audio.start_clock();

        let mut first_audio = None;
        let mut fed = 0u32;
        while fed < 6 && first_audio.is_none() {
            fed += 1;
            let packets = audio.push(WARM_OPUS);
            for packet in &packets {
                if !is_audio_sequence(&packet.payload) && first_audio.is_none() {
                    first_audio = Some(packet.timestamp);
                }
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
                let frames = video.push(&camera_pframe(), next_video, false);
                if let Some(frame) = frames.last() {
                    last_video = frame.timestamp;
                }
                next_video = next_video.saturating_add(33);
            }
            let packets = audio.push(WARM_OPUS);
            for packet in &packets {
                if !is_audio_sequence(&packet.payload) {
                    last_audio = packet.timestamp;
                }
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
