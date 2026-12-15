use super::super::Hotkey;
use super::{Anchor, Event, Press, Sequence};
use aerodesk_protocol::is_hard_forbidden_hotkey;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VIRTUAL_KEY, VK_APPS,
    VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_HOME, VK_INSERT,
    VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_NEXT, VK_PAUSE, VK_PRIOR,
    VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB,
    VK_UP,
};

pub(super) struct Chord {
    modifiers: Vec<VIRTUAL_KEY>,
    modifier_mask: u32,
    primary: VIRTUAL_KEY,
}

impl Chord {
    pub(super) fn parse(keys: &[String], emergency: Hotkey) -> Result<Self, String> {
        let tokens: Vec<String> = keys
            .iter()
            .map(|key| match key.trim().to_ascii_lowercase().as_str() {
                "rmenu" | "lmenu" => "alt".to_owned(),
                _ => key.clone(),
            })
            .collect();
        if is_hard_forbidden_hotkey(&tokens) {
            return Err("hard_forbidden: 不代按系统或急停快捷键".into());
        }
        let mut modifier_mask = 0;
        let mut modifiers = Vec::new();
        let mut primary = None;
        for raw in keys {
            let token = raw.trim().to_ascii_uppercase();
            let (key, group) = match token.as_str() {
                "CTRL" | "CONTROL" | "LCTRL" | "LCONTROL" => (VK_LCONTROL, MOD_CONTROL),
                "RCTRL" | "RCONTROL" => (VK_RCONTROL, MOD_CONTROL),
                "SHIFT" | "LSHIFT" => (VK_LSHIFT, MOD_SHIFT),
                "RSHIFT" => (VK_RSHIFT, MOD_SHIFT),
                "ALT" | "MENU" | "LALT" | "LMENU" => (VK_LMENU, MOD_ALT),
                "RALT" | "RMENU" => (VK_RMENU, MOD_ALT),
                "WIN" | "WINDOWS" | "LWIN" | "META" | "SUPER" => (VK_LWIN, MOD_WIN),
                "RWIN" => (VK_RWIN, MOD_WIN),
                _ => {
                    let key =
                        primary_key(&token).ok_or_else(|| format!("不支持的热键按键：{raw:?}"))?;
                    if primary.replace(key).is_some() {
                        return Err("热键不能同时包含多个主键".into());
                    }
                    continue;
                }
            };
            if modifier_mask & group.0 != 0 {
                return Err("热键包含重复或冲突的修饰键".into());
            }
            modifier_mask |= group.0;
            modifiers.push(key);
        }
        let primary = primary.ok_or("热键须包含一个主键")?;
        if modifier_mask == emergency.modifiers.0 & !MOD_NOREPEAT.0
            && u32::from(primary.0) == emergency.key
        {
            return Err("hard_forbidden: 不代按系统或本次会话的急停快捷键".into());
        }
        Ok(Self {
            modifiers,
            modifier_mask,
            primary,
        })
    }

    pub(super) fn primary_down(&self) -> bool {
        is_down(self.primary)
    }

    pub(super) fn execute(&self, sequence: &mut Sequence<'_>) -> Result<(), String> {
        for key in &self.modifiers {
            sequence.segment(Anchor::Keyboard, &[Event::Down(Press::Key(*key))])?;
        }
        let primary = Press::Key(self.primary);
        sequence.segment(
            Anchor::Keyboard,
            &[Event::Down(primary), Event::Up(primary)],
        )?;
        for key in self.modifiers.iter().rev() {
            sequence.segment(Anchor::Keyboard, &[Event::Up(Press::Key(*key))])?;
        }
        Ok(())
    }
}

fn primary_key(token: &str) -> Option<VIRTUAL_KEY> {
    Some(match token {
        "ENTER" | "RETURN" => VK_RETURN,
        "ESC" | "ESCAPE" => VK_ESCAPE,
        "BACKSPACE" | "BACK" => VK_BACK,
        "TAB" => VK_TAB,
        "SPACE" | "SPACEBAR" => VK_SPACE,
        "DEL" | "DELETE" => VK_DELETE,
        "INS" | "INSERT" => VK_INSERT,
        "HOME" => VK_HOME,
        "END" => VK_END,
        "PAGEUP" | "PGUP" | "PRIOR" => VK_PRIOR,
        "PAGEDOWN" | "PGDN" | "NEXT" => VK_NEXT,
        "LEFT" | "ARROWLEFT" => VK_LEFT,
        "RIGHT" | "ARROWRIGHT" => VK_RIGHT,
        "UP" | "ARROWUP" => VK_UP,
        "DOWN" | "ARROWDOWN" => VK_DOWN,
        "APPS" | "CONTEXTMENU" => VK_APPS,
        "PAUSE" => VK_PAUSE,
        _ => match token.as_bytes() {
            [key @ (b'A'..=b'Z' | b'0'..=b'9')] => VIRTUAL_KEY(u16::from(*key)),
            _ => {
                let digits = token.strip_prefix('F')?;
                if !digits.bytes().all(|digit| digit.is_ascii_digit()) {
                    return None;
                }
                let number = digits
                    .parse::<u16>()
                    .ok()
                    .filter(|number| (1..=24).contains(number))?;
                VIRTUAL_KEY(VK_F1.0 + number - 1)
            }
        },
    })
}

pub(super) fn is_down(key: VIRTUAL_KEY) -> bool {
    (unsafe { GetAsyncKeyState(i32::from(key.0)) }) < 0
}

pub(super) fn foreign_modifier_down(own: Option<&Chord>) -> bool {
    let mask = own.map_or(0, |chord| chord.modifier_mask);
    [
        (MOD_CONTROL, VK_CONTROL),
        (MOD_ALT, VK_MENU),
        (MOD_SHIFT, VK_SHIFT),
    ]
    .into_iter()
    .any(|(group, key)| mask & group.0 == 0 && is_down(key))
        || (mask & MOD_WIN.0 == 0 && (is_down(VK_LWIN) || is_down(VK_RWIN)))
}

pub(super) fn key_input(key: VIRTUAL_KEY, release: bool, marker: usize) -> INPUT {
    let mut flags = Default::default();
    if matches!(
        key,
        VK_RCONTROL
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
            | VK_APPS
            | VK_INSERT
            | VK_DELETE
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_UP
            | VK_DOWN
            | VK_LEFT
            | VK_RIGHT
    ) {
        flags = KEYEVENTF_EXTENDEDKEY;
    }
    if release {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: marker,
            },
        },
    }
}
