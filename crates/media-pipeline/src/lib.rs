//! Core media pipeline: B-frame normalizer, zero-copy FLV fan-out, ABR,
//! Traditional HLS (MPEG-TS), LL-HLS (fMP4), MPEG-DASH (ClearKey cenc), and MKV/IDX DVR.

pub mod abr;
pub mod dash;
pub mod drm;
pub mod dvr;
pub mod flv;
pub mod fmp4;
pub mod llhls;
pub mod mpegts;
pub mod normalizer;
pub mod relay;
pub mod router;

pub use abr::{generate_master_playlist, generate_master_playlist_with_file, infer_abr_group, AbrRendition};
pub use dash::{
    build_clearkey_license_json, build_clearkey_license_json_multi, parse_kid_hex, render_mpd,
    serve_dash_init, serve_dash_init_for_kid, serve_dash_segment, DashManifestParams,
};
pub use drm::{DrmConfig, DrmManager, KeyStorageMode};
pub use dvr::{
    parse_dvr_index_filename, parse_timeshift_filename, DvrConfig, DvrEngine, GopEntry,
};
pub use flv::{encode_flv_tag, flv_stream_header, GopCache};
pub use fmp4::{
    build_init_mp4, build_init_mp4_av, build_init_mp4_protected, build_media_fragment,
    build_media_fragment_av, AudioConfig, AudioSample, Fmp4Sample, ProtectionScheme,
};
pub use llhls::{await_llhls_playlist, LlHlsConfig, LlHlsMuxer, LlHlsPart, LlHlsSegment};
pub use mpegts::{MpegTsMuxer, TsSegment};
pub use normalizer::{BFrameNormalizer, NormalizedVideoFrame, SoftSegmentWindow};
pub use relay::{RelayConfig, RelayPullRule, RelayPushRule, RelayStatusEntry};
pub use router::{parse_h264_avcc_dimensions, MediaPipeline, StreamContext, StreamTelemetry};
