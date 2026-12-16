use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aerodesk_protocol::{
    ActBatchRequest, ActBatchResult, ActStep, ActionEffect, ActionPhase, AuthorizationScope,
    CallerCard, ConfirmationPrompt, ControlAction, ControlRequest, ControlResult, DesktopBackend,
    DetailLevel, DisconnectSignal, ErrorCode, Evidence, GlowVisualState, HelloParams, HelloResult,
    IpcChannelKind, IpcRequest, IpcResponse, LaunchAppRequest, LaunchAppResult, NextHint,
    ObserveRequest, ObserveResult, ObserveView, OperationTarget, PostObserveMode,
    PostObserveSnapshot, ResolvedActStep, ResolvedTarget, SkillAction, SkillHint, SkillRequest,
    SkillResult, StatusRequest, StatusResult, StepExecutionOutcome, TargetInspection,
    VisualBannerUpdate, WindowSummary, WindowsRequest, WindowsResult, ZoomRequest, ZoomResult,
    PROTOCOL_VERSION,
};
use serde_json::{json, Value};

use crate::coords::ImageRegistry;
use crate::ledger::{BeginOperationOutcome, OperationLedger};
use crate::policy::{MinimalPolicy, PolicyDecision};
use crate::remote_guard::{
    process_hold_enabled_from_env, RemoteControlGuard, CATLINK_REMOTE_GLOBAL_EVENT_NAME,
    CATLINK_REMOTE_LOCAL_EVENT_NAME,
};
use crate::session::{GlobalMutexProvider, SessionManager, SessionState};
use crate::skill_store::SkillStore;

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

/// Bounded short-term cache size for same-window image snapshots within one active epoch.
const MAX_RECENT_IMAGE_SNAPSHOTS: usize = 4;
/// Bounded diagnostic memory of image_ids evicted by window switches within one active epoch.
const MAX_EVICTED_WINDOW_IMAGE_IDS: usize = 64;
/// Default interruptible post-action UI repaint settle window before `post_observe` captures a frame.
const DEFAULT_POST_OBSERVE_SETTLE_DELAY: Duration = Duration::from_millis(180);
/// Poll slice during `post_observe` settle wait so user takeover / remote control / disconnect abort within ~15ms.
const POST_OBSERVE_SETTLE_SLICE: Duration = Duration::from_millis(15);

struct DaemonInner {
    session: SessionManager,
    ledger: OperationLedger,
    skills: SkillStore,
    /// Tracks active snapshot_id -> epoch so stale references after takeover/release are rejected.
    last_snapshot_epoch: Option<(String, u64)>,
    /// Bounded short-term cache (`<= 4`) of recent image-bearing snapshots `(snapshot_id, epoch, window_id, image_id)`
    /// for the currently active window. Cleared on window switch, epoch bump, takeover, pause, or release.
    recent_image_snapshots: VecDeque<(String, u64, String, String)>,
    /// Window ID of the latest successful observation so window switches evict prior-window image caches.
    last_observed_window_id: Option<String>,
    /// Epoch-bound image coordinate mappings for `desktop_observe` and `desktop_zoom`.
    images: ImageRegistry,
    /// Image IDs evicted by switching `desktop_observe` to another window within the same epoch
    /// (diagnostic only — never re-enables cross-window clicking).
    evicted_window_image_ids: HashSet<String>,
    /// Window IDs surfaced in the current active control epoch.
    known_window_ids: HashSet<String>,
    /// Unbound tray item IDs (`app == None && hidden_window_id == None`) surfaced in `desktop_windows`,
    /// mapped to their display name so `focus` fails with a direct `desktop_launch_app` instruction instead of misleading `stale_ref`.
    unbound_tray_items: HashMap<String, String>,
    /// Deduplicates proactive `skill_hints` by `(control_epoch, window_id, title, skill_id)` so repeated
    /// observations on the same unchanged window never repeat the same hint while newly relevant context hints still surface.
    surfaced_skill_hints: HashSet<(u64, String, String, String)>,
}

impl DaemonInner {
    fn clear_ephemeral_refs(&mut self) {
        self.last_snapshot_epoch = None;
        self.recent_image_snapshots.clear();
        self.last_observed_window_id = None;
        self.images.clear();
        self.evicted_window_image_ids.clear();
        self.known_window_ids.clear();
        self.unbound_tray_items.clear();
        self.surfaced_skill_hints.clear();
    }

    /// Evicts prior-window snapshots & image caches on an explicit window switch within the same epoch,
    /// recording the evicted prior-window `image_id`s (both active and recent same-window cached frames)
    /// strictly for clearer diagnostics (never generalizing unrelated/unknown/stale-epoch image IDs).
    fn evict_window_images_for_switch(&mut self) {
        let mut evicted = self.images.image_ids();
        for (_, _, _, img_id) in &self.recent_image_snapshots {
            evicted.push(img_id.clone());
        }
        if !evicted.is_empty() {
            if self.evicted_window_image_ids.len() + evicted.len() > MAX_EVICTED_WINDOW_IMAGE_IDS {
                self.evicted_window_image_ids.clear();
            }
            for id in evicted {
                self.evicted_window_image_ids.insert(id);
            }
        }
        self.recent_image_snapshots.clear();
        self.images.clear();
    }
}

/// Core daemon RPC dispatcher decoupling state/policy/ledger from OS IPC transport.
pub struct DaemonDispatcher {
    config: DaemonConfig,
    policy: MinimalPolicy,
    backend: Arc<dyn DesktopBackend>,
    /// Trusted host-level preauthorization flag (NEVER inferred from `AuthorizationScope::default()`).
    preauthorized_default: bool,
    /// Interruptible repaint settle wait before `post_observe` runs after UI-mutating actions.
    post_observe_settle_delay: Duration,
    /// Lock-free hot-path remote-control guard (CatLink/Apollo always sits below AeroDesk).
    remote_guard: Arc<RemoteControlGuard>,
    /// Serializes out-of-lock `backend.set_remote_control_hold` notifications so concurrent
    /// `RemoteHold`/`RemoteRelease`/poller threads can NEVER invert order and leave Win32 stuck.
    remote_sync_lock: Mutex<()>,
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
            preauthorized_default: false,
            post_observe_settle_delay: DEFAULT_POST_OBSERVE_SETTLE_DELAY,
            remote_guard: Arc::new(RemoteControlGuard::new()),
            remote_sync_lock: Mutex::new(()),
            epoch_atomic,
            pending_takeover_epoch: Arc::new(AtomicU64::new(0)),
            pending_monitor_fault_epoch: Arc::new(AtomicU64::new(0)),
            inner: Mutex::new(DaemonInner {
                session,
                ledger,
                skills: SkillStore::in_memory(),
                last_snapshot_epoch: None,
                recent_image_snapshots: VecDeque::new(),
                last_observed_window_id: None,
                images: ImageRegistry::new(),
                evicted_window_image_ids: HashSet::new(),
                known_window_ids: HashSet::new(),
                unbound_tray_items: HashMap::new(),
                surfaced_skill_hints: HashSet::new(),
            }),
        }
    }

    /// Overrides the interruptible repaint settle delay before `post_observe` (e.g. `Duration::ZERO` in tests).
    pub fn with_post_observe_settle_delay(mut self, delay: Duration) -> Self {
        self.post_observe_settle_delay = delay;
        self
    }

    /// Replaces the default in-memory `SkillStore` with a persistent disk-backed store (e.g. `paths.skills_file`).
    pub fn with_skill_store(self, store: SkillStore) -> Self {
        {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            guard.skills = store;
        }
        self
    }

    /// Injects a shared `RemoteControlGuard` (useful for tests or daemon host integration).
    pub fn with_remote_guard(mut self, remote_guard: Arc<RemoteControlGuard>) -> Self {
        self.remote_guard = remote_guard;
        self
    }

    /// Configures whether the trusted daemon host marks interactive sessions as preauthorized
    /// (defaults strictly to `false` so normal interactive sessions always respect the pre-start prompt).
    pub fn with_preauthorized(mut self, preauthorized: bool) -> Self {
        self.preauthorized_default = preauthorized;
        self
    }

    pub fn remote_guard(&self) -> Arc<RemoteControlGuard> {
        Arc::clone(&self.remote_guard)
    }

    /// Serializes backend remote-control hold updates strictly outside `inner` by reading live
    /// authoritative `remote_guard` state, preventing concurrent hold/release reordering races.
    fn sync_backend_remote_hold(&self) {
        let _sync = self
            .remote_sync_lock
            .lock()
            .expect("remote sync lock poisoned");
        let active = self.remote_guard.is_active();
        let reason = if active {
            self.remote_guard.active_reason()
        } else {
            None
        };
        self.backend
            .set_remote_control_hold(active, reason.as_deref());
    }

    /// Applies an edge transition detected by the remote-control guard without holding `inner` across
    /// backend notifications (prevents AB-BA lock inversion with Win32 capture/UI threads).
    pub fn on_remote_control_transition(&self, active: bool, reason: Option<String>) {
        let stop_epoch = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            if active || self.remote_guard.is_active() {
                guard.clear_ephemeral_refs();
                Some(guard.session.set_remote_hold(
                    true,
                    reason.or_else(|| self.remote_guard.active_reason()),
                ))
            } else {
                guard.session.set_remote_hold(false, None);
                None
            }
        };
        if let Some(ep) = stop_epoch {
            self.backend.emergency_stop_and_release_keys(ep);
            self.backend.set_glow_state(GlowVisualState::Hidden);
        }
        self.sync_backend_remote_hold();
    }

    /// Starts the low-overhead remote-control background poller after performing a synchronous initial
    /// startup probe so an already-active remote session blocks AI before the first RPC arrives.
    pub fn start_remote_poller(
        self: &Arc<Self>,
        event_names: Vec<String>,
        hold_on_apollo_process: bool,
        interval: Duration,
    ) {
        let weak = Arc::downgrade(self);
        self.remote_guard.start_background_poller(
            event_names,
            hold_on_apollo_process,
            interval,
            Arc::new(move |active, reason| {
                if let Some(disp) = weak.upgrade() {
                    disp.on_remote_control_transition(active, reason);
                }
            }),
        );
    }

    /// Starts the default CatLink/Apollo remote-control background poller:
    /// - Global/Local named events for zero-gap formal gateway handoff;
    /// - On-demand `sunshine.exe`/`apollo.exe` process presence hold (configurable via
    ///   `AERODESK_REMOTE_PROCESS_HOLD`, enabled by default; does NOT rely on plaintext HTTP 47989).
    pub fn start_default_remote_poller(self: &Arc<Self>) {
        self.start_remote_poller(
            vec![
                CATLINK_REMOTE_GLOBAL_EVENT_NAME.to_string(),
                CATLINK_REMOTE_LOCAL_EVENT_NAME.to_string(),
            ],
            process_hold_enabled_from_env(),
            Duration::from_millis(250),
        );
    }

    fn stale_read_error(&self, guard: &DaemonInner) -> (ErrorCode, NextHint, String) {
        if guard.session.state() == SessionState::UserTakeover
            || guard.session.is_remote_held()
            || self.remote_guard.is_active()
        {
            (
                ErrorCode::UserControl,
                NextHint::ObserveAfterResume,
                guard
                    .session
                    .remote_reason()
                    .map(str::to_owned)
                    .unwrap_or_else(|| "读取期间桌面控制已交还给用户或远控会话，已丢弃过期画面与窗口信息。".into()),
            )
        } else {
            (
                ErrorCode::StaleRef,
                NextHint::Reobserve,
                "读取期间控制代次已变化或连接已中断，已丢弃过期画面与窗口信息。".into(),
            )
        }
    }

    fn wait_for_post_observe_settle(
        &self,
        control_epoch: u64,
        disconnect: &DisconnectSignal,
    ) -> bool {
        if self.post_observe_settle_delay.is_zero() {
            return true;
        }
        let deadline = Instant::now() + self.post_observe_settle_delay;
        loop {
            if disconnect.is_triggered()
                || self.remote_guard.is_active()
                || self.pending_takeover_epoch.load(Ordering::Acquire) != 0
                || self.epoch_atomic.load(Ordering::Acquire) != control_epoch
            {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(remaining.min(POST_OBSERVE_SETTLE_SLICE));
        }
    }

    fn emit_visual_banner(
        &self,
        epoch: u64,
        caller: &CallerCard,
        task_summary: String,
        step_note: Option<String>,
        disconnect: &DisconnectSignal,
    ) {
        self.backend.update_visual_banner(VisualBannerUpdate {
            epoch,
            caller_label: caller.public_label(),
            task_summary,
            step_note,
            preauthorized: self.preauthorized_default,
            require_approval: None,
            expanded_panel: None,
            disconnect: disconnect.clone(),
        });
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

    /// Advertises strictly the capabilities implemented by the active backend plus daemon-native
    /// `desktop_skill` experience management.
    pub fn capabilities(&self) -> Vec<String> {
        let mut caps = self.backend.capabilities();
        if !caps.iter().any(|c| c == "desktop_skill") {
            caps.push("desktop_skill".to_string());
        }
        caps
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
        if self.remote_guard.is_active() {
            if !guard.session.is_remote_held() {
                guard.clear_ephemeral_refs();
                let new_epoch = guard
                    .session
                    .set_remote_hold(true, self.remote_guard.active_reason());
                self.backend.emergency_stop_and_release_keys(new_epoch);
                self.backend.set_glow_state(GlowVisualState::Hidden);
                return true;
            }
        } else if guard.session.is_remote_held() {
            guard.session.set_remote_hold(false, None);
            // Also keep Win32 backend hold state aligned if a business RPC observes release before
            // the poller callback finishes running.
            self.backend.set_remote_control_hold(false, None);
        }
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
        self.remote_guard.stop_background_poller();
        let new_epoch = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            guard.clear_ephemeral_refs();
            let new_epoch = guard.session.force_release_for_shutdown();
            self.pending_takeover_epoch.store(0, Ordering::SeqCst);
            new_epoch
        };
        self.backend.emergency_stop_and_release_keys(new_epoch);
        self.backend.set_glow_state(GlowVisualState::Hidden);
        self.backend.set_remote_control_hold(false, None);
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
            "desktop_windows" => {
                self.handle_windows(req.id, req.params, req.caller, connection_id, disconnect)
            }
            "desktop_observe" => {
                self.handle_observe(req.id, req.params, req.caller, connection_id, disconnect)
            }
            "desktop_zoom" => {
                self.handle_zoom(req.id, req.params, req.caller, connection_id, disconnect)
            }
            "desktop_launch_app" => {
                self.handle_launch_app(req.id, req.params, req.caller, connection_id, disconnect)
            }
            "desktop_act_batch" => {
                self.handle_act_batch(req.id, req.params, req.caller, connection_id, disconnect)
            }
            "desktop_skill" => self.handle_skill(req.id, req.params, req.caller),
            "desktop_control" => self.handle_control(req.id, req.params, req.caller, req.channel),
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
        disconnect: &DisconnectSignal,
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
                Ok(epoch) => (epoch, was_idle),
                Err(err) => {
                    let res = WindowsResult {
                        ok: false,
                        control_epoch: Some(guard.session.current_epoch()),
                        code: Some(err.code),
                        message: Some(err.message),
                        next: Some(err.next),
                        owner: err.owner,
                        ..Default::default()
                    };
                    return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                }
            }
        };

        let step_note = parsed
            .query
            .as_deref()
            .filter(|q| !q.trim().is_empty())
            .map(|q| format!("查找窗口：{q}"));
        self.emit_visual_banner(
            control_epoch,
            &caller,
            "列出桌面窗口".into(),
            step_note,
            disconnect,
        );
        self.backend.set_glow_state(self.active_glow_state());

        let mut listed = self.backend.list_windows(&parsed, control_epoch);
        {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            let session_still_valid = guard.session.current_epoch() == control_epoch
                && guard.session.state() == SessionState::Active
                && guard.session.is_owner(&caller)
                && !disconnect.is_triggered();
            if listed.ok {
                if session_still_valid {
                    for w in &listed.windows {
                        guard.known_window_ids.insert(w.window_id.clone());
                    }
                    // Register only tray items that are uniquely bound to a verified live target
                    // (unbound shell/system icons remain inspectable; track them separately so `focus`
                    // returns a direct `desktop_launch_app` instruction rather than a misleading `stale_ref`).
                    guard.unbound_tray_items.clear();
                    for item in &listed.tray_items {
                        if item.app.is_some() || item.hidden_window_id.is_some() {
                            guard.known_window_ids.insert(item.item_id.clone());
                        } else {
                            guard
                                .unbound_tray_items
                                .insert(item.item_id.clone(), item.name.clone());
                        }
                    }
                    // Proactively recall up to 2 compact hints honoring the caller's actual `scope`
                    // without consuming `surfaced_skill_hints` so entering the window via `observe`
                    // still receives contextual guidance even when the title has not changed.
                    if listed.skill_hints.is_empty() {
                        let effective_scope = parsed.scope.clone().unwrap_or_default();
                        let mut collected = Vec::new();
                        let mut seen_ids = HashSet::new();
                        let candidates = listed.windows.iter().filter(|w| {
                            w.focused
                                || parsed
                                    .query
                                    .as_deref()
                                    .is_some_and(|q| !q.trim().is_empty())
                        });
                        for w in candidates {
                            for hint in
                                guard.skills.recall_hints(&w.app, &w.title, &effective_scope, 2)
                            {
                                if seen_ids.insert(hint.skill_id.clone()) {
                                    collected.push(hint);
                                    if collected.len() >= 2 {
                                        break;
                                    }
                                }
                            }
                            if collected.len() >= 2 {
                                break;
                            }
                        }
                        listed.skill_hints = collected;
                    }
                } else {
                    let (code, next, msg) = self.stale_read_error(&guard);
                    listed = WindowsResult {
                        ok: false,
                        control_epoch: Some(guard.session.current_epoch()),
                        code: Some(code),
                        message: Some(msg),
                        next: Some(next),
                        owner: guard.session.public_owner_summary(),
                        ..Default::default()
                    };
                }
            } else if listed.code == Some(ErrorCode::UserControl) {
                if acquired_from_idle {
                    self.rollback_idle_session_if_same(&mut guard, &caller, control_epoch);
                } else {
                    self.mark_takeover_if_same_session(&mut guard, &caller, control_epoch);
                }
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
        disconnect: &DisconnectSignal,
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

        if let Some(max_edge) = parsed.max_edge {
            if !(320..=2560).contains(&max_edge) {
                let res = ObserveResult {
                    ok: false,
                    code: Some(ErrorCode::InvalidParams),
                    message: Some("max_edge 必须在 320..=2560 像素范围内。".into()),
                    next: Some(NextHint::FixRequest),
                    ..Default::default()
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }
        }

        if parsed.copy_to_clipboard {
            if scope_denies_clipboard(parsed.scope.as_ref()) {
                let res = ObserveResult {
                    ok: false,
                    code: Some(ErrorCode::ScopeDenied),
                    message: Some("只读或禁写授权范围不允许将截图写入系统剪贴板。".into()),
                    next: Some(NextHint::FixRequest),
                    ..Default::default()
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }
            if parsed.view != ObserveView::Image && parsed.region.is_none() {
                let res = ObserveResult {
                    ok: false,
                    code: Some(ErrorCode::InvalidParams),
                    message: Some(
                        "copy_to_clipboard=true 必须明确指定 view=\"image\" 或 region 裁片区域。"
                            .into(),
                    ),
                    next: Some(NextHint::FixRequest),
                    ..Default::default()
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }
        }

        let (control_epoch, acquired_from_idle) = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            let was_idle = guard.session.state() == SessionState::Idle;
            match guard.session.ensure_active_for_caller(&caller, connection_id) {
                Ok(epoch) => (epoch, was_idle),
                Err(err) => {
                    let res = ObserveResult {
                        ok: false,
                        control_epoch: Some(guard.session.current_epoch()),
                        code: Some(err.code),
                        message: Some(err.message),
                        next: Some(err.next),
                        owner: err.owner,
                        ..Default::default()
                    };
                    return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                }
            }
        };

        let step_note = if parsed.copy_to_clipboard {
            Some("观察界面并复制裁片到剪贴板".into())
        } else {
            Some("读取当前界面状态".into())
        };
        self.emit_visual_banner(
            control_epoch,
            &caller,
            "观察桌面界面".into(),
            step_note,
            disconnect,
        );
        self.backend.set_glow_state(self.active_glow_state());

        let mut observed = self.backend.observe(&parsed, control_epoch);
        if observed.ok {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            let session_still_valid = guard.session.current_epoch() == control_epoch
                && guard.session.state() == SessionState::Active
                && guard.session.is_owner(&caller)
                && !disconnect.is_triggered();
            if session_still_valid {
                let effective_scope = parsed.scope.clone().unwrap_or_default();
                register_observe_into_inner(&mut guard, control_epoch, &mut observed, &effective_scope);
            } else {
                let clipboard_written = observed.copied_to_clipboard;
                let (code, next, mut msg) = self.stale_read_error(&guard);
                if clipboard_written {
                    msg.push_str("（注意：此前裁片已写入系统剪贴板）");
                }
                observed = ObserveResult {
                    ok: false,
                    copied_to_clipboard: clipboard_written,
                    control_epoch: Some(guard.session.current_epoch()),
                    code: Some(code),
                    message: Some(msg),
                    next: Some(next),
                    owner: guard.session.public_owner_summary(),
                    ..Default::default()
                };
            }
        } else {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            if observed.code == Some(ErrorCode::UserControl) {
                if acquired_from_idle {
                    self.rollback_idle_session_if_same(&mut guard, &caller, control_epoch);
                } else {
                    self.mark_takeover_if_same_session(&mut guard, &caller, control_epoch);
                }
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
        disconnect: &DisconnectSignal,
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
        if parsed.copy_to_clipboard && scope_denies_clipboard(parsed.scope.as_ref()) {
            let res = ZoomResult {
                ok: false,
                code: Some(ErrorCode::ScopeDenied),
                message: Some("只读或禁写授权范围不允许将局部裁片写入系统剪贴板。".into()),
                next: Some(NextHint::FixRequest),
                ..Default::default()
            };
            return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
        }
        if parsed.snapshot_id.trim().is_empty() || parsed.region[2] <= 0 || parsed.region[3] <= 0 {
            let res = ZoomResult {
                ok: false,
                code: Some(ErrorCode::InvalidParams),
                message: Some(
                    "desktop_zoom requires a non-empty snapshot_id and positive region [left, top, width, height]."
                        .into(),
                ),
                next: Some(NextHint::FixRequest),
                ..Default::default()
            };
            return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
        }

        let (control_epoch, register_zoom_coords) = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);

            // Never claim an idle desktop just to return `stale_ref`: an idle session has no live snapshot!
            if guard.session.state() == SessionState::Idle {
                let res = ZoomResult {
                    ok: false,
                    control_epoch: Some(guard.session.current_epoch()),
                    code: Some(ErrorCode::StaleRef),
                    message: Some(format!(
                        "No active session holds snapshot '{}'; call desktop_observe first.",
                        parsed.snapshot_id
                    )),
                    next: Some(NextHint::Reobserve),
                    ..Default::default()
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }

            let epoch = match guard.session.ensure_active_for_caller(&caller, connection_id) {
                Ok(ep) => ep,
                Err(err) => {
                    let res = ZoomResult {
                        ok: false,
                        control_epoch: Some(guard.session.current_epoch()),
                        code: Some(err.code),
                        message: Some(err.message),
                        next: Some(err.next),
                        owner: err.owner,
                        ..Default::default()
                    };
                    return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                }
            };
            // Strict epoch+snapshot binding with bounded same-window multi-frame read-only zoom cache:
            // - Latest snapshot (`is_latest_snapshot`): allows zoom + copy_to_clipboard + click coord registration.
            // - Latest image frame of active window even after intervening tree-only observe (`is_latest_image`):
            //   allows zoom + copy_to_clipboard without registering stale click coordinates.
            // - Earlier cached same-window image frames (`is_cached_older_image`): read-only zoom ONLY
            //   (rejects `copy_to_clipboard`, never registers click coordinates, never swaps snapshot_id).
            let is_latest_snapshot = matches!(
                &guard.last_snapshot_epoch,
                Some((snap_id, snap_epoch)) if snap_id == &parsed.snapshot_id && *snap_epoch == epoch
            );
            let is_latest_image = guard
                .recent_image_snapshots
                .back()
                .is_some_and(|(snap_id, snap_epoch, _, _)| {
                    snap_id == &parsed.snapshot_id && *snap_epoch == epoch
                });
            let is_cached_older_image = !is_latest_image
                && guard
                    .recent_image_snapshots
                    .iter()
                    .any(|(snap_id, snap_epoch, _, _)| {
                        snap_id == &parsed.snapshot_id && *snap_epoch == epoch
                    });

            if !is_latest_snapshot && !is_latest_image && !is_cached_older_image {
                let res = ZoomResult {
                    ok: false,
                    control_epoch: Some(epoch),
                    code: Some(ErrorCode::StaleRef),
                    message: Some(format!(
                        "Snapshot '{}' is stale or not bound to the current control epoch; call desktop_observe first.",
                        parsed.snapshot_id
                    )),
                    next: Some(NextHint::Reobserve),
                    ..Default::default()
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }
            if parsed.copy_to_clipboard && !is_latest_snapshot && !is_latest_image {
                let res = ZoomResult {
                    ok: false,
                    control_epoch: Some(epoch),
                    code: Some(ErrorCode::StaleRef),
                    message: Some(format!(
                        "Snapshot '{}' is an older cached frame (read-only zoom only); copy_to_clipboard requires the latest image frame of the active window.",
                        parsed.snapshot_id
                    )),
                    next: Some(NextHint::Reobserve),
                    ..Default::default()
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }
            (epoch, is_latest_snapshot)
        };

        self.emit_visual_banner(
            control_epoch,
            &caller,
            "局部放大核验".into(),
            Some(if parsed.copy_to_clipboard {
                "裁切原帧并写入剪贴板".into()
            } else {
                "裁切原帧细节".into()
            }),
            disconnect,
        );

        let mut zoomed = self.backend.zoom(&parsed, control_epoch);
        {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            let session_still_valid = guard.session.current_epoch() == control_epoch
                && guard.session.state() == SessionState::Active
                && guard.session.is_owner(&caller)
                && !disconnect.is_triggered();
            if zoomed.ok {
                if session_still_valid {
                    if register_zoom_coords {
                        if let Some(img) = zoomed.image.as_ref() {
                            guard.images.register(&parsed.snapshot_id, control_epoch, img);
                        }
                    }
                } else {
                    let clipboard_written = zoomed.copied_to_clipboard;
                    let (code, next, mut msg) = self.stale_read_error(&guard);
                    if clipboard_written {
                        msg.push_str("（注意：此前裁片已写入系统剪贴板）");
                    }
                    zoomed = ZoomResult {
                        ok: false,
                        copied_to_clipboard: clipboard_written,
                        control_epoch: Some(guard.session.current_epoch()),
                        code: Some(code),
                        message: Some(msg),
                        next: Some(next),
                        owner: guard.session.public_owner_summary(),
                        ..Default::default()
                    };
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
                skill_hints: Vec::new(),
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
                    skill_hints: Vec::new(),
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
                skill_hints: Vec::new(),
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
                        skill_hints: Vec::new(),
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
                    skill_hints: Vec::new(),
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

            (epoch, was_idle)
        };

        self.emit_visual_banner(
            control_epoch,
            &caller,
            format!("打开应用：{}", parsed.app.trim()),
            Some(format!("启动或唤醒 {}", parsed.app.trim())),
            disconnect,
        );
        self.backend.set_glow_state(self.active_glow_state());

        let mut launched = self.backend.launch_app(&parsed, control_epoch, disconnect);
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
                post_observe: None,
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
                    // Switching/launching an app invalidates prior window snapshots/image caches
                    // while preserving known_window_ids for immediate follow-up focus/observe.
                    guard.last_snapshot_epoch = None;
                    guard.evict_window_images_for_switch();
                    guard.last_observed_window_id = None;
                    if let Some(win) = launched.window.as_ref() {
                        guard.known_window_ids.insert(win.window_id.clone());
                        if launched.skill_hints.is_empty() {
                            // Do NOT consume `surfaced_skill_hints` on launch so the first real
                            // `desktop_observe` inside the window still receives contextual hints.
                            launched.skill_hints =
                                guard.skills.recall_hints(&win.app, &win.title, &scope, 2);
                        }
                    }
                }
            } else if launched.code == Some(ErrorCode::UserControl) {
                if acquired_from_idle && launched.effect == ActionEffect::None {
                    self.rollback_idle_session_if_same(&mut guard, &caller, control_epoch);
                } else {
                    self.mark_takeover_if_same_session(&mut guard, &caller, control_epoch);
                }
            } else if launched.phase == ActionPhase::Unknown {
                if guard.session.is_owner(&caller) && guard.session.current_epoch() == control_epoch {
                    guard.clear_ephemeral_refs();
                    let new_epoch = guard.session.pause_on_unknown_in_flight();
                    self.backend.emergency_stop_and_release_keys(new_epoch);
                    self.backend.set_glow_state(GlowVisualState::Hidden);
                }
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

            // Never claim an idle desktop for `desktop_act_batch` when no current-epoch refs exist!
            // Prevents invalid/blind `act_batch` calls from silently locking the global mutex.
            if guard.session.state() == SessionState::Idle {
                let res = batch_error(
                    req.operation_id,
                    ActionPhase::Failed,
                    ActionEffect::None,
                    0,
                    1,
                    ErrorCode::StaleRef,
                    NextHint::Reobserve,
                    "No active session holds a current snapshot or window list; call desktop_observe or desktop_windows first.",
                    Some(0),
                );
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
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
            bind_followup_value(&mut resolved);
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
                Ok(BeginOperationOutcome::ProceedNew) => {}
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

        let first_action_summary = resolved_steps
            .first()
            .map(|s| format!("执行 {}（共 {} 步）", s.action_name(), resolved_steps.len()))
            .unwrap_or_else(|| "执行桌面操作".into());
        self.emit_visual_banner(
            control_epoch,
            &caller,
            "执行桌面动作".into(),
            Some(first_action_summary),
            disconnect,
        );
        self.backend.set_glow_state(self.active_glow_state());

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
                    if matches!(step, ResolvedActStep::Focus { .. }) {
                        let mut guard = self.inner.lock().expect("daemon state poisoned");
                        guard.last_snapshot_epoch = None;
                        guard.evict_window_images_for_switch();
                        guard.last_observed_window_id = None;
                    }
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
                        post_observe: None,
                    });
                    break;
                }
                StepExecutionOutcome::EditableMismatch { evidence, reason } => {
                    // Non-sensitive editable readback differed (e.g. browser address-bar autocomplete):
                    // stop cleanly WITHOUT pausing the session, hiding glow, or bumping control_epoch.
                    let mut res = batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Failed,
                        ActionEffect::Partial,
                        completed,
                        step_num,
                        ErrorCode::ValueMismatch,
                        NextHint::InspectTarget,
                        reason,
                        Some(1),
                    );
                    res.evidence = Some(evidence);
                    final_result = Some(res);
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
                            let new_epoch = guard.session.pause_on_unknown_in_flight();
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
                        format!(
                            "{reason}（会话已自动暂停，请先调 desktop_status 查账；确认需继续观察时请先调 desktop_control(resume)）"
                        ),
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

        let mut result = final_result.unwrap_or_else(|| ActBatchResult {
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
            post_observe: None,
        });

        let can_post_observe = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            guard.session.finish_write(&req.operation_id);
            let stripped = result.without_post_observe();
            if let Err(err) = guard.ledger.record_outcome(&caller, &stripped) {
                eprintln!(
                    "[aerodesk daemon] error: failed to persist outcome for '{}': {err}",
                    req.operation_id
                );
            }
            should_run_post_observe(req.post_observe, &result, &resolved_steps)
                && guard.session.current_epoch() == control_epoch
                && guard.session.state() == SessionState::Active
                && guard.session.is_owner(&caller)
                && !self.remote_guard.is_active()
                && !disconnect.is_triggered()
        };

        if can_post_observe {
            let needs_settle = result.code != Some(ErrorCode::ValueMismatch)
                && (completed > 0 || result.phase == ActionPhase::Submitted)
                && should_settle_before_post_observe(&resolved_steps, &result);
            let proceed_observe = !needs_settle
                || self.wait_for_post_observe_settle(control_epoch, disconnect);
            if proceed_observe {
                let obs_req = ObserveRequest {
                    view: if req.post_observe == PostObserveMode::Image {
                        ObserveView::Image
                    } else {
                        ObserveView::Tree
                    },
                    detail: if req.post_observe == PostObserveMode::Image {
                        DetailLevel::Normal
                    } else {
                        DetailLevel::Brief
                    },
                    // Always cap post_observe fallback images at 960px so sparse/non-activating windows
                    // never inflate to 1280px during Auto/Tree post-action snapshots.
                    max_edge: Some(960),
                    scope: req.scope.clone(),
                    ..Default::default()
                };
                let mut obs = self.backend.observe(&obs_req, control_epoch);
                let mut guard = self.inner.lock().expect("daemon state poisoned");
                self.sync_pending_takeover_locked(&mut guard);
                if obs.ok {
                    let still_valid = guard.session.current_epoch() == control_epoch
                        && guard.session.state() == SessionState::Active
                        && guard.session.is_owner(&caller)
                        && !self.remote_guard.is_active()
                        && !disconnect.is_triggered();
                    if still_valid {
                        register_observe_into_inner(&mut guard, control_epoch, &mut obs, &scope);
                        if let Some(snapshot_id) = obs.snapshot_id {
                            result.post_observe = Some(PostObserveSnapshot {
                                snapshot_id,
                                window: obs.window,
                                page_url: obs.page_url,
                                elements: obs.elements,
                                image: obs.image,
                                skill_hints: obs.skill_hints,
                                truncated: obs.truncated,
                            });
                        }
                    }
                } else if obs.code == Some(ErrorCode::UserControl) {
                    self.mark_takeover_if_same_session(&mut guard, &caller, control_epoch);
                }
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

    /// Handles `desktop_skill` experience management (`list/get/save/mark/rollback`).
    /// NEVER acquires desktop ownership, NEVER lights edge glow, and NEVER touches OS inputs.
    fn handle_skill(&self, id: u64, params: Value, _caller: Option<CallerCard>) -> IpcResponse {
        let req: SkillRequest = match serde_json::from_value(params) {
            Ok(r) => r,
            Err(e) => {
                return IpcResponse::err(
                    id,
                    ErrorCode::InvalidParams,
                    format!("Invalid desktop_skill params: {e}"),
                )
            }
        };
        let scope = req.scope.clone().unwrap_or_default();
        let mut guard = self.inner.lock().expect("daemon state poisoned");

        let res = match req.action {
            SkillAction::List => {
                let hints = guard.skills.list_hints(
                    req.app.as_deref(),
                    req.title.as_deref(),
                    &scope,
                );
                SkillResult {
                    ok: true,
                    action: req.action,
                    hints,
                    skill: None,
                    code: None,
                    message: None,
                    next: None,
                }
            }
            SkillAction::Get => {
                let Some(skill_id) = req.skill_id.as_deref().filter(|s| !s.trim().is_empty()) else {
                    return IpcResponse::ok(
                        id,
                        serde_json::to_value(SkillResult {
                            ok: false,
                            action: req.action,
                            hints: Vec::new(),
                            skill: None,
                            code: Some(ErrorCode::InvalidParams),
                            message: Some("desktop_skill(get) 需要非空 skill_id。".into()),
                            next: Some(NextHint::FixRequest),
                        })
                        .unwrap(),
                    );
                };
                match guard.skills.get(skill_id) {
                    Some(found) if !skill_allowed_by_scope(found, &scope) => SkillResult {
                        ok: false,
                        action: req.action,
                        hints: Vec::new(),
                        skill: None,
                        code: Some(ErrorCode::ScopeDenied),
                        message: Some("当前授权范围不允许访问该经验。".into()),
                        next: Some(NextHint::FixRequest),
                    },
                    Some(found) => SkillResult {
                        ok: true,
                        action: req.action,
                        hints: Vec::new(),
                        skill: Some(found.clone()),
                        code: None,
                        message: None,
                        next: None,
                    },
                    None => SkillResult {
                        ok: false,
                        action: req.action,
                        hints: Vec::new(),
                        skill: None,
                        code: Some(ErrorCode::InvalidParams),
                        message: Some(format!("未找到经验 '{skill_id}'。")),
                        next: Some(NextHint::FixRequest),
                    },
                }
            }
            SkillAction::Save => {
                if scope_denies_clipboard(req.scope.as_ref()) {
                    SkillResult {
                        ok: false,
                        action: req.action,
                        hints: Vec::new(),
                        skill: None,
                        code: Some(ErrorCode::ScopeDenied),
                        message: Some("只读授权范围不允许修改经验库。".into()),
                        next: Some(NextHint::FixRequest),
                    }
                } else if let Some(skill) = req.skill {
                    if !skill_allowed_by_scope(&skill, &scope) {
                        SkillResult {
                            ok: false,
                            action: req.action,
                            hints: Vec::new(),
                            skill: None,
                            code: Some(ErrorCode::ScopeDenied),
                            message: Some("当前受限授权范围不允许保存该应用经验。".into()),
                            next: Some(NextHint::FixRequest),
                        }
                    } else {
                        match guard.skills.save(skill, true) {
                            Ok(saved) => SkillResult {
                                ok: true,
                                action: req.action,
                                hints: vec![saved.to_hint()],
                                skill: Some(saved),
                                code: None,
                                message: Some("已保存并激活操作经验。".into()),
                                next: None,
                            },
                            Err(msg) => SkillResult {
                                ok: false,
                                action: req.action,
                                hints: Vec::new(),
                                skill: None,
                                code: Some(ErrorCode::InvalidParams),
                                message: Some(msg),
                                next: Some(NextHint::FixRequest),
                            },
                        }
                    }
                } else {
                    SkillResult {
                        ok: false,
                        action: req.action,
                        hints: Vec::new(),
                        skill: None,
                        code: Some(ErrorCode::InvalidParams),
                        message: Some("desktop_skill(save) 需要提供 skill 对象。".into()),
                        next: Some(NextHint::FixRequest),
                    }
                }
            }
            SkillAction::Mark => {
                if scope_denies_clipboard(req.scope.as_ref()) {
                    SkillResult {
                        ok: false,
                        action: req.action,
                        hints: Vec::new(),
                        skill: None,
                        code: Some(ErrorCode::ScopeDenied),
                        message: Some("只读授权范围不允许修改经验库。".into()),
                        next: Some(NextHint::FixRequest),
                    }
                } else if let (Some(skill_id), Some(success)) = (
                    req.skill_id.as_deref().filter(|s| !s.trim().is_empty()),
                    req.success,
                ) {
                    if guard
                        .skills
                        .get(skill_id)
                        .is_some_and(|existing| !skill_allowed_by_scope(existing, &scope))
                    {
                        SkillResult {
                            ok: false,
                            action: req.action,
                            hints: Vec::new(),
                            skill: None,
                            code: Some(ErrorCode::ScopeDenied),
                            message: Some("当前受限授权范围不允许修改该应用经验。".into()),
                            next: Some(NextHint::FixRequest),
                        }
                    } else {
                        match guard.skills.mark(skill_id, success, req.note, true) {
                            Ok(updated) => SkillResult {
                                ok: true,
                                action: req.action,
                                hints: vec![updated.to_hint()],
                                skill: Some(updated),
                                code: None,
                                message: None,
                                next: None,
                            },
                            Err(msg) => SkillResult {
                                ok: false,
                                action: req.action,
                                hints: Vec::new(),
                                skill: None,
                                code: Some(ErrorCode::InvalidParams),
                                message: Some(msg),
                                next: Some(NextHint::FixRequest),
                            },
                        }
                    }
                } else {
                    SkillResult {
                        ok: false,
                        action: req.action,
                        hints: Vec::new(),
                        skill: None,
                        code: Some(ErrorCode::InvalidParams),
                        message: Some(
                            "desktop_skill(mark) 需要非空 skill_id 与布尔值 success。".into(),
                        ),
                        next: Some(NextHint::FixRequest),
                    }
                }
            }
            SkillAction::Rollback => {
                if scope_denies_clipboard(req.scope.as_ref()) {
                    SkillResult {
                        ok: false,
                        action: req.action,
                        hints: Vec::new(),
                        skill: None,
                        code: Some(ErrorCode::ScopeDenied),
                        message: Some("只读授权范围不允许修改经验库。".into()),
                        next: Some(NextHint::FixRequest),
                    }
                } else if let Some(skill_id) =
                    req.skill_id.as_deref().filter(|s| !s.trim().is_empty())
                {
                    if guard
                        .skills
                        .get(skill_id)
                        .is_some_and(|existing| !skill_allowed_by_scope(existing, &scope))
                    {
                        SkillResult {
                            ok: false,
                            action: req.action,
                            hints: Vec::new(),
                            skill: None,
                            code: Some(ErrorCode::ScopeDenied),
                            message: Some("当前受限授权范围不允许回滚该应用经验。".into()),
                            next: Some(NextHint::FixRequest),
                        }
                    } else {
                        match guard.skills.rollback(skill_id, true) {
                            Ok(restored) => SkillResult {
                                ok: true,
                                action: req.action,
                                hints: vec![restored.to_hint()],
                                skill: Some(restored),
                                code: None,
                                message: Some("已回滚至上一版本经验。".into()),
                                next: None,
                            },
                            Err(msg) => SkillResult {
                                ok: false,
                                action: req.action,
                                hints: Vec::new(),
                                skill: None,
                                code: Some(ErrorCode::InvalidParams),
                                message: Some(msg),
                                next: Some(NextHint::FixRequest),
                            },
                        }
                    }
                } else {
                    SkillResult {
                        ok: false,
                        action: req.action,
                        hints: Vec::new(),
                        skill: None,
                        code: Some(ErrorCode::InvalidParams),
                        message: Some("desktop_skill(rollback) 需要非空 skill_id。".into()),
                        next: Some(NextHint::FixRequest),
                    }
                }
            }
        };
        IpcResponse::ok(id, serde_json::to_value(res).unwrap())
    }

    fn handle_control(
        &self,
        id: u64,
        params: Value,
        caller: Option<CallerCard>,
        channel: IpcChannelKind,
    ) -> IpcResponse {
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

        // Lower-level remote-control handshake is strictly restricted to the internal Control channel
        // and works even from `Idle` or without a caller card.
        if matches!(
            req.action,
            ControlAction::RemoteHold | ControlAction::RemoteRelease
        ) {
            if channel != IpcChannelKind::Control {
                return IpcResponse::err(
                    id,
                    ErrorCode::ProtocolError,
                    "remote_hold/remote_release is only permitted over the control channel.",
                );
            }
            if req.action == ControlAction::RemoteHold {
                let reason = req.reason.clone();
                let _ = self.remote_guard.set_explicit_hold(true, reason.clone());
                let (epoch, state) = {
                    let mut guard = self.inner.lock().expect("daemon state poisoned");
                    guard.clear_ephemeral_refs();
                    let ep = guard.session.set_remote_hold(true, reason.clone());
                    (ep, guard.session.state())
                };
                self.backend.emergency_stop_and_release_keys(epoch);
                self.backend.set_glow_state(GlowVisualState::Hidden);
                self.sync_backend_remote_hold();
                let res = ControlResult {
                    ok: true,
                    action: req.action,
                    state: state.as_str().into(),
                    control_epoch: epoch,
                    code: None,
                    message: Some("远控接管优先权已生效，AeroDesk 已释放控制权与抓屏占用。".into()),
                    next: None,
                    owner: None,
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            } else {
                let _ = self.remote_guard.set_explicit_hold(false, None);
                let (epoch, state, still_active) = {
                    let mut guard = self.inner.lock().expect("daemon state poisoned");
                    let live_active = self.remote_guard.is_active();
                    if !live_active {
                        guard.session.set_remote_hold(false, None);
                    }
                    (guard.session.current_epoch(), guard.session.state(), live_active)
                };
                self.sync_backend_remote_hold();
                let res = ControlResult {
                    ok: true,
                    action: req.action,
                    state: state.as_str().into(),
                    control_epoch: epoch,
                    code: None,
                    message: Some(if still_active {
                        "已解除显式远控锁，但检测到活跃远控串流仍在运行，继续保持让手。".into()
                    } else {
                        "已解除远控接管锁；旧 AI 会话不会自动续跑。".into()
                    }),
                    next: None,
                    owner: None,
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }
        }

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

        let (op_res, prev_epoch_for_visual_release, final_state, fallback_epoch) = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);

            let prev_epoch_if_normal_release = if req.action == ControlAction::Release
                && guard.session.is_owner(&caller)
            {
                Some(guard.session.current_epoch())
            } else {
                None
            };

            let op_res = match req.action {
                ControlAction::Pause => guard.session.pause(&caller),
                ControlAction::Resume => guard.session.resume_paused(&caller),
                ControlAction::Stop | ControlAction::Release => guard.session.release(&caller),
                ControlAction::RemoteHold | ControlAction::RemoteRelease => unreachable!(),
            };
            if op_res.is_ok() {
                guard.clear_ephemeral_refs();
            }
            (
                op_res,
                prev_epoch_if_normal_release,
                guard.session.state(),
                guard.session.current_epoch(),
            )
        };

        match op_res {
            Ok(epoch) => {
                match req.action {
                    ControlAction::Release => {
                        if let Some(released_epoch) = prev_epoch_for_visual_release {
                            self.backend.mark_visual_release(released_epoch);
                        }
                        self.backend.emergency_stop_and_release_keys(epoch);
                        self.backend.set_glow_state(GlowVisualState::Hidden);
                    }
                    ControlAction::Pause | ControlAction::Stop => {
                        self.backend.emergency_stop_and_release_keys(epoch);
                        self.backend.set_glow_state(GlowVisualState::Hidden);
                    }
                    ControlAction::Resume => {
                        self.backend.set_glow_state(GlowVisualState::Hidden);
                    }
                    ControlAction::RemoteHold | ControlAction::RemoteRelease => unreachable!(),
                }
                let res = ControlResult {
                    ok: true,
                    action: req.action,
                    state: final_state.as_str().into(),
                    control_epoch: epoch,
                    code: None,
                    message: None,
                    next: if final_state == SessionState::Active
                        && req.action == ControlAction::Resume
                    {
                        Some(NextHint::Reobserve)
                    } else {
                        None
                    },
                    owner: None,
                };
                IpcResponse::ok(id, serde_json::to_value(res).unwrap())
            }
            Err(err) => {
                let res = ControlResult {
                    ok: false,
                    action: req.action,
                    state: final_state.as_str().into(),
                    control_epoch: fallback_epoch,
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

fn bind_followup_value(steps: &mut [ResolvedActStep]) {
    for index in 1..steps.len() {
        let (previous, following) = steps.split_at_mut(index);
        let ResolvedActStep::SetValue { target: editor, value, .. } = &previous[index - 1] else {
            continue;
        };
        let ResolvedActStep::Hotkey {
            target: Some(ResolvedTarget::Element(target)),
            before,
            ..
        } = &mut following[0] else {
            continue;
        };
        if editor == target {
            before
                .get_or_insert_with(Default::default)
                .value_equals
                .get_or_insert_with(|| value.clone());
        }
    }
}

fn is_verified_address_bar_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.contains("地址和搜索栏")
        || lower.contains("地址栏")
        || lower.contains("搜索或输入网址")
        || lower.contains("address and search bar")
        || lower.contains("address bar")
        || lower.contains("search or enter web address")
}

fn is_valid_url_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    for label in &labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return false;
        }
    }
    let tld = labels.last().copied().unwrap_or_default();
    if !(2..=24).contains(&tld.len()) || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    // Reject obvious local file extensions mistaken for bare hostnames when scheme is omitted.
    !matches!(
        tld.to_ascii_lowercase().as_str(),
        "rs" | "py" | "ts" | "tsx" | "js" | "mjs" | "json" | "toml" | "yaml" | "yml" | "md"
            | "txt" | "log" | "png" | "jpg" | "jpeg" | "gif" | "webp" | "pdf" | "exe" | "dll"
            | "zip" | "docx" | "xlsx" | "pptx"
    )
}

fn parse_authority_host(authority: &str) -> Option<String> {
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port_opt) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(port) = port_opt {
        if port.is_empty() || port.parse::<u16>().ok().filter(|&n| n > 0).is_none() {
            return None;
        }
    }
    is_valid_url_host(host).then(|| host.to_ascii_lowercase())
}

fn canonicalize_browser_url(raw: &str) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 2048
        || trimmed.contains('@')
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }

    if let Some(rest) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
    {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let host = parse_authority_host(authority)?;
        return Some((trimmed.to_string(), Some(host)));
    }

    if let Some(rest) = trimmed
        .strip_prefix("chrome://")
        .or_else(|| trimmed.strip_prefix("edge://"))
    {
        let page = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if !page.is_empty()
            && page.len() <= 64
            && page
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Some((trimmed.to_string(), None));
        }
        return None;
    }

    // Bare Chrome omnibox URL with omitted scheme (e.g. "example.org/topic" or "chatgpt.com/c/123"):
    // reject any unknown scheme prefix ("mailto:", "javascript:", "file:") and require valid host.
    if trimmed.contains("://") {
        return None;
    }
    let authority = trimmed.split(['/', '?', '#']).next().unwrap_or_default();
    let host = parse_authority_host(authority)?;
    Some((format!("https://{trimmed}"), Some(host)))
}

fn extract_verified_url_host(url: &str) -> Option<String> {
    canonicalize_browser_url(url).and_then(|(_, host)| host)
}

fn host_matches_domain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn is_supported_browser_app(app: &str) -> bool {
    let normalized = aerodesk_protocol::normalize_executable_name(app);
    matches!(
        normalized.as_str(),
        "chrome.exe" | "msedge.exe" | "brave.exe" | "vivaldi.exe" | "opera.exe" | "chromium.exe"
    )
}

fn is_verified_address_bar_element(
    window: &WindowSummary,
    elem: &aerodesk_protocol::UiElementSummary,
) -> bool {
    let top_limit = window.bounds[1].saturating_add(360);
    elem.role == "Edit"
        && elem.bounds[1] <= top_limit
        && elem.aria_role.as_deref() != Some("searchbox")
        && is_verified_address_bar_name(&elem.name)
}

fn has_editable_browser_address_bar(
    window: &WindowSummary,
    elements: &[aerodesk_protocol::UiElementSummary],
) -> bool {
    if !is_supported_browser_app(&window.app) {
        return false;
    }
    elements.iter().any(|elem| {
        is_verified_address_bar_element(window, elem)
            && elem.editable
            && elem.enabled != Some(false)
    })
}

fn extract_browser_page_url(
    window: &WindowSummary,
    elements: &[aerodesk_protocol::UiElementSummary],
) -> Option<String> {
    if !is_supported_browser_app(&window.app) {
        return None;
    }
    for elem in elements {
        if !is_verified_address_bar_element(window, elem) {
            continue;
        }
        let Some(raw) = elem.value_preview.as_deref() else {
            continue;
        };
        if let Some((canonical, _)) = canonicalize_browser_url(raw) {
            return Some(canonical);
        }
    }
    None
}

fn filter_hints_by_verified_page_url(
    hints: Vec<SkillHint>,
    page_url: Option<&str>,
) -> Vec<SkillHint> {
    let Some(host) = page_url.and_then(extract_verified_url_host) else {
        return hints;
    };
    hints
        .into_iter()
        .filter(|hint| {
            if hint.skill_id == "web.model_speed_selector" {
                host_matches_domain(&host, "chatgpt.com")
                    || host_matches_domain(&host, "openai.com")
            } else {
                true
            }
        })
        .collect()
}

fn skill_allowed_by_scope(
    skill: &aerodesk_protocol::DesktopSkill,
    scope: &AuthorizationScope,
) -> bool {
    if !skill.required_scope.compatible_with(scope) {
        return false;
    }
    if let AuthorizationScope::Restricted { allowed_apps, .. } = scope {
        if !allowed_apps.is_empty() {
            return skill.match_apps.iter().any(|m| {
                let nm = aerodesk_protocol::normalize_executable_name(m);
                allowed_apps
                    .iter()
                    .any(|allowed| aerodesk_protocol::normalize_executable_name(allowed) == nm)
            });
        }
    }
    true
}

fn scope_denies_clipboard(scope: Option<&AuthorizationScope>) -> bool {
    matches!(
        scope,
        Some(AuthorizationScope::ReadOnly)
            | Some(AuthorizationScope::Restricted {
                allow_write: false,
                ..
            })
    )
}

fn register_observe_into_inner(
    guard: &mut DaemonInner,
    control_epoch: u64,
    observed: &mut ObserveResult,
    scope: &AuthorizationScope,
) {
    let win_id_opt = observed.window.as_ref().map(|w| w.window_id.clone());
    if guard.last_observed_window_id != win_id_opt {
        guard.evict_window_images_for_switch();
        guard.last_observed_window_id = win_id_opt.clone();
    }

    if let Some(snap_id) = observed.snapshot_id.as_ref() {
        guard.last_snapshot_epoch = Some((snap_id.clone(), control_epoch));
        guard.images.retain_only_snapshot(snap_id);
        if let Some(img) = observed.image.as_ref() {
            guard.evicted_window_image_ids.remove(&img.image_id);
            guard.images.register(snap_id, control_epoch, img);
            let win_key = win_id_opt.clone().unwrap_or_default();
            guard
                .recent_image_snapshots
                .retain(|(s, ep, w, _)| *ep == control_epoch && w == &win_key && s != snap_id);
            while guard.recent_image_snapshots.len() >= MAX_RECENT_IMAGE_SNAPSHOTS {
                guard.recent_image_snapshots.pop_front();
            }
            guard.recent_image_snapshots.push_back((
                snap_id.clone(),
                control_epoch,
                win_key,
                img.image_id.clone(),
            ));
        }
    }

    if let Some(win) = observed.window.as_ref() {
        guard.known_window_ids.insert(win.window_id.clone());
        if observed.page_url.is_none() {
            observed.page_url = extract_browser_page_url(win, &observed.elements);
        }
        if observed.skill_hints.is_empty() {
            let has_address_bar = has_editable_browser_address_bar(win, &observed.elements);
            observed.skill_hints = recall_dedup_hints(
                guard,
                control_epoch,
                win,
                observed.page_url.as_deref(),
                has_address_bar,
                scope,
            );
        }
    }
}

fn should_run_post_observe(
    mode: PostObserveMode,
    result: &ActBatchResult,
    resolved_steps: &[ResolvedActStep],
) -> bool {
    if mode == PostObserveMode::None {
        return false;
    }
    let eligible_outcome = result.ok
        || result.phase == ActionPhase::Submitted
        || result.code == Some(ErrorCode::ValueMismatch);
    if !eligible_outcome {
        return false;
    }
    match mode {
        PostObserveMode::None => false,
        PostObserveMode::Tree | PostObserveMode::Image => true,
        PostObserveMode::Auto => {
            if result.phase == ActionPhase::Submitted
                || result.code == Some(ErrorCode::ValueMismatch)
            {
                return true;
            }
            matches!(
                resolved_steps.last(),
                Some(
                    ResolvedActStep::Focus { .. }
                        | ResolvedActStep::Click { .. }
                        | ResolvedActStep::Hotkey { .. }
                        | ResolvedActStep::Invoke { .. }
                        | ResolvedActStep::Select { .. }
                        | ResolvedActStep::Scroll { .. }
                )
            )
        }
    }
}

fn should_settle_before_post_observe(
    resolved_steps: &[ResolvedActStep],
    result: &ActBatchResult,
) -> bool {
    let last_executed = if result.phase == ActionPhase::Submitted {
        result
            .stopped_at
            .and_then(|s| s.checked_sub(1))
            .and_then(|idx| resolved_steps.get(idx))
    } else if result.completed > 0 {
        resolved_steps.get(result.completed - 1)
    } else {
        None
    };
    matches!(
        last_executed,
        Some(
            ResolvedActStep::Focus { .. }
                | ResolvedActStep::Click { .. }
                | ResolvedActStep::Hotkey { .. }
                | ResolvedActStep::Invoke { .. }
                | ResolvedActStep::Select { .. }
                | ResolvedActStep::Scroll { .. }
                | ResolvedActStep::Drag { .. }
        )
    )
}

fn recall_dedup_hints(
    guard: &mut DaemonInner,
    epoch: u64,
    window: &WindowSummary,
    page_url: Option<&str>,
    has_editable_address_bar: bool,
    scope: &AuthorizationScope,
) -> Vec<SkillHint> {
    let candidates = filter_hints_by_verified_page_url(
        guard.skills.recall_hints_for_context(
            &window.app,
            &window.title,
            scope,
            has_editable_address_bar,
            8,
        ),
        page_url,
    );
    let mut surfaced = Vec::new();
    for hint in candidates {
        let key = (
            epoch,
            window.window_id.clone(),
            window.title.clone(),
            hint.skill_id.clone(),
        );
        if guard.surfaced_skill_hints.contains(&key) {
            continue;
        }
        guard.surfaced_skill_hints.insert(key);
        surfaced.push(hint);
        if surfaced.len() >= 2 {
            break;
        }
    }
    surfaced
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
            skill_hints: Vec::new(),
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
        post_observe: None,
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
        post_observe: None,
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
                .map_err(|msg| {
                    if guard.evicted_window_image_ids.contains(&pt.image_id) {
                        (
                            ErrorCode::StaleRef,
                            NextHint::Reobserve,
                            format!(
                                "image_id '{}' 属于先前观察的窗口，已被后续其他窗口的 desktop_observe 替代；请先对目标窗口重新调用 desktop_observe。",
                                pt.image_id
                            ),
                        )
                    } else {
                        (ErrorCode::StaleRef, NextHint::Reobserve, msg)
                    }
                })?;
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
                if let Some(tray_name) = guard.unbound_tray_items.get(window_id) {
                    return Err((
                        ErrorCode::ProtocolError,
                        NextHint::FixRequest,
                        format!(
                            "托盘项 '{window_id}'（{tray_name}）未绑定可唤醒窗口，无法直接 focus；请改用 desktop_launch_app 按应用名唤醒。"
                        ),
                    ));
                }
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
