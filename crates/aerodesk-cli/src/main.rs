//! Unified `aerodesk.exe` entry point supporting `daemon`, `mcp`, `uia-worker`, and `shutdown`.

mod daemon_loop;
mod mcp_cmd;
mod windows_daemon;

use aerodesk_protocol::DataPaths;
use aerodesk_win32::WinPipeClient;
use std::sync::Arc;
use std::time::Duration;

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let paths = DataPaths::resolve_default();
    if !paths.root.is_absolute() {
        return Err("AeroDesk 数据目录必须使用绝对路径".into());
    }
    let client = || WinPipeClient::new().map_err(|error| error.to_string());
    match args.first().map(String::as_str) {
        Some("daemon") if args.len() == 1 => windows_daemon::daemon(&paths),
        Some("mcp") => mcp_cmd::run_mcp_bridge(&args[1..], Arc::new(client()?)),
        Some("uia-worker") if args.len() == 1 => aerodesk_uia::run_worker(),
        Some("shutdown") if args.len() == 1 => {
            daemon_loop::send_shutdown_command(&client()?, &paths, Duration::from_secs(4))
        }
        _ => Err("用法：aerodesk <daemon|mcp|uia-worker|shutdown>".into()),
    }
}

#[cfg(test)]
mod e2e_headless_tests;
