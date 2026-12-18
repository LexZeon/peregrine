//! virtio-snd：虚拟声卡（virtio 1.2 §5.14）。
//!
//! 只有一路放音。安卓的音频服务（AIDL 默认实现，走 tinyalsa）把混好的声音写到 0 号声卡的 0 号 PCM 设备，
//! 内核的 virtio_snd 驱动把数据一段一段放进 tx 队列，每个请求是 `xfer 头 ‖ PCM 数据 ‖ 设备写回的状态`。
//! 我们把数据换成立体声浮点帧放进 [`PcmRing`]，主机那头（[`AudioOut`]）按声音设备自己的节奏取走去放；
//! 一个请求的数据全被取走以后才把它还给驱动。客户机里声音的时钟（ALSA 的 hw_ptr）只靠请求的归还往前走：
//! 还早了，安卓以为放得比实际快，越写越多；还晚了，它以为卡住了（欠载、爆音）。
//!
//! 不做录音：开机参数让音频服务用模拟的麦克风（`androidboot.audio.tinyalsa.simulate_input`），
//! 不碰主机的麦克风，也就不会弹系统的麦克风权限。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::queue::{Chain, Queue};
use super::worker::Worker;
use super::{device_type, read_config_bytes, Activation, VirtioDevice, VirtioIrq};
use crate::mem::GuestMemory;
use crate::wake::Wake;

const CONTROL_QUEUE: u16 = 0;
const TX_QUEUE: u16 = 2;

/// 控制命令（§5.14.6）。
mod code {
    pub const JACK_INFO: u32 = 1;
    pub const PCM_INFO: u32 = 0x0100;
    pub const PCM_SET_PARAMS: u32 = 0x0101;
    pub const PCM_PREPARE: u32 = 0x0102;
    pub const PCM_RELEASE: u32 = 0x0103;
    pub const PCM_START: u32 = 0x0104;
    pub const PCM_STOP: u32 = 0x0105;
    pub const CHMAP_INFO: u32 = 0x0200;
}

mod status {
    pub const OK: u32 = 0x8000;
    pub const BAD_MSG: u32 = 0x8001;
    pub const NOT_SUPP: u32 = 0x8002;
}

/// 只收 16 位有符号小端（VIRTIO_SND_PCM_FMT_S16）：安卓的主输出只用这一种。
const FORMAT_S16: u8 = 5;
/// (VIRTIO_SND_PCM_RATE_* 的编号, 赫兹)。安卓主输出声明的采样率都在里面。
const RATES: [(u8, u32); 7] = [(1, 8000), (2, 11025), (3, 16000), (4, 22050), (5, 32000), (6, 44100), (7, 48000)];
const CHANNELS_MAX: u8 = 2;
/// 只有一路（放音）。
const STREAMS: u32 = 1;
/// 一个请求里最多收这么多字节，防止驱动给一个巨大的请求。正常的一个周期只有几 KB。
const MAX_REQUEST: usize = 1 << 20;

/// 立体声浮点帧的环，一个生产者（声卡的工作线程）、一个消费者（主机的放音回调），互相不加锁。
///
/// 每一帧（左右两个 f32）存成一个 `AtomicU64`，读写都是普通的原子操作，不需要 unsafe。
pub struct PcmRing {
    frames: Box<[AtomicU64]>,
    mask: u64,
    rate: u32,
    /// 生产者写到的位置（按帧计，从 0 起一直往上加，不回绕）。
    write: AtomicU64,
    /// 消费者取到的位置。
    read: AtomicU64,
    /// 消费者取过这个位置时拍醒声卡的工作线程：有个请求的数据放完了，可以还给驱动。
    notify_at: AtomicU64,
    wake: Arc<Wake>,
}

impl PcmRing {
    /// `capacity` 向上取到 2 的幂。`wake` 是生产者线程的唤醒信号。
    pub fn new(capacity: usize, rate: u32, wake: Arc<Wake>) -> PcmRing {
        let capacity = capacity.max(2).next_power_of_two();
        PcmRing {
            frames: (0..capacity).map(|_| AtomicU64::new(0)).collect(),
            mask: capacity as u64 - 1,
            rate,
            write: AtomicU64::new(0),
            read: AtomicU64::new(0),
            notify_at: AtomicU64::new(u64::MAX),
            wake,
        }
    }

    /// 帧率（赫兹）。
    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn capacity(&self) -> usize {
        self.frames.len()
    }

    /// 放进去了、还没被取走的帧数。
    pub fn queued(&self) -> usize {
        let read = self.read.load(Ordering::Acquire);
        (self.write.load(Ordering::Acquire) - read) as usize
    }

    /// 还能放多少帧。
    pub fn space(&self) -> usize {
        self.capacity() - self.queued()
    }

    /// 已经被取走的帧数（从开始算起）。
    pub fn consumed(&self) -> u64 {
        self.read.load(Ordering::SeqCst)
    }

    /// 已经放进来的帧数（从开始算起）。
    pub fn produced(&self) -> u64 {
        self.write.load(Ordering::Acquire)
    }

    /// 生产者一侧：放进尽可能多的帧，返回放了几帧。同一时间只能有一个线程调用。
    pub fn push(&self, frames: &[[f32; 2]]) -> usize {
        let write = self.write.load(Ordering::Relaxed);
        // Acquire：消费者先读完槽位、再发布新的读位置，看到新位置后覆盖那些槽位才安全。
        let read = self.read.load(Ordering::Acquire);
        let n = frames.len().min(self.capacity() - (write - read) as usize);
        for (i, f) in frames[..n].iter().enumerate() {
            let slot = &self.frames[((write + i as u64) & self.mask) as usize];
            slot.store(f[0].to_bits() as u64 | (f[1].to_bits() as u64) << 32, Ordering::Relaxed);
        }
        self.write.store(write + n as u64, Ordering::Release);
        n
    }

    /// 消费者一侧：取出最多 `out.len()` 帧，返回取到几帧。同一时间只能有一个线程调用。
    pub fn pop(&self, out: &mut [[f32; 2]]) -> usize {
        let read = self.read.load(Ordering::Relaxed);
        let n = out.len().min((self.write.load(Ordering::Acquire) - read) as usize);
        for (i, o) in out[..n].iter_mut().enumerate() {
            let v = self.frames[((read + i as u64) & self.mask) as usize].load(Ordering::Relaxed);
            *o = [f32::from_bits(v as u32), f32::from_bits((v >> 32) as u32)];
        }
        self.advance(read + n as u64);
        n
    }

    /// 消费者一侧：不要声音、只按时间往前走（没有声音设备，或者设备暂时坏了）。返回扔掉几帧。
    pub fn skip(&self, frames: usize) -> usize {
        let read = self.read.load(Ordering::Relaxed);
        let n = frames.min((self.write.load(Ordering::Acquire) - read) as usize);
        self.advance(read + n as u64);
        n
    }

    fn advance(&self, to: u64) {
        // 和 `set_notify_at` 里的复查配对（都用 SeqCst）：要么这里看到新的阈值，要么那边看到新的读位置。
        self.read.store(to, Ordering::SeqCst);
        if to >= self.notify_at.load(Ordering::SeqCst) {
            self.wake.signal();
        }
    }

    /// 生产者一侧：读位置到 `at` 时拍醒我。返回现在是否已经到了（到了就不会再拍醒，调用方自己接着处理）。
    fn set_notify_at(&self, at: u64) -> bool {
        self.notify_at.store(at, Ordering::SeqCst);
        self.read.load(Ordering::SeqCst) >= at
    }
}

/// 主机这边的放音出口。安卓开始放音时声卡把环交过来，停下时收回。
///
/// 实现要保证交过来的环一直有人在取（哪怕主机没有声音设备，也要按时间往前走），
/// 否则安卓里的声音时钟停住，放音的应用会一直卡在写数据上。
pub trait AudioOut: Send {
    /// 从 `ring` 里按它的帧率取声音去放，代替之前的那一路。
    fn play(&mut self, ring: Arc<PcmRing>);
    /// 不再取。环里还没放的留着：同一个环再 `play` 时接着放。
    fn pause(&mut self);
}

/// 安卓放的一段声音的拷贝（[`Tap`] 交出来的）。
pub struct TapChunk {
    /// 声卡收到这段数据的时刻。安卓写数据比真正放出来早一个缓冲（约 0.1 秒），和画面对得更准。
    pub at: Instant,
    pub rate: u32,
    pub frames: Vec<[f32; 2]>,
}

/// 放音数据的旁路：录屏要一份安卓放的声音。接上以后，声卡每收到一段放音数据就交一份拷贝；
/// 没接的时候什么都不做（不拷贝、不分配）。
#[derive(Clone, Default)]
pub struct Tap(Arc<Mutex<Option<SyncSender<TapChunk>>>>);

impl Tap {
    /// 接上，返回收拷贝的那头。`backlog` 是最多攒几段没取（取得慢时丢掉新的，不拖住声卡）。
    /// 再接一次会顶掉上一个。
    pub fn attach(&self, backlog: usize) -> Receiver<TapChunk> {
        let (tx, rx) = std::sync::mpsc::sync_channel(backlog);
        *self.0.lock().unwrap() = Some(tx);
        rx
    }

    pub fn detach(&self) {
        *self.0.lock().unwrap() = None;
    }

    /// 交一份拷贝（声卡每收到一段放音数据调用一次；测试也用它模拟声音）。
    pub fn send(&self, rate: u32, frames: &[[f32; 2]]) {
        let slot = self.0.lock().unwrap();
        if let Some(tx) = &*slot {
            let _ = tx.try_send(TapChunk { at: Instant::now(), rate, frames: frames.to_vec() });
        }
    }
}

/// 虚拟声卡。
pub struct Sound {
    out: Arc<Mutex<Box<dyn AudioOut>>>,
    tap: Tap,
    worker: Option<Worker>,
    config: [u8; 12],
}

impl Sound {
    pub fn new(out: Box<dyn AudioOut>) -> Sound {
        // jacks = 0、streams = 1、chmaps = 0。没有插孔和声道图，驱动就不建这两种控件，安卓也用不上。
        let mut config = [0u8; 12];
        config[4..8].copy_from_slice(&STREAMS.to_le_bytes());
        Sound { out: Arc::new(Mutex::new(out)), tap: Tap::default(), worker: None, config }
    }

    /// 放音数据的旁路（录屏用）。
    pub fn tap(&self) -> Tap {
        self.tap.clone()
    }
}

impl VirtioDevice for Sound {
    fn device_type(&self) -> u32 {
        device_type::SOUND
    }

    fn features(&self) -> u64 {
        0
    }

    /// 控制、事件、放音、录音四个队列。事件和录音队列不用，驱动放进来的缓冲区一直留着。
    fn queue_sizes(&self) -> &[u16] {
        &[64, 64, 64, 64]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        read_config_bytes(&self.config, offset, data);
    }

    fn activate(&mut self, mut a: Activation) {
        self.reset();
        let tx = a.queues.remove(TX_QUEUE as usize);
        let control = a.queues.remove(CONTROL_QUEUE as usize);
        let (mem, irq, out, tap) = (a.mem, a.irq, self.out.clone(), self.tap.clone());
        self.worker = Worker::spawn("virtio-snd", move |stop, wake| {
            let mut state = State {
                mem,
                control,
                tx,
                irq,
                out,
                tap,
                wake: wake.clone(),
                chain: Chain::default(),
                request: Vec::new(),
                response: Vec::new(),
                frames: Vec::new(),
                params: None,
                ring: None,
                playing: false,
                pending: VecDeque::new(),
                described: false,
            };
            state.run(stop, wake);
        });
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
        self.out.lock().unwrap().pause();
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        self.reset();
    }
}

/// 驱动设好的参数（PCM_SET_PARAMS）。
#[derive(Clone, Copy, Debug)]
struct Params {
    channels: u8,
    rate: u32,
    buffer_bytes: u32,
    period_bytes: u32,
}

impl Params {
    fn frame_bytes(&self) -> u32 {
        self.channels as u32 * 2
    }
}

/// 数据已经进了环、等着被放完的放音请求。
struct Pending {
    head: u16,
    /// 状态写回到哪（驱动给的可写缓冲区）。
    status: Option<u64>,
    /// 这个请求的最后一帧在环里的位置（之后）。
    end: u64,
}

struct State {
    mem: GuestMemory,
    control: Queue,
    tx: Queue,
    irq: VirtioIrq,
    out: Arc<Mutex<Box<dyn AudioOut>>>,
    tap: Tap,
    wake: Arc<Wake>,
    chain: Chain,
    request: Vec<u8>,
    response: Vec<u8>,
    frames: Vec<[f32; 2]>,
    params: Option<Params>,
    ring: Option<Arc<PcmRing>>,
    playing: bool,
    pending: VecDeque<Pending>,
    /// 已经在日志里写过一次参数（之后每次开始放音只记调试日志）。
    described: bool,
}

impl State {
    fn run(&mut self, stop: &AtomicBool, wake: &Wake) {
        loop {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let Ok(control_done) = self.serve_control() else { return };
            let Ok(tx_done) = self.take_tx() else { return };
            let retired = self.retire();
            if (tx_done || retired > 0) && self.tx.needs_interrupt(&self.mem).unwrap_or(true) {
                self.irq.signal_used(TX_QUEUE);
            }
            if control_done && self.control.needs_interrupt(&self.mem).unwrap_or(true) {
                self.irq.signal_used(CONTROL_QUEUE);
            }
            let more_control = self.control.enable_notify(&self.mem).unwrap_or(false);
            // 环满了就先不收新的放音请求（等主机取走一些、`retire` 把我们拍醒再说），也就不用它的通知。
            let more_tx = self.has_room() && self.tx.enable_notify(&self.mem).unwrap_or(false);
            if more_control || more_tx {
                continue;
            }
            if self.playing && !self.pending.is_empty() {
                // 主机取过阈值时会拍醒我们；这里限时只是保险。
                wake.wait_timeout(Duration::from_millis(100));
            } else {
                wake.wait();
            }
        }
    }

    /// 环里还放得下一个周期（没准备好时也算放得下：请求会被直接退回）。
    fn has_room(&self) -> bool {
        match (&self.ring, &self.params) {
            (Some(ring), Some(p)) => ring.space() >= (p.period_bytes / p.frame_bytes()) as usize,
            _ => true,
        }
    }

    /// 处理控制队列里的所有命令。返回是否还了请求。
    fn serve_control(&mut self) -> Result<bool, ()> {
        let mut done = false;
        loop {
            match self.control.pop(&self.mem, &mut self.chain) {
                Ok(true) => {}
                Ok(false) => return Ok(done),
                Err(e) => {
                    log::error!("virtio-snd: {e}，设备停止服务");
                    return Err(());
                }
            }
            gather(&self.mem, &self.chain, &mut self.request, 4096);
            self.response.clear();
            self.response.extend_from_slice(&[0; 4]);
            let status = self.command();
            self.response[..4].copy_from_slice(&status.to_le_bytes());
            let written = scatter(&self.mem, &self.chain, &self.response);
            if self.control.push_used(&self.mem, self.chain.head, written).is_err() {
                return Err(());
            }
            done = true;
        }
    }

    /// 执行一条控制命令，返回状态码；要带回去的内容追加在 `self.response` 后面。
    fn command(&mut self) -> u32 {
        let req = &self.request;
        match u32_at(req, 0) {
            code::PCM_INFO => self.pcm_info(),
            // 我们说了没有插孔和声道图，正常的驱动不会来问。
            code::JACK_INFO | code::CHMAP_INFO => status::BAD_MSG,
            code::PCM_SET_PARAMS => self.set_params(),
            c @ (code::PCM_PREPARE | code::PCM_RELEASE | code::PCM_START | code::PCM_STOP) => {
                if req.len() < 8 || u32_at(req, 4) >= STREAMS {
                    return status::BAD_MSG;
                }
                self.pcm_command(c)
            }
            _ => status::NOT_SUPP,
        }
    }

    /// VIRTIO_SND_R_PCM_INFO：`start_id`、`count`、`size`（驱动认为一条信息多大）。
    fn pcm_info(&mut self) -> u32 {
        let req = &self.request;
        if req.len() < 16 {
            return status::BAD_MSG;
        }
        let (start, count, size) = (u32_at(req, 4), u32_at(req, 8), u32_at(req, 12) as usize);
        if start.checked_add(count).is_none_or(|end| end > STREAMS) || size == 0 || size > 1024 {
            return status::BAD_MSG;
        }
        let rates = RATES.iter().fold(0u64, |bits, &(index, _)| bits | 1 << index);
        let mut info = [0u8; 32];
        // hda_fn_nid = 0、features = 0。
        info[8..16].copy_from_slice(&(1u64 << FORMAT_S16).to_le_bytes());
        info[16..24].copy_from_slice(&rates.to_le_bytes());
        info[24] = 0; // VIRTIO_SND_D_OUTPUT
        info[25] = 1;
        info[26] = CHANNELS_MAX;
        for _ in 0..count {
            let n = size.min(info.len());
            self.response.extend_from_slice(&info[..n]);
            self.response.resize(self.response.len() + size - n, 0);
        }
        status::OK
    }

    /// VIRTIO_SND_R_PCM_SET_PARAMS。
    fn set_params(&mut self) -> u32 {
        let req = &self.request;
        if req.len() < 24 || u32_at(req, 4) >= STREAMS {
            return status::BAD_MSG;
        }
        let (buffer_bytes, period_bytes, features) = (u32_at(req, 8), u32_at(req, 12), u32_at(req, 16));
        let (channels, format, rate_index) = (req[20], req[21], req[22]);
        let Some(&(_, rate)) = RATES.iter().find(|&&(index, _)| index == rate_index) else {
            return status::NOT_SUPP;
        };
        let params = Params { channels, rate, buffer_bytes, period_bytes };
        let frame = params.frame_bytes();
        let fits = (1..=CHANNELS_MAX).contains(&channels)
            && format == FORMAT_S16
            && features == 0
            && period_bytes >= frame
            && period_bytes % frame == 0
            && buffer_bytes >= period_bytes
            && buffer_bytes as usize <= MAX_REQUEST;
        if !fits {
            return status::NOT_SUPP;
        }
        self.params = Some(params);
        status::OK
    }

    fn pcm_command(&mut self, command: u32) -> u32 {
        match command {
            code::PCM_PREPARE => {
                let Some(p) = self.params else { return status::BAD_MSG };
                self.stop_playing();
                self.flush();
                // 环是驱动缓冲区的两倍大（至少半秒）：正常情况下驱动在途的数据装得下，不用退回或丢弃。
                let buffer_frames = (p.buffer_bytes / p.frame_bytes()) as usize;
                let capacity = (buffer_frames * 2).max(p.rate as usize / 2).min(1 << 20);
                self.ring = Some(Arc::new(PcmRing::new(capacity, p.rate, self.wake.clone())));
                let ms = |bytes: u32| bytes as f64 * 1000.0 / (p.frame_bytes() * p.rate) as f64;
                let line = format!(
                    "声卡：{} Hz、{} 声道，缓冲 {:.1} 毫秒（每段 {:.1} 毫秒）",
                    p.rate,
                    p.channels,
                    ms(p.buffer_bytes),
                    ms(p.period_bytes)
                );
                if std::mem::replace(&mut self.described, true) {
                    log::debug!("{line}");
                } else {
                    log::info!("{line}");
                }
                status::OK
            }
            code::PCM_START => {
                let Some(ring) = &self.ring else { return status::BAD_MSG };
                self.out.lock().unwrap().play(ring.clone());
                self.playing = true;
                status::OK
            }
            code::PCM_STOP => {
                // 停下但不退回在途的请求：暂停之后接着放。
                self.stop_playing();
                status::OK
            }
            code::PCM_RELEASE => {
                // 规范要求释放时把在途的请求全部还回去，驱动在等它们回来（等不到会报错）。
                self.stop_playing();
                self.flush();
                self.ring = None;
                status::OK
            }
            _ => status::NOT_SUPP,
        }
    }

    fn stop_playing(&mut self) {
        if std::mem::take(&mut self.playing) {
            self.out.lock().unwrap().pause();
        }
    }

    /// 收下 tx 队列里的放音请求，数据放进环。环满了就停下，剩下的留在队列里。
    /// 返回是否直接退回了请求（格式不对、还没准备好）。
    fn take_tx(&mut self) -> Result<bool, ()> {
        let mut done = false;
        while self.has_room() {
            match self.tx.pop(&self.mem, &mut self.chain) {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    log::error!("virtio-snd: {e}，设备停止服务");
                    return Err(());
                }
            }
            if !self.take_one() {
                done = true;
            }
        }
        Ok(done)
    }

    /// 收下一个放音请求。数据进了环、等着放完再还的返回真；当场退回的返回假。
    fn take_one(&mut self) -> bool {
        let head = self.chain.head;
        let status = self.chain.writable().find(|b| b.len >= 8).map(|b| b.addr);
        gather(&self.mem, &self.chain, &mut self.request, MAX_REQUEST);
        let (Some(p), Some(ring)) = (self.params, self.ring.clone()) else {
            self.complete(head, status, status::BAD_MSG, 0);
            return false;
        };
        if self.request.len() < 4 || u32_at(&self.request, 0) >= STREAMS {
            self.complete(head, status, status::BAD_MSG, 0);
            return false;
        }
        to_frames(&self.request[4..], p.channels, &mut self.frames);
        // 放不下的只可能来自不守规矩的驱动（在途数据超过了它自己设的缓冲区），丢掉多出来的。
        ring.push(&self.frames);
        self.tap.send(p.rate, &self.frames);
        self.pending.push_back(Pending { head, status, end: ring.produced() });
        true
    }

    /// 把数据已经被主机取完的请求还给驱动，返回还了几个。
    fn retire(&mut self) -> usize {
        let Some(ring) = self.ring.clone() else { return 0 };
        let mut retired = 0;
        loop {
            let consumed = ring.consumed();
            while self.pending.front().is_some_and(|p| p.end <= consumed) {
                let p = self.pending.pop_front().unwrap();
                // 延迟：这个请求之后还排着、主机还没取走的数据。
                let latency = ring.queued() as u32 * self.params.map_or(4, |p| p.frame_bytes());
                self.complete(p.head, p.status, status::OK, latency);
                retired += 1;
            }
            let next = self.pending.front().map_or(u64::MAX, |p| p.end);
            // 设阈值之前主机可能已经越过了它（那时没人拍醒我们），所以设完再看一眼。
            if !ring.set_notify_at(next) {
                return retired;
            }
        }
    }

    /// 在途的请求全部还回去（数据不放了）。
    fn flush(&mut self) {
        let mut any = false;
        while let Some(p) = self.pending.pop_front() {
            self.complete(p.head, p.status, status::OK, 0);
            any = true;
        }
        if let Some(ring) = &self.ring {
            ring.set_notify_at(u64::MAX);
        }
        if any && self.tx.needs_interrupt(&self.mem).unwrap_or(true) {
            self.irq.signal_used(TX_QUEUE);
        }
    }

    fn complete(&mut self, head: u16, status: Option<u64>, code: u32, latency: u32) {
        let mut bytes = [0u8; 8];
        bytes[..4].copy_from_slice(&code.to_le_bytes());
        bytes[4..].copy_from_slice(&latency.to_le_bytes());
        let written = match status {
            Some(addr) if self.mem.write(addr, &bytes).is_ok() => 8,
            _ => 0,
        };
        let _ = self.tx.push_used(&self.mem, head, written);
    }
}

/// 把请求里驱动给的只读部分拼起来（最多 `max` 字节）。
fn gather(mem: &GuestMemory, chain: &Chain, out: &mut Vec<u8>, max: usize) {
    out.clear();
    for buf in chain.readable() {
        let n = (buf.len as usize).min(max - out.len());
        let start = out.len();
        out.resize(start + n, 0);
        if mem.read(buf.addr, &mut out[start..]).is_err() {
            out.truncate(start);
            return;
        }
        if out.len() == max {
            return;
        }
    }
}

/// 把回应依次写进请求的可写部分，返回写了多少字节。
fn scatter(mem: &GuestMemory, chain: &Chain, mut data: &[u8]) -> u32 {
    let mut written = 0;
    for buf in chain.writable() {
        let n = (buf.len as usize).min(data.len());
        if n == 0 || mem.write(buf.addr, &data[..n]).is_err() {
            break;
        }
        data = &data[n..];
        written += n as u32;
    }
    written
}

/// 16 位 PCM（单声道或立体声）换成立体声浮点帧。
fn to_frames(pcm: &[u8], channels: u8, out: &mut Vec<[f32; 2]>) {
    const SCALE: f32 = 1.0 / 32768.0;
    let sample = |b: [u8; 2]| i16::from_le_bytes(b) as f32 * SCALE;
    out.clear();
    // `set_params` 只收 1、2 声道。
    if channels == 1 {
        out.extend(pcm.as_chunks::<2>().0.iter().map(|s| [sample(*s); 2]));
    } else {
        out.extend(pcm.as_chunks::<4>().0.iter().map(|f| [sample([f[0], f[1]]), sample([f[2], f[3]])]));
    }
}

fn u32_at(buf: &[u8], offset: usize) -> u32 {
    buf.get(offset..offset + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::irq::testing::RecordingSink;
    use crate::virtio::mmio::{testing as t, VirtioMmio};
    use crate::virtio::queue::testing::Driver;
    use crate::virtio::queue::Buf;
    use std::time::Instant;

    #[test]
    fn ring_wraps_and_wakes_the_producer_when_its_mark_is_passed() {
        let wake = Arc::new(Wake::new().unwrap());
        wake.bind_current_thread();
        let ring = PcmRing::new(5, 48000, wake);
        assert_eq!(ring.capacity(), 8);
        let frames: Vec<[f32; 2]> = (0..20).map(|i| [i as f32, -(i as f32)]).collect();
        let mut out = [[0.0; 2]; 8];
        let mut next = 0;
        let mut got = Vec::new();
        while got.len() < frames.len() {
            next += ring.push(&frames[next..]);
            let n = ring.pop(&mut out[..3]);
            got.extend_from_slice(&out[..n]);
        }
        assert_eq!(got, frames, "绕过环尾多次之后顺序和内容都不变");
        assert_eq!(ring.push(&frames[..10]), 8, "满了不覆盖没取走的");
        assert_eq!(ring.queued(), 8);
        assert!(!ring.set_notify_at(ring.consumed() + 4));
        assert_eq!(ring.skip(3), 3);
        assert_eq!(ring.skip(100), 5, "最多扔掉排着的");
        assert!(ring.set_notify_at(ring.consumed()), "已经越过的阈值当场报告");
    }

    #[test]
    fn mono_and_stereo_become_stereo_floats() {
        let mut out = Vec::new();
        to_frames(&[0x00, 0x40, 0x00, 0xc0], 1, &mut out);
        assert_eq!(out, vec![[0.5, 0.5], [-0.5, -0.5]]);
        to_frames(&[0xff, 0x7f, 0x00, 0x80, 0x01], 2, &mut out);
        assert_eq!(out, vec![[32767.0 / 32768.0, -1.0]], "不满一帧的尾巴丢掉");
    }

    /// 测试用的主机出口：只记下交过来的环，由测试自己取数据。
    #[derive(Clone, Default)]
    struct Manual(Arc<Mutex<Option<Arc<PcmRing>>>>);

    impl AudioOut for Manual {
        fn play(&mut self, ring: Arc<PcmRing>) {
            *self.0.lock().unwrap() = Some(ring);
        }
        fn pause(&mut self) {
            *self.0.lock().unwrap() = None;
        }
    }

    const REQ: u64 = 0x4008_0000;
    const RESP: u64 = 0x4009_0000;
    const DATA: u64 = 0x400a_0000;

    struct Rig {
        dev: VirtioMmio,
        mem: GuestMemory,
        control: Driver,
        tx: Driver,
        out: Manual,
        tap: Tap,
    }

    impl Rig {
        fn new() -> Rig {
            let mem = GuestMemory::new(0x4000_0000, 1 << 20).unwrap();
            let sink = Arc::new(RecordingSink::default());
            let out = Manual::default();
            let sound = Sound::new(Box::new(out.clone()));
            let tap = sound.tap();
            let dev = VirtioMmio::new(Box::new(sound), mem.clone(), sink.line(48));
            let drivers: Vec<Driver> = (0..4).map(|i| Driver::new(&mem, 0x4000_0000 + i * 0x4000, 16)).collect();
            t::init(&dev, &drivers.iter().collect::<Vec<_>>(), 0);
            let mut drivers = drivers.into_iter();
            let control = drivers.next().unwrap();
            let tx = drivers.nth(1).unwrap();
            Rig { dev, mem, control, tx, out, tap }
        }

        /// 发一条控制命令，等它回来，返回（状态码, 回来的内容）。
        fn command(&mut self, req: &[u8], resp_len: u32) -> (u32, Vec<u8>) {
            self.mem.write(REQ, req).unwrap();
            self.control.submit(&[
                Buf { addr: REQ, len: req.len() as u32, writable: false },
                Buf { addr: RESP, len: resp_len, writable: true },
            ]);
            t::notify(&self.dev, CONTROL_QUEUE as u32);
            let (_, written) = wait(|| self.control.take_used()).expect("控制命令没有回应");
            let mut resp = vec![0u8; written as usize];
            self.mem.read(RESP, &mut resp).unwrap();
            (u32_at(&resp, 0), resp[4.min(resp.len())..].to_vec())
        }

        fn pcm(&mut self, code: u32) -> u32 {
            let mut req = code.to_le_bytes().to_vec();
            req.extend_from_slice(&0u32.to_le_bytes());
            self.command(&req, 4).0
        }

        /// 提交一段放音数据（`frames` 帧立体声），返回链头。
        fn play(&mut self, slot: u64, frames: u32) -> u16 {
            let base = DATA + slot * 0x2000;
            self.mem.write(base, &0u32.to_le_bytes()).unwrap();
            let pcm: Vec<u8> = (0..frames * 2).flat_map(|i| ((i % 300) as i16 * 100).to_le_bytes()).collect();
            self.mem.write(base + 0x10, &pcm).unwrap();
            let head = self.tx.submit(&[
                Buf { addr: base, len: 4, writable: false },
                Buf { addr: base + 0x10, len: pcm.len() as u32, writable: false },
                Buf { addr: base + 0x1ff0, len: 8, writable: true },
            ]);
            t::notify(&self.dev, TX_QUEUE as u32);
            head
        }

        fn status_of(&self, slot: u64) -> u32 {
            self.mem.read_obj::<u32>(DATA + slot * 0x2000 + 0x1ff0).unwrap()
        }
    }

    fn wait<T>(mut f: impl FnMut() -> Option<T>) -> Option<T> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(v) = f() {
                return Some(v);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        None
    }

    fn set_params(channels: u8, rate_index: u8) -> Vec<u8> {
        let mut req = Vec::new();
        for v in [code::PCM_SET_PARAMS, 0, 4 * 480 * 4, 4 * 480, 0] {
            req.extend_from_slice(&v.to_le_bytes());
        }
        req.extend_from_slice(&[channels, FORMAT_S16, rate_index, 0]);
        req
    }

    #[test]
    fn describes_one_output_stream() {
        let mut rig = Rig::new();
        assert_eq!(t::config(&rig.dev, 0, 4), 0, "没有插孔");
        assert_eq!(t::config(&rig.dev, 4, 4), 1, "一路 PCM");
        assert_eq!(t::config(&rig.dev, 8, 4), 0, "没有声道图");

        let mut req = Vec::new();
        for v in [code::PCM_INFO, 0, 1, 32] {
            req.extend_from_slice(&v.to_le_bytes());
        }
        let (status, info) = rig.command(&req, 4 + 32);
        assert_eq!(status, status::OK);
        assert_eq!(info.len(), 32);
        assert_eq!(u64::from_le_bytes(info[8..16].try_into().unwrap()), 1 << FORMAT_S16);
        let rates = u64::from_le_bytes(info[16..24].try_into().unwrap());
        assert_ne!(rates & 1 << 7, 0, "支持 48000");
        assert_ne!(rates & 1 << 6, 0, "支持 44100");
        assert_eq!(&info[24..27], &[0, 1, 2], "放音、1 到 2 声道");

        req[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(rig.command(&req, 4 + 64).0, status::BAD_MSG, "只有一路");
        assert_eq!(rig.command(&set_params(6, 7), 4).0, status::NOT_SUPP, "6 声道不支持");
        assert_eq!(rig.command(&set_params(2, 8), 4).0, status::NOT_SUPP, "64000 Hz 不支持");
        assert_eq!(rig.pcm(code::PCM_PREPARE), status::BAD_MSG, "没设参数不能准备");
        assert_eq!(rig.command(&0x0300u32.to_le_bytes(), 4).0, status::NOT_SUPP, "不认识的命令");
    }

    #[test]
    fn hands_buffers_back_only_after_the_host_has_taken_their_data() {
        let mut rig = Rig::new();
        assert_eq!(rig.command(&set_params(2, 7), 4).0, status::OK);
        assert_eq!(rig.pcm(code::PCM_PREPARE), status::OK);
        // ALSA 在开始前先把缓冲区填上。
        let first = rig.play(0, 480);
        let second = rig.play(1, 480);
        assert_eq!(rig.pcm(code::PCM_START), status::OK);
        let ring = rig.out.0.lock().unwrap().clone().expect("开始放音时把环交给主机");
        assert_eq!(ring.rate(), 48000);
        wait(|| (ring.queued() == 960).then_some(())).expect("两段数据都进了环");
        assert_eq!(rig.tx.take_used(), None, "数据还没放，不能还");

        let mut out = vec![[0.0; 2]; 480];
        assert_eq!(ring.pop(&mut out[..300]), 300);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(rig.tx.take_used(), None, "第一段只放了一部分");
        assert_eq!(out[1], [200.0 / 32768.0, 300.0 / 32768.0], "数据原样换成浮点");

        ring.pop(&mut out[..180]);
        assert_eq!(wait(|| rig.tx.take_used()), Some((first, 8)), "第一段放完就还");
        assert_eq!(rig.status_of(0), status::OK);
        assert_eq!(rig.tx.take_used(), None);

        // 暂停不退回在途的请求，释放才退回。
        assert_eq!(rig.pcm(code::PCM_STOP), status::OK);
        assert!(rig.out.0.lock().unwrap().is_none(), "暂停时主机不再取");
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(rig.tx.take_used(), None);
        assert_eq!(rig.pcm(code::PCM_RELEASE), status::OK);
        assert_eq!(wait(|| rig.tx.take_used()), Some((second, 8)));
    }

    #[test]
    fn the_tap_gets_a_copy_of_what_is_played_only_while_attached() {
        let mut rig = Rig::new();
        assert_eq!(rig.command(&set_params(2, 7), 4).0, status::OK);
        assert_eq!(rig.pcm(code::PCM_PREPARE), status::OK);
        rig.play(0, 100);
        assert_eq!(rig.pcm(code::PCM_START), status::OK);
        let ring = rig.out.0.lock().unwrap().clone().unwrap();
        wait(|| (ring.queued() == 100).then_some(())).unwrap();

        let copies = rig.tap.attach(4);
        rig.play(1, 50);
        let chunk = copies.recv_timeout(Duration::from_secs(2)).expect("接上以后收到拷贝");
        assert_eq!((chunk.rate, chunk.frames.len()), (48000, 50));
        assert_eq!(chunk.frames[1], [200.0 / 32768.0, 300.0 / 32768.0]);
        wait(|| (ring.queued() == 150).then_some(())).expect("拷贝不影响真正放的那一路");

        rig.tap.detach();
        rig.play(2, 10);
        wait(|| (ring.queued() == 160).then_some(())).unwrap();
        assert!(copies.try_recv().is_err(), "断开以后不再给");
    }

    #[test]
    fn data_before_prepare_is_refused() {
        let mut rig = Rig::new();
        let head = rig.play(0, 16);
        assert_eq!(wait(|| rig.tx.take_used()), Some((head, 8)));
        assert_eq!(rig.status_of(0), status::BAD_MSG);
    }
}
