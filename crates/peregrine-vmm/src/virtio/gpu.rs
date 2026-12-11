//! virtio-gpu（2D 部分）：客户机自己渲染好画面，交给我们显示。
//!
//! 这是「先让安卓亮起来」的显示路径：安卓用软件渲染出每一帧，通过这里送到主机窗口。
//! 主机 GPU 加速（gfxstream / Venus）以后在同一个设备上扩展。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::queue::{Chain, Queue};
use super::worker::Worker;
use super::{device_type, edid, read_config_bytes, Activation, VirtioDevice, VirtioIrq};
use crate::display::{Display, Rect};
use crate::mem::GuestMemory;
use crate::wake::Wake;

const F_EDID: u64 = 1 << 1;

const CONTROL_QUEUE: u16 = 0;
const CURSOR_QUEUE: u16 = 1;

const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const CMD_RESOURCE_UNREF: u32 = 0x0102;
const CMD_SET_SCANOUT: u32 = 0x0103;
const CMD_RESOURCE_FLUSH: u32 = 0x0104;
const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
const CMD_GET_EDID: u32 = 0x010a;

const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const RESP_OK_EDID: u32 = 0x1104;
const RESP_ERR_UNSPEC: u32 = 0x1200;
const RESP_ERR_OUT_OF_MEMORY: u32 = 0x1201;
const RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
const RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
const RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

const FLAG_FENCE: u32 = 1;
const HDR: usize = 24;

/// 所有 2D 资源加起来最多占这么多主机内存，防止客户机把主机内存吃光。
const MAX_RESOURCE_BYTES: usize = 1 << 30;
const MAX_DIMENSION: u32 = 16384;
/// 单个请求最长这么多字节（挂接后备内存的请求会带很长的页表）。
const MAX_REQUEST: usize = 4 << 20;

/// 像素在客户机内存里的字节顺序。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Format {
    /// B G R A（或 X）：和我们内部的 `0xAARRGGBB` 一致，不用转换。
    Bgra,
    /// R G B A（或 X）：安卓最常用。
    Rgba,
    /// A（或 X）R G B。
    Argb,
    /// A（或 X）B G R。
    Abgr,
}

impl Format {
    fn from_wire(v: u32) -> Option<Format> {
        Some(match v {
            1 | 2 => Format::Bgra,
            3 | 4 => Format::Argb,
            67 | 134 => Format::Rgba,
            68 | 121 => Format::Abgr,
            _ => return None,
        })
    }

    /// 把刚按字节拷进来的像素原地转成 `0xAARRGGBB`。循环很简单，编译器会向量化。
    fn normalize(self, pixels: &mut [u32]) {
        match self {
            Format::Bgra => {}
            Format::Rgba => {
                for p in pixels {
                    let v = *p;
                    *p = (v & 0xff00_ff00) | ((v & 0xff) << 16) | ((v >> 16) & 0xff);
                }
            }
            Format::Argb => {
                for p in pixels {
                    *p = p.swap_bytes();
                }
            }
            Format::Abgr => {
                for p in pixels {
                    *p = p.rotate_right(8);
                }
            }
        }
    }
}

/// 后备内存里的一段：资源内偏移 `start` 起的 `len` 字节在主机地址 `ptr`。
struct Seg {
    start: u64,
    ptr: *mut u8,
    len: usize,
}

struct Resource {
    width: u32,
    height: u32,
    format: Format,
    pixels: Vec<u32>,
    backing: Vec<Seg>,
}

// 指针指向客户机内存，State 持有的 GuestMemory 句柄保证它一直有效。
unsafe impl Send for Resource {}

struct State {
    mem: GuestMemory,
    display: Display,
    resources: HashMap<u32, Resource>,
    resource_bytes: usize,
    /// 当前显示的资源和其中要显示的区域。
    scanout: Option<(u32, Rect)>,
    request: Vec<u8>,
    response: Vec<u8>,
}

pub struct Gpu {
    display: Display,
    config: [u8; 16],
    worker: Option<Worker>,
}

impl Gpu {
    /// 画面会出现在 `display` 上；它的分辨率和刷新率就是客户机看到的屏幕参数。
    pub fn new(display: Display) -> Gpu {
        let mut config = [0u8; 16];
        config[8..12].copy_from_slice(&1u32.to_le_bytes()); // num_scanouts
        Gpu { display, config, worker: None }
    }
}

impl VirtioDevice for Gpu {
    fn device_type(&self) -> u32 {
        device_type::GPU
    }

    fn features(&self) -> u64 {
        F_EDID
    }

    fn queue_sizes(&self) -> &[u16] {
        // 控制队列、光标队列。
        &[256, 16]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        read_config_bytes(&self.config, offset, data);
    }

    fn activate(&mut self, mut a: Activation) {
        self.reset();
        let cursor = a.queues.remove(CURSOR_QUEUE as usize);
        let control = a.queues.remove(CONTROL_QUEUE as usize);
        let state = State {
            mem: a.mem,
            display: self.display.clone(),
            resources: HashMap::new(),
            resource_bytes: 0,
            scanout: None,
            request: Vec::new(),
            response: Vec::new(),
        };
        let irq = a.irq;
        self.worker = Worker::spawn("virtio-gpu", move |stop, wake| run(state, control, cursor, &irq, stop, wake));
    }

    #[inline]
    fn notify(&mut self, _queue: u16) {
        if let Some(w) = &self.worker {
            w.wake();
        }
    }

    fn queue_wake(&self, _queue: u16) -> Option<Arc<Wake>> {
        self.worker.as_ref().map(|w| w.signal().clone())
    }

    fn reset(&mut self) {
        if let Some(w) = self.worker.take() {
            w.stop();
        }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        self.reset();
    }
}

fn run(mut state: State, mut control: Queue, mut cursor: Queue, irq: &VirtioIrq, stop: &AtomicBool, wake: &Wake) {
    let mem = state.mem.clone();
    let mut chain = Chain::default();
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let _ = control.disable_notify(&mem);
        loop {
            match control.pop(&mem, &mut chain) {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    log::error!("virtio-gpu: {e}，设备停止服务");
                    return;
                }
            }
            let written = state.handle(&chain);
            if control.push_used(&mem, chain.head, written).is_err() {
                return;
            }
            if control.needs_interrupt(&mem).unwrap_or(true) {
                irq.signal_used(CONTROL_QUEUE);
            }
        }
        // 光标命令不需要回应内容。安卓不用硬件光标，这里只把缓冲区还回去。
        while let Ok(true) = cursor.pop(&mem, &mut chain) {
            if cursor.push_used(&mem, chain.head, 0).is_err() {
                return;
            }
        }
        if cursor.needs_interrupt(&mem).unwrap_or(true) {
            irq.signal_used(CURSOR_QUEUE);
        }
        let more_control = control.enable_notify(&mem).unwrap_or(false);
        let more_cursor = cursor.enable_notify(&mem).unwrap_or(false);
        if more_control || more_cursor {
            continue;
        }
        wake.wait();
    }
}

fn u32_at(buf: &[u8], offset: usize) -> u32 {
    buf.get(offset..offset + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
}

fn u64_at(buf: &[u8], offset: usize) -> u64 {
    buf.get(offset..offset + 8).map_or(0, |b| u64::from_le_bytes(b.try_into().unwrap()))
}

fn rect_at(buf: &[u8], offset: usize) -> Rect {
    Rect {
        x: u32_at(buf, offset),
        y: u32_at(buf, offset + 4),
        width: u32_at(buf, offset + 8),
        height: u32_at(buf, offset + 12),
    }
}

/// 矩形是否完整落在 `width` × `height` 之内。
fn fits(r: &Rect, width: u32, height: u32) -> bool {
    r.x as u64 + r.width as u64 <= width as u64 && r.y as u64 + r.height as u64 <= height as u64
}

impl State {
    /// 处理一条控制命令，返回写进回应缓冲区的字节数。
    fn handle(&mut self, chain: &Chain) -> u32 {
        let mut request = std::mem::take(&mut self.request);
        request.clear();
        let mut complete = true;
        for b in chain.readable() {
            let at = request.len();
            if at + b.len as usize > MAX_REQUEST {
                complete = false;
                break;
            }
            request.resize(at + b.len as usize, 0);
            if self.mem.read(b.addr, &mut request[at..]).is_err() {
                complete = false;
                break;
            }
        }

        let mut response = std::mem::take(&mut self.response);
        response.clear();
        response.resize(HDR, 0);
        let kind = if complete && request.len() >= HDR {
            self.execute(&request, &mut response)
        } else {
            RESP_ERR_UNSPEC
        };
        response[0..4].copy_from_slice(&kind.to_le_bytes());
        // 带栅栏的命令：回应里要原样带回栅栏号，驱动靠它知道这条命令做完了。
        if u32_at(&request, 4) & FLAG_FENCE != 0 && request.len() >= HDR {
            response[4..8].copy_from_slice(&FLAG_FENCE.to_le_bytes());
            response[8..20].copy_from_slice(&request[8..20]);
        }

        let mut written = 0usize;
        for b in chain.writable() {
            if written == response.len() {
                break;
            }
            let n = (b.len as usize).min(response.len() - written);
            if self.mem.write(b.addr, &response[written..written + n]).is_err() {
                break;
            }
            written += n;
        }
        self.request = request;
        self.response = response;
        written as u32
    }

    fn execute(&mut self, req: &[u8], resp: &mut Vec<u8>) -> u32 {
        match u32_at(req, 0) {
            CMD_GET_DISPLAY_INFO => {
                // 16 个显示模式槽位，只有第 0 个启用。
                resp.resize(HDR + 16 * 24, 0);
                resp[HDR + 8..HDR + 12].copy_from_slice(&self.display.width().to_le_bytes());
                resp[HDR + 12..HDR + 16].copy_from_slice(&self.display.height().to_le_bytes());
                resp[HDR + 16..HDR + 20].copy_from_slice(&1u32.to_le_bytes());
                RESP_OK_DISPLAY_INFO
            }
            CMD_GET_EDID => {
                if u32_at(req, HDR) != 0 {
                    return RESP_ERR_INVALID_SCANOUT_ID;
                }
                let block = edid::build(self.display.width(), self.display.height(), self.display.refresh_hz());
                resp.resize(HDR + 8 + 1024, 0);
                resp[HDR..HDR + 4].copy_from_slice(&(block.len() as u32).to_le_bytes());
                resp[HDR + 8..HDR + 8 + block.len()].copy_from_slice(&block);
                RESP_OK_EDID
            }
            CMD_RESOURCE_CREATE_2D => {
                let (id, width, height) = (u32_at(req, HDR), u32_at(req, HDR + 8), u32_at(req, HDR + 12));
                let Some(format) = Format::from_wire(u32_at(req, HDR + 4)) else {
                    return RESP_ERR_INVALID_PARAMETER;
                };
                if id == 0 || self.resources.contains_key(&id) {
                    return RESP_ERR_INVALID_RESOURCE_ID;
                }
                if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                let bytes = width as usize * height as usize * 4;
                if self.resource_bytes + bytes > MAX_RESOURCE_BYTES {
                    return RESP_ERR_OUT_OF_MEMORY;
                }
                self.resource_bytes += bytes;
                let pixels = vec![0u32; width as usize * height as usize];
                self.resources.insert(id, Resource { width, height, format, pixels, backing: Vec::new() });
                RESP_OK_NODATA
            }
            CMD_RESOURCE_UNREF => {
                let id = u32_at(req, HDR);
                let Some(res) = self.resources.remove(&id) else {
                    return RESP_ERR_INVALID_RESOURCE_ID;
                };
                self.resource_bytes -= res.pixels.len() * 4;
                if self.scanout.is_some_and(|(shown, _)| shown == id) {
                    self.scanout = None;
                }
                RESP_OK_NODATA
            }
            CMD_RESOURCE_ATTACH_BACKING => {
                let (id, count) = (u32_at(req, HDR), u32_at(req, HDR + 4) as usize);
                let Some(res) = self.resources.get_mut(&id) else {
                    return RESP_ERR_INVALID_RESOURCE_ID;
                };
                if req.len() < HDR + 8 + count * 16 {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                res.backing.clear();
                let mut start = 0u64;
                for i in 0..count {
                    let entry = HDR + 8 + i * 16;
                    let (addr, len) = (u64_at(req, entry), u32_at(req, entry + 8) as usize);
                    let Ok(ptr) = self.mem.ptr(addr, len) else {
                        res.backing.clear();
                        return RESP_ERR_INVALID_PARAMETER;
                    };
                    // 客户机物理上连续的页在主机上也连续，合并成一段，之后整帧就能一次拷完。
                    match res.backing.last_mut() {
                        Some(prev) if unsafe { prev.ptr.add(prev.len) } == ptr => prev.len += len,
                        _ => res.backing.push(Seg { start, ptr, len }),
                    }
                    start += len as u64;
                }
                RESP_OK_NODATA
            }
            CMD_RESOURCE_DETACH_BACKING => match self.resources.get_mut(&u32_at(req, HDR)) {
                Some(res) => {
                    res.backing.clear();
                    RESP_OK_NODATA
                }
                None => RESP_ERR_INVALID_RESOURCE_ID,
            },
            CMD_TRANSFER_TO_HOST_2D => {
                let (rect, offset, id) = (rect_at(req, HDR), u64_at(req, HDR + 16), u32_at(req, HDR + 24));
                let Some(res) = self.resources.get_mut(&id) else {
                    return RESP_ERR_INVALID_RESOURCE_ID;
                };
                if res.transfer(rect, offset) {
                    RESP_OK_NODATA
                } else {
                    RESP_ERR_INVALID_PARAMETER
                }
            }
            CMD_SET_SCANOUT => {
                let (rect, scanout, id) = (rect_at(req, HDR), u32_at(req, HDR + 16), u32_at(req, HDR + 20));
                if scanout != 0 {
                    return RESP_ERR_INVALID_SCANOUT_ID;
                }
                if id == 0 {
                    // 关屏：画面清成黑色。
                    self.scanout = None;
                    self.display.update(|frame| {
                        frame.pixels.fill(0xff00_0000);
                        let full = Rect { x: 0, y: 0, width: frame.width, height: frame.height };
                        frame.mark_dirty(full);
                    });
                    return RESP_OK_NODATA;
                }
                let Some(res) = self.resources.get(&id) else {
                    return RESP_ERR_INVALID_RESOURCE_ID;
                };
                if rect.is_empty() || !fits(&rect, res.width, res.height) {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                // 这里只记下「显示哪个资源」，真正出画面等随后的 FLUSH：
                // 驱动每次翻页都是 传输 → 设置显示 → 刷新，在这里再拷一遍只会白白多一次整帧拷贝。
                self.scanout = Some((id, rect));
                RESP_OK_NODATA
            }
            CMD_RESOURCE_FLUSH => {
                let (rect, id) = (rect_at(req, HDR), u32_at(req, HDR + 16));
                let Some(res) = self.resources.get(&id) else {
                    return RESP_ERR_INVALID_RESOURCE_ID;
                };
                if !fits(&rect, res.width, res.height) {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                if let Some((shown, view)) = self.scanout {
                    let visible = rect.intersect(&view);
                    if shown == id && !visible.is_empty() {
                        self.display.update(|frame| {
                            frame.resize(view.width, view.height);
                            for row in 0..visible.height {
                                let src = (visible.y + row) as usize * res.width as usize + visible.x as usize;
                                let dst = (visible.y - view.y + row) as usize * view.width as usize
                                    + (visible.x - view.x) as usize;
                                let n = visible.width as usize;
                                frame.pixels[dst..dst + n].copy_from_slice(&res.pixels[src..src + n]);
                            }
                            frame.mark_dirty(Rect {
                                x: visible.x - view.x,
                                y: visible.y - view.y,
                                width: visible.width,
                                height: visible.height,
                            });
                        });
                    }
                }
                RESP_OK_NODATA
            }
            other => {
                log::debug!("virtio-gpu: 不支持的命令 {other:#x}");
                RESP_ERR_UNSPEC
            }
        }
    }
}

impl Resource {
    /// 把客户机后备内存里的一块矩形拷进资源。`offset` 是矩形左上角在后备内存里的字节偏移。
    fn transfer(&mut self, rect: Rect, offset: u64) -> bool {
        if rect.is_empty() {
            return true;
        }
        if !fits(&rect, self.width, self.height) {
            return false;
        }
        let stride = self.width as u64 * 4;
        let full_width = rect.x == 0 && rect.width == self.width;
        // 整行宽的矩形在源和目标里都是连续的，可以当成「一行」一次拷完。
        let (rows, row_pixels) = if full_width {
            (1, rect.width as usize * rect.height as usize)
        } else {
            (rect.height, rect.width as usize)
        };
        for row in 0..rows {
            let first = (rect.y + row) as usize * self.width as usize + rect.x as usize;
            let dst = &mut self.pixels[first..first + row_pixels];
            let src = offset + stride * row as u64;
            if !unsafe { read_backing(&self.backing, src, dst.as_mut_ptr().cast(), row_pixels * 4) } {
                return false;
            }
            self.format.normalize(dst);
        }
        true
    }
}

/// 从后备内存的 `offset` 起拷 `len` 字节到 `dst`；范围超出后备内存返回假。
unsafe fn read_backing(segs: &[Seg], mut offset: u64, mut dst: *mut u8, mut len: usize) -> bool {
    let mut i = segs.partition_point(|s| s.start + s.len as u64 <= offset);
    while len > 0 {
        let Some(seg) = segs.get(i) else { return false };
        let skip = (offset - seg.start) as usize;
        let n = (seg.len - skip).min(len);
        std::ptr::copy_nonoverlapping(seg.ptr.add(skip), dst, n);
        dst = dst.add(n);
        offset += n as u64;
        len -= n;
        i += 1;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::irq::testing::RecordingSink;
    use crate::virtio::mmio::{testing as t, VirtioMmio};
    use crate::virtio::queue::testing::Driver;
    use crate::virtio::queue::Buf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    const REQ: u64 = 0x4001_0000;
    const RESP: u64 = 0x4002_0000;

    struct Rig {
        mem: GuestMemory,
        dev: VirtioMmio,
        control: Driver,
        display: Display,
    }

    impl Rig {
        fn new(width: u32, height: u32) -> Rig {
            let mem = GuestMemory::new(0x4000_0000, 4 << 20).unwrap();
            let sink = Arc::new(RecordingSink::default());
            let display = Display::new(width, height, 60);
            let dev = VirtioMmio::new(Box::new(Gpu::new(display.clone())), mem.clone(), sink.line(52));
            let control = Driver::new(&mem, 0x4000_0000, 16);
            let cursor = Driver::new(&mem, 0x4000_8000, 16);
            t::init(&dev, &[&control, &cursor], F_EDID);
            Rig { mem, dev, control, display }
        }

        /// 发一条命令并等回应，返回（回应类型，回应长度）。
        fn command(&mut self, kind: u32, body: &[u32], resp_len: u32) -> (u32, u32) {
            let mut words = vec![kind, 0, 0, 0, 0, 0];
            words.extend_from_slice(body);
            for (i, w) in words.iter().enumerate() {
                self.mem.write_obj(REQ + i as u64 * 4, *w).unwrap();
            }
            self.control.submit(&[
                Buf { addr: REQ, len: words.len() as u32 * 4, writable: false },
                Buf { addr: RESP, len: resp_len, writable: true },
            ]);
            t::notify(&self.dev, 0);
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some((_, written)) = self.control.take_used() {
                    return (self.mem.read_obj::<u32>(RESP).unwrap(), written);
                }
                assert!(Instant::now() < deadline, "命令超时");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    #[test]
    fn reports_display_mode_and_edid() {
        let mut rig = Rig::new(1080, 2400);
        assert_eq!(t::config(&rig.dev, 8, 4), 1, "一个显示输出");
        let (kind, len) = rig.command(CMD_GET_DISPLAY_INFO, &[], 512);
        assert_eq!((kind, len), (RESP_OK_DISPLAY_INFO, 24 + 16 * 24));
        assert_eq!(rig.mem.read_obj::<u32>(RESP + 24 + 8).unwrap(), 1080);
        assert_eq!(rig.mem.read_obj::<u32>(RESP + 24 + 12).unwrap(), 2400);
        assert_eq!(rig.mem.read_obj::<u32>(RESP + 24 + 16).unwrap(), 1, "已启用");

        let (kind, len) = rig.command(CMD_GET_EDID, &[0, 0], 2048);
        assert_eq!((kind, len), (RESP_OK_EDID, 24 + 8 + 1024));
        assert_eq!(rig.mem.read_obj::<u32>(RESP + 24).unwrap(), 128);
        assert_eq!(rig.mem.read_obj::<u64>(RESP + 32).unwrap(), 0x00ff_ffff_ffff_ff00, "EDID 头");
    }

    #[test]
    fn frames_reach_the_display_with_colors_converted() {
        let mut rig = Rig::new(4, 2);
        // 资源 1：4×2，R8G8B8A8（安卓的默认格式）。
        assert_eq!(rig.command(CMD_RESOURCE_CREATE_2D, &[1, 67, 4, 2], 64).0, RESP_OK_NODATA);
        // 后备内存故意分成不连续的两段，各 16 字节（一行一段）。
        let (page_a, page_b) = (0x4010_0000u64, 0x4020_0000u64);
        let attach = [1, 2, page_a as u32, 0, 16, 0, page_b as u32, 0, 16, 0];
        assert_eq!(rig.command(CMD_RESOURCE_ATTACH_BACKING, &attach, 64).0, RESP_OK_NODATA);
        // 第一行全红，第二行全蓝（字节序 R G B A）。
        for i in 0..4 {
            rig.mem.write(page_a + i * 4, &[0xff, 0x00, 0x00, 0xff]).unwrap();
            rig.mem.write(page_b + i * 4, &[0x00, 0x00, 0xff, 0xff]).unwrap();
        }
        assert_eq!(rig.command(CMD_TRANSFER_TO_HOST_2D, &[0, 0, 4, 2, 0, 0, 1, 0], 64).0, RESP_OK_NODATA);
        assert_eq!(rig.command(CMD_SET_SCANOUT, &[0, 0, 4, 2, 0, 1], 64).0, RESP_OK_NODATA);
        assert_eq!(rig.display.generation(), 0, "还没刷新，画面不应变化");
        assert_eq!(rig.command(CMD_RESOURCE_FLUSH, &[0, 0, 4, 2, 1, 0], 64).0, RESP_OK_NODATA);

        let mut frame = rig.display.frame();
        assert_eq!((frame.width, frame.height), (4, 2));
        assert_eq!(frame.pixels[..4], [0xffff_0000; 4], "第一行应为红色");
        assert_eq!(frame.pixels[4..], [0xff00_00ff; 4], "第二行应为蓝色");
        assert_eq!(Display::take_dirty(&mut frame), Some(Rect { x: 0, y: 0, width: 4, height: 2 }));
        drop(frame);

        // 局部更新：只把第二行中间两个像素改成绿色。偏移 = 1 行 × 16 字节 + 1 像素 × 4 字节。
        for i in 1..3 {
            rig.mem.write(page_b + i * 4, &[0x00, 0xff, 0x00, 0xff]).unwrap();
        }
        assert_eq!(rig.command(CMD_TRANSFER_TO_HOST_2D, &[1, 1, 2, 1, 20, 0, 1, 0], 64).0, RESP_OK_NODATA);
        assert_eq!(rig.command(CMD_RESOURCE_FLUSH, &[1, 1, 2, 1, 1, 0], 64).0, RESP_OK_NODATA);
        let mut frame = rig.display.frame();
        assert_eq!(frame.pixels[4..], [0xff00_00ff, 0xff00_ff00, 0xff00_ff00, 0xff00_00ff]);
        assert_eq!(Display::take_dirty(&mut frame), Some(Rect { x: 1, y: 1, width: 2, height: 1 }));
    }

    #[test]
    fn rejects_bad_requests() {
        let mut rig = Rig::new(64, 64);
        assert_eq!(rig.command(CMD_RESOURCE_FLUSH, &[0, 0, 1, 1, 9, 0], 64).0, RESP_ERR_INVALID_RESOURCE_ID);
        assert_eq!(rig.command(CMD_RESOURCE_CREATE_2D, &[1, 9999, 4, 4], 64).0, RESP_ERR_INVALID_PARAMETER);
        assert_eq!(rig.command(CMD_RESOURCE_CREATE_2D, &[1, 1, 4, 4], 64).0, RESP_OK_NODATA);
        // 没挂后备内存就传输、矩形越界、后备内存地址不在客户机内存里。
        assert_eq!(rig.command(CMD_TRANSFER_TO_HOST_2D, &[0, 0, 4, 4, 0, 0, 1, 0], 64).0, RESP_ERR_INVALID_PARAMETER);
        assert_eq!(rig.command(CMD_TRANSFER_TO_HOST_2D, &[2, 2, 4, 4, 0, 0, 1, 0], 64).0, RESP_ERR_INVALID_PARAMETER);
        assert_eq!(
            rig.command(CMD_RESOURCE_ATTACH_BACKING, &[1, 1, 0x1000, 0, 64, 0], 64).0,
            RESP_ERR_INVALID_PARAMETER
        );
        assert_eq!(rig.command(CMD_SET_SCANOUT, &[0, 0, 4, 4, 3, 1], 64).0, RESP_ERR_INVALID_SCANOUT_ID);
        assert_eq!(rig.command(0x0999, &[], 64).0, RESP_ERR_UNSPEC);
    }
}
