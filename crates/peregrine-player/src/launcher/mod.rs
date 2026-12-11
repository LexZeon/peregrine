//! 启动器页面：上面一个「快速启动」，下面是设置（清晰度、刷新率、内存……），改完存进实例的
//! `player.json` 再启动。
//!
//! 它和播放器窗口共用一个 winit 事件循环（winit 一个进程只允许建一次事件循环）：先在上面跑启动器，
//! 选好之后关掉这个窗口、启动虚拟机，再在同一个事件循环上开播放器窗口。界面用 egui 排版，
//! 画面由 [`raster`] 在 CPU 上画进 softbuffer，不需要任何显卡接口。

mod raster;

use std::borrow::Cow;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use egui::{Color32, FontData, FontDefinitions, FontFamily, FontId, RichText, TextStyle, ViewportId};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::platform::run_on_demand::EventLoopExtRunOnDemand;
use winit::window::{Window, WindowId};

use crate::screen::{self, ScreenInfo};
use crate::settings::{Clarity, Settings};
use crate::window::UserEvent;
use raster::Raster;

/// 窗口大小，逻辑点。
const SIZE: (f64, f64) = (540.0, 760.0);
const BACKGROUND: Color32 = Color32::from_rgb(0x14, 0x17, 0x1d);
const ACCENT: Color32 = Color32::from_rgb(0x14, 0xa8, 0x9c);
const MUTED: Color32 = Color32::from_rgb(0x8f, 0x98, 0xa6);
const WARNING: Color32 = Color32::from_rgb(0xf0, 0xb4, 0x4c);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Start,
    Cancel,
}

/// 显示启动器，直到用户点了启动（设置已经存好）或者关掉了窗口。
pub fn run(event_loop: &mut EventLoop<UserEvent>, instance: &Path, image: &Path) -> Result<Choice> {
    let mut app = LauncherApp::new(Page::new(instance, image));
    event_loop.run_app_on_demand(&mut app).context("启动器的事件循环出错")?;
    if let Some(e) = app.error {
        bail!(e);
    }
    match app.page.choice {
        Some(Choice::Start) => {
            app.page.settings.save(instance)?;
            Ok(Choice::Start)
        }
        _ => Ok(Choice::Cancel),
    }
}

/// 不开窗口，把启动器页面直接画成 PNG（测试、文档用）。
pub fn render_png(instance: &Path, image: &Path, out: &Path, pixels_per_point: f32) -> Result<()> {
    let ctx = egui::Context::default();
    setup_style(&ctx);
    let mut page = Page::new(instance, image);
    let size = egui::vec2(SIZE.0 as f32, SIZE.1 as f32);
    let mut raster = Raster::default();
    let (width, height) = ((size.x * pixels_per_point) as usize, (size.y * pixels_per_point) as usize);
    let mut frame = vec![0u32; width * height];
    // 第一帧加载字体、量尺寸，后面几帧才排好版。
    for _ in 0..3 {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            ..Default::default()
        };
        input.viewports.entry(ViewportId::ROOT).or_default().native_pixels_per_point = Some(pixels_per_point);
        let output = ctx.run(input, |ctx| page.ui(ctx));
        raster.update(&output.textures_delta);
        let primitives = ctx.tessellate(output.shapes, output.pixels_per_point);
        frame.fill(pack(BACKGROUND));
        raster.paint(&mut frame, width, height, output.pixels_per_point, &primitives);
        raster.free(&output.textures_delta);
    }
    let file = std::fs::File::create(out).with_context(|| format!("创建 {}", out.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width as u32, height as u32);
    encoder.set_color(png::ColorType::Rgb);
    let mut writer = encoder.write_header()?;
    let rgb: Vec<u8> = frame.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]).collect();
    writer.write_image_data(&rgb)?;
    Ok(())
}

fn pack(c: Color32) -> u32 {
    ((c.r() as u32) << 16) | ((c.g() as u32) << 8) | c.b() as u32
}

/// 页面的状态：正在编辑的设置，和画页面要用的这台电脑的信息。
struct Page {
    settings: Settings,
    instance_name: String,
    instance: PathBuf,
    /// 实例已经建好时数据盘的大小（GiB）；新实例是 `None`，这时数据盘大小还能选。
    existing_data_gib: Option<u64>,
    screen: Option<ScreenInfo>,
    display_hz: Option<u32>,
    host_memory_mb: Option<u64>,
    host_cpus: u32,
    gpu_fix: Option<&'static str>,
    /// 系统镜像还没下载时是镜像目录：这时启动不了，按钮变灰、给出下载方法。
    missing_image: Option<PathBuf>,
    choice: Option<Choice>,
}

impl Page {
    fn new(instance: &Path, image: &Path) -> Page {
        let data = instance.join("userdata.img");
        Page {
            settings: Settings::load(instance),
            instance_name: instance.file_name().map_or_else(|| "default".into(), |n| n.to_string_lossy().into_owned()),
            instance: instance.to_path_buf(),
            existing_data_gib: std::fs::metadata(&data).ok().filter(|m| m.len() > 0).map(|m| m.len() >> 30),
            screen: screen::main_display(),
            display_hz: screen::main_display_refresh_hz(),
            host_memory_mb: screen::host_memory_mb(),
            host_cpus: std::thread::available_parallelism().map_or(4, |n| n.get() as u32),
            gpu_fix: peregrine_vmm::gfxstream::probe().fix,
            missing_image: (!image.join("boot.img").is_file()).then(|| image.to_path_buf()),
            choice: None,
        }
    }

    fn clarity_text(&self, clarity: Clarity) -> String {
        let r = Settings { clarity, ..self.settings.clone() }.resolve(self.screen.as_ref());
        format!("{}　{}×{}", clarity.name(), r.width, r.height)
    }

    /// 安卓会不会用软件渲染（选了软件，或者自动但没有显卡渲染库）。
    fn software(&self) -> bool {
        self.settings.gpu == "software" || (self.settings.gpu == "auto" && self.gpu_fix.is_some())
    }

    fn refresh_text(&self, hz: Option<u32>) -> String {
        match (hz, self.display_hz) {
            (Some(hz), _) => format!("{hz} Hz"),
            // 软件渲染时提高刷新率不更快、只更费 CPU，所以跟显示器时也是 60（见 app.rs）。
            (None, _) if self.software() => "自动（软件渲染时 60 Hz）".into(),
            (None, Some(display)) => format!("跟显示器（{} Hz）", display.clamp(30, 240)),
            (None, None) => "跟显示器".into(),
        }
    }

    fn cpus_text(cpus: Option<u32>) -> String {
        match cpus {
            Some(n) => format!("{n} 核"),
            None => format!("自动（{} 核）", peregrine_runtime::default_cpus()),
        }
    }

    fn gpu_text(gpu: &str) -> &'static str {
        match gpu {
            "gfxstream" => "显卡",
            "software" => "软件（CPU 画）",
            _ => "自动（有显卡渲染库就用显卡）",
        }
    }

    fn boost_text(boost: &str) -> &'static str {
        match boost {
            "on" => "开",
            "off" => "关",
            _ => "自动（Windows 插着电时开）",
        }
    }

    /// 快速启动按钮下面那行：这次会用什么设置启动，一项一段（换行只在两项之间）。
    fn summary(&self) -> Vec<String> {
        let s = &self.settings;
        let r = s.resolve(self.screen.as_ref());
        let gpu = match s.gpu.as_str() {
            "software" => "软件渲染",
            _ if self.gpu_fix.is_some() => "软件渲染（没找到显卡渲染库）",
            _ => "显卡渲染",
        };
        let hz = match (s.refresh_hz, self.display_hz) {
            (Some(hz), _) => hz,
            (None, _) if self.software() => 60,
            (None, display) => display.map_or(60, |hz| hz.clamp(30, 240)),
        };
        vec![
            format!("{}×{}", r.width, r.height),
            format!("{hz} Hz"),
            format!("{} GB 内存", s.memory_mb as f64 / 1024.0),
            format!("{} 核", s.cpus.unwrap_or_else(peregrine_runtime::default_cpus)),
            gpu.into(),
        ]
    }

    fn memory_choices(&self) -> Vec<u64> {
        // 留四分之一给主机自己。
        let limit = self.host_memory_mb.map_or(16384, |mb| mb * 3 / 4);
        let mut choices: Vec<u64> =
            [2048, 3072, 4096, 6144, 8192, 12288, 16384, 24576, 32768].into_iter().filter(|&mb| mb <= limit).collect();
        if !choices.contains(&self.settings.memory_mb) {
            choices.push(self.settings.memory_mb);
            choices.sort_unstable();
        }
        choices
    }

    fn ui(&mut self, ctx: &egui::Context) {
        // 底下一栏固定（勾选框和按钮），设置多了只有中间滚动。
        let bottom =
            egui::Frame::new().fill(BACKGROUND).inner_margin(egui::Margin { left: 28, right: 28, top: 10, bottom: 20 });
        egui::TopBottomPanel::bottom("actions").frame(bottom).show_separator_line(true).show(ctx, |ui| {
            ui.checkbox(&mut self.settings.skip_launcher, "下次直接快速启动（想回到这一页：按住 Shift 打开）");
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let start = egui::Button::new(RichText::new("保存并启动").strong().color(Color32::WHITE))
                    .fill(ACCENT)
                    .corner_radius(8.0);
                if ui
                    .add_enabled_ui(self.missing_image.is_none(), |ui| ui.add_sized([132.0, 36.0], start))
                    .inner
                    .clicked()
                {
                    self.choice = Some(Choice::Start);
                }
                if ui.add_sized([88.0, 36.0], egui::Button::new("取消").corner_radius(8.0)).clicked() {
                    self.choice = Some(Choice::Cancel);
                }
                if ui.add_sized([88.0, 36.0], egui::Button::new("恢复默认").corner_radius(8.0)).clicked() {
                    self.settings = Settings::default();
                }
            });
        });

        let frame =
            egui::Frame::new().fill(BACKGROUND).inner_margin(egui::Margin { left: 28, right: 28, top: 22, bottom: 0 });
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Peregrine").size(28.0).strong().color(Color32::WHITE));
                ui.add_space(6.0);
                ui.label(RichText::new("安卓模拟器").size(15.0).color(MUTED));
            });
            ui.label(RichText::new(format!("实例：{}", self.instance_name)).color(MUTED));
            ui.add_space(16.0);

            let quick = egui::Button::new(RichText::new("快速启动").size(21.0).strong().color(Color32::WHITE))
                .fill(ACCENT)
                .corner_radius(10.0);
            let width = ui.available_width();
            if ui.add_enabled_ui(self.missing_image.is_none(), |ui| ui.add_sized([width, 54.0], quick)).inner.clicked()
            {
                self.choice = Some(Choice::Start);
            }
            ui.add_space(6.0);
            if let Some(image) = &self.missing_image {
                let text = format!(
                    "{} 里还没有安卓系统镜像，先在终端运行 peregrine image fetch 下载（约 1.3 GB），再打开这里",
                    image.display()
                );
                ui.label(RichText::new(text).size(13.0).color(WARNING));
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for (i, part) in self.summary().into_iter().enumerate() {
                    if i > 0 {
                        ui.label(RichText::new("·").size(13.0).color(MUTED));
                    }
                    ui.label(RichText::new(part).size(13.0).color(MUTED));
                }
            });
            ui.add_space(14.0);
            ui.separator();
            ui.add_space(6.0);
            ui.label(RichText::new("设置").size(18.0).strong().color(Color32::WHITE));
            ui.add_space(6.0);
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.settings_grid(ui));
        });
    }

    fn settings_grid(&mut self, ui: &mut egui::Ui) {
        let combo_width = 300.0;
        egui::Grid::new("settings").num_columns(2).spacing([18.0, 12.0]).show(ui, |ui| {
            ui.label("清晰度");
            ui.vertical(|ui| {
                let current = self.clarity_text(self.settings.clarity);
                let texts: Vec<(Clarity, String)> = Clarity::ALL.iter().map(|&c| (c, self.clarity_text(c))).collect();
                egui::ComboBox::from_id_salt("clarity").width(combo_width).selected_text(current).show_ui(ui, |ui| {
                    for (clarity, text) in texts {
                        ui.selectable_value(&mut self.settings.clarity, clarity, text);
                    }
                });
                ui.label(
                    RichText::new("越清晰越吃显卡；游戏卡的话降一档。自动 = 窗口里一个像素对一个像素")
                        .size(12.0)
                        .color(MUTED),
                );
            });
            ui.end_row();

            ui.label("方向");
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.settings.portrait, false, "横屏（游戏）");
                ui.radio_value(&mut self.settings.portrait, true, "竖屏（手机应用）");
            });
            ui.end_row();

            ui.label("刷新率");
            let refresh = self.refresh_text(self.settings.refresh_hz);
            let options: Vec<(Option<u32>, String)> =
                [None, Some(60), Some(90), Some(120), Some(144), Some(165), Some(240)]
                    .into_iter()
                    .map(|hz| (hz, self.refresh_text(hz)))
                    .collect();
            egui::ComboBox::from_id_salt("refresh").width(combo_width).selected_text(refresh).show_ui(ui, |ui| {
                for (hz, text) in options {
                    ui.selectable_value(&mut self.settings.refresh_hz, hz, text);
                }
            });
            ui.end_row();

            ui.label("内存");
            let memory = self.memory_choices();
            egui::ComboBox::from_id_salt("memory")
                .width(combo_width)
                .selected_text(format!("{} GB", self.settings.memory_mb as f64 / 1024.0))
                .show_ui(ui, |ui| {
                    for mb in memory {
                        let hint = if mb >= 8192 { "（大型游戏推荐）" } else { "" };
                        ui.selectable_value(
                            &mut self.settings.memory_mb,
                            mb,
                            format!("{} GB{hint}", mb as f64 / 1024.0),
                        );
                    }
                });
            ui.end_row();

            ui.label("CPU");
            egui::ComboBox::from_id_salt("cpus")
                .width(combo_width)
                .selected_text(Page::cpus_text(self.settings.cpus))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.settings.cpus, None, Page::cpus_text(None));
                    for n in 2..=self.host_cpus.min(16) {
                        ui.selectable_value(&mut self.settings.cpus, Some(n), Page::cpus_text(Some(n)));
                    }
                });
            ui.end_row();

            ui.label("渲染");
            ui.vertical(|ui| {
                egui::ComboBox::from_id_salt("gpu")
                    .width(combo_width)
                    .selected_text(Page::gpu_text(&self.settings.gpu))
                    .show_ui(ui, |ui| {
                        for gpu in ["auto", "gfxstream", "software"] {
                            ui.selectable_value(&mut self.settings.gpu, gpu.to_string(), Page::gpu_text(gpu));
                        }
                    });
                if let (Some(fix), false) = (self.gpu_fix, self.settings.gpu == "software") {
                    ui.label(RichText::new(fix).size(12.0).color(WARNING));
                }
            });
            ui.end_row();

            ui.label("性能保持");
            egui::ComboBox::from_id_salt("boost")
                .width(combo_width)
                .selected_text(Page::boost_text(&self.settings.host_boost))
                .show_ui(ui, |ui| {
                    for boost in ["auto", "on", "off"] {
                        ui.selectable_value(&mut self.settings.host_boost, boost.to_string(), Page::boost_text(boost));
                    }
                });
            ui.end_row();

            ui.label("数据盘");
            match self.existing_data_gib {
                Some(gib) => {
                    ui.label(RichText::new(format!("{gib} GB（这台安卓已经建好，不能再改）")).color(MUTED));
                }
                None => {
                    egui::ComboBox::from_id_salt("data")
                        .width(combo_width)
                        .selected_text(format!("{} GB", self.settings.data_gib))
                        .show_ui(ui, |ui| {
                            for gib in [32, 64, 128, 256, 512] {
                                let text = format!("{gib} GB（用多少占多少）");
                                ui.selectable_value(&mut self.settings.data_gib, gib, text);
                            }
                        });
                }
            }
            ui.end_row();
        });
        ui.add_space(10.0);
        let path = self.instance.join(crate::settings::FILE);
        ui.label(RichText::new(format!("设置保存在 {}，命令行参数优先", path.display())).size(11.0).color(MUTED));
    }
}

fn setup_style(ctx: &egui::Context) {
    install_fonts(ctx);
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Heading, FontId::proportional(22.0)),
            (TextStyle::Body, FontId::proportional(15.0)),
            (TextStyle::Button, FontId::proportional(15.0)),
            (TextStyle::Monospace, FontId::monospace(14.0)),
            (TextStyle::Small, FontId::proportional(12.0)),
        ]
        .into();
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.interact_size.y = 30.0;
        style.visuals.selection.bg_fill = ACCENT;
        style.visuals.panel_fill = BACKGROUND;
        style.visuals.window_fill = Color32::from_rgb(0x1e, 0x22, 0x2a);
    });
}

/// egui 自带的字体没有中文：用系统里的中文字体，排在最前面。
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    match chinese_font() {
        Some((path, bytes)) => {
            log::debug!("启动器字体：{}", path.display());
            let tweak = egui::FontTweak { y_offset_factor: centering_offset(&bytes), ..Default::default() };
            let data = FontData { font: Cow::Owned(bytes), index: 0, tweak };
            fonts.font_data.insert("chinese".into(), Arc::new(data));
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                fonts.families.entry(family).or_default().insert(0, "chinese".into());
            }
        }
        None => log::warn!("没找到中文字体，启动器里的中文会显示成方框"),
    }
    ctx.set_fonts(fonts);
}

/// egui 的行高 = 字高 + 行距，字画在行的最上面：行距大的字体（冬青黑体、微软雅黑都是）字会偏上半个行距。
/// 往下挪这么多（以字号为单位），字就在行的正中。
fn centering_offset(bytes: &[u8]) -> f32 {
    use ab_glyph::Font;
    let Ok(font) = ab_glyph::FontRef::try_from_slice_and_index(bytes, 0) else { return 0.0 };
    let height = font.ascent_unscaled() - font.descent_unscaled();
    if height <= 0.0 {
        return 0.0;
    }
    (font.line_gap_unscaled() / height / 2.0).clamp(0.0, 0.4)
}

fn chinese_font() -> Option<(PathBuf, Vec<u8>)> {
    let candidates: Vec<PathBuf> = if cfg!(target_os = "macos") {
        ["Hiragino Sans GB.ttc", "STHeiti Medium.ttc", "STHeiti Light.ttc"]
            .iter()
            .map(|name| Path::new("/System/Library/Fonts").join(name))
            .collect()
    } else if cfg!(windows) {
        let windows = std::env::var_os("WINDIR").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        ["msyh.ttc", "msyhl.ttc", "Deng.ttf", "simhei.ttf", "simsun.ttc"]
            .iter()
            .map(|name| windows.join("Fonts").join(name))
            .collect()
    } else {
        Vec::new()
    };
    candidates.into_iter().find_map(|path| std::fs::read(&path).ok().map(|bytes| (path, bytes)))
}

type Surface = softbuffer::Surface<Arc<Window>, Arc<Window>>;

struct LauncherApp {
    page: Page,
    ctx: egui::Context,
    state: Option<egui_winit::State>,
    window: Option<Arc<Window>>,
    surface: Option<Surface>,
    raster: Raster,
    next_repaint: Option<Instant>,
    error: Option<String>,
    frames: u32,
    /// 测试用（环境变量 `PEREGRINE_LAUNCHER_AUTOSTART=1`）：画完两帧自己点「快速启动」，
    /// 自动化测试能走一遍「启动器 → 播放器窗口」这条路。
    autostart: bool,
}

impl LauncherApp {
    fn new(page: Page) -> LauncherApp {
        let ctx = egui::Context::default();
        setup_style(&ctx);
        LauncherApp {
            page,
            ctx,
            state: None,
            window: None,
            surface: None,
            raster: Raster::default(),
            next_repaint: None,
            error: None,
            frames: 0,
            autostart: std::env::var_os("PEREGRINE_LAUNCHER_AUTOSTART").is_some_and(|v| v == "1"),
        }
    }

    fn open(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        // 矮的屏幕（1366×768 的笔记本、按 2 倍显示的 1440p）放不下 760 点高：Windows 不会替我们缩，
        // 底下的按钮会跑到屏幕外面。中间的设置能滚动，窗口矮一些不要紧。
        let height = self.page.screen.map_or(SIZE.1, |s| SIZE.1.min(s.height * 0.85).max(420.0));
        let attributes = Window::default_attributes()
            .with_title(format!("Peregrine · {}", self.page.instance_name))
            .with_inner_size(LogicalSize::new(SIZE.0, height))
            .with_min_inner_size(LogicalSize::new(460.0, 420.0))
            .with_window_icon(crate::icon::window_icon());
        #[cfg(windows)]
        let attributes = {
            use winit::platform::windows::WindowAttributesExtWindows;
            attributes.with_taskbar_icon(crate::icon::window_icon())
        };
        let window = Arc::new(event_loop.create_window(attributes)?);
        let context = softbuffer::Context::new(window.clone()).map_err(|e| anyhow!("创建绘图上下文失败: {e}"))?;
        let surface = Surface::new(&context, window.clone()).map_err(|e| anyhow!("创建绘图表面失败: {e}"))?;
        let state = egui_winit::State::new(
            self.ctx.clone(),
            ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            Some(8192),
        );
        window.request_redraw();
        self.state = Some(state);
        self.surface = Some(surface);
        self.window = Some(window);
        Ok(())
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let (Some(window), Some(state), Some(surface)) = (&self.window, &mut self.state, &mut self.surface) else {
            return Ok(());
        };
        let input = state.take_egui_input(window);
        let page = &mut self.page;
        let output = self.ctx.run(input, |ctx| page.ui(ctx));
        state.handle_platform_output(window, output.platform_output);
        if self.page.choice.is_some() {
            self.close(event_loop);
            return Ok(());
        }
        self.raster.update(&output.textures_delta);
        let primitives = self.ctx.tessellate(output.shapes, output.pixels_per_point);
        let size = window.inner_size();
        if let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) {
            let started = Instant::now();
            surface.resize(w, h).map_err(|e| anyhow!("调整绘图表面大小失败: {e}"))?;
            let mut buffer = surface.buffer_mut().map_err(|e| anyhow!("取绘图缓冲区失败: {e}"))?;
            buffer.fill(pack(BACKGROUND));
            self.raster.paint(
                &mut buffer,
                size.width as usize,
                size.height as usize,
                output.pixels_per_point,
                &primitives,
            );
            buffer.present().map_err(|e| anyhow!("显示失败: {e}"))?;
            self.frames += 1;
            let level = if self.frames == 1 { log::Level::Info } else { log::Level::Debug };
            log::log!(level, "启动器第 {} 帧：{}×{}，{:?}", self.frames, size.width, size.height, started.elapsed());
            if self.autostart && self.frames >= 2 && self.page.missing_image.is_none() {
                log::info!("PEREGRINE_LAUNCHER_AUTOSTART：自动点「快速启动」");
                self.page.choice = Some(Choice::Start);
                window.request_redraw();
            }
        }
        self.raster.free(&output.textures_delta);
        let delay = output.viewport_output.get(&ViewportId::ROOT).map_or(Duration::MAX, |v| v.repaint_delay);
        self.next_repaint = (delay < Duration::from_secs(10)).then(|| Instant::now() + delay);
        Ok(())
    }

    fn close(&mut self, event_loop: &ActiveEventLoop) {
        // 先把窗口放掉：事件循环一停，窗口要马上消失，不能等播放器窗口出来。
        self.state = None;
        self.surface = None;
        self.window = None;
        event_loop.exit();
    }
}

impl ApplicationHandler<UserEvent> for LauncherApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() && self.page.choice.is_none() {
            if let Err(e) = self.open(event_loop) {
                self.error = Some(format!("{e:#}"));
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let (Some(window), Some(state)) = (&self.window, &mut self.state) else { return };
        let response = state.on_window_event(window, &event);
        match event {
            WindowEvent::CloseRequested => {
                self.page.choice = Some(Choice::Cancel);
                self.close(event_loop);
                return;
            }
            WindowEvent::RedrawRequested => {
                if let Err(e) = self.redraw(event_loop) {
                    self.error = Some(format!("{e:#}"));
                    self.close(event_loop);
                }
                return;
            }
            _ => {}
        }
        if response.repaint {
            window.request_redraw();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        match self.next_repaint {
            Some(at) if at <= Instant::now() => {
                self.next_repaint = None;
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            Some(at) => event_loop.set_control_flow(ControlFlow::WaitUntil(at)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}
