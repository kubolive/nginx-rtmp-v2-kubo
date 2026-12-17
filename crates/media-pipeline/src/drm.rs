//! Multi-protocol DRM engine:
//! - Traditional HLS: AES-128-CBC + PKCS#7 (Arut-compatible IV) + HMAC-SHA256 ms-TTL URI
//! - LL-HLS: SAMPLE-AES (`cbcs`) on-the-fly mdat payload encryption
//! - MPEG-DASH: ClearKey `cenc` (AES-128-CTR) with 8-byte IV

use aes::cipher::{
    block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit, StreamCipher,
};
use bytes::Bytes;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
type Aes128Ctr = ctr::Ctr128BE<aes::Aes128>;
type HmacSha256 = Hmac<Sha256>;

/// High-bit flag marking deterministic DVR/Timeshift `key_id`s derived from `master_secret`.
pub const DVR_KEY_ID_FLAG: u64 = 1u64 << 63;

/// Loads the 32-byte CSPRNG `master_secret` from `data_dir/drm_master.key`, or generates and
/// persists a fresh one with `0600` permissions (never user-supplied).
pub fn load_or_create_master_secret(data_dir: &std::path::Path) -> [u8; 32] {
    let path = data_dir.join("drm_master.key");
    if let Ok(bytes) = std::fs::read(&path) {
        if bytes.len() == 32 {
            let mut secret = [0u8; 32];
            secret.copy_from_slice(&bytes);
            return secret;
        }
    }
    let mut secret = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut secret);
    let _ = std::fs::create_dir_all(data_dir);
    if std::fs::write(&path, &secret).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
    secret
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyStorageMode {
    RamOnly,
    DiskFile,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrmConfig {
    /// Traditional HLS AES-128-CBC & LL-HLS SAMPLE-AES toggle
    pub enabled: bool,
    /// MPEG-DASH ClearKey `cenc` (AES-128-CTR) toggle (default false = clear)
    pub clearkey_enabled: bool,
    pub frags_per_key: u32,
    pub storage_mode: KeyStorageMode,
    pub sign_key_uri: bool,
    /// Dynamic key token TTL in milliseconds (default 1500ms)
    pub key_ttl_ms: u64,
    pub bind_client_ip: bool,
    pub max_retained_keys: usize,
    #[serde(default = "default_hmac_secret")]
    pub hmac_secret: Vec<u8>,
    #[serde(skip, default = "default_master_secret")]
    pub master_secret: [u8; 32],
    #[serde(skip)]
    pub key_dir: Option<PathBuf>,
}

fn default_master_secret() -> [u8; 32] {
    let mut secret = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut secret);
    secret
}

fn default_hmac_secret() -> Vec<u8> {
    let mut secret = vec![0u8; 32];
    rand::thread_rng().fill_bytes(&mut secret);
    secret
}

impl Default for DrmConfig {
    fn default() -> Self {
        let mut secret = vec![0u8; 32];
        rand::thread_rng().fill_bytes(&mut secret);
        Self {
            enabled: false,
            clearkey_enabled: false,
            frags_per_key: 5,
            storage_mode: KeyStorageMode::RamOnly,
            sign_key_uri: true,
            key_ttl_ms: 1500,
            bind_client_ip: false,
            max_retained_keys: 32,
            hmac_secret: secret,
            master_secret: default_master_secret(),
            key_dir: None,
        }
    }
}

pub struct DrmManager {
    pub app: String,
    pub stream: String,
    pub config: DrmConfig,
    current_key_id: Option<u64>,
    key_frags_remaining: u32,
    force_rotate: bool,
    keys: HashMap<u64, [u8; 16]>,
    key_order: VecDeque<u64>,
    /// Active ClearKey KID & Key for DASH `cenc` + retained history for rotation
    pub dash_kid: [u8; 16],
    pub dash_key: [u8; 16],
    dash_keys: HashMap<[u8; 16], [u8; 16]>,
    dash_key_order: VecDeque<[u8; 16]>,
    dash_frags_remaining: u32,
    force_dash_rotate: bool,
}

impl DrmManager {
    pub fn new(app: impl Into<String>, stream: impl Into<String>, config: DrmConfig) -> Self {
        let (dash_kid, dash_key) = Self::gen_dash_pair();
        let mut dash_keys = HashMap::new();
        dash_keys.insert(dash_kid, dash_key);
        let mut dash_key_order = VecDeque::new();
        dash_key_order.push_back(dash_kid);

        Self {
            app: app.into(),
            stream: stream.into(),
            config,
            current_key_id: None,
            key_frags_remaining: 0,
            force_rotate: false,
            keys: HashMap::new(),
            key_order: VecDeque::new(),
            dash_kid,
            dash_key,
            dash_keys,
            dash_key_order,
            dash_frags_remaining: 0,
            force_dash_rotate: false,
        }
    }

    fn gen_dash_pair() -> ([u8; 16], [u8; 16]) {
        let mut dash_kid = [0u8; 16];
        let mut dash_key = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut dash_kid);
        rand::thread_rng().fill_bytes(&mut dash_key);
        dash_kid[6] = (dash_kid[6] & 0x0f) | 0x40;
        dash_kid[8] = (dash_kid[8] & 0x3f) | 0x80;
        (dash_kid, dash_key)
    }

    pub fn rotate_key_now(&mut self) {
        self.force_rotate = true;
        self.force_dash_rotate = true;
    }

    pub fn prepare_dash_segment_key(&mut self) -> [u8; 16] {
        if !self.config.clearkey_enabled {
            return self.dash_kid;
        }
        if self.force_dash_rotate || self.dash_frags_remaining == 0 {
            let (kid, key) = Self::gen_dash_pair();
            self.dash_kid = kid;
            self.dash_key = key;
            self.dash_keys.insert(kid, key);
            self.dash_key_order.push_back(kid);
            let max_ret = self.config.max_retained_keys.max(8);
            while self.dash_key_order.len() > max_ret {
                if let Some(old) = self.dash_key_order.pop_front() {
                    self.dash_keys.remove(&old);
                }
            }
            self.dash_frags_remaining = self.config.frags_per_key.max(1);
            self.force_dash_rotate = false;
        }
        self.dash_frags_remaining = self.dash_frags_remaining.saturating_sub(1);
        self.dash_kid
    }

    pub fn get_dash_key(&self, kid: &[u8; 16]) -> Option<[u8; 16]> {
        self.dash_keys.get(kid).copied()
    }

    pub fn all_active_dash_keys(&self) -> Vec<([u8; 16], [u8; 16])> {
        self.dash_key_order
            .iter()
            .filter_map(|kid| self.dash_keys.get(kid).map(|k| (*kid, *k)))
            .collect()
    }

    pub fn current_key_id(&self) -> Option<u64> {
        self.current_key_id
    }

    pub fn prepare_segment_key(&mut self, segment_msn: u64) -> Option<u64> {
        if !self.config.enabled {
            return None;
        }

        if self.force_rotate || self.current_key_id.is_none() || self.key_frags_remaining == 0 {
            let mut key = [0u8; 16];
            rand::thread_rng().fill_bytes(&mut key);

            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(segment_msn);
            let key_id = match self.current_key_id {
                Some(prev) if now_ms <= prev => prev + 1,
                _ => now_ms,
            };
            let per_key = self.config.frags_per_key.max(1);
            self.key_frags_remaining = per_key.saturating_sub(1);
            self.current_key_id = Some(key_id);
            self.force_rotate = false;

            self.keys.insert(key_id, key);
            self.key_order.push_back(key_id);

            if self.config.storage_mode == KeyStorageMode::DiskFile {
                if let Some(dir) = &self.config.key_dir {
                    let target_dir = dir.join("keys").join(&self.app).join(&self.stream);
                    let _ = std::fs::create_dir_all(&target_dir);
                    let _ = std::fs::write(target_dir.join(format!("{key_id}.key")), key);
                }
            }

            while self.key_order.len() > self.config.max_retained_keys {
                if let Some(old_id) = self.key_order.pop_front() {
                    self.keys.remove(&old_id);
                    if self.config.storage_mode == KeyStorageMode::DiskFile {
                        if let Some(dir) = &self.config.key_dir {
                            let path = dir
                                .join("keys")
                                .join(&self.app)
                                .join(&self.stream)
                                .join(format!("{old_id}.key"));
                            let _ = std::fs::remove_file(path);
                        }
                    }
                }
            }

            Some(key_id)
        } else {
            self.key_frags_remaining = self.key_frags_remaining.saturating_sub(1);
            self.current_key_id
        }
    }

    /// Arut-compatible 16-byte IV: 8 zero bytes + 8-byte big-endian `key_id`.
    #[inline]
    pub fn build_iv(key_id: u64) -> [u8; 16] {
        let mut iv = [0u8; 16];
        iv[8..16].copy_from_slice(&key_id.to_be_bytes());
        iv
    }

    /// Computes the deterministic DVR/Timeshift `key_id` for a segment's `start_epoch_ms`.
    #[inline]
    pub fn dvr_key_slot_for_epoch(&self, start_epoch_ms: u64) -> u64 {
        let rotation_sec = (self.config.frags_per_key.max(1) as u64) * 4;
        DVR_KEY_ID_FLAG | ((start_epoch_ms / 1000) / rotation_sec)
    }

    /// Deterministically derives the 16-byte AES-128 key for a DVR `key_id` using `master_secret`.
    pub fn derive_dvr_key(&self, key_id: u64) -> [u8; 16] {
        let slot = key_id & !DVR_KEY_ID_FLAG;
        let mut mac = HmacSha256::new_from_slice(&self.config.master_secret)
            .expect("HMAC accepts any key length");
        let msg = format!("dvr-key:{}:{}:{}", self.app, self.stream, slot);
        mac.update(msg.as_bytes());
        let digest = mac.finalize().into_bytes();
        let mut out = [0u8; 16];
        out.copy_from_slice(&digest[..16]);
        out
    }

    pub fn encrypt_segment(&self, key_id: u64, plaintext: &[u8]) -> Result<Bytes, &'static str> {
        let key = self.get_key(key_id).ok_or("missing AES-128 key")?;
        let iv = Self::build_iv(key_id);
        let cipher = Aes128CbcEnc::new((&key).into(), &iv.into());
        Ok(Bytes::from(cipher.encrypt_padded_vec_mut::<Pkcs7>(plaintext)))
    }

    pub fn decrypt_segment(
        key: &[u8; 16],
        key_id: u64,
        ciphertext: &[u8],
    ) -> Result<Vec<u8>, &'static str> {
        let iv = Self::build_iv(key_id);
        let cipher = Aes128CbcDec::new(key.into(), &iv.into());
        cipher
            .decrypt_padded_vec_mut::<Pkcs7>(ciphertext)
            .map_err(|_| "AES-128-CBC decrypt/padding error")
    }

    /// `cbcs` pattern encryption (1 crypt : 9 skip 16-byte blocks) with AES-128-CBC.
    pub fn encrypt_cbcs_pattern(
        &self,
        key_id: u64,
        data: &mut [u8],
        crypt_blocks: usize,
        skip_blocks: usize,
    ) -> Result<(), &'static str> {
        let key = self.keys.get(&key_id).ok_or("missing AES-128 key")?;
        let iv = Self::build_iv(key_id);
        let mut cipher = Aes128CbcEnc::new(key.into(), &iv.into());
        let total_blocks = data.len() / 16;
        let stride = (crypt_blocks + skip_blocks).max(1);
        for b in 0..total_blocks {
            if crypt_blocks == 0 || (b % stride) < crypt_blocks {
                let off = b * 16;
                let blk = aes::cipher::generic_array::GenericArray::from_mut_slice(&mut data[off..off + 16]);
                cipher.encrypt_block_mut(blk);
            }
        }
        Ok(())
    }

    /// AES-128-CTR (`cenc`) encryption/decryption for MPEG-DASH ClearKey.
    pub fn apply_cenc_ctr(key: &[u8; 16], iv8: u64, data: &[u8]) -> Vec<u8> {
        let mut iv16 = [0u8; 16];
        iv16[0..8].copy_from_slice(&iv8.to_be_bytes());
        let mut out = data.to_vec();
        let mut cipher = Aes128Ctr::new(key.into(), &iv16.into());
        cipher.apply_keystream(&mut out);
        out
    }

    pub fn get_key(&self, key_id: u64) -> Option<[u8; 16]> {
        if (key_id & DVR_KEY_ID_FLAG) != 0 {
            return Some(self.derive_dvr_key(key_id));
        }
        if let Some(k) = self.keys.get(&key_id) {
            return Some(*k);
        }
        if self.config.storage_mode == KeyStorageMode::DiskFile {
            if let Some(dir) = &self.config.key_dir {
                let path = dir
                    .join("keys")
                    .join(&self.app)
                    .join(&self.stream)
                    .join(format!("{key_id}.key"));
                if let Ok(bytes) = std::fs::read(path) {
                    if bytes.len() == 16 {
                        let mut k = [0u8; 16];
                        k.copy_from_slice(&bytes);
                        return Some(k);
                    }
                }
            }
        }
        None
    }

    /// Generates key URI with millisecond-precision `exp` (`now_ms + key_ttl_ms`).
    pub fn build_key_uri_ms(&self, key_id: u64, now_ms: u64, client_ip: &str) -> String {
        let base = format!("/keys/{}/{}/{}.key", self.app, self.stream, key_id);
        if !self.config.sign_key_uri {
            return base;
        }
        let exp_ms = now_ms + self.config.key_ttl_ms;
        let ip_bind = if self.config.bind_client_ip { client_ip } else { "" };
        let token = self.compute_token(key_id, exp_ms, ip_bind);
        format!("{base}?token={token}&exp={exp_ms}")
    }

    pub fn verify_key_request_ms(
        &self,
        key_id: u64,
        token: Option<&str>,
        exp_ms: Option<u64>,
        now_ms: u64,
        client_ip: &str,
    ) -> bool {
        if !self.config.sign_key_uri {
            return true;
        }
        let (Some(tok), Some(exp)) = (token, exp_ms) else {
            return false;
        };
        if now_ms > exp {
            return false;
        }
        let ip_bind = if self.config.bind_client_ip { client_ip } else { "" };
        let expected = self.compute_token(key_id, exp, ip_bind);
        constant_time_eq(tok.as_bytes(), expected.as_bytes())
    }

    fn compute_token(&self, key_id: u64, exp_ms: u64, client_ip: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.config.hmac_secret)
            .expect("HMAC accepts any key length");
        let msg = format!("{}:{}:{}:{}:{}", self.app, self.stream, key_id, exp_ms, client_ip);
        mac.update(msg.as_bytes());
        let bytes = mac.finalize().into_bytes();
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            out.push_str(&format!("{b:02x}"));
        }
        out
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
