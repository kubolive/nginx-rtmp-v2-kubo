//! Sans-I/O RTMP & Enhanced RTMP (E-RTMP) protocol engine.

pub mod amf;
pub mod chunk;
pub mod client;
pub mod ertmp;
pub mod handshake;
pub mod session;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use amf::{AmfValue, RtmpCommand};
pub use chunk::{ChunkDecoder, ChunkEncoder, RtmpHeader, RtmpMessageType};
pub use client::{ClientAction, ClientState, RtmpClientRole, RtmpClientSession, RtmpUrl};
pub use ertmp::{
    parse_audio_tag, parse_video_tag, AudioCodec, AudioFrameInfo, ErtmpPacketType, FrameType,
    MediaFrame, VideoCodec, VideoFrameInfo,
};
pub use handshake::{HandshakeRole, HandshakeState, RtmpHandshake};
pub use session::{PublisherRegistry, RtmpSession, SessionAction, SessionRole, SessionState};

#[derive(Debug, Error)]
pub enum RtmpError {
    #[error("incomplete data, need {0} more bytes")]
    Incomplete(usize),

    #[error("invalid RTMP version: {0}")]
    InvalidVersion(u8),

    #[error("handshake verification failed: {0}")]
    HandshakeFailed(&'static str),

    #[error("malformed chunk header: {0}")]
    MalformedChunk(&'static str),

    #[error("chunk size out of bounds: {0}")]
    InvalidChunkSize(u32),

    #[error("message too large: {0} bytes")]
    MessageTooLarge(u32),

    #[error("AMF decode error: {0}")]
    AmfDecode(&'static str),

    #[error("unsupported codec or tag: {0}")]
    UnsupportedMedia(&'static str),

    #[error("invalid session state for command: {0}")]
    InvalidState(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StreamKey {
    pub app: String,
    pub name: String,
}

impl StreamKey {
    pub fn new(app: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            app: app.into(),
            name: name.into(),
        }
    }

    pub fn full_path(&self) -> String {
        format!("{}/{}", self.app, self.name)
    }
}

#[derive(Debug, Clone)]
pub struct RawRtmpMessage {
    pub header: RtmpHeader,
    pub payload: Bytes,
}
