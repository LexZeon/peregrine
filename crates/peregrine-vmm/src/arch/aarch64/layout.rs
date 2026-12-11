//! arm64 客户机的物理地址布局。
//!
//! ```text
//! 0x0400_0000  PL011 串口            SPI 1
//! 0x0401_0000  PL031 时钟
//! 0x0500_0000  virtio-mmio 插槽 ×64  SPI 16..80（每槽 0x200）
//! 0x0800_0000  GICv3 distributor
//! 0x080A_0000  GICv3 redistributor（每 vCPU 0x20000，后端可能保留更大一段）
//! 0x4000_0000  内存
//! ```
//!
//! 所有设备都放在 GIC 之下，redistributor 区域到内存起点之间留空，
//! 这样无论后端给 redistributor 保留多大的区域都不会和别的设备撞上。

pub const UART_BASE: u64 = 0x0400_0000;
pub const UART_SIZE: u64 = 0x1000;
pub const UART_SPI: u32 = 1;

pub const RTC_BASE: u64 = 0x0401_0000;
pub const RTC_SIZE: u64 = 0x1000;

pub const VIRTIO_BASE: u64 = 0x0500_0000;
pub const VIRTIO_SLOT_SIZE: u64 = 0x200;
pub const VIRTIO_SLOTS: u32 = 64;
pub const VIRTIO_FIRST_SPI: u32 = 16;

pub const GIC_DIST_BASE: u64 = 0x0800_0000;
pub const GIC_REDIST_BASE: u64 = 0x080A_0000;

pub const RAM_BASE: u64 = 0x4000_0000;

/// SPI 编号（设备树里用的）到 GIC INTID。
pub const fn spi_intid(spi: u32) -> u32 {
    32 + spi
}

/// vCPU 序号对应的 MPIDR 亲和值（Aff0 最多 16 个，其余进 Aff1）。
pub const fn mpidr(index: u32) -> u64 {
    ((index as u64 / 16) << 8) | (index as u64 % 16)
}

/// EL1h，DAIF 全屏蔽：内核入口要求的处理器状态。
pub const PSTATE_EL1H_MASKED: u64 = 0x3c5;
