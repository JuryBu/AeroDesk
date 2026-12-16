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
pub(crate) use cause::StopCause;
pub(crate) use gestures::{gesture, Gesture};

const DEFAULT_HOTKEY: &str = "Ctrl+Alt+Shift+Esc";
const HOTKEY_ID: i32 = 1;
const RAW_WINDOW_CLASS: PCWSTR = w!("AeroDesk.InputMonitor");
const HID_GENERIC: u16 = 1;
const INPUT_USAGES: [u16; 2] = [2, 6];
const RAW_DEVICE_SIZE: u32 = size_of::<RAWINPUTDEVICE>() as u32;
const WAIT_MS: u32 = 40;
const STALE_MS: u64 = 400;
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
    started: Instant,
    pulses: [AtomicU64; 2],
    writer: Mutex<()>,
}

impl Monitor {
    fn wake_threads(&self) {
        unsafe {
            let _ = SetEvent(raw(&self.quit));
        }
    }

    fn interrupt(&self, cause: StopCause) {
        if !self.cancel.swap(true, Ordering::AcqRel) {
            (self.notify)(cause);
        }
        self.wake_threads();
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        if !self.cancel.swap(true, Ordering::AcqRel) && self.ready.load(Ordering::Acquire) {
            (self.notify)(StopCause::MonitorFault);
        }
        self.wake_threads();
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire) || self.cancel.load(Ordering::Acquire)
    }

    fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn healthy(&self) -> bool {
        self.pulses.iter().all(|pulse| {
            let last = pulse.load(Ordering::Acquire);
            self.elapsed_ms().saturating_sub(last) <= STALE_MS
        })
    }

    fn check(&self) -> Result<(), String> {
        if !self.ready.load(Ordering::Acquire) {
            return Err("键鼠接管监视尚未就绪".into());
        }
        if !self.healthy() {
            self.stop();
            return Err("键鼠接管监视失去响应".into());
        }
        if self.stopped() {
            self.stop();
            return Err("本次桌面输入已停止".into());
        }
        Ok(())
    }
}

pub struct InputGuard {
    monitor: Arc<Monitor>,
    threads: Vec<JoinHandle<()>>,
}

impl InputGuard {
    pub fn start(
        cancel: Arc<AtomicBool>,
        hotkey: &str,
        approved_stamp: Option<u32>,
        notify: impl Fn(StopCause) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let hotkey = parse_hotkey(hotkey)?;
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
                started: Instant::now(),
                pulses: [AtomicU64::new(0), AtomicU64::new(0)],
                writer: Mutex::new(()),
            });
            *active = Arc::downgrade(&monitor);
            monitor
        };
        let mut guard = Self {
            monitor,
            threads: Vec::with_capacity(2),
        };
        let baseline = last_input_stamp()?;
        if let Some(approved) = approved_stamp.filter(|approved| *approved != baseline) {
            guard.monitor.interrupt(StopCause::StartupStamp(
                baseline.wrapping_sub(approved) as i32
            ));
            return Err("确认后又检测到键鼠操作，本次不接管".into());
        }
        let (hooks, hooks_ready) = spawn_monitor(
            &guard.monitor,
            "aerodesk-input-hooks",
            0,
            Hooks::install,
            |_| true,
        )?;
        guard.threads.push(hooks);
        let (raw, raw_ready) = spawn_monitor(
            &guard.monitor,
            "aerodesk-input-raw",
            1,
            move || RawMonitor::install(hotkey),
            RawMonitor::registered,
        )?;
        guard.threads.push(raw);
        let deadline = Instant::now() + START_TIMEOUT;
        for readiness in [hooks_ready, raw_ready] {
            readiness
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|error| format!("键鼠接管监视未能启动：{error}"))??;
        }
        let observed = last_input_stamp()?;
        if observed != baseline {
            guard.monitor.interrupt(StopCause::StartupStamp(
                observed.wrapping_sub(baseline) as i32
            ));
            return Err("启动键鼠监视时检测到其它输入，本次不接管".into());
        }
        guard.monitor.ready.store(true, Ordering::Release);
        guard.monitor.check()?;
        Ok(guard)
    }
}

impl Drop for InputGuard {
    fn drop(&mut self) {
        self.monitor.cancel.store(true, Ordering::Release);
        self.monitor.stop();
        for thread in take(&mut self.threads) {
            let _ = thread.join();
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
            guarded_send(batch, &connected, |events| unsafe {
                SendInput(events, size_of::<INPUT>() as i32) as usize
            })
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
    for scalar in text.chars() {
        let mut events = [INPUT::default(); 4];
        let mut utf16 = [0u16; 2];
        let units = scalar.encode_utf16(&mut utf16);
        for (unit, pair) in units.iter().zip(events.chunks_exact_mut(2)) {
            pair[0] = unicode_event(*unit, marker, false);
            pair[1] = unicode_event(*unit, marker, true);
        }
        let batch = &events[..units.len() * 2];
        check()?;
        let current = still_current();
        check()?;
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
    check()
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

fn is_input_desktop(desktop: HDESK) -> bool {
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
    .is_ok()
        && receiving != 0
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
    channel: usize,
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
            monitor.pulses[channel].store(monitor.elapsed_ms(), Ordering::Release);
            if ready_tx.send(Ok(())).is_ok() {
                run_message_pump(&monitor, channel, desktop, || registered(&resource));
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

fn run_message_pump(
    monitor: &Monitor,
    channel: usize,
    desktop: HDESK,
    registered: impl Fn() -> bool,
) {
    while !monitor.stopped() && is_input_desktop(desktop) && registered() {
        if monitor.ready.load(Ordering::Acquire) && !monitor.healthy() {
            return;
        }
        monitor.pulses[channel].store(monitor.elapsed_ms(), Ordering::Release);
        let handles = [raw(&monitor.quit)];
        let wait = unsafe {
            MsgWaitForMultipleObjectsEx(Some(&handles), WAIT_MS, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if wait.0 != WAIT_OBJECT_0.0 + 1 && wait != WAIT_TIMEOUT {
            return;
        }
        let mut message = MSG::default();
        while !monitor.stopped()
            && unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool()
        {
            if message.message == WM_QUIT {
                return;
            }
            unsafe { DispatchMessageW(&message) };
        }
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
    fn install(hotkey: Hotkey) -> Result<Self, String> {
        if raw_registrations(|devices| {
            devices.iter().any(|device| {
                device.usUsagePage == HID_GENERIC
                    && (device.usUsage == 0 || INPUT_USAGES.contains(&device.usUsage))
            })
        })? {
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
        let devices = INPUT_USAGES.map(|usage| raw_device(usage, RIDEV_INPUTSINK, hwnd));
        monitor.raw = true;
        unsafe { RegisterRawInputDevices(&devices, RAW_DEVICE_SIZE) }
            .map_err(|error| format!("无法注册 Raw Input 接管监视：{error}"))?;
        unsafe { RegisterHotKey(Some(hwnd), HOTKEY_ID, hotkey.modifiers, hotkey.key) }
            .map_err(|error| format!("无法注册急停热键：{error}"))?;
        monitor.hotkey = true;
        if !monitor.registered() {
            return Err("键鼠 Raw Input 注册已失效".into());
        }
        Ok(monitor)
    }

    fn registered(&self) -> bool {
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
                monitor.stop();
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

#[derive(Clone, Copy)]
struct Hotkey {
    modifiers: HOT_KEY_MODIFIERS,
    key: u32,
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
