//! Lock-free bridge between NGINX's non-blocking event loop (`ngx_event_t`)
//! and the dedicated multi-threaded `tokio` media & control-plane runtime.

use bytes::Bytes;
use control_plane::{run_http_control_plane, ControlPlaneState, NginxControlConfig};
use crossbeam_channel::{Receiver, Sender};
use media_pipeline::MediaPipeline;
use rtmp_protocol::{RtmpSession, SessionAction};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;

#[derive(Debug)]
pub enum BridgeEvent {
    SocketBytes { session_id: u64, data: Bytes },
    SocketClosed { session_id: u64 },
}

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
    pub tokio_rt: Runtime,
    pub pipeline: Arc<MediaPipeline>,
    pub control_state: Arc<ControlPlaneState>,
    pub event_tx: Sender<BridgeEvent>,
    next_session_id: AtomicU64,
}

static GLOBAL_ENGINE: OnceLock<Arc<EngineRuntime>> = OnceLock::new();

pub fn start_engine(cfg: EngineConfig) -> Result<Arc<EngineRuntime>, std::io::Error> {
    if let Some(existing) = GLOBAL_ENGINE.get() {
        return Ok(Arc::clone(existing));
    }

    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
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
    let (event_tx, event_rx) = crossbeam_channel::bounded::<BridgeEvent>(4096);

    let engine = Arc::new(EngineRuntime {
        tokio_rt,
        pipeline: Arc::clone(&pipeline),
        control_state: Arc::clone(&control_state),
        event_tx,
        next_session_id: AtomicU64::new(1),
    });

    // Spawn HTTP Control Plane + /panel + HTTP-FLV + LL-HLS + DVR
    let ctrl_addr = cfg.control_listen.clone();
    let ctrl_st = Arc::clone(&control_state);
    engine.tokio_rt.spawn(async move {
        let _ = run_http_control_plane(&ctrl_addr, ctrl_st).await;
    });

    // Spawn RTMP/E-RTMP ingest listener
    let rtmp_addr = cfg.rtmp_listen.clone();
    let eng_clone = Arc::clone(&engine);
    engine.tokio_rt.spawn(async move {
        let _ = run_rtmp_listener(&rtmp_addr, eng_clone).await;
    });

    // Spawn lock-free bridge consumer for NGINX-posted socket events
    engine.tokio_rt.spawn(async move {
        consume_ngx_bridge_events(event_rx).await;
    });

    let _ = GLOBAL_ENGINE.set(Arc::clone(&engine));
    Ok(engine)
}

async fn consume_ngx_bridge_events(rx: Receiver<BridgeEvent>) {
    while let Ok(evt) = rx.recv() {
        match evt {
            BridgeEvent::SocketBytes { .. } => {}
            BridgeEvent::SocketClosed { .. } => {}
        }
    }
}

async fn run_rtmp_listener(addr: &str, engine: Arc<EngineRuntime>) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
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

    if let Some(key) = &session.stream_key {
        engine.pipeline.on_publish_stop(key, session_id);
    }
    Ok(())
}
