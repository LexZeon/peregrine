//! virtio-gpu。
//!
//! 2D 部分：客户机自己渲染好画面（软件渲染），交给我们显示。
//!
//! 3D 部分（创建时给了 [`Accel`] 才有）：客户机的 GLES / Vulkan 驱动把命令流经上下文提交过来，
//! 交给 gfxstream 用主机 GPU 执行。大块数据（命令环、顶点、纹理）走「主机可见内存」：渲染器分配的
//! 主机内存直接映射进共享内存区（PCI BAR2），客户机读写它不陷出、不拷贝。带栅栏的命令要等渲染器
//! 真正做完才还给驱动。客户机的 KMS 显示（开机控制台的 dumb buffer）仍然走 2D 资源。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::queue::{Chain, Queue};
use super::worker::Worker;
use super::{device_type, edid, read_config_bytes, Activation, SharedMemory, VirtioDevice, VirtioIrq};
use crate::display::{Display, Rect};
use crate::gfxstream::{self, Box3d, Iovec, Renderer};
use crate::mem::GuestMemory;
use crate::wake::Wake;

const F_VIRGL: u64 = 1 << 0;
const F_EDID: u64 = 1 << 1;
const F_RESOURCE_UUID: u64 = 1 << 2;
const F_RESOURCE_BLOB: u64 = 1 << 3;
const F_CONTEXT_INIT: u64 = 1 << 4;

/// 主机可见内存区的 shmid（`VIRTIO_GPU_SHM_ID_HOST_VISIBLE`）。
const SHM_HOST_VISIBLE: u8 = 1;
/// 主机可见内存区的大小。只占客户机物理地址，真正映射进去的只有客户机用到的 blob。
const HOST_VISIBLE_SIZE: u64 = 8 << 30;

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
const CMD_GET_CAPSET_INFO: u32 = 0x0108;
const CMD_GET_CAPSET: u32 = 0x0109;
const CMD_GET_EDID: u32 = 0x010a;
const CMD_RESOURCE_ASSIGN_UUID: u32 = 0x010b;
const CMD_RESOURCE_CREATE_BLOB: u32 = 0x010c;
const CMD_SET_SCANOUT_BLOB: u32 = 0x010d;
const CMD_CTX_CREATE: u32 = 0x0200;
const CMD_CTX_DESTROY: u32 = 0x0201;
const CMD_CTX_ATTACH_RESOURCE: u32 = 0x0202;
const CMD_CTX_DETACH_RESOURCE: u32 = 0x0203;
const CMD_RESOURCE_CREATE_3D: u32 = 0x0204;
const CMD_TRANSFER_TO_HOST_3D: u32 = 0x0205;
const CMD_TRANSFER_FROM_HOST_3D: u32 = 0x0206;
const CMD_SUBMIT_3D: u32 = 0x0207;
const CMD_RESOURCE_MAP_BLOB: u32 = 0x0208;
const CMD_RESOURCE_UNMAP_BLOB: u32 = 0x0209;

const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const RESP_OK_CAPSET_INFO: u32 = 0x1102;
const RESP_OK_CAPSET: u32 = 0x1103;
const RESP_OK_EDID: u32 = 0x1104;
const RESP_OK_RESOURCE_UUID: u32 = 0x1105;
const RESP_OK_MAP_INFO: u32 = 0x1106;
const RESP_ERR_UNSPEC: u32 = 0x1200;
const RESP_ERR_OUT_OF_MEMORY: u32 = 0x1201;
const RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
const RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
const RESP_ERR_INVALID_CONTEXT_ID: u32 = 0x1204;
const RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

const FLAG_FENCE: u32 = 1;
/// 栅栏属于上下文里的某条时间线（`ring_idx`），不是全局那条。
const FLAG_INFO_RING_IDX: u32 = 2;
const HDR: usize = 24;

/// blob 的内存类型。
const BLOB_MEM_GUEST: u32 = 1;
const BLOB_MEM_HOST3D_GUEST: u32 = 3;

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
    /// 当前显示的是 3D 资源时用这个（和 `scanout` 只有一个是 `Some`）。
    scanout3d: Option<Scanout3d>,
    accel: Option<Accel3d>,
    request: Vec<u8>,
    response: Vec<u8>,
}

/// 主机 GPU 加速：客户机的 GLES / Vulkan 命令交给 gfxstream 执行。
#[derive(Clone)]
pub struct Accel {
    pub renderer: &'static Renderer,
    /// 提供给客户机的 capset（也就是能建的上下文类型），按顺序编号。
    pub capsets: Vec<u32>,
}

/// 栅栏的时间线：`None` 是全局那条，否则是 (上下文, ring_idx)。
type Timeline = Option<(u32, u8)>;

fn timeline(fence: &gfxstream::Fence) -> Timeline {
    (fence.flags & gfxstream::FLAG_FENCE_RING_IDX != 0).then_some((fence.ctx_id, fence.ring_idx))
}

/// 渲染器线程报告「栅栏做完了」，设备线程来取。
#[derive(Default)]
struct FenceBoard {
    signaled: Mutex<HashMap<Timeline, u64>>,
    wake: OnceLock<Arc<Wake>>,
}

impl FenceBoard {
    fn signal(&self, fence: gfxstream::Fence) {
        {
            let mut signaled = self.signaled.lock().unwrap();
            let last = signaled.entry(timeline(&fence)).or_insert(0);
            *last = (*last).max(fence.fence_id);
        }
        if let Some(wake) = self.wake.get() {
            wake.signal();
        }
    }

    /// 设备线程起来之后调用。之前到的栅栏已经记在表里，拍一下让它马上来取。
    fn attach(&self, wake: Arc<Wake>) {
        let _ = self.wake.set(wake.clone());
        wake.signal();
    }

    fn take(&self) -> HashMap<Timeline, u64> {
        std::mem::take(&mut *self.signaled.lock().unwrap())
    }

    fn pending(&self) -> bool {
        !self.signaled.lock().unwrap().is_empty()
    }
}

/// 等栅栏的命令：回应已经写好，等渲染器做完再还给驱动。
struct Parked {
    head: u16,
    written: u32,
    timeline: Timeline,
    fence_id: u64,
}

/// 交给渲染器的资源（3D 资源和 blob）。
struct Res3d {
    width: u32,
    height: u32,
    /// virgl 格式号（和 2D 资源的格式号是同一套）。
    format: u32,
    /// 挂给渲染器的客户机内存。渲染器只记指针，这里留一份以便查看。
    iovs: Vec<Iovec>,
    /// 映射进共享内存区的范围：(客户机物理地址, 字节数)。
    mapped: Option<(u64, u64)>,
}

/// 显示中的 3D 资源。
struct Scanout3d {
    id: u32,
    view: Rect,
    /// blob 资源的显示参数（SET_SCANOUT_BLOB 给的），3D 资源为 `None`。
    blob: Option<BlobScanout>,
}

#[derive(Clone, Copy)]
struct BlobScanout {
    format: Format,
    stride: u32,
    offset: u32,
}

/// 设备线程里的 3D 状态。
struct Accel3d {
    accel: Accel,
    shm: Option<SharedMemory>,
    contexts: HashSet<u32>,
    resources: HashMap<u32, Res3d>,
    fences: Arc<FenceBoard>,
    /// 每条时间线上渲染器报告做完的最大栅栏号。
    signaled: HashMap<Timeline, u64>,
    parked: Vec<Parked>,
    /// 显示 3D 资源时的中转缓冲（资源和屏幕一样大时直接读进显示帧，用不着它）。
    staging: Vec<u32>,
    /// 显示花的时间：(次数, 总纳秒, 其中 blob 的次数)，攒够一批打一条 debug 日志。
    present_stats: (u32, u64, u32),
}

// Iovec 里是客户机内存的指针，State 持有的 GuestMemory 句柄保证它们一直有效。
unsafe impl Send for Accel3d {}

impl Drop for Accel3d {
    /// 设备复位（客户机重启、关机）时把渲染器里属于这台虚拟机的东西都清掉。渲染器本身留着。
    fn drop(&mut self) {
        let r = self.accel.renderer;
        r.set_fence_handler(None);
        for (&id, res) in &self.resources {
            if let (Some((gpa, len)), Some(shm)) = (res.mapped, &self.shm) {
                let _ = shm.mapper.unmap(gpa, len as usize);
                let _ = r.resource_unmap(id);
            }
            r.resource_unref(id);
        }
        for &ctx in &self.contexts {
            r.context_destroy(ctx);
        }
    }
}

pub struct Gpu {
    display: Display,
    config: [u8; 16],
    accel: Option<Accel>,
    worker: Option<Worker>,
}

impl Gpu {
    /// 画面会出现在 `display` 上；它的分辨率和刷新率就是客户机看到的屏幕参数。
    pub fn new(display: Display) -> Gpu {
        let mut config = [0u8; 16];
        config[8..12].copy_from_slice(&1u32.to_le_bytes()); // num_scanouts
        Gpu { display, config, accel: None, worker: None }
    }

    /// 带主机 GPU 加速的 virtio-gpu。
    pub fn accelerated(display: Display, accel: Accel) -> Gpu {
        let mut gpu = Gpu::new(display);
        gpu.config[12..16].copy_from_slice(&(accel.capsets.len() as u32).to_le_bytes()); // num_capsets
        gpu.accel = Some(accel);
        gpu
    }
}

impl VirtioDevice for Gpu {
    fn device_type(&self) -> u32 {
        device_type::GPU
    }

    fn features(&self) -> u64 {
        match self.accel {
            Some(_) => F_EDID | F_VIRGL | F_RESOURCE_UUID | F_RESOURCE_BLOB | F_CONTEXT_INIT,
            None => F_EDID,
        }
    }

    fn shared_memory(&self) -> Option<(u8, u64)> {
        self.accel.as_ref().map(|_| (SHM_HOST_VISIBLE, HOST_VISIBLE_SIZE))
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
        let fences = Arc::new(FenceBoard::default());
        let accel = self.accel.clone().map(|accel| {
            if a.shm.is_none() {
                log::warn!("virtio-gpu: 没有共享内存区，客户机映射不了主机显存，3D 驱动多半起不来");
            }
            let board = fences.clone();
            accel.renderer.set_fence_handler(Some(Arc::new(move |fence| board.signal(fence))));
            Accel3d {
                accel,
                shm: a.shm.take(),
                contexts: HashSet::new(),
                resources: HashMap::new(),
                fences: fences.clone(),
                signaled: HashMap::new(),
                parked: Vec::new(),
                staging: Vec::new(),
                present_stats: (0, 0, 0),
            }
        });
        let state = State {
            mem: a.mem,
            display: self.display.clone(),
            resources: HashMap::new(),
            resource_bytes: 0,
            scanout: None,
            scanout3d: None,
            accel,
            request: Vec::new(),
            response: Vec::new(),
        };
        let irq = a.irq;
        self.worker = Worker::spawn("virtio-gpu", move |stop, wake| run(state, control, cursor, &irq, stop, wake));
        if let Some(w) = &self.worker {
            fences.attach(w.signal().clone());
            // 有人要最新像素（截图）时叫醒工作线程去读。
            let wake = w.signal().clone();
            self.display.set_refresher(move || wake.signal());
        }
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
            let (written, fence) = state.handle(&chain);
            if let (Some((timeline, fence_id)), Some(accel)) = (fence, &mut state.accel) {
                accel.parked.push(Parked { head: chain.head, written, timeline, fence_id });
                continue;
            }
            if control.push_used(&mem, chain.head, written).is_err() {
                return;
            }
            if control.needs_interrupt(&mem).unwrap_or(true) {
                irq.signal_used(CONTROL_QUEUE);
            }
        }
        // 渲染器做完了的栅栏：把等着它们的命令还给驱动。
        if let Some(accel) = &mut state.accel {
            match accel.retire(&mem, &mut control) {
                Err(()) => return,
                Ok(0) => {}
                Ok(_) => {
                    if control.needs_interrupt(&mem).unwrap_or(true) {
                        irq.signal_used(CONTROL_QUEUE);
                    }
                }
            }
        }
        if state.display.take_wanted() {
            state.refresh_display();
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
        let more_fences = state.accel.as_ref().is_some_and(|a| a.fences.pending());
        if more_control || more_cursor || more_fences {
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
    /// 有人要最新像素：把当前 3D 扫描输出整屏读回来。没有 3D 扫描输出时手上的就是最新的。
    fn refresh_display(&mut self) {
        if let (Some(sc), Some(accel)) = (&self.scanout3d, &mut self.accel) {
            present_3d(&self.display, accel, sc, sc.view);
        }
        // 读成功时已经是最新的了；读不了（资源没了、格式不认）也别让截图干等。
        self.display.mark_fresh();
    }
    /// 处理一条控制命令，返回写进回应缓冲区的字节数，以及（带栅栏、交给了渲染器时）要等的栅栏。
    fn handle(&mut self, chain: &Chain) -> (u32, Option<(Timeline, u64)>) {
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
            self.execute(&mut request, &mut response)
        } else {
            RESP_ERR_UNSPEC
        };
        response[0..4].copy_from_slice(&kind.to_le_bytes());
        // 带栅栏的命令：回应里要原样带回栅栏号（和时间线），驱动靠它知道这条命令做完了。
        let mut fence = None;
        let flags = u32_at(&request, 4);
        if flags & FLAG_FENCE != 0 && request.len() >= HDR {
            let echo = flags & (FLAG_FENCE | FLAG_INFO_RING_IDX);
            response[4..8].copy_from_slice(&echo.to_le_bytes());
            response[8..24].copy_from_slice(&request[8..24]);
            // 有渲染器时所有带栅栏的命令都经过它：同一条时间线上栅栏要按顺序完成，
            // 一条 2D 命令先完成会让驱动以为排在它前面的 3D 工作也做完了。
            if let Some(accel) = &self.accel {
                let f = gfxstream::Fence {
                    flags: if echo & FLAG_INFO_RING_IDX != 0 {
                        gfxstream::FLAG_FENCE | gfxstream::FLAG_FENCE_RING_IDX
                    } else {
                        gfxstream::FLAG_FENCE
                    },
                    fence_id: u64_at(&request, 8),
                    ctx_id: u32_at(&request, 16),
                    ring_idx: request[20],
                };
                match accel.accel.renderer.create_fence(&f) {
                    Ok(()) => fence = Some((timeline(&f), f.fence_id)),
                    Err(e) => log::warn!("virtio-gpu: 建栅栏 {} 失败（{e}），命令直接完成", f.fence_id),
                }
            }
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
        (written as u32, fence)
    }

    fn execute(&mut self, req: &mut [u8], resp: &mut Vec<u8>) -> u32 {
        if self.accel.is_some() {
            if let Some(kind) = self.execute_3d(req, resp) {
                return kind;
            }
        }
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
                if id == 0 || self.resources.contains_key(&id) || self.is_3d(id) {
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
                    self.scanout3d = None;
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
                self.scanout3d = None;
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

impl State {
    fn is_3d(&self, id: u32) -> bool {
        self.accel.as_ref().is_some_and(|a| a.resources.contains_key(&id))
    }

    /// 3D 命令，以及落在 3D 资源上的那几条通用命令。返回 `None` 表示交给 2D 部分处理。
    fn execute_3d(&mut self, req: &mut [u8], resp: &mut Vec<u8>) -> Option<u32> {
        let kind = u32_at(req, 0);
        let ctx = u32_at(req, 16);
        let id = u32_at(req, HDR);
        let accel = self.accel.as_mut()?;
        let r = accel.accel.renderer;
        let known = accel.resources.contains_key(&id);
        Some(match kind {
            CMD_GET_CAPSET_INFO => {
                let Some(&capset) = accel.accel.capsets.get(id as usize) else {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                };
                let (version, size) = r.capset_info(capset);
                resp.resize(HDR + 16, 0);
                put_u32(resp, HDR, capset);
                put_u32(resp, HDR + 4, version);
                put_u32(resp, HDR + 8, size);
                RESP_OK_CAPSET_INFO
            }
            CMD_GET_CAPSET => {
                if !accel.accel.capsets.contains(&id) {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                let (_, size) = r.capset_info(id);
                resp.resize(HDR + size as usize, 0);
                r.fill_caps(id, u32_at(req, HDR + 4), &mut resp[HDR..]);
                RESP_OK_CAPSET
            }
            CMD_CTX_CREATE => {
                let nlen = (u32_at(req, HDR) as usize).min(64);
                let context_init = u32_at(req, HDR + 4);
                if ctx == 0 || accel.contexts.contains(&ctx) {
                    return Some(RESP_ERR_INVALID_CONTEXT_ID);
                }
                let name = req.get(HDR + 8..HDR + 8 + nlen).unwrap_or(&[]);
                match r.context_create(ctx, name, context_init) {
                    Ok(()) => {
                        accel.contexts.insert(ctx);
                        RESP_OK_NODATA
                    }
                    Err(e) => {
                        log::warn!("virtio-gpu: 建上下文 {ctx}（类型 {}）失败：{e}", context_init & 0xff);
                        RESP_ERR_UNSPEC
                    }
                }
            }
            CMD_CTX_DESTROY => {
                if accel.contexts.remove(&ctx) {
                    r.context_destroy(ctx);
                }
                RESP_OK_NODATA
            }
            CMD_CTX_ATTACH_RESOURCE | CMD_CTX_DETACH_RESOURCE => {
                // 2D 资源渲染器不认识，客户机把它挂到上下文上也没有意义，照样回成功。
                if known && accel.contexts.contains(&ctx) {
                    if kind == CMD_CTX_ATTACH_RESOURCE {
                        r.ctx_attach_resource(ctx, id);
                    } else {
                        r.ctx_detach_resource(ctx, id);
                    }
                }
                RESP_OK_NODATA
            }
            CMD_RESOURCE_CREATE_3D => {
                if id == 0 || known || self.resources.contains_key(&id) {
                    return Some(RESP_ERR_INVALID_RESOURCE_ID);
                }
                let at = |i: usize| u32_at(req, HDR + 4 * i);
                let mut args = gfxstream::ResourceCreateArgs {
                    handle: id,
                    target: at(1),
                    format: at(2),
                    bind: at(3),
                    width: at(4),
                    height: at(5),
                    depth: at(6),
                    array_size: at(7),
                    last_level: at(8),
                    nr_samples: at(9),
                    flags: at(10),
                };
                match r.resource_create(&mut args) {
                    Ok(()) => {
                        let res = Res3d {
                            width: args.width,
                            height: args.height,
                            format: args.format,
                            iovs: Vec::new(),
                            mapped: None,
                        };
                        accel.resources.insert(id, res);
                        RESP_OK_NODATA
                    }
                    Err(e) => {
                        log::warn!("virtio-gpu: 建 3D 资源 {id} 失败：{e}（{args:?}）");
                        RESP_ERR_UNSPEC
                    }
                }
            }
            CMD_RESOURCE_CREATE_BLOB => {
                let (blob_mem, blob_flags, n) = (u32_at(req, HDR + 4), u32_at(req, HDR + 8), u32_at(req, HDR + 12));
                let (blob_id, size) = (u64_at(req, HDR + 16), u64_at(req, HDR + 24));
                if id == 0 || known || self.resources.contains_key(&id) {
                    return Some(RESP_ERR_INVALID_RESOURCE_ID);
                }
                let iovs = if blob_mem == BLOB_MEM_GUEST || blob_mem == BLOB_MEM_HOST3D_GUEST {
                    match guest_iovs(&self.mem, req, HDR + 32, n as usize) {
                        Some(iovs) => iovs,
                        None => return Some(RESP_ERR_INVALID_PARAMETER),
                    }
                } else {
                    Vec::new()
                };
                // SAFETY：iovs 指向客户机内存，State 持有 GuestMemory，活得比资源久。
                match unsafe { r.create_blob(ctx, id, blob_mem, blob_flags, blob_id, size, &iovs) } {
                    Ok(()) => {
                        accel.resources.insert(id, Res3d { width: 0, height: 0, format: 0, iovs, mapped: None });
                        RESP_OK_NODATA
                    }
                    Err(e) => {
                        log::warn!("virtio-gpu: 建 blob {id} 失败：{e}（内存类型 {blob_mem}，标志 {blob_flags:#x}，{size} 字节）");
                        RESP_ERR_UNSPEC
                    }
                }
            }
            CMD_RESOURCE_MAP_BLOB => {
                let offset = u64_at(req, HDR + 8);
                let Some(res) = accel.resources.get_mut(&id) else { return Some(RESP_ERR_INVALID_RESOURCE_ID) };
                let Some(shm) = &accel.shm else { return Some(RESP_ERR_UNSPEC) };
                if res.mapped.is_some() {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                let (hva, size) = match r.resource_map(id) {
                    Ok(v) => v,
                    Err(e) => {
                        log::warn!("virtio-gpu: blob {id} 不能映射：{e}");
                        return Some(RESP_ERR_UNSPEC);
                    }
                };
                // 虚拟化层只能按主机页映射。gfxstream 按主机页对齐 blob（capset 里告诉了客户机），
                // 客户机按 blob 大小依次分配偏移，所以正常情况下都对得上。
                let g = shm.mapper.granule();
                let len = size.div_ceil(g) * g;
                if !offset.is_multiple_of(g) || !(hva as u64).is_multiple_of(g) || offset.saturating_add(len) > shm.len
                {
                    log::warn!(
                        "virtio-gpu: blob {id} 映射不了：偏移 {offset:#x}、主机地址 {hva:p}、{size:#x} 字节，没按 {g:#x} 对齐或越界"
                    );
                    let _ = r.resource_unmap(id);
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                let gpa = shm.base + offset;
                // SAFETY：hva 是渲染器给的这个 blob 的主机内存，在我们撤销映射（UNMAP_BLOB / 资源释放 /
                // 设备复位）之前渲染器不会释放它。
                if let Err(e) = unsafe { shm.mapper.map(gpa, hva, len as usize) } {
                    log::warn!("virtio-gpu: blob {id} 映射到 {gpa:#x} 失败：{e}");
                    let _ = r.resource_unmap(id);
                    return Some(RESP_ERR_UNSPEC);
                }
                res.mapped = Some((gpa, len));
                log::debug!("virtio-gpu: blob {id} 映射到 {gpa:#x}（{len:#x} 字节）");
                // 拿不到就按「可缓存」：Apple Silicon 上 CPU 和 GPU 共享一致的内存。
                let info = r.resource_map_info(id).unwrap_or(1);
                resp.resize(HDR + 8, 0);
                put_u32(resp, HDR, info);
                RESP_OK_MAP_INFO
            }
            CMD_RESOURCE_UNMAP_BLOB => {
                let Some(res) = accel.resources.get_mut(&id) else { return Some(RESP_ERR_INVALID_RESOURCE_ID) };
                if let (Some((gpa, len)), Some(shm)) = (res.mapped.take(), &accel.shm) {
                    if let Err(e) = shm.mapper.unmap(gpa, len as usize) {
                        log::warn!("virtio-gpu: 撤销 blob {id} 的映射失败：{e}");
                    }
                    let _ = r.resource_unmap(id);
                }
                RESP_OK_NODATA
            }
            CMD_RESOURCE_ASSIGN_UUID => {
                if !known && !self.resources.contains_key(&id) {
                    return Some(RESP_ERR_INVALID_RESOURCE_ID);
                }
                // 只要在这台虚拟机里唯一：用资源号。
                resp.resize(HDR + 16, 0);
                put_u32(resp, HDR, id);
                RESP_OK_RESOURCE_UUID
            }
            CMD_TRANSFER_TO_HOST_3D | CMD_TRANSFER_FROM_HOST_3D => {
                let b = box_at(req, HDR);
                let offset = u64_at(req, HDR + 24);
                let res = u32_at(req, HDR + 32);
                let (level, stride, layer_stride) =
                    (u32_at(req, HDR + 36), u32_at(req, HDR + 40), u32_at(req, HDR + 44));
                if !accel.resources.contains_key(&res) {
                    return Some(RESP_ERR_INVALID_RESOURCE_ID);
                }
                let result = if kind == CMD_TRANSFER_TO_HOST_3D {
                    r.transfer_write(res, ctx, level, stride, layer_stride, b, offset)
                } else {
                    r.transfer_read(res, ctx, level, stride, layer_stride, b, offset, None)
                };
                match result {
                    Ok(()) => RESP_OK_NODATA,
                    Err(e) => {
                        log::debug!("virtio-gpu: 资源 {res} 传输失败：{e}");
                        RESP_ERR_UNSPEC
                    }
                }
            }
            CMD_SUBMIT_3D => {
                let size = u32_at(req, HDR) as usize;
                if !accel.contexts.contains(&ctx) {
                    return Some(RESP_ERR_INVALID_CONTEXT_ID);
                }
                let Some(cmd) = req.get_mut(HDR + 8..HDR + 8 + size) else { return Some(RESP_ERR_INVALID_PARAMETER) };
                match r.submit(ctx, cmd) {
                    Ok(()) => RESP_OK_NODATA,
                    Err(e) => {
                        log::debug!("virtio-gpu: 上下文 {ctx} 提交 {size} 字节失败：{e}");
                        RESP_ERR_UNSPEC
                    }
                }
            }
            CMD_SET_SCANOUT_BLOB => {
                let rect = rect_at(req, HDR);
                let (scanout, res) = (u32_at(req, HDR + 16), u32_at(req, HDR + 20));
                let (width, height, format) = (u32_at(req, HDR + 24), u32_at(req, HDR + 28), u32_at(req, HDR + 32));
                let (stride, offset) = (u32_at(req, HDR + 40), u32_at(req, HDR + 56));
                if scanout != 0 {
                    return Some(RESP_ERR_INVALID_SCANOUT_ID);
                }
                if res == 0 {
                    return None; // 关屏：和 SET_SCANOUT 一样处理
                }
                let Some(target) = accel.resources.get_mut(&res) else { return Some(RESP_ERR_INVALID_RESOURCE_ID) };
                let Some(format_kind) = Format::from_wire(format) else { return Some(RESP_ERR_INVALID_PARAMETER) };
                if rect.is_empty() || !fits(&rect, width, height) || stride < width.saturating_mul(4) {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                (target.width, target.height, target.format) = (width, height, format);
                self.scanout = None;
                self.scanout3d = Some(Scanout3d {
                    id: res,
                    view: rect,
                    blob: Some(BlobScanout { format: format_kind, stride, offset }),
                });
                RESP_OK_NODATA
            }
            // 下面这些是 2D 也有的命令，只在资源是 3D 资源时接手。
            CMD_RESOURCE_UNREF if known => {
                let res = accel.resources.remove(&id).expect("刚查过");
                if let (Some((gpa, len)), Some(shm)) = (res.mapped, &accel.shm) {
                    let _ = shm.mapper.unmap(gpa, len as usize);
                    let _ = r.resource_unmap(id);
                }
                r.resource_unref(id);
                if self.scanout3d.as_ref().is_some_and(|s| s.id == id) {
                    self.scanout3d = None;
                }
                RESP_OK_NODATA
            }
            CMD_RESOURCE_ATTACH_BACKING if known => {
                let Some(mut iovs) = guest_iovs(&self.mem, req, HDR + 8, u32_at(req, HDR + 4) as usize) else {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                };
                // SAFETY：同 CREATE_BLOB。
                match unsafe { r.resource_attach_iov(id, &mut iovs) } {
                    Ok(()) => {
                        accel.resources.get_mut(&id).expect("刚查过").iovs = iovs;
                        RESP_OK_NODATA
                    }
                    Err(e) => {
                        log::debug!("virtio-gpu: 资源 {id} 挂后备内存失败：{e}");
                        RESP_ERR_UNSPEC
                    }
                }
            }
            CMD_RESOURCE_DETACH_BACKING if known => {
                r.resource_detach_iov(id);
                accel.resources.get_mut(&id).expect("刚查过").iovs.clear();
                RESP_OK_NODATA
            }
            CMD_TRANSFER_TO_HOST_2D => {
                let (rect, offset, res) = (rect_at(req, HDR), u64_at(req, HDR + 16), u32_at(req, HDR + 24));
                if !accel.resources.contains_key(&res) {
                    return None;
                }
                let b = Box3d { x: rect.x, y: rect.y, z: 0, w: rect.width, h: rect.height, d: 1 };
                match r.transfer_write(res, 0, 0, 0, 0, b, offset) {
                    Ok(()) => RESP_OK_NODATA,
                    Err(_) => RESP_ERR_UNSPEC,
                }
            }
            CMD_SET_SCANOUT => {
                let (rect, scanout, res) = (rect_at(req, HDR), u32_at(req, HDR + 16), u32_at(req, HDR + 20));
                let target = accel.resources.get(&res)?;
                if scanout != 0 {
                    return Some(RESP_ERR_INVALID_SCANOUT_ID);
                }
                if rect.is_empty() || !fits(&rect, target.width, target.height) {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                self.scanout = None;
                self.scanout3d = Some(Scanout3d { id: res, view: rect, blob: None });
                RESP_OK_NODATA
            }
            CMD_RESOURCE_FLUSH => {
                let (rect, res) = (rect_at(req, HDR), u32_at(req, HDR + 16));
                if !accel.resources.contains_key(&res) {
                    return None;
                }
                if let Some(sc) = self.scanout3d.as_ref().filter(|s| s.id == res) {
                    // 窗口交给了渲染器：画面在 GPU 里直接贴上去，不经过 CPU。
                    if sc.blob.is_none() && accel.accel.renderer.window_attached() {
                        accel.accel.renderer.flush(res);
                    }
                    // 没人每帧要像素（没有窗口，或者窗口由 GPU 直接画）：只记下画面变了，截图时再读。
                    // 有人正等着像素（截图、录屏）就趁这一帧马上读：等到这一批命令处理完再读，
                    // 录屏时平均要多等几十毫秒（实测 38 毫秒），帧率上不去。
                    if self.display.pixels_on_demand() {
                        self.display.mark_stale();
                        if self.display.take_wanted() {
                            present_3d(&self.display, accel, sc, sc.view);
                        }
                        return Some(RESP_OK_NODATA);
                    }
                    let started = std::time::Instant::now();
                    present_3d(&self.display, accel, sc, rect);
                    let s = &mut accel.present_stats;
                    *s = (s.0 + 1, s.1 + started.elapsed().as_nanos() as u64, s.2 + sc.blob.is_some() as u32);
                    if s.0 == 120 {
                        log::debug!(
                            "virtio-gpu: 最近 {} 次显示平均每次 {:.0} 微秒（其中 blob {} 次），{}×{}",
                            s.0,
                            s.1 as f64 / s.0 as f64 / 1e3,
                            s.2,
                            sc.view.width,
                            sc.view.height
                        );
                        *s = (0, 0, 0);
                    }
                }
                RESP_OK_NODATA
            }
            _ => return None,
        })
    }
}

impl Accel3d {
    /// 把栅栏已经做完的命令还给驱动，返回还了几条。用过的环写不进去时返回错误。
    fn retire(&mut self, mem: &GuestMemory, control: &mut Queue) -> Result<usize, ()> {
        for (timeline, id) in self.fences.take() {
            let last = self.signaled.entry(timeline).or_insert(0);
            *last = (*last).max(id);
        }
        let (signaled, mut done, mut failed) = (&self.signaled, 0, false);
        // 按到达顺序还（retain 保持剩下的顺序）；同一条时间线上栅栏号是递增的。
        self.parked.retain(|p| {
            if failed || signaled.get(&p.timeline).is_none_or(|&s| s < p.fence_id) {
                return true;
            }
            if control.push_used(mem, p.head, p.written).is_err() {
                failed = true;
                return true;
            }
            done += 1;
            false
        });
        if failed {
            Err(())
        } else {
            Ok(done)
        }
    }
}

/// 把显示中的 3D 资源里 `rect` 这块（资源坐标）读到显示帧上。
fn present_3d(display: &Display, accel: &mut Accel3d, sc: &Scanout3d, rect: Rect) {
    let visible = rect.intersect(&sc.view);
    if visible.is_empty() {
        return;
    }
    let r = accel.accel.renderer;
    let Some(res) = accel.resources.get(&sc.id) else { return };
    let (res_width, res_height, res_format) = (res.width, res.height, res.format);
    let view = sc.view;
    let dirty = Rect { x: visible.x - view.x, y: visible.y - view.y, width: visible.width, height: visible.height };
    match sc.blob {
        // blob：主机内存里就是像素，按行拷过来。
        Some(blob) => {
            let (hva, size) = match r.resource_map(sc.id) {
                Ok(v) => v,
                Err(e) => {
                    log::debug!("virtio-gpu: 显示用的 blob {} 拿不到主机地址：{e}", sc.id);
                    return;
                }
            };
            let last = blob.offset as u64
                + (visible.y + visible.height - 1) as u64 * blob.stride as u64
                + (visible.x + visible.width) as u64 * 4;
            if last > size {
                return;
            }
            display.update(|frame| {
                frame.resize(view.width, view.height);
                for row in 0..visible.height {
                    let src = blob.offset as usize
                        + (visible.y + row) as usize * blob.stride as usize
                        + visible.x as usize * 4;
                    let dst = (dirty.y + row) as usize * view.width as usize + dirty.x as usize;
                    let out = &mut frame.pixels[dst..dst + visible.width as usize];
                    // SAFETY：上面检查过这一行在 blob 之内。
                    unsafe { std::ptr::copy_nonoverlapping(hva.add(src), out.as_mut_ptr().cast(), out.len() * 4) };
                    blob.format.normalize(out);
                }
                frame.mark_dirty(dirty);
            });
        }
        // 3D 资源（颜色缓冲）：让渲染器从 GPU 读回来。
        None => {
            let Some(format) = Format::from_wire(res_format) else {
                log::debug!("virtio-gpu: 显示不了格式 {res_format} 的资源");
                return;
            };
            let b = Box3d { x: visible.x, y: visible.y, z: 0, w: visible.width, h: visible.height, d: 1 };
            // 渲染器按资源的线性布局（行宽 = 宽 × 4）写，要给得下整张资源。
            let full = view.x == 0 && view.y == 0 && view.width == res_width && view.height == res_height;
            let staging = &mut accel.staging;
            display.update(|frame| {
                frame.resize(view.width, view.height);
                if full {
                    let mut iov = [Iovec { base: frame.pixels.as_mut_ptr().cast(), len: frame.pixels.len() * 4 }];
                    if r.transfer_read(sc.id, 0, 0, 0, 0, b, 0, Some(&mut iov)).is_err() {
                        return;
                    }
                    for row in visible.y..visible.y + visible.height {
                        let start = row as usize * res_width as usize + visible.x as usize;
                        format.normalize(&mut frame.pixels[start..start + visible.width as usize]);
                    }
                } else {
                    staging.resize(res_width as usize * res_height as usize, 0);
                    let mut iov = [Iovec { base: staging.as_mut_ptr().cast(), len: staging.len() * 4 }];
                    if r.transfer_read(sc.id, 0, 0, 0, 0, b, 0, Some(&mut iov)).is_err() {
                        return;
                    }
                    for row in 0..visible.height {
                        let src = (visible.y + row) as usize * res_width as usize + visible.x as usize;
                        let dst = (dirty.y + row) as usize * view.width as usize + dirty.x as usize;
                        let n = visible.width as usize;
                        frame.pixels[dst..dst + n].copy_from_slice(&staging[src..src + n]);
                        format.normalize(&mut frame.pixels[dst..dst + n]);
                    }
                }
                frame.mark_dirty(dirty);
            });
        }
    }
}

fn put_u32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn box_at(buf: &[u8], offset: usize) -> Box3d {
    let at = |i: usize| u32_at(buf, offset + 4 * i);
    Box3d { x: at(0), y: at(1), z: at(2), w: at(3), h: at(4), d: at(5) }
}

/// 请求里从 `at` 开始的 `n` 项 `virtio_gpu_mem_entry`（地址 u64、长度 u32、填充）换成主机地址。
/// 客户机物理上连续的合并成一项。
fn guest_iovs(mem: &GuestMemory, req: &[u8], at: usize, n: usize) -> Option<Vec<Iovec>> {
    if req.len() < at + n * 16 {
        return None;
    }
    let mut iovs: Vec<Iovec> = Vec::with_capacity(n);
    for i in 0..n {
        let entry = at + i * 16;
        let (addr, len) = (u64_at(req, entry), u32_at(req, entry + 8) as usize);
        let ptr = mem.ptr(addr, len).ok()?;
        match iovs.last_mut() {
            Some(prev) if unsafe { prev.base.cast::<u8>().add(prev.len) } == ptr => prev.len += len,
            _ => iovs.push(Iovec { base: ptr.cast(), len }),
        }
    }
    Some(iovs)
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
