//! virtio-blk：块设备。
//!
//! 请求在专门的工作线程里处理，vCPU 线程只负责唤醒它。数据由磁盘后端直接读进
//! （或写出）客户机内存，不经过中转缓冲区。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::queue::{Chain, Queue};
use super::{device_type, read_config_bytes, Activation, VirtioDevice, VirtioIrq};
use crate::disk::{Disk, IoBuf};
use crate::mem::GuestMemory;
use crate::wake::Wake;

const F_SEG_MAX: u64 = 1 << 2;
const F_RO: u64 = 1 << 5;
const F_BLK_SIZE: u64 = 1 << 6;
const F_FLUSH: u64 = 1 << 9;
const F_MQ: u64 = 1 << 12;
const F_DISCARD: u64 = 1 << 13;

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_GET_ID: u32 = 8;
const T_DISCARD: u32 = 11;

const S_OK: u8 = 0;
const S_IOERR: u8 = 1;
const S_UNSUPP: u8 = 2;

const SECTOR: u64 = 512;
/// 一个 DISCARD 请求最多几段、每段最多多少扇区（2 GiB）。fstrim 一次会发很大的范围。
const DISCARD_SEGS: u32 = 32;
const DISCARD_MAX_SECTORS: u32 = (2 << 30) / SECTOR as u32 - 1;
/// 让安卓按 4 KiB 对齐（扇区数）：主机打洞的单位，见 disk/file.rs 的 HOLE_ALIGN。
const DISCARD_ALIGN: u32 = 8;
/// DISCARD 的一段：起始扇区 u64、扇区数 u32、标志 u32。
const DISCARD_SEG_LEN: usize = 16;
const QUEUE_SIZE: u16 = 256;
/// 默认的请求队列数（`PEREGRINE_BLK_QUEUES` 可以改，试验用），每个队列一个工作线程。客户机把各个 CPU 分到这些队列上，几个 CPU 同时读盘时
/// 就是几个线程同时读主机文件，不用排一个队：Windows 上读一次主机文件平均要 100 微秒，
/// 单线程时 8 个 vCPU 的读请求在这里排队，开机累计读盘时间是 Mac 的 6 倍。
const QUEUES: usize = 4;
const MAX_QUEUES: usize = 16;
const QUEUE_SIZES: [u16; MAX_QUEUES] = [QUEUE_SIZE; MAX_QUEUES];

fn queue_count() -> usize {
    std::env::var("PEREGRINE_BLK_QUEUES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .map_or(QUEUES, |n| n.clamp(1, MAX_QUEUES))
}

/// 处理完一批请求后先原地等这么久再去睡。连续 IO 时下一批请求通常紧跟着就到，
/// 这样既省掉客户机的一次通知陷出，也省掉本线程的一次睡眠和唤醒。Windows ARM64 上实测
/// 40 → 200 微秒：开机时工作线程被叫醒的次数减半，陷出少 10%。
/// 环境变量 `PEREGRINE_BLK_POLL_US` 可以改（对照试验用）。
fn poll_window() -> Duration {
    static WINDOW: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *WINDOW.get_or_init(|| {
        let us = std::env::var("PEREGRINE_BLK_POLL_US").ok().and_then(|v| v.parse().ok()).unwrap_or(200);
        Duration::from_micros(us)
    })
}

/// 环境变量 `PEREGRINE_BLK_FLUSH=0`：客户机的 FLUSH 直接回成功、不让主机落盘。只给对照试验用——
/// 主机系统崩溃或断电时客户机的文件系统可能损坏——用来量刷盘在开机等场景的关键路径上占多少。
fn host_flush_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        let enabled = std::env::var("PEREGRINE_BLK_FLUSH").map_or(true, |v| v != "0");
        if !enabled {
            log::warn!("PEREGRINE_BLK_FLUSH=0：客户机的 FLUSH 不落盘（只用于对照试验，主机崩溃时数据可能损坏）");
        }
        enabled
    })
}

/// 进程里所有 virtio-blk 设备的累计耗时，用来把「客户机看到的一次读盘要多久」拆开：
/// 读写主机文件花了多少、工作线程被叫醒花了多少、发中断花了多少。常开，开销是每个请求
/// 几次读时钟。
pub mod profile {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;
    use std::time::Instant;

    pub(super) static REQUESTS: AtomicU64 = AtomicU64::new(0);
    pub(super) static IO_NANOS: AtomicU64 = AtomicU64::new(0);
    pub(super) static WAKEUPS: AtomicU64 = AtomicU64::new(0);
    pub(super) static WAKE_NANOS: AtomicU64 = AtomicU64::new(0);
    pub(super) static IRQS: AtomicU64 = AtomicU64::new(0);
    pub(super) static IRQ_NANOS: AtomicU64 = AtomicU64::new(0);
    pub(super) static WRITES: AtomicU64 = AtomicU64::new(0);
    pub(super) static WRITE_NANOS: AtomicU64 = AtomicU64::new(0);
    pub(super) static FLUSHES: AtomicU64 = AtomicU64::new(0);
    pub(super) static FLUSH_NANOS: AtomicU64 = AtomicU64::new(0);
    pub(super) static DISCARDS: AtomicU64 = AtomicU64::new(0);
    pub(super) static DISCARD_NANOS: AtomicU64 = AtomicU64::new(0);

    /// 进程内单调时钟，纳秒。0 留给「没有记录」。
    pub(super) fn now() -> u64 {
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64 + 1
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Snapshot {
        /// 处理过的请求数，和处理它们（读写主机文件）一共花的纳秒。
        pub requests: u64,
        pub io_nanos: u64,
        /// 工作线程睡着后被客户机的通知叫醒的次数，和从通知到它真的醒来一共花的纳秒。
        pub wakeups: u64,
        pub wake_nanos: u64,
        /// 发出的中断数，和发中断一共花的纳秒。
        pub irqs: u64,
        pub irq_nanos: u64,
        /// 其中写请求、FLUSH 请求各自的个数和主机侧耗时（已经算在 `requests` / `io_nanos` 里）。
        pub writes: u64,
        pub write_nanos: u64,
        pub flushes: u64,
        pub flush_nanos: u64,
        /// DISCARD 请求（安卓 TRIM 时发）的个数和打洞耗时。
        pub discards: u64,
        pub discard_nanos: u64,
    }

    pub fn snapshot() -> Snapshot {
        let load = |c: &AtomicU64| c.load(Ordering::Relaxed);
        Snapshot {
            requests: load(&REQUESTS),
            io_nanos: load(&IO_NANOS),
            wakeups: load(&WAKEUPS),
            wake_nanos: load(&WAKE_NANOS),
            irqs: load(&IRQS),
            irq_nanos: load(&IRQ_NANOS),
            writes: load(&WRITES),
            write_nanos: load(&WRITE_NANOS),
            flushes: load(&FLUSHES),
            flush_nanos: load(&FLUSH_NANOS),
            discards: load(&DISCARDS),
            discard_nanos: load(&DISCARD_NANOS),
        }
    }
}

struct Worker {
    stop: Arc<AtomicBool>,
    /// 客户机最近一次（经过 VMM 的）通知的时刻（[`profile::now`]），工作线程醒来时取走。
    /// 走门铃的通知不经过 VMM，不计时。
    notified_at: Arc<AtomicU64>,
    wake: Arc<Wake>,
    handle: JoinHandle<()>,
}

pub struct Blk {
    disk: Arc<dyn Disk>,
    config: [u8; 60],
    id: [u8; 20],
    queues: usize,
    /// 下标是队列号；驱动没启用的队列没有线程。
    workers: Vec<Option<Worker>>,
}

impl Blk {
    /// `id` 是客户机里能看到的序列号（/sys/block/vdX/serial），最多 20 字节。
    pub fn new(disk: Arc<dyn Disk>, id: &str) -> Blk {
        let mut config = [0u8; 60];
        config[0..8].copy_from_slice(&(disk.size() / SECTOR).to_le_bytes());
        // seg_max：一个请求最多带多少段数据（队列长度减去头和状态）。
        config[12..16].copy_from_slice(&(QUEUE_SIZE as u32 - 2).to_le_bytes());
        // blk_size：逻辑块大小。
        config[20..24].copy_from_slice(&(SECTOR as u32).to_le_bytes());
        // 写回缓存开着（所以客户机会发 FLUSH）。
        config[32] = 1;
        // num_queues。
        let queues = queue_count();
        config[34..36].copy_from_slice(&(queues as u16).to_le_bytes());
        let mut id_bytes = [0u8; 20];
        let n = id.len().min(20);
        id_bytes[..n].copy_from_slice(&id.as_bytes()[..n]);
        if !disk.read_only() {
            config[36..40].copy_from_slice(&DISCARD_MAX_SECTORS.to_le_bytes());
            config[40..44].copy_from_slice(&DISCARD_SEGS.to_le_bytes());
            config[44..48].copy_from_slice(&DISCARD_ALIGN.to_le_bytes());
        }
        Blk { disk, config, id: id_bytes, queues, workers: Vec::new() }
    }
}

impl VirtioDevice for Blk {
    fn device_type(&self) -> u32 {
        device_type::BLOCK
    }

    fn features(&self) -> u64 {
        F_SEG_MAX | F_BLK_SIZE | F_FLUSH | F_MQ | if self.disk.read_only() { F_RO } else { F_DISCARD }
    }

    fn queue_sizes(&self) -> &[u16] {
        &QUEUE_SIZES[..self.queues]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        read_config_bytes(&self.config, offset, data);
    }

    fn activate(&mut self, a: Activation) {
        self.reset();
        for (index, queue) in a.queues.into_iter().enumerate() {
            if !queue.ready() {
                // 驱动只用前几个队列（比如客户机的 CPU 比队列少）。
                self.workers.push(None);
                continue;
            }
            let wake = match Wake::new() {
                Ok(wake) => Arc::new(wake),
                Err(e) => {
                    log::error!("virtio-blk: 创建第 {index} 个队列的唤醒信号失败: {e}");
                    self.workers.push(None);
                    continue;
                }
            };
            let stop = Arc::new(AtomicBool::new(false));
            let notified_at = Arc::new(AtomicU64::new(0));
            let (disk, id, mem, irq) = (self.disk.clone(), self.id, a.mem.clone(), a.irq.clone());
            let (flag, notified, signal) = (stop.clone(), notified_at.clone(), wake.clone());
            let spawned = thread::Builder::new()
                .name(format!("virtio-blk-{index}"))
                .spawn(move || {
                    super::prefer_performance_for_io_thread();
                    signal.bind_current_thread();
                    run(&*disk, &mem, index as u16, queue, &irq, &flag, &notified, &signal, &id)
                });
            match spawned {
                Ok(handle) => self.workers.push(Some(Worker { stop, notified_at, wake, handle })),
                Err(e) => {
                    log::error!("virtio-blk: 启动第 {index} 个队列的工作线程失败: {e}");
                    self.workers.push(None);
                }
            }
        }
    }

    #[inline]
    fn notify(&mut self, queue: u16) {
        if let Some(Some(w)) = self.workers.get(queue as usize) {
            w.notified_at.store(profile::now(), Ordering::Relaxed);
            w.wake.signal();
        }
    }

    fn queue_wake(&self, queue: u16) -> Option<Arc<Wake>> {
        Some(self.workers.get(queue as usize)?.as_ref()?.wake.clone())
    }

    fn reset(&mut self) {
        // 先让所有线程都停下再逐个等，免得一个个串着等。
        for w in self.workers.iter().flatten() {
            w.stop.store(true, Ordering::SeqCst);
            w.wake.signal();
        }
        for w in self.workers.drain(..).flatten() {
            let _ = w.handle.join();
        }
    }
}

impl Drop for Blk {
    fn drop(&mut self) {
        self.reset();
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    disk: &dyn Disk,
    mem: &GuestMemory,
    index: u16,
    mut queue: Queue,
    irq: &VirtioIrq,
    stop: &AtomicBool,
    notified_at: &AtomicU64,
    wake: &Wake,
    id: &[u8; 20],
) {
    let mut chain = Chain::default();
    let mut scratch = Scratch::default();
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let _ = queue.disable_notify(mem);
        let mut busy = false;
        loop {
            match queue.pop(mem, &mut chain) {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    // 驱动给了非法的描述符链，这个设备没法继续可靠工作了。
                    log::error!("virtio-blk: {e}，设备停止服务");
                    return;
                }
            }
            let started = profile::now();
            let written = handle(disk, mem, &chain, &mut scratch, id);
            profile::REQUESTS.fetch_add(1, Ordering::Relaxed);
            profile::IO_NANOS.fetch_add(profile::now() - started, Ordering::Relaxed);
            if queue.push_used(mem, chain.head, written).is_err() {
                log::error!("virtio-blk: used ring 地址非法，设备停止服务");
                return;
            }
            // 每完成一个请求就让客户机决定要不要中断（EVENT_IDX 下它自己会合并）。
            if queue.needs_interrupt(mem).unwrap_or(true) {
                let started = profile::now();
                irq.signal_used(index);
                profile::IRQS.fetch_add(1, Ordering::Relaxed);
                profile::IRQ_NANOS.fetch_add(profile::now() - started, Ordering::Relaxed);
            }
            busy = true;
        }
        if busy {
            let deadline = Instant::now() + poll_window();
            let mut more = false;
            while !more && Instant::now() < deadline {
                std::hint::spin_loop();
                more = queue.has_pending(mem).unwrap_or(false);
            }
            if more {
                continue;
            }
        }
        if queue.enable_notify(mem).unwrap_or(false) {
            continue;
        }
        wake.wait();
        let at = notified_at.swap(0, Ordering::Relaxed);
        if at != 0 {
            profile::WAKEUPS.fetch_add(1, Ordering::Relaxed);
            profile::WAKE_NANOS.fetch_add(profile::now().saturating_sub(at), Ordering::Relaxed);
        }
    }
}

#[derive(Default)]
struct Scratch {
    /// 驱动给设备的数据段（写请求的内容）。
    out: Vec<(u64, usize)>,
    /// 设备可写的数据段（读请求的落点），不含最后的状态字节。
    inn: Vec<(u64, usize)>,
    iov: Vec<IoBuf>,
    /// DISCARD 请求的段表。
    segs: Vec<u8>,
}

/// 处理一个请求，返回写进可写缓冲区的字节数（含状态字节）。
fn handle(disk: &dyn Disk, mem: &GuestMemory, chain: &Chain, s: &mut Scratch, id: &[u8; 20]) -> u32 {
    s.out.clear();
    s.inn.clear();
    let mut header = [0u8; 16];
    let mut need = header.len();
    for b in chain.readable() {
        let (mut addr, mut len) = (b.addr, b.len as usize);
        if need > 0 {
            let n = need.min(len);
            let at = header.len() - need;
            if mem.read(addr, &mut header[at..at + n]).is_err() {
                return 0;
            }
            need -= n;
            addr += n as u64;
            len -= n;
        }
        if len > 0 {
            s.out.push((addr, len));
        }
    }
    for b in chain.writable() {
        if b.len > 0 {
            s.inn.push((b.addr, b.len as usize));
        }
    }
    // 状态字节是最后一个可写字节；没有它就没法回报结果。
    let Some(last) = s.inn.last_mut() else { return 0 };
    let status_addr = last.0 + last.1 as u64 - 1;
    last.1 -= 1;
    if last.1 == 0 {
        s.inn.pop();
    }

    let (status, data_written) = if need > 0 {
        (S_IOERR, 0)
    } else {
        let kind = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let sector = u64::from_le_bytes(header[8..16].try_into().unwrap());
        match kind {
            T_IN => match transfer(disk, mem, sector, &s.inn, &mut s.iov, false) {
                Ok(n) => (S_OK, n),
                Err(()) => (S_IOERR, 0),
            },
            T_OUT if disk.read_only() => (S_IOERR, 0),
            T_OUT => {
                let started = profile::now();
                let result = transfer(disk, mem, sector, &s.out, &mut s.iov, true);
                profile::WRITES.fetch_add(1, Ordering::Relaxed);
                profile::WRITE_NANOS.fetch_add(profile::now() - started, Ordering::Relaxed);
                match result {
                    Ok(_) => (S_OK, 0),
                    Err(()) => (S_IOERR, 0),
                }
            }
            T_FLUSH => {
                let started = profile::now();
                let result = if host_flush_enabled() { disk.flush() } else { Ok(()) };
                profile::FLUSHES.fetch_add(1, Ordering::Relaxed);
                profile::FLUSH_NANOS.fetch_add(profile::now() - started, Ordering::Relaxed);
                match result {
                    Ok(()) => (S_OK, 0),
                    Err(e) => {
                        log::warn!("virtio-blk: flush 失败: {e}");
                        (S_IOERR, 0)
                    }
                }
            }
            T_DISCARD if disk.read_only() => (S_UNSUPP, 0),
            T_DISCARD => (discard(disk, mem, &s.out, &mut s.segs), 0),
            T_GET_ID => match s.inn.first() {
                Some(&(addr, len)) => {
                    let n = len.min(id.len());
                    match mem.write(addr, &id[..n]) {
                        Ok(()) => (S_OK, n),
                        Err(_) => (S_IOERR, 0),
                    }
                }
                None => (S_IOERR, 0),
            },
            _ => (S_UNSUPP, 0),
        }
    };
    if mem.write_obj(status_addr, status).is_err() {
        return 0;
    }
    data_written as u32 + 1
}

/// DISCARD：把驱动给的段表读出来，逐段交给磁盘后端还空间。
fn discard(disk: &dyn Disk, mem: &GuestMemory, out: &[(u64, usize)], segs: &mut Vec<u8>) -> u8 {
    let total: usize = out.iter().map(|&(_, len)| len).sum();
    if total == 0 || !total.is_multiple_of(DISCARD_SEG_LEN) || total / DISCARD_SEG_LEN > DISCARD_SEGS as usize {
        return S_IOERR;
    }
    segs.clear();
    segs.resize(total, 0);
    let mut at = 0;
    for &(addr, len) in out {
        if mem.read(addr, &mut segs[at..at + len]).is_err() {
            return S_IOERR;
        }
        at += len;
    }
    let started = profile::now();
    for seg in segs.as_chunks::<DISCARD_SEG_LEN>().0 {
        let sector = u64::from_le_bytes(seg[0..8].try_into().unwrap());
        let count = u32::from_le_bytes(seg[8..12].try_into().unwrap());
        let flags = u32::from_le_bytes(seg[12..16].try_into().unwrap());
        // DISCARD 的标志位只有 WRITE_ZEROES 才用（unmap），这里必须是 0。
        if flags != 0 || count > DISCARD_MAX_SECTORS {
            return S_UNSUPP;
        }
        let Some(offset) = sector.checked_mul(SECTOR) else { return S_IOERR };
        let len = count as u64 * SECTOR;
        if offset.checked_add(len).is_none_or(|end| end > disk.size()) {
            return S_IOERR;
        }
        if let Err(e) = disk.discard(offset, len) {
            log::warn!("virtio-blk: 回收扇区 {sector} 起 {count} 个失败: {e}");
            return S_IOERR;
        }
    }
    profile::DISCARDS.fetch_add(1, Ordering::Relaxed);
    profile::DISCARD_NANOS.fetch_add(profile::now() - started, Ordering::Relaxed);
    S_OK
}

fn transfer(
    disk: &dyn Disk,
    mem: &GuestMemory,
    sector: u64,
    segs: &[(u64, usize)],
    iov: &mut Vec<IoBuf>,
    write: bool,
) -> Result<usize, ()> {
    iov.clear();
    let mut total = 0usize;
    for &(addr, len) in segs {
        let ptr = mem.ptr(addr, len).map_err(|_| ())?;
        total += len;
        // 客户机的一个请求常常是一串挨着的页：并成一段，主机少做几段拷贝（Windows 上没有
        // preadv，每一段都是一次系统调用）。
        if let Some(last) = iov.last_mut() {
            if last.ptr.wrapping_add(last.len) == ptr {
                last.len += len;
                continue;
            }
        }
        iov.push(IoBuf { ptr, len });
    }
    let offset = sector.checked_mul(SECTOR).ok_or(())?;
    let end = offset.checked_add(total as u64).ok_or(())?;
    if total as u64 % SECTOR != 0 || end > disk.size() {
        return Err(());
    }
    // 缓冲区刚刚逐段校验过，都落在客户机内存里。
    let result = unsafe {
        if write {
            disk.write_at(offset, iov)
        } else {
            disk.read_at(offset, iov)
        }
    };
    result.map(|()| total).map_err(|e| {
        log::warn!("virtio-blk: {} 扇区 {sector} 失败: {e}", if write { "写" } else { "读" });
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::FileDisk;
    use crate::irq::testing::RecordingSink;
    use crate::virtio::mmio::{testing as t, VirtioMmio};
    use crate::virtio::queue::testing::Driver;
    use crate::virtio::queue::Buf;
    use std::io::{Read, Seek, SeekFrom, Write};

    struct TempFile(std::path::PathBuf);
    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn temp_image(tag: &str, len: usize) -> TempFile {
        let path = std::env::temp_dir().join(format!("peregrine-blk-{tag}-{}.img", std::process::id()));
        let data: Vec<u8> = (0..len).map(|i| (i / 512 + i % 251) as u8).collect();
        std::fs::File::create(&path).unwrap().write_all(&data).unwrap();
        TempFile(path)
    }

    fn wait_used(drv: &mut Driver) -> (u16, u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(u) = drv.take_used() {
                return u;
            }
            assert!(Instant::now() < deadline, "请求超时没有完成");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn header(mem: &GuestMemory, addr: u64, kind: u32, sector: u64) -> Buf {
        mem.write_obj(addr, kind).unwrap();
        mem.write_obj(addr + 4, 0u32).unwrap();
        mem.write_obj(addr + 8, sector).unwrap();
        Buf { addr, len: 16, writable: false }
    }

    #[test]
    fn reads_writes_and_reports_errors() {
        let image = temp_image("rw", 64 * 512);
        let mem = GuestMemory::new(0x4000_0000, 1 << 20).unwrap();
        let sink = Arc::new(RecordingSink::default());
        let disk = Arc::new(FileDisk::open(&image.0, false).unwrap());
        let dev = VirtioMmio::new(Box::new(Blk::new(disk, "PEREGRINE-TEST")), mem.clone(), sink.line(50));
        let mut drv = Driver::new(&mem, 0x4000_0000, 16);
        t::init(&dev, &[&drv], 0);
        assert_eq!(t::config(&dev, 0, 8), 64, "容量以 512 字节扇区计");

        let (hdr, data, status) = (0x4001_0000u64, 0x4002_0000u64, 0x4003_0000u64);
        let status_buf = Buf { addr: status, len: 1, writable: true };

        // 读：扇区 2 起的 1024 字节，分成两段缓冲区。
        mem.write_obj(status, 0xffu8).unwrap();
        let h = drv.submit(&[
            header(&mem, hdr, T_IN, 2),
            Buf { addr: data, len: 512, writable: true },
            Buf { addr: data + 0x1000, len: 512, writable: true },
            status_buf,
        ]);
        t::notify(&dev, 0);
        assert_eq!(wait_used(&mut drv), (h, 1025));
        assert_eq!(mem.read_obj::<u8>(status).unwrap(), S_OK);
        let mut got = vec![0u8; 512];
        mem.read(data + 0x1000, &mut got).unwrap();
        let want: Vec<u8> = (3 * 512..4 * 512).map(|i| (i / 512 + i % 251) as u8).collect();
        assert_eq!(got, want);
        assert!(sink.level(50), "完成后应拉高中断线");

        // 写：把扇区 5 写成 0xA5，再直接读文件核对。
        mem.fill(data, 512, 0xa5).unwrap();
        let h = drv.submit(&[header(&mem, hdr, T_OUT, 5), Buf { addr: data, len: 512, writable: false }, status_buf]);
        t::notify(&dev, 0);
        assert_eq!(wait_used(&mut drv), (h, 1));
        assert_eq!(mem.read_obj::<u8>(status).unwrap(), S_OK);
        let mut file = std::fs::File::open(&image.0).unwrap();
        file.seek(SeekFrom::Start(5 * 512)).unwrap();
        let mut on_disk = [0u8; 512];
        file.read_exact(&mut on_disk).unwrap();
        assert_eq!(on_disk, [0xa5; 512]);

        // 序列号。
        let h = drv.submit(&[header(&mem, hdr, T_GET_ID, 0), Buf { addr: data, len: 20, writable: true }, status_buf]);
        t::notify(&dev, 0);
        assert_eq!(wait_used(&mut drv), (h, 21));
        let mut serial = [0u8; 14];
        mem.read(data, &mut serial).unwrap();
        assert_eq!(&serial, b"PEREGRINE-TEST");

        // 越界读必须报错而不是读到文件外面。
        let h = drv.submit(&[header(&mem, hdr, T_IN, 64), Buf { addr: data, len: 512, writable: true }, status_buf]);
        t::notify(&dev, 0);
        assert_eq!(wait_used(&mut drv), (h, 1));
        assert_eq!(mem.read_obj::<u8>(status).unwrap(), S_IOERR);

        // 不认识的请求类型。
        let h = drv.submit(&[header(&mem, hdr, 0x7777, 0), status_buf]);
        t::notify(&dev, 0);
        assert_eq!(wait_used(&mut drv), (h, 1));
        assert_eq!(mem.read_obj::<u8>(status).unwrap(), S_UNSUPP);
    }

    #[test]
    fn read_only_disk_rejects_writes() {
        let image = temp_image("ro", 8 * 512);
        let mem = GuestMemory::new(0x4000_0000, 1 << 20).unwrap();
        let sink = Arc::new(RecordingSink::default());
        let disk = Arc::new(FileDisk::open(&image.0, true).unwrap());
        let dev = VirtioMmio::new(Box::new(Blk::new(disk, "ro")), mem.clone(), sink.line(51));
        let mut drv = Driver::new(&mem, 0x4000_0000, 16);
        let accepted = t::init(&dev, &[&drv], F_RO);
        assert_ne!(accepted & F_RO, 0, "只读盘必须向驱动声明 RO");

        mem.fill(0x4002_0000, 512, 0x11).unwrap();
        let h = drv.submit(&[
            header(&mem, 0x4001_0000, T_OUT, 0),
            Buf { addr: 0x4002_0000, len: 512, writable: false },
            Buf { addr: 0x4003_0000, len: 1, writable: true },
        ]);
        t::notify(&dev, 0);
        assert_eq!(wait_used(&mut drv), (h, 1));
        assert_eq!(mem.read_obj::<u8>(0x4003_0000).unwrap(), S_IOERR);

        // 只读盘不声明 DISCARD，来了也不做。
        assert_eq!(accepted & F_DISCARD, 0);
        mem.write(0x4002_0000, &discard_seg(0, 8, 0)).unwrap();
        let h = drv.submit(&[
            header(&mem, 0x4001_0000, T_DISCARD, 0),
            Buf { addr: 0x4002_0000, len: 16, writable: false },
            Buf { addr: 0x4003_0000, len: 1, writable: true },
        ]);
        t::notify(&dev, 0);
        assert_eq!(wait_used(&mut drv), (h, 1));
        assert_eq!(mem.read_obj::<u8>(0x4003_0000).unwrap(), S_UNSUPP);
    }

    fn discard_seg(sector: u64, count: u32, flags: u32) -> [u8; 16] {
        let mut seg = [0u8; 16];
        seg[0..8].copy_from_slice(&sector.to_le_bytes());
        seg[8..12].copy_from_slice(&count.to_le_bytes());
        seg[12..16].copy_from_slice(&flags.to_le_bytes());
        seg
    }

    /// 文件实际占的磁盘空间（字节）。
    #[cfg(unix)]
    fn allocated(path: &std::path::Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).unwrap().blocks() * 512
    }

    #[test]
    fn discard_gives_whole_blocks_back_and_keeps_the_rest() {
        // 1 MiB 的盘，内容全是非零（真的占着空间）。
        let image = temp_image("discard", 1 << 20);
        let mem = GuestMemory::new(0x4000_0000, 1 << 20).unwrap();
        let sink = Arc::new(RecordingSink::default());
        let disk = Arc::new(FileDisk::open(&image.0, false).unwrap());
        let dev = VirtioMmio::new(Box::new(Blk::new(disk, "discard")), mem.clone(), sink.line(52));
        let mut drv = Driver::new(&mem, 0x4000_0000, 16);
        let accepted = t::init(&dev, &[&drv], F_DISCARD);
        assert_ne!(accepted & F_DISCARD, 0, "可写盘声明 DISCARD");
        assert_eq!(t::config(&dev, 40, 4), DISCARD_SEGS as u64);
        assert_eq!(t::config(&dev, 44, 4), DISCARD_ALIGN as u64, "按 4 KiB 对齐");
        #[cfg(unix)]
        let before = allocated(&image.0);

        let (hdr, segs, status) = (0x4001_0000u64, 0x4002_0000u64, 0x4003_0000u64);
        let status_buf = Buf { addr: status, len: 1, writable: true };
        let submit = |drv: &mut Driver, list: &[[u8; 16]]| {
            let bytes: Vec<u8> = list.concat();
            mem.write(segs, &bytes).unwrap();
            mem.write_obj(status, 0xffu8).unwrap();
            let h = drv.submit(&[
                header(&mem, hdr, T_DISCARD, 0),
                Buf { addr: segs, len: bytes.len() as u32, writable: false },
                status_buf,
            ]);
            t::notify(&dev, 0);
            assert_eq!(wait_used(drv), (h, 1));
            mem.read_obj::<u8>(status).unwrap()
        };

        // 两段：扇区 1..1025（头尾都没按 4 KiB 对齐，中间整块的 504 KiB 还掉），和扇区 1536 起的 256 KiB。
        assert_eq!(submit(&mut drv, &[discard_seg(1, 1024, 0), discard_seg(1536, 512, 0)]), S_OK);
        let mut file = std::fs::File::open(&image.0).unwrap();
        let mut on_disk = vec![0u8; 1 << 20];
        file.read_exact(&mut on_disk).unwrap();
        let want = |i: usize| (i / 512 + i % 251) as u8;
        // 不满一块的头（扇区 1..8）和尾（扇区 1024）原样留着。
        assert!((512..4096).all(|i| on_disk[i] == want(i)), "头上不满一块的留着");
        assert!((1024 * 512..1025 * 512).all(|i| on_disk[i] == want(i)), "尾上不满一块的留着");
        // 整块的在 macOS 上打成了洞、读回零；别的系统不打洞（DISCARD 之后读到什么规范没规定）。
        #[cfg(target_os = "macos")]
        {
            assert!((4096..1024 * 512).all(|i| on_disk[i] == 0), "整块的读回零");
            assert!((1536 * 512..2048 * 512).all(|i| on_disk[i] == 0));
            let freed = before - allocated(&image.0);
            assert!(freed >= (504 + 256) << 10, "APFS 上空间真的还掉了：{freed} 字节");
        }

        // 标志位非零（那是 WRITE_ZEROES 的）、越界、段表长度不对。
        assert_eq!(submit(&mut drv, &[discard_seg(0, 8, 1)]), S_UNSUPP);
        assert_eq!(submit(&mut drv, &[discard_seg(2040, 16, 0)]), S_IOERR);
        assert_eq!(submit(&mut drv, &[[0u8; 16]; DISCARD_SEGS as usize + 1]), S_IOERR);
    }
}
