//! 键位方案的数据模型（JSON）。
//!
//! 所有坐标都是归一化的：x、y ∈ [0, 1]，以客户机画面当前朝向的左上角为原点。
//! 这样同一份方案在任何窗口大小、任何客户机分辨率下都能用。

use serde::{Deserialize, Serialize};

use crate::Key;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pos {
    pub x: f32,
    pub y: f32,
}

impl Pos {
    pub const fn new(x: f32, y: f32) -> Pos {
        Pos { x, y }
    }

    pub const CENTER: Pos = Pos { x: 0.5, y: 0.5 };
}

/// 手柄上的哪根摇杆。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stick {
    Left,
    Right,
}

impl Stick {
    pub fn index(self) -> usize {
        self as usize
    }
}

/// 一份键位方案，通常对应一个游戏。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    /// 适用的安卓包名；启动对应应用时自动套用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// 画面宽高比（宽/高）。摇杆、技能轮盘的半径以画面高度为单位，
    /// 换算成 x 方向的归一化距离时要除以它。
    #[serde(default = "default_aspect")]
    pub aspect: f32,
    pub mappings: Vec<Mapping>,
}

fn default_aspect() -> f32 {
    16.0 / 9.0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Mapping {
    /// 按下 = 手指按下，松开 = 手指抬起。
    Tap { key: Key, pos: Pos },

    /// 按住时以固定间隔连点。
    RepeatTap {
        key: Key,
        pos: Pos,
        #[serde(default = "default_repeat_interval")]
        interval_ms: u32,
    },

    /// 方向键 → 虚拟摇杆（WASD 走位）。
    Joystick {
        up: Key,
        down: Key,
        left: Key,
        right: Key,
        center: Pos,
        /// 推满时离中心的距离，以画面高度为单位。
        radius: f32,
        /// 按住时只推一部分（静步 / 慢走）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        walk_key: Option<Key>,
        #[serde(default = "default_walk_ratio")]
        walk_ratio: f32,
        /// 也可以用手柄的这根摇杆推（推多少就是多少，不止八个方向）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stick: Option<Stick>,
    },

    /// 鼠标视角（射击游戏）。按 `toggle` 进入/退出：进入后鼠标被捕获，
    /// 相对位移变成在 `origin` 附近的拖动。
    Look {
        toggle: Key,
        origin: Pos,
        /// 鼠标每移动一个单位，触点移动多少（归一化画面高度的千分之一）。
        #[serde(default = "default_sensitivity")]
        sensitivity: f32,
        /// 触点离 `origin` 超过这个距离（画面高度为单位）就抬起并回到原点重新按下。
        #[serde(default = "default_look_range")]
        range: f32,
        /// 进入方案时是否默认开启视角模式。
        #[serde(default)]
        default_on: bool,
        /// 也可以用手柄的这根摇杆转视角（推着不动就一直转，推得越多转得越快）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stick: Option<Stick>,
    },

    /// 方向性技能（MOBA）。按住时在技能键上按下手指，
    /// 鼠标相对 `anchor`（一般是英雄所在的屏幕中心）的方向决定轮盘拖动方向，松开释放。
    Skill {
        key: Key,
        pos: Pos,
        /// 技能轮盘半径，以画面高度为单位。
        radius: f32,
        #[serde(default = "default_anchor")]
        anchor: Pos,
        /// 鼠标离 `anchor` 多远时轮盘推满（画面高度为单位）。
        #[serde(default = "default_skill_reach")]
        reach: f32,
    },

    /// 按一下执行一次滑动。
    Swipe {
        key: Key,
        from: Pos,
        to: Pos,
        #[serde(default = "default_swipe_ms")]
        duration_ms: u32,
    },

    /// 按一下依次执行一串动作。
    Macro { key: Key, steps: Vec<MacroStep> },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum MacroStep {
    Tap {
        pos: Pos,
        #[serde(default = "default_tap_hold")]
        hold_ms: u32,
    },
    Swipe {
        from: Pos,
        to: Pos,
        #[serde(default = "default_swipe_ms")]
        duration_ms: u32,
    },
    Wait { ms: u32 },
}

fn default_repeat_interval() -> u32 {
    80
}
fn default_walk_ratio() -> f32 {
    0.45
}
fn default_sensitivity() -> f32 {
    1.0
}
fn default_look_range() -> f32 {
    0.3
}
fn default_anchor() -> Pos {
    Pos::CENTER
}
fn default_skill_reach() -> f32 {
    0.3
}
fn default_swipe_ms() -> u32 {
    120
}
fn default_tap_hold() -> u32 {
    40
}

impl Stick {
    pub fn name(self) -> &'static str {
        match self {
            Stick::Left => "左",
            Stick::Right => "右",
        }
    }
}

impl Mapping {
    /// 用到的手柄摇杆。
    pub fn stick(&self) -> Option<Stick> {
        match self {
            Mapping::Joystick { stick, .. } | Mapping::Look { stick, .. } => *stick,
            _ => None,
        }
    }

    /// 这条映射在画面上的位置（编辑、提示时画在这里）。
    pub fn anchor(&self) -> Pos {
        match self {
            Mapping::Tap { pos, .. } | Mapping::RepeatTap { pos, .. } | Mapping::Skill { pos, .. } => *pos,
            Mapping::Joystick { center, .. } => *center,
            Mapping::Look { origin, .. } => *origin,
            Mapping::Swipe { from, .. } => *from,
            Mapping::Macro { steps, .. } => steps
                .iter()
                .find_map(|s| match s {
                    MacroStep::Tap { pos, .. } => Some(*pos),
                    MacroStep::Swipe { from, .. } => Some(*from),
                    MacroStep::Wait { .. } => None,
                })
                .unwrap_or(Pos::CENTER),
        }
    }

    /// 把这条映射整体挪到 `to`（滑动、宏里的各点跟着平移）。
    pub fn move_to(&mut self, to: Pos) {
        let from = self.anchor();
        let (dx, dy) = (to.x - from.x, to.y - from.y);
        let shift = |p: &mut Pos| {
            p.x = (p.x + dx).clamp(0.0, 1.0);
            p.y = (p.y + dy).clamp(0.0, 1.0);
        };
        match self {
            Mapping::Tap { pos, .. } | Mapping::RepeatTap { pos, .. } | Mapping::Skill { pos, .. } => shift(pos),
            Mapping::Joystick { center, .. } => shift(center),
            Mapping::Look { origin, .. } => shift(origin),
            Mapping::Swipe { from, to, .. } => {
                shift(from);
                shift(to);
            }
            Mapping::Macro { steps, .. } => {
                for step in steps {
                    match step {
                        MacroStep::Tap { pos, .. } => shift(pos),
                        MacroStep::Swipe { from, to, .. } => {
                            shift(from);
                            shift(to);
                        }
                        MacroStep::Wait { .. } => {}
                    }
                }
            }
        }
    }

    /// 绑定的按键（摇杆是上、下、左、右，再加慢走键）。
    pub fn keys(&self) -> Vec<Key> {
        match self {
            Mapping::Tap { key, .. }
            | Mapping::RepeatTap { key, .. }
            | Mapping::Skill { key, .. }
            | Mapping::Swipe { key, .. }
            | Mapping::Macro { key, .. } => vec![*key],
            Mapping::Joystick { up, down, left, right, walk_key, .. } => {
                let mut keys = vec![*up, *down, *left, *right];
                keys.extend(walk_key.iter().copied());
                keys
            }
            Mapping::Look { toggle, .. } => vec![*toggle],
        }
    }
}

impl Profile {
    pub fn from_json(text: &str) -> Result<Profile, serde_json::Error> {
        serde_json::from_str(text)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("Profile 总能序列化")
    }

    /// 检查方案里明显的错误，返回给用户看的问题列表（空 = 没问题）。
    pub fn validate(&self) -> Vec<String> {
        self.validate_in(false)
    }

    /// 同 [`Profile::validate`]，`english` 为真时用英文写（播放器的界面语言是英文时）。
    pub fn validate_in(&self, english: bool) -> Vec<String> {
        let say = |zh: String, en: String| if english { en } else { zh };
        let mut problems = Vec::new();
        let mut used: std::collections::HashMap<Key, usize> = std::collections::HashMap::new();
        let check_pos = |what: &str, i: usize, p: Pos, problems: &mut Vec<String>| {
            if !(0.0..=1.0).contains(&p.x) || !(0.0..=1.0).contains(&p.y) {
                let n = i + 1;
                problems.push(say(
                    format!("第 {n} 条映射的 {what} 坐标 ({}, {}) 超出了 0..1", p.x, p.y),
                    format!("Mapping {n}: {what} ({}, {}) is outside 0..1", p.x, p.y),
                ));
            }
        };
        for (i, m) in self.mappings.iter().enumerate() {
            let mut keys: Vec<Key> = Vec::new();
            match m {
                Mapping::Tap { key, pos } | Mapping::RepeatTap { key, pos, .. } => {
                    keys.push(*key);
                    check_pos("pos", i, *pos, &mut problems);
                }
                Mapping::Joystick { up, down, left, right, center, radius, walk_key, .. } => {
                    keys.extend([*up, *down, *left, *right]);
                    keys.extend(walk_key.iter().copied());
                    check_pos("center", i, *center, &mut problems);
                    if *radius <= 0.0 {
                        let n = i + 1;
                        problems.push(say(
                            format!("第 {n} 条映射的摇杆半径必须大于 0"),
                            format!("Mapping {n}: the joystick radius must be above 0"),
                        ));
                    }
                }
                Mapping::Look { toggle, origin, .. } => {
                    keys.push(*toggle);
                    check_pos("origin", i, *origin, &mut problems);
                }
                Mapping::Skill { key, pos, .. } => {
                    keys.push(*key);
                    check_pos("pos", i, *pos, &mut problems);
                }
                Mapping::Swipe { key, from, to, .. } => {
                    keys.push(*key);
                    check_pos("from", i, *from, &mut problems);
                    check_pos("to", i, *to, &mut problems);
                }
                Mapping::Macro { key, steps } => {
                    keys.push(*key);
                    if steps.is_empty() {
                        let n = i + 1;
                        problems.push(say(
                            format!("第 {n} 条映射的宏没有任何步骤"),
                            format!("Mapping {n}: the macro has no steps"),
                        ));
                    }
                }
            }
            for k in keys {
                if let Some(prev) = used.insert(k, i) {
                    if prev != i {
                        let (name, a, b) = (k.name(), prev + 1, i + 1);
                        problems.push(say(
                            format!("按键 {name} 同时被第 {a} 条和第 {b} 条映射使用"),
                            format!("Key {name} is used by both mapping {a} and mapping {b}"),
                        ));
                    }
                }
            }
        }
        if self.mappings.iter().filter(|m| matches!(m, Mapping::Look { .. })).count() > 1 {
            problems.push(say(
                "一份方案里只能有一个视角（look）映射".into(),
                "A key mapping can have only one look (camera) mapping".into(),
            ));
        }
        for stick in [Stick::Left, Stick::Right] {
            if self.mappings.iter().filter(|m| m.stick() == Some(stick)).count() > 1 {
                let en = match stick {
                    Stick::Left => "left",
                    Stick::Right => "right",
                };
                problems.push(say(
                    format!("手柄的{}摇杆同时用在了几条映射上", stick.name()),
                    format!("The gamepad's {en} stick is used by more than one mapping"),
                ));
            }
        }
        problems
    }
}
