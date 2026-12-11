//! x64 主机上的 WHP 后端（x86_64 客户机）。
//!
//! 这里只做 hv 层：分区、内存映射、vCPU、寄存器、退出分发和中断注入。
//! x64 上 WHP 只在内核里模拟 LAPIC（含 LAPIC 定时器），IOAPIC、PIT、串口、启动协议都属于
//! 机器模型，要由 VMM 在用户态实现。
//!
//! MMIO：内存访问退出只带故障地址和指令字节，没有解码结果。这里用 [`crate::x86_mmio`] 里的
//! 小解码器处理 MOV 一族，而没有用 `WinHvEmulation.dll` 的指令模拟器，原因是：
//! - 模拟器是回调式的（在 `WHvEmulatorTryMmioEmulation` 调用期间同步回调设备读写），
//!   和本 crate「退出 → VMM 处理 → `complete_*`」的模型对不上；
//! - 解码器是纯逻辑，能在任何主机上做单元测试；模拟器闭源，在 Mac 上没法验证它的行为；
//! - QEMU 和 openvmm 现在也都不用这个 DLL。
//! 解码器不认识的指令以 [`VcpuExit::Unknown`] 上报（`info` 是指令的前 8 个字节），不做猜测。
//!
//! 取值和流程对照的是 `WinHvPlatformDefs.h`、微软的 amd64 示例、QEMU 的
//! `target/i386/whpx/`、crosvm 的 `hypervisor/src/whpx/` 和 openvmm 的 `virt_whp`。

// abi 里的常量沿用头文件的名字，用在 match 模式里会触发命名风格检查。
#![allow(non_upper_case_globals)]

use std::marker::PhantomData;
use std::mem::size_of;
use std::sync::{Arc, Mutex};

use super::abi::*;
use super::{check, require_host, Api, Partition};
use crate::x86_mmio::{self, CpuMode, Gpr, MmioOp};
use crate::{
    Caps, DescriptorTable, Error, InterruptKind, InterruptRequest, MemPerm, Reg, Result, SegReg, Segment, TableReg,
    VcpuExit, VmConfig,
};

/// 缺少所需功能时需要的系统版本（`WHvRequestInterrupt` 自 Windows 10 1809 起提供）。
pub(crate) const MIN_OS: &str = "升级到 Windows 10 1809 或更新的版本";

/// `check_host` 成功时附在后面的说明。
pub(crate) const SUMMARY: &str = "内核态 LAPIC";

fn features_supported(api: &Api) -> std::result::Result<(), String> {
    match api.features() {
        Ok(features) if features & WHV_CAPABILITY_FEATURE_LOCAL_APIC_EMULATION != 0 => {}
        Ok(features) => {
            return Err(format!(
                "这个系统的 Windows Hypervisor Platform 不支持内核态 LAPIC 模拟（Features = {features:#x}）"
            ));
        }
        Err(e) => return Err(format!("查询 Windows Hypervisor Platform 的功能位失败: {e}")),
    }
    if api.WHvRequestInterrupt.is_none() {
        return Err("WinHvPlatform.dll 里没有 WHvRequestInterrupt".into());
    }
    Ok(())
}

/// `check_host` 用：这一版 WHP 有没有 x64 后端需要的功能。失败时返回（现象，修复建议）。
pub(crate) fn check_features(api: &Api) -> std::result::Result<(), (String, String)> {
    features_supported(api).map_err(|detail| (detail, MIN_OS.to_string()))
}

/// `check_host` 用：建一个单核分区再删掉。
pub(crate) fn probe(api: &'static Api) -> Result<()> {
    create_partition(api, 1).map(drop)
}

/// 创建分区、打开内核态 LAPIC 并完成 `WHvSetupPartition`。返回分区和实际打开的扩展退出位。
fn create_partition(api: &'static Api, vcpu_count: u32) -> Result<(Partition, u64)> {
    let partition = Partition::create(api)?;
    partition.set_property(
        "WHvSetPartitionProperty(ProcessorCount)",
        WHvPartitionPropertyCodeProcessorCount,
        &vcpu_count,
    )?;
    // xAPIC 模式：客户机通过 0xFEE00000 的 MMIO 访问 LAPIC，由 hypervisor 直接处理（crosvm 的选择）。
    partition.set_property(
        "WHvSetPartitionProperty(LocalApicEmulationMode)",
        WHvPartitionPropertyCodeLocalApicEmulationMode,
        &WHvX64LocalApicEmulationModeXApic,
    )?;

    // 让 hypervisor 不认识的 MSR 和列表里的 CPUID 叶子退出到 VMM，而不是直接给客户机 #GP / 默认值。
    // 只打开这个系统支持的位。
    let supported = match api.capability(WHvCapabilityCodeExtendedVmExits) {
        Ok(cap) => unsafe { cap.ExtendedVmExits },
        Err(e) => {
            log::debug!("WHPX: 查询不到扩展退出能力: {e}");
            0
        }
    };
    let exits = supported & (WHV_EXTENDED_VM_EXIT_X64_CPUID | WHV_EXTENDED_VM_EXIT_X64_MSR);
    if exits != 0 {
        partition.set_property(
            "WHvSetPartitionProperty(ExtendedVmExits)",
            WHvPartitionPropertyCodeExtendedVmExits,
            &exits,
        )?;
    }
    partition.setup()?;
    Ok((partition, exits))
}

/// 一台虚拟机（一个 WHP 分区）。
pub struct Vm {
    partition: Partition,
    request_interrupt: FnWHvRequestInterrupt,
    vcpu_count: u32,
    /// 实际打开的 `WHV_EXTENDED_VM_EXITS` 位。
    extended_exits: u64,
    /// 下标是 vCPU 序号，值表示这个 vCPU 当前是否存在。
    /// `kick` 和 vCPU 的创建 / 销毁都在这把锁里进行，所以不会去取消一个已经删除的 vCPU。
    created: Mutex<Vec<bool>>,
}

// `Vm` 要在 vCPU 线程和设备线程之间共享。
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Vm>();
};

impl Vm {
    /// `cfg` 里 GIC 相关的字段在 x64 上不使用。
    pub fn new(cfg: &VmConfig) -> Result<Arc<Vm>> {
        let api = Api::get()?;
        require_host(api, cfg)?;
        features_supported(api).map_err(|detail| Error::Unsupported(format!("{detail}，需要{MIN_OS}")))?;
        let request_interrupt = api
            .WHvRequestInterrupt
            .ok_or_else(|| Error::Unsupported("WinHvPlatform.dll 里没有 WHvRequestInterrupt".into()))?;

        let (partition, extended_exits) = create_partition(api, cfg.vcpu_count)?;
        Ok(Arc::new(Vm {
            partition,
            request_interrupt,
            vcpu_count: cfg.vcpu_count,
            extended_exits,
            created: Mutex::new(vec![false; cfg.vcpu_count as usize]),
        }))
    }

    /// x64 上没有 PSCI。多核启动走 LAPIC 的 INIT / SIPI，由内核态 LAPIC 处理：
    /// 从核在创建时被置为「等待启动」，VMM 同样只需要给 0 号核设置启动寄存器。
    pub fn caps(&self) -> Caps {
        Caps { psci: false }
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

    /// 创建第 `index` 个 vCPU（序号就是它的 APIC ID）。WHP 不限制线程，但为了和 HVF 后端一致，
    /// 请在将要运行它的线程上调用。
    ///
    /// 0 号核创建后可以直接运行；其余的核处于「等待 SIPI」状态，它们的 `run` 会阻塞在
    /// hypervisor 里，直到客户机通过 LAPIC 发 INIT / SIPI 启动它们。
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
        if index != 0 {
            if let Err(e) = self.partition.suspend_until_started(index) {
                self.partition.delete_vp(index);
                return Err(e);
            }
        }
        created[index as usize] = true;
        Ok(Vcpu {
            vm: self.clone(),
            index,
            exit: WHV_RUN_VP_EXIT_CONTEXT::ZERO,
            pending: None,
            pending_write: None,
            _not_send: PhantomData,
        })
    }

    /// 请求内核态 LAPIC 投递一个中断。任意线程可调用。
    #[inline]
    pub fn request_interrupt(&self, request: &InterruptRequest) -> Result<()> {
        let kind = match request.kind {
            InterruptKind::Fixed => WHvX64InterruptTypeFixed,
            InterruptKind::LowestPriority => WHvX64InterruptTypeLowestPriority,
            InterruptKind::Nmi => WHvX64InterruptTypeNmi,
            InterruptKind::Init => WHvX64InterruptTypeInit,
            InterruptKind::Sipi => WHvX64InterruptTypeSipi,
            InterruptKind::LocalInt1 => WHvX64InterruptTypeLocalInt1,
        };
        let destination_mode = if request.logical_destination {
            WHvX64InterruptDestinationModeLogical
        } else {
            WHvX64InterruptDestinationModePhysical
        };
        let trigger_mode =
            if request.level_triggered { WHvX64InterruptTriggerModeLevel } else { WHvX64InterruptTriggerModeEdge };
        let control = WHV_INTERRUPT_CONTROL {
            TypeAndModes: kind
                | (destination_mode << WHV_INTERRUPT_CONTROL_DESTINATION_MODE_SHIFT)
                | (trigger_mode << WHV_INTERRUPT_CONTROL_TRIGGER_MODE_SHIFT),
            Destination: request.destination,
            Vector: request.vector as u32,
        };
        check("WHvRequestInterrupt", unsafe {
            (self.request_interrupt)(self.partition.handle, &control, size_of::<WHV_INTERRUPT_CONTROL>() as u32)
        })
    }

    /// 指定哪些 CPUID 叶子（EAX 的值）退出到 VMM（[`VcpuExit::Cpuid`]）。没列出的叶子由 hypervisor
    /// 直接返回默认结果。
    ///
    /// 这个属性在 `WHvSetupPartition` 之后修改，需要 Windows 10 19H2 或更新的系统。
    pub fn set_cpuid_exits(&self, leaves: &[u32]) -> Result<()> {
        if self.extended_exits & WHV_EXTENDED_VM_EXIT_X64_CPUID == 0 {
            return Err(Error::Unsupported("这个系统的 Windows Hypervisor Platform 不支持 CPUID 退出".into()));
        }
        if leaves.is_empty() {
            return Err(Error::InvalidArgument("CPUID 退出列表不能为空".into()));
        }
        // 变长属性：缓冲区大小就是数组的字节数。
        check("WHvSetPartitionProperty(CpuidExitList)", unsafe {
            (self.partition.api.WHvSetPartitionProperty)(
                self.partition.handle,
                WHvPartitionPropertyCodeCpuidExitList,
                leaves.as_ptr().cast(),
                std::mem::size_of_val(leaves) as u32,
            )
        })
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

/// 一次需要 VMM 给出结果才能完成的退出。`next_rip` 是完成后要写回的 RIP。
#[derive(Clone, Copy)]
enum Pending {
    MmioRead { next_rip: u64, size: u8, reg: Gpr, dst_size: u8, sign_extend: bool },
    IoIn { next_rip: u64, len: u8, rax: u64 },
    Cpuid { next_rip: u64 },
    MsrRead { next_rip: u64 },
    MsrWrite { next_rip: u64 },
}

/// 一个虚拟 CPU。只能在创建它的线程上使用。
pub struct Vcpu {
    vm: Arc<Vm>,
    index: u32,
    exit: WHV_RUN_VP_EXIT_CONTEXT,
    pending: Option<Pending>,
    /// 上一次 MMIO 写的源寄存器和宽度，值留到 VMM 要用时才读。
    pending_write: Option<(Gpr, u8)>,
    _not_send: PhantomData<*mut ()>,
}

const OP_GET: &str = "WHvGetVirtualProcessorRegisters";
const OP_SET: &str = "WHvSetVirtualProcessorRegisters";

impl Vcpu {
    pub fn index(&self) -> u32 {
        self.index
    }

    pub fn reg(&self, reg: Reg) -> Result<u64> {
        let [value] = self.vm.partition.get_regs(self.index, OP_GET, &[whv_reg(reg)])?;
        Ok(value.as_u64())
    }

    pub fn set_reg(&mut self, reg: Reg, value: u64) -> Result<()> {
        self.vm.partition.set_regs(self.index, OP_SET, &[whv_reg(reg)], &[WHV_REGISTER_VALUE::from_u64(value)])
    }

    pub fn segment(&self, reg: SegReg) -> Result<Segment> {
        let [value] = self.vm.partition.get_regs(self.index, OP_GET, &[whv_seg_reg(reg)])?;
        // SAFETY：所有成员都是普通整数，按 Segment 布局读总是合法的。
        let s = unsafe { value.Segment };
        Ok(Segment { base: s.Base, limit: s.Limit, selector: s.Selector, attributes: s.Attributes })
    }

    pub fn set_segment(&mut self, reg: SegReg, value: Segment) -> Result<()> {
        let mut v = WHV_REGISTER_VALUE::ZERO;
        v.Segment = WHV_X64_SEGMENT_REGISTER {
            Base: value.base,
            Limit: value.limit,
            Selector: value.selector,
            Attributes: value.attributes,
        };
        self.vm.partition.set_regs(self.index, OP_SET, &[whv_seg_reg(reg)], &[v])
    }

    pub fn table(&self, reg: TableReg) -> Result<DescriptorTable> {
        let [value] = self.vm.partition.get_regs(self.index, OP_GET, &[whv_table_reg(reg)])?;
        // SAFETY：同上。
        let t = unsafe { value.Table };
        Ok(DescriptorTable { base: t.Base, limit: t.Limit })
    }

    pub fn set_table(&mut self, reg: TableReg, value: DescriptorTable) -> Result<()> {
        let mut v = WHV_REGISTER_VALUE::ZERO;
        v.Table = WHV_X64_TABLE_REGISTER { Pad: [0; 3], Limit: value.limit, Base: value.base };
        self.vm.partition.set_regs(self.index, OP_SET, &[whv_table_reg(reg)], &[v])
    }

    /// 进入客户机，直到下一次需要 VMM 处理的退出。
    ///
    /// 还没收到 SIPI 的从核会一直阻塞在这里（可以被 [`Vm::kick`] 踢出）。
    pub fn run(&mut self) -> Result<VcpuExit> {
        debug_assert!(self.pending.is_none(), "上一次退出还没有 complete");
        self.pending_write = None;
        self.vm.partition.run(self.index, &mut self.exit)?;
        let reason = self.exit.ExitReason;
        match reason {
            WHvRunVpExitReasonMemoryAccess => self.handle_memory_access(),
            WHvRunVpExitReasonX64IoPortAccess => self.handle_io_port(),
            WHvRunVpExitReasonX64MsrAccess => {
                // SAFETY：退出原因决定了联合体里放的是哪个结构；所有成员都是普通整数。下同。
                let msr = unsafe { self.exit.u.MsrAccess };
                let Some(next_rip) = self.next_rip() else {
                    return Ok(self.unknown_exit());
                };
                if msr.AccessInfo & WHV_X64_MSR_ACCESS_INFO_IS_WRITE != 0 {
                    self.pending = Some(Pending::MsrWrite { next_rip });
                    // WRMSR 的值在 EDX:EAX 里。
                    let value = (msr.Rdx << 32) | (msr.Rax & 0xffff_ffff);
                    Ok(VcpuExit::MsrWrite { msr: msr.MsrNumber, value })
                } else {
                    self.pending = Some(Pending::MsrRead { next_rip });
                    Ok(VcpuExit::MsrRead { msr: msr.MsrNumber })
                }
            }
            WHvRunVpExitReasonX64Cpuid => {
                let cpuid = unsafe { self.exit.u.CpuidAccess };
                let Some(next_rip) = self.next_rip() else {
                    return Ok(self.unknown_exit());
                };
                self.pending = Some(Pending::Cpuid { next_rip });
                Ok(VcpuExit::Cpuid {
                    leaf: cpuid.Rax as u32,
                    subleaf: cpuid.Rcx as u32,
                    eax: cpuid.DefaultResultRax as u32,
                    ebx: cpuid.DefaultResultRbx as u32,
                    ecx: cpuid.DefaultResultRcx as u32,
                    edx: cpuid.DefaultResultRdx as u32,
                })
            }
            // 只在用户态 APIC 模式下出现；我们总是用内核态 LAPIC，HLT 由 hypervisor 自己等。
            WHvRunVpExitReasonX64Halt => Ok(VcpuExit::WaitForInterrupt { timeout: None }),
            WHvRunVpExitReasonX64ApicEoi => {
                let eoi = unsafe { self.exit.u.ApicEoi };
                Ok(VcpuExit::ApicEoi { vector: eoi.InterruptVector as u8 })
            }
            WHvRunVpExitReasonCanceled => Ok(VcpuExit::Canceled),
            // 包括三重故障（UnrecoverableException = 4）、非法寄存器值、不支持的特性等。
            _ => Ok(self.unknown_exit()),
        }
    }

    /// 无法处理的退出：带上原始退出原因和 RIP 便于排查。
    fn unknown_exit(&self) -> VcpuExit {
        VcpuExit::Unknown { reason: self.exit.ExitReason as u64, info: self.exit.VpContext.Rip }
    }

    /// 触发退出的指令的下一条指令地址。只对 hypervisor 填了指令长度的退出有效
    /// （端口 I/O、MSR、CPUID；内存访问退出要靠自己解码算长度）。
    /// 指令长度为 0 说明 hypervisor 没有给出长度，这时不能前进 RIP，否则会重复执行同一条指令。
    fn next_rip(&self) -> Option<u64> {
        let ctx = &self.exit.VpContext;
        match ctx.InstructionLengthAndCr8 & 0x0f {
            0 => {
                log::warn!(
                    "vcpu{}: 退出 {:#x} 没有带指令长度，rip={:#x}",
                    self.index,
                    self.exit.ExitReason,
                    ctx.Rip
                );
                None
            }
            len => Some(ctx.Rip.wrapping_add(len as u64)),
        }
    }

    fn handle_memory_access(&mut self) -> Result<VcpuExit> {
        let access = unsafe { self.exit.u.MemoryAccess };
        let ctx = self.exit.VpContext;
        let count = (access.InstructionByteCount as usize).min(access.InstructionBytes.len());
        let bytes = &access.InstructionBytes[..count];
        let mut head = [0u8; 8];
        head[..count.min(8)].copy_from_slice(&bytes[..count.min(8)]);
        let unknown = VcpuExit::Unknown { reason: WHvRunVpExitReasonMemoryAccess as u64, info: u64::from_le_bytes(head) };

        let mode = if ctx.ExecutionState & WHV_X64_VP_EXECUTION_STATE_EFER_LMA != 0
            && ctx.Cs.Attributes & WHV_X64_SEGMENT_ATTRIBUTE_LONG != 0
        {
            CpuMode::Long64
        } else if ctx.ExecutionState & WHV_X64_VP_EXECUTION_STATE_CR0_PE != 0
            && ctx.Cs.Attributes & WHV_X64_SEGMENT_ATTRIBUTE_DEFAULT != 0
        {
            CpuMode::Protected32
        } else {
            log::warn!("vcpu{}: 实模式 / 16 位代码段里的 MMIO 访问不支持，rip={:#x}", self.index, ctx.Rip);
            return Ok(unknown);
        };
        let Some(insn) = x86_mmio::decode(bytes, mode) else {
            log::warn!(
                "vcpu{}: 无法解码的 MMIO 指令 {bytes:02x?}，rip={:#x} gpa={:#x}",
                self.index,
                ctx.Rip,
                access.Gpa
            );
            return Ok(unknown);
        };

        let access_type = access.AccessInfo & WHV_MEMORY_ACCESS_INFO_ACCESS_TYPE_MASK;
        let next_rip = ctx.Rip.wrapping_add(insn.len as u64);
        let addr = access.Gpa;
        // 解码出的方向必须和 hypervisor 报告的访问类型一致，否则说明这不是一次普通的数据访问
        // （例如取指或页表遍历落在了没映射的地址上）。
        match insn.op {
            MmioOp::Load { reg, dst_size, sign_extend } if access_type == WHvMemoryAccessRead => {
                self.pending = Some(Pending::MmioRead { next_rip, size: insn.size, reg, dst_size, sign_extend });
                Ok(VcpuExit::MmioRead { addr, len: insn.size })
            }
            MmioOp::Store { reg } if access_type == WHvMemoryAccessWrite => {
                // 值等 VMM 确实要用再读（见 VcpuExit::MmioWrite），省一次 hypervisor 调用。
                self.set_reg(Reg::Rip, next_rip)?;
                self.pending_write = Some((reg, insn.size));
                Ok(VcpuExit::MmioWrite { addr, len: insn.size, data: None })
            }
            MmioOp::StoreImm { value } if access_type == WHvMemoryAccessWrite => {
                self.set_reg(Reg::Rip, next_rip)?;
                Ok(VcpuExit::MmioWrite { addr, len: insn.size, data: Some(value) })
            }
            _ => {
                log::warn!(
                    "vcpu{}: MMIO 指令 {bytes:02x?} 的方向和访问类型 {access_type} 对不上，rip={:#x} gpa={addr:#x}",
                    self.index,
                    ctx.Rip
                );
                Ok(unknown)
            }
        }
    }

    fn handle_io_port(&mut self) -> Result<VcpuExit> {
        let io = unsafe { self.exit.u.IoPortAccess };
        let info = io.AccessInfo;
        let port = io.PortNumber;
        let len = ((info >> WHV_X64_IO_PORT_ACCESS_INFO_ACCESS_SIZE_SHIFT) & WHV_X64_IO_PORT_ACCESS_INFO_ACCESS_SIZE_MASK)
            as u8;
        // 串操作（INS / OUTS，带不带 REP）要读写客户机内存并更新 RSI / RDI / RCX，这里不支持。
        let string_op = info & (WHV_X64_IO_PORT_ACCESS_INFO_STRING_OP | WHV_X64_IO_PORT_ACCESS_INFO_REP_PREFIX) != 0;
        if string_op || !matches!(len, 1 | 2 | 4) {
            log::warn!("vcpu{}: 不支持的端口 I/O：端口 {port:#x}，AccessInfo {info:#x}", self.index);
            return Ok(VcpuExit::Unknown {
                reason: WHvRunVpExitReasonX64IoPortAccess as u64,
                info: ((port as u64) << 32) | info as u64,
            });
        }
        let Some(next_rip) = self.next_rip() else {
            return Ok(self.unknown_exit());
        };
        if info & WHV_X64_IO_PORT_ACCESS_INFO_IS_WRITE != 0 {
            let data = if len == 4 { io.Rax as u32 } else { (io.Rax as u32) & ((1u32 << (len * 8)) - 1) };
            self.set_reg(Reg::Rip, next_rip)?;
            Ok(VcpuExit::IoOut { port, len, data })
        } else {
            self.pending = Some(Pending::IoIn { next_rip, len, rax: io.Rax });
            Ok(VcpuExit::IoIn { port, len })
        }
    }

    /// 读出上一次 MMIO 写（`data` 为 `None` 的那次）写入的值。一次 hypervisor 调用。
    pub fn mmio_write_data(&mut self) -> Result<u64> {
        let (reg, size) =
            self.pending_write.take().ok_or_else(|| Error::InvalidArgument("没有待读取的 MMIO 写入值".into()))?;
        let [value] = self.vm.partition.get_regs(self.index, OP_GET, &[WHvX64RegisterRax + reg.index as u32])?;
        Ok(x86_mmio::store_value(value.as_u64(), size, reg))
    }

    /// 把设备模型读到的值写回触发 MMIO 读的那条指令的目的寄存器。
    pub fn complete_mmio_read(&mut self, value: u64) -> Result<()> {
        let Some(Pending::MmioRead { next_rip, size, reg, dst_size, sign_extend }) = self.pending.take() else {
            panic!("没有待完成的 MMIO 读");
        };
        let name = WHvX64RegisterRax + reg.index as u32;
        // 目的操作数是 8 位 / 16 位时只改寄存器的一部分，要先读出旧值。
        let old = if dst_size >= 4 { 0 } else { self.vm.partition.get_regs(self.index, OP_GET, &[name])?[0].as_u64() };
        let new = x86_mmio::merge_load(old, value, size, reg, dst_size, sign_extend);
        self.vm.partition.set_regs(
            self.index,
            OP_SET,
            &[name, WHvX64RegisterRip],
            &[WHV_REGISTER_VALUE::from_u64(new), WHV_REGISTER_VALUE::from_u64(next_rip)],
        )
    }

    /// 把设备模型给出的值写回 IN 指令的目的寄存器（AL / AX / EAX）。
    pub fn complete_io_in(&mut self, value: u32) -> Result<()> {
        let Some(Pending::IoIn { next_rip, len, rax }) = self.pending.take() else {
            panic!("没有待完成的端口读");
        };
        let rax = match len {
            1 => (rax & !0xff) | (value as u64 & 0xff),
            2 => (rax & !0xffff) | (value as u64 & 0xffff),
            // 写 EAX 会把 RAX 的高 32 位清零。
            _ => value as u64,
        };
        self.vm.partition.set_regs(
            self.index,
            OP_SET,
            &[WHvX64RegisterRax, WHvX64RegisterRip],
            &[WHV_REGISTER_VALUE::from_u64(rax), WHV_REGISTER_VALUE::from_u64(next_rip)],
        )
    }

    /// 给出 CPUID 的结果（通常是在退出带来的默认结果上改几位）。
    pub fn complete_cpuid(&mut self, eax: u32, ebx: u32, ecx: u32, edx: u32) -> Result<()> {
        let Some(Pending::Cpuid { next_rip }) = self.pending.take() else {
            panic!("没有待完成的 CPUID");
        };
        self.vm.partition.set_regs(
            self.index,
            OP_SET,
            &[WHvX64RegisterRax, WHvX64RegisterRbx, WHvX64RegisterRcx, WHvX64RegisterRdx, WHvX64RegisterRip],
            &[
                WHV_REGISTER_VALUE::from_u64(eax as u64),
                WHV_REGISTER_VALUE::from_u64(ebx as u64),
                WHV_REGISTER_VALUE::from_u64(ecx as u64),
                WHV_REGISTER_VALUE::from_u64(edx as u64),
                WHV_REGISTER_VALUE::from_u64(next_rip),
            ],
        )
    }

    /// 给出 RDMSR 的结果。
    pub fn complete_msr_read(&mut self, value: u64) -> Result<()> {
        let Some(Pending::MsrRead { next_rip }) = self.pending.take() else {
            panic!("没有待完成的 MSR 读");
        };
        // RDMSR 把低 32 位放进 EAX、高 32 位放进 EDX。
        self.vm.partition.set_regs(
            self.index,
            OP_SET,
            &[WHvX64RegisterRax, WHvX64RegisterRdx, WHvX64RegisterRip],
            &[
                WHV_REGISTER_VALUE::from_u64(value & 0xffff_ffff),
                WHV_REGISTER_VALUE::from_u64(value >> 32),
                WHV_REGISTER_VALUE::from_u64(next_rip),
            ],
        )
    }

    /// 确认 WRMSR 已处理（或被忽略），跳过这条指令。
    pub fn complete_msr_write(&mut self) -> Result<()> {
        let Some(Pending::MsrWrite { next_rip }) = self.pending.take() else {
            panic!("没有待完成的 MSR 写");
        };
        self.set_reg(Reg::Rip, next_rip)
    }

    /// 给客户机注入一个异常，在下一次 `run` 时投递。用来代替 `complete_*`：
    /// 例如客户机访问了不存在的 MSR，用 `inject_exception(13, Some(0))` 注入 #GP(0)。
    /// 触发退出的指令不算完成，RIP 不前进。
    pub fn inject_exception(&mut self, vector: u8, error_code: Option<u32>) -> Result<()> {
        let names = [WHvRegisterPendingEvent];
        let [event] = self.vm.partition.get_regs(self.index, "WHvGetVirtualProcessorRegisters(PendingEvent)", &names)?;
        // SAFETY：所有成员都是普通整数。
        if unsafe { event.Reg128 }.Low64 & WHV_X64_PENDING_EVENT_PENDING != 0 {
            return Err(Error::InvalidArgument("已经有一个事件在等待投递，不能再注入异常".into()));
        }
        // EventType 留 0，即 WHvX64PendingEventException。
        let mut low = WHV_X64_PENDING_EVENT_PENDING | ((vector as u64) << WHV_X64_PENDING_EVENT_VECTOR_SHIFT);
        if let Some(code) = error_code {
            low |= WHV_X64_PENDING_EVENT_DELIVER_ERROR_CODE | ((code as u64) << WHV_X64_PENDING_EVENT_ERROR_CODE_SHIFT);
        }
        let value = WHV_REGISTER_VALUE { Reg128: WHV_UINT128 { Low64: low, High64: 0 } };
        self.vm.partition.set_regs(self.index, "WHvSetVirtualProcessorRegisters(PendingEvent)", &names, &[value])?;
        self.pending = None;
        Ok(())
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
fn whv_reg(reg: Reg) -> WHV_REGISTER_NAME {
    match reg {
        Reg::Rax => WHvX64RegisterRax,
        Reg::Rcx => WHvX64RegisterRcx,
        Reg::Rdx => WHvX64RegisterRdx,
        Reg::Rbx => WHvX64RegisterRbx,
        Reg::Rsp => WHvX64RegisterRax + 4,
        Reg::Rbp => WHvX64RegisterRax + 5,
        Reg::Rsi => WHvX64RegisterRax + 6,
        Reg::Rdi => WHvX64RegisterRax + 7,
        Reg::R8 => WHvX64RegisterRax + 8,
        Reg::R9 => WHvX64RegisterRax + 9,
        Reg::R10 => WHvX64RegisterRax + 10,
        Reg::R11 => WHvX64RegisterRax + 11,
        Reg::R12 => WHvX64RegisterRax + 12,
        Reg::R13 => WHvX64RegisterRax + 13,
        Reg::R14 => WHvX64RegisterRax + 14,
        Reg::R15 => WHvX64RegisterR15,
        Reg::Rip => WHvX64RegisterRip,
        Reg::Rflags => WHvX64RegisterRflags,
        Reg::Cr0 => WHvX64RegisterCr0,
        Reg::Cr2 => WHvX64RegisterCr2,
        Reg::Cr3 => WHvX64RegisterCr3,
        Reg::Cr4 => WHvX64RegisterCr4,
        Reg::Cr8 => WHvX64RegisterCr8,
        Reg::Efer => WHvX64RegisterEfer,
        Reg::KernelGsBase => WHvX64RegisterKernelGsBase,
        Reg::ApicBase => WHvX64RegisterApicBase,
        Reg::Pat => WHvX64RegisterPat,
        Reg::SysenterCs => WHvX64RegisterSysenterCs,
        Reg::SysenterEip => WHvX64RegisterSysenterEip,
        Reg::SysenterEsp => WHvX64RegisterSysenterEsp,
        Reg::Star => WHvX64RegisterStar,
        Reg::Lstar => WHvX64RegisterLstar,
        Reg::Cstar => WHvX64RegisterCstar,
        Reg::Sfmask => WHvX64RegisterSfmask,
        Reg::Tsc => WHvX64RegisterTsc,
    }
}

// 通用寄存器和段寄存器在头文件里是连续编号的，上下两个函数都依赖这一点。
const _: () = assert!(WHvX64RegisterRax + 15 == WHvX64RegisterR15);
const _: () = assert!(WHvX64RegisterEs + 7 == WHvX64RegisterTr);

#[inline]
fn whv_seg_reg(reg: SegReg) -> WHV_REGISTER_NAME {
    WHvX64RegisterEs
        + match reg {
            SegReg::Es => 0,
            SegReg::Cs => 1,
            SegReg::Ss => 2,
            SegReg::Ds => 3,
            SegReg::Fs => 4,
            SegReg::Gs => 5,
            SegReg::Ldtr => 6,
            SegReg::Tr => 7,
        }
}

#[inline]
fn whv_table_reg(reg: TableReg) -> WHV_REGISTER_NAME {
    match reg {
        TableReg::Idtr => WHvX64RegisterIdtr,
        TableReg::Gdtr => WHvX64RegisterGdtr,
    }
}
