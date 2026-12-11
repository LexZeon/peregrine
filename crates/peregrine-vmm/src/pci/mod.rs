//! PCI：配置空间和 generic ECAM 主桥。
//!
//! 只做安卓 Cuttlefish 镜像用得到的那部分：一条总线（bus 0）、每个槽位一个功能、
//! 32 位内存 BAR、INTx 和 MSI-X 中断。

pub mod config;
pub mod host;
pub mod msix;

pub use config::{ConfigSpace, Ids};
pub use host::{PciError, PciHost, Regions};

/// bus 0 上的槽位数。
pub const SLOTS: u8 = 32;

/// 主桥引出的中断线条数：每个槽位一条。
///
/// 真实硬件只有 INTA–D 四条线、各槽位轮流共用；共用的代价是每次中断客户机都要把同一条线上
/// 所有设备的状态寄存器读一遍，在虚拟机里每读一次就是一次陷出。安卓要二十多个设备，
/// 中断控制器的线又多得用不完，所以这里一个槽位独占一条。
pub const INTX_LINES: usize = SLOTS as usize;

/// 槽位 `slot` 的第 `pin` 根引脚（0 = INTA）接在主桥的第几条中断线上。
///
/// 设备都是单功能、只用 INTA，于是第 n 号槽位就用第 n 条线；其余引脚按惯例轮转，实际用不到。
/// 主桥和固件表（设备树的 `interrupt-map`）必须用同一条规则，所以放在这里。
pub const fn intx_line(slot: u8, pin: u8) -> usize {
    (slot as usize + pin as usize) % INTX_LINES
}

/// 挂在主桥上的设备：处理落进自己 BAR 的访问。配置空间由主桥代管。
pub trait PciDevice: Send + Sync {
    /// `bar` 是 BAR 序号，`offset` 相对 BAR 基址，`len` 是 1/2/4/8。
    fn read_bar(&self, bar: usize, offset: u64, len: u8) -> u64;
    fn write_bar(&self, bar: usize, offset: u64, len: u8, value: u64);

    /// 见 [`crate::bus::MmioDevice::uses_write_value`]。
    fn uses_bar_write_value(&self, _bar: usize, _offset: u64) -> bool {
        true
    }

    /// 客户机写过配置空间之后，主桥把 MSI-X capability 里 Message Control 的当前值转告设备
    /// （只对声明了 MSI-X 的设备调用）。
    fn msix_control(&self, _control: u16) {}

    /// 客户机写过配置空间之后，主桥告诉设备它现在有哪些 BAR 在译码、各在什么地址
    /// （`(BAR 序号, 客户机物理地址)`；没列出的 BAR 不译码）。设备要在客户机物理地址上做点什么
    /// （比如登记门铃）时用。
    fn bars_decoded(&self, _bars: &[(usize, u64)]) {}
}
