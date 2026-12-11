//! 与平台无关的按键标识。配置文件里用名字（"W"、"Space"、"MouseLeft"、"PadA"）。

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
    // 手柄按钮按 Xbox 的布局起名（PlayStation 手柄的 ✕ ○ □ △ 分别对应 A B X Y）。
    PadA => "PadA", PadB => "PadB", PadX => "PadX", PadY => "PadY",
    PadLB => "PadLB", PadRB => "PadRB", PadLT => "PadLT", PadRT => "PadRT",
    PadSelect => "PadSelect", PadStart => "PadStart", PadL3 => "PadL3", PadR3 => "PadR3",
    PadUp => "PadUp", PadDown => "PadDown", PadLeft => "PadLeft", PadRight => "PadRight",
}

impl Key {
    /// 对应的 Linux 按键编码（`KEY_*`），用来把没被映射占用的按键原样传给安卓。
    /// 鼠标按钮和滚轮没有对应的键盘编码。
    pub fn linux_code(self) -> Option<u16> {
        use Key::*;
        Some(match self {
            A => 30, B => 48, C => 46, D => 32, E => 18, F => 33, G => 34, H => 35, I => 23,
            J => 36, K => 37, L => 38, M => 50, N => 49, O => 24, P => 25, Q => 16, R => 19,
            S => 31, T => 20, U => 22, V => 47, W => 17, X => 45, Y => 21, Z => 44,
            Num1 => 2, Num2 => 3, Num3 => 4, Num4 => 5, Num5 => 6,
            Num6 => 7, Num7 => 8, Num8 => 9, Num9 => 10, Num0 => 11,
            F1 => 59, F2 => 60, F3 => 61, F4 => 62, F5 => 63, F6 => 64,
            F7 => 65, F8 => 66, F9 => 67, F10 => 68, F11 => 87, F12 => 88,
            Space => 57, Tab => 15, Enter => 28, Escape => 1, Backspace => 14,
            Shift => 42, Ctrl => 29, Alt => 56,
            ShiftRight => 54, CtrlRight => 97, AltRight => 100,
            CapsLock => 58,
            Up => 103, Down => 108, Left => 105, Right => 106,
            Backquote => 41, Minus => 12, Equal => 13, BracketLeft => 26, BracketRight => 27,
            Semicolon => 39, Quote => 40, Comma => 51, Period => 52, Slash => 53, Backslash => 43,
            MouseLeft | MouseRight | MouseMiddle | MouseBack | MouseForward | WheelUp | WheelDown => return None,
            // 手柄按钮不走键盘，见 `is_gamepad`。
            PadA | PadB | PadX | PadY | PadLB | PadRB | PadLT | PadRT | PadSelect | PadStart | PadL3 | PadR3
            | PadUp | PadDown | PadLeft | PadRight => return None,
        })
    }

    /// 手柄按钮（没被映射占用时交给安卓的虚拟手柄，而不是键盘）。
    pub fn is_gamepad(self) -> bool {
        (Key::PadA as usize..=Key::PadRight as usize).contains(&(self as usize))
    }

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

    #[test]
    fn linux_codes_are_unique_and_cover_the_keyboard() {
        let mut seen = std::collections::HashSet::new();
        for &k in Key::ALL {
            match k.linux_code() {
                Some(code) => assert!(seen.insert(code), "{} 的编码 {code} 与别的键重复", k.name()),
                None => assert!(k.is_mouse_button() || k.is_gamepad() || matches!(k, Key::WheelUp | Key::WheelDown)),
            }
        }
        assert_eq!(Key::W.linux_code(), Some(17));
        assert_eq!(Key::Enter.linux_code(), Some(28));
    }
}
