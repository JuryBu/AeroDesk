//! CLI argument parsing for `aerodesk mcp` without relying on current working directory.

use std::env;
use std::io;
use std::sync::Arc;

use aerodesk_mcp::{McpBridgeConfig, McpStdioServer};
use aerodesk_protocol::{CallerCard, PipeClientFactory};

fn non_empty_trimmed(raw: Option<String>) -> Option<String> {
    raw.and_then(|s| {
        let t = s.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    })
}

/// Builds a lightweight contact-card caller identity from CLI flags or environment variables.
/// Unbound bridges receive a fresh UUIDv4 ephemeral id (never PID-based) so they never inherit
/// or collide with prior sessions across Windows PID reuse.
pub fn parse_mcp_caller(args: &[String]) -> CallerCard {
    let mut host = non_empty_trimmed(env::var("AERODESK_HOST").ok())
        .unwrap_or_else(|| "mcp-host".into());
    let mut client_id = non_empty_trimmed(env::var("AERODESK_CLIENT_ID").ok());
    let mut display_name = non_empty_trimmed(env::var("AERODESK_DISPLAY_NAME").ok());

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" if i + 1 < args.len() => {
                if let Some(v) = non_empty_trimmed(Some(args[i + 1].clone())) {
                    host = v;
                }
                i += 2;
            }
            "--client-id" if i + 1 < args.len() => {
                client_id = non_empty_trimmed(Some(args[i + 1].clone()));
                i += 2;
            }
            "--display-name" if i + 1 < args.len() => {
                display_name = non_empty_trimmed(Some(args[i + 1].clone()));
                i += 2;
            }
            _ => i += 1,
        }
    }

    match client_id {
        Some(stable_id) => CallerCard::new(host, stable_id, display_name, true),
        None => {
            let ephemeral = format!("ephemeral-{}", uuid::Uuid::new_v4());
            CallerCard::new(host, ephemeral, display_name, false)
        }
    }
}

pub fn run_mcp_bridge(args: &[String], factory: Arc<dyn PipeClientFactory>) -> Result<(), String> {
    let caller = parse_mcp_caller(args);
    let config = McpBridgeConfig::with_defaults(caller);
    let server = McpStdioServer::new(config, factory);
    let stdin = io::stdin();
    let stdout = io::stdout();
    server.run_stdio(stdin.lock(), stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_cli_flags_and_uses_uuid_for_ephemeral_bridges() {
        let stable = parse_mcp_caller(&[
            "--host".into(),
            " antigravity ".into(),
            "--client-id".into(),
            " conv-42 ".into(),
            "--display-name".into(),
            " 反重力 ".into(),
        ]);
        assert_eq!(stable.host, "antigravity");
        assert_eq!(stable.client_id, "conv-42");
        assert_eq!(stable.display_name.as_deref(), Some("反重力"));
        assert!(stable.stable_binding);

        let blank_id = parse_mcp_caller(&["--client-id".into(), "   ".into()]);
        assert!(!blank_id.stable_binding);
        assert!(blank_id.client_id.starts_with("ephemeral-"));

        let blank_id_2 = parse_mcp_caller(&[]);
        assert_ne!(blank_id.client_id, blank_id_2.client_id);
    }
}
