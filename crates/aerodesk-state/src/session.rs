use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use aerodesk_protocol::{CallerCard, ErrorCode, NextHint, PublicOwnerSummary};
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

struct ActiveOwnership {
    caller: CallerCard,
    /// Core control state (`Active`, `Paused`, or `UserTakeover`). Never overwritten by disconnect.
    control_state: SessionState,
    /// Orthogonal flag indicating the owning live client lost its connection (`stale_owner`).
    connection_stale: bool,
    /// Active business connection id currently bound to this ownership, preventing late disconnect races.
    active_connection_id: Option<u64>,
    /// Prevents concurrent writes from the same caller from interleaving keystrokes.
    in_flight_write_op: Option<String>,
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
}

impl SessionManager {
    pub fn new(mutex_provider: Arc<dyn GlobalMutexProvider>) -> Self {
        Self {
            mutex_provider,
            control_epoch: Arc::new(AtomicU64::new(1)),
            ownership: None,
            remote_hold: false,
            remote_reason: None,
        }
    }

    pub fn is_remote_held(&self) -> bool {
        self.remote_hold
    }

    pub fn remote_reason(&self) -> Option<&str> {
        self.remote_reason.as_deref()
    }

    /// Engages or releases lower-level remote-control priority hold.
    /// Engaging immediately bumps `control_epoch` and drops any active AI ownership & OS mutex.
    /// Releasing clears the hold back to `Idle` and NEVER auto-resumes prior AI sessions.
    pub fn set_remote_hold(&mut self, active: bool, reason: Option<String>) -> u64 {
        if active {
            self.remote_hold = true;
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
        self.ownership.as_ref().map(|o| PublicOwnerSummary {
            host: o.caller.host.clone(),
            label: o.caller.public_label(),
            state: o.effective_state().as_str().into(),
            control_epoch: epoch,
            since_utc: Some(o.since_utc.clone()),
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
                message: self
                    .remote_reason
                    .clone()
                    .unwrap_or_else(|| "远控会话正在接管桌面，AeroDesk 已让手".into()),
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

            if connection_id.is_some() {
                current.active_connection_id = connection_id;
            }
            let was_stale = current.connection_stale;
            current.connection_stale = false;

            match current.control_state {
                SessionState::Active => {
                    // When recovering from a live-disconnect `StaleOwner`, advance epoch so any old
                    // connection's stale-process monitor loop observes the new epoch and exits immediately.
                    if was_stale {
                        return Ok(self.bump_epoch());
                    }
                    return Ok(self.current_epoch());
                }
                SessionState::UserTakeover => {
                    return Err(OwnershipError {
                        code: ErrorCode::UserControl,
                        next: NextHint::ObserveAfterResume,
                        message: "Control was handed back to the user; release this session or obtain user approval to continue, then re-observe.".into(),
                        owner: self.public_owner_summary(),
                    });
                }
                SessionState::Paused => {
                    return Err(OwnershipError {
                        code: ErrorCode::UserControl,
                        next: NextHint::ObserveAfterResume,
                        message: "Session is paused; call desktop_control(resume) and re-observe before continuing.".into(),
                        owner: self.public_owner_summary(),
                    });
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
            connection_stale: false,
            active_connection_id: connection_id,
            in_flight_write_op: None,
            since_utc: Utc::now().to_rfc3339(),
            _global_lock: lock,
        });
        Ok(new_epoch)
    }

    /// Prevents concurrent writes from the same caller from interleaving inputs.
    pub fn try_begin_write(&mut self, operation_id: &str) -> Result<(), OwnershipError> {
        let Some(current) = self.ownership.as_mut() else {
            return Err(OwnershipError {
                code: ErrorCode::NotOwner,
                next: NextHint::Reobserve,
                message: "No active desktop session.".into(),
                owner: None,
            });
        };
        if let Some(active_op) = current.in_flight_write_op.as_deref() {
            return Err(OwnershipError {
                code: ErrorCode::Busy,
                next: NextHint::WaitOwner,
                message: format!(
                    "Another write operation ('{active_op}') is already in flight for this session."
                ),
                owner: self.public_owner_summary(),
            });
        }
        current.in_flight_write_op = Some(operation_id.to_string());
        Ok(())
    }

    pub fn finish_write(&mut self, operation_id: &str) {
        if let Some(current) = self.ownership.as_mut() {
            if current.in_flight_write_op.as_deref() == Some(operation_id) {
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
            }
            current.in_flight_write_op = None;
        }
        new_epoch
    }

    /// Marks physical user takeover (human always takes priority regardless of active caller).
    pub fn mark_user_takeover(&mut self) -> u64 {
        let new_epoch = self.bump_epoch();
        if let Some(current) = &mut self.ownership {
            current.control_state = SessionState::UserTakeover;
            current.in_flight_write_op = None;
        }
        new_epoch
    }

    /// Applies an already-bumped lock-free takeover epoch into session state without bumping twice.
    pub fn sync_pending_takeover_without_bump(&mut self) {
        if let Some(current) = &mut self.ownership {
            current.control_state = SessionState::UserTakeover;
            current.in_flight_write_op = None;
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
            current.in_flight_write_op = None;
        } else {
            self.ownership = None;
        }
        Some(new_epoch)
    }

    /// Pauses current session (owner only).
    pub fn pause(&mut self, caller: &CallerCard) -> Result<u64, OwnershipError> {
        self.verify_owner(caller)?;
        let new_epoch = self.bump_epoch();
        if let Some(current) = &mut self.ownership {
            // Preserve UserTakeover if human already took over; never downgrade UserTakeover to Paused.
            if current.control_state != SessionState::UserTakeover {
                current.control_state = SessionState::Paused;
            }
            current.in_flight_write_op = None;
        }
        Ok(new_epoch)
    }

    /// Resumes a `Paused` session (owner only).
    /// Per docs/03: a model/bridge CANNOT unilaterally clear `UserTakeover` via `desktop_control(resume)`.
    pub fn resume_paused(&mut self, caller: &CallerCard) -> Result<u64, OwnershipError> {
        if self.remote_hold {
            return Err(OwnershipError {
                code: ErrorCode::UserControl,
                next: NextHint::ObserveAfterResume,
                message: self
                    .remote_reason
                    .clone()
                    .unwrap_or_else(|| "远控会话正在接管桌面，无法恢复 AI 控制".into()),
                owner: None,
            });
        }
        self.verify_owner(caller)?;
        if let Some(current) = &self.ownership {
            if current.control_state == SessionState::UserTakeover {
                return Err(OwnershipError {
                    code: ErrorCode::UserControl,
                    next: NextHint::ObserveAfterResume,
                    message: "Model cannot unilaterally clear human takeover; wait for explicit user approval or call release to end this session.".into(),
                    owner: self.public_owner_summary(),
                });
            }
        }
        let new_epoch = self.bump_epoch();
        if let Some(current) = &mut self.ownership {
            current.control_state = SessionState::Active;
            current.connection_stale = false;
        }
        Ok(new_epoch)
    }

    /// Explicit user-approved resume (invoked by local control bar / Winter user confirmation).
    pub fn approve_user_resume(&mut self, caller: &CallerCard) -> Result<u64, OwnershipError> {
        if self.remote_hold {
            return Err(OwnershipError {
                code: ErrorCode::UserControl,
                next: NextHint::ObserveAfterResume,
                message: self
                    .remote_reason
                    .clone()
                    .unwrap_or_else(|| "远控会话正在接管桌面，无法恢复 AI 控制".into()),
                owner: None,
            });
        }
        self.verify_owner(caller)?;
        let new_epoch = self.bump_epoch();
        if let Some(current) = &mut self.ownership {
            current.control_state = SessionState::Active;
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

        // Owner can pause & resume Paused state
        let ep2 = sm.pause(&caller_a).unwrap();
        assert!(ep2 > ep1);
        assert_eq!(sm.state(), SessionState::Paused);
        let ep3 = sm.resume_paused(&caller_a).unwrap();
        assert!(ep3 > ep2);
        assert_eq!(sm.state(), SessionState::Active);

        // Human takeover cannot be downgraded by pause or cleared by model resume_paused
        sm.mark_user_takeover();
        assert_eq!(sm.state(), SessionState::UserTakeover);
        sm.pause(&caller_a).unwrap();
        assert_eq!(sm.state(), SessionState::UserTakeover);
        assert_eq!(
            sm.resume_paused(&caller_a).unwrap_err().code,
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

        // Releasing remote hold returns to Idle without restoring prior session
        sm.set_remote_hold(false, None);
        assert!(!sm.is_remote_held());
        assert_eq!(sm.state(), SessionState::Idle);
        assert!(!sm.is_owner(&caller_a));
        assert!(!provider.is_held());
    }
}
