use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use aerodesk_protocol::{
    ActBatchRequest, ActBatchResult, ActStep, ActionEffect, ActionPhase, AuthorizationScope,
    CallerCard, ConfirmationPrompt, ControlAction, ControlRequest, ControlResult, DesktopBackend,
    DisconnectSignal, ErrorCode, Evidence, GlowVisualState, HelloParams, HelloResult,
    IpcChannelKind, IpcRequest, IpcResponse, LaunchAppRequest, LaunchAppResult, NextHint,
    ObserveRequest, ObserveResult, OperationTarget, ResolvedActStep, ResolvedTarget, StatusRequest,
    StatusResult, StepExecutionOutcome, TargetInspection, WindowsRequest, WindowsResult,
    ZoomRequest, ZoomResult, PROTOCOL_VERSION,
};
use serde_json::{json, Value};

use crate::coords::ImageRegistry;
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
    /// Epoch-bound image coordinate mappings for `desktop_observe` and `desktop_zoom`.
    images: ImageRegistry,
    /// Window IDs surfaced in the current active control epoch.
    known_window_ids: HashSet<String>,
}

impl DaemonInner {
    fn clear_ephemeral_refs(&mut self) {
        self.last_snapshot_epoch = None;
        self.images.clear();
        self.known_window_ids.clear();
    }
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
    pending_monitor_fault_epoch: Arc<AtomicU64>,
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
            pending_monitor_fault_epoch: Arc::new(AtomicU64::new(0)),
            inner: Mutex::new(DaemonInner {
                session,
                ledger,
                last_snapshot_epoch: None,
                images: ImageRegistry::new(),
                known_window_ids: HashSet::new(),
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

    /// Advertises strictly the capabilities implemented by the active backend.
    /// `desktop_skill` is never advertised until Phase 3 implementation exists.
    pub fn capabilities(&self) -> Vec<String> {
        self.backend
            .capabilities()
            .into_iter()
            .filter(|c| c != "desktop_skill")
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

    /// Convenience lock-free fast path signaling the current live epoch.
    pub fn signal_physical_takeover_fast(&self) -> u64 {
        let current = self.epoch_atomic.load(Ordering::SeqCst);
        let _ = self.signal_physical_takeover_if_current(current);
        current
    }

    pub fn monitor_fault_epoch_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.pending_monitor_fault_epoch)
    }

    pub fn on_monitor_fault_if_current(&self, epoch: u64) -> bool {
        let mut guard = self.inner.lock().expect("daemon state poisoned");
        if guard.session.current_epoch() != epoch || self.apply_takeover_locked(&mut guard) {
            return false;
        }
        self.end_faulted_control(&mut guard, epoch)
    }

    fn end_faulted_control(&self, guard: &mut DaemonInner, epoch: u64) -> bool {
        if guard.session.current_epoch() != epoch || guard.session.state() != SessionState::Active {
            return false;
        }
        guard.clear_ephemeral_refs();
        let next_epoch = guard.session.force_release_for_shutdown();
        self.backend.emergency_stop_and_release_keys(next_epoch);
        self.backend.set_glow_state(GlowVisualState::Hidden);
        true
    }

    fn sync_pending_takeover_locked(&self, guard: &mut DaemonInner) -> bool {
        if self.apply_takeover_locked(guard) {
            return true;
        }
        let fault = self.pending_monitor_fault_epoch.load(Ordering::Acquire);
        if fault != 0 {
            self.end_faulted_control(guard, fault);
        }
        false
    }

    fn apply_takeover_locked(&self, guard: &mut DaemonInner) -> bool {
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
            guard.clear_ephemeral_refs();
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
    /// release pressed keys, clear stale refs/images, and extinguish edge glow immediately.
    pub fn on_physical_user_takeover(&self) -> u64 {
        let mut guard = self.inner.lock().expect("daemon state poisoned");
        if self.sync_pending_takeover_locked(&mut guard) {
            return guard.session.current_epoch();
        }
        guard.clear_ephemeral_refs();
        let new_epoch = guard.session.mark_user_takeover();
        self.backend.emergency_stop_and_release_keys(new_epoch);
        self.backend.set_glow_state(GlowVisualState::Hidden);
        new_epoch
    }

    /// Explicit daemon shutdown / Ctrl-C cleanup entry point so the daemon always releases
    /// the global active mutex, stops active input guards, clears cached refs, and extinguishes glow.
    pub fn force_shutdown_cleanup(&self) -> u64 {
        let mut guard = self.inner.lock().expect("daemon state poisoned");
        guard.clear_ephemeral_refs();
        let new_epoch = guard.session.force_release_for_shutdown();
        self.pending_takeover_epoch.store(0, Ordering::SeqCst);
        self.backend.emergency_stop_and_release_keys(new_epoch);
        self.backend.set_glow_state(GlowVisualState::Hidden);
        new_epoch
    }

    /// Explicit user-approved resume after `UserTakeover`.
    pub fn approve_user_resume(&self, caller: &CallerCard) -> Result<u64, ErrorCode> {
        let mut guard = self.inner.lock().expect("daemon state poisoned");
        self.sync_pending_takeover_locked(&mut guard);
        guard.clear_ephemeral_refs();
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
        guard.clear_ephemeral_refs();
        self.backend.emergency_stop_and_release_keys(affected_epoch);
        self.backend.set_glow_state(GlowVisualState::Hidden);
        Some(affected_epoch)
    }

    /// Handles a single JSONL IPC request synchronously without connection id binding.
    pub fn handle_request(&self, req: IpcRequest, disconnect: &DisconnectSignal) -> IpcResponse {
        self.handle_request_on_connection(req, None, disconnect)
    }

    /// Handles a single JSONL IPC request bound to an optional connection id.
    pub fn handle_request_on_connection(
        &self,
        req: IpcRequest,
        connection_id: Option<u64>,
        disconnect: &DisconnectSignal,
    ) -> IpcResponse {
        match req.method.as_str() {
            "hello" => self.handle_hello(req.id, req.params),
            "desktop_status" => self.handle_status(req.id, req.params, req.caller),
            "desktop_windows" => self.handle_windows(req.id, req.params, req.caller, connection_id),
            "desktop_observe" => self.handle_observe(req.id, req.params, req.caller, connection_id),
            "desktop_zoom" => self.handle_zoom(req.id, req.params, req.caller, connection_id),
            "desktop_launch_app" => {
                self.handle_launch_app(req.id, req.params, req.caller, connection_id, disconnect)
            }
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
                format!("Unsupported method '{other}'."),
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

    fn handle_windows(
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
                    "Caller identity card is required for desktop_windows.",
                )
            }
        };
        let parsed: WindowsRequest = match serde_json::from_value(if params.is_null() {
            json!({})
        } else {
            params
        }) {
            Ok(p) => p,
            Err(e) => {
                return IpcResponse::err(
                    id,
                    ErrorCode::InvalidParams,
                    format!("Invalid desktop_windows params: {e}"),
                )
            }
        };

        let (control_epoch, acquired_from_idle) = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            let was_idle = guard.session.state() == SessionState::Idle;
            match guard.session.ensure_active_for_caller(&caller, connection_id) {
                Ok(epoch) => {
                    self.backend.set_glow_state(self.active_glow_state());
                    (epoch, was_idle)
                }
                Err(err) => {
                    let res = WindowsResult {
                        ok: false,
                        windows: Vec::new(),
                        tray_items: Vec::new(),
                        control_epoch: Some(guard.session.current_epoch()),
                        code: Some(err.code),
                        message: Some(err.message),
                        next: Some(err.next),
                        owner: err.owner,
                    };
                    return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                }
            }
        };

        let listed = self.backend.list_windows(&parsed, control_epoch);
        {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            if listed.ok {
                if guard.session.current_epoch() == control_epoch
                    && guard.session.state() == SessionState::Active
                {
                    for w in &listed.windows {
                        guard.known_window_ids.insert(w.window_id.clone());
                    }
                    // Register only tray items that are uniquely bound to a verified live target
                    // (unbound shell/system icons remain inspectable but cannot be focused blindly).
                    for item in &listed.tray_items {
                        if item.app.is_some() || item.hidden_window_id.is_some() {
                            guard.known_window_ids.insert(item.item_id.clone());
                        }
                    }
                }
            } else if listed.code == Some(ErrorCode::UserControl) {
                self.mark_takeover_if_same_session(&mut guard, &caller, control_epoch);
            } else if acquired_from_idle {
                self.rollback_idle_session_if_same(&mut guard, &caller, control_epoch);
            }
        }
        IpcResponse::ok(id, serde_json::to_value(listed).unwrap())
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
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            if guard.session.current_epoch() == control_epoch
                && guard.session.state() == SessionState::Active
            {
                if let Some(snap_id) = observed.snapshot_id.as_ref() {
                    guard.last_snapshot_epoch = Some((snap_id.clone(), control_epoch));
                    guard.images.retain_only_snapshot(snap_id);
                    if let Some(img) = observed.image.as_ref() {
                        guard.images.register(snap_id, control_epoch, img);
                    }
                }
                if let Some(win) = observed.window.as_ref() {
                    guard.known_window_ids.insert(win.window_id.clone());
                }
            }
        } else {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            if observed.code == Some(ErrorCode::UserControl) {
                self.mark_takeover_if_same_session(&mut guard, &caller, control_epoch);
            } else if acquired_from_idle {
                self.rollback_idle_session_if_same(&mut guard, &caller, control_epoch);
            }
        }
        IpcResponse::ok(id, serde_json::to_value(observed).unwrap())
    }

    fn handle_zoom(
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
                    "Caller identity card is required for desktop_zoom.",
                )
            }
        };
        let parsed: ZoomRequest = match serde_json::from_value(params) {
            Ok(p) => p,
            Err(e) => {
                return IpcResponse::err(
                    id,
                    ErrorCode::InvalidParams,
                    format!("Invalid desktop_zoom params: {e}"),
                )
            }
        };
        if parsed.snapshot_id.trim().is_empty() || parsed.region[2] <= 0 || parsed.region[3] <= 0 {
            let res = ZoomResult {
                ok: false,
                snapshot_id: None,
                control_epoch: None,
                image: None,
                ocr_text: None,
                code: Some(ErrorCode::InvalidParams),
                message: Some(
                    "desktop_zoom requires a non-empty snapshot_id and positive region [left, top, width, height]."
                        .into(),
                ),
                next: Some(NextHint::FixRequest),
                owner: None,
            };
            return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
        }

        let control_epoch = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);

            // Never claim an idle desktop just to return `stale_ref`: an idle session has no live snapshot!
            if guard.session.state() == SessionState::Idle {
                let res = ZoomResult {
                    ok: false,
                    snapshot_id: None,
                    control_epoch: Some(guard.session.current_epoch()),
                    image: None,
                    ocr_text: None,
                    code: Some(ErrorCode::StaleRef),
                    message: Some(format!(
                        "No active session holds snapshot '{}'; call desktop_observe first.",
                        parsed.snapshot_id
                    )),
                    next: Some(NextHint::Reobserve),
                    owner: None,
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }

            let epoch = match guard.session.ensure_active_for_caller(&caller, connection_id) {
                Ok(ep) => ep,
                Err(err) => {
                    let res = ZoomResult {
                        ok: false,
                        snapshot_id: None,
                        control_epoch: Some(guard.session.current_epoch()),
                        image: None,
                        ocr_text: None,
                        code: Some(err.code),
                        message: Some(err.message),
                        next: Some(err.next),
                        owner: err.owner,
                    };
                    return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                }
            };
            // Strict epoch+snapshot binding: never silently swap in a newer frame when original snapshot expired.
            let snapshot_valid = matches!(
                &guard.last_snapshot_epoch,
                Some((snap_id, snap_epoch)) if snap_id == &parsed.snapshot_id && *snap_epoch == epoch
            );
            if !snapshot_valid {
                let res = ZoomResult {
                    ok: false,
                    snapshot_id: None,
                    control_epoch: Some(epoch),
                    image: None,
                    ocr_text: None,
                    code: Some(ErrorCode::StaleRef),
                    message: Some(format!(
                        "Snapshot '{}' is stale or not bound to the current control epoch; call desktop_observe first.",
                        parsed.snapshot_id
                    )),
                    next: Some(NextHint::Reobserve),
                    owner: None,
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }
            epoch
        };

        let zoomed = self.backend.zoom(&parsed, control_epoch);
        {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            if zoomed.ok {
                if guard.session.current_epoch() == control_epoch
                    && guard.session.state() == SessionState::Active
                {
                    if let Some(img) = zoomed.image.as_ref() {
                        guard.images.register(&parsed.snapshot_id, control_epoch, img);
                    }
                }
            } else if zoomed.code == Some(ErrorCode::UserControl) {
                self.mark_takeover_if_same_session(&mut guard, &caller, control_epoch);
            }
        }
        IpcResponse::ok(id, serde_json::to_value(zoomed).unwrap())
    }

    fn handle_launch_app(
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
                    "Caller identity card is required for desktop_launch_app.",
                )
            }
        };
        let parsed: LaunchAppRequest = match serde_json::from_value(params) {
            Ok(p) => p,
            Err(e) => {
                return IpcResponse::err(
                    id,
                    ErrorCode::InvalidParams,
                    format!("Invalid desktop_launch_app params: {e}"),
                )
            }
        };
        let oid = parsed.operation_id.trim().to_string();
        if oid.is_empty() || parsed.app.trim().is_empty() {
            let res = LaunchAppResult {
                ok: false,
                phase: ActionPhase::Failed,
                effect: ActionEffect::None,
                window: None,
                reused: false,
                control_epoch: None,
                code: Some(ErrorCode::InvalidParams),
                message: Some(
                    "desktop_launch_app requires non-empty operation_id and app name or path."
                        .into(),
                ),
                next: Some(NextHint::FixRequest),
                owner: None,
            };
            return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
        }
        if let Some(doc) = parsed.document.as_deref() {
            if let Err(msg) = validate_document_path_only(doc) {
                let res = LaunchAppResult {
                    ok: false,
                    phase: ActionPhase::Failed,
                    effect: ActionEffect::None,
                    window: None,
                    reused: false,
                    control_epoch: None,
                    code: Some(ErrorCode::InvalidParams),
                    message: Some(msg),
                    next: Some(NextHint::FixRequest),
                    owner: None,
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }
        }

        let launch_fp = parsed.request_fingerprint();

        // 1. Mandatory idempotency check BEFORE acquiring desktop control.
        {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            if let Some(existing) = guard.ledger.peek_existing(&caller, &oid, &launch_fp) {
                let replay = launch_result_from_ledger_outcome(existing);
                return IpcResponse::ok(id, serde_json::to_value(replay).unwrap());
            }
        }

        let scope = parsed.scope.clone().unwrap_or_default();
        if let PolicyDecision::Deny { code, next, reason } =
            self.policy
                .evaluate_launch_for_caller(&scope, &caller.host, &parsed.app)
        {
            let res = LaunchAppResult {
                ok: false,
                phase: ActionPhase::Failed,
                effect: ActionEffect::None,
                window: None,
                reused: false,
                control_epoch: None,
                code: Some(code),
                message: Some(reason),
                next: Some(next),
                owner: None,
            };
            return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
        }

        let (control_epoch, acquired_from_idle) = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);

            if let Some(existing) = guard.ledger.peek_existing(&caller, &oid, &launch_fp) {
                let replay = launch_result_from_ledger_outcome(existing);
                return IpcResponse::ok(id, serde_json::to_value(replay).unwrap());
            }

            let was_idle = guard.session.state() == SessionState::Idle;
            let epoch = match guard.session.ensure_active_for_caller(&caller, connection_id) {
                Ok(epoch) => epoch,
                Err(err) => {
                    let res = LaunchAppResult {
                        ok: false,
                        phase: ActionPhase::Failed,
                        effect: ActionEffect::None,
                        window: None,
                        reused: false,
                        control_epoch: Some(guard.session.current_epoch()),
                        code: Some(err.code),
                        message: Some(err.message),
                        next: Some(err.next),
                        owner: err.owner,
                    };
                    return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                }
            };

            if let Err(err) = guard.session.try_begin_write(&oid) {
                if was_idle {
                    self.rollback_idle_session_if_same(&mut guard, &caller, epoch);
                }
                let res = LaunchAppResult {
                    ok: false,
                    phase: ActionPhase::Failed,
                    effect: ActionEffect::None,
                    window: None,
                    reused: false,
                    control_epoch: Some(epoch),
                    code: Some(err.code),
                    message: Some(err.message),
                    next: Some(err.next),
                    owner: err.owner,
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }
            match guard.ledger.begin_operation(
                &caller,
                &oid,
                &launch_fp,
                Some(format!("launch:{}", parsed.app.trim())),
            ) {
                Ok(BeginOperationOutcome::ProceedNew) => {}
                Ok(other) => {
                    guard.session.finish_write(&oid);
                    if was_idle {
                        self.rollback_idle_session_if_same(&mut guard, &caller, epoch);
                    }
                    let replay = launch_result_from_ledger_outcome(other);
                    return IpcResponse::ok(id, serde_json::to_value(replay).unwrap());
                }
                Err(e) => {
                    guard.session.finish_write(&oid);
                    if was_idle {
                        self.rollback_idle_session_if_same(&mut guard, &caller, epoch);
                    }
                    return IpcResponse::err(
                        id,
                        ErrorCode::InternalError,
                        format!("Failed to persist launch operation intent: {e}"),
                    );
                }
            }

            self.backend.set_glow_state(self.active_glow_state());
            (epoch, was_idle)
        };

        let launched = self.backend.launch_app(&parsed, control_epoch, disconnect);
        {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            guard.session.finish_write(&oid);
            let ledger_res = ActBatchResult {
                ok: launched.ok,
                operation_id: oid.clone(),
                phase: launched.phase,
                effect: launched.effect,
                completed: usize::from(launched.ok),
                stopped_at: if launched.ok { None } else { Some(1) },
                code: launched.code,
                evidence: launched.window.as_ref().map(|w| Evidence {
                    check: Some("window_ready".into()),
                    matched: Some(true),
                    verified_prefix_chars: None,
                    note: Some(format!("{}|{}|{}", w.window_id, w.app, w.title)),
                }),
                next: launched.next,
                message: launched.message.clone(),
                owner: None,
                execution_attempts: Some(1),
                confirmation: None,
            };
            if let Err(err) = guard.ledger.record_outcome(&caller, &ledger_res) {
                eprintln!(
                    "[aerodesk daemon] error: failed to persist launch outcome for '{oid}': {err}"
                );
            }
            if launched.ok {
                if guard.session.current_epoch() == control_epoch
                    && guard.session.state() == SessionState::Active
                {
                    if let Some(win) = launched.window.as_ref() {
                        guard.known_window_ids.insert(win.window_id.clone());
                    }
                }
            } else if launched.code == Some(ErrorCode::UserControl) {
                self.mark_takeover_if_same_session(&mut guard, &caller, control_epoch);
            } else if acquired_from_idle && launched.effect == ActionEffect::None {
                self.rollback_idle_session_if_same(&mut guard, &caller, control_epoch);
            }
        }
        IpcResponse::ok(id, serde_json::to_value(launched).unwrap())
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
            let res = batch_error(
                req.operation_id,
                ActionPhase::Failed,
                ActionEffect::None,
                0,
                1,
                ErrorCode::InvalidParams,
                NextHint::FixRequest,
                "operation_id and non-empty steps are required.",
                Some(0),
            );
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
            let res = batch_error(
                req.operation_id,
                ActionPhase::Failed,
                ActionEffect::None,
                0,
                1,
                code,
                next,
                reason,
                Some(0),
            );
            return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
        }

        // 3. Static parameter validation for every step before consuming ownership or attempts.
        for (idx, step) in req.steps.iter().enumerate() {
            if let Err(msg) = validate_step_static(step) {
                let res = batch_error(
                    req.operation_id,
                    ActionPhase::Failed,
                    ActionEffect::None,
                    0,
                    idx + 1,
                    ErrorCode::InvalidParams,
                    NextHint::FixRequest,
                    msg,
                    Some(0),
                );
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }
        }

        // 4. Verify/acquire active ownership & resolve epoch-bound refs/image points BEFORE write registration.
        let (control_epoch, resolved_steps, first_target_hint) = {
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

            let epoch = match guard.session.ensure_active_for_caller(&caller, connection_id) {
                Ok(ep) => ep,
                Err(err) => {
                    let mut res = batch_error(
                        req.operation_id,
                        ActionPhase::Failed,
                        ActionEffect::None,
                        0,
                        1,
                        err.code,
                        err.next,
                        err.message,
                        Some(0),
                    );
                    res.owner = err.owner;
                    return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                }
            };

            let mut resolved = Vec::with_capacity(req.steps.len());
            for (idx, step) in req.steps.iter().enumerate() {
                match resolve_step_against_epoch(step, &guard, epoch) {
                    Ok(r) => resolved.push(r),
                    Err((code, next, msg)) => {
                        let res = batch_error(
                            req.operation_id,
                            ActionPhase::Failed,
                            ActionEffect::None,
                            0,
                            idx + 1,
                            code,
                            next,
                            msg,
                            Some(0),
                        );
                        return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                    }
                }
            }
            let hint = resolved
                .first()
                .and_then(|s| s.primary_target())
                .map(|t| t.hint_label());
            (epoch, resolved, hint)
        };

        // 5. Pre-execution policy check:
        //    - Static forbidden-hotkey check across ALL steps before consuming an execution attempt;
        //    - Live target policy check ONLY for Step 1 before execution (Steps N>1 are checked live
        //      right before executing Step N so an earlier step like `focus` can switch windows first
        //      without being falsely rejected against the old foreground window).
        for (idx, step) in resolved_steps.iter().enumerate() {
            let step_num = idx + 1;
            if let ResolvedActStep::Hotkey { keys, .. } = step {
                if aerodesk_protocol::is_hard_forbidden_hotkey(keys) {
                    let res = batch_error(
                        req.operation_id,
                        ActionPhase::Failed,
                        ActionEffect::None,
                        0,
                        step_num,
                        ErrorCode::HardForbidden,
                        NextHint::HandoffToUser,
                        format!(
                            "Hotkey chord '{}' is hard-forbidden to protect system security and emergency stop.",
                            keys.join("+")
                        ),
                        Some(0),
                    );
                    return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                }
            }
        }

        if let Some(step1) = resolved_steps.first() {
            match self.evaluate_step_policy(&req.operation_id, 1, &scope, &caller, step1) {
                PolicyDecision::Allow => {}
                PolicyDecision::Deny { code, next, reason } => {
                    let res = batch_error(
                        req.operation_id,
                        ActionPhase::Failed,
                        ActionEffect::None,
                        0,
                        1,
                        code,
                        next,
                        reason,
                        Some(0),
                    );
                    return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                }
                PolicyDecision::RequireConfirmation { prompt, reason } => {
                    let res = confirmation_stop_result(
                        req.operation_id.clone(),
                        0,
                        1,
                        prompt,
                        reason,
                        0,
                    );
                    let mut guard = self.inner.lock().expect("daemon state poisoned");
                    self.sync_pending_takeover_locked(&mut guard);
                    if let Err(err) = guard.ledger.record_confirmation_stop(
                        &caller,
                        &req.operation_id,
                        &fingerprint,
                        first_target_hint,
                        &res,
                    ) {
                        return IpcResponse::err(
                            id,
                            ErrorCode::InternalError,
                            format!("Failed to persist confirmation prompt: {err}"),
                        );
                    }
                    return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                }
            }
        }

        // 6. Lock write slot & atomically register operation intent before first step executes.
        {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);

            if guard.session.current_epoch() != control_epoch
                || guard.session.state() != SessionState::Active
            {
                let res = batch_error(
                    req.operation_id,
                    ActionPhase::Cancelled,
                    ActionEffect::None,
                    0,
                    1,
                    ErrorCode::UserControl,
                    NextHint::ObserveAfterResume,
                    "Session epoch changed before write started.",
                    Some(0),
                );
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }

            if let Err(err) = guard.session.try_begin_write(&req.operation_id) {
                let mut res = batch_error(
                    req.operation_id,
                    ActionPhase::Failed,
                    ActionEffect::None,
                    0,
                    1,
                    err.code,
                    err.next,
                    err.message,
                    Some(0),
                );
                res.owner = err.owner;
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
        }

        // 7. Execute steps sequentially, re-validating epoch/refs and live target policy before every step.
        let mut completed = 0usize;
        let mut last_evidence: Option<Evidence> = None;
        let mut final_result: Option<ActBatchResult> = None;

        for (idx, step) in resolved_steps.iter().enumerate() {
            let step_num = idx + 1;

            // Pre-step lock gate: catch takeover, pause, stop, or epoch bump immediately.
            {
                let mut guard = self.inner.lock().expect("daemon state poisoned");
                self.sync_pending_takeover_locked(&mut guard);
                if guard.session.current_epoch() != control_epoch
                    || guard.session.state() != SessionState::Active
                {
                    let (code, next, msg) = if guard.session.state() == SessionState::UserTakeover {
                        (
                            ErrorCode::UserControl,
                            NextHint::ObserveAfterResume,
                            "Yielded immediately to user input before step started.",
                        )
                    } else {
                        (
                            ErrorCode::StaleRef,
                            NextHint::Reobserve,
                            "Session epoch changed before step started; stopping remaining steps.",
                        )
                    };
                    final_result = Some(batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Cancelled,
                        partial_or_none(completed),
                        completed,
                        step_num,
                        code,
                        next,
                        msg,
                        Some(1),
                    ));
                    break;
                }

                if let Err((code, next, msg)) = validate_resolved_step_epoch(step, &guard, control_epoch) {
                    final_result = Some(batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Failed,
                        partial_or_none(completed),
                        completed,
                        step_num,
                        code,
                        next,
                        msg,
                        Some(1),
                    ));
                    break;
                }
            }

            // Re-check live target policy right before each step (catches dynamic recipient / live payment).
            match self.evaluate_step_policy(&req.operation_id, step_num, &scope, &caller, step) {
                PolicyDecision::Allow => {}
                PolicyDecision::Deny { code, next, reason } => {
                    final_result = Some(batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Failed,
                        partial_or_none(completed),
                        completed,
                        step_num,
                        code,
                        next,
                        reason,
                        Some(1),
                    ));
                    break;
                }
                PolicyDecision::RequireConfirmation { prompt, reason } => {
                    final_result = Some(confirmation_stop_result(
                        req.operation_id.clone(),
                        completed,
                        step_num,
                        prompt,
                        reason,
                        1,
                    ));
                    break;
                }
            }

            let outcome = self.backend.execute_step(step, control_epoch, disconnect);

            match outcome {
                StepExecutionOutcome::Confirmed { evidence } => {
                    completed += 1;
                    last_evidence = Some(evidence);
                }
                StepExecutionOutcome::SubmittedUnverified { evidence, reason } => {
                    // Cleanly submitted to OS without disconnect/takeover, but no target effect proof:
                    // stop the current batch here WITHOUT bumping control_epoch, WITHOUT hiding glow,
                    // WITHOUT claiming Confirmed, and WITHOUT replaying on retry.
                    final_result = Some(ActBatchResult {
                        ok: false,
                        operation_id: req.operation_id.clone(),
                        phase: ActionPhase::Submitted,
                        effect: ActionEffect::Unverified,
                        completed,
                        stopped_at: Some(step_num),
                        code: None,
                        evidence: Some(evidence),
                        next: Some(NextHint::InspectTarget),
                        message: Some(reason),
                        owner: None,
                        execution_attempts: Some(1),
                        confirmation: None,
                    });
                    break;
                }
                StepExecutionOutcome::PreconditionFailed { actual_preview } => {
                    let check_name = precondition_check_name(step);
                    let mut res = batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Failed,
                        partial_or_none(completed),
                        completed,
                        step_num,
                        ErrorCode::StaleRef,
                        NextHint::Reobserve,
                        "Target precondition did not match before action.",
                        Some(1),
                    );
                    res.evidence = Some(Evidence {
                        check: Some(check_name.into()),
                        matched: Some(false),
                        verified_prefix_chars: None,
                        note: Some(actual_preview),
                    });
                    final_result = Some(res);
                    break;
                }
                StepExecutionOutcome::StaleRef { reason } => {
                    final_result = Some(batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Failed,
                        partial_or_none(completed),
                        completed,
                        step_num,
                        ErrorCode::StaleRef,
                        NextHint::Reobserve,
                        reason,
                        Some(1),
                    ));
                    break;
                }
                StepExecutionOutcome::AmbiguousTarget { reason } => {
                    final_result = Some(batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Failed,
                        partial_or_none(completed),
                        completed,
                        step_num,
                        ErrorCode::AmbiguousTarget,
                        NextHint::Disambiguate,
                        reason,
                        Some(1),
                    ));
                    break;
                }
                StepExecutionOutcome::HardForbidden { reason } => {
                    final_result = Some(batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Failed,
                        partial_or_none(completed),
                        completed,
                        step_num,
                        ErrorCode::HardForbidden,
                        NextHint::HandoffToUser,
                        reason,
                        Some(1),
                    ));
                    break;
                }
                StepExecutionOutcome::UserTakeover {
                    verified_prefix_chars,
                } => {
                    {
                        let mut guard = self.inner.lock().expect("daemon state poisoned");
                        self.sync_pending_takeover_locked(&mut guard);
                        self.mark_takeover_if_same_session(&mut guard, &caller, control_epoch);
                    }

                    if let Some(prefix_len) = verified_prefix_chars {
                        let mut res = batch_error(
                            req.operation_id.clone(),
                            ActionPhase::Cancelled,
                            if prefix_len > 0 || completed > 0 {
                                ActionEffect::Partial
                            } else {
                                ActionEffect::None
                            },
                            completed,
                            step_num,
                            ErrorCode::UserControl,
                            NextHint::ObserveAfterResume,
                            "Yielded immediately to user input.",
                            Some(1),
                        );
                        res.evidence = Some(Evidence {
                            check: None,
                            matched: None,
                            verified_prefix_chars: Some(prefix_len),
                            note: None,
                        });
                        final_result = Some(res);
                    } else {
                        final_result = Some(batch_error(
                            req.operation_id.clone(),
                            ActionPhase::Unknown,
                            ActionEffect::Unverified,
                            completed,
                            step_num,
                            ErrorCode::OutcomeUnknown,
                            NextHint::InspectTarget,
                            "Yielded immediately to user input while write was in flight; inspect target before deciding next step.",
                            Some(1),
                        ));
                    }
                    break;
                }
                StepExecutionOutcome::UnknownInFlight { reason } => {
                    {
                        let mut guard = self.inner.lock().expect("daemon state poisoned");
                        self.sync_pending_takeover_locked(&mut guard);
                        if guard.session.is_owner(&caller)
                            && guard.session.current_epoch() == control_epoch
                        {
                            guard.clear_ephemeral_refs();
                            let new_epoch = guard.session.bump_epoch();
                            self.backend.emergency_stop_and_release_keys(new_epoch);
                            self.backend.set_glow_state(GlowVisualState::Hidden);
                        }
                    }
                    final_result = Some(batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Unknown,
                        ActionEffect::Unverified,
                        completed,
                        step_num,
                        ErrorCode::OutcomeUnknown,
                        NextHint::InspectTarget,
                        reason,
                        Some(1),
                    ));
                    break;
                }
                StepExecutionOutcome::FailedNoEffect { reason } => {
                    final_result = Some(batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Failed,
                        partial_or_none(completed),
                        completed,
                        step_num,
                        ErrorCode::InternalError,
                        NextHint::Reobserve,
                        reason,
                        Some(1),
                    ));
                    break;
                }
                StepExecutionOutcome::Unsupported { reason } => {
                    final_result = Some(batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Failed,
                        partial_or_none(completed),
                        completed,
                        step_num,
                        ErrorCode::ProtocolError,
                        NextHint::FixRequest,
                        reason,
                        Some(1),
                    ));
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
            confirmation: None,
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

    fn evaluate_step_policy(
        &self,
        operation_id: &str,
        step_num: usize,
        scope: &AuthorizationScope,
        caller: &CallerCard,
        step: &ResolvedActStep,
    ) -> PolicyDecision {
        let info = match self.backend.inspect_step_checked(step) {
            TargetInspection::Target(info) => Some(info),
            TargetInspection::NotApplicable => None,
            TargetInspection::Unavailable { code, next, reason } => {
                return PolicyDecision::Deny { code, next, reason };
            }
        };
        let decision = self.policy.evaluate_step_for_caller(
            operation_id,
            step_num,
            scope,
            &caller.host,
            step,
            info.as_ref(),
        );
        if decision != PolicyDecision::Allow {
            return decision;
        }
        if let Some(op_target) = step.primary_target().and_then(|t| t.to_operation_target()) {
            if let Some(reason) = self.backend.check_hard_forbidden(&op_target) {
                return PolicyDecision::Deny {
                    code: ErrorCode::HardForbidden,
                    next: NextHint::HandoffToUser,
                    reason,
                };
            }
        }
        PolicyDecision::Allow
    }

    fn mark_takeover_if_same_session(
        &self,
        guard: &mut DaemonInner,
        caller: &CallerCard,
        control_epoch: u64,
    ) {
        if guard.session.is_owner(caller)
            && guard.session.current_epoch() == control_epoch
            && guard.session.state() != SessionState::UserTakeover
        {
            guard.clear_ephemeral_refs();
            let new_epoch = guard.session.mark_user_takeover();
            self.backend.emergency_stop_and_release_keys(new_epoch);
            self.backend.set_glow_state(GlowVisualState::Hidden);
        }
    }

    fn rollback_idle_session_if_same(
        &self,
        guard: &mut DaemonInner,
        caller: &CallerCard,
        control_epoch: u64,
    ) {
        if guard.session.is_owner(caller)
            && guard.session.current_epoch() == control_epoch
            && guard.session.state() == SessionState::Active
        {
            guard.clear_ephemeral_refs();
            if let Ok(new_epoch) = guard.session.release(caller) {
                self.backend.emergency_stop_and_release_keys(new_epoch);
            }
            self.backend.set_glow_state(GlowVisualState::Hidden);
        }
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

        let op_res = match req.action {
            ControlAction::Pause => guard.session.pause(&caller),
            ControlAction::Resume => guard.session.resume_paused(&caller),
            ControlAction::Stop | ControlAction::Release => guard.session.release(&caller),
        };

        match op_res {
            Ok(epoch) => {
                guard.clear_ephemeral_refs();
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

/// Ensures `desktop_launch_app.document` is strictly an ordinary document file path,
/// never arbitrary command-line flags (such as `-flag` / `/flag`) or control characters.
fn validate_document_path_only(doc: &str) -> Result<(), String> {
    let trimmed = doc.trim();
    if trimmed.is_empty() {
        return Err("document path must not be blank when provided.".into());
    }
    if trimmed.starts_with('-') || trimmed.starts_with('/') {
        return Err(
            "document must be an ordinary file path, not a command-line switch starting with '-' or '/'."
                .into(),
        );
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("document path must not contain control characters.".into());
    }
    Ok(())
}

fn launch_result_from_ledger_outcome(outcome: BeginOperationOutcome) -> LaunchAppResult {
    match outcome {
        BeginOperationOutcome::ReplayTerminal(res)
        | BeginOperationOutcome::InFlightOrUnknown(res)
        | BeginOperationOutcome::Conflict(res) => LaunchAppResult {
            ok: res.ok,
            phase: res.phase,
            effect: res.effect,
            window: None,
            reused: res.ok,
            control_epoch: None,
            code: res.code,
            message: res.message.or_else(|| {
                if res.ok {
                    Some("Replayed previously verified desktop_launch_app operation without relaunching.".into())
                } else {
                    None
                }
            }),
            next: res.next,
            owner: res.owner,
        },
        BeginOperationOutcome::ProceedNew => unreachable!("caller checks ProceedNew separately"),
    }
}

fn precondition_check_name(step: &ResolvedActStep) -> &'static str {
    let before = match step {
        ResolvedActStep::TypeText { before, .. }
        | ResolvedActStep::Click { before, .. }
        | ResolvedActStep::Hotkey { before, .. }
        | ResolvedActStep::Scroll { before, .. }
        | ResolvedActStep::Drag { before, .. }
        | ResolvedActStep::Invoke { before, .. }
        | ResolvedActStep::SetValue { before, .. }
        | ResolvedActStep::Select { before, .. } => before.as_ref(),
        ResolvedActStep::Focus { .. } => None,
    };
    if let Some(cond) = before {
        if cond.value_equals.is_some() {
            return "before.value_equals";
        }
        if cond.value_contains.is_some() {
            return "before.value_contains";
        }
        if cond.window_focused.is_some() {
            return "before.window_focused";
        }
        if cond.element_selected.is_some() {
            return "before.element_selected";
        }
    }
    "before_condition"
}

fn partial_or_none(completed: usize) -> ActionEffect {
    if completed > 0 {
        ActionEffect::Partial
    } else {
        ActionEffect::None
    }
}

#[allow(clippy::too_many_arguments)]
fn batch_error(
    operation_id: String,
    phase: ActionPhase,
    effect: ActionEffect,
    completed: usize,
    stopped_at: usize,
    code: ErrorCode,
    next: NextHint,
    message: impl Into<String>,
    execution_attempts: Option<u32>,
) -> ActBatchResult {
    ActBatchResult {
        ok: false,
        operation_id,
        phase,
        effect,
        completed,
        stopped_at: Some(stopped_at),
        code: Some(code),
        evidence: None,
        next: Some(next),
        message: Some(message.into()),
        owner: None,
        execution_attempts,
        confirmation: None,
    }
}

fn confirmation_stop_result(
    operation_id: String,
    completed: usize,
    stopped_at: usize,
    prompt: ConfirmationPrompt,
    reason: String,
    execution_attempts: u32,
) -> ActBatchResult {
    ActBatchResult {
        ok: false,
        operation_id,
        phase: if completed > 0 {
            ActionPhase::Cancelled
        } else {
            ActionPhase::Prepared
        },
        effect: partial_or_none(completed),
        completed,
        stopped_at: Some(stopped_at),
        code: Some(ErrorCode::ConfirmationRequired),
        evidence: None,
        next: Some(NextHint::ConfirmCriticalStep),
        message: Some(reason),
        owner: None,
        execution_attempts: Some(execution_attempts),
        confirmation: Some(prompt),
    }
}

fn validate_step_static(step: &ActStep) -> Result<(), String> {
    match step {
        ActStep::Focus { window_id, .. } => {
            if window_id.trim().is_empty() {
                return Err("focus step requires a non-empty window_id.".into());
            }
        }
        ActStep::Click { count, .. } => {
            if *count == 0 || *count > 3 {
                return Err("click count must be between 1 and 3.".into());
            }
        }
        ActStep::Hotkey { keys, .. } => {
            if keys.is_empty() || keys.iter().any(|k| k.trim().is_empty()) {
                return Err("hotkey step requires at least one non-empty key.".into());
            }
        }
        ActStep::Scroll {
            delta_x, delta_y, ..
        } => {
            if *delta_x == 0 && *delta_y == 0 {
                return Err("scroll step requires non-zero delta_x or delta_y.".into());
            }
        }
        ActStep::Drag { steps, .. } => {
            if let Some(s) = steps {
                if *s == 0 || *s > 200 {
                    return Err("drag steps must be between 1 and 200.".into());
                }
            }
        }
        ActStep::TypeText { .. }
        | ActStep::Invoke { .. }
        | ActStep::SetValue { .. }
        | ActStep::Select { .. } => {}
    }
    Ok(())
}

fn resolve_target_against_epoch(
    target: &OperationTarget,
    guard: &DaemonInner,
    epoch: u64,
) -> Result<ResolvedTarget, (ErrorCode, NextHint, String)> {
    match target {
        OperationTarget::Element { element_ref } => {
            let valid = matches!(
                &guard.last_snapshot_epoch,
                Some((snap_id, snap_epoch)) if snap_id == &element_ref.snapshot_id && *snap_epoch == epoch
            );
            if !valid {
                return Err((
                    ErrorCode::StaleRef,
                    NextHint::Reobserve,
                    "No valid current-epoch snapshot matches the target reference; call desktop_observe first.".into(),
                ));
            }
            Ok(ResolvedTarget::Element(element_ref.clone()))
        }
        OperationTarget::ImagePoint(pt) => {
            let resolved = guard
                .images
                .resolve_point(&pt.image_id, pt.x, pt.y, epoch)
                .map_err(|msg| (ErrorCode::StaleRef, NextHint::Reobserve, msg))?;
            let snapshot_current = matches!(
                &guard.last_snapshot_epoch,
                Some((snap_id, snap_epoch)) if snap_id == &resolved.snapshot_id && *snap_epoch == epoch
            );
            if !snapshot_current {
                return Err((
                    ErrorCode::StaleRef,
                    NextHint::Reobserve,
                    format!(
                        "image_id '{}' belongs to superseded snapshot '{}'; call desktop_observe again.",
                        pt.image_id, resolved.snapshot_id
                    ),
                ));
            }
            Ok(ResolvedTarget::ScreenPoint(resolved))
        }
        OperationTarget::Window { window_id } => {
            if window_id.trim().is_empty() {
                return Err((
                    ErrorCode::InvalidParams,
                    NextHint::FixRequest,
                    "window_id must not be empty.".into(),
                ));
            }
            if !guard.known_window_ids.contains(window_id) {
                return Err((
                    ErrorCode::StaleRef,
                    NextHint::Reobserve,
                    format!(
                        "window_id '{window_id}' is unknown or expired for current control epoch; call desktop_windows or desktop_observe first."
                    ),
                ));
            }
            Ok(ResolvedTarget::Window {
                window_id: window_id.clone(),
            })
        }
    }
}

fn resolve_step_against_epoch(
    step: &ActStep,
    guard: &DaemonInner,
    epoch: u64,
) -> Result<ResolvedActStep, (ErrorCode, NextHint, String)> {
    match step {
        ActStep::TypeText {
            target,
            text,
            before,
            expect,
        } => {
            let resolved_target = resolve_target_against_epoch(target, guard, epoch)?;
            Ok(ResolvedActStep::TypeText {
                target: resolved_target,
                text: text.clone(),
                before: before.clone(),
                expect: expect.clone(),
            })
        }
        ActStep::Focus { window_id, expect } => {
            let _ = resolve_target_against_epoch(
                &OperationTarget::Window {
                    window_id: window_id.clone(),
                },
                guard,
                epoch,
            )?;
            Ok(ResolvedActStep::Focus {
                window_id: window_id.clone(),
                expect: expect.clone(),
            })
        }
        ActStep::Click {
            target,
            button,
            count,
            prefer_control,
            before,
            expect,
        } => {
            let resolved_target = resolve_target_against_epoch(target, guard, epoch)?;
            Ok(ResolvedActStep::Click {
                target: resolved_target,
                button: *button,
                count: *count,
                prefer_control: *prefer_control,
                before: before.clone(),
                expect: expect.clone(),
            })
        }
        ActStep::Hotkey {
            keys,
            target,
            before,
            expect,
        } => {
            let resolved_target = match target {
                Some(t) => Some(resolve_target_against_epoch(t, guard, epoch)?),
                None => None,
            };
            Ok(ResolvedActStep::Hotkey {
                keys: keys.clone(),
                target: resolved_target,
                before: before.clone(),
                expect: expect.clone(),
            })
        }
        ActStep::Scroll {
            target,
            delta_x,
            delta_y,
            before,
            expect,
        } => {
            let resolved_target = match target {
                Some(t) => Some(resolve_target_against_epoch(t, guard, epoch)?),
                None => None,
            };
            Ok(ResolvedActStep::Scroll {
                target: resolved_target,
                delta_x: *delta_x,
                delta_y: *delta_y,
                before: before.clone(),
                expect: expect.clone(),
            })
        }
        ActStep::Drag {
            from,
            to,
            button,
            steps,
            before,
            expect,
        } => {
            let resolved_from = resolve_target_against_epoch(from, guard, epoch)?;
            let resolved_to = resolve_target_against_epoch(to, guard, epoch)?;
            Ok(ResolvedActStep::Drag {
                from: resolved_from,
                to: resolved_to,
                button: *button,
                steps: *steps,
                before: before.clone(),
                expect: expect.clone(),
            })
        }
        ActStep::Invoke {
            target,
            before,
            expect,
        } => {
            let _ = resolve_target_against_epoch(
                &OperationTarget::Element {
                    element_ref: target.clone(),
                },
                guard,
                epoch,
            )?;
            Ok(ResolvedActStep::Invoke {
                target: target.clone(),
                before: before.clone(),
                expect: expect.clone(),
            })
        }
        ActStep::SetValue {
            target,
            value,
            before,
            expect,
        } => {
            let _ = resolve_target_against_epoch(
                &OperationTarget::Element {
                    element_ref: target.clone(),
                },
                guard,
                epoch,
            )?;
            Ok(ResolvedActStep::SetValue {
                target: target.clone(),
                value: value.clone(),
                before: before.clone(),
                expect: expect.clone(),
            })
        }
        ActStep::Select {
            target,
            before,
            expect,
        } => {
            let _ = resolve_target_against_epoch(
                &OperationTarget::Element {
                    element_ref: target.clone(),
                },
                guard,
                epoch,
            )?;
            Ok(ResolvedActStep::Select {
                target: target.clone(),
                before: before.clone(),
                expect: expect.clone(),
            })
        }
    }
}

fn validate_resolved_step_epoch(
    step: &ResolvedActStep,
    guard: &DaemonInner,
    epoch: u64,
) -> Result<(), (ErrorCode, NextHint, String)> {
    let check_target = |t: &ResolvedTarget| -> Result<(), (ErrorCode, NextHint, String)> {
        match t {
            ResolvedTarget::Element(e) => {
                let ok = matches!(
                    &guard.last_snapshot_epoch,
                    Some((snap_id, snap_epoch)) if snap_id == &e.snapshot_id && *snap_epoch == epoch
                );
                if !ok {
                    return Err((
                        ErrorCode::StaleRef,
                        NextHint::Reobserve,
                        "Target snapshot reference is no longer valid for current epoch.".into(),
                    ));
                }
            }
            ResolvedTarget::ScreenPoint(pt) => {
                let ok = matches!(
                    &guard.last_snapshot_epoch,
                    Some((snap_id, snap_epoch)) if snap_id == &pt.snapshot_id && *snap_epoch == epoch
                );
                if !ok {
                    return Err((
                        ErrorCode::StaleRef,
                        NextHint::Reobserve,
                        "Target image coordinate expired because snapshot/epoch changed.".into(),
                    ));
                }
            }
            ResolvedTarget::Window { window_id } => {
                if !guard.known_window_ids.contains(window_id) {
                    return Err((
                        ErrorCode::StaleRef,
                        NextHint::Reobserve,
                        format!(
                            "window_id '{window_id}' expired because control epoch changed; call desktop_windows or desktop_observe again."
                        ),
                    ));
                }
            }
        }
        Ok(())
    };

    match step {
        ResolvedActStep::Drag { from, to, .. } => {
            check_target(from)?;
            check_target(to)?;
        }
        other => {
            if let Some(t) = other.primary_target() {
                check_target(&t)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "dispatcher_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tests_phase1b.rs"]
mod tests_phase1b;
