//! MMIO 总线：把客户机物理地址分发给设备。
//!
//! 建好之后不再变化，vCPU 线程无锁并发查找；设备自己负责内部同步。

use std::sync::Arc;

/// 一个内存映射设备。偏移相对设备基址；`len` 是 1/2/4/8。
pub trait MmioDevice: Send + Sync {
    fn read(&self, offset: u64, len: u8) -> u64;
    fn write(&self, offset: u64, len: u8, value: u64);

    /// 往 `offset` 写时用不用得着写入的值。返回 `false` 的话 [`Bus::write_with`] 不去取值、
    /// 传 0 进来：WHPX 上取值要一次 hypervisor 调用。只看地址的门铃类寄存器应该返回 `false`。
    fn uses_write_value(&self, _offset: u64) -> bool {
        true
    }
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

    /// 写，写入的值只在设备用得着时才调 `value` 去取（见 [`MmioDevice::uses_write_value`]）。
    /// 返回是否有设备接收；没有设备时也不取值。
    #[inline]
    pub fn write_with<E>(&self, addr: u64, len: u8, value: impl FnOnce() -> Result<u64, E>) -> Result<bool, E> {
        let Some((e, off)) = self.find(addr) else { return Ok(false) };
        let value = if e.device.uses_write_value(off) { value()? } else { 0 };
        e.device.write(off, len, value);
        Ok(true)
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

    struct Doorbell(AtomicU64);
    impl MmioDevice for Doorbell {
        fn read(&self, _offset: u64, _len: u8) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
        fn write(&self, offset: u64, _len: u8, value: u64) {
            self.0.store(offset * 1000 + value, Ordering::Relaxed);
        }
        fn uses_write_value(&self, offset: u64) -> bool {
            offset < 0x100
        }
    }

    #[test]
    fn write_with_fetches_the_value_only_when_the_device_uses_it() {
        let mut bus = Bus::new();
        bus.insert(0x1000, 0x1000, Arc::new(Doorbell(AtomicU64::new(0)))).unwrap();
        let fetched = std::cell::Cell::new(0);
        let fetch = || -> Result<u64, ()> {
            fetched.set(fetched.get() + 1);
            Ok(7)
        };
        assert_eq!(bus.write_with(0x1010, 4, fetch), Ok(true));
        assert_eq!((bus.read(0x1000, 4), fetched.get()), (Some(16 * 1000 + 7), 1));
        assert_eq!(bus.write_with(0x1200, 4, fetch), Ok(true), "门铃：不取值，按 0 写");
        assert_eq!((bus.read(0x1000, 4), fetched.get()), (Some(0x200 * 1000), 1));
        assert_eq!(bus.write_with(0x9000, 4, fetch), Ok(false), "没有设备");
        assert_eq!(fetched.get(), 1);
        assert_eq!(bus.write_with(0x1010, 4, || Err::<u64, &str>("取不到")), Err("取不到"));
    }
}
