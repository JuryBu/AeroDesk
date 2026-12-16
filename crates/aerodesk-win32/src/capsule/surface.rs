use super::{native, Button, Lost, Phase, Ready, Response, View, FOLD_AFTER, RETURN_FOR, SETTLE};
use crate::identity::{owned, raw};
use std::os::windows::io::OwnedHandle;
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::System::Threading::{CreateEventW, SetEvent};

enum Command {
    Show(Panel),
    Refresh(View, bool),
    Finish(Option<View>),
    Exit,
}

#[derive(Default)]
pub(super) struct Surface(OnceLock<Worker>);

struct Worker {
    sender: mpsc::Sender<Command>,
    signal: Arc<OwnedHandle>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn send(&self, command: Command) -> Result<(), String> {
        self.sender
            .send(command)
            .map_err(|_| "屏幕提示线程已退出")?;
        unsafe { SetEvent(raw(&self.signal)) }.map_err(|error| error.to_string())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if self.send(Command::Exit).is_ok() {
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Surface {
    pub(super) fn ensure(&self) -> Result<(), String> {
        if self.0.get().is_some() {
            return Ok(());
        }
        let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .and_then(owned)
            .map_err(|error| error.to_string())?;
        let signal = Arc::new(event);
        let wake = signal.clone();
        let (sender, receiver) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("aerodesk-panel".into())
            .spawn(move || run(receiver, &wake))
            .map_err(|error| error.to_string())?;
        self.0
            .set(Worker {
                sender,
                signal,
                thread: Some(handle),
            })
            .map_err(|_| "屏幕提示已有实例".into())
    }

    pub(super) fn show(
        &self,
        view: View,
        auto_fold: bool,
        lost: Option<Lost>,
        deadline: Instant,
    ) -> Result<mpsc::Receiver<Response>, String> {
        let (sender, receiver) = mpsc::sync_channel(1);
        let panel = Panel {
            view,
            reply: Some(sender),
            lost,
            deadline: Some(deadline),
            auto_fold,
            toggled: false,
            quiet: None,
        };
        self.0
            .get()
            .ok_or("屏幕提示未初始化")?
            .send(Command::Show(panel))?;
        Ok(receiver)
    }

    pub(super) fn refresh(&self, view: View, auto_fold: bool) {
        if let Some(worker) = self.0.get() {
            let _ = worker.send(Command::Refresh(view, auto_fold));
        }
    }

    pub(super) fn finish(&self, view: Option<View>) {
        if let Some(worker) = self.0.get() {
            let _ = worker.send(Command::Finish(view));
        }
    }
}

struct Panel {
    view: View,
    reply: Option<mpsc::SyncSender<Response>>,
    lost: Option<Lost>,
    deadline: Option<Instant>,
    auto_fold: bool,
    toggled: bool,
    quiet: Option<(u32, Instant)>,
}

impl Panel {
    fn finished(view: View, now: Instant) -> Self {
        Self {
            view,
            reply: None,
            lost: None,
            deadline: Some(now + RETURN_FOR),
            auto_fold: false,
            toggled: false,
            quiet: None,
        }
    }

    fn pressed(&mut self, button: Button) -> Result<(), String> {
        if self.view.phase != Phase::Request {
            return Ok(());
        }
        match button {
            Button::Decline => Err("user_control:本人选择暂不开始，未接管电脑".into()),
            Button::Start => {
                self.view.phase = Phase::Settling;
                Ok(())
            }
            Button::Toggle => {
                self.toggled = true;
                self.view.expanded = !self.view.expanded;
                Ok(())
            }
        }
    }

    fn ready(&mut self, stamp: Option<u32>) -> Result<(), String> {
        if let Some(reply) = self.reply.take() {
            reply
                .send(Ok(Ready {
                    expanded: self.view.expanded,
                    toggled: self.toggled,
                    stamp,
                }))
                .map_err(|_| "本次屏幕请求已失效")?;
        }
        Ok(())
    }

    fn after_paint(&mut self, now: Instant) -> Result<(), String> {
        if self.view.phase == Phase::Active && self.reply.is_some() {
            self.ready(None)?;
            self.deadline = (self.auto_fold && self.view.expanded).then_some(now + FOLD_AFTER);
        }
        Ok(())
    }

    fn quiet_enough(&mut self, now: Instant, stamp: u32, held: bool) -> bool {
        if held {
            self.quiet = None;
            return false;
        }
        match self.quiet {
            Some((previous, since)) if previous == stamp => {
                now.saturating_duration_since(since) >= SETTLE
            }
            _ => {
                self.quiet = Some((stamp, now));
                false
            }
        }
    }

    fn timeout(&self, now: Instant) -> Option<Duration> {
        let remaining = self
            .deadline
            .map(|deadline| deadline.saturating_duration_since(now));
        match self.view.phase {
            Phase::Request | Phase::Settling => {
                Some(remaining.unwrap_or_default().min(Duration::from_millis(25)))
            }
            _ => remaining,
        }
    }

    fn advance(&mut self, now: Instant, input: native::Interaction) -> Result<bool, String> {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            match self.view.phase {
                Phase::Released | Phase::Stopped => return Ok(false),
                Phase::Active if self.reply.is_none() => {
                    self.view.expanded = false;
                    self.deadline = None;
                }
                _ => return Err("user_control:未及时确认，这次不会使用电脑".into()),
            }
        }
        if input.closed {
            return Err("user_control:屏幕提示已关闭".into());
        }
        if matches!(self.view.phase, Phase::Request | Phase::Settling) {
            if native::escape_down() {
                return Err("user_control:已取消开跑请求".into());
            }
            if let Some(button) = input.button {
                self.pressed(button)?;
            }
            if self.view.phase == Phase::Settling {
                let stamp = crate::input::last_input_stamp()?;
                if self.quiet_enough(now, stamp, native::input_held()) {
                    self.ready(Some(stamp))?;
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn fail(&mut self, reason: String) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(Err(reason));
        } else if let Some(lost) = self.lost.take() {
            lost();
            eprintln!("控制中的屏幕提示异常：{reason}");
        }
    }
}

fn handle(panel: &mut Option<Panel>, command: Command) -> bool {
    match command {
        Command::Show(next) => *panel = Some(next),
        Command::Refresh(view, auto_fold) => {
            if let Some(live) = panel
                .as_mut()
                .filter(|live| live.view.phase == Phase::Active)
            {
                let folded = auto_fold && live.deadline.is_none() && !live.view.expanded;
                live.view = view;
                if folded {
                    live.view.expanded = false;
                }
            }
        }
        Command::Finish(view) => *panel = view.map(|view| Panel::finished(view, Instant::now())),
        Command::Exit => return false,
    }
    true
}

fn run(receiver: mpsc::Receiver<Command>, wake: &OwnedHandle) {
    let mut panel: Option<Panel> = None;
    let mut window = native::Window::default();
    loop {
        if panel.is_none() {
            window.clear();
            let Ok(command) = receiver.recv() else { break };
            if !handle(&mut panel, command) {
                break;
            }
        }
        while let Ok(command) = receiver.try_recv() {
            if matches!(command, Command::Show(_) | Command::Finish(None)) {
                window.clear();
            }
            if !handle(&mut panel, command) {
                return;
            }
        }
        let Some(live) = panel.as_mut() else { continue };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let input = window.pump()?;
            if !live.advance(Instant::now(), input)? {
                return Ok(false);
            }
            if matches!(live.view.phase, Phase::Released | Phase::Stopped)
                && !crate::input::input_settled()
            {
                window.clear();
                native::wait(raw(wake), Some(Duration::from_millis(10)))?;
                return Ok(true);
            }
            window.display(&live.view, input.relayout)?;
            live.after_paint(Instant::now())?;
            native::wait(raw(wake), live.timeout(Instant::now()))?;
            Ok(true)
        }))
        .unwrap_or_else(|_| Err("状态提示线程异常".to_string()));
        match result {
            Ok(true) => {}
            Ok(false) => panel = None,
            Err(reason) => {
                live.fail(reason);
                panel = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(phase: Phase) -> View {
        View {
            phase,
            expanded: true,
            caller: "测试".into(),
            summary: String::new(),
            step: String::new(),
        }
    }

    #[test]
    fn rejection_is_immediate_and_pressed_start_requires_a_full_quiet_period() {
        let now = Instant::now();
        let mut panel = Panel::finished(view(Phase::Request), now);
        assert!(panel
            .pressed(Button::Decline)
            .unwrap_err()
            .starts_with("user_control:"));
        panel.pressed(Button::Toggle).unwrap();
        assert!(!panel.view.expanded);
        panel.pressed(Button::Start).unwrap();
        assert_eq!(panel.view.phase, Phase::Settling);
        assert!(!panel.quiet_enough(now, 10, true));
        assert!(!panel.quiet_enough(now, 10, false));
        assert!(!panel.quiet_enough(now + SETTLE, 11, false));
        assert!(!panel.quiet_enough(now + SETTLE * 2 - Duration::from_millis(1), 11, false));
        assert!(panel.quiet_enough(now + SETTLE * 2, 11, false));
    }

    #[test]
    fn current_task_folds_without_ending_and_return_notice_expires() {
        let now = Instant::now();
        let mut active = Panel::finished(view(Phase::Active), now);
        active.deadline = Some(now + FOLD_AFTER);
        active.auto_fold = true;
        assert!(active
            .advance(now + FOLD_AFTER, native::Interaction::default())
            .unwrap());
        assert!(!active.view.expanded);
        assert!(active.timeout(now + FOLD_AFTER).is_none());
        let mut state = Some(active);
        handle(&mut state, Command::Refresh(view(Phase::Active), true));
        assert!(!state.as_ref().unwrap().view.expanded);
        handle(&mut state, Command::Finish(Some(view(Phase::Stopped))));
        let ended = state.as_mut().unwrap();
        let until = ended.deadline.unwrap();
        assert!(ended
            .advance(
                until - Duration::from_millis(1),
                native::Interaction::default()
            )
            .unwrap());
        assert!(!ended
            .advance(until, native::Interaction::default())
            .unwrap());
    }
}
