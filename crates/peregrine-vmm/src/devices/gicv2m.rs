//! GICv2m MSI 帧：把 PCI 设备的 MSI 消息变成一条 SPI 上的一个沿。
//!
//! 帧里只有两个寄存器有意义：MSI_TYPER（这个帧管哪段 SPI）给客户机驱动在初始化时读，
//! MSI_SETSPI_NS 是门铃——设备往这里写一个 INTID，那条 SPI 就挂起。PCI 设备都是我们模拟的，
//! 它们的消息不经过内存总线，直接调 [`MsiSink::send_msi`]；客户机 CPU 自己写门铃也照样处理。
//!
//! 为什么不用 GICv3 自带的 MBI：Linux 只在 distributor 声明了 GICD_TYPER.MBIS 时才启用 MBI，
//! HVF 的 GIC 不声明这一位。GICv2m 帧由 VMM 模拟，和后端无关，QEMU virt 机型在 WHPX 上也用它。

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::bus::MmioDevice;
use crate::irq::IrqSink;
use crate::pci::msix::MsiSink;

const MSI_TYPER: u64 = 0x008;
const MSI_SETSPI_NS: u64 = 0x040;
/// 实现标识。读作 0：标准的 GICv2m，没有任何厂商勘误。
const MSI_IIDR: u64 = 0xfcc;

pub struct GicV2m {
    base: u64,
    spis: Range<u32>,
    irq: Arc<dyn IrqSink>,
    warned: AtomicBool,
}

impl GicV2m {
    /// `base` 是帧的客户机物理地址，`spis` 是它管的那段 SPI（INTID）。
    pub fn new(base: u64, spis: Range<u32>, irq: Arc<dyn IrqSink>) -> GicV2m {
        assert!(!spis.is_empty() && spis.start >= 32 && spis.end <= 1020, "GICv2m 的 SPI 范围 {spis:?} 不合法");
        GicV2m { base, spis, irq, warned: AtomicBool::new(false) }
    }

    fn ring(&self, intid: u32) {
        if self.spis.contains(&intid) {
            self.irq.trigger_edge(intid);
        } else if !self.warned.swap(true, Ordering::Relaxed) {
            log::warn!("GICv2m：INTID {intid} 不在 {:?} 里，丢弃（只报一次）", self.spis);
        }
    }
}

impl MsiSink for GicV2m {
    #[inline]
    fn send_msi(&self, address: u64, data: u32) {
        if address == self.base + MSI_SETSPI_NS {
            self.ring(data);
        } else if !self.warned.swap(true, Ordering::Relaxed) {
            log::warn!("丢弃一条 MSI：地址 {address:#x} 不是 GICv2m 的门铃（只报一次）");
        }
    }
}

impl MmioDevice for GicV2m {
    fn read(&self, offset: u64, _len: u8) -> u64 {
        match offset {
            // 第一个 SPI 在 [25:16]，条数在 [9:0]。
            MSI_TYPER => ((self.spis.start as u64) << 16) | (self.spis.end - self.spis.start) as u64,
            MSI_IIDR => 0,
            _ => 0,
        }
    }

    fn write(&self, offset: u64, _len: u8, value: u64) {
        if offset == MSI_SETSPI_NS {
            self.ring(value as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::irq::testing::RecordingSink;

    #[test]
    fn typer_describes_the_range_and_doorbell_pulses_the_spi() {
        let sink = Arc::new(RecordingSink::default());
        let v2m = GicV2m::new(0x0802_0000, 160..288, sink.clone());
        assert_eq!(v2m.read(MSI_TYPER, 4), 160 << 16 | 128);
        assert_eq!(v2m.read(MSI_IIDR, 4), 0);

        v2m.send_msi(0x0802_0040, 170);
        assert_eq!(*sink.0.lock().unwrap(), vec![(170, true), (170, false)], "边沿：拉高再放下");
        // 范围外的 INTID、不是门铃的地址都丢弃。
        v2m.send_msi(0x0802_0040, 100);
        v2m.send_msi(0x0800_0040, 170);
        assert_eq!(sink.0.lock().unwrap().len(), 2);
        // 客户机 CPU 直接写门铃也一样。
        v2m.write(MSI_SETSPI_NS, 4, 287);
        assert_eq!(sink.0.lock().unwrap()[2..], [(287, true), (287, false)]);
    }
}
