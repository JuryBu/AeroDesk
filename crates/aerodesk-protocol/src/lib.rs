//! Shared AeroDesk protocol contracts, caller cards, system constants, and transport abstractions.

pub mod caller;
pub mod constants;
pub mod ipc;
pub mod transport;
pub mod types;

pub use caller::{AuthorizationScope, CallerCard, PublicOwnerSummary};
pub use constants::{
    data_dir, is_hard_forbidden_process_name, normalize_process_basename, pipe_name_for_session,
    DataPaths, DEFAULT_EMERGENCY_HOTKEY, GLOBAL_ACTIVE_MUTEX_NAME, HARD_FORBIDDEN_PROCESSES,
    MCP_SERVER_NAME, PIPE_NAME_PREFIX, PROTOCOL_VERSION, YOGO_GLOW_CORE_HEX, YOGO_GLOW_FEATHER_HEX,
};
pub use ipc::{
    decode_jsonl_line, encode_jsonl_line, HelloParams, HelloResult, IpcChannelKind, IpcError,
    IpcRequest, IpcResponse, MAX_JSONL_LINE_BYTES,
};
pub use transport::{
    DesktopBackend, DisconnectSignal, GlowVisualState, PipeClientFactory, PipeConnection,
    PipeError, TypeTextExecutionOutcome,
};
pub use types::{
    ActBatchRequest, ActBatchResult, ActStep, ActionEffect, ActionPhase, BeforeCondition,
    ControlAction, ControlRequest, ControlResult, DetailLevel, ElementRef, ErrorCode, Evidence,
    ExpectCondition, ImagePayload, NextHint, ObserveRequest, ObserveResult, ObserveView,
    OperationRecordSummary, OperationTarget, PixelPointTarget, StatusRequest, StatusResult,
    TargetContext, UiElementSummary, WindowSummary,
};
