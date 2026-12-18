//! 主机侧的显示面：虚拟显卡把客户机的画面写到这里，窗口 / 截图 / 录屏从这里读。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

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
    /// 像素只在有人要时才取（显卡渲染、画面由 GPU 直接上屏时，每帧从显存读回是白费）。
    on_demand: AtomicBool,
    /// `frame` 里的像素比客户机最新的画面旧（按需模式下翻页了但还没读回）。
    stale: AtomicBool,
    /// 有人在等最新的像素，显卡侧下次醒来要读一次。
    wanted: AtomicBool,
    /// 像素读回来了（配合 `frame` 的锁用）。
    refreshed: Condvar,
    /// 一共读回过几次（在 `frame` 的锁里加）。等像素的人看它有没有变，而不是看 `stale`：客户机每秒翻页
    /// 上百次时，读回之后、等的人醒来之前，下一次翻页又把 `stale` 设上了，只看 `stale` 会一直等到超时。
    reads: AtomicU64,
    /// 叫醒显卡线程去读像素。
    refresher: Mutex<Option<Listener>>,
}

/// 可以随意克隆的显示面句柄。
#[derive(Clone)]
pub struct Display {
    inner: Arc<Inner>,
}

impl Display {
    /// `width` × `height` 是告诉客户机的屏幕分辨率，`refresh_hz` 是想要的刷新率（这个分辨率下 EDID
    /// 放不下时会降，见 [`crate::virtio::edid::achievable_refresh`]；[`Display::refresh_hz`] 是实际的）。
    pub fn new(width: u32, height: u32, refresh_hz: u32) -> Display {
        Display {
            inner: Arc::new(Inner {
                mode: (width, height, crate::virtio::edid::achievable_refresh(width, height, refresh_hz)),
                frame: Mutex::new(Frame::default()),
                generation: AtomicU64::new(0),
                listener: Mutex::new(None),
                on_demand: AtomicBool::new(false),
                stale: AtomicBool::new(false),
                wanted: AtomicBool::new(false),
                refreshed: Condvar::new(),
                reads: AtomicU64::new(0),
                refresher: Mutex::new(None),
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

    /// 截图：当前画面的一份拷贝。像素是按需取的话，先让显卡侧读一次最新的（最多等 `timeout`，
    /// 等不到就给手上最新的那份）。
    pub fn snapshot(&self) -> Frame {
        self.fresh_frame(Duration::from_secs(1)).clone()
    }

    /// 锁住当前画面，像素是最新的（见 [`Display::snapshot`]）。
    pub fn fresh_frame(&self, timeout: Duration) -> MutexGuard<'_, Frame> {
        let inner = &self.inner;
        if !inner.stale.load(Ordering::Acquire) {
            return self.frame();
        }
        let before = inner.reads.load(Ordering::Acquire);
        inner.wanted.store(true, Ordering::Release);
        if let Some(refresh) = &*inner.refresher.lock().unwrap() {
            refresh();
        }
        let deadline = Instant::now() + timeout;
        let mut frame = self.frame();
        while inner.reads.load(Ordering::Acquire) == before && inner.stale.load(Ordering::Acquire) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            frame = inner.refreshed.wait_timeout(frame, left).unwrap().0;
        }
        frame
    }

    /// 像素改成只在有人要时才取（`true`），或者每次翻页都取（`false`，默认；窗口靠 CPU 画画面时要这样）。
    pub fn set_pixels_on_demand(&self, on: bool) {
        self.inner.on_demand.store(on, Ordering::Release);
        if !on && self.inner.stale.load(Ordering::Acquire) {
            // 切回每帧都取：先把落下的这一帧补上。
            self.inner.wanted.store(true, Ordering::Release);
            if let Some(refresh) = &*self.inner.refresher.lock().unwrap() {
                refresh();
            }
        }
    }

    pub fn pixels_on_demand(&self) -> bool {
        self.inner.on_demand.load(Ordering::Acquire)
    }

    /// 显卡侧：有人要最新像素时怎么叫醒自己。
    pub(crate) fn set_refresher(&self, refresh: impl Fn() + Send + Sync + 'static) {
        *self.inner.refresher.lock().unwrap() = Some(Box::new(refresh));
    }

    /// 显卡侧：取走「有人要最新像素」的请求。
    pub(crate) fn take_wanted(&self) -> bool {
        self.inner.wanted.swap(false, Ordering::AcqRel)
    }

    /// 显卡侧，按需模式：画面变了但这次不读像素。代数照样加、监听者照样通知。
    pub(crate) fn mark_stale(&self) {
        self.inner.stale.store(true, Ordering::Release);
        self.bump();
    }

    /// 显卡侧：没有可读的画面了（比如扫描输出撤掉了），手上的就算最新，别让等的人白等。
    pub(crate) fn mark_fresh(&self) {
        let _frame = self.frame();
        self.inner.stale.store(false, Ordering::Release);
        self.inner.reads.fetch_add(1, Ordering::AcqRel);
        self.inner.refreshed.notify_all();
    }

    /// 显卡侧：修改画面并通知监听者（别的 crate 的测试也用它造画面）。
    pub fn update(&self, f: impl FnOnce(&mut Frame)) {
        {
            let mut frame = self.inner.frame.lock().unwrap();
            f(&mut frame);
            self.inner.stale.store(false, Ordering::Release);
            self.inner.reads.fetch_add(1, Ordering::AcqRel);
            self.inner.refreshed.notify_all();
        }
        self.bump();
    }

    fn bump(&self) {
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

    #[test]
    fn on_demand_snapshot_waits_for_the_gpu_side_to_read_back() {
        let display = Display::new(2, 1, 60);
        display.set_pixels_on_demand(true);
        // 「显卡线程」：被叫醒时读一次像素。
        let gpu = display.clone();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        display.set_refresher(move || tx.send(()).unwrap());
        // 只服务一次：它攥着 display 的克隆，display 里的回调又攥着 tx，通道不会自己关。
        let worker = std::thread::spawn(move || {
            if rx.recv().is_ok() {
                if gpu.take_wanted() {
                    gpu.update(|f| {
                        f.resize(2, 1);
                        f.pixels[0] = 7;
                    });
                }
            }
        });
        display.mark_stale();
        assert_eq!(display.generation(), 1, "翻页不读像素也要让代数往前走");
        let shot = display.snapshot();
        assert_eq!(shot.pixels[0], 7, "截图拿到的是读回来的最新像素");
        // 没翻页就不用再读：直接给。
        assert_eq!(display.snapshot().pixels[0], 7);
        assert!(!display.take_wanted());
        worker.join().unwrap();
    }

    /// 客户机翻页很快：读回之后马上又翻了一页（又变旧了），等像素的人也要拿到这次读回的，不能等到超时。
    #[test]
    fn a_waiter_is_not_starved_by_flips_right_after_the_read_back() {
        let display = Display::new(2, 1, 60);
        display.set_pixels_on_demand(true);
        let gpu = display.clone();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        display.set_refresher(move || tx.send(()).unwrap());
        let worker = std::thread::spawn(move || {
            if rx.recv().is_ok() && gpu.take_wanted() {
                gpu.update(|f| {
                    f.resize(2, 1);
                    f.pixels[0] = 9;
                });
                // 读回以后紧接着又翻页：等的人醒来时已经又是「旧的」了。
                gpu.mark_stale();
            }
        });
        display.mark_stale();
        let started = Instant::now();
        let frame = display.fresh_frame(Duration::from_secs(2));
        assert_eq!(frame.pixels[0], 9);
        assert!(started.elapsed() < Duration::from_millis(500), "等了 {:?}", started.elapsed());
        drop(frame);
        worker.join().unwrap();
    }

    #[test]
    fn snapshot_does_not_hang_when_nobody_reads_back() {
        let display = Display::new(2, 1, 60);
        display.set_pixels_on_demand(true);
        display.mark_stale();
        let started = Instant::now();
        let frame = display.fresh_frame(Duration::from_millis(50));
        assert!(started.elapsed() >= Duration::from_millis(50) && frame.pixels.is_empty());
    }
}
