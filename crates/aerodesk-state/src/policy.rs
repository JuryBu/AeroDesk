use aerodesk_protocol::{
    is_hard_forbidden_hotkey, is_hard_forbidden_process_name, normalize_executable_name,
    AuthorizationScope, ConfirmationPrompt, CriticalActionIntent, ErrorCode, NextHint,
    ResolvedActStep, SessionMode, StepTargetInfo, TargetContext,
};
use chrono::{Duration, Utc};

/// Default confirmation prompt validity window (seconds).
const DEFAULT_CONFIRMATION_TTL_SECS: i64 = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    /// Proceed immediately with zero extra confirmation popups.
    Allow,
    /// Denied due to narrowed scope or hard-forbidden safety baseline.
    Deny {
        code: ErrorCode,
        next: NextHint,
        reason: String,
    },
    /// Stop right before an unauthorized irreversible critical step and return a server-bound confirmation prompt.
    RequireConfirmation {
        prompt: ConfirmationPrompt,
        reason: String,
    },
}

/// Minimal common-sense safety gate (strictly blacklist-based, never a whitelist or title-substring blocker).
#[derive(Debug, Clone, Default)]
pub struct MinimalPolicy {
    /// Host IDE or self PIDs protected against accidental self-destruction on writes.
    protected_pids: Vec<u32>,
}

impl MinimalPolicy {
    pub fn new(protected_pids: Vec<u32>) -> Self {
        Self { protected_pids }
    }

    /// Evaluates scope-only write permission before touching desktop ownership.
    pub fn evaluate_scope_write(&self, scope: &AuthorizationScope) -> PolicyDecision {
        match scope {
            AuthorizationScope::ReadOnly => PolicyDecision::Deny {
                code: ErrorCode::ScopeDenied,
                next: NextHint::FixRequest,
                reason: "Current task scope is read-only; write actions are not permitted.".into(),
            },
            AuthorizationScope::Restricted {
                allow_write: false, ..
            } => PolicyDecision::Deny {
                code: ErrorCode::ScopeDenied,
                next: NextHint::FixRequest,
                reason: "Current restricted scope does not permit write actions.".into(),
            },
            AuthorizationScope::FullDesktopBlacklist { .. }
            | AuthorizationScope::Restricted {
                allow_write: true, ..
            } => PolicyDecision::Allow,
        }
    }

    /// Evaluates launching/reusing an application window under scope and hard-forbidden boundaries.
    /// ReadOnly / write-disabled scopes are strictly denied (never bypassed by fallback paths).
    pub fn evaluate_launch_for_caller(
        &self,
        scope: &AuthorizationScope,
        caller_host: &str,
        app: &str,
    ) -> PolicyDecision {
        if let deny @ PolicyDecision::Deny { .. } = self.evaluate_scope_write(scope) {
            return deny;
        }
        let target = TargetContext {
            process_name: Some(app.to_string()),
            ..Default::default()
        };
        if let deny @ PolicyDecision::Deny { .. } =
            self.evaluate_write_for_caller(scope, caller_host, &target)
        {
            return deny;
        }
        if let AuthorizationScope::Restricted { allowed_apps, .. } = scope {
            if !allowed_apps.is_empty() {
                let app_norm = normalize_executable_name(app);
                let matched = allowed_apps
                    .iter()
                    .any(|a| normalize_executable_name(a) == app_norm);
                if !matched {
                    return PolicyDecision::Deny {
                        code: ErrorCode::ScopeDenied,
                        next: NextHint::FixRequest,
                        reason: format!(
                            "Application '{app_norm}' is outside the narrowed restricted scope."
                        ),
                    };
                }
            }
        }
        PolicyDecision::Allow
    }

    /// Full Phase 1B step evaluation combining:
    /// 1. Scope write check & restricted app check (ReadOnly can never be bypassed);
    /// 2. Hard-forbidden system hotkeys (order-independent);
    /// 3. Minimal hard-forbidden targets (password managers, AV/security, UAC/elevated, destructive tools,
    ///    self-host write protection, live payments — NEVER overridden by grants or confirmations);
    /// 4. Anti-safety-addiction critical-action gate:
    ///    - Ordinary apps, reading payment docs, or editing drafts -> Allow (0 popups);
    ///    - Critical action already covered by `scope.allows_critical_action(...)` -> Allow (0 extra popups);
    ///    - Unauthorized / out-of-scope critical action (wrong recipient, permanent delete, upload) ->
    ///      RequireConfirmation bound to operation_id, step index, target, action, recipient, and SHA-256 content_hash.
    pub fn evaluate_step_for_caller(
        &self,
        operation_id: &str,
        step_num: usize,
        scope: &AuthorizationScope,
        caller_host: &str,
        step: &ResolvedActStep,
        target_info: Option<&StepTargetInfo>,
    ) -> PolicyDecision {
        self.evaluate_step_for_caller_in_mode(
            operation_id,
            step_num,
            scope,
            caller_host,
            step,
            target_info,
            SessionMode::Normal,
            false,
        )
    }

    /// Evaluates a resolved step with explicit per-session mode and host-scope provenance.
    /// `SessionMode::Turbo` skips ONLY ordinary critical-action confirmation when NO explicit host
    /// scope was provided (`!has_explicit_scope`, default unrestricted blacklist mode). It NEVER
    /// bypasses hard-forbidden targets/hotkeys, self-host write protection, or explicit host scopes.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_step_for_caller_in_mode(
        &self,
        operation_id: &str,
        step_num: usize,
        scope: &AuthorizationScope,
        caller_host: &str,
        step: &ResolvedActStep,
        target_info: Option<&StepTargetInfo>,
        session_mode: SessionMode,
        has_explicit_scope: bool,
    ) -> PolicyDecision {
        if let deny @ PolicyDecision::Deny { .. } = self.evaluate_scope_write(scope) {
            return deny;
        }

        if let ResolvedActStep::Hotkey { keys, .. } = step {
            if is_hard_forbidden_hotkey(keys) {
                return PolicyDecision::Deny {
                    code: ErrorCode::HardForbidden,
                    next: NextHint::HandoffToUser,
                    reason: format!(
                        "Hotkey chord '{}' is hard-forbidden to protect system security and emergency stop.",
                        keys.join("+")
                    ),
                };
            }
        }

        if let AuthorizationScope::Restricted { allowed_apps, .. } = scope {
            if !allowed_apps.is_empty() {
                let proc_norm = target_info
                    .and_then(|i| i.context.process_name.as_deref())
                    .map(normalize_executable_name)
                    .filter(|s| !s.is_empty());
                match proc_norm {
                    Some(p) => {
                        let matched = allowed_apps
                            .iter()
                            .any(|a| normalize_executable_name(a) == p);
                        if !matched {
                            return PolicyDecision::Deny {
                                code: ErrorCode::ScopeDenied,
                                next: NextHint::FixRequest,
                                reason: format!(
                                    "Target process '{p}' is outside the narrowed restricted scope."
                                ),
                            };
                        }
                    }
                    None => {
                        return PolicyDecision::Deny {
                            code: ErrorCode::ScopeDenied,
                            next: NextHint::Reobserve,
                            reason: "Target process identity could not be verified under an app-restricted scope; refusing blind write.".into(),
                        };
                    }
                }
            }
        }

        if let Some(info) = target_info {
            if let deny @ PolicyDecision::Deny { .. } =
                self.evaluate_write_for_caller(scope, caller_host, &info.context)
            {
                return deny;
            }

            if let Some(critical) = info.critical_action.as_ref() {
                let turbo_skips_ordinary_confirmation = session_mode == SessionMode::Turbo
                    && !has_explicit_scope
                    && matches!(
                        scope,
                        AuthorizationScope::FullDesktopBlacklist {
                            owner_preauthorized: true,
                            allowed_critical_actions,
                        } if allowed_critical_actions.is_empty()
                    );
                let app_basename = info
                    .context
                    .process_name
                    .as_deref()
                    .map(normalize_executable_name);
                if turbo_skips_ordinary_confirmation
                    || scope.allows_critical_action(
                        critical.kind,
                        critical.recipient_or_target.as_deref(),
                        app_basename.as_deref(),
                    )
                {
                    return PolicyDecision::Allow;
                }
                return self.build_confirmation_decision(operation_id, step_num, step, critical);
            }
        }

        PolicyDecision::Allow
    }

    fn build_confirmation_decision(
        &self,
        operation_id: &str,
        step_num: usize,
        step: &ResolvedActStep,
        critical: &CriticalActionIntent,
    ) -> PolicyDecision {
        let target_summary = step
            .primary_target()
            .map(|t| t.hint_label())
            .unwrap_or_else(|| "foreground".into());
        let action = step.action_name().to_string();
        let content_summary = format!(
            "{} | {} | {}",
            critical.action_label,
            critical.summary,
            step.summary_payload()
        );
        let content_hash = ConfirmationPrompt::compute_content_hash(
            operation_id,
            step_num,
            &action,
            critical.kind,
            &target_summary,
            critical.recipient_or_target.as_deref(),
            &content_summary,
            critical.binding_payload.as_deref(),
        );
        let expires_at_utc = (Utc::now() + Duration::seconds(DEFAULT_CONFIRMATION_TTL_SECS)).to_rfc3339();
        let prompt = ConfirmationPrompt {
            operation_id: operation_id.to_string(),
            stopped_at: step_num,
            action,
            kind: critical.kind,
            target_summary,
            recipient_or_target: critical.recipient_or_target.clone(),
            content_summary,
            content_hash,
            expires_at_utc,
        };
        PolicyDecision::RequireConfirmation {
            reason: format!(
                "Step {step_num} reaches an unauthorized irreversible action ({}); stopping before execution for single-point confirmation.",
                critical.action_label
            ),
            prompt,
        }
    }

    /// Evaluates whether a write step is allowed for a specific caller host under the task scope,
    /// minimal hard-ban list, and self-host write protection (blocks writing into the caller's own IDE
    /// executable while permitting observing/interacting with other agents).
    pub fn evaluate_write_for_caller(
        &self,
        scope: &AuthorizationScope,
        caller_host: &str,
        target: &TargetContext,
    ) -> PolicyDecision {
        if let deny @ PolicyDecision::Deny { .. } = self.evaluate_write(scope, target) {
            return deny;
        }

        if let Some(proc_name) = target.process_name.as_deref() {
            let basename = normalize_executable_name(proc_name);
            let self_host_exe = match caller_host.trim().to_ascii_lowercase().as_str() {
                "antigravity" => Some("antigravity.exe"),
                "codex" => Some("codex.exe"),
                "claude" | "claude-code" | "cc" => Some("claude.exe"),
                "windsurf" | "wsf" | "devin" => Some("windsurf.exe"),
                _ => None,
            };
            if self_host_exe == Some(basename.as_str()) {
                return PolicyDecision::Deny {
                    code: ErrorCode::HardForbidden,
                    next: NextHint::HandoffToUser,
                    reason: format!(
                        "Refusing write into caller's own host window ('{basename}') to prevent self-termination; read-only observation remains allowed."
                    ),
                };
            }
        }

        PolicyDecision::Allow
    }

    /// Evaluates whether a write step is allowed under the task scope and minimal hard-ban list.
    ///
    /// Core guarantees:
    /// - Never blocks ordinary documents or unknown applications (no app whitelist, no title substring ban).
    /// - Never injects secondary confirmation popups when scope already authorizes writing.
    /// - Respects narrowed `ReadOnly` scopes using distinct `ScopeDenied` code.
    pub fn evaluate_write(
        &self,
        scope: &AuthorizationScope,
        target: &TargetContext,
    ) -> PolicyDecision {
        if let deny @ PolicyDecision::Deny { .. } = self.evaluate_scope_write(scope) {
            return deny;
        }

        if target.is_elevated {
            return PolicyDecision::Deny {
                code: ErrorCode::HardForbidden,
                next: NextHint::HandoffToUser,
                reason: "Target window is elevated (UAC/higher integrity); please handle directly."
                    .into(),
            };
        }

        if target.is_live_payment_action {
            return PolicyDecision::Deny {
                code: ErrorCode::HardForbidden,
                next: NextHint::HandoffToUser,
                reason: "Live payment or fund transfer must be completed directly by the user."
                    .into(),
            };
        }

        if let Some(pid) = target.pid {
            if self.protected_pids.contains(&pid) {
                return PolicyDecision::Deny {
                    code: ErrorCode::HardForbidden,
                    next: NextHint::HandoffToUser,
                    reason: "Target belongs to a protected host process; skipping to avoid self-termination.".into(),
                };
            }
        }

        if let Some(proc_name) = target.process_name.as_deref() {
            if is_hard_forbidden_process_name(proc_name) {
                let basename = normalize_executable_name(proc_name);
                return PolicyDecision::Deny {
                    code: ErrorCode::HardForbidden,
                    next: NextHint::HandoffToUser,
                    reason: format!(
                        "Process '{basename}' is on the minimal hard-forbidden list; please operate it directly."
                    ),
                };
            }
        }

        PolicyDecision::Allow
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_blocks_payment_documentation_by_window_title() {
        let policy = MinimalPolicy::default();
        let ctx = TargetContext {
            process_name: Some(r"C:\Windows\System32\notepad.exe".into()),
            window_title: Some("支付功能说明.md - 记事本".into()),
            is_elevated: false,
            is_live_payment_action: false,
            pid: Some(1234),
        };
        assert_eq!(
            policy.evaluate_write(&AuthorizationScope::default(), &ctx),
            PolicyDecision::Allow
        );
    }

    #[test]
    fn allows_unseen_third_party_apps_without_whitelist() {
        let policy = MinimalPolicy::default();
        let ctx = TargetContext {
            process_name: Some("unknown_campus_portal_client.exe".into()),
            window_title: Some("课程系统草稿".into()),
            ..Default::default()
        };
        assert_eq!(
            policy.evaluate_write(&AuthorizationScope::default(), &ctx),
            PolicyDecision::Allow
        );
    }

    #[test]
    fn blocks_full_path_hard_bans_and_distinguishes_scope_denied() {
        let policy = MinimalPolicy::new(vec![9999]);
        let scope = AuthorizationScope::default();

        // Full path password manager is normalized to basename and caught
        let pm = TargetContext {
            process_name: Some(r"C:\Program Files\KeePassXC\KeePassXC.exe".into()),
            ..Default::default()
        };
        assert!(matches!(
            policy.evaluate_write(&scope, &pm),
            PolicyDecision::Deny {
                code: ErrorCode::HardForbidden,
                next: NextHint::HandoffToUser,
                ..
            }
        ));

        // Protected PID
        let self_pid = TargetContext {
            process_name: Some("custom_ide.exe".into()),
            pid: Some(9999),
            ..Default::default()
        };
        assert!(matches!(
            policy.evaluate_write(&scope, &self_pid),
            PolicyDecision::Deny {
                code: ErrorCode::HardForbidden,
                ..
            }
        ));

        // Live payment action
        let pay = TargetContext {
            process_name: Some("chrome.exe".into()),
            is_live_payment_action: true,
            ..Default::default()
        };
        assert!(matches!(
            policy.evaluate_write(&scope, &pay),
            PolicyDecision::Deny {
                code: ErrorCode::HardForbidden,
                ..
            }
        ));

        // Other agent windows are NOT blanket-banned by process name (only self-host writes & protected_pids guard self-destruction)
        let agy_win = TargetContext {
            process_name: Some("antigravity.exe".into()),
            pid: Some(4321),
            ..Default::default()
        };
        assert_eq!(policy.evaluate_write(&scope, &agy_win), PolicyDecision::Allow);
        // Caller writing into its OWN host window is blocked to prevent self-destruction
        assert!(matches!(
            policy.evaluate_write_for_caller(&scope, "antigravity", &agy_win),
            PolicyDecision::Deny {
                code: ErrorCode::HardForbidden,
                next: NextHint::HandoffToUser,
                ..
            }
        ));
        // Another caller (e.g. Winter or Codex) operating on Antigravity is allowed
        assert_eq!(
            policy.evaluate_write_for_caller(&scope, "winter", &agy_win),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate_write_for_caller(&scope, "codex", &agy_win),
            PolicyDecision::Allow
        );
        // Windsurf / WSF / Devin self-host write protection
        let wsf_win = TargetContext {
            process_name: Some("Windsurf.exe".into()),
            pid: Some(4322),
            ..Default::default()
        };
        for host in ["windsurf", "wsf", "devin"] {
            assert!(matches!(
                policy.evaluate_write_for_caller(&scope, host, &wsf_win),
                PolicyDecision::Deny {
                    code: ErrorCode::HardForbidden,
                    next: NextHint::HandoffToUser,
                    ..
                }
            ));
        }
        assert_eq!(
            policy.evaluate_write_for_caller(&scope, "antigravity", &wsf_win),
            PolicyDecision::Allow
        );

        // ReadOnly scope returns distinct ScopeDenied (not HardForbidden)
        let notepad = TargetContext {
            process_name: Some("notepad.exe".into()),
            ..Default::default()
        };
        assert!(matches!(
            policy.evaluate_write(&AuthorizationScope::ReadOnly, &notepad),
            PolicyDecision::Deny {
                code: ErrorCode::ScopeDenied,
                next: NextHint::FixRequest,
                ..
            }
        ));
    }

    #[test]
    fn authorized_critical_scope_allows_repeated_sends_with_zero_popups_while_stopping_wrong_recipient() {
        use aerodesk_protocol::{
            AuthorizedCriticalGrant, CriticalActionKind, ElementRef, ResolvedTarget,
        };

        let policy = MinimalPolicy::default();
        let winter_scope = AuthorizationScope::full_desktop_with_grants(vec![
            AuthorizedCriticalGrant {
                action_kind: CriticalActionKind::SendMessage,
                recipient_or_target: Some("Alice".into()),
                app: Some("mock_inbox.exe".into()),
            },
        ]);

        let click_send = ResolvedActStep::Click {
            target: ResolvedTarget::Element(ElementRef::parse("@s1:e_send").unwrap()),
            button: aerodesk_protocol::MouseButton::Left,
            count: 1,
            prefer_control: true,
            before: None,
            expect: None,
        };

        // 1. Authorized recipient "Alice": ZERO extra popups across repeated invocations
        let to_alice = StepTargetInfo {
            context: TargetContext {
                process_name: Some("mock_inbox.exe".into()),
                window_title: Some("模拟收件箱 - Alice".into()),
                ..Default::default()
            },
            critical_action: Some(CriticalActionIntent {
                kind: CriticalActionKind::SendMessage,
                recipient_or_target: Some("Alice".into()),
                action_label: "发送消息给 Alice".into(),
                summary: "明天见".into(),
                binding_payload: Some("draft:len=3".into()),
            }),
        };
        for i in 1..=3 {
            assert_eq!(
                policy.evaluate_step_for_caller(
                    &format!("op-alice-{i}"),
                    1,
                    &winter_scope,
                    "winter",
                    &click_send,
                    Some(&to_alice)
                ),
                PolicyDecision::Allow,
                "authorized send #{i} to Alice must proceed with 0 confirmation popups"
            );
        }

        // 2. Wrong / unauthorized recipient "Bob": stops right before step with bound confirmation prompt
        let to_bob = StepTargetInfo {
            context: TargetContext {
                process_name: Some("mock_inbox.exe".into()),
                window_title: Some("模拟收件箱 - Bob".into()),
                ..Default::default()
            },
            critical_action: Some(CriticalActionIntent {
                kind: CriticalActionKind::SendMessage,
                recipient_or_target: Some("Bob".into()),
                action_label: "发送消息给 Bob".into(),
                summary: "误发内容".into(),
                binding_payload: Some("draft:bob-secret-hash".into()),
            }),
        };
        match policy.evaluate_step_for_caller(
            "op-bob-1",
            2,
            &winter_scope,
            "winter",
            &click_send,
            Some(&to_bob),
        ) {
            PolicyDecision::RequireConfirmation { prompt, .. } => {
                assert_eq!(prompt.operation_id, "op-bob-1");
                assert_eq!(prompt.stopped_at, 2);
                assert_eq!(prompt.recipient_or_target.as_deref(), Some("Bob"));
                assert_eq!(prompt.content_hash.len(), 64);
            }
            other => panic!("expected RequireConfirmation for Bob, got {other:?}"),
        }

        // 3. Live payment button is ALWAYS HardForbidden even if preauthorized
        let cashier = StepTargetInfo {
            context: TargetContext {
                process_name: Some("mock_cashier.exe".into()),
                window_title: Some("模拟收银台".into()),
                is_live_payment_action: true,
                ..Default::default()
            },
            critical_action: None,
        };
        assert!(matches!(
            policy.evaluate_step_for_caller(
                "op-pay",
                1,
                &winter_scope,
                "winter",
                &click_send,
                Some(&cashier)
            ),
            PolicyDecision::Deny {
                code: ErrorCode::HardForbidden,
                next: NextHint::HandoffToUser,
                ..
            }
        ));

        // 4. ReadOnly blocks both launch_app and step writes
        assert!(matches!(
            policy.evaluate_launch_for_caller(&AuthorizationScope::ReadOnly, "winter", "notepad.exe"),
            PolicyDecision::Deny {
                code: ErrorCode::ScopeDenied,
                ..
            }
        ));
    }

    #[test]
    fn turbo_skips_ordinary_critical_confirmation_only_without_explicit_scope_and_keeps_hard_bans() {
        use aerodesk_protocol::{CriticalActionKind, ElementRef, ResolvedTarget};

        let policy = MinimalPolicy::new(vec![7777]);
        let default_scope = AuthorizationScope::default();
        let click_send = ResolvedActStep::Click {
            target: ResolvedTarget::Element(ElementRef::parse("@s1:e_send").unwrap()),
            button: aerodesk_protocol::MouseButton::Left,
            count: 1,
            prefer_control: true,
            before: None,
            expect: None,
        };
        let send_info = StepTargetInfo {
            context: TargetContext {
                process_name: Some("qq.exe".into()),
                window_title: Some("好友聊天".into()),
                ..Default::default()
            },
            critical_action: Some(CriticalActionIntent {
                kind: CriticalActionKind::SendMessage,
                recipient_or_target: Some("好友".into()),
                action_label: "发送消息".into(),
                summary: "晚安".into(),
                binding_payload: Some("len=2".into()),
            }),
        };

        // 1. Normal mode stops for confirmation
        assert!(matches!(
            policy.evaluate_step_for_caller_in_mode(
                "op-n1",
                1,
                &default_scope,
                "antigravity",
                &click_send,
                Some(&send_info),
                SessionMode::Normal,
                false,
            ),
            PolicyDecision::RequireConfirmation { .. }
        ));

        // 2. Turbo mode WITHOUT explicit host scope allows ordinary SendMessage
        assert_eq!(
            policy.evaluate_step_for_caller_in_mode(
                "op-t1",
                1,
                &default_scope,
                "antigravity",
                &click_send,
                Some(&send_info),
                SessionMode::Turbo,
                false,
            ),
            PolicyDecision::Allow
        );

        // 3. Explicit host scope (even an empty-grant FullDesktopBlacklist from --scope-file) MUST NOT be bypassed by Turbo
        assert!(matches!(
            policy.evaluate_step_for_caller_in_mode(
                "op-t-explicit",
                1,
                &default_scope,
                "antigravity",
                &click_send,
                Some(&send_info),
                SessionMode::Turbo,
                true,
            ),
            PolicyDecision::RequireConfirmation { .. }
        ));

        // 4. Restricted / ReadOnly scopes are NEVER bypassed by Turbo
        let restricted = AuthorizationScope::Restricted {
            allow_write: true,
            owner_preauthorized: true,
            allowed_apps: vec!["qq.exe".into()],
            allowed_critical_actions: Vec::new(),
        };
        assert!(matches!(
            policy.evaluate_step_for_caller_in_mode(
                "op-t-rest",
                1,
                &restricted,
                "antigravity",
                &click_send,
                Some(&send_info),
                SessionMode::Turbo,
                true,
            ),
            PolicyDecision::RequireConfirmation { .. }
        ));
        assert!(matches!(
            policy.evaluate_step_for_caller_in_mode(
                "op-t-ro",
                1,
                &AuthorizationScope::ReadOnly,
                "antigravity",
                &click_send,
                Some(&send_info),
                SessionMode::Turbo,
                true,
            ),
            PolicyDecision::Deny {
                code: ErrorCode::ScopeDenied,
                ..
            }
        ));

        // 5. ALL hard-forbidden boundaries stay strictly enforced in Turbo mode
        let hard_cases = [
            StepTargetInfo {
                context: TargetContext {
                    process_name: Some("chrome.exe".into()),
                    is_live_payment_action: true,
                    ..Default::default()
                },
                critical_action: None,
            },
            StepTargetInfo {
                context: TargetContext {
                    process_name: Some("KeePassXC.exe".into()),
                    ..Default::default()
                },
                critical_action: None,
            },
            StepTargetInfo {
                context: TargetContext {
                    process_name: Some("mmc.exe".into()),
                    is_elevated: true,
                    ..Default::default()
                },
                critical_action: None,
            },
            StepTargetInfo {
                context: TargetContext {
                    process_name: Some("antigravity.exe".into()),
                    pid: Some(1234),
                    ..Default::default()
                },
                critical_action: None,
            },
            StepTargetInfo {
                context: TargetContext {
                    process_name: Some("custom.exe".into()),
                    pid: Some(7777),
                    ..Default::default()
                },
                critical_action: None,
            },
        ];
        for (i, hard_info) in hard_cases.iter().enumerate() {
            assert!(
                matches!(
                    policy.evaluate_step_for_caller_in_mode(
                        &format!("op-hard-{i}"),
                        1,
                        &default_scope,
                        "antigravity",
                        &click_send,
                        Some(hard_info),
                        SessionMode::Turbo,
                        false,
                    ),
                    PolicyDecision::Deny {
                        code: ErrorCode::HardForbidden,
                        next: NextHint::HandoffToUser,
                        ..
                    }
                ),
                "hard ban case #{i} must stay HardForbidden in Turbo mode"
            );
        }

        let forbidden_hotkey = ResolvedActStep::Hotkey {
            keys: vec!["Ctrl".into(), "Alt".into(), "Shift".into(), "Esc".into()],
            target: None,
            before: None,
            expect: None,
        };
        assert!(matches!(
            policy.evaluate_step_for_caller_in_mode(
                "op-hard-hk",
                1,
                &default_scope,
                "antigravity",
                &forbidden_hotkey,
                None,
                SessionMode::Turbo,
                false,
            ),
            PolicyDecision::Deny {
                code: ErrorCode::HardForbidden,
                ..
            }
        ));
    }
}
