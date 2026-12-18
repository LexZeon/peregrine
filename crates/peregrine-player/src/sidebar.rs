//! 播放器窗口右边一条窄窄的侧边栏：键位、按键提示、安卓的返回 / 主页 / 最近任务 / 所有应用、文件、截图、全屏、退出。
//!
//! 它画在安卓画面旁边、不盖住画面，所以显卡直接画画面时也能一直显示，平时不花任何力气（有鼠标动静才重画）。
//! 全屏时收起来，命令都还在菜单栏（macOS）和快捷键上。

use egui::{pos2, vec2, Align2, Color32, CornerRadius, FontId, Rect, Sense};

use crate::menu::Command;
use crate::ui::icons::{self, Icon};
use crate::ui::theme::{ACCENT, DANGER, HOVER, LINE, MUTED, SURFACE, TEXT};

/// 宽度（逻辑点）。
pub const WIDTH: f32 = 60.0;

pub struct State {
    pub editor: bool,
    pub hints: bool,
    /// 「文件」面板开着。
    pub files: bool,
    /// 当前键位方案有没有映射（没有时「提示」按钮变暗）。
    pub has_keymap: bool,
    /// 接着手柄（在底下那组按钮上面标一下）。
    pub gamepad: bool,
    /// 「定位」面板开着。
    pub location: bool,
    /// 正在录屏：「录屏」按钮变红、改叫「停止」。
    pub recording: bool,
}

struct Button {
    icon: Icon,
    /// 中文、英文。英文要短：按钮只有 48 点宽。
    label: (&'static str, &'static str),
    command: Command,
}

impl Button {
    fn label(&self) -> &'static str {
        t!(self.label.0, self.label.1)
    }
}

const TOP: [Button; 2] = [
    Button { icon: Icon::Keyboard, label: ("键位", "Keys"), command: Command::Editor },
    Button { icon: Icon::Eye, label: ("提示", "Hints"), command: Command::Hints },
];
const MIDDLE: [Button; 4] = [
    Button { icon: Icon::Back, label: ("返回", "Back"), command: Command::Back },
    Button { icon: Icon::Home, label: ("主页", "Home"), command: Command::Home },
    Button { icon: Icon::Recents, label: ("任务", "Recents"), command: Command::Recents },
    Button { icon: Icon::Apps, label: ("应用", "Apps"), command: Command::Apps },
];
const BOTTOM: [Button; 7] = [
    Button { icon: Icon::Rotate, label: ("旋转", "Rotate"), command: Command::Rotate },
    Button { icon: Icon::Folder, label: ("文件", "Files"), command: Command::Files },
    Button { icon: Icon::Pin, label: ("定位", "GPS"), command: Command::Location },
    Button { icon: Icon::Camera, label: ("截图", "Capture"), command: Command::Screenshot },
    Button { icon: Icon::Record, label: ("录屏", "Record"), command: Command::Record },
    Button { icon: Icon::Fullscreen, label: ("全屏", "Full"), command: Command::Fullscreen },
    Button { icon: Icon::Power, label: ("退出", "Quit"), command: Command::Quit },
];

/// 画侧边栏，点了哪个按钮就把命令放进 `commands`。
pub fn show(ctx: &egui::Context, state: &State, commands: &mut Vec<Command>) {
    let frame = egui::Frame::new().fill(SURFACE);
    egui::SidePanel::right("sidebar").exact_width(WIDTH).resizable(false).show_separator_line(false).frame(frame).show(
        ctx,
        |ui| {
            let rect = ui.max_rect();
            let groups: [&[Button]; 3] = [&TOP, &MIDDLE, &BOTTOM];
            let count: usize = groups.iter().map(|g| g.len()).sum();
            // 窗口矮时去掉字、按钮变矮，还不够就再挤一挤。
            let gap = 14.0;
            let full = 54.0;
            let compact = rect.height() < count as f32 * full + 2.0 * gap + 16.0;
            let cell =
                if compact { ((rect.height() - 2.0 * gap - 16.0) / count as f32).clamp(28.0, 40.0) } else { full };
            let mut y = rect.top() + 8.0;
            for (g, group) in groups.iter().enumerate() {
                if g == 2 {
                    // 最后一组贴底：文件、截图、全屏、退出离常用的远一点。
                    let bottom = rect.bottom() - 8.0 - cell * group.len() as f32;
                    if state.gamepad && bottom - y >= 30.0 {
                        let at = Rect::from_center_size(pos2(rect.center().x, bottom - 14.0), vec2(18.0, 18.0));
                        icons::paint(ui.painter(), Icon::Gamepad, at, ACCENT);
                    }
                    y = y.max(bottom);
                } else if g > 0 {
                    let line_y = y + gap / 2.0;
                    ui.painter().hline(rect.left() + 16.0..=rect.right() - 16.0, line_y, (1.0, LINE));
                    y += gap;
                }
                for button in group.iter() {
                    let cell_rect = Rect::from_min_size(pos2(rect.left() + 6.0, y), vec2(WIDTH - 12.0, cell - 4.0));
                    if paint_button(ui, button, cell_rect, compact, state) {
                        commands.push(button.command);
                    }
                    y += cell;
                }
            }
        },
    );
}

fn paint_button(ui: &mut egui::Ui, button: &Button, rect: Rect, compact: bool, state: &State) -> bool {
    let response = ui.interact(rect, ui.id().with(button.label.0), Sense::click());
    let on = match button.command {
        Command::Editor => state.editor,
        Command::Hints => state.hints,
        Command::Files => state.files,
        Command::Location => state.location,
        _ => false,
    };
    let dim = button.command == Command::Hints && !state.has_keymap;
    let recording = button.command == Command::Record && state.recording;
    let painter = ui.painter();
    if response.hovered() || on {
        painter.rect_filled(rect, CornerRadius::same(8), if on { Color32::from_rgb(0x1b, 0x3a, 0x3a) } else { HOVER });
    }
    let color = match (on, response.hovered(), dim) {
        _ if recording => DANGER,
        (true, _, _) => ACCENT,
        (false, true, _) => TEXT,
        (false, false, true) => Color32::from_rgb(0x55, 0x5c, 0x68),
        (false, false, false) => MUTED,
    };
    let icon_size = if compact { 18.0 } else { 20.0 };
    let icon_center = if compact { rect.center() } else { pos2(rect.center().x, rect.top() + 17.0) };
    icons::paint(painter, button.icon, Rect::from_center_size(icon_center, vec2(icon_size, icon_size)), color);
    if !compact {
        painter.text(
            pos2(rect.center().x, rect.bottom() - 9.0),
            Align2::CENTER_CENTER,
            if recording { t!("停止", "Stop") } else { button.label() },
            FontId::proportional(11.0),
            color,
        );
    }
    response.clicked()
}
