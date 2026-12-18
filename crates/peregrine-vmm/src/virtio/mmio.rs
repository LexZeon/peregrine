//! virtio-mmio 传输层（规范版本 2，即「现代」设备）。

use std::sync::Mutex;

use super::queue::Queue;
use super::{feature, Activation, VirtioDevice, VirtioIrq};
use crate::bus::MmioDevice;
use crate::irq::IrqLine;
use crate::mem::GuestMemory;

const MAGIC: u32 = 0x7472_6976; // "virt"
const VERSION: u32 = 2;
const VENDOR: u32 = 0x4752_4550; // "PERG"

const REG_MAGIC: u64 = 0x000;
const REG_VERSION: u64 = 0x004;
const REG_DEVICE_ID: u64 = 0x008;
const REG_VENDOR_ID: u64 = 0x00c;
const REG_DEVICE_FEATURES: u64 = 0x010;
const REG_DEVICE_FEATURES_SEL: u64 = 0x014;
const REG_DRIVER_FEATURES: u64 = 0x020;
const REG_DRIVER_FEATURES_SEL: u64 = 0x024;
const REG_QUEUE_SEL: u64 = 0x030;
const REG_QUEUE_NUM_MAX: u64 = 0x034;
const REG_QUEUE_NUM: u64 = 0x038;
const REG_QUEUE_READY: u64 = 0x044;
const REG_QUEUE_NOTIFY: u64 = 0x050;
const REG_INTERRUPT_STATUS: u64 = 0x060;
const REG_INTERRUPT_ACK: u64 = 0x064;
const REG_STATUS: u64 = 0x070;
const REG_QUEUE_DESC_LOW: u64 = 0x080;
const REG_QUEUE_DESC_HIGH: u64 = 0x084;
const REG_QUEUE_AVAIL_LOW: u64 = 0x090;
const REG_QUEUE_AVAIL_HIGH: u64 = 0x094;
const REG_QUEUE_USED_LOW: u64 = 0x0a0;
const REG_QUEUE_USED_HIGH: u64 = 0x0a4;
const REG_SHM_LEN_LOW: u64 = 0x0b0;
const REG_SHM_BASE_HIGH: u64 = 0x0bc;
const REG_CONFIG_GENERATION: u64 = 0x0fc;
const REG_CONFIG: u64 = 0x100;

const STATUS_DRIVER_OK: u32 = 4;
const STATUS_FEATURES_OK: u32 = 8;
const STATUS_FAILED: u32 = 0x80;

#[derive(Clone, Copy, Default)]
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
}

pub struct VirtioMmio {
    state: Mutex<State>,
    irq: VirtioIrq,
    mem: GuestMemory,
    device_type: u32,
    queue_max: Vec<u16>,
    mapper: Option<std::sync::Arc<dyn super::GuestMapper>>,
}

impl VirtioMmio {
    pub fn new(device: Box<dyn VirtioDevice>, mem: GuestMemory, line: IrqLine) -> VirtioMmio {
        let queue_max = device.queue_sizes().to_vec();
        let device_features =
            device.features() | feature::VERSION_1 | feature::RING_INDIRECT_DESC | feature::RING_EVENT_IDX;
        VirtioMmio {
            device_type: device.device_type(),
            irq: VirtioIrq::new(line),
            mem,
            state: Mutex::new(State {
                device,
                device_features,
                driver_features: 0,
                device_features_sel: 0,
                driver_features_sel: 0,
                queue_sel: 0,
                queues: vec![QueueRegs::default(); queue_max.len()],
                status: 0,
                activated: false,
            }),
            queue_max,
            mapper: None,
        }
    }

    /// 让设备能改客户机内存的映射（见 [`super::Activation::mapper`]）。
    pub fn with_mapper(mut self, mapper: Option<std::sync::Arc<dyn super::GuestMapper>>) -> VirtioMmio {
        self.mapper = mapper;
        self
    }

    fn reset(&self, s: &mut State) {
        if s.activated {
            s.device.reset();
        }
        s.activated = false;
        s.status = 0;
        s.driver_features = 0;
        s.device_features_sel = 0;
        s.driver_features_sel = 0;
        s.queue_sel = 0;
        s.queues.iter_mut().for_each(|q| *q = QueueRegs::default());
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
            // virtio-mmio 也能描述共享内存区，但我们只在 PCI 上实现（BAR 才放得下几个 GiB）。
            shm: None,
            mapper: self.mapper.clone(),
        });
        s.activated = true;
    }
}

fn set_low(v: &mut u64, low: u32) {
    *v = (*v & !0xffff_ffff) | low as u64;
}

fn set_high(v: &mut u64, high: u32) {
    *v = (*v & 0xffff_ffff) | ((high as u64) << 32);
}

impl MmioDevice for VirtioMmio {
    fn read(&self, offset: u64, len: u8) -> u64 {
        // 中断状态是最热的寄存器（每次中断读一次），不需要拿锁。
        if offset == REG_INTERRUPT_STATUS {
            return self.irq.status() as u64;
        }
        let s = self.state.lock().unwrap();
        if offset >= REG_CONFIG {
            let mut buf = [0u8; 8];
            s.device.read_config(offset - REG_CONFIG, &mut buf[..len as usize]);
            return u64::from_le_bytes(buf);
        }
        let queue = s.queues.get(s.queue_sel as usize);
        (match offset {
            REG_MAGIC => MAGIC,
            REG_VERSION => VERSION,
            REG_DEVICE_ID => self.device_type,
            REG_VENDOR_ID => VENDOR,
            REG_DEVICE_FEATURES => match s.device_features_sel {
                0 => s.device_features as u32,
                1 => (s.device_features >> 32) as u32,
                _ => 0,
            },
            REG_QUEUE_NUM_MAX => self.queue_max.get(s.queue_sel as usize).copied().unwrap_or(0) as u32,
            REG_QUEUE_READY => queue.is_some_and(|q| q.ready) as u32,
            REG_STATUS => s.status,
            // 没有共享内存区：长度和基址读出来必须全是 1，驱动靠这个判断「不存在」。
            // 读成 0 会被当成一个长度为 0 的区域（virtio-gpu 驱动因此初始化失败）。
            REG_SHM_LEN_LOW..=REG_SHM_BASE_HIGH => u32::MAX,
            REG_CONFIG_GENERATION => 0,
            _ => 0,
        }) as u64
    }

    fn write(&self, offset: u64, len: u8, value: u64) {
        let v = value as u32;
        match offset {
            // 通知和确认是数据路径，尽量短。
            REG_QUEUE_NOTIFY => {
                let mut s = self.state.lock().unwrap();
                if s.activated && (v as usize) < self.queue_max.len() {
                    s.device.notify(v as u16);
                }
                return;
            }
            REG_INTERRUPT_ACK => {
                self.irq.ack(v);
                return;
            }
            _ => {}
        }
        let mut s = self.state.lock().unwrap();
        if offset >= REG_CONFIG {
            let bytes = value.to_le_bytes();
            s.device.write_config(offset - REG_CONFIG, &bytes[..len as usize]);
            return;
        }
        let sel = s.queue_sel as usize;
        let locked = s.status & STATUS_DRIVER_OK != 0;
        match offset {
            REG_DEVICE_FEATURES_SEL => s.device_features_sel = v,
            REG_DRIVER_FEATURES_SEL => s.driver_features_sel = v,
            REG_DRIVER_FEATURES if s.status & STATUS_FEATURES_OK == 0 => match s.driver_features_sel {
                0 => set_low(&mut s.driver_features, v),
                1 => set_high(&mut s.driver_features, v),
                _ => {}
            },
            REG_QUEUE_SEL => s.queue_sel = v,
            REG_STATUS => {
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
            REG_QUEUE_NUM => {
                let max = self.queue_max.get(sel).copied().unwrap_or(0);
                if let Some(q) = s.queues.get_mut(sel) {
                    // 长度必须是 2 的幂且不超过上限。
                    if v != 0 && v <= max as u32 && v.is_power_of_two() {
                        q.num = v as u16;
                    }
                }
            }
            REG_QUEUE_READY => {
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

#[cfg(test)]
pub(crate) mod testing {
    //! 按规范的初始化顺序驱动传输层寄存器，供设备测试使用。
    use super::*;
    use crate::virtio::queue::testing::Driver;

    pub fn init(t: &VirtioMmio, queues: &[&Driver], want_features: u64) -> u64 {
        assert_eq!(t.read(REG_MAGIC, 4) as u32, MAGIC);
        assert_eq!(t.read(REG_VERSION, 4), 2);
        t.write(REG_STATUS, 4, 0);
        t.write(REG_STATUS, 4, 1);
        t.write(REG_STATUS, 4, 3);
        t.write(REG_DEVICE_FEATURES_SEL, 4, 0);
        let lo = t.read(REG_DEVICE_FEATURES, 4);
        t.write(REG_DEVICE_FEATURES_SEL, 4, 1);
        let hi = t.read(REG_DEVICE_FEATURES, 4);
        let offered = lo | hi << 32;
        let accepted = offered & (want_features | feature::VERSION_1);
        t.write(REG_DRIVER_FEATURES_SEL, 4, 0);
        t.write(REG_DRIVER_FEATURES, 4, accepted & 0xffff_ffff);
        t.write(REG_DRIVER_FEATURES_SEL, 4, 1);
        t.write(REG_DRIVER_FEATURES, 4, accepted >> 32);
        t.write(REG_STATUS, 4, 3 | STATUS_FEATURES_OK as u64);
        assert_ne!(t.read(REG_STATUS, 4) as u32 & STATUS_FEATURES_OK, 0, "特性协商被拒绝");
        for (i, q) in queues.iter().enumerate() {
            t.write(REG_QUEUE_SEL, 4, i as u64);
            assert!(t.read(REG_QUEUE_NUM_MAX, 4) >= q.size as u64);
            t.write(REG_QUEUE_NUM, 4, q.size as u64);
            t.write(REG_QUEUE_DESC_LOW, 4, q.desc & 0xffff_ffff);
            t.write(REG_QUEUE_DESC_HIGH, 4, q.desc >> 32);
            t.write(REG_QUEUE_AVAIL_LOW, 4, q.avail & 0xffff_ffff);
            t.write(REG_QUEUE_AVAIL_HIGH, 4, q.avail >> 32);
            t.write(REG_QUEUE_USED_LOW, 4, q.used & 0xffff_ffff);
            t.write(REG_QUEUE_USED_HIGH, 4, q.used >> 32);
            t.write(REG_QUEUE_READY, 4, 1);
        }
        t.write(REG_STATUS, 4, 3 | (STATUS_FEATURES_OK | STATUS_DRIVER_OK) as u64);
        accepted
    }

    pub fn notify(t: &VirtioMmio, queue: u32) {
        t.write(REG_QUEUE_NOTIFY, 4, queue as u64);
    }

    pub fn interrupt_status(t: &VirtioMmio) -> u32 {
        t.read(REG_INTERRUPT_STATUS, 4) as u32
    }

    pub fn ack(t: &VirtioMmio, bits: u32) {
        t.write(REG_INTERRUPT_ACK, 4, bits as u64);
    }

    pub fn config(t: &VirtioMmio, offset: u64, len: u8) -> u64 {
        t.read(REG_CONFIG + offset, len)
    }
}
