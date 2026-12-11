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

impl Profile {
    pub fn from_json(text: &str) -> Result<Profile, serde_json::Error> {
        serde_json::from_str(text)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("Profile 总能序列化")
    }

    /// 检查方案里明显的错误，返回给用户看的问题列表（空 = 没问题）。
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let mut used: std::collections::HashMap<Key, usize> = std::collections::HashMap::new();
        let check_pos = |what: &str, i: usize, p: Pos, problems: &mut Vec<String>| {
            if !(0.0..=1.0).contains(&p.x) || !(0.0..=1.0).contains(&p.y) {
                problems.push(format!("第 {} 条映射的 {what} 坐标 ({}, {}) 超出了 0..1", i + 1, p.x, p.y));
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
                        problems.push(format!("第 {} 条映射的摇杆半径必须大于 0", i + 1));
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
                        problems.push(format!("第 {} 条映射的宏没有任何步骤", i + 1));
                    }
                }
            }
            for k in keys {
                if let Some(prev) = used.insert(k, i) {
                    if prev != i {
                        problems.push(format!(
                            "按键 {} 同时被第 {} 条和第 {} 条映射使用",
                            k.name(),
                            prev + 1,
                            i + 1
                        ));
                    }
                }
            }
        }
        if self.mappings.iter().filter(|m| matches!(m, Mapping::Look { .. })).count() > 1 {
            problems.push("一份方案里只能有一个视角（look）映射".into());
        }
        problems
    }
}
