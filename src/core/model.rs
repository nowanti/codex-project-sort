use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const APP_NAME: &str = "Codex 项目排序";
pub const BUNDLE_ID: &str = "me.nowanti.codex-project-sort";
pub const CHATGPT_APP_PATH: &str = "/Applications/ChatGPT.app";
pub const CHATGPT_BUNDLE_ID: &str = "com.openai.codex";

pub fn default_codex_home() -> PathBuf {
    if let Some(custom) = std::env::var_os("CODEX_HOME") {
        let path = PathBuf::from(custom);
        if !path.as_os_str().is_empty() {
            return path;
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".codex");
    }
    PathBuf::from(".codex")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortMode {
    Prompt,
    Response,
}

impl SortMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SortMode::Prompt => "prompt",
            SortMode::Response => "response",
        }
    }

    pub fn from_pref(raw: Option<&str>) -> Self {
        match raw {
            Some("prompt") => SortMode::Prompt,
            _ => SortMode::Response,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionStatus {
    Running,
    Unread,
    Idle,
}

impl SessionStatus {
    pub fn label(self) -> &'static str {
        match self {
            SessionStatus::Running => "正在回复中",
            SessionStatus::Unread => "已回复未读",
            SessionStatus::Idle => "空闲",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectInfo {
    pub id: String,
    pub name: String,
    pub roots: Vec<String>,
    pub host: String,
    pub machine: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteHost {
    pub host_id: String,
    pub display_name: String,
    pub alias: Option<String>,
    pub hostname: Option<String>,
    pub ssh_port: Option<u16>,
}

impl RemoteHost {
    pub fn destination(&self) -> Option<&str> {
        self.alias
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| self.hostname.as_deref().filter(|s| !s.is_empty()))
    }

    pub fn label(&self) -> &str {
        if !self.display_name.is_empty() {
            &self.display_name
        } else {
            self.destination().unwrap_or(&self.host_id)
        }
    }

    pub fn conn_signature(&self) -> (Option<String>, Option<String>, Option<u16>) {
        (self.alias.clone(), self.hostname.clone(), self.ssh_port)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadSample {
    pub id: String,
    pub cwd: String,
    pub prompt_ms: i64,
    pub reply_ms: i64,
    pub title: String,
    pub db_project_id: Option<String>,
    pub source: String,
    pub turn_status: Option<String>,
    pub turn_started_sec: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentSession {
    pub id: String,
    pub host: String,
    pub machine: String,
    pub project: String,
    pub title: String,
    pub status: SessionStatus,
    pub prompt_at: i64,
    pub reply_at: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusyState {
    pub local: bool,
    pub remote: bool,
}

impl BusyState {
    pub fn any(self) -> bool {
        self.local || self.remote
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatcherSnapshot {
    pub prompt: Vec<String>,
    pub response: Vec<String>,
    pub missing: usize,
    pub busy: BusyState,
    pub recent_prompt: Vec<RecentSession>,
    pub recent_response: Vec<RecentSession>,
}

impl WatcherSnapshot {
    pub fn project_ids(&self, mode: SortMode) -> &[String] {
        match mode {
            SortMode::Prompt => &self.prompt,
            SortMode::Response => &self.response,
        }
    }

    pub fn sessions(&self, mode: SortMode) -> &[RecentSession] {
        match mode {
            SortMode::Prompt => &self.recent_prompt,
            SortMode::Response => &self.recent_response,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeStatus {
    Waiting,
    Sorted,
    Verified,
    Manual,
    Unsupported,
    Mismatch,
}

impl BridgeStatus {
    pub fn rank(self) -> u8 {
        match self {
            BridgeStatus::Verified => 5,
            BridgeStatus::Sorted => 4,
            BridgeStatus::Manual => 3,
            BridgeStatus::Mismatch => 2,
            BridgeStatus::Unsupported => 1,
            BridgeStatus::Waiting => 0,
        }
    }
}

pub fn stamp_ms(value: i64) -> i64 {
    if value > 0 && value < 100_000_000_000 {
        value.saturating_mul(1000)
    } else {
        value.max(0)
    }
}

pub fn clean_title(name: Option<&str>, title: Option<&str>) -> String {
    let raw = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(title)
        .unwrap_or("");
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(120).collect()
}

pub fn normalize_path(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let is_abs = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if let Some(&last) = parts.last() {
                    if last != ".." {
                        parts.pop();
                    } else if !is_abs {
                        parts.push("..");
                    }
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if is_abs {
        if parts.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}
