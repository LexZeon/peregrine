//! 画 Peregrine 的软件图标：深蓝到青色的圆角方块上，一只游隼（peregrine falcon）的侧脸——
//! 深色的头罩、眼睛下面那道「泪痕」、黄色的眼圈和蜡膜，是游隼最好认的地方。
//!
//! 全部是矢量，每个尺寸单独画（小尺寸不是从大图缩下来的，边缘更清楚）。
//!
//! ```text
//! cargo run --release --manifest-path tools/make-icon/Cargo.toml -- assets/icon
//! iconutil -c icns assets/icon/Peregrine.iconset -o assets/icon/Peregrine.icns   # macOS 上
//! ```

use std::path::Path;

use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, Path as SkPath, PathBuilder, Pixmap, Point, Rect, SpreadMode,
    Transform,
};

/// 图案在 100×100 的方块里画，再缩放到目标尺寸。
const UNIT: f32 = 100.0;

#[derive(Clone, Copy)]
enum Style {
    /// macOS：图案占 1024 里的 824，四周留空，带一点投影（系统图标都这样）。
    Mac,
    /// Windows：几乎铺满，不带投影。
    Windows,
}

fn color(hex: u32, alpha: u8) -> Color {
    Color::from_rgba8((hex >> 16) as u8, (hex >> 8) as u8, hex as u8, alpha)
}

fn solid(hex: u32) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color(color(hex, 255));
    paint.anti_alias = true;
    paint
}

/// 圆角方块（圆角 22.5%，接近 macOS 的「超椭圆」）。
fn rounded_square(x: f32, y: f32, size: f32) -> SkPath {
    let r = size * 0.225;
    // 圆角用三次贝塞尔近似；0.5523 是圆的近似系数，取大一些让角更「方圆」。
    let k = r * 0.62;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + size - r, y);
    pb.cubic_to(x + size - r + k, y, x + size, y + r - k, x + size, y + r);
    pb.line_to(x + size, y + size - r);
    pb.cubic_to(x + size, y + size - r + k, x + size - r + k, y + size, x + size - r, y + size);
    pb.line_to(x + r, y + size);
    pb.cubic_to(x + r - k, y + size, x, y + size - r + k, x, y + size - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish().unwrap()
}

fn circle(cx: f32, cy: f32, r: f32) -> SkPath {
    PathBuilder::from_circle(cx, cy, r).unwrap()
}

/// 用一串 `('M'|'L'|'C'|'Z', 坐标…)` 拼路径，坐标在 100×100 里。
fn path(commands: &[(char, &[f32])]) -> SkPath {
    let mut pb = PathBuilder::new();
    for (op, p) in commands {
        match op {
            'M' => pb.move_to(p[0], p[1]),
            'L' => pb.line_to(p[0], p[1]),
            'Q' => pb.quad_to(p[0], p[1], p[2], p[3]),
            'C' => pb.cubic_to(p[0], p[1], p[2], p[3], p[4], p[5]),
            'Z' => pb.close(),
            _ => unreachable!(),
        }
    }
    pb.finish().unwrap()
}

fn draw(size: u32, style: Style) -> Pixmap {
    let mut pixmap = Pixmap::new(size, size).unwrap();
    let s = size as f32;
    let (inset, art) = match style {
        Style::Mac => (s * 100.0 / 1024.0, s * 824.0 / 1024.0),
        Style::Windows => (s * 0.03, s * 0.94),
    };
    let to_art = Transform::from_scale(art / UNIT, art / UNIT).post_translate(inset, inset);
    let tile = rounded_square(0.0, 0.0, UNIT);

    if let Style::Mac = style {
        // 投影：往下偏一点、半透明的同形状。
        let mut shadow = Paint::default();
        shadow.set_color(color(0x000000, 70));
        shadow.anti_alias = true;
        let offset = to_art.pre_translate(0.0, 1.4);
        pixmap.fill_path(&tile, &shadow, FillRule::Winding, offset, None);
    }

    // 底色：左上深蓝到右下青色。
    let mut background = Paint::default();
    background.anti_alias = true;
    background.shader = LinearGradient::new(
        Point::from_xy(0.0, 0.0),
        Point::from_xy(UNIT, UNIT),
        vec![
            GradientStop::new(0.0, color(0x0f2547, 255)),
            GradientStop::new(0.55, color(0x0d5a73, 255)),
            GradientStop::new(1.0, color(0x14a89c, 255)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    )
    .unwrap();
    pixmap.fill_path(&tile, &background, FillRule::Winding, to_art, None);

    // 后面的图案都裁在方块里（脖子从下边伸出去）。
    let mut mask = tiny_skia::Mask::new(size, size).unwrap();
    mask.fill_path(&tile, FillRule::Winding, true, to_art);

    // 脖子和头：浅色。
    let head = path(&[
        ('M', &[20.0, 104.0]),
        ('C', &[20.0, 78.0, 26.0, 52.0, 42.0, 38.0]),
        ('C', &[54.0, 27.0, 70.0, 24.0, 80.0, 31.0]),
        ('C', &[84.0, 34.0, 86.0, 38.0, 86.5, 43.0]),
        ('L', &[80.0, 52.0]),
        ('C', &[76.0, 60.0, 74.0, 76.0, 77.0, 104.0]),
        ('Z', &[]),
    ]);
    pixmap.fill_path(&head, &solid(0xeef3f7), FillRule::Winding, to_art, Some(&mask));

    // 头罩和眼下的「泪痕」：深色。
    let hood = path(&[
        ('M', &[24.0, 74.0]),
        ('C', &[27.0, 52.0, 38.0, 36.0, 54.0, 29.0]),
        ('C', &[66.0, 24.0, 77.0, 26.0, 83.0, 33.0]),
        ('C', &[80.0, 38.0, 76.0, 43.0, 71.0, 46.0]),
        ('C', &[66.0, 50.0, 64.0, 57.0, 65.5, 68.0]),
        ('C', &[66.0, 73.0, 60.0, 75.0, 57.0, 70.0]),
        ('C', &[54.0, 64.0, 53.0, 56.0, 49.0, 53.0]),
        ('C', &[42.0, 55.0, 32.0, 64.0, 24.0, 74.0]),
        ('Z', &[]),
    ]);
    pixmap.fill_path(&hood, &solid(0x16212f), FillRule::Winding, to_art, Some(&mask));

    // 喙：深灰蓝，尖端往下勾。
    let beak = path(&[
        ('M', &[81.0, 33.5]),
        ('C', &[88.5, 33.0, 94.5, 38.0, 95.0, 46.0]),
        ('C', &[95.2, 50.0, 93.5, 53.5, 91.0, 55.0]),
        ('C', &[91.0, 51.0, 89.0, 48.0, 85.5, 47.0]),
        ('L', &[79.5, 48.0]),
        ('Z', &[]),
    ]);
    pixmap.fill_path(&beak, &solid(0x2b3a4c), FillRule::Winding, to_art, Some(&mask));
    // 蜡膜：喙根上的黄色。
    let cere = path(&[
        ('M', &[79.0, 32.5]),
        ('C', &[82.5, 32.0, 85.5, 34.0, 86.0, 38.0]),
        ('L', &[85.0, 42.5]),
        ('C', &[82.5, 42.0, 80.5, 41.0, 79.0, 39.5]),
        ('Z', &[]),
    ]);
    pixmap.fill_path(&cere, &solid(0xffc93c), FillRule::Winding, to_art, Some(&mask));

    // 眼睛：黄眼圈、深色眼珠、一点高光。
    pixmap.fill_path(&circle(71.0, 37.5, 6.2), &solid(0xffc93c), FillRule::Winding, to_art, Some(&mask));
    pixmap.fill_path(&circle(71.0, 37.5, 4.3), &solid(0x0b1320), FillRule::Winding, to_art, Some(&mask));
    pixmap.fill_path(&circle(72.6, 35.9, 1.35), &solid(0xffffff), FillRule::Winding, to_art, Some(&mask));
    pixmap
}

/// ICO 文件：每个尺寸一张 PNG（Windows Vista 起支持），256 像素的宽高按规定写 0。
fn write_ico(path: &Path, images: &[(u32, Vec<u8>)]) -> std::io::Result<()> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 1, 0]);
    out.extend_from_slice(&(images.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * images.len() as u32;
    for (size, png) in images {
        let side = if *size >= 256 { 0 } else { *size as u8 };
        out.extend_from_slice(&[side, side, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for (_, png) in images {
        out.extend_from_slice(png);
    }
    std::fs::write(path, out)
}

fn main() {
    let out = std::env::args().nth(1).unwrap_or_else(|| "assets/icon".into());
    let out = Path::new(&out);
    let iconset = out.join("Peregrine.iconset");
    std::fs::create_dir_all(&iconset).unwrap();

    // macOS：iconutil 要的文件名和尺寸。
    for (name, size) in [
        ("icon_16x16", 16),
        ("icon_16x16@2x", 32),
        ("icon_32x32", 32),
        ("icon_32x32@2x", 64),
        ("icon_128x128", 128),
        ("icon_128x128@2x", 256),
        ("icon_256x256", 256),
        ("icon_256x256@2x", 512),
        ("icon_512x512", 512),
        ("icon_512x512@2x", 1024),
    ] {
        draw(size, Style::Mac).save_png(iconset.join(format!("{name}.png"))).unwrap();
    }
    draw(1024, Style::Mac).save_png(out.join("peregrine.png")).unwrap();

    // Windows：.ico 和运行时的窗口图标。
    let images: Vec<(u32, Vec<u8>)> = [16, 20, 24, 32, 40, 48, 64, 128, 256]
        .iter()
        .map(|&n| (n, draw(n, Style::Windows).encode_png().unwrap()))
        .collect();
    write_ico(&out.join("peregrine.ico"), &images).unwrap();
    draw(64, Style::Windows).save_png(out.join("window-64.png")).unwrap();
    // 预览：在浅色和深色底上看小尺寸。
    let mut preview = Pixmap::new(560, 140).unwrap();
    preview.fill_rect(Rect::from_xywh(0.0, 0.0, 280.0, 140.0).unwrap(), &solid(0xf4f5f7), Transform::identity(), None);
    preview.fill_rect(
        Rect::from_xywh(280.0, 0.0, 280.0, 140.0).unwrap(),
        &solid(0x1e1e1e),
        Transform::identity(),
        None,
    );
    for left in [10, 290] {
        let mut x = left;
        for n in [16u32, 32, 48, 96] {
            let icon = draw(n, Style::Windows);
            let paint = tiny_skia::PixmapPaint::default();
            preview.draw_pixmap(x, 70 - n as i32 / 2, icon.as_ref(), &paint, Transform::identity(), None);
            x += n as i32 + 14;
        }
    }
    preview.save_png(out.join("preview.png")).unwrap();
    println!("写好了 {}", out.display());
}
