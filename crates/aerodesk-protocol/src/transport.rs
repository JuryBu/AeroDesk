use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;

use crate::types::{
    BeforeCondition, ElementRef, ExpectCondition, ObserveRequest, ObserveResult, OperationTarget,
    TargetContext,
};

type DisconnectProbe = Arc<dyn Fn() -> bool + Send + Sync>;

/// Shared cancellation/disconnect flag checked before every segmented SendInput chunk and UIA step.
#[derive(Clone, Default)]
pub struct DisconnectSignal {
    triggered: Arc<AtomicBool>,
    probe: Option<DisconnectProbe>,
}

impl fmt::Debug for DisconnectSignal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DisconnectSignal")
            .field("triggered", &self.triggered.load(Ordering::SeqCst))
            .field("has_probe", &self.probe.is_some())
            .finish()
    }
}

impl DisconnectSignal {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a disconnect signal backed by a synchronous on-demand liveness probe.
    /// When `probe()` returns `true` (peer disconnected), the signal latches `true` across all clones.
    pub fn with_probe(probe: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            triggered: Arc::new(AtomicBool::new(false)),
            probe: Some(Arc::new(probe)),
        }
    }

    pub fn trigger(&self) {
        self.triggered.store(true, Ordering::SeqCst);
    }

    pub fn is_triggered(&self) -> bool {
        if self.triggered.load(Ordering::SeqCst) {
            return true;
        }
        if let Some(probe) = &self.probe {
            if probe() {
                self.triggered.store(true, Ordering::SeqCst);
                return true;
            }
        }
        false
    }
}

/// Transport errors returned by Named Pipe client/server adapters.
#[derive(Debug, Error)]
pub enum PipeError {
    #[error("daemon pipe offline or unavailable: {0}")]
    Offline(String),
    #[error("pipe operation timed out: {0}")]
    Timeout(String),
    #[error("pipe disconnected mid-operation: {0}")]
    Disconnected(String),
    #[error("pipe I/O error: {0}")]
    Io(String),
}

/// Bidirectional single-connection JSONL pipe abstraction.
/// Implemented by `aerodesk-win32` over Windows Named Pipes and mocked in unit tests.
pub trait PipeConnection: Send {
    fn write_line(&mut self, line: &str) -> Result<(), PipeError>;
    fn read_line(&mut self, timeout: Duration) -> Result<String, PipeError>;
    fn disconnect_signal(&self) -> DisconnectSignal;
    /// Optional OS liveness probe for the connected peer process (used on disconnect to decide `stale_owner` vs release).
    fn peer_alive(&self) -> Option<bool> {
        None
    }
    fn close(&mut self);
}

/// Factory creating business and independent fast-lane control connections to the daemon.
pub trait PipeClientFactory: Send + Sync {
    /// Connects to the daemon for normal business RPCs (`hello`, `desktop_status`, `desktop_observe`, `desktop_act_batch`).
    fn connect_business(&self, timeout: Duration) -> Result<Box<dyn PipeConnection>, PipeError>;

    /// Opens an independent short-lived control connection (`desktop_control`, `daemon_shutdown`)
    /// so stop/pause commands never queue behind in-flight capture or typing.
    fn connect_control(&self, timeout: Duration) -> Result<Box<dyn PipeConnection>, PipeError>;
}

/// Visual state pushed to the lightweight Phase 1A edge-glow overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlowVisualState {
    /// Overlay completely hidden (idle, paused, user took over, disconnected, or shutdown).
    Hidden,
    /// Static monochrome Yogo iris soft pink edge glow (`#E598A0` -> `#F5BCC4`) indicating active desktop occupancy.
    ActiveMonochrome,
    /// Dynamic flowing pastel gradient edge glow (when dynamic mode is enabled).
    ActiveFlowing,
}

/// Execution result returned by the OS desktop backend for a single `type_text` step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeTextExecutionOutcome {
    /// Target verified before and after write; exact text matched.
    Confirmed { matched_text_len: usize },
    /// Precondition failed before any input was emitted.
    PreconditionFailed { actual_preview: String },
    /// Target reference is stale (window destroyed, recreated, or layout invalidated).
    StaleRef { reason: String },
    /// Multiple matching targets; caller must disambiguate.
    AmbiguousTarget { reason: String },
    /// Target is hard-forbidden (password manager, UAC/elevated, security center, registry/system destruction, payment/transfer).
    HardForbidden { reason: String },
    /// Human moved mouse, pressed key, or triggered emergency stop during input.
    UserTakeover {
        /// Some(n) only when the backend actually read back and verified prefix length; None means unverified -> caller reports unknown.
        verified_prefix_chars: Option<usize>,
    },
    /// Client bridge disconnected or backend timed out while write was in flight; outcome cannot be assumed rolled back.
    UnknownInFlight { reason: String },
    /// Backend failed cleanly before emitting any input.
    FailedNoEffect { reason: String },
}

/// Abstraction bridging daemon state/policy (`aerodesk-state`) to the Windows engine (`aerodesk-win32` + `aerodesk-uia`).
pub trait DesktopBackend: Send + Sync {
    fn ocr_available(&self) -> bool;

    fn observe(&self, req: &ObserveRequest, control_epoch: u64) -> ObserveResult;

    /// Checks whether a target is currently hard-forbidden before writing (legacy convenience hook).
    fn check_hard_forbidden(&self, target: &OperationTarget) -> Option<String>;

    /// Inspects objective target process/window facts so the daemon's single `MinimalPolicy` can adjudicate.
    fn inspect_target_context(&self, _target: &OperationTarget) -> Option<TargetContext> {
        None
    }

    /// Executes `type_text`: UIA locates/verifies/reads back, Win32 emits segmented Unicode SendInput
    /// while checking both `control_epoch` and `disconnect` before every chunk.
    fn execute_type_text(
        &self,
        target: &ElementRef,
        text: &str,
        before: Option<&BeforeCondition>,
        expect: Option<&ExpectCondition>,
        control_epoch: u64,
        disconnect: &DisconnectSignal,
    ) -> TypeTextExecutionOutcome;

    /// Immediately aborts any in-flight input and releases only keys/buttons pressed by AeroDesk.
    fn emergency_stop_and_release_keys(&self, new_epoch: u64);

    /// Updates the lightweight edge glow indicator (must never block input/stop paths).
    fn set_glow_state(&self, state: GlowVisualState);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn with_probe_latches_true_across_clones_and_skips_reprobing() {
        let calls = Arc::new(AtomicUsize::new(0));
        let disconnected = Arc::new(AtomicBool::new(false));
        let c = Arc::clone(&calls);
        let d = Arc::clone(&disconnected);

        let sig = DisconnectSignal::with_probe(move || {
            c.fetch_add(1, Ordering::SeqCst);
            d.load(Ordering::SeqCst)
        });
        let cloned = sig.clone();

        assert!(!sig.is_triggered());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        disconnected.store(true, Ordering::SeqCst);
        assert!(sig.is_triggered());
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Latched true across clones: subsequent checks short-circuit without calling probe again.
        assert!(sig.is_triggered());
        assert!(cloned.is_triggered());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(format!("{sig:?}").contains("has_probe: true"));

        let plain = DisconnectSignal::new();
        assert!(!plain.is_triggered());
        plain.trigger();
        assert!(plain.is_triggered());
    }
}
