use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

fn default_reconnect_ms() -> u64 {
    3000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayPullRule {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub app: String,
    pub stream: String,
    pub source_url: String,
    #[serde(default = "default_reconnect_ms")]
    pub reconnect_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayPushRule {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub app: String,
    /// Exact stream name or `"*"` to push all streams in `app`.
    pub stream: String,
    pub target_url: String,
    #[serde(default = "default_reconnect_ms")]
    pub reconnect_ms: u64,
}

impl RelayPushRule {
    pub fn matches(&self, app: &str, stream: &str) -> bool {
        self.enabled
            && (self.app == "*" || self.app == app)
            && (self.stream == "*" || self.stream == stream)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RelayConfig {
    #[serde(default)]
    pub pulls: Vec<RelayPullRule>,
    #[serde(default)]
    pub pushes: Vec<RelayPushRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayStatusEntry {
    pub id: String,
    pub kind: String,
    pub app: String,
    pub stream: String,
    pub url: String,
    pub state: String,
    pub last_error: Option<String>,
    pub bytes_transferred: u64,
}
