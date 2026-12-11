//! Peregrine 的游戏键位映射：把键盘、鼠标变成安卓多点触控。
//!
//! - [`Profile`]：一份键位方案（JSON），坐标全部归一化，和分辨率无关。
//! - [`Engine`]：纯状态机，输入事件进、触控事件出，不依赖任何平台 API。
//!
//! 支持的映射：点击、连点、WASD 摇杆（带慢走）、鼠标视角（射击）、方向性技能（MOBA）、
//! 滑动、宏。光标自由时鼠标左键始终是直接点击，保证菜单随时可点。手柄的按钮和键盘按键一样绑定，
//! 摇杆可以推虚拟摇杆、转视角。

mod engine;
mod key;
mod profile;

pub use engine::{Engine, InputEvent, Output, Touch, TouchPhase, MAX_SLOTS};
pub use key::Key;
pub use profile::{MacroStep, Mapping, Pos, Profile, Stick};
