use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use aerodesk_protocol::{
    constants::PHASE1A_BASE_CAPABILITIES, ActBatchRequest, ActBatchResult, ActionEffect,
    ActionPhase, ActStep, CallerCard, ControlAction, ControlRequest, ControlResult,
    DesktopBackend, DisconnectSignal, ErrorCode, Evidence, GlowVisualState, HelloParams,
    HelloResult, IpcChannelKind, IpcRequest, IpcResponse, NextHint, ObserveRequest, ObserveResult,
    OperationTarget, StatusRequest, StatusResult, TypeTextExecutionOutcome, PROTOCOL_VERSION,
};
use serde_json::{json, Value};

use crate::ledger::{BeginOperationOutcome, OperationLedger};
use crate::policy::{MinimalPolicy, PolicyDecision};
use crate::session::{GlobalMutexProvider, SessionManager, SessionState};

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub session_id: u32,
    pub dynamic_glow_enabled: bool,
    pub glow_enabled: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            session_id: 0,
            dynamic_glow_enabled: false,
            glow_enabled: true,
        }
    }
}

struct DaemonInner {
    session: SessionManager,
    ledger: OperationLedger,
    /// Tracks active snapshot_id -> epoch so stale references after takeover/release are rejected.
    last_snapshot_epoch: Option<(String, u64)>,
}

/// Core daemon RPC dispatcher decoupling state/policy/ledger from OS IPC transport.
pub struct DaemonDispatcher {
    config: DaemonConfig,
    policy: MinimalPolicy,
    backend: Arc<dyn DesktopBackend>,
    /// Shared monotonic epoch atomic exposed lock-free to Win32 low-level input hooks.
    epoch_atomic: Arc<AtomicU64>,
    /// Lock-free pending takeover epoch (`0` = none; non-zero = exact epoch signaled by a hook).
    /// Merged into `SessionState::UserTakeover` before any state/epoch transition under `inner`.
    pending_takeover_epoch: Arc<AtomicU64>,
    inner: Mutex<DaemonInner>,
}

impl DaemonDispatcher {
    pub fn new(
        config: DaemonConfig,
        policy: MinimalPolicy,
        mutex_provider: Arc<dyn GlobalMutexProvider>,
        ledger: OperationLedger,
        backend: Arc<dyn DesktopBackend>,
    ) -> Self {
        let session = SessionManager::new(mutex_provider);
        let epoch_atomic = session.epoch_handle();
        Self {
            config,
            policy,
            backend,
            epoch_atomic,
            pending_takeover_epoch: Arc::new(AtomicU64::new(0)),
            inner: Mutex::new(DaemonInner {
                session,
                ledger,
                last_snapshot_epoch: None,
            }),
        }
    }

    fn active_glow_state(&self) -> GlowVisualState {
        if !self.config.glow_enabled {
            GlowVisualState::Hidden
        } else if self.config.dynamic_glow_enabled {
            GlowVisualState::ActiveFlowing
        } else {
            GlowVisualState::ActiveMonochrome
        }
    }

    pub fn capabilities(&self) -> Vec<String> {
        PHASE1A_BASE_CAPABILITIES
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    }

    /// Exposes the shared monotonic `control_epoch` atomic for lock-free checks on Win32 input/hook threads.
    pub fn epoch_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.epoch_atomic)
    }

    /// Exposes the lock-free pending takeover epoch handle (`0` = none) for non-blocking checks.
    pub fn pending_takeover_epoch_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.pending_takeover_epoch)
    }

    /// Strictly lock-free, allocation-free hook entry point: atomically marks `epoch` as pending user takeover
    /// ONLY if `epoch` is still the live current epoch. Never blocks on `inner`, never mutates a newer epoch,
    /// and never clobbers a newer pending takeover marker.
    pub fn signal_physical_takeover_if_current(&self, epoch: u64) -> bool {
        if epoch == 0 {
            return false;
        }
        loop {
            let live_epoch = self.epoch_atomic.load(Ordering::SeqCst);
            if live_epoch != epoch {
                return false;
            }
            let cur_pending = self.pending_takeover_epoch.load(Ordering::SeqCst);
            if cur_pending == epoch {
                return true;
            }
            if cur_pending > epoch {
                return false;
            }
            if self
                .pending_takeover_epoch
                .compare_exchange(cur_pending, epoch, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                // Post-check against concurrent locked epoch advance: if superseded, clean ONLY our own `epoch`.
                if self.epoch_atomic.load(Ordering::SeqCst) != epoch {
                    let _ = self.pending_takeover_epoch.compare_exchange(
                        epoch,
                        0,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    );
                    return false;
                }
                return true;
            }
        }
    }

    /// Acquires the daemon state lock and merges any matching pending physical takeover into `UserTakeover`,
    /// releasing keys and extinguishing glow. Does nothing and returns `false` when no pending takeover matches.
    pub fn flush_physical_takeover(&self) -> bool {
        let mut guard = self.inner.lock().expect("daemon state poisoned");
        self.sync_pending_takeover_locked(&mut guard)
    }

    /// Convenience lock-free fast path signaling the current live epoch (delegates to `signal_physical_takeover_if_current`).
    pub fn signal_physical_takeover_fast(&self) -> u64 {
        let current = self.epoch_atomic.load(Ordering::SeqCst);
        let _ = self.signal_physical_takeover_if_current(current);
        current
    }

    /// Synchronizes any pending lock-free takeover epoch into `inner` while holding the lock,
    /// BEFORE any state read or epoch bump. Never clobbers a newer pending epoch marker.
    fn sync_pending_takeover_locked(&self, guard: &mut DaemonInner) -> bool {
        let pending = self.pending_takeover_epoch.load(Ordering::SeqCst);
        if pending == 0 {
            return false;
        }
        let current = guard.session.current_epoch();
        if pending < current {
            let _ = self.pending_takeover_epoch.compare_exchange(
                pending,
                0,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
            return false;
        }
        if pending == current {
            guard.last_snapshot_epoch = None;
            let new_epoch = guard.session.mark_user_takeover();
            let _ = self.pending_takeover_epoch.compare_exchange(
                pending,
                0,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
            self.backend.emergency_stop_and_release_keys(new_epoch);
            self.backend.set_glow_state(GlowVisualState::Hidden);
            return true;
        }
        false
    }

    /// Invoked on a non-hook worker/cleanup thread (or direct test) to finalize physical user takeover,
    /// release pressed keys, clear stale snapshot, and extinguish edge glow immediately.
    pub fn on_physical_user_takeover(&self) -> u64 {
        let mut guard = self.inner.lock().expect("daemon state poisoned");
        if self.sync_pending_takeover_locked(&mut guard) {
            return guard.session.current_epoch();
        }
        guard.last_snapshot_epoch = None;
        let new_epoch = guard.session.mark_user_takeover();
        self.backend.emergency_stop_and_release_keys(new_epoch);
        self.backend.set_glow_state(GlowVisualState::Hidden);
        new_epoch
    }

    /// Explicit daemon shutdown / Ctrl-C cleanup entry point so the daemon always releases
    /// the global active mutex, stops active input guards, and extinguishes edge glow before exiting.
    pub fn force_shutdown_cleanup(&self) -> u64 {
        let mut guard = self.inner.lock().expect("daemon state poisoned");
        guard.last_snapshot_epoch = None;
        let new_epoch = guard.session.force_release_for_shutdown();
        self.pending_takeover_epoch.store(0, Ordering::SeqCst);
        self.backend.emergency_stop_and_release_keys(new_epoch);
        self.backend.set_glow_state(GlowVisualState::Hidden);
        new_epoch
    }

    /// Explicit user-approved resume after `UserTakeover` (e.g., from local control bar or Winter confirmation).
    pub fn approve_user_resume(&self, caller: &CallerCard) -> Result<u64, ErrorCode> {
        let mut guard = self.inner.lock().expect("daemon state poisoned");
        self.sync_pending_takeover_locked(&mut guard);
        guard.last_snapshot_epoch = None;
        guard
            .session
            .approve_user_resume(caller)
            .map_err(|e| e.code)
    }

    /// Invoked when a business client drops its connection unexpectedly.
    /// Strictly ignored for non-owners or late disconnects from superseded connections of the same caller.
    pub fn on_client_disconnected(
        &self,
        caller: &CallerCard,
        connection_id: Option<u64>,
        process_still_alive: bool,
    ) -> Option<u64> {
        let mut guard = self.inner.lock().expect("daemon state poisoned");
        self.sync_pending_takeover_locked(&mut guard);
        let affected_epoch =
            guard
                .session
                .on_owner_disconnected(caller, connection_id, process_still_alive)?;
        guard.last_snapshot_epoch = None;
        self.backend.emergency_stop_and_release_keys(affected_epoch);
        self.backend.set_glow_state(GlowVisualState::Hidden);
        Some(affected_epoch)
    }

    /// Handles a single JSONL IPC request synchronously without connection id binding.
    pub fn handle_request(
        &self,
        req: IpcRequest,
        disconnect: &DisconnectSignal,
    ) -> IpcResponse {
        self.handle_request_on_connection(req, None, disconnect)
    }

    /// Handles a single JSONL IPC request bound to an optional connection id so late disconnects from older
    /// connections never interrupt a newer active connection of the same caller.
    pub fn handle_request_on_connection(
        &self,
        req: IpcRequest,
        connection_id: Option<u64>,
        disconnect: &DisconnectSignal,
    ) -> IpcResponse {
        match req.method.as_str() {
            "hello" => self.handle_hello(req.id, req.params),
            "desktop_status" => self.handle_status(req.id, req.params, req.caller),
            "desktop_observe" => self.handle_observe(req.id, req.params, req.caller, connection_id),
            "desktop_act_batch" => {
                self.handle_act_batch(req.id, req.params, req.caller, connection_id, disconnect)
            }
            "desktop_control" => self.handle_control(req.id, req.params, req.caller),
            "daemon_shutdown" => {
                if req.channel != IpcChannelKind::Control {
                    return IpcResponse::err(
                        req.id,
                        ErrorCode::ProtocolError,
                        "daemon_shutdown is only permitted over the control channel.",
                    );
                }
                self.handle_shutdown(req.id)
            }
            other => IpcResponse::err(
                req.id,
                ErrorCode::ProtocolError,
                format!("Unsupported Phase 1A method '{other}'."),
            ),
        }
    }

    fn handle_hello(&self, id: u64, params: Value) -> IpcResponse {
        let parsed: HelloParams = match serde_json::from_value(params) {
            Ok(p) => p,
            Err(e) => {
                return IpcResponse::err(
                    id,
                    ErrorCode::InvalidParams,
                    format!("Invalid hello params: {e}"),
                )
            }
        };
        if parsed.version != PROTOCOL_VERSION {
            return IpcResponse::err(
                id,
                ErrorCode::ProtocolError,
                format!(
                    "Incompatible protocol version {}; daemon supports version {}.",
                    parsed.version, PROTOCOL_VERSION
                ),
            );
        }
        let res = HelloResult {
            version: PROTOCOL_VERSION,
            ocr_available: self.backend.ocr_available(),
            capabilities: self.capabilities(),
            session_id: Some(self.config.session_id),
        };
        IpcResponse::ok(id, serde_json::to_value(res).unwrap())
    }

    /// `desktop_status` NEVER claims desktop control and NEVER captures screens.
    fn handle_status(&self, id: u64, params: Value, caller: Option<CallerCard>) -> IpcResponse {
        let parsed: StatusRequest = match serde_json::from_value(if params.is_null() {
            json!({})
        } else {
            params
        }) {
            Ok(p) => p,
            Err(e) => {
                return IpcResponse::err(
                    id,
                    ErrorCode::InvalidParams,
                    format!("Invalid desktop_status params: {e}"),
                )
            }
        };

        let mut guard = self.inner.lock().expect("daemon state poisoned");
        self.sync_pending_takeover_locked(&mut guard);
        let owner = guard.session.public_owner_summary();
        let (operation, pending_operations) = match caller.as_ref() {
            Some(card) => {
                let op = parsed
                    .operation_id
                    .as_deref()
                    .and_then(|op_id| guard.ledger.get_for_caller(card, op_id));
                let pending = guard.ledger.list_pending_for_caller(card);
                (op, pending)
            }
            None => (None, Vec::new()),
        };

        let res = StatusResult {
            ok: true,
            online: true,
            version: PROTOCOL_VERSION,
            ocr_available: self.backend.ocr_available(),
            capabilities: self.capabilities(),
            owner,
            operation,
            pending_operations,
            code: None,
            message: None,
            next: None,
        };
        IpcResponse::ok(id, serde_json::to_value(res).unwrap())
    }

    fn handle_observe(
        &self,
        id: u64,
        params: Value,
        caller: Option<CallerCard>,
        connection_id: Option<u64>,
    ) -> IpcResponse {
        let caller = match caller {
            Some(c) => c,
            None => {
                return IpcResponse::err(
                    id,
                    ErrorCode::InvalidParams,
                    "Caller identity card is required for desktop_observe.",
                )
            }
        };
        let parsed: ObserveRequest = match serde_json::from_value(if params.is_null() {
            json!({})
        } else {
            params
        }) {
            Ok(p) => p,
            Err(e) => {
                return IpcResponse::err(
                    id,
                    ErrorCode::InvalidParams,
                    format!("Invalid desktop_observe params: {e}"),
                )
            }
        };

        let (control_epoch, acquired_from_idle) = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            let was_idle = guard.session.state() == SessionState::Idle;
            match guard.session.ensure_active_for_caller(&caller, connection_id) {
                Ok(epoch) => {
                    // Activate glow under lock so a concurrent takeover/stop cannot be overwritten after unlock.
                    self.backend.set_glow_state(self.active_glow_state());
                    (epoch, was_idle)
                }
                Err(err) => {
                    let res = ObserveResult {
                        ok: false,
                        snapshot_id: None,
                        control_epoch: Some(guard.session.current_epoch()),
                        window: None,
                        elements: Vec::new(),
                        image: None,
                        truncated: false,
                        code: Some(err.code),
                        message: Some(err.message),
                        next: Some(err.next),
                        owner: err.owner,
                    };
                    return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                }
            }
        };

        let observed = self.backend.observe(&parsed, control_epoch);
        if observed.ok {
            if let Some(snap_id) = observed.snapshot_id.clone() {
                let mut guard = self.inner.lock().expect("daemon state poisoned");
                self.sync_pending_takeover_locked(&mut guard);
                // Only record snapshot if session stayed active at the exact same epoch during capture.
                if guard.session.current_epoch() == control_epoch
                    && guard.session.state() == SessionState::Active
                {
                    guard.last_snapshot_epoch = Some((snap_id, control_epoch));
                }
            }
        } else {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            if observed.code == Some(ErrorCode::UserControl) {
                if guard.session.is_owner(&caller)
                    && guard.session.current_epoch() == control_epoch
                    && guard.session.state() != SessionState::UserTakeover
                {
                    guard.last_snapshot_epoch = None;
                    let new_epoch = guard.session.mark_user_takeover();
                    self.backend.emergency_stop_and_release_keys(new_epoch);
                    self.backend.set_glow_state(GlowVisualState::Hidden);
                }
            } else if acquired_from_idle
                && guard.session.is_owner(&caller)
                && guard.session.current_epoch() == control_epoch
                && guard.session.state() == SessionState::Active
            {
                // Roll back a freshly acquired idle session if initial observe failed,
                // tearing down any started input guard / monitors AND extinguishing glow.
                guard.last_snapshot_epoch = None;
                if let Ok(new_epoch) = guard.session.release(&caller) {
                    self.backend.emergency_stop_and_release_keys(new_epoch);
                }
                self.backend.set_glow_state(GlowVisualState::Hidden);
            }
        }
        IpcResponse::ok(id, serde_json::to_value(observed).unwrap())
    }

    fn handle_act_batch(
        &self,
        id: u64,
        params: Value,
        caller: Option<CallerCard>,
        connection_id: Option<u64>,
        disconnect: &DisconnectSignal,
    ) -> IpcResponse {
        let caller = match caller {
            Some(c) => c,
            None => {
                return IpcResponse::err(
                    id,
                    ErrorCode::InvalidParams,
                    "Caller identity card is required for desktop_act_batch.",
                )
            }
        };
        let req: ActBatchRequest = match serde_json::from_value(params) {
            Ok(r) => r,
            Err(e) => {
                return IpcResponse::err(
                    id,
                    ErrorCode::InvalidParams,
                    format!("Invalid desktop_act_batch params: {e}"),
                )
            }
        };

        if req.operation_id.trim().is_empty() || req.steps.is_empty() {
            let res = ActBatchResult {
                ok: false,
                operation_id: req.operation_id,
                phase: ActionPhase::Failed,
                effect: ActionEffect::None,
                completed: 0,
                stopped_at: Some(1),
                code: Some(ErrorCode::InvalidParams),
                evidence: None,
                next: Some(NextHint::FixRequest),
                message: Some("operation_id and non-empty steps are required.".into()),
                owner: None,
                execution_attempts: Some(0),
            };
            return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
        }

        let fingerprint = req.request_fingerprint();
        let scope = req.scope.clone().unwrap_or_default();

        // 1. Read-only idempotency lookup FIRST — never steals desktop lock on replay,
        //    and never bypasses `operation_conflict` when session is paused/taken-over/busy or scope changed!
        {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            if let Some(existing) = guard
                .ledger
                .peek_existing(&caller, &req.operation_id, &fingerprint)
            {
                match existing {
                    BeginOperationOutcome::ReplayTerminal(res)
                    | BeginOperationOutcome::InFlightOrUnknown(res)
                    | BeginOperationOutcome::Conflict(res) => {
                        return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                    }
                    BeginOperationOutcome::ProceedNew => {}
                }
            }
        }

        // 2. Scope-level write gate before claiming desktop or recording execution attempt.
        if let PolicyDecision::Deny { code, next, reason } =
            self.policy.evaluate_scope_write(&scope)
        {
            let res = ActBatchResult {
                ok: false,
                operation_id: req.operation_id,
                phase: ActionPhase::Failed,
                effect: ActionEffect::None,
                completed: 0,
                stopped_at: Some(1),
                code: Some(code),
                evidence: None,
                next: Some(next),
                message: Some(reason),
                owner: None,
                execution_attempts: Some(0),
            };
            return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
        }

        // 3. Static validation of all steps (Phase 1A requires element refs) before consuming an attempt.
        let mut first_target_hint: Option<String> = None;
        for (idx, step) in req.steps.iter().enumerate() {
            match step {
                ActStep::TypeText { target, .. } => match target {
                    OperationTarget::Element { element_ref } => {
                        if first_target_hint.is_none() {
                            first_target_hint = Some(element_ref.format_ref());
                        }
                    }
                    OperationTarget::ImagePoint(_) => {
                        let res = ActBatchResult {
                            ok: false,
                            operation_id: req.operation_id,
                            phase: ActionPhase::Failed,
                            effect: ActionEffect::None,
                            completed: 0,
                            stopped_at: Some(idx + 1),
                            code: Some(ErrorCode::InvalidParams),
                            evidence: None,
                            next: Some(NextHint::FixRequest),
                            message: Some(
                                "Phase 1A type_text requires a verified element ref (e.g. @s8:e2)."
                                    .into(),
                            ),
                            owner: None,
                            execution_attempts: Some(0),
                        };
                        return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                    }
                },
            }
        }

        // 4. Verify target policy (unified MinimalPolicy truth source + backend check) BEFORE registering write attempt.
        for (idx, step) in req.steps.iter().enumerate() {
            let ActStep::TypeText { target, .. } = step;
            if let Some(ctx) = self.backend.inspect_target_context(target) {
                if let PolicyDecision::Deny { code, next, reason } =
                    self.policy
                        .evaluate_write_for_caller(&scope, &caller.host, &ctx)
                {
                    let res = ActBatchResult {
                        ok: false,
                        operation_id: req.operation_id,
                        phase: ActionPhase::Failed,
                        effect: ActionEffect::None,
                        completed: 0,
                        stopped_at: Some(idx + 1),
                        code: Some(code),
                        evidence: None,
                        next: Some(next),
                        message: Some(reason),
                        owner: None,
                        execution_attempts: Some(0),
                    };
                    return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                }
            }
            if let Some(reason) = self.backend.check_hard_forbidden(target) {
                let res = ActBatchResult {
                    ok: false,
                    operation_id: req.operation_id,
                    phase: ActionPhase::Failed,
                    effect: ActionEffect::None,
                    completed: 0,
                    stopped_at: Some(idx + 1),
                    code: Some(ErrorCode::HardForbidden),
                    evidence: None,
                    next: Some(NextHint::HandoffToUser),
                    message: Some(reason),
                    owner: None,
                    execution_attempts: Some(0),
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }
        }

        // 5. Acquire/verify active ownership, enforce fresh snapshot match (blocks blind refs & post-resume skip),
        //    prevent concurrent same-caller write interleaving, and atomically register intent in ledger.
        let control_epoch = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);

            // Re-check ledger under lock against concurrent duplicate submissions.
            if let Some(existing) = guard
                .ledger
                .peek_existing(&caller, &req.operation_id, &fingerprint)
            {
                match existing {
                    BeginOperationOutcome::ReplayTerminal(res)
                    | BeginOperationOutcome::InFlightOrUnknown(res)
                    | BeginOperationOutcome::Conflict(res) => {
                        return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                    }
                    BeginOperationOutcome::ProceedNew => {}
                }
            }

            let epoch = match guard.session.ensure_active_for_caller(&caller, connection_id) {
                Ok(ep) => ep,
                Err(err) => {
                    let res = ActBatchResult {
                        ok: false,
                        operation_id: req.operation_id,
                        phase: ActionPhase::Failed,
                        effect: ActionEffect::None,
                        completed: 0,
                        stopped_at: Some(1),
                        code: Some(err.code),
                        evidence: None,
                        next: Some(err.next),
                        message: Some(err.message),
                        owner: err.owner,
                        execution_attempts: Some(0),
                    };
                    return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                }
            };

            // Enforce fresh snapshot matching the current active epoch for step 1 (blocks blind refs & stale post-resume refs).
            let ActStep::TypeText {
                target: OperationTarget::Element { element_ref },
                ..
            } = &req.steps[0]
            else {
                unreachable!("validated above");
            };
            let snapshot_valid = matches!(
                &guard.last_snapshot_epoch,
                Some((snap_id, snap_epoch)) if snap_id == &element_ref.snapshot_id && *snap_epoch == epoch
            );
            if !snapshot_valid {
                let res = ActBatchResult {
                    ok: false,
                    operation_id: req.operation_id,
                    phase: ActionPhase::Failed,
                    effect: ActionEffect::None,
                    completed: 0,
                    stopped_at: Some(1),
                    code: Some(ErrorCode::StaleRef),
                    evidence: None,
                    next: Some(NextHint::Reobserve),
                    message: Some(
                        "No valid current-epoch snapshot matches the target reference; call desktop_observe first."
                            .into(),
                    ),
                    owner: None,
                    execution_attempts: Some(0),
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }

            if let Err(err) = guard.session.try_begin_write(&req.operation_id) {
                let res = ActBatchResult {
                    ok: false,
                    operation_id: req.operation_id,
                    phase: ActionPhase::Failed,
                    effect: ActionEffect::None,
                    completed: 0,
                    stopped_at: Some(1),
                    code: Some(err.code),
                    evidence: None,
                    next: Some(err.next),
                    message: Some(err.message),
                    owner: err.owner,
                    execution_attempts: Some(0),
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }

            match guard.ledger.begin_operation(
                &caller,
                &req.operation_id,
                &fingerprint,
                first_target_hint,
            ) {
                Ok(BeginOperationOutcome::ProceedNew) => {
                    self.backend.set_glow_state(self.active_glow_state());
                    epoch
                }
                Ok(BeginOperationOutcome::ReplayTerminal(existing))
                | Ok(BeginOperationOutcome::InFlightOrUnknown(existing))
                | Ok(BeginOperationOutcome::Conflict(existing)) => {
                    guard.session.finish_write(&req.operation_id);
                    return IpcResponse::ok(id, serde_json::to_value(existing).unwrap());
                }
                Err(e) => {
                    guard.session.finish_write(&req.operation_id);
                    return IpcResponse::err(
                        id,
                        ErrorCode::InternalError,
                        format!("Failed to persist operation intent: {e}"),
                    );
                }
            }
        };

        // 6. Execute steps sequentially, validating epoch/takeover under lock before every single step.
        let mut completed = 0usize;
        let mut last_evidence: Option<Evidence> = None;
        let mut final_result: Option<ActBatchResult> = None;

        for (idx, step) in req.steps.iter().enumerate() {
            let step_num = idx + 1;
            let ActStep::TypeText {
                target: OperationTarget::Element { element_ref },
                text,
                before,
                expect,
            } = step
            else {
                unreachable!("validated above");
            };

            // Pre-step gate under lock: detect concurrent takeover, pause, stop, or epoch bump immediately.
            {
                let mut guard = self.inner.lock().expect("daemon state poisoned");
                self.sync_pending_takeover_locked(&mut guard);
                if guard.session.current_epoch() != control_epoch
                    || guard.session.state() != SessionState::Active
                {
                    let (phase, code, next, msg) =
                        if guard.session.state() == SessionState::UserTakeover {
                            (
                                ActionPhase::Cancelled,
                                ErrorCode::UserControl,
                                NextHint::ObserveAfterResume,
                                "Yielded immediately to user input before step started.",
                            )
                        } else {
                            (
                                ActionPhase::Cancelled,
                                ErrorCode::UserControl,
                                NextHint::ObserveAfterResume,
                                "Session epoch changed before step started; stopping remaining steps.",
                            )
                        };
                    final_result = Some(ActBatchResult {
                        ok: false,
                        operation_id: req.operation_id.clone(),
                        phase,
                        effect: if completed > 0 {
                            ActionEffect::Partial
                        } else {
                            ActionEffect::None
                        },
                        completed,
                        stopped_at: Some(step_num),
                        code: Some(code),
                        evidence: None,
                        next: Some(next),
                        message: Some(msg.into()),
                        owner: None,
                        execution_attempts: Some(1),
                    });
                    break;
                }

                let snap_ok = matches!(
                    &guard.last_snapshot_epoch,
                    Some((snap_id, snap_epoch)) if snap_id == &element_ref.snapshot_id && *snap_epoch == control_epoch
                );
                if !snap_ok {
                    final_result = Some(ActBatchResult {
                        ok: false,
                        operation_id: req.operation_id.clone(),
                        phase: ActionPhase::Failed,
                        effect: if completed > 0 {
                            ActionEffect::Partial
                        } else {
                            ActionEffect::None
                        },
                        completed,
                        stopped_at: Some(step_num),
                        code: Some(ErrorCode::StaleRef),
                        evidence: None,
                        next: Some(NextHint::Reobserve),
                        message: Some(
                            "Target snapshot reference is no longer valid for current epoch.".into(),
                        ),
                        owner: None,
                        execution_attempts: Some(1),
                    });
                    break;
                }
            }

            let outcome = self.backend.execute_type_text(
                element_ref,
                text,
                before.as_ref(),
                expect.as_ref(),
                control_epoch,
                disconnect,
            );

            match outcome {
                TypeTextExecutionOutcome::Confirmed { matched_text_len } => {
                    completed += 1;
                    last_evidence = Some(if expect.as_ref().and_then(|e| e.value_equals.as_ref()).is_some() {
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
                    });
                }
                TypeTextExecutionOutcome::PreconditionFailed { actual_preview } => {
                    final_result = Some(ActBatchResult {
                        ok: false,
                        operation_id: req.operation_id.clone(),
                        phase: ActionPhase::Failed,
                        effect: if completed > 0 {
                            ActionEffect::Partial
                        } else {
                            ActionEffect::None
                        },
                        completed,
                        stopped_at: Some(step_num),
                        code: Some(ErrorCode::StaleRef),
                        evidence: Some(Evidence {
                            check: Some("before.value_equals".into()),
                            matched: Some(false),
                            verified_prefix_chars: None,
                            note: Some(actual_preview),
                        }),
                        next: Some(NextHint::Reobserve),
                        message: Some("Target precondition did not match before typing.".into()),
                        owner: None,
                        execution_attempts: Some(1),
                    });
                    break;
                }
                TypeTextExecutionOutcome::StaleRef { reason } => {
                    final_result = Some(ActBatchResult {
                        ok: false,
                        operation_id: req.operation_id.clone(),
                        phase: ActionPhase::Failed,
                        effect: if completed > 0 {
                            ActionEffect::Partial
                        } else {
                            ActionEffect::None
                        },
                        completed,
                        stopped_at: Some(step_num),
                        code: Some(ErrorCode::StaleRef),
                        evidence: None,
                        next: Some(NextHint::Reobserve),
                        message: Some(reason),
                        owner: None,
                        execution_attempts: Some(1),
                    });
                    break;
                }
                TypeTextExecutionOutcome::AmbiguousTarget { reason } => {
                    final_result = Some(ActBatchResult {
                        ok: false,
                        operation_id: req.operation_id.clone(),
                        phase: ActionPhase::Failed,
                        effect: if completed > 0 {
                            ActionEffect::Partial
                        } else {
                            ActionEffect::None
                        },
                        completed,
                        stopped_at: Some(step_num),
                        code: Some(ErrorCode::AmbiguousTarget),
                        evidence: None,
                        next: Some(NextHint::Disambiguate),
                        message: Some(reason),
                        owner: None,
                        execution_attempts: Some(1),
                    });
                    break;
                }
                TypeTextExecutionOutcome::HardForbidden { reason } => {
                    final_result = Some(ActBatchResult {
                        ok: false,
                        operation_id: req.operation_id.clone(),
                        phase: ActionPhase::Failed,
                        effect: if completed > 0 {
                            ActionEffect::Partial
                        } else {
                            ActionEffect::None
                        },
                        completed,
                        stopped_at: Some(step_num),
                        code: Some(ErrorCode::HardForbidden),
                        evidence: None,
                        next: Some(NextHint::HandoffToUser),
                        message: Some(reason),
                        owner: None,
                        execution_attempts: Some(1),
                    });
                    break;
                }
                TypeTextExecutionOutcome::UserTakeover {
                    verified_prefix_chars,
                } => {
                    // Only mutate active session if this caller/epoch is still current (never disrupt a newer owner!).
                    {
                        let mut guard = self.inner.lock().expect("daemon state poisoned");
                        self.sync_pending_takeover_locked(&mut guard);
                        if guard.session.is_owner(&caller)
                            && guard.session.current_epoch() == control_epoch
                        {
                            guard.last_snapshot_epoch = None;
                            let new_epoch = guard.session.mark_user_takeover();
                            self.backend.emergency_stop_and_release_keys(new_epoch);
                            self.backend.set_glow_state(GlowVisualState::Hidden);
                        }
                    }

                    if let Some(prefix_len) = verified_prefix_chars {
                        final_result = Some(ActBatchResult {
                            ok: false,
                            operation_id: req.operation_id.clone(),
                            phase: ActionPhase::Cancelled,
                            effect: if prefix_len > 0 || completed > 0 {
                                ActionEffect::Partial
                            } else {
                                ActionEffect::None
                            },
                            completed,
                            stopped_at: Some(step_num),
                            code: Some(ErrorCode::UserControl),
                            evidence: Some(Evidence {
                                check: None,
                                matched: None,
                                verified_prefix_chars: Some(prefix_len),
                                note: None,
                            }),
                            next: Some(NextHint::ObserveAfterResume),
                            message: Some("Yielded immediately to user input.".into()),
                            owner: None,
                            execution_attempts: Some(1),
                        });
                    } else {
                        final_result = Some(ActBatchResult {
                            ok: false,
                            operation_id: req.operation_id.clone(),
                            phase: ActionPhase::Unknown,
                            effect: ActionEffect::Unverified,
                            completed,
                            stopped_at: Some(step_num),
                            code: Some(ErrorCode::OutcomeUnknown),
                            evidence: None,
                            next: Some(NextHint::InspectTarget),
                            message: Some(
                                "Yielded immediately to user input while write was in flight; inspect target before deciding next step."
                                    .into(),
                            ),
                            owner: None,
                            execution_attempts: Some(1),
                        });
                    }
                    break;
                }
                TypeTextExecutionOutcome::UnknownInFlight { reason } => {
                    // Only bump/extinguish if still on this epoch & owner (never disrupt a newer owner!).
                    {
                        let mut guard = self.inner.lock().expect("daemon state poisoned");
                        self.sync_pending_takeover_locked(&mut guard);
                        if guard.session.is_owner(&caller)
                            && guard.session.current_epoch() == control_epoch
                        {
                            guard.last_snapshot_epoch = None;
                            let new_epoch = guard.session.bump_epoch();
                            self.backend.emergency_stop_and_release_keys(new_epoch);
                            self.backend.set_glow_state(GlowVisualState::Hidden);
                        }
                    }
                    final_result = Some(ActBatchResult {
                        ok: false,
                        operation_id: req.operation_id.clone(),
                        phase: ActionPhase::Unknown,
                        effect: ActionEffect::Unverified,
                        completed,
                        stopped_at: Some(step_num),
                        code: Some(ErrorCode::OutcomeUnknown),
                        evidence: None,
                        next: Some(NextHint::InspectTarget),
                        message: Some(reason),
                        owner: None,
                        execution_attempts: Some(1),
                    });
                    break;
                }
                TypeTextExecutionOutcome::FailedNoEffect { reason } => {
                    final_result = Some(ActBatchResult {
                        ok: false,
                        operation_id: req.operation_id.clone(),
                        phase: ActionPhase::Failed,
                        effect: if completed > 0 {
                            ActionEffect::Partial
                        } else {
                            ActionEffect::None
                        },
                        completed,
                        stopped_at: Some(step_num),
                        code: Some(ErrorCode::InternalError),
                        evidence: None,
                        next: Some(NextHint::Reobserve),
                        message: Some(reason),
                        owner: None,
                        execution_attempts: Some(1),
                    });
                    break;
                }
            }
        }

        let result = final_result.unwrap_or_else(|| ActBatchResult {
            ok: true,
            operation_id: req.operation_id.clone(),
            phase: ActionPhase::Succeeded,
            effect: ActionEffect::Confirmed,
            completed,
            stopped_at: None,
            code: None,
            evidence: last_evidence,
            next: None,
            message: None,
            owner: None,
            execution_attempts: Some(1),
        });

        {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            guard.session.finish_write(&req.operation_id);
            if let Err(err) = guard.ledger.record_outcome(&caller, &result) {
                eprintln!(
                    "[aerodesk daemon] error: failed to persist outcome for '{}': {err}",
                    req.operation_id
                );
            }
        }

        IpcResponse::ok(id, serde_json::to_value(result).unwrap())
    }

    fn handle_control(&self, id: u64, params: Value, caller: Option<CallerCard>) -> IpcResponse {
        let caller = match caller {
            Some(c) => c,
            None => {
                return IpcResponse::err(
                    id,
                    ErrorCode::InvalidParams,
                    "Caller identity card is required for desktop_control.",
                )
            }
        };
        let req: ControlRequest = match serde_json::from_value(params) {
            Ok(r) => r,
            Err(e) => {
                return IpcResponse::err(
                    id,
                    ErrorCode::InvalidParams,
                    format!("Invalid desktop_control params: {e}"),
                )
            }
        };

        let mut guard = self.inner.lock().expect("daemon state poisoned");
        self.sync_pending_takeover_locked(&mut guard);

        // Authenticate owner BEFORE mutating snapshot or glow state!
        let op_res = match req.action {
            ControlAction::Pause => guard.session.pause(&caller),
            ControlAction::Resume => guard.session.resume_paused(&caller),
            ControlAction::Stop | ControlAction::Release => guard.session.release(&caller),
        };

        match op_res {
            Ok(epoch) => {
                // Only clear snapshot & update glow AFTER ownership verification succeeded.
                guard.last_snapshot_epoch = None;
                let state = guard.session.state();
                match req.action {
                    ControlAction::Pause | ControlAction::Stop | ControlAction::Release => {
                        self.backend.emergency_stop_and_release_keys(epoch);
                        self.backend.set_glow_state(GlowVisualState::Hidden);
                    }
                    ControlAction::Resume => {
                        self.backend.set_glow_state(GlowVisualState::Hidden);
                    }
                }
                let res = ControlResult {
                    ok: true,
                    action: req.action,
                    state: state.as_str().into(),
                    control_epoch: epoch,
                    code: None,
                    message: None,
                    next: if state == SessionState::Active && req.action == ControlAction::Resume {
                        Some(NextHint::Reobserve)
                    } else {
                        None
                    },
                    owner: None,
                };
                IpcResponse::ok(id, serde_json::to_value(res).unwrap())
            }
            Err(err) => {
                let state = guard.session.state();
                let epoch = guard.session.current_epoch();
                let res = ControlResult {
                    ok: false,
                    action: req.action,
                    state: state.as_str().into(),
                    control_epoch: epoch,
                    code: Some(err.code),
                    message: Some(err.message),
                    next: Some(err.next),
                    owner: err.owner,
                };
                IpcResponse::ok(id, serde_json::to_value(res).unwrap())
            }
        }
    }

    fn handle_shutdown(&self, id: u64) -> IpcResponse {
        let new_epoch = self.force_shutdown_cleanup();
        IpcResponse::ok(
            id,
            json!({
                "ok": true,
                "shutting_down": true,
                "control_epoch": new_epoch
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::thread;
    use std::time::Duration;

    use aerodesk_protocol::{ElementRef, TargetContext, UiElementSummary, WindowSummary};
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
}
