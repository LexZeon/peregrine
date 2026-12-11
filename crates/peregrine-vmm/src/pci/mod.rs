//! PCI：配置空间和 generic ECAM 主桥。
//!
//! 只做安卓 Cuttlefish 镜像用得到的那部分：一条总线（bus 0）、每个槽位一个功能、
//! 32 位内存 BAR、INTx 中断。

pub mod config;
pub mod host;

pub use config::{ConfigSpace, Ids};
pub use host::{PciError, PciHost, Regions};

/// bus 0 上的槽位数。
pub const SLOTS: u8 = 32;

/// 主桥引出的 INTx 线条数（INTA–D）。
pub const INTX_LINES: usize = 4;

/// 槽位 `slot` 的第 `pin` 根引脚（0 = INTA）接在主桥的第几条 INTx 线上。
///
/// 按槽位号轮转，让相邻槽位的 INTA 落在不同的线上，少一些共享。
/// 主桥和固件表（设备树的 `interrupt-map`）必须用同一条规则，所以放在这里。
pub const fn intx_line(slot: u8, pin: u8) -> usize {
    (slot as usize + pin as usize) % INTX_LINES
}

/// 挂在主桥上的设备：处理落进自己 BAR 的访问。配置空间由主桥代管。
pub trait PciDevice: Send + Sync {
    /// `bar` 是 BAR 序号，`offset` 相对 BAR 基址，`len` 是 1/2/4/8。
    fn read_bar(&self, bar: usize, offset: u64, len: u8) -> u64;
    fn write_bar(&self, bar: usize, offset: u64, len: u8, value: u64);
}
