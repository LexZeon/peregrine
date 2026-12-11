//! virtio-console：单端口字符通道（客户机里的 /dev/hvc0）。
//!
//! 队列 0 是客户机接收（主机 → 客户机），队列 1 是客户机发送。

use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};

use super::queue::{Chain, Queue};
use super::{device_type, read_config_bytes, Activation, VirtioDevice, VirtioIrq};
use crate::mem::GuestMemory;

const RX_QUEUE: u16 = 0;
const TX_QUEUE: u16 = 1;

struct Active {
    mem: GuestMemory,
    rx: Queue,
    tx: Queue,
    irq: VirtioIrq,
}

#[derive(Default)]
struct Shared {
    active: Option<Active>,
    /// 还没被客户机取走的输入。
    pending: VecDeque<u8>,
}

impl Shared {
    /// 把积压的输入尽量塞进客户机给的接收缓冲区。
    fn flush_input(&mut self, chain: &mut Chain) {
        let Some(a) = &mut self.active else { return };
        while !self.pending.is_empty() {
            match a.rx.pop_or_arm(&a.mem, chain) {
                Ok(true) => {}
                _ => break,
            }
            let mut written = 0u32;
            for buf in chain.writable() {
                let n = (buf.len as usize).min(self.pending.len());
                if n == 0 {
                    break;
                }
                let bytes: Vec<u8> = self.pending.drain(..n).collect();
                if a.mem.write(buf.addr, &bytes).is_err() {
                    break;
                }
                written += n as u32;
            }
            let _ = a.rx.push_used(&a.mem, chain.head, written);
        }
        if a.rx.needs_interrupt(&a.mem).unwrap_or(true) {
            a.irq.signal_used(RX_QUEUE);
        }
    }
}

/// 主机侧往控制台送输入用的句柄。
#[derive(Clone)]
pub struct ConsoleInput(Arc<Mutex<Shared>>);

impl ConsoleInput {
    pub fn send(&self, bytes: &[u8]) {
        let mut s = self.0.lock().unwrap();
        // 客户机长期不读时别无限堆积。
        if s.pending.len() + bytes.len() <= 1 << 20 {
            s.pending.extend(bytes);
        }
        s.flush_input(&mut Chain::default());
    }
}

pub struct Console {
    shared: Arc<Mutex<Shared>>,
    out: Box<dyn Write + Send>,
    chain: Chain,
    scratch: Vec<u8>,
    config: [u8; 8],
}

impl Console {
    /// `out` 接收客户机写到控制台的字节。
    pub fn new(out: Box<dyn Write + Send>) -> (Console, ConsoleInput) {
        let shared = Arc::new(Mutex::new(Shared::default()));
        // cols=80 rows=25 max_nr_ports=1
        let mut config = [0u8; 8];
        config[0..2].copy_from_slice(&80u16.to_le_bytes());
        config[2..4].copy_from_slice(&25u16.to_le_bytes());
        config[4..8].copy_from_slice(&1u32.to_le_bytes());
        (
            Console { shared: shared.clone(), out, chain: Chain::default(), scratch: Vec::new(), config },
            ConsoleInput(shared),
        )
    }
}

impl VirtioDevice for Console {
    fn device_type(&self) -> u32 {
        device_type::CONSOLE
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_sizes(&self) -> &[u16] {
        &[256, 256]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        read_config_bytes(&self.config, offset, data);
    }

    fn activate(&mut self, mut a: Activation) {
        let tx = a.queues.remove(TX_QUEUE as usize);
        let rx = a.queues.remove(RX_QUEUE as usize);
        self.shared.lock().unwrap().active = Some(Active { mem: a.mem, rx, tx, irq: a.irq });
    }

    fn notify(&mut self, queue: u16) {
        let mut s = self.shared.lock().unwrap();
        if queue == 0 {
            // 客户机补充了接收缓冲区，看看有没有积压的输入可以送。
            s.flush_input(&mut self.chain);
            return;
        }
        let Some(a) = &mut s.active else { return };
        loop {
            while let Ok(true) = a.tx.pop(&a.mem, &mut self.chain) {
                for buf in self.chain.readable() {
                    self.scratch.resize(buf.len as usize, 0);
                    if a.mem.read(buf.addr, &mut self.scratch).is_ok() {
                        let _ = self.out.write_all(&self.scratch);
                    }
                }
                let _ = a.tx.push_used(&a.mem, self.chain.head, 0);
            }
            if !a.tx.enable_notify(&a.mem).unwrap_or(false) {
                break;
            }
        }
        let _ = self.out.flush();
        // 发送完成不发中断。单端口的 virtio-console 在客户机里只是 hvc 控制台，Linux 往 hvc 写时
        // 提交完缓冲区就原地等我们消费、自己回收（drivers/char/virtio_console.c 的 __send_to_port），
        // 根本不需要这个中断；发了反而让客户机每写一小段就多一次中断加一次读 ISR 的陷出——
        // 开机时 logcat 往 hvc2 写，这类陷出有十来万次。
    }

    fn reset(&mut self) {
        self.shared.lock().unwrap().active = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::irq::testing::RecordingSink;
    use crate::virtio::mmio::{testing as t, VirtioMmio};
    use crate::virtio::queue::testing::Driver;
    use crate::virtio::queue::Buf;

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn output_and_input_flow_through_queues() {
        let mem = GuestMemory::new(0x4000_0000, 1 << 20).unwrap();
        let sink = Arc::new(RecordingSink::default());
        let cap = Capture::default();
        let (console, input) = Console::new(Box::new(cap.clone()));
        let dev = VirtioMmio::new(Box::new(console), mem.clone(), sink.line(49));
        let mut rx = Driver::new(&mem, 0x4000_0000, 16);
        let mut tx = Driver::new(&mem, 0x4000_8000, 16);
        t::init(&dev, &[&rx, &tx], 0);
        assert_eq!(t::config(&dev, 0, 2), 80);

        // 客户机 → 主机
        mem.write(0x4002_0000, b"hello").unwrap();
        let h = tx.submit(&[Buf { addr: 0x4002_0000, len: 5, writable: false }]);
        t::notify(&dev, 1);
        assert_eq!(&*cap.0.lock().unwrap(), b"hello");
        assert_eq!(tx.take_used(), Some((h, 0)));

        // 主机 → 客户机：先到的输入在客户机给出缓冲区之前要排队。
        input.send(b"ab");
        assert_eq!(rx.take_used(), None);
        let h = rx.submit(&[Buf { addr: 0x4003_0000, len: 16, writable: true }]);
        t::notify(&dev, 0);
        assert_eq!(rx.take_used(), Some((h, 2)));
        let mut got = [0u8; 2];
        mem.read(0x4003_0000, &mut got).unwrap();
        assert_eq!(&got, b"ab");
    }
}
