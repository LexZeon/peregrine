//! 把客户机画面等比缩放进窗口，安卓转了屏时顺便转正。
//!
//! CPU 上的最近邻缩放，简单可靠；用显卡渲染时画面一般由显卡直接画到窗口上，不经过这里。

/// 安卓的屏幕转了几个 90°（同 `Surface.ROTATION_*`）。安卓转屏时并不换一块屏，而是把画面侧着画进
/// 同一块屏（虚拟显卡的帧）里：`R90` 时逻辑上的上边在帧的右边。触摸屏也一样按帧算坐标，安卓自己再转回去。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rotation {
    #[default]
    R0,
    R90,
    R180,
    R270,
}

impl Rotation {
    pub fn from_quarters(quarters: u8) -> Rotation {
        [Rotation::R0, Rotation::R90, Rotation::R180, Rotation::R270][(quarters & 3) as usize]
    }

    /// 转了几个 90°（0..3，同 `Surface.ROTATION_*`）。
    pub fn quarters(self) -> u8 {
        self as u8
    }

    /// 侧着（90° 或 270°）：转正以后宽高对调。
    pub fn sideways(self) -> bool {
        matches!(self, Rotation::R90 | Rotation::R270)
    }

    /// 帧的大小 → 转正以后的大小。
    pub fn upright(self, (width, height): (u32, u32)) -> (u32, u32) {
        if self.sideways() { (height, width) } else { (width, height) }
    }

    /// 转正以后画面里的归一化坐标 → 帧里的归一化坐标（触摸屏要的）。
    pub fn to_frame(self, u: f32, v: f32) -> (f32, f32) {
        match self {
            Rotation::R0 => (u, v),
            Rotation::R90 => (1.0 - v, u),
            Rotation::R180 => (1.0 - u, 1.0 - v),
            Rotation::R270 => (v, 1.0 - u),
        }
    }
}

/// 客户机画面在窗口里占的位置（窗口物理像素）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Viewport {
    /// 保持宽高比、居中、尽量大。
    pub fn fit(frame: (u32, u32), window: (u32, u32)) -> Viewport {
        let (fw, fh) = (frame.0.max(1) as u64, frame.1.max(1) as u64);
        let (ww, wh) = (window.0 as u64, window.1 as u64);
        let (width, height) = if ww * fh <= wh * fw {
            (ww, (ww * fh / fw).max(1))
        } else {
            ((wh * fw / fh).max(1), wh)
        };
        Viewport {
            x: ((ww - width.min(ww)) / 2) as u32,
            y: ((wh - height.min(wh)) / 2) as u32,
            width: width.min(ww) as u32,
            height: height.min(wh) as u32,
        }
    }

    /// 窗口坐标 → 画面里的归一化坐标（0..1）；落在画面外的点被夹到边缘。
    pub fn normalize(&self, x: f64, y: f64) -> (f32, f32) {
        let nx = (x - self.x as f64) / self.width.max(1) as f64;
        let ny = (y - self.y as f64) / self.height.max(1) as f64;
        (nx.clamp(0.0, 1.0) as f32, ny.clamp(0.0, 1.0) as f32)
    }
}

/// 缩放时每个目标列对应哪个源列。窗口或画面尺寸不变时可以一直复用。
#[derive(Default)]
pub struct Scaler {
    key: (u32, u32, u32, u32, u8),
    columns: Vec<u32>,
    /// 转着屏时每个目标列对应的源下标的一部分（另一部分跟着行走），见 [`Scaler::blit_rotated`]。
    offsets: Vec<usize>,
}

impl Scaler {
    /// 把 `src`（`src_size` 大小的帧）转正（`rotation`）后画进 `dst`（`dst_size` 大小）里的 `view` 区域，其余部分涂黑。
    pub fn blit(
        &mut self,
        src: &[u32],
        src_size: (u32, u32),
        dst: &mut [u32],
        dst_size: (u32, u32),
        view: Viewport,
        rotation: Rotation,
    ) {
        let (sw, sh) = (src_size.0 as usize, src_size.1 as usize);
        let (dw, dh) = (dst_size.0 as usize, dst_size.1 as usize);
        if sw == 0 || sh == 0 || src.len() < sw * sh || dst.len() < dw * dh || view.width == 0 || view.height == 0 {
            dst.fill(0);
            return;
        }
        if rotation != Rotation::R0 {
            self.blit_rotated(src, (sw, sh), dst, (dw, dh), view, rotation);
            return;
        }
        let key = (src_size.0, src_size.1, view.width, view.height, 0);
        if self.key != key {
            self.key = key;
            self.columns.clear();
            self.columns.extend((0..view.width as u64).map(|x| (x * sw as u64 / view.width as u64) as u32));
        }
        let (vx, vy, vw, vh) = (view.x as usize, view.y as usize, view.width as usize, view.height as usize);
        // 上下黑边。
        dst[..vy * dw].fill(0);
        dst[(vy + vh) * dw..dw * dh].fill(0);
        let mut previous: Option<(usize, usize)> = None; // (源行, 目标行)
        for row in 0..vh {
            let src_row = row * sh / vh;
            let line = (vy + row) * dw;
            if vx > 0 {
                dst[line..line + vx].fill(0);
                dst[line + vx + vw..line + dw].fill(0);
            }
            match previous {
                // 放大时相邻的目标行常常来自同一源行，直接复制上一行比重新采样快得多。
                Some((prev_src, prev_row)) if prev_src == src_row => {
                    let from = (vy + prev_row) * dw + vx;
                    dst.copy_within(from..from + vw, line + vx);
                }
                _ => {
                    let source = &src[src_row * sw..(src_row + 1) * sw];
                    let target = &mut dst[line + vx..line + vx + vw];
                    if vw == sw {
                        target.copy_from_slice(source);
                    } else {
                        for (d, &sx) in target.iter_mut().zip(&self.columns) {
                            *d = source[sx as usize];
                        }
                    }
                }
            }
            previous = Some((src_row, row));
        }
    }

    /// 转着屏的缩放：目标像素 (列, 行) 对应的源下标拆成「只跟列有关」+「只跟行有关」两部分，各自先算好，
    /// 内层循环只剩一次加法和一次读。侧着转时读源是跳着读的（一行目标读源的一列），比不转慢，但只有转了屏才走这里。
    fn blit_rotated(
        &mut self,
        src: &[u32],
        (sw, sh): (usize, usize),
        dst: &mut [u32],
        (dw, dh): (usize, usize),
        view: Viewport,
        rotation: Rotation,
    ) {
        let (vx, vy, vw, vh) = (view.x as usize, view.y as usize, view.width as usize, view.height as usize);
        let key = (sw as u32, sh as u32, view.width, view.height, rotation as u8);
        if self.key != key {
            self.key = key;
            self.offsets.clear();
            self.offsets.extend((0..vw).map(|x| match rotation {
                Rotation::R0 => x * sw / vw,
                Rotation::R180 => sw - 1 - x * sw / vw,
                Rotation::R90 => (x * sh / vw) * sw,
                Rotation::R270 => (sh - 1 - x * sh / vw) * sw,
            }));
        }
        let row_part = |y: usize| match rotation {
            Rotation::R0 => (y * sh / vh) * sw,
            Rotation::R180 => (sh - 1 - y * sh / vh) * sw,
            Rotation::R90 => sw - 1 - y * sw / vh,
            Rotation::R270 => y * sw / vh,
        };
        dst[..vy * dw].fill(0);
        dst[(vy + vh) * dw..dw * dh].fill(0);
        for row in 0..vh {
            let line = (vy + row) * dw;
            dst[line..line + vx].fill(0);
            dst[line + vx + vw..line + dw].fill(0);
        }
        if !rotation.sideways() {
            for row in 0..vh {
                let line = (vy + row) * dw + vx;
                let base = row_part(row);
                for (d, &offset) in dst[line..line + vw].iter_mut().zip(&self.offsets) {
                    *d = src[base + offset];
                }
            }
            return;
        }
        // 侧着转时一行目标读的是源的一列：一次做 BLOCK 行，同一列上相邻几行读的是源里挨着的像素，缓存用得上。
        const BLOCK: usize = 16;
        let mut bases = [0usize; BLOCK];
        for first in (0..vh).step_by(BLOCK) {
            let rows = BLOCK.min(vh - first);
            for (i, base) in bases[..rows].iter_mut().enumerate() {
                *base = row_part(first + i);
            }
            for (x, &offset) in self.offsets.iter().enumerate() {
                let mut at = (vy + first) * dw + vx + x;
                for &base in &bases[..rows] {
                    dst[at] = src[base + offset];
                    at += dw;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_portrait_frame_into_landscape_window() {
        let v = Viewport::fit((1080, 2400), (1600, 1200));
        assert_eq!(v, Viewport { x: 530, y: 0, width: 540, height: 1200 });
        let (nx, ny) = v.normalize(530.0 + 270.0, 600.0);
        assert!((nx - 0.5).abs() < 1e-6 && (ny - 0.5).abs() < 1e-6);
        assert_eq!(v.normalize(0.0, 5000.0), (0.0, 1.0), "画面外的点夹到边缘");
    }

    #[test]
    fn scales_up_with_black_bars() {
        // 2×2 的画面放进 6×4 的窗口：画面占中间 4×4，两侧各 1 列黑边。
        let src = [1u32, 2, 3, 4];
        let mut dst = [9u32; 24];
        let view = Viewport::fit((2, 2), (6, 4));
        assert_eq!(view, Viewport { x: 1, y: 0, width: 4, height: 4 });
        Scaler::default().blit(&src, (2, 2), &mut dst, (6, 4), view, Rotation::R0);
        #[rustfmt::skip]
        assert_eq!(dst, [
            0, 1, 1, 2, 2, 0,
            0, 1, 1, 2, 2, 0,
            0, 3, 3, 4, 4, 0,
            0, 3, 3, 4, 4, 0,
        ]);
    }

    #[test]
    fn scales_down() {
        let src: Vec<u32> = (0..16).collect(); // 4×4
        let mut dst = [0u32; 4];
        Scaler::default().blit(&src, (4, 4), &mut dst, (2, 2), Viewport::fit((4, 4), (2, 2)), Rotation::R0);
        assert_eq!(dst, [0, 2, 8, 10]);
    }

    #[test]
    fn turned_frames_come_out_upright_and_touches_land_where_they_are_shown() {
        // 3×2 的帧：
        //   1 2 3
        //   4 5 6
        let src = [1u32, 2, 3, 4, 5, 6];
        let cases = [
            (Rotation::R0, (3, 2), vec![1, 2, 3, 4, 5, 6]),
            // 转 90°：逻辑上的上边在帧的右边，转正后第一行是帧最右一列从上往下。
            (Rotation::R90, (2, 3), vec![3, 6, 2, 5, 1, 4]),
            (Rotation::R180, (3, 2), vec![6, 5, 4, 3, 2, 1]),
            (Rotation::R270, (2, 3), vec![4, 1, 5, 2, 6, 3]),
        ];
        for (rotation, size, expected) in cases {
            assert_eq!(rotation.upright((3, 2)), size, "{rotation:?}");
            let mut dst = vec![0u32; 6];
            let view = Viewport { x: 0, y: 0, width: size.0, height: size.1 };
            Scaler::default().blit(&src, (3, 2), &mut dst, size, view, rotation);
            assert_eq!(dst, expected, "{rotation:?}");
            // 点在转正后画面里某个像素的中间，换到帧里也落在显示这个像素的那个源像素上。
            for (i, &value) in dst.iter().enumerate() {
                let (u, v) = ((i as u32 % size.0) as f32 + 0.5, (i as u32 / size.0) as f32 + 0.5);
                let (x, y) = rotation.to_frame(u / size.0 as f32, v / size.1 as f32);
                let (sx, sy) = ((x * 3.0) as usize, (y * 2.0) as usize);
                assert_eq!(src[sy * 3 + sx], value, "{rotation:?} 第 {i} 个像素");
            }
        }
    }

    #[test]
    fn turned_frames_scale_with_black_bars() {
        let src = [1u32, 2, 3, 4, 5, 6];
        let mut dst = vec![9u32; 6 * 3];
        let view = Viewport::fit(Rotation::R90.upright((3, 2)), (6, 3));
        assert_eq!(view, Viewport { x: 2, y: 0, width: 2, height: 3 });
        Scaler::default().blit(&src, (3, 2), &mut dst, (6, 3), view, Rotation::R90);
        #[rustfmt::skip]
        assert_eq!(dst, [
            0, 0, 3, 6, 0, 0,
            0, 0, 2, 5, 0, 0,
            0, 0, 1, 4, 0, 0,
        ]);
    }

    /// `cargo test --release -p peregrine-player blit_speed -- --ignored --nocapture`
    #[test]
    #[ignore = "量速度用"]
    fn blit_speed() {
        let src: Vec<u32> = (0..1920 * 1080).collect();
        for (rotation, window) in [(Rotation::R0, (1920, 1080)), (Rotation::R90, (1080, 1920)), (Rotation::R90, (700, 1244))] {
            let mut dst = vec![0u32; window.0 as usize * window.1 as usize];
            let view = Viewport::fit(rotation.upright((1920, 1080)), window);
            let mut scaler = Scaler::default();
            let started = std::time::Instant::now();
            for _ in 0..100 {
                scaler.blit(&src, (1920, 1080), &mut dst, window, view, rotation);
            }
            eprintln!("{rotation:?} 1920x1080 → {window:?}：每帧 {:.2} 毫秒", started.elapsed().as_secs_f64() * 10.0);
        }
    }
}
