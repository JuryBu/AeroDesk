use super::*;
use aerodesk_protocol::{
    decode_jsonl_line, encode_jsonl_line, HelloParams, IpcChannelKind, IpcRequest, IpcResponse,
    PROTOCOL_VERSION,
};
use aerodesk_win32::{PipeListener, WinPipeClient};
use serde_json::json;
use std::io::{self, BufReader, Cursor, Read, Write};
use std::sync::mpsc;

#[path = "pipe_tests/phase1b.rs"]
mod phase1b;

const WAIT: Duration = Duration::from_secs(5);

struct Lines {
    lines: mpsc::Receiver<Vec<u8>>,
    current: Cursor<Vec<u8>>,
}

impl Read for Lines {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.current.position() == self.current.get_ref().len() as u64 {
            self.current = match self.lines.recv_timeout(WAIT) {
                Ok(line) => Cursor::new(line),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(0),
                Err(_) => return Err(io::ErrorKind::TimedOut.into()),
            }
        }
        self.current.read(buffer)
    }
}

struct Replies(mpsc::Sender<Value>, Vec<u8>);
impl Write for Replies {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.1.extend_from_slice(data);
        while let Some(pos) = self.1.iter().position(|byte| *byte == b'\n') {
            let line = self.1.drain(..=pos).collect::<Vec<_>>();
            self.0
                .send(serde_json::from_slice(&line)?)
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

enum Cut {
    AfterRead,
    Halfway(mpsc::Receiver<()>),
}

struct Fault {
    client: Arc<WinPipeClient>,
    cut: Mutex<Option<Cut>>,
    forwarded: Arc<AtomicUsize>,
}

struct Droppable {
    conn: Box<dyn PipeConnection>,
    cut: Option<Cut>,
    writing: bool,
    forwarded: Arc<AtomicUsize>,
}

impl PipeClientFactory for Fault {
    fn connect_business(&self, timeout: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
        Ok(Box::new(Droppable {
            conn: self.client.connect_business(timeout)?,
            cut: self.cut.lock().unwrap().take(),
            writing: false,
            forwarded: self.forwarded.clone(),
        }))
    }

    fn connect_control(&self, timeout: Duration) -> Result<Box<dyn PipeConnection>, PipeError> {
        self.client.connect_control(timeout)
    }
}

impl PipeConnection for Droppable {
    fn write_line(&mut self, line: &str) -> Result<(), PipeError> {
        self.writing = matches!(
            serde_json::from_str::<Value>(line).unwrap()["method"].as_str(),
            Some("desktop_act_batch" | "desktop_launch_app")
        );
        if self.writing {
            self.forwarded.fetch_add(1, Ordering::SeqCst);
        }
        self.conn.write_line(line)
    }

    fn read_line(&mut self, timeout: Duration) -> Result<String, PipeError> {
        if self.writing {
            if let Some(cut) = self.cut.take() {
                match cut {
                    Cut::AfterRead => {
                        let line = self.conn.read_line(timeout)?;
                        let reply = serde_json::from_str::<Value>(&line).unwrap();
                        assert_eq!(reply["result"]["ok"], true);
                        assert_eq!(reply["result"]["phase"], "succeeded");
                        assert_eq!(reply["result"]["effect"], "confirmed");
                    }
                    Cut::Halfway(midpoint) => midpoint.recv_timeout(WAIT).unwrap(),
                }
                self.conn.close();
                return Err(PipeError::Disconnected("测试断点".into()));
            }
        }
        self.conn.read_line(timeout)
    }

    fn disconnect_signal(&self) -> DisconnectSignal {
        self.conn.disconnect_signal()
    }
    fn close(&mut self) {
        self.conn.close();
    }
}

struct Bridge {
    lines: mpsc::Sender<Vec<u8>>,
    replies: mpsc::Receiver<Value>,
    thread: thread::JoinHandle<Result<(), String>>,
}

impl Bridge {
    fn start(factory: Arc<dyn PipeClientFactory>, paths: &DataPaths, caller: &str) -> Self {
        let config = McpBridgeConfig {
            caller: CallerCard::new("codex", caller, None, true),
            data_paths: paths.clone(),
            enforced_scope: None,
            connect_timeout: WAIT,
            rpc_timeout: WAIT,
        };
        let bridge = McpStdioServer::new(config, factory);
        let (lines, reader) = mpsc::channel();
        let (writer, replies) = mpsc::channel();
        let thread = thread::spawn(move || {
            bridge.run_stdio(
                BufReader::new(Lines {
                    lines: reader,
                    current: Cursor::new(Vec::new()),
                }),
                Replies(writer, Vec::new()),
            )
        });
        let mut result = Self {
            lines,
            replies,
            thread,
        };
        let ready = result.exchange(1, "initialize", json!({}));
        assert_eq!(ready["serverInfo"]["name"], "aero-desk");
        result
    }

    fn exchange(&mut self, number: u64, method: &str, params: Value) -> Value {
        let request = json!({"jsonrpc":"2.0", "method":method, "params":params, "id":number});
        self.lines
            .send(format!("{request}\n").into_bytes())
            .unwrap();
        let response = self.replies.recv_timeout(WAIT).unwrap();
        assert_eq!(response["id"], number);
        response["result"].clone()
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.call_reply(name, arguments)["structuredContent"].clone()
    }

    fn call_reply(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self.exchange(2, "tools/call", json!({"name":name, "arguments":arguments}));
        assert_eq!(reply["isError"], false, "{name}: {reply}");
        reply
    }

    fn end(self) {
        drop(self.lines);
        self.thread.join().unwrap().unwrap();
    }
}

fn run_disconnect(midway: bool) {
    let root = std::env::temp_dir().join(format!("aerodesk-pipe-{}", uuid::Uuid::new_v4()));
    let paths = DataPaths::from_root(&root);
    let backend = Arc::new(SimNotepadBackend::new());
    let dispatcher = Arc::new(DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&paths.ledger_file),
        backend.clone(),
    ));
    let (listener, client) = PipeListener::isolated().unwrap();
    let client = Arc::new(client);
    let daemon = thread::spawn(move || {
        crate::windows_daemon::serve(listener, dispatcher, Arc::new(AtomicBool::new(false)))
    });
    let cut = if midway {
        let (sender, receiver) = mpsc::channel();
        *backend.midpoint.lock().unwrap() = Some(sender);
        Cut::Halfway(receiver)
    } else {
        Cut::AfterRead
    };
    let mut bridge = Bridge::start(
        Arc::new(Fault {
            client: client.clone(),
            cut: Mutex::new(Some(cut)),
            forwarded: Arc::default(),
        }),
        &paths,
        "first",
    );
    let observation = bridge.call("desktop_observe", json!({"view":"tree"}));
    let reference = observation["elements"][0]["ref"].as_str().unwrap();
    let mut stranger = Bridge::start(client.clone(), &paths, "second");
    let denied = stranger.call("desktop_observe", json!({}));
    assert_eq!(denied["code"], "busy", "{denied}");
    assert!(denied.get("window").is_none() && !denied.to_string().contains("记事本"));
    stranger.end();
    let batch = json!({"operation_id":"one-draft","steps":[{
        "action":"type_text","target":{"ref":reference},"text":"春天来了",
        "before":{"value_equals":""},"expect":{"value_equals":"春天来了"}
    }]});
    let lost = bridge.call("desktop_act_batch", batch);
    assert_eq!(lost["phase"], "unknown", "{lost}");
    bridge.end();
    let mut recovered = Bridge::start(client.clone(), &paths, "first");
    let started = std::time::Instant::now();
    let operation = loop {
        let status = recovered.call("desktop_status", json!({"operation_id":"one-draft"}));
        let record = &status["operation"];
        if record["phase"] == "unknown" || record["phase"] == "succeeded" {
            break record.clone();
        }
        assert!(started.elapsed() < WAIT, "{status}");
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(
        operation["phase"],
        if midway { "unknown" } else { "succeeded" }
    );
    assert_eq!(
        backend.buffer.lock().unwrap().as_str(),
        if midway { "春天" } else { "春天来了" }
    );
    assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
    let _ = recovered.call("desktop_control", json!({"action":"release"}));
    send_shutdown_command(client.as_ref(), &paths, WAIT).unwrap();
    daemon.join().unwrap().unwrap();
    assert_eq!(recovered.call("desktop_status", json!({}))["online"], false);
    recovered.end();
    assert_eq!(*backend.glow.lock().unwrap(), GlowVisualState::Hidden);
    assert!(
        root.starts_with(std::env::temp_dir())
            && root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("aerodesk-pipe-")
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn real_pipe_half_written_reconnect_only_reads_the_original_receipt() {
    run_disconnect(true);
}

#[test]
fn real_pipe_reply_lost_reconnect_only_reads_the_original_receipt() {
    run_disconnect(false);
}

#[test]
fn authorized_edits_complete_but_reconnecting_after_takeover_does_not_resume() {
    let root = std::env::temp_dir().join(format!("aerodesk-edit-{}", uuid::Uuid::new_v4()));
    let paths = DataPaths::from_root(&root);
    let backend = Arc::new(SimNotepadBackend::new());
    let dispatcher = Arc::new(DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&paths.ledger_file),
        backend.clone(),
    ));
    let (listener, client) = PipeListener::isolated().unwrap();
    let client = Arc::new(client);
    let dispatch = dispatcher.clone();
    let daemon = thread::spawn(move || {
        crate::windows_daemon::serve(listener, dispatch, Arc::new(AtomicBool::new(false)))
    });
    let mut bridge = Bridge::start(client.clone(), &paths, "allowed");
    let mut draft = String::new();
    for (index, text) in ["春天", "来了", "。"].into_iter().enumerate() {
        let seen = bridge.call("desktop_observe", json!({"view":"tree"}));
        let entry = &seen["elements"][0];
        assert_eq!(entry["value_preview"], draft);
        let expected = format!("{draft}{text}");
        let response = bridge.call(
            "desktop_act_batch",
            json!({
                "operation_id":format!("authorized-{index}"),
                "steps":[{"action":"type_text","target":{"ref":entry["ref"]},
                "text":text,"before":{"value_equals":draft},"expect":{"value_equals":expected}}]
            }),
        );
        assert_eq!(response["phase"], "succeeded", "{response}");
        assert_eq!(response["effect"], "confirmed");
        draft = expected;
    }
    assert_eq!(*backend.buffer.lock().unwrap(), "春天来了。");
    assert_eq!(backend.writes.load(Ordering::SeqCst), 3);
    dispatcher.on_physical_user_takeover();
    bridge.end();
    let mut reopened = Bridge::start(client.clone(), &paths, "allowed");
    let attempted = reopened.call("desktop_control", json!({"action":"resume"}));
    assert_ne!(attempted["ok"], true, "{attempted}");
    let answer = reopened.call_reply("desktop_observe", json!({"view":"tree"}));
    let denied = &answer["structuredContent"];
    assert_eq!(denied["code"], "user_control", "{denied}");
    for message in [&answer["content"][0]["text"], &denied["message"]] {
        let guidance = message.as_str().unwrap();
        assert!(guidance.contains("猫猫连线") && guidance.contains("后台"), "{guidance}");
        assert!(guidance.contains("误") || guidance.contains("意外"), "{guidance}");
        assert!(guidance.contains("复查") || guidance.contains("回查"), "{guidance}");
    }
    let status = reopened.call("desktop_status", json!({}));
    assert_ne!(status["can_resume"], true, "{status}");
    let lookup = reopened.call_reply("desktop_status", json!({"operation_id":"authorized-2"}));
    assert_eq!(lookup["structuredContent"]["operation"]["phase"], "succeeded", "{lookup}");
    assert!(lookup["content"][0]["text"].as_str().unwrap()
        .contains(aerodesk_protocol::INTERRUPT_INTERACTION_GUIDANCE), "{lookup}");
    assert_eq!(*backend.glow.lock().unwrap(), GlowVisualState::Hidden);
    assert_eq!(backend.writes.load(Ordering::SeqCst), 3);
    reopened.end();
    send_shutdown_command(client.as_ref(), &paths, WAIT).unwrap();
    daemon.join().unwrap().unwrap();
    assert!(
        root.starts_with(std::env::temp_dir())
            && root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("aerodesk-edit-")
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn host_eof_during_a_write_never_forwards_the_next_batch() {
    let root = std::env::temp_dir().join(format!("aerodesk-queue-{}", uuid::Uuid::new_v4()));
    let paths = DataPaths::from_root(&root);
    let backend = Arc::new(SimNotepadBackend::new());
    let dispatcher = Arc::new(DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&paths.ledger_file),
        backend.clone(),
    ));
    let (listener, client) = PipeListener::isolated().unwrap();
    let client = Arc::new(client);
    let daemon = thread::spawn(move || {
        crate::windows_daemon::serve(listener, dispatcher, Arc::new(AtomicBool::new(false)))
    });
    let sent = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(Fault {
        client: client.clone(),
        cut: Mutex::new(None),
        forwarded: sent.clone(),
    });
    let mut bridge = Bridge::start(factory, &paths, "queued");
    let (sender, reached) = mpsc::channel();
    *backend.midpoint.lock().unwrap() = Some(sender);
    let observed = bridge.call("desktop_observe", json!({"view":"tree"}));
    let reference = observed["elements"][0]["ref"].as_str().unwrap();
    let enqueue = |index: u64| {
        let request = json!({"jsonrpc":"2.0","id":index,"method":"tools/call","params":{
            "name":"desktop_act_batch","arguments":{"operation_id":format!("draft-{index}"),
            "steps":[{"action":"type_text","target":{"ref":reference},"text":"春天来了"}]}}});
        bridge
            .lines
            .send(format!("{request}\n").into_bytes())
            .unwrap();
    };
    enqueue(3);
    reached.recv_timeout(WAIT).unwrap();
    enqueue(4);
    bridge.end();
    send_shutdown_command(client.as_ref(), &paths, WAIT).unwrap();
    daemon.join().unwrap().unwrap();
    assert!(
        root.starts_with(std::env::temp_dir())
            && root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("aerodesk-queue-")
    );
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(
        sent.load(Ordering::SeqCst),
        1,
        "关闭输入时第二笔仍在排队，不能再转发"
    );
    assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
    assert_eq!(*backend.buffer.lock().unwrap(), "春天");
}

#[test]
fn shutdown_is_reachable_with_all_32_business_connections_alive() {
    struct StopOnDrop(Arc<AtomicBool>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let root = std::env::temp_dir().join(format!("aerodesk-pipe-full-{}", uuid::Uuid::new_v4()));
    let paths = DataPaths::from_root(&root);
    let dispatcher = Arc::new(DaemonDispatcher::new(
        DaemonConfig::default(),
        MinimalPolicy::default(),
        Arc::new(LocalTestMutexProvider::new()),
        OperationLedger::load_or_new(&paths.ledger_file),
        Arc::new(SimNotepadBackend::new()),
    ));
    let (listener, client) = PipeListener::isolated().unwrap();
    thread::scope(|scope| {
        let shutdown = Arc::new(AtomicBool::new(false));
        let _stop_on_failure = StopOnDrop(shutdown.clone());
        let daemon =
            scope.spawn(move || crate::windows_daemon::serve(listener, dispatcher, shutdown));
        let caller = CallerCard::new("codex", "pipe-full", None, true);
        let hello = encode_jsonl_line(&IpcRequest {
            id: 1,
            method: "hello".into(),
            params: serde_json::to_value(HelloParams {
                version: PROTOCOL_VERSION,
                channel: IpcChannelKind::Business,
                caller: Some(caller.clone()),
            })
            .unwrap(),
            caller: Some(caller),
            channel: IpcChannelKind::Business,
        })
        .unwrap();
        let mut business = Vec::with_capacity(32);
        for index in 1..=32 {
            let mut conn = client.connect_business(WAIT).unwrap();
            conn.write_line(&hello).unwrap();
            let reply: IpcResponse = decode_jsonl_line(&conn.read_line(WAIT).unwrap()).unwrap();
            assert!(
                reply.error.is_none() && reply.id == 1,
                "业务连接 {index} 未协商成功"
            );
            business.push(conn);
        }

        send_shutdown_command(&client, &paths, WAIT).unwrap();
        match client.connect_business(WAIT) {
            Err(PipeError::Offline(_)) => {}
            Err(error) => panic!("shutdown 返回后未确认管道离线: {error}"),
            Ok(_) => panic!("shutdown 返回后仍能建立业务连接"),
        }
        assert_eq!(
            std::fs::read_to_string(&paths.stopped_marker_file).unwrap(),
            "stopped_by_user\n"
        );
        drop(business);
        daemon.join().unwrap().unwrap();
    });
    std::fs::remove_dir_all(root).unwrap();
}
