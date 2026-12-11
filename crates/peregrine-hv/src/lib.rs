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

mod boost;
pub use boost::{process_cpu_time, BoostMode, BoostStatus, HostBoost};

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod hvf;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use hvf::{Vcpu, Vm};

#[cfg(windows)]
mod whpx;
#[cfg(windows)]
pub use whpx::{Doorbell, Vcpu, Vm};

// x86 MMIO 指令解码是纯逻辑，测试时在任何主机上都编译，方便在 macOS 上跑单元测试。
#[cfg(any(all(windows, target_arch = "x86_64"), test))]
mod x86_mmio;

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

/// 后端替 VMM 做掉了哪些事。
#[derive(Clone, Copy, Debug)]
pub struct Caps {
    /// PSCI（CPU_ON / CPU_OFF / SYSTEM_OFF / SYSTEM_RESET）由 hypervisor 处理，VMM 不会看到这些调用。
    /// 为真时：VMM 创建全部 vCPU，只给 0 号核设置启动寄存器，所有 vCPU 线程直接调 run()；
    /// 从核由后端在创建时置为「等待启动」，客户机关机 / 重启时 run() 返回 Shutdown / Reset。
    pub psci: bool,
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

/// 值是单个 u64 的寄存器：通用寄存器、控制寄存器和启动 / 系统调用相关的几个 MSR。
/// 段寄存器和描述符表寄存器不是单个 u64，分别用 [`SegReg`] / [`TableReg`] 和
/// `Vcpu::segment` / `Vcpu::table` 一族方法读写，这样不会出现「寄存器和值的类型对不上」的运行时错误。
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reg {
    Rax,
    Rcx,
    Rdx,
    Rbx,
    Rsp,
    Rbp,
    Rsi,
    Rdi,
    R8,
    R9,
    R10,
    R11,
    R12,
    R13,
    R14,
    R15,
    Rip,
    Rflags,
    Cr0,
    Cr2,
    Cr3,
    Cr4,
    Cr8,
    /// IA32_EFER。
    Efer,
    /// IA32_KERNEL_GS_BASE。
    KernelGsBase,
    /// IA32_APIC_BASE。
    ApicBase,
    /// IA32_PAT。
    Pat,
    SysenterCs,
    SysenterEip,
    SysenterEsp,
    Star,
    Lstar,
    Cstar,
    Sfmask,
    Tsc,
}

/// 段寄存器（含 LDTR / TR）。
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegReg {
    Es,
    Cs,
    Ss,
    Ds,
    Fs,
    Gs,
    Ldtr,
    Tr,
}

/// 段寄存器的值（选择子加上隐藏的描述符缓存）。
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Segment {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    /// 描述符属性，位序与 GDT 描述符的 flags 相同：
    /// Type 位 0..=3、S 位 4、DPL 位 5..=6、P 位 7、AVL 位 12、L 位 13、D/B 位 14、G 位 15。
    /// 例如 64 位代码段是 `0xA09B`，平坦数据段是 `0xC093`。
    pub attributes: u16,
}

/// 描述符表寄存器。
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableReg {
    Idtr,
    Gdtr,
}

/// 描述符表寄存器的值。
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DescriptorTable {
    pub base: u64,
    pub limit: u16,
}

/// x86_64：交给内核态 LAPIC 投递的一次中断请求（IOAPIC 重定向表项和 MSI 都翻译成它）。
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterruptRequest {
    pub kind: InterruptKind,
    /// 目的地是逻辑 APIC ID（否则是物理 APIC ID）。
    pub logical_destination: bool,
    /// 电平触发（否则是边沿触发）。电平触发的中断在客户机 EOI 时产生 [`VcpuExit::ApicEoi`]。
    pub level_triggered: bool,
    /// 目的 APIC ID。vCPU 序号就是它的 APIC ID。
    pub destination: u32,
    pub vector: u8,
}

/// x86_64：中断投递方式（APIC delivery mode）。
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptKind {
    Fixed,
    LowestPriority,
    Nmi,
    Init,
    Sipi,
    /// LINT1（通常接 NMI）。
    LocalInt1,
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
    /// 客户机写未映射的物理地址，指令已经跳过。`data` 已按 `len` 截断。
    ///
    /// `data` 为 `None` 表示后端还没读写入的值：WHPX 上读源寄存器要单独一次 hypervisor 调用
    /// （约 4 微秒，和整个陷出的 VMM 处理时间同一量级），而 virtio 的通知寄存器之类只看地址、
    /// 不看值。设备真要这个值时调用 `Vcpu::mmio_write_data`，只能在下一次 `run` 之前调用。
    MmioWrite { addr: u64, len: u8, data: Option<u64> },
    /// x86：端口读。完成后调用 `Vcpu::complete_io_in`。
    IoIn { port: u16, len: u8 },
    /// x86：端口写。
    IoOut { port: u16, len: u8, data: u32 },
    /// x86_64：客户机执行了 CPUID，且该叶子在 `Vm::set_cpuid_exits` 设置的列表里。
    /// `eax..edx` 是 hypervisor 算出的默认结果；VMM 按需改写后调用 `Vcpu::complete_cpuid`。
    #[cfg(target_arch = "x86_64")]
    Cpuid { leaf: u32, subleaf: u32, eax: u32, ebx: u32, ecx: u32, edx: u32 },
    /// x86_64：客户机读了 hypervisor 不认识的 MSR。完成后调用 `Vcpu::complete_msr_read`，
    /// 或者用 `Vcpu::inject_exception` 注入 #GP。
    #[cfg(target_arch = "x86_64")]
    MsrRead { msr: u32 },
    /// x86_64：客户机写了 hypervisor 不认识的 MSR。完成后调用 `Vcpu::complete_msr_write`，
    /// 或者用 `Vcpu::inject_exception` 注入 #GP。
    #[cfg(target_arch = "x86_64")]
    MsrWrite { msr: u32, value: u64 },
    /// x86_64：客户机对一个电平触发的中断做了 EOI，用户态 IOAPIC 据此重新评估中断线。
    #[cfg(target_arch = "x86_64")]
    ApicEoi { vector: u8 },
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
/// 告诉操作系统这个进程要的是速度、不是省电。创建虚拟机时会自动调用；单独导出来是为了
/// 让基准测试能量出「调用前后」主机本身差多少。只有 Windows 上有事可做。
pub fn prefer_performance() {
    #[cfg(windows)]
    whpx::prefer_performance();
}

/// 把当前线程降到最低优先级：只在别的线程都不要 CPU 时才跑（对照试验用）。目前只在 Windows 上有作用。
pub fn lowest_priority_for_current_thread() {
    #[cfg(windows)]
    whpx::lowest_priority_for_current_thread();
}

/// 主机上 `count` 个最低优先级的空转线程，丢掉时停下（对照试验用）。
///
/// 主机核闲下来会进深度休眠、降频。虚拟机里的线程互相唤醒、设备线程叫醒 vCPU、广播刷 TLB，都要等
/// 对应的物理核醒过来。让闲着的核空转（最低优先级，有别的事要做时让出来）就能量出这部分代价。
pub struct IdleSpinners {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl IdleSpinners {
    pub fn start(count: usize) -> IdleSpinners {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let threads = (0..count)
            .filter_map(|i| {
                let stop = stop.clone();
                std::thread::Builder::new()
                    .name(format!("idle-spin-{i}"))
                    .spawn(move || {
                        lowest_priority_for_current_thread();
                        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                            std::hint::spin_loop();
                        }
                    })
                    .ok()
            })
            .collect();
        IdleSpinners { stop, threads }
    }

    pub fn count(&self) -> usize {
        self.threads.len()
    }
}

impl Drop for IdleSpinners {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// 在 vCPU 线程开头调用：让系统把这个线程当作要速度的前台工作，放到性能核上跑。
///
/// 大小核混合的机器（Apple M 系列、高通 / 英伟达的 Windows on Arm、Intel 12 代以后）上，
/// 系统默认会把没有窗口的后台程序的线程放到能效核。`vcpus` 是虚拟机的 vCPU 数：性能核比它少时
/// 不限定核，只提高等级。
pub fn prefer_performance_for_vcpu_thread(vcpus: u32) {
    #[cfg(windows)]
    whpx::prefer_performance_for_thread(vcpus);
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let _ = vcpus;
        hvf::prefer_performance_for_thread();
    }
    #[cfg(not(any(windows, all(target_os = "macos", target_arch = "aarch64"))))]
    let _ = vcpus;
}

/// 在设备工作线程（读写磁盘、收发网络包）开头调用：要速度、不被节流，但不限定在性能核上。
///
/// 客户机等着这些线程完成 IO：Windows ARM64 上实测，没设置时同一个 4 KiB 的读在工作线程里
/// 要 36 微秒，在一直忙着的线程里只要 4 微秒；叫醒它、发一次中断也各要二十多微秒。
/// 但它们不能和 vCPU 抢性能核：8 个 vCPU 加 4 个磁盘线程（处理完一批还原地轮询 200 微秒）
/// 和显卡、网卡线程挤在 10 个性能核上时，vCPU 被抢占，客户机里排队的自旋锁整机卡住好几秒
/// （见 `whpx::prefer_performance_for_thread`）。性能核忙的时候，它们去能效核上跑。
/// 环境变量 `PEREGRINE_IO_PERF`（对照试验用）：0 什么都不做，2 像以前那样也限定在性能核上。
pub fn prefer_performance_for_io_thread() {
    let mode = std::env::var("PEREGRINE_IO_PERF").ok();
    if mode.as_deref() == Some("0") {
        return;
    }
    #[cfg(windows)]
    whpx::prefer_performance_for_io_thread(mode.as_deref() == Some("2"));
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    hvf::prefer_performance_for_thread();
}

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
