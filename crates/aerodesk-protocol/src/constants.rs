use std::env;
use std::path::{Path, PathBuf};

/// Fixed MCP server identifier. Never use "computer-use" (reserved by Claude Code CLI).
pub const MCP_SERVER_NAME: &str = "aero-desk";

/// Current IPC wire protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Named Pipe prefix; full path is `\\.\pipe\AeroDesk.v1.s<SessionId>`.
pub const PIPE_NAME_PREFIX: &str = r"\\.\pipe\AeroDesk.v1.s";

/// Machine-wide mutex object name for single active desktop control ownership.
pub const GLOBAL_ACTIVE_MUTEX_NAME: &str = r"Global\AeroDesk.ActiveControl.v1";

/// Default global emergency stop hotkey (configurable; intentionally avoids double-Esc and Ctrl+Shift+Esc).
pub const DEFAULT_EMERGENCY_HOTKEY: &str = "Ctrl+Alt+Shift+Esc";

/// Default static monochrome edge glow core color (sampled from Yogo iris middle blend).
pub const YOGO_GLOW_CORE_HEX: &str = "#E598A0";

/// Default static monochrome edge glow inner feather color before fading to transparent.
pub const YOGO_GLOW_FEATHER_HEX: &str = "#F5BCC4";

/// Single source of truth for minimal hard-forbidden process names (lowercase basenames).
/// Strictly limited to password managers, OS/antivirus security centers, UAC/destructive system tools,
/// and `aerodesk.exe` itself. Deliberately excludes agent hosts (`antigravity.exe`, `codex.exe`, `claude.exe`)
/// so read-only observation of other agents works per docs/01; host self-protection uses `protected_pids` on writes.
pub const HARD_FORBIDDEN_PROCESSES: &[&str] = &[
    // Password managers
    "1password.exe",
    "keepass.exe",
    "keepassxc.exe",
    "bitwarden.exe",
    "enpass.exe",
    "lastpass.exe",
    "dashlane.exe",
    // OS security / antivirus centers
    "sechealthui.exe",
    "securityhealthsystray.exe",
    "securityhealthservice.exe",
    "windowsdefender.exe",
    "msmpeng.exe",
    "msascui.exe",
    "huorong.exe",
    "hipsmain.exe",
    "360tray.exe",
    "360safe.exe",
    // UAC / elevation / destructive system tools
    "consent.exe",
    "credentialuibroker.exe",
    "logonui.exe",
    "regedit.exe",
    "regedt32.exe",
    "diskpart.exe",
    "format.com",
    // Self-protection
    "aerodesk.exe",
];

/// Normalizes a raw process name or full Windows path into a lowercase executable basename.
pub fn normalize_process_basename(raw: &str) -> String {
    let trimmed = raw.trim();
    Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(trimmed)
        .to_ascii_lowercase()
}

/// Checks whether a process name or full path hits the single-source-of-truth hard-forbidden list.
pub fn is_hard_forbidden_process_name(raw: &str) -> bool {
    let basename = normalize_process_basename(raw);
    HARD_FORBIDDEN_PROCESSES.iter().any(|p| *p == basename)
}

/// Phase 1A advertised capability list (only implemented capabilities are exposed).
pub const PHASE1A_BASE_CAPABILITIES: &[&str] = &[
    "desktop_status",
    "desktop_observe",
    "desktop_act_batch",
    "desktop_control",
    "type_text",
    "value_equals",
];

/// Formats the interactive logon-session scoped Named Pipe path.
pub fn pipe_name_for_session(session_id: u32) -> String {
    format!("{PIPE_NAME_PREFIX}{session_id}")
}

/// Resolves the runtime data root (`%LOCALAPPDATA%\AeroDesk`) without relying on current working directory.
pub fn data_dir() -> PathBuf {
    if let Ok(override_dir) = env::var("AERODESK_DATA_DIR") {
        if !override_dir.trim().is_empty() {
            return PathBuf::from(override_dir);
        }
    }
    if let Ok(local_app_data) = env::var("LOCALAPPDATA") {
        if !local_app_data.trim().is_empty() {
            return PathBuf::from(local_app_data).join("AeroDesk");
        }
    }
    env::temp_dir().join("AeroDesk")
}

/// Runtime data file layout under `%LOCALAPPDATA%\AeroDesk`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPaths {
    pub root: PathBuf,
    pub ledger_file: PathBuf,
    pub bridge_ops_file: PathBuf,
    pub stopped_marker_file: PathBuf,
    pub daemon_state_file: PathBuf,
}

impl DataPaths {
    pub fn from_root(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref().to_path_buf();
        Self {
            ledger_file: root.join("operation-ledger.json"),
            bridge_ops_file: root.join("mcp-bridge-ops.json"),
            stopped_marker_file: root.join("user-stopped.flag"),
            daemon_state_file: root.join("daemon-runtime.json"),
            root,
        }
    }

    pub fn resolve_default() -> Self {
        Self::from_root(data_dir())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_session_pipe_name_without_hardcoding() {
        assert_eq!(pipe_name_for_session(1), r"\\.\pipe\AeroDesk.v1.s1");
        assert_eq!(pipe_name_for_session(42), r"\\.\pipe\AeroDesk.v1.s42");
    }

    #[test]
    fn mcp_server_name_never_uses_reserved_name() {
        assert_eq!(MCP_SERVER_NAME, "aero-desk");
        assert_ne!(MCP_SERVER_NAME, "computer-use");
    }

    #[test]
    fn hard_forbidden_list_protects_security_tools_without_blanket_banning_agent_hosts() {
        assert!(is_hard_forbidden_process_name(r"C:\Program Files\KeePassXC\KeePassXC.exe"));
        assert!(is_hard_forbidden_process_name("HuoRong.exe"));
        assert!(is_hard_forbidden_process_name("360safe.exe"));
        assert!(is_hard_forbidden_process_name("msascui.exe"));
        assert!(is_hard_forbidden_process_name("aerodesk.exe"));
        assert!(!is_hard_forbidden_process_name("antigravity.exe"));
        assert!(!is_hard_forbidden_process_name("codex.exe"));
        assert!(!is_hard_forbidden_process_name("claude.exe"));
        assert!(!is_hard_forbidden_process_name("notepad.exe"));
    }
}
