//! 与平台无关的按键标识。配置文件里用名字（"W"、"Space"、"MouseLeft"）。

use serde::{Deserialize, Deserializer, Serialize, Serializer};

macro_rules! keys {
    ($($variant:ident => $name:literal),* $(,)?) => {
        /// 一个物理按键或鼠标按钮。
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Key { $($variant),* }

        impl Key {
            pub const ALL: &'static [Key] = &[$(Key::$variant),*];

            /// 配置文件里使用的名字。
            pub fn name(self) -> &'static str {
                match self { $(Key::$variant => $name),* }
            }

            /// 按名字查找，不区分大小写。
            pub fn from_name(name: &str) -> Option<Key> {
                $(if name.eq_ignore_ascii_case($name) { return Some(Key::$variant); })*
                None
            }
        }
    };
}

keys! {
    A => "A", B => "B", C => "C", D => "D", E => "E", F => "F", G => "G", H => "H", I => "I",
    J => "J", K => "K", L => "L", M => "M", N => "N", O => "O", P => "P", Q => "Q", R => "R",
    S => "S", T => "T", U => "U", V => "V", W => "W", X => "X", Y => "Y", Z => "Z",
    Num0 => "0", Num1 => "1", Num2 => "2", Num3 => "3", Num4 => "4",
    Num5 => "5", Num6 => "6", Num7 => "7", Num8 => "8", Num9 => "9",
    F1 => "F1", F2 => "F2", F3 => "F3", F4 => "F4", F5 => "F5", F6 => "F6",
    F7 => "F7", F8 => "F8", F9 => "F9", F10 => "F10", F11 => "F11", F12 => "F12",
    Space => "Space", Tab => "Tab", Enter => "Enter", Escape => "Esc", Backspace => "Backspace",
    Shift => "Shift", Ctrl => "Ctrl", Alt => "Alt",
    ShiftRight => "RShift", CtrlRight => "RCtrl", AltRight => "RAlt",
    CapsLock => "CapsLock",
    Up => "Up", Down => "Down", Left => "Left", Right => "Right",
    Backquote => "`", Minus => "-", Equal => "=", BracketLeft => "[", BracketRight => "]",
    Semicolon => ";", Quote => "'", Comma => ",", Period => ".", Slash => "/", Backslash => "\\",
    MouseLeft => "MouseLeft", MouseRight => "MouseRight", MouseMiddle => "MouseMiddle",
    MouseBack => "MouseBack", MouseForward => "MouseForward",
    WheelUp => "WheelUp", WheelDown => "WheelDown",
}

impl Key {
    pub fn is_mouse_button(self) -> bool {
        matches!(
            self,
            Key::MouseLeft | Key::MouseRight | Key::MouseMiddle | Key::MouseBack | Key::MouseForward
        )
    }
}

impl Serialize for Key {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.name())
    }
}

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Key, D::Error> {
        let name = String::deserialize(d)?;
        Key::from_name(&name).ok_or_else(|| serde::de::Error::custom(format!("未知按键名: {name:?}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_roundtrip_and_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for &k in Key::ALL {
            assert!(seen.insert(k.name().to_ascii_lowercase()), "重复的按键名 {}", k.name());
            assert_eq!(Key::from_name(k.name()), Some(k));
        }
        assert_eq!(Key::from_name("space"), Some(Key::Space));
        assert_eq!(Key::from_name("mouseleft"), Some(Key::MouseLeft));
        assert_eq!(Key::from_name("nope"), None);
    }
}
