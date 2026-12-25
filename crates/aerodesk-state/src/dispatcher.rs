use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aerodesk_protocol::{
    is_monitor_fault_message, with_approval_unavailable_guidance, with_interrupt_guidance,
    with_monitor_fault_guidance, with_user_declined_guidance, ActBatchRequest, ActBatchResult,
    ActStep, ActionEffect, ActionPhase, AuthorizationScope,
    BeforeCondition, CallerCard, ConfirmationPrompt, ControlAction, ControlRequest, ControlResult,
    DesktopBackend, DetailLevel, DisconnectSignal, ErrorCode, Evidence, ExpectCondition,
    GlowVisualState, HelloParams, HelloResult, IpcChannelKind, IpcRequest, IpcResponse,
    LaunchAppRequest, LaunchAppResult, NextHint, ObserveRequest, ObserveResult, ObserveView,
    OperationTarget, PostObserveMode, PostObserveSnapshot, ResolvedActStep, ResolvedTarget,
    SessionMode, ShellTrayItem, SkillAction, SkillHint, SkillRequest, SkillResult, StatusRequest,
    StatusResult, StepExecutionOutcome, TargetInspection, UiElementSummary, VisualBannerUpdate,
    WindowSummary, WindowsRequest, WindowsResult, ZoomRequest, ZoomResult, PROTOCOL_VERSION,
};
use serde_json::{json, Value};

use crate::coords::ImageRegistry;
use crate::ledger::{BeginOperationOutcome, OperationLedger};
use crate::policy::{MinimalPolicy, PolicyDecision};
use crate::remote_guard::{
    process_hold_enabled_from_env, RemoteControlGuard, CATLINK_REMOTE_GLOBAL_EVENT_NAME,
    CATLINK_REMOTE_LOCAL_EVENT_NAME,
};
use crate::session::{
    GlobalMutexProvider, PauseReason, ResumeOutcome, SessionManager, SessionState,
};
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

/// Authoritative overview frame metadata for bounded same-window `desktop_zoom` validation.
#[derive(Debug, Clone)]
struct FrameMeta {
    snapshot_id: String,
    epoch: u64,
    window_id: String,
    image_id: String,
    width: u32,
    height: u32,
    scale: [f64; 2],
    zoom_count: u8,
}

struct DaemonInner {
    session: SessionManager,
    ledger: OperationLedger,
    skills: SkillStore,
    /// Tracks active snapshot_id -> epoch so stale references after takeover/release are rejected.
    last_snapshot_epoch: Option<(String, u64)>,
    /// Bounded short-term cache (`<= 4`) of recent image-bearing snapshots for the currently active window.
    /// Cleared on window switch, epoch bump, takeover, pause, or release. Zoom crops NEVER overwrite these entries.
    recent_image_snapshots: VecDeque<FrameMeta>,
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
    /// Monotonic sequence bumped on every snapshot registration, window switch, write completion, or ref clear
    /// within the same control epoch so a slower in-flight `post_observe` never overwrites a newer snapshot.
    surface_seq: u64,
    /// Deduplicates proactive `skill_hints` by `(control_epoch, window_id, title, skill_id)` so repeated
    /// observations on the same unchanged window never repeat the same hint while newly relevant context hints still surface.
    surfaced_skill_hints: HashSet<(u64, String, String, String)>,
}

impl DaemonInner {
    fn bump_surface_seq(&mut self) -> u64 {
        self.surface_seq = self.surface_seq.wrapping_add(1);
        self.surface_seq
    }

    fn clear_ephemeral_refs(&mut self) {
        self.bump_surface_seq();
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
        for meta in &self.recent_image_snapshots {
            evicted.push(meta.image_id.clone());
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
        self.bump_surface_seq();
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
                surface_seq: 0,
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
            eprintln!(
                "[aerodesk daemon] remote_hold engaged via poller (epoch={ep}): {}",
                self.remote_guard.active_reason().unwrap_or_default()
            );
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

    fn stale_or_state_error(
        &self,
        guard: &DaemonInner,
        caller: &CallerCard,
        fallback_stale_msg: &str,
    ) -> (ErrorCode, NextHint, String) {
        if guard.session.state() == SessionState::UserTakeover
            || guard.session.is_remote_held()
            || self.remote_guard.is_active()
        {
            (
                ErrorCode::UserControl,
                NextHint::ObserveAfterResume,
                with_interrupt_guidance(
                    guard
                        .session
                        .remote_reason()
                        .unwrap_or("桌面控制已交还给用户或远控会话，已停止并丢弃过期画面与窗口信息"),
                ),
            )
        } else if guard.session.state() == SessionState::Paused && guard.session.is_owner(caller) {
            let can_resume_hint = guard.session.is_paused_slot_resumable();
            let (next, msg) = if !can_resume_hint {
                (
                    NextHint::HandoffToUser,
                    "当前暂停会话无法原位继续（非本次直接接管）；请先调 desktop_control(action=\"release\") 释放旧会话后再重新确认开启。",
                )
            } else {
                match guard.session.pause_reason() {
                    Some(PauseReason::UnknownInFlight) => (
                        NextHint::ObserveAfterResume,
                        "上一步操作结果待核，会话已自动进入保护性软暂停（非真人接管）；请先调 desktop_status 查账，确认需继续观察请先调 desktop_control(action=\"resume\")。",
                    ),
                    Some(PauseReason::OwnerPause) => (
                        NextHint::ObserveAfterResume,
                        "当前会话已暂停（非真人接管）；请先调 desktop_control(action=\"resume\") 恢复后再重新观察。",
                    ),
                    None => (
                        NextHint::HandoffToUser,
                        "当前暂停会话无法原位继续（非本次直接接管）；请先调 desktop_control(action=\"release\") 释放旧会话后再重新确认开启。",
                    ),
                }
            };
            (ErrorCode::SessionPaused, next, msg.into())
        } else {
            (
                ErrorCode::StaleRef,
                NextHint::Reobserve,
                fallback_stale_msg.to_string(),
            )
        }
    }

    fn stale_read_error(
        &self,
        guard: &DaemonInner,
        caller: &CallerCard,
    ) -> (ErrorCode, NextHint, String) {
        self.stale_or_state_error(
            guard,
            caller,
            "读取期间控制代次已变化或连接已中断，已丢弃过期画面与窗口信息。",
        )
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

    #[allow(clippy::too_many_arguments)]
    fn emit_visual_banner(
        &self,
        epoch: u64,
        caller_label: String,
        task_summary: String,
        step_note: Option<String>,
        session_mode: SessionMode,
        require_explicit_regrant: bool,
        disconnect: &DisconnectSignal,
    ) {
        self.backend.update_visual_banner(VisualBannerUpdate {
            epoch,
            caller_label,
            task_summary,
            step_note,
            session_mode,
            preauthorized: self.preauthorized_default,
            require_approval: require_explicit_regrant.then_some(true),
            expanded_panel: None,
            disconnect: disconnect.clone(),
        });
    }

    /// Pure in-lock state transition for `UnknownInFlight` (`E -> P`).
    /// Caller MUST sample `disconnect.is_triggered()` OUTSIDE `inner` and pass
    /// `still_connected = !disconnected_before && !disconnect.is_latched()`.
    fn begin_unknown_pause_locked(
        &self,
        guard: &mut DaemonInner,
        caller: &CallerCard,
        control_epoch: u64,
        still_connected: bool,
    ) -> Option<(u64, bool)> {
        if guard.session.is_owner(caller)
            && guard.session.current_epoch() == control_epoch
            && guard.session.state() == SessionState::Active
            && !guard.session.is_remote_held()
        {
            guard.clear_ephemeral_refs();
            let can_soft = still_connected && guard.session.can_soft_rebind_on_unknown();
            let paused_epoch = guard.session.pause_on_unknown_in_flight();
            Some((paused_epoch, can_soft))
        } else {
            None
        }
    }

    /// Out-of-lock backend companion to `begin_unknown_pause_locked`: attempts `rebind_epoch(E, P)`
    /// for live approved sessions or falls back to epoch-gated teardown.
    fn finish_unknown_pause(
        &self,
        caller: &CallerCard,
        control_epoch: u64,
        paused_epoch: u64,
        can_soft: bool,
        disconnect: &DisconnectSignal,
    ) {
        if can_soft
            && !disconnect.is_triggered()
            && self.backend.rebind_epoch(control_epoch, paused_epoch)
        {
            let disconnected_after = disconnect.is_triggered();
            let still_valid = {
                let mut guard = self.inner.lock().expect("daemon state poisoned");
                self.sync_pending_takeover_locked(&mut guard);
                !disconnected_after
                    && !disconnect.is_latched()
                    && guard.session.mark_soft_pause_rebound(caller, paused_epoch)
            };
            if still_valid {
                return;
            }
            // Backend had already migrated active presence onto `paused_epoch`; we MUST bump to `P + 1`
            // strictly if still same owner & still on `paused_epoch` so `emergency_stop_and_release_keys(P+1)`
            // tears down the live presence on `P` without ever interrupting a newer owner/epoch.
            let cleanup_epoch = {
                let mut guard = self.inner.lock().expect("daemon state poisoned");
                self.sync_pending_takeover_locked(&mut guard);
                guard
                    .session
                    .mark_soft_rebind_failed_for_epoch(caller, paused_epoch, true, true)
            };
            if let Some(ep) = cleanup_epoch {
                self.backend.emergency_stop_and_release_keys(ep);
                self.backend.set_glow_state(GlowVisualState::Hidden);
            }
            return;
        }

        // Default/fallback path: backend rejected soft rebind (or session wasn't eligible) ->
        // tear down old guard/glow strictly if still same owner on `paused_epoch` and sever old ticket.
        let cleanup_epoch = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            guard
                .session
                .mark_soft_rebind_failed_for_epoch(caller, paused_epoch, can_soft, false)
        };
        if let Some(ep) = cleanup_epoch {
            self.backend.emergency_stop_and_release_keys(ep);
            self.backend.set_glow_state(GlowVisualState::Hidden);
        }
    }

    /// Unified out-of-lock soft pause handler for `UnknownInFlight` in `act_batch`.
    fn handle_unknown_in_flight_pause(
        &self,
        caller: &CallerCard,
        control_epoch: u64,
        disconnect: &DisconnectSignal,
    ) {
        let disconnected_before = disconnect.is_triggered();
        let transition = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            self.begin_unknown_pause_locked(
                &mut guard,
                caller,
                control_epoch,
                !disconnected_before && !disconnect.is_latched(),
            )
        };
        if let Some((paused_epoch, can_soft)) = transition {
            self.finish_unknown_pause(caller, control_epoch, paused_epoch, can_soft, disconnect);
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
        let mut need_remote_sync = false;
        let ended = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            if self.remote_guard.is_active() {
                if !guard.session.is_remote_held() {
                    guard.clear_ephemeral_refs();
                    let new_epoch = guard
                        .session
                        .set_remote_hold(true, self.remote_guard.active_reason());
                    self.backend.emergency_stop_and_release_keys(new_epoch);
                    self.backend.set_glow_state(GlowVisualState::Hidden);
                    need_remote_sync = true;
                }
                false
            } else if guard.session.current_epoch() != epoch
                || self.apply_takeover_locked(&mut guard)
            {
                false
            } else {
                self.end_faulted_control(&mut guard, epoch)
            }
        };
        if need_remote_sync {
            self.sync_backend_remote_hold();
        }
        ended
    }

    fn end_faulted_control(&self, guard: &mut DaemonInner, epoch: u64) -> bool {
        if guard.session.current_epoch() != epoch
            || !matches!(
                guard.session.state(),
                SessionState::Active | SessionState::Paused
            )
        {
            return false;
        }
        guard.clear_ephemeral_refs();
        // Internal monitor/glow faults sever the broken session and clear all ephemeral handles/locks,
        // without adding or clearing machine-wide `require_explicit_regrant` (true takeover latch only).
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
            "desktop_status" => self.handle_status(req.id, req.params, req.caller, connection_id),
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
            "desktop_control" => self.handle_control(
                req.id,
                req.params,
                req.caller,
                req.channel,
                connection_id,
                disconnect,
            ),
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
    fn handle_status(
        &self,
        id: u64,
        params: Value,
        caller: Option<CallerCard>,
        connection_id: Option<u64>,
    ) -> IpcResponse {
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
        let remote_held = guard.session.is_remote_held() || self.remote_guard.is_active();
        let owner = if remote_held {
            None
        } else {
            guard.session.public_owner_summary()
        };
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

        let (can_resume, pause_reason, status_message, status_next) = if remote_held {
            let reason = guard
                .session
                .remote_reason()
                .map(str::to_owned)
                .or_else(|| self.remote_guard.active_reason())
                .unwrap_or_else(|| "远控会话正在接管桌面，AeroDesk 已让手".into());
            (
                Some(false),
                Some("remote_hold".to_string()),
                Some(with_interrupt_guidance(reason)),
                Some(NextHint::ObserveAfterResume),
            )
        } else {
            match caller.as_ref() {
                Some(card) if guard.session.is_owner(card) => {
                    let can_res = guard.session.can_owner_resume(card, connection_id);
                    if guard.session.state() == SessionState::UserTakeover {
                        (
                            can_res,
                            Some("user_takeover".to_string()),
                            Some(with_interrupt_guidance("桌面控制已交还给真人")),
                            Some(NextHint::ObserveAfterResume),
                        )
                    } else {
                        let reason = guard.session.pause_reason().map(|r| r.as_str().to_string());
                        (can_res, reason, None, None)
                    }
                }
                _ => (None, None, None, None),
            }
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
            can_resume,
            pause_reason,
            code: None,
            message: status_message,
            next: status_next,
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

        let has_explicit_scope = parsed.scope.is_some();
        let (control_epoch, acquired_from_idle, require_explicit_regrant, visual_caller, session_mode) = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            let was_idle = guard.session.state() == SessionState::Idle;
            match guard.session.ensure_active_for_caller(&caller, connection_id) {
                Ok(epoch) => {
                    guard.session.apply_request_caller_label(
                        &caller,
                        connection_id,
                        parsed.caller_label.as_deref(),
                    );
                    guard.session.lock_session_mode(
                        &caller,
                        connection_id,
                        parsed.mode,
                        has_explicit_scope,
                    );
                    (
                        epoch,
                        was_idle,
                        guard.session.requires_explicit_regrant(),
                        guard.session.visual_caller_label(&caller),
                        guard
                            .session
                            .effective_session_mode(&caller, has_explicit_scope),
                    )
                }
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
            visual_caller,
            "列出桌面窗口".into(),
            step_note,
            session_mode,
            require_explicit_regrant,
            disconnect,
        );
        self.backend.set_glow_state(self.active_glow_state());

        let mut listed = self.backend.list_windows(&parsed, control_epoch);
        let disconnected_now = disconnect.is_triggered();
        {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            let session_still_valid = guard.session.current_epoch() == control_epoch
                && guard.session.state() == SessionState::Active
                && guard.session.is_owner(&caller)
                && !disconnected_now
                && !disconnect.is_latched();
            if listed.ok {
                if session_still_valid {
                    guard.session.confirm_live_approved(&caller, control_epoch);
                    for w in &listed.windows {
                        guard.known_window_ids.insert(w.window_id.clone());
                    }
                    // On an unfiltered full tray scan, drop stale tray:* ids that are no longer wakeable
                    // so degraded tray items cannot linger in `known_window_ids`.
                    let is_unfiltered_tray = parsed.include_tray
                        && parsed.query.as_deref().map(str::trim).unwrap_or_default().is_empty();
                    if is_unfiltered_tray {
                        guard.known_window_ids.retain(|id| !id.starts_with("tray:"));
                    }
                    guard.unbound_tray_items.clear();
                    for item in &listed.tray_items {
                        let is_bound = item.wakeable
                            || item.app.is_some()
                            || item.hidden_window_id.is_some();
                        if is_bound {
                            guard.known_window_ids.insert(item.item_id.clone());
                        } else {
                            guard.known_window_ids.remove(&item.item_id);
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
                    let (tray_total, tray_omitted) = compact_tray_items_for_budget(
                        &mut listed.tray_items,
                        parsed.query.as_deref(),
                    );
                    listed.tray_total = listed.tray_total.max(tray_total);
                    listed.tray_omitted = listed.tray_omitted.saturating_add(tray_omitted);
                    if listed.tray_omitted > 0 || listed.windows_omitted > 0 {
                        let mut notes = Vec::new();
                        if listed.windows_omitted > 0 {
                            notes.push(format!("另有 {} 个窗口未列全", listed.windows_omitted));
                        }
                        if listed.tray_omitted > 0 {
                            notes.push(format!(
                                "另有 {} 个托盘项未展示（共 {} 个）",
                                listed.tray_omitted, listed.tray_total
                            ));
                        }
                        let hint = format!(
                            "{}；请用 desktop_windows(include_tray=true, query=\"关键词\") 筛选。",
                            notes.join("，")
                        );
                        match &mut listed.message {
                            Some(existing) if !existing.is_empty() => {
                                existing.push(' ');
                                existing.push_str(&hint);
                            }
                            _ => listed.message = Some(hint),
                        }
                    }
                } else {
                    let (code, next, msg) = self.stale_read_error(&guard, &caller);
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
                listed.message = Some(with_interrupt_guidance(
                    listed
                        .message
                        .as_deref()
                        .unwrap_or("桌面控制已交还给真人或远控会话"),
                ));
                if acquired_from_idle {
                    self.rollback_idle_session_if_same(&mut guard, &caller, control_epoch);
                } else {
                    self.mark_takeover_if_same_session(&mut guard, &caller, control_epoch);
                    listed.owner = guard.session.public_owner_summary();
                }
            } else if acquired_from_idle
                || matches!(
                    listed.code,
                    Some(ErrorCode::UserDeclined | ErrorCode::ApprovalUnavailable)
                )
            {
                self.rollback_idle_session_if_same(&mut guard, &caller, control_epoch);
            }
            if !listed.ok {
                enrich_non_ok_guidance(listed.code, &mut listed.next, &mut listed.message);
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
            if !matches!(parsed.view, ObserveView::Image | ObserveView::Both)
                && parsed.region.is_none()
            {
                let res = ObserveResult {
                    ok: false,
                    code: Some(ErrorCode::InvalidParams),
                    message: Some(
                        "copy_to_clipboard=true 必须明确指定 view=\"image\"、\"both\" 或 region 裁片区域。"
                            .into(),
                    ),
                    next: Some(NextHint::FixRequest),
                    ..Default::default()
                };
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }
        }

        let has_explicit_scope = parsed.scope.is_some();
        let (control_epoch, acquired_from_idle, require_explicit_regrant, visual_caller, session_mode) = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            let was_idle = guard.session.state() == SessionState::Idle;
            match guard.session.ensure_active_for_caller(&caller, connection_id) {
                Ok(epoch) => {
                    guard.session.apply_request_caller_label(
                        &caller,
                        connection_id,
                        parsed.caller_label.as_deref(),
                    );
                    guard.session.lock_session_mode(
                        &caller,
                        connection_id,
                        parsed.mode,
                        has_explicit_scope,
                    );
                    (
                        epoch,
                        was_idle,
                        guard.session.requires_explicit_regrant(),
                        guard.session.visual_caller_label(&caller),
                        guard
                            .session
                            .effective_session_mode(&caller, has_explicit_scope),
                    )
                }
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
            visual_caller,
            "观察桌面界面".into(),
            step_note,
            session_mode,
            require_explicit_regrant,
            disconnect,
        );
        self.backend.set_glow_state(self.active_glow_state());

        let mut observed = self.backend.observe(&parsed, control_epoch);
        let disconnected_now = disconnect.is_triggered();
        if observed.ok {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            let session_still_valid = guard.session.current_epoch() == control_epoch
                && guard.session.state() == SessionState::Active
                && guard.session.is_owner(&caller)
                && !disconnected_now
                && !disconnect.is_latched();
            if session_still_valid {
                guard.session.confirm_live_approved(&caller, control_epoch);
                let effective_scope = parsed.scope.clone().unwrap_or_default();
                register_observe_into_inner(&mut guard, control_epoch, &mut observed, &effective_scope);
                compact_observe_elements_for_budget(
                    &mut observed.elements,
                    &mut observed.truncated,
                    parsed.detail,
                    false,
                    parsed.view == ObserveView::Both,
                );
            } else {
                let clipboard_written = observed.copied_to_clipboard;
                let (code, next, mut msg) = self.stale_read_error(&guard, &caller);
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
                observed.message = Some(with_interrupt_guidance(
                    observed
                        .message
                        .as_deref()
                        .unwrap_or("桌面控制已交还给真人或远控会话"),
                ));
                if acquired_from_idle {
                    self.rollback_idle_session_if_same(&mut guard, &caller, control_epoch);
                } else {
                    self.mark_takeover_if_same_session(&mut guard, &caller, control_epoch);
                    observed.owner = guard.session.public_owner_summary();
                }
            } else if acquired_from_idle
                || matches!(
                    observed.code,
                    Some(ErrorCode::UserDeclined | ErrorCode::ApprovalUnavailable)
                )
            {
                self.rollback_idle_session_if_same(&mut guard, &caller, control_epoch);
            }
            enrich_non_ok_guidance(observed.code, &mut observed.next, &mut observed.message);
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

        let has_explicit_scope = parsed.scope.is_some();
        let (control_epoch, register_zoom_coords, visual_caller, session_mode) = {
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
                .is_some_and(|meta| meta.snapshot_id == parsed.snapshot_id && meta.epoch == epoch);
            let matched_frame = guard
                .recent_image_snapshots
                .iter()
                .rev()
                .find(|meta| meta.snapshot_id == parsed.snapshot_id && meta.epoch == epoch)
                .cloned();
            let is_cached_older_image = !is_latest_image && matched_frame.is_some();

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
            if let Some(frame) = matched_frame.as_ref().filter(|f| f.width > 0 && f.height > 0) {
                if let Some(reason) = validate_zoom_region_against_frame(&parsed.snapshot_id, parsed.region, frame) {
                    let res = ZoomResult {
                        ok: false,
                        control_epoch: Some(epoch),
                        code: Some(ErrorCode::InvalidParams),
                        message: Some(reason),
                        next: Some(NextHint::FixRequest),
                        ..Default::default()
                    };
                    return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                }
            }
            let visual_caller = guard.session.visual_caller_label(&caller);
            let session_mode = guard
                .session
                .effective_session_mode(&caller, has_explicit_scope);
            (epoch, is_latest_snapshot, visual_caller, session_mode)
        };

        self.emit_visual_banner(
            control_epoch,
            visual_caller,
            "局部放大核验".into(),
            Some(if parsed.copy_to_clipboard {
                "裁切原帧并写入剪贴板".into()
            } else {
                "裁切原帧细节".into()
            }),
            session_mode,
            false,
            disconnect,
        );

        let mut zoomed = self.backend.zoom(&parsed, control_epoch);
        let disconnected_after_zoom = disconnect.is_triggered();
        {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            let session_still_valid = guard.session.current_epoch() == control_epoch
                && guard.session.state() == SessionState::Active
                && guard.session.is_owner(&caller)
                && !disconnected_after_zoom
                && !disconnect.is_latched();
            if zoomed.ok {
                if session_still_valid {
                    // Re-verify that this snapshot is STILL the active latest snapshot on return
                    // so a concurrent newer observe during backend.zoom never has its click map revived by an older crop.
                    let still_latest_snapshot = matches!(
                        &guard.last_snapshot_epoch,
                        Some((snap_id, snap_epoch)) if snap_id == &parsed.snapshot_id && *snap_epoch == control_epoch
                    );
                    if register_zoom_coords && still_latest_snapshot {
                        if let Some(img) = zoomed.image.as_ref() {
                            let inherited_non_act = guard
                                .images
                                .non_activating_window_for_snapshot(&parsed.snapshot_id, control_epoch);
                            guard.images.register_with_window(
                                &parsed.snapshot_id,
                                control_epoch,
                                img,
                                inherited_non_act,
                            );
                        }
                    }
                    if !parsed.copy_to_clipboard {
                        if let Some(meta) = guard
                            .recent_image_snapshots
                            .iter_mut()
                            .rev()
                            .find(|m| m.snapshot_id == parsed.snapshot_id && m.epoch == control_epoch)
                        {
                            meta.zoom_count = meta.zoom_count.saturating_add(1);
                            if meta.zoom_count >= 3 && zoomed.message.is_none() {
                                zoomed.message = Some(
                                    "同一快照已连续放大多次；若需通读整窗小字请改调 desktop_observe(max_edge=1920)，找控件请用 detail='full'，勿网格切条。".into(),
                                );
                            }
                        }
                    }
                } else {
                    let clipboard_written = zoomed.copied_to_clipboard;
                    let (code, next, mut msg) = self.stale_read_error(&guard, &caller);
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
                zoomed.message = Some(with_interrupt_guidance(
                    zoomed
                        .message
                        .as_deref()
                        .unwrap_or("桌面控制已交还给真人或远控会话"),
                ));
                self.mark_takeover_if_same_session(&mut guard, &caller, control_epoch);
                zoomed.owner = guard.session.public_owner_summary();
            }
            if !zoomed.ok {
                enrich_non_ok_guidance(zoomed.code, &mut zoomed.next, &mut zoomed.message);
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
                post_observe: None,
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
                    post_observe: None,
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
                post_observe: None,
            };
            return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
        }

        let has_explicit_scope = parsed.scope.is_some();
        let (control_epoch, acquired_from_idle, require_explicit_regrant, visual_caller, session_mode) = {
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
                        post_observe: None,
                    };
                    return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                }
            };

            if let Err(err) = guard.session.try_begin_write(epoch, &oid) {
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
                    post_observe: None,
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
                    guard.session.finish_write(epoch, &oid);
                    if was_idle {
                        self.rollback_idle_session_if_same(&mut guard, &caller, epoch);
                    }
                    let replay = launch_result_from_ledger_outcome(other);
                    return IpcResponse::ok(id, serde_json::to_value(replay).unwrap());
                }
                Err(e) => {
                    guard.session.finish_write(epoch, &oid);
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

            guard.session.apply_request_caller_label(
                &caller,
                connection_id,
                parsed.caller_label.as_deref(),
            );
            guard.session.lock_session_mode(
                &caller,
                connection_id,
                parsed.mode,
                has_explicit_scope,
            );
            (
                epoch,
                was_idle,
                guard.session.requires_explicit_regrant(),
                guard.session.visual_caller_label(&caller),
                guard
                    .session
                    .effective_session_mode(&caller, has_explicit_scope),
            )
        };

        self.emit_visual_banner(
            control_epoch,
            visual_caller,
            format!("打开应用：{}", parsed.app.trim()),
            Some(format!("启动或唤醒 {}", parsed.app.trim())),
            session_mode,
            require_explicit_regrant,
            disconnect,
        );
        self.backend.set_glow_state(self.active_glow_state());

        let mut launched =
            self.backend
                .launch_app_for_caller(&parsed, control_epoch, disconnect, &caller.host);
        launched.post_observe = None;
        let disconnected_after_launch = disconnect.is_triggered();
        let (launch_post_observe_target, launch_unknown_pause): (
            Option<(String, u64)>,
            Option<(u64, bool)>,
        ) = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            guard.session.finish_write(control_epoch, &oid);
            let still_connected = !disconnected_after_launch && !disconnect.is_latched();
            let is_submitted_unverified = !launched.ok
                && launched.phase == ActionPhase::Submitted
                && launched.effect == ActionEffect::Unverified;
            let session_still_valid = guard.session.current_epoch() == control_epoch
                && guard.session.state() == SessionState::Active
                && guard.session.is_owner(&caller)
                && !guard.session.is_remote_held()
                && !self.remote_guard.is_active();
            let mut target_for_post_observe = None;
            let mut unknown_pause = None;

            if launched.ok {
                if session_still_valid && still_connected {
                    guard.session.confirm_live_approved(&caller, control_epoch);
                    // Switching/launching an app invalidates prior window snapshots/image caches
                    // while preserving known_window_ids for immediate follow-up focus/observe.
                    guard.last_snapshot_epoch = None;
                    guard.evict_window_images_for_switch();
                    guard.last_observed_window_id = None;
                    let allow_window = launched
                        .window
                        .as_ref()
                        .is_some_and(|w| window_allowed_by_scope(w, &scope));
                    if allow_window {
                        if let Some(win) = launched.window.as_ref() {
                            guard.known_window_ids.insert(win.window_id.clone());
                            if parsed.post_observe != PostObserveMode::None
                                && !self.remote_guard.is_active()
                            {
                                let expected_seq = guard.bump_surface_seq();
                                target_for_post_observe =
                                    Some((win.window_id.clone(), expected_seq));
                            } else if launched.skill_hints.is_empty() {
                                // Do NOT consume `surfaced_skill_hints` on launch when no post_observe
                                // runs so the first real `desktop_observe` inside the window still
                                // receives contextual hints.
                                launched.skill_hints =
                                    guard.skills.recall_hints(&win.app, &win.title, &scope, 2);
                            }
                        }
                    } else {
                        launched.window = None;
                    }
                } else {
                    launched.window = None;
                }
            } else if is_submitted_unverified {
                // Window appeared and passed final identity recheck, but foreground verification did not succeed:
                // invalidate stale window images, register the window_id ONLY if session is still live and
                // within scope, never run post_observe on an unfocused window, and do NOT soft-pause the session.
                if session_still_valid && still_connected {
                    guard.session.confirm_live_approved(&caller, control_epoch);
                    guard.last_snapshot_epoch = None;
                    guard.evict_window_images_for_switch();
                    guard.last_observed_window_id = None;
                    let allow_window = launched
                        .window
                        .as_ref()
                        .is_some_and(|w| window_allowed_by_scope(w, &scope));
                    if allow_window {
                        if let Some(win) = launched.window.as_ref() {
                            guard.known_window_ids.insert(win.window_id.clone());
                        }
                    } else {
                        launched.window = None;
                        launched.code = Some(ErrorCode::ScopeDenied);
                        launched.next = Some(NextHint::FixRequest);
                        launched.message = Some(
                            "应用启动已提交，但实际窗口超出当前受限授权范围，已隐藏窗口信息且不注册句柄；请核对授权范围，切勿切窗或重复启动。".into(),
                        );
                    }
                } else {
                    launched.window = None;
                    launched.phase = ActionPhase::Unknown;
                    launched.effect = ActionEffect::Unverified;
                    launched.code = Some(ErrorCode::OutcomeUnknown);
                    let remote_or_takeover = guard.session.state() == SessionState::UserTakeover
                        || guard.session.is_remote_held()
                        || self.remote_guard.is_active();
                    if remote_or_takeover {
                        launched.owner = if guard.session.is_remote_held()
                            || self.remote_guard.is_active()
                        {
                            None
                        } else {
                            guard.session.public_owner_summary()
                        };
                        launched.next = Some(NextHint::ObserveAfterResume);
                        launched.message = Some(with_interrupt_guidance(
                            "启动窗口提交期间控制权已交还给真人或远控会话，结果待核，切勿切窗或重复启动",
                        ));
                    } else {
                        launched.owner = guard.session.public_owner_summary();
                        launched.next = Some(NextHint::InspectTarget);
                        launched.message = Some(
                            "启动窗口提交后会话或连接已变化，结果待核；请先查 desktop_status(operation_id)，切勿切窗或重复启动。".into(),
                        );
                    }
                }
            } else if launched.code == Some(ErrorCode::UserControl) {
                launched.message = Some(with_interrupt_guidance(
                    launched
                        .message
                        .as_deref()
                        .unwrap_or("桌面控制已交还给真人或远控会话"),
                ));
                if acquired_from_idle && launched.effect == ActionEffect::None {
                    self.rollback_idle_session_if_same(&mut guard, &caller, control_epoch);
                } else {
                    self.mark_takeover_if_same_session(&mut guard, &caller, control_epoch);
                    launched.owner = guard.session.public_owner_summary();
                }
            } else if launched.phase == ActionPhase::Unknown {
                // Atomically transition Active -> Paused inside the SAME critical section as
                // `finish_write(&oid)` so no concurrent caller ever sees an Active/E window
                // with the write slot already released.
                unknown_pause = self.begin_unknown_pause_locked(
                    &mut guard,
                    &caller,
                    control_epoch,
                    still_connected,
                );
                if unknown_pause.is_some() {
                    let pause_note = "（结果待核，请先查 desktop_status(operation_id)，仅原持有人在仍为 paused 且 can_resume=true 时调 desktop_control(action=\"resume\") 后观察，严禁重复执行）";
                    match &mut launched.message {
                        Some(msg) if !msg.is_empty() => {
                            if !msg.contains("can_resume=true") {
                                msg.push_str(pause_note);
                            }
                        }
                        _ => launched.message = Some(format!("启动结果未知{pause_note}")),
                    }
                }
            } else if (acquired_from_idle
                || matches!(
                    launched.code,
                    Some(ErrorCode::UserDeclined | ErrorCode::ApprovalUnavailable)
                ))
                && launched.effect == ActionEffect::None
            {
                self.rollback_idle_session_if_same(&mut guard, &caller, control_epoch);
            }
            if !launched.ok {
                enrich_non_ok_guidance(launched.code, &mut launched.next, &mut launched.message);
            }

            let ledger_evidence = if launched.ok {
                launched.window.as_ref().map(|w| Evidence {
                    check: Some("window_ready".into()),
                    matched: Some(true),
                    verified_prefix_chars: None,
                    note: Some(format!("{}|{}|{}", w.window_id, w.app, w.title)),
                })
            } else if launched.phase == ActionPhase::Submitted
                && launched.effect == ActionEffect::Unverified
            {
                launched.window.as_ref().map(|w| Evidence {
                    check: Some("window_visible_unfocused".into()),
                    matched: Some(false),
                    verified_prefix_chars: None,
                    note: Some(format!("{}|{}|{}", w.window_id, w.app, w.title)),
                })
            } else {
                None
            };
            let ledger_res = ActBatchResult {
                ok: launched.ok,
                operation_id: oid.clone(),
                phase: launched.phase,
                effect: launched.effect,
                completed: usize::from(launched.ok),
                stopped_at: if launched.ok { None } else { Some(1) },
                code: launched.code,
                evidence: ledger_evidence,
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
            (target_for_post_observe, unknown_pause)
        };

        if let Some((paused_epoch, can_soft)) = launch_unknown_pause {
            self.finish_unknown_pause(&caller, control_epoch, paused_epoch, can_soft, disconnect);
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            launched.owner = guard.session.public_owner_summary();
        }

        if let Some((target_win_id, expected_seq)) = launch_post_observe_target {
            if self.wait_for_post_observe_settle(control_epoch, disconnect)
                && self.is_post_observe_slot_still_fresh(
                    &caller,
                    control_epoch,
                    expected_seq,
                    disconnect,
                )
            {
                let obs_req = build_post_observe_request(
                    parsed.post_observe,
                    parsed.scope.clone(),
                    Some(target_win_id.clone()),
                );
                let mut obs = self.backend.observe(&obs_req, control_epoch);
                let disconnected_after_obs = disconnect.is_triggered();
                let mut guard = self.inner.lock().expect("daemon state poisoned");
                self.sync_pending_takeover_locked(&mut guard);
                if obs.ok {
                    let window_matches = obs
                        .window
                        .as_ref()
                        .is_some_and(|w| w.window_id == target_win_id);
                    let still_valid = window_matches
                        && guard.surface_seq == expected_seq
                        && guard.session.current_epoch() == control_epoch
                        && guard.session.state() == SessionState::Active
                        && guard.session.is_owner(&caller)
                        && !self.remote_guard.is_active()
                        && !disconnected_after_obs
                        && !disconnect.is_latched();
                    if still_valid {
                        register_observe_into_inner(&mut guard, control_epoch, &mut obs, &scope);
                        compact_observe_elements_for_budget(
                            &mut obs.elements,
                            &mut obs.truncated,
                            obs_req.detail,
                            true,
                            obs_req.view == ObserveView::Both,
                        );
                        if let Some(snapshot_id) = obs.snapshot_id {
                            launched.post_observe = Some(PostObserveSnapshot {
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
        let has_explicit_scope = req.scope.is_some();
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
        let (control_epoch, resolved_steps, first_target_hint, precheck_session_mode) = {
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
            guard.session.lock_session_mode(
                &caller,
                connection_id,
                req.mode,
                has_explicit_scope,
            );
            let session_mode = guard
                .session
                .effective_session_mode(&caller, has_explicit_scope);
            (epoch, resolved, hint, session_mode)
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
            match self.evaluate_step_policy(
                &req.operation_id,
                1,
                &scope,
                &caller,
                step1,
                precheck_session_mode,
                has_explicit_scope,
            ) {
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
        let (require_explicit_regrant, visual_caller, session_mode) = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);

            if guard.session.current_epoch() != control_epoch
                || guard.session.state() != SessionState::Active
            {
                let (code, next, msg) = self.stale_or_state_error(
                    &guard,
                    &caller,
                    "写入前会话控制代次已变化，已停止未执行的桌面动作，请重新观察。",
                );
                let mut res = batch_error(
                    req.operation_id,
                    if code == ErrorCode::UserControl {
                        ActionPhase::Cancelled
                    } else {
                        ActionPhase::Failed
                    },
                    ActionEffect::None,
                    0,
                    1,
                    code,
                    next,
                    msg,
                    Some(0),
                );
                res.owner = guard.session.public_owner_summary();
                return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
            }

            if let Err(err) = guard.session.try_begin_write(control_epoch, &req.operation_id) {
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
                    guard.session.finish_write(control_epoch, &req.operation_id);
                    return IpcResponse::ok(id, serde_json::to_value(existing).unwrap());
                }
                Err(e) => {
                    guard.session.finish_write(control_epoch, &req.operation_id);
                    return IpcResponse::err(
                        id,
                        ErrorCode::InternalError,
                        format!("Failed to persist operation intent: {e}"),
                    );
                }
            }
            guard.session.apply_request_caller_label(
                &caller,
                connection_id,
                req.caller_label.as_deref(),
            );
            guard.session.lock_session_mode(
                &caller,
                connection_id,
                req.mode,
                has_explicit_scope,
            );
            (
                guard.session.requires_explicit_regrant(),
                guard.session.visual_caller_label(&caller),
                guard
                    .session
                    .effective_session_mode(&caller, has_explicit_scope),
            )
        };

        let first_action_summary = resolved_steps
            .first()
            .map(|s| format!("执行 {}（共 {} 步）", s.action_name(), resolved_steps.len()))
            .unwrap_or_else(|| "执行桌面操作".into());
        self.emit_visual_banner(
            control_epoch,
            visual_caller,
            "执行桌面动作".into(),
            Some(first_action_summary),
            session_mode,
            require_explicit_regrant,
            disconnect,
        );
        self.backend.set_glow_state(self.active_glow_state());

        // 7. Execute steps sequentially, re-validating epoch/refs and live target policy before every step.
        let mut completed = 0usize;
        let mut last_evidence: Option<Evidence> = None;
        let mut final_result: Option<ActBatchResult> = None;
        let mut last_committed_image_id: Option<String> = None;

        for (idx, step) in resolved_steps.iter().enumerate() {
            let step_num = idx + 1;

            // Pre-step lock gate: catch takeover, pause, stop, or epoch bump immediately.
            {
                let mut guard = self.inner.lock().expect("daemon state poisoned");
                self.sync_pending_takeover_locked(&mut guard);
                if guard.session.current_epoch() != control_epoch
                    || guard.session.state() != SessionState::Active
                {
                    let (code, next, msg) = self.stale_or_state_error(
                        &guard,
                        &caller,
                        "步骤执行前会话控制代次已变化，已停止后续动作，请重新观察。",
                    );
                    let mut res = batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Cancelled,
                        partial_or_none(completed),
                        completed,
                        step_num,
                        code,
                        next,
                        msg,
                        Some(1),
                    );
                    res.owner = guard.session.public_owner_summary();
                    final_result = Some(res);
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
            match self.evaluate_step_policy(
                &req.operation_id,
                step_num,
                &scope,
                &caller,
                step,
                session_mode,
                has_explicit_scope,
            ) {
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
                    last_committed_image_id =
                        committed_image_point_id(step).map(str::to_owned);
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
                    last_committed_image_id =
                        committed_image_point_id(step).map(str::to_owned);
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
                        sanitize_occlusion_reason_for_scope(reason, &scope),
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
                    let takeover_owner = {
                        let mut guard = self.inner.lock().expect("daemon state poisoned");
                        self.sync_pending_takeover_locked(&mut guard);
                        self.mark_takeover_if_same_session(&mut guard, &caller, control_epoch);
                        guard.session.public_owner_summary()
                    };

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
                            with_interrupt_guidance("已立刻交还给真人控制"),
                            Some(1),
                        );
                        res.evidence = Some(Evidence {
                            check: None,
                            matched: None,
                            verified_prefix_chars: Some(prefix_len),
                            note: None,
                        });
                        res.owner = takeover_owner;
                        final_result = Some(res);
                    } else {
                        let mut res = batch_error(
                            req.operation_id.clone(),
                            ActionPhase::Unknown,
                            ActionEffect::Unverified,
                            completed,
                            step_num,
                            ErrorCode::OutcomeUnknown,
                            NextHint::InspectTarget,
                            with_interrupt_guidance(
                                "写入中途已交还给真人控制，结果未确认，严禁盲目重打",
                            ),
                            Some(1),
                        );
                        res.owner = takeover_owner;
                        final_result = Some(res);
                    }
                    break;
                }
                StepExecutionOutcome::UnknownInFlight { reason } => {
                    self.handle_unknown_in_flight_pause(&caller, control_epoch, disconnect);
                    let final_owner = {
                        let mut guard = self.inner.lock().expect("daemon state poisoned");
                        self.sync_pending_takeover_locked(&mut guard);
                        guard.session.public_owner_summary()
                    };
                    let mut res = batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Unknown,
                        ActionEffect::Unverified,
                        completed,
                        step_num,
                        ErrorCode::OutcomeUnknown,
                        NextHint::InspectTarget,
                        format!(
                            "{reason}（结果待核，请先查 desktop_status(operation_id)，仅原持有人在仍为 paused 且 can_resume=true 时调 desktop_control(action=\"resume\") 后观察，严禁重复执行）"
                        ),
                        Some(1),
                    );
                    enrich_non_ok_guidance(res.code, &mut res.next, &mut res.message);
                    res.owner = final_owner;
                    final_result = Some(res);
                    break;
                }
                StepExecutionOutcome::InvalidParams { reason } => {
                    final_result = Some(batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Failed,
                        partial_or_none(completed),
                        completed,
                        step_num,
                        ErrorCode::InvalidParams,
                        NextHint::FixRequest,
                        sanitize_occlusion_reason_for_scope(reason, &scope),
                        Some(1),
                    ));
                    break;
                }
                StepExecutionOutcome::Busy { reason } => {
                    final_result = Some(batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Failed,
                        partial_or_none(completed),
                        completed,
                        step_num,
                        ErrorCode::Busy,
                        NextHint::Reobserve,
                        sanitize_occlusion_reason_for_scope(reason, &scope),
                        Some(1),
                    ));
                    break;
                }
                StepExecutionOutcome::FailedNoEffect { reason } => {
                    let mut res = batch_error(
                        req.operation_id.clone(),
                        ActionPhase::Failed,
                        partial_or_none(completed),
                        completed,
                        step_num,
                        ErrorCode::InternalError,
                        NextHint::Reobserve,
                        sanitize_occlusion_reason_for_scope(reason, &scope),
                        Some(1),
                    );
                    enrich_non_ok_guidance(res.code, &mut res.next, &mut res.message);
                    final_result = Some(res);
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

        let disconnected_now = disconnect.is_triggered();
        let (post_observe_expected_seq, post_observe_non_activating_window): (
            Option<u64>,
            Option<String>,
        ) = {
            let mut guard = self.inner.lock().expect("daemon state poisoned");
            self.sync_pending_takeover_locked(&mut guard);
            guard.session.finish_write(control_epoch, &req.operation_id);
            if !disconnected_now
                && !disconnect.is_latched()
                && (result.ok
                    || result.phase == ActionPhase::Submitted
                    || result.code == Some(ErrorCode::ValueMismatch))
            {
                guard.session.confirm_live_approved(&caller, control_epoch);
            }
            let stripped = result.without_post_observe();
            if let Err(err) = guard.ledger.record_outcome(&caller, &stripped) {
                eprintln!(
                    "[aerodesk daemon] error: failed to persist outcome for '{}': {err}",
                    req.operation_id
                );
            }
            let can_run = should_run_post_observe(req.post_observe, &result, &resolved_steps)
                && guard.session.current_epoch() == control_epoch
                && guard.session.state() == SessionState::Active
                && guard.session.is_owner(&caller)
                && !self.remote_guard.is_active()
                && !disconnected_now
                && !disconnect.is_latched();
            if can_run {
                let non_act_win = last_committed_image_id.as_deref().and_then(|img_id| {
                    guard
                        .images
                        .non_activating_window_for_image(img_id, control_epoch)
                });
                (Some(guard.bump_surface_seq()), non_act_win)
            } else {
                guard.bump_surface_seq();
                (None, None)
            }
        };

        if let Some(expected_seq) = post_observe_expected_seq {
            let needs_settle = result.code != Some(ErrorCode::ValueMismatch)
                && (completed > 0 || result.phase == ActionPhase::Submitted)
                && should_settle_before_post_observe(&resolved_steps, &result, req.post_observe);
            let proceed_observe = !needs_settle
                || self.wait_for_post_observe_settle(control_epoch, disconnect);
            if proceed_observe
                && self.is_post_observe_slot_still_fresh(
                    &caller,
                    control_epoch,
                    expected_seq,
                    disconnect,
                )
            {
                let obs_req = build_post_observe_request(
                    req.post_observe,
                    req.scope.clone(),
                    post_observe_non_activating_window.clone(),
                );
                let mut obs = self.backend.observe(&obs_req, control_epoch);
                let disconnected_after_obs = disconnect.is_triggered();
                let mut guard = self.inner.lock().expect("daemon state poisoned");
                self.sync_pending_takeover_locked(&mut guard);
                let session_ok = guard.surface_seq == expected_seq
                    && guard.session.current_epoch() == control_epoch
                    && guard.session.state() == SessionState::Active
                    && guard.session.is_owner(&caller)
                    && !self.remote_guard.is_active()
                    && !disconnected_after_obs
                    && !disconnect.is_latched();
                if obs.ok {
                    let window_matches = match post_observe_non_activating_window.as_deref() {
                        Some(target_win) => {
                            obs.window.as_ref().is_some_and(|w| w.window_id == target_win)
                        }
                        None => true,
                    };
                    if session_ok && window_matches {
                        register_observe_into_inner(&mut guard, control_epoch, &mut obs, &scope);
                        compact_observe_elements_for_budget(
                            &mut obs.elements,
                            &mut obs.truncated,
                            obs_req.detail,
                            true,
                            obs_req.view == ObserveView::Both,
                        );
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
                    } else if session_ok && post_observe_non_activating_window.is_some() {
                        append_non_activating_missing_note(&mut result.message);
                    }
                } else if obs.code == Some(ErrorCode::UserControl) {
                    self.mark_takeover_if_same_session(&mut guard, &caller, control_epoch);
                } else if session_ok && post_observe_non_activating_window.is_some() {
                    append_non_activating_missing_note(&mut result.message);
                }
            }
        }

        IpcResponse::ok(id, serde_json::to_value(result).unwrap())
    }

    fn is_post_observe_slot_still_fresh(
        &self,
        caller: &CallerCard,
        control_epoch: u64,
        expected_seq: u64,
        disconnect: &DisconnectSignal,
    ) -> bool {
        if self.remote_guard.is_active() || disconnect.is_triggered() {
            return false;
        }
        let mut guard = self.inner.lock().expect("daemon state poisoned");
        self.sync_pending_takeover_locked(&mut guard);
        guard.surface_seq == expected_seq
            && guard.session.current_epoch() == control_epoch
            && guard.session.state() == SessionState::Active
            && guard.session.is_owner(caller)
            && !self.remote_guard.is_active()
            && !disconnect.is_latched()
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_step_policy(
        &self,
        operation_id: &str,
        step_num: usize,
        scope: &AuthorizationScope,
        caller: &CallerCard,
        step: &ResolvedActStep,
        session_mode: SessionMode,
        has_explicit_scope: bool,
    ) -> PolicyDecision {
        let info = match self.backend.inspect_step_checked(step) {
            TargetInspection::Target(info) => Some(info),
            TargetInspection::NotApplicable => None,
            TargetInspection::Unavailable { code, next, reason } => {
                return PolicyDecision::Deny {
                    code,
                    next,
                    reason: sanitize_occlusion_reason_for_scope(reason, scope),
                };
            }
        };
        let decision = self.policy.evaluate_step_for_caller_in_mode(
            operation_id,
            step_num,
            scope,
            &caller.host,
            step,
            info.as_ref(),
            session_mode,
            has_explicit_scope,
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
        connection_id: Option<u64>,
        disconnect: &DisconnectSignal,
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
                eprintln!(
                    "[aerodesk daemon] remote_hold engaged via control pipe (epoch={epoch}): {}",
                    reason.as_deref().unwrap_or("explicit_remote_hold")
                );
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

        enum ControlOpResult {
            Epoch(u64),
            Resume(ResumeOutcome),
        }

        let disconnected_before = disconnect.is_triggered();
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
                ControlAction::Pause => guard.session.pause(&caller).map(ControlOpResult::Epoch),
                ControlAction::Resume => guard
                    .session
                    .resume_paused(
                        &caller,
                        connection_id,
                        disconnected_before || disconnect.is_latched(),
                    )
                    .map(ControlOpResult::Resume),
                ControlAction::Stop | ControlAction::Release => {
                    guard.session.release(&caller).map(ControlOpResult::Epoch)
                }
                ControlAction::RemoteHold | ControlAction::RemoteRelease => unreachable!(),
            };
            match &op_res {
                Ok(ControlOpResult::Resume(ResumeOutcome::AlreadyActive(_))) => {
                    // Repeated resume on an already-active live connection keeps existing refs/glow intact.
                }
                Ok(_) => {
                    guard.clear_ephemeral_refs();
                }
                Err(_) => {}
            }
            (
                op_res,
                prev_epoch_if_normal_release,
                guard.session.state(),
                guard.session.current_epoch(),
            )
        };

        match op_res {
            Ok(outcome) => {
                let epoch = match (req.action, outcome) {
                    (ControlAction::Release, ControlOpResult::Epoch(epoch)) => {
                        if let Some(released_epoch) = prev_epoch_for_visual_release {
                            self.backend.mark_visual_release(released_epoch);
                        }
                        self.backend.emergency_stop_and_release_keys(epoch);
                        self.backend.set_glow_state(GlowVisualState::Hidden);
                        epoch
                    }
                    (ControlAction::Pause | ControlAction::Stop, ControlOpResult::Epoch(epoch)) => {
                        self.backend.emergency_stop_and_release_keys(epoch);
                        self.backend.set_glow_state(GlowVisualState::Hidden);
                        epoch
                    }
                    (
                        ControlAction::Resume,
                        ControlOpResult::Resume(ResumeOutcome::AlreadyActive(epoch)),
                    ) => epoch,
                    (
                        ControlAction::Resume,
                        ControlOpResult::Resume(ResumeOutcome::SoftRebind {
                            prev_epoch,
                            new_epoch,
                        }),
                    ) => {
                        let rebound = !disconnect.is_triggered()
                            && self.backend.rebind_epoch(prev_epoch, new_epoch);
                        let disconnected_after = disconnect.is_triggered();
                        let still_clean = if rebound && !disconnected_after {
                            let mut guard = self.inner.lock().expect("daemon state poisoned");
                            self.sync_pending_takeover_locked(&mut guard);
                            guard.session.current_epoch() == new_epoch
                                && guard.session.state() == SessionState::Active
                                && guard.session.is_owner(&caller)
                                && !disconnect.is_latched()
                        } else {
                            false
                        };
                        if !still_clean {
                            let (abort_epoch_opt, final_ep, final_st, owner_summary) = {
                                let mut guard = self.inner.lock().expect("daemon state poisoned");
                                self.sync_pending_takeover_locked(&mut guard);
                                let ab =
                                    guard.session.abort_failed_resume_rebind(&caller, new_epoch);
                                (
                                    ab,
                                    guard.session.current_epoch(),
                                    guard.session.state(),
                                    guard.session.public_owner_summary(),
                                )
                            };
                            if let Some(abort_epoch) = abort_epoch_opt {
                                self.backend.emergency_stop_and_release_keys(abort_epoch);
                                self.backend.set_glow_state(GlowVisualState::Hidden);
                            }
                            let (code, next, message) = if final_st == SessionState::UserTakeover {
                                (
                                    ErrorCode::UserControl,
                                    NextHint::HandoffToUser,
                                    with_interrupt_guidance("恢复期间桌面控制已交还给真人"),
                                )
                            } else if abort_epoch_opt.is_some() {
                                (
                                    ErrorCode::InternalError,
                                    NextHint::Reobserve,
                                    with_monitor_fault_guidance(
                                        "原会话监视或提示已失效（非真人接管），已安全停止并切断旧票，无法原位恢复；请先调 desktop_control(action=\"release\") 释放后再重新开启",
                                    ),
                                )
                            } else {
                                (
                                    ErrorCode::StaleRef,
                                    NextHint::Reobserve,
                                    "恢复期间原会话已结束或控制代次已变化（非真人接管），请按需重新观察开启。".into(),
                                )
                            };
                            let res = ControlResult {
                                ok: false,
                                action: req.action,
                                state: final_st.as_str().into(),
                                control_epoch: final_ep,
                                code: Some(code),
                                message: Some(message),
                                next: Some(next),
                                owner: owner_summary,
                            };
                            return IpcResponse::ok(id, serde_json::to_value(res).unwrap());
                        }
                        new_epoch
                    }
                    (
                        ControlAction::Resume,
                        ControlOpResult::Resume(ResumeOutcome::StandardResume(new_epoch)),
                    ) => {
                        // Standard resume (non-soft-rebind) tears down any old visual/guard presence cleanly
                        // so no stale pre-authorization or active glow leaks across pause/resume.
                        self.backend.emergency_stop_and_release_keys(new_epoch);
                        self.backend.set_glow_state(GlowVisualState::Hidden);
                        new_epoch
                    }
                    _ => unreachable!(),
                };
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

fn committed_image_point_id(step: &ResolvedActStep) -> Option<&str> {
    match step {
        ResolvedActStep::Click {
            target: ResolvedTarget::ScreenPoint(pt),
            ..
        }
        | ResolvedActStep::Scroll {
            target: Some(ResolvedTarget::ScreenPoint(pt)),
            ..
        } => Some(pt.image_id.as_str()),
        _ => None,
    }
}

fn sanitize_occlusion_reason_for_scope(reason: String, scope: &AuthorizationScope) -> String {
    let restrict_titles = matches!(scope, AuthorizationScope::ReadOnly)
        || matches!(
            scope,
            AuthorizationScope::Restricted { allowed_apps, .. } if !allowed_apps.is_empty()
        );
    if !restrict_titles {
        return reason;
    }
    const MARKER: &str = "当前点位被「";
    const GENERIC: &str = "当前点位被其它窗口遮挡，请在授权范围核对。";
    if let Some(idx) = reason.find(MARKER) {
        let mut out = reason[..idx].to_string();
        out.push_str(GENERIC);
        out
    } else {
        reason
    }
}

fn append_non_activating_missing_note(message: &mut Option<String>) {
    const NOTE: &str = "未再观察到目标窗，请调 desktop_windows 确认";
    match message {
        Some(existing) if !existing.is_empty() => {
            if !existing.contains(NOTE) {
                existing.push('；');
                existing.push_str(NOTE);
            }
        }
        _ => *message = Some(NOTE.to_string()),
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

fn window_allowed_by_scope(win: &WindowSummary, scope: &AuthorizationScope) -> bool {
    match scope {
        AuthorizationScope::ReadOnly => false,
        AuthorizationScope::Restricted {
            allow_write,
            allowed_apps,
            ..
        } => {
            if !allow_write {
                return false;
            }
            if allowed_apps.is_empty() {
                return true;
            }
            let win_app = aerodesk_protocol::normalize_executable_name(&win.app);
            allowed_apps
                .iter()
                .any(|a| aerodesk_protocol::normalize_executable_name(a) == win_app)
        }
        AuthorizationScope::FullDesktopBlacklist { .. } => true,
    }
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
    guard.bump_surface_seq();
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
            let non_act_win = observed
                .window
                .as_ref()
                .filter(|w| w.non_activating)
                .map(|w| w.window_id.clone());
            guard
                .images
                .register_with_window(snap_id, control_epoch, img, non_act_win);
            let win_key = win_id_opt.clone().unwrap_or_default();
            guard
                .recent_image_snapshots
                .retain(|m| m.epoch == control_epoch && m.window_id == win_key && m.snapshot_id != *snap_id);
            while guard.recent_image_snapshots.len() >= MAX_RECENT_IMAGE_SNAPSHOTS {
                guard.recent_image_snapshots.pop_front();
            }
            guard.recent_image_snapshots.push_back(FrameMeta {
                snapshot_id: snap_id.clone(),
                epoch: control_epoch,
                window_id: win_key,
                image_id: img.image_id.clone(),
                width: img.width,
                height: img.height,
                scale: img.scale,
                zoom_count: 0,
            });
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

fn validate_zoom_region_against_frame(
    snapshot_id: &str,
    region: [i32; 4],
    frame: &FrameMeta,
) -> Option<String> {
    let fw = i64::from(frame.width);
    let fh = i64::from(frame.height);
    if fw <= 0 || fh <= 0 {
        return None;
    }
    let [left, top, w, h] = region.map(i64::from);
    if left >= 0 && top >= 0 && left + w <= fw && top + h <= fh {
        return None;
    }
    let range_hint = if w <= fw && h <= fh {
        format!(
            "该宽高 {w}x{h} 的合法左上角须在 x=0..{}、y=0..{}",
            fw - w,
            fh - h
        )
    } else {
        format!("请先将裁切宽高缩小至不超过 {fw}x{fh}")
    };
    let [sx, sy] = frame.scale;
    let scale_hint = if (sx - 1.0).abs() > 0.05
        && sx.is_finite()
        && sy.is_finite()
        && sx > 0.0
        && sy > 0.0
        && left >= 0
        && top >= 0
        && (left + w) as f64 <= (fw as f64 * sx + 4.0)
        && (top + h) as f64 <= (fh as f64 * sy + 4.0)
    {
        format!(
            "；疑似误传屏幕物理 bounds（缩放 {:.2}x，折算图坐标约 [{},{},{},{}]）",
            sx,
            (left as f64 / sx).round() as i64,
            (top as f64 / sy).round() as i64,
            ((w as f64 / sx).round() as i64).max(1),
            ((h as f64 / sy).round() as i64).max(1),
        )
    } else if (fw < 1000 || fh < 1000) && left >= 0 && top >= 0 && left + w <= 1000 && top + h <= 1000 {
        "；勿用 0..1000 归一化坐标".to_string()
    } else {
        String::new()
    };
    Some(format!(
        "invalid_params: region [{left},{top},{w},{h}] 超出快照 `{snapshot_id}` 概览图范围 0..{fw} x 0..{fh}（{range_hint}{scale_hint}；请用概览图像素勿乘 scale，整页字小请提高 max_edge 重观）"
    ))
}

fn build_post_observe_request(
    mode: PostObserveMode,
    scope: Option<AuthorizationScope>,
    window_id: Option<String>,
) -> ObserveRequest {
    let (view, detail, max_edge) = match mode {
        // Leave `max_edge: None` for Both and pass `DetailLevel::Normal` so Win32 samples up to 16
        // items and chooses the default 960px combined overview without shadowing explicit max_edge.
        PostObserveMode::Both => (ObserveView::Both, DetailLevel::Normal, None),
        PostObserveMode::Image => (ObserveView::Image, DetailLevel::Normal, Some(960)),
        PostObserveMode::None | PostObserveMode::Auto | PostObserveMode::Tree => {
            (ObserveView::Tree, DetailLevel::Brief, Some(960))
        }
    };
    ObserveRequest {
        view,
        window_id,
        detail,
        max_edge,
        scope,
        ..Default::default()
    }
}

fn collapse_display_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_ws = false;
    for ch in input.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

fn ellipsize_middle_utf8(input: &str, max_bytes: usize) -> String {
    const ELLIPSIS: &str = "…";
    if input.len() <= max_bytes || max_bytes <= ELLIPSIS.len() + 2 {
        return input.to_string();
    }
    let avail = max_bytes - ELLIPSIS.len();
    let head_budget = avail / 2;
    let tail_budget = avail - head_budget;

    let mut head_end = 0;
    for (idx, ch) in input.char_indices() {
        let next = idx + ch.len_utf8();
        if next > head_budget {
            break;
        }
        head_end = next;
    }

    let mut tail_start = input.len();
    for (idx, ch) in input.char_indices().rev() {
        let span = input.len() - idx;
        if span > tail_budget {
            break;
        }
        if idx < head_end {
            break;
        }
        tail_start = idx;
        let _ = ch;
    }

    if head_end == 0 || tail_start >= input.len() || head_end >= tail_start {
        return input.to_string();
    }
    let mut out = String::with_capacity(head_end + ELLIPSIS.len() + (input.len() - tail_start));
    out.push_str(&input[..head_end]);
    out.push_str(ELLIPSIS);
    out.push_str(&input[tail_start..]);
    out
}

fn is_protected_address_bar(el: &UiElementSummary) -> bool {
    el.editable && is_verified_address_bar_name(&el.name)
}

fn is_protected_heading(el: &UiElementSummary) -> bool {
    el.role.eq_ignore_ascii_case("Heading")
        || el
            .aria_role
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case("heading"))
}

/// Compacts model-facing `elements` ONLY AFTER full-fidelity URL extraction, hint recall, and snapshot
/// registration have completed.
/// - Preserves address bar names/values and primary conversation heading verbatim.
/// - Never folds whitespace or drops `value_preview` on `editable` controls (preserving empty `Some("")`,
///   whitespace-only drafts `Some("   ")`, and values identical to the field label).
/// - Detects name collisions against ORIGINAL raw names (so `"a  b"` and `"a b"` never collide).
/// - Bounds protected anchors (first address bar, first focused control, first heading) and packs
///   duplicate-name non-protected sibling groups atomically in pairs within budget (never fabricating
///   fake uniqueness by leaving a single non-protected survivor, and never silently exceeding budget).
/// - Honestly marks `truncated = true` whenever any preview, anchor overflow, or trailing element is trimmed.
fn compact_observe_elements_for_budget(
    elements: &mut Vec<UiElementSummary>,
    truncated: &mut bool,
    detail: DetailLevel,
    is_post_observe: bool,
    is_both: bool,
) {
    if elements.is_empty() {
        return;
    }
    let (byte_budget, max_items) = if is_post_observe {
        if is_both {
            (2_048usize, 16usize)
        } else {
            (1_152usize, 8usize)
        }
    } else {
        match (detail, is_both) {
            (DetailLevel::Brief, _) => (1_280usize, 8usize),
            (DetailLevel::Normal, true) => (2_560usize, 16usize),
            (DetailLevel::Normal, false) => (2_560usize, 32usize),
            (DetailLevel::Full, _) => (6_400usize, 80usize),
        }
    };

    // 1. Compute candidate shortened names while checking collisions against ORIGINAL raw names
    //    (catching whitespace-only differences such as `"a  b"` vs `"a b"` as well as shared-affix names).
    let raw_names: Vec<String> = elements.iter().map(|el| el.name.clone()).collect();
    let mut candidate_names: Vec<String> = Vec::with_capacity(elements.len());
    let mut cand_to_raws: HashMap<String, HashSet<String>> = HashMap::new();

    for (idx, el) in elements.iter().enumerate() {
        let keep_verbatim = is_protected_address_bar(el) || is_protected_heading(el);
        let cand = if keep_verbatim {
            raw_names[idx].clone()
        } else {
            let folded = collapse_display_whitespace(&raw_names[idx]);
            let limit = if el.focused { 192 } else { 96 };
            if folded.len() <= limit {
                folded
            } else {
                ellipsize_middle_utf8(&folded, limit)
            }
        };
        cand_to_raws
            .entry(cand.clone())
            .or_default()
            .insert(raw_names[idx].clone());
        candidate_names.push(cand);
    }

    for (idx, el) in elements.iter_mut().enumerate() {
        let keep_verbatim = is_protected_address_bar(el) || is_protected_heading(el);
        let cand = &candidate_names[idx];
        let collides = cand_to_raws.get(cand).is_some_and(|set| set.len() > 1);
        let final_name = if keep_verbatim || collides {
            raw_names[idx].clone()
        } else {
            cand.clone()
        };
        if !keep_verbatim && !collides && final_name.contains('…') && final_name != raw_names[idx] {
            *truncated = true;
        }
        el.name = final_name;

        if !is_protected_address_bar(el) {
            if el.editable {
                // Editable controls: NEVER fold whitespace and NEVER drop value_preview when equal to name
                // (preserving `Some("")`, whitespace-only drafts `Some("   ")`, and label-matching drafts).
                // Only middle-ellipsize genuinely oversized previews and honestly mark `truncated = true`.
                if let Some(vp) = el.value_preview.as_mut() {
                    let vp_limit = if el.focused { 96 } else { 64 };
                    if vp.len() > vp_limit {
                        *vp = ellipsize_middle_utf8(vp, vp_limit);
                        *truncated = true;
                    }
                }
            } else if let Some(vp) = el.value_preview.as_mut() {
                let vp_folded = collapse_display_whitespace(vp);
                if !vp_folded.is_empty() && vp_folded == el.name {
                    el.value_preview = None;
                } else {
                    let vp_limit = if el.focused { 96 } else { 64 };
                    if vp_folded.len() > vp_limit {
                        *vp = ellipsize_middle_utf8(&vp_folded, vp_limit);
                        *truncated = true;
                    } else {
                        *vp = vp_folded;
                    }
                }
            }
        }
    }

    // 2. Pack elements by real UTF-8 JSON byte cost.
    let item_bytes: Vec<usize> = elements
        .iter()
        .map(|el| serde_json::to_vec(el).map(|v| v.len() + 1).unwrap_or(160))
        .collect();
    let array_overhead = 1usize;
    let total_bytes = array_overhead + item_bytes.iter().sum::<usize>();
    if total_bytes <= byte_budget && elements.len() <= max_items {
        return;
    }

    // Build final display-name sibling groups so we never turn a >=2 duplicate-name group
    // into a fake-unique single non-protected survivor.
    let mut name_groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, el) in elements.iter().enumerate() {
        if !el.name.is_empty() {
            name_groups.entry(el.name.clone()).or_default().push(idx);
        }
    }

    let mut chosen = vec![false; elements.len()];
    let mut used_bytes = array_overhead;
    let mut used_count = 0usize;

    // Pass A: Bound protected anchors to at most one primary address bar, one focused control,
    // and one primary heading (preventing unbounded anchor lists from blowing up the budget).
    // Additional headings/controls still compete normally in Pass B.
    let mut kept_addr = false;
    let mut kept_focused = false;
    let mut kept_heading = false;
    for (idx, el) in elements.iter().enumerate() {
        let pick_addr = !kept_addr && is_protected_address_bar(el);
        let pick_focused = !kept_focused && el.focused;
        let pick_heading = !kept_heading && is_protected_heading(el);
        if pick_addr || pick_focused || pick_heading {
            chosen[idx] = true;
            used_bytes += item_bytes[idx];
            used_count += 1;
            if is_protected_address_bar(el) {
                kept_addr = true;
            }
            if el.focused {
                kept_focused = true;
            }
            if is_protected_heading(el) {
                kept_heading = true;
            }
        }
    }
    if used_bytes > byte_budget {
        // Oversized core anchor(s) are preserved honestly rather than dropped silently,
        // and `truncated` is forced true to signal that remaining items were omitted.
        *truncated = true;
    }

    // If a protected anchor selected in Pass A belongs to a duplicate-name group (>= 2),
    // try to fit one sibling within the remaining budget so ambiguity stays visible.
    let mut group_chosen_counts: HashMap<String, usize> = HashMap::new();
    for (idx, is_chosen) in chosen.iter().enumerate() {
        if *is_chosen && !elements[idx].name.is_empty() {
            *group_chosen_counts.entry(elements[idx].name.clone()).or_insert(0) += 1;
        }
    }
    for (name, indices) in &name_groups {
        if indices.len() >= 2 && group_chosen_counts.get(name).copied().unwrap_or(0) == 1 {
            if let Some(&sib_idx) = indices.iter().find(|&&i| !chosen[i]) {
                let cost = item_bytes[sib_idx];
                if used_count < max_items && used_bytes + cost <= byte_budget {
                    chosen[sib_idx] = true;
                    used_bytes += cost;
                    used_count += 1;
                    *group_chosen_counts.entry(name.clone()).or_insert(0) += 1;
                } else {
                    *truncated = true;
                }
            }
        }
    }

    // Pass B: Pack remaining elements strictly within `(byte_budget, max_items)` in priority order.
    // Non-protected duplicate-name groups with 0 chosen members are admitted atomically as a pair (>= 2)
    // or skipped together so truncation never fabricates a fake-unique single survivor.
    let mut skipped_dup_groups: HashSet<String> = HashSet::new();
    for idx in 0..elements.len() {
        if chosen[idx] {
            continue;
        }
        let name = &elements[idx].name;
        let is_dup_group = !name.is_empty()
            && name_groups.get(name).is_some_and(|g| g.len() >= 2);
        if is_dup_group {
            let already = group_chosen_counts.get(name).copied().unwrap_or(0);
            if already == 0 {
                if skipped_dup_groups.contains(name) {
                    continue;
                }
                let siblings = &name_groups[name];
                let unchosen: Vec<usize> = siblings.iter().copied().filter(|&i| !chosen[i]).collect();
                if unchosen.len() >= 2 {
                    let i1 = unchosen[0];
                    let i2 = unchosen[1];
                    let pair_cost = item_bytes[i1] + item_bytes[i2];
                    if used_count + 2 <= max_items && used_bytes + pair_cost <= byte_budget {
                        chosen[i1] = true;
                        chosen[i2] = true;
                        used_bytes += pair_cost;
                        used_count += 2;
                        *group_chosen_counts.entry(name.clone()).or_insert(0) += 2;
                    } else {
                        skipped_dup_groups.insert(name.clone());
                        *truncated = true;
                    }
                }
                continue;
            }
        }

        let cost = item_bytes[idx];
        if used_count < max_items && used_bytes + cost <= byte_budget {
            chosen[idx] = true;
            used_bytes += cost;
            used_count += 1;
            if !name.is_empty() {
                *group_chosen_counts.entry(name.clone()).or_insert(0) += 1;
            }
        }
    }

    if chosen.iter().any(|c| !*c) {
        *truncated = true;
    }
    let mut kept = Vec::with_capacity(elements.len());
    for (idx, el) in elements.drain(..).enumerate() {
        if chosen[idx] {
            kept.push(el);
        }
    }
    *elements = kept;
}

/// Keeps `desktop_windows` tray listings compact after all items have been registered in daemon state,
/// returning `(total_matched, omitted_count)` so callers are NEVER left with silent truncation:
/// - Non-empty `query`: preserves exact `item_id` lookup and Unicode case-insensitive name/app match, capped at 8.
/// - Empty `query`: prioritizes bound/wakeable tray items ahead of unbound system icons, capped at 10.
fn compact_tray_items_for_budget(
    tray_items: &mut Vec<ShellTrayItem>,
    query: Option<&str>,
) -> (u32, u32) {
    if tray_items.is_empty() {
        return (0, 0);
    }
    let raw_q = query.map(str::trim).unwrap_or_default();
    let q = raw_q.to_lowercase();
    if !q.is_empty() {
        tray_items.retain(|item| {
            item.item_id == raw_q
                || item.item_id.to_lowercase() == q
                || item.name.to_lowercase().contains(&q)
                || item
                    .app
                    .as_deref()
                    .is_some_and(|a| a.to_lowercase().contains(&q))
        });
        let total = tray_items.len() as u32;
        tray_items.sort_by_key(|item| {
            let bound = item.wakeable || item.app.is_some() || item.hidden_window_id.is_some();
            if bound { 0u8 } else { 1u8 }
        });
        const QUERY_CAP: usize = 8;
        let omitted = tray_items.len().saturating_sub(QUERY_CAP) as u32;
        tray_items.truncate(QUERY_CAP);
        (total, omitted)
    } else {
        let total = tray_items.len() as u32;
        const UNFILTERED_CAP: usize = 10;
        let omitted = tray_items.len().saturating_sub(UNFILTERED_CAP) as u32;
        if tray_items.len() > UNFILTERED_CAP {
            tray_items.sort_by_key(|item| {
                let bound = item.wakeable || item.app.is_some() || item.hidden_window_id.is_some();
                if bound { 0u8 } else { 1u8 }
            });
            tray_items.truncate(UNFILTERED_CAP);
        }
        (total, omitted)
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
        PostObserveMode::Tree | PostObserveMode::Image | PostObserveMode::Both => true,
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
    mode: PostObserveMode,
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
    if mode == PostObserveMode::Both
        && matches!(
            last_executed,
            Some(ResolvedActStep::TypeText { .. } | ResolvedActStep::SetValue { .. })
        )
    {
        return true;
    }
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
            post_observe: None,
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

fn step_conditions(step: &ActStep) -> (Option<&BeforeCondition>, Option<&ExpectCondition>) {
    match step {
        ActStep::TypeText { before, expect, .. }
        | ActStep::Click { before, expect, .. }
        | ActStep::Hotkey { before, expect, .. }
        | ActStep::Scroll { before, expect, .. }
        | ActStep::Drag { before, expect, .. }
        | ActStep::Invoke { before, expect, .. }
        | ActStep::SetValue { before, expect, .. }
        | ActStep::Select { before, expect, .. } => (before.as_ref(), expect.as_ref()),
        ActStep::Focus { expect, .. } => (None, expect.as_ref()),
    }
}

fn is_shell_pseudo_window_id(id: &str) -> bool {
    id.starts_with("tray:")
        || id.starts_with("tray_overflow:")
        || id.starts_with("taskbar:")
}

fn is_plausible_window_id_shape(id: &str) -> bool {
    let Some(rest) = id.strip_prefix('w') else {
        return false;
    };
    if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    let mut buf = [""; 8];
    let mut len = 0usize;
    for part in rest.split('-').take(8) {
        buf[len] = part;
        len += 1;
    }
    let is_hex = |s: &str| !s.is_empty() && s.bytes().all(|ch| ch.is_ascii_hexdigit());
    match &buf[..len] {
        [a, b, c] => is_hex(a) && is_hex(b) && is_hex(c),
        [a, b, c, d, e] => is_hex(a) && is_hex(b) && is_hex(c) && is_hex(d) && is_hex(e),
        [a, b, c, d, e, h, s] => {
            is_hex(a)
                && is_hex(b)
                && is_hex(c)
                && is_hex(d)
                && is_hex(e)
                && h.strip_prefix('h').is_some_and(is_hex)
                && is_hex(s)
        }
        _ => false,
    }
}

fn validate_window_focused_static(field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() || value.trim() != value {
        return Err(format!(
            "{field} 必须是非空且不含首尾空白的 window_id（如 desktop_windows/desktop_observe 返回的 w...），不要填窗口标题。"
        ));
    }
    if is_shell_pseudo_window_id(value) {
        return Err(format!(
            "{field} 不接受托盘或任务栏项编号作为焦点窗口条件；请填真实窗口 window_id 或省略该条件。"
        ));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "{field} 不是合法的 window_id（只接受 desktop_windows/desktop_observe 返回的 window_id，不要填中文或带空格的窗口标题，或省略该条件）。"
        ));
    }
    Ok(())
}

fn validate_window_focused_epoch(
    field: &str,
    value: &str,
    guard: &DaemonInner,
) -> Result<(), (ErrorCode, NextHint, String)> {
    if !is_shell_pseudo_window_id(value) && guard.known_window_ids.contains(value) {
        return Ok(());
    }
    if is_plausible_window_id_shape(value) {
        Err((
            ErrorCode::StaleRef,
            NextHint::Reobserve,
            format!(
                "{field} 中的 window_id 不在当前控制代次的已知窗口中；请先调用 desktop_windows 或 desktop_observe 刷新窗口编号，未执行任何操作。"
            ),
        ))
    } else {
        Err((
            ErrorCode::InvalidParams,
            NextHint::FixRequest,
            format!(
                "{field} 不是已知的 window_id（请填 desktop_windows/desktop_observe 返回的 window_id，不要填窗口标题或应用名，或省略该条件），未执行任何操作。"
            ),
        ))
    }
}

fn validate_step_static(step: &ActStep) -> Result<(), String> {
    let (before, expect) = step_conditions(step);
    if let Some(value) = before.and_then(|c| c.window_focused.as_deref()) {
        validate_window_focused_static("before.window_focused", value)?;
    }
    if let Some(value) = expect.and_then(|c| c.window_focused.as_deref()) {
        validate_window_focused_static("expect.window_focused", value)?;
    }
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
                            "托盘项 '{window_id}'（{tray_name}）未绑定到唯一运行进程，无法直接 focus；请先调 desktop_windows(query=\"{tray_name}\") 核实目标窗口或改用 desktop_launch_app。"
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
    let (before_cond, expect_cond) = step_conditions(step);
    if let Some(value) = before_cond.and_then(|c| c.window_focused.as_deref()) {
        validate_window_focused_epoch("before.window_focused", value, guard)?;
    }
    if let Some(value) = expect_cond.and_then(|c| c.window_focused.as_deref()) {
        validate_window_focused_epoch("expect.window_focused", value, guard)?;
    }
    match step {
        ActStep::TypeText {
            target,
            text,
            before,
            expect,
        } => {
            let resolved_target = resolve_target_against_epoch(target, guard, epoch)?;
            if !matches!(resolved_target, ResolvedTarget::Element(_)) {
                return Err((
                    ErrorCode::InvalidParams,
                    NextHint::FixRequest,
                    "type_text 仅支持元素 ref 目标，请先观察并选择可编辑输入框的 @ref。".into(),
                ));
            }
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
            if matches!(resolved_target, ResolvedTarget::ScreenPoint(_)) {
                if *prefer_control {
                    return Err((
                        ErrorCode::InvalidParams,
                        NextHint::FixRequest,
                        "prefer_control 仅适用于元素 ref；像素坐标点击请去掉 prefer_control 或改用元素 ref。"
                            .into(),
                    ));
                }
                if before.as_ref().is_some_and(|b| b.element_selected.is_some())
                    || expect.as_ref().is_some_and(|e| e.element_selected.is_some())
                {
                    return Err((
                        ErrorCode::InvalidParams,
                        NextHint::FixRequest,
                        "像素坐标目标不支持 element_selected 条件，请改用元素 ref 或移除该条件。"
                            .into(),
                    ));
                }
            }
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
    let (before_cond, expect_cond) = match step {
        ResolvedActStep::TypeText { before, expect, .. }
        | ResolvedActStep::Click { before, expect, .. }
        | ResolvedActStep::Hotkey { before, expect, .. }
        | ResolvedActStep::Scroll { before, expect, .. }
        | ResolvedActStep::Drag { before, expect, .. }
        | ResolvedActStep::Invoke { before, expect, .. }
        | ResolvedActStep::SetValue { before, expect, .. }
        | ResolvedActStep::Select { before, expect, .. } => (before.as_ref(), expect.as_ref()),
        ResolvedActStep::Focus { expect, .. } => (None, expect.as_ref()),
    };
    if let Some(value) = before_cond.and_then(|c| c.window_focused.as_deref()) {
        validate_window_focused_epoch("before.window_focused", value, guard)?;
    }
    if let Some(value) = expect_cond.and_then(|c| c.window_focused.as_deref()) {
        validate_window_focused_epoch("expect.window_focused", value, guard)?;
    }
    Ok(())
}

fn enrich_non_ok_guidance(
    code: Option<ErrorCode>,
    next: &mut Option<NextHint>,
    message: &mut Option<String>,
) {
    match code {
        Some(ErrorCode::ApprovalUnavailable) => {
            let base = message
                .as_deref()
                .unwrap_or("开跑确认提示未能就绪或等待超时");
            *message = Some(with_approval_unavailable_guidance(base));
        }
        Some(ErrorCode::UserDeclined) => {
            let base = message
                .as_deref()
                .unwrap_or("本人已在确认窗口明确选择暂不开始");
            *message = Some(with_user_declined_guidance(base));
        }
        Some(ErrorCode::InternalError)
            if message.as_deref().is_some_and(is_monitor_fault_message) =>
        {
            if matches!(*next, None | Some(NextHint::HandoffToUser)) {
                *next = Some(NextHint::Reobserve);
            }
            let base = message
                .as_deref()
                .unwrap_or("键鼠或屏幕监视发生内部异常");
            *message = Some(with_monitor_fault_guidance(base));
        }
        Some(ErrorCode::OutcomeUnknown)
            if message.as_deref().is_some_and(is_monitor_fault_message) =>
        {
            // Keep OutcomeUnknown + InspectTarget intact while clarifying non-takeover monitor fault & non-replay.
            let base = message
                .as_deref()
                .unwrap_or("monitor_fault:写入提交后监视异常，结果待核");
            *message = Some(with_monitor_fault_guidance(base));
        }
        Some(ErrorCode::UserControl) => {
            let base = message
                .as_deref()
                .unwrap_or("桌面控制已交还给真人或远控会话");
            *message = Some(with_interrupt_guidance(base));
        }
        _ => {}
    }
}

#[cfg(test)]
#[path = "dispatcher_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tests_phase1b.rs"]
mod tests_phase1b;
