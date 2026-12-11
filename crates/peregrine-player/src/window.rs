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
}

/// 运行窗口事件循环直到窗口关闭或虚拟机停机。`setup` 拿到的代理可以从别的线程往窗口发事件。
pub fn run(session: Session, setup: impl FnOnce(EventLoopProxy<UserEvent>)) -> Result<()> {
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    let redraw_pending = Arc::new(AtomicBool::new(false));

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
    };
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
