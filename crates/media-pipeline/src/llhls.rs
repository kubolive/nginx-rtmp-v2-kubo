//! Low-Latency HLS (LL-HLS) & fMP4 RAM Muxer (`master_ll.m3u8`, `init.mp4`, `.m4s`).
//! - Generates real ISO BMFF `init.mp4` (`ftyp`/`moov`/`mvex`) + `moof`/`mdat` fragments.
//! - Stores clear `init.mp4` and clear full segments in RAM for shared reuse with MPEG-DASH.
//! - Supports on-the-fly `SAMPLE-AES` (`cbcs`) encryption when DRM is enabled.
//! - Supports blocking playlist reload (`_HLS_msn` & `_HLS_part`) via `tokio::sync::Notify`.

use crate::drm::{DrmConfig, DrmManager};
use crate::fmp4::{
    build_init_mp4_av, build_init_mp4_protected, build_media_fragment_av,
    encrypt_fragment_sample_aes_cbcs, AudioConfig, AudioSample, Fmp4Sample, ProtectionScheme,
};
use crate::normalizer::{NormalizedVideoFrame, SoftSegmentWindow};
use bytes::Bytes;
use rtmp_protocol::{AudioCodec, VideoCodec};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::{Notify, RwLock};

#[derive(Debug, Clone)]
pub struct LlHlsPart {
    pub msn: u64,
    pub part_index: u32,
    pub duration_sec: f64,
    pub independent: bool,
    pub data: Bytes,
}

#[derive(Debug, Clone)]
pub struct LlHlsSegment {
    pub msn: u64,
    pub duration_sec: f64,
    pub unix_start_sec: u64,
    pub base_dts_ms: u64,
    pub key_id: Option<u64>,
    pub dash_kid: [u8; 16],
    pub parts: Vec<LlHlsPart>,
    /// Clear ISO BMFF `moof` + `mdat` fragment (shared with MPEG-DASH)
    pub full_data: Bytes,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlHlsConfig {
    pub target_segment_ms: u64,
    pub part_target_ms: u64,
    pub window_size: usize,
    #[serde(default = "default_time_naming")]
    pub time_based_naming: bool,
}

fn default_time_naming() -> bool {
    true
}

impl Default for LlHlsConfig {
    fn default() -> Self {
        Self {
            target_segment_ms: 4000,
            part_target_ms: 333,
            window_size: 6,
            time_based_naming: true,
        }
    }
}

pub struct LlHlsMuxer {
    pub app: String,
    pub stream: String,
    pub config: LlHlsConfig,
    pub drm: DrmManager,
    pub init_mp4: Bytes,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub audio_cfg: Option<AudioConfig>,
    video_seq: Vec<u8>,
    part_audio: Vec<AudioSample>,
    seg_audio: Vec<AudioSample>,
    seg_window: SoftSegmentWindow,
    current_msn: u64,
    current_part_idx: u32,
    pub part_start_ms: Option<u64>,
    seg_start_ms: Option<u64>,
    last_video_dts_ms: Option<u64>,
    part_has_keyframe: bool,
    part_samples: Vec<Fmp4Sample>,
    seg_samples: Vec<Fmp4Sample>,
    current_parts: Vec<LlHlsPart>,
    segments: VecDeque<LlHlsSegment>,
    part_lookup: HashMap<(u64, u32), (Bytes, Option<u64>)>,
    seg_lookup: HashMap<u64, (Bytes, Option<u64>)>,
    dash_kid_lookup: HashMap<u64, [u8; 16]>,
    notify: Arc<Notify>,
}

impl LlHlsMuxer {
    pub fn new(app: impl Into<String>, stream: impl Into<String>, config: LlHlsConfig) -> Self {
        let app_s = app.into();
        let stream_s = stream.into();
        let target_ms = config.target_segment_ms;
        let init_mp4 = build_init_mp4_av(VideoCodec::H264, 1920, 1080, &[], None, None);
        Self {
            drm: DrmManager::new(app_s.clone(), stream_s.clone(), DrmConfig::default()),
            app: app_s,
            stream: stream_s,
            config,
            init_mp4,
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            audio_cfg: None,
            video_seq: Vec::new(),
            part_audio: Vec::new(),
            seg_audio: Vec::new(),
            seg_window: SoftSegmentWindow::new(target_ms),
            current_msn: 1,
            current_part_idx: 0,
            part_start_ms: None,
            seg_start_ms: None,
            last_video_dts_ms: None,
            part_has_keyframe: false,
            part_samples: Vec::with_capacity(16),
            seg_samples: Vec::with_capacity(128),
            current_parts: Vec::new(),
            segments: VecDeque::with_capacity(16),
            part_lookup: HashMap::new(),
            seg_lookup: HashMap::new(),
            dash_kid_lookup: HashMap::new(),
            notify: Arc::new(Notify::new()),
        }
    }

    pub fn set_sequence_header(&mut self, codec: VideoCodec, width: u32, height: u32, seq: &[u8]) {
        self.codec = codec;
        self.width = width;
        self.height = height;
        self.video_seq = seq.to_vec();
        self.rebuild_init();
    }

    /// Sets the audio sequence header (`AudioSpecificConfig`, `OpusHead`, `dac3`/`dec3`) so `init.mp4` carries an audio track.
    pub fn set_audio_sequence_header(&mut self, asc: &[u8]) {
        self.set_audio_sequence_header_with_codec(AudioCodec::Aac, asc);
    }

    pub fn set_audio_sequence_header_with_codec(&mut self, codec: AudioCodec, asc: &[u8]) {
        if let Some(cfg) = AudioConfig::from_codec(codec, asc) {
            if self.audio_cfg.as_ref() != Some(&cfg) {
                self.audio_cfg = Some(cfg);
                self.rebuild_init();
            }
        }
    }

    fn rebuild_init(&mut self) {
        self.init_mp4 = build_init_mp4_av(
            self.codec,
            self.width,
            self.height,
            &self.video_seq,
            None,
            self.audio_cfg.as_ref(),
        );
    }

    /// Queues a raw AAC access unit; it is muxed into the next part/segment.
    pub fn push_audio_frame(&mut self, dts_ms: u64, payload: &[u8]) {
        if self.audio_cfg.is_none() || payload.is_empty() {
            return;
        }
        // Strip ADTS header if the publisher sent ADTS-framed AAC
        let raw = if payload.len() > 7 && payload[0] == 0xFF && (payload[1] & 0xF0) == 0xF0 {
            &payload[7..]
        } else {
            payload
        };
        let sample = AudioSample { dts_ms, data: Bytes::copy_from_slice(raw) };
        if self.part_audio.len() >= 256 {
            self.part_audio.drain(..64);
        }
        if self.seg_audio.len() >= 1024 {
            self.seg_audio.drain(..256);
        }
        self.part_audio.push(sample.clone());
        self.seg_audio.push(sample);
    }

    pub fn notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    pub fn current_msn(&self) -> u64 {
        self.current_msn
    }

    pub fn current_part(&self) -> u32 {
        self.current_part_idx
    }

    pub fn segments_snapshot(&self) -> Vec<LlHlsSegment> {
        self.segments.iter().cloned().collect()
    }

    pub fn push_video_frame(
        &mut self,
        frame: &NormalizedVideoFrame,
        unix_now_sec: u64,
    ) -> Option<LlHlsSegment> {
        let mut finalized_seg = None;

        if self.seg_window.should_cut(frame.dts_ms, frame.is_keyframe) && !self.part_samples.is_empty()
        {
            self.finalize_current_part(frame.dts_ms);
            finalized_seg = self.finalize_current_segment(unix_now_sec);
        } else if let Some(p_start) = self.part_start_ms {
            let elapsed = frame.dts_ms.saturating_sub(p_start);
            if elapsed >= self.config.part_target_ms && !self.part_samples.is_empty() {
                self.finalize_current_part(frame.dts_ms);
            }
        }

        if self.part_start_ms.is_none() {
            self.part_start_ms = Some(frame.dts_ms);
            self.part_has_keyframe = false;
        }
        if self.seg_start_ms.is_none() {
            self.seg_start_ms = Some(frame.dts_ms);
        }
        if frame.is_keyframe {
            self.part_has_keyframe = true;
        }

        if let Some(prev_dts) = self.last_video_dts_ms {
            let delta = frame.dts_ms.saturating_sub(prev_dts).clamp(1, 2000) as u32;
            if let Some(last) = self.part_samples.last_mut() {
                last.duration_ms = delta;
            }
            if let Some(last) = self.seg_samples.last_mut() {
                last.duration_ms = delta;
            }
        }
        self.last_video_dts_ms = Some(frame.dts_ms);

        let sample = Fmp4Sample {
            duration_ms: 33,
            is_keyframe: frame.is_keyframe,
            is_bframe: frame.cts_ms > 0,
            cts_offset: frame.cts_ms as i32,
            data: frame.payload.clone(),
        };
        self.part_samples.push(sample.clone());
        self.seg_samples.push(sample);

        finalized_seg
    }

    fn finalize_current_part(&mut self, now_ms: u64) {
        let start_ms = self.part_start_ms.unwrap_or(now_ms);
        let dur_ms = now_ms.saturating_sub(start_ms).max(40);
        let samples = std::mem::take(&mut self.part_samples);
        let audio = std::mem::take(&mut self.part_audio);
        let rate = self.audio_cfg.as_ref().map(|a| a.sample_rate).unwrap_or(0);
        let seq = (self.current_msn as u32) * 100 + self.current_part_idx + 1;
        let data = build_media_fragment_av(seq, start_ms, &samples, &audio, rate);

        let part = LlHlsPart {
            msn: self.current_msn,
            part_index: self.current_part_idx,
            duration_sec: dur_ms as f64 / 1000.0,
            independent: self.part_has_keyframe,
            data: data.clone(),
        };

        let key_id = self.drm.current_key_id();
        self.part_lookup
            .insert((self.current_msn, self.current_part_idx), (data, key_id));
        self.current_parts.push(part);
        self.current_part_idx += 1;
        self.part_start_ms = Some(now_ms);
        self.part_has_keyframe = false;
        self.notify.notify_waiters();
    }

    fn finalize_current_segment(&mut self, unix_now_sec: u64) -> Option<LlHlsSegment> {
        if self.current_parts.is_empty() {
            return None;
        }
        let parts = std::mem::take(&mut self.current_parts);
        let total_dur: f64 = parts.iter().map(|p| p.duration_sec).sum();
        let samples = std::mem::take(&mut self.seg_samples);
        let audio = std::mem::take(&mut self.seg_audio);
        let rate = self.audio_cfg.as_ref().map(|a| a.sample_rate).unwrap_or(0);
        let base_dts = self.seg_start_ms.take().unwrap_or(0);

        // Keep full fMP4 segment clear in RAM for DASH reuse
        let full_data = build_media_fragment_av(self.current_msn as u32, base_dts, &samples, &audio, rate);
        let key_id = self.drm.prepare_segment_key(self.current_msn);
        let dash_kid = self.drm.prepare_dash_segment_key();

        let seg = LlHlsSegment {
            msn: self.current_msn,
            duration_sec: total_dur,
            unix_start_sec: unix_now_sec,
            base_dts_ms: base_dts,
            key_id,
            dash_kid,
            parts,
            full_data: full_data.clone(),
        };

        self.seg_lookup.insert(self.current_msn, (full_data, key_id));
        self.dash_kid_lookup.insert(self.current_msn, dash_kid);
        self.segments.push_back(seg.clone());

        // RFC 8216bis 6.2.6: only retain partial segments for the latest 3 full segments
        if self.segments.len() > 3 {
            let cutoff_idx = self.segments.len() - 3;
            for old_seg in self.segments.iter_mut().take(cutoff_idx) {
                if !old_seg.parts.is_empty() {
                    for p in old_seg.parts.drain(..) {
                        self.part_lookup.remove(&(old_seg.msn, p.part_index));
                    }
                    old_seg.parts.shrink_to_fit();
                }
            }
        }

        while self.segments.len() > self.config.window_size {
            if let Some(evicted) = self.segments.pop_front() {
                self.seg_lookup.remove(&evicted.msn);
                self.dash_kid_lookup.remove(&evicted.msn);
                for p in &evicted.parts {
                    self.part_lookup.remove(&(evicted.msn, p.part_index));
                }
            }
        }

        self.current_msn += 1;
        self.current_part_idx = 0;
        self.notify.notify_waiters();
        Some(seg)
    }

    pub fn has_msn_part(&self, msn: u64, part: Option<u32>) -> bool {
        if self.current_msn > msn {
            return true;
        }
        if self.current_msn == msn {
            if let Some(p) = part {
                return self.current_part_idx > p;
            }
            return !self.current_parts.is_empty();
        }
        false
    }

    /// Serves `init.mp4` (clear; segments & parts use RFC 8216 `METHOD=AES-128`).
    pub fn serve_init_mp4(&self) -> Bytes {
        self.init_mp4.clone()
    }

    /// Serves full fMP4 segment (encrypted on-the-fly with AES-128-CBC + PKCS#7 if DRM enabled).
    pub fn get_segment(&self, msn: u64) -> Option<Bytes> {
        let (clear, key_id) = self.seg_lookup.get(&msn)?;
        if let Some(kid) = key_id {
            if self.drm.config.enabled {
                return Some(self.drm.encrypt_segment(*kid, clear).unwrap_or_else(|_| clear.clone()));
            }
        }
        Some(clear.clone())
    }

    /// Serves clear full fMP4 segment for MPEG-DASH.
    pub fn get_clear_segment(&self, msn: u64) -> Option<Bytes> {
        self.seg_lookup.get(&msn).map(|(b, _)| b.clone())
    }

    pub fn get_dash_segment_kid(&self, msn: u64) -> [u8; 16] {
        self.dash_kid_lookup.get(&msn).copied().unwrap_or(self.drm.dash_kid)
    }

    pub fn get_part(&self, msn: u64, part: u32) -> Option<Bytes> {
        let (clear, key_id) = self.part_lookup.get(&(msn, part))?;
        if let Some(kid) = key_id {
            if self.drm.config.enabled {
                return Some(self.drm.encrypt_segment(*kid, clear).unwrap_or_else(|_| clear.clone()));
            }
        }
        Some(clear.clone())
    }

    pub fn render_playlist(&self, now_ms: u64, client_ip: &str) -> String {
        let max_seg_sec = self
            .segments
            .iter()
            .map(|s| s.duration_sec.ceil() as u64)
            .max()
            .unwrap_or(0);
        let target_sec = ((self.config.target_segment_ms as f64 / 1000.0).ceil() as u64)
            .max(max_seg_sec)
            .max(1);
        let part_target_sec = self.config.part_target_ms as f64 / 1000.0;
        let part_hold_back = part_target_sec * 3.0;
        let media_seq = self.segments.front().map(|s| s.msn).unwrap_or(self.current_msn);

        let mut out = String::with_capacity(2048);
        out.push_str("#EXTM3U\n");
        out.push_str("#EXT-X-VERSION:9\n");
        out.push_str(&format!("#EXT-X-TARGETDURATION:{}\n", target_sec.max(1)));
        out.push_str(&format!(
            "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK={:.3},CAN-SKIP-UNTIL={:.1}\n",
            part_hold_back,
            (target_sec * 6) as f64
        ));
        out.push_str(&format!("#EXT-X-PART-INF:PART-TARGET={:.3}\n", part_target_sec));
        out.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{}\n", media_seq));
        out.push_str("#EXT-X-MAP:URI=\"init.mp4\"\n");

        let mut prev_key_id: Option<u64> = None;
        for (idx, seg) in self.segments.iter().enumerate() {
            if let Some(kid) = seg.key_id {
                if idx == 0 || prev_key_id != Some(kid) {
                    let uri = self.drm.build_key_uri_ms(kid, now_ms, client_ip);
                    out.push_str(&format!(
                        "#EXT-X-KEY:METHOD=AES-128,URI=\"{}\",IV=0x{:032x}\n",
                        uri, kid
                    ));
                }
                prev_key_id = Some(kid);
            }
            for p in &seg.parts {
                let indep = if p.independent { ",INDEPENDENT=YES" } else { "" };
                out.push_str(&format!(
                    "#EXT-X-PART:DURATION={:.3},URI=\"seg_{}.part{}.m4s\"{}\n",
                    p.duration_sec, p.msn, p.part_index, indep
                ));
            }
            out.push_str(&format!("#EXTINF:{:.3},\n", seg.duration_sec));
            out.push_str(&format!("seg_{}.m4s\n", seg.msn));
        }

        if !self.current_parts.is_empty() || self.drm.config.enabled {
            if let Some(kid) = self.drm.current_key_id() {
                if prev_key_id != Some(kid) {
                    let uri = self.drm.build_key_uri_ms(kid, now_ms, client_ip);
                    out.push_str(&format!(
                        "#EXT-X-KEY:METHOD=AES-128,URI=\"{}\",IV=0x{:032x}\n",
                        uri, kid
                    ));
                }
            }
        }

        for p in &self.current_parts {
            let indep = if p.independent { ",INDEPENDENT=YES" } else { "" };
            out.push_str(&format!(
                "#EXT-X-PART:DURATION={:.3},URI=\"seg_{}.part{}.m4s\"{}\n",
                p.duration_sec, p.msn, p.part_index, indep
            ));
        }

        out.push_str(&format!(
            "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"seg_{}.part{}.m4s\"\n",
            self.current_msn, self.current_part_idx
        ));

        out
    }

    /// Renders a standard HLS v7 fMP4 playlist (`fmp4.m3u8`) without LL-HLS partial segments or blocking reload.
    pub fn render_fmp4_playlist(&self, now_ms: u64, client_ip: &str) -> String {
        let mut target_sec = ((self.config.target_segment_ms as f64) / 1000.0).ceil() as u64;
        for seg in &self.segments {
            let s = seg.duration_sec.ceil() as u64;
            if s > target_sec {
                target_sec = s;
            }
        }
        let media_seq = self
            .segments
            .front()
            .map(|s| s.msn)
            .unwrap_or(self.current_msn);

        let mut out = String::with_capacity(2048);
        out.push_str("#EXTM3U\n");
        out.push_str("#EXT-X-VERSION:7\n");
        out.push_str(&format!("#EXT-X-TARGETDURATION:{}\n", target_sec.max(1)));
        out.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{media_seq}\n"));
        out.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
        out.push_str("#EXT-X-MAP:URI=\"init.mp4\"\n");

        let mut prev_key_id: Option<u64> = None;
        for seg in &self.segments {
            if self.drm.config.enabled {
                if let Some(kid) = seg.key_id {
                    if prev_key_id != Some(kid) {
                        let uri = self.drm.build_key_uri_ms(kid, now_ms, client_ip);
                        out.push_str(&format!(
                            "#EXT-X-KEY:METHOD=AES-128,URI=\"{}\",IV=0x{:032x}\n",
                            uri, kid
                        ));
                        prev_key_id = Some(kid);
                    }
                }
            }
            out.push_str(&format!("#EXTINF:{:.3},\n", seg.duration_sec));
            out.push_str(&format!("seg_{}.m4s\n", seg.msn));
        }

        out
    }

    pub fn estimated_gop_ms(&self) -> f64 {
        self.seg_window.estimated_gop_ms
    }
}

pub async fn await_llhls_playlist(
    muxer: &Arc<RwLock<LlHlsMuxer>>,
    msn: Option<u64>,
    part: Option<u32>,
    timeout_ms: u64,
    now_ms: u64,
    client_ip: &str,
) -> String {
    if let Some(req_msn) = msn {
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(timeout_ms);
        loop {
            let notify = {
                let guard = muxer.read().await;
                if guard.has_msn_part(req_msn, part) {
                    return guard.render_playlist(now_ms, client_ip);
                }
                guard.notifier()
            };
            let notified = notify.notified();
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                break;
            }
        }
    }
    muxer.read().await.render_playlist(now_ms, client_ip)
}
