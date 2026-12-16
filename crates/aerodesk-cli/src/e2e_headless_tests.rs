use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use aerodesk_mcp::{McpBridgeConfig, McpStdioServer};
use aerodesk_protocol::{
    BeforeCondition, CallerCard, DataPaths, DesktopBackend, DisconnectSignal, ElementRef,
    ExpectCondition, GlowVisualState, ObserveRequest, ObserveResult, OperationTarget,
    PipeClientFactory, PipeConnection, PipeError, TypeTextExecutionOutcome, UiElementSummary,
    WindowSummary,
};
use aerodesk_state::{
    DaemonConfig, DaemonDispatcher, LocalTestMutexProvider, MinimalPolicy, OperationLedger,
};
use serde_json::Value;

use crate::daemon_loop::{send_shutdown_command, serve_connection};

/// In-memory duplex JSONL pipe pair faithfully exercising the full MCP -> JSONL -> DaemonDispatcher stack.
struct QueueEndpoint {
    queue: Mutex<VecDeque<String>>,
    closed: AtomicBool,
    cv: Condvar,
}

impl QueueEndpoint {
    fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            closed: AtomicBool::new(false),
            cv: Condvar::new(),
        }
    }

    fn push(&self, line: String) -> Result<(), PipeError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(PipeError::Disconnected("peer closed".into()));
        }
        let mut q = self.queue.lock().unwrap();
        q.push_back(line);
        self.cv.notify_all();
        Ok(())
    }

    fn pop(&self, timeout: Duration) -> Result<String, PipeError> {
        let mut q = self.queue.lock().unwrap();
        if let Some(item) = q.pop_front() {
            return Ok(item);
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err(PipeError::Disconnected("EOF".into()));
        }
        let (mut q, wait_res) = self.cv.wait_timeout(q, timeout).unwrap();
        if let Some(item) = q.pop_front() {
            return Ok(item);
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err(PipeError::Disconnected("EOF".into()));
        }
        if wait_res.timed_out() {
            return Err(PipeError::Timeout("read timed out".into()));
        }
        Err(PipeError::Disconnected("closed".into()))
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.cv.notify_all();
    }
}

struct DuplexPipeConn {
    tx: Arc<QueueEndpoint>,
    rx: Arc<QueueEndpoint>,
    disconnect: DisconnectSignal,
    drop_reply_once: Arc<AtomicBool>,
}

impl PipeConnection for DuplexPipeConn {
    fn write_line(&mut self, line: &str) -> Result<(), PipeError> {
        if self.disconnect.is_triggered() {
            return Err(PipeError::Disconnected("closed".into()));
        }
        self.tx.push(line.to_string())
    }

    fn read_line(&mut self, timeout: Duration) -> Result<String, PipeError> {
        let line = self.rx.pop(timeout)?;
        if self
            .drop_reply_once
            .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.close();
            return Err(PipeError::Disconnected(
                "simulated transport drop after write completed".into(),
            ));
        }
        Ok(line)
    }

    fn disconnect_signal(&self) -> DisconnectSignal {
        self.disconnect.clone()
    }

    fn close(&mut self) {
        self.disconnect.trigger();
        self.tx.close();
        self.rx.close();
    }
}

struct InMemoryDaemonFactory {
    dispatcher: Arc<DaemonDispatcher>,
    shutdown_flag: Arc<AtomicBool>,
    drop_next_business_reply: Arc<AtomicBool>,
}

impl PipeClientFactory for InMemoryDaemonFactory {
    fn connect_business(&self, _timeout: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
        if self.shutdown_flag.load(Ordering::SeqCst) {
            return Err(PipeError::Offline("daemon stopped".into()));
        }
        self.spawn_pair(Arc::clone(&self.drop_next_business_reply))
    }

    fn connect_control(&self, _timeout: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
        if self.shutdown_flag.load(Ordering::SeqCst) {
            return Err(PipeError::Offline("daemon stopped".into()));
        }
        self.spawn_pair(Arc::new(AtomicBool::new(false)))
    }
}

impl InMemoryDaemonFactory {
    fn spawn_pair(
        &self,
        drop_reply_once: Arc<AtomicBool>,
    ) -> Result<Box<dyn PipeConnection>, PipeError> {
        let c2s = Arc::new(QueueEndpoint::new());
        let s2c = Arc::new(QueueEndpoint::new());
        let client_conn = Box::new(DuplexPipeConn {
            tx: Arc::clone(&c2s),
            rx: Arc::clone(&s2c),
            disconnect: DisconnectSignal::new(),
            drop_reply_once,
        });
        let server_conn = Box::new(DuplexPipeConn {
            tx: s2c,
            rx: c2s,
            disconnect: DisconnectSignal::new(),
            drop_reply_once: Arc::new(AtomicBool::new(false)),
        });
        let disp = Arc::clone(&self.dispatcher);
        let sd = Arc::clone(&self.shutdown_flag);
        thread::spawn(move || {
            serve_connection(server_conn, disp, sd, Duration::from_millis(50));
        });
        Ok(client_conn)
    }
}

struct SimNotepadBackend {
    buffer: Mutex<String>,
    writes: AtomicUsize,
    glow: Mutex<GlowVisualState>,
    midpoint: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl SimNotepadBackend {
    fn new() -> Self {
        Self {
            buffer: Mutex::new(String::new()),
            writes: AtomicUsize::new(0),
            glow: Mutex::new(GlowVisualState::Hidden),
            midpoint: Mutex::new(None),
        }
    }
}

impl DesktopBackend for SimNotepadBackend {
    fn ocr_available(&self) -> bool {
        false
    }

    fn observe(&self, _req: &ObserveRequest, control_epoch: u64) -> ObserveResult {
        let val = self.buffer.lock().unwrap().clone();
        ObserveResult {
            ok: true,
            page_url: None,
            copied_to_clipboard: false,
            skill_hints: Vec::new(),
            snapshot_id: Some("s8".into()),
            control_epoch: Some(control_epoch),
            window: Some(WindowSummary {
                window_id: "w7".into(),
                hwnd: 1001,
                pid: 5555,
                app: "notepad.exe".into(),
                title: "无标题 - 记事本".into(),
                focused: true,
                non_activating: false,
                bounds: [0, 0, 800, 600],
            }),
            elements: vec![UiElementSummary {
                element_ref: ElementRef::parse("@s8:e2").unwrap(),
                role: "Document".into(),
                invokable: None,
                enabled: None,
                selected: None,
                checked: None,
                expanded: None,
                aria_role: None,
                name: "文本编辑器".into(),
                value_preview: Some(val),
                editable: true,
                focused: true,
                bounds: [10, 40, 780, 550],
            }],
            image: None,
            truncated: false,
            code: None,
            message: None,
            next: None,
            owner: None,
        }
    }

    fn check_hard_forbidden(&self, _target: &OperationTarget) -> Option<String> {
        None
    }

    fn execute_type_text(
        &self,
        target: &ElementRef,
        text: &str,
        before: Option<&BeforeCondition>,
        expect: Option<&ExpectCondition>,
        _control_epoch: u64,
        disconnect: &DisconnectSignal,
    ) -> TypeTextExecutionOutcome {
        if target.snapshot_id != "s8" || target.element_id != "e2" {
            return TypeTextExecutionOutcome::StaleRef {
                reason: "并非观察到的编辑框".into(),
            };
        }
        if disconnect.is_triggered() {
            return TypeTextExecutionOutcome::UnknownInFlight {
                reason: "disconnected before typing".into(),
            };
        }
        let mut buf = self.buffer.lock().unwrap();
        if let Some(cond) = before {
            if let Some(expected_before) = cond.value_equals.as_deref() {
                if buf.as_str() != expected_before {
                    return TypeTextExecutionOutcome::PreconditionFailed {
                        actual_preview: buf.clone(),
                    };
                }
            }
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        if let Some(signal) = self.midpoint.lock().unwrap().take() {
            buf.extend(text.chars().take(2));
            signal.send(()).unwrap();
            let started = std::time::Instant::now();
            while !disconnect.is_triggered() && started.elapsed() < Duration::from_secs(3) {
                thread::sleep(Duration::from_millis(2));
            }
            if disconnect.is_triggered() {
                return TypeTextExecutionOutcome::UnknownInFlight {
                    reason: "目标已收到前两个字，桥已中断".into(),
                };
            }
        }
        buf.push_str(text);
        if let Some(cond) = expect {
            if let Some(expected_after) = cond.value_equals.as_deref() {
                if buf.as_str() != expected_after {
                    return TypeTextExecutionOutcome::UnknownInFlight {
                        reason: "post-write readback mismatch".into(),
                    };
                }
            }
        }
        TypeTextExecutionOutcome::Confirmed {
            matched_text_len: text.chars().count(),
        }
    }

    fn emergency_stop_and_release_keys(&self, _new_epoch: u64) {}

    fn set_glow_state(&self, state: GlowVisualState) {
        *self.glow.lock().unwrap() = state;
    }
}

fn call_mcp(server: &mut McpStdioServer, req_json: &str) -> Value {
    server
        .handle_jsonrpc_line(req_json)
        .expect("JSON-RPC reply")
}

#[path = "pipe_tests.rs"]
mod pipe_tests;

#[test]
fn changing_only_scope_conflicts_without_an_extra_write() {
    use aerodesk_protocol::{IpcChannelKind, IpcRequest};
    use serde_json::json;

    let root = std::env::temp_dir().join(format!("aerodesk-scope-{}", uuid::Uuid::new_v4()));
    let paths = DataPaths::from_root(&root);
    let backend = Arc::new(SimNotepadBackend::new());
    let dispatcher = DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&paths.ledger_file),
        backend.clone(),
    );
    let caller = CallerCard::new("codex", "scope-test", None, true);
    let send = |id, method: &str, params| {
        dispatcher
            .handle_request(
                IpcRequest {
                    id,
                    method: method.into(),
                    params,
                    caller: Some(caller.clone()),
                    channel: IpcChannelKind::Business,
                },
                &DisconnectSignal::new(),
            )
            .result
            .unwrap()
    };
    let observed = send(1, "desktop_observe", json!({"view":"tree"}));
    let original = json!({
        "operation_id":"scope-test",
        "steps":[{"action":"type_text","target":{"ref":observed["elements"][0]["ref"]},
            "text":"春天来了","before":{"value_equals":""},"expect":{"value_equals":"春天来了"}}]
    });
    let first = send(2, "desktop_act_batch", original.clone());
    assert_eq!(first["phase"], "succeeded", "{first}");
    assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
    let mut changed = original.clone();
    changed["scope"] = json!({"mode":"read_only"});
    let conflict = send(3, "desktop_act_batch", changed);
    assert_eq!(conflict["code"], "operation_conflict", "{conflict}");
    assert_eq!(conflict["execution_attempts"], 1);
    assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
    let repeated = send(4, "desktop_act_batch", original);
    assert_eq!(repeated["phase"], "succeeded");
    assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
    assert_eq!(*backend.buffer.lock().unwrap(), "春天来了");
    dispatcher.force_shutdown_cleanup();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn full_stack_scenarios_1_2_3a_4_and_shutdown_honesty() {
    let root = std::env::temp_dir()
        .join("aerodesk_tests")
        .join(format!("e2e_{}", uuid::Uuid::new_v4()));
    let paths = DataPaths::from_root(&root);
    let backend = Arc::new(SimNotepadBackend::new());
    let dispatcher = Arc::new(DaemonDispatcher::new(
        DaemonConfig {
            session_id: 1,
            dynamic_glow_enabled: false,
            glow_enabled: true,
        },
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&paths.ledger_file),
        backend.clone(),
    ));
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let drop_next = Arc::new(AtomicBool::new(false));

    let factory = Arc::new(InMemoryDaemonFactory {
        dispatcher: Arc::clone(&dispatcher),
        shutdown_flag: Arc::clone(&shutdown_flag),
        drop_next_business_reply: Arc::clone(&drop_next),
    });

    let caller_a = CallerCard::new("antigravity", "conv-main", Some("反重力".into()), true);
    let caller_b = CallerCard::new("codex", "conv-second", Some("Codex".into()), true);

    let mut mcp_a = McpStdioServer::new(
        McpBridgeConfig {
            caller: caller_a.clone(),
            data_paths: paths.clone(),
            enforced_scope: None,
            connect_timeout: Duration::from_secs(1),
            rpc_timeout: Duration::from_secs(2),
        },
        factory.clone(),
    );
    let mut mcp_b = McpStdioServer::new(
        McpBridgeConfig {
            caller: caller_b,
            data_paths: paths.clone(),
            enforced_scope: None,
            connect_timeout: Duration::from_secs(1),
            rpc_timeout: Duration::from_secs(2),
        },
        factory.clone(),
    );

    let init = call_mcp(
        &mut mcp_a,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "aero-desk");
    let list = call_mcp(
        &mut mcp_a,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
    );
    let mut names: Vec<_> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "desktop_act_batch",
            "desktop_control",
            "desktop_observe",
            "desktop_skill",
            "desktop_status"
        ]
    );

    // 1. Observe + write "春天来了" while simulating receipt drop (Scenario 1 + 3A combined!)
    let obs = call_mcp(
        &mut mcp_a,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"view":"tree"}}}"#,
    );
    assert_eq!(obs["result"]["structuredContent"]["ok"], true);
    assert_eq!(
        *backend.glow.lock().unwrap(),
        GlowVisualState::ActiveMonochrome
    );

    // Scenario 4: Second client B sees busy, NEVER sees A's window title, and dropping B NEVER interrupts A!
    let obs_b = call_mcp(
        &mut mcp_b,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"view":"tree"}}}"#,
    );
    let sc_b = &obs_b["result"]["structuredContent"];
    assert_eq!(sc_b["ok"], false);
    assert_eq!(sc_b["code"], "busy");
    assert!(sc_b.get("window").is_none());
    drop(mcp_b);
    thread::sleep(Duration::from_millis(80));
    assert_eq!(
        *backend.glow.lock().unwrap(),
        GlowVisualState::ActiveMonochrome
    );

    // Scenario 3A: Drop reply after write completes -> bridge reports unknown, then reconnect & query original op_id
    for (index, reference) in ["@s7:e2", "@s8:e3"].into_iter().enumerate() {
        let request = serde_json::json!({
            "jsonrpc":"2.0","id":100 + index,"method":"tools/call",
            "params":{"name":"desktop_act_batch","arguments":{
                "operation_id":format!("wrong-target-{index}"),
                "steps":[{"action":"type_text","target":{"ref":reference},"text":"春天来了",
                    "before":{"value_equals":""},"expect":{"value_equals":"春天来了"}}]
            }}
        });
        let wrong = call_mcp(&mut mcp_a, &request.to_string());
        assert_eq!(
            wrong["result"]["structuredContent"]["code"], "stale_ref",
            "{wrong}"
        );
        assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
        assert!(backend.buffer.lock().unwrap().is_empty());
    }
    drop_next.store(true, Ordering::SeqCst);
    let lost = call_mcp(
        &mut mcp_a,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"desktop_act_batch","arguments":{"operation_id":"draft-17","steps":[{"action":"type_text","target":{"ref":"@s8:e2"},"before":{"value_equals":""},"text":"春天来了","expect":{"value_equals":"春天来了"}}]}}}"#,
    );
    assert_eq!(lost["result"]["structuredContent"]["phase"], "unknown");
    assert_eq!(backend.buffer.lock().unwrap().as_str(), "春天来了");
    assert_eq!(backend.writes.load(Ordering::SeqCst), 1);

    // Restart MCP bridge A with same stable binding -> desktop_status("draft-17") recovers confirmed receipt
    // AND pending_operations is strictly empty (no self-contradictory ghost Unknown)!
    let mut mcp_a_restarted = McpStdioServer::new(
        McpBridgeConfig {
            caller: caller_a,
            data_paths: paths.clone(),
            enforced_scope: None,
            connect_timeout: Duration::from_secs(1),
            rpc_timeout: Duration::from_secs(2),
        },
        factory.clone(),
    );
    let recovered = call_mcp(
        &mut mcp_a_restarted,
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"desktop_status","arguments":{"operation_id":"draft-17"}}}"#,
    );
    let op = &recovered["result"]["structuredContent"]["operation"];
    assert_eq!(op["ok"], true);
    assert_eq!(op["phase"], "succeeded");
    assert_eq!(op["effect"], "confirmed");
    assert!(
        recovered["result"]["structuredContent"]["pending_operations"]
            .as_array()
            .map(|a| a.is_empty())
            .unwrap_or(true),
        "resolved draft-17 must not linger in pending_operations"
    );
    assert_eq!(backend.writes.load(Ordering::SeqCst), 1);

    // Scenario 2 async takeover callback: immediately clears glow and bumps epoch without waiting for next type_text
    let old_epoch = dispatcher.epoch_handle().load(Ordering::SeqCst);
    let new_epoch = dispatcher.on_physical_user_takeover();
    assert!(new_epoch > old_epoch);
    assert_eq!(*backend.glow.lock().unwrap(), GlowVisualState::Hidden);

    // Release & shutdown -> subsequent MCP status reports honest daemon_offline
    let _ = call_mcp(
        &mut mcp_a_restarted,
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"desktop_control","arguments":{"action":"release"}}}"#,
    );
    send_shutdown_command(factory.as_ref(), &paths, Duration::from_secs(1)).unwrap();
    assert!(shutdown_flag.load(Ordering::SeqCst));
    assert!(paths.stopped_marker_file.exists());

    let offline = call_mcp(
        &mut mcp_a_restarted,
        r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"desktop_status","arguments":{}}}"#,
    );
    assert_eq!(offline["result"]["structuredContent"]["online"], false);
    assert_eq!(
        offline["result"]["structuredContent"]["code"],
        "daemon_offline"
    );

    let _ = std::fs::remove_dir_all(&root);
}
