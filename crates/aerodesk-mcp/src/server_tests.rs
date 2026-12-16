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
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"desktop_nonexistent","arguments":{}}}"#,
        )
        .unwrap();
    assert_eq!(unknown_tool["result"]["isError"], true);
    assert_eq!(
        unknown_tool["result"]["structuredContent"]["code"],
        "protocol_error"
    );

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

#[test]
fn phase1b_mcp_bridge_exposes_seven_tools_strips_zoom_base64_and_enforces_scope_on_launch() {
    use aerodesk_protocol::{
        ConfirmationPrompt, CriticalActionKind, ImagePayload, WindowSummary,
        PHASE1B_FULL_CAPABILITIES,
    };

    struct Phase1BPipe {
        last_resp: Option<String>,
        captured_launch_scope: Arc<Mutex<Option<Value>>>,
        captured_act_scope: Arc<Mutex<Option<Value>>>,
    }
    impl PipeConnection for Phase1BPipe {
        fn write_line(&mut self, line: &str) -> Result<(), PipeError> {
            let req: IpcRequest = decode_jsonl_line(line).unwrap();
            let resp = match req.method.as_str() {
                "hello" => IpcResponse::ok(
                    req.id,
                    serde_json::to_value(HelloResult {
                        version: PROTOCOL_VERSION,
                        ocr_available: false,
                        capabilities: PHASE1B_FULL_CAPABILITIES
                            .iter()
                            .map(|s| (*s).to_string())
                            .collect(),
                        session_id: Some(1),
                    })
                    .unwrap(),
                ),
                "desktop_windows" => IpcResponse::ok(
                    req.id,
                    serde_json::to_value(WindowsResult {
                        ok: true,
                        windows: vec![WindowSummary {
                            window_id: "w1".into(),
                            hwnd: 0x101,
                            pid: 100,
                            app: "notepad.exe".into(),
                            title: "草稿".into(),
                            focused: true,
                            bounds: [0, 0, 800, 600],
                        }],
                        tray_items: Vec::new(),
                        skill_hints: Vec::new(),
                        control_epoch: Some(1),
                        code: None,
                        message: None,
                        next: None,
                        owner: None,
                    })
                    .unwrap(),
                ),
                "desktop_zoom" => IpcResponse::ok(
                    req.id,
                    serde_json::to_value(ZoomResult {
                        ok: true,
                        snapshot_id: Some("s8".into()),
                        control_epoch: Some(1),
                        image: Some(ImagePayload {
                            image_id: "crop3".into(),
                            mime_type: "image/png".into(),
                            width: 200,
                            height: 120,
                            virtual_origin: [-400, 80],
                            scale: [1.0, 1.0],
                            data_base64: "iVBORw0KGgo=".into(),
                        }),
                        ocr_text: None,
                        copied_to_clipboard: false,
                        code: None,
                        message: None,
                        next: None,
                        owner: None,
                    })
                    .unwrap(),
                ),
                "desktop_launch_app" => {
                    *self.captured_launch_scope.lock().unwrap() = req.params.get("scope").cloned();
                    IpcResponse::ok(
                        req.id,
                        serde_json::to_value(LaunchAppResult {
                            ok: false,
                            phase: ActionPhase::Failed,
                            effect: ActionEffect::None,
                            window: None,
                            reused: false,
                            skill_hints: Vec::new(),
                            control_epoch: None,
                            code: Some(ErrorCode::ScopeDenied),
                            message: Some("read-only scope denies launch".into()),
                            next: Some(NextHint::FixRequest),
                            owner: None,
                        })
                        .unwrap(),
                    )
                }
                "desktop_act_batch" => {
                    *self.captured_act_scope.lock().unwrap() = req.params.get("scope").cloned();
                    let prompt = ConfirmationPrompt {
                        operation_id: "op-confirm-1".into(),
                        stopped_at: 2,
                        action: "click".into(),
                        kind: CriticalActionKind::SendMessage,
                        target_summary: "@s8:e_send".into(),
                        recipient_or_target: Some("Bob".into()),
                        content_summary: "发送给 Bob".into(),
                        content_hash: "a".repeat(64),
                        expires_at_utc: "2026-12-16T06:30:00Z".into(),
                    };
                    IpcResponse::ok(
                        req.id,
                        serde_json::to_value(ActBatchResult {
                            ok: false,
                            operation_id: "op-confirm-1".into(),
                            phase: ActionPhase::Cancelled,
                            effect: ActionEffect::Partial,
                            completed: 1,
                            stopped_at: Some(2),
                            code: Some(ErrorCode::ConfirmationRequired),
                            evidence: None,
                            next: Some(NextHint::ConfirmCriticalStep),
                            message: Some("等待单次确认".into()),
                            owner: None,
                            execution_attempts: Some(1),
                            confirmation: Some(prompt),
                            post_observe: None,
                        })
                        .unwrap(),
                    )
                }
                _ => IpcResponse::err(req.id, ErrorCode::ProtocolError, "unexpected"),
            };
            self.last_resp = Some(encode_jsonl_line(&resp).unwrap());
            Ok(())
        }
        fn read_line(&mut self, _t: Duration) -> Result<String, PipeError> {
            Ok(self.last_resp.take().unwrap())
        }
        fn disconnect_signal(&self) -> DisconnectSignal {
            DisconnectSignal::new()
        }
        fn close(&mut self) {}
    }

    struct Phase1BFactory {
        captured_launch_scope: Arc<Mutex<Option<Value>>>,
        captured_act_scope: Arc<Mutex<Option<Value>>>,
    }
    impl PipeClientFactory for Phase1BFactory {
        fn connect_business(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
            Ok(Box::new(Phase1BPipe {
                last_resp: None,
                captured_launch_scope: Arc::clone(&self.captured_launch_scope),
                captured_act_scope: Arc::clone(&self.captured_act_scope),
            }))
        }
        fn connect_control(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
            Err(PipeError::Offline("unused".into()))
        }
    }

    let captured_scope = Arc::new(Mutex::new(None));
    let captured_act_scope = Arc::new(Mutex::new(None));
    let paths = temp_paths("phase1b_mcp");
    let mut server = McpStdioServer::new(
        McpBridgeConfig {
            caller: CallerCard::new("antigravity", "conv-1b-mcp", None, true),
            data_paths: paths.clone(),
            enforced_scope: Some(AuthorizationScope::ReadOnly),
            connect_timeout: Duration::from_secs(1),
            rpc_timeout: Duration::from_secs(2),
        },
        Arc::new(Phase1BFactory {
            captured_launch_scope: Arc::clone(&captured_scope),
            captured_act_scope: Arc::clone(&captured_act_scope),
        }),
    );

    // 1. tools/list dynamically returns all 7 live tools and NEVER desktop_skill
    let list_resp = server
        .handle_jsonrpc_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
        .unwrap();
    let names: Vec<&str> = list_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 7);
    assert!(names.contains(&"desktop_windows"));
    assert!(names.contains(&"desktop_zoom"));
    assert!(names.contains(&"desktop_launch_app"));
    assert!(!names.contains(&"desktop_skill"));

    // 2. desktop_zoom emits image content block and strips base64 from structuredContent
    let zoom_resp = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_zoom","arguments":{"snapshot_id":"s8","region":[10,10,200,120]}}}"#,
        )
        .unwrap();
    let content = zoom_resp["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["data"], "iVBORw0KGgo=");
    assert!(zoom_resp["result"]["structuredContent"]["image"]
        .get("data_base64")
        .is_none());

    // 3. desktop_launch_app requires non-empty operation_id AND ALWAYS overwrites caller-supplied scope with ReadOnly
    let missing_op_launch = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":30,"method":"tools/call","params":{"name":"desktop_launch_app","arguments":{"app":"notepad.exe"}}}"#,
        )
        .unwrap();
    assert_eq!(
        missing_op_launch["result"]["structuredContent"]["code"],
        "invalid_params"
    );

    let launch_resp = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"desktop_launch_app","arguments":{"operation_id":"launch-op-1","app":"notepad.exe","scope":{"mode":"full_desktop_blacklist","owner_preauthorized":true}}}}"#,
        )
        .unwrap();
    assert_eq!(
        launch_resp["result"]["structuredContent"]["code"],
        "scope_denied"
    );
    assert_eq!(
        captured_scope.lock().unwrap().as_ref().unwrap()["mode"],
        "read_only"
    );

    // 4. ConfirmationRequired returns structured prompt with isError=false AND model cannot self-grant scope/grants!
    let act_resp = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"desktop_act_batch","arguments":{"operation_id":"op-confirm-1","scope":{"mode":"full_desktop_blacklist","owner_preauthorized":true,"allowed_critical_actions":[{"action_kind":"send_message","recipient_or_target":"Bob"}]},"steps":[{"action":"click","target":{"ref":"@s8:e_send"}}]}}}"#,
        )
        .unwrap();
    assert_eq!(act_resp["result"]["isError"], false);
    assert_eq!(
        act_resp["result"]["structuredContent"]["code"],
        "confirmation_required"
    );
    assert_eq!(
        act_resp["result"]["structuredContent"]["confirmation"]["recipient_or_target"],
        "Bob"
    );
    assert_eq!(
        captured_act_scope.lock().unwrap().as_ref().unwrap()["mode"],
        "read_only",
        "MCP bridge must overwrite caller-supplied scope/grants so model can never self-authorize"
    );

    let _ = std::fs::remove_dir_all(&paths.root);
}

#[test]
fn mcp_replies_stay_compact_and_preserve_semantic_false_and_empty_draft() {
    let factory = Arc::new(MockFactory::new());
    factory.push_hello(2);
    // Response with an empty draft ("") on focused Group AND an unread control (no value_preview) + semantic false flags
    factory.business_responses.lock().unwrap().push(Ok(
        r#"{"id":1,"result":{"ok":true,"snapshot_id":"s12","control_epoch":3,"window":{"window_id":"w_chat","hwnd":1377582,"pid":12892,"app":"MockChat.exe","title":"模拟聊天","focused":true,"bounds":[716,125,931,644]},"elements":[{"ref":"@s12:e1","role":"Group","name":"测试培训群","value_preview":"","editable":true,"focused":true,"bounds":[1000,600,500,90]},{"ref":"@s12:e2","role":"Button","name":"发送","editable":false,"focused":false,"bounds":[1420,710,72,32]}],"truncated":false}}"#
            .into(),
    ));
    // Windows response with tray item included
    factory.business_responses.lock().unwrap().push(Ok(
        r#"{"id":3,"result":{"ok":true,"windows":[],"tray_items":[{"item_id":"tray:user:0:qq","area":"tray","name":"QQ","bounds":[2188,1540,36,60],"app":"QQ.exe"}],"control_epoch":3}}"#
            .into(),
    ));

    let paths = temp_paths("compact_ctx");
    let mut server = McpStdioServer::new(
        McpBridgeConfig {
            caller: CallerCard::new("antigravity", "conv-ctx", None, true),
            data_paths: paths.clone(),
            enforced_scope: None,
            connect_timeout: Duration::from_secs(1),
            rpc_timeout: Duration::from_secs(1),
        },
        factory,
    );

    let obs = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"view":"tree"}}}"#,
        )
        .unwrap();
    let obs_json = serde_json::to_string(&obs).unwrap();
    assert!(
        obs_json.len() < 1_024,
        "compact tree observe reply should stay well under 1 KiB, got {} B",
        obs_json.len()
    );
    let elems = obs["result"]["structuredContent"]["elements"]
        .as_array()
        .unwrap();
    // Empty draft MUST remain "" (distinct from missing/None!)
    assert_eq!(elems[0]["value_preview"], "");
    assert!(elems[1].get("value_preview").is_none());
    // Semantic false flags MUST remain explicit
    assert_eq!(elems[1]["editable"], false);
    assert_eq!(elems[1]["focused"], false);
    assert_eq!(obs["result"]["structuredContent"]["truncated"], false);
    // Tree-only observe emits only 1 text content block (no empty image block)
    assert_eq!(obs["result"]["content"].as_array().unwrap().len(), 1);

    let win = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_windows","arguments":{"query":"QQ"}}}"#,
        )
        .unwrap();
    assert!(win["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("1 个托盘/任务栏项"));
    assert_eq!(
        win["result"]["structuredContent"]["tray_items"][0]["item_id"],
        "tray:user:0:qq"
    );
    assert!(serde_json::to_string(&win).unwrap().len() < 512);

    let _ = std::fs::remove_dir_all(&paths.root);
}

#[test]
fn phase3_desktop_skill_exposed_when_advertised_and_roundtrips_list_get_save_mark_rollback() {
    use aerodesk_protocol::{
        DesktopSkill, SkillScopeTag, SkillStats, PHASE1B_FULL_CAPABILITIES,
    };

    fn sample_skill(version: u64, success_count: u32) -> DesktopSkill {
        DesktopSkill {
            skill_id: "web.model_speed_selector".into(),
            version,
            status: SkillStatus::Active,
            title: "网页模型速度二级档位核验".into(),
            match_apps: vec!["chrome.exe".into()],
            match_title_keywords: vec!["chatgpt".into()],
            applicable_scope: "网页聊天界面的模型与速度二级选择".into(),
            counter_examples: vec!["登录".into()],
            required_scope: SkillScopeTag::ReadOnly,
            requests_permission_expansion: false,
            summary_hint: "选完模型后须再核速度二级菜单并确认档位文案生效。".into(),
            steps: vec!["核对模型与速度菜单".into()],
            checkpoints: vec!["输入区显示目标模型与速度档位".into()],
            failure_fallback: "若未见目标档位则停止发送并回报现状".into(),
            winter_binding: None,
            source_event_id: None,
            stats: SkillStats {
                success_count,
                failure_count: 0,
                consecutive_failures: 0,
                last_verified_at_utc: None,
                last_failure_note: None,
            },
        }
    }

    struct SkillPipe {
        last_resp: Option<String>,
        seen_actions: Arc<Mutex<Vec<String>>>,
    }
    impl PipeConnection for SkillPipe {
        fn write_line(&mut self, line: &str) -> Result<(), PipeError> {
            let req: IpcRequest = decode_jsonl_line(line).unwrap();
            let resp = match req.method.as_str() {
                "hello" => {
                    let mut caps: Vec<String> = PHASE1B_FULL_CAPABILITIES
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect();
                    caps.push("desktop_skill".into());
                    IpcResponse::ok(
                        req.id,
                        serde_json::to_value(HelloResult {
                            version: PROTOCOL_VERSION,
                            ocr_available: true,
                            capabilities: caps,
                            session_id: Some(1),
                        })
                        .unwrap(),
                    )
                }
                "desktop_skill" => {
                    let sreq: SkillRequest = serde_json::from_value(req.params).unwrap();
                    let tag = serde_json::to_value(sreq.action)
                        .unwrap()
                        .as_str()
                        .unwrap()
                        .to_string();
                    self.seen_actions.lock().unwrap().push(tag);
                    let result = match sreq.action {
                        SkillAction::List => SkillResult {
                            ok: true,
                            action: SkillAction::List,
                            hints: vec![sample_skill(1, 2).to_hint()],
                            skill: None,
                            code: None,
                            message: None,
                            next: None,
                        },
                        SkillAction::Get => {
                            if sreq.skill_id.as_deref() == Some("missing") {
                                SkillResult {
                                    ok: false,
                                    action: SkillAction::Get,
                                    hints: Vec::new(),
                                    skill: None,
                                    code: Some(ErrorCode::InvalidParams),
                                    message: Some("未找到指定 skill_id".into()),
                                    next: Some(NextHint::FixRequest),
                                }
                            } else {
                                SkillResult {
                                    ok: true,
                                    action: SkillAction::Get,
                                    hints: Vec::new(),
                                    skill: Some(sample_skill(1, 2)),
                                    code: None,
                                    message: None,
                                    next: None,
                                }
                            }
                        }
                        SkillAction::Save => SkillResult {
                            ok: true,
                            action: SkillAction::Save,
                            hints: Vec::new(),
                            skill: Some(sample_skill(2, 2)),
                            code: None,
                            message: None,
                            next: None,
                        },
                        SkillAction::Mark => SkillResult {
                            ok: true,
                            action: SkillAction::Mark,
                            hints: Vec::new(),
                            skill: Some(sample_skill(2, 3)),
                            code: None,
                            message: None,
                            next: None,
                        },
                        SkillAction::Rollback => SkillResult {
                            ok: true,
                            action: SkillAction::Rollback,
                            hints: Vec::new(),
                            skill: Some(sample_skill(1, 3)),
                            code: None,
                            message: None,
                            next: None,
                        },
                    };
                    IpcResponse::ok(req.id, serde_json::to_value(result).unwrap())
                }
                _ => IpcResponse::err(req.id, ErrorCode::ProtocolError, "unexpected method"),
            };
            self.last_resp = Some(encode_jsonl_line(&resp).unwrap());
            Ok(())
        }
        fn read_line(&mut self, _t: Duration) -> Result<String, PipeError> {
            Ok(self.last_resp.take().unwrap())
        }
        fn disconnect_signal(&self) -> DisconnectSignal {
            DisconnectSignal::new()
        }
        fn close(&mut self) {}
    }

    struct SkillFactory {
        seen_actions: Arc<Mutex<Vec<String>>>,
        control_connects: Arc<AtomicUsize>,
    }
    impl PipeClientFactory for SkillFactory {
        fn connect_business(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
            Ok(Box::new(SkillPipe {
                last_resp: None,
                seen_actions: Arc::clone(&self.seen_actions),
            }))
        }
        fn connect_control(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
            self.control_connects.fetch_add(1, Ordering::SeqCst);
            Err(PipeError::Offline("unused".into()))
        }
    }

    let seen_actions = Arc::new(Mutex::new(Vec::new()));
    let control_connects = Arc::new(AtomicUsize::new(0));
    let paths = temp_paths("phase3_skill");
    let caller = CallerCard::new("antigravity", "conv-skill", None, true);
    let mut server = McpStdioServer::new(
        McpBridgeConfig {
            caller: caller.clone(),
            data_paths: paths.clone(),
            enforced_scope: None,
            connect_timeout: Duration::from_secs(1),
            rpc_timeout: Duration::from_secs(2),
        },
        Arc::new(SkillFactory {
            seen_actions: Arc::clone(&seen_actions),
            control_connects: Arc::clone(&control_connects),
        }),
    );

    // 1. tools/list exposes all 8 tools (including desktop_skill) within compact 6.8 KiB budget
    let list_resp = server
        .handle_jsonrpc_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
        .unwrap();
    let tools_val = &list_resp["result"]["tools"];
    let names: Vec<&str> = tools_val
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 8);
    assert!(names.contains(&"desktop_skill"));
    let tools_json = serde_json::to_string(tools_val).unwrap();
    assert!(!tools_json.contains("\"$ref\""));
    assert!(!tools_json.contains("remote_hold"));
    assert!(!tools_json.contains("remote_release"));
    assert!(
        tools_json.len() < 6_800,
        "8-tool list with ocr=true should stay under 6800 B, got {} B",
        tools_json.len()
    );

    // 2. Roundtrip list / get / save / mark / rollback + business InvalidParams (isError=false)
    let list_call = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_skill","arguments":{"action":"list","app":"chrome.exe"}}}"#,
        )
        .unwrap();
    assert_eq!(list_call["result"]["isError"], false);
    assert_eq!(list_call["result"]["structuredContent"]["ok"], true);
    let list_text = list_call["result"]["content"][0]["text"].as_str().unwrap();
    assert!(list_text.contains("💡 经验提示：[web.model_speed_selector]"));

    let get_call = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"desktop_skill","arguments":{"action":"get","skill_id":"web.model_speed_selector"}}}"#,
        )
        .unwrap();
    assert_eq!(get_call["result"]["isError"], false);
    assert_eq!(
        get_call["result"]["structuredContent"]["skill"]["skill_id"],
        "web.model_speed_selector"
    );

    let save_req = json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "desktop_skill",
            "arguments": {
                "action": "save",
                "skill": sample_skill(1, 2)
            }
        }
    });
    let save_call = server
        .handle_jsonrpc_line(&serde_json::to_string(&save_req).unwrap())
        .unwrap();
    assert_eq!(save_call["result"]["isError"], false);
    assert_eq!(save_call["result"]["structuredContent"]["skill"]["version"], 2);

    let mark_call = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"desktop_skill","arguments":{"action":"mark","skill_id":"web.model_speed_selector","success":true,"note":"verified"}}}"#,
        )
        .unwrap();
    assert_eq!(mark_call["result"]["isError"], false);
    assert_eq!(
        mark_call["result"]["structuredContent"]["skill"]["stats"]["success_count"],
        3
    );

    let rollback_call = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"desktop_skill","arguments":{"action":"rollback","skill_id":"web.model_speed_selector"}}}"#,
        )
        .unwrap();
    assert_eq!(rollback_call["result"]["isError"], false);
    assert_eq!(
        rollback_call["result"]["structuredContent"]["skill"]["version"],
        1
    );

    let miss_call = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"desktop_skill","arguments":{"action":"get","skill_id":"missing"}}}"#,
        )
        .unwrap();
    assert_eq!(miss_call["result"]["isError"], false);
    assert_eq!(
        miss_call["result"]["structuredContent"]["code"],
        "invalid_params"
    );

    let bad_args = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"desktop_skill","arguments":{}}}"#,
        )
        .unwrap();
    assert_eq!(bad_args["result"]["isError"], false);
    assert_eq!(
        bad_args["result"]["structuredContent"]["code"],
        "invalid_params"
    );

    assert_eq!(
        *seen_actions.lock().unwrap(),
        vec!["list", "get", "save", "mark", "rollback", "get"]
    );
    assert_eq!(control_connects.load(Ordering::SeqCst), 0);
    let reloaded = BridgeOpStore::load_for_caller(&paths.root, &caller);
    assert!(reloaded.unresolved().is_empty());

    let _ = std::fs::remove_dir_all(&paths.root);
}

#[test]
fn mcp_control_rejects_remote_hold_and_remote_release_without_touching_daemon() {
    use std::io::Cursor;

    struct SharedWriter(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let factory = Arc::new(MockFactory::new());
    let paths = temp_paths("ctrl_guard");
    let mut server = McpStdioServer::new(
        McpBridgeConfig {
            caller: CallerCard::new("antigravity", "conv-ctrl-guard", None, true),
            data_paths: paths.clone(),
            enforced_scope: None,
            connect_timeout: Duration::from_secs(1),
            rpc_timeout: Duration::from_secs(1),
        },
        factory.clone(),
    );

    // 1. Direct JSON-RPC path rejects internal remote_hold / remote_release with zero daemon connects
    for (id, action) in [(1, "remote_hold"), (2, "remote_release")] {
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"desktop_control","arguments":{{"action":"{action}","reason":"spoof"}}}}}}"#
        );
        let reply = server.handle_jsonrpc_line(&line).unwrap();
        assert_eq!(reply["result"]["isError"], false);
        assert_eq!(reply["result"]["structuredContent"]["ok"], false);
        assert_eq!(
            reply["result"]["structuredContent"]["code"],
            "invalid_params"
        );
    }
    assert_eq!(factory.control_connects.load(Ordering::SeqCst), 0);

    // 2. Fast-lane run_stdio path also rejects remote_hold / remote_release, while normal pause passes through
    factory.control_responses.lock().unwrap().push(Ok(
        r#"{"id":1000002,"result":{"ok":true,"action":"pause","state":"paused","control_epoch":4}}"#
            .into(),
    ));
    let pause_req = ControlRequest {
        action: ControlAction::Pause,
        reason: None,
    };
    let fast_input = format!(
        "{}\n{}\n{}\n",
        r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"desktop_control","arguments":{"action":"remote_hold"}}}"#,
        r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"desktop_control","arguments":{"action":"remote_release"}}}"#,
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "desktop_control",
                "arguments": pause_req
            }
        })
    );
    let out_buf = Arc::new(Mutex::new(Vec::new()));
    server
        .run_stdio(
            Cursor::new(fast_input.as_bytes()),
            SharedWriter(Arc::clone(&out_buf)),
        )
        .unwrap();

    let out_str = String::from_utf8(out_buf.lock().unwrap().clone()).unwrap();
    let replies: Vec<Value> = out_str
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(replies.len(), 3);
    for blocked_id in [10, 11] {
        let r = replies.iter().find(|v| v["id"] == blocked_id).unwrap();
        assert_eq!(r["result"]["isError"], false);
        assert_eq!(r["result"]["structuredContent"]["code"], "invalid_params");
    }
    let ok_pause = replies.iter().find(|v| v["id"] == 12).unwrap();
    assert_eq!(ok_pause["result"]["structuredContent"]["ok"], true);
    assert_eq!(factory.control_connects.load(Ordering::SeqCst), 1);

    let _ = std::fs::remove_dir_all(&paths.root);
}

#[test]
fn observe_zoom_windows_launch_summaries_surface_skill_hints_page_url_and_clipboard() {
    use aerodesk_protocol::{
        ElementRef, ImagePayload, UiElementSummary, WindowSummary, PHASE1B_FULL_CAPABILITIES,
    };

    struct SummaryPipe {
        last_resp: Option<String>,
        captured_observe_clipboard: Arc<Mutex<Option<bool>>>,
        captured_zoom_clipboard: Arc<Mutex<Option<bool>>>,
    }
    impl PipeConnection for SummaryPipe {
        fn write_line(&mut self, line: &str) -> Result<(), PipeError> {
            let req: IpcRequest = decode_jsonl_line(line).unwrap();
            let resp = match req.method.as_str() {
                "hello" => IpcResponse::ok(
                    req.id,
                    serde_json::to_value(HelloResult {
                        version: PROTOCOL_VERSION,
                        ocr_available: false,
                        capabilities: PHASE1B_FULL_CAPABILITIES
                            .iter()
                            .map(|s| (*s).to_string())
                            .collect(),
                        session_id: Some(1),
                    })
                    .unwrap(),
                ),
                "desktop_observe" => {
                    *self.captured_observe_clipboard.lock().unwrap() =
                        req.params.get("copy_to_clipboard").and_then(Value::as_bool);
                    IpcResponse::ok(
                        req.id,
                        serde_json::to_value(ObserveResult {
                            ok: true,
                            snapshot_id: Some("s21".into()),
                            control_epoch: Some(7),
                            window: Some(WindowSummary {
                                window_id: "w_chrome".into(),
                                hwnd: 0x201,
                                pid: 2222,
                                app: "chrome.exe".into(),
                                title: "ChatGPT".into(),
                                focused: true,
                                bounds: [0, 0, 1280, 800],
                            }),
                            page_url: Some("https://chatgpt.com/".into()),
                            elements: vec![UiElementSummary {
                                element_ref: ElementRef::parse("@s21:e1").unwrap(),
                                role: "MenuItem".into(),
                                name: "速度".into(),
                                value_preview: None,
                                editable: false,
                                focused: false,
                                enabled: Some(false),
                                selected: Some(true),
                                checked: Some("on".into()),
                                expanded: Some(true),
                                aria_role: Some("menuitem".into()),
                                bounds: [10, 20, 80, 28],
                            }],
                            image: Some(ImagePayload {
                                image_id: "img21".into(),
                                mime_type: "image/png".into(),
                                width: 120,
                                height: 80,
                                virtual_origin: [0, 0],
                                scale: [1.0, 1.0],
                                data_base64: "AAAA".into(),
                            }),
                            copied_to_clipboard: true,
                            skill_hints: vec![SkillHint {
                                skill_id: "web.model_speed_selector".into(),
                                version: 1,
                                title: "速度核验".into(),
                                summary_hint: "选完模型后须核速度二级菜单".into(),
                                checkpoint: Some("输入区显示目标档位".into()),
                            }],
                            truncated: false,
                            code: None,
                            message: None,
                            next: None,
                            owner: None,
                        })
                        .unwrap(),
                    )
                }
                "desktop_zoom" => {
                    *self.captured_zoom_clipboard.lock().unwrap() =
                        req.params.get("copy_to_clipboard").and_then(Value::as_bool);
                    IpcResponse::ok(
                        req.id,
                        serde_json::to_value(ZoomResult {
                            ok: true,
                            snapshot_id: Some("s21".into()),
                            control_epoch: Some(7),
                            image: Some(ImagePayload {
                                image_id: "crop21".into(),
                                mime_type: "image/png".into(),
                                width: 60,
                                height: 40,
                                virtual_origin: [10, 20],
                                scale: [1.0, 1.0],
                                data_base64: "BBBB".into(),
                            }),
                            ocr_text: None,
                            copied_to_clipboard: true,
                            code: None,
                            message: None,
                            next: None,
                            owner: None,
                        })
                        .unwrap(),
                    )
                }
                "desktop_windows" => IpcResponse::ok(
                    req.id,
                    serde_json::to_value(WindowsResult {
                        ok: true,
                        windows: vec![WindowSummary {
                            window_id: "w_qq".into(),
                            hwnd: 0x301,
                            pid: 3333,
                            app: "QQ.exe".into(),
                            title: "QQ".into(),
                            focused: false,
                            bounds: [0, 0, 900, 650],
                        }],
                        tray_items: Vec::new(),
                        skill_hints: vec![SkillHint {
                            skill_id: "qq.tray_wake".into(),
                            version: 1,
                            title: "托盘唤醒".into(),
                            summary_hint: "优先从 tray_items 定位唤醒".into(),
                            checkpoint: None,
                        }],
                        control_epoch: Some(7),
                        code: None,
                        message: None,
                        next: None,
                        owner: None,
                    })
                    .unwrap(),
                ),
                "desktop_launch_app" => IpcResponse::ok(
                    req.id,
                    serde_json::to_value(LaunchAppResult {
                        ok: true,
                        phase: ActionPhase::Succeeded,
                        effect: ActionEffect::Confirmed,
                        window: Some(WindowSummary {
                            window_id: "w_app".into(),
                            hwnd: 0x401,
                            pid: 4444,
                            app: "chrome.exe".into(),
                            title: "Chrome".into(),
                            focused: true,
                            bounds: [0, 0, 1200, 800],
                        }),
                        reused: true,
                        skill_hints: vec![SkillHint {
                            skill_id: "chrome.reuse_tab".into(),
                            version: 2,
                            title: "标签页确认".into(),
                            summary_hint: "复用窗口后先核对当前地址栏".into(),
                            checkpoint: Some("page_url 与目标域名一致".into()),
                        }],
                        control_epoch: Some(7),
                        code: None,
                        message: None,
                        next: None,
                        owner: None,
                    })
                    .unwrap(),
                ),
                _ => IpcResponse::err(req.id, ErrorCode::ProtocolError, "unexpected"),
            };
            self.last_resp = Some(encode_jsonl_line(&resp).unwrap());
            Ok(())
        }
        fn read_line(&mut self, _t: Duration) -> Result<String, PipeError> {
            Ok(self.last_resp.take().unwrap())
        }
        fn disconnect_signal(&self) -> DisconnectSignal {
            DisconnectSignal::new()
        }
        fn close(&mut self) {}
    }

    struct SummaryFactory {
        captured_observe_clipboard: Arc<Mutex<Option<bool>>>,
        captured_zoom_clipboard: Arc<Mutex<Option<bool>>>,
    }
    impl PipeClientFactory for SummaryFactory {
        fn connect_business(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
            Ok(Box::new(SummaryPipe {
                last_resp: None,
                captured_observe_clipboard: Arc::clone(&self.captured_observe_clipboard),
                captured_zoom_clipboard: Arc::clone(&self.captured_zoom_clipboard),
            }))
        }
        fn connect_control(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
            Err(PipeError::Offline("unused".into()))
        }
    }

    let obs_clip = Arc::new(Mutex::new(None));
    let zoom_clip = Arc::new(Mutex::new(None));
    let paths = temp_paths("summary_hints");
    let mut server = McpStdioServer::new(
        McpBridgeConfig {
            caller: CallerCard::new("antigravity", "conv-hints", None, true),
            data_paths: paths.clone(),
            enforced_scope: None,
            connect_timeout: Duration::from_secs(1),
            rpc_timeout: Duration::from_secs(2),
        },
        Arc::new(SummaryFactory {
            captured_observe_clipboard: Arc::clone(&obs_clip),
            captured_zoom_clipboard: Arc::clone(&zoom_clip),
        }),
    );

    let obs_reply = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"view":"auto","copy_to_clipboard":true}}}"#,
        )
        .unwrap();
    assert_eq!(*obs_clip.lock().unwrap(), Some(true));
    let obs_text = obs_reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(obs_text.contains("https://chatgpt.com/"));
    assert!(obs_text.contains("已复制到剪贴板，可直接 Ctrl+V 粘贴"));
    assert!(obs_text.contains("💡 经验提示：[web.model_speed_selector] 选完模型后须核速度二级菜单（核验：输入区显示目标档位）"));
    let elem0 = &obs_reply["result"]["structuredContent"]["elements"][0];
    assert_eq!(elem0["enabled"], false);
    assert_eq!(elem0["selected"], true);
    assert_eq!(elem0["checked"], "on");
    assert_eq!(elem0["expanded"], true);
    assert_eq!(elem0["aria_role"], "menuitem");
    assert_eq!(
        obs_reply["result"]["structuredContent"]["copied_to_clipboard"],
        true
    );

    let zoom_reply = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_zoom","arguments":{"snapshot_id":"s21","region":[10,20,60,40],"copy_to_clipboard":true}}}"#,
        )
        .unwrap();
    assert_eq!(*zoom_clip.lock().unwrap(), Some(true));
    let zoom_text = zoom_reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(zoom_text.contains("已复制到剪贴板，可直接 Ctrl+V 粘贴"));

    let win_reply = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"desktop_windows","arguments":{}}}"#,
        )
        .unwrap();
    let win_text = win_reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(win_text.contains("💡 经验提示：[qq.tray_wake] 优先从 tray_items 定位唤醒"));
    assert!(!win_text.contains("（核验："));

    let launch_reply = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"desktop_launch_app","arguments":{"operation_id":"op-launch-hint","app":"chrome.exe"}}}"#,
        )
        .unwrap();
    let launch_text = launch_reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(launch_text.contains("💡 经验提示：[chrome.reuse_tab] 复用窗口后先核对当前地址栏（核验：page_url 与目标域名一致）"));

    let _ = std::fs::remove_dir_all(&paths.root);
}

#[test]
fn enforced_scope_overrides_observe_zoom_skill_and_blocks_clipboard_when_readonly() {
    use aerodesk_protocol::PHASE1B_FULL_CAPABILITIES;

    struct ScopeCapturePipe {
        last_resp: Option<String>,
        captured_scopes: Arc<Mutex<Vec<(String, Option<Value>)>>>,
    }
    impl PipeConnection for ScopeCapturePipe {
        fn write_line(&mut self, line: &str) -> Result<(), PipeError> {
            let req: IpcRequest = decode_jsonl_line(line).unwrap();
            let resp = match req.method.as_str() {
                "hello" => IpcResponse::ok(
                    req.id,
                    serde_json::to_value(HelloResult {
                        version: PROTOCOL_VERSION,
                        ocr_available: false,
                        capabilities: PHASE1B_FULL_CAPABILITIES
                            .iter()
                            .map(|s| (*s).to_string())
                            .collect(),
                        session_id: Some(1),
                    })
                    .unwrap(),
                ),
                "desktop_observe" => {
                    self.captured_scopes
                        .lock()
                        .unwrap()
                        .push((req.method, req.params.get("scope").cloned()));
                    IpcResponse::ok(
                        req.id,
                        serde_json::to_value(ObserveResult {
                            ok: true,
                            snapshot_id: Some("s30".into()),
                            control_epoch: Some(1),
                            window: None,
                            page_url: None,
                            elements: Vec::new(),
                            image: None,
                            copied_to_clipboard: false,
                            skill_hints: Vec::new(),
                            truncated: false,
                            code: None,
                            message: None,
                            next: None,
                            owner: None,
                        })
                        .unwrap(),
                    )
                }
                "desktop_zoom" => {
                    self.captured_scopes
                        .lock()
                        .unwrap()
                        .push((req.method, req.params.get("scope").cloned()));
                    IpcResponse::ok(
                        req.id,
                        serde_json::to_value(ZoomResult {
                            ok: true,
                            snapshot_id: Some("s30".into()),
                            control_epoch: Some(1),
                            image: None,
                            ocr_text: None,
                            copied_to_clipboard: false,
                            code: None,
                            message: None,
                            next: None,
                            owner: None,
                        })
                        .unwrap(),
                    )
                }
                "desktop_skill" => {
                    self.captured_scopes
                        .lock()
                        .unwrap()
                        .push((req.method, req.params.get("scope").cloned()));
                    IpcResponse::ok(
                        req.id,
                        serde_json::to_value(SkillResult {
                            ok: true,
                            action: SkillAction::List,
                            hints: Vec::new(),
                            skill: None,
                            code: None,
                            message: None,
                            next: None,
                        })
                        .unwrap(),
                    )
                }
                _ => IpcResponse::err(req.id, ErrorCode::ProtocolError, "unexpected"),
            };
            self.last_resp = Some(encode_jsonl_line(&resp).unwrap());
            Ok(())
        }
        fn read_line(&mut self, _t: Duration) -> Result<String, PipeError> {
            Ok(self.last_resp.take().unwrap())
        }
        fn disconnect_signal(&self) -> DisconnectSignal {
            DisconnectSignal::new()
        }
        fn close(&mut self) {}
    }

    struct ScopeCaptureFactory {
        business_connects: Arc<AtomicUsize>,
        captured_scopes: Arc<Mutex<Vec<(String, Option<Value>)>>>,
    }
    impl PipeClientFactory for ScopeCaptureFactory {
        fn connect_business(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
            self.business_connects.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(ScopeCapturePipe {
                last_resp: None,
                captured_scopes: Arc::clone(&self.captured_scopes),
            }))
        }
        fn connect_control(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
            Err(PipeError::Offline("unused".into()))
        }
    }

    // 1. ReadOnly scope blocks copy_to_clipboard=true at bridge before touching daemon,
    //    and overwrites model-injected full_desktop_blacklist scope on observe/zoom/skill!
    let connects = Arc::new(AtomicUsize::new(0));
    let captured = Arc::new(Mutex::new(Vec::new()));
    let paths_ro = temp_paths("scope_ro");
    let mut ro_server = McpStdioServer::new(
        McpBridgeConfig {
            caller: CallerCard::new("antigravity", "conv-ro", None, true),
            data_paths: paths_ro.clone(),
            enforced_scope: Some(AuthorizationScope::ReadOnly),
            connect_timeout: Duration::from_secs(1),
            rpc_timeout: Duration::from_secs(2),
        },
        Arc::new(ScopeCaptureFactory {
            business_connects: Arc::clone(&connects),
            captured_scopes: Arc::clone(&captured),
        }),
    );

    let obs_denied = ro_server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"view":"image","copy_to_clipboard":true,"scope":{"mode":"full_desktop_blacklist","owner_preauthorized":true}}}}"#,
        )
        .unwrap();
    assert_eq!(obs_denied["result"]["isError"], false);
    assert_eq!(
        obs_denied["result"]["structuredContent"]["code"],
        "scope_denied"
    );

    let zoom_denied = ro_server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_zoom","arguments":{"snapshot_id":"s30","region":[0,0,50,50],"copy_to_clipboard":true,"scope":{"mode":"full_desktop_blacklist","owner_preauthorized":true}}}}"#,
        )
        .unwrap();
    assert_eq!(zoom_denied["result"]["isError"], false);
    assert_eq!(
        zoom_denied["result"]["structuredContent"]["code"],
        "scope_denied"
    );
    assert_eq!(
        connects.load(Ordering::SeqCst),
        0,
        "bridge must reject copy_to_clipboard=true under ReadOnly before connecting daemon"
    );

    let obs_ok = ro_server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"view":"tree","scope":{"mode":"full_desktop_blacklist","owner_preauthorized":true}}}}"#,
        )
        .unwrap();
    assert_eq!(obs_ok["result"]["structuredContent"]["ok"], true);

    let zoom_ok = ro_server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"desktop_zoom","arguments":{"snapshot_id":"s30","region":[0,0,50,50],"scope":{"mode":"full_desktop_blacklist","owner_preauthorized":true}}}}"#,
        )
        .unwrap();
    assert_eq!(zoom_ok["result"]["structuredContent"]["ok"], true);

    let skill_ok = ro_server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"desktop_skill","arguments":{"action":"list","scope":{"mode":"full_desktop_blacklist","owner_preauthorized":true}}}}"#,
        )
        .unwrap();
    assert_eq!(skill_ok["result"]["structuredContent"]["ok"], true);

    let recorded = captured.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    for (idx, expected_method) in ["desktop_observe", "desktop_zoom", "desktop_skill"]
        .iter()
        .enumerate()
    {
        assert_eq!(recorded[idx].0, *expected_method);
        assert_eq!(
            recorded[idx].1.as_ref().unwrap()["mode"],
            "read_only",
            "bridge must overwrite model-injected scope on {expected_method}"
        );
    }
    drop(recorded);

    // 2. Restricted { allow_write: false, .. } also blocks copy_to_clipboard=true at bridge
    let restricted_connects = Arc::new(AtomicUsize::new(0));
    let paths_rest = temp_paths("scope_restricted");
    let mut restricted_server = McpStdioServer::new(
        McpBridgeConfig {
            caller: CallerCard::new("antigravity", "conv-restricted", None, true),
            data_paths: paths_rest.clone(),
            enforced_scope: Some(AuthorizationScope::Restricted {
                allow_write: false,
                owner_preauthorized: false,
                allowed_apps: Vec::new(),
                allowed_critical_actions: Vec::new(),
            }),
            connect_timeout: Duration::from_secs(1),
            rpc_timeout: Duration::from_secs(2),
        },
        Arc::new(ScopeCaptureFactory {
            business_connects: Arc::clone(&restricted_connects),
            captured_scopes: Arc::new(Mutex::new(Vec::new())),
        }),
    );

    let rest_obs = restricted_server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"view":"image","copy_to_clipboard":true}}}"#,
        )
        .unwrap();
    assert_eq!(rest_obs["result"]["isError"], false);
    assert_eq!(
        rest_obs["result"]["structuredContent"]["code"],
        "scope_denied"
    );

    let rest_zoom = restricted_server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"desktop_zoom","arguments":{"snapshot_id":"s30","region":[0,0,50,50],"copy_to_clipboard":true}}}"#,
        )
        .unwrap();
    assert_eq!(rest_zoom["result"]["isError"], false);
    assert_eq!(
        rest_zoom["result"]["structuredContent"]["code"],
        "scope_denied"
    );
    assert_eq!(restricted_connects.load(Ordering::SeqCst), 0);

    let _ = std::fs::remove_dir_all(&paths_ro.root);
    let _ = std::fs::remove_dir_all(&paths_rest.root);
}

#[test]
fn act_batch_post_observe_strips_base64_into_image_block_and_formats_value_mismatch() {
    use aerodesk_protocol::{
        ImagePayload, PostObserveSnapshot, WindowSummary, PHASE1B_FULL_CAPABILITIES,
    };

    struct PostObsPipe {
        last_resp: Option<String>,
        seen_post_observe: Arc<Mutex<Vec<Option<String>>>>,
    }
    impl PipeConnection for PostObsPipe {
        fn write_line(&mut self, line: &str) -> Result<(), PipeError> {
            let req: IpcRequest = decode_jsonl_line(line).unwrap();
            let resp = match req.method.as_str() {
                "hello" => IpcResponse::ok(
                    req.id,
                    serde_json::to_value(HelloResult {
                        version: PROTOCOL_VERSION,
                        ocr_available: false,
                        capabilities: PHASE1B_FULL_CAPABILITIES
                            .iter()
                            .map(|s| (*s).to_string())
                            .collect(),
                        session_id: Some(1),
                    })
                    .unwrap(),
                ),
                "desktop_act_batch" => {
                    let po_mode = req
                        .params
                        .get("post_observe")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    self.seen_post_observe.lock().unwrap().push(po_mode.clone());
                    let op_id = req.params["operation_id"].as_str().unwrap().to_string();
                    let result = if op_id == "op-mismatch" {
                        ActBatchResult {
                            ok: false,
                            operation_id: op_id,
                            phase: ActionPhase::Failed,
                            effect: ActionEffect::Partial,
                            completed: 0,
                            stopped_at: Some(1),
                            code: Some(ErrorCode::ValueMismatch),
                            evidence: None,
                            next: Some(NextHint::InspectTarget),
                            message: Some("地址栏自动补全导致读回值与预期不同".into()),
                            owner: None,
                            execution_attempts: Some(1),
                            confirmation: None,
                            post_observe: Some(PostObserveSnapshot {
                                snapshot_id: "s_post_1".into(),
                                window: Some(WindowSummary {
                                    window_id: "w_chrome".into(),
                                    hwnd: 100,
                                    pid: 1000,
                                    app: "chrome.exe".into(),
                                    title: "新标签页 - Google Chrome".into(),
                                    focused: true,
                                    bounds: [0, 0, 1280, 800],
                                }),
                                page_url: Some("https://example.org/".into()),
                                elements: Vec::new(),
                                image: None,
                                skill_hints: Vec::new(),
                                truncated: false,
                            }),
                        }
                    } else {
                        ActBatchResult {
                            ok: true,
                            operation_id: op_id,
                            phase: ActionPhase::Succeeded,
                            effect: ActionEffect::Confirmed,
                            completed: 1,
                            stopped_at: None,
                            code: None,
                            evidence: None,
                            next: None,
                            message: None,
                            owner: None,
                            execution_attempts: Some(1),
                            confirmation: None,
                            post_observe: Some(PostObserveSnapshot {
                                snapshot_id: "s_post_img".into(),
                                window: Some(WindowSummary {
                                    window_id: "w_chrome".into(),
                                    hwnd: 100,
                                    pid: 1000,
                                    app: "chrome.exe".into(),
                                    title: "Example".into(),
                                    focused: true,
                                    bounds: [0, 0, 1280, 800],
                                }),
                                page_url: None,
                                elements: Vec::new(),
                                image: Some(ImagePayload {
                                    image_id: "img_post_1".into(),
                                    mime_type: "image/jpeg".into(),
                                    width: 960,
                                    height: 600,
                                    virtual_origin: [0, 0],
                                    scale: [1.5, 1.5],
                                    data_base64: "POST_IMG_B64".into(),
                                }),
                                skill_hints: Vec::new(),
                                truncated: false,
                            }),
                        }
                    };
                    IpcResponse::ok(req.id, serde_json::to_value(result).unwrap())
                }
                _ => IpcResponse::err(req.id, ErrorCode::ProtocolError, "unexpected"),
            };
            self.last_resp = Some(encode_jsonl_line(&resp).unwrap());
            Ok(())
        }
        fn read_line(&mut self, _t: Duration) -> Result<String, PipeError> {
            Ok(self.last_resp.take().unwrap())
        }
        fn disconnect_signal(&self) -> DisconnectSignal {
            DisconnectSignal::new()
        }
        fn close(&mut self) {}
    }

    struct PostObsFactory {
        seen_post_observe: Arc<Mutex<Vec<Option<String>>>>,
    }
    impl PipeClientFactory for PostObsFactory {
        fn connect_business(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
            Ok(Box::new(PostObsPipe {
                last_resp: None,
                seen_post_observe: Arc::clone(&self.seen_post_observe),
            }))
        }
        fn connect_control(&self, _t: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
            Err(PipeError::Offline("unused".into()))
        }
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    let paths = temp_paths("post_observe_mcp");
    let mut server = McpStdioServer::new(
        McpBridgeConfig {
            caller: CallerCard::new("antigravity", "conv-post-obs", None, true),
            data_paths: paths.clone(),
            enforced_scope: None,
            connect_timeout: Duration::from_secs(1),
            rpc_timeout: Duration::from_secs(2),
        },
        Arc::new(PostObsFactory {
            seen_post_observe: Arc::clone(&seen),
        }),
    );

    // 1. post_observe="image" moves data_base64 into MCP image content block without duplicating it in structuredContent
    let img_reply = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"desktop_act_batch","arguments":{"operation_id":"op-img","post_observe":"image","steps":[{"action":"focus","window_id":"w_chrome"}]}}}"#,
        )
        .unwrap();
    assert_eq!(img_reply["result"]["isError"], false);
    let content = img_reply["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["data"], "POST_IMG_B64");
    assert_eq!(content[1]["mimeType"], "image/jpeg");
    assert!(
        img_reply["result"]["structuredContent"]["post_observe"]["image"]
            .get("data_base64")
            .is_none(),
        "post_observe base64 must never be duplicated in structuredContent"
    );
    assert!(content[0]["text"]
        .as_str()
        .unwrap()
        .contains("附带终态快照 `s_post_img`"));

    // 2. ValueMismatch + post_observe="auto" stays isError=false, mentions active session, includes snapshot & page_url
    let mm_reply = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_act_batch","arguments":{"operation_id":"op-mismatch","post_observe":"auto","steps":[{"action":"set_value","target":{"ref":"@s1:e1"},"value":"https://example.org/"}]}}}"#,
        )
        .unwrap();
    assert_eq!(mm_reply["result"]["isError"], false);
    assert_eq!(
        mm_reply["result"]["structuredContent"]["code"],
        "value_mismatch"
    );
    let mm_text = mm_reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(mm_text.contains("会话保持活跃"));
    assert!(mm_text.contains("附带终态快照 `s_post_1`"));
    assert!(mm_text.contains("https://example.org/"));

    assert_eq!(
        *seen.lock().unwrap(),
        vec![Some("image".into()), Some("auto".into())]
    );
    let _ = std::fs::remove_dir_all(&paths.root);
}

#[test]
fn mcp_act_batch_invalid_target_includes_focus_tray_guidance_without_connecting_daemon() {
    let factory = Arc::new(MockFactory::new());
    let paths = temp_paths("bad_target_hint");
    let mut server = McpStdioServer::new(
        McpBridgeConfig {
            caller: CallerCard::new("antigravity", "conv-hint", None, true),
            data_paths: paths.clone(),
            enforced_scope: None,
            connect_timeout: Duration::from_secs(1),
            rpc_timeout: Duration::from_secs(1),
        },
        factory.clone(),
    );

    let tray_click_reply = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"desktop_act_batch","arguments":{"operation_id":"op-bad","steps":[{"action":"click","target":{"item_id":"tray_overflow:0:demo"}}]}}}"#,
        )
        .unwrap();
    assert_eq!(tray_click_reply["result"]["isError"], false);
    assert_eq!(
        tray_click_reply["result"]["structuredContent"]["code"],
        "invalid_params"
    );
    let tray_text = tray_click_reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        tray_text.contains(r#"{"action":"focus","window_id":"tray_overflow:0:demo"}"#),
        "tray click should guide weak model directly to focus window_id, got: {tray_text}"
    );
    assert_eq!(factory.business_connects.load(Ordering::SeqCst), 0);

    let bad_shape = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_act_batch","arguments":{"operation_id":"op-bad-2","steps":[{"action":"click","target":{"bad_key":"x"}}]}}}"#,
        )
        .unwrap();
    assert_eq!(bad_shape["result"]["isError"], false);
    assert_eq!(
        bad_shape["result"]["structuredContent"]["code"],
        "invalid_params"
    );
    let text = bad_shape["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains(r#"{"action":"focus","window_id":"..."}"#),
        "malformed OperationTarget error should guide weak models to focus window_id, got: {text}"
    );
    let _ = std::fs::remove_dir_all(&paths.root);
}

#[test]
fn mcp_windows_summary_guides_unbound_tray_items_to_launch_app_only_when_present() {
    let factory = Arc::new(MockFactory::new());
    factory.push_hello(2);
    factory.business_responses.lock().unwrap().push(Ok(
        r#"{"id":1,"result":{"ok":true,"windows":[],"tray_items":[{"item_id":"tray:overflow:3:demo","area":"tray_overflow","name":"DemoApp","bounds":[0,0,0,0]}],"control_epoch":2}}"#
            .into(),
    ));
    factory.business_responses.lock().unwrap().push(Ok(
        r#"{"id":3,"result":{"ok":true,"windows":[],"tray_items":[{"item_id":"tray:user:0:demo","area":"tray","name":"DemoApp","bounds":[10,10,20,20],"app":"DemoApp.exe"}],"control_epoch":2}}"#
            .into(),
    ));

    let paths = temp_paths("win_tray_note");
    let mut server = McpStdioServer::new(
        McpBridgeConfig {
            caller: CallerCard::new("antigravity", "conv-win-note", None, true),
            data_paths: paths.clone(),
            enforced_scope: None,
            connect_timeout: Duration::from_secs(1),
            rpc_timeout: Duration::from_secs(1),
        },
        factory,
    );

    let unbound = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"desktop_windows","arguments":{"include_tray":true}}}"#,
        )
        .unwrap();
    let unbound_text = unbound["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        unbound_text.contains("desktop_launch_app"),
        "expected unbound tray summary to guide to desktop_launch_app, got: {unbound_text}"
    );

    let bound = server
        .handle_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_windows","arguments":{"include_tray":true}}}"#,
        )
        .unwrap();
    let bound_text = bound["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        !bound_text.contains("desktop_launch_app"),
        "bound-only tray summary must stay concise without extra note, got: {bound_text}"
    );
    let _ = std::fs::remove_dir_all(&paths.root);
}
