//! 界面的公共部分：egui 排版、[`raster`] 在 CPU 上画进 softbuffer，[`theme`] 定外观，[`icons`] 是线条图标。
//!
//! 启动器和播放器窗口都通过 [`Canvas`] 用 egui：窗口事件交给它，需要时让它跑一遍界面代码，再把结果画进
//! 窗口的像素缓冲区（播放器是先画安卓画面、再把界面盖在上面）。

pub mod icons;
pub mod raster;
pub mod theme;

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use egui::epaint::ClippedPrimitive;
use egui::{TextureId, ViewportId};
use winit::event::WindowEvent;
use winit::window::Window;

use raster::Raster;

pub struct Canvas {
    pub ctx: egui::Context,
    state: Option<egui_winit::State>,
    raster: Raster,
    primitives: Vec<ClippedPrimitive>,
    pixels_per_point: f32,
    /// egui 说这一帧画完就可以释放的纹理：画完第一次再释放。
    to_free: Vec<TextureId>,
    /// egui 想在什么时候再跑一次（动画、悬停提示）。
    pub next_repaint: Option<Instant>,
}

impl Canvas {
    pub fn new() -> Canvas {
        let ctx = egui::Context::default();
        theme::setup(&ctx);
        Canvas {
            ctx,
            state: None,
            raster: Raster::default(),
            primitives: Vec::new(),
            pixels_per_point: 1.0,
            to_free: Vec::new(),
            next_repaint: None,
        }
    }

    pub fn attach(&mut self, window: &Window) {
        self.state = Some(egui_winit::State::new(
            self.ctx.clone(),
            ViewportId::ROOT,
            window,
            Some(window.scale_factor() as f32),
            None,
            Some(8192),
        ));
    }

    pub fn detach(&mut self) {
        self.state = None;
    }

    /// 把窗口事件交给 egui；返回要不要重新跑一遍界面。
    pub fn on_event(&mut self, window: &Window, event: &WindowEvent) -> bool {
        self.state.as_mut().is_some_and(|state| state.on_window_event(window, event).repaint)
    }

    /// 跑一遍界面代码，排好版（还没画）。
    pub fn run(&mut self, window: &Window, ui: impl FnMut(&egui::Context)) {
        let Some(state) = &mut self.state else { return };
        let input = state.take_egui_input(window);
        let mut output = self.ctx.run(input, ui);
        state.handle_platform_output(window, std::mem::take(&mut output.platform_output));
        self.finish(output);
    }

    /// 不开窗口跑一遍界面（画成 PNG 用）。
    pub fn run_headless(&mut self, size: egui::Vec2, pixels_per_point: f32, ui: impl FnMut(&egui::Context)) {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            ..Default::default()
        };
        input.viewports.entry(ViewportId::ROOT).or_default().native_pixels_per_point = Some(pixels_per_point);
        let output = self.ctx.run(input, ui);
        self.finish(output);
    }

    fn finish(&mut self, output: egui::FullOutput) {
        self.raster.update(&output.textures_delta);
        self.to_free.extend(output.textures_delta.free);
        self.pixels_per_point = output.pixels_per_point;
        self.primitives = self.ctx.tessellate(output.shapes, output.pixels_per_point);
        let delay = output.viewport_output.get(&ViewportId::ROOT).map_or(Duration::MAX, |v| v.repaint_delay);
        self.next_repaint = (delay < Duration::from_secs(10)).then(|| Instant::now() + delay);
    }

    /// 把最近一次排好的界面画进 `width × height` 的 0RGB 像素（盖在已有内容上面）。可以反复画同一次的结果。
    pub fn paint(&mut self, frame: &mut [u32], width: usize, height: usize) {
        self.raster.paint(frame, width, height, self.pixels_per_point, &self.primitives);
        for id in self.to_free.drain(..) {
            self.raster.free(id);
        }
    }
}

/// 把 0RGB 像素存成 PNG（截图、启动器页面的预览）。
pub fn save_png(pixels: &[u32], width: usize, height: usize, out: &Path) -> Result<()> {
    let file = std::fs::File::create(out).with_context(|| format!("创建 {}", out.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width as u32, height as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    let rgb: Vec<u8> = pixels.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]).collect();
    writer.write_image_data(&rgb)?;
    Ok(())
}
