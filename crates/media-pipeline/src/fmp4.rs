//! ISO BMFF (fMP4) Box Builder & On-the-Fly `SAMPLE-AES` / `cenc` Encryptor.
//! Generates `init.mp4` (`ftyp` + `moov` + `mvex`) and `moof` + `mdat` media fragments.

use crate::drm::DrmManager;
use bytes::{BufMut, Bytes, BytesMut};
use rtmp_protocol::{AudioCodec, VideoCodec};

/// W3C ClearKey SystemID UUID: e2719d58-a985-b3c9-781a-b030af78d30e
pub const CLEARKEY_SYSTEM_ID: [u8; 16] = [
    0xe2, 0x71, 0x9d, 0x58, 0xa9, 0x85, 0xb3, 0xc9, 0x78, 0x1a, 0xb0, 0x30, 0xaf, 0x78, 0xd3, 0x0e,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectionScheme {
    Clear,
    /// ISO BMFF `cenc` (AES-128-CTR, 8-byte IV, ClearKey)
    Cenc([u8; 16]),
    /// ISO BMFF `cbcs` (AES-128-CBC 1:9 pattern, 16-byte IV, LL-HLS SAMPLE-AES)
    Cbcs([u8; 16]),
}

#[derive(Debug, Clone)]
pub struct Fmp4Sample {
    pub duration_ms: u32,
    pub is_keyframe: bool,
    pub is_bframe: bool,
    pub cts_offset: i32,
    pub data: Bytes,
}

/// AAC `AudioSpecificConfig`-derived parameters for the fMP4 audio track.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioConfig {
    pub codec: AudioCodec,
    pub asc: Vec<u8>,
    pub sample_rate: u32,
    pub channels: u16,
}

const AAC_SAMPLE_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

impl AudioConfig {
    pub fn from_asc(asc: &[u8]) -> Option<Self> {
        if asc.len() < 2 {
            return None;
        }
        let sr_idx = (((asc[0] & 0x07) << 1) | (asc[1] >> 7)) as usize;
        let channels = ((asc[1] >> 3) & 0x0F) as u16;
        let sample_rate = *AAC_SAMPLE_RATES.get(sr_idx)?;
        Some(Self {
            codec: AudioCodec::Aac,
            asc: asc.to_vec(),
            sample_rate,
            channels: if channels == 0 { 2 } else { channels },
        })
    }

    pub fn from_codec(codec: AudioCodec, seq_hdr: &[u8]) -> Option<Self> {
        match codec {
            AudioCodec::Aac => Self::from_asc(seq_hdr),
            AudioCodec::Opus => {
                let channels = seq_hdr.get(9).copied().unwrap_or(2).max(1) as u16;
                Some(Self {
                    codec,
                    asc: seq_hdr.to_vec(),
                    sample_rate: 48_000,
                    channels,
                })
            }
            AudioCodec::Ac3 | AudioCodec::Eac3 => Some(Self {
                codec,
                asc: seq_hdr.to_vec(),
                sample_rate: 48_000,
                channels: 6,
            }),
            _ => None,
        }
    }
}

/// One raw AAC access unit (no ADTS) with its RTMP decode timestamp.
#[derive(Debug, Clone)]
pub struct AudioSample {
    pub dts_ms: u64,
    pub data: Bytes,
}

const AAC_SAMPLES_PER_FRAME: u32 = 1024;

fn write_box(out: &mut BytesMut, box_type: &[u8; 4], body: &[u8]) {
    out.put_u32((8 + body.len()) as u32);
    out.extend_from_slice(box_type);
    out.extend_from_slice(body);
}

fn build_box(box_type: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut b = BytesMut::with_capacity(8 + body.len());
    write_box(&mut b, box_type, body);
    b.to_vec()
}

pub fn build_init_mp4(
    codec: VideoCodec,
    width: u32,
    height: u32,
    seq_header: &[u8],
    clearkey_kid: Option<[u8; 16]>,
) -> Bytes {
    build_init_mp4_av(codec, width, height, seq_header, clearkey_kid, None)
}

/// `init.mp4` with a video track (id 1) and, when `audio` is known, an AAC track (id 2).
pub fn build_init_mp4_av(
    codec: VideoCodec,
    width: u32,
    height: u32,
    seq_header: &[u8],
    clearkey_kid: Option<[u8; 16]>,
    audio: Option<&AudioConfig>,
) -> Bytes {
    let scheme = match clearkey_kid {
        Some(kid) => ProtectionScheme::Cenc(kid),
        None => ProtectionScheme::Clear,
    };
    build_init_mp4_protected(codec, width, height, seq_header, scheme, audio)
}

/// Builds `init.mp4` with optional `cenc` (DASH ClearKey) or `cbcs` (LL-HLS SAMPLE-AES) `sinf`/`tenc`.
pub fn build_init_mp4_protected(
    codec: VideoCodec,
    width: u32,
    height: u32,
    seq_header: &[u8],
    scheme: ProtectionScheme,
    audio: Option<&AudioConfig>,
) -> Bytes {
    let mut out = BytesMut::with_capacity(1024);

    // 1. ftyp
    let mut ftyp = BytesMut::new();
    ftyp.extend_from_slice(b"isom");
    ftyp.put_u32(0x0000_0200);
    ftyp.extend_from_slice(b"isomiso6mp41dash");
    write_box(&mut out, b"ftyp", &ftyp);

    // 2. moov -> mvhd + trak + mvex (+ pssh if clearkey)
    let mut moov_body = BytesMut::new();

    // mvhd (version 0, 1000 timescale)
    let mut mvhd = BytesMut::new();
    mvhd.put_u32(0); // version + flags
    mvhd.put_u32(0); // creation
    mvhd.put_u32(0); // modification
    mvhd.put_u32(1000); // timescale = 1000 (ms)
    mvhd.put_u32(0); // duration
    mvhd.put_u32(0x0001_0000); // rate 1.0
    mvhd.put_u16(0x0100); // volume 1.0
    mvhd.put_bytes(0, 10);
    // unity matrix
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        mvhd.put_u32(v);
    }
    mvhd.put_bytes(0, 24);
    mvhd.put_u32(3); // next_track_ID
    write_box(&mut moov_body, b"mvhd", &mvhd);

    // trak
    let trak_body = build_video_trak(codec, width, height, seq_header, scheme);
    write_box(&mut moov_body, b"trak", &trak_body);
    if let Some(a) = audio {
        let atrak = build_audio_trak(a, scheme);
        write_box(&mut moov_body, b"trak", &atrak);
    }

    // mvex -> trex (one per track)
    let mut mvex_body = BytesMut::new();
    for (track_id, dur) in [(1u32, 33u32), (2u32, AAC_SAMPLES_PER_FRAME)] {
        if track_id == 2 && audio.is_none() {
            break;
        }
        let mut trex = BytesMut::new();
        trex.put_u32(0);
        trex.put_u32(track_id);
        trex.put_u32(1); // default_sample_description_index
        trex.put_u32(dur); // default_sample_duration
        trex.put_u32(0); // default_sample_size
        trex.put_u32(0); // default_sample_flags
        write_box(&mut mvex_body, b"trex", &trex);
    }
    write_box(&mut moov_body, b"mvex", &mvex_body);

    // Optional ClearKey pssh box (for DASH cenc)
    if let ProtectionScheme::Cenc(kid) = scheme {
        let mut pssh = BytesMut::new();
        pssh.put_u32(0x0100_0000); // version 1, flags 0
        pssh.extend_from_slice(&CLEARKEY_SYSTEM_ID);
        pssh.put_u32(1); // KID count
        pssh.extend_from_slice(&kid);
        pssh.put_u32(0); // data size
        write_box(&mut moov_body, b"pssh", &pssh);
    }

    write_box(&mut out, b"moov", &moov_body);
    out.freeze()
}

fn build_sinf(orig_fourcc: &[u8; 4], scheme: ProtectionScheme, is_video: bool) -> Vec<u8> {
    let mut sinf = BytesMut::new();
    write_box(&mut sinf, b"frma", orig_fourcc);

    let (schm_fourcc, kid, is_cbcs) = match scheme {
        ProtectionScheme::Cenc(k) => (b"cenc", k, false),
        ProtectionScheme::Cbcs(k) => (b"cbcs", k, true),
        ProtectionScheme::Clear => return Vec::new(),
    };

    let mut schm = BytesMut::new();
    schm.put_u32(0);
    schm.extend_from_slice(schm_fourcc);
    schm.put_u32(0x0001_0000);
    write_box(&mut sinf, b"schm", &schm);

    let mut tenc = BytesMut::new();
    if is_cbcs {
        tenc.put_u32(0x0100_0000); // version 1
        tenc.put_u8(0); // reserved
        tenc.put_u8(if is_video { 0x19 } else { 0x00 }); // 1:9 pattern for video, 0:0 whole-block for audio
        tenc.put_u8(1); // default_isProtected = 1
        tenc.put_u8(16); // default_Per_Sample_IV_Size = 16
    } else {
        tenc.put_u32(0); // version 0
        tenc.put_u8(0);
        tenc.put_u8(0);
        tenc.put_u8(1); // default_isProtected = 1
        tenc.put_u8(8); // default_Per_Sample_IV_Size = 8
    }
    tenc.extend_from_slice(&kid);
    let schi = build_box(b"tenc", &tenc);
    write_box(&mut sinf, b"schi", &schi);
    sinf.to_vec()
}

fn build_audio_trak(a: &AudioConfig, scheme: ProtectionScheme) -> Vec<u8> {
    let mut trak = BytesMut::new();

    let mut tkhd = BytesMut::new();
    tkhd.put_u32(0x0000_0007);
    tkhd.put_u32(0);
    tkhd.put_u32(0);
    tkhd.put_u32(2); // track_ID
    tkhd.put_u32(0);
    tkhd.put_u32(0);
    tkhd.put_bytes(0, 8);
    tkhd.put_u16(0); // layer
    tkhd.put_u16(0); // alternate_group
    tkhd.put_u16(0x0100); // volume 1.0
    tkhd.put_u16(0);
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        tkhd.put_u32(v);
    }
    tkhd.put_u32(0);
    tkhd.put_u32(0);
    write_box(&mut trak, b"tkhd", &tkhd);

    let mut mdia = BytesMut::new();
    let mut mdhd = BytesMut::new();
    mdhd.put_u32(0);
    mdhd.put_u32(0);
    mdhd.put_u32(0);
    mdhd.put_u32(a.sample_rate); // timescale = sample rate
    mdhd.put_u32(0);
    mdhd.put_u16(0x55C4);
    mdhd.put_u16(0);
    write_box(&mut mdia, b"mdhd", &mdhd);

    let mut hdlr = BytesMut::new();
    hdlr.put_u32(0);
    hdlr.put_u32(0);
    hdlr.extend_from_slice(b"soun");
    hdlr.put_bytes(0, 12);
    hdlr.extend_from_slice(b"SoundHandler\0");
    write_box(&mut mdia, b"hdlr", &hdlr);

    let mut minf = BytesMut::new();
    let mut smhd = BytesMut::new();
    smhd.put_u32(0);
    smhd.put_u16(0); // balance
    smhd.put_u16(0);
    write_box(&mut minf, b"smhd", &smhd);

    let mut url = BytesMut::new();
    url.put_u32(1);
    let url_box = build_box(b"url ", &url);
    let mut dref = BytesMut::new();
    dref.put_u32(0);
    dref.put_u32(1);
    dref.extend_from_slice(&url_box);
    let dinf_body = build_box(b"dref", &dref);
    write_box(&mut minf, b"dinf", &dinf_body);

    let mut entry = BytesMut::new();
    entry.put_bytes(0, 6);
    entry.put_u16(1); // data_reference_index
    entry.put_bytes(0, 8);
    entry.put_u16(a.channels);
    entry.put_u16(16); // samplesize
    entry.put_u16(0);
    entry.put_u16(0);
    entry.put_u32(a.sample_rate.min(65535) << 16);

    let sample_tag: &[u8; 4] = match a.codec {
        AudioCodec::Opus => {
            let mut dops = BytesMut::with_capacity(11);
            dops.put_u8(0); // Version
            dops.put_u8(a.channels.min(255) as u8);
            dops.put_u16(3840); // PreSkip (80ms @ 48kHz)
            dops.put_u32(a.sample_rate);
            dops.put_i16(0); // OutputGain
            dops.put_u8(0); // ChannelMappingFamily
            write_box(&mut entry, b"dOps", &dops);
            b"Opus"
        }
        AudioCodec::Ac3 => {
            let dac3 = if a.asc.len() >= 3 { &a.asc[..3] } else { &[0x10, 0x01, 0xE0] };
            write_box(&mut entry, b"dac3", dac3);
            b"ac-3"
        }
        AudioCodec::Eac3 => {
            let dec3 = if a.asc.len() >= 5 { &a.asc[..] } else { &[0x04, 0x00, 0x20, 0x0F, 0x00] };
            write_box(&mut entry, b"dec3", dec3);
            b"ec-3"
        }
        _ => {
            // esds: ES_Descriptor > DecoderConfigDescriptor > DecoderSpecificInfo(ASC) + SLConfig
            let mut dsi = vec![0x05, a.asc.len() as u8];
            dsi.extend_from_slice(&a.asc);
            let mut dcd_body = vec![0x40, 0x15, 0x00, 0x00, 0x00];
            dcd_body.extend_from_slice(&0u32.to_be_bytes());
            dcd_body.extend_from_slice(&0u32.to_be_bytes());
            dcd_body.extend_from_slice(&dsi);
            let mut dcd = vec![0x04, dcd_body.len() as u8];
            dcd.extend_from_slice(&dcd_body);
            let mut es_body = vec![0x00, 0x02, 0x00];
            es_body.extend_from_slice(&dcd);
            es_body.extend_from_slice(&[0x06, 0x01, 0x02]);
            let mut es = vec![0x03, es_body.len() as u8];
            es.extend_from_slice(&es_body);
            let mut esds = BytesMut::new();
            esds.put_u32(0);
            esds.extend_from_slice(&es);
            write_box(&mut entry, b"esds", &esds);
            b"mp4a"
        }
    };

    let mp4a = if scheme != ProtectionScheme::Clear {
        write_box(&mut entry, b"sinf", &build_sinf(sample_tag, scheme, false));
        build_box(b"enca", &entry)
    } else {
        build_box(sample_tag, &entry)
    };

    let mut stbl = BytesMut::new();
    let mut stsd = BytesMut::new();
    stsd.put_u32(0);
    stsd.put_u32(1);
    stsd.extend_from_slice(&mp4a);
    write_box(&mut stbl, b"stsd", &stsd);
    for empty_box in [b"stts", b"stsc", b"stco"] {
        let mut eb = BytesMut::new();
        eb.put_u32(0);
        eb.put_u32(0);
        write_box(&mut stbl, empty_box, &eb);
    }
    let mut stsz = BytesMut::new();
    stsz.put_u32(0);
    stsz.put_u32(0);
    stsz.put_u32(0);
    write_box(&mut stbl, b"stsz", &stsz);

    write_box(&mut minf, b"stbl", &stbl);
    write_box(&mut mdia, b"minf", &minf);
    write_box(&mut trak, b"mdia", &mdia);
    trak.to_vec()
}

fn build_video_trak(
    codec: VideoCodec,
    width: u32,
    height: u32,
    seq_header: &[u8],
    scheme: ProtectionScheme,
) -> Vec<u8> {
    let mut trak = BytesMut::new();

    // tkhd
    let mut tkhd = BytesMut::new();
    tkhd.put_u32(0x0000_0007); // enabled | in_movie | in_preview
    tkhd.put_u32(0);
    tkhd.put_u32(0);
    tkhd.put_u32(1); // track_ID
    tkhd.put_u32(0);
    tkhd.put_u32(0);
    tkhd.put_bytes(0, 8);
    tkhd.put_u16(0);
    tkhd.put_u16(0);
    tkhd.put_u16(0);
    tkhd.put_u16(0);
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        tkhd.put_u32(v);
    }
    tkhd.put_u32(width << 16);
    tkhd.put_u32(height << 16);
    write_box(&mut trak, b"tkhd", &tkhd);

    // mdia
    let mut mdia = BytesMut::new();
    let mut mdhd = BytesMut::new();
    mdhd.put_u32(0);
    mdhd.put_u32(0);
    mdhd.put_u32(0);
    mdhd.put_u32(1000); // timescale = 1000
    mdhd.put_u32(0);
    mdhd.put_u16(0x55C4); // und
    mdhd.put_u16(0);
    write_box(&mut mdia, b"mdhd", &mdhd);

    let mut hdlr = BytesMut::new();
    hdlr.put_u32(0);
    hdlr.put_u32(0);
    hdlr.extend_from_slice(b"vide");
    hdlr.put_bytes(0, 12);
    hdlr.extend_from_slice(b"VideoHandler\0");
    write_box(&mut mdia, b"hdlr", &hdlr);

    // minf -> vmhd + dinf + stbl
    let mut minf = BytesMut::new();
    let mut vmhd = BytesMut::new();
    vmhd.put_u32(1);
    vmhd.put_bytes(0, 8);
    write_box(&mut minf, b"vmhd", &vmhd);

    let mut url = BytesMut::new();
    url.put_u32(1);
    let url_box = build_box(b"url ", &url);
    let mut dref = BytesMut::new();
    dref.put_u32(0);
    dref.put_u32(1);
    dref.extend_from_slice(&url_box);
    let dinf_body = build_box(b"dref", &dref);
    write_box(&mut minf, b"dinf", &dinf_body);

    // stbl
    let mut stbl = BytesMut::new();
    let sample_entry = build_video_sample_entry(codec, width, height, seq_header, scheme);
    let mut stsd = BytesMut::new();
    stsd.put_u32(0);
    stsd.put_u32(1);
    stsd.extend_from_slice(&sample_entry);
    write_box(&mut stbl, b"stsd", &stsd);

    for empty_box in [b"stts", b"stsc", b"stco"] {
        let mut eb = BytesMut::new();
        eb.put_u32(0);
        eb.put_u32(0);
        write_box(&mut stbl, empty_box, &eb);
    }
    let mut stsz = BytesMut::new();
    stsz.put_u32(0);
    stsz.put_u32(0);
    stsz.put_u32(0);
    write_box(&mut stbl, b"stsz", &stsz);

    write_box(&mut minf, b"stbl", &stbl);
    write_box(&mut mdia, b"minf", &minf);
    write_box(&mut trak, b"mdia", &mdia);

    trak.to_vec()
}

fn build_video_sample_entry(
    codec: VideoCodec,
    width: u32,
    height: u32,
    seq_header: &[u8],
    scheme: ProtectionScheme,
) -> Vec<u8> {
    let orig_fourcc: &[u8; 4] = match codec {
        VideoCodec::H265 => b"hvc1",
        VideoCodec::Av1 => b"av01",
        VideoCodec::Vp9 => b"vp09",
        _ => b"avc1",
    };
    let config_box_type: &[u8; 4] = match codec {
        VideoCodec::H265 => b"hvcC",
        VideoCodec::Av1 => b"av1C",
        _ => b"avcC",
    };

    let mut entry = BytesMut::new();
    entry.put_bytes(0, 6);
    entry.put_u16(1); // data_reference_index
    entry.put_bytes(0, 16);
    entry.put_u16(width as u16);
    entry.put_u16(height as u16);
    entry.put_u32(0x0048_0000); // 72 dpi
    entry.put_u32(0x0048_0000);
    entry.put_u32(0);
    entry.put_u16(1); // frame_count
    entry.put_bytes(0, 32); // compressorname
    entry.put_u16(0x0018); // depth
    entry.put_i16(-1);

    let cfg_payload = if seq_header.is_empty() {
        &[0x01, 0x64, 0x00, 0x28, 0xFF, 0xE1, 0x00, 0x00][..]
    } else {
        seq_header
    };
    write_box(&mut entry, config_box_type, cfg_payload);

    if scheme != ProtectionScheme::Clear {
        write_box(&mut entry, b"sinf", &build_sinf(orig_fourcc, scheme, true));
        build_box(b"encv", &entry)
    } else {
        build_box(orig_fourcc, &entry)
    }
}

/// Builds a `moof` + `mdat` fMP4 fragment from normalized samples (video only).
pub fn build_media_fragment(
    seq_num: u32,
    base_decode_time_ms: u64,
    samples: &[Fmp4Sample],
) -> Bytes {
    build_media_fragment_av(seq_num, base_decode_time_ms, samples, &[], 0)
}

fn video_traf(base_ms: u64, samples: &[Fmp4Sample], data_offset: i32) -> Vec<u8> {
    let mut traf = BytesMut::new();
    let mut tfhd = BytesMut::new();
    tfhd.put_u32(0x0002_0000); // default-base-is-moof
    tfhd.put_u32(1);
    write_box(&mut traf, b"tfhd", &tfhd);
    let mut tfdt = BytesMut::new();
    tfdt.put_u32(0x0100_0000);
    tfdt.put_u64(base_ms);
    write_box(&mut traf, b"tfdt", &tfdt);

    let mut trun = BytesMut::new();
    trun.put_u32(0x0100_0F01); // version 1 + data-offset|dur|size|flags|cts
    trun.put_u32(samples.len() as u32);
    trun.put_i32(data_offset);
    for s in samples {
        trun.put_u32(s.duration_ms.max(1));
        trun.put_u32(s.data.len() as u32);
        let flags: u32 = if s.is_keyframe { 0x0200_0000 } else { 0x0101_0000 };
        trun.put_u32(flags);
        trun.put_i32(s.cts_offset);
    }
    write_box(&mut traf, b"trun", &trun);
    traf.to_vec()
}

fn audio_traf(rate: u32, samples: &[AudioSample], data_offset: i32) -> Vec<u8> {
    let mut traf = BytesMut::new();
    let mut tfhd = BytesMut::new();
    tfhd.put_u32(0x0002_0000);
    tfhd.put_u32(2);
    write_box(&mut traf, b"tfhd", &tfhd);
    let mut tfdt = BytesMut::new();
    tfdt.put_u32(0x0100_0000);
    tfdt.put_u64(samples[0].dts_ms * rate as u64 / 1000);
    write_box(&mut traf, b"tfdt", &tfdt);

    let mut trun = BytesMut::new();
    trun.put_u32(0x0000_0301); // data-offset | sample-duration | sample-size
    trun.put_u32(samples.len() as u32);
    trun.put_i32(data_offset);
    for s in samples {
        trun.put_u32(AAC_SAMPLES_PER_FRAME);
        trun.put_u32(s.data.len() as u32);
    }
    write_box(&mut traf, b"trun", &trun);
    traf.to_vec()
}

/// Builds a `moof` + single `mdat` fragment holding a video traf (track 1) and,
/// when `audio` is non-empty, an AAC traf (track 2). `audio_rate` is the audio timescale.
pub fn build_media_fragment_av(
    seq_num: u32,
    base_decode_time_ms: u64,
    samples: &[Fmp4Sample],
    audio: &[AudioSample],
    audio_rate: u32,
) -> Bytes {
    let video_len: usize = samples.iter().map(|s| s.data.len()).sum();
    let audio_len: usize = audio.iter().map(|s| s.data.len()).sum();
    let use_audio = !audio.is_empty() && audio_rate > 0;

    let build_moof = |v_off: i32, a_off: i32| -> BytesMut {
        let mut moof_body = BytesMut::new();
        let mut mfhd = BytesMut::new();
        mfhd.put_u32(0);
        mfhd.put_u32(seq_num);
        write_box(&mut moof_body, b"mfhd", &mfhd);
        write_box(&mut moof_body, b"traf", &video_traf(base_decode_time_ms, samples, v_off));
        if use_audio {
            write_box(&mut moof_body, b"traf", &audio_traf(audio_rate, audio, a_off));
        }
        let mut moof = BytesMut::new();
        write_box(&mut moof, b"moof", &moof_body);
        moof
    };

    // First pass measures moof size (offsets are fixed-width), second pass patches real offsets.
    let moof_len = build_moof(0, 0).len();
    let v_off = (moof_len + 8) as i32;
    let a_off = (moof_len + 8 + video_len) as i32;
    let moof = build_moof(v_off, a_off);

    let mut out = BytesMut::with_capacity(moof.len() + 8 + video_len + audio_len);
    out.extend_from_slice(&moof);
    out.put_u32((8 + video_len + if use_audio { audio_len } else { 0 }) as u32);
    out.extend_from_slice(b"mdat");
    for s in samples {
        out.extend_from_slice(&s.data);
    }
    if use_audio {
        for s in audio {
            out.extend_from_slice(&s.data);
        }
    }
    out.freeze()
}

/// Parses `(track_id, sample_sizes)` from a `traf` box body.
fn parse_traf_samples(traf_body: &[u8]) -> Option<(u32, Vec<usize>, usize)> {
    let mut track_id = 1u32;
    let mut sizes = Vec::new();
    let mut trun_data_off_rel = None;
    let mut pos = 0usize;
    while pos + 8 <= traf_body.len() {
        let sz = u32::from_be_bytes(traf_body[pos..pos + 4].try_into().ok()?) as usize;
        let typ = &traf_body[pos + 4..pos + 8];
        if sz < 8 || pos + sz > traf_body.len() {
            break;
        }
        let body = &traf_body[pos + 8..pos + sz];
        if typ == b"tfhd" && body.len() >= 8 {
            track_id = u32::from_be_bytes(body[4..8].try_into().ok()?);
        } else if typ == b"trun" && body.len() >= 12 {
            let flags = u32::from_be_bytes(body[0..4].try_into().ok()?) & 0x00FF_FFFF;
            let count = u32::from_be_bytes(body[4..8].try_into().ok()?) as usize;
            let mut off = 8usize;
            if flags & 0x0001 != 0 {
                trun_data_off_rel = Some(pos + 8 + off);
                off += 4;
            }
            if flags & 0x0004 != 0 {
                off += 4;
            }
            for _ in 0..count {
                if flags & 0x0100 != 0 {
                    off += 4;
                }
                let s_sz = if flags & 0x0200 != 0 && off + 4 <= body.len() {
                    let v = u32::from_be_bytes(body[off..off + 4].try_into().ok()?) as usize;
                    off += 4;
                    v
                } else {
                    0
                };
                if flags & 0x0400 != 0 {
                    off += 4;
                }
                if flags & 0x0800 != 0 {
                    off += 4;
                }
                sizes.push(s_sz);
            }
        }
        pos += sz;
    }
    Some((track_id, sizes, trun_data_off_rel?))
}

fn build_saiz_box(default_size: u8, per_sample_sizes: &[u8], count: u32) -> Vec<u8> {
    let mut b = BytesMut::with_capacity(9 + per_sample_sizes.len());
    b.put_u32(0); // version + flags
    b.put_u8(default_size);
    b.put_u32(count);
    if default_size == 0 {
        b.extend_from_slice(per_sample_sizes);
    }
    build_box(b"saiz", &b)
}

fn build_saio_box(offset_in_moof: u32) -> Vec<u8> {
    let mut b = BytesMut::with_capacity(12);
    b.put_u32(0); // version 0 + flags
    b.put_u32(1); // entry_count
    b.put_u32(offset_in_moof);
    build_box(b"saio", &b)
}

/// Rewrites `moof` + `mdat` with ISO BMFF `saiz`/`saio`/`senc` boxes and encrypted samples.
fn transform_fragment_encrypted<F>(fragment: &[u8], mut encrypt_traf: F) -> Bytes
where
    F: FnMut(u32, &[usize], &mut [u8]) -> (u8, Vec<u8>, Vec<u8>),
{
    let Some((moof_len, mdat_payload_start)) = find_mdat_offsets(fragment) else {
        return Bytes::copy_from_slice(fragment);
    };
    if moof_len < 8 || &fragment[4..8] != b"moof" {
        return Bytes::copy_from_slice(fragment);
    }

    let moof_body = &fragment[8..moof_len];
    let mut mfhd_box: Option<Vec<u8>> = None;
    let mut traf_entries: Vec<(Vec<u8>, u32, Vec<usize>, usize)> = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= moof_body.len() {
        let sz = u32::from_be_bytes([moof_body[pos], moof_body[pos + 1], moof_body[pos + 2], moof_body[pos + 3]]) as usize;
        if sz < 8 || pos + sz > moof_body.len() {
            break;
        }
        let typ = &moof_body[pos + 4..pos + 8];
        if typ == b"mfhd" {
            mfhd_box = Some(moof_body[pos..pos + sz].to_vec());
        } else if typ == b"traf" {
            let tb = &moof_body[pos + 8..pos + sz];
            if let Some((tid, sizes, trun_rel)) = parse_traf_samples(tb) {
                traf_entries.push((tb.to_vec(), tid, sizes, trun_rel));
            }
        }
        pos += sz;
    }

    let Some(mfhd) = mfhd_box else {
        return Bytes::copy_from_slice(fragment);
    };
    let mut mdat_payload = fragment[mdat_payload_start..].to_vec();
    let mut mdat_cursor = 0usize;

    // First pass: encrypt each traf's samples and prepare saiz/saio(0)/senc
    struct BuiltTraf {
        body_prefix: Vec<u8>,
        trun_rel: usize,
        saiz: Vec<u8>,
        saio_placeholder: Vec<u8>,
        senc: Vec<u8>,
        mdat_offset: usize,
    }
    let mut built = Vec::with_capacity(traf_entries.len());
    for (tb, tid, sizes, trun_rel) in traf_entries {
        let track_len: usize = sizes.iter().sum();
        if mdat_cursor + track_len > mdat_payload.len() {
            return Bytes::copy_from_slice(fragment);
        }
        let (default_info_sz, per_sample_sz, senc_box) =
            encrypt_traf(tid, &sizes, &mut mdat_payload[mdat_cursor..mdat_cursor + track_len]);
        let saiz = build_saiz_box(default_info_sz, &per_sample_sz, sizes.len() as u32);
        let saio_placeholder = build_saio_box(0);
        built.push(BuiltTraf {
            body_prefix: tb,
            trun_rel,
            saiz,
            saio_placeholder,
            senc: senc_box,
            mdat_offset: mdat_cursor,
        });
        mdat_cursor += track_len;
    }

    // Measure total new moof size and patch saio + trun.data_offset
    let total_trafs_len: usize = built
        .iter()
        .map(|t| 8 + t.body_prefix.len() + t.saiz.len() + t.saio_placeholder.len() + t.senc.len())
        .sum();
    let new_moof_len = 8 + mfhd.len() + total_trafs_len;

    let mut new_moof = BytesMut::with_capacity(new_moof_len);
    new_moof.put_u32(new_moof_len as u32);
    new_moof.extend_from_slice(b"moof");
    new_moof.extend_from_slice(&mfhd);

    for t in built {
        let traf_len = 8 + t.body_prefix.len() + t.saiz.len() + t.saio_placeholder.len() + t.senc.len();
        let traf_start = new_moof.len();
        new_moof.put_u32(traf_len as u32);
        new_moof.extend_from_slice(b"traf");
        let prefix_start = new_moof.len();
        new_moof.extend_from_slice(&t.body_prefix);
        let data_off = (new_moof_len + 8 + t.mdat_offset) as i32;
        new_moof[prefix_start + t.trun_rel..prefix_start + t.trun_rel + 4]
            .copy_from_slice(&data_off.to_be_bytes());
        new_moof.extend_from_slice(&t.saiz);
        let senc_offset_in_moof = traf_start + 8 + t.body_prefix.len() + t.saiz.len() + t.saio_placeholder.len();
        new_moof.extend_from_slice(&build_saio_box((senc_offset_in_moof + 16) as u32));
        new_moof.extend_from_slice(&t.senc);
    }

    let mut out = BytesMut::with_capacity(new_moof.len() + 8 + mdat_payload.len());
    out.extend_from_slice(&new_moof);
    out.put_u32((8 + mdat_payload.len()) as u32);
    out.extend_from_slice(b"mdat");
    out.extend_from_slice(&mdat_payload);
    out.freeze()
}

/// On-the-fly ISO BMFF `cbcs` (AES-128-CBC 1:9 pattern) encryption for LL-HLS `SAMPLE-AES`.
pub fn encrypt_fragment_sample_aes_cbcs(
    fragment: &[u8],
    drm: &DrmManager,
    key_id: u64,
) -> Bytes {
    let iv16 = DrmManager::build_iv(key_id);
    transform_fragment_encrypted(fragment, |tid, sizes, mdat| {
        let is_video = tid == 1;
        let mut senc = BytesMut::new();
        senc.put_u32(if is_video { 0x0000_0002 } else { 0 });
        senc.put_u32(sizes.len() as u32);
        let mut per_sample_sz = Vec::with_capacity(sizes.len());

        let mut off = 0usize;
        for &sz in sizes {
            senc.extend_from_slice(&iv16);
            let sample = &mut mdat[off..off + sz];
            if is_video {
                let subs = avcc_subsamples(sample);
                senc.put_u16(subs.len() as u16);
                let mut s_off = 0usize;
                for &(c, p) in &subs {
                    s_off += c as usize;
                    if p >= 16 {
                        let _ = drm.encrypt_cbcs_pattern(key_id, &mut sample[s_off..s_off + p as usize], 1, 9);
                    }
                    s_off += p as usize;
                    senc.put_u16(c);
                    senc.put_u32(p);
                }
                per_sample_sz.push((16 + 2 + subs.len() * 6) as u8);
            } else {
                let _ = drm.encrypt_cbcs_pattern(key_id, sample, 0, 0);
            }
            off += sz;
        }
        if is_video {
            (0, per_sample_sz, build_box(b"senc", &senc))
        } else {
            (16, Vec::new(), build_box(b"senc", &senc))
        }
    })
}

/// Splits an AVCC sample into `(clear_len, protected_len)` pairs per NAL unit so MSE can parse NAL lengths.
fn avcc_subsamples(sample: &[u8]) -> Vec<(u16, u32)> {
    let mut subs = Vec::new();
    let mut pos = 0usize;
    while pos + 4 <= sample.len() {
        let nal_len = u32::from_be_bytes([sample[pos], sample[pos + 1], sample[pos + 2], sample[pos + 3]]) as usize;
        if nal_len == 0 || pos + 4 + nal_len > sample.len() {
            break;
        }
        // Leave 4-byte length + 1-byte NAL header clear; protect the rest of the NAL
        let clear = 5usize.min(4 + nal_len);
        let prot = (4 + nal_len) - clear;
        subs.push((clear as u16, prot as u32));
        pos += 4 + nal_len;
    }
    if subs.is_empty() || pos != sample.len() {
        vec![(sample.len().min(u16::MAX as usize) as u16, 0)]
    } else {
        subs
    }
}

/// On-the-fly ISO BMFF `cenc` (AES-128-CTR, 8-byte IV) encryption for MPEG-DASH ClearKey.
pub fn encrypt_fragment_cenc_ctr(fragment: &[u8], key: &[u8; 16], iv8: u64) -> Bytes {
    let mut sample_seq = 0u64;
    transform_fragment_encrypted(fragment, |tid, sizes, mdat| {
        let is_video = tid == 1;
        let mut senc = BytesMut::new();
        senc.put_u32(if is_video { 0x0000_0002 } else { 0 }); // video uses subsamples
        senc.put_u32(sizes.len() as u32);
        let mut per_sample_sz = Vec::with_capacity(sizes.len());
        let mut off = 0usize;
        for &sz in sizes {
            let cur_iv = iv8.wrapping_shl(16).wrapping_add(sample_seq);
            sample_seq += 1;
            senc.extend_from_slice(&cur_iv.to_be_bytes());
            let sample = &mut mdat[off..off + sz];
            if is_video {
                let subs = avcc_subsamples(sample);
                senc.put_u16(subs.len() as u16);
                // Continuous CTR keystream across all protected bytes of this sample
                let total_prot: usize = subs.iter().map(|&(_, p)| p as usize).sum();
                let mut prot_buf = Vec::with_capacity(total_prot);
                let mut s_off = 0usize;
                for &(c, p) in &subs {
                    s_off += c as usize;
                    prot_buf.extend_from_slice(&sample[s_off..s_off + p as usize]);
                    s_off += p as usize;
                }
                let enc_buf = DrmManager::apply_cenc_ctr(key, cur_iv, &prot_buf);
                let mut s_off = 0usize;
                let mut e_off = 0usize;
                for &(c, p) in &subs {
                    s_off += c as usize;
                    sample[s_off..s_off + p as usize].copy_from_slice(&enc_buf[e_off..e_off + p as usize]);
                    s_off += p as usize;
                    e_off += p as usize;
                    senc.put_u16(c);
                    senc.put_u32(p);
                }
                per_sample_sz.push((8 + 2 + subs.len() * 6) as u8);
            } else {
                let enc = DrmManager::apply_cenc_ctr(key, cur_iv, sample);
                sample.copy_from_slice(&enc);
            }
            off += sz;
        }
        if is_video {
            (0, per_sample_sz, build_box(b"senc", &senc))
        } else {
            (8, Vec::new(), build_box(b"senc", &senc))
        }
    })
}

fn find_mdat_offsets(data: &[u8]) -> Option<(usize, usize)> {
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let size = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        if size < 8 || pos + size > data.len() {
            break;
        }
        if &data[pos + 4..pos + 8] == b"mdat" {
            return Some((pos, pos + 8));
        }
        pos += size;
    }
    None
}
