use aerodesk_protocol::{is_hard_forbidden_process_name, ErrorCode, NextHint};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::windows::{
    ffi::{OsStrExt, OsStringExt},
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use std::path::{Component, Path, PathBuf, Prefix};
use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    GetDriveTypeW, GetFileInformationByHandle, SearchPathW, BY_HANDLE_FILE_INFORMATION,
    FILE_ATTRIBUTE_OFFLINE, FILE_SHARE_READ,
};
use windows::Win32::System::SystemInformation::{GetSystemDirectoryW, GetWindowsDirectoryW};

const DRIVE_FIXED: u32 = 3;
const MAX_PATH_UNITS: usize = 32_768;

mod app_paths;
mod display;
pub(super) mod packages;

pub(super) enum LaunchTarget {
    Native(Executable),
    Packaged(packages::PackagedApp),
}

fn installed_packages(
    allowed: &impl Fn() -> bool,
) -> Result<Vec<packages::PackagedApp>, ResolveError> {
    super::package_worker::run(std::time::Duration::from_secs(6), allowed, |live, _| {
        Ok(packages::installed(&live))
    })
    .map_err(|error| ResolveError {
        code: ErrorCode::InternalError,
        message: error.message,
        next: NextHint::FixRequest,
    })?
}

pub(super) struct ResolveError {
    pub(super) code: ErrorCode,
    pub(super) message: String,
    pub(super) next: NextHint,
}

impl ResolveError {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: ErrorCode::InvalidParams,
            message: message.into(),
            next: NextHint::FixRequest,
        }
    }

    fn forbidden(message: impl Into<String>) -> Self {
        Self {
            code: ErrorCode::HardForbidden,
            message: message.into(),
            next: NextHint::HandoffToUser,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum AppSpec {
    ExactExe(String),
    DisplayOrStem { raw: String, stem_exe: String },
    Absolute(PathBuf),
}

pub(super) struct Executable {
    pub(super) path: PathBuf,
    pub(super) name: String,
    pub(super) file_id: (u32, u64),
    _file: File,
}

fn literal(value: &str) -> bool {
    !value.is_empty()
        && !value
            .chars()
            .any(|unit| unit.is_control() || matches!(unit, '"' | '<' | '>' | '|' | '?' | '*'))
}

fn disk_root(path: &Path, verbatim: bool) -> Option<PathBuf> {
    let mut components = path.components();
    let Component::Prefix(prefix) = components.next()? else {
        return None;
    };
    let drive = match prefix.kind() {
        Prefix::Disk(drive) => drive,
        Prefix::VerbatimDisk(drive) if verbatim => drive,
        _ => return None,
    };
    if components.next()? != Component::RootDir {
        return None;
    }
    Some(PathBuf::from(format!("{}:\\", char::from(drive))))
}

fn valid_component(part: &OsStr) -> bool {
    let part = part.to_string_lossy();
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "AUX" | "CON" | "NUL" | "PRN" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(*prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    literal(&part) && !part.contains(':') && !part.ends_with(['.', ' ']) && !device
}

fn literal_disk_file(value: &str) -> Option<&Path> {
    let path = Path::new(value);
    if !literal(value) || disk_root(path, false).is_none() || path.file_name().is_none() {
        return None;
    }
    path.components()
        .skip(2)
        .all(|part| match part {
            Component::Normal(part) => valid_component(part),
            _ => false,
        })
        .then_some(path)
}

pub(super) fn forbidden_image(name: &str) -> bool {
    is_hard_forbidden_process_name(name)
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "cmd.exe"
                | "powershell.exe"
                | "powershell_ise.exe"
                | "pwsh.exe"
                | "wscript.exe"
                | "cscript.exe"
                | "mshta.exe"
                | "rundll32.exe"
                | "regsvr32.exe"
                | "runas.exe"
                | "msiexec.exe"
                | "mmc.exe"
                | "wsl.exe"
                | "bash.exe"
        )
}

fn executable_spec(value: &str) -> Result<AppSpec, ResolveError> {
    let value = value.trim();
    if !literal(value) {
        return Err(ResolveError::invalid(
            "app 需要单个应用名或绝对 .exe 路径，不接受命令行",
        ));
    }
    if value.contains(['\\', '/', ':']) {
        let path = literal_disk_file(value)
            .ok_or_else(|| ResolveError::invalid("app 路径必须是本地磁盘上的绝对 .exe 路径"))?;
        if !path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
        {
            return Err(ResolveError::invalid(
                "app 不接受脚本、快捷方式或其他非 .exe 文件",
            ));
        }
        return Ok(AppSpec::Absolute(path.to_owned()));
    }
    let path = Path::new(value);
    if !valid_component(path.as_os_str()) {
        return Err(ResolveError::invalid("app 不是有效的单个应用名"));
    }
    match path.extension().and_then(OsStr::to_str) {
        Some(extension) if extension.eq_ignore_ascii_case("exe") => {
            Ok(AppSpec::ExactExe(value.into()))
        }
        None if !value.starts_with(['-', '@']) => Ok(AppSpec::DisplayOrStem {
            raw: value.into(),
            stem_exe: format!("{value}.exe"),
        }),
        _ => Err(ResolveError::invalid(
            "app 不接受脚本、快捷方式或其他非 .exe 文件",
        )),
    }
}

fn check_document_type(path: &Path) -> Result<(), ResolveError> {
    let extension = path
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(
        extension.as_str(),
        "exe"
            | "com"
            | "dll"
            | "scr"
            | "cpl"
            | "sys"
            | "pif"
            | "msi"
            | "msp"
            | "msc"
            | "appx"
            | "msix"
            | "cmd"
            | "bat"
            | "ps1"
            | "psm1"
            | "wsf"
            | "wsh"
            | "vbs"
            | "vbe"
            | "hta"
            | "js"
            | "jse"
            | "py"
            | "pyw"
            | "pyc"
            | "jar"
            | "sh"
            | "html"
            | "htm"
            | "url"
            | "lnk"
            | "reg"
            | "scf"
            | "docm"
            | "dotm"
            | "xlsm"
            | "xltm"
            | "xlam"
            | "xlsb"
            | "pptm"
            | "ppam"
            | "ppsm"
    ) {
        return Err(ResolveError::invalid(
            "不能把程序、脚本、宏或快捷方式当成普通文档打开",
        ));
    }
    Ok(())
}

fn document_spec(value: &str) -> Result<&Path, ResolveError> {
    let path = literal_disk_file(value).ok_or_else(|| {
        ResolveError::invalid("document 只接受普通文档的本地绝对路径，不接受参数或网址")
    })?;
    check_document_type(path)?;
    Ok(path)
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

fn fixed_disk(path: &Path, verbatim: bool) -> bool {
    disk_root(path, verbatim).is_some_and(|root| {
        let root = wide(root.as_os_str());
        unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) == DRIVE_FIXED }
    })
}

fn regular_local_path(path: &Path) -> Result<PathBuf, ResolveError> {
    if !fixed_disk(path, false) {
        return Err(ResolveError::forbidden(
            "启动只接受本机固定磁盘上的程序和文档",
        ));
    }
    for part in path.components().skip(2) {
        let Component::Normal(part) = part else {
            return Err(ResolveError::invalid("路径不允许上级目录跳转"));
        };
        if !valid_component(part) {
            return Err(ResolveError::invalid("路径含无效文件名或数据流"));
        }
    }
    let canonical = fs::canonicalize(path)
        .map_err(|error| ResolveError::invalid(format!("Windows 无法解析路径：{error}")))?;
    if !fixed_disk(&canonical, true) || !canonical.is_file() {
        return Err(ResolveError::invalid("指定路径不是普通的本地文件"));
    }
    let metadata = fs::metadata(&canonical)
        .map_err(|error| ResolveError::invalid(format!("无法核实文件：{error}")))?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_OFFLINE.0 != 0 {
        return Err(ResolveError::invalid("目标文件尚未下载到本机"));
    }
    Ok(canonical)
}

fn verify_program_origin(path: &Path) -> Result<(), ResolveError> {
    let mut zone = path.as_os_str().to_os_string();
    zone.push(":Zone.Identifier");
    match File::open(PathBuf::from(zone)) {
        Ok(_) => Err(ResolveError::forbidden(
            "文件带有外部来源标记，需要本人打开",
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(_) => Err(ResolveError::forbidden("无法核实文件来源，请由本人打开")),
    }
}

fn executable_subsystem(file: &mut File) -> Option<u16> {
    let mut dos = [0u8; 64];
    file.read_exact(&mut dos).ok()?;
    if &dos[..2] != b"MZ" {
        return None;
    }
    let offset = u64::from(u32::from_le_bytes(dos[60..64].try_into().ok()?));
    if offset < dos.len() as u64 || offset.checked_add(94)? > file.metadata().ok()?.len() {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut header = [0u8; 94];
    file.read_exact(&mut header).ok()?;
    let optional_len = u16::from_le_bytes([header[20], header[21]]);
    let characteristics = u16::from_le_bytes([header[22], header[23]]);
    let format = u16::from_le_bytes([header[24], header[25]]);
    if &header[..4] != b"PE\0\0"
        || optional_len < 70
        || characteristics & 0x2002 != 0x0002
        || !matches!(format, 0x010b | 0x020b)
    {
        return None;
    }
    Some(u16::from_le_bytes([header[92], header[93]]))
}

pub(super) fn checked_executable(
    path: &Path,
    name: &str,
    with_document: bool,
) -> Result<Executable, ResolveError> {
    let path = regular_local_path(path)?;
    verify_program_origin(&path)?;
    let actual = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    if with_document
        && matches!(
            actual.to_ascii_lowercase().as_str(),
            "pythonw.exe" | "python3w.exe" | "pyw.exe" | "javaw.exe"
        )
    {
        return Err(ResolveError::invalid(
            "普通文档需要交给阅读应用，不能作为解释器的执行参数",
        ));
    }
    if forbidden_image(actual) {
        return Err(ResolveError::forbidden(
            "已解析的程序受保护、是命令解释器或可用于提权",
        ));
    }
    if !actual.eq_ignore_ascii_case(name) {
        return Err(ResolveError::invalid(
            "解析后的程序名与请求不一致，请指定实际 .exe 路径",
        ));
    }
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(&path)
        .map_err(|error| ResolveError::invalid(format!("不能锁定并核实程序文件：{error}")))?;
    let subsystem = executable_subsystem(&mut file)
        .ok_or_else(|| ResolveError::invalid("app 不是 Windows 原生 .exe 文件"))?;
    if with_document && subsystem != 2 {
        return Err(ResolveError::invalid(
            "只能把文档路径交给原生图形应用，不能作为命令行程序的参数",
        ));
    }
    let mut identity = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut identity) }
        .map_err(|error| ResolveError::invalid(format!("无法核实程序文件身份：{error}")))?;
    let number = (u64::from(identity.nFileIndexHigh) << 32) | u64::from(identity.nFileIndexLow);
    Ok(Executable {
        name: actual.to_owned(),
        path,
        file_id: (identity.dwVolumeSerialNumber, number),
        _file: file,
    })
}

fn system_dir(get: unsafe fn(Option<&mut [u16]>) -> u32) -> Option<PathBuf> {
    let mut buffer = vec![0u16; MAX_PATH_UNITS];
    let count = unsafe { get(Some(&mut buffer)) } as usize;
    (count > 0 && count < buffer.len())
        .then(|| PathBuf::from(OsString::from_wide(&buffer[..count])))
}

fn search_dir(directory: &Path, name: &str) -> Option<PathBuf> {
    if !fixed_disk(directory, false) || directory.to_string_lossy().contains(';') {
        return None;
    }
    let directory = wide(directory.as_os_str());
    let name = wide(OsStr::new(name));
    let mut found = vec![0u16; MAX_PATH_UNITS];
    let count = unsafe {
        SearchPathW(
            PCWSTR(directory.as_ptr()),
            PCWSTR(name.as_ptr()),
            PCWSTR::null(),
            Some(&mut found),
            None,
        )
    } as usize;
    (count > 0 && count < found.len()).then(|| PathBuf::from(OsString::from_wide(&found[..count])))
}

fn search_group(
    directories: impl IntoIterator<Item = PathBuf>,
    name: &str,
    with_document: bool,
    allowed: &impl Fn() -> bool,
) -> Result<Option<Executable>, ResolveError> {
    let mut resolved: Option<Executable> = None;
    for directory in directories {
        if !allowed() {
            break;
        }
        let Some(path) = search_dir(&directory, name) else {
            continue;
        };
        let candidate = checked_executable(&path, name, with_document)?;
        if let Some(previous) = &resolved {
            if candidate.path != previous.path
                && (candidate.file_id.1 == 0 || candidate.file_id != previous.file_id)
            {
                return Err(ResolveError {
                    code: ErrorCode::AmbiguousTarget,
                    message: "多个本地程序使用同一个 .exe 名称，请指定完整路径".into(),
                    next: NextHint::Disambiguate,
                });
            }
        } else {
            resolved = Some(candidate);
        }
    }
    Ok(resolved)
}

fn resolve_exact_exe(
    name: &str,
    with_document: bool,
    allowed: &impl Fn() -> bool,
) -> Result<Option<Executable>, ResolveError> {
    let system = [
        system_dir(GetSystemDirectoryW),
        system_dir(GetWindowsDirectoryW),
    ];
    if let Some(found) = search_group(system.into_iter().flatten(), name, with_document, allowed)? {
        return Ok(Some(found));
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    if let Some(found) = search_group(std::env::split_paths(&path), name, with_document, allowed)? {
        return Ok(Some(found));
    }
    if let Some(path) = allowed().then(|| app_paths::registered_path(name)).flatten() {
        return Ok(Some(checked_executable(&path, name, with_document)?));
    }
    match super::shell::find_unique_running_image_path(name, allowed) {
        Ok(Some(live_path)) => Ok(Some(checked_executable(&live_path, name, with_document)?)),
        Err(super::catalog::ScanError::Stopped) => {
            Err(ResolveError::invalid("控制已撤销，未解析应用路径"))
        }
        _ => Ok(None),
    }
}

pub(super) fn resolve(
    app: &str,
    document: Option<&str>,
    allowed: &impl Fn() -> bool,
) -> Result<(LaunchTarget, Option<PathBuf>), ResolveError> {
    let spec = executable_spec(app)?;
    let name = match &spec {
        AppSpec::ExactExe(name) => name.as_str(),
        AppSpec::DisplayOrStem { stem_exe, .. } => stem_exe.as_str(),
        AppSpec::Absolute(path) => path.file_name().and_then(OsStr::to_str).unwrap_or_default(),
    };
    if forbidden_image(name) {
        return Err(ResolveError::forbidden("不代开受保护、提权或命令执行程序"));
    }
    let document = document
        .map(document_spec)
        .transpose()?
        .map(regular_local_path)
        .transpose()?;
    let with_document = document.is_some();
    if let Some(path) = &document {
        check_document_type(path)?;
    }
    let executable = match &spec {
        AppSpec::Absolute(path) => LaunchTarget::Native(checked_executable(path, name, with_document)?),
        AppSpec::ExactExe(exe) => match resolve_exact_exe(exe, with_document, allowed)? {
            Some(found) => LaunchTarget::Native(found),
            None => {
                return Err(ResolveError::invalid(
                    "系统目录、本地 PATH、已注册应用与当前运行进程中均无法唯一解析这个 .exe 名称，请指定实际 .exe 的绝对路径",
                ))
            }
        },
        AppSpec::DisplayOrStem { raw, stem_exe } => {
            let native = resolve_exact_exe(stem_exe, with_document, allowed)?;
            let packages = installed_packages(allowed)?;
            display::resolve_by_display_name(raw, with_document, allowed, &packages, native)?
        }
    };
    Ok((executable, document))
}

pub(super) fn same_image(path: &Path, executable: &Executable) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case(&executable.name) && !forbidden_image(name))
        && fixed_disk(path, true)
        && fs::canonicalize(path).is_ok_and(|actual| actual == executable.path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires the local installed app catalog, does not launch applications"]
    fn live_app_catalog() {
        let started = std::time::Instant::now();
        let installed =
            installed_packages(&|| true).unwrap_or_else(|error| panic!("{}", error.message));
        let protected = installed
            .iter()
            .filter(|app| packages::blocked(app))
            .count();
        let known = installed
            .iter()
            .filter(|app| app.exe_name.is_some())
            .count();
        println!(
            "entries={} exe_known={known} blocked={protected} elapsed_ms={}",
            installed.len(),
            started.elapsed().as_millis()
        );
        assert!(!installed.is_empty());
        let total = installed.len();
        let verified = super::super::package_worker::run(
            std::time::Duration::from_secs(10),
            &|| true,
            move |live, _| {
                Ok(installed
                    .iter()
                    .filter(|entry| packages::recheck(entry, live))
                    .count())
            },
        )
        .unwrap_or_else(|error| panic!("{}", error.message));
        println!("rechecked={verified}");
        assert_eq!(verified, total);
        let probes = std::env::var("AERODESK_TEST_APP_LABELS").unwrap_or_default();
        for query in probes.split(';').filter(|label| !label.is_empty()) {
            let before = std::time::Instant::now();
            let decision = match resolve(query, None, &|| true) {
                Ok((LaunchTarget::Native(executable), _)) => format!("native:{}", executable.name),
                Ok((LaunchTarget::Packaged(app), _)) => format!("packaged:{:?}", app.exe_name),
                Err(error) => format!("failed:{:?}", error.code),
            };
            println!(
                "app={query} match={decision} elapsed_ms={}",
                before.elapsed().as_millis()
            );
        }
    }

    #[test]
    fn accepts_only_single_app_names_and_local_executable_paths() {
        assert_eq!(
            executable_spec("notepad").ok(),
            Some(AppSpec::DisplayOrStem {
                raw: "notepad".into(),
                stem_exe: "notepad.exe".into(),
            })
        );
        assert_eq!(
            executable_spec("notepad.exe").ok(),
            Some(AppSpec::ExactExe("notepad.exe".into()))
        );
        assert_eq!(
            executable_spec("Google Chrome").ok(),
            Some(AppSpec::DisplayOrStem {
                raw: "Google Chrome".into(),
                stem_exe: "Google Chrome.exe".into(),
            })
        );
        assert!(executable_spec(r"C:\Program Files\普通编辑器\Editor.exe").is_ok());
        for invalid in [
            r".\editor.exe",
            r"C:editor.exe",
            r"\\server\docs\app.exe",
            r"\\?\C:\app.exe",
            r#"C:\Windows\notepad.exe "note.txt""#,
            "cmd.exe /c whoami",
            "launcher.ps1",
            "Editor.lnk",
        ] {
            assert!(executable_spec(invalid).is_err(), "{invalid}");
        }
        assert!(forbidden_image("PoWeRsHeLl.ExE"));
        assert!(forbidden_image("RegEdit.exe"));
        assert!(!forbidden_image("陌生编辑器.exe"));
    }

    #[test]
    fn document_cannot_be_a_command_parameter_or_code_entry() {
        for extension in ["md", "rtf", "json", "epub", "自定义文档"] {
            assert!(document_spec(&format!(r"C:\测试资料\说明.{extension}")).is_ok());
        }
        assert!(check_document_type(Path::new(r"C:\资料\重定向后的程序.EXE")).is_err());
        assert!(document_spec(r"C:\测试资料\支付功能说明.txt").is_ok());
        for invalid in [
            "--help",
            "note.txt",
            r"C:\note.txt:script",
            r"C:\a.ps1",
            r"C:\a.docm",
            r"C:\a.lnk",
            r"C:\a.html",
            r"C:\NUL.txt",
            r"C:\..\a.txt",
            r"\\server\files\a.txt",
            r#"C:\a.txt" --option"#,
            "https://example.invalid/test.pdf",
        ] {
            assert!(document_spec(invalid).is_err(), "{invalid}");
        }
    }
}
