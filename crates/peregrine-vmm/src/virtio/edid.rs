//! 生成显示器的 EDID（客户机靠它得知屏幕的原生分辨率和刷新率）。

/// 生成一个 128 字节的 EDID 1.4 基本块。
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
    let (h_blank, h_front, h_sync) = (160u32, 48u32, 32u32);
    let (v_blank, v_front, v_sync) = (50u32, 3u32, 10u32);
    let total = (h + h_blank) as u64 * (v + v_blank) as u64;
    // 像素时钟以 10 kHz 为单位、只有 16 位；超大分辨率 + 高刷新率放不下时降到放得下的最高刷新率。
    let clock = (total * refresh_hz as u64 / 10_000).clamp(1, u16::MAX as u64) as u16;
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

    #[test]
    fn high_refresh_rates_survive_when_the_clock_fits() {
        let e = build(1920, 1080, 144);
        let d = &e[54..72];
        let clock = u16::from_le_bytes([d[0], d[1]]) as u64 * 10_000;
        let refresh = clock as f64 / ((1920.0 + 160.0) * (1080.0 + 50.0));
        assert!((refresh - 144.0).abs() < 0.2, "刷新率 {refresh}");
    }
}
