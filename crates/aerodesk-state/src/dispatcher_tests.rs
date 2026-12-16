use super::*;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::thread;
use std::time::Duration;

use aerodesk_protocol::{
    ElementRef, TargetContext, TypeTextExecutionOutcome, UiElementSummary, WindowSummary,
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
            elements: vec![UiElementSummary {
                element_ref: ElementRef::parse("@s8:e2").unwrap(),
                role: "Document".into(),
                name: "文本编辑器".into(),
                value_preview: Some(String::new()),
                editable: true,
                focused: true,
                bounds: [110, 150, 780, 540],
            }],
            image: None,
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
        snapshot_id: None,
        control_epoch: None,
        window: None,
        elements: Vec::new(),
        image: None,
        truncated: false,
        code: Some(ErrorCode::HardForbidden),
        message: Some("foreground is hard forbidden".into()),
        next: Some(NextHint::HandoffToUser),
        owner: None,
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
                window: None,
                elements: Vec::new(),
                image: None,
                truncated: false,
                code: None,
                message: None,
                next: None,
                owner: None,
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
