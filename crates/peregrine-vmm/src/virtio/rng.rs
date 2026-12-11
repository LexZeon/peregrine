//! virtio-rng：给客户机提供熵。安卓启动早期要大量随机数，没有它会卡在等熵上。

use super::queue::{Chain, Queue};
use super::{device_type, Activation, VirtioDevice, VirtioIrq};
use crate::mem::GuestMemory;

#[derive(Default)]
pub struct Rng {
    active: Option<(GuestMemory, Queue, VirtioIrq)>,
    chain: Chain,
    scratch: Vec<u8>,
}

impl Rng {
    pub fn new() -> Rng {
        Rng::default()
    }
}

impl VirtioDevice for Rng {
    fn device_type(&self) -> u32 {
        device_type::RNG
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_sizes(&self) -> &[u16] {
        &[64]
    }

    fn read_config(&self, _offset: u64, _data: &mut [u8]) {}

    fn activate(&mut self, mut a: Activation) {
        self.active = Some((a.mem, a.queues.remove(0), a.irq));
    }

    // 请求很小而且立刻就能满足，直接在 vCPU 线程上做完，省一次线程切换。
    fn notify(&mut self, _queue: u16) {
        let Some((mem, queue, irq)) = &mut self.active else { return };
        loop {
            while let Ok(true) = queue.pop(mem, &mut self.chain) {
                let mut written = 0u32;
                for buf in self.chain.writable() {
                    // 单个请求封顶，避免恶意驱动让我们一次生成海量随机数。
                    let len = (buf.len as usize).min(64 << 10);
                    self.scratch.resize(len, 0);
                    if getrandom::fill(&mut self.scratch).is_err() || mem.write(buf.addr, &self.scratch).is_err() {
                        break;
                    }
                    written += len as u32;
                }
                let _ = queue.push_used(mem, self.chain.head, written);
            }
            if !queue.enable_notify(mem).unwrap_or(false) {
                break;
            }
        }
        if queue.needs_interrupt(mem).unwrap_or(true) {
            irq.signal_used(0);
        }
    }

    fn reset(&mut self) {
        self.active = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::irq::testing::RecordingSink;
    use crate::virtio::mmio::{testing as t, VirtioMmio};
    use crate::virtio::queue::testing::Driver;
    use crate::virtio::queue::Buf;
    use std::sync::Arc;

    #[test]
    fn fills_buffers_with_entropy_and_interrupts() {
        let mem = GuestMemory::new(0x4000_0000, 1 << 20).unwrap();
        let sink = Arc::new(RecordingSink::default());
        let dev = VirtioMmio::new(Box::new(Rng::new()), mem.clone(), sink.line(48));
        let mut drv = Driver::new(&mem, 0x4000_0000, 16);
        t::init(&dev, &[&drv], 0);

        let head = drv.submit(&[Buf { addr: 0x4001_0000, len: 64, writable: true }]);
        t::notify(&dev, 0);
        assert_eq!(drv.take_used(), Some((head, 64)));
        let mut got = [0u8; 64];
        mem.read(0x4001_0000, &mut got).unwrap();
        assert_ne!(got, [0u8; 64], "64 字节随机数全为 0 的概率可以忽略");
        assert_eq!(t::interrupt_status(&dev), 1);
        assert!(sink.level(48));
        t::ack(&dev, 1);
        assert!(!sink.level(48));
    }
}
