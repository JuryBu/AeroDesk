//! Thin stdio MCP bridge for `aero-desk`.
//!
//! Guarantees:
//! - Only `stdout` emits JSON-RPC MCP frames; all diagnostics go to `stderr`.
//! - Zero dependency on process current working directory (avoids UWP WindowsApps EPERM).
//! - Exposes ONLY capabilities actually implemented and advertised by the running daemon (4 tools in Phase 1A, up to 7 in Phase 1B, and `desktop_skill` as the 8th tool only when advertised).
//! - Persists `(caller, operation_id)` BEFORE forwarding mutating calls so stable-bound restarts can query unresolved ops.
//! - Routes `desktop_control` over an independent fast-lane control pipe connection.
//! - Reports daemon offline honestly without spawning daemon or falling back to legacy helpers.

pub mod bridge_store;
pub mod server;
pub mod tools;

pub use bridge_store::{BridgeOpEntry, BridgeOpStore};
pub use server::{McpBridgeConfig, McpStdioServer};
pub use tools::{phase1a_tools_list, tools_list_for_capabilities};
