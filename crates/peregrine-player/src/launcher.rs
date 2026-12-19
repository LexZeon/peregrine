//! 启动器页面：上面一个「快速启动」，下面是设置（清晰度、刷新率、内存……），改完存进实例的
//! `player.json` 再启动。
//!
//! 右上角选哪台安卓（多开时每台各开一个播放器进程），下面一行可以新建、复制、改名、删除（进废纸篓）。
//!
//! 它和播放器窗口共用一个 winit 事件循环（winit 一个进程只允许建一次事件循环）：先在上面跑启动器，
//! 选好之后关掉这个窗口、启动虚拟机，再在同一个事件循环上开播放器窗口。界面和播放器的侧边栏、键位编辑
//! 共用 [`crate::ui`] 的样式和画法。

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use egui::RichText;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::platform::run_on_demand::EventLoopExtRunOnDemand;
use winit::window::{Window, WindowId};

use peregrine_runtime::image_fetch::{self, Step, VERIFIED_BUILD};
use peregrine_runtime::instances::{self, Instance};

use crate::menu::Command;
use crate::screen::{self, ScreenInfo};
use crate::settings::{Clarity, Settings};
use crate::ui::theme::{self, BG, DANGER, MUTED, SURFACE, TEXT, WARNING};
use crate::ui::Canvas;
use crate::window::UserEvent;

/// 窗口大小，逻辑点。
const SIZE: (f64, f64) = (540.0, 760.0);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    /// 启动这一台（实例目录）。
    Start(PathBuf),
    Cancel,
}

/// 显示启动器，直到用户点了启动（设置已经存好）或者关掉了窗口。
pub fn run(event_loop: &mut EventLoop<UserEvent>, instance: &Path, image: &Path) -> Result<Choice> {
    let mut app = LauncherApp::new(Page::new(instance, image));
    event_loop.run_app_on_demand(&mut app).context("启动器的事件循环出错")?;
    if let Some(e) = app.error {
        bail!(e);
    }
    match app.page.choice.take() {
        Some(Choice::Start(dir)) => {
            app.page.settings.save(&dir)?;
            Ok(Choice::Start(dir))
        }
        _ => Ok(Choice::Cancel),
    }
}

/// 没指定哪台时开哪台：default；它已经在别的窗口里运行时，换最近用过的、没在运行的那台。
pub fn pick_instance() -> Option<PathBuf> {
    let default = peregrine_runtime::paths::default_instance_dir()?;
    if instances::running(&default).is_none() {
        return Some(default);
    }
    Some(instances::list().into_iter().find(|i| i.running.is_none()).map_or(default, |i| i.dir))
}

/// 启动器里正在做的实例管理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Manage {
    New,
    Copy,
    Rename,
    Delete,
}

/// 把一台安卓放进废纸篓（macOS；别处直接删）。先拿锁：正在运行的不动。
fn trash(dir: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSFileManager, NSString, NSURL};
        let lock = instances::Lock::acquire(dir)?;
        // SAFETY：普通的 Foundation 调用，参数都是有效对象。
        let result = unsafe {
            let url = NSURL::fileURLWithPath(&NSString::from_str(&dir.to_string_lossy()));
            NSFileManager::defaultManager().trashItemAtURL_resultingItemURL_error(&url, None)
        };
        drop(lock);
        result.map_err(|e| anyhow!("放进废纸篓失败：{}", e.localizedDescription()))
    }
    #[cfg(not(target_os = "macos"))]
    instances::delete(dir)
}

/// 镜像目录 `image` 不齐时给用户看的说明（齐了是 `None`）。`in_launcher`：在启动器页面上显示（否则是命令行参数指的目录出错）。
pub fn image_problem(image: &Path, in_launcher: bool) -> Option<String> {
    use peregrine_runtime::paths::{check_image, default_image_dir, ImageCheck};
    let dir = image.display();
    let fetch = match default_image_dir() {
        Some(default) if default == image => "peregrine image fetch".to_string(),
        _ => format!("peregrine image fetch --dest {dir}"),
    };
    let (zh_then, en_then) = if in_launcher {
        ("，再打开这里", ", then open this again")
    } else {
        ("，或者用 --image 指向完整的镜像目录", ", or point --image at a complete image folder")
    };
    if in_launcher {
        // 启动器上有「下载安卓系统镜像」按钮，不用让用户去终端。
        return match check_image(image) {
            ImageCheck::Ready => None,
            ImageCheck::Absent => Some(t!(
                "还没有安卓系统镜像。点上面的按钮从谷歌的 ci.android.com 下载（约 1.3 GB，解压后约 2 GB）".to_string(),
                "There is no Android system image yet. Click the button above to download it from Google's \
                 ci.android.com (about 1.3 GB, about 2 GB unpacked)"
                    .to_string()
            )),
            ImageCheck::Incomplete(missing) => Some(t!(
                format!(
                    "{dir} 里的安卓系统镜像不全，缺 {}（可能解压到一半，或者拷漏了）。点上面的按钮重新下载补齐",
                    missing.join("、")
                ),
                format!(
                    "The Android system image in {dir} is incomplete: {} missing (unpacking may have stopped \
                     halfway, or files were left out when copying). Click the button above to download it again",
                    missing.join(", ")
                )
            )),
        };
    }
    match check_image(image) {
        ImageCheck::Ready => None,
        ImageCheck::Absent => Some(t!(
            format!("{dir} 里还没有安卓系统镜像，先在终端运行 {fetch} 下载（约 1.3 GB）{zh_then}"),
            format!(
                "There is no Android system image in {dir} yet. Run {fetch} in a terminal to download it \
                 (about 1.3 GB){en_then}"
            )
        )),
        ImageCheck::Incomplete(missing) => Some(t!(
            format!(
                "{dir} 里的安卓系统镜像不全，缺 {}（可能解压到一半，或者拷漏了）。在终端运行 {fetch} 重新下载补齐{zh_then}",
                missing.join("、")
            ),
            format!(
                "The Android system image in {dir} is incomplete: {} missing (unpacking may have stopped \
                 halfway, or files were left out when copying). Run {fetch} in a terminal to download it again{en_then}",
                missing.join(", ")
            )
        )),
    }
}

/// 不开窗口，把启动器页面直接画成 PNG（测试、文档用）。
pub fn render_png(instance: &Path, image: &Path, out: &Path, pixels_per_point: f32) -> Result<()> {
    let mut canvas = Canvas::new();
    let mut page = Page::new(instance, image);
    let size = egui::vec2(SIZE.0 as f32, SIZE.1 as f32);
    let (width, height) = ((size.x * pixels_per_point) as usize, (size.y * pixels_per_point) as usize);
    let mut frame = vec![0u32; width * height];
    // 第一帧加载字体、量尺寸，后面几帧才排好版。
    for _ in 0..3 {
        canvas.run_headless(size, pixels_per_point, |ctx| page.ui(ctx));
        frame.fill(theme::pack(BG));
        canvas.paint(&mut frame, width, height);
    }
    crate::ui::save_png(&frame, width, height, out)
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
    /// 用不了显卡渲染时怎么补（缺 gfxstream 的库或 MoltenVK）；能用是 `None`。
    gpu_fix: Option<GpuMissing>,
    /// 系统镜像还没下载时是镜像目录：这时启动不了，按钮变灰、给出下载方法。
    image: PathBuf,
    /// 镜像目录齐了，可以启动。
    image_ready: bool,
    /// 正在（或刚才）下载系统镜像：后台线程写进度，界面每帧读。
    download: Option<Arc<Mutex<Download>>>,
    choice: Option<Choice>,
    /// 所有安卓（最近用过的在前），选单和管理按钮用。
    instances: Vec<Instance>,
    /// 这一台正在别的窗口（或命令行）里运行：不能再启动它。
    running: bool,
    /// 正在新建、复制、改名还是删除，和输入的名字、出的错。
    manage: Option<Manage>,
    name_input: String,
    manage_error: Option<String>,
    /// 名字输入框刚出现：让它拿到键盘焦点（改名、复制时框里已经填了字）。
    focus_name: bool,
    /// 换了一台：窗口标题要跟着改。
    title_changed: bool,
}

impl Page {
    fn new(instance: &Path, image: &Path) -> Page {
        let mut page = Page {
            settings: Settings::default(),
            instance_name: String::new(),
            instance: PathBuf::new(),
            existing_data_gib: None,
            screen: screen::main_display(),
            display_hz: screen::main_display_refresh_hz(),
            host_memory_mb: screen::host_memory_mb(),
            host_cpus: std::thread::available_parallelism().map_or(4, |n| n.get() as u32),
            gpu_fix: GpuMissing::probe(),
            image: image.to_path_buf(),
            image_ready: image_problem(image, true).is_none(),
            download: None,
            choice: None,
            instances: Vec::new(),
            running: false,
            manage: None,
            name_input: String::new(),
            manage_error: None,
            focus_name: false,
            title_changed: false,
        };
        page.switch_to(instance);
        page
    }

    /// 换成显示、编辑另一台安卓的设置。
    fn switch_to(&mut self, instance: &Path) {
        let data = instance.join("userdata.img");
        self.settings = Settings::load(instance);
        self.instance_name = instance.file_name().map_or_else(|| "default".into(), |n| n.to_string_lossy().into_owned());
        self.instance = instance.to_path_buf();
        self.existing_data_gib = std::fs::metadata(&data).ok().filter(|m| m.len() > 0).map(|m| m.len() >> 30);
        self.running = instances::running(instance).is_some();
        self.instances = instances::list();
        self.manage = None;
        self.manage_error = None;
        self.title_changed = true;
    }

    /// 没有系统镜像时，快速启动的位置换成「下载安卓系统镜像」和它的进度条。
    fn image_download(&mut self, ui: &mut egui::Ui, width: f32) {
        let state = self.download.as_ref().map(|d| {
            let d = d.lock().unwrap();
            (d.step, d.error.clone(), d.done)
        });
        match state {
            Some((_, _, true)) => {
                self.download = None;
                self.image_ready = image_problem(&self.image, true).is_none();
                ui.ctx().request_repaint();
                ui.add_space(52.0);
            }
            Some((step, None, false)) => {
                let mb = |b: u64| b / 1_000_000;
                let (fraction, text) = match step {
                    Some(Step::Download { done, total: Some(total) }) if total > 0 => (
                        done as f32 / total as f32,
                        t!(
                            format!("正在下载安卓系统镜像：{} / {} MB", mb(done), mb(total)),
                            format!("Downloading the Android system image: {} / {} MB", mb(done), mb(total))
                        ),
                    ),
                    Some(Step::Download { done, .. }) => (
                        0.0,
                        t!(
                            format!("正在下载安卓系统镜像：{} MB", mb(done)),
                            format!("Downloading the Android system image: {} MB", mb(done))
                        ),
                    ),
                    Some(Step::Unpack) => (
                        1.0,
                        t!("正在解压（约半分钟）…", "Unpacking (about half a minute)…").to_string(),
                    ),
                    _ => (0.0, t!("正在连接 ci.android.com…", "Connecting to ci.android.com…").to_string()),
                };
                let bar = egui::ProgressBar::new(fraction.clamp(0.0, 1.0))
                    .text(RichText::new(text).size(14.0).color(TEXT))
                    .corner_radius(theme::RADIUS_LARGE)
                    .animate(matches!(step, Some(Step::Unpack) | None | Some(Step::Start)));
                ui.add_sized([width, 52.0], bar);
                ui.ctx().request_repaint_after(Duration::from_millis(250));
            }
            _ => {
                let label = t!("下载安卓系统镜像（约 1.3 GB）", "Download the Android system image (about 1.3 GB)");
                let button = theme::primary(label, 19.0).corner_radius(theme::RADIUS_LARGE);
                if ui.add_sized([width, 52.0], button).clicked() {
                    self.start_download();
                }
                if let Some((_, Some(error), _)) = state {
                    ui.label(
                        RichText::new(t!(
                            format!("下载没成功：{error}。再点一次会接着下"),
                            format!("The download failed: {error}. Click again to continue where it stopped")
                        ))
                        .size(12.0)
                        .color(DANGER),
                    );
                }
            }
        }
    }

    fn start_download(&mut self) {
        let state = Arc::new(Mutex::new(Download::default()));
        let (shared, image) = (state.clone(), self.image.clone());
        let spawned = std::thread::Builder::new().name("image-fetch".into()).spawn(move || {
            log::info!("启动器：开始下载系统镜像到 {}", image.display());
            let result = image_fetch::fetch(VERIFIED_BUILD, &image, false, false, &|step| {
                shared.lock().unwrap().step = Some(step);
            });
            let mut d = shared.lock().unwrap();
            match result {
                Ok(_) => {
                    log::info!("启动器：系统镜像下好了");
                    d.done = true;
                }
                Err(e) => {
                    log::warn!("启动器：下载系统镜像失败：{e:#}");
                    d.error = Some(format!("{e:#}"));
                }
            }
        });
        if let Err(e) = spawned {
            state.lock().unwrap().error = Some(e.to_string());
        }
        self.download = Some(state);
    }

    fn can_start(&self) -> bool {
        self.image_ready && !self.running
    }

    /// 点了管理里的「确定」。
    fn apply_manage(&mut self, action: Manage) {
        let name = self.name_input.trim().to_string();
        let result = match action {
            Manage::New => instances::create(&name),
            Manage::Copy => instances::copy(&self.instance, &name),
            Manage::Rename => instances::rename(&self.instance, &name),
            Manage::Delete => trash(&self.instance).map(|()| {
                pick_instance().unwrap_or_else(|| self.instance.with_file_name("default"))
            }),
        };
        match result {
            Ok(dir) => {
                log::info!("实例管理：{action:?}「{name}」→ {}", dir.display());
                self.switch_to(&dir);
            }
            Err(e) => self.manage_error = Some(format!("{e:#}")),
        }
    }

    /// 右上角的选单：换哪台安卓。
    fn instance_picker(&mut self, ui: &mut egui::Ui) {
        let label = |i: &Instance| match i.running {
            Some(_) => t!(format!("{}（运行中）", i.name), format!("{} (running)", i.name)),
            None => i.name.clone(),
        };
        let mut picked = None;
        let combo = egui::ComboBox::from_id_salt("instance")
            .selected_text(RichText::new(&self.instance_name).size(13.0))
            .width(150.0)
            .show_ui(ui, |ui| {
                for i in &self.instances {
                    if ui.selectable_label(i.dir == self.instance, label(i)).clicked() {
                        picked = Some(i.dir.clone());
                    }
                }
                if !self.instances.iter().any(|i| i.dir == self.instance) {
                    // 还没建出来的 default（第一次用）。
                    let _ = ui.selectable_label(true, &self.instance_name);
                }
            });
        if combo.response.clicked() {
            // 打开选单时重新看一遍：别的窗口可能刚开了或关了一台。
            self.instances = instances::list();
            self.running = instances::running(&self.instance).is_some();
        }
        if let Some(dir) = picked {
            self.switch_to(&dir);
        }
    }

    /// 选单下面一行：新建、复制、改名、删除。点了以后换成输入名字（删除是确认）的一行。
    fn manage_row(&mut self, ui: &mut egui::Ui) {
        let exists = self.instance.is_dir();
        match self.manage {
            None => {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let mut open = |ui: &mut egui::Ui, action: Manage, text: &str, enabled: bool| {
                        if ui.add_enabled(enabled, theme::quiet(text)).clicked() {
                            self.manage = Some(action);
                            self.manage_error = None;
                            self.focus_name = true;
                            self.name_input = match action {
                                Manage::Rename => self.instance_name.clone(),
                                Manage::Copy => t!(format!("{} 副本", self.instance_name), format!("{} copy", self.instance_name)),
                                _ => String::new(),
                            };
                        }
                    };
                    let idle = exists && !self.running;
                    open(ui, Manage::New, t!("＋ 新建一台", "+ New"), true);
                    open(ui, Manage::Copy, t!("复制", "Copy"), idle);
                    open(ui, Manage::Rename, t!("改名", "Rename"), idle);
                    open(ui, Manage::Delete, t!("删除", "Delete"), idle);
                });
            }
            Some(Manage::Delete) => {
                ui.label(
                    RichText::new(t!(
                        format!("把「{}」连同里面装的应用和数据放进废纸篓？", self.instance_name),
                        format!("Move \"{}\" and all its apps and data to the Trash?", self.instance_name)
                    ))
                    .color(WARNING),
                );
                ui.horizontal(|ui| {
                    if ui.add(theme::primary(t!("放进废纸篓", "Move to Trash"), 13.0)).clicked() {
                        self.apply_manage(Manage::Delete);
                    }
                    if ui.add(theme::quiet(t!("取消", "Cancel"))).clicked() {
                        self.manage = None;
                    }
                });
            }
            Some(action) => {
                let prompt = match action {
                    Manage::New => t!("新的这台叫：", "Name of the new one:"),
                    Manage::Copy => t!("复制出来的叫（应用和数据都带过去）：", "Name of the copy (apps and data come along):"),
                    _ => t!("改名成：", "New name:"),
                };
                ui.label(RichText::new(prompt).size(12.0).color(MUTED));
                ui.horizontal(|ui| {
                    let edit = ui.add(egui::TextEdit::singleline(&mut self.name_input).desired_width(200.0));
                    if std::mem::take(&mut self.focus_name) {
                        edit.request_focus();
                    }
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.add(theme::primary(t!("确定", "OK"), 13.0)).clicked() || enter {
                        self.apply_manage(action);
                    }
                    if ui.add(theme::quiet(t!("取消", "Cancel"))).clicked() {
                        self.manage = None;
                    }
                });
            }
        }
        if let Some(error) = &self.manage_error {
            ui.label(RichText::new(error).size(12.0).color(WARNING));
        }
    }

    fn clarity_text(&self, clarity: Clarity) -> String {
        let r = Settings { clarity, ..self.settings.clone() }.resolve(self.screen.as_ref());
        let mut text = format!("{}　{}×{}", clarity.name(), r.width, r.height);
        if self.clarity_too_big(clarity) {
            text.push_str(t!("（反而更卡）", " (slower)"));
        }
        text
    }

    /// 比全屏时屏幕上的像素还多：缩小显示看不出更清楚，显卡却要多画好几倍。
    fn clarity_too_big(&self, clarity: Clarity) -> bool {
        let short = |clarity: Clarity| {
            let r = Settings { clarity, ..self.settings.clone() }.resolve(self.screen.as_ref());
            r.width.min(r.height)
        };
        self.screen.is_some() && short(clarity) > short(Clarity::Auto)
    }

    /// 这个刷新率不会更流畅、只会多耗电脑的时候，说一下为什么（没问题是 `None`）。
    fn refresh_slower(&self, hz: Option<u32>) -> Option<&'static str> {
        let hz = hz?;
        if self.software() && hz > 60 {
            return Some(t!("（软件渲染时反而更卡）", " (slower with software rendering)"));
        }
        match self.display_hz {
            Some(display) if hz > display => {
                Some(t!("（超过显示器，反而更卡）", " (above the display: slower)"))
            }
            _ => None,
        }
    }

    /// 安卓会不会用软件渲染（选了软件，或者自动但没有显卡渲染库）。
    fn software(&self) -> bool {
        self.settings.gpu == "software" || (self.settings.gpu == "auto" && self.gpu_fix.is_some())
    }

    fn refresh_text(&self, hz: Option<u32>) -> String {
        match (hz, self.display_hz) {
            (Some(n), _) => format!("{n} Hz{}", self.refresh_slower(hz).unwrap_or("")),
            // 软件渲染时提高刷新率不更快、只更费 CPU，所以跟显示器时也是 60（见 app.rs）。
            (None, _) if self.software() => t!("自动（软件渲染时 60 Hz）", "Auto (60 Hz with software rendering)").into(),
            (None, Some(display)) => {
                let hz = display.clamp(30, 240);
                t!(format!("跟显示器（{hz} Hz）"), format!("Match display ({hz} Hz)"))
            }
            (None, None) => t!("跟显示器", "Match display").into(),
        }
    }

    fn cpus_text(cpus: Option<u32>) -> String {
        match cpus {
            Some(n) => t!(format!("{n} 核"), format!("{n} cores")),
            None => {
                let n = peregrine_runtime::default_cpus();
                t!(format!("自动（{n} 核）"), format!("Auto ({n} cores)"))
            }
        }
    }

    fn gpu_text(gpu: &str) -> &'static str {
        match gpu {
            "gfxstream" => t!("显卡", "GPU"),
            "software" => t!("软件（CPU 画，游戏会很卡）", "Software (CPU; games will be slow)"),
            _ => t!("自动（有显卡渲染库就用显卡）", "Auto (GPU if available)"),
        }
    }

    fn boost_text(boost: &str) -> &'static str {
        match boost {
            // Mac 上实测开不开没有区别（见 AGENTS.md「性能保持」），白占一两个核。
            "on" if cfg!(target_os = "macos") => t!("开（Mac 上测过没用）", "On (no gain measured on Mac)"),
            "on" => t!("开", "On"),
            "off" => t!("关", "Off"),
            _ => t!("自动（Windows 插着电时开）", "Auto (Windows, plugged in)"),
        }
    }

    /// 快速启动按钮下面那行：这次会用什么设置启动，一项一段（换行只在两项之间）。
    fn summary(&self) -> Vec<String> {
        let s = &self.settings;
        let r = s.resolve(self.screen.as_ref());
        let gpu = match s.gpu.as_str() {
            "software" => t!("软件渲染", "Software rendering"),
            _ if self.gpu_fix.is_some() => t!("软件渲染（没找到显卡渲染库）", "Software rendering (GPU renderer not found)"),
            _ => t!("显卡渲染", "GPU rendering"),
        };
        let hz = match (s.refresh_hz, self.display_hz) {
            (Some(hz), _) => hz,
            (None, _) if self.software() => 60,
            (None, display) => display.map_or(60, |hz| hz.clamp(30, 240)),
        };
        let mut items = vec![
            format!("{}×{}", r.width, r.height),
            format!("{hz} Hz"),
            t!(format!("{} GB 内存", s.memory_mb as f64 / 1024.0), format!("{} GB memory", s.memory_mb as f64 / 1024.0)),
            Page::cpus_text(Some(s.cpus.unwrap_or_else(peregrine_runtime::default_cpus))),
            gpu.into(),
        ];
        // 默认有声音，只在关掉时提一句。
        if !s.sound {
            items.push(t!("静音", "Muted").into());
        }
        items
    }

    fn memory_choices(&self) -> Vec<u64> {
        let limit = crate::settings::memory_limit_mb(self.host_memory_mb);
        let mut choices: Vec<u64> =
            [2048, 3072, 4096, 6144, 8192, 12288, 16384, 24576, 32768].into_iter().filter(|&mb| mb <= limit).collect();
        if !choices.contains(&self.settings.memory_mb) {
            choices.push(self.settings.memory_mb);
            choices.sort_unstable();
        }
        choices
    }

    fn ui(&mut self, ctx: &egui::Context) {
        let side = 28;
        // 底下一栏固定（勾选框和按钮），设置多了只有中间滚动。
        let bottom =
            egui::Frame::new().fill(BG).inner_margin(egui::Margin { left: side, right: side, top: 12, bottom: 20 });
        egui::TopBottomPanel::bottom("actions").frame(bottom).show_separator_line(false).show(ctx, |ui| {
            ui.checkbox(
                &mut self.settings.skip_launcher,
                RichText::new(t!(
                    "下次直接快速启动（想回到这一页：按住 Shift 打开）",
                    "Quick start next time (hold Shift while opening to come back here)"
                ))
                .color(MUTED),
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let enabled = self.can_start();
                if ui
                    .add_enabled_ui(enabled, |ui| ui.add_sized([128.0, 36.0], theme::primary(t!("保存并启动", "Save and start"), 14.0)))
                    .inner
                    .clicked()
                {
                    self.choice = Some(Choice::Start(self.instance.clone()));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add_sized([64.0, 36.0], theme::quiet(t!("退出", "Quit"))).clicked() {
                        self.choice = Some(Choice::Cancel);
                    }
                    if ui.add_sized([88.0, 36.0], theme::quiet(t!("恢复默认", "Defaults"))).clicked() {
                        self.settings = Settings::default();
                    }
                });
            });
        });

        let frame =
            egui::Frame::new().fill(BG).inner_margin(egui::Margin { left: side, right: side, top: 26, bottom: 0 });
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Peregrine").size(26.0).strong().color(TEXT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| self.instance_picker(ui));
            });
            ui.label(RichText::new(t!("安卓模拟器", "Android emulator")).size(13.0).color(MUTED));
            ui.add_space(6.0);
            self.manage_row(ui);
            ui.add_space(14.0);

            let width = ui.available_width();
            if self.image_ready {
                let quick = theme::primary(t!("快速启动", "Quick start"), 19.0).corner_radius(theme::RADIUS_LARGE);
                if ui.add_enabled_ui(self.can_start(), |ui| ui.add_sized([width, 52.0], quick)).inner.clicked() {
                    self.choice = Some(Choice::Start(self.instance.clone()));
                }
            } else {
                self.image_download(ui, width);
            }
            ui.add_space(4.0);
            if self.running {
                ui.label(
                    RichText::new(t!(
                        "这台已经在另一个窗口里运行了。想同时开几台：选别的，或者「新建一台」",
                        "This one is already running in another window. To run several at once, pick another or make a new one"
                    ))
                    .size(12.0)
                    .color(WARNING),
                );
            }
            // 每帧现算：切换界面语言后跟着变。
            // 下载中不再说「还没有镜像」：进度条已经说明了。
            let downloading = self.download.as_ref().is_some_and(|d| d.lock().unwrap().error.is_none());
            if let Some(text) = (!self.image_ready && !downloading).then(|| image_problem(&self.image, true)).flatten() {
                ui.label(RichText::new(text).size(12.0).color(WARNING));
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for (i, part) in self.summary().into_iter().enumerate() {
                    if i > 0 {
                        ui.label(RichText::new("·").size(12.0).color(MUTED));
                    }
                    ui.label(RichText::new(part).size(12.0).color(MUTED));
                }
            });
            ui.add_space(22.0);
            ui.label(RichText::new(t!("设置", "Settings")).size(12.0).color(MUTED));
            ui.add_space(2.0);
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                egui::Frame::new()
                    .fill(SURFACE)
                    .corner_radius(theme::RADIUS_LARGE)
                    .inner_margin(egui::Margin::same(16))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        self.settings_grid(ui);
                    });
                ui.add_space(8.0);
                let path = self.instance.join(crate::settings::FILE);
                ui.label(
                    RichText::new(t!(
                        format!("设置保存在 {}，命令行参数优先", path.display()),
                        format!("Saved in {}. Command-line options take precedence", path.display())
                    ))
                    .size(11.0)
                    .color(MUTED),
                );
            });
        });
    }

    fn settings_grid(&mut self, ui: &mut egui::Ui) {
        let combo_width = (ui.available_width() - 90.0).clamp(220.0, 320.0);
        egui::Grid::new("settings").num_columns(2).spacing([20.0, 14.0]).show(ui, |ui| {
            // 语言放第一行，标签两种文字都写：看不懂现在这种的人也找得到。
            ui.label("语言 / Language");
            let current = crate::i18n::choice();
            let mut picked = current;
            egui::ComboBox::from_id_salt("language").width(combo_width).selected_text(current.label()).show_ui(ui, |ui| {
                for choice in crate::i18n::Choice::ALL {
                    ui.selectable_value(&mut picked, choice, choice.label());
                }
            });
            if picked != current {
                crate::i18n::choose(picked);
                crate::menu::rebuild(false, false);
                ui.ctx().request_repaint();
            }
            ui.end_row();

            ui.label(t!("清晰度", "Resolution"));
            ui.vertical(|ui| {
                let current = self.clarity_text(self.settings.clarity);
                let texts: Vec<(Clarity, String)> = Clarity::ALL.iter().map(|&c| (c, self.clarity_text(c))).collect();
                egui::ComboBox::from_id_salt("clarity").width(combo_width).selected_text(current).show_ui(ui, |ui| {
                    for (clarity, text) in texts {
                        ui.selectable_value(&mut self.settings.clarity, clarity, text);
                    }
                });
                if self.clarity_too_big(self.settings.clarity) {
                    ui.label(
                        RichText::new(t!(
                            "比全屏时屏幕上的像素还多：缩小显示看不出更清楚，显卡却要多画好几倍，游戏会更卡。选「自动」刚好",
                            "More pixels than the screen shows in full screen: it won't look sharper, but the GPU draws \
                             several times more and games get slower. Auto is just right"
                        ))
                        .size(12.0)
                        .color(WARNING),
                    );
                } else {
                    ui.label(
                        RichText::new(t!(
                            "越清晰越吃显卡；游戏卡的话降一档。自动 = 全屏时画面不缩放",
                            "Higher is heavier on the GPU; go down one step if games stutter. Auto = no scaling in full screen"
                        ))
                        .size(12.0)
                        .color(MUTED),
                    );
                }
            });
            ui.end_row();

            ui.label(t!("方向", "Orientation"));
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.settings.portrait, false, t!("横屏（游戏）", "Landscape (games)"));
                ui.radio_value(&mut self.settings.portrait, true, t!("竖屏（手机应用）", "Portrait (phone apps)"));
            });
            ui.end_row();

            ui.label(t!("声音", "Sound"));
            ui.checkbox(&mut self.settings.sound, t!("从这台电脑放出安卓的声音", "Play Android's sound on this computer"));
            ui.end_row();

            ui.label(t!("剪贴板", "Clipboard"));
            ui.checkbox(&mut self.settings.clipboard, t!("和电脑共用（只传文字）", "Share with this computer (text only)"));
            ui.end_row();

            ui.label(t!("刷新率", "Refresh rate"));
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

            ui.label(t!("内存", "Memory"));
            ui.vertical(|ui| {
                let memory = self.memory_choices();
                let limit = crate::settings::memory_limit_mb(self.host_memory_mb);
                egui::ComboBox::from_id_salt("memory")
                    .width(combo_width)
                    .selected_text(format!("{} GB", self.settings.memory_mb as f64 / 1024.0))
                    .show_ui(ui, |ui| {
                        for mb in memory {
                            let hint = match mb {
                                _ if mb > limit => t!("（太大，反而更卡）", " (too much: slower)"),
                                8192 => t!("（大型游戏推荐）", " (recommended for big games)"),
                                _ if mb > 8192 => t!("（不会更快）", " (no faster)"),
                                _ => "",
                            };
                            ui.selectable_value(
                                &mut self.settings.memory_mb,
                                mb,
                                format!("{} GB{hint}", mb as f64 / 1024.0),
                            );
                        }
                    });
                if self.settings.memory_mb > limit {
                    ui.label(
                        RichText::new(t!(
                            format!(
                                "超过这台电脑内存的一半，反而更卡：安卓用过的内存不还给电脑，电脑不够用时游戏会卡、\
                                 画面会闪黑。建议 8 GB，最多 {} GB",
                                limit / 1024
                            ),
                            format!(
                                "More than half of this computer's memory, which makes things slower: memory Android \
                                 has used is not given back, and when the computer runs short, games stutter and the \
                                 picture can flash black. 8 GB is recommended, {} GB at most",
                                limit / 1024
                            )
                        ))
                        .size(12.0)
                        .color(WARNING),
                    );
                } else if self.settings.memory_mb > 8192 {
                    ui.label(
                        RichText::new(t!(
                            "比 8 GB 多不会更快（绝区零实测安卓总共用约 9 GB，含缓存）；同时开着别的大程序时反而会卡",
                            "More than 8 GB is no faster (Zenless Zone Zero used about 9 GB in all, cache included); \
                             with other big apps open it can make things slower"
                        ))
                        .size(12.0)
                        .color(MUTED),
                    );
                } else {
                    ui.label(
                        RichText::new(t!(
                            "大型游戏 8 GB 就够；给多了电脑和显卡会不够用",
                            "8 GB is enough for big games; more leaves too little for the computer and GPU"
                        ))
                        .size(12.0)
                        .color(MUTED),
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

            ui.label(t!("渲染", "Rendering"));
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
                    ui.label(RichText::new(fix.text()).size(12.0).color(WARNING));
                }
            });
            ui.end_row();

            ui.label(t!("性能保持", "Host boost"));
            egui::ComboBox::from_id_salt("boost")
                .width(combo_width)
                .selected_text(Page::boost_text(&self.settings.host_boost))
                .show_ui(ui, |ui| {
                    for boost in ["auto", "on", "off"] {
                        ui.selectable_value(&mut self.settings.host_boost, boost.to_string(), Page::boost_text(boost));
                    }
                });
            ui.end_row();

            ui.label(t!("数据盘", "Data disk"));
            match self.existing_data_gib {
                Some(gib) => {
                    ui.label(
                        RichText::new(t!(
                            format!("{gib} GB（这台安卓已经建好，不能再改）"),
                            format!("{gib} GB (this Android already exists and can't change it)")
                        ))
                        .color(MUTED),
                    );
                }
                None => {
                    egui::ComboBox::from_id_salt("data")
                        .width(combo_width)
                        .selected_text(format!("{} GB", self.settings.data_gib))
                        .show_ui(ui, |ui| {
                            for gib in [32, 64, 128, 256, 512] {
                                let text = t!(format!("{gib} GB（用多少占多少）"), format!("{gib} GB (grows as used)"));
                                ui.selectable_value(&mut self.settings.data_gib, gib, text);
                            }
                        });
                }
            }
            ui.end_row();
        });
    }
}

/// 为什么用不了显卡渲染（`gfxstream::probe` 的 `fix` 是给命令行看的中文，这里按界面语言重写）。
#[derive(Clone, Copy)]
enum GpuMissing {
    Unsupported,
    Library,
    Vulkan,
}

impl GpuMissing {
    fn probe() -> Option<GpuMissing> {
        let probe = peregrine_vmm::gfxstream::probe();
        probe.fix?;
        Some(if cfg!(not(any(target_os = "macos", windows))) {
            GpuMissing::Unsupported
        } else if !probe.library_found {
            GpuMissing::Library
        } else {
            GpuMissing::Vulkan
        })
    }

    fn text(self) -> &'static str {
        match self {
            GpuMissing::Unsupported => {
                t!("这个平台上还没接显卡渲染，目前用软件渲染", "GPU rendering isn't available on this platform yet; using software")
            }
            GpuMissing::Library if cfg!(windows) => t!(
                "没有 gfxstream 的库：重新运行安装脚本并加 -WithGpu（需要 git 和 Python 3）",
                "The gfxstream library is missing: run the install script again with -WithGpu (needs git and Python 3)"
            ),
            GpuMissing::Library => t!(
                "没有 gfxstream 的库：重新运行安装脚本并加 --with-gpu（需要 brew install meson ninja molten-vk）",
                "The gfxstream library is missing: run the install script again with --with-gpu \
                 (needs brew install meson ninja molten-vk)"
            ),
            GpuMissing::Vulkan if cfg!(windows) => t!(
                "没有找到 Vulkan（系统目录里的 vulkan-1.dll）：安装或更新显卡驱动",
                "Vulkan (vulkan-1.dll) was not found: install or update the graphics driver"
            ),
            GpuMissing::Vulkan => t!("没有找到 MoltenVK：brew install molten-vk", "MoltenVK was not found: brew install molten-vk"),
        }
    }
}

type Surface = softbuffer::Surface<Arc<Window>, Arc<Window>>;

/// 启动器里下载系统镜像的进度。
#[derive(Default)]
struct Download {
    step: Option<Step>,
    error: Option<String>,
    done: bool,
}

struct LauncherApp {
    page: Page,
    canvas: Canvas,
    window: Option<Arc<Window>>,
    surface: Option<Surface>,
    error: Option<String>,
    frames: u32,
    /// 测试用（环境变量 `PEREGRINE_LAUNCHER_AUTOSTART=1`）：画完两帧自己点「快速启动」，
    /// 自动化测试能走一遍「启动器 → 播放器窗口」这条路。
    autostart: bool,
}

impl LauncherApp {
    fn new(page: Page) -> LauncherApp {
        LauncherApp {
            page,
            canvas: Canvas::new(),
            window: None,
            surface: None,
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
        self.canvas.attach(&window);
        window.request_redraw();
        self.surface = Some(surface);
        self.window = Some(window);
        Ok(())
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let (Some(window), Some(surface)) = (&self.window, &mut self.surface) else { return Ok(()) };
        let page = &mut self.page;
        self.canvas.run(window, |ctx| page.ui(ctx));
        if std::mem::take(&mut self.page.title_changed) {
            window.set_title(&format!("Peregrine · {}", self.page.instance_name));
        }
        if self.page.choice.is_some() {
            self.close(event_loop);
            return Ok(());
        }
        let size = window.inner_size();
        if let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) {
            let started = Instant::now();
            surface.resize(w, h).map_err(|e| anyhow!("调整绘图表面大小失败: {e}"))?;
            let mut buffer = surface.buffer_mut().map_err(|e| anyhow!("取绘图缓冲区失败: {e}"))?;
            buffer.fill(theme::pack(BG));
            self.canvas.paint(&mut buffer, size.width as usize, size.height as usize);
            buffer.present().map_err(|e| anyhow!("显示失败: {e}"))?;
            self.frames += 1;
            let level = if self.frames == 1 { log::Level::Info } else { log::Level::Debug };
            log::log!(level, "启动器第 {} 帧：{}×{}，{:?}", self.frames, size.width, size.height, started.elapsed());
            if self.autostart && self.frames >= 2 && self.page.can_start() {
                log::info!("PEREGRINE_LAUNCHER_AUTOSTART：自动点「快速启动」");
                self.page.choice = Some(Choice::Start(self.page.instance.clone()));
                window.request_redraw();
            }
        }
        Ok(())
    }

    fn close(&mut self, event_loop: &ActiveEventLoop) {
        // 先把窗口放掉：事件循环一停，窗口要马上消失，不能等播放器窗口出来。
        self.canvas.detach();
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

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        // 启动器这一页只认「退出」（菜单栏、Dock）和换语言；别的命令要等安卓开起来。
        match event {
            UserEvent::Command(Command::Quit) => {
                self.page.choice = Some(Choice::Cancel);
                self.close(event_loop);
            }
            UserEvent::Command(Command::NewWindow) => crate::app::open_another(),
            UserEvent::Command(Command::Language(choice)) => {
                crate::i18n::choose(choice);
                crate::menu::rebuild(false, false);
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            _ => {}
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let Some(window) = self.window.clone() else { return };
        let repaint = self.canvas.on_event(&window, &event);
        match event {
            WindowEvent::CloseRequested => {
                self.page.choice = Some(Choice::Cancel);
                self.close(event_loop);
            }
            WindowEvent::RedrawRequested => {
                if let Err(e) = self.redraw(event_loop) {
                    self.error = Some(format!("{e:#}"));
                    self.close(event_loop);
                }
            }
            _ if repaint => window.request_redraw(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        match self.canvas.next_repaint {
            Some(at) if at <= Instant::now() => {
                self.canvas.next_repaint = None;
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

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// 真的往废纸篓里放一个空的实例目录，再从废纸篓里删掉（`cargo test -p peregrine-player trash -- --ignored`）。
    #[test]
    #[ignore = "会动用户的废纸篓（放进去再删掉）"]
    fn a_deleted_instance_goes_to_the_trash_and_a_running_one_stays() {
        let name = format!("peregrine-trash-test-{}", std::process::id());
        let dir = std::env::temp_dir().join(&name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("player.json"), "{}").unwrap();
        let running = instances::Lock::acquire(&dir).unwrap();
        assert!(trash(&dir).is_err(), "运行中不能删");
        drop(running);
        trash(&dir).unwrap();
        assert!(!dir.exists());
        let in_trash = std::path::Path::new(&std::env::var("HOME").unwrap()).join(".Trash").join(&name);
        assert!(in_trash.join("player.json").exists(), "在废纸篓里：{}", in_trash.display());
        std::fs::remove_dir_all(&in_trash).unwrap();
    }
}

