use crate::auth::AuthStore;
use dashmap::DashMap;
use media_pipeline::MediaPipeline;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayTokenConfig {
    pub enabled: bool,
    pub secret_key: String,
    /// Lock token to output format (hls, llhls, dash, flv, dvr, timeshift)
    pub lock_format: bool,
    /// Bind token to client IP address
    pub bind_ip: bool,
}

impl Default for PlayTokenConfig {
    fn default() -> Self {
        let mut raw = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut raw);
        let secret_key: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        Self {
            enabled: false,
            secret_key,
            lock_format: true,
            bind_ip: false,
        }
    }
}

impl PlayTokenConfig {
    pub fn compute_token(&self, stream_id: &str, exp: u64, format: &str, client_ip: &str) -> String {
        let mut input = format!("{}:{}:{}", self.secret_key, stream_id, exp);
        if self.lock_format {
            input.push(':');
            input.push_str(format);
        }
        if self.bind_ip {
            input.push(':');
            input.push_str(client_ip);
        }
        let digest = Sha256::digest(input.as_bytes());
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn verify(
        &self,
        token: Option<&str>,
        exp_raw: Option<u64>,
        app: &str,
        stream: &str,
        format: &str,
        client_ip: &str,
        now_sec: u64,
    ) -> bool {
        if !self.enabled {
            return true;
        }
        let (Some(tok), Some(exp)) = (token, exp_raw) else {
            return false;
        };
        let exp_sec = if exp >= 10_000_000_000 { exp / 1000 } else { exp };
        if exp_sec < now_sec {
            return false;
        }
        let tok_lower = tok.trim().to_ascii_lowercase();
        if tok_lower.len() < 16 {
            return false;
        }
        let full_id = format!("{app}/{stream}");
        for id in [stream, full_id.as_str()] {
            let expected = self.compute_token(id, exp, format, client_ip);
            if tok_lower == expected || (tok_lower.len() == 32 && expected.starts_with(&tok_lower)) {
                return true;
            }
        }
        false
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CorsConfig {
    /// Empty or "*" = allow all (*); otherwise comma-separated origins or hostnames.
    pub allowed_origins: String,
}

impl CorsConfig {
    pub fn resolve_origin(&self, req_origin: Option<&str>) -> String {
        let trimmed = self.allowed_origins.trim();
        if trimmed.is_empty() || trimmed == "*" {
            return "*".to_string();
        }
        let entries: Vec<&str> = trimmed
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if entries.is_empty() {
            return "*".to_string();
        }
        if let Some(orig) = req_origin {
            let orig_host = orig
                .split("://")
                .nth(1)
                .unwrap_or(orig)
                .split(':')
                .next()
                .unwrap_or(orig);
            for entry in &entries {
                if *entry == orig || *entry == orig_host {
                    return orig.to_string();
                }
            }
        }
        let first = entries[0];
        if first.contains("://") {
            first.to_string()
        } else {
            format!("https://{first}")
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamAcl {
    pub stream: String,
    pub token: String,
    pub allow_publish: bool,
    pub allow_play: bool,
}

#[derive(Debug, Clone)]
pub struct NginxControlConfig {
    pub pid_file: PathBuf,
    pub error_log: PathBuf,
    pub nginx_bin: String,
    pub conf_path: PathBuf,
    pub data_dir: PathBuf,
    pub auth_token: Option<String>,
}

impl Default for NginxControlConfig {
    fn default() -> Self {
        let pick = |a: &str, b: &str| -> PathBuf {
            if std::path::Path::new(a).exists() {
                PathBuf::from(a)
            } else {
                PathBuf::from(b)
            }
        };
        let nginx_bin = if std::path::Path::new("/usr/local/nginx/sbin/nginx").exists() {
            "/usr/local/nginx/sbin/nginx".to_string()
        } else {
            "nginx".to_string()
        };
        Self {
            pid_file: pick("/usr/local/nginx/logs/nginx.pid", "/var/run/nginx.pid"),
            error_log: pick("/usr/local/nginx/logs/error.log", "/var/log/nginx/error.log"),
            nginx_bin,
            conf_path: pick("/usr/local/nginx/conf/nginx.conf", "/etc/nginx/nginx.conf"),
            data_dir: PathBuf::from("/var/lib/ngx-rtmp-rs"),
            auth_token: None,
        }
    }
}

pub struct ControlPlaneState {
    pub pipeline: Arc<MediaPipeline>,
    pub acls: DashMap<String, StreamAcl>,
    pub nginx_cfg: NginxControlConfig,
    pub auth: AuthStore,
    pub cors: tokio::sync::RwLock<CorsConfig>,
    pub play_token: tokio::sync::RwLock<PlayTokenConfig>,
    pub egress_sample: std::sync::Mutex<(Instant, u64, u64)>,
    pub started_at: Instant,
}

impl ControlPlaneState {
    pub fn new(pipeline: Arc<MediaPipeline>, nginx_cfg: NginxControlConfig) -> Self {
        let auth = AuthStore::new(nginx_cfg.data_dir.clone());
        let cors_path = nginx_cfg.data_dir.join("cors_config.json");
        let loaded_cors = std::fs::read_to_string(&cors_path)
            .ok()
            .and_then(|s| serde_json::from_str::<CorsConfig>(&s).ok())
            .unwrap_or_default();
        let token_path = nginx_cfg.data_dir.join("play_token_config.json");
        let loaded_token = std::fs::read_to_string(&token_path)
            .ok()
            .and_then(|s| serde_json::from_str::<PlayTokenConfig>(&s).ok())
            .unwrap_or_default();
        let acls = DashMap::new();
        if let Ok(raw) = std::fs::read_to_string(nginx_cfg.data_dir.join("acls.json")) {
            if let Ok(list) = serde_json::from_str::<Vec<StreamAcl>>(&raw) {
                for acl in list {
                    acls.insert(acl.stream.clone(), acl);
                }
            }
        }
        Self {
            pipeline,
            acls,
            nginx_cfg,
            auth,
            cors: tokio::sync::RwLock::new(loaded_cors),
            play_token: tokio::sync::RwLock::new(loaded_token),
            egress_sample: std::sync::Mutex::new((Instant::now(), 0, 0)),
            started_at: Instant::now(),
        }
    }

    pub fn save_acls(&self) {
        let _ = std::fs::create_dir_all(&self.nginx_cfg.data_dir);
        let list: Vec<StreamAcl> = self.acls.iter().map(|e| e.value().clone()).collect();
        if let Ok(json) = serde_json::to_string_pretty(&list) {
            let _ = std::fs::write(self.nginx_cfg.data_dir.join("acls.json"), json);
        }
    }

    pub async fn update_play_token(&self, mut cfg: PlayTokenConfig) {
        cfg.secret_key = cfg.secret_key.trim().to_string();
        if cfg.secret_key.is_empty() {
            cfg.secret_key = PlayTokenConfig::default().secret_key;
        }
        {
            let mut g = self.play_token.write().await;
            *g = cfg.clone();
        }
        let _ = std::fs::create_dir_all(&self.nginx_cfg.data_dir);
        if let Ok(json) = serde_json::to_string_pretty(&cfg) {
            let _ = std::fs::write(self.nginx_cfg.data_dir.join("play_token_config.json"), json);
        }
    }

    pub async fn update_cors(&self, allowed_origins: String) {
        let cfg = CorsConfig {
            allowed_origins: allowed_origins.trim().to_string(),
        };
        {
            let mut g = self.cors.write().await;
            *g = cfg.clone();
        }
        let _ = std::fs::create_dir_all(&self.nginx_cfg.data_dir);
        if let Ok(json) = serde_json::to_string_pretty(&cfg) {
            let _ = std::fs::write(self.nginx_cfg.data_dir.join("cors_config.json"), json);
        }
    }

    pub fn validate_auth(&self, auth_header: Option<&str>) -> bool {
        match &self.nginx_cfg.auth_token {
            None => true,
            Some(expected) => auth_header
                .and_then(|h| h.strip_prefix("Bearer "))
                .map(|t| t == expected)
                .unwrap_or(false),
        }
    }

    pub fn read_master_pid(&self) -> Option<i32> {
        let content = std::fs::read_to_string(&self.nginx_cfg.pid_file).ok()?;
        content.trim().parse::<i32>().ok()
    }
}
