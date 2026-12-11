//! macOS / Apple Silicon 后端：Hypervisor.framework + 内核态 GICv3。
//!
//! 设计取舍：
//! - 中断控制器用 `hv_gic_create`（macOS 15+）放在内核里，EOI / IAR / SGI 都不出内核，
//!   这是中断密集负载（触摸、vsync、virtio 完成通知）性能的关键。
//! - 一个进程只能有一个 HVF 虚拟机；vCPU 必须在创建它的线程上运行，所以 [`Vcpu`] 是 `!Send`。

mod ffi;

use std::marker::PhantomData;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::{Caps, Error, GicInfo, HostCheck, MemPerm, Reg, Result, VcpuExit, VmConfig};
use ffi::*;

fn check(op: &'static str, ret: hv_return_t) -> Result<()> {
    if ret == HV_SUCCESS {
        return Ok(());
    }
    let hint = match ret {
        HV_DENIED => "（进程缺少 com.apple.security.hypervisor 授权：先运行 scripts/macos-sign.sh 给二进制签名）",
        HV_UNSUPPORTED => "（当前系统或硬件不支持这项功能）",
        HV_BUSY => "（本进程已经创建过一个虚拟机）",
        HV_NO_RESOURCES => "（资源不足）",
        HV_BAD_ARGUMENT => "（参数无效）",
        HV_ILLEGAL_GUEST_STATE => "（客户机状态非法）",
        _ => "",
    };
    Err(Error::Backend { op, code: ret as u32 as i64, hint })
}

pub(crate) fn check_host() -> HostCheck {
    // 直接试着建一个虚拟机再销毁：既验证硬件支持，也验证签名授权。
    let ret = unsafe { hv_vm_create(ptr::null_mut()) };
    match ret {
        HV_SUCCESS => {
            unsafe { hv_vm_destroy() };
            let mut max_ipa = 0u32;
            let mut max_vcpu = 0u32;
            unsafe {
                hv_vm_config_get_max_ipa_size(&mut max_ipa);
                hv_vm_get_max_vcpu_count(&mut max_vcpu);
            }
            HostCheck {
                backend: "Hypervisor.framework",
                available: true,
                detail: format!("可用（最大 IPA {max_ipa} 位，最多 {max_vcpu} 个 vCPU，内核态 GICv3）"),
                fix: None,
            }
        }
        HV_DENIED => HostCheck {
            backend: "Hypervisor.framework",
            available: false,
            detail: "二进制没有 com.apple.security.hypervisor 授权".into(),
            fix: Some("运行 scripts/macos-sign.sh <二进制路径>（cargo run 会自动签名）".into()),
        },
        code => HostCheck {
            backend: "Hypervisor.framework",
            available: false,
            detail: format!("hv_vm_create 返回 {:#x}", code as u32),
            fix: None,
        },
    }
}

/// 一台虚拟机。进程内唯一。
pub struct Vm {
    gic: GicInfo,
    ipa_bits: u32,
    /// 下标是 vCPU 序号，值是 HVF 分配的 vCPU id（创建后才有）。
    vcpu_ids: Mutex<Vec<Option<hv_vcpu_t>>>,
}

impl Vm {
    pub fn new(cfg: &VmConfig) -> Result<Arc<Vm>> {
        unsafe {
            let mut max_ipa = 0u32;
            let mut default_ipa = 0u32;
            check("hv_vm_config_get_max_ipa_size", hv_vm_config_get_max_ipa_size(&mut max_ipa))?;
            check(
                "hv_vm_config_get_default_ipa_size",
                hv_vm_config_get_default_ipa_size(&mut default_ipa),
            )?;
            let need = (64 - cfg.max_guest_addr.saturating_sub(1).leading_zeros()).max(default_ipa);
            if need > max_ipa {
                return Err(Error::Unsupported(format!(
                    "客户机地址空间需要 {need} 位 IPA，本机最多 {max_ipa} 位"
                )));
            }

            let vm_cfg = hv_vm_config_create();
            let ret = hv_vm_config_set_ipa_size(vm_cfg, need);
            if ret != HV_SUCCESS {
                os_release(vm_cfg);
                return check("hv_vm_config_set_ipa_size", ret).map(|_| unreachable!());
            }
            let ret = hv_vm_create(vm_cfg);
            os_release(vm_cfg);
            check("hv_vm_create", ret)?;

            // 从这里开始出错都要销毁虚拟机。
            match Self::create_gic(cfg) {
                Ok(gic) => Ok(Arc::new(Vm {
                    gic,
                    ipa_bits: need,
                    vcpu_ids: Mutex::new(vec![None; cfg.vcpu_count as usize]),
                })),
                Err(e) => {
                    hv_vm_destroy();
                    Err(e)
                }
            }
        }
    }

    unsafe fn create_gic(cfg: &VmConfig) -> Result<GicInfo> {
        let mut dist_size = 0usize;
        let mut dist_align = 0usize;
        let mut redist_size = 0usize;
        let mut redist_region = 0usize;
        let mut redist_align = 0usize;
        let mut spi_base = 0u32;
        let mut spi_count = 0u32;
        check("hv_gic_get_distributor_size", hv_gic_get_distributor_size(&mut dist_size))?;
        check(
            "hv_gic_get_distributor_base_alignment",
            hv_gic_get_distributor_base_alignment(&mut dist_align),
        )?;
        check("hv_gic_get_redistributor_size", hv_gic_get_redistributor_size(&mut redist_size))?;
        check(
            "hv_gic_get_redistributor_region_size",
            hv_gic_get_redistributor_region_size(&mut redist_region),
        )?;
        check(
            "hv_gic_get_redistributor_base_alignment",
            hv_gic_get_redistributor_base_alignment(&mut redist_align),
        )?;
        check(
            "hv_gic_get_spi_interrupt_range",
            hv_gic_get_spi_interrupt_range(&mut spi_base, &mut spi_count),
        )?;

        if dist_align != 0 && cfg.gic_dist_base % dist_align as u64 != 0 {
            return Err(Error::InvalidArgument(format!(
                "GIC distributor 基址 {:#x} 没有按 {:#x} 对齐",
                cfg.gic_dist_base, dist_align
            )));
        }
        if redist_align != 0 && cfg.gic_redist_base % redist_align as u64 != 0 {
            return Err(Error::InvalidArgument(format!(
                "GIC redistributor 基址 {:#x} 没有按 {:#x} 对齐",
                cfg.gic_redist_base, redist_align
            )));
        }
        log::debug!(
            "HVF GIC: dist {dist_size:#x} (对齐 {dist_align:#x}), redist 每 CPU {redist_size:#x} / 区域 {redist_region:#x} (对齐 {redist_align:#x}), SPI {spi_base}..{}",
            spi_base + spi_count
        );
        if cfg.vcpu_count as usize * redist_size > redist_region {
            return Err(Error::Unsupported(format!(
                "{} 个 vCPU 超出了 redistributor 区域容量",
                cfg.vcpu_count
            )));
        }

        let gic_cfg = hv_gic_config_create();
        let mut ret = hv_gic_config_set_distributor_base(gic_cfg, cfg.gic_dist_base);
        if ret == HV_SUCCESS {
            ret = hv_gic_config_set_redistributor_base(gic_cfg, cfg.gic_redist_base);
        }
        if ret == HV_SUCCESS {
            ret = hv_gic_create(gic_cfg);
        }
        os_release(gic_cfg);
        check("hv_gic_create", ret)?;

        Ok(GicInfo {
            dist_base: cfg.gic_dist_base,
            dist_size: dist_size as u64,
            redist_base: cfg.gic_redist_base,
            redist_size_per_cpu: redist_size as u64,
            redist_region_size: redist_region as u64,
            spi_base,
            spi_count,
        })
    }

    pub fn gic_info(&self) -> GicInfo {
        self.gic
    }

    /// HVF 不替我们处理 PSCI：HVC / SMC 会以 [`VcpuExit::Hypercall`] 交给 VMM。
    pub fn caps(&self) -> Caps {
        Caps { psci: false }
    }

    /// 把主机内存映射进客户机物理地址空间。
    ///
    /// # Safety
    /// `host` 开始的 `len` 字节必须在虚拟机存活期间一直有效，且按主机页（16K）对齐。
    pub unsafe fn map_memory(&self, gpa: u64, host: *mut u8, len: usize, perm: MemPerm) -> Result<()> {
        let mut flags = 0;
        if perm.read {
            flags |= HV_MEMORY_READ;
        }
        if perm.write {
            flags |= HV_MEMORY_WRITE;
        }
        if perm.exec {
            flags |= HV_MEMORY_EXEC;
        }
        check("hv_vm_map", hv_vm_map(host.cast(), gpa, len, flags))
    }

    pub fn unmap_memory(&self, gpa: u64, len: usize) -> Result<()> {
        check("hv_vm_unmap", unsafe { hv_vm_unmap(gpa, len) })
    }

    /// Hypervisor.framework 上客户机第一次碰到内存本来就快（实测首次写入和再次写入差不到一成），
    /// 不需要提前备，返回 `false`。
    pub fn prefault_memory(&self, _gpa: u64, _len: usize) -> Result<bool> {
        Ok(false)
    }

    /// 创建第 `index` 个 vCPU。必须在将要运行它的线程上调用。
    pub fn create_vcpu(self: &Arc<Self>, index: u32) -> Result<Vcpu> {
        let mut id: hv_vcpu_t = 0;
        let mut exit: *const hv_vcpu_exit_t = ptr::null();
        check("hv_vcpu_create", unsafe { hv_vcpu_create(&mut id, &mut exit, ptr::null_mut()) })?;

        // GICv3 按亲和值路由。SGI 的目标列表只有 16 位，所以 Aff0 不能超过 15。
        let mpidr = ((index as u64 / 16) << 8) | (index as u64 % 16);
        check("hv_vcpu_set_sys_reg(MPIDR_EL1)", unsafe {
            hv_vcpu_set_sys_reg(id, HV_SYS_REG_MPIDR_EL1, mpidr)
        })?;

        // 客户机看到的物理地址宽度不能超过我们给虚拟机配置的 IPA 宽度，
        // 否则内核可能把设备映射到我们根本接不住的高地址。
        let parange = match self.ipa_bits {
            0..=32 => 0u64,
            33..=36 => 1,
            37..=40 => 2,
            41..=42 => 3,
            43..=44 => 4,
            45..=48 => 5,
            _ => 6,
        };
        let mut mmfr0 = 0u64;
        if unsafe { hv_vcpu_get_sys_reg(id, HV_SYS_REG_ID_AA64MMFR0_EL1, &mut mmfr0) } == HV_SUCCESS
            && (mmfr0 & 0xf) > parange
        {
            let _ = unsafe { hv_vcpu_set_sys_reg(id, HV_SYS_REG_ID_AA64MMFR0_EL1, (mmfr0 & !0xf) | parange) };
        }
        // M4 之后的芯片有 SME 但没有 SVE，Chromium（安卓 WebView）的 SME 探测路径会因此 SIGILL。
        // 对客户机隐藏 SME。
        let mut pfr1 = 0u64;
        if unsafe { hv_vcpu_get_sys_reg(id, HV_SYS_REG_ID_AA64PFR1_EL1, &mut pfr1) } == HV_SUCCESS
            && pfr1 & (0xf << 24) != 0
        {
            let _ = unsafe { hv_vcpu_set_sys_reg(id, HV_SYS_REG_ID_AA64PFR1_EL1, pfr1 & !(0xf << 24)) };
        }

        self.vcpu_ids.lock().unwrap()[index as usize] = Some(id);
        Ok(Vcpu {
            id,
            index,
            exit,
            pending_read: None,
            vm: self.clone(),
            timebase: Timebase::get(),
            _not_send: PhantomData,
        })
    }

    /// 拉高或拉低一条 SPI 中断线。任意线程可调用。
    #[inline]
    pub fn set_spi(&self, intid: u32, level: bool) -> Result<()> {
        check("hv_gic_set_spi", unsafe { hv_gic_set_spi(intid, level) })
    }

    /// 给一条客户机配成边沿触发的 SPI 送一个沿（MSI 落到 SPI 上就是这样）。任意线程可调用。
    #[inline]
    pub fn trigger_edge_spi(&self, intid: u32) -> Result<()> {
        // HVF 的约定：边沿触发的中断每次 level = true 都产生一个沿，level = false 被忽略，
        // 所以一次调用就够，不用再拉低。
        check("hv_gic_set_spi", unsafe { hv_gic_set_spi(intid, true) })
    }

    /// 把某个 vCPU 从客户机里踢出来（它的 `run` 会返回 [`VcpuExit::Canceled`]）。
    pub fn kick(&self, index: u32) {
        if let Some(Some(id)) = self.vcpu_ids.lock().unwrap().get(index as usize) {
            unsafe { hv_vcpus_exit(id, 1) };
        }
    }

    /// 所有 vCPU 一共跑了多久。HVF 的 `hv_vcpu_get_exec_time` 只能在 vCPU 自己的线程上调用，
    /// 这里不提供；macOS 上客户机的时间本来就记在 vCPU 线程的 CPU 时间里。
    pub fn vcpu_runtime(&self) -> Option<std::time::Duration> {
        None
    }

    pub fn kick_all(&self) {
        let ids: Vec<hv_vcpu_t> = self.vcpu_ids.lock().unwrap().iter().flatten().copied().collect();
        if !ids.is_empty() {
            unsafe { hv_vcpus_exit(ids.as_ptr(), ids.len() as u32) };
        }
    }
}

/// 见 [`crate::prefer_performance_for_vcpu_thread`] 和 [`crate::prefer_performance_for_io_thread`]。
/// macOS 上按线程的服务等级（QoS）选核：
/// 「用户交互」这一档优先放性能核、不降频。
pub(crate) fn prefer_performance_for_thread() {
    // <pthread/qos.h>
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    let result = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
    if result != 0 {
        log::debug!("设置线程的服务等级失败：{result}");
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        // 所有 Vcpu 都持有 Arc<Vm>，走到这里说明它们已经销毁。
        unsafe { hv_vm_destroy() };
    }
}

#[derive(Clone, Copy)]
struct PendingRead {
    reg: u8,
    len: u8,
    sign_extend: bool,
    is_64bit: bool,
}

#[derive(Clone, Copy)]
struct Timebase {
    numer: u64,
    denom: u64,
}

impl Timebase {
    fn get() -> Timebase {
        let mut info = ffi::MachTimebaseInfo { numer: 0, denom: 0 };
        unsafe { ffi::mach_timebase_info(&mut info) };
        Timebase { numer: info.numer.max(1) as u64, denom: info.denom.max(1) as u64 }
    }

    fn ticks_to_duration(&self, ticks: u64) -> Duration {
        Duration::from_nanos((ticks as u128 * self.numer as u128 / self.denom as u128) as u64)
    }
}

/// 一个虚拟 CPU。只能在创建它的线程上使用。
pub struct Vcpu {
    id: hv_vcpu_t,
    index: u32,
    exit: *const hv_vcpu_exit_t,
    pending_read: Option<PendingRead>,
    vm: Arc<Vm>,
    timebase: Timebase,
    _not_send: PhantomData<*mut ()>,
}

// ESR_EL2 异常类别。
const EC_WFX: u64 = 0x01;
const EC_HVC64: u64 = 0x16;
const EC_SMC64: u64 = 0x17;
const EC_SYSREG: u64 = 0x18;
const EC_DATA_ABORT_LOWER: u64 = 0x24;

impl Vcpu {
    pub fn index(&self) -> u32 {
        self.index
    }

    pub fn reg(&self, reg: Reg) -> Result<u64> {
        let mut value = 0u64;
        check("hv_vcpu_get_reg", unsafe { hv_vcpu_get_reg(self.id, hv_reg(reg), &mut value) })?;
        Ok(value)
    }

    pub fn set_reg(&mut self, reg: Reg, value: u64) -> Result<()> {
        check("hv_vcpu_set_reg", unsafe { hv_vcpu_set_reg(self.id, hv_reg(reg), value) })
    }

    /// 进入客户机，直到下一次需要 VMM 处理的退出。
    pub fn run(&mut self) -> Result<VcpuExit> {
        debug_assert!(self.pending_read.is_none(), "上一次 MMIO 读还没有 complete");
        check("hv_vcpu_run", unsafe { hv_vcpu_run(self.id) })?;
        let exit = unsafe { *self.exit };
        match exit.reason {
            HV_EXIT_REASON_EXCEPTION => self.handle_exception(&exit.exception),
            HV_EXIT_REASON_CANCELED => Ok(VcpuExit::Canceled),
            HV_EXIT_REASON_VTIMER_ACTIVATED => {
                // 内核态 GIC 自己把 vtimer 接到 PPI 27 上；万一还是收到这个退出，
                // 解除屏蔽让它继续由内核投递。
                check("hv_vcpu_set_vtimer_mask", unsafe { hv_vcpu_set_vtimer_mask(self.id, false) })?;
                Ok(VcpuExit::Continue)
            }
            other => Ok(VcpuExit::Unknown { reason: other as u64, info: 0 }),
        }
    }

    fn handle_exception(&mut self, exc: &hv_vcpu_exit_exception_t) -> Result<VcpuExit> {
        let esr = exc.syndrome;
        match (esr >> 26) & 0x3f {
            EC_DATA_ABORT_LOWER => {
                // ISV=0 表示硬件没给出访问信息（例如带回写的 load/store），
                // Linux 的 MMIO 访问函数不会生成这类指令。
                if esr & (1 << 24) == 0 {
                    return Ok(VcpuExit::Unknown { reason: EC_DATA_ABORT_LOWER, info: esr });
                }
                let len = 1u8 << ((esr >> 22) & 3);
                let reg = ((esr >> 16) & 0x1f) as u8;
                let addr = exc.physical_address;
                if esr & (1 << 6) != 0 {
                    let raw = if reg == 31 { 0 } else { self.reg(Reg::X(reg))? };
                    let data = if len == 8 { raw } else { raw & ((1u64 << (len * 8)) - 1) };
                    self.advance_pc()?;
                    // HVF 读寄存器不进内核，直接给出值。
                    Ok(VcpuExit::MmioWrite { addr, len, data: Some(data) })
                } else {
                    self.pending_read = Some(PendingRead {
                        reg,
                        len,
                        sign_extend: esr & (1 << 21) != 0,
                        is_64bit: esr & (1 << 15) != 0,
                    });
                    Ok(VcpuExit::MmioRead { addr, len })
                }
            }
            // HVC 陷入时 PC 已经指向下一条指令；SMC 则停在 SMC 指令上。
            EC_HVC64 => Ok(VcpuExit::Hypercall),
            EC_SMC64 => {
                self.advance_pc()?;
                Ok(VcpuExit::Hypercall)
            }
            EC_SYSREG => {
                // 被陷入的系统寄存器（调试、PMU 等）一律按 RAZ/WI 处理。
                let is_read = esr & 1 != 0;
                let rt = ((esr >> 5) & 0x1f) as u8;
                log::trace!("vcpu{}: 系统寄存器陷入 esr={esr:#x} read={is_read}", self.index);
                if is_read && rt != 31 {
                    self.set_reg(Reg::X(rt), 0)?;
                }
                self.advance_pc()?;
                Ok(VcpuExit::Continue)
            }
            EC_WFX => {
                self.advance_pc()?;
                if esr & 1 != 0 {
                    // WFE：让出一下时间片即可。
                    std::thread::yield_now();
                    return Ok(VcpuExit::Continue);
                }
                match self.vtimer_deadline()? {
                    Some(d) if d.is_zero() => Ok(VcpuExit::Continue),
                    timeout => Ok(VcpuExit::WaitForInterrupt { timeout }),
                }
            }
            ec => Ok(VcpuExit::Unknown { reason: ec, info: esr }),
        }
    }

    /// 距离虚拟定时器触发还有多久。`None`：定时器没开或被屏蔽。
    fn vtimer_deadline(&self) -> Result<Option<Duration>> {
        let mut ctl = 0u64;
        check("hv_vcpu_get_sys_reg(CNTV_CTL)", unsafe {
            hv_vcpu_get_sys_reg(self.id, HV_SYS_REG_CNTV_CTL_EL0, &mut ctl)
        })?;
        // bit0 ENABLE, bit1 IMASK
        if ctl & 1 == 0 || ctl & 2 != 0 {
            return Ok(None);
        }
        let mut cval = 0u64;
        let mut offset = 0u64;
        check("hv_vcpu_get_sys_reg(CNTV_CVAL)", unsafe {
            hv_vcpu_get_sys_reg(self.id, HV_SYS_REG_CNTV_CVAL_EL0, &mut cval)
        })?;
        check("hv_vcpu_get_vtimer_offset", unsafe { hv_vcpu_get_vtimer_offset(self.id, &mut offset) })?;
        let now = unsafe { ffi::mach_absolute_time() }.wrapping_sub(offset);
        if cval <= now {
            return Ok(Some(Duration::ZERO));
        }
        Ok(Some(self.timebase.ticks_to_duration(cval - now)))
    }

    /// HVF 的 MMIO 写陷出总是带着值，不会走到这里。
    pub fn mmio_write_data(&mut self) -> Result<u64> {
        Err(Error::InvalidArgument("没有待读取的 MMIO 写入值".into()))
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
        if p.reg != 31 {
            self.set_reg(Reg::X(p.reg), v)?;
        }
        self.advance_pc()
    }

    #[inline]
    fn advance_pc(&mut self) -> Result<()> {
        let pc = self.reg(Reg::Pc)?;
        self.set_reg(Reg::Pc, pc.wrapping_add(4))
    }
}

impl Drop for Vcpu {
    fn drop(&mut self) {
        self.vm.vcpu_ids.lock().unwrap()[self.index as usize] = None;
        unsafe { hv_vcpu_destroy(self.id) };
    }
}

#[inline]
fn hv_reg(reg: Reg) -> hv_reg_t {
    match reg {
        Reg::X(n) => {
            debug_assert!(n <= 30);
            HV_REG_X0 + n as hv_reg_t
        }
        Reg::Pc => HV_REG_PC,
        Reg::Pstate => HV_REG_CPSR,
    }
}
