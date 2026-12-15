//! Admin accounts stored as plain JSON in `<data_dir>/auth.json`, plus in-memory login sessions.
//!
//! File format (edit it by hand to add users; changes apply immediately, no restart needed):
//! ```json
//! { "users": [ { "username": "admin", "password": "secret" } ] }
//! ```

use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const SESSION_TTL_SEC: u64 = 7 * 24 * 3600;

fn now_sec() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserEntry {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuthFile {
    #[serde(default)]
    pub users: Vec<UserEntry>,
}

pub struct AuthStore {
    auth_file: PathBuf,
    sessions: Mutex<HashMap<String, u64>>,
}

impl AuthStore {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            auth_file: data_dir.join("auth.json"),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Re-reads auth.json on every call so manual edits take effect immediately.
    fn load(&self) -> AuthFile {
        std::fs::read_to_string(&self.auth_file)
            .ok()
            .and_then(|s| serde_json::from_str::<AuthFile>(&s).ok())
            .unwrap_or_default()
    }

    pub fn is_initialized(&self) -> bool {
        !self.load().users.is_empty()
    }

    /// First-run setup: writes the first user into auth.json.
    pub fn setup_admin(&self, username: &str, password: &str) -> Result<(), &'static str> {
        let user = username.trim();
        if user.is_empty() || password.len() < 4 {
            return Err("username cannot be empty and password must be >= 4 chars");
        }
        if self.is_initialized() {
            return Err("already initialized");
        }
        let file = AuthFile {
            users: vec![UserEntry { username: user.to_string(), password: password.to_string() }],
        };
        if let Some(parent) = self.auth_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let json = serde_json::to_string_pretty(&file).map_err(|_| "serialize failed")?;
        std::fs::write(&self.auth_file, json).map_err(|_| "failed to write auth.json")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.auth_file, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    /// Changes username/password of an existing user after verifying the current password.
    pub fn change_credentials(
        &self,
        cur_user: &str,
        cur_pass: &str,
        new_user: &str,
        new_pass: &str,
    ) -> Result<(), &'static str> {
        let new_user = new_user.trim();
        if new_user.is_empty() || new_pass.len() < 4 {
            return Err("username cannot be empty and password must be >= 4 chars");
        }
        let mut file = self.load();
        if file.users.iter().any(|u| u.username == new_user && u.username != cur_user) {
            return Err("username already exists");
        }
        let entry = file
            .users
            .iter_mut()
            .find(|u| u.username == cur_user && constant_time_eq(u.password.as_bytes(), cur_pass.as_bytes()))
            .ok_or("current username or password is incorrect")?;
        entry.username = new_user.to_string();
        entry.password = new_pass.to_string();
        let json = serde_json::to_string_pretty(&file).map_err(|_| "serialize failed")?;
        std::fs::write(&self.auth_file, json).map_err(|_| "failed to write auth.json")?;
        Ok(())
    }

    pub fn verify_credentials(&self, user: &str, pass: &str) -> bool {
        self.load()
            .users
            .iter()
            .any(|u| constant_time_eq(u.username.as_bytes(), user.as_bytes())
                && constant_time_eq(u.password.as_bytes(), pass.as_bytes()))
    }

    /// Creates a random session token valid for 7 days.
    pub fn create_session(&self) -> String {
        let mut raw = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut raw);
        let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        if let Ok(mut s) = self.sessions.lock() {
            let now = now_sec();
            s.retain(|_, exp| *exp > now);
            s.insert(token.clone(), now + SESSION_TTL_SEC);
        }
        token
    }

    pub fn verify_session(&self, token: &str) -> bool {
        self.sessions
            .lock()
            .map(|s| s.get(token).map(|exp| *exp > now_sec()).unwrap_or(false))
            .unwrap_or(false)
    }

    pub fn destroy_session(&self, token: &str) {
        if let Ok(mut s) = self.sessions.lock() {
            s.remove(token);
        }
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
