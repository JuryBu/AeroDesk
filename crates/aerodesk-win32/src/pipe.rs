use crate::identity::{owned, raw, session_id, UserAcl};
use aerodesk_protocol::{
    pipe_name_for_session, AuthorizationScope, DisconnectSignal, PipeClientFactory, PipeConnection,
    PipeError, MAX_JSONL_LINE_BYTES,
};
use std::os::windows::io::OwnedHandle;
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::{Error, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Pipes::*;
use windows::Win32::System::Threading::{
    CreateEventW, GetExitCodeProcess, OpenProcess, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

#[derive(serde::Deserialize)]
struct FocusRequest<'line> {
    method: &'line str,
    #[serde(borrow)]
    params: FocusParams<'line>,
}

#[derive(serde::Deserialize)]
struct FocusParams<'line> {
    scope: Option<AuthorizationScope>,
    operation_id: Option<&'line str>,
    #[serde(default, borrow)]
    steps: Vec<FocusStep<'line>>,
}

#[derive(serde::Deserialize)]
struct FocusStep<'line> {
    action: &'line str,
}

fn requests_foreground(body: &str) -> bool {
    let Ok(request) = serde_json::from_str::<FocusRequest<'_>>(body) else {
        return false;
    };
    if request
        .params
        .operation_id
        .is_none_or(|id| id.trim().is_empty())
        || matches!(
            request.params.scope,
            Some(
                AuthorizationScope::ReadOnly
                    | AuthorizationScope::Restricted {
                        allow_write: false,
                        ..
                    }
            )
        )
    {
        return false;
    }
    request.method == "desktop_launch_app"
        || (request.method == "desktop_act_batch"
            && request
                .params
                .steps
                .iter()
                .any(|step| step.action == "focus"))
}

type PipeResult<T> = Result<T, PipeError>;

fn io(error: Error) -> PipeError {
    if [ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED]
        .iter()
        .any(|code| code.to_hresult() == error.code())
    {
        PipeError::Disconnected(error.to_string())
    } else {
        PipeError::Io(error.to_string())
    }
}

fn open_error(error: Error) -> PipeError {
    if error.code() == ERROR_FILE_NOT_FOUND.to_hresult() {
        PipeError::Offline(error.to_string())
    } else {
        io(error)
    }
}

fn millis(timeout: Duration) -> u32 {
    timeout.as_millis().clamp(1, u128::from(u32::MAX - 1)) as u32
}

fn overlapped(
    pipe: &OwnedHandle,
    timeout: Duration,
    cancelled: Option<&DisconnectSignal>,
    start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> windows::core::Result<()>,
) -> PipeResult<usize> {
    let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
        .and_then(owned)
        .map_err(io)?;
    let mut operation = OVERLAPPED {
        hEvent: raw(&event),
        ..Default::default()
    };
    let handle = raw(pipe);
    if cancelled.is_some_and(DisconnectSignal::is_triggered) {
        return Err(PipeError::Disconnected("连接已取消".into()));
    }
    match start(handle, &mut operation) {
        Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
            if cancelled.is_some_and(DisconnectSignal::is_triggered) {
                unsafe {
                    let _ = CancelIoEx(handle, Some(&operation));
                }
            }
            let status = unsafe { WaitForSingleObject(raw(&event), millis(timeout)) };
            if status != WAIT_OBJECT_0 {
                let mut completed = 0;
                unsafe {
                    let _ = CancelIoEx(handle, Some(&operation));
                    if GetOverlappedResult(handle, &operation, &mut completed, true).is_ok() {
                        return Ok(completed as usize);
                    }
                }
                return if status == WAIT_TIMEOUT {
                    Err(PipeError::Timeout("管道等待超时".into()))
                } else {
                    Err(PipeError::Io("无法等待管道事件".into()))
                };
            }
        }
        Err(err) => return Err(io(err)),
        Ok(()) => {}
    }
    let mut transferred = 0;
    unsafe { GetOverlappedResult(handle, &operation, &mut transferred, false) }.map_err(|err| {
        if cancelled.is_some_and(DisconnectSignal::is_triggered) {
            PipeError::Disconnected("管道请求已中止".into())
        } else {
            io(err)
        }
    })?;
    Ok(transferred as usize)
}

fn instance(name: &HSTRING, first: bool) -> PipeResult<OwnedHandle> {
    let acl = UserAcl::current().map_err(io)?;
    let mut flags = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        flags |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let pipe = unsafe {
        CreateNamedPipeW(
            name,
            flags,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            65536,
            65536,
            200,
            Some(&acl.attributes()),
        )
    };
    owned(pipe).map_err(io)
}

pub struct PipeListener {
    name: HSTRING,
    next: OwnedHandle,
    session: u32,
}

impl PipeListener {
    pub fn bind() -> PipeResult<Self> {
        Self::named(&pipe_name_for_session(session_id().map_err(io)?))
    }

    pub fn isolated() -> PipeResult<(Self, WinPipeClient)> {
        use std::hash::BuildHasher;
        let salt = std::collections::hash_map::RandomState::new().hash_one(std::process::id());
        let session = session_id().map_err(io)?;
        let path = format!("{}.test.{salt:x}", pipe_name_for_session(session));
        Ok((
            Self::named(&path)?,
            WinPipeClient {
                name: HSTRING::from(path),
                session,
            },
        ))
    }

    fn named(path: &str) -> PipeResult<Self> {
        let name = HSTRING::from(path);
        Ok(Self {
            next: instance(&name, true)?,
            name,
            session: session_id().map_err(io)?,
        })
    }

    pub fn accept(&mut self, timeout: Duration) -> PipeResult<Option<WinConnection>> {
        let mut already_connected = false;
        let connection = overlapped(&self.next, timeout, None, |handle, address| {
            let result = unsafe { ConnectNamedPipe(handle, Some(address)) };
            if let Err(err) = &result {
                already_connected = err.code() == ERROR_PIPE_CONNECTED.to_hresult();
            }
            result
        });
        match connection {
            Err(PipeError::Timeout(_)) => return Ok(None),
            Err(PipeError::Disconnected(_)) => {
                unsafe {
                    let _ = DisconnectNamedPipe(raw(&self.next));
                }
                return Ok(None);
            }
            Err(err) if !already_connected => return Err(err),
            _ => {}
        }
        let replacement = instance(&self.name, false)?;
        let accepted = std::mem::replace(&mut self.next, replacement);
        match WinConnection::attach(accepted, self.session, true) {
            Ok(connection) => Ok(Some(connection)),
            Err(error) => Err(PipeError::Disconnected(format!(
                "无法接纳这条连接：{error}"
            ))),
        }
    }
}

pub struct WinPipeClient {
    name: HSTRING,
    session: u32,
}

impl WinPipeClient {
    pub fn new() -> PipeResult<Self> {
        let session = session_id().map_err(io)?;
        Ok(Self {
            name: HSTRING::from(pipe_name_for_session(session)),
            session,
        })
    }

    fn connect(&self, timeout: Duration) -> PipeResult<Box<dyn PipeConnection>> {
        let started = Instant::now();
        loop {
            let open = unsafe {
                CreateFileW(
                    &self.name,
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    None,
                )
            };
            match open {
                Ok(handle) => {
                    return Ok(Box::new(WinConnection::attach(
                        owned(handle).map_err(io)?,
                        self.session,
                        false,
                    )?))
                }
                Err(err) if err.code() == ERROR_PIPE_BUSY.to_hresult() => {
                    let left = timeout.saturating_sub(started.elapsed());
                    if left.is_zero()
                        || !unsafe { WaitNamedPipeW(&self.name, millis(left)) }.as_bool()
                    {
                        return Err(PipeError::Timeout("没有空闲的管道连接".into()));
                    }
                }
                Err(err) => return Err(open_error(err)),
            }
        }
    }
}

impl PipeClientFactory for WinPipeClient {
    fn connect_business(&self, timeout: Duration) -> PipeResult<Box<dyn PipeConnection>> {
        self.connect(timeout)
    }

    fn connect_control(&self, timeout: Duration) -> PipeResult<Box<dyn PipeConnection>> {
        self.connect(timeout)
    }
}

pub struct WinConnection {
    handle: Option<Arc<OwnedHandle>>,
    signal: DisconnectSignal,
    watching: OnceLock<JoinHandle<()>>,
    buffer: Vec<u8>,
    pid: u32,
    client: bool,
    peer: Option<Peer>,
}

enum Peer {
    Wait(OwnedHandle),
    Query(OwnedHandle),
}

impl Peer {
    fn open(pid: u32) -> Option<Self> {
        unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }
            .and_then(owned)
            .map(Self::Wait)
            .or_else(|_| {
                unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
                    .and_then(owned)
                    .map(Self::Query)
            })
            .ok()
    }

    fn alive(&self) -> Option<bool> {
        match self {
            Self::Wait(handle) => match unsafe { WaitForSingleObject(raw(handle), 0) } {
                WAIT_OBJECT_0 => Some(false),
                WAIT_TIMEOUT => Some(true),
                _ => None,
            },
            Self::Query(handle) => {
                let mut code = 0;
                unsafe { GetExitCodeProcess(raw(handle), &mut code) }.ok()?;
                Some(code == STILL_ACTIVE.0 as u32)
            }
        }
    }
}

impl WinConnection {
    fn attach(handle: OwnedHandle, session: u32, server: bool) -> PipeResult<Self> {
        let mut peer_session = 0;
        let mut pid = 0;
        unsafe {
            if server {
                GetNamedPipeClientSessionId(raw(&handle), &mut peer_session).map_err(io)?;
                GetNamedPipeClientProcessId(raw(&handle), &mut pid).map_err(io)?;
            } else {
                GetNamedPipeServerSessionId(raw(&handle), &mut peer_session).map_err(io)?;
                GetNamedPipeServerProcessId(raw(&handle), &mut pid).map_err(io)?;
            }
        }
        if peer_session != session {
            return Err(PipeError::Io("登录会话不匹配".into()));
        }
        let peer = if server { Peer::open(pid) } else { None };
        let pipe = Arc::new(handle);
        let signal = if server {
            let watch = Arc::downgrade(&pipe);
            DisconnectSignal::with_probe(move || {
                watch.upgrade().is_none_or(|handle| unsafe {
                    PeekNamedPipe(raw(&handle), None, 0, None, None, None).is_err()
                })
            })
        } else {
            DisconnectSignal::new()
        };
        Ok(Self {
            handle: Some(pipe),
            signal,
            watching: OnceLock::new(),
            buffer: Vec::new(),
            pid,
            client: !server && pid != std::process::id() && pid != 0 && pid != u32::MAX,
            peer,
        })
    }

    pub fn peer_pid(&self) -> u32 {
        self.pid
    }

    fn pipe(&self) -> PipeResult<&OwnedHandle> {
        self.handle
            .as_deref()
            .ok_or_else(|| PipeError::Disconnected("管道已关闭".into()))
    }

    fn receive(&mut self, timeout: Duration) -> PipeResult<String> {
        let started = Instant::now();
        let mut offset = 0;
        let mut chunk = [0u8; 16384];
        loop {
            if let Some(position) = self.buffer[offset..].iter().position(|ch| *ch == b'\n') {
                let size = offset + position + 1;
                if size > MAX_JSONL_LINE_BYTES {
                    return Err(PipeError::Io("消息过长".into()));
                }
                let line: Vec<u8> = self.buffer.drain(..size).collect();
                return String::from_utf8(line).map_err(|_| PipeError::Io("消息不是 UTF-8".into()));
            }
            offset = self.buffer.len();
            if offset >= MAX_JSONL_LINE_BYTES {
                return Err(PipeError::Io("消息过长".into()));
            }
            let left = timeout.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(PipeError::Timeout("等待回信超时".into()));
            }
            let count = overlapped(
                self.pipe()?,
                left,
                Some(&self.signal),
                |handle, operation| unsafe {
                    ReadFile(handle, Some(&mut chunk), None, Some(operation))
                },
            )?;
            if count == 0 {
                return Err(PipeError::Disconnected("管道已断开".into()));
            }
            self.buffer.extend_from_slice(&chunk[..count]);
        }
    }
}

impl PipeConnection for WinConnection {
    fn peer_alive(&self) -> Option<bool> {
        self.peer.as_ref()?.alive()
    }

    fn write_line(&mut self, line: &str) -> PipeResult<()> {
        let body = line.strip_suffix('\n').unwrap_or(line);
        let body = body.strip_suffix('\r').unwrap_or(body);
        if body.is_empty() || body.contains(['\r', '\n']) || body.len() >= MAX_JSONL_LINE_BYTES {
            return Err(PipeError::Io("需要一条长度合规的消息".into()));
        }
        if self.client && !self.signal.is_triggered() && requests_foreground(body) {
            let mut current = 0;
            if unsafe { GetNamedPipeServerProcessId(raw(self.pipe()?), &mut current) }.is_ok()
                && current == self.pid
            {
                let _ = unsafe { AllowSetForegroundWindow(current) };
            }
        }
        let mut data = body.as_bytes().to_vec();
        data.push(b'\n');
        let result = overlapped(
            self.pipe()?,
            Duration::from_secs(5),
            Some(&self.signal),
            |handle, operation| unsafe { WriteFile(handle, Some(&data), None, Some(operation)) },
        );
        match result {
            Ok(count) if count == data.len() => Ok(()),
            failure => {
                self.close();
                Err(failure
                    .err()
                    .unwrap_or_else(|| PipeError::Disconnected("管道写入不完整".into())))
            }
        }
    }

    fn read_line(&mut self, timeout: Duration) -> PipeResult<String> {
        let result = self.receive(timeout);
        if let Err(error) = &result {
            if !matches!(error, PipeError::Timeout(_)) {
                self.close();
            }
        }
        result
    }

    fn disconnect_signal(&self) -> DisconnectSignal {
        if let Some(pipe) = self.handle.clone() {
            let signal = self.signal.clone();
            self.watching.get_or_init(|| {
                thread::spawn(move || {
                    while !signal.is_triggered() {
                        if unsafe { PeekNamedPipe(raw(&pipe), None, 0, None, None, None) }.is_err()
                        {
                            signal.trigger();
                            break;
                        }
                        thread::park_timeout(Duration::from_millis(8));
                    }
                    unsafe {
                        let _ = CancelIoEx(raw(&pipe), None);
                    }
                })
            });
        }
        self.signal.clone()
    }

    fn close(&mut self) {
        self.signal.trigger();
        if let Some(monitor) = self.watching.take() {
            monitor.thread().unpark();
            let _ = monitor.join();
        }
        self.handle.take();
    }
}

impl Drop for WinConnection {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const WAIT: Duration = Duration::from_secs(3);

    #[test]
    fn only_explicit_switch_or_launch_requests_can_offer_foreground_permission() {
        let mut frame = serde_json::json!({"method":"desktop_act_batch","params":{"operation_id":"item-1","steps":[{"action":"focus","window_id":"w1"}]}});
        assert!(requests_foreground(&frame.to_string()));
        frame["params"]["steps"][0]["action"] = "click".into();
        assert!(!requests_foreground(&frame.to_string()));
        frame["method"] = "desktop_launch_app".into();
        assert!(requests_foreground(&frame.to_string()));
        frame["params"]["scope"] = serde_json::json!({"mode":"read_only"});
        assert!(!requests_foreground(&frame.to_string()));
        assert!(!requests_foreground(
            r#"{"method":"desktop_status","params":{}}"#
        ));
        assert!(!requests_foreground(
            r#"{"method":"desktop_launch_app","params":{"app":"demo"}}"#
        ));
    }

    #[test]
    fn access_denied_is_not_offline() {
        assert!(matches!(
            open_error(Error::from_hresult(ERROR_ACCESS_DENIED.to_hresult())),
            PipeError::Io(_)
        ));
        assert!(matches!(
            open_error(Error::from_hresult(ERROR_FILE_NOT_FOUND.to_hresult())),
            PipeError::Offline(_)
        ));
    }

    #[test]
    fn host_cancellation_interrupts_a_pending_read_and_closes_the_server_side() {
        let (mut listener, client) = PipeListener::isolated().unwrap();
        let mut bridge = client.connect_business(WAIT).unwrap();
        let server = listener.accept(WAIT).unwrap().unwrap();
        let peer_lost = server.disconnect_signal();
        let cancel = bridge.disconnect_signal();
        let pending = thread::spawn(move || bridge.read_line(Duration::from_secs(10)));
        thread::sleep(Duration::from_millis(25));
        let started = Instant::now();
        cancel.trigger();
        assert!(matches!(
            pending.join().unwrap(),
            Err(PipeError::Disconnected(_))
        ));
        while !peer_lost.is_triggered() && started.elapsed() < WAIT {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(peer_lost.is_triggered() && started.elapsed() < WAIT);
    }

    #[test]
    fn real_local_pipe_control_independent_and_disconnect_during_work() {
        let path = format!(r"\\.\pipe\AeroDesk.test.{}", std::process::id());
        let mut listener = PipeListener::named(&path).unwrap();
        assert!(PipeListener::named(&path).is_err());
        assert!(listener
            .accept(Duration::from_millis(15))
            .unwrap()
            .is_none());
        let client = WinPipeClient {
            name: HSTRING::from(path),
            session: session_id().unwrap(),
        };
        let mut bridge = client.connect_business(WAIT).unwrap();
        let mut business = listener.accept(WAIT).unwrap().unwrap();
        assert_eq!(business.peer_pid(), std::process::id());
        assert_eq!(business.peer_alive(), Some(true));
        let signal = business.disconnect_signal();
        bridge.write_line("春天来了\n").unwrap();
        assert_eq!(business.read_line(WAIT).unwrap(), "春天来了\n");
        assert!(matches!(
            business.read_line(Duration::from_millis(10)),
            Err(PipeError::Timeout(_))
        ));
        let mut stop = client.connect_control(WAIT).unwrap();
        let mut other = listener.accept(WAIT).unwrap().unwrap();
        stop.write_line("stop").unwrap();
        assert_eq!(other.read_line(WAIT).unwrap(), "stop\n");
        assert!(stop.write_line("a\nb").is_err());
        drop(stop);
        assert!(!signal.is_triggered());
        drop(bridge);
        let begin = Instant::now();
        while !signal.is_triggered() && begin.elapsed() < WAIT {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(signal.is_triggered());
        drop(other);
        drop(listener);
        drop(business);
        assert!(matches!(
            client.connect_business(WAIT),
            Err(PipeError::Offline(_))
        ));
    }
}
