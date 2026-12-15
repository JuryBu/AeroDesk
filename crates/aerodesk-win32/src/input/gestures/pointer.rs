use super::{keys, Anchor, Event, Gesture, Point, Press, Sequence};
use aerodesk_protocol::MouseButton;
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONULL};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_MOVE_NOCOALESCE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, MOUSE_EVENT_FLAGS, VK_LBUTTON,
    VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetPhysicalCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WHEEL_DELTA,
};

const ABSOLUTE_SPAN: i64 = 65_536;
const WHEEL_CHUNK: i32 = i16::MAX as i32 / WHEEL_DELTA as i32 * WHEEL_DELTA as i32;
const CURSOR_WAIT: Duration = Duration::from_millis(55);

pub(super) struct PhysicalDpi(DPI_AWARENESS_CONTEXT);

impl PhysicalDpi {
    pub(super) fn enter() -> Result<Self, String> {
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.0.is_null() {
            return Err("无法为手势启用物理像素坐标".into());
        }
        Ok(Self(previous))
    }
}

impl Drop for PhysicalDpi {
    fn drop(&mut self) {
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Screen {
    origin: Point,
    extent: Point,
}

impl Screen {
    pub(super) fn read() -> Result<Self, String> {
        let screen = unsafe {
            Self {
                origin: [
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                ],
                extent: [
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN),
                ],
            }
        };
        if screen.extent.into_iter().any(|extent| extent <= 0) {
            return Err("虚拟桌面范围不可用".into());
        }
        Ok(screen)
    }

    pub(super) fn absolute(self, at: Point) -> Result<Point, String> {
        Ok([
            absolute_axis(at[0], self.origin[0], self.extent[0])?,
            absolute_axis(at[1], self.origin[1], self.extent[1])?,
        ])
    }
}

fn absolute_axis(pixel: i32, origin: i32, extent: i32) -> Result<i32, String> {
    let offset = i64::from(pixel) - i64::from(origin);
    let extent = i64::from(extent);
    if !(0..extent).contains(&offset) {
        return Err("坐标超出虚拟桌面物理像素范围".into());
    }
    let absolute = (offset * ABSOLUTE_SPAN + extent - 1) / extent;
    if absolute >= ABSOLUTE_SPAN || absolute * extent / ABSOLUTE_SPAN != offset {
        return Err("该像素无法用 SendInput 绝对坐标精确表示".into());
    }
    Ok(absolute as i32)
}

pub(super) fn on_monitor(at: Point) -> bool {
    let point = POINT { x: at[0], y: at[1] };
    !unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONULL) }
        .0
        .is_null()
}

pub(super) fn cursor() -> Result<Point, String> {
    let mut point = POINT::default();
    unsafe { GetPhysicalCursorPos(&mut point) }
        .map_err(|error| format!("无法读取光标物理坐标：{error}"))?;
    Ok([point.x, point.y])
}

pub(super) fn button_down() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
        .into_iter()
        .any(keys::is_down)
}

pub(super) fn execute(
    sequence: &mut Sequence<'_>,
    action: Gesture,
    absolute: impl Fn(Point) -> Result<Point, String>,
) -> Result<(), String> {
    match action {
        Gesture::Click { at, button, count } => {
            if !(1..=3).contains(&count) {
                return Err("点击次数须在 1 到 3 之间".into());
            }
            move_to(sequence, at, absolute(at)?)?;
            let press = Press::Button(button);
            for _ in 0..count {
                sequence.segment(Anchor::At(at), &[Event::Down(press), Event::Up(press)])?;
            }
            Ok(())
        }
        Gesture::Scroll {
            at,
            delta_x,
            delta_y,
        } => {
            if delta_x == 0 && delta_y == 0 {
                return Err("至少一个滚轮方向的增量须非零".into());
            }
            let at = if let Some(at) = at {
                move_to(sequence, at, absolute(at)?)?;
                at
            } else {
                sequence.check()?;
                (sequence.cursor)()?
            };
            wheel(sequence, at, delta_y, Event::Vertical)?;
            wheel(sequence, at, delta_x, Event::Horizontal)
        }
        Gesture::Drag {
            from,
            to,
            button,
            steps,
        } => drag(sequence, from, to, button, steps, absolute),
        Gesture::Hotkey { .. } => Err("键盘组合不是鼠标手势".into()),
    }
}

fn move_to(sequence: &mut Sequence<'_>, at: Point, absolute: Point) -> Result<(), String> {
    sequence.segment(Anchor::Approach(at), &[Event::Move(absolute)])?;
    let deadline = Instant::now() + CURSOR_WAIT;
    loop {
        sequence.check()?;
        if (sequence.cursor)()? == at {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("光标未到达指定物理坐标，停止后续输入".into());
        }
        thread::sleep(Duration::from_millis(1));
    }
}

fn wheel(
    sequence: &mut Sequence<'_>,
    at: Point,
    mut delta: i32,
    event: impl Fn(i32) -> Event,
) -> Result<(), String> {
    while delta != 0 {
        let amount = delta.clamp(-WHEEL_CHUNK, WHEEL_CHUNK);
        sequence.segment(Anchor::At(at), &[event(amount)])?;
        delta -= amount;
    }
    Ok(())
}

fn drag(
    sequence: &mut Sequence<'_>,
    from: Point,
    to: Point,
    button: MouseButton,
    steps: Option<u16>,
    absolute: impl Fn(Point) -> Result<Point, String>,
) -> Result<(), String> {
    if from == to {
        return Err("拖动起点和终点相同，未发送点击".into());
    }
    let steps = match steps {
        Some(steps @ 1..=200) => i64::from(steps),
        Some(_) => return Err("拖动步数须在 1 到 200 之间".into()),
        None => {
            let distance = from[0].abs_diff(to[0]).max(from[1].abs_diff(to[1]));
            i64::from(distance.div_ceil(20).clamp(3, 32))
        }
    };
    let start = absolute(from)?;
    let path = (1..=steps)
        .map(|step| {
            let at = std::array::from_fn(|axis| {
                let start = i64::from(from[axis]);
                let distance = i64::from(to[axis]) - start;
                (start + distance * step / steps) as i32
            });
            absolute(at).map(|point| (at, point))
        })
        .collect::<Result<Vec<_>, _>>()?;
    move_to(sequence, from, start)?;
    let press = Press::Button(button);
    sequence.segment(Anchor::At(from), &[Event::Down(press)])?;
    for (at, absolute) in path {
        move_to(sequence, at, absolute)?;
    }
    sequence.segment(Anchor::At(to), &[Event::Up(press)])
}

pub(super) fn move_input(at: Point, marker: usize) -> INPUT {
    mouse_input(
        at,
        0,
        MOUSEEVENTF_MOVE
            | MOUSEEVENTF_ABSOLUTE
            | MOUSEEVENTF_VIRTUALDESK
            | MOUSEEVENTF_MOVE_NOCOALESCE,
        marker,
    )
}

pub(super) fn wheel_input(delta: i32, horizontal: bool, marker: usize) -> INPUT {
    let flags = if horizontal {
        MOUSEEVENTF_HWHEEL
    } else {
        MOUSEEVENTF_WHEEL
    };
    mouse_input([0, 0], delta as u32, flags, marker)
}

pub(super) fn button_input(button: MouseButton, release: bool, marker: usize) -> INPUT {
    let flags = match (button, release) {
        (MouseButton::Left, false) => MOUSEEVENTF_LEFTDOWN,
        (MouseButton::Left, true) => MOUSEEVENTF_LEFTUP,
        (MouseButton::Right, false) => MOUSEEVENTF_RIGHTDOWN,
        (MouseButton::Right, true) => MOUSEEVENTF_RIGHTUP,
        (MouseButton::Middle, false) => MOUSEEVENTF_MIDDLEDOWN,
        (MouseButton::Middle, true) => MOUSEEVENTF_MIDDLEUP,
    };
    mouse_input([0, 0], 0, flags, marker)
}

fn mouse_input(at: Point, data: u32, flags: MOUSE_EVENT_FLAGS, marker: usize) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: at[0],
                dy: at[1],
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: marker,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_desktop_coordinates_keep_negative_origins_and_pixel_edges() {
        let screen = Screen {
            origin: [-1920, -1080],
            extent: [4480, 2520],
        };
        assert_eq!(screen.absolute([-1920, -1080]).unwrap(), [0, 0]);
        for pixel in [[-1919, -1079], [-1, -1], [0, 0], [2559, 1439]] {
            let absolute = screen.absolute(pixel).unwrap();
            let decoded: Point = std::array::from_fn(|axis| {
                let offset =
                    i64::from(absolute[axis]) * i64::from(screen.extent[axis]) / ABSOLUTE_SPAN;
                screen.origin[axis] + offset as i32
            });
            assert_eq!(decoded, pixel);
        }
        for pixel in [
            [-1921, 0],
            [2560, 0],
            [0, 1440],
            [0, -1081],
            [i32::MAX, i32::MIN],
        ] {
            assert!(screen.absolute(pixel).is_err());
        }
        assert!(absolute_axis(2, 0, 131_072).is_ok());
        assert!(absolute_axis(1, 0, 131_072).is_err());
    }
}
