//! AeroDesk daemon core state machine:
//! - Minimal anti-safety-addiction policy (`policy`)
//! - Persistent idempotent operation ledger (`ledger`)
//! - Machine-wide single-owner session & `control_epoch` manager (`session`)
//! - Protocol RPC dispatcher (`dispatcher`)

pub mod coords;
pub mod dispatcher;
pub mod ledger;
pub mod policy;
pub mod session;

pub use aerodesk_protocol::TargetContext;
pub use coords::ImageRegistry;
pub use dispatcher::{DaemonConfig, DaemonDispatcher};
pub use ledger::{BeginOperationOutcome, OperationLedger};
pub use policy::{MinimalPolicy, PolicyDecision};
pub use session::{GlobalMutexHandle, GlobalMutexProvider, LocalTestMutexProvider, SessionManager, SessionState};
