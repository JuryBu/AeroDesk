use super::{forbidden_image, ResolveError};
use aerodesk_protocol::{ErrorCode, NextHint};
use std::collections::BTreeMap;
use std::ffi::{c_void, OsString};
use std::fs::File;
use std::io::Read;
use std::marker::PhantomData;
use std::os::windows::ffi::OsStringExt;
use std::path::{Component, PathBuf, Prefix};
use std::ptr::null_mut;
use std::time::{Duration, Instant};
use windows::core::{IUnknown, IUnknown_Vtbl, Interface, GUID};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::System::Com::CoTaskMemFree;

const APPS_FOLDER: GUID = GUID::from_u128(0x1e87508d_89c2_42f0_8a7e_645a0f50ca58);
const ENUM_ITEMS: GUID = GUID::from_u128(0x94f60519_2850_4924_aa5a_d15e84868039);
const SHELL_ITEM: GUID = GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);
const SHELL_ITEM2: GUID = GUID::from_u128(0x7e9fb0d3_919f_4307_ab2e_9b1860310c93);
const ENUM_SHELL_ITEMS: GUID = GUID::from_u128(0x70629033_e363_4a28_a567_0db78006e6d7);
const APPX_FACTORY_CLASS: GUID = GUID::from_u128(0x5842a140_ff9f_4166_8f5c_62f5b7b0c781);
const APPX_FACTORY: GUID = GUID::from_u128(0xbeb94909_e451_438b_b5a7_d79e767b75d8);
const APP_MODEL: GUID = GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3);
const AUMID: PROPERTYKEY = PROPERTYKEY {
    fmtid: APP_MODEL,
    pid: 5,
};
const LINK_TARGET: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xb9b4b3fc_2b51_4a42_b5d8_324146afcf25),
    pid: 2,
};
const PACKAGE_FULL_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: APP_MODEL,
    pid: 21,
};
const FILESYSTEM: u32 = 0x4000_0000;
const MAX_ITEMS: usize = 2_048;
const MAX_MANIFEST_APPS: usize = 512;
const MAX_MANIFEST_BYTES: u64 = 2 * 1024 * 1024;
const MAX_STRING_UNITS: usize = 4_096;
const MAX_PATH_UNITS: u32 = 32_768;
const TIME_LIMIT: Duration = Duration::from_secs(5);

mod cache;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::target) struct PackagedApp {
    pub(in crate::target) id: String,
    pub(in crate::target) label: String,
    pub(in crate::target) exe_name: Option<String>,
}

#[link(name = "shell32")]
extern "system" {
    fn SHCreateItemFromParsingName(
        path: *const u16,
        context: *mut c_void,
        iid: *const GUID,
        result: *mut *mut c_void,
    ) -> i32;
    fn SHGetKnownFolderItem(
        folder: *const GUID,
        flags: u32,
        token: *mut c_void,
        iid: *const GUID,
        result: *mut *mut c_void,
    ) -> i32;
}

#[link(name = "ole32")]
extern "system" {
    fn CoCreateInstance(
        class: *const GUID,
        outer: *mut c_void,
        context: u32,
        iid: *const GUID,
        result: *mut *mut c_void,
    ) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetPackagePathByFullName(package: *const u16, length: *mut u32, path: *mut u16) -> i32;
}

#[link(name = "shlwapi")]
extern "system" {
    fn SHCreateMemStream(bytes: *const u8, length: u32) -> *mut c_void;
}

type InterfaceOut = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
type TextOut = unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> i32;
type BoolOut = unsafe extern "system" fn(*mut c_void, *mut i32) -> i32;

#[repr(C)]
struct ShellItem {
    unknown: IUnknown_Vtbl,
    bind: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        *const GUID,
        *const GUID,
        *mut *mut c_void,
    ) -> i32,
    parent: usize,
    name: unsafe extern "system" fn(*mut c_void, u32, *mut *mut u16) -> i32,
    attributes: unsafe extern "system" fn(*mut c_void, u32, *mut u32) -> i32,
    compare: usize,
}

#[repr(C)]
struct ShellItem2 {
    base: ShellItem,
    before_get_string: [usize; 9],
    get_string: unsafe extern "system" fn(*mut c_void, *const PROPERTYKEY, *mut *mut u16) -> i32,
}

#[repr(C)]
struct ShellEnum {
    unknown: IUnknown_Vtbl,
    next: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void, *mut u32) -> i32,
}

#[repr(C)]
struct AppxFactory {
    unknown: IUnknown_Vtbl,
    writers_and_readers: [usize; 2],
    manifest_reader: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32,
}

#[repr(C)]
struct ManifestReader {
    unknown: IUnknown_Vtbl,
    before_get_apps: [usize; 7],
    get_apps: InterfaceOut,
}

#[repr(C)]
struct ManifestEnum {
    unknown: IUnknown_Vtbl,
    current: InterfaceOut,
    has_current: BoolOut,
    advance: BoolOut,
}

#[repr(C)]
struct ManifestApp {
    unknown: IUnknown_Vtbl,
    get_string: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut u16) -> i32,
    get_id: TextOut,
}

struct Com<Vtable>(IUnknown, PhantomData<Vtable>);

impl<Vtable> Com<Vtable> {
    unsafe fn adopt(raw: *mut c_void) -> Option<Self> {
        (!raw.is_null()).then(|| Self(unsafe { IUnknown::from_raw(raw) }, PhantomData))
    }

    fn out(call: impl FnOnce(*mut *mut c_void) -> i32) -> Result<Self, i32> {
        let mut raw = null_mut();
        let status = call(&mut raw);
        let value = unsafe { Self::adopt(raw) };
        if status < 0 {
            return Err(status);
        }
        value.ok_or(0x8000_4003_u32 as i32)
    }

    fn raw(&self) -> *mut c_void {
        self.0.as_raw()
    }

    fn methods(&self) -> &Vtable {
        unsafe { &**self.raw().cast::<*const Vtable>() }
    }
}

struct TaskString(*mut u16);

impl Drop for TaskString {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) };
    }
}

fn shell_string(call: impl FnOnce(*mut *mut u16) -> i32) -> Option<String> {
    let mut value = TaskString(null_mut());
    if call(&mut value.0) < 0 || value.0.is_null() {
        return None;
    }
    let length = (0..MAX_STRING_UNITS).find(|&offset| unsafe { *value.0.add(offset) == 0 })?;
    let units = unsafe { std::slice::from_raw_parts(value.0, length) };
    String::from_utf16(units).ok()
}

fn packaged_id(id: &str) -> Option<(&str, &str)> {
    let (family, app_id) = id.split_once('!')?;
    let (name, publisher) = family.rsplit_once('_')?;
    let valid_part = |part: &str| {
        part.bytes()
            .all(|unit| unit.is_ascii_alphanumeric() || matches!(unit, b'.' | b'-'))
    };
    ((3..=50).contains(&name.len())
        && valid_part(name)
        && publisher.len() == 13
        && publisher.bytes().all(|unit| unit.is_ascii_alphanumeric())
        && (1..=64).contains(&app_id.len())
        && valid_part(app_id))
    .then_some((name, app_id))
}

fn blocked_image(name: &str) -> bool {
    forbidden_image(name)
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "windowsterminal.exe"
                | "wt.exe"
                | "openconsole.exe"
                | "conhost.exe"
                | "systemsettingsadminflows.exe"
                | "reg.exe"
                | "bcdedit.exe"
                | "dism.exe"
                | "lsass.exe"
                | "csrss.exe"
                | "winlogon.exe"
                | "wininit.exe"
                | "services.exe"
        )
}

pub(in crate::target) fn blocked(app: &PackagedApp) -> bool {
    let Some((package, app_id)) = packaged_id(&app.id) else {
        return true;
    };
    let restricted_id = |part: &str| {
        let lower = part.to_ascii_lowercase();
        blocked_image(&lower)
            || blocked_image(&format!("{lower}.exe"))
            || matches!(
                lower.as_str(),
                "microsoft.sechealthui"
                    | "microsoft.windows.sechealthui"
                    | "windowsdefender"
                    | "microsoft.windowsdefender"
                    | "microsoft.windows.windowsdefender"
                    | "microsoft.windowsterminal"
                    | "microsoft.windowsterminalpreview"
                    | "microsoft.windowsterminalcanary"
                    | "microsoft.powershell"
                    | "microsoft.powershellpreview"
                    | "microsoftcorporationii.windowssubsystemforlinux"
            )
    };
    restricted_id(package)
        || package
            .rsplit_once('.')
            .is_some_and(|(_, stem)| restricted_id(stem))
        || restricted_id(app_id)
        || app.exe_name.as_deref().is_some_and(blocked_image)
}

fn basename(path: &str) -> Option<String> {
    let name = path.rsplit(['\\', '/']).next()?;
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name.chars().any(|unit| {
            unit.is_control() || matches!(unit, ':' | '"' | '<' | '>' | '|' | '?' | '*')
        })
    {
        return None;
    }
    let (_, extension) = name.rsplit_once('.')?;
    (extension.eq_ignore_ascii_case("exe") || extension.eq_ignore_ascii_case("com"))
        .then(|| name.to_owned())
}

fn failed(message: impl Into<String>) -> ResolveError {
    ResolveError {
        code: ErrorCode::InternalError,
        message: message.into(),
        next: NextHint::InspectTarget,
    }
}

fn native_error(stage: &str, status: i32) -> ResolveError {
    failed(format!(
        "读取 Windows 应用目录失败（{stage}，0x{:08X}）",
        status as u32
    ))
}

struct Budget<'request> {
    allowed: &'request dyn Fn() -> bool,
    deadline: Instant,
}

impl Budget<'_> {
    fn check(&self) -> Result<(), ResolveError> {
        if !(self.allowed)() {
            return Err(ResolveError {
                code: ErrorCode::StaleRef,
                message: "已停止读取 Windows 应用目录".into(),
                next: NextHint::Reobserve,
            });
        }
        if Instant::now() >= self.deadline {
            return Err(failed("读取 Windows 应用目录超时，没有使用未扫完的结果"));
        }
        Ok(())
    }
}

fn package_path(full_name: &str) -> Option<PathBuf> {
    if full_name.len() > 127
        || !full_name
            .bytes()
            .all(|unit| unit.is_ascii_alphanumeric() || matches!(unit, b'.' | b'-' | b'_'))
    {
        return None;
    }
    let package: Vec<u16> = full_name.encode_utf16().chain([0]).collect();
    let mut length = 0;
    let status = unsafe { GetPackagePathByFullName(package.as_ptr(), &mut length, null_mut()) };
    if status != 122 || !(2..=MAX_PATH_UNITS).contains(&length) {
        return None;
    }
    let mut path = vec![0; length as usize];
    if unsafe { GetPackagePathByFullName(package.as_ptr(), &mut length, path.as_mut_ptr()) } != 0 {
        return None;
    }
    let end = path.iter().position(|&unit| unit == 0)?;
    let path = PathBuf::from(OsString::from_wide(&path[..end]));
    let disk = matches!(
        path.components().next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    );
    (disk && path.is_absolute()).then_some(path)
}

fn manifest(
    factory: &Com<AppxFactory>,
    full_name: &str,
    budget: &Budget<'_>,
) -> Result<Option<Com<ManifestEnum>>, ResolveError> {
    budget.check()?;
    let Some(path) = package_path(full_name) else {
        return Ok(None);
    };
    budget.check()?;
    let Ok(file) = File::open(path.join("AppxManifest.xml")) else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.is_empty()
        || bytes.len() as u64 > MAX_MANIFEST_BYTES
    {
        return Ok(None);
    }
    budget.check()?;
    let Some(stream) =
        (unsafe { Com::<()>::adopt(SHCreateMemStream(bytes.as_ptr(), bytes.len() as u32)) })
    else {
        return Ok(None);
    };
    let Ok(reader) = Com::<ManifestReader>::out(|output| unsafe {
        (factory.methods().manifest_reader)(factory.raw(), stream.raw(), output)
    }) else {
        return Ok(None);
    };
    budget.check()?;
    Ok(Com::out(|output| unsafe { (reader.methods().get_apps)(reader.raw(), output) }).ok())
}

fn from_manifest(
    apps: &Com<ManifestEnum>,
    id: &str,
    budget: &Budget<'_>,
) -> Result<Option<Option<String>>, ResolveError> {
    budget.check()?;
    let mut current = 0;
    if unsafe { (apps.methods().has_current)(apps.raw(), &mut current) } < 0 {
        return Ok(None);
    }
    for _ in 0..MAX_MANIFEST_APPS {
        budget.check()?;
        if current == 0 {
            return Ok(None);
        }
        let Ok(app) = Com::<ManifestApp>::out(|output| unsafe {
            (apps.methods().current)(apps.raw(), output)
        }) else {
            return Ok(None);
        };
        let manifest_id =
            shell_string(|output| unsafe { (app.methods().get_id)(app.raw(), output) });
        if manifest_id.is_some_and(|value| value.eq_ignore_ascii_case(id)) {
            let exe = shell_string(|output| unsafe {
                (app.methods().get_string)(
                    app.raw(),
                    windows::core::w!("Executable").as_ptr(),
                    output,
                )
            });
            return Ok(match exe.as_deref() {
                Some(path) if !path.is_empty() => basename(path).map(Some),
                _ => Some(None),
            });
        }
        if unsafe { (apps.methods().advance)(apps.raw(), &mut current) } < 0 {
            return Ok(None);
        }
    }
    if current != 0 {
        return Err(failed("Windows 应用包中的条目数超过上限"));
    }
    Ok(None)
}

fn read_app(
    item: &Com<ShellItem>,
    factory: &Com<AppxFactory>,
    budget: &Budget<'_>,
) -> Result<Option<PackagedApp>, ResolveError> {
    let mut attributes = 0;
    if unsafe { (item.methods().attributes)(item.raw(), FILESYSTEM, &mut attributes) } < 0
        || attributes & FILESYSTEM != 0
    {
        return Ok(None);
    }
    budget.check()?;
    let Ok(properties) = Com::<ShellItem2>::out(|output| unsafe {
        (item.methods().unknown.QueryInterface)(item.raw(), &SHELL_ITEM2, output).0
    }) else {
        return Ok(None);
    };
    let get = |key: &PROPERTYKEY| {
        shell_string(|output| unsafe {
            (properties.methods().get_string)(properties.raw(), key, output)
        })
    };
    let Some(id) = get(&AUMID).filter(|id| packaged_id(id).is_some()) else {
        return Ok(None);
    };
    budget.check()?;
    let Some(full_name) = get(&PACKAGE_FULL_NAME) else {
        return Ok(None);
    };
    let Some(apps) = manifest(factory, &full_name, budget)? else {
        return Ok(None);
    };
    let Some(mut exe_name) = from_manifest(&apps, &id, budget)? else {
        return Ok(None);
    };
    budget.check()?;
    if exe_name.is_none() {
        exe_name = get(&LINK_TARGET).as_deref().and_then(basename);
    }
    budget.check()?;
    let Some(label) =
        shell_string(|output| unsafe { (item.methods().name)(item.raw(), 0, output) }).filter(
            |label| {
                !label.trim().is_empty() && !label.to_ascii_lowercase().starts_with("ms-resource:")
            },
        )
    else {
        return Ok(None);
    };
    Ok(Some(PackagedApp {
        id,
        label,
        exe_name,
    }))
}

fn factory() -> Result<Com<AppxFactory>, ResolveError> {
    Com::<AppxFactory>::out(|output| unsafe {
        CoCreateInstance(&APPX_FACTORY_CLASS, null_mut(), 1, &APPX_FACTORY, output)
    })
    .map_err(|status| native_error("安装包清单读取接口", status))
}

pub(in crate::target) fn recheck(app: &PackagedApp, allowed: &dyn Fn() -> bool) -> bool {
    if !allowed() || packaged_id(&app.id).is_none() {
        return false;
    }
    let budget = Budget {
        allowed,
        deadline: Instant::now() + TIME_LIMIT,
    };
    let path: Vec<u16> = format!(r"shell:AppsFolder\{}", app.id)
        .encode_utf16()
        .chain([0])
        .collect();
    let Ok(item) = Com::<ShellItem>::out(|output| unsafe {
        SHCreateItemFromParsingName(path.as_ptr(), null_mut(), &SHELL_ITEM, output)
    }) else {
        return false;
    };
    let Ok(factory) = factory() else {
        return false;
    };
    matches!(read_app(&item, &factory, &budget), Ok(Some(ref fresh)) if fresh == app)
}

pub(super) fn installed(allowed: &impl Fn() -> bool) -> Result<Vec<PackagedApp>, ResolveError> {
    cache::catalog(allowed, || scan(allowed))
}

fn scan(allowed: &impl Fn() -> bool) -> Result<Vec<PackagedApp>, ResolveError> {
    let budget = Budget {
        allowed,
        deadline: Instant::now() + TIME_LIMIT,
    };
    budget.check()?;
    let folder = Com::<ShellItem>::out(|output| unsafe {
        SHGetKnownFolderItem(&APPS_FOLDER, 0, null_mut(), &SHELL_ITEM, output)
    })
    .map_err(|status| native_error("AppsFolder", status))?;
    budget.check()?;
    let items = Com::<ShellEnum>::out(|output| unsafe {
        (folder.methods().bind)(
            folder.raw(),
            null_mut(),
            &ENUM_ITEMS,
            &ENUM_SHELL_ITEMS,
            output,
        )
    })
    .map_err(|status| native_error("枚举接口", status))?;
    budget.check()?;
    let factory = factory()?;

    let mut found = BTreeMap::new();
    for index in 0..=MAX_ITEMS {
        budget.check()?;
        let mut raw = null_mut();
        let mut count = 0;
        let status = unsafe { (items.methods().next)(items.raw(), 1, &mut raw, &mut count) };
        let item = unsafe { Com::<ShellItem>::adopt(raw) };
        budget.check()?;
        match (status, count, item) {
            (1, 0, None) => return Ok(found.into_values().collect()),
            (0, 1, Some(item)) if index < MAX_ITEMS => {
                if let Some(app) = read_app(&item, &factory, &budget)? {
                    let key = app.id.to_ascii_lowercase();
                    if found
                        .get(&key)
                        .is_some_and(|previous: &PackagedApp| previous.exe_name != app.exe_name)
                    {
                        return Err(failed("同一 Windows 应用标识返回了不同的可执行文件"));
                    }
                    found.entry(key).or_insert(app);
                }
            }
            (0, 1, Some(_)) => return Err(failed("Windows 应用目录的条目数超过上限")),
            _ => return Err(native_error("读取下一个条目", status)),
        }
    }
    Err(failed("Windows 应用目录的条目数超过上限"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: &str, exe_name: Option<&str>) -> PackagedApp {
        PackagedApp {
            id: id.into(),
            label: "支付功能说明（测试）".into(),
            exe_name: exe_name.map(str::to_owned),
        }
    }

    #[test]
    fn packaged_id_requires_plain_package_family_and_app_id() {
        assert_eq!(
            packaged_id("Example.Editor_0123456789abc!Main"),
            Some(("Example.Editor", "Main"))
        );
        for id in [
            "Example.Editor!Main",
            "Example.Editor_abc!Main",
            "Example.Editor_0123456789abc!Main!Alt",
            "Example.Editor_0123456789abc!",
            r"shell:AppsFolder\Example.Editor_0123456789abc!Main",
            "Example.Editor_0123456789abc!Main.lnk /arg",
        ] {
            assert!(packaged_id(id).is_none(), "{id}");
        }
    }

    #[test]
    fn safety_uses_package_app_id_and_image_but_not_display_name() {
        for app in [
            sample("Microsoft.Windows.SecHealthUI_0123456789abc!App", None),
            sample("Microsoft.WindowsTerminalPreview_0123456789abc!App", None),
            sample("Example.Tool_0123456789abc!RunAs", None),
            sample("Example.Tool_0123456789abc!Main", Some("PowerShell.EXE")),
            sample("Example.Tool_0123456789abc!Main", Some("aerodesk.exe")),
            sample("Example.Tool_0123456789abc!Main", Some("Enpass.exe")),
        ] {
            assert!(blocked(&app), "{app:?}");
        }
        assert!(!blocked(&sample("Example.Editor_0123456789abc!Main", None)));
        assert!(!blocked(&sample(
            "Example.TerminalNotes_0123456789abc!Main",
            Some("Notes.exe")
        )));
    }

    #[test]
    fn manifest_executable_keeps_only_the_filename() {
        assert_eq!(basename(r"bin\Editor.EXE").as_deref(), Some("Editor.EXE"));
        assert!(basename(r#"cmd.exe /c "payload""#).is_none());
        assert!(basename(r"bin\Editor.lnk").is_none());
    }

    #[test]
    fn cancellation_precedes_com_and_timeout() {
        let error = installed(&|| false).err().unwrap();
        assert_eq!(error.code, ErrorCode::StaleRef);
        assert_eq!(error.next, NextHint::Reobserve);
        let budget = Budget {
            allowed: &|| true,
            deadline: Instant::now(),
        };
        assert_eq!(budget.check().err().unwrap().code, ErrorCode::InternalError);
    }
}
