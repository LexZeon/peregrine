//! ARM64 主机上的 WHP 后端（arm64 客户机）。
//!
//! 和 HVF 后端最大的不同：GICv3、虚拟定时器、WFI 和 PSCI 全部在 hypervisor 里，
//! VMM 既不模拟中断控制器，也看不到 HVC / SMC（见 [`Vm::caps`]）。`run` 只会返回三类退出：
//! 访问了没有映射的客户机物理地址（MMIO）、客户机请求关机 / 重启、被 [`Vm::kick`] 踢出。
//!
//! 流程和取值对照的是 `WinHvPlatformDefs.h`、微软的 arm64 示例，以及 QEMU 的
//! `target/arm/whpx/whpx-all.c`、`hw/intc/arm_gicv3_whpx.c`。

// abi 里的常量沿用头文件的名字，用在 match 模式里会触发命名风格检查。
#![allow(non_upper_case_globals)]

use std::marker::PhantomData;
use std::mem::size_of;
use std::sync::{Arc, Mutex};

use super::abi::*;
use super::{check, require_host, Api, Partition};
use crate::{Caps, Error, GicInfo, MemPerm, Reg, Result, VcpuExit, VmConfig};

/// 没有 ARM64 支持（或缺函数）时需要的系统版本。
pub(crate) const MIN_OS: &str = "升级到 Windows 11 24H2（内部版本 26100.3915）或更新的版本";

/// `check_host` 成功时附在后面的说明。
pub(crate) const SUMMARY: &str = "GICv3、虚拟定时器、PSCI 都在 hypervisor 内";

/// GICv3 distributor 帧大小（体系结构规定 64K）。
const GIC_DIST_SIZE: u64 = 0x1_0000;
/// 每个 vCPU 的 redistributor 占两个 64K 帧（RD_base + SGI_base）。
const GIC_REDIST_SIZE: u64 = 0x2_0000;
/// ITS 帧（控制帧 + 转换帧）。我们不启用 LPI，但 IC 参数要求给一个有效地址。
const GIC_ITS_SIZE: u64 = 0x2_0000;
/// GIC 帧的对齐要求。
const GIC_FRAME_ALIGN: u64 = 0x1_0000;
/// 虚拟定时器 PPI 的 INTID（设备树里的 PPI 11）。
const INTID_VTIMER: u32 = 27;
/// PMU 溢出中断 PPI 的 INTID（设备树里的 PPI 7）。
const INTID_PMU: u32 = 23;
/// 对外声明的 SPI 数量。WHP 没有接口查询 hypervisor 的 GIC 实际支持多少 SPI，
/// 这里取 QEMU virt 机型在 WHPX 上使用的数量（`NUM_IRQS` = 256）。
const SPI_COUNT: u32 = 256;

// ESR_EL2 的字段。
const EC_DATA_ABORT_LOWER: u64 = 0x24;
const ESR_IL: u64 = 1 << 25;
const ESR_ISV: u64 = 1 << 24;
const ESR_SSE: u64 = 1 << 21;
const ESR_SF: u64 = 1 << 15;
const ESR_CM: u64 = 1 << 8;
const ESR_WNR: u64 = 1 << 6;

fn features_supported(api: &Api) -> std::result::Result<(), String> {
    match api.features() {
        Ok(features) if features & WHV_CAPABILITY_FEATURE_ARM64_SUPPORT != 0 => {}
        Ok(features) => {
            return Err(format!(
                "这个系统的 Windows Hypervisor Platform 不支持 ARM64 客户机（Features = {features:#x}，Arm64Support 位为 0）"
            ));
        }
        Err(e) => return Err(format!("查询 Windows Hypervisor Platform 的功能位失败: {e}")),
    }
    if api.WHvRequestInterrupt.is_none() {
        return Err("WinHvPlatform.dll 里没有 WHvRequestInterrupt".into());
    }
    Ok(())
}

/// `check_host` 用：这一版 WHP 有没有 ARM64 后端需要的功能。失败时返回（现象，修复建议）。
pub(crate) fn check_features(api: &Api) -> std::result::Result<(), (String, String)> {
    features_supported(api).map_err(|detail| (detail, MIN_OS.to_string()))
}

/// `check_host` 用：按默认布局建一个单核分区再删掉。
pub(crate) fn probe(api: &'static Api) -> Result<()> {
    create_partition(api, 1, 0x0800_0000, 0x0808_0000).map(drop)
}

/// 创建分区、配置内核态 GICv3 并完成 `WHvSetupPartition`。
fn create_partition(api: &'static Api, vcpu_count: u32, gic_dist_base: u64, gic_its_base: u64) -> Result<Partition> {
    let partition = Partition::create(api)?;
    partition.set_property(
        "WHvSetPartitionProperty(ProcessorCount)",
        WHvPartitionPropertyCodeProcessorCount,
        &vcpu_count,
    )?;

    // 中断控制器必须在 WHvSetupPartition 之前配好，否则 Setup 返回 WHV_E_INVALID_PARTITION_CONFIG。
    // redistributor 的基址不在这里，而是每个 vCPU 单独写 GicrBaseGpa 寄存器。
    let ic = WHV_ARM64_IC_PARAMETERS {
        EmulationMode: WHvArm64IcEmulationModeGicV3,
        Reserved: 0,
        GicV3Parameters: WHV_ARM64_IC_GIC_V3_PARAMETERS {
            GicdBaseAddress: gic_dist_base,
            GitsTranslaterBaseAddress: gic_its_base,
            Reserved: 0,
            // 不向客户机暴露 LPI / ITS（设备树里也不描述），和 QEMU 一致。
            GicLpiIntIdBits: 0,
            GicPpiOverflowInterruptFromCntv: INTID_VTIMER,
            GicPpiPerformanceMonitorsInterrupt: INTID_PMU,
            Reserved1: [0; 6],
        },
    };
    partition.set_property(
        "WHvSetPartitionProperty(Arm64IcParameters)",
        WHvPartitionPropertyCodeArm64IcParameters,
        &ic,
    )?;
    partition.setup()?;
    Ok(partition)
}

/// 一台虚拟机（一个 WHP 分区）。
pub struct Vm {
    partition: Partition,
    request_interrupt: FnWHvRequestInterrupt,
    gic: GicInfo,
    vcpu_count: u32,
    /// 下标是 vCPU 序号，值表示这个 vCPU 当前是否存在。
    /// `kick` 和 vCPU 的创建 / 销毁都在这把锁里进行，所以不会去取消一个已经删除的 vCPU。
    created: Mutex<Vec<bool>>,
    /// 见 [`Vm::trigger_edge_spi`]。
    edge: Mutex<()>,
}

// `Vm` 要在 vCPU 线程和设备线程之间共享。
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Vm>();
};

impl Vm {
    pub fn new(cfg: &VmConfig) -> Result<Arc<Vm>> {
        let api = Api::get()?;
        require_host(api, cfg)?;
        features_supported(api).map_err(|detail| Error::Unsupported(format!("{detail}，需要{MIN_OS}")))?;
        let request_interrupt = api
            .WHvRequestInterrupt
            .ok_or_else(|| Error::Unsupported("WinHvPlatform.dll 里没有 WHvRequestInterrupt".into()))?;

        let redist_region_size = GIC_REDIST_SIZE * cfg.vcpu_count as u64;
        for (name, base) in [("distributor", cfg.gic_dist_base), ("redistributor", cfg.gic_redist_base)] {
            if base % GIC_FRAME_ALIGN != 0 {
                return Err(Error::InvalidArgument(format!(
                    "GIC {name} 基址 {base:#x} 没有按 {GIC_FRAME_ALIGN:#x} 对齐"
                )));
            }
        }
        // ITS 帧紧贴着放在 redistributor 区域前面。默认布局（GICD 0x0800_0000、GICR 0x080A_0000）下
        // 它落在 0x0808_0000，和 QEMU virt 机型传给 WHP 的地址相同。VMM 不能在这 128K 里放别的设备。
        let its_base = cfg.gic_redist_base.checked_sub(GIC_ITS_SIZE).filter(|&its| {
            cfg.gic_dist_base
                .checked_add(GIC_DIST_SIZE)
                .is_some_and(|dist_end| dist_end <= its)
        });
        let Some(its_base) = its_base else {
            return Err(Error::InvalidArgument(format!(
                "GIC 布局不合适：distributor（{:#x}）必须在 redistributor（{:#x}）之前，\
                 并且两者之间至少留出 {:#x} 字节给 ITS 帧",
                cfg.gic_dist_base,
                cfg.gic_redist_base,
                GIC_DIST_SIZE + GIC_ITS_SIZE
            )));
        };
        if cfg.gic_redist_base.checked_add(redist_region_size).is_none() {
            return Err(Error::InvalidArgument("GIC redistributor 区域超出了地址空间".into()));
        }

        let partition = create_partition(api, cfg.vcpu_count, cfg.gic_dist_base, its_base)?;
        log::debug!(
            "WHPX GIC: dist {:#x}, ITS {its_base:#x}, redist {:#x} 起每 CPU {GIC_REDIST_SIZE:#x}, {} 个 vCPU",
            cfg.gic_dist_base,
            cfg.gic_redist_base,
            cfg.vcpu_count
        );

        Ok(Arc::new(Vm {
            partition,
            request_interrupt,
            gic: GicInfo {
                dist_base: cfg.gic_dist_base,
                dist_size: GIC_DIST_SIZE,
                redist_base: cfg.gic_redist_base,
                redist_size_per_cpu: GIC_REDIST_SIZE,
                redist_region_size,
                spi_base: 32,
                spi_count: SPI_COUNT,
            },
            vcpu_count: cfg.vcpu_count,
            created: Mutex::new(vec![false; cfg.vcpu_count as usize]),
            edge: Mutex::new(()),
        }))
    }

    pub fn gic_info(&self) -> GicInfo {
        self.gic
    }

    /// hypervisor 自己处理 PSCI：从核在创建时被置为「等待启动」，客户机调 CPU_ON 时由
    /// hypervisor 设好入口并放行；SYSTEM_OFF / SYSTEM_RESET 以 `Shutdown` / `Reset` 退出。
    pub fn caps(&self) -> Caps {
        Caps { psci: true }
    }

    /// 把主机内存映射进客户机物理地址空间。
    ///
    /// # Safety
    /// `host` 开始的 `len` 字节必须在虚拟机存活期间一直有效，且按 4K 页对齐。
    pub unsafe fn map_memory(&self, gpa: u64, host: *mut u8, len: usize, perm: MemPerm) -> Result<()> {
        self.partition.map(gpa, host, len, perm)
    }

    /// 提前备好一段已经映射的客户机内存（见 [`crate::Vm`] 各后端的说明）。返回 `false` 表示这里
    /// 不需要或做不到，调用方不必再试后面的部分。主机可用内存不宽裕时也返回 `false`：
    /// 备好的内存会立刻占用物理内存，不能为了快把主机挤得去换页。
    pub fn prefault_memory(&self, gpa: u64, len: usize) -> Result<bool> {
        if !super::memory_to_spare(len as u64) {
            return Ok(false);
        }
        self.partition.populate(gpa, len as u64)
    }

    pub fn unmap_memory(&self, gpa: u64, len: usize) -> Result<()> {
        self.partition.unmap(gpa, len)
    }

    /// 创建第 `index` 个 vCPU。WHP 不限制线程，但为了和 HVF 后端一致，请在将要运行它的线程上调用。
    ///
    /// 0 号核创建后可以直接运行；其余的核处于「等待启动」状态，它们的 `run` 会阻塞在 hypervisor 里，
    /// 直到客户机用 PSCI CPU_ON 启动它们，所以不需要（也不应该）给它们设置启动寄存器。
    pub fn create_vcpu(self: &Arc<Self>, index: u32) -> Result<Vcpu> {
        if index >= self.vcpu_count {
            return Err(Error::InvalidArgument(format!(
                "vCPU 序号 {index} 超出范围（共 {} 个）",
                self.vcpu_count
            )));
        }
        let mut created = self.created.lock().unwrap();
        if created[index as usize] {
            return Err(Error::InvalidArgument(format!("vCPU {index} 已经创建")));
        }
        self.partition.create_vp(index)?;
        if let Err(e) = self.init_vcpu(index) {
            self.partition.delete_vp(index);
            return Err(e);
        }
        created[index as usize] = true;
        Ok(Vcpu {
            vm: self.clone(),
            index,
            exit: WHV_RUN_VP_EXIT_CONTEXT::ZERO,
            pending_read: None,
            pending_write: None,
            _not_send: PhantomData,
        })
    }

    fn init_vcpu(&self, index: u32) -> Result<()> {
        // 亲和值和设备树 cpu 节点的 reg 一致：Aff0 不超过 15（SGI 目标列表只有 16 位）。
        // 位 31 是 MPIDR_EL1 的 RES1 位，QEMU 写这个寄存器时也带着它。
        let mpidr = ((index as u64 / 16) << 8) | (index as u64 % 16) | (1 << 31);
        self.partition.set_regs(
            index,
            "WHvSetVirtualProcessorRegisters(MPIDR_EL1)",
            &[WHvArm64RegisterMpidrEl1],
            &[WHV_REGISTER_VALUE::from_u64(mpidr)],
        )?;

        // 每个 vCPU 的 redistributor 帧基址，运行前必须写。
        let gicr = self.gic.redist_base + GIC_REDIST_SIZE * index as u64;
        self.partition.set_regs(
            index,
            "WHvSetVirtualProcessorRegisters(GICR_BASE_GPA)",
            &[WHvArm64RegisterGicrBaseGpa],
            &[WHV_REGISTER_VALUE::from_u64(gicr)],
        )?;

        if index != 0 {
            self.partition.suspend_until_started(index)?;
        }
        Ok(())
    }

    /// 拉高或拉低一条 SPI 中断线。任意线程可调用。
    #[inline]
    pub fn set_spi(&self, intid: u32, level: bool) -> Result<()> {
        let control = WHV_INTERRUPT_CONTROL {
            TargetPartition: 0,
            InterruptControl: WHvArm64InterruptTypeFixed | if level { WHV_INTERRUPT_CONTROL2_ASSERTED } else { 0 },
            DestinationAddress: 0,
            RequestedVector: intid,
            TargetVtl: 0,
            ReservedZ0: 0,
            ReservedZ1: 0,
        };
        check("WHvRequestInterrupt", unsafe {
            (self.request_interrupt)(self.partition.handle, &control, size_of::<WHV_INTERRUPT_CONTROL>() as u32)
        })
    }

    /// 给一条客户机配成边沿触发的 SPI 送一个沿（MSI 落到 SPI 上就是这样）。任意线程可调用。
    pub fn trigger_edge_spi(&self, intid: u32) -> Result<()> {
        // 实验开关：PEREGRINE_WHPX_EDGE=assert 只拉高不拉低，看 WHP 是否把每次拉高都当成一个沿。
        // 是的话每个中断能省一次 hypervisor 调用；不是的话第二个中断起就丢了，开机会卡住。
        static ASSERT_ONLY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *ASSERT_ONLY.get_or_init(|| std::env::var("PEREGRINE_WHPX_EDGE").is_ok_and(|v| v == "assert")) {
            return self.set_spi(intid, true);
        }
        // WHP 把 Asserted 当作线上的电平，边沿触发的中断在线拉高的那一下挂起，所以拉高后要马上拉低，
        // 下一次才有新的沿（QEMU 在 WHPX 上发 GICv2m 的 MSI 也是这样一拉一放）。两个线程同时对
        // 同一条线做这一对动作，可能只留下一个沿、丢掉后一次中断，所以整个一对动作串行化。
        let _edge = self.edge.lock().unwrap();
        self.set_spi(intid, true)?;
        self.set_spi(intid, false)
    }

    /// 把某个 vCPU 从客户机里踢出来（它的 `run` 会返回 [`VcpuExit::Canceled`]）。
    pub fn kick(&self, index: u32) {
        let created = self.created.lock().unwrap();
        if created.get(index as usize).copied().unwrap_or(false) {
            self.partition.cancel_run(index);
        }
    }

    /// 所有 vCPU 一共在物理核上跑了多久；这台系统读不到时返回 `None`。
    pub fn vcpu_runtime(&self) -> Option<std::time::Duration> {
        let created = self.created.lock().unwrap();
        let mut total = std::time::Duration::ZERO;
        for (index, _) in created.iter().enumerate().filter(|(_, &exists)| exists) {
            total += self.partition.runtime(index as u32)?;
        }
        Some(total)
    }

    pub fn kick_all(&self) {
        let created = self.created.lock().unwrap();
        for (index, _) in created.iter().enumerate().filter(|(_, &exists)| exists) {
            self.partition.cancel_run(index as u32);
        }
    }

    pub(crate) fn partition(&self) -> &Partition {
        &self.partition
    }
}

#[derive(Clone, Copy)]
struct PendingRead {
    reg: u8,
    len: u8,
    sign_extend: bool,
    is_64bit: bool,
    /// 触发 MMIO 读的那条指令的下一条指令地址。
    next_pc: u64,
}

/// 一个虚拟 CPU。只能在创建它的线程上使用。
pub struct Vcpu {
    vm: Arc<Vm>,
    index: u32,
    exit: WHV_RUN_VP_EXIT_CONTEXT,
    pending_read: Option<PendingRead>,
    /// 上一次 MMIO 写的源寄存器号和宽度，值留到 VMM 要用时才读。
    pending_write: Option<(u8, u8)>,
    _not_send: PhantomData<*mut ()>,
}

impl Vcpu {
    pub fn index(&self) -> u32 {
        self.index
    }

    pub fn reg(&self, reg: Reg) -> Result<u64> {
        let [value] =
            self.vm.partition.get_regs(self.index, "WHvGetVirtualProcessorRegisters", &[whv_reg(reg)?])?;
        Ok(value.as_u64())
    }

    pub fn set_reg(&mut self, reg: Reg, value: u64) -> Result<()> {
        self.vm.partition.set_regs(
            self.index,
            "WHvSetVirtualProcessorRegisters",
            &[whv_reg(reg)?],
            &[WHV_REGISTER_VALUE::from_u64(value)],
        )
    }

    /// 进入客户机，直到下一次需要 VMM 处理的退出。
    ///
    /// 还没被 PSCI CPU_ON 启动的从核会一直阻塞在这里（可以被 [`Vm::kick`] 踢出）。
    pub fn run(&mut self) -> Result<VcpuExit> {
        debug_assert!(self.pending_read.is_none(), "上一次 MMIO 读还没有 complete");
        self.pending_write = None;
        self.vm.partition.run(self.index, &mut self.exit)?;
        let reason = self.exit.ExitReason;
        match reason {
            // 两种都按 MMIO 处理：访问的地址没有映射，或者映射的权限不允许这次访问。
            WHvRunVpExitReasonUnmappedGpa | WHvRunVpExitReasonGpaIntercept => self.handle_memory_access(),
            WHvRunVpExitReasonArm64Reset => {
                // SAFETY：退出原因是 Arm64Reset 时联合体里放的就是这个结构；所有成员都是普通整数。
                let reset = unsafe { self.exit.u.Arm64Reset };
                match reset.ResetType {
                    WHvArm64ResetTypePowerOff => Ok(VcpuExit::Shutdown),
                    WHvArm64ResetTypeReboot => Ok(VcpuExit::Reset),
                    other => Ok(VcpuExit::Unknown { reason: reason as u64, info: other as u64 }),
                }
            }
            WHvRunVpExitReasonCanceled => Ok(VcpuExit::Canceled),
            // 这两种上下文以拦截消息头开始，带上 PC 便于排查。
            // Hypercall 正常情况下不会出现（PSCI / SMCCC 由 hypervisor 处理）；
            // 真出现了也不知道 PC 是否需要前进，所以不映射成 VcpuExit::Hypercall。
            WHvRunVpExitReasonUnrecoverableException | WHvRunVpExitReasonHypercall => {
                let header = unsafe { self.exit.u.Header };
                Ok(VcpuExit::Unknown { reason: reason as u64, info: header.Pc })
            }
            _ => Ok(VcpuExit::Unknown { reason: reason as u64, info: 0 }),
        }
    }

    fn handle_memory_access(&mut self) -> Result<VcpuExit> {
        // SAFETY：退出原因是 UnmappedGpa / GpaIntercept 时联合体里放的就是这个结构。
        let access = unsafe { self.exit.u.MemoryAccess };
        let esr = access.Syndrome;
        let ec = (esr >> 26) & 0x3f;
        if ec != EC_DATA_ABORT_LOWER {
            // 例如取指落在没有映射的地址上（指令中止）。
            return Ok(VcpuExit::Unknown { reason: ec, info: esr });
        }
        // ISV=0 表示硬件没给出访问信息（例如带回写的 load/store），Linux 的 MMIO 访问函数不会生成
        // 这类指令；CM=1 是缓存维护指令触发的中止。两种都没法当成普通的 MMIO 读写。
        if esr & ESR_ISV == 0 || esr & ESR_CM != 0 {
            return Ok(VcpuExit::Unknown { reason: EC_DATA_ABORT_LOWER, info: esr });
        }
        let len = 1u8 << ((esr >> 22) & 3);
        let reg = ((esr >> 16) & 0x1f) as u8;
        let addr = access.Gpa;
        // 和 HVF 不同，PC 停在触发中止的指令上，要由我们跳过它。IL=1 是 32 位指令。
        let next_pc = access.Header.Pc.wrapping_add(if esr & ESR_IL != 0 { 4 } else { 2 });
        if esr & ESR_WNR != 0 {
            self.set_reg(Reg::Pc, next_pc)?;
            // 源寄存器是 XZR 时值就是 0；否则等 VMM 确实要用再读（见 VcpuExit::MmioWrite）。
            let data = if reg == 31 {
                Some(0)
            } else {
                self.pending_write = Some((reg, len));
                None
            };
            Ok(VcpuExit::MmioWrite { addr, len, data })
        } else {
            self.pending_read = Some(PendingRead {
                reg,
                len,
                sign_extend: esr & ESR_SSE != 0,
                is_64bit: esr & ESR_SF != 0,
                next_pc,
            });
            Ok(VcpuExit::MmioRead { addr, len })
        }
    }

    /// 读出上一次 MMIO 写（`data` 为 `None` 的那次）写入的值。一次 hypervisor 调用。
    pub fn mmio_write_data(&mut self) -> Result<u64> {
        let (reg, len) =
            self.pending_write.take().ok_or_else(|| Error::InvalidArgument("没有待读取的 MMIO 写入值".into()))?;
        let raw = self.reg(Reg::X(reg))?;
        Ok(if len == 8 { raw } else { raw & ((1u64 << (len * 8)) - 1) })
    }

    /// 把设备模型读到的值写回触发 MMIO 读的那条指令的目的寄存器。
    pub fn complete_mmio_read(&mut self, value: u64) -> Result<()> {
        let p = self.pending_read.take().expect("没有待完成的 MMIO 读");
        let bits = p.len as u32 * 8;
        let mut v = if bits == 64 { value } else { value & ((1u64 << bits) - 1) };
        if p.sign_extend && bits < 64 {
            let shift = 64 - bits;
            v = ((v << shift) as i64 >> shift) as u64;
        }
        if !p.is_64bit {
            v &= 0xffff_ffff;
        }
        if p.reg == 31 {
            // 目的寄存器是 XZR：丢弃读到的值，只跳过指令。
            return self.set_reg(Reg::Pc, p.next_pc);
        }
        self.vm.partition.set_regs(
            self.index,
            "WHvSetVirtualProcessorRegisters",
            &[WHvArm64RegisterX0 + p.reg as u32, WHvArm64RegisterPc],
            &[WHV_REGISTER_VALUE::from_u64(v), WHV_REGISTER_VALUE::from_u64(p.next_pc)],
        )
    }
}

impl Drop for Vcpu {
    fn drop(&mut self) {
        let mut created = self.vm.created.lock().unwrap();
        created[self.index as usize] = false;
        self.vm.partition.delete_vp(self.index);
    }
}

#[inline]
fn whv_reg(reg: Reg) -> Result<WHV_REGISTER_NAME> {
    match reg {
        // X29 / X30 在 WHP 里叫 Fp / Lr，编号和 X0..X28 连续。
        Reg::X(n) if n <= 30 => Ok(WHvArm64RegisterX0 + n as u32),
        Reg::X(n) => Err(Error::InvalidArgument(format!("没有 X{n} 这个寄存器"))),
        Reg::Pc => Ok(WHvArm64RegisterPc),
        Reg::Pstate => Ok(WHvArm64RegisterPstate),
    }
}

const _: () = assert!(WHvArm64RegisterX0 + 29 == WHvArm64RegisterFp);
const _: () = assert!(WHvArm64RegisterX0 + 30 == WHvArm64RegisterLr);
