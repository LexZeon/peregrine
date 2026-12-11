//! 播放器窗口：显示客户机画面，把鼠标和键盘变成触摸和按键。

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use peregrine_keymap::{Engine, InputEvent, Key, Output, Profile, TouchPhase as MapPhase};
use peregrine_vmm::display::Display;
use peregrine_vmm::virtio::input::{Keyboard, TouchPhase, TouchPoint, TouchScreen};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::PhysicalKey;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{CursorGrabMode, Window, WindowId};

use crate::keys;
use crate::scale::{Scaler, Viewport};

/// 键位引擎的推进间隔。摇杆平滑、连点、宏都靠它驱动；4 毫秒对应 250 Hz，高于任何屏幕的刷新率。
const TICK: Duration = Duration::from_millis(4);

#[derive(Debug)]
pub enum UserEvent {
    /// 客户机画面更新了。
    Frame,
    /// 虚拟机停了，附带给用户看的原因（空表示正常关机）。
    MachineExited(String),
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
}

/// 运行窗口事件循环直到窗口关闭或虚拟机停机。`setup` 拿到的代理可以从别的线程往窗口发事件。
pub fn run(session: Session, setup: impl FnOnce(EventLoopProxy<UserEvent>)) -> Result<()> {
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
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
    };
    app.direct = app.session.gpu_direct;
    event_loop.run_app(&mut app)?;
    match app.error {
        Some(e) => Err(anyhow!(e)),
        None => Ok(()),
    }
}

impl App {
    fn create_window(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let (width, height) = (self.session.display.width() as f64, self.session.display.height() as f64);
        // 初始大小：尽量 1:1，但不超过屏幕的 85%。
        let mut scale = 1.0f64;
        if let Some(monitor) = event_loop.primary_monitor() {
            let size = monitor.size().to_logical::<f64>(monitor.scale_factor());
            scale = scale.min(size.width * 0.85 / width).min(size.height * 0.85 / height);
        }
        let attributes = Window::default_attributes()
            .with_title(&self.session.title)
            .with_active(self.session.take_focus)
            .with_inner_size(LogicalSize::new(width * scale, height * scale));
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
