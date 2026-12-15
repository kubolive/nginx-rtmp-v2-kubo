use control_plane::{run_http_control_plane, ControlPlaneState, NginxControlConfig};
use media_pipeline::MediaPipeline;
use rtmp_protocol::StreamKey;
use std::sync::Arc;

#[tokio::main]
async fn main() {
    let dir = std::env::temp_dir().join("ngx_rtmp_rs_preview");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pipeline = Arc::new(MediaPipeline::new(Some(dir.clone())));
    let mut cfg = NginxControlConfig::default();
    cfg.data_dir = dir;
    let state = Arc::new(ControlPlaneState::new(Arc::clone(&pipeline), cfg));
    let _ = state.auth.setup_admin("admin", "demo1234");
    let ctx = pipeline.on_publish_start(&StreamKey::new("live", "demo_1080p"), 1);
    ctx.width.store(1920, std::sync::atomic::Ordering::Relaxed);
    ctx.height.store(1080, std::sync::atomic::Ordering::Relaxed);
    ctx.measured_fps_x10.store(600, std::sync::atomic::Ordering::Relaxed);
    ctx.measured_kbps.store(4500, std::sync::atomic::Ordering::Relaxed);
    ctx.viewers_flv.store(12, std::sync::atomic::Ordering::Relaxed);
    ctx.viewers_hls.store(48, std::sync::atomic::Ordering::Relaxed);

    println!("Preview listening on http://127.0.0.1:18090/panel (admin / demo1234)");
    run_http_control_plane("127.0.0.1:18090", state).await.unwrap();
}
