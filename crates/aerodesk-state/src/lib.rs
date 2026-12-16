//! AeroDesk daemon core state machine:
//! - Minimal anti-safety-addiction policy (`policy`)
//! - Persistent idempotent operation ledger (`ledger`)
//! - Machine-wide single-owner session & `control_epoch` manager (`session`)
//! - Protocol RPC dispatcher (`dispatcher`)

pub mod coords;
pub mod dispatcher;
pub mod ledger;
pub mod policy;
pub mod remote_guard;
pub mod session;
pub mod skill_store;

pub use aerodesk_protocol::TargetContext;
pub use coords::ImageRegistry;
pub use dispatcher::{DaemonConfig, DaemonDispatcher};
pub use ledger::{BeginOperationOutcome, OperationLedger};
pub use policy::{MinimalPolicy, PolicyDecision};
pub use remote_guard::{
    RemoteControlGuard, CATLINK_REMOTE_GLOBAL_EVENT_NAME, CATLINK_REMOTE_LOCAL_EVENT_NAME,
    DEFAULT_APOLLO_SERVERINFO_ADDR,
};
pub use session::{
    GlobalMutexHandle, GlobalMutexProvider, LocalTestMutexProvider, SessionManager, SessionState,
};
pub use skill_store::SkillStore;
