use crate::abr::{generate_master_playlist_with_file, infer_abr_group, AbrRendition};
use crate::drm::{load_or_create_master_secret, DrmConfig, KeyStorageMode};
use crate::dvr::{DvrConfig, DvrEngine};
use crate::flv::{encode_flv_tag, flv_stream_header, GopCache};
use crate::fmp4::{AudioSample, Fmp4Sample};
use crate::llhls::{LlHlsConfig, LlHlsMuxer};
use crate::mpegts::MpegTsMuxer;
use crate::normalizer::BFrameNormalizer;
use crate::relay::{RelayConfig, RelayStatusEntry};
use bytes::Bytes;
use dashmap::DashMap;
use rtmp_protocol::{
    AudioCodec, ErtmpPacketType, MediaFrame, PublisherRegistry, RawRtmpMessage, StreamKey,
    VideoCodec,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, RwLock};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamTelemetry {
    pub app: String,
    pub stream: String,
    pub publisher_session_id: u64,
    pub video_codec: String,
    pub audio_codec: String,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub bitrate_kbps: u64,
    pub viewers_flv: u64,
    pub viewers_hls: u64,
    pub gop_interval_ms: f64,
    pub bframe_delay_ms: u32,
    pub bframes_detected: u64,
    pub dvr_start_epoch: Option<u64>,
    pub dvr_end_epoch: Option<u64>,
    pub dvr_segments: usize,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

pub struct StreamContext {
    pub key: StreamKey,
    pub publisher_session_id: AtomicU64,
    pub flv_tx: broadcast::Sender<Bytes>,
    pub rtmp_tx: broadcast::Sender<RawRtmpMessage>,
    pub raw_video_seq: RwLock<Option<RawRtmpMessage>>,
    pub raw_audio_seq: RwLock<Option<RawRtmpMessage>>,
    pub gop_cache: RwLock<GopCache>,
    pub normalizer: RwLock<BFrameNormalizer>,
    pub mpegts: Arc<RwLock<MpegTsMuxer>>,
    pub llhls: Arc<RwLock<LlHlsMuxer>>,
    pub dvr: Arc<RwLock<DvrEngine>>,
    pub video_seq_header: RwLock<Bytes>,
    pub gop_samples: RwLock<Vec<Fmp4Sample>>,
    pub gop_audio_samples: RwLock<Vec<AudioSample>>,
    pub gop_start_epoch_ms: AtomicU64,
    pub gop_start_pts_ms: AtomicU64,
    pub dvr_anchor_wall_ms: AtomicU64,
    pub dvr_anchor_dts_ms: AtomicU64,
    pub dvr_pending_disc: std::sync::atomic::AtomicBool,
    pub video_codec: RwLock<VideoCodec>,
    pub audio_codec: RwLock<AudioCodec>,
    pub width: AtomicU64,
    pub height: AtomicU64,
    pub fps_window_start_ms: AtomicU64,
    pub fps_window_frames: AtomicU64,
    pub measured_fps_x10: AtomicU64,
    pub rate_window_start_ms: AtomicU64,
    pub rate_window_bytes: AtomicU64,
    pub measured_kbps: AtomicU64,
    pub viewers_flv: AtomicU64,
    pub viewers_hls: AtomicU64,
    pub hls_clients: DashMap<String, u64>,
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
    pub last_frame_ms: AtomicU64,
    pub started_at_epoch: u64,
}

impl StreamContext {
    pub fn new(
        key: StreamKey,
        publisher_session_id: u64,
        llhls_cfg: LlHlsConfig,
        data_dir: PathBuf,
        drm_cfg: DrmConfig,
        dvr_cfg: DvrConfig,
    ) -> Self {
        let (flv_tx, _) = broadcast::channel(512);
        let (rtmp_tx, _) = broadcast::channel(512);
        let now = unix_now_sec();

        let mut llhls = LlHlsMuxer::new(&key.app, &key.name, llhls_cfg.clone());
        llhls.drm.config = drm_cfg;
        llhls.drm.config.key_dir = Some(data_dir.clone());

        let mut mpegts = MpegTsMuxer::new(&key.app, &key.name, llhls_cfg.target_segment_ms, llhls_cfg.window_size);
        mpegts.time_based_naming = llhls_cfg.time_based_naming;

        let mut dvr = DvrEngine::new(&key.app, &key.name, data_dir);
        dvr.config = dvr_cfg;
        dvr.recover_from_disk();

        Self {
            llhls: Arc::new(RwLock::new(llhls)),
            mpegts: Arc::new(RwLock::new(mpegts)),
            dvr: Arc::new(RwLock::new(dvr)),
            key,
            publisher_session_id: AtomicU64::new(publisher_session_id),
            flv_tx,
            rtmp_tx,
            raw_video_seq: RwLock::new(None),
            raw_audio_seq: RwLock::new(None),
            gop_cache: RwLock::new(GopCache::new(600)),
            normalizer: RwLock::new(BFrameNormalizer::new()),
            video_seq_header: RwLock::new(Bytes::new()),
            gop_samples: RwLock::new(Vec::with_capacity(128)),
            gop_audio_samples: RwLock::new(Vec::with_capacity(256)),
            gop_start_epoch_ms: AtomicU64::new(0),
            gop_start_pts_ms: AtomicU64::new(0),
            dvr_anchor_wall_ms: AtomicU64::new(0),
            dvr_anchor_dts_ms: AtomicU64::new(0),
            dvr_pending_disc: std::sync::atomic::AtomicBool::new(false),
            video_codec: RwLock::new(VideoCodec::H264),
            audio_codec: RwLock::new(AudioCodec::Aac),
            width: AtomicU64::new(0),
            height: AtomicU64::new(0),
            fps_window_start_ms: AtomicU64::new(unix_now_ms()),
            fps_window_frames: AtomicU64::new(0),
            measured_fps_x10: AtomicU64::new(0),
            rate_window_start_ms: AtomicU64::new(unix_now_ms()),
            rate_window_bytes: AtomicU64::new(0),
            measured_kbps: AtomicU64::new(0),
            viewers_flv: AtomicU64::new(0),
            viewers_hls: AtomicU64::new(0),
            hls_clients: DashMap::new(),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            last_frame_ms: AtomicU64::new(unix_now_ms()),
            started_at_epoch: now,
        }
    }

    pub fn touch_hls_viewer(&self, client_ip: &str) {
        let now = unix_now_sec();
        self.hls_clients.insert(client_ip.to_string(), now);
        self.hls_clients.retain(|_, &mut ts| now.saturating_sub(ts) <= 15);
        self.viewers_hls.store(self.hls_clients.len() as u64, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtmpWatchdogConfig {
    /// Max time (ms) allowed for handshake + initial connect/publish/play before disconnecting.
    pub connect_timeout_ms: u64,
    /// Max idle time (ms) with no RTMP packets before disconnecting & cleaning up session.
    pub idle_timeout_ms: u64,
}

impl Default for RtmpWatchdogConfig {
    fn default() -> Self {
        Self {
            connect_timeout_ms: 10_000,
            idle_timeout_ms: 15_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub name: String,
    #[serde(default)]
    pub dvr_enabled: Option<bool>,
    #[serde(default)]
    pub drm_enabled: Option<bool>,
    #[serde(default)]
    pub clearkey_enabled: Option<bool>,
    #[serde(default)]
    pub allow_publish_ips: Vec<String>,
    #[serde(default)]
    pub publish_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppsRegistryConfig {
    #[serde(default)]
    pub strict_allowlist: bool,
    #[serde(default)]
    pub apps: Vec<AppConfig>,
}

pub struct MediaPipeline {
    pub streams: DashMap<String, Arc<StreamContext>>,
    pub publisher_registry: PublisherRegistry,
    pub abr_groups: DashMap<String, Vec<AbrRendition>>,
    pub total_bytes_in: AtomicU64,
    pub total_bytes_out: AtomicU64,
    pub kicked_sessions: DashMap<u64, String>,
    pub data_dir: PathBuf,
    pub default_drm: RwLock<DrmConfig>,
    pub default_dvr: RwLock<DvrConfig>,
    pub default_hls: RwLock<LlHlsConfig>,
    pub rtmp_watchdog: RwLock<RtmpWatchdogConfig>,
    pub relay_config: RwLock<RelayConfig>,
    pub relay_statuses: DashMap<String, RelayStatusEntry>,
    pub apps_config: RwLock<AppsRegistryConfig>,
}

impl Default for MediaPipeline {
    fn default() -> Self {
        Self::new(None)
    }
}

impl MediaPipeline {
    pub fn new(dvr_dir: Option<PathBuf>) -> Self {
        let data_dir = dvr_dir.unwrap_or_else(|| PathBuf::from("/var/lib/ngx-rtmp-rs"));
        let mut default_drm = std::fs::read_to_string(data_dir.join("drm_config.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<DrmConfig>(&s).ok())
            .unwrap_or_default();
        default_drm.key_dir = Some(data_dir.clone());
        default_drm.master_secret = load_or_create_master_secret(&data_dir);
        let dvr_cfg_path = data_dir.join("dvr_config.json");
        let loaded_dvr = std::fs::read_to_string(&dvr_cfg_path)
            .ok()
            .and_then(|s| serde_json::from_str::<DvrConfig>(&s).ok())
            .unwrap_or_default();
        let hls_cfg_path = data_dir.join("hls_config.json");
        let loaded_hls = std::fs::read_to_string(&hls_cfg_path)
            .ok()
            .and_then(|s| serde_json::from_str::<LlHlsConfig>(&s).ok())
            .unwrap_or_default();
        let loaded_rtmp = std::fs::read_to_string(data_dir.join("rtmp_config.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<RtmpWatchdogConfig>(&s).ok())
            .unwrap_or_default();
        let loaded_relay = std::fs::read_to_string(data_dir.join("relay_config.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<RelayConfig>(&s).ok())
            .unwrap_or_default();
        let loaded_apps = std::fs::read_to_string(data_dir.join("apps_config.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<AppsRegistryConfig>(&s).ok())
            .unwrap_or_default();
        Self {
            streams: DashMap::new(),
            publisher_registry: PublisherRegistry::new(),
            abr_groups: DashMap::new(),
            total_bytes_in: AtomicU64::new(0),
            total_bytes_out: AtomicU64::new(0),
            kicked_sessions: DashMap::new(),
            data_dir,
            default_drm: RwLock::new(default_drm),
            default_dvr: RwLock::new(loaded_dvr),
            default_hls: RwLock::new(loaded_hls),
            rtmp_watchdog: RwLock::new(loaded_rtmp),
            relay_config: RwLock::new(loaded_relay),
            relay_statuses: DashMap::new(),
            apps_config: RwLock::new(loaded_apps),
        }
    }

    pub async fn update_hls_config(&self, mut new_cfg: LlHlsConfig) {
        new_cfg.target_segment_ms = new_cfg.target_segment_ms.clamp(1000, 60_000);
        new_cfg.window_size = new_cfg.window_size.clamp(3, 60);
        new_cfg.part_target_ms = new_cfg.part_target_ms.clamp(100, 2000);
        {
            let mut g = self.default_hls.write().await;
            *g = new_cfg.clone();
        }
        let _ = std::fs::create_dir_all(&self.data_dir);
        if let Ok(json) = serde_json::to_string_pretty(&new_cfg) {
            let _ = std::fs::write(self.data_dir.join("hls_config.json"), json);
        }
        for entry in self.streams.iter() {
            entry.value().mpegts.write().await.update_config(
                new_cfg.target_segment_ms,
                new_cfg.window_size,
                new_cfg.time_based_naming,
            );
            entry.value().llhls.write().await.config = new_cfg.clone();
        }
    }

    pub async fn update_rtmp_watchdog(&self, connect_timeout_ms: u64, idle_timeout_ms: u64) {
        let cfg = {
            let mut g = self.rtmp_watchdog.write().await;
            g.connect_timeout_ms = connect_timeout_ms.max(1000);
            g.idle_timeout_ms = idle_timeout_ms.max(2000);
            g.clone()
        };
        let _ = std::fs::create_dir_all(&self.data_dir);
        if let Ok(json) = serde_json::to_string_pretty(&cfg) {
            let _ = std::fs::write(self.data_dir.join("rtmp_config.json"), json);
        }
    }

    pub async fn update_relay_config(&self, cfg: RelayConfig) {
        {
            let mut g = self.relay_config.write().await;
            *g = cfg.clone();
        }
        let _ = std::fs::create_dir_all(&self.data_dir);
        if let Ok(json) = serde_json::to_string_pretty(&cfg) {
            let _ = std::fs::write(self.data_dir.join("relay_config.json"), json);
        }
    }

    pub fn on_publish_stop(&self, key: &StreamKey, session_id: u64) {
        self.kicked_sessions.remove(&session_id);
        self.publisher_registry.unregister_if_match(key, session_id);
        let full = key.full_path();
        let mut removed = false;
        if let Some(ctx) = self.streams.get(&full) {
            if ctx.publisher_session_id.load(Ordering::Relaxed) == session_id {
                drop(ctx);
                self.streams.remove(&full);
                removed = true;
            }
        }
        if removed {
            let group = format!("{}/{}", key.app, infer_abr_group(&key.name));
            let mut empty_group = false;
            if let Some(mut entry) = self.abr_groups.get_mut(&group) {
                entry.retain(|r| r.stream_name != key.name);
                empty_group = entry.is_empty();
            }
            if empty_group {
                self.abr_groups.remove(&group);
            }
        }
    }

    pub async fn update_global_drm(
        &self,
        enabled: bool,
        clearkey_enabled: bool,
        frags_per_key: u32,
        key_ttl_ms: u64,
        sign_key_uri: bool,
        storage_mode: KeyStorageMode,
    ) {
        let saved = {
            let mut g = self.default_drm.write().await;
            g.enabled = enabled;
            g.clearkey_enabled = clearkey_enabled;
            g.frags_per_key = frags_per_key.max(1);
            g.key_ttl_ms = key_ttl_ms.max(200);
            g.sign_key_uri = sign_key_uri;
            g.storage_mode = storage_mode;
            g.clone()
        };
        let _ = std::fs::create_dir_all(&self.data_dir);
        if let Ok(json) = serde_json::to_string_pretty(&saved) {
            let _ = std::fs::write(self.data_dir.join("drm_config.json"), json);
        }
        for entry in self.streams.iter() {
            let mut muxer = entry.value().llhls.write().await;
            muxer.drm.config.enabled = enabled;
            muxer.drm.config.clearkey_enabled = clearkey_enabled;
            muxer.drm.config.frags_per_key = frags_per_key.max(1);
            muxer.drm.config.key_ttl_ms = key_ttl_ms.max(200);
            muxer.drm.config.sign_key_uri = sign_key_uri;
            muxer.drm.config.storage_mode = storage_mode;
        }
    }

    pub async fn update_apps_config(&self, mut cfg: AppsRegistryConfig) {
        cfg.apps.retain(|a| !a.name.trim().is_empty());
        for a in &mut cfg.apps {
            a.name = a.name.trim().trim_matches('/').to_string();
        }
        {
            let mut g = self.apps_config.write().await;
            *g = cfg.clone();
        }
        let _ = std::fs::create_dir_all(&self.data_dir);
        if let Ok(json) = serde_json::to_string_pretty(&cfg) {
            let _ = std::fs::write(self.data_dir.join("apps_config.json"), json);
        }
        let def_drm = self.default_drm.read().await.clone();
        let def_dvr = self.default_dvr.read().await.clone();
        for entry in self.streams.iter() {
            let ctx = entry.value();
            let app_rule = cfg.apps.iter().find(|a| a.name == ctx.key.app);
            let mut muxer = ctx.llhls.write().await;
            muxer.drm.config.enabled = app_rule.and_then(|a| a.drm_enabled).unwrap_or(def_drm.enabled);
            muxer.drm.config.clearkey_enabled = app_rule.and_then(|a| a.clearkey_enabled).unwrap_or(def_drm.clearkey_enabled);
            drop(muxer);
            let mut dvr = ctx.dvr.write().await;
            dvr.config.enabled = app_rule.and_then(|a| a.dvr_enabled).unwrap_or(def_dvr.enabled);
        }
    }

    /// Checks `AppsRegistryConfig` (strict allowlist, allowed publish IPs, and per-app publish token).
    pub fn is_publish_allowed(&self, key: &StreamKey, peer_ip: &str) -> bool {
        let cfg = match self.apps_config.try_read() {
            Ok(g) => g,
            Err(_) => return true,
        };
        let app_rule = cfg.apps.iter().find(|a| a.name == key.app);
        if cfg.strict_allowlist && app_rule.is_none() {
            return false;
        }
        if let Some(rule) = app_rule {
            if !rule.allow_publish_ips.is_empty() {
                let ip_ok = rule.allow_publish_ips.iter().any(|allowed| {
                    let a = allowed.trim();
                    !a.is_empty() && (peer_ip == a || peer_ip.starts_with(a))
                });
                if !ip_ok {
                    return false;
                }
            }
            if let Some(req_tok) = rule.publish_token.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                let tok_ok = key
                    .name
                    .split_once('?')
                    .map(|(_, qs)| qs.split('&').any(|kv| kv == format!("token={req_tok}")))
                    .unwrap_or(false);
                if !tok_ok {
                    return false;
                }
            }
        }
        true
    }

    pub async fn update_dvr_config(&self, new_cfg: DvrConfig) {
        {
            let mut g = self.default_dvr.write().await;
            *g = new_cfg.clone();
        }
        let _ = std::fs::create_dir_all(&self.data_dir);
        if let Ok(json) = serde_json::to_string_pretty(&new_cfg) {
            let _ = std::fs::write(self.data_dir.join("dvr_config.json"), json);
        }
        let now_ms = unix_now_ms();
        for entry in self.streams.iter() {
            let ctx = entry.value();
            let mut dvr = ctx.dvr.write().await;
            dvr.config = new_cfg.clone();
            dvr.run_gc(now_ms);
            if !new_cfg.enabled {
                dvr.clear_ram_cache();
                drop(dvr);
                let mut vs = ctx.gop_samples.write().await;
                vs.clear();
                vs.shrink_to_fit();
                drop(vs);
                let mut aus = ctx.gop_audio_samples.write().await;
                aus.clear();
                aus.shrink_to_fit();
            }
        }
    }

    pub async fn run_dvr_gc(&self) {
        let now_ms = unix_now_ms();
        for entry in self.streams.iter() {
            let ctx = entry.value();
            {
                let mut dvr = ctx.dvr.write().await;
                dvr.run_gc(now_ms);
            }
            // Trim live frame/sample buffers if channel has been idle/offline > 5 minutes
            if now_ms.saturating_sub(ctx.last_frame_ms.load(Ordering::Relaxed)) > 300_000 {
                let mut gop = ctx.gop_cache.write().await;
                if !gop.frames.is_empty() {
                    gop.frames.clear();
                    gop.frames.shrink_to_fit();
                }
                drop(gop);
                let mut vs = ctx.gop_samples.write().await;
                if !vs.is_empty() {
                    vs.clear();
                    vs.shrink_to_fit();
                }
                drop(vs);
                let mut aus = ctx.gop_audio_samples.write().await;
                if !aus.is_empty() {
                    aus.clear();
                    aus.shrink_to_fit();
                }
            }
        }
        // Prune stale kicked_sessions entries whose stream is gone
        self.kicked_sessions
            .retain(|_, full| self.streams.contains_key(full));
    }

    pub async fn purge_dvr(&self, target: &str) {
        let cfg = self.default_dvr.read().await.clone();
        let primary_root = cfg.primary_dir.unwrap_or_else(|| self.data_dir.clone()).join("dvr");
        let backup_root = cfg.backup_dir.map(|b| b.join("dvr"));

        if target == "all" {
            for entry in self.streams.iter() {
                let mut dvr = entry.value().dvr.write().await;
                dvr.purge_all();
            }
            if primary_root.exists() {
                let _ = std::fs::remove_dir_all(&primary_root);
            }
            if let Some(br) = &backup_root {
                if br.exists() {
                    let _ = std::fs::remove_dir_all(br);
                }
            }
            if let Some(c_dir) = &cfg.cache_dir {
                if let Ok(rd) = std::fs::read_dir(c_dir) {
                    for ent in rd.flatten() {
                        if ent.path().extension().and_then(|e| e.to_str()) == Some("m4s") {
                            let _ = std::fs::remove_file(ent.path());
                        }
                    }
                }
            }
            return;
        }

        if let Some(ctx) = self.streams.get(target) {
            let mut dvr = ctx.dvr.write().await;
            dvr.purge_all();
        } else if let Some((app, stream)) = target.split_once('/') {
            let p_dir = primary_root.join(app).join(stream);
            if p_dir.exists() {
                let _ = std::fs::remove_dir_all(&p_dir);
            }
            if let Some(br) = &backup_root {
                let b_dir = br.join(app).join(stream);
                if b_dir.exists() {
                    let _ = std::fs::remove_dir_all(&b_dir);
                }
            }
        }
    }

    pub async fn rotate_all_keys(&self) {
        for entry in self.streams.iter() {
            entry.value().llhls.write().await.drm.rotate_key_now();
        }
    }

    pub fn on_publish_start(&self, key: &StreamKey, session_id: u64) -> Arc<StreamContext> {
        let full = key.full_path();
        if let Some(existing) = self.streams.get(&full) {
            let old_id = existing
                .publisher_session_id
                .swap(session_id, Ordering::SeqCst);
            if old_id != session_id {
                self.kicked_sessions.insert(old_id, full.clone());
                existing.dvr_anchor_wall_ms.store(0, Ordering::Relaxed);
                existing.dvr_pending_disc.store(true, Ordering::Relaxed);
            }
            return Arc::clone(&existing);
        }

        let mut drm_cfg = self.default_drm.try_read().map(|g| g.clone()).unwrap_or_default();
        let mut dvr_cfg = self.default_dvr.try_read().map(|g| g.clone()).unwrap_or_default();
        if let Ok(apps) = self.apps_config.try_read() {
            if let Some(rule) = apps.apps.iter().find(|a| a.name == key.app) {
                if let Some(v) = rule.drm_enabled {
                    drm_cfg.enabled = v;
                }
                if let Some(v) = rule.clearkey_enabled {
                    drm_cfg.clearkey_enabled = v;
                }
                if let Some(v) = rule.dvr_enabled {
                    dvr_cfg.enabled = v;
                }
            }
        }
        let hls_cfg = self.default_hls.try_read().map(|g| g.clone()).unwrap_or_default();
        let ctx = Arc::new(StreamContext::new(
            key.clone(),
            session_id,
            hls_cfg,
            self.data_dir.clone(),
            drm_cfg,
            dvr_cfg,
        ));
        self.streams.insert(full, Arc::clone(&ctx));
        self.register_abr_rendition(key, VideoCodec::H264, AudioCodec::Aac);
        ctx
    }

    pub fn kick_stream_publisher(&self, full_key: &str) -> Option<u64> {
        let ctx = self.streams.get(full_key)?;
        let old_id = ctx.publisher_session_id.load(Ordering::SeqCst);
        self.kicked_sessions.insert(old_id, full_key.to_string());
        Some(old_id)
    }

    pub fn is_session_kicked(&self, session_id: u64) -> bool {
        self.kicked_sessions.contains_key(&session_id)
    }

    pub async fn ingest_media(
        &self,
        key: &StreamKey,
        frame: MediaFrame,
        raw_tag: RawRtmpMessage,
    ) {
        let full = key.full_path();
        let ctx = match self.streams.get(&full) {
            Some(c) => Arc::clone(&c),
            None => return,
        };

        let tag_bytes = encode_flv_tag(&raw_tag);
        let len = tag_bytes.len() as u64;
        ctx.bytes_in.fetch_add(len, Ordering::Relaxed);
        self.total_bytes_in.fetch_add(len, Ordering::Relaxed);

        let now_ms_rate = unix_now_ms();
        ctx.last_frame_ms.store(now_ms_rate, Ordering::Relaxed);
        let rb = ctx.rate_window_bytes.fetch_add(len, Ordering::Relaxed) + len;
        let rs = ctx.rate_window_start_ms.load(Ordering::Relaxed);
        let dt_rate = now_ms_rate.saturating_sub(rs);
        if dt_rate >= 2000 {
            if ctx.rate_window_start_ms.compare_exchange(rs, now_ms_rate, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                ctx.rate_window_bytes.store(0, Ordering::Relaxed);
                ctx.measured_kbps.store((rb * 8) / dt_rate, Ordering::Relaxed);
            }
        }

        match frame {
            MediaFrame::Video(v) => {
                let vcodec = v.codec;
                *ctx.video_codec.write().await = vcodec;
                let is_seq = v.packet_type == ErtmpPacketType::SequenceStart;
                let norm = ctx.normalizer.write().await.normalize(v);

                ctx.gop_cache
                    .write()
                    .await
                    .push_video(is_seq, norm.is_keyframe, tag_bytes.clone());

                // Broadcast zero-copy Bytes to HTTP-FLV listeners
                let receivers = ctx.flv_tx.receiver_count() as u64;
                if receivers > 0 {
                    let _ = ctx.flv_tx.send(tag_bytes);
                    let out = len * receivers;
                    ctx.bytes_out.fetch_add(out, Ordering::Relaxed);
                    self.total_bytes_out.fetch_add(out, Ordering::Relaxed);
                }

                if is_seq {
                    *ctx.raw_video_seq.write().await = Some(raw_tag.clone());
                    *ctx.video_seq_header.write().await = norm.payload.clone();
                    if vcodec == VideoCodec::H264 {
                        if let Some((pw, ph)) = parse_h264_avcc_dimensions(&norm.payload) {
                            ctx.width.store(pw as u64, Ordering::Relaxed);
                            ctx.height.store(ph as u64, Ordering::Relaxed);
                        }
                    }
                    let w = ctx.width.load(Ordering::Relaxed) as u32;
                    let h = ctx.height.load(Ordering::Relaxed) as u32;
                    ctx.llhls
                        .write()
                        .await
                        .set_sequence_header(vcodec, w, h, &norm.payload);
                    ctx.mpegts
                        .write()
                        .await
                        .set_video_sequence_header(&norm.payload);
                    let acodec = *ctx.audio_codec.read().await;
                    self.register_abr_rendition(key, vcodec, acodec);
                } else {
                    let now_sec = unix_now_sec();
                    let now_ms = unix_now_ms();

                    let frames = ctx.fps_window_frames.fetch_add(1, Ordering::Relaxed) + 1;
                    let fs = ctx.fps_window_start_ms.load(Ordering::Relaxed);
                    let dt_fps = now_ms.saturating_sub(fs);
                    if dt_fps >= 2000 {
                        if ctx.fps_window_start_ms.compare_exchange(fs, now_ms, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                            ctx.fps_window_frames.store(0, Ordering::Relaxed);
                            ctx.measured_fps_x10.store((frames * 10_000) / dt_fps, Ordering::Relaxed);
                        }
                    }

                    // 1. Feed LL-HLS (fMP4) + shared clear segments for MPEG-DASH
                    {
                        let mut llhls = ctx.llhls.write().await;
                        llhls.push_video_frame(&norm, now_sec);
                        // 2. Feed Traditional HLS (MPEG-TS) sharing the same DrmManager
                        let mut ts = ctx.mpegts.write().await;
                        ts.push_video_frame(&norm, &mut llhls.drm);
                    }

                    // 3. Feed Hourly MKV/IDX DVR on IDR keyframe boundary (only when DVR recording is enabled)
                    let dvr_enabled = ctx.dvr.read().await.config.enabled;
                    if dvr_enabled {
                        if ctx.dvr_anchor_wall_ms.load(Ordering::Relaxed) == 0 {
                            ctx.dvr_anchor_wall_ms.store(now_ms, Ordering::Relaxed);
                            ctx.dvr_anchor_dts_ms.store(norm.dts_ms, Ordering::Relaxed);
                        }
                        let mut gop_buf = ctx.gop_samples.write().await;
                        let cur_pts = ctx.gop_start_pts_ms.load(Ordering::Relaxed);
                        let pts_reset = norm.dts_ms < cur_pts;
                        let pts_elapsed = norm.dts_ms.saturating_sub(cur_pts);
                        let force_cut = gop_buf.len() >= 900 || pts_elapsed >= 15_000;
                        if !gop_buf.is_empty()
                            && ((norm.is_keyframe && (pts_elapsed >= 500 || pts_reset)) || force_cut)
                        {
                            let start_pts = ctx.gop_start_pts_ms.swap(norm.dts_ms, Ordering::Relaxed);
                            let anchor_wall = ctx.dvr_anchor_wall_ms.load(Ordering::Relaxed);
                            let anchor_dts = ctx.dvr_anchor_dts_ms.load(Ordering::Relaxed);
                            let gop_epoch_ms = anchor_wall + start_pts.saturating_sub(anchor_dts);
                            let finished_gop = std::mem::take(&mut *gop_buf);
                            let finished_audio = std::mem::take(&mut *ctx.gop_audio_samples.write().await);
                            let dur_ms = if pts_reset || pts_elapsed > 60_000 {
                                (finished_gop.len() as u32 * 33).max(500)
                            } else {
                                pts_elapsed as u32
                            };
                            let disc = ctx.dvr_pending_disc.swap(false, Ordering::Relaxed);
                            ctx.dvr.write().await.write_gop_av_ex(
                                gop_epoch_ms,
                                dur_ms,
                                &finished_gop,
                                &finished_audio,
                                Some(disc),
                            );
                            if pts_reset || pts_elapsed > 15_000 {
                                ctx.dvr_anchor_wall_ms.store(now_ms, Ordering::Relaxed);
                                ctx.dvr_anchor_dts_ms.store(norm.dts_ms, Ordering::Relaxed);
                                ctx.dvr_pending_disc.store(true, Ordering::Relaxed);
                            }
                        }
                        if gop_buf.is_empty() {
                            ctx.gop_start_epoch_ms.store(now_ms, Ordering::Relaxed);
                            ctx.gop_start_pts_ms.store(norm.dts_ms, Ordering::Relaxed);
                        }
                        gop_buf.push(Fmp4Sample {
                            duration_ms: 33,
                            is_keyframe: norm.is_keyframe,
                            is_bframe: norm.cts_ms > 0,
                            cts_offset: norm.cts_ms as i32,
                            data: norm.payload,
                        });
                    } else {
                        let mut gop_buf = ctx.gop_samples.write().await;
                        if !gop_buf.is_empty() {
                            gop_buf.clear();
                            gop_buf.shrink_to_fit();
                        }
                    }
                }
            }
            MediaFrame::Audio(a) => {
                *ctx.audio_codec.write().await = a.codec;
                ctx.gop_cache
                    .write()
                    .await
                    .push_audio(a.is_sequence_header, tag_bytes.clone());

                if a.is_sequence_header {
                    *ctx.raw_audio_seq.write().await = Some(raw_tag.clone());
                    {
                        let mut ll = ctx.llhls.write().await;
                        ll.set_audio_sequence_header_with_codec(a.codec, &a.payload);
                        if let Some(cfg) = &ll.audio_cfg {
                            ctx.dvr.write().await.audio_sample_rate = cfg.sample_rate;
                        }
                    }
                    {
                        let mut ts = ctx.mpegts.write().await;
                        ts.set_audio_codec(a.codec);
                        ts.set_audio_sequence_header(&a.payload);
                    }
                } else {
                    {
                        let mut ll = ctx.llhls.write().await;
                        if ll.audio_cfg.is_none()
                            && matches!(a.codec, AudioCodec::Ac3 | AudioCodec::Eac3 | AudioCodec::Opus)
                        {
                            ll.set_audio_sequence_header_with_codec(a.codec, &[]);
                        }
                        ll.push_audio_frame(a.dts_ms as u64, &a.payload);
                    }
                    if ctx.dvr.read().await.config.enabled {
                        let mut aus = ctx.gop_audio_samples.write().await;
                        if aus.len() < 1500 {
                            aus.push(AudioSample {
                                dts_ms: a.dts_ms as u64,
                                data: a.payload.clone(),
                            });
                        }
                    } else {
                        let mut aus = ctx.gop_audio_samples.write().await;
                        if !aus.is_empty() {
                            aus.clear();
                            aus.shrink_to_fit();
                        }
                    }
                    {
                        let mut ts = ctx.mpegts.write().await;
                        ts.set_audio_codec(a.codec);
                        ts.push_audio_frame(a.dts_ms as u64, &a.payload);
                    }
                }

                let receivers = ctx.flv_tx.receiver_count() as u64;
                if receivers > 0 {
                    let _ = ctx.flv_tx.send(tag_bytes);
                    let out = len * receivers;
                    ctx.bytes_out.fetch_add(out, Ordering::Relaxed);
                    self.total_bytes_out.fetch_add(out, Ordering::Relaxed);
                }
            }
        }

        if ctx.rtmp_tx.receiver_count() > 0 {
            let _ = ctx.rtmp_tx.send(raw_tag);
        }
    }

    pub async fn subscribe_http_flv(
        &self,
        app: &str,
        stream: &str,
    ) -> Option<(Bytes, Vec<Bytes>, broadcast::Receiver<Bytes>, Arc<StreamContext>)> {
        let full = format!("{app}/{stream}");
        let ctx = self.streams.get(&full).map(|r| Arc::clone(&r))?;
        ctx.viewers_flv.fetch_add(1, Ordering::Relaxed);
        let header = flv_stream_header(true, true);
        let burst = ctx.gop_cache.read().await.snapshot_burst();
        let rx = ctx.flv_tx.subscribe();
        Some((header, burst, rx, ctx))
    }

    pub fn register_abr_rendition(
        &self,
        key: &StreamKey,
        video_codec: VideoCodec,
        audio_codec: AudioCodec,
    ) {
        let group = format!("{}/{}", key.app, infer_abr_group(&key.name));
        let lower = key.name.to_ascii_lowercase();
        let (mut bw, mut w, mut h) = if lower.ends_with("_4k") || lower.ends_with("_uhd") {
            (8_000_000, 3840, 2160)
        } else if lower.ends_with("_1080p") || lower.ends_with("_fhd") || lower.ends_with("_high") {
            (4_500_000, 1920, 1080)
        } else if lower.ends_with("_720p") || lower.ends_with("_hd") || lower.ends_with("_mid") {
            (2_500_000, 1280, 720)
        } else if lower.ends_with("_480p") || lower.ends_with("_sd") || lower.ends_with("_low") {
            (1_200_000, 854, 480)
        } else if lower.ends_with("_360p") || lower.ends_with("_240p") {
            (800_000, 640, 360)
        } else {
            (3_000_000, 1920, 1080)
        };
        let mut fps = 0.0f32;
        if let Some(ctx) = self.streams.get(&key.full_path()) {
            let cw = ctx.width.load(Ordering::Relaxed) as u32;
            let ch = ctx.height.load(Ordering::Relaxed) as u32;
            if cw > 0 && ch > 0 {
                w = cw;
                h = ch;
            }
            let kbps = ctx.measured_kbps.load(Ordering::Relaxed);
            if kbps > 0 {
                bw = kbps * 1000;
            }
            let fx10 = ctx.measured_fps_x10.load(Ordering::Relaxed);
            if fx10 > 0 {
                fps = fx10 as f32 / 10.0;
            }
        }

        let rendition = AbrRendition {
            stream_name: key.name.clone(),
            label: key.name.clone(),
            bandwidth_bps: bw,
            width: w,
            height: h,
            fps,
            video_codec,
            audio_codec,
        };

        let mut entry = self.abr_groups.entry(group).or_default();
        if let Some(existing) = entry.iter_mut().find(|r| r.stream_name == key.name) {
            *existing = rendition;
        } else {
            entry.push(rendition);
        }
    }

    pub fn master_playlist_for(&self, app: &str, group_name: &str, playlist_file: &str) -> Option<String> {
        let key = format!("{app}/{group_name}");
        let mut renditions = self.abr_groups.get(&key)?.clone();
        for r in &mut renditions {
            let stream_key = format!("{app}/{}", r.stream_name);
            if let Some(ctx) = self.streams.get(&stream_key) {
                let cw = ctx.width.load(Ordering::Relaxed) as u32;
                let ch = ctx.height.load(Ordering::Relaxed) as u32;
                if cw > 0 && ch > 0 {
                    r.width = cw;
                    r.height = ch;
                }
                let kbps = ctx.measured_kbps.load(Ordering::Relaxed);
                if kbps > 0 {
                    r.bandwidth_bps = kbps * 1000;
                }
                let fx10 = ctx.measured_fps_x10.load(Ordering::Relaxed);
                if fx10 > 0 {
                    r.fps = fx10 as f32 / 10.0;
                }
            }
        }
        Some(generate_master_playlist_with_file(app, &renditions, playlist_file))
    }

    pub async fn snapshot_telemetry(&self) -> Vec<StreamTelemetry> {
        let mut list = Vec::with_capacity(self.streams.len());
        let now = unix_now_sec();

        for entry in self.streams.iter() {
            let ctx = entry.value();
            let norm = ctx.normalizer.read().await;
            let llhls = ctx.llhls.read().await;
            let dvr = ctx.dvr.read().await;
            let vcodec = *ctx.video_codec.read().await;
            let acodec = *ctx.audio_codec.read().await;
            let elapsed = now.saturating_sub(ctx.started_at_epoch).max(1);
            let bytes_in = ctx.bytes_in.load(Ordering::Relaxed);
            let measured_kbps = ctx.measured_kbps.load(Ordering::Relaxed);
            let bitrate_kbps = if measured_kbps > 0 {
                measured_kbps
            } else {
                (bytes_in * 8) / (elapsed * 1000)
            };
            let fps_x10 = ctx.measured_fps_x10.load(Ordering::Relaxed);
            let fps = if fps_x10 > 0 { fps_x10 as f32 / 10.0 } else { 0.0 };
            ctx.hls_clients.retain(|_, &mut ts| now.saturating_sub(ts) <= 15);
            let viewers_hls = ctx.hls_clients.len() as u64;
            ctx.viewers_hls.store(viewers_hls, Ordering::Relaxed);
            let bounds = dvr.time_bounds_sec();

            list.push(StreamTelemetry {
                app: ctx.key.app.clone(),
                stream: ctx.key.name.clone(),
                publisher_session_id: ctx.publisher_session_id.load(Ordering::Relaxed),
                video_codec: vcodec.as_str().to_string(),
                audio_codec: acodec.as_str().to_string(),
                width: ctx.width.load(Ordering::Relaxed) as u32,
                height: ctx.height.load(Ordering::Relaxed) as u32,
                fps,
                bitrate_kbps,
                viewers_flv: ctx.viewers_flv.load(Ordering::Relaxed),
                viewers_hls,
                gop_interval_ms: llhls.estimated_gop_ms(),
                bframe_delay_ms: norm.bframe_delay_ms,
                bframes_detected: norm.bframes_detected,
                dvr_start_epoch: bounds.map(|b| b.0),
                dvr_end_epoch: bounds.map(|b| b.1),
                dvr_segments: dvr.gop_count(),
                bytes_in,
                bytes_out: ctx.bytes_out.load(Ordering::Relaxed),
            });
        }
        list
    }
}

pub fn unix_now_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Parses pixel `(width, height)` from an H.264 `avcC` (`AVCDecoderConfigurationRecord`) SPS NAL.
pub fn parse_h264_avcc_dimensions(avcc: &[u8]) -> Option<(u32, u32)> {
    if avcc.len() < 8 {
        return None;
    }
    let num_sps = (avcc[5] & 0x1F) as usize;
    if num_sps == 0 {
        return None;
    }
    let sps_len = u16::from_be_bytes([avcc[6], avcc[7]]) as usize;
    if sps_len < 4 || 8 + sps_len > avcc.len() {
        return None;
    }
    parse_h264_sps_dimensions(&avcc[8..8 + sps_len])
}

pub fn parse_h264_sps_dimensions(sps_nal: &[u8]) -> Option<(u32, u32)> {
    if sps_nal.len() < 4 || (sps_nal[0] & 0x1F) != 7 {
        return None;
    }
    // Strip RBSP emulation prevention bytes (0x00 0x00 0x03 -> 0x00 0x00)
    let mut rbsp = Vec::with_capacity(sps_nal.len());
    let mut i = 1usize; // skip NAL header byte
    while i < sps_nal.len() {
        if i + 2 < sps_nal.len() && sps_nal[i] == 0 && sps_nal[i + 1] == 0 && sps_nal[i + 2] == 3 {
            rbsp.push(0);
            rbsp.push(0);
            i += 3;
        } else {
            rbsp.push(sps_nal[i]);
            i += 1;
        }
    }
    if rbsp.len() < 3 {
        return None;
    }
    let profile_idc = rbsp[0];
    let mut r = BitReader::new(&rbsp[3..]);
    let _sps_id = r.ue()?;
    let mut chroma_format_idc = 1u32;
    if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            let _separate = r.bit()?;
        }
        let _bit_depth_luma = r.ue()?;
        let _bit_depth_chroma = r.ue()?;
        let _qpprime = r.bit()?;
        let seq_scaling = r.bit()?;
        if seq_scaling == 1 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for idx in 0..count {
                if r.bit()? == 1 {
                    let size = if idx < 6 { 16 } else { 64 };
                    let mut last = 8i32;
                    let mut next = 8i32;
                    for _ in 0..size {
                        if next != 0 {
                            let delta = r.se()?;
                            next = (last + delta + 256) % 256;
                        }
                        last = if next == 0 { last } else { next };
                    }
                }
            }
        }
    }
    let _log2_max_frame = r.ue()?;
    let pic_order_cnt_type = r.ue()?;
    if pic_order_cnt_type == 0 {
        let _ = r.ue()?;
    } else if pic_order_cnt_type == 1 {
        let _ = r.bit()?;
        let _ = r.se()?;
        let _ = r.se()?;
        let n = r.ue()?;
        for _ in 0..n {
            let _ = r.se()?;
        }
    }
    let _max_num_ref_frames = r.ue()?;
    let _gaps = r.bit()?;
    let pic_width_in_mbs_minus1 = r.ue()?;
    let pic_height_in_map_units_minus1 = r.ue()?;
    let frame_mbs_only_flag = r.bit()?;
    if frame_mbs_only_flag == 0 {
        let _mb_adaptive = r.bit()?;
    }
    let _direct_8x8 = r.bit()?;
    let frame_cropping_flag = r.bit()?;
    let (mut crop_l, mut crop_r, mut crop_t, mut crop_b) = (0u32, 0u32, 0u32, 0u32);
    if frame_cropping_flag == 1 {
        crop_l = r.ue()?;
        crop_r = r.ue()?;
        crop_t = r.ue()?;
        crop_b = r.ue()?;
    }

    let width = (pic_width_in_mbs_minus1 + 1) * 16;
    let height = (2 - frame_mbs_only_flag) * (pic_height_in_map_units_minus1 + 1) * 16;
    let (crop_unit_x, crop_unit_y) = match chroma_format_idc {
        0 => (1, 2 - frame_mbs_only_flag),
        1 => (2, 2 * (2 - frame_mbs_only_flag)),
        2 => (2, 2 - frame_mbs_only_flag),
        _ => (1, 2 - frame_mbs_only_flag),
    };
    let final_w = width.saturating_sub((crop_l + crop_r) * crop_unit_x);
    let final_h = height.saturating_sub((crop_t + crop_b) * crop_unit_y);
    if final_w > 0 && final_h > 0 {
        Some((final_w, final_h))
    } else {
        None
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }
    fn bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        let b = *self.data.get(byte_idx)?;
        self.bit_pos += 1;
        Some(((b >> bit_idx) & 1) as u32)
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let mut val = 1u32 << zeros;
        for i in (0..zeros).rev() {
            val |= self.bit()? << i;
        }
        Some(val - 1)
    }
    fn se(&mut self) -> Option<i32> {
        let v = self.ue()?;
        if v % 2 == 0 {
            Some(-((v / 2) as i32))
        } else {
            Some(((v + 1) / 2) as i32)
        }
    }
}
