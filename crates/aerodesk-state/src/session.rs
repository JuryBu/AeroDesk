use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use aerodesk_protocol::{
    with_interrupt_guidance, CallerCard, ErrorCode, NextHint, PublicOwnerSummary, SessionMode,
};
use chrono::Utc;

/// Handle representing an acquired machine-wide active desktop control mutex (`Global\AeroDesk.ActiveControl.v1`).
/// Dropping the handle releases the OS mutex via the owning fixed thread.
pub trait GlobalMutexHandle: Send {}

/// Abstraction for acquiring the machine-wide exclusive mutex.
/// Production implementation in `aerodesk-win32` acquires `Global\AeroDesk.ActiveControl.v1` on a dedicated fixed thread.
/// If acquisition fails, callers MUST NOT fall back to a local-only lock.
pub trait GlobalMutexProvider: Send + Sync {
    fn try_acquire(&self) -> Result<Box<dyn GlobalMutexHandle>, String>;
}

/// In-memory single-process mutex provider for isolated headless unit tests.
#[derive(Debug, Default)]
pub struct LocalTestMutexProvider {
    held: Arc<AtomicBool>,
    force_unavailable: Arc<AtomicBool>,
}

struct LocalTestMutexGuard {
    held: Arc<AtomicBool>,
}

impl Drop for LocalTestMutexGuard {
    fn drop(&mut self) {
        self.held.store(false, Ordering::SeqCst);
    }
}

impl GlobalMutexHandle for LocalTestMutexGuard {}

impl LocalTestMutexProvider {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_held(&self) -> bool {
        self.held.load(Ordering::SeqCst)
    }

    pub fn set_force_unavailable(&self, unavailable: bool) {
        self.force_unavailable.store(unavailable, Ordering::SeqCst);
    }
}

impl GlobalMutexProvider for LocalTestMutexProvider {
    fn try_acquire(&self) -> Result<Box<dyn GlobalMutexHandle>, String> {
        if self.force_unavailable.load(Ordering::SeqCst) {
            return Err("global mutex already held by another logon session".into());
        }
        if self
            .held
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            Ok(Box::new(LocalTestMutexGuard {
                held: Arc::clone(&self.held),
            }))
        } else {
            Err("global mutex busy".into())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Idle,
    Active,
    Paused,
    UserTakeover,
    StaleOwner,
}

impl SessionState {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionState::Idle => "idle",
            SessionState::Active => "active",
            SessionState::Paused => "paused",
            SessionState::UserTakeover => "user_takeover",
            SessionState::StaleOwner => "stale_owner",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    OwnerPause,
    UnknownInFlight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeOutcome {
    /// Session was already active on this live connection: no epoch bump, no glow change.
    AlreadyActive(u64),
    /// Same live approved connection resuming an in-place rebound `UnknownInFlight` pause (`P -> R`).
    SoftRebind { prev_epoch: u64, new_epoch: u64 },
    /// Standard pause-to-active transition requiring backend teardown of any prior visual/input guard.
    StandardResume(u64),
}

impl PauseReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            PauseReason::OwnerPause => "owner_pause",
            PauseReason::UnknownInFlight => "unknown_in_flight",
        }
    }
}

struct ActiveOwnership {
    caller: CallerCard,
    /// Core control state (`Active`, `Paused`, or `UserTakeover`). Never overwritten by disconnect.
    control_state: SessionState,
    /// Structured reason when `control_state == SessionState::Paused`.
    pause_reason: Option<PauseReason>,
    /// True only after this live connection has completed a real backend operation without takeover/disconnect.
    live_approved: bool,
    /// Frozen business connection id that earned `live_approved`; never replaced by a new bridge connection.
    approved_connection_id: Option<u64>,
    /// True only when the backend successfully kept the live session presence across `E -> P` unknown pause.
    rebound_soft_pause: bool,
    /// Per-slot invalidation set when an internal soft-rebind fails: blocks in-place `resume` on
    /// this broken paused slot (requiring explicit `release` and fresh claim) WITHOUT latching
    /// machine-wide `require_explicit_regrant` against future healthy sessions.
    slot_invalidated: bool,
    /// Orthogonal flag indicating the owning live client lost its connection (`stale_owner`).
    connection_stale: bool,
    /// Active business connection id currently bound to this ownership, preventing late disconnect races.
    active_connection_id: Option<u64>,
    /// Prevents concurrent writes from the same caller from interleaving keystrokes,
    /// bound to `(started_epoch, operation_id)` so a late `finish_write` from an earlier
    /// owner/epoch can never clear a newer owner's write slot with the same `operation_id`.
    in_flight_write_op: Option<(u64, String)>,
    /// Optional per-session UI display note (e.g. conversation title); never replaces CallerCard or scope,
    /// and is strictly cleared on disconnect, connection switch, takeover, stop, release, or owner change.
    request_caller_note: Option<String>,
    /// Effective per-session mode locked once when a live session starts (`Normal` by default).
    /// Strictly cleared back to `Normal` on disconnect, connection switch, takeover, explicit pause,
    /// failed soft-rebind, remote hold, release, or stop — NEVER upgraded mid-session.
    session_mode: SessionMode,
    mode_locked: bool,
    since_utc: String,
    _global_lock: Box<dyn GlobalMutexHandle>,
}

impl ActiveOwnership {
    fn effective_state(&self) -> SessionState {
        match self.control_state {
            SessionState::UserTakeover => SessionState::UserTakeover,
            SessionState::Paused => SessionState::Paused,
            SessionState::Active if self.connection_stale => SessionState::StaleOwner,
            other => other,
        }
    }
}

#[derive(Debug)]
pub struct OwnershipError {
    pub code: ErrorCode,
    pub next: NextHint,
    pub message: String,
    pub owner: Option<PublicOwnerSummary>,
}

/// Manages single active desktop ownership, in-flight write exclusion, and monotonic `control_epoch`.
pub struct SessionManager {
    mutex_provider: Arc<dyn GlobalMutexProvider>,
    control_epoch: Arc<AtomicU64>,
    ownership: Option<ActiveOwnership>,
    /// Top-level orthogonal priority hold for lower-level remote control (e.g. CatLink/Apollo).
    /// Blocks new AI claims even from `Idle` and NEVER auto-resumes prior AI sessions upon release.
    remote_hold: bool,
    remote_reason: Option<String>,
    /// Machine-level negative latch set ONLY on real human takeover or remote control interrupting
    /// a live AI session. Survives `release`/`stop`/disconnect and forces explicit human click approval
    /// (`VisualBannerUpdate.require_approval = Some(true)`) before the next session may run.
    /// Idle remote-control sessions and internal monitor/rebind faults neither set nor clear this latch.
    require_explicit_regrant: bool,
}

impl SessionManager {
    pub fn new(mutex_provider: Arc<dyn GlobalMutexProvider>) -> Self {
        Self {
            mutex_provider,
            control_epoch: Arc::new(AtomicU64::new(1)),
            ownership: None,
            remote_hold: false,
            remote_reason: None,
            require_explicit_regrant: false,
        }
    }

    pub fn requires_explicit_regrant(&self) -> bool {
        self.require_explicit_regrant
    }

    pub fn mark_explicit_regrant_required(&mut self) {
        self.require_explicit_regrant = true;
        if let Some(current) = &mut self.ownership {
            current.live_approved = false;
            current.approved_connection_id = None;
            current.rebound_soft_pause = false;
        }
    }

    pub fn confirm_live_approved(&mut self, caller: &CallerCard, epoch: u64) {
        if self.remote_hold || self.current_epoch() != epoch {
            return;
        }
        if let Some(current) = &mut self.ownership {
            if current.caller.identity_key() == caller.identity_key()
                && current.control_state == SessionState::Active
                && !current.connection_stale
            {
                current.live_approved = true;
                if current.approved_connection_id.is_none() {
                    current.approved_connection_id = current.active_connection_id;
                }
                self.require_explicit_regrant = false;
            }
        }
    }

    pub fn pause_reason(&self) -> Option<PauseReason> {
        self.ownership.as_ref().and_then(|o| {
            (o.control_state == SessionState::Paused).then_some(o.pause_reason).flatten()
        })
    }

    pub fn is_paused_slot_resumable(&self) -> bool {
        !self.remote_hold
            && !self.require_explicit_regrant
            && self.ownership.as_ref().is_some_and(|o| {
                o.control_state == SessionState::Paused
                    && o.pause_reason.is_some()
                    && !o.slot_invalidated
            })
    }

    pub fn can_owner_resume(
        &self,
        caller: &CallerCard,
        connection_id: Option<u64>,
    ) -> Option<bool> {
        let current = self.ownership.as_ref()?;
        if current.caller.identity_key() != caller.identity_key() {
            return None;
        }
        if self.remote_hold {
            return Some(false);
        }
        match current.effective_state() {
            SessionState::Paused => {
                if current.slot_invalidated || current.pause_reason.is_none() {
                    Some(false)
                } else if current.rebound_soft_pause {
                    Some(self.can_rebind_on_resume(caller, connection_id))
                } else {
                    let conn_mismatch = matches!(
                        (current.active_connection_id, connection_id),
                        (Some(act_cid), Some(req_cid)) if act_cid != req_cid
                    );
                    Some(
                        !current.connection_stale
                            && !self.require_explicit_regrant
                            && !conn_mismatch,
                    )
                }
            }
            SessionState::UserTakeover => Some(false),
            _ => None,
        }
    }

    pub fn can_soft_rebind_on_unknown(&self) -> bool {
        if self.remote_hold || self.require_explicit_regrant {
            return false;
        }
        self.ownership.as_ref().is_some_and(|o| {
            o.control_state == SessionState::Active
                && o.live_approved
                && !o.connection_stale
                && matches!(
                    (o.approved_connection_id, o.active_connection_id),
                    (Some(app_cid), Some(act_cid)) if app_cid == act_cid
                )
        })
    }

    pub fn mark_soft_pause_rebound(&mut self, caller: &CallerCard, paused_epoch: u64) -> bool {
        if self.remote_hold
            || self.require_explicit_regrant
            || self.current_epoch() != paused_epoch
        {
            return false;
        }
        if let Some(current) = &mut self.ownership {
            if current.caller.identity_key() == caller.identity_key()
                && current.control_state == SessionState::Paused
                && current.pause_reason == Some(PauseReason::UnknownInFlight)
                && current.live_approved
                && !current.connection_stale
                && matches!(
                    (current.approved_connection_id, current.active_connection_id),
                    (Some(app_cid), Some(act_cid)) if app_cid == act_cid
                )
            {
                current.rebound_soft_pause = true;
                return true;
            }
        }
        false
    }

    /// Marks a failed `E -> P` soft rebind ONLY if the session still belongs to `caller` on `expected_epoch`.
    /// When `invalidate_slot` is true, severs this broken paused slot so it cannot be silently resumed
    /// without `release` + fresh claim, while neither adding nor clearing machine-wide `require_explicit_regrant`.
    /// When `bump_for_cleanup` is true (because the backend had already migrated its live presence to `expected_epoch`),
    /// bumps to `expected_epoch + 1` and returns `Some(cleanup_epoch)` so `emergency_stop_and_release_keys(cleanup_epoch)`
    /// strictly tears down `expected_epoch` without ever touching a newer owner/epoch.
    pub fn mark_soft_rebind_failed_for_epoch(
        &mut self,
        caller: &CallerCard,
        expected_epoch: u64,
        invalidate_slot: bool,
        bump_for_cleanup: bool,
    ) -> Option<u64> {
        let same_slot = self.current_epoch() == expected_epoch
            && self
                .ownership
                .as_ref()
                .is_some_and(|o| o.caller.identity_key() == caller.identity_key());
        if !same_slot {
            return None;
        }
        if let Some(current) = &mut self.ownership {
            if invalidate_slot {
                current.slot_invalidated = true;
            }
            current.live_approved = false;
            current.approved_connection_id = None;
            current.rebound_soft_pause = false;
            current.session_mode = SessionMode::Normal;
            current.mode_locked = true;
        }
        if bump_for_cleanup {
            Some(self.bump_epoch())
        } else {
            Some(expected_epoch)
        }
    }

    pub fn can_rebind_on_resume(
        &self,
        caller: &CallerCard,
        connection_id: Option<u64>,
    ) -> bool {
        if self.remote_hold || self.require_explicit_regrant {
            return false;
        }
        self.ownership.as_ref().is_some_and(|o| {
            matches!(
                (o.approved_connection_id, o.active_connection_id, connection_id),
                (Some(app_cid), Some(act_cid), Some(req_cid))
                    if app_cid == act_cid && act_cid == req_cid
            ) && o.caller.identity_key() == caller.identity_key()
                && o.control_state == SessionState::Paused
                && o.pause_reason == Some(PauseReason::UnknownInFlight)
                && o.rebound_soft_pause
                && !o.slot_invalidated
                && o.live_approved
                && !o.connection_stale
        })
    }

    /// Aborts a failed `P -> R` resume rebind ONLY if the session still belongs to `caller` on `expected_epoch`.
    /// Never overwrites `UserTakeover`, never bumps or interrupts a newer owner/epoch, and never adds or clears
    /// machine-wide `require_explicit_regrant` (severs only this paused slot via `slot_invalidated`).
    pub fn abort_failed_resume_rebind(
        &mut self,
        caller: &CallerCard,
        expected_epoch: u64,
    ) -> Option<u64> {
        let same_slot = self.current_epoch() == expected_epoch
            && self
                .ownership
                .as_ref()
                .is_some_and(|o| o.caller.identity_key() == caller.identity_key());
        if !same_slot {
            return None;
        }
        let new_epoch = self.bump_epoch();
        if let Some(current) = &mut self.ownership {
            if current.control_state != SessionState::UserTakeover {
                current.control_state = SessionState::Paused;
            }
            current.pause_reason = None;
            current.slot_invalidated = true;
            current.live_approved = false;
            current.approved_connection_id = None;
            current.rebound_soft_pause = false;
            current.in_flight_write_op = None;
            current.session_mode = SessionMode::Normal;
            current.mode_locked = true;
        }
        Some(new_epoch)
    }

    pub fn is_remote_held(&self) -> bool {
        self.remote_hold
    }

    pub fn remote_reason(&self) -> Option<&str> {
        self.remote_reason.as_deref()
    }

    /// Engages or releases lower-level remote-control priority hold.
    /// Engaging immediately bumps `control_epoch` and drops any active AI ownership & OS mutex.
    /// Only interrupting a live AI session (`ownership.is_some()`) latches `require_explicit_regrant`;
    /// idle remote-control sessions neither set nor clear an existing `require_explicit_regrant`.
    /// Releasing clears the hold back to `Idle` and NEVER auto-resumes prior AI sessions.
    pub fn set_remote_hold(&mut self, active: bool, reason: Option<String>) -> u64 {
        if active {
            let interrupted_live_session = self.ownership.is_some();
            self.remote_hold = true;
            if interrupted_live_session {
                self.require_explicit_regrant = true;
            }
            self.remote_reason = Some(
                reason.unwrap_or_else(|| "远控会话正在接管桌面，AeroDesk 已立即让手".into()),
            );
            let new_epoch = self.bump_epoch();
            self.ownership = None;
            new_epoch
        } else {
            self.remote_hold = false;
            self.remote_reason = None;
            self.current_epoch()
        }
    }

    pub fn epoch_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.control_epoch)
    }

    pub fn current_epoch(&self) -> u64 {
        self.control_epoch.load(Ordering::SeqCst)
    }

    pub fn bump_epoch(&self) -> u64 {
        self.control_epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn state(&self) -> SessionState {
        if self.remote_hold {
            return SessionState::UserTakeover;
        }
        self.ownership
            .as_ref()
            .map(ActiveOwnership::effective_state)
            .unwrap_or(SessionState::Idle)
    }

    pub fn is_owner(&self, caller: &CallerCard) -> bool {
        self.ownership
            .as_ref()
            .map(|o| o.caller.identity_key() == caller.identity_key())
            .unwrap_or(false)
    }

    /// Returns a privacy-safe public summary of the current owner (never includes titles or screenshots).
    pub fn public_owner_summary(&self) -> Option<PublicOwnerSummary> {
        let epoch = self.current_epoch();
        self.ownership.as_ref().map(|o| {
            let eff = o.effective_state();
            PublicOwnerSummary {
                host: o.caller.host.clone(),
                label: o.caller.public_label(),
                state: eff.as_str().into(),
                pause_reason: (eff == SessionState::Paused)
                    .then(|| o.pause_reason.map(|r| r.as_str().to_string()))
                    .flatten(),
                control_epoch: epoch,
                since_utc: Some(o.since_utc.clone()),
            }
        })
    }

    /// Automatically claims desktop control if idle, or verifies the caller is the active owner.
    /// Does NOT bypass `UserTakeover` or `Paused` even after a disconnect/reconnect cycle.
    pub fn ensure_active_for_caller(
        &mut self,
        caller: &CallerCard,
        connection_id: Option<u64>,
    ) -> Result<u64, OwnershipError> {
        if self.remote_hold {
            return Err(OwnershipError {
                code: ErrorCode::UserControl,
                next: NextHint::ObserveAfterResume,
                message: with_interrupt_guidance(
                    self.remote_reason
                        .as_deref()
                        .unwrap_or("远控会话正在接管桌面，AeroDesk 已让手"),
                ),
                owner: None,
            });
        }
        let caller_key = caller.identity_key();

        if let Some(current) = &mut self.ownership {
            if current.caller.identity_key() != caller_key {
                return Err(OwnershipError {
                    code: ErrorCode::Busy,
                    next: NextHint::WaitOwner,
                    message: format!(
                        "Desktop is currently held by '{}'.",
                        current.caller.public_label()
                    ),
                    owner: self.public_owner_summary(),
                });
            }

            // Reject `UserTakeover` and `Paused` BEFORE touching any connection/approval slot so a
            // second bridge with the same caller identity can never hijack or wipe a paused live owner.
            match current.control_state {
                SessionState::UserTakeover => {
                    return Err(OwnershipError {
                        code: ErrorCode::UserControl,
                        next: NextHint::ObserveAfterResume,
                        message: with_interrupt_guidance(
                            "桌面控制已交还给真人（当前不可直接续跑）",
                        ),
                        owner: self.public_owner_summary(),
                    });
                }
                SessionState::Paused => {
                    let conn_mismatch = matches!(
                        (current.active_connection_id, connection_id),
                        (Some(act_cid), Some(req_cid)) if act_cid != req_cid
                    );
                    let pause_reason = current.pause_reason;
                    if conn_mismatch {
                        return Err(OwnershipError {
                            code: ErrorCode::Busy,
                            next: NextHint::WaitOwner,
                            message: "Paused session belongs to another live connection of the same caller; original slot preserved.".into(),
                            owner: self.public_owner_summary(),
                        });
                    }
                    let can_resume_now = self.can_owner_resume(caller, connection_id) == Some(true);
                    let (next, message) = if can_resume_now {
                        match pause_reason {
                            Some(PauseReason::UnknownInFlight) => (
                                NextHint::ObserveAfterResume,
                                "上一步操作结果待核，会话已自动进入保护性软暂停（非真人接管，无需打扰询问本人）；请先用 desktop_status 查账，确认需继续观察直接调 desktop_control(action=\"resume\") 恢复后再观察。".into(),
                            ),
                            _ => (
                                NextHint::ObserveAfterResume,
                                "当前会话已暂停（非真人接管，无需打扰询问本人）；请先调 desktop_control(action=\"resume\") 恢复后再重新观察。".into(),
                            ),
                        }
                    } else {
                        (
                            NextHint::HandoffToUser,
                            "当前暂停会话无法原位恢复（非当前运行中被真人直接接管）；请先调 desktop_control(action=\"release\") 结束旧会话，再重新开启确认。".into(),
                        )
                    };
                    return Err(OwnershipError {
                        code: ErrorCode::SessionPaused,
                        next,
                        message,
                        owner: self.public_owner_summary(),
                    });
                }
                SessionState::Active => {
                    let connection_switched = match (current.active_connection_id, connection_id) {
                        (Some(prev_cid), Some(new_cid)) if prev_cid != new_cid => true,
                        (Some(_), None) => true,
                        _ => false,
                    } || match (current.approved_connection_id, connection_id) {
                        (Some(app_cid), Some(new_cid)) if app_cid != new_cid => true,
                        (Some(_), None) => true,
                        _ => false,
                    };
                    if connection_id.is_some() {
                        current.active_connection_id = connection_id;
                    }
                    let was_stale = current.connection_stale;
                    if was_stale || connection_switched {
                        current.live_approved = false;
                        current.approved_connection_id = None;
                        current.rebound_soft_pause = false;
                        current.request_caller_note = None;
                        current.session_mode = SessionMode::Normal;
                        current.mode_locked = false;
                    }
                    current.connection_stale = false;
                    // When recovering from a live-disconnect `StaleOwner` or a different bridge connection,
                    // advance epoch so any prior connection's presence/ticket is immediately severed.
                    if was_stale || connection_switched {
                        return Ok(self.bump_epoch());
                    }
                    return Ok(self.current_epoch());
                }
                SessionState::Idle | SessionState::StaleOwner => {}
            }
        }

        let lock = self
            .mutex_provider
            .try_acquire()
            .map_err(|reason| OwnershipError {
                code: ErrorCode::MutexUnavailable,
                next: NextHint::WaitOwner,
                message: format!(
                    "Unable to acquire machine-wide active control mutex: {reason}"
                ),
                owner: None,
            })?;

        let new_epoch = self.bump_epoch();
        self.ownership = Some(ActiveOwnership {
            caller: caller.clone(),
            control_state: SessionState::Active,
            pause_reason: None,
            live_approved: false,
            approved_connection_id: None,
            rebound_soft_pause: false,
            slot_invalidated: false,
            connection_stale: false,
            active_connection_id: connection_id,
            in_flight_write_op: None,
            request_caller_note: None,
            session_mode: SessionMode::Normal,
            mode_locked: false,
            since_utc: Utc::now().to_rfc3339(),
            _global_lock: lock,
        });
        Ok(new_epoch)
    }

    /// Prevents concurrent writes from the same caller from interleaving inputs.
    pub fn try_begin_write(
        &mut self,
        started_epoch: u64,
        operation_id: &str,
    ) -> Result<(), OwnershipError> {
        let Some(current) = self.ownership.as_mut() else {
            return Err(OwnershipError {
                code: ErrorCode::NotOwner,
                next: NextHint::Reobserve,
                message: "No active desktop session.".into(),
                owner: None,
            });
        };
        if let Some((_, active_op)) = current.in_flight_write_op.as_ref() {
            return Err(OwnershipError {
                code: ErrorCode::Busy,
                next: NextHint::WaitOwner,
                message: format!(
                    "Another write operation ('{active_op}') is already in flight for this session."
                ),
                owner: self.public_owner_summary(),
            });
        }
        current.in_flight_write_op = Some((started_epoch, operation_id.to_string()));
        Ok(())
    }

    pub fn finish_write(&mut self, started_epoch: u64, operation_id: &str) {
        if let Some(current) = self.ownership.as_mut() {
            if matches!(
                current.in_flight_write_op.as_ref(),
                Some((ep, op)) if *ep == started_epoch && op == operation_id
            ) {
                current.in_flight_write_op = None;
            }
        }
    }

    /// Pauses the active session when an in-flight write ends in `UnknownInFlight` without
    /// dropping ownership or clearing unresolved ledger entries, preventing subsequent calls
    /// (such as `desktop_windows`) from silently re-lighting the glow before explicit recovery.
    pub fn pause_on_unknown_in_flight(&mut self) -> u64 {
        let new_epoch = self.bump_epoch();
        if let Some(current) = &mut self.ownership {
            if current.control_state != SessionState::UserTakeover {
                current.control_state = SessionState::Paused;
                current.pause_reason = Some(PauseReason::UnknownInFlight);
            }
            current.rebound_soft_pause = false;
            current.in_flight_write_op = None;
        }
        new_epoch
    }

    /// Marks physical user takeover (human always takes priority regardless of active caller).
    pub fn mark_user_takeover(&mut self) -> u64 {
        self.require_explicit_regrant = true;
        let new_epoch = self.bump_epoch();
        if let Some(current) = &mut self.ownership {
            current.control_state = SessionState::UserTakeover;
            current.pause_reason = None;
            current.live_approved = false;
            current.approved_connection_id = None;
            current.rebound_soft_pause = false;
            current.in_flight_write_op = None;
            current.request_caller_note = None;
            current.session_mode = SessionMode::Normal;
            current.mode_locked = false;
        }
        new_epoch
    }

    /// Applies an already-bumped lock-free takeover epoch into session state without bumping twice.
    pub fn sync_pending_takeover_without_bump(&mut self) {
        self.require_explicit_regrant = true;
        if let Some(current) = &mut self.ownership {
            current.control_state = SessionState::UserTakeover;
            current.pause_reason = None;
            current.live_approved = false;
            current.approved_connection_id = None;
            current.rebound_soft_pause = false;
            current.in_flight_write_op = None;
            current.request_caller_note = None;
            current.session_mode = SessionMode::Normal;
            current.mode_locked = false;
        }
    }

    /// Handles a client business connection drop strictly if it matches the CURRENT active owner
    /// AND (when provided) the owner's latest `active_connection_id`.
    pub fn on_owner_disconnected(
        &mut self,
        caller: &CallerCard,
        connection_id: Option<u64>,
        process_still_alive: bool,
    ) -> Option<u64> {
        let caller_key = caller.identity_key();
        let current = self.ownership.as_mut()?;

        if current.caller.identity_key() != caller_key {
            return None;
        }

        if let (Some(disc_cid), Some(active_cid)) = (connection_id, current.active_connection_id) {
            if disc_cid != active_cid {
                return None;
            }
        }

        let new_epoch = self.control_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        if process_still_alive {
            current.connection_stale = true;
            current.active_connection_id = None;
            current.live_approved = false;
            current.approved_connection_id = None;
            current.rebound_soft_pause = false;
            current.in_flight_write_op = None;
            current.request_caller_note = None;
            current.session_mode = SessionMode::Normal;
            current.mode_locked = false;
        } else {
            self.ownership = None;
        }
        Some(new_epoch)
    }

    /// Records an optional per-session UI display note for the currently active live connection.
    /// Strictly requires matching owner identity AND matching `active_connection_id`, never mutates
    /// `CallerCard` or `PublicOwnerSummary`, and sets at most once per live session (cleared on exit/switch).
    pub fn apply_request_caller_label(
        &mut self,
        caller: &CallerCard,
        connection_id: Option<u64>,
        raw_label: Option<&str>,
    ) {
        let Some(clean) = aerodesk_protocol::sanitize_caller_label(raw_label) else {
            return;
        };
        let Some(current) = self.ownership.as_mut() else {
            return;
        };
        if current.caller.identity_key() != caller.identity_key()
            || current.control_state != SessionState::Active
            || current.connection_stale
            || current.active_connection_id != connection_id
        {
            return;
        }
        if current.request_caller_note.is_none() {
            current.request_caller_note = Some(clean);
        }
    }

    /// Builds the UI banner caller label, ALWAYS preserving the trusted host/bridge label first
    /// and appending the per-session display note when present and non-redundant.
    pub fn visual_caller_label(&self, caller: &CallerCard) -> String {
        let base = caller.public_label();
        let note = self.ownership.as_ref().and_then(|o| {
            if o.caller.identity_key() == caller.identity_key() && !o.connection_stale {
                o.request_caller_note.as_deref()
            } else {
                None
            }
        });
        match note {
            Some(n)
                if !n.eq_ignore_ascii_case(&base)
                    && !base.to_lowercase().contains(&n.to_lowercase()) =>
            {
                format!("{base} · {n}")
            }
            _ => base,
        }
    }

    /// Locks the per-session execution mode once when a live session starts.
    /// - Strictly requires matching active owner, non-stale connection, and matching `active_connection_id`.
    /// - Any explicit host scope (`has_explicit_scope == true`, including `--read-only` or `--scope-file`
    ///   with even an empty-grant `FullDesktopBlacklist`) ALWAYS forces `SessionMode::Normal`.
    /// - Once locked for this live session, subsequent requests CANNOT silently upgrade `Normal` to `Turbo`.
    pub fn lock_session_mode(
        &mut self,
        caller: &CallerCard,
        connection_id: Option<u64>,
        requested: Option<SessionMode>,
        has_explicit_scope: bool,
    ) {
        let Some(current) = self.ownership.as_mut() else {
            return;
        };
        if current.caller.identity_key() != caller.identity_key()
            || current.control_state != SessionState::Active
            || current.connection_stale
            || current.active_connection_id != connection_id
        {
            return;
        }
        if !current.mode_locked {
            current.session_mode = if has_explicit_scope {
                SessionMode::Normal
            } else {
                requested.unwrap_or(SessionMode::Normal)
            };
            current.mode_locked = true;
        }
    }

    /// Returns the effective session mode for policy evaluation and visual banner display.
    /// Any explicit host scope ALWAYS forces `SessionMode::Normal` (never showing fake Turbo UI).
    pub fn effective_session_mode(
        &self,
        caller: &CallerCard,
        has_explicit_scope: bool,
    ) -> SessionMode {
        if has_explicit_scope {
            return SessionMode::Normal;
        }
        self.ownership
            .as_ref()
            .filter(|o| o.caller.identity_key() == caller.identity_key() && !o.connection_stale)
            .map(|o| o.session_mode)
            .unwrap_or(SessionMode::Normal)
    }

    /// Pauses current session (owner only).
    pub fn pause(&mut self, caller: &CallerCard) -> Result<u64, OwnershipError> {
        self.verify_owner(caller)?;
        let new_epoch = self.bump_epoch();
        if let Some(current) = &mut self.ownership {
            // Preserve UserTakeover if human already took over; never downgrade UserTakeover to Paused.
            if current.control_state != SessionState::UserTakeover {
                current.control_state = SessionState::Paused;
                current.pause_reason = Some(PauseReason::OwnerPause);
            }
            current.live_approved = false;
            current.approved_connection_id = None;
            current.rebound_soft_pause = false;
            current.in_flight_write_op = None;
            current.session_mode = SessionMode::Normal;
            current.mode_locked = true;
        }
        Ok(new_epoch)
    }

    /// Resumes a `Paused` session (owner only).
    /// - `UserTakeover` can NEVER be cleared unilaterally by the model.
    /// - Repeated `resume` on an already-`Active` live connection is a no-op (`AlreadyActive`, zero epoch bump).
    /// - A soft-rebound `Paused` session (`rebound_soft_pause == true`) may ONLY be resumed by its original
    ///   approved live connection; a different connection or disconnected caller is rejected WITHOUT touching
    ///   the original slot so the original live connection can still resume cleanly.
    pub fn resume_paused(
        &mut self,
        caller: &CallerCard,
        connection_id: Option<u64>,
        disconnected: bool,
    ) -> Result<ResumeOutcome, OwnershipError> {
        if self.remote_hold {
            return Err(OwnershipError {
                code: ErrorCode::UserControl,
                next: NextHint::ObserveAfterResume,
                message: with_interrupt_guidance(
                    self.remote_reason
                        .as_deref()
                        .unwrap_or("远控会话正在接管桌面，无法恢复 AI 控制"),
                ),
                owner: None,
            });
        }
        self.verify_owner(caller)?;

        let (
            control_state,
            rebound_soft_pause,
            slot_invalidated,
            pause_reason,
            connection_stale,
            active_cid,
        ) = {
            let current = self.ownership.as_ref().expect("verified owner");
            (
                current.control_state,
                current.rebound_soft_pause,
                current.slot_invalidated,
                current.pause_reason,
                current.connection_stale,
                current.active_connection_id,
            )
        };
        let conn_mismatch = matches!(
            (active_cid, connection_id),
            (Some(act), Some(req)) if act != req
        );

        match control_state {
            SessionState::UserTakeover => Err(OwnershipError {
                code: ErrorCode::UserControl,
                next: NextHint::ObserveAfterResume,
                message: with_interrupt_guidance(
                    "模型不能单方面解除真人接管（可先 release 结束当前占用）",
                ),
                owner: self.public_owner_summary(),
            }),
            SessionState::Active => {
                if conn_mismatch {
                    return Err(OwnershipError {
                        code: ErrorCode::Busy,
                        next: NextHint::WaitOwner,
                        message: "Another live connection with the same caller identity currently holds this active session.".into(),
                        owner: self.public_owner_summary(),
                    });
                }
                if !connection_stale {
                    return Ok(ResumeOutcome::AlreadyActive(self.current_epoch()));
                }
                if disconnected {
                    return Err(OwnershipError {
                        code: ErrorCode::StaleRef,
                        next: NextHint::Reobserve,
                        message: "原业务连接已断开（非真人接管），请重新连接或先调 desktop_control(action=\"release\") 释放旧会话。".into(),
                        owner: self.public_owner_summary(),
                    });
                }
                let new_epoch = self.bump_epoch();
                if let Some(current) = &mut self.ownership {
                    current.connection_stale = false;
                    current.active_connection_id = connection_id;
                    current.live_approved = false;
                    current.approved_connection_id = None;
                    current.rebound_soft_pause = false;
                    current.session_mode = SessionMode::Normal;
                    current.mode_locked = false;
                }
                Ok(ResumeOutcome::StandardResume(new_epoch))
            }
            SessionState::Paused => {
                if rebound_soft_pause {
                    if conn_mismatch {
                        return Err(OwnershipError {
                            code: ErrorCode::Busy,
                            next: NextHint::WaitOwner,
                            message: "Soft-paused session belongs to another live connection of the same caller; original slot preserved.".into(),
                            owner: self.public_owner_summary(),
                        });
                    }
                    if disconnected || !self.can_rebind_on_resume(caller, connection_id) {
                        return Err(OwnershipError {
                            code: ErrorCode::SessionPaused,
                            next: NextHint::HandoffToUser,
                            message: "保护性软暂停仅可在原获批活连接上原位恢复（非真人接管）；当前连接已断开或变更，请先调 desktop_control(action=\"release\") 释放后再重新确认开启。".into(),
                            owner: self.public_owner_summary(),
                        });
                    }
                    let prev_epoch = self.current_epoch();
                    let new_epoch = self.bump_epoch();
                    if let Some(current) = &mut self.ownership {
                        current.control_state = SessionState::Active;
                        current.pause_reason = None;
                        current.rebound_soft_pause = false;
                        current.connection_stale = false;
                    }
                    return Ok(ResumeOutcome::SoftRebind {
                        prev_epoch,
                        new_epoch,
                    });
                }

                if conn_mismatch {
                    return Err(OwnershipError {
                        code: ErrorCode::Busy,
                        next: NextHint::WaitOwner,
                        message: "Paused session belongs to another connection of the same caller.".into(),
                        owner: self.public_owner_summary(),
                    });
                }
                if self.require_explicit_regrant || slot_invalidated || pause_reason.is_none() {
                    return Err(OwnershipError {
                        code: ErrorCode::SessionPaused,
                        next: NextHint::HandoffToUser,
                        message: "原会话已失效且无法原位恢复（非本次刚触发的真人接管）；请先调 desktop_control(action=\"release\") 释放后再重新开启确认。".into(),
                        owner: self.public_owner_summary(),
                    });
                }
                if disconnected || connection_stale {
                    return Err(OwnershipError {
                        code: ErrorCode::StaleRef,
                        next: NextHint::Reobserve,
                        message: "原业务连接已断开（非真人接管）；请先调 desktop_control(action=\"release\") 释放后再重新开启。".into(),
                        owner: self.public_owner_summary(),
                    });
                }
                let new_epoch = self.bump_epoch();
                if let Some(current) = &mut self.ownership {
                    current.control_state = SessionState::Active;
                    current.pause_reason = None;
                    current.live_approved = false;
                    current.approved_connection_id = None;
                    current.rebound_soft_pause = false;
                    current.connection_stale = false;
                    current.session_mode = SessionMode::Normal;
                    current.mode_locked = true;
                }
                Ok(ResumeOutcome::StandardResume(new_epoch))
            }
            SessionState::Idle | SessionState::StaleOwner => Err(OwnershipError {
                code: ErrorCode::NotOwner,
                next: NextHint::FixRequest,
                message: "No active desktop control session is currently held.".into(),
                owner: None,
            }),
        }
    }

    /// Explicit user-approved resume (invoked by local control bar / Winter user confirmation).
    pub fn approve_user_resume(&mut self, caller: &CallerCard) -> Result<u64, OwnershipError> {
        if self.remote_hold {
            return Err(OwnershipError {
                code: ErrorCode::UserControl,
                next: NextHint::ObserveAfterResume,
                message: with_interrupt_guidance(
                    self.remote_reason.as_deref().unwrap_or("远控会话正在接管桌面，无法恢复 AI 控制"),
                ),
                owner: None,
            });
        }
        self.verify_owner(caller)?;
        let new_epoch = self.bump_epoch();
        self.require_explicit_regrant = false;
        if let Some(current) = &mut self.ownership {
            current.control_state = SessionState::Active;
            current.pause_reason = None;
            current.rebound_soft_pause = false;
            current.slot_invalidated = false;
            current.connection_stale = false;
        }
        Ok(new_epoch)
    }

    /// Stops or releases ownership (owner only), dropping the global mutex cleanly.
    pub fn release(&mut self, caller: &CallerCard) -> Result<u64, OwnershipError> {
        if self.ownership.is_none() {
            return Ok(self.current_epoch());
        }
        self.verify_owner(caller)?;
        let new_epoch = self.bump_epoch();
        self.ownership = None;
        Ok(new_epoch)
    }

    /// Unconditional release used on explicit daemon shutdown or local human emergency stop.
    pub fn force_release_for_shutdown(&mut self) -> u64 {
        let new_epoch = self.bump_epoch();
        self.ownership = None;
        new_epoch
    }

    fn verify_owner(&self, caller: &CallerCard) -> Result<(), OwnershipError> {
        match &self.ownership {
            None => Err(OwnershipError {
                code: ErrorCode::NotOwner,
                next: NextHint::FixRequest,
                message: "No active desktop control session is currently held.".into(),
                owner: None,
            }),
            Some(current) if current.caller.identity_key() != caller.identity_key() => {
                Err(OwnershipError {
                    code: ErrorCode::Busy,
                    next: NextHint::WaitOwner,
                    message: format!(
                        "Only active owner '{}' can control this session.",
                        current.caller.public_label()
                    ),
                    owner: self.public_owner_summary(),
                })
            }
            Some(_) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_and_resume_work_while_user_takeover_cannot_be_bypassed_by_model() {
        let provider = Arc::new(LocalTestMutexProvider::new());
        let mut sm = SessionManager::new(provider.clone());
        let caller_a = CallerCard::new("antigravity", "conv-a", Some("AGY".into()), true);
        let caller_b = CallerCard::new("codex", "conv-b", Some("Codex".into()), true);

        let ep1 = sm.ensure_active_for_caller(&caller_a, Some(1)).unwrap();
        assert!(provider.is_held());
        assert_eq!(sm.state(), SessionState::Active);

        // Non-owner cannot pause or release
        assert_eq!(sm.pause(&caller_b).unwrap_err().code, ErrorCode::Busy);
        assert_eq!(sm.release(&caller_b).unwrap_err().code, ErrorCode::Busy);

        // Owner can pause & resume Paused state; repeated resume on Active does not bump epoch
        let ep2 = sm.pause(&caller_a).unwrap();
        assert!(ep2 > ep1);
        assert_eq!(sm.state(), SessionState::Paused);
        let ResumeOutcome::StandardResume(ep3) =
            sm.resume_paused(&caller_a, Some(1), false).unwrap()
        else {
            panic!("expected StandardResume");
        };
        assert!(ep3 > ep2);
        assert_eq!(sm.state(), SessionState::Active);
        assert_eq!(
            sm.resume_paused(&caller_a, Some(1), false).unwrap(),
            ResumeOutcome::AlreadyActive(ep3),
            "repeated resume on Active must not bump epoch"
        );

        // Human takeover cannot be downgraded by pause or cleared by model resume_paused
        sm.mark_user_takeover();
        assert_eq!(sm.state(), SessionState::UserTakeover);
        sm.pause(&caller_a).unwrap();
        assert_eq!(sm.state(), SessionState::UserTakeover);
        assert_eq!(
            sm.resume_paused(&caller_a, Some(1), false).unwrap_err().code,
            ErrorCode::UserControl
        );

        // Explicit user approval clears UserTakeover
        sm.approve_user_resume(&caller_a).unwrap();
        assert_eq!(sm.state(), SessionState::Active);

        // Release drops global mutex cleanly
        sm.release(&caller_a).unwrap();
        assert_eq!(sm.state(), SessionState::Idle);
        assert!(!provider.is_held());
    }

    #[test]
    fn live_disconnect_sets_stale_owner_and_blocks_unrelated_caller() {
        let provider = Arc::new(LocalTestMutexProvider::new());
        let mut sm = SessionManager::new(provider.clone());
        let caller_a = CallerCard::new("antigravity", "conv-a", None, true);
        let caller_b = CallerCard::new("codex", "conv-b", None, true);

        sm.ensure_active_for_caller(&caller_a, Some(7)).unwrap();
        // Live disconnect marks stale_owner while keeping global lock held for original owner
        assert!(sm.on_owner_disconnected(&caller_a, Some(7), true).is_some());
        assert_eq!(sm.state(), SessionState::StaleOwner);
        assert!(provider.is_held());
        assert_eq!(
            sm.ensure_active_for_caller(&caller_b, Some(8)).unwrap_err().code,
            ErrorCode::Busy
        );

        // Original owner reconnects and reclaims cleanly
        sm.ensure_active_for_caller(&caller_a, Some(9)).unwrap();
        assert_eq!(sm.state(), SessionState::Active);
    }

    #[test]
    fn remote_hold_preempts_active_session_blocks_idle_and_never_auto_resumes() {
        let provider = Arc::new(LocalTestMutexProvider::new());
        let mut sm = SessionManager::new(provider.clone());
        let caller_a = CallerCard::new("antigravity", "conv-a", None, true);
        let caller_b = CallerCard::new("codex", "conv-b", None, true);

        let ep1 = sm.ensure_active_for_caller(&caller_a, Some(1)).unwrap();
        assert!(provider.is_held());

        let ep2 = sm.set_remote_hold(true, Some("猫猫连线远控接管".into()));
        assert!(ep2 > ep1);
        assert!(sm.is_remote_held());
        assert_eq!(sm.state(), SessionState::UserTakeover);
        assert!(!provider.is_held(), "remote hold must release global mutex immediately");

        // Any AI claim during remote hold is rejected with UserControl
        assert_eq!(
            sm.ensure_active_for_caller(&caller_a, Some(2)).unwrap_err().code,
            ErrorCode::UserControl
        );
        assert_eq!(
            sm.ensure_active_for_caller(&caller_b, Some(3)).unwrap_err().code,
            ErrorCode::UserControl
        );

        // Releasing remote hold returns to Idle without restoring prior session,
        // while keeping explicit regrant latch active for the next claim.
        sm.set_remote_hold(false, None);
        assert!(!sm.is_remote_held());
        assert_eq!(sm.state(), SessionState::Idle);
        assert!(!sm.is_owner(&caller_a));
        assert!(!provider.is_held());
        assert!(sm.requires_explicit_regrant());
    }

    #[test]
    fn soft_rebind_continuity_requires_approved_same_connection_and_survives_only_unknown_pause() {
        let provider = Arc::new(LocalTestMutexProvider::new());
        let mut sm = SessionManager::new(provider);
        let caller = CallerCard::new("antigravity", "conv-soft", None, true);

        let ep1 = sm.ensure_active_for_caller(&caller, Some(10)).unwrap();
        assert!(!sm.can_soft_rebind_on_unknown(), "unapproved session cannot soft-rebind");
        sm.confirm_live_approved(&caller, ep1);
        assert!(sm.can_soft_rebind_on_unknown());

        // Unknown pause marks eligible for soft rebind only after backend confirmation
        let ep_p = sm.pause_on_unknown_in_flight();
        assert_eq!(sm.pause_reason(), Some(PauseReason::UnknownInFlight));
        assert!(!sm.can_rebind_on_resume(&caller, Some(10)));
        assert!(sm.mark_soft_pause_rebound(&caller, ep_p));
        assert!(sm.can_rebind_on_resume(&caller, Some(10)));
        assert!(
            !sm.can_rebind_on_resume(&caller, Some(99)),
            "different connection id must NOT inherit soft rebind"
        );
        assert!(
            !sm.can_rebind_on_resume(&caller, None),
            "missing connection id must NOT bypass active live connection binding"
        );
        assert_eq!(sm.can_owner_resume(&caller, Some(10)), Some(true));
        assert_eq!(sm.can_owner_resume(&caller, Some(99)), Some(false));

        // Same owning live connection calling ensure_active while soft-paused gets SessionPaused + pause_reason (NOT UserControl!)
        let same_err = sm.ensure_active_for_caller(&caller, Some(10)).unwrap_err();
        assert_eq!(same_err.code, ErrorCode::SessionPaused);
        assert_eq!(
            same_err.owner.as_ref().and_then(|o| o.pause_reason.as_deref()),
            Some("unknown_in_flight")
        );

        // Second bridge with same caller identity trying ensure_active or resume while soft-paused
        // must be rejected as Busy WITHOUT wiping the original connection slot!
        assert_eq!(
            sm.ensure_active_for_caller(&caller, Some(99)).unwrap_err().code,
            ErrorCode::Busy
        );
        assert_eq!(
            sm.resume_paused(&caller, Some(99), false).unwrap_err().code,
            ErrorCode::Busy
        );
        assert!(
            sm.can_rebind_on_resume(&caller, Some(10)),
            "original live connection must still be eligible after second-bridge interference"
        );
        assert!(matches!(
            sm.resume_paused(&caller, Some(10), false).unwrap(),
            ResumeOutcome::SoftRebind { .. }
        ));

        // Explicit owner pause must NEVER inherit soft rebind
        let _ = sm.pause(&caller).unwrap();
        assert_eq!(sm.pause_reason(), Some(PauseReason::OwnerPause));
        assert!(!sm.can_rebind_on_resume(&caller, Some(10)));

        // Different business connection id severs continuity and bumps epoch
        let ResumeOutcome::StandardResume(ep_r) =
            sm.resume_paused(&caller, Some(10), false).unwrap()
        else {
            panic!("expected StandardResume after explicit OwnerPause");
        };
        sm.confirm_live_approved(&caller, ep_r);
        let ep_switched = sm.ensure_active_for_caller(&caller, Some(20)).unwrap();
        assert!(ep_switched > ep_r);
        assert!(!sm.can_soft_rebind_on_unknown());

        // Takeover latches require_explicit_regrant across release
        sm.mark_user_takeover();
        assert!(sm.requires_explicit_regrant());
        sm.release(&caller).unwrap();
        assert!(sm.requires_explicit_regrant());
    }

    #[test]
    fn v47_idle_remote_hold_and_internal_fault_never_latch_or_clear_explicit_regrant() {
        let provider = Arc::new(LocalTestMutexProvider::new());
        let mut sm = SessionManager::new(provider);
        let caller = CallerCard::new("antigravity", "conv-v47", None, true);

        // 1. Idle remote hold -> release MUST NOT latch require_explicit_regrant
        assert!(!sm.requires_explicit_regrant());
        sm.set_remote_hold(true, Some("空闲远控进入".into()));
        assert!(sm.is_remote_held());
        assert!(!sm.requires_explicit_regrant(), "idle remote hold must not weld regrant latch");
        sm.set_remote_hold(false, None);
        assert!(!sm.is_remote_held());
        assert!(!sm.requires_explicit_regrant());

        // 2. Failed soft-rebind invalidates ONLY the broken slot (blocks silent resume),
        //    without latching machine-wide require_explicit_regrant.
        let ep1 = sm.ensure_active_for_caller(&caller, Some(11)).unwrap();
        sm.confirm_live_approved(&caller, ep1);
        let ep_p = sm.pause_on_unknown_in_flight();
        assert!(sm.mark_soft_rebind_failed_for_epoch(&caller, ep_p, true, false).is_some());
        assert!(!sm.requires_explicit_regrant(), "soft rebind failure must not weld regrant latch");
        assert_eq!(sm.can_owner_resume(&caller, Some(11)), Some(false));
        assert_eq!(
            sm.resume_paused(&caller, Some(11), false).unwrap_err().code,
            ErrorCode::SessionPaused
        );
        sm.release(&caller).unwrap();
        assert!(!sm.requires_explicit_regrant());

        // 3. Aborted resume rebind also invalidates only the broken slot without welding regrant latch
        let ep2 = sm.ensure_active_for_caller(&caller, Some(12)).unwrap();
        sm.confirm_live_approved(&caller, ep2);
        let ep_p2 = sm.pause_on_unknown_in_flight();
        assert!(sm.mark_soft_pause_rebound(&caller, ep_p2));
        let ResumeOutcome::SoftRebind { new_epoch, .. } =
            sm.resume_paused(&caller, Some(12), false).unwrap()
        else {
            panic!("expected SoftRebind");
        };
        assert!(sm.abort_failed_resume_rebind(&caller, new_epoch).is_some());
        assert!(!sm.requires_explicit_regrant());
        assert_eq!(sm.can_owner_resume(&caller, Some(12)), Some(false));
        assert_eq!(
            sm.resume_paused(&caller, Some(12), false).unwrap_err().code,
            ErrorCode::SessionPaused
        );
        sm.release(&caller).unwrap();
        assert!(!sm.requires_explicit_regrant());

        // 4. Real human takeover latch is NEVER cleared by idle remote hold or failed soft-rebind
        let _ = sm.ensure_active_for_caller(&caller, Some(13)).unwrap();
        sm.mark_user_takeover();
        assert!(sm.requires_explicit_regrant());
        sm.release(&caller).unwrap();
        sm.set_remote_hold(true, Some("空闲远控".into()));
        sm.set_remote_hold(false, None);
        assert!(
            sm.requires_explicit_regrant(),
            "idle remote hold must NEVER clear an existing real takeover latch"
        );
        let _ = sm.force_release_for_shutdown();
        assert!(
            sm.requires_explicit_regrant(),
            "force_release_for_shutdown must NEVER clear an existing real takeover latch"
        );
    }

    #[test]
    fn v47_finish_write_matches_started_epoch_and_op_id_preventing_late_cross_owner_clear() {
        let provider = Arc::new(LocalTestMutexProvider::new());
        let mut sm = SessionManager::new(provider);
        let caller_a = CallerCard::new("antigravity", "conv-late-a", None, true);
        let caller_b = CallerCard::new("codex", "conv-late-b", None, true);

        let ep_a = sm.ensure_active_for_caller(&caller_a, Some(1)).unwrap();
        sm.try_begin_write(ep_a, "op-same").unwrap();
        // Owner A releases (e.g. control pipe stop/release while an older write RPC is still winding down)
        sm.release(&caller_a).unwrap();

        // Owner B takes over on a higher epoch and starts a write with the SAME operation_id
        let ep_b = sm.ensure_active_for_caller(&caller_b, Some(2)).unwrap();
        assert!(ep_b > ep_a);
        sm.try_begin_write(ep_b, "op-same").unwrap();

        // Late finish_write from Owner A's earlier epoch MUST NOT clear Owner B's active write slot!
        sm.finish_write(ep_a, "op-same");
        assert_eq!(
            sm.try_begin_write(ep_b, "op-other").unwrap_err().code,
            ErrorCode::Busy,
            "late finish_write from earlier epoch must not clear new owner's active write slot"
        );

        // Even if session's current_epoch advances independently, finishing with the slot's own
        // started_epoch + operation_id clears it cleanly without requiring equality to current_epoch.
        let _bumped = sm.bump_epoch();
        sm.finish_write(ep_b, "op-same");
        sm.try_begin_write(ep_b, "op-other").unwrap();
    }
}
