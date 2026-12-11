//! virtio-net：网卡。
//!
//! 设备只管 virtqueue 和 virtio-net 头，以太网帧交给 [`NetBackend`]（比如用户态 NAT，
//! 见 [`crate::net`]）。所有的活都在一个网络线程里干：它既搬两个方向的帧，也驱动后端
//! 自己的事件循环；vCPU 线程只在客户机发通知时拍醒它。
//!
//! 性能上的几个决定：
//!
//! - **大 MTU**：通过 `VIRTIO_NET_F_MTU` 让客户机把 MTU 设成后端给的值（NAT 默认 65520），
//!   搬大块数据时每个包几十 KB，包数、中断和通知都按比例减少。
//! - **校验和卸载**：`CSUM` / `GUEST_CSUM` 都协商，虚拟链路不会出错，两边都不必算 TCP 校验和。
//! - **通知抑制**：线程醒着的时候关掉客户机的发包通知，自己看队列；忙的时候先原地轮询一小会儿
//!   再睡。大流量时客户机几乎不用陷出来通知我们。
//! - **没有 `MRG_RXBUF`**：见下面 [`features`](VirtioDevice::features) 处的说明。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::queue::{Chain, Queue, QueueError};
use super::{device_type, read_config_bytes, Activation, VirtioDevice, VirtioIrq};
use crate::mem::GuestMemory;

const F_CSUM: u64 = 1 << 0;
const F_GUEST_CSUM: u64 = 1 << 1;
const F_MTU: u64 = 1 << 3;
const F_MAC: u64 = 1 << 5;
const F_STATUS: u64 = 1 << 16;

/// virtio 1.x 下 virtio-net 头固定 12 字节（含 `num_buffers`）。
const HDR_LEN: usize = 12;
const HDR_F_NEEDS_CSUM: u8 = 1;
const GSO_NONE: u8 = 0;
const S_LINK_UP: u16 = 1;

const RX: usize = 0;
const TX: usize = 1;
const QUEUE_SIZE: u16 = 256;

const ETH_HLEN: usize = 14;
/// 以太网头 + 最大的 IP 包。
const MAX_FRAME: usize = ETH_HLEN + 65535;

/// 一轮最多从客户机取这么多帧就先去照顾另一个方向，免得单向大流量把对向饿死。
const TX_BATCH: usize = 64;

/// 干完活之后原地轮询这么久再睡（只在事件很密的时候才这样做，见 [`run`]）。
const POLL_WINDOW: Duration = Duration::from_micros(50);

/// 传输层校验和还没算完的帧（对应 virtio-net 头的 `NEEDS_CSUM`）：校验和字段里只有
/// 伪首部的和，从 `start` 到帧尾求和、取反后写到 `start + offset` 才是完整的校验和。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartialCsum {
    /// 传输层头在帧里的偏移。
    pub start: u16,
    /// 校验和字段相对 `start` 的偏移。
    pub offset: u16,
}

/// 客户机发出的一帧。
pub struct TxFrame<'a> {
    /// 以太网帧，不含 virtio-net 头。
    pub data: &'a [u8],
    pub csum: Option<PartialCsum>,
}

/// 要交给客户机的一帧。
pub struct RxFrame<'a> {
    /// 以太网帧，不含 virtio-net 头。可写是因为驱动没协商 `GUEST_CSUM` 时设备要就地补完校验和。
    pub data: &'a mut [u8],
    pub csum: Option<PartialCsum>,
}

/// 可以在任意线程调用的唤醒器：调用后，阻塞在 [`NetBackend::poll`] 里的线程尽快返回。
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// 网卡后端：以太网帧的另一头。与 virtio 传输层无关，也可以脱离设备单独驱动（测试就是这么做的）。
///
/// 除 [`waker`](Self::waker) 返回的唤醒器外，所有方法都只在网络线程上调用。
pub trait NetBackend: Send + 'static {
    /// 客户机该用的 MTU（IP 包的最大长度）。
    fn mtu(&self) -> u16;

    fn waker(&self) -> Wake;

    /// 客户机发出了一帧。必须很快返回，不能阻塞。
    fn send(&mut self, frame: TxFrame<'_>);

    /// 处理后端自己的事件（主机套接字、定时器）。`block` 为真且没有立刻能做的事时，
    /// 睡到有事件、定时器到期或被唤醒为止。
    fn poll(&mut self, block: bool);

    /// 下一个要交给客户机的帧；没有则返回 `None`。在 [`recv_done`](Self::recv_done)
    /// 之前重复调用返回同一帧。
    fn recv(&mut self) -> Option<RxFrame<'_>>;

    /// [`recv`](Self::recv) 返回的那一帧已经送达（或被丢弃），换下一帧。
    fn recv_done(&mut self);

    /// 客户机复位了网卡：它那边的连接状态全没了，后端也应丢掉。
    fn reset(&mut self) {}
}

/// 「没插网线」的后端：客户机发来的帧丢掉，也永远没有帧给它。见 [`Net::unplugged`]。
struct Unplugged {
    woken: Arc<(Mutex<bool>, Condvar)>,
}

impl NetBackend for Unplugged {
    fn mtu(&self) -> u16 {
        1500
    }

    fn waker(&self) -> Wake {
        let woken = self.woken.clone();
        Arc::new(move || {
            *woken.0.lock().unwrap() = true;
            woken.1.notify_all();
        })
    }

    fn send(&mut self, _frame: TxFrame<'_>) {}

    fn poll(&mut self, block: bool) {
        let mut woken = self.woken.0.lock().unwrap();
        while block && !*woken {
            woken = self.woken.1.wait(woken).unwrap();
        }
        *woken = false;
    }

    fn recv(&mut self) -> Option<RxFrame<'_>> {
        None
    }

    fn recv_done(&mut self) {}
}

struct Worker {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

pub struct Net {
    /// 网络线程运行期间一直攥着这把锁；设备自己只在线程停下之后才碰后端。
    backend: Arc<Mutex<Box<dyn NetBackend>>>,
    wake: Wake,
    /// 网络线程准备睡下时置位。没置位说明它醒着、自己会看队列，通知就不必再发一次系统调用去唤醒。
    sleeping: Arc<AtomicBool>,
    /// 客户机发来的队列通知的次数（每次都是一次陷出），只用于调试日志。
    notifies: Arc<AtomicU64>,
    config: [u8; 12],
    worker: Option<Worker>,
}

impl Net {
    /// `mac` 是客户机网卡的 MAC 地址。
    pub fn new(backend: Box<dyn NetBackend>, mac: [u8; 6]) -> Net {
        let mut config = [0u8; 12];
        config[0..6].copy_from_slice(&mac);
        config[6..8].copy_from_slice(&S_LINK_UP.to_le_bytes());
        // max_virtqueue_pairs：只有一对队列。
        config[8..10].copy_from_slice(&1u16.to_le_bytes());
        config[10..12].copy_from_slice(&backend.mtu().to_le_bytes());
        let wake = backend.waker();
        Net {
            backend: Arc::new(Mutex::new(backend)),
            wake,
            sleeping: Arc::new(AtomicBool::new(false)),
            notifies: Arc::new(AtomicU64::new(0)),
            config,
            worker: None,
        }
    }

    /// 一块没插网线的网卡：客户机里能看到它，但链路是断的，没有任何流量。
    ///
    /// 用来占位。Linux 按发现顺序给网卡起名（eth0、eth1……），而有的系统按名字分配用途
    /// （安卓的 Cuttlefish 镜像把 eth0 留给移动数据、eth2 给 Wi-Fi），想让真正的网卡落到
    /// 某个名字上，前面就得有这么几块。
    pub fn unplugged(mac: [u8; 6]) -> Net {
        let mut net = Net::new(Box::new(Unplugged { woken: Arc::new((Mutex::new(false), Condvar::new())) }), mac);
        net.config[6..8].copy_from_slice(&0u16.to_le_bytes());
        net
    }

    fn stop_worker(&mut self) -> bool {
        let Some(w) = self.worker.take() else { return false };
        w.stop.store(true, Ordering::SeqCst);
        (self.wake)();
        let _ = w.handle.join();
        true
    }
}

impl VirtioDevice for Net {
    fn device_type(&self) -> u32 {
        device_type::NET
    }

    fn features(&self) -> u64 {
        // 不提供 MRG_RXBUF：它要求一个帧占用的多个缓冲区在 used ring 里一次性出现
        // （驱动看到第一个就按 num_buffers 去取其余的，取不到就丢包），而 `Queue::push_used`
        // 每次都会推进 used 下标，做不到原子发布。不协商它时，驱动因为 MTU 大于 1500
        // 会给每个接收缓冲区配一整串页（Linux 的 big packets 模式），一帧只占一条链，
        // 对几十 KB 的大帧来说反而每帧只要一次取链、一次归还。
        F_CSUM | F_GUEST_CSUM | F_MTU | F_MAC | F_STATUS
    }

    fn queue_sizes(&self) -> &[u16] {
        // 接收（设备 → 客户机）、发送。
        &[QUEUE_SIZE, QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        read_config_bytes(&self.config, offset, data);
    }

    fn activate(&mut self, mut a: Activation) {
        self.reset();
        let tx = a.queues.remove(TX);
        let rx = a.queues.remove(RX);
        let guest_csum = a.features & F_GUEST_CSUM != 0;
        let stop = Arc::new(AtomicBool::new(false));
        let (flag, sleeping, backend) = (stop.clone(), self.sleeping.clone(), self.backend.clone());
        let notifies = self.notifies.clone();
        let spawned = thread::Builder::new().name("virtio-net".into()).spawn(move || {
            super::prefer_performance_for_io_thread();
            let mut backend = backend.lock().unwrap_or_else(|e| e.into_inner());
            let mut io = Io::new(a.mem, a.irq, guest_csum, notifies);
            if let Err(e) = run(&mut **backend, &mut io, rx, tx, &flag, &sleeping) {
                // 驱动给了非法的描述符链或环地址，这个设备没法继续可靠工作了。
                log::error!("virtio-net: {e}，设备停止服务");
            }
        });
        match spawned {
            Ok(handle) => self.worker = Some(Worker { stop, handle }),
            Err(e) => log::error!("virtio-net: 启动网络线程失败: {e}"),
        }
    }

    #[inline]
    fn notify(&mut self, _queue: u16) {
        self.notifies.fetch_add(1, Ordering::Relaxed);
        if self.sleeping.load(Ordering::SeqCst) {
            (self.wake)();
        }
    }

    fn reset(&mut self) {
        if self.stop_worker() {
            self.backend.lock().unwrap_or_else(|e| e.into_inner()).reset();
        }
    }
}

impl Drop for Net {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

/// 网络线程的主循环。
fn run(
    backend: &mut dyn NetBackend,
    io: &mut Io,
    mut rx: Queue,
    mut tx: Queue,
    stop: &AtomicBool,
    sleeping: &AtomicBool,
) -> Result<(), QueueError> {
    // 线程醒着的时候不需要客户机通知：发送队列每一轮都会看，接收缓冲区只有用光了才关心。
    tx.disable_notify(&io.mem)?;
    rx.disable_notify(&io.mem)?;
    let mut last_work = Instant::now();
    // 是否值得在睡前原地轮询。只有上一觉很短（事件很密）时才是：那时客户机的下一个包
    // 多半转眼就到，轮询能省掉它的一次通知陷出和我们的一次睡眠唤醒；流量稀疏时轮询只是白烧 CPU。
    let mut spin = false;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let sent = io.drain_tx(&mut tx, backend)?;
        backend.poll(false);
        let (delivered, starved) = io.fill_rx(&mut rx, backend)?;
        if sent > 0 || delivered > 0 {
            last_work = Instant::now();
            continue;
        }
        if spin && last_work.elapsed() < POLL_WINDOW {
            std::hint::spin_loop();
            continue;
        }

        io.report();
        // 睡前打开通知并复查，避免错过刚好在这期间到的请求。
        sleeping.store(true, Ordering::SeqCst);
        let mut pending = tx.enable_notify(&io.mem)?;
        if starved {
            // 有帧等着但客户机没给接收缓冲区了：这时才需要它补充缓冲区后通知我们。
            pending |= rx.enable_notify(&io.mem)?;
        }
        let slept = Instant::now();
        if !pending && !stop.load(Ordering::SeqCst) {
            backend.poll(true);
        }
        sleeping.store(false, Ordering::SeqCst);
        tx.disable_notify(&io.mem)?;
        rx.disable_notify(&io.mem)?;
        spin = slept.elapsed() < POLL_WINDOW;
        last_work = Instant::now();
    }
}

/// 网络线程搬帧用的状态，缓冲区都是反复使用的。
struct Io {
    mem: GuestMemory,
    irq: VirtioIrq,
    guest_csum: bool,
    chain: Chain,
    /// 客户机发出的帧先拼到这里（后端要一段连续的内存）。
    frame: Box<[u8]>,
    /// 已经从接收队列取出、还没用上的一条链。
    rx_chain: Chain,
    have_rx_chain: bool,
    stats: Stats,
    reported: (Instant, Stats),
    notifies: Arc<AtomicU64>,
}

/// 累计的收发计数，只用于调试日志。
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Stats {
    /// 客户机发出的帧数，和为此给它的中断数。
    tx_frames: u64,
    tx_irqs: u64,
    /// 交给客户机的帧数，和为此给它的中断数。
    rx_frames: u64,
    rx_irqs: u64,
    dropped: u64,
}

impl Io {
    fn new(mem: GuestMemory, irq: VirtioIrq, guest_csum: bool, notifies: Arc<AtomicU64>) -> Io {
        Io {
            mem,
            irq,
            guest_csum,
            chain: Chain::default(),
            frame: vec![0u8; MAX_FRAME].into_boxed_slice(),
            rx_chain: Chain::default(),
            have_rx_chain: false,
            stats: Stats::default(),
            reported: (Instant::now(), Stats::default()),
            notifies,
        }
    }

    /// 闲下来的时候顺手在调试日志里记一笔流量（最多每秒一次）。
    fn report(&mut self) {
        if !log::log_enabled!(log::Level::Debug) || self.stats == self.reported.1 || self.reported.0.elapsed() < Duration::from_secs(1) {
            return;
        }
        let s = self.stats;
        log::debug!(
            "virtio-net: 客户机累计发出 {} 帧（为此给它中断 {} 次）、收到 {} 帧（中断 {} 次），它通知了我们 {} 次，丢弃 {} 帧",
            s.tx_frames,
            s.tx_irqs,
            s.rx_frames,
            s.rx_irqs,
            self.notifies.load(Ordering::Relaxed),
            s.dropped
        );
        self.reported = (Instant::now(), s);
    }

    /// 客户机 → 后端。返回处理的帧数。
    fn drain_tx(&mut self, tx: &mut Queue, backend: &mut dyn NetBackend) -> Result<usize, QueueError> {
        let mut count = 0;
        while count < TX_BATCH && tx.pop(&self.mem, &mut self.chain)? {
            count += 1;
            // virtio-net 头在前，帧在后，两者都可能跨多段缓冲区。
            let mut hdr = [0u8; HDR_LEN];
            let (mut hdr_len, mut len, mut ok) = (0usize, 0usize, true);
            for b in self.chain.readable() {
                let (mut addr, mut n) = (b.addr, b.len as usize);
                if hdr_len < HDR_LEN {
                    let take = n.min(HDR_LEN - hdr_len);
                    ok &= self.mem.read(addr, &mut hdr[hdr_len..hdr_len + take]).is_ok();
                    hdr_len += take;
                    addr += take as u64;
                    n -= take;
                }
                if n == 0 {
                    continue;
                }
                if n > MAX_FRAME - len {
                    ok = false;
                    break;
                }
                ok &= self.mem.read(addr, &mut self.frame[len..len + n]).is_ok();
                len += n;
            }
            // 数据已经拷出来了，先把缓冲区还给客户机，它可以早点释放。
            tx.push_used(&self.mem, self.chain.head, 0)?;
            // 我们没提供分段卸载，带 GSO 的帧是驱动出错。
            if !ok || hdr_len < HDR_LEN || len < ETH_HLEN || hdr[1] != GSO_NONE {
                self.stats.dropped += 1;
                continue;
            }
            self.stats.tx_frames += 1;
            let csum = (hdr[0] & HDR_F_NEEDS_CSUM != 0).then(|| PartialCsum {
                start: u16::from_le_bytes([hdr[6], hdr[7]]),
                offset: u16::from_le_bytes([hdr[8], hdr[9]]),
            });
            backend.send(TxFrame { data: &self.frame[..len], csum });
        }
        if count > 0 && tx.needs_interrupt(&self.mem)? {
            self.irq.signal_used(TX as u16);
            self.stats.tx_irqs += 1;
        }
        Ok(count)
    }

    /// 后端 → 客户机。返回（送达的帧数，是否因为客户机没给缓冲区而停下）。
    fn fill_rx(&mut self, rx: &mut Queue, backend: &mut dyn NetBackend) -> Result<(usize, bool), QueueError> {
        let mut delivered = 0;
        loop {
            let Some(frame) = backend.recv() else { return Ok((delivered, false)) };
            if !self.have_rx_chain {
                if !rx.pop(&self.mem, &mut self.rx_chain)? {
                    return Ok((delivered, true));
                }
                self.have_rx_chain = true;
            }
            let need = HDR_LEN + frame.data.len();
            let room: usize = self.rx_chain.writable().map(|b| b.len as usize).sum();
            if room < need {
                // 驱动给的缓冲区装不下这一帧（它没按我们给的 MTU 准备）：只能丢帧，链留给下一帧。
                self.stats.dropped += 1;
                backend.recv_done();
                continue;
            }

            let mut hdr = [0u8; HDR_LEN];
            // num_buffers：没协商 MRG_RXBUF 时固定为 1。
            hdr[10] = 1;
            if let Some(c) = frame.csum {
                if self.guest_csum {
                    hdr[0] = HDR_F_NEEDS_CSUM;
                    hdr[6..8].copy_from_slice(&c.start.to_le_bytes());
                    hdr[8..10].copy_from_slice(&c.offset.to_le_bytes());
                } else {
                    complete_csum(frame.data, c);
                }
            }
            // 头和帧依次铺进这条链的各段缓冲区。
            let mut parts = [&hdr[..], &frame.data[..]];
            let mut part = 0;
            'bufs: for b in self.rx_chain.writable() {
                let (mut addr, mut space) = (b.addr, b.len as usize);
                while space > 0 {
                    if parts[part].is_empty() {
                        part += 1;
                        if part == parts.len() {
                            break 'bufs;
                        }
                        continue;
                    }
                    let n = space.min(parts[part].len());
                    self.mem.write(addr, &parts[part][..n])?;
                    parts[part] = &parts[part][n..];
                    addr += n as u64;
                    space -= n;
                }
            }
            rx.push_used(&self.mem, self.rx_chain.head, need as u32)?;
            self.have_rx_chain = false;
            backend.recv_done();
            delivered += 1;
            self.stats.rx_frames += 1;
            // 每送达一帧就让客户机决定要不要中断：它正在收包时会自己屏蔽，没在收时越早叫它越好。
            if rx.needs_interrupt(&self.mem)? {
                self.irq.signal_used(RX as u16);
                self.stats.rx_irqs += 1;
            }
        }
    }
}

/// 把只算了伪首部的传输层校验和补完。
fn complete_csum(frame: &mut [u8], c: PartialCsum) {
    let (start, field) = (c.start as usize, c.start as usize + c.offset as usize);
    if field + 2 > frame.len() {
        return;
    }
    let mut sum = 0u64;
    let mut words = frame[start..].chunks_exact(2);
    for w in &mut words {
        sum += u16::from_be_bytes([w[0], w[1]]) as u64;
    }
    if let [last] = words.remainder() {
        sum += (*last as u64) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    frame[field..field + 2].copy_from_slice(&(!(sum as u16)).to_be_bytes());
}

#[cfg(test)]
pub(crate) mod testing {
    //! 扮演客户机里的 virtio-net 驱动，供本文件和 NAT 的测试使用。
    use super::*;
    use crate::irq::testing::RecordingSink;
    use crate::virtio::mmio::{testing as t, VirtioMmio};
    use crate::virtio::queue::testing::Driver;
    use crate::virtio::queue::Buf;

    const RX_BUFS: u64 = 0x4010_0000;
    const TX_BUF: u64 = 0x4080_0000;
    /// 每个接收缓冲区的大小：和 Linux 一样留够一个最大的帧。
    const RX_BUF_SIZE: u64 = 0x1_1000;
    const RX_SLOTS: u64 = 64;

    pub struct Guest {
        pub mem: GuestMemory,
        pub dev: VirtioMmio,
        pub features: u64,
        rx: Driver,
        tx: Driver,
        next_rx: u64,
    }

    impl Guest {
        pub fn new(device: Net, want_features: u64) -> Guest {
            let mem = GuestMemory::new(0x4000_0000, 16 << 20).unwrap();
            let sink = Arc::new(RecordingSink::default());
            let dev = VirtioMmio::new(Box::new(device), mem.clone(), sink.line(48));
            let rx = Driver::new(&mem, 0x4000_0000, 64);
            let tx = Driver::new(&mem, 0x4000_8000, 64);
            let features = t::init(&dev, &[&rx, &tx], want_features);
            let mut guest = Guest { mem, dev, features, rx, tx, next_rx: 0 };
            guest.refill(16);
            guest
        }

        pub fn config(&self, offset: u64, len: u8) -> u64 {
            t::config(&self.dev, offset, len)
        }

        /// 补充接收缓冲区。头和数据分两段给，和 Linux 的 big packets 模式一样。
        pub fn refill(&mut self, count: u64) {
            for _ in 0..count {
                let addr = RX_BUFS + (self.next_rx % RX_SLOTS) * RX_BUF_SIZE;
                self.next_rx += 1;
                self.rx.submit(&[
                    Buf { addr, len: HDR_LEN as u32, writable: true },
                    Buf { addr: addr + 16, len: (RX_BUF_SIZE - 16) as u32, writable: true },
                ]);
            }
            t::notify(&self.dev, RX as u32);
        }

        /// 发一帧。`csum` 对应 virtio-net 头里的 NEEDS_CSUM。
        pub fn send(&mut self, frame: &[u8], csum: Option<PartialCsum>) {
            let mut hdr = [0u8; HDR_LEN];
            if let Some(c) = csum {
                hdr[0] = HDR_F_NEEDS_CSUM;
                hdr[6..8].copy_from_slice(&c.start.to_le_bytes());
                hdr[8..10].copy_from_slice(&c.offset.to_le_bytes());
            }
            self.mem.write(TX_BUF, &hdr).unwrap();
            self.mem.write(TX_BUF + 16, frame).unwrap();
            // 帧拆成两段，考验设备的拼接。
            let split = frame.len() / 2;
            self.tx.submit(&[
                Buf { addr: TX_BUF, len: HDR_LEN as u32, writable: false },
                Buf { addr: TX_BUF + 16, len: split as u32, writable: false },
                Buf { addr: TX_BUF + 16 + split as u64, len: (frame.len() - split) as u32, writable: false },
            ]);
            t::notify(&self.dev, TX as u32);
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.tx.take_used().is_none() {
                assert!(Instant::now() < deadline, "设备没有取走发出的帧");
                thread::sleep(Duration::from_micros(200));
            }
        }

        /// 收一帧：（virtio-net 头，以太网帧）。没有则返回 `None`。
        pub fn try_recv(&mut self) -> Option<([u8; HDR_LEN], Vec<u8>)> {
            let (_, written) = self.rx.take_used()?;
            // 每条链两个描述符、按提交顺序使用，第 n 个完成的就是第 n 个提交的。
            let index = self.rx.last_used.wrapping_sub(1) as u64;
            let addr = RX_BUFS + (index % RX_SLOTS) * RX_BUF_SIZE;
            let mut hdr = [0u8; HDR_LEN];
            self.mem.read(addr, &mut hdr).unwrap();
            let mut frame = vec![0u8; written as usize - HDR_LEN];
            self.mem.read(addr + 16, &mut frame).unwrap();
            self.refill(1);
            Some((hdr, frame))
        }

        pub fn recv(&mut self) -> ([u8; HDR_LEN], Vec<u8>) {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(got) = self.try_recv() {
                    return got;
                }
                assert!(Instant::now() < deadline, "等设备发来的帧超时");
                thread::sleep(Duration::from_micros(200));
            }
        }

        pub fn interrupt_pending(&self) -> bool {
            t::interrupt_status(&self.dev) & 1 != 0
        }

        pub fn ack_interrupt(&self) {
            t::ack(&self.dev, 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::Guest;
    use super::*;
    use crate::virtio::feature;
    use std::collections::VecDeque;
    use std::sync::Condvar;

    /// 回环后端：客户机发什么就原样送回去，并记下收到的卸载信息。
    #[derive(Default)]
    struct Shared {
        state: Mutex<State>,
        cv: Condvar,
    }

    #[derive(Default)]
    struct State {
        woken: bool,
        resets: u32,
        seen: Vec<(usize, Option<PartialCsum>)>,
    }

    struct Echo {
        shared: Arc<Shared>,
        queue: VecDeque<(Vec<u8>, Option<PartialCsum>)>,
    }

    impl NetBackend for Echo {
        fn mtu(&self) -> u16 {
            65520
        }

        fn waker(&self) -> Wake {
            let shared = self.shared.clone();
            Arc::new(move || {
                shared.state.lock().unwrap().woken = true;
                shared.cv.notify_all();
            })
        }

        fn send(&mut self, frame: TxFrame<'_>) {
            self.shared.state.lock().unwrap().seen.push((frame.data.len(), frame.csum));
            self.queue.push_back((frame.data.to_vec(), frame.csum));
        }

        fn poll(&mut self, block: bool) {
            let mut state = self.shared.state.lock().unwrap();
            if block {
                while !state.woken {
                    state = self.shared.cv.wait(state).unwrap();
                }
            }
            state.woken = false;
        }

        fn recv(&mut self) -> Option<RxFrame<'_>> {
            self.queue.front_mut().map(|(data, csum)| RxFrame { data, csum: *csum })
        }

        fn recv_done(&mut self) {
            self.queue.pop_front();
        }

        fn reset(&mut self) {
            self.shared.state.lock().unwrap().resets += 1;
            self.queue.clear();
        }
    }

    const MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

    fn echo_device() -> (Net, Arc<Shared>) {
        let shared = Arc::new(Shared::default());
        (Net::new(Box::new(Echo { shared: shared.clone(), queue: VecDeque::new() }), MAC), shared)
    }

    /// 一个 UDP 包：校验和字段里只放伪首部的和，等设备或客户机补完。
    fn udp_frame_with_partial_csum(payload_len: usize) -> (Vec<u8>, PartialCsum) {
        let mut f = vec![0u8; ETH_HLEN + 20 + 8 + payload_len];
        f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        let ip = ETH_HLEN;
        f[ip] = 0x45;
        f[ip + 9] = 17;
        f[ip + 12..ip + 16].copy_from_slice(&[10, 0, 2, 15]);
        f[ip + 16..ip + 20].copy_from_slice(&[10, 0, 2, 2]);
        let udp = ip + 20;
        let udp_len = (8 + payload_len) as u16;
        f[udp..udp + 2].copy_from_slice(&1234u16.to_be_bytes());
        f[udp + 2..udp + 4].copy_from_slice(&5678u16.to_be_bytes());
        f[udp + 4..udp + 6].copy_from_slice(&udp_len.to_be_bytes());
        for (i, b) in f[udp + 8..].iter_mut().enumerate() {
            *b = (i * 7 % 251) as u8;
        }
        let mut pseudo = 17u32 + udp_len as u32;
        for w in f[ip + 12..ip + 20].chunks(2) {
            pseudo += u16::from_be_bytes([w[0], w[1]]) as u32;
        }
        while pseudo >> 16 != 0 {
            pseudo = (pseudo & 0xffff) + (pseudo >> 16);
        }
        f[udp + 6..udp + 8].copy_from_slice(&(pseudo as u16).to_be_bytes());
        (f, PartialCsum { start: udp as u16, offset: 6 })
    }

    /// 校验和正确时，把伪首部和整个传输层段加起来应得 0xffff。
    fn udp_csum_ok(frame: &[u8]) -> bool {
        let ip = ETH_HLEN;
        let udp = ip + 20;
        let mut sum = 17u64 + (frame.len() - udp) as u64;
        let mut add = |bytes: &[u8]| {
            let mut words = bytes.chunks_exact(2);
            for w in &mut words {
                sum += u16::from_be_bytes([w[0], w[1]]) as u64;
            }
            if let [last] = words.remainder() {
                sum += (*last as u64) << 8;
            }
        };
        add(&frame[ip + 12..ip + 20]);
        add(&frame[udp..]);
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        sum == 0xffff
    }

    #[test]
    fn config_space_and_features() {
        let (device, _) = echo_device();
        let guest = Guest::new(device, u64::MAX);
        assert_eq!(guest.features & (F_CSUM | F_GUEST_CSUM | F_MTU | F_MAC | F_STATUS), F_CSUM | F_GUEST_CSUM | F_MTU | F_MAC | F_STATUS);
        assert_eq!(guest.features & (1 << 15), 0, "不能提供 MRG_RXBUF（见 features 处的说明）");
        assert_ne!(guest.features & feature::RING_EVENT_IDX, 0);
        let mac: Vec<u8> = (0..6).map(|i| guest.config(i, 1) as u8).collect();
        assert_eq!(mac, MAC);
        assert_eq!(guest.config(6, 2), 1, "链路状态：已连接");
        assert_eq!(guest.config(10, 2), 65520, "MTU");
    }

    #[test]
    fn unplugged_card_reports_no_link_and_shuts_down_cleanly() {
        let guest = Guest::new(Net::unplugged(MAC), u64::MAX);
        let mac: Vec<u8> = (0..6).map(|i| guest.config(i, 1) as u8).collect();
        assert_eq!(mac, MAC);
        assert_eq!(guest.config(6, 2), 0, "链路状态：没插网线");
        assert_eq!(guest.config(10, 2), 1500, "MTU");
        // 网络线程此刻睡在后端里；设备销毁时要能把它叫醒并等它退出，不能卡住。
        drop(guest);
    }

    #[test]
    fn frames_round_trip_with_checksum_offload() {
        let (device, shared) = echo_device();
        let mut guest = Guest::new(device, u64::MAX);

        // 小帧，不带卸载信息。
        let small: Vec<u8> = (0..60u8).collect();
        guest.send(&small, None);
        let (hdr, frame) = guest.recv();
        assert_eq!(frame, small);
        assert_eq!(hdr, [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0], "无卸载、num_buffers = 1");
        assert!(guest.interrupt_pending());
        guest.ack_interrupt();

        // 接近 MTU 上限的大帧，带 NEEDS_CSUM：卸载信息要原样到后端，再原样回到客户机。
        let (big, csum) = udp_frame_with_partial_csum(65000);
        guest.send(&big, Some(csum));
        let (hdr, frame) = guest.recv();
        assert_eq!(frame, big);
        assert_eq!(hdr[0], HDR_F_NEEDS_CSUM);
        assert_eq!(u16::from_le_bytes([hdr[6], hdr[7]]), csum.start);
        assert_eq!(u16::from_le_bytes([hdr[8], hdr[9]]), csum.offset);
        assert_eq!(shared.state.lock().unwrap().seen, vec![(60, None), (big.len(), Some(csum))]);
    }

    #[test]
    fn checksum_is_completed_when_driver_cannot_take_partial_ones() {
        let (device, _) = echo_device();
        // 驱动不接受 GUEST_CSUM：设备必须自己把校验和补完。
        let mut guest = Guest::new(device, !F_GUEST_CSUM);
        assert_eq!(guest.features & F_GUEST_CSUM, 0);
        for len in [0usize, 1, 2, 1001, 30000] {
            let (sent, csum) = udp_frame_with_partial_csum(len);
            assert!(!udp_csum_ok(&sent), "发出去的帧校验和应该还没算完");
            guest.send(&sent, Some(csum));
            let (hdr, frame) = guest.recv();
            assert_eq!(hdr[0], 0, "不能再标 NEEDS_CSUM");
            assert!(udp_csum_ok(&frame), "载荷 {len} 字节时校验和不对");
            let field = csum.start as usize + csum.offset as usize;
            assert_eq!(frame[..field], sent[..field]);
            assert_eq!(frame[field + 2..], sent[field + 2..]);
        }
    }

    #[test]
    fn waits_for_receive_buffers_and_resets_the_backend() {
        let (device, shared) = echo_device();
        let mut guest = Guest::new(device, u64::MAX);
        // 初始给了 16 个接收缓冲区；发 20 帧，后 4 帧要等客户机补充缓冲区。
        for i in 0..20u8 {
            guest.send(&[i; 64], None);
        }
        thread::sleep(Duration::from_millis(30));
        let mut got = Vec::new();
        while got.len() < 20 {
            // recv 每收一帧补一个缓冲区，设备被通知后继续送。
            got.push(guest.recv().1[0]);
        }
        assert_eq!(got, (0..20u8).collect::<Vec<_>>(), "帧不能丢、不能乱序");

        // 驱动复位：线程停下，后端被告知。
        crate::virtio::mmio::testing::init(&guest.dev, &[], 0);
        assert_eq!(shared.state.lock().unwrap().resets, 1);
    }
}
