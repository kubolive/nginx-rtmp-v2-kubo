use crate::state::{ControlPlaneState, PlayTokenConfig, StreamAcl};
use bytes::Bytes;
use media_pipeline::abr::{infer_abr_group, AbrRendition};
use media_pipeline::dash::{
    build_clearkey_license_json_multi, parse_kid_hex, render_mpd, serve_dash_init_for_kid,
    serve_dash_segment, DashManifestParams,
};
use media_pipeline::router::AppsRegistryConfig;
use media_pipeline::drm::{DrmManager, KeyStorageMode, DVR_KEY_ID_FLAG};
use media_pipeline::dvr::{
    parse_archive_segment_seq, parse_dvr_index_filename, parse_timeshift_filename, DvrConfig,
};
use media_pipeline::llhls::{await_llhls_playlist, LlHlsConfig};
use media_pipeline::relay::{RelayConfig, RelayStatusEntry};
use media_pipeline::router::{unix_now_ms, unix_now_sec};
use rtmp_protocol::{AudioCodec, VideoCodec};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

pub const PANEL_HTML: &str = include_str!("../ui/panel.html");
pub const PANEL_CSS: &str = include_str!("../ui/panel.css");
pub const PANEL_JS: &str = include_str!("../ui/panel.js");
pub const FA_CSS: &str = include_str!("../ui/fa/all.min.css");
pub const FA_SOLID_WOFF2: &[u8] = include_bytes!("../ui/fa/webfonts/fa-solid-900.woff2");
pub const FA_REGULAR_WOFF2: &[u8] = include_bytes!("../ui/fa/webfonts/fa-regular-400.woff2");
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const GITHUB_REPO: &str = "kubolive/nginx-rtmp-v2-kubo";

#[derive(Deserialize)]
struct AccountRequest {
    current_username: String,
    current_password: String,
    new_username: String,
    new_password: String,
}

#[derive(Deserialize)]
struct LoginRequest {
    username: String,
    password: String,
}

fn cookie_value(cookie_hdr: Option<&String>, name: &str) -> Option<String> {
    cookie_hdr?.split(';').find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

fn session_cookie(token: &str) -> String {
    format!("Set-Cookie: kr_session={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age=604800\r\n")
}

async fn send_redirect(
    writer: &mut tokio::net::tcp::WriteHalf<'_>,
    location: &str,
) -> std::io::Result<()> {
    let hdr = format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    writer.write_all(hdr.as_bytes()).await
}

#[derive(Serialize)]
struct StatsOverview {
    ingress_bps: u64,
    egress_bps: u64,
    active_publishers: usize,
    viewers_flv: u64,
    viewers_hls: u64,
    ram_bytes: u64,
    uptime_sec: u64,
    master_pid: Option<i32>,
    streams: Vec<media_pipeline::StreamTelemetry>,
}

#[derive(Deserialize)]
struct KickRequest {
    stream: String,
}

#[derive(Deserialize)]
struct SetupRequest {
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct DrmUpdateRequest {
    enabled: bool,
    clearkey_enabled: Option<bool>,
    frags_per_key: u32,
    key_ttl_ms: Option<u64>,
    sign_key_uri: bool,
    storage_mode: Option<KeyStorageMode>,
}

#[derive(Deserialize)]
struct DvrConfigRequest {
    enabled: Option<bool>,
    primary_dir: Option<String>,
    backup_dir: Option<String>,
    cache_dir: Option<String>,
    cache_max_mb: Option<usize>,
    retention_hours: u64,
    max_disk_gb: f64,
    timeshift_window_gops: Option<usize>,
}

#[derive(Deserialize)]
struct HlsConfigRequest {
    target_segment_ms: u64,
    part_target_ms: Option<u64>,
    window_size: usize,
    time_based_naming: bool,
}

#[derive(Deserialize)]
struct TokenSignRequest {
    app: String,
    stream: String,
    format: String,
    ttl_sec: u64,
    client_ip: Option<String>,
}

#[derive(Deserialize)]
struct CorsConfigRequest {
    allowed_origins: String,
}

#[derive(Deserialize)]
struct RtmpWatchdogRequest {
    connect_timeout_ms: u64,
    idle_timeout_ms: u64,
}

pub async fn run_http_control_plane(
    bind_addr: &str,
    state: Arc<ControlPlaneState>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(bind_addr).await?;
    run_http_control_plane_with_listener(listener, state).await
}

pub async fn run_http_control_plane_with_listener(
    listener: TcpListener,
    state: Arc<ControlPlaneState>,
) -> std::io::Result<()> {
    loop {
        let (socket, _) = listener.accept().await?;
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            let _ = handle_http_conn(socket, st).await;
        });
    }
}

pub async fn handle_http_conn(
    mut stream: TcpStream,
    state: Arc<ControlPlaneState>,
) -> std::io::Result<()> {
    let peer_ip = stream
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default();
    let (reader_half, mut writer) = stream.split();
    let mut reader = BufReader::new(reader_half);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await? == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let raw_target = parts.next().unwrap_or("/");

    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vl = v.trim().to_string();
            if kl == "content-length" {
                content_length = vl.parse().unwrap_or(0).min(1024 * 1024);
            }
            headers.insert(kl, vl);
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        tokio::io::AsyncReadExt::read_exact(&mut reader, &mut body).await?;
    }

    let (path, query) = raw_target.split_once('?').unwrap_or((raw_target, ""));
    let qparams = parse_query(query);
    let client_ip = headers
        .get("x-forwarded-for")
        .and_then(|v| v.split(',').next())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| peer_ip.clone());

    let cors_origin = state
        .cors
        .read()
        .await
        .resolve_origin(headers.get("origin").map(|s| s.as_str()));
    let cors_hdr = if cors_origin == "*" {
        "Access-Control-Allow-Origin: *\r\n".to_string()
    } else {
        format!("Access-Control-Allow-Origin: {cors_origin}\r\nVary: Origin\r\n")
    };

    if method == "OPTIONS" {
        let preflight = format!(
            "HTTP/1.1 204 No Content\r\n{cors_hdr}Access-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization, Range\r\nAccess-Control-Max-Age: 86400\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        writer.write_all(preflight.as_bytes()).await?;
        return Ok(());
    }

    // 0. Setup Status & First-Run Setup
    if method == "GET" && path == "/api/v1/setup/status" {
        let json = serde_json::to_vec(&serde_json::json!({
            "initialized": state.auth.is_initialized()
        }))
        .unwrap_or_default();
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
    }

    if method == "POST" && path == "/api/v1/setup" {
        if state.auth.is_initialized() {
            return send_cors_response(
                &mut writer,
                &cors_hdr,
                "403 Forbidden",
                "application/json",
                b"{\"error\":\"already initialized\"}",
            )
            .await;
        }
        if let Ok(req) = serde_json::from_slice::<SetupRequest>(&body) {
            return match state.auth.setup_admin(&req.username, &req.password) {
                Ok(()) => {
                    let cookie = session_cookie(&state.auth.create_session());
                    send_response_ex(&mut writer, "200 OK", "application/json", b"{\"ok\":true}", &cookie)
                        .await
                }
                Err(e) => {
                    let msg = serde_json::to_vec(&serde_json::json!({ "error": e }))
                        .unwrap_or_default();
                    send_cors_response(&mut writer, &cors_hdr, "400 Bad Request", "application/json", &msg).await
                }
            };
        }
        return send_cors_response(&mut writer, &cors_hdr, "400 Bad Request", "text/plain", b"Invalid JSON").await;
    }

    let session_tok = cookie_value(headers.get("cookie"), "kr_session");
    let authed = !state.auth.is_initialized()
        || session_tok.as_deref().map(|t| state.auth.verify_session(t)).unwrap_or(false);

    // Legacy /login URL -> the login form lives inside /panel
    if method == "GET" && (path == "/login" || path == "/login/") {
        return send_redirect(&mut writer, "/panel").await;
    }
    if method == "POST" && path == "/api/v1/login" {
        if let Ok(req) = serde_json::from_slice::<LoginRequest>(&body) {
            if state.auth.verify_credentials(req.username.trim(), &req.password) {
                let cookie = session_cookie(&state.auth.create_session());
                return send_response_ex(&mut writer, "200 OK", "application/json", b"{\"ok\":true}", &cookie).await;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(400)).await;
            return send_cors_response(&mut writer, &cors_hdr, "401 Unauthorized", "application/json", b"{\"error\":\"Invalid username or password\"}").await;
        }
        return send_cors_response(&mut writer, &cors_hdr, "400 Bad Request", "application/json", b"{\"error\":\"Invalid JSON\"}").await;
    }
    if path == "/api/v1/logout" {
        if let Some(t) = &session_tok {
            state.auth.destroy_session(t);
        }
        let clear = "Set-Cookie: kr_session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0\r\n";
        return send_response_ex(&mut writer, "200 OK", "application/json", b"{\"ok\":true}", clear).await;
    }

    // Enforce session/Basic auth on /panel and /api/v1/* once initialized
    let is_protected = path.starts_with("/api/v1/");
    if is_protected && !authed {
        return send_cors_response(&mut writer, &cors_hdr, "401 Unauthorized", "application/json", b"{\"error\":\"unauthorized\"}").await;
    }
    if method == "GET" && path == "/api/v1/session" {
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", b"{\"authenticated\":true}").await;
    }
    if method == "POST" && path == "/api/v1/account" {
        if let Ok(req) = serde_json::from_slice::<AccountRequest>(&body) {
            return match state.auth.change_credentials(&req.current_username, &req.current_password, &req.new_username, &req.new_password) {
                Ok(()) => send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", b"{\"ok\":true}").await,
                Err(e) => {
                    let msg = serde_json::to_vec(&serde_json::json!({ "error": e })).unwrap_or_default();
                    send_cors_response(&mut writer, &cors_hdr, "400 Bad Request", "application/json", &msg).await
                }
            };
        }
        return send_cors_response(&mut writer, &cors_hdr, "400 Bad Request", "application/json", b"{\"error\":\"Invalid JSON\"}").await;
    }

    // 1. Embedded Modern UI
    if method == "GET" && (path == "/panel" || path == "/panel/") {
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "text/html; charset=utf-8", PANEL_HTML.as_bytes()).await;
    }
    if method == "GET" && path == "/panel/panel.css" {
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "text/css; charset=utf-8", PANEL_CSS.as_bytes()).await;
    }
    if method == "GET" && path == "/panel/panel.js" {
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/javascript; charset=utf-8", PANEL_JS.as_bytes()).await;
    }
    if method == "GET" && path == "/panel/fa/all.min.css" {
        let hdrs = format!("{cors_hdr}Cache-Control: public, max-age=604800\r\n");
        return send_response_ex(&mut writer, "200 OK", "text/css; charset=utf-8", FA_CSS.as_bytes(), &hdrs).await;
    }
    if method == "GET" && path == "/panel/fa/webfonts/fa-solid-900.woff2" {
        let hdrs = format!("{cors_hdr}Cache-Control: public, max-age=604800\r\n");
        return send_response_ex(&mut writer, "200 OK", "font/woff2", FA_SOLID_WOFF2, &hdrs).await;
    }
    if method == "GET" && path == "/panel/fa/webfonts/fa-regular-400.woff2" {
        let hdrs = format!("{cors_hdr}Cache-Control: public, max-age=604800\r\n");
        return send_response_ex(&mut writer, "200 OK", "font/woff2", FA_REGULAR_WOFF2, &hdrs).await;
    }

    // 2. SSE Real-time Telemetry
    if method == "GET" && path == "/api/v1/stats/sse" {
        let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n";
        writer.write_all(hdr.as_bytes()).await?;
        loop {
            let overview = build_overview(&state).await;
            let json = serde_json::to_string(&overview).unwrap_or_else(|_| "{}".into());
            let frame = format!("data: {json}\n\n");
            if writer.write_all(frame.as_bytes()).await.is_err() {
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
        }
        return Ok(());
    }

    // 3. REST APIs
    if method == "GET" && path == "/api/v1/stats" {
        let overview = build_overview(&state).await;
        let json = serde_json::to_vec(&overview).unwrap_or_default();
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
    }

    if method == "GET" && path == "/api/v1/streams" {
        let streams = state.pipeline.snapshot_telemetry().await;
        let json = serde_json::to_vec(&serde_json::json!({ "streams": streams })).unwrap_or_default();
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
    }

    if method == "POST" && path == "/api/v1/streams/kick" {
        if let Ok(req) = serde_json::from_slice::<KickRequest>(&body) {
            let kicked = state.pipeline.kick_stream_publisher(&req.stream);
            let json = serde_json::to_vec(&serde_json::json!({ "kicked_session": kicked })).unwrap_or_default();
            return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
        }
        return send_cors_response(&mut writer, &cors_hdr, "400 Bad Request", "text/plain", b"Invalid JSON").await;
    }

    if method == "GET" && path == "/api/v1/acl" {
        let list: Vec<StreamAcl> = state.acls.iter().map(|e| e.value().clone()).collect();
        let json = serde_json::to_vec(&list).unwrap_or_default();
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
    }

    if method == "POST" && path == "/api/v1/acl" {
        if let Ok(acl) = serde_json::from_slice::<StreamAcl>(&body) {
            state.acls.insert(acl.stream.clone(), acl);
            state.save_acls();
            return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", b"{\"ok\":true}").await;
        }
        return send_cors_response(&mut writer, &cors_hdr, "400 Bad Request", "text/plain", b"Invalid ACL JSON").await;
    }

    if method == "GET" && path == "/api/v1/apps" {
        let cfg = state.pipeline.apps_config.read().await.clone();
        let json = serde_json::to_vec(&cfg).unwrap_or_default();
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
    }

    if method == "POST" && path == "/api/v1/apps" {
        if let Ok(cfg) = serde_json::from_slice::<AppsRegistryConfig>(&body) {
            state.pipeline.update_apps_config(cfg).await;
            return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", b"{\"ok\":true}").await;
        }
        return send_cors_response(&mut writer, &cors_hdr, "400 Bad Request", "text/plain", b"Invalid Apps JSON").await;
    }

    if method == "GET" && path == "/api/v1/nginx/logs" {
        let tail = tail_file_lines(&state.nginx_cfg.error_log, 60)
            .unwrap_or_else(|| "[nginx-rtmp-rs] No local NGINX error.log found at configured path; engine running.".into());
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "text/plain; charset=utf-8", tail.as_bytes()).await;
    }

    if method == "POST" && path == "/api/v1/nginx/validate" {
        let out = tokio::process::Command::new(&state.nginx_cfg.nginx_bin)
            .arg("-t")
            .arg("-c")
            .arg(&state.nginx_cfg.conf_path)
            .output()
            .await;
        let msg = match out {
            Ok(o) => format!("exit={} stderr={}", o.status, String::from_utf8_lossy(&o.stderr)),
            Err(e) => format!("validation skipped (nginx binary unavailable): {e}"),
        };
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "text/plain", msg.as_bytes()).await;
    }

    if method == "POST" && path == "/api/v1/nginx/reload" {
        let msg = trigger_nginx_reload(&state);
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "text/plain", msg.as_bytes()).await;
    }

    if method == "GET" && path == "/api/v1/system/update/check" {
        if cfg!(feature = "no-ota") {
            return send_cors_response(
                &mut writer,
                &cors_hdr,
                "200 OK",
                "application/json",
                b"{\"ota_disabled\":true,\"update_available\":false}",
            )
            .await;
        }
        let res = check_github_release().await;
        let json = serde_json::to_vec(&res).unwrap_or_default();
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
    }

    if method == "GET" && path == "/api/v1/system/update/status" {
        if cfg!(feature = "no-ota") {
            return send_cors_response(&mut writer, &cors_hdr, "404 Not Found", "text/plain", b"OTA disabled").await;
        }
        let log_path = state.nginx_cfg.data_dir.join("update.log");
        let log = tail_file_lines(&log_path, 80).unwrap_or_default();
        let status = if log.contains("[UPDATE_DONE]") {
            "done"
        } else if log.contains("[UPDATE_FAILED]") {
            "error"
        } else if !log.is_empty() {
            "running"
        } else {
            "idle"
        };
        let json = serde_json::to_vec(&serde_json::json!({
            "current_version": CURRENT_VERSION,
            "status": status,
            "log": log,
        }))
        .unwrap_or_default();
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
    }

    if method == "POST" && path == "/api/v1/system/update/apply" {
        if cfg!(feature = "no-ota") {
            return send_cors_response(&mut writer, &cors_hdr, "404 Not Found", "text/plain", b"OTA disabled").await;
        }
        let log_path = state.nginx_cfg.data_dir.join("update.log");
        let _ = std::fs::create_dir_all(&state.nginx_cfg.data_dir);
        let _ = std::fs::write(&log_path, "[nginx-rtmp-rs] Starting OTA update from GitHub...\n");
        tokio::spawn(async move {
            run_ota_update(log_path).await;
        });
        return send_cors_response(&mut writer, &cors_hdr, "202 Accepted", "application/json", b"{\"started\":true}").await;
    }

    // 3b. AES-128 DRM Control APIs
    if method == "GET" && path == "/api/v1/drm" {
        let mut cfg = state.pipeline.default_drm.read().await.clone();
        cfg.hmac_secret.clear();
        let json = serde_json::to_vec(&cfg).unwrap_or_default();
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
    }

    if method == "POST" && path == "/api/v1/drm" {
        if let Ok(req) = serde_json::from_slice::<DrmUpdateRequest>(&body) {
            let mode = req.storage_mode.unwrap_or(KeyStorageMode::RamOnly);
            let ck = req.clearkey_enabled.unwrap_or(false);
            let ttl = req.key_ttl_ms.unwrap_or(1500);
            state
                .pipeline
                .update_global_drm(req.enabled, ck, req.frags_per_key, ttl, req.sign_key_uri, mode)
                .await;
            return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", b"{\"ok\":true}").await;
        }
        return send_cors_response(&mut writer, &cors_hdr, "400 Bad Request", "text/plain", b"Invalid DRM JSON").await;
    }

    if method == "GET" && path == "/api/v1/dvr/config" {
        let cfg = state.pipeline.default_dvr.read().await.clone();
        let json = serde_json::to_vec(&cfg).unwrap_or_default();
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
    }

    if method == "POST" && path == "/api/v1/dvr/config" {
        if let Ok(req) = serde_json::from_slice::<DvrConfigRequest>(&body) {
            let clean_path = |opt: Option<String>| -> Option<std::path::PathBuf> {
                opt.map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .map(std::path::PathBuf::from)
            };
            let cfg = DvrConfig {
                enabled: req.enabled.unwrap_or(true),
                primary_dir: clean_path(req.primary_dir),
                backup_dir: clean_path(req.backup_dir),
                cache_dir: clean_path(req.cache_dir),
                cache_max_mb: req.cache_max_mb.unwrap_or(256),
                retention_hours: req.retention_hours.max(1),
                max_disk_gb: req.max_disk_gb.max(0.1),
                timeshift_window_gops: req.timeshift_window_gops.unwrap_or(8).max(2),
            };
            state.pipeline.update_dvr_config(cfg).await;
            return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", b"{\"ok\":true}").await;
        }
        return send_cors_response(&mut writer, &cors_hdr, "400 Bad Request", "text/plain", b"Invalid DVR JSON").await;
    }

    if method == "POST" && path == "/api/v1/dvr/purge" {
        let target = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("target").and_then(|t| t.as_str()).map(|s| s.to_string()))
            .unwrap_or_else(|| "all".to_string());
        state.pipeline.purge_dvr(&target).await;
        let json = serde_json::to_vec(&serde_json::json!({ "ok": true, "purged": target })).unwrap_or_default();
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
    }

    if method == "GET" && path == "/api/v1/hls/config" {
        let cfg = state.pipeline.default_hls.read().await.clone();
        let json = serde_json::to_vec(&cfg).unwrap_or_default();
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
    }

    if method == "POST" && path == "/api/v1/hls/config" {
        if let Ok(req) = serde_json::from_slice::<HlsConfigRequest>(&body) {
            let cur_part = state.pipeline.default_hls.read().await.part_target_ms;
            state
                .pipeline
                .update_hls_config(LlHlsConfig {
                    target_segment_ms: req.target_segment_ms,
                    part_target_ms: req.part_target_ms.unwrap_or(cur_part),
                    window_size: req.window_size,
                    time_based_naming: req.time_based_naming,
                })
                .await;
            return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", b"{\"ok\":true}").await;
        }
        return send_cors_response(&mut writer, &cors_hdr, "400 Bad Request", "text/plain", b"Invalid HLS JSON").await;
    }

    if method == "GET" && path == "/api/v1/token/config" {
        let cfg = state.play_token.read().await.clone();
        let json = serde_json::to_vec(&cfg).unwrap_or_default();
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
    }

    if method == "POST" && path == "/api/v1/token/config" {
        if let Ok(cfg) = serde_json::from_slice::<PlayTokenConfig>(&body) {
            state.update_play_token(cfg).await;
            return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", b"{\"ok\":true}").await;
        }
        return send_cors_response(&mut writer, &cors_hdr, "400 Bad Request", "text/plain", b"Invalid Token JSON").await;
    }

    if method == "POST" && path == "/api/v1/token/sign" {
        if let Ok(req) = serde_json::from_slice::<TokenSignRequest>(&body) {
            let cfg = state.play_token.read().await.clone();
            let exp = unix_now_sec() + req.ttl_sec.max(10);
            let ip = req.client_ip.as_deref().unwrap_or(&client_ip);
            let tok = cfg.compute_token(&req.stream, exp, &req.format, ip);
            let ext_file = match req.format.as_str() {
                "llhls" => "master_ll.m3u8",
                "fmp4" => "playlist.m3u8",
                "dash" => "manifest.mpd",
                "flv" => "flv",
                _ => "index.m3u8",
            };
            let query_url = if req.format == "flv" {
                format!("/{}/{}.flv?token={}&exp={}", req.app, req.stream, tok, exp)
            } else {
                format!("/{}/{}/{}?token={}&exp={}", req.app, req.stream, ext_file, tok, exp)
            };
            let path_url = format!("/{}/{}/{}/{}/{}", req.app, tok, exp, req.stream, ext_file);
            let json = serde_json::to_vec(&serde_json::json!({
                "token": tok,
                "exp": exp,
                "query_url": query_url,
                "path_url": path_url,
            }))
            .unwrap_or_default();
            return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
        }
        return send_cors_response(&mut writer, &cors_hdr, "400 Bad Request", "text/plain", b"Invalid Sign JSON").await;
    }

    if method == "GET" && path == "/api/v1/cors/config" {
        let cfg = state.cors.read().await.clone();
        let json = serde_json::to_vec(&cfg).unwrap_or_default();
        return send_response_ex(&mut writer, "200 OK", "application/json", &json, &cors_hdr).await;
    }

    if method == "POST" && path == "/api/v1/cors/config" {
        if let Ok(req) = serde_json::from_slice::<CorsConfigRequest>(&body) {
            state.update_cors(req.allowed_origins).await;
            return send_response_ex(&mut writer, "200 OK", "application/json", b"{\"ok\":true}", &cors_hdr).await;
        }
        return send_response_ex(&mut writer, "400 Bad Request", "text/plain", b"Invalid CORS JSON", &cors_hdr).await;
    }

    if method == "GET" && path == "/api/v1/rtmp/config" {
        let cfg = state.pipeline.rtmp_watchdog.read().await.clone();
        let json = serde_json::to_vec(&cfg).unwrap_or_default();
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
    }

    if method == "POST" && path == "/api/v1/rtmp/config" {
        if let Ok(req) = serde_json::from_slice::<RtmpWatchdogRequest>(&body) {
            state
                .pipeline
                .update_rtmp_watchdog(req.connect_timeout_ms, req.idle_timeout_ms)
                .await;
            return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", b"{\"ok\":true}").await;
        }
        return send_cors_response(&mut writer, &cors_hdr, "400 Bad Request", "text/plain", b"Invalid RTMP JSON").await;
    }

    if method == "GET" && path == "/api/v1/relay/config" {
        let cfg = state.pipeline.relay_config.read().await.clone();
        let json = serde_json::to_vec(&cfg).unwrap_or_default();
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
    }

    if method == "POST" && path == "/api/v1/relay/config" {
        if let Ok(cfg) = serde_json::from_slice::<RelayConfig>(&body) {
            state.pipeline.update_relay_config(cfg).await;
            return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", b"{\"ok\":true}").await;
        }
        return send_cors_response(&mut writer, &cors_hdr, "400 Bad Request", "text/plain", b"Invalid Relay JSON").await;
    }

    if method == "GET" && path == "/api/v1/relay/status" {
        let list: Vec<RelayStatusEntry> = state
            .pipeline
            .relay_statuses
            .iter()
            .map(|e| e.value().clone())
            .collect();
        let json = serde_json::to_vec(&list).unwrap_or_default();
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", &json).await;
    }

    if method == "POST" && path == "/api/v1/drm/rotate" {
        state.pipeline.rotate_all_keys().await;
        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", b"{\"rotated\":true}").await;
    }

    // 3c. AES-128 Key Delivery: /keys/{app}/{stream}/{key_id}.key
    if method == "GET" && path.starts_with("/keys/") && path.ends_with(".key") {
        let segs: Vec<&str> = path.trim_start_matches("/keys/").split('/').collect();
        if segs.len() == 3 {
            let (app, stream_name, file) = (segs[0], segs[1], segs[2]);
            if let Some(kid_str) = file.strip_suffix(".key") {
                if let Ok(kid) = kid_str.parse::<u64>() {
                    let token = qparams.get("token").map(|s| s.as_str());
                    let exp = qparams.get("exp").and_then(|s| s.parse::<u64>().ok());
                    if let Some(ctx) = state.pipeline.streams.get(&format!("{app}/{stream_name}")) {
                        let muxer = ctx.llhls.read().await;
                        if !muxer.drm.verify_key_request_ms(kid, token, exp, unix_now_ms(), &client_ip) {
                            return send_cors_response(&mut writer, &cors_hdr, "403 Forbidden", "text/plain", b"Invalid or expired key token").await;
                        }
                        if let Some(key_bytes) = muxer.drm.get_key(kid) {
                            return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/octet-stream", &key_bytes).await;
                        }
                    } else if (kid & DVR_KEY_ID_FLAG) != 0 {
                        let cfg = state.pipeline.default_drm.read().await.clone();
                        let mgr = DrmManager::new(app, stream_name, cfg);
                        if !mgr.verify_key_request_ms(kid, token, exp, unix_now_ms(), &client_ip) {
                            return send_cors_response(&mut writer, &cors_hdr, "403 Forbidden", "text/plain", b"Invalid or expired key token").await;
                        }
                        if let Some(key_bytes) = mgr.get_key(kid) {
                            return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/octet-stream", &key_bytes).await;
                        }
                    }
                }
            }
        }
        return send_cors_response(&mut writer, &cors_hdr, "404 Not Found", "text/plain", b"Key not found").await;
    }

    // 4. Chunked HTTP-FLV: /{app}/{stream}.flv, /live/{app}/{stream}.flv, or /{app}/{token}/{exp}/{stream}/flv(.flv)
    let raw_segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let path_tok_flv = if raw_segs.len() == 5
        && (raw_segs[4] == "flv" || raw_segs[4].ends_with(".flv"))
        && raw_segs[2].parse::<u64>().is_ok()
    {
        Some((raw_segs[0], raw_segs[3], Some(raw_segs[1]), raw_segs[2].parse::<u64>().ok()))
    } else if raw_segs.len() == 4 && raw_segs[3].ends_with(".flv") && raw_segs[2].parse::<u64>().is_ok() {
        Some((raw_segs[0], raw_segs[3].trim_end_matches(".flv"), Some(raw_segs[1]), raw_segs[2].parse::<u64>().ok()))
    } else {
        None
    };

    if method == "GET" && (path.ends_with(".flv") || path_tok_flv.is_some()) {
        let flv_target = if let Some(t) = path_tok_flv {
            Some(t)
        } else if raw_segs.len() == 3 && raw_segs[0] == "live" {
            Some((raw_segs[1], raw_segs[2].trim_end_matches(".flv"), qparams.get("token").map(|s| s.as_str()), qparams.get("exp").and_then(|s| s.parse::<u64>().ok())))
        } else if raw_segs.len() == 2 {
            Some((raw_segs[0], raw_segs[1].trim_end_matches(".flv"), qparams.get("token").map(|s| s.as_str()), qparams.get("exp").and_then(|s| s.parse::<u64>().ok())))
        } else {
            None
        };
        if let Some((app, stream_name, tok, exp)) = flv_target {
            if !state.play_token.read().await.verify(tok, exp, app, stream_name, "flv", &client_ip, unix_now_sec()) {
                return send_cors_response(&mut writer, &cors_hdr, "403 Forbidden", "text/plain", b"Invalid or expired play token").await;
            }
            if let Some((hdr, burst, mut rx, ctx)) = state.pipeline.subscribe_http_flv(app, stream_name).await {
                let http_hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\n{cors_hdr}Cache-Control: no-cache\r\nConnection: close\r\n\r\n"
                );
                writer.write_all(http_hdr.as_bytes()).await?;
                writer.write_all(&hdr).await?;
                for pkt in burst {
                    if writer.write_all(&pkt).await.is_err() {
                        ctx.viewers_flv.fetch_sub(1, Ordering::Relaxed);
                        return Ok(());
                    }
                }
                while let Ok(pkt) = rx.recv().await {
                    if writer.write_all(&pkt).await.is_err() {
                        break;
                    }
                }
                ctx.viewers_flv.fetch_sub(1, Ordering::Relaxed);
                return Ok(());
            }
            return send_cors_response(&mut writer, &cors_hdr, "404 Not Found", "text/plain", b"Stream not found").await;
        }
    }

    // 5. Unified HLS / LL-HLS / MPEG-DASH: /{app}/{stream}/{file}, /{app}/{token}/{exp}/{stream}/{ext}, or legacy /hls|dash/...
    let is_reserved_media_prefix = |segs: &[&str]| -> bool {
        (segs[0] == "api" && segs.get(1).copied() == Some("v1"))
            || matches!(segs[0], "hls" | "dash" | "dvr" | "timeshift" | "archive" | "keys" | "panel")
    };
    let media_route = if raw_segs.len() == 5
        && !is_reserved_media_prefix(&raw_segs)
        && raw_segs[2].parse::<u64>().is_ok()
    {
        let mapped = match raw_segs[4] {
            "hls" => "index.m3u8",
            "llhls" => "master_ll.m3u8",
            "fmp4" => "playlist.m3u8",
            "dash" => "manifest.mpd",
            other => other,
        };
        Some((false, raw_segs[0], raw_segs[3], mapped, Some(raw_segs[1]), raw_segs[2].parse::<u64>().ok()))
    } else if raw_segs.len() == 4 && (raw_segs[0] == "hls" || raw_segs[0] == "dash") {
        Some((raw_segs[0] == "dash", raw_segs[1], raw_segs[2], raw_segs[3], qparams.get("token").map(|s| s.as_str()), qparams.get("exp").and_then(|s| s.parse::<u64>().ok())))
    } else if raw_segs.len() == 3
        && !is_reserved_media_prefix(&raw_segs)
    {
        Some((false, raw_segs[0], raw_segs[1], raw_segs[2], qparams.get("token").map(|s| s.as_str()), qparams.get("exp").and_then(|s| s.parse::<u64>().ok())))
    } else {
        None
    };

    if let Some((is_legacy_dash, app, target, file, req_tok, req_exp)) = media_route {
        let allowed_fmts: &[&str] = match file {
            "master_ll.m3u8" => &["llhls"],
            "playlist.m3u8" => &["fmp4", "hls", "llhls", "dvr"],
            "manifest.mpd" | "clearkey" => &["dash"],
            f if f.starts_with("dash_init") || f.starts_with("dash_seg_") => &["dash"],
            "index.m3u8" | "master.m3u8" => &["hls", "dvr"],
            f if f.starts_with("timeshift_rel-") => &["timeshift"],
            f if f.starts_with("archive-") => &["dvr"],
            f if f.ends_with(".ts") => &["hls"],
            "init.mp4" => &["fmp4", "llhls", "dash", "dvr", "timeshift"],
            f if f.ends_with(".m4s") => {
                if is_legacy_dash { &["dash"] } else { &["fmp4", "llhls"] }
            }
            _ => &["hls"],
        };
        let token_ok = {
            let cfg = state.play_token.read().await;
            allowed_fmts
                .iter()
                .any(|fmt| cfg.verify(req_tok, req_exp, app, target, fmt, &client_ip, unix_now_sec()))
        };
        if !token_ok {
            return send_cors_response(&mut writer, &cors_hdr, "403 Forbidden", "text/plain", b"Invalid or expired play token").await;
        }
        let is_path_tok = raw_segs.len() == 5 && raw_segs[2].parse::<u64>().is_ok();
        let qs_tok = if !is_path_tok {
            req_tok.zip(req_exp)
        } else {
            None
        };
        if method == "POST" && file == "clearkey" {
            if let Some(ctx) = state.pipeline.streams.get(&format!("{app}/{target}")) {
                let ll = ctx.llhls.read().await;
                let pairs = ll.drm.all_active_dash_keys();
                let json = build_clearkey_license_json_multi(&pairs);
                return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/json", json.as_bytes()).await;
            }
        } else if method == "GET" && file == "manifest.mpd" {
            if let Some(ctx) = state.pipeline.streams.get(&format!("{app}/{target}")) {
                let ll = ctx.llhls.read().await;
                let group = format!("{}/{}", app, infer_abr_group(target));
                let reps = state
                    .pipeline
                    .abr_groups
                    .get(&group)
                    .map(|r| r.value().clone())
                    .unwrap_or_else(|| {
                        vec![AbrRendition {
                            stream_name: target.to_string(),
                            label: target.to_string(),
                            bandwidth_bps: 3_000_000,
                            width: ll.width,
                            height: ll.height,
                            fps: 30.0,
                            video_codec: VideoCodec::H264,
                            audio_codec: AudioCodec::Aac,
                        }]
                    });
                let snap = ll.segments_snapshot();
                let seg_timeline: Vec<(u64, u64, u64, [u8; 16])> = snap
                    .iter()
                    .map(|s| {
                        (
                            s.msn,
                            s.base_dts_ms,
                            (s.duration_sec * 1000.0).round().max(1.0) as u64,
                            s.dash_kid,
                        )
                    })
                    .collect();
                let mut mpd = render_mpd(&DashManifestParams {
                    app,
                    representations: &reps,
                    start_number: snap.first().map(|s| s.msn).unwrap_or(1),
                    segment_duration_ms: ll.config.target_segment_ms,
                    segments: &seg_timeline,
                    clearkey_enabled: ll.drm.config.clearkey_enabled,
                    dash_kid: ll.drm.dash_kid,
                });
                if let (Some(t), Some(e)) = (req_tok, req_exp) {
                    mpd = rewrite_mpd_with_token(&mpd, t, e);
                }
                return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/dash+xml", mpd.as_bytes()).await;
            }
        } else if method == "GET" && file == "master.m3u8" {
            if let Some(mut master) = state.pipeline.master_playlist_for(app, target, "index.m3u8") {
                if let (Some(t), Some(e)) = (req_tok, req_exp) {
                    master = rewrite_m3u8_with_token(&master, t, e);
                }
                return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/vnd.apple.mpegurl", master.as_bytes()).await;
            }
        } else if method == "GET" && file == "master_ll.m3u8" {
            if let Some(ctx) = state.pipeline.streams.get(&format!("{app}/{target}")) {
                let msn = qparams.get("_HLS_msn").and_then(|v| v.parse::<u64>().ok());
                let part = qparams.get("_HLS_part").and_then(|v| v.parse::<u32>().ok());
                let mut m3u8 = await_llhls_playlist(&ctx.llhls, msn, part, 6000, unix_now_ms(), &client_ip).await;
                if let Some((t, e)) = qs_tok {
                    m3u8 = rewrite_m3u8_with_token(&m3u8, t, e);
                }
                return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/vnd.apple.mpegurl", m3u8.as_bytes()).await;
            }
            if let Some(mut master) = state.pipeline.master_playlist_for(app, target, "master_ll.m3u8") {
                if let (Some(t), Some(e)) = (req_tok, req_exp) {
                    master = rewrite_m3u8_with_token(&master, t, e);
                }
                return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/vnd.apple.mpegurl", master.as_bytes()).await;
            }
        } else if method == "GET" {
            if let Some(ctx) = state.pipeline.streams.get(&format!("{app}/{target}")) {
                if file == "index.m3u8" {
                    ctx.touch_hls_viewer(&client_ip);
                    if let Some(dvr_sec) = qparams.get("dvr").and_then(|s| s.parse::<u64>().ok()) {
                        let skip = qparams.get("_HLS_skip").map(|s| s == "YES" || s == "v2").unwrap_or(false);
                        let dvr = ctx.dvr.read().await;
                        let ll = ctx.llhls.read().await;
                        if let Some(mut m3u8) = dvr.build_live_dvr_playlist_with_drm(unix_now_ms(), dvr_sec, skip, Some((&ll.drm, client_ip.as_str()))) {
                            if let Some((t, e)) = qs_tok {
                                m3u8 = rewrite_m3u8_with_token(&m3u8, t, e);
                            }
                            let hdrs = format!("{cors_hdr}Cache-Control: public, max-age=1, s-maxage=1, stale-while-revalidate=2\r\n");
                            return send_response_ex(&mut writer, "200 OK", "application/vnd.apple.mpegurl", m3u8.as_bytes(), &hdrs).await;
                        }
                    }
                    let ts = ctx.mpegts.read().await;
                    let ll = ctx.llhls.read().await;
                    let mut m3u8 = ts.render_playlist(&ll.drm, unix_now_ms(), &client_ip);
                    if let Some((t, e)) = qs_tok {
                        m3u8 = rewrite_m3u8_with_token(&m3u8, t, e);
                    }
                    return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/vnd.apple.mpegurl", m3u8.as_bytes()).await;
                }
                if file == "playlist.m3u8" {
                    ctx.touch_hls_viewer(&client_ip);
                    if let Some(dvr_sec) = qparams.get("dvr").and_then(|s| s.parse::<u64>().ok()) {
                        let skip = qparams.get("_HLS_skip").map(|s| s == "YES" || s == "v2").unwrap_or(false);
                        let dvr = ctx.dvr.read().await;
                        let ll = ctx.llhls.read().await;
                        if let Some(mut m3u8) = dvr.build_live_dvr_playlist_with_drm(unix_now_ms(), dvr_sec, skip, Some((&ll.drm, client_ip.as_str()))) {
                            if let Some((t, e)) = qs_tok {
                                m3u8 = rewrite_m3u8_with_token(&m3u8, t, e);
                            }
                            let hdrs = format!("{cors_hdr}Cache-Control: public, max-age=1, s-maxage=1, stale-while-revalidate=2\r\n");
                            return send_response_ex(&mut writer, "200 OK", "application/vnd.apple.mpegurl", m3u8.as_bytes(), &hdrs).await;
                        }
                    }
                    let ll = ctx.llhls.read().await;
                    let mut m3u8 = ll.render_fmp4_playlist(unix_now_ms(), &client_ip);
                    if let Some((t, e)) = qs_tok {
                        m3u8 = rewrite_m3u8_with_token(&m3u8, t, e);
                    }
                    return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/vnd.apple.mpegurl", m3u8.as_bytes()).await;
                }
                if let Some(window_sec) = parse_timeshift_filename(file) {
                    ctx.touch_hls_viewer(&client_ip);
                    let skip = qparams.get("_HLS_skip").map(|s| s == "YES" || s == "v2").unwrap_or(false);
                    let dvr = ctx.dvr.read().await;
                    let ll = ctx.llhls.read().await;
                    if let Some(mut m3u8) = dvr.build_live_dvr_playlist_with_drm(unix_now_ms(), window_sec, skip, Some((&ll.drm, client_ip.as_str()))) {
                        if let Some((t, e)) = qs_tok {
                            m3u8 = rewrite_m3u8_with_token(&m3u8, t, e);
                        }
                        let hdrs = format!("{cors_hdr}Cache-Control: public, max-age=1, s-maxage=1, stale-while-revalidate=2\r\n");
                        return send_response_ex(&mut writer, "200 OK", "application/vnd.apple.mpegurl", m3u8.as_bytes(), &hdrs).await;
                    }
                }
                if let Some(rest) = file.strip_prefix("archive-").and_then(|s| s.strip_suffix(".m3u8")) {
                    if let Some((s_str, d_str)) = rest.split_once('-') {
                        if let (Ok(utc_start), Ok(dur)) = (s_str.parse::<u64>(), d_str.parse::<u64>()) {
                            let dvr = ctx.dvr.read().await;
                            let ll = ctx.llhls.read().await;
                            let stop = utc_start.saturating_add(dur);
                            if let Some(mut vod) = dvr.build_vod_playlist_with_drm(utc_start, stop, unix_now_ms(), Some((&ll.drm, client_ip.as_str()))) {
                                if let Some((t, e)) = qs_tok {
                                    vod = rewrite_m3u8_with_token(&vod, t, e);
                                }
                                return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/vnd.apple.mpegurl", vod.as_bytes()).await;
                            }
                        }
                    }
                }
                if file.ends_with(".ts") {
                    if let Some(bytes) = ctx.mpegts.read().await.get_segment_by_name(file) {
                        ctx.touch_hls_viewer(&client_ip);
                        ctx.bytes_out.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                        state.pipeline.total_bytes_out.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "video/mp2t", &bytes).await;
                    }
                }
                if file == "dash_init.mp4" || (is_legacy_dash && file == "init.mp4") {
                    let ll = ctx.llhls.read().await;
                    let seq = ctx.video_seq_header.read().await.clone();
                    let init = serve_dash_init_for_kid(&ll, &seq, None);
                    return send_cors_response(&mut writer, &cors_hdr, "200 OK", "video/mp4", &init).await;
                }
                if let Some(kid_hex) = file.strip_prefix("dash_init_").and_then(|s| s.strip_suffix(".mp4")) {
                    let kid = parse_kid_hex(kid_hex);
                    let ll = ctx.llhls.read().await;
                    let seq = ctx.video_seq_header.read().await.clone();
                    let init = serve_dash_init_for_kid(&ll, &seq, kid);
                    return send_cors_response(&mut writer, &cors_hdr, "200 OK", "video/mp4", &init).await;
                }
                if let Some(msn_s) = file.strip_prefix("dash_seg_").and_then(|s| s.strip_suffix(".m4s")) {
                    if let Ok(msn) = msn_s.parse::<u64>() {
                        if let Some(bytes) = serve_dash_segment(&*ctx.llhls.read().await, msn) {
                            return send_cors_response(&mut writer, &cors_hdr, "200 OK", "video/iso.segment", &bytes).await;
                        }
                    }
                }
                if is_legacy_dash {
                    if let Some(msn_s) = file.strip_prefix("seg_").and_then(|s| s.strip_suffix(".m4s")) {
                        if let Ok(msn) = msn_s.parse::<u64>() {
                            if let Some(bytes) = serve_dash_segment(&*ctx.llhls.read().await, msn) {
                                return send_cors_response(&mut writer, &cors_hdr, "200 OK", "video/iso.segment", &bytes).await;
                            }
                        }
                    }
                }
                if file == "init.mp4" {
                    let init = ctx.llhls.read().await.serve_init_mp4();
                    return send_cors_response(&mut writer, &cors_hdr, "200 OK", "video/mp4", &init).await;
                }
                if let Some(bytes) = resolve_hls_media(&ctx.llhls, file).await {
                    ctx.touch_hls_viewer(&client_ip);
                    ctx.bytes_out.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    state.pipeline.total_bytes_out.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    return send_cors_response(&mut writer, &cors_hdr, "200 OK", "video/iso.segment", &bytes).await;
                }
            }
        }
        return send_cors_response(&mut writer, &cors_hdr, "404 Not Found", "text/plain", b"Media resource not found").await;
    }

    // 6. Dynamic Range DVR: /dvr/{app}/{stream}/index_{start}_{stop}.m3u8
    if method == "GET" && path.starts_with("/dvr/") {
        let segs: Vec<&str> = path.trim_start_matches("/dvr/").split('/').collect();
        if segs.len() == 3 {
            let (app, stream_name, file) = (segs[0], segs[1], segs[2]);
            let tok = qparams.get("token").map(|s| s.as_str());
            let exp = qparams.get("exp").and_then(|s| s.parse::<u64>().ok());
            if !state.play_token.read().await.verify(tok, exp, app, stream_name, "dvr", &client_ip, unix_now_sec()) {
                return send_cors_response(&mut writer, &cors_hdr, "403 Forbidden", "text/plain", b"Invalid or expired play token").await;
            }
            if let Some(ctx) = state.pipeline.streams.get(&format!("{app}/{stream_name}")) {
                let dvr = ctx.dvr.read().await;
                if !dvr.config.enabled && dvr.is_empty() {
                    return send_cors_response(&mut writer, &cors_hdr, "403 Forbidden", "text/plain", b"DVR is disabled").await;
                }
                if let Some((start, stop)) = parse_dvr_index_filename(file) {
                    let ll = ctx.llhls.read().await;
                    if let Some(mut vod) = dvr.build_vod_playlist_with_drm(start, stop, unix_now_ms(), Some((&ll.drm, client_ip.as_str()))) {
                        if let (Some(t), Some(e)) = (tok, exp) {
                            vod = rewrite_m3u8_with_token(&vod, t, e);
                        }
                        return send_cors_response(&mut writer, &cors_hdr, "200 OK", "application/vnd.apple.mpegurl", vod.as_bytes()).await;
                    }
                }
            }
        }
        return send_cors_response(&mut writer, &cors_hdr, "404 Not Found", "text/plain", b"DVR range not found").await;
    }

    // 6b. Timeshift Live: /timeshift/{app}/{stream}/index_{offset_sec}.m3u8
    if method == "GET" && path.starts_with("/timeshift/") {
        let segs: Vec<&str> = path.trim_start_matches("/timeshift/").split('/').collect();
        if segs.len() == 3 {
            let (app, stream_name, file) = (segs[0], segs[1], segs[2]);
            let tok = qparams.get("token").map(|s| s.as_str());
            let exp = qparams.get("exp").and_then(|s| s.parse::<u64>().ok());
            if !state.play_token.read().await.verify(tok, exp, app, stream_name, "timeshift", &client_ip, unix_now_sec()) {
                return send_cors_response(&mut writer, &cors_hdr, "403 Forbidden", "text/plain", b"Invalid or expired play token").await;
            }
            if let Some(ctx) = state.pipeline.streams.get(&format!("{app}/{stream_name}")) {
                let dvr = ctx.dvr.read().await;
                if !dvr.config.enabled && dvr.is_empty() {
                    return send_cors_response(&mut writer, &cors_hdr, "403 Forbidden", "text/plain", b"DVR is disabled").await;
                }
                if let Some(window_sec) = parse_timeshift_filename(file) {
                    let skip = qparams.get("_HLS_skip").map(|s| s == "YES" || s == "v2").unwrap_or(false);
                    let ll = ctx.llhls.read().await;
                    if let Some(mut m3u8) = dvr.build_live_dvr_playlist_with_drm(unix_now_ms(), window_sec, skip, Some((&ll.drm, client_ip.as_str()))) {
                        if let (Some(t), Some(e)) = (tok, exp) {
                            m3u8 = rewrite_m3u8_with_token(&m3u8, t, e);
                        }
                        let hdrs = format!("{cors_hdr}Cache-Control: public, max-age=1, s-maxage=1, stale-while-revalidate=2\r\n");
                        return send_response_ex(&mut writer, "200 OK", "application/vnd.apple.mpegurl", m3u8.as_bytes(), &hdrs).await;
                    }
                }
            }
        }
        return send_cors_response(&mut writer, &cors_hdr, "404 Not Found", "text/plain", b"Timeshift window not found").await;
    }

    // 6c. Archive GOP fMP4 Fragment: /archive/{app}/{stream}/gop_{gop_seq}.m4s
    if method == "GET" && path.starts_with("/archive/") {
        let segs: Vec<&str> = path.trim_start_matches("/archive/").split('/').collect();
        if segs.len() == 3 {
            let (app, stream_name, file) = (segs[0], segs[1], segs[2]);
            let tok = qparams.get("token").map(|s| s.as_str());
            let exp = qparams.get("exp").and_then(|s| s.parse::<u64>().ok());
            let ok = {
                let cfg = state.play_token.read().await;
                let now = unix_now_sec();
                cfg.verify(tok, exp, app, stream_name, "dvr", &client_ip, now)
                    || cfg.verify(tok, exp, app, stream_name, "timeshift", &client_ip, now)
            };
            if !ok {
                return send_cors_response(&mut writer, &cors_hdr, "403 Forbidden", "text/plain", b"Invalid or expired play token").await;
            }
            if let Some(ctx) = state.pipeline.streams.get(&format!("{app}/{stream_name}")) {
                if file == "init.mp4" {
                    let vcodec = *ctx.video_codec.read().await;
                    let w = ctx.width.load(Ordering::Relaxed) as u32;
                    let h = ctx.height.load(Ordering::Relaxed) as u32;
                    let vseq = ctx.video_seq_header.read().await.clone();
                    let ll = ctx.llhls.read().await;
                    let init = media_pipeline::build_init_mp4_av(vcodec, w, h, &vseq, None, ll.audio_cfg.as_ref());
                    let hdrs = format!("{cors_hdr}Cache-Control: public, max-age=31536000, immutable\r\n");
                    return send_response_ex(&mut writer, "200 OK", "video/mp4", &init, &hdrs).await;
                }
                let mut dvr = ctx.dvr.write().await;
                if !dvr.config.enabled && dvr.is_empty() {
                    return send_cors_response(&mut writer, &cors_hdr, "403 Forbidden", "text/plain", b"DVR is disabled").await;
                }
                if let Some(gop_seq) = parse_archive_segment_seq(file) {
                    let ll = ctx.llhls.read().await;
                    if let Some(bytes) = dvr.read_archive_gop_fmp4_with_drm(gop_seq, Some(&ll.drm)) {
                        let hdrs = format!("{cors_hdr}Cache-Control: public, max-age=31536000, immutable\r\n");
                        return send_response_ex(&mut writer, "200 OK", "video/iso.segment", &bytes, &hdrs).await;
                    }
                }
            }
        }
        return send_cors_response(&mut writer, &cors_hdr, "404 Not Found", "text/plain", b"Archive GOP not found").await;
    }

    send_cors_response(&mut writer, &cors_hdr, "404 Not Found", "text/plain", b"Not Found").await
}

fn rewrite_m3u8_with_token(m3u8: &str, tok: &str, exp: u64) -> String {
    let qs = format!("?token={tok}&exp={exp}");
    let mut out = String::with_capacity(m3u8.len() + 256);
    for line in m3u8.lines() {
        if line.starts_with("#EXT-X-MAP:")
            || line.starts_with("#EXT-X-PART:")
            || line.starts_with("#EXT-X-PRELOAD-HINT:")
        {
            if let Some(pos) = line.find("URI=\"") {
                let after = &line[pos + 5..];
                if let Some(end) = after.find('"') {
                    out.push_str(&line[..pos + 5 + end]);
                    out.push_str(&qs);
                    out.push_str(&after[end..]);
                    out.push('\n');
                    continue;
                }
            }
        } else if !line.is_empty() && !line.starts_with('#') {
            out.push_str(line);
            out.push_str(&qs);
            out.push('\n');
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn rewrite_mpd_with_token(mpd: &str, tok: &str, exp: u64) -> String {
    let qs = format!("?token={tok}&amp;exp={exp}");
    mpd.replace(".mp4\"", &format!(".mp4{qs}\""))
        .replace(".m4s\"", &format!(".m4s{qs}\""))
}

async fn resolve_hls_media(
    muxer: &Arc<tokio::sync::RwLock<media_pipeline::LlHlsMuxer>>,
    file: &str,
) -> Option<Bytes> {
    let guard = muxer.read().await;
    if let Some(rest) = file.strip_prefix("seg_").and_then(|s| s.strip_suffix(".m4s")) {
        if let Some((msn_s, part_s)) = rest.split_once(".part") {
            let msn = msn_s.parse::<u64>().ok()?;
            let part = part_s.parse::<u32>().ok()?;
            return guard.get_part(msn, part);
        }
        let msn = rest.parse::<u64>().ok()?;
        return guard.get_segment(msn);
    }
    None
}

async fn build_overview(state: &ControlPlaneState) -> StatsOverview {
    let streams = state.pipeline.snapshot_telemetry().await;
    let uptime_sec = state.started_at.elapsed().as_secs().max(1);
    let total_out = state.pipeline.total_bytes_out.load(Ordering::Relaxed);
    let viewers_flv: u64 = streams.iter().map(|s| s.viewers_flv).sum();
    let viewers_hls: u64 = streams.iter().map(|s| s.viewers_hls).sum();

    let ingress_bps: u64 = streams.iter().map(|s| s.bitrate_kbps * 1000).sum();
    let egress_bps = if let Ok(mut g) = state.egress_sample.lock() {
        let elapsed_ms = g.0.elapsed().as_millis() as u64;
        if elapsed_ms >= 900 {
            let delta = total_out.saturating_sub(g.1);
            let bps = (delta * 8 * 1000) / elapsed_ms.max(1);
            *g = (std::time::Instant::now(), total_out, bps);
            bps
        } else {
            g.2
        }
    } else {
        0
    };
    let ram_bytes: u64 = read_process_rss_bytes()
        .unwrap_or_else(|| (streams.len() as u64) * 32 * 1024 * 1024 + 8 * 1024 * 1024);

    StatsOverview {
        ingress_bps,
        egress_bps,
        active_publishers: streams.len(),
        viewers_flv,
        viewers_hls,
        ram_bytes,
        uptime_sec,
        master_pid: state.read_master_pid(),
        streams,
    }
}

fn read_process_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let rss_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let ps = if page_size > 0 { page_size as u64 } else { 4096 };
        Some(rss_pages.saturating_mul(ps))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn parse_semver(v: &str) -> (u64, u64, u64) {
    let clean = v.trim().trim_start_matches('v').split('-').next().unwrap_or("0");
    let mut it = clean.split('.').map(|s| s.parse::<u64>().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0))
}

async fn check_github_release() -> serde_json::Value {
    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let out = tokio::process::Command::new("curl")
        .args(["-fsSL", "--max-time", "8", "-H", "User-Agent: nginx-rtmp-v2-kubo", &url])
        .output()
        .await;
    match out {
        Ok(o) if o.status.success() => {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&o.stdout) {
                let tag = v["tag_name"].as_str().unwrap_or("").to_string();
                let latest = tag.trim_start_matches('v').to_string();
                let available = !latest.is_empty() && parse_semver(&latest) > parse_semver(CURRENT_VERSION);
                return serde_json::json!({
                    "current_version": CURRENT_VERSION,
                    "latest_version": latest,
                    "tag": tag,
                    "update_available": available,
                    "changelog": v["body"].as_str().unwrap_or("No release notes."),
                    "release_url": v["html_url"].as_str().unwrap_or(""),
                    "published_at": v["published_at"].as_str().unwrap_or(""),
                });
            }
            serde_json::json!({ "current_version": CURRENT_VERSION, "update_available": false, "error": "Invalid GitHub JSON" })
        }
        Ok(o) => serde_json::json!({
            "current_version": CURRENT_VERSION,
            "update_available": false,
            "error": String::from_utf8_lossy(&o.stderr).trim().to_string(),
        }),
        Err(e) => serde_json::json!({
            "current_version": CURRENT_VERSION,
            "update_available": false,
            "error": format!("curl unavailable: {e}"),
        }),
    }
}

async fn run_ota_update(log_path: std::path::PathBuf) {
    let script = r#"
set -e
REPO_DIR="${NGX_RTMP_RS_DIR:-}"
for d in "$REPO_DIR" /opt/nginx-rtmp-v2-kubo /opt/nginx-rtmp-rs; do
  if [ -n "$d" ] && [ -f "$d/Cargo.toml" ]; then REPO_DIR="$d"; break; fi
done
if [ -z "$REPO_DIR" ]; then echo "Repo directory not found" >&2; exit 1; fi

NGX_BIN="${NGINX_BIN:-$(command -v nginx || echo /usr/local/nginx/sbin/nginx)}"
SVC_NAME="${NGX_RTMP_RS_SERVICE:-}"
if [ -z "$SVC_NAME" ]; then
  if systemctl list-unit-files nginx-rtmp.service >/dev/null 2>&1 && systemctl list-unit-files nginx-rtmp.service | grep -q nginx-rtmp; then
    SVC_NAME="nginx-rtmp"
  else
    SVC_NAME="nginx"
  fi
fi

SLOT_DIR="${NGX_SLOT_DIR:-/var/lib/nginx-rtmp-rs/slots}"
mkdir -p "$SLOT_DIR"

echo "[Slot Active] Service '$SVC_NAME' remains online while building standby slot..."
cd "$REPO_DIR"
echo "Updating repository in $REPO_DIR..."
git fetch origin main
git reset --hard origin/main
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"

NGX_V_OUT="$("$NGX_BIN" -V 2>&1 || true)"
CONF_ARGS="$(printf '%s\n' "$NGX_V_OUT" | sed -n 's/^configure arguments: //p' | head -n1)"
NGX_VER="$(printf '%s\n' "$NGX_V_OUT" | sed -n 's/^nginx version: nginx\/\([0-9.]*\).*/\1/p' | head -n1)"

if printf '%s' "$CONF_ARGS" | grep -q -- '--add-module='; then
  echo "Detected static NGINX build (--add-module=). Building standby slot..."
  SRC_DIR="${NGINX_SRC_DIR:-}"
  for d in "$SRC_DIR" "/usr/local/src/nginx-$NGX_VER" "/opt/nginx-$NGX_VER" "/root/nginx-$NGX_VER"; do
    if [ -n "$d" ] && [ -x "$d/configure" ]; then SRC_DIR="$d"; break; fi
  done
  if [ -z "$SRC_DIR" ] && [ -n "$NGX_VER" ]; then
    echo "Downloading nginx-$NGX_VER source to /usr/local/src/..."
    mkdir -p /usr/local/src
    curl -fsSL "https://nginx.org/download/nginx-${NGX_VER}.tar.gz" -o "/tmp/nginx-${NGX_VER}.tar.gz"
    tar -xzf "/tmp/nginx-${NGX_VER}.tar.gz" -C /usr/local/src
    rm -f "/tmp/nginx-${NGX_VER}.tar.gz"
    SRC_DIR="/usr/local/src/nginx-${NGX_VER}"
  fi
  if [ -z "$SRC_DIR" ] || [ ! -x "$SRC_DIR/configure" ]; then
    echo "NGINX source directory not found. Set NGINX_SRC_DIR." >&2
    exit 1
  fi
  cd "$SRC_DIR"
  eval "./configure $CONF_ARGS"
  make -j"$(nproc 2>/dev/null || echo 2)"
  "$SRC_DIR/objs/nginx" -t
  cp -f "$NGX_BIN" "$SLOT_DIR/nginx.slot_prev"
  install -m 755 "$SRC_DIR/objs/nginx" "$SLOT_DIR/nginx.slot_next"
  SWAP_CMD="sleep 1 && systemctl stop '$SVC_NAME' && install -m 755 '$SLOT_DIR/nginx.slot_next' '${NGX_BIN}.tmp' && mv -f '${NGX_BIN}.tmp' '$NGX_BIN' && (systemctl start '$SVC_NAME' && sleep 2 && systemctl is-active --quiet '$SVC_NAME' || (install -m 755 '$SLOT_DIR/nginx.slot_prev' '${NGX_BIN}.tmp' && mv -f '${NGX_BIN}.tmp' '$NGX_BIN' && systemctl start '$SVC_NAME'))"
else
  echo "Building release dynamic module (.so) in standby slot..."
  cargo build --release -p ngx-rtmp-ffi
  MOD_DST="${NGX_RTMP_RS_MODULE:-/usr/local/nginx/modules/libngx_rtmp_rs.so}"
  [ -f "$MOD_DST" ] && cp -f "$MOD_DST" "$SLOT_DIR/libngx_rtmp_rs.so.slot_prev"
  cp -f "$REPO_DIR/target/release/libngx_rtmp_rs.so" "$SLOT_DIR/libngx_rtmp_rs.so.slot_next"
  SWAP_CMD="sleep 1 && systemctl stop '$SVC_NAME' && cp -f '$SLOT_DIR/libngx_rtmp_rs.so.slot_next' '${MOD_DST}.tmp' && mv -f '${MOD_DST}.tmp' '$MOD_DST' && (systemctl start '$SVC_NAME' && sleep 2 && systemctl is-active --quiet '$SVC_NAME' || ([ -f '$SLOT_DIR/libngx_rtmp_rs.so.slot_prev' ] && cp -f '$SLOT_DIR/libngx_rtmp_rs.so.slot_prev' '${MOD_DST}.tmp' && mv -f '${MOD_DST}.tmp' '$MOD_DST' && systemctl start '$SVC_NAME'))"
fi

echo "Scheduling atomic slot switch (with auto-rollback)..."
if command -v systemd-run >/dev/null 2>&1; then
  systemd-run --quiet --unit="ngx-ota-swap-$$" /bin/sh -c "$SWAP_CMD" >/dev/null 2>&1 || nohup setsid sh -c "$SWAP_CMD" >/dev/null 2>&1 &
else
  nohup setsid sh -c "$SWAP_CMD" >/dev/null 2>&1 &
fi
echo "[UPDATE_DONE] Standby slot verified; switching active slot now."
"#;
    let out = tokio::process::Command::new("bash")
        .arg("-c")
        .arg(script)
        .output()
        .await;
    let mut msg = String::new();
    match out {
        Ok(o) => {
            msg.push_str(&String::from_utf8_lossy(&o.stdout));
            msg.push_str(&String::from_utf8_lossy(&o.stderr));
            if !o.status.success() {
                msg.push_str("\n[UPDATE_FAILED]\n");
            }
        }
        Err(e) => {
            msg.push_str(&format!("Failed to execute update: {e}\n[UPDATE_FAILED]\n"));
        }
    }
    let _ = tokio::fs::write(&log_path, msg.as_bytes()).await;
}

fn tail_file_lines(path: &std::path::Path, max_lines: usize) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(32 * 1024);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.lines().rev().take(max_lines).collect();
    Some(lines.into_iter().rev().collect::<Vec<_>>().join("\n"))
}

fn trigger_nginx_reload(state: &ControlPlaneState) -> String {
    #[cfg(unix)]
    {
        if let Some(pid) = state.read_master_pid() {
            let rc = unsafe { libc::kill(pid, libc::SIGHUP) };
            if rc == 0 {
                return format!("Sent SIGHUP to NGINX master PID {pid}");
            }
            return format!("Failed to send SIGHUP to PID {pid}");
        }
        "NGINX master PID file not found".to_string()
    }
    #[cfg(not(unix))]
    {
        let _ = state;
        "SIGHUP reload is supported on Unix/Linux NGINX hosts".to_string()
    }
}

fn parse_query(q: &str) -> HashMap<String, String> {
    q.split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn send_cors_response(
    writer: &mut tokio::net::tcp::WriteHalf<'_>,
    cors_hdr: &str,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    send_response_ex(writer, status, content_type, body, cors_hdr).await
}

async fn send_response_ex(
    writer: &mut tokio::net::tcp::WriteHalf<'_>,
    status: &str,
    content_type: &str,
    body: &[u8],
    extra_headers: &str,
) -> std::io::Result<()> {
    let cors_line = if extra_headers.contains("Access-Control-Allow-Origin:") {
        ""
    } else {
        "Access-Control-Allow-Origin: *\r\n"
    };
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{cors_line}{extra_headers}Connection: close\r\n\r\n",
        body.len()
    );
    writer.write_all(hdr.as_bytes()).await?;
    writer.write_all(body).await?;
    Ok(())
}
