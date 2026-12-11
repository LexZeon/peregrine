//! 主机侧的显示面：虚拟显卡把客户机的画面写到这里，窗口 / 截图 / 录屏从这里读。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// 能同时盖住两个矩形的最小矩形。
    pub fn union(&self, other: &Rect) -> Rect {
        if self.is_empty() {
            return *other;
        }
        if other.is_empty() {
            return *self;
        }
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = (self.x + self.width).max(other.x + other.width);
        let bottom = (self.y + self.height).max(other.y + other.height);
        Rect { x, y, width: right - x, height: bottom - y }
    }

    pub fn intersect(&self, other: &Rect) -> Rect {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = (self.x + self.width).min(other.x + other.width);
        let bottom = (self.y + self.height).min(other.y + other.height);
        if right <= x || bottom <= y {
            return Rect { x: 0, y: 0, width: 0, height: 0 };
        }
        Rect { x, y, width: right - x, height: bottom - y }
    }
}

/// 一帧画面。像素是 `0xAARRGGBB`（小端内存里是 B、G、R、A），行与行之间没有填充。
#[derive(Clone, Default)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
    /// 自上次 [`Display::take_dirty`] 以来变过的区域。
    dirty: Option<Rect>,
}

impl Frame {
    pub fn resize(&mut self, width: u32, height: u32) {
        if (self.width, self.height) != (width, height) {
            self.width = width;
            self.height = height;
            self.pixels.clear();
            self.pixels.resize(width as usize * height as usize, 0xff00_0000);
            self.dirty = Some(Rect { x: 0, y: 0, width, height });
        }
    }

    pub fn mark_dirty(&mut self, rect: Rect) {
        self.dirty = Some(match self.dirty {
            Some(d) => d.union(&rect),
            None => rect,
        });
    }
}

type Listener = Box<dyn Fn() + Send + Sync>;

struct Inner {
    /// 告诉客户机的屏幕分辨率与刷新率。
    mode: (u32, u32, u32),
    frame: Mutex<Frame>,
    generation: AtomicU64,
    listener: Mutex<Option<Listener>>,
}

/// 可以随意克隆的显示面句柄。
#[derive(Clone)]
pub struct Display {
    inner: Arc<Inner>,
}

impl Display {
    /// `width` × `height` 是告诉客户机的屏幕分辨率，`refresh_hz` 是刷新率。
    pub fn new(width: u32, height: u32, refresh_hz: u32) -> Display {
        Display {
            inner: Arc::new(Inner {
                mode: (width, height, refresh_hz.max(1)),
                frame: Mutex::new(Frame::default()),
                generation: AtomicU64::new(0),
                listener: Mutex::new(None),
            }),
        }
    }

    pub fn width(&self) -> u32 {
        self.inner.mode.0
    }

    pub fn height(&self) -> u32 {
        self.inner.mode.1
    }

    pub fn refresh_hz(&self) -> u32 {
        self.inner.mode.2
    }

    /// 每当画面更新就在显卡线程上调用一次；回调里只应做「唤醒界面线程」这类轻活。
    pub fn set_listener(&self, listener: impl Fn() + Send + Sync + 'static) {
        *self.inner.listener.lock().unwrap() = Some(Box::new(listener));
    }

    /// 画面更新过多少次。界面可以用它判断要不要重画。
    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Acquire)
    }

    /// 锁住当前画面。持锁期间显卡线程会等，所以拷完就放。
    pub fn frame(&self) -> MutexGuard<'_, Frame> {
        self.inner.frame.lock().unwrap()
    }

    /// 取走脏区域（下次再问就只有之后新变的部分）。
    pub fn take_dirty(frame: &mut Frame) -> Option<Rect> {
        frame.dirty.take()
    }

    /// 截图：当前画面的一份拷贝。
    pub fn snapshot(&self) -> Frame {
        self.frame().clone()
    }

    /// 显卡侧：修改画面并通知监听者。
    pub(crate) fn update(&self, f: impl FnOnce(&mut Frame)) {
        f(&mut self.inner.frame.lock().unwrap());
        self.inner.generation.fetch_add(1, Ordering::Release);
        if let Some(listener) = &*self.inner.listener.lock().unwrap() {
            listener();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_union_and_intersection() {
        let a = Rect { x: 10, y: 10, width: 20, height: 20 };
        let b = Rect { x: 20, y: 5, width: 30, height: 10 };
        assert_eq!(a.union(&b), Rect { x: 10, y: 5, width: 40, height: 25 });
        assert_eq!(a.intersect(&b), Rect { x: 20, y: 10, width: 10, height: 5 });
        assert!(a.intersect(&Rect { x: 100, y: 100, width: 5, height: 5 }).is_empty());
    }

    #[test]
    fn updates_bump_generation_and_notify() {
        let display = Display::new(4, 2, 60);
        let hits = Arc::new(AtomicU64::new(0));
        let h = hits.clone();
        display.set_listener(move || {
            h.fetch_add(1, Ordering::SeqCst);
        });
        display.update(|f| f.resize(4, 2));
        assert_eq!((display.generation(), hits.load(Ordering::SeqCst)), (1, 1));
        let mut frame = display.frame();
        assert_eq!(frame.pixels.len(), 8);
        assert_eq!(Display::take_dirty(&mut frame), Some(Rect { x: 0, y: 0, width: 4, height: 2 }));
        assert_eq!(Display::take_dirty(&mut frame), None);
    }
}
