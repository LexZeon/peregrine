//! generic ECAM 主桥（设备树里的 `pci-host-ecam-generic`）。
//!
//! 客户机随时可以改写 BAR——Linux 启动时就会把所有设备重新分配一遍——而
//! [`Bus`](crate::bus::Bus) 建好之后不可变。所以整段 PCI 内存窗口作为一个设备挂在总线上，
//! 窗口内部再按各设备当前的 BAR 分发。总线上其它设备的查找仍然无锁，只有落进窗口的
//! 访问多拿一次读锁；写锁只在客户机改配置空间时才拿，那是冷路径。

use std::sync::{Arc, Mutex, RwLock};

use super::config::{ConfigSpace, Ids, STATUS, STATUS_INTERRUPT};
use super::{intx_line, PciDevice, INTX_LINES, SLOTS};
use crate::bus::MmioDevice;
use crate::irq::{IrqLine, IrqSink};

/// 主桥自己在 00:00.0 上的身份。照抄 QEMU 的 generic ECAM 主桥，让客户机里看到的拓扑
/// 和 Cuttlefish 官方在 QEMU 上运行时一样（第一个可用槽位是 1，GPU 在 2）。
const HOST_BRIDGE: Ids = Ids {
    vendor: 0x1b36,
    device: 0x0008,
    revision: 0,
    class: 0x06_00_00,
    subsystem_vendor: 0,
    subsystem: 0,
};

#[derive(Debug, thiserror::Error)]
pub enum PciError {
    #[error("PCI 槽位 {0} 不可用（0 号是主桥，设备只能放在 1..=31）")]
    BadSlot(u8),
    #[error("PCI 槽位 {0} 已经有设备了")]
    SlotOccupied(u8),
}

/// 主桥的一条 INTx 线。多个槽位共用，线或：只要有一个设备拉着，线就是高的。
struct SharedLine {
    line: IrqLine,
    state: Mutex<LineState>,
}

#[derive(Default)]
struct LineState {
    /// 每个槽位一位：设备想把线拉高。
    asserted: u32,
    /// 每个槽位一位：驱动通过命令寄存器关掉了这个设备的 INTx。
    disabled: u32,
}

impl SharedLine {
    fn update(&self, change: impl FnOnce(&mut LineState)) {
        // 在锁里改电平，并发的拉高和拉低就不会让线的电平和 asserted 对不上；
        // 电平没变时不调后端，省一次进内核。
        let mut s = self.state.lock().unwrap();
        let before = s.asserted & !s.disabled != 0;
        change(&mut s);
        let after = s.asserted & !s.disabled != 0;
        if before != after {
            self.line.set(after);
        }
    }
}

/// 一个槽位的 INTA 引脚。
struct IntxPin {
    shared: Arc<SharedLine>,
    bit: u32,
}

impl IntxPin {
    fn set_disabled(&self, disabled: bool) {
        self.shared.update(|s| if disabled { s.disabled |= self.bit } else { s.disabled &= !self.bit });
    }

    fn asserted(&self) -> bool {
        self.shared.state.lock().unwrap().asserted & self.bit != 0
    }
}

impl IrqSink for IntxPin {
    #[inline]
    fn set_level(&self, _intid: u32, level: bool) {
        self.shared.update(|s| if level { s.asserted |= self.bit } else { s.asserted &= !self.bit });
    }
}

#[derive(Default)]
struct Slot {
    config: Option<ConfigSpace>,
    device: Option<Arc<dyn PciDevice>>,
    pin: Option<Arc<IntxPin>>,
}

/// 主桥。先用 [`PciHost::add_device`] 把设备插好，再用 [`PciHost::into_regions`]
/// 换成挂到总线上的两段地址。
pub struct PciHost {
    window_base: u64,
    window_size: u64,
    window64: Option<(u64, u64)>,
    lines: Vec<Arc<SharedLine>>,
    slots: Vec<Slot>,
}

/// 主桥在客户机物理地址空间里占的两段。
pub struct Regions {
    /// 配置空间（ECAM），bus 0 占 1 MiB。
    pub ecam: Arc<dyn MmioDevice>,
    /// 32 位内存窗口，大小就是创建主桥时给的那段。
    pub window: Arc<dyn MmioDevice>,
    /// 64 位可预取窗口（见 [`PciHost::with_window64`]），没开时为 `None`。
    pub window64: Option<Arc<dyn MmioDevice>>,
}

impl PciHost {
    /// `window_base`/`window_size`：客户机可以把 BAR 分配进去的 32 位内存窗口。
    /// `lines`：主桥引出的中断线，槽位怎么接到它们上见 [`intx_line`]。
    pub fn new(window_base: u64, window_size: u64, lines: [IrqLine; INTX_LINES]) -> PciHost {
        let mut slots: Vec<Slot> = (0..SLOTS).map(|_| Slot::default()).collect();
        slots[0].config = Some(ConfigSpace::new(HOST_BRIDGE));
        PciHost {
            window_base,
            window_size,
            window64: None,
            lines: lines
                .into_iter()
                .map(|line| Arc::new(SharedLine { line, state: Mutex::default() }))
                .collect(),
            slots,
        }
    }

    /// 再开一个 64 位可预取窗口（在 4 GiB 以上），给大块的 64 位 BAR 用。
    pub fn with_window64(mut self, base: u64, size: u64) -> PciHost {
        self.window64 = Some((base, size));
        self
    }

    fn slot(&mut self, slot: u8) -> Result<&mut Slot, PciError> {
        if slot == 0 || slot >= SLOTS {
            return Err(PciError::BadSlot(slot));
        }
        Ok(&mut self.slots[slot as usize])
    }

    /// 槽位 `slot` 的 INTA 中断线，交给即将插进这个槽位的设备。
    pub fn intx(&mut self, slot: u8) -> Result<IrqLine, PciError> {
        let shared = self.lines[intx_line(slot, 0)].clone();
        let intid = shared.line.intid();
        let entry = self.slot(slot)?;
        let pin = entry.pin.get_or_insert_with(|| Arc::new(IntxPin { shared, bit: 1 << slot })).clone();
        Ok(IrqLine::new(pin, intid))
    }

    pub fn add_device(&mut self, slot: u8, config: ConfigSpace, device: Arc<dyn PciDevice>) -> Result<(), PciError> {
        let entry = self.slot(slot)?;
        if entry.config.is_some() {
            return Err(PciError::SlotOccupied(slot));
        }
        entry.config = Some(config);
        entry.device = Some(device);
        Ok(())
    }

    pub fn into_regions(self) -> Regions {
        let mut configs = Vec::new();
        let mut devices = Vec::new();
        let mut pins = Vec::new();
        for slot in self.slots {
            configs.push(slot.config);
            devices.push(slot.device);
            pins.push(slot.pin);
        }
        let window64 = self.window64;
        let inner = Arc::new(Inner {
            window_base: self.window_base,
            window_size: self.window_size,
            window64,
            devices,
            pins,
            state: RwLock::new(State { configs, map: Vec::new() }),
        });
        Regions {
            ecam: Arc::new(Ecam(inner.clone())),
            window: Arc::new(Window { inner: inner.clone(), base: self.window_base }),
            window64: window64.map(|(base, _)| Arc::new(Window { inner, base }) as Arc<dyn MmioDevice>),
        }
    }
}

/// 一个正在译码的 BAR。
struct Mapping {
    base: u64,
    size: u64,
    bar: usize,
    device: Arc<dyn PciDevice>,
}

struct State {
    /// 下标是槽位号。
    configs: Vec<Option<ConfigSpace>>,
    /// 当前生效的译码表，按基址升序。
    map: Vec<Mapping>,
}

impl State {
    fn remap(&mut self, inner: &Inner) {
        self.map.clear();
        let mut decoded = Vec::new();
        for (config, device) in self.configs.iter().zip(&inner.devices) {
            let (Some(config), Some(device)) = (config, device) else { continue };
            decoded.clear();
            for (bar, base, size) in config.decoded_bars() {
                // 窗口之外的地址总线不会交给我们，登记了也访问不到。
                if inner.in_window(base, size) {
                    self.map.push(Mapping { base, size, bar, device: device.clone() });
                    decoded.push((bar, base));
                }
            }
            device.bars_decoded(&decoded);
        }
        self.map.sort_by_key(|m| m.base);
    }

    #[inline]
    fn find(&self, addr: u64) -> Option<(&Mapping, u64)> {
        let pos = self.map.partition_point(|m| m.base <= addr);
        let mapping = self.map.get(pos.checked_sub(1)?)?;
        let offset = addr - mapping.base;
        (offset < mapping.size).then_some((mapping, offset))
    }
}

struct Inner {
    window_base: u64,
    window_size: u64,
    window64: Option<(u64, u64)>,
    /// 下标是槽位号；建好之后不再变。
    devices: Vec<Option<Arc<dyn PciDevice>>>,
    pins: Vec<Option<Arc<IntxPin>>>,
    state: RwLock<State>,
}

impl Inner {
    fn in_window(&self, base: u64, size: u64) -> bool {
        let inside = |(start, len): (u64, u64)| base >= start && base.saturating_add(size) <= start + len;
        inside((self.window_base, self.window_size)) || self.window64.is_some_and(inside)
    }
}

/// 没有设备应答的访问，读出来是全 1。
fn ones(len: u8) -> u64 {
    if len >= 8 {
        u64::MAX
    } else {
        (1u64 << (len * 8)) - 1
    }
}

struct Ecam(Arc<Inner>);

/// ECAM 偏移 → (槽位, 寄存器)。只有 bus 0，每个槽位只有 0 号功能。
fn decode(offset: u64) -> Option<(usize, usize)> {
    let (bus, slot, function) = (offset >> 20, (offset >> 15) & 0x1f, (offset >> 12) & 0x7);
    (bus == 0 && function == 0).then_some((slot as usize, (offset & 0xfff) as usize))
}

impl MmioDevice for Ecam {
    fn read(&self, offset: u64, len: u8) -> u64 {
        let state = self.0.state.read().unwrap();
        // 客户机靠读出全 1 的厂商号判断槽位是空的。
        let Some((slot, reg)) = decode(offset) else { return ones(len) };
        let Some(config) = &state.configs[slot] else { return ones(len) };
        let mut value = config.read(reg, len as usize);
        // 状态寄存器的中断位是引脚的实时电平，不存在配置空间里。
        if let Some(pin) = &self.0.pins[slot] {
            if (reg..reg + len as usize).contains(&STATUS) && pin.asserted() {
                value |= (STATUS_INTERRUPT as u64) << ((STATUS - reg) * 8);
            }
        }
        value
    }

    fn write(&self, offset: u64, len: u8, value: u64) {
        let Some((slot, reg)) = decode(offset) else { return };
        let mut state = self.0.state.write().unwrap();
        let Some(config) = &mut state.configs[slot] else { return };
        config.write(reg, len as usize, value);
        if let Some(pin) = &self.0.pins[slot] {
            pin.set_disabled(config.intx_disabled());
        }
        if let (Some(control), Some(device)) = (config.msix_control(), &self.0.devices[slot]) {
            device.msix_control(control);
        }
        // 写的可能是命令寄存器或 BAR。配置访问很少，不去分辨，每次都重算译码表。
        state.remap(&self.0);
    }
}

/// 一个内存窗口：总线给的偏移加上窗口基址就是客户机物理地址。
struct Window {
    inner: Arc<Inner>,
    base: u64,
}

impl MmioDevice for Window {
    #[inline]
    fn read(&self, offset: u64, len: u8) -> u64 {
        let state = self.inner.state.read().unwrap();
        match state.find(self.base + offset) {
            Some((mapping, offset)) => mapping.device.read_bar(mapping.bar, offset, len),
            None => ones(len),
        }
    }

    #[inline]
    fn write(&self, offset: u64, len: u8, value: u64) {
        let state = self.inner.state.read().unwrap();
        if let Some((mapping, offset)) = state.find(self.base + offset) {
            mapping.device.write_bar(mapping.bar, offset, len, value);
        }
    }

    #[inline]
    fn uses_write_value(&self, offset: u64) -> bool {
        let state = self.inner.state.read().unwrap();
        state
            .find(self.base + offset)
            .is_none_or(|(mapping, offset)| mapping.device.uses_bar_write_value(mapping.bar, offset))
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! 扮演客户机里的 PCI 核心：通过总线访问 ECAM，做枚举、BAR 探测和分配。
    use super::*;
    use crate::bus::Bus;
    use crate::irq::testing::RecordingSink;

    pub const ECAM_BASE: u64 = 0x3f00_0000;
    pub const WINDOW_BASE: u64 = 0x1000_0000;
    pub const WINDOW_SIZE: u64 = 0x2eff_0000;
    /// 第 `line` 条中断线在测试里用的 INTID。
    pub const fn intx_intid(line: usize) -> u32 {
        128 + line as u32
    }

    pub fn host(sink: &Arc<RecordingSink>) -> PciHost {
        PciHost::new(WINDOW_BASE, WINDOW_SIZE, std::array::from_fn(|line| sink.line(intx_intid(line))))
    }

    /// 把主桥的两段挂到一条新总线上。
    pub fn bus(host: PciHost) -> Bus {
        let regions = host.into_regions();
        let mut bus = Bus::new();
        bus.insert(ECAM_BASE, 1 << 20, regions.ecam).unwrap();
        bus.insert(WINDOW_BASE, WINDOW_SIZE, regions.window).unwrap();
        bus
    }

    pub fn config_addr(slot: u8, function: u8, reg: u64) -> u64 {
        ECAM_BASE + ((slot as u64) << 15) + ((function as u64) << 12) + reg
    }

    pub fn config_read(bus: &Bus, slot: u8, reg: u64, len: u8) -> u64 {
        bus.read(config_addr(slot, 0, reg), len).unwrap()
    }

    pub fn config_write(bus: &Bus, slot: u8, reg: u64, len: u8, value: u64) {
        assert!(bus.write(config_addr(slot, 0, reg), len, value));
    }

    /// 像 Linux 那样探测 BAR 的大小：写全 1、读回、恢复原值。0 表示没有这个 BAR。
    pub fn probe_bar(bus: &Bus, slot: u8, bar: u64) -> u64 {
        let reg = 0x10 + bar * 4;
        let original = config_read(bus, slot, reg, 4);
        config_write(bus, slot, reg, 4, 0xffff_ffff);
        let mask = config_read(bus, slot, reg, 4) & !0xf;
        config_write(bus, slot, reg, 4, original);
        if mask == 0 {
            0
        } else {
            (!mask & 0xffff_ffff) + 1
        }
    }

    /// 给 BAR 分配地址并打开内存译码。
    pub fn assign_bar(bus: &Bus, slot: u8, bar: u64, addr: u64) {
        config_write(bus, slot, 0x10 + bar * 4, 4, addr);
        let command = config_read(bus, slot, 0x04, 2);
        config_write(bus, slot, 0x04, 2, command | 0x2);
    }

    /// 遍历 capability 链，返回每一项的 (偏移, ID)。
    pub fn capabilities(bus: &Bus, slot: u8) -> Vec<(u64, u8)> {
        let mut found = Vec::new();
        if config_read(bus, slot, 0x06, 2) & 0x10 == 0 {
            return found;
        }
        let mut at = config_read(bus, slot, 0x34, 1) & !3;
        while at != 0 {
            assert!(found.len() < 48, "capability 链成环");
            found.push((at, config_read(bus, slot, at, 1) as u8));
            at = config_read(bus, slot, at + 1, 1) & !3;
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::bus::Bus;
    use crate::irq::testing::RecordingSink;
    use crate::pci::config::CAP_ID_VENDOR;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 每个 BAR 一个寄存器的假设备：读出「最后写入的值 + 偏移」。
    #[derive(Default)]
    struct Scratch([AtomicU64; 2]);

    impl PciDevice for Scratch {
        fn read_bar(&self, bar: usize, offset: u64, _len: u8) -> u64 {
            self.0[bar].load(Ordering::Relaxed) + offset
        }
        fn write_bar(&self, bar: usize, _offset: u64, _len: u8, value: u64) {
            self.0[bar].store(value, Ordering::Relaxed);
        }
    }

    fn scratch_config(device: u16) -> ConfigSpace {
        let mut config = ConfigSpace::new(Ids {
            vendor: 0x1234,
            device,
            revision: 1,
            class: 0xff_00_00,
            subsystem_vendor: 0,
            subsystem: 0,
        });
        config.add_memory_bar(0, 0x1000);
        config.add_memory_bar(1, 0x4000);
        config.set_interrupt_pin(1);
        config
    }

    #[test]
    fn a_64_bit_bar_is_reached_through_the_64_bit_window() {
        const W64: u64 = 0x8_0000_0000;
        const BAR: u64 = W64 + (1 << 30);
        let sink = Arc::new(RecordingSink::default());
        let mut host = host(&sink).with_window64(W64, 0x8_0000_0000);
        let mut config = ConfigSpace::new(Ids {
            vendor: 0x1234,
            device: 0xcccc,
            revision: 1,
            class: 0xff_00_00,
            subsystem_vendor: 0,
            subsystem: 0,
        });
        config.add_memory_bar64(0, 1 << 30);
        host.add_device(4, config, Arc::new(Scratch::default())).unwrap();
        let regions = host.into_regions();
        let mut bus = Bus::new();
        bus.insert(ECAM_BASE, 1 << 20, regions.ecam).unwrap();
        bus.insert(WINDOW_BASE, WINDOW_SIZE, regions.window).unwrap();
        bus.insert(W64, 0x8_0000_0000, regions.window64.expect("开了 64 位窗口")).unwrap();

        // 像 Linux 那样写低、高两半，再打开内存译码。
        config_write(&bus, 4, 0x10, 4, BAR & 0xffff_ffff);
        config_write(&bus, 4, 0x14, 4, BAR >> 32);
        config_write(&bus, 4, 0x04, 2, 0x2);
        assert!(bus.write(BAR + 8, 4, 0x55));
        assert_eq!(bus.read(BAR + 0x10, 4), Some(0x55 + 0x10), "访问落到 BAR0、偏移相对 BAR 基址");
        assert_eq!(bus.read(W64, 4), Some(0xffff_ffff), "窗口里没人认领的地址读作全 1");
    }

    #[test]
    fn enumeration_finds_exactly_the_plugged_devices() {
        let sink = Arc::new(RecordingSink::default());
        let mut host = host(&sink);
        let mut config = scratch_config(0xaaaa);
        config.add_capability(CAP_ID_VENDOR, &[6, 1, 2, 3, 4]);
        config.add_capability(0x11, &[0, 0]);
        host.add_device(3, config, Arc::new(Scratch::default())).unwrap();
        host.add_device(31, scratch_config(0xbbbb), Arc::new(Scratch::default())).unwrap();
        let mut plug = |slot| host.add_device(slot, scratch_config(0), Arc::new(Scratch::default()));
        assert!(matches!(plug(3), Err(PciError::SlotOccupied(3))));
        assert!(matches!(plug(0), Err(PciError::BadSlot(0))));
        assert!(matches!(plug(32), Err(PciError::BadSlot(32))));
        let bus = bus(host);

        // 像内核一样扫一遍 bus 0：厂商号全 1 就是空槽。
        let found: Vec<(u8, u64)> = (0..SLOTS)
            .filter_map(|slot| {
                let id = config_read(&bus, slot, 0, 4);
                (id & 0xffff != 0xffff).then_some((slot, id))
            })
            .collect();
        assert_eq!(found, vec![(0, 0x0008_1b36), (3, 0xaaaa_1234), (31, 0xbbbb_1234)]);
        assert_eq!(config_read(&bus, 0, 0x0a, 2), 0x0600, "0 号槽是主桥");
        assert_eq!(config_read(&bus, 5, 0, 2), 0xffff);
        // 每槽只有 0 号功能。
        assert_eq!(bus.read(config_addr(3, 1, 0), 4), Some(0xffff_ffff));
        // 往空槽写不能出事。
        config_write(&bus, 5, 0x04, 2, 0xffff);

        assert_eq!(config_read(&bus, 3, 0x3d, 1), 1, "中断引脚是 INTA");
        assert_eq!(capabilities(&bus, 3).iter().map(|c| c.1).collect::<Vec<_>>(), vec![CAP_ID_VENDOR, 0x11]);
        assert!(capabilities(&bus, 31).is_empty());
        assert!(capabilities(&bus, 0).is_empty());
    }

    #[test]
    fn bars_decode_where_the_guest_puts_them() {
        let sink = Arc::new(RecordingSink::default());
        let mut host = host(&sink);
        host.add_device(1, scratch_config(1), Arc::new(Scratch::default())).unwrap();
        host.add_device(2, scratch_config(2), Arc::new(Scratch::default())).unwrap();
        let bus = bus(host);

        assert_eq!(probe_bar(&bus, 1, 0), 0x1000);
        assert_eq!(probe_bar(&bus, 1, 1), 0x4000);
        assert_eq!(probe_bar(&bus, 1, 2), 0, "没实现的 BAR 探测出来是 0");
        assert_eq!(probe_bar(&bus, 0, 0), 0, "主桥没有 BAR");

        // 地址写进去了但内存译码还没开：窗口里没有设备应答。
        config_write(&bus, 1, 0x10, 4, 0x1000_0000);
        assert_eq!(bus.read(0x1000_0000, 4), Some(0xffff_ffff));
        assert!(bus.write(0x1000_0000, 4, 5), "没人认领的写被窗口吞掉");

        assign_bar(&bus, 1, 0, 0x1000_0000);
        assign_bar(&bus, 1, 1, 0x1000_4000);
        assign_bar(&bus, 2, 0, 0x1000_1000);
        assert!(bus.write(0x1000_0000, 4, 100));
        assert!(bus.write(0x1000_4000, 4, 200));
        assert!(bus.write(0x1000_1000, 4, 300));
        assert_eq!(bus.read(0x1000_0ffc, 4), Some(100 + 0xffc));
        assert_eq!(bus.read(0x1000_7ffc, 4), Some(200 + 0x3ffc));
        assert_eq!(bus.read(0x1000_1004, 4), Some(304));
        assert_eq!(bus.read(0x1000_2000, 4), Some(0xffff_ffff), "BAR 之间的空隙没有设备");
        assert_eq!(bus.read(0x1000_8000, 4), Some(0xffff_ffff));

        // 客户机把 BAR 挪到别处：旧地址失效，新地址生效，设备状态跟着走。
        config_write(&bus, 1, 0x10, 4, 0x2000_0000);
        assert_eq!(bus.read(0x1000_0000, 4), Some(0xffff_ffff));
        assert_eq!(bus.read(0x2000_0008, 4), Some(108));
        assert_eq!(config_read(&bus, 1, 0x10, 4), 0x2000_0000);

        // 探测期间内核会先关掉译码。
        config_write(&bus, 1, 0x04, 2, 0);
        assert_eq!(bus.read(0x2000_0008, 4), Some(0xffff_ffff));
        assert_eq!(bus.read(0x1000_4000, 4), Some(0xffff_ffff));
        assert_eq!(bus.read(0x1000_1000, 4), Some(300), "别的设备不受影响");
        config_write(&bus, 1, 0x04, 2, 0x2);
        assert_eq!(bus.read(0x2000_0008, 4), Some(108));

        // 分到窗口外面的 BAR 等于没分。
        config_write(&bus, 2, 0x10, 4, 0x8000_0000);
        assert_eq!(bus.read(0x1000_1000, 4), Some(0xffff_ffff));
    }

    #[test]
    fn every_slot_has_its_own_interrupt_line() {
        let sink = Arc::new(RecordingSink::default());
        let mut host = host(&sink);
        let (a, b) = (host.intx(1).unwrap(), host.intx(5).unwrap());
        let (line_a, line_b) = (intx_intid(1), intx_intid(5));
        assert_eq!((a.intid(), b.intid()), (line_a, line_b));
        for (slot, id) in [(1, 1), (5, 5)] {
            host.add_device(slot, scratch_config(id), Arc::new(Scratch::default())).unwrap();
        }
        let bus = bus(host);
        let events = || sink.0.lock().unwrap().clone();

        a.set(true);
        a.set(true);
        assert_eq!(events(), vec![(line_a, true)], "线已经是高的，不必再通知中断控制器");
        assert!(!sink.level(line_b), "各走各的线");
        assert_ne!(config_read(&bus, 1, 0x06, 2) & 0x8, 0, "状态寄存器的中断位跟着引脚走");
        assert_eq!(config_read(&bus, 5, 0x06, 2) & 0x8, 0);
        a.set(false);
        assert!(!sink.level(line_a));
        assert_eq!(config_read(&bus, 1, 0x06, 2) & 0x8, 0);

        // 命令寄存器的 INTx 禁止位把这个设备从线上摘掉，解除后电平恢复。
        b.set(true);
        assert!(sink.level(line_b));
        config_write(&bus, 5, 0x04, 2, 0x400);
        assert!(!sink.level(line_b));
        assert_ne!(config_read(&bus, 5, 0x06, 2) & 0x8, 0, "引脚状态不受禁止位影响");
        config_write(&bus, 5, 0x04, 2, 0);
        assert!(sink.level(line_b));
    }
}
