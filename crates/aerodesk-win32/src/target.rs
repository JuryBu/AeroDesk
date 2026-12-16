use aerodesk_protocol::WindowSummary;
use std::mem::size_of;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetClassLongW, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo,
    GetWindowLongW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsHungAppWindow,
    IsIconic, IsWindowVisible, WindowFromPoint, GA_PARENT, GA_ROOT, GCW_ATOM, GUITHREADINFO,
    GWL_EXSTYLE, GWL_STYLE, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT,
};

mod activate;
mod catalog;
mod launch;
mod package_worker;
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
const MAX_CHILD_ANCESTOR_DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChildHop<'a> {
    pid: u32,
    is_child: bool,
    visible: bool,
    bounds: Option<[i32; 4]>,
    app: Option<&'a str>,
    class: &'a str,
}

fn is_embedded_webview2_class(class: &str) -> bool {
    matches!(
        class,
        "Chrome_RenderWidgetHostHWND"
            | "Chrome_WidgetWin_0"
            | "Chrome_WidgetWin_1"
            | "Intermediate D3D Window"
    )
}

fn validate_embedded_webview2_chain(
    root_pid: u32,
    non_activating_tool: bool,
    point: [i32; 2],
    hops: &[ChildHop<'_>],
    reached_root: bool,
) -> bool {
    if non_activating_tool
        || !reached_root
        || hops.is_empty()
        || hops.len() > MAX_CHILD_ANCESTOR_DEPTH
    {
        return false;
    }
    let mut saw_webview2 = false;
    let mut returned_to_host = false;
    for (index, hop) in hops.iter().enumerate() {
        if !hop.is_child || !hop.visible {
            return false;
        }
        let Some(bounds) = hop.bounds else {
            return false;
        };
        if !contains(bounds, point) {
            return false;
        }
        if hop.pid == root_pid {
            if index == 0 {
                return false;
            }
            returned_to_host = true;
        } else {
            if returned_to_host {
                return false;
            }
            if !hop
                .app
                .is_some_and(|app| app.eq_ignore_ascii_case("msedgewebview2.exe"))
                || !is_embedded_webview2_class(hop.class)
            {
                return false;
            }
            saw_webview2 = true;
        }
    }
    saw_webview2
}

fn window_class(window: HWND) -> Option<String> {
    let mut name = [0u16; 128];
    let count = unsafe { GetClassNameW(window, &mut name) };
    (count > 0).then(|| String::from_utf16_lossy(&name[..count as usize]))
}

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
    hosted: Option<Process>,
    non_activating_tool: bool,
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

fn root_at([x, y]: [i32; 2]) -> Option<HWND> {
    let under = unsafe { WindowFromPoint(POINT { x, y }) };
    if under.is_invalid() {
        return None;
    }
    let root = unsafe { GetAncestor(under, GA_ROOT) };
    (!root.is_invalid()).then_some(root)
}

fn blocking_window_hint(
    original: u64,
    blocker: &WindowSummary,
    point: [i32; 2],
    verified_root: u64,
) -> Option<String> {
    if original == blocker.hwnd
        || blocker.hwnd == 0
        || blocker.hwnd != verified_root
        || !contains(blocker.bounds, point)
        || aerodesk_protocol::is_hard_forbidden_process_name(&blocker.app)
    {
        return None;
    }
    let title: String = blocker.title.trim().chars().filter(|&ch| {
        !ch.is_control() && !matches!(ch, '「' | '」' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }).take(48).collect();
    if title.is_empty() {
        return None;
    }
    let hint = if blocker.non_activating {
        "用 desktop_observe 指定该 window_id 查看遮挡窗，勿切焦"
    } else {
        "用 desktop_windows 核对遮挡窗"
    };
    Some(format!("当前点位被「{title}」遮挡（window_id={}）。{hint}，处理后重新观察原窗", blocker.window_id))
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

    /// Resolves the target for `desktop_observe`: defaults to foreground window, and when an explicit
    /// `window_id` is passed, permits observing a visible non-activating floating tool window
    /// (e.g. topmost status capsule/panel with `WS_EX_NOACTIVATE` and without `WS_EX_TRANSPARENT`)
    /// while preserving strict foreground enforcement for ordinary windows.
    pub(crate) fn resolve_observe_target(window_id: Option<&str>) -> Result<Self, String> {
        if let Some(wanted) = window_id {
            if let Ok(fg) = Self::foreground() {
                if fg.window.window_id == wanted {
                    return Ok(fg);
                }
            }
            let candidate = catalog::lookup(wanted)?;
            if candidate.is_non_activating_tool() && candidate.current(false) {
                return Ok(candidate);
            }
            return Err("指定的窗口不在前台".into());
        }
        Self::foreground()
    }

    pub(crate) fn is_non_activating_tool(&self) -> bool {
        self.non_activating_tool
    }

    /// Strict qualification for reusing or confirming a non-activating floating tool window inside
    /// `desktop_launch_app` (requires topmost + toolwindow + noactivate + non-click-through).
    pub(super) fn is_strict_launch_tool(&self) -> bool {
        if !self.non_activating_tool {
            return false;
        }
        let exstyle = unsafe { GetWindowLongW(self.handle(), GWL_EXSTYLE) } as u32;
        (exstyle & WS_EX_NOACTIVATE.0) != 0
            && (exstyle & WS_EX_TOOLWINDOW.0) != 0
            && (exstyle & WS_EX_TOPMOST.0) != 0
            && (exstyle & WS_EX_TRANSPARENT.0) == 0
    }

    pub fn current(&self, require_focus: bool) -> bool {
        let handle = self.handle();
        if unsafe { IsIconic(handle).as_bool() }
            || !self.same_instance()
            || rect(handle) != Some(self.window.bounds)
        {
            return false;
        }
        if self.non_activating_tool && !require_focus {
            return true;
        }
        (unsafe { GetForegroundWindow() == handle })
            && (!require_focus
                || (self.focus != 0 && focused(self.key.thread_id) == Some(self.focus)))
            && (unsafe { GetForegroundWindow() == handle })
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
        if under.is_invalid() {
            return false;
        }
        let (_, under_pid) = thread_and_pid(under);
        let same_target = if under_pid == self.key.pid {
            under == handle || unsafe { GetAncestor(under, GA_ROOT) } == handle
        } else {
            !self.non_activating_tool
                && under != handle
                && unsafe { GetAncestor(under, GA_ROOT) } == handle
                && self.is_embedded_webview2_child(under, point)
        };
        same_target
            && (under == handle || unsafe { GetAncestor(under, GA_ROOT) } == handle)
            && self.current(false)
    }

    pub(crate) fn obstruction_at(&self, point: [i32; 2]) -> Option<String> {
        if !contains(self.window.bounds, point) || !self.current(false) {
            return None;
        }
        let root = root_at(point)?;
        if root == self.handle() || thread_and_pid(root).1 == std::process::id() {
            return None;
        }
        let style = unsafe { GetWindowLongW(root, GWL_EXSTYLE) } as u32;
        if style & WS_EX_TRANSPARENT.0 != 0
            || !(catalog::offered(root) || catalog::offered_floating_tool(root))
        {
            return None;
        }
        let blocker = Self::from_handle(root).ok()?;
        if !blocker.same_instance() || rect(root) != Some(blocker.window.bounds) || !self.current(false) {
            return None;
        }
        blocking_window_hint(
            self.key.hwnd,
            &blocker.window,
            point,
            root_at(point)?.0 as u64,
        )
    }

    fn is_embedded_webview2_child(&self, under: HWND, point: [i32; 2]) -> bool {
        let handle = self.handle();
        let mut owned_hops: Vec<(u32, bool, bool, Option<[i32; 4]>, Option<String>, String)> =
            Vec::with_capacity(6);
        let mut pid_apps: Vec<(u32, String)> = Vec::with_capacity(2);
        let mut current = under;
        let mut reached_root = false;

        for _ in 0..MAX_CHILD_ANCESTOR_DEPTH {
            if current.is_invalid() {
                return false;
            }
            if current == handle {
                reached_root = true;
                break;
            }
            let (_, pid) = thread_and_pid(current);
            if pid == 0 {
                return false;
            }
            let style = unsafe { GetWindowLongW(current, GWL_STYLE) } as u32;
            let is_child = (style & WS_CHILD.0) != 0;
            let is_visible = unsafe { IsWindowVisible(current) }.as_bool();
            let bounds = rect(current);
            let Some(class) = window_class(current) else {
                return false;
            };
            let app = if pid == self.key.pid {
                None
            } else if let Some((_, cached)) = pid_apps.iter().find(|(p, _)| *p == pid) {
                Some(cached.clone())
            } else {
                let Ok(proc_info) = Process::open(pid) else {
                    return false;
                };
                pid_apps.push((pid, proc_info.app.clone()));
                Some(proc_info.app)
            };
            owned_hops.push((pid, is_child, is_visible, bounds, app, class));

            let parent = unsafe { GetAncestor(current, GA_PARENT) };
            if parent.is_invalid() || parent == current {
                return false;
            }
            current = parent;
        }
        if current == handle {
            reached_root = true;
        }

        let hops: Vec<ChildHop<'_>> = owned_hops
            .iter()
            .map(|(pid, is_child, is_visible, bounds, app, class)| ChildHop {
                pid: *pid,
                is_child: *is_child,
                visible: *is_visible,
                bounds: *bounds,
                app: app.as_deref(),
                class: class.as_str(),
            })
            .collect();
        validate_embedded_webview2_chain(
            self.key.pid,
            self.non_activating_tool,
            point,
            &hops,
            reached_root,
        )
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
        let hosted = catalog::hosted_process(handle, &process)?;
        let key = WindowKey {
            hwnd: handle.0 as u64,
            pid,
            thread_id,
            started: process.started,
            class_atom,
        };
        let mut title = [0u16; 512];
        let length = unsafe { GetWindowTextW(handle, &mut title) }.max(0) as usize;
        let bounds = rect(handle).ok_or(STALE)?;
        let title_str = String::from_utf16_lossy(&title[..length]);
        let exstyle = unsafe { GetWindowLongW(handle, GWL_EXSTYLE) } as u32;
        let non_activating_tool = (exstyle & WS_EX_NOACTIVATE.0) != 0
            && (exstyle & WS_EX_TRANSPARENT.0) == 0
            && !title_str.trim().is_empty()
            && bounds[2] >= 24
            && bounds[3] >= 16;
        let window_id = match &hosted {
            Some(child) => format!("{}-h{:x}-{:x}", key.id(), child.pid, child.started),
            None => key.id(),
        };
        let window = WindowSummary {
            window_id,
            hwnd: key.hwnd,
            pid,
            app: hosted.as_ref().unwrap_or(&process).app.clone(),
            title: title_str,
            focused: unsafe { GetForegroundWindow() } == handle,
            non_activating: non_activating_tool,
            bounds,
        };
        let target = Self {
            window,
            key,
            focus: focused(thread_id).unwrap_or(0),
            process,
            hosted,
            non_activating_tool,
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
            && self.hosted.as_ref().is_none_or(|previous| {
                previous.alive()
                    && matches!(catalog::hosted_process(handle, &self.process),
                        Ok(Some(current)) if current.pid == previous.pid && current.started == previous.started)
            })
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
    fn only_a_stable_distinct_and_visible_blocker_gets_a_scoped_hint() {
        let mut blocker = WindowSummary {
            window_id: "w-test".into(),
            hwnd: 11,
            pid: 42,
            app: "fixture-monitor.exe".into(),
            title: "诊断\n面板\u{202e}".into(),
            focused: false,
            non_activating: true,
            bounds: [-200, 11, 101, 33],
        };
        let point = [-150, 25];
        let hint = blocking_window_hint(10, &blocker, point, 11).unwrap();
        assert!(hint.contains("「诊断面板」") && hint.contains("window_id=w-test"));
        assert!(hint.contains("desktop_observe") && hint.contains("勿切焦"));
        assert!(blocking_window_hint(11, &blocker, point, 11).is_none());
        assert!(blocking_window_hint(10, &blocker, point, 12).is_none());
        assert!(blocking_window_hint(10, &blocker, [-99, 25], 11).is_none());
        blocker.non_activating = false;
        assert!(blocking_window_hint(10, &blocker, point, 11).unwrap().contains("desktop_windows"));
        blocker.app = "KeePassXC.exe".into();
        assert!(blocking_window_hint(10, &blocker, point, 11).is_none());
    }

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

    #[test]
    fn embedded_webview2_child_chain_accepts_real_tauri_and_d3d_chains() {
        let b = Some([251, 123, 1220, 780]);
        let pt = [500, 400];
        let catlink_chain = [
            ChildHop {
                pid: 24108,
                is_child: true,
                visible: true,
                bounds: b,
                app: Some("msedgewebview2.exe"),
                class: "Chrome_RenderWidgetHostHWND",
            },
            ChildHop {
                pid: 24108,
                is_child: true,
                visible: true,
                bounds: b,
                app: Some("msedgewebview2.exe"),
                class: "Chrome_WidgetWin_1",
            },
            ChildHop {
                pid: 27464,
                is_child: true,
                visible: true,
                bounds: b,
                app: None,
                class: "Chrome_WidgetWin_0",
            },
            ChildHop {
                pid: 27464,
                is_child: true,
                visible: true,
                bounds: b,
                app: None,
                class: "WRY_WEBVIEW",
            },
        ];
        assert!(validate_embedded_webview2_chain(
            27464,
            false,
            pt,
            &catlink_chain,
            true
        ));

        let d3d_chain = [
            ChildHop {
                pid: 20328,
                is_child: true,
                visible: true,
                bounds: b,
                app: Some("msedgewebview2.exe"),
                class: "Intermediate D3D Window",
            },
            ChildHop {
                pid: 24108,
                is_child: true,
                visible: true,
                bounds: b,
                app: Some("msedgewebview2.exe"),
                class: "Chrome_WidgetWin_1",
            },
            ChildHop {
                pid: 27464,
                is_child: true,
                visible: true,
                bounds: b,
                app: None,
                class: "Chrome_WidgetWin_0",
            },
        ];
        assert!(validate_embedded_webview2_chain(
            27464, false, pt, &d3d_chain, true
        ));
    }

    #[test]
    fn embedded_webview2_child_chain_rejects_floating_tools_unknown_hosts_and_bad_geometry() {
        let b = Some([251, 123, 1220, 780]);
        let pt = [500, 400];
        let valid = [
            ChildHop {
                pid: 24108,
                is_child: true,
                visible: true,
                bounds: b,
                app: Some("msedgewebview2.exe"),
                class: "Chrome_RenderWidgetHostHWND",
            },
            ChildHop {
                pid: 27464,
                is_child: true,
                visible: true,
                bounds: b,
                app: None,
                class: "WRY_WEBVIEW",
            },
        ];
        // Floating tool windows are never relaxed
        assert!(!validate_embedded_webview2_chain(
            27464, true, pt, &valid, true
        ));
        // Unreached root is rejected
        assert!(!validate_embedded_webview2_chain(
            27464, false, pt, &valid, false
        ));
        // Unknown cross-process host is rejected
        let unknown_host = [ChildHop {
            pid: 9999,
            is_child: true,
            visible: true,
            bounds: b,
            app: Some("chrome.exe"),
            class: "Chrome_RenderWidgetHostHWND",
        }];
        assert!(!validate_embedded_webview2_chain(
            27464,
            false,
            pt,
            &unknown_host,
            true
        ));
        // Disallowed class in msedgewebview2.exe is rejected
        let bad_class = [ChildHop {
            pid: 24108,
            is_child: true,
            visible: true,
            bounds: b,
            app: Some("msedgewebview2.exe"),
            class: "UnknownPopupClass",
        }];
        assert!(!validate_embedded_webview2_chain(
            27464, false, pt, &bad_class, true
        ));
        // Non-WS_CHILD owned popup is rejected
        let non_child = [ChildHop {
            is_child: false,
            ..valid[0]
        }];
        assert!(!validate_embedded_webview2_chain(
            27464, false, pt, &non_child, true
        ));
        // Invisible child is rejected
        let hidden = [ChildHop {
            visible: false,
            ..valid[0]
        }];
        assert!(!validate_embedded_webview2_chain(
            27464, false, pt, &hidden, true
        ));
        // Point outside child bounds is rejected
        assert!(!validate_embedded_webview2_chain(
            27464,
            false,
            [10, 10],
            &valid,
            true
        ));
        // Non-monotonic webview2 -> host -> webview2 is rejected
        let alternating = [valid[0], valid[1], valid[0]];
        assert!(!validate_embedded_webview2_chain(
            27464,
            false,
            pt,
            &alternating,
            true
        ));
        // Exceeding bounded depth is rejected
        let deep = vec![valid[0]; MAX_CHILD_ANCESTOR_DEPTH + 1];
        assert!(!validate_embedded_webview2_chain(
            27464, false, pt, &deep, true
        ));
    }
}
