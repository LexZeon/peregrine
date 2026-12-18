//! 线条图标：直接用 egui 的画笔按 24×24 的网格画，不依赖图标字体，任何缩放下都清楚，三个平台一模一样。

use egui::epaint::QuadraticBezierShape;
use egui::{pos2, Color32, Painter, Pos2, Rect, Shape, Stroke, StrokeKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Keyboard,
    Eye,
    Back,
    Home,
    Recents,
    Apps,
    Camera,
    Fullscreen,
    Power,
    Trash,
    Gamepad,
    /// 往下的箭头落进托盘：安装。
    Install,
    /// 折了角的纸：普通文件。
    File,
    Check,
    /// 圆圈里一个感叹号：出错了、做不了。
    Alert,
    /// 文件夹：安卓里的文件。
    Folder,
    /// 山和太阳：图片。
    Image,
    /// 播放三角：视频。
    Video,
    /// 音符：音频。
    Audio,
    /// 横着的手机外面绕一圈箭头：转屏。
    Rotate,
    /// 圆圈里一个实心圆点：录屏。
    Record,
    /// 地图上的大头针：定位。
    Pin,
}

/// 在 `rect` 里画一个图标（按短边缩放、居中）。
pub fn paint(painter: &Painter, icon: Icon, rect: Rect, color: Color32) {
    let s = rect.width().min(rect.height()) / 24.0;
    let c = rect.center();
    let p = |x: f32, y: f32| pos2(c.x + (x - 12.0) * s, c.y + (y - 12.0) * s);
    let stroke = Stroke::new(1.6 * s, color);
    let line = |points: Vec<Pos2>| Shape::line(points, stroke);
    let rounded = |a: Pos2, b: Pos2, r: f32| {
        painter.rect_stroke(Rect::from_two_pos(a, b), r * s, stroke, StrokeKind::Middle);
    };
    match icon {
        Icon::Keyboard => {
            rounded(p(2.5, 6.0), p(21.5, 18.0), 2.5);
            for (y, xs) in [(9.5, &[6.5, 10.0, 13.5, 17.0][..]), (12.5, &[8.0, 11.5, 15.0][..])] {
                for &x in xs {
                    painter.circle_filled(p(x, y), 0.9 * s, color);
                }
            }
            painter.add(line(vec![p(8.5, 15.3), p(15.5, 15.3)]));
        }
        Icon::Eye => {
            for control in [p(12.0, 3.5), p(12.0, 20.5)] {
                painter.add(QuadraticBezierShape::from_points_stroke(
                    [p(2.5, 12.0), control, p(21.5, 12.0)],
                    false,
                    Color32::TRANSPARENT,
                    stroke,
                ));
            }
            painter.circle_stroke(p(12.0, 12.0), 3.0 * s, stroke);
        }
        Icon::Back => {
            painter.add(line(vec![p(14.5, 5.5), p(8.0, 12.0), p(14.5, 18.5)]));
        }
        Icon::Home => {
            painter.circle_stroke(p(12.0, 12.0), 7.0 * s, stroke);
        }
        Icon::Recents => rounded(p(6.0, 6.0), p(18.0, 18.0), 2.0),
        Icon::Apps => {
            for (x, y) in [(4.5, 4.5), (13.5, 4.5), (4.5, 13.5), (13.5, 13.5)] {
                rounded(p(x, y), p(x + 6.0, y + 6.0), 1.5);
            }
        }
        Icon::Camera => {
            rounded(p(3.0, 7.5), p(21.0, 19.0), 2.5);
            painter.circle_stroke(p(12.0, 13.2), 3.6 * s, stroke);
            painter.add(line(vec![p(8.5, 7.5), p(10.0, 5.0), p(14.0, 5.0), p(15.5, 7.5)]));
        }
        Icon::Fullscreen => {
            for corner in [
                [p(4.0, 9.0), p(4.0, 4.0), p(9.0, 4.0)],
                [p(15.0, 4.0), p(20.0, 4.0), p(20.0, 9.0)],
                [p(20.0, 15.0), p(20.0, 20.0), p(15.0, 20.0)],
                [p(9.0, 20.0), p(4.0, 20.0), p(4.0, 15.0)],
            ] {
                painter.add(line(corner.to_vec()));
            }
        }
        Icon::Power => {
            // 圆圈在顶上开个口，竖线从口里伸出来。
            let (center, r) = (p(12.0, 13.0), 7.5 * s);
            let arc: Vec<Pos2> = (0..=40)
                .map(|i| {
                    let a = (-60.0f32 + 300.0 * i as f32 / 40.0 - 90.0).to_radians();
                    pos2(center.x + r * a.cos(), center.y + r * a.sin())
                })
                .collect();
            painter.add(line(arc));
            painter.add(line(vec![p(12.0, 3.0), p(12.0, 11.0)]));
        }
        Icon::Trash => {
            painter.add(line(vec![p(4.0, 6.5), p(20.0, 6.5)]));
            painter.add(line(vec![p(9.5, 6.5), p(9.5, 4.0), p(14.5, 4.0), p(14.5, 6.5)]));
            painter.add(line(vec![p(6.0, 6.5), p(7.0, 20.0), p(17.0, 20.0), p(18.0, 6.5)]));
        }
        Icon::Gamepad => {
            rounded(p(2.5, 7.0), p(21.5, 17.5), 5.0);
            painter.add(line(vec![p(7.5, 10.0), p(7.5, 14.5)]));
            painter.add(line(vec![p(5.25, 12.25), p(9.75, 12.25)]));
            painter.circle_filled(p(15.5, 11.0), 1.1 * s, color);
            painter.circle_filled(p(18.0, 13.5), 1.1 * s, color);
        }
        Icon::Install => {
            painter.add(line(vec![p(12.0, 3.5), p(12.0, 14.5)]));
            painter.add(line(vec![p(7.5, 10.0), p(12.0, 14.5), p(16.5, 10.0)]));
            painter.add(line(vec![p(4.0, 14.5), p(4.0, 19.5), p(20.0, 19.5), p(20.0, 14.5)]));
        }
        Icon::File => {
            painter.add(line(vec![p(14.0, 3.0), p(6.0, 3.0), p(6.0, 21.0), p(18.0, 21.0), p(18.0, 7.0), p(14.0, 3.0)]));
            painter.add(line(vec![p(14.0, 3.0), p(14.0, 7.0), p(18.0, 7.0)]));
        }
        Icon::Check => {
            painter.add(line(vec![p(5.0, 12.5), p(10.0, 17.5), p(19.0, 7.0)]));
        }
        Icon::Alert => {
            painter.circle_stroke(p(12.0, 12.0), 9.0 * s, stroke);
            painter.add(line(vec![p(12.0, 7.5), p(12.0, 13.0)]));
            painter.circle_filled(p(12.0, 16.3), 1.1 * s, color);
        }
        Icon::Rotate => {
            rounded(p(8.0, 4.5), p(16.0, 19.5), 1.8);
            // 从左上绕到右下的弧，末端一个箭头。
            let arc: Vec<Pos2> = (0..=16)
                .map(|i| {
                    let a = (200.0 + i as f32 * 10.0).to_radians();
                    p(12.0 + 10.0 * a.cos(), 12.0 + 10.0 * a.sin())
                })
                .collect();
            let end = arc[arc.len() - 1];
            painter.add(line(arc));
            painter.add(line(vec![pos2(end.x - 3.2 * s, end.y - 0.6 * s), end, pos2(end.x - 0.2 * s, end.y - 3.4 * s)]));
        }
        Icon::Folder => {
            painter.add(line(vec![
                p(3.0, 6.5),
                p(3.0, 19.0),
                p(21.0, 19.0),
                p(21.0, 8.5),
                p(11.5, 8.5),
                p(9.5, 5.5),
                p(3.0, 5.5),
                p(3.0, 6.5),
            ]));
            painter.add(line(vec![p(3.0, 11.0), p(21.0, 11.0)]));
        }
        Icon::Image => {
            rounded(p(3.0, 5.0), p(21.0, 19.0), 2.0);
            painter.circle_stroke(p(15.5, 9.5), 1.6 * s, stroke);
            painter.add(line(vec![p(3.5, 17.0), p(9.0, 11.5), p(13.0, 15.5), p(15.5, 13.0), p(20.5, 17.5)]));
        }
        Icon::Video => {
            rounded(p(3.0, 5.0), p(21.0, 19.0), 2.0);
            painter.add(Shape::convex_polygon(vec![p(10.0, 8.5), p(16.0, 12.0), p(10.0, 15.5)], color, Stroke::NONE));
        }
        Icon::Pin => {
            // 上面是圆、下面收成尖：两段弧接到底下的尖上。
            let (cx, cy, r) = (12.0, 9.5, 6.0);
            let mut points = Vec::new();
            for i in 0..=24 {
                // 从左下 (约 215°) 绕过顶部到右下 (约 -35°)。
                let a = (215.0 - i as f32 * 250.0 / 24.0).to_radians();
                points.push(p(cx + r * a.cos(), cy - r * a.sin()));
            }
            points.push(p(12.0, 21.0));
            points.push(points[0]);
            painter.add(line(points));
            painter.circle_stroke(p(12.0, 9.5), 2.2 * s, stroke);
        }
        Icon::Record => {
            painter.circle_stroke(p(12.0, 12.0), 8.5 * s, stroke);
            painter.circle_filled(p(12.0, 12.0), 4.2 * s, color);
        }
        Icon::Audio => {
            painter.add(line(vec![p(9.0, 17.0), p(9.0, 5.0), p(19.0, 3.5), p(19.0, 15.5)]));
            painter.circle_stroke(p(6.8, 17.2), 2.3 * s, stroke);
            painter.circle_stroke(p(16.8, 15.7), 2.3 * s, stroke);
        }
    }
}
