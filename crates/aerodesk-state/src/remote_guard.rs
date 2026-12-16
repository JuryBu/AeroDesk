use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Named Windows events that CatLink remote host (Session 0 service or Session 1 tray UI)
/// can signal for microsecond zero-network handoff.
pub const CATLINK_REMOTE_GLOBAL_EVENT_NAME: &str = r"Global\CatLink.RemoteSession.Active";
pub const CATLINK_REMOTE_LOCAL_EVENT_NAME: &str = r"Local\CatLink.RemoteSession.Active";

/// Environment toggle controlling on-demand remote host process detection (`sunshine.exe` / `apollo.exe`).
/// Enabled by default (`true`) because on-demand Apollo hosts spawn only during active remote sessions
/// and exit within seconds on disconnect. Set to `0`/`false`/`off` on machines running an always-on
/// Sunshine service so AeroDesk relies exclusively on named events and `remote_hold`.
pub const REMOTE_PROCESS_HOLD_ENV: &str = "AERODESK_REMOTE_PROCESS_HOLD";

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Consecutive explicit-idle probe samples required before releasing an active remote-control hold.
/// Prevents transient single-sample glitches or brief stream restarts from flashing AI back in.
const IDLE_CONFIRM_SAMPLES: u8 = 2;

/// Three-valued result of a single background remote-control probe sample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// Confirmed active remote-control signal or on-demand remote host process.
    Active(String),
    /// Confirmed idle (no active remote signal or on-demand host process).
    Idle,
    /// Transient uncertainty; preserves current active hold without dropping it.
    Uncertain,
}

/// Parses `AERODESK_REMOTE_PROCESS_HOLD` (defaults to `true` when unset or unrecognized).
pub fn parse_process_hold_env(raw: Option<&str>) -> bool {
    match raw.map(str::trim) {
        Some(v)
            if v.eq_ignore_ascii_case("0")
                || v.eq_ignore_ascii_case("false")
                || v.eq_ignore_ascii_case("off")
                || v.eq_ignore_ascii_case("no") =>
        {
            false
        }
        _ => true,
    }
}

pub fn process_hold_enabled_from_env() -> bool {
    let val = std::env::var(REMOTE_PROCESS_HOLD_ENV).ok();
    parse_process_hold_env(val.as_deref())
}

/// Lightweight (<1 ms) check returning the matching on-demand remote host process name
/// (`sunshine.exe` or `apollo.exe`) when currently running on the machine.
///
/// NOTE: Plaintext HTTP `127.0.0.1:47989/serverinfo` MUST NOT be used to infer idle/busy state:
/// Apollo v0.4.6 isolates HTTP vs mTLS HTTPS `/serverinfo` at compile time (`nvhttp.cpp`),
/// causing plaintext HTTP `/serverinfo` to always report `<currentgame>0</currentgame>` and
/// `SUNSHINE_SERVER_FREE` even during live remote streaming.
#[cfg(windows)]
pub fn detect_apollo_process_name() -> Option<&'static str> {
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
        return None;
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
    let mut found = None;
    if unsafe { Process32FirstW(snap, &mut entry) } != 0 {
        loop {
            let len = entry
                .sz_exe_file
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.sz_exe_file.len());
            let name = String::from_utf16_lossy(&entry.sz_exe_file[..len]);
            if name.eq_ignore_ascii_case("sunshine.exe") {
                found = Some("sunshine.exe");
                break;
            }
            if name.eq_ignore_ascii_case("apollo.exe") {
                found = Some("apollo.exe");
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
pub fn detect_apollo_process_name() -> Option<&'static str> {
    None
}

pub fn is_apollo_process_running() -> bool {
    detect_apollo_process_name().is_some()
}

/// Checks whether a Windows named event currently exists and is signaled
/// (microsecond zero-network path when CatLink signals active remote sessions).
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
    explicit_reason: Mutex<Option<String>>,
    probe_reason: Mutex<Option<String>>,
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
            explicit_reason: Mutex::new(None),
            probe_reason: Mutex::new(None),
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
        if self.explicit_hold.load(Ordering::Acquire) {
            if let Some(reason) = self.explicit_reason.lock().ok().and_then(|g| g.clone()) {
                return Some(reason);
            }
        }
        if self.probe_active.load(Ordering::Acquire) {
            if let Some(reason) = self.probe_reason.lock().ok().and_then(|g| g.clone()) {
                return Some(reason);
            }
        }
        Some("远控会话正在接管桌面，AeroDesk 已让手".into())
    }

    /// Explicit handshake hold (e.g. from `ControlAction::RemoteHold` / `RemoteRelease`).
    /// Returns `(became_active, became_inactive)`.
    pub fn set_explicit_hold(&self, active: bool, note: Option<String>) -> (bool, bool) {
        let was_active = self.is_active();
        if active {
            if let Ok(mut guard) = self.explicit_reason.lock() {
                *guard = note.or_else(|| Some("远控会话已声明接管桌面，AeroDesk 已让手".into()));
            }
        } else if let Ok(mut guard) = self.explicit_reason.lock() {
            *guard = None;
        }
        self.explicit_hold.store(active, Ordering::Release);
        let now_active = self.is_active();
        (!was_active && now_active, was_active && !now_active)
    }

    /// Updates background probe status with hysteresis:
    /// - `Active(reason)` engages immediately (0-sample delay) and resets idle counter.
    /// - `Uncertain` resets idle counter and preserves active hold.
    /// - `Idle` releases `probe_active` only after `IDLE_CONFIRM_SAMPLES` consecutive explicit-idle samples.
    /// Returns `(became_active, became_inactive)`.
    pub fn apply_probe_outcome(&self, outcome: ProbeOutcome) -> (bool, bool) {
        let was_active = self.is_active();
        match outcome {
            ProbeOutcome::Active(reason) => {
                self.consecutive_idle.store(0, Ordering::Release);
                if let Ok(mut guard) = self.probe_reason.lock() {
                    *guard = Some(reason);
                }
                self.probe_active.store(true, Ordering::Release);
            }
            ProbeOutcome::Uncertain => {
                self.consecutive_idle.store(0, Ordering::Release);
            }
            ProbeOutcome::Idle => {
                if self.probe_active.load(Ordering::Acquire) {
                    let count = self
                        .consecutive_idle
                        .fetch_add(1, Ordering::AcqRel)
                        .saturating_add(1);
                    if count >= IDLE_CONFIRM_SAMPLES {
                        self.probe_active.store(false, Ordering::Release);
                        self.consecutive_idle.store(0, Ordering::Release);
                        if let Ok(mut guard) = self.probe_reason.lock() {
                            *guard = None;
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
                let mut became_inactive = false;
                for _ in 0..IDLE_CONFIRM_SAMPLES {
                    let (_, bi) = self.apply_probe_outcome(ProbeOutcome::Idle);
                    became_inactive |= bi;
                }
                (false, became_inactive)
            }
        }
    }

    fn sample_default(event_names: &[String], hold_on_apollo_process: bool) -> ProbeOutcome {
        if let Some(reason) = event_names
            .iter()
            .find_map(|name| probe_named_remote_event(name))
        {
            return ProbeOutcome::Active(reason);
        }
        if hold_on_apollo_process {
            if let Some(proc_name) = detect_apollo_process_name() {
                return ProbeOutcome::Active(format!(
                    "检测到本机按需远控宿主进程（{proc_name}）正在运行，AeroDesk 已立即让手"
                ));
            }
        }
        ProbeOutcome::Idle
    }

    /// Starts the low-overhead background poller thread after performing ONE synchronous initial
    /// startup probe so an already-active remote session blocks AI BEFORE the daemon serves its
    /// first request.
    /// Invokes `on_transition(is_now_active, reason)` ONLY on rising/falling edges.
    pub fn start_background_poller(
        self: &Arc<Self>,
        event_names: Vec<String>,
        hold_on_apollo_process: bool,
        interval: Duration,
        on_transition: Arc<dyn Fn(bool, Option<String>) + Send + Sync>,
    ) {
        let sampler: Arc<dyn Fn() -> ProbeOutcome + Send + Sync> =
            Arc::new(move || Self::sample_default(&event_names, hold_on_apollo_process));
        self.start_background_poller_with_sampler(sampler, interval, on_transition);
    }

    pub fn start_background_poller_with_sampler(
        self: &Arc<Self>,
        sampler: Arc<dyn Fn() -> ProbeOutcome + Send + Sync>,
        interval: Duration,
        on_transition: Arc<dyn Fn(bool, Option<String>) + Send + Sync>,
    ) {
        let mut slot = self.poller.lock().expect("remote poller lock poisoned");
        if slot.is_some() {
            return;
        }

        // Synchronous initial startup check before accepting desktop claims.
        let initial = sampler();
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
                    let outcome = sampler();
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

    #[test]
    fn process_hold_env_defaults_enabled_and_honors_explicit_disable() {
        assert!(parse_process_hold_env(None));
        assert!(parse_process_hold_env(Some("")));
        assert!(parse_process_hold_env(Some("1")));
        assert!(parse_process_hold_env(Some("true")));
        assert!(!parse_process_hold_env(Some("0")));
        assert!(!parse_process_hold_env(Some("false")));
        assert!(!parse_process_hold_env(Some("OFF")));
        assert!(!parse_process_hold_env(Some(" no ")));
    }

    #[test]
    fn background_poller_engages_immediately_and_releases_after_hysteresis() {
        let active_flag = Arc::new(AtomicBool::new(true));
        let sampler_flag = Arc::clone(&active_flag);

        let guard = Arc::new(RemoteControlGuard::new());
        let transitions = Arc::new(Mutex::new(Vec::<bool>::new()));
        let t_clone = Arc::clone(&transitions);

        guard.start_background_poller_with_sampler(
            Arc::new(move || {
                if sampler_flag.load(Ordering::Acquire) {
                    ProbeOutcome::Active("检测到按需远控宿主进程（sunshine.exe）正在运行".into())
                } else {
                    ProbeOutcome::Idle
                }
            }),
            Duration::from_millis(20),
            Arc::new(move |is_active, _| {
                t_clone.lock().unwrap().push(is_active);
            }),
        );

        // Synchronous initial probe MUST engage immediately before any RPC is served.
        assert!(guard.is_active());

        // Simulate on-demand Apollo host exiting cleanly after remote disconnect.
        active_flag.store(false, Ordering::Release);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while guard.is_active() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(!guard.is_active());

        guard.stop_background_poller();
        let seq = transitions.lock().unwrap();
        assert_eq!(&*seq, &[true, false]);
    }

    #[test]
    fn hysteresis_keeps_active_hold_across_uncertain_and_single_idle() {
        let guard = RemoteControlGuard::new();
        assert_eq!(
            guard.apply_probe_outcome(ProbeOutcome::Active("remote host active".into())),
            (true, false)
        );
        assert!(guard.is_active());

        // Uncertain sample MUST NOT drop active remote hold
        assert_eq!(
            guard.apply_probe_outcome(ProbeOutcome::Uncertain),
            (false, false)
        );
        assert!(guard.is_active());

        // First explicit Idle sample does not release yet (hysteresis = 2)
        assert_eq!(
            guard.apply_probe_outcome(ProbeOutcome::Idle),
            (false, false)
        );
        assert!(guard.is_active());

        // Uncertain sample resets consecutive idle counter
        assert_eq!(
            guard.apply_probe_outcome(ProbeOutcome::Uncertain),
            (false, false)
        );
        assert!(guard.is_active());
        assert_eq!(
            guard.apply_probe_outcome(ProbeOutcome::Idle),
            (false, false)
        );
        assert!(guard.is_active());

        // Second consecutive explicit Idle cleanly releases hold
        assert_eq!(guard.apply_probe_outcome(ProbeOutcome::Idle), (false, true));
        assert!(!guard.is_active());
    }

    #[test]
    fn explicit_hold_blocks_probe_release_until_explicit_release() {
        let guard = RemoteControlGuard::new();
        assert_eq!(
            guard.set_explicit_hold(true, Some("control hold".into())),
            (true, false)
        );
        assert_eq!(
            guard.apply_probe_outcome(ProbeOutcome::Active("process active".into())),
            (false, false)
        );
        // Process exits twice -> probe clears, explicit hold and its reason remain intact
        assert_eq!(guard.apply_probe_outcome(ProbeOutcome::Idle), (false, false));
        assert_eq!(guard.apply_probe_outcome(ProbeOutcome::Idle), (false, false));
        assert!(guard.is_active());
        assert_eq!(guard.active_reason().as_deref(), Some("control hold"));

        assert_eq!(guard.set_explicit_hold(false, None), (false, true));
        assert!(!guard.is_active());
    }

    #[cfg(windows)]
    #[test]
    fn named_windows_event_triggers_and_clears_remote_probe() {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;

        extern "system" {
            fn CreateEventW(
                attrs: *mut std::ffi::c_void,
                manual_reset: i32,
                initial_state: i32,
                name: *const u16,
            ) -> *mut std::ffi::c_void;
            fn SetEvent(handle: *mut std::ffi::c_void) -> i32;
            fn ResetEvent(handle: *mut std::ffi::c_void) -> i32;
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }

        let name = format!(
            "Local\\AeroDesk.TestRemoteEvent.{}",
            std::process::id()
        );
        let wide: Vec<u16> = OsStr::new(&name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, wide.as_ptr()) };
        assert!(!handle.is_null());

        assert!(probe_named_remote_event(&name).is_none());
        assert_ne!(unsafe { SetEvent(handle) }, 0);
        assert!(probe_named_remote_event(&name).is_some());
        assert_ne!(unsafe { ResetEvent(handle) }, 0);
        assert!(probe_named_remote_event(&name).is_none());

        unsafe {
            let _ = CloseHandle(handle);
        }
    }
}
