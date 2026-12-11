//! 所有界面共用的外观：启动器、播放器的侧边栏、键位编辑和按键提示都从这里取颜色、字号和圆角，改一处全都跟着变。
//!
//! 风格是深色、极简：只有一种强调色（和图标一样的青绿），其余都是灰阶；不用渐变、阴影和装饰性的描边，
//! 层次只靠底色深浅和留白。

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::{Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, RichText, Stroke, TextStyle};

/// 窗口底色。
pub const BG: Color32 = Color32::from_rgb(0x11, 0x13, 0x18);
/// 比底色亮一级：侧边栏、卡片。
pub const SURFACE: Color32 = Color32::from_rgb(0x18, 0x1b, 0x21);
/// 再亮一级：按钮、下拉框。
pub const RAISED: Color32 = Color32::from_rgb(0x23, 0x27, 0x2f);
/// 鼠标悬停时。
pub const HOVER: Color32 = Color32::from_rgb(0x2e, 0x33, 0x3d);
/// 分隔线。
pub const LINE: Color32 = Color32::from_rgb(0x2a, 0x2f, 0x38);
pub const TEXT: Color32 = Color32::from_rgb(0xe6, 0xe9, 0xee);
pub const MUTED: Color32 = Color32::from_rgb(0x8b, 0x93, 0xa1);
pub const ACCENT: Color32 = Color32::from_rgb(0x14, 0xa8, 0x9c);
pub const WARNING: Color32 = Color32::from_rgb(0xf0, 0xb4, 0x4c);
pub const DANGER: Color32 = Color32::from_rgb(0xe5, 0x48, 0x4d);
/// 画在游戏画面上的控件的底：半透明的黑，什么画面上都看得清（预乘 alpha）。
pub const SCRIM: Color32 = Color32::from_rgba_premultiplied(0x08, 0x09, 0x0b, 0xa8);
/// 画面上控件的线和字。
pub const ON_SCRIM: Color32 = Color32::from_rgba_premultiplied(0xf0, 0xf0, 0xf0, 0xf0);

pub const RADIUS: u8 = 8;
pub const RADIUS_LARGE: u8 = 12;

pub fn setup(ctx: &egui::Context) {
    install_fonts(ctx);
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Heading, FontId::proportional(20.0)),
            (TextStyle::Body, FontId::proportional(14.0)),
            (TextStyle::Button, FontId::proportional(14.0)),
            (TextStyle::Monospace, FontId::monospace(13.0)),
            (TextStyle::Small, FontId::proportional(12.0)),
        ]
        .into();
        style.spacing.button_padding = egui::vec2(14.0, 7.0);
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.interact_size.y = 32.0;
        style.spacing.menu_margin = egui::Margin::same(6);
        let v = &mut style.visuals;
        v.dark_mode = true;
        v.panel_fill = BG;
        v.window_fill = SURFACE;
        v.window_stroke = Stroke::new(1.0_f32, LINE);
        v.window_shadow = egui::Shadow::NONE;
        v.popup_shadow = egui::Shadow::NONE;
        v.window_corner_radius = CornerRadius::same(RADIUS_LARGE);
        v.menu_corner_radius = CornerRadius::same(RADIUS);
        v.selection.bg_fill = ACCENT;
        v.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);
        v.hyperlink_color = ACCENT;
        v.extreme_bg_color = RAISED;
        v.faint_bg_color = SURFACE;
        let states = [
            (&mut v.widgets.noninteractive, SURFACE),
            (&mut v.widgets.inactive, RAISED),
            (&mut v.widgets.hovered, HOVER),
            (&mut v.widgets.active, HOVER),
            (&mut v.widgets.open, RAISED),
        ];
        for (widget, fill) in states {
            widget.bg_fill = fill;
            widget.weak_bg_fill = fill;
            widget.bg_stroke = Stroke::NONE;
            widget.corner_radius = CornerRadius::same(RADIUS);
            widget.fg_stroke = Stroke::new(1.0_f32, TEXT);
            widget.expansion = 0.0;
        }
        // 分隔线用「不可交互」那一档的边线。
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, LINE);
        v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
        v.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    });
}

/// 主要操作的按钮：强调色、白字。一个界面里最多一两个。
pub fn primary(text: impl Into<String>, size: f32) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text).size(size).strong().color(Color32::WHITE)).fill(ACCENT).corner_radius(RADIUS)
}

/// 次要操作：没有底色，只有字，悬停时才出现底色。
pub fn quiet(text: impl Into<String>) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text).color(MUTED)).frame_when_inactive(false).corner_radius(RADIUS)
}

/// 0RGB 像素（softbuffer 的格式）。
pub fn pack(c: Color32) -> u32 {
    ((c.r() as u32) << 16) | ((c.g() as u32) << 8) | c.b() as u32
}

/// egui 自带的字体没有中文：用系统里的中文字体，排在最前面。
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    match chinese_font() {
        Some((path, bytes)) => {
            log::debug!("界面字体：{}", path.display());
            let tweak = egui::FontTweak { y_offset_factor: centering_offset(&bytes), ..Default::default() };
            let data = FontData { font: Cow::Owned(bytes), index: 0, tweak };
            fonts.font_data.insert("chinese".into(), Arc::new(data));
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                fonts.families.entry(family).or_default().insert(0, "chinese".into());
            }
        }
        None => log::warn!("没找到中文字体，界面里的中文会显示成方框"),
    }
    ctx.set_fonts(fonts);
}

/// egui 的行高 = 字高 + 行距，字画在行的最上面：行距大的字体（冬青黑体、微软雅黑都是）字会偏上半个行距。
/// 往下挪这么多（以字号为单位），字就在行的正中。
fn centering_offset(bytes: &[u8]) -> f32 {
    use ab_glyph::Font;
    let Ok(font) = ab_glyph::FontRef::try_from_slice_and_index(bytes, 0) else { return 0.0 };
    let height = font.ascent_unscaled() - font.descent_unscaled();
    if height <= 0.0 {
        return 0.0;
    }
    (font.line_gap_unscaled() / height / 2.0).clamp(0.0, 0.4)
}

fn chinese_font() -> Option<(PathBuf, Vec<u8>)> {
    let candidates: Vec<PathBuf> = if cfg!(target_os = "macos") {
        ["Hiragino Sans GB.ttc", "STHeiti Medium.ttc", "STHeiti Light.ttc"]
            .iter()
            .map(|name| Path::new("/System/Library/Fonts").join(name))
            .collect()
    } else if cfg!(windows) {
        let windows = std::env::var_os("WINDIR").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        ["msyh.ttc", "msyhl.ttc", "Deng.ttf", "simhei.ttf", "simsun.ttc"]
            .iter()
            .map(|name| windows.join("Fonts").join(name))
            .collect()
    } else {
        Vec::new()
    };
    candidates.into_iter().find_map(|path| std::fs::read(&path).ok().map(|bytes| (path, bytes)))
}
