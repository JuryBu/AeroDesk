use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;

use crate::constants::PHASE1A_BASE_CAPABILITIES;
use crate::types::{
    ActionEffect, ActionPhase, BeforeCondition, ElementRef, ErrorCode, Evidence, ExpectCondition,
    LaunchAppRequest, LaunchAppResult, MouseButton, NextHint, ObserveRequest, ObserveResult,
    OperationTarget, StepTargetInfo, TargetContext, WindowsRequest, WindowsResult, ZoomRequest,
    ZoomResult,
};

type DisconnectProbe = Arc<dyn Fn() -> bool + Send + Sync>;

/// Shared cancellation/disconnect flag checked before every segmented SendInput chunk and UIA step.
#[derive(Clone, Default)]
pub struct DisconnectSignal {
    triggered: Arc<AtomicBool>,
    probe: Option<DisconnectProbe>,
}

impl fmt::Debug for DisconnectSignal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DisconnectSignal")
            .field("triggered", &self.triggered.load(Ordering::SeqCst))
            .field("has_probe", &self.probe.is_some())
            .finish()
    }
}

impl DisconnectSignal {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a disconnect signal backed by a synchronous on-demand liveness probe.
    /// When `probe()` returns `true` (peer disconnected), the signal latches `true` across all clones.
    pub fn with_probe(probe: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            triggered: Arc::new(AtomicBool::new(false)),
            probe: Some(Arc::new(probe)),
        }
    }

    pub fn trigger(&self) {
        self.triggered.store(true, Ordering::SeqCst);
    }

    /// Lock-free atomic read of whether disconnect has already been latched, WITHOUT invoking
    /// any potentially blocking OS liveness probe. Safe to call while holding state locks.
    pub fn is_latched(&self) -> bool {
        self.triggered.load(Ordering::SeqCst)
    }

    pub fn is_triggered(&self) -> bool {
        if self.triggered.load(Ordering::SeqCst) {
            return true;
        }
        if let Some(probe) = &self.probe {
            if probe() {
                self.triggered.store(true, Ordering::SeqCst);
                return true;
            }
        }
        false
    }
}

/// Transport errors returned by Named Pipe client/server adapters.
#[derive(Debug, Error)]
pub enum PipeError {
    #[error("daemon pipe offline or unavailable: {0}")]
    Offline(String),
    #[error("pipe operation timed out: {0}")]
    Timeout(String),
    #[error("pipe disconnected mid-operation: {0}")]
    Disconnected(String),
    #[error("daemon rejected request ({code:?}): {message}")]
    DaemonError { code: ErrorCode, message: String },
    #[error("pipe I/O error: {0}")]
    Io(String),
}

/// Bidirectional single-connection JSONL pipe abstraction.
/// Implemented by `aerodesk-win32` over Windows Named Pipes and mocked in unit tests.
pub trait PipeConnection: Send {
    fn write_line(&mut self, line: &str) -> Result<(), PipeError>;
    fn read_line(&mut self, timeout: Duration) -> Result<String, PipeError>;
    fn disconnect_signal(&self) -> DisconnectSignal;
    /// Optional OS liveness probe for the connected peer process (used on disconnect to decide `stale_owner` vs release).
    fn peer_alive(&self) -> Option<bool> {
        None
    }
    fn close(&mut self);
}

/// Factory creating business and independent fast-lane control connections to the daemon.
pub trait PipeClientFactory: Send + Sync {
    /// Connects to the daemon for normal business RPCs (`hello`, `desktop_status`, `desktop_observe`, `desktop_act_batch`).
    fn connect_business(&self, timeout: Duration) -> Result<Box<dyn PipeConnection>, PipeError>;

    /// Opens an independent short-lived control connection (`desktop_control`, `daemon_shutdown`)
    /// so stop/pause commands never queue behind in-flight capture or typing.
    fn connect_control(&self, timeout: Duration) -> Result<Box<dyn PipeConnection>, PipeError>;
}

/// Dynamic visual banner metadata pushed to the Windows overlay/capsule host without blocking state locks.
#[derive(Debug, Clone)]
pub struct VisualBannerUpdate {
    pub epoch: u64,
    pub caller_label: String,
    pub task_summary: String,
    pub step_note: Option<String>,
    /// Effective per-session mode (`Normal` or `Turbo`), forced to `Normal` under any explicit host scope.
    pub session_mode: crate::SessionMode,
    /// Derived strictly by trusted host/daemon config (never trusted from model arguments).
    pub preauthorized: bool,
    /// Optional per-session preference for pre-start approval prompt (`None` = daemon default).
    pub require_approval: Option<bool>,
    /// Optional per-session preference for expanded active info panel (`None` = daemon default).
    pub expanded_panel: Option<bool>,
    pub disconnect: DisconnectSignal,
}

/// Visual state pushed to the lightweight Phase 1A edge-glow overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlowVisualState {
    /// Overlay completely hidden (idle, paused, user took over, disconnected, or shutdown).
    Hidden,
    /// Static monochrome Yogo iris soft pink edge glow (`#E598A0` -> `#F5BCC4`) indicating active desktop occupancy.
    ActiveMonochrome,
    /// Dynamic flowing pastel gradient edge glow (when dynamic mode is enabled).
    ActiveFlowing,
}

/// Execution result returned by the OS desktop backend for a single `type_text` step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeTextExecutionOutcome {
    /// Target verified before and after write; exact text matched.
    Confirmed { matched_text_len: usize },
    /// Non-sensitive focused edit control remained valid and read back cleanly without leaking sensitive plaintext,
    /// but the readback value differed from the expected text (e.g. browser address-bar autocomplete).
    /// Keeps the active session alive without pausing or bumping `control_epoch`.
    EditableMismatch { evidence: Evidence, reason: String },
    /// Precondition failed before any input was emitted.
    PreconditionFailed { actual_preview: String },
    /// Target reference is stale (window destroyed, recreated, or layout invalidated).
    StaleRef { reason: String },
    /// Multiple matching targets; caller must disambiguate.
    AmbiguousTarget { reason: String },
    /// Target is hard-forbidden (password manager, UAC/elevated, security center, registry/system destruction, payment/transfer).
    HardForbidden { reason: String },
    /// Human moved mouse, pressed key, or triggered emergency stop during input.
    UserTakeover {
        /// Some(n) only when the backend actually read back and verified prefix length; None means unverified -> caller reports unknown.
        verified_prefix_chars: Option<usize>,
    },
    /// Client bridge disconnected or backend timed out while write was in flight; outcome cannot be assumed rolled back.
    UnknownInFlight { reason: String },
    /// Pre-execution parameter/precondition requirement not met (e.g. non-empty input needs explicit expect or set_value).
    InvalidParams { reason: String },
    /// Transient contention or brief human input yield before any write occurred; caller should re-observe.
    Busy { reason: String },
    Unsupported { reason: String },
    /// Backend failed cleanly before emitting any input due to an internal/OS error.
    FailedNoEffect { reason: String },
}

/// Virtual-desktop physical pixel point resolved by the daemon from an epoch-bound `ImagePayload`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedScreenPoint {
    pub x: i32,
    pub y: i32,
    pub image_id: String,
    pub snapshot_id: String,
}

/// Action target after daemon-side epoch/snapshot/image coordinate resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedTarget {
    Element(ElementRef),
    ScreenPoint(ResolvedScreenPoint),
    Window { window_id: String },
}

impl ResolvedTarget {
    pub fn hint_label(&self) -> String {
        match self {
            ResolvedTarget::Element(e) => e.format_ref(),
            ResolvedTarget::ScreenPoint(pt) => {
                format!("img:{}@({},{})", pt.image_id, pt.x, pt.y)
            }
            ResolvedTarget::Window { window_id } => format!("win:{window_id}"),
        }
    }

    pub fn to_operation_target(&self) -> Option<OperationTarget> {
        match self {
            ResolvedTarget::Element(e) => Some(OperationTarget::Element {
                element_ref: e.clone(),
            }),
            ResolvedTarget::Window { window_id } => Some(OperationTarget::Window {
                window_id: window_id.clone(),
            }),
            ResolvedTarget::ScreenPoint(_) => None,
        }
    }
}

/// Fully validated & coordinate-resolved action step handed to `DesktopBackend::execute_step`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedActStep {
    TypeText {
        target: ResolvedTarget,
        text: String,
        before: Option<BeforeCondition>,
        expect: Option<ExpectCondition>,
    },
    Focus {
        window_id: String,
        expect: Option<ExpectCondition>,
    },
    Click {
        target: ResolvedTarget,
        button: MouseButton,
        count: u8,
        prefer_control: bool,
        before: Option<BeforeCondition>,
        expect: Option<ExpectCondition>,
    },
    Hotkey {
        keys: Vec<String>,
        target: Option<ResolvedTarget>,
        before: Option<BeforeCondition>,
        expect: Option<ExpectCondition>,
    },
    Scroll {
        target: Option<ResolvedTarget>,
        delta_x: i32,
        delta_y: i32,
        before: Option<BeforeCondition>,
        expect: Option<ExpectCondition>,
    },
    Drag {
        from: ResolvedTarget,
        to: ResolvedTarget,
        button: MouseButton,
        steps: Option<u16>,
        before: Option<BeforeCondition>,
        expect: Option<ExpectCondition>,
    },
    Invoke {
        target: ElementRef,
        before: Option<BeforeCondition>,
        expect: Option<ExpectCondition>,
    },
    SetValue {
        target: ElementRef,
        value: String,
        before: Option<BeforeCondition>,
        expect: Option<ExpectCondition>,
    },
    Select {
        target: ElementRef,
        before: Option<BeforeCondition>,
        expect: Option<ExpectCondition>,
    },
}

impl ResolvedActStep {
    pub fn action_name(&self) -> &'static str {
        match self {
            ResolvedActStep::TypeText { .. } => "type_text",
            ResolvedActStep::Focus { .. } => "focus",
            ResolvedActStep::Click { .. } => "click",
            ResolvedActStep::Hotkey { .. } => "hotkey",
            ResolvedActStep::Scroll { .. } => "scroll",
            ResolvedActStep::Drag { .. } => "drag",
            ResolvedActStep::Invoke { .. } => "invoke",
            ResolvedActStep::SetValue { .. } => "set_value",
            ResolvedActStep::Select { .. } => "select",
        }
    }

    pub fn primary_target(&self) -> Option<ResolvedTarget> {
        match self {
            ResolvedActStep::TypeText { target, .. }
            | ResolvedActStep::Click { target, .. } => Some(target.clone()),
            ResolvedActStep::Focus { window_id, .. } => Some(ResolvedTarget::Window {
                window_id: window_id.clone(),
            }),
            ResolvedActStep::Hotkey { target, .. } | ResolvedActStep::Scroll { target, .. } => {
                target.clone()
            }
            ResolvedActStep::Drag { from, .. } => Some(from.clone()),
            ResolvedActStep::Invoke { target, .. }
            | ResolvedActStep::SetValue { target, .. }
            | ResolvedActStep::Select { target, .. } => {
                Some(ResolvedTarget::Element(target.clone()))
            }
        }
    }

    pub fn summary_payload(&self) -> String {
        match self {
            ResolvedActStep::TypeText { text, .. } => {
                format!("type_text(len={})", text.chars().count())
            }
            ResolvedActStep::Focus { window_id, .. } => format!("focus({window_id})"),
            ResolvedActStep::Click {
                button,
                count,
                prefer_control,
                ..
            } => format!("click({button:?},x{count},ctrl={prefer_control})"),
            ResolvedActStep::Hotkey { keys, .. } => format!("hotkey({})", keys.join("+")),
            ResolvedActStep::Scroll {
                delta_x, delta_y, ..
            } => format!("scroll({delta_x},{delta_y})"),
            ResolvedActStep::Drag { from, to, .. } => {
                format!("drag({}->{})", from.hint_label(), to.hint_label())
            }
            ResolvedActStep::Invoke { target, .. } => format!("invoke({})", target.format_ref()),
            ResolvedActStep::SetValue { target, value, .. } => {
                format!(
                    "set_value({},len={})",
                    target.format_ref(),
                    value.chars().count()
                )
            }
            ResolvedActStep::Select { target, .. } => format!("select({})", target.format_ref()),
        }
    }
}

/// Explicit inspection outcome distinguishing genuine absence of target context from
/// failed/stale live probing so backends NEVER silently return `None` and bypass safety policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetInspection {
    Target(StepTargetInfo),
    NotApplicable,
    Unavailable {
        code: ErrorCode,
        next: NextHint,
        reason: String,
    },
}

/// Execution result returned by the OS desktop backend for any Phase 1A/1B step.
/// Rule: control-first actions (`prefer_control`, `invoke`, `set_value`, `select`) MUST NEVER silently
/// fall back to raw mouse click / typing on failure or uncertainty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepExecutionOutcome {
    Confirmed { evidence: Evidence },
    /// Action was cleanly submitted to the OS without disconnect or takeover, but lacks objective
    /// target-effect proof (e.g. an action without explicit `expect`). Stops the current batch at this
    /// step WITHOUT marking the session lost, WITHOUT bumping `control_epoch`, and WITHOUT replaying.
    SubmittedUnverified { evidence: Evidence, reason: String },
    /// Non-sensitive editable control remained valid and read back cleanly without leaking sensitive plaintext,
    /// but its value differed from expected (e.g. address-bar autocomplete or async search readback).
    /// Stops the batch as Failed/Partial with `ErrorCode::ValueMismatch` WITHOUT pausing the session,
    /// hiding glow, or bumping `control_epoch`.
    EditableMismatch { evidence: Evidence, reason: String },
    PreconditionFailed { actual_preview: String },
    StaleRef { reason: String },
    AmbiguousTarget { reason: String },
    HardForbidden { reason: String },
    /// Human moved mouse, pressed key, or triggered emergency stop.
    /// - `Some(0)`: verified zero side effects (stopped BEFORE submitting any input or window switch) -> `Cancelled / None / UserControl`.
    /// - `Some(n)`: verified partial progress of `n` chars -> `Cancelled / Partial / UserControl`.
    /// - `None`: input was already in flight and outcome cannot be verified -> `Unknown / Unverified / OutcomeUnknown`.
    UserTakeover { verified_prefix_chars: Option<usize> },
    UnknownInFlight { reason: String },
    /// Pre-execution parameter/precondition requirement not met (maps to InvalidParams / FixRequest).
    InvalidParams { reason: String },
    /// Transient contention or brief human input yield before any write occurred (maps to Busy / Reobserve).
    Busy { reason: String },
    FailedNoEffect { reason: String },
    Unsupported { reason: String },
}

impl StepExecutionOutcome {
    pub fn from_type_text(
        outcome: TypeTextExecutionOutcome,
        has_expect_value_equals: bool,
    ) -> Self {
        match outcome {
            TypeTextExecutionOutcome::Confirmed { matched_text_len } => {
                let evidence = if has_expect_value_equals {
                    Evidence {
                        check: Some("value_equals".into()),
                        matched: Some(true),
                        verified_prefix_chars: None,
                        note: None,
                    }
                } else {
                    Evidence {
                        check: Some("readback_len".into()),
                        matched: Some(true),
                        verified_prefix_chars: Some(matched_text_len),
                        note: None,
                    }
                };
                StepExecutionOutcome::Confirmed { evidence }
            }
            TypeTextExecutionOutcome::EditableMismatch { evidence, reason } => {
                StepExecutionOutcome::EditableMismatch { evidence, reason }
            }
            TypeTextExecutionOutcome::PreconditionFailed { actual_preview } => {
                StepExecutionOutcome::PreconditionFailed { actual_preview }
            }
            TypeTextExecutionOutcome::StaleRef { reason } => {
                StepExecutionOutcome::StaleRef { reason }
            }
            TypeTextExecutionOutcome::AmbiguousTarget { reason } => {
                StepExecutionOutcome::AmbiguousTarget { reason }
            }
            TypeTextExecutionOutcome::HardForbidden { reason } => {
                StepExecutionOutcome::HardForbidden { reason }
            }
            TypeTextExecutionOutcome::UserTakeover {
                verified_prefix_chars,
            } => StepExecutionOutcome::UserTakeover {
                verified_prefix_chars,
            },
            TypeTextExecutionOutcome::UnknownInFlight { reason } => {
                StepExecutionOutcome::UnknownInFlight { reason }
            }
            TypeTextExecutionOutcome::InvalidParams { reason } => {
                StepExecutionOutcome::InvalidParams { reason }
            }
            TypeTextExecutionOutcome::Busy { reason } => StepExecutionOutcome::Busy { reason },
            TypeTextExecutionOutcome::Unsupported { reason } => {
                StepExecutionOutcome::Unsupported { reason }
            }
            TypeTextExecutionOutcome::FailedNoEffect { reason } => {
                StepExecutionOutcome::FailedNoEffect { reason }
            }
        }
    }
}

/// Abstraction bridging daemon state/policy (`aerodesk-state`) to the Windows engine (`aerodesk-win32` + `aerodesk-uia`).
pub trait DesktopBackend: Send + Sync {
    fn ocr_available(&self) -> bool;

    /// Returns the truthful list of currently implemented capabilities advertised in `hello` and `desktop_status`.
    /// Unimplemented tools (and `desktop_skill` until Phase 3) MUST NOT be listed.
    fn capabilities(&self) -> Vec<String> {
        PHASE1A_BASE_CAPABILITIES
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    }

    fn observe(&self, req: &ObserveRequest, control_epoch: u64) -> ObserveResult;

    /// Enumerates candidate top-level windows (Phase 1B `desktop_windows`).
    fn list_windows(&self, _req: &WindowsRequest, control_epoch: u64) -> WindowsResult {
        WindowsResult {
            ok: false,
            control_epoch: Some(control_epoch),
            code: Some(ErrorCode::ProtocolError),
            message: Some("desktop_windows is not implemented by this backend.".into()),
            next: Some(NextHint::FixRequest),
            ..Default::default()
        }
    }

    /// Crops a cached original frame by `snapshot_id` + `region` (Phase 1B `desktop_zoom`).
    /// Must return `stale_ref` if the original frame is missing or evicted; never silently swaps a newer frame.
    fn zoom(&self, _req: &ZoomRequest, control_epoch: u64) -> ZoomResult {
        ZoomResult {
            ok: false,
            snapshot_id: None,
            control_epoch: Some(control_epoch),
            image: None,
            ocr_text: None,
            copied_to_clipboard: false,
            code: Some(ErrorCode::ProtocolError),
            message: Some("desktop_zoom is not implemented by this backend.".into()),
            next: Some(NextHint::FixRequest),
            owner: None,
        }
    }

    /// Launches or reuses an application/document window and verifies real window readiness (Phase 1B `desktop_launch_app`).
    /// Must never steal focus back if human input occurred or control_epoch changed.
    fn launch_app(
        &self,
        _req: &LaunchAppRequest,
        control_epoch: u64,
        _disconnect: &DisconnectSignal,
    ) -> LaunchAppResult {
        LaunchAppResult {
            ok: false,
            phase: ActionPhase::Failed,
            effect: ActionEffect::None,
            window: None,
            reused: false,
            skill_hints: Vec::new(),
            control_epoch: Some(control_epoch),
            code: Some(ErrorCode::ProtocolError),
            message: Some("desktop_launch_app is not implemented by this backend.".into()),
            next: Some(NextHint::FixRequest),
            owner: None,
            post_observe: None,
        }
    }

    /// Launches or reuses an application window with the trusted `caller_host` identifier
    /// (NEVER display name) so OS backends can re-check Restricted scope and self-host write
    /// protection against the final resolved executable/UWP package after alias resolution.
    fn launch_app_for_caller(
        &self,
        req: &LaunchAppRequest,
        control_epoch: u64,
        disconnect: &DisconnectSignal,
        _caller_host: &str,
    ) -> LaunchAppResult {
        self.launch_app(req, control_epoch, disconnect)
    }

    /// Checks whether a target is currently hard-forbidden before writing (legacy convenience hook).
    fn check_hard_forbidden(&self, target: &OperationTarget) -> Option<String>;

    /// Inspects objective target process/window facts so the daemon's single `MinimalPolicy` can adjudicate.
    fn inspect_target_context(&self, _target: &OperationTarget) -> Option<TargetContext> {
        None
    }

    /// Inspects objective target process/window facts AND optional irreversible critical-action intent
    /// for a resolved Phase 1B step. Defaults to delegating to `inspect_target_context` for compatibility.
    fn inspect_step_target(&self, step: &ResolvedActStep) -> Option<StepTargetInfo> {
        let op_target = step.primary_target()?.to_operation_target()?;
        let context = self.inspect_target_context(&op_target)?;
        Some(StepTargetInfo {
            context,
            critical_action: None,
        })
    }

    /// Fail-closed target inspection entry point used by `DaemonDispatcher`.
    /// Real OS backends SHOULD override this so failed/stale/forbidden probes return `Unavailable`
    /// instead of silently falling back to `NotApplicable` and bypassing policy checks.
    fn inspect_step_checked(&self, step: &ResolvedActStep) -> TargetInspection {
        match self.inspect_step_target(step) {
            Some(info) => TargetInspection::Target(info),
            None => TargetInspection::NotApplicable,
        }
    }

    /// Executes `type_text`: UIA locates/verifies/reads back, Win32 emits segmented Unicode SendInput
    /// while checking both `control_epoch` and `disconnect` before every chunk.
    fn execute_type_text(
        &self,
        target: &ElementRef,
        text: &str,
        before: Option<&BeforeCondition>,
        expect: Option<&ExpectCondition>,
        control_epoch: u64,
        disconnect: &DisconnectSignal,
    ) -> TypeTextExecutionOutcome;

    /// Executes any resolved Phase 1A/1B action step. Defaults to delegating `TypeText` on `Element`
    /// to `execute_type_text` so existing Phase 1A backends remain 100% compatible without edits.
    fn execute_step(
        &self,
        step: &ResolvedActStep,
        control_epoch: u64,
        disconnect: &DisconnectSignal,
    ) -> StepExecutionOutcome {
        match step {
            ResolvedActStep::TypeText {
                target: ResolvedTarget::Element(element_ref),
                text,
                before,
                expect,
            } => {
                let has_expect_val = expect
                    .as_ref()
                    .and_then(|e| e.value_equals.as_ref())
                    .is_some();
                let res = self.execute_type_text(
                    element_ref,
                    text,
                    before.as_ref(),
                    expect.as_ref(),
                    control_epoch,
                    disconnect,
                );
                StepExecutionOutcome::from_type_text(res, has_expect_val)
            }
            other => StepExecutionOutcome::Unsupported {
                reason: format!(
                    "Action '{}' with target {:?} is not implemented by this backend.",
                    other.action_name(),
                    other.primary_target()
                ),
            },
        }
    }

    /// Immediately aborts any in-flight input and releases only keys/buttons pressed by AeroDesk.
    fn emergency_stop_and_release_keys(&self, new_epoch: u64);

    /// Attempts an in-place epoch transition (`old_epoch -> new_epoch`) for an already-approved live session
    /// without destroying the active input guard / glow overlay or re-prompting the user.
    /// Implementations MUST use non-blocking `try_lock`, release any AeroDesk-held keys, invalidate old
    /// snapshots/images, migrate input/fault callbacks to `new_epoch`, and return `true` ONLY when the live
    /// session was still active on `old_epoch` with zero takeover/fault/remote-hold. Defaults to `false`.
    fn rebind_epoch(&self, _old_epoch: u64, _new_epoch: u64) -> bool {
        false
    }

    /// Updates the lightweight edge glow indicator (must never block input/stop paths).
    fn set_glow_state(&self, state: GlowVisualState);

    /// Pushes lightweight session/task visual metadata (caller label, summary, preauthorization, disconnect signal)
    /// to the overlay host without blocking state locks.
    fn update_visual_banner(&self, _update: VisualBannerUpdate) {}

    /// Marks `epoch` as a clean normal completion right before `release` so the handoff toast can distinguish
    /// "已完成" from takeover/stop/error ("已停手"). All other exits conservatively show "已停手".
    fn mark_visual_release(&self, _epoch: u64) {}

    /// Notifies the OS backend when a higher-priority remote-control session (e.g. CatLink remote) holds or releases
    /// exclusive human desktop priority.
    fn set_remote_control_hold(&self, _active: bool, _reason: Option<&str>) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn with_probe_latches_true_across_clones_and_skips_reprobing() {
        let calls = Arc::new(AtomicUsize::new(0));
        let disconnected = Arc::new(AtomicBool::new(false));
        let c = Arc::clone(&calls);
        let d = Arc::clone(&disconnected);

        let sig = DisconnectSignal::with_probe(move || {
            c.fetch_add(1, Ordering::SeqCst);
            d.load(Ordering::SeqCst)
        });
        let cloned = sig.clone();

        assert!(!sig.is_triggered());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        disconnected.store(true, Ordering::SeqCst);
        assert!(sig.is_triggered());
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Latched true across clones: subsequent checks short-circuit without calling probe again.
        assert!(sig.is_triggered());
        assert!(cloned.is_triggered());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(format!("{sig:?}").contains("has_probe: true"));

        let plain = DisconnectSignal::new();
        assert!(!plain.is_triggered());
        plain.trigger();
        assert!(plain.is_triggered());
    }
}
