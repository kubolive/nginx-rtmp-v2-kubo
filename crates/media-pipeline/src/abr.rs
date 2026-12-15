//! Adaptive Bitrate (ABR) multi-rendition grouping and master.m3u8 generator.

use rtmp_protocol::{AudioCodec, VideoCodec};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbrRendition {
    pub stream_name: String,
    pub label: String,
    pub bandwidth_bps: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub video_codec: VideoCodec,
    pub audio_codec: AudioCodec,
}

impl AbrRendition {
    pub fn codec_string(&self) -> String {
        let v = self.video_codec.hls_codec_prefix();
        let a = match self.audio_codec {
            AudioCodec::Aac => "mp4a.40.2",
            AudioCodec::Opus => "Opus",
            AudioCodec::Mp3 => "mp4a.40.34",
            AudioCodec::Unknown(_) => "mp4a.40.2",
        };
        format!("{v},{a}")
    }
}

/// Generates an HLS Master Playlist (`master.m3u8` or `master_ll.m3u8`) for a group of renditions.
pub fn generate_master_playlist(app: &str, renditions: &[AbrRendition]) -> String {
    generate_master_playlist_with_file(app, renditions, "index.m3u8")
}

pub fn generate_master_playlist_with_file(
    app: &str,
    renditions: &[AbrRendition],
    playlist_file: &str,
) -> String {
    let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n");

    let mut sorted = renditions.to_vec();
    sorted.sort_by(|a, b| b.bandwidth_bps.cmp(&a.bandwidth_bps));

    for r in sorted {
        let codecs = r.codec_string();
        let fps_part = if r.fps > 0.0 {
            format!(",FRAME-RATE={:.3}", r.fps)
        } else {
            String::new()
        };
        if r.width > 0 && r.height > 0 {
            out.push_str(&format!(
                "#EXT-X-STREAM-INF:BANDWIDTH={},RESOLUTION={}x{}{},CODECS=\"{}\"\n",
                r.bandwidth_bps.max(128_000),
                r.width,
                r.height,
                fps_part,
                codecs
            ));
        } else {
            out.push_str(&format!(
                "#EXT-X-STREAM-INF:BANDWIDTH={}{},CODECS=\"{}\"\n",
                r.bandwidth_bps.max(128_000),
                fps_part,
                codecs
            ));
        }
        out.push_str(&format!("/{}/{}/{}\n", app, r.stream_name, playlist_file));
    }

    out
}

/// Extracts base group name from a rendition stream name, e.g. `live_1080p` or `ch1_hd` -> `live` / `ch1`.
pub fn infer_abr_group(stream_name: &str) -> String {
    let lower = stream_name.to_ascii_lowercase();
    for suffix in [
        "_1080p", "_720p", "_480p", "_360p", "_240p", "_source", "_4k", "_uhd", "_fhd", "_hd",
        "_sd", "_high", "_mid", "_low", "_orig",
    ] {
        if lower.ends_with(suffix) && stream_name.len() > suffix.len() {
            return stream_name[..stream_name.len() - suffix.len()].to_string();
        }
    }
    stream_name.to_string()
}
