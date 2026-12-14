//! 把文件拖进窗口时画在安卓画面上的东西：拖着还没松手时整个画面盖一层提示（松开后会怎样），
//! 松手后画面下方正中一张卡片显示进度，做完了显示结果，过一会儿自己消失。
//!
//! 只画、不接收点击：鼠标照样点进安卓，装东西的时候不耽误用。

use std::sync::Arc;
use std::time::Duration;

use egui::text::{LayoutJob, TextWrapping};
use egui::{
    pos2, vec2, Align, Color32, FontId, Galley, Id, LayerId, Order, Painter, Pos2, Rect, Shape, Stroke, StrokeKind,
};

use crate::file_drop::{self, Hint, HintKind, Status};
use crate::ui::icons::{self, Icon};
use crate::ui::theme::{ACCENT, DANGER, LINE, MUTED, RADIUS_LARGE, RAISED, SURFACE, TEXT};

/// 卡片最宽多少点（窗口窄时跟着变窄）。
const CARD_WIDTH: f32 = 440.0;
const PAD: f32 = 16.0;
/// 卡片左边图标的圆底直径。
const BADGE: f32 = 36.0;
const BAR_HEIGHT: f32 = 6.0;

/// 拖着文件时的提示层：画面压暗，四周一圈虚线框，正中是图标和说明。
pub fn hint(ctx: &egui::Context, hint: &Hint, vp: Rect) {
    let painter = painter(ctx, "drop-hint", vp);
    let color = if hint.kind == HintKind::Refuse { DANGER } else { ACCENT };
    painter.rect_filled(vp, 0.0, Color32::from_rgba_premultiplied(0x08, 0x09, 0x0b, 0xd8));
    let margin = (vp.width().min(vp.height()) * 0.04).clamp(8.0, 24.0);
    let frame = vp.shrink(margin);
    painter.extend(Shape::dashed_line(
        &rounded_outline(frame, RADIUS_LARGE as f32 + 4.0),
        Stroke::new(2.0_f32, color),
        10.0,
        7.0,
    ));

    let icon = match hint.kind {
        HintKind::Install => Icon::Install,
        HintKind::File => Icon::File,
        HintKind::Refuse => Icon::Alert,
    };
    let width = (frame.width() - 48.0).max(80.0);
    let headline = layout(&painter, &hint.headline, 22.0, TEXT, width, 2, true);
    let detail =
        (!hint.detail.is_empty()).then(|| layout(&painter, &hint.detail, 14.0, MUTED, width.min(520.0), 3, true));
    let disc = 72.0;
    let height = disc + 20.0 + headline.size().y + detail.as_ref().map_or(0.0, |d| 8.0 + d.size().y);
    let x = frame.center().x;
    let mut y = frame.center().y - height / 2.0;
    let center = pos2(x, y + disc / 2.0);
    painter.circle_filled(center, disc / 2.0, color.gamma_multiply(0.16));
    icons::paint(&painter, icon, Rect::from_center_size(center, vec2(36.0, 36.0)), color);
    y += disc + 20.0;
    let headline_height = headline.size().y;
    painter.galley(pos2(x, y), headline, TEXT);
    if let Some(detail) = detail {
        painter.galley(pos2(x, y + headline_height + 8.0), detail, MUTED);
    }
}

/// 进度、结果卡片，在画面下方正中。`fade` 是不透明度（0 到 1，快消失时渐隐）。
pub fn card(ctx: &egui::Context, status: &Status, vp: Rect, fade: f32) {
    let mut painter = painter(ctx, "drop-card", vp);
    if fade < 1.0 {
        painter.multiply_opacity(fade);
        ctx.request_repaint();
    }
    let content = Content::of(status);
    let width = CARD_WIDTH.min(vp.width() - 32.0).max(200.0);
    let text_left = PAD + BADGE + 14.0;
    let text_width = width - text_left - PAD;

    let right = content.right.as_ref().map(|text| layout(&painter, text, 15.0, content.color, text_width, 1, false));
    let right_width = right.as_ref().map_or(0.0, |g| g.size().x + 12.0);
    let title = layout(&painter, &content.title, 15.0, TEXT, text_width - right_width, 1, false);
    let name = (!content.name.is_empty()).then(|| {
        let fitted = fit_middle(&painter, &content.name, 13.0, text_width);
        layout(&painter, &fitted, 13.0, MUTED, text_width, 1, false)
    });
    let note_color = if content.failed { TEXT } else { MUTED };
    let note =
        (!content.note.is_empty()).then(|| layout(&painter, &content.note, 13.0, note_color, text_width, 4, false));

    let mut height = title.size().y;
    height += name.as_ref().map_or(0.0, |g| 3.0 + g.size().y);
    height += if content.bar.is_some() { 10.0 + BAR_HEIGHT } else { 0.0 };
    height += note.as_ref().map_or(0.0, |g| 8.0 + g.size().y);
    let height = (height + PAD * 2.0).max(BADGE + PAD * 2.0);
    let margin = (vp.height() * 0.05).clamp(12.0, 32.0);
    let card = Rect::from_center_size(pos2(vp.center().x, vp.bottom() - margin - height / 2.0), vec2(width, height));
    painter.rect(card, RADIUS_LARGE, SURFACE, Stroke::new(1.0_f32, LINE), StrokeKind::Inside);

    let badge = pos2(card.left() + PAD + BADGE / 2.0, card.top() + PAD + BADGE / 2.0);
    painter.circle_filled(badge, BADGE / 2.0, content.color.gamma_multiply(0.16));
    icons::paint(&painter, content.icon, Rect::from_center_size(badge, vec2(20.0, 20.0)), content.color);

    let left = card.left() + text_left;
    let mut y = card.top() + PAD;
    let title_height = title.size().y;
    if let Some(right) = right {
        painter.galley(pos2(card.right() - PAD - right.size().x, y), right, content.color);
    }
    painter.galley(pos2(left, y), title, TEXT);
    y += title_height;
    if let Some(name) = name {
        y += 3.0;
        let h = name.size().y;
        painter.galley(pos2(left, y), name, MUTED);
        y += h;
    }
    if let Some(fraction) = content.bar {
        y += 10.0;
        let track = Rect::from_min_size(pos2(left, y), vec2(text_width, BAR_HEIGHT));
        bar(ctx, &painter, track, fraction, content.color);
        y += BAR_HEIGHT;
    }
    if let Some(note) = note {
        painter.galley(pos2(left, y + 8.0), note, note_color);
    }
}

/// 卡片上要写的东西。
struct Content {
    icon: Icon,
    color: Color32,
    failed: bool,
    title: String,
    /// 标题行最右边的字（百分比）。
    right: Option<String>,
    name: String,
    note: String,
    /// 进度条：`Some(Some(f))` 做了多少，`Some(None)` 说不准（来回走的一小段），`None` 不画。
    bar: Option<Option<f32>>,
}

impl Content {
    fn of(status: &Status) -> Content {
        match status {
            Status::Busy(b) => Content {
                icon: if b.package { Icon::Install } else { Icon::File },
                color: ACCENT,
                failed: false,
                title: b.doing.to_string(),
                right: b.fraction.map(|f| format!("{}%", file_drop::percent(f))),
                name: b.name.clone(),
                note: {
                    let size = match b.fraction {
                        Some(f) => format!(
                            "{} / {}",
                            file_drop::human_size((b.size as f64 * f.clamp(0.0, 1.0) as f64) as u64),
                            file_drop::human_size(b.size)
                        ),
                        None => file_drop::human_size(b.size),
                    };
                    if b.queued > 0 {
                        let q = b.queued;
                        t!(format!("{size} · 后面还有 {q} 个"), format!("{size} · {q} more queued"))
                    } else {
                        size
                    }
                },
                bar: Some(b.fraction),
            },
            Status::Done(d) => Content {
                icon: if d.ok { Icon::Check } else { Icon::Alert },
                color: if d.ok { ACCENT } else { DANGER },
                failed: !d.ok,
                title: d.headline.clone(),
                right: None,
                name: d.name.clone(),
                note: d.note.clone(),
                bar: None,
            },
        }
    }
}

fn bar(ctx: &egui::Context, painter: &Painter, track: Rect, fraction: Option<f32>, color: Color32) {
    let radius = BAR_HEIGHT / 2.0;
    painter.rect_filled(track, radius, RAISED);
    match fraction {
        Some(f) => {
            let filled = (track.width() * f.clamp(0.0, 1.0)).max(BAR_HEIGHT);
            painter.rect_filled(Rect::from_min_size(track.min, vec2(filled, BAR_HEIGHT)), radius, color);
        }
        None => {
            // 一小段从左到右循环地走，表示「在做，但说不准还要多久」。
            const PERIOD: f64 = 1.4;
            let phase = ((ctx.input(|i| i.time) / PERIOD + 0.35) % 1.0) as f32;
            let segment = track.width() * 0.3;
            let x = track.left() - segment + phase * (track.width() + segment);
            let moving = Rect::from_min_size(pos2(x, track.top()), vec2(segment, BAR_HEIGHT));
            painter.with_clip_rect(track.intersect(painter.clip_rect())).rect_filled(moving, radius, color);
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }
}

fn painter(ctx: &egui::Context, name: &'static str, vp: Rect) -> Painter {
    ctx.layer_painter(LayerId::new(Order::Foreground, Id::new(name))).with_clip_rect(vp)
}

/// 排一段字：最宽 `width`，最多 `rows` 行，放不下的地方用「…」截掉。`center` 时每行以横坐标 0 为中线。
fn layout(
    painter: &Painter,
    text: &str,
    size: f32,
    color: Color32,
    width: f32,
    rows: usize,
    center: bool,
) -> Arc<Galley> {
    let mut job = LayoutJob::simple(text.to_owned(), FontId::proportional(size), color, width);
    job.wrap =
        TextWrapping { max_width: width, max_rows: rows, break_anywhere: rows == 1, overflow_character: Some('…') };
    if center {
        job.halign = Align::Center;
    }
    painter.layout_job(job)
}

/// 一行放不下时从中间省略（按实际排出来的宽度），留住开头和扩展名。
fn fit_middle(painter: &Painter, text: &str, size: f32, width: f32) -> String {
    let font = FontId::proportional(size);
    let fits = |s: &str| painter.layout_no_wrap(s.to_owned(), font.clone(), Color32::WHITE).size().x <= width;
    if fits(text) {
        return text.to_string();
    }
    // 留多少个字放得下：二分。
    let (mut lo, mut hi) = (3, text.chars().count());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if fits(&file_drop::shorten(text, mid)) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    file_drop::shorten(text, lo)
}

/// 圆角矩形的轮廓（首尾相接的折线），给虚线框用。
fn rounded_outline(rect: Rect, radius: f32) -> Vec<Pos2> {
    let r = radius.min(rect.width() / 2.0).min(rect.height() / 2.0);
    let corners = [
        (pos2(rect.right() - r, rect.top() + r), -90.0f32),
        (pos2(rect.right() - r, rect.bottom() - r), 0.0),
        (pos2(rect.left() + r, rect.bottom() - r), 90.0),
        (pos2(rect.left() + r, rect.top() + r), 180.0),
    ];
    let mut points = Vec::with_capacity(4 * 9 + 1);
    for (center, start) in corners {
        for i in 0..=8 {
            let angle = (start + 90.0 * i as f32 / 8.0).to_radians();
            points.push(pos2(center.x + r * angle.cos(), center.y + r * angle.sin()));
        }
    }
    points.push(points[0]);
    points
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_drop::{Busy, Done};
    use crate::ui::{theme, Canvas};

    /// 几种样子都画一遍（不崩、不越界）。想看画出来的样子：
    /// `PEREGRINE_UI_PNG=<目录> cargo test -p peregrine-player drop_ui`，每种存成一张 PNG。
    #[test]
    fn every_state_draws() {
        let name = "com.HoYoverse.Nap_3.4.0-388_1arch_3feat_549912ee8b8e8f5e283fdb3bbd4d2871_apkmirror.com.apkm";
        let busy = |doing, fraction, queued| {
            Status::Busy(Busy { doing, package: true, name: name.into(), size: 513_524_906, fraction, queued })
        };
        let hints = [
            (
                "hint-install",
                Hint {
                    kind: HintKind::Install,
                    headline: "松开鼠标安装".into(),
                    detail: format!("{} · 489.7 MiB", file_drop::shorten(name, 48)),
                },
            ),
            (
                "hint-refuse",
                Hint {
                    kind: HintKind::Refuse,
                    headline: "不支持拖入文件夹，请拖文件".into(),
                    detail: "Downloads".into(),
                },
            ),
        ];
        let cards = [
            ("card-progress", busy("正在安装", Some(0.76), 2)),
            ("card-finishing", busy("正在完成安装", None, 0)),
            (
                "card-done",
                Status::Done(Done {
                    ok: true,
                    headline: "已安装".into(),
                    name: name.into(),
                    note: "用时 6.0 秒".into(),
                }),
            ),
            (
                "card-failed",
                Status::Done(Done {
                    ok: false,
                    headline: "没装上".into(),
                    name: "old-game.apk".into(),
                    note: "这个应用没有 64 位 ARM 的版本（只有 32 位或 x86 的），这个安卓镜像跑不了".into(),
                }),
            ),
        ];
        let out = std::env::var_os("PEREGRINE_UI_PNG").map(std::path::PathBuf::from);
        let size = egui::vec2(960.0, 540.0);
        let ppp = 2.0;
        let (w, h) = ((size.x * ppp) as usize, (size.y * ppp) as usize);
        let vp = Rect::from_min_size(egui::Pos2::ZERO, size);
        let draw = |file: &str, ui: &dyn Fn(&egui::Context)| {
            let mut canvas = Canvas::new();
            let mut frame = vec![0u32; w * h];
            for _ in 0..3 {
                canvas.run_headless(size, ppp, ui);
                frame.fill(theme::pack(Color32::from_rgb(0x3a, 0x4a, 0x63)));
                canvas.paint(&mut frame, w, h);
            }
            if let Some(dir) = &out {
                crate::ui::save_png(&frame, w, h, &dir.join(format!("{file}.png"))).unwrap();
            }
        };
        for (file, h) in &hints {
            draw(file, &|ctx| hint(ctx, h, vp));
        }
        for (file, status) in &cards {
            draw(file, &|ctx| card(ctx, status, vp, 1.0));
        }
    }
}
