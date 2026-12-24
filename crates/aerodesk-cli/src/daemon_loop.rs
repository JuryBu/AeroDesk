//! Pure-logic daemon connection dispatcher and shutdown client shared by `aerodesk.exe`.
//! Windows-specific Named Pipe listener, global mutex, and Win32/UIA backend are wired in by `aerodesk-win32` / `aerodesk-uia`.

use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aerodesk_protocol::{
    decode_jsonl_line, encode_jsonl_line, CallerCard, DataPaths, ErrorCode, IpcChannelKind,
    IpcRequest, IpcResponse, PipeClientFactory, PipeConnection, PipeError,
};
use aerodesk_state::DaemonDispatcher;
use serde_json::{json, Value};

static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);
const BUSINESS_LIMIT: usize = 32;
const PREFACE_LIMIT: usize = 8;
const CONTROL_LIMIT: usize = 4;
const PREFACE_TIMEOUT: Duration = Duration::from_secs(1);
pub(crate) const MAX_CONNECTION_THREADS: usize = BUSINESS_LIMIT + PREFACE_LIMIT + CONTROL_LIMIT;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConnectionKind {
    Preface,
    Business,
    Control,
}

#[derive(Default)]
pub(crate) struct ConnectionSlots {
    preface: AtomicUsize,
    business: AtomicUsize,
    control: AtomicUsize,
}

impl ConnectionSlots {
    pub(crate) fn reserve_preface(self: &Arc<Self>) -> Option<ConnectionSlot> {
        self.reserve(ConnectionKind::Preface)
    }

    fn counter(&self, kind: ConnectionKind) -> (&AtomicUsize, usize) {
        match kind {
            ConnectionKind::Preface => (&self.preface, PREFACE_LIMIT),
            ConnectionKind::Business => (&self.business, BUSINESS_LIMIT),
            ConnectionKind::Control => (&self.control, CONTROL_LIMIT),
        }
    }

    fn reserve(self: &Arc<Self>, kind: ConnectionKind) -> Option<ConnectionSlot> {
        let (counter, limit) = self.counter(kind);
        counter
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                (used < limit).then_some(used + 1)
            })
            .ok()?;
        Some(ConnectionSlot {
            slots: Arc::clone(self),
            kind,
        })
    }
}

pub(crate) struct ConnectionSlot {
    slots: Arc<ConnectionSlots>,
    kind: ConnectionKind,
}

impl ConnectionSlot {
    fn admit(&mut self, control: bool) -> bool {
        if self.kind != ConnectionKind::Preface {
            return true;
        }
        let kind = if control {
            ConnectionKind::Control
        } else {
            ConnectionKind::Business
        };
        if let Some(active) = self.slots.reserve(kind) {
            *self = active;
            true
        } else {
            false
        }
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        let (counter, _) = self.slots.counter(self.kind);
        counter.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Removes any prior user-stopped marker when `aerodesk.exe daemon` is explicitly started by the user.
pub fn clear_stopped_marker(data_paths: &DataPaths) -> Result<(), String> {
    match fs::remove_file(&data_paths.stopped_marker_file) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.to_string()),
        _ => Ok(()),
    }
}

#[cfg(test)]
pub fn serve_connection(
    conn: Box<dyn PipeConnection>,
    dispatcher: Arc<DaemonDispatcher>,
    shutdown_flag: Arc<AtomicBool>,
    read_timeout: Duration,
) {
    serve_connection_with_slot(conn, dispatcher, shutdown_flag, read_timeout, None);
}

pub(crate) fn serve_connection_with_slot(
    mut conn: Box<dyn PipeConnection>,
    dispatcher: Arc<DaemonDispatcher>,
    shutdown_flag: Arc<AtomicBool>,
    read_timeout: Duration,
    mut slot: Option<ConnectionSlot>,
) {
    let conn_id = NEXT_CONNECTION_ID.fetch_add(1, Ordering::SeqCst);
    let mut negotiated = false;
    let mut extended_errors = false;
    let disconnect = conn.disconnect_signal();
    let mut bound_business_caller: Option<CallerCard> = None;

    while !shutdown_flag.load(Ordering::SeqCst) {
        let preface = slot
            .as_ref()
            .is_some_and(|slot| slot.kind == ConnectionKind::Preface);
        let timeout = if preface {
            PREFACE_TIMEOUT
        } else {
            read_timeout
        };
        let line = match conn.read_line(timeout) {
            Ok(line) => line,
            Err(PipeError::Timeout(_)) if preface => break,
            Err(PipeError::Timeout(_)) => continue,
            Err(PipeError::Disconnected(_))
            | Err(PipeError::Offline(_))
            | Err(PipeError::DaemonError { .. })
            | Err(PipeError::Io(_)) => {
                disconnect.trigger();
                break;
            }
        };

        if shutdown_flag.load(Ordering::Acquire) || disconnect.is_triggered() {
            break;
        }
        let req: IpcRequest = match decode_jsonl_line(&line) {
            Ok(request) => request,
            Err(msg) => {
                let err_resp = IpcResponse::err(0, ErrorCode::ProtocolError, msg);
                if let Ok(encoded) = encode_jsonl_line(&err_resp) {
                    let _ = conn.write_line(&encoded);
                }
                if preface {
                    break;
                }
                continue;
            }
        };

        let control = req.channel == IpcChannelKind::Control;
        let is_shutdown = req.method == "daemon_shutdown" && control;
        let hello = req.method == "hello";
        let mismatched = bound_business_caller.as_ref().is_some_and(|owner| {
            req.caller
                .as_ref()
                .is_none_or(|card| owner.host != card.host || owner.client_id != card.client_id)
        });
        let allowed = if control {
            !negotiated && matches!(req.method.as_str(), "desktop_control" | "daemon_shutdown")
        } else {
            !mismatched && hello != negotiated
        };
        let admitted = allowed && slot.as_mut().is_none_or(|slot| slot.admit(control));
        let stopping = if admitted && is_shutdown {
            shutdown_flag.swap(true, Ordering::AcqRel)
        } else {
            shutdown_flag.load(Ordering::Acquire) || disconnect.is_triggered()
        };
        if stopping {
            break;
        }
        let mut resp = if admitted {
            let caller = req.caller.clone();
            if hello {
                extended_errors = req.params.get("extended_error_codes") == Some(&Value::Bool(true));
            }
            let response = dispatcher.handle_request_on_connection(req, Some(conn_id), &disconnect);
            if !control && response.error.is_none() {
                negotiated = true;
                if bound_business_caller.is_none() {
                    bound_business_caller = caller;
                }
            }
            response
        } else if allowed {
            IpcResponse::err(req.id, ErrorCode::Busy, "此类桌面连接已满")
        } else {
            IpcResponse::err(
                req.id,
                ErrorCode::ProtocolError,
                "请先协商版本，同一连接不能切换调用者或用途",
            )
        };
        if !extended_errors {
            if let Some(result) = resp.result.as_mut() {
                legacy_error_hint(result);
                if let Some(operation) = result.get_mut("operation") {
                    legacy_error_hint(operation);
                }
            }
        }
        let encoded = match encode_jsonl_line(&resp) {
            Ok(encoded) => encoded,
            Err(error) => {
                eprintln!("[aerodesk daemon] failed to encode IPC response: {error}");
                break;
            }
        };

        if conn.write_line(&encoded).is_err() {
            disconnect.trigger();
            break;
        }

        if control || !admitted || (hello && resp.error.is_some()) {
            break;
        }
    }

    let alive = conn.peer_alive().unwrap_or(false);
    conn.close();
    if let Some(caller) = bound_business_caller {
        if !shutdown_flag.load(Ordering::SeqCst) {
            if let Some(epoch) = dispatcher.on_client_disconnected(&caller, Some(conn_id), alive) {
                let current = dispatcher.epoch_handle();
                while alive
                    && !shutdown_flag.load(Ordering::Acquire)
                    && current.load(Ordering::Acquire) == epoch
                {
                    if conn.peer_alive() == Some(false) {
                        dispatcher.on_client_disconnected(&caller, Some(conn_id), false);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
}

/// Sends an explicit `daemon_shutdown` command over the fast-lane control channel
/// and writes the user-stopped marker file ONLY after shutdown succeeds or daemon is confirmed offline.
pub fn send_shutdown_command(
    factory: &dyn PipeClientFactory,
    data_paths: &DataPaths,
    timeout: Duration,
) -> Result<(), String> {
    let started = Instant::now();
    let mut conn = match factory.connect_control(remaining_shutdown_time(started, timeout)?) {
        Ok(connection) => connection,
        Err(PipeError::Offline(_)) => {
            remaining_shutdown_time(started, timeout)?;
            return write_stopped_marker(data_paths);
        }
        Err(error) => {
            return Err(format!(
                "failed to connect control pipe for shutdown: {error}"
            ))
        }
    };

    let req = IpcRequest {
        id: 1,
        method: "daemon_shutdown".into(),
        params: json!({}),
        caller: None,
        channel: IpcChannelKind::Control,
    };
    let line =
        encode_jsonl_line(&req).map_err(|error| format!("encode shutdown failed: {error}"))?;
    remaining_shutdown_time(started, timeout)?;
    conn.write_line(&line)
        .map_err(|error| format!("write shutdown failed: {error}"))?;
    let reply = conn
        .read_line(remaining_shutdown_time(started, timeout)?)
        .map_err(|error| format!("read shutdown reply failed: {error}"))?;
    conn.close();
    let parsed: IpcResponse =
        decode_jsonl_line(&reply).map_err(|error| format!("invalid shutdown reply: {error}"))?;
    if let Some(err) = parsed.error {
        return Err(format!("daemon rejected shutdown: {}", err.message));
    }
    if parsed.id != req.id
        || !parsed
            .result
            .as_ref()
            .is_some_and(|data| data["shutting_down"] == true && data["ok"] == true)
    {
        return Err("未收到服务确认退出的回执".into());
    }
    wait_until_daemon_stops(factory, conn.as_ref(), started, timeout)?;
    remaining_shutdown_time(started, timeout)?;
    write_stopped_marker(data_paths)
}

fn remaining_shutdown_time(started: Instant, timeout: Duration) -> Result<Duration, String> {
    let remaining = timeout.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err("等待服务退出超时，未写入停止标记".into());
    }
    Ok(remaining)
}

fn wait_until_daemon_stops(
    factory: &dyn PipeClientFactory,
    original_connection: &dyn PipeConnection,
    started: Instant,
    timeout: Duration,
) -> Result<(), String> {
    let probe_interval = Duration::from_millis(40);
    loop {
        let remaining = remaining_shutdown_time(started, timeout)?;
        if original_connection.peer_alive() == Some(false) {
            return Ok(());
        }
        match factory.connect_control(remaining.min(probe_interval)) {
            Ok(mut probe) => probe.close(),
            Err(PipeError::Offline(_)) => return Ok(()),
            Err(PipeError::Timeout(_)) => {}
            Err(error) => return Err(format!("检查服务是否退出失败: {error}")),
        }
        std::thread::sleep(remaining_shutdown_time(started, timeout)?.min(probe_interval));
    }
}

fn legacy_error_hint(result: &mut Value) {
    let Some(fields) = result.as_object_mut() else {
        return;
    };
    let Some(code @ ("session_paused" | "user_declined" | "approval_unavailable")) =
        fields.get("code").and_then(Value::as_str)
    else {
        return;
    };
    let message = fields.get("message").and_then(Value::as_str).unwrap_or("");
    let hint = if message.starts_with(code) {
        message.to_owned()
    } else {
        format!("{code}: {message}")
    };
    fields.remove("code");
    fields.insert("message".into(), Value::String(hint));
}

fn write_stopped_marker(data_paths: &DataPaths) -> Result<(), String> {
    if let Some(parent) = data_paths.stopped_marker_file.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    fs::write(&data_paths.stopped_marker_file, "stopped_by_user\n")
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aerodesk_protocol::DisconnectSignal;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::Mutex;

    struct TestPaths(DataPaths);

    #[test]
    fn old_bridges_get_the_exact_reason_without_an_unknown_enum_or_fake_takeover() {
        for code in ["user_declined", "approval_unavailable", "session_paused"] {
            let mut value = json!({
                "ok":false, "code":code, "message":"本步未执行", "next":"reobserve",
                "operation_id":"existing", "phase":"failed", "effect":"none"
            });
            legacy_error_hint(&mut value);
            assert!(value.get("code").is_none());
            assert_eq!(value["message"], format!("{code}: 本步未执行"));
            assert_eq!(value["next"], "reobserve");
            assert_eq!(value["operation_id"], "existing");
            assert_eq!(value["effect"], "none");
        }
        for code in ["user_control", "outcome_unknown", "busy", "stale_ref"] {
            let original = json!({"ok":false, "code":code,"message":"原有结果"});
            let mut value = original.clone();
            legacy_error_hint(&mut value);
            assert_eq!(value, original);
        }
    }

    impl TestPaths {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("aerodesk-shutdown-{}", uuid::Uuid::new_v4()));
            Self(DataPaths::from_root(&root))
        }
    }

    impl Drop for TestPaths {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.root);
        }
    }

    struct ScriptedControl {
        steps: Mutex<VecDeque<Result<ShutdownReply, PipeError>>>,
        marker: Option<PathBuf>,
    }

    impl ScriptedControl {
        fn new<const LENGTH: usize>(
            steps: [Result<ShutdownReply, PipeError>; LENGTH],
            paths: Option<&DataPaths>,
        ) -> Self {
            Self {
                steps: Mutex::new(VecDeque::from(steps)),
                marker: paths.map(|paths| paths.stopped_marker_file.clone()),
            }
        }
    }

    impl PipeClientFactory for ScriptedControl {
        fn connect_business(
            &self,
            _timeout: Duration,
        ) -> Result<Box<dyn PipeConnection>, PipeError> {
            panic!("shutdown 不应打开业务连接");
        }

        fn connect_control(
            &self,
            _timeout: Duration,
        ) -> Result<Box<dyn PipeConnection>, PipeError> {
            if let Some(marker) = &self.marker {
                assert!(!marker.exists(), "管道尚未确认离线就写了停止标记");
            }
            let reply = self
                .steps
                .lock()
                .unwrap()
                .pop_front()
                .expect("多余的管道探测")?;
            Ok(Box::new(reply))
        }
    }

    enum ShutdownReply {
        Accepted,
        ProbeOnly,
    }

    impl PipeConnection for ShutdownReply {
        fn write_line(&mut self, line: &str) -> Result<(), PipeError> {
            assert!(matches!(self, Self::Accepted), "不能通过探测重发停机请求");
            let request: IpcRequest = decode_jsonl_line(line).unwrap();
            assert_eq!(request.method, "daemon_shutdown");
            Ok(())
        }

        fn read_line(&mut self, _timeout: Duration) -> Result<String, PipeError> {
            assert!(matches!(self, Self::Accepted));
            Ok(encode_jsonl_line(&IpcResponse::ok(
                1,
                json!({"ok": true, "shutting_down": true}),
            ))
            .unwrap())
        }

        fn disconnect_signal(&self) -> DisconnectSignal {
            DisconnectSignal::new()
        }

        fn close(&mut self) {}
    }

    #[test]
    fn shutdown_ack_waits_for_offline_and_repeated_shutdown_succeeds() {
        let paths = TestPaths::new();
        let factory = ScriptedControl::new(
            [
                Ok(ShutdownReply::Accepted),
                Ok(ShutdownReply::ProbeOnly),
                Err(PipeError::Offline("管道不存在".into())),
            ],
            Some(&paths.0),
        );
        send_shutdown_command(&factory, &paths.0, Duration::from_secs(1)).unwrap();
        assert!(factory.steps.lock().unwrap().is_empty());
        let offline = ScriptedControl::new([Err(PipeError::Offline("管道不存在".into()))], None);
        send_shutdown_command(&offline, &paths.0, Duration::from_secs(1)).unwrap();
        assert_eq!(
            fs::read_to_string(&paths.0.stopped_marker_file).unwrap(),
            "stopped_by_user\n"
        );
    }

    #[test]
    fn shutdown_transport_error_does_not_write_the_marker() {
        let paths = TestPaths::new();
        let factory = ScriptedControl::new(
            [
                Ok(ShutdownReply::Accepted),
                Err(PipeError::Io("拒绝访问".into())),
            ],
            Some(&paths.0),
        );
        let error = send_shutdown_command(&factory, &paths.0, Duration::from_secs(1)).unwrap_err();
        assert!(error.contains("拒绝访问"), "{error}");
        assert!(!paths.0.stopped_marker_file.exists());
    }

    #[test]
    fn shutdown_expired_budget_never_counts_as_offline() {
        let factory = ScriptedControl::new([], None);
        let error = wait_until_daemon_stops(
            &factory,
            &ShutdownReply::Accepted,
            Instant::now(),
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(error.contains("超时"), "{error}");
    }
}
