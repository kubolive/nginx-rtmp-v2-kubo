//! Enhanced RTMP (E-RTMP) & Legacy FLV media tag parser.
//! Supports H.264/AVC (CodecID 7), H.265/HEVC (`hvc1`), AV1 (`av01`), VP9 (`vp09`), AAC, and Opus.

use crate::RtmpError;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    H265,
    Av1,
    Vp9,
    Unknown(u8),
}

impl VideoCodec {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::H264 => "H.264/AVC",
            Self::H265 => "H.265/HEVC",
            Self::Av1 => "AV1",
            Self::Vp9 => "VP9",
            Self::Unknown(_) => "Unknown",
        }
    }

    pub fn hls_codec_prefix(&self) -> &'static str {
        match self {
            Self::H264 => "avc1.640028",
            Self::H265 => "hvc1.1.6.L120.90",
            Self::Av1 => "av01.0.08M.08",
            Self::Vp9 => "vp09.00.41.08",
            Self::Unknown(_) => "avc1.42E01E",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCodec {
    Aac,
    Opus,
    Mp3,
    Ac3,
    Eac3,
    Unknown(u8),
}

impl AudioCodec {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Aac => "AAC",
            Self::Opus => "Opus",
            Self::Mp3 => "MP3",
            Self::Ac3 => "AC-3",
            Self::Eac3 => "E-AC-3",
            Self::Unknown(_) => "Unknown",
        }
    }

    pub fn hls_codec_string(&self) -> &'static str {
        match self {
            Self::Aac => "mp4a.40.2",
            Self::Opus => "Opus",
            Self::Mp3 => "mp4a.40.34",
            Self::Ac3 => "ac-3",
            Self::Eac3 => "ec-3",
            Self::Unknown(_) => "mp4a.40.2",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameType {
    KeyFrame,
    InterFrame,
    DisposableInterFrame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErtmpPacketType {
    SequenceStart,
    CodedFrames,
    SequenceEnd,
    CodedFramesX,
    Metadata,
    Mpeg2TsSequenceStart,
}

#[derive(Debug, Clone)]
pub struct VideoFrameInfo {
    pub codec: VideoCodec,
    pub frame_type: FrameType,
    pub packet_type: ErtmpPacketType,
    pub is_enhanced: bool,
    pub dts_ms: u32,
    /// Composition time offset in ms (can be negative in raw bitstream; normalized downstream)
    pub cts_ms: i32,
    pub payload: Bytes,
}

#[derive(Debug, Clone)]
pub struct AudioFrameInfo {
    pub codec: AudioCodec,
    pub is_sequence_header: bool,
    pub is_enhanced: bool,
    pub dts_ms: u32,
    pub payload: Bytes,
}

#[derive(Debug, Clone)]
pub enum MediaFrame {
    Video(VideoFrameInfo),
    Audio(AudioFrameInfo),
}

pub fn parse_video_tag(dts_ms: u32, data: Bytes) -> Result<VideoFrameInfo, RtmpError> {
    if data.is_empty() {
        return Err(RtmpError::UnsupportedMedia("empty video tag"));
    }

    let b0 = data[0];
    let is_ex_header = (b0 & 0x80) != 0;

    if is_ex_header {
        // Enhanced RTMP Video Tag:
        // bit 7: 1 (ExHeader)
        // bits 6..4: FrameType (1=keyframe, 2=inter, 3=disposable)
        // bits 3..0: PacketType (0=SeqStart, 1=CodedFrames, 2=SeqEnd, 3=CodedFramesX, 4=Meta, 5=MPEG2TS)
        if data.len() < 5 {
            return Err(RtmpError::UnsupportedMedia("truncated E-RTMP video header"));
        }
        let raw_ft = (b0 >> 4) & 0x07;
        let raw_pt = b0 & 0x0F;
        let frame_type = match raw_ft {
            1 => FrameType::KeyFrame,
            3 => FrameType::DisposableInterFrame,
            _ => FrameType::InterFrame,
        };
        let packet_type = match raw_pt {
            0 => ErtmpPacketType::SequenceStart,
            1 => ErtmpPacketType::CodedFrames,
            2 => ErtmpPacketType::SequenceEnd,
            3 => ErtmpPacketType::CodedFramesX,
            4 => ErtmpPacketType::Metadata,
            5 => ErtmpPacketType::Mpeg2TsSequenceStart,
            _ => return Err(RtmpError::UnsupportedMedia("unknown E-RTMP packet type")),
        };

        let fourcc = &data[1..5];
        let codec = match fourcc {
            b"hvc1" => VideoCodec::H265,
            b"av01" => VideoCodec::Av1,
            b"avc1" => VideoCodec::H264,
            b"vp09" => VideoCodec::Vp9,
            _ => return Err(RtmpError::UnsupportedMedia("unsupported E-RTMP FourCC")),
        };

        let mut offset = 5usize;
        let mut cts_ms = 0i32;

        // CodedFrames (PacketType == 1) for hvc1/avc1 carries 24-bit signed CTS
        if packet_type == ErtmpPacketType::CodedFrames
            && matches!(codec, VideoCodec::H264 | VideoCodec::H265)
        {
            if data.len() < offset + 3 {
                return Err(RtmpError::UnsupportedMedia("truncated E-RTMP CTS"));
            }
            cts_ms = read_i24_be(&data[offset..offset + 3]);
            offset += 3;
        }

        Ok(VideoFrameInfo {
            codec,
            frame_type,
            packet_type,
            is_enhanced: true,
            dts_ms,
            cts_ms,
            payload: data.slice(offset..),
        })
    } else {
        // Legacy FLV Video Tag
        let raw_ft = (b0 >> 4) & 0x0F;
        let codec_id = b0 & 0x0F;
        let frame_type = match raw_ft {
            1 => FrameType::KeyFrame,
            3 => FrameType::DisposableInterFrame,
            _ => FrameType::InterFrame,
        };

        if codec_id == 7 {
            // AVC / H.264
            if data.len() < 5 {
                return Err(RtmpError::UnsupportedMedia("truncated AVC video tag"));
            }
            let avc_packet_type = data[1];
            let packet_type = match avc_packet_type {
                0 => ErtmpPacketType::SequenceStart,
                1 => ErtmpPacketType::CodedFrames,
                2 => ErtmpPacketType::SequenceEnd,
                _ => return Err(RtmpError::UnsupportedMedia("invalid AVC packet type")),
            };
            let cts_ms = read_i24_be(&data[2..5]);
            Ok(VideoFrameInfo {
                codec: VideoCodec::H264,
                frame_type,
                packet_type,
                is_enhanced: false,
                dts_ms,
                cts_ms,
                payload: data.slice(5..),
            })
        } else if codec_id == 12 {
            // Non-standard legacy HEVC (CodecID 12 used by some Chinese encoders)
            if data.len() < 5 {
                return Err(RtmpError::UnsupportedMedia("truncated HEVC(12) tag"));
            }
            let pt = match data[1] {
                0 => ErtmpPacketType::SequenceStart,
                1 => ErtmpPacketType::CodedFrames,
                2 => ErtmpPacketType::SequenceEnd,
                _ => ErtmpPacketType::CodedFrames,
            };
            let cts_ms = read_i24_be(&data[2..5]);
            Ok(VideoFrameInfo {
                codec: VideoCodec::H265,
                frame_type,
                packet_type: pt,
                is_enhanced: false,
                dts_ms,
                cts_ms,
                payload: data.slice(5..),
            })
        } else {
            Ok(VideoFrameInfo {
                codec: VideoCodec::Unknown(codec_id),
                frame_type,
                packet_type: ErtmpPacketType::CodedFrames,
                is_enhanced: false,
                dts_ms,
                cts_ms: 0,
                payload: data.slice(1..),
            })
        }
    }
}

pub fn parse_audio_tag(dts_ms: u32, data: Bytes) -> Result<AudioFrameInfo, RtmpError> {
    if data.is_empty() {
        return Err(RtmpError::UnsupportedMedia("empty audio tag"));
    }

    let b0 = data[0];
    let sound_format = (b0 >> 4) & 0x0F;

    if sound_format == 9 {
        // Enhanced RTMP Audio Tag (SoundFormat == 9 -> ExHeader)
        if data.len() < 5 {
            return Err(RtmpError::UnsupportedMedia("truncated E-RTMP audio tag"));
        }
        let packet_type = b0 & 0x0F;
        let fourcc = &data[1..5];
        let codec = match fourcc {
            b"Opus" => AudioCodec::Opus,
            b"mp4a" => AudioCodec::Aac,
            b".mp3" => AudioCodec::Mp3,
            b"ac-3" => AudioCodec::Ac3,
            b"ec-3" => AudioCodec::Eac3,
            _ => AudioCodec::Unknown(sound_format),
        };
        Ok(AudioFrameInfo {
            codec,
            is_sequence_header: packet_type == 0,
            is_enhanced: true,
            dts_ms,
            payload: data.slice(5..),
        })
    } else if sound_format == 10 {
        // Legacy AAC
        if data.len() < 2 {
            return Err(RtmpError::UnsupportedMedia("truncated AAC audio tag"));
        }
        let aac_packet_type = data[1];
        Ok(AudioFrameInfo {
            codec: AudioCodec::Aac,
            is_sequence_header: aac_packet_type == 0,
            is_enhanced: false,
            dts_ms,
            payload: data.slice(2..),
        })
    } else if sound_format == 2 {
        Ok(AudioFrameInfo {
            codec: AudioCodec::Mp3,
            is_sequence_header: false,
            is_enhanced: false,
            dts_ms,
            payload: data.slice(1..),
        })
    } else {
        Ok(AudioFrameInfo {
            codec: AudioCodec::Unknown(sound_format),
            is_sequence_header: false,
            is_enhanced: false,
            dts_ms,
            payload: data.slice(1..),
        })
    }
}

#[inline]
fn read_i24_be(b: &[u8]) -> i32 {
    let raw = ((b[0] as i32) << 16) | ((b[1] as i32) << 8) | (b[2] as i32);
    // Sign-extend 24-bit integer to 32-bit
    if (raw & 0x0080_0000) != 0 {
        raw | !0x00FF_FFFF
    } else {
        raw
    }
}
