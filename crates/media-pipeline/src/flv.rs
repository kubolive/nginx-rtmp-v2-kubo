//! Zero-copy HTTP-FLV tag serializer & GOP cache for instant playback start.

use bytes::{BufMut, Bytes, BytesMut};
use rtmp_protocol::RawRtmpMessage;

/// Standard FLV file header (9 bytes + 4-byte PreviousTagSize0 = 13 bytes)
pub fn flv_stream_header(has_video: bool, has_audio: bool) -> Bytes {
    let mut flags = 0u8;
    if has_video {
        flags |= 0x01;
    }
    if has_audio {
        flags |= 0x04;
    }
    Bytes::from_static(&[b'F', b'L', b'V', 0x01, 0x05, 0, 0, 0, 0x09, 0, 0, 0, 0])
        .slice(..)
        .try_into()
        .map(|_: Bytes| {
            let mut b = BytesMut::with_capacity(13);
            b.extend_from_slice(&[b'F', b'L', b'V', 0x01, flags, 0, 0, 0, 0x09, 0, 0, 0, 0]);
            b.freeze()
        })
        .unwrap_or_else(|_| Bytes::new())
}

/// Serializes an RTMP media message into a complete FLV tag + 4-byte PreviousTagSize.
pub fn encode_flv_tag(msg: &RawRtmpMessage) -> Bytes {
    let payload_len = msg.payload.len();
    let mut out = BytesMut::with_capacity(11 + payload_len + 4);
    let ts = msg.header.timestamp;

    out.put_u8(msg.header.message_type);
    out.put_u8(((payload_len >> 16) & 0xFF) as u8);
    out.put_u8(((payload_len >> 8) & 0xFF) as u8);
    out.put_u8((payload_len & 0xFF) as u8);
    out.put_u8(((ts >> 16) & 0xFF) as u8);
    out.put_u8(((ts >> 8) & 0xFF) as u8);
    out.put_u8((ts & 0xFF) as u8);
    out.put_u8(((ts >> 24) & 0xFF) as u8); // TimestampExtended
    out.put_u8(0); // StreamID = 0 (3 bytes)
    out.put_u8(0);
    out.put_u8(0);

    out.extend_from_slice(&msg.payload);
    out.put_u32((11 + payload_len) as u32); // PreviousTagSize
    out.freeze()
}

/// GOP Cache holding sequence headers + current GOP FLV tags for instant burst on connect.
#[derive(Debug, Default)]
pub struct GopCache {
    pub video_seq_header: Option<Bytes>,
    pub audio_seq_header: Option<Bytes>,
    pub frames: Vec<Bytes>,
    max_frames: usize,
}

impl GopCache {
    pub fn new(max_frames: usize) -> Self {
        Self {
            video_seq_header: None,
            audio_seq_header: None,
            frames: Vec::with_capacity(128),
            max_frames,
        }
    }

    pub fn push_video(&mut self, is_seq_header: bool, is_keyframe: bool, tag: Bytes) {
        if is_seq_header {
            self.video_seq_header = Some(tag);
            return;
        }
        if is_keyframe {
            self.frames.clear();
        }
        if self.frames.len() < self.max_frames {
            self.frames.push(tag);
        }
    }

    pub fn push_audio(&mut self, is_seq_header: bool, tag: Bytes) {
        if is_seq_header {
            self.audio_seq_header = Some(tag);
            return;
        }
        if self.frames.len() < self.max_frames {
            self.frames.push(tag);
        }
    }

    pub fn snapshot_burst(&self) -> Vec<Bytes> {
        let mut out = Vec::with_capacity(self.frames.len() + 2);
        if let Some(vh) = &self.video_seq_header {
            out.push(vh.clone());
        }
        if let Some(ah) = &self.audio_seq_header {
            out.push(ah.clone());
        }
        out.extend(self.frames.iter().cloned());
        out
    }
}
