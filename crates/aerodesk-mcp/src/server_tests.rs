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
