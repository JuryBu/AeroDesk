use super::activate::{activate_until, FocusError, Progress};
use super::catalog::{self, ScanError};
use super::process::{birth_time, image_path, standard_launcher, verify_access};
use super::resolve::{self, Executable, LaunchTarget};
use super::shell;
use super::{Target, WindowKey};
use aerodesk_protocol::{
    ActionEffect, ActionPhase, ErrorCode, LaunchAppRequest, LaunchAppResult, NextHint,
    WindowSummary,
};
use std::os::windows::io::AsRawHandle;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{ERROR_ELEVATION_REQUIRED, HANDLE, WAIT_TIMEOUT};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowLongW, IsIconic, GWL_EXSTYLE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT,
};

const POLL_INTERVAL: Duration = Duration::from_millis(50);

mod handoff;
mod packaged;
mod scope;

fn result(
    epoch: u64,
    phase: ActionPhase,
    effect: ActionEffect,
    code: ErrorCode,
    next: NextHint,
    message: impl Into<String>,
) -> LaunchAppResult {
    LaunchAppResult {
        ok: false,
        phase,
        effect,
        window: None,
        reused: false,
        control_epoch: Some(epoch),
        skill_hints: Vec::new(),
        code: Some(code),
        message: Some(message.into()),
        next: Some(next),
        owner: None,
        post_observe: None,
    }
}

pub(super) fn failed(
    epoch: u64,
    code: ErrorCode,
    next: NextHint,
    message: impl Into<String>,
) -> LaunchAppResult {
    result(
        epoch,
        ActionPhase::Failed,
        ActionEffect::None,
        code,
        next,
        message,
    )
}

fn stopped(epoch: u64) -> LaunchAppResult {
    result(
        epoch,
        ActionPhase::Cancelled,
        ActionEffect::None,
        ErrorCode::StaleRef,
        NextHint::Reobserve,
        "桌面控制已撤销或连接已断开，未启动或切换应用",
    )
}

fn unknown(epoch: u64, effect: ActionEffect, message: impl Into<String>) -> LaunchAppResult {
    result(
        epoch,
        ActionPhase::Unknown,
        effect,
        ErrorCode::OutcomeUnknown,
        NextHint::CheckOperationDiff,
        message,
    )
}

fn focus_effect(progress: Progress) -> ActionEffect {
    if progress.restored {
        ActionEffect::Partial
    } else {
        ActionEffect::Unverified
    }
}

fn same_launch_window(expected: &Target, fresh: &Target) -> bool {
    let expected_image = &expected.hosted.as_ref().unwrap_or(&expected.process).path;
    let fresh_image = &fresh.hosted.as_ref().unwrap_or(&fresh.process).path;
    expected.key == fresh.key
        && expected.window.window_id == fresh.window.window_id
        && expected
            .process
            .path
            .as_os_str()
            .eq_ignore_ascii_case(fresh.process.path.as_os_str())
        && expected_image
            .as_os_str()
            .eq_ignore_ascii_case(fresh_image.as_os_str())
}

pub(super) fn fresh_focused_window(
    expected: &Target,
    allowed: &impl Fn() -> bool,
) -> Option<Target> {
    if !allowed() {
        return None;
    }
    Target::from_handle(expected.handle()).ok().filter(|fresh| {
        same_launch_window(expected, fresh)
            && !fresh.is_non_activating_tool()
            && fresh.window.focused
            && fresh.responsive()
            && fresh.current(false)
            && allowed()
    })
}

pub(super) fn verified_background_window(
    expected: &Target,
    allowed: &impl Fn() -> bool,
    matches_app: impl Fn(&Target) -> bool,
) -> Option<WindowSummary> {
    if !allowed() {
        return None;
    }
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.is_invalid() || foreground == expected.handle() {
        return None;
    }
    let windows = catalog::scan_launchable(allowed).ok()?;
    let mut matching = windows
        .into_iter()
        .filter(|window| allowed() && matches_app(window));
    let fresh = matching.next()?;
    if matching.next().is_some() || !allowed() || !same_launch_window(expected, &fresh) {
        return None;
    }
    let handle = fresh.handle();
    let style = unsafe { GetWindowLongW(handle, GWL_EXSTYLE) } as u32;
    if fresh.window.focused
        || fresh.is_non_activating_tool()
        || style & (WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0 | WS_EX_TRANSPARENT.0) != 0
        || !fresh.responsive()
        || unsafe { IsIconic(handle) }.as_bool()
        || !shell::clear_focus_probe_points(&fresh)
        || !fresh.same_instance()
        || unsafe { IsIconic(handle) }.as_bool()
        || !fresh.responsive()
        || unsafe { GetForegroundWindow() } != foreground
        || !allowed()
    {
        return None;
    }
    Some(fresh.window)
}

pub(super) fn submitted_window(
    epoch: u64,
    window: WindowSummary,
    reused: bool,
    reason: &str,
) -> LaunchAppResult {
    LaunchAppResult {
        ok: false,
        phase: ActionPhase::Submitted,
        effect: ActionEffect::Unverified,
        window: Some(window),
        reused,
        control_epoch: Some(epoch),
        skill_hints: Vec::new(),
        code: None,
        message: Some(format!(
            "已核实应用窗口存在，尚未核实前台：{reason}。请用 desktop_windows 复核，在 desktop_act_batch 中只对该 window_id 执行 focus，核实前台后再 desktop_observe；不要重复启动。"
        )),
        next: Some(NextHint::InspectTarget),
        owner: None,
        post_observe: None,
    }
}

fn success(
    epoch: u64,
    window: WindowSummary,
    reused: bool,
    with_document: bool,
) -> LaunchAppResult {
    if !window.focused {
        return unknown(
            epoch,
            ActionEffect::Partial,
            "窗口已出现，但没有核实前台焦点，请检查原窗口",
        );
    }
    LaunchAppResult {
        ok: true,
        phase: ActionPhase::Succeeded,
        effect: ActionEffect::Confirmed,
        window: Some(window),
        reused,
        control_epoch: Some(epoch),
        skill_hints: Vec::new(),
        code: None,
        message: with_document.then(|| "已核实应用窗口，未核对文档内容".into()),
        next: None,
        owner: None,
        post_observe: None,
    }
}

fn success_non_activating(
    epoch: u64,
    window: WindowSummary,
    reused: bool,
    with_document: bool,
) -> LaunchAppResult {
    if !window.non_activating {
        return success(epoch, window, reused, with_document);
    }
    LaunchAppResult {
        ok: true,
        phase: ActionPhase::Succeeded,
        effect: ActionEffect::Confirmed,
        window: Some(window),
        reused,
        control_epoch: Some(epoch),
        skill_hints: Vec::new(),
        code: None,
        message: Some(if with_document {
            "已核实可见非激活悬浮工具窗（不切前台，未核对文档内容）；请按其 window_id 直接观察或点击".into()
        } else {
            "已核实可见非激活悬浮工具窗（不切前台）；请按其 window_id 直接观察或点击".into()
        }),
        next: None,
        owner: None,
        post_observe: None,
    }
}

fn confirm_existing_non_activating(
    target: &Target,
    executable: &Executable,
    epoch: u64,
    allowed: &impl Fn() -> bool,
) -> LaunchAppResult {
    if !allowed() {
        return stopped(epoch);
    }
    sleep(POLL_INTERVAL);
    if !allowed() {
        return stopped(epoch);
    }
    let targets = match catalog::scan_launchable(allowed) {
        Ok(targets) => targets,
        Err(ScanError::Stopped) => return stopped(epoch),
        Err(ScanError::Windows(message)) => {
            return failed(
                epoch,
                ErrorCode::InternalError,
                NextHint::Reobserve,
                message,
            );
        }
    };
    let mut standard_windows = Vec::new();
    let mut floating_tools = Vec::new();
    for item in targets {
        if !allowed() {
            return stopped(epoch);
        }
        if resolve::same_image(&item.process.path, executable) {
            if item.is_strict_launch_tool() {
                floating_tools.push(item);
            } else {
                standard_windows.push(item);
            }
        }
    }
    if let ([], [fresh]) = (standard_windows.as_slice(), floating_tools.as_slice()) {
        if fresh.key == target.key
            && fresh.is_strict_launch_tool()
            && fresh.responsive()
            && fresh.current(false)
            && !fresh.window.focused
        {
            if !allowed() {
                return stopped(epoch);
            }
            return success_non_activating(epoch, fresh.window.clone(), true, false);
        }
    }
    failed(
        epoch,
        ErrorCode::StaleRef,
        NextHint::Reobserve,
        "现有非激活悬浮工具窗在复核时已变化或出现新窗口，请重新观察",
    )
}

fn launch_timeout(request: &LaunchAppRequest) -> Result<Duration, &'static str> {
    if request.operation_id.trim().is_empty() {
        return Err("operation_id 不能为空或只含空白");
    }
    let timeout = request.timeout_ms.unwrap_or(5_000);
    if !(500..=30_000).contains(&timeout) {
        return Err("timeout_ms 必须在 500 至 30000 之间");
    }
    Ok(Duration::from_millis(timeout))
}

fn activate_existing(
    target: &Target,
    epoch: u64,
    timeout: Duration,
    allowed: &impl Fn() -> bool,
    matches_app: impl Fn(&Target) -> bool,
) -> LaunchAppResult {
    let deadline = Instant::now() + timeout;
    let within_budget = || allowed() && Instant::now() < deadline;
    let (progress, reason) = match activate_until(target, &within_budget, Some(deadline)) {
        Ok(progress) => {
            if let Some(fresh) = fresh_focused_window(target, &within_budget).filter(&matches_app) {
                if fresh.current(false) && within_budget() {
                    return success(epoch, fresh.window, true, false);
                }
            }
            if !progress.submitted() {
                return if allowed() {
                    failed(
                        epoch,
                        ErrorCode::StaleRef,
                        NextHint::Reobserve,
                        "现有窗口已变化或未能及时核实，未执行切换",
                    )
                } else {
                    stopped(epoch)
                };
            }
            (progress, "最后核实时窗口已不在前台")
        }
        Err(FocusError::Stopped) if allowed() => {
            return failed(
                epoch,
                ErrorCode::Busy,
                NextHint::Reobserve,
                "等待切换超时，未提交切换",
            );
        }
        Err(FocusError::Stopped) => return stopped(epoch),
        Err(FocusError::Stale(reason)) => {
            return failed(epoch, ErrorCode::StaleRef, NextHint::Reobserve, reason);
        }
        Err(FocusError::Forbidden(reason)) => {
            return failed(
                epoch,
                ErrorCode::HardForbidden,
                NextHint::HandoffToUser,
                reason,
            );
        }
        Err(FocusError::ForegroundUnverified { reason, progress }) if progress.submitted() => {
            (progress, reason)
        }
        Err(FocusError::None(reason) | FocusError::ForegroundUnverified { reason, .. }) => {
            return failed(epoch, ErrorCode::Busy, NextHint::Reobserve, reason);
        }
        Err(FocusError::Unknown { reason, restored }) => {
            return unknown(
                epoch,
                if restored {
                    ActionEffect::Partial
                } else {
                    ActionEffect::Unverified
                },
                reason,
            );
        }
    };
    if let Some(fresh) = verified_background_window(target, &within_budget, matches_app) {
        return submitted_window(epoch, fresh, true, reason);
    }
    unknown(
        epoch,
        focus_effect(progress),
        if allowed() {
            format!("{reason}，未能复核唯一可用窗口，请查现状，不重复启动")
        } else {
            "已请求还原或切换，随后控制中断；请查原操作，不重复启动".into()
        },
    )
}

fn existing(
    executable: &Executable,
    epoch: u64,
    timeout: Duration,
    allowed: &impl Fn() -> bool,
) -> Option<LaunchAppResult> {
    let targets = match catalog::scan_launchable(allowed) {
        Ok(targets) => targets,
        Err(ScanError::Stopped) => return Some(stopped(epoch)),
        Err(ScanError::Windows(message)) => {
            return Some(failed(
                epoch,
                ErrorCode::InternalError,
                NextHint::Reobserve,
                message,
            ));
        }
    };
    let mut standard_windows = Vec::new();
    let mut floating_tools = Vec::new();
    for target in targets {
        if !allowed() {
            return Some(stopped(epoch));
        }
        if resolve::same_image(&target.process.path, executable) {
            if target.is_strict_launch_tool() {
                floating_tools.push(target);
            } else {
                standard_windows.push(target);
            }
        }
        if !allowed() {
            return Some(stopped(epoch));
        }
    }
    match standard_windows.as_slice() {
        [target] => Some(activate_existing(
            target,
            epoch,
            timeout,
            allowed,
            |candidate| resolve::same_image(&candidate.process.path, executable),
        )),
        many if many.len() > 1 => Some(failed(
            epoch,
            ErrorCode::AmbiguousTarget,
            NextHint::Disambiguate,
            "同一程序有多个窗口，请列出窗口并按编号选择，未切换也未新开",
        )),
        _ => match floating_tools.as_slice() {
            [] => None,
            [tool] => Some(confirm_existing_non_activating(
                tool, executable, epoch, allowed,
            )),
            _ => Some(failed(
                epoch,
                ErrorCode::AmbiguousTarget,
                NextHint::Disambiguate,
                "同一程序有多个悬浮工具窗，请列出窗口并按 window_id 选择，未新开",
            )),
        },
    }
}

fn wait_for_window(
    child: &Child,
    started: u64,
    executable: &Executable,
    before_visible: Option<&[WindowKey]>,
    timeout: Duration,
    epoch: u64,
    with_document: bool,
    allowed: &impl Fn() -> bool,
) -> LaunchAppResult {
    use handoff::{Decision, Handoff};

    let process = HANDLE(child.as_raw_handle());
    let pid = child.id();
    let deadline = Instant::now() + timeout;
    let within_budget = || allowed() && Instant::now() < deadline;
    let mut handoff = Handoff::new(deadline);
    let mut ambiguous = false;
    let interrupted = || {
        unknown(
            epoch,
            ActionEffect::Partial,
            "已启动进程，控制中断；没有继续等待或切换窗口",
        )
    };
    loop {
        if !allowed() {
            return interrupted();
        }
        let process_alive = unsafe { WaitForSingleObject(process, 0) } == WAIT_TIMEOUT;
        if !allowed() {
            return interrupted();
        }
        if !handoff.start_scan(Instant::now(), process_alive) {
            break;
        }
        let targets = match catalog::scan_launchable(&within_budget) {
            Ok(targets) => targets,
            Err(ScanError::Stopped) => break,
            Err(ScanError::Windows(message)) => {
                return unknown(epoch, ActionEffect::Partial, message)
            }
        };
        let mut ready_child = Vec::new();
        let mut ready_reused = Vec::new();
        for target in targets {
            if !within_budget() {
                break;
            }
            let same_img = resolve::same_image(&target.process.path, executable)
                && target.same_instance()
                && target.responsive()
                && !unsafe { IsIconic(target.handle()) }.as_bool();
            if same_img {
                if target.process.pid == pid && target.process.started == started {
                    ready_child.push(target);
                } else if before_visible.is_some_and(|before| !before.contains(&target.key)) {
                    ready_reused.push(target);
                }
            }
        }
        if !within_budget() {
            break;
        }
        let (ready, reused_handoff) = if !ready_child.is_empty() {
            (ready_child, false)
        } else {
            (ready_reused, true)
        };
        ambiguous = ready.len() > 1;
        let candidate = match ready.as_slice() {
            [target] if target.is_strict_launch_tool() => Some((target.key, true)),
            [target] if !target.is_non_activating_tool() => Some((target.key, false)),
            _ => None,
        };
        match handoff.after_scan(Instant::now(), candidate) {
            Decision::Wait(delay) => {
                sleep(delay);
                continue;
            }
            Decision::Expired => break,
            Decision::Verify => {}
        }
        let [target] = ready.as_slice() else {
            break;
        };
        if !within_budget()
            || !target.same_instance()
            || unsafe { IsIconic(target.handle()) }.as_bool()
        {
            break;
        }
        if target.is_strict_launch_tool() {
            let refreshed = Target::from_handle(target.handle())
                .ok()
                .filter(|candidate| {
                    candidate.key == target.key
                        && candidate.is_strict_launch_tool()
                        && candidate.responsive()
                        && candidate.current(false)
                        && !candidate.window.focused
                });
            if !within_budget() {
                break;
            }
            return match refreshed {
                Some(candidate) => {
                    success_non_activating(epoch, candidate.window, reused_handoff, with_document)
                }
                None => unknown(
                    epoch,
                    ActionEffect::Partial,
                    "非激活悬浮工具窗在最后核对时变化，不重复启动",
                ),
            };
        }
        if target.is_non_activating_tool() {
            break;
        }
        let reason = match activate_until(target, &within_budget, Some(deadline)) {
            Ok(_) => {
                if let Some(fresh) = fresh_focused_window(target, &within_budget) {
                    return success(epoch, fresh.window, reused_handoff, with_document);
                }
                "最后核实时窗口已不在前台"
            }
            Err(FocusError::ForegroundUnverified { reason, .. }) => reason,
            Err(error) => {
                return unknown(
                    epoch,
                    ActionEffect::Partial,
                    format!("进程已启动，{}，请查原操作，不重复启动", error.reason()),
                );
            }
        };
        if !with_document {
            if let Some(fresh) = verified_background_window(target, &within_budget, |candidate| {
                resolve::same_image(&candidate.process.path, executable)
            }) {
                return submitted_window(epoch, fresh, reused_handoff, reason);
            }
        }
        if !allowed() {
            return interrupted();
        }
        return unknown(
            epoch,
            ActionEffect::Partial,
            format!("{reason}，应用启动已提交但结果未核实，请查原操作，不重复启动"),
        );
    }
    if !allowed() {
        return interrupted();
    }
    if ambiguous {
        result(
            epoch,
            ActionPhase::Unknown,
            ActionEffect::Partial,
            ErrorCode::AmbiguousTarget,
            NextHint::Disambiguate,
            "进程已启动，但有多个可用窗口，无法确定目标窗口；不要重启应用",
        )
    } else {
        unknown(
            epoch,
            ActionEffect::Partial,
            if handoff.launcher_exited() {
                "启动进程已退出，未能连续核实唯一接手窗口，请检查窗口现状，不重复启动"
            } else {
                "进程已启动，但等待超时，没有核实到可用窗口"
            },
        )
    }
}

pub(crate) fn launch(
    request: &LaunchAppRequest,
    epoch: u64,
    allowed: impl Fn() -> bool,
    caller_host: &str,
) -> LaunchAppResult {
    let timeout = match launch_timeout(request) {
        Ok(timeout) => timeout,
        Err(message) => {
            return failed(
                epoch,
                ErrorCode::InvalidParams,
                NextHint::FixRequest,
                message,
            )
        }
    };
    if !allowed() {
        return stopped(epoch);
    }
    let resolved = resolve::resolve(&request.app, request.document.as_deref(), &allowed);
    if !allowed() {
        return stopped(epoch);
    }
    let (target, document) = match resolved {
        Ok(resolved) => resolved,
        Err(error)
            if matches!(request.scope.as_ref(),
            Some(aerodesk_protocol::AuthorizationScope::Restricted { allowed_apps, .. }) if !allowed_apps.is_empty()) =>
        {
            return failed(
                epoch,
                error.code,
                error.next,
                "无法在授权范围内唯一核实实际程序，未执行",
            );
        }
        Err(error) => return failed(epoch, error.code, error.next, error.message),
    };
    if let Err(code) = scope::check(&target, request.scope.as_ref(), caller_host) {
        return failed(
            epoch,
            code,
            NextHint::HandoffToUser,
            "实际程序不在授权范围内或属于受保护的应用，未执行",
        );
    }
    let executable = match target {
        LaunchTarget::Native(executable) => executable,
        LaunchTarget::Packaged(app) => {
            return packaged::launch(app, request, timeout, epoch, &allowed);
        }
    };
    if request.reuse_existing && document.is_none() {
        if let Some(result) = existing(&executable, epoch, timeout, &allowed) {
            return result;
        }
        // If no visible window exists yet, check whether the exact app is uniquely hosted in the tray.
        match shell::find_unique_tray_for_image(&executable, &allowed) {
            Ok(Some(tray)) => {
                return shell::wake_tray_for_launch(&tray, timeout, epoch, &allowed);
            }
            Err(ScanError::Stopped) => return stopped(epoch),
            Ok(None) | Err(ScanError::Windows(_)) => {}
        }
    }
    let before_visible: Option<Vec<WindowKey>> = match catalog::scan_launchable(&allowed) {
        Ok(targets) => Some(
            targets
                .into_iter()
                .filter(|target| resolve::same_image(&target.process.path, &executable))
                .filter(|target| !unsafe { IsIconic(target.handle()) }.as_bool())
                .map(|target| target.key)
                .collect(),
        ),
        Err(ScanError::Stopped) => return stopped(epoch),
        Err(ScanError::Windows(_)) => None,
    };
    if !allowed() {
        return stopped(epoch);
    }
    let standard = standard_launcher();
    if !allowed() {
        return stopped(epoch);
    }
    if !standard {
        return failed(
            epoch,
            ErrorCode::HardForbidden,
            NextHint::HandoffToUser,
            "不能由提权或身份不明的守护进程启动应用",
        );
    }
    let mut command = Command::new(&executable.path);
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("AERODESK_")
        {
            command.env_remove(key);
        }
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(directory) = executable.path.parent() {
        command.current_dir(directory);
    }
    if let Some(path) = &document {
        command.arg(path);
    }
    if !allowed() {
        return stopped(epoch);
    }
    let child = command.spawn();
    let still_allowed = allowed();
    let child = match child {
        Ok(child) if still_allowed => child,
        Ok(_) => {
            return unknown(
                epoch,
                ActionEffect::Partial,
                "进程已启动，但随后桌面控制中断",
            )
        }
        Err(_) if !still_allowed => return stopped(epoch),
        Err(error) if error.raw_os_error() == Some(ERROR_ELEVATION_REQUIRED.0 as i32) => {
            return failed(
                epoch,
                ErrorCode::HardForbidden,
                NextHint::HandoffToUser,
                "Windows 要求以管理员身份启动，未代开",
            )
        }
        Err(error) => {
            return failed(
                epoch,
                ErrorCode::InternalError,
                NextHint::FixRequest,
                format!("Windows 未启动进程：{error}"),
            )
        }
    };
    let process = HANDLE(child.as_raw_handle());
    let verified = verify_access(process).is_ok()
        && image_path(process).is_ok_and(|path| resolve::same_image(&path, &executable));
    let started = birth_time(process);
    if !allowed() {
        return unknown(
            epoch,
            ActionEffect::Partial,
            "进程已启动，但核实进程时桌面控制中断",
        );
    }
    if !verified {
        return unknown(
            epoch,
            ActionEffect::Partial,
            "进程已启动，未能核实其实际映像路径或完整性，不继续操作",
        );
    }
    let Ok(started) = started else {
        return unknown(
            epoch,
            ActionEffect::Partial,
            "进程已启动，但未能核实进程创建时间",
        );
    };
    wait_for_window(
        &child,
        started,
        &executable,
        before_visible.as_deref(),
        timeout,
        epoch,
        document.is_some(),
        &allowed,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(operation_id: &str, timeout_ms: Option<u64>) -> LaunchAppRequest {
        LaunchAppRequest {
            operation_id: operation_id.into(),
            caller_label: None,
            mode: None,
            app: "notepad.exe".into(),
            document: None,
            reuse_existing: true,
            timeout_ms,
            scope: None,
            post_observe: aerodesk_protocol::PostObserveMode::None,
        }
    }

    #[test]
    fn loss_of_a_launch_permit_does_not_assert_a_human_takeover() {
        let result = stopped(9);
        assert_eq!(result.code, Some(ErrorCode::StaleRef));
        assert_eq!(result.next, Some(NextHint::Reobserve));
        assert_eq!(result.effect, ActionEffect::None);
        assert!(result.window.is_none());
    }

    #[test]
    fn requires_nonempty_operation_id_and_bounded_wait() {
        assert!(launch_timeout(&request("", None)).is_err());
        assert!(launch_timeout(&request(" \t", None)).is_err());
        assert!(launch_timeout(&request("start-1", Some(499))).is_err());
        assert!(launch_timeout(&request("start-1", Some(30_001))).is_err());
        assert_eq!(
            launch_timeout(&request("start-1", None)).unwrap(),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn a_new_window_still_in_the_background_is_not_a_successful_launch() {
        let window = WindowSummary {
            window_id: "w1".into(),
            hwnd: 1,
            pid: 3,
            app: "test.exe".into(),
            title: "测试".into(),
            focused: false,
            non_activating: false,
            bounds: [0, 0, 256, 256],
        };
        let result = success(7, window.clone(), false, false);
        assert!(!result.ok);
        assert_eq!(result.phase, ActionPhase::Unknown);
        assert_eq!(result.effect, ActionEffect::Partial);
        for reused in [false, true] {
            let receipt = submitted_window(7, window.clone(), reused, "Windows 未允许切到前台");
            assert!(!receipt.ok);
            assert_eq!(receipt.phase, ActionPhase::Submitted);
            assert_eq!(receipt.effect, ActionEffect::Unverified);
            assert_eq!(receipt.window.as_ref(), Some(&window));
            assert_eq!(receipt.reused, reused);
            assert_eq!(receipt.code, None);
            assert_eq!(receipt.next, Some(NextHint::InspectTarget));
            assert!(receipt.post_observe.is_none());
            let message = receipt.message.unwrap();
            assert!(message.contains("Windows 未允许切到前台"));
            assert!(message.contains("desktop_windows") && message.contains("不要重复启动"));
        }

        let tool_window = WindowSummary {
            non_activating: true,
            ..window
        };
        let tool_result = success_non_activating(7, tool_window, true, false);
        assert!(tool_result.ok);
        assert_eq!(tool_result.phase, ActionPhase::Succeeded);
        assert_eq!(tool_result.effect, ActionEffect::Confirmed);
        assert!(tool_result.reused);
        assert_eq!(tool_result.window.as_ref().map(|w| w.focused), Some(false));
        assert_eq!(
            tool_result.window.as_ref().map(|w| w.non_activating),
            Some(true)
        );
    }

    #[test]
    fn launched_without_a_verified_window_keeps_partial_effect() {
        let receipt = unknown(7, ActionEffect::Partial, "进程已启动，但窗口未就绪");
        assert!(!receipt.ok);
        assert_eq!(receipt.phase, ActionPhase::Unknown);
        assert_eq!(receipt.effect, ActionEffect::Partial);
        assert_eq!(receipt.code, Some(ErrorCode::OutcomeUnknown));
        assert_eq!(receipt.control_epoch, Some(7));
        assert!(receipt.window.is_none());
    }
}
