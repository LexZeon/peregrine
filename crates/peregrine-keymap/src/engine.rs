//! 键位映射状态机：键盘鼠标事件进，多点触控事件出。
//!
//! 引擎不碰任何平台 API，也不读时钟：调用方把输入事件喂给 [`Engine::handle`]，
//! 并以固定节奏（建议每帧或每 4–8 ms）调用 [`Engine::tick`] 推进时间相关的动作
//! （摇杆平滑、连点、滑动、宏）。这样引擎可以被完整地单元测试，也能录制回放。

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::{Key, MacroStep, Mapping, Pos, Profile, Stick};

/// 同时存在的触点上限（安卓多点触控协议 B 的 slot 数）。
pub const MAX_SLOTS: usize = 10;
/// 光标自由时，鼠标左键直接点击画面用的 slot。
const DIRECT_SLOT: u8 = 0;

/// 摇杆从中心推到满需要的时间。太快会被部分游戏当成瞬移忽略，太慢则手感发粘。
const JOYSTICK_TRAVEL_MS: f32 = 28.0;
/// 视角模式下鼠标停止多久后抬起手指（下次移动再从原点按下，避免拖到边界）。
const LOOK_IDLE_MS: f32 = 120.0;
/// 连点时手指按住的最长时间。
const REPEAT_HOLD_MS: f32 = 30.0;
/// 手柄摇杆的死区：推不到这么多算没推（摇杆回中时总有一点漂移）。
const STICK_DEADZONE: f32 = 0.15;
/// 手柄摇杆推满时转视角的速度，单位和鼠标一样（每秒多少个鼠标计数）。
const STICK_LOOK_SPEED: f32 = 1400.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InputEvent {
    /// 键盘按键或鼠标按钮。
    Key { key: Key, down: bool },
    /// 光标在客户机画面里的归一化位置（光标未被捕获时）。
    PointerMove { x: f32, y: f32 },
    /// 手柄摇杆的位置，x 向右、y 向下，各在 [-1, 1]。
    Stick { stick: Stick, x: f32, y: f32 },
    /// 鼠标相对位移（光标被捕获时），单位是主机鼠标计数。
    PointerDelta { dx: f32, dy: f32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
}

/// 一个触控事件。坐标归一化到 [0, 1]。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Touch {
    pub slot: u8,
    pub phase: TouchPhase,
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Output {
    Touch(Touch),
    /// 请求捕获（隐藏并锁定）或释放鼠标光标。
    CaptureCursor(bool),
    /// 这个按键没有被任何映射消费，应当原样作为键盘事件传给客户机。
    PassKey { key: Key, down: bool },
}

/// 按步骤播放的定时手势（滑动、宏）。
struct Player {
    steps: Vec<MacroStep>,
    index: usize,
    /// 当前步骤已经进行的时间。
    t_ms: f32,
    slot: Option<u8>,
    started: bool,
}

enum State {
    Tap { slot: Option<u8> },
    RepeatTap { held: bool, slot: Option<u8>, timer_ms: f32 },
    /// `cur` 是当前触点相对中心的偏移，单位是画面高度。
    Joystick { slot: Option<u8>, cur: (f32, f32) },
    Look { slot: Option<u8>, off: (f32, f32), idle_ms: f32 },
    Skill { slot: Option<u8>, at: Pos },
    Timed { run: Option<Player> },
}

pub struct Engine {
    profile: Profile,
    states: Vec<State>,
    /// 按键 → 用到它的映射下标。
    bindings: HashMap<Key, Vec<usize>>,
    pressed: HashSet<Key>,
    /// 按下时没被映射消费、已透传给客户机的按键（松开时也要透传）。
    passed: HashSet<Key>,
    slots: [bool; MAX_SLOTS],
    pointer: Pos,
    direct_down: bool,
    look_on: bool,
    look_index: Option<usize>,
    /// 两根手柄摇杆现在的位置（已经去掉死区、按推的程度归一化）。
    sticks: [(f32, f32); 2],
}

impl Engine {
    pub fn new(profile: Profile) -> Engine {
        let mut bindings: HashMap<Key, Vec<usize>> = HashMap::new();
        let mut states = Vec::with_capacity(profile.mappings.len());
        let mut look_index = None;
        let mut look_on = false;
        for (i, m) in profile.mappings.iter().enumerate() {
            let mut bind = |k: Key| bindings.entry(k).or_default().push(i);
            states.push(match m {
                Mapping::Tap { key, .. } => {
                    bind(*key);
                    State::Tap { slot: None }
                }
                Mapping::RepeatTap { key, .. } => {
                    bind(*key);
                    State::RepeatTap { held: false, slot: None, timer_ms: 0.0 }
                }
                Mapping::Joystick { up, down, left, right, walk_key, .. } => {
                    for k in [up, down, left, right] {
                        bind(*k);
                    }
                    if let Some(k) = walk_key {
                        bind(*k);
                    }
                    State::Joystick { slot: None, cur: (0.0, 0.0) }
                }
                Mapping::Look { toggle, default_on, .. } => {
                    bind(*toggle);
                    if look_index.is_none() {
                        look_index = Some(i);
                        look_on = *default_on;
                    }
                    State::Look { slot: None, off: (0.0, 0.0), idle_ms: 0.0 }
                }
                Mapping::Skill { key, pos, .. } => {
                    bind(*key);
                    State::Skill { slot: None, at: *pos }
                }
                Mapping::Swipe { key, .. } | Mapping::Macro { key, .. } => {
                    bind(*key);
                    State::Timed { run: None }
                }
            });
        }
        Engine {
            profile,
            states,
            bindings,
            pressed: HashSet::new(),
            passed: HashSet::new(),
            slots: [false; MAX_SLOTS],
            pointer: Pos::CENTER,
            direct_down: false,
            look_on,
            look_index,
            sticks: [(0.0, 0.0); 2],
        }
    }

    pub fn profile(&self) -> &Profile {
        &self.profile
    }

    /// 当前是否处于鼠标视角模式（光标应当被捕获）。
    pub fn cursor_captured(&self) -> bool {
        self.look_on
    }

    /// 退出鼠标视角模式、放开光标（不影响别的按键）。播放器里按 Esc 时这样做，像电脑游戏那样先把光标还给用户。
    pub fn leave_look(&mut self, out: &mut Vec<Output>) {
        self.set_look(false, out);
    }

    /// 抬起所有手指、退出视角模式。切换方案、窗口失焦时调用。
    pub fn reset(&mut self, out: &mut Vec<Output>) {
        for i in 0..self.states.len() {
            let slot = match &mut self.states[i] {
                State::Tap { slot }
                | State::RepeatTap { slot, .. }
                | State::Joystick { slot, .. }
                | State::Look { slot, .. }
                | State::Skill { slot, .. } => slot.take(),
                State::Timed { run } => run.take().and_then(|p| p.slot),
            };
            if let Some(s) = slot {
                self.release(s, out);
            }
            if let State::RepeatTap { held, .. } = &mut self.states[i] {
                *held = false;
            }
        }
        if self.direct_down {
            self.direct_down = false;
            out.push(touch(DIRECT_SLOT, TouchPhase::Up, self.pointer));
        }
        for key in self.passed.drain() {
            out.push(Output::PassKey { key, down: false });
        }
        self.pressed.clear();
        self.sticks = [(0.0, 0.0); 2];
        if self.look_on {
            self.look_on = false;
            out.push(Output::CaptureCursor(false));
        }
    }

    pub fn handle(&mut self, event: InputEvent, out: &mut Vec<Output>) {
        match event {
            InputEvent::Key { key, down: true } => self.key_down(key, out),
            InputEvent::Key { key, down: false } => self.key_up(key, out),
            InputEvent::PointerMove { x, y } => {
                self.pointer = Pos::new(x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
                if self.direct_down {
                    out.push(touch(DIRECT_SLOT, TouchPhase::Move, self.pointer));
                }
                self.steer_skills(out);
            }
            InputEvent::PointerDelta { dx, dy } => self.look_move(dx, dy, out),
            InputEvent::Stick { stick, x, y } => {
                self.sticks[stick.index()] = deadzone(x, y);
                // 推摇杆的那一刻就动，不等下一次 tick。
                for i in 0..self.profile.mappings.len() {
                    if let Mapping::Joystick { stick: Some(s), .. } = self.profile.mappings[i] {
                        if s == stick {
                            self.joystick_advance(i, 8.0, out);
                        }
                    }
                }
            }
        }
    }

    fn key_down(&mut self, key: Key, out: &mut Vec<Output>) {
        if !self.pressed.insert(key) {
            return; // 系统自动重复
        }
        // 光标自由时，左键永远是「直接点画面」，这样游戏里的菜单、弹窗始终点得到。
        if key == Key::MouseLeft && !self.look_on {
            self.direct_down = true;
            out.push(touch(DIRECT_SLOT, TouchPhase::Down, self.pointer));
            return;
        }
        let Some(indices) = self.bindings.get(&key).cloned() else {
            if !key.is_mouse_button() {
                self.passed.insert(key);
                out.push(Output::PassKey { key, down: true });
            }
            return;
        };
        for i in indices {
            self.mapping_key_down(i, key, out);
        }
    }

    fn mapping_key_down(&mut self, i: usize, key: Key, out: &mut Vec<Output>) {
        match self.profile.mappings[i].clone() {
            Mapping::Tap { pos, .. } => {
                if matches!(self.states[i], State::Tap { slot: None }) {
                    if let Some(s) = self.alloc() {
                        self.states[i] = State::Tap { slot: Some(s) };
                        out.push(touch(s, TouchPhase::Down, pos));
                    }
                }
            }
            Mapping::RepeatTap { pos, interval_ms, .. } => {
                let hold = repeat_hold(interval_ms);
                if let Some(s) = self.alloc() {
                    self.states[i] = State::RepeatTap { held: true, slot: Some(s), timer_ms: hold };
                    out.push(touch(s, TouchPhase::Down, pos));
                }
            }
            Mapping::Joystick { .. } => {
                // 立刻走一小步，不等下一次 tick，减少起步延迟。
                self.joystick_advance(i, 8.0, out);
            }
            Mapping::Look { toggle, .. } => {
                if key == toggle && self.look_index == Some(i) {
                    self.set_look(!self.look_on, out);
                }
            }
            Mapping::Skill { pos, .. } => {
                if matches!(self.states[i], State::Skill { slot: None, .. }) {
                    if let Some(s) = self.alloc() {
                        self.states[i] = State::Skill { slot: Some(s), at: pos };
                        out.push(touch(s, TouchPhase::Down, pos));
                        self.steer_skills(out);
                    }
                }
            }
            Mapping::Swipe { from, to, duration_ms, .. } => {
                self.start_player(i, vec![MacroStep::Swipe { from, to, duration_ms }], out);
            }
            Mapping::Macro { steps, .. } => self.start_player(i, steps, out),
        }
    }

    fn key_up(&mut self, key: Key, out: &mut Vec<Output>) {
        if !self.pressed.remove(&key) {
            return;
        }
        if key == Key::MouseLeft && self.direct_down {
            self.direct_down = false;
            out.push(touch(DIRECT_SLOT, TouchPhase::Up, self.pointer));
            return;
        }
        if self.passed.remove(&key) {
            out.push(Output::PassKey { key, down: false });
            return;
        }
        let Some(indices) = self.bindings.get(&key).cloned() else { return };
        for i in indices {
            match &mut self.states[i] {
                State::Tap { slot } => {
                    if let Some(s) = slot.take() {
                        self.release(s, out);
                    }
                }
                State::RepeatTap { held, slot, .. } => {
                    *held = false;
                    if let Some(s) = slot.take() {
                        self.release(s, out);
                    }
                }
                State::Joystick { .. } => self.joystick_advance(i, 8.0, out),
                State::Skill { slot, .. } => {
                    if let Some(s) = slot.take() {
                        self.release(s, out);
                    }
                }
                State::Look { .. } | State::Timed { .. } => {}
            }
        }
    }

    /// 推进时间。
    pub fn tick(&mut self, dt: Duration, out: &mut Vec<Output>) {
        let dt_ms = dt.as_secs_f32() * 1000.0;
        for i in 0..self.states.len() {
            if let Mapping::Look { stick: Some(stick), .. } = self.profile.mappings[i] {
                let (x, y) = self.sticks[stick.index()];
                if (x, y) != (0.0, 0.0) {
                    let counts = STICK_LOOK_SPEED * dt.as_secs_f32();
                    self.look_step(i, x * counts, y * counts, out);
                    continue;
                }
            }
            match &self.states[i] {
                State::Joystick { .. } => self.joystick_advance(i, dt_ms, out),
                State::RepeatTap { held: true, .. } => self.repeat_advance(i, dt_ms, out),
                State::Look { slot: Some(_), .. } => self.look_idle(i, dt_ms, out),
                State::Timed { run: Some(_) } => self.player_advance(i, dt_ms, out),
                _ => {}
            }
        }
    }

    // ---- 摇杆 ----

    fn joystick_advance(&mut self, i: usize, dt_ms: f32, out: &mut Vec<Output>) {
        let Mapping::Joystick { up, down, left, right, center, radius, walk_key, walk_ratio, stick } =
            self.profile.mappings[i].clone()
        else {
            return;
        };
        let held = |k: Key| self.pressed.contains(&k) as i32 as f32;
        let mut dx = held(right) - held(left);
        let mut dy = held(down) - held(up);
        let len = (dx * dx + dy * dy).sqrt();
        let mut active = len > 0.0;
        if active {
            let scale = if walk_key.is_some_and(|k| self.pressed.contains(&k)) { walk_ratio } else { 1.0 };
            dx = dx / len * radius * scale;
            dy = dy / len * radius * scale;
        } else if let Some(stick) = stick {
            // 键盘没按时听手柄的：推多少就是多少。
            let (x, y) = self.sticks[stick.index()];
            if (x, y) != (0.0, 0.0) {
                active = true;
                dx = x * radius;
                dy = y * radius;
            }
        }
        let aspect = self.profile.aspect;
        let State::Joystick { slot, cur } = &mut self.states[i] else { return };
        match (*slot, active) {
            (None, false) => {}
            (None, true) => {
                let Some(s) = alloc_slot(&mut self.slots) else { return };
                *slot = Some(s);
                *cur = (0.0, 0.0);
                out.push(touch(s, TouchPhase::Down, center));
                let (nx, ny) = approach(*cur, (dx, dy), radius, dt_ms);
                *cur = (nx, ny);
                out.push(touch(s, TouchPhase::Move, offset(center, *cur, aspect)));
            }
            (Some(s), false) => {
                let at = offset(center, *cur, aspect);
                *slot = None;
                *cur = (0.0, 0.0);
                self.slots[s as usize] = false;
                out.push(touch(s, TouchPhase::Up, at));
            }
            (Some(s), true) => {
                let next = approach(*cur, (dx, dy), radius, dt_ms);
                if next != *cur {
                    *cur = next;
                    out.push(touch(s, TouchPhase::Move, offset(center, *cur, aspect)));
                }
            }
        }
    }

    // ---- 连点 ----

    fn repeat_advance(&mut self, i: usize, dt_ms: f32, out: &mut Vec<Output>) {
        let Mapping::RepeatTap { pos, interval_ms, .. } = self.profile.mappings[i] else { return };
        let hold = repeat_hold(interval_ms);
        let gap = (interval_ms as f32 - hold).max(1.0);
        let State::RepeatTap { slot, timer_ms, .. } = &mut self.states[i] else { return };
        *timer_ms -= dt_ms;
        // 一次 tick 的时间可能跨过多个阶段。
        while *timer_ms <= 0.0 {
            match slot.take() {
                Some(s) => {
                    self.slots[s as usize] = false;
                    out.push(touch(s, TouchPhase::Up, pos));
                    *timer_ms += gap;
                }
                None => {
                    let Some(s) = alloc_slot(&mut self.slots) else {
                        *timer_ms = gap;
                        return;
                    };
                    *slot = Some(s);
                    out.push(touch(s, TouchPhase::Down, pos));
                    *timer_ms += hold;
                }
            }
        }
    }

    // ---- 鼠标视角 ----

    fn set_look(&mut self, on: bool, out: &mut Vec<Output>) {
        if self.look_on == on {
            return;
        }
        self.look_on = on;
        out.push(Output::CaptureCursor(on));
        if !on {
            if let Some(i) = self.look_index {
                if let State::Look { slot, .. } = &mut self.states[i] {
                    if let Some(s) = slot.take() {
                        self.release(s, out);
                    }
                }
            }
        }
        // 切换模式时左键的含义变了，别留下一个永远不抬起的直接触点。
        if on && self.direct_down {
            self.direct_down = false;
            out.push(touch(DIRECT_SLOT, TouchPhase::Up, self.pointer));
        }
    }

    fn look_move(&mut self, dx: f32, dy: f32, out: &mut Vec<Output>) {
        if !self.look_on {
            return;
        }
        let Some(i) = self.look_index else { return };
        self.look_step(i, dx, dy, out);
    }

    /// 视角拖动一步。手柄摇杆转视角时不用先进入鼠标视角模式，直接走这里。
    fn look_step(&mut self, i: usize, dx: f32, dy: f32, out: &mut Vec<Output>) {
        let Mapping::Look { origin, sensitivity, range, .. } = self.profile.mappings[i] else { return };
        let aspect = self.profile.aspect;
        let step = (dx * sensitivity * 0.001, dy * sensitivity * 0.001);
        let State::Look { slot, off, idle_ms } = &mut self.states[i] else { return };
        *idle_ms = 0.0;
        let mut next = (off.0 + step.0, off.1 + step.1);
        let mut s = match *slot {
            Some(s) => s,
            None => {
                let Some(s) = alloc_slot(&mut self.slots) else { return };
                *slot = Some(s);
                next = step;
                out.push(touch(s, TouchPhase::Down, origin));
                s
            }
        };
        if next.0.abs() > range || next.1.abs() > range {
            // 拖到头了：抬起，回原点重新按下，再把这一步走完。
            out.push(touch(s, TouchPhase::Up, offset(origin, *off, aspect)));
            self.slots[s as usize] = false;
            match alloc_slot(&mut self.slots) {
                Some(new_slot) => s = new_slot,
                None => {
                    *slot = None;
                    return;
                }
            }
            *slot = Some(s);
            out.push(touch(s, TouchPhase::Down, origin));
            next = (step.0.clamp(-range, range), step.1.clamp(-range, range));
        }
        *off = next;
        out.push(touch(s, TouchPhase::Move, offset(origin, next, aspect)));
    }

    fn look_idle(&mut self, i: usize, dt_ms: f32, out: &mut Vec<Output>) {
        let Mapping::Look { origin, .. } = self.profile.mappings[i] else { return };
        let aspect = self.profile.aspect;
        let State::Look { slot, off, idle_ms } = &mut self.states[i] else { return };
        *idle_ms += dt_ms;
        if *idle_ms >= LOOK_IDLE_MS {
            if let Some(s) = slot.take() {
                self.slots[s as usize] = false;
                out.push(touch(s, TouchPhase::Up, offset(origin, *off, aspect)));
            }
            *off = (0.0, 0.0);
        }
    }

    // ---- 方向性技能 ----

    fn steer_skills(&mut self, out: &mut Vec<Output>) {
        let aspect = self.profile.aspect;
        let pointer = self.pointer;
        for i in 0..self.states.len() {
            let Mapping::Skill { pos, radius, anchor, reach, .. } = self.profile.mappings[i] else { continue };
            let State::Skill { slot: Some(s), at } = &mut self.states[i] else { continue };
            // 鼠标相对英雄的偏移（画面高度为单位）。
            let vx = (pointer.x - anchor.x) * aspect;
            let vy = pointer.y - anchor.y;
            let dist = (vx * vx + vy * vy).sqrt();
            let target = if dist < 1e-4 {
                pos
            } else {
                let push = (dist / reach.max(1e-3)).min(1.0) * radius;
                offset(pos, (vx / dist * push, vy / dist * push), aspect)
            };
            if target != *at {
                *at = target;
                out.push(touch(*s, TouchPhase::Move, target));
            }
        }
    }

    // ---- 定时手势 ----

    fn start_player(&mut self, i: usize, steps: Vec<MacroStep>, out: &mut Vec<Output>) {
        if let State::Timed { run } = &mut self.states[i] {
            if run.is_some() || steps.is_empty() {
                return; // 上一次还没播完
            }
            *run = Some(Player { steps, index: 0, t_ms: 0.0, slot: None, started: false });
        }
        self.player_advance(i, 0.0, out);
    }

    fn player_advance(&mut self, i: usize, dt_ms: f32, out: &mut Vec<Output>) {
        let State::Timed { run } = &mut self.states[i] else { return };
        let Some(p) = run else { return };
        p.t_ms += dt_ms;
        loop {
            let Some(step) = p.steps.get(p.index).cloned() else {
                *run = None;
                return;
            };
            let (duration, begin, end) = match step {
                MacroStep::Tap { pos, hold_ms } => (hold_ms as f32, Some(pos), Some(pos)),
                MacroStep::Swipe { from, to, duration_ms } => (duration_ms as f32, Some(from), Some(to)),
                MacroStep::Wait { ms } => (ms as f32, None, None),
            };
            if !p.started {
                p.started = true;
                if let Some(begin) = begin {
                    match alloc_slot(&mut self.slots) {
                        Some(s) => {
                            p.slot = Some(s);
                            out.push(touch(s, TouchPhase::Down, begin));
                        }
                        None => p.slot = None,
                    }
                }
            }
            let done = p.t_ms >= duration;
            if let (Some(s), Some(begin), Some(end)) = (p.slot, begin, end) {
                if begin != end {
                    let f = if duration <= 0.0 { 1.0 } else { (p.t_ms / duration).clamp(0.0, 1.0) };
                    let at = Pos::new(begin.x + (end.x - begin.x) * f, begin.y + (end.y - begin.y) * f);
                    if p.t_ms > 0.0 || done {
                        out.push(touch(s, TouchPhase::Move, at));
                    }
                }
                if done {
                    self.slots[s as usize] = false;
                    p.slot = None;
                    out.push(touch(s, TouchPhase::Up, end));
                }
            }
            if !done {
                return;
            }
            p.t_ms -= duration;
            p.index += 1;
            p.started = false;
        }
    }

    // ---- slot 管理 ----

    fn alloc(&mut self) -> Option<u8> {
        alloc_slot(&mut self.slots)
    }

    /// 抬起并归还一个 slot。抬起事件的坐标对安卓没有意义，用 0 即可。
    fn release(&mut self, slot: u8, out: &mut Vec<Output>) {
        self.slots[slot as usize] = false;
        out.push(Output::Touch(Touch { slot, phase: TouchPhase::Up, x: 0.0, y: 0.0 }));
    }
}

fn alloc_slot(slots: &mut [bool; MAX_SLOTS]) -> Option<u8> {
    // slot 0 留给鼠标直接点击。
    let i = (1..MAX_SLOTS).find(|&i| !slots[i])?;
    slots[i] = true;
    Some(i as u8)
}

/// 去掉死区，再把剩下的行程拉回 0..1：刚过死区时是 0，推满是 1，方向不变。
fn deadzone(x: f32, y: f32) -> (f32, f32) {
    let len = (x * x + y * y).sqrt();
    if len <= STICK_DEADZONE {
        return (0.0, 0.0);
    }
    let scaled = ((len - STICK_DEADZONE) / (1.0 - STICK_DEADZONE)).min(1.0);
    (x / len * scaled, y / len * scaled)
}

fn touch(slot: u8, phase: TouchPhase, at: Pos) -> Output {
    Output::Touch(Touch { slot, phase, x: at.x.clamp(0.0, 1.0), y: at.y.clamp(0.0, 1.0) })
}

/// 以画面高度为单位的偏移换算成归一化坐标。
fn offset(base: Pos, off: (f32, f32), aspect: f32) -> Pos {
    Pos::new(base.x + off.0 / aspect, base.y + off.1)
}

/// 从 `cur` 朝 `target` 移动，速度是「`JOYSTICK_TRAVEL_MS` 内走完一个半径」。
fn approach(cur: (f32, f32), target: (f32, f32), radius: f32, dt_ms: f32) -> (f32, f32) {
    let (dx, dy) = (target.0 - cur.0, target.1 - cur.1);
    let dist = (dx * dx + dy * dy).sqrt();
    let step = radius * dt_ms / JOYSTICK_TRAVEL_MS;
    if dist <= step || dist < 1e-6 {
        target
    } else {
        (cur.0 + dx / dist * step, cur.1 + dy / dist * step)
    }
}

fn repeat_hold(interval_ms: u32) -> f32 {
    (interval_ms as f32 / 2.0).clamp(1.0, REPEAT_HOLD_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(mappings: Vec<Mapping>) -> Profile {
        Profile { name: "test".into(), package: None, description: String::new(), aspect: 2.0, mappings }
    }

    fn key(e: &mut Engine, k: Key, down: bool) -> Vec<Output> {
        let mut out = Vec::new();
        e.handle(InputEvent::Key { key: k, down }, &mut out);
        out
    }

    fn tick(e: &mut Engine, ms: u64) -> Vec<Output> {
        let mut out = Vec::new();
        e.tick(Duration::from_millis(ms), &mut out);
        out
    }

    fn touches(out: &[Output]) -> Vec<Touch> {
        out.iter().filter_map(|o| if let Output::Touch(t) = o { Some(*t) } else { None }).collect()
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn tap_presses_and_releases() {
        let mut e = Engine::new(profile(vec![Mapping::Tap { key: Key::Space, pos: Pos::new(0.9, 0.8) }]));
        let down = touches(&key(&mut e, Key::Space, true));
        assert_eq!(down.len(), 1);
        assert_eq!((down[0].phase, down[0].slot), (TouchPhase::Down, 1));
        assert!(close(down[0].x, 0.9) && close(down[0].y, 0.8));
        // 自动重复不应再次按下
        assert!(key(&mut e, Key::Space, true).is_empty());
        let up = touches(&key(&mut e, Key::Space, false));
        assert_eq!((up[0].phase, up[0].slot), (TouchPhase::Up, 1));
    }

    #[test]
    fn unmapped_keys_pass_through() {
        let mut e = Engine::new(profile(vec![]));
        assert_eq!(key(&mut e, Key::A, true), vec![Output::PassKey { key: Key::A, down: true }]);
        assert_eq!(key(&mut e, Key::A, false), vec![Output::PassKey { key: Key::A, down: false }]);
    }

    fn wasd() -> Mapping {
        Mapping::Joystick {
            up: Key::W,
            down: Key::S,
            left: Key::A,
            right: Key::D,
            center: Pos::new(0.2, 0.7),
            radius: 0.1,
            walk_key: Some(Key::Shift),
            walk_ratio: 0.5,
            stick: Some(Stick::Left),
        }
    }

    #[test]
    fn joystick_presses_at_center_then_travels_to_edge() {
        let mut e = Engine::new(profile(vec![wasd()]));
        let out = touches(&key(&mut e, Key::D, true));
        assert_eq!(out[0].phase, TouchPhase::Down);
        assert!(close(out[0].x, 0.2) && close(out[0].y, 0.7), "必须先在中心按下");
        assert_eq!(out[1].phase, TouchPhase::Move);
        assert!(out[1].x > 0.2 && out[1].x < 0.25, "第一步不应直接跳到边缘");
        let out = touches(&tick(&mut e, 100));
        let last = out.last().unwrap();
        // 半径 0.1（高度单位），宽高比 2 → x 方向 0.05
        assert!(close(last.x, 0.25) && close(last.y, 0.7));
        // 稳定后不再产生事件
        assert!(tick(&mut e, 16).is_empty());
    }

    #[test]
    fn joystick_diagonal_is_normalized_and_walk_scales() {
        let mut e = Engine::new(profile(vec![wasd()]));
        key(&mut e, Key::W, true);
        key(&mut e, Key::D, true);
        let last = *touches(&tick(&mut e, 200)).last().unwrap();
        let (ox, oy) = ((last.x - 0.2) * 2.0, last.y - 0.7);
        assert!(close((ox * ox + oy * oy).sqrt(), 0.1), "斜向推满时离中心的距离仍是半径");
        assert!(ox > 0.0 && oy < 0.0);

        key(&mut e, Key::Shift, true);
        let last = *touches(&tick(&mut e, 200)).last().unwrap();
        let (ox, oy) = ((last.x - 0.2) * 2.0, last.y - 0.7);
        assert!(close((ox * ox + oy * oy).sqrt(), 0.05), "慢走时只推一半");
    }

    #[test]
    fn joystick_releases_when_all_keys_up_and_opposites_cancel() {
        let mut e = Engine::new(profile(vec![wasd()]));
        key(&mut e, Key::A, true);
        tick(&mut e, 50);
        // 同时按住左右 → 没有方向 → 抬起
        let out = touches(&key(&mut e, Key::D, true));
        assert_eq!(out.last().unwrap().phase, TouchPhase::Up);
        // 松开 A 后只剩 D → 重新按下
        let out = touches(&key(&mut e, Key::A, false));
        assert_eq!(out[0].phase, TouchPhase::Down);
        let out = touches(&key(&mut e, Key::D, false));
        assert_eq!(out.last().unwrap().phase, TouchPhase::Up);
    }

    #[test]
    fn mouse_left_is_direct_touch_when_cursor_free() {
        let mut e = Engine::new(profile(vec![Mapping::Tap { key: Key::MouseLeft, pos: Pos::new(0.9, 0.9) }]));
        let mut out = Vec::new();
        e.handle(InputEvent::PointerMove { x: 0.3, y: 0.4 }, &mut out);
        assert!(out.is_empty());
        let down = touches(&key(&mut e, Key::MouseLeft, true));
        assert_eq!((down[0].slot, down[0].phase), (0, TouchPhase::Down));
        assert!(close(down[0].x, 0.3) && close(down[0].y, 0.4));
        e.handle(InputEvent::PointerMove { x: 0.5, y: 0.4 }, &mut out);
        assert_eq!(touches(&out)[0].phase, TouchPhase::Move);
        let up = touches(&key(&mut e, Key::MouseLeft, false));
        assert_eq!((up[0].slot, up[0].phase), (0, TouchPhase::Up));
    }

    fn look() -> Mapping {
        Mapping::Look {
            toggle: Key::Backquote,
            origin: Pos::new(0.7, 0.5),
            sensitivity: 1.0,
            range: 0.2,
            default_on: false,
            stick: Some(Stick::Right),
        }
    }

    fn stick(e: &mut Engine, stick: Stick, x: f32, y: f32) -> Vec<Output> {
        let mut out = Vec::new();
        e.handle(InputEvent::Stick { stick, x, y }, &mut out);
        out
    }

    #[test]
    fn gamepad_stick_pushes_joystick_proportionally() {
        let mut e = Engine::new(profile(vec![wasd()]));
        // 死区里的漂移不算推。
        assert!(stick(&mut e, Stick::Left, 0.1, 0.05).is_empty());
        let out = touches(&stick(&mut e, Stick::Left, 0.575, 0.0));
        assert_eq!(out[0].phase, TouchPhase::Down);
        let last = *touches(&tick(&mut e, 200)).last().unwrap();
        // 0.575 去掉 0.15 的死区后是一半行程：半径 0.1 的一半，宽高比 2 → x 方向 0.025。
        assert!(close(last.x, 0.225) && close(last.y, 0.7), "{last:?}");
        // 右摇杆不推左边的虚拟摇杆。
        assert!(stick(&mut e, Stick::Right, 1.0, 0.0).iter().all(|o| !matches!(o, Output::Touch(_))));
        let out = touches(&stick(&mut e, Stick::Left, 0.0, 0.0));
        assert_eq!(out.last().unwrap().phase, TouchPhase::Up);
    }

    #[test]
    fn gamepad_stick_turns_view_without_look_mode() {
        let mut e = Engine::new(profile(vec![look()]));
        assert!(!e.cursor_captured());
        stick(&mut e, Stick::Right, 1.0, 0.0);
        let out = touches(&tick(&mut e, 10));
        assert_eq!(out[0].phase, TouchPhase::Down);
        assert!(close(out[0].x, 0.7));
        let x1 = out.last().unwrap().x;
        let x2 = touches(&tick(&mut e, 10)).last().unwrap().x;
        assert!(x2 > x1 && x1 > 0.7, "推着不动就一直往右转");
        stick(&mut e, Stick::Right, 0.0, 0.0);
        let out = touches(&tick(&mut e, 200));
        assert_eq!(out.last().unwrap().phase, TouchPhase::Up, "松开摇杆一会儿后抬起手指");
    }

    #[test]
    fn look_mode_captures_cursor_and_maps_fire_button() {
        let mut e = Engine::new(profile(vec![look(), Mapping::Tap { key: Key::MouseLeft, pos: Pos::new(0.9, 0.9) }]));
        assert_eq!(key(&mut e, Key::Backquote, true), vec![Output::CaptureCursor(true)]);
        assert!(e.cursor_captured());
        key(&mut e, Key::Backquote, false);
        // 视角模式下左键走映射（开火键），而不是直接点击
        let fire = touches(&key(&mut e, Key::MouseLeft, true));
        assert!(fire[0].slot != 0 && close(fire[0].x, 0.9));
        key(&mut e, Key::MouseLeft, false);
        assert_eq!(key(&mut e, Key::Backquote, true), vec![Output::CaptureCursor(false)]);
    }

    #[test]
    fn look_drags_from_origin_recenters_and_lifts_when_idle() {
        let mut e = Engine::new(profile(vec![look()]));
        key(&mut e, Key::Backquote, true);
        let mut out = Vec::new();
        e.handle(InputEvent::PointerDelta { dx: 100.0, dy: 0.0 }, &mut out);
        let t = touches(&out);
        assert_eq!(t[0].phase, TouchPhase::Down);
        assert!(close(t[0].x, 0.7) && close(t[0].y, 0.5));
        // 100 计数 × 0.001 = 0.1 高度单位 → x 方向 0.05
        assert!(close(t[1].x, 0.75));

        // 再移动 150 → 累计 0.25 > range 0.2：抬起、回原点按下、继续
        out.clear();
        e.handle(InputEvent::PointerDelta { dx: 150.0, dy: 0.0 }, &mut out);
        let phases: Vec<_> = touches(&out).iter().map(|t| t.phase).collect();
        assert_eq!(phases, vec![TouchPhase::Up, TouchPhase::Down, TouchPhase::Move]);

        // 停止移动一段时间后手指抬起
        let idle = touches(&tick(&mut e, 200));
        assert_eq!(idle.last().unwrap().phase, TouchPhase::Up);
        // 没开视角模式时相对位移被忽略
        key(&mut e, Key::Backquote, false);
        key(&mut e, Key::Backquote, true);
        out.clear();
        e.handle(InputEvent::PointerDelta { dx: 10.0, dy: 0.0 }, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn skill_follows_pointer_direction_and_casts_on_release() {
        let mut e = Engine::new(profile(vec![Mapping::Skill {
            key: Key::Q,
            pos: Pos::new(0.8, 0.8),
            radius: 0.1,
            anchor: Pos::CENTER,
            reach: 0.25,
        }]));
        let mut out = Vec::new();
        e.handle(InputEvent::PointerMove { x: 0.5, y: 0.5 }, &mut out);
        let down = touches(&key(&mut e, Key::Q, true));
        assert_eq!(down[0].phase, TouchPhase::Down);
        assert!(close(down[0].x, 0.8) && close(down[0].y, 0.8));
        // 鼠标移到英雄正上方很远处 → 轮盘向上推满
        out.clear();
        e.handle(InputEvent::PointerMove { x: 0.5, y: 0.0 }, &mut out);
        let m = touches(&out);
        assert!(close(m[0].x, 0.8) && close(m[0].y, 0.7));
        let up = touches(&key(&mut e, Key::Q, false));
        assert_eq!(up[0].phase, TouchPhase::Up);
    }

    #[test]
    fn swipe_plays_over_time_and_frees_slot() {
        let mut e = Engine::new(profile(vec![Mapping::Swipe {
            key: Key::E,
            from: Pos::new(0.2, 0.5),
            to: Pos::new(0.6, 0.5),
            duration_ms: 100,
        }]));
        let start = touches(&key(&mut e, Key::E, true));
        assert_eq!(start.len(), 1);
        assert_eq!(start[0].phase, TouchPhase::Down);
        let mid = touches(&tick(&mut e, 50));
        assert!(close(mid[0].x, 0.4) && mid[0].phase == TouchPhase::Move);
        let end = touches(&tick(&mut e, 60));
        assert_eq!(end.iter().map(|t| t.phase).collect::<Vec<_>>(), vec![TouchPhase::Move, TouchPhase::Up]);
        assert!(close(end[0].x, 0.6));
        key(&mut e, Key::E, false);
        // slot 已归还，可以再来一次
        assert_eq!(touches(&key(&mut e, Key::E, true))[0].slot, 1);
    }

    #[test]
    fn macro_runs_steps_in_order_across_one_long_tick() {
        let mut e = Engine::new(profile(vec![Mapping::Macro {
            key: Key::F,
            steps: vec![
                MacroStep::Tap { pos: Pos::new(0.1, 0.1), hold_ms: 20 },
                MacroStep::Wait { ms: 30 },
                MacroStep::Tap { pos: Pos::new(0.9, 0.9), hold_ms: 20 },
            ],
        }]));
        let mut all = touches(&key(&mut e, Key::F, true));
        all.extend(touches(&tick(&mut e, 1000)));
        let seq: Vec<_> = all.iter().map(|t| (t.phase, (t.x * 10.0).round() as i32)).collect();
        assert_eq!(
            seq,
            vec![(TouchPhase::Down, 1), (TouchPhase::Up, 1), (TouchPhase::Down, 9), (TouchPhase::Up, 9)]
        );
    }

    #[test]
    fn repeat_tap_fires_at_interval_while_held() {
        let mut e = Engine::new(profile(vec![Mapping::RepeatTap { key: Key::J, pos: Pos::new(0.5, 0.5), interval_ms: 100 }]));
        let mut downs = touches(&key(&mut e, Key::J, true)).iter().filter(|t| t.phase == TouchPhase::Down).count();
        for _ in 0..100 {
            downs += touches(&tick(&mut e, 10)).iter().filter(|t| t.phase == TouchPhase::Down).count();
        }
        // 1 秒、间隔 100 ms → 10 或 11 次
        assert!((10..=11).contains(&downs), "实际 {downs} 次");
        key(&mut e, Key::J, false);
        assert!(tick(&mut e, 500).is_empty());
    }

    #[test]
    fn reset_lifts_everything() {
        let mut e = Engine::new(profile(vec![wasd(), look(), Mapping::Tap { key: Key::Space, pos: Pos::CENTER }]));
        key(&mut e, Key::W, true);
        key(&mut e, Key::Space, true);
        key(&mut e, Key::Backquote, true);
        key(&mut e, Key::Z, true); // 透传
        let mut out = Vec::new();
        e.reset(&mut out);
        let ups = touches(&out).iter().filter(|t| t.phase == TouchPhase::Up).count();
        assert_eq!(ups, 2);
        assert!(out.contains(&Output::CaptureCursor(false)));
        assert!(out.contains(&Output::PassKey { key: Key::Z, down: false }));
        assert!(!e.cursor_captured());
    }
}
