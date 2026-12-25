use crate::identity::{owned, raw};
use std::cell::OnceCell;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::mem::{size_of, take};
use std::os::windows::io::OwnedHandle;
use std::ptr::eq;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{w, Error as WinError, PCWSTR};
use windows::Win32::Foundation::{
    HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::StationsAndDesktops::{
    GetThreadDesktop, GetUserObjectInformationW, HDESK, UOI_IO,
};
use windows::Win32::System::Threading::{CreateEventW, GetCurrentThreadId, SetEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetLastInputInfo, RegisterHotKey, SendInput, UnregisterHotKey,
    HOT_KEY_MODIFIERS, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, LASTINPUTINFO, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
    VIRTUAL_KEY, VK_CONTROL, VK_ESCAPE, VK_F1, VK_LWIN, VK_MENU, VK_PAUSE, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Input::{
    GetRawInputData, GetRegisteredRawInputDevices, RegisterRawInputDevices, HRAWINPUT, RAWINPUT,
    RAWINPUTDEVICE, RAWINPUTDEVICE_FLAGS, RAWINPUTHEADER, RAWKEYBOARD, RAWMOUSE, RIDEV_INPUTSINK,
    RIDEV_REMOVE, RID_INPUT, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    MsgWaitForMultipleObjectsEx, PeekMessageW, RegisterClassW, SetWindowsHookExW,
    UnhookWindowsHookEx, UnregisterClassW, HC_ACTION, HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT,
    LLKHF_INJECTED, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, MWMO_INPUTAVAILABLE, PM_REMOVE,
    QS_ALLINPUT, WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOW_EX_STYLE, WINDOW_STYLE, WM_HOTKEY, WM_INPUT,
    WM_MOUSEMOVE, WM_NCDESTROY, WM_QUIT, WNDCLASSW,
};

mod cause;
mod gestures;
mod pump;
pub(crate) use cause::StopCause;
pub(crate) use gestures::{gesture, Gesture};
use pump::{run_message_pump, Channel, Fault};

use aerodesk_protocol::DEFAULT_EMERGENCY_HOTKEY as DEFAULT_HOTKEY;
const HOTKEY_ID: i32 = 1;
const RAW_WINDOW_CLASS: PCWSTR = w!("AeroDesk.InputMonitor");
const HID_GENERIC: u16 = 1;
const INPUT_USAGES: [u16; 2] = [2, 6];
const RAW_DEVICE_SIZE: u32 = size_of::<RAWINPUTDEVICE>() as u32;
const WAIT_MS: u32 = 40;
const YIELD_MS: u64 = 80;
const START_TIMEOUT: Duration = Duration::from_secs(2);

static ACTIVE: Mutex<Weak<Monitor>> = Mutex::new(Weak::new());

pub(crate) fn input_settled() -> bool {
    let Ok(active) = ACTIVE.try_lock() else {
        return false;
    };
    active
        .upgrade()
        .is_none_or(|monitor| monitor.writer.try_lock().is_ok())
}

thread_local! {
    static CALLBACK_MONITOR: OnceCell<Arc<Monitor>> = const { OnceCell::new() };
    static LAST_POINTER: std::cell::Cell<Option<[i32; 2]>> = const { std::cell::Cell::new(None) };
}

struct Monitor {
    cancel: Arc<AtomicBool>,
    notify: Box<dyn Fn(StopCause) + Send + Sync>,
    quit: OwnedHandle,
    stopped: AtomicBool,
    ready: AtomicBool,
    marker: usize,
    emergency: Hotkey,
    any_input: bool,
    started: Instant,
    pulses: [AtomicU64; 2],
    hooks_live: AtomicBool,
    yield_until: AtomicU64,
    writer: Mutex<()>,
}

impl Monitor {
    fn wake_threads(&self) {
        unsafe {
            let _ = SetEvent(raw(&self.quit));
        }
    }

    fn interrupt(&self, cause: StopCause) {
        if !accepts_interrupt(self.any_input, cause) {
            if matches!(cause, StopCause::KeyboardHook | StopCause::MouseHook) {
                self.yield_until
                    .store(self.elapsed_ms() + YIELD_MS, Ordering::Release);
            }
            return;
        }
        if !self.cancel.swap(true, Ordering::AcqRel) {
            (self.notify)(cause);
        }
        self.wake_threads();
    }

    fn stop(&self) {
        self.stop_with(StopCause::MonitorFault);
    }

    fn stop_with(&self, cause: StopCause) {
        self.stopped.store(true, Ordering::Release);
        if !self.cancel.swap(true, Ordering::AcqRel) && self.ready.load(Ordering::Acquire) {
            (self.notify)(cause);
        }
        self.wake_threads();
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire) || self.cancel.load(Ordering::Acquire)
    }

    fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn yield_to_input(&self) -> bool {
        let started = self.elapsed_ms();
        while self.elapsed_ms() < self.yield_until.load(Ordering::Acquire) {
            if self.stopped() || self.elapsed_ms().saturating_sub(started) >= 500 {
                return false;
            }
            thread::sleep(Duration::from_millis(4));
        }
        !self.stopped()
    }

    fn check(&self) -> Result<(), String> {
        if !self.ready.load(Ordering::Acquire) {
            return Err("键鼠接管监视尚未就绪".into());
        }
        if self.stopped() {
            return Err("本次桌面输入已停止".into());
        }
        if !self.yield_to_input() {
            return Err("busy:正在手动使用键鼠，先让出当前动作，请重新观察目标".into());
        }
        self.check_pulses(self.elapsed_ms())
    }
}

pub struct InputGuard {
    monitor: Arc<Monitor>,
    threads: Vec<JoinHandle<()>>,
}

impl InputGuard {
    pub(crate) fn while_quiet(&self, commit: impl FnOnce() -> bool) -> bool {
        let Ok(_writer) = self.monitor.writer.try_lock() else {
            return false;
        };
        self.monitor.can_write() && commit()
    }

    pub fn start(
        cancel: Arc<AtomicBool>,
        takeover: Takeover,
        approved_stamp: Option<u32>,
        notify: impl Fn(StopCause) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let hotkey = takeover.hotkey;
        let any_input = takeover.any_input;
        if cancel.load(Ordering::Acquire) {
            return Err("本次桌面操控已取消".into());
        }
        let monitor = {
            let mut active = ACTIVE.lock().map_err(|_| "无法读取键鼠监视占用")?;
            if active.upgrade().is_some() {
                return Err("上一次键鼠接管监视或输入尚未退出".into());
            }
            let monitor = Arc::new(Monitor {
                cancel,
                notify: Box::new(notify),
                quit: unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                    .and_then(owned)
                    .map_err(|error| format!("无法创建监听退出事件：{error}"))?,
                stopped: AtomicBool::new(false),
                ready: AtomicBool::new(false),
                marker: next_marker(),
                emergency: hotkey,
                any_input,
                started: Instant::now(),
                pulses: [AtomicU64::new(0), AtomicU64::new(0)],
                hooks_live: AtomicBool::new(false),
                yield_until: AtomicU64::new(0),
                writer: Mutex::new(()),
            });
            *active = Arc::downgrade(&monitor);
            monitor
        };
        let mut guard = Self {
            monitor,
            threads: Vec::with_capacity(2),
        };
        let mut pending = Vec::with_capacity(2);
        let baseline = takeover.input_stamp(last_input_stamp)?;
        if let Some(baseline) = baseline {
            if let Some(approved) = approved_stamp.filter(|approved| *approved != baseline) {
                guard.monitor.interrupt(StopCause::StartupStamp(
                    baseline.wrapping_sub(approved) as i32
                ));
                return Err("确认后又检测到键鼠操作，本次不接管".into());
            }
            let (hooks, hooks_ready) = spawn_monitor(
                &guard.monitor,
                "aerodesk-input-hooks",
                Channel::Hooks,
                Hooks::install,
                |_| true,
            )?;
            guard.threads.push(hooks);
            pending.push(hooks_ready);
        }
        let (raw, raw_ready) = spawn_monitor(
            &guard.monitor,
            "aerodesk-input-raw",
            Channel::Raw,
            move || RawMonitor::install(hotkey, any_input),
            RawMonitor::registered,
        )?;
        guard.threads.push(raw);
        let deadline = Instant::now() + START_TIMEOUT;
        pending.push(raw_ready);
        for readiness in pending {
            readiness
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|error| format!("键鼠接管监视未能启动：{error}"))??;
        }
        if let Some(baseline) = baseline {
            let observed = last_input_stamp()?;
            if observed != baseline {
                guard.monitor.interrupt(StopCause::StartupStamp(
                    observed.wrapping_sub(baseline) as i32
                ));
                return Err("启动键鼠监视时检测到其它输入，本次不接管".into());
            }
        } else if hotkey.pressed() {
            guard.monitor.interrupt(StopCause::Emergency);
            return Err("启动时已按下接管快捷键".into());
        }
        guard.monitor.ready.store(true, Ordering::Release);
        guard.monitor.check()?;
        Ok(guard)
    }

    pub(crate) fn watch_after_approval(&mut self) -> Result<(), String> {
        if self.monitor.any_input {
            return self.monitor.check();
        }
        let (hooks, ready) = spawn_monitor(
            &self.monitor,
            "aerodesk-input-yield",
            Channel::Hooks,
            Hooks::install,
            |_| true,
        )?;
        self.threads.push(hooks);
        ready
            .recv_timeout(START_TIMEOUT)
            .map_err(|error| format!("输入让行监视未能启动：{error}"))??;
        self.monitor.check()
    }
}

pub(crate) fn yield_before_action() -> Result<(), String> {
    let monitor = match ACTIVE.lock() {
        Ok(active) => active.upgrade(),
        Err(_) => return Err("monitor_fault:键鼠监视状态不可读".into()),
    };
    monitor.map_or(Ok(()), |monitor| monitor.check())
}

pub(crate) fn write_permit(cancel: &AtomicBool) -> impl Fn() -> bool {
    monitor_permit(active_monitor(cancel).ok())
}

fn monitor_permit(monitor: Option<Arc<Monitor>>) -> impl Fn() -> bool {
    let monitor = monitor.as_ref().map(Arc::downgrade).unwrap_or_default();
    let revoked = AtomicBool::new(false);
    move || {
        if !monitor.upgrade().is_some_and(|current| current.can_write()) {
            revoked.store(true, Ordering::Release);
        }
        !revoked.load(Ordering::Acquire)
    }
}

impl Drop for InputGuard {
    fn drop(&mut self) {
        self.monitor.cancel.store(true, Ordering::Release);
        self.monitor.stop();
        let deadline = Instant::now() + Duration::from_millis(120);
        for worker in take(&mut self.threads) {
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            if worker.is_finished() {
                let _ = worker.join();
            } else {
                eprintln!("[aerodesk-input] monitor_exit_pending channel={:?}", worker.thread().name());
            }
        }
    }
}

pub fn type_text(
    cancel: &AtomicBool,
    text: &str,
    target_is_current: impl FnMut() -> bool,
    connected: impl Fn() -> bool,
) -> Result<(), String> {
    let monitor = active_monitor(cancel)?;
    let _writer = monitor
        .writer
        .try_lock()
        .map_err(|_| "当前不能开始另一段输入")?;
    monitor.check()?;
    let desktop = thread_desktop()?;
    write_segments(
        text,
        monitor.marker,
        || {
            monitor.check()?;
            if !is_input_desktop(desktop) {
                monitor.stop();
                return Err("输入桌面已切换，本次已停止".into());
            }
            if modifiers_down() {
                monitor.interrupt(StopCause::HeldInput);
                return Err("有实体修饰键按住，本次已停止".into());
            }
            monitor.check()
        },
        target_is_current,
        |batch| {
            let accepted = guarded_send(batch, || monitor.can_write() && connected(), |events| unsafe {
                SendInput(events, size_of::<INPUT>() as i32) as usize
            });
            check_release(batch.len() == 1, accepted, || monitor.stop())
        },
    )
}

pub(crate) fn shell_click(
    at: [i32; 2],
    button: aerodesk_protocol::MouseButton,
    allowed: &impl Fn() -> bool,
    hit: impl Fn([i32; 2]) -> bool,
    mut before_press: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    if !allowed() {
        return Err("控制已经结束，未触碰任务栏".into());
    }
    let monitor = ACTIVE
        .lock()
        .map_err(|_| "无法读取键鼠监视占用")?
        .upgrade()
        .ok_or("没有正在监视的控制会话")?;
    monitor.check()?;
    gesture(
        &monitor.cancel,
        Gesture::Click {
            at,
            button,
            count: 1,
        },
        allowed,
        allowed,
        hit,
        || Ok(()),
        |_| before_press(),
    )
}

fn active_monitor(cancel: &AtomicBool) -> Result<Arc<Monitor>, String> {
    ACTIVE
        .lock()
        .map_err(|_| "无法读取键鼠监视占用")?
        .upgrade()
        .filter(|monitor| eq(monitor.cancel.as_ref(), cancel))
        .ok_or_else(|| "没有本次操控的键鼠接管监视".into())
}

fn check_release(is_release: bool, accepted: usize, stop: impl FnOnce()) -> usize {
    if is_release && accepted != 1 {
        stop();
    }
    accepted
}

fn guarded_send(
    batch: &[INPUT],
    connected: impl Fn() -> bool,
    send: impl FnOnce(&[INPUT]) -> usize,
) -> usize {
    if batch.len() != 1 && !connected() {
        return 0;
    }
    send(batch)
}

fn write_segments(
    text: &str,
    marker: usize,
    mut check: impl FnMut() -> Result<(), String>,
    mut still_current: impl FnMut() -> bool,
    mut send: impl FnMut(&[INPUT]) -> usize,
) -> Result<(), String> {
    if text
        .chars()
        .any(|scalar| scalar.is_control() || matches!(scalar, '\u{2028}' | '\u{2029}'))
    {
        return Err("文本含控制字符或换行，未提交输入".into());
    }
    let check = &mut |submitted: bool| {
        check().map_err(|reason| {
            if submitted && reason.starts_with("busy:") {
                "unknown:已提交输入，随后监视或手动输入状态变化，请先核实原输入".to_owned()
            } else {
                reason
            }
        })
    };
    for (offset, scalar) in text.char_indices() {
        let mut events = [INPUT::default(); 4];
        let mut utf16 = [0u16; 2];
        let units = scalar.encode_utf16(&mut utf16);
        for (unit, pair) in units.iter().zip(events.chunks_exact_mut(2)) {
            pair[0] = unicode_event(*unit, marker, false);
            pair[1] = unicode_event(*unit, marker, true);
        }
        let batch = &events[..units.len() * 2];
        check(offset != 0)?;
        let current = still_current();
        check(offset != 0)?;
        if !current {
            return Err("控制代次、焦点或连接已失效，停止后续输入".into());
        }
        let accepted = send(batch);
        if accepted != batch.len() {
            let release_failed = accepted < batch.len()
                && accepted % 2 == 1
                && send(&batch[accepted..accepted + 1]) != 1;
            let release_note = if release_failed {
                "，本次剩余键抬起未入队"
            } else {
                ""
            };
            return Err(format!(
                "SendInput 仅接纳 {accepted}/{} 个事件{release_note}，停止后续输入",
                batch.len()
            ));
        }
    }
    check(!text.is_empty())
}

fn unicode_event(unit: u16, marker: usize, release: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: KEYEVENTF_UNICODE
                    | if release {
                        KEYEVENTF_KEYUP
                    } else {
                        Default::default()
                    },
                time: 0,
                dwExtraInfo: marker,
            },
        },
    }
}

fn next_marker() -> usize {
    static NEXT_MARKER: OnceLock<AtomicUsize> = OnceLock::new();
    let counter = NEXT_MARKER
        .get_or_init(|| AtomicUsize::new(RandomState::new().build_hasher().finish() as usize));
    loop {
        let marker = counter.fetch_add(1, Ordering::Relaxed) as u32 as usize;
        if marker != 0 {
            return marker;
        }
    }
}

pub(crate) fn last_input_stamp() -> Result<u32, String> {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    if unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        Ok(info.dwTime)
    } else {
        Err("无法核对开始操控前的输入状态".into())
    }
}

fn thread_desktop() -> Result<HDESK, String> {
    unsafe { GetThreadDesktop(GetCurrentThreadId()) }
        .map_err(|error| format!("无法查询线程所在的桌面：{error}"))
}

fn check_input_desktop(desktop: HDESK) -> Result<(), Fault> {
    let mut receiving = 0i32;
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_IO,
            Some(std::ptr::addr_of_mut!(receiving).cast()),
            size_of::<i32>() as u32,
            None,
        )
    }
    .map_err(|error| Fault::DesktopQuery(error.code().0 as u32))?;
    if receiving == 0 {
        Err(Fault::DesktopSwitched)
    } else {
        Ok(())
    }
}

fn is_input_desktop(desktop: HDESK) -> bool {
    check_input_desktop(desktop).is_ok()
}

fn modifiers_down() -> bool {
    [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN]
        .into_iter()
        .any(|modifier| (unsafe { GetAsyncKeyState(i32::from(modifier.0)) }) < 0)
}

type Readiness = Receiver<Result<(), String>>;

fn spawn_monitor<Resource>(
    monitor: &Arc<Monitor>,
    name: &str,
    channel: Channel,
    install: impl FnOnce() -> Result<Resource, String> + Send + 'static,
    registered: impl Fn(&Resource) -> bool + Send + 'static,
) -> Result<(JoinHandle<()>, Readiness), String> {
    let (ready_tx, ready_rx) = mpsc::channel();
    let monitor = Arc::clone(monitor);
    let worker = thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let setup = (|| {
                let desktop = thread_desktop()?;
                if monitor.stopped() || !is_input_desktop(desktop) {
                    return Err("无法在当前输入桌面启动接管监视".into());
                }
                CALLBACK_MONITOR.with(|slot| {
                    slot.set(Arc::clone(&monitor))
                        .map_err(|_| "键鼠监视线程已绑定")
                })?;
                Ok((desktop, install()?))
            })();
            let (desktop, resource) = match setup {
                Ok(setup) => setup,
                Err(error) => {
                    monitor.stop();
                    let _ = ready_tx.send(Err(error));
                    return;
                }
            };
            let _stop_on_exit = StopOnExit(&monitor);
            monitor.pulses[channel as usize].store(monitor.elapsed_ms(), Ordering::Release);
            if channel == Channel::Hooks {
                monitor.hooks_live.store(true, Ordering::Release);
            }
            if ready_tx.send(Ok(())).is_ok() {
                if let Err(fault) = run_message_pump(&monitor, channel, desktop, || registered(&resource)) {
                    monitor.stop_with(StopCause::PumpFault(channel, fault));
                }
            }
        })
        .map_err(|error| format!("无法启动 {name}：{error}"))?;
    Ok((worker, ready_rx))
}

struct StopOnExit<'monitor>(&'monitor Monitor);

impl Drop for StopOnExit<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

fn instance() -> Result<HINSTANCE, String> {
    unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map(|module| HINSTANCE(module.0))
        .map_err(|error| format!("无法取得程序模块句柄：{error}"))
}

struct Hooks {
    keyboard: HHOOK,
    mouse: Option<HHOOK>,
}

impl Hooks {
    fn install() -> Result<Self, String> {
        let module = Some(instance()?);
        let mut point = windows::Win32::Foundation::POINT::default();
        LAST_POINTER.set(
            unsafe { GetCursorPos(&mut point) }
                .ok()
                .map(|()| [point.x, point.y]),
        );
        let keyboard = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), module, 0) }
            .map_err(|error| format!("无法安装键盘让手监视：{error}"))?;
        let mut hooks = Self {
            keyboard,
            mouse: None,
        };
        hooks.mouse = Some(
            unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), module, 0) }
                .map_err(|error| format!("无法安装鼠标让手监视：{error}"))?,
        );
        Ok(hooks)
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        unsafe {
            if let Some(mouse) = self.mouse.take() {
                let _ = UnhookWindowsHookEx(mouse);
            }
            let _ = UnhookWindowsHookEx(self.keyboard);
        }
    }
}

fn external_input(injected: bool, marker: usize, current: usize) -> bool {
    !injected || current == 0 || marker != current
}

fn stationary_move(message: u32, event: &MSLLHOOKSTRUCT, previous: Option<[i32; 2]>) -> bool {
    message == WM_MOUSEMOVE
        && event.mouseData == 0
        && event.dwExtraInfo == 0
        && previous == Some([event.pt.x, event.pt.y])
}

fn stop_if_external(injected: bool, marker: usize, cause: StopCause) {
    let _ = CALLBACK_MONITOR.try_with(|slot| {
        if let Some(monitor) = slot.get() {
            if external_input(injected, marker, monitor.marker) {
                monitor.interrupt(cause);
            }
        }
    });
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam.0 != 0 {
        let event = lparam.0 as *const KBDLLHOOKSTRUCT;
        let injected = unsafe { (*event).flags.0 & LLKHF_INJECTED.0 != 0 };
        stop_if_external(
            injected,
            unsafe { (*event).dwExtraInfo },
            if injected {
                StopCause::ExternalKeyboard
            } else {
                StopCause::KeyboardHook
            },
        );
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam.0 != 0 {
        let event = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        let previous = LAST_POINTER.replace(Some([event.pt.x, event.pt.y]));
        if !stationary_move(wparam.0 as u32, event, previous) {
            let injected = event.flags & LLMHF_INJECTED != 0;
            stop_if_external(
                injected,
                event.dwExtraInfo,
                if injected {
                    StopCause::ExternalMouse
                } else {
                    StopCause::MouseHook
                },
            );
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

struct RawMonitor {
    module: HINSTANCE,
    window: Option<HWND>,
    raw: bool,
    hotkey: bool,
}

impl RawMonitor {
    fn install(hotkey: Hotkey, any_input: bool) -> Result<Self, String> {
        if any_input
            && raw_registrations(|devices| {
                devices.iter().any(|device| {
                    device.usUsagePage == HID_GENERIC
                        && (device.usUsage == 0 || INPUT_USAGES.contains(&device.usUsage))
                })
            })?
        {
            return Err("进程已有键鼠 Raw Input 注册，本次不覆盖".into());
        }
        let module = instance()?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(raw_window_proc),
            hInstance: module,
            lpszClassName: RAW_WINDOW_CLASS,
            ..Default::default()
        };
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(format!(
                "无法注册键鼠监视消息窗口：{}",
                WinError::from_thread()
            ));
        }
        let mut monitor = Self {
            module,
            window: None,
            raw: false,
            hotkey: false,
        };
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                RAW_WINDOW_CLASS,
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(module),
                None,
            )
        }
        .map_err(|error| format!("无法创建键鼠监视消息窗口：{error}"))?;
        monitor.window = Some(hwnd);
        if any_input {
            let devices = INPUT_USAGES.map(|usage| raw_device(usage, RIDEV_INPUTSINK, hwnd));
            unsafe { RegisterRawInputDevices(&devices, RAW_DEVICE_SIZE) }
                .map_err(|error| format!("无法注册 Raw Input 接管监视：{error}"))?;
            monitor.raw = true;
        }
        unsafe { RegisterHotKey(Some(hwnd), HOTKEY_ID, hotkey.modifiers, hotkey.key) }
            .map_err(|error| format!("无法注册急停热键：{error}"))?;
        monitor.hotkey = true;
        if !monitor.registered() {
            return Err("键鼠 Raw Input 注册已失效".into());
        }
        Ok(monitor)
    }

    fn registered(&self) -> bool {
        if !self.raw {
            return self.hotkey && self.window.is_some();
        }
        self.window.is_some_and(|hwnd| {
            raw_registrations(|devices| {
                INPUT_USAGES
                    .into_iter()
                    .all(|usage| devices.iter().any(|device| owns_raw(device, hwnd, usage)))
            })
            .unwrap_or(false)
        })
    }
}

impl Drop for RawMonitor {
    fn drop(&mut self) {
        if let Some(hwnd) = self.window.take() {
            if self.hotkey {
                let _ = unsafe { UnregisterHotKey(Some(hwnd), HOTKEY_ID) };
            }
            if self.raw {
                let _ = raw_registrations(|devices| {
                    for usage in INPUT_USAGES {
                        if devices.iter().any(|device| owns_raw(device, hwnd, usage)) {
                            let removal = raw_device(usage, RIDEV_REMOVE, HWND::default());
                            let _ = unsafe { RegisterRawInputDevices(&[removal], RAW_DEVICE_SIZE) };
                        }
                    }
                });
            }
            let _ = unsafe { DestroyWindow(hwnd) };
        }
        let _ = unsafe { UnregisterClassW(RAW_WINDOW_CLASS, Some(self.module)) };
    }
}

fn requires_handoff(header: &RAWINPUTHEADER, extra: u32, marker: usize) -> bool {
    (header.dwType != RIM_TYPEKEYBOARD.0 && header.dwType != RIM_TYPEMOUSE.0)
        || !header.hDevice.0.is_null()
        || marker == 0
        || extra as usize != marker
}

fn physical_input(message_data: LPARAM) -> Option<StopCause> {
    let mut packet = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    let read = unsafe {
        GetRawInputData(
            HRAWINPUT(message_data.0 as *mut _),
            RID_INPUT,
            Some((&raw mut packet).cast()),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if read == u32::MAX {
        return Some(StopCause::ReadFailure(
            unsafe { windows::Win32::Foundation::GetLastError() }.0,
        ));
    }
    let marker = CALLBACK_MONITOR
        .try_with(|slot| slot.get().map(|monitor| monitor.marker))
        .ok()
        .flatten()
        .unwrap_or_default();
    cause::classify(&packet, read, marker)
}

unsafe extern "system" fn raw_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_INPUT {
        if let Some(cause) = physical_input(lparam) {
            stop_if_external(false, 0, cause);
        }
    } else if message == WM_HOTKEY && wparam.0 == HOTKEY_ID as usize {
        stop_if_external(false, 0, StopCause::Emergency);
    } else if message == WM_NCDESTROY {
        let _ = CALLBACK_MONITOR.try_with(|slot| {
            if let Some(monitor) = slot.get() {
                monitor.stop_with(StopCause::PumpFault(Channel::Raw, Fault::WindowClosed));
            }
        });
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn raw_device(usage: u16, flags: RAWINPUTDEVICE_FLAGS, hwnd: HWND) -> RAWINPUTDEVICE {
    RAWINPUTDEVICE {
        usUsagePage: HID_GENERIC,
        usUsage: usage,
        dwFlags: flags,
        hwndTarget: hwnd,
    }
}

fn owns_raw(device: &RAWINPUTDEVICE, hwnd: HWND, usage: u16) -> bool {
    device.usUsagePage == HID_GENERIC
        && device.usUsage == usage
        && device.hwndTarget == hwnd
        && device.dwFlags == RIDEV_INPUTSINK
}

fn raw_registrations<Value>(
    inspect: impl FnOnce(&[RAWINPUTDEVICE]) -> Value,
) -> Result<Value, String> {
    let mut small = [RAWINPUTDEVICE::default(); 8];
    let mut required = small.len() as u32;
    let count = unsafe {
        GetRegisteredRawInputDevices(Some(small.as_mut_ptr()), &mut required, RAW_DEVICE_SIZE)
    };
    if let Some(devices) = small.get(..count as usize) {
        return Ok(inspect(devices));
    }
    if count == u32::MAX && required as usize > small.len() {
        let mut expanded = vec![RAWINPUTDEVICE::default(); required as usize];
        let count = unsafe {
            GetRegisteredRawInputDevices(
                Some(expanded.as_mut_ptr()),
                &mut required,
                RAW_DEVICE_SIZE,
            )
        };
        if let Some(devices) = expanded.get(..count as usize) {
            return Ok(inspect(devices));
        }
    }
    Err(format!(
        "无法读取 Raw Input 注册状态：{}",
        WinError::from_thread()
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hotkey {
    modifiers: HOT_KEY_MODIFIERS,
    key: u32,
}

impl Hotkey {
    fn pressed(self) -> bool {
        let down = |key: u32| (unsafe { GetAsyncKeyState(key as i32) }) < 0;
        let modifier = |key: VIRTUAL_KEY| down(u32::from(key.0));
        down(self.key)
            && [
                (MOD_CONTROL, modifier(VK_CONTROL)),
                (MOD_ALT, modifier(VK_MENU)),
                (MOD_SHIFT, modifier(VK_SHIFT)),
                (MOD_WIN, modifier(VK_LWIN) || modifier(VK_RWIN)),
            ]
            .into_iter()
            .all(|(flag, held)| (self.modifiers.0 & flag.0 != 0) == held)
    }

    fn label(self) -> String {
        let mut label = String::new();
        for (flag, name) in [
            (MOD_CONTROL, "Ctrl+"),
            (MOD_ALT, "Alt+"),
            (MOD_SHIFT, "Shift+"),
            (MOD_WIN, "Win+"),
        ] {
            if self.modifiers.0 & flag.0 != 0 {
                label.push_str(name);
            }
        }
        if self.key == u32::from(VK_ESCAPE.0) {
            label.push_str("Esc");
        } else if self.key == u32::from(VK_PAUSE.0) {
            label.push_str("Pause");
        } else if self.key >= u32::from(VK_F1.0) {
            label.push_str(&format!("F{}", self.key - u32::from(VK_F1.0) + 1));
        } else {
            label.push(self.key as u8 as char);
        }
        label
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Takeover {
    hotkey: Hotkey,
    pub(crate) any_input: bool,
}

impl Takeover {
    pub fn parse(mode: &str, hotkey: &str) -> Result<Self, String> {
        let any_input = match mode.trim() {
            "hotkey" => false,
            "any_input" => true,
            _ => return Err("AERODESK_TAKEOVER 可选 hotkey 或 any_input".into()),
        };
        Ok(Self {
            hotkey: parse_hotkey(hotkey)?,
            any_input,
        })
    }

    pub(crate) fn label(self) -> String {
        self.hotkey.label()
    }

    fn input_stamp(
        self,
        read: impl FnOnce() -> Result<u32, String>,
    ) -> Result<Option<u32>, String> {
        self.any_input.then(read).transpose()
    }
}

impl Default for Takeover {
    fn default() -> Self {
        Self::parse("hotkey", DEFAULT_HOTKEY).expect("默认接管键必须有效")
    }
}

fn accepts_interrupt(any_input: bool, cause: StopCause) -> bool {
    any_input || cause == StopCause::Emergency || !cause.is_takeover()
}

fn parse_hotkey(hotkey: &str) -> Result<Hotkey, String> {
    let spec = if hotkey.trim().is_empty() {
        DEFAULT_HOTKEY
    } else {
        hotkey
    };
    let mut modifiers = 0;
    let mut tokens = spec.split('+').map(str::trim);
    let key = tokens.next_back().unwrap_or_default().to_ascii_uppercase();
    for token in tokens {
        let modifier = match token.to_ascii_uppercase().as_str() {
            "CTRL" | "CONTROL" => MOD_CONTROL,
            "ALT" => MOD_ALT,
            "SHIFT" => MOD_SHIFT,
            "WIN" => MOD_WIN,
            _ => return Err("急停热键含无效修饰键".into()),
        };
        if modifiers & modifier.0 != 0 {
            return Err("急停热键的修饰键重复".into());
        }
        modifiers |= modifier.0;
    }
    if modifiers == 0 {
        return Err("急停热键须带 Ctrl、Alt、Shift 或 Win 修饰键".into());
    }
    let key = match key.as_str() {
        "ESC" | "ESCAPE" => u32::from(VK_ESCAPE.0),
        "PAUSE" => u32::from(VK_PAUSE.0),
        _ => match key.as_bytes() {
            [key @ (b'A'..=b'Z' | b'0'..=b'9')] => u32::from(*key),
            _ => {
                let number = key
                    .strip_prefix('F')
                    .and_then(|digits| digits.parse::<u32>().ok())
                    .filter(|number| (1..=24).contains(number) && *number != 12)
                    .ok_or("急停主键须为 Esc、Pause、字母、数字或非 F12 的功能键")?;
                u32::from(VK_F1.0) + number - 1
            }
        },
    };
    Ok(Hotkey {
        modifiers: HOT_KEY_MODIFIERS(modifiers | MOD_NOREPEAT.0),
        key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn only_own_nonzero_current_injection_is_exempt_from_takeover() {
        let tag = next_marker();
        assert!(!external_input(true, tag, tag));
        assert!(external_input(true, 0, tag));
        assert!(external_input(true, next_marker(), tag));
        assert!(external_input(true, 0, 0));
        assert!(external_input(false, tag, tag));
        assert!(StopCause::ExternalMouse.is_takeover());
        assert!(StopCause::ExternalKeyboard.is_takeover());
        assert!(StopCause::Emergency.is_takeover());
    }

    #[test]
    fn stationary_move_never_swallows_a_pixel_button_wheel_or_tagged_move() {
        use windows::Win32::UI::WindowsAndMessaging::{WM_LBUTTONDOWN, WM_MOUSEWHEEL};
        let mut event = MSLLHOOKSTRUCT::default();
        event.pt.x = -55;
        event.pt.y = 23;
        let same = Some([-55, 23]);
        assert!(stationary_move(WM_MOUSEMOVE, &event, same));
        assert!(!stationary_move(WM_MOUSEMOVE, &event, None));
        assert!(!stationary_move(WM_MOUSEMOVE, &event, Some([-55, 24])));
        assert!(!stationary_move(WM_MOUSEMOVE, &event, Some([-54, 23])));
        assert!(!stationary_move(WM_LBUTTONDOWN, &event, same));
        assert!(!stationary_move(WM_MOUSEWHEEL, &event, same));
        event.dwExtraInfo = 17;
        assert!(!stationary_move(WM_MOUSEMOVE, &event, same));
        event.dwExtraInfo = 0;
        event.mouseData = 120;
        assert!(!stationary_move(WM_MOUSEMOVE, &event, same));
    }

    #[test]
    fn shell_click_requires_a_live_lease_before_hitting_or_moving() {
        use aerodesk_protocol::MouseButton;
        for button in [MouseButton::Left, MouseButton::Right] {
            for allowed in [false, true] {
                let reason = shell_click([4, 7], button, &|| allowed, |_| panic!(), || panic!())
                    .unwrap_err();
                if allowed {
                    assert!(reason.contains("监视"));
                } else {
                    assert!(reason.contains("结束"));
                }
            }
        }
    }

    #[test]
    fn only_our_tagged_device_less_keyboard_and_mouse_events_are_exempt() {
        let marker = next_marker();
        assert_ne!(marker, 0);
        assert_eq!(marker, marker as u32 as usize);
        let mut header = RAWINPUTHEADER {
            dwType: RIM_TYPEKEYBOARD.0,
            ..Default::default()
        };
        assert!(!requires_handoff(&header, marker as u32, marker));
        assert!(requires_handoff(&header, 0, marker));
        assert!(requires_handoff(&header, next_marker() as u32, marker));
        header.hDevice = HANDLE(std::ptr::dangling_mut());
        assert!(requires_handoff(&header, marker as u32, marker));
        header.hDevice = HANDLE::default();
        header.dwType = RIM_TYPEMOUSE.0;
        assert!(requires_handoff(&header, 0, marker));
        assert!(!requires_handoff(&header, marker as u32, marker));
        assert!(requires_handoff(&header, marker as u32 ^ 1, marker));
        assert!(requires_handoff(&header, 0, 0));
        header.hDevice = HANDLE(std::ptr::dangling_mut());
        assert!(requires_handoff(&header, marker as u32, marker));
        header.hDevice = HANDLE::default();
        header.dwType = u32::MAX;
        assert!(requires_handoff(&header, marker as u32, marker));
    }

    #[test]
    fn guard_can_move_between_threads() {
        fn require_send<Value: Send>() {}
        require_send::<InputGuard>();
    }

    #[test]
    fn disconnect_during_last_guard_cancels_even_a_valid_target() {
        let checks = Cell::new(0);
        let online = Cell::new(true);
        let mut sent = 0;
        let outcome = write_segments(
            "春天",
            7,
            || {
                checks.set(checks.get() + 1);
                if checks.get() == 4 {
                    online.set(false);
                }
                Ok(())
            },
            || true,
            |batch| {
                guarded_send(
                    batch,
                    || online.get(),
                    |events| {
                        sent += 1;
                        events.len()
                    },
                )
            },
        );
        assert!(outcome.is_err());
        assert_eq!(sent, 1);
        assert_eq!(
            guarded_send(
                &[unicode_event(7, 7, true)],
                || false,
                |events| events.len()
            ),
            1
        );
    }

    #[test]
    fn failed_release_stops_the_guard_before_a_soft_rebind_can_begin() {
        let stopped = std::cell::Cell::new(false);
        assert_eq!(check_release(false, 0, || panic!()), 0);
        assert_eq!(check_release(true, 1, || panic!()), 1);
        let result = write_segments("春天", 7, || Ok(()), || true, |batch| {
            let cleanup = batch.len() == 1;
            check_release(cleanup, usize::from(!cleanup), || stopped.set(true))
        });
        assert!(result.unwrap_err().contains("抬起未入队"));
        assert!(stopped.get());
    }

    #[test]
    fn physical_jitter_only_yields_and_hotkey_latches_once_without_a_desktop() {
        let (monitor, receiver) = test_monitor();
        monitor.interrupt(StopCause::StartupStamp(1));
        monitor.interrupt(StopCause::HeldInput);
        assert_eq!(monitor.yield_until.load(Ordering::Acquire), 0);
        monitor.interrupt(StopCause::MouseHook);
        assert!(monitor.yield_until.load(Ordering::Acquire) >= YIELD_MS);
        assert!(!monitor.stopped());
        assert!(receiver.try_recv().is_err());
        monitor.interrupt(StopCause::Emergency);
        monitor.interrupt(StopCause::Emergency);
        assert!(monitor.stopped());
        assert!(!monitor.yield_to_input());
        assert_eq!(receiver.try_recv().unwrap(), StopCause::Emergency);
        assert!(receiver.try_recv().is_err());
    }

    pub(super) fn test_monitor() -> (Monitor, Receiver<StopCause>) {
        let (sender, receiver) = mpsc::channel();
        let monitor = Monitor {
            cancel: Arc::new(AtomicBool::new(false)),
            notify: Box::new(move |cause| sender.send(cause).unwrap()),
            quit: unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                .and_then(owned)
                .unwrap(),
            stopped: AtomicBool::new(false),
            ready: AtomicBool::new(true),
            marker: 7,
            emergency: Takeover::default().hotkey,
            any_input: false,
            started: Instant::now(),
            pulses: [AtomicU64::new(0), AtomicU64::new(0)],
            hooks_live: AtomicBool::new(false),
            yield_until: AtomicU64::new(0),
            writer: Mutex::new(()),
        };
        (monitor, receiver)
    }

    #[test]
    fn a_failed_write_check_never_rearms_the_same_action() {
        let (monitor, _receiver) = test_monitor();
        let monitor = Arc::new(monitor);
        let permit = monitor_permit(Some(monitor.clone()));
        assert!(!permit());
        monitor.hooks_live.store(true, Ordering::Release);
        assert!(!permit());
        let next = monitor_permit(Some(monitor.clone()));
        assert!(next());
        assert_eq!(Arc::strong_count(&monitor), 1);
        monitor.interrupt(StopCause::Emergency);
        assert!(!next());
        assert!(!monitor_permit(None)());
    }

    #[test]
    fn hotkey_only_does_not_sample_a_startup_stamp_or_take_over_on_input() {
        let strict = Takeover::default();
        let legacy = Takeover::parse("any_input", "").unwrap();
        assert_eq!(
            strict
                .input_stamp(|| panic!("unexpected stamp read"))
                .unwrap(),
            None
        );
        assert_eq!(legacy.input_stamp(|| Ok(42)).unwrap(), Some(42));
        for cause in [
            StopCause::StartupStamp(1),
            StopCause::KeyboardHook,
            StopCause::MouseHook,
            StopCause::ExternalKeyboard,
            StopCause::ExternalMouse,
            StopCause::RawKeyboard,
            StopCause::RelativeMotion,
            StopCause::AbsoluteMotion,
            StopCause::ButtonOrWheel,
            StopCause::HeldInput,
        ] {
            assert!(!accepts_interrupt(strict.any_input, cause), "{cause:?}");
            assert!(accepts_interrupt(legacy.any_input, cause), "{cause:?}");
        }
        for cause in [
            StopCause::Emergency,
            StopCause::MonitorFault,
            StopCause::GlowFault,
        ] {
            assert!(accepts_interrupt(strict.any_input, cause));
            assert!(accepts_interrupt(legacy.any_input, cause));
        }
    }

    #[test]
    fn key_label_is_derived_from_the_registered_chord() {
        assert_eq!(Takeover::default().label(), DEFAULT_HOTKEY);
        assert!(Takeover::parse("unknown", "").is_err());
        assert!(Takeover::parse("hotkey", "Ctrl+F12").is_err());
        for (spec, normalized) in [
            ("alt + CONTROL + shift + escape", "Ctrl+Alt+Shift+Esc"),
            ("Win+ctrl+alt+Shift+Pause", "Ctrl+Alt+Shift+Win+Pause"),
            ("shift + f24", "Shift+F24"),
            ("ctrl+alt+p", "Ctrl+Alt+P"),
            ("win+3", "Win+3"),
        ] {
            let parsed = Takeover::parse("hotkey", spec).unwrap();
            assert_eq!(parsed.label(), normalized);
            assert_eq!(Takeover::parse("hotkey", normalized).unwrap(), parsed);
        }
    }

    #[test]
    fn parses_default_and_custom_hotkeys() {
        let default = parse_hotkey("").unwrap();
        assert_eq!(default.key, u32::from(VK_ESCAPE.0));
        assert_eq!(
            default.modifiers,
            MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT
        );
        let custom = parse_hotkey(" control + alt + f10 ").unwrap();
        assert_eq!(custom.key, u32::from(VK_F1.0) + 9);
        assert_eq!(custom.modifiers, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT);
        for invalid in ["Esc", "Ctrl+Ctrl+Esc", "Ctrl+F12", "Ctrl+Esc+A", "Ctrl+"] {
            assert!(parse_hotkey(invalid).is_err());
        }
    }

    #[test]
    fn rejects_control_characters_before_sending_any_prefix() {
        for invalid in ["春\n天", "春\t天", "春\r天", "春\u{2028}天", "春\0天"] {
            assert!(
                write_segments(invalid, 7, || Ok(()), || true, |_| panic!("不应提交输入")).is_err()
            );
        }
    }

    #[test]
    fn one_scalar_per_batch_with_matched_unicode_pairs() {
        let mut batches = Vec::new();
        write_segments(
            "春😀",
            7,
            || Ok(()),
            || true,
            |batch| {
                batches.push(batch.iter().map(key_data).collect::<Vec<_>>());
                batch.len()
            },
        )
        .unwrap();
        assert_eq!(
            batches,
            [
                vec![(0x6625, false, 7), (0x6625, true, 7)],
                vec![
                    (0xd83d, false, 7),
                    (0xd83d, true, 7),
                    (0xde00, false, 7),
                    (0xde00, true, 7)
                ],
            ]
        );
    }

    #[test]
    fn short_send_only_releases_the_down_event_it_accepted() {
        for (accepted, expected) in [(0, None), (1, Some(0xd83d)), (2, None), (3, Some(0xde00))] {
            let mut batches = Vec::new();
            let outcome = write_segments(
                "😀春",
                7,
                || Ok(()),
                || true,
                |batch| {
                    batches.push(batch.iter().map(key_data).collect::<Vec<_>>());
                    if batches.len() == 1 {
                        accepted
                    } else {
                        1
                    }
                },
            );
            assert!(outcome.is_err());
            assert_eq!(batches[0].len(), 4);
            match expected {
                Some(unit) => assert_eq!(&batches[1..], &[vec![(unit, true, 7)]]),
                None => assert_eq!(batches.len(), 1),
            }
        }
    }

    #[test]
    fn a_yield_after_an_accepted_character_is_not_a_no_effect_busy() {
        for after in [false, true] {
            let sent = Cell::new(false);
            let result = write_segments(
                "春",
                7,
                || {
                    if sent.get() == after {
                        Err("busy:手动输入".into())
                    } else {
                        Ok(())
                    }
                },
                || true,
                |batch| {
                    sent.set(true);
                    batch.len()
                },
            );
            let reason = result.unwrap_err();
            assert_eq!(sent.get(), after);
            assert_eq!(reason.starts_with("unknown:"), after);
            assert_eq!(reason.starts_with("busy:"), !after);
        }
    }

    #[test]
    fn cancellation_during_target_check_prevents_next_segment() {
        let stopped = Cell::new(false);
        let calls = Cell::new(0);
        let mut sent = 0;
        let outcome = write_segments(
            "春天",
            7,
            || {
                if stopped.get() {
                    Err("已取消".into())
                } else {
                    Ok(())
                }
            },
            || {
                calls.set(calls.get() + 1);
                if calls.get() == 2 {
                    stopped.set(true);
                }
                true
            },
            |batch| {
                sent += 1;
                batch.len()
            },
        );
        assert!(outcome.is_err());
        assert_eq!(calls.get(), 2);
        assert_eq!(sent, 1);
    }

    #[test]
    fn releases_an_accepted_down_even_after_cancellation() {
        let stopped = Cell::new(false);
        let mut batches = Vec::new();
        let error = write_segments(
            "春天",
            7,
            || {
                if stopped.get() {
                    Err("已取消".into())
                } else {
                    Ok(())
                }
            },
            || true,
            |batch| {
                batches.push(batch.iter().map(key_data).collect::<Vec<_>>());
                stopped.set(true);
                if batches.len() == 1 {
                    1
                } else {
                    0
                }
            },
        )
        .unwrap_err();
        assert!(error.contains("键抬起未入队"));
        assert_eq!(&batches[1..], &[vec![(0x6625, true, 7)]]);
    }

    fn key_data(input: &INPUT) -> (u16, bool, usize) {
        assert_eq!(input.r#type, INPUT_KEYBOARD);
        let input = unsafe { input.Anonymous.ki };
        assert_eq!(input.wVk, VIRTUAL_KEY(0));
        assert!(input.dwFlags.contains(KEYEVENTF_UNICODE));
        (
            input.wScan,
            input.dwFlags.contains(KEYEVENTF_KEYUP),
            input.dwExtraInfo,
        )
    }
}
