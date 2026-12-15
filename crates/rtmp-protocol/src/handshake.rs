use crate::RtmpError;
use bytes::{BufMut, Bytes, BytesMut};
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

const RTMP_VERSION: u8 = 3;
const HANDSHAKE_PACKET_SIZE: usize = 1536;
const DIGEST_SIZE: usize = 32;

/// Genuine Adobe Flash Media Server 001 (partial key = 36 bytes, full = 68 bytes)
static SERVER_KEY: &[u8] = &[
    b'G', b'e', b'n', b'u', b'i', b'n', b'e', b' ', b'A', b'd', b'o', b'b', b'e', b' ', b'F',
    b'l', b'a', b's', b'h', b' ', b'M', b'e', b'd', b'i', b'a', b' ', b'S', b'e', b'r', b'v',
    b'e', b'r', b' ', b'0', b'0', b'1', 0xF0, 0xEE, 0xC2, 0x4A, 0x80, 0x68, 0xBE, 0xE8, 0x2E,
    0x00, 0xD0, 0xD1, 0x02, 0x9E, 0x7E, 0x57, 0x6E, 0xEC, 0x5D, 0x2D, 0x29, 0x80, 0x6F, 0xAB,
    0x93, 0xB8, 0xE6, 0x36, 0xCF, 0xEB, 0x31, 0xAE,
];

/// Genuine Adobe Flash Player 001 (partial key = 30 bytes, full = 62 bytes)
static CLIENT_KEY: &[u8] = &[
    b'G', b'e', b'n', b'u', b'i', b'n', b'e', b' ', b'A', b'd', b'o', b'b', b'e', b' ', b'F',
    b'l', b'a', b's', b'h', b' ', b'P', b'l', b'a', b'y', b'e', b'r', b' ', b'0', b'0', b'1',
    0xF0, 0xEE, 0xC2, 0x4A, 0x80, 0x68, 0xBE, 0xE8, 0x2E, 0x00, 0xD0, 0xD1, 0x02, 0x9E, 0x7E,
    0x57, 0x6E, 0xEC, 0x5D, 0x2D, 0x29, 0x80, 0x6F, 0xAB, 0x93, 0xB8, 0xE6, 0x36, 0xCF, 0xEB,
    0x31, 0xAE,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeRole {
    Server,
    Client,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeState {
    Uninitialized,
    WaitC0C1,
    WaitC2,
    WaitS0S1,
    WaitS2,
    Done,
}

pub struct RtmpHandshake {
    role: HandshakeRole,
    state: HandshakeState,
    in_buf: BytesMut,
    peer_digest: Option<[u8; DIGEST_SIZE]>,
    s1_bytes: Option<Vec<u8>>,
    c1_bytes: Option<Vec<u8>>,
}

impl RtmpHandshake {
    pub fn new(role: HandshakeRole) -> Self {
        let state = match role {
            HandshakeRole::Server => HandshakeState::WaitC0C1,
            HandshakeRole::Client => HandshakeState::Uninitialized,
        };
        Self {
            role,
            state,
            in_buf: BytesMut::with_capacity(4096),
            peer_digest: None,
            s1_bytes: None,
            c1_bytes: None,
        }
    }

    pub fn state(&self) -> HandshakeState {
        self.state
    }

    pub fn is_done(&self) -> bool {
        self.state == HandshakeState::Done
    }

    /// Returns any leftover bytes after handshake completion (already part of first chunk).
    pub fn take_remaining(&mut self) -> Bytes {
        self.in_buf.split().freeze()
    }

    /// Client-side: generate C0 + C1.
    pub fn generate_c0_c1(&mut self) -> Result<Bytes, RtmpError> {
        if self.role != HandshakeRole::Client {
            return Err(RtmpError::InvalidState("not a client handshake"));
        }
        let mut pkt = vec![0u8; 1 + HANDSHAKE_PACKET_SIZE];
        pkt[0] = RTMP_VERSION;
        let c1 = &mut pkt[1..];
        rand::thread_rng().fill_bytes(c1);
        // Set timestamp = 0, version = 0x0C 0x00 0x0D 0x0E
        c1[0..4].copy_from_slice(&[0, 0, 0, 0]);
        c1[4..8].copy_from_slice(&[0x0C, 0x00, 0x0D, 0x0E]);

        let digest_pos = find_digest_offset(c1, 8, 728);
        let digest = compute_hmac_skip(&CLIENT_KEY[..30], c1, digest_pos)?;
        c1[digest_pos..digest_pos + DIGEST_SIZE].copy_from_slice(&digest);

        self.c1_bytes = Some(c1.to_vec());
        self.state = HandshakeState::WaitS0S1;
        Ok(Bytes::from(pkt))
    }

    /// Feed incoming socket bytes; returns optional outbound bytes to send.
    pub fn feed(&mut self, data: &[u8]) -> Result<Option<Bytes>, RtmpError> {
        self.in_buf.extend_from_slice(data);

        match self.state {
            HandshakeState::WaitC0C1 => {
                if self.in_buf.len() < 1 + HANDSHAKE_PACKET_SIZE {
                    return Ok(None);
                }
                let ver = self.in_buf[0];
                if ver != RTMP_VERSION {
                    return Err(RtmpError::InvalidVersion(ver));
                }
                let c0c1 = self.in_buf.split_to(1 + HANDSHAKE_PACKET_SIZE);
                let c1 = &c0c1[1..];

                // Check if client uses digest handshake (version bytes != 0)
                let is_complex = c1[4..8] != [0, 0, 0, 0];
                let peer_digest = if is_complex {
                    verify_challenge_digest(c1, &CLIENT_KEY[..30])
                } else {
                    None
                };
                self.peer_digest = peer_digest;

                // Build S0 + S1 + S2
                let mut out = BytesMut::with_capacity(1 + HANDSHAKE_PACKET_SIZE * 2);
                out.put_u8(RTMP_VERSION);

                let mut s1 = vec![0u8; HANDSHAKE_PACKET_SIZE];
                rand::thread_rng().fill_bytes(&mut s1);
                s1[0..4].copy_from_slice(&[0, 0, 0, 0]);

                if let Some(c1_digest) = peer_digest {
                    // Complex S1
                    s1[4..8].copy_from_slice(&[0x0D, 0x0E, 0x0A, 0x0D]);
                    let s1_digest_pos = find_digest_offset(&s1, 8, 728);
                    let s1_digest = compute_hmac_skip(&SERVER_KEY[..36], &s1, s1_digest_pos)?;
                    s1[s1_digest_pos..s1_digest_pos + DIGEST_SIZE].copy_from_slice(&s1_digest);

                    // Complex S2: random + trailing HMAC-SHA256 using HMAC(c1_digest, SERVER_KEY)
                    let mut s2 = vec![0u8; HANDSHAKE_PACKET_SIZE];
                    rand::thread_rng().fill_bytes(&mut s2);
                    let resp_key = compute_hmac_full(SERVER_KEY, &c1_digest)?;
                    let s2_digest = compute_hmac_full(&resp_key, &s2[..HANDSHAKE_PACKET_SIZE - DIGEST_SIZE])?;
                    s2[HANDSHAKE_PACKET_SIZE - DIGEST_SIZE..].copy_from_slice(&s2_digest);

                    out.extend_from_slice(&s1);
                    out.extend_from_slice(&s2);
                } else {
                    // Simple S1 + S2 (echo C1 as S2)
                    s1[4..8].copy_from_slice(&[0, 0, 0, 0]);
                    out.extend_from_slice(&s1);
                    out.extend_from_slice(c1);
                }

                self.s1_bytes = Some(s1);
                self.state = HandshakeState::WaitC2;
                Ok(Some(out.freeze()))
            }
            HandshakeState::WaitC2 => {
                if self.in_buf.len() < HANDSHAKE_PACKET_SIZE {
                    return Ok(None);
                }
                let _c2 = self.in_buf.split_to(HANDSHAKE_PACKET_SIZE);
                // C2 accepted; transition to Done.
                self.state = HandshakeState::Done;
                Ok(None)
            }
            HandshakeState::WaitS0S1 => {
                if self.in_buf.len() < 1 + HANDSHAKE_PACKET_SIZE {
                    return Ok(None);
                }
                let ver = self.in_buf[0];
                if ver != RTMP_VERSION {
                    return Err(RtmpError::InvalidVersion(ver));
                }
                let s0s1 = self.in_buf.split_to(1 + HANDSHAKE_PACKET_SIZE);
                let s1 = &s0s1[1..];
                let mut c2 = s1.to_vec();

                if let Some(s1_digest) = verify_challenge_digest(s1, &SERVER_KEY[..36]) {
                    rand::thread_rng().fill_bytes(&mut c2);
                    let resp_key = compute_hmac_full(CLIENT_KEY, &s1_digest)?;
                    let c2_digest =
                        compute_hmac_full(&resp_key, &c2[..HANDSHAKE_PACKET_SIZE - DIGEST_SIZE])?;
                    c2[HANDSHAKE_PACKET_SIZE - DIGEST_SIZE..].copy_from_slice(&c2_digest);
                }

                if self.in_buf.len() >= HANDSHAKE_PACKET_SIZE {
                    let _s2 = self.in_buf.split_to(HANDSHAKE_PACKET_SIZE);
                    self.state = HandshakeState::Done;
                } else {
                    self.state = HandshakeState::WaitS2;
                }
                Ok(Some(Bytes::from(c2)))
            }
            HandshakeState::WaitS2 => {
                if self.in_buf.len() < HANDSHAKE_PACKET_SIZE {
                    return Ok(None);
                }
                let _s2 = self.in_buf.split_to(HANDSHAKE_PACKET_SIZE);
                self.state = HandshakeState::Done;
                Ok(None)
            }
            HandshakeState::Uninitialized | HandshakeState::Done => Ok(None),
        }
    }
}

fn find_digest_offset(pkt: &[u8], base: usize, max_offset: usize) -> usize {
    let sum: usize = pkt[base..base + 4].iter().map(|&b| b as usize).sum();
    (sum % (max_offset - DIGEST_SIZE - 4)) + base + 4
}

fn verify_challenge_digest(pkt: &[u8], key: &[u8]) -> Option<[u8; DIGEST_SIZE]> {
    // Try schema 0 (offset at bytes 8..12) and schema 1 (offset at bytes 772..776)
    for &(base, max_off) in &[(8usize, 728usize), (772usize, 1536usize)] {
        if pkt.len() < max_off {
            continue;
        }
        let pos = find_digest_offset(pkt, base, max_off);
        if pos + DIGEST_SIZE <= pkt.len() {
            if let Ok(expected) = compute_hmac_skip(key, pkt, pos) {
                if expected == pkt[pos..pos + DIGEST_SIZE] {
                    return Some(expected);
                }
            }
        }
    }
    None
}

fn compute_hmac_skip(
    key: &[u8],
    data: &[u8],
    skip_pos: usize,
) -> Result<[u8; DIGEST_SIZE], RtmpError> {
    let mut mac =
        HmacSha256::new_from_slice(key).map_err(|_| RtmpError::HandshakeFailed("hmac key"))?;
    mac.update(&data[..skip_pos]);
    mac.update(&data[skip_pos + DIGEST_SIZE..]);
    let res = mac.finalize().into_bytes();
    let mut out = [0u8; DIGEST_SIZE];
    out.copy_from_slice(&res);
    Ok(out)
}

fn compute_hmac_full(key: &[u8], data: &[u8]) -> Result<[u8; DIGEST_SIZE], RtmpError> {
    let mut mac =
        HmacSha256::new_from_slice(key).map_err(|_| RtmpError::HandshakeFailed("hmac key"))?;
    mac.update(data);
    let res = mac.finalize().into_bytes();
    let mut out = [0u8; DIGEST_SIZE];
    out.copy_from_slice(&res);
    Ok(out)
}
