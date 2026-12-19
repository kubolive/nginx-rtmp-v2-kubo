//! Traditional HLS MPEG-TS 188-byte Muxer (`index.m3u8` + `seg_{msn}.ts`).
//! - Writes standard 188-byte PAT (PID 0x0000), PMT (PID 0x1000), and PES packets.
//! - Cuts segments on keyframe boundaries using `SoftSegmentWindow`.
//! - Supports Arut-compatible AES-128-CBC + PKCS#7 encryption with dynamic ms-TTL key URIs.

use crate::drm::DrmManager;
use crate::normalizer::{NormalizedVideoFrame, SoftSegmentWindow};
use bytes::{BufMut, Bytes, BytesMut};
use rtmp_protocol::AudioCodec;
use std::collections::{HashMap, VecDeque};

const TS_PACKET_SIZE: usize = 188;
const VIDEO_PID: u16 = 0x0100;
const AUDIO_PID: u16 = 0x0101;
const PMT_PID: u16 = 0x1000;

#[derive(Debug, Clone)]
pub struct TsSegment {
    pub msn: u64,
    pub filename: String,
    pub duration_sec: f64,
    pub key_id: Option<u64>,
    pub data: Bytes,
}

pub struct MpegTsMuxer {
    pub app: String,
    pub stream: String,
    pub target_segment_ms: u64,
    pub window_size: usize,
    pub time_based_naming: bool,
    seg_window: SoftSegmentWindow,
    current_msn: u64,
    last_ts_name: u64,
    seg_start_ms: Option<u64>,
    buf: BytesMut,
    video_cc: u8,
    audio_cc: u8,
    pat_pmt_cc: u8,
    nal_len_size: usize,
    sps_pps_annexb: Vec<u8>,
    audio_codec: AudioCodec,
    aac_profile: u8,
    aac_sr_idx: u8,
    aac_channels: u8,
    has_aac_config: bool,
    segments: VecDeque<TsSegment>,
    seg_lookup: HashMap<u64, Bytes>,
    name_lookup: HashMap<String, Bytes>,
}

impl MpegTsMuxer {
    pub fn new(
        app: impl Into<String>,
        stream: impl Into<String>,
        target_segment_ms: u64,
        window_size: usize,
    ) -> Self {
        Self {
            app: app.into(),
            stream: stream.into(),
            target_segment_ms,
            window_size,
            time_based_naming: false,
            seg_window: SoftSegmentWindow::new(target_segment_ms),
            current_msn: 1,
            last_ts_name: 0,
            seg_start_ms: None,
            buf: BytesMut::with_capacity(256 * 1024),
            video_cc: 0,
            audio_cc: 0,
            pat_pmt_cc: 0,
            nal_len_size: 4,
            sps_pps_annexb: Vec::new(),
            audio_codec: AudioCodec::Aac,
            aac_profile: 1, // AAC-LC (object_type 2 - 1)
            aac_sr_idx: 4,  // 44100 Hz default
            aac_channels: 2,
            has_aac_config: false,
            segments: VecDeque::with_capacity(12),
            seg_lookup: HashMap::new(),
            name_lookup: HashMap::new(),
        }
    }

    pub fn update_config(&mut self, target_segment_ms: u64, window_size: usize, time_based_naming: bool) {
        let clamped_ms = target_segment_ms.clamp(1000, 60_000);
        if self.target_segment_ms != clamped_ms {
            self.target_segment_ms = clamped_ms;
            self.seg_window.target_duration_ms = clamped_ms;
            self.seg_window.soft_cut_threshold_ms = (clamped_ms * 85) / 100;
            self.seg_window.hard_max_duration_ms = clamped_ms * 2;
        }
        self.window_size = window_size.clamp(3, 60);
        self.time_based_naming = time_based_naming;
    }

    /// Parses `avcC` (AVCDecoderConfigurationRecord) into Annex-B `00 00 00 01 [SPS/PPS]`.
    pub fn set_video_sequence_header(&mut self, avcc: &[u8]) {
        if avcc.len() < 7 {
            return;
        }
        self.nal_len_size = ((avcc[4] & 0x03) + 1) as usize;
        let mut out = Vec::with_capacity(128);
        let mut pos = 5usize;

        let num_sps = (avcc[pos] & 0x1F) as usize;
        pos += 1;
        for _ in 0..num_sps {
            if pos + 2 > avcc.len() {
                return;
            }
            let len = u16::from_be_bytes([avcc[pos], avcc[pos + 1]]) as usize;
            pos += 2;
            if pos + len > avcc.len() {
                return;
            }
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            out.extend_from_slice(&avcc[pos..pos + len]);
            pos += len;
        }

        if pos >= avcc.len() {
            self.sps_pps_annexb = out;
            return;
        }
        let num_pps = avcc[pos] as usize;
        pos += 1;
        for _ in 0..num_pps {
            if pos + 2 > avcc.len() {
                break;
            }
            let len = u16::from_be_bytes([avcc[pos], avcc[pos + 1]]) as usize;
            pos += 2;
            if pos + len > avcc.len() {
                break;
            }
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            out.extend_from_slice(&avcc[pos..pos + len]);
            pos += len;
        }
        self.sps_pps_annexb = out;
    }

    pub fn set_audio_codec(&mut self, codec: AudioCodec) {
        self.audio_codec = codec;
    }

    /// Parses 2-byte AAC `AudioSpecificConfig` for ADTS header generation.
    pub fn set_audio_sequence_header(&mut self, asc: &[u8]) {
        if asc.len() < 2 {
            return;
        }
        let obj_type = (asc[0] >> 3) & 0x1F;
        self.aac_profile = obj_type.saturating_sub(1).min(3);
        self.aac_sr_idx = ((asc[0] & 0x07) << 1) | (asc[1] >> 7);
        self.aac_channels = (asc[1] >> 3) & 0x0F;
        self.has_aac_config = true;
    }

    pub fn push_video_frame(
        &mut self,
        frame: &NormalizedVideoFrame,
        drm: &mut DrmManager,
    ) -> Option<TsSegment> {
        let mut completed = None;
        if self.seg_window.should_cut(frame.dts_ms, frame.is_keyframe) && !self.buf.is_empty() {
            completed = Some(self.finalize_segment(frame.dts_ms, drm));
        }
        if self.seg_start_ms.is_none() {
            self.seg_start_ms = Some(frame.dts_ms);
            self.write_pat_pmt();
        }

        let pts90 = frame.pts_ms * 90;
        let dts90 = frame.dts_ms * 90;
        let annexb = self.avcc_to_annexb(&frame.payload, frame.is_keyframe);
        self.write_pes(VIDEO_PID, 0xE0, pts90, dts90, frame.is_keyframe, &annexb);
        completed
    }

    pub fn push_audio_frame(&mut self, dts_ms: u64, payload: &[u8]) {
        if self.seg_start_ms.is_none() || payload.is_empty() {
            return;
        }
        if self.buf.len() >= 8 * 1024 * 1024 {
            self.buf.clear();
            self.write_pat_pmt();
        }
        let pts90 = dts_ms * 90;
        match self.audio_codec {
            AudioCodec::Ac3 | AudioCodec::Eac3 => {
                // AC-3 / E-AC-3 passthrough uses private_stream_1 (0xBD) without ADTS
                self.write_pes(AUDIO_PID, 0xBD, pts90, pts90, false, payload);
            }
            AudioCodec::Mp3 => {
                self.write_pes(AUDIO_PID, 0xC0, pts90, pts90, false, payload);
            }
            _ => {
                if payload.len() >= 2 && payload[0] == 0xFF && (payload[1] & 0xF0) == 0xF0 {
                    self.write_pes(AUDIO_PID, 0xC0, pts90, pts90, false, payload);
                } else {
                    let adts = self.build_adts_frame(payload);
                    self.write_pes(AUDIO_PID, 0xC0, pts90, pts90, false, &adts);
                }
            }
        }
    }

    fn avcc_to_annexb(&self, payload: &[u8], is_keyframe: bool) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + self.sps_pps_annexb.len() + 32);
        // Access Unit Delimiter (AUD)
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x09, 0xF0]);
        if is_keyframe && !self.sps_pps_annexb.is_empty() {
            out.extend_from_slice(&self.sps_pps_annexb);
        }

        // If already Annex-B, append directly
        if payload.starts_with(&[0x00, 0x00, 0x00, 0x01]) || payload.starts_with(&[0x00, 0x00, 0x01]) {
            out.extend_from_slice(payload);
            return out;
        }

        let nls = self.nal_len_size.clamp(1, 4);
        let mut pos = 0usize;
        while pos + nls <= payload.len() {
            let mut nal_len = 0usize;
            for i in 0..nls {
                nal_len = (nal_len << 8) | (payload[pos + i] as usize);
            }
            pos += nls;
            if nal_len == 0 || pos + nal_len > payload.len() {
                break;
            }
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            out.extend_from_slice(&payload[pos..pos + nal_len]);
            pos += nal_len;
        }
        out
    }

    fn build_adts_frame(&self, raw_aac: &[u8]) -> Vec<u8> {
        let frame_len = 7 + raw_aac.len();
        let mut out = Vec::with_capacity(frame_len);
        let profile = self.aac_profile & 0x03;
        let sr_idx = self.aac_sr_idx & 0x0F;
        let ch = self.aac_channels & 0x07;

        out.push(0xFF);
        out.push(0xF1); // MPEG-4, Layer 0, no CRC
        out.push((profile << 6) | (sr_idx << 2) | (ch >> 2));
        out.push(((ch & 0x03) << 6) | (((frame_len >> 11) & 0x03) as u8));
        out.push(((frame_len >> 3) & 0xFF) as u8);
        out.push((((frame_len & 0x07) as u8) << 5) | 0x1F);
        out.push(0xFC);
        out.extend_from_slice(raw_aac);
        out
    }

    fn finalize_segment(&mut self, now_ms: u64, drm: &mut DrmManager) -> TsSegment {
        let start = self.seg_start_ms.unwrap_or(now_ms);
        let dur_sec = now_ms.saturating_sub(start).max(200) as f64 / 1000.0;
        let key_id = drm.prepare_segment_key(self.current_msn);
        let final_ts = if let Some(kid) = key_id {
            drm.encrypt_segment(kid, &self.buf)
                .unwrap_or_else(|_| Bytes::copy_from_slice(&self.buf))
        } else {
            Bytes::copy_from_slice(&self.buf)
        };
        self.buf.clear();
        if self.buf.capacity() > 4 * 1024 * 1024 {
            self.buf = BytesMut::with_capacity(512 * 1024);
        }

        let filename = if self.time_based_naming {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(self.current_msn);
            let ts_val = if now_ms <= self.last_ts_name {
                self.last_ts_name + 1
            } else {
                now_ms
            };
            self.last_ts_name = ts_val;
            format!("{ts_val}.ts")
        } else {
            format!("seg_{}.ts", self.current_msn)
        };

        let seg = TsSegment {
            msn: self.current_msn,
            filename: filename.clone(),
            duration_sec: dur_sec,
            key_id,
            data: final_ts.clone(),
        };

        self.seg_lookup.insert(self.current_msn, final_ts.clone());
        self.name_lookup.insert(filename, final_ts);
        self.segments.push_back(seg.clone());
        while self.segments.len() > self.window_size {
            if let Some(old) = self.segments.pop_front() {
                self.seg_lookup.remove(&old.msn);
                self.name_lookup.remove(&old.filename);
            }
        }

        self.current_msn += 1;
        self.seg_start_ms = Some(now_ms);
        self.write_pat_pmt();
        seg
    }

    pub fn get_segment(&self, msn: u64) -> Option<Bytes> {
        self.seg_lookup.get(&msn).cloned()
    }

    pub fn get_segment_by_name(&self, filename: &str) -> Option<Bytes> {
        if let Some(b) = self.name_lookup.get(filename) {
            return Some(b.clone());
        }
        if let Some(msn_s) = filename.strip_prefix("seg_").and_then(|s| s.strip_suffix(".ts")) {
            if let Ok(msn) = msn_s.parse::<u64>() {
                return self.seg_lookup.get(&msn).cloned();
            }
        }
        None
    }

    pub fn render_playlist(&self, drm: &DrmManager, now_ms: u64, client_ip: &str) -> String {
        let max_seg_sec = self
            .segments
            .iter()
            .map(|s| s.duration_sec.ceil() as u64)
            .max()
            .unwrap_or(0);
        let target_sec = ((self.target_segment_ms as f64 / 1000.0).ceil() as u64)
            .max(max_seg_sec)
            .max(1);
        let media_seq = self.segments.front().map(|s| s.msn).unwrap_or(self.current_msn);

        let mut out = String::with_capacity(1024);
        out.push_str("#EXTM3U\n#EXT-X-VERSION:3\n");
        out.push_str(&format!("#EXT-X-TARGETDURATION:{}\n", target_sec));
        out.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{}\n", media_seq));

        let mut prev_kid: Option<u64> = None;
        for (idx, seg) in self.segments.iter().enumerate() {
            if let Some(kid) = seg.key_id {
                if idx == 0 || prev_kid != Some(kid) {
                    let uri = drm.build_key_uri_ms(kid, now_ms, client_ip);
                    out.push_str(&format!(
                        "#EXT-X-KEY:METHOD=AES-128,URI=\"{}\",IV=0x{:032x}\n",
                        uri, kid
                    ));
                }
                prev_kid = Some(kid);
            }
            out.push_str(&format!("#EXTINF:{:.3},\n", seg.duration_sec));
            out.push_str(&format!("{}\n", seg.filename));
        }

        out
    }

    fn write_pat_pmt(&mut self) {
        // PAT (PID 0x0000)
        let mut pat = [0xFFu8; TS_PACKET_SIZE];
        pat[0] = 0x47;
        pat[1] = 0x40;
        pat[2] = 0x00;
        pat[3] = 0x10 | (self.pat_pmt_cc & 0x0F);
        pat[4] = 0x00; // pointer_field
        let pat_sec = [
            0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01,
            0xE0 | ((PMT_PID >> 8) as u8), (PMT_PID & 0xFF) as u8,
        ];
        pat[5..5 + pat_sec.len()].copy_from_slice(&pat_sec);
        let crc = mpeg2_crc32(&pat_sec);
        pat[5 + pat_sec.len()..5 + pat_sec.len() + 4].copy_from_slice(&crc.to_be_bytes());
        self.buf.extend_from_slice(&pat);

        // PMT (PID 0x1000): H.264 (0x1B) on 0x0100 + AAC (0x0F) on 0x0101
        let mut pmt = [0xFFu8; TS_PACKET_SIZE];
        pmt[0] = 0x47;
        pmt[1] = 0x40 | ((PMT_PID >> 8) as u8);
        pmt[2] = (PMT_PID & 0xFF) as u8;
        pmt[3] = 0x10 | (self.pat_pmt_cc & 0x0F);
        pmt[4] = 0x00;
        let audio_stream_type = match self.audio_codec {
            AudioCodec::Ac3 => 0x81,
            AudioCodec::Eac3 => 0x87,
            AudioCodec::Mp3 => 0x03,
            _ => 0x0F,
        };
        let pmt_sec = [
            0x02, 0xB0, 0x17, 0x00, 0x01, 0xC1, 0x00, 0x00,
            0xE0 | ((VIDEO_PID >> 8) as u8), (VIDEO_PID & 0xFF) as u8,
            0xF0, 0x00,
            0x1B, 0xE0 | ((VIDEO_PID >> 8) as u8), (VIDEO_PID & 0xFF) as u8, 0xF0, 0x00,
            audio_stream_type, 0xE0 | ((AUDIO_PID >> 8) as u8), (AUDIO_PID & 0xFF) as u8, 0xF0, 0x00,
        ];
        pmt[5..5 + pmt_sec.len()].copy_from_slice(&pmt_sec);
        let crc2 = mpeg2_crc32(&pmt_sec);
        pmt[5 + pmt_sec.len()..5 + pmt_sec.len() + 4].copy_from_slice(&crc2.to_be_bytes());
        self.buf.extend_from_slice(&pmt);

        self.pat_pmt_cc = (self.pat_pmt_cc + 1) & 0x0F;
    }

    fn write_pes(
        &mut self,
        pid: u16,
        stream_id: u8,
        pts90: u64,
        dts90: u64,
        is_keyframe: bool,
        payload: &[u8],
    ) {
        let mut pes_hdr = BytesMut::with_capacity(20);
        pes_hdr.extend_from_slice(&[0x00, 0x00, 0x01, stream_id]);
        let has_dts = pts90 != dts90;
        let opt_len = if has_dts { 10 } else { 5 };
        let total_pes_len = payload.len() + 3 + opt_len;
        pes_hdr.put_u16(if total_pes_len > 0xFFFF { 0 } else { total_pes_len as u16 });
        pes_hdr.put_u8(0x80);
        pes_hdr.put_u8(if has_dts { 0xC0 } else { 0x80 });
        pes_hdr.put_u8(opt_len as u8);
        write_ts_pts(&mut pes_hdr, if has_dts { 0x03 } else { 0x02 }, pts90);
        if has_dts {
            write_ts_pts(&mut pes_hdr, 0x01, dts90);
        }

        let mut combined = BytesMut::with_capacity(pes_hdr.len() + payload.len());
        combined.extend_from_slice(&pes_hdr);
        combined.extend_from_slice(payload);

        let mut offset = 0usize;
        let mut first = true;
        while offset < combined.len() {
            let mut pkt = [0xFFu8; TS_PACKET_SIZE];
            let cc = if pid == VIDEO_PID {
                let c = self.video_cc;
                self.video_cc = (self.video_cc + 1) & 0x0F;
                c
            } else {
                let c = self.audio_cc;
                self.audio_cc = (self.audio_cc + 1) & 0x0F;
                c
            };

            pkt[0] = 0x47;
            pkt[1] = ((pid >> 8) as u8) | if first { 0x40 } else { 0x00 };
            pkt[2] = (pid & 0xFF) as u8;

            let mut hdr_pos = 4usize;
            if first && is_keyframe {
                // Adaptation field with Random Access Indicator + 6-byte PCR
                pkt[3] = 0x30 | cc;
                pkt[4] = 7;
                pkt[5] = 0x50;
                write_pcr(&mut pkt[6..12], dts90);
                hdr_pos = 12;
            } else {
                pkt[3] = 0x10 | cc;
            }

            let avail = TS_PACKET_SIZE - hdr_pos;
            let rem = combined.len() - offset;
            if rem >= avail {
                pkt[hdr_pos..].copy_from_slice(&combined[offset..offset + avail]);
                offset += avail;
            } else {
                // Need adaptation field stuffing for short tail packet
                let stuff = avail - rem;
                if hdr_pos == 4 {
                    pkt[3] = 0x30 | cc;
                    if stuff == 1 {
                        pkt[4] = 0;
                    } else {
                        pkt[4] = (stuff - 1) as u8;
                        pkt[5] = 0x00;
                    }
                    pkt[4 + stuff..].copy_from_slice(&combined[offset..]);
                } else {
                    // Already has adaptation field (12 bytes): extend adaptation_field_length
                    let extra = stuff as u8;
                    pkt[4] += extra;
                    pkt[12 + stuff..].copy_from_slice(&combined[offset..]);
                }
                offset = combined.len();
            }

            self.buf.extend_from_slice(&pkt);
            first = false;
        }
    }
}

fn write_ts_pts(out: &mut BytesMut, fb: u8, pts: u64) {
    out.put_u8((fb << 4) | ((((pts >> 30) & 0x07) << 1) as u8) | 1);
    let mid = (((pts >> 15) & 0x7FFF) << 1) | 1;
    out.put_u16(mid as u16);
    let low = ((pts & 0x7FFF) << 1) | 1;
    out.put_u16(low as u16);
}

fn write_pcr(dst: &mut [u8], pcr: u64) {
    dst[0] = (pcr >> 25) as u8;
    dst[1] = (pcr >> 17) as u8;
    dst[2] = (pcr >> 9) as u8;
    dst[3] = (pcr >> 1) as u8;
    dst[4] = ((pcr << 7) as u8) | 0x7E;
    dst[5] = 0x00;
}

fn mpeg2_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ 0x04C1_1DB7;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}
