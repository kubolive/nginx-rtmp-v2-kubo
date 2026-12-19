use crate::{RawRtmpMessage, RtmpError};
use bytes::{BufMut, Bytes, BytesMut};
use std::collections::HashMap;

pub const DEFAULT_CHUNK_SIZE: usize = 128;
pub const MAX_CHUNK_SIZE: usize = 10 * 1024 * 1024;
pub const MAX_MESSAGE_SIZE: u32 = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RtmpMessageType {
    SetChunkSize = 1,
    Abort = 2,
    Ack = 3,
    UserControl = 4,
    WindowAckSize = 5,
    SetPeerBandwidth = 6,
    Audio = 8,
    Video = 9,
    Amf3Meta = 15,
    Amf3Shared = 16,
    Amf3Command = 17,
    Amf0Meta = 18,
    Amf0Shared = 19,
    Amf0Command = 20,
    Aggregate = 22,
}

impl RtmpMessageType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::SetChunkSize),
            2 => Some(Self::Abort),
            3 => Some(Self::Ack),
            4 => Some(Self::UserControl),
            5 => Some(Self::WindowAckSize),
            6 => Some(Self::SetPeerBandwidth),
            8 => Some(Self::Audio),
            9 => Some(Self::Video),
            15 => Some(Self::Amf3Meta),
            16 => Some(Self::Amf3Shared),
            17 => Some(Self::Amf3Command),
            18 => Some(Self::Amf0Meta),
            19 => Some(Self::Amf0Shared),
            20 => Some(Self::Amf0Command),
            22 => Some(Self::Aggregate),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtmpHeader {
    pub csid: u32,
    pub timestamp: u32,
    pub message_len: u32,
    pub message_type: u8,
    pub message_stream_id: u32,
}

#[derive(Debug, Clone)]
struct InStreamState {
    header: RtmpHeader,
    timestamp_delta: u32,
    has_extended_ts: bool,
    payload: BytesMut,
}

pub struct ChunkDecoder {
    in_buf: BytesMut,
    in_chunk_size: usize,
    streams: HashMap<u32, InStreamState>,
}

impl Default for ChunkDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkDecoder {
    pub fn new() -> Self {
        Self {
            in_buf: BytesMut::with_capacity(64 * 1024),
            in_chunk_size: DEFAULT_CHUNK_SIZE,
            streams: HashMap::new(),
        }
    }

    pub fn set_chunk_size(&mut self, size: usize) -> Result<(), RtmpError> {
        if size == 0 || size > MAX_CHUNK_SIZE {
            return Err(RtmpError::InvalidChunkSize(size as u32));
        }
        self.in_chunk_size = size;
        Ok(())
    }

    pub fn feed(&mut self, data: &[u8]) -> Result<Vec<RawRtmpMessage>, RtmpError> {
        self.in_buf.extend_from_slice(data);
        let mut out = Vec::new();

        while let Some(msg) = self.try_decode_one()? {
            if msg.header.message_type == RtmpMessageType::SetChunkSize as u8 && msg.payload.len() >= 4 {
                let new_size = u32::from_be_bytes([
                    msg.payload[0],
                    msg.payload[1],
                    msg.payload[2],
                    msg.payload[3],
                ]) as usize;
                self.set_chunk_size(new_size & 0x7FFF_FFFF)?;
            }
            out.push(msg);
        }

        Ok(out)
    }

    fn try_decode_one(&mut self) -> Result<Option<RawRtmpMessage>, RtmpError> {
        let buf = &self.in_buf[..];
        if buf.is_empty() {
            return Ok(None);
        }

        let mut pos = 0usize;
        let b0 = buf[pos];
        pos += 1;

        let fmt = (b0 >> 6) & 0x03;
        let csid_low = b0 & 0x3F;
        let csid: u32 = match csid_low {
            0 => {
                if buf.len() < pos + 1 {
                    return Ok(None);
                }
                let v = 64 + buf[pos] as u32;
                pos += 1;
                v
            }
            1 => {
                if buf.len() < pos + 2 {
                    return Ok(None);
                }
                let v = 64 + buf[pos] as u32 + 256 * (buf[pos + 1] as u32);
                pos += 2;
                v
            }
            n => n as u32,
        };

        let prev = self.streams.get(&csid).cloned();
        let mut header = prev
            .as_ref()
            .map(|s| s.header)
            .unwrap_or(RtmpHeader {
                csid,
                timestamp: 0,
                message_len: 0,
                message_type: 0,
                message_stream_id: 0,
            });
        let mut timestamp_delta = prev.as_ref().map(|s| s.timestamp_delta).unwrap_or(0);
        let mut has_extended_ts = prev.as_ref().map(|s| s.has_extended_ts).unwrap_or(false);
        let in_progress = prev.as_ref().map(|s| !s.payload.is_empty()).unwrap_or(false);

        match fmt {
            0 => {
                if buf.len() < pos + 11 {
                    return Ok(None);
                }
                let ts = u32::from_be_bytes([0, buf[pos], buf[pos + 1], buf[pos + 2]]);
                pos += 3;
                header.message_len = u32::from_be_bytes([0, buf[pos], buf[pos + 1], buf[pos + 2]]);
                pos += 3;
                header.message_type = buf[pos];
                pos += 1;
                header.message_stream_id =
                    u32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]);
                pos += 4;
                has_extended_ts = ts == 0x00FF_FFFF;
                header.timestamp = ts;
                timestamp_delta = 0;
            }
            1 => {
                if buf.len() < pos + 7 {
                    return Ok(None);
                }
                let ts = u32::from_be_bytes([0, buf[pos], buf[pos + 1], buf[pos + 2]]);
                pos += 3;
                header.message_len = u32::from_be_bytes([0, buf[pos], buf[pos + 1], buf[pos + 2]]);
                pos += 3;
                header.message_type = buf[pos];
                pos += 1;
                has_extended_ts = ts == 0x00FF_FFFF;
                timestamp_delta = ts;
            }
            2 => {
                if buf.len() < pos + 3 {
                    return Ok(None);
                }
                let ts = u32::from_be_bytes([0, buf[pos], buf[pos + 1], buf[pos + 2]]);
                pos += 3;
                has_extended_ts = ts == 0x00FF_FFFF;
                timestamp_delta = ts;
            }
            3 => {
                if prev.is_none() {
                    return Err(RtmpError::MalformedChunk("fmt=3 without prior chunk"));
                }
            }
            _ => unreachable!(),
        }

        if has_extended_ts {
            if buf.len() < pos + 4 {
                return Ok(None);
            }
            let ext_ts = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]);
            pos += 4;
            if fmt == 0 {
                header.timestamp = ext_ts;
            } else {
                timestamp_delta = ext_ts;
            }
        }

        if header.message_len > MAX_MESSAGE_SIZE {
            return Err(RtmpError::MessageTooLarge(header.message_len));
        }

        if !in_progress && fmt != 0 {
            header.timestamp = header.timestamp.wrapping_add(timestamp_delta);
        }

        let current_len = prev.as_ref().map(|s| s.payload.len()).unwrap_or(0);
        let remaining = (header.message_len as usize).saturating_sub(current_len);
        let to_read = remaining.min(self.in_chunk_size);

        if buf.len() < pos + to_read {
            return Ok(None);
        }

        if self.streams.len() >= 64 && !self.streams.contains_key(&csid) {
            if let Some(&idle_csid) = self
                .streams
                .iter()
                .find(|(_, s)| s.payload.is_empty())
                .map(|(k, _)| k)
            {
                self.streams.remove(&idle_csid);
            }
        }

        let entry = self.streams.entry(csid).or_insert_with(|| InStreamState {
            header,
            timestamp_delta,
            has_extended_ts,
            payload: BytesMut::with_capacity((header.message_len as usize).min(256 * 1024)),
        });
        entry.header = header;
        entry.timestamp_delta = timestamp_delta;
        entry.has_extended_ts = has_extended_ts;
        entry.payload.extend_from_slice(&self.in_buf[pos..pos + to_read]);
        let _ = self.in_buf.split_to(pos + to_read);
        if self.in_buf.is_empty() && self.in_buf.capacity() > 256 * 1024 {
            self.in_buf = BytesMut::with_capacity(64 * 1024);
        }

        if entry.payload.len() >= header.message_len as usize {
            let payload = Bytes::copy_from_slice(&entry.payload);
            entry.payload.clear();
            if entry.payload.capacity() > 512 * 1024 {
                entry.payload = BytesMut::with_capacity(64 * 1024);
            }
            return Ok(Some(RawRtmpMessage { header, payload }));
        }

        // More chunks needed for this message; recurse to check if next chunk is already buffered
        self.try_decode_one()
    }
}

pub struct ChunkEncoder {
    out_chunk_size: usize,
}

impl Default for ChunkEncoder {
    fn default() -> Self {
        Self::new(DEFAULT_CHUNK_SIZE)
    }
}

impl ChunkEncoder {
    pub fn new(out_chunk_size: usize) -> Self {
        Self {
            out_chunk_size: out_chunk_size.clamp(128, MAX_CHUNK_SIZE),
        }
    }

    pub fn set_chunk_size(&mut self, size: usize) {
        self.out_chunk_size = size.clamp(128, MAX_CHUNK_SIZE);
    }

    pub fn encode(&self, header: &RtmpHeader, payload: &[u8]) -> Bytes {
        let mut out = BytesMut::with_capacity(payload.len() + 64);
        let mut offset = 0usize;
        let total = payload.len();

        loop {
            let fmt = if offset == 0 { 0u8 } else { 3u8 };
            write_basic_header(fmt, header.csid, &mut out);

            let ext_ts = header.timestamp >= 0x00FF_FFFF;
            if fmt == 0 {
                let ts24 = if ext_ts { 0x00FF_FFFF } else { header.timestamp };
                out.put_u8(((ts24 >> 16) & 0xFF) as u8);
                out.put_u8(((ts24 >> 8) & 0xFF) as u8);
                out.put_u8((ts24 & 0xFF) as u8);

                let mlen = total as u32;
                out.put_u8(((mlen >> 16) & 0xFF) as u8);
                out.put_u8(((mlen >> 8) & 0xFF) as u8);
                out.put_u8((mlen & 0xFF) as u8);
                out.put_u8(header.message_type);
                out.put_u32_le(header.message_stream_id);
            }

            if ext_ts {
                out.put_u32(header.timestamp);
            }

            let end = (offset + self.out_chunk_size).min(total);
            out.extend_from_slice(&payload[offset..end]);
            offset = end;

            if offset >= total {
                break;
            }
        }

        out.freeze()
    }
}

fn write_basic_header(fmt: u8, csid: u32, out: &mut BytesMut) {
    let f = (fmt & 0x03) << 6;
    if csid < 64 {
        out.put_u8(f | (csid as u8));
    } else if csid < 320 {
        out.put_u8(f);
        out.put_u8((csid - 64) as u8);
    } else {
        out.put_u8(f | 1);
        let v = csid - 64;
        out.put_u8((v & 0xFF) as u8);
        out.put_u8(((v >> 8) & 0xFF) as u8);
    }
}
