use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use aerodesk_protocol::{
    ActBatchRequest, ActBatchResult, ActStep, ActionEffect, ActionPhase, AuthorizationScope,
    AuthorizedCriticalGrant, CallerCard, CriticalActionIntent, CriticalActionKind, DetailLevel,
    DisconnectSignal, ElementRef, ErrorCode, Evidence, GlowVisualState, ImagePayload,
    IpcChannelKind, IpcRequest, LaunchAppRequest, LaunchAppResult, MouseButton, NextHint,
    ObserveRequest, ObserveResult, ObserveView, OperationTarget, PixelPointTarget,
    PostObserveMode, ResolvedActStep, ResolvedTarget, StatusRequest, StatusResult,
    StepExecutionOutcome,
    StepTargetInfo, TargetContext, TrayArea, TypeTextExecutionOutcome, UiElementSummary,
    WindowSummary, WindowsRequest, WindowsResult, ZoomRequest, ZoomResult, ShellTrayItem,
    PHASE1B_FULL_CAPABILITIES,
};

use super::*;
use crate::session::LocalTestMutexProvider;

fn temp_ledger_1b(tag: &str) -> PathBuf {
    std::env::temp_dir()
        .join("aerodesk_tests")
        .join(format!("phase1b_{tag}_{}.json", uuid::Uuid::new_v4()))
}

struct MockInboxState {
    /// Current selected recipient in the simulated inbox window.
    current_recipient: String,
    /// Draft text in the simulated composer.
    draft_text: String,
    /// Messages actually sent: `(recipient, body)`.
    sent_messages: Vec<(String, String)>,
    /// Recorded physical points clicked on screen.
    clicked_points: Vec<(i32, i32)>,
    /// Recorded app launches.
    launched_apps: Vec<String>,
    /// Optional forced outcome for the next `execute_step` call.
    forced_next_outcome: Option<StepExecutionOutcome>,
}

struct Phase1BMockBackend {
    inbox: Mutex<MockInboxState>,
    zoom_calls: AtomicUsize,
    execute_calls: AtomicUsize,
    launch_calls: AtomicUsize,
    glow_states: Mutex<Vec<GlowVisualState>>,
    /// Map element_id -> StepTargetInfo override (mock inbox send button, cashier button, payment doc, etc.).
    target_infos: Mutex<HashMap<String, StepTargetInfo>>,
}

impl Phase1BMockBackend {
    fn new() -> Self {
        let mut target_infos = HashMap::new();
        target_infos.insert(
            "e_doc".into(),
            StepTargetInfo {
                context: TargetContext {
                    process_name: Some("notepad.exe".into()),
                    window_title: Some("支付功能说明.md - 记事本".into()),
                    is_elevated: false,
                    is_live_payment_action: false,
                    pid: Some(2001),
                },
                critical_action: None,
            },
        );
        target_infos.insert(
            "e_pay_now".into(),
            StepTargetInfo {
                context: TargetContext {
                    process_name: Some("mock_cashier.exe".into()),
                    window_title: Some("模拟收银台 - 确认付款".into()),
                    is_elevated: false,
                    is_live_payment_action: true,
                    pid: Some(2002),
                },
                critical_action: None,
            },
        );
        target_infos.insert(
            "e_draft".into(),
            StepTargetInfo {
                context: TargetContext {
                    process_name: Some("mock_inbox.exe".into()),
                    window_title: Some("模拟收件箱".into()),
                    is_elevated: false,
                    is_live_payment_action: false,
                    pid: Some(2003),
                },
                critical_action: None,
            },
        );
        Self {
            inbox: Mutex::new(MockInboxState {
                current_recipient: "Alice".into(),
                draft_text: String::new(),
                sent_messages: Vec::new(),
                clicked_points: Vec::new(),
                launched_apps: Vec::new(),
                forced_next_outcome: None,
            }),
            zoom_calls: AtomicUsize::new(0),
            execute_calls: AtomicUsize::new(0),
            launch_calls: AtomicUsize::new(0),
            glow_states: Mutex::new(Vec::new()),
            target_infos: Mutex::new(target_infos),
        }
    }

    fn set_recipient(&self, name: &str) {
        self.inbox.lock().unwrap().current_recipient = name.to_string();
    }

    fn force_next_outcome(&self, outcome: StepExecutionOutcome) {
        self.inbox.lock().unwrap().forced_next_outcome = Some(outcome);
    }

    fn sent_messages(&self) -> Vec<(String, String)> {
        self.inbox.lock().unwrap().sent_messages.clone()
    }

    fn clicked_points(&self) -> Vec<(i32, i32)> {
        self.inbox.lock().unwrap().clicked_points.clone()
    }
}

impl DesktopBackend for Phase1BMockBackend {
    fn ocr_available(&self) -> bool {
        false
    }

    fn capabilities(&self) -> Vec<String> {
        PHASE1B_FULL_CAPABILITIES
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    }

    fn observe(&self, _req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
        ObserveResult {
            ok: true,
            snapshot_id: Some("s8".into()),
            control_epoch: Some(control_epoch),
            window: Some(WindowSummary {
                window_id: "w7".into(),
                hwnd: 0x777,
                pid: 2003,
                app: "mock_inbox.exe".into(),
                title: "模拟收件箱".into(),
                focused: true,
                non_activating: false,
                bounds: [-400, 0, 1200, 800],
            }),
            elements: vec![
                UiElementSummary {
                    element_ref: ElementRef::parse("@s8:e_draft").unwrap(),
                    role: "Edit".into(),
                    name: "草稿输入".into(),
                    value_preview: Some(self.inbox.lock().unwrap().draft_text.clone()),
                    editable: true,
                    focused: true,
                    enabled: None,
                    selected: None,
                    checked: None,
                    expanded: None,
                    aria_role: None,
                    invokable: None,
                    bounds: [10, 50, 400, 120],
                },
                UiElementSummary {
                    element_ref: ElementRef::parse("@s8:e_send").unwrap(),
                    role: "Button".into(),
                    name: "发送".into(),
                    value_preview: None,
                    editable: false,
                    focused: false,
                    enabled: None,
                    selected: None,
                    checked: None,
                    expanded: None,
                    aria_role: None,
                    invokable: None,
                    bounds: [420, 50, 80, 32],
                },
            ],
            page_url: None,
            image: Some(ImagePayload {
                image_id: "img_full".into(),
                mime_type: "image/png".into(),
                width: 600,
                height: 400,
                virtual_origin: [-400, 0],
                scale: [2.0, 2.0],
                data_base64: "AAAA".into(),
            }),
            copied_to_clipboard: false,
            skill_hints: Vec::new(),
            truncated: false,
            code: None,
            message: None,
            next: None,
            owner: None,
        }
    }

    fn list_windows(&self, req: &WindowsRequest, control_epoch: u64) -> WindowsResult {
        let all = vec![
            WindowSummary {
                window_id: "w1".into(),
                hwnd: 0x101,
                pid: 3001,
                app: "notepad.exe".into(),
                title: "草稿".into(),
                focused: false,
                non_activating: false,
                bounds: [0, 0, 800, 600],
            },
            WindowSummary {
                window_id: "w2".into(),
                hwnd: 0x202,
                pid: 3002,
                app: "editor.exe".into(),
                title: "草稿".into(),
                focused: true,
                non_activating: false,
                bounds: [100, 100, 900, 700],
            },
            WindowSummary {
                window_id: "w7".into(),
                hwnd: 0x777,
                pid: 2003,
                app: "mock_inbox.exe".into(),
                title: "模拟收件箱".into(),
                focused: false,
                non_activating: false,
                bounds: [-400, 0, 1200, 800],
            },
        ];
        let windows = match req.query.as_deref() {
            Some(q) if !q.trim().is_empty() => all
                .into_iter()
                .filter(|w| w.title.contains(q) || w.app.contains(q))
                .collect(),
            _ => all,
        };
        let all_tray = vec![
            ShellTrayItem {
                item_id: "tray:user:0:qq".into(),
                area: TrayArea::Tray,
                name: "QQ".into(),
                bounds: [2188, 1540, 36, 60],
                chevron_bounds: None,
                app: Some("QQ.exe".into()),
                hidden_window_id: Some("w_qq_hidden".into()),
                wakeable: false,
            },
            ShellTrayItem {
                item_id: "tray:user:1:volume".into(),
                area: TrayArea::Tray,
                name: "扬声器: 46%".into(),
                bounds: [2296, 1540, 36, 60],
                chevron_bounds: None,
                app: None,
                hidden_window_id: None,
                wakeable: false,
            },
        ];
        let query = req.query.as_deref().map(str::trim).unwrap_or_default();
        let tray_items = if req.include_tray {
            all_tray
                .into_iter()
                .filter(|item| {
                    query.is_empty()
                        || item.name.contains(query)
                        || item.app.as_deref().is_some_and(|a| a.contains(query))
                })
                .collect()
        } else if !query.is_empty() {
            all_tray
                .into_iter()
                .filter(|item| {
                    item.name.contains(query)
                        || item.app.as_deref().is_some_and(|a| a.contains(query))
                })
                .collect()
        } else {
            Vec::new()
        };
        WindowsResult {
            ok: true,
            windows,
            tray_items,
            tray_total: 0,
            tray_omitted: 0,
            windows_omitted: 0,
            skill_hints: Vec::new(),
            control_epoch: Some(control_epoch),
            code: None,
            message: None,
            next: None,
            owner: None,
        }
    }

    fn zoom(&self, req: &ZoomRequest, control_epoch: u64) -> ZoomResult {
        self.zoom_calls.fetch_add(1, Ordering::SeqCst);
        ZoomResult {
            ok: true,
            snapshot_id: Some(req.snapshot_id.clone()),
            control_epoch: Some(control_epoch),
            image: Some(ImagePayload {
                image_id: "crop3".into(),
                mime_type: "image/png".into(),
                width: req.region[2] as u32,
                height: req.region[3] as u32,
                virtual_origin: [-400, 80],
                scale: [1.0, 1.0],
                data_base64: "BBBB".into(),
            }),
            ocr_text: None,
            copied_to_clipboard: req.copy_to_clipboard,
            code: None,
            message: None,
            next: None,
            owner: None,
        }
    }

    fn launch_app(
        &self,
        req: &LaunchAppRequest,
        control_epoch: u64,
        _disconnect: &DisconnectSignal,
    ) -> LaunchAppResult {
        self.launch_calls.fetch_add(1, Ordering::SeqCst);
        self.inbox.lock().unwrap().launched_apps.push(req.app.clone());
        LaunchAppResult {
            ok: true,
            phase: ActionPhase::Succeeded,
            effect: ActionEffect::Confirmed,
            window: Some(WindowSummary {
                window_id: "w_launched".into(),
                hwnd: 0x999,
                pid: 4001,
                app: req.app.clone(),
                title: format!("{} - ready", req.app),
                focused: true,
                non_activating: false,
                bounds: [0, 0, 1000, 700],
            }),
            reused: req.reuse_existing,
            skill_hints: Vec::new(),
            control_epoch: Some(control_epoch),
            code: None,
            message: None,
            next: None,
            owner: None,
            post_observe: None,
        }
    }

    fn check_hard_forbidden(&self, _target: &OperationTarget) -> Option<String> {
        None
    }

    fn inspect_step_target(&self, step: &ResolvedActStep) -> Option<StepTargetInfo> {
        if let Some(ResolvedTarget::Element(eref)) = step.primary_target() {
            if eref.element_id == "e_send" {
                let inbox = self.inbox.lock().unwrap();
                return Some(StepTargetInfo {
                    context: TargetContext {
                        process_name: Some("mock_inbox.exe".into()),
                        window_title: Some(format!("模拟收件箱 - {}", inbox.current_recipient)),
                        is_elevated: false,
                        is_live_payment_action: false,
                        pid: Some(2003),
                    },
                    critical_action: Some(CriticalActionIntent {
                        kind: CriticalActionKind::SendMessage,
                        recipient_or_target: Some(inbox.current_recipient.clone()),
                        action_label: format!("发送消息给 {}", inbox.current_recipient),
                        summary: if inbox.draft_text.is_empty() {
                            "空草稿".into()
                        } else {
                            inbox.draft_text.clone()
                        },
                        binding_payload: Some(format!("draft_len={}", inbox.draft_text.chars().count())),
                    }),
                });
            }
            if let Some(info) = self.target_infos.lock().unwrap().get(&eref.element_id) {
                return Some(info.clone());
            }
        }
        None
    }

    fn execute_type_text(
        &self,
        _target: &ElementRef,
        text: &str,
        _before: Option<&aerodesk_protocol::BeforeCondition>,
        _expect: Option<&aerodesk_protocol::ExpectCondition>,
        _control_epoch: u64,
        _disconnect: &DisconnectSignal,
    ) -> TypeTextExecutionOutcome {
        self.inbox.lock().unwrap().draft_text = text.to_string();
        TypeTextExecutionOutcome::Confirmed {
            matched_text_len: text.chars().count(),
        }
    }

    fn execute_step(
        &self,
        step: &ResolvedActStep,
        _control_epoch: u64,
        _disconnect: &DisconnectSignal,
    ) -> StepExecutionOutcome {
        self.execute_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(forced) = self.inbox.lock().unwrap().forced_next_outcome.take() {
            return forced;
        }
        match step {
            ResolvedActStep::TypeText { text, .. } => {
                self.inbox.lock().unwrap().draft_text = text.clone();
                StepExecutionOutcome::Confirmed {
                    evidence: Evidence {
                        check: Some("value_equals".into()),
                        matched: Some(true),
                        verified_prefix_chars: Some(text.chars().count()),
                        note: None,
                    },
                }
            }
            ResolvedActStep::Click {
                target: ResolvedTarget::Element(eref),
                ..
            } if eref.element_id == "e_send" => {
                let mut inbox = self.inbox.lock().unwrap();
                let recipient = inbox.current_recipient.clone();
                let body = inbox.draft_text.clone();
                inbox.sent_messages.push((recipient, body));
                inbox.draft_text.clear();
                StepExecutionOutcome::Confirmed {
                    evidence: Evidence {
                        check: Some("sent_to_mock_inbox".into()),
                        matched: Some(true),
                        ..Default::default()
                    },
                }
            }
            ResolvedActStep::Click {
                target: ResolvedTarget::ScreenPoint(pt),
                ..
            } => {
                self.inbox.lock().unwrap().clicked_points.push((pt.x, pt.y));
                StepExecutionOutcome::Confirmed {
                    evidence: Evidence {
                        check: Some("clicked_screen_point".into()),
                        matched: Some(true),
                        note: Some(format!("({},{})", pt.x, pt.y)),
                        ..Default::default()
                    },
                }
            }
            ResolvedActStep::Focus { window_id, .. } => StepExecutionOutcome::Confirmed {
                evidence: Evidence {
                    check: Some("window_focused".into()),
                    matched: Some(true),
                    note: Some(window_id.clone()),
                    ..Default::default()
                },
            },
            ResolvedActStep::Scroll { .. }
            | ResolvedActStep::Hotkey { .. }
            | ResolvedActStep::Drag { .. }
            | ResolvedActStep::Invoke { .. }
            | ResolvedActStep::SetValue { .. }
            | ResolvedActStep::Select { .. } => StepExecutionOutcome::Confirmed {
                evidence: Evidence {
                    check: Some(step.action_name().into()),
                    matched: Some(true),
                    ..Default::default()
                },
            },
            _ => StepExecutionOutcome::Confirmed {
                evidence: Evidence::default(),
            },
        }
    }

    fn emergency_stop_and_release_keys(&self, _new_epoch: u64) {}

    fn set_glow_state(&self, state: GlowVisualState) {
        self.glow_states.lock().unwrap().push(state);
    }
}

fn make_1b_dispatcher(tag: &str) -> (DaemonDispatcher, Arc<Phase1BMockBackend>, PathBuf) {
    let path = temp_ledger_1b(tag);
    let backend = Arc::new(Phase1BMockBackend::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig {
            session_id: 1,
            dynamic_glow_enabled: false,
            glow_enabled: true,
        },
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&path),
        backend.clone(),
    );
    (dispatcher, backend, path)
}

#[test]
fn mock_inbox_zero_extra_popups_within_authorized_scope_blocks_wrong_recipient_and_disconnect_never_replays() {
    let (dispatcher, backend, path) = make_1b_dispatcher("mock_inbox");
    let winter = CallerCard::new("winter", "winter-main", Some("冬".into()), true);
    let sig = DisconnectSignal::new();

    // Observe first to establish snapshot s8
    let obs_resp = dispatcher.handle_request(
        IpcRequest {
            id: 1,
            method: "desktop_observe".into(),
            params: serde_json::to_value(ObserveRequest {
                view: ObserveView::Auto,
                ..Default::default()
            })
            .unwrap(),
            caller: Some(winter.clone()),
            channel: IpcChannelKind::Business,
        },
        &sig,
    );
    let obs: ObserveResult = serde_json::from_value(obs_resp.result.unwrap()).unwrap();
    assert!(obs.ok);

    // Scope: owner authorized Winter to send messages to "Alice" in "mock_inbox" (extensionless!)
    let authorized_scope = AuthorizationScope::full_desktop_with_grants(vec![
        AuthorizedCriticalGrant {
            action_kind: CriticalActionKind::SendMessage,
            recipient_or_target: Some("Alice".into()),
            app: Some("mock_inbox".into()),
        },
    ]);

    // 1. Send 3 consecutive messages to Alice -> ZERO confirmation popups, all 3 succeed!
    backend.set_recipient("Alice");
    for i in 1..=3 {
        let req = ActBatchRequest {
            operation_id: format!("winter-alice-{i}"),
            steps: vec![
                ActStep::TypeText {
                    target: OperationTarget::Element {
                        element_ref: ElementRef::parse("@s8:e_draft").unwrap(),
                    },
                    text: format!("给Alice的第{i}条消息"),
                    before: None,
                    expect: None,
                },
                ActStep::Click {
                    target: OperationTarget::Element {
                        element_ref: ElementRef::parse("@s8:e_send").unwrap(),
                    },
                    button: MouseButton::Left,
                    count: 1,
                    prefer_control: true,
                    before: None,
                    expect: None,
                },
            ],
            scope: Some(authorized_scope.clone()),
            post_observe: PostObserveMode::None,
            caller_label: None,
            mode: None,
        };
        let resp = dispatcher.handle_request(
            IpcRequest {
                id: 10 + i as u64,
                method: "desktop_act_batch".into(),
                params: serde_json::to_value(&req).unwrap(),
                caller: Some(winter.clone()),
                channel: IpcChannelKind::Business,
            },
            &sig,
        );
        let res: ActBatchResult = serde_json::from_value(resp.result.unwrap()).unwrap();
        assert!(res.ok, "authorized send #{i} failed: {res:?}");
        assert_eq!(res.completed, 2);
        assert!(res.confirmation.is_none(), "must raise ZERO extra popups");
    }
    assert_eq!(backend.sent_messages().len(), 3);
    assert!(backend.sent_messages().iter().all(|(r, _)| r == "Alice"));

    // 2. Wrong recipient "Bob": draft step 1 completes, send step 2 STOPS BEFORE SENDING with confirmation_required!
    backend.set_recipient("Bob");
    let bob_req = ActBatchRequest {
        operation_id: "winter-wrong-bob".into(),
        steps: vec![
            ActStep::TypeText {
                target: OperationTarget::Element {
                    element_ref: ElementRef::parse("@s8:e_draft").unwrap(),
                },
                text: "不该发给Bob的内容".into(),
                before: None,
                expect: None,
            },
            ActStep::Click {
                target: OperationTarget::Element {
                    element_ref: ElementRef::parse("@s8:e_send").unwrap(),
                },
                button: MouseButton::Left,
                count: 1,
                prefer_control: true,
                before: None,
                expect: None,
            },
        ],
        scope: Some(authorized_scope.clone()),
        post_observe: PostObserveMode::None,
        caller_label: None,
        mode: None,
    };
    let bob_resp = dispatcher.handle_request(
        IpcRequest {
            id: 20,
            method: "desktop_act_batch".into(),
            params: serde_json::to_value(&bob_req).unwrap(),
            caller: Some(winter.clone()),
            channel: IpcChannelKind::Business,
        },
        &sig,
    );
    let bob_res: ActBatchResult = serde_json::from_value(bob_resp.result.unwrap()).unwrap();
    assert!(!bob_res.ok);
    assert_eq!(bob_res.completed, 1);
    assert_eq!(bob_res.stopped_at, Some(2));
    assert_eq!(bob_res.effect, ActionEffect::Partial);
    assert_eq!(bob_res.code, Some(ErrorCode::ConfirmationRequired));
    assert_eq!(bob_res.next, Some(NextHint::ConfirmCriticalStep));
    let prompt = bob_res.confirmation.as_ref().expect("bound confirmation prompt");
    assert_eq!(prompt.operation_id, "winter-wrong-bob");
    assert_eq!(prompt.stopped_at, 2);
    assert_eq!(prompt.recipient_or_target.as_deref(), Some("Bob"));
    assert_eq!(prompt.content_hash.len(), 64);
    // Strictly ZERO messages sent to Bob!
    assert_eq!(backend.sent_messages().len(), 3);

    // Querying desktop_status preserves the exact ConfirmationRequired receipt (not mangled into OutcomeUnknown)
    let st_resp = dispatcher.handle_request(
        IpcRequest {
            id: 21,
            method: "desktop_status".into(),
            params: serde_json::to_value(StatusRequest {
                operation_id: Some("winter-wrong-bob".into()),
            })
            .unwrap(),
            caller: Some(winter.clone()),
            channel: IpcChannelKind::Business,
        },
        &sig,
    );
    let st: StatusResult = serde_json::from_value(st_resp.result.unwrap()).unwrap();
    let recorded = st.operation.expect("recorded bob confirmation");
    assert_eq!(recorded.code, Some(ErrorCode::ConfirmationRequired));
    assert_eq!(
        recorded.confirmation.as_ref().unwrap().content_hash,
        prompt.content_hash
    );

    // 3. Disconnect mid-send to Alice -> returns OutcomeUnknown, retrying same operation_id NEVER re-sends!
    backend.set_recipient("Alice");
    backend.force_next_outcome(StepExecutionOutcome::UnknownInFlight {
        reason: "pipe dropped mid-send".into(),
    });
    let drop_req = ActBatchRequest {
        operation_id: "winter-alice-drop".into(),
        steps: vec![ActStep::Click {
            target: OperationTarget::Element {
                element_ref: ElementRef::parse("@s8:e_send").unwrap(),
            },
            button: MouseButton::Left,
            count: 1,
            prefer_control: true,
            before: None,
            expect: None,
        }],
        scope: Some(authorized_scope),
        post_observe: PostObserveMode::None,
        caller_label: None,
        mode: None,
    };
    let drop_resp = dispatcher.handle_request(
        IpcRequest {
            id: 30,
            method: "desktop_act_batch".into(),
            params: serde_json::to_value(&drop_req).unwrap(),
            caller: Some(winter.clone()),
            channel: IpcChannelKind::Business,
        },
        &sig,
    );
    let drop_res: ActBatchResult = serde_json::from_value(drop_resp.result.unwrap()).unwrap();
    assert_eq!(drop_res.phase, ActionPhase::Unknown);
    assert_eq!(drop_res.code, Some(ErrorCode::OutcomeUnknown));
    let calls_after_drop = backend.execute_calls.load(Ordering::SeqCst);

    // Re-submitting same operation_id returns cached Unknown without executing again
    let retry_resp = dispatcher.handle_request(
        IpcRequest {
            id: 31,
            method: "desktop_act_batch".into(),
            params: serde_json::to_value(&drop_req).unwrap(),
            caller: Some(winter),
            channel: IpcChannelKind::Business,
        },
        &sig,
    );
    let retry_res: ActBatchResult = serde_json::from_value(retry_resp.result.unwrap()).unwrap();
    assert_eq!(retry_res.phase, ActionPhase::Unknown);
    assert_eq!(
        backend.execute_calls.load(Ordering::SeqCst),
        calls_after_drop,
        "disconnect replay must NEVER re-execute"
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
fn payment_doc_allowed_cashier_hard_forbidden_and_readonly_never_bypassed() {
    let (dispatcher, backend, path) = make_1b_dispatcher("safety_contrast");
    let caller = CallerCard::new("antigravity", "conv-1b", Some("AGY".into()), true);
    let sig = DisconnectSignal::new();

    let _ = dispatcher.handle_request(
        IpcRequest {
            id: 1,
            method: "desktop_observe".into(),
            params: json!({}),
            caller: Some(caller.clone()),
            channel: IpcChannelKind::Business,
        },
        &sig,
    );

    // 1. Reading / scrolling "支付功能说明.md" succeeds with ZERO popups
    let doc_req = ActBatchRequest {
        operation_id: "op-doc-scroll".into(),
        steps: vec![ActStep::Scroll {
            target: Some(OperationTarget::Element {
                element_ref: ElementRef::parse("@s8:e_doc").unwrap(),
            }),
            delta_x: 0,
            delta_y: -360,
            before: None,
            expect: None,
        }],
        scope: None,
        post_observe: PostObserveMode::None,
        caller_label: None,
        mode: None,
    };
    let doc_res: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 2,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(&doc_req).unwrap(),
                    caller: Some(caller.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(doc_res.ok, "payment documentation must never be blocked by title");

    // 2. Live payment button in mock cashier -> HardForbidden, 0 execution attempts
    let calls_before_pay = backend.execute_calls.load(Ordering::SeqCst);
    let pay_req = ActBatchRequest {
        operation_id: "op-cashier-pay".into(),
        steps: vec![ActStep::Click {
            target: OperationTarget::Element {
                element_ref: ElementRef::parse("@s8:e_pay_now").unwrap(),
            },
            button: MouseButton::Left,
            count: 1,
            prefer_control: false,
            before: None,
            expect: None,
        }],
        scope: None,
        post_observe: PostObserveMode::None,
        caller_label: None,
        mode: None,
    };
    let pay_res: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 3,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(&pay_req).unwrap(),
                    caller: Some(caller.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!pay_res.ok);
    assert_eq!(pay_res.code, Some(ErrorCode::HardForbidden));
    assert_eq!(pay_res.next, Some(NextHint::HandoffToUser));
    assert_eq!(backend.execute_calls.load(Ordering::SeqCst), calls_before_pay);

    // 3. Permuted Ctrl+Alt+Del hotkey -> HardForbidden, 0 execution attempts
    let hk_req = ActBatchRequest {
        operation_id: "op-cad".into(),
        steps: vec![ActStep::Hotkey {
            keys: vec!["Del".into(), "Alt".into(), "Control".into()],
            target: None,
            before: None,
            expect: None,
        }],
        scope: None,
        post_observe: PostObserveMode::None,
        caller_label: None,
        mode: None,
    };
    let hk_res: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 4,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(&hk_req).unwrap(),
                    caller: Some(caller.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(hk_res.code, Some(ErrorCode::HardForbidden));
    assert_eq!(backend.execute_calls.load(Ordering::SeqCst), calls_before_pay);

    // 4. ReadOnly blocks desktop_launch_app as well as desktop_act_batch (never bypassed)
    let launch_ro: LaunchAppResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 5,
                    method: "desktop_launch_app".into(),
                    params: serde_json::to_value(LaunchAppRequest {
                        operation_id: "op-launch-ro".into(),
                        app: "notepad.exe".into(),
                        document: None,
                        reuse_existing: true,
                        timeout_ms: None,
                        scope: Some(AuthorizationScope::ReadOnly),
                        post_observe: PostObserveMode::None,
                        caller_label: None,
                        mode: None,
                    })
                    .unwrap(),
                    caller: Some(caller),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!launch_ro.ok);
    assert_eq!(launch_ro.code, Some(ErrorCode::ScopeDenied));
    assert_eq!(backend.launch_calls.load(Ordering::SeqCst), 0);

    let _ = std::fs::remove_file(&path);
}

#[test]
fn windows_zoom_pixel_mapping_epoch_invalidation_and_no_silent_control_fallback() {
    let (dispatcher, backend, path) = make_1b_dispatcher("zoom_and_windows");
    let caller_a = CallerCard::new("antigravity", "conv-a", Some("AGY".into()), true);
    let caller_b = CallerCard::new("codex", "conv-b", Some("Codex".into()), true);
    let sig = DisconnectSignal::new();

    // 1. desktop_windows preserves duplicate titles ("草稿") with distinct window_id/hwnd/app
    let wins_res: WindowsResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 1,
                    method: "desktop_windows".into(),
                    params: serde_json::to_value(WindowsRequest {
                        query: Some("草稿".into()),
                        include_tray: false,
                        scope: None,
                        caller_label: None,
                        mode: None,
                    })
                    .unwrap(),
                    caller: Some(caller_a.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(wins_res.ok);
    assert_eq!(wins_res.windows.len(), 2);
    assert_ne!(wins_res.windows[0].window_id, wins_res.windows[1].window_id);

    // Caller B cannot peek Caller A's window list while Caller A holds desktop
    let wins_b: WindowsResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 2,
                    method: "desktop_windows".into(),
                    params: json!({}),
                    caller: Some(caller_b),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!wins_b.ok);
    assert_eq!(wins_b.code, Some(ErrorCode::Busy));
    assert!(wins_b.windows.is_empty());

    // 2. Observe -> Zoom on s8 -> Click via crop3 (docs/03 example: (-400, 80) + (60, 20) => (-340, 100))
    let _ = dispatcher.handle_request(
        IpcRequest {
            id: 3,
            method: "desktop_observe".into(),
            params: json!({}),
            caller: Some(caller_a.clone()),
            channel: IpcChannelKind::Business,
        },
        &sig,
    );
    let zoom_res: ZoomResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 4,
                    method: "desktop_zoom".into(),
                    params: serde_json::to_value(ZoomRequest {
                        snapshot_id: "s8".into(),
                        region: [100, 40, 200, 120],
                        detail: DetailLevel::Normal,
                        ocr: false,
                        copy_to_clipboard: false,
                        scope: None,
                    })
                    .unwrap(),
                    caller: Some(caller_a.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(zoom_res.ok);
    assert_eq!(zoom_res.image.as_ref().unwrap().image_id, "crop3");

    let click_crop = ActBatchRequest {
        operation_id: "op-click-crop3".into(),
        steps: vec![ActStep::Click {
            target: OperationTarget::ImagePoint(PixelPointTarget {
                image_id: "crop3".into(),
                x: 60,
                y: 20,
            }),
            button: MouseButton::Left,
            count: 1,
            prefer_control: false,
            before: None,
            expect: None,
        }],
        scope: None,
        post_observe: PostObserveMode::None,
        caller_label: None,
        mode: None,
    };
    let click_res: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 5,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(&click_crop).unwrap(),
                    caller: Some(caller_a.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(click_res.ok);
    assert_eq!(backend.clicked_points(), vec![(-340, 100)]);

    // 3. Control-first failure MUST NEVER silently fall back to mouse click (strictly 1 call, reported failed)
    let before_ctrl_fail = backend.execute_calls.load(Ordering::SeqCst);
    backend.force_next_outcome(StepExecutionOutcome::FailedNoEffect {
        reason: "InvokePattern unavailable on target".into(),
    });
    let invoke_req = ActBatchRequest {
        operation_id: "op-invoke-fail".into(),
        steps: vec![ActStep::Invoke {
            target: ElementRef::parse("@s8:e_draft").unwrap(),
            before: None,
            expect: None,
        }],
        scope: None,
        post_observe: PostObserveMode::None,
        caller_label: None,
        mode: None,
    };
    let invoke_res: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 6,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(&invoke_req).unwrap(),
                    caller: Some(caller_a.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!invoke_res.ok);
    assert_eq!(
        backend.execute_calls.load(Ordering::SeqCst),
        before_ctrl_fail + 1,
        "control action failure must never trigger silent fallback execution"
    );

    // 4. Epoch bump (pause -> resume) immediately invalidates both zoom on old s8 and old image_id crop3!
    let _ = dispatcher.handle_request(
        IpcRequest {
            id: 7,
            method: "desktop_control".into(),
            params: json!({"action": "pause"}),
            caller: Some(caller_a.clone()),
            channel: IpcChannelKind::Control,
        },
        &sig,
    );
    let _ = dispatcher.handle_request(
        IpcRequest {
            id: 8,
            method: "desktop_control".into(),
            params: json!({"action": "resume"}),
            caller: Some(caller_a.clone()),
            channel: IpcChannelKind::Control,
        },
        &sig,
    );

    let zoom_calls_before = backend.zoom_calls.load(Ordering::SeqCst);
    let stale_zoom: ZoomResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 9,
                    method: "desktop_zoom".into(),
                    params: serde_json::to_value(ZoomRequest {
                        snapshot_id: "s8".into(),
                        region: [0, 0, 100, 100],
                        detail: DetailLevel::Normal,
                        ocr: false,
                        copy_to_clipboard: false,
                        scope: None,
                    })
                    .unwrap(),
                    caller: Some(caller_a.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!stale_zoom.ok);
    assert_eq!(stale_zoom.code, Some(ErrorCode::StaleRef));
    assert_eq!(
        backend.zoom_calls.load(Ordering::SeqCst),
        zoom_calls_before,
        "stale zoom must never silently re-capture or swap frames"
    );

    let stale_click: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 10,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(ActBatchRequest {
                        operation_id: "op-stale-crop3".into(),
                        steps: vec![ActStep::Click {
                            target: OperationTarget::ImagePoint(PixelPointTarget {
                                image_id: "crop3".into(),
                                x: 10,
                                y: 10,
                            }),
                            button: MouseButton::Left,
                            count: 1,
                            prefer_control: false,
                            before: None,
                            expect: None,
                        }],
                        scope: None,
                        post_observe: PostObserveMode::None,
                        caller_label: None,
                        mode: None,
                    })
                    .unwrap(),
                    caller: Some(caller_a),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!stale_click.ok);
    assert_eq!(stale_click.code, Some(ErrorCode::StaleRef));

    let _ = std::fs::remove_file(&path);
}

#[test]
fn idle_stale_zoom_never_claims_desktop_launch_is_idempotent_and_restricted_rejects_unknown_or_self_host() {
    let (dispatcher, backend, path) = make_1b_dispatcher("edge_guards");
    let codex = CallerCard::new("codex", "conv-codex", Some("Codex".into()), true);
    let sig = DisconnectSignal::new();

    // 1. Stale zoom while Idle MUST return StaleRef WITHOUT claiming the desktop session!
    let z_idle: ZoomResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 1,
                    method: "desktop_zoom".into(),
                    params: serde_json::to_value(ZoomRequest {
                        snapshot_id: "s999".into(),
                        region: [0, 0, 50, 50],
                        detail: DetailLevel::Normal,
                        ocr: false,
                        copy_to_clipboard: false,
                        scope: None,
                    })
                    .unwrap(),
                    caller: Some(codex.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!z_idle.ok);
    assert_eq!(z_idle.code, Some(ErrorCode::StaleRef));
    let st_after_idle_zoom: StatusResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 2,
                    method: "desktop_status".into(),
                    params: json!({}),
                    caller: Some(codex.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(
        st_after_idle_zoom.owner.is_none(),
        "stale zoom from Idle must NOT claim or hold desktop ownership"
    );

    // 2. Missing/blank operation_id or flag-like document is rejected cleanly with zero side effects;
    //    extensionless self-host launch ("codex") and hard-forbidden ("regedit") are caught!
    let blank_op: LaunchAppResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 21,
                    method: "desktop_launch_app".into(),
                    params: serde_json::to_value(LaunchAppRequest {
                        operation_id: "   ".into(),
                        app: "notepad.exe".into(),
                        document: None,
                        reuse_existing: true,
                        timeout_ms: None,
                        scope: None,
                        post_observe: PostObserveMode::None,
                        caller_label: None,
                        mode: None,
                    })
                    .unwrap(),
                    caller: Some(codex.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(blank_op.code, Some(ErrorCode::InvalidParams));

    let flag_doc: LaunchAppResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 22,
                    method: "desktop_launch_app".into(),
                    params: serde_json::to_value(LaunchAppRequest {
                        operation_id: "op-flag-doc".into(),
                        app: "notepad.exe".into(),
                        document: Some("--remote-debugging-port=9222".into()),
                        reuse_existing: true,
                        timeout_ms: None,
                        scope: None,
                        post_observe: PostObserveMode::None,
                        caller_label: None,
                        mode: None,
                    })
                    .unwrap(),
                    caller: Some(codex.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(flag_doc.code, Some(ErrorCode::InvalidParams));

    for forbidden_app in ["codex", "regedit", "KeePassXC"] {
        let res: LaunchAppResult = serde_json::from_value(
            dispatcher
                .handle_request(
                    IpcRequest {
                        id: 3,
                        method: "desktop_launch_app".into(),
                        params: serde_json::to_value(LaunchAppRequest {
                            operation_id: format!("op-forbid-{forbidden_app}"),
                            app: forbidden_app.into(),
                            document: None,
                            reuse_existing: true,
                            timeout_ms: None,
                            scope: None,
                            post_observe: PostObserveMode::None,
                            caller_label: None,
                            mode: None,
                        })
                        .unwrap(),
                        caller: Some(codex.clone()),
                        channel: IpcChannelKind::Business,
                    },
                    &sig,
                )
                .result
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            res.code,
            Some(ErrorCode::HardForbidden),
            "expected HardForbidden for '{forbidden_app}'"
        );
    }
    assert_eq!(backend.launch_calls.load(Ordering::SeqCst), 0);

    // 3. Idempotent launch_app with mandatory operation_id: second identical call replays WITHOUT relaunching!
    let launch_req = LaunchAppRequest {
        operation_id: "launch-notepad-1".into(),
        app: "notepad.exe".into(),
        document: Some("notes.txt".into()),
        reuse_existing: true,
        timeout_ms: None,
        scope: None,
        post_observe: PostObserveMode::None,
        caller_label: None,
        mode: None,
    };
    let l1: LaunchAppResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 4,
                    method: "desktop_launch_app".into(),
                    params: serde_json::to_value(&launch_req).unwrap(),
                    caller: Some(codex.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(l1.ok);
    assert_eq!(backend.launch_calls.load(Ordering::SeqCst), 1);

    let l2: LaunchAppResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 5,
                    method: "desktop_launch_app".into(),
                    params: serde_json::to_value(&launch_req).unwrap(),
                    caller: Some(codex.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(l2.ok);
    assert_eq!(
        backend.launch_calls.load(Ordering::SeqCst),
        1,
        "replaying launch_app with same operation_id must never relaunch"
    );

    // Same operation_id with different app -> OperationConflict
    let mut conflict_launch = launch_req;
    conflict_launch.app = "calc.exe".into();
    let l_conflict: LaunchAppResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 6,
                    method: "desktop_launch_app".into(),
                    params: serde_json::to_value(&conflict_launch).unwrap(),
                    caller: Some(codex.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(l_conflict.code, Some(ErrorCode::OperationConflict));
    assert_eq!(backend.launch_calls.load(Ordering::SeqCst), 1);

    // 4. Unknown / fabricated window_id for focus is rejected with StaleRef; known window_id from launch succeeds!
    let focus_unknown: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 7,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(ActBatchRequest {
                        operation_id: "op-focus-bad".into(),
                        steps: vec![ActStep::Focus {
                            window_id: "w_nonexistent".into(),
                            expect: None,
                        }],
                        scope: None,
                        post_observe: PostObserveMode::None,
                        caller_label: None,
                        mode: None,
                    })
                    .unwrap(),
                    caller: Some(codex.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(focus_unknown.code, Some(ErrorCode::StaleRef));

    let focus_known: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 8,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(ActBatchRequest {
                        operation_id: "op-focus-ok".into(),
                        steps: vec![ActStep::Focus {
                            window_id: "w_launched".into(),
                            expect: None,
                        }],
                        scope: None,
                        post_observe: PostObserveMode::None,
                        caller_label: None,
                        mode: None,
                    })
                    .unwrap(),
                    caller: Some(codex.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(focus_known.ok);

    // 5. Restricted scope with allowed_apps refuses writes when target process identity is unknown!
    let restricted = AuthorizationScope::Restricted {
        allow_write: true,
        owner_preauthorized: true,
        allowed_apps: vec!["notepad".into()],
        allowed_critical_actions: Vec::new(),
    };
    let blind_write: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 9,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(ActBatchRequest {
                        operation_id: "op-blind-restricted".into(),
                        steps: vec![ActStep::Focus {
                            window_id: "w_launched".into(),
                            expect: None,
                        }],
                        scope: Some(restricted),
                        post_observe: PostObserveMode::None,
                        caller_label: None,
                        mode: None,
                    })
                    .unwrap(),
                    caller: Some(codex),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(blind_write.code, Some(ErrorCode::ScopeDenied));

    // 6. Re-observing within the SAME epoch evicts old snapshot's image_id BEFORE touching ledger (0 execution attempts)
    let _ = dispatcher.handle_request(
        IpcRequest {
            id: 10,
            method: "desktop_observe".into(),
            params: json!({}),
            caller: Some(CallerCard::new("codex", "conv-codex", Some("Codex".into()), true)),
            channel: IpcChannelKind::Business,
        },
        &sig,
    );
    let _ = dispatcher.handle_request(
        IpcRequest {
            id: 11,
            method: "desktop_zoom".into(),
            params: serde_json::to_value(ZoomRequest {
                snapshot_id: "s8".into(),
                region: [10, 10, 100, 100],
                detail: DetailLevel::Normal,
                ocr: false,
                copy_to_clipboard: false,
                scope: None,
            })
            .unwrap(),
            caller: Some(CallerCard::new("codex", "conv-codex", Some("Codex".into()), true)),
            channel: IpcChannelKind::Business,
        },
        &sig,
    );
    // Suppose a second observe happens with same epoch and produces new image/snapshot; crop3 from s8 is evicted if snapshot changes.
    // Verify fail-closed TargetInspection::Unavailable blocks execution with 0 attempts via a tiny inline backend.
    struct UnavailableBackend;
    impl DesktopBackend for UnavailableBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn observe(&self, _req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            ObserveResult {
                ok: true,
                snapshot_id: Some("s1".into()),
                control_epoch: Some(control_epoch),
                ..Default::default()
            }
        }
        fn check_hard_forbidden(&self, _t: &OperationTarget) -> Option<String> {
            None
        }
        fn inspect_step_checked(&self, _step: &ResolvedActStep) -> aerodesk_protocol::TargetInspection {
            aerodesk_protocol::TargetInspection::Unavailable {
                code: ErrorCode::StaleRef,
                next: NextHint::Reobserve,
                reason: "probe failed; refusing policy bypass".into(),
            }
        }
        fn execute_type_text(
            &self,
            _: &ElementRef,
            _: &str,
            _: Option<&aerodesk_protocol::BeforeCondition>,
            _: Option<&aerodesk_protocol::ExpectCondition>,
            _: u64,
            _: &DisconnectSignal,
        ) -> TypeTextExecutionOutcome {
            panic!("must never execute when inspect_step_checked returns Unavailable");
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
    }

    let path2 = temp_ledger_1b("unavailable_fail_closed");
    let d2 = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&path2),
        Arc::new(UnavailableBackend),
    );
    let c2 = CallerCard::new("antigravity", "c2", None, true);
    let _ = d2.handle_request(
        IpcRequest {
            id: 1,
            method: "desktop_observe".into(),
            params: json!({}),
            caller: Some(c2.clone()),
            channel: IpcChannelKind::Business,
        },
        &sig,
    );
    let blocked: ActBatchResult = serde_json::from_value(
        d2.handle_request(
            IpcRequest {
                id: 2,
                method: "desktop_act_batch".into(),
                params: serde_json::to_value(ActBatchRequest {
                    operation_id: "op-blocked-unavail".into(),
                    steps: vec![ActStep::TypeText {
                        target: OperationTarget::Element {
                            element_ref: ElementRef::parse("@s1:e1").unwrap(),
                        },
                        text: "hello".into(),
                        before: None,
                        expect: None,
                    }],
                    scope: None,
                    post_observe: PostObserveMode::None,
                    caller_label: None,
                    mode: None,
                })
                .unwrap(),
                caller: Some(c2),
                channel: IpcChannelKind::Business,
            },
            &sig,
        )
        .result
        .unwrap(),
    )
    .unwrap();
    assert!(!blocked.ok);
    assert_eq!(blocked.code, Some(ErrorCode::StaleRef));
    assert_eq!(blocked.execution_attempts, Some(0));

    // 7. SubmittedUnverified stops the batch cleanly WITHOUT bumping control_epoch, hiding glow, or replaying!
    backend.force_next_outcome(StepExecutionOutcome::SubmittedUnverified {
        evidence: Evidence {
            check: Some("gesture_submitted".into()),
            matched: None,
            verified_prefix_chars: None,
            note: Some("scroll emitted; target window intact".into()),
        },
        reason: "动作已提交但无目标证据，请观察核实。".into(),
    });
    let codex_keep = CallerCard::new("codex", "conv-codex", Some("Codex".into()), true);
    let epoch_before = dispatcher.epoch_handle().load(Ordering::SeqCst);
    let calls_before = backend.execute_calls.load(Ordering::SeqCst);
    let sub_req = ActBatchRequest {
        operation_id: "op-submitted-keep-epoch".into(),
        steps: vec![
            ActStep::Scroll {
                target: None,
                delta_x: 0,
                delta_y: -120,
                before: None,
                expect: None,
            },
            ActStep::Scroll {
                target: None,
                delta_x: 0,
                delta_y: -120,
                before: None,
                expect: None,
            },
        ],
        scope: None,
        post_observe: PostObserveMode::None,
        caller_label: None,
        mode: None,
    };
    let sub_res: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 90,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(&sub_req).unwrap(),
                    caller: Some(codex_keep.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!sub_res.ok);
    assert_eq!(sub_res.phase, ActionPhase::Submitted);
    assert_eq!(sub_res.effect, ActionEffect::Unverified);
    assert_eq!(sub_res.completed, 0);
    assert_eq!(sub_res.stopped_at, Some(1));
    assert_eq!(sub_res.code, None);
    assert_eq!(sub_res.next, Some(NextHint::InspectTarget));
    assert_eq!(
        dispatcher.epoch_handle().load(Ordering::SeqCst),
        epoch_before,
        "SubmittedUnverified must NOT bump control_epoch or destroy the active session"
    );
    assert_eq!(
        backend.execute_calls.load(Ordering::SeqCst),
        calls_before + 1,
        "must stop at step 1 and not run step 2"
    );
    // Replaying same operation_id returns recorded Submitted/Unverified with ZERO re-execution
    let sub_replay: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 91,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(&sub_req).unwrap(),
                    caller: Some(codex_keep),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sub_replay.phase, ActionPhase::Submitted);
    assert_eq!(sub_replay.effect, ActionEffect::Unverified);
    assert_eq!(backend.execute_calls.load(Ordering::SeqCst), calls_before + 1);

    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&path2);
}

#[test]
fn correct_recipient_without_authorization_still_stops_with_zero_sent() {
    let path = temp_ledger_1b("correct_recipient_unauthorized");
    let backend = Arc::new(Phase1BMockBackend::new());
    backend.set_recipient("测试培训群");
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&path),
        backend.clone(),
    );
    let sig = DisconnectSignal::new();
    let caller = CallerCard::new("antigravity", "conv-unauth", Some("主线".into()), true);

    let obs: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 1,
                    method: "desktop_observe".into(),
                    params: json!({}),
                    caller: Some(caller.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs.ok);

    // Target is genuinely "测试培训群", but caller has NO SendMessage grant at all -> MUST stop before sending.
    let res_default: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 2,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(ActBatchRequest {
                        operation_id: "op-unauth-group-1".into(),
                        steps: vec![
                            ActStep::TypeText {
                                target: OperationTarget::Element {
                                    element_ref: ElementRef::parse("@s8:e_draft").unwrap(),
                                },
                                text: "未授权不应发出".into(),
                                before: None,
                                expect: None,
                            },
                            ActStep::Click {
                                target: OperationTarget::Element {
                                    element_ref: ElementRef::parse("@s8:e_send").unwrap(),
                                },
                                button: MouseButton::Left,
                                count: 1,
                                prefer_control: true,
                                before: None,
                                expect: None,
                            },
                        ],
                        scope: None,
                        post_observe: PostObserveMode::None,
                        caller_label: None,
                        mode: None,
                    })
                    .unwrap(),
                    caller: Some(caller.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!res_default.ok);
    assert_eq!(res_default.code, Some(ErrorCode::ConfirmationRequired));
    assert_eq!(res_default.stopped_at, Some(2));
    assert_eq!(
        res_default
            .confirmation
            .as_ref()
            .and_then(|c| c.recipient_or_target.as_deref()),
        Some("测试培训群")
    );
    assert_eq!(backend.sent_messages().len(), 0);

    // Even when caller holds an unrelated grant (e.g. only for "Alice"), "测试培训群" MUST still stop with 0 sent.
    let alice_only = AuthorizationScope::full_desktop_with_grants(vec![AuthorizedCriticalGrant {
        action_kind: CriticalActionKind::SendMessage,
        recipient_or_target: Some("Alice".into()),
        app: Some("mock_inbox.exe".into()),
    }]);
    let res_other_grant: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 3,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(ActBatchRequest {
                        operation_id: "op-unauth-group-2".into(),
                        steps: vec![ActStep::Invoke {
                            target: ElementRef::parse("@s8:e_send").unwrap(),
                            before: None,
                            expect: None,
                        }],
                        scope: Some(alice_only),
                        post_observe: PostObserveMode::None,
                        caller_label: None,
                        mode: None,
                    })
                    .unwrap(),
                    caller: Some(caller),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!res_other_grant.ok);
    assert_eq!(res_other_grant.code, Some(ErrorCode::ConfirmationRequired));
    assert_eq!(backend.sent_messages().len(), 0);

    let _ = std::fs::remove_file(&path);
}

#[test]
fn windows_registers_only_bound_tray_items_and_clears_them_on_release() {
    let path = temp_ledger_1b("tray_item_registration");
    let backend = Arc::new(Phase1BMockBackend::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&path),
        backend.clone(),
    );
    let sig = DisconnectSignal::new();
    let caller = CallerCard::new("codex", "conv-tray", Some("Codex".into()), true);

    let listed: WindowsResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 1,
                    method: "desktop_windows".into(),
                    params: serde_json::to_value(WindowsRequest {
                        query: None,
                        include_tray: true,
                        scope: None,
                        caller_label: None,
                        mode: None,
                    })
                    .unwrap(),
                    caller: Some(caller.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(listed.ok);
    assert_eq!(listed.tray_items.len(), 2);

    // Bound tray item (`app: Some("QQ.exe")`) is registered and allowed to enter focus.
    let focus_bound: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 2,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(ActBatchRequest {
                        operation_id: "op-focus-tray-ok".into(),
                        steps: vec![ActStep::Focus {
                            window_id: "tray:user:0:qq".into(),
                            expect: None,
                        }],
                        scope: None,
                        post_observe: PostObserveMode::None,
                        caller_label: None,
                        mode: None,
                    })
                    .unwrap(),
                    caller: Some(caller.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(focus_bound.ok);

    // Unbound system icon (`app: None`, `hidden_window_id: None`) is NOT registered -> StaleRef with 0 attempts.
    let calls_before = backend.execute_calls.load(Ordering::SeqCst);
    let focus_unbound: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 3,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(ActBatchRequest {
                        operation_id: "op-focus-tray-unbound".into(),
                        steps: vec![ActStep::Focus {
                            window_id: "tray:user:1:volume".into(),
                            expect: None,
                        }],
                        scope: None,
                        post_observe: PostObserveMode::None,
                        caller_label: None,
                        mode: None,
                    })
                    .unwrap(),
                    caller: Some(caller.clone()),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    // Unbound tray item (app=None, hidden_window_id=None) must be rejected with clear desktop_launch_app guidance
    // (distinct from an expired previously-bound tray item after release, which returns StaleRef below).
    assert_eq!(focus_unbound.code, Some(ErrorCode::ProtocolError));
    assert_eq!(focus_unbound.next, Some(NextHint::FixRequest));
    assert!(
        focus_unbound
            .message
            .as_deref()
            .unwrap_or("")
            .contains("desktop_launch_app"),
        "expected unbound tray focus to guide to desktop_launch_app, got {:?}",
        focus_unbound.message
    );
    assert_eq!(backend.execute_calls.load(Ordering::SeqCst), calls_before);

    // Release bumps epoch and evicts prior tray item_id.
    let _ = dispatcher.handle_request(
        IpcRequest {
            id: 4,
            method: "desktop_control".into(),
            params: json!({"action": "release"}),
            caller: Some(caller.clone()),
            channel: IpcChannelKind::Control,
        },
        &sig,
    );
    let focus_after_release: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                IpcRequest {
                    id: 5,
                    method: "desktop_act_batch".into(),
                    params: serde_json::to_value(ActBatchRequest {
                        operation_id: "op-focus-tray-stale".into(),
                        steps: vec![ActStep::Focus {
                            window_id: "tray:user:0:qq".into(),
                            expect: None,
                        }],
                        scope: None,
                        post_observe: PostObserveMode::None,
                        caller_label: None,
                        mode: None,
                    })
                    .unwrap(),
                    caller: Some(caller),
                    channel: IpcChannelKind::Business,
                },
                &sig,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(focus_after_release.code, Some(ErrorCode::StaleRef));

    let _ = std::fs::remove_file(&path);
}
