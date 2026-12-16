use self::matching::{Query, Rank};
use super::{
    app_paths, checked_executable, fixed_disk, forbidden_image, literal_disk_file, packages,
    verify_program_origin, wide, LaunchTarget, ResolveError,
};
use crate::target::catalog::ScanError;
use crate::target::shell;
use aerodesk_protocol::{ErrorCode, NextHint};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::Read;
use std::os::windows::{ffi::OsStringExt, fs::MetadataExt};
use std::path::{Path, PathBuf};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_REPARSE_POINT};

mod matching;
mod mui_cache;

const MAX_LNK_BYTES: usize = 512 * 1024;
const MAX_VERSION_INFO_BYTES: usize = 1024 * 1024;
const MAX_START_MENU_DEPTH: usize = 4;
const MAX_SHORTCUT_ENTRIES: usize = 4096;
type NativeMatches = Vec<(Rank, Result<PathBuf, ResolveError>)>;

fn stopped() -> ResolveError {
    ResolveError::invalid("控制已撤销，未解析应用路径")
}

fn is_plain_entry(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_OFFLINE.0) == 0
}

fn plain_local_path(path: &Path) -> bool {
    if path.to_str().and_then(literal_disk_file).is_none() || !fixed_disk(path, false) {
        return false;
    }
    let parents: Vec<_> = path.ancestors().take(66).collect();
    parents.len() < 66
        && parents
            .iter()
            .rev()
            .skip(1)
            .all(|part| fs::symlink_metadata(part).is_ok_and(|meta| is_plain_entry(&meta)))
}

/// Normalizes a display-name query or metadata label for exact Unicode case-insensitive matching
/// without collapsing distinct punctuation tokens or doing loose substring guesses.
pub(super) fn normalize_alias(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Splits bilingual / multi-segment window titles (e.g. `"应用名 · AppName"`) into normalized
/// complete brand segments suitable for exact alias matching.
fn brand_segments(title: &str) -> Vec<String> {
    let mut out = Vec::new();
    let full = normalize_alias(title);
    if full.chars().count() >= 2 {
        out.push(full);
    }
    for chunk in title.split(['·', '•', '|', '—', '–']) {
        for sub in chunk.split(" - ") {
            let norm = normalize_alias(sub);
            if norm.chars().count() >= 2 && !out.contains(&norm) {
                out.push(norm);
            }
        }
    }
    out
}

fn is_generic_document_host(app: &str) -> bool {
    matches!(
        app.to_ascii_lowercase().as_str(),
        "chrome.exe"
            | "msedge.exe"
            | "firefox.exe"
            | "brave.exe"
            | "vivaldi.exe"
            | "opera.exe"
            | "notepad.exe"
            | "notepad++.exe"
            | "code.exe"
            | "cursor.exe"
            | "devenv.exe"
            | "winword.exe"
            | "excel.exe"
            | "powerpnt.exe"
            | "wps.exe"
            | "acrobat.exe"
            | "acrord32.exe"
            | "explorer.exe"
            | "windowsterminal.exe"
            | "cmd.exe"
            | "powershell.exe"
            | "pwsh.exe"
    )
}

fn is_uninstall_or_helper_label(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.contains("卸载")
        || lower.contains("uninstall")
        || lower.starts_with("unins")
        || lower.contains("updater")
        || lower.contains("setup")
}

/// Reads PE `ProductName` and `FileDescription` strings via native `version.dll`
/// (strictly read-only, bounded to 1 MiB version resource).
pub(super) fn read_pe_display_names(path: &Path) -> Vec<String> {
    #[link(name = "version")]
    extern "system" {
        fn GetFileVersionInfoSizeW(file: *const u16, handle: *mut u32) -> u32;
        fn GetFileVersionInfoW(file: *const u16, handle: u32, len: u32, data: *mut u8) -> i32;
        fn VerQueryValueW(
            block: *const u8,
            sub_block: *const u16,
            buffer: *mut *const u8,
            len: *mut u32,
        ) -> i32;
    }

    if !plain_local_path(path) {
        return Vec::new();
    }
    let wide_path = wide(path.as_os_str());
    let mut handle = 0u32;
    let size = unsafe { GetFileVersionInfoSizeW(wide_path.as_ptr(), &mut handle) } as usize;
    if size == 0 || size > MAX_VERSION_INFO_BYTES {
        return Vec::new();
    }
    let mut buf = vec![0u8; size];
    if unsafe { GetFileVersionInfoW(wide_path.as_ptr(), 0, size as u32, buf.as_mut_ptr()) } == 0 {
        return Vec::new();
    }

    let mut translations: Vec<(u16, u16)> = Vec::new();
    let trans_key = wide(OsStr::new(r"\VarFileInfo\Translation"));
    let mut ptr: *const u8 = std::ptr::null();
    let mut len: u32 = 0;
    if unsafe { VerQueryValueW(buf.as_ptr(), trans_key.as_ptr(), &mut ptr, &mut len) } != 0
        && !ptr.is_null()
        && len >= 4
    {
        let count = (len as usize / 4).min(8);
        let slice = unsafe { std::slice::from_raw_parts(ptr, count * 4) };
        for chunk in slice.chunks_exact(4) {
            let lang = u16::from_le_bytes([chunk[0], chunk[1]]);
            let cp = u16::from_le_bytes([chunk[2], chunk[3]]);
            if !translations.contains(&(lang, cp)) {
                translations.push((lang, cp));
            }
        }
    }
    for fallback in [(0x0409u16, 0x04B0u16), (0x0804u16, 0x04B0u16)] {
        if !translations.contains(&fallback) {
            translations.push(fallback);
        }
    }

    let mut names = Vec::new();
    for (lang, cp) in translations {
        for field in ["ProductName", "FileDescription"] {
            let query = format!(r"\StringFileInfo\{lang:04x}{cp:04x}\{field}");
            let wide_q = wide(OsStr::new(&query));
            let mut vptr: *const u8 = std::ptr::null();
            let mut vlen: u32 = 0;
            if unsafe { VerQueryValueW(buf.as_ptr(), wide_q.as_ptr(), &mut vptr, &mut vlen) } != 0
                && !vptr.is_null()
                && vlen > 0
                && (vlen as usize) <= 512
            {
                let units =
                    unsafe { std::slice::from_raw_parts(vptr.cast::<u16>(), vlen as usize) };
                let trimmed = units.split(|&u| u == 0).next().unwrap_or(&[]);
                let text = OsString::from_wide(trimmed)
                    .to_string_lossy()
                    .trim()
                    .to_string();
                if text.chars().count() >= 2 && !names.iter().any(|existing| existing == &text) {
                    names.push(text);
                }
            }
        }
    }
    names
}

/// Minimal, strictly read-only pure-Rust `[MS-SHLLINK]` `.lnk` parser.
/// Extracts a local fixed-disk `.exe` path ONLY when the shortcut carries ZERO command-line arguments.
pub(super) fn parse_no_arg_lnk_target(bytes: &[u8]) -> Option<PathBuf> {
    if bytes.len() < 76 || bytes.len() > MAX_LNK_BYTES {
        return None;
    }
    let header_size = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    if header_size != 0x4C {
        return None;
    }
    // Standard ShellLink CLSID: 00021401-0000-0000-C000-000000000046
    const SHELL_LINK_CLSID: [u8; 16] = [
        0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x46,
    ];
    if bytes[4..20] != SHELL_LINK_CLSID {
        return None;
    }
    let flags = u32::from_le_bytes(bytes[20..24].try_into().ok()?);
    const HAS_LINK_TARGET_ID_LIST: u32 = 1 << 0;
    const HAS_LINK_INFO: u32 = 1 << 1;
    const HAS_NAME: u32 = 1 << 2;
    const HAS_RELATIVE_PATH: u32 = 1 << 3;
    const HAS_WORKING_DIR: u32 = 1 << 4;
    const HAS_ARGUMENTS: u32 = 1 << 5;
    const IS_UNICODE: u32 = 1 << 7;
    const FORCE_NO_LINK_INFO: u32 = 1 << 8;

    if flags & HAS_LINK_INFO == 0 || flags & FORCE_NO_LINK_INFO != 0 {
        return None;
    }
    let mut pos = 76usize;
    if flags & HAS_LINK_TARGET_ID_LIST != 0 {
        if pos + 2 > bytes.len() {
            return None;
        }
        let id_list_size = u16::from_le_bytes(bytes[pos..pos + 2].try_into().ok()?) as usize;
        pos = pos.checked_add(2)?.checked_add(id_list_size)?;
        if pos > bytes.len() {
            return None;
        }
    }

    // Parse LinkInfo structure strictly per [MS-SHLLINK §2.3] (LocalBasePath + CommonPathSuffix).
    if pos + 28 > bytes.len() {
        return None;
    }
    let link_info_start = pos;
    let link_info_size = u32::from_le_bytes(bytes[pos..pos + 4].try_into().ok()?) as usize;
    let link_info_header_size =
        u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
    let link_info_flags = u32::from_le_bytes(bytes[pos + 8..pos + 12].try_into().ok()?);
    if link_info_size < 28
        || (link_info_header_size != 0x1C && link_info_header_size < 0x24)
        || link_info_header_size > link_info_size
        || link_info_start.checked_add(link_info_size)? > bytes.len()
    {
        return None;
    }
    // Require VolumeIDAndLocalBasePath (bit 0)
    if link_info_flags & 1 == 0 {
        return None;
    }
    let li = &bytes[link_info_start..link_info_start + link_info_size];

    let read_u32_field = |off: usize| -> Option<usize> {
        Some(u32::from_le_bytes(li.get(off..off + 4)?.try_into().ok()?) as usize)
    };
    let mut declared_offsets: Vec<usize> = Vec::with_capacity(6);
    let mut offset_fields: Vec<usize> = vec![12, 16, 20, 24];
    if link_info_header_size >= 0x24 {
        offset_fields.push(28);
        offset_fields.push(32);
    }
    for field in offset_fields {
        let off = read_u32_field(field)?;
        if off == 0 {
            continue;
        }
        if off < link_info_header_size || off >= li.len() || declared_offsets.contains(&off) {
            return None;
        }
        declared_offsets.push(off);
    }
    let slice_end_for = |start: usize| -> usize {
        declared_offsets
            .iter()
            .copied()
            .filter(|&o| o > start)
            .min()
            .unwrap_or(li.len())
    };

    let read_link_component = |ansi_field: usize, unicode_field: usize| -> Option<String> {
        if link_info_header_size >= 0x24 && unicode_field + 4 <= link_info_header_size {
            let uoff = read_u32_field(unicode_field)?;
            if uoff != 0 {
                let end = slice_end_for(uoff);
                let mut units = Vec::new();
                let mut cur = uoff;
                let mut found_nul = false;
                while cur + 1 < end {
                    let u = u16::from_le_bytes([li[cur], li[cur + 1]]);
                    if u == 0 {
                        found_nul = true;
                        break;
                    }
                    units.push(u);
                    cur += 2;
                }
                if !found_nul {
                    return None;
                }
                return Some(OsString::from_wide(&units).to_string_lossy().into_owned());
            }
        }
        let aoff = read_u32_field(ansi_field)?;
        if aoff == 0 {
            return None;
        }
        let end = slice_end_for(aoff);
        let slice = &li[aoff..end];
        let nul = slice.iter().position(|&b| b == 0)?;
        let raw = &slice[..nul];
        // Without OS ACP decoding, accept strictly ASCII bytes to avoid misinterpreting CP936/ANSI.
        if !raw.is_ascii() {
            return None;
        }
        std::str::from_utf8(raw).ok().map(str::to_owned)
    };

    let base = read_link_component(16, 28)?;
    let suffix = read_link_component(24, 32)?;
    let extracted = Some(format!("{base}{suffix}"));
    pos = link_info_start + link_info_size;

    // Verify optional StringData: if HAS_ARGUMENTS is set, arguments MUST be empty.
    if flags & HAS_ARGUMENTS != 0 {
        let unicode = flags & IS_UNICODE != 0;
        let read_string_data = |cursor: &mut usize| -> Option<String> {
            if *cursor + 2 > bytes.len() {
                return None;
            }
            let count = u16::from_le_bytes(bytes[*cursor..*cursor + 2].try_into().ok()?) as usize;
            *cursor += 2;
            if unicode {
                let byte_len = count.checked_mul(2)?;
                if *cursor + byte_len > bytes.len() {
                    return None;
                }
                let units: Vec<u16> = bytes[*cursor..*cursor + byte_len]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                *cursor += byte_len;
                Some(OsString::from_wide(&units).to_string_lossy().into_owned())
            } else {
                if *cursor + count > bytes.len() {
                    return None;
                }
                let s = String::from_utf8_lossy(&bytes[*cursor..*cursor + count]).into_owned();
                *cursor += count;
                Some(s)
            }
        };
        for flag in [HAS_NAME, HAS_RELATIVE_PATH, HAS_WORKING_DIR] {
            if flags & flag != 0 {
                let _ = read_string_data(&mut pos)?;
            }
        }
        let args = read_string_data(&mut pos)?;
        if !args.trim().is_empty() {
            return None;
        }
    }

    let raw_target = extracted?;
    let path = literal_disk_file(raw_target.trim())?;
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        .then(|| path.to_owned())
}

fn scan_shortcuts(
    dir: &Path,
    depth: usize,
    query: &Query,
    allowed: &impl Fn() -> bool,
    remaining: &mut usize,
    out: &mut NativeMatches,
) -> Result<(), ResolveError> {
    if !allowed() {
        return Err(stopped());
    }
    if depth > MAX_START_MENU_DEPTH {
        return Ok(());
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries {
        if !allowed() {
            return Err(stopped());
        }
        *remaining = remaining.checked_sub(1).ok_or_else(|| {
            ResolveError::invalid("应用快捷方式过多，未能完整排除重名，请指定精确 .exe 路径")
        })?;
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !is_plain_entry(&meta) {
            continue;
        }
        if meta.is_dir() {
            scan_shortcuts(&path, depth + 1, query, allowed, remaining, out)?;
            continue;
        }
        if !meta.is_file() || meta.len() > MAX_LNK_BYTES as u64 {
            continue;
        }
        let is_lnk = path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"));
        if !is_lnk {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(OsStr::to_str) else {
            continue;
        };
        if is_uninstall_or_helper_label(stem) {
            continue;
        }
        let rank = query.rank(stem);
        if rank.is_none() && query.aliases.is_none() {
            continue;
        }
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        if file
            .take(MAX_LNK_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .is_ok()
        {
            if let Some(target) = parse_no_arg_lnk_target(&bytes) {
                if query.aliases.is_some() {
                    record_bilingual_image(
                        &target,
                        rank,
                        query,
                        &read_pe_display_names(&target),
                        Some(&path),
                        out,
                    );
                } else if let Some(rank) = rank {
                    out.push((rank, verify_program_origin(&path).map(|()| target)));
                }
            }
        }
    }
    Ok(())
}

fn shortcut_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let appdata = PathBuf::from(appdata);
        roots.push(appdata.join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar"));
        roots.push(appdata.join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Some(progdata) = std::env::var_os("ProgramData") {
        roots.push(PathBuf::from(progdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    roots
}

fn desktop_roots() -> impl Iterator<Item = PathBuf> {
    #[link(name = "shell32")]
    extern "system" {
        fn SHGetFolderPathW(
            parent: isize,
            folder: i32,
            token: isize,
            flags: u32,
            path: *mut u16,
        ) -> i32;
    }
    const DESKTOP: i32 = 16;
    const COMMON_DESKTOP: i32 = 25;
    const DONT_VERIFY: i32 = 0x4000;
    [DESKTOP, COMMON_DESKTOP].into_iter().filter_map(|folder| {
        let mut buffer = [0u16; 260];
        let status =
            unsafe { SHGetFolderPathW(0, DONT_VERIFY | folder, 0, 0, buffer.as_mut_ptr()) };
        if status != 0 {
            return None;
        }
        let end = buffer.iter().position(|unit| *unit == 0)?;
        Some(PathBuf::from(OsString::from_wide(&buffer[..end])))
    })
}

/// Parses an Uninstall `DisplayIcon` value (`"C:\Path\App.exe",0` or `C:\Path\App.exe,-1`) into
/// a strict local fixed-disk `.exe` path, rejecting installers/uninstallers and command arguments.
pub(super) fn parse_uninstall_icon_exe(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path_part = if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let after = rest[end + 1..].trim();
        if !after.is_empty() {
            after.strip_prefix(',')?.trim().parse::<i32>().ok()?;
        }
        &rest[..end]
    } else {
        match trimmed.rfind(',') {
            Some(comma) if trimmed[comma + 1..].trim().parse::<i32>().is_ok() => {
                trimmed[..comma].trim()
            }
            _ => trimmed,
        }
    };
    let path = literal_disk_file(path_part)?;
    let file_name = path.file_name().and_then(OsStr::to_str)?;
    if !path
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        || is_uninstall_or_helper_label(file_name)
    {
        return None;
    }
    Some(path.to_owned())
}

fn scan_uninstall_registry(
    query: &Query,
    allowed: &impl Fn() -> bool,
    matches: &mut NativeMatches,
) {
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
        fn RegGetValueW(
            key: isize,
            subkey: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut u16,
            size: *mut u32,
        ) -> u32;
        fn RegCloseKey(key: isize) -> u32;
    }

    const HKCU: isize = -2147483647;
    const HKLM: isize = -2147483646;
    const KEY_READ: u32 = 0x20019;
    const RRF_RT_REG_SZ: u32 = 2;

    let read_str = |root: isize, sub: &[u16], val_name: &str| -> Option<String> {
        let vn = wide(OsStr::new(val_name));
        let mut buf = [0u16; 1024];
        let mut bytes = std::mem::size_of_val(&buf) as u32;
        let st = unsafe {
            RegGetValueW(
                root,
                sub.as_ptr(),
                vn.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr(),
                &mut bytes,
            )
        };
        if st != 0 || bytes < 2 || bytes % 2 != 0 {
            return None;
        }
        let units = buf.get(..bytes as usize / 2)?;
        let trimmed = units.split(|&u| u == 0).next().unwrap_or(&[]);
        Some(OsString::from_wide(trimmed).to_string_lossy().into_owned())
    };

    let roots = [
        (HKCU, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall"),
        (HKLM, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall"),
        (
            HKLM,
            r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
    ];

    for (hive, path_str) in roots {
        if !allowed() {
            break;
        }
        let sub_w = wide(OsStr::new(path_str));
        let mut hkey: isize = 0;
        if unsafe { RegOpenKeyExW(hive, sub_w.as_ptr(), 0, KEY_READ, &mut hkey) } != 0 {
            continue;
        }
        let mut index = 0u32;
        while allowed() && index < 2048 {
            let mut name_buf = [0u16; 256];
            let mut name_len = name_buf.len() as u32;
            let st = unsafe {
                RegEnumKeyExW(
                    hkey,
                    index,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            index += 1;
            if st != 0 {
                break;
            }
            let mut sub_z = Vec::with_capacity(name_len as usize + 1);
            let Some(name) = name_buf.get(..name_len as usize) else {
                continue;
            };
            sub_z.extend_from_slice(name);
            sub_z.push(0);
            if let Some(dn) = read_str(hkey, &sub_z, "DisplayName") {
                if !is_uninstall_or_helper_label(&dn) {
                    let Some(rank) = query.rank(&dn) else {
                        continue;
                    };
                    if let Some(icon) = read_str(hkey, &sub_z, "DisplayIcon") {
                        if let Some(exe) = parse_uninstall_icon_exe(&icon) {
                            // Require independent corroboration (stem or PE ProductName/FileDescription)
                            // so a shared icon-only executable never impersonates or creates ambiguity.
                            let stem_ok = exe
                                .file_stem()
                                .and_then(OsStr::to_str)
                                .is_some_and(|stem| matching::equal(stem, &dn));
                            let pe_ok = stem_ok
                                || read_pe_display_names(&exe)
                                    .iter()
                                    .any(|label| matching::equal(label, &dn));
                            if pe_ok {
                                record_image(exe, Some(rank), query, matches);
                            }
                        }
                    }
                }
            }
        }
        unsafe { RegCloseKey(hkey) };
    }
}

fn record_bilingual_image(
    path: &Path,
    guess: Option<Rank>,
    query: &Query,
    names: &[String],
    shortcut: Option<&Path>,
    matches: &mut NativeMatches,
) {
    let stem_rank = path
        .file_stem()
        .and_then(OsStr::to_str)
        .and_then(|stem| query.rank(stem));
    for rank in guess
        .into_iter()
        .chain(stem_rank)
        .chain(names.iter().filter_map(|label| query.rank(label)))
    {
        let verified = shortcut.map_or(Ok(()), verify_program_origin);
        matches.push((rank, verified.map(|()| path.to_owned())));
    }
}

fn record_image(path: PathBuf, guess: Option<Rank>, query: &Query, matches: &mut NativeMatches) {
    if query.aliases.is_some() {
        record_bilingual_image(
            &path,
            guess,
            query,
            &read_pe_display_names(&path),
            None,
            matches,
        );
        return;
    }
    let name_rank = guess
        .into_iter()
        .chain(
            path.file_stem()
                .and_then(OsStr::to_str)
                .and_then(|stem| query.rank(stem)),
        )
        .min();
    let rank = if name_rank == Some(Rank::Exact) {
        name_rank
    } else {
        name_rank
            .into_iter()
            .chain(
                read_pe_display_names(&path)
                    .iter()
                    .filter_map(|label| query.rank(label)),
            )
            .min()
    };
    if let Some(rank) = rank {
        matches.push((rank, Ok(path)));
    }
}

fn same_target(left: &LaunchTarget, right: &LaunchTarget) -> bool {
    match (left, right) {
        (LaunchTarget::Native(left), LaunchTarget::Native(right)) => {
            left.file_id == right.file_id && (left.file_id.1 != 0 || left.path == right.path)
        }
        (LaunchTarget::Packaged(left), LaunchTarget::Packaged(right)) => {
            left.id.eq_ignore_ascii_case(&right.id)
        }
        _ => false,
    }
}

fn remember(choices: &mut Vec<LaunchTarget>, candidate: LaunchTarget) {
    if choices.len() < 3 && !choices.iter().any(|other| same_target(other, &candidate)) {
        choices.push(candidate);
    }
}

fn candidate_name(target: &LaunchTarget) -> String {
    match target {
        LaunchTarget::Native(exec) => exec.path.display().to_string(),
        LaunchTarget::Packaged(app) => format!("{}（应用包 {}）", app.label, app.id),
    }
}

fn resolve_pair(
    aliases: &[String; 2],
    native: &NativeMatches,
    packaged: &[(Rank, &packages::PackagedApp)],
    allowed: &impl Fn() -> bool,
) -> Result<LaunchTarget, ResolveError> {
    if aliases
        .iter()
        .any(|part| forbidden_image(&format!("{}.exe", matching::compact(part))))
    {
        return Err(ResolveError::forbidden(
            "双语名称中包含受保护的程序，未启动",
        ));
    }
    let first = resolve_tier(
        &aliases[0],
        Rank::FirstAlias,
        native,
        packaged,
        false,
        allowed,
    )?;
    let second = resolve_tier(
        &aliases[1],
        Rank::SecondAlias,
        native,
        packaged,
        false,
        allowed,
    )?;
    match (first, second) {
        (Some(left), Some(right)) if same_target(&left, &right) => Ok(left),
        (Some(left), Some(right)) => Err(ResolveError {
            code: ErrorCode::AmbiguousTarget,
            message: format!(
                "两个名称指向不同的应用：{} / {}。请核对完整名称，未启动",
                candidate_name(&left),
                candidate_name(&right)
            ),
            next: NextHint::Disambiguate,
        }),
        _ => Err(ResolveError::invalid(
            "无法确认两个名称指向同一应用，请使用准确的单个应用名或 .exe 路径，未启动",
        )),
    }
}

fn resolve_tier(
    raw_query: &str,
    rank: Rank,
    native: &NativeMatches,
    packaged: &[(Rank, &packages::PackagedApp)],
    with_document: bool,
    allowed: &impl Fn() -> bool,
) -> Result<Option<LaunchTarget>, ResolveError> {
    resolve_candidates(
        raw_query,
        rank,
        native,
        packaged,
        with_document,
        allowed,
        None,
    )
}

fn resolve_candidates(
    raw_query: &str,
    rank: Rank,
    native: &NativeMatches,
    packaged: &[(Rank, &packages::PackagedApp)],
    with_document: bool,
    allowed: &impl Fn() -> bool,
    exact: Option<super::Executable>,
) -> Result<Option<LaunchTarget>, ResolveError> {
    let mut choices = Vec::new();
    if let Some(executable) = exact {
        remember(&mut choices, LaunchTarget::Native(executable));
    }
    for &(candidate_rank, app) in packaged {
        if !allowed() {
            return Err(stopped());
        }
        if candidate_rank != rank {
            continue;
        }
        if packages::blocked(app) || app.exe_name.as_deref().is_some_and(forbidden_image) {
            return Err(ResolveError::forbidden(
                "匹配到受保护的应用包，请由本人处理",
            ));
        }
        remember(&mut choices, LaunchTarget::Packaged((*app).clone()));
    }
    let mut seen_paths = HashSet::new();
    for (candidate_rank, observed) in native {
        if !allowed() {
            return Err(stopped());
        }
        if *candidate_rank != rank {
            continue;
        }
        let path = match observed {
            Ok(path) => path,
            Err(error) => return Err(ResolveError::forbidden(error.message.clone())),
        };
        if !seen_paths.insert(path) {
            continue;
        }
        let Some(name) = path.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        if forbidden_image(name) {
            return Err(ResolveError::forbidden(
                "匹配到受保护、命令解释或提权程序，请由本人处理",
            ));
        }
        if !name.to_ascii_lowercase().ends_with(".exe") || is_uninstall_or_helper_label(name) {
            continue;
        }
        if !fixed_disk(path, false) {
            return Err(ResolveError::forbidden("启动只接受本机固定磁盘上的程序"));
        }
        if !plain_local_path(path) || !path.is_file() {
            continue;
        }
        if !allowed() {
            return Err(stopped());
        }
        let verified = checked_executable(path, name, with_document);
        if !allowed() {
            return Err(stopped());
        }
        match verified {
            Ok(exec) => remember(&mut choices, LaunchTarget::Native(exec)),
            Err(error) if error.code == ErrorCode::HardForbidden => return Err(error),
            Err(_) => {}
        }
    }
    if !allowed() {
        return Err(stopped());
    }
    if choices.len() > 1 {
        let names: Vec<_> = choices.iter().map(candidate_name).collect();
        return Err(ResolveError {
            code: ErrorCode::AmbiguousTarget,
            message: format!(
                "显示名「{raw_query}」匹配到多个应用（候选：{}），请核对具体应用；桌面程序可指定实际 .exe 路径",
                names.join(" / ")
            ),
            next: NextHint::Disambiguate,
        });
    }
    if with_document && matches!(choices.first(), Some(LaunchTarget::Packaged(_))) {
        return Err(ResolveError::invalid(
            "应用包不接受 document，请指定实际的普通文档阅读程序",
        ));
    }
    Ok(choices.pop())
}

fn corroborates_history(path: &Path, query: &Query) -> bool {
    path.file_stem()
        .and_then(OsStr::to_str)
        .is_some_and(|stem| query.rank(stem) == Some(Rank::Exact))
        || read_pe_display_names(path)
            .iter()
            .any(|name| query.rank(name) == Some(Rank::Exact))
}

pub(super) fn resolve_by_display_name(
    raw_query: &str,
    with_document: bool,
    allowed: &impl Fn() -> bool,
    packages: &[super::packages::PackagedApp],
    exact: Option<super::Executable>,
) -> Result<super::LaunchTarget, ResolveError> {
    if !allowed() {
        return Err(stopped());
    }
    let normalized = normalize_alias(raw_query);
    let compact = matching::compact(raw_query);
    if compact.is_empty() || normalized.len() > 1024 {
        return Err(ResolveError::invalid("app 需要一个完整的应用名"));
    }
    if forbidden_image(&format!("{compact}.exe")) {
        return Err(ResolveError::forbidden("不代开受保护、提权或命令执行程序"));
    }

    let query = Query::new(raw_query, with_document);
    let mut native = Vec::new();
    let mut titles = Vec::new();
    let mut images = HashSet::new();
    match shell::list_running_app_summaries(allowed) {
        Ok(running) => {
            for summary in running {
                if !allowed() {
                    return Err(stopped());
                }
                if !with_document
                    && !is_generic_document_host(&summary.app)
                    && summary
                        .titles
                        .iter()
                        .any(|title| brand_segments(title).iter().any(|part| part == &normalized))
                {
                    titles.push((Rank::Exact, Ok(summary.image_path.clone())));
                }
                if images.insert(summary.image_path.clone()) {
                    let guess = query
                        .rank(&summary.stem)
                        .into_iter()
                        .chain(query.rank(&summary.app))
                        .min();
                    record_image(summary.image_path, guess, &query, &mut native);
                }
            }
        }
        Err(ScanError::Stopped) => return Err(stopped()),
        Err(ScanError::Windows(_)) => {}
    }
    for path in app_paths::all_registered_paths(allowed) {
        if !allowed() {
            return Err(stopped());
        }
        if images.insert(path.clone()) {
            record_image(path, None, &query, &mut native);
        }
    }
    let mut remaining = MAX_SHORTCUT_ENTRIES;
    for (root, depth) in shortcut_roots()
        .into_iter()
        .map(|root| (root, 0))
        .chain(desktop_roots().map(|root| (root, MAX_START_MENU_DEPTH)))
    {
        if !allowed() {
            return Err(stopped());
        }
        if plain_local_path(&root) {
            scan_shortcuts(&root, depth, &query, allowed, &mut remaining, &mut native)?;
        }
    }
    scan_uninstall_registry(&query, allowed, &mut native);
    let mut packaged = Vec::new();
    for app in packages {
        if !allowed() {
            return Err(stopped());
        }
        if let Some(rank) = query.rank(&app.label) {
            packaged.push((rank, app));
        }
        if query.aliases.is_some() {
            if let Some(rank @ (Rank::FirstAlias | Rank::SecondAlias)) = app
                .exe_name
                .as_deref()
                .and_then(|name| Path::new(name).file_stem())
                .and_then(OsStr::to_str)
                .and_then(|stem| query.rank(stem))
            {
                packaged.push((rank, app));
            }
        }
    }
    if let Some(target) = resolve_candidates(
        raw_query,
        Rank::Exact,
        &native,
        &packaged,
        with_document,
        allowed,
        exact,
    )? {
        return Ok(target);
    }
    if let Some(aliases) = &query.aliases {
        return resolve_pair(aliases, &native, &packaged, allowed);
    }
    if !with_document {
        for path in mui_cache::exact_paths(&query, allowed)? {
            if !allowed() {
                return Err(stopped());
            }
            if corroborates_history(&path, &query) {
                titles.push((Rank::Exact, Ok(path)));
            }
        }
        if let Some(target) = resolve_tier(raw_query, Rank::Exact, &titles, &[], false, allowed)? {
            return Ok(target);
        }
        for rank in [Rank::Partial, Rank::Words] {
            if let Some(target) = resolve_tier(raw_query, rank, &native, &packaged, false, allowed)?
            {
                return Ok(target);
            }
        }
    }
    Err(ResolveError::invalid(format!(
        "无法唯一解析应用名「{raw_query}」；请核对完整应用名，或指定实际 .exe 的本机绝对路径"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example_package(id: &str, exe: Option<&str>) -> packages::PackagedApp {
        packages::PackagedApp {
            id: id.to_owned(),
            label: "Fable Field".to_owned(),
            exe_name: exe.map(str::to_owned),
        }
    }

    #[test]
    fn both_labels_must_each_be_unique_and_prove_the_same_executable_or_package() {
        let aliases = ["星舟阅读".to_owned(), "StarBook".to_owned()];
        let target = example_package("Example.Reader_0123456789abc!Main", Some("starbook.exe"));
        let other = example_package("Example.Reader_0123456789abc!Other", Some("starbook.exe"));
        let good = [(Rank::FirstAlias, &target), (Rank::SecondAlias, &target)];
        assert!(matches!(
            resolve_pair(&aliases, &vec![], &good, &|| true),
            Ok(LaunchTarget::Packaged(_))
        ));
        assert!(resolve_pair(&aliases, &vec![], &good, &|| false).is_err());
        for incomplete in [&good[..1], &good[1..], &good[..0]] {
            assert_eq!(
                resolve_pair(&aliases, &vec![], incomplete, &|| true)
                    .err()
                    .unwrap()
                    .code,
                ErrorCode::InvalidParams
            );
        }
        for conflict in [
            vec![good[0], (Rank::SecondAlias, &other)],
            vec![good[0], good[1], (Rank::FirstAlias, &other)],
            vec![good[0], good[1], (Rank::SecondAlias, &other)],
        ] {
            assert_eq!(
                resolve_pair(&aliases, &vec![], &conflict, &|| true)
                    .err()
                    .unwrap()
                    .code,
                ErrorCode::AmbiguousTarget
            );
        }
        let forbidden = vec![(Rank::SecondAlias, Ok(PathBuf::from(r"C:\Example\cmd.exe")))];
        assert_eq!(
            resolve_pair(&aliases, &forbidden, &good, &|| true)
                .err()
                .unwrap()
                .code,
            ErrorCode::HardForbidden
        );
        let hard_name = ["星舟阅读".to_owned(), "powershell".to_owned()];
        assert_eq!(
            resolve_pair(&hard_name, &vec![], &good, &|| true)
                .err()
                .unwrap()
                .code,
            ErrorCode::HardForbidden
        );
    }

    #[test]
    fn bilingual_shortcut_name_and_file_stem_are_distinct_evidence() {
        let query = Query::new("星舟阅读 StarBook", false);
        let path = PathBuf::from(r"C:\Example\StarBook.exe");
        let mut hits = vec![];
        record_image(path, query.rank("星舟阅读"), &query, &mut hits);
        assert!(hits.iter().any(|(rank, _)| *rank == Rank::FirstAlias));
        assert!(hits.iter().any(|(rank, _)| *rank == Rank::SecondAlias));
    }

    #[test]
    fn unrelated_shortcut_and_exe_stems_do_not_hide_a_product_name_collision() {
        let query = Query::new("星舟阅读 StarBook", false);
        let mut matches = vec![];
        let link = std::env::current_exe().unwrap();
        let target = Path::new(r"C:\Example\Unrelated.exe");
        record_bilingual_image(
            target,
            query.rank("Another shortcut"),
            &query,
            &["星舟阅读".into(), "Unrelated product".into()],
            Some(&link),
            &mut matches,
        );
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].0, Rank::FirstAlias);
        assert_eq!(matches[0].1.as_deref().ok(), Some(target));
    }

    #[test]
    fn package_identity_is_not_its_display_name_and_choices_are_capped() {
        let first = example_package("Example.Fable-one_0123456789abc!App", None);
        let same = example_package("example.fable-one_0123456789abc!app", None);
        let second = example_package("Example.Fable-two_0123456789abc!App", None);
        let third = example_package("Example.Fable-three_0123456789abc!App", None);
        let fourth = example_package("Example.Fable-four_0123456789abc!App", None);
        let duplicate = [(Rank::Exact, &first), (Rank::Exact, &same)];
        assert!(matches!(
            resolve_tier(
                "Fable Field",
                Rank::Exact,
                &Vec::new(),
                &duplicate,
                false,
                &|| true
            ),
            Ok(Some(LaunchTarget::Packaged(_)))
        ));
        let candidates = [first, second, third, fourth];
        let hits = candidates
            .iter()
            .map(|app| (Rank::Exact, app))
            .collect::<Vec<_>>();
        let error = resolve_tier(
            "Fable Field",
            Rank::Exact,
            &Vec::new(),
            &hits,
            false,
            &|| true,
        )
        .err()
        .expect("同名不同包需拒绝");
        assert_eq!(error.code, ErrorCode::AmbiguousTarget);
        assert_eq!(error.message.matches("!App").count(), 3);
    }

    #[test]
    fn exact_package_cannot_open_documents_or_hide_a_forbidden_native_hit() {
        let app = example_package("Example.Fable-suite_0123456789abc!App", None);
        let packaged = [(Rank::Exact, &app)];
        let error = resolve_tier(
            "Fable Field",
            Rank::Exact,
            &Vec::new(),
            &packaged,
            true,
            &|| true,
        )
        .err()
        .expect("不能交给包打开文档");
        assert_eq!(error.code, ErrorCode::InvalidParams);
        let native = vec![(Rank::Exact, Ok(PathBuf::from(r"C:\Example\cmd.exe")))];
        let error = resolve_tier(
            "Fable Field",
            Rank::Exact,
            &native,
            &packaged,
            false,
            &|| true,
        )
        .err()
        .expect("同级硬禁优先");
        assert_eq!(error.code, ErrorCode::HardForbidden);
        assert!(resolve_tier(
            "Fable Field",
            Rank::Exact,
            &native,
            &packaged,
            false,
            &|| false
        )
        .is_err());
    }

    #[test]
    fn a_bare_stem_cannot_hide_an_exact_package_collision() {
        let path = std::env::current_exe().unwrap();
        let executed = super::super::Executable {
            name: "example.exe".into(),
            file_id: (1, 1),
            _file: File::open(&path).unwrap(),
            path,
        };
        let mut app = example_package("Example.Reader_0123456789abc!App", Some("reader.exe"));
        app.label = "Example".into();
        let conflict = resolve_candidates(
            "example",
            Rank::Exact,
            &vec![],
            &[(Rank::Exact, &app)],
            false,
            &|| true,
            Some(executed),
        )
        .err()
        .unwrap();
        assert_eq!(conflict.code, ErrorCode::AmbiguousTarget);
    }

    #[test]
    #[ignore = "reads local taskbar and historical labels, never starts software"]
    fn live_app_shortcut_and_history_sources() {
        let mut taskbar = 0;
        for root in shortcut_roots()
            .into_iter()
            .filter(|path| path.ends_with("TaskBar"))
        {
            if !plain_local_path(&root) {
                continue;
            }
            for entry in fs::read_dir(&root).unwrap().flatten() {
                let path = entry.path();
                let Some(label) = path.file_stem().and_then(OsStr::to_str) else {
                    continue;
                };
                let mut results = Vec::new();
                let mut remaining = MAX_SHORTCUT_ENTRIES;
                scan_shortcuts(
                    &root,
                    0,
                    &Query::new(label, false),
                    &|| true,
                    &mut remaining,
                    &mut results,
                )
                .unwrap_or_else(|error| panic!("{}", error.message));
                if matches!(
                    resolve_tier(label, Rank::Exact, &results, &[], false, &|| true),
                    Ok(Some(LaunchTarget::Native(_)))
                ) {
                    taskbar += 1;
                }
            }
        }
        let mut verified = 0;
        let probes = std::env::var("AERODESK_TEST_APP_LABELS").unwrap_or_default();
        for label in probes.split(';').filter(|name| !name.is_empty()) {
            let query = Query::new(label, false);
            let paths = mui_cache::exact_paths(&query, &|| true)
                .unwrap_or_else(|error| panic!("{}", error.message));
            if paths.iter().any(|path| {
                corroborates_history(path, &query)
                    && path
                        .file_name()
                        .and_then(OsStr::to_str)
                        .is_some_and(|name| checked_executable(path, name, false).is_ok())
            }) {
                verified += 1;
            }
        }
        println!("taskbar_verified={taskbar} history_samples_verified={verified}");
    }

    fn build_synthetic_lnk_parts(
        local_base_path: &str,
        common_suffix: &str,
        args: Option<&str>,
        extra_flags: u32,
        terminate_unicode: bool,
    ) -> Vec<u8> {
        let mut out = vec![0u8; 76];
        out[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
        out[4..20].copy_from_slice(&[
            0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x46,
        ]);
        let mut flags = (1u32 << 1) | (1u32 << 7) | extra_flags; // HAS_LINK_INFO | IS_UNICODE
        if args.is_some() {
            flags |= 1u32 << 5; // HAS_ARGUMENTS
        }
        out[20..24].copy_from_slice(&flags.to_le_bytes());

        // LinkInfo with Unicode LocalBasePath + CommonPathSuffix (header size 0x24 = 36)
        let mut wide_base: Vec<u8> = local_base_path
            .encode_utf16()
            .chain(terminate_unicode.then_some(0))
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let mut wide_suffix: Vec<u8> = common_suffix
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let header_size = 36u32;
        let ansi_base_offset = header_size;
        let ansi_suffix_offset = ansi_base_offset + 1;
        let unicode_base_offset = ansi_suffix_offset + 1;
        let unicode_suffix_offset = unicode_base_offset + wide_base.len() as u32;
        let total_link_info = unicode_suffix_offset + wide_suffix.len() as u32;

        let mut li = vec![0u8; header_size as usize];
        li[0..4].copy_from_slice(&total_link_info.to_le_bytes());
        li[4..8].copy_from_slice(&header_size.to_le_bytes());
        li[8..12].copy_from_slice(&1u32.to_le_bytes()); // VolumeIDAndLocalBasePath
        li[16..20].copy_from_slice(&ansi_base_offset.to_le_bytes());
        li[24..28].copy_from_slice(&ansi_suffix_offset.to_le_bytes());
        li[28..32].copy_from_slice(&unicode_base_offset.to_le_bytes());
        li[32..36].copy_from_slice(&unicode_suffix_offset.to_le_bytes());
        li.push(0); // empty ANSI base
        li.push(0); // empty ANSI suffix
        li.append(&mut wide_base);
        li.append(&mut wide_suffix);
        out.extend_from_slice(&li);

        if let Some(arg_str) = args {
            let units: Vec<u16> = arg_str.encode_utf16().collect();
            out.extend_from_slice(&(units.len() as u16).to_le_bytes());
            for u in units {
                out.extend_from_slice(&u.to_le_bytes());
            }
        }
        out
    }

    fn build_synthetic_lnk(local_base_path: &str, args: Option<&str>) -> Vec<u8> {
        build_synthetic_lnk_parts(local_base_path, "", args, 0, true)
    }

    #[test]
    fn lnk_parser_accepts_argument_free_local_exe_and_rejects_args_or_scripts() {
        let ok_bytes = build_synthetic_lnk(r"C:\Program Files\Demo\Browser.exe", None);
        assert_eq!(
            parse_no_arg_lnk_target(&ok_bytes),
            Some(PathBuf::from(r"C:\Program Files\Demo\Browser.exe"))
        );

        let split_suffix =
            build_synthetic_lnk_parts(r"C:\Program Files\Demo\", "Browser.exe", None, 0, true);
        assert_eq!(
            parse_no_arg_lnk_target(&split_suffix),
            Some(PathBuf::from(r"C:\Program Files\Demo\Browser.exe"))
        );

        let force_no_li =
            build_synthetic_lnk_parts(r"C:\Program Files\Demo\Browser.exe", "", None, 1 << 8, true);
        assert_eq!(parse_no_arg_lnk_target(&force_no_li), None);

        let unterminated =
            build_synthetic_lnk_parts(r"C:\Program Files\Demo\Browser.exe", "", None, 0, false);
        assert_eq!(parse_no_arg_lnk_target(&unterminated), None);

        let unterminated_with_suffix =
            build_synthetic_lnk_parts(r"C:\Program Files\Demo\", "Browser.exe", None, 0, false);
        assert_eq!(parse_no_arg_lnk_target(&unterminated_with_suffix), None);

        // Duplicate field offsets inside LinkInfo must be rejected strictly.
        let mut dup_offset_lnk = build_synthetic_lnk(r"C:\Program Files\Demo\Browser.exe", None);
        let base_off_bytes = dup_offset_lnk[76 + 28..76 + 32].to_vec();
        dup_offset_lnk[76 + 32..76 + 36].copy_from_slice(&base_off_bytes);
        assert_eq!(parse_no_arg_lnk_target(&dup_offset_lnk), None);

        let empty_arg_bytes =
            build_synthetic_lnk(r"C:\Program Files\Demo\Browser.exe", Some("   "));
        assert_eq!(
            parse_no_arg_lnk_target(&empty_arg_bytes),
            Some(PathBuf::from(r"C:\Program Files\Demo\Browser.exe"))
        );

        let with_args = build_synthetic_lnk(
            r"C:\Program Files\Demo\Browser.exe",
            Some("--remote-debugging-port=9222"),
        );
        assert_eq!(parse_no_arg_lnk_target(&with_args), None);

        let non_exe = build_synthetic_lnk(r"C:\Tools\launcher.bat", None);
        assert_eq!(parse_no_arg_lnk_target(&non_exe), None);

        let unc = build_synthetic_lnk(r"\\server\share\Demo.exe", None);
        assert_eq!(parse_no_arg_lnk_target(&unc), None);
    }

    #[test]
    fn uninstall_icon_parser_extracts_clean_exe_and_rejects_uninstallers_or_args() {
        assert_eq!(
            parse_uninstall_icon_exe(r#"C:\Program Files\Demo\App.exe,0"#),
            Some(PathBuf::from(r"C:\Program Files\Demo\App.exe"))
        );
        assert_eq!(
            parse_uninstall_icon_exe(r#""C:\Program Files\Demo\App.exe",-1"#),
            Some(PathBuf::from(r"C:\Program Files\Demo\App.exe"))
        );
        assert_eq!(parse_uninstall_icon_exe(r#""C:\Demo\App.exe",abc"#), None);
        assert_eq!(parse_uninstall_icon_exe(r#""C:\Demo\App.exe","#), None);
        assert_eq!(parse_uninstall_icon_exe(r#"C:\Demo\unins000.exe,0"#), None);
        assert_eq!(
            parse_uninstall_icon_exe(r#""C:\Demo\App.exe" --flag"#),
            None
        );
    }

    #[test]
    fn brand_segments_match_bilingual_title_without_matching_generic_hosts() {
        let segs = brand_segments("示例连线 · DemoLink");
        assert!(segs.contains(&normalize_alias("示例连线")));
        assert!(segs.contains(&normalize_alias("DemoLink")));
        assert!(is_generic_document_host("chrome.exe"));
        assert!(is_generic_document_host("code.exe"));
        assert!(is_generic_document_host("notepad.exe"));
        assert!(!is_generic_document_host("DemoLink.exe"));
    }
}
