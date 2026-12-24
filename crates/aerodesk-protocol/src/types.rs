use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::caller::{AuthorizationScope, CriticalActionKind, PublicOwnerSummary};
use crate::skill::SkillHint;

/// Lifecycle phase of a mutating desktop operation (aligned with docs/03).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionPhase {
    Prepared,
    Submitted,
    Succeeded,
    Failed,
    Cancelled,
    Unknown,
}

/// Actual verified effect on the desktop target (strictly distinct from input emission).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionEffect {
    None,
    Partial,
    Confirmed,
    Unverified,
}

/// Standardized machine-readable error/stop codes (aligned with docs/03).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Busy,
    UserControl,
    SessionPaused,
    UserDeclined,
    ApprovalUnavailable,
    StaleRef,
    ValueMismatch,
    AmbiguousTarget,
    OutcomeUnknown,
    OperationConflict,
    HardForbidden,
    ScopeDenied,
    ConfirmationRequired,
    DaemonOffline,
    MutexUnavailable,
    ProtocolError,
    InvalidParams,
    NotOwner,
    InternalError,
}

/// Actionable recovery hint for callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NextHint {
    ObserveAfterResume,
    InspectTarget,
    WaitOwner,
    Reobserve,
    Disambiguate,
    HandoffToUser,
    StartDaemon,
    CheckOperationDiff,
    FixRequest,
    ConfirmCriticalStep,
}

/// Strongly typed `@<snapshot_id>:<element_id>` reference (e.g. `@s8:e2`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ElementRef {
    pub snapshot_id: String,
    pub element_id: String,
}

impl ElementRef {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let rest = trimmed
            .strip_prefix('@')
            .ok_or_else(|| format!("element ref must start with '@': {raw}"))?;
        let (snap, elem) = rest
            .split_once(':')
            .ok_or_else(|| format!("element ref must be '@<snapshot_id>:<element_id>': {raw}"))?;
        if snap.is_empty() || elem.is_empty() {
            return Err(format!("element ref has empty segment: {raw}"));
        }
        Ok(Self {
            snapshot_id: snap.to_string(),
            element_id: elem.to_string(),
        })
    }

    pub fn format_ref(&self) -> String {
        format!("@{}:{}", self.snapshot_id, self.element_id)
    }
}

impl Serialize for ElementRef {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.format_ref())
    }
}

impl<'de> Deserialize<'de> for ElementRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        ElementRef::parse(&raw).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ObserveView {
    #[default]
    Auto,
    Image,
    Tree,
    /// Captures both a bounded overview image and a brief interactive UIA tree under one shared snapshot_id.
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DetailLevel {
    Brief,
    #[default]
    Normal,
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ObserveRequest {
    #[serde(default)]
    pub view: ObserveView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    /// Optional crop region `[left, top, width, height]` relative to target image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<[i32; 4]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    #[serde(default)]
    pub detail: DetailLevel,
    #[serde(default)]
    pub ocr: bool,
    /// Optional overview image max long-edge in pixels (`320..=2560`; `None` uses backend default 1280).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_edge: Option<u32>,
    /// When true (only allowed outside ReadOnly scope and when capturing an image/region),
    /// copies the captured image directly to the Windows clipboard for zero-dialog paste workflows.
    #[serde(default)]
    pub copy_to_clipboard: bool,
    /// Optional authoritative scope forwarded by host/bridge (never widened by model args).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<AuthorizationScope>,
    /// Optional short conversation display label for confirmation & status UI ONLY.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_label: Option<String>,
    /// Optional per-session mode requested when starting a new session (`normal` | `turbo`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<crate::SessionMode>,
}

/// Objective target process/window facts inspected right before write execution.
/// Window title is carried for diagnostics only and NEVER used for naive keyword blocking.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TargetContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default)]
    pub is_elevated: bool,
    #[serde(default)]
    pub is_live_payment_action: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_title: Option<String>,
}

/// Objective critical-action descriptor detected on the actual target right before execution.
/// Never trusted from model self-approval; inspected from the live target/app state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CriticalActionIntent {
    pub kind: CriticalActionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient_or_target: Option<String>,
    pub action_label: String,
    /// Clean human-readable summary shown in confirmation UI (never appends raw SHA-256 hex).
    pub summary: String,
    /// Optional exact internal content/draft digest bound into server-side `content_hash`
    /// without polluting user-facing `summary`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_payload: Option<String>,
}

/// Combined live target facts inspected before executing a step.
/// Keeps `TargetContext` fields stable for Phase 1A callers while adding Phase 1B critical-step metadata.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StepTargetInfo {
    pub context: TargetContext,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub critical_action: Option<CriticalActionIntent>,
}

/// Server-bound confirmation prompt returned when a batch stops right before an unauthorized
/// irreversible critical step (`code = confirmation_required`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmationPrompt {
    pub operation_id: String,
    pub stopped_at: usize,
    pub action: String,
    pub kind: CriticalActionKind,
    pub target_summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient_or_target: Option<String>,
    pub content_summary: String,
    /// SHA-256 binding exact target + action + recipient + content so post-approval tampering is rejected.
    pub content_hash: String,
    pub expires_at_utc: String,
}

impl ConfirmationPrompt {
    /// Computes the server-bound SHA-256 digest locking target + action + recipient + summary
    /// (+ optional exact `binding_payload`) so post-approval target/content swapping is rejected
    /// without stuffing raw hashes into the user-facing summary string.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_content_hash(
        operation_id: &str,
        stopped_at: usize,
        action: &str,
        kind: CriticalActionKind,
        target_summary: &str,
        recipient_or_target: Option<&str>,
        content_summary: &str,
        binding_payload: Option<&str>,
    ) -> String {
        let canonical = serde_json::to_vec(&(
            operation_id,
            stopped_at,
            action,
            kind,
            target_summary,
            recipient_or_target,
            content_summary,
            binding_payload,
        ))
        .unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(&canonical);
        hex::encode(hasher.finalize())
    }
}

/// Area of the Windows shell taskbar/tray where an item lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrayArea {
    Tray,
    TrayOverflow,
    Taskbar,
}

/// Concise shell tray/taskbar item with exact physical icon bounds for tiny-target interaction and wake-up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellTrayItem {
    /// Stable opaque handle usable in `focus(window_id)` only when bound to a verified non-Explorer target.
    pub item_id: String,
    pub area: TrayArea,
    pub name: String,
    /// Exact physical pixel rect `[left, top, width, height]` of the icon button.
    pub bounds: [i32; 4],
    /// For `tray_overflow` items, exact physical rect of the notification chevron `^` button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chevron_bounds: Option<[i32; 4]>,
    /// Verified executable basename when uniquely linked to a live non-Explorer process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// Verified hidden main window id when the app retains a hidden top-level window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_window_id: Option<String>,
    /// True only when uniquely bound to a verified live non-Explorer target wakeable via `focus(window_id=item_id)`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wakeable: bool,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// Request for `desktop_windows` to enumerate candidate top-level windows without guessing duplicates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WindowsRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// When true, also include taskbar/tray icons (when false, tray items are still included if `query` matches).
    #[serde(default)]
    pub include_tray: bool,
    /// Optional authoritative scope forwarded by host/bridge for ReadOnly/Restricted hint filtering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<AuthorizationScope>,
    /// Optional short conversation display label for confirmation & status UI ONLY.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_label: Option<String>,
    /// Optional per-session mode requested when starting a new session (`normal` | `turbo`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<crate::SessionMode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WindowsResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<WindowSummary>,
    /// Matching system tray / overflow tray / taskbar entries (omitted when empty to save context).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tray_items: Vec<ShellTrayItem>,
    /// Total matched tray items before display compaction (omitted when 0).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub tray_total: u32,
    /// Number of matched tray items omitted by display compaction (omitted when 0).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub tray_omitted: u32,
    /// Number of matched windows omitted by display cap (omitted when 0).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub windows_omitted: u32,
    /// Proactively recalled verified experience hints matching returned windows (omitted when empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_hints: Vec<SkillHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<PublicOwnerSummary>,
}

/// Request for `desktop_zoom`: crops an existing cached frame by `snapshot_id` + `[left, top, width, height]`.
/// Never silently swaps in a newer frame when the original snapshot expired or epoch changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ZoomRequest {
    pub snapshot_id: String,
    pub region: [i32; 4],
    #[serde(default)]
    pub detail: DetailLevel,
    #[serde(default)]
    pub ocr: bool,
    /// When true (disallowed in ReadOnly scope), copies the cropped original-resolution frame to the clipboard.
    #[serde(default)]
    pub copy_to_clipboard: bool,
    /// Optional authoritative scope forwarded by host/bridge (never widened by model args).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<AuthorizationScope>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ZoomResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<ImagePayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr_text: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub copied_to_clipboard: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<PublicOwnerSummary>,
}

fn default_true() -> bool {
    true
}

/// Request for `desktop_launch_app`: opens or reuses a system-resolved application or document entry
/// and verifies an actual usable window appears (process spawn alone never counts as ready).
/// `operation_id` is mandatory so disconnect recovery never bypasses idempotent ledger registration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchAppRequest {
    pub operation_id: String,
    pub app: String,
    /// Optional ordinary document file path (never arbitrary command-line flags).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<String>,
    #[serde(default = "default_true")]
    pub reuse_existing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<AuthorizationScope>,
    /// Optional lightweight first-frame observation attached after verified window launch/reuse
    /// (excluded from idempotent request fingerprint).
    #[serde(default)]
    pub post_observe: PostObserveMode,
    /// Optional short conversation display label for confirmation & status UI ONLY
    /// (excluded from idempotent request fingerprint).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_label: Option<String>,
    /// Optional per-session mode requested when starting a new session (`normal` | `turbo`;
    /// excluded from idempotent request fingerprint).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<crate::SessionMode>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaunchAppResult {
    pub ok: bool,
    pub phase: ActionPhase,
    pub effect: ActionEffect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowSummary>,
    #[serde(default)]
    pub reused: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_hints: Vec<SkillHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<PublicOwnerSummary>,
    /// Optional lightweight post-launch observation of the verified target window (stripped from ledger).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_observe: Option<PostObserveSnapshot>,
}

impl LaunchAppRequest {
    /// Deterministic SHA-256 fingerprint for idempotent launch tracking when `operation_id` is supplied.
    pub fn request_fingerprint(&self) -> String {
        let effective_scope = self.scope.clone().unwrap_or_default();
        let canonical = serde_json::to_vec(&(
            "desktop_launch_app",
            self.app.trim(),
            self.document.as_deref(),
            self.reuse_existing,
            &effective_scope,
        ))
        .unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(&canonical);
        hex::encode(hasher.finalize())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSummary {
    pub window_id: String,
    pub hwnd: u64,
    pub pid: u32,
    pub app: String,
    pub title: String,
    pub focused: bool,
    /// True for topmost non-activating floating tool windows (cannot be focused to foreground;
    /// observe or click directly using its explicit `window_id`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub non_activating: bool,
    /// Bounding rect in virtual-desktop physical pixels `[left, top, width, height]`.
    pub bounds: [i32; 4],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiElementSummary {
    #[serde(rename = "ref")]
    pub element_ref: ElementRef,
    pub role: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_preview: Option<String>,
    #[serde(default)]
    pub editable: bool,
    #[serde(default)]
    pub focused: bool,
    /// Omitted when enabled (`None` or `Some(true)`), emitted as `false` for disabled controls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aria_role: Option<String>,
    /// True when UIA InvokePattern is verified available on this control (omitted when unknown/false).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invokable: Option<bool>,
    pub bounds: [i32; 4],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImagePayload {
    pub image_id: String,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    /// Virtual-desktop physical pixel origin `(left, top)` corresponding to image `(0, 0)`.
    pub virtual_origin: [i32; 2],
    /// Physical pixels per image pixel `[scale_x, scale_y]`.
    pub scale: [f64; 2],
    /// Base64-encoded image bytes (emitted as MCP image content block, never duplicated into structured text).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub data_base64: String,
}

impl ImagePayload {
    /// Maps an image-relative `(x, y)` coordinate into virtual-desktop physical pixel coordinates,
    /// accurately supporting negative multi-monitor origins and per-axis scaling.
    pub fn map_image_point_to_screen(&self, x: i32, y: i32) -> Result<[i32; 2], String> {
        if x < 0 || y < 0 || (x as u32) >= self.width || (y as u32) >= self.height {
            return Err(format!(
                "point ({x}, {y}) is outside image '{}' bounds {}x{}",
                self.image_id, self.width, self.height
            ));
        }
        if !self.scale[0].is_finite()
            || !self.scale[1].is_finite()
            || self.scale[0] <= 0.0
            || self.scale[1] <= 0.0
        {
            return Err(format!(
                "image '{}' has invalid scale [{}, {}]",
                self.image_id, self.scale[0], self.scale[1]
            ));
        }
        let sx = (self.virtual_origin[0] as f64 + x as f64 * self.scale[0]).round() as i32;
        let sy = (self.virtual_origin[1] as f64 + y as f64 * self.scale[1]).round() as i32;
        Ok([sx, sy])
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ObserveResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowSummary>,
    /// Extracted active web URL when observing Chromium/Edge browsers (omitted for non-browsers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub elements: Vec<UiElementSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<ImagePayload>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub copied_to_clipboard: bool,
    /// Proactively recalled verified experience hints matching this window/context (omitted when empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_hints: Vec<SkillHint>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<PublicOwnerSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelPointTarget {
    pub image_id: String,
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

fn default_click_count() -> u8 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OperationTarget {
    Element {
        #[serde(rename = "ref")]
        element_ref: ElementRef,
    },
    ImagePoint(PixelPointTarget),
    Window {
        #[serde(alias = "item_id")]
        window_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BeforeCondition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_equals: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_contains: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_focused: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_selected: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ExpectCondition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_equals: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_contains: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_focused: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_selected: Option<bool>,
}

/// Accepts either `{"ref": "@s8:e2"}` (uniform docs/03 target object) or shorthand `"@s8:e2"`.
fn deserialize_element_ref_flexible<'de, D>(deserializer: D) -> Result<ElementRef, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum FlexElementRef {
        Obj {
            #[serde(rename = "ref")]
            element_ref: ElementRef,
        },
        Str(ElementRef),
    }
    match FlexElementRef::deserialize(deserializer)? {
        FlexElementRef::Obj { element_ref } | FlexElementRef::Str(element_ref) => Ok(element_ref),
    }
}

/// Action step variants across Phase 1A + Phase 1B.
/// MCP `tools/list` dynamically exposes only the subset advertised by the running daemon's `capabilities`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ActStep {
    TypeText {
        target: OperationTarget,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<BeforeCondition>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<ExpectCondition>,
    },
    /// Bring a known window or tray item to the foreground and verify activation (never steals back after user takeover).
    Focus {
        #[serde(alias = "item_id")]
        window_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<ExpectCondition>,
    },
    /// Click a verified element or epoch-bound image point.
    /// When `prefer_control` is true on an element target, backend may attempt non-focus-stealing control invoke,
    /// but MUST NEVER silently fall back to a mouse click if control outcome is uncertain or failed.
    Click {
        target: OperationTarget,
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_click_count")]
        count: u8,
        #[serde(default)]
        prefer_control: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<BeforeCondition>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<ExpectCondition>,
    },
    /// Send a keyboard chord (rejecting forbidden OS/emergency chords regardless of key order).
    Hotkey {
        keys: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<OperationTarget>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<BeforeCondition>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<ExpectCondition>,
    },
    /// Scroll vertically and/or horizontally at an optional target or current cursor position.
    Scroll {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<OperationTarget>,
        #[serde(default)]
        delta_x: i32,
        #[serde(default)]
        delta_y: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<BeforeCondition>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<ExpectCondition>,
    },
    /// Segmented drag between two targets, checking epoch/takeover/disconnect before every segment.
    Drag {
        from: OperationTarget,
        to: OperationTarget,
        #[serde(default)]
        button: MouseButton,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        steps: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<BeforeCondition>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<ExpectCondition>,
    },
    /// Explicit UIA InvokePattern (never falls back to mouse click on failure/uncertainty).
    Invoke {
        #[serde(deserialize_with = "deserialize_element_ref_flexible")]
        target: ElementRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<BeforeCondition>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<ExpectCondition>,
    },
    /// Explicit UIA ValuePattern::SetValue (never falls back to SendInput on failure/uncertainty).
    SetValue {
        #[serde(deserialize_with = "deserialize_element_ref_flexible")]
        target: ElementRef,
        value: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<BeforeCondition>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<ExpectCondition>,
    },
    /// Explicit UIA SelectionItemPattern::Select (never falls back to mouse click on failure/uncertainty).
    Select {
        #[serde(deserialize_with = "deserialize_element_ref_flexible")]
        target: ElementRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<BeforeCondition>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<ExpectCondition>,
    },
}

impl ActStep {
    pub fn action_name(&self) -> &'static str {
        match self {
            ActStep::TypeText { .. } => "type_text",
            ActStep::Focus { .. } => "focus",
            ActStep::Click { .. } => "click",
            ActStep::Hotkey { .. } => "hotkey",
            ActStep::Scroll { .. } => "scroll",
            ActStep::Drag { .. } => "drag",
            ActStep::Invoke { .. } => "invoke",
            ActStep::SetValue { .. } => "set_value",
            ActStep::Select { .. } => "select",
        }
    }
}

/// Optional lightweight observation attached directly to an `ActBatchResult` or `LaunchAppResult`
/// to cut follow-up round-trips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PostObserveMode {
    #[default]
    None,
    Auto,
    Tree,
    Image,
    Both,
}

/// Compact live snapshot attached to `ActBatchResult` when `post_observe` is requested.
/// Always stripped before persisting `ActBatchResult` into the idempotent operation ledger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PostObserveSnapshot {
    pub snapshot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub elements: Vec<UiElementSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<ImagePayload>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_hints: Vec<SkillHint>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActBatchRequest {
    pub operation_id: String,
    pub steps: Vec<ActStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<AuthorizationScope>,
    /// Optional post-action lightweight observation mode (excluded from idempotent request fingerprint).
    #[serde(default)]
    pub post_observe: PostObserveMode,
    /// Optional short conversation display label for confirmation & status UI ONLY
    /// (excluded from idempotent request fingerprint).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_label: Option<String>,
    /// Optional per-session mode requested when starting a new session (`normal` | `turbo`;
    /// excluded from idempotent request fingerprint).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<crate::SessionMode>,
}

impl ActBatchRequest {
    /// Computes a deterministic SHA-256 digest of the business payload (steps + normalized effective scope)
    /// without storing plaintext in ledger. Changing scope on the same operation_id triggers `operation_conflict`,
    /// while `scope: None` and `scope: Some(default)` share the same canonical fingerprint.
    pub fn request_fingerprint(&self) -> String {
        let effective_scope = self.scope.clone().unwrap_or_default();
        let canonical = serde_json::to_vec(&(&self.steps, &effective_scope)).unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(&canonical);
        hex::encode(hasher.finalize())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Evidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_prefix_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActBatchResult {
    pub ok: bool,
    pub operation_id: String,
    pub phase: ActionPhase,
    pub effect: ActionEffect,
    /// Number of consecutively verified completed steps from step 1.
    pub completed: usize,
    /// 1-based step index where execution stopped when not fully succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_at: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<PublicOwnerSummary>,
    /// Number of times real write execution was actually initiated for this operation_id (must be <= 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_attempts: Option<u32>,
    /// Populated when `code == Some(ErrorCode::ConfirmationRequired)` right before an unauthorized critical step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<ConfirmationPrompt>,
    /// Optional compact post-action snapshot when requested via `ActBatchRequest.post_observe`.
    /// Never persisted into `ledger.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_observe: Option<PostObserveSnapshot>,
}

impl ActBatchResult {
    /// Returns a clone with ephemeral `post_observe` removed for compact ledger persistence.
    pub fn without_post_observe(&self) -> Self {
        let mut stripped = self.clone();
        stripped.post_observe = None;
        stripped
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct StatusRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationRecordSummary {
    pub operation_id: String,
    pub phase: ActionPhase,
    pub effect: ActionEffect,
    pub updated_at_utc: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusResult {
    pub ok: bool,
    pub online: bool,
    pub version: u32,
    pub ocr_available: bool,
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<PublicOwnerSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<ActBatchResult>,
    /// Unresolved operation IDs belonging solely to the querying caller.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_operations: Vec<OperationRecordSummary>,
    /// Whether the querying owner may immediately call `desktop_control(action="resume")` in-place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_resume: Option<bool>,
    /// Structured pause reason when session is paused (e.g. `"unknown_in_flight"`, `"owner_pause"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextHint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlAction {
    Pause,
    Resume,
    Stop,
    Release,
    /// Internal daemon-control-channel handshake declaring an active higher-priority remote-control session.
    /// NEVER exposed in MCP `tools/list`.
    RemoteHold,
    /// Internal daemon-control-channel handshake releasing remote-control priority hold.
    /// NEVER auto-resumes prior AI sessions; NEVER exposed in MCP `tools/list`.
    RemoteRelease,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlRequest {
    pub action: ControlAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlResult {
    pub ok: bool,
    pub action: ControlAction,
    pub state: String,
    pub control_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<PublicOwnerSummary>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_serializes_element_ref() {
        let parsed = ElementRef::parse("@s8:e2").expect("valid ref");
        assert_eq!(parsed.snapshot_id, "s8");
        assert_eq!(parsed.element_id, "e2");
        assert_eq!(serde_json::to_string(&parsed).unwrap(), "\"@s8:e2\"");
        assert!(ElementRef::parse("s8:e2").is_err());
        assert!(ElementRef::parse("@:e2").is_err());
    }

    #[test]
    fn deserializes_docs03_first_example_batch() {
        let raw = r#"{
            "operation_id": "draft-17",
            "steps": [
                {
                    "action": "type_text",
                    "target": {"ref": "@s8:e2"},
                    "before": {"value_equals": ""},
                    "text": "春天来了",
                    "expect": {"value_equals": "春天来了"}
                }
            ]
        }"#;
        let req: ActBatchRequest = serde_json::from_str(raw).expect("valid batch");
        assert_eq!(req.operation_id, "draft-17");
        assert_eq!(req.steps.len(), 1);
        assert_eq!(req.request_fingerprint().len(), 64);

        let mut changed_scope = req.clone();
        changed_scope.scope = Some(AuthorizationScope::ReadOnly);
        assert_ne!(req.request_fingerprint(), changed_scope.request_fingerprint());

        let mut explicit_default = req.clone();
        explicit_default.scope = Some(AuthorizationScope::default());
        assert_eq!(req.request_fingerprint(), explicit_default.request_fingerprint());

        let mut with_post_obs = req.clone();
        with_post_obs.post_observe = PostObserveMode::Auto;
        assert_eq!(
            req.request_fingerprint(),
            with_post_obs.request_fingerprint(),
            "post_observe must never alter idempotent request fingerprint"
        );
        assert_eq!(
            serde_json::to_string(&ErrorCode::ValueMismatch).unwrap(),
            "\"value_mismatch\""
        );
    }

    #[test]
    fn serializes_docs03_three_outcomes_cleanly() {
        let success = ActBatchResult {
            ok: true,
            operation_id: "draft-17".into(),
            phase: ActionPhase::Succeeded,
            effect: ActionEffect::Confirmed,
            completed: 1,
            stopped_at: None,
            code: None,
            evidence: Some(Evidence {
                check: Some("value_equals".into()),
                matched: Some(true),
                verified_prefix_chars: None,
                note: None,
            }),
            next: None,
            message: None,
            owner: None,
            execution_attempts: Some(1),
            confirmation: None,
            post_observe: Some(PostObserveSnapshot {
                snapshot_id: "s9".into(),
                ..Default::default()
            }),
        };
        let v = serde_json::to_value(&success).unwrap();
        assert_eq!(v["phase"], "succeeded");
        assert_eq!(v["effect"], "confirmed");
        assert_eq!(v["evidence"]["matched"], true);
        assert_eq!(v["post_observe"]["snapshot_id"], "s9");
        let stripped = success.without_post_observe();
        assert!(stripped.post_observe.is_none());
        assert!(serde_json::to_value(&stripped).unwrap().get("post_observe").is_none());
    }

    #[test]
    fn phase1b_steps_image_mapping_and_hotkey_checks() {
        use crate::caller::{AuthorizedCriticalGrant, CriticalActionKind};
        use crate::constants::is_hard_forbidden_hotkey;

        // Docs/03 negative multi-monitor zoom coordinate mapping
        let img = ImagePayload {
            image_id: "crop3".into(),
            mime_type: "image/png".into(),
            width: 200,
            height: 120,
            virtual_origin: [-400, 80],
            scale: [1.0, 1.0],
            data_base64: String::new(),
        };
        assert_eq!(img.map_image_point_to_screen(60, 20).unwrap(), [-340, 100]);
        assert!(img.map_image_point_to_screen(200, 20).is_err());

        // Permuted system/emergency hotkeys are caught regardless of key order or alias
        assert!(is_hard_forbidden_hotkey(&[
            "Del".into(),
            "Alt".into(),
            "Control".into()
        ]));
        assert!(is_hard_forbidden_hotkey(&[
            "Escape".into(),
            "Shift".into(),
            "Alt".into(),
            "Ctrl".into()
        ]));
        assert!(!is_hard_forbidden_hotkey(&["Ctrl".into(), "S".into()]));

        // Authorized critical grants match exact recipient with zero secret ceremonies
        let scope = AuthorizationScope::full_desktop_with_grants(vec![AuthorizedCriticalGrant {
            action_kind: CriticalActionKind::SendMessage,
            recipient_or_target: Some("Alice".into()),
            app: Some("mock_inbox.exe".into()),
        }]);
        assert!(scope.allows_critical_action(
            CriticalActionKind::SendMessage,
            Some("alice"),
            Some("mock_inbox.exe")
        ));
        assert!(!scope.allows_critical_action(
            CriticalActionKind::SendMessage,
            Some("Bob"),
            Some("mock_inbox.exe")
        ));
        assert!(!AuthorizationScope::ReadOnly.allows_critical_action(
            CriticalActionKind::SendMessage,
            Some("Alice"),
            Some("mock_inbox.exe")
        ));

        // Phase 1B JSON roundtrip for click, focus, hotkey, scroll, drag, invoke, set_value, select
        let batch_raw = r#"{
            "operation_id": "op-1b-1",
            "steps": [
                {"action": "focus", "window_id": "w2", "expect": {"window_focused": "w2"}},
                {"action": "click", "target": {"image_id": "crop3", "x": 60, "y": 20}, "button": "left", "count": 1},
                {"action": "hotkey", "keys": ["Ctrl", "A"]},
                {"action": "scroll", "delta_y": -240},
                {"action": "drag", "from": {"image_id": "crop3", "x": 10, "y": 10}, "to": {"image_id": "crop3", "x": 50, "y": 50}, "steps": 6},
                {"action": "invoke", "target": {"ref": "@s8:e5"}},
                {"action": "set_value", "target": "@s8:e2", "value": "草稿内容"},
                {"action": "select", "target": {"ref": "@s8:e9"}}
            ]
        }"#;
        let parsed: ActBatchRequest = serde_json::from_str(batch_raw).expect("valid 1B batch");
        assert_eq!(parsed.steps.len(), 8);
    }

    #[test]
    fn preserves_semantic_empty_draft_and_false_while_omitting_empty_tray_items() {
        let empty_draft = UiElementSummary {
            element_ref: ElementRef::parse("@s1:e1").unwrap(),
            role: "Group".into(),
            name: "测试培训群".into(),
            value_preview: Some(String::new()),
            editable: true,
            focused: true,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [10, 20, 300, 80],
        };
        let unread_elem = UiElementSummary {
            value_preview: None,
            editable: false,
            focused: false,
            ..empty_draft.clone()
        };
        let v_empty = serde_json::to_value(&empty_draft).unwrap();
        let v_unread = serde_json::to_value(&unread_elem).unwrap();
        assert_eq!(v_empty["value_preview"], "");
        assert!(v_unread.get("value_preview").is_none());
        assert!(v_empty.get("invokable").is_none());
        assert_eq!(v_unread["editable"], false);
        assert_eq!(v_unread["focused"], false);

        let no_tray = WindowsResult {
            ok: true,
            windows: Vec::new(),
            tray_items: Vec::new(),
            tray_total: 0,
            tray_omitted: 0,
            windows_omitted: 0,
            skill_hints: Vec::new(),
            control_epoch: Some(1),
            code: None,
            message: None,
            next: None,
            owner: None,
        };
        let v_no_tray = serde_json::to_value(&no_tray).unwrap();
        assert!(v_no_tray.get("tray_items").is_none());
        assert!(v_no_tray.get("tray_total").is_none());
        assert!(v_no_tray.get("tray_omitted").is_none());
        assert!(v_no_tray.get("windows_omitted").is_none());

        let with_tray = WindowsResult {
            tray_items: vec![ShellTrayItem {
                item_id: "tray:user:0:qq".into(),
                area: TrayArea::Tray,
                name: "QQ".into(),
                bounds: [2188, 1540, 36, 60],
                chevron_bounds: None,
                app: Some("QQ.exe".into()),
                hidden_window_id: None,
                wakeable: true,
            }],
            tray_total: 1,
            ..no_tray
        };
        let v_tray = serde_json::to_value(&with_tray).unwrap();
        assert_eq!(v_tray["tray_items"][0]["area"], "tray");
        assert_eq!(v_tray["tray_items"][0]["wakeable"], true);
        assert_eq!(v_tray["tray_total"], 1);
        assert!(v_tray["tray_items"][0].get("chevron_bounds").is_none());
    }

    #[test]
    fn focus_and_window_target_accept_item_id_alias_and_reject_dual_field_conflict() {
        let focus_via_alias: ActStep =
            serde_json::from_str(r#"{"action":"focus","item_id":"tray_overflow:0:demo"}"#)
                .expect("focus accepts item_id alias");
        assert_eq!(
            focus_via_alias,
            ActStep::Focus {
                window_id: "tray_overflow:0:demo".into(),
                expect: None,
            }
        );

        let dual_focus: Result<ActStep, _> = serde_json::from_str(
            r#"{"action":"focus","window_id":"w_1","item_id":"tray_overflow:0:demo"}"#,
        );
        assert!(
            dual_focus.is_err(),
            "focus must reject conflicting window_id + item_id"
        );

        let target_via_alias: OperationTarget =
            serde_json::from_str(r#"{"item_id":"tray:user:0:demo"}"#)
                .expect("window target accepts item_id alias");
        assert_eq!(
            target_via_alias,
            OperationTarget::Window {
                window_id: "tray:user:0:demo".into()
            }
        );

        let dual_target: Result<OperationTarget, _> =
            serde_json::from_str(r#"{"window_id":"w_1","item_id":"tray:user:0:demo"}"#);
        assert!(
            dual_target.is_err(),
            "OperationTarget::Window must reject conflicting window_id + item_id"
        );
    }
}
