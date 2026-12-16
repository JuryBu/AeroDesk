use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Named Windows events that CatLink remote host (Session 0 service or Session 1 tray UI)
/// can optionally signal for microsecond zero-network handoff.
pub const CATLINK_REMOTE_GLOBAL_EVENT_NAME: &str = r"Global\CatLink.RemoteSession.Active";
pub const CATLINK_REMOTE_LOCAL_EVENT_NAME: &str = r"Local\CatLink.RemoteSession.Active";

/// Default Apollo/Sunshine GameStream local read-only HTTP serverinfo address (no credentials required).
/// Verified against CatLink `remote-host-adapter.mjs:1157-1192`: distinguishes active streaming
/// (`<currentgame>` != 0 or `<state>` containing `_BUSY`) from idle warmup/keepalive periods.
pub const DEFAULT_APOLLO_SERVERINFO_ADDR: &str = "127.0.0.1:47989";

const PROBE_CONNECT_TIMEOUT: Duration = Duration::from_millis(80);
const PROBE_IO_TIMEOUT: Duration = Duration::from_millis(120);
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(450);
/// Consecutive explicit-idle probe samples required before releasing an active remote-control hold.
/// Prevents transient single-sample timeouts or brief stream transitions from flashing AI back in.
const IDLE_CONFIRM_SAMPLES: u8 = 2;

/// Three-valued result of a single background remote-control probe sample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// Confirmed active remote streaming or explicit remote-control signal.
    Active(String),
    /// Confirmed idle (no remote session running).
    Idle,
    /// Transient I/O timeout or incomplete response; preserves current active state without dropping it.
    Uncertain,
}

/// Lightweight (<1 ms) check whether `sunshine.exe` or `apollo.exe` currently exists on the machine.
/// Prevents Windows loopback TCP SYN-retry latency (~107 ms per timeout) when Apollo is not running at all.
#[cfg(windows)]
pub fn is_apollo_process_running() -> bool {
    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut std::ffi::c_void;
        fn Process32FirstW(snapshot: *mut std::ffi::c_void, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: *mut std::ffi::c_void, entry: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }

    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap.is_null() || snap as isize == INVALID_HANDLE_VALUE {
        return false;
    }
    let mut entry = ProcessEntry32W {
        dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
        cnt_usage: 0,
        th32_process_id: 0,
        th32_default_heap_id: 0,
        th32_module_id: 0,
        cnt_threads: 0,
        th32_parent_process_id: 0,
        pc_pri_class_base: 0,
        dw_flags: 0,
        sz_exe_file: [0u16; 260],
    };
    let mut found = false;
    if unsafe { Process32FirstW(snap, &mut entry) } != 0 {
        loop {
            let len = entry
                .sz_exe_file
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.sz_exe_file.len());
            let name = String::from_utf16_lossy(&entry.sz_exe_file[..len]);
            if name.eq_ignore_ascii_case("sunshine.exe") || name.eq_ignore_ascii_case("apollo.exe") {
                found = true;
                break;
            }
            if unsafe { Process32NextW(snap, &mut entry) } == 0 {
                break;
            }
        }
    }
    unsafe {
        let _ = CloseHandle(snap);
    }
    found
}

#[cfg(not(windows))]
pub fn is_apollo_process_running() -> bool {
    false
}

/// Parses Apollo/Sunshine `/serverinfo` GameStream XML into a three-valued `ProbeOutcome`.
/// - Any explicit busy indicator (`currentgame != 0` or `state` containing `_BUSY`) IMMEDIATELY
///   returns `Active`, even on a truncated/partial packet (fail-safe toward yielding to remote).
/// - `Idle` requires a COMPLETE response (`</root>` present, `status_code="200"` if present) AND
///   BOTH explicit idle fields (`<currentgame>0</currentgame>` and `<state>..._FREE</state>`).
/// - Any partial/truncated/unknown payload returns `Uncertain` so an active hold is never dropped.
pub fn parse_apollo_serverinfo_outcome(xml: &str) -> ProbeOutcome {
    let state = extract_xml_tag(xml, "state");
    let current_game = extract_xml_tag(xml, "currentgame");

    let state_str = state.unwrap_or_default();
    let game_str = current_game.unwrap_or_default();
    let game_active = current_game.is_some() && !game_str.is_empty() && game_str != "0";
    let state_busy = state.is_some() && state_str.to_ascii_uppercase().contains("_BUSY");

    if game_active || state_busy {
        return ProbeOutcome::Active(format!(
            "检测到猫猫连线远控活跃串流（state={}, currentgame={}），AeroDesk 已立即让手",
            if state_str.is_empty() { "busy" } else { state_str },
            if game_str.is_empty() { "active" } else { game_str }
        ));
    }

    let has_closing_root = xml.contains("</root>");
    let root_status_ok = match extract_root_status_code(xml) {
        Some(code) => code == "200",
        None => true,
    };
    let explicit_game_idle = current_game == Some("0");
    let explicit_state_idle = state.is_some_and(|s| {
        let up = s.to_ascii_uppercase();
        up.ends_with("_FREE") && !up.contains("BUSY")
    });

    if has_closing_root && root_status_ok && explicit_game_idle && explicit_state_idle {
        ProbeOutcome::Idle
    } else {
        ProbeOutcome::Uncertain
    }
}

fn extract_root_status_code(xml: &str) -> Option<&str> {
    let root_start = xml.find("<root")?;
    let root_end = xml[root_start..].find('>')? + root_start;
    let header = &xml[root_start..root_end];
    let attr = "status_code=\"";
    let val_start = header.find(attr)? + attr.len();
    let rest = &header[val_start..];
    let val_end = rest.find('"')?;
    Some(rest[..val_end].trim())
}

fn parse_http_serverinfo_response(raw: &str, io_incomplete: bool) -> ProbeOutcome {
    let Some(sep) = raw.find("\r\n\r\n") else {
        // Even without complete headers, fail-safe to Active if a busy XML tag is already visible.
        return match parse_apollo_serverinfo_outcome(raw) {
            ProbeOutcome::Active(reason) => ProbeOutcome::Active(reason),
            _ => ProbeOutcome::Uncertain,
        };
    };
    let headers = &raw[..sep];
    let body = &raw[sep + 4..];

    let status_line = headers.lines().next().unwrap_or_default().trim();
    let is_http_200 = status_line
        .split_whitespace()
        .nth(1)
        .is_some_and(|code| code == "200");

    let body_outcome = parse_apollo_serverinfo_outcome(body);
    if matches!(body_outcome, ProbeOutcome::Active(_)) && is_http_200 {
        return body_outcome;
    }

    if !is_http_200 || io_incomplete {
        return ProbeOutcome::Uncertain;
    }

    if let Some(expected_len) = extract_content_length(headers) {
        if body.len() < expected_len {
            return ProbeOutcome::Uncertain;
        }
    }

    body_outcome
}

fn extract_content_length(headers: &str) -> Option<usize> {
    for line in headers.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                return val.trim().parse::<usize>().ok();
            }
        }
    }
    None
}

/// Parses Apollo/Sunshine `/serverinfo` GameStream XML and returns `Some(reason)` ONLY when an
/// active remote streaming session is genuinely in progress (NEVER merely because the service is running).
pub fn parse_apollo_serverinfo_active(xml: &str) -> Option<String> {
    match parse_apollo_serverinfo_outcome(xml) {
        ProbeOutcome::Active(reason) => Some(reason),
        ProbeOutcome::Idle | ProbeOutcome::Uncertain => None,
    }
}

fn extract_xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let rest = &xml[start..];
    let end = rest.find(&close)?;
    Some(rest[..end].trim())
}

/// Probes a local GameStream `/serverinfo` endpoint with tight timeouts, distinguishing
/// confirmed `Active`, confirmed `Idle`, and transient `Uncertain` timeouts.
/// Runs strictly on a background poller thread (or synchronous daemon startup prime).
pub fn probe_apollo_serverinfo_outcome(addr: SocketAddr) -> ProbeOutcome {
    let mut stream = match TcpStream::connect_timeout(&addr, PROBE_CONNECT_TIMEOUT) {
        Ok(s) => s,
        Err(_) => return ProbeOutcome::Uncertain,
    };
    let _ = stream.set_read_timeout(Some(PROBE_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(PROBE_IO_TIMEOUT));
    let req = format!(
        "GET /serverinfo HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        addr
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return ProbeOutcome::Uncertain;
    }
    let mut buf = Vec::with_capacity(2048);
    let mut limited = stream.take(16 * 1024);
    let read_res = limited.read_to_end(&mut buf);
    if buf.is_empty() {
        return ProbeOutcome::Uncertain;
    }
    let text = String::from_utf8_lossy(&buf);
    parse_http_serverinfo_response(&text, read_res.is_err())
}

/// Convenience wrapper returning `Some(reason)` only on confirmed active streaming.
pub fn probe_apollo_serverinfo(addr: SocketAddr) -> Option<String> {
    match probe_apollo_serverinfo_outcome(addr) {
        ProbeOutcome::Active(reason) => Some(reason),
        ProbeOutcome::Idle | ProbeOutcome::Uncertain => None,
    }
}

/// Checks whether the optional Windows named event `Local\CatLink.RemoteSession.Active` currently exists
/// and is signaled (microsecond zero-network path when CatLink signals active remote sessions).
#[cfg(windows)]
pub fn probe_named_remote_event(event_name: &str) -> Option<String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_OBJECT_0: u32 = 0;

    extern "system" {
        fn OpenEventW(desired_access: u32, inherit: i32, name: *const u16) -> *mut std::ffi::c_void;
        fn WaitForSingleObject(handle: *mut std::ffi::c_void, millis: u32) -> u32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }

    let wide: Vec<u16> = OsStr::new(event_name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe { OpenEventW(SYNCHRONIZE, 0, wide.as_ptr()) };
    if handle.is_null() {
        return None;
    }
    let signaled = unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0;
    unsafe {
        let _ = CloseHandle(handle);
    }
    signaled.then(|| "检测到猫猫连线远控活跃信号，AeroDesk 已立即让手".to_string())
}

#[cfg(not(windows))]
pub fn probe_named_remote_event(_event_name: &str) -> Option<String> {
    None
}

/// Lock-free hot-path guard ensuring remote control (e.g. CatLink/Apollo) always sits below and
/// takes strict priority over AeroDesk automation.
pub struct RemoteControlGuard {
    explicit_hold: AtomicBool,
    probe_active: AtomicBool,
    consecutive_idle: AtomicU8,
    reason: Mutex<Option<String>>,
    stop_flag: Arc<AtomicBool>,
    poller: Mutex<Option<JoinHandle<()>>>,
}

impl Default for RemoteControlGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteControlGuard {
    pub fn new() -> Self {
        Self {
            explicit_hold: AtomicBool::new(false),
            probe_active: AtomicBool::new(false),
            consecutive_idle: AtomicU8::new(0),
            reason: Mutex::new(None),
            stop_flag: Arc::new(AtomicBool::new(false)),
            poller: Mutex::new(None),
        }
    }

    /// O(1) lock-free check safe to call on every RPC hot path (~5 ns).
    pub fn is_active(&self) -> bool {
        self.explicit_hold.load(Ordering::Acquire) || self.probe_active.load(Ordering::Acquire)
    }

    pub fn active_reason(&self) -> Option<String> {
        if !self.is_active() {
            return None;
        }
        self.reason
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .or_else(|| Some("远控会话正在接管桌面，AeroDesk 已让手".into()))
    }

    /// Explicit handshake hold (e.g. from `ControlAction::RemoteHold` / `RemoteRelease`).
    /// Returns `(became_active, became_inactive)`.
    pub fn set_explicit_hold(&self, active: bool, note: Option<String>) -> (bool, bool) {
        let was_active = self.is_active();
        self.explicit_hold.store(active, Ordering::Release);
        if active {
            if let Ok(mut guard) = self.reason.lock() {
                *guard = note.or_else(|| Some("远控会话已声明接管桌面，AeroDesk 已让手".into()));
            }
        } else if !self.probe_active.load(Ordering::Acquire) {
            if let Ok(mut guard) = self.reason.lock() {
                *guard = None;
            }
        }
        let now_active = self.is_active();
        (!was_active && now_active, was_active && !now_active)
    }

    /// Updates background probe status with hysteresis:
    /// - `Active(reason)` engages immediately (0-sample delay) and resets idle counter.
    /// - `Uncertain` (transient timeout/half-read) resets idle counter and preserves active hold.
    /// - `Idle` releases `probe_active` only after `IDLE_CONFIRM_SAMPLES` consecutive explicit-idle samples.
    /// Returns `(became_active, became_inactive)`.
    pub fn apply_probe_outcome(&self, outcome: ProbeOutcome) -> (bool, bool) {
        let was_active = self.is_active();
        match outcome {
            ProbeOutcome::Active(reason) => {
                self.consecutive_idle.store(0, Ordering::Release);
                self.probe_active.store(true, Ordering::Release);
                if let Ok(mut guard) = self.reason.lock() {
                    *guard = Some(reason);
                }
            }
            ProbeOutcome::Uncertain => {
                // Never drop an active remote hold on a single timeout or transient read hiccup.
                self.consecutive_idle.store(0, Ordering::Release);
            }
            ProbeOutcome::Idle => {
                if self.probe_active.load(Ordering::Acquire) {
                    let count = self.consecutive_idle.fetch_add(1, Ordering::AcqRel).saturating_add(1);
                    if count >= IDLE_CONFIRM_SAMPLES {
                        self.probe_active.store(false, Ordering::Release);
                        self.consecutive_idle.store(0, Ordering::Release);
                        if !self.explicit_hold.load(Ordering::Acquire) {
                            if let Ok(mut guard) = self.reason.lock() {
                                *guard = None;
                            }
                        }
                    }
                } else {
                    self.consecutive_idle.store(0, Ordering::Release);
                }
            }
        }
        let now_active = self.is_active();
        (!was_active && now_active, was_active && !now_active)
    }

    /// Immediate single-step probe update helper for deterministic tests.
    pub fn update_probe_state(&self, active_reason: Option<String>) -> (bool, bool) {
        match active_reason {
            Some(reason) => self.apply_probe_outcome(ProbeOutcome::Active(reason)),
            None => {
                // Apply enough idle samples to clear deterministically when callers explicitly set None.
                let mut became_inactive = false;
                for _ in 0..IDLE_CONFIRM_SAMPLES {
                    let (_, bi) = self.apply_probe_outcome(ProbeOutcome::Idle);
                    became_inactive |= bi;
                }
                (false, became_inactive)
            }
        }
    }

    fn sample_once(
        apollo_addr: Option<SocketAddr>,
        event_names: &[String],
        require_apollo_process: bool,
    ) -> ProbeOutcome {
        if let Some(reason) = event_names.iter().find_map(|name| probe_named_remote_event(name)) {
            return ProbeOutcome::Active(reason);
        }
        let Some(addr) = apollo_addr else {
            return ProbeOutcome::Idle;
        };
        if require_apollo_process && !is_apollo_process_running() {
            return ProbeOutcome::Idle;
        }
        probe_apollo_serverinfo_outcome(addr)
    }

    /// Starts the low-overhead background poller thread after performing ONE synchronous initial
    /// startup probe so an already-active remote session blocks AI BEFORE the daemon serves its
    /// first request (zero-TCP `<1 ms` fast path when Apollo is not running).
    /// Invokes `on_transition(is_now_active, reason)` ONLY on rising/falling edges.
    pub fn start_background_poller(
        self: &Arc<Self>,
        apollo_addr: Option<SocketAddr>,
        event_names: Vec<String>,
        require_apollo_process: bool,
        interval: Duration,
        on_transition: Arc<dyn Fn(bool, Option<String>) + Send + Sync>,
    ) {
        let mut slot = self.poller.lock().expect("remote poller lock poisoned");
        if slot.is_some() {
            return;
        }

        // Synchronous initial startup check before accepting desktop claims.
        let initial = Self::sample_once(apollo_addr, &event_names, require_apollo_process);
        let initial_reason = match &initial {
            ProbeOutcome::Active(r) => Some(r.clone()),
            _ => None,
        };
        let (initial_active, _) = self.apply_probe_outcome(initial);
        if initial_active {
            on_transition(true, initial_reason);
        }

        let guard = Arc::clone(self);
        let stop = Arc::clone(&self.stop_flag);
        stop.store(false, Ordering::Release);
        let poll_interval = if interval.is_zero() {
            DEFAULT_POLL_INTERVAL
        } else {
            interval
        };

        let handle = thread::Builder::new()
            .name("aerodesk-remote-probe".into())
            .spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    // Sleep first since initial startup probe already ran synchronously.
                    let slice = Duration::from_millis(25);
                    let mut slept = Duration::ZERO;
                    while slept < poll_interval && !stop.load(Ordering::Acquire) {
                        let step = (poll_interval - slept).min(slice);
                        thread::sleep(step);
                        slept += step;
                    }
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let outcome = Self::sample_once(apollo_addr, &event_names, require_apollo_process);
                    let reason_clone = match &outcome {
                        ProbeOutcome::Active(r) => Some(r.clone()),
                        _ => None,
                    };
                    let (became_active, became_inactive) = guard.apply_probe_outcome(outcome);
                    if became_active {
                        on_transition(true, reason_clone);
                    } else if became_inactive {
                        on_transition(false, None);
                    }
                }
            })
            .ok();
        *slot = handle;
    }

    pub fn stop_background_poller(&self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Ok(mut slot) = self.poller.lock() {
            if let Some(handle) = slot.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for RemoteControlGuard {
    fn drop(&mut self) {
        self.stop_background_poller();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn apollo_xml_distinguishes_idle_warmup_from_active_remote_stream() {
        let idle_xml = "<root status_code=\"200\"><state>SUNSHINE_SERVER_FREE</state><currentgame>0</currentgame></root>";
        assert!(
            parse_apollo_serverinfo_active(idle_xml).is_none(),
            "idle/warmup Apollo service MUST NOT be treated as active remote control"
        );

        let active_game_xml = "<root status_code=\"200\"><state>SUNSHINE_SERVER_FREE</state><currentgame>881448767</currentgame></root>";
        assert!(parse_apollo_serverinfo_active(active_game_xml).is_some());

        let busy_state_xml = "<root status_code=\"200\"><state>SUNSHINE_SERVER_BUSY</state><currentgame>0</currentgame></root>";
        assert!(parse_apollo_serverinfo_active(busy_state_xml).is_some());
    }

    #[test]
    fn background_poller_detects_mock_apollo_serverinfo_and_triggers_transitions() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let active_flag = Arc::new(AtomicBool::new(true));
        let server_flag = Arc::clone(&active_flag);
        let server_stop = Arc::new(AtomicBool::new(false));
        let server_stop_clone = Arc::clone(&server_stop);

        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            while !server_stop_clone.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut sock, _)) => {
                        let mut buf = [0u8; 512];
                        let _ = sock.read(&mut buf);
                        let body = if server_flag.load(Ordering::Acquire) {
                            "<root status_code=\"200\"><state>SUNSHINE_SERVER_BUSY</state><currentgame>12345</currentgame></root>"
                        } else {
                            "<root status_code=\"200\"><state>SUNSHINE_SERVER_FREE</state><currentgame>0</currentgame></root>"
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let guard = Arc::new(RemoteControlGuard::new());
        let transitions = Arc::new(Mutex::new(Vec::<bool>::new()));
        let t_clone = Arc::clone(&transitions);
        guard.start_background_poller(
            Some(addr),
            Vec::new(),
            false,
            Duration::from_millis(30),
            Arc::new(move |is_active, _| {
                t_clone.lock().unwrap().push(is_active);
            }),
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !guard.is_active() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(guard.is_active());

        // Flip mock server back to idle warmup (service still alive, stream ended)
        active_flag.store(false, Ordering::Release);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while guard.is_active() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(!guard.is_active());

        guard.stop_background_poller();
        server_stop.store(true, Ordering::Release);
        let _ = server.join();

        let seq = transitions.lock().unwrap();
        assert_eq!(&*seq, &[true, false]);
    }

    #[test]
    fn hysteresis_keeps_active_hold_across_uncertain_timeout_and_single_idle() {
        let guard = RemoteControlGuard::new();
        assert_eq!(
            guard.apply_probe_outcome(ProbeOutcome::Active("streaming".into())),
            (true, false)
        );
        assert!(guard.is_active());

        // Single timeout / uncertain sample MUST NOT drop active remote hold
        assert_eq!(guard.apply_probe_outcome(ProbeOutcome::Uncertain), (false, false));
        assert!(guard.is_active());

        // First explicit Idle sample does not release yet (hysteresis = 2)
        assert_eq!(guard.apply_probe_outcome(ProbeOutcome::Idle), (false, false));
        assert!(guard.is_active());

        // Uncertain sample resets consecutive idle counter
        assert_eq!(guard.apply_probe_outcome(ProbeOutcome::Uncertain), (false, false));
        assert!(guard.is_active());
        assert_eq!(guard.apply_probe_outcome(ProbeOutcome::Idle), (false, false));
        assert!(guard.is_active());

        // Second consecutive explicit Idle cleanly releases hold
        assert_eq!(guard.apply_probe_outcome(ProbeOutcome::Idle), (false, true));
        assert!(!guard.is_active());
    }

    #[test]
    fn truncated_partial_or_non_200_serverinfo_is_never_treated_as_idle() {
        // Partial packet with only <currentgame>0</currentgame> or only FREE state MUST be Uncertain
        assert_eq!(
            parse_apollo_serverinfo_outcome("<root status_code=\"200\"><currentgame>0</currentgame>"),
            ProbeOutcome::Uncertain
        );
        assert_eq!(
            parse_apollo_serverinfo_outcome("<root status_code=\"200\"><state>SUNSHINE_SERVER_FREE</state>"),
            ProbeOutcome::Uncertain
        );
        // Truncated before </root> even with both idle fields MUST be Uncertain
        assert_eq!(
            parse_apollo_serverinfo_outcome(
                "<root status_code=\"200\"><state>SUNSHINE_SERVER_FREE</state><currentgame>0</currentgame>"
            ),
            ProbeOutcome::Uncertain
        );
        // Non-200 XML status_code MUST be Uncertain
        assert_eq!(
            parse_apollo_serverinfo_outcome(
                "<root status_code=\"500\"><state>SUNSHINE_SERVER_FREE</state><currentgame>0</currentgame></root>"
            ),
            ProbeOutcome::Uncertain
        );
        // Partial packet with explicit BUSY MUST still fail-safe to Active
        assert!(matches!(
            parse_apollo_serverinfo_outcome("<root status_code=\"200\"><state>SUNSHINE_SERVER_BUSY</state>"),
            ProbeOutcome::Active(_)
        ));

        // Mock HTTP 500 server returning idle XML MUST be Uncertain
        let listener_500 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr_500 = listener_500.local_addr().unwrap();
        let t500 = thread::spawn(move || {
            if let Ok((mut sock, _)) = listener_500.accept() {
                let mut req = [0u8; 256];
                let _ = sock.read(&mut req);
                let body = "<root status_code=\"200\"><state>SUNSHINE_SERVER_FREE</state><currentgame>0</currentgame></root>";
                let resp = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes());
            }
        });
        assert_eq!(probe_apollo_serverinfo_outcome(addr_500), ProbeOutcome::Uncertain);
        let _ = t500.join();

        // Mock HTTP 200 server disconnecting mid-body (short Content-Length) MUST be Uncertain
        let listener_cut = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr_cut = listener_cut.local_addr().unwrap();
        let tcut = thread::spawn(move || {
            if let Ok((mut sock, _)) = listener_cut.accept() {
                let mut req = [0u8; 256];
                let _ = sock.read(&mut req);
                let partial = "<root status_code=\"200\"><state>SUNSHINE_SERVER_FREE</state><currentgame>0</currentgame>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    partial.len() + 64,
                    partial
                );
                let _ = sock.write_all(resp.as_bytes());
            }
        });
        assert_eq!(probe_apollo_serverinfo_outcome(addr_cut), ProbeOutcome::Uncertain);
        let _ = tcut.join();
    }
}
