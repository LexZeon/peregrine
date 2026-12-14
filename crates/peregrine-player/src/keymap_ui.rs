//! 键位的界面：游戏画面上的按键提示，和直接在画面上拖着改的键位编辑。
//!
//! 两者用同一套控件外观：半透明黑底的圆钮写着按键（手柄按钮是深青色的底），摇杆是一个圈、四个方向各一个键，
//! 视角是一个准星。游戏里的同一个按钮可以绑好几个键（比如鼠标右键、Shift 和手柄 A 都是闪避）：它们画成一个钮，
//! 主键写在钮上、其余的写在下面，拖的时候一起走。编辑时点一下钮，旁边出现一张小卡片：改键、加键、大小、灵敏度、
//! 手柄摇杆、删除。

use egui::{pos2, vec2, Align2, Color32, FontId, Id, LayerId, Order, Painter, Pos2, Rect, RichText, Sense, Stroke};
use peregrine_keymap::{Key, Mapping, Pos, Profile, Stick};

use crate::ui::icons::{self, Icon};
use crate::ui::theme::{self, ACCENT, MUTED, ON_SCRIM, SCRIM, SURFACE, TEXT, WARNING};

/// 按键圆钮的半径（点）。
const CHIP: f32 = 15.0;
/// 手柄按钮的底色，和键盘、鼠标的区分开（预乘 alpha）。
const PAD_FILL: Color32 = Color32::from_rgba_premultiplied(0x06, 0x3d, 0x39, 0xc8);
/// 两处离得这么近（占画面的比例）就算同一个地方。
const SAME_SPOT: f32 = 0.004;

fn to_screen(vp: Rect, p: Pos) -> Pos2 {
    pos2(vp.left() + p.x * vp.width(), vp.top() + p.y * vp.height())
}

fn to_pos(vp: Rect, p: Pos2) -> Pos {
    Pos::new(((p.x - vp.left()) / vp.width()).clamp(0.0, 1.0), ((p.y - vp.top()) / vp.height()).clamp(0.0, 1.0))
}

/// 钮上写的字：尽量短。
pub fn key_label(key: Key) -> &'static str {
    match key {
        Key::MouseLeft => t!("左键", "LMB"),
        Key::MouseRight => t!("右键", "RMB"),
        Key::MouseMiddle => t!("中键", "MMB"),
        Key::MouseBack => t!("侧键", "M4"),
        Key::MouseForward => t!("侧键2", "M5"),
        Key::WheelUp => t!("滚上", "Wh↑"),
        Key::WheelDown => t!("滚下", "Wh↓"),
        Key::Space => t!("空格", "Space"),
        Key::Enter => t!("回车", "Enter"),
        Key::Backspace => t!("退格", "Bksp"),
        Key::CapsLock => "Caps",
        Key::Up | Key::PadUp => "↑",
        Key::Down | Key::PadDown => "↓",
        Key::Left | Key::PadLeft => "←",
        Key::Right | Key::PadRight => "→",
        Key::PadSelect => t!("选择", "Select"),
        Key::PadStart => t!("开始", "Start"),
        k if k.is_gamepad() => k.name().trim_start_matches("Pad"),
        k => k.name(),
    }
}

fn kind_name(m: &Mapping) -> &'static str {
    match m {
        Mapping::Tap { .. } => t!("点击", "Tap"),
        Mapping::RepeatTap { .. } => t!("连点", "Repeat tap"),
        Mapping::Joystick { .. } => t!("摇杆", "Joystick"),
        Mapping::Look { .. } => t!("视角", "Look"),
        Mapping::Skill { .. } => t!("技能", "Skill"),
        Mapping::Swipe { .. } => t!("滑动", "Swipe"),
        Mapping::Macro { .. } => t!("宏", "Macro"),
    }
}

/// 摇杆、视角映射里，正在等新按键的是哪一个。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Main,
    Up,
    Down,
    Left,
    Right,
    Walk,
}

fn close(a: Pos, b: Pos) -> bool {
    (a.x - b.x).abs() < SAME_SPOT && (a.y - b.y).abs() < SAME_SPOT
}

/// 把方案里的映射分成画面上的一个个钮：同一处的点击并成一个，别的一条一个。组里按下标排，第一个是代表。
fn units(profile: &Profile) -> Vec<Vec<usize>> {
    let mut units: Vec<Vec<usize>> = Vec::new();
    for (i, m) in profile.mappings.iter().enumerate() {
        if let Mapping::Tap { pos, .. } = m {
            let same = units
                .iter_mut()
                .find(|u| matches!(profile.mappings[u[0]], Mapping::Tap { pos: p, .. } if close(p, *pos)));
            if let Some(unit) = same {
                unit.push(i);
                continue;
            }
        }
        units.push(vec![i]);
    }
    units
}

fn outline(selected: bool) -> Stroke {
    if selected {
        Stroke::new(2.0_f32, ACCENT)
    } else {
        Stroke::new(1.2_f32, ON_SCRIM)
    }
}

fn chip(painter: &Painter, center: Pos2, radius: f32, key: Key, stroke: Stroke, waiting: bool) {
    let fill = if waiting {
        ACCENT
    } else if key.is_gamepad() {
        PAD_FILL
    } else {
        SCRIM
    };
    painter.circle(center, radius, fill, stroke);
    let text = if waiting { "?" } else { key_label(key) };
    let size = if text.chars().count() <= 2 { 12.5 } else { 10.0 } * radius / CHIP;
    painter.text(center, Align2::CENTER_CENTER, text, FontId::proportional(size), Color32::WHITE);
}

/// 钮旁边的小字条（「Ctrl 慢走」「宏」、同一个按钮的其他键）。
fn pill(painter: &Painter, text: &str, at: Pos2) {
    let galley = painter.layout_no_wrap(text.to_string(), FontId::proportional(10.0), Color32::WHITE);
    let rect = Rect::from_center_size(at, galley.size() + vec2(10.0, 4.0));
    painter.rect_filled(rect, 6.0, SCRIM);
    painter.galley(rect.min + vec2(5.0, 2.0), galley, Color32::WHITE);
}

/// 画一条映射。`waiting` 是正在等新按键的那个键。
fn paint_mapping(painter: &Painter, m: &Mapping, vp: Rect, selected: bool, waiting: Option<Slot>) {
    let stroke = outline(selected);
    let faint = Stroke::new(1.0_f32, ON_SCRIM.gamma_multiply(0.45));
    match m {
        Mapping::Tap { key, pos } => {
            chip(painter, to_screen(vp, *pos), CHIP, *key, stroke, waiting == Some(Slot::Main))
        }
        Mapping::RepeatTap { key, pos, .. } => {
            let c = to_screen(vp, *pos);
            painter.circle_stroke(c, CHIP + 4.0, faint);
            chip(painter, c, CHIP, *key, stroke, waiting == Some(Slot::Main));
        }
        Mapping::Joystick { up, down, left, right, center, radius, walk_key, stick, .. } => {
            let c = to_screen(vp, *center);
            let r = (radius * vp.height()).max(CHIP * 2.5);
            painter.circle(c, r, SCRIM.gamma_multiply(0.5), stroke);
            painter.circle_filled(c, 4.0, stroke.color);
            let d = r - 13.0;
            for (key, slot, dir) in [
                (*up, Slot::Up, vec2(0.0, -1.0)),
                (*down, Slot::Down, vec2(0.0, 1.0)),
                (*left, Slot::Left, vec2(-1.0, 0.0)),
                (*right, Slot::Right, vec2(1.0, 0.0)),
            ] {
                chip(painter, c + dir * d, 11.0, key, Stroke::NONE, waiting == Some(slot));
            }
            let mut notes = Vec::new();
            if let Some(walk) = walk_key {
                notes.push(t!(format!("{} 慢走", key_label(*walk)), format!("{} walk", key_label(*walk))));
            }
            if stick.is_some() {
                notes.push(t!("手柄左摇杆", "Left stick").to_string());
            }
            if !notes.is_empty() {
                pill(painter, &notes.join(" · "), c + vec2(0.0, r + 12.0));
            }
        }
        Mapping::Look { toggle, origin, stick, .. } => {
            let c = to_screen(vp, *origin);
            painter.circle(c, 13.0, SCRIM, stroke);
            for dir in [vec2(1.0, 0.0), vec2(-1.0, 0.0), vec2(0.0, 1.0), vec2(0.0, -1.0)] {
                painter.line_segment([c + dir * 5.0, c + dir * 19.0], stroke);
            }
            chip(painter, c + vec2(30.0, 22.0), 12.0, *toggle, stroke, waiting == Some(Slot::Main));
            let label = match stick {
                Some(_) => t!("视角 · 手柄右摇杆", "Look · right stick"),
                None => t!("视角", "Look"),
            };
            pill(painter, label, c + vec2(0.0, -30.0));
        }
        Mapping::Skill { key, pos, radius, .. } => {
            let c = to_screen(vp, *pos);
            painter.circle_stroke(c, (radius * vp.height()).max(CHIP + 6.0), faint);
            chip(painter, c, CHIP, *key, stroke, waiting == Some(Slot::Main));
        }
        Mapping::Swipe { key, from, to, .. } => {
            let (a, b) = (to_screen(vp, *from), to_screen(vp, *to));
            painter.arrow(a, b - a, faint);
            chip(painter, a, CHIP, *key, stroke, waiting == Some(Slot::Main));
        }
        Mapping::Macro { key, .. } => {
            let c = to_screen(vp, m.anchor());
            chip(painter, c, CHIP, *key, stroke, waiting == Some(Slot::Main));
            pill(painter, t!("宏", "Macro"), c + vec2(0.0, CHIP + 10.0));
        }
    }
}

/// 画一个钮（一条映射，或者同一处的几个点击）。
fn paint_unit(
    painter: &Painter,
    profile: &Profile,
    unit: &[usize],
    vp: Rect,
    selected: bool,
    waiting: Option<(usize, Slot)>,
) {
    let waiting = waiting.filter(|(i, _)| unit.contains(i));
    if let [single] = unit {
        paint_mapping(painter, &profile.mappings[*single], vp, selected, waiting.map(|(_, slot)| slot));
        return;
    }
    // 主键（优先键盘、鼠标）写在钮上，其余的写在下面。
    let keys: Vec<Key> = unit.iter().map(|&i| profile.mappings[i].keys()[0]).collect();
    let main = keys.iter().position(|k| !k.is_gamepad()).unwrap_or(0);
    let c = to_screen(vp, profile.mappings[unit[0]].anchor());
    chip(painter, c, CHIP, keys[main], outline(selected), waiting.is_some());
    let rest: Vec<&str> = keys.iter().enumerate().filter(|(j, _)| *j != main).map(|(_, k)| key_label(*k)).collect();
    pill(painter, &rest.join(" · "), c + vec2(0.0, CHIP + 9.0));
}

/// 玩的时候在画面上标出每个键在哪（不能点）。
pub fn hints(ctx: &egui::Context, profile: &Profile, vp: Rect) {
    let painter = ctx.layer_painter(LayerId::new(Order::Background, Id::new("keymap-hints"))).with_clip_rect(vp);
    for unit in units(profile) {
        paint_unit(&painter, profile, &unit, vp, false, None);
    }
}

pub enum Action {
    Save(Profile),
    Cancel,
}

/// 「＋ 添加」菜单里的几种。
#[derive(Clone, Copy)]
enum Add {
    Tap,
    RepeatTap,
    Joystick,
    Look,
    Skill,
}

pub struct Editor {
    profile: Profile,
    /// 打开时的样子：没改过的话 Esc 直接关掉。
    original: Profile,
    selected: Option<usize>,
    binding: Option<(usize, Slot)>,
    /// 刚用「再加一个键」加出来、还没按过键的那条：取消的话就删掉。
    fresh: Option<usize>,
    templates: Vec<Profile>,
    /// 工具栏下面的一句话，以及它是不是提醒（橙色）。
    message: Option<(String, bool)>,
}

impl Editor {
    pub fn new(profile: Profile) -> Editor {
        Editor {
            original: profile.clone(),
            profile,
            selected: None,
            binding: None,
            fresh: None,
            templates: crate::profiles::templates(),
            message: None,
        }
    }

    /// 在工具栏下面显示一句说明（比如「已套用模板」）。
    pub fn note(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), false));
    }

    fn warn(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), true));
    }

    /// 键盘、鼠标（左键除外）、手柄按下了一个键。编辑时按键都归编辑器，不给安卓。
    /// Esc 一层层往回退：不等按键了 → 取消选中 → 没改过的话关掉编辑。
    pub fn key(&mut self, key: Key) -> Option<Action> {
        if let Some((i, slot)) = self.binding {
            if key == Key::Escape {
                self.stop_binding();
            } else {
                self.set_key(i, slot, key);
                self.binding = None;
                self.fresh = None;
            }
            return None;
        }
        match key {
            Key::Escape if self.selected.is_some() => self.selected = None,
            Key::Escape if self.profile == self.original => return Some(Action::Cancel),
            Key::Escape => self.warn(t!(
                "改过还没保存：点「保存」存下来，或者点「取消」不要了",
                "There are unsaved changes: click Save to keep them, or Cancel to discard them"
            )),
            Key::Backspace => self.delete_selected(),
            _ => {}
        }
        None
    }

    fn set_key(&mut self, i: usize, slot: Slot, key: Key) {
        let Some(m) = self.profile.mappings.get_mut(i) else { return };
        match (m, slot) {
            (Mapping::Tap { key: k, .. }, Slot::Main)
            | (Mapping::RepeatTap { key: k, .. }, Slot::Main)
            | (Mapping::Skill { key: k, .. }, Slot::Main)
            | (Mapping::Swipe { key: k, .. }, Slot::Main)
            | (Mapping::Macro { key: k, .. }, Slot::Main)
            | (Mapping::Look { toggle: k, .. }, Slot::Main)
            | (Mapping::Joystick { up: k, .. }, Slot::Up)
            | (Mapping::Joystick { down: k, .. }, Slot::Down)
            | (Mapping::Joystick { left: k, .. }, Slot::Left)
            | (Mapping::Joystick { right: k, .. }, Slot::Right) => *k = key,
            (Mapping::Joystick { walk_key, .. }, Slot::Walk) => *walk_key = Some(key),
            _ => {}
        }
        self.message = None;
    }

    /// 不等新按键了；等的是刚加出来的空位的话，把它删掉。
    fn stop_binding(&mut self) {
        if let Some((i, _)) = self.binding.take() {
            if self.fresh.take() == Some(i) {
                self.remove(&[i]);
            }
        }
    }

    fn toggle_binding(&mut self, i: usize, slot: Slot) {
        if self.binding == Some((i, slot)) {
            self.stop_binding();
        } else {
            self.fresh = None;
            self.binding = Some((i, slot));
        }
    }

    /// 删掉几条映射，选中、等按键的下标跟着挪。
    fn remove(&mut self, indices: &[usize]) {
        let mut gone = indices.to_vec();
        gone.sort_unstable_by(|a, b| b.cmp(a));
        gone.dedup();
        for &i in &gone {
            if i < self.profile.mappings.len() {
                self.profile.mappings.remove(i);
            }
        }
        let shift = |i: usize| (!gone.contains(&i)).then(|| i - gone.iter().filter(|&&g| g < i).count());
        self.selected = self.selected.and_then(shift);
        self.binding = self.binding.and_then(|(i, slot)| shift(i).map(|i| (i, slot)));
        self.fresh = self.fresh.and_then(shift);
    }

    fn unit_of(&self, i: usize) -> Vec<usize> {
        units(&self.profile).into_iter().find(|u| u.contains(&i)).unwrap_or_else(|| vec![i])
    }

    fn delete_selected(&mut self) {
        if let Some(i) = self.selected.take() {
            self.binding = None;
            self.fresh = None;
            let unit = self.unit_of(i);
            self.remove(&unit);
        }
    }

    /// 还没用过的键里挑一个，给新加的钮先占上（马上会让用户按新键）。
    fn free_key(&self, candidates: &[Key]) -> Key {
        let used: Vec<Key> = self.profile.mappings.iter().flat_map(|m| m.keys()).collect();
        candidates.iter().copied().find(|k| !used.contains(k)).unwrap_or(candidates[0])
    }

    /// 新钮放在 `at`；那里已经有钮的话往右挪一点（点击放在同一处会并成一个钮）。
    fn free_spot(&self, at: Pos) -> Pos {
        let taken = |p: Pos| self.profile.mappings.iter().any(|m| close(m.anchor(), p));
        (0..12).map(|k| Pos::new((at.x + 0.05 * k as f32).min(0.95), at.y)).find(|p| !taken(*p)).unwrap_or(at)
    }

    fn push(&mut self, mapping: Mapping, bind: Option<Slot>) {
        self.stop_binding();
        self.profile.mappings.push(mapping);
        let i = self.profile.mappings.len() - 1;
        self.selected = Some(i);
        self.binding = bind.map(|slot| (i, slot));
    }

    fn stick_free(&self, stick: Stick) -> Option<Stick> {
        (!self.profile.mappings.iter().any(|m| m.stick() == Some(stick))).then_some(stick)
    }

    fn add(&mut self, what: Add) {
        let center = self.free_spot(Pos::new(0.5, 0.5));
        match what {
            Add::Tap => {
                let key = self.free_key(&[Key::J, Key::K, Key::L, Key::U, Key::I, Key::O, Key::H, Key::N]);
                self.push(Mapping::Tap { key, pos: center }, Some(Slot::Main));
            }
            Add::RepeatTap => {
                let key = self.free_key(&[Key::K, Key::L, Key::I, Key::O]);
                self.push(Mapping::RepeatTap { key, pos: center, interval_ms: 80 }, Some(Slot::Main));
            }
            Add::Joystick => {
                let wasd = self.free_key(&[Key::W, Key::Up]) == Key::W;
                let [up, down, left, right] =
                    if wasd { [Key::W, Key::S, Key::A, Key::D] } else { [Key::Up, Key::Down, Key::Left, Key::Right] };
                let mapping = Mapping::Joystick {
                    up,
                    down,
                    left,
                    right,
                    center: self.free_spot(Pos::new(0.16, 0.72)),
                    radius: 0.13,
                    walk_key: None,
                    walk_ratio: 0.45,
                    stick: self.stick_free(Stick::Left),
                };
                self.push(mapping, None);
            }
            Add::Look => {
                let toggle = self.free_key(&[Key::Alt, Key::Backquote, Key::Tab]);
                let mapping = Mapping::Look {
                    toggle,
                    origin: Pos::new(0.6, 0.42),
                    sensitivity: 1.0,
                    range: 0.3,
                    default_on: false,
                    stick: self.stick_free(Stick::Right),
                };
                self.push(mapping, Some(Slot::Main));
            }
            Add::Skill => {
                let key = self.free_key(&[Key::Q, Key::E, Key::R, Key::F]);
                let mapping = Mapping::Skill { key, pos: center, radius: 0.09, anchor: Pos::CENTER, reach: 0.3 };
                self.push(mapping, Some(Slot::Main));
            }
        }
    }

    /// 给同一个按钮再绑一个键（同一处再加一个点击，马上等用户按键）。
    fn add_key(&mut self, i: usize) {
        let Some(&Mapping::Tap { pos, .. }) = self.profile.mappings.get(i) else { return };
        let key = self.free_key(&[Key::K, Key::L, Key::U, Key::I, Key::O, Key::H]);
        self.stop_binding();
        self.profile.mappings.push(Mapping::Tap { key, pos });
        let j = self.profile.mappings.len() - 1;
        self.binding = Some((j, Slot::Main));
        self.fresh = Some(j);
    }

    pub fn ui(&mut self, ctx: &egui::Context, vp: Rect) -> Option<Action> {
        self.controls(ctx, vp);
        let action = self.toolbar(ctx, vp);
        if let Some(i) = self.selected.filter(|&i| i < self.profile.mappings.len()) {
            self.card(ctx, vp, i);
        }
        action
    }

    /// 画面上的钮：可以拖，点一下选中。
    fn controls(&mut self, ctx: &egui::Context, vp: Rect) {
        egui::Area::new(Id::new("keymap-controls")).fixed_pos(vp.min).order(Order::Middle).show(ctx, |ui| {
            // 占满整个画面：指针在画面上任何地方都归这一层；点空白处取消选中。
            let background = ui.allocate_rect(vp, Sense::click());
            let mut order = units(&self.profile);
            // 大的（摇杆、视角）先放：重叠时小钮在上面，点得到。
            order.sort_by_key(|u| {
                !matches!(self.profile.mappings[u[0]], Mapping::Joystick { .. } | Mapping::Look { .. })
            });
            let mut picked = None;
            for unit in &order {
                let m = &self.profile.mappings[unit[0]];
                let center = to_screen(vp, m.anchor());
                let half = match m {
                    Mapping::Joystick { radius, .. } => (radius * vp.height()).max(CHIP * 2.5) * 0.55,
                    Mapping::Look { .. } => 20.0,
                    _ => CHIP + 3.0,
                };
                let rect = Rect::from_center_size(center, vec2(half, half) * 2.0);
                let response = ui.interact(rect, Id::new(("keymap", unit[0])), Sense::click_and_drag());
                if response.drag_started() || response.clicked() {
                    picked = Some(unit[0]);
                }
                if response.dragged() {
                    let to = to_pos(vp, center + response.drag_delta());
                    for &i in unit {
                        self.profile.mappings[i].move_to(to);
                    }
                }
            }
            if background.clicked() {
                self.stop_binding();
                self.selected = None;
            }
            if let Some(i) = picked {
                let same = self.selected.is_some_and(|s| self.unit_of(s).contains(&i));
                self.selected = Some(i);
                if !same {
                    self.stop_binding();
                }
            }
            let painter = ui.painter().with_clip_rect(vp);
            // 画面压暗一点，钮更显眼。
            painter.rect_filled(vp, 0.0, Color32::from_black_alpha(60));
            let selected = self.selected.map(|s| self.unit_of(s)).unwrap_or_default();
            for unit in units(&self.profile) {
                let on = unit.iter().any(|i| selected.contains(i));
                paint_unit(&painter, &self.profile, &unit, vp, on, self.binding);
            }
        });
    }

    fn toolbar(&mut self, ctx: &egui::Context, vp: Rect) -> Option<Action> {
        let mut action = None;
        let mut add = None;
        let mut template = None;
        egui::Area::new(Id::new("keymap-toolbar"))
            .fixed_pos(pos2(vp.center().x, vp.top() + 12.0))
            .pivot(Align2::CENTER_TOP)
            .order(Order::Foreground)
            .show(ctx, |ui| {
                let frame = egui::Frame::new()
                    .fill(SURFACE)
                    .corner_radius(theme::RADIUS_LARGE)
                    .inner_margin(egui::Margin::same(10));
                frame.show(ui, |ui| {
                    ui.set_max_width((vp.width() - 24.0).max(320.0));
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&self.profile.name).strong().color(TEXT));
                        ui.add_space(8.0);
                        ui.menu_button(t!("＋ 添加", "＋ Add"), |ui| {
                            let has_look = self.profile.mappings.iter().any(|m| matches!(m, Mapping::Look { .. }));
                            for (what, text, enabled) in [
                                (Add::Tap, t!("点击", "Tap"), true),
                                (Add::RepeatTap, t!("连点（按住一直点）", "Repeat tap (taps while held)"), true),
                                (Add::Joystick, t!("摇杆（走路）", "Joystick (walking)"), true),
                                (Add::Look, t!("视角（鼠标转镜头）", "Look (mouse turns camera)"), !has_look),
                                (Add::Skill, t!("技能（按住瞄准）", "Skill (hold to aim)"), true),
                            ] {
                                if ui.add_enabled(enabled, egui::Button::new(text).min_size(vec2(150.0, 0.0))).clicked()
                                {
                                    add = Some(what);
                                    ui.close();
                                }
                            }
                        });
                        egui::ComboBox::from_id_salt("keymap-template").selected_text(t!("套用模板", "Template")).width(100.0).show_ui(
                            ui,
                            |ui| {
                                for (t, profile) in self.templates.iter().enumerate() {
                                    if ui.selectable_label(false, &profile.name).clicked() {
                                        template = Some(t);
                                    }
                                }
                            },
                        );
                        if ui.add(theme::quiet(t!("清空", "Clear"))).clicked() {
                            self.profile.mappings.clear();
                            self.selected = None;
                            self.binding = None;
                            self.fresh = None;
                        }
                        ui.add_space(12.0);
                        if ui.add(theme::quiet(t!("取消", "Cancel"))).clicked() {
                            action = Some(Action::Cancel);
                        }
                        if ui.add(theme::primary(t!("保存", "Save"), 14.0)).clicked() {
                            match self.profile.validate_in(crate::i18n::is_en()).into_iter().next() {
                                // 第一次点先提醒；不改再点一次就照样存（同一个键按出两处也能用）。
                                Some(problem) if self.message.as_ref().is_none_or(|(m, _)| *m != problem) => {
                                    self.warn(problem)
                                }
                                _ => action = Some(Action::Save(self.profile.clone())),
                            }
                        }
                    });
                    let (text, color) = match &self.message {
                        Some((message, true)) => (message.as_str(), WARNING),
                        Some((message, false)) => (message.as_str(), ACCENT),
                        None if self.profile.mappings.is_empty() => (
                            t!("还没有按键：点「＋ 添加」，或者套用模板", "No buttons yet: click ＋ Add, or pick a template"),
                            MUTED,
                        ),
                        None => (
                            t!(
                                "把钮拖到游戏里对应的按钮上；点一下钮可以改键。Esc 返回",
                                "Drag each button onto the matching one in the game; click a button to change its key. Esc goes back"
                            ),
                            MUTED,
                        ),
                    };
                    ui.label(RichText::new(text).size(12.0).color(color));
                });
            });
        if let Some(what) = add {
            self.add(what);
        }
        if let Some(t) = template {
            let template = &self.templates[t];
            self.profile.mappings = template.mappings.clone();
            self.profile.description = template.description.clone();
            self.selected = None;
            self.binding = None;
            self.fresh = None;
            let name = &template.name;
            self.note(t!(
                format!("已套用「{name}」：把每个钮拖到游戏里对应的按钮上"),
                format!("Applied the {name}: drag each button onto the matching one in the game")
            ));
        }
        action
    }

    /// 选中的钮旁边的小卡片。
    fn card(&mut self, ctx: &egui::Context, vp: Rect, i: usize) {
        let unit = self.unit_of(i);
        let lead = unit[0];
        let anchor = to_screen(vp, self.profile.mappings[lead].anchor());
        // 放在钮的另一侧（钮在右半边就放左边），不挡住它。
        let right_side = anchor.x < vp.center().x;
        let x = if right_side {
            (anchor.x + 70.0).min(vp.right() - 250.0)
        } else {
            (anchor.x - 70.0).max(vp.left() + 250.0)
        };
        let y = anchor.y.clamp(vp.top() + 140.0, vp.bottom() - 140.0);
        let pivot = if right_side { Align2::LEFT_CENTER } else { Align2::RIGHT_CENTER };
        egui::Area::new(Id::new("keymap-card")).fixed_pos(pos2(x, y)).pivot(pivot).order(Order::Foreground).show(
            ctx,
            |ui| {
                let frame = egui::Frame::new()
                    .fill(SURFACE)
                    .corner_radius(theme::RADIUS_LARGE)
                    .inner_margin(egui::Margin::same(14));
                frame.show(ui, |ui| {
                    ui.set_width(220.0);
                    let mut delete = false;
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(kind_name(&self.profile.mappings[lead])).strong().color(TEXT));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (rect, response) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::click());
                            let color = if response.hovered() { theme::DANGER } else { MUTED };
                            icons::paint(ui.painter(), Icon::Trash, rect.shrink(4.0), color);
                            delete = response.clicked();
                        });
                    });
                    if delete {
                        self.delete_selected();
                        return;
                    }
                    ui.add_space(4.0);
                    match self.profile.mappings[lead] {
                        Mapping::Tap { .. } => self.card_tap_keys(ui, &unit),
                        _ => self.card_keys(ui, lead),
                    }
                    ui.add_space(6.0);
                    self.card_options(ui, lead);
                });
            },
        );
    }

    fn key_button(&self, ui: &mut egui::Ui, i: usize, slot: Slot, key: Option<Key>) -> bool {
        let waiting = self.binding == Some((i, slot));
        let text = match (waiting, key) {
            (true, _) => t!("按新键…", "Press a key…"),
            (false, Some(key)) => key_label(key),
            (false, None) => t!("无", "None"),
        };
        let button = egui::Button::new(RichText::new(text).color(if waiting { Color32::WHITE } else { TEXT }))
            .fill(if waiting { ACCENT } else { theme::RAISED })
            .min_size(vec2(64.0, 28.0));
        ui.add(button).clicked()
    }

    fn binding_help(&mut self, ui: &mut egui::Ui, unit: &[usize]) {
        let Some((b, slot)) = self.binding.filter(|(b, _)| unit.contains(b)) else { return };
        let help = t!(
            "按下键盘、鼠标右键 / 中键 / 侧键或手柄按钮；Esc 取消",
            "Press a key, the right / middle / side mouse button or a gamepad button; Esc cancels"
        );
        ui.label(RichText::new(help).size(11.0).color(MUTED));
        if slot == Slot::Main && ui.add(theme::quiet(t!("设成鼠标左键", "Use left click"))).clicked() {
            self.set_key(b, slot, Key::MouseLeft);
            self.binding = None;
            self.fresh = None;
        }
    }

    /// 点击：同一个按钮可以有好几个键（键盘、鼠标、手柄各一个）。
    fn card_tap_keys(&mut self, ui: &mut egui::Ui, unit: &[usize]) {
        let mut toggle = None;
        let mut drop = None;
        egui::Grid::new("keymap-tap-keys").num_columns(3).spacing([8.0, 6.0]).show(ui, |ui| {
            for (n, &i) in unit.iter().enumerate() {
                ui.label(if n == 0 { t!("按键", "Key") } else { "" });
                if self.key_button(ui, i, Slot::Main, Some(self.profile.mappings[i].keys()[0])) {
                    toggle = Some(i);
                }
                if unit.len() > 1 && ui.add(theme::quiet(t!("移除", "Remove"))).clicked() {
                    drop = Some(i);
                }
                ui.end_row();
            }
        });
        if let Some(i) = toggle {
            self.toggle_binding(i, Slot::Main);
        } else if let Some(i) = drop {
            if self.selected == Some(i) {
                self.selected = unit.iter().copied().find(|&j| j != i);
            }
            if self.binding.is_some_and(|(b, _)| b == i) {
                self.binding = None;
                self.fresh = None;
            }
            self.remove(&[i]);
            return;
        }
        if self.binding.is_none() && ui.add(theme::quiet(t!("＋ 再加一个键", "＋ Add another key"))).clicked() {
            self.add_key(unit[0]);
        }
        let unit = self.selected.map(|s| self.unit_of(s)).unwrap_or_default();
        self.binding_help(ui, &unit);
    }

    fn card_keys(&mut self, ui: &mut egui::Ui, i: usize) {
        let mut toggle = None;
        match self.profile.mappings[i].clone() {
            Mapping::Joystick { up, down, left, right, walk_key, .. } => {
                egui::Grid::new("keymap-joystick-keys").num_columns(4).spacing([8.0, 6.0]).show(ui, |ui| {
                    for row in [
                        [(t!("上", "Up"), Slot::Up, Some(up)), (t!("下", "Down"), Slot::Down, Some(down))],
                        [(t!("左", "Left"), Slot::Left, Some(left)), (t!("右", "Right"), Slot::Right, Some(right))],
                    ] {
                        for (label, slot, key) in row {
                            ui.label(label);
                            if self.key_button(ui, i, slot, key) {
                                toggle = Some(slot);
                            }
                        }
                        ui.end_row();
                    }
                    ui.label(t!("慢走", "Walk"));
                    if self.key_button(ui, i, Slot::Walk, walk_key) {
                        toggle = Some(Slot::Walk);
                    }
                    ui.end_row();
                });
            }
            m => {
                ui.horizontal(|ui| {
                    ui.label(if matches!(m, Mapping::Look { .. }) { t!("开关", "Toggle") } else { t!("按键", "Key") });
                    if self.key_button(ui, i, Slot::Main, Some(m.keys()[0])) {
                        toggle = Some(Slot::Main);
                    }
                });
            }
        }
        if let Some(slot) = toggle {
            self.toggle_binding(i, slot);
        }
        self.binding_help(ui, &[i]);
    }

    fn card_options(&mut self, ui: &mut egui::Ui, i: usize) {
        let slider_width = 120.0;
        match &mut self.profile.mappings[i] {
            Mapping::Joystick { radius, stick, .. } => {
                ui.horizontal(|ui| {
                    ui.label(t!("大小", "Size"));
                    ui.spacing_mut().slider_width = slider_width;
                    ui.add(egui::Slider::new(radius, 0.05..=0.3).show_value(false));
                });
                let mut on = stick.is_some();
                if ui.checkbox(&mut on, t!("手柄左摇杆也能推", "Left stick moves it too")).changed() {
                    *stick = on.then_some(Stick::Left);
                }
            }
            Mapping::Look { sensitivity, stick, default_on, .. } => {
                ui.horizontal(|ui| {
                    ui.label(t!("灵敏度", "Sensitivity"));
                    ui.spacing_mut().slider_width = slider_width;
                    ui.add(egui::Slider::new(sensitivity, 0.2..=5.0).logarithmic(true).max_decimals(1));
                });
                let mut on = stick.is_some();
                if ui.checkbox(&mut on, t!("手柄右摇杆转视角", "Right stick turns the camera")).changed() {
                    *stick = on.then_some(Stick::Right);
                }
                ui.checkbox(default_on, t!("进游戏就用鼠标转视角", "Start in mouse look"));
                let help = t!(
                    "鼠标视角里左键、右键可以绑成按钮；按开关键切回光标",
                    "In mouse look, left and right click can be bound to buttons; the toggle key brings the cursor back"
                );
                ui.label(RichText::new(help).size(11.0).color(MUTED));
            }
            Mapping::Skill { radius, .. } => {
                ui.horizontal(|ui| {
                    ui.label(t!("轮盘", "Wheel"));
                    ui.spacing_mut().slider_width = slider_width;
                    ui.add(egui::Slider::new(radius, 0.04..=0.2).show_value(false));
                });
                let help = t!("按住时鼠标指向哪里，技能就往哪里放", "While held, the skill goes where the mouse points");
                ui.label(RichText::new(help).size(11.0).color(MUTED));
            }
            Mapping::RepeatTap { interval_ms, .. } => {
                ui.horizontal(|ui| {
                    ui.label(t!("间隔", "Interval"));
                    ui.spacing_mut().slider_width = slider_width;
                    ui.add(egui::Slider::new(interval_ms, 30..=400).suffix(t!(" 毫秒", " ms")));
                });
            }
            Mapping::Tap { .. } | Mapping::Swipe { .. } | Mapping::Macro { .. } => {}
        }
    }
}
