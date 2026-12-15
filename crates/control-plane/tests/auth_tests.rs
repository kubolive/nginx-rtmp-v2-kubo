use control_plane::{handle_http_conn, AuthStore, ControlPlaneState, NginxControlConfig};
use media_pipeline::MediaPipeline;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ngx_rtmp_rs_test_{}_{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn test_first_run_setup_and_basic_auth_store() {
    let dir = temp_dir("auth_store");
    let store = AuthStore::new(dir.clone());
    assert!(!store.is_initialized());

    store.setup_admin("admin", "secret123").expect("setup ok");
    assert!(store.is_initialized());
    assert!(dir.join("auth.json").exists());

    // Second setup must be rejected
    assert!(store.setup_admin("hacker", "123456").is_err());

    assert!(store.verify_credentials("admin", "secret123"));
    assert!(!store.verify_credentials("admin", "wrong"));

    // Plain JSON: hand-added users work immediately, no restart
    let raw = std::fs::read_to_string(dir.join("auth.json")).unwrap();
    assert!(raw.contains("\"password\": \"secret123\""));
    std::fs::write(
        dir.join("auth.json"),
        r#"{"users":[{"username":"admin","password":"secret123"},{"username":"bob","password":"pw"}]}"#,
    )
    .unwrap();
    assert!(store.verify_credentials("bob", "pw"));

    let _ = std::fs::remove_dir_all(&dir);
}

async fn send_http(addr: std::net::SocketAddr, req: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test]
async fn test_http_setup_and_basic_auth_challenge() {
    let dir = temp_dir("http_auth");
    let pipeline = Arc::new(MediaPipeline::new(Some(dir.clone())));
    let mut cfg = NginxControlConfig::default();
    cfg.data_dir = dir.clone();
    let state = Arc::new(ControlPlaneState::new(pipeline, cfg));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            if let Ok((sock, _)) = listener.accept().await {
                let st = Arc::clone(&state);
                tokio::spawn(async move {
                    let _ = handle_http_conn(sock, st).await;
                });
            }
        }
    });

    // 1. Uninitialized status
    let res = send_http(addr, "GET /api/v1/setup/status HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(res.contains("\"initialized\":false"));

    // 2. Setup admin
    let body = r#"{"username":"operator","password":"pass9999"}"#;
    let setup_req = format!(
        "POST /api/v1/setup HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let res = send_http(addr, &setup_req).await;
    assert!(res.starts_with("HTTP/1.1 200 OK"));

    // 3. Setup locked permanently
    let res = send_http(addr, &setup_req).await;
    assert!(res.starts_with("HTTP/1.1 403 Forbidden"));

    // 4. /panel is public (login form lives inside it); API without session -> 401 JSON
    let res = send_http(addr, "GET /panel HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(res.starts_with("HTTP/1.1 200 OK"));
    let res = send_http(addr, "GET /api/v1/streams HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(res.starts_with("HTTP/1.1 401 Unauthorized"));
    let res = send_http(addr, "GET /api/v1/session HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(res.starts_with("HTTP/1.1 401 Unauthorized"));

    // 4b. Session login: wrong password rejected, right password sets cookie usable on /panel
    let bad = r#"{"username":"operator","password":"nope"}"#;
    let res = send_http(addr, &format!("POST /api/v1/login HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}", bad.len(), bad)).await;
    assert!(res.starts_with("HTTP/1.1 401 Unauthorized"));
    let good = r#"{"username":"operator","password":"pass9999"}"#;
    let res = send_http(addr, &format!("POST /api/v1/login HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}", good.len(), good)).await;
    assert!(res.starts_with("HTTP/1.1 200 OK"));
    let cookie = res
        .lines()
        .find_map(|l| l.strip_prefix("Set-Cookie: "))
        .and_then(|c| c.split(';').next())
        .expect("session cookie")
        .to_string();
    let res = send_http(addr, &format!("GET /api/v1/session HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\n\r\n")).await;
    assert!(res.starts_with("HTTP/1.1 200 OK"));
    let res = send_http(addr, &format!("POST /api/v1/logout HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\nContent-Length: 0\r\n\r\n")).await;
    assert!(res.starts_with("HTTP/1.1 200 OK"));
    let res = send_http(addr, &format!("GET /api/v1/session HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\n\r\n")).await;
    assert!(res.starts_with("HTTP/1.1 401 Unauthorized"));

    // 5. Cached browser Basic credentials must NOT keep a logged-out user signed in
    let res = send_http(
        addr,
        "GET /api/v1/session HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic b3BlcmF0b3I6cGFzczk5OTk=\r\n\r\n",
    )
    .await;
    assert!(res.starts_with("HTTP/1.1 401 Unauthorized"));

    // 6. CORS defaults to * and switches to configured host when set
    let res = send_http(addr, "OPTIONS /live/cam1/index.m3u8 HTTP/1.1\r\nHost: localhost\r\nOrigin: https://player.example.com\r\n\r\n").await;
    assert!(res.starts_with("HTTP/1.1 204 No Content"));
    assert!(res.contains("Access-Control-Allow-Origin: *"));

    let res = send_http(addr, &format!("POST /api/v1/login HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}", good.len(), good)).await;
    let cookie2 = res.lines().find_map(|l| l.strip_prefix("Set-Cookie: ")).and_then(|c| c.split(';').next()).unwrap().to_string();
    let cors_body = r#"{"allowed_origins":"https://player.example.com"}"#;
    let res = send_http(addr, &format!("POST /api/v1/cors/config HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie2}\r\nContent-Length: {}\r\n\r\n{}", cors_body.len(), cors_body)).await;
    assert!(res.starts_with("HTTP/1.1 200 OK"));

    let res = send_http(addr, "OPTIONS /live/cam1/index.m3u8 HTTP/1.1\r\nHost: localhost\r\nOrigin: https://player.example.com\r\n\r\n").await;
    assert!(res.contains("Access-Control-Allow-Origin: https://player.example.com"));

    // 7. Play Token: lock_format + bind_ip + query & path formats
    let tok_cfg = r#"{"enabled":true,"secret_key":"mysecret","lock_format":true,"bind_ip":false}"#;
    let res = send_http(addr, &format!("POST /api/v1/token/config HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie2}\r\nContent-Length: {}\r\n\r\n{}", tok_cfg.len(), tok_cfg)).await;
    assert!(res.starts_with("HTTP/1.1 200 OK"));

    // Missing token -> 403
    let res = send_http(addr, "GET /live/cam1/index.m3u8 HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(res.starts_with("HTTP/1.1 403 Forbidden"));

    // Sign via API and test wrong format rejected (403) vs right format passes token check (404 stream not live)
    let sign_req = r#"{"app":"live","stream":"cam1","format":"hls","ttl_sec":600}"#;
    let res = send_http(addr, &format!("POST /api/v1/token/sign HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie2}\r\nContent-Length: {}\r\n\r\n{}", sign_req.len(), sign_req)).await;
    assert!(res.starts_with("HTTP/1.1 200 OK"));
    let body_json: serde_json::Value = serde_json::from_str(res.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    let q_url = body_json["query_url"].as_str().unwrap();
    let p_url = body_json["path_url"].as_str().unwrap();
    let tok = body_json["token"].as_str().unwrap();
    let exp = body_json["exp"].as_u64().unwrap();

    let res = send_http(addr, &format!("GET {q_url} HTTP/1.1\r\nHost: localhost\r\n\r\n")).await;
    assert!(res.starts_with("HTTP/1.1 404 Not Found")); // passed token, stream just isn't live
    let res = send_http(addr, &format!("GET {p_url} HTTP/1.1\r\nHost: localhost\r\n\r\n")).await;
    assert!(res.starts_with("HTTP/1.1 404 Not Found")); // path-based passed token
    // Format locked to hls -> llhls must be 403
    let res = send_http(addr, &format!("GET /live/cam1/master_ll.m3u8?token={tok}&exp={exp} HTTP/1.1\r\nHost: localhost\r\n\r\n")).await;
    assert!(res.starts_with("HTTP/1.1 403 Forbidden"));
    // Segment requests without token must also be rejected (403)
    let res = send_http(addr, "GET /live/cam1/seg_1.ts HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(res.starts_with("HTTP/1.1 403 Forbidden"));
    let res = send_http(addr, &format!("GET /live/cam1/seg_1.ts?token={tok}&exp={exp} HTTP/1.1\r\nHost: localhost\r\n\r\n")).await;
    assert!(res.starts_with("HTTP/1.1 404 Not Found"));

    let _ = std::fs::remove_dir_all(&dir);
}
