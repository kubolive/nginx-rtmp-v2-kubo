//! Multi-threaded `tokio` media & control-plane runtime hosted inside NGINX worker 0.

use control_plane::{run_http_control_plane_with_listener, ControlPlaneState, NginxControlConfig};
use media_pipeline::MediaPipeline;
use rtmp_protocol::{RtmpSession, SessionAction};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub rtmp_listen: String,
    pub control_listen: String,
    pub data_dir: PathBuf,
    pub dvr_spillover_dir: Option<PathBuf>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            rtmp_listen: "0.0.0.0:1935".to_string(),
            control_listen: "127.0.0.1:8080".to_string(),
            data_dir: PathBuf::from("/var/lib/ngx-rtmp-rs"),
            dvr_spillover_dir: None,
        }
    }
}

pub struct EngineRuntime {
    pub tokio_rt: Mutex<Option<Runtime>>,
    pub pipeline: Arc<MediaPipeline>,
    pub control_state: Arc<ControlPlaneState>,
    pub next_session_id: AtomicU64,
}

static GLOBAL_ENGINE: Mutex<Option<Arc<EngineRuntime>>> = Mutex::new(None);

pub fn start_engine(cfg: EngineConfig) -> Result<Arc<EngineRuntime>, std::io::Error> {
    if let Ok(guard) = GLOBAL_ENGINE.lock() {
        if let Some(existing) = guard.as_ref() {
            return Ok(Arc::clone(existing));
        }
    }

    #[cfg(target_os = "linux")]
    unsafe {
        libmimalloc_sys::mi_option_set(libmimalloc_sys::mi_option_purge_delay, 0);
    }

    let threads = std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(2, 4))
        .unwrap_or(2);
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .thread_name("ngx-rtmp-rs")
        .enable_all()
        .build()?;

    let data_dir = cfg.data_dir.clone();
    let spillover = cfg.dvr_spillover_dir.clone().or_else(|| Some(data_dir.clone()));
    let pipeline = Arc::new(MediaPipeline::new(spillover));
    let mut nginx_cfg = NginxControlConfig::default();
    nginx_cfg.data_dir = data_dir;
    let control_state = Arc::new(ControlPlaneState::new(
        Arc::clone(&pipeline),
        nginx_cfg,
    ));

    // Fail-fast: bind both listeners before returning NGX_OK to NGINX
    let http_listener = tokio_rt.block_on(TcpListener::bind(&cfg.control_listen)).map_err(|e| {
        eprintln!("[ngx-rtmp-rs] Failed to bind HTTP control plane {}: {e}", cfg.control_listen);
        e
    })?;
    let rtmp_listener = tokio_rt.block_on(TcpListener::bind(&cfg.rtmp_listen)).map_err(|e| {
        eprintln!("[ngx-rtmp-rs] Failed to bind RTMP listener {}: {e}", cfg.rtmp_listen);
        e
    })?;

    let engine = Arc::new(EngineRuntime {
        tokio_rt: Mutex::new(Some(tokio_rt)),
        pipeline: Arc::clone(&pipeline),
        control_state: Arc::clone(&control_state),
        next_session_id: AtomicU64::new(1),
    });

    if let Ok(rt_guard) = engine.tokio_rt.lock() {
        if let Some(rt) = rt_guard.as_ref() {
            let ctrl_st = Arc::clone(&control_state);
            rt.spawn(async move {
                let _ = run_http_control_plane_with_listener(http_listener, ctrl_st).await;
            });
            let eng_clone = Arc::clone(&engine);
            rt.spawn(async move {
                let _ = run_rtmp_listener(rtmp_listener, eng_clone).await;
            });
            let eng_relay = Arc::clone(&engine);
            rt.spawn(async move {
                crate::relay_runner::run_relay_supervisor(eng_relay).await;
            });
            let pipe_gc = Arc::clone(&pipeline);
            rt.spawn(async move {
                let mut ticker = tokio::time::interval(tokio::time::Duration::from_secs(300));
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    pipe_gc.run_dvr_gc().await;
                    #[cfg(target_os = "linux")]
                    unsafe {
                        libmimalloc_sys::mi_collect(true);
                        libc::malloc_trim(0);
                    }
                }
            });
        }
    }

    if let Ok(mut guard) = GLOBAL_ENGINE.lock() {
        *guard = Some(Arc::clone(&engine));
    }
    Ok(engine)
}

pub fn shutdown_engine() {
    if let Ok(mut guard) = GLOBAL_ENGINE.lock() {
        if let Some(engine) = guard.take() {
            if let Ok(mut rt_guard) = engine.tokio_rt.lock() {
                if let Some(rt) = rt_guard.take() {
                    rt.shutdown_timeout(std::time::Duration::from_secs(2));
                }
            }
        }
    }
}

async fn run_rtmp_listener(listener: TcpListener, engine: Arc<EngineRuntime>) -> std::io::Result<()> {
    loop {
        let (socket, _) = listener.accept().await?;
        let sid = engine.next_session_id.fetch_add(1, Ordering::Relaxed);
        let eng = Arc::clone(&engine);
        tokio::spawn(async move {
            let _ = handle_rtmp_connection(socket, sid, eng).await;
        });
    }
}

async fn handle_rtmp_connection(
    mut socket: TcpStream,
    session_id: u64,
    engine: Arc<EngineRuntime>,
) -> std::io::Result<()> {
    use rtmp_protocol::SessionState;

    let peer_ip = socket
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default();
    let mut session = RtmpSession::new(session_id, engine.pipeline.publisher_registry.clone());
    let mut buf = vec![0u8; 64 * 1024];

    loop {
        if engine.pipeline.is_session_kicked(session_id) {
            break;
        }

        let wd = engine.pipeline.rtmp_watchdog.read().await.clone();
        let timeout_ms = match session.state {
            SessionState::Handshake | SessionState::Connected => wd.connect_timeout_ms,
            _ => wd.idle_timeout_ms,
        };

        let read_res = tokio::time::timeout(
            tokio::time::Duration::from_millis(timeout_ms),
            socket.read(&mut buf),
        )
        .await;

        let n = match read_res {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => n,
            Ok(Err(_)) | Err(_) => {
                // Timeout (no RTMP connect or idle media) or socket error -> disconnect
                break;
            }
        };

        let actions = match session.feed_bytes(&buf[..n]) {
            Ok(a) => a,
            Err(_) => break,
        };

        for action in actions {
            match action {
                SessionAction::SendBytes(out) => {
                    if socket.write_all(&out).await.is_err() {
                        if let Some(key) = &session.stream_key {
                            engine.pipeline.on_publish_stop(key, session_id);
                        }
                        return Ok(());
                    }
                }
                SessionAction::KickPublisher {
                    old_session_id,
                    key,
                } => {
                    engine
                        .pipeline
                        .kicked_sessions
                        .insert(old_session_id, key.full_path());
                }
                SessionAction::PublishStarted { session_id, key } => {
                    if !engine.pipeline.is_publish_allowed(&key, &peer_ip) {
                        engine.pipeline.kicked_sessions.remove(&session_id);
                        return Ok(());
                    }
                    engine.pipeline.on_publish_start(&key, session_id);
                }
                SessionAction::MediaReceived {
                    key,
                    frame,
                    raw_flv_tag,
                } => {
                    engine.pipeline.ingest_media(&key, frame, raw_flv_tag).await;
                }
                SessionAction::PlayStarted { .. } => {}
                SessionAction::Closed { .. } => {
                    if let Some(key) = &session.stream_key {
                        engine.pipeline.on_publish_stop(key, session_id);
                    }
                    return Ok(());
                }
            }
        }
    }

    engine.pipeline.kicked_sessions.remove(&session_id);
    if let Some(key) = &session.stream_key {
        engine.pipeline.on_publish_stop(key, session_id);
    }
    Ok(())
}
