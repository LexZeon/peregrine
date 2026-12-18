//! virtio 设备框架：传输层（MMIO、PCI）、virtqueue、以及各个设备。

pub mod balloon;
pub mod blk;
pub mod console;
pub mod edid;
pub mod gpu;
pub mod input;
pub mod mmio;
pub mod net;
pub mod pci;
pub mod queue;
pub mod rng;
pub mod snd;
pub mod vsock;
mod worker;

use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};
use std::sync::Arc;

use crate::irq::IrqLine;
use crate::mem::GuestMemory;
use crate::pci::msix::Msix;
use queue::Queue;

/// 设备类型号（virtio 规范 5 节）。
pub mod device_type {
    pub const NET: u32 = 1;
    pub const BLOCK: u32 = 2;
    pub const CONSOLE: u32 = 3;
    pub const RNG: u32 = 4;
    pub const BALLOON: u32 = 5;
    pub const GPU: u32 = 16;
    pub const INPUT: u32 = 18;
    pub const VSOCK: u32 = 19;
    pub const SOUND: u32 = 25;
}

/// 与设备无关的特性位。
pub mod feature {
    pub const RING_INDIRECT_DESC: u64 = 1 << 28;
    pub const RING_EVENT_IDX: u64 = 1 << 29;
    pub const VERSION_1: u64 = 1 << 32;
}

const INT_USED_RING: u32 = 1;
const INT_CONFIG: u32 = 2;

/// 「没有分配向量」。
pub(crate) const MSIX_NO_VECTOR: u16 = 0xffff;

/// virtio-pci 在 MSI-X 下的向量分配：配置变化用一个向量，每个队列各用一个，
/// 都由驱动写进 common cfg。设备线程发中断时无锁读取。
pub(crate) struct VirtioMsix {
    pub(crate) table: Msix,
    config_vector: AtomicU16,
    queue_vectors: Box<[AtomicU16]>,
}

impl VirtioMsix {
    pub(crate) fn new(table: Msix, queues: usize) -> VirtioMsix {
        VirtioMsix {
            table,
            config_vector: AtomicU16::new(MSIX_NO_VECTOR),
            queue_vectors: (0..queues).map(|_| AtomicU16::new(MSIX_NO_VECTOR)).collect(),
        }
    }

    /// 驱动写进来的向量号超出表的大小时记成「没有向量」，驱动读回来就知道分配失败了。
    fn checked(&self, vector: u16) -> u16 {
        if (vector as usize) < self.table.vectors() {
            vector
        } else {
            MSIX_NO_VECTOR
        }
    }

    pub(crate) fn config_vector(&self) -> u16 {
        self.config_vector.load(Ordering::SeqCst)
    }

    pub(crate) fn set_config_vector(&self, vector: u16) {
        self.config_vector.store(self.checked(vector), Ordering::SeqCst);
    }

    pub(crate) fn queue_vector(&self, queue: u16) -> u16 {
        self.queue_vectors.get(queue as usize).map_or(MSIX_NO_VECTOR, |v| v.load(Ordering::SeqCst))
    }

    pub(crate) fn set_queue_vector(&self, queue: u16, vector: u16) {
        if let Some(v) = self.queue_vectors.get(queue as usize) {
            v.store(self.checked(vector), Ordering::SeqCst);
        }
    }

    /// virtio 复位：向量分配回到初始状态。向量表本身属于 PCI 功能，不受影响。
    pub(crate) fn reset(&self) {
        self.config_vector.store(MSIX_NO_VECTOR, Ordering::SeqCst);
        for v in self.queue_vectors.iter() {
            v.store(MSIX_NO_VECTOR, Ordering::SeqCst);
        }
    }
}

/// 设备通知驱动用的中断。可以克隆、跨线程使用。
///
/// 默认是一条电平触发的中断线：状态寄存器非零时拉高，驱动把所有位都确认后拉低。
/// virtio-pci 设备的驱动打开 MSI-X 后，改为按队列各自发 MSI 消息，状态寄存器不再使用。
#[derive(Clone)]
pub struct VirtioIrq {
    status: Arc<AtomicU32>,
    line: IrqLine,
    msix: Option<Arc<VirtioMsix>>,
}

impl VirtioIrq {
    pub fn new(line: IrqLine) -> VirtioIrq {
        VirtioIrq { status: Arc::new(AtomicU32::new(0)), line, msix: None }
    }

    pub(crate) fn with_msix(line: IrqLine, msix: Arc<VirtioMsix>) -> VirtioIrq {
        VirtioIrq { msix: Some(msix), ..VirtioIrq::new(line) }
    }

    /// 第 `queue` 个队列的 used ring 里有新完成的请求。
    #[inline]
    pub fn signal_used(&self, queue: u16) {
        if let Some(m) = self.msix.as_deref().filter(|m| m.table.enabled()) {
            m.table.signal(m.queue_vector(queue));
            return;
        }
        self.status.fetch_or(INT_USED_RING, Ordering::SeqCst);
        self.sync();
    }

    /// 设备配置空间变了。
    pub fn signal_config(&self) {
        if let Some(m) = self.msix.as_deref().filter(|m| m.table.enabled()) {
            m.table.signal(m.config_vector());
            return;
        }
        self.status.fetch_or(INT_CONFIG, Ordering::SeqCst);
        self.sync();
    }

    pub(crate) fn status(&self) -> u32 {
        self.status.load(Ordering::SeqCst)
    }

    /// 驱动确认（清除）中断位。
    pub(crate) fn ack(&self, bits: u32) {
        if self.status.fetch_and(!bits, Ordering::SeqCst) & !bits == 0 {
            self.sync();
        }
    }

    pub(crate) fn reset(&self) {
        self.status.store(0, Ordering::SeqCst);
        self.sync();
    }

    /// 让中断线的电平跟上状态寄存器。
    ///
    /// 置位的（设备线程）和确认的（vCPU 线程）会并发走到这里，各自按自己看到的状态去设电平，
    /// 后落到线上的可能是旧值。所以设完要复查，状态变了就重设：否则要么吞掉一次中断，
    /// 要么在线上留下一个状态寄存器里没有来由的高电平——virtio-pci 的驱动读到 ISR 为 0
    /// 就不再理会，客户机会陷进中断风暴。
    #[inline]
    fn sync(&self) {
        loop {
            let level = self.status.load(Ordering::SeqCst) != 0;
            self.line.set(level);
            if (self.status.load(Ordering::SeqCst) != 0) == level {
                return;
            }
        }
    }
}

/// 驱动完成初始化（DRIVER_OK）后交给设备的全部上下文。
pub struct Activation {
    pub mem: GuestMemory,
    /// 与 [`VirtioDevice::queue_sizes`] 一一对应。驱动没启用的队列 `ready()` 为假。
    pub queues: Vec<Queue>,
    pub irq: VirtioIrq,
    /// 协商后的特性位。
    pub features: u64,
    /// 设备声明了共享内存区（[`VirtioDevice::shared_memory`]）、传输层也支持时才有。
    pub shm: Option<SharedMemory>,
    /// 改客户机内存映射用（内存气球换页）。传输层拿得到时才有。
    pub mapper: Option<std::sync::Arc<dyn GuestMapper>>,
}

/// virtio 共享内存区（virtio 1.2 §2.10）：客户机物理地址空间里的一段，设备往里映射主机内存，
/// 客户机像读写内存一样直接访问，不陷出。GPU 用它让客户机直接写主机显存里的缓冲区。
pub struct SharedMemory {
    /// 区域起点的客户机物理地址。
    pub base: u64,
    pub len: u64,
    pub mapper: std::sync::Arc<dyn GuestMapper>,
}

/// 运行中往客户机物理地址空间里映射、撤销主机内存。
pub trait GuestMapper: Send + Sync {
    /// 把 `host` 起的 `len` 字节映射到客户机物理地址 `gpa`（可读写，不可执行）。
    ///
    /// # Safety
    /// 在 [`GuestMapper::unmap`] 之前这段主机内存必须一直有效。
    unsafe fn map(&self, gpa: u64, host: *mut u8, len: usize) -> Result<(), String>;
    fn unmap(&self, gpa: u64, len: usize) -> Result<(), String>;
    /// 把客户机内存里被 [`GuestMapper::unmap`] 拿掉的一段映射回去（可读写可执行，和开机时一样）。
    ///
    /// # Safety
    /// 同 [`GuestMapper::map`]。
    unsafe fn map_ram(&self, _gpa: u64, _host: *mut u8, _len: usize) -> Result<(), String> {
        Err("不支持".into())
    }
    /// 映射的粒度：`gpa`、`host`、`len` 都要按它对齐（Apple Silicon 上是 16 KiB）。
    fn granule(&self) -> u64;
}

/// 一个 virtio 设备的设备相关部分。传输层的寄存器由 [`mmio::VirtioMmio`] 或 [`pci::VirtioPci`] 处理。
pub trait VirtioDevice: Send {
    fn device_type(&self) -> u32;

    /// 设备要的共享内存区：(shmid, 字节数)。传输层据此在 64 位 BAR 里留出地址范围，
    /// 激活时通过 [`Activation::shm`] 交给设备。
    fn shared_memory(&self) -> Option<(u8, u64)> {
        None
    }

    /// 设备相关的特性位。VERSION_1、间接描述符、EVENT_IDX 由传输层统一加上。
    fn features(&self) -> u64;

    /// 每个队列的最大长度。
    fn queue_sizes(&self) -> &[u16];

    /// 读设备配置空间。越界部分保持为 0。
    fn read_config(&self, offset: u64, data: &mut [u8]);

    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

    /// 驱动就绪。设备可以把队列搬到自己的工作线程里。
    fn activate(&mut self, activation: Activation);

    /// 驱动往第 `queue` 个队列里放了新请求。在 vCPU 线程上调用，必须很快返回。
    fn notify(&mut self, queue: u16);

    /// 第 `queue` 个队列的 [`VirtioDevice::notify`] 如果只是拍醒一个工作线程，返回那个线程的唤醒信号：
    /// 传输层可以把它登记成门铃，客户机的通知就不经过 VMM（于是也不会调用 `notify`）。
    /// 在 `activate` 之后、下一次 `reset` 之前调用。
    fn queue_wake(&self, _queue: u16) -> Option<std::sync::Arc<crate::wake::Wake>> {
        None
    }

    /// 驱动复位设备。必须停掉工作线程、丢弃队列。
    fn reset(&mut self);
}

/// 把配置结构的一段拷给驱动。
pub(crate) fn read_config_bytes(config: &[u8], offset: u64, data: &mut [u8]) {
    let offset = offset as usize;
    if offset >= config.len() {
        return;
    }
    let n = data.len().min(config.len() - offset);
    data[..n].copy_from_slice(&config[offset..offset + n]);
}

/// 设备工作线程开头调用：让主机把它当作要速度的工作（见
/// `peregrine_hv::prefer_performance_for_io_thread`）。
pub(crate) fn prefer_performance_for_io_thread() {
    #[cfg(target_arch = "aarch64")]
    peregrine_hv::prefer_performance_for_io_thread();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::irq::IrqSink;
    use std::sync::atomic::AtomicBool;
    use std::sync::OnceLock;

    /// 在设备「置状态位」和「电平落到线上」之间插进一次驱动的确认，
    /// 把两个线程交错的那个瞬间固定下来。
    #[derive(Default)]
    struct RacingSink {
        level: AtomicBool,
        raced: AtomicBool,
        irq: OnceLock<VirtioIrq>,
    }

    impl IrqSink for RacingSink {
        fn set_level(&self, _intid: u32, level: bool) {
            if level && !self.raced.swap(true, Ordering::SeqCst) {
                let irq = self.irq.get().unwrap();
                irq.ack(irq.status());
            }
            self.level.store(level, Ordering::SeqCst);
        }
    }

    #[test]
    fn line_never_stays_high_after_the_status_was_acked() {
        let sink = Arc::new(RacingSink::default());
        let irq = VirtioIrq::new(IrqLine::new(sink.clone(), 40));
        let _ = sink.irq.set(irq.clone());

        irq.signal_used(0);
        assert_eq!(irq.status(), 0, "驱动已经把这次中断确认掉了");
        assert!(!sink.level.load(Ordering::SeqCst), "状态是 0，线上不能还留着高电平");

        // 没有竞争时的正常路径不受影响。
        irq.signal_used(0);
        assert!(sink.level.load(Ordering::SeqCst));
        irq.ack(irq.status());
        assert!(!sink.level.load(Ordering::SeqCst));
    }
}
