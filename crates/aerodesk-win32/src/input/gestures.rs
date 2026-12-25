use super::{active_monitor, is_input_desktop, thread_desktop};
use aerodesk_protocol::MouseButton;
use std::mem::size_of;
use std::sync::atomic::AtomicBool;
use windows::Win32::UI::Input::KeyboardAndMouse::{SendInput, INPUT, VIRTUAL_KEY};

mod keys;
mod pointer;

#[cfg(test)]
mod tests;

type Point = [i32; 2];

pub(crate) enum Gesture {
    Click {
        at: [i32; 2],
        button: MouseButton,
        count: u8,
    },
    Scroll {
        at: Option<[i32; 2]>,
        delta_x: i32,
        delta_y: i32,
    },
    Drag {
        from: [i32; 2],
        to: [i32; 2],
        button: MouseButton,
        steps: Option<u16>,
    },
    Hotkey {
        keys: Vec<String>,
    },
}

pub(crate) fn gesture(
    cancel: &AtomicBool,
    action: Gesture,
    connected: impl Fn() -> bool,
    original_target: impl Fn() -> bool,
    hit: impl Fn([i32; 2]) -> bool,
    mut before_move: impl FnMut() -> Result<(), String>,
    mut before_press: impl FnMut(bool) -> Result<(), String>,
) -> Result<(), String> {
    let monitor = active_monitor(cancel)?;
    let _writer = monitor
        .writer
        .try_lock()
        .map_err(|_| "当前不能开始另一段输入")?;
    monitor.check()?;
    let desktop = thread_desktop()?;
    let chord = match &action {
        Gesture::Hotkey { keys } => Some(keys::Chord::parse(keys, monitor.emergency)?),
        _ => None,
    };
    let (_dpi, screen) = if chord.is_none() {
        let dpi = pointer::PhysicalDpi::enter()?;
        (Some(dpi), Some(pointer::Screen::read()?))
    } else {
        (None, None)
    };
    let drag = matches!(&action, Gesture::Drag { .. });
    let check = |pressed_once| {
        monitor.check()?;
        if !is_input_desktop(desktop) {
            monitor.stop();
            return Err("输入桌面已切换，本次已停止".into());
        }
        if screen.is_some() && Some(pointer::Screen::read()?) != screen {
            return Err("虚拟桌面范围已变化，停止后续输入".into());
        }
        let own_modifiers = chord.as_ref().filter(|_| pressed_once);
        if keys::foreign_modifier_down(own_modifiers)
            || ((!drag || !pressed_once) && pointer::button_down())
            || (!pressed_once && chord.as_ref().is_some_and(keys::Chord::primary_down))
        {
            monitor.interrupt(super::StopCause::HeldInput);
            return Err("有冲突的实体键钮按住，本次已停止".into());
        }
        if !connected() {
            return Err("控制代次、焦点或连接已失效，停止后续输入".into());
        }
        monitor.check()
    };
    let hit = |at| pointer::on_monitor(at) && hit(at);
    let mut send = |events: &[Event]| {
        let release = matches!(events, [Event::Up(_)]);
        if !is_input_desktop(desktop) {
            return super::check_release(release, 0, || monitor.stop());
        }
        let mut native = [INPUT::default(); 2];
        let native = &mut native[..events.len()];
        for (event, input) in events.iter().zip(native.iter_mut()) {
            *input = event.native(monitor.marker);
        }
        if !release && (!monitor.can_write() || !connected()) {
            return 0;
        }
        let accepted = unsafe { SendInput(native, size_of::<INPUT>() as i32) as usize };
        super::check_release(release, accepted, || monitor.stop())
    };
    let mut sequence = Sequence::new(&check, &hit, &pointer::cursor, &mut send);
    sequence.target = Some(&original_target);
    sequence.before_move = Some(&mut before_move);
    sequence.before_press = Some(&mut before_press);
    let result = match (chord.as_ref(), screen) {
        (Some(chord), _) => chord.execute(&mut sequence),
        (None, Some(screen)) => pointer::execute(&mut sequence, action, |at| {
            if !pointer::on_monitor(at) {
                return Err("目标或拖动轨迹不在显示器内".into());
            }
            screen.absolute(at)
        }),
        (None, None) => Err("无法取得物理坐标范围".into()),
    };
    sequence.finish(result)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Press {
    Button(MouseButton),
    Key(VIRTUAL_KEY),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Move(Point),
    Vertical(i32),
    Horizontal(i32),
    Down(Press),
    Up(Press),
}

impl Event {
    fn native(self, marker: usize) -> INPUT {
        match self {
            Self::Move(at) => pointer::move_input(at, marker),
            Self::Vertical(delta) => pointer::wheel_input(delta, false, marker),
            Self::Horizontal(delta) => pointer::wheel_input(delta, true, marker),
            Self::Down(Press::Button(button)) => pointer::button_input(button, false, marker),
            Self::Up(Press::Button(button)) => pointer::button_input(button, true, marker),
            Self::Down(Press::Key(key)) => keys::key_input(key, false, marker),
            Self::Up(Press::Key(key)) => keys::key_input(key, true, marker),
        }
    }
}

#[derive(Clone, Copy)]
enum Anchor {
    Keyboard,
    Approach(Point),
    At(Point),
}

struct Sequence<'run> {
    live: &'run dyn Fn(bool) -> Result<(), String>,
    hit: &'run dyn Fn(Point) -> bool,
    cursor: &'run dyn Fn() -> Result<Point, String>,
    send: &'run mut dyn FnMut(&[Event]) -> usize,
    held: Vec<Press>,
    sent: bool,
    sent_action: bool,
    pressed_once: bool,
    target: Option<&'run dyn Fn() -> bool>,
    before_move: Option<&'run mut dyn FnMut() -> Result<(), String>>,
    before_press: Option<&'run mut dyn FnMut(bool) -> Result<(), String>>,
}

impl<'run> Sequence<'run> {
    fn new(
        live: &'run dyn Fn(bool) -> Result<(), String>,
        hit: &'run dyn Fn(Point) -> bool,
        cursor: &'run dyn Fn() -> Result<Point, String>,
        send: &'run mut dyn FnMut(&[Event]) -> usize,
    ) -> Self {
        Self {
            live,
            hit,
            cursor,
            send,
            held: Vec::new(),
            sent: false,
            sent_action: false,
            pressed_once: false,
            target: None,
            before_move: None,
            before_press: None,
        }
    }

    fn check(&self) -> Result<(), String> {
        (self.live)(self.pressed_once)
    }

    fn segment(&mut self, anchor: Anchor, events: &[Event]) -> Result<(), String> {
        let releasing = events.iter().all(|event| matches!(event, Event::Up(_)));
        if !releasing && self.target.is_some_and(|current| !current()) {
            return Err("stale_ref:输入前目标窗口或焦点已变化".into());
        }
        if !self.sent && matches!(events, [Event::Move(_)]) {
            self.check()?;
            if let Some(validate) = self.before_move.as_mut() {
                validate()?;
            }
        }
        if matches!(
            events.first(),
            Some(Event::Down(Press::Button(_)) | Event::Vertical(_) | Event::Horizontal(_))
        ) || matches!(
            events,
            [Event::Down(Press::Key(_)), Event::Up(Press::Key(_))]
        ) {
            self.check()?;
            let repeat_click = self.pressed_once
                && matches!(
                    events,
                    [Event::Down(Press::Button(_)), Event::Up(Press::Button(_))]
                );
            if let Some(validate) = self.before_press.as_mut() {
                validate(!repeat_click)?;
            }
        }
        if let Anchor::Approach(at) | Anchor::At(at) = anchor {
            self.check()?;
            let matched = (self.hit)(at);
            let matched = matched && (!matches!(anchor, Anchor::At(_)) || (self.cursor)()? == at);
            self.check()?;
            if !matched {
                return Err("坐标下的目标已变化或光标不在目标点，停止后续输入".into());
            }
        } else {
            self.check()?;
        }
        if !releasing && self.target.is_some_and(|current| !current()) {
            return Err("stale_ref:核验途中焦点已变化".into());
        }
        let accepted = (self.send)(events);
        if accepted != 0 {
            self.sent = true;
        }
        for event in events.iter().take(accepted) {
            self.sent_action |= !matches!(event, Event::Move(_));
            match *event {
                Event::Down(press) => {
                    self.held.push(press);
                    self.pressed_once = true;
                }
                Event::Up(press) => self.held.retain(|held| *held != press),
                _ => {}
            }
        }
        if accepted == events.len() {
            Ok(())
        } else {
            Err(format!(
                "SendInput 仅接纳 {accepted}/{} 个事件，停止后续输入",
                events.len()
            ))
        }
    }

    fn finish(mut self, result: Result<(), String>) -> Result<(), String> {
        let result = result.and_then(|()| {
            if self.held.is_empty() {
                self.check()
            } else {
                Err("还有本次按下的键钮需要释放".into())
            }
        });
        result.map_err(|reason| {
            let release_failed = !self.release_held();
            let blocked_before_action = !self.sent_action
                && [
                    "stale_ref:",
                    "busy:",
                    "unsupported:",
                    "text_limit:",
                    "hard_forbidden:",
                    "invalid_params:",
                    "precondition_failed:",
                ]
                .iter()
                .any(|prefix| reason.starts_with(prefix));
            let prefix = if self.sent && !blocked_before_action {
                "unknown: "
            } else {
                ""
            };
            let note = if release_failed {
                "，本次剩余键钮抬起未入队"
            } else {
                ""
            };
            format!("{prefix}{reason}{note}")
        })
    }

    fn release_held(&mut self) -> bool {
        let mut released = true;
        while let Some(press) = self.held.pop() {
            released &= (self.send)(&[Event::Up(press)]) == 1;
        }
        released
    }
}

impl Drop for Sequence<'_> {
    fn drop(&mut self) {
        self.release_held();
    }
}
