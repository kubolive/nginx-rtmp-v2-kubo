//! Hourly Matroska (`.mkv`) + Binary Index (`.idx`) DVR & Timeshift Engine.
//! - Writes playable EBML `.mkv` files per hour: `<data_dir>/dvr/{app}/{stream}/{YYYY}/{MM}/{DD}/{YYYY-MM-DD}_{HH}-00-00.mkv`
//! - Writes compact 33-byte binary `.idx` records per GOP for instant RAM recovery (`recover_from_disk()`).
//! - Serves DVR Catchup VOD (`index_{start}_{stop}.m3u8`), Timeshift Live (`index_{offset_sec}.m3u8`),
//!   and on-the-fly fMP4 archive fragments (`/archive/{app}/{stream}/gop_{gop_seq}.m4s`).

use crate::drm::DrmManager;
use crate::fmp4::{build_media_fragment_av, AudioSample, Fmp4Sample};
use crate::router::unix_now_ms;
use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const IDX_RECORD_SIZE: usize = 33;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DvrConfig {
    pub enabled: bool,
    pub primary_dir: Option<PathBuf>,
    pub backup_dir: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
    pub cache_max_mb: usize,
    pub retention_hours: u64,
    pub max_disk_gb: f64,
    pub timeshift_window_gops: usize,
}

impl Default for DvrConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            primary_dir: None,
            backup_dir: None,
            cache_dir: None,
            cache_max_mb: 256,
            retention_hours: 72,
            max_disk_gb: 100.0,
            timeshift_window_gops: 24,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GopEntry {
    pub gop_seq: u64,
    pub start_epoch_ms: u64,
    pub duration_ms: u32,
    pub byte_offset: u64,
    pub byte_len: u32,
    pub discontinuity: bool,
    pub mkv_path: PathBuf,
}

pub struct DvrEngine {
    pub app: String,
    pub stream: String,
    pub data_dir: PathBuf,
    pub config: DvrConfig,
    pub audio_sample_rate: u32,
    /// Ordered by `start_epoch_ms`
    timeline: BTreeMap<u64, GopEntry>,
    seq_index: HashMap<u64, u64>,
    next_gop_seq: u64,
    current_hour_key: Option<(i32, u32, u32, u32)>,
    current_mkv_path: Option<PathBuf>,
    current_mkv_file: Option<File>,
    current_idx_file: Option<File>,
    current_backup_mkv_file: Option<File>,
    current_backup_idx_file: Option<File>,
    current_mkv_offset: u64,
    last_gop_end_ms: Option<u64>,
    ram_cache: std::collections::HashMap<u64, Bytes>,
    ram_cache_order: std::collections::VecDeque<u64>,
    ram_cache_bytes: usize,
    last_ram_cache_access_ms: u64,
}

impl DvrEngine {
    pub fn new(app: impl Into<String>, stream: impl Into<String>, data_dir: PathBuf) -> Self {
        Self {
            app: app.into(),
            stream: stream.into(),
            data_dir,
            config: DvrConfig::default(),
            audio_sample_rate: 48_000,
            timeline: BTreeMap::new(),
            seq_index: HashMap::new(),
            next_gop_seq: 1,
            current_hour_key: None,
            current_mkv_path: None,
            current_mkv_file: None,
            current_idx_file: None,
            current_backup_mkv_file: None,
            current_backup_idx_file: None,
            current_mkv_offset: 0,
            last_gop_end_ms: None,
            ram_cache: std::collections::HashMap::new(),
            ram_cache_order: std::collections::VecDeque::new(),
            ram_cache_bytes: 0,
            last_ram_cache_access_ms: 0,
        }
    }

    pub fn base_stream_dir(&self) -> PathBuf {
        let root = self
            .config
            .primary_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("dvr"));
        root.join(&self.app).join(&self.stream)
    }

    pub fn backup_stream_dir(&self) -> Option<PathBuf> {
        self.config
            .backup_dir
            .as_ref()
            .map(|b| b.join(&self.app).join(&self.stream))
    }

    /// Writes a completed GOP as an EBML `Cluster` into the hourly `.mkv` file
    /// and appends its 33-byte binary record into the `.idx` file (plus backup_dir mirror if configured).
    pub fn write_gop(&mut self, start_epoch_ms: u64, duration_ms: u32, samples: &[Fmp4Sample]) {
        self.write_gop_av(start_epoch_ms, duration_ms, samples, &[]);
    }

    pub fn write_gop_av(
        &mut self,
        start_epoch_ms: u64,
        duration_ms: u32,
        samples: &[Fmp4Sample],
        audio: &[AudioSample],
    ) {
        self.write_gop_av_ex(start_epoch_ms, duration_ms, samples, audio, None);
    }

    pub fn write_gop_av_ex(
        &mut self,
        start_epoch_ms: u64,
        duration_ms: u32,
        samples: &[Fmp4Sample],
        audio: &[AudioSample],
        explicit_discontinuity: Option<bool>,
    ) {
        if !self.config.enabled || samples.is_empty() {
            return;
        }
        let hour_key = epoch_ms_to_utc_ymdh(start_epoch_ms);
        if self.current_hour_key != Some(hour_key) {
            let _ = self.rotate_hourly_files(hour_key);
        }

        let gop_seq = self.next_gop_seq;
        self.next_gop_seq += 1;

        let discontinuity = explicit_discontinuity.unwrap_or_else(|| {
            self.last_gop_end_ms
                .map(|prev_end| start_epoch_ms.saturating_sub(prev_end) > 500)
                .unwrap_or(false)
        });
        self.last_gop_end_ms = Some(start_epoch_ms + duration_ms as u64);

        let cluster = build_ebml_cluster_av(start_epoch_ms, samples, audio);
        let byte_offset = self.current_mkv_offset;
        let byte_len = cluster.len() as u32;

        if let Some(mkv) = &mut self.current_mkv_file {
            if mkv.write_all(&cluster).is_ok() {
                let _ = mkv.flush();
                self.current_mkv_offset += byte_len as u64;
            }
        }
        if let Some(b_mkv) = &mut self.current_backup_mkv_file {
            let _ = b_mkv.write_all(&cluster);
            let _ = b_mkv.flush();
        }

        let rec = encode_idx_record(
            gop_seq,
            start_epoch_ms,
            duration_ms,
            byte_offset,
            byte_len,
            discontinuity,
        );
        if let Some(idx) = &mut self.current_idx_file {
            let _ = idx.write_all(&rec);
            let _ = idx.flush();
        }
        if let Some(b_idx) = &mut self.current_backup_idx_file {
            let _ = b_idx.write_all(&rec);
            let _ = b_idx.flush();
        }

        if let Some(mkv_path) = &self.current_mkv_path {
            let entry = GopEntry {
                gop_seq,
                start_epoch_ms,
                duration_ms,
                byte_offset,
                byte_len,
                discontinuity,
                mkv_path: mkv_path.clone(),
            };
            self.seq_index.insert(gop_seq, start_epoch_ms);
            self.timeline.insert(start_epoch_ms, entry);
        }
    }

    fn rotate_hourly_files(&mut self, (y, m, d, h): (i32, u32, u32, u32)) -> std::io::Result<()> {
        let dir = self
            .base_stream_dir()
            .join(format!("{y:04}"))
            .join(format!("{m:02}"))
            .join(format!("{d:02}"));
        std::fs::create_dir_all(&dir)?;

        let stem = format!("{y:04}-{m:02}-{d:02}_{h:02}-00-00");
        let mkv_path = dir.join(format!("{stem}.mkv"));
        let idx_path = dir.join(format!("{stem}.idx"));

        let mkv_exists = mkv_path.exists() && std::fs::metadata(&mkv_path)?.len() > 0;
        let mut mkv = OpenOptions::new().create(true).append(true).open(&mkv_path)?;
        if !mkv_exists {
            let hdr = build_ebml_mkv_header();
            mkv.write_all(&hdr)?;
            mkv.flush()?;
            self.current_mkv_offset = hdr.len() as u64;
        } else {
            self.current_mkv_offset = std::fs::metadata(&mkv_path)?.len();
        }

        let idx = OpenOptions::new().create(true).append(true).open(&idx_path)?;

        // Mirror to backup_dir if configured
        self.current_backup_mkv_file = None;
        self.current_backup_idx_file = None;
        if let Some(b_root) = self.backup_stream_dir() {
            let b_dir = b_root
                .join(format!("{y:04}"))
                .join(format!("{m:02}"))
                .join(format!("{d:02}"));
            if std::fs::create_dir_all(&b_dir).is_ok() {
                let b_mkv_path = b_dir.join(format!("{stem}.mkv"));
                let b_idx_path = b_dir.join(format!("{stem}.idx"));
                let b_exists = b_mkv_path.exists()
                    && std::fs::metadata(&b_mkv_path).map(|m| m.len() > 0).unwrap_or(false);
                if let Ok(mut b_mkv) = OpenOptions::new().create(true).append(true).open(&b_mkv_path) {
                    if !b_exists {
                        let _ = b_mkv.write_all(&build_ebml_mkv_header());
                        let _ = b_mkv.flush();
                    }
                    self.current_backup_mkv_file = Some(b_mkv);
                }
                if let Ok(b_idx) = OpenOptions::new().create(true).append(true).open(&b_idx_path) {
                    self.current_backup_idx_file = Some(b_idx);
                }
            }
        }

        self.current_hour_key = Some((y, m, d, h));
        self.current_mkv_path = Some(mkv_path);
        self.current_mkv_file = Some(mkv);
        self.current_idx_file = Some(idx);
        Ok(())
    }

    /// Recovers timeline from compact `.idx` files on disk without reading `.mkv` media bytes.
    pub fn recover_from_disk(&mut self) -> usize {
        self.timeline.clear();
        self.seq_index.clear();
        let root = self.base_stream_dir();
        let mut idx_files = Vec::new();
        if root.exists() {
            collect_idx_files(&root, &mut idx_files);
        }
        if idx_files.is_empty() {
            if let Some(b_root) = self.backup_stream_dir() {
                if b_root.exists() {
                    collect_idx_files(&b_root, &mut idx_files);
                }
            }
        }
        if idx_files.is_empty() {
            return 0;
        }
        idx_files.sort();

        let mut raw_entries: Vec<GopEntry> = Vec::new();
        for idx_path in idx_files {
            let mkv_path = idx_path.with_extension("mkv");
            if let Ok(bytes) = std::fs::read(&idx_path) {
                for chunk in bytes.chunks_exact(IDX_RECORD_SIZE) {
                    if let Some(entry) = decode_idx_record(chunk, mkv_path.clone()) {
                        raw_entries.push(entry);
                    }
                }
            }
        }
        raw_entries.sort_by_key(|e| e.gop_seq);

        let mut max_seq = 0u64;
        let mut prev_opt: Option<GopEntry> = None;
        for mut entry in raw_entries {
            if let Some(prev) = &prev_opt {
                if entry.gop_seq == prev.gop_seq + 1 && entry.mkv_path == prev.mkv_path {
                    let expected_start = prev.start_epoch_ms + prev.duration_ms as u64;
                    let overlap = entry.start_epoch_ms + 200 < expected_start;
                    let batch_jump = entry.start_epoch_ms > expected_start + 2_000
                        && entry.start_epoch_ms < expected_start + 10_000;
                    if overlap || batch_jump {
                        entry.start_epoch_ms = expected_start;
                        entry.discontinuity = false;
                    } else if entry.start_epoch_ms.saturating_sub(expected_start) <= 500 {
                        entry.discontinuity = false;
                    }
                }
            }
            max_seq = max_seq.max(entry.gop_seq);
            self.seq_index.insert(entry.gop_seq, entry.start_epoch_ms);
            self.timeline.insert(entry.start_epoch_ms, entry.clone());
            prev_opt = Some(entry);
        }
        self.next_gop_seq = max_seq + 1;
        self.timeline.len()
    }

    pub fn gop_count(&self) -> usize {
        self.timeline.len()
    }

    pub fn is_empty(&self) -> bool {
        self.timeline.is_empty()
    }

    /// Safely closes open handles, clears RAM timeline/cache, and deletes primary/backup/cache files for this stream.
    pub fn purge_all(&mut self) {
        self.current_mkv_file = None;
        self.current_idx_file = None;
        self.current_backup_mkv_file = None;
        self.current_backup_idx_file = None;
        self.current_hour_key = None;
        self.current_mkv_path = None;
        self.current_mkv_offset = 0;
        self.last_gop_end_ms = None;

        self.timeline.clear();
        self.seq_index.clear();
        self.ram_cache.clear();
        self.ram_cache_order.clear();
        self.ram_cache_bytes = 0;

        let primary = self.base_stream_dir();
        if primary.exists() {
            let _ = std::fs::remove_dir_all(&primary);
        }
        if let Some(backup) = self.backup_stream_dir() {
            if backup.exists() {
                let _ = std::fs::remove_dir_all(&backup);
            }
        }
        if let Some(c_dir) = &self.config.cache_dir {
            let prefix = format!("{}_{}_gop_", self.app, self.stream);
            if let Ok(rd) = std::fs::read_dir(c_dir) {
                for ent in rd.flatten() {
                    if let Some(name) = ent.file_name().to_str() {
                        if name.starts_with(&prefix) && name.ends_with(".m4s") {
                            let _ = std::fs::remove_file(ent.path());
                        }
                    }
                }
            }
        }
    }

    pub fn time_bounds_sec(&self) -> Option<(u64, u64)> {
        let first = self.timeline.values().next()?;
        let last = self.timeline.values().next_back()?;
        Some((
            first.start_epoch_ms / 1000,
            (last.start_epoch_ms + last.duration_ms as u64) / 1000,
        ))
    }

    /// DVR Catchup VOD/EVENT (`GET /dvr/{app}/{stream}/index_{start}_{stop}.m3u8`).
    /// Accepts epoch seconds or milliseconds (auto-normalized: < 10_000_000_000 => seconds).
    pub fn build_vod_playlist(&self, start_raw: u64, stop_raw: u64) -> Option<String> {
        self.build_vod_playlist_at(start_raw, stop_raw, u64::MAX)
    }

    pub fn build_vod_playlist_at(&self, start_raw: u64, stop_raw: u64, now_ms: u64) -> Option<String> {
        self.build_vod_playlist_with_drm(start_raw, stop_raw, now_ms, None)
    }

    pub fn build_vod_playlist_with_drm(
        &self,
        start_raw: u64,
        stop_raw: u64,
        now_ms: u64,
        drm: Option<(&DrmManager, &str)>,
    ) -> Option<String> {
        if self.timeline.is_empty() {
            return None;
        }
        let start_ms = if start_raw < 10_000_000_000 { start_raw * 1000 } else { start_raw };
        let stop_ms = if stop_raw < 10_000_000_000 { stop_raw * 1000 } else { stop_raw };
        if stop_ms < start_ms {
            return None;
        }

        let is_live_catchup = self.config.enabled && stop_ms > now_ms;

        // Snap back to nearest IDR keyframe at or before start_ms
        let effective_start = self
            .timeline
            .range(..=start_ms)
            .next_back()
            .map(|(k, _)| *k)
            .unwrap_or(start_ms);

        let matched: Vec<&GopEntry> = self
            .timeline
            .range(effective_start..=stop_ms.min(now_ms))
            .map(|(_, v)| v)
            .collect();

        if matched.is_empty() {
            return None;
        }

        let max_dur = matched
            .iter()
            .map(|g| ((g.duration_ms as f64) / 1000.0).ceil() as u64)
            .max()
            .unwrap_or(4)
            .max(1);

        let mut out = String::with_capacity(1024);
        out.push_str("#EXTM3U\n#EXT-X-VERSION:7\n");
        out.push_str(if is_live_catchup {
            "#EXT-X-PLAYLIST-TYPE:EVENT\n"
        } else {
            "#EXT-X-PLAYLIST-TYPE:VOD\n"
        });
        out.push_str(&format!("#EXT-X-TARGETDURATION:{max_dur}\n"));
        out.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{}\n", matched[0].gop_seq));
        out.push_str(&format!("#EXT-X-MAP:URI=\"/archive/{}/{}/init.mp4\"\n", self.app, self.stream));

        let mut prev_end: Option<u64> = None;
        let mut last_kid: Option<u64> = None;
        for g in matched {
            let gap = prev_end
                .map(|pe| g.start_epoch_ms.saturating_sub(pe) > 500)
                .unwrap_or(false);
            if g.discontinuity || gap {
                out.push_str("#EXT-X-DISCONTINUITY\n");
                last_kid = None;
            }
            if let Some((mgr, client_ip)) = drm {
                if mgr.config.enabled {
                    let kid = mgr.dvr_key_slot_for_epoch(g.start_epoch_ms);
                    if last_kid != Some(kid) {
                        let uri = mgr.build_key_uri_ms(kid, now_ms, client_ip);
                        out.push_str(&format!("#EXT-X-KEY:METHOD=AES-128,URI=\"{uri}\",IV=0x{kid:032x}\n"));
                        last_kid = Some(kid);
                    }
                }
            }
            out.push_str(&format!("#EXT-X-PROGRAM-DATE-TIME:{}\n", format_iso8601_utc(g.start_epoch_ms)));
            out.push_str(&format!("#EXTINF:{:.3},\n", g.duration_ms as f64 / 1000.0));
            out.push_str(&format!("/archive/{}/{}/seg_{}_{:08}.m4s\n", self.app, self.stream, g.start_epoch_ms / 1000, g.gop_seq));
            prev_end = Some(g.start_epoch_ms + g.duration_ms as u64);
        }

        if !is_live_catchup {
            out.push_str("#EXT-X-ENDLIST\n");
        }
        Some(out)
    }

    /// Unified Live DVR / Timeshift Sliding Window (`?dvr=<seconds>` & `/timeshift/.../index_<sec>.m3u8`),
    /// anchored at `T_latest_segment` (`[T_latest - window_sec, T_latest]`) with optional `?_HLS_skip=YES`.
    pub fn build_live_dvr_playlist(&self, now_ms: u64, window_sec: u64) -> Option<String> {
        self.build_live_dvr_playlist_opts(now_ms, window_sec, false)
    }

    pub fn build_live_dvr_playlist_opts(
        &self,
        now_ms: u64,
        window_sec: u64,
        delta_skip: bool,
    ) -> Option<String> {
        self.build_live_dvr_playlist_with_drm(now_ms, window_sec, delta_skip, None)
    }

    pub fn build_live_dvr_playlist_with_drm(
        &self,
        now_ms: u64,
        window_sec: u64,
        delta_skip: bool,
        drm: Option<(&DrmManager, &str)>,
    ) -> Option<String> {
        if self.timeline.is_empty() {
            return None;
        }
        let anchor_ms = self.timeline.keys().next_back().copied().unwrap_or(now_ms);
        let start_ms = anchor_ms.saturating_sub(window_sec.max(10) * 1000);
        let matched: Vec<&GopEntry> = self.timeline.range(start_ms..=anchor_ms).map(|(_, v)| v).collect();
        if matched.is_empty() {
            return None;
        }
        let mut pl = self.render_sliding_window_playlist(&matched, delta_skip, now_ms, drm);
        if !self.config.enabled {
            pl.push_str("#EXT-X-ENDLIST\n");
        }
        Some(pl)
    }

    fn render_sliding_window_playlist(
        &self,
        window: &[&GopEntry],
        delta_skip: bool,
        now_ms: u64,
        drm: Option<(&DrmManager, &str)>,
    ) -> String {
        let max_dur = window
            .iter()
            .map(|g| ((g.duration_ms as f64) / 1000.0).ceil() as u64)
            .max()
            .unwrap_or(4)
            .max(1);

        let first_seq = window[0].gop_seq;
        let base_disc_seq = self
            .timeline
            .values()
            .take_while(|g| g.gop_seq < first_seq)
            .filter(|g| g.discontinuity)
            .count() as u64;

        let keep_tail = 10usize;
        let can_skip = delta_skip && window.len() > keep_tail + 2;
        let skip_count = if can_skip { window.len() - keep_tail } else { 0 };
        let skipped_disc = if skip_count > 0 {
            window[..skip_count].iter().filter(|g| g.discontinuity).count() as u64
        } else {
            0
        };
        let disc_seq = base_disc_seq + skipped_disc;
        let can_skip_until = (max_dur * 6).max(24);
        let hold_back = (max_dur * 3).max(6);

        let mut out = String::with_capacity(2048);
        out.push_str(if can_skip { "#EXTM3U\n#EXT-X-VERSION:9\n" } else { "#EXTM3U\n#EXT-X-VERSION:7\n" });
        out.push_str(&format!("#EXT-X-TARGETDURATION:{max_dur}\n"));
        out.push_str(&format!(
            "#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL={can_skip_until}.0,CAN-SKIP-DATERANGES=YES,HOLD-BACK={hold_back}.0\n"
        ));
        out.push_str(&format!("#EXT-X-START:TIME-OFFSET=-{hold_back}.0,PRECISE=NO\n"));
        out.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{first_seq}\n"));
        out.push_str(&format!("#EXT-X-DISCONTINUITY-SEQUENCE:{disc_seq}\n"));
        if skip_count > 0 {
            out.push_str(&format!("#EXT-X-SKIP:SKIPPED-SEGMENTS={skip_count}\n"));
        }
        out.push_str(&format!("#EXT-X-MAP:URI=\"/archive/{}/{}/init.mp4\"\n", self.app, self.stream));

        let mut last_kid: Option<u64> = None;
        for g in &window[skip_count..] {
            if g.discontinuity {
                out.push_str("#EXT-X-DISCONTINUITY\n");
                out.push_str(&format!("#EXT-X-MAP:URI=\"/archive/{}/{}/init.mp4\"\n", self.app, self.stream));
                last_kid = None;
            }
            if let Some((mgr, client_ip)) = drm {
                if mgr.config.enabled {
                    let kid = mgr.dvr_key_slot_for_epoch(g.start_epoch_ms);
                    if last_kid != Some(kid) {
                        let uri = mgr.build_key_uri_ms(kid, now_ms, client_ip);
                        out.push_str(&format!("#EXT-X-KEY:METHOD=AES-128,URI=\"{uri}\",IV=0x{kid:032x}\n"));
                        last_kid = Some(kid);
                    }
                }
            }
            out.push_str(&format!("#EXT-X-PROGRAM-DATE-TIME:{}\n", format_iso8601_utc(g.start_epoch_ms)));
            out.push_str(&format!("#EXTINF:{:.3},\n", g.duration_ms as f64 / 1000.0));
            out.push_str(&format!("/archive/{}/{}/seg_{}_{:08}.m4s\n", self.app, self.stream, g.start_epoch_ms / 1000, g.gop_seq));
        }
        out
    }

    /// Unified Timeshift alias calling `build_live_dvr_playlist_opts`.
    pub fn build_timeshift_playlist(&self, now_ms: u64, window_sec: u64) -> Option<String> {
        self.build_live_dvr_playlist_opts(now_ms, window_sec, false)
    }

    /// Reads a GOP Cluster from `.mkv` via `.idx` offset and encrypts on-the-fly with deterministic DVR DRM if enabled.
    pub fn read_archive_gop_fmp4_with_drm(&mut self, gop_seq: u64, drm: Option<&DrmManager>) -> Option<Bytes> {
        let clear = self.read_archive_gop_fmp4(gop_seq)?;
        if let Some(mgr) = drm {
            if mgr.config.enabled {
                if let Some(&start_ms) = self.seq_index.get(&gop_seq) {
                    let kid = mgr.dvr_key_slot_for_epoch(start_ms);
                    if let Ok(enc) = mgr.encrypt_segment(kid, &clear) {
                        return Some(enc);
                    }
                }
            }
        }
        Some(clear)
    }

    /// Reads a GOP Cluster from `.mkv` via `.idx` offset (with RAM/Disk cache + backup_dir fallback)
    /// and packages it on-the-fly as fMP4 (`moof`+`mdat`).
    pub fn read_archive_gop_fmp4(&mut self, gop_seq: u64) -> Option<Bytes> {
        if self.timeline.is_empty() {
            return None;
        }
        if let Some(cached) = self.ram_cache.get(&gop_seq).cloned() {
            self.last_ram_cache_access_ms = unix_now_ms();
            return Some(cached);
        }
        if let Some(c_dir) = &self.config.cache_dir {
            let c_path = c_dir.join(format!("{}_{}_gop_{}.m4s", self.app, self.stream, gop_seq));
            if let Ok(bytes) = std::fs::read(&c_path) {
                let b = Bytes::from(bytes);
                self.insert_ram_cache(gop_seq, b.clone());
                return Some(b);
            }
        }

        let start_ms = *self.seq_index.get(&gop_seq)?;
        let entry = self.timeline.get(&start_ms)?.clone();
        let mut f = File::open(&entry.mkv_path).or_else(|_| {
            // Fallback to backup_dir if primary .mkv is missing
            let b_root = self.backup_stream_dir().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no backup"))?;
            let (y, m, d, h) = epoch_ms_to_utc_ymdh(entry.start_epoch_ms);
            let b_path = b_root
                .join(format!("{y:04}"))
                .join(format!("{m:02}"))
                .join(format!("{d:02}"))
                .join(format!("{y:04}-{m:02}-{d:02}_{h:02}-00-00.mkv"));
            File::open(b_path)
        }).ok()?;
        f.seek(SeekFrom::Start(entry.byte_offset)).ok()?;
        let mut cluster_buf = vec![0u8; entry.byte_len as usize];
        f.read_exact(&mut cluster_buf).ok()?;

        let first_epoch_ms = self.timeline.keys().next().copied().unwrap_or(entry.start_epoch_ms);
        let rel_dts_ms = entry.start_epoch_ms.saturating_sub(first_epoch_ms);
        let (samples, audio_samples) =
            parse_ebml_cluster_frames_av(&cluster_buf, rel_dts_ms, entry.duration_ms);

        if samples.is_empty() {
            return None;
        }
        let frag = build_media_fragment_av(
            gop_seq as u32,
            rel_dts_ms,
            &samples,
            &audio_samples,
            self.audio_sample_rate,
        );
        self.insert_ram_cache(gop_seq, frag.clone());
        if let Some(c_dir) = &self.config.cache_dir {
            let _ = std::fs::create_dir_all(c_dir);
            let c_path = c_dir.join(format!("{}_{}_gop_{}.m4s", self.app, self.stream, gop_seq));
            let _ = std::fs::write(c_path, &frag);
        }
        Some(frag)
    }

    pub fn clear_ram_cache(&mut self) {
        self.ram_cache.clear();
        self.ram_cache.shrink_to_fit();
        self.ram_cache_order.clear();
        self.ram_cache_order.shrink_to_fit();
        self.ram_cache_bytes = 0;
    }

    fn insert_ram_cache(&mut self, gop_seq: u64, data: Bytes) {
        let max_bytes = self.config.cache_max_mb * 1024 * 1024;
        if max_bytes == 0 {
            return;
        }
        self.last_ram_cache_access_ms = unix_now_ms();
        self.ram_cache_bytes += data.len();
        self.ram_cache.insert(gop_seq, data);
        self.ram_cache_order.push_back(gop_seq);
        while self.ram_cache_bytes > max_bytes {
            if let Some(old_seq) = self.ram_cache_order.pop_front() {
                if let Some(old_data) = self.ram_cache.remove(&old_seq) {
                    self.ram_cache_bytes = self.ram_cache_bytes.saturating_sub(old_data.len());
                }
            } else {
                break;
            }
        }
    }

    /// Directory-based Garbage Collector: deletes oldest `{DD}` / `{HH}` folders when exceeding
    /// `retention_hours` or `max_disk_gb`.
    pub fn run_gc(&mut self, now_ms: u64) -> usize {
        let retention_ms = self.config.retention_hours * 3600 * 1000;
        let cutoff_ms = now_ms.saturating_sub(retention_ms);
        let mut removed = 0usize;

        // 0. Evict idle RAM segment cache if untouched for > 5 minutes
        if !self.ram_cache.is_empty()
            && (self.last_ram_cache_access_ms == 0
                || now_ms.saturating_sub(self.last_ram_cache_access_ms) > 300_000)
        {
            self.clear_ram_cache();
        }

        // 1. Prune expired entries from RAM timeline
        let expired_keys: Vec<u64> = self
            .timeline
            .range(..cutoff_ms)
            .map(|(k, _)| *k)
            .collect();
        for k in expired_keys {
            if let Some(e) = self.timeline.remove(&k) {
                self.seq_index.remove(&e.gop_seq);
            }
        }

        // 2. Prune oldest day directories if disk usage exceeds max_disk_gb
        let root = self.base_stream_dir();
        let max_bytes = (self.config.max_disk_gb * 1024.0 * 1024.0 * 1024.0) as u64;
        let mut total_bytes = dir_size_bytes(&root);
        if total_bytes > max_bytes {
            let mut day_dirs = collect_day_dirs(&root);
            day_dirs.sort();
            for d in day_dirs {
                if total_bytes <= max_bytes {
                    break;
                }
                let sz = dir_size_bytes(&d);
                if std::fs::remove_dir_all(&d).is_ok() {
                    total_bytes = total_bytes.saturating_sub(sz);
                    removed += 1;
                }
            }
        }
        removed
    }
}

pub fn parse_dvr_index_filename(filename: &str) -> Option<(u64, u64)> {
    let inner = filename.strip_prefix("index_")?.strip_suffix(".m3u8")?;
    let mut parts = inner.split('_');
    let start: u64 = parts.next()?.parse().ok()?;
    let stop: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || stop < start {
        return None;
    }
    Some((start, stop))
}

pub fn parse_timeshift_filename(filename: &str) -> Option<u64> {
    if let Some(inner) = filename.strip_prefix("timeshift_rel-").and_then(|s| s.strip_suffix(".m3u8")) {
        return inner.parse::<u64>().ok();
    }
    let inner = filename.strip_prefix("index_")?.strip_suffix(".m3u8")?;
    if inner.contains('_') {
        return None;
    }
    inner.parse::<u64>().ok()
}

pub fn parse_archive_segment_seq(filename: &str) -> Option<u64> {
    if let Some(inner) = filename.strip_prefix("seg_").and_then(|s| s.strip_suffix(".m4s")) {
        if let Some((_, seq_s)) = inner.split_once('_') {
            return seq_s.parse::<u64>().ok();
        }
    }
    filename
        .strip_prefix("gop_")
        .and_then(|s| s.strip_suffix(".m4s"))
        .and_then(|s| s.parse::<u64>().ok())
}

pub fn format_iso8601_utc(epoch_ms: u64) -> String {
    let total_sec = epoch_ms / 1000;
    let ms = epoch_ms % 1000;
    let (y, m, d, h) = epoch_ms_to_utc_ymdh(epoch_ms);
    let min = (total_sec % 3600) / 60;
    let sec = total_sec % 60;
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{sec:02}.{ms:03}Z")
}

// --- EBML / Matroska Helpers ---

fn write_vint_size(out: &mut BytesMut, val: usize) {
    if val < 0x7F {
        out.put_u8(0x80 | (val as u8));
    } else if val < 0x3FFF {
        out.put_u16(0x4000 | (val as u16));
    } else if val < 0x1F_FFFF {
        let v = 0x20_0000 | (val as u32);
        out.put_u8(((v >> 16) & 0xFF) as u8);
        out.put_u8(((v >> 8) & 0xFF) as u8);
        out.put_u8((v & 0xFF) as u8);
    } else {
        out.put_u32(0x1000_0000 | (val as u32));
    }
}

fn build_ebml_mkv_header() -> Vec<u8> {
    let mut out = BytesMut::with_capacity(128);
    // EBML Header (0x1A45DFA3)
    let mut ebml_body = BytesMut::new();
    ebml_body.extend_from_slice(&[0x42, 0x86, 0x81, 0x01]); // EBMLVersion = 1
    ebml_body.extend_from_slice(&[0x42, 0xF7, 0x81, 0x01]); // EBMLReadVersion = 1
    ebml_body.extend_from_slice(&[0x42, 0xF2, 0x81, 0x04]); // MaxIDLength = 4
    ebml_body.extend_from_slice(&[0x42, 0xF3, 0x81, 0x08]); // MaxSizeLength = 8
    ebml_body.extend_from_slice(&[0x42, 0x82, 0x88]);
    ebml_body.extend_from_slice(b"matroska");
    ebml_body.extend_from_slice(&[0x42, 0x87, 0x81, 0x04]); // DocTypeVersion = 4
    ebml_body.extend_from_slice(&[0x42, 0x85, 0x81, 0x02]); // DocTypeReadVersion = 2

    out.extend_from_slice(&[0x1A, 0x45, 0xDF, 0xA3]);
    write_vint_size(&mut out, ebml_body.len());
    out.extend_from_slice(&ebml_body);

    // Segment (0x18538067) with unknown size (0x01FFFFFFFFFFFFFF) for live append & seek
    out.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);

    // Tracks (0x1654AE6B) -> TrackEntry (0xAE) for Track 1 Video
    let mut track_entry = BytesMut::new();
    track_entry.extend_from_slice(&[0xD7, 0x81, 0x01]); // TrackNumber = 1
    track_entry.extend_from_slice(&[0x73, 0xC5, 0x81, 0x01]); // TrackUID = 1
    track_entry.extend_from_slice(&[0x83, 0x81, 0x01]); // TrackType = 1 (Video)
    track_entry.extend_from_slice(&[0x86, 0x8F]);
    track_entry.extend_from_slice(b"V_MPEG4/ISO/AVC");

    let mut tracks_body = BytesMut::new();
    tracks_body.put_u8(0xAE);
    write_vint_size(&mut tracks_body, track_entry.len());
    tracks_body.extend_from_slice(&track_entry);

    out.extend_from_slice(&[0x16, 0x54, 0xAE, 0x6B]);
    write_vint_size(&mut out, tracks_body.len());
    out.extend_from_slice(&tracks_body);

    out.to_vec()
}

fn build_ebml_cluster_av(
    cluster_timecode_ms: u64,
    samples: &[Fmp4Sample],
    audio: &[AudioSample],
) -> Vec<u8> {
    let mut body = BytesMut::with_capacity(8192);
    // Cluster Timecode (0xE7)
    body.put_u8(0xE7);
    body.put_u8(0x88); // 8-byte uint
    body.put_u64(cluster_timecode_ms);

    for s in samples {
        // SimpleBlock (0xA3): track(0x81=video) + cts_offset(i16) + flags(0x80 if keyframe) + payload
        let block_len = 4 + s.data.len();
        body.put_u8(0xA3);
        write_vint_size(&mut body, block_len);
        body.put_u8(0x81); // Track 1 (Video)
        let cts16 = s.cts_offset.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        body.put_i16(cts16);
        body.put_u8(if s.is_keyframe { 0x80 } else { 0x00 });
        body.extend_from_slice(&s.data);
    }

    let base_audio_dts = audio.first().map(|a| a.dts_ms).unwrap_or(0);
    for a in audio {
        // SimpleBlock (0xA3): track(0x82=audio) + rel_dts(i16) + flags(0x80) + payload
        let block_len = 4 + a.data.len();
        body.put_u8(0xA3);
        write_vint_size(&mut body, block_len);
        body.put_u8(0x82); // Track 2 (Audio)
        let rel_dts = a
            .dts_ms
            .saturating_sub(base_audio_dts)
            .min(i16::MAX as u64) as i16;
        body.put_i16(rel_dts);
        body.put_u8(0x80);
        body.extend_from_slice(&a.data);
    }

    let mut out = BytesMut::with_capacity(8 + body.len());
    out.extend_from_slice(&[0x1F, 0x43, 0xB6, 0x75]);
    write_vint_size(&mut out, body.len());
    out.extend_from_slice(&body);
    out.to_vec()
}

fn parse_ebml_cluster_frames_av(
    cluster: &[u8],
    base_dts_ms: u64,
    total_duration_ms: u32,
) -> (Vec<Fmp4Sample>, Vec<AudioSample>) {
    let mut raw_video = Vec::new();
    let mut audio = Vec::new();
    let mut pos = 0usize;
    if cluster.len() < 16 || &cluster[0..4] != &[0x1F, 0x43, 0xB6, 0x75] {
        return (Vec::new(), audio);
    }
    pos += 4;
    let (_, sz_len) = read_vint(&cluster[pos..]);
    pos += sz_len;
    if pos + 10 <= cluster.len() && cluster[pos] == 0xE7 && cluster[pos + 1] == 0x88 {
        pos += 10;
    }
    while pos < cluster.len() {
        if cluster[pos] != 0xA3 {
            break;
        }
        pos += 1;
        let (blk_len, len_bytes) = read_vint(&cluster[pos..]);
        pos += len_bytes;
        if blk_len < 4 || pos + blk_len > cluster.len() {
            break;
        }
        let track = cluster[pos];
        let ts16 = i16::from_be_bytes([cluster[pos + 1], cluster[pos + 2]]);
        let is_kf = (cluster[pos + 3] & 0x80) != 0;
        let payload = Bytes::copy_from_slice(&cluster[pos + 4..pos + blk_len]);
        if track == 0x82 {
            audio.push(AudioSample {
                dts_ms: base_dts_ms + (ts16.max(0) as u64),
                data: payload,
            });
        } else {
            raw_video.push((is_kf, ts16 as i32, payload));
        }
        pos += blk_len;
    }

    let count = raw_video.len().max(1) as u32;
    let base_dur = (total_duration_ms / count).max(1);
    let rem = total_duration_ms % count;
    let video = raw_video
        .into_iter()
        .enumerate()
        .map(|(i, (is_kf, cts, payload))| {
            let dur = if (i as u32) < rem { base_dur + 1 } else { base_dur };
            Fmp4Sample {
                duration_ms: dur,
                is_keyframe: i == 0 || is_kf,
                is_bframe: cts > 0,
                cts_offset: cts,
                data: payload,
            }
        })
        .collect();

    (video, audio)
}

fn read_vint(b: &[u8]) -> (usize, usize) {
    if b.is_empty() {
        return (0, 0);
    }
    let first = b[0];
    let len = first.leading_zeros() as usize + 1;
    if len > 4 || len > b.len() {
        return (0, 1);
    }
    let mask = 0xFFu8 >> len;
    let mut val = (first & mask) as usize;
    for i in 1..len {
        val = (val << 8) | (b[i] as usize);
    }
    (val, len)
}

fn encode_idx_record(
    gop_seq: u64,
    start_epoch_ms: u64,
    duration_ms: u32,
    byte_offset: u64,
    byte_len: u32,
    discontinuity: bool,
) -> [u8; IDX_RECORD_SIZE] {
    let mut buf = [0u8; IDX_RECORD_SIZE];
    buf[0..8].copy_from_slice(&gop_seq.to_le_bytes());
    buf[8..16].copy_from_slice(&start_epoch_ms.to_le_bytes());
    buf[16..20].copy_from_slice(&duration_ms.to_le_bytes());
    buf[20..28].copy_from_slice(&byte_offset.to_le_bytes());
    buf[28..32].copy_from_slice(&byte_len.to_le_bytes());
    buf[32] = if discontinuity { 1 } else { 0 };
    buf
}

fn decode_idx_record(b: &[u8], mkv_path: PathBuf) -> Option<GopEntry> {
    if b.len() < IDX_RECORD_SIZE {
        return None;
    }
    Some(GopEntry {
        gop_seq: u64::from_le_bytes(b[0..8].try_into().ok()?),
        start_epoch_ms: u64::from_le_bytes(b[8..16].try_into().ok()?),
        duration_ms: u32::from_le_bytes(b[16..20].try_into().ok()?),
        byte_offset: u64::from_le_bytes(b[20..28].try_into().ok()?),
        byte_len: u32::from_le_bytes(b[28..32].try_into().ok()?),
        discontinuity: b[32] != 0,
        mkv_path,
    })
}

fn epoch_ms_to_utc_ymdh(epoch_ms: u64) -> (i32, u32, u32, u32) {
    let secs = (epoch_ms / 1000) as i64;
    let days = secs.div_euclid(86400);
    let rem_secs = secs.rem_euclid(86400) as u32;
    let hour = rem_secs / 3600;

    // Howard Hinnant civil_from_days
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i32 + (era as i32) * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d, hour)
}

fn collect_idx_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                collect_idx_files(&p, out);
            } else if p.extension().and_then(|s| s.to_str()) == Some("idx") {
                out.push(p);
            }
        }
    }
}

fn collect_day_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(years) = std::fs::read_dir(dir) {
        for y in years.flatten() {
            if y.path().is_dir() {
                if let Ok(months) = std::fs::read_dir(y.path()) {
                    for m in months.flatten() {
                        if m.path().is_dir() {
                            if let Ok(days) = std::fs::read_dir(m.path()) {
                                for d in days.flatten() {
                                    if d.path().is_dir() {
                                        out.push(d.path());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                total += dir_size_bytes(&p);
            } else if let Ok(meta) = e.metadata() {
                total += meta.len();
            }
        }
    }
    total
}
