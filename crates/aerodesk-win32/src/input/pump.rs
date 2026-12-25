use super::*;
use windows::Win32::Foundation::{GetLastError, WAIT_FAILED};

const WRITE_FRESH_MS: u64 = 400;
const HOOK_TIMEOUT_MS: u64 = 800;
const RAW_TIMEOUT_MS: u64 = 2_000;
const DISPATCH_BATCH: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Channel {
    Hooks,
    Raw,
}

impl Channel {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Hooks => "键鼠钩子",
            Self::Raw => "热键与原始输入",
        }
    }

    fn timeout_ms(self) -> u64 {
        match self {
            Self::Hooks => HOOK_TIMEOUT_MS,
            Self::Raw => RAW_TIMEOUT_MS,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    DesktopQuery(u32),
    DesktopSwitched,
    RegistrationLost,
    Stalled(Channel, u64),
    Wait(u32, u32),
    QuitMessage,
    WindowClosed,
}

impl Fault {
    pub(super) fn description(self) -> String {
        match self {
            Self::DesktopQuery(code) => format!("查询输入桌面失败（{code:#x}）"),
            Self::DesktopSwitched => "输入桌面已切换".into(),
            Self::RegistrationLost => "输入注册已失效".into(),
            Self::Stalled(channel, delay) => format!("{}连续 {delay} ms 未响应", channel.label()),
            Self::Wait(result, code) => format!("等待消息异常（返回 {result:#x}，错误 {code}）"),
            Self::QuitMessage => "收到消息循环退出请求".into(),
            Self::WindowClosed => "监视窗口已关闭".into(),
        }
    }
}

impl Monitor {
    fn pulse_age(&self, channel: Channel, now: u64) -> u64 {
        now.saturating_sub(self.pulses[channel as usize].load(Ordering::Acquire))
    }

    fn channels(&self) -> impl Iterator<Item = Channel> {
        let hooks = self.hooks_live.load(Ordering::Acquire);
        [Channel::Raw, Channel::Hooks].into_iter().take(if hooks { 2 } else { 1 })
    }

    fn stalled(&self, now: u64) -> Option<(Channel, u64)> {
        self.channels().find_map(|channel| {
            let age = self.pulse_age(channel, now);
            (age > channel.timeout_ms()).then_some((channel, age))
        })
    }

    fn fresh(&self, now: u64) -> bool {
        self.channels().all(|channel| self.pulse_age(channel, now) <= WRITE_FRESH_MS)
    }

    pub(super) fn can_write(&self) -> bool {
        self.ready.load(Ordering::Acquire)
            && self.hooks_live.load(Ordering::Acquire)
            && self.fresh(self.elapsed_ms())
            && !self.stopped()
    }

    pub(super) fn check_pulses(&self, now: u64) -> Result<(), String> {
        if let Some((channel, age)) = self.stalled(now) {
            let fault = Fault::Stalled(channel, age);
            self.stop_with(StopCause::PumpFault(channel, fault));
            return Err(format!("monitor_fault:{}", fault.description()));
        }
        if !self.fresh(now) {
            return Err("busy:键鼠监视正在恢复，未继续输入，请重新观察".into());
        }
        Ok(())
    }

    fn pulse_after_dispatch(&self, channel: Channel, now: u64) -> Result<(), Fault> {
        let previous = self.pulse_age(channel, now);
        if previous > channel.timeout_ms() {
            return Err(Fault::Stalled(channel, previous));
        }
        self.pulses[channel as usize].store(now, Ordering::Release);
        if let Some((other, age)) = self.stalled(now) {
            return Err(Fault::Stalled(other, age));
        }
        Ok(())
    }
}

pub(super) fn run_message_pump(
    monitor: &Monitor,
    channel: Channel,
    desktop: HDESK,
    registered: impl Fn() -> bool,
) -> Result<(), Fault> {
    let handles = [raw(&monitor.quit)];
    while !monitor.stopped() {
        let wait = unsafe {
            MsgWaitForMultipleObjectsEx(Some(&handles), WAIT_MS, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if wait == WAIT_OBJECT_0 && monitor.stopped() {
            break;
        }
        if wait.0 != WAIT_OBJECT_0.0 + 1 && wait != WAIT_TIMEOUT {
            let error = if wait == WAIT_FAILED { unsafe { GetLastError() }.0 } else { 0 };
            return Err(Fault::Wait(wait.0, error));
        }
        let mut message = MSG::default();
        let mut drained = false;
        for _ in 0..DISPATCH_BATCH {
            if monitor.stopped() {
                return Ok(());
            }
            if !unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                drained = true;
                break;
            }
            if message.message == WM_QUIT {
                return Err(Fault::QuitMessage);
            }
            unsafe { DispatchMessageW(&message) };
        }
        if monitor.stopped() {
            break;
        }
        check_input_desktop(desktop)?;
        if !registered() {
            return Err(Fault::RegistrationLost);
        }
        let now = monitor.elapsed_ms();
        if drained {
            monitor.pulse_after_dispatch(channel, now)?;
        } else if let Some((stalled, age)) = monitor.stalled(now) {
            return Err(Fault::Stalled(stalled, age));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::tests::test_monitor;

    #[test]
    fn prompt_ignores_unarmed_hooks_but_never_grants_write_access() {
        let (monitor, receiver) = test_monitor();
        monitor.pulse_after_dispatch(Channel::Raw, 1_500).unwrap();
        assert!(monitor.fresh(1_500));
        assert!(!monitor.can_write());
        monitor.interrupt(StopCause::Emergency);
        monitor.stop_with(StopCause::PumpFault(Channel::Raw, Fault::QuitMessage));
        assert_eq!(receiver.try_recv().unwrap(), StopCause::Emergency);
        assert!(receiver.try_recv().is_err());
        assert!(monitor.stopped());
    }

    #[test]
    fn overdue_pulse_blocks_new_writes_without_poisoning_a_recovered_monitor() {
        let (monitor, receiver) = test_monitor();
        monitor.hooks_live.store(true, Ordering::Release);
        assert!(monitor.fresh(400));
        assert!(monitor.check_pulses(401).unwrap_err().starts_with("busy:"));
        monitor.pulse_after_dispatch(Channel::Hooks, 401).unwrap();
        assert!(!monitor.fresh(401));
        monitor.pulse_after_dispatch(Channel::Raw, 402).unwrap();
        assert!(monitor.fresh(402));
        assert!(!monitor.stopped());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn waking_threads_cannot_overwrite_a_prolonged_silence() {
        let (monitor, receiver) = test_monitor();
        let delayed = RAW_TIMEOUT_MS + 1;
        let fault = Fault::Stalled(Channel::Raw, delayed);
        assert_eq!(monitor.pulse_after_dispatch(Channel::Raw, delayed), Err(fault));
        assert!(!monitor.fresh(delayed));
        assert!(monitor.check_pulses(delayed).unwrap_err().starts_with("monitor_fault:"));
        monitor.stop();
        assert!(monitor.stopped());
        assert_eq!(receiver.try_recv().unwrap(), StopCause::PumpFault(Channel::Raw, fault));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn healthy_raw_pump_detects_missing_hook_and_diagnostics_are_not_takeovers() {
        let (monitor, _) = test_monitor();
        monitor.hooks_live.store(true, Ordering::Release);
        let delayed = HOOK_TIMEOUT_MS + 1;
        let stalled = Fault::Stalled(Channel::Hooks, delayed);
        assert_eq!(monitor.pulse_after_dispatch(Channel::Raw, delayed), Err(stalled));
        let mut reasons = std::collections::HashSet::new();
        for failure in [
            Fault::DesktopSwitched, Fault::DesktopQuery(5), Fault::RegistrationLost,
            stalled, Fault::Wait(u32::MAX, 6), Fault::QuitMessage, Fault::WindowClosed,
        ] {
            let cause = StopCause::PumpFault(Channel::Raw, failure);
            assert!(!cause.is_takeover());
            assert!(reasons.insert(cause.description()));
        }
    }
}
