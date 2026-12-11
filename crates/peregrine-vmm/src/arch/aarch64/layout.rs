//! arm64 客户机的物理地址布局。
//!
//! ```text
//! 0x0400_0000  PL011 串口            SPI 1
//! 0x0401_0000  PL031 时钟
//! 0x0500_0000  virtio-mmio 插槽 ×64  SPI 16..80（每槽 0x200）
//! 0x0800_0000  GICv3 distributor
//! 0x0802_0000  GICv2m MSI 帧（PCI 设备的 MSI-X 落在 SPI 128..256）
//! 0x080A_0000  GICv3 redistributor（每 vCPU 0x20000，后端可能保留更大一段）
//! 0x1000_0000  PCI 32 位内存窗口     SPI 96..128（每个槽位一条 INTx）
//! 0x3EFF_0000  PCI 端口窗口
//! 0x3F00_0000  PCI ECAM（只有 bus 0）
//! 0x4000_0000  内存
//! ```
//!
//! 固定地址的设备都放在 GIC 之下，redistributor 区域之上只有 PCI（有 PCI 设备时才存在），
//! 这样后端给 redistributor 保留多大的区域都不容易和别的设备撞上。
//!
//! PCI 三段的位置照抄 QEMU virt 机型的低位布局：安卓 Cuttlefish 的 sepolicy 和
//! `androidboot.boot_devices=3f000000.pcie` 都认这个 ECAM 地址。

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
/// GICv2m 帧：位置和 QEMU virt 机型一样，在 distributor（64K）之后、WHP 的 ITS 帧（0x0808_0000）之前。
pub const GIC_V2M_BASE: u64 = 0x0802_0000;
pub const GIC_V2M_SIZE: u64 = 0x1000;
pub const GIC_REDIST_BASE: u64 = 0x080A_0000;

pub const PCI_MMIO_BASE: u64 = 0x1000_0000;
pub const PCI_MMIO_SIZE: u64 = 0x2eff_0000;
/// 64 位可预取窗口：放 GPU 主机可见内存区这类按 GiB 计的 BAR。只在有设备要用时才开，
/// 开了的话客户机内存不能超过它的起点（32 GiB）。
pub const PCI_MMIO64_BASE: u64 = 0x8_0000_0000;
pub const PCI_MMIO64_SIZE: u64 = 0x8_0000_0000;
pub const PCI_PIO_BASE: u64 = 0x3eff_0000;
pub const PCI_PIO_SIZE: u64 = 0x1_0000;
pub const PCI_ECAM_BASE: u64 = 0x3f00_0000;
/// ECAM 里每条总线占 1 MiB。
pub const PCI_ECAM_SIZE: u64 = 0x10_0000;
/// PCI 各槽位的中断线依次占用的第一个 SPI（共 32 条，排在 virtio-mmio 的 16..80 之后）。
pub const PCI_FIRST_SPI: u32 = 96;
/// PCI 设备的 MSI-X 消息落在这段 SPI 上（经 GICv2m 帧），紧跟在 INTx 的 32 条之后。
/// 中断控制器的 SPI 不够时相应缩短。
pub const PCI_MSI_FIRST_SPI: u32 = PCI_FIRST_SPI + 32;
pub const PCI_MSI_SPIS: u32 = 128;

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
