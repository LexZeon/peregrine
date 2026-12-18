//! 播放器的启动设置：清晰度、刷新率、内存这些。每台安卓（实例）一份，存在实例目录的 `player.json`。
//! 启动器页面改的就是它，「快速启动」直接用上次存下的；命令行上给了的参数优先于它。

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::screen::ScreenInfo;

pub const FILE: &str = "player.json";

/// 安卓的界面布局固定按 1280×720、240 dpi（853×480 dp）算：清晰度只改像素多少，不改界面大小。
const BASE_SHORT: u32 = 720;
const BASE_DENSITY: u32 = 240;
/// 窗口默认 1280×720 个点，但最多占屏幕的这么多（`window.rs` 开窗口时用）。
pub const WINDOW_SHARE: f64 = 0.85;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Clarity {
    /// 跟屏幕：主显示器全屏时放得下的最大 16:9 画面的实际像素，全屏一比一、窗口里缩小显示（缩小不糊，
    /// 拉大才糊）。Retina 和 Windows 的 150%、200% 缩放屏上比 720p 清楚得多。
    #[default]
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "720p")]
    P720,
    #[serde(rename = "1080p")]
    P1080,
    #[serde(rename = "1440p")]
    P1440,
    #[serde(rename = "2160p")]
    P2160,
}

impl Clarity {
    pub const ALL: [Clarity; 5] = [Clarity::Auto, Clarity::P720, Clarity::P1080, Clarity::P1440, Clarity::P2160];

    pub fn name(self) -> &'static str {
        match self {
            Clarity::Auto => t!("自动（跟屏幕）", "Auto (fit screen)"),
            Clarity::P720 => t!("标清 720p", "720p"),
            Clarity::P1080 => t!("高清 1080p", "1080p"),
            Clarity::P1440 => t!("超清 1440p", "1440p"),
            Clarity::P2160 => "4K 2160p",
        }
    }

    /// 横屏时的高（短边），像素。
    fn short_side(self, screen: Option<&ScreenInfo>) -> u32 {
        match self {
            Clarity::Auto => auto_short_side(screen),
            Clarity::P720 => 720,
            Clarity::P1080 => 1080,
            Clarity::P1440 => 1440,
            Clarity::P2160 => 2160,
        }
    }
}

/// 安卓内存最多给多少（MiB）：这台电脑内存的一半。
///
/// 安卓用过又释放的内存不会还给电脑（没有内存气球），显卡用的也是同一块内存。实测 32 GB 的 Mac 给安卓 24 GB，
/// 绝区零进游戏世界一分钟内虚拟机进程涨到 15 GB（安卓自己只用了约 9 GB），macOS 开始压缩、换页。
/// 读不到电脑内存时按 32 GB 算。
pub fn memory_limit_mb(host_memory_mb: Option<u64>) -> u64 {
    host_memory_mb.unwrap_or(32768) / 2
}

/// 自动清晰度的短边：主显示器全屏（全屏时侧边栏收起）放得下的最大 16:9 画面有多少实际像素，取 72 的倍数
/// （宽 = 高 × 16 / 9 正好是整数），在 720 到 1440 之间。
///
/// 以前按窗口默认大小（屏幕的 85%）算，窗口一放大、一全屏，画面就被拉大发糊：2560×1440 的屏上安卓是
/// 2176×1224，全屏时放大 1.18 倍。现在按最大能显示多大算，窗口里是缩小显示，看着还是清楚。
/// 上限 1440：再往上显卡负担大，手机游戏也看不出多少差别，要 4K 自己选。
pub fn auto_short_side(screen: Option<&ScreenInfo>) -> u32 {
    let Some(s) = screen else { return BASE_SHORT };
    let points = (s.width * 9.0 / 16.0).min(s.height);
    let pixels = (points * s.scale).floor() as u32;
    (pixels / 72 * 72).clamp(720, 1440)
}

/// 让界面大小不随分辨率变的屏幕密度。
pub fn density_for(short_side: u32) -> u32 {
    (BASE_DENSITY * short_side + BASE_SHORT / 2) / BASE_SHORT
}

/// 具体给安卓的屏幕参数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub width: u32,
    pub height: u32,
    pub density: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub clarity: Clarity,
    /// 竖屏（手机应用）；默认横屏（游戏）。
    pub portrait: bool,
    /// 刷新率，Hz；`None` 是跟主显示器（用显卡渲染时，软件渲染时 60）。
    pub refresh_hz: Option<u32>,
    pub memory_mb: u64,
    /// vCPU 个数；`None` 是自动（主机逻辑核的一半，2 到 8 个）。
    pub cpus: Option<u32>,
    /// `auto`、`gfxstream`、`software`，同 `--gpu`。
    pub gpu: String,
    /// `auto`、`on`、`off`，同 `--host-boost`。
    pub host_boost: String,
    /// 新建实例时用户数据盘多大，GiB。
    pub data_gib: u64,
    /// 打开时不显示启动器页面，直接按这些设置启动（按住 Shift 打开时照样显示）。
    pub skip_launcher: bool,
    /// 玩的时候在画面上标出按键（播放器侧边栏的「提示」）。
    pub key_hints: bool,
    /// 安卓的声音从电脑放出来（默认开）。关掉时不给安卓声卡，安卓把声音丢掉。
    pub sound: bool,
    /// 电脑和安卓共用剪贴板（只传文字，默认开）。
    pub clipboard: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            clarity: Clarity::Auto,
            portrait: false,
            refresh_hz: None,
            memory_mb: 4096,
            cpus: None,
            gpu: "auto".into(),
            host_boost: "auto".into(),
            data_gib: peregrine_runtime::DEFAULT_DATA_GIB,
            skip_launcher: false,
            key_hints: false,
            sound: true,
            clipboard: true,
        }
    }
}

impl Settings {
    /// 读实例的设置。没有文件时是默认值；文件坏了也用默认值（记一条警告），不让播放器因此打不开。
    pub fn load(instance: &Path) -> Settings {
        let path = instance.join(FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Settings::default(),
            Err(e) => {
                log::warn!("读不了启动设置 {}：{e}，用默认设置", path.display());
                return Settings::default();
            }
        };
        match serde_json::from_str::<Settings>(&text) {
            Ok(settings) => settings.sanitized(),
            Err(e) => {
                log::warn!("启动设置 {} 有问题：{e}，用默认设置", path.display());
                Settings::default()
            }
        }
    }

    /// 先写临时文件再改名，写到一半断电也不会留下半个文件。
    pub fn save(&self, instance: &Path) -> Result<()> {
        std::fs::create_dir_all(instance).with_context(|| format!("创建实例目录 {}", instance.display()))?;
        let path = instance.join(FILE);
        let temp = instance.join(format!("{FILE}.tmp"));
        let text = serde_json::to_string_pretty(self)?;
        std::fs::write(&temp, text + "\n").with_context(|| format!("写 {}", temp.display()))?;
        std::fs::rename(&temp, &path).with_context(|| format!("写 {}", path.display()))?;
        Ok(())
    }

    /// 手改坏的值拉回能用的范围。
    fn sanitized(mut self) -> Settings {
        self.memory_mb = self.memory_mb.clamp(1024, 65536);
        self.cpus = self.cpus.map(|n| n.clamp(1, 64));
        self.refresh_hz = self.refresh_hz.map(|hz| hz.clamp(24, 480));
        self.data_gib = self.data_gib.clamp(4, 4096);
        if !["auto", "gfxstream", "software"].contains(&self.gpu.as_str()) {
            self.gpu = "auto".into();
        }
        if !["auto", "on", "off"].contains(&self.host_boost.as_str()) {
            self.host_boost = "auto".into();
        }
        self
    }

    pub fn resolve(&self, screen: Option<&ScreenInfo>) -> Resolved {
        let short = self.clarity.short_side(screen);
        let long = short * 16 / 9;
        let (width, height) = if self.portrait { (short, long) } else { (long, short) };
        Resolved { width, height, density: density_for(short) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(width: f64, height: f64, scale: f64) -> ScreenInfo {
        ScreenInfo { width, height, scale }
    }

    #[test]
    fn auto_clarity_follows_the_screen_scale() {
        // 2560×1440 的屏按 2 倍显示（这台 Mac 外接的屏）：全屏正好 2560×1440，一比一。
        let mac = Settings::default().resolve(Some(&screen(1280.0, 720.0, 2.0)));
        assert_eq!(mac, Resolved { width: 2560, height: 1440, density: 480 });
        // MacBook 的 16:10 屏（3024×1964）：放得下 3024×1701，到上限 1440。
        assert_eq!(Settings::default().resolve(Some(&screen(1512.0, 982.0, 2.0))).height, 1440);
        // 不缩放的 1080p 屏：1920×1080；1366×768 的老屏：720p。读不到屏幕时也是 720p。
        assert_eq!(Settings::default().resolve(Some(&screen(1920.0, 1080.0, 1.0))).height, 1080);
        assert_eq!(Settings::default().resolve(Some(&screen(1366.0, 768.0, 1.0))).height, 720);
        assert_eq!(Settings::default().resolve(None), Resolved { width: 1280, height: 720, density: 240 });
        // 4K 屏 150% 缩放、5K 屏 2 倍缩放：都到上限 1440，4K 要自己选。
        assert_eq!(Settings::default().resolve(Some(&screen(2560.0, 1440.0, 1.5))).height, 1440);
        assert_eq!(Settings::default().resolve(Some(&screen(2560.0, 1440.0, 2.0))).height, 1440);
        assert_eq!(Settings::default().resolve(Some(&screen(1920.0, 1080.0, 4.0))).height, 1440);
        // 1920×1200 的 16:10 屏：宽度先满，1920×1080。
        assert_eq!(Settings::default().resolve(Some(&screen(1920.0, 1200.0, 1.0))).height, 1080);
    }

    #[test]
    fn presets_keep_the_layout_and_turn_for_portrait() {
        let mut s = Settings { clarity: Clarity::P1080, ..Settings::default() };
        assert_eq!(s.resolve(None), Resolved { width: 1920, height: 1080, density: 360 });
        s.portrait = true;
        assert_eq!(s.resolve(None), Resolved { width: 1080, height: 1920, density: 360 });
        s.clarity = Clarity::P1440;
        assert_eq!(s.resolve(None).density, 480);
    }

    #[test]
    fn saved_settings_round_trip_and_bad_files_fall_back() {
        let dir = std::env::temp_dir().join(format!("peregrine-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(Settings::load(&dir), Settings::default(), "没有文件时是默认值");
        let custom = Settings {
            clarity: Clarity::P1440,
            refresh_hz: Some(120),
            memory_mb: 8192,
            cpus: Some(6),
            skip_launcher: true,
            ..Settings::default()
        };
        custom.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir), custom);
        let text = std::fs::read_to_string(dir.join(FILE)).unwrap();
        assert!(text.contains("\"clarity\": \"1440p\""), "{text}");

        // 少了字段用默认值，值越界拉回范围，坏文件整个用默认值。
        std::fs::write(dir.join(FILE), r#"{"clarity":"1080p","memory_mb":1,"gpu":"metal"}"#).unwrap();
        let loaded = Settings::load(&dir);
        assert_eq!((loaded.clarity, loaded.memory_mb, loaded.gpu.as_str()), (Clarity::P1080, 1024, "auto"));
        std::fs::write(dir.join(FILE), "{not json").unwrap();
        assert_eq!(Settings::load(&dir), Settings::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_limit_is_half_of_host() {
        assert_eq!(memory_limit_mb(Some(32768)), 16384);
        assert_eq!(memory_limit_mb(Some(16384)), 8192);
        assert_eq!(memory_limit_mb(None), 16384);
    }
}
