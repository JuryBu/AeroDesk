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

/// Single-source concise interaction guidance appended to takeover, remote-hold, and
/// takeover-during-write messages so callers yield the screen without silently stalling forever.
pub const INTERRUPT_INTERACTION_GUIDANCE: &str = concat!(
    "先让出桌面，不要立即重试，继续能在后台做的工作。",
    "若原因不明，在当前对话或猫猫连线问本人一次「刚才是你在用电脑吗？」",
    "停下来前先挂主动回查定时（如 5～10 分钟），不要干等回复。",
    "本人明确叫停或远控仍占用时不要抢回。",
    "确认是意外、桌面空闲且原授权仍有效时，查 desktop_status（有 operation_id 就带上），",
    "按状态自行恢复或重新申请，先核对现场再继续，不重放原动作。"
);

/// Single-source guidance for `approval_unavailable` (timeout/occlusion/explicit-regrant wait)
/// emitted by the daemon so both current and legacy resident MCP bridges receive identical guidance.
pub const APPROVAL_UNAVAILABLE_GUIDANCE: &str = concat!(
    "本次非真人接管也非本人点暂不，未执行操作。",
    "请先核查是否因屏幕遮挡或此前真接管需本人点击，同时继续能在后台做的工作；",
    "在当前对话或猫猫连线问本人一次，停下来前先挂主动回查定时（如 5～10 分钟），",
    "在原授权仍有效、本人未叫停且桌面空闲时再查 desktop_status 后重试，不要干等。"
);

/// Single-source guidance for internal input/glow monitor faults emitted by the daemon.
/// Explicitly avoids claiming the session was automatically released and preserves non-replay rules.
pub const MONITOR_FAULT_GUIDANCE: &str = concat!(
    "这是键鼠或屏幕监视的内部异常，并非真人接管。",
    "若上步已提交写入，须先查 desktop_status(operation_id) 核实原结果、严禁重放，也不要假定会话已自动释放；",
    "请先查 desktop_status 核清当前状态后再按需继续。",
    "若连续出现或原因不明，继续能在后台做的工作，在当前对话或猫猫连线问本人一次，",
    "停下来前先挂主动回查定时（如 5～10 分钟），在原授权仍有效、本人未叫停且桌面空闲后再重试，不要干等。"
);

/// Single-source guidance when the user explicitly clicked Decline on the pre-start prompt.
pub const USER_DECLINED_GUIDANCE: &str = concat!(
    "未启动/未执行操作；请勿催促或立即重复抢屏弹窗，继续不占用桌面的工作，",
    "需要时在当前对话或猫猫连线简短说明并等本人回应。"
);

fn append_guidance_once(reason: &str, guidance: &str) -> String {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        return guidance.to_string();
    }
    if trimmed.contains(guidance) {
        return trimmed.to_string();
    }
    if trimmed.ends_with(['。', '！', '!', '.', '；', ';']) {
        format!("{trimmed} {guidance}")
    } else {
        format!("{trimmed}。{guidance}")
    }
}

/// Appends `INTERRUPT_INTERACTION_GUIDANCE` once while preserving the original reason verbatim.
pub fn with_interrupt_guidance(reason: impl AsRef<str>) -> String {
    append_guidance_once(reason.as_ref(), INTERRUPT_INTERACTION_GUIDANCE)
}

/// Appends `APPROVAL_UNAVAILABLE_GUIDANCE` once while preserving the original reason verbatim.
pub fn with_approval_unavailable_guidance(reason: impl AsRef<str>) -> String {
    append_guidance_once(reason.as_ref(), APPROVAL_UNAVAILABLE_GUIDANCE)
}

/// Appends `MONITOR_FAULT_GUIDANCE` once while preserving the original reason verbatim.
pub fn with_monitor_fault_guidance(reason: impl AsRef<str>) -> String {
    append_guidance_once(reason.as_ref(), MONITOR_FAULT_GUIDANCE)
}

/// Appends `USER_DECLINED_GUIDANCE` once while preserving the original reason verbatim.
pub fn with_user_declined_guidance(reason: impl AsRef<str>) -> String {
    append_guidance_once(reason.as_ref(), USER_DECLINED_GUIDANCE)
}

/// Returns true when an internal error message represents an input/overlay monitor fault
/// rather than a generic unexpected failure.
pub fn is_monitor_fault_message(message: &str) -> bool {
    message.contains("monitor_fault:")
        || message.contains("键鼠监视异常退出")
        || message.contains("屏幕边缘提示异常退出")
        || message.contains("原会话监视或提示已失效")
}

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

/// Normalizes an application/process identifier into a lowercase executable basename,
/// appending `.exe` when no extension is present (e.g. `"codex"` -> `"codex.exe"`, `"regedit"` -> `"regedit.exe"`).
pub fn normalize_executable_name(raw: &str) -> String {
    let base = normalize_process_basename(raw);
    if base.is_empty() || base.contains('.') {
        base
    } else {
        format!("{base}.exe")
    }
}

/// Checks whether a process name, extensionless alias, or full path hits the single-source-of-truth hard-forbidden list.
pub fn is_hard_forbidden_process_name(raw: &str) -> bool {
    let basename = normalize_process_basename(raw);
    let with_exe = normalize_executable_name(raw);
    HARD_FORBIDDEN_PROCESSES
        .iter()
        .any(|p| *p == basename || *p == with_exe)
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

/// Full Phase 1B capability identifiers advertised once the backend implements them.
/// Note: `desktop_skill` is strictly omitted until Phase 3 implementation exists.
pub const PHASE1B_FULL_CAPABILITIES: &[&str] = &[
    "desktop_status",
    "desktop_windows",
    "desktop_observe",
    "desktop_zoom",
    "desktop_act_batch",
    "desktop_launch_app",
    "desktop_control",
    "observe_window_id",
    "observe_region",
    "observe_root",
    "type_text",
    "focus",
    "click",
    "hotkey",
    "scroll",
    "drag",
    "invoke",
    "set_value",
    "select",
    "image_point",
    "value_equals",
    "confirmation_required",
];

/// Normalizes a hotkey chord into sorted lowercase canonical tokens (e.g. `["ctrl", "alt", "delete"]`)
/// so permutation order cannot bypass forbidden system-hotkey checks.
pub fn normalize_hotkey_chord(keys: &[String]) -> Vec<String> {
    let mut normalized: Vec<String> = keys
        .iter()
        .map(|k| match k.trim().to_ascii_lowercase().as_str() {
            "control" | "lctrl" | "rctrl" | "lcontrol" | "rcontrol" => "ctrl".to_string(),
            "menu" | "lalt" | "ralt" => "alt".to_string(),
            "lshift" | "rshift" => "shift".to_string(),
            "lwin" | "rwin" | "meta" | "super" | "windows" => "win".to_string(),
            "del" => "delete".to_string(),
            "escape" => "esc".to_string(),
            "return" => "enter".to_string(),
            other => other.to_string(),
        })
        .filter(|k| !k.is_empty())
        .collect();
    normalized.sort();
    normalized.dedup();
    normalized
}

/// Checks whether a hotkey chord hits minimal hard-forbidden system or self-kill combinations
/// (e.g. Ctrl+Alt+Del, Win+L lock screen, or AeroDesk's own default emergency stop hotkey).
pub fn is_hard_forbidden_hotkey(keys: &[String]) -> bool {
    let norm = normalize_hotkey_chord(keys);
    let as_refs: Vec<&str> = norm.iter().map(String::as_str).collect();
    matches!(
        as_refs.as_slice(),
        ["alt", "ctrl", "delete"]
            | ["alt", "ctrl", "esc", "shift"]
            | ["l", "win"]
            | ["ctrl", "esc", "shift"]
    )
}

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
    pub skills_file: PathBuf,
}

impl DataPaths {
    pub fn from_root(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref().to_path_buf();
        Self {
            ledger_file: root.join("operation-ledger.json"),
            bridge_ops_file: root.join("mcp-bridge-ops.json"),
            stopped_marker_file: root.join("user-stopped.flag"),
            daemon_state_file: root.join("daemon-runtime.json"),
            skills_file: root.join("skills.json"),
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

    #[test]
    fn v47_guidance_helpers_preserve_reason_dedup_once_and_detect_monitor_fault() {
        let int1 = with_interrupt_guidance("真人按下急停热键");
        assert!(int1.starts_with("真人按下急停热键"));
        assert!(int1.contains("主动回查定时（如 5～10 分钟）"));
        assert_eq!(with_interrupt_guidance(&int1), int1);
        assert_eq!(int1.matches(INTERRUPT_INTERACTION_GUIDANCE).count(), 1);

        let app1 = with_approval_unavailable_guidance("等待屏幕提示或本人确认超时");
        assert!(app1.starts_with("等待屏幕提示或本人确认超时"));
        assert!(app1.contains("非真人接管") && app1.contains("主动回查定时（如 5～10 分钟）"));
        assert_eq!(with_approval_unavailable_guidance(&app1), app1);
        assert_eq!(app1.matches(APPROVAL_UNAVAILABLE_GUIDANCE).count(), 1);

        let mf1 = with_monitor_fault_guidance("monitor_fault:启动监视：键鼠监视异常退出");
        assert!(mf1.starts_with("monitor_fault:启动监视：键鼠监视异常退出"));
        assert!(
            mf1.contains("非真人接管")
                && mf1.contains("desktop_status(operation_id)")
                && mf1.contains("严禁重放")
                && mf1.contains("不要假定会话已自动释放")
                && mf1.contains("主动回查定时（如 5～10 分钟）")
        );
        assert_eq!(with_monitor_fault_guidance(&mf1), mf1);
        assert_eq!(mf1.matches(MONITOR_FAULT_GUIDANCE).count(), 1);

        let dec1 = with_user_declined_guidance("本人点击暂不");
        assert!(dec1.starts_with("本人点击暂不"));
        assert!(dec1.contains("请勿催促"));
        assert_eq!(with_user_declined_guidance(&dec1), dec1);
        assert_eq!(dec1.matches(USER_DECLINED_GUIDANCE).count(), 1);

        assert!(is_monitor_fault_message("monitor_fault:启动监视：键鼠监视异常退出"));
        assert!(is_monitor_fault_message("屏幕边缘提示异常退出"));
        assert!(is_monitor_fault_message("原会话监视或提示已失效"));
        assert!(!is_monitor_fault_message("普通内部错误"));
    }
}
