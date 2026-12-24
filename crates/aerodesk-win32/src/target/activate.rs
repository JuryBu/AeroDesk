use super::{catalog, Target, STALE};
use aerodesk_protocol::{Evidence, StepExecutionOutcome};
use std::thread::sleep;
use std::time::{Duration, Instant};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowLongW, IsIconic, SetForegroundWindow, ShowWindowAsync,
    GWL_EXSTYLE, SW_RESTORE, WS_EX_NOACTIVATE,
};

const SWITCH_TIMEOUT: Duration = Duration::from_millis(600);
const POLL_INTERVAL: Duration = Duration::from_millis(25);

pub(super) enum FocusError {
    Stopped,
    Stale(String),
    Forbidden(String),
    None(&'static str),
    ForegroundUnverified {
        reason: &'static str,
        progress: Progress,
    },
    Unknown {
        reason: &'static str,
        restored: bool,
    },
}

impl FocusError {
    pub(super) fn reason(&self) -> &str {
        match self {
            Self::Stopped => "切换前控制已中断",
            Self::Stale(reason) | Self::Forbidden(reason) => reason,
            Self::None(reason)
            | Self::ForegroundUnverified { reason, .. }
            | Self::Unknown { reason, .. } => reason,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Progress {
    restore_queued: bool,
    pub(super) restored: bool,
    switch_accepted: bool,
}

impl Progress {
    pub(super) fn submitted(self) -> bool {
        self.restore_queued || self.switch_accepted
    }

    fn stopped(self) -> FocusError {
        if self.submitted() {
            self.unknown("桌面控制中断；已请求切换或还原，不能确认最终前台")
        } else {
            FocusError::Stopped
        }
    }

    fn unknown(self, reason: &'static str) -> FocusError {
        FocusError::Unknown {
            reason,
            restored: self.restored,
        }
    }

    fn no_switch(self, reason: &'static str) -> FocusError {
        if self.submitted() {
            self.unknown(reason)
        } else {
            FocusError::None(reason)
        }
    }

    fn foreground_unverified(self, reason: &'static str) -> FocusError {
        FocusError::ForegroundUnverified {
            reason,
            progress: self,
        }
    }
}

struct State {
    iconic: bool,
    foreground: bool,
    responsive: bool,
}

fn sample(
    target: &Target,
    allowed: &impl Fn() -> bool,
    progress: Progress,
) -> Result<State, FocusError> {
    if !allowed() {
        return Err(progress.stopped());
    }
    let handle = target.handle();
    let valid = target.same_instance();
    let responsive = valid && target.responsive();
    let iconic = valid && unsafe { IsIconic(handle) }.as_bool();
    let foreground = valid && unsafe { GetForegroundWindow() } == handle;
    if !allowed() {
        return Err(progress.stopped());
    }
    if !valid {
        return Err(if progress.submitted() {
            progress.unknown("已请求切换或还原，但原窗口已消失或重建")
        } else {
            FocusError::Stale(STALE.into())
        });
    }
    Ok(State {
        iconic,
        foreground,
        responsive,
    })
}

fn permits_activation(style: u32) -> bool {
    style & WS_EX_NOACTIVATE.0 == 0
}

fn ready_to_act(
    target: &Target,
    allowed: &impl Fn() -> bool,
    progress: Progress,
) -> Result<(), FocusError> {
    if !allowed() {
        return Err(progress.stopped());
    }
    let verified = catalog::hosted_process(target.handle(), &target.process).map(|_| ());
    let valid = target.same_instance();
    if !allowed() {
        return Err(progress.stopped());
    }
    if !valid {
        return Err(if progress.submitted() {
            progress.unknown("已请求还原，但窗口已消失或重建")
        } else {
            FocusError::Stale(STALE.into())
        });
    }
    let style = unsafe { GetWindowLongW(target.handle(), GWL_EXSTYLE) } as u32;
    if !permits_activation(style) {
        return Err(progress.no_switch("该窗口不接受前台激活，请按窗口编号观察"));
    }
    verified.map_err(|reason| {
        if progress.submitted() {
            progress.unknown("已请求还原，但窗口当前承载的应用无法核实或受保护")
        } else {
            FocusError::Forbidden(reason)
        }
    })
}

fn pause_poll(
    deadline: Instant,
    allowed: &impl Fn() -> bool,
    progress: Progress,
) -> Result<bool, FocusError> {
    if !allowed() {
        return Err(progress.stopped());
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Ok(false);
    }
    sleep(remaining.min(POLL_INTERVAL));
    if !allowed() {
        return Err(progress.stopped());
    }
    Ok(true)
}

pub(super) fn activate(
    target: &Target,
    allowed: &impl Fn() -> bool,
) -> Result<Progress, FocusError> {
    activate_until(target, allowed, None)
}

fn switch_deadline(now: Instant, outer: Option<Instant>) -> Instant {
    let limit = now + SWITCH_TIMEOUT;
    outer.map_or(limit, |end| end.min(limit))
}

pub(super) fn activate_until(
    target: &Target,
    allowed: &impl Fn() -> bool,
    outer: Option<Instant>,
) -> Result<Progress, FocusError> {
    let mut progress = Progress::default();
    let mut state = sample(target, allowed, progress)?;
    if !state.responsive && !state.iconic {
        return Err(FocusError::None("窗口无响应或被模态窗口占用，未切换"));
    }
    if state.foreground && !state.iconic {
        return Ok(progress);
    }
    if state.iconic {
        ready_to_act(target, allowed, progress)?;
        progress.restore_queued = unsafe { ShowWindowAsync(target.handle(), SW_RESTORE) }.as_bool();
        if !allowed() {
            return Err(progress.stopped());
        }
        if !progress.restore_queued {
            return Err(FocusError::None("Windows 未接受还原最小化窗口"));
        }
        let deadline = switch_deadline(Instant::now(), outer);
        loop {
            state = sample(target, allowed, progress)?;
            if !state.iconic {
                progress.restored = true;
                break;
            }
            if !pause_poll(deadline, allowed, progress)? {
                return Err(progress.unknown("已请求还原，但没有核实到窗口退出最小化"));
            }
        }
    }
    if !state.responsive {
        return Err(progress.no_switch("窗口已还原，但无响应或被模态窗口占用，未切换"));
    }
    ready_to_act(target, allowed, progress)?;
    if state.foreground {
        return Ok(progress);
    }
    progress.switch_accepted = unsafe { SetForegroundWindow(target.handle()) }.as_bool();
    if !allowed() {
        return Err(progress.stopped());
    }
    if !progress.switch_accepted
        && outer.is_none_or(|end| end.saturating_duration_since(Instant::now()) >= SWITCH_TIMEOUT)
    {
        ready_to_act(target, allowed, progress)?;
        match super::shell::invoke_unique_taskbar_for_target(target, allowed) {
            super::shell::TaskbarFallback::Submitted => {
                progress.switch_accepted = true;
            }
            super::shell::TaskbarFallback::StoppedBeforeSubmit => {
                return Err(progress.stopped());
            }
            super::shell::TaskbarFallback::StoppedAfterSubmit => {
                progress.switch_accepted = true;
                return Err(progress.stopped());
            }
            super::shell::TaskbarFallback::SubmittedUnknown => {
                progress.switch_accepted = true;
                return Err(progress.unknown("已通过任务栏请求切到前台，但未能核实最终结果"));
            }
            super::shell::TaskbarFallback::NotSubmitted => {}
        }
    }
    let deadline = switch_deadline(Instant::now(), outer);
    loop {
        let state = sample(target, allowed, progress)?;
        if state.foreground && !state.iconic && state.responsive {
            return Ok(progress);
        }
        if state.iconic || !state.responsive {
            return Err(progress.no_switch("窗口已最小化、无响应或被模态窗口占用，未核实前台"));
        }
        if !progress.switch_accepted {
            return Err(progress.foreground_unverified(if progress.restored {
                "窗口已还原，但 Windows 未允许切到前台"
            } else {
                "Windows 未允许切到前台"
            }));
        }
        if !pause_poll(deadline, allowed, progress)? {
            return Err(
                progress.foreground_unverified("Windows 接受了切换请求，但没有核实到目标成为前台")
            );
        }
    }
}

fn step_error(error: FocusError) -> StepExecutionOutcome {
    match error {
        FocusError::Stopped => StepExecutionOutcome::Busy {
            reason: "切换窗口前控制已中断，未提交切换".into(),
        },
        FocusError::Stale(reason) => StepExecutionOutcome::StaleRef { reason },
        FocusError::Forbidden(reason) => StepExecutionOutcome::HardForbidden { reason },
        FocusError::ForegroundUnverified { reason, progress } if !progress.submitted() => {
            StepExecutionOutcome::Busy {
                reason: reason.into(),
            }
        }
        FocusError::None(reason) => StepExecutionOutcome::Busy {
            reason: reason.into(),
        },
        FocusError::ForegroundUnverified { reason, .. } | FocusError::Unknown { reason, .. } => {
            StepExecutionOutcome::UnknownInFlight {
                reason: reason.into(),
            }
        }
    }
}

pub(crate) fn focus(window_id: &str, allowed: impl Fn() -> bool) -> StepExecutionOutcome {
    if !allowed() {
        return step_error(FocusError::Stopped);
    }
    if super::shell::is_tray_id(window_id) {
        return super::shell::wake_tray_for_focus(window_id, &allowed);
    }
    let target = catalog::lookup(window_id);
    if !allowed() {
        return step_error(FocusError::Stopped);
    }
    let target = match target {
        Ok(target) => target,
        Err(reason) if reason.starts_with("hard_forbidden:") => {
            return step_error(FocusError::Forbidden(reason))
        }
        Err(reason) => return step_error(FocusError::Stale(reason)),
    };
    if target.is_non_activating_tool() {
        return StepExecutionOutcome::InvalidParams {
            reason: "这是不抢焦的置顶悬浮工具窗，无需 focus；请直接调用 desktop_observe(window_id=..., view=\"image\") 后按 image_id 像素坐标点击。".into(),
        };
    }
    match activate(&target, &allowed) {
        Ok(_) => StepExecutionOutcome::Confirmed {
            evidence: Evidence {
                check: Some("foreground_window".into()),
                matched: Some(true),
                verified_prefix_chars: None,
                note: Some(target.window.window_id),
            },
        },
        Err(error) => step_error(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreground_switch_respects_an_earlier_launch_deadline() {
        let now = Instant::now();
        let end = now + Duration::from_millis(1);
        assert_eq!(switch_deadline(now, Some(end)), end);
        assert_eq!(switch_deadline(now, None), now + SWITCH_TIMEOUT);
        assert_eq!(
            switch_deadline(now, Some(now + Duration::from_secs(4))),
            now + SWITCH_TIMEOUT
        );
    }

    #[test]
    fn application_window_style_cannot_override_noactivate() {
        let app = windows::Win32::UI::WindowsAndMessaging::WS_EX_APPWINDOW.0;
        assert!(permits_activation(app));
        assert!(!permits_activation(app | WS_EX_NOACTIVATE.0));
    }

    #[test]
    fn restoring_then_refused_foreground_never_reports_no_effect() {
        let progress = Progress {
            restore_queued: true,
            restored: true,
            switch_accepted: false,
        };
        assert!(matches!(
            progress.no_switch("被拒绝"),
            FocusError::Unknown { restored: true, .. }
        ));
        assert!(matches!(
            progress.stopped(),
            FocusError::Unknown { restored: true, .. }
        ));
    }

    #[test]
    fn refusal_without_an_accepted_action_has_no_effect() {
        assert!(matches!(
            Progress::default().no_switch("被拒绝"),
            FocusError::None(_)
        ));
        assert!(matches!(Progress::default().stopped(), FocusError::Stopped));
        assert!(matches!(
            step_error(Progress::default().foreground_unverified("被拒绝")),
            StepExecutionOutcome::Busy { .. }
        ));
        assert!(matches!(
            step_error(FocusError::Stopped),
            StepExecutionOutcome::Busy { .. }
        ));
    }

    #[test]
    fn unverified_focus_after_a_submission_remains_unknown_for_focus_steps() {
        let progress = Progress {
            switch_accepted: true,
            ..Default::default()
        };
        assert!(matches!(
            step_error(progress.foreground_unverified("切换尚未核实")),
            StepExecutionOutcome::UnknownInFlight { .. }
        ));
    }
}
