//! MMIO 总线：把客户机物理地址分发给设备。
//!
//! 建好之后不再变化，vCPU 线程无锁并发查找；设备自己负责内部同步。

use std::sync::Arc;

/// 一个内存映射设备。偏移相对设备基址；`len` 是 1/2/4/8。
pub trait MmioDevice: Send + Sync {
    fn read(&self, offset: u64, len: u8) -> u64;
    fn write(&self, offset: u64, len: u8, value: u64);
}

struct Entry {
    base: u64,
    size: u64,
    device: Arc<dyn MmioDevice>,
}

#[derive(Default)]
pub struct Bus {
    /// 按基址升序。
    entries: Vec<Entry>,
}

#[derive(Debug, thiserror::Error)]
#[error("MMIO 区间 {base:#x}+{size:#x} 与已有设备重叠")]
pub struct Overlap {
    pub base: u64,
    pub size: u64,
}

impl Bus {
    pub fn new() -> Bus {
        Bus::default()
    }

    pub fn insert(&mut self, base: u64, size: u64, device: Arc<dyn MmioDevice>) -> Result<(), Overlap> {
        let pos = self.entries.partition_point(|e| e.base < base);
        let overlaps_prev = pos > 0 && self.entries[pos - 1].base + self.entries[pos - 1].size > base;
        let overlaps_next = pos < self.entries.len() && base + size > self.entries[pos].base;
        if size == 0 || overlaps_prev || overlaps_next {
            return Err(Overlap { base, size });
        }
        self.entries.insert(pos, Entry { base, size, device });
        Ok(())
    }

    #[inline]
    fn find(&self, addr: u64) -> Option<(&Entry, u64)> {
        let pos = self.entries.partition_point(|e| e.base <= addr);
        let entry = self.entries.get(pos.checked_sub(1)?)?;
        let offset = addr - entry.base;
        (offset < entry.size).then_some((entry, offset))
    }

    /// 读。没有设备的地址返回 `None`（调用方按读 0 处理）。
    #[inline]
    pub fn read(&self, addr: u64, len: u8) -> Option<u64> {
        self.find(addr).map(|(e, off)| e.device.read(off, len))
    }

    /// 写。返回是否有设备接收。
    #[inline]
    pub fn write(&self, addr: u64, len: u8, value: u64) -> bool {
        match self.find(addr) {
            Some((e, off)) => {
                e.device.write(off, len, value);
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Reg(AtomicU64);
    impl MmioDevice for Reg {
        fn read(&self, offset: u64, _len: u8) -> u64 {
            self.0.load(Ordering::Relaxed) + offset
        }
        fn write(&self, _offset: u64, _len: u8, value: u64) {
            self.0.store(value, Ordering::Relaxed);
        }
    }

    #[test]
    fn dispatches_by_range_and_rejects_overlap() {
        let mut bus = Bus::new();
        bus.insert(0x2000, 0x1000, Arc::new(Reg(AtomicU64::new(100)))).unwrap();
        bus.insert(0x1000, 0x1000, Arc::new(Reg(AtomicU64::new(200)))).unwrap();
        assert!(bus.insert(0x1800, 0x1000, Arc::new(Reg(AtomicU64::new(0)))).is_err());
        assert!(bus.insert(0x2fff, 0x10, Arc::new(Reg(AtomicU64::new(0)))).is_err());
        assert_eq!(bus.read(0x1004, 4), Some(204));
        assert_eq!(bus.read(0x2ffc, 4), Some(100 + 0xffc));
        assert_eq!(bus.read(0x3000, 4), None);
        assert_eq!(bus.read(0xfff, 4), None);
        assert!(bus.write(0x2000, 4, 7));
        assert_eq!(bus.read(0x2000, 4), Some(7));
        assert!(!bus.write(0x5000, 4, 7));
    }
}
