//! 「文件」面板：盖在安卓画面上的一张卡片，列出安卓里的文件（见 `files.rs`）。
//!
//! 每行可以拖出窗口（macOS），也可以点「存到下载」。点卡片外面、按 Esc、点「关闭」都是关上。

use std::time::{SystemTime, UNIX_EPOCH};

use egui::{pos2, vec2, Align, Align2, Color32, CornerRadius, FontId, Id, Layout, Order, Rect, RichText, Sense};

use crate::file_drop::human_size;
use crate::files::{Entry, Kind};
use crate::ui::icons::{self, Icon};
use crate::ui::theme::{self, ACCENT, DANGER, HOVER, LINE, MUTED, RADIUS_LARGE, SCRIM, SURFACE, TEXT};

const ROW: f32 = 50.0;

/// 面板上点出来、要窗口去做的事。
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Close,
    Refresh,
    Save(Entry),
    /// 按住这一行开始拖了：窗口在下一次鼠标挪动时交给系统的拖放（那时手上才有系统的拖动事件）。
    DragOut(Entry),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Only(Kind),
}

pub struct Panel {
    /// `None` 是还在读。
    entries: Option<Result<Vec<Entry>, String>>,
    filter: Filter,
    /// 能不能往外拖（macOS）。
    can_drag: bool,
}

impl Panel {
    pub fn new(can_drag: bool) -> Panel {
        Panel { entries: None, filter: Filter::All, can_drag }
    }

    pub fn loading(&mut self) {
        self.entries = None;
    }

    pub fn loaded(&mut self, entries: Result<Vec<Entry>, String>) {
        self.entries = Some(entries);
    }

    pub fn ui(&mut self, ctx: &egui::Context, vp: Rect) -> Option<Action> {
        let mut action = None;
        // 压暗整个画面；点在卡片外面就关上。
        egui::Area::new(Id::new("files-scrim")).fixed_pos(vp.min).order(Order::Middle).show(ctx, |ui| {
            let response = ui.allocate_rect(vp, Sense::click());
            ui.painter().rect_filled(vp, 0.0, SCRIM);
            if response.clicked() {
                action = Some(Action::Close);
            }
        });

        let width = (vp.width() - 32.0).clamp(240.0, 560.0);
        let height = (vp.height() - 32.0).clamp(200.0, 720.0);
        let rect = Rect::from_center_size(vp.center(), vec2(width, height));
        egui::Area::new(Id::new("files-card")).fixed_pos(rect.min).order(Order::Foreground).show(ctx, |ui| {
            ui.painter().rect_filled(rect, CornerRadius::same(RADIUS_LARGE), SURFACE);
            ui.painter().rect_stroke(rect, CornerRadius::same(RADIUS_LARGE), (1.0, LINE), egui::StrokeKind::Inside);
            // 卡片本身吃掉点击，免得穿到下面的「点外面关上」。
            ui.allocate_rect(rect, Sense::click());
            let inner = rect.shrink(18.0);
            ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                ui.set_width(inner.width());
                if let Some(a) = self.contents(ui, inner.width()) {
                    action = Some(a);
                }
            });
        });
        action
    }

    fn contents(&mut self, ui: &mut egui::Ui, width: f32) -> Option<Action> {
        let mut action = None;
        ui.horizontal(|ui| {
            ui.label(RichText::new(t!("安卓里的文件", "Files on Android")).size(17.0).strong().color(TEXT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(theme::quiet(t!("关闭", "Close"))).clicked() {
                    action = Some(Action::Close);
                }
                if ui.add(theme::quiet(t!("刷新", "Refresh"))).clicked() {
                    action = Some(Action::Refresh);
                }
            });
        });
        let hint = if self.can_drag {
            t!(
                "拖到访达或桌面就存到那里；也可以点「存到下载」",
                "Drag a file to Finder or the desktop to save it there, or click Save to Downloads"
            )
        } else {
            t!("点「存到下载」存进电脑的「下载」文件夹", "Click Save to Downloads to copy a file to this computer")
        };
        ui.label(RichText::new(hint).size(12.0).color(MUTED));
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            for (filter, label) in [
                (Filter::All, t!("全部", "All")),
                (Filter::Only(Kind::Image), t!("图片", "Images")),
                (Filter::Only(Kind::Video), t!("视频", "Videos")),
                (Filter::Only(Kind::Audio), t!("音频", "Audio")),
                (Filter::Only(Kind::Other), t!("其他", "Other")),
            ] {
                if ui.selectable_label(self.filter == filter, label).clicked() {
                    self.filter = filter;
                }
            }
        });
        ui.add_space(6.0);

        let entries = match &self.entries {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new(t!("正在读安卓里的文件…", "Reading files on Android…")).color(MUTED));
                });
                return action;
            }
            Some(Err(e)) => {
                ui.label(
                    RichText::new(t!(format!("读不到安卓里的文件：{e}"), format!("Couldn't read files on Android: {e}")))
                        .color(DANGER),
                );
                return action;
            }
            Some(Ok(entries)) => entries,
        };
        let shown: Vec<&Entry> =
            entries.iter().filter(|e| self.filter == Filter::All || self.filter == Filter::Only(e.kind())).collect();
        if shown.is_empty() {
            let text = if entries.is_empty() {
                t!(
                    "下载、相机、图片、视频、音乐、文档、录音这几个目录里还没有文件",
                    "No files yet in Download, DCIM, Pictures, Movies, Music, Documents or Recordings"
                )
            } else {
                t!("没有这一类的文件", "No files of this kind")
            };
            ui.label(RichText::new(text).color(MUTED));
            return action;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, ROW, shown.len(), |ui, range| {
            for entry in &shown[range] {
                if let Some(a) = row(ui, entry, width, now, self.can_drag) {
                    action = Some(a);
                }
            }
        });
        action
    }
}

/// 不开窗口，把面板画成 PNG（测试、文档用）：画在 1280×720 的「画面」上。
pub fn render_png(entries: Result<Vec<Entry>, String>, out: &std::path::Path, pixels_per_point: f32) -> anyhow::Result<()> {
    let mut canvas = crate::ui::Canvas::new();
    let mut panel = Panel::new(cfg!(target_os = "macos"));
    panel.loaded(entries);
    let size = vec2(1280.0, 720.0);
    let (width, height) = ((size.x * pixels_per_point) as usize, (size.y * pixels_per_point) as usize);
    let mut frame = vec![0u32; width * height];
    for _ in 0..3 {
        canvas.run_headless(size, pixels_per_point, |ctx| {
            panel.ui(ctx, Rect::from_min_size(pos2(0.0, 0.0), size));
        });
        frame.fill(theme::pack(Color32::from_rgb(0x30, 0x50, 0x70)));
        canvas.paint(&mut frame, width, height);
    }
    crate::ui::save_png(&frame, width, height, out)
}

/// 一行：图标、名字、「图片 · 1.2 MiB · 3 分钟前」、右边「存到下载」。
fn row(ui: &mut egui::Ui, entry: &Entry, width: f32, now: u64, can_drag: bool) -> Option<Action> {
    let sense = if can_drag { Sense::click_and_drag() } else { Sense::click() };
    let (rect, response) = ui.allocate_exact_size(vec2(width, ROW), sense);
    let mut action = None;
    if can_drag && response.drag_started() {
        action = Some(Action::DragOut(entry.clone()));
    }
    let painter = ui.painter_at(rect);
    if response.hovered() || response.dragged() {
        painter.rect_filled(rect, CornerRadius::same(8), HOVER);
    }
    let icon = match entry.kind() {
        Kind::Image => Icon::Image,
        Kind::Video => Icon::Video,
        Kind::Audio => Icon::Audio,
        Kind::Other => Icon::File,
    };
    let badge = Rect::from_center_size(pos2(rect.left() + 22.0, rect.center().y), vec2(22.0, 22.0));
    icons::paint(&painter, icon, badge, ACCENT);

    let button_width = 96.0;
    let text_left = rect.left() + 44.0;
    let text_width = (rect.right() - button_width - 12.0 - text_left).max(40.0);
    let name = fit(ui, &entry.name, 14.0, text_width);
    painter.text(pos2(text_left, rect.top() + 16.0), Align2::LEFT_CENTER, name, FontId::proportional(14.0), TEXT);
    let detail = [entry.place().to_string(), human_size(entry.size), ago(entry.mtime, now)]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    painter.text(pos2(text_left, rect.top() + 35.0), Align2::LEFT_CENTER, detail, FontId::proportional(12.0), MUTED);

    let button = Rect::from_center_size(pos2(rect.right() - button_width / 2.0 - 6.0, rect.center().y), vec2(button_width, 28.0));
    let save = egui::Button::new(RichText::new(t!("存到下载", "Save")).size(12.0).color(TEXT))
        .fill(Color32::from_rgb(0x23, 0x27, 0x2f))
        .corner_radius(6);
    if ui.put(button, save).on_hover_text(t!("存进电脑的「下载」文件夹", "Save to the Downloads folder")).clicked() {
        action = Some(Action::Save(entry.clone()));
    }
    if response.hovered() && can_drag {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }
    action
}

/// 一行放不下时中间换成省略号（两头都留着：开头认得出是什么，结尾有扩展名）。
fn fit(ui: &egui::Ui, text: &str, size: f32, width: f32) -> String {
    let measure = |s: &str| {
        ui.painter().layout_no_wrap(s.to_string(), FontId::proportional(size), Color32::WHITE).size().x
    };
    if measure(text) <= width {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut keep = chars.len();
    while keep > 4 {
        keep -= 1;
        let head = keep / 2;
        let tail = keep - head;
        let candidate: String =
            chars[..head].iter().chain(std::iter::once(&'…')).chain(chars[chars.len() - tail..].iter()).collect();
        if measure(&candidate) <= width {
            return candidate;
        }
    }
    chars.iter().take(4).collect::<String>() + "…"
}

/// 「刚才」「5 分钟前」「3 小时前」「昨天」「12 天前」，再早的写日期。
pub fn ago(mtime: u64, now: u64) -> String {
    let secs = now.saturating_sub(mtime);
    let (minute, hour, day) = (60, 3600, 86400);
    match secs {
        s if s < minute => t!("刚才", "just now").into(),
        s if s < hour => t!(format!("{} 分钟前", s / minute), format!("{} min ago", s / minute)),
        s if s < day => t!(format!("{} 小时前", s / hour), format!("{} h ago", s / hour)),
        s if s < 2 * day => t!("昨天", "yesterday").into(),
        s if s < 30 * day => t!(format!("{} 天前", s / day), format!("{} days ago", s / day)),
        _ => {
            // 只要年月日，不为这一处引入日期库：按 UTC 算，差几个小时没关系。
            let (y, m, d) = civil_from_days((mtime / day) as i64);
            format!("{y}-{m:02}-{d:02}")
        }
    }
}

/// 从 1970-01-01 起的天数换成公历年月日（Howard Hinnant 的算法）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_read_naturally() {
        let now = 1_797_623_750;
        assert_eq!(ago(now - 5, now), "刚才");
        assert_eq!(ago(now - 600, now), "10 分钟前");
        assert_eq!(ago(now - 7200, now), "2 小时前");
        assert_eq!(ago(now - 90_000, now), "昨天");
        assert_eq!(ago(now - 5 * 86_400, now), "5 天前");
        assert_eq!(ago(0, now), "1970-01-01");
        assert_eq!(ago(1_700_000_000, now), "2023-11-14");
        // 文件的时间在将来（安卓的钟和电脑差一点）也不出怪数。
        assert_eq!(ago(now + 100, now), "刚才");
    }
}
