use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::thread;
use std::time::Duration;

use aerodesk_protocol::{
    BeforeCondition, DesktopSkill, ElementRef, ExpectCondition, ImagePayload, SkillScopeTag,
    SkillStats, SkillStatus, TargetContext, TypeTextExecutionOutcome, UiElementSummary,
    WindowSummary,
};
use crate::session::LocalTestMutexProvider;

#[test]
fn adjacent_editor_hotkey_binds_only_its_own_value_and_preserves_explicit_checks() {
    let editor = ElementRef::parse("@s1:e1").unwrap();
    for (reference, explicit, expected) in [
        ("@s1:e1", None, Some("new value")),
        ("@s1:e1", Some("explicit"), Some("explicit")),
        ("@s1:e2", None, None),
        ("@s2:e1", None, None),
    ] {
        let mut steps = [
            ResolvedActStep::SetValue {
                target: editor.clone(),
                value: "new value".into(),
                before: None,
                expect: None,
            },
            ResolvedActStep::Hotkey {
                keys: vec!["Enter".into()],
                target: Some(ResolvedTarget::Element(ElementRef::parse(reference).unwrap())),
                before: Some(aerodesk_protocol::BeforeCondition {
                    value_equals: explicit.map(String::from),
                    value_contains: Some("value".into()),
                    ..Default::default()
                }),
                expect: None,
            },
        ];
        bind_followup_value(&mut steps);
        let ResolvedActStep::Hotkey { before: Some(check), .. } = &steps[1] else {
            panic!("missing precondition");
        };
        assert_eq!(check.value_equals.as_deref(), expected);
        assert_eq!(check.value_contains.as_deref(), Some("value"));
    }
}

struct FakeBackend {
    written_count: AtomicUsize,
    epoch_ref: Mutex<Option<Arc<AtomicU64>>>,
    pending_takeover_ref: Mutex<Option<Arc<AtomicU64>>>,
    next_outcome: Mutex<Option<TypeTextExecutionOutcome>>,
    next_observe: Mutex<Option<ObserveResult>>,
    target_ctx: Mutex<Option<TargetContext>>,
    glow_history: Mutex<Vec<GlowVisualState>>,
    banner_history: Mutex<Vec<VisualBannerUpdate>>,
    visual_releases: Mutex<Vec<u64>>,
    remote_holds: Mutex<Vec<bool>>,
    stops: AtomicUsize,
    chunk_delay_ms: AtomicUsize,
    first_char_typed: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

impl FakeBackend {
    fn new() -> Self {
        Self {
            written_count: AtomicUsize::new(0),
            epoch_ref: Mutex::new(None),
            pending_takeover_ref: Mutex::new(None),
            next_outcome: Mutex::new(None),
            next_observe: Mutex::new(None),
            target_ctx: Mutex::new(None),
            glow_history: Mutex::new(Vec::new()),
            banner_history: Mutex::new(Vec::new()),
            visual_releases: Mutex::new(Vec::new()),
            remote_holds: Mutex::new(Vec::new()),
            stops: AtomicUsize::new(0),
            chunk_delay_ms: AtomicUsize::new(0),
            first_char_typed: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
        }
    }

    fn bind_epoch(&self, epoch: Arc<AtomicU64>) {
        *self.epoch_ref.lock().unwrap() = Some(epoch);
    }

    fn bind_pending_takeover(&self, pending: Arc<AtomicU64>) {
        *self.pending_takeover_ref.lock().unwrap() = Some(pending);
    }

    fn set_next_outcome(&self, outcome: TypeTextExecutionOutcome) {
        *self.next_outcome.lock().unwrap() = Some(outcome);
    }

    fn set_next_observe(&self, obs: ObserveResult) {
        *self.next_observe.lock().unwrap() = Some(obs);
    }

    fn set_target_ctx(&self, ctx: Option<TargetContext>) {
        *self.target_ctx.lock().unwrap() = ctx;
    }
}

impl DesktopBackend for FakeBackend {
    fn ocr_available(&self) -> bool {
        false
    }

    fn observe(&self, _req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
        if let Some(custom) = self.next_observe.lock().unwrap().take() {
            return custom;
        }
        ObserveResult {
            ok: true,
            snapshot_id: Some("s8".into()),
            control_epoch: Some(control_epoch),
            window: Some(WindowSummary {
                window_id: "w7".into(),
                hwnd: 777,
                pid: 4242,
                app: "notepad.exe".into(),
                title: "无标题 - 记事本".into(),
                focused: true,
                non_activating: false,
                bounds: [100, 100, 800, 600],
            }),
            page_url: None,
            elements: vec![UiElementSummary {
                element_ref: ElementRef::parse("@s8:e2").unwrap(),
                role: "Document".into(),
                name: "文本编辑器".into(),
                value_preview: Some(String::new()),
                editable: true,
                focused: true,
                enabled: None,
                selected: None,
                checked: None,
                expanded: None,
                aria_role: None,
                invokable: None,
                bounds: [110, 150, 780, 540],
            }],
            image: None,
            copied_to_clipboard: false,
            skill_hints: Vec::new(),
            truncated: false,
            code: None,
            message: None,
            next: None,
            owner: None,
        }
    }

    fn check_hard_forbidden(&self, _target: &OperationTarget) -> Option<String> {
        None
    }

    fn inspect_target_context(&self, _target: &OperationTarget) -> Option<TargetContext> {
        self.target_ctx.lock().unwrap().clone()
    }

    fn execute_type_text(
        &self,
        _target: &ElementRef,
        text: &str,
        _before: Option<&aerodesk_protocol::BeforeCondition>,
        _expect: Option<&aerodesk_protocol::ExpectCondition>,
        control_epoch: u64,
        disconnect: &DisconnectSignal,
    ) -> TypeTextExecutionOutcome {
        self.written_count.fetch_add(1, Ordering::SeqCst);
        if let Some(custom) = self.next_outcome.lock().unwrap().take() {
            return custom;
        }
        let delay = self.chunk_delay_ms.load(Ordering::SeqCst);
        let mut written_chars = 0usize;
        for _ch in text.chars() {
            if disconnect.is_triggered() {
                return TypeTextExecutionOutcome::UnknownInFlight {
                    reason: "Client disconnected mid-typing.".into(),
                };
            }
            if let Some(ep_arc) = self.epoch_ref.lock().unwrap().as_ref() {
                if ep_arc.load(Ordering::SeqCst) != control_epoch {
                    return TypeTextExecutionOutcome::UserTakeover {
                        verified_prefix_chars: Some(written_chars),
                    };
                }
            }
            if let Some(pend_arc) = self.pending_takeover_ref.lock().unwrap().as_ref() {
                if pend_arc.load(Ordering::SeqCst) == control_epoch {
                    return TypeTextExecutionOutcome::UserTakeover {
                        verified_prefix_chars: Some(written_chars),
                    };
                }
            }
            if delay > 0 {
                thread::sleep(Duration::from_millis(delay as u64));
            }
            written_chars += 1;
            if written_chars == 1 {
                let (lock, cv) = &*self.first_char_typed;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            }
        }
        TypeTextExecutionOutcome::Confirmed {
            matched_text_len: written_chars,
        }
    }

    fn emergency_stop_and_release_keys(&self, _new_epoch: u64) {
        self.stops.fetch_add(1, Ordering::SeqCst);
    }

    fn set_glow_state(&self, state: GlowVisualState) {
        self.glow_history.lock().unwrap().push(state);
    }

    fn update_visual_banner(&self, update: VisualBannerUpdate) {
        self.banner_history.lock().unwrap().push(update);
    }

    fn mark_visual_release(&self, epoch: u64) {
        self.visual_releases.lock().unwrap().push(epoch);
    }

    fn set_remote_control_hold(&self, active: bool, _reason: Option<&str>) {
        self.remote_holds.lock().unwrap().push(active);
    }
}

fn test_ledger(name: &str) -> PathBuf {
    std::env::temp_dir()
        .join("aerodesk_tests")
        .join(format!("disp_{name}_{}.json", uuid::Uuid::new_v4()))
}

fn make_req(id: u64, method: &str, params: Value, caller: Option<CallerCard>) -> IpcRequest {
    IpcRequest {
        id,
        method: method.into(),
        params,
        caller,
        channel: IpcChannelKind::Business,
    }
}

#[test]
fn scenario1_and_3a_confirm_once_and_idle_replay_does_not_steal_global_lock() {
    let ledger_path = test_ledger("s1_s3a");
    let backend = Arc::new(FakeBackend::new());
    let mutex_provider = Arc::new(LocalTestMutexProvider::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig {
            session_id: 1,
            dynamic_glow_enabled: false,
            glow_enabled: true,
        },
        MinimalPolicy::default(),
        mutex_provider.clone(),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    backend.bind_epoch(dispatcher.epoch_handle());
    let caller = CallerCard::new("antigravity", "conv-1", Some("反重力".into()), true);
    let disc = DisconnectSignal::new();

    // Blind ref without prior observe MUST fail with StaleRef and execution_attempts == 0
    let blind = dispatcher.handle_request(
        make_req(
            1,
            "desktop_act_batch",
            json!({
                "operation_id": "op-blind",
                "steps": [{"action": "type_text", "target": {"ref": "@fake:e1"}, "text": "x"}]
            }),
            Some(caller.clone()),
        ),
        &disc,
    );
    let blind_res: ActBatchResult = serde_json::from_value(blind.result.unwrap()).unwrap();
    assert_eq!(blind_res.code, Some(ErrorCode::StaleRef));
    assert_eq!(blind_res.execution_attempts, Some(0));

    // 1. Observe
    let obs = dispatcher.handle_request(
        make_req(2, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
        &disc,
    );
    assert_eq!(obs.result.as_ref().unwrap()["ok"], true);

    // 2. Act batch: write "春天来了"
    let batch_params = json!({
        "operation_id": "draft-17",
        "steps": [{
            "action": "type_text",
            "target": {"ref": "@s8:e2"},
            "before": {"value_equals": ""},
            "text": "春天来了",
            "expect": {"value_equals": "春天来了"}
        }]
    });
    let act = dispatcher.handle_request(
        make_req(3, "desktop_act_batch", batch_params.clone(), Some(caller.clone())),
        &disc,
    );
    let act_res: ActBatchResult = serde_json::from_value(act.result.unwrap()).unwrap();
    assert!(act_res.ok);
    assert_eq!(act_res.phase, ActionPhase::Succeeded);
    assert_eq!(act_res.effect, ActionEffect::Confirmed);
    assert_eq!(act_res.execution_attempts, Some(1));
    assert_eq!(backend.written_count.load(Ordering::SeqCst), 1);

    // 3. Release desktop -> mutex dropped & glow off
    dispatcher.handle_request(
        make_req(4, "desktop_control", json!({"action": "release"}), Some(caller.clone())),
        &disc,
    );
    assert!(!mutex_provider.is_held());

    // 4. Replay completed op_id while Idle -> returns cached receipt WITHOUT stealing global lock!
    let replay = dispatcher.handle_request(
        make_req(5, "desktop_act_batch", batch_params, Some(caller.clone())),
        &disc,
    );
    let replay_res: ActBatchResult = serde_json::from_value(replay.result.unwrap()).unwrap();
    assert!(replay_res.ok);
    assert_eq!(backend.written_count.load(Ordering::SeqCst), 1);
    assert!(!mutex_provider.is_held(), "replay must not steal global mutex");

    // 5. Same op_id with altered text or scope (even while Idle/ReadOnly) MUST return OperationConflict
    let conflict = dispatcher.handle_request(
        make_req(
            6,
            "desktop_act_batch",
            json!({
                "operation_id": "draft-17",
                "scope": {"mode": "read_only"},
                "steps": [{
                    "action": "type_text",
                    "target": {"ref": "@s8:e2"},
                    "text": "春天来了"
                }]
            }),
            Some(caller),
        ),
        &disc,
    );
    let conflict_res: ActBatchResult = serde_json::from_value(conflict.result.unwrap()).unwrap();
    assert_eq!(conflict_res.code, Some(ErrorCode::OperationConflict));

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn scenario2_concurrent_lockfree_takeover_interrupts_live_typing_and_blocks_model_resume() {
    let ledger_path = test_ledger("s2_live");
    let backend = Arc::new(FakeBackend::new());
    backend.chunk_delay_ms.store(20, Ordering::SeqCst);
    let dispatcher = Arc::new(DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    ));
    backend.bind_epoch(dispatcher.epoch_handle());
    backend.bind_pending_takeover(dispatcher.pending_takeover_epoch_handle());

    let caller = CallerCard::new("antigravity", "conv-1", None, true);
    let disc = DisconnectSignal::new();

    let obs_res = dispatcher.handle_request(
        make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
        &disc,
    );
    let obs_epoch = obs_res.result.unwrap()["control_epoch"].as_u64().unwrap();

    // Trigger lock-free physical takeover deterministically AFTER the first char is typed mid-string!
    let disp_bg = Arc::clone(&dispatcher);
    let first_char = Arc::clone(&backend.first_char_typed);
    let killer = thread::spawn(move || {
        let (lock, cv) = &*first_char;
        let mut typed = lock.lock().unwrap();
        while !*typed {
            typed = cv.wait(typed).unwrap();
        }
        assert!(disp_bg.signal_physical_takeover_if_current(obs_epoch));
        disp_bg.flush_physical_takeover()
    });

    let res = dispatcher.handle_request(
        make_req(
            2,
            "desktop_act_batch",
            json!({
                "operation_id": "op-live-takeover",
                "steps": [{"action": "type_text", "target": {"ref": "@s8:e2"}, "text": "春天来了今天天气很好"}]
            }),
            Some(caller.clone()),
        ),
        &disc,
    );
    killer.join().unwrap();

    let a: ActBatchResult = serde_json::from_value(res.result.unwrap()).unwrap();
    assert!(!a.ok);
    assert_eq!(a.phase, ActionPhase::Cancelled);
    assert_eq!(a.code, Some(ErrorCode::UserControl));
    let prefix = a.evidence.unwrap().verified_prefix_chars.unwrap();
    assert!(prefix < 10, "typing must abort mid-string, got {prefix}");

    // Model trying to resume UserTakeover directly via desktop_control MUST be rejected!
    let model_resume = dispatcher.handle_request(
        make_req(3, "desktop_control", json!({"action": "resume"}), Some(caller.clone())),
        &disc,
    );
    let mr: ControlResult = serde_json::from_value(model_resume.result.unwrap()).unwrap();
    assert!(!mr.ok);
    assert_eq!(mr.code, Some(ErrorCode::UserControl));

    // Even after explicit user approval, acting WITHOUT re-observing MUST fail with StaleRef!
    dispatcher.approve_user_resume(&caller).unwrap();
    let skip_obs = dispatcher.handle_request(
        make_req(
            4,
            "desktop_act_batch",
            json!({
                "operation_id": "op-after-resume-no-obs",
                "steps": [{"action": "type_text", "target": {"ref": "@s8:e2"}, "text": "补字"}]
            }),
            Some(caller.clone()),
        ),
        &disc,
    );
    let so: ActBatchResult = serde_json::from_value(skip_obs.result.unwrap()).unwrap();
    assert_eq!(so.code, Some(ErrorCode::StaleRef));

    // Unverified takeover outcome reports unknown/unverified honestly
    dispatcher.handle_request(
        make_req(5, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
        &disc,
    );
    backend.set_next_outcome(TypeTextExecutionOutcome::UserTakeover {
        verified_prefix_chars: None,
    });
    let res_u = dispatcher.handle_request(
        make_req(
            6,
            "desktop_act_batch",
            json!({
                "operation_id": "op-takeover-unknown",
                "steps": [{"action": "type_text", "target": {"ref": "@s8:e2"}, "text": "春天来了"}]
            }),
            Some(caller),
        ),
        &disc,
    );
    let u: ActBatchResult = serde_json::from_value(res_u.result.unwrap()).unwrap();
    assert_eq!(u.phase, ActionPhase::Unknown);
    assert_eq!(u.effect, ActionEffect::Unverified);
    assert_eq!(u.code, Some(ErrorCode::OutcomeUnknown));

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn scenario4_non_owner_control_and_disconnect_never_corrupt_owner_or_snapshot() {
    let ledger_path = test_ledger("s4_strict");
    let backend = Arc::new(FakeBackend::new());
    let mutex_provider = Arc::new(LocalTestMutexProvider::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        mutex_provider.clone(),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    backend.bind_epoch(dispatcher.epoch_handle());
    let caller_a = CallerCard::new("antigravity", "conv-a", Some("反重力".into()), true);
    let caller_b = CallerCard::new("codex", "conv-b", Some("Codex".into()), true);
    let disc = DisconnectSignal::new();

    // Caller A observes on conn #10
    assert_eq!(
        dispatcher
            .handle_request_on_connection(
                make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller_a.clone())),
                Some(10),
                &disc,
            )
            .result
            .unwrap()["ok"],
        true
    );
    let epoch_a = dispatcher.epoch_handle().load(Ordering::SeqCst);

    // Caller B attempts desktop_control(stop) -> rejected AND MUST NOT clear A's snapshot!
    let bad_ctrl = dispatcher.handle_request_on_connection(
        make_req(2, "desktop_control", json!({"action": "stop"}), Some(caller_b.clone())),
        Some(11),
        &disc,
    );
    assert_eq!(bad_ctrl.result.unwrap()["code"], "busy");

    // Caller B disconnects -> MUST NOT disturb A's epoch, glow, or snapshot!
    assert!(dispatcher.on_client_disconnected(&caller_b, Some(11), false).is_none());
    assert_eq!(dispatcher.epoch_handle().load(Ordering::SeqCst), epoch_a);
    assert_eq!(
        *backend.glow_history.lock().unwrap().last().unwrap(),
        GlowVisualState::ActiveMonochrome
    );

    // Caller A's snapshot @s8:e2 still works cleanly after B's rejected control & disconnect!
    let act_a = dispatcher.handle_request_on_connection(
        make_req(
            3,
            "desktop_act_batch",
            json!({
                "operation_id": "op-after-b",
                "steps": [{"action": "type_text", "target": {"ref": "@s8:e2"}, "text": "ok"}]
            }),
            Some(caller_a.clone()),
        ),
        Some(10),
        &disc,
    );
    assert_eq!(act_a.result.unwrap()["ok"], true);

    // Unified MinimalPolicy blocks elevated/hard-forbidden target inspected via backend
    backend.set_target_ctx(Some(TargetContext {
        process_name: Some("KeePassXC.exe".into()),
        ..Default::default()
    }));
    let blocked = dispatcher.handle_request_on_connection(
        make_req(
            4,
            "desktop_act_batch",
            json!({
                "operation_id": "op-keepass",
                "steps": [{"action": "type_text", "target": {"ref": "@s8:e2"}, "text": "secret"}]
            }),
            Some(caller_a.clone()),
        ),
        Some(10),
        &disc,
    );
    let bl: ActBatchResult = serde_json::from_value(blocked.result.unwrap()).unwrap();
    assert_eq!(bl.code, Some(ErrorCode::HardForbidden));
    assert_eq!(bl.execution_attempts, Some(0));

    // Business channel cannot trigger daemon_shutdown (must use Control channel)
    let bad_sd = dispatcher.handle_request(
        make_req(5, "daemon_shutdown", json!({}), Some(caller_a)),
        &disc,
    );
    assert_eq!(bad_sd.error.unwrap().code, ErrorCode::ProtocolError);

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn user_takeover_then_live_disconnect_then_reconnect_still_blocks_until_user_approval() {
    let ledger_path = test_ledger("takeover_disc_reconn");
    let backend = Arc::new(FakeBackend::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    backend.bind_epoch(dispatcher.epoch_handle());
    let caller = CallerCard::new("antigravity", "conv-a", Some("反重力".into()), true);
    let disc = DisconnectSignal::new();

    dispatcher.handle_request_on_connection(
        make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
        Some(1),
        &disc,
    );
    dispatcher.on_physical_user_takeover();
    assert!(dispatcher.on_client_disconnected(&caller, Some(1), true).is_some());

    // Reconnect and try to observe -> MUST still be blocked by user_control!
    let obs_after = dispatcher.handle_request_on_connection(
        make_req(2, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
        Some(2),
        &disc,
    );
    let ob_res: ObserveResult = serde_json::from_value(obs_after.result.unwrap()).unwrap();
    assert!(!ob_res.ok);
    assert_eq!(ob_res.code, Some(ErrorCode::UserControl));

    // Explicit user approval unlocks cleanly
    dispatcher.approve_user_resume(&caller).unwrap();
    let obs_ok = dispatcher.handle_request_on_connection(
        make_req(3, "desktop_observe", json!({"view": "tree"}), Some(caller)),
        Some(2),
        &disc,
    );
    assert_eq!(obs_ok.result.unwrap()["ok"], true);

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn failed_initial_observe_releases_lock_and_hides_glow_without_ghost_busy() {
    let ledger_path = test_ledger("failed_initial_observe");
    let backend = Arc::new(FakeBackend::new());
    let mutex = Arc::new(LocalTestMutexProvider::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        mutex.clone(),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let caller_a = CallerCard::new("antigravity", "conv-a", Some("反重力".into()), true);
    let caller_b = CallerCard::new("codex", "conv-b", Some("Codex".into()), true);
    let disc = DisconnectSignal::new();

    // Simulate initial observe failing (e.g., foreground window hard-forbidden)
    backend.set_next_observe(ObserveResult {
        ok: false,
        code: Some(ErrorCode::HardForbidden),
        message: Some("foreground is hard forbidden".into()),
        next: Some(NextHint::HandoffToUser),
        ..Default::default()
    });
    let fail_res = dispatcher.handle_request_on_connection(
        make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller_a)),
        Some(1),
        &disc,
    );
    assert_eq!(fail_res.result.unwrap()["ok"], false);
    assert!(
        !mutex.is_held(),
        "failed initial observe must roll back newly acquired global mutex"
    );
    assert!(
        backend.stops.load(Ordering::SeqCst) >= 1,
        "failed initial observe rollback must also call emergency_stop_and_release_keys to tear down monitors"
    );
    assert_eq!(
        backend.glow_history.lock().unwrap().last().copied(),
        Some(GlowVisualState::Hidden)
    );

    // Another caller must NOT see ghost `busy` after A's failed initial observe!
    let b_res = dispatcher.handle_request_on_connection(
        make_req(2, "desktop_observe", json!({"view": "tree"}), Some(caller_b)),
        Some(2),
        &disc,
    );
    assert_eq!(b_res.result.unwrap()["ok"], true);

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn monitor_fault_retires_only_its_own_session_and_clears_refs() {
    let backend = Arc::new(FakeBackend::new());
    let mutex = Arc::new(LocalTestMutexProvider::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        mutex.clone(),
        OperationLedger::load_or_new(&test_ledger("retire_monitor")),
        backend.clone(),
    );
    let observe = |id, client| {
        let caller = CallerCard::new("codex", client, None, true);
        let request = make_req(id, "desktop_observe", json!({"view":"tree"}), Some(caller));
        let result = dispatcher.handle_request(request, &DisconnectSignal::new());
        result.result.unwrap()["control_epoch"].as_u64().unwrap()
    };
    let first = observe(1, "first");
    {
        let mut guard = dispatcher.inner.lock().unwrap();
        assert!(guard.known_window_ids.contains("w7"));
        assert!(guard.last_snapshot_epoch.is_some());
        guard.images.register(
            "s8",
            first,
            &aerodesk_protocol::ImagePayload {
                image_id: "sample".into(),
                mime_type: "image/png".into(),
                width: 4,
                height: 4,
                virtual_origin: [0, 0],
                scale: [1.0, 1.0],
                data_base64: String::new(),
            },
        );
        assert!(!guard.images.is_empty());
    }
    assert!(mutex.is_held());
    assert!(dispatcher.on_monitor_fault_if_current(first));
    assert!(!mutex.is_held());
    assert_eq!(backend.stops.load(Ordering::SeqCst), 1);
    assert_eq!(
        backend.glow_history.lock().unwrap().last(),
        Some(&GlowVisualState::Hidden)
    );
    {
        let guard = dispatcher.inner.lock().unwrap();
        assert_eq!(guard.session.state(), SessionState::Idle);
        assert!(guard.session.current_epoch() > first);
        assert!(guard.known_window_ids.is_empty());
        assert!(guard.last_snapshot_epoch.is_none());
        assert!(guard.images.is_empty());
    }
    let second = observe(2, "second");
    assert!(second > first);
    assert!(!dispatcher.on_monitor_fault_if_current(first));
    assert!(mutex.is_held());
    assert_eq!(backend.stops.load(Ordering::SeqCst), 1);
    assert_eq!(
        dispatcher.inner.lock().unwrap().session.current_epoch(),
        second
    );
    assert!(dispatcher.signal_physical_takeover_if_current(second));
    assert!(!dispatcher.on_monitor_fault_if_current(second));
    let guard = dispatcher.inner.lock().unwrap();
    assert_eq!(guard.session.state(), SessionState::UserTakeover);
    assert_eq!(backend.stops.load(Ordering::SeqCst), 2);
}

#[test]
fn pending_monitor_failure_is_merged_before_another_epoch_transition() {
    let backend = Arc::new(FakeBackend::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&test_ledger("queued_monitor_fault")),
        backend.clone(),
    );
    let caller = CallerCard::new("codex", "sample", None, true);
    let mut guard = dispatcher.inner.lock().unwrap();
    let epoch = guard
        .session
        .ensure_active_for_caller(&caller, None)
        .unwrap();
    dispatcher
        .monitor_fault_epoch_handle()
        .fetch_max(epoch, Ordering::Release);
    assert!(!dispatcher.sync_pending_takeover_locked(&mut guard));
    assert_eq!(guard.session.state(), SessionState::Idle);
    let later = guard
        .session
        .ensure_active_for_caller(&caller, None)
        .unwrap();
    assert!(later > epoch);
    assert!(!dispatcher.sync_pending_takeover_locked(&mut guard));
    assert_eq!(guard.session.state(), SessionState::Active);
    assert_eq!(guard.session.current_epoch(), later);
    assert_eq!(backend.stops.load(Ordering::SeqCst), 1);
}

#[test]
fn signal_takeover_if_current_guards_new_owner_and_unknown_in_flight_merges_pending_takeover() {
    let ledger_path = test_ledger("takeover_epoch_guard");
    let backend = Arc::new(FakeBackend::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let caller_a = CallerCard::new("antigravity", "conv-a", Some("反重力".into()), true);
    let caller_b = CallerCard::new("codex", "conv-b", Some("Codex".into()), true);
    let disc = DisconnectSignal::new();

    // 1. Caller A starts session at epoch_a, then releases; Caller B starts at epoch_b.
    let obs_a = dispatcher.handle_request(
        make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller_a.clone())),
        &disc,
    );
    let epoch_a = obs_a.result.unwrap()["control_epoch"].as_u64().unwrap();
    dispatcher.handle_request(
        make_req(2, "desktop_control", json!({"action": "release"}), Some(caller_a)),
        &disc,
    );
    let obs_b = dispatcher.handle_request(
        make_req(3, "desktop_observe", json!({"view": "tree"}), Some(caller_b.clone())),
        &disc,
    );
    let epoch_b = obs_b.result.unwrap()["control_epoch"].as_u64().unwrap();
    assert!(epoch_b > epoch_a);

    // Stale hook signal from old epoch_a MUST return false and NEVER disrupt Caller B!
    let stops_before = backend.stops.load(Ordering::SeqCst);
    assert!(!dispatcher.signal_physical_takeover_if_current(epoch_a));
    assert!(!dispatcher.flush_physical_takeover());
    assert_eq!(backend.stops.load(Ordering::SeqCst), stops_before);

    // Current epoch signal succeeds, flushes cleanly once, and second flush is a strict no-op.
    assert!(dispatcher.signal_physical_takeover_if_current(epoch_b));
    assert!(dispatcher.flush_physical_takeover());
    assert!(!dispatcher.flush_physical_takeover());

    // 2. Simulate hook signaling `control_epoch` during readback right before backend returns `UnknownInFlight`.
    struct SignalDuringReadbackBackend {
        dispatcher_slot: Mutex<Option<Arc<DaemonDispatcher>>>,
        stops: AtomicUsize,
    }
    impl DesktopBackend for SignalDuringReadbackBackend {
        fn ocr_available(&self) -> bool { false }
        fn observe(&self, _req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            ObserveResult {
                ok: true,
                snapshot_id: Some("s9".into()),
                control_epoch: Some(control_epoch),
                ..Default::default()
            }
        }
        fn check_hard_forbidden(&self, _target: &OperationTarget) -> Option<String> { None }
        fn execute_type_text(
            &self,
            _target: &ElementRef,
            _text: &str,
            _before: Option<&aerodesk_protocol::BeforeCondition>,
            _expect: Option<&aerodesk_protocol::ExpectCondition>,
            control_epoch: u64,
            _disconnect: &DisconnectSignal,
        ) -> TypeTextExecutionOutcome {
            if let Some(d) = self.dispatcher_slot.lock().unwrap().as_ref() {
                assert!(d.signal_physical_takeover_if_current(control_epoch));
            }
            TypeTextExecutionOutcome::UnknownInFlight {
                reason: "interrupted during readback window".into(),
            }
        }
        fn emergency_stop_and_release_keys(&self, _new_epoch: u64) {
            self.stops.fetch_add(1, Ordering::SeqCst);
        }
        fn set_glow_state(&self, _state: GlowVisualState) {}
    }

    let ledger2 = test_ledger("takeover_unknown_merge");
    let sig_backend = Arc::new(SignalDuringReadbackBackend {
        dispatcher_slot: Mutex::new(None),
        stops: AtomicUsize::new(0),
    });
    let disp2 = Arc::new(DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger2),
        sig_backend.clone(),
    ));
    *sig_backend.dispatcher_slot.lock().unwrap() = Some(Arc::clone(&disp2));
    disp2.handle_request(
        make_req(10, "desktop_observe", json!({"view": "tree"}), Some(caller_b.clone())),
        &disc,
    );
    let act_u = disp2.handle_request(
        make_req(
            11,
            "desktop_act_batch",
            json!({
                "operation_id": "op-readback-race",
                "steps": [{"action": "type_text", "target": {"ref": "@s9:e1"}, "text": "测试"}]
            }),
            Some(caller_b.clone()),
        ),
        &disc,
    );
    assert_eq!(act_u.result.unwrap()["phase"], "unknown");
    // Watcher arriving late finds pending already merged -> strict no-op!
    assert!(!disp2.flush_physical_takeover());
    // Session MUST stay locked in UserTakeover (model observe MUST be rejected with user_control)!
    let blocked_obs = disp2.handle_request(
        make_req(12, "desktop_observe", json!({"view": "tree"}), Some(caller_b)),
        &disc,
    );
    let bo: ObserveResult = serde_json::from_value(blocked_obs.result.unwrap()).unwrap();
    assert!(!bo.ok);
    assert_eq!(bo.code, Some(ErrorCode::UserControl));

    let _ = std::fs::remove_file(&ledger_path);
    let _ = std::fs::remove_file(&ledger2);
}

#[test]
fn desktop_skill_proactive_recall_dedup_counter_example_and_crud_never_claims_desktop() {
    let ledger_path = test_ledger("skill_proactive");
    let skill_path = std::env::temp_dir()
        .join("aerodesk_tests")
        .join(format!("skills_{}.json", uuid::Uuid::new_v4()));
    let backend = Arc::new(FakeBackend::new());
    let mutex = Arc::new(LocalTestMutexProvider::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        mutex.clone(),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    )
    .with_skill_store(SkillStore::open(&skill_path).unwrap());

    assert!(dispatcher.capabilities().iter().any(|c| c == "desktop_skill"));
    let caller = CallerCard::new("antigravity", "conv-skill", Some("AGY".into()), true);
    let disc = DisconnectSignal::new();

    // 1. desktop_skill(list/get/save/mark/rollback) works without acquiring desktop lock or lighting glow
    let list_res: SkillResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(1, "desktop_skill", json!({"action": "list", "app": "chrome.exe"}), Some(caller.clone())),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(list_res.ok);
    assert!(list_res.hints.iter().any(|h| h.skill_id == "web.model_speed_selector"));
    assert!(!mutex.is_held(), "desktop_skill must never claim desktop mutex");
    assert!(backend.glow_history.lock().unwrap().is_empty());

    // Save a custom skill for notepad.exe and verify proactive recall + same-window dedup
    let custom = DesktopSkill {
        skill_id: "notepad.test_tip".into(),
        version: 1,
        status: SkillStatus::Active,
        title: "记事本快速核验".into(),
        match_apps: vec!["notepad.exe".into()],
        match_title_keywords: vec!["记事本".into()],
        applicable_scope: "记事本草稿核验".into(),
        counter_examples: vec!["只读归档".into()],
        required_scope: SkillScopeTag::ReadOnly,
        requests_permission_expansion: false,
        summary_hint: "输入前核对光标在正文区。".into(),
        steps: vec!["检查编辑框聚焦".into()],
        checkpoints: vec!["正文区已聚焦".into()],
        failure_fallback: "未聚焦则先点击正文区".into(),
        winter_binding: None,
        source_event_id: None,
        stats: SkillStats::default(),
    };
    let save_res: SkillResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    2,
                    "desktop_skill",
                    json!({"action": "save", "skill": custom}),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(save_res.ok);
    assert!(!mutex.is_held());

    // First observe on matching notepad window proactively injects the hint
    let obs1: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(make_req(3, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())), &disc)
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs1.ok);
    assert_eq!(obs1.skill_hints.len(), 1);
    assert_eq!(obs1.skill_hints[0].skill_id, "notepad.test_tip");
    assert_eq!(obs1.skill_hints[0].checkpoint.as_deref(), Some("正文区已聚焦"));

    // Second observe on the exact same unchanged window within same epoch deduplicates (0 repeat hints)
    let obs2: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(make_req(4, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())), &disc)
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs2.ok);
    assert!(obs2.skill_hints.is_empty(), "same window in same epoch must dedup skill_hints");

    // Visual banner received trusted preauthorized=false (never auto-true from AuthorizationScope::default)
    let banners = backend.banner_history.lock().unwrap().clone();
    assert!(!banners.is_empty());
    assert!(banners.iter().all(|b| !b.preauthorized));

    // Normal release triggers mark_visual_release exactly once
    let _ = dispatcher.handle_request(
        make_req(5, "desktop_control", json!({"action": "release"}), Some(caller.clone())),
        &disc,
    );
    assert_eq!(backend.visual_releases.lock().unwrap().len(), 1);

    // ReadOnly scope blocks saving/marking skills
    let ro_save: SkillResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    6,
                    "desktop_skill",
                    json!({"action": "mark", "skill_id": "notepad.test_tip", "success": false, "scope": {"mode": "read_only"}}),
                    Some(caller),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!ro_save.ok);
    assert_eq!(ro_save.code, Some(ErrorCode::ScopeDenied));

    let _ = std::fs::remove_file(&ledger_path);
    let _ = std::fs::remove_file(&skill_path);
}

#[test]
fn remote_control_hold_preempts_ai_blocks_new_claims_and_never_auto_resumes() {
    let ledger_path = test_ledger("remote_priority");
    let backend = Arc::new(FakeBackend::new());
    let mutex = Arc::new(LocalTestMutexProvider::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        mutex.clone(),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let caller = CallerCard::new("antigravity", "conv-r", Some("AGY".into()), true);
    let disc = DisconnectSignal::new();

    // Active AI session
    let obs = dispatcher.handle_request(
        make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
        &disc,
    );
    assert_eq!(obs.result.unwrap()["ok"], true);
    assert!(mutex.is_held());

    // Business channel MUST NOT invoke remote_hold
    let bad_channel = dispatcher.handle_request(
        make_req(2, "desktop_control", json!({"action": "remote_hold"}), Some(caller.clone())),
        &disc,
    );
    assert_eq!(bad_channel.error.unwrap().code, ErrorCode::ProtocolError);

    // Control channel engages remote_hold even without caller -> immediately preempts AI, releases mutex, notifies backend
    let hold_resp = dispatcher.handle_request(
        IpcRequest {
            id: 3,
            method: "desktop_control".into(),
            params: json!({"action": "remote_hold", "reason": "猫猫连线远控热键接管"}),
            caller: None,
            channel: IpcChannelKind::Control,
        },
        &disc,
    );
    let hold_res: ControlResult = serde_json::from_value(hold_resp.result.unwrap()).unwrap();
    assert!(hold_res.ok);
    assert_eq!(hold_res.state, "user_takeover");
    assert!(!mutex.is_held(), "remote_hold must release OS mutex immediately");
    assert_eq!(backend.remote_holds.lock().unwrap().last().copied(), Some(true));
    assert!(backend.visual_releases.lock().unwrap().is_empty(), "remote preemption is NOT a normal completion");

    // New AI attempts during remote hold are rejected with UserControl
    let blocked: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(make_req(4, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())), &disc)
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!blocked.ok);
    assert_eq!(blocked.code, Some(ErrorCode::UserControl));

    // Release remote hold -> returns to idle, never auto-resumes prior AI session
    let rel_resp = dispatcher.handle_request(
        IpcRequest {
            id: 5,
            method: "desktop_control".into(),
            params: json!({"action": "remote_release"}),
            caller: None,
            channel: IpcChannelKind::Control,
        },
        &disc,
    );
    let rel_res: ControlResult = serde_json::from_value(rel_resp.result.unwrap()).unwrap();
    assert!(rel_res.ok);
    assert_eq!(rel_res.state, "idle");
    assert_eq!(backend.remote_holds.lock().unwrap().last().copied(), Some(false));
    assert!(!mutex.is_held());

    // Old snapshot @s8:e2 is invalidated and cannot sneak back in
    let stale_act: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    6,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-after-remote",
                        "steps": [{"action": "type_text", "target": {"ref": "@s8:e2"}, "text": "x"}]
                    }),
                    Some(caller),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(stale_act.code, Some(ErrorCode::StaleRef));

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn copy_to_clipboard_enforces_scope_and_image_mode_and_unknown_in_flight_pauses_session() {
    let ledger_path = test_ledger("clip_and_unknown");
    let backend = Arc::new(FakeBackend::new());
    let mutex = Arc::new(LocalTestMutexProvider::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        mutex.clone(),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let caller = CallerCard::new("antigravity", "conv-cu", Some("AGY".into()), true);
    let disc = DisconnectSignal::new();

    // 1. ReadOnly scope cannot copy_to_clipboard on observe or zoom (0 desktop lock claimed)
    let ro_obs: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    1,
                    "desktop_observe",
                    json!({"view": "image", "copy_to_clipboard": true, "scope": {"mode": "read_only"}}),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ro_obs.code, Some(ErrorCode::ScopeDenied));
    assert!(!mutex.is_held());

    let ro_zoom: ZoomResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    2,
                    "desktop_zoom",
                    json!({"snapshot_id": "s8", "region": [0, 0, 100, 100], "copy_to_clipboard": true, "scope": {"mode": "read_only"}}),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ro_zoom.code, Some(ErrorCode::ScopeDenied));
    assert!(!mutex.is_held());

    // 2. observe(copy_to_clipboard=true) without view=image or region is rejected as InvalidParams
    let bad_view: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    3,
                    "desktop_observe",
                    json!({"view": "tree", "copy_to_clipboard": true}),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(bad_view.code, Some(ErrorCode::InvalidParams));
    assert!(!mutex.is_held());

    // 3. UnknownInFlight pauses session so subsequent desktop_windows does NOT silently re-light glow
    let _ = dispatcher.handle_request(
        make_req(4, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
        &disc,
    );
    backend.set_next_outcome(TypeTextExecutionOutcome::UnknownInFlight {
        reason: "lost response".into(),
    });
    let unk: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    5,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-unk-pause",
                        "steps": [{"action": "type_text", "target": {"ref": "@s8:e2"}, "text": "hi"}]
                    }),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unk.phase, ActionPhase::Unknown);
    assert_eq!(
        unk.owner.as_ref().and_then(|o| o.pause_reason.as_deref()),
        Some("unknown_in_flight")
    );
    assert!(
        unk.message.as_deref().unwrap_or("").contains("can_resume=true")
            && unk.message.as_deref().unwrap_or("").contains("严禁重复执行"),
        "unknown pause message must guide conditional status/resume check: {:?}",
        unk.message
    );
    assert_eq!(backend.glow_history.lock().unwrap().last().copied(), Some(GlowVisualState::Hidden));
    let glows_before = backend.glow_history.lock().unwrap().len();

    let next_win: WindowsResult = serde_json::from_value(
        dispatcher
            .handle_request(make_req(6, "desktop_windows", json!({}), Some(caller)), &disc)
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!next_win.ok);
    assert_eq!(next_win.code, Some(ErrorCode::SessionPaused));
    assert_eq!(
        next_win.owner.as_ref().and_then(|o| o.pause_reason.as_deref()),
        Some("unknown_in_flight")
    );
    assert_eq!(
        backend.glow_history.lock().unwrap().len(),
        glows_before,
        "UnknownInFlight paused session must NEVER silently re-light glow on next list_windows"
    );

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn read_endpoints_discard_payload_on_midflight_remote_preemption_while_preserving_clipboard_fact() {
    use std::sync::Barrier;

    struct BarrierReadBackend {
        enter_barrier: Arc<Barrier>,
        exit_barrier: Arc<Barrier>,
        arm_barrier: Arc<std::sync::atomic::AtomicBool>,
    }

    impl DesktopBackend for BarrierReadBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn list_windows(&self, _req: &WindowsRequest, control_epoch: u64) -> WindowsResult {
            if self.arm_barrier.load(Ordering::SeqCst) {
                self.enter_barrier.wait();
                self.exit_barrier.wait();
            }
            WindowsResult {
                ok: true,
                windows: vec![WindowSummary {
                    window_id: "w_secret".into(),
                    hwnd: 1,
                    pid: 2,
                    app: "notepad.exe".into(),
                    title: "敏感标题".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 400, 300],
                }],
                tray_items: Vec::new(),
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
        fn observe(&self, req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            if self.arm_barrier.load(Ordering::SeqCst) {
                self.enter_barrier.wait();
                self.exit_barrier.wait();
            }
            ObserveResult {
                ok: true,
                snapshot_id: Some("s_bar".into()),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: "w_secret".into(),
                    hwnd: 1,
                    pid: 2,
                    app: "notepad.exe".into(),
                    title: "敏感标题".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 400, 300],
                }),
                page_url: Some("https://example.invalid/private".into()),
                elements: vec![UiElementSummary {
                    element_ref: ElementRef::parse("@s_bar:e1").unwrap(),
                    role: "Edit".into(),
                    name: "敏感框".into(),
                    value_preview: Some("secret".into()),
                    editable: true,
                    focused: true,
                    enabled: None,
                    selected: None,
                    checked: None,
                    expanded: None,
                    aria_role: None,
                    invokable: None,
                    bounds: [0, 0, 100, 30],
                }],
                image: Some(aerodesk_protocol::ImagePayload {
                    image_id: "img_bar".into(),
                    mime_type: "image/png".into(),
                    width: 100,
                    height: 100,
                    virtual_origin: [0, 0],
                    scale: [1.0, 1.0],
                    data_base64: "AAAA".into(),
                }),
                copied_to_clipboard: req.copy_to_clipboard,
                skill_hints: Vec::new(),
                truncated: false,
                code: None,
                message: None,
                next: None,
                owner: None,
            }
        }
        fn zoom(&self, req: &ZoomRequest, control_epoch: u64) -> ZoomResult {
            if self.arm_barrier.load(Ordering::SeqCst) {
                self.enter_barrier.wait();
                self.exit_barrier.wait();
            }
            ZoomResult {
                ok: true,
                snapshot_id: Some(req.snapshot_id.clone()),
                control_epoch: Some(control_epoch),
                image: Some(aerodesk_protocol::ImagePayload {
                    image_id: "crop_bar".into(),
                    mime_type: "image/png".into(),
                    width: 50,
                    height: 50,
                    virtual_origin: [0, 0],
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
        fn check_hard_forbidden(&self, _target: &OperationTarget) -> Option<String> {
            None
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
            TypeTextExecutionOutcome::Confirmed { matched_text_len: 0 }
        }
        fn emergency_stop_and_release_keys(&self, _new_epoch: u64) {}
        fn set_glow_state(&self, _state: GlowVisualState) {}
    }

    let ledger_path = test_ledger("barrier_reads");
    let enter = Arc::new(Barrier::new(2));
    let exit = Arc::new(Barrier::new(2));
    let arm = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let backend = Arc::new(BarrierReadBackend {
        enter_barrier: Arc::clone(&enter),
        exit_barrier: Arc::clone(&exit),
        arm_barrier: Arc::clone(&arm),
    });
    let dispatcher = Arc::new(DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend,
    ));
    let caller = CallerCard::new("antigravity", "conv-bar", Some("AGY".into()), true);
    let disc = DisconnectSignal::new();

    // 1. Mid-flight remote_hold during desktop_observe(copy_to_clipboard=true) discards image/window/elements
    //    AND truthfully preserves `copied_to_clipboard: true`.
    let d1 = Arc::clone(&dispatcher);
    let e1 = Arc::clone(&enter);
    let x1 = Arc::clone(&exit);
    let preempt_obs = thread::spawn(move || {
        e1.wait();
        let _ = d1.handle_request(
            IpcRequest {
                id: 901,
                method: "desktop_control".into(),
                params: json!({"action": "remote_hold", "reason": "远控介入"}),
                caller: None,
                channel: IpcChannelKind::Control,
            },
            &DisconnectSignal::new(),
        );
        x1.wait();
    });
    let obs_resp = dispatcher.handle_request(
        make_req(
            1,
            "desktop_observe",
            json!({"view": "image", "copy_to_clipboard": true}),
            Some(caller.clone()),
        ),
        &disc,
    );
    preempt_obs.join().unwrap();
    let obs: ObserveResult = serde_json::from_value(obs_resp.result.unwrap()).unwrap();
    assert!(!obs.ok);
    assert_eq!(obs.code, Some(ErrorCode::UserControl));
    assert!(obs.window.is_none());
    assert!(obs.elements.is_empty());
    assert!(obs.image.is_none());
    assert!(obs.page_url.is_none());
    assert!(obs.copied_to_clipboard, "must truthfully retain clipboard mutation fact");

    // Release remote hold before testing windows & zoom
    let _ = dispatcher.handle_request(
        IpcRequest {
            id: 902,
            method: "desktop_control".into(),
            params: json!({"action": "remote_release"}),
            caller: None,
            channel: IpcChannelKind::Control,
        },
        &disc,
    );

    // 2. Mid-flight remote_hold during desktop_windows discards window list cleanly
    let d2 = Arc::clone(&dispatcher);
    let e2 = Arc::clone(&enter);
    let x2 = Arc::clone(&exit);
    let preempt_win = thread::spawn(move || {
        e2.wait();
        let _ = d2.handle_request(
            IpcRequest {
                id: 903,
                method: "desktop_control".into(),
                params: json!({"action": "remote_hold"}),
                caller: None,
                channel: IpcChannelKind::Control,
            },
            &DisconnectSignal::new(),
        );
        x2.wait();
    });
    let win_resp = dispatcher.handle_request(
        make_req(2, "desktop_windows", json!({}), Some(caller.clone())),
        &disc,
    );
    preempt_win.join().unwrap();
    let win: WindowsResult = serde_json::from_value(win_resp.result.unwrap()).unwrap();
    assert!(!win.ok);
    assert_eq!(win.code, Some(ErrorCode::UserControl));
    assert!(win.windows.is_empty());
    assert!(win.tray_items.is_empty());

    let _ = dispatcher.handle_request(
        IpcRequest {
            id: 904,
            method: "desktop_control".into(),
            params: json!({"action": "remote_release"}),
            caller: None,
            channel: IpcChannelKind::Control,
        },
        &disc,
    );

    // 3. Establish valid snapshot (barrier disarmed), then preempt mid-zoom
    arm.store(false, Ordering::SeqCst);
    let ok_obs = dispatcher.handle_request(
        make_req(3, "desktop_observe", json!({"view": "image"}), Some(caller.clone())),
        &disc,
    );
    assert_eq!(ok_obs.result.unwrap()["ok"], true);

    arm.store(true, Ordering::SeqCst);
    let d3 = Arc::clone(&dispatcher);
    let e3 = Arc::clone(&enter);
    let x3 = Arc::clone(&exit);
    let preempt_zoom = thread::spawn(move || {
        e3.wait();
        let _ = d3.handle_request(
            IpcRequest {
                id: 905,
                method: "desktop_control".into(),
                params: json!({"action": "remote_hold"}),
                caller: None,
                channel: IpcChannelKind::Control,
            },
            &DisconnectSignal::new(),
        );
        x3.wait();
    });
    let zoom_resp = dispatcher.handle_request(
        make_req(
            4,
            "desktop_zoom",
            json!({"snapshot_id": "s_bar", "region": [0, 0, 50, 50], "copy_to_clipboard": true}),
            Some(caller),
        ),
        &disc,
    );
    preempt_zoom.join().unwrap();
    let zoom: ZoomResult = serde_json::from_value(zoom_resp.result.unwrap()).unwrap();
    assert!(!zoom.ok);
    assert_eq!(zoom.code, Some(ErrorCode::UserControl));
    assert!(zoom.image.is_none());
    assert!(zoom.copied_to_clipboard);

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn idle_act_batch_never_claims_lock_and_browser_observe_populates_page_url() {
    let ledger_path = test_ledger("idle_batch_and_page_url");
    let backend = Arc::new(FakeBackend::new());
    let mutex = Arc::new(LocalTestMutexProvider::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        mutex.clone(),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let caller = CallerCard::new("antigravity", "conv-url", Some("AGY".into()), true);
    let disc = DisconnectSignal::new();

    // 1. Blind act_batch from Idle MUST return StaleRef WITHOUT claiming OS mutex!
    let blind: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    1,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-idle-blind",
                        "steps": [{"action": "type_text", "target": {"ref": "@s8:e2"}, "text": "x"}]
                    }),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!blind.ok);
    assert_eq!(blind.code, Some(ErrorCode::StaleRef));
    assert!(!mutex.is_held(), "idle blind act_batch must NEVER lock global mutex");

    // 2. Observing Chrome with an address bar Edit populates ObserveResult.page_url automatically
    backend.set_next_observe(ObserveResult {
        ok: true,
        snapshot_id: Some("s_chrome".into()),
        control_epoch: Some(2),
        window: Some(WindowSummary {
            window_id: "w_chrome".into(),
            hwnd: 888,
            pid: 9001,
            app: "chrome.exe".into(),
            title: "Example - Google Chrome".into(),
            focused: true,
            non_activating: false,
            bounds: [0, 0, 1280, 800],
        }),
        page_url: None,
        elements: vec![UiElementSummary {
            element_ref: ElementRef::parse("@s_chrome:e1").unwrap(),
            role: "Edit".into(),
            name: "地址和搜索栏".into(),
            value_preview: Some("https://x.com/example".into()),
            editable: true,
            focused: false,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [160, 52, 720, 32],
        }],
        ..Default::default()
    });
    let obs: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(make_req(2, "desktop_observe", json!({"view": "tree"}), Some(caller)), &disc)
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs.ok);
    assert_eq!(obs.page_url.as_deref(), Some("https://x.com/example"));

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn browser_page_url_rejects_non_address_edits_accounts_and_excludes_lookalike_chatgpt_pages() {
    let ledger_path = test_ledger("page_url_strict_and_domain_filter");
    let backend = Arc::new(FakeBackend::new());
    let mutex = Arc::new(LocalTestMutexProvider::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        mutex,
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let caller = CallerCard::new("antigravity", "conv-url-strict", Some("AGY".into()), true);
    let disc = DisconnectSignal::new();

    // 1. Page-top non-address Edits (email, searchbox, dotted draft) MUST NOT be reported as page_url
    backend.set_next_observe(ObserveResult {
        ok: true,
        snapshot_id: Some("s_non_addr".into()),
        control_epoch: Some(1),
        window: Some(WindowSummary {
            window_id: "w_chrome_1".into(),
            hwnd: 901,
            pid: 9001,
            app: "chrome.exe".into(),
            title: "Settings - Google Chrome".into(),
            focused: true,
            non_activating: false,
            bounds: [0, 0, 1280, 800],
        }),
        page_url: None,
        elements: vec![
            UiElementSummary {
                element_ref: ElementRef::parse("@s_non_addr:e1").unwrap(),
                role: "Edit".into(),
                name: "邮箱".into(),
                value_preview: Some("alice@example.com".into()),
                editable: true,
                focused: false,
                enabled: None,
                selected: None,
                checked: None,
                expanded: None,
                aria_role: None,
                invokable: None,
                bounds: [100, 80, 300, 32],
            },
            UiElementSummary {
                element_ref: ElementRef::parse("@s_non_addr:e2").unwrap(),
                role: "Edit".into(),
                name: "Search".into(),
                value_preview: Some("https://spoofed.example/".into()),
                editable: true,
                focused: false,
                enabled: None,
                selected: None,
                checked: None,
                expanded: None,
                aria_role: Some("searchbox".into()),
                invokable: None,
                bounds: [120, 110, 300, 32],
            },
            UiElementSummary {
                element_ref: ElementRef::parse("@s_non_addr:e3").unwrap(),
                role: "Edit".into(),
                name: "地址和搜索栏".into(),
                value_preview: Some("alice@openai.com".into()),
                editable: true,
                focused: false,
                enabled: None,
                selected: None,
                checked: None,
                expanded: None,
                aria_role: None,
                invokable: None,
                bounds: [160, 52, 720, 32],
            },
            UiElementSummary {
                element_ref: ElementRef::parse("@s_non_addr:e4").unwrap(),
                role: "Edit".into(),
                name: "Address and search bar".into(),
                value_preview: Some("v6.2".into()),
                editable: true,
                focused: false,
                enabled: None,
                selected: None,
                checked: None,
                expanded: None,
                aria_role: None,
                invokable: None,
                bounds: [160, 52, 720, 32],
            },
        ],
        ..Default::default()
    });
    let obs1: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs1.ok);
    assert!(obs1.page_url.is_none(), "non-address edits and accounts must not become page_url: {:?}", obs1.page_url);

    // 2. Lookalike title "ChatGPT Notes" hosted on github.com MUST NOT surface ChatGPT skill hint
    backend.set_next_observe(ObserveResult {
        ok: true,
        snapshot_id: Some("s_lookalike".into()),
        control_epoch: Some(1),
        window: Some(WindowSummary {
            window_id: "w_chrome_1".into(),
            hwnd: 901,
            pid: 9001,
            app: "chrome.exe".into(),
            title: "ChatGPT 笔记 - Google Chrome".into(),
            focused: true,
            non_activating: false,
            bounds: [0, 0, 1280, 800],
        }),
        page_url: None,
        elements: vec![UiElementSummary {
            element_ref: ElementRef::parse("@s_lookalike:e1").unwrap(),
            role: "Edit".into(),
            name: "地址和搜索栏".into(),
            value_preview: Some("github.com/demo/chatgpt-notes".into()),
            editable: true,
            focused: false,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [160, 52, 720, 32],
        }],
        ..Default::default()
    });
    let obs2: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(2, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs2.ok);
    assert_eq!(obs2.page_url.as_deref(), Some("https://github.com/demo/chatgpt-notes"));
    assert!(
        !obs2.skill_hints.iter().any(|h| h.skill_id == "web.model_speed_selector"),
        "lookalike ChatGPT title on github.com must NOT trigger ChatGPT skill hint"
    );

    // 3. Genuine chatgpt.com URL surfaces web.model_speed_selector cleanly
    backend.set_next_observe(ObserveResult {
        ok: true,
        snapshot_id: Some("s_real_gpt".into()),
        control_epoch: Some(1),
        window: Some(WindowSummary {
            window_id: "w_chrome_1".into(),
            hwnd: 901,
            pid: 9001,
            app: "chrome.exe".into(),
            title: "ChatGPT - Google Chrome".into(),
            focused: true,
            non_activating: false,
            bounds: [0, 0, 1280, 800],
        }),
        page_url: None,
        elements: vec![UiElementSummary {
            element_ref: ElementRef::parse("@s_real_gpt:e1").unwrap(),
            role: "Edit".into(),
            name: "Address and search bar".into(),
            value_preview: Some("https://chatgpt.com/c/demo".into()),
            editable: true,
            focused: false,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [160, 52, 720, 32],
        }],
        ..Default::default()
    });
    let obs3: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(3, "desktop_observe", json!({"view": "tree"}), Some(caller)),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs3.ok);
    assert_eq!(obs3.page_url.as_deref(), Some("https://chatgpt.com/c/demo"));
    assert!(
        obs3.skill_hints.iter().any(|h| h.skill_id == "web.model_speed_selector"),
        "genuine chatgpt.com page MUST surface web.model_speed_selector"
    );

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn editable_browser_address_bar_surfaces_set_value_hint_once_and_respects_scope_and_non_editable() {
    let ledger_path = test_ledger("browser_addr_bar_hint");
    let skill_path = ledger_path.with_extension("skills.json");
    let backend = Arc::new(FakeBackend::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    )
    .with_skill_store(SkillStore::open(&skill_path).unwrap());
    let caller = CallerCard::new("antigravity", "conv-addr-hint", Some("AGY".into()), true);
    let disc = DisconnectSignal::new();

    let chrome_window = WindowSummary {
        window_id: "w_chrome_ntp".into(),
        hwnd: 902,
        pid: 9002,
        app: "chrome.exe".into(),
        title: "新标签页 - Google Chrome".into(),
        focused: true,
        non_activating: false,
        bounds: [0, 0, 1280, 800],
    };

    // 1. Read-only address bar (`editable: false`) or page searchbox must NOT surface set_value hint
    backend.set_next_observe(ObserveResult {
        ok: true,
        snapshot_id: Some("s_addr_1".into()),
        control_epoch: Some(1),
        window: Some(chrome_window.clone()),
        elements: vec![
            UiElementSummary {
                element_ref: ElementRef::parse("@s_addr_1:e1").unwrap(),
                role: "Edit".into(),
                name: "地址和搜索栏".into(),
                value_preview: None,
                editable: false,
                focused: false,
                enabled: None,
                selected: None,
                checked: None,
                expanded: None,
                aria_role: None,
                invokable: None,
                bounds: [160, 52, 720, 32],
            },
            UiElementSummary {
                element_ref: ElementRef::parse("@s_addr_1:e2").unwrap(),
                role: "Edit".into(),
                name: "地址栏搜索".into(),
                value_preview: None,
                editable: true,
                focused: false,
                enabled: None,
                selected: None,
                checked: None,
                expanded: None,
                aria_role: Some("searchbox".into()),
                invokable: None,
                bounds: [160, 52, 720, 32],
            },
        ],
        ..Default::default()
    });
    let obs_non_editable: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs_non_editable.ok);
    assert!(
        !obs_non_editable
            .skill_hints
            .iter()
            .any(|h| h.skill_id == "web.address_bar_set_value"),
        "non-editable address bar or searchbox must NOT surface address-bar set_value hint"
    );

    // 2. Editable verified address bar under ReadOnly scope must NOT surface write hint
    let editable_addr_obs = ObserveResult {
        ok: true,
        snapshot_id: Some("s_addr_2".into()),
        control_epoch: Some(1),
        window: Some(chrome_window.clone()),
        elements: vec![UiElementSummary {
            element_ref: ElementRef::parse("@s_addr_2:e1").unwrap(),
            role: "Edit".into(),
            name: "地址和搜索栏".into(),
            value_preview: None,
            editable: true,
            focused: true,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [160, 52, 720, 32],
        }],
        ..Default::default()
    };
    backend.set_next_observe(editable_addr_obs.clone());
    let obs_ro: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    2,
                    "desktop_observe",
                    json!({"view": "tree", "scope": {"mode": "read_only"}}),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs_ro.ok);
    assert!(
        !obs_ro
            .skill_hints
            .iter()
            .any(|h| h.skill_id == "web.address_bar_set_value"),
        "ReadOnly scope must NOT surface writable address-bar set_value hint"
    );

    // 3. Editable verified address bar under writable scope surfaces hint once, then deduplicates
    backend.set_next_observe(editable_addr_obs.clone());
    let obs_writable: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(3, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs_writable.ok);
    let addr_hint = obs_writable
        .skill_hints
        .iter()
        .find(|h| h.skill_id == "web.address_bar_set_value")
        .expect("editable verified address bar must surface web.address_bar_set_value");
    assert!(addr_hint.summary_hint.contains("set_value"));
    assert!(addr_hint.summary_hint.contains("value_equals"));

    backend.set_next_observe(editable_addr_obs);
    let obs_repeat: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(4, "desktop_observe", json!({"view": "tree"}), Some(caller)),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs_repeat.ok);
    assert!(
        !obs_repeat
            .skill_hints
            .iter()
            .any(|h| h.skill_id == "web.address_bar_set_value"),
        "repeated observe on same window title must deduplicate web.address_bar_set_value"
    );

    let _ = std::fs::remove_file(&skill_path);
    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn editable_mismatch_keeps_session_active_glow_lit_and_records_non_replayable_ledger() {
    let ledger_path = test_ledger("editable_mismatch_active");
    let backend = Arc::new(FakeBackend::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let caller = CallerCard::new("antigravity", "conv-mismatch", Some("AGY".into()), true);
    let disc = DisconnectSignal::new();

    // 1. Initial observe establishes active session + snapshot s8
    let obs: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(make_req(1, "desktop_observe", json!({}), Some(caller.clone())), &disc)
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs.ok);
    let epoch_before = dispatcher.epoch_handle().load(Ordering::SeqCst);

    // 2. TypeText returns EditableMismatch (e.g. Chrome address-bar autocomplete):
    //    MUST NOT pause session, bump epoch, or hide glow; MUST attach post_observe when Auto!
    backend.set_next_outcome(TypeTextExecutionOutcome::EditableMismatch {
        evidence: Evidence {
            check: Some("readback_mismatch".into()),
            matched: Some(false),
            verified_prefix_chars: Some(1),
            note: Some("address bar autocompleted to history entry".into()),
        },
        reason: "编辑框读回值与预期不符（自动补全），会话保持活跃。".into(),
    });
    backend.set_next_observe(ObserveResult {
        ok: true,
        snapshot_id: Some("s9_post".into()),
        control_epoch: Some(epoch_before),
        window: Some(WindowSummary {
            window_id: "w7".into(),
            hwnd: 777,
            pid: 4242,
            app: "chrome.exe".into(),
            title: "新标签页 - Google Chrome".into(),
            focused: true,
            non_activating: false,
            bounds: [0, 0, 1280, 800],
        }),
        elements: vec![UiElementSummary {
            element_ref: ElementRef::parse("@s9_post:e1").unwrap(),
            role: "Edit".into(),
            name: "地址和搜索栏".into(),
            value_preview: Some("https://example.org/".into()),
            editable: true,
            focused: true,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [160, 52, 720, 32],
        }],
        ..Default::default()
    });

    let res: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    2,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-addr-mismatch",
                        "post_observe": "auto",
                        "steps": [{
                            "action": "type_text",
                            "target": {"ref": "@s8:e2"},
                            "text": "h"
                        }]
                    }),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!res.ok);
    assert_eq!(res.phase, ActionPhase::Failed);
    assert_eq!(res.effect, ActionEffect::Partial);
    assert_eq!(res.code, Some(ErrorCode::ValueMismatch));
    assert_eq!(res.next, Some(NextHint::InspectTarget));
    assert_eq!(res.stopped_at, Some(1));
    assert_eq!(
        dispatcher.epoch_handle().load(Ordering::SeqCst),
        epoch_before,
        "EditableMismatch must NOT bump control_epoch"
    );
    assert_eq!(
        backend.stops.load(Ordering::SeqCst),
        0,
        "EditableMismatch must NOT trigger emergency stop"
    );
    assert_eq!(
        backend.glow_history.lock().unwrap().last().copied(),
        Some(GlowVisualState::ActiveMonochrome),
        "EditableMismatch must keep glow lit"
    );
    let po = res.post_observe.as_ref().expect("auto post_observe on EditableMismatch");
    assert_eq!(po.snapshot_id, "s9_post");
    assert_eq!(po.page_url.as_deref(), Some("https://example.org/"));

    // 3. Session remains Active (no status->resume ceremony needed) and new snapshot ref works immediately!
    let status: StatusResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    3,
                    "desktop_status",
                    json!({"operation_id": "op-addr-mismatch"}),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(status.owner.as_ref().unwrap().state, "active");
    let ledger_op = status.operation.expect("mismatch recorded in ledger");
    assert_eq!(ledger_op.code, Some(ErrorCode::ValueMismatch));
    assert!(
        ledger_op.post_observe.is_none(),
        "ledger MUST strip ephemeral post_observe payload"
    );

    // 4. Replaying same operation_id never re-executes; new operation_id using @s9_post:e1 succeeds directly
    let writes_before_replay = backend.written_count.load(Ordering::SeqCst);
    let replay: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    4,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-addr-mismatch",
                        "post_observe": "none",
                        "steps": [{
                            "action": "type_text",
                            "target": {"ref": "@s8:e2"},
                            "text": "h"
                        }]
                    }),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(replay.code, Some(ErrorCode::ValueMismatch));
    assert_eq!(backend.written_count.load(Ordering::SeqCst), writes_before_replay);

    let follow_up: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    5,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-follow-up-ok",
                        "post_observe": "auto",
                        "steps": [{
                            "action": "type_text",
                            "target": {"ref": "@s9_post:e1"},
                            "text": "ok"
                        }]
                    }),
                    Some(caller),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(follow_up.ok);
    assert!(
        follow_up.post_observe.is_none(),
        "Auto post_observe skips confirmed plain type_text to avoid context bloat"
    );

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn post_observe_preserves_submitted_phase_and_drops_snapshot_on_mid_takeover() {
    struct PostObsBackend {
        observe_reqs: Mutex<Vec<ObserveRequest>>,
        next_step: Mutex<Option<StepExecutionOutcome>>,
        trigger_takeover_on_observe: Arc<std::sync::atomic::AtomicBool>,
        pending_takeover: Mutex<Option<Arc<AtomicU64>>>,
    }
    impl DesktopBackend for PostObsBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn observe(&self, req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            self.observe_reqs.lock().unwrap().push(req.clone());
            let idx = self.observe_reqs.lock().unwrap().len();
            if idx >= 2 && self.trigger_takeover_on_observe.load(Ordering::SeqCst) {
                if let Some(p) = self.pending_takeover.lock().unwrap().as_ref() {
                    p.store(control_epoch, Ordering::SeqCst);
                }
            }
            ObserveResult {
                ok: true,
                snapshot_id: Some(format!("s_po_{idx}")),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: "w_po".into(),
                    hwnd: 123,
                    pid: 1234,
                    app: "demo.exe".into(),
                    title: "Demo".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 1280, 800],
                }),
                ..Default::default()
            }
        }
        fn check_hard_forbidden(&self, _: &OperationTarget) -> Option<String> {
            None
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
            TypeTextExecutionOutcome::Confirmed { matched_text_len: 1 }
        }
        fn execute_step(
            &self,
            _: &ResolvedActStep,
            _: u64,
            _: &DisconnectSignal,
        ) -> StepExecutionOutcome {
            self.next_step
                .lock()
                .unwrap()
                .take()
                .unwrap_or(StepExecutionOutcome::Confirmed {
                    evidence: Evidence::default(),
                })
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
    }

    let ledger_path = test_ledger("post_observe_guards");
    let trigger = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let backend = Arc::new(PostObsBackend {
        observe_reqs: Mutex::new(Vec::new()),
        next_step: Mutex::new(None),
        trigger_takeover_on_observe: Arc::clone(&trigger),
        pending_takeover: Mutex::new(None),
    });
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    *backend.pending_takeover.lock().unwrap() = Some(dispatcher.pending_takeover_epoch_handle());
    let caller = CallerCard::new("antigravity", "conv-po", Some("AGY".into()), true);
    let disc = DisconnectSignal::new();

    let obs: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(make_req(1, "desktop_observe", json!({}), Some(caller.clone())), &disc)
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(obs.snapshot_id.as_deref(), Some("s_po_1"));

    // 1. SubmittedUnverified + post_observe="auto": attaches Brief tree snapshot WITHOUT turning Submitted into Succeeded
    *backend.next_step.lock().unwrap() = Some(StepExecutionOutcome::SubmittedUnverified {
        evidence: Evidence {
            check: Some("gesture_submitted".into()),
            ..Default::default()
        },
        reason: "已提交但未证明目标变化".into(),
    });
    let sub: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    2,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-sub-po",
                        "post_observe": "auto",
                        "steps": [{"action": "scroll", "delta_y": -120}]
                    }),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!sub.ok);
    assert_eq!(sub.phase, ActionPhase::Submitted);
    assert_eq!(sub.effect, ActionEffect::Unverified);
    assert_eq!(sub.post_observe.as_ref().unwrap().snapshot_id, "s_po_2");
    {
        let reqs = backend.observe_reqs.lock().unwrap();
        assert_eq!(reqs.last().unwrap().view, ObserveView::Tree);
        assert_eq!(reqs.last().unwrap().detail, DetailLevel::Brief);
    }

    // 2. If physical takeover happens mid-post_observe, stale snapshot MUST be dropped (never leaked)
    trigger.store(true, Ordering::SeqCst);
    let takeover_res: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    3,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-takeover-po",
                        "post_observe": "image",
                        "steps": [{"action": "click", "target": {"ref": "@s_po_2:e1"}}]
                    }),
                    Some(caller),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(takeover_res.ok);
    assert!(
        takeover_res.post_observe.is_none(),
        "post_observe captured across takeover MUST be dropped"
    );

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn recent_image_snapshots_allow_tree_interleave_readonly_older_zoom_and_evict_on_window_switch_or_release() {

    struct MultiFrameBackend {
        next_obs: Mutex<Option<ObserveResult>>,
        seen_zoom_snaps: Mutex<Vec<String>>,
        seen_max_edges: Mutex<Vec<Option<u32>>>,
    }
    impl DesktopBackend for MultiFrameBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn observe(&self, req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            self.seen_max_edges.lock().unwrap().push(req.max_edge);
            let mut obs = self.next_obs.lock().unwrap().take().unwrap();
            obs.control_epoch = Some(control_epoch);
            obs
        }
        fn zoom(&self, req: &ZoomRequest, control_epoch: u64) -> ZoomResult {
            self.seen_zoom_snaps
                .lock()
                .unwrap()
                .push(req.snapshot_id.clone());
            ZoomResult {
                ok: true,
                snapshot_id: Some(req.snapshot_id.clone()),
                control_epoch: Some(control_epoch),
                image: Some(ImagePayload {
                    image_id: format!("crop_{}", req.snapshot_id),
                    mime_type: "image/png".into(),
                    width: req.region[2] as u32,
                    height: req.region[3] as u32,
                    virtual_origin: [req.region[0], req.region[1]],
                    scale: [1.0, 1.0],
                    data_base64: String::new(),
                }),
                ocr_text: None,
                copied_to_clipboard: req.copy_to_clipboard,
                code: None,
                message: None,
                next: None,
                owner: None,
            }
        }
        fn check_hard_forbidden(&self, _: &OperationTarget) -> Option<String> {
            None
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
            TypeTextExecutionOutcome::Confirmed { matched_text_len: 1 }
        }
        fn execute_step(
            &self,
            _: &ResolvedActStep,
            _: u64,
            _: &DisconnectSignal,
        ) -> StepExecutionOutcome {
            StepExecutionOutcome::Confirmed {
                evidence: Evidence::default(),
            }
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
    }

    let make_obs = |snap: &str, win_id: &str, with_image: bool| ObserveResult {
        ok: true,
        snapshot_id: Some(snap.into()),
        window: Some(WindowSummary {
            window_id: win_id.into(),
            hwnd: 10,
            pid: 100,
            app: "chrome.exe".into(),
            title: win_id.into(),
            focused: true,
            non_activating: false,
            bounds: [0, 0, 1280, 800],
        }),
        image: with_image.then(|| ImagePayload {
            image_id: format!("img_{snap}"),
            mime_type: "image/jpeg".into(),
            width: 960,
            height: 600,
            virtual_origin: [0, 0],
            scale: [1.0, 1.0],
            data_base64: String::new(),
        }),
        ..Default::default()
    };

    let ledger_path = test_ledger("recent_image_lru");
    let backend = Arc::new(MultiFrameBackend {
        next_obs: Mutex::new(None),
        seen_zoom_snaps: Mutex::new(Vec::new()),
        seen_max_edges: Mutex::new(Vec::new()),
    });
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let caller = CallerCard::new("antigravity", "conv-lru", Some("AGY".into()), true);
    let disc = DisconnectSignal::new();

    // 0. Invalid max_edge rejected before claiming desktop
    let bad_edge: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(1, "desktop_observe", json!({"view": "image", "max_edge": 200}), Some(caller.clone())),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!bad_edge.ok);
    assert_eq!(bad_edge.code, Some(ErrorCode::InvalidParams));
    assert!(backend.seen_max_edges.lock().unwrap().is_empty());

    // 1. Observe s1 (image, w1, max_edge=960) -> Observe s2 (image, w1) -> Observe s3 (tree-only, w1)
    *backend.next_obs.lock().unwrap() = Some(make_obs("s1", "w1", true));
    let o1: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(2, "desktop_observe", json!({"view": "image", "max_edge": 960}), Some(caller.clone())),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(o1.ok);
    assert_eq!(*backend.seen_max_edges.lock().unwrap(), vec![Some(960)]);

    *backend.next_obs.lock().unwrap() = Some(make_obs("s2", "w1", true));
    let _ = dispatcher.handle_request(
        make_req(3, "desktop_observe", json!({"view": "image"}), Some(caller.clone())),
        &disc,
    );
    *backend.next_obs.lock().unwrap() = Some(make_obs("s3", "w1", false));
    let _ = dispatcher.handle_request(
        make_req(4, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
        &disc,
    );

    // 2. Latest image frame s2 STILL supports zoom + copy_to_clipboard even after tree-only s3!
    let z_s2_clip: ZoomResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    5,
                    "desktop_zoom",
                    json!({"snapshot_id": "s2", "region": [0, 0, 100, 100], "copy_to_clipboard": true}),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(z_s2_clip.ok);
    assert!(z_s2_clip.copied_to_clipboard);
    assert_eq!(z_s2_clip.snapshot_id.as_deref(), Some("s2"));

    // 3. Earlier cached frame s1 supports read-only zoom, passes exact snapshot_id="s1",
    //    rejects copy_to_clipboard=true, and NEVER registers clickable image coordinates!
    let z_s1_ro: ZoomResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    6,
                    "desktop_zoom",
                    json!({"snapshot_id": "s1", "region": [10, 10, 80, 80], "copy_to_clipboard": false}),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(z_s1_ro.ok);
    assert_eq!(z_s1_ro.snapshot_id.as_deref(), Some("s1"));

    let z_s1_clip: ZoomResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    7,
                    "desktop_zoom",
                    json!({"snapshot_id": "s1", "region": [10, 10, 80, 80], "copy_to_clipboard": true}),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!z_s1_clip.ok);
    assert_eq!(z_s1_clip.code, Some(ErrorCode::StaleRef));

    // Trying to click coordinates from older cached zoom crop_s1 MUST fail with StaleRef!
    let click_old_crop: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    8,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-click-old-crop",
                        "steps": [{"action": "click", "target": {"image_id": "crop_s1", "x": 10, "y": 10}}]
                    }),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!click_old_crop.ok);
    assert_eq!(click_old_crop.code, Some(ErrorCode::StaleRef));

    assert_eq!(*backend.seen_zoom_snaps.lock().unwrap(), vec!["s2", "s1"]);

    // 4. Switching to another window w2 immediately evicts w1's cached frames s1/s2!
    *backend.next_obs.lock().unwrap() = Some(make_obs("s4", "w2", true));
    let _ = dispatcher.handle_request(
        make_req(9, "desktop_observe", json!({"view": "image"}), Some(caller.clone())),
        &disc,
    );
    let z_evicted: ZoomResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    10,
                    "desktop_zoom",
                    json!({"snapshot_id": "s2", "region": [0, 0, 50, 50]}),
                    Some(caller),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!z_evicted.ok);
    assert_eq!(z_evicted.code, Some(ErrorCode::StaleRef));

    // 5. Clicking a prior window's image_id after switching windows explains the cross-window replacement clearly
    let click_evicted_win: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    11,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-click-evicted-win",
                        "steps": [{"action": "click", "target": {"image_id": "img_s2", "x": 10, "y": 10}}]
                    }),
                    Some(CallerCard::new("antigravity", "conv-lru", Some("AGY".into()), true)),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!click_evicted_win.ok);
    assert_eq!(click_evicted_win.code, Some(ErrorCode::StaleRef));
    assert!(
        click_evicted_win
            .message
            .as_deref()
            .unwrap_or("")
            .contains("先前观察的窗口"),
        "expected cross-window replacement guidance, got {:?}",
        click_evicted_win.message
    );

    // 6. Negative check: an unrelated unknown image_id MUST NOT claim cross-window replacement
    let click_unrelated: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    12,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-click-unrelated-img",
                        "steps": [{"action": "click", "target": {"image_id": "img_never_seen_999", "x": 10, "y": 10}}]
                    }),
                    Some(CallerCard::new("antigravity", "conv-lru", Some("AGY".into()), true)),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!click_unrelated.ok);
    assert_eq!(click_unrelated.code, Some(ErrorCode::StaleRef));
    assert!(
        !click_unrelated
            .message
            .as_deref()
            .unwrap_or("")
            .contains("先前观察的窗口"),
        "unrelated unknown image_id must not be mislabeled as evicted prior window: {:?}",
        click_unrelated.message
    );

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn unbound_tray_focus_returns_launch_app_guidance_instead_of_stale_ref() {
    use aerodesk_protocol::{ShellTrayItem, TrayArea};

    struct TrayListBackend;
    impl DesktopBackend for TrayListBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn capabilities(&self) -> Vec<String> {
            vec!["desktop_windows".into(), "focus".into()]
        }
        fn list_windows(&self, _req: &WindowsRequest, control_epoch: u64) -> WindowsResult {
            WindowsResult {
                ok: true,
                windows: Vec::new(),
                tray_items: vec![
                    ShellTrayItem {
                        item_id: "tray:overflow:3:unbound".into(),
                        area: TrayArea::TrayOverflow,
                        name: "CatLink".into(),
                        bounds: [0, 0, 0, 0],
                        chevron_bounds: Some([2200, 1540, 32, 60]),
                        app: None,
                        hidden_window_id: None,
                        wakeable: false,
                    },
                    ShellTrayItem {
                        item_id: "tray:user:0:bound".into(),
                        area: TrayArea::Tray,
                        name: "Demo".into(),
                        bounds: [2240, 1540, 32, 60],
                        chevron_bounds: None,
                        app: Some("Demo.exe".into()),
                        hidden_window_id: None,
                        wakeable: false,
                    },
                ],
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
        fn observe(&self, _: &ObserveRequest, _: u64) -> ObserveResult {
            unreachable!()
        }
        fn check_hard_forbidden(&self, _: &OperationTarget) -> Option<String> {
            None
        }
        fn execute_type_text(
            &self,
            _: &aerodesk_protocol::ElementRef,
            _: &str,
            _: Option<&aerodesk_protocol::BeforeCondition>,
            _: Option<&aerodesk_protocol::ExpectCondition>,
            _: u64,
            _: &DisconnectSignal,
        ) -> TypeTextExecutionOutcome {
            TypeTextExecutionOutcome::Confirmed { matched_text_len: 1 }
        }
        fn execute_step(
            &self,
            _: &ResolvedActStep,
            _: u64,
            _: &DisconnectSignal,
        ) -> StepExecutionOutcome {
            StepExecutionOutcome::Confirmed {
                evidence: Evidence {
                    check: Some("focus".into()),
                    matched: Some(true),
                    note: None,
                    verified_prefix_chars: None,
                },
            }
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
    }

    let ledger_path = test_ledger("unbound_tray_focus");
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        Arc::new(TrayListBackend),
    )
    .with_post_observe_settle_delay(Duration::ZERO);
    let caller = CallerCard::new("antigravity", "conv-tray", None, true);
    let disc = DisconnectSignal::new();

    let listed: WindowsResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    1,
                    "desktop_windows",
                    json!({"include_tray": true}),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(listed.ok);

    // 1. Focusing an unbound tray item returns ProtocolError + desktop_launch_app guidance (never misleading StaleRef)
    let unbound_res: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    2,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-focus-unbound",
                        "steps": [{"action": "focus", "window_id": "tray:overflow:3:unbound"}]
                    }),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!unbound_res.ok);
    assert_eq!(unbound_res.code, Some(ErrorCode::ProtocolError));
    assert_eq!(unbound_res.next, Some(NextHint::FixRequest));
    assert!(
        unbound_res
            .message
            .as_deref()
            .unwrap_or("")
            .contains("desktop_launch_app"),
        "expected desktop_launch_app guidance, got {:?}",
        unbound_res.message
    );

    // 2. Focusing a bound tray item still succeeds normally
    let bound_res: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    3,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-focus-bound",
                        "steps": [{"action": "focus", "window_id": "tray:user:0:bound"}]
                    }),
                    Some(caller),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(bound_res.ok);
    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn post_observe_settle_wait_aborts_immediately_on_disconnect_without_calling_observe() {
    struct SettleAbortBackend {
        observe_calls: AtomicUsize,
        trigger_disconnect: DisconnectSignal,
    }
    impl DesktopBackend for SettleAbortBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn capabilities(&self) -> Vec<String> {
            vec!["click".into()]
        }
        fn observe(&self, _: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            let n = self.observe_calls.fetch_add(1, Ordering::SeqCst) + 1;
            ObserveResult {
                ok: true,
                snapshot_id: Some(format!("s_settle_{n}")),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: "w_settle".into(),
                    hwnd: 42,
                    pid: 420,
                    title: "Demo".into(),
                    app: "Demo.exe".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 800, 600],
                }),
                elements: Vec::new(),
                ..Default::default()
            }
        }
        fn check_hard_forbidden(&self, _: &OperationTarget) -> Option<String> {
            None
        }
        fn execute_type_text(
            &self,
            _: &aerodesk_protocol::ElementRef,
            _: &str,
            _: Option<&aerodesk_protocol::BeforeCondition>,
            _: Option<&aerodesk_protocol::ExpectCondition>,
            _: u64,
            _: &DisconnectSignal,
        ) -> TypeTextExecutionOutcome {
            TypeTextExecutionOutcome::Confirmed { matched_text_len: 1 }
        }
        fn execute_step(
            &self,
            _: &ResolvedActStep,
            _: u64,
            _: &DisconnectSignal,
        ) -> StepExecutionOutcome {
            // Simulate client disconnect right after step submits (before post_observe settle finishes)
            let sig = self.trigger_disconnect.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(25));
                sig.trigger();
            });
            StepExecutionOutcome::SubmittedUnverified {
                evidence: Evidence {
                    check: Some("click".into()),
                    matched: None,
                    note: None,
                    verified_prefix_chars: None,
                },
                reason: "submitted".into(),
            }
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
    }

    let ledger_path = test_ledger("post_observe_settle_abort");
    let disc = DisconnectSignal::new();
    let backend = Arc::new(SettleAbortBackend {
        observe_calls: AtomicUsize::new(0),
        trigger_disconnect: disc.clone(),
    });
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    )
    .with_post_observe_settle_delay(Duration::from_millis(400));
    let caller = CallerCard::new("antigravity", "conv-settle", None, true);

    let obs: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs.ok);
    assert_eq!(backend.observe_calls.load(Ordering::SeqCst), 1);

    let started = std::time::Instant::now();
    let res: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    2,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-settle-abort",
                        "post_observe": "image",
                        "steps": [{"action": "click", "target": {"ref": "@s_settle_1:e1"}}]
                    }),
                    Some(caller),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(res.phase, ActionPhase::Submitted);
    assert!(
        res.post_observe.is_none(),
        "post_observe must be skipped when disconnect triggers during settle wait"
    );
    assert_eq!(
        backend.observe_calls.load(Ordering::SeqCst),
        1,
        "backend.observe must NOT be called after settle wait aborts on disconnect"
    );
    assert!(
        elapsed < Duration::from_millis(250),
        "settle wait should abort promptly on disconnect instead of waiting full 400ms, took {elapsed:?}"
    );
    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn observe_view_both_allows_copy_to_clipboard_while_tree_still_denies() {
    struct BothObsBackend {
        last_view: Mutex<Option<ObserveView>>,
    }
    impl DesktopBackend for BothObsBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn capabilities(&self) -> Vec<String> {
            vec!["click".into()]
        }
        fn observe(&self, req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            *self.last_view.lock().unwrap() = Some(req.view);
            ObserveResult {
                ok: true,
                snapshot_id: Some("s_both_1".into()),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: "w_both".into(),
                    hwnd: 77,
                    pid: 770,
                    title: "BothWin".into(),
                    app: "Demo.exe".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 1200, 800],
                }),
                elements: vec![UiElementSummary {
                    element_ref: ElementRef::parse("@s_both_1:e1").unwrap(),
                    role: "Edit".into(),
                    name: "草稿".into(),
                    value_preview: None,
                    editable: true,
                    focused: true,
                    enabled: None,
                    selected: None,
                    checked: None,
                    expanded: None,
                    aria_role: None,
                    invokable: None,
                    bounds: [20, 40, 300, 60],
                }],
                image: Some(ImagePayload {
                    image_id: "img_both_1".into(),
                    mime_type: "image/png".into(),
                    width: 960,
                    height: 640,
                    virtual_origin: [0, 0],
                    scale: [1.25, 1.25],
                    data_base64: "AAAA".into(),
                }),
                copied_to_clipboard: req.copy_to_clipboard,
                ..Default::default()
            }
        }
        fn check_hard_forbidden(&self, _: &OperationTarget) -> Option<String> {
            None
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
            TypeTextExecutionOutcome::Confirmed {
                matched_text_len: 1,
            }
        }
        fn execute_step(
            &self,
            _: &ResolvedActStep,
            _: u64,
            _: &DisconnectSignal,
        ) -> StepExecutionOutcome {
            StepExecutionOutcome::Confirmed {
                evidence: Evidence::default(),
            }
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
    }

    let ledger_path = test_ledger("observe_both_clipboard");
    let backend = Arc::new(BothObsBackend {
        last_view: Mutex::new(None),
    });
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let caller = CallerCard::new("antigravity", "conv-both-cb", None, true);
    let disc = DisconnectSignal::new();

    // 1. view=tree + copy_to_clipboard=true MUST still be rejected.
    let tree_err: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    1,
                    "desktop_observe",
                    json!({"view": "tree", "copy_to_clipboard": true}),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!tree_err.ok);
    assert_eq!(tree_err.code, Some(ErrorCode::InvalidParams));

    // 2. view=both + copy_to_clipboard=true MUST succeed and return both elements and image.
    let both_ok: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    2,
                    "desktop_observe",
                    json!({"view": "both", "copy_to_clipboard": true}),
                    Some(caller),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(both_ok.ok);
    assert_eq!(*backend.last_view.lock().unwrap(), Some(ObserveView::Both));
    assert!(both_ok.copied_to_clipboard);
    assert_eq!(both_ok.elements.len(), 1);
    assert_eq!(both_ok.image.as_ref().unwrap().image_id, "img_both_1");
    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn launch_app_post_observe_both_binds_target_window_drops_mismatch_and_strips_ledger() {
    struct LaunchPostBackend {
        observe_reqs: Mutex<Vec<ObserveRequest>>,
        return_wrong_window: AtomicBool,
        launch_calls: AtomicUsize,
    }
    impl DesktopBackend for LaunchPostBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn capabilities(&self) -> Vec<String> {
            vec!["click".into()]
        }
        fn launch_app(
            &self,
            req: &LaunchAppRequest,
            control_epoch: u64,
            _: &DisconnectSignal,
        ) -> LaunchAppResult {
            self.launch_calls.fetch_add(1, Ordering::SeqCst);
            LaunchAppResult {
                ok: true,
                phase: ActionPhase::Succeeded,
                effect: ActionEffect::Confirmed,
                window: Some(WindowSummary {
                    window_id: "w_target_app".into(),
                    hwnd: 0x555,
                    pid: 5550,
                    app: req.app.clone(),
                    title: "TargetApp".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 1200, 800],
                }),
                reused: false,
                skill_hints: Vec::new(),
                control_epoch: Some(control_epoch),
                code: None,
                message: None,
                next: None,
                owner: None,
                post_observe: None,
            }
        }
        fn observe(&self, req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            self.observe_reqs.lock().unwrap().push(req.clone());
            let wid = if self.return_wrong_window.load(Ordering::SeqCst) {
                "w_other_popup"
            } else {
                "w_target_app"
            };
            ObserveResult {
                ok: true,
                snapshot_id: Some(format!("s_lp_{}", self.observe_reqs.lock().unwrap().len())),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: wid.into(),
                    hwnd: 0x555,
                    pid: 5550,
                    app: "demo.exe".into(),
                    title: "TargetApp".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 1200, 800],
                }),
                elements: vec![UiElementSummary {
                    element_ref: ElementRef::parse("@s_lp_1:e1").unwrap(),
                    role: "Button".into(),
                    name: "确认".into(),
                    value_preview: None,
                    editable: false,
                    focused: false,
                    enabled: None,
                    selected: None,
                    checked: None,
                    expanded: None,
                    aria_role: None,
                    invokable: None,
                    bounds: [10, 10, 80, 32],
                }],
                image: Some(ImagePayload {
                    image_id: "img_lp_1".into(),
                    mime_type: "image/png".into(),
                    width: 960,
                    height: 600,
                    virtual_origin: [0, 0],
                    scale: [1.0, 1.0],
                    data_base64: "BBBB".into(),
                }),
                ..Default::default()
            }
        }
        fn check_hard_forbidden(&self, _: &OperationTarget) -> Option<String> {
            None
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
            TypeTextExecutionOutcome::Confirmed {
                matched_text_len: 1,
            }
        }
        fn execute_step(
            &self,
            _: &ResolvedActStep,
            _: u64,
            _: &DisconnectSignal,
        ) -> StepExecutionOutcome {
            StepExecutionOutcome::Confirmed {
                evidence: Evidence::default(),
            }
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
    }

    let ledger_path = test_ledger("launch_post_both");
    let backend = Arc::new(LaunchPostBackend {
        observe_reqs: Mutex::new(Vec::new()),
        return_wrong_window: AtomicBool::new(false),
        launch_calls: AtomicUsize::new(0),
    });
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    )
    .with_post_observe_settle_delay(Duration::ZERO);
    let caller = CallerCard::new("antigravity", "conv-launch-post", None, true);
    let disc = DisconnectSignal::new();

    // 1. Launch with post_observe="both" binds target window_id, uses Brief+960, returns snapshot.
    let res: LaunchAppResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    1,
                    "desktop_launch_app",
                    json!({
                        "operation_id": "op-lp-1",
                        "app": "demo.exe",
                        "post_observe": "both"
                    }),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(res.ok);
    let po = res.post_observe.expect("launch post_observe should attach");
    assert_eq!(po.snapshot_id, "s_lp_1");
    assert_eq!(po.elements.len(), 1);
    assert_eq!(po.image.as_ref().unwrap().image_id, "img_lp_1");
    {
        let reqs = backend.observe_reqs.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].view, ObserveView::Both);
        assert_eq!(reqs[0].detail, DetailLevel::Normal);
        assert_eq!(reqs[0].max_edge, None);
        assert_eq!(reqs[0].window_id.as_deref(), Some("w_target_app"));
        assert!(!reqs[0].copy_to_clipboard);
    }

    // 2. Idempotent replay with same operation_id (even changing post_observe) MUST NOT re-launch or re-observe.
    let replay: LaunchAppResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    2,
                    "desktop_launch_app",
                    json!({
                        "operation_id": "op-lp-1",
                        "app": "demo.exe",
                        "post_observe": "image"
                    }),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(replay.ok);
    assert!(replay.post_observe.is_none());
    assert_eq!(backend.launch_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.observe_reqs.lock().unwrap().len(), 1);

    // 3. If backend returns a different window_id (mid-launch focus drift), post_observe MUST be dropped!
    backend.return_wrong_window.store(true, Ordering::SeqCst);
    let drift: LaunchAppResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    3,
                    "desktop_launch_app",
                    json!({
                        "operation_id": "op-lp-2",
                        "app": "demo.exe",
                        "post_observe": "both"
                    }),
                    Some(caller),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(drift.ok);
    assert!(
        drift.post_observe.is_none(),
        "post_observe must be dropped when observed window_id mismatches launched target window"
    );
    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn act_batch_post_observe_both_passes_view_both_brief_960_and_blocks_stale_surface_seq() {
    struct SurfaceRaceBackend {
        observe_reqs: Mutex<Vec<ObserveRequest>>,
        entered_post_observe: std::sync::Barrier,
        release_post_observe: std::sync::Barrier,
        slow_on_both: AtomicBool,
    }
    impl DesktopBackend for SurfaceRaceBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn capabilities(&self) -> Vec<String> {
            vec!["click".into()]
        }
        fn observe(&self, req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            let idx = {
                let mut g = self.observe_reqs.lock().unwrap();
                g.push(req.clone());
                g.len()
            };
            if req.view == ObserveView::Both && self.slow_on_both.load(Ordering::SeqCst) {
                self.entered_post_observe.wait();
                self.release_post_observe.wait();
            }
            ObserveResult {
                ok: true,
                snapshot_id: Some(format!("s_race_{idx}")),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: "w_race".into(),
                    hwnd: 88,
                    pid: 880,
                    app: "demo.exe".into(),
                    title: "RaceWin".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 1000, 700],
                }),
                elements: Vec::new(),
                ..Default::default()
            }
        }
        fn check_hard_forbidden(&self, _: &OperationTarget) -> Option<String> {
            None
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
            TypeTextExecutionOutcome::Confirmed {
                matched_text_len: 1,
            }
        }
        fn execute_step(
            &self,
            _: &ResolvedActStep,
            _: u64,
            _: &DisconnectSignal,
        ) -> StepExecutionOutcome {
            StepExecutionOutcome::SubmittedUnverified {
                evidence: Evidence {
                    check: Some("click".into()),
                    matched: None,
                    note: None,
                    verified_prefix_chars: None,
                },
                reason: "submitted".into(),
            }
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
    }

    let ledger_path = test_ledger("act_batch_both_surface_race");
    let backend = Arc::new(SurfaceRaceBackend {
        observe_reqs: Mutex::new(Vec::new()),
        entered_post_observe: std::sync::Barrier::new(2),
        release_post_observe: std::sync::Barrier::new(2),
        slow_on_both: AtomicBool::new(false),
    });
    let dispatcher = Arc::new(
        DaemonDispatcher::new(
            DaemonConfig::default(),
            MinimalPolicy::default(),
            Arc::new(LocalTestMutexProvider::new()),
            OperationLedger::load_or_new(&ledger_path),
            backend.clone(),
        )
        .with_post_observe_settle_delay(Duration::ZERO),
    );
    let caller = CallerCard::new("antigravity", "conv-surface-race", None, true);
    let disc = DisconnectSignal::new();

    // Prime snapshot s_race_1
    let obs1: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(obs1.snapshot_id.as_deref(), Some("s_race_1"));

    // 1. Normal post_observe="both" passes ObserveView::Both + Brief + max_edge=960
    let res1: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    2,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-both-normal",
                        "post_observe": "both",
                        "steps": [{"action": "click", "target": {"ref": "@s_race_1:e1"}}]
                    }),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(res1.phase, ActionPhase::Submitted);
    let po1 = res1.post_observe.expect("post_observe both should attach");
    assert_eq!(po1.snapshot_id, "s_race_2");
    {
        let reqs = backend.observe_reqs.lock().unwrap();
        let last = reqs.last().unwrap();
        assert_eq!(last.view, ObserveView::Both);
        assert_eq!(last.detail, DetailLevel::Normal);
        assert_eq!(last.max_edge, None);
    }

    // 2. Same-epoch concurrent newer desktop_observe advances surface_seq -> stale post_observe MUST NOT overwrite it!
    backend.slow_on_both.store(true, Ordering::SeqCst);
    let d_bg = dispatcher.clone();
    let c_bg = caller.clone();
    let disc_bg = disc.clone();
    let t = thread::spawn(move || {
        serde_json::from_value::<ActBatchResult>(
            d_bg.handle_request(
                make_req(
                    3,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-both-race",
                        "post_observe": "both",
                        "steps": [{"action": "click", "target": {"ref": "@s_race_2:e1"}}]
                    }),
                    Some(c_bg),
                ),
                &disc_bg,
            )
            .result
            .unwrap(),
        )
        .unwrap()
    });

    // Wait until post_observe is in-flight outside inner lock, then perform a newer desktop_observe.
    backend.entered_post_observe.wait();
    let newer_obs: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(4, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(newer_obs.ok);
    let newer_snap = newer_obs.snapshot_id.clone().unwrap();
    backend.release_post_observe.wait();

    let race_res = t.join().unwrap();
    assert!(
        race_res.post_observe.is_none(),
        "stale post_observe must be dropped when same-epoch surface_seq advanced"
    );
    // Verify newer_snap is STILL the active registered snapshot (was NOT overwritten by stale post_observe).
    let act_on_newer: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    5,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-use-newer",
                        "steps": [{"action": "click", "target": {"ref": format!("@{newer_snap}:e1")}}]
                    }),
                    Some(caller),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(act_on_newer.phase, ActionPhase::Submitted);
    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn post_observe_skips_backend_call_when_newer_observe_runs_during_settle_wait() {
    struct SettleRaceBackend {
        observe_calls: AtomicUsize,
        both_calls: AtomicUsize,
    }
    impl DesktopBackend for SettleRaceBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn capabilities(&self) -> Vec<String> {
            vec!["click".into()]
        }
        fn observe(&self, req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            let n = self.observe_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if req.view == ObserveView::Both {
                self.both_calls.fetch_add(1, Ordering::SeqCst);
            }
            ObserveResult {
                ok: true,
                snapshot_id: Some(format!("s_sr_{n}")),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: "w_sr".into(),
                    hwnd: 99,
                    pid: 990,
                    app: "demo.exe".into(),
                    title: "SettleRace".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 1000, 700],
                }),
                elements: Vec::new(),
                ..Default::default()
            }
        }
        fn check_hard_forbidden(&self, _: &OperationTarget) -> Option<String> {
            None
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
            TypeTextExecutionOutcome::Confirmed {
                matched_text_len: 1,
            }
        }
        fn execute_step(
            &self,
            _: &ResolvedActStep,
            _: u64,
            _: &DisconnectSignal,
        ) -> StepExecutionOutcome {
            StepExecutionOutcome::SubmittedUnverified {
                evidence: Evidence {
                    check: Some("click".into()),
                    matched: None,
                    note: None,
                    verified_prefix_chars: None,
                },
                reason: "submitted".into(),
            }
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
    }

    let ledger_path = test_ledger("post_observe_precheck_settle_race");
    let backend = Arc::new(SettleRaceBackend {
        observe_calls: AtomicUsize::new(0),
        both_calls: AtomicUsize::new(0),
    });
    let dispatcher = Arc::new(
        DaemonDispatcher::new(
            DaemonConfig::default(),
            MinimalPolicy::default(),
            Arc::new(LocalTestMutexProvider::new()),
            OperationLedger::load_or_new(&ledger_path),
            backend.clone(),
        )
        .with_post_observe_settle_delay(Duration::from_millis(160)),
    );
    let caller = CallerCard::new("antigravity", "conv-sr-precheck", None, true);
    let disc = DisconnectSignal::new();

    // Prime snapshot s_sr_1
    let obs1: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(obs1.snapshot_id.as_deref(), Some("s_sr_1"));

    // Start act_batch with post_observe="both" (will wait 160ms in settle)
    let d_bg = dispatcher.clone();
    let c_bg = caller.clone();
    let disc_bg = disc.clone();
    let t = thread::spawn(move || {
        serde_json::from_value::<ActBatchResult>(
            d_bg.handle_request(
                make_req(
                    2,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-sr-both",
                        "post_observe": "both",
                        "steps": [{"action": "click", "target": {"ref": "@s_sr_1:e1"}}]
                    }),
                    Some(c_bg),
                ),
                &disc_bg,
            )
            .result
            .unwrap(),
        )
        .unwrap()
    });

    // While act_batch is inside the 160ms settle wait, issue a newer explicit desktop_observe
    thread::sleep(Duration::from_millis(40));
    let newer: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(3, "desktop_observe", json!({"view": "tree"}), Some(caller)),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(newer.ok);
    let res = t.join().unwrap();
    assert!(
        res.post_observe.is_none(),
        "stale post_observe must be skipped when surface_seq advanced during settle wait"
    );
    assert_eq!(
        backend.both_calls.load(Ordering::SeqCst),
        0,
        "backend.observe(Both) must NOT even be invoked after surface_seq advanced during settle wait"
    );
    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn observe_normal_budget_gate_caps_giant_tree_preserves_anchors_and_avoids_fake_uniqueness() {
    let long_url = "https://example.org/workspace/projects/very-long-address-bar-path?tab=settings&page=2&filter=active";
    let shared_prefix = "这是一个特别特别特别特别特别特别特别特别特别特别特别特别特别长的按钮名称用于测试前后缀";
    let mut elements = Vec::new();
    // 1. Address bar (must stay verbatim in both name and value_preview)
    elements.push(UiElementSummary {
        element_ref: ElementRef::parse("@s_big:e1").unwrap(),
        role: "Edit".into(),
        name: "地址和搜索栏".into(),
        value_preview: Some(long_url.into()),
        editable: true,
        focused: false,
        enabled: None,
        selected: None,
        checked: None,
        expanded: None,
        aria_role: None,
        invokable: None,
        bounds: [100, 40, 800, 32],
    });
    // 2. Conversation heading (must stay verbatim)
    elements.push(UiElementSummary {
        element_ref: ElementRef::parse("@s_big:e2").unwrap(),
        role: "Heading".into(),
        name: "文件传输助手 · 重要长会话标题校验不能被截断".into(),
        value_preview: None,
        editable: false,
        focused: false,
        enabled: None,
        selected: None,
        checked: None,
        expanded: None,
        aria_role: None,
        invokable: None,
        bounds: [200, 80, 400, 28],
    });
    // 3. Two distinct long buttons that share the same head/tail prefix+suffix except middle
    elements.push(UiElementSummary {
        element_ref: ElementRef::parse("@s_big:e3").unwrap(),
        role: "Button".into(),
        name: format!("{shared_prefix}差异Alpha{shared_prefix}"),
        value_preview: None,
        editable: false,
        focused: false,
        enabled: None,
        selected: None,
        checked: None,
        expanded: None,
        aria_role: None,
        invokable: None,
        bounds: [10, 120, 100, 30],
    });
    elements.push(UiElementSummary {
        element_ref: ElementRef::parse("@s_big:e4").unwrap(),
        role: "Button".into(),
        name: format!("{shared_prefix}差异Beta_{shared_prefix}"),
        value_preview: None,
        editable: false,
        focused: false,
        enabled: None,
        selected: None,
        checked: None,
        expanded: None,
        aria_role: None,
        invokable: None,
        bounds: [120, 120, 100, 30],
    });
    // 4. Duplicate-name siblings straddling the budget cutoff + 50 giant filler buttons (~16KB total)
    elements.push(UiElementSummary {
        element_ref: ElementRef::parse("@s_big:e5").unwrap(),
        role: "Button".into(),
        name: "重名操作".into(),
        value_preview: None,
        editable: false,
        focused: false,
        enabled: None,
        selected: None,
        checked: None,
        expanded: None,
        aria_role: None,
        invokable: None,
        bounds: [10, 160, 80, 30],
    });
    for i in 6..56 {
        elements.push(UiElementSummary {
            element_ref: ElementRef::parse(&format!("@s_big:e{i}")).unwrap(),
            role: "Button".into(),
            name: format!("冗余条目编号{i:02} {}", "装饰填充文本".repeat(12)),
            value_preview: Some("忽略冗余值".repeat(10)),
            editable: false,
            focused: false,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [10, 200 + i as i32 * 20, 200, 18],
        });
    }
    // Second duplicate-name sibling placed at the very end so normal truncation would cut it off
    elements.push(UiElementSummary {
        element_ref: ElementRef::parse("@s_big:e56").unwrap(),
        role: "Button".into(),
        name: "重名操作".into(),
        value_preview: None,
        editable: false,
        focused: false,
        enabled: None,
        selected: None,
        checked: None,
        expanded: None,
        aria_role: None,
        invokable: None,
        bounds: [100, 160, 80, 30],
    });

    let before_bytes = serde_json::to_vec(&elements).unwrap().len();
    assert!(before_bytes > 14_000, "fixture should simulate giant ~16KB tree, got {before_bytes}");

    let mut truncated = false;
    compact_observe_elements_for_budget(&mut elements, &mut truncated, DetailLevel::Normal, false, false);
    assert!(truncated, "compacted giant tree must honestly mark truncated=true");
    let after_bytes = serde_json::to_vec(&elements).unwrap().len();
    assert!(
        after_bytes <= 2_560,
        "Normal budget must crush 16KB tree strictly within 2560 B (no hidden overflow), got {after_bytes} B"
    );

    // Address bar and conversation heading preserved verbatim
    let addr = elements
        .iter()
        .find(|item| item.element_ref.format_ref() == "@s_big:e1")
        .expect("address bar must never be dropped");
    assert_eq!(addr.value_preview.as_deref(), Some(long_url));
    let heading = elements
        .iter()
        .find(|item| item.element_ref.format_ref() == "@s_big:e2")
        .expect("conversation heading must never be dropped");
    assert_eq!(heading.name, "文件传输助手 · 重要长会话标题校验不能被截断");

    // Distinct long buttons must NEVER collide into identical shortened names
    let e3 = elements.iter().find(|item| item.element_ref.format_ref() == "@s_big:e3");
    let e4 = elements.iter().find(|item| item.element_ref.format_ref() == "@s_big:e4");
    if let (Some(a), Some(b)) = (e3, e4) {
        assert_ne!(a.name, b.name, "shortening must never make distinct controls collide");
    }

    // Duplicate-name siblings must NOT become a fake-unique single survivor
    let dup_count = elements.iter().filter(|e| e.name == "重名操作").count();
    assert_eq!(
        dup_count, 2,
        "duplicate-name siblings must stay ambiguous (2), never truncated to fake-unique 1"
    );
}

#[test]
fn windows_tray_budget_prioritizes_bound_items_and_filters_explicit_query() {
    let mut items: Vec<ShellTrayItem> = (0..17)
        .map(|i| ShellTrayItem {
            item_id: format!("tray:sys:{i}"),
            area: aerodesk_protocol::TrayArea::Tray,
            name: if i == 16 {
                "扬声器: 46%".into()
            } else {
                format!("系统托盘图标 {i}")
            },
            bounds: [0, 0, 24, 24],
            chevron_bounds: None,
            app: None,
            hidden_window_id: None,
            wakeable: false,
        })
        .collect();
    items.push(ShellTrayItem {
        item_id: "tray:app:qq".into(),
        area: aerodesk_protocol::TrayArea::TrayOverflow,
        name: "QQ".into(),
        bounds: [0, 0, 24, 24],
        chevron_bounds: None,
        app: Some("QQ.exe".into()),
        hidden_window_id: Some("w_qq".into()),
        wakeable: false,
    });
    items.push(ShellTrayItem {
        item_id: "tray:app:chat".into(),
        area: aerodesk_protocol::TrayArea::Tray,
        name: "CatLink".into(),
        bounds: [0, 0, 24, 24],
        chevron_bounds: None,
        app: Some("catlink.exe".into()),
        hidden_window_id: None,
        wakeable: false,
    });

    // 1. Unfiltered compact cap: bound items rise to front, capped at 10, and omitted count is truthful
    let mut unfiltered = items.clone();
    let (total_u, omitted_u) = compact_tray_items_for_budget(&mut unfiltered, None);
    assert_eq!(total_u, 19);
    assert_eq!(omitted_u, 9);
    assert_eq!(unfiltered.len(), 10);
    assert!(unfiltered[0].app.is_some() && unfiltered[1].app.is_some());

    // 2. Explicit query for system icon at index 16 still hits precisely
    let mut queried = items.clone();
    let (total_q, omitted_q) = compact_tray_items_for_budget(&mut queried, Some("扬声器"));
    assert_eq!(total_q, 1);
    assert_eq!(omitted_q, 0);
    assert_eq!(queried.len(), 1);
    assert_eq!(queried[0].item_id, "tray:sys:16");

    // 3. Exact item_id lookup is NEVER dropped by display compaction
    let mut by_id = items;
    let (total_id, omitted_id) = compact_tray_items_for_budget(&mut by_id, Some("tray:sys:16"));
    assert_eq!(total_id, 1);
    assert_eq!(omitted_id, 0);
    assert_eq!(by_id.len(), 1);
    assert_eq!(by_id[0].item_id, "tray:sys:16");
}

#[test]
fn compact_observe_preserves_editable_blank_and_label_values_and_distinct_whitespace_names() {
    let mut elements = vec![
        // Empty-name editable box with explicit empty draft Some("")
        UiElementSummary {
            element_ref: ElementRef::parse("@s_ed:e1").unwrap(),
            role: "Edit".into(),
            name: "".into(),
            value_preview: Some("".into()),
            editable: true,
            focused: true,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [10, 10, 200, 30],
        },
        // Editable box with real whitespace-only draft Some("   ")
        UiElementSummary {
            element_ref: ElementRef::parse("@s_ed:e2").unwrap(),
            role: "Edit".into(),
            name: "草稿".into(),
            value_preview: Some("   ".into()),
            editable: true,
            focused: false,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [10, 50, 200, 30],
        },
        // Editable box whose real value equals its label name
        UiElementSummary {
            element_ref: ElementRef::parse("@s_ed:e3").unwrap(),
            role: "Edit".into(),
            name: "默认标题".into(),
            value_preview: Some("默认标题".into()),
            editable: true,
            focused: false,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [10, 90, 200, 30],
        },
        // Two buttons whose names differ ONLY by internal whitespace ("a  b" vs "a b")
        UiElementSummary {
            element_ref: ElementRef::parse("@s_ed:e4").unwrap(),
            role: "Button".into(),
            name: "a  b".into(),
            value_preview: None,
            editable: false,
            focused: false,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [10, 130, 80, 30],
        },
        UiElementSummary {
            element_ref: ElementRef::parse("@s_ed:e5").unwrap(),
            role: "Button".into(),
            name: "a b".into(),
            value_preview: None,
            editable: false,
            focused: false,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [100, 130, 80, 30],
        },
    ];
    let mut truncated = false;
    compact_observe_elements_for_budget(&mut elements, &mut truncated, DetailLevel::Normal, false, false);
    assert!(!truncated);
    assert_eq!(elements[0].value_preview.as_deref(), Some(""));
    assert_eq!(elements[1].value_preview.as_deref(), Some("   "));
    assert_eq!(elements[2].value_preview.as_deref(), Some("默认标题"));
    assert_eq!(elements[3].name, "a  b");
    assert_eq!(elements[4].name, "a b");
}

#[test]
fn compact_observe_bounds_many_headings_and_never_leaves_lone_non_protected_duplicate() {
    let mut elements = Vec::new();
    // 1. Primary heading (protected) + 25 extra headings (must NOT bypass budget unboundedly!)
    elements.push(UiElementSummary {
        element_ref: ElementRef::parse("@s_hb:e1").unwrap(),
        role: "Heading".into(),
        name: "主会话标题".into(),
        value_preview: None,
        editable: false,
        focused: false,
        enabled: None,
        selected: None,
        checked: None,
        expanded: None,
        aria_role: None,
        invokable: None,
        bounds: [10, 10, 200, 28],
    });
    for i in 2..=26 {
        elements.push(UiElementSummary {
            element_ref: ElementRef::parse(&format!("@s_hb:e{i}")).unwrap(),
            role: "Heading".into(),
            name: format!("列表子标题编号{i:02}_长度填充内容测试上限"),
            value_preview: None,
            editable: false,
            focused: false,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [10, i * 24, 300, 20],
        });
    }
    let mut truncated = false;
    compact_observe_elements_for_budget(&mut elements, &mut truncated, DetailLevel::Brief, false, false);
    assert!(truncated);
    let bytes = serde_json::to_vec(&elements).unwrap().len();
    assert!(
        bytes <= 1_280,
        "extra headings must obey Brief 1280 B budget instead of unbounded Pass A, got {bytes} B"
    );
    assert_eq!(elements[0].name, "主会话标题");

    let mut tightly_packed = Vec::new();
    for i in 1..=6 {
        tightly_packed.push(UiElementSummary {
            element_ref: ElementRef::parse(&format!("@s_dup:e{i}")).unwrap(),
            role: "Button".into(),
            name: format!("唯一功能按钮{i:02}"),
            value_preview: None,
            editable: false,
            focused: false,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [10, i * 30, 140, 24],
        });
    }
    for i in 7..=8 {
        tightly_packed.push(UiElementSummary {
            element_ref: ElementRef::parse(&format!("@s_dup:e{i}")).unwrap(),
            role: "Button".into(),
            name: "发送给同名联系人测试项".into(),
            value_preview: None,
            editable: false,
            focused: false,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [10, i * 30, 140, 24],
        });
    }
    let mut padding = 1_153usize.checked_sub(serde_json::to_vec(&tightly_packed).unwrap().len()).unwrap();
    for button in &mut tightly_packed[..6] {
        let amount = padding.min(96 - button.name.len());
        button.name.push_str(&"x".repeat(amount));
        padding -= amount;
    }
    assert_eq!(padding, 0);
    assert_eq!(serde_json::to_vec(&tightly_packed).unwrap().len(), 1_153);
    assert!(serde_json::to_vec(&tightly_packed[..7]).unwrap().len() <= 1_152);
    let mut exact_fit = tightly_packed.clone();
    exact_fit[0].name.pop();
    let mut exact_truncated = false;
    compact_observe_elements_for_budget(&mut exact_fit, &mut exact_truncated, DetailLevel::Brief, true, false);
    assert!(!exact_truncated);
    assert_eq!(serde_json::to_vec(&exact_fit).unwrap().len(), 1_152);
    let mut oversized_pair = tightly_packed[6..].to_vec();
    for button in &mut oversized_pair {
        button.aria_role = Some("x".repeat(520));
    }
    let mut oversized_truncated = false;
    compact_observe_elements_for_budget(&mut oversized_pair, &mut oversized_truncated, DetailLevel::Brief, true, false);
    assert!(oversized_truncated && oversized_pair.is_empty());
    let mut dup_truncated = false;
    compact_observe_elements_for_budget(&mut tightly_packed, &mut dup_truncated, DetailLevel::Brief, true, false);
    let dup_survivors = tightly_packed
        .iter()
        .filter(|e| e.name == "发送给同名联系人测试项")
        .count();
    assert!(dup_truncated);
    assert_eq!(dup_survivors, 0);
    assert_eq!(tightly_packed.len(), 6);
    assert!(
        serde_json::to_vec(&tightly_packed).unwrap().len() <= 1_152,
        "post_observe packing must strictly stay within 1152 B"
    );
}

#[test]
fn compact_observe_both_view_uses_2048b_16_item_budget_and_preserves_atomic_dup_pairs() {
    // 1. Byte boundary: 10 unique buttons + 2 duplicate-name buttons packed to exactly 2049 B.
    let mut both_packed = Vec::new();
    for i in 1..=10 {
        both_packed.push(UiElementSummary {
            element_ref: ElementRef::parse(&format!("@s_b:e{i}")).unwrap(),
            role: "Button".into(),
            name: format!("操作按钮{i:02}"),
            value_preview: None,
            editable: false,
            focused: false,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [10, i * 24, 120, 22],
        });
    }
    for i in 11..=12 {
        both_packed.push(UiElementSummary {
            element_ref: ElementRef::parse(&format!("@s_b:e{i}")).unwrap(),
            role: "Button".into(),
            name: "同名目标项".into(),
            value_preview: None,
            editable: false,
            focused: false,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [10, i * 24, 120, 22],
        });
    }
    let mut pad = 2_049usize
        .checked_sub(serde_json::to_vec(&both_packed).unwrap().len())
        .expect("12 compact buttons should fit under 2049 B before padding");
    for btn in &mut both_packed[..10] {
        let add = pad.min(96 - btn.name.len());
        btn.name.push_str(&"x".repeat(add));
        pad -= add;
    }
    assert_eq!(pad, 0);
    assert_eq!(serde_json::to_vec(&both_packed).unwrap().len(), 2_049);
    assert!(serde_json::to_vec(&both_packed[..11]).unwrap().len() <= 2_048);

    // Exact 2048 B fits intact for Both (even when is_post_observe=true).
    let mut exact = both_packed.clone();
    exact[0].name.pop();
    let mut exact_trunc = false;
    compact_observe_elements_for_budget(&mut exact, &mut exact_trunc, DetailLevel::Brief, true, true);
    assert!(!exact_trunc);
    assert_eq!(exact.len(), 12);
    assert_eq!(serde_json::to_vec(&exact).unwrap().len(), 2_048);

    // 2049 B refuses a lone duplicate survivor and stays strictly <= 2048 B for post_observe=both.
    let mut dup_trunc = false;
    compact_observe_elements_for_budget(&mut both_packed, &mut dup_trunc, DetailLevel::Normal, true, true);
    assert!(dup_trunc);
    assert_eq!(
        both_packed.iter().filter(|e| e.name == "同名目标项").count(),
        0
    );
    assert_eq!(both_packed.len(), 10);
    assert!(serde_json::to_vec(&both_packed).unwrap().len() <= 2_048);

    // 2. Item count boundary: 20 tiny buttons under 2048 B must cap at 16 for Both.
    let mut twenty_tiny: Vec<UiElementSummary> = (1..=20)
        .map(|i| UiElementSummary {
            element_ref: ElementRef::parse(&format!("@s_c:e{i}")).unwrap(),
            role: "Button".into(),
            name: format!("b{i}"),
            value_preview: None,
            editable: false,
            focused: i == 1,
            enabled: None,
            selected: None,
            checked: None,
            expanded: None,
            aria_role: None,
            invokable: None,
            bounds: [1, i, 10, 10],
        })
        .collect();
    // Ensure raw array fits <= 2048 B or compact exercises max_items=16 cleanly.
    let mut count_trunc = false;
    compact_observe_elements_for_budget(&mut twenty_tiny, &mut count_trunc, DetailLevel::Brief, true, true);
    assert!(count_trunc);
    assert!(twenty_tiny.len() <= 16);
    assert!(twenty_tiny.len() > 8, "Both budget should exceed legacy Brief 8-item cap");
    assert!(serde_json::to_vec(&twenty_tiny).unwrap().len() <= 2_048);
}

#[test]
fn unknown_in_flight_rebind_requires_same_live_connection_and_fails_closed_on_rejection() {
    use std::sync::atomic::AtomicBool;

    struct RebindBackend {
        allow_pause_rebind: AtomicBool,
        allow_resume_rebind: AtomicBool,
        rebind_calls: Mutex<Vec<(u64, u64)>>,
        emergency_stops: Mutex<Vec<u64>>,
        glow_states: Mutex<Vec<GlowVisualState>>,
        banner_require_approvals: Mutex<Vec<Option<bool>>>,
        trigger_disconnect_on_pause_rebind: Mutex<Option<DisconnectSignal>>,
    }

    impl RebindBackend {
        fn new(allow_pause: bool, allow_resume: bool) -> Self {
            Self {
                allow_pause_rebind: AtomicBool::new(allow_pause),
                allow_resume_rebind: AtomicBool::new(allow_resume),
                rebind_calls: Mutex::new(Vec::new()),
                emergency_stops: Mutex::new(Vec::new()),
                glow_states: Mutex::new(Vec::new()),
                banner_require_approvals: Mutex::new(Vec::new()),
                trigger_disconnect_on_pause_rebind: Mutex::new(None),
            }
        }
    }

    impl DesktopBackend for RebindBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn capabilities(&self) -> Vec<String> {
            aerodesk_protocol::PHASE1B_FULL_CAPABILITIES
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        }
        fn observe(&self, _req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            ObserveResult {
                ok: true,
                snapshot_id: Some(format!("s{control_epoch}")),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: "w_demo".into(),
                    hwnd: 1001,
                    pid: 2001,
                    app: "demo.exe".into(),
                    title: "Demo".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 800, 600],
                }),
                elements: vec![UiElementSummary {
                    element_ref: ElementRef::parse(&format!("@s{control_epoch}:e1")).unwrap(),
                    role: "Edit".into(),
                    name: "Input".into(),
                    value_preview: Some(String::new()),
                    editable: true,
                    focused: true,
                    enabled: None,
                    selected: None,
                    checked: None,
                    expanded: None,
                    aria_role: None,
                    invokable: None,
                    bounds: [10, 10, 200, 30],
                }],
                ..Default::default()
            }
        }
        fn check_hard_forbidden(&self, _: &OperationTarget) -> Option<String> {
            None
        }
        fn execute_type_text(
            &self,
            _: &ElementRef,
            _: &str,
            _: Option<&BeforeCondition>,
            _: Option<&ExpectCondition>,
            _: u64,
            _: &DisconnectSignal,
        ) -> TypeTextExecutionOutcome {
            TypeTextExecutionOutcome::UnknownInFlight {
                reason: "simulated async timeout".into(),
            }
        }
        fn emergency_stop_and_release_keys(&self, new_epoch: u64) {
            self.emergency_stops.lock().unwrap().push(new_epoch);
        }
        fn set_glow_state(&self, state: GlowVisualState) {
            self.glow_states.lock().unwrap().push(state);
        }
        fn update_visual_banner(&self, update: VisualBannerUpdate) {
            self.banner_require_approvals
                .lock()
                .unwrap()
                .push(update.require_approval);
        }
        fn rebind_epoch(&self, old_epoch: u64, new_epoch: u64) -> bool {
            let mut calls = self.rebind_calls.lock().unwrap();
            let is_first = calls.len() % 2 == 0;
            calls.push((old_epoch, new_epoch));
            if is_first {
                if let Some(sig) = self.trigger_disconnect_on_pause_rebind.lock().unwrap().take() {
                    sig.trigger();
                }
                self.allow_pause_rebind.load(Ordering::SeqCst)
            } else {
                self.allow_resume_rebind.load(Ordering::SeqCst)
            }
        }
    }

    // 1. Happy path: same live business connection (conn_id=42) rebounds E->P and P->R in-place with 0 Hidden / 0 emergency_stop.
    let backend = Arc::new(RebindBackend::new(true, true));
    let ledger_path = test_ledger("v4_rebind_happy");
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let caller = CallerCard::new("antigravity", "conv-rebind", None, true);
    let disc = DisconnectSignal::new();

    let obs: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
                Some(42),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs.ok);
    let ep_e = obs.control_epoch.unwrap();

    let unk: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    2,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-rebind-1",
                        "steps": [{"action": "type_text", "target": {"ref": format!("@s{ep_e}:e1")}, "text": "a"}]
                    }),
                    Some(caller.clone()),
                ),
                Some(42),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unk.phase, ActionPhase::Unknown);
    assert!(backend.emergency_stops.lock().unwrap().is_empty());
    assert!(!backend.glow_states.lock().unwrap().contains(&GlowVisualState::Hidden));

    let st: StatusResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(3, "desktop_status", json!({"operation_id": "op-rebind-1"}), Some(caller.clone())),
                Some(42),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st.can_resume, Some(true));
    assert_eq!(st.pause_reason.as_deref(), Some("unknown_in_flight"));

    // Interference from a second bridge with the SAME caller identity (conn_id=99) must see
    // can_resume=false, be rejected on observe/resume, and NEVER wipe conn_id=42's soft-pause slot.
    let st_other: StatusResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(31, "desktop_status", json!({"operation_id": "op-rebind-1"}), Some(caller.clone())),
                Some(99),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_other.can_resume, Some(false));

    // Owning live connection (conn_id=42) observing while soft-paused gets SessionPaused + pause_reason (NOT UserControl!)
    let obs_same: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(31, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
                Some(42),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!obs_same.ok);
    assert_eq!(obs_same.code, Some(ErrorCode::SessionPaused));
    assert_eq!(
        obs_same.owner.as_ref().and_then(|o| o.pause_reason.as_deref()),
        Some("unknown_in_flight")
    );

    // Different live connection (conn_id=99) of same caller gets Busy without touching original slot
    let obs_other: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(32, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
                Some(99),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!obs_other.ok);
    assert_eq!(obs_other.code, Some(ErrorCode::Busy));

    let resume_other: ControlResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                IpcRequest {
                    id: 33,
                    method: "desktop_control".into(),
                    params: json!({"action": "resume"}),
                    caller: Some(caller.clone()),
                    channel: IpcChannelKind::Business,
                },
                Some(99),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!resume_other.ok);
    assert_eq!(resume_other.code, Some(ErrorCode::Busy));

    // Original live connection (conn_id=42) still resumes in-place cleanly!
    let resumed: ControlResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                IpcRequest {
                    id: 4,
                    method: "desktop_control".into(),
                    params: json!({"action": "resume"}),
                    caller: Some(caller.clone()),
                    channel: IpcChannelKind::Business,
                },
                Some(42),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(resumed.ok);
    assert_eq!(resumed.state, "active");
    let calls = backend.rebind_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, ep_e);
    assert_eq!(calls[1].0, calls[0].1);
    assert_eq!(calls[1].1, resumed.control_epoch);
    assert!(backend.emergency_stops.lock().unwrap().is_empty());
    assert!(!backend.glow_states.lock().unwrap().contains(&GlowVisualState::Hidden));

    // Repeated resume on Active must NOT bump epoch or extinguish glow.
    let resumed_again: ControlResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                IpcRequest {
                    id: 41,
                    method: "desktop_control".into(),
                    params: json!({"action": "resume"}),
                    caller: Some(caller.clone()),
                    channel: IpcChannelKind::Business,
                },
                Some(42),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(resumed_again.ok);
    assert_eq!(resumed_again.control_epoch, resumed.control_epoch);
    assert!(backend.emergency_stops.lock().unwrap().is_empty());
    assert!(!backend.glow_states.lock().unwrap().contains(&GlowVisualState::Hidden));
    let _ = std::fs::remove_file(&ledger_path);

    // 2. Fail-closed path: P->R rebind returns false -> aborts resume, bumps R+1, tears down, forces require_approval=Some(true).
    let backend2 = Arc::new(RebindBackend::new(true, false));
    let ledger_path2 = test_ledger("v4_rebind_fail");
    let dispatcher2 = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path2),
        backend2.clone(),
    );
    let obs2: ObserveResult = serde_json::from_value(
        dispatcher2
            .handle_request_on_connection(
                make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
                Some(77),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    let ep2 = obs2.control_epoch.unwrap();
    let _ = dispatcher2.handle_request_on_connection(
        make_req(
            2,
            "desktop_act_batch",
            json!({
                "operation_id": "op-rebind-fail",
                "steps": [{"action": "type_text", "target": {"ref": format!("@s{ep2}:e1")}, "text": "a"}]
            }),
            Some(caller.clone()),
        ),
        Some(77),
        &disc,
    );
    let res_fail: ControlResult = serde_json::from_value(
        dispatcher2
            .handle_request_on_connection(
                IpcRequest {
                    id: 3,
                    method: "desktop_control".into(),
                    params: json!({"action": "resume"}),
                    caller: Some(caller.clone()),
                    channel: IpcChannelKind::Business,
                },
                Some(77),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!res_fail.ok, "failed backend rebind must NOT auto-resume");
    assert_eq!(res_fail.code, Some(ErrorCode::InternalError));
    assert_eq!(res_fail.next, Some(NextHint::Reobserve));
    assert!(
        res_fail.message.as_deref().unwrap_or("").contains("非真人接管")
            && res_fail
                .message
                .as_deref()
                .unwrap_or("")
                .contains(aerodesk_protocol::MONITOR_FAULT_GUIDANCE),
        "failed rebind must clarify monitor/visual fault with unified guidance: {:?}",
        res_fail.message
    );
    assert_eq!(
        backend2.emergency_stops.lock().unwrap().last().copied(),
        Some(res_fail.control_epoch)
    );
    // Retrying resume on the invalidated slot before release MUST stay blocked
    let res_retry_broken: ControlResult = serde_json::from_value(
        dispatcher2
            .handle_request_on_connection(
                IpcRequest {
                    id: 30,
                    method: "desktop_control".into(),
                    params: json!({"action": "resume"}),
                    caller: Some(caller.clone()),
                    channel: IpcChannelKind::Business,
                },
                Some(77),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!res_retry_broken.ok);
    assert_eq!(res_retry_broken.code, Some(ErrorCode::SessionPaused));
    // Release and start a healthy fresh session -> must NOT falsely lock out 15s auto-countdown (require_approval=None)
    let _ = dispatcher2.handle_request_on_connection(
        IpcRequest {
            id: 4,
            method: "desktop_control".into(),
            params: json!({"action": "release"}),
            caller: Some(caller.clone()),
            channel: IpcChannelKind::Control,
        },
        None,
        &disc,
    );
    let _ = dispatcher2.handle_request_on_connection(
        make_req(5, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
        Some(88),
        &disc,
    );
    assert_eq!(
        backend2.banner_require_approvals.lock().unwrap().last().copied(),
        Some(None),
        "internal rebind fault must sever broken slot without permanently locking unmanned 15s countdown"
    );
    let _ = std::fs::remove_file(&ledger_path2);

    // 3. Post-rebind disconnect during E->P bumps P+1 so emergency_stop tears down migrated presence on P.
    let backend3 = Arc::new(RebindBackend::new(true, true));
    let disc3 = DisconnectSignal::new();
    *backend3.trigger_disconnect_on_pause_rebind.lock().unwrap() = Some(disc3.clone());
    let ledger_path3 = test_ledger("v4_rebind_post_disc");
    let dispatcher3 = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path3),
        backend3.clone(),
    );
    let obs3: ObserveResult = serde_json::from_value(
        dispatcher3
            .handle_request_on_connection(
                make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
                Some(91),
                &DisconnectSignal::new(),
            )
            .result
            .unwrap(),
    )
    .unwrap();
    let ep3 = obs3.control_epoch.unwrap();
    let _ = dispatcher3.handle_request_on_connection(
        make_req(
            2,
            "desktop_act_batch",
            json!({
                "operation_id": "op-rebind-post-disc",
                "steps": [{"action": "type_text", "target": {"ref": format!("@s{ep3}:e1")}, "text": "a"}]
            }),
            Some(caller.clone()),
        ),
        Some(91),
        &disc3,
    );
    let rebind_p = backend3.rebind_calls.lock().unwrap()[0].1;
    let stop_ep = backend3.emergency_stops.lock().unwrap().last().copied().unwrap();
    assert!(
        stop_ep > rebind_p,
        "post-rebind disconnect must bump above P ({rebind_p}) to clear migrated presence, got {stop_ep}"
    );
    let _ = std::fs::remove_file(&ledger_path3);
}

#[test]
fn static_incompatible_action_target_combinations_reject_with_zero_execution_attempts() {
    let ledger_path = test_ledger("v4_static_matrix");
    let backend = Arc::new(FakeBackend::new());
    let mut frame = backend.observe(&ObserveRequest::default(), 2);
    frame.elements.clear();
    frame.image = Some(ImagePayload {
        image_id: "matrix-frame".into(),
        mime_type: "image/png".into(),
        width: 800,
        height: 600,
        virtual_origin: [100, 100],
        scale: [1.0, 1.0],
        data_base64: String::new(),
    });
    backend.set_next_observe(frame);
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend,
    );
    let caller = CallerCard::new("antigravity", "conv-matrix", None, true);
    let disc = DisconnectSignal::new();

    let obs: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(1, "desktop_observe", json!({"view": "image"}), Some(caller.clone())),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    let image_id = obs.image.unwrap().image_id;

    let bad_prefer: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    2,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-bad-prefer",
                        "steps": [{
                            "action": "click",
                            "target": {"image_id": image_id, "x": 10, "y": 10},
                            "prefer_control": true
                        }]
                    }),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!bad_prefer.ok);
    assert_eq!(bad_prefer.code, Some(ErrorCode::InvalidParams));
    assert_eq!(bad_prefer.execution_attempts, Some(0));

    let bad_selected: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    3,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-bad-sel",
                        "steps": [{
                            "action": "click",
                            "target": {"image_id": image_id, "x": 10, "y": 10},
                            "expect": {"element_selected": true}
                        }]
                    }),
                    Some(caller),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!bad_selected.ok);
    assert_eq!(bad_selected.code, Some(ErrorCode::InvalidParams));
    assert_eq!(bad_selected.execution_attempts, Some(0));

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn non_activating_image_click_post_observe_retargets_same_window_and_never_falls_back_to_background() {
    struct FloatingBackend {
        observe_window_requests: Mutex<Vec<Option<String>>>,
        post_observe_missing: AtomicBool,
    }

    impl DesktopBackend for FloatingBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn execute_type_text(
            &self,
            _: &ElementRef,
            _: &str,
            _: Option<&BeforeCondition>,
            _: Option<&ExpectCondition>,
            _: u64,
            _: &DisconnectSignal,
        ) -> TypeTextExecutionOutcome {
            panic!("悬浮窗点按不应触发文本写入")
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
        fn capabilities(&self) -> Vec<String> {
            aerodesk_protocol::PHASE1B_FULL_CAPABILITIES
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        }
        fn observe(&self, req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            let mut reqs = self.observe_window_requests.lock().unwrap();
            let call_idx = reqs.len();
            reqs.push(req.window_id.clone());
            if call_idx > 0 && self.post_observe_missing.load(Ordering::SeqCst) {
                return ObserveResult {
                    ok: false,
                    control_epoch: Some(control_epoch),
                    code: Some(ErrorCode::StaleRef),
                    message: Some("target floating window closed".into()),
                    next: Some(NextHint::Reobserve),
                    ..Default::default()
                };
            }
            let snap = format!("s_float_{call_idx}");
            ObserveResult {
                ok: true,
                snapshot_id: Some(snap.clone()),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: "w_float".into(),
                    hwnd: 1009,
                    pid: 2009,
                    app: "monitor.exe".into(),
                    title: "悬浮诊断面板".into(),
                    focused: false,
                    non_activating: true,
                    bounds: [100, 50, 400, 300],
                }),
                image: Some(ImagePayload {
                    image_id: format!("{snap}:image"),
                    mime_type: "image/jpeg".into(),
                    width: 400,
                    height: 300,
                    virtual_origin: [100, 50],
                    scale: [1.0, 1.0],
                    data_base64: "AA==".into(),
                }),
                ..Default::default()
            }
        }
        fn check_hard_forbidden(&self, _: &OperationTarget) -> Option<String> {
            None
        }
        fn execute_step(
            &self,
            _: &ResolvedActStep,
            _: u64,
            _: &DisconnectSignal,
        ) -> StepExecutionOutcome {
            StepExecutionOutcome::SubmittedUnverified {
                evidence: Evidence {
                    check: Some("click".into()),
                    matched: None,
                    verified_prefix_chars: None,
                    note: None,
                },
                reason: "动作已交给目标，但还没核实目标结果".into(),
            }
        }
    }

    let backend = Arc::new(FloatingBackend {
        observe_window_requests: Mutex::new(Vec::new()),
        post_observe_missing: AtomicBool::new(false),
    });
    let ledger_path = test_ledger("v4_non_activating_post_observe");
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    )
    .with_post_observe_settle_delay(Duration::ZERO);
    let caller = CallerCard::new("antigravity", "conv-float", None, true);
    let disc = DisconnectSignal::new();

    // 1. Observe non-activating window -> click its image_id -> post_observe MUST target `Some("w_float")`
    let obs: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    1,
                    "desktop_observe",
                    json!({"view": "image", "window_id": "w_float"}),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    let img_id = obs.image.unwrap().image_id;

    let act1: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    2,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-float-click-1",
                        "post_observe": "image",
                        "steps": [{"action": "click", "target": {"image_id": img_id, "x": 50, "y": 40}}]
                    }),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!act1.ok && act1.phase == ActionPhase::Submitted);
    let po1 = act1.post_observe.expect("same non_activating window should be attached");
    assert_eq!(po1.window.as_ref().unwrap().window_id, "w_float");
    assert_eq!(
        backend.observe_window_requests.lock().unwrap().last().cloned(),
        Some(Some("w_float".to_string()))
    );

    // 2. Next click causes floating window to vanish -> post_observe stays None, never falls back,
    // keeps `Submitted` phase, and appends clear guidance.
    backend.post_observe_missing.store(true, Ordering::SeqCst);
    let img_id2 = po1.image.unwrap().image_id;
    let act2: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    3,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-float-click-2",
                        "post_observe": "image",
                        "steps": [{"action": "click", "target": {"image_id": img_id2, "x": 50, "y": 40}}]
                    }),
                    Some(caller),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!act2.ok && act2.phase == ActionPhase::Submitted);
    assert!(act2.post_observe.is_none());
    assert!(
        act2.message
            .as_deref()
            .unwrap_or("")
            .contains("未再观察到目标窗，请调 desktop_windows 确认"),
        "missing floating window must warn caller clearly instead of falling back to background"
    );

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn occlusion_diagnostic_redacts_third_party_window_for_restricted_and_readonly_scopes() {
    let raw = "无法核实控件中心，未按下。当前点位被「隐私浮窗」(w_999) 遮挡，请先收起或移开该窗。";
    let full = AuthorizationScope::FullDesktopBlacklist {
        allowed_critical_actions: Vec::new(),
        owner_preauthorized: false,
    };
    assert_eq!(sanitize_occlusion_reason_for_scope(raw.into(), &full), raw);

    let restricted = AuthorizationScope::Restricted {
        allowed_apps: vec!["notepad.exe".into()],
        allow_write: true,
        allowed_critical_actions: Vec::new(),
        owner_preauthorized: false,
    };
    let redacted_r = sanitize_occlusion_reason_for_scope(raw.into(), &restricted);
    assert!(redacted_r.starts_with("无法核实控件中心，未按下。"));
    assert!(redacted_r.ends_with("当前点位被其它窗口遮挡，请在授权范围核对。"));
    assert!(!redacted_r.contains("隐私浮窗") && !redacted_r.contains("w_999"));

    let redacted_ro = sanitize_occlusion_reason_for_scope(raw.into(), &AuthorizationScope::ReadOnly);
    assert!(redacted_ro.ends_with("当前点位被其它窗口遮挡，请在授权范围核对。"));
    assert!(!redacted_ro.contains("隐私浮窗"));

    let unrelated = "stale_ref:原图中要操作的位置已经改变";
    assert_eq!(
        sanitize_occlusion_reason_for_scope(unrelated.into(), &restricted),
        unrelated
    );
}

#[test]
fn both_detail_matrix_unlocks_full_preserves_post_both_2048_and_tree_post_1152() {
    let make_items = |count: usize, prefix: &str| -> Vec<UiElementSummary> {
        (1..=count)
            .map(|i| UiElementSummary {
                element_ref: ElementRef::parse(&format!("@s_mat:e{i}")).unwrap(),
                role: "Button".into(),
                name: format!("{prefix}{i:02}"),
                value_preview: None,
                editable: false,
                focused: i == 1,
                enabled: None,
                selected: None,
                checked: None,
                expanded: None,
                aria_role: None,
                invokable: Some(true),
                bounds: [10, (i as i32) * 20, 100, 18],
            })
            .collect()
    };

    // 1. Direct both+brief caps at 8 items (aligns with upstream Brief=8, no inversion vs tree+brief).
    let mut brief_both = make_items(12, "b");
    let mut brief_trunc = false;
    compact_observe_elements_for_budget(&mut brief_both, &mut brief_trunc, DetailLevel::Brief, false, true);
    assert!(brief_trunc);
    assert_eq!(brief_both.len(), 8);

    // 2. Direct both+normal allows up to 16 items / 2560 B (does not chop 16 medium items at 2048 B).
    let mut normal_both = make_items(20, "资料卡按钮");
    let mut normal_trunc = false;
    compact_observe_elements_for_budget(&mut normal_both, &mut normal_trunc, DetailLevel::Normal, false, true);
    assert!(normal_trunc);
    assert_eq!(normal_both.len(), 16);
    assert!(serde_json::to_vec(&normal_both).unwrap().len() <= 2_560);

    // 3. Direct both+full unlocks 80 items / 6400 B (matches tree+full, no longer trapped at 16 / 2048 B).
    let mut full_both = make_items(36, "卡片");
    let mut full_trunc = false;
    compact_observe_elements_for_budget(&mut full_both, &mut full_trunc, DetailLevel::Full, false, true);
    assert!(!full_trunc, "36 compact cards must fit intact under direct both+full 6400 B / 80 cap");
    assert_eq!(full_both.len(), 36);
    assert!(serde_json::to_vec(&full_both).unwrap().len() <= 6_400);

    // 4. post_observe=both stays capped at 2048 B / 16 items even if DetailLevel::Full is somehow passed.
    let mut post_both = make_items(24, "p");
    let mut post_both_trunc = false;
    compact_observe_elements_for_budget(&mut post_both, &mut post_both_trunc, DetailLevel::Full, true, true);
    assert!(post_both_trunc);
    assert!(post_both.len() <= 16);
    assert!(serde_json::to_vec(&post_both).unwrap().len() <= 2_048);

    // 5. post_observe=tree stays strictly capped at 1152 B / 8 items.
    let mut post_tree = make_items(12, "t");
    let mut post_tree_trunc = false;
    compact_observe_elements_for_budget(&mut post_tree, &mut post_tree_trunc, DetailLevel::Full, true, false);
    assert!(post_tree_trunc);
    assert!(post_tree.len() <= 8);
    assert!(serde_json::to_vec(&post_tree).unwrap().len() <= 1_152);
}

#[test]
fn zoom_validates_authoritative_frame_bounds_diagnoses_scale_and_prevents_stale_coord_revival() {
    struct ZoomBoundsBackend {
        zoom_calls: AtomicUsize,
        obs_calls: AtomicUsize,
        enter_zoom: Arc<std::sync::Barrier>,
        release_zoom: Arc<std::sync::Barrier>,
        block_next_zoom: AtomicBool,
    }

    impl DesktopBackend for ZoomBoundsBackend {
        fn ocr_available(&self) -> bool { false }
        fn capabilities(&self) -> Vec<String> {
            aerodesk_protocol::PHASE1B_FULL_CAPABILITIES
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        }
        fn observe(&self, _req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            let n = self.obs_calls.fetch_add(1, Ordering::SeqCst) + 1;
            ObserveResult {
                ok: true,
                snapshot_id: Some(format!("s_zb_{n}")),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: "w_zb".into(),
                    hwnd: 1001,
                    pid: 2001,
                    app: "chrome.exe".into(),
                    title: "Mock Browser".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 1920, 1494],
                }),
                image: Some(ImagePayload {
                    image_id: format!("img_zb_{n}"),
                    mime_type: "image/jpeg".into(),
                    width: 960,
                    height: 747,
                    virtual_origin: [0, 0],
                    scale: [2.0, 2.0],
                    data_base64: "AA==".into(),
                }),
                ..Default::default()
            }
        }
        fn zoom(&self, req: &ZoomRequest, control_epoch: u64) -> ZoomResult {
            let n = self.zoom_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if self.block_next_zoom.swap(false, Ordering::SeqCst) {
                self.enter_zoom.wait();
                self.release_zoom.wait();
            }
            ZoomResult {
                ok: true,
                snapshot_id: Some(req.snapshot_id.clone()),
                control_epoch: Some(control_epoch),
                copied_to_clipboard: req.copy_to_clipboard,
                image: Some(ImagePayload {
                    image_id: format!("{}:z{n}", req.snapshot_id),
                    mime_type: "image/png".into(),
                    width: req.region[2] as u32,
                    height: req.region[3] as u32,
                    virtual_origin: [req.region[0] * 2, req.region[1] * 2],
                    scale: [1.0, 1.0],
                    data_base64: "AA==".into(),
                }),
                ..Default::default()
            }
        }
        fn check_hard_forbidden(&self, _: &OperationTarget) -> Option<String> { None }
        fn execute_type_text(
            &self,
            _: &ElementRef,
            _: &str,
            _: Option<&aerodesk_protocol::BeforeCondition>,
            _: Option<&aerodesk_protocol::ExpectCondition>,
            _: u64,
            _: &DisconnectSignal,
        ) -> TypeTextExecutionOutcome {
            TypeTextExecutionOutcome::Confirmed {
                matched_text_len: 0,
            }
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
    }

    let backend = Arc::new(ZoomBoundsBackend {
        zoom_calls: AtomicUsize::new(0),
        obs_calls: AtomicUsize::new(0),
        enter_zoom: Arc::new(std::sync::Barrier::new(2)),
        release_zoom: Arc::new(std::sync::Barrier::new(2)),
        block_next_zoom: AtomicBool::new(false),
    });
    let ledger_path = test_ledger("zoom_bounds_and_revival");
    let dispatcher = Arc::new(DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    ));
    let caller = CallerCard::new("antigravity", "conv-zb", None, true);
    let other = CallerCard::new("codex", "conv-zb-other", None, true);
    let disc = DisconnectSignal::new();

    // Idle zoom NEVER leaks frame dimensions
    let idle_z: ZoomResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(1, "desktop_zoom", json!({"snapshot_id": "s_zb_1", "region": [900, 0, 180, 35]}), Some(caller.clone())),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(idle_z.code, Some(ErrorCode::StaleRef));
    assert!(!idle_z.message.unwrap_or_default().contains("960"));

    // Prime 960x747 overview (scale 2.0)
    let obs1: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(2, "desktop_observe", json!({"view": "both"}), Some(caller.clone())),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(obs1.snapshot_id.as_deref(), Some("s_zb_1"));

    // Non-owner busy NEVER leaks frame dimensions
    let busy_z: ZoomResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(3, "desktop_zoom", json!({"snapshot_id": "s_zb_1", "region": [900, 0, 180, 35]}), Some(other)),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(busy_z.code, Some(ErrorCode::Busy));
    assert!(!busy_z.message.unwrap_or_default().contains("960"));

    // Out-of-bounds physical-bounds region (850+180=1030 > 960, within 1920) fails fast with 0 backend calls & scale hint
    let oob_z: ZoomResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    4,
                    "desktop_zoom",
                    json!({"snapshot_id": "s_zb_1", "region": [850, 600, 180, 35], "copy_to_clipboard": true}),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!oob_z.ok && !oob_z.copied_to_clipboard);
    assert_eq!(oob_z.code, Some(ErrorCode::InvalidParams));
    assert_eq!(oob_z.next, Some(NextHint::FixRequest));
    let oob_msg = oob_z.message.unwrap_or_default();
    assert!(oob_msg.contains("0..960 x 0..747"), "got: {oob_msg}");
    assert!(oob_msg.contains("x=0..780"), "got: {oob_msg}");
    assert!(oob_msg.contains("2.00x"), "got: {oob_msg}");
    assert_eq!(backend.zoom_calls.load(Ordering::SeqCst), 0);

    // Exact flush right/bottom edge [780, 712, 180, 35] succeeds; 3rd read-only zoom attaches gentle guidance
    for seq in 1..=3u64 {
        let z: ZoomResult = serde_json::from_value(
            dispatcher
                .handle_request(
                    make_req(
                        10 + seq,
                        "desktop_zoom",
                        json!({"snapshot_id": "s_zb_1", "region": [780, 712, 180, 35]}),
                        Some(caller.clone()),
                    ),
                    &disc,
                )
                .result
                .unwrap(),
        )
        .unwrap();
        assert!(z.ok);
        if seq < 3 {
            assert!(z.message.is_none());
        } else {
            assert!(z.message.as_deref().unwrap_or("").contains("同一快照已连续放大多次"));
        }
    }

    // Concurrent newer observe during in-flight backend.zoom MUST NOT allow the older crop to register click coords
    backend.block_next_zoom.store(true, Ordering::SeqCst);
    let d_bg = dispatcher.clone();
    let c_bg = caller.clone();
    let disc_bg = disc.clone();
    let t = thread::spawn(move || {
        serde_json::from_value::<ZoomResult>(
            d_bg.handle_request(
                make_req(20, "desktop_zoom", json!({"snapshot_id": "s_zb_1", "region": [0, 0, 200, 100]}), Some(c_bg)),
                &disc_bg,
            )
            .result
            .unwrap(),
        )
        .unwrap()
    });
    backend.enter_zoom.wait();
    let obs2: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(21, "desktop_observe", json!({"view": "both"}), Some(caller.clone())),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(obs2.snapshot_id.as_deref(), Some("s_zb_2"));
    backend.release_zoom.wait();

    let slow_z = t.join().unwrap();
    assert!(slow_z.ok);
    let stale_crop_id = slow_z.image.unwrap().image_id;
    let act_res: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    22,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-stale-crop-after-newer-obs",
                        "steps": [{"action": "click", "target": {"image_id": stale_crop_id, "x": 10, "y": 10}}]
                    }),
                    Some(caller),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!act_res.ok && act_res.code == Some(ErrorCode::StaleRef));

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn session_caller_label_sanitizes_isolates_connections_and_clears_across_lifecycle() {
    let backend = Arc::new(FakeBackend::new());
    let ledger_path = test_ledger("session_caller_label_lifecycle");
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let owner = CallerCard::new("antigravity", "conv-shared", Some("Antigravity".into()), true);
    let other = CallerCard::new("codex", "conv-other", Some("Codex".into()), true);
    let disc = DisconnectSignal::new();

    // 1. First claim on conn 10 with dirty control/bidi chars + long suffix -> sanitized & prefixed by trusted host
    let dirty = "  \u{202e}写周报对话\n\t· 查表格123456789012345678901234567890  ";
    let r1: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(1, "desktop_observe", json!({"view": "tree", "caller_label": dirty}), Some(owner.clone())),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(r1.ok);
    let b1 = backend.banner_history.lock().unwrap().last().unwrap().caller_label.clone();
    assert!(b1.starts_with("Antigravity · 写周报对话 · 查表格"), "got: {b1}");
    assert!(!b1.contains('\n') && !b1.contains('\u{202e}'));
    assert!(
        b1.chars().count()
            <= "Antigravity · ".chars().count() + aerodesk_protocol::MAX_SESSION_CALLER_LABEL_CHARS
    );

    // 2. PublicOwnerSummary keeps trusted CallerCard label (never replaced by caller_label),
    //    and non-owner busy rejection NEVER pollutes the active session's display note.
    let busy_r: WindowsResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(2, "desktop_windows", json!({"caller_label": "伪造名字"}), Some(other)),
                Some(20),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(busy_r.code, Some(ErrorCode::Busy));
    assert_eq!(busy_r.owner.as_ref().unwrap().label, "Antigravity");

    // 3. Follow-up on same conn 10 trying to overwrite caller_label retains original session label
    let obs_same: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(3, "desktop_observe", json!({"view": "tree", "caller_label": "试图改名"}), Some(owner.clone())),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs_same.ok);
    assert_eq!(backend.banner_history.lock().unwrap().last().unwrap().caller_label, b1);

    // 4. Switching to a new connection (conn 11) with same CallerCard clears prior note so it never leaks across chats
    let obs_new_conn: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(4, "desktop_observe", json!({"view": "tree"}), Some(owner.clone())),
                Some(11),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs_new_conn.ok);
    assert_eq!(backend.banner_history.lock().unwrap().last().unwrap().caller_label, "Antigravity");

    // 5. Release clears session note; next task sets its own clean label
    let rel: ControlResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(5, "desktop_control", json!({"action": "release"}), Some(owner.clone())),
                Some(11),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(rel.ok);

    let r_next: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(6, "desktop_observe", json!({"view": "tree", "caller_label": "第二会话"}), Some(owner.clone())),
                Some(12),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(r_next.ok);
    assert_eq!(
        backend.banner_history.lock().unwrap().last().unwrap().caller_label,
        "Antigravity · 第二会话"
    );

    // 6. Disconnect clears note before next reconnect
    let _ = dispatcher.on_client_disconnected(&owner, Some(12), true);
    let r_after_disc: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(7, "desktop_observe", json!({"view": "tree"}), Some(owner)),
                Some(13),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(r_after_disc.ok);
    assert_eq!(backend.banner_history.lock().unwrap().last().unwrap().caller_label, "Antigravity");

    // 7. Request fingerprints ignore caller_label
    let a1 = ActBatchRequest {
        operation_id: "fp-1".into(),
        steps: vec![],
        scope: None,
        post_observe: PostObserveMode::None,
        caller_label: None,
        mode: None,
    };
    let a2 = ActBatchRequest {
        caller_label: Some("不同对话名".into()),
        mode: None,
        ..a1.clone()
    };
    assert_eq!(a1.request_fingerprint(), a2.request_fingerprint());

    let l1 = LaunchAppRequest {
        operation_id: "lfp-1".into(),
        app: "notepad.exe".into(),
        document: None,
        reuse_existing: true,
        timeout_ms: None,
        scope: None,
        post_observe: PostObserveMode::None,
        caller_label: None,
        mode: None,
    };
    let l2 = LaunchAppRequest {
        caller_label: Some("不同对话名".into()),
        ..l1.clone()
    };
    assert_eq!(l1.request_fingerprint(), l2.request_fingerprint());

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn session_mode_normal_turbo_enforces_lock_scope_lifecycle_soft_rebind_and_old_op_replay() {
    use aerodesk_protocol::{CriticalActionIntent, CriticalActionKind, StepTargetInfo, TargetContext};

    struct ModeTestBackend {
        banners: Mutex<Vec<VisualBannerUpdate>>,
        exec_calls: AtomicUsize,
        obs_seq: AtomicUsize,
        next_unknown_in_flight: AtomicBool,
        allow_rebind: AtomicBool,
    }

    impl ModeTestBackend {
        fn new() -> Self {
            Self {
                banners: Mutex::new(Vec::new()),
                exec_calls: AtomicUsize::new(0),
                obs_seq: AtomicUsize::new(0),
                next_unknown_in_flight: AtomicBool::new(false),
                allow_rebind: AtomicBool::new(true),
            }
        }
        fn last_banner_mode(&self) -> SessionMode {
            self.banners
                .lock()
                .unwrap()
                .last()
                .expect("expected visual banner update")
                .session_mode
        }
    }

    impl DesktopBackend for ModeTestBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn execute_type_text(
            &self,
            _: &ElementRef,
            _: &str,
            _: Option<&BeforeCondition>,
            _: Option<&ExpectCondition>,
            _: u64,
            _: &DisconnectSignal,
        ) -> TypeTextExecutionOutcome {
            panic!("unused in mode test")
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
        fn update_visual_banner(&self, update: VisualBannerUpdate) {
            self.banners.lock().unwrap().push(update);
        }
        fn rebind_epoch(&self, _from: u64, _to: u64) -> bool {
            self.allow_rebind.load(Ordering::SeqCst)
        }
        fn capabilities(&self) -> Vec<String> {
            aerodesk_protocol::PHASE1B_FULL_CAPABILITIES
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        }
        fn observe(&self, _req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            let n = self.obs_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let snap = format!("s_m{n}");
            ObserveResult {
                ok: true,
                snapshot_id: Some(snap.clone()),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: "w_chat".into(),
                    hwnd: 5001,
                    pid: 6001,
                    app: "qq.exe".into(),
                    title: "好友聊天".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 800, 600],
                }),
                elements: vec![
                    UiElementSummary {
                        element_ref: ElementRef::parse(&format!("@{snap}:e_send")).unwrap(),
                        role: "Button".into(),
                        name: "发送".into(),
                        value_preview: None,
                        editable: false,
                        focused: false,
                        enabled: Some(true),
                        selected: None,
                        expanded: None,
                        checked: None,
                        aria_role: None,
                        invokable: Some(true),
                        bounds: [600, 520, 80, 32],
                    },
                    UiElementSummary {
                        element_ref: ElementRef::parse(&format!("@{snap}:e_pay")).unwrap(),
                        role: "Button".into(),
                        name: "立即付款".into(),
                        value_preview: None,
                        editable: false,
                        focused: false,
                        enabled: Some(true),
                        selected: None,
                        expanded: None,
                        checked: None,
                        aria_role: None,
                        invokable: Some(true),
                        bounds: [600, 460, 80, 32],
                    },
                ],
                ..Default::default()
            }
        }
        fn inspect_step_checked(&self, step: &ResolvedActStep) -> TargetInspection {
            if let ResolvedActStep::Click {
                target: ResolvedTarget::Element(er),
                ..
            } = step
            {
                if er.element_id == "e_send" {
                    return TargetInspection::Target(StepTargetInfo {
                        context: TargetContext {
                            process_name: Some("qq.exe".into()),
                            window_title: Some("好友聊天".into()),
                            ..Default::default()
                        },
                        critical_action: Some(CriticalActionIntent {
                            kind: CriticalActionKind::SendMessage,
                            recipient_or_target: Some("好友".into()),
                            action_label: "发送消息".into(),
                            summary: "自动汇报".into(),
                            binding_payload: Some("len=4".into()),
                        }),
                    });
                }
                if er.element_id == "e_pay" {
                    return TargetInspection::Target(StepTargetInfo {
                        context: TargetContext {
                            process_name: Some("chrome.exe".into()),
                            window_title: Some("收银台".into()),
                            is_live_payment_action: true,
                            ..Default::default()
                        },
                        critical_action: None,
                    });
                }
            }
            TargetInspection::NotApplicable
        }
        fn execute_step(
            &self,
            _step: &ResolvedActStep,
            _control_epoch: u64,
            _disconnect: &DisconnectSignal,
        ) -> StepExecutionOutcome {
            self.exec_calls.fetch_add(1, Ordering::SeqCst);
            if self.next_unknown_in_flight.swap(false, Ordering::SeqCst) {
                return StepExecutionOutcome::UnknownInFlight {
                    reason: "simulated unknown".into(),
                };
            }
            StepExecutionOutcome::Confirmed {
                evidence: Evidence {
                    check: Some("clicked".into()),
                    matched: Some(true),
                    verified_prefix_chars: None,
                    note: None,
                },
            }
        }
        fn check_hard_forbidden(&self, _: &OperationTarget) -> Option<String> {
            None
        }
    }

    let backend = Arc::new(ModeTestBackend::new());
    let ledger_path = test_ledger("session_mode_adversarial");
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let owner = CallerCard::new("antigravity", "conv-mode", Some("Antigravity".into()), true);
    let disc = DisconnectSignal::new();

    // 1. Default session starts in Normal; mid-session stealth upgrade to Turbo MUST be rejected.
    let obs_n1: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(1, "desktop_observe", json!({"view": "tree"}), Some(owner.clone())),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs_n1.ok);
    assert_eq!(backend.last_banner_mode(), SessionMode::Normal);

    let obs_stealth: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(2, "desktop_observe", json!({"view": "tree", "mode": "turbo"}), Some(owner.clone())),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs_stealth.ok);
    assert_eq!(
        backend.last_banner_mode(),
        SessionMode::Normal,
        "mid-session mode='turbo' MUST NOT upgrade an active Normal session"
    );

    // 1b. Ordinary pause -> resume in the same live session MUST NOT unlock Normal -> Turbo stealth upgrade.
    let _: ControlResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(21, "desktop_control", json!({"action": "pause"}), Some(owner.clone())),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    let _: ControlResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(22, "desktop_control", json!({"action": "resume"}), Some(owner.clone())),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    let obs_after_pause: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(23, "desktop_observe", json!({"view": "tree", "mode": "turbo"}), Some(owner.clone())),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs_after_pause.ok);
    assert_eq!(
        backend.last_banner_mode(),
        SessionMode::Normal,
        "pause -> resume in same live session MUST NOT allow stealth upgrade to Turbo"
    );

    let send_ref_n = format!("@{}:e_send", obs_after_pause.snapshot_id.as_deref().unwrap());
    let blocked_send: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    3,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-send-normal-1",
                        "mode": "turbo",
                        "steps": [{"action": "click", "target": {"ref": send_ref_n}}]
                    }),
                    Some(owner.clone()),
                ),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!blocked_send.ok);
    assert_eq!(blocked_send.code, Some(ErrorCode::ConfirmationRequired));
    assert_eq!(blocked_send.execution_attempts, Some(0));
    assert_eq!(backend.exec_calls.load(Ordering::SeqCst), 0);

    // 2. Release & start a fresh Turbo session (without explicit host scope).
    let _: ControlResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(4, "desktop_control", json!({"action": "release"}), Some(owner.clone())),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();

    let obs_t1: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(5, "desktop_observe", json!({"view": "tree", "mode": "turbo"}), Some(owner.clone())),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs_t1.ok);
    assert_eq!(backend.last_banner_mode(), SessionMode::Turbo);

    // 3. Old operation_id from Normal confirmation stop MUST NOT replay or execute under Turbo!
    let replay_old: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    6,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-send-normal-1",
                        "mode": "turbo",
                        "steps": [{"action": "click", "target": {"ref": send_ref_n}}]
                    }),
                    Some(owner.clone()),
                ),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!replay_old.ok);
    assert_eq!(replay_old.code, Some(ErrorCode::ConfirmationRequired));
    assert_eq!(backend.exec_calls.load(Ordering::SeqCst), 0);

    // 4. Fresh operation_id in Turbo session executes ordinary SendMessage with 0 confirmation popups,
    //    while live payment stays strictly HardForbidden!
    let snap_t1 = obs_t1.snapshot_id.as_deref().unwrap();
    let ok_turbo: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    7,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-send-turbo-1",
                        "steps": [{"action": "click", "target": {"ref": format!("@{snap_t1}:e_send")}}]
                    }),
                    Some(owner.clone()),
                ),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(ok_turbo.ok);
    assert_eq!(backend.exec_calls.load(Ordering::SeqCst), 1);

    let pay_denied: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    8,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-pay-turbo-1",
                        "steps": [{"action": "click", "target": {"ref": format!("@{snap_t1}:e_pay")}}]
                    }),
                    Some(owner.clone()),
                ),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!pay_denied.ok);
    assert_eq!(pay_denied.code, Some(ErrorCode::HardForbidden));
    assert_eq!(backend.exec_calls.load(Ordering::SeqCst), 1);

    // 5. Failed soft-rebind (E -> P rebind rejected) resets Turbo back to Normal (no privilege leak).
    backend.allow_rebind.store(false, Ordering::SeqCst);
    backend.next_unknown_in_flight.store(true, Ordering::SeqCst);
    let unk: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    9,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-turbo-unknown",
                        "steps": [{"action": "click", "target": {"ref": format!("@{snap_t1}:e_send")}}]
                    }),
                    Some(owner.clone()),
                ),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unk.phase, ActionPhase::Unknown);
    assert_eq!(backend.exec_calls.load(Ordering::SeqCst), 2);
    let _ = dispatcher.approve_user_resume(&owner).unwrap();
    let obs_after_fail_rebind: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(10, "desktop_observe", json!({"view": "tree"}), Some(owner.clone())),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs_after_fail_rebind.ok);
    assert_eq!(
        backend.last_banner_mode(),
        SessionMode::Normal,
        "failed soft-rebind MUST reset Turbo back to Normal"
    );

    // 6. Disconnect + reconnect without mode MUST NOT inherit Turbo; and Normal surviving soft-rebind
    //    MUST NOT stealth-upgrade to Turbo after resume.
    let _: ControlResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(11, "desktop_control", json!({"action": "release"}), Some(owner.clone())),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    let _: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(12, "desktop_observe", json!({"view": "tree", "mode": "turbo"}), Some(owner.clone())),
                Some(20),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(backend.last_banner_mode(), SessionMode::Turbo);
    let _ = dispatcher.on_client_disconnected(&owner, Some(20), true);
    let obs_reconn: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(13, "desktop_observe", json!({"view": "tree"}), Some(owner.clone())),
                Some(21),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs_reconn.ok);
    assert_eq!(
        backend.last_banner_mode(),
        SessionMode::Normal,
        "disconnect/reconnect MUST clear prior Turbo mode"
    );

    // Soft-rebind while in Normal: resuming on same live conn keeps Normal locked (no stealth upgrade)
    let snap_r = obs_reconn.snapshot_id.as_deref().unwrap();
    let _: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    14,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-normal-rebind-check",
                        "steps": [{"action": "click", "target": {"ref": format!("@{snap_r}:e_send")}}]
                    }),
                    Some(owner.clone()),
                ),
                Some(21),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    // Simulate soft pause from an approved Normal session by running a harmless hotkey that returns UnknownInFlight
    backend.allow_rebind.store(true, Ordering::SeqCst);
    backend.next_unknown_in_flight.store(true, Ordering::SeqCst);
    let unk_n: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    15,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-normal-soft-unk",
                        "steps": [{"action": "hotkey", "keys": ["Escape"]}]
                    }),
                    Some(owner.clone()),
                ),
                Some(21),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unk_n.phase, ActionPhase::Unknown);
    let res_n: ControlResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(16, "desktop_control", json!({"action": "resume"}), Some(owner.clone())),
                Some(21),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(res_n.ok);
    let obs_after_soft_n: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(17, "desktop_observe", json!({"view": "tree", "mode": "turbo"}), Some(owner.clone())),
                Some(21),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs_after_soft_n.ok);
    assert_eq!(
        backend.last_banner_mode(),
        SessionMode::Normal,
        "soft-rebind of Normal session MUST NOT allow stealth upgrade to Turbo"
    );

    // 7. Explicit host scope (EVEN empty-grant FullDesktopBlacklist from --scope-file) forces Normal UI & policy!
    let _: ControlResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(18, "desktop_control", json!({"action": "release"}), Some(owner.clone())),
                Some(21),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    let explicit_empty_full = AuthorizationScope::FullDesktopBlacklist {
        owner_preauthorized: true,
        allowed_critical_actions: Vec::new(),
    };
    let obs_scoped: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    19,
                    "desktop_observe",
                    json!({"view": "tree", "mode": "turbo", "scope": explicit_empty_full}),
                    Some(owner.clone()),
                ),
                Some(30),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs_scoped.ok);
    assert_eq!(
        backend.last_banner_mode(),
        SessionMode::Normal,
        "explicit host scope (even empty-grant FullDesktopBlacklist) MUST NEVER display fake Turbo"
    );
    let snap_sc = obs_scoped.snapshot_id.as_deref().unwrap();
    let exec_before_scoped = backend.exec_calls.load(Ordering::SeqCst);
    let scoped_send: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    20,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-scoped-turbo-blocked",
                        "mode": "turbo",
                        "scope": explicit_empty_full,
                        "steps": [{"action": "click", "target": {"ref": format!("@{snap_sc}:e_send")}}]
                    }),
                    Some(owner),
                ),
                Some(30),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!scoped_send.ok);
    assert_eq!(scoped_send.code, Some(ErrorCode::ConfirmationRequired));
    assert_eq!(backend.exec_calls.load(Ordering::SeqCst), exec_before_scoped);

    // 8. Request fingerprints ignore `mode` so changing mode cannot bypass operation_id deduplication.
    let m1 = ActBatchRequest {
        operation_id: "fp-mode".into(),
        steps: vec![],
        scope: None,
        post_observe: PostObserveMode::None,
        caller_label: None,
        mode: Some(SessionMode::Normal),
    };
    let m2 = ActBatchRequest {
        mode: Some(SessionMode::Turbo),
        ..m1.clone()
    };
    assert_eq!(m1.request_fingerprint(), m2.request_fingerprint());

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn act_batch_prevalidates_window_focused_before_execution_to_avoid_outcome_unknown() {
    struct WfBackend {
        exec_calls: AtomicU64,
    }
    impl WfBackend {
        fn new() -> Self {
            Self {
                exec_calls: AtomicU64::new(0),
            }
        }
    }
    impl DesktopBackend for WfBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn execute_type_text(
            &self,
            _: &ElementRef,
            _: &str,
            _: Option<&BeforeCondition>,
            _: Option<&ExpectCondition>,
            _: u64,
            _: &DisconnectSignal,
        ) -> TypeTextExecutionOutcome {
            panic!("unused in window_focused precheck test")
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
        fn capabilities(&self) -> Vec<String> {
            aerodesk_protocol::PHASE1B_FULL_CAPABILITIES
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        }
        fn observe(&self, _req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            ObserveResult {
                ok: true,
                snapshot_id: Some("s_wf".into()),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: "w1b58-2c04-1a08-1dc8f901-c018-h3e8-1dc8f902".into(),
                    hwnd: 0x2c04,
                    pid: 0x1b58,
                    app: "catlink.exe".into(),
                    title: "猫猫连线".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 960, 640],
                }),
                page_url: None,
                elements: vec![UiElementSummary {
                    element_ref: ElementRef::parse("@s_wf:e1").unwrap(),
                    role: "Button".into(),
                    name: "打开".into(),
                    value_preview: None,
                    editable: false,
                    focused: false,
                    enabled: Some(true),
                    selected: None,
                    checked: None,
                    expanded: None,
                    aria_role: None,
                    invokable: Some(true),
                    bounds: [800, 560, 900, 600],
                }],
                image: None,
                copied_to_clipboard: false,
                skill_hints: Vec::new(),
                truncated: false,
                code: None,
                message: None,
                next: None,
                owner: None,
            }
        }
        fn execute_step(
            &self,
            _step: &ResolvedActStep,
            _control_epoch: u64,
            _disconnect: &DisconnectSignal,
        ) -> StepExecutionOutcome {
            self.exec_calls.fetch_add(1, Ordering::SeqCst);
            StepExecutionOutcome::Confirmed {
                evidence: Evidence {
                    check: Some("clicked".into()),
                    matched: Some(true),
                    verified_prefix_chars: None,
                    note: None,
                },
            }
        }
        fn check_hard_forbidden(&self, _target: &OperationTarget) -> Option<String> {
            None
        }
    }

    let backend = Arc::new(WfBackend::new());
    let ledger_path = test_ledger("window_focused_precheck");
    let owner = CallerCard::new("antigravity", "c-wf", Some("Antigravity".into()), true);

    // Pre-seed a legacy historical `outcome_unknown` ledger entry carrying an old Chinese title
    // in expect.window_focused to verify receipt lookup takes precedence over new validation.
    let legacy_req = ActBatchRequest {
        operation_id: "op-legacy-unknown".into(),
        steps: vec![ActStep::Click {
            target: OperationTarget::Element {
                element_ref: ElementRef::parse("@s_wf:e1").unwrap(),
            },
            button: aerodesk_protocol::MouseButton::Left,
            count: 1,
            prefer_control: false,
            before: None,
            expect: Some(aerodesk_protocol::ExpectCondition {
                window_focused: Some("猫猫连线".into()),
                ..Default::default()
            }),
        }],
        scope: None,
        post_observe: PostObserveMode::None,
        caller_label: None,
        mode: None,
    };
    {
        let mut seeded = OperationLedger::load_or_new(&ledger_path);
        let fp = legacy_req.request_fingerprint();
        assert!(matches!(
            seeded.begin_operation(&owner, &legacy_req.operation_id, &fp, Some("@s_wf:e1".into())),
            Ok(BeginOperationOutcome::ProceedNew)
        ));
        seeded
            .record_outcome(
                &owner,
                &ActBatchResult {
                    ok: false,
                    operation_id: legacy_req.operation_id.clone(),
                    phase: ActionPhase::Unknown,
                    effect: ActionEffect::Unverified,
                    completed: 0,
                    stopped_at: Some(1),
                    code: Some(ErrorCode::OutcomeUnknown),
                    evidence: None,
                    next: Some(NextHint::CheckOperationDiff),
                    message: Some("历史未知操作必须保留原回执".into()),
                    owner: None,
                    execution_attempts: Some(1),
                    confirmation: None,
                    post_observe: None,
                },
            )
            .unwrap();
    }

    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let disc = DisconnectSignal::new();

    // 0. Historical ledger receipt MUST be returned verbatim even though the legacy payload fails new static checks.
    let r_legacy: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    99,
                    "desktop_act_batch",
                    serde_json::to_value(&legacy_req).unwrap(),
                    Some(owner.clone()),
                ),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!r_legacy.ok);
    assert_eq!(r_legacy.phase, ActionPhase::Unknown);
    assert_eq!(r_legacy.code, Some(ErrorCode::OutcomeUnknown));
    assert_eq!(backend.exec_calls.load(Ordering::SeqCst), 0);

    // Observe to enter active epoch and register known hosted window_id.
    let obs: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    1,
                    "desktop_observe",
                    json!({"view": "tree", "mode": "normal"}),
                    Some(owner.clone()),
                ),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(obs.ok);
    let snap = obs.snapshot_id.as_deref().unwrap();
    let known_win = obs.window.as_ref().unwrap().window_id.clone();

    let run_steps = |req_id: u64, op_id: &str, steps: Value| -> ActBatchResult {
        serde_json::from_value(
            dispatcher
                .handle_request_on_connection(
                    make_req(
                        req_id,
                        "desktop_act_batch",
                        json!({
                            "operation_id": op_id,
                            "steps": steps
                        }),
                        Some(owner.clone()),
                    ),
                    Some(10),
                    &disc,
                )
                .result
                .unwrap(),
        )
        .unwrap()
    };

    let make_click = |before: Option<&str>, expect: Option<&str>| -> Value {
        let mut step = json!({
            "action": "click",
            "target": {"ref": format!("@{snap}:e1")}
        });
        if let Some(b) = before {
            step["before"] = json!({"window_focused": b});
        }
        if let Some(e) = expect {
            step["expect"] = json!({"window_focused": e});
        }
        step
    };

    let exec_before = backend.exec_calls.load(Ordering::SeqCst);

    // 1. Chinese window title in expect.window_focused -> InvalidParams BEFORE click (0 writes, no outcome_unknown, never echoes raw title).
    let r_cn = run_steps(2, "op-wf-cn", json!([make_click(None, Some("猫猫连线"))]));
    assert!(!r_cn.ok);
    assert_eq!(r_cn.phase, ActionPhase::Failed);
    assert_eq!(r_cn.effect, ActionEffect::None);
    assert_eq!(r_cn.code, Some(ErrorCode::InvalidParams));
    assert_eq!(r_cn.next, Some(NextHint::FixRequest));
    assert_eq!(r_cn.execution_attempts, Some(0));
    assert!(
        !r_cn.message.as_deref().unwrap_or("").contains("猫猫连线"),
        "error message must not echo raw mistyped window title"
    );
    assert_eq!(backend.exec_calls.load(Ordering::SeqCst), exec_before);

    // 2. ASCII app name ("CatLink") not in known_window_ids -> InvalidParams BEFORE click (no raw echo).
    let r_ascii = run_steps(3, "op-wf-ascii", json!([make_click(None, Some("CatLink"))]));
    assert!(!r_ascii.ok);
    assert_eq!(r_ascii.code, Some(ErrorCode::InvalidParams));
    assert_eq!(r_ascii.next, Some(NextHint::FixRequest));
    assert!(
        !r_ascii.message.as_deref().unwrap_or("").contains("CatLink"),
        "error message must not echo raw mistyped app name"
    );
    assert_eq!(backend.exec_calls.load(Ordering::SeqCst), exec_before);

    // 3. Tray pseudo-id in before.window_focused -> InvalidParams BEFORE click.
    let r_tray = run_steps(4, "op-wf-tray", json!([make_click(Some("tray:catlink"), None)]));
    assert!(!r_tray.ok);
    assert_eq!(r_tray.code, Some(ErrorCode::InvalidParams));
    assert_eq!(r_tray.next, Some(NextHint::FixRequest));
    assert_eq!(backend.exec_calls.load(Ordering::SeqCst), exec_before);

    // 4. Blank / padded window_focused -> InvalidParams BEFORE click.
    let r_blank = run_steps(5, "op-wf-blank", json!([make_click(None, Some("  "))]));
    assert!(!r_blank.ok);
    assert_eq!(r_blank.code, Some(ErrorCode::InvalidParams));
    assert_eq!(r_blank.next, Some(NextHint::FixRequest));
    assert_eq!(backend.exec_calls.load(Ordering::SeqCst), exec_before);

    // 5. Stale real 5-part & hosted UWP window_id shapes not in current epoch -> StaleRef/Reobserve BEFORE click.
    let r_stale5 = run_steps(
        6,
        "op-wf-stale5",
        json!([make_click(None, Some("w1a-2b-3c-4d-5e"))]),
    );
    assert!(!r_stale5.ok);
    assert_eq!(r_stale5.code, Some(ErrorCode::StaleRef));
    assert_eq!(r_stale5.next, Some(NextHint::Reobserve));
    let r_stale_uwp = run_steps(
        61,
        "op-wf-stale-uwp",
        json!([make_click(None, Some("w1a-2b-3c-4d-5e-h6f-70"))]),
    );
    assert!(!r_stale_uwp.ok);
    assert_eq!(r_stale_uwp.code, Some(ErrorCode::StaleRef));
    assert_eq!(r_stale_uwp.next, Some(NextHint::Reobserve));
    assert_eq!(backend.exec_calls.load(Ordering::SeqCst), exec_before);

    // 6. Multi-step batch where step 2 has invalid expect.window_focused -> step 1 is NOT executed either.
    let r_multi = run_steps(
        7,
        "op-wf-multi",
        json!([
            make_click(Some(&known_win), Some(&known_win)),
            make_click(None, Some("Google Chrome"))
        ]),
    );
    assert!(!r_multi.ok);
    assert_eq!(r_multi.code, Some(ErrorCode::InvalidParams));
    assert_eq!(r_multi.stopped_at, Some(2));
    assert_eq!(backend.exec_calls.load(Ordering::SeqCst), exec_before);

    // 7. Real known hosted window_id in before/expect.window_focused -> passes precheck and executes cleanly.
    let r_ok = run_steps(
        8,
        "op-wf-ok",
        json!([make_click(Some(&known_win), Some(&known_win))]),
    );
    assert!(r_ok.ok, "known window_id must pass precheck: {r_ok:?}");
    assert_eq!(backend.exec_calls.load(Ordering::SeqCst), exec_before + 1);

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn launch_app_submitted_unverified_keeps_session_active_checks_scope_and_never_replays_old_window() {
    struct UnfocusedLaunchBackend {
        launch_calls: AtomicU64,
        observe_calls: AtomicU64,
        win_app: Mutex<String>,
    }
    impl UnfocusedLaunchBackend {
        fn new(app: &str) -> Self {
            Self {
                launch_calls: AtomicU64::new(0),
                observe_calls: AtomicU64::new(0),
                win_app: Mutex::new(app.to_string()),
            }
        }
    }
    impl DesktopBackend for UnfocusedLaunchBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn capabilities(&self) -> Vec<String> {
            aerodesk_protocol::PHASE1B_FULL_CAPABILITIES
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        }
        fn observe(&self, _req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            self.observe_calls.fetch_add(1, Ordering::SeqCst);
            ObserveResult {
                ok: true,
                snapshot_id: Some("s_old".into()),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: "w11-22-33-44-55".into(),
                    hwnd: 0x22,
                    pid: 0x11,
                    app: "notepad.exe".into(),
                    title: "Old".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 800, 600],
                }),
                page_url: None,
                elements: Vec::new(),
                image: Some(aerodesk_protocol::ImagePayload {
                    image_id: "img_old".into(),
                    mime_type: "image/png".into(),
                    width: 800,
                    height: 600,
                    virtual_origin: [0, 0],
                    scale: [1.0, 1.0],
                    data_base64: String::new(),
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
        fn launch_app(
            &self,
            _req: &LaunchAppRequest,
            control_epoch: u64,
            _disconnect: &DisconnectSignal,
        ) -> LaunchAppResult {
            self.launch_calls.fetch_add(1, Ordering::SeqCst);
            let app = self.win_app.lock().unwrap().clone();
            LaunchAppResult {
                ok: false,
                phase: ActionPhase::Submitted,
                effect: ActionEffect::Unverified,
                window: Some(WindowSummary {
                    window_id: "w66-77-88-99-aa".into(),
                    hwnd: 0x77,
                    pid: 0x66,
                    app,
                    title: "Chrome".into(),
                    focused: false,
                    non_activating: false,
                    bounds: [0, 0, 1280, 720],
                }),
                reused: false,
                skill_hints: Vec::new(),
                control_epoch: Some(control_epoch),
                code: None,
                message: Some("窗口已核实出现，但未能验证其切到前台（不重复启动）".into()),
                next: Some(NextHint::InspectTarget),
                owner: None,
                post_observe: None,
            }
        }
        fn execute_type_text(
            &self,
            _: &ElementRef,
            _: &str,
            _: Option<&BeforeCondition>,
            _: Option<&ExpectCondition>,
            _: u64,
            _: &DisconnectSignal,
        ) -> TypeTextExecutionOutcome {
            panic!("unused")
        }
        fn execute_step(
            &self,
            _step: &ResolvedActStep,
            _control_epoch: u64,
            _disconnect: &DisconnectSignal,
        ) -> StepExecutionOutcome {
            StepExecutionOutcome::Confirmed {
                evidence: Evidence {
                    check: Some("focused".into()),
                    matched: Some(true),
                    verified_prefix_chars: None,
                    note: None,
                },
            }
        }
        fn check_hard_forbidden(&self, _target: &OperationTarget) -> Option<String> {
            None
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
    }

    let backend = Arc::new(UnfocusedLaunchBackend::new("chrome.exe"));
    let ledger_path = test_ledger("launch_submitted_unfocused");
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let caller = CallerCard::new("antigravity", "conv-lu", Some("AGY".into()), true);
    let disc = DisconnectSignal::new();

    // Prime an old snapshot + image so we can prove unfocused launch invalidates prior image cache
    let _ = dispatcher.handle_request_on_connection(
        make_req(1, "desktop_observe", json!({"view": "image"}), Some(caller.clone())),
        Some(10),
        &disc,
    );
    assert_eq!(backend.observe_calls.load(Ordering::SeqCst), 1);

    // Launch returns Submitted/Unverified (window appeared, focus unverified) even when post_observe=both was asked
    let launch_res: LaunchAppResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    2,
                    "desktop_launch_app",
                    json!({"operation_id": "op-chrome-unfocused", "app": "chrome.exe", "post_observe": "both"}),
                    Some(caller.clone()),
                ),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!launch_res.ok);
    assert_eq!(launch_res.phase, ActionPhase::Submitted);
    assert_eq!(launch_res.effect, ActionEffect::Unverified);
    assert_eq!(launch_res.code, None);
    assert_eq!(
        launch_res.window.as_ref().map(|w| w.window_id.as_str()),
        Some("w66-77-88-99-aa")
    );
    assert!(launch_res.post_observe.is_none(), "must NEVER post_observe an unfocused window");
    assert_eq!(backend.observe_calls.load(Ordering::SeqCst), 1);

    // Ledger must record window_visible_unfocused / matched=false (NOT window_ready/true) and session stays active!
    let st: StatusResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    3,
                    "desktop_status",
                    json!({"operation_id": "op-chrome-unfocused"}),
                    Some(caller.clone()),
                ),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st.owner.as_ref().map(|o| o.state.as_str()), Some("active"));
    let op = st.operation.unwrap();
    assert_eq!(op.phase, ActionPhase::Submitted);
    assert_eq!(op.effect, ActionEffect::Unverified);
    assert_eq!(
        op.evidence.as_ref().and_then(|e| e.check.as_deref()),
        Some("window_visible_unfocused")
    );
    assert_eq!(op.evidence.as_ref().and_then(|e| e.matched), Some(false));

    // Old image from before launch must be evicted, while newly registered window_id can be focused immediately!
    let stale_click: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    4,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-stale-img",
                        "steps": [{"action": "click", "target": {"image_id": "img_old", "x": 10, "y": 10}}]
                    }),
                    Some(caller.clone()),
                ),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(stale_click.code, Some(ErrorCode::StaleRef));

    let focus_ok: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    5,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-focus-new",
                        "steps": [{"action": "focus", "window_id": "w66-77-88-99-aa"}]
                    }),
                    Some(caller.clone()),
                ),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(focus_ok.ok, "registered unfocused window_id must be focusable without soft-pause");

    // Replaying the same launch operation_id must NEVER relaunch and must NEVER resurrect old window handle!
    let replay: LaunchAppResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    6,
                    "desktop_launch_app",
                    json!({"operation_id": "op-chrome-unfocused", "app": "chrome.exe", "post_observe": "both"}),
                    Some(caller.clone()),
                ),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(backend.launch_calls.load(Ordering::SeqCst), 1);
    assert_eq!(replay.phase, ActionPhase::Submitted);
    assert!(replay.window.is_none(), "ledger replay must NEVER resurrect old window handles");

    // Out-of-scope window returned on Submitted/Unverified must be stripped and NOT registered!
    *backend.win_app.lock().unwrap() = "other.exe".into();
    let scoped_launch: LaunchAppResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    7,
                    "desktop_launch_app",
                    json!({
                        "operation_id": "op-chrome-scoped",
                        "app": "chrome.exe",
                        "scope": {"mode": "restricted", "allow_write": true, "allowed_apps": ["chrome.exe"]}
                    }),
                    Some(caller),
                ),
                Some(10),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(scoped_launch.window.is_none(), "out-of-scope window must be stripped");
    assert_eq!(scoped_launch.code, Some(ErrorCode::ScopeDenied));
    assert_eq!(scoped_launch.next, Some(NextHint::FixRequest));
    assert!(
        !scoped_launch.message.as_deref().unwrap_or("").contains("focus"),
        "scope-stripped launch must not tell caller to focus: {:?}",
        scoped_launch.message
    );

    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn launch_app_true_unknown_soft_pauses_with_explicit_owner_and_non_takeover_guidance() {
    struct UnknownLaunchBackend {
        allow_rebind: bool,
    }
    impl DesktopBackend for UnknownLaunchBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn capabilities(&self) -> Vec<String> {
            aerodesk_protocol::PHASE1B_FULL_CAPABILITIES
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        }
        fn rebind_epoch(&self, _from_epoch: u64, _to_epoch: u64) -> bool {
            self.allow_rebind
        }
        fn observe(&self, _req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            ObserveResult {
                ok: true,
                snapshot_id: Some("s1".into()),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: "w1-2-3-4-5".into(),
                    hwnd: 1,
                    pid: 2,
                    app: "notepad.exe".into(),
                    title: "Notepad".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 800, 600],
                }),
                page_url: None,
                elements: Vec::new(),
                image: None,
                copied_to_clipboard: false,
                skill_hints: Vec::new(),
                truncated: false,
                code: None,
                message: None,
                next: None,
                owner: None,
            }
        }
        fn launch_app(
            &self,
            _req: &LaunchAppRequest,
            control_epoch: u64,
            _disconnect: &DisconnectSignal,
        ) -> LaunchAppResult {
            LaunchAppResult {
                ok: false,
                phase: ActionPhase::Unknown,
                effect: ActionEffect::Partial,
                window: None,
                reused: false,
                skill_hints: Vec::new(),
                control_epoch: Some(control_epoch),
                code: Some(ErrorCode::OutcomeUnknown),
                message: Some("进程已启动，但等待超时，没有核实到可用窗口".into()),
                next: Some(NextHint::InspectTarget),
                owner: None,
                post_observe: None,
            }
        }
        fn execute_type_text(
            &self,
            _: &ElementRef,
            _: &str,
            _: Option<&BeforeCondition>,
            _: Option<&ExpectCondition>,
            _: u64,
            _: &DisconnectSignal,
        ) -> TypeTextExecutionOutcome {
            panic!("unused")
        }
        fn check_hard_forbidden(&self, _: &OperationTarget) -> Option<String> {
            None
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
    }

    // Fixture A: backend supports in-place rebind_epoch -> same live connection resumes cleanly!
    let ledger_path = test_ledger("launch_true_unknown_soft_pause_ok");
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path),
        Arc::new(UnknownLaunchBackend { allow_rebind: true }),
    );
    let caller = CallerCard::new("antigravity", "conv-lunk", Some("AGY".into()), true);
    let disc = DisconnectSignal::new();

    let _ = dispatcher.handle_request_on_connection(
        make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
        Some(21),
        &disc,
    );
    let unk: LaunchAppResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(
                    2,
                    "desktop_launch_app",
                    json!({"operation_id": "op-launch-unk", "app": "chrome.exe"}),
                    Some(caller.clone()),
                ),
                Some(21),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unk.phase, ActionPhase::Unknown);
    assert_eq!(unk.code, Some(ErrorCode::OutcomeUnknown));
    assert_eq!(
        unk.owner.as_ref().map(|o| (o.state.as_str(), o.pause_reason.as_deref())),
        Some(("paused", Some("unknown_in_flight")))
    );
    assert!(
        unk.message.as_deref().unwrap_or("").contains("can_resume=true")
            && unk.message.as_deref().unwrap_or("").contains("严禁重复执行"),
        "launch unknown must provide conditional non-replay guidance: {:?}",
        unk.message
    );

    let win_res: WindowsResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(3, "desktop_windows", json!({"query": "Chrome"}), Some(caller.clone())),
                Some(21),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!win_res.ok);
    assert_eq!(win_res.code, Some(ErrorCode::SessionPaused));
    assert_eq!(
        win_res.owner.as_ref().and_then(|o| o.pause_reason.as_deref()),
        Some("unknown_in_flight")
    );

    let resumed: ControlResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                IpcRequest {
                    id: 4,
                    method: "desktop_control".into(),
                    params: json!({"action": "resume"}),
                    caller: Some(caller.clone()),
                    channel: IpcChannelKind::Business,
                },
                Some(21),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(resumed.ok);
    assert_eq!(resumed.state, "active");
    let _ = std::fs::remove_file(&ledger_path);

    // Fixture B: backend rejects rebind_epoch (fail-closed) -> resume MUST stay denied (never weaken protection)!
    let ledger_path_fail = test_ledger("launch_true_unknown_soft_pause_fail");
    let dispatcher_fail = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&ledger_path_fail),
        Arc::new(UnknownLaunchBackend { allow_rebind: false }),
    );
    let _ = dispatcher_fail.handle_request_on_connection(
        make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
        Some(22),
        &disc,
    );
    let unk_fail: LaunchAppResult = serde_json::from_value(
        dispatcher_fail
            .handle_request_on_connection(
                make_req(
                    2,
                    "desktop_launch_app",
                    json!({"operation_id": "op-launch-unk-fail", "app": "chrome.exe"}),
                    Some(caller.clone()),
                ),
                Some(22),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unk_fail.phase, ActionPhase::Unknown);
    assert_eq!(
        unk_fail.owner.as_ref().map(|o| (o.state.as_str(), o.pause_reason.as_deref())),
        Some(("paused", Some("unknown_in_flight")))
    );

    let st_fail: StatusResult = serde_json::from_value(
        dispatcher_fail
            .handle_request_on_connection(
                make_req(3, "desktop_status", json!({}), Some(caller.clone())),
                Some(22),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(st_fail.can_resume, Some(false));

    let win_fail: WindowsResult = serde_json::from_value(
        dispatcher_fail
            .handle_request_on_connection(
                make_req(4, "desktop_windows", json!({"query": "Chrome"}), Some(caller.clone())),
                Some(22),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(win_fail.code, Some(ErrorCode::SessionPaused));
    assert_eq!(win_fail.next, Some(NextHint::HandoffToUser));

    let resume_denied: ControlResult = serde_json::from_value(
        dispatcher_fail
            .handle_request_on_connection(
                IpcRequest {
                    id: 5,
                    method: "desktop_control".into(),
                    params: json!({"action": "resume"}),
                    caller: Some(caller),
                    channel: IpcChannelKind::Business,
                },
                Some(22),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!resume_denied.ok, "failed soft-rebind MUST keep resume blocked");
    assert_eq!(resume_denied.code, Some(ErrorCode::SessionPaused));
    assert_eq!(resume_denied.next, Some(NextHint::HandoffToUser));

    let _ = std::fs::remove_file(&ledger_path_fail);
}

#[test]
fn remote_hold_status_and_non_takeover_errors_preserve_clean_error_codes() {
    struct ErrorSplitBackend {
        obs_code: Mutex<Option<ErrorCode>>,
        next_step: Mutex<Option<StepExecutionOutcome>>,
    }
    impl ErrorSplitBackend {
        fn new() -> Self {
            Self {
                obs_code: Mutex::new(None),
                next_step: Mutex::new(None),
            }
        }
    }
    impl DesktopBackend for ErrorSplitBackend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn capabilities(&self) -> Vec<String> {
            aerodesk_protocol::PHASE1B_FULL_CAPABILITIES
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        }
        fn observe(&self, _req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            if let Some(code) = self.obs_code.lock().unwrap().take() {
                return ObserveResult {
                    ok: false,
                    snapshot_id: None,
                    control_epoch: Some(control_epoch),
                    window: None,
                    page_url: None,
                    elements: Vec::new(),
                    image: None,
                    copied_to_clipboard: false,
                    skill_hints: Vec::new(),
                    truncated: false,
                    code: Some(code),
                    message: Some("mock error".into()),
                    next: Some(NextHint::Reobserve),
                    owner: None,
                };
            }
            ObserveResult {
                ok: true,
                snapshot_id: Some("s_err".into()),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: "w1-2-3-4-5".into(),
                    hwnd: 1,
                    pid: 2,
                    app: "notepad.exe".into(),
                    title: "Note".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 800, 600],
                }),
                page_url: None,
                elements: vec![UiElementSummary {
                    element_ref: ElementRef::parse("@s_err:e1").unwrap(),
                    role: "Edit".into(),
                    name: "输入".into(),
                    value_preview: Some("old".into()),
                    editable: true,
                    focused: true,
                    enabled: Some(true),
                    selected: None,
                    checked: None,
                    expanded: None,
                    aria_role: None,
                    invokable: None,
                    bounds: [0, 0, 400, 40],
                }],
                image: None,
                copied_to_clipboard: false,
                skill_hints: Vec::new(),
                truncated: false,
                code: None,
                message: None,
                next: None,
                owner: None,
            }
        }
        fn execute_type_text(
            &self,
            _: &ElementRef,
            _: &str,
            _: Option<&BeforeCondition>,
            _: Option<&ExpectCondition>,
            _: u64,
            _: &DisconnectSignal,
        ) -> TypeTextExecutionOutcome {
            panic!("unused")
        }
        fn execute_step(
            &self,
            _step: &ResolvedActStep,
            _control_epoch: u64,
            _disconnect: &DisconnectSignal,
        ) -> StepExecutionOutcome {
            self.next_step
                .lock()
                .unwrap()
                .take()
                .unwrap_or(StepExecutionOutcome::Confirmed {
                    evidence: Evidence {
                        check: Some("ok".into()),
                        matched: Some(true),
                        verified_prefix_chars: None,
                        note: None,
                    },
                })
        }
        fn check_hard_forbidden(&self, _: &OperationTarget) -> Option<String> {
            None
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
    }

    let backend = Arc::new(ErrorSplitBackend::new());
    let mutex = Arc::new(LocalTestMutexProvider::new());
    let ledger_path = test_ledger("v46_error_split");
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        mutex.clone(),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let caller = CallerCard::new("antigravity", "conv-split", Some("AGY".into()), true);
    let disc = DisconnectSignal::new();

    // 1. UserDeclined & ApprovalUnavailable from Idle cleanly roll back to Idle (NEVER UserTakeover)
    *backend.obs_code.lock().unwrap() = Some(ErrorCode::UserDeclined);
    let r_dec: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())), &disc)
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(r_dec.code, Some(ErrorCode::UserDeclined));
    assert!(!mutex.is_held());

    *backend.obs_code.lock().unwrap() = Some(ErrorCode::ApprovalUnavailable);
    let r_unavail: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request(make_req(2, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())), &disc)
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(r_unavail.code, Some(ErrorCode::ApprovalUnavailable));
    assert!(!mutex.is_held());

    // 2. StepExecutionOutcome::InvalidParams & Busy map cleanly (NOT InternalError!)
    let _ = dispatcher.handle_request(
        make_req(3, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
        &disc,
    );
    *backend.next_step.lock().unwrap() = Some(StepExecutionOutcome::InvalidParams {
        reason: "已有文字，请指定输入后的预期全文".into(),
    });
    let r_inv: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    4,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-inv",
                        "steps": [{"action": "type_text", "target": {"ref": "@s_err:e1"}, "text": "a"}]
                    }),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(r_inv.code, Some(ErrorCode::InvalidParams));
    assert_eq!(r_inv.next, Some(NextHint::FixRequest));

    *backend.next_step.lock().unwrap() = Some(StepExecutionOutcome::Busy {
        reason: "手动输入中，未执行动作，请重新观察目标".into(),
    });
    let r_busy: ActBatchResult = serde_json::from_value(
        dispatcher
            .handle_request(
                make_req(
                    5,
                    "desktop_act_batch",
                    json!({
                        "operation_id": "op-busy",
                        "steps": [{"action": "type_text", "target": {"ref": "@s_err:e1"}, "text": "b"}]
                    }),
                    Some(caller.clone()),
                ),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(r_busy.code, Some(ErrorCode::Busy));
    assert_eq!(r_busy.next, Some(NextHint::Reobserve));

    // 3. remote_hold status reports remote_hold without fabricating owner
    let _ = dispatcher.handle_request(
        IpcRequest {
            id: 6,
            method: "desktop_control".into(),
            params: json!({"action": "remote_hold", "reason": "远控会话正在接管桌面"}),
            caller: None,
            channel: IpcChannelKind::Control,
        },
        &disc,
    );
    let st_remote: StatusResult = serde_json::from_value(
        dispatcher
            .handle_request(make_req(7, "desktop_status", json!({}), Some(caller)), &disc)
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(st_remote.ok);
    assert!(st_remote.owner.is_none(), "remote_hold must NEVER fabricate an AI owner");
    assert_eq!(st_remote.pause_reason.as_deref(), Some("remote_hold"));
    assert_eq!(st_remote.can_resume, Some(false));
    assert!(st_remote.message.as_deref().unwrap_or("").contains("远控"));
    assert!(
        st_remote.message.as_deref().unwrap_or("").contains(aerodesk_protocol::INTERRUPT_INTERACTION_GUIDANCE),
        "remote_hold status must carry unified interrupt guidance: {:?}",
        st_remote.message
    );

    // 4. Non-Idle (pause -> standard resume) hitting UserDeclined MUST release mutex cleanly (no ghost lock!)
    let _ = dispatcher.handle_request(
        IpcRequest {
            id: 8,
            method: "desktop_control".into(),
            params: json!({"action": "remote_release"}),
            caller: None,
            channel: IpcChannelKind::Control,
        },
        &disc,
    );
    let caller2 = CallerCard::new("antigravity", "conv-ghost", Some("AGY".into()), true);
    let _ = dispatcher.handle_request_on_connection(
        make_req(9, "desktop_observe", json!({"view": "tree"}), Some(caller2.clone())),
        Some(51),
        &disc,
    );
    assert!(mutex.is_held());
    let _ = dispatcher.handle_request_on_connection(
        IpcRequest {
            id: 10,
            method: "desktop_control".into(),
            params: json!({"action": "pause"}),
            caller: Some(caller2.clone()),
            channel: IpcChannelKind::Control,
        },
        None,
        &disc,
    );
    // Clear regrant latch by resuming cleanly in a fresh dispatcher so pause -> standard_resume -> UserDeclined runs
    let backend2 = Arc::new(ErrorSplitBackend::new());
    let mutex2 = Arc::new(LocalTestMutexProvider::new());
    let ledger_path2 = test_ledger("v46_non_idle_decline");
    let dispatcher2 = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        mutex2.clone(),
        OperationLedger::load_or_new(&ledger_path2),
        backend2.clone(),
    );
    let _ = dispatcher2.handle_request_on_connection(
        make_req(1, "desktop_observe", json!({"view": "tree"}), Some(caller2.clone())),
        Some(61),
        &disc,
    );
    let _ = dispatcher2.handle_request_on_connection(
        IpcRequest {
            id: 2,
            method: "desktop_control".into(),
            params: json!({"action": "pause"}),
            caller: Some(caller2.clone()),
            channel: IpcChannelKind::Control,
        },
        None,
        &disc,
    );
    let res_std: ControlResult = serde_json::from_value(
        dispatcher2
            .handle_request_on_connection(
                IpcRequest {
                    id: 3,
                    method: "desktop_control".into(),
                    params: json!({"action": "resume"}),
                    caller: Some(caller2.clone()),
                    channel: IpcChannelKind::Business,
                },
                Some(61),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(res_std.ok);
    assert!(mutex2.is_held());
    // Now acquired_from_idle == false, backend returns UserDeclined -> MUST release OS mutex!
    *backend2.obs_code.lock().unwrap() = Some(ErrorCode::UserDeclined);
    let dec_non_idle: ObserveResult = serde_json::from_value(
        dispatcher2
            .handle_request_on_connection(
                make_req(4, "desktop_observe", json!({"view": "tree"}), Some(caller2.clone())),
                Some(61),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(dec_non_idle.code, Some(ErrorCode::UserDeclined));
    assert!(!mutex2.is_held(), "non-idle UserDeclined must release global mutex cleanly");

    // 5. UserTakeover status also carries unified interrupt guidance without duplication
    let _ = dispatcher2.handle_request_on_connection(
        make_req(5, "desktop_observe", json!({"view": "tree"}), Some(caller2.clone())),
        Some(62),
        &disc,
    );
    dispatcher2.on_physical_user_takeover();
    let st_tk: StatusResult = serde_json::from_value(
        dispatcher2
            .handle_request_on_connection(make_req(6, "desktop_status", json!({}), Some(caller2)), Some(62), &disc)
            .result
            .unwrap(),
    )
    .unwrap();
    let tk_msg = st_tk.message.as_deref().unwrap_or("");
    assert!(tk_msg.contains("先让出桌面") && tk_msg.contains("主动回查"), "tk_msg={tk_msg}");
    assert_eq!(tk_msg.matches(aerodesk_protocol::INTERRUPT_INTERACTION_GUIDANCE).count(), 1);

    let _ = std::fs::remove_file(&ledger_path);
    let _ = std::fs::remove_file(&ledger_path2);
}

#[test]
fn v47_daemon_guidance_sink_monitor_fault_and_countdown_latch_isolation() {
    struct V47Backend {
        banner_require_approvals: Mutex<Vec<Option<bool>>>,
        next_observe_err: Mutex<Option<(ErrorCode, NextHint, String)>>,
        next_windows_err: Mutex<Option<(ErrorCode, NextHint, String)>>,
    }
    impl V47Backend {
        fn new() -> Self {
            Self {
                banner_require_approvals: Mutex::new(Vec::new()),
                next_observe_err: Mutex::new(None),
                next_windows_err: Mutex::new(None),
            }
        }
    }
    impl DesktopBackend for V47Backend {
        fn ocr_available(&self) -> bool {
            false
        }
        fn capabilities(&self) -> Vec<String> {
            aerodesk_protocol::PHASE1B_FULL_CAPABILITIES
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        }
        fn list_windows(&self, _req: &WindowsRequest, control_epoch: u64) -> WindowsResult {
            if let Some((code, next, msg)) = self.next_windows_err.lock().unwrap().take() {
                return WindowsResult {
                    ok: false,
                    windows: Vec::new(),
                    tray_items: Vec::new(),
                    windows_omitted: 0,
                    tray_total: 0,
                    tray_omitted: 0,
                    skill_hints: Vec::new(),
                    control_epoch: Some(control_epoch),
                    code: Some(code),
                    message: Some(msg),
                    next: Some(next),
                    owner: None,
                };
            }
            WindowsResult {
                ok: true,
                windows: Vec::new(),
                tray_items: Vec::new(),
                windows_omitted: 0,
                tray_total: 0,
                tray_omitted: 0,
                skill_hints: Vec::new(),
                control_epoch: Some(control_epoch),
                code: None,
                message: None,
                next: None,
                owner: None,
            }
        }
        fn observe(&self, _req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
            if let Some((code, next, msg)) = self.next_observe_err.lock().unwrap().take() {
                return ObserveResult {
                    ok: false,
                    snapshot_id: None,
                    control_epoch: Some(control_epoch),
                    window: None,
                    page_url: None,
                    elements: Vec::new(),
                    image: None,
                    copied_to_clipboard: false,
                    skill_hints: Vec::new(),
                    truncated: false,
                    code: Some(code),
                    message: Some(msg),
                    next: Some(next),
                    owner: None,
                };
            }
            ObserveResult {
                ok: true,
                snapshot_id: Some(format!("s_v47_{control_epoch}")),
                control_epoch: Some(control_epoch),
                window: Some(WindowSummary {
                    window_id: "w1-2-3-4-5".into(),
                    hwnd: 1,
                    pid: 2,
                    app: "chrome.exe".into(),
                    title: "Chrome".into(),
                    focused: true,
                    non_activating: false,
                    bounds: [0, 0, 1280, 800],
                }),
                page_url: None,
                elements: Vec::new(),
                image: None,
                copied_to_clipboard: false,
                skill_hints: Vec::new(),
                truncated: false,
                code: None,
                message: None,
                next: None,
                owner: None,
            }
        }
        fn execute_type_text(
            &self,
            _: &ElementRef,
            _: &str,
            _: Option<&BeforeCondition>,
            _: Option<&ExpectCondition>,
            _: u64,
            _: &DisconnectSignal,
        ) -> TypeTextExecutionOutcome {
            panic!("unused")
        }
        fn check_hard_forbidden(&self, _: &OperationTarget) -> Option<String> {
            None
        }
        fn emergency_stop_and_release_keys(&self, _: u64) {}
        fn set_glow_state(&self, _: GlowVisualState) {}
        fn update_visual_banner(&self, update: VisualBannerUpdate) {
            self.banner_require_approvals
                .lock()
                .unwrap()
                .push(update.require_approval);
        }
    }

    let backend = Arc::new(V47Backend::new());
    let mutex = Arc::new(LocalTestMutexProvider::new());
    let ledger_path = test_ledger("v47_guidance_and_countdown");
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        mutex.clone(),
        OperationLedger::load_or_new(&ledger_path),
        backend.clone(),
    );
    let caller = CallerCard::new("antigravity", "conv-v47-e2e", Some("AGY".into()), true);
    let disc = DisconnectSignal::new();

    // 1. Multiple Idle remote_hold -> remote_release cycles MUST NOT weld require_approval=Some(true)
    for id in [1u64, 3, 5] {
        let _ = dispatcher.handle_request(
            IpcRequest {
                id,
                method: "desktop_control".into(),
                params: json!({"action": "remote_hold", "reason": "空闲远控进入"}),
                caller: None,
                channel: IpcChannelKind::Control,
            },
            &disc,
        );
        let _ = dispatcher.handle_request(
            IpcRequest {
                id: id + 1,
                method: "desktop_control".into(),
                params: json!({"action": "remote_release"}),
                caller: None,
                channel: IpcChannelKind::Control,
            },
            &disc,
        );
    }
    let w_ok: WindowsResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(7, "desktop_windows", json!({"mode": "turbo"}), Some(caller.clone())),
                Some(101),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(w_ok.ok);
    assert_eq!(
        backend.banner_require_approvals.lock().unwrap().last().copied(),
        Some(None),
        "idle remote_hold must NOT disable 15s unmanned auto-countdown on next fresh session"
    );

    // 2. Internal monitor_fault severs active session WITHOUT welding require_explicit_regrant;
    //    and daemon enriches monitor_fault message + overrides HandoffToUser -> Reobserve!
    let active_ep = w_ok.control_epoch.unwrap();
    *backend.next_observe_err.lock().unwrap() = Some((
        ErrorCode::InternalError,
        NextHint::HandoffToUser,
        "monitor_fault:启动监视：键鼠监视异常退出".into(),
    ));
    let obs_mf: ObserveResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(8, "desktop_observe", json!({"view": "tree"}), Some(caller.clone())),
                Some(101),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(!obs_mf.ok);
    assert_eq!(obs_mf.code, Some(ErrorCode::InternalError));
    assert_eq!(obs_mf.next, Some(NextHint::Reobserve));
    let mf_msg = obs_mf.message.as_deref().unwrap_or("");
    assert!(
        mf_msg.contains("monitor_fault:启动监视：键鼠监视异常退出")
            && mf_msg.contains(aerodesk_protocol::MONITOR_FAULT_GUIDANCE),
        "daemon must sink MONITOR_FAULT_GUIDANCE into message: {mf_msg}"
    );
    assert!(dispatcher.on_monitor_fault_if_current(active_ep));
    assert!(!mutex.is_held());

    // Immediately starting a fresh session after monitor_fault MUST still allow 15s countdown (require_approval=None)
    let w_after_mf: WindowsResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(9, "desktop_windows", json!({"mode": "turbo"}), Some(caller.clone())),
                Some(102),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(w_after_mf.ok);
    assert_eq!(
        backend.banner_require_approvals.lock().unwrap().last().copied(),
        Some(None),
        "monitor_fault must NOT weld require_explicit_regrant onto subsequent fresh sessions"
    );

    // 3. Real human takeover STILL welds require_approval=Some(true) even after subsequent Idle remote_hold + release
    dispatcher.on_physical_user_takeover();
    let _ = dispatcher.handle_request(
        IpcRequest {
            id: 10,
            method: "desktop_control".into(),
            params: json!({"action": "release"}),
            caller: Some(caller.clone()),
            channel: IpcChannelKind::Control,
        },
        &disc,
    );
    let _ = dispatcher.handle_request(
        IpcRequest {
            id: 11,
            method: "desktop_control".into(),
            params: json!({"action": "remote_hold", "reason": "空闲远控"}),
            caller: None,
            channel: IpcChannelKind::Control,
        },
        &disc,
    );
    let _ = dispatcher.handle_request(
        IpcRequest {
            id: 12,
            method: "desktop_control".into(),
            params: json!({"action": "remote_release"}),
            caller: None,
            channel: IpcChannelKind::Control,
        },
        &disc,
    );
    // Also verify ApprovalUnavailable & UserDeclined sink daemon-side guidance verbatim (for legacy MCP bridges!)
    *backend.next_windows_err.lock().unwrap() = Some((
        ErrorCode::ApprovalUnavailable,
        NextHint::Reobserve,
        "等待屏幕提示或本人确认超时，未开始操作".into(),
    ));
    let w_unavail: WindowsResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(13, "desktop_windows", json!({"mode": "turbo"}), Some(caller.clone())),
                Some(103),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        backend.banner_require_approvals.lock().unwrap().last().copied(),
        Some(Some(true)),
        "real human takeover latch MUST persist across idle remote_hold"
    );
    assert_eq!(w_unavail.code, Some(ErrorCode::ApprovalUnavailable));
    assert!(
        w_unavail
            .message
            .as_deref()
            .unwrap_or("")
            .contains(aerodesk_protocol::APPROVAL_UNAVAILABLE_GUIDANCE),
        "daemon must sink APPROVAL_UNAVAILABLE_GUIDANCE into message: {:?}",
        w_unavail.message
    );

    *backend.next_windows_err.lock().unwrap() = Some((
        ErrorCode::UserDeclined,
        NextHint::HandoffToUser,
        "本人选择暂不开始".into(),
    ));
    let w_declined: WindowsResult = serde_json::from_value(
        dispatcher
            .handle_request_on_connection(
                make_req(14, "desktop_windows", json!({}), Some(caller)),
                Some(104),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(w_declined.code, Some(ErrorCode::UserDeclined));
    assert!(
        w_declined
            .message
            .as_deref()
            .unwrap_or("")
            .contains(aerodesk_protocol::USER_DECLINED_GUIDANCE),
        "daemon must sink USER_DECLINED_GUIDANCE into message: {:?}",
        w_declined.message
    );

    // 4. Race test: RemoteGuard already published active before poller acquires `inner`,
    //    then `on_monitor_fault_if_current(ep)` arrives first -> remote takeover MUST win
    //    and latch `require_explicit_regrant` instead of clearing the active session as Idle.
    let backend_race = Arc::new(V47Backend::new());
    let mutex_race = Arc::new(LocalTestMutexProvider::new());
    let ledger_race = test_ledger("v47_remote_race_monitor_fault");
    let dispatcher_race = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        mutex_race.clone(),
        OperationLedger::load_or_new(&ledger_race),
        backend_race.clone(),
    );
    let caller_race = CallerCard::new("antigravity", "conv-v47-race", Some("AGY".into()), true);
    let w_race: WindowsResult = serde_json::from_value(
        dispatcher_race
            .handle_request_on_connection(
                make_req(1, "desktop_windows", json!({"mode": "turbo"}), Some(caller_race.clone())),
                Some(201),
                &disc,
            )
            .result
            .unwrap(),
    )
    .unwrap();
    assert!(w_race.ok);
    let race_ep = w_race.control_epoch.unwrap();
    // Simulate RemoteGuard publishing active BEFORE its poller callback acquires `inner`
    let _ = dispatcher_race
        .remote_guard
        .set_explicit_hold(true, Some("远控抢先发布".into()));
    assert!(
        !dispatcher_race.on_monitor_fault_if_current(race_ep),
        "published RemoteGuard takeover must preempt on_monitor_fault_if_current"
    );
    assert!(!mutex_race.is_held());
    // Release remote hold and start next session -> MUST require explicit human regrant (Some(true))
    let _ = dispatcher_race.handle_request(
        IpcRequest {
            id: 2,
            method: "desktop_control".into(),
            params: json!({"action": "remote_release"}),
            caller: None,
            channel: IpcChannelKind::Control,
        },
        &disc,
    );
    let _ = dispatcher_race.handle_request_on_connection(
        make_req(3, "desktop_windows", json!({"mode": "turbo"}), Some(caller_race)),
        Some(202),
        &disc,
    );
    assert_eq!(
        backend_race.banner_require_approvals.lock().unwrap().last().copied(),
        Some(Some(true)),
        "active session preempted by published RemoteGuard before monitor_fault MUST weld explicit regrant"
    );

    let _ = std::fs::remove_file(&ledger_path);
    let _ = std::fs::remove_file(&ledger_race);
}
