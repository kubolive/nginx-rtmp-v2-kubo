use crate::amf::{build_on_status, decode_amf0_command, encode_command, AmfValue};
use crate::chunk::{ChunkDecoder, ChunkEncoder, RtmpHeader, RtmpMessageType};
use crate::ertmp::{parse_audio_tag, parse_video_tag, MediaFrame};
use crate::handshake::{HandshakeRole, RtmpHandshake};
use crate::{RawRtmpMessage, RtmpError, StreamKey};
use bytes::{BufMut, Bytes, BytesMut};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRole {
    Unknown,
    Publisher,
    Subscriber,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Handshake,
    Connected,
    Publishing,
    Playing,
    Closed,
}

#[derive(Debug)]
pub enum SessionAction {
    SendBytes(Bytes),
    /// Emitted when Kick & Replace terminates an older publisher session.
    KickPublisher { old_session_id: u64, key: StreamKey },
    PublishStarted { session_id: u64, key: StreamKey },
    PlayStarted { session_id: u64, key: StreamKey },
    MediaReceived { key: StreamKey, frame: MediaFrame, raw_flv_tag: RawRtmpMessage },
    Closed { session_id: u64 },
}

/// Thread-safe registry implementing Kick & Replace Session Policy.
/// When a new valid publisher connects with an active `stream_key`, the old
/// publisher session is atomically replaced and marked for immediate teardown.
#[derive(Debug, Default, Clone)]
pub struct PublisherRegistry {
    active: Arc<Mutex<HashMap<String, u64>>>,
}

impl PublisherRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `new_session_id` for `key`. Returns `Some(old_session_id)` if
    /// an existing stale/hung publisher must be kicked & replaced.
    pub fn register_publisher(&self, key: &StreamKey, new_session_id: u64) -> Option<u64> {
        let mut guard = self.active.lock().ok()?;
        guard.insert(key.full_path(), new_session_id)
    }

    pub fn unregister_if_match(&self, key: &StreamKey, session_id: u64) {
        if let Ok(mut guard) = self.active.lock() {
            let full = key.full_path();
            if guard.get(&full).copied() == Some(session_id) {
                guard.remove(&full);
            }
        }
    }

    pub fn current_publisher(&self, key: &StreamKey) -> Option<u64> {
        self.active.lock().ok()?.get(&key.full_path()).copied()
    }
}

pub struct RtmpSession {
    pub id: u64,
    pub state: SessionState,
    pub role: SessionRole,
    pub app: String,
    pub stream_key: Option<StreamKey>,
    handshake: RtmpHandshake,
    decoder: ChunkDecoder,
    encoder: ChunkEncoder,
    registry: PublisherRegistry,
}

impl RtmpSession {
    pub fn new(id: u64, registry: PublisherRegistry) -> Self {
        Self {
            id,
            state: SessionState::Handshake,
            role: SessionRole::Unknown,
            app: String::new(),
            stream_key: None,
            handshake: RtmpHandshake::new(HandshakeRole::Server),
            decoder: ChunkDecoder::new(),
            encoder: ChunkEncoder::new(4096),
            registry,
        }
    }

    pub fn feed_bytes(&mut self, data: &[u8]) -> Result<Vec<SessionAction>, RtmpError> {
        let mut actions = Vec::new();

        if !self.handshake.is_done() {
            if let Some(out) = self.handshake.feed(data)? {
                actions.push(SessionAction::SendBytes(out));
            }
            if !self.handshake.is_done() {
                return Ok(actions);
            }
            self.state = SessionState::Connected;
            let rem = self.handshake.take_remaining();
            if !rem.is_empty() {
                self.process_chunks(&rem, &mut actions)?;
            }
            return Ok(actions);
        }

        self.process_chunks(data, &mut actions)?;
        Ok(actions)
    }

    fn process_chunks(
        &mut self,
        data: &[u8],
        actions: &mut Vec<SessionAction>,
    ) -> Result<(), RtmpError> {
        let messages = self.decoder.feed(data)?;
        for msg in messages {
            match RtmpMessageType::from_u8(msg.header.message_type) {
                Some(RtmpMessageType::Amf0Command | RtmpMessageType::Amf3Command) => {
                    self.handle_command(&msg, actions)?;
                }
                Some(RtmpMessageType::Video) => {
                    if let Some(key) = &self.stream_key {
                        if let Ok(frame) = parse_video_tag(msg.header.timestamp, msg.payload.clone()) {
                            actions.push(SessionAction::MediaReceived {
                                key: key.clone(),
                                frame: MediaFrame::Video(frame),
                                raw_flv_tag: msg,
                            });
                        }
                    }
                }
                Some(RtmpMessageType::Audio) => {
                    if let Some(key) = &self.stream_key {
                        if let Ok(frame) = parse_audio_tag(msg.header.timestamp, msg.payload.clone()) {
                            actions.push(SessionAction::MediaReceived {
                                key: key.clone(),
                                frame: MediaFrame::Audio(frame),
                                raw_flv_tag: msg,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn handle_command(
        &mut self,
        msg: &RawRtmpMessage,
        actions: &mut Vec<SessionAction>,
    ) -> Result<(), RtmpError> {
        let cmd = decode_amf0_command(&msg.payload)?;
        match cmd.name.as_str() {
            "connect" => {
                if let Some(obj) = cmd.command_object.as_object() {
                    if let Some(app) = obj.get("app").and_then(|v| v.as_str()) {
                        self.app = app.trim_matches('/').to_string();
                    }
                }
                // Send WindowAckSize, SetPeerBandwidth, SetChunkSize(4096), and _result
                actions.push(SessionAction::SendBytes(self.build_ctrl_u32(5, 2_500_000)));
                actions.push(SessionAction::SendBytes(self.build_set_bandwidth(2_500_000, 2)));
                actions.push(SessionAction::SendBytes(self.build_ctrl_u32(1, 4096)));

                let mut props = BTreeMap::new();
                props.insert("fmsVer".into(), AmfValue::String("FMS/3,5,7,7009".into()));
                props.insert("capabilities".into(), AmfValue::Number(31.0));
                let mut info = BTreeMap::new();
                info.insert("level".into(), AmfValue::String("status".into()));
                info.insert(
                    "code".into(),
                    AmfValue::String("NetConnection.Connect.Success".into()),
                );
                info.insert(
                    "description".into(),
                    AmfValue::String("Connection succeeded.".into()),
                );
                let payload = encode_command(&[
                    AmfValue::String("_result".into()),
                    AmfValue::Number(cmd.transaction_id),
                    AmfValue::Object(props),
                    AmfValue::Object(info),
                ]);
                actions.push(SessionAction::SendBytes(self.encode_amf(3, 0, &payload)));
            }
            "createStream" => {
                let payload = encode_command(&[
                    AmfValue::String("_result".into()),
                    AmfValue::Number(cmd.transaction_id),
                    AmfValue::Null,
                    AmfValue::Number(1.0),
                ]);
                actions.push(SessionAction::SendBytes(self.encode_amf(3, 0, &payload)));
            }
            "publish" => {
                let raw_name = cmd
                    .args
                    .first()
                    .and_then(|v| v.as_str())
                    .unwrap_or("live");
                let stream_name = raw_name.split('?').next().unwrap_or(raw_name).to_string();
                let key = StreamKey::new(self.app.clone(), stream_name);

                // Kick & Replace Session Policy
                if let Some(old_id) = self.registry.register_publisher(&key, self.id) {
                    if old_id != self.id {
                        actions.push(SessionAction::KickPublisher {
                            old_session_id: old_id,
                            key: key.clone(),
                        });
                    }
                }

                self.role = SessionRole::Publisher;
                self.state = SessionState::Publishing;
                self.stream_key = Some(key.clone());

                let status = build_on_status(
                    "status",
                    "NetStream.Publish.Start",
                    "Start publishing (Kick & Replace active)",
                );
                actions.push(SessionAction::SendBytes(self.encode_amf(5, 1, &status)));
                actions.push(SessionAction::PublishStarted {
                    session_id: self.id,
                    key,
                });
            }
            "play" => {
                let raw_name = cmd
                    .args
                    .first()
                    .and_then(|v| v.as_str())
                    .unwrap_or("live");
                let stream_name = raw_name.split('?').next().unwrap_or(raw_name).to_string();
                let key = StreamKey::new(self.app.clone(), stream_name);

                self.role = SessionRole::Subscriber;
                self.state = SessionState::Playing;
                self.stream_key = Some(key.clone());

                let status = build_on_status("status", "NetStream.Play.Start", "Start live");
                actions.push(SessionAction::SendBytes(self.encode_amf(5, 1, &status)));
                actions.push(SessionAction::PlayStarted {
                    session_id: self.id,
                    key,
                });
            }
            "deleteStream" | "closeStream" => {
                if self.role == SessionRole::Publisher {
                    if let Some(key) = &self.stream_key {
                        self.registry.unregister_if_match(key, self.id);
                    }
                }
                self.state = SessionState::Closed;
                actions.push(SessionAction::Closed { session_id: self.id });
            }
            _ => {}
        }
        Ok(())
    }

    fn encode_amf(&self, csid: u32, msid: u32, payload: &[u8]) -> Bytes {
        let hdr = RtmpHeader {
            csid,
            timestamp: 0,
            message_len: payload.len() as u32,
            message_type: RtmpMessageType::Amf0Command as u8,
            message_stream_id: msid,
        };
        self.encoder.encode(&hdr, payload)
    }

    fn build_ctrl_u32(&self, msg_type: u8, val: u32) -> Bytes {
        let mut buf = BytesMut::with_capacity(4);
        buf.put_u32(val);
        let hdr = RtmpHeader {
            csid: 2,
            timestamp: 0,
            message_len: 4,
            message_type: msg_type,
            message_stream_id: 0,
        };
        self.encoder.encode(&hdr, &buf)
    }

    fn build_set_bandwidth(&self, val: u32, limit_type: u8) -> Bytes {
        let mut buf = BytesMut::with_capacity(5);
        buf.put_u32(val);
        buf.put_u8(limit_type);
        let hdr = RtmpHeader {
            csid: 2,
            timestamp: 0,
            message_len: 5,
            message_type: RtmpMessageType::SetPeerBandwidth as u8,
            message_stream_id: 0,
        };
        self.encoder.encode(&hdr, &buf)
    }
}
