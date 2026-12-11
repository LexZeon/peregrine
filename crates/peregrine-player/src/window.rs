//! 播放器窗口：显示客户机画面，把鼠标和键盘变成触摸和按键。

use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use peregrine_keymap::{Engine, InputEvent, Key, Output, Profile, TouchPhase as MapPhase};
use peregrine_vmm::display::Display;
use peregrine_vmm::virtio::input::{Keyboard, TouchPhase, TouchPoint, TouchScreen};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::PhysicalKey;
use winit::platform::run_on_demand::EventLoopExtRunOnDemand;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{CursorGrabMode, Window, WindowId};

use crate::file_drop::{self, Action, Dropper, Status};
use crate::keys;
use crate::scale::{Scaler, Viewport};

/// 拖入文件的结果在标题栏上留多久。
const STATUS_SHOWN: Duration = Duration::from_secs(8);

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
    /// 性能保持：有输入时告诉它，让它马上开（见 `peregrine_hv::HostBoost::poke`）。
    pub boost: Option<Arc<peregrine_hv::HostBoost>>,
    /// 安卓用的是显卡渲染（gfxstream）：试着让渲染器直接画到窗口上，画面不经过 CPU。
    pub gpu_direct: bool,
    /// 窗口默认大小 = 安卓的像素 × 这个比例（逻辑点）。密度按分辨率提高时它变小，窗口大小不变。
    pub ui_scale: f64,
    /// 安卓的 adb 地址；拖进窗口的文件经它装进安卓。没有时不接受拖入。
    pub adb: Option<SocketAddr>,
    /// 一启动就当作拖了进来的文件（`--drop`，自动化测试用）。
    pub dropped: Vec<PathBuf>,
    /// 关窗口时调用，用来停掉虚拟机。
    pub on_close: Box<dyn FnMut()>,
}

type Surface = softbuffer::Surface<Arc<Window>, Arc<Window>>;

struct App {
    session: Session,
    engine: Engine,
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
    /// 上次按多大的窗口放子视图、涂边（物理像素）；没变就什么都不用做。
    direct_size: Option<(u32, u32)>,
    dropper: Option<Dropper>,
    /// 正拖在窗口上方、还没松手的文件。
    hovered: Vec<PathBuf>,
    /// 标题栏上拖入文件的进度，以及（做完了的话）什么时候撤掉。
    status: Option<(String, Option<Instant>)>,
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

    let engine = Engine::new(session.profile.clone());
    let mut app = App {
        session,
        engine,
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
        direct: false,
        direct_size: None,
        dropper,
        hovered: Vec::new(),
        status: None,
    };
    app.direct = app.session.gpu_direct;
    event_loop.run_app_on_demand(&mut app)?;
    match app.error {
        Some(e) => Err(anyhow!(e)),
        None => Ok(()),
    }
}

impl App {
    fn create_window(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let (pixels_w, pixels_h) = (self.session.display.width(), self.session.display.height());
        let (width, height) = (pixels_w as f64 * self.session.ui_scale, pixels_h as f64 * self.session.ui_scale);
        // 初始大小：安卓界面按 240 dpi 时的大小，但不超过屏幕的 85%。
        let mut scale = 1.0f64;
        let mut monitor_scale = 1.0;
        if let Some(monitor) = event_loop.primary_monitor() {
            monitor_scale = monitor.scale_factor();
            let size = monitor.size().to_logical::<f64>(monitor_scale);
            let share = crate::settings::WINDOW_SHARE;
            scale = scale.min(size.width * share / width).min(size.height * share / height);
        }
        let logical = LogicalSize::new(width * scale, height * scale);
        // 实际像素和安卓的分辨率差不多时干脆一比一：画面不缩放最清楚（自动清晰度就是按这个算的）。
        let physical = logical.to_physical::<f64>(monitor_scale);
        let size: winit::dpi::Size = if (physical.height - pixels_h as f64).abs() <= pixels_h as f64 * 0.08 {
            PhysicalSize::new(pixels_w, pixels_h).into()
        } else {
            logical.into()
        };
        let attributes = Window::default_attributes()
            .with_title(&self.session.title)
            .with_active(self.session.take_focus)
            .with_window_icon(crate::icon::window_icon())
            .with_inner_size(size);
        // Windows 的任务栏按钮用窗口的大图标（with_window_icon 设的是标题栏的小图标）。
        #[cfg(windows)]
        let attributes = {
            use winit::platform::windows::WindowAttributesExtWindows;
            attributes.with_taskbar_icon(crate::icon::window_icon())
        };
        let window = Arc::new(event_loop.create_window(attributes)?);
        let context = softbuffer::Context::new(window.clone()).map_err(|e| anyhow!("创建绘图上下文失败: {e}"))?;
        let surface = Surface::new(&context, window.clone()).map_err(|e| anyhow!("创建绘图表面失败: {e}"))?;
        self.surface = Some(surface);
        self.window = Some(window);
        Ok(())
    }

    fn render(&mut self) {
        self.redraw_pending.store(false, Ordering::Release);
        let (Some(window), Some(surface)) = (&self.window, &mut self.surface) else { return };
        let size = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return };
        if surface.resize(w, h).is_err() {
            return;
        }
        if self.direct {
            let display = (self.session.display.width(), self.session.display.height());
            self.viewport = Viewport::fit(display, (size.width, size.height));
            if self.direct_size == Some((size.width, size.height)) {
                return;
            }
            if attach_gpu_window(window, self.viewport, display) {
                // 子视图盖住画面那一块，四周留的边涂黑。
                if let Ok(mut buffer) = surface.buffer_mut() {
                    buffer.fill(0);
                    let _ = buffer.present();
                }
                static ANNOUNCED: std::sync::Once = std::sync::Once::new();
                ANNOUNCED.call_once(|| log::info!("画面由 GPU 直接画到窗口上（不经过 CPU 拷贝）"));
                self.direct_size = Some((size.width, size.height));
                return;
            }
            log::warn!("渲染器没法直接画到这个窗口上，改用 CPU 把画面拷到窗口");
            self.direct = false;
            self.session.display.set_pixels_on_demand(false);
        }
        let Ok(mut buffer) = surface.buffer_mut() else { return };
        {
            let frame = self.session.display.frame();
            // 画面还没出来时按配置的分辨率占位，这样点击坐标从一开始就是对的。
            let frame_size = if frame.width > 0 {
                (frame.width, frame.height)
            } else {
                (self.session.display.width(), self.session.display.height())
            };
            self.viewport = Viewport::fit(frame_size, (size.width, size.height));
            self.scaler.blit(&frame.pixels, (frame.width, frame.height), &mut buffer, (size.width, size.height), self.viewport);
        }
        let _ = buffer.present();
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
        self.points.clear();
        let mut capture = None;
        for output in self.outputs.drain(..) {
            match output {
                Output::Touch(t) => self.points.push(TouchPoint {
                    slot: t.slot as usize,
                    phase: match t.phase {
                        MapPhase::Down => TouchPhase::Down,
                        MapPhase::Move => TouchPhase::Move,
                        MapPhase::Up => TouchPhase::Up,
                    },
                    x: (t.x.clamp(0.0, 1.0) * (width - 1.0)).round() as u32,
                    y: (t.y.clamp(0.0, 1.0) * (height - 1.0)).round() as u32,
                }),
                Output::CaptureCursor(on) => capture = Some(on),
                Output::PassKey { key, down } => {
                    if let Some(code) = key.linux_code() {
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

    /// 松开所有按键和触点（窗口失焦时，避免客户机里留下「粘住」的输入）。
    /// 标题栏：拖着文件时说松手后会怎样，否则显示拖入文件的进度或结果。
    fn update_title(&self) {
        let Some(window) = &self.window else { return };
        let base = &self.session.title;
        let extra = if !self.hovered.is_empty() {
            Some(match self.hovered.as_slice() {
                [one] => {
                    let name = one.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                    match file_drop::action_for(one) {
                        _ if self.dropper.is_none() => "这台虚拟机没开 adb，不能拖入文件".to_string(),
                        Action::Install => format!("松开鼠标安装 {name}"),
                        Action::Push { dir, .. } if dir.starts_with("/sdcard/Android/obb/") => {
                            format!("松开鼠标把游戏数据包 {name} 放进 {}", dir.trim_start_matches("/sdcard/"))
                        }
                        Action::Push { .. } => format!("松开鼠标把 {name} 放进安卓的「下载」"),
                        Action::Unsupported(why) => why,
                    }
                }
                many => format!("松开鼠标处理这 {} 个文件（安装包安装，其他放进安卓的「下载」）", many.len()),
            })
        } else {
            self.status.as_ref().map(|(text, _)| text.clone())
        };
        match extra {
            // 窗口常是竖着的、很窄，标题放不下时从末尾截掉：要紧的放前面。
            Some(extra) => window.set_title(&format!("{extra} — {base}")),
            None => window.set_title(base),
        }
    }

    fn release_everything(&mut self) {
        self.engine.reset(&mut self.outputs);
        self.apply_outputs();
        self.session.touch.lock().unwrap().release_all();
        self.set_capture(false);
    }
}

/// 让渲染器在窗口里画面那一块（`viewport`，物理像素）放一个子视图直接画上去。
fn attach_gpu_window(window: &Window, viewport: Viewport, display: (u32, u32)) -> bool {
    let Some(renderer) = peregrine_vmm::gfxstream::current() else { return false };
    let Some(native) = native_window(window) else { return false };
    // macOS 按点（point）摆子视图、按 dpr 出像素；Windows 的子窗口直接按物理像素建。
    let scale = if cfg!(target_os = "macos") { window.scale_factor() } else { 1.0 };
    let to = |v: u32| (v as f64 / scale).round() as i32;
    let at = peregrine_vmm::gfxstream::WindowRect {
        x: to(viewport.x),
        y: to(viewport.y),
        width: to(viewport.width).max(1),
        height: to(viewport.height).max(1),
        scale: scale as f32,
    };
    // SAFETY：窗口活着（self.window 持有它），这里是事件循环所在的界面线程。
    let Some(exact) = (unsafe { renderer.attach_window(native, at, display.0, display.1) }) else { return false };
    if !exact {
        log::info!(
            "这个 gfxstream 库不支持按屏幕缩放比例画（没打 scripts/gfxstream-patches 的补丁），高分屏上会糊一点"
        );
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
            UserEvent::Frame => {
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            UserEvent::MachineExited(reason) => {
                if !reason.is_empty() {
                    self.error = Some(reason);
                }
                event_loop.exit();
            }
            UserEvent::Drop(status) => {
                self.status = Some(match status {
                    Status::Busy(text) => (text, None),
                    Status::Done(text) => {
                        log::info!("{text}");
                        (text, Some(Instant::now() + STATUS_SHOWN))
                    }
                });
                self.update_title();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                (self.session.on_close)();
                event_loop.exit();
            }
            WindowEvent::RedrawRequested => self.render(),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                // 挪到缩放比例不同的屏幕上时像素尺寸可能没变，但子视图要按新的比例重新摆。
                if matches!(event, WindowEvent::ScaleFactorChanged { .. }) {
                    self.direct_size = None;
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::Focused(false) => self.release_everything(),
            WindowEvent::HoveredFile(path) => {
                self.hovered.push(path);
                self.update_title();
            }
            WindowEvent::HoveredFileCancelled => {
                self.hovered.clear();
                self.update_title();
            }
            WindowEvent::DroppedFile(path) => {
                self.hovered.clear();
                match &self.dropper {
                    Some(dropper) => dropper.drop_file(path),
                    None => {
                        self.status =
                            Some(("这台虚拟机没开 adb，不能拖入文件".into(), Some(Instant::now() + STATUS_SHOWN)))
                    }
                }
                self.update_title();
            }
            WindowEvent::CursorMoved { position, .. } => {
                if !self.captured {
                    let (x, y) = self.viewport.normalize(position.x, position.y);
                    self.feed(InputEvent::PointerMove { x, y });
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(key) = keys::from_mouse_button(button) {
                    self.feed(InputEvent::Key { key, down: state == ElementState::Pressed });
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let amount = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32,
                };
                // 滚轮没有「松开」，按一下再立刻放开。
                let key = if amount > 0.0 { Key::WheelUp } else { Key::WheelDown };
                if amount != 0.0 {
                    self.feed(InputEvent::Key { key, down: true });
                    self.feed(InputEvent::Key { key, down: false });
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                // 系统的按键自动重复不要：游戏里按住就是按住。
                if event.repeat {
                    return;
                }
                if let PhysicalKey::Code(code) = event.physical_key {
                    if let Some(key) = keys::from_keycode(code) {
                        self.feed(InputEvent::Key { key, down: event.state == ElementState::Pressed });
                    }
                }
            }
            _ => {}
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        // 光标被捕获后窗口收不到位置变化，改用鼠标的原始位移（视角控制用）。
        if let DeviceEvent::MouseMotion { delta } = event {
            if self.captured {
                self.feed(InputEvent::PointerDelta { dx: delta.0 as f32, dy: delta.1 as f32 });
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if self.status.as_ref().is_some_and(|(_, until)| until.is_some_and(|until| now >= until)) {
            self.status = None;
            self.update_title();
        }
        let elapsed = now - self.last_tick;
        if elapsed >= TICK {
            self.last_tick = now;
            // 窗口被拖动等情况下循环会停顿很久，别让引擎一下子跳过去一大段时间。
            self.engine.tick(elapsed.min(Duration::from_millis(50)), &mut self.outputs);
            self.apply_outputs();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.last_tick + TICK));
    }
}
