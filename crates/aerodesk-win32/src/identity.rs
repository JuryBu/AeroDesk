use std::ffi::c_void;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows::core::{Error, Result, HSTRING, PWSTR};
use windows::Win32::Foundation::{LocalFree, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    TOKEN_USER,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, OpenProcessToken};
use windows::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, GetThreadDpiAwarenessContext, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

pub fn enable_physical_pixels() -> Result<()> {
    let mode = DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2;
    unsafe {
        if AreDpiAwarenessContextsEqual(GetThreadDpiAwarenessContext(), mode).as_bool() {
            Ok(())
        } else {
            SetProcessDpiAwarenessContext(mode)
        }
    }
}

pub fn session_id() -> Result<u32> {
    let mut session = 0;
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session)? };
    Ok(session)
}

pub(crate) fn owned(handle: HANDLE) -> Result<OwnedHandle> {
    if handle.is_invalid() {
        Err(Error::from_thread())
    } else {
        Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
    }
}

pub(crate) fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

struct Allocation(*mut c_void);

impl Drop for Allocation {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0)));
        }
    }
}

pub(crate) fn token_info(
    process: HANDLE,
    class: windows::Win32::Security::TOKEN_INFORMATION_CLASS,
) -> Result<Vec<usize>> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token)? };
    let token = owned(token)?;
    let mut count = 0;
    unsafe {
        let _ = GetTokenInformation(raw(&token), class, None, 0, &mut count);
    }
    if count == 0 {
        return Err(Error::from_thread());
    }
    let mut storage = vec![0usize; (count as usize).div_ceil(size_of::<usize>())];
    unsafe {
        GetTokenInformation(
            raw(&token),
            class,
            Some(storage.as_mut_ptr().cast()),
            count,
            &mut count,
        )?;
    }
    Ok(storage)
}

fn user_sid() -> Result<String> {
    let buffer = token_info(unsafe { GetCurrentProcess() }, TokenUser)?;
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut sid = PWSTR::null();
    unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid)? };
    let _allocation = Allocation(sid.0.cast());
    Ok(unsafe { sid.to_string()? })
}

pub(crate) struct UserAcl(Allocation);

impl UserAcl {
    pub(crate) fn current() -> Result<Self> {
        let sddl = HSTRING::from(format!("D:P(A;;GA;;;{})", user_sid()?));
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &sddl,
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )?;
        }
        Ok(Self(Allocation(descriptor.0)))
    }

    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0 .0,
            bInheritHandle: false.into(),
        }
    }
}
