//! MSI-X：设备 BAR 里的向量表和挂起位图，以及把消息交给中断控制器。
//!
//! 和 INTx 比，MSI-X 每个向量是独立的一次「写内存」：客户机收到中断后不用再来读状态寄存器，
//! 在虚拟机里就省掉了每次中断一次陷出；不同队列也可以有各自的向量，各自送到不同的核上。
//!
//! 向量表由 vCPU 线程（客户机改表项）和设备线程（发中断）同时访问，全部用原子量，
//! 发中断的路上不拿锁。使能位和全局屏蔽位在配置空间的 Message Control 里，
//! 由主桥在客户机写配置空间后转告（[`Msix::set_control`]）。

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

/// MSI-X capability 的 ID。
pub const CAP_ID_MSIX: u8 = 0x11;
/// 每个表项 16 字节：地址低 32 位、地址高 32 位、数据、向量控制。
pub const ENTRY_SIZE: u64 = 16;
/// 一张表最多的向量数。挂起位图用一个 u64 表示。
pub const MAX_VECTORS: usize = 64;

/// Message Control 里驱动可写的两位。
pub const CONTROL_ENABLE: u16 = 1 << 15;
pub const CONTROL_FUNCTION_MASK: u16 = 1 << 14;

const WORD_ADDR_LO: usize = 0;
const WORD_ADDR_HI: usize = 1;
const WORD_DATA: usize = 2;
const WORD_CONTROL: usize = 3;
const ENTRY_MASKED: u32 = 1;

/// 能把一条 MSI 消息送进中断控制器的东西。
pub trait MsiSink: Send + Sync {
    fn send_msi(&self, address: u64, data: u32);
}

pub struct Msix {
    sink: Arc<dyn MsiSink>,
    /// 每个向量 4 个字，见 `WORD_*`。
    table: Box<[AtomicU32]>,
    pending: AtomicU64,
    enabled: AtomicBool,
    function_masked: AtomicBool,
}

impl Msix {
    pub fn new(vectors: usize, sink: Arc<dyn MsiSink>) -> Msix {
        assert!((1..=MAX_VECTORS).contains(&vectors), "MSI-X 向量数 {vectors} 不合法");
        // 复位后每个表项都是屏蔽的（PCI 规范）。
        let table = (0..vectors * 4)
            .map(|i| AtomicU32::new(if i % 4 == WORD_CONTROL { ENTRY_MASKED } else { 0 }))
            .collect();
        Msix {
            sink,
            table,
            pending: AtomicU64::new(0),
            enabled: AtomicBool::new(false),
            function_masked: AtomicBool::new(false),
        }
    }

    pub fn vectors(&self) -> usize {
        self.table.len() / 4
    }

    /// 向量表占的字节数。
    pub fn table_size(&self) -> u64 {
        self.vectors() as u64 * ENTRY_SIZE
    }

    /// 驱动是否打开了 MSI-X。打开后设备不再用 INTx。
    #[inline]
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    /// 客户机改了配置空间里的 Message Control。
    pub fn set_control(&self, control: u16) {
        self.enabled.store(control & CONTROL_ENABLE != 0, Ordering::SeqCst);
        self.function_masked.store(control & CONTROL_FUNCTION_MASK != 0, Ordering::SeqCst);
        self.flush_all();
    }

    /// 请求向量 `vector` 的中断。屏蔽着就先挂起，解除屏蔽时再发。越界的向量忽略。
    #[inline]
    pub fn signal(&self, vector: u16) {
        let v = vector as usize;
        if v >= self.vectors() {
            return;
        }
        if !self.masked(v) {
            self.deliver(v);
            return;
        }
        self.pending.fetch_or(1 << v, Ordering::SeqCst);
        // 挂起和解除屏蔽可能同时发生：解除的一方看挂起位时这一位可能还没置上。
        // 置位之后再看一眼屏蔽，两边至少有一方会看到对方，挂起的中断不会丢。
        if !self.masked(v) {
            self.flush(v);
        }
    }

    /// 读向量表。`offset` 相对表头，`len` 是 4 或 8。
    pub fn read_table(&self, offset: u64, len: u8) -> u64 {
        let word = |i: usize| self.table.get(i).map_or(0, |w| w.load(Ordering::SeqCst)) as u64;
        let i = (offset / 4) as usize;
        match len {
            8 => word(i) | word(i + 1) << 32,
            _ => word(i),
        }
    }

    /// 写向量表。Linux 按 4 字节写；8 字节的写拆成两个字。
    pub fn write_table(&self, offset: u64, len: u8, value: u64) {
        if !offset.is_multiple_of(4) {
            return;
        }
        let i = (offset / 4) as usize;
        self.write_word(i, value as u32);
        if len == 8 {
            self.write_word(i + 1, (value >> 32) as u32);
        }
    }

    /// 读挂起位图（PBA）。
    pub fn read_pba(&self, offset: u64, len: u8) -> u64 {
        let bits = self.pending.load(Ordering::SeqCst);
        let shifted = bits.checked_shr(offset as u32 * 8).unwrap_or(0);
        match len {
            8 => shifted,
            n => shifted & ((1u64 << (n as u32 * 8)) - 1),
        }
    }

    fn write_word(&self, i: usize, value: u32) {
        let Some(word) = self.table.get(i) else { return };
        if i % 4 == WORD_CONTROL {
            // 向量控制里只有屏蔽位是实现了的。
            let value = value & ENTRY_MASKED;
            let before = word.swap(value, Ordering::SeqCst);
            if before & ENTRY_MASKED != 0 && value & ENTRY_MASKED == 0 {
                self.flush(i / 4);
            }
        } else {
            word.store(value, Ordering::SeqCst);
        }
    }

    #[inline]
    fn masked(&self, v: usize) -> bool {
        self.function_masked.load(Ordering::SeqCst)
            || self.table[v * 4 + WORD_CONTROL].load(Ordering::SeqCst) & ENTRY_MASKED != 0
    }

    /// 发出向量 `v` 挂起着的中断（如果有，并且现在没被屏蔽）。
    fn flush(&self, v: usize) {
        if self.masked(v) {
            return;
        }
        if self.pending.fetch_and(!(1 << v), Ordering::SeqCst) & (1 << v) != 0 {
            self.deliver(v);
        }
    }

    fn flush_all(&self) {
        let mut pending = self.pending.load(Ordering::SeqCst);
        while pending != 0 {
            let v = pending.trailing_zeros() as usize;
            pending &= pending - 1;
            self.flush(v);
        }
    }

    #[inline]
    fn deliver(&self, v: usize) {
        let entry = &self.table[v * 4..v * 4 + 4];
        let address =
            entry[WORD_ADDR_LO].load(Ordering::SeqCst) as u64 | (entry[WORD_ADDR_HI].load(Ordering::SeqCst) as u64) << 32;
        // 地址是 0 说明驱动还没写这个表项，发出去只会是一次野写。
        if address != 0 {
            self.sink.send_msi(address, entry[WORD_DATA].load(Ordering::SeqCst));
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::sync::Mutex;

    /// 测试用：记录每条 MSI 消息。
    #[derive(Default)]
    pub struct RecordingMsi(pub Mutex<Vec<(u64, u32)>>);

    impl MsiSink for RecordingMsi {
        fn send_msi(&self, address: u64, data: u32) {
            self.0.lock().unwrap().push((address, data));
        }
    }

    impl RecordingMsi {
        pub fn take(&self) -> Vec<(u64, u32)> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::RecordingMsi;
    use super::*;

    fn program(m: &Msix, v: u64, address: u64, data: u32) {
        m.write_table(v * ENTRY_SIZE, 4, address & 0xffff_ffff);
        m.write_table(v * ENTRY_SIZE + 4, 4, address >> 32);
        m.write_table(v * ENTRY_SIZE + 8, 4, data as u64);
    }

    fn unmask(m: &Msix, v: u64) {
        m.write_table(v * ENTRY_SIZE + 12, 4, 0);
    }

    #[test]
    fn entries_start_masked_and_pending_fires_on_unmask() {
        let sink = Arc::new(RecordingMsi::default());
        let m = Msix::new(3, sink.clone());
        assert_eq!(m.read_table(12, 4), 1, "复位后表项是屏蔽的");
        m.set_control(CONTROL_ENABLE);
        program(&m, 1, 0x0800_0040, 170);

        m.signal(1);
        assert!(sink.take().is_empty(), "屏蔽着不能发");
        assert_eq!(m.read_pba(0, 4), 0b10, "屏蔽期间挂起");

        unmask(&m, 1);
        assert_eq!(sink.take(), vec![(0x0800_0040, 170)], "解除屏蔽时补发");
        assert_eq!(m.read_pba(0, 8), 0);

        m.signal(1);
        m.signal(7); // 越界
        assert_eq!(sink.take(), vec![(0x0800_0040, 170)]);
    }

    #[test]
    fn function_mask_holds_every_vector() {
        let sink = Arc::new(RecordingMsi::default());
        let m = Msix::new(2, sink.clone());
        program(&m, 0, 0x0800_0040, 160);
        program(&m, 1, 0x0800_0040, 161);
        unmask(&m, 0);
        unmask(&m, 1);
        m.set_control(CONTROL_ENABLE | CONTROL_FUNCTION_MASK);
        m.signal(0);
        m.signal(1);
        m.signal(1);
        assert!(sink.take().is_empty());
        m.set_control(CONTROL_ENABLE);
        assert_eq!(sink.take(), vec![(0x0800_0040, 160), (0x0800_0040, 161)], "挂起的每个向量补发一次");
    }

    #[test]
    fn unprogrammed_entry_sends_nothing_and_table_reads_back() {
        let sink = Arc::new(RecordingMsi::default());
        let m = Msix::new(1, sink.clone());
        unmask(&m, 0);
        m.signal(0);
        assert!(sink.take().is_empty());
        m.write_table(0, 8, 0x1234_5678_0800_0040);
        assert_eq!(m.read_table(0, 8), 0x1234_5678_0800_0040);
        m.write_table(12, 4, 0xffff_fffe);
        assert_eq!(m.read_table(12, 4), 0, "向量控制只有屏蔽位");
    }
}
