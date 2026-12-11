//! 把客户机画面等比缩放进窗口。
//!
//! 目前是 CPU 上的最近邻缩放，简单可靠；之后会换成用主机 GPU 直接把画面当纹理贴出来。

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
    key: (u32, u32, u32, u32),
    columns: Vec<u32>,
}

impl Scaler {
    /// 把 `src`（`src_size` 大小）画进 `dst`（`dst_size` 大小）里的 `view` 区域，其余部分涂黑。
    pub fn blit(&mut self, src: &[u32], src_size: (u32, u32), dst: &mut [u32], dst_size: (u32, u32), view: Viewport) {
        let (sw, sh) = (src_size.0 as usize, src_size.1 as usize);
        let (dw, dh) = (dst_size.0 as usize, dst_size.1 as usize);
        if sw == 0 || sh == 0 || src.len() < sw * sh || dst.len() < dw * dh || view.width == 0 || view.height == 0 {
            dst.fill(0);
            return;
        }
        let key = (src_size.0, src_size.1, view.width, view.height);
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
        Scaler::default().blit(&src, (2, 2), &mut dst, (6, 4), view);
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
        Scaler::default().blit(&src, (4, 4), &mut dst, (2, 2), Viewport::fit((4, 4), (2, 2)));
        assert_eq!(dst, [0, 2, 8, 10]);
    }
}
