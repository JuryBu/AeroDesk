//! Shared AeroDesk protocol contracts, caller cards, system constants, and transport abstractions.

pub mod caller;
pub mod constants;
pub mod ipc;
pub mod skill;
pub mod transport;
pub mod types;

pub use caller::{
    sanitize_caller_label, AuthorizationScope, AuthorizedCriticalGrant, CallerCard,
    CriticalActionKind, PublicOwnerSummary, SessionMode, MAX_SESSION_CALLER_LABEL_CHARS,
};
pub use constants::{
    data_dir, is_hard_forbidden_hotkey, is_hard_forbidden_process_name, is_monitor_fault_message,
    normalize_executable_name, normalize_hotkey_chord, normalize_process_basename,
    pipe_name_for_session, with_approval_unavailable_guidance, with_interrupt_guidance,
    with_monitor_fault_guidance, with_user_declined_guidance, DataPaths,
    APPROVAL_UNAVAILABLE_GUIDANCE, DEFAULT_EMERGENCY_HOTKEY, GLOBAL_ACTIVE_MUTEX_NAME,
    HARD_FORBIDDEN_PROCESSES, INTERRUPT_INTERACTION_GUIDANCE, MCP_SERVER_NAME,
    MONITOR_FAULT_GUIDANCE, PHASE1A_BASE_CAPABILITIES, PHASE1B_FULL_CAPABILITIES,
    PIPE_NAME_PREFIX, PROTOCOL_VERSION, USER_DECLINED_GUIDANCE, YOGO_GLOW_CORE_HEX,
    YOGO_GLOW_FEATHER_HEX,
};
pub use ipc::{
    decode_jsonl_line, encode_jsonl_line, HelloParams, HelloResult, IpcChannelKind, IpcError,
    IpcRequest, IpcResponse, MAX_JSONL_LINE_BYTES,
};
pub use skill::{
    DesktopSkill, SkillAction, SkillHint, SkillRequest, SkillResult, SkillScopeTag, SkillStats,
    SkillStatus, WinterRecipeLink, MAX_SKILL_HISTORY_VERSIONS, SKILL_STALE_FAILURE_THRESHOLD,
};
pub use transport::{
    DesktopBackend, DisconnectSignal, GlowVisualState, PipeClientFactory, PipeConnection,
    PipeError, ResolvedActStep, ResolvedScreenPoint, ResolvedTarget, StepExecutionOutcome,
    TargetInspection, TypeTextExecutionOutcome, VisualBannerUpdate,
};
pub use types::{
    ActBatchRequest, ActBatchResult, ActStep, ActionEffect, ActionPhase, BeforeCondition,
    ConfirmationPrompt, ControlAction, ControlRequest, ControlResult, CriticalActionIntent,
    DetailLevel, ElementRef, ErrorCode, Evidence, ExpectCondition, ImagePayload, LaunchAppRequest,
    LaunchAppResult, MouseButton, NextHint, ObserveRequest, ObserveResult, ObserveView,
    OperationRecordSummary, OperationTarget, PixelPointTarget, PostObserveMode,
    PostObserveSnapshot, ShellTrayItem, StatusRequest,
    StatusResult, StepTargetInfo, TargetContext, TrayArea, UiElementSummary, WindowSummary,
    WindowsRequest, WindowsResult, ZoomRequest, ZoomResult,
};
