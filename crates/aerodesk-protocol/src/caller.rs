use serde::{Deserialize, Serialize};

/// Maximum number of Unicode scalar values retained for a per-session display caller label.
pub const MAX_SESSION_CALLER_LABEL_CHARS: usize = 28;

/// Per-session execution mode selected when starting a new desktop control session.
/// - `Normal` (default): stops before unauthorized irreversible critical steps for confirmation.
/// - `Turbo`: skips ordinary critical-action confirmation ONLY under default unrestricted blacklist
///   mode (no explicit host `--scope-file`/`--read-only`), while keeping ALL hard-forbidden safety
///   boundaries, human takeover priority, and remote-control priority intact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    #[default]
    Normal,
    Turbo,
}

impl SessionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionMode::Normal => "normal",
            SessionMode::Turbo => "turbo",
        }
    }
}

/// Sanitizes an optional model-provided conversation/task label for confirmation & status UI ONLY.
/// Strips ASCII/Unicode control characters, zero-width marks, and bidirectional overrides, collapses
/// whitespace, trims, and truncates to `MAX_SESSION_CALLER_LABEL_CHARS`.
/// NEVER used for caller authentication, ownership keys, connection binding, or authorization scope.
pub fn sanitize_caller_label(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let mut out = String::new();
    let mut prev_space = true;
    let mut count = 0usize;
    for ch in raw.chars() {
        if matches!(
            ch,
            '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{200b}'..='\u{200f}'
                | '\u{feff}'
        ) {
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space && count < MAX_SESSION_CALLER_LABEL_CHARS {
                out.push(' ');
                count += 1;
                prev_space = true;
            }
            continue;
        }
        if count >= MAX_SESSION_CALLER_LABEL_CHARS {
            break;
        }
        out.push(ch);
        count += 1;
        prev_space = false;
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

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
    /// Structured reason when `state == "paused"` (e.g. `"unknown_in_flight"`, `"owner_pause"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
    pub control_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_utc: Option<String>,
}

/// Categories of irreversible or outward-facing critical actions that require confirmation
/// ONLY when not already covered by the task's authorized scope/grants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CriticalActionKind {
    SendMessage,
    PermanentDelete,
    ExternalUpload,
    IrreversibleSubmit,
}

/// Lightweight task-level pre-authorization entry (no per-agent secrets or key ceremonies).
/// When the user already authorized a critical action in chat or Winter (e.g., sending messages
/// to a named recipient), repeated matching executions proceed with ZERO extra popups.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AuthorizedCriticalGrant {
    pub action_kind: CriticalActionKind,
    /// Optional recipient/target name (case-insensitive trimmed match). `None` allows any target for this kind in the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient_or_target: Option<String>,
    /// Optional application basename/label restriction (case-insensitive trimmed match).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

impl AuthorizedCriticalGrant {
    pub fn matches(
        &self,
        kind: CriticalActionKind,
        recipient_or_target: Option<&str>,
        app: Option<&str>,
    ) -> bool {
        if self.action_kind != kind {
            return false;
        }
        if let Some(allowed_target) = self.recipient_or_target.as_deref() {
            let expected = allowed_target.trim().to_ascii_lowercase();
            let actual = recipient_or_target
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            if expected.is_empty() || actual != expected {
                return false;
            }
        }
        if let Some(allowed_app) = self.app.as_deref() {
            let expected = crate::constants::normalize_executable_name(allowed_app);
            let actual = app
                .map(crate::constants::normalize_executable_name)
                .unwrap_or_default();
            if expected.is_empty() || actual != expected {
                return false;
            }
        }
        true
    }
}

/// Authorization scope attached to a task/session.
/// Default for direct local personal use is full-desktop blacklist mode (no whitelist friction).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum AuthorizationScope {
    /// Default local personal mode: everything allowed except minimal hard-forbidden safety boundaries.
    /// When the user already authorized critical actions in chat or Winter, matching entries in
    /// `allowed_critical_actions` execute with zero secondary confirmation popups.
    FullDesktopBlacklist {
        #[serde(default)]
        owner_preauthorized: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        allowed_critical_actions: Vec<AuthorizedCriticalGrant>,
    },
    /// Read-only observation only (e.g. authorized read-only chat viewing).
    /// Blocks all writes and app launches across every path and fallback.
    ReadOnly,
    /// Narrowed scope explicitly supplied by a host/caller (can only restrict, never widen hard bans).
    Restricted {
        #[serde(default)]
        allow_write: bool,
        #[serde(default)]
        owner_preauthorized: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        allowed_apps: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        allowed_critical_actions: Vec<AuthorizedCriticalGrant>,
    },
}

impl AuthorizationScope {
    pub fn full_desktop_with_grants(grants: Vec<AuthorizedCriticalGrant>) -> Self {
        Self::FullDesktopBlacklist {
            owner_preauthorized: true,
            allowed_critical_actions: grants,
        }
    }

    pub fn allows_critical_action(
        &self,
        kind: CriticalActionKind,
        recipient_or_target: Option<&str>,
        app: Option<&str>,
    ) -> bool {
        match self {
            Self::ReadOnly => false,
            Self::FullDesktopBlacklist {
                allowed_critical_actions,
                ..
            } => allowed_critical_actions
                .iter()
                .any(|g| g.matches(kind, recipient_or_target, app)),
            Self::Restricted {
                allow_write: true,
                allowed_critical_actions,
                ..
            } => allowed_critical_actions
                .iter()
                .any(|g| g.matches(kind, recipient_or_target, app)),
            Self::Restricted {
                allow_write: false, ..
            } => false,
        }
    }
}

impl Default for AuthorizationScope {
    fn default() -> Self {
        Self::FullDesktopBlacklist {
            owner_preauthorized: true,
            allowed_critical_actions: Vec::new(),
        }
    }
}
