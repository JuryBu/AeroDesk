use std::collections::HashSet;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use aerodesk_protocol::{
    decode_jsonl_line, encode_jsonl_line, is_monitor_fault_message,
    with_approval_unavailable_guidance, with_interrupt_guidance, with_monitor_fault_guidance,
    with_user_declined_guidance, ActBatchRequest, ActBatchResult,
    ActionEffect, ActionPhase, AuthorizationScope, CallerCard, ControlAction, ControlRequest,
    DataPaths, DisconnectSignal, ErrorCode, HelloParams, HelloResult, IpcChannelKind, IpcRequest,
    IpcResponse, LaunchAppRequest, LaunchAppResult, NextHint, ObserveRequest, ObserveResult,
    OperationRecordSummary, PipeClientFactory, PipeConnection, PipeError, PostObserveSnapshot,
    PublicOwnerSummary, SkillAction, SkillHint,
    SkillRequest, SkillResult, SkillStatus, StatusRequest, StatusResult, WindowsRequest,
    WindowsResult, ZoomRequest, ZoomResult, MCP_SERVER_NAME, PROTOCOL_VERSION,
};
use serde_json::{json, Value};

use crate::bridge_store::BridgeOpStore;
use crate::tools::tools_list_for_capabilities;

const SUPPORTED_MCP_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const MCP_SERVER_INSTRUCTIONS: &str = concat!(
    "任务结束调用 desktop_control(action=\"release\") 还手前，先顺手复原现场：",
    "关闭自己新开的临时窗口或标签页（全自开浏览器可整窗关闭，借用原有浏览器仅关自开标签页）、",
    "收起自开面板、将原后台/托盘软件收回最小化并尽量切回原窗口；",
    "切勿关闭交付物结果窗、原有窗口/标签或归属不明的窗口。"
);

#[derive(Debug, Clone)]
pub struct McpBridgeConfig {
    pub caller: CallerCard,
    pub data_paths: DataPaths,
    /// Authoritative task scope bound by the host/bridge (model arguments can never widen this).
    pub enforced_scope: Option<AuthorizationScope>,
    pub connect_timeout: Duration,
    pub rpc_timeout: Duration,
}

impl McpBridgeConfig {
    pub fn with_defaults(caller: CallerCard) -> Self {
        Self {
            caller,
            data_paths: DataPaths::resolve_default(),
            enforced_scope: None,
            connect_timeout: Duration::from_secs(3),
            rpc_timeout: Duration::from_secs(30),
        }
    }
}

/// Strictly distinguishes pre-send connect failures (zero bytes transmitted) from in-flight transport errors
/// so `desktop_act_batch` never misclassifies an interrupted write as safely unexecuted.
#[derive(Debug)]
enum RpcSendError {
    ConnectFailed(PipeError),
    InFlight(PipeError),
}

/// Thin stdio JSON-RPC 2.0 MCP server bridging host tool calls to the AeroDesk daemon over Named Pipe.
pub struct McpStdioServer {
    config: McpBridgeConfig,
    pipe_factory: Arc<dyn PipeClientFactory>,
    business_conn: Option<Box<dyn PipeConnection>>,
    /// Shared slot exposing the active business connection's DisconnectSignal only while a mutating/observing call is in flight,
    /// so `stdin` EOF aborts the in-flight pipe without spawning idle background polling threads.
    active_disconnect_slot: Option<Arc<Mutex<Option<DisconnectSignal>>>>,
    /// Shared stdin EOF flag serialized under `active_disconnect_slot` so EOF during `hello`/pre-send
    /// deterministically aborts with zero business writes and no reconnect attempts.
    eof_reached: Option<Arc<AtomicBool>>,
    op_store: BridgeOpStore,
    next_ipc_id: u64,
    last_ocr_available: bool,
    last_capabilities: Vec<String>,
    /// Session-level dedup of already-surfaced `(skill_id, version)` hints across
    /// `desktop_windows`, `desktop_launch_app`, `desktop_observe`, and `post_observe`
    /// so repeated calls in one session do not spam identical long hint paragraphs.
    surfaced_skills: HashSet<(String, u64)>,
}

impl McpStdioServer {
    pub fn new(config: McpBridgeConfig, pipe_factory: Arc<dyn PipeClientFactory>) -> Self {
        let op_store = BridgeOpStore::load_for_caller(&config.data_paths.root, &config.caller);
        Self {
            config,
            pipe_factory,
            business_conn: None,
            active_disconnect_slot: None,
            eof_reached: None,
            op_store,
            next_ipc_id: 1,
            last_ocr_available: false,
            last_capabilities: Vec::new(),
            surfaced_skills: HashSet::new(),
        }
    }

    fn dedup_skill_hints(&mut self, hints: &mut Vec<SkillHint>) {
        if hints.is_empty() {
            return;
        }
        hints.retain(|h| self.surfaced_skills.insert((h.skill_id.clone(), h.version)));
    }

    fn is_eof(&self) -> bool {
        self.eof_reached
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    fn scope_denies_write(&self) -> bool {
        matches!(
            self.config.enforced_scope,
            Some(AuthorizationScope::ReadOnly)
                | Some(AuthorizationScope::Restricted {
                    allow_write: false,
                    ..
                })
        )
    }

    pub fn run_stdio<R: BufRead, W: Write + Send + 'static>(
        mut self,
        reader: R,
        writer: W,
    ) -> Result<(), String> {
        let writer = Arc::new(Mutex::new(writer));
        let (tx, rx) = mpsc::channel::<String>();
        let eof_reached = Arc::new(AtomicBool::new(false));
        let active_disconnect: Arc<Mutex<Option<DisconnectSignal>>> = Arc::new(Mutex::new(None));
        let ctrl_id_gen = Arc::new(AtomicU64::new(1_000_000));

        let factory_for_ctrl = Arc::clone(&self.pipe_factory);
        let caller_for_ctrl = self.config.caller.clone();
        let ctrl_timeout = self.config.connect_timeout;

        let writer_worker = Arc::clone(&writer);
        let eof_worker = Arc::clone(&eof_reached);
        let disc_worker = Arc::clone(&active_disconnect);
        let worker = thread::spawn(move || {
            self.active_disconnect_slot = Some(Arc::clone(&disc_worker));
            self.eof_reached = Some(Arc::clone(&eof_worker));
            for line in rx {
                // Once stdin reaches EOF, drop ALL queued unstarted requests immediately (0 queued writes executed).
                if eof_worker.load(Ordering::SeqCst) {
                    break;
                }
                let reply = self.handle_jsonrpc_line(&line);
                if eof_worker.load(Ordering::SeqCst) {
                    break;
                }
                if let Some(resp) = reply {
                    if write_json_line(&writer_worker, &resp).is_err() {
                        break;
                    }
                }
            }
            if let Ok(mut slot) = disc_worker.lock() {
                slot.take();
            }
            if let Some(mut conn) = self.business_conn.take() {
                conn.close();
            }
        });

        let mut control_threads: Vec<thread::JoinHandle<()>> = Vec::new();
        let mut read_err: Option<String> = None;

        for line_res in reader.lines() {
            let line = match line_res {
                Ok(l) => l,
                Err(e) => {
                    read_err = Some(format!("stdin read error: {e}"));
                    break;
                }
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            // Fast-lane intercept: `desktop_control` bypasses the business queue immediately!
            if let Some((req_id, args)) = extract_control_tool_call(trimmed) {
                control_threads.retain(|h| !h.is_finished());
                let f = Arc::clone(&factory_for_ctrl);
                let c = caller_for_ctrl.clone();
                let w = Arc::clone(&writer);
                let cid = ctrl_id_gen.fetch_add(1, Ordering::SeqCst);
                control_threads.push(thread::spawn(move || {
                    let result =
                        dispatch_control_fast_lane(f.as_ref(), &c, cid, args, ctrl_timeout);
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": result
                    });
                    let _ = write_json_line(&w, &resp);
                }));
                continue;
            }

            if tx.send(trimmed.to_string()).is_err() {
                break;
            }
        }

        // Stdin EOF or read error:
        // 1. Serialize setting `eof_reached` and triggering any registered `DisconnectSignal` under the
        //    same `active_disconnect` mutex as `send_on_business`, closing the TOCTOU window completely.
        // 2. Abort any in-flight business pipe via DisconnectSignal (treated by daemon as disconnect,
        //    NEVER as an explicit user `stop` that would erase `UserTakeover`!).
        if let Ok(slot) = active_disconnect.lock() {
            eof_reached.store(true, Ordering::SeqCst);
            if let Some(sig) = slot.as_ref() {
                sig.trigger();
            }
        } else {
            eof_reached.store(true, Ordering::SeqCst);
        }

        drop(tx);
        for h in control_threads {
            let _ = h.join();
        }
        let _ = worker.join();

        match read_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Processes a single JSON-RPC 2.0 line and returns `Some(response)` for requests (or `None` for notifications).
    pub fn handle_jsonrpc_line(&mut self, line: &str) -> Option<Value> {
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {
                        "code": -32700,
                        "message": format!("Parse error: {e}")
                    }
                }));
            }
        };

        let id_val = msg.get("id");
        let method = match msg.get("method").and_then(Value::as_str) {
            Some(m) => m,
            None => {
                return id_val.filter(|v| !v.is_null()).cloned().map(|req_id| {
                    json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {
                            "code": -32600,
                            "message": "Invalid Request: missing method."
                        }
                    })
                });
            }
        };

        // Notifications have no `id`. Reject explicit `"id": null` on requests per JSON-RPC/MCP guidance.
        let req_id = match id_val {
            None => return None,
            Some(Value::Null) => {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {
                        "code": -32600,
                        "message": "Invalid Request: request id must not be null."
                    }
                }));
            }
            Some(v) => v.clone(),
        };

        if method == "notifications/initialized" || method == "notifications/cancelled" {
            return None;
        }

        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        match method {
            "initialize" => {
                let requested = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(SUPPORTED_MCP_PROTOCOL_VERSIONS[1]);
                let negotiated = if SUPPORTED_MCP_PROTOCOL_VERSIONS.contains(&requested) {
                    requested
                } else {
                    SUPPORTED_MCP_PROTOCOL_VERSIONS[1]
                };
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocolVersion": negotiated,
                        "capabilities": {
                            "tools": {
                                "listChanged": false
                            }
                        },
                        "serverInfo": {
                            "name": MCP_SERVER_NAME,
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "instructions": MCP_SERVER_INSTRUCTIONS
                    }
                }))
            }
            "ping" => Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {}
            })),
            "tools/list" => {
                let _ = self.ensure_business_connection_and_hello();
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "tools": tools_list_for_capabilities(self.last_ocr_available, &self.last_capabilities)
                    }
                }))
            }
            "tools/call" => {
                let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let call_result = self.handle_tool_call(tool_name, args);
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": call_result
                }))
            }
            other => Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32601,
                    "message": format!("Method not found: {other}")
                }
            })),
        }
    }

    fn alloc_ipc_id(&mut self) -> u64 {
        let id = self.next_ipc_id;
        self.next_ipc_id = self.next_ipc_id.wrapping_add(1);
        id
    }

    /// Connects business pipe (if not yet open) and immediately negotiates `hello` version & capabilities.
    /// Intentionally avoids calling `conn.disconnect_signal()` on the client side so idle MCP bridges
    /// never spin a background pipe-polling thread.
    fn ensure_business_connection_and_hello(&mut self) -> Result<(), PipeError> {
        if self.is_eof() {
            if let Some(mut conn) = self.business_conn.take() {
                conn.close();
            }
            return Err(PipeError::Disconnected("stdin EOF before connect".into()));
        }
        if self.business_conn.is_some() {
            return Ok(());
        }
        let mut conn = self
            .pipe_factory
            .connect_business(self.config.connect_timeout)?;
        if self.is_eof() {
            conn.close();
            return Err(PipeError::Disconnected("stdin EOF before hello".into()));
        }
        let hello_id = self.alloc_ipc_id();
        let mut hello_params = serde_json::to_value(HelloParams {
            version: PROTOCOL_VERSION,
            channel: IpcChannelKind::Business,
            caller: Some(self.config.caller.clone()),
        })
        .unwrap();
        if let Some(obj) = hello_params.as_object_mut() {
            obj.insert("extended_error_codes".into(), json!(true));
        }
        let req = IpcRequest {
            id: hello_id,
            method: "hello".into(),
            params: hello_params,
            caller: Some(self.config.caller.clone()),
            channel: IpcChannelKind::Business,
        };
        let line = encode_jsonl_line(&req)
            .map_err(|e| PipeError::Io(format!("serialize hello failed: {e}")))?;
        if let Err(err) = conn.write_line(&line) {
            conn.close();
            return Err(err);
        }
        let resp_line = match conn.read_line(self.config.connect_timeout) {
            Ok(l) => l,
            Err(err) => {
                conn.close();
                return Err(err);
            }
        };
        if self.is_eof() {
            conn.close();
            return Err(PipeError::Disconnected("stdin EOF during hello".into()));
        }
        let resp: IpcResponse = match decode_jsonl_line(&resp_line) {
            Ok(r) => r,
            Err(e) => {
                conn.close();
                return Err(PipeError::Io(e));
            }
        };
        if resp.id != hello_id {
            conn.close();
            return Err(PipeError::Io(format!(
                "hello response id mismatch: expected {hello_id}, got {}",
                resp.id
            )));
        }
        if let Some(err) = resp.error {
            conn.close();
            return Err(PipeError::DaemonError {
                code: err.code,
                message: err.message,
            });
        }
        if let Some(val) = resp.result {
            if let Ok(hello) = serde_json::from_value::<HelloResult>(val) {
                self.last_ocr_available = hello.ocr_available;
                self.last_capabilities = hello.capabilities;
            }
        }
        self.business_conn = Some(conn);
        Ok(())
    }

    fn send_on_business(&mut self, req: IpcRequest) -> Result<IpcResponse, RpcSendError> {
        if self.is_eof() {
            return Err(RpcSendError::ConnectFailed(PipeError::Disconnected(
                "stdin EOF before send".into(),
            )));
        }
        if let Err(err) = self.ensure_business_connection_and_hello() {
            return Err(RpcSendError::ConnectFailed(err));
        }

        let expected_id = req.id;
        let track_disconnect = matches!(
            req.method.as_str(),
            "desktop_act_batch"
                | "desktop_observe"
                | "desktop_windows"
                | "desktop_zoom"
                | "desktop_launch_app"
        );
        let line = encode_jsonl_line(&req)
            .map_err(|e| RpcSendError::ConnectFailed(PipeError::Io(format!("serialize failed: {e}"))))?;

        // Serialize EOF check and disconnect-signal registration under the SAME `active_disconnect_slot`
        // mutex that `run_stdio` locks on stdin EOF:
        // - If EOF won the lock first, we abort BEFORE transmitting any byte (ConnectFailed => 0 writes, clean ledger).
        // - If we won the lock first, EOF will immediately observe `Some(sig)` and trigger cancellation.
        if track_disconnect {
            if let Some(slot) = self.active_disconnect_slot.as_ref() {
                if let Ok(mut guard) = slot.lock() {
                    if self.is_eof() {
                        if let Some(mut conn) = self.business_conn.take() {
                            conn.close();
                        }
                        return Err(RpcSendError::ConnectFailed(PipeError::Disconnected(
                            "stdin EOF before send".into(),
                        )));
                    }
                    let sig = self.business_conn.as_ref().unwrap().disconnect_signal();
                    *guard = Some(sig);
                }
            }
        } else if self.is_eof() {
            if let Some(mut conn) = self.business_conn.take() {
                conn.close();
            }
            return Err(RpcSendError::ConnectFailed(PipeError::Disconnected(
                "stdin EOF before send".into(),
            )));
        }

        let conn = self.business_conn.as_mut().unwrap();
        let write_res = conn.write_line(&line);
        if let Err(err) = write_res {
            if let Some(slot) = self.active_disconnect_slot.as_ref() {
                if let Ok(mut guard) = slot.lock() {
                    guard.take();
                }
            }
            conn.close();
            self.business_conn = None;
            return Err(RpcSendError::InFlight(err));
        }

        let read_res = conn.read_line(self.config.rpc_timeout);
        if let Some(slot) = self.active_disconnect_slot.as_ref() {
            if let Ok(mut guard) = slot.lock() {
                guard.take();
            }
        }
        match read_res {
            Ok(resp_line) => match decode_jsonl_line::<IpcResponse>(&resp_line) {
                Ok(resp) if resp.id == expected_id => Ok(resp),
                Ok(resp) => {
                    conn.close();
                    self.business_conn = None;
                    Err(RpcSendError::InFlight(PipeError::Io(format!(
                        "IPC response id mismatch: expected {expected_id}, got {}",
                        resp.id
                    ))))
                }
                Err(e) => {
                    conn.close();
                    self.business_conn = None;
                    Err(RpcSendError::InFlight(PipeError::Io(e)))
                }
            },
            Err(err) => {
                conn.close();
                self.business_conn = None;
                Err(RpcSendError::InFlight(err))
            }
        }
    }

    /// For idempotent read-only queries (`desktop_status`), transparently retry once on stale idle pipe disconnect
    /// (never reconnect once stdin has reached EOF).
    fn send_readonly_with_reconnect(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<IpcResponse, RpcSendError> {
        let had_existing = self.business_conn.is_some();
        let req1 = IpcRequest {
            id: self.alloc_ipc_id(),
            method: method.into(),
            params: params.clone(),
            caller: Some(self.config.caller.clone()),
            channel: IpcChannelKind::Business,
        };
        match self.send_on_business(req1) {
            Ok(resp) => Ok(resp),
            Err(RpcSendError::InFlight(PipeError::Disconnected(_)))
                if had_existing && !self.is_eof() =>
            {
                let req2 = IpcRequest {
                    id: self.alloc_ipc_id(),
                    method: method.into(),
                    params,
                    caller: Some(self.config.caller.clone()),
                    channel: IpcChannelKind::Business,
                };
                self.send_on_business(req2)
            }
            Err(err) => Err(err),
        }
    }

    /// Routes `desktop_control` over an independent fast-lane control pipe so stop/pause never queues behind writes.
    fn send_on_control(&mut self, req: IpcRequest) -> Result<IpcResponse, RpcSendError> {
        let mut conn = self
            .pipe_factory
            .connect_control(self.config.connect_timeout)
            .map_err(RpcSendError::ConnectFailed)?;
        let expected_id = req.id;
        let line = encode_jsonl_line(&req)
            .map_err(|e| RpcSendError::ConnectFailed(PipeError::Io(format!("serialize control failed: {e}"))))?;
        if let Err(err) = conn.write_line(&line) {
            conn.close();
            return Err(RpcSendError::InFlight(err));
        }
        let resp_line = match conn.read_line(self.config.connect_timeout) {
            Ok(l) => l,
            Err(err) => {
                conn.close();
                return Err(RpcSendError::InFlight(err));
            }
        };
        conn.close();
        match decode_jsonl_line::<IpcResponse>(&resp_line) {
            Ok(resp) if resp.id == expected_id => Ok(resp),
            Ok(resp) => Err(RpcSendError::InFlight(PipeError::Io(format!(
                "control response id mismatch: expected {expected_id}, got {}",
                resp.id
            )))),
            Err(e) => Err(RpcSendError::InFlight(PipeError::Io(e))),
        }
    }

    fn handle_tool_call(&mut self, tool_name: &str, args: Value) -> Value {
        match tool_name {
            "desktop_status" => self.call_status(args),
            "desktop_windows" => self.call_windows(args),
            "desktop_observe" => self.call_observe(args),
            "desktop_zoom" => self.call_zoom(args),
            "desktop_act_batch" => self.call_act_batch(args),
            "desktop_launch_app" => self.call_launch_app(args),
            "desktop_control" => self.call_control(args),
            "desktop_skill" => self.call_skill(args),
            unknown => mcp_tool_reply(
                format!("工具 `{unknown}` 当前未开放，仅提供守护进程实际已实现并上报的工具。"),
                json!({
                    "ok": false,
                    "code": ErrorCode::ProtocolError,
                    "next": NextHint::FixRequest,
                    "message": format!("Unknown or unimplemented tool: {unknown}")
                }),
                None,
                true,
            ),
        }
    }

    fn call_windows(&mut self, args: Value) -> Value {
        let mut parsed: WindowsRequest = match serde_json::from_value(if args.is_null() {
            json!({})
        } else {
            args
        }) {
            Ok(p) => p,
            Err(e) => {
                return mcp_tool_reply(
                    format!("desktop_windows 参数格式有误：{e}"),
                    json!({
                        "ok": false,
                        "code": ErrorCode::InvalidParams,
                        "next": NextHint::FixRequest,
                        "message": format!("Invalid desktop_windows params: {e}")
                    }),
                    None,
                    false,
                );
            }
        };
        parsed.scope = self.config.enforced_scope.clone();

        match self.send_readonly_with_reconnect(
            "desktop_windows",
            serde_json::to_value(&parsed).unwrap(),
        ) {
            Ok(resp) => {
                if let Some(val) = resp.result {
                    if let Ok(mut res) = serde_json::from_value::<WindowsResult>(val.clone()) {
                        let summary = if res.ok {
                            self.dedup_skill_hints(&mut res.skill_hints);
                            let mut text = if res.tray_items.is_empty() {
                                format!("已列出 {} 个窗口。", res.windows.len())
                            } else {
                                let has_unbound_tray = res.tray_items.iter().any(|t| {
                                    !t.wakeable && t.app.is_none() && t.hidden_window_id.is_none()
                                });
                                let mut s = format!(
                                    "已列出 {} 个窗口、{} 个托盘/任务栏项。",
                                    res.windows.len(),
                                    res.tray_items.len()
                                );
                                if has_unbound_tray {
                                    s.push_str(" 注：未带 wakeable=true 的托盘项不可直接 focus，可先用 query 查精确窗口或改用 desktop_launch_app。");
                                }
                                s
                            };
                            if res.windows.iter().any(|w| w.non_activating) {
                                text.push_str(" 含非激活悬浮窗（non_activating=true），请直接带其 window_id 调 desktop_observe，勿 focus。");
                            }
                            if res.tray_omitted > 0 || res.windows_omitted > 0 {
                                if let Some(msg) = res.message.as_deref() {
                                    text.push(' ');
                                    text.push_str(msg);
                                }
                            }
                            append_skill_hints(&mut text, &res.skill_hints);
                            text
                        } else {
                            format_non_ok_summary(
                                res.code,
                                res.owner.as_ref(),
                                res.message.as_deref(),
                                "枚举窗口未成功，请按提示重试。",
                            )
                        };
                        return mcp_tool_reply(
                            summary,
                            serde_json::to_value(res).unwrap(),
                            None,
                            false,
                        );
                    }
                    return mcp_tool_reply("已返回窗口列表。", val, None, false);
                }
                let err = resp.error.unwrap_or(aerodesk_protocol::IpcError {
                    code: ErrorCode::InternalError,
                    message: "empty daemon response".into(),
                });
                mcp_tool_reply(
                    format!("枚举窗口失败：{}", err.message),
                    json!({"ok": false, "code": err.code, "message": err.message}),
                    None,
                    err.code == ErrorCode::InternalError,
                )
            }
            Err(send_err) => {
                let (code, next, summary, msg) = classify_non_mutating_pipe_error(send_err);
                mcp_tool_reply(
                    summary,
                    json!({"ok": false, "code": code, "next": next, "message": msg}),
                    None,
                    code == ErrorCode::InternalError,
                )
            }
        }
    }

    fn call_zoom(&mut self, args: Value) -> Value {
        let mut parsed: ZoomRequest = match serde_json::from_value(args) {
            Ok(p) => p,
            Err(e) => {
                return mcp_tool_reply(
                    format!("desktop_zoom 参数格式有误：{e}"),
                    json!({
                        "ok": false,
                        "code": ErrorCode::InvalidParams,
                        "next": NextHint::FixRequest,
                        "message": format!("Invalid desktop_zoom params: {e}")
                    }),
                    None,
                    false,
                );
            }
        };
        // Always overwrite scope with bridge-enforced scope so model args can never widen privileges.
        parsed.scope = self.config.enforced_scope.clone();
        if parsed.copy_to_clipboard && self.scope_denies_write() {
            return mcp_tool_reply(
                "当前为只读权限范围，不允许将局部放大图写入剪贴板（copy_to_clipboard=true 已拦截）。",
                json!({
                    "ok": false,
                    "code": ErrorCode::ScopeDenied,
                    "next": NextHint::FixRequest,
                    "message": "ReadOnly or non-write scope denies copy_to_clipboard=true on desktop_zoom."
                }),
                None,
                false,
            );
        }

        let id = self.alloc_ipc_id();
        let req = IpcRequest {
            id,
            method: "desktop_zoom".into(),
            params: serde_json::to_value(&parsed).unwrap(),
            caller: Some(self.config.caller.clone()),
            channel: IpcChannelKind::Business,
        };

        match self.send_on_business(req) {
            Ok(resp) => {
                if let Some(val) = resp.result {
                    if let Ok(mut zoomed) = serde_json::from_value::<ZoomResult>(val.clone()) {
                        let image_block = zoomed
                            .image
                            .as_ref()
                            .filter(|img| !img.data_base64.is_empty())
                            .map(|img| {
                                json!({
                                    "type": "image",
                                    "data": img.data_base64,
                                    "mimeType": img.mime_type
                                })
                            });
                        if let Some(img) = zoomed.image.as_mut() {
                            img.data_base64.clear();
                        }
                        let summary = if zoomed.ok {
                            let dim_note = zoomed
                                .image
                                .as_ref()
                                .filter(|i| i.width > 0 && i.height > 0)
                                .map(|i| format!("（{}x{}）", i.width, i.height))
                                .unwrap_or_default();
                            let mut text = format!(
                                "已从快照 `{}` 裁出局部放大图 `{}`{dim_note}。",
                                zoomed.snapshot_id.as_deref().unwrap_or("-"),
                                zoomed
                                    .image
                                    .as_ref()
                                    .map(|i| i.image_id.as_str())
                                    .unwrap_or("-")
                            );
                            if zoomed.copied_to_clipboard {
                                text.push_str(" 已复制到剪贴板，可直接 Ctrl+V 粘贴。");
                            }
                            if let Some(msg) = zoomed
                                .message
                                .as_deref()
                                .map(str::trim)
                                .filter(|m| !m.is_empty())
                            {
                                text.push(' ');
                                text.push_str(msg);
                            } else if !parsed.copy_to_clipboard
                                && (parsed.region[2] < 160 || parsed.region[3] < 64)
                            {
                                text.push_str(" 注意：切细条会消耗上下文且影响辨字，整页字小请改调 desktop_observe(max_edge=1920)。");
                            }
                            text
                        } else {
                            format_non_ok_summary(
                                zoomed.code,
                                zoomed.owner.as_ref(),
                                zoomed.message.as_deref(),
                                "局部放大未成功，请重新观察后再试。",
                            )
                        };
                        return mcp_tool_reply(
                            summary,
                            serde_json::to_value(zoomed).unwrap(),
                            image_block,
                            false,
                        );
                    }
                    return mcp_tool_reply("已返回局部放大结果。", val, None, false);
                }
                let err = resp.error.unwrap_or(aerodesk_protocol::IpcError {
                    code: ErrorCode::InternalError,
                    message: "empty daemon response".into(),
                });
                mcp_tool_reply(
                    format!("局部放大失败：{}", err.message),
                    json!({"ok": false, "code": err.code, "message": err.message}),
                    None,
                    err.code == ErrorCode::InternalError,
                )
            }
            Err(send_err) => {
                let (code, next, summary, msg) = classify_non_mutating_pipe_error(send_err);
                mcp_tool_reply(
                    summary,
                    json!({"ok": false, "code": code, "next": next, "message": msg}),
                    None,
                    code == ErrorCode::InternalError,
                )
            }
        }
    }

    fn call_launch_app(&mut self, args: Value) -> Value {
        let mut parsed: LaunchAppRequest = match serde_json::from_value(args) {
            Ok(p) => p,
            Err(e) => {
                return mcp_tool_reply(
                    format!("desktop_launch_app 参数格式有误：{e}"),
                    json!({
                        "ok": false,
                        "phase": ActionPhase::Failed,
                        "effect": ActionEffect::None,
                        "code": ErrorCode::InvalidParams,
                        "next": NextHint::FixRequest,
                        "message": format!("Invalid desktop_launch_app params: {e}")
                    }),
                    None,
                    false,
                );
            }
        };
        // Always overwrite scope with bridge-enforced scope so model input can never widen permissions.
        parsed.scope = self.config.enforced_scope.clone();

        if self.is_eof() {
            return mcp_tool_reply(
                "标准输入已关闭，已取消启动应用请求。",
                json!({
                    "ok": false,
                    "phase": ActionPhase::Cancelled,
                    "effect": ActionEffect::None,
                    "code": ErrorCode::DaemonOffline,
                    "next": NextHint::Reobserve
                }),
                None,
                false,
            );
        }

        let op_id = parsed.operation_id.trim().to_string();
        if op_id.is_empty() || parsed.app.trim().is_empty() {
            return mcp_tool_reply(
                "desktop_launch_app 必须提供非空的 operation_id 与 app，未启动任何程序。",
                json!({
                    "ok": false,
                    "operation_id": op_id,
                    "phase": ActionPhase::Failed,
                    "effect": ActionEffect::None,
                    "code": ErrorCode::InvalidParams,
                    "next": NextHint::FixRequest
                }),
                None,
                false,
            );
        }
        let was_unresolved = self.op_store.is_unresolved(&op_id);
        if let Err(e) = self.op_store.record_before_forward(&op_id) {
            return mcp_tool_reply(
                format!("本地操作台账异常，拒绝盲目启动应用：{e}"),
                json!({
                    "ok": false,
                    "operation_id": op_id,
                    "phase": ActionPhase::Failed,
                    "effect": ActionEffect::None,
                    "code": ErrorCode::InternalError,
                    "next": NextHint::InspectTarget,
                    "message": e
                }),
                None,
                true,
            );
        }

        let id = self.alloc_ipc_id();
        let req = IpcRequest {
            id,
            method: "desktop_launch_app".into(),
            params: serde_json::to_value(&parsed).unwrap(),
            caller: Some(self.config.caller.clone()),
            channel: IpcChannelKind::Business,
        };

        match self.send_on_business(req) {
            Ok(resp) => {
                if let Some(val) = resp.result {
                    if let Ok(mut res) = serde_json::from_value::<LaunchAppResult>(val.clone()) {
                        if matches!(
                            res.phase,
                            ActionPhase::Succeeded
                                | ActionPhase::Submitted
                                | ActionPhase::Failed
                                | ActionPhase::Cancelled
                        ) {
                            self.op_store.mark_resolved(&op_id);
                        }
                        let image_block = take_post_observe_image(&mut res.post_observe);
                        let mut summary = if res.ok {
                            self.dedup_skill_hints(&mut res.skill_hints);
                            let win_title = res
                                .window
                                .as_ref()
                                .map(|w| w.title.as_str())
                                .unwrap_or(&parsed.app);
                            let non_activating =
                                res.window.as_ref().is_some_and(|w| w.non_activating);
                            let mut text = if non_activating {
                                format!("已核实可见非激活悬浮工具窗「{win_title}」（不切前台）；请按其 window_id 直接观察或点击。")
                            } else if res.reused {
                                format!("已复用并激活窗口「{win_title}」。")
                            } else {
                                format!("已启动并核实窗口「{win_title}」就绪。")
                            };
                            append_skill_hints(&mut text, &res.skill_hints);
                            text
                        } else if res.phase == ActionPhase::Submitted
                            && res.effect == ActionEffect::Unverified
                        {
                            res.message
                                .as_deref()
                                .map(str::trim)
                                .filter(|m| !m.is_empty())
                                .map(str::to_string)
                                .unwrap_or_else(|| {
                                    if res.window.is_some() {
                                        "窗口已核实出现，但未能验证切到前台（未重复启动）；请先确认该窗口后用 focus 切前台再 observe。".into()
                                    } else {
                                        "应用启动已提交但当前无可用窗口句柄（未重复启动）；请先查 desktop_status 或核对授权范围，切勿盲目切窗或重发。".into()
                                    }
                                })
                        } else {
                            format_non_ok_summary(
                                res.code,
                                res.owner.as_ref(),
                                res.message.as_deref(),
                                "启动应用未完成，请核对后重试。",
                            )
                        };
                        if let Some(po) = res.post_observe.as_mut() {
                            self.dedup_skill_hints(&mut po.skill_hints);
                        }
                        append_post_observe_summary(&mut summary, res.post_observe.as_ref());
                        return mcp_tool_reply(
                            summary,
                            serde_json::to_value(res).unwrap(),
                            image_block,
                            false,
                        );
                    }
                    if is_resolved_raw_val(&val) {
                        self.op_store.mark_resolved(&op_id);
                    }
                    return mcp_tool_reply("已返回启动应用结果。", val, None, false);
                }
                let err = resp.error.unwrap_or(aerodesk_protocol::IpcError {
                    code: ErrorCode::InternalError,
                    message: "empty daemon response".into(),
                });
                if !was_unresolved
                    && matches!(
                        err.code,
                        ErrorCode::InvalidParams | ErrorCode::ProtocolError | ErrorCode::Busy
                    )
                {
                    self.op_store.mark_resolved(&op_id);
                }
                let mut err_obj = json!({"ok": false, "code": err.code, "message": err.message});
                if err.code == ErrorCode::Busy {
                    err_obj["next"] = json!(NextHint::WaitOwner);
                }
                mcp_tool_reply(
                    format!("启动应用返回错误：{}", err.message),
                    err_obj,
                    None,
                    err.code == ErrorCode::InternalError,
                )
            }
            Err(RpcSendError::ConnectFailed(pipe_err)) => {
                if !was_unresolved {
                    self.op_store.mark_resolved(&op_id);
                }
                let (code, next, summary, msg) =
                    classify_non_mutating_pipe_error(RpcSendError::ConnectFailed(pipe_err));
                mcp_tool_reply(
                    summary,
                    json!({
                        "ok": false,
                        "operation_id": op_id,
                        "phase": ActionPhase::Failed,
                        "effect": ActionEffect::None,
                        "code": code,
                        "next": next,
                        "message": msg
                    }),
                    None,
                    code == ErrorCode::InternalError,
                )
            }
            Err(RpcSendError::InFlight(pipe_err)) => mcp_tool_reply(
                "启动应用传输中断，结果未知——请用原 operation_id 查 desktop_status 或先观察窗口，切勿盲目重复启动。",
                json!({
                    "ok": false,
                    "operation_id": op_id,
                    "phase": ActionPhase::Unknown,
                    "effect": ActionEffect::Unverified,
                    "code": ErrorCode::OutcomeUnknown,
                    "next": NextHint::InspectTarget,
                    "message": pipe_err.to_string()
                }),
                None,
                false,
            ),
        }
    }

    fn call_status(&mut self, args: Value) -> Value {
        let mut parsed: StatusRequest = match serde_json::from_value(if args.is_null() {
            json!({})
        } else {
            args
        }) {
            Ok(p) => p,
            Err(e) => {
                return mcp_tool_reply(
                    format!("desktop_status 参数格式有误：{e}"),
                    json!({
                        "ok": false,
                        "code": ErrorCode::InvalidParams,
                        "next": NextHint::FixRequest,
                        "message": format!("Invalid desktop_status params: {e}")
                    }),
                    None,
                    false,
                );
            }
        };

        parsed.operation_id = parsed.operation_id.filter(|s| !s.trim().is_empty());
        let queried_op_id = parsed.operation_id.clone();
        let params_val = serde_json::to_value(&parsed).unwrap();

        match self.send_readonly_with_reconnect("desktop_status", params_val) {
            Ok(resp) => {
                if let Some(val) = resp.result {
                    if let Ok(mut st) = serde_json::from_value::<StatusResult>(val.clone()) {
                        // 1. Resolve the queried operation FIRST before building pending_operations!
                        if let Some(op) = st.operation.as_ref() {
                            if is_resolved_op(op) {
                                self.op_store.mark_resolved(&op.operation_id);
                            }
                        }

                        // 2. When querying general status online, reconcile locally-tracked unresolved ops with daemon
                        //    so operations already finalized on daemon no longer linger as ghost Unknown items.
                        if queried_op_id.is_none() {
                            let local_ids: Vec<String> = self
                                .op_store
                                .unresolved()
                                .into_iter()
                                .map(|e| e.operation_id)
                                .collect();
                            for local_id in local_ids {
                                if st
                                    .pending_operations
                                    .iter()
                                    .any(|p| p.operation_id == local_id)
                                {
                                    continue;
                                }
                                if let Ok(check_resp) = self.send_readonly_with_reconnect(
                                    "desktop_status",
                                    json!({ "operation_id": local_id }),
                                ) {
                                    if let Some(check_val) = check_resp.result {
                                        if let Ok(check_st) =
                                            serde_json::from_value::<StatusResult>(check_val)
                                        {
                                            if let Some(op) = check_st.operation {
                                                if is_resolved_op(&op) {
                                                    self.op_store.mark_resolved(&local_id);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        // 3. Merge ONLY genuinely remaining unresolved bridge-tracked ops.
                        for local_op in self.op_store.unresolved() {
                            if !st
                                .pending_operations
                                .iter()
                                .any(|p| p.operation_id == local_op.operation_id)
                            {
                                st.pending_operations.push(OperationRecordSummary {
                                    operation_id: local_op.operation_id,
                                    phase: ActionPhase::Unknown,
                                    effect: ActionEffect::Unverified,
                                    updated_at_utc: local_op.recorded_at_utc,
                                });
                            }
                        }

                        let mut summary = if let Some(op) = st.operation.as_ref() {
                            let mut base = format!(
                                "AeroDesk 在线；操作 `{}` 当前状态：{:?} / {:?}。",
                                op.operation_id, op.phase, op.effect
                            );
                            if st.pause_reason.as_deref() == Some("remote_hold") {
                                base.push_str("（当前正由远控会话接管桌面，AeroDesk 已让手。）");
                            }
                            base
                        } else if let Some(missing_id) = queried_op_id.as_deref() {
                            let mut base = format!(
                                "AeroDesk 在线；服务端未查到操作号 `{missing_id}` 的记录（查不到记录不等于请求未送达，请按需观察目标核实）。"
                            );
                            if st.pause_reason.as_deref() == Some("remote_hold") {
                                base.push_str("（当前正由远控会话接管桌面，AeroDesk 已让手。）");
                            }
                            base
                        } else if st.pause_reason.as_deref() == Some("remote_hold") {
                            st.message
                                .as_deref()
                                .map(|m| format!("AeroDesk 在线；{}", with_interrupt_guidance(m)))
                                .unwrap_or_else(|| {
                                    format!(
                                        "AeroDesk 在线；{}",
                                        with_interrupt_guidance("当前正由远控会话接管桌面，AeroDesk 已让手")
                                    )
                                })
                        } else if let Some(owner) = st.owner.as_ref() {
                            if owner.state == "user_takeover" {
                                let base = st.message.as_deref().unwrap_or("桌面控制已交还给真人");
                                format!("AeroDesk 在线；{}", with_interrupt_guidance(base))
                            } else if owner.state == "paused"
                                && owner.pause_reason.as_deref() == Some("unknown_in_flight")
                            {
                                format!(
                                    "AeroDesk 在线；当前桌面由「{}」持有（状态：保护性软暂停，非真人接管，无需打扰询问本人）。",
                                    owner.label
                                )
                            } else if owner.state == "paused" {
                                format!(
                                    "AeroDesk 在线；当前桌面由「{}」持有（状态：已暂停，非真人接管，无需打扰询问本人）。",
                                    owner.label
                                )
                            } else {
                                format!(
                                    "AeroDesk 在线；当前桌面由「{}」占用（状态：{}）。",
                                    owner.label, owner.state
                                )
                            }
                        } else {
                            "AeroDesk 在线，桌面当前空闲待命。".into()
                        };
                        if queried_op_id.is_some()
                            && (st.pause_reason.as_deref() == Some("remote_hold")
                                || st.owner.as_ref().is_some_and(|owner| owner.state == "user_takeover"))
                        {
                            if st.pause_reason.as_deref() != Some("remote_hold") {
                                summary.push_str(" 当前桌面已交还本人。");
                            }
                            summary = with_interrupt_guidance(summary);
                        }
                        if st.can_resume == Some(true) {
                            if st.pause_reason.as_deref() == Some("unknown_in_flight") {
                                summary.push_str(
                                    " 当前会话处于保护性软暂停（非真人接管），可在原业务连接调 desktop_control(resume) 原位恢复并重新观察。",
                                );
                            } else {
                                summary.push_str(" 可调 desktop_control(resume) 恢复并重新观察。");
                            }
                        }
                        if queried_op_id.is_some() {
                            st.capabilities.clear();
                        }
                        return mcp_tool_reply(
                            summary,
                            serde_json::to_value(st).unwrap(),
                            None,
                            false,
                        );
                    }
                    return mcp_tool_reply("已返回 AeroDesk 状态。", val, None, false);
                }
                let err = resp.error.unwrap_or(aerodesk_protocol::IpcError {
                    code: ErrorCode::InternalError,
                    message: "empty daemon response".into(),
                });
                let mut err_obj =
                    json!({"ok": false, "online": true, "code": err.code, "message": err.message});
                if err.code == ErrorCode::Busy {
                    err_obj["next"] = json!(NextHint::WaitOwner);
                }
                mcp_tool_reply(
                    format!("查询状态失败：{}", err.message),
                    err_obj,
                    None,
                    err.code == ErrorCode::InternalError,
                )
            }
            Err(send_err) => {
                let (code, next, summary, msg) = classify_non_mutating_pipe_error(send_err);
                let pending: Vec<OperationRecordSummary> = self
                    .op_store
                    .unresolved()
                    .into_iter()
                    .map(|e| OperationRecordSummary {
                        operation_id: e.operation_id,
                        phase: ActionPhase::Unknown,
                        effect: ActionEffect::Unverified,
                        updated_at_utc: e.recorded_at_utc,
                    })
                    .collect();
                let offline = StatusResult {
                    ok: false,
                    online: code != ErrorCode::DaemonOffline,
                    version: PROTOCOL_VERSION,
                    ocr_available: false,
                    capabilities: Vec::new(),
                    owner: None,
                    operation: None,
                    pending_operations: pending,
                    can_resume: None,
                    pause_reason: None,
                    code: Some(code),
                    message: Some(msg),
                    next: Some(next),
                };
                mcp_tool_reply(
                    summary,
                    serde_json::to_value(offline).unwrap(),
                    None,
                    code == ErrorCode::InternalError,
                )
            }
        }
    }

    fn call_observe(&mut self, args: Value) -> Value {
        let mut parsed: ObserveRequest = match serde_json::from_value(if args.is_null() {
            json!({})
        } else {
            args
        }) {
            Ok(p) => p,
            Err(e) => {
                return mcp_tool_reply(
                    format!("desktop_observe 参数格式有误：{e}"),
                    json!({
                        "ok": false,
                        "code": ErrorCode::InvalidParams,
                        "next": NextHint::FixRequest,
                        "message": format!("Invalid desktop_observe params: {e}")
                    }),
                    None,
                    false,
                );
            }
        };
        // Always overwrite scope with bridge-enforced scope so model args can never widen privileges.
        parsed.scope = self.config.enforced_scope.clone();
        if parsed.copy_to_clipboard && self.scope_denies_write() {
            return mcp_tool_reply(
                "当前为只读权限范围，不允许将截图写入剪贴板（copy_to_clipboard=true 已拦截）。",
                json!({
                    "ok": false,
                    "code": ErrorCode::ScopeDenied,
                    "next": NextHint::FixRequest,
                    "message": "ReadOnly or non-write scope denies copy_to_clipboard=true on desktop_observe."
                }),
                None,
                false,
            );
        }

        let id = self.alloc_ipc_id();
        let req = IpcRequest {
            id,
            method: "desktop_observe".into(),
            params: serde_json::to_value(&parsed).unwrap(),
            caller: Some(self.config.caller.clone()),
            channel: IpcChannelKind::Business,
        };

        match self.send_on_business(req) {
            Ok(resp) => {
                if let Some(val) = resp.result {
                    if let Ok(mut obs) = serde_json::from_value::<ObserveResult>(val.clone()) {
                        let image_block = obs
                            .image
                            .as_ref()
                            .filter(|img| !img.data_base64.is_empty())
                            .map(|img| {
                                json!({
                                    "type": "image",
                                    "data": img.data_base64,
                                    "mimeType": img.mime_type
                                })
                            });
                        if let Some(img) = obs.image.as_mut() {
                            img.data_base64.clear();
                        }
                        let summary = if obs.ok {
                            self.dedup_skill_hints(&mut obs.skill_hints);
                            let win_title = obs
                                .window
                                .as_ref()
                                .map(|w| w.title.as_str())
                                .unwrap_or("当前窗口");
                            let is_non_active_image_only = obs
                                .window
                                .as_ref()
                                .is_some_and(|w| w.non_activating || !w.focused)
                                && obs.elements.is_empty()
                                && obs.image.is_some();
                            let img_info = obs.image.as_ref().map(|i| {
                                let scaled = (i.scale[0] - 1.0).abs() > 0.05
                                    || (i.scale[1] - 1.0).abs() > 0.05;
                                let dim = if i.width > 0 && i.height > 0 {
                                    if scaled {
                                        format!(
                                            " {}x{}（图坐标 0..{}x0..{}，勿填屏幕 bounds）",
                                            i.width, i.height, i.width, i.height
                                        )
                                    } else {
                                        format!(" {}x{}", i.width, i.height)
                                    }
                                } else {
                                    String::new()
                                };
                                (i.image_id.as_str(), dim, i.width, i.height, scaled)
                            });
                            let mut text = if is_non_active_image_only {
                                let (img_id, dim, w, h, scaled) = img_info
                                    .as_ref()
                                    .map(|(id, d, w, h, s)| (*id, d.as_str(), *w, *h, *s))
                                    .unwrap_or(("-", "", 0, 0, false));
                                let clarity = if scaled || h >= 800 || w >= 1200 {
                                    "；字小请用同 window_id 提高 max_edge 重观，勿切细条 zoom"
                                } else {
                                    ""
                                };
                                format!(
                                    "已不抢焦获取非激活窗「{win_title}」纯图快照 `{}`（图 `{img_id}`{dim}；非激活窗无控件树，可直接按图坐标点击，勿重调 tree 观察{clarity}）。",
                                    obs.snapshot_id.as_deref().unwrap_or("-")
                                )
                            } else if let Some((img_id, dim, _, _, _)) = img_info {
                                format!(
                                    "已获取快照 `{}`（窗口：{}，控件 {} 项，截图 `{img_id}`{dim}）。",
                                    obs.snapshot_id.as_deref().unwrap_or("-"),
                                    win_title,
                                    obs.elements.len()
                                )
                            } else {
                                format!(
                                    "已获取快照 `{}`（窗口：{}，控件 {} 项）。",
                                    obs.snapshot_id.as_deref().unwrap_or("-"),
                                    win_title,
                                    obs.elements.len()
                                )
                            };
                            if obs.truncated && !obs.elements.is_empty() {
                                if parsed.detail == aerodesk_protocol::DetailLevel::Full {
                                    text.push_str(" 控件扫描已达上限仍有省略，请滚动或缩小目标后重观。");
                                } else {
                                    text.push_str(" 控件有截断，缺目标请调 detail='full'（画面已清可传 view='tree' 免重传图）。");
                                }
                            }
                            if let Some(url) = obs
                                .page_url
                                .as_deref()
                                .map(str::trim)
                                .filter(|u| !u.is_empty())
                            {
                                text.push_str(" 当前页面：");
                                text.push_str(&compact_url_for_summary(url));
                                text.push('。');
                            }
                            if obs.copied_to_clipboard {
                                text.push_str(" 已复制到剪贴板，可直接 Ctrl+V 粘贴。");
                            }
                            append_skill_hints(&mut text, &obs.skill_hints);
                            text
                        } else {
                            format_non_ok_summary(
                                obs.code,
                                obs.owner.as_ref(),
                                obs.message.as_deref(),
                                "观察桌面未成功，请按提示重试。",
                            )
                        };
                        return mcp_tool_reply(
                            summary,
                            serde_json::to_value(obs).unwrap(),
                            image_block,
                            false,
                        );
                    }
                    return mcp_tool_reply("已返回桌面观察结果。", val, None, false);
                }
                let err = resp.error.unwrap_or(aerodesk_protocol::IpcError {
                    code: ErrorCode::InternalError,
                    message: "empty daemon response".into(),
                });
                let mut err_obj = json!({"ok": false, "code": err.code, "message": err.message});
                if err.code == ErrorCode::Busy {
                    err_obj["next"] = json!(NextHint::WaitOwner);
                }
                mcp_tool_reply(
                    format!("观察失败：{}", err.message),
                    err_obj,
                    None,
                    err.code == ErrorCode::InternalError,
                )
            }
            Err(send_err) => {
                let (code, next, summary, msg) = classify_non_mutating_pipe_error(send_err);
                mcp_tool_reply(
                    summary,
                    json!({
                        "ok": false,
                        "code": code,
                        "next": next,
                        "message": msg
                    }),
                    None,
                    code == ErrorCode::InternalError,
                )
            }
        }
    }

    fn call_act_batch(&mut self, args: Value) -> Value {
        // Parse strictly into ActBatchRequest and ALWAYS overwrite `scope` with bridge-enforced scope
        // so model-supplied fields can NEVER widen permissions (docs/03:164).
        let mut parsed: ActBatchRequest = match serde_json::from_value(args) {
            Ok(p) => p,
            Err(e) => {
                let err_str = e.to_string();
                let hint = " 模板：切窗/唤醒 {\"action\":\"focus\",\"window_id\":\"...\"}；控件优先 {\"action\":\"invoke\",\"target\":{\"ref\":\"@sN:eM\"}} 或 click 加 prefer_control:true；图点 {\"action\":\"click\",\"target\":{\"image_id\":\"...\",\"x\":0,\"y\":0}}；整段写值 {\"action\":\"set_value\",\"target\":{\"ref\":\"@sN:eM\"},\"value\":\"...\"}；键入 {\"action\":\"type_text\",\"target\":{\"ref\":\"@sN:eM\"},\"text\":\"...\"}。";
                return mcp_tool_reply(
                    format!("desktop_act_batch 参数有误，未执行任何桌面写入：{err_str}{hint}"),
                    json!({
                        "ok": false,
                        "phase": ActionPhase::Failed,
                        "effect": ActionEffect::None,
                        "completed": 0,
                        "stopped_at": 1,
                        "code": ErrorCode::InvalidParams,
                        "next": NextHint::FixRequest,
                        "message": format!("Invalid desktop_act_batch params: {err_str}{hint}")
                    }),
                    None,
                    false,
                );
            }
        };
        parsed.scope = self.config.enforced_scope.clone();

        let op_id = parsed.operation_id.trim().to_string();
        if op_id.is_empty() || parsed.steps.is_empty() {
            return mcp_tool_reply(
                "缺少有效的 operation_id 或 steps，未执行任何桌面写入。",
                json!({
                    "ok": false,
                    "operation_id": op_id,
                    "phase": ActionPhase::Failed,
                    "effect": ActionEffect::None,
                    "completed": 0,
                    "stopped_at": 1,
                    "code": ErrorCode::InvalidParams,
                    "next": NextHint::FixRequest
                }),
                None,
                false,
            );
        }

        for (idx, step) in parsed.steps.iter().enumerate() {
            if let aerodesk_protocol::ActStep::Click {
                target: aerodesk_protocol::OperationTarget::Window { window_id },
                ..
            } = step
            {
                if window_id.starts_with("tray:")
                    || window_id.starts_with("tray_overflow:")
                    || window_id.starts_with("taskbar:")
                {
                    let msg = format!(
                        "托盘/任务栏条目 `{window_id}` 不能用 click 盲点，请改用 {{\"action\":\"focus\",\"window_id\":\"{window_id}\"}} 唤醒（若该托盘项无 app/hidden_window_id 请改用 desktop_launch_app）。"
                    );
                    return mcp_tool_reply(
                        msg.clone(),
                        json!({
                            "ok": false,
                            "operation_id": op_id,
                            "phase": ActionPhase::Failed,
                            "effect": ActionEffect::None,
                            "completed": 0,
                            "stopped_at": idx + 1,
                            "code": ErrorCode::InvalidParams,
                            "next": NextHint::FixRequest,
                            "message": msg
                        }),
                        None,
                        false,
                    );
                }
            }
        }

        if self.is_eof() {
            return mcp_tool_reply(
                "标准输入已关闭，已中止未发出的桌面写入（零写入、未污染台账）。",
                json!({
                    "ok": false,
                    "operation_id": op_id,
                    "phase": ActionPhase::Cancelled,
                    "effect": ActionEffect::None,
                    "completed": 0,
                    "stopped_at": 1,
                    "code": ErrorCode::DaemonOffline,
                    "next": NextHint::Reobserve
                }),
                None,
                false,
            );
        }

        // Persist `(caller, operation_id)` BEFORE forwarding across Named Pipe (docs/03).
        let was_unresolved = self.op_store.is_unresolved(&op_id);
        if let Err(e) = self.op_store.record_before_forward(&op_id) {
            // Refuse blind write when bridge store itself is locked due to corrupt/unreadable prior state.
            return mcp_tool_reply(
                format!("本地操作台账异常，拒绝盲目写入（防止丢失原操作记录）：{e}"),
                json!({
                    "ok": false,
                    "operation_id": op_id,
                    "phase": ActionPhase::Failed,
                    "effect": ActionEffect::None,
                    "completed": 0,
                    "stopped_at": 1,
                    "code": ErrorCode::InternalError,
                    "next": NextHint::InspectTarget,
                    "message": e
                }),
                None,
                true,
            );
        }

        let id = self.alloc_ipc_id();
        let req = IpcRequest {
            id,
            method: "desktop_act_batch".into(),
            params: serde_json::to_value(&parsed).unwrap(),
            caller: Some(self.config.caller.clone()),
            channel: IpcChannelKind::Business,
        };

        match self.send_on_business(req) {
            Ok(resp) => {
                if let Some(val) = resp.result {
                    if let Ok(mut res) = serde_json::from_value::<ActBatchResult>(val.clone()) {
                        if matches!(
                            res.phase,
                            ActionPhase::Succeeded
                                | ActionPhase::Submitted
                                | ActionPhase::Failed
                                | ActionPhase::Cancelled
                        ) || res.code == Some(ErrorCode::ConfirmationRequired)
                        {
                            self.op_store.mark_resolved(&op_id);
                        }
                        let image_block = take_post_observe_image(&mut res.post_observe);
                        let mut summary = if res.code == Some(ErrorCode::ConfirmationRequired) {
                            let target_desc = res
                                .confirmation
                                .as_ref()
                                .and_then(|c| c.recipient_or_target.as_deref())
                                .unwrap_or("当前目标");
                            format!(
                                "操作 `{}` 已在临界步骤（第 {} 步，目标：{}）前暂停等待单次确认，尚未执行该步。",
                                res.operation_id,
                                res.stopped_at.unwrap_or(1),
                                target_desc
                            )
                        } else if res.code == Some(ErrorCode::ValueMismatch) {
                            format!(
                                "操作 `{}` 第 {} 步读回值与预期不符（会话保持活跃，无需重新恢复）：{}",
                                res.operation_id,
                                res.stopped_at.unwrap_or(1),
                                res.message
                                    .as_deref()
                                    .unwrap_or("请核对当前值或附带快照后继续。")
                            )
                        } else if matches!(
                            res.code,
                            Some(
                                ErrorCode::SessionPaused
                                    | ErrorCode::UserDeclined
                                    | ErrorCode::ApprovalUnavailable
                            )
                        ) {
                            format_non_ok_summary(
                                res.code,
                                res.owner.as_ref(),
                                res.message.as_deref(),
                                &format!("操作 `{}` 未执行。", res.operation_id),
                            )
                        } else {
                            match (res.phase, res.effect) {
                                (ActionPhase::Succeeded, ActionEffect::Confirmed) => {
                                    format!(
                                        "操作 `{}` 已核实完成（完成 {} 步）。",
                                        res.operation_id, res.completed
                                    )
                                }
                                (ActionPhase::Submitted, ActionEffect::Unverified) => {
                                    let stopped = res.stopped_at.unwrap_or(1);
                                    match res.post_observe.as_ref() {
                                        Some(po)
                                            if po.image.is_some() && !po.elements.is_empty() =>
                                        {
                                            format!(
                                                "操作 `{}` 第 {} 步已提交给系统，效果待核实，后续步骤未执行。请直接查看随附截图与新 `@ref` 核实，不要重复本步。",
                                                res.operation_id, stopped
                                            )
                                        }
                                        Some(po)
                                            if po.image.is_some() || !po.elements.is_empty() =>
                                        {
                                            format!(
                                                "操作 `{}` 第 {} 步已提交给系统，效果待核实，后续步骤未执行。请先查看随附观察核实，不要重复本步。",
                                                res.operation_id, stopped
                                            )
                                        }
                                        _ => format!(
                                            "操作 `{}` 已提交给系统但尚无目标结果证据，已停在第 {} 步并保留当前会话，请先用 desktop_observe 核实目标，切勿重复执行。",
                                            res.operation_id, stopped
                                        ),
                                    }
                                }
                                (ActionPhase::Cancelled, ActionEffect::Partial) => {
                                    if res.code == Some(ErrorCode::UserControl) {
                                        let step_desc = if res.completed > 0 {
                                            format!(
                                                "已完成 {} 步，在第 {} 步前/中途停止",
                                                res.completed,
                                                res.stopped_at.unwrap_or(res.completed + 1)
                                            )
                                        } else {
                                            "当前步骤仅写入了一部分".into()
                                        };
                                        let base = match res
                                            .message
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|m| !m.is_empty())
                                        {
                                            Some(m) => format!("已立刻让出控制（{step_desc}；{m}）"),
                                            None => format!("已立刻让出控制（{step_desc}）"),
                                        };
                                        with_interrupt_guidance(base)
                                    } else {
                                        format_non_ok_summary(
                                            res.code,
                                            res.owner.as_ref(),
                                            res.message.as_deref(),
                                            "已取消后续动作，前序步骤已有部分写入，请重新核对目标。",
                                        )
                                    }
                                }
                                (ActionPhase::Cancelled, _) => {
                                    if res.code == Some(ErrorCode::UserControl) {
                                        let base = res
                                            .message
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|m| !m.is_empty())
                                            .map(|m| format!("已立刻让出控制并取消后续动作（{m}）"))
                                            .unwrap_or_else(|| "已立刻让出控制并取消后续动作".into());
                                        with_interrupt_guidance(base)
                                    } else {
                                        format_non_ok_summary(
                                            res.code,
                                            res.owner.as_ref(),
                                            res.message.as_deref(),
                                            "已取消后续动作，未执行剩余步骤。",
                                        )
                                    }
                                }
                                (ActionPhase::Unknown, _) => {
                                    if let Some(m) = res
                                        .message
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|m| !m.is_empty())
                                    {
                                        format!("操作 `{}` 结果待核（切勿盲目重打）：{m}", res.operation_id)
                                    } else {
                                        format!(
                                            "操作 `{}` 结果未知，请用 desktop_status(operation_id) 与观察核对目标，切勿盲目重打。",
                                            res.operation_id
                                        )
                                    }
                                }
                                _ => format_non_ok_summary(
                                    res.code,
                                    res.owner.as_ref(),
                                    res.message.as_deref(),
                                    &format!("操作 `{}` 未完成。", res.operation_id),
                                ),
                            }
                        };
                        if let Some(po) = res.post_observe.as_mut() {
                            self.dedup_skill_hints(&mut po.skill_hints);
                        }
                        append_post_observe_summary(&mut summary, res.post_observe.as_ref());
                        return mcp_tool_reply(
                            summary,
                            serde_json::to_value(res).unwrap(),
                            image_block,
                            false,
                        );
                    }
                    if is_resolved_raw_val(&val) {
                        self.op_store.mark_resolved(&op_id);
                    }
                    return mcp_tool_reply("已返回批动作结果。", val, None, false);
                }
                let err = resp.error.unwrap_or(aerodesk_protocol::IpcError {
                    code: ErrorCode::InternalError,
                    message: "empty daemon response".into(),
                });
                if !was_unresolved
                    && matches!(
                        err.code,
                        ErrorCode::InvalidParams | ErrorCode::ProtocolError | ErrorCode::Busy
                    )
                {
                    self.op_store.mark_resolved(&op_id);
                }
                let mut err_obj = json!({
                    "ok": false,
                    "operation_id": op_id,
                    "phase": ActionPhase::Failed,
                    "effect": ActionEffect::None,
                    "completed": 0,
                    "stopped_at": 1,
                    "code": err.code,
                    "message": err.message
                });
                if err.code == ErrorCode::Busy {
                    err_obj["next"] = json!(NextHint::WaitOwner);
                }
                mcp_tool_reply(
                    format!("执行返回协议错误：{}", err.message),
                    err_obj,
                    None,
                    err.code == ErrorCode::InternalError,
                )
            }
            Err(RpcSendError::ConnectFailed(pipe_err)) => {
                // Guaranteed zero bytes transmitted before connect failed!
                // Never clear a prior unresolved record from an earlier in-flight attempt with the same operation_id.
                if !was_unresolved {
                    self.op_store.mark_resolved(&op_id);
                }
                let (code, next, summary, msg) =
                    classify_non_mutating_pipe_error(RpcSendError::ConnectFailed(pipe_err));
                mcp_tool_reply(
                    summary,
                    json!({
                        "ok": false,
                        "operation_id": op_id,
                        "phase": ActionPhase::Failed,
                        "effect": ActionEffect::None,
                        "completed": 0,
                        "stopped_at": 1,
                        "code": code,
                        "next": next,
                        "message": msg
                    }),
                    None,
                    code == ErrorCode::InternalError,
                )
            }
            Err(RpcSendError::InFlight(pipe_err)) => {
                // Request entered write/read stage -> outcome is strictly UNKNOWN regardless of PipeError variant!
                let unknown = ActBatchResult {
                    ok: false,
                    operation_id: op_id.clone(),
                    phase: ActionPhase::Unknown,
                    effect: ActionEffect::Unverified,
                    completed: 0,
                    stopped_at: Some(1),
                    code: Some(ErrorCode::OutcomeUnknown),
                    evidence: None,
                    next: Some(NextHint::InspectTarget),
                    message: Some(format!(
                        "Connection interrupted during execution ({pipe_err}); query desktop_status(\"{op_id}\") instead of blindly retrying."
                    )),
                    owner: None,
                    execution_attempts: None,
                    confirmation: None,
                    post_observe: None,
                };
                mcp_tool_reply(
                    format!(
                        "操作 `{op_id}` 传输中断，结果未知——请用原操作号调 desktop_status 查原账并核对目标，切勿重打。"
                    ),
                    serde_json::to_value(unknown).unwrap(),
                    None,
                    false,
                )
            }
        }
    }

    fn call_skill(&mut self, args: Value) -> Value {
        let mut parsed: SkillRequest = match serde_json::from_value(if args.is_null() {
            json!({})
        } else {
            args
        }) {
            Ok(p) => p,
            Err(e) => {
                return mcp_tool_reply(
                    format!("desktop_skill 参数格式有误：{e}"),
                    json!({
                        "ok": false,
                        "code": ErrorCode::InvalidParams,
                        "next": NextHint::FixRequest,
                        "message": format!("Invalid desktop_skill params: {e}")
                    }),
                    None,
                    false,
                );
            }
        };
        // Always overwrite scope with bridge-enforced scope so model args can never widen privileges.
        parsed.scope = self.config.enforced_scope.clone();

        let is_readonly = matches!(parsed.action, SkillAction::List | SkillAction::Get);
        let params_val = serde_json::to_value(&parsed).unwrap();
        let send_res = if is_readonly {
            self.send_readonly_with_reconnect("desktop_skill", params_val)
        } else {
            let id = self.alloc_ipc_id();
            let req = IpcRequest {
                id,
                method: "desktop_skill".into(),
                params: params_val,
                caller: Some(self.config.caller.clone()),
                channel: IpcChannelKind::Business,
            };
            self.send_on_business(req)
        };

        match send_res {
            Ok(resp) => {
                if let Some(val) = resp.result {
                    if let Ok(res) = serde_json::from_value::<SkillResult>(val.clone()) {
                        let summary = if res.ok {
                            match res.action {
                                SkillAction::List => {
                                    if res.hints.is_empty() {
                                        "当前没有匹配的已验证桌面经验。".into()
                                    } else {
                                        let mut text = format!(
                                            "已找到 {} 条已验证桌面经验。",
                                            res.hints.len()
                                        );
                                        append_skill_hints(&mut text, &res.hints);
                                        text
                                    }
                                }
                                SkillAction::Get => {
                                    if let Some(s) = res.skill.as_ref() {
                                        format!(
                                            "已读取经验 `{}`（v{}，{}）：{}",
                                            s.skill_id, s.version, s.title, s.summary_hint
                                        )
                                    } else {
                                        "已返回桌面经验详情。".into()
                                    }
                                }
                                SkillAction::Save => {
                                    if let Some(s) = res.skill.as_ref() {
                                        format!(
                                            "已保存桌面经验 `{}`（v{}，{}）。",
                                            s.skill_id, s.version, s.title
                                        )
                                    } else {
                                        "已保存桌面经验。".into()
                                    }
                                }
                                SkillAction::Mark => {
                                    if let Some(s) = res.skill.as_ref() {
                                        let status_label = match s.status {
                                            SkillStatus::Active => "生效中",
                                            SkillStatus::Draft => "草稿",
                                            SkillStatus::Stale => "已过时",
                                            SkillStatus::RolledBack => "已回滚",
                                        };
                                        format!(
                                            "已更新经验 `{}` 验证记录（成功 {} 次，失败 {} 次，状态：{}）。",
                                            s.skill_id,
                                            s.stats.success_count,
                                            s.stats.failure_count,
                                            status_label
                                        )
                                    } else {
                                        "已更新桌面经验验证记录。".into()
                                    }
                                }
                                SkillAction::Rollback => {
                                    if let Some(s) = res.skill.as_ref() {
                                        format!(
                                            "已回滚桌面经验 `{}` 至 v{}。",
                                            s.skill_id, s.version
                                        )
                                    } else {
                                        "已回滚桌面经验。".into()
                                    }
                                }
                            }
                        } else {
                            res.message
                                .clone()
                                .unwrap_or_else(|| "桌面经验操作未成功，请按提示核对后重试。".into())
                        };
                        return mcp_tool_reply(
                            summary,
                            serde_json::to_value(res).unwrap(),
                            None,
                            false,
                        );
                    }
                    return mcp_tool_reply("已返回桌面经验结果。", val, None, false);
                }
                let err = resp.error.unwrap_or(aerodesk_protocol::IpcError {
                    code: ErrorCode::InternalError,
                    message: "empty daemon response".into(),
                });
                mcp_tool_reply(
                    format!("桌面经验操作失败：{}", err.message),
                    json!({"ok": false, "code": err.code, "message": err.message}),
                    None,
                    err.code == ErrorCode::InternalError,
                )
            }
            Err(send_err) => {
                let (code, next, summary, msg) = classify_non_mutating_pipe_error(send_err);
                mcp_tool_reply(
                    summary,
                    json!({"ok": false, "code": code, "next": next, "message": msg}),
                    None,
                    code == ErrorCode::InternalError,
                )
            }
        }
    }

    fn call_control(&mut self, args: Value) -> Value {
        let parsed = match parse_mcp_control_request(args) {
            Ok(p) => p,
            Err(reply) => return reply,
        };
        let id = self.alloc_ipc_id();
        // `resume` travels on the persistent business pipe so the daemon can verify same-owner +
        // same-live-connection continuity for in-place rebind; `stop`/`pause`/`release` keep using
        // the independent fast-lane control pipe so emergency stop never queues behind writes.
        let use_business = parsed.action == ControlAction::Resume;
        let req = IpcRequest {
            id,
            method: "desktop_control".into(),
            params: serde_json::to_value(&parsed).unwrap(),
            caller: Some(self.config.caller.clone()),
            channel: if use_business {
                IpcChannelKind::Business
            } else {
                IpcChannelKind::Control
            },
        };

        if matches!(parsed.action, ControlAction::Release | ControlAction::Stop) {
            self.surfaced_skills.clear();
        }
        let send_res = if use_business {
            self.send_on_business(req)
        } else {
            self.send_on_control(req)
        };
        match send_res {
            Ok(resp) => {
                if let Some(val) = resp.result {
                    let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
                    let state = val.get("state").and_then(Value::as_str).unwrap_or("unknown");
                    let summary = if ok {
                        format!("控制指令已生效，当前状态：{state}。")
                    } else {
                        let code = val
                            .get("code")
                            .and_then(|v| serde_json::from_value::<ErrorCode>(v.clone()).ok());
                        let owner = val
                            .get("owner")
                            .and_then(|v| serde_json::from_value::<PublicOwnerSummary>(v.clone()).ok());
                        let msg = val.get("message").and_then(Value::as_str);
                        format_non_ok_summary(code, owner.as_ref(), msg, "控制指令未生效。")
                    };
                    return mcp_tool_reply(summary, val, None, false);
                }
                let err = resp.error.unwrap_or(aerodesk_protocol::IpcError {
                    code: ErrorCode::InternalError,
                    message: "empty control response".into(),
                });
                let mut err_obj = json!({"ok": false, "code": err.code, "message": err.message});
                if err.code == ErrorCode::Busy {
                    err_obj["next"] = json!(NextHint::WaitOwner);
                }
                mcp_tool_reply(
                    format!("控制指令错误：{}", err.message),
                    err_obj,
                    None,
                    err.code == ErrorCode::InternalError,
                )
            }
            Err(send_err) => {
                let (code, next, summary, msg) = classify_non_mutating_pipe_error(send_err);
                mcp_tool_reply(
                    summary,
                    json!({
                        "ok": false,
                        "code": code,
                        "next": next,
                        "message": msg
                    }),
                    None,
                    code == ErrorCode::InternalError,
                )
            }
        }
    }
}

fn write_json_line<W: Write>(writer: &Arc<Mutex<W>>, reply: &Value) -> Result<(), String> {
    let mut out =
        serde_json::to_string(reply).map_err(|e| format!("failed to serialize MCP response: {e}"))?;
    out.push('\n');
    let mut w = writer.lock().map_err(|_| "stdout mutex poisoned".to_string())?;
    w.write_all(out.as_bytes())
        .map_err(|e| format!("stdout write error: {e}"))?;
    w.flush().map_err(|e| format!("stdout flush error: {e}"))
}

fn extract_control_tool_call(line: &str) -> Option<(Value, Value)> {
    let v: Value = serde_json::from_str(line).ok()?;
    let id = v.get("id")?;
    if id.is_null() {
        return None;
    }
    if v.get("method").and_then(Value::as_str) != Some("tools/call") {
        return None;
    }
    let params = v.get("params")?;
    if params.get("name").and_then(Value::as_str) != Some("desktop_control") {
        return None;
    }
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    // Keep `resume` on the persistent business connection so the daemon verifies same live connection.
    // `pause`, `stop`, `release` (and invalid actions) stay on the independent fast-lane control pipe.
    if args.get("action").and_then(Value::as_str) == Some("resume") {
        return None;
    }
    Some((id.clone(), args))
}

fn dispatch_control_fast_lane(
    factory: &dyn PipeClientFactory,
    caller: &CallerCard,
    ipc_id: u64,
    args: Value,
    timeout: Duration,
) -> Value {
    let parsed = match parse_mcp_control_request(args) {
        Ok(p) => p,
        Err(reply) => return reply,
    };
    let req = IpcRequest {
        id: ipc_id,
        method: "desktop_control".into(),
        params: serde_json::to_value(&parsed).unwrap(),
        caller: Some(caller.clone()),
        channel: IpcChannelKind::Control,
    };
    let send_res = (|| -> Result<IpcResponse, RpcSendError> {
        let mut conn = factory
            .connect_control(timeout)
            .map_err(RpcSendError::ConnectFailed)?;
        let line = encode_jsonl_line(&req)
            .map_err(|e| RpcSendError::ConnectFailed(PipeError::Io(e.to_string())))?;
        if let Err(err) = conn.write_line(&line) {
            conn.close();
            return Err(RpcSendError::InFlight(err));
        }
        let resp_line = match conn.read_line(timeout) {
            Ok(l) => l,
            Err(err) => {
                conn.close();
                return Err(RpcSendError::InFlight(err));
            }
        };
        conn.close();
        match decode_jsonl_line::<IpcResponse>(&resp_line) {
            Ok(resp) if resp.id == ipc_id => Ok(resp),
            Ok(resp) => Err(RpcSendError::InFlight(PipeError::Io(format!(
                "control response id mismatch: expected {ipc_id}, got {}",
                resp.id
            )))),
            Err(e) => Err(RpcSendError::InFlight(PipeError::Io(e))),
        }
    })();

    match send_res {
        Ok(resp) => {
            if let Some(val) = resp.result {
                let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let state = val.get("state").and_then(Value::as_str).unwrap_or("unknown");
                let summary = if ok {
                    format!("控制指令已生效，当前状态：{state}。")
                } else {
                    let code = val
                        .get("code")
                        .and_then(|v| serde_json::from_value::<ErrorCode>(v.clone()).ok());
                    let owner = val
                        .get("owner")
                        .and_then(|v| serde_json::from_value::<PublicOwnerSummary>(v.clone()).ok());
                    let msg = val.get("message").and_then(Value::as_str);
                    format_non_ok_summary(code, owner.as_ref(), msg, "控制指令未生效。")
                };
                return mcp_tool_reply(summary, val, None, false);
            }
            let err = resp.error.unwrap_or(aerodesk_protocol::IpcError {
                code: ErrorCode::InternalError,
                message: "empty control response".into(),
            });
            let mut err_obj = json!({"ok": false, "code": err.code, "message": err.message});
            if err.code == ErrorCode::Busy {
                err_obj["next"] = json!(NextHint::WaitOwner);
            }
            mcp_tool_reply(
                format!("控制指令错误：{}", err.message),
                err_obj,
                None,
                err.code == ErrorCode::InternalError,
            )
        }
        Err(send_err) => {
            let (code, next, summary, msg) = classify_non_mutating_pipe_error(send_err);
            mcp_tool_reply(
                summary,
                json!({"ok": false, "code": code, "next": next, "message": msg}),
                None,
                code == ErrorCode::InternalError,
            )
        }
    }
}

fn is_resolved_op(op: &ActBatchResult) -> bool {
    matches!(
        op.phase,
        ActionPhase::Succeeded
            | ActionPhase::Submitted
            | ActionPhase::Failed
            | ActionPhase::Cancelled
    ) || op.code == Some(ErrorCode::ConfirmationRequired)
}

fn is_resolved_raw_val(val: &Value) -> bool {
    matches!(
        val.get("phase").and_then(Value::as_str),
        Some("succeeded" | "submitted" | "failed" | "cancelled")
    ) || val.get("code").and_then(Value::as_str) == Some("confirmation_required")
}

fn format_non_ok_summary(
    code: Option<ErrorCode>,
    owner: Option<&PublicOwnerSummary>,
    message: Option<&str>,
    fallback: &str,
) -> String {
    let msg = message.map(str::trim).filter(|m| !m.is_empty());
    match code {
        Some(ErrorCode::Busy) => {
            if let Some(holder) = owner.map(|o| o.label.as_str()) {
                match msg {
                    Some(m) if !m.starts_with("Desktop is currently held by") => {
                        format!("桌面正由「{holder}」使用中，暂无法执行当前请求：{m}")
                    }
                    _ => format!("桌面正由「{holder}」使用中，暂无法执行当前请求。"),
                }
            } else if let Some(m) = msg {
                format!("当前桌面或目标正忙（非真人接管）：{m}")
            } else {
                "当前桌面正忙，请稍后重试。".into()
            }
        }
        Some(ErrorCode::SessionPaused) => {
            if let Some(m) = msg {
                if m.contains("非真人接管") || m.contains("非当前运行中") || m.contains("非本次") {
                    return m.to_string();
                }
                match owner.and_then(|o| o.pause_reason.as_deref()) {
                    Some("unknown_in_flight") => {
                        format!("当前会话处于保护性软暂停（原因：上步结果待核，非真人接管，无需打扰询问本人）：{m}")
                    }
                    Some("owner_pause") => {
                        format!("当前会话已暂停（非真人接管，无需打扰询问本人）：{m}")
                    }
                    _ => format!("当前会话处于暂停态（非真人接管）：{m}"),
                }
            } else {
                match owner.and_then(|o| o.pause_reason.as_deref()) {
                    Some("unknown_in_flight") => "上一步操作结果待核，会话已自动进入保护性软暂停（非真人接管，无需打扰询问本人）；请先调 desktop_status 查账，确认需继续观察直接调 desktop_control(action=\"resume\")。".into(),
                    _ => "当前会话已暂停（非真人接管，无需打扰询问本人）；请先调 desktop_control(action=\"resume\") 恢复后再重新观察。".into(),
                }
            }
        }
        Some(ErrorCode::UserDeclined) => {
            with_user_declined_guidance(msg.unwrap_or("本人已在确认窗口明确选择暂不开始"))
        }
        Some(ErrorCode::ApprovalUnavailable) => {
            with_approval_unavailable_guidance(msg.unwrap_or("开跑确认提示未能就绪或等待超时"))
        }
        Some(ErrorCode::InternalError) if msg.is_some_and(is_monitor_fault_message) => {
            with_monitor_fault_guidance(msg.unwrap_or("键鼠或屏幕监视发生内部异常"))
        }
        Some(ErrorCode::UserControl) => {
            let base = msg.unwrap_or("桌面控制已交还给真人或远控会话");
            with_interrupt_guidance(base)
        }
        _ => msg.map(str::to_string).unwrap_or_else(|| fallback.to_string()),
    }
}

fn classify_non_mutating_pipe_error(err: RpcSendError) -> (ErrorCode, NextHint, String, String) {
    let pipe_err = match err {
        RpcSendError::ConnectFailed(e) | RpcSendError::InFlight(e) => e,
    };
    match pipe_err {
        PipeError::Offline(msg) => (
            ErrorCode::DaemonOffline,
            NextHint::StartDaemon,
            "AeroDesk 后台服务当前离线，请先启动 `aerodesk.exe daemon`（未自动拉起旧助手）。".into(),
            format!("AeroDesk daemon offline: {msg}"),
        ),
        PipeError::Timeout(msg) => (
            ErrorCode::Busy,
            NextHint::WaitOwner,
            "与 AeroDesk 后台通信超时（后台可能正忙，未判定为离线）。".into(),
            format!("AeroDesk daemon RPC timeout: {msg}"),
        ),
        PipeError::Disconnected(msg) => (
            ErrorCode::DaemonOffline,
            NextHint::StartDaemon,
            "与 AeroDesk 后台的连接已断开。".into(),
            format!("AeroDesk daemon disconnected: {msg}"),
        ),
        PipeError::DaemonError {
            code: ErrorCode::Busy,
            message,
        } => (
            ErrorCode::Busy,
            NextHint::WaitOwner,
            format!("AeroDesk 后台当前连接繁忙，未执行操作，请稍后重试：{message}"),
            message,
        ),
        PipeError::DaemonError {
            code: ErrorCode::ProtocolError,
            message,
        } => (
            ErrorCode::ProtocolError,
            NextHint::FixRequest,
            format!("AeroDesk 协议版本或握手不匹配（非服务离线）：{message}"),
            message,
        ),
        PipeError::DaemonError {
            code: ErrorCode::InvalidParams,
            message,
        } => (
            ErrorCode::InvalidParams,
            NextHint::FixRequest,
            format!("请求参数被后台拒绝：{message}"),
            message,
        ),
        PipeError::DaemonError { code, message } => (
            code,
            NextHint::Reobserve,
            format!("AeroDesk 后台返回错误：{message}"),
            message,
        ),
        PipeError::Io(msg) => (
            ErrorCode::InternalError,
            NextHint::StartDaemon,
            format!("与 AeroDesk 后台通信发生底层错误：{msg}"),
            msg,
        ),
    }
}

/// Validates `desktop_control` arguments at the MCP boundary.
/// Strictly blocks internal daemon-only actions (`remote_hold` / `remote_release`) before touching the control pipe.
fn parse_mcp_control_request(args: Value) -> Result<ControlRequest, Value> {
    let parsed: ControlRequest = serde_json::from_value(if args.is_null() {
        json!({})
    } else {
        args
    })
    .map_err(|e| {
        mcp_tool_reply(
            format!("desktop_control 参数格式有误：{e}"),
            json!({
                "ok": false,
                "code": ErrorCode::InvalidParams,
                "next": NextHint::FixRequest,
                "message": format!("Invalid desktop_control params: {e}")
            }),
            None,
            false,
        )
    })?;

    match parsed.action {
        ControlAction::Pause
        | ControlAction::Resume
        | ControlAction::Stop
        | ControlAction::Release => Ok(parsed),
        ControlAction::RemoteHold | ControlAction::RemoteRelease => Err(mcp_tool_reply(
            "MCP 通道不允许调用内部控制动作（仅支持 pause/resume/stop/release）。",
            json!({
                "ok": false,
                "code": ErrorCode::InvalidParams,
                "next": NextHint::FixRequest,
                "message": "MCP desktop_control only allows pause, resume, stop, or release; remote_hold/remote_release are internal-only."
            }),
            None,
            false,
        )),
    }
}

/// Appends ultra-compact proactive experience hints to tool text summaries so models never miss them.
fn append_skill_hints(summary: &mut String, hints: &[SkillHint]) {
    for hint in hints {
        summary.push_str("\n💡 经验提示：[");
        summary.push_str(&hint.skill_id);
        summary.push_str("] ");
        summary.push_str(&hint.summary_hint);
        if let Some(cp) = hint
            .checkpoint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            summary.push_str("（核验：");
            summary.push_str(cp);
            summary.push('）');
        }
    }
}

/// Extracts the base64 image block from an optional `post_observe` snapshot and clears
/// `data_base64` in-place so `structuredContent` never duplicates raw image bytes.
fn take_post_observe_image(post_observe: &mut Option<PostObserveSnapshot>) -> Option<Value> {
    let po = post_observe.as_mut()?;
    let img = po.image.as_mut()?;
    if img.data_base64.is_empty() {
        return None;
    }
    let block = json!({
        "type": "image",
        "data": img.data_base64,
        "mimeType": img.mime_type
    });
    img.data_base64.clear();
    Some(block)
}

/// Appends concise post-observe metadata (snapshot id, elements count, image dimensions, URL, skill hints)
/// to an action/launch text summary.
fn append_post_observe_summary(summary: &mut String, post_observe: Option<&PostObserveSnapshot>) {
    let Some(po) = post_observe else {
        return;
    };
    let mut parts = Vec::new();
    if !po.elements.is_empty() {
        parts.push(format!("控件 {} 项", po.elements.len()));
    }
    if let Some(img) = po.image.as_ref() {
        parts.push(format!("截图 `{}` {}x{}", img.image_id, img.width, img.height));
    }
    if parts.is_empty() {
        summary.push_str(&format!(" 已附带终态快照 `{}`。", po.snapshot_id));
    } else {
        summary.push_str(&format!(
            " 已附带终态快照 `{}`（{}）。",
            po.snapshot_id,
            parts.join("，")
        ));
    }
    if let Some(url) = po
        .page_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
    {
        summary.push_str(" 当前页面：");
        summary.push_str(&compact_url_for_summary(url));
        summary.push('。');
    }
    append_skill_hints(summary, &po.skill_hints);
}

/// Recursively removes any `data_base64` key from a structured JSON value so raw image bytes
/// can NEVER leak back into `structuredContent` or the machine-readable JSON TextContent block
/// (covering observe, zoom, post_observe, and raw fallback replies alike).
fn strip_base64_recursively(val: &mut Value) {
    match val {
        Value::Object(map) => {
            map.remove("data_base64");
            for v in map.values_mut() {
                strip_base64_recursively(v);
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                strip_base64_recursively(item);
            }
        }
        _ => {}
    }
}

/// Shortens long query strings (`?` + >24 chars) for the human summary in `content[0]`
/// while keeping the full exact `page_url` untouched in the structured JSON payload.
fn compact_url_for_summary(url: &str) -> String {
    if let Some(q_idx) = url.find('?') {
        let query_part = &url[q_idx + 1..];
        if query_part.chars().count() > 24 {
            let prefix: String = query_part.chars().take(24).collect();
            return format!("{}?{prefix}…", &url[..q_idx]);
        }
    }
    url.to_string()
}

/// Lossless MCP outbound compaction applied BEFORE building both `content[last]` and
/// `structuredContent` (guaranteeing 100% parity for text-only MCP hosts):
/// - strips internal-only fields never accepted by any MCP tool (`hwnd`, `pid`, `mime_type`,
///   tray `bounds`/`chevron_bounds`, default `virtual_origin: [0, 0]`, default `scale: [1.0, 1.0]`,
///   and `post_observe.window` ONLY when identical to top-level `window`),
/// - removes redundant `aria_role` synonyms while preserving `selected: false` and `execution_attempts`,
/// - preserves non-default `scale`/`virtual_origin`, `window_id`, `non_activating`, `wakeable`,
///   `@ref`, `invokable`, `value_preview: ""`, `editable`, `focused`, `truncated`, `bounds`,
///   `image_id`, `width`, `height`, `code`, `next`, `evidence`, and `confirmation`.
fn compact_mcp_structured(val: &mut Value) {
    strip_base64_recursively(val);
    let Some(root) = val.as_object_mut() else {
        return;
    };

    fn slim_window(w: &mut Value) {
        if let Some(m) = w.as_object_mut() {
            m.remove("hwnd");
            m.remove("pid");
        }
    }
    fn slim_image(img: &mut Value) {
        if let Some(m) = img.as_object_mut() {
            m.remove("mime_type");
            let is_default_origin = m
                .get("virtual_origin")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.len() == 2
                        && arr[0].as_i64() == Some(0)
                        && arr[1].as_i64() == Some(0)
                });
            if is_default_origin {
                m.remove("virtual_origin");
            }
            let is_default_scale = m
                .get("scale")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.len() == 2
                        && arr[0].as_f64().is_some_and(|s| (s - 1.0).abs() < 1e-6)
                        && arr[1].as_f64().is_some_and(|s| (s - 1.0).abs() < 1e-6)
                });
            if is_default_scale {
                m.remove("scale");
            }
        }
    }
    fn slim_elements(elems: &mut Value) {
        let Some(arr) = elems.as_array_mut() else {
            return;
        };
        for el in arr {
            let Some(m) = el.as_object_mut() else {
                continue;
            };
            let role = m
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if let Some(aria) = m.get("aria_role").and_then(Value::as_str) {
                let redundant = matches!(
                    (role.as_str(), aria),
                    ("Button", "button")
                        | ("Edit", "textbox")
                        | ("Hyperlink", "link")
                        | ("TabItem", "tab")
                        | ("CheckBox", "checkbox")
                );
                if redundant {
                    m.remove("aria_role");
                }
            }
        }
    }

    if let Some(w) = root.get_mut("window") {
        slim_window(w);
    }
    let top_window_norm = root.get("window").cloned();
    if let Some(wins) = root.get_mut("windows").and_then(Value::as_array_mut) {
        for w in wins {
            slim_window(w);
        }
    }
    if let Some(trays) = root.get_mut("tray_items").and_then(Value::as_array_mut) {
        for t in trays {
            if let Some(tm) = t.as_object_mut() {
                tm.remove("bounds");
                tm.remove("chevron_bounds");
            }
        }
    }
    if let Some(img) = root.get_mut("image") {
        slim_image(img);
    }
    if let Some(elems) = root.get_mut("elements") {
        slim_elements(elems);
    }
    if let Some(po) = root.get_mut("post_observe").and_then(Value::as_object_mut) {
        if let Some(pw) = po.get_mut("window") {
            slim_window(pw);
        }
        if let (Some(top_w), Some(po_w)) = (top_window_norm.as_ref(), po.get("window")) {
            if top_w == po_w {
                po.remove("window");
            }
        }
        if let Some(img) = po.get_mut("image") {
            slim_image(img);
        }
        if let Some(elems) = po.get_mut("elements") {
            slim_elements(elems);
        }
    }
}

/// Builds a clean MCP `tools/call` result carrying:
/// - `content[0]`: concise human-readable summary & proactive hints,
/// - optional `content[1]`: native MCP `image` content block,
/// - final `TextContent` block: pure deserializable compact JSON (zero `data_base64`) so hosts that
///   ignore MCP `structuredContent` still receive every `window_id`, `@ref`, `image_id`, `bounds`, and `next`,
/// - `structuredContent`: identical base64-stripped structured JSON for 2025-06-18-aware clients.
/// Expected business outcomes (`busy`, `user_control`, `outcome_unknown`, `daemon_offline`, etc.)
/// keep `isError: false`; true protocol / invalid-params / internal errors retain `isError: true`.
fn mcp_tool_reply(
    summary: impl Into<String>,
    mut structured: Value,
    image_block: Option<Value>,
    is_error: bool,
) -> Value {
    compact_mcp_structured(&mut structured);
    let compact_json = serde_json::to_string(&structured).unwrap_or_else(|_| "{}".into());
    let mut content = vec![json!({
        "type": "text",
        "text": summary.into()
    })];
    if let Some(img) = image_block {
        content.push(img);
    }
    content.push(json!({
        "type": "text",
        "text": compact_json
    }));
    json!({
        "isError": is_error,
        "content": content,
        "structuredContent": structured
    })
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
