//! virtio-pci 传输层（virtio 1.x「现代」设备，不兼容 legacy 驱动）。
//!
//! 和 [`super::mmio`] 并列，包的是同一个 [`VirtioDevice`]；特性协商、队列配置、状态机、
//! 复位的语义与它保持一致。
//!
//! 中断有两种。INTx：驱动读 ISR 寄存器即确认并撤销中断线，每次中断都要陷出来读一次。
//! MSI-X（创建时给了 [`MsiSink`] 才有）：配置变化一个向量、每个队列一个向量，
//! 驱动不用再读 ISR，各队列的中断也可以送到不同的核上。
//!
//! 所有结构都放在 BAR0 里：
//!
//! ```text
//! 0x0000  common cfg
//! 0x1000  ISR
//! 0x1800  MSI-X 向量表（最多 64 项）
//! 0x1c00  MSI-X 挂起位图
//! 0x2000  设备配置空间
//! 0x3000  notify（每个队列 4 字节）
//! ```
//!
//! 设备要共享内存区时（[`VirtioDevice::shared_memory`]），它单独占 BAR2（64 位、可预取）。

use std::sync::{Arc, Mutex};

use super::queue::Queue;
use super::{
    device_type, feature, Activation, GuestMapper, SharedMemory, VirtioDevice, VirtioIrq, VirtioMsix, MSIX_NO_VECTOR,
};
use crate::irq::IrqLine;
use crate::mem::GuestMemory;
use crate::pci::config::CAP_ID_VENDOR;
use crate::pci::msix::{self, Msix, MsiSink};
use crate::pci::{ConfigSpace, Ids, PciDevice};
use crate::wake::Doorbells;

const VENDOR_ID: u16 = 0x1af4;
/// 现代设备的设备号是这个基数加 virtio 设备类型。
const DEVICE_ID_BASE: u16 = 0x1040;

const BAR: usize = 0;
const BAR_SIZE: u32 = 0x4000;
const REGION_SIZE: u32 = 0x1000;
const COMMON_OFFSET: u64 = 0x0000;
const ISR_OFFSET: u64 = 0x1000;
/// ISR 只有一个字节，那一页的后半段留给 MSI-X。
const ISR_REGION_SIZE: u32 = 0x800;
const MSIX_TABLE_OFFSET: u64 = 0x1800;
const MSIX_PBA_OFFSET: u64 = 0x1c00;
const DEVICE_OFFSET: u64 = 0x2000;
/// notify 放在 BAR 的最后一段，热路径上一次比较就能认出来。
const NOTIFY_OFFSET: u64 = 0x3000;
/// 第 n 个队列的通知地址是 `NOTIFY_OFFSET + n * NOTIFY_MULTIPLIER`。
const NOTIFY_MULTIPLIER: u32 = 4;

// virtio_pci_cap.cfg_type
const CAP_COMMON: u8 = 1;
const CAP_NOTIFY: u8 = 2;
const CAP_ISR: u8 = 3;
const CAP_DEVICE: u8 = 4;
const CAP_SHARED_MEMORY: u8 = 8;

/// 共享内存区所在的 BAR（64 位，占 2、3 两个槽位）。
const SHM_BAR: usize = 2;

// common cfg 里的寄存器。
const REG_DEVICE_FEATURE_SELECT: u64 = 0x00;
const REG_DEVICE_FEATURE: u64 = 0x04;
const REG_DRIVER_FEATURE_SELECT: u64 = 0x08;
const REG_DRIVER_FEATURE: u64 = 0x0c;
const REG_CONFIG_MSIX_VECTOR: u64 = 0x10;
const REG_NUM_QUEUES: u64 = 0x12;
const REG_DEVICE_STATUS: u64 = 0x14;
const REG_CONFIG_GENERATION: u64 = 0x15;
const REG_QUEUE_SELECT: u64 = 0x16;
const REG_QUEUE_SIZE: u64 = 0x18;
const REG_QUEUE_MSIX_VECTOR: u64 = 0x1a;
const REG_QUEUE_ENABLE: u64 = 0x1c;
const REG_QUEUE_NOTIFY_OFF: u64 = 0x1e;
const REG_QUEUE_DESC_LOW: u64 = 0x20;
const REG_QUEUE_DESC_HIGH: u64 = 0x24;
const REG_QUEUE_AVAIL_LOW: u64 = 0x28;
const REG_QUEUE_AVAIL_HIGH: u64 = 0x2c;
const REG_QUEUE_USED_LOW: u64 = 0x30;
const REG_QUEUE_USED_HIGH: u64 = 0x34;

const STATUS_DRIVER_OK: u32 = 4;
const STATUS_FEATURES_OK: u32 = 8;
const STATUS_FAILED: u32 = 0x80;

struct QueueRegs {
    num: u16,
    ready: bool,
    desc: u64,
    avail: u64,
    used: u64,
}

struct State {
    device: Box<dyn VirtioDevice>,
    device_features: u64,
    driver_features: u64,
    device_features_sel: u32,
    driver_features_sel: u32,
    queue_sel: u32,
    queues: Vec<QueueRegs>,
    status: u32,
    activated: bool,
    /// BAR0 当前的客户机物理地址（不译码时为 `None`），主桥告诉我们的。
    bar0: Option<u64>,
    /// 共享内存区 BAR 当前的客户机物理地址。
    shm_base: Option<u64>,
    /// 已登记的门铃（见 [`VirtioPci::with_doorbells`]），丢掉即撤销。
    bells: Vec<Box<dyn Send>>,
}

pub struct VirtioPci {
    state: Mutex<State>,
    irq: VirtioIrq,
    msix: Option<Arc<VirtioMsix>>,
    mem: GuestMemory,
    device_type: u32,
    queue_max: Vec<u16>,
    doorbells: Option<Arc<dyn Doorbells>>,
    /// 设备要的共享内存区：(shmid, 字节数)。
    shm: Option<(u8, u64)>,
    mapper: Option<Arc<dyn GuestMapper>>,
}

/// 复位后的队列寄存器：长度从上限开始，驱动只能往小了改。
fn fresh_queues(queue_max: &[u16]) -> Vec<QueueRegs> {
    queue_max.iter().map(|&num| QueueRegs { num, ready: false, desc: 0, avail: 0, used: 0 }).collect()
}

impl VirtioPci {
    /// `line` 是设备所在槽位的 INTA（见 [`crate::pci::PciHost::intx`]）。
    /// `msi` 给了就声明 MSI-X：每个队列一个向量，再加一个给配置变化。
    pub fn new(
        device: Box<dyn VirtioDevice>,
        mem: GuestMemory,
        line: IrqLine,
        msi: Option<Arc<dyn MsiSink>>,
    ) -> VirtioPci {
        let queue_max = device.queue_sizes().to_vec();
        let device_features =
            device.features() | feature::VERSION_1 | feature::RING_INDIRECT_DESC | feature::RING_EVENT_IDX;
        let msix = msi.map(|sink| {
            let vectors = (queue_max.len() + 1).min(msix::MAX_VECTORS);
            Arc::new(VirtioMsix::new(Msix::new(vectors, sink), queue_max.len()))
        });
        let irq = match &msix {
            Some(m) => VirtioIrq::with_msix(line, m.clone()),
            None => VirtioIrq::new(line),
        };
        let shm = device.shared_memory();
        VirtioPci {
            shm,
            mapper: None,
            device_type: device.device_type(),
            irq,
            msix,
            mem,
            state: Mutex::new(State {
                device,
                device_features,
                driver_features: 0,
                device_features_sel: 0,
                driver_features_sel: 0,
                queue_sel: 0,
                queues: fresh_queues(&queue_max),
                status: 0,
                activated: false,
                bar0: None,
                shm_base: None,
                bells: Vec::new(),
            }),
            queue_max,
            doorbells: None,
        }
    }

    /// 设备激活后，把「只是拍醒工作线程」的队列（见 [`VirtioDevice::queue_wake`]）的通知地址登记成门铃：
    /// 客户机的通知不再陷出到 VMM。
    pub fn with_doorbells(mut self, doorbells: Option<Arc<dyn Doorbells>>) -> VirtioPci {
        self.doorbells = doorbells;
        self
    }

    /// 设备有共享内存区时，用它往客户机里映射主机内存。没给的话共享内存区不提供给设备。
    pub fn with_mapper(mut self, mapper: Option<Arc<dyn GuestMapper>>) -> VirtioPci {
        self.mapper = mapper;
        self
    }

    /// 按当前的激活状态和 BAR0 地址重新登记门铃。
    fn ring_doorbells(&self, s: &mut State) {
        s.bells.clear();
        let (Some(doorbells), Some(base), true) = (&self.doorbells, s.bar0, s.activated) else { return };
        for queue in 0..self.queue_max.len() as u16 {
            if let Some(wake) = s.device.queue_wake(queue) {
                let gpa = base + NOTIFY_OFFSET + queue as u64 * NOTIFY_MULTIPLIER as u64;
                if let Some(bell) = doorbells.register(gpa, &wake) {
                    s.bells.push(bell);
                }
            }
        }
    }

    /// 这个设备的 PCI 配置空间：身份、BAR0，以及指向 BAR0 里四个结构的 capability。
    pub fn config_space(&self) -> ConfigSpace {
        let mut config = ConfigSpace::new(Ids {
            vendor: VENDOR_ID,
            device: DEVICE_ID_BASE + self.device_type as u16,
            // 规范要求非 transitional 设备的 revision 不小于 1。
            revision: 1,
            class: class_code(self.device_type),
            subsystem_vendor: VENDOR_ID,
            subsystem: self.device_type as u16,
        });
        config.add_memory_bar(BAR, BAR_SIZE);
        config.set_interrupt_pin(1);
        let regions = [
            (CAP_COMMON, COMMON_OFFSET, REGION_SIZE),
            (CAP_NOTIFY, NOTIFY_OFFSET, REGION_SIZE),
            (CAP_ISR, ISR_OFFSET, ISR_REGION_SIZE),
            (CAP_DEVICE, DEVICE_OFFSET, REGION_SIZE),
        ];
        for (cfg_type, offset, size) in regions {
            // struct virtio_pci_cap 去掉开头的 ID 和 next：cap_len、cfg_type、bar、id、padding[2]、offset、length。
            let mut body = vec![0, cfg_type, BAR as u8, 0, 0, 0];
            body.extend_from_slice(&(offset as u32).to_le_bytes());
            body.extend_from_slice(&size.to_le_bytes());
            if cfg_type == CAP_NOTIFY {
                body.extend_from_slice(&NOTIFY_MULTIPLIER.to_le_bytes());
            }
            body[0] = body.len() as u8 + 2;
            config.add_capability(CAP_ID_VENDOR, &body);
        }
        if let Some((id, len)) = self.shm {
            config.add_memory_bar64(SHM_BAR, len.next_power_of_two());
            // struct virtio_pci_cap64：virtio_pci_cap 之后再跟 offset 和 length 的高 32 位。
            let mut body = vec![0, CAP_SHARED_MEMORY, SHM_BAR as u8, id, 0, 0];
            body.extend_from_slice(&0u32.to_le_bytes());
            body.extend_from_slice(&(len as u32).to_le_bytes());
            body.extend_from_slice(&0u32.to_le_bytes());
            body.extend_from_slice(&((len >> 32) as u32).to_le_bytes());
            body[0] = body.len() as u8 + 2;
            config.add_capability(CAP_ID_VENDOR, &body);
        }
        if let Some(m) = &self.msix {
            config.add_msix_capability(
                m.table.vectors() as u16,
                BAR as u8,
                MSIX_TABLE_OFFSET as u32,
                MSIX_PBA_OFFSET as u32,
            );
        }
        config
    }

    fn reset(&self, s: &mut State) {
        // 先撤销门铃，再让设备放掉工作线程和它们的唤醒信号。
        s.bells.clear();
        if s.activated {
            s.device.reset();
        }
        s.activated = false;
        s.status = 0;
        s.driver_features = 0;
        s.device_features_sel = 0;
        s.driver_features_sel = 0;
        s.queue_sel = 0;
        s.queues = fresh_queues(&self.queue_max);
        if let Some(m) = &self.msix {
            m.reset();
        }
        self.irq.reset();
    }

    fn activate(&self, s: &mut State) {
        let event_idx = s.driver_features & feature::RING_EVENT_IDX != 0;
        let queues = s
            .queues
            .iter()
            .map(|q| Queue::new(q.num, q.ready, q.desc, q.avail, q.used, event_idx))
            .collect();
        s.device.activate(Activation {
            mem: self.mem.clone(),
            queues,
            irq: self.irq.clone(),
            features: s.driver_features,
            shm: match (self.shm, s.shm_base, &self.mapper) {
                (Some((_, len)), Some(base), Some(mapper)) => Some(SharedMemory { base, len, mapper: mapper.clone() }),
                _ => None,
            },
            mapper: self.mapper.clone(),
        });
        s.activated = true;
        self.ring_doorbells(s);
    }

    fn read_common(&self, offset: u64) -> u32 {
        let s = self.state.lock().unwrap();
        let queue = s.queues.get(s.queue_sel as usize);
        match offset {
            REG_DEVICE_FEATURE_SELECT => s.device_features_sel,
            REG_DEVICE_FEATURE => match s.device_features_sel {
                0 => s.device_features as u32,
                1 => (s.device_features >> 32) as u32,
                _ => 0,
            },
            REG_DRIVER_FEATURE_SELECT => s.driver_features_sel,
            REG_DRIVER_FEATURE => match s.driver_features_sel {
                0 => s.driver_features as u32,
                1 => (s.driver_features >> 32) as u32,
                _ => 0,
            },
            REG_CONFIG_MSIX_VECTOR => self.msix.as_ref().map_or(MSIX_NO_VECTOR, |m| m.config_vector()) as u32,
            REG_QUEUE_MSIX_VECTOR => match (&self.msix, queue) {
                (Some(m), Some(_)) => m.queue_vector(s.queue_sel as u16) as u32,
                _ => MSIX_NO_VECTOR as u32,
            },
            REG_NUM_QUEUES => self.queue_max.len() as u32,
            REG_DEVICE_STATUS => s.status,
            REG_CONFIG_GENERATION => 0,
            REG_QUEUE_SELECT => s.queue_sel,
            // 选中了不存在的队列时长度读作 0，驱动据此知道没有这个队列。
            REG_QUEUE_SIZE => queue.map_or(0, |q| q.num as u32),
            REG_QUEUE_ENABLE => queue.is_some_and(|q| q.ready) as u32,
            REG_QUEUE_NOTIFY_OFF => queue.map_or(0, |_| s.queue_sel),
            REG_QUEUE_DESC_LOW => queue.map_or(0, |q| q.desc as u32),
            REG_QUEUE_DESC_HIGH => queue.map_or(0, |q| (q.desc >> 32) as u32),
            REG_QUEUE_AVAIL_LOW => queue.map_or(0, |q| q.avail as u32),
            REG_QUEUE_AVAIL_HIGH => queue.map_or(0, |q| (q.avail >> 32) as u32),
            REG_QUEUE_USED_LOW => queue.map_or(0, |q| q.used as u32),
            REG_QUEUE_USED_HIGH => queue.map_or(0, |q| (q.used >> 32) as u32),
            _ => 0,
        }
    }

    fn write_common(&self, offset: u64, v: u32) {
        let mut s = self.state.lock().unwrap();
        let sel = s.queue_sel as usize;
        let locked = s.status & STATUS_DRIVER_OK != 0;
        match offset {
            REG_DEVICE_FEATURE_SELECT => s.device_features_sel = v,
            REG_DRIVER_FEATURE_SELECT => s.driver_features_sel = v,
            REG_DRIVER_FEATURE if s.status & STATUS_FEATURES_OK == 0 => match s.driver_features_sel {
                0 => set_low(&mut s.driver_features, v),
                1 => set_high(&mut s.driver_features, v),
                _ => {}
            },
            REG_QUEUE_SELECT => s.queue_sel = v,
            REG_CONFIG_MSIX_VECTOR => {
                if let Some(m) = &self.msix {
                    m.set_config_vector(v as u16);
                }
            }
            REG_DEVICE_STATUS => {
                if v == 0 {
                    self.reset(&mut s);
                    return;
                }
                if v & STATUS_FEATURES_OK != 0 && s.status & STATUS_FEATURES_OK == 0 {
                    // 驱动只能选我们提供过的特性，且必须是 virtio 1.x。
                    let ok = s.driver_features & !s.device_features == 0
                        && s.driver_features & feature::VERSION_1 != 0;
                    if !ok {
                        s.status = (v & !STATUS_FEATURES_OK) | STATUS_FAILED;
                        return;
                    }
                }
                s.status = v;
                if v & STATUS_DRIVER_OK != 0 && !s.activated {
                    self.activate(&mut s);
                }
            }
            _ if locked => {} // 设备运行后队列配置只读
            REG_QUEUE_MSIX_VECTOR => {
                if let (Some(m), true) = (&self.msix, sel < self.queue_max.len()) {
                    m.set_queue_vector(sel as u16, v as u16);
                }
            }
            REG_QUEUE_SIZE => {
                let max = self.queue_max.get(sel).copied().unwrap_or(0);
                if let Some(q) = s.queues.get_mut(sel) {
                    // 长度必须是 2 的幂且不超过上限。
                    if v != 0 && v <= max as u32 && v.is_power_of_two() {
                        q.num = v as u16;
                    }
                }
            }
            REG_QUEUE_ENABLE => {
                if let Some(q) = s.queues.get_mut(sel) {
                    q.ready = v & 1 != 0 && q.num != 0;
                }
            }
            REG_QUEUE_DESC_LOW | REG_QUEUE_DESC_HIGH | REG_QUEUE_AVAIL_LOW | REG_QUEUE_AVAIL_HIGH
            | REG_QUEUE_USED_LOW | REG_QUEUE_USED_HIGH => {
                if let Some(q) = s.queues.get_mut(sel) {
                    match offset {
                        REG_QUEUE_DESC_LOW => set_low(&mut q.desc, v),
                        REG_QUEUE_DESC_HIGH => set_high(&mut q.desc, v),
                        REG_QUEUE_AVAIL_LOW => set_low(&mut q.avail, v),
                        REG_QUEUE_AVAIL_HIGH => set_high(&mut q.avail, v),
                        REG_QUEUE_USED_LOW => set_low(&mut q.used, v),
                        _ => set_high(&mut q.used, v),
                    }
                }
            }
            _ => {}
        }
    }
}

fn set_low(v: &mut u64, low: u32) {
    *v = (*v & !0xffff_ffff) | low as u64;
}

fn set_high(v: &mut u64, high: u32) {
    *v = (*v & 0xffff_ffff) | ((high as u64) << 32);
}

/// PCI 类别码（基类、子类、编程接口），取值和 QEMU 的同类设备一样。
/// 驱动按厂商号和设备号匹配，这个只是给 lspci 之类的工具看的。
fn class_code(device_type: u32) -> u32 {
    match device_type {
        device_type::NET => 0x02_00_00,
        device_type::BLOCK => 0x01_00_00,
        device_type::CONSOLE => 0x07_80_00,
        device_type::GPU => 0x03_80_00,
        device_type::INPUT => 0x09_80_00,
        device_type::SOUND => 0x04_01_00,
        _ => 0x00_ff_00,
    }
}

impl VirtioPci {
    /// 落在 MSI-X 向量表或挂起位图里的访问。
    fn msix_at(&self, offset: u64) -> Option<&VirtioMsix> {
        let m = self.msix.as_deref()?;
        let in_table = (MSIX_TABLE_OFFSET..MSIX_TABLE_OFFSET + m.table.table_size()).contains(&offset);
        (in_table || (MSIX_PBA_OFFSET..MSIX_PBA_OFFSET + 8).contains(&offset)).then_some(m)
    }
}

impl PciDevice for VirtioPci {
    fn bars_decoded(&self, bars: &[(usize, u64)]) {
        let base = bars.iter().find(|(bar, _)| *bar == BAR).map(|&(_, base)| base);
        let shm_base = bars.iter().find(|(bar, _)| *bar == SHM_BAR).map(|&(_, base)| base);
        let mut s = self.state.lock().unwrap();
        if s.shm_base != shm_base {
            // 设备已经往旧地址映射过的东西不会跟着搬。Linux 只在开机枚举时分配一次 BAR，
            // 驱动加载后不再动，所以这里只记一笔。
            if s.activated && s.shm_base.is_some() {
                log::warn!("virtio 设备（类型 {}）激活后共享内存区被挪到了 {shm_base:x?}", self.device_type);
            }
            s.shm_base = shm_base;
        }
        if s.bar0 != base {
            s.bar0 = base;
            self.ring_doorbells(&mut s);
        }
    }

    fn msix_control(&self, control: u16) {
        if let Some(m) = &self.msix {
            m.table.set_control(control);
        }
    }

    fn read_bar(&self, bar: usize, offset: u64, len: u8) -> u64 {
        // 共享内存区里没映射的部分：客户机驱动不该碰，读作 0。
        if bar == SHM_BAR {
            return 0;
        }
        // ISR 是最热的读（每次中断读一次），不需要拿锁。读即确认：清掉读到的位并撤销中断线。
        // 读到 0 也照样确认一遍，和 Linux 的 virtio-mmio 驱动无条件写 ACK 是一个效果：
        // 共享的 INTx 线上万一留着谁的高电平，下一次中断就能放掉，不会变成中断风暴。
        if offset == ISR_OFFSET {
            let status = self.irq.status();
            self.irq.ack(status);
            return status as u64;
        }
        if offset < ISR_OFFSET {
            return self.read_common(offset) as u64;
        }
        if let Some(m) = self.msix_at(offset) {
            return match offset {
                MSIX_PBA_OFFSET.. => m.table.read_pba(offset - MSIX_PBA_OFFSET, len),
                _ => m.table.read_table(offset - MSIX_TABLE_OFFSET, len),
            };
        }
        if (DEVICE_OFFSET..NOTIFY_OFFSET).contains(&offset) {
            let mut buf = [0u8; 8];
            self.state.lock().unwrap().device.read_config(offset - DEVICE_OFFSET, &mut buf[..len as usize]);
            return u64::from_le_bytes(buf);
        }
        0
    }

    fn uses_bar_write_value(&self, bar: usize, offset: u64) -> bool {
        bar != SHM_BAR && offset < NOTIFY_OFFSET
    }

    fn write_bar(&self, bar: usize, offset: u64, len: u8, value: u64) {
        if bar == SHM_BAR {
            return;
        }
        // 通知是数据路径，尽量短。队列号由地址决定，写进来的值不用看（所以 WHPX 上连读都不读）。
        if offset >= NOTIFY_OFFSET {
            let queue = (offset - NOTIFY_OFFSET) / NOTIFY_MULTIPLIER as u64;
            let mut s = self.state.lock().unwrap();
            if s.activated && queue < self.queue_max.len() as u64 {
                s.device.notify(queue as u16);
            }
            return;
        }
        if offset < ISR_OFFSET {
            self.write_common(offset, value as u32);
        } else if let Some(m) = self.msix_at(offset) {
            // 挂起位图只读。
            if offset < MSIX_PBA_OFFSET {
                m.table.write_table(offset - MSIX_TABLE_OFFSET, len, value);
            }
        } else if offset >= DEVICE_OFFSET {
            let bytes = value.to_le_bytes();
            self.state.lock().unwrap().device.write_config(offset - DEVICE_OFFSET, &bytes[..len as usize]);
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! 按规范的初始化顺序驱动传输层寄存器，供设备测试使用（和 `mmio::testing` 对应）。
    use super::*;
    use crate::virtio::queue::testing::Driver;

    pub fn init(t: &VirtioPci, queues: &[&Driver], want_features: u64) -> u64 {
        let r = |reg: u64, len: u8| t.read_bar(BAR, COMMON_OFFSET + reg, len);
        let w = |reg: u64, len: u8, v: u64| t.write_bar(BAR, COMMON_OFFSET + reg, len, v);
        w(REG_DEVICE_STATUS, 1, 0);
        assert_eq!(r(REG_DEVICE_STATUS, 1), 0, "复位必须立刻完成");
        w(REG_DEVICE_STATUS, 1, 1);
        w(REG_DEVICE_STATUS, 1, 3);
        w(REG_DEVICE_FEATURE_SELECT, 4, 0);
        let lo = r(REG_DEVICE_FEATURE, 4);
        w(REG_DEVICE_FEATURE_SELECT, 4, 1);
        let hi = r(REG_DEVICE_FEATURE, 4);
        let offered = lo | hi << 32;
        let accepted = offered & (want_features | feature::VERSION_1);
        w(REG_DRIVER_FEATURE_SELECT, 4, 0);
        w(REG_DRIVER_FEATURE, 4, accepted & 0xffff_ffff);
        w(REG_DRIVER_FEATURE_SELECT, 4, 1);
        w(REG_DRIVER_FEATURE, 4, accepted >> 32);
        w(REG_DEVICE_STATUS, 1, 3 | STATUS_FEATURES_OK as u64);
        assert_ne!(r(REG_DEVICE_STATUS, 1) as u32 & STATUS_FEATURES_OK, 0, "特性协商被拒绝");
        assert!(r(REG_NUM_QUEUES, 2) >= queues.len() as u64);
        for (i, q) in queues.iter().enumerate() {
            w(REG_QUEUE_SELECT, 2, i as u64);
            assert!(r(REG_QUEUE_SIZE, 2) >= q.size as u64);
            assert_eq!(r(REG_QUEUE_ENABLE, 2), 0);
            assert_eq!(r(REG_QUEUE_NOTIFY_OFF, 2), i as u64);
            w(REG_QUEUE_SIZE, 2, q.size as u64);
            w(REG_QUEUE_DESC_LOW, 4, q.desc & 0xffff_ffff);
            w(REG_QUEUE_DESC_HIGH, 4, q.desc >> 32);
            w(REG_QUEUE_AVAIL_LOW, 4, q.avail & 0xffff_ffff);
            w(REG_QUEUE_AVAIL_HIGH, 4, q.avail >> 32);
            w(REG_QUEUE_USED_LOW, 4, q.used & 0xffff_ffff);
            w(REG_QUEUE_USED_HIGH, 4, q.used >> 32);
            w(REG_QUEUE_ENABLE, 2, 1);
        }
        w(REG_DEVICE_STATUS, 1, 3 | (STATUS_FEATURES_OK | STATUS_DRIVER_OK) as u64);
        accepted
    }

    pub fn notify(t: &VirtioPci, queue: u32) {
        t.write_bar(BAR, NOTIFY_OFFSET + (queue * NOTIFY_MULTIPLIER) as u64, 2, queue as u64);
    }

    /// 读 ISR。和真驱动一样，读完中断就被确认了。
    pub fn read_isr(t: &VirtioPci) -> u32 {
        t.read_bar(BAR, ISR_OFFSET, 1) as u32
    }

    pub fn config(t: &VirtioPci, offset: u64, len: u8) -> u64 {
        t.read_bar(BAR, DEVICE_OFFSET + offset, len)
    }
}

#[cfg(test)]
mod tests {
    use super::testing as t;
    use super::*;
    use crate::bus::Bus;
    use crate::irq::testing::RecordingSink;
    use crate::pci::host::testing as pci;
    use crate::virtio::queue::testing::Driver;
    use crate::virtio::queue::Buf;
    use crate::virtio::rng::Rng;
    use std::sync::Arc;

    const RAM: u64 = 0x4000_0000;

    /// 要共享内存区的假设备：记下激活时拿到的区域。
    struct ShmDevice(Arc<std::sync::Mutex<Option<(u64, u64)>>>);

    impl VirtioDevice for ShmDevice {
        fn device_type(&self) -> u32 {
            device_type::GPU
        }
        fn shared_memory(&self) -> Option<(u8, u64)> {
            Some((1, 8 << 30))
        }
        fn features(&self) -> u64 {
            0
        }
        fn queue_sizes(&self) -> &[u16] {
            &[16]
        }
        fn read_config(&self, _offset: u64, _data: &mut [u8]) {}
        fn activate(&mut self, a: Activation) {
            *self.0.lock().unwrap() = a.shm.map(|s| (s.base, s.len));
        }
        fn notify(&mut self, _queue: u16) {}
        fn reset(&mut self) {}
    }

    struct NullMapper;

    impl GuestMapper for NullMapper {
        unsafe fn map(&self, _gpa: u64, _host: *mut u8, _len: usize) -> Result<(), String> {
            Ok(())
        }
        fn unmap(&self, _gpa: u64, _len: usize) -> Result<(), String> {
            Ok(())
        }
        fn granule(&self) -> u64 {
            0x4000
        }
    }

    #[test]
    fn shared_memory_gets_a_64_bit_bar_and_reaches_the_device() {
        const SHM: u64 = 0x8_0000_0000;
        let mem = GuestMemory::new(RAM, 1 << 20).unwrap();
        let sink = Arc::new(RecordingSink::default());
        let mut host = pci::host(&sink).with_window64(SHM, 0x8_0000_0000);
        let seen = Arc::new(std::sync::Mutex::new(None));
        let transport = Arc::new(
            VirtioPci::new(Box::new(ShmDevice(seen.clone())), mem.clone(), host.intx(2).unwrap(), None)
                .with_mapper(Some(Arc::new(NullMapper))),
        );
        let config = transport.config_space();
        host.add_device(2, config, transport.clone()).unwrap();
        let bus = pci::bus(host);

        // capability：cfg_type 8、BAR2、shmid 1、偏移 0、长度 8 GiB（64 位的长度拆成高低两半）。
        let shm_cap = pci::capabilities(&bus, 2)
            .into_iter()
            .find(|&(at, id)| id == CAP_ID_VENDOR && pci::config_read(&bus, 2, at + 3, 1) == CAP_SHARED_MEMORY as u64)
            .map(|(at, _)| at)
            .expect("声明了共享内存区");
        assert_eq!(pci::config_read(&bus, 2, shm_cap + 2, 1), 24, "virtio_pci_cap64 的长度");
        assert_eq!(pci::config_read(&bus, 2, shm_cap + 4, 1), SHM_BAR as u64);
        assert_eq!(pci::config_read(&bus, 2, shm_cap + 5, 1), 1, "shmid");
        assert_eq!(pci::config_read(&bus, 2, shm_cap + 8, 4), 0);
        assert_eq!(
            pci::config_read(&bus, 2, shm_cap + 12, 4) | pci::config_read(&bus, 2, shm_cap + 20, 4) << 32,
            8 << 30
        );
        assert_eq!(pci::config_read(&bus, 2, 0x10 + 8, 4) & 0xf, 0xc, "BAR2 是 64 位、可预取");

        pci::assign_bar(&bus, 2, 0, pci::WINDOW_BASE);
        pci::config_write(&bus, 2, 0x18, 4, 0);
        pci::config_write(&bus, 2, 0x1c, 4, SHM >> 32);
        let queue = Driver::new(&mem, RAM, 16);
        t::init(&transport, &[&queue], 0);
        assert_eq!(*seen.lock().unwrap(), Some((SHM, 8 << 30)), "激活时设备拿到共享内存区的地址和大小");
    }

    /// 驱动从配置空间里找到的一个 virtio 结构。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Region {
        bar: u8,
        offset: u64,
        length: u64,
    }

    /// 像 virtio_pci_modern 那样遍历 capability 链，找出四个结构和通知步长。
    fn find_regions(bus: &Bus, slot: u8) -> ([Region; 4], u64) {
        let mut regions = [None; 4];
        let mut multiplier = 0;
        for (at, id) in pci::capabilities(bus, slot) {
            if id != CAP_ID_VENDOR {
                continue;
            }
            let cfg_type = pci::config_read(bus, slot, at + 3, 1) as usize;
            assert!(pci::config_read(bus, slot, at + 2, 1) >= 16, "cap_len 至少是 virtio_pci_cap 的大小");
            let region = Region {
                bar: pci::config_read(bus, slot, at + 4, 1) as u8,
                offset: pci::config_read(bus, slot, at + 8, 4),
                length: pci::config_read(bus, slot, at + 12, 4),
            };
            if cfg_type == CAP_NOTIFY as usize {
                assert!(pci::config_read(bus, slot, at + 2, 1) >= 20);
                multiplier = pci::config_read(bus, slot, at + 16, 4);
            }
            if (1..=4).contains(&cfg_type) && regions[cfg_type - 1].is_none() {
                regions[cfg_type - 1] = Some(region);
            }
        }
        (regions.map(|r| r.expect("缺少必需的 virtio capability")), multiplier)
    }

    #[test]
    fn guest_enumerates_initializes_and_completes_a_request() {
        let mem = GuestMemory::new(RAM, 1 << 20).unwrap();
        let sink = Arc::new(RecordingSink::default());
        let mut host = pci::host(&sink);
        // Cuttlefish 把 GPU 固定在 00:02.0，这里也用 2 号槽。
        let slot = 2;
        let transport =
            Arc::new(VirtioPci::new(Box::new(Rng::new()), mem.clone(), host.intx(slot).unwrap(), None));
        host.add_device(slot, transport.config_space(), transport).unwrap();
        let bus = pci::bus(host);
        let intid = pci::intx_intid(crate::pci::intx_line(slot, 0));
        assert!(
            pci::capabilities(&bus, slot).iter().all(|&(_, id)| id != msix::CAP_ID_MSIX),
            "没给 MsiSink 就不声明 MSI-X"
        );

        // —— PCI 枚举 ——
        let found: Vec<u8> = (0..crate::pci::SLOTS).filter(|s| pci::config_read(&bus, *s, 0, 2) != 0xffff).collect();
        assert_eq!(found, vec![0, slot]);
        assert_eq!(pci::config_read(&bus, slot, 0x00, 2), 0x1af4);
        assert_eq!(pci::config_read(&bus, slot, 0x02, 2), 0x1040 + device_type::RNG as u64);
        assert!(pci::config_read(&bus, slot, 0x08, 1) >= 1, "现代设备的 revision 不小于 1");
        assert_eq!(pci::config_read(&bus, slot, 0x0e, 1), 0, "0 型头、单功能");
        assert_eq!(pci::config_read(&bus, slot, 0x3d, 1), 1, "用 INTA");

        let ([common, notify, isr, device], multiplier) = find_regions(&bus, slot);
        assert!(common.length >= 56 && isr.length >= 1 && multiplier != 0);
        assert_eq!(common.offset % 4, 0);
        assert_eq!(notify.offset % 2, 0);
        assert!([common, notify, isr, device].iter().all(|r| r.bar == 0));
        let bar_size = pci::probe_bar(&bus, slot, 0);
        for r in [common, notify, isr, device] {
            assert!(r.offset + r.length <= bar_size, "{r:?} 超出了 BAR");
        }
        let bar = 0x1234_0000;
        pci::assign_bar(&bus, slot, 0, bar);

        // —— virtio 初始化（全部经过总线，走的是客户机会走的路径）——
        let r = |region: Region, reg: u64, len: u8| bus.read(bar + region.offset + reg, len).unwrap();
        let w = |region: Region, reg: u64, len: u8, v: u64| assert!(bus.write(bar + region.offset + reg, len, v));
        let mut drv = Driver::new(&mem, RAM, 16);
        w(common, REG_DEVICE_STATUS, 1, 0);
        assert_eq!(r(common, REG_DEVICE_STATUS, 1), 0);
        w(common, REG_DEVICE_STATUS, 1, 3);
        w(common, REG_DEVICE_FEATURE_SELECT, 4, 1);
        assert_ne!(r(common, REG_DEVICE_FEATURE, 4) & 1, 0, "必须提供 VERSION_1");
        w(common, REG_DEVICE_FEATURE_SELECT, 4, 0);
        let low = r(common, REG_DEVICE_FEATURE, 4);
        assert_ne!(low & feature::RING_EVENT_IDX, 0);
        assert_ne!(low & feature::RING_INDIRECT_DESC, 0);
        w(common, REG_DRIVER_FEATURE_SELECT, 4, 1);
        w(common, REG_DRIVER_FEATURE, 4, 1);
        assert_eq!(r(common, REG_DRIVER_FEATURE, 4), 1);
        w(common, REG_DEVICE_STATUS, 1, 3 | STATUS_FEATURES_OK as u64);
        assert_eq!(r(common, REG_DEVICE_STATUS, 1), 3 | STATUS_FEATURES_OK as u64);

        assert_eq!(r(common, REG_NUM_QUEUES, 2), 1);
        w(common, REG_QUEUE_SELECT, 2, 0);
        assert_eq!(r(common, REG_QUEUE_SIZE, 2), 64, "复位后的队列长度是设备给的上限");
        w(common, REG_QUEUE_SIZE, 2, drv.size as u64);
        assert_eq!(r(common, REG_QUEUE_SIZE, 2), 16);
        let rings = [(REG_QUEUE_DESC_LOW, drv.desc), (REG_QUEUE_AVAIL_LOW, drv.avail), (REG_QUEUE_USED_LOW, drv.used)];
        for (reg, addr) in rings {
            w(common, reg, 4, addr & 0xffff_ffff);
            w(common, reg + 4, 4, addr >> 32);
            assert_eq!(r(common, reg, 4), addr & 0xffff_ffff);
        }
        let notify_off = r(common, REG_QUEUE_NOTIFY_OFF, 2);
        w(common, REG_QUEUE_ENABLE, 2, 1);
        assert_eq!(r(common, REG_QUEUE_ENABLE, 2), 1);
        w(common, REG_DEVICE_STATUS, 1, 0xf);

        // —— 一次请求往返 ——
        let head = drv.submit(&[Buf { addr: RAM + 0x1_0000, len: 32, writable: true }]);
        w(notify, notify_off * multiplier, 2, 0);
        assert_eq!(drv.take_used(), Some((head, 32)));
        let mut got = [0u8; 32];
        mem.read(RAM + 0x1_0000, &mut got).unwrap();
        assert_ne!(got, [0u8; 32]);
        assert!(sink.level(intid), "完成后应拉高槽位对应的 INTx 线");
        assert_eq!(r(isr, 0, 1), 1, "ISR 第 0 位：used ring 有更新");
        assert!(!sink.level(intid), "读 ISR 即撤销中断");
        assert_eq!(r(isr, 0, 1), 0, "读即清");

        // 客户机重新分配 BAR 之后设备照常工作，状态不丢。
        pci::assign_bar(&bus, slot, 0, 0x2000_0000);
        assert_eq!(bus.read(bar + common.offset + REG_DEVICE_STATUS, 1), Some(0xff), "旧地址上已经没有设备");
        let bar = 0x2000_0000;
        assert_eq!(bus.read(bar + common.offset + REG_DEVICE_STATUS, 1), Some(0xf));
        let head = drv.submit(&[Buf { addr: RAM + 0x1_0000, len: 8, writable: true }]);
        assert!(bus.write(bar + notify.offset + notify_off * multiplier, 2, 0));
        assert_eq!(drv.take_used(), Some((head, 8)));
        assert!(sink.level(intid));

        // 复位：中断撤销，队列配置回到初始值。
        assert!(bus.write(bar + common.offset + REG_DEVICE_STATUS, 1, 0));
        assert!(!sink.level(intid));
        assert_eq!(bus.read(bar + common.offset + REG_DEVICE_STATUS, 1), Some(0));
        assert_eq!(bus.read(bar + common.offset + REG_QUEUE_SIZE, 2), Some(64));
        assert_eq!(bus.read(bar + common.offset + REG_QUEUE_ENABLE, 2), Some(0));
        assert_eq!(bus.read(bar + isr.offset, 1), Some(0));
    }

    #[test]
    fn transport_semantics_match_mmio() {
        let mem = GuestMemory::new(RAM, 1 << 20).unwrap();
        let sink = Arc::new(RecordingSink::default());
        let dev = VirtioPci::new(Box::new(Rng::new()), mem.clone(), sink.line(40), None);
        let common = |reg: u64, len: u8| dev.read_bar(BAR, COMMON_OFFSET + reg, len);
        let set = |reg: u64, len: u8, v: u64| dev.write_bar(BAR, COMMON_OFFSET + reg, len, v);

        // 驱动选了设备没提供的特性，或者没选 VERSION_1：FEATURES_OK 立不起来。
        for bad in [feature::VERSION_1 | 1 << 40, feature::RING_EVENT_IDX] {
            set(REG_DEVICE_STATUS, 1, 0);
            set(REG_DEVICE_STATUS, 1, 3);
            set(REG_DRIVER_FEATURE_SELECT, 4, 0);
            set(REG_DRIVER_FEATURE, 4, bad & 0xffff_ffff);
            set(REG_DRIVER_FEATURE_SELECT, 4, 1);
            set(REG_DRIVER_FEATURE, 4, bad >> 32);
            set(REG_DEVICE_STATUS, 1, 3 | STATUS_FEATURES_OK as u64);
            let status = common(REG_DEVICE_STATUS, 1) as u32;
            assert_eq!(status & STATUS_FEATURES_OK, 0);
            assert_ne!(status & STATUS_FAILED, 0);
        }

        // 队列长度：非 2 的幂、超过上限、0 都不接受；不存在的队列读作 0。
        set(REG_DEVICE_STATUS, 1, 0);
        set(REG_QUEUE_SELECT, 2, 0);
        for bad in [0, 48, 128] {
            set(REG_QUEUE_SIZE, 2, bad);
            assert_eq!(common(REG_QUEUE_SIZE, 2), 64);
        }
        set(REG_QUEUE_SELECT, 2, 1);
        assert_eq!(common(REG_QUEUE_SIZE, 2), 0);
        set(REG_QUEUE_ENABLE, 2, 1);
        assert_eq!(common(REG_QUEUE_ENABLE, 2), 0);
        assert_eq!(common(REG_CONFIG_MSIX_VECTOR, 2), 0xffff, "没有 MSI-X");

        // 正常初始化后：特性和队列配置锁定，通知不存在的队列不会出事。
        let mut drv = Driver::new(&mem, RAM, 16);
        let accepted = t::init(&dev, &[&drv], feature::RING_EVENT_IDX);
        assert_eq!(accepted, feature::VERSION_1 | feature::RING_EVENT_IDX);
        set(REG_QUEUE_SELECT, 2, 0);
        set(REG_QUEUE_SIZE, 2, 8);
        assert_eq!(common(REG_QUEUE_SIZE, 2), 16);
        set(REG_DRIVER_FEATURE_SELECT, 4, 0);
        set(REG_DRIVER_FEATURE, 4, 0);
        assert_eq!(common(REG_DRIVER_FEATURE, 4), feature::RING_EVENT_IDX);
        t::notify(&dev, 7);

        let head = drv.submit(&[Buf { addr: RAM + 0x1_0000, len: 64, writable: true }]);
        t::notify(&dev, 0);
        assert_eq!(drv.take_used(), Some((head, 64)));
        assert!(sink.level(40));
        assert_eq!(t::read_isr(&dev), 1);
        assert!(!sink.level(40));
        assert_eq!(t::config(&dev, 0, 4), 0, "rng 没有设备配置空间");

        // 线上留着没有来由的高电平（状态位是 0）时，读一次 ISR 就把它放掉。
        dev.irq.line.set(true);
        assert!(sink.level(40));
        assert_eq!(t::read_isr(&dev), 0);
        assert!(!sink.level(40));
    }

    #[test]
    fn msix_delivers_per_queue_messages_without_isr() {
        use crate::pci::msix::testing::RecordingMsi;
        const DOORBELL: u64 = 0x0802_0040;

        let mem = GuestMemory::new(RAM, 1 << 20).unwrap();
        let sink = Arc::new(RecordingSink::default());
        let msi = Arc::new(RecordingMsi::default());
        let mut host = pci::host(&sink);
        let slot = 3;
        let transport =
            Arc::new(VirtioPci::new(Box::new(Rng::new()), mem.clone(), host.intx(slot).unwrap(), Some(msi.clone())));
        host.add_device(slot, transport.config_space(), transport.clone()).unwrap();
        let bus = pci::bus(host);
        let intid = pci::intx_intid(crate::pci::intx_line(slot, 0));

        // —— 像 Linux 的 PCI 核心那样找到 MSI-X capability，算出表的位置 ——
        let (cap, _) = pci::capabilities(&bus, slot).into_iter().find(|&(_, id)| id == msix::CAP_ID_MSIX).unwrap();
        let control = pci::config_read(&bus, slot, cap + 2, 2);
        assert_eq!(control & 0x7ff, 1, "rng 一个队列：配置变化和队列各一个向量");
        let table = pci::config_read(&bus, slot, cap + 4, 4);
        let pba = pci::config_read(&bus, slot, cap + 8, 4);
        assert_eq!((table & 7, pba & 7), (0, 0), "都在 BAR0 里");
        let ([common, notify, isr, device], multiplier) = find_regions(&bus, slot);
        let bar_size = pci::probe_bar(&bus, slot, 0);
        let (table, pba) = (table & !7, pba & !7);
        assert!(pba + 8 <= bar_size);
        for r in [common, notify, isr, device] {
            let overlaps = |at: u64, len: u64| r.offset < at + len && at < r.offset + r.length;
            assert!(!overlaps(table, 2 * msix::ENTRY_SIZE) && !overlaps(pba, 8), "{r:?} 和 MSI-X 结构重叠");
        }
        let bar = 0x1000_0000;
        pci::assign_bar(&bus, slot, 0, bar);

        // 先全局屏蔽、打开 MSI-X，写好表项再解除屏蔽（Linux 的顺序），同时关掉 INTx。
        pci::config_write(&bus, slot, cap + 2, 2, (msix::CONTROL_ENABLE | msix::CONTROL_FUNCTION_MASK) as u64);
        for v in 0..2u64 {
            let entry = bar + table + v * msix::ENTRY_SIZE;
            assert!(bus.write(entry, 4, DOORBELL));
            assert!(bus.write(entry + 4, 4, 0));
            assert!(bus.write(entry + 8, 4, 160 + v));
            assert!(bus.write(entry + 12, 4, 0));
        }
        pci::config_write(&bus, slot, cap + 2, 2, msix::CONTROL_ENABLE as u64);
        let command = pci::config_read(&bus, slot, 0x04, 2);
        pci::config_write(&bus, slot, 0x04, 2, command | 1 << 10);

        // —— virtio 初始化，按队列分配向量 ——
        let r = |reg: u64, len: u8| bus.read(bar + common.offset + reg, len).unwrap();
        let w = |reg: u64, len: u8, v: u64| assert!(bus.write(bar + common.offset + reg, len, v));
        w(REG_DEVICE_STATUS, 1, 0);
        w(REG_DEVICE_STATUS, 1, 3);
        w(REG_DRIVER_FEATURE_SELECT, 4, 1);
        w(REG_DRIVER_FEATURE, 4, 1);
        w(REG_DEVICE_STATUS, 1, 3 | STATUS_FEATURES_OK as u64);
        w(REG_CONFIG_MSIX_VECTOR, 2, 0);
        assert_eq!(r(REG_CONFIG_MSIX_VECTOR, 2), 0);
        let mut drv = Driver::new(&mem, RAM, 16);
        w(REG_QUEUE_SELECT, 2, 0);
        w(REG_QUEUE_SIZE, 2, drv.size as u64);
        for (reg, addr) in [(REG_QUEUE_DESC_LOW, drv.desc), (REG_QUEUE_AVAIL_LOW, drv.avail), (REG_QUEUE_USED_LOW, drv.used)] {
            w(reg, 4, addr & 0xffff_ffff);
            w(reg + 4, 4, addr >> 32);
        }
        w(REG_QUEUE_MSIX_VECTOR, 2, 9);
        assert_eq!(r(REG_QUEUE_MSIX_VECTOR, 2), 0xffff, "超出表大小的向量号读回「没有向量」");
        w(REG_QUEUE_MSIX_VECTOR, 2, 1);
        assert_eq!(r(REG_QUEUE_MSIX_VECTOR, 2), 1);
        let notify_off = r(REG_QUEUE_NOTIFY_OFF, 2);
        w(REG_QUEUE_ENABLE, 2, 1);
        w(REG_DEVICE_STATUS, 1, 0xf);

        // —— 请求完成：发队列 0 的向量，不碰 INTx 和 ISR ——
        let kick = || assert!(bus.write(bar + notify.offset + notify_off * multiplier, 2, 0));
        let head = drv.submit(&[Buf { addr: RAM + 0x1_0000, len: 32, writable: true }]);
        kick();
        assert_eq!(drv.take_used(), Some((head, 32)));
        assert_eq!(msi.take(), vec![(DOORBELL, 161)]);
        assert!(!sink.level(intid), "MSI-X 打开后不用 INTx");
        assert_eq!(bus.read(bar + isr.offset, 1), Some(0));

        // 屏蔽这个向量：中断挂起，解除屏蔽时补发。
        let entry = bar + table + msix::ENTRY_SIZE;
        assert!(bus.write(entry + 12, 4, 1));
        let head = drv.submit(&[Buf { addr: RAM + 0x1_0000, len: 8, writable: true }]);
        kick();
        assert_eq!(drv.take_used(), Some((head, 8)));
        assert!(msi.take().is_empty());
        assert_eq!(bus.read(bar + pba, 8), Some(0b10));
        assert!(bus.write(entry + 12, 4, 0));
        assert_eq!(msi.take(), vec![(DOORBELL, 161)]);
        assert_eq!(bus.read(bar + pba, 8), Some(0));

        // virtio 复位：向量分配清掉，向量表还在。
        w(REG_DEVICE_STATUS, 1, 0);
        assert_eq!(r(REG_CONFIG_MSIX_VECTOR, 2), 0xffff);
        assert_eq!(r(REG_QUEUE_MSIX_VECTOR, 2), 0xffff);
        assert_eq!(bus.read(entry + 8, 4), Some(161));

        // 驱动关掉 MSI-X 后回到 INTx。
        pci::config_write(&bus, slot, cap + 2, 2, 0);
        pci::config_write(&bus, slot, 0x04, 2, command & !(1 << 10));
        let mut drv = Driver::new(&mem, RAM, 16);
        t::init(&transport, &[&drv], 0);
        let head = drv.submit(&[Buf { addr: RAM + 0x1_0000, len: 8, writable: true }]);
        t::notify(&transport, 0);
        assert_eq!(drv.take_used(), Some((head, 8)));
        assert!(msi.take().is_empty());
        assert!(sink.level(intid));
        assert_eq!(t::read_isr(&transport), 1);
        assert!(!sink.level(intid));
    }
}
