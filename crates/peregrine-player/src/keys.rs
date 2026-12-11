//! 窗口系统的按键 → 键位引擎的按键。

use peregrine_keymap::Key;
use winit::event::MouseButton;
use winit::keyboard::KeyCode;

pub fn from_keycode(code: KeyCode) -> Option<Key> {
    use KeyCode::*;
    Some(match code {
        KeyA => Key::A, KeyB => Key::B, KeyC => Key::C, KeyD => Key::D, KeyE => Key::E, KeyF => Key::F,
        KeyG => Key::G, KeyH => Key::H, KeyI => Key::I, KeyJ => Key::J, KeyK => Key::K, KeyL => Key::L,
        KeyM => Key::M, KeyN => Key::N, KeyO => Key::O, KeyP => Key::P, KeyQ => Key::Q, KeyR => Key::R,
        KeyS => Key::S, KeyT => Key::T, KeyU => Key::U, KeyV => Key::V, KeyW => Key::W, KeyX => Key::X,
        KeyY => Key::Y, KeyZ => Key::Z,
        Digit0 => Key::Num0, Digit1 => Key::Num1, Digit2 => Key::Num2, Digit3 => Key::Num3, Digit4 => Key::Num4,
        Digit5 => Key::Num5, Digit6 => Key::Num6, Digit7 => Key::Num7, Digit8 => Key::Num8, Digit9 => Key::Num9,
        F1 => Key::F1, F2 => Key::F2, F3 => Key::F3, F4 => Key::F4, F5 => Key::F5, F6 => Key::F6,
        F7 => Key::F7, F8 => Key::F8, F9 => Key::F9, F10 => Key::F10, F11 => Key::F11, F12 => Key::F12,
        Space => Key::Space, Tab => Key::Tab, Enter | NumpadEnter => Key::Enter, Escape => Key::Escape,
        Backspace => Key::Backspace,
        ShiftLeft => Key::Shift, ControlLeft => Key::Ctrl, AltLeft => Key::Alt,
        ShiftRight => Key::ShiftRight, ControlRight => Key::CtrlRight, AltRight => Key::AltRight,
        CapsLock => Key::CapsLock,
        ArrowUp => Key::Up, ArrowDown => Key::Down, ArrowLeft => Key::Left, ArrowRight => Key::Right,
        Backquote => Key::Backquote, Minus => Key::Minus, Equal => Key::Equal,
        BracketLeft => Key::BracketLeft, BracketRight => Key::BracketRight,
        Semicolon => Key::Semicolon, Quote => Key::Quote, Comma => Key::Comma, Period => Key::Period,
        Slash => Key::Slash, Backslash => Key::Backslash,
        _ => return None,
    })
}

pub fn from_mouse_button(button: MouseButton) -> Option<Key> {
    Some(match button {
        MouseButton::Left => Key::MouseLeft,
        MouseButton::Right => Key::MouseRight,
        MouseButton::Middle => Key::MouseMiddle,
        MouseButton::Back => Key::MouseBack,
        MouseButton::Forward => Key::MouseForward,
        MouseButton::Other(_) => return None,
    })
}
