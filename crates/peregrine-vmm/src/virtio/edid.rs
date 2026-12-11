//! 生成显示器的 EDID（客户机靠它得知屏幕的原生分辨率和刷新率）。

/// EDID 详细时序里像素时钟的上限：16 位，以 10 kHz 为单位。
const MAX_CLOCK_HZ: u64 = u16::MAX as u64 * 10_000;

/// 消隐（行、场各自的总宽度、前肩、同步宽度）。
#[derive(Clone, Copy)]
struct Blanking {
    h: u32,
    h_front: u32,
    h_sync: u32,
    v: u32,
    v_front: u32,
    v_sync: u32,
}

/// 平常用的，和 crosvm 一样宽。
const NORMAL: Blanking = Blanking { h: 160, h_front: 48, h_sync: 32, v: 50, v_front: 3, v_sync: 10 };
/// 高分辨率 + 高刷新率时用最窄的（行消隐同 CVT-RB v2），让像素时钟放得下。客户机是虚拟屏，
/// 消隐只影响它算出来的刷新率。
const NARROW: Blanking = Blanking { h: 80, h_front: 8, h_sync: 32, v: 6, v_front: 1, v_sync: 2 };

fn clock_hz(width: u32, height: u32, b: Blanking, refresh_hz: u32) -> u64 {
    (width.min(4095) + b.h) as u64 * (height.min(4095) + b.v) as u64 * refresh_hz as u64
}

fn blanking_for(width: u32, height: u32, refresh_hz: u32) -> Option<Blanking> {
    [NORMAL, NARROW].into_iter().find(|&b| clock_hz(width, height, b, refresh_hz) <= MAX_CLOCK_HZ)
}

/// 这个分辨率下实际能告诉客户机的刷新率：要的那个放得下就用它；放不下时用它的二分之一、三分之一……
/// 里放得下的最高一个（1080×2400 要 240 Hz 时给 120）。这样客户机的帧和主机显示器的帧还能对齐；
/// 降到「放得下的最高刷新率」（216 Hz）的话，240 Hz 的显示器上每秒要重复二十多帧，看着一顿一顿的。
pub fn achievable_refresh(width: u32, height: u32, wanted: u32) -> u32 {
    let wanted = wanted.max(1);
    (1..=wanted).map(|d| wanted / d).find(|&hz| blanking_for(width, height, hz).is_some()).unwrap_or(1)
}

/// 生成一个 128 字节的 EDID 1.4 基本块。刷新率放不下时按 [`achievable_refresh`] 降。
///
/// 厂商、型号和显示器名称照搬 crosvm 的取值：安卓 Cuttlefish 镜像里触摸屏的配置文件
/// 是按「由这几个字段算出来的显示器 ID」把触摸屏绑到显示器上的，换了名字触摸就对不上屏。
pub fn build(width: u32, height: u32, refresh_hz: u32) -> [u8; 128] {
    let mut e = [0u8; 128];
    e[0..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
    // 厂商 "GGL"：三个字母各 5 位（A=1），大端。
    let vendor: u16 = (7 << 10) | (7 << 5) | 12;
    e[8..10].copy_from_slice(&vendor.to_be_bytes());
    e[10..12].copy_from_slice(&1u16.to_le_bytes()); // 型号
    e[12..16].copy_from_slice(&1u32.to_le_bytes()); // 序列号
    e[16] = 1; // 生产周
    e[17] = 36; // 生产年份 - 1990
    e[18] = 1; // EDID 1.4
    e[19] = 4;
    e[20] = 0xa5; // 数字输入，每色 8 位，DisplayPort
    // 物理尺寸按 160 像素/英寸估算，只是给客户机一个合理的数。
    let mm = |px: u32| (px as u64 * 254 / 1600).clamp(10, 4095) as u32;
    let (width_mm, height_mm) = (mm(width), mm(height));
    e[21] = (width_mm / 10).min(255) as u8;
    e[22] = (height_mm / 10).min(255) as u8;
    e[23] = 120; // gamma 2.2
    e[24] = 0x06; // sRGB，首个详细时序是原生模式
    // sRGB 色度坐标。
    e[25..35].copy_from_slice(&[0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54]);
    // 不声明任何标准时序。
    for i in 0..8 {
        e[38 + i * 2] = 0x01;
        e[39 + i * 2] = 0x01;
    }

    // 详细时序：唯一的、也是原生的显示模式。
    let (h, v) = (width.min(4095), height.min(4095));
    let refresh_hz = achievable_refresh(width, height, refresh_hz);
    let b = blanking_for(width, height, refresh_hz).unwrap_or(NARROW);
    let (h_blank, h_front, h_sync) = (b.h, b.h_front, b.h_sync);
    let (v_blank, v_front, v_sync) = (b.v, b.v_front, b.v_sync);
    let clock = (clock_hz(width, height, b, refresh_hz).div_ceil(10_000)).clamp(1, u16::MAX as u64) as u16;
    let d = &mut e[54..72];
    d[0..2].copy_from_slice(&clock.to_le_bytes());
    d[2] = h as u8;
    d[3] = h_blank as u8;
    d[4] = ((h >> 8) as u8) << 4 | (h_blank >> 8) as u8;
    d[5] = v as u8;
    d[6] = v_blank as u8;
    d[7] = ((v >> 8) as u8) << 4 | (v_blank >> 8) as u8;
    d[8] = h_front as u8;
    d[9] = h_sync as u8;
    d[10] = (v_front as u8) << 4 | v_sync as u8;
    d[11] = 0;
    d[12] = width_mm as u8;
    d[13] = height_mm as u8;
    d[14] = ((width_mm >> 8) as u8) << 4 | (height_mm >> 8) as u8;
    d[17] = 0x1e; // 数字分离同步，正极性

    // 显示器名称。
    let name = b"CrosvmDisplay";
    let n = &mut e[72..90];
    n[3] = 0xfc;
    n[5..18].copy_from_slice(name);
    // 余下两个描述符留空。
    e[93] = 0x10;
    e[111] = 0x10;

    let sum = e[..127].iter().fold(0u8, |acc, b| acc.wrapping_add(*b));
    e[127] = 0u8.wrapping_sub(sum);
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_is_well_formed_and_describes_the_mode() {
        let e = build(1080, 2400, 60);
        assert_eq!(&e[0..8], &[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        assert_eq!(e.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0, "校验和必须使整块之和为 0");
        assert_eq!(&e[8..10], &[0x1c, 0xec], "厂商 GGL");
        let d = &e[54..72];
        let h = d[2] as u32 | ((d[4] as u32) >> 4) << 8;
        let v = d[5] as u32 | ((d[7] as u32) >> 4) << 8;
        assert_eq!((h, v), (1080, 2400));
        let h_blank = d[3] as u32 | (d[4] as u32 & 0xf) << 8;
        let v_blank = d[6] as u32 | (d[7] as u32 & 0xf) << 8;
        let clock = u16::from_le_bytes([d[0], d[1]]) as u64 * 10_000;
        let refresh = clock as f64 / ((h + h_blank) as f64 * (v + v_blank) as f64);
        assert!((refresh - 60.0).abs() < 0.1, "刷新率 {refresh}");
        assert_eq!(&e[77..90], b"CrosvmDisplay");
    }

    /// 从 EDID 里读回分辨率和刷新率（和 Linux 的 drm_mode_vrefresh 一样用像素时钟除以总像素数）。
    fn mode_of(e: &[u8; 128]) -> (u32, u32, f64) {
        let d = &e[54..72];
        let h = d[2] as u32 | ((d[4] as u32) >> 4) << 8;
        let v = d[5] as u32 | ((d[7] as u32) >> 4) << 8;
        let h_blank = d[3] as u32 | (d[4] as u32 & 0xf) << 8;
        let v_blank = d[6] as u32 | (d[7] as u32 & 0xf) << 8;
        let clock = u16::from_le_bytes([d[0], d[1]]) as f64 * 10_000.0;
        (h, v, clock / ((h + h_blank) as f64 * (v + v_blank) as f64))
    }

    #[test]
    fn narrow_blanking_keeps_a_high_rate_that_almost_fits() {
        // 1080×2400：平常的消隐下 234 Hz 放不下，换最窄的就放得下。
        assert_eq!(achievable_refresh(1080, 2400, 234), 234);
        let (h, v, refresh) = mode_of(&build(1080, 2400, 234));
        assert_eq!((h, v), (1080, 2400));
        assert!((refresh - 234.0).abs() < 0.1, "刷新率 {refresh}");
    }

    #[test]
    fn rates_that_cannot_fit_fall_back_to_a_divisor() {
        assert_eq!(achievable_refresh(1080, 2400, 240), 120);
        assert_eq!(achievable_refresh(1080, 2400, 120), 120);
        assert_eq!(achievable_refresh(720, 1280, 240), 240);
        assert_eq!(achievable_refresh(1440, 3200, 240), 120);
        let (_, _, refresh) = mode_of(&build(1080, 2400, 240));
        assert!((refresh - 120.0).abs() < 0.1, "刷新率 {refresh}");
    }

    #[test]
    fn high_refresh_rates_survive_when_the_clock_fits() {
        let e = build(1920, 1080, 144);
        let d = &e[54..72];
        let clock = u16::from_le_bytes([d[0], d[1]]) as u64 * 10_000;
        let refresh = clock as f64 / ((1920.0 + 160.0) * (1080.0 + 50.0));
        assert!((refresh - 144.0).abs() < 0.2, "刷新率 {refresh}");
    }
}
