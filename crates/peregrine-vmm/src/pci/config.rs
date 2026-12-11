//! 0 型（非桥）设备的 256 字节配置空间。
//!
//! 哪些位可写用一张掩码表描述，驱动的写入按掩码合并。BAR 探测（写全 1 再读回）
//! 因此不需要特殊处理：BAR 里只有「大小以上」的地址位可写，读回来的就是大小。

pub const SIZE: usize = 256;
pub const NUM_BARS: usize = 6;

/// 厂商自定义 capability 的 ID（virtio-pci 的几个结构都用它）。
pub const CAP_ID_VENDOR: u8 = 0x09;

const VENDOR_ID: usize = 0x00;
const DEVICE_ID: usize = 0x02;
const COMMAND: usize = 0x04;
pub(super) const STATUS: usize = 0x06;
const REVISION: usize = 0x08;
const CLASS: usize = 0x09;
const BAR0: usize = 0x10;
const SUBSYSTEM_VENDOR_ID: usize = 0x2c;
const SUBSYSTEM_ID: usize = 0x2e;
const CAP_POINTER: usize = 0x34;
const INTERRUPT_LINE: usize = 0x3c;
const INTERRUPT_PIN: usize = 0x3d;
/// capability 从标准头之后开始放。
const FIRST_CAP: usize = 0x40;

const COMMAND_IO: u16 = 1 << 0;
const COMMAND_MEMORY: u16 = 1 << 1;
const COMMAND_BUS_MASTER: u16 = 1 << 2;
const COMMAND_INTX_DISABLE: u16 = 1 << 10;
pub(super) const STATUS_INTERRUPT: u16 = 1 << 3;
const STATUS_CAP_LIST: u16 = 1 << 4;

/// 标准头里的身份字段。
#[derive(Clone, Copy, Debug)]
pub struct Ids {
    pub vendor: u16,
    pub device: u16,
    pub revision: u8,
    /// 基类、子类、编程接口，从高到低各占一字节。
    pub class: u32,
    pub subsystem_vendor: u16,
    pub subsystem: u16,
}

#[derive(Clone)]
pub struct ConfigSpace {
    bytes: [u8; SIZE],
    /// 每个字节里驱动可写的位，其余只读。
    writable: [u8; SIZE],
    /// 0 表示没有这个 BAR（64 位 BAR 的高半个槽位也记 0）。
    bar_sizes: [u64; NUM_BARS],
    /// 这个槽位是 64 位 BAR 的低半个。
    bar64: [bool; NUM_BARS],
    /// capability 链尾的偏移，0 表示链还是空的。
    last_cap: usize,
    next_cap: usize,
    /// MSI-X capability 的偏移。
    msix_cap: Option<usize>,
}

impl ConfigSpace {
    pub fn new(ids: Ids) -> ConfigSpace {
        let mut c = ConfigSpace {
            bytes: [0; SIZE],
            writable: [0; SIZE],
            bar_sizes: [0; NUM_BARS],
            bar64: [false; NUM_BARS],
            last_cap: 0,
            next_cap: FIRST_CAP,
            msix_cap: None,
        };
        c.set16(VENDOR_ID, ids.vendor);
        c.set16(DEVICE_ID, ids.device);
        c.bytes[REVISION] = ids.revision;
        c.bytes[CLASS..CLASS + 3].copy_from_slice(&ids.class.to_le_bytes()[..3]);
        c.set16(SUBSYSTEM_VENDOR_ID, ids.subsystem_vendor);
        c.set16(SUBSYSTEM_ID, ids.subsystem);
        let command = COMMAND_IO | COMMAND_MEMORY | COMMAND_BUS_MASTER | COMMAND_INTX_DISABLE;
        c.writable[COMMAND..COMMAND + 2].copy_from_slice(&command.to_le_bytes());
        // 中断线寄存器只是给系统软件记事用的，硬件不解释它。
        c.writable[INTERRUPT_LINE] = 0xff;
        c
    }

    /// 声明一个 32 位、不可预取的内存 BAR。
    pub fn add_memory_bar(&mut self, index: usize, size: u32) {
        assert!(
            index < NUM_BARS && size.is_power_of_two() && size >= 16,
            "BAR{index} 的大小 {size:#x} 不合法"
        );
        self.bar_sizes[index] = size as u64;
        // 低位（含类型标志）恒为 0，正好表示「32 位、不可预取、内存」。
        let at = BAR0 + index * 4;
        self.writable[at..at + 4].copy_from_slice(&(!(size - 1)).to_le_bytes());
    }

    /// 声明一个 64 位、可预取的内存 BAR，占 `index` 和 `index + 1` 两个槽位。
    /// 给大块的、像内存一样用的区域（比如 virtio 的共享内存区），客户机会把它放进 64 位窗口。
    pub fn add_memory_bar64(&mut self, index: usize, size: u64) {
        assert!(index + 1 < NUM_BARS && size.is_power_of_two() && size >= 16, "BAR{index} 的大小 {size:#x} 不合法");
        self.bar_sizes[index] = size;
        self.bar64[index] = true;
        let at = BAR0 + index * 4;
        // 类型位：bit 2..1 = 0b10（64 位），bit 3 = 可预取。只读，驱动写不掉。
        self.bytes[at] = 0x0c;
        let mask = !(size - 1);
        self.writable[at..at + 4].copy_from_slice(&((mask as u32) & !0xf).to_le_bytes());
        self.writable[at + 4..at + 8].copy_from_slice(&((mask >> 32) as u32).to_le_bytes());
    }

    /// 在 capability 链尾追加一项，返回它的偏移。`body` 是 ID 和 next 指针之后的内容。
    pub fn add_capability(&mut self, id: u8, body: &[u8]) -> usize {
        let at = self.next_cap;
        let end = at + 2 + body.len();
        assert!(end <= SIZE, "配置空间放不下更多 capability");
        self.bytes[at] = id;
        self.bytes[at + 2..end].copy_from_slice(body);
        if self.last_cap == 0 {
            self.bytes[CAP_POINTER] = at as u8;
            self.set16(STATUS, self.get16(STATUS) | STATUS_CAP_LIST);
        } else {
            self.bytes[self.last_cap + 1] = at as u8;
        }
        self.last_cap = at;
        // 规范要求每项按 4 字节对齐。
        self.next_cap = end.next_multiple_of(4);
        at
    }

    /// 声明 MSI-X：`vectors` 个向量，向量表和挂起位图都在 BAR `bar` 里的给定偏移处。
    pub fn add_msix_capability(&mut self, vectors: u16, bar: u8, table_offset: u32, pba_offset: u32) {
        assert!(self.msix_cap.is_none(), "MSI-X capability 只能有一个");
        assert!(table_offset.is_multiple_of(8) && pba_offset.is_multiple_of(8) && bar < NUM_BARS as u8);
        // Message Control（表大小减一，使能和全局屏蔽两位可写）、Table Offset/BIR、PBA Offset/BIR。
        let mut body = Vec::with_capacity(10);
        body.extend_from_slice(&(vectors - 1).to_le_bytes());
        body.extend_from_slice(&(table_offset | bar as u32).to_le_bytes());
        body.extend_from_slice(&(pba_offset | bar as u32).to_le_bytes());
        let at = self.add_capability(super::msix::CAP_ID_MSIX, &body);
        self.writable[at + 3] = ((super::msix::CONTROL_ENABLE | super::msix::CONTROL_FUNCTION_MASK) >> 8) as u8;
        self.msix_cap = Some(at);
    }

    /// MSI-X 的 Message Control 当前值。没有声明 MSI-X 时是 `None`。
    pub fn msix_control(&self) -> Option<u16> {
        self.msix_cap.map(|at| self.get16(at + 2))
    }

    /// 声明设备用哪根中断引脚：1 = INTA … 4 = INTD，0 = 不用中断。
    pub fn set_interrupt_pin(&mut self, pin: u8) {
        self.bytes[INTERRUPT_PIN] = pin;
    }

    /// 小端读 `len` 字节。256 字节之外（PCIe 扩展配置空间）读作 0，即没有扩展 capability。
    pub fn read(&self, offset: usize, len: usize) -> u64 {
        let mut buf = [0u8; 8];
        for (i, byte) in buf.iter_mut().enumerate().take(len) {
            *byte = self.bytes.get(offset + i).copied().unwrap_or(0);
        }
        u64::from_le_bytes(buf)
    }

    pub fn write(&mut self, offset: usize, len: usize, value: u64) {
        for (i, byte) in value.to_le_bytes().into_iter().enumerate().take(len) {
            let at = offset + i;
            if at >= SIZE {
                break;
            }
            let mask = self.writable[at];
            self.bytes[at] = (self.bytes[at] & !mask) | (byte & mask);
        }
    }

    /// 驱动是否通过命令寄存器禁止了 INTx。
    pub fn intx_disabled(&self) -> bool {
        self.get16(COMMAND) & COMMAND_INTX_DISABLE != 0
    }

    /// 当前在译码的 BAR：(序号, 基址, 大小)。命令寄存器的内存使能位关着时一个也没有。
    pub fn decoded_bars(&self) -> impl Iterator<Item = (usize, u64, u64)> + '_ {
        let enabled = self.get16(COMMAND) & COMMAND_MEMORY != 0;
        self.bar_sizes.iter().enumerate().filter(move |(_, size)| enabled && **size != 0).map(|(index, size)| {
            let at = BAR0 + index * 4;
            let low = u32::from_le_bytes(self.bytes[at..at + 4].try_into().unwrap()) & !0xf;
            let high =
                if self.bar64[index] { u32::from_le_bytes(self.bytes[at + 4..at + 8].try_into().unwrap()) } else { 0 };
            (index, (high as u64) << 32 | low as u64, *size)
        })
    }

    fn get16(&self, offset: usize) -> u16 {
        u16::from_le_bytes([self.bytes[offset], self.bytes[offset + 1]])
    }

    fn set16(&mut self, offset: usize, value: u16) {
        self.bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ConfigSpace {
        ConfigSpace::new(Ids {
            vendor: 0x1af4,
            device: 0x1042,
            revision: 1,
            class: 0x01_00_00,
            subsystem_vendor: 0x1af4,
            subsystem: 2,
        })
    }

    #[test]
    fn header_fields_are_read_only() {
        let mut c = sample();
        assert_eq!(c.read(0x00, 4), 0x1042_1af4);
        assert_eq!(c.read(0x08, 4), 0x0100_0001, "class 在高三字节，revision 在最低字节");
        assert_eq!(c.read(0x2c, 4), 0x0002_1af4);
        c.write(0x00, 4, 0xffff_ffff);
        c.write(0x08, 4, 0);
        assert_eq!(c.read(0x00, 4), 0x1042_1af4);
        assert_eq!(c.read(0x08, 4), 0x0100_0001);
        // 命令寄存器只有实现了的位能写进去。
        c.write(COMMAND, 2, 0xffff);
        assert_eq!(c.read(COMMAND, 2), 0x0407);
        assert_eq!(c.read(0x100, 4), 0, "扩展配置空间读作 0");
    }

    #[test]
    fn bar_probe_reports_size_and_gates_decode_on_command() {
        let mut c = sample();
        c.add_memory_bar(0, 0x4000);
        c.write(BAR0, 4, 0xffff_ffff);
        assert_eq!(c.read(BAR0, 4), 0xffff_c000, "写全 1 读回的是大小掩码");
        assert_eq!(c.read(BAR0 + 4, 4), 0, "没声明的 BAR 恒为 0");
        c.write(BAR0 + 4, 4, 0xffff_ffff);
        assert_eq!(c.read(BAR0 + 4, 4), 0);

        c.write(BAR0, 4, 0x1001_4000);
        assert_eq!(c.decoded_bars().count(), 0, "内存使能位没开时不译码");
        c.write(COMMAND, 2, COMMAND_MEMORY as u64);
        assert_eq!(c.decoded_bars().collect::<Vec<_>>(), vec![(0, 0x1001_4000, 0x4000)]);
        // 按字节改写也要生效（配置空间允许 1/2/4 字节访问）。
        c.write(BAR0 + 3, 1, 0x20);
        assert_eq!(c.decoded_bars().collect::<Vec<_>>(), vec![(0, 0x2001_4000, 0x4000)]);
    }

    #[test]
    fn a_64_bit_bar_spans_two_slots() {
        let mut c = sample();
        c.add_memory_bar64(2, 8 << 30);
        let (lo, hi) = (BAR0 + 8, BAR0 + 12);
        assert_eq!(c.read(lo, 4), 0x0c, "类型位：64 位、可预取");
        c.write(lo, 4, 0xffff_ffff);
        c.write(hi, 4, 0xffff_ffff);
        assert_eq!(c.read(lo, 4), 0x0000_000c, "8 GiB 的 BAR 低 32 位全是大小以内的位");
        assert_eq!(c.read(hi, 4), 0xffff_fffe);
        c.write(lo, 4, 0);
        c.write(hi, 4, 0x8);
        c.write(COMMAND, 2, COMMAND_MEMORY as u64);
        assert_eq!(c.decoded_bars().collect::<Vec<_>>(), vec![(2, 0x8_0000_0000, 8 << 30)], "高半个槽位不单独译码");
    }

    #[test]
    fn capabilities_form_a_chain() {
        let mut c = sample();
        assert_eq!(c.read(STATUS, 2) & STATUS_CAP_LIST as u64, 0);
        assert_eq!(c.read(CAP_POINTER, 1), 0);
        let first = c.add_capability(CAP_ID_VENDOR, &[0x10, 1, 0, 0, 0]);
        let second = c.add_capability(CAP_ID_VENDOR, &[0x08, 2]);
        assert_ne!(c.read(STATUS, 2) & STATUS_CAP_LIST as u64, 0);
        assert_eq!(c.read(CAP_POINTER, 1) as usize, first);
        assert_eq!(first % 4, 0);
        assert_eq!(second % 4, 0);
        assert_eq!(c.read(first, 1), CAP_ID_VENDOR as u64);
        assert_eq!(c.read(first + 1, 1) as usize, second);
        assert_eq!(c.read(first + 3, 1), 1);
        assert_eq!(c.read(second + 1, 1), 0, "链尾的 next 是 0");
    }

    #[test]
    fn msix_capability_exposes_only_enable_and_mask() {
        let mut c = sample();
        assert_eq!(c.msix_control(), None);
        c.add_msix_capability(5, 0, 0x1800, 0x1c00);
        let at = c.read(CAP_POINTER, 1) as usize;
        assert_eq!(c.read(at, 1), 0x11);
        assert_eq!(c.read(at + 2, 2), 4, "表大小字段是向量数减一");
        assert_eq!(c.read(at + 4, 4), 0x1800);
        assert_eq!(c.read(at + 8, 4), 0x1c00);
        c.write(at + 2, 2, 0xffff);
        assert_eq!(c.msix_control(), Some(0xc004), "只有使能和全局屏蔽可写");
        c.write(at + 4, 4, 0);
        assert_eq!(c.read(at + 4, 4), 0x1800, "表的位置只读");
    }
}
