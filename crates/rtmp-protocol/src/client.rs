use crate::amf::{decode_amf0_command, encode_command, AmfValue};
use crate::chunk::{ChunkDecoder, ChunkEncoder, RtmpHeader, RtmpMessageType};
use crate::ertmp::{parse_audio_tag, parse_video_tag, MediaFrame};
use crate::handshake::{HandshakeRole, RtmpHandshake};
use crate::{RawRtmpMessage, RtmpError};
use bytes::{BufMut, Bytes, BytesMut};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtmpUrl {
    pub use_tls: bool,
    pub host: String,
    pub port: u16,
    pub app: String,
    pub stream: String,
    pub tc_url: String,
}

impl RtmpUrl {
    pub fn parse(url: &str) -> Result<Self, RtmpError> {
        let trimmed = url.trim();
        let (use_tls, rest, default_port, scheme) = if let Some(r) = trimmed.strip_prefix("rtmps://") {
            (true, r, 443u16, "rtmps")
        } else if let Some(r) = trimmed.strip_prefix("rtmp://") {
            (false, r, 1935u16, "rtmp")
        } else {
            return Err(RtmpError::InvalidState(
                "URL must start with rtmp:// or rtmps://",
            ));
        };
        let (host_port, path) = rest
            .split_once('/')
            .ok_or(RtmpError::InvalidState("RTMP URL missing /app/stream"))?;
        if host_port.is_empty() {
            return Err(RtmpError::InvalidState("RTMP URL missing host"));
        }
        let (host, port) = if let Some((h, p)) = host_port.rsplit_once(':') {
            let parsed_port = p
                .parse::<u16>()
                .map_err(|_| RtmpError::InvalidState("invalid RTMP port"))?;
            (h.to_string(), parsed_port)
        } else {
            (host_port.to_string(), default_port)
        };

        let path = path.trim_start_matches('/');
        let (app, stream) = match path.split_once('/') {
            Some((a, s)) if !a.is_empty() && !s.is_empty() => (a.to_string(), s.to_string()),
            _ => {
                return Err(RtmpError::InvalidState(
                    "RTMP URL must include /app/stream",
                ))
            }
        };

        let tc_url = if port == default_port {
            format!("{scheme}://{host}/{app}")
        } else {
            format!("{scheme}://{host}:{port}/{app}")
        };

        Ok(Self {
            use_tls,
            host,
            port,
            app,
            stream,
            tc_url,
        })
    }

    pub fn socket_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtmpClientRole {
    Pull,
    Push,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientState {
    Handshake,
    Connecting,
    CreatingStream,
    OpeningMedia,
    Active,
    Closed,
}

#[derive(Debug)]
pub enum ClientAction {
    SendBytes(Bytes),
    ReadyToPublish { stream_id: u32 },
    PlayStarted { stream_id: u32 },
    MediaReceived {
        frame: MediaFrame,
        raw_tag: RawRtmpMessage,
    },
    Closed { reason: String },
}

pub struct RtmpClientSession {
    pub role: RtmpClientRole,
    pub state: ClientState,
    pub url: RtmpUrl,
    handshake: RtmpHandshake,
    decoder: ChunkDecoder,
    encoder: ChunkEncoder,
    pub stream_id: u32,
    next_tx_id: f64,
    connect_tx_id: f64,
    create_stream_tx_id: f64,
    bytes_received: u64,
    last_ack_sent: u64,
    window_ack_size: u32,
}

impl RtmpClientSession {
    pub fn new(role: RtmpClientRole, url: RtmpUrl) -> Self {
        Self {
            role,
            state: ClientState::Handshake,
            url,
            handshake: RtmpHandshake::new(HandshakeRole::Client),
            decoder: ChunkDecoder::default(),
            encoder: ChunkEncoder::default(),
            stream_id: 1,
            next_tx_id: 1.0,
            connect_tx_id: 1.0,
            create_stream_tx_id: 2.0,
            bytes_received: 0,
            last_ack_sent: 0,
            window_ack_size: 2_500_000,
        }
    }

    pub fn start_handshake(&mut self) -> Result<Bytes, RtmpError> {
        self.handshake.generate_c0_c1()
    }

    pub fn feed_bytes(&mut self, data: &[u8]) -> Result<Vec<ClientAction>, RtmpError> {
        let mut actions = Vec::new();
        self.bytes_received = self.bytes_received.saturating_add(data.len() as u64);

        let decoded = if !self.handshake.is_done() {
            if let Some(out) = self.handshake.feed(data)? {
                actions.push(ClientAction::SendBytes(out));
            }
            if !self.handshake.is_done() {
                return Ok(actions);
            }

            // Handshake complete -> send SetChunkSize + connect
            self.state = ClientState::Connecting;
            actions.push(ClientAction::SendBytes(self.build_set_chunk_size(4096)));
            actions.push(ClientAction::SendBytes(self.build_connect()));

            let leftover = self.handshake.take_remaining();
            if !leftover.is_empty() {
                self.decoder.feed(&leftover)?
            } else {
                Vec::new()
            }
        } else {
            self.decoder.feed(data)?
        };

        if self.bytes_received.saturating_sub(self.last_ack_sent) >= (self.window_ack_size as u64 / 2).max(65536) {
            self.last_ack_sent = self.bytes_received;
            actions.push(ClientAction::SendBytes(self.build_ack(self.bytes_received as u32)));
        }

        for msg in decoded {
            self.handle_message(msg, &mut actions)?;
        }

        Ok(actions)
    }

    pub fn encode_media(&self, raw: &RawRtmpMessage) -> Bytes {
        let csid = match raw.header.message_type {
            8 => 4,
            9 => 6,
            _ => 5,
        };
        let hdr = RtmpHeader {
            csid,
            timestamp: raw.header.timestamp,
            message_len: raw.payload.len() as u32,
            message_type: raw.header.message_type,
            message_stream_id: self.stream_id,
        };
        self.encoder.encode(&hdr, &raw.payload)
    }

    fn handle_message(
        &mut self,
        msg: RawRtmpMessage,
        actions: &mut Vec<ClientAction>,
    ) -> Result<(), RtmpError> {
        match RtmpMessageType::from_u8(msg.header.message_type) {
            Some(RtmpMessageType::SetChunkSize) => {
                if msg.payload.len() >= 4 {
                    let size = u32::from_be_bytes([
                        msg.payload[0],
                        msg.payload[1],
                        msg.payload[2],
                        msg.payload[3],
                    ]) & 0x7FFF_FFFF;
                    self.decoder.set_chunk_size(size as usize)?;
                }
            }
            Some(RtmpMessageType::WindowAckSize) => {
                if msg.payload.len() >= 4 {
                    self.window_ack_size = u32::from_be_bytes([
                        msg.payload[0],
                        msg.payload[1],
                        msg.payload[2],
                        msg.payload[3],
                    ])
                    .max(65536);
                }
            }
            Some(RtmpMessageType::UserControl) => {
                if msg.payload.len() >= 6 {
                    let evt = u16::from_be_bytes([msg.payload[0], msg.payload[1]]);
                    if evt == 6 {
                        // PingRequest -> PingResponse (event type 7)
                        let mut resp = BytesMut::with_capacity(6);
                        resp.put_u16(7);
                        resp.extend_from_slice(&msg.payload[2..6]);
                        let hdr = RtmpHeader {
                            csid: 2,
                            timestamp: 0,
                            message_len: 6,
                            message_type: RtmpMessageType::UserControl as u8,
                            message_stream_id: 0,
                        };
                        actions.push(ClientAction::SendBytes(self.encoder.encode(&hdr, &resp)));
                    }
                }
            }
            Some(RtmpMessageType::Amf0Command) | Some(RtmpMessageType::Amf3Command) => {
                let mut payload = &msg.payload[..];
                if msg.header.message_type == RtmpMessageType::Amf3Command as u8 && !payload.is_empty() {
                    payload = &payload[1..];
                }
                if let Ok(cmd) = decode_amf0_command(payload) {
                    self.handle_command(cmd.name.as_str(), cmd.transaction_id, &cmd.args, actions);
                }
            }
            Some(RtmpMessageType::Audio) => {
                if self.role == RtmpClientRole::Pull && !msg.payload.is_empty() {
                    if let Ok(info) = parse_audio_tag(msg.header.timestamp, msg.payload.clone()) {
                        actions.push(ClientAction::MediaReceived {
                            frame: MediaFrame::Audio(info),
                            raw_tag: msg,
                        });
                    }
                }
            }
            Some(RtmpMessageType::Video) => {
                if self.role == RtmpClientRole::Pull && !msg.payload.is_empty() {
                    if let Ok(info) = parse_video_tag(msg.header.timestamp, msg.payload.clone()) {
                        actions.push(ClientAction::MediaReceived {
                            frame: MediaFrame::Video(info),
                            raw_tag: msg,
                        });
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_command(
        &mut self,
        name: &str,
        tx_id: f64,
        args: &[AmfValue],
        actions: &mut Vec<ClientAction>,
    ) {
        match name {
            "_result" => {
                if self.state == ClientState::Connecting && (tx_id - self.connect_tx_id).abs() < 0.5 {
                    self.state = ClientState::CreatingStream;
                    if self.role == RtmpClientRole::Push {
                        let stream_name = self.url.stream.clone();
                        actions.push(ClientAction::SendBytes(self.build_simple_cmd("releaseStream", &stream_name)));
                        actions.push(ClientAction::SendBytes(self.build_simple_cmd("FCPublish", &stream_name)));
                    }
                    let (cs_tx, pkt) = self.build_create_stream();
                    self.create_stream_tx_id = cs_tx;
                    actions.push(ClientAction::SendBytes(pkt));
                } else if self.state == ClientState::CreatingStream
                    && (tx_id - self.create_stream_tx_id).abs() < 0.5
                {
                    if let Some(sid) = args.first().and_then(|v| v.as_f64()) {
                        self.stream_id = (sid as u32).max(1);
                    }
                    self.state = ClientState::OpeningMedia;
                    match self.role {
                        RtmpClientRole::Push => {
                            actions.push(ClientAction::SendBytes(self.build_publish()));
                        }
                        RtmpClientRole::Pull => {
                            actions.push(ClientAction::SendBytes(self.build_play()));
                        }
                    }
                }
            }
            "_error" => {
                self.state = ClientState::Closed;
                actions.push(ClientAction::Closed {
                    reason: format!("remote _error on tx {tx_id}"),
                });
            }
            "onStatus" => {
                let code = args
                    .first()
                    .and_then(|v| v.as_object())
                    .and_then(|m| m.get("code"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if code == "NetStream.Publish.Start" {
                    self.state = ClientState::Active;
                    actions.push(ClientAction::ReadyToPublish {
                        stream_id: self.stream_id,
                    });
                } else if code == "NetStream.Play.Start" {
                    self.state = ClientState::Active;
                    actions.push(ClientAction::PlayStarted {
                        stream_id: self.stream_id,
                    });
                } else if code.contains("Failed") || code.contains("BadName") || code.contains("Rejected") {
                    self.state = ClientState::Closed;
                    actions.push(ClientAction::Closed {
                        reason: format!("onStatus {code}"),
                    });
                }
            }
            _ => {}
        }
    }

    fn alloc_tx_id(&mut self) -> f64 {
        let id = self.next_tx_id;
        self.next_tx_id += 1.0;
        id
    }

    fn build_set_chunk_size(&mut self, size: u32) -> Bytes {
        self.encoder.set_chunk_size(size as usize);
        let payload = size.to_be_bytes();
        let hdr = RtmpHeader {
            csid: 2,
            timestamp: 0,
            message_len: 4,
            message_type: RtmpMessageType::SetChunkSize as u8,
            message_stream_id: 0,
        };
        self.encoder.encode(&hdr, &payload)
    }

    fn build_ack(&self, seq: u32) -> Bytes {
        let payload = seq.to_be_bytes();
        let hdr = RtmpHeader {
            csid: 2,
            timestamp: 0,
            message_len: 4,
            message_type: RtmpMessageType::Ack as u8,
            message_stream_id: 0,
        };
        self.encoder.encode(&hdr, &payload)
    }

    fn build_connect(&mut self) -> Bytes {
        let tx = self.alloc_tx_id();
        self.connect_tx_id = tx;
        let mut obj = BTreeMap::new();
        obj.insert("app".to_string(), AmfValue::String(self.url.app.clone()));
        obj.insert("type".to_string(), AmfValue::String("nonprivate".to_string()));
        obj.insert(
            "flashVer".to_string(),
            AmfValue::String("FMLE/3.0 (compatible; kubo-nginx-rtmp-rs)".to_string()),
        );
        obj.insert("tcUrl".to_string(), AmfValue::String(self.url.tc_url.clone()));

        let payload = encode_command(&[
            AmfValue::String("connect".to_string()),
            AmfValue::Number(tx),
            AmfValue::Object(obj),
        ]);
        let hdr = RtmpHeader {
            csid: 3,
            timestamp: 0,
            message_len: payload.len() as u32,
            message_type: RtmpMessageType::Amf0Command as u8,
            message_stream_id: 0,
        };
        self.encoder.encode(&hdr, &payload)
    }

    fn build_simple_cmd(&mut self, cmd_name: &str, arg: &str) -> Bytes {
        let tx = self.alloc_tx_id();
        let payload = encode_command(&[
            AmfValue::String(cmd_name.to_string()),
            AmfValue::Number(tx),
            AmfValue::Null,
            AmfValue::String(arg.to_string()),
        ]);
        let hdr = RtmpHeader {
            csid: 3,
            timestamp: 0,
            message_len: payload.len() as u32,
            message_type: RtmpMessageType::Amf0Command as u8,
            message_stream_id: 0,
        };
        self.encoder.encode(&hdr, &payload)
    }

    fn build_create_stream(&mut self) -> (f64, Bytes) {
        let tx = self.alloc_tx_id();
        let payload = encode_command(&[
            AmfValue::String("createStream".to_string()),
            AmfValue::Number(tx),
            AmfValue::Null,
        ]);
        let hdr = RtmpHeader {
            csid: 3,
            timestamp: 0,
            message_len: payload.len() as u32,
            message_type: RtmpMessageType::Amf0Command as u8,
            message_stream_id: 0,
        };
        (tx, self.encoder.encode(&hdr, &payload))
    }

    fn build_publish(&self) -> Bytes {
        let payload = encode_command(&[
            AmfValue::String("publish".to_string()),
            AmfValue::Number(0.0),
            AmfValue::Null,
            AmfValue::String(self.url.stream.clone()),
            AmfValue::String("live".to_string()),
        ]);
        let hdr = RtmpHeader {
            csid: 8,
            timestamp: 0,
            message_len: payload.len() as u32,
            message_type: RtmpMessageType::Amf0Command as u8,
            message_stream_id: self.stream_id,
        };
        self.encoder.encode(&hdr, &payload)
    }

    fn build_play(&self) -> Bytes {
        let payload = encode_command(&[
            AmfValue::String("play".to_string()),
            AmfValue::Number(0.0),
            AmfValue::Null,
            AmfValue::String(self.url.stream.clone()),
            AmfValue::Number(-2.0),
        ]);
        let hdr = RtmpHeader {
            csid: 8,
            timestamp: 0,
            message_len: payload.len() as u32,
            message_type: RtmpMessageType::Amf0Command as u8,
            message_stream_id: self.stream_id,
        };
        self.encoder.encode(&hdr, &payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rtmp_url_parse() {
        let u1 = RtmpUrl::parse("rtmp://live.example.com/live/vtv1hd").unwrap();
        assert_eq!(u1.host, "live.example.com");
        assert_eq!(u1.port, 1935);
        assert_eq!(u1.app, "live");
        assert_eq!(u1.stream, "vtv1hd");
        assert_eq!(u1.tc_url, "rtmp://live.example.com/live");

        let u2 = RtmpUrl::parse("rtmp://10.0.0.5:1936/app/key_123").unwrap();
        assert!(!u2.use_tls);
        assert_eq!(u2.port, 1936);
        assert_eq!(u2.socket_addr(), "10.0.0.5:1936");
        assert_eq!(u2.tc_url, "rtmp://10.0.0.5:1936/app");

        let u3 = RtmpUrl::parse("rtmps://live-api-s.facebook.com/rtmp/FB-12345").unwrap();
        assert!(u3.use_tls);
        assert_eq!(u3.port, 443);
        assert_eq!(u3.app, "rtmp");
        assert_eq!(u3.stream, "FB-12345");
        assert_eq!(u3.tc_url, "rtmps://live-api-s.facebook.com/rtmp");
    }

    #[test]
    fn test_client_server_handshake_and_connect() {
        use crate::{PublisherRegistry, RtmpSession, SessionAction};

        let url = RtmpUrl::parse("rtmp://127.0.0.1/live/relay_test").unwrap();
        let mut client = RtmpClientSession::new(RtmpClientRole::Push, url);
        let mut server = RtmpSession::new(1, PublisherRegistry::new());

        let mut to_server = vec![client.start_handshake().unwrap()];
        for _ in 0..8 {
            if to_server.is_empty() {
                break;
            }
            let mut to_client = Vec::new();
            for pkt in to_server.drain(..) {
                for sa in server.feed_bytes(&pkt).unwrap() {
                    if let SessionAction::SendBytes(b) = sa {
                        to_client.push(b);
                    }
                }
            }
            for pkt in to_client {
                for ca in client.feed_bytes(&pkt).unwrap() {
                    if let ClientAction::SendBytes(b) = ca {
                        to_server.push(b);
                    }
                }
            }
        }
        assert_eq!(client.state, ClientState::Active);
    }
}
