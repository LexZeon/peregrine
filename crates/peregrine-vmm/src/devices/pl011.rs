//! ARM PL011 串口。内核早期日志和调试控制台走这里。

use std::collections::VecDeque;
use std::io::Write;
use std::sync::Mutex;

use crate::bus::MmioDevice;
use crate::irq::IrqLine;

const DR: u64 = 0x000;
const FR: u64 = 0x018;
const IBRD: u64 = 0x024;
const FBRD: u64 = 0x028;
const LCR_H: u64 = 0x02c;
const CR: u64 = 0x030;
const IFLS: u64 = 0x034;
const IMSC: u64 = 0x038;
const RIS: u64 = 0x03c;
const MIS: u64 = 0x040;
const ICR: u64 = 0x044;
const DMACR: u64 = 0x048;

const FR_RXFE: u32 = 1 << 4;
const FR_RXFF: u32 = 1 << 6;
const FR_TXFE: u32 = 1 << 7;

const INT_RX: u32 = 1 << 4;
const INT_TX: u32 = 1 << 5;
const INT_RT: u32 = 1 << 6;

/// PrimeCell 识别码：PL011 r1p5。
const ID: [u8; 8] = [0x11, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1];

/// 客户机一次粘贴可能塞进来很多字符，比真实硬件的 16 字节 FIFO 留得宽裕些。
const RX_CAPACITY: usize = 4096;

struct State {
    rx: VecDeque<u8>,
    ibrd: u32,
    fbrd: u32,
    lcr_h: u32,
    cr: u32,
    ifls: u32,
    imsc: u32,
    ris: u32,
    dmacr: u32,
    out: Box<dyn Write + Send>,
}

pub struct Pl011 {
    state: Mutex<State>,
    irq: IrqLine,
}

impl Pl011 {
    /// `out` 接收客户机发出的字节。
    pub fn new(irq: IrqLine, out: Box<dyn Write + Send>) -> Pl011 {
        Pl011 {
            state: Mutex::new(State {
                rx: VecDeque::new(),
                ibrd: 0,
                fbrd: 0,
                lcr_h: 0,
                cr: 0x300,
                ifls: 0x12,
                imsc: 0,
                ris: 0,
                dmacr: 0,
                out,
            }),
            irq,
        }
    }

    /// 把主机侧的输入送给客户机。超出缓冲的部分被丢弃，返回实际收下的字节数。
    pub fn push_input(&self, bytes: &[u8]) -> usize {
        let mut s = self.state.lock().unwrap();
        let room = RX_CAPACITY - s.rx.len();
        let n = bytes.len().min(room);
        s.rx.extend(&bytes[..n]);
        if n > 0 {
            s.ris |= INT_RX | INT_RT;
            self.update_irq(&s);
        }
        n
    }

    fn update_irq(&self, s: &State) {
        self.irq.set(s.ris & s.imsc != 0);
    }
}

impl MmioDevice for Pl011 {
    fn read(&self, offset: u64, _len: u8) -> u64 {
        let mut s = self.state.lock().unwrap();
        let v = match offset {
            DR => {
                let byte = s.rx.pop_front().unwrap_or(0) as u32;
                if s.rx.is_empty() {
                    s.ris &= !(INT_RX | INT_RT);
                    self.update_irq(&s);
                }
                byte
            }
            FR => {
                let mut fr = FR_TXFE;
                if s.rx.is_empty() {
                    fr |= FR_RXFE;
                }
                if s.rx.len() >= RX_CAPACITY {
                    fr |= FR_RXFF;
                }
                fr
            }
            IBRD => s.ibrd,
            FBRD => s.fbrd,
            LCR_H => s.lcr_h,
            CR => s.cr,
            IFLS => s.ifls,
            IMSC => s.imsc,
            RIS => s.ris,
            MIS => s.ris & s.imsc,
            DMACR => s.dmacr,
            0xfe0..=0xffc if offset % 4 == 0 => ID[((offset - 0xfe0) / 4) as usize] as u32,
            _ => 0,
        };
        v as u64
    }

    fn write(&self, offset: u64, _len: u8, value: u64) {
        let value = value as u32;
        let mut s = self.state.lock().unwrap();
        match offset {
            DR => {
                let byte = [value as u8];
                // 换行时刷新，保证日志按行及时出现又不至于每个字符一次系统调用。
                let _ = s.out.write_all(&byte);
                if byte[0] == b'\n' {
                    let _ = s.out.flush();
                }
                // 发送永远立刻完成，所以发送中断始终处于「可以再发」的状态。
                s.ris |= INT_TX;
                self.update_irq(&s);
            }
            IBRD => s.ibrd = value,
            FBRD => s.fbrd = value,
            LCR_H => s.lcr_h = value,
            CR => s.cr = value,
            IFLS => s.ifls = value,
            IMSC => {
                s.imsc = value;
                // 驱动打开发送中断时期待立刻收到一次，好开始往外送数据。
                if value & INT_TX != 0 {
                    s.ris |= INT_TX;
                    let _ = s.out.flush();
                }
                self.update_irq(&s);
            }
            ICR => {
                s.ris &= !value;
                self.update_irq(&s);
            }
            DMACR => s.dmacr = value,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::irq::testing::RecordingSink;
    use std::sync::{Arc, Mutex as StdMutex};

    #[derive(Clone, Default)]
    struct Capture(Arc<StdMutex<Vec<u8>>>);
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
    fn transmits_and_identifies_as_pl011() {
        let sink = Arc::new(RecordingSink::default());
        let cap = Capture::default();
        let uart = Pl011::new(sink.line(33), Box::new(cap.clone()));
        for b in b"hi\n" {
            uart.write(DR, 4, *b as u64);
        }
        assert_eq!(&*cap.0.lock().unwrap(), b"hi\n");
        assert_eq!(uart.read(0xfe0, 4), 0x11);
        assert_eq!(uart.read(0xff0, 4), 0x0d);
        assert_ne!(uart.read(FR, 4) as u32 & FR_TXFE, 0);
    }

    #[test]
    fn receive_raises_and_clears_interrupt() {
        let sink = Arc::new(RecordingSink::default());
        let uart = Pl011::new(sink.line(33), Box::new(std::io::sink()));
        uart.write(IMSC, 4, (INT_RX | INT_RT) as u64);
        assert!(!sink.level(33));
        assert_eq!(uart.push_input(b"ab"), 2);
        assert!(sink.level(33));
        assert_eq!(uart.read(FR, 4) as u32 & FR_RXFE, 0);
        assert_eq!(uart.read(DR, 4), b'a' as u64);
        assert!(sink.level(33), "FIFO 里还有数据时中断应保持");
        assert_eq!(uart.read(DR, 4), b'b' as u64);
        assert!(!sink.level(33));
        assert_ne!(uart.read(FR, 4) as u32 & FR_RXFE, 0);
    }
}
