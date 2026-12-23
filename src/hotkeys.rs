use eframe::egui::{Key, Modifiers};
use serde::{Deserialize, Serialize};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_SHIFT};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub mods: u32,
    pub key: u32,
}

const fn default_key(key: u32) -> Binding {
    Binding {
        mods: MOD_CONTROL | MOD_SHIFT,
        key,
    }
}
pub const DEFAULTS: [Binding; 2] = [default_key(83), default_key(0x78)];
pub const MONITORS: [Binding; 2] = [default_key(49), default_key(50)];
pub const ACTIONS: [&str; 2] = ["Сохранить откат", "Начать / остановить запись"];
impl Binding {
    pub fn from_key(key: Key, m: Modifiers) -> Option<Self> {
        let name = key.name();
        let vk = match key {
            Key::Insert => 45,
            Key::Delete => 46,
            Key::Home => 36,
            Key::End => 35,
            Key::PageUp => 33,
            Key::PageDown => 34,
            Key::Space => 32,
            _ if name.len() == 1 && name.as_bytes()[0].is_ascii_alphanumeric() => {
                name.as_bytes()[0] as u32
            }
            _ => name
                .strip_prefix('F')?
                .parse::<u32>()
                .ok()?
                .checked_add(111)?,
        };
        let mods = (u32::from(m.ctrl) * MOD_CONTROL)
            | (u32::from(m.alt) * MOD_ALT)
            | (u32::from(m.shift) * MOD_SHIFT);
        let result = Self { key: vk, mods };
        result.valid().then_some(result)
    }
    pub fn valid(self) -> bool {
        self.mods & !(MOD_CONTROL | MOD_SHIFT | MOD_ALT) == 0
            && match self.key {
                112..=122 | 124..=135 | 45 => true,
                32..=36 | 46 | 48..=57 | 65..=90 => self.mods & (MOD_CONTROL | MOD_ALT) != 0,
                _ => false,
            }
    }
    pub fn label(self) -> String {
        let mut s = String::new();
        for (flag, text) in [
            (MOD_CONTROL, "Ctrl+"),
            (MOD_ALT, "Alt+"),
            (MOD_SHIFT, "Shift+"),
        ] {
            if self.mods & flag != 0 {
                s.push_str(text);
            }
        }
        let k = match self.key {
            32 => "Space",
            33 => "PgUp",
            34 => "PgDn",
            35 => "End",
            36 => "Home",
            45 => "Insert",
            46 => "Delete",
            112..=135 => return format!("{s}F{}", self.key - 111),
            n => return format!("{s}{}", char::from_u32(n).unwrap_or('?')),
        };
        s.push_str(k);
        s
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capture_and_validate() {
        assert_eq!(
            Binding::from_key(Key::S, Modifiers::CTRL | Modifiers::SHIFT),
            Some(DEFAULTS[0])
        );
        assert_eq!(
            Binding::from_key(Key::F9, Modifiers::CTRL | Modifiers::SHIFT),
            Some(DEFAULTS[1])
        );
        assert_eq!(
            Binding::from_key(Key::Num3, Modifiers::ALT)
                .unwrap()
                .label(),
            "Alt+3"
        );
        assert_eq!(
            Binding::from_key(Key::F8, Modifiers::NONE).unwrap().label(),
            "F8"
        );
        for key in [Key::F12, Key::Escape, Key::S, Key::Num2, Key::Space] {
            assert!(Binding::from_key(key, Modifiers::NONE).is_none());
        }
    }
}
