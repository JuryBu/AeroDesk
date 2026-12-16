use serde::{Deserialize, Serialize};

use crate::caller::AuthorizationScope;
use crate::types::{ErrorCode, NextHint};

/// Maximum history versions retained per `skill_id` (aligned with winter `MAX_HISTORY_PER_CATEGORY = 16`).
pub const MAX_SKILL_HISTORY_VERSIONS: usize = 16;

/// Consecutive failures before an active skill is automatically downgraded to `Stale`.
pub const SKILL_STALE_FAILURE_THRESHOLD: u32 = 2;

/// Lifecycle state of a persisted desktop operation experience/recipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SkillStatus {
    #[default]
    Active,
    Draft,
    Stale,
    RolledBack,
}

/// Permission scope tag aligned with winter `TaskRecipe.required_scope` (`readonly` / `draft_only`)
/// plus local AeroDesk standard writes (`standard_write`). Never grants or expands privileges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SkillScopeTag {
    #[default]
    ReadOnly,
    DraftOnly,
    StandardWrite,
}

impl SkillScopeTag {
    pub fn as_winter_scope(self) -> &'static str {
        match self {
            SkillScopeTag::ReadOnly => "readonly",
            SkillScopeTag::DraftOnly => "draft_only",
            SkillScopeTag::StandardWrite => "standard_write",
        }
    }

    /// Returns whether this experience is safe to surface under the caller's active `AuthorizationScope`.
    pub fn compatible_with(self, scope: &AuthorizationScope) -> bool {
        match scope {
            AuthorizationScope::ReadOnly => matches!(self, SkillScopeTag::ReadOnly),
            AuthorizationScope::FullDesktopBlacklist { .. } => true,
            AuthorizationScope::Restricted {
                allow_write: false, ..
            } => matches!(self, SkillScopeTag::ReadOnly),
            AuthorizationScope::Restricted {
                allow_write: true, ..
            } => true,
        }
    }
}

/// Optional bi-directional provenance link to winter's `LearningRegistry` (`TaskRecipe`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WinterRecipeLink {
    pub entry_id: String,
    pub category_key: String,
    pub version: u64,
}

/// Verification and health statistics used to rank active skills and auto-demote broken ones.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SkillStats {
    #[serde(default)]
    pub success_count: u32,
    #[serde(default)]
    pub failure_count: u32,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at_utc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure_note: Option<String>,
}

/// Structured desktop operation experience / recipe persisted in `%LOCALAPPDATA%\AeroDesk\skills.json`.
/// Fields align 1:1 with winter `LearningEntry + LearningAsset::TaskRecipe` without modifying winter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopSkill {
    pub skill_id: String,
    #[serde(default = "default_skill_version")]
    pub version: u64,
    #[serde(default)]
    pub status: SkillStatus,
    pub title: String,
    /// Lowercase normalized executable names (e.g. `["chrome.exe", "msedge.exe"]`) for O(1) auto-recall.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub match_apps: Vec<String>,
    /// Optional window title keywords that boost relevance when auto-recalling (NEVER used for safety blocking).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub match_title_keywords: Vec<String>,
    /// Human-readable applicable context (mirrors `LearningEntry.applicable_scope`).
    pub applicable_scope: String,
    /// Explicit counter-examples / exclusion cues: if any matches current window title/context, auto-recall skips this skill.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub counter_examples: Vec<String>,
    #[serde(default)]
    pub required_scope: SkillScopeTag,
    /// Must always remain `false`; attempts to save `true` are rejected.
    #[serde(default)]
    pub requests_permission_expansion: bool,
    /// Compact one-line actionable tip (`<= 140` chars) proactively surfaced inside `desktop_observe`.
    pub summary_hint: String,
    /// Ordered human-readable guidance steps (mirrors `TaskRecipe.steps`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<String>,
    /// Objective checkpoints to verify before/after key transitions (mirrors `TaskRecipe.checkpoints`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checkpoints: Vec<String>,
    /// Safe recovery fallback when UI layout changes (mirrors `TaskRecipe.failure_fallback`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub failure_fallback: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winter_binding: Option<WinterRecipeLink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_event_id: Option<String>,
    #[serde(default)]
    pub stats: SkillStats,
}

fn default_skill_version() -> u64 {
    1
}

impl DesktopSkill {
    /// Canonical category key aligned with winter `LearningEntry.category_key`.
    pub fn category_key(&self) -> String {
        self.winter_binding
            .as_ref()
            .map(|w| w.category_key.clone())
            .filter(|k| !k.trim().is_empty())
            .unwrap_or_else(|| format!("skill:{}", self.skill_id.trim()))
    }

    /// Projects this verified experience into a winter-compatible `LearningEntry` / `TaskRecipe` JSON view
    /// without coupling to winter crates or turning natural-language steps into raw scripts.
    pub fn to_winter_learning_entry_json(&self) -> serde_json::Value {
        serde_json::json!({
            "entry_id": self
                .winter_binding
                .as_ref()
                .map(|w| w.entry_id.as_str())
                .unwrap_or(self.skill_id.as_str()),
            "category_key": self.category_key(),
            "domain": "TaskRecipe",
            "version": self.version,
            "source_event_id": self.source_event_id.as_deref().unwrap_or("aerodesk_verified"),
            "applicable_scope": self.applicable_scope,
            "counter_examples": self.counter_examples,
            "requests_permission_expansion": false,
            "active": self.status == SkillStatus::Active,
            "asset": {
                "TaskRecipe": {
                    "steps": self.steps,
                    "checkpoints": self.checkpoints,
                    "failure_fallback": self.failure_fallback,
                    "required_scope": self.required_scope.as_winter_scope(),
                }
            }
        })
    }

    pub fn to_hint(&self) -> SkillHint {
        SkillHint {
            skill_id: self.skill_id.clone(),
            version: self.version,
            title: self.title.clone(),
            summary_hint: self.summary_hint.clone(),
            checkpoint: self.checkpoints.first().cloned(),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        let id = self.skill_id.trim();
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(
                "skill_id must be 1..=64 ASCII alphanumeric/dot/underscore/hyphen characters."
                    .into(),
            );
        }
        if self.title.trim().is_empty() || self.title.chars().count() > 64 {
            return Err("skill title must be 1..=64 characters.".into());
        }
        if self.summary_hint.trim().is_empty() || self.summary_hint.chars().count() > 160 {
            return Err("summary_hint must be 1..=160 characters.".into());
        }
        if self.applicable_scope.trim().is_empty() {
            return Err("applicable_scope cannot be empty.".into());
        }
        if self.requests_permission_expansion {
            return Err("skills must never request permission expansion.".into());
        }
        // Strictly require non-empty match_apps to prevent global wildcard pollution across unrelated windows.
        if self.match_apps.iter().all(|a| a.trim().is_empty()) {
            return Err(
                "skill must specify at least one non-empty match_apps executable trigger.".into(),
            );
        }
        if self.counter_examples.iter().any(|c| c.trim().is_empty()) {
            return Err("counter_examples cannot contain blank strings.".into());
        }
        Ok(())
    }
}

/// Ultra-compact proactive hint automatically injected into `desktop_observe` / `desktop_windows` /
/// `desktop_launch_app` when an active verified skill matches the live window (and avoids counter-examples).
/// Carries one objective `checkpoint` anchor so weaker models discard stale guidance immediately if UI changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillHint {
    pub skill_id: String,
    pub version: u64,
    pub title: String,
    pub summary_hint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillAction {
    List,
    Get,
    Save,
    Mark,
    Rollback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillRequest {
    pub action: SkillAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<DesktopSkill>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Optional authoritative scope forwarded by host/bridge to enforce ReadOnly/Restricted filtering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<AuthorizationScope>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillResult {
    pub ok: bool,
    pub action: SkillAction,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<SkillHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<DesktopSkill>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<NextHint>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_skill() -> DesktopSkill {
        DesktopSkill {
            skill_id: "web.model_speed_selector".into(),
            version: 1,
            status: SkillStatus::Active,
            title: "网页模型与速度二级档位核验".into(),
            match_apps: vec!["chrome.exe".into(), "msedge.exe".into()],
            match_title_keywords: vec!["chatgpt".into()],
            applicable_scope: "在支持模型与推理速度双层选择的网页聊天界面切换档位".into(),
            counter_examples: vec!["登录".into(), "验证".into(), "支付".into()],
            required_scope: SkillScopeTag::ReadOnly,
            requests_permission_expansion: false,
            summary_hint: "闪电图标可能是普通快速；选完模型后须再核速度二级菜单并确认输入区双闪电与档位文案生效。".into(),
            steps: vec![
                "先核对顶部模型菜单并展开子菜单选中目标模型".into(),
                "再点速度/闪电入口核对具体速度档位名称".into(),
            ],
            checkpoints: vec!["输入区标签与控件读回同时显示目标模型与速度档位".into()],
            failure_fallback: "若未见到目标档位则停止发送并回报当前实际可见档位".into(),
            winter_binding: None,
            source_event_id: None,
            stats: SkillStats::default(),
        }
    }

    #[test]
    fn validates_skill_and_rejects_permission_expansion() {
        let valid = sample_skill();
        assert!(valid.validate().is_ok());
        assert_eq!(valid.required_scope.as_winter_scope(), "readonly");
        assert_eq!(valid.category_key(), "skill:web.model_speed_selector");
        assert!(valid
            .required_scope
            .compatible_with(&AuthorizationScope::ReadOnly));
        assert!(valid
            .required_scope
            .compatible_with(&AuthorizationScope::Restricted {
                allow_write: false,
                owner_preauthorized: false,
                allowed_apps: vec!["chrome.exe".into()],
                allowed_critical_actions: Vec::new(),
            }));
        assert!(!SkillScopeTag::DraftOnly.compatible_with(&AuthorizationScope::Restricted {
            allow_write: false,
            owner_preauthorized: false,
            allowed_apps: vec!["chrome.exe".into()],
            allowed_critical_actions: Vec::new(),
        }));
        assert!(SkillScopeTag::DraftOnly.compatible_with(&AuthorizationScope::Restricted {
            allow_write: true,
            owner_preauthorized: false,
            allowed_apps: vec!["chrome.exe".into()],
            allowed_critical_actions: Vec::new(),
        }));
        let winter_view = valid.to_winter_learning_entry_json();
        assert_eq!(winter_view["domain"], "TaskRecipe");
        assert_eq!(winter_view["requests_permission_expansion"], false);
        assert_eq!(winter_view["asset"]["TaskRecipe"]["required_scope"], "readonly");

        let mut expanded = valid.clone();
        expanded.requests_permission_expansion = true;
        assert!(expanded.validate().is_err());

        let mut wildcard = valid.clone();
        wildcard.match_apps.clear();
        assert!(wildcard.validate().is_err());

        let mut blank_ce = valid.clone();
        blank_ce.counter_examples.push("   ".into());
        assert!(blank_ce.validate().is_err());

        let hint_json = serde_json::to_string(&valid.to_hint()).unwrap();
        assert!(
            hint_json.len() <= 380,
            "compact hint should stay tiny in UTF-8 JSON, got {} bytes",
            hint_json.len()
        );
    }
}
