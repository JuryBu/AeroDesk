use super::super::{activate_until, submitted_window, verified_background_window, FocusError};
use super::{
    catalog, matches_app, matches_window, sleep, success, unknown, ActionEffect, Duration, Instant,
    LaunchAppResult, PackagedApp, Process, Target, POLL_INTERVAL,
};
use crate::input::last_input_stamp;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

pub(super) struct Origin {
    foreground: HWND,
    input: Option<u32>,
}

impl Origin {
    pub(super) fn capture() -> Self {
        Self {
            foreground: unsafe { GetForegroundWindow() },
            input: last_input_stamp().ok(),
        }
    }

    fn unchanged(&self) -> bool {
        !self.foreground.is_invalid()
            && unsafe { GetForegroundWindow() } == self.foreground
            && self.input.is_some()
            && self.input == last_input_stamp().ok()
    }
}

#[derive(Default)]
struct Evidence {
    identity: bool,
    other_instance: bool,
    ambiguous: bool,
    seen_background: bool,
    switch_requested: bool,
    unstable: bool,
    blocked: bool,
}

impl Evidence {
    fn why(&self, allowed: bool, alive: bool) -> &'static str {
        match () {
            _ if !allowed => "控制已交还或连接中断",
            _ if !alive => "系统返回的应用进程在核实前已退出",
            _ if !self.identity => "进程仍在，但无法核对可执行文件和完整应用标识",
            _ if self.ambiguous => "同一应用出现多个候选窗口，未代选",
            _ if self.unstable => "已短暂看到对应前台窗口，未连续核实到稳定状态",
            _ if self.switch_requested => "已找到窗口并请求切到前台，但未核实切换结果",
            _ if self.seen_background && self.blocked => {
                "已找到后台窗口，期间发生输入或前台变化，未再切窗"
            }
            _ if self.seen_background => "已找到后台窗口，但窗口不稳定或未响应",
            _ if self.other_instance => "看到同一应用的另一进程窗口，无法证明是本次激活的实例",
            _ => "进程及应用标识已核实，等待超时仍未找到可用的顶层窗口或对应宿主子窗",
        }
    }

    fn may_switch(&self, stable: bool) -> bool {
        stable
            && self.identity
            && self.seen_background
            && !self.other_instance
            && !self.ambiguous
            && !self.unstable
            && !self.blocked
            && !self.switch_requested
    }
}

pub(super) fn confirm(
    app: &PackagedApp,
    instance: &Process,
    existing: &[Target],
    origin: Origin,
    epoch: u64,
    timeout: Duration,
    allowed: &impl Fn() -> bool,
) -> LaunchAppResult {
    let start = Instant::now();
    let deadline = start + timeout;
    let within_budget = || allowed() && Instant::now() < deadline && instance.alive();
    let mut next_scan = start + Duration::from_millis(150);
    let mut evidence = Evidence::default();
    let mut foreground_id = None;
    let mut background_id = None;
    while within_budget() {
        if !evidence.identity {
            evidence.identity =
                matches_app(app, &instance.app, instance.application_id().as_deref());
        }
        let foreground = Target::foreground().ok().filter(|window| {
            window.window.focused
                && matches_window(window, app, Some(instance))
                && window.current(false)
        });
        if let Some(window) = foreground {
            evidence.unstable = true;
            if window.responsive()
                && foreground_id.as_ref() == Some(&window.window.window_id)
                && allowed()
                && window.current(false)
                && Instant::now() < deadline
            {
                let reused = existing
                    .iter()
                    .any(|old| old.window.window_id == window.window.window_id);
                return success(epoch, window.window, reused, false);
            }
            foreground_id = window.responsive().then_some(window.window.window_id);
        } else {
            foreground_id = None;
            evidence.blocked |= !origin.unchanged();
            if Instant::now() >= next_scan && !evidence.switch_requested {
                next_scan = Instant::now() + Duration::from_millis(200);
                let mut candidates = Vec::new();
                if let Ok(windows) = catalog::scan_launchable(&within_budget) {
                    for window in windows {
                        if !allowed() || Instant::now() >= deadline {
                            break;
                        }
                        if matches_window(&window, app, Some(instance)) {
                            candidates.push(window);
                        } else if matches_window(&window, app, None) {
                            evidence.other_instance = true;
                        }
                    }
                }
                evidence.ambiguous |= candidates.len() > 1;
                if let [window] = candidates.as_slice() {
                    evidence.seen_background = true;
                    let stable = background_id.as_ref() == Some(&window.window.window_id)
                        && !window.window.focused
                        && window.responsive();
                    if evidence.may_switch(stable)
                        && allowed()
                        && origin.unchanged()
                        && matches_window(window, app, Some(instance))
                        && Instant::now() < deadline
                    {
                        evidence.switch_requested = true;
                        if let Err(error) = activate_until(window, &within_budget, Some(deadline)) {
                            if let FocusError::ForegroundUnverified { reason, .. } = &error {
                                if origin.unchanged() {
                                    if let Some(fresh) = verified_background_window(
                                        window,
                                        &within_budget,
                                        |fresh| matches_window(fresh, app, None),
                                    ) {
                                        if within_budget() && origin.unchanged() {
                                            let reused = existing
                                                .iter()
                                                .any(|old| old.window.window_id == fresh.window_id);
                                            return submitted_window(epoch, fresh, reused, reason);
                                        }
                                    }
                                }
                            }
                            return unknown(
                                epoch,
                                ActionEffect::Unverified,
                                format!(
                                    "商店激活已提交，{}；未能复核唯一可用窗口，请查原操作，勿重复启动",
                                    error.reason()
                                ),
                            );
                        }
                    }
                    background_id = Some(window.window.window_id.clone());
                } else {
                    background_id = None;
                }
            }
        }
        sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
    }
    let reason = evidence.why(allowed(), instance.alive());
    unknown(
        epoch,
        ActionEffect::Unverified,
        format!(
            "商店激活已提交，{reason}（等窗 {} ms），请查原操作与窗口，勿重复启动",
            start.elapsed().as_millis()
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_requires_unique_stable_background_without_user_or_focus_changes() {
        let eligible = || Evidence {
            identity: true,
            seen_background: true,
            ..Default::default()
        };
        assert!(eligible().may_switch(true));
        assert!(!eligible().may_switch(false));
        for rejected in [
            Evidence {
                blocked: true,
                ..eligible()
            },
            Evidence {
                identity: false,
                ..eligible()
            },
            Evidence {
                ambiguous: true,
                ..eligible()
            },
            Evidence {
                other_instance: true,
                ..eligible()
            },
            Evidence {
                switch_requested: true,
                ..eligible()
            },
            Evidence {
                unstable: true,
                ..eligible()
            },
        ] {
            assert!(!rejected.may_switch(true));
        }
    }

    #[test]
    fn takeover_exit_wrong_identity_and_timeout_are_separate() {
        let evidence = Evidence::default();
        assert!(evidence.why(false, true).contains("交还"));
        assert!(evidence.why(true, false).contains("退出"));
        assert!(evidence.why(true, true).contains("完整应用标识"));
        assert!(Evidence {
            identity: true,
            ..evidence
        }
        .why(true, true)
        .contains("等待超时"));
    }
}
