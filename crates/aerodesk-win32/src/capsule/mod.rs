mod native;
mod paint;
mod surface;
#[cfg(test)]
mod tests;

use crate::input::Takeover;
use aerodesk_protocol::{DisconnectSignal, SessionMode, VisualBannerUpdate};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const REQUEST_BUDGET: Duration = Duration::from_secs(23);
const COUNTDOWN_SECONDS: u32 = 15;
const READY_BUDGET: Duration = Duration::from_secs(2);
const SETTLE: Duration = Duration::from_millis(250);
const RETURN_FOR: Duration = Duration::from_secs(3);
const FOLD_AFTER: Duration = Duration::from_secs(6);
pub(crate) const DECLINED: &str = "user_declined:本人选择暂不开始，未接管电脑。仅拒绝这次桌面请求，请继续不占用桌面的工作，不要立即重试。";

#[derive(Clone, Copy)]
pub struct VisualOptions {
    pub require_approval: bool,
    pub border_enabled: bool,
    pub expanded: bool,
    pub auto_fold: bool,
}

impl Default for VisualOptions {
    fn default() -> Self {
        Self {
            require_approval: true,
            border_enabled: true,
            expanded: true,
            auto_fold: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Request,
    Settling,
    Active,
    Released,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Button {
    Start,
    Decline,
    Toggle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct View {
    takeover: Takeover,
    countdown: Option<u32>,
    phase: Phase,
    session_mode: SessionMode,
    expanded: bool,
    caller: String,
    summary: String,
    step: String,
}

impl View {
    fn timeout_reason(&self) -> &'static str {
        match self.phase {
            Phase::Request if self.countdown.is_none() =>
                "approval_unavailable:等待确认超时，接管后需本人明确点击「开始」，无自动倒计时，未开始操作",
            Phase::Settling => "approval_unavailable:等待输入释放超时，未开始操作",
            Phase::Active => "approval_unavailable:等待运行提示就绪超时，未开始操作",
            _ => "approval_unavailable:等待开跑提示或倒计时完成超时，未开始操作",
        }
    }

    fn visible_mode(&self) -> Option<SessionMode> {
        match self.phase {
            Phase::Request | Phase::Settling | Phase::Active => Some(self.session_mode),
            Phase::Released | Phase::Stopped => None,
        }
    }

    fn same_request_layout(&self, next: &Self) -> bool {
        self.phase == Phase::Request
            && next.phase == Phase::Request
            && self.countdown.is_some() == next.countdown.is_some()
            && self.takeover == next.takeover
            && self.session_mode == next.session_mode
            && self.caller == next.caller
            && self.summary == next.summary
    }
}

fn label(value: &str, fallback: &str, limit: usize) -> String {
    let text: String = value.chars()
        .filter(|ch| !ch.is_control() && !matches!(*ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}'))
        .take(limit)
        .collect();
    if text.trim().is_empty() {
        fallback.into()
    } else {
        text.trim().into()
    }
}

#[derive(Clone)]
struct Ticket {
    epoch: u64,
    view: View,
    ask: bool,
    auto_fold: bool,
    disconnect: DisconnectSignal,
}

impl Ticket {
    fn from_update(update: VisualBannerUpdate, options: VisualOptions) -> Self {
        Self {
            epoch: update.epoch,
            ask: update.require_approval.unwrap_or(!update.preauthorized && options.require_approval),
            auto_fold: options.auto_fold && update.expanded_panel.is_none(),
            view: View {
                takeover: Takeover::default(),
                countdown: (update.require_approval != Some(true)).then_some(COUNTDOWN_SECONDS),
                phase: Phase::Request,
                session_mode: update.session_mode,
                caller: label(&update.caller_label, "AeroDesk", 48),
                summary: label(&update.task_summary, "请求使用电脑", 80),
                step: label(update.step_note.as_deref().unwrap_or(""), "", 64),
                expanded: update.expanded_panel.unwrap_or(options.expanded),
            },
            disconnect: update.disconnect,
        }
    }
}

type Lost = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Current {
    ticket: Option<Ticket>,
    releasing: bool,
    live: Option<Lost>,
}

impl Current {
    fn current(&self, epoch: u64) -> bool {
        self.ticket
            .as_ref()
            .is_some_and(|ticket| ticket.epoch == epoch)
    }

    fn finish_before(&mut self, epoch: u64, interrupted: bool) -> Option<View> {
        if !self
            .ticket
            .as_ref()
            .is_some_and(|ticket| ticket.epoch < epoch)
        {
            return None;
        }
        let mut old = std::mem::take(self);
        let mut view = old.ticket.take()?.view;
        view.phase = if old.releasing && !interrupted && old.live.is_some() {
            Phase::Released
        } else {
            Phase::Stopped
        };
        view.step.clear();
        view.summary.clear();
        Some(view)
    }
}

#[derive(Default)]
pub(crate) struct OverlayHost {
    takeover: Takeover,
    options: VisualOptions,
    current: Mutex<Current>,
    remote: AtomicBool,
    valid_from: AtomicU64,
    takeover_epoch: Arc<AtomicU64>,
    opening: AtomicBool,
    surface: surface::Surface,
}

pub(crate) struct Opening<'host>(&'host OverlayHost);

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        self.0.opening.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Approval {
    ClickReleased,
    Quiet(u32),
    Countdown(Option<u32>),
}

impl Approval {
    pub(crate) fn stamp(self) -> Option<u32> {
        match self {
            Self::ClickReleased => None,
            Self::Quiet(stamp) => Some(stamp),
            Self::Countdown(stamp) => stamp,
        }
    }

    pub(crate) fn explicit(self) -> bool {
        !matches!(self, Self::Countdown(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ready {
    expanded: bool,
    toggled: bool,
    approval: Option<Approval>,
}

type Response = Result<Ready, String>;

fn wait_for(
    reply: mpsc::Receiver<Response>,
    deadline: Instant,
    timeout_reason: &str,
    allowed: impl Fn() -> bool,
) -> Response {
    loop {
        if !allowed() {
            return Err("session_ended:开跑请求已失效，本次不操作".into());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        match reply.recv_timeout(remaining.min(Duration::from_millis(20))) {
            Ok(_) if !allowed() => return Err("session_ended:开跑请求已撤销，未开始操作".into()),
            Ok(Err(reason)) => return Err(reason),
            Ok(Ok(ready)) if Instant::now() < deadline => return Ok(ready),
            Ok(Ok(_)) => return Err(timeout_reason.into()),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("approval_unavailable:屏幕提示已关闭，未开始操作".into())
            }
            Err(mpsc::RecvTimeoutError::Timeout) if remaining.is_zero() => {
                return Err(timeout_reason.into());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

impl OverlayHost {
    pub(crate) fn with_takeover(mut self, takeover: Takeover) -> Self {
        self.takeover = takeover;
        self
    }

    pub(crate) fn border_enabled(&self) -> bool {
        self.options.border_enabled
    }

    pub(crate) fn new(options: VisualOptions) -> Self {
        Self {
            options,
            ..Self::default()
        }
    }

    pub(crate) fn reserve(&self) -> Result<Opening<'_>, String> {
        self.opening
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Opening(self))
            .map_err(|_| "busy:正在等待本次开跑，未创建重复请求".into())
    }

    pub(crate) fn allowed(&self, epoch: u64) -> bool {
        !self.remote.load(Ordering::Acquire) && epoch >= self.valid_from.load(Ordering::Acquire)
    }

    pub(crate) fn set_hold(&self, hold: bool) {
        self.remote.store(hold, Ordering::Release);
    }

    pub(crate) fn clear_light_if_idle(&self, reset: impl FnOnce()) {
        if let Ok(current) = self.current.try_lock() {
            if current.ticket.is_none() || !self.border_enabled() {
                reset();
            }
        }
    }

    pub(crate) fn try_rebind(&self, old: u64, new: u64, commit: impl FnOnce() -> bool) -> bool {
        if old == 0 || old.checked_add(1) != Some(new) {
            return false;
        }
        let Ok(_opening) = self.reserve() else {
            return false;
        };
        let Ok(mut current) = self.current.try_lock() else {
            return false;
        };
        if current.live.is_none() || current.releasing || !self.allowed(old)
            || self.takeover_epoch.load(Ordering::Acquire) != 0
        {
            return false;
        }
        let Some(ticket) = current.ticket.as_mut() else {
            return false;
        };
        if ticket.epoch != old || ticket.view.phase != Phase::Active
            || ticket.disconnect.is_latched() || !commit()
        {
            return false;
        }
        ticket.epoch = new;
        self.valid_from.fetch_max(new, Ordering::AcqRel);
        true
    }

    pub(crate) fn takeover_signal(
        &self,
        active_epoch: Arc<AtomicU64>,
        notify: impl Fn(u64) + Send + Sync + 'static,
    ) -> Arc<dyn Fn(u64) + Send + Sync> {
        let takeover = self.takeover_epoch.clone();
        Arc::new(move |epoch| {
            if epoch != 0 && active_epoch.load(Ordering::Acquire) == epoch {
                takeover.fetch_max(epoch, Ordering::AcqRel);
            }
            notify(epoch);
        })
    }

    pub(crate) fn confirm_started(&self, epoch: u64, confirmed: bool) {
        if confirmed {
            let _ =
                self.takeover_epoch
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |prior| {
                        (prior != 0 && prior < epoch).then_some(0)
                    });
        }
    }

    pub(crate) fn connected(&self, epoch: u64) -> bool {
        self.ticket(epoch)
            .is_ok_and(|ticket| !ticket.disconnect.is_triggered())
    }

    pub(crate) fn update(&self, update: VisualBannerUpdate) {
        let mut next = Ticket::from_update(update, self.options);
        next.view.takeover = self.takeover;
        let Ok(mut current) = self.current.lock() else {
            return;
        };
        if !self.allowed(next.epoch)
            || current
                .ticket
                .as_ref()
                .is_some_and(|old| old.epoch > next.epoch)
        {
            return;
        }
        if !current.current(next.epoch) {
            *current = Current {
                ticket: Some(next),
                ..Current::default()
            };
            return;
        }
        if current.live.is_none() && self.opening.load(Ordering::Acquire) {
            return;
        }
        if let Some(old) = current.ticket.as_ref() {
            next.view.session_mode = old.view.session_mode;
            next.view.expanded = old.view.expanded;
            next.auto_fold = old.auto_fold;
            if current.live.is_some() || next.view.countdown.is_some() {
                next.view.countdown = old.view.countdown;
                next.ask = old.ask;
            }
            next.view.phase = old.view.phase;
            if current.live.is_some() && old.view != next.view {
                self.surface.refresh(next.view.clone(), next.auto_fold);
            }
        }
        current.ticket = Some(next);
    }

    pub(crate) fn mark_release(&self, epoch: u64) {
        if let Ok(mut current) = self.current.lock() {
            if current.current(epoch) && current.live.is_some() && self.allowed(epoch) {
                current.releasing = true;
            }
        }
    }

    pub(crate) fn finish_before(&self, epoch: u64, interrupted: bool) {
        self.valid_from.fetch_max(epoch, Ordering::AcqRel);
        if let Ok(mut current) = self.current.lock() {
            let visible = current.live.is_some();
            if let Some(view) =
                current.finish_before(epoch, interrupted || self.remote.load(Ordering::Acquire))
            {
                self.surface.finish(visible.then_some(view));
            }
        }
    }

    fn ticket(&self, epoch: u64) -> Result<Ticket, String> {
        let mut ticket = self
            .current
            .lock()
            .map_err(|_| "屏幕提示状态异常")?
            .ticket
            .as_ref()
            .filter(|ticket| ticket.epoch == epoch && self.allowed(epoch))
            .cloned()
            .ok_or("没有有效的本次开跑请求")?;
        let takeover = self.takeover_epoch.load(Ordering::Acquire);
        if takeover != 0 && epoch <= takeover {
            return Err("session_ended:本次控制已经交还，不能继续旧操作".into());
        }
        if takeover != 0 {
            ticket.ask = true;
            ticket.view.countdown = None;
        }
        Ok(ticket)
    }

    pub(crate) fn approve(
        &self,
        epoch: u64,
        valid: impl Fn() -> bool,
    ) -> Result<Option<Approval>, String> {
        let ticket = self.ticket(epoch)?;
        let allowed = || self.allowed(epoch) && valid() && !ticket.disconnect.is_triggered();
        if !allowed() {
            return Err("session_ended:请求已中止，未接管电脑".into());
        }
        if !ticket.ask {
            return Ok(None);
        }
        let started = Instant::now();
        let deadline = started + REQUEST_BUDGET;
        self.surface.ensure()?;
        let reply = {
            let current = self.current.lock().map_err(|_| "提示状态异常")?;
            if !current.current(epoch) || !self.allowed(epoch) {
                return Err("session_ended:请求已撤销".into());
            }
            self.surface
                .show(ticket.view.clone(), false, None, deadline)?
        };
        let result = wait_for(reply, deadline, ticket.view.timeout_reason(), allowed).map_err(|reason| {
            if !self.allowed(epoch) || !valid() {
                "session_ended:等待开跑期间控制已撤回，未接管电脑".to_owned()
            } else if ticket.disconnect.is_triggered() {
                "session_ended:开跑请求已断线，未接管电脑".to_owned()
            } else {
                reason
            }
        })?;
        let mut current = self.current.lock().map_err(|_| "提示状态异常")?;
        if let Some(saved) = current
            .ticket
            .as_mut()
            .filter(|saved| saved.epoch == epoch && self.allowed(epoch))
        {
            saved.view.expanded = result.expanded;
            saved.auto_fold &= !result.toggled;
            if ticket.view.countdown.is_none() && !result.approval.is_some_and(Approval::explicit) {
                return Err("approval_unavailable:接管后需要本人明确同意".into());
            }
            let source = match result.approval {
                Some(Approval::Countdown(_)) => "countdown",
                Some(_) => "click",
                None => return Err("approval_unavailable:未收到同意结果，未开始操作".into()),
            };
            eprintln!(
                "[aerodesk-approval] epoch={epoch} source={source} elapsed_ms={}",
                started.elapsed().as_millis()
            );
            Ok(result.approval)
        } else {
            Err("session_ended:本次确认已经失效".into())
        }
    }

    pub(crate) fn present(
        &self,
        epoch: u64,
        on_lost: Lost,
        valid: impl Fn() -> bool,
    ) -> Result<(), String> {
        let mut ticket = self.ticket(epoch)?;
        ticket.view.phase = Phase::Active;
        let allowed = || self.allowed(epoch) && valid() && !ticket.disconnect.is_triggered();
        if !allowed() {
            return Err("session_ended:控制已交还".into());
        }
        self.surface.ensure()?;
        let deadline = Instant::now() + READY_BUDGET;
        let reply = {
            let mut current = self.current.lock().map_err(|_| "提示状态异常")?;
            if !current.current(epoch) || !self.allowed(epoch) {
                return Err("session_ended:本次控制已失效".into());
            }
            let reply = self.surface.show(
                ticket.view.clone(),
                ticket.auto_fold,
                Some(on_lost.clone()),
                deadline,
            )?;
            if let Some(saved) = current.ticket.as_mut() {
                saved.view.phase = Phase::Active;
            }
            current.live = Some(on_lost);
            reply
        };
        wait_for(reply, deadline, ticket.view.timeout_reason(), allowed).map(|_| ())
    }
}
