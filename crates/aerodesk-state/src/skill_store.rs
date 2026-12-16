use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use aerodesk_protocol::{
    normalize_executable_name, AuthorizationScope, DesktopSkill, SkillHint, SkillScopeTag,
    SkillStats, SkillStatus, MAX_SKILL_HISTORY_VERSIONS, SKILL_STALE_FAILURE_THRESHOLD,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::ledger::atomic_write_file;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SkillRecord {
    current: DesktopSkill,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    history: Vec<DesktopSkill>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSkillFile {
    version: u32,
    skills: BTreeMap<String, SkillRecord>,
}

/// Persistent structured experience/recipe store under `%LOCALAPPDATA%\AeroDesk\skills.json`.
/// Supports proactive low-budget recall inside `desktop_observe`/`desktop_windows`/`desktop_launch_app`,
/// versioned rollback (up to 16 versions), counter-example exclusion, and automatic demotion to `Stale`
/// after consecutive failures so outdated habits never mislead weaker models.
pub struct SkillStore {
    path: PathBuf,
    records: BTreeMap<String, SkillRecord>,
}

impl SkillStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        let records = if path.exists() {
            match fs::read(&path) {
                Ok(raw) if raw.is_empty() => BTreeMap::new(),
                Ok(raw) => match serde_json::from_slice::<PersistedSkillFile>(&raw) {
                    Ok(parsed) => parsed.skills,
                    Err(e) => {
                        let backup =
                            path.with_extension(format!("json.corrupt.{}", Utc::now().timestamp()));
                        let _ = fs::rename(&path, &backup);
                        eprintln!(
                            "[aerodesk] warning: corrupted skill store backed up to {:?} ({e}); falling back to builtin seeds",
                            backup
                        );
                        BTreeMap::new()
                    }
                },
                Err(e) => return Err(format!("failed to read skill store file: {e}")),
            }
        } else {
            BTreeMap::new()
        };

        let mut store = Self { path, records };
        store.ensure_builtin_general_seeds();
        Ok(store)
    }

    pub fn in_memory() -> Self {
        let path = std::env::temp_dir().join(format!(
            "aerodesk-skills-mem-{}-{}.json",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let mut store = Self {
            path,
            records: BTreeMap::new(),
        };
        store.ensure_builtin_general_seeds();
        store
    }

    /// Seeds strictly sanitized, generic UI interaction heuristics (no personal names/accounts)
    /// only when the store has never registered that `skill_id`. Does not write to disk until mutated.
    fn ensure_builtin_general_seeds(&mut self) {
        let seed_id = "web.model_speed_selector";
        if !self.records.contains_key(seed_id) {
            let seed = DesktopSkill {
                skill_id: seed_id.into(),
                version: 1,
                status: SkillStatus::Active,
                title: "网页模型与速度二级档位核验".into(),
                match_apps: vec!["chrome.exe".into(), "msedge.exe".into()],
                match_title_keywords: vec!["chatgpt".into()],
                applicable_scope: "在具备模型与推理强度/速度多级菜单的网页对话界面选择档位".into(),
                counter_examples: vec!["登录".into(), "login".into(), "验证".into(), "支付".into()],
                required_scope: SkillScopeTag::ReadOnly,
                requests_permission_expansion: false,
                summary_hint: "单闪电可能只为普通快速；先在模型菜单核准准确模型与强度(选最高/Max而非Pro)，再展开速度菜单实读到 Ultrafast 并以输入区双闪电与档位文案辅证生效后再发。".into(),
                steps: vec![
                    "打开顶部模型选择器，若当前列表无目标则检查「较早模型/更多模型」子菜单".into(),
                    "先核准目标模型名称与强度档位(确认选「最高」/Max而非Pro)".into(),
                    "再展开速度/闪电菜单实读到目标速度档位(如 Ultrafast)，切勿将单闪电普通「快速」误当目标档".into(),
                    "在输入区同时确认模型名、强度档位、双闪电/速度文案全部匹配且草稿为空后再输入发送".into(),
                ],
                checkpoints: vec![
                    "控件实读到目标速度档位(如速度 Ultrafast)且输入区同时显示目标模型、最高(Max)与双闪电辅证".into(),
                ],
                failure_fallback: "任一目标档位在页面上不存在时立即停手并汇报实际可见档位，绝不拿其他档位发送".into(),
                winter_binding: None,
                source_event_id: Some("verified_20261216_chrome_chatgpt".into()),
                stats: SkillStats {
                    success_count: 1,
                    failure_count: 0,
                    consecutive_failures: 0,
                    last_verified_at_utc: Some("2026-12-16T01:58:00Z".into()),
                    last_failure_note: None,
                },
            };
            self.records.insert(
                seed_id.into(),
                SkillRecord {
                    current: seed,
                    history: Vec::new(),
                },
            );
        }

        let transfer_seed_id = "desktop.clipboard_image_paste_send";
        if !self.records.contains_key(transfer_seed_id) {
            let seed = DesktopSkill {
                skill_id: transfer_seed_id.into(),
                version: 1,
                status: SkillStatus::Active,
                title: "聊天/传输窗粘贴剪贴板截图并确认发送".into(),
                match_apps: vec!["catlink.exe".into(), "qq.exe".into()],
                match_title_keywords: vec!["猫猫连线".into(), "catlink".into(), "文件传输助手".into()],
                applicable_scope: "通过剪贴板向已获准的聊天或文件传输窗口粘贴图片并发送".into(),
                counter_examples: vec!["登录".into(), "设置".into(), "支付".into()],
                required_scope: SkillScopeTag::DraftOnly,
                requests_permission_expansion: false,
                summary_hint: "先用 desktop_observe(view=\"image\", copy_to_clipboard=true) 或 desktop_zoom(copy_to_clipboard=true) 复制裁片，切入目标会话聚焦输入框按 Ctrl+V 待缩略图预览就绪；关闭预览后若输入框失焦，点回原对话输入框，重核标题和待发图后再优先点击界面发送按钮发出（发送快捷键依配置可为 Enter 或 Ctrl+Enter，不盲按）。".into(),
                steps: vec![
                    "对已核实的目标画面调用 desktop_observe(view=\"image\", copy_to_clipboard=true) 或 desktop_zoom(copy_to_clipboard=true)".into(),
                    "切至目标会话并核清收件人标题，聚焦输入框发送 Ctrl+V".into(),
                    "观察确认图片缩略图进入待发区；关闭预览后若输入框失焦，点回原对话输入框重核标题和待发图，再优先点击发送按钮并读回发送气泡".into(),
                ],
                checkpoints: vec![
                    "copied_to_clipboard=true 且粘贴后可见待发预览图，发送后界面出现新消息气泡".into(),
                ],
                failure_fallback: "若粘贴无预览则改用界面「发送图片」按钮或停手报告剪贴板状态".into(),
                winter_binding: None,
                source_event_id: Some("builtin_feature_guide_unverified".into()),
                stats: SkillStats {
                    success_count: 0,
                    failure_count: 0,
                    consecutive_failures: 0,
                    last_verified_at_utc: None,
                    last_failure_note: None,
                },
            };
            self.records.insert(
                transfer_seed_id.into(),
                SkillRecord {
                    current: seed,
                    history: Vec::new(),
                },
            );
        }

        let address_bar_seed_id = "web.address_bar_set_value";
        if !self.records.contains_key(address_bar_seed_id) {
            let seed = DesktopSkill {
                skill_id: address_bar_seed_id.into(),
                version: 1,
                status: SkillStatus::Active,
                title: "浏览器地址栏整段写入防自动补全".into(),
                match_apps: vec![
                    "chrome.exe".into(),
                    "msedge.exe".into(),
                    "brave.exe".into(),
                    "vivaldi.exe".into(),
                    "opera.exe".into(),
                    "chromium.exe".into(),
                ],
                match_title_keywords: Vec::new(),
                applicable_scope: "在具备可写地址栏（支持 set_value）的浏览器窗口输入网址导航"
                    .into(),
                counter_examples: vec![
                    "谁在使用 chrome".into(),
                    "who's using chrome".into(),
                    "支付".into(),
                    "付款".into(),
                ],
                required_scope: SkillScopeTag::DraftOnly,
                requests_permission_expansion: false,
                summary_hint: "地址栏会自动补全，先聚焦地址栏再整段 set_value + value_equals，核对实际网址完全匹配后再回车；有站点入口可直点。".into(),
                steps: vec![
                    "若页面已有明确站点快捷入口，优先直接点击进入".into(),
                    "需向浏览器地址栏写网址时，优先对地址栏控件执行 set_value 并配 value_equals 核对整段网址，避免逐字输入触发历史补全高亮".into(),
                    "确认地址栏实际网址无补全偏差后再按回车导航".into(),
                ],
                checkpoints: vec![
                    "set_value 后地址栏读回值与目标网址完全一致，无多余历史补全后缀".into(),
                ],
                failure_fallback: "若地址栏不支持 set_value 或读回与目标不符，先停手观察实际内容再调整，不盲按回车".into(),
                winter_binding: None,
                source_event_id: Some("builtin_feature_guide_unverified".into()),
                stats: SkillStats {
                    success_count: 0,
                    failure_count: 0,
                    consecutive_failures: 0,
                    last_verified_at_utc: None,
                    last_failure_note: None,
                },
            };
            self.records.insert(
                address_bar_seed_id.into(),
                SkillRecord {
                    current: seed,
                    history: Vec::new(),
                },
            );
        }
    }

    /// Proactively recalls up to `limit` compact `SkillHint` items for the live window `(app, title)`.
    /// Filters strictly by `Active` status, caller `AuthorizationScope`, `match_apps` / `match_title_keywords`,
    /// and skips any skill whose `counter_examples` hit the current window title.
    pub fn recall_hints(
        &self,
        app: &str,
        title: &str,
        scope: &AuthorizationScope,
        limit: usize,
    ) -> Vec<SkillHint> {
        self.recall_hints_for_context(app, title, scope, false, limit)
    }

    /// Context-aware proactive hint recall. Skills gated on verified editable browser address bars
    /// (such as `web.address_bar_set_value`) are surfaced ONLY when `has_editable_address_bar` is true.
    pub fn recall_hints_for_context(
        &self,
        app: &str,
        title: &str,
        scope: &AuthorizationScope,
        has_editable_address_bar: bool,
        limit: usize,
    ) -> Vec<SkillHint> {
        if limit == 0 {
            return Vec::new();
        }
        let norm_app = normalize_executable_name(app);
        let lower_title = title.to_lowercase();

        // Enforce Restricted.allowed_apps so proactive hints never suggest workflows for disallowed apps.
        if let AuthorizationScope::Restricted { allowed_apps, .. } = scope {
            if !allowed_apps.is_empty()
                && !allowed_apps
                    .iter()
                    .any(|allowed| normalize_executable_name(allowed) == norm_app)
            {
                return Vec::new();
            }
        }

        let mut scored: Vec<(u32, u32, &DesktopSkill)> = Vec::new();
        for rec in self.records.values() {
            let skill = &rec.current;
            if skill.status != SkillStatus::Active {
                continue;
            }
            if skill.skill_id == "web.address_bar_set_value" && !has_editable_address_bar {
                continue;
            }
            if !skill.required_scope.compatible_with(scope) {
                continue;
            }
            if skill.counter_examples.iter().any(|ex| {
                let needle = ex.trim().to_lowercase();
                !needle.is_empty() && lower_title.contains(&needle)
            }) {
                continue;
            }

            let app_matched = if skill.match_apps.is_empty() {
                false
            } else {
                skill
                    .match_apps
                    .iter()
                    .any(|a| normalize_executable_name(a) == norm_app)
            };
            let title_hits = skill
                .match_title_keywords
                .iter()
                .filter(|kw| {
                    let needle = kw.trim().to_lowercase();
                    !needle.is_empty() && lower_title.contains(&needle)
                })
                .count() as u32;

            // Require strict relevance:
            // - If both match_apps and match_title_keywords exist, app MUST match AND at least 1 title keyword matches
            //   (prevents Chrome ChatGPT tips from polluting unrelated Chrome pages like X or docs!).
            // - If only match_apps exists, app MUST match.
            // - If only match_title_keywords exists, at least 1 title keyword MUST match.
            let relevant = match (
                !skill.match_apps.is_empty(),
                !skill.match_title_keywords.is_empty(),
            ) {
                (true, true) => app_matched && title_hits > 0,
                (true, false) => app_matched,
                (false, true) => title_hits > 0,
                (false, false) => false,
            };
            if !relevant {
                continue;
            }

            let score = (if app_matched { 10 } else { 0 }) + title_hits * 5;
            scored.push((score, skill.stats.success_count, skill));
        }

        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.skill_id.cmp(&b.2.skill_id))
        });

        scored
            .into_iter()
            .take(limit)
            .map(|(_, _, s)| s.to_hint())
            .collect()
    }

    pub fn list_hints(
        &self,
        app_filter: Option<&str>,
        title_filter: Option<&str>,
        scope: &AuthorizationScope,
    ) -> Vec<SkillHint> {
        let app_norm = app_filter
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_executable_name);
        let title_lower = title_filter
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase);

        let mut out: Vec<&DesktopSkill> = self
            .records
            .values()
            .map(|r| &r.current)
            .filter(|s| s.required_scope.compatible_with(scope))
            .filter(|s| match scope {
                AuthorizationScope::Restricted { allowed_apps, .. } if !allowed_apps.is_empty() => {
                    s.match_apps.iter().any(|m| {
                        let nm = normalize_executable_name(m);
                        allowed_apps
                            .iter()
                            .any(|allowed| normalize_executable_name(allowed) == nm)
                    })
                }
                _ => true,
            })
            .filter(|s| match &app_norm {
                Some(a) => s
                    .match_apps
                    .iter()
                    .any(|m| normalize_executable_name(m) == *a),
                None => true,
            })
            .filter(|s| match &title_lower {
                Some(t) => {
                    s.title.to_lowercase().contains(t)
                        || s.summary_hint.to_lowercase().contains(t)
                        || s.skill_id.to_lowercase().contains(t)
                        || s.match_title_keywords.iter().any(|kw| {
                            t.contains(&kw.to_lowercase()) || kw.to_lowercase().contains(t)
                        })
                }
                None => true,
            })
            .collect();

        out.sort_by(|a, b| {
            let a_active = a.status == SkillStatus::Active;
            let b_active = b.status == SkillStatus::Active;
            b_active
                .cmp(&a_active)
                .then_with(|| b.stats.success_count.cmp(&a.stats.success_count))
                .then_with(|| a.skill_id.cmp(&b.skill_id))
        });
        out.into_iter()
            .take(24)
            .map(DesktopSkill::to_hint)
            .collect()
    }

    pub fn get(&self, skill_id: &str) -> Option<&DesktopSkill> {
        self.records.get(skill_id.trim()).map(|r| &r.current)
    }

    pub fn save(&mut self, mut skill: DesktopSkill, persist: bool) -> Result<DesktopSkill, String> {
        skill.validate()?;
        skill.skill_id = skill.skill_id.trim().to_string();
        skill.match_apps = skill
            .match_apps
            .into_iter()
            .map(|a| normalize_executable_name(&a))
            .filter(|a| !a.is_empty())
            .collect();
        skill.requests_permission_expansion = false;

        skill.stats = SkillStats::default();
        let mut history = Vec::new();
        if let Some(previous) = self.records.get(&skill.skill_id) {
            skill.version = previous
                .current
                .version
                .checked_add(1)
                .ok_or("经验版本号已耗尽")?;
            history.clone_from(&previous.history);
            history.push(previous.current.clone());
            if history.len() > MAX_SKILL_HISTORY_VERSIONS {
                history.drain(0..history.len() - MAX_SKILL_HISTORY_VERSIONS);
            }
        } else {
            skill.version = 1;
        }
        self.commit(
            SkillRecord {
                current: skill,
                history,
            },
            persist,
        )
    }

    pub fn mark(
        &mut self,
        skill_id: &str,
        success: bool,
        note: Option<String>,
        persist: bool,
    ) -> Result<DesktopSkill, String> {
        let Some(mut rec) = self.records.get(skill_id.trim()).cloned() else {
            return Err(format!("skill '{skill_id}' not found"));
        };
        let now = Utc::now().to_rfc3339();
        if success {
            rec.current.stats.success_count = rec.current.stats.success_count.saturating_add(1);
            rec.current.stats.consecutive_failures = 0;
            rec.current.stats.last_verified_at_utc = Some(now);
            rec.current.stats.last_failure_note = None;
            if rec.current.status == SkillStatus::Stale {
                rec.current.status = SkillStatus::Active;
            }
        } else {
            rec.current.stats.failure_count = rec.current.stats.failure_count.saturating_add(1);
            rec.current.stats.consecutive_failures =
                rec.current.stats.consecutive_failures.saturating_add(1);
            rec.current.stats.last_failure_note = note;
            if rec.current.stats.consecutive_failures >= SKILL_STALE_FAILURE_THRESHOLD {
                rec.current.status = SkillStatus::Stale;
            }
        }
        self.commit(rec, persist)
    }

    pub fn rollback(&mut self, skill_id: &str, persist: bool) -> Result<DesktopSkill, String> {
        let Some(mut rec) = self.records.get(skill_id.trim()).cloned() else {
            return Err(format!("skill '{skill_id}' not found"));
        };
        let Some(prev) = rec.history.pop() else {
            return Err(format!(
                "skill '{skill_id}' has no previous version to rollback"
            ));
        };
        rec.current = prev;
        self.commit(rec, persist)
    }

    fn commit(&mut self, record: SkillRecord, persist: bool) -> Result<DesktopSkill, String> {
        let saved = record.current.clone();
        let key = saved.skill_id.clone();
        if !persist {
            self.records.insert(key, record);
            return Ok(saved);
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create skill store directory: {e}"))?;
        }
        let mut payload = PersistedSkillFile {
            version: 1,
            skills: self.records.clone(),
        };
        payload.skills.insert(key, record);
        let bytes = serde_json::to_vec_pretty(&payload)
            .map_err(|e| format!("failed to serialize skill store: {e}"))?;
        atomic_write_file(&self.path, &bytes)?;
        self.records = payload.skills;
        Ok(saved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recall_matches_relevant_context_skips_unrelated_and_counter_examples() {
        let store = SkillStore::in_memory();
        let full = AuthorizationScope::default();
        let ro = AuthorizationScope::ReadOnly;

        // Chrome on ChatGPT recalls the model/speed hint
        let chatgpt = store.recall_hints("chrome.exe", "ChatGPT - Google Chrome", &ro, 3);
        assert_eq!(chatgpt.len(), 1);
        assert_eq!(chatgpt[0].skill_id, "web.model_speed_selector");

        // Chrome on unrelated page (X / docs) does NOT get polluted by ChatGPT tip
        let unrelated = store.recall_hints("chrome.exe", "Home / X - Google Chrome", &full, 3);
        assert!(unrelated.is_empty());

        // Counter-example ("登录") blocks recall even on matching app + keyword
        let login = store.recall_hints("chrome.exe", "ChatGPT 登录 - Google Chrome", &full, 3);
        assert!(login.is_empty());

        // CatLink transfer helper recalls clipboard paste tip in FullDesktop, but NOT in ReadOnly (DraftOnly scope)
        let catlink_full = store.recall_hints("CatLink.exe", "猫猫连线 · CatLink", &full, 3);
        assert_eq!(catlink_full.len(), 1);
        assert_eq!(
            catlink_full[0].skill_id,
            "desktop.clipboard_image_paste_send"
        );

        let catlink_ro = store.recall_hints("CatLink.exe", "猫猫连线 · CatLink", &ro, 3);
        assert!(catlink_ro.is_empty());

        // Browser address-bar set_value hint requires both verified editable address bar and writable scope
        let addr_ok = store.recall_hints_for_context(
            "chrome.exe",
            "新标签页 - Google Chrome",
            &full,
            true,
            3,
        );
        assert_eq!(addr_ok.len(), 1);
        assert_eq!(addr_ok[0].skill_id, "web.address_bar_set_value");
        assert!(addr_ok[0].summary_hint.contains("set_value"));
        assert!(addr_ok[0].summary_hint.contains("value_equals"));

        // Without editable address bar, in ReadOnly, on profile picker, or on non-browser -> NOT surfaced
        assert!(store
            .recall_hints_for_context("chrome.exe", "新标签页 - Google Chrome", &full, false, 3)
            .is_empty());
        assert!(store
            .recall_hints_for_context("chrome.exe", "新标签页 - Google Chrome", &ro, true, 3)
            .is_empty());
        assert!(store
            .recall_hints_for_context("chrome.exe", "谁在使用 Chrome?", &full, true, 3)
            .is_empty());
        assert!(store
            .recall_hints_for_context("notepad.exe", "无标题 - 记事本", &full, true, 3)
            .is_empty());
    }

    #[test]
    fn consecutive_failures_auto_demote_to_stale_and_rollback_restores_previous_version() {
        let mut store = SkillStore::in_memory();
        let full = AuthorizationScope::default();

        // Save v2 over v1
        let mut v2 = store.get("web.model_speed_selector").unwrap().clone();
        v2.summary_hint = "v2 实验提示".into();
        let saved = store.save(v2, false).unwrap();
        assert_eq!(saved.version, 2);

        // Two consecutive failures demote v2 to Stale and exclude it from auto-recall
        let after_one = store
            .mark(
                "web.model_speed_selector",
                false,
                Some("菜单变了".into()),
                false,
            )
            .unwrap();
        assert_eq!(after_one.status, SkillStatus::Active);

        let after_two = store
            .mark(
                "web.model_speed_selector",
                false,
                Some("连续失败".into()),
                false,
            )
            .unwrap();
        assert_eq!(after_two.status, SkillStatus::Stale);
        assert!(store
            .recall_hints("chrome.exe", "ChatGPT - Google Chrome", &full, 3)
            .is_empty());

        // Rollback restores v1 cleanly as Active
        let rolled = store.rollback("web.model_speed_selector", false).unwrap();
        assert_eq!(rolled.version, 1);
        assert_eq!(rolled.status, SkillStatus::Active);
        assert_eq!(
            store
                .recall_hints("chrome.exe", "ChatGPT - Google Chrome", &full, 3)
                .len(),
            1
        );
    }

    #[test]
    fn saving_an_edit_cannot_claim_it_was_verified_or_reactivate_a_stale_version_on_rollback() {
        let mut store = SkillStore::in_memory();
        let key = "web.model_speed_selector";
        let mut edit = store.get(key).unwrap().clone();
        assert!(edit.summary_hint.contains("Ultrafast"));
        assert!(edit.stats.last_verified_at_utc.is_some());
        assert_eq!(
            store
                .get("desktop.clipboard_image_paste_send")
                .unwrap()
                .stats
                .success_count,
            0
        );
        edit.summary_hint = "核对新菜单".into();
        let saved = store.save(edit.clone(), false).unwrap();
        assert_eq!(saved.stats.success_count, 0);
        assert!(saved.stats.last_verified_at_utc.is_none());
        let verified = store.mark(key, true, None, false).unwrap();
        assert_eq!(verified.stats.success_count, 1);
        assert!(verified.stats.last_verified_at_utc.is_some());
        for _ in 0..SKILL_STALE_FAILURE_THRESHOLD {
            store.mark(key, false, None, false).unwrap();
        }
        store.save(edit, false).unwrap();
        assert_eq!(
            store.rollback(key, false).unwrap().status,
            SkillStatus::Stale
        );
    }

    #[test]
    fn failed_save_mark_or_rollback_never_publishes_uncommitted_changes() {
        let mut store = SkillStore::in_memory();
        let key = "web.model_speed_selector";
        let original = store.get(key).unwrap().clone();
        let mut edit = original.clone();
        edit.summary_hint = "变更后的步骤".into();
        let dir =
            std::env::temp_dir().join(format!("aerodesk-skill-blocked-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let obstruction = dir.join("not-a-directory");
        fs::write(&obstruction, b"private test fixture").unwrap();
        store.path = obstruction.join("skills.json");
        assert!(store.save(edit.clone(), true).is_err());
        assert_eq!(store.get(key).unwrap(), &original);
        assert!(store
            .mark(key, false, Some("失败测试".into()), true)
            .is_err());
        assert_eq!(store.get(key).unwrap(), &original);
        let changed = store.save(edit, false).unwrap();
        assert!(store.rollback(key, true).is_err());
        assert_eq!(store.get(key).unwrap(), &changed);
        assert_eq!(store.rollback(key, false).unwrap(), original);
        fs::remove_file(obstruction).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn persists_and_reloads_atomically_on_disk() {
        let dir =
            std::env::temp_dir().join(format!("aerodesk-skill-test-{}", uuid::Uuid::new_v4()));
        let file = dir.join("skills.json");
        {
            let mut store = SkillStore::open(&file).unwrap();
            let custom = DesktopSkill {
                skill_id: "demo.custom_flow".into(),
                source_event_id: None,
                version: 1,
                status: SkillStatus::Active,
                title: "演示应用流程".into(),
                match_apps: vec!["DemoApp".into()],
                match_title_keywords: vec![],
                applicable_scope: "演示应用通用导航".into(),
                counter_examples: vec!["确认删除".into()],
                required_scope: SkillScopeTag::ReadOnly,
                requests_permission_expansion: false,
                summary_hint: "先点侧栏再核右侧标题".into(),
                steps: vec!["打开侧栏".into()],
                checkpoints: vec!["标题匹配".into()],
                failure_fallback: "停止回报".into(),
                winter_binding: None,
                stats: SkillStats::default(),
            };
            store.save(custom, true).unwrap();
        }
        let reloaded = SkillStore::open(&file).unwrap();
        let hints =
            reloaded.recall_hints("demoapp.exe", "主界面", &AuthorizationScope::ReadOnly, 3);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].skill_id, "demo.custom_flow");
        let _ = fs::remove_dir_all(&dir);
    }
}
