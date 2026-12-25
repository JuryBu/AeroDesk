use super::*;
use windows::Win32::UI::Input::MOUSE_MOVE_ABSOLUTE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopCause {
    StartupStamp(i32),
    KeyboardHook,
    MouseHook,
    ExternalKeyboard,
    ExternalMouse,
    RawKeyboard,
    RelativeMotion,
    AbsoluteMotion,
    ButtonOrWheel,
    Emergency,
    HeldInput,
    MonitorFault,
    PumpFault(Channel, Fault),
    GlowFault,
    ReadFailure(u32),
    InvalidPacket,
}

impl StopCause {
    pub(crate) fn is_takeover(self) -> bool {
        !matches!(
            self,
            Self::MonitorFault | Self::PumpFault(..) | Self::InvalidPacket | Self::ReadFailure(_) | Self::GlowFault
        )
    }

    pub(crate) fn description(self) -> String {
        match self {
            Self::StartupStamp(delta) => {
                return format!("安装监视时系统输入时间戳变化 {delta} ms，来源未确认")
            }
            Self::KeyboardHook => "键盘钩子收到外部输入",
            Self::MouseHook => "鼠标钩子收到外部输入",
            Self::ExternalKeyboard => "键盘钩子收到其他程序的模拟输入",
            Self::ExternalMouse => "鼠标钩子收到其他程序的模拟输入",
            Self::RawKeyboard => "原始键盘事件",
            Self::RelativeMotion => "鼠标相对移动",
            Self::AbsoluteMotion => "指针绝对位置输入",
            Self::ButtonOrWheel => "鼠标按键或滚轮输入",
            Self::Emergency => "急停热键",
            Self::HeldInput => "按键或按钮冲突",
            Self::MonitorFault => "键鼠监视异常退出",
            Self::PumpFault(channel, fault) => return format!("{}：{}", channel.label(), fault.description()),
            Self::GlowFault => "屏幕边缘提示异常退出",
            Self::ReadFailure(code) => return format!("读取原始输入失败，Windows 错误 {code}"),
            Self::InvalidPacket => "原始输入包长度或设备类型异常",
        }
        .into()
    }
}

pub(super) fn classify(packet: &RAWINPUT, read: u32, marker: usize) -> Option<StopCause> {
    let declared = packet.header.dwSize as usize;
    if declared != read as usize
        || declared > size_of::<RAWINPUT>()
        || declared < size_of::<RAWINPUTHEADER>()
    {
        return Some(StopCause::InvalidPacket);
    }
    let payload = declared - size_of::<RAWINPUTHEADER>();
    let (extra, cause) =
        if packet.header.dwType == RIM_TYPEKEYBOARD.0 && payload >= size_of::<RAWKEYBOARD>() {
            (
                unsafe { packet.data.keyboard.ExtraInformation },
                StopCause::RawKeyboard,
            )
        } else if packet.header.dwType == RIM_TYPEMOUSE.0 && payload >= size_of::<RAWMOUSE>() {
            let mouse = unsafe { packet.data.mouse };
            let cause = if unsafe { mouse.Anonymous.Anonymous.usButtonFlags } != 0 {
                StopCause::ButtonOrWheel
            } else if mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 != 0 {
                StopCause::AbsoluteMotion
            } else if mouse.lLastX != 0 || mouse.lLastY != 0 {
                StopCause::RelativeMotion
            } else {
                return None;
            };
            (mouse.ulExtraInformation, cause)
        } else {
            return Some(StopCause::InvalidPacket);
        };
    requires_handoff(&packet.header, extra, marker).then_some(cause)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mouse(packet: RAWMOUSE) -> Option<StopCause> {
        let mut event = RAWINPUT::default();
        event.header.dwType = RIM_TYPEMOUSE.0;
        event.header.dwSize = (size_of::<RAWINPUTHEADER>() + size_of::<RAWMOUSE>()) as u32;
        event.header.hDevice = HANDLE(std::ptr::dangling_mut());
        event.data.mouse = packet;
        classify(&event, event.header.dwSize, 7)
    }

    #[test]
    fn empty_relative_report_is_not_motion_but_one_unit_is() {
        assert_eq!(mouse(RAWMOUSE::default()), None);
        for (horizontal, vertical) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            assert_eq!(
                mouse(RAWMOUSE {
                    lLastX: horizontal,
                    lLastY: vertical,
                    ..Default::default()
                }),
                Some(StopCause::RelativeMotion)
            );
        }
        assert_eq!(
            mouse(RAWMOUSE {
                usFlags: MOUSE_MOVE_ABSOLUTE,
                ..Default::default()
            }),
            Some(StopCause::AbsoluteMotion)
        );
    }

    #[test]
    fn wheel_and_click_without_movement_still_stop() {
        for flags in [1u16, 2, 0x400, 0x800] {
            let mut packet = RAWMOUSE::default();
            packet.Anonymous.Anonymous.usButtonFlags = flags;
            assert_eq!(mouse(packet), Some(StopCause::ButtonOrWheel));
        }
    }

    #[test]
    fn partial_malformed_and_unreadable_packets_are_faults() {
        let mut packet = RAWINPUT::default();
        packet.header.dwSize = size_of::<RAWINPUT>() as u32;
        for read in [0, 1, packet.header.dwSize - 1, u32::MAX] {
            assert_eq!(classify(&packet, read, 7), Some(StopCause::InvalidPacket));
        }
        packet.header.dwType = u32::MAX;
        assert_eq!(
            classify(&packet, packet.header.dwSize, 7),
            Some(StopCause::InvalidPacket)
        );
        assert!(!StopCause::InvalidPacket.is_takeover());
        assert!(!StopCause::ReadFailure(122).is_takeover());
        assert!(StopCause::StartupStamp(-1).is_takeover());
    }
}
