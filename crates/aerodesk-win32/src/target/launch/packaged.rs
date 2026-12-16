use super::super::package_worker;
use super::super::process::Process;
use super::super::resolve::packages::PackagedApp;
use super::{
    activate_existing, catalog, failed, sleep, standard_launcher, stopped, success, unknown,
    ActionEffect, Duration, ErrorCode, Instant, LaunchAppRequest, LaunchAppResult, NextHint,
    ScanError, Target, POLL_INTERVAL,
};
use windows::core::{IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT, PCWSTR};
use windows::Win32::System::Com::{
    CoAllowSetForegroundWindow, CoCreateInstance, CLSCTX_LOCAL_SERVER,
};

mod window_wait;

const ACTIVATION_MANAGER: GUID = GUID::from_u128(0x45ba127d_10a8_46ea_8ab7_56ea9078943c);
const NO_ERROR_UI: i32 = 2;

#[repr(transparent)]
#[derive(Clone)]
struct ActivationManager(IUnknown);

#[repr(C)]
struct ActivationMethods {
    base: IUnknown_Vtbl,
    activate:
        unsafe extern "system" fn(*mut core::ffi::c_void, PCWSTR, PCWSTR, i32, *mut u32) -> HRESULT,
}

unsafe impl Interface for ActivationManager {
    type Vtable = ActivationMethods;
    const IID: GUID = GUID::from_u128(0x2e941141_7f97_4756_ba1d_9decde894a3d);
}

fn activate_once(
    id: &str,
    live: &dyn Fn() -> bool,
    commit: &dyn Fn() -> bool,
) -> Result<u32, String> {
    let manager: ActivationManager =
        unsafe { CoCreateInstance(&ACTIVATION_MANAGER, None, CLSCTX_LOCAL_SERVER) }
            .map_err(|error| format!("系统应用激活服务不可用：{:08x}", error.code().0))?;
    let identifier: Vec<u16> = id.encode_utf16().chain([0]).collect();
    let mut pid = 0;
    if !commit() {
        return Err("未获得本次启动许可".into());
    }
    let _ = unsafe { CoAllowSetForegroundWindow(&manager.0, None) };
    if !live() {
        return Err("控制中断，未继续请求激活".into());
    }
    let status = unsafe {
        (manager.vtable().activate)(
            manager.as_raw(),
            PCWSTR(identifier.as_ptr()),
            PCWSTR::null(),
            NO_ERROR_UI,
            &mut pid,
        )
    };
    if status.is_err() || pid == 0 {
        return Err(format!("系统未返回有效的应用进程：{:08x}", status.0));
    }
    Ok(pid)
}

fn matches_app(app: &PackagedApp, image: &str, identity: Option<&str>) -> bool {
    app.exe_name
        .as_deref()
        .is_some_and(|exe| exe.eq_ignore_ascii_case(image))
        && identity.is_some_and(|id| id.eq_ignore_ascii_case(&app.id))
}

fn matches_window(target: &Target, app: &PackagedApp, instance: Option<&Process>) -> bool {
    let process = target.hosted.as_ref().unwrap_or(&target.process);
    instance.is_none_or(|expected| {
        expected.pid == process.pid && expected.started == process.started && expected.alive()
    }) && matches_app(app, &process.app, process.application_id().as_deref())
        && !target.is_non_activating_tool()
        && target.same_instance()
}

pub(super) fn launch(
    app: PackagedApp,
    request: &LaunchAppRequest,
    timeout: Duration,
    epoch: u64,
    allowed: &impl Fn() -> bool,
) -> LaunchAppResult {
    if request.document.is_some() || !standard_launcher() {
        return failed(
            epoch,
            ErrorCode::HardForbidden,
            NextHint::HandoffToUser,
            "商店应用只支持非提权、无文档启动",
        );
    }
    let mut existing = Vec::new();
    let windows = match catalog::scan_launchable(allowed) {
        Ok(windows) => windows,
        Err(ScanError::Stopped) => return stopped(epoch),
        Err(ScanError::Windows(reason)) => {
            return failed(epoch, ErrorCode::InternalError, NextHint::Reobserve, reason);
        }
    };
    for candidate in windows {
        if !allowed() {
            return stopped(epoch);
        }
        if matches_window(&candidate, &app, None) {
            existing.push(candidate);
        }
    }
    if existing.len() > 1 {
        return failed(
            epoch,
            ErrorCode::AmbiguousTarget,
            NextHint::Disambiguate,
            "同一商店应用有多个可用窗口，请按窗口编号选择，未切换也未启动",
        );
    }
    if let Some(window) = existing.first().filter(|_| request.reuse_existing) {
        let result = activate_existing(window, epoch, allowed);
        if result.ok
            && (!allowed()
                || !Target::foreground().ok().is_some_and(|fresh| {
                    fresh.window.window_id == window.window.window_id
                        && matches_window(&fresh, &app, None)
                }))
        {
            return unknown(
                epoch,
                ActionEffect::Unverified,
                "切换后未核实原商店应用窗口，请检查前台",
            );
        }
        return result;
    }
    let origin = window_wait::Origin::capture();
    let selected = app.clone();
    let pid = match package_worker::run(
        timeout.min(Duration::from_secs(5)),
        allowed,
        move |live, commit| {
            if !super::resolve::packages::recheck(&selected, live) {
                return Err("应用注册或安装清单已变化，未激活".into());
            }
            activate_once(&selected.id, live, commit)
        },
    ) {
        Ok(pid) => pid,
        Err(error) if error.committed => {
            return unknown(epoch, ActionEffect::Unverified, error.message);
        }
        Err(_) if !allowed() => return stopped(epoch),
        Err(error) => {
            return failed(
                epoch,
                ErrorCode::InternalError,
                NextHint::Reobserve,
                error.message,
            )
        }
    };
    let Ok(instance) = Process::open(pid) else {
        return unknown(
            epoch,
            ActionEffect::Unverified,
            "激活已提交，但无法核实应用进程，勿重复启动",
        );
    };
    window_wait::confirm(&app, &instance, &existing, origin, epoch, timeout, allowed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires Windows application activation service; does not activate an app"]
    fn live_app_activation_service_without_commit() {
        let prepared = package_worker::run(Duration::from_secs(3), &|| true, |_, _| {
            let answer = activate_once("", &|| true, &|| false);
            Ok(answer == Err("未获得本次启动许可".into()))
        });
        assert!(matches!(prepared, Ok(true)));
    }

    #[test]
    fn host_process_or_other_entry_point_is_not_a_match() {
        let app = PackagedApp {
            label: "示例".into(),
            id: "Example.Reader_123456789abcd!Reader".into(),
            exe_name: Some("Reader.exe".into()),
        };
        assert!(matches_app(&app, "reader.exe", Some(&app.id)));
        assert!(!matches_app(
            &app,
            "ApplicationFrameHost.exe",
            Some(&app.id)
        ));
        assert!(!matches_app(&app, "reader.exe", None));
        assert!(!matches_app(
            &app,
            "reader.exe",
            Some("Example.Reader_123456789abcd!Other")
        ));
    }
}
