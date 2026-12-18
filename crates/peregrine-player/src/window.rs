//! 播放器窗口：左边是安卓画面，右边一条侧边栏；把鼠标、键盘、手柄变成触摸和按键。
//!
//! 用显卡渲染时，画面由渲染器直接画进窗口里的一个子视图（不经过 CPU），侧边栏由 CPU 画在旁边，互不遮挡。
//! 要在画面上面画东西（键位编辑、按键提示）时，把子视图挪到窗口外面，改由 CPU 把每帧拷进窗口、再把界面盖上去；
//! 关掉后挪回来。

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use peregrine_keymap::{Engine, InputEvent, Key, Output, Profile, TouchPhase as MapPhase};
use peregrine_runtime::ime;
use peregrine_vmm::display::Display;
use peregrine_vmm::virtio::input::{codes, Keyboard, TouchPhase, TouchPoint, TouchScreen};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{DeviceEvent, DeviceId, ElementState, Ime, KeyEvent, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::platform::run_on_demand::EventLoopExtRunOnDemand;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{CursorGrabMode, Fullscreen, Window, WindowId};

use crate::file_drop::{self, Dropper, Status};
use crate::gamepad::Gamepads;
use crate::keymap_ui::{self, Editor};
use crate::menu::Command;
use crate::profiles::{self, Store};
use crate::scale::{Rotation, Scaler, Viewport};
use crate::ui::Canvas;
use crate::{drop_ui, files_ui, keys, location_ui, sidebar, typing};

/// 标题栏上的提示（拖入文件的结果、截图存在哪）留多久。
const STATUS_SHOWN: Duration = Duration::from_secs(8);
/// 拖入的文件没成功时，画面上的结果卡片留久一点，好看清原因。
const FAILURE_SHOWN: Duration = Duration::from_secs(15);
/// 结果卡片消失前渐隐多久。
const CARD_FADE: Duration = Duration::from_millis(400);

/// 键位引擎的推进间隔。摇杆平滑、连点、宏都靠它驱动；4 毫秒对应 250 Hz，高于任何屏幕的刷新率。
const TICK: Duration = Duration::from_millis(4);

#[derive(Debug)]
pub enum UserEvent {
    /// 客户机画面更新了。
    Frame,
    /// 虚拟机停了，附带给用户看的原因（空表示正常关机）。
    MachineExited(String),
    /// 拖进来的文件处理到哪了。
    Drop(Status),
    /// 菜单栏、Dock 上的命令（见 menu.rs）。
    Command(Command),
    /// 安卓的前台换了应用（包名）。
    Foreground(String),
    /// 在标题栏上显示一会儿的一句话。
    Notice(String),
    /// 安卓里的输入框得到、失去焦点，光标挪了（见 `peregrine_runtime::ime`）。
    Ime(ime::Event),
    /// 「文件」面板要的文件列表读好了。
    Files(Result<Vec<crate::files::Entry>, String>),
}

pub struct Session {
    pub title: String,
    /// 窗口出现时是否抢键盘焦点。自动化测试时不抢，免得打断正在用电脑的人。
    pub take_focus: bool,
    pub display: Display,
    /// 触摸屏和键盘是共享的：除了这个窗口，控制通道（agent、脚本）也会往里注入。
    pub touch: Arc<Mutex<TouchScreen>>,
    pub keyboard: Arc<Keyboard>,
    pub profile: Profile,
    /// `--profile` 指定了键位方案：一直用它，不跟着前台应用换。
    pub pinned_profile: bool,
    /// 这台安卓的数据目录（记住「按键提示」开没开）；Linux 调试时没有。
    pub instance: Option<PathBuf>,
    /// 画面上标出按键（上次的选择）。
    pub key_hints: bool,
    /// 电脑和安卓共用剪贴板（上次的选择）。
    pub clipboard: bool,
    /// 性能保持：有输入时告诉它，让它马上开（见 `peregrine_hv::HostBoost::poke`）。
    pub boost: Option<Arc<peregrine_hv::HostBoost>>,
    /// 安卓用的是显卡渲染（gfxstream）：试着让渲染器直接画到窗口上，画面不经过 CPU。
    pub gpu_direct: bool,
    /// 窗口默认大小 = 安卓的像素 × 这个比例（逻辑点）。密度按分辨率提高时它变小，窗口大小不变。
    pub ui_scale: f64,
    /// 安卓的 adb 地址：拖进窗口的文件经它装进安卓，也靠它知道前台是哪个应用。没有时这两样都不做。
    pub adb: Option<SocketAddr>,
    /// 一启动就当作拖了进来的文件（`--drop`，自动化测试用）。
    pub dropped: Vec<PathBuf>,
    /// 录屏（和命令行的 `record` 共用）。Linux 调试时没有。
    pub recorder: Option<peregrine_runtime::record::Recorder>,
    /// 定位模拟（和命令行的 `location` 共用）。
    pub gnss: Option<peregrine_runtime::location::Gnss>,
    /// 关窗口时调用，用来停掉虚拟机（先让安卓把数据落盘）。
    pub on_close: Box<dyn FnMut()>,
}

type Surface = softbuffer::Surface<Arc<Window>, Arc<Window>>;

struct App {
    session: Session,
    engine: Engine,
    proxy: EventLoopProxy<UserEvent>,
    window: Option<Arc<Window>>,
    surface: Option<Surface>,
    scaler: Scaler,
    viewport: Viewport,
    redraw_pending: Arc<AtomicBool>,
    outputs: Vec<Output>,
    points: Vec<TouchPoint>,
    last_tick: Instant,
    captured: bool,
    error: Option<String>,
    /// 画面由渲染器直接画在窗口的子视图里。
    direct: bool,
    /// 上次按多大的窗口放子视图（物理像素）；没变就不用再放。
    direct_size: Option<(u32, u32)>,
    /// 刚从显卡直接画切到 CPU 拷贝：手上的像素可能是旧的，先等显卡读一份新的。
    need_fresh: bool,
    dropper: Option<Dropper>,
    /// 正拖在窗口上方、还没松手的文件。
    hovered: Vec<PathBuf>,
    /// 标题栏上的提示，以及（做完了的话）什么时候撤掉。
    status: Option<(String, Option<Instant>)>,
    /// 画面上拖入文件的进度、结果卡片，以及（做完了的话）什么时候撤掉。
    drop_card: Option<(Status, Option<Instant>)>,

    canvas: Canvas,
    /// 界面要重新排一遍（鼠标在侧边栏上动了、开关了编辑……）。
    ui_dirty: bool,
    /// 排好的界面还没画进窗口。
    ui_unpainted: bool,
    /// 侧边栏、菜单点了、还没执行的命令。
    commands: Vec<Command>,
    editor: Option<Editor>,
    editor_action: Option<keymap_ui::Action>,
    /// 「文件」面板（把安卓里的文件取到电脑上）。
    files: Option<files_ui::Panel>,
    files_action: Option<files_ui::Action>,
    /// 「定位」面板。
    location: Option<location_ui::Panel>,
    location_action: Option<location_ui::Action>,
    /// 面板里按住了这一行、开始拖了：下一次鼠标挪动时交给系统的拖放。
    drag_armed: Option<crate::files::Entry>,
    /// 鼠标左键按着（面板开着时才记）。
    left_down: bool,
    hints: bool,
    /// 光标在侧边栏上：鼠标归界面，不给安卓。
    pointer_on_bar: bool,
    /// 按下时给了键位引擎的鼠标键：松开也要给它（哪怕那时光标已经挪到侧边栏上）。
    engine_buttons: HashSet<Key>,
    /// 这次 Esc 只用来退出了鼠标视角：松开时也别给安卓。
    esc_used: bool,
    modifiers: ModifiersState,
    store: Store,
    /// 安卓现在的前台应用。
    foreground: Option<String>,
    gamepads: Gamepads,
    pad_events: Vec<InputEvent>,

    /// 和安卓里「用电脑的输入法」的连接（没开 adb 时没有）。
    ime: Option<Arc<ime::Link>>,
    /// 电脑和安卓共用剪贴板；关着时是 `None`。
    clipboard: Option<crate::clipboard::Sync>,
    /// 安卓的屏幕转了多少（「用电脑的输入法」报来的）。转着时画面经 CPU 转正，触摸坐标转回帧里。
    rotation: Rotation,
    /// 横着、竖着时窗口上次多大（下标 0 是帧本来的方向，1 是侧过来）：转回来时恢复，不因为中途被屏幕限制缩小过而越转越小。
    window_sizes: [Option<PhysicalSize<u32>>; 2],
    /// 按了「旋转」：到这个时候屏幕还是这个方向，就说一声这个界面不让转。
    rotate_check: Option<(Instant, Rotation)>,
    /// 安卓里有输入框有焦点：键盘用来打字，不当游戏键位。
    typing: bool,
    /// 输入框的光标在安卓屏幕上的位置：横坐标、上沿、下沿。
    ime_cursor: Option<(i32, i32, i32)>,
    /// 窗口上电脑的输入法开着没有。
    ime_allowed: bool,
    /// 上次告诉电脑输入法的候选窗位置（窗口物理像素：横坐标、上沿、高）。
    ime_area: Option<(u32, u32, u32)>,
    /// 输入框里有电脑输入法正在拼写的字。
    composing: bool,
    /// 打字时按下、直接送进安卓的键（物理键 → Linux 按键编码）：松开时也要送，哪怕输入框已经没了焦点。
    typed_keys: HashMap<KeyCode, u16>,
}

/// 运行窗口事件循环直到窗口关闭或虚拟机停机。`setup` 拿到的代理可以从别的线程往窗口发事件。
pub fn run(
    event_loop: &mut EventLoop<UserEvent>,
    session: Session,
    setup: impl FnOnce(EventLoopProxy<UserEvent>),
) -> Result<()> {
    let redraw_pending = Arc::new(AtomicBool::new(false));
    if !session.gpu_direct {
        // 窗口靠 CPU 画画面：每帧都要像素。
        session.display.set_pixels_on_demand(false);
    }

    // 显卡线程每出一帧就通知窗口；窗口还没来得及画上一帧时不重复通知。
    let proxy = event_loop.create_proxy();
    let pending = redraw_pending.clone();
    session.display.set_listener(move || {
        if !pending.swap(true, Ordering::AcqRel) {
            let _ = proxy.send_event(UserEvent::Frame);
        }
    });
    setup(event_loop.create_proxy());
    let dropper = session.adb.map(|adb| {
        let proxy = event_loop.create_proxy();
        Dropper::start(adb, move |status| {
            let _ = proxy.send_event(UserEvent::Drop(status));
        })
    });
    if let Some(dropper) = &dropper {
        for path in &session.dropped {
            dropper.drop_file(path.clone());
        }
    }
    if let Some(adb) = session.adb {
        let proxy = event_loop.create_proxy();
        crate::foreground::watch(adb, move |package| {
            let _ = proxy.send_event(UserEvent::Foreground(package));
        });
    }

    let ime = session.adb.map(|adb| {
        let proxy = event_loop.create_proxy();
        ime::watch(adb, move |event| {
            let _ = proxy.send_event(UserEvent::Ime(event));
        })
    });

    let engine = Engine::new(session.profile.clone());
    let hints = session.key_hints;
    crate::menu::set_checked(Command::Hints, hints);
    crate::menu::set_checked(Command::Clipboard, session.clipboard);
    let mut app = App {
        engine,
        proxy: event_loop.create_proxy(),
        window: None,
        surface: None,
        scaler: Scaler::default(),
        viewport: Viewport { x: 0, y: 0, width: 0, height: 0 },
        redraw_pending,
        outputs: Vec::new(),
        points: Vec::new(),
        last_tick: Instant::now(),
        captured: false,
        error: None,
        direct: session.gpu_direct,
        direct_size: None,
        need_fresh: false,
        dropper,
        hovered: Vec::new(),
        status: None,
        drop_card: None,
        canvas: Canvas::new(),
        ui_dirty: true,
        ui_unpainted: false,
        commands: Vec::new(),
        editor: None,
        editor_action: None,
        files: None,
        files_action: None,
        location: None,
        location_action: None,
        drag_armed: None,
        left_down: false,
        hints,
        pointer_on_bar: false,
        engine_buttons: HashSet::new(),
        esc_used: false,
        modifiers: ModifiersState::empty(),
        store: Store::load(),
        foreground: None,
        gamepads: Gamepads::new(),
        pad_events: Vec::new(),
        ime,
        clipboard: session.clipboard.then(crate::clipboard::Sync::default),
        rotation: Rotation::R0,
        window_sizes: [None; 2],
        rotate_check: None,
        typing: false,
        ime_cursor: None,
        ime_allowed: false,
        ime_area: None,
        composing: false,
        typed_keys: HashMap::new(),
        session,
    };
    event_loop.run_app_on_demand(&mut app)?;
    app.canvas.detach();
    match app.error {
        Some(e) => Err(anyhow!(e)),
        None => Ok(()),
    }
}

/// 侧边栏占多少物理像素。
fn bar_pixels(scale: f64) -> u32 {
    (sidebar::WIDTH as f64 * scale).round() as u32
}

impl App {
    fn create_window(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let (pixels_w, pixels_h) = (self.session.display.width(), self.session.display.height());
        let (width, height) = (pixels_w as f64 * self.session.ui_scale, pixels_h as f64 * self.session.ui_scale);
        let bar = sidebar::WIDTH as f64;
        // 初始大小：安卓界面按 240 dpi 时的大小（再加上侧边栏），但不超过屏幕的 85%。
        let mut scale = 1.0f64;
        let mut monitor_scale = 1.0;
        if let Some(monitor) = event_loop.primary_monitor() {
            monitor_scale = monitor.scale_factor();
            let size = monitor.size().to_logical::<f64>(monitor_scale);
            let share = crate::settings::WINDOW_SHARE;
            scale = scale.min((size.width * share - bar) / width).min(size.height * share / height);
        }
        // 实际像素和安卓的分辨率差不多时干脆一比一：画面不缩放最清楚。
        let physical_height = height * scale * monitor_scale;
        let size: winit::dpi::Size = if (physical_height - pixels_h as f64).abs() <= pixels_h as f64 * 0.08 {
            PhysicalSize::new(pixels_w + bar_pixels(monitor_scale), pixels_h).into()
        } else {
            LogicalSize::new(width * scale + bar, height * scale).into()
        };
        let attributes = Window::default_attributes()
            .with_title(&self.session.title)
            .with_active(self.session.take_focus)
            .with_window_icon(crate::icon::window_icon())
            .with_inner_size(size)
            .with_min_inner_size(LogicalSize::new(bar + 240.0, 240.0));
        // Windows 的任务栏按钮用窗口的大图标（with_window_icon 设的是标题栏的小图标）。
        #[cfg(windows)]
        let attributes = {
            use winit::platform::windows::WindowAttributesExtWindows;
            attributes.with_taskbar_icon(crate::icon::window_icon())
        };
        let window = Arc::new(event_loop.create_window(attributes)?);
        let context = softbuffer::Context::new(window.clone()).map_err(|e| anyhow!("创建绘图上下文失败: {e}"))?;
        let surface = Surface::new(&context, window.clone()).map_err(|e| anyhow!("创建绘图表面失败: {e}"))?;
        self.canvas.attach(&window);
        self.surface = Some(surface);
        self.window = Some(window);
        typing::install();
        Ok(())
    }

    fn redraw(&self) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    /// 界面变了：下次画的时候重新排一遍。
    fn ui_changed(&mut self) {
        self.ui_dirty = true;
        self.redraw();
    }

    /// 画面上面要不要画东西（要的话画面得经过 CPU）。拖入文件的提示和卡片只在拖着、传着的时候有。
    fn overlay(&self) -> bool {
        self.editor.is_some()
            || self.files.is_some()
            || self.location.is_some()
            || (self.hints && !self.engine.profile().mappings.is_empty())
            || !self.hovered.is_empty()
            || self.drop_card.is_some()
            // 显卡直接画的子视图不会转：转着屏时画面经 CPU 转正。
            || self.rotation != Rotation::R0
    }

    /// 按要不要在画面上画东西，在「显卡直接画」和「CPU 拷贝」之间切换。
    fn sync_render_path(&mut self, window: &Window) {
        if !self.session.gpu_direct {
            return;
        }
        let overlay = self.overlay();
        if overlay != self.direct {
            return;
        }
        let display = (self.session.display.width(), self.session.display.height());
        if overlay {
            if self.direct_size.is_some() {
                // 挪到窗口外面（大小不变，回来时只是挪一下，不用重建交换链）。
                attach_gpu_window(window, self.viewport, display, true);
            }
            self.direct = false;
            self.need_fresh = true;
            self.session.display.set_pixels_on_demand(false);
        } else {
            self.direct = true;
            self.session.display.set_pixels_on_demand(true);
        }
        self.direct_size = None;
    }

    fn render(&mut self) {
        self.redraw_pending.store(false, Ordering::Release);
        let Some(window) = self.window.clone() else { return };
        let size = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return };
        let area = (size.width.saturating_sub(bar_pixels(window.scale_factor())), size.height);
        let display = (self.session.display.width(), self.session.display.height());
        self.viewport = Viewport::fit(self.rotation.upright(display), area);
        self.sync_render_path(&window);
        if self.ui_dirty {
            self.ui_dirty = false;
            self.run_ui(&window);
        }
        let Some(surface) = &mut self.surface else { return };
        if surface.resize(w, h).is_err() {
            return;
        }
        if self.direct {
            let moved = self.direct_size != Some((size.width, size.height));
            if moved {
                if attach_gpu_window(&window, self.viewport, display, false) {
                    static ANNOUNCED: std::sync::Once = std::sync::Once::new();
                    ANNOUNCED.call_once(|| log::info!("画面由 GPU 直接画到窗口上（不经过 CPU 拷贝）"));
                    self.direct_size = Some((size.width, size.height));
                } else {
                    log::warn!("渲染器没法直接画到这个窗口上，改用 CPU 把画面拷到窗口");
                    self.direct = false;
                    self.session.gpu_direct = false;
                    self.session.display.set_pixels_on_demand(false);
                }
            }
            if self.direct {
                // 子视图盖住画面那一块；这里只画侧边栏和四周的黑边，界面变了才画。
                if moved || self.ui_unpainted {
                    if let Ok(mut buffer) = surface.buffer_mut() {
                        buffer.fill(0);
                        self.canvas.paint(&mut buffer, w.get() as usize, h.get() as usize);
                        let _ = buffer.present();
                    }
                    self.ui_unpainted = false;
                }
                return;
            }
        }
        let Ok(mut buffer) = surface.buffer_mut() else { return };
        {
            let frame = if std::mem::take(&mut self.need_fresh) {
                self.session.display.fresh_frame(Duration::from_millis(50))
            } else {
                self.session.display.frame()
            };
            // 画面还没出来时按配置的分辨率占位，这样点击坐标从一开始就是对的。
            let frame_size = if frame.width > 0 { (frame.width, frame.height) } else { display };
            self.viewport = Viewport::fit(self.rotation.upright(frame_size), area);
            self.scaler.blit(
                &frame.pixels,
                (frame.width, frame.height),
                &mut buffer,
                (size.width, size.height),
                self.viewport,
                self.rotation,
            );
        }
        self.canvas.paint(&mut buffer, w.get() as usize, h.get() as usize);
        self.ui_unpainted = false;
        let _ = buffer.present();
    }

    /// 跑一遍侧边栏、键位编辑、按键提示的界面代码。
    fn run_ui(&mut self, window: &Window) {
        let ppp = window.scale_factor() as f32;
        let vp = egui::Rect::from_min_size(
            egui::pos2(self.viewport.x as f32 / ppp, self.viewport.y as f32 / ppp),
            egui::vec2(self.viewport.width as f32 / ppp, self.viewport.height as f32 / ppp),
        );
        let state = sidebar::State {
            editor: self.editor.is_some(),
            hints: self.hints,
            files: self.files.is_some(),
            location: self.location.is_some(),
            has_keymap: !self.engine.profile().mappings.is_empty(),
            gamepad: self.gamepads.connected(),
            recording: self.session.recorder.as_ref().is_some_and(|r| r.status().is_some()),
        };
        let show_hints = self.hints && self.editor.is_none() && self.files.is_none() && self.location.is_none();
        let location_status = self.session.gnss.as_ref().and_then(|g| g.status());
        let hovering = file_drop::hint(&self.hovered, self.dropper.is_some());
        let now = Instant::now();
        let card = self.drop_card.as_ref().map(|(status, until)| {
            let left = until.map_or(CARD_FADE, |until| until.saturating_duration_since(now));
            (status, (left.as_secs_f32() / CARD_FADE.as_secs_f32()).min(1.0))
        });
        let profile = self.engine.profile();
        let editor = &mut self.editor;
        let files = &mut self.files;
        let location = &mut self.location;
        let mut location_action = None;
        let commands = &mut self.commands;
        let mut action = None;
        let mut files_action = None;
        self.canvas.run(window, |ctx| {
            sidebar::show(ctx, &state, commands);
            match editor.as_mut() {
                Some(editor) => {
                    if let Some(a) = editor.ui(ctx, vp) {
                        action = Some(a);
                    }
                }
                None if show_hints => keymap_ui::hints(ctx, profile, vp),
                None => {}
            }
            if let Some(panel) = files.as_mut() {
                files_action = panel.ui(ctx, vp);
            }
            if let Some(panel) = location.as_mut() {
                location_action = panel.ui(ctx, vp, location_status.as_ref());
            }
            if let Some((status, fade)) = card {
                drop_ui::card(ctx, status, vp, fade);
            }
            if let Some(hint) = &hovering {
                drop_ui::hint(ctx, hint, vp);
            }
        });
        if action.is_some() {
            self.editor_action = action;
        }
        if files_action.is_some() {
            self.files_action = files_action;
        }
        if location_action.is_some() {
            self.location_action = location_action;
        }
        self.ui_unpainted = true;
    }

    /// 画完一帧后执行界面上点出来的事（要用到事件循环，所以不在画的时候做）。
    fn after_render(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(action) = self.editor_action.take() {
            self.close_editor(Some(action));
        }
        if let Some(action) = self.files_action.take() {
            self.files_action(action);
        }
        if let Some(action) = self.location_action.take() {
            self.location_action(action);
        }
        for command in std::mem::take(&mut self.commands) {
            self.command(event_loop, command);
        }
    }

    fn command(&mut self, event_loop: &ActiveEventLoop, command: Command) {
        match command {
            Command::Quit => self.quit(event_loop),
            Command::Editor if self.editor.is_some() => self.close_editor(None),
            Command::Editor => self.open_editor(),
            Command::Hints => self.toggle_hints(),
            Command::Fullscreen => {
                if let Some(window) = &self.window {
                    let full = window.fullscreen().is_some();
                    window.set_fullscreen((!full).then_some(Fullscreen::Borderless(None)));
                }
            }
            Command::Back => self.press(codes::KEY_BACK),
            Command::Home => self.press(codes::KEY_HOMEPAGE),
            Command::Recents => self.press(codes::KEY_APPSELECT),
            Command::Apps => self.show_all_apps(),
            Command::Screenshot => self.screenshot(),
            Command::Files if self.files.is_some() => self.close_files(),
            Command::Files => self.open_files(),
            Command::Clipboard => self.toggle_clipboard(),
            Command::Rotate => self.rotate(),
            Command::Location if self.location.is_some() => self.close_location(),
            Command::Location => self.open_location(),
            Command::Record => self.toggle_recording(),
            Command::NewWindow => crate::app::open_another(),
            Command::Language(choice) => {
                crate::i18n::choose(choice);
                crate::menu::rebuild(self.hints, self.clipboard.is_some());
                self.update_title();
                self.ui_changed();
            }
        }
    }

    /// 退出：和关窗口一样，先让安卓把数据写回磁盘再停。
    fn quit(&mut self, event_loop: &ActiveEventLoop) {
        log::info!("退出：先让安卓把数据写回磁盘再停");
        if let Some(window) = &self.window {
            // 落盘要一小会儿（通常不到一秒）：窗口先收起来，看上去马上就退了。
            window.set_visible(false);
        }
        (self.session.on_close)();
        if crate::menu::system_quit_pending() {
            // 下面直接结束进程，析构不会跑：先把「正在运行」的名片（run.json）收掉，免得命令行以为它还开着。
            if let Some(dir) = &self.session.instance {
                peregrine_runtime::control::RunInfo::remove(dir);
            }
            peregrine_vmm::gfxstream::exit(0);
        }
        event_loop.exit();
    }

    fn press(&mut self, code: u16) {
        if let Some(boost) = &self.session.boost {
            boost.poke();
        }
        self.session.keyboard.key(code, true);
        self.session.keyboard.key(code, false);
    }

    /// 打开安卓的「所有应用」列表：装过的应用都在这里，桌面上不一定有图标（比如桌面放满了、或者被用户移走了）。
    fn show_all_apps(&mut self) {
        let Some(adb) = self.session.adb else { return };
        let spawned = std::thread::Builder::new().name("all-apps".into()).spawn(move || {
            let shown = peregrine_adb::Adb::connect_tcp(adb, Duration::from_secs(3))
                .and_then(|adb| adb.shell("input keyevent 284")); // KEYCODE_ALL_APPS
            if let Err(e) = shown {
                log::warn!("打开应用列表失败：{e}");
            }
        });
        if let Err(e) = spawned {
            log::warn!("打开应用列表失败：{e}");
        }
    }

    fn screenshot(&mut self) {
        let display = self.session.display.clone();
        let rotation = self.rotation;
        let proxy = self.proxy.clone();
        let spawned = std::thread::Builder::new().name("screenshot".into()).spawn(move || {
            let text = match save_screenshot(&display, rotation) {
                Ok(path) => {
                    log::info!("截图存到了 {}", path.display());
                    let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                    t!(
                        format!("截图存好了：「图片」里的 Peregrine 文件夹，{name}"),
                        format!("Screenshot saved to the Peregrine folder in Pictures: {name}")
                    )
                }
                Err(e) => {
                    log::warn!("截图失败：{e:#}");
                    t!(format!("截图失败：{e:#}"), format!("Screenshot failed: {e:#}"))
                }
            };
            let _ = proxy.send_event(UserEvent::Notice(text));
        });
        if let Err(e) = spawned {
            self.notice(t!(format!("截图失败：{e}"), format!("Screenshot failed: {e}")));
        }
    }

    /// 打开「文件」面板，后台读安卓里的文件列表。
    fn open_files(&mut self) {
        let Some(adb) = self.session.adb else {
            self.notice(t!("这台虚拟机没开 adb，取不了文件", "adb isn't enabled for this machine").into());
            return;
        };
        if self.editor.is_some() {
            self.close_editor(None);
        }
        self.release_everything();
        self.files = Some(files_ui::Panel::new(cfg!(target_os = "macos")));
        self.list_files(adb);
        self.ui_changed();
    }

    fn list_files(&mut self, adb: SocketAddr) {
        if let Some(panel) = &mut self.files {
            panel.loading();
        }
        let proxy = self.proxy.clone();
        let spawned = std::thread::Builder::new().name("list-files".into()).spawn(move || {
            let _ = proxy.send_event(UserEvent::Files(crate::files::list(adb)));
        });
        if let Err(e) = spawned {
            if let Some(panel) = &mut self.files {
                panel.loaded(Err(e.to_string()));
            }
        }
    }

    fn open_location(&mut self) {
        if self.session.gnss.is_none() {
            self.notice(t!("这台虚拟机没有定位模拟", "This machine has no location simulation").into());
            return;
        }
        if self.files.is_some() {
            self.close_files();
        }
        if self.editor.is_some() {
            self.close_editor(None);
        }
        self.release_everything();
        self.location = Some(location_ui::Panel::new());
        self.ui_changed();
    }

    fn close_location(&mut self) {
        self.location = None;
        self.ui_changed();
    }

    fn location_action(&mut self, action: location_ui::Action) {
        let Some(gnss) = self.session.gnss.clone() else { return };
        let result = match action {
            location_ui::Action::Close => return self.close_location(),
            location_ui::Action::Set(lat, lon) => gnss.set(peregrine_runtime::location::Fix::at(lat, lon)).map(drop),
            location_ui::Action::Nudge(north, east) => match gnss.status() {
                Some(now) => {
                    let (lat, lon) = location_ui::moved(now.lat, now.lon, north, east);
                    gnss.set(peregrine_runtime::location::Fix { alt: now.alt, ..peregrine_runtime::location::Fix::at(lat, lon) })
                        .map(drop)
                }
                None => Ok(()),
            },
            location_ui::Action::Halt => {
                gnss.halt();
                Ok(())
            }
        };
        if let Err(e) = &result {
            log::warn!("设定位失败：{e}");
        } else if let Some(s) = gnss.status() {
            log::info!("定位：{:.6}, {:.6}", s.lat, s.lon);
        }
        if let Some(panel) = &mut self.location {
            panel.result(result);
        }
        self.ui_changed();
    }

    fn close_files(&mut self) {
        self.files = None;
        self.drag_armed = None;
        self.left_down = false;
        self.ui_changed();
    }

    /// 取文件的进度、结果都画在拖入文件用的那张卡片上。
    fn file_reporter(&self) -> impl Fn(Status) + Send + 'static {
        let proxy = self.proxy.clone();
        move |status| {
            let _ = proxy.send_event(UserEvent::Drop(status));
        }
    }

    fn files_action(&mut self, action: files_ui::Action) {
        let Some(adb) = self.session.adb else { return };
        match action {
            files_ui::Action::Close => self.close_files(),
            files_ui::Action::Refresh => {
                self.list_files(adb);
                self.ui_changed();
            }
            files_ui::Action::Save(entry) => crate::files::save_to_downloads(adb, entry, self.file_reporter()),
            files_ui::Action::DragOut(entry) => self.drag_armed = Some(entry),
        }
    }

    /// 面板里按住一行拖了起来：交给系统的拖放（要在鼠标事件的处理过程中调，那时系统手上的「当前事件」才是这次拖动）。
    fn start_drag_out(&mut self, window: &Window) {
        let (Some(entry), Some(adb)) = (self.drag_armed.take(), self.session.adb) else { return };
        if !self.left_down {
            return;
        }
        let name = entry.name.clone();
        if crate::drag_out::start(window, adb, entry, self.file_reporter()) {
            log::info!("往外拖：{name}");
            // 系统接手了这次拖动，鼠标松开的事件不会再来：告诉界面已经松开，免得它以为还按着。
            self.left_down = false;
            let release = WindowEvent::MouseInput {
                device_id: DeviceId::dummy(),
                state: ElementState::Released,
                button: winit::event::MouseButton::Left,
            };
            self.canvas.on_event(window, &release);
            self.ui_changed();
        }
    }

    /// 侧边栏的「录屏」：没在录就开始录到「影片/Peregrine」，在录就停下、写完文件。
    fn toggle_recording(&mut self) {
        let Some(recorder) = self.session.recorder.clone() else {
            self.notice(t!("这台虚拟机录不了屏", "This machine can't record its screen").into());
            return;
        };
        if recorder.status().is_some() {
            // 写完文件要一会儿（等编码器收尾），放到后台做。
            self.status = Some((t!("正在存录屏……", "Saving the recording…").into(), None));
            self.update_title();
            self.ui_changed();
            let proxy = self.proxy.clone();
            let spawned = std::thread::Builder::new().name("record-stop".into()).spawn(move || {
                let text = match recorder.stop() {
                    Ok(s) => {
                        let name = s.path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                        t!(
                            format!("录屏存好了：「影片」里的 Peregrine 文件夹，{name}（{:.0} 秒）", s.seconds),
                            format!("Recording saved to the Peregrine folder in Movies: {name} ({:.0} s)", s.seconds)
                        )
                    }
                    Err(e) => {
                        log::warn!("录屏失败：{e}");
                        t!(format!("录屏失败：{e}"), format!("Recording failed: {e}"))
                    }
                };
                let _ = proxy.send_event(UserEvent::Notice(text));
            });
            if let Err(e) = spawned {
                self.notice(t!(format!("录屏失败：{e}"), format!("Recording failed: {e}")));
            }
            return;
        }
        let started = recording_path().and_then(|path| {
            recorder.start(&path, self.rotation.quarters()).map_err(anyhow::Error::msg)?;
            Ok(path)
        });
        match started {
            Ok(path) => {
                log::info!("录屏：{}", path.display());
                // 一直留在标题栏上，直到停下。
                let stop = if cfg!(target_os = "macos") { "⌥⌘R" } else { t!("侧边栏「停止」", "Stop on the sidebar") };
                self.status = Some((
                    t!(format!("● 正在录屏（{stop} 停止）"), format!("● Recording ({stop} to stop)")),
                    None,
                ));
                self.update_title();
                self.ui_changed();
            }
            Err(e) => self.notice(t!(format!("录屏失败：{e:#}"), format!("Recording failed: {e:#}"))),
        }
    }

    fn notice(&mut self, text: String) {
        self.status = Some((text, Some(Instant::now() + STATUS_SHOWN)));
        self.update_title();
    }

    fn toggle_clipboard(&mut self) {
        let on = self.clipboard.is_none();
        self.clipboard = on.then(crate::clipboard::Sync::default);
        crate::menu::set_checked(Command::Clipboard, on);
        if on {
            self.sync_clipboard(true);
        }
        if let Some(instance) = &self.session.instance {
            let mut settings = crate::settings::Settings::load(instance);
            settings.clipboard = on;
            if let Err(e) = settings.save(instance) {
                log::warn!("记不住共用剪贴板的开关：{e:#}");
            }
        }
    }

    /// 安卓转了屏：画面转正，窗口换成新的宽高比（全屏、最大化时不动窗口，画面加黑边）。
    fn set_rotation(&mut self, rotation: Rotation) {
        if rotation == self.rotation {
            return;
        }
        let turned = rotation.sideways() != self.rotation.sideways();
        log::info!("安卓的屏幕转到了 {}°", rotation as u32 * 90);
        self.rotation = rotation;
        self.need_fresh = true;
        if let Some(window) = self.window.clone() {
            if turned && window.fullscreen().is_none() && !window.is_maximized() {
                let bar = bar_pixels(window.scale_factor());
                let size = window.inner_size();
                self.window_sizes[usize::from(!rotation.sideways())] = Some(size);
                if let Some(saved) = self.window_sizes[usize::from(rotation.sideways())] {
                    let _ = window.request_inner_size(saved);
                    self.ui_changed();
                    return;
                }
                // 画面那块的长边不变、宽高对调，再缩到屏幕放得下。
                let (mut width, mut height) = (size.height as f64, size.width.saturating_sub(bar) as f64);
                if let Some(monitor) = window.current_monitor() {
                    let share = crate::settings::WINDOW_SHARE;
                    let screen = monitor.size();
                    let fit = ((screen.width as f64 * share - bar as f64) / width.max(1.0))
                        .min(screen.height as f64 * share / height.max(1.0));
                    if fit < 1.0 {
                        width *= fit;
                        height *= fit;
                    }
                }
                let _ = window.request_inner_size(PhysicalSize::new(width.round() as u32 + bar, height.round() as u32));
            }
        }
        self.ui_changed();
    }

    /// 侧边栏的「旋转」：横着的转成竖的，竖着的转回来。安卓里的应用要求固定方向时，安卓不听这个。
    fn rotate(&mut self) {
        let target = if self.rotation.sideways() { 0 } else { 1 };
        self.rotate_check = Some((Instant::now() + Duration::from_millis(1500), self.rotation));
        self.lock_rotation(target);
    }

    /// 把安卓的「屏幕方向」固定在 `quarters` 个 90°（关掉自动旋转；这台安卓也没有重力感应）。
    fn lock_rotation(&self, quarters: u8) {
        let Some(adb) = self.session.adb else { return };
        let spawned = std::thread::Builder::new().name("rotate".into()).spawn(move || {
            let result = peregrine_adb::Adb::connect_tcp(adb, Duration::from_secs(2)).and_then(|adb| {
                adb.shell(&format!("settings put system accelerometer_rotation 0; wm user-rotation lock {quarters}"))
            });
            if let Err(e) = result {
                log::warn!("没能让安卓转屏：{e}");
            }
        });
        if let Err(e) = spawned {
            log::warn!("没能启动转屏线程：{e}");
        }
    }

    /// 电脑的剪贴板变了就交给安卓（`now` 为真时不管到没到点都看一次：窗口刚拿到焦点、输入框刚得到焦点）。
    ///
    /// 只在安卓里有输入框有焦点时交：安卓 13 起剪贴板一变，左下角就弹几秒「已复制」的预览，
    /// 玩游戏时盖住摇杆。真要粘贴时一定先点了输入框，那时再交不晚，弹出来也正好当提示。
    fn sync_clipboard(&mut self, now: bool) {
        if !self.typing {
            if let Some(sync) = &mut self.clipboard {
                sync.pause();
            }
            return;
        }
        let Some(sync) = &mut self.clipboard else { return };
        let ime = &self.ime;
        sync.poll(Instant::now(), now, |text| ime.as_ref().is_some_and(|link| link.set_clipboard(text)));
    }

    fn toggle_hints(&mut self) {
        self.hints = !self.hints;
        crate::menu::set_checked(Command::Hints, self.hints);
        if let Some(instance) = &self.session.instance {
            let mut settings = crate::settings::Settings::load(instance);
            settings.key_hints = self.hints;
            if let Err(e) = settings.save(instance) {
                log::warn!("记不住按键提示的开关：{e:#}");
            }
        }
        if self.hints && self.engine.profile().mappings.is_empty() {
            self.notice(
                t!("这个应用还没有键位：点右边的「键位」设置", "This app has no key mapping yet: click Keys on the right").into(),
            );
        }
        self.ui_changed();
    }

    /// 转正以后画面的宽高比。
    fn display_aspect(&self) -> f32 {
        let (width, height) = self.rotation.upright((self.session.display.width(), self.session.display.height()));
        width as f32 / height.max(1) as f32
    }

    fn open_editor(&mut self) {
        self.release_everything();
        let current = self.engine.profile();
        let mut note = None;
        let profile = if !current.mappings.is_empty() {
            current.clone()
        } else {
            let package = self.foreground.clone();
            let name = package.as_deref().map_or_else(|| t!("我的键位", "My keys").to_string(), profiles::display_name);
            let mut profile = profiles::empty(&name, package.clone(), self.display_aspect());
            // 认得的游戏先套上同类的模板，用户只要把钮拖到位。
            let template = package.as_deref().and_then(profiles::suggested_template);
            if let Some(template) = template.and_then(|t| profiles::templates().into_iter().nth(t)) {
                let name = &template.name;
                note = Some(t!(
                    format!("先套用了「{name}」：把每个钮拖到游戏里对应的按钮上，再点保存"),
                    format!("Started from the {name}: drag each button onto the matching one in the game, then save")
                ));
                profile.mappings = template.mappings;
                profile.description = template.description;
            }
            profile
        };
        let mut editor = Editor::new(profile);
        if let Some(note) = note {
            editor.note(note);
        }
        self.editor = Some(editor);
        self.ui_changed();
    }

    /// 关上键位编辑；`Save` 的话存下来并马上用上。
    fn close_editor(&mut self, action: Option<keymap_ui::Action>) {
        if self.editor.take().is_none() {
            return;
        }
        if let Some(keymap_ui::Action::Save(profile)) = action {
            let saved = match &profile.package {
                // 清空后保存：删掉这个游戏的方案，回到不映射（键盘原样给安卓）。
                Some(package) if profile.mappings.is_empty() => self.store.remove(package).map(|()| None),
                _ => self.store.save(&profile).map(Some),
            };
            match saved {
                Ok(None) => self.notice(t!(
                    format!("{} 的键位已清空", profile.name),
                    format!("Cleared the key mapping for {}", profile.name)
                )),
                Ok(Some(path)) => {
                    log::info!("键位方案存到了 {}", path.display());
                    self.notice(t!(format!("键位已保存：{}", profile.name), format!("Key mapping saved: {}", profile.name)));
                }
                Err(e) => {
                    log::warn!("键位方案没存上：{e:#}");
                    self.notice(t!(
                        format!("键位没存上（这次照样能用）：{e:#}"),
                        format!("Couldn't save the key mapping (it still works this time): {e:#}")
                    ));
                }
            }
            self.switch_profile(profile);
        }
        self.ui_changed();
    }

    fn switch_profile(&mut self, profile: Profile) {
        self.release_everything();
        self.engine = Engine::new(profile);
        // 「进游戏就用鼠标转视角」的方案：窗口在前台时马上抓住光标。
        if self.engine.cursor_captured() && self.window.as_ref().is_some_and(|w| w.has_focus()) {
            self.set_capture(true);
        }
        self.ui_changed();
    }

    fn on_foreground(&mut self, package: String) {
        if self.foreground.as_deref() == Some(package.as_str()) {
            return;
        }
        log::info!("前台应用：{package}");
        self.foreground = Some(package.clone());
        if self.session.pinned_profile || self.editor.is_some() {
            return;
        }
        let next = self
            .store
            .for_package(&package)
            .cloned()
            .unwrap_or_else(|| profiles::empty(t!("默认", "Default"), None, self.display_aspect()));
        if next == *self.engine.profile() {
            return;
        }
        let name = (!next.mappings.is_empty()).then(|| next.name.clone());
        self.switch_profile(next);
        match name {
            Some(name) => self.notice(t!(format!("键位：{name}"), format!("Keys: {name}"))),
            None => {
                if let Some(game) = profiles::game_name(&package) {
                    self.notice(t!(
                        format!("{game}还没有键位：点右边的「键位」设置"),
                        format!("{game} has no key mapping yet: click Keys on the right")
                    ));
                }
            }
        }
    }

    /// 把一个输入事件交给键位引擎，并执行它的输出。
    fn feed(&mut self, event: InputEvent) {
        // 光标没按键时的移动不算输入（只是在窗口上晃过）。
        if !matches!(event, InputEvent::PointerMove { .. }) {
            if let Some(boost) = &self.session.boost {
                boost.poke();
            }
        }
        self.engine.handle(event, &mut self.outputs);
        self.apply_outputs();
    }

    fn apply_outputs(&mut self) {
        let (width, height) = (self.session.display.width() as f32, self.session.display.height() as f32);
        let rotation = self.rotation;
        self.points.clear();
        let mut capture = None;
        for output in self.outputs.drain(..) {
            match output {
                Output::Touch(t) => {
                    // 键位和鼠标按转正后的画面算；触摸屏按帧算，安卓自己再转回去。
                    let (x, y) = rotation.to_frame(t.x.clamp(0.0, 1.0), t.y.clamp(0.0, 1.0));
                    self.points.push(TouchPoint {
                        slot: t.slot as usize,
                        phase: match t.phase {
                            MapPhase::Down => TouchPhase::Down,
                            MapPhase::Move => TouchPhase::Move,
                            MapPhase::Up => TouchPhase::Up,
                        },
                        x: (x * (width - 1.0)).round() as u32,
                        y: (y * (height - 1.0)).round() as u32,
                    })
                }
                Output::CaptureCursor(on) => capture = Some(on),
                Output::PassKey { key, down } => {
                    // Esc 是安卓的返回键：一层层往回退，最多退到桌面（模拟器本身不会因此退出）。
                    let code = if key == Key::Escape { Some(codes::KEY_BACK) } else { key.linux_code() };
                    if let Some(code) = code {
                        self.session.keyboard.key(code, down);
                    }
                }
            }
        }
        if !self.points.is_empty() {
            self.session.touch.lock().unwrap().submit(&self.points);
        }
        if let Some(on) = capture {
            self.set_capture(on);
        }
    }

    fn set_capture(&mut self, on: bool) {
        let Some(window) = &self.window else { return };
        if on {
            // 优先「锁定」（光标不动、只报位移），不支持的平台退而求其次限制在窗口内。
            let grabbed = window
                .set_cursor_grab(CursorGrabMode::Locked)
                .or_else(|_| window.set_cursor_grab(CursorGrabMode::Confined))
                .is_ok();
            window.set_cursor_visible(!grabbed);
            self.captured = grabbed;
        } else {
            let _ = window.set_cursor_grab(CursorGrabMode::None);
            window.set_cursor_visible(true);
            self.captured = false;
        }
    }

    /// 标题栏：拖着文件时说松手后会怎样，否则显示最近的提示（拖入文件的进度、截图存在哪……）。
    fn update_title(&self) {
        let Some(window) = &self.window else { return };
        let base = &self.session.title;
        let extra = match file_drop::hint(&self.hovered, self.dropper.is_some()) {
            Some(hint) => Some(hint.text()),
            None => self.status.as_ref().map(|(text, _)| text.clone()),
        };
        match extra {
            // 窗口常是竖着的、很窄，标题放不下时从末尾截掉：要紧的放前面。
            Some(extra) => window.set_title(&format!("{extra} — {base}")),
            None => window.set_title(base),
        }
    }

    /// 松开所有按键和触点（窗口失焦、换方案、打开键位编辑时，避免客户机里留下「粘住」的输入）。
    fn release_everything(&mut self) {
        self.engine.reset(&mut self.outputs);
        self.apply_outputs();
        self.session.touch.lock().unwrap().release_all();
        self.engine_buttons.clear();
        self.esc_used = false;
        self.set_capture(false);
        for (_, code) in self.typed_keys.drain() {
            self.session.keyboard.key(code, false);
        }
    }

    /// 打字的时候：输入框有焦点，也没在编辑键位。
    fn typing_active(&self) -> bool {
        self.typing && self.editor.is_none() && self.files.is_none() && self.location.is_none()
    }

    /// 输入框有焦点时的按键：打出来的字交给输入框，退格、回车、方向键这些直接送进安卓（不经过键位方案）。
    /// 处理掉了返回 `true`。
    fn typing_key(&mut self, code: KeyCode, event: &KeyEvent) -> bool {
        if event.state == ElementState::Released {
            if let Some(linux) = self.typed_keys.remove(&code) {
                self.session.keyboard.key(linux, false);
                return true;
            }
            // 打字时按下的字母键松开时什么都不用做。
            return self.typing_active();
        }
        if !self.typing_active() {
            return false;
        }
        if self.shortcut(code).is_some() {
            // 播放器的快捷键照常用；按住时的自动重复不要。
            return event.repeat;
        }
        if let Some(boost) = &self.session.boost {
            boost.poke();
        }
        // macOS 上这次按键直接上屏的字（经 insertText: 收下的，中文标点不会变成英文的）。
        let inserted = typing::take_inserted();
        let shortcut_held = self.modifiers.control_key() || self.modifiers.super_key();
        if let Some(text) = typing::text_of(event, self.modifiers) {
            if typing::installed() {
                for text in inserted {
                    self.commit_text(&text);
                }
            } else {
                self.commit_text(text);
            }
            return true;
        }
        if !shortcut_held {
            for text in inserted {
                self.commit_text(&text);
            }
        }
        if typing::is_ime_key(event) || event.repeat {
            // 输入法正在处理的键不归我们；按住不放时安卓自己会重复。
            return true;
        }
        let Some(key) = keys::from_keycode(code) else { return true };
        // Esc 是安卓的返回键（收起输入、退回上一层）。
        let linux = if key == Key::Escape { Some(codes::KEY_BACK) } else { key.linux_code() };
        if let Some(linux) = linux {
            self.session.keyboard.key(linux, true);
            self.typed_keys.insert(code, linux);
        }
        true
    }

    fn commit_text(&mut self, text: &str) {
        if !self.typing_active() {
            return;
        }
        self.composing = false;
        if let Some(link) = &self.ime {
            link.commit(text);
        }
    }

    /// 电脑的输入法：拼写中的字先显示在安卓的输入框里，选好后上屏。
    fn on_host_ime(&mut self, event: Ime) {
        let Some(link) = &self.ime else { return };
        match event {
            Ime::Preedit(text, _) => {
                if text.is_empty() && !self.composing {
                    return;
                }
                self.composing = !text.is_empty();
                link.compose(&text);
            }
            Ime::Commit(text) => {
                self.composing = false;
                link.commit(&text);
            }
            Ime::Enabled | Ime::Disabled => {}
        }
    }

    /// 安卓里的输入框得到、失去焦点，光标挪了。
    fn on_guest_ime(&mut self, event: ime::Event) {
        match event {
            ime::Event::Editing(on) => {
                if on == self.typing {
                    return;
                }
                self.typing = on;
                self.ime_cursor = None;
                self.composing = false;
                if on {
                    // 正按着的游戏键先松开（不然角色一直往前走），鼠标视角也退出来，好点输入框。
                    self.release_everything();
                }
                self.sync_clipboard(true);
            }
            ime::Event::Cursor { x, top, bottom } => self.ime_cursor = Some((x, top, bottom)),
            ime::Event::Clipboard(text) => {
                if let Some(sync) = &mut self.clipboard {
                    sync.guest_copied(text);
                }
                return;
            }
            ime::Event::Rotation(quarters) => {
                self.set_rotation(Rotation::from_quarters(quarters));
                return;
            }
        }
        self.sync_ime();
    }

    /// 打字时打开窗口上电脑的输入法，候选窗放在输入框的光标旁边；不打字时关掉（免得游戏键被输入法吃掉）。
    fn sync_ime(&mut self) {
        let Some(window) = self.window.clone() else { return };
        // 「定位」面板里的输入框也要电脑的输入法（打全角逗号之类）。
        let allowed = self.typing_active() || self.location.is_some();
        if allowed != self.ime_allowed {
            self.ime_allowed = allowed;
            self.ime_area = None;
            window.set_ime_allowed(allowed);
        }
        if !allowed {
            return;
        }
        let area = if self.location.is_some() {
            let v = self.viewport;
            (v.x + v.width / 2, v.y + v.height / 2, 1)
        } else {
            self.ime_area_now()
        };
        if self.ime_area != Some(area) {
            self.ime_area = Some(area);
            window.set_ime_cursor_area(PhysicalPosition::new(area.0, area.1), PhysicalSize::new(1, area.2));
        }
    }

    /// 候选窗贴着的地方（窗口物理像素）：输入框的光标；输入框不报光标时用画面下方的正中。
    fn ime_area_now(&self) -> (u32, u32, u32) {
        // 输入框的光标是安卓按转正后的屏幕报的。
        let (width, height) = self.rotation.upright((self.session.display.width(), self.session.display.height()));
        let (width, height) = (width.max(1) as f64, height.max(1) as f64);
        let (x, top, bottom) = match self.ime_cursor {
            Some((x, top, bottom)) => (x as f64, top as f64, bottom as f64),
            None => (width / 2.0, height * 0.75, height * 0.75),
        };
        let v = self.viewport;
        let (sx, sy) = (v.width as f64 / width, v.height as f64 / height);
        let x = v.x as f64 + x.clamp(0.0, width) * sx;
        let top = v.y as f64 + top.clamp(0.0, height) * sy;
        let bottom = v.y as f64 + bottom.clamp(0.0, height) * sy;
        (x.round() as u32, top.round() as u32, ((bottom - top).round() as u32).max(1))
    }

    /// 方案里有没有用到这个键。
    fn bound(&self, key: Key) -> bool {
        self.engine.profile().mappings.iter().any(|m| m.keys().contains(&key))
    }

    /// 播放器自己的快捷键（按下、松开都吃掉，不给安卓）。macOS 上的其余命令在菜单栏里，带 ⌘ 的快捷键由菜单处理。
    fn shortcut(&self, code: KeyCode) -> Option<Command> {
        match code {
            KeyCode::F11 => Some(Command::Fullscreen),
            #[cfg(not(target_os = "macos"))]
            KeyCode::KeyK if self.modifiers.control_key() && self.modifiers.shift_key() => Some(Command::Editor),
            #[cfg(not(target_os = "macos"))]
            KeyCode::KeyR if self.modifiers.control_key() && self.modifiers.shift_key() => Some(Command::Rotate),
            #[cfg(not(target_os = "macos"))]
            KeyCode::KeyN if self.modifiers.control_key() && self.modifiers.shift_key() => Some(Command::NewWindow),
            _ => None,
        }
    }

    fn keyboard(&mut self, event_loop: &ActiveEventLoop, code: KeyCode, down: bool) {
        if let Some(command) = self.shortcut(code) {
            if down {
                self.command(event_loop, command);
            }
            return;
        }
        if self.files.is_some() {
            // 面板开着时键盘不给安卓；Esc 关上面板。
            if down && code == KeyCode::Escape {
                self.close_files();
            }
            return;
        }
        if self.location.is_some() {
            if down && code == KeyCode::Escape {
                self.close_location();
            }
            return;
        }
        let Some(key) = keys::from_keycode(code) else { return };
        if let Some(editor) = &mut self.editor {
            // 编辑时按键都归编辑器（改键、Esc 一层层退），不给安卓。
            if down {
                self.editor_action = editor.key(key);
                self.ui_changed();
            }
            return;
        }
        if key == Key::Escape && !self.bound(Key::Escape) {
            // 鼠标视角里按 Esc 先把光标还回来（像电脑游戏那样），再按才是安卓的返回。
            if down && self.engine.cursor_captured() {
                self.engine.leave_look(&mut self.outputs);
                self.apply_outputs();
                self.esc_used = true;
                return;
            }
            if !down && std::mem::take(&mut self.esc_used) {
                return;
            }
        }
        self.feed(InputEvent::Key { key, down });
    }

    fn mouse_button(&mut self, window: &Window, event: &WindowEvent) {
        let WindowEvent::MouseInput { state, button, .. } = *event else { return };
        let key = keys::from_mouse_button(button);
        let down = state == ElementState::Pressed;
        if self.location.is_some() {
            if self.canvas.on_event(window, event) {
                self.ui_changed();
            }
            return;
        }
        if self.files.is_some() {
            if button == winit::event::MouseButton::Left {
                self.left_down = down;
                if !down {
                    self.drag_armed = None;
                }
            }
            if self.canvas.on_event(window, event) {
                self.ui_changed();
            }
            return;
        }
        if let Some(editor) = &mut self.editor {
            // 左键用来拖、点界面；别的键在等新按键时就是新按键。
            if let Some(key) = key.filter(|&k| down && k != Key::MouseLeft) {
                self.editor_action = editor.key(key);
                self.ui_dirty = true;
            }
            if self.canvas.on_event(window, event) {
                self.ui_dirty = true;
            }
            if self.ui_dirty {
                window.request_redraw();
            }
            return;
        }
        match key {
            Some(key) if !down && self.engine_buttons.remove(&key) => self.feed(InputEvent::Key { key, down }),
            Some(key) if down && (self.captured || !self.pointer_on_bar) => {
                self.engine_buttons.insert(key);
                self.feed(InputEvent::Key { key, down });
            }
            _ => {
                if self.canvas.on_event(window, event) {
                    self.ui_changed();
                }
            }
        }
    }

    fn gamepad(&mut self) {
        if self.gamepads.poll(&mut self.pad_events) {
            self.ui_dirty = true;
            self.redraw();
        }
        if self.pad_events.is_empty() {
            return;
        }
        let mut events = std::mem::take(&mut self.pad_events);
        for event in events.drain(..) {
            match (&mut self.editor, event) {
                (Some(editor), InputEvent::Key { key, down: true }) => {
                    self.editor_action = editor.key(key);
                    self.ui_dirty = true;
                }
                (Some(_), _) => {}
                (None, event) => self.feed(event),
            }
        }
        self.pad_events = events;
        if self.ui_dirty {
            self.redraw();
        }
    }
}

/// 下一个录屏文件：「影片/Peregrine/录屏 N.mp4」。
fn recording_path() -> Result<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).context("找不到主目录")?;
    let dir = PathBuf::from(home).join(if cfg!(windows) { "Videos" } else { "Movies" }).join("Peregrine");
    std::fs::create_dir_all(&dir).with_context(|| format!("创建 {}", dir.display()))?;
    (1..).map(|n| dir.join(format!("录屏 {n}.mp4"))).find(|p| !p.exists()).context("录屏编号用完了")
}

/// 截图存进「图片/Peregrine」，返回文件路径。
fn save_screenshot(display: &Display, rotation: Rotation) -> Result<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).context("找不到主目录")?;
    let dir = PathBuf::from(home).join("Pictures").join("Peregrine");
    std::fs::create_dir_all(&dir).with_context(|| format!("创建 {}", dir.display()))?;
    let frame = display.snapshot();
    if frame.width == 0 {
        bail!("安卓还没有画面");
    }
    // 按顺序编号：不为文件名里的本地时间引入日期库，编号也一样好找。
    let path = (1..).map(|n| dir.join(format!("截图 {n}.png"))).find(|p| !p.exists()).context("截图编号用完了")?;
    if rotation == Rotation::R0 {
        crate::ui::save_png(&frame.pixels, frame.width as usize, frame.height as usize, &path)?;
    } else {
        // 存转正以后的样子（和窗口里看到的一样）。
        let (width, height) = rotation.upright((frame.width, frame.height));
        let mut upright = vec![0u32; width as usize * height as usize];
        let view = Viewport { x: 0, y: 0, width, height };
        Scaler::default().blit(&frame.pixels, (frame.width, frame.height), &mut upright, (width, height), view, rotation);
        crate::ui::save_png(&upright, width as usize, height as usize, &path)?;
    }
    Ok(path)
}

/// 让渲染器在窗口里画面那一块（`viewport`，物理像素）放一个子视图直接画上去；`hidden` 时放到窗口外面（大小不变）。
fn attach_gpu_window(window: &Window, viewport: Viewport, display: (u32, u32), hidden: bool) -> bool {
    let Some(renderer) = peregrine_vmm::gfxstream::current() else { return false };
    let Some(native) = native_window(window) else { return false };
    // macOS 按点（point）摆子视图、按 dpr 出像素；Windows 的子窗口直接按物理像素建。
    let scale = if cfg!(target_os = "macos") { window.scale_factor() } else { 1.0 };
    let to = |v: u32| (v as f64 / scale).round() as i32;
    let width = to(viewport.width).max(1);
    let at = peregrine_vmm::gfxstream::WindowRect {
        x: if hidden { -width - 16 } else { to(viewport.x) },
        y: to(viewport.y),
        width,
        height: to(viewport.height).max(1),
        scale: scale as f32,
    };
    // SAFETY：窗口活着（self.window 持有它），这里是事件循环所在的界面线程。
    let Some(exact) = (unsafe { renderer.attach_window(native, at, display.0, display.1) }) else { return false };
    if !exact {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            log::info!(
                "这个 gfxstream 库不支持按屏幕缩放比例画（没打 scripts/gfxstream-patches 的补丁），高分屏上会糊一点"
            )
        });
    }
    true
}

/// 渲染器要的原生窗口：macOS 上是 `NSWindow*`，Windows 上是 `HWND`。
fn native_window(window: &Window) -> Option<*mut std::ffi::c_void> {
    match window.window_handle().ok()?.as_raw() {
        #[cfg(target_os = "macos")]
        RawWindowHandle::AppKit(h) => unsafe { ns_window_of(h.ns_view.as_ptr()) },
        #[cfg(windows)]
        RawWindowHandle::Win32(h) => Some(h.hwnd.get() as *mut std::ffi::c_void),
        _ => None,
    }
}

/// `[view window]`。不为这一个调用引入 Objective-C 的绑定库，直接走运行时。
#[cfg(target_os = "macos")]
unsafe fn ns_window_of(view: *mut std::ffi::c_void) -> Option<*mut std::ffi::c_void> {
    use std::ffi::{c_char, c_void};
    #[link(name = "objc")]
    extern "C" {
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }
    // arm64 上 objc_msgSend 要按被调方法的真实签名调用。
    let send: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
    let window = send(view, sel_registerName(c"window".as_ptr()));
    (!window.is_null()).then_some(window)
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            if let Err(e) = self.create_window(event_loop) {
                self.error = Some(format!("创建窗口失败: {e:#}"));
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Frame => self.redraw(),
            UserEvent::MachineExited(reason) => {
                if !reason.is_empty() {
                    self.error = Some(reason);
                }
                event_loop.exit();
            }
            UserEvent::Drop(status) => {
                let until = match &status {
                    Status::Busy(_) => None,
                    Status::Done(done) => {
                        log::info!("{}", status.text());
                        Some(Instant::now() + if done.ok { STATUS_SHOWN } else { FAILURE_SHOWN })
                    }
                };
                self.status = Some((status.text(), until));
                self.drop_card = Some((status, until));
                self.update_title();
                self.ui_changed();
            }
            UserEvent::Command(command) => self.command(event_loop, command),
            UserEvent::Foreground(package) => self.on_foreground(package),
            UserEvent::Notice(text) => self.notice(text),
            UserEvent::Ime(event) => self.on_guest_ime(event),
            UserEvent::Files(entries) => {
                if let Some(panel) = &mut self.files {
                    panel.loaded(entries);
                    self.ui_changed();
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let Some(window) = self.window.clone() else { return };
        match event {
            WindowEvent::CloseRequested => self.quit(event_loop),
            WindowEvent::RedrawRequested => {
                self.render();
                self.after_render(event_loop);
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                // 挪到缩放比例不同的屏幕上时像素尺寸可能没变，但子视图要按新的比例重新摆。
                if matches!(event, WindowEvent::ScaleFactorChanged { .. }) {
                    self.direct_size = None;
                }
                self.canvas.on_event(&window, &event);
                self.ui_changed();
            }
            WindowEvent::Focused(focused) => {
                if focused {
                    self.sync_clipboard(true);
                } else {
                    self.release_everything();
                    if let Some(sync) = &mut self.clipboard {
                        sync.pause();
                    }
                }
                self.canvas.on_event(&window, &event);
            }
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::HoveredFile(path) => {
                self.hovered.push(path);
                self.update_title();
                self.ui_changed();
            }
            WindowEvent::HoveredFileCancelled => {
                self.hovered.clear();
                self.update_title();
                self.ui_changed();
            }
            WindowEvent::DroppedFile(path) => {
                self.hovered.clear();
                match &self.dropper {
                    Some(dropper) => dropper.drop_file(path),
                    None => {
                        let until = Some(Instant::now() + FAILURE_SHOWN);
                        let done = file_drop::Done {
                            ok: false,
                            headline: t!("不能拖入文件", "Can't drop files here").into(),
                            note: t!("这台虚拟机没开 adb", "adb isn't enabled for this machine").into(),
                            ..Default::default()
                        };
                        let status = Status::Done(done);
                        self.status = Some((status.text(), until));
                        self.drop_card = Some((status, until));
                    }
                }
                self.update_title();
                self.ui_changed();
            }
            WindowEvent::CursorMoved { position, .. } => {
                let width = window.inner_size().width;
                let on_bar = position.x >= width.saturating_sub(bar_pixels(window.scale_factor())) as f64;
                // 光标离开侧边栏时也告诉界面一声，按钮的悬停效果才会撤掉。
                let ui_owns = self.editor.is_some() || self.files.is_some() || self.location.is_some();
                if (ui_owns || on_bar || self.pointer_on_bar) && self.canvas.on_event(&window, &event) {
                    self.ui_changed();
                }
                self.pointer_on_bar = on_bar;
                if self.drag_armed.is_some() {
                    self.start_drag_out(&window);
                }
                if !self.captured && !ui_owns {
                    let (x, y) = self.viewport.normalize(position.x, position.y);
                    self.feed(InputEvent::PointerMove { x, y });
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.pointer_on_bar = false;
                if self.canvas.on_event(&window, &event) {
                    self.ui_changed();
                }
            }
            WindowEvent::MouseInput { .. } => self.mouse_button(&window, &event),
            WindowEvent::MouseWheel { delta, .. } => {
                let amount = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32,
                };
                if self.files.is_some() || self.location.is_some() {
                    if self.canvas.on_event(&window, &event) {
                        self.ui_changed();
                    }
                    return;
                }
                if amount == 0.0 || self.pointer_on_bar {
                    return;
                }
                // 滚轮没有「松开」，按一下再立刻放开。
                let key = if amount > 0.0 { Key::WheelUp } else { Key::WheelDown };
                if let Some(editor) = &mut self.editor {
                    self.editor_action = editor.key(key);
                    self.ui_changed();
                    return;
                }
                self.feed(InputEvent::Key { key, down: true });
                self.feed(InputEvent::Key { key, down: false });
            }
            WindowEvent::KeyboardInput { .. } if self.location.is_some() => {
                // 「定位」面板开着：按键归面板里的输入框（Esc 关上面板）。
                if self.canvas.on_event(&window, &event) {
                    self.ui_changed();
                }
                if let WindowEvent::KeyboardInput { event: key, .. } = &event {
                    if key.state == ElementState::Pressed && key.physical_key == PhysicalKey::Code(KeyCode::Escape) {
                        self.close_location();
                    }
                }
            }
            WindowEvent::Ime(_) if self.location.is_some() => {
                if self.canvas.on_event(&window, &event) {
                    self.ui_changed();
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let PhysicalKey::Code(code) = event.physical_key else { return };
                if self.typing_key(code, &event) {
                    return;
                }
                // 系统的按键自动重复不要：游戏里按住就是按住。
                if !event.repeat {
                    self.keyboard(event_loop, code, event.state == ElementState::Pressed);
                }
            }
            WindowEvent::Ime(event) => self.on_host_ime(event),
            _ => {}
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        // 光标被捕获后窗口收不到位置变化，改用鼠标的原始位移（视角控制用）。
        if let DeviceEvent::MouseMotion { delta } = event {
            if self.captured && self.editor.is_none() {
                self.feed(InputEvent::PointerDelta { dx: delta.0 as f32, dy: delta.1 as f32 });
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // 不跟着按键来的字（macOS 的表情与符号面板里点的）。
        for text in typing::take_inserted() {
            self.commit_text(&text);
        }
        self.sync_ime();
        let now = Instant::now();
        if self.status.as_ref().is_some_and(|(_, until)| until.is_some_and(|until| now >= until)) {
            self.status = None;
            self.update_title();
        }
        if self.drop_card.as_ref().is_some_and(|(_, until)| until.is_some_and(|until| now >= until)) {
            self.drop_card = None;
            self.ui_changed();
        }
        self.gamepad();
        if let Some((at, before)) = self.rotate_check {
            if now >= at {
                self.rotate_check = None;
                if self.rotation == before {
                    // 撤回刚才的设置：不然之后打开能转的应用时会突然转过去。
                    self.lock_rotation(if before.sideways() { 1 } else { 0 });
                    self.notice(
                        t!(
                            "这个界面固定了方向，安卓不让转（桌面和多数游戏都是这样）",
                            "This screen has a fixed orientation and Android won't rotate it (like the home screen and most games)"
                        )
                        .into(),
                    );
                }
            }
        }
        if self.clipboard.as_ref().and_then(|sync| sync.next_poll()).is_some_and(|at| now >= at) {
            self.sync_clipboard(false);
        }
        if self.canvas.next_repaint.is_some_and(|at| now >= at) {
            self.canvas.next_repaint = None;
            self.ui_changed();
        }
        let elapsed = now - self.last_tick;
        if elapsed >= TICK {
            self.last_tick = now;
            // 窗口被拖动等情况下循环会停顿很久，别让引擎一下子跳过去一大段时间。
            self.engine.tick(elapsed.min(Duration::from_millis(50)), &mut self.outputs);
            self.apply_outputs();
        }
        let mut wake = self.last_tick + TICK;
        if let Some(at) = self.canvas.next_repaint {
            wake = wake.min(at);
        }
        if let Some(at) = self.clipboard.as_ref().and_then(|sync| sync.next_poll()) {
            wake = wake.min(at);
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(wake));
    }
}
