use crate::bridge::EngineRuntime;
use media_pipeline::{RelayPullRule, RelayPushRule, RelayStatusEntry, StreamContext};
use rtmp_protocol::{ClientAction, RtmpClientRole, RtmpClientSession, RtmpUrl, StreamKey};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio::time::{sleep, Duration};
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

trait RelayStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> RelayStream for T {}

fn tls_connector() -> &'static TlsConnector {
    static CONN: OnceLock<TlsConnector> = OnceLock::new();
    CONN.get_or_init(|| {
        let mut root_store = RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = ClientConfig::builder_with_provider(Arc::new(
            tokio_rustls::rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("rustls versions")
        .with_root_certificates(root_store)
        .with_no_client_auth();
        TlsConnector::from(Arc::new(cfg))
    })
}

async fn connect_relay_stream(url: &RtmpUrl) -> Result<Box<dyn RelayStream>, String> {
    let tcp = TcpStream::connect(url.socket_addr())
        .await
        .map_err(|e| format!("connect failed: {e}"))?;
    if !url.use_tls {
        return Ok(Box::new(tcp));
    }
    let server_name = ServerName::try_from(url.host.clone())
        .map_err(|_| format!("invalid TLS host: {}", url.host))?;
    let tls = tls_connector()
        .connect(server_name, tcp)
        .await
        .map_err(|e| format!("TLS handshake failed: {e}"))?;
    Ok(Box::new(tls))
}

pub async fn run_relay_supervisor(engine: Arc<EngineRuntime>) {
    let mut active_pulls: HashMap<String, (String, JoinHandle<()>)> = HashMap::new();
    let mut active_pushes: HashMap<String, (String, JoinHandle<()>)> = HashMap::new();

    loop {
        let cfg = engine.pipeline.relay_config.read().await.clone();

        // 1. Reconcile Pull rules
        let mut wanted_pull_ids = HashSet::new();
        for rule in &cfg.pulls {
            if !rule.enabled {
                continue;
            }
            wanted_pull_ids.insert(rule.id.clone());
            let sig = format!("{}|{}|{}|{}", rule.app, rule.stream, rule.source_url, rule.reconnect_ms);
            let needs_spawn = match active_pulls.get(&rule.id) {
                Some((old_sig, handle)) => *old_sig != sig || handle.is_finished(),
                None => true,
            };
            if needs_spawn {
                if let Some((_, old_handle)) = active_pulls.remove(&rule.id) {
                    old_handle.abort();
                }
                let eng = Arc::clone(&engine);
                let r = rule.clone();
                let handle = tokio::spawn(async move {
                    run_pull_worker(eng, r).await;
                });
                active_pulls.insert(rule.id.clone(), (sig, handle));
            }
        }
        active_pulls.retain(|id, (_, handle)| {
            if !wanted_pull_ids.contains(id) {
                handle.abort();
                false
            } else {
                true
            }
        });

        // 2. Reconcile Push rules against active streams
        let mut wanted_push_keys = HashSet::new();
        let streams: Vec<Arc<StreamContext>> = engine
            .pipeline
            .streams
            .iter()
            .map(|e| Arc::clone(e.value()))
            .collect();

        for ctx in streams {
            for rule in &cfg.pushes {
                if !rule.matches(&ctx.key.app, &ctx.key.name) {
                    continue;
                }
                let task_key = format!("push:{}:{}", rule.id, ctx.key.full_path());
                wanted_push_keys.insert(task_key.clone());
                let sig = format!(
                    "{}|{}|{}|{}",
                    ctx.key.full_path(),
                    rule.target_url,
                    rule.reconnect_ms,
                    ctx.publisher_session_id.load(Ordering::Relaxed)
                );
                let needs_spawn = match active_pushes.get(&task_key) {
                    Some((old_sig, handle)) => *old_sig != sig || handle.is_finished(),
                    None => true,
                };
                if needs_spawn {
                    if let Some((_, old_handle)) = active_pushes.remove(&task_key) {
                        old_handle.abort();
                    }
                    let eng = Arc::clone(&engine);
                    let r = rule.clone();
                    let c = Arc::clone(&ctx);
                    let tk = task_key.clone();
                    let handle = tokio::spawn(async move {
                        run_push_worker(eng, r, c, tk).await;
                    });
                    active_pushes.insert(task_key, (sig, handle));
                }
            }
        }
        active_pushes.retain(|k, (_, handle)| {
            if !wanted_push_keys.contains(k) {
                handle.abort();
                false
            } else {
                true
            }
        });

        // Clean up status entries for removed/disabled rules
        let mut active_status_keys = HashSet::new();
        for id in &wanted_pull_ids {
            active_status_keys.insert(format!("pull:{id}"));
        }
        for k in &wanted_push_keys {
            active_status_keys.insert(k.clone());
        }
        engine
            .pipeline
            .relay_statuses
            .retain(|k, _| active_status_keys.contains(k));

        sleep(Duration::from_millis(1000)).await;
    }
}

fn update_status(
    engine: &EngineRuntime,
    status_key: &str,
    id: &str,
    kind: &str,
    app: &str,
    stream: &str,
    url: &str,
    state: &str,
    last_error: Option<String>,
    bytes_transferred: u64,
) {
    engine.pipeline.relay_statuses.insert(
        status_key.to_string(),
        RelayStatusEntry {
            id: id.to_string(),
            kind: kind.to_string(),
            app: app.to_string(),
            stream: stream.to_string(),
            url: url.to_string(),
            state: state.to_string(),
            last_error,
            bytes_transferred,
        },
    );
}

async fn run_pull_worker(engine: Arc<EngineRuntime>, rule: RelayPullRule) {
    let status_key = format!("pull:{}", rule.id);
    let key = StreamKey::new(rule.app.clone(), rule.stream.clone());
    let mut total_bytes: u64 = 0;

    loop {
        let parsed = match RtmpUrl::parse(&rule.source_url) {
            Ok(u) => u,
            Err(e) => {
                update_status(
                    &engine,
                    &status_key,
                    &rule.id,
                    "pull",
                    &rule.app,
                    &rule.stream,
                    &rule.source_url,
                    "error",
                    Some(format!("Invalid URL: {e}")),
                    total_bytes,
                );
                sleep(Duration::from_millis(rule.reconnect_ms.max(1000))).await;
                continue;
            }
        };

        update_status(
            &engine,
            &status_key,
            &rule.id,
            "pull",
            &rule.app,
            &rule.stream,
            &rule.source_url,
            "connecting",
            None,
            total_bytes,
        );

        let sid = engine.next_session_id.fetch_add(1, Ordering::Relaxed);
        let err_msg = match connect_relay_stream(&parsed).await {
            Ok(mut socket) => {
                let mut client = RtmpClientSession::new(RtmpClientRole::Pull, parsed);
                let mut published = false;
                let mut buf = vec![0u8; 64 * 1024];
                let mut reason = String::from("disconnected");

                if let Ok(c0c1) = client.start_handshake() {
                    if socket.write_all(&c0c1).await.is_err() {
                        reason = "failed to send handshake".to_string();
                    } else {
                        loop {
                            let read_res = tokio::time::timeout(
                                Duration::from_secs(15),
                                socket.read(&mut buf),
                            )
                            .await;
                            let n = match read_res {
                                Ok(Ok(0)) => {
                                    reason = "remote closed".to_string();
                                    break;
                                }
                                Ok(Ok(n)) => n,
                                Ok(Err(e)) => {
                                    reason = format!("read error: {e}");
                                    break;
                                }
                                Err(_) => {
                                    reason = "read timeout".to_string();
                                    break;
                                }
                            };
                            total_bytes = total_bytes.saturating_add(n as u64);

                            let actions = match client.feed_bytes(&buf[..n]) {
                                Ok(a) => a,
                                Err(e) => {
                                    reason = format!("protocol error: {e}");
                                    break;
                                }
                            };

                            let mut closed = false;
                            for act in actions {
                                match act {
                                    ClientAction::SendBytes(out) => {
                                        if socket.write_all(&out).await.is_err() {
                                            reason = "write error".to_string();
                                            closed = true;
                                            break;
                                        }
                                    }
                                    ClientAction::PlayStarted { .. } => {
                                        if !published {
                                            engine.pipeline.on_publish_start(&key, sid);
                                            published = true;
                                        }
                                        update_status(
                                            &engine,
                                            &status_key,
                                            &rule.id,
                                            "pull",
                                            &rule.app,
                                            &rule.stream,
                                            &rule.source_url,
                                            "connected",
                                            None,
                                            total_bytes,
                                        );
                                    }
                                    ClientAction::MediaReceived { frame, raw_tag } => {
                                        if !published {
                                            engine.pipeline.on_publish_start(&key, sid);
                                            published = true;
                                        }
                                        update_status(
                                            &engine,
                                            &status_key,
                                            &rule.id,
                                            "pull",
                                            &rule.app,
                                            &rule.stream,
                                            &rule.source_url,
                                            "connected",
                                            None,
                                            total_bytes,
                                        );
                                        engine.pipeline.ingest_media(&key, frame, raw_tag).await;
                                    }
                                    ClientAction::Closed { reason: r } => {
                                        reason = r;
                                        closed = true;
                                        break;
                                    }
                                    ClientAction::ReadyToPublish { .. } => {}
                                }
                            }
                            if closed {
                                break;
                            }
                        }
                    }
                }
                if published {
                    engine.pipeline.on_publish_stop(&key, sid);
                }
                reason
            }
            Err(e) => e,
        };

        update_status(
            &engine,
            &status_key,
            &rule.id,
            "pull",
            &rule.app,
            &rule.stream,
            &rule.source_url,
            "error",
            Some(err_msg),
            total_bytes,
        );
        sleep(Duration::from_millis(rule.reconnect_ms.max(1000))).await;
    }
}

async fn run_push_worker(
    engine: Arc<EngineRuntime>,
    rule: RelayPushRule,
    ctx: Arc<StreamContext>,
    status_key: String,
) {
    let mut total_bytes: u64 = 0;

    loop {
        let parsed = match RtmpUrl::parse(&rule.target_url) {
            Ok(u) => u,
            Err(e) => {
                update_status(
                    &engine,
                    &status_key,
                    &rule.id,
                    "push",
                    &ctx.key.app,
                    &ctx.key.name,
                    &rule.target_url,
                    "error",
                    Some(format!("Invalid URL: {e}")),
                    total_bytes,
                );
                sleep(Duration::from_millis(rule.reconnect_ms.max(1000))).await;
                continue;
            }
        };

        update_status(
            &engine,
            &status_key,
            &rule.id,
            "push",
            &ctx.key.app,
            &ctx.key.name,
            &rule.target_url,
            "connecting",
            None,
            total_bytes,
        );

        let err_msg = match connect_relay_stream(&parsed).await {
            Ok(mut socket) => {
                let mut client = RtmpClientSession::new(RtmpClientRole::Push, parsed);
                let mut buf = vec![0u8; 32 * 1024];
                let mut reason = String::from("disconnected");

                if let Ok(c0c1) = client.start_handshake() {
                    if socket.write_all(&c0c1).await.is_err() {
                        reason = "handshake write failed".to_string();
                    } else {
                        let mut ready = false;
                        // Phase 1: complete handshake + connect + publish
                        while !ready {
                            let read_res = tokio::time::timeout(
                                Duration::from_secs(10),
                                socket.read(&mut buf),
                            )
                            .await;
                            let n = match read_res {
                                Ok(Ok(0)) => {
                                    reason = "remote closed during setup".to_string();
                                    break;
                                }
                                Ok(Ok(n)) => n,
                                Ok(Err(e)) => {
                                    reason = format!("read error: {e}");
                                    break;
                                }
                                Err(_) => {
                                    reason = "setup timeout".to_string();
                                    break;
                                }
                            };

                            let actions = match client.feed_bytes(&buf[..n]) {
                                Ok(a) => a,
                                Err(e) => {
                                    reason = format!("protocol error: {e}");
                                    break;
                                }
                            };

                            let mut closed = false;
                            for act in actions {
                                match act {
                                    ClientAction::SendBytes(out) => {
                                        if socket.write_all(&out).await.is_err() {
                                            reason = "write error".to_string();
                                            closed = true;
                                            break;
                                        }
                                    }
                                    ClientAction::ReadyToPublish { .. } => {
                                        ready = true;
                                    }
                                    ClientAction::Closed { reason: r } => {
                                        reason = r;
                                        closed = true;
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                            if closed {
                                break;
                            }
                        }

                        // Phase 2: send cached sequence headers then stream live media
                        if ready {
                            update_status(
                                &engine,
                                &status_key,
                                &rule.id,
                                "push",
                                &ctx.key.app,
                                &ctx.key.name,
                                &rule.target_url,
                                "connected",
                                None,
                                total_bytes,
                            );

                            if let Some(vseq) = ctx.raw_video_seq.read().await.clone() {
                                let pkt = client.encode_media(&vseq);
                                total_bytes = total_bytes.saturating_add(pkt.len() as u64);
                                if socket.write_all(&pkt).await.is_err() {
                                    ready = false;
                                }
                            }
                            if ready {
                                if let Some(aseq) = ctx.raw_audio_seq.read().await.clone() {
                                    let pkt = client.encode_media(&aseq);
                                    total_bytes = total_bytes.saturating_add(pkt.len() as u64);
                                    if socket.write_all(&pkt).await.is_err() {
                                        ready = false;
                                    }
                                }
                            }

                            if ready {
                                let mut rx = ctx.rtmp_tx.subscribe();
                                loop {
                                    tokio::select! {
                                        recv_res = rx.recv() => {
                                            match recv_res {
                                                Ok(raw_msg) => {
                                                    let pkt = client.encode_media(&raw_msg);
                                                    total_bytes = total_bytes.saturating_add(pkt.len() as u64);
                                                    if socket.write_all(&pkt).await.is_err() {
                                                        reason = "remote write error".to_string();
                                                        break;
                                                    }
                                                    update_status(
                                                        &engine,
                                                        &status_key,
                                                        &rule.id,
                                                        "push",
                                                        &ctx.key.app,
                                                        &ctx.key.name,
                                                        &rule.target_url,
                                                        "connected",
                                                        None,
                                                        total_bytes,
                                                    );
                                                }
                                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                                    reason = "local stream stopped".to_string();
                                                    break;
                                                }
                                            }
                                        }
                                        read_res = socket.read(&mut buf) => {
                                            match read_res {
                                                Ok(0) => {
                                                    reason = "remote closed".to_string();
                                                    break;
                                                }
                                                Ok(n) => {
                                                    if let Ok(actions) = client.feed_bytes(&buf[..n]) {
                                                        for act in actions {
                                                            if let ClientAction::SendBytes(out) = act {
                                                                let _ = socket.write_all(&out).await;
                                                            }
                                                        }
                                                    }
                                                }
                                                Err(e) => {
                                                    reason = format!("remote read error: {e}");
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                reason
            }
            Err(e) => e,
        };

        update_status(
            &engine,
            &status_key,
            &rule.id,
            "push",
            &ctx.key.app,
            &ctx.key.name,
            &rule.target_url,
            "error",
            Some(err_msg),
            total_bytes,
        );
        sleep(Duration::from_millis(rule.reconnect_ms.max(1000))).await;
    }
}
