//! 把 egui 的三角形网格画进一块 0RGB 像素缓冲区（softbuffer 的格式）。
//!
//! 启动器只有一页表单，有输入才重画，在 CPU 上画就够快，换来不依赖任何显卡接口：Mac、Windows x64 和
//! ARM64 上画出来一模一样，也能不开窗口直接画成 PNG（测试和文档用）。
//! 颜色按 egui 的约定：顶点色和纹理都是预乘 alpha 的 sRGB，直接在 gamma 空间里混合。

use std::collections::HashMap;

use egui::epaint::{ClippedPrimitive, ImageData, Primitive, TextureId, Vertex};
use egui::{Color32, TextureFilter, TexturesDelta};

struct Texture {
    width: usize,
    height: usize,
    pixels: Vec<Color32>,
    linear: bool,
}

impl Texture {
    /// 取纹理颜色（预乘，0..1）。`linear` 时双线性插值，和 GPU 上 egui 的默认采样一样。
    fn sample(&self, u: f32, v: f32) -> [f32; 4] {
        let texel = |x: usize, y: usize| self.pixels[y * self.width + x].to_array();
        if !self.linear {
            let x = ((u * self.width as f32) as usize).min(self.width - 1);
            let y = ((v * self.height as f32) as usize).min(self.height - 1);
            return texel(x, y).map(|c| c as f32 / 255.0);
        }
        let fx = (u * self.width as f32 - 0.5).clamp(0.0, (self.width - 1) as f32);
        let fy = (v * self.height as f32 - 0.5).clamp(0.0, (self.height - 1) as f32);
        let (x0, y0) = (fx as usize, fy as usize);
        let (x1, y1) = ((x0 + 1).min(self.width - 1), (y0 + 1).min(self.height - 1));
        let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
        let (a, b, c, d) = (texel(x0, y0), texel(x1, y0), texel(x0, y1), texel(x1, y1));
        std::array::from_fn(|i| {
            let top = a[i] as f32 + (b[i] as f32 - a[i] as f32) * tx;
            let bottom = c[i] as f32 + (d[i] as f32 - c[i] as f32) * tx;
            (top + (bottom - top) * ty) / 255.0
        })
    }
}

#[derive(Default)]
pub struct Raster {
    textures: HashMap<TextureId, Texture>,
}

impl Raster {
    /// 画之前：按 egui 的要求新建或局部更新纹理。
    pub fn update(&mut self, delta: &TexturesDelta) {
        for (id, change) in &delta.set {
            let ImageData::Color(image) = &change.image;
            let [width, height] = image.size;
            let linear = change.options.magnification == TextureFilter::Linear;
            match change.pos {
                None => {
                    self.textures.insert(*id, Texture { width, height, pixels: image.pixels.clone(), linear });
                }
                Some([x0, y0]) => {
                    let Some(texture) = self.textures.get_mut(id) else { continue };
                    for y in 0..height.min(texture.height.saturating_sub(y0)) {
                        let row = (y0 + y) * texture.width + x0;
                        let n = width.min(texture.width.saturating_sub(x0));
                        texture.pixels[row..row + n].copy_from_slice(&image.pixels[y * width..y * width + n]);
                    }
                }
            }
        }
    }

    /// 画完之后：释放 egui 不再用的纹理。
    pub fn free(&mut self, delta: &TexturesDelta) {
        for id in &delta.free {
            self.textures.remove(id);
        }
    }

    /// 按顺序画所有网格（后画的盖在上面）。`frame` 是 `width × height` 的 0RGB 像素，已经铺好底色。
    pub fn paint(
        &self,
        frame: &mut [u32],
        width: usize,
        height: usize,
        pixels_per_point: f32,
        primitives: &[ClippedPrimitive],
    ) {
        for primitive in primitives {
            let Primitive::Mesh(mesh) = &primitive.primitive else { continue };
            let Some(texture) = self.textures.get(&mesh.texture_id) else { continue };
            let clip = primitive.clip_rect;
            let clip = Clip {
                x0: ((clip.min.x * pixels_per_point).round().max(0.0) as usize),
                y0: ((clip.min.y * pixels_per_point).round().max(0.0) as usize),
                x1: ((clip.max.x * pixels_per_point).round().max(0.0) as usize).min(width),
                y1: ((clip.max.y * pixels_per_point).round().max(0.0) as usize).min(height),
            };
            if clip.x0 >= clip.x1 || clip.y0 >= clip.y1 {
                continue;
            }
            for triangle in mesh.indices.as_chunks::<3>().0 {
                let vertex = |i: usize| &mesh.vertices[triangle[i] as usize];
                fill(frame, width, &clip, pixels_per_point, [vertex(0), vertex(1), vertex(2)], texture);
            }
        }
    }
}

struct Clip {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

/// 像素坐标里的点。
type Point = (f32, f32);

/// 点 `p` 在有向边 a→b 的哪一侧（乘了两倍面积）。
fn edge(a: Point, b: Point, p: Point) -> f32 {
    (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0)
}

/// 两个三角形共用的边（矩形的对角线常常正好穿过像素中心）只归其中一个：方向相反的两条边里，
/// 只有一条满足这个条件。否则半透明的矩形上会多出一条颜色更深的斜线。
fn owns(a: Point, b: Point) -> bool {
    b.1 > a.1 || (b.1 == a.1 && b.0 < a.0)
}

fn fill(frame: &mut [u32], width: usize, clip: &Clip, ppp: f32, mut v: [&Vertex; 3], texture: &Texture) {
    let point = |v: &Vertex| (v.pos.x * ppp, v.pos.y * ppp);
    let mut p = [point(v[0]), point(v[1]), point(v[2])];
    let mut area = edge(p[0], p[1], p[2]);
    if area.abs() < 1e-6 {
        return;
    }
    if area < 0.0 {
        v.swap(1, 2);
        p.swap(1, 2);
        area = -area;
    }
    let x0 = (p.iter().map(|q| q.0).fold(f32::MAX, f32::min).floor().max(0.0) as usize).max(clip.x0);
    let y0 = (p.iter().map(|q| q.1).fold(f32::MAX, f32::min).floor().max(0.0) as usize).max(clip.y0);
    let x1 = (p.iter().map(|q| q.0).fold(f32::MIN, f32::max).ceil().max(0.0) as usize).min(clip.x1);
    let y1 = (p.iter().map(|q| q.1).fold(f32::MIN, f32::max).ceil().max(0.0) as usize).min(clip.y1);
    let owned = [owns(p[1], p[2]), owns(p[2], p[0]), owns(p[0], p[1])];
    let colors = v.map(|v| v.color.to_array().map(|c| c as f32));
    // 纯色的三角形（背景、按钮、边框：egui 都用字体图集里那个白点画，三个顶点 UV 相同、颜色相同）占了画面的
    // 绝大部分：整块只取一次颜色，不透明的直接整段写像素。
    let flat =
        (v[0].uv == v[1].uv && v[1].uv == v[2].uv && v[0].color == v[1].color && v[1].color == v[2].color).then(|| {
            let texel = texture.sample(v[0].uv.x, v[0].uv.y);
            std::array::from_fn::<f32, 4, _>(|i| colors[0][i] * texel[i])
        });
    if flat.is_some_and(|src| src.iter().all(|&c| c <= 0.0)) {
        return;
    }
    let solid = flat.filter(|src| src[3] >= 254.5).map(|src| {
        let c = src.map(|c| c.round().clamp(0.0, 255.0) as u32);
        (c[0] << 16) | (c[1] << 8) | c[2]
    });
    let inv = 1.0 / area;
    let edges = [(p[1], p[2]), (p[2], p[0]), (p[0], p[1])];
    let shade = |x: usize, py: f32, out: &mut u32| {
        let q = (x as f32 + 0.5, py);
        let w = edges.map(|(a, b)| edge(a, b, q));
        if (0..3).any(|i| w[i] < 0.0 || (w[i] == 0.0 && !owned[i])) {
            return false;
        }
        if let Some(pixel) = solid {
            *out = pixel;
            return true;
        }
        let src = match flat {
            Some(src) => src,
            None => {
                let b = w.map(|w| w * inv);
                let u = b[0] * v[0].uv.x + b[1] * v[1].uv.x + b[2] * v[2].uv.x;
                let t = b[0] * v[0].uv.y + b[1] * v[1].uv.y + b[2] * v[2].uv.y;
                let texel = texture.sample(u, t);
                std::array::from_fn(|i| (b[0] * colors[0][i] + b[1] * colors[1][i] + b[2] * colors[2][i]) * texel[i])
            }
        };
        if src[3] <= 0.0 && src[0] <= 0.0 && src[1] <= 0.0 && src[2] <= 0.0 {
            return true;
        }
        let keep = 1.0 - src[3] / 255.0;
        let dst = [(*out >> 16) & 0xff, (*out >> 8) & 0xff, *out & 0xff].map(|c| c as f32);
        let mix = |i: usize| (src[i] + dst[i] * keep).round().clamp(0.0, 255.0) as u32;
        *out = (mix(0) << 16) | (mix(1) << 8) | mix(2);
        true
    };
    for y in y0..y1 {
        let py = y as f32 + 0.5;
        let Some((lo, hi)) = row_span(&edges, py as f64) else { continue };
        // 每行只看三角形真正盖住的那一段（多留两个像素，边上的像素照样逐个判断）。全屏的背景是两个大三角形，
        // 按外接矩形逐个判断要多看一倍的像素。
        let xs = ((lo - 0.5).floor() - 1.0).max(x0 as f64).min(x1 as f64) as usize;
        let xe = ((hi - 0.5).ceil() + 2.0).max(x0 as f64).min(x1 as f64) as usize;
        if xs >= xe {
            continue;
        }
        let row = &mut frame[y * width..(y + 1) * width];
        if solid.is_some() {
            // 离三条边都至少一个像素的中间段：两头的像素在里面，中间的就一定在（沿一行，边函数是线性的）。
            let is = ((lo + 0.5).ceil().max(xs as f64) as usize).min(xe);
            let ie = (((hi - 1.5).floor() + 1.0).max(is as f64) as usize).min(xe);
            if ie > is + 1 {
                let (mut first, mut last) = (row[is], row[ie - 1]);
                if shade(is, py, &mut first) && shade(ie - 1, py, &mut last) {
                    row[is..ie].fill(first);
                    for x in (xs..is).chain(ie..xe) {
                        shade(x, py, &mut row[x]);
                    }
                    continue;
                }
            }
        }
        for (x, out) in row.iter_mut().enumerate().take(xe).skip(xs) {
            shade(x, py, out);
        }
    }
}

/// 在高度 `py` 这一行上，三条边围出的区间（像素中心的 x 坐标）；整行都在外面时是 `None`。
/// 用 f64 算：几乎水平的边上，f32 的舍入误差除以很小的斜率会变成几百个像素。
fn row_span(edges: &[(Point, Point); 3], py: f64) -> Option<(f64, f64)> {
    let (mut lo, mut hi) = (f64::NEG_INFINITY, f64::INFINITY);
    for &(a, b) in edges {
        let (ax, ay, bx, by) = (a.0 as f64, a.1 as f64, b.0 as f64, b.1 as f64);
        // edge(a, b, (x, py)) = slope · x + offset
        let slope = -(by - ay);
        let offset = (bx - ax) * (py - ay) + (by - ay) * ax;
        if slope > 0.0 {
            lo = lo.max(-offset / slope);
        } else if slope < 0.0 {
            hi = hi.min(-offset / slope);
        } else if offset < 0.0 {
            return None;
        }
    }
    (lo <= hi + 1.0).then_some((lo, hi))
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::{ColorImage, ImageDelta, Mesh};
    use egui::{pos2, Rect, TextureOptions};

    fn white_texture() -> Raster {
        let mut raster = Raster::default();
        let image = ColorImage::new([1, 1], vec![Color32::WHITE]);
        let delta = TexturesDelta {
            set: vec![(TextureId::default(), ImageDelta::full(image, TextureOptions::LINEAR))],
            free: Vec::new(),
        };
        raster.update(&delta);
        raster
    }

    fn rect(color: Color32, r: Rect) -> ClippedPrimitive {
        let mut mesh = Mesh::default();
        mesh.add_colored_rect(r, color);
        ClippedPrimitive { clip_rect: Rect::EVERYTHING, primitive: Primitive::Mesh(mesh) }
    }

    #[test]
    fn rectangles_fill_exactly_their_pixels_and_blend_once() {
        let raster = white_texture();
        let mut frame = vec![0u32; 8 * 8];
        // 半透明的白（预乘：128,128,128,128）盖在黑底上。
        let half = Color32::from_rgba_premultiplied(128, 128, 128, 128);
        raster.paint(&mut frame, 8, 8, 1.0, &[rect(half, Rect::from_min_max(pos2(2.0, 2.0), pos2(6.0, 6.0)))]);
        for y in 0..8 {
            for x in 0..8 {
                let inside = (2..6).contains(&x) && (2..6).contains(&y);
                let expected = if inside { 0x808080 } else { 0 };
                assert_eq!(frame[y * 8 + x], expected, "({x},{y})：对角线上的像素也只混合一次");
            }
        }
    }

    /// 按行整段填充的快路径和逐个像素判断的结果必须一模一样：随机的不透明三角形（含很扁、很细的），
    /// 每个三角形用不同颜色画在各自的空白画布上，逐像素对比。
    #[test]
    fn span_fill_matches_per_pixel_coverage() {
        let raster = white_texture();
        let (w, h) = (64usize, 48usize);
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |range: f32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 40) as f32 / (1u64 << 24) as f32 * range
        };
        for case in 0..3000 {
            let mut pts = [(0.0, 0.0); 3];
            for p in &mut pts {
                *p = (next(80.0) - 8.0, next(64.0) - 8.0);
            }
            if case % 3 == 0 {
                // 几乎水平的边：舍入误差最容易出事的情况。
                pts[1].1 = pts[0].1 + next(0.01);
            }
            if case % 5 == 0 {
                // 落在像素中心上的顶点，正好压在边上的像素最多。
                pts = pts.map(|(x, y): (f32, f32)| (x.round() + 0.5, y.round() + 0.5));
            }
            let mut mesh = Mesh::default();
            for (x, y) in pts {
                mesh.colored_vertex(pos2(x, y), Color32::from_rgb(200, 100, 50));
            }
            mesh.add_triangle(0, 1, 2);
            let primitive = ClippedPrimitive { clip_rect: Rect::EVERYTHING, primitive: Primitive::Mesh(mesh) };
            let mut frame = vec![0u32; w * h];
            raster.paint(&mut frame, w, h, 1.0, &[primitive]);

            let mut p = pts;
            if edge(p[0], p[1], p[2]) < 0.0 {
                p.swap(1, 2);
            }
            let degenerate = edge(p[0], p[1], p[2]).abs() < 1e-6;
            let owned = [owns(p[1], p[2]), owns(p[2], p[0]), owns(p[0], p[1])];
            for y in 0..h {
                for x in 0..w {
                    let q = (x as f32 + 0.5, y as f32 + 0.5);
                    let e = [edge(p[1], p[2], q), edge(p[2], p[0], q), edge(p[0], p[1], q)];
                    let inside = !degenerate && (0..3).all(|i| e[i] > 0.0 || (e[i] == 0.0 && owned[i]));
                    let expected = if inside { 0xc86432 } else { 0 };
                    assert_eq!(frame[y * w + x], expected, "第 {case} 个三角形 {pts:?}，像素 ({x},{y})");
                }
            }
        }
    }

    #[test]
    fn clip_rect_and_scale_are_applied() {
        let raster = white_texture();
        let mut frame = vec![0u32; 8 * 8];
        let mut primitive = rect(Color32::RED, Rect::from_min_max(pos2(0.0, 0.0), pos2(4.0, 4.0)));
        primitive.clip_rect = Rect::from_min_max(pos2(1.0, 1.0), pos2(3.0, 2.0));
        // 2 倍缩放：4×4 个点是 8×8 像素，裁剪区 (1,1)-(3,2) 是像素 (2,2)-(6,4)。
        raster.paint(&mut frame, 8, 8, 2.0, &[primitive]);
        let red: Vec<(usize, usize)> = (0..64).filter(|&i| frame[i] == 0xff0000).map(|i| (i % 8, i / 8)).collect();
        assert_eq!(red.len(), 8);
        assert!(red.iter().all(|&(x, y)| (2..6).contains(&x) && (2..4).contains(&y)));
    }
}
