//! 虚拟化后端抽象。
//!
//! Peregrine 只做「同架构」虚拟化：arm64 主机跑 arm64 安卓，x86_64 主机跑 x86_64 安卓。
//! 每个平台只编译一个后端，并以同名类型 [`Vm`] / [`Vcpu`] 导出，上层不经过 trait object，
//! vCPU 退出处理这条最热的路径上没有动态分发。
//!
//! | 主机                     | 后端                      | 客户机   |
//! |--------------------------|---------------------------|----------|
//! | macOS / Apple Silicon    | Hypervisor.framework      | aarch64  |
//! | Windows / ARM64          | Windows Hypervisor Platform | aarch64 |
//! | Windows / x64            | Windows Hypervisor Platform | x86_64  |

use std::time::Duration;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod hvf;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use hvf::{Vcpu, Vm};

#[cfg(windows)]
mod whpx;
#[cfg(windows)]
pub use whpx::{Vcpu, Vm};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// 后端 API 返回了错误码。
    #[error("{op} 失败: 错误码 {code:#x}{hint}")]
    Backend {
        op: &'static str,
        code: i64,
        hint: &'static str,
    },
    #[error("当前主机不支持: {0}")]
    Unsupported(String),
    #[error("参数无效: {0}")]
    InvalidArgument(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// 客户机物理内存映射权限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemPerm {
    pub read: bool,
    pub write: bool,
    pub exec: bool,
}

impl MemPerm {
    pub const RWX: MemPerm = MemPerm { read: true, write: true, exec: true };
    pub const RX: MemPerm = MemPerm { read: true, write: false, exec: true };
    pub const RW: MemPerm = MemPerm { read: true, write: true, exec: false };
}

/// 创建虚拟机时的参数。
#[derive(Clone, Debug)]
pub struct VmConfig {
    pub vcpu_count: u32,
    /// 客户机物理地址空间需要覆盖到的最高地址（不含）。后端据此选择 IPA 位宽。
    pub max_guest_addr: u64,
    /// aarch64：GICv3 distributor 基址。
    pub gic_dist_base: u64,
    /// aarch64：GICv3 redistributor 区域基址（每个 vCPU 连续占用一帧）。
    pub gic_redist_base: u64,
}

/// 后端实际创建出的中断控制器布局，用来生成设备树。
#[derive(Clone, Copy, Debug, Default)]
pub struct GicInfo {
    pub dist_base: u64,
    pub dist_size: u64,
    pub redist_base: u64,
    /// 单个 vCPU 的 redistributor 帧大小。
    pub redist_size_per_cpu: u64,
    /// 后端为 redistributor 保留的整段地址空间大小（这段里不能放别的设备）。
    pub redist_region_size: u64,
    /// 第一个可用的 SPI INTID（通常是 32）。
    pub spi_base: u32,
    pub spi_count: u32,
}

/// 通用寄存器。只暴露直接启动内核和处理 PSCI 所需的那部分。
#[cfg(target_arch = "aarch64")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reg {
    /// X0..=X30
    X(u8),
    Pc,
    /// PSTATE（HVF 里叫 CPSR）。
    Pstate,
}

/// vCPU 从客户机退出到 VMM 的原因。
///
/// 后端会在内部消化掉不需要设备模型参与的退出（例如被陷入的调试寄存器访问），
/// 那种情况返回 [`VcpuExit::Continue`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VcpuExit {
    /// 客户机读取了未映射的物理地址（MMIO）。设备模型算出值后调用
    /// [`Vcpu::complete_mmio_read`]，再继续 `run`。
    MmioRead { addr: u64, len: u8 },
    /// 客户机写未映射的物理地址。`data` 已按 `len` 截断。
    MmioWrite { addr: u64, len: u8, data: u64 },
    /// x86：端口读。完成后调用 `Vcpu::complete_io_in`。
    IoIn { port: u16, len: u8 },
    /// x86：端口写。
    IoOut { port: u16, len: u8, data: u32 },
    /// aarch64：HVC/SMC（PSCI / SMCCC）。参数在 X0..X3，返回值写回 X0。
    Hypercall,
    /// 客户机在等中断（WFI / HLT），而后端没有在内核里替我们等。
    /// `timeout` 是到虚拟定时器触发的时间；`None` 表示只能等外部中断。
    WaitForInterrupt { timeout: Option<Duration> },
    /// 客户机请求关机。
    Shutdown,
    /// 客户机请求重启。
    Reset,
    /// 被 [`Vm::kick`] 打断。
    Canceled,
    /// 后端已处理，直接再次进入客户机即可。
    Continue,
    /// 无法处理的退出，带上原始信息便于排查。
    Unknown { reason: u64, info: u64 },
}

/// 当前主机虚拟化能力的自检结果（`peregrine doctor` 用）。
#[derive(Clone, Debug)]
pub struct HostCheck {
    pub backend: &'static str,
    pub available: bool,
    pub detail: String,
    /// 不可用时给用户的修复建议。
    pub fix: Option<String>,
}

/// 检查当前主机能否创建虚拟机。不会留下任何副作用。
pub fn check_host() -> HostCheck {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        hvf::check_host()
    }
    #[cfg(windows)]
    {
        whpx::check_host()
    }
    #[cfg(not(any(all(target_os = "macos", target_arch = "aarch64"), windows)))]
    {
        HostCheck {
            backend: "none",
            available: false,
            detail: "这个平台还没有虚拟化后端".into(),
            fix: None,
        }
    }
}
