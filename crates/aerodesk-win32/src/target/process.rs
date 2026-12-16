use crate::identity::{owned, raw, token_info};
use aerodesk_protocol::is_hard_forbidden_process_name;
use std::ffi::OsString;
use std::os::windows::{ffi::OsStringExt, io::OwnedHandle};
use std::path::PathBuf;
use windows::core::PWSTR;
use windows::Win32::Foundation::{FILETIME, HANDLE, WAIT_TIMEOUT};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, TokenElevation, TokenIntegrityLevel,
    TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
    WaitForSingleObject, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE,
};

pub(super) const FORBIDDEN: &str = "hard_forbidden:窗口进程受保护、已提权或无法核实身份";
const HIGH_INTEGRITY_RID: u32 = 0x3000;

#[link(name = "kernel32")]
extern "system" {
    fn GetApplicationUserModelId(process: HANDLE, length: *mut u32, identifier: PWSTR) -> u32;
}

pub(super) struct Process {
    handle: OwnedHandle,
    pub(super) pid: u32,
    pub(super) started: u64,
    pub(super) path: PathBuf,
    pub(super) app: String,
}

fn integrity(handle: HANDLE) -> windows::core::Result<u32> {
    let info = token_info(handle, TokenIntegrityLevel)?;
    let label = unsafe { &*info.as_ptr().cast::<TOKEN_MANDATORY_LABEL>() };
    let sid = label.Label.Sid;
    if sid.0.is_null() {
        return Err(windows::core::Error::empty());
    }
    let count = unsafe { *GetSidSubAuthorityCount(sid) };
    if count == 0 {
        return Err(windows::core::Error::empty());
    }
    Ok(unsafe { *GetSidSubAuthority(sid, u32::from(count - 1)) })
}

fn elevated(handle: HANDLE) -> windows::core::Result<bool> {
    let info = token_info(handle, TokenElevation)?;
    let elevation = unsafe { &*info.as_ptr().cast::<TOKEN_ELEVATION>() };
    Ok(elevation.TokenIsElevated != 0)
}

pub(super) fn standard_launcher() -> bool {
    let current = unsafe { GetCurrentProcess() };
    integrity(current).is_ok_and(|level| level < HIGH_INTEGRITY_RID)
        && matches!(elevated(current), Ok(false))
}

pub(super) fn image_path(handle: HANDLE) -> windows::core::Result<PathBuf> {
    let mut buffer = vec![0u16; 32_768];
    let mut count = buffer.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut count,
        )?
    };
    Ok(PathBuf::from(OsString::from_wide(
        &buffer[..count as usize],
    )))
}

pub(super) fn birth_time(handle: HANDLE) -> windows::core::Result<u64> {
    let mut started = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe { GetProcessTimes(handle, &mut started, &mut exited, &mut kernel, &mut user)? };
    Ok((u64::from(started.dwHighDateTime) << 32) | u64::from(started.dwLowDateTime))
}

pub(super) fn verify_access(handle: HANDLE) -> Result<(), String> {
    let own = integrity(unsafe { GetCurrentProcess() }).map_err(|_| FORBIDDEN)?;
    let level = integrity(handle).map_err(|_| FORBIDDEN)?;
    if level > own || level >= HIGH_INTEGRITY_RID || elevated(handle).map_err(|_| FORBIDDEN)? {
        return Err(FORBIDDEN.into());
    }
    Ok(())
}

impl Process {
    pub(super) fn open(pid: u32) -> Result<Self, String> {
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
        }
        .and_then(owned)
        .map_err(|_| FORBIDDEN)?;
        let native = raw(&handle);
        verify_access(native)?;
        let path = image_path(native).map_err(|_| FORBIDDEN)?;
        let app = path
            .file_name()
            .ok_or(FORBIDDEN)?
            .to_string_lossy()
            .into_owned();
        if is_hard_forbidden_process_name(&app) {
            return Err(FORBIDDEN.into());
        }
        let started = birth_time(native).map_err(|_| super::STALE)?;
        let process = Self {
            handle,
            pid,
            started,
            path,
            app,
        };
        if !process.alive() {
            return Err(super::STALE.into());
        }
        Ok(process)
    }

    pub(super) fn alive(&self) -> bool {
        unsafe { WaitForSingleObject(raw(&self.handle), 0) == WAIT_TIMEOUT }
    }

    pub(super) fn application_id(&self) -> Option<String> {
        let mut buffer = [0u16; 256];
        let mut size = buffer.len() as u32;
        let status = unsafe {
            GetApplicationUserModelId(raw(&self.handle), &mut size, PWSTR(buffer.as_mut_ptr()))
        };
        if status != 0 || !self.alive() {
            return None;
        }
        let units = buffer.get(..size as usize)?.strip_suffix(&[0])?;
        String::from_utf16(units).ok().filter(|id| !id.is_empty())
    }
}
