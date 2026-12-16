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

pub(super) fn machine_path(name: &str) -> Option<PathBuf> {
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
    const MACHINE: isize = -2147483646;
    const STRING_ONLY: u32 = 2;
    let subkey = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{name}");
    let subkey = wide(OsStr::new(&subkey));
    let mut value = vec![0u16; MAX_PATH_UNITS];
    let mut bytes = std::mem::size_of_val(value.as_slice()) as u32;
    let status = unsafe {
        RegGetValueW(
            MACHINE,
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
