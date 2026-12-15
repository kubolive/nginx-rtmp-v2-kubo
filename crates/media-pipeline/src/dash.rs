//! MPEG-DASH Manifest (`manifest.mpd`) & ClearKey `cenc` (AES-128-CTR) Delivery.
//! Reuses the clear fMP4 segments from `LlHlsMuxer` in RAM.

use crate::abr::AbrRendition;
use crate::fmp4::{build_init_mp4_av, encrypt_fragment_cenc_ctr};
use crate::llhls::LlHlsMuxer;
use bytes::Bytes;

pub struct DashManifestParams<'a> {
    pub app: &'a str,
    pub representations: &'a [AbrRendition],
    pub start_number: u64,
    pub segment_duration_ms: u64,
    /// `(msn, base_dts_ms, duration_ms, dash_kid)`
    pub segments: &'a [(u64, u64, u64, [u8; 16])],
    pub clearkey_enabled: bool,
    pub dash_kid: [u8; 16],
}

pub fn render_mpd(params: &DashManifestParams<'_>) -> String {
    let min_buf_sec = ((params.segment_duration_ms as f64 / 1000.0).ceil() as u64).max(2);
    let mut out = String::with_capacity(2048);
    out.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    out.push_str(&format!(
        "<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\" \
         xmlns:cenc=\"urn:mpeg:cenc:2013\" \
         type=\"dynamic\" \
         minimumUpdatePeriod=\"PT2S\" \
         minBufferTime=\"PT{}S\" \
         timeShiftBufferDepth=\"PT60S\" \
         availabilityStartTime=\"1970-01-01T00:00:00Z\" \
         profiles=\"urn:mpeg:dash:profile:isoff-live:2011\">\n",
        min_buf_sec
    ));

    // Split into Periods whenever dash_kid rotates so players request the new KID cleanly
    let mut periods: Vec<([u8; 16], &[(u64, u64, u64, [u8; 16])])> = Vec::new();
    if params.segments.is_empty() {
        periods.push((params.dash_kid, &[]));
    } else {
        let mut start_idx = 0usize;
        for i in 1..params.segments.len() {
            if params.segments[i].3 != params.segments[start_idx].3 {
                periods.push((params.segments[start_idx].3, &params.segments[start_idx..i]));
                start_idx = i;
            }
        }
        periods.push((params.segments[start_idx].3, &params.segments[start_idx..]));
    }

    let first_t = params.segments.first().map(|s| s.1).unwrap_or(0);
    for (p_idx, (kid, p_segs)) in periods.iter().enumerate() {
        let p_start_sec = p_segs
            .first()
            .map(|s| s.1.saturating_sub(first_t) as f64 / 1000.0)
            .unwrap_or(0.0);
        let start_num = p_segs.first().map(|s| s.0).unwrap_or(params.start_number.max(1));
        let kid_hex = hex_encode(kid);
        let init_tpl = if params.clearkey_enabled {
            format!("/{}/$RepresentationID$/dash_init_{}.mp4", params.app, kid_hex)
        } else {
            format!("/{}/$RepresentationID$/dash_init.mp4", params.app)
        };

        out.push_str(&format!("  <Period id=\"p{}\" start=\"PT{:.3}S\">\n", p_idx, p_start_sec));
        out.push_str("    <AdaptationSet id=\"0\" contentType=\"video\" mimeType=\"video/mp4\" segmentAlignment=\"true\">\n");

        if params.clearkey_enabled {
            let kid_uuid = format_uuid(kid);
            out.push_str(&format!(
                "      <ContentProtection schemeIdUri=\"urn:mpeg:dash:mp4protection:2011\" value=\"cenc\" cenc:default_KID=\"{}\"/>\n",
                kid_uuid
            ));
            out.push_str(
                "      <ContentProtection schemeIdUri=\"urn:uuid:e2719d58-a985-b3c9-781a-b030af78d30e\" value=\"ClearKey\"/>\n",
            );
        }

        out.push_str(&format!(
            "      <SegmentTemplate timescale=\"1000\" initialization=\"{}\" media=\"/{}/$RepresentationID$/dash_seg_$Number$.m4s\" startNumber=\"{}\">\n",
            init_tpl,
            params.app,
            start_num
        ));
        out.push_str("        <SegmentTimeline>\n");
        if p_segs.is_empty() {
            out.push_str(&format!("          <S t=\"0\" d=\"{}\"/>\n", params.segment_duration_ms.max(1000)));
        } else {
            for &(_, t, d, _) in *p_segs {
                out.push_str(&format!("          <S t=\"{}\" d=\"{}\"/>\n", t, d.max(1)));
            }
        }
        out.push_str("        </SegmentTimeline>\n");
        out.push_str("      </SegmentTemplate>\n");

        for rep in params.representations {
            out.push_str(&format!(
                "      <Representation id=\"{}\" bandwidth=\"{}\" width=\"{}\" height=\"{}\" codecs=\"{}\"/>\n",
                rep.stream_name,
                rep.bandwidth_bps.max(128_000),
                rep.width.max(640),
                rep.height.max(360),
                rep.codec_string()
            ));
        }

        out.push_str("    </AdaptationSet>\n");
        out.push_str("  </Period>\n");
    }
    out.push_str("</MPD>\n");
    out
}

pub fn serve_dash_init(muxer: &LlHlsMuxer, seq_header: &[u8]) -> Bytes {
    serve_dash_init_for_kid(muxer, seq_header, None)
}

pub fn serve_dash_init_for_kid(muxer: &LlHlsMuxer, seq_header: &[u8], kid: Option<[u8; 16]>) -> Bytes {
    if muxer.drm.config.clearkey_enabled {
        build_init_mp4_av(
            muxer.codec,
            muxer.width,
            muxer.height,
            seq_header,
            Some(kid.unwrap_or(muxer.drm.dash_kid)),
            muxer.audio_cfg.as_ref(),
        )
    } else {
        muxer.init_mp4.clone()
    }
}

pub fn serve_dash_segment(muxer: &LlHlsMuxer, msn: u64) -> Option<Bytes> {
    let clear = muxer.get_clear_segment(msn)?;
    if muxer.drm.config.clearkey_enabled {
        let kid = muxer.get_dash_segment_kid(msn);
        let key = muxer.drm.get_dash_key(&kid).unwrap_or(muxer.drm.dash_key);
        Some(encrypt_fragment_cenc_ctr(&clear, &key, msn))
    } else {
        Some(clear)
    }
}

/// W3C ClearKey License JSON response for `POST /{app}/{stream}/clearkey`.
pub fn build_clearkey_license_json(kid: &[u8; 16], key: &[u8; 16]) -> String {
    build_clearkey_license_json_multi(&[(*kid, *key)])
}

pub fn build_clearkey_license_json_multi(pairs: &[([u8; 16], [u8; 16])]) -> String {
    let entries: Vec<String> = pairs
        .iter()
        .map(|(kid, key)| {
            format!(
                "{{\"kty\":\"oct\",\"k\":\"{}\",\"kid\":\"{}\"}}",
                base64url_encode(key),
                base64url_encode(kid)
            )
        })
        .collect();
    format!("{{\"keys\":[{}],\"type\":\"temporary\"}}", entries.join(","))
}

pub fn parse_kid_hex(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn hex_encode(b: &[u8; 16]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn format_uuid(b: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn base64url_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((data.len() * 4 + 2) / 3);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = if chunk.len() > 1 { chunk[1] as usize } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as usize } else { 0 };
        out.push(TABLE[(b0 >> 2) & 0x3F] as char);
        out.push(TABLE[((b0 << 4) | (b1 >> 4)) & 0x3F] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((b1 << 2) | (b2 >> 6)) & 0x3F] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[b2 & 0x3F] as char);
        }
    }
    out
}
