use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use aerodesk_protocol::{
    decode_jsonl_line, encode_jsonl_line, ActBatchRequest, ActBatchResult, ActionEffect,
    ActionPhase, AuthorizationScope, CallerCard, DataPaths, DisconnectSignal, ErrorCode,
    HelloParams, HelloResult, IpcChannelKind, IpcRequest, IpcResponse, NextHint, ObserveRequest,
    ObserveResult, OperationRecordSummary, PipeClientFactory, PipeConnection, PipeError,
    StatusRequest, StatusResult, MCP_SERVER_NAME, PROTOCOL_VERSION,
};
use serde_json::{json, Value};

use crate::bridge_store::BridgeOpStore;
use crate::tools::phase1a_tools_list;

const SUPPORTED_MCP_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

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
        }
    }

    fn is_eof(&self) -> bool {
        self.eof_reached
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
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
                        }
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
                        "tools": phase1a_tools_list(self.last_ocr_available, &self.last_capabilities)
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
        let req = IpcRequest {
            id: hello_id,
            method: "hello".into(),
            params: serde_json::to_value(HelloParams {
                version: PROTOCOL_VERSION,
                channel: IpcChannelKind::Business,
                caller: Some(self.config.caller.clone()),
            })
            .unwrap(),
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
            return Err(PipeError::Io(format!(
                "daemon hello rejected ({:?}): {}",
                err.code, err.message
            )));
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
            "desktop_act_batch" | "desktop_observe"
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
            "desktop_observe" => self.call_observe(args),
            "desktop_act_batch" => self.call_act_batch(args),
            "desktop_control" => self.call_control(args),
            unknown => mcp_tool_reply(
                format!("工具 `{unknown}` 当前阶段未开放，Phase 1A 仅提供 desktop_status / desktop_observe / desktop_act_batch / desktop_control。"),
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

    fn call_status(&mut self, args: Value) -> Value {
        let parsed: StatusRequest = match serde_json::from_value(if args.is_null() {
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
                    true,
                );
            }
        };

        let queried_op_id = parsed.operation_id.clone();
        let params_val = serde_json::to_value(&parsed).unwrap();

        match self.send_readonly_with_reconnect("desktop_status", params_val) {
            Ok(resp) => {
                if let Some(val) = resp.result {
                    if let Ok(mut st) = serde_json::from_value::<StatusResult>(val.clone()) {
                        // 1. Resolve the queried operation FIRST before building pending_operations!
                        if let Some(op) = st.operation.as_ref() {
                            if matches!(
                                op.phase,
                                ActionPhase::Succeeded | ActionPhase::Failed | ActionPhase::Cancelled
                            ) {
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
                                                if matches!(
                                                    op.phase,
                                                    ActionPhase::Succeeded
                                                        | ActionPhase::Failed
                                                        | ActionPhase::Cancelled
                                                ) {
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

                        let summary = if let Some(op) = st.operation.as_ref() {
                            format!(
                                "AeroDesk 在线；操作 `{}` 当前状态：{:?} / {:?}。",
                                op.operation_id, op.phase, op.effect
                            )
                        } else if let Some(missing_id) = queried_op_id.as_deref() {
                            format!(
                                "AeroDesk 在线；服务端未查到操作号 `{missing_id}` 的记录（查不到记录不等于请求未送达，请按需观察目标核实）。"
                            )
                        } else if let Some(owner) = st.owner.as_ref() {
                            format!(
                                "AeroDesk 在线；当前桌面由「{}」占用（状态：{}）。",
                                owner.label, owner.state
                            )
                        } else {
                            "AeroDesk 在线，桌面当前空闲待命。".into()
                        };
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
                mcp_tool_reply(
                    format!("查询状态失败：{}", err.message),
                    json!({"ok": false, "online": true, "code": err.code, "message": err.message}),
                    None,
                    true,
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
        let parsed: ObserveRequest = match serde_json::from_value(if args.is_null() {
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
                    true,
                );
            }
        };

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
                        let image_block = obs.image.as_ref().map(|img| {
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
                            let win_title = obs
                                .window
                                .as_ref()
                                .map(|w| w.title.as_str())
                                .unwrap_or("当前窗口");
                            format!(
                                "已获取快照 `{}`（窗口：{}，控件 {} 项）。",
                                obs.snapshot_id.as_deref().unwrap_or("-"),
                                win_title,
                                obs.elements.len()
                            )
                        } else if obs.code == Some(ErrorCode::Busy) {
                            let holder = obs
                                .owner
                                .as_ref()
                                .map(|o| o.label.as_str())
                                .unwrap_or("其他助手");
                            format!("桌面正由「{holder}」使用中，暂无法观察。")
                        } else {
                            obs.message
                                .clone()
                                .unwrap_or_else(|| "观察桌面未成功，请按提示重试。".into())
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
                mcp_tool_reply(
                    format!("观察失败：{}", err.message),
                    json!({"ok": false, "code": err.code, "message": err.message}),
                    None,
                    true,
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
                return mcp_tool_reply(
                    format!("desktop_act_batch 参数有误，未执行任何桌面写入：{e}"),
                    json!({
                        "ok": false,
                        "phase": ActionPhase::Failed,
                        "effect": ActionEffect::None,
                        "completed": 0,
                        "stopped_at": 1,
                        "code": ErrorCode::InvalidParams,
                        "next": NextHint::FixRequest,
                        "message": format!("Invalid desktop_act_batch params: {e}")
                    }),
                    None,
                    true,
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
                true,
            );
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
                    if let Ok(res) = serde_json::from_value::<ActBatchResult>(val.clone()) {
                        if matches!(
                            res.phase,
                            ActionPhase::Succeeded | ActionPhase::Failed | ActionPhase::Cancelled
                        ) {
                            self.op_store.mark_resolved(&op_id);
                        }
                        let summary = match (res.phase, res.effect) {
                            (ActionPhase::Succeeded, ActionEffect::Confirmed) => {
                                format!(
                                    "操作 `{}` 已核实完成（完成 {} 步）。",
                                    res.operation_id, res.completed
                                )
                            }
                            (ActionPhase::Cancelled, ActionEffect::Partial) => {
                                "已立刻让出控制，第一步仅写入了一部分，请重新核对后再决定后续动作。"
                                    .into()
                            }
                            (ActionPhase::Cancelled, _) => {
                                "已立刻让出控制并取消后续动作。".into()
                            }
                            (ActionPhase::Unknown, _) => {
                                format!("操作 `{}` 结果未知，请用 desktop_status(operation_id) 与观察核对目标，切勿盲目重打。", res.operation_id)
                            }
                            _ => res
                                .message
                                .clone()
                                .unwrap_or_else(|| format!("操作 `{}` 未完成。", res.operation_id)),
                        };
                        return mcp_tool_reply(summary, val, None, false);
                    }
                    return mcp_tool_reply("已返回批动作结果。", val, None, false);
                }
                let err = resp.error.unwrap_or(aerodesk_protocol::IpcError {
                    code: ErrorCode::InternalError,
                    message: "empty daemon response".into(),
                });
                if matches!(err.code, ErrorCode::InvalidParams | ErrorCode::ProtocolError) {
                    self.op_store.mark_resolved(&op_id);
                }
                mcp_tool_reply(
                    format!("执行返回协议错误：{}", err.message),
                    json!({
                        "ok": false,
                        "operation_id": op_id,
                        "phase": ActionPhase::Failed,
                        "effect": ActionEffect::None,
                        "completed": 0,
                        "stopped_at": 1,
                        "code": err.code,
                        "message": err.message
                    }),
                    None,
                    true,
                )
            }
            Err(RpcSendError::ConnectFailed(pipe_err)) => {
                // Guaranteed zero bytes transmitted before connect failed!
                self.op_store.mark_resolved(&op_id);
                let (code, next, summary) = match &pipe_err {
                    PipeError::Offline(_) => (
                        ErrorCode::DaemonOffline,
                        NextHint::StartDaemon,
                        "AeroDesk 后台服务当前离线，未发出任何输入。",
                    ),
                    PipeError::Timeout(_) => (
                        ErrorCode::Busy,
                        NextHint::WaitOwner,
                        "连接 AeroDesk 管道超时，未发出任何输入，请稍后再试。",
                    ),
                    _ => (
                        ErrorCode::InternalError,
                        NextHint::StartDaemon,
                        "建立后台连接失败，未发出任何输入。",
                    ),
                };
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
                        "message": pipe_err.to_string()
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

    fn call_control(&mut self, args: Value) -> Value {
        let id = self.alloc_ipc_id();
        let req = IpcRequest {
            id,
            method: "desktop_control".into(),
            params: args,
            caller: Some(self.config.caller.clone()),
            channel: IpcChannelKind::Control,
        };

        match self.send_on_control(req) {
            Ok(resp) => {
                if let Some(val) = resp.result {
                    let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
                    let state = val.get("state").and_then(Value::as_str).unwrap_or("unknown");
                    let summary = if ok {
                        format!("控制指令已生效，当前状态：{state}。")
                    } else {
                        val.get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("控制指令未生效。")
                            .to_string()
                    };
                    return mcp_tool_reply(summary, val, None, false);
                }
                let err = resp.error.unwrap_or(aerodesk_protocol::IpcError {
                    code: ErrorCode::InternalError,
                    message: "empty control response".into(),
                });
                mcp_tool_reply(
                    format!("控制指令错误：{}", err.message),
                    json!({"ok": false, "code": err.code, "message": err.message}),
                    None,
                    true,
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
    Some((id.clone(), args))
}

fn dispatch_control_fast_lane(
    factory: &dyn PipeClientFactory,
    caller: &CallerCard,
    ipc_id: u64,
    args: Value,
    timeout: Duration,
) -> Value {
    let req = IpcRequest {
        id: ipc_id,
        method: "desktop_control".into(),
        params: args,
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
                    val.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("控制指令未生效。")
                        .to_string()
                };
                return mcp_tool_reply(summary, val, None, false);
            }
            let err = resp.error.unwrap_or(aerodesk_protocol::IpcError {
                code: ErrorCode::InternalError,
                message: "empty control response".into(),
            });
            mcp_tool_reply(
                format!("控制指令错误：{}", err.message),
                json!({"ok": false, "code": err.code, "message": err.message}),
                None,
                true,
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
        PipeError::Io(msg) => (
            ErrorCode::InternalError,
            NextHint::StartDaemon,
            format!("与 AeroDesk 后台通信发生底层错误：{msg}"),
            msg,
        ),
    }
}

/// Builds a clean MCP `tools/call` result with concise Markdown text + structuredContent.
/// Expected business outcomes (`busy`, `user_control`, `outcome_unknown`, `daemon_offline`, etc.)
/// keep `isError: false`; true protocol / invalid-params / internal errors retain `isError: true`.
fn mcp_tool_reply(
    summary: impl Into<String>,
    structured: Value,
    image_block: Option<Value>,
    is_error: bool,
) -> Value {
    let mut content = vec![json!({
        "type": "text",
        "text": summary.into()
    })];
    if let Some(img) = image_block {
        content.push(img);
    }
    json!({
        "isError": is_error,
        "content": content,
        "structuredContent": structured
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    use aerodesk_protocol::DisconnectSignal;

    struct MockPipeConn {
        disconnect: DisconnectSignal,
        responses: Arc<Mutex<Vec<Result<String, PipeError>>>>,
        written: Arc<Mutex<Vec<String>>>,
        fail_write_with: Arc<Mutex<Option<PipeError>>>,
        disconnect_signal_calls: Arc<AtomicUsize>,
    }

    impl PipeConnection for MockPipeConn {
        fn write_line(&mut self, line: &str) -> Result<(), PipeError> {
            self.written.lock().unwrap().push(line.to_string());
            if let Some(err) = self.fail_write_with.lock().unwrap().take() {
                return Err(err);
            }
            Ok(())
        }

        fn read_line(&mut self, _timeout: Duration) -> Result<String, PipeError> {
            let mut q = self.responses.lock().unwrap();
            if q.is_empty() {
                return Err(PipeError::Disconnected("mock EOF".into()));
            }
            q.remove(0)
        }

        fn disconnect_signal(&self) -> DisconnectSignal {
            self.disconnect_signal_calls.fetch_add(1, Ordering::SeqCst);
            self.disconnect.clone()
        }

        fn close(&mut self) {
            self.disconnect.trigger();
        }
    }

    struct MockFactory {
        offline: AtomicBool,
        business_connects: AtomicUsize,
        control_connects: AtomicUsize,
        disconnect_signal_calls: Arc<AtomicUsize>,
        business_responses: Arc<Mutex<Vec<Result<String, PipeError>>>>,
        control_responses: Arc<Mutex<Vec<Result<String, PipeError>>>>,
        written: Arc<Mutex<Vec<String>>>,
        fail_write_with: Arc<Mutex<Option<PipeError>>>,
    }

    impl MockFactory {
        fn new() -> Self {
            Self {
                offline: AtomicBool::new(false),
                business_connects: AtomicUsize::new(0),
                control_connects: AtomicUsize::new(0),
                disconnect_signal_calls: Arc::new(AtomicUsize::new(0)),
                business_responses: Arc::new(Mutex::new(Vec::new())),
                control_responses: Arc::new(Mutex::new(Vec::new())),
                written: Arc::new(Mutex::new(Vec::new())),
                fail_write_with: Arc::new(Mutex::new(None)),
            }
        }

        fn push_hello(&self, id: u64) {
            self.business_responses.lock().unwrap().push(Ok(format!(
                r#"{{"id":{id},"result":{{"version":1,"ocr_available":false,"capabilities":["desktop_status","desktop_observe","desktop_act_batch","desktop_control","type_text","value_equals"]}}}}"#
            )));
        }
    }

    impl PipeClientFactory for MockFactory {
        fn connect_business(&self, _timeout: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
            self.business_connects.fetch_add(1, Ordering::SeqCst);
            if self.offline.load(Ordering::SeqCst) {
                return Err(PipeError::Offline("named pipe not found".into()));
            }
            Ok(Box::new(MockPipeConn {
                disconnect: DisconnectSignal::new(),
                responses: Arc::clone(&self.business_responses),
                written: Arc::clone(&self.written),
                fail_write_with: Arc::clone(&self.fail_write_with),
                disconnect_signal_calls: Arc::clone(&self.disconnect_signal_calls),
            }))
        }

        fn connect_control(&self, _timeout: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
            self.control_connects.fetch_add(1, Ordering::SeqCst);
            if self.offline.load(Ordering::SeqCst) {
                return Err(PipeError::Offline("control pipe not found".into()));
            }
            Ok(Box::new(MockPipeConn {
                disconnect: DisconnectSignal::new(),
                responses: Arc::clone(&self.control_responses),
                written: Arc::clone(&self.written),
                fail_write_with: Arc::new(Mutex::new(None)),
                disconnect_signal_calls: Arc::clone(&self.disconnect_signal_calls),
            }))
        }
    }

    fn temp_paths(tag: &str) -> DataPaths {
        DataPaths::from_root(
            std::env::temp_dir()
                .join("aerodesk_tests")
                .join(format!("mcp_{tag}_{}", uuid::Uuid::new_v4())),
        )
    }

    #[test]
    fn offline_daemon_reports_honestly_and_client_never_polls_disconnect_signal() {
        let factory = Arc::new(MockFactory::new());
        factory.offline.store(true, Ordering::SeqCst);
        let paths = temp_paths("offline");
        let caller = CallerCard::new("antigravity", "conv-1", None, true);
        let mut server = McpStdioServer::new(
            McpBridgeConfig {
                caller,
                data_paths: paths.clone(),
                enforced_scope: None,
                connect_timeout: Duration::from_secs(1),
                rpc_timeout: Duration::from_secs(1),
            },
            factory.clone(),
        );

        let reply = server
            .handle_jsonrpc_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"desktop_status","arguments":{}}}"#,
            )
            .unwrap();
        let sc = &reply["result"]["structuredContent"];
        assert_eq!(reply["result"]["isError"], false);
        assert_eq!(sc["online"], false);
        assert_eq!(sc["code"], "daemon_offline");
        assert_eq!(factory.disconnect_signal_calls.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn in_flight_write_error_even_if_offline_variant_forces_unknown_and_strips_injected_scope() {
        let factory = Arc::new(MockFactory::new());
        // First connect triggers hello (ipc id 2 since alloc happens inside ensure_business_connection after id 1!)
        factory.push_hello(2);
        // Simulate write_line returning PipeError::Offline mid-write -> MUST be InFlight => Unknown!
        *factory.fail_write_with.lock().unwrap() = None;
        factory
            .business_responses
            .lock()
            .unwrap()
            .push(Err(PipeError::Offline("late pipe drop during read".into())));
        factory.control_responses.lock().unwrap().push(Ok(
            r#"{"id":3,"result":{"ok":true,"action":"stop","state":"idle","control_epoch":9}}"#
                .into(),
        ));

        let paths = temp_paths("disc");
        let caller = CallerCard::new("antigravity", "conv-stable", None, true);
        let mut server = McpStdioServer::new(
            McpBridgeConfig {
                caller: caller.clone(),
                data_paths: paths.clone(),
                enforced_scope: Some(AuthorizationScope::ReadOnly),
                connect_timeout: Duration::from_secs(1),
                rpc_timeout: Duration::from_secs(1),
            },
            factory.clone(),
        );

        // Model attempts to inject `scope: full_desktop_blacklist` inside arguments
        let act_reply = server
            .handle_jsonrpc_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"desktop_act_batch","arguments":{"operation_id":"draft-99","scope":{"mode":"full_desktop_blacklist","owner_preauthorized":true},"steps":[{"action":"type_text","target":{"ref":"@s8:e2"},"text":"春天来了"}]}}}"#,
            )
            .unwrap();
        assert_eq!(
            act_reply["result"]["structuredContent"]["phase"],
            "unknown"
        );
        assert_eq!(
            act_reply["result"]["structuredContent"]["code"],
            "outcome_unknown"
        );

        // Verify bridge overwrote model's injected scope with enforced ReadOnly!
        let sent_batch: IpcRequest =
            decode_jsonl_line(&factory.written.lock().unwrap()[1]).unwrap();
        assert_eq!(sent_batch.params["scope"]["mode"], "read_only");

        // Control uses dedicated connect_control channel
        let ctrl_reply = server
            .handle_jsonrpc_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_control","arguments":{"action":"stop"}}}"#,
            )
            .unwrap();
        assert_eq!(ctrl_reply["result"]["structuredContent"]["ok"], true);
        assert_eq!(factory.control_connects.load(Ordering::SeqCst), 1);

        // Restart bridge with same stable binding -> offline status still lists unresolved draft-99
        factory.offline.store(true, Ordering::SeqCst);
        let mut restarted = McpStdioServer::new(
            McpBridgeConfig {
                caller,
                data_paths: paths.clone(),
                enforced_scope: None,
                connect_timeout: Duration::from_secs(1),
                rpc_timeout: Duration::from_secs(1),
            },
            factory.clone(),
        );
        let status_after = restarted
            .handle_jsonrpc_line(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"desktop_status","arguments":{}}}"#,
            )
            .unwrap();
        let pending = status_after["result"]["structuredContent"]["pending_operations"]
            .as_array()
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["operation_id"], "draft-99");
        assert_eq!(factory.disconnect_signal_calls.load(Ordering::SeqCst), 0);

        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn observe_image_emits_dedicated_mcp_image_block_and_omits_empty_base64_key() {
        let factory = Arc::new(MockFactory::new());
        factory.push_hello(2);
        factory.business_responses.lock().unwrap().push(Ok(
            r#"{"id":1,"result":{"ok":true,"snapshot_id":"s9","control_epoch":2,"elements":[],"image":{"image_id":"img1","mime_type":"image/jpeg","width":100,"height":80,"virtual_origin":[0,0],"scale":[1.0,1.0],"data_base64":"AAAA"},"truncated":false}}"#
                .into(),
        ));

        let paths = temp_paths("img");
        let caller = CallerCard::new("antigravity", "conv-img", None, true);
        let mut server = McpStdioServer::new(
            McpBridgeConfig {
                caller,
                data_paths: paths.clone(),
                enforced_scope: None,
                connect_timeout: Duration::from_secs(1),
                rpc_timeout: Duration::from_secs(1),
            },
            factory,
        );

        let reply = server
            .handle_jsonrpc_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"view":"image"}}}"#,
            )
            .unwrap();
        let content = reply["result"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["data"], "AAAA");
        // Empty `data_base64` key is completely omitted via skip_serializing_if
        assert!(reply["result"]["structuredContent"]["image"]
            .get("data_base64")
            .is_none());

        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn rejects_null_id_and_marks_unknown_tool_is_error_true() {
        let factory = Arc::new(MockFactory::new());
        let paths = temp_paths("proto");
        let mut server = McpStdioServer::new(
            McpBridgeConfig {
                caller: CallerCard::new("antigravity", "c", None, false),
                data_paths: paths.clone(),
                enforced_scope: None,
                connect_timeout: Duration::from_secs(1),
                rpc_timeout: Duration::from_secs(1),
            },
            factory,
        );

        let null_id = server
            .handle_jsonrpc_line(r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#)
            .unwrap();
        assert_eq!(null_id["error"]["code"], -32600);

        let unknown_tool = server
            .handle_jsonrpc_line(
                r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"desktop_skill","arguments":{}}}"#,
            )
            .unwrap();
        assert_eq!(unknown_tool["result"]["isError"], true);

        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn same_bridge_control_bypasses_blocked_act_batch() {
        struct BlockingBusinessConn {
            entered_wait: Arc<(Mutex<bool>, std::sync::Condvar)>,
            gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
            hello_sent: bool,
            disconnect: DisconnectSignal,
        }
        impl PipeConnection for BlockingBusinessConn {
            fn write_line(&mut self, _line: &str) -> Result<(), PipeError> {
                Ok(())
            }
            fn read_line(&mut self, _timeout: Duration) -> Result<String, PipeError> {
                if !self.hello_sent {
                    self.hello_sent = true;
                    return Ok(r#"{"id":2,"result":{"version":1,"ocr_available":false,"capabilities":["desktop_status","desktop_observe","desktop_act_batch","desktop_control"]}}"#.into());
                }
                // Signal that the business request is actively blocked inside read_line
                {
                    let (lock, cv) = &*self.entered_wait;
                    *lock.lock().unwrap() = true;
                    cv.notify_all();
                }
                // Block act_batch until control stop releases the gate!
                let (lock, cv) = &*self.gate;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = cv.wait(released).unwrap();
                }
                Ok(r#"{"id":1,"result":{"ok":false,"operation_id":"op-slow","phase":"cancelled","effect":"none","completed":0,"stopped_at":1,"code":"user_control"}}"#.into())
            }
            fn disconnect_signal(&self) -> DisconnectSignal {
                self.disconnect.clone()
            }
            fn close(&mut self) {}
        }

        struct UnblockingControlConn {
            gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
            last_id: u64,
            ctrl_hits: Arc<AtomicUsize>,
            disconnect: DisconnectSignal,
        }
        impl PipeConnection for UnblockingControlConn {
            fn write_line(&mut self, line: &str) -> Result<(), PipeError> {
                let req: IpcRequest = decode_jsonl_line(line).unwrap();
                self.last_id = req.id;
                self.ctrl_hits.fetch_add(1, Ordering::SeqCst);
                let (lock, cv) = &*self.gate;
                *lock.lock().unwrap() = true;
                cv.notify_all();
                Ok(())
            }
            fn read_line(&mut self, _timeout: Duration) -> Result<String, PipeError> {
                Ok(format!(
                    r#"{{"id":{},"result":{{"ok":true,"action":"stop","state":"idle","control_epoch":5}}}}"#,
                    self.last_id
                ))
            }
            fn disconnect_signal(&self) -> DisconnectSignal {
                self.disconnect.clone()
            }
            fn close(&mut self) {}
        }

        struct BlockingFactory {
            entered_wait: Arc<(Mutex<bool>, std::sync::Condvar)>,
            gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
            ctrl_hits: Arc<AtomicUsize>,
        }
        impl PipeClientFactory for BlockingFactory {
            fn connect_business(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
                Ok(Box::new(BlockingBusinessConn {
                    entered_wait: Arc::clone(&self.entered_wait),
                    gate: Arc::clone(&self.gate),
                    hello_sent: false,
                    disconnect: DisconnectSignal::new(),
                }))
            }
            fn connect_control(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
                Ok(Box::new(UnblockingControlConn {
                    gate: Arc::clone(&self.gate),
                    last_id: 0,
                    ctrl_hits: Arc::clone(&self.ctrl_hits),
                    disconnect: DisconnectSignal::new(),
                }))
            }
        }

        struct NotifyingBuf {
            buf: Arc<Mutex<Vec<u8>>>,
            reply_lines: Arc<(Mutex<usize>, std::sync::Condvar)>,
        }
        impl Write for NotifyingBuf {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                let newlines = data.iter().filter(|&&b| b == b'\n').count();
                self.buf.lock().unwrap().extend_from_slice(data);
                if newlines > 0 {
                    let (lock, cv) = &*self.reply_lines;
                    *lock.lock().unwrap() += newlines;
                    cv.notify_all();
                }
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let entered_wait = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let ctrl_hits = Arc::new(AtomicUsize::new(0));
        let reply_lines = Arc::new((Mutex::new(0usize), std::sync::Condvar::new()));
        let factory = Arc::new(BlockingFactory {
            entered_wait: Arc::clone(&entered_wait),
            gate: Arc::clone(&gate),
            ctrl_hits: Arc::clone(&ctrl_hits),
        });
        let paths = temp_paths("fast_ctrl");
        let server = McpStdioServer::new(
            McpBridgeConfig {
                caller: CallerCard::new("antigravity", "conv-fast", None, true),
                data_paths: paths.clone(),
                enforced_scope: None,
                connect_timeout: Duration::from_secs(1),
                rpc_timeout: Duration::from_secs(5),
            },
            factory.clone(),
        );

        let act_line = concat!(
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"desktop_act_batch","arguments":{"operation_id":"op-slow","steps":[{"action":"type_text","target":{"ref":"@s8:e2"},"text":"春天来了"}]}}}"#,
            "\n"
        );
        let ctrl_line = concat!(
            r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"desktop_control","arguments":{"action":"stop"}}}"#,
            "\n"
        );

        struct StagedStdin {
            step: usize,
            act_line: Vec<u8>,
            ctrl_line: Vec<u8>,
            entered_wait: Arc<(Mutex<bool>, std::sync::Condvar)>,
            reply_lines: Arc<(Mutex<usize>, std::sync::Condvar)>,
        }
        impl std::io::Read for StagedStdin {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.step {
                    0 => {
                        self.step = 1;
                        let n = self.act_line.len().min(buf.len());
                        buf[..n].copy_from_slice(&self.act_line[..n]);
                        Ok(n)
                    }
                    1 => {
                        // Wait until desktop_act_batch is genuinely blocked inside business pipe read_line!
                        let (lock, cv) = &*self.entered_wait;
                        let mut entered = lock.lock().unwrap();
                        while !*entered {
                            entered = cv.wait(entered).unwrap();
                        }
                        self.step = 2;
                        let n = self.ctrl_line.len().min(buf.len());
                        buf[..n].copy_from_slice(&self.ctrl_line[..n]);
                        Ok(n)
                    }
                    _ => {
                        // Hold stdin open until BOTH JSON-RPC replies have been written to stdout
                        let (lock, cv) = &*self.reply_lines;
                        let mut count = lock.lock().unwrap();
                        while *count < 2 {
                            count = cv.wait(count).unwrap();
                        }
                        Ok(0)
                    }
                }
            }
        }

        let reader = std::io::BufReader::new(StagedStdin {
            step: 0,
            act_line: act_line.as_bytes().to_vec(),
            ctrl_line: ctrl_line.as_bytes().to_vec(),
            entered_wait,
            reply_lines: Arc::clone(&reply_lines),
        });
        let out_bytes = Arc::new(Mutex::new(Vec::new()));
        server
            .run_stdio(
                reader,
                NotifyingBuf {
                    buf: Arc::clone(&out_bytes),
                    reply_lines,
                },
            )
            .unwrap();

        assert!(ctrl_hits.load(Ordering::SeqCst) >= 1);
        let text = String::from_utf8(out_bytes.lock().unwrap().clone()).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().any(|v| v["id"] == 11 && v["result"]["structuredContent"]["ok"] == true));
        assert!(lines.iter().any(|v| v["id"] == 10 && v["result"]["structuredContent"]["phase"] == "cancelled"));

        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn stdin_eof_drops_queued_writes_without_sending_user_stop() {
        use std::io::Cursor;

        struct EofTestConn {
            hello_sent: bool,
            disconnect: DisconnectSignal,
            act_writes: Arc<AtomicUsize>,
            first_started: Arc<(Mutex<bool>, std::sync::Condvar)>,
        }
        impl PipeConnection for EofTestConn {
            fn write_line(&mut self, line: &str) -> Result<(), PipeError> {
                if line.contains("desktop_act_batch") {
                    self.act_writes.fetch_add(1, Ordering::SeqCst);
                    let (lock, cv) = &*self.first_started;
                    *lock.lock().unwrap() = true;
                    cv.notify_all();
                }
                Ok(())
            }
            fn read_line(&mut self, _timeout: Duration) -> Result<String, PipeError> {
                if !self.hello_sent {
                    self.hello_sent = true;
                    return Ok(r#"{"id":2,"result":{"version":1,"ocr_available":false,"capabilities":["desktop_status","desktop_observe","desktop_act_batch","desktop_control"]}}"#.into());
                }
                // Wait until EOF triggers disconnect_signal (simulating WinConnection external abort)
                for _ in 0..200 {
                    if self.disconnect.is_triggered() {
                        return Err(PipeError::Disconnected("aborted on stdin EOF".into()));
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(PipeError::Timeout("timed out".into()))
            }
            fn disconnect_signal(&self) -> DisconnectSignal {
                self.disconnect.clone()
            }
            fn close(&mut self) {
                self.disconnect.trigger();
            }
        }

        struct EofFactory {
            act_writes: Arc<AtomicUsize>,
            control_connects: Arc<AtomicUsize>,
            first_started: Arc<(Mutex<bool>, std::sync::Condvar)>,
        }
        impl PipeClientFactory for EofFactory {
            fn connect_business(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
                Ok(Box::new(EofTestConn {
                    hello_sent: false,
                    disconnect: DisconnectSignal::new(),
                    act_writes: Arc::clone(&self.act_writes),
                    first_started: Arc::clone(&self.first_started),
                }))
            }
            fn connect_control(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
                self.control_connects.fetch_add(1, Ordering::SeqCst);
                Err(PipeError::Offline("control must not be called on EOF".into()))
            }
        }

        let act_writes = Arc::new(AtomicUsize::new(0));
        let control_connects = Arc::new(AtomicUsize::new(0));
        let first_started = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let factory = Arc::new(EofFactory {
            act_writes: Arc::clone(&act_writes),
            control_connects: Arc::clone(&control_connects),
            first_started,
        });
        let paths = temp_paths("eof_drop");
        let server = McpStdioServer::new(
            McpBridgeConfig {
                caller: CallerCard::new("antigravity", "conv-eof", None, true),
                data_paths: paths.clone(),
                enforced_scope: None,
                connect_timeout: Duration::from_secs(1),
                rpc_timeout: Duration::from_secs(2),
            },
            factory,
        );

        // Two writes queued immediately before EOF; the second queued write MUST NOT run,
        // and NO synthetic desktop_control(stop) may be sent!
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"desktop_act_batch","arguments":{"operation_id":"op-1","steps":[{"action":"type_text","target":{"ref":"@s8:e2"},"text":"一"}]}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_act_batch","arguments":{"operation_id":"op-2","steps":[{"action":"type_text","target":{"ref":"@s8:e2"},"text":"二"}]}}}"#,
            "\n"
        );
        server
            .run_stdio(Cursor::new(input.as_bytes()), std::io::sink())
            .unwrap();

        // Queued second write execution count is strictly 0 (at most first write started before EOF, or 0 if EOF won race).
        assert!(act_writes.load(Ordering::SeqCst) <= 1);
        assert_eq!(
            control_connects.load(Ordering::SeqCst),
            0,
            "stdin EOF must NEVER send synthetic desktop_control(stop) that could clear UserTakeover"
        );

        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn stdin_eof_during_hello_handshake_blocks_business_forward_with_zero_writes() {
        // Deterministic race reproduction:
        // 1. Worker dequeues `desktop_act_batch`, connects pipe, sends `hello`, and blocks in `hello` read_line.
        // 2. While `hello` is blocked, stdin delivers EOF -> `eof_reached = true` under `active_disconnect_slot`.
        // 3. Test then releases `hello` response -> worker MUST immediately abort before writing `desktop_act_batch`,
        //    leaving forwarded writes == 0, reconnects == 0, control connects == 0, and local op_store clean!
        let hello_entered = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let release_hello = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let business_connects = Arc::new(AtomicUsize::new(0));
        let forwarded_writes = Arc::new(AtomicUsize::new(0));
        let control_connects = Arc::new(AtomicUsize::new(0));

        struct HelloBarrierConn {
            hello_entered: Arc<(Mutex<bool>, std::sync::Condvar)>,
            release_hello: Arc<(Mutex<bool>, std::sync::Condvar)>,
            forwarded_writes: Arc<AtomicUsize>,
            disconnect: DisconnectSignal,
            hello_done: bool,
        }
        impl PipeConnection for HelloBarrierConn {
            fn write_line(&mut self, line: &str) -> Result<(), PipeError> {
                if !line.contains("\"method\":\"hello\"") {
                    self.forwarded_writes.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            }
            fn read_line(&mut self, _timeout: Duration) -> Result<String, PipeError> {
                if !self.hello_done {
                    self.hello_done = true;
                    {
                        let (lock, cv) = &*self.hello_entered;
                        *lock.lock().unwrap() = true;
                        cv.notify_all();
                    }
                    {
                        let (lock, cv) = &*self.release_hello;
                        let mut rel = lock.lock().unwrap();
                        while !*rel {
                            rel = cv.wait(rel).unwrap();
                        }
                    }
                    return Ok(r#"{"id":2,"result":{"version":1,"ocr_available":false,"capabilities":["desktop_status","desktop_observe","desktop_act_batch","desktop_control"]}}"#.into());
                }
                Err(PipeError::Disconnected("should not reach second read".into()))
            }
            fn disconnect_signal(&self) -> DisconnectSignal {
                self.disconnect.clone()
            }
            fn close(&mut self) {
                self.disconnect.trigger();
            }
        }

        struct HelloBarrierFactory {
            hello_entered: Arc<(Mutex<bool>, std::sync::Condvar)>,
            release_hello: Arc<(Mutex<bool>, std::sync::Condvar)>,
            business_connects: Arc<AtomicUsize>,
            forwarded_writes: Arc<AtomicUsize>,
            control_connects: Arc<AtomicUsize>,
        }
        impl PipeClientFactory for HelloBarrierFactory {
            fn connect_business(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
                self.business_connects.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(HelloBarrierConn {
                    hello_entered: Arc::clone(&self.hello_entered),
                    release_hello: Arc::clone(&self.release_hello),
                    forwarded_writes: Arc::clone(&self.forwarded_writes),
                    disconnect: DisconnectSignal::new(),
                    hello_done: false,
                }))
            }
            fn connect_control(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
                self.control_connects.fetch_add(1, Ordering::SeqCst);
                Err(PipeError::Offline("must not call control on EOF".into()))
            }
        }

        struct BarrierStdin {
            payload: Option<Vec<u8>>,
            hello_entered: Arc<(Mutex<bool>, std::sync::Condvar)>,
            release_hello: Arc<(Mutex<bool>, std::sync::Condvar)>,
        }
        impl std::io::Read for BarrierStdin {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if let Some(data) = self.payload.take() {
                    let n = data.len().min(buf.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    return Ok(n);
                }
                // Wait until worker is squarely inside `hello` handshake, then return EOF
                // and schedule `release_hello` right after `run_stdio` flips `eof_reached = true`.
                {
                    let (lock, cv) = &*self.hello_entered;
                    let mut entered = lock.lock().unwrap();
                    while !*entered {
                        entered = cv.wait(entered).unwrap();
                    }
                }
                let rel = Arc::clone(&self.release_hello);
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(25));
                    let (lock, cv) = &*rel;
                    *lock.lock().unwrap() = true;
                    cv.notify_all();
                });
                Ok(0)
            }
        }

        let factory = Arc::new(HelloBarrierFactory {
            hello_entered: Arc::clone(&hello_entered),
            release_hello: Arc::clone(&release_hello),
            business_connects: Arc::clone(&business_connects),
            forwarded_writes: Arc::clone(&forwarded_writes),
            control_connects: Arc::clone(&control_connects),
        });
        let paths = temp_paths("eof_hello_race");
        let caller = CallerCard::new("antigravity", "conv-hello-eof", None, true);
        let server = McpStdioServer::new(
            McpBridgeConfig {
                caller: caller.clone(),
                data_paths: paths.clone(),
                enforced_scope: None,
                connect_timeout: Duration::from_secs(2),
                rpc_timeout: Duration::from_secs(2),
            },
            factory,
        );

        let line = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"desktop_act_batch","arguments":{"operation_id":"op-hello-race","steps":[{"action":"type_text","target":{"ref":"@s8:e2"},"text":"春天来了"}]}}}"#,
            "\n"
        );
        let reader = std::io::BufReader::new(BarrierStdin {
            payload: Some(line.as_bytes().to_vec()),
            hello_entered,
            release_hello,
        });
        server.run_stdio(reader, std::io::sink()).unwrap();

        assert_eq!(
            forwarded_writes.load(Ordering::SeqCst),
            0,
            "EOF during hello MUST block business write with strictly 0 forwarded requests"
        );
        assert_eq!(
            business_connects.load(Ordering::SeqCst),
            1,
            "EOF must never trigger a reconnect"
        );
        assert_eq!(control_connects.load(Ordering::SeqCst), 0);

        // Local bridge op_store must NOT leave a phantom unresolved entry for an unsent operation!
        let reloaded = BridgeOpStore::load_for_caller(&paths.root, &caller);
        assert!(
            reloaded.unresolved().is_empty(),
            "unsent operation aborted before wire write must be cleared from bridge op_store"
        );

        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn stdin_eof_preserves_user_takeover_without_sending_stop_and_aborts_in_flight_observe() {
        // Verify that an in-flight `desktop_observe` is also aborted via DisconnectSignal on stdin EOF,
        // and that zero `desktop_control(stop)` messages are sent so daemon-side `UserTakeover` stays intact.
        let observe_started = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let observe_aborted = Arc::new(AtomicBool::new(false));
        let control_connects = Arc::new(AtomicUsize::new(0));

        struct ObserveConn {
            hello_done: bool,
            disconnect: DisconnectSignal,
            observe_started: Arc<(Mutex<bool>, std::sync::Condvar)>,
            observe_aborted: Arc<AtomicBool>,
        }
        impl PipeConnection for ObserveConn {
            fn write_line(&mut self, line: &str) -> Result<(), PipeError> {
                if line.contains("desktop_observe") {
                    let (lock, cv) = &*self.observe_started;
                    *lock.lock().unwrap() = true;
                    cv.notify_all();
                }
                Ok(())
            }
            fn read_line(&mut self, _timeout: Duration) -> Result<String, PipeError> {
                if !self.hello_done {
                    self.hello_done = true;
                    return Ok(r#"{"id":2,"result":{"version":1,"ocr_available":false,"capabilities":["desktop_status","desktop_observe","desktop_act_batch","desktop_control"]}}"#.into());
                }
                for _ in 0..400 {
                    if self.disconnect.is_triggered() {
                        self.observe_aborted.store(true, Ordering::SeqCst);
                        return Err(PipeError::Disconnected("observe aborted on stdin EOF".into()));
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(PipeError::Timeout("observe did not abort on EOF".into()))
            }
            fn disconnect_signal(&self) -> DisconnectSignal {
                self.disconnect.clone()
            }
            fn close(&mut self) {
                self.disconnect.trigger();
            }
        }

        struct ObserveFactory {
            observe_started: Arc<(Mutex<bool>, std::sync::Condvar)>,
            observe_aborted: Arc<AtomicBool>,
            control_connects: Arc<AtomicUsize>,
        }
        impl PipeClientFactory for ObserveFactory {
            fn connect_business(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
                Ok(Box::new(ObserveConn {
                    hello_done: false,
                    disconnect: DisconnectSignal::new(),
                    observe_started: Arc::clone(&self.observe_started),
                    observe_aborted: Arc::clone(&self.observe_aborted),
                }))
            }
            fn connect_control(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
                self.control_connects.fetch_add(1, Ordering::SeqCst);
                Err(PipeError::Offline("control must not be touched".into()))
            }
        }

        struct ObserveStdin {
            payload: Option<Vec<u8>>,
            observe_started: Arc<(Mutex<bool>, std::sync::Condvar)>,
        }
        impl std::io::Read for ObserveStdin {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if let Some(data) = self.payload.take() {
                    let n = data.len().min(buf.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    return Ok(n);
                }
                let (lock, cv) = &*self.observe_started;
                let mut started = lock.lock().unwrap();
                while !*started {
                    started = cv.wait(started).unwrap();
                }
                Ok(0)
            }
        }

        let factory = Arc::new(ObserveFactory {
            observe_started: Arc::clone(&observe_started),
            observe_aborted: Arc::clone(&observe_aborted),
            control_connects: Arc::clone(&control_connects),
        });
        let paths = temp_paths("eof_observe_abort");
        let server = McpStdioServer::new(
            McpBridgeConfig {
                caller: CallerCard::new("antigravity", "conv-obs-eof", None, true),
                data_paths: paths.clone(),
                enforced_scope: None,
                connect_timeout: Duration::from_secs(1),
                rpc_timeout: Duration::from_secs(2),
            },
            factory,
        );
        let line = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"view":"tree"}}}"#,
            "\n"
        );
        let reader = std::io::BufReader::new(ObserveStdin {
            payload: Some(line.as_bytes().to_vec()),
            observe_started,
        });
        server.run_stdio(reader, std::io::sink()).unwrap();

        assert!(
            observe_aborted.load(Ordering::SeqCst),
            "in-flight desktop_observe must be aborted via DisconnectSignal on stdin EOF"
        );
        assert_eq!(control_connects.load(Ordering::SeqCst), 0);

        let _ = std::fs::remove_dir_all(&paths.root);
    }
}
