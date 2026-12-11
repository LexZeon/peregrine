//! ARM PL031 实时时钟。只提供「现在几点」，安卓靠它在联网前得到大致正确的时间
//! （证书校验、日志时间戳都依赖它）。

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::bus::MmioDevice;

const DR: u64 = 0x000;
const MR: u64 = 0x004;
const LR: u64 = 0x008;
const CR: u64 = 0x00c;

const ID: [u8; 8] = [0x31, 0x10, 0x04, 0x00, 0x0d, 0xf0, 0x05, 0xb1];

#[derive(Default)]
pub struct Pl031 {
    match_reg: AtomicU32,
    /// 客户机设置时间后与主机时间的差值（秒）。
    offset: AtomicU32,
}

impl Pl031 {
    pub fn new() -> Pl031 {
        Pl031::default()
    }

    fn host_now() -> u32 {
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as u32).unwrap_or(0)
    }
}

impl MmioDevice for Pl031 {
    fn read(&self, offset: u64, _len: u8) -> u64 {
        (match offset {
            DR => Self::host_now().wrapping_add(self.offset.load(Ordering::Relaxed)),
            MR => self.match_reg.load(Ordering::Relaxed),
            LR => Self::host_now().wrapping_add(self.offset.load(Ordering::Relaxed)),
            CR => 1,
            0xfe0..=0xffc if offset % 4 == 0 => ID[((offset - 0xfe0) / 4) as usize] as u32,
            _ => 0,
        }) as u64
    }

    fn write(&self, offset: u64, _len: u8, value: u64) {
        match offset {
            MR => self.match_reg.store(value as u32, Ordering::Relaxed),
            LR => self.offset.store((value as u32).wrapping_sub(Self::host_now()), Ordering::Relaxed),
            _ => {}
        }
    }
}
