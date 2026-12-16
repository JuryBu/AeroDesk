use super::{app_paths, checked_executable, literal_disk_file, wide, Executable, ResolveError};
use crate::target::catalog::ScanError;
use crate::target::shell::{self, RunningAppSummary};
use aerodesk_protocol::{ErrorCode, NextHint};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::Read;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

const MAX_LNK_BYTES: usize = 512 * 1024;
const MAX_VERSION_INFO_BYTES: usize = 1024 * 1024;
const MAX_START_MENU_DEPTH: usize = 4;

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
                let units = unsafe {
                    std::slice::from_raw_parts(vptr.cast::<u16>(), vlen as usize)
                };
                let trimmed = units.split(|&u| u == 0).next().unwrap_or(&[]);
                let text = OsString::from_wide(trimmed).to_string_lossy().trim().to_string();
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

fn scan_start_menu_lnks(
    dir: &Path,
    depth: usize,
    query_norm: &str,
    allowed: &impl Fn() -> bool,
    out: &mut Vec<PathBuf>,
) {
    if depth > MAX_START_MENU_DEPTH || !allowed() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !allowed() {
            return;
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            scan_start_menu_lnks(&path, depth + 1, query_norm, allowed, out);
            continue;
        }
        if !ft.is_file() {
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
        if normalize_alias(stem) != query_norm {
            continue;
        }
        let Ok(mut file) = File::open(&path) else {
            continue;
        };
        let Ok(meta) = file.metadata() else {
            continue;
        };
        if meta.len() as usize > MAX_LNK_BYTES {
            continue;
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        if file.read_to_end(&mut bytes).is_ok() {
            if let Some(target) = parse_no_arg_lnk_target(&bytes) {
                out.push(target);
            }
        }
    }
}

fn start_menu_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        roots.push(PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Some(progdata) = std::env::var_os("ProgramData") {
        roots.push(PathBuf::from(progdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    roots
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

fn scan_uninstall_registry(query_norm: &str, allowed: &impl Fn() -> bool) -> Vec<PathBuf> {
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
        let units = &buf[..(bytes as usize / 2)];
        let trimmed = units.split(|&u| u == 0).next().unwrap_or(&[]);
        Some(OsString::from_wide(trimmed).to_string_lossy().into_owned())
    };

    let mut matches = Vec::new();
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
            sub_z.extend_from_slice(&name_buf[..name_len as usize]);
            sub_z.push(0);
            if let Some(dn) = read_str(hkey, &sub_z, "DisplayName") {
                if !is_uninstall_or_helper_label(&dn) && normalize_alias(&dn) == query_norm {
                    if let Some(icon) = read_str(hkey, &sub_z, "DisplayIcon") {
                        if let Some(exe) = parse_uninstall_icon_exe(&icon) {
                            // Require independent corroboration (stem or PE ProductName/FileDescription)
                            // so a shared icon-only executable never impersonates or creates ambiguity.
                            let stem_ok = exe
                                .file_stem()
                                .and_then(OsStr::to_str)
                                .is_some_and(|s| normalize_alias(s) == query_norm);
                            let pe_ok = stem_ok
                                || read_pe_display_names(&exe)
                                    .iter()
                                    .any(|label| normalize_alias(label) == query_norm);
                            if pe_ok {
                                matches.push(exe);
                            }
                        }
                    }
                }
            }
        }
        unsafe { RegCloseKey(hkey) };
    }
    matches
}

fn matches_running_app_strong(summary: &RunningAppSummary, query_norm: &str) -> bool {
    if normalize_alias(&summary.stem) == query_norm || normalize_alias(&summary.app) == query_norm {
        return true;
    }
    read_pe_display_names(&summary.image_path)
        .into_iter()
        .any(|label| normalize_alias(&label) == query_norm)
}

fn matches_running_app_brand_title(summary: &RunningAppSummary, query_norm: &str) -> bool {
    if is_generic_document_host(&summary.app) {
        return false;
    }
    summary
        .titles
        .iter()
        .any(|title| brand_segments(title).iter().any(|seg| seg == query_norm))
}

fn verify_candidates(
    raw_paths: Vec<PathBuf>,
    with_document: bool,
    allowed: &impl Fn() -> bool,
) -> Result<(Vec<Executable>, Option<ResolveError>), ResolveError> {
    let mut verified: Vec<Executable> = Vec::new();
    let mut blocked_error: Option<ResolveError> = None;
    for candidate_path in raw_paths {
        if !allowed() {
            return Err(ResolveError::invalid("控制已撤销，未解析应用路径"));
        }
        let Some(actual_name) = candidate_path
            .file_name()
            .and_then(OsStr::to_str)
            .map(str::to_owned)
        else {
            continue;
        };
        match checked_executable(&candidate_path, &actual_name, with_document) {
            Ok(exec) => {
                let dup = verified.iter().any(|prev| {
                    prev.path == exec.path
                        || (exec.file_id.1 != 0 && prev.file_id == exec.file_id)
                });
                if !dup {
                    verified.push(exec);
                }
            }
            Err(err) if err.code == ErrorCode::HardForbidden => {
                blocked_error = Some(err);
            }
            Err(_) => {}
        }
    }
    Ok((verified, blocked_error))
}

/// Deterministic two-tier display-name resolver across trusted local sources:
/// - **Tier 1 (Strong Identity)**: live process stem/app/PE ProductName, HKCU/HKLM `App Paths` PE,
///   Start Menu argument-free `.lnk`, and PE/stem-corroborated `Uninstall` `DisplayIcon`.
/// - **Tier 2 (Running Non-Editor Brand-Title Fallback, ONLY when Tier 1 finds 0)**: live non-browser,
///   non-generic-editor window bilingual brand segments (e.g. portable bilingual apps whose PE is English-only).
///
/// Every candidate MUST pass `checked_executable` (fixed disk, no MOTW, not forbidden, native PE).
/// Multiple distinct executables ALWAYS return `AmbiguousTarget` with distinguishable choices.
pub(super) fn resolve_by_display_name(
    raw_query: &str,
    with_document: bool,
    allowed: &impl Fn() -> bool,
) -> Result<Executable, ResolveError> {
    let query_norm = normalize_alias(raw_query);
    if query_norm.is_empty() {
        return Err(ResolveError::invalid("app 不能为空"));
    }

    let mut tier1_paths: Vec<PathBuf> = Vec::new();
    let mut tier2_title_paths: Vec<PathBuf> = Vec::new();
    let mut live_hint_apps: Vec<String> = Vec::new();

    // Source 1: Running desktop apps (single source of truth shared with `shell.rs`)
    match shell::list_running_app_summaries(allowed) {
        Ok(running) => {
            for summary in &running {
                if !allowed() {
                    return Err(ResolveError::invalid("控制已撤销，未解析应用路径"));
                }
                if matches_running_app_strong(summary, &query_norm) {
                    tier1_paths.push(summary.image_path.clone());
                } else if matches_running_app_brand_title(summary, &query_norm) {
                    tier2_title_paths.push(summary.image_path.clone());
                } else if summary.app.to_lowercase().contains(&query_norm)
                    || summary
                        .titles
                        .iter()
                        .any(|t| t.to_lowercase().contains(&query_norm))
                {
                    if !live_hint_apps.contains(&summary.app) && live_hint_apps.len() < 3 {
                        live_hint_apps.push(summary.app.clone());
                    }
                }
            }
        }
        Err(ScanError::Stopped) => {
            return Err(ResolveError::invalid("控制已撤销，未解析应用路径"));
        }
        Err(ScanError::Windows(_)) => {}
    }

    // Source 2: HKCU + HKLM App Paths PE ProductName / FileDescription
    if allowed() {
        for registered_path in app_paths::all_registered_paths(allowed) {
            if !allowed() {
                break;
            }
            if read_pe_display_names(&registered_path)
                .into_iter()
                .any(|label| normalize_alias(&label) == query_norm)
            {
                tier1_paths.push(registered_path);
            }
        }
    }

    // Source 3: Start Menu argument-free `.lnk` shortcuts
    if allowed() {
        for root in start_menu_roots() {
            scan_start_menu_lnks(&root, 0, &query_norm, allowed, &mut tier1_paths);
        }
    }

    // Source 4: Uninstall DisplayName -> PE/stem-corroborated DisplayIcon `.exe`
    if allowed() {
        tier1_paths.extend(scan_uninstall_registry(&query_norm, allowed));
    }

    if !allowed() {
        return Err(ResolveError::invalid("控制已撤销，未解析应用路径"));
    }

    let (mut verified, mut blocked_error) = verify_candidates(tier1_paths, with_document, allowed)?;
    if verified.is_empty() && !tier2_title_paths.is_empty() {
        let (t2_verified, t2_blocked) =
            verify_candidates(tier2_title_paths, with_document, allowed)?;
        verified = t2_verified;
        if blocked_error.is_none() {
            blocked_error = t2_blocked;
        }
    }

    if !allowed() {
        return Err(ResolveError::invalid("控制已撤销，未解析应用路径"));
    }

    match verified.len() {
        1 => Ok(verified.remove(0)),
        n if n > 1 => {
            let choices: Vec<String> = verified
                .iter()
                .take(3)
                .map(|e| {
                    let dup_name = verified
                        .iter()
                        .filter(|o| o.name.eq_ignore_ascii_case(&e.name))
                        .count()
                        > 1;
                    if dup_name {
                        e.path.display().to_string()
                    } else {
                        e.name.clone()
                    }
                })
                .collect();
            Err(ResolveError {
                code: ErrorCode::AmbiguousTarget,
                message: format!(
                    "显示名「{raw_query}」匹配到 {n} 个本地程序（候选：{}），请直接传入精确 .exe 名称或绝对路径，不自动猜测",
                    choices.join(" / ")
                ),
                next: NextHint::Disambiguate,
            })
        }
        _ => {
            if let Some(forbidden) = blocked_error {
                return Err(forbidden);
            }
            if !live_hint_apps.is_empty() {
                return Err(ResolveError::invalid(format!(
                    "无法唯一解析应用名「{raw_query}」；当前运行中相近程序：{}，请先用 desktop_windows(query=...) 核对或直接传入精确 .exe 名",
                    live_hint_apps.join(" / ")
                )));
            }
            Err(ResolveError::invalid(format!(
                "在系统目录、PATH、已注册应用、开始菜单与运行进程中均未找到「{raw_query}」；请先调 desktop_windows(include_tray=true, query=...) 核对精确程序名或传入本地 .exe 绝对路径"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let split_suffix = build_synthetic_lnk_parts(
            r"C:\Program Files\Demo\",
            "Browser.exe",
            None,
            0,
            true,
        );
        assert_eq!(
            parse_no_arg_lnk_target(&split_suffix),
            Some(PathBuf::from(r"C:\Program Files\Demo\Browser.exe"))
        );

        let force_no_li = build_synthetic_lnk_parts(
            r"C:\Program Files\Demo\Browser.exe",
            "",
            None,
            1 << 8,
            true,
        );
        assert_eq!(parse_no_arg_lnk_target(&force_no_li), None);

        let unterminated = build_synthetic_lnk_parts(
            r"C:\Program Files\Demo\Browser.exe",
            "",
            None,
            0,
            false,
        );
        assert_eq!(parse_no_arg_lnk_target(&unterminated), None);

        let unterminated_with_suffix = build_synthetic_lnk_parts(
            r"C:\Program Files\Demo\",
            "Browser.exe",
            None,
            0,
            false,
        );
        assert_eq!(parse_no_arg_lnk_target(&unterminated_with_suffix), None);

        // Duplicate field offsets inside LinkInfo must be rejected strictly.
        let mut dup_offset_lnk = build_synthetic_lnk(r"C:\Program Files\Demo\Browser.exe", None);
        let base_off_bytes = dup_offset_lnk[76 + 28..76 + 32].to_vec();
        dup_offset_lnk[76 + 32..76 + 36].copy_from_slice(&base_off_bytes);
        assert_eq!(parse_no_arg_lnk_target(&dup_offset_lnk), None);

        let empty_arg_bytes = build_synthetic_lnk(r"C:\Program Files\Demo\Browser.exe", Some("   "));
        assert_eq!(
            parse_no_arg_lnk_target(&empty_arg_bytes),
            Some(PathBuf::from(r"C:\Program Files\Demo\Browser.exe"))
        );

        let with_args =
            build_synthetic_lnk(r"C:\Program Files\Demo\Browser.exe", Some("--remote-debugging-port=9222"));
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
