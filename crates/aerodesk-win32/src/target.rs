use crate::identity::{owned, raw, token_info};
use aerodesk_protocol::{is_hard_forbidden_process_name, WindowSummary};
use std::mem::size_of;
use std::os::windows::io::OwnedHandle;
use std::path::Path;
use windows::core::PWSTR;
use windows::Win32::Foundation::{HANDLE, HWND, RECT, WAIT_TIMEOUT};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, TokenIntegrityLevel, TOKEN_MANDATORY_LABEL,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};
use windows::Win32::UI::WindowsAndMessaging::*;

pub(crate) struct Target {
    pub window: WindowSummary,
    thread_id: u32,
    focus: usize,
    process: OwnedHandle,
}

fn integrity(process: HANDLE) -> windows::core::Result<u32> {
    let info = token_info(process, TokenIntegrityLevel)?;
    let label = unsafe { &*info.as_ptr().cast::<TOKEN_MANDATORY_LABEL>() };
    let sid = label.Label.Sid;
    let count = unsafe { *GetSidSubAuthorityCount(sid) };
    if count == 0 {
        return Err(windows::core::Error::empty());
    }
    Ok(unsafe { *GetSidSubAuthority(sid, u32::from(count - 1)) })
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

impl Target {
    pub fn foreground() -> Result<Self, String> {
        let handle = unsafe { GetForegroundWindow() };
        if handle.is_invalid()
            || !unsafe { IsWindowVisible(handle) }.as_bool()
            || unsafe { IsIconic(handle) }.as_bool()
        {
            return Err("没有可用的前台窗口".into());
        }
        let mut pid = 0;
        let thread_id = unsafe { GetWindowThreadProcessId(handle, Some(&mut pid)) };
        if thread_id == 0 {
            return Err("前台窗口已消失".into());
        }
        let denied = "hard_forbidden:当前窗口受保护或不允许访问";
        let process = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
        }
        .and_then(owned)
        .map_err(|_| denied)?;
        let own = integrity(unsafe { GetCurrentProcess() }).map_err(|_| denied)?;
        if integrity(raw(&process)).map_err(|_| denied)? > own {
            return Err(denied.into());
        }
        let mut buffer = vec![0u16; 32768];
        let mut count = buffer.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                raw(&process),
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                &mut count,
            )
        }
        .map_err(|_| denied)?;
        let path = String::from_utf16_lossy(&buffer[..count as usize]);
        let app = Path::new(&path)
            .file_name()
            .ok_or(denied)?
            .to_string_lossy()
            .into_owned();
        if is_hard_forbidden_process_name(&app) {
            return Err(denied.into());
        }
        let hwnd = handle.0 as u64;
        let mut title = [0u16; 256];
        let length = unsafe { GetWindowTextW(handle, &mut title) }.max(0) as usize;
        let window = WindowSummary {
            window_id: format!("w{pid:x}-{hwnd:x}"),
            hwnd,
            pid,
            app,
            title: String::from_utf16_lossy(&title[..length]),
            focused: true,
            bounds: rect(handle).ok_or("无法获得窗口范围")?,
        };
        let result = Self {
            window,
            thread_id,
            focus: focused(thread_id).unwrap_or(0),
            process,
        };
        if !result.current(false) {
            return Err("前台窗口刚刚改变".into());
        }
        Ok(result)
    }

    pub fn current(&self, require_focus: bool) -> bool {
        let handle = unsafe { GetForegroundWindow() };
        if handle.0 as u64 != self.window.hwnd
            || unsafe { WaitForSingleObject(raw(&self.process), 0) } != WAIT_TIMEOUT
        {
            return false;
        }
        let mut pid = 0;
        let thread_id = unsafe { GetWindowThreadProcessId(handle, Some(&mut pid)) };
        pid == self.window.pid
            && thread_id == self.thread_id
            && rect(handle) == Some(self.window.bounds)
            && (!require_focus || (self.focus != 0 && focused(thread_id) == Some(self.focus)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protected_apps_are_not_guessed_from_title_fragments() {
        assert!(is_hard_forbidden_process_name("RegEdit.EXE"));
        assert!(is_hard_forbidden_process_name("Enpass.exe"));
        assert!(!is_hard_forbidden_process_name("Notepad.exe"));
        assert!(!is_hard_forbidden_process_name("支付功能说明编辑器.exe"));
        assert!(!is_hard_forbidden_process_name("Antigravity.exe"));
    }
}
