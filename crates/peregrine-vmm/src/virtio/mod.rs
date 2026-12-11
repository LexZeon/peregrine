//! virtio 设备框架：传输层（MMIO、PCI）、virtqueue、以及各个设备。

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
pub mod vsock;
mod worker;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use crate::irq::IrqLine;
use crate::mem::GuestMemory;
use queue::Queue;

/// 设备类型号（virtio 规范 5 节）。
pub mod device_type {
    pub const NET: u32 = 1;
    pub const BLOCK: u32 = 2;
    pub const CONSOLE: u32 = 3;
    pub const RNG: u32 = 4;
    pub const GPU: u32 = 16;
    pub const INPUT: u32 = 18;
    pub const VSOCK: u32 = 19;
}

/// 与设备无关的特性位。
pub mod feature {
    pub const RING_INDIRECT_DESC: u64 = 1 << 28;
    pub const RING_EVENT_IDX: u64 = 1 << 29;
    pub const VERSION_1: u64 = 1 << 32;
}

const INT_USED_RING: u32 = 1;
const INT_CONFIG: u32 = 2;

/// 设备通知驱动用的中断。可以克隆、跨线程使用。
///
/// 中断线是电平触发的：状态寄存器非零时拉高，驱动把所有位都确认后拉低。
#[derive(Clone)]
pub struct VirtioIrq {
    status: Arc<AtomicU32>,
    line: IrqLine,
}

impl VirtioIrq {
    pub fn new(line: IrqLine) -> VirtioIrq {
        VirtioIrq { status: Arc::new(AtomicU32::new(0)), line }
    }

    /// used ring 里有新完成的请求。
    #[inline]
    pub fn signal_used(&self) {
        self.status.fetch_or(INT_USED_RING, Ordering::SeqCst);
        self.sync();
    }

    /// 设备配置空间变了。
    pub fn signal_config(&self) {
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
}

/// 一个 virtio 设备的设备相关部分。传输层的寄存器由 [`mmio::VirtioMmio`] 或 [`pci::VirtioPci`] 处理。
pub trait VirtioDevice: Send {
    fn device_type(&self) -> u32;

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

        irq.signal_used();
        assert_eq!(irq.status(), 0, "驱动已经把这次中断确认掉了");
        assert!(!sink.level.load(Ordering::SeqCst), "状态是 0，线上不能还留着高电平");

        // 没有竞争时的正常路径不受影响。
        irq.signal_used();
        assert!(sink.level.load(Ordering::SeqCst));
        irq.ack(irq.status());
        assert!(!sink.level.load(Ordering::SeqCst));
    }
}

/// 设备工作线程开头调用：让主机把它当作要速度的工作（见
/// `peregrine_hv::prefer_performance_for_io_thread`）。
pub(crate) fn prefer_performance_for_io_thread() {
    #[cfg(target_arch = "aarch64")]
    peregrine_hv::prefer_performance_for_io_thread();
}
