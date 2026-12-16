use super::{literal_disk_file, wide, MAX_PATH_UNITS};
use std::ffi::OsStr;
use std::path::PathBuf;

fn program(value: &[u16], name: &str) -> Option<PathBuf> {
    let text = String::from_utf16(value.strip_suffix(&[0])?).ok()?;
    let raw = text.trim();
    let bare = raw
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'));
    let path = literal_disk_file(bare.unwrap_or(raw))?;
    path.file_name()?
        .to_str()?
        .eq_ignore_ascii_case(name)
        .then(|| path.to_owned())
}

pub(super) fn registered_path(name: &str) -> Option<PathBuf> {
    const CURRENT_USER: isize = -2147483647;
    const LOCAL_MACHINE: isize = -2147483646;
    lookup_in_hive(CURRENT_USER, name).or_else(|| lookup_in_hive(LOCAL_MACHINE, name))
}

fn lookup_in_hive(hive: isize, name: &str) -> Option<PathBuf> {
    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            key: isize,
            subkey: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut u16,
            size: *mut u32,
        ) -> u32;
    }
    const STRING_ONLY: u32 = 2;
    let subkey = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{name}");
    let subkey = wide(OsStr::new(&subkey));
    let mut value = vec![0u16; MAX_PATH_UNITS];
    let mut bytes = std::mem::size_of_val(value.as_slice()) as u32;
    let status = unsafe {
        RegGetValueW(
            hive,
            subkey.as_ptr(),
            std::ptr::null(),
            STRING_ONLY,
            std::ptr::null_mut(),
            value.as_mut_ptr(),
            &mut bytes,
        )
    };
    if status != 0 || bytes % 2 != 0 {
        return None;
    }
    program(value.get(..bytes as usize / 2)?, name)
}

/// Lists all valid local `.exe` paths registered under HKCU and HKLM `App Paths`.
pub(super) fn all_registered_paths(allowed: &impl Fn() -> bool) -> Vec<PathBuf> {
    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            key: isize,
            subkey: *const u16,
            options: u32,
            sam: u32,
            result: *mut isize,
        ) -> u32;
        fn RegEnumKeyExW(
            key: isize,
            index: u32,
            name: *mut u16,
            name_len: *mut u32,
            reserved: *mut u32,
            class: *mut u16,
            class_len: *mut u32,
            last_write: *mut u64,
        ) -> u32;
        fn RegCloseKey(key: isize) -> u32;
    }

    const HKCU: isize = -2147483647;
    const HKLM: isize = -2147483646;
    const KEY_READ: u32 = 0x20019;

    let sub = wide(OsStr::new(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths",
    ));
    let mut out = Vec::new();
    for hive in [HKCU, HKLM] {
        if !allowed() {
            break;
        }
        let mut hkey: isize = 0;
        if unsafe { RegOpenKeyExW(hive, sub.as_ptr(), 0, KEY_READ, &mut hkey) } != 0 {
            continue;
        }
        let mut idx = 0u32;
        while idx < 1024 && allowed() {
            let mut buf = [0u16; 256];
            let mut len = buf.len() as u32;
            let st = unsafe {
                RegEnumKeyExW(
                    hkey,
                    idx,
                    buf.as_mut_ptr(),
                    &mut len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            idx += 1;
            if st != 0 {
                break;
            }
            let key_name = String::from_utf16_lossy(&buf[..len as usize]);
            if key_name.to_ascii_lowercase().ends_with(".exe") {
                if let Some(p) = lookup_in_hive(hive, &key_name) {
                    if !out.contains(&p) {
                        out.push(p);
                    }
                }
            }
        }
        unsafe { RegCloseKey(hkey) };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_app_is_one_absolute_program_with_the_requested_name() {
        let lookup = |value: &str| program(&wide(OsStr::new(value)), "viewer.exe");
        let expected = PathBuf::from(r"C:\View Suite\Viewer.exe");
        assert_eq!(
            lookup(r#""C:\View Suite\Viewer.exe""#),
            Some(expected.clone())
        );
        assert_eq!(lookup(r"C:\View Suite\Viewer.exe"), Some(expected));
        for bad in [
            r"C:\other.exe",
            r"viewer.exe",
            r"\\host\docs\viewer.exe",
            r#""C:\viewer.exe" --run"#,
            "C:\\viewer.exe\0--other",
            r"C:\viewer.exe:ads",
        ] {
            assert!(lookup(bad).is_none());
        }
    }
}
