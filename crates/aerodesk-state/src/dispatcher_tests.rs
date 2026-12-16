use super::*;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::thread;
use std::time::Duration;

use aerodesk_protocol::{
    DesktopSkill, ElementRef, SkillScopeTag, SkillStats, SkillStatus, TargetContext,
    TypeTextExecutionOutcome, UiElementSummary, WindowSummary,
};
use crate::session::LocalTestMutexProvider;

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
    assert_eq!(next_win.code, Some(ErrorCode::UserControl));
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
                    bounds: [0, 0, 400, 300],
                }],
                tray_items: Vec::new(),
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
