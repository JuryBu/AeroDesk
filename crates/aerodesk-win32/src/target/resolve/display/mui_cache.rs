use super::{literal_disk_file, wide, Query, Rank, ResolveError};
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

const CACHE_KEY: &str =
    r"Software\Classes\Local Settings\Software\Microsoft\Windows\Shell\MuiCache";
const CACHE_VALUE_SUFFIX: &str = ".FriendlyAppName";

#[link(name = "advapi32")]
extern "system" {
    fn RegOpenKeyExW(
        key: isize,
        subkey: *const u16,
        options: u32,
        sam: u32,
        result: *mut isize,
    ) -> u32;
    fn RegEnumValueW(
        key: isize,
        index: u32,
        name: *mut u16,
        name_len: *mut u32,
        reserved: *mut u32,
        kind: *mut u32,
        data: *mut u8,
        data_bytes: *mut u32,
    ) -> u32;
    fn RegCloseKey(key: isize) -> u32;
}

struct Key(isize);

impl Drop for Key {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}

fn cache_path(name: &str) -> Option<PathBuf> {
    let suffix_start = name.len().checked_sub(CACHE_VALUE_SUFFIX.len())?;
    if !name
        .get(suffix_start..)?
        .eq_ignore_ascii_case(CACHE_VALUE_SUFFIX)
    {
        return None;
    }
    let path = literal_disk_file(name.get(..suffix_start)?)?;
    path.extension()?
        .to_str()?
        .eq_ignore_ascii_case("exe")
        .then(|| path.to_owned())
}

pub(super) fn exact_paths(
    query: &Query,
    allowed: &impl Fn() -> bool,
) -> Result<Vec<PathBuf>, ResolveError> {
    const MAX_VALUES: u32 = 4096;
    const HKCU: isize = -2147483647;
    const KEY_QUERY_VALUE: u32 = 1;
    const REG_SZ: u32 = 1;
    const ERROR_MORE_DATA: u32 = 234;
    const ERROR_NO_MORE_ITEMS: u32 = 259;

    if !allowed() {
        return Err(super::stopped());
    }
    let mut handle = 0;
    let subkey = wide(OsStr::new(CACHE_KEY));
    if unsafe { RegOpenKeyExW(HKCU, subkey.as_ptr(), 0, KEY_QUERY_VALUE, &mut handle) } != 0 {
        return Ok(Vec::new());
    }
    let key = Key(handle);
    let mut name = [0u16; 4096];
    let mut data = [0u16; 1024];
    let mut paths = Vec::new();
    for index in 0..=MAX_VALUES {
        if !allowed() {
            return Err(super::stopped());
        }
        let mut name_len = name.len() as u32;
        let mut data_bytes = std::mem::size_of_val(&data) as u32;
        let mut kind = 0;
        let status = unsafe {
            RegEnumValueW(
                key.0,
                index,
                name.as_mut_ptr(),
                &mut name_len,
                std::ptr::null_mut(),
                &mut kind,
                data.as_mut_ptr().cast(),
                &mut data_bytes,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            return Ok(paths);
        }
        if index == MAX_VALUES || (status != 0 && status != ERROR_MORE_DATA) {
            break;
        }
        if status != 0 || kind != REG_SZ || data_bytes < 2 || data_bytes % 2 != 0 {
            continue;
        }
        let Some(label) = data
            .get(..data_bytes as usize / 2)
            .and_then(|units| units.strip_suffix(&[0]))
        else {
            continue;
        };
        if label.contains(&0)
            || query.rank(&OsString::from_wide(label).to_string_lossy()) != Some(Rank::Exact)
        {
            continue;
        }
        let Some(name) = name
            .get(..name_len as usize)
            .and_then(|units| String::from_utf16(units).ok())
        else {
            continue;
        };
        paths.extend(cache_path(&name));
    }
    Err(ResolveError::invalid(
        "无法完整核对历史应用名称，请指定精确 .exe 路径",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_keys_identify_only_literal_exe_paths_and_friendly_names() {
        assert_eq!(
            cache_path(r"C:\Example Tools\Fable.exe.FriendlyAppName"),
            Some(PathBuf::from(r"C:\Example Tools\Fable.exe"))
        );
        for bad in [
            r"C:\Example\Fable.exe.ApplicationCompany",
            r"C:\Example\Fable.cmd.FriendlyAppName",
            r"C:\Example\Fable.exe --flag.FriendlyAppName",
            r"C:\Example\Fable.exe:zone.FriendlyAppName",
            r"\\example\share\Fable.exe.FriendlyAppName",
            r"..\Fable.exe.FriendlyAppName",
            r"ms-settings:about.FriendlyAppName",
        ] {
            assert_eq!(cache_path(bad), None);
        }
    }
}
