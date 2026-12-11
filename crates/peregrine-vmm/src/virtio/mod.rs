//! virtio 设备框架：传输层（MMIO）、virtqueue、以及各个设备。

pub mod blk;
pub mod console;
pub mod edid;
pub mod gpu;
pub mod input;
pub mod mmio;
pub mod net;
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
        self.line.set(true);
    }

    /// 设备配置空间变了。
    pub fn signal_config(&self) {
        self.status.fetch_or(INT_CONFIG, Ordering::SeqCst);
        self.line.set(true);
    }

    pub(crate) fn status(&self) -> u32 {
        self.status.load(Ordering::SeqCst)
    }

    /// 驱动确认（清除）中断位。
    pub(crate) fn ack(&self, bits: u32) {
        if self.status.fetch_and(!bits, Ordering::SeqCst) & !bits == 0 {
            self.line.set(false);
            // 拉低的瞬间设备线程可能刚好又置了位并拉高过，补查一次，别把那次中断吞掉。
            if self.status.load(Ordering::SeqCst) != 0 {
                self.line.set(true);
            }
        }
    }

    pub(crate) fn reset(&self) {
        self.status.store(0, Ordering::SeqCst);
        self.line.set(false);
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

/// 一个 virtio 设备的设备相关部分。传输层的寄存器由 [`mmio::VirtioMmio`] 处理。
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
