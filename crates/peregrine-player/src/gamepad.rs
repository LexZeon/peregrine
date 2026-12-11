//! 手柄：按钮当成按键（`PadA`、`PadLB`……），两根摇杆交给键位引擎推虚拟摇杆、转视角。
//!
//! 用 gilrs：macOS 走 IOKit，Windows 走 Windows.Gaming.Input（x64 和 ARM64 都有），Xbox、PlayStation、
//! Switch Pro 这些常见手柄都认。在窗口的 4 毫秒节拍里取事件，不另开线程。

use gilrs::{Axis, Button, EventType, Gilrs};
use peregrine_keymap::{InputEvent, Key, Stick};

pub struct Gamepads {
    gilrs: Option<Gilrs>,
    sticks: [(f32, f32); 2],
    /// 接着几个手柄。
    connected: usize,
}

impl Gamepads {
    pub fn new() -> Gamepads {
        let mut connected = 0;
        let gilrs = match Gilrs::new() {
            Ok(gilrs) => {
                for (_, pad) in gilrs.gamepads() {
                    log::info!("手柄：{}", pad.name());
                    connected += 1;
                }
                Some(gilrs)
            }
            Err(e) => {
                log::warn!("手柄用不了：{e}");
                None
            }
        };
        Gamepads { gilrs, sticks: [(0.0, 0.0); 2], connected }
    }

    pub fn connected(&self) -> bool {
        self.connected > 0
    }

    /// 取出这段时间手柄上的变化；返回有没有手柄接上或断开。
    pub fn poll(&mut self, out: &mut Vec<InputEvent>) -> bool {
        let Some(gilrs) = &mut self.gilrs else { return false };
        let before = self.connected;
        while let Some(event) = gilrs.next_event() {
            match event.event {
                EventType::ButtonPressed(button, _) => {
                    if let Some(key) = key_of(button) {
                        out.push(InputEvent::Key { key, down: true });
                    }
                }
                EventType::ButtonReleased(button, _) => {
                    if let Some(key) = key_of(button) {
                        out.push(InputEvent::Key { key, down: false });
                    }
                }
                EventType::AxisChanged(axis, value, _) => {
                    // gilrs 的 y 轴向上为正，引擎要的是屏幕坐标（向下为正）。
                    let (stick, x) = match axis {
                        Axis::LeftStickX => (Stick::Left, true),
                        Axis::LeftStickY => (Stick::Left, false),
                        Axis::RightStickX => (Stick::Right, true),
                        Axis::RightStickY => (Stick::Right, false),
                        _ => continue,
                    };
                    let at = &mut self.sticks[stick.index()];
                    if x {
                        at.0 = value;
                    } else {
                        at.1 = -value;
                    }
                    out.push(InputEvent::Stick { stick, x: at.0, y: at.1 });
                }
                EventType::Connected => {
                    log::info!("手柄接上了：{}", gilrs.gamepad(event.id).name());
                    self.connected += 1;
                }
                EventType::Disconnected => {
                    log::info!("手柄断开了");
                    self.connected = self.connected.saturating_sub(1);
                    // 别让断开前推着的摇杆一直推着。
                    self.sticks = [(0.0, 0.0); 2];
                    for stick in [Stick::Left, Stick::Right] {
                        out.push(InputEvent::Stick { stick, x: 0.0, y: 0.0 });
                    }
                }
                _ => {}
            }
        }
        self.connected != before
    }
}

fn key_of(button: Button) -> Option<Key> {
    Some(match button {
        Button::South => Key::PadA,
        Button::East => Key::PadB,
        Button::West => Key::PadX,
        Button::North => Key::PadY,
        Button::LeftTrigger => Key::PadLB,
        Button::RightTrigger => Key::PadRB,
        Button::LeftTrigger2 => Key::PadLT,
        Button::RightTrigger2 => Key::PadRT,
        Button::Select => Key::PadSelect,
        Button::Start => Key::PadStart,
        Button::LeftThumb => Key::PadL3,
        Button::RightThumb => Key::PadR3,
        Button::DPadUp => Key::PadUp,
        Button::DPadDown => Key::PadDown,
        Button::DPadLeft => Key::PadLeft,
        Button::DPadRight => Key::PadRight,
        _ => return None,
    })
}
