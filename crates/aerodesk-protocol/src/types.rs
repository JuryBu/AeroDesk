use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::caller::{AuthorizationScope, PublicOwnerSummary};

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
    StaleRef,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSummary {
    pub window_id: String,
    pub hwnd: u64,
    pub pid: u32,
    pub app: String,
    pub title: String,
    pub focused: bool,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObserveResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub elements: Vec<UiElementSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<ImagePayload>,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OperationTarget {
    Element {
        #[serde(rename = "ref")]
        element_ref: ElementRef,
    },
    ImagePoint(PixelPointTarget),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BeforeCondition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_equals: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ExpectCondition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_equals: Option<String>,
}

/// Phase 1A action step. Only implemented actions are exposed in schemas.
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActBatchRequest {
    pub operation_id: String,
    pub steps: Vec<ActStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<AuthorizationScope>,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlRequest {
    pub action: ControlAction,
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
        };
        let v = serde_json::to_value(&success).unwrap();
        assert_eq!(v["phase"], "succeeded");
        assert_eq!(v["effect"], "confirmed");
        assert_eq!(v["evidence"]["matched"], true);
    }
}
