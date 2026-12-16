use aerodesk_protocol::WindowSummary;
use std::mem::size_of;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetClassLongW, GetForegroundWindow, GetGUIThreadInfo, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsHungAppWindow, IsIconic, IsWindowVisible,
    WindowFromPoint, GA_ROOT, GCW_ATOM, GUITHREADINFO,
};

mod activate;
mod catalog;
mod launch;
mod process;
mod resolve;
mod shell;

pub(crate) use activate::focus;
pub(crate) use catalog::{list_windows, lookup};
pub(crate) use launch::launch;

/// Resolves verified target window/process metadata for policy checks before `focus`.
/// Regular window ids reuse `catalog::lookup`; `tray:` ids return the uniquely verified
/// live non-Explorer application (never Explorer itself) and reject unbound shell icons.
pub(crate) fn focus_context(id: &str) -> Result<WindowSummary, String> {
    if shell::is_tray_id(id) {
        shell::tray_focus_context(id)
    } else {
        lookup(id).map(|target| target.window)
    }
}

use process::Process;

const STALE: &str = "窗口已关闭、重建或不再可用";

#[derive(Clone, Copy, PartialEq, Eq)]
struct WindowKey {
    hwnd: u64,
    pid: u32,
    thread_id: u32,
    started: u64,
    class_atom: u32,
}

impl WindowKey {
    fn id(self) -> String {
        format!(
            "w{:x}-{:x}-{:x}-{:x}-{:x}",
            self.pid, self.hwnd, self.thread_id, self.started, self.class_atom
        )
    }
}

pub(crate) struct Target {
    pub window: WindowSummary,
    key: WindowKey,
    focus: usize,
    process: Process,
}

fn thread_and_pid(window: HWND) -> (u32, u32) {
    let mut pid = 0;
    let thread_id = unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    (thread_id, pid)
}

fn focused(thread_id: u32) -> Option<usize> {
    let mut data = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(thread_id, &mut data) }.ok()?;
    Some(data.hwndFocus.0 as usize)
}

fn rect(window: HWND) -> Option<[i32; 4]> {
    let mut bounds = RECT::default();
    unsafe { GetWindowRect(window, &mut bounds) }.ok()?;
    let width = bounds.right.checked_sub(bounds.left)?;
    let height = bounds.bottom.checked_sub(bounds.top)?;
    (width > 0 && height > 0).then_some([bounds.left, bounds.top, width, height])
}

fn visible(window: HWND) -> bool {
    if window.is_invalid() || !unsafe { IsWindowVisible(window) }.as_bool() {
        return false;
    }
    let mut cloaked = 0u32;
    unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
    }
    .is_ok()
        && cloaked == 0
}

fn contains(bounds: [i32; 4], point: [i32; 2]) -> bool {
    let relative_x = i64::from(point[0]) - i64::from(bounds[0]);
    let relative_y = i64::from(point[1]) - i64::from(bounds[1]);
    relative_x >= 0
        && relative_y >= 0
        && relative_x < i64::from(bounds[2])
        && relative_y < i64::from(bounds[3])
}

impl Target {
    pub fn foreground() -> Result<Self, String> {
        let handle = unsafe { GetForegroundWindow() };
        if !visible(handle) || unsafe { IsIconic(handle) }.as_bool() {
            return Err("没有可用的前台窗口".into());
        }
        let target = Self::from_handle(handle)?;
        if !target.current(false) {
            return Err("前台窗口刚刚改变".into());
        }
        Ok(target)
    }

    pub fn current(&self, require_focus: bool) -> bool {
        let handle = self.handle();
        (unsafe { GetForegroundWindow() == handle && !IsIconic(handle).as_bool() })
            && self.same_instance()
            && rect(handle) == Some(self.window.bounds)
            && (!require_focus
                || (self.focus != 0 && focused(self.key.thread_id) == Some(self.focus)))
            && unsafe { GetForegroundWindow() == handle }
    }

    pub(crate) fn hit(&self, point: [i32; 2]) -> bool {
        if !contains(self.window.bounds, point) || !self.current(false) {
            return false;
        }
        let handle = self.handle();
        let under = unsafe {
            WindowFromPoint(POINT {
                x: point[0],
                y: point[1],
            })
        };
        !under.is_invalid()
            && thread_and_pid(under).1 == self.key.pid
            && (under == handle || unsafe { GetAncestor(under, GA_ROOT) } == handle)
            && self.current(false)
    }

    fn from_handle(handle: HWND) -> Result<Self, String> {
        if !visible(handle) || unsafe { GetAncestor(handle, GA_ROOT) } != handle {
            return Err(STALE.into());
        }
        let (thread_id, pid) = thread_and_pid(handle);
        let class_atom = unsafe { GetClassLongW(handle, GCW_ATOM) };
        if thread_id == 0 || pid == 0 || class_atom == 0 {
            return Err(STALE.into());
        }
        let process = Process::open(pid)?;
        catalog::verify_hosted_app(handle, &process)?;
        let key = WindowKey {
            hwnd: handle.0 as u64,
            pid,
            thread_id,
            started: process.started,
            class_atom,
        };
        let mut title = [0u16; 512];
        let length = unsafe { GetWindowTextW(handle, &mut title) }.max(0) as usize;
        let window = WindowSummary {
            window_id: key.id(),
            hwnd: key.hwnd,
            pid,
            app: process.app.clone(),
            title: String::from_utf16_lossy(&title[..length]),
            focused: unsafe { GetForegroundWindow() } == handle,
            bounds: rect(handle).ok_or(STALE)?,
        };
        let target = Self {
            window,
            key,
            focus: focused(thread_id).unwrap_or(0),
            process,
        };
        if !target.same_instance() {
            return Err(STALE.into());
        }
        Ok(target)
    }

    fn handle(&self) -> HWND {
        HWND(self.key.hwnd as usize as *mut _)
    }

    fn same_instance(&self) -> bool {
        let handle = self.handle();
        self.process.alive()
            && visible(handle)
            && unsafe { GetAncestor(handle, GA_ROOT) } == handle
            && thread_and_pid(handle) == (self.key.thread_id, self.key.pid)
            && unsafe { GetClassLongW(handle, GCW_ATOM) } == self.key.class_atom
    }

    fn responsive(&self) -> bool {
        let handle = self.handle();
        unsafe { IsWindowEnabled(handle).as_bool() && !IsHungAppWindow(handle).as_bool() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_id_distinguishes_process_birth_and_class() {
        let key = WindowKey {
            hwnd: 19,
            pid: 31,
            thread_id: 42,
            started: 53,
            class_atom: 64,
        };
        assert_ne!(key.id(), WindowKey { started: 54, ..key }.id());
        assert_ne!(
            key.id(),
            WindowKey {
                class_atom: 65,
                ..key
            }
            .id()
        );
    }

    #[test]
    fn hit_bounds_accept_negative_origin_and_exclude_far_edge() {
        let bounds = [-300, -80, 100, 60];
        assert!(contains(bounds, [-300, -80]));
        assert!(contains(bounds, [-201, -21]));
        assert!(!contains(bounds, [-200, -21]));
        assert!(!contains(bounds, [-201, -20]));
        assert!(!contains([i32::MIN, 0, i32::MAX, 10], [i32::MAX, 0]));
    }

    #[test]
    fn hard_forbidden_process_policy_does_not_match_titles_or_other_agent_hosts() {
        use aerodesk_protocol::is_hard_forbidden_process_name;

        assert!(is_hard_forbidden_process_name("RegEdit.EXE"));
        assert!(is_hard_forbidden_process_name("Enpass.exe"));
        assert!(!is_hard_forbidden_process_name("支付功能说明编辑器.exe"));
        assert!(!is_hard_forbidden_process_name("Antigravity.exe"));
    }
}
