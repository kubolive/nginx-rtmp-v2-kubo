use crate::RtmpError;
use bytes::{BufMut, Bytes, BytesMut};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum AmfValue {
    Number(f64),
    Boolean(bool),
    String(String),
    Object(BTreeMap<String, AmfValue>),
    Null,
    Undefined,
    EcmaArray(BTreeMap<String, AmfValue>),
    StrictArray(Vec<AmfValue>),
}

impl AmfValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            AmfValue::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            AmfValue::Number(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&BTreeMap<String, AmfValue>> {
        match self {
            AmfValue::Object(map) | AmfValue::EcmaArray(map) => Some(map),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RtmpCommand {
    pub name: String,
    pub transaction_id: f64,
    pub command_object: AmfValue,
    pub args: Vec<AmfValue>,
}

pub fn decode_amf0_command(mut data: &[u8]) -> Result<RtmpCommand, RtmpError> {
    // AMF3 command messages start with a 0x00 format byte before AMF0 payload.
    if data.first() == Some(&0x00) && data.get(1) == Some(&0x02) {
        data = &data[1..];
    }

    let mut values = Vec::new();
    let mut cursor = data;
    while !cursor.is_empty() {
        let (val, rest) = decode_amf0_value(cursor)?;
        values.push(val);
        cursor = rest;
    }

    if values.len() < 2 {
        return Err(RtmpError::AmfDecode("command requires name and txn id"));
    }

    let name = values[0]
        .as_str()
        .ok_or(RtmpError::AmfDecode("command name must be string"))?
        .to_string();
    let transaction_id = values[1]
        .as_f64()
        .ok_or(RtmpError::AmfDecode("transaction id must be number"))?;
    let command_object = values.get(2).cloned().unwrap_or(AmfValue::Null);
    let args = if values.len() > 3 {
        values[3..].to_vec()
    } else {
        Vec::new()
    };

    Ok(RtmpCommand {
        name,
        transaction_id,
        command_object,
        args,
    })
}

pub fn decode_amf0_value(data: &[u8]) -> Result<(AmfValue, &[u8]), RtmpError> {
    if data.is_empty() {
        return Err(RtmpError::AmfDecode("unexpected EOF"));
    }
    let marker = data[0];
    let rest = &data[1..];
    match marker {
        0x00 => {
            if rest.len() < 8 {
                return Err(RtmpError::AmfDecode("truncated number"));
            }
            let num = f64::from_be_bytes(rest[..8].try_into().map_err(|_| RtmpError::AmfDecode("f64"))?);
            Ok((AmfValue::Number(num), &rest[8..]))
        }
        0x01 => {
            if rest.is_empty() {
                return Err(RtmpError::AmfDecode("truncated boolean"));
            }
            Ok((AmfValue::Boolean(rest[0] != 0), &rest[1..]))
        }
        0x02 => {
            let (s, rem) = read_utf8(rest)?;
            Ok((AmfValue::String(s), rem))
        }
        0x03 => {
            let (map, rem) = read_object_properties(rest)?;
            Ok((AmfValue::Object(map), rem))
        }
        0x05 => Ok((AmfValue::Null, rest)),
        0x06 => Ok((AmfValue::Undefined, rest)),
        0x08 => {
            if rest.len() < 4 {
                return Err(RtmpError::AmfDecode("truncated ecma array count"));
            }
            let (map, rem) = read_object_properties(&rest[4..])?;
            Ok((AmfValue::EcmaArray(map), rem))
        }
        0x0A => {
            if rest.len() < 4 {
                return Err(RtmpError::AmfDecode("truncated strict array"));
            }
            let count = u32::from_be_bytes(rest[..4].try_into().map_err(|_| RtmpError::AmfDecode("len"))?);
            let mut rem = &rest[4..];
            let mut arr = Vec::with_capacity((count as usize).min(1024));
            for _ in 0..count {
                let (v, next) = decode_amf0_value(rem)?;
                arr.push(v);
                rem = next;
            }
            Ok((AmfValue::StrictArray(arr), rem))
        }
        0x0C => {
            if rest.len() < 4 {
                return Err(RtmpError::AmfDecode("truncated long string"));
            }
            let len = u32::from_be_bytes(rest[..4].try_into().map_err(|_| RtmpError::AmfDecode("len"))?) as usize;
            let rem = &rest[4..];
            if rem.len() < len {
                return Err(RtmpError::AmfDecode("truncated long string body"));
            }
            let s = String::from_utf8_lossy(&rem[..len]).into_owned();
            Ok((AmfValue::String(s), &rem[len..]))
        }
        0x0B => {
            // Date: 8-byte f64 + 2-byte timezone
            if rest.len() < 10 {
                return Err(RtmpError::AmfDecode("truncated date"));
            }
            let num = f64::from_be_bytes(rest[..8].try_into().map_err(|_| RtmpError::AmfDecode("date"))?);
            Ok((AmfValue::Number(num), &rest[10..]))
        }
        _ => Err(RtmpError::AmfDecode("unsupported AMF0 marker")),
    }
}

fn read_utf8(data: &[u8]) -> Result<(String, &[u8]), RtmpError> {
    if data.len() < 2 {
        return Err(RtmpError::AmfDecode("truncated string length"));
    }
    let len = u16::from_be_bytes([data[0], data[1]]) as usize;
    let rem = &data[2..];
    if rem.len() < len {
        return Err(RtmpError::AmfDecode("truncated string body"));
    }
    let s = String::from_utf8_lossy(&rem[..len]).into_owned();
    Ok((s, &rem[len..]))
}

fn read_object_properties(mut data: &[u8]) -> Result<(BTreeMap<String, AmfValue>, &[u8]), RtmpError> {
    let mut map = BTreeMap::new();
    loop {
        if data.len() < 3 {
            return Err(RtmpError::AmfDecode("unterminated object"));
        }
        if data[0] == 0 && data[1] == 0 && data[2] == 0x09 {
            return Ok((map, &data[3..]));
        }
        let (key, rem) = read_utf8(data)?;
        let (val, next) = decode_amf0_value(rem)?;
        map.insert(key, val);
        data = next;
    }
}

pub fn encode_amf0_value(val: &AmfValue, out: &mut BytesMut) {
    match val {
        AmfValue::Number(n) => {
            out.put_u8(0x00);
            out.put_f64(*n);
        }
        AmfValue::Boolean(b) => {
            out.put_u8(0x01);
            out.put_u8(if *b { 1 } else { 0 });
        }
        AmfValue::String(s) => {
            out.put_u8(0x02);
            let bytes = s.as_bytes();
            let len = bytes.len().min(u16::MAX as usize) as u16;
            out.put_u16(len);
            out.extend_from_slice(&bytes[..len as usize]);
        }
        AmfValue::Object(map) => {
            out.put_u8(0x03);
            for (k, v) in map {
                let kb = k.as_bytes();
                let len = kb.len().min(u16::MAX as usize) as u16;
                out.put_u16(len);
                out.extend_from_slice(&kb[..len as usize]);
                encode_amf0_value(v, out);
            }
            out.extend_from_slice(&[0x00, 0x00, 0x09]);
        }
        AmfValue::Null => out.put_u8(0x05),
        AmfValue::Undefined => out.put_u8(0x06),
        AmfValue::EcmaArray(map) => {
            out.put_u8(0x08);
            out.put_u32(map.len() as u32);
            for (k, v) in map {
                let kb = k.as_bytes();
                let len = kb.len().min(u16::MAX as usize) as u16;
                out.put_u16(len);
                out.extend_from_slice(&kb[..len as usize]);
                encode_amf0_value(v, out);
            }
            out.extend_from_slice(&[0x00, 0x00, 0x09]);
        }
        AmfValue::StrictArray(arr) => {
            out.put_u8(0x0A);
            out.put_u32(arr.len() as u32);
            for v in arr {
                encode_amf0_value(v, out);
            }
        }
    }
}

pub fn encode_command(values: &[AmfValue]) -> Bytes {
    let mut buf = BytesMut::with_capacity(256);
    for v in values {
        encode_amf0_value(v, &mut buf);
    }
    buf.freeze()
}

pub fn build_on_status(level: &str, code: &str, description: &str) -> Bytes {
    let mut info = BTreeMap::new();
    info.insert("level".to_string(), AmfValue::String(level.to_string()));
    info.insert("code".to_string(), AmfValue::String(code.to_string()));
    info.insert(
        "description".to_string(),
        AmfValue::String(description.to_string()),
    );
    encode_command(&[
        AmfValue::String("onStatus".to_string()),
        AmfValue::Number(0.0),
        AmfValue::Null,
        AmfValue::Object(info),
    ])
}
