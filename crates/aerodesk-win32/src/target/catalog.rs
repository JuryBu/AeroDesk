use super::process::Process;
use super::{rect, thread_and_pid, visible, Target, STALE};
use aerodesk_protocol::{ErrorCode, NextHint, WindowSummary, WindowsRequest, WindowsResult};
use std::collections::HashSet;
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetClassNameW, GetForegroundWindow, GetShellWindow,
    GetWindowLongW, GetWindowTextW, IsWindowVisible, GWL_EXSTYLE, WS_EX_APPWINDOW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
};

const MAX_LISTED_WINDOWS: usize = 48;
const MIN_FLOATING_TOOL_WIDTH: i32 = 24;
const MIN_FLOATING_TOOL_HEIGHT: i32 = 16;

pub(super) enum ScanError {
    Stopped,
    Windows(String),
}

unsafe extern "system" fn save_window(handle: HWND, data: LPARAM) -> BOOL {
    unsafe { &mut *(data.0 as *mut Vec<HWND>) }.push(handle);
    true.into()
}

fn enumerate() -> Result<Vec<HWND>, String> {
    let mut windows = Vec::new();
    unsafe {
        EnumWindows(
            Some(save_window),
            LPARAM(&mut windows as *mut Vec<HWND> as isize),
        )
    }
    .map_err(|error| format!("Windows 枚举窗口失败：{error}"))?;
    Ok(windows)
}

pub(super) fn offered(handle: HWND) -> bool {
    if !visible(handle) || unsafe { GetShellWindow() } == handle {
        return false;
    }
    let mut name = [0u16; 64];
    let count = unsafe { GetClassNameW(handle, &mut name) }.max(0) as usize;
    if matches!(
        String::from_utf16_lossy(&name[..count]).as_str(),
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    ) {
        return false;
    }
    let style = unsafe { GetWindowLongW(handle, GWL_EXSTYLE) } as u32;
    let is_standard = style & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) == 0
        || style & WS_EX_APPWINDOW.0 != 0
        || unsafe { GetForegroundWindow() } == handle;
    if !is_standard {
        return false;
    }
    // Exclude tiny untitled helper event targets (e.g. 15x15 Tao/WebView2 hidden message windows)
    // so launch/tray wake does not mistake them for a visible main window.
    if let Some(bounds) = rect(handle) {
        if bounds[2] < MIN_FLOATING_TOOL_WIDTH && bounds[3] < MIN_FLOATING_TOOL_HEIGHT {
            let mut title = [0u16; 32];
            if unsafe { GetWindowTextW(handle, &mut title) } <= 0 {
                return false;
            }
        }
    }
    true
}

/// Identifies visible, interactive (non-click-through), titled floating tool windows
/// (such as topmost non-activating monitor capsules/panels) while strictly excluding
/// transparent overlays and tiny untitled event targets.
pub(super) fn offered_floating_tool(handle: HWND) -> bool {
    if !visible(handle) || unsafe { GetShellWindow() } == handle {
        return false;
    }
    let mut name = [0u16; 64];
    let count = unsafe { GetClassNameW(handle, &mut name) }.max(0) as usize;
    if matches!(
        String::from_utf16_lossy(&name[..count]).as_str(),
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    ) {
        return false;
    }
    let style = unsafe { GetWindowLongW(handle, GWL_EXSTYLE) } as u32;
    if (style & WS_EX_TRANSPARENT.0) != 0 {
        return false;
    }
    if style & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) == 0 {
        return false;
    }
    let Some(bounds) = rect(handle) else {
        return false;
    };
    if bounds[2] < MIN_FLOATING_TOOL_WIDTH || bounds[3] < MIN_FLOATING_TOOL_HEIGHT {
        return false;
    }
    let mut title = [0u16; 64];
    let len = unsafe { GetWindowTextW(handle, &mut title) }.max(0) as usize;
    !String::from_utf16_lossy(&title[..len]).trim().is_empty()
}

fn scan_floating_tools(allowed: &impl Fn() -> bool) -> Result<Vec<Target>, ScanError> {
    if !allowed() {
        return Err(ScanError::Stopped);
    }
    let enumerated = enumerate();
    if !allowed() {
        return Err(ScanError::Stopped);
    }
    let mut targets = Vec::new();
    for handle in enumerated.map_err(ScanError::Windows)? {
        if !allowed() {
            return Err(ScanError::Stopped);
        }
        if offered_floating_tool(handle) {
            if let Ok(target) = Target::from_handle(handle) {
                targets.push(target);
            }
        }
    }
    Ok(targets)
}

/// Scans standard visible/minimized windows plus strictly qualified non-activating topmost tool
/// windows (e.g. floating status monitors) so `desktop_launch_app` shares one unified catalog with
/// `desktop_windows` and never loses sight of an already-running floating tool window.
pub(super) fn scan_launchable(allowed: &impl Fn() -> bool) -> Result<Vec<Target>, ScanError> {
    if !allowed() {
        return Err(ScanError::Stopped);
    }
    let enumerated = enumerate();
    if !allowed() {
        return Err(ScanError::Stopped);
    }
    let mut targets = Vec::new();
    for handle in enumerated.map_err(ScanError::Windows)? {
        if !allowed() {
            return Err(ScanError::Stopped);
        }
        let standard = offered(handle);
        let strict_tool = !standard
            && offered_floating_tool(handle)
            && {
                let ex = unsafe { GetWindowLongW(handle, GWL_EXSTYLE) } as u32;
                (ex & WS_EX_NOACTIVATE.0) != 0
                    && (ex & WS_EX_TOOLWINDOW.0) != 0
                    && (ex & WS_EX_TOPMOST.0) != 0
                    && (ex & WS_EX_TRANSPARENT.0) == 0
            };
        if standard || strict_tool {
            if let Ok(target) = Target::from_handle(handle) {
                targets.push(target);
            }
        }
    }
    Ok(targets)
}

pub(super) fn hosted_process(handle: HWND, owner: &Process) -> Result<Option<Process>, String> {
    if !owner.app.eq_ignore_ascii_case("ApplicationFrameHost.exe") {
        return Ok(None);
    }
    let mut children = Vec::new();
    unsafe {
        let _ = EnumChildWindows(
            Some(handle),
            Some(save_window),
            LPARAM(&mut children as *mut Vec<HWND> as isize),
        );
    }
    let mut hosted: Option<Process> = None;
    for child in children {
        if unsafe { IsWindowVisible(child) }.as_bool() {
            let (_, pid) = thread_and_pid(child);
            if pid == 0 {
                return Err(STALE.into());
            }
            if pid != owner.pid {
                match hosted.as_ref() {
                    Some(app) if app.pid != pid => return Err(STALE.into()),
                    None => hosted = Some(Process::open(pid)?),
                    _ => {}
                }
            }
        }
    }
    if hosted.is_none() {
        return Err(STALE.into());
    }
    Ok(hosted)
}

pub(super) fn scan(
    allowed: &impl Fn() -> bool,
    filter: impl Fn(HWND) -> bool,
) -> Result<Vec<Target>, ScanError> {
    if !allowed() {
        return Err(ScanError::Stopped);
    }
    let enumerated = enumerate();
    if !allowed() {
        return Err(ScanError::Stopped);
    }
    let mut targets = Vec::new();
    for handle in enumerated.map_err(ScanError::Windows)? {
        if !allowed() {
            return Err(ScanError::Stopped);
        }
        let candidate = if filter(handle) && offered(handle) {
            Target::from_handle(handle).ok()
        } else {
            None
        };
        if !allowed() {
            return Err(ScanError::Stopped);
        }
        targets.extend(candidate);
    }
    Ok(targets)
}

fn matches_query(window: &WindowSummary, query: &str) -> bool {
    query.is_empty()
        || window.title.to_lowercase().contains(query)
        || window.app.to_lowercase().contains(query)
        || window.window_id == query
}

pub(crate) fn list_windows(
    request: &WindowsRequest,
    epoch: u64,
    allowed: impl Fn() -> bool,
) -> WindowsResult {
    let query = request
        .query
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let mut result = WindowsResult {
        ok: false,
        control_epoch: Some(epoch),
        ..Default::default()
    };
    match scan(&allowed, |_| true) {
        Ok(targets) => {
            let foreground = unsafe { GetForegroundWindow() };
            let mut seen_ids = HashSet::new();
            let mut listed: Vec<WindowSummary> = targets
                .into_iter()
                .filter(|target| target.same_instance() && matches_query(&target.window, &query))
                .map(|target| {
                    let focused = target.handle() == foreground;
                    WindowSummary {
                        focused,
                        ..target.window
                    }
                })
                .filter(|w| seen_ids.insert(w.window_id.clone()))
                .collect();
            let floating_cap = if !query.is_empty() || request.include_tray {
                MAX_LISTED_WINDOWS
            } else {
                8
            };
            if let Ok(tools) = scan_floating_tools(&allowed) {
                let mut added_floating = 0usize;
                for tool in tools {
                    if added_floating >= floating_cap {
                        break;
                    }
                    if tool.same_instance()
                        && matches_query(&tool.window, &query)
                        && seen_ids.insert(tool.window.window_id.clone())
                    {
                        let focused = tool.handle() == foreground;
                        listed.push(WindowSummary {
                            focused,
                            ..tool.window
                        });
                        added_floating += 1;
                    }
                }
            }
            if listed.len() > MAX_LISTED_WINDOWS {
                result.windows_omitted = (listed.len() - MAX_LISTED_WINDOWS) as u32;
                listed.truncate(MAX_LISTED_WINDOWS);
            }
            result.windows = listed;
            if request.include_tray || !query.is_empty() {
                match super::shell::list_tray_items(&query, request.include_tray, &allowed) {
                    Ok(items) => {
                        result.tray_total = items.len() as u32;
                        result.tray_items = items;
                    }
                    Err(ScanError::Stopped) => {
                        result.windows.clear();
                        result.code = Some(ErrorCode::StaleRef);
                        result.next = Some(NextHint::Reobserve);
                        result.message = Some("列举托盘期间控制已改变".into());
                        return result;
                    }
                    Err(ScanError::Windows(_)) => {}
                }
            }
            result.ok = true;
        }
        Err(ScanError::Windows(message)) => {
            result.code = Some(ErrorCode::InternalError);
            result.message = Some(message);
            result.next = Some(NextHint::Reobserve);
        }
        Err(ScanError::Stopped) => {
            result.code = Some(ErrorCode::StaleRef);
            result.next = Some(NextHint::Reobserve);
            result.message = Some("列举窗口期间控制已改变".into());
        }
    }
    result
}

fn reference_parts(window_id: &str) -> Option<(u32, usize)> {
    let mut parts = window_id.strip_prefix('w')?.split('-');
    let pid = u32::from_str_radix(parts.next()?, 16).ok()?;
    let hwnd = usize::from_str_radix(parts.next()?, 16).ok()?;
    let thread_id = u32::from_str_radix(parts.next()?, 16).ok()?;
    let started = u64::from_str_radix(parts.next()?, 16).ok()?;
    let class_atom = u32::from_str_radix(parts.next()?, 16).ok()?;
    if let Some(child) = parts.next() {
        let child_pid = u32::from_str_radix(child.strip_prefix('h')?, 16).ok()?;
        let child_start = u64::from_str_radix(parts.next()?, 16).ok()?;
        if child_pid == 0 || child_pid == pid || child_start == 0 {
            return None;
        }
    }
    (pid != 0
        && hwnd != 0
        && thread_id != 0
        && started != 0
        && class_atom != 0
        && parts.next().is_none())
    .then_some((pid, hwnd))
}

pub(crate) fn lookup(window_id: &str) -> Result<Target, String> {
    let (pid, hwnd) = reference_parts(window_id).ok_or(STALE)?;
    let handle = enumerate()?
        .into_iter()
        .find(|handle| handle.0 as usize == hwnd && thread_and_pid(*handle).1 == pid)
        .ok_or(STALE)?;
    let target = Target::from_handle(handle)?;
    if target.window.window_id != window_id {
        return Err(STALE.into());
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_parsing_requires_window_and_process_identity() {
        assert_eq!(reference_parts("wff-ab-cd-ef-13"), Some((255, 171)));
        assert!(reference_parts("wff-ab").is_none());
        assert!(reference_parts("wff-ab-cd-0-13").is_none());
        assert!(reference_parts("wff-ab-cd-ef-13-extra").is_none());
        assert_eq!(reference_parts("wff-ab-cd-ef-13-hab-59"), Some((255, 171)));
        assert!(reference_parts("wff-ab-cd-ef-13-hff-59").is_none());
        assert!(reference_parts("wff-ab-cd-ef-13-hab-0").is_none());
    }

    #[test]
    fn query_keeps_distinct_duplicate_titles() {
        let first = WindowSummary {
            window_id: "w11-12-13-14-15".into(),
            hwnd: 18,
            pid: 17,
            app: "Editor.exe".into(),
            title: "支付功能说明".into(),
            focused: true,
            non_activating: false,
            bounds: [0, 0, 100, 100],
        };
        let second = WindowSummary {
            window_id: "w11-16-13-14-15".into(),
            hwnd: 22,
            focused: false,
            ..first.clone()
        };
        assert!(matches_query(&first, "支付功能"));
        assert!(matches_query(&second, "editor"));
        assert!(!matches_query(&second, &first.window_id));
    }
}
