use serde::{Deserialize, Serialize};

/// Lightweight contact-card style caller identity (no per-agent secrets or key ceremonies).
/// Used to prevent multiple assistants from fighting over mouse/keyboard and to isolate operation records.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CallerCard {
    /// Host or assistant family (e.g. "antigravity", "codex", "claude-code", "winter", "cli").
    pub host: String,
    /// Stable conversation or bridge instance identifier (never relies on host PID alone).
    pub client_id: String,
    /// Optional human-readable label for status display and small companion window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Whether `client_id` was stably bound by the host/caller across bridge restarts.
    #[serde(default)]
    pub stable_binding: bool,
}

impl CallerCard {
    pub fn new(
        host: impl Into<String>,
        client_id: impl Into<String>,
        display_name: Option<String>,
        stable_binding: bool,
    ) -> Self {
        Self {
            host: host.into(),
            client_id: client_id.into(),
            display_name,
            stable_binding,
        }
    }

    /// Canonical ownership key combining host and client_id.
    pub fn identity_key(&self) -> String {
        format!("{}:{}", self.host.trim(), self.client_id.trim())
    }

    /// Human-friendly label shown in public `busy` summaries.
    pub fn public_label(&self) -> String {
        if let Some(name) = self.display_name.as_deref() {
            if !name.trim().is_empty() {
                return name.trim().to_string();
            }
        }
        self.host.clone()
    }
}

/// Publicly visible ownership summary returned to other callers when desktop is busy.
/// Intentionally excludes window titles, screenshots, or operation text from the active caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicOwnerSummary {
    pub host: String,
    pub label: String,
    /// "idle" | "active" | "paused" | "user_takeover" | "stale_owner"
    pub state: String,
    pub control_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_utc: Option<String>,
}

/// Authorization scope attached to a task/session.
/// Default for direct local personal use is full-desktop blacklist mode (no whitelist friction).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum AuthorizationScope {
    /// Default local personal mode: everything allowed except minimal hard-forbidden safety boundaries.
    /// When the user already authorized the action in chat or Winter, no second confirmation popup is raised.
    FullDesktopBlacklist {
        #[serde(default)]
        owner_preauthorized: bool,
    },
    /// Read-only observation only (e.g. authorized read-only chat viewing).
    ReadOnly,
    /// Narrowed scope explicitly supplied by a host/caller (can only restrict, never widen hard bans).
    Restricted {
        #[serde(default)]
        allow_write: bool,
        #[serde(default)]
        owner_preauthorized: bool,
    },
}

impl Default for AuthorizationScope {
    fn default() -> Self {
        Self::FullDesktopBlacklist {
            owner_preauthorized: true,
        }
    }
}
