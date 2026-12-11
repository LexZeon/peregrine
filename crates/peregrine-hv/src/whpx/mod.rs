//! Windows 后端：Windows Hypervisor Platform（WHPX）。
//!
//! 设计取舍：
//! - `WinHvPlatform.dll` 在运行时用 `LoadLibraryExW` + `GetProcAddress` 加载，而不是链接导入库：
//!   功能没启用或系统太旧时进程照样能启动，`peregrine doctor` 才有机会告诉用户怎么修。
//! - WHV 的结构体和常量手写在 [`abi`] 里，x64 与 arm64 各一套，大小用编译期断言钉死。
//! - ARM64 主机（[`arm64`]）：GICv3、虚拟定时器、WFI、PSCI 全部由 hypervisor 处理，
//!   VMM 只会看到 MMIO、关机 / 重启和被踢出三种退出。
//! - x64 主机（[`x64`]）：只有 LAPIC 在内核态，IOAPIC / PIT / 串口等要由 VMM 在用户态实现。
//! - WHP 不要求 vCPU 绑定线程，但为了和 HVF 后端的用法保持一致，[`Vcpu`] 仍然是 `!Send`。

mod abi;

#[cfg(target_arch = "aarch64")]
mod arm64;
#[cfg(target_arch = "aarch64")]
use arm64 as arch;

#[cfg(target_arch = "x86_64")]
mod x64;
#[cfg(target_arch = "x86_64")]
use x64 as arch;

pub use arch::{Vcpu, Vm};

use std::ffi::c_void;
use std::fmt;
use std::mem::size_of;
use std::ptr;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_SUCCESS, E_ACCESSDENIED, E_INVALIDARG, E_OUTOFMEMORY, HMODULE, WHV_E_GPA_RANGE_NOT_FOUND,
    WHV_E_INSUFFICIENT_BUFFER, WHV_E_INVALID_PARTITION_CONFIG, WHV_E_INVALID_VP_REGISTER_NAME, WHV_E_INVALID_VP_STATE,
    WHV_E_UNKNOWN_CAPABILITY, WHV_E_UNKNOWN_PROPERTY, WHV_E_UNSUPPORTED_HYPERVISOR_CONFIG,
    WHV_E_UNSUPPORTED_PROCESSOR_CONFIG, WHV_E_VP_ALREADY_EXISTS, WHV_E_VP_DOES_NOT_EXIST,
};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ};
use windows_sys::Win32::System::Threading::{IsProcessorFeaturePresent, PF_VIRT_FIRMWARE_ENABLED};

use crate::{Error, HostCheck, MemPerm, Result, VmConfig};
use abi::*;

const BACKEND: &str = "Windows Hypervisor Platform";

/// 启用「Windows 虚拟机监控程序平台」可选功能的办法。
const ENABLE_FEATURE: &str = "以管理员身份在 PowerShell 里运行 \
     `Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform -All`，然后重启电脑（必须重启才生效）";

/// WHP 用 4K 页做二级地址转换，x64 和 arm64 都一样。
const PAGE_SIZE: u64 = 0x1000;

// ---------------------------------------------------------------------------------------------
// 加载 WinHvPlatform.dll
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) enum LoadError {
    /// `LoadLibraryExW` 失败，带 `GetLastError()`。
    Dll(u32),
    /// DLL 在，但缺少必需的导出函数。
    Symbol(&'static str),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::Dll(code) => write!(f, "加载 WinHvPlatform.dll 失败（Win32 错误 {code}）"),
            LoadError::Symbol(name) => write!(f, "WinHvPlatform.dll 里没有 {name}"),
        }
    }
}

macro_rules! whp_api {
    (
        required { $($name:ident: $ty:ty,)* }
        optional { $($opt_name:ident: $opt_ty:ty,)* }
    ) => {
        /// `WinHvPlatform.dll` 的函数表。字段名就是导出函数名。
        #[allow(non_snake_case)]
        pub(crate) struct Api {
            $(pub(crate) $name: $ty,)*
            $(pub(crate) $opt_name: Option<$opt_ty>,)*
        }

        impl Api {
            fn from_module(module: HMODULE) -> std::result::Result<Api, LoadError> {
                // SAFETY：`module` 是刚加载、此后不再卸载的 WinHvPlatform.dll。`GetProcAddress` 返回的是
                // 无类型的函数指针，导出函数的真实签名由 WinHvPlatform.h 决定，这里按 abi 模块里
                // 对照头文件手写的原型来解释。
                unsafe {
                    Ok(Api {
                        $($name: match GetProcAddress(module, concat!(stringify!($name), "\0").as_ptr()) {
                            Some(f) => std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(f),
                            None => return Err(LoadError::Symbol(stringify!($name))),
                        },)*
                        $($opt_name: GetProcAddress(module, concat!(stringify!($opt_name), "\0").as_ptr())
                            .map(|f| std::mem::transmute::<unsafe extern "system" fn() -> isize, $opt_ty>(f)),)*
                    })
                }
            }
        }
    };
}

whp_api! {
    // Windows 10 1803 的第一版 API 就有的函数。
    required {
        WHvGetCapability: FnWHvGetCapability,
        WHvCreatePartition: FnWHvCreatePartition,
        WHvSetupPartition: FnWHvSetupPartition,
        WHvDeletePartition: FnWHvDeletePartition,
        WHvSetPartitionProperty: FnWHvSetPartitionProperty,
        WHvMapGpaRange: FnWHvMapGpaRange,
        WHvUnmapGpaRange: FnWHvUnmapGpaRange,
        WHvCreateVirtualProcessor: FnWHvCreateVirtualProcessor,
        WHvDeleteVirtualProcessor: FnWHvDeleteVirtualProcessor,
        WHvRunVirtualProcessor: FnWHvRunVirtualProcessor,
        WHvCancelRunVirtualProcessor: FnWHvCancelRunVirtualProcessor,
        WHvGetVirtualProcessorRegisters: FnWHvGetVirtualProcessorRegisters,
        WHvSetVirtualProcessorRegisters: FnWHvSetVirtualProcessorRegisters,
    }
    // x64 上 Windows 10 1809 才有；能跑 ARM64 客户机的系统一定有。两个后端都在建虚拟机时要求它存在。
    optional {
        WHvRequestInterrupt: FnWHvRequestInterrupt,
        WHvAdviseGpaRange: FnWHvAdviseGpaRange,
        // 读 vCPU 的运行时间（性能保持用来判断客户机忙不忙）。
        WHvGetVirtualProcessorCounters: FnWHvGetVirtualProcessorCounters,
        // 门铃：新接口和过时的旧接口，有哪个用哪个。
        WHvCreateNotificationPort: FnWHvCreateNotificationPort,
        WHvDeleteNotificationPort: FnWHvDeleteNotificationPort,
        WHvRegisterPartitionDoorbellEvent: FnWHvRegisterPartitionDoorbellEvent,
        WHvUnregisterPartitionDoorbellEvent: FnWHvUnregisterPartitionDoorbellEvent,
    }
}

static API: OnceLock<std::result::Result<Api, LoadError>> = OnceLock::new();

impl Api {
    fn load() -> std::result::Result<Api, LoadError> {
        let name: Vec<u16> = "WinHvPlatform.dll".encode_utf16().chain(Some(0)).collect();
        // 只从 System32 找，避免加载到当前目录里的同名 DLL。加载后在进程生命周期内不卸载。
        let module = unsafe { LoadLibraryExW(name.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            return Err(LoadError::Dll(unsafe { GetLastError() }));
        }
        Api::from_module(module)
    }

    fn try_get() -> std::result::Result<&'static Api, &'static LoadError> {
        API.get_or_init(Api::load).as_ref()
    }

    pub(crate) fn get() -> Result<&'static Api> {
        Api::try_get().map_err(|e| Error::Unsupported(format!("{e}（运行 peregrine doctor 查看原因和修复方法）")))
    }

    /// 查询一项能力。按微软示例的做法把整个 `WHV_CAPABILITY` 联合体的大小传进去。
    pub(crate) fn capability(&self, code: u32) -> Result<WHV_CAPABILITY> {
        let mut cap = WHV_CAPABILITY::ZERO;
        let mut written = 0u32;
        check("WHvGetCapability", unsafe {
            (self.WHvGetCapability)(
                code,
                (&mut cap as *mut WHV_CAPABILITY).cast(),
                size_of::<WHV_CAPABILITY>() as u32,
                &mut written,
            )
        })?;
        Ok(cap)
    }

    fn hypervisor_present(&self) -> Result<bool> {
        let cap = self.capability(WHvCapabilityCodeHypervisorPresent)?;
        Ok(unsafe { cap.HypervisorPresent } != 0)
    }

    /// `WHV_CAPABILITY_FEATURES`。
    pub(crate) fn features(&self) -> Result<u64> {
        let cap = self.capability(WHvCapabilityCodeFeatures)?;
        Ok(unsafe { cap.Features })
    }

    /// 客户机物理地址宽度（位）。旧系统不认识这个能力码时返回 `None`。
    pub(crate) fn physical_address_width(&self) -> Option<u32> {
        match self.capability(WHvCapabilityCodePhysicalAddressWidth) {
            Ok(cap) => Some(unsafe { cap.PhysicalAddressWidth }).filter(|&bits| bits != 0),
            Err(e) => {
                log::debug!("WHPX: 查询不到客户机物理地址宽度: {e}");
                None
            }
        }
    }
}

/// 建虚拟机前的通用检查：hypervisor 在运行、客户机地址空间放得下。
pub(crate) fn require_host(api: &Api, cfg: &VmConfig) -> Result<()> {
    if cfg.vcpu_count == 0 {
        return Err(Error::InvalidArgument("至少需要 1 个 vCPU".into()));
    }
    if !api.hypervisor_present()? {
        return Err(Error::Unsupported(
            "Windows 虚拟机监控程序没有运行（运行 peregrine doctor 查看原因和修复方法）".into(),
        ));
    }
    if let Some(max_bits) = api.physical_address_width() {
        let need = 64 - cfg.max_guest_addr.saturating_sub(1).leading_zeros();
        if need > max_bits {
            return Err(Error::Unsupported(format!(
                "客户机地址空间需要 {need} 位物理地址，本机最多 {max_bits} 位"
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// HRESULT
// ---------------------------------------------------------------------------------------------

pub(crate) fn check(op: &'static str, hr: HRESULT) -> Result<()> {
    if hr >= 0 {
        return Ok(());
    }
    let hint = match hr {
        WHV_E_UNKNOWN_CAPABILITY => "（这个系统版本不认识该能力码）",
        WHV_E_INSUFFICIENT_BUFFER => "（缓冲区太小）",
        WHV_E_UNKNOWN_PROPERTY => "（这个系统版本不认识该分区属性）",
        WHV_E_UNSUPPORTED_HYPERVISOR_CONFIG => "（当前的 hypervisor 配置不支持这项功能）",
        WHV_E_INVALID_PARTITION_CONFIG => "（分区配置无效：必须在 WHvSetupPartition 之前设好的属性没有设对）",
        WHV_E_GPA_RANGE_NOT_FOUND => "（这段客户机物理地址没有映射）",
        WHV_E_VP_ALREADY_EXISTS => "（这个序号的 vCPU 已经存在）",
        WHV_E_VP_DOES_NOT_EXIST => "（这个序号的 vCPU 不存在）",
        WHV_E_INVALID_VP_STATE => "（vCPU 当前的状态不允许这个操作）",
        WHV_E_INVALID_VP_REGISTER_NAME => "（寄存器名无效）",
        WHV_E_UNSUPPORTED_PROCESSOR_CONFIG => "（不支持的处理器配置）",
        E_INVALIDARG => "（参数无效）",
        E_ACCESSDENIED => "（拒绝访问）",
        E_OUTOFMEMORY => "（内存不足）",
        _ => "",
    };
    Err(Error::Backend { op, code: hr as u32 as i64, hint })
}

// ---------------------------------------------------------------------------------------------
// 分区句柄
// ---------------------------------------------------------------------------------------------

/// 一个 WHP 分区。析构时删除分区。
/// 已登记的门铃，撤销时要用。
pub(crate) enum DoorbellToken {
    Port(WHV_NOTIFICATION_PORT_HANDLE),
    Match(WHV_DOORBELL_MATCH_DATA),
}

/// 门铃：丢掉时撤销登记。见 [`Vm::doorbell`]。不延长虚拟机的寿命：虚拟机先没了的话，门铃随分区一起消失。
pub struct Doorbell {
    vm: std::sync::Weak<Vm>,
    token: DoorbellToken,
}

// SAFETY：端口句柄和分区句柄一样不绑定线程，撤销可以在任何线程做。
unsafe impl Send for Doorbell {}
unsafe impl Sync for Doorbell {}

impl Drop for Doorbell {
    fn drop(&mut self) {
        if let Some(vm) = self.vm.upgrade() {
            vm.partition().remove_doorbell(&self.token);
        }
    }
}

impl Vm {
    /// 登记门铃：客户机往 `gpa`（没有映射内存的地址）写任何值时，hypervisor 直接把 `event`
    /// （Win32 事件句柄）置位并跳过那条写指令，vCPU 不退出到 VMM。返回值丢掉时撤销；
    /// 调用方要保证事件句柄活得比返回值久。
    pub fn doorbell(self: &std::sync::Arc<Self>, gpa: u64, event: std::os::windows::io::RawHandle) -> Result<Doorbell> {
        let token = self.partition().add_doorbell(gpa, event)?;
        Ok(Doorbell { vm: std::sync::Arc::downgrade(self), token })
    }
}

pub(crate) struct Partition {
    pub(crate) api: &'static Api,
    pub(crate) handle: WHV_PARTITION_HANDLE,
}

// SAFETY：分区句柄不绑定线程。QEMU、crosvm 都是每个 vCPU 一个线程、共用同一个句柄，
// 中断注入和 WHvCancelRunVirtualProcessor 则来自别的线程。
unsafe impl Send for Partition {}
unsafe impl Sync for Partition {}

/// 告诉 Windows 这个进程要的是速度，不是省电。
///
/// 没有可见窗口的进程（命令行启动的模拟器就是）会被 Windows 归到低一档的调度等级：用电池时
/// 它的线程被排到能效核上、压在低频率。虚拟机的 vCPU 是我们的线程在跑，跟着一起变慢。
/// 这里明确退出这种节流（官方叫 HighQoS）。失败了不要紧，只是没有这层保证。
/// 见 [`crate::prefer_performance_for_vcpu_thread`]。
///
/// 性能核只留给 vCPU（设备线程不限定核，见 [`crate::prefer_performance_for_io_thread`]）：客户机
/// 内核的自旋锁是排队交接的，排在队里的任何一个 vCPU 被主机抢占，后面所有 vCPU 都得等它重新被
/// 调度。之前设备线程和 vCPU 挤在同样的 10 个性能核上，开机时几十个环回设备同时建立、抢同一把锁，
/// 整机能卡住 7–10 秒；采样看到忙的时候三分之一的 vCPU 时间是「在 hypervisor 里、踢不出来」——
/// 主机线程根本没在跑。优先级和设备线程同一档：同一档的线程被叫醒时系统先找空闲的核，不会去抢
/// 正在跑的 vCPU；再高一档的话，客户机满负荷时 8 个 vCPU 线程可能把主机上别的程序压得太狠。
pub(crate) fn prefer_performance_for_thread(vcpus: u32) {
    use windows_sys::Win32::System::Threading::THREAD_PRIORITY_ABOVE_NORMAL;
    boost_current_thread(performance_cpu_sets().len() >= vcpus as usize, THREAD_PRIORITY_ABOVE_NORMAL);
}

/// 见 [`crate::prefer_performance_for_io_thread`]。
pub(crate) fn prefer_performance_for_io_thread(pin: bool) {
    use windows_sys::Win32::System::Threading::THREAD_PRIORITY_ABOVE_NORMAL;
    boost_current_thread(pin, THREAD_PRIORITY_ABOVE_NORMAL);
}

/// 见 [`crate::lowest_priority_for_current_thread`]。
pub(crate) fn lowest_priority_for_current_thread() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_IDLE};
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_IDLE) };
}

/// 当前线程：不节流、提到 `priority`；`pin` 时（且是大小核混合的机器）限定在性能核上。
fn boost_current_thread(pin: bool, priority: windows_sys::Win32::System::Threading::THREAD_PRIORITY) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadInformation, SetThreadPriority, SetThreadSelectedCpuSets, ThreadPowerThrottling,
        THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
    };
    let thread = unsafe { GetCurrentThread() };
    // 线程级的「不要节流」（HighQoS）。进程级的已经在创建分区时设过，这里再明确一次。
    let state = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    unsafe {
        SetThreadInformation(
            thread,
            ThreadPowerThrottling,
            (&raw const state).cast(),
            size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        );
        SetThreadPriority(thread, priority);
    }
    let sets = performance_cpu_sets();
    if pin && !sets.is_empty() {
        if unsafe { SetThreadSelectedCpuSets(thread, sets.as_ptr(), sets.len() as u32) } == 0 {
            log::debug!("限定线程到性能核失败：Win32 错误 {}", unsafe { GetLastError() });
        }
    }
}

/// 大小核混合时，性能最高的那一档逻辑处理器的 CPU 集编号；不混合时为空。
fn performance_cpu_sets() -> &'static [u32] {
    use windows_sys::Win32::System::SystemInformation::{
        CpuSetInformation, GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    static SETS: OnceLock<Vec<u32>> = OnceLock::new();
    SETS.get_or_init(|| {
        let process = unsafe { GetCurrentProcess() };
        let mut len = 0u32;
        unsafe { GetSystemCpuSetInformation(ptr::null_mut(), 0, &mut len, process, 0) };
        if len == 0 {
            return Vec::new();
        }
        // 条目里有 u64，缓冲区按 8 字节对齐。
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        if unsafe { GetSystemCpuSetInformation(buf.as_mut_ptr().cast(), len, &mut len, process, 0) } == 0 {
            return Vec::new();
        }
        let bytes = buf.as_ptr().cast::<u8>();
        let mut cpus = Vec::new();
        let mut offset = 0usize;
        while offset + size_of::<u32>() * 2 <= len as usize {
            // SAFETY：系统按 `Size` 依次排好条目，每个都在 `len` 之内，且 8 字节对齐。
            let info = unsafe { &*bytes.add(offset).cast::<SYSTEM_CPU_SET_INFORMATION>() };
            if info.Size == 0 {
                break;
            }
            if info.Type == CpuSetInformation {
                let cpu = unsafe { info.Anonymous.CpuSet };
                cpus.push((cpu.Id, cpu.EfficiencyClass));
            }
            offset += info.Size as usize;
        }
        let (Some(best), Some(worst)) =
            (cpus.iter().map(|c| c.1).max(), cpus.iter().map(|c| c.1).min())
        else {
            return Vec::new();
        };
        if best == worst {
            return Vec::new();
        }
        let fast: Vec<u32> = cpus.iter().filter(|c| c.1 == best).map(|c| c.0).collect();
        log::info!("大小核混合：vCPU 和设备线程限定在 {} 个性能核逻辑处理器上（共 {} 个）", fast.len(), cpus.len());
        fast
    })
}

/// 主机可用物理内存在备好 `len` 字节之后还剩至少 2 GiB。
pub(crate) fn memory_to_spare(len: u64) -> bool {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..unsafe { std::mem::zeroed() } };
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return false;
    }
    status.ullAvailPhys > len + (2 << 30)
}

pub(crate) fn prefer_performance() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, ProcessPowerThrottling, SetProcessInformation, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    };
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // 管这一项（ControlMask），并把它关掉（StateMask 里不置位）。
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        // SAFETY：传的是一个活着的、大小正确的结构体；句柄是当前进程的伪句柄。
        let ok = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&raw const state).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        };
        if ok == 0 {
            log::debug!("SetProcessInformation(ProcessPowerThrottling) 失败: {}", std::io::Error::last_os_error());
        }
    });
}

impl Partition {
    pub(crate) fn create(api: &'static Api) -> Result<Partition> {
        prefer_performance();
        let mut handle: WHV_PARTITION_HANDLE = ptr::null_mut();
        check("WHvCreatePartition", unsafe { (api.WHvCreatePartition)(&mut handle) })?;
        Ok(Partition { api, handle })
    }

    /// 设置一个定长的分区属性。缓冲区大小传属性值本身的大小（openvmm 的做法；
    /// 微软示例传整个 `WHV_PARTITION_PROPERTY` 联合体的大小，两种 API 都接受）。
    pub(crate) fn set_property<T: Copy>(&self, op: &'static str, code: u32, value: &T) -> Result<()> {
        check(op, unsafe {
            (self.api.WHvSetPartitionProperty)(
                self.handle,
                code,
                (value as *const T).cast::<c_void>(),
                size_of::<T>() as u32,
            )
        })
    }

    pub(crate) fn setup(&self) -> Result<()> {
        check("WHvSetupPartition", unsafe { (self.api.WHvSetupPartition)(self.handle) })
    }

    /// # Safety
    /// `host` 开始的 `len` 字节必须在分区存活期间一直有效。
    pub(crate) unsafe fn map(&self, gpa: u64, host: *mut u8, len: usize, perm: MemPerm) -> Result<()> {
        if gpa % PAGE_SIZE != 0 || len as u64 % PAGE_SIZE != 0 || host as usize as u64 % PAGE_SIZE != 0 {
            return Err(Error::InvalidArgument(format!(
                "内存映射没有按 4K 页对齐：GPA {gpa:#x}，主机地址 {host:p}，长度 {len:#x}"
            )));
        }
        let mut flags = 0;
        if perm.read {
            flags |= WHvMapGpaRangeFlagRead;
        }
        if perm.write {
            flags |= WHvMapGpaRangeFlagWrite;
        }
        if perm.exec {
            flags |= WHvMapGpaRangeFlagExecute;
        }
        check("WHvMapGpaRange", (self.api.WHvMapGpaRange)(self.handle, host.cast(), gpa, len as u64, flags))
    }

    /// 让 hypervisor 现在就把这段客户机内存备好：分配、清零主机页，建好二级页表。
    /// 否则客户机第一次碰到每一页都要经 hypervisor 和主机内核各处理一次缺页。
    /// 系统没有这个 API 时返回 `Ok(false)`。
    pub(crate) fn populate(&self, gpa: u64, len: u64) -> Result<bool> {
        let Some(advise) = self.api.WHvAdviseGpaRange else { return Ok(false) };
        let range = WHV_MEMORY_RANGE_ENTRY { GuestAddress: gpa, SizeInBytes: len };
        // 按「写」备：按读备的话清零页可能先以只读方式映射，客户机第一次写还会再缺页一次。
        let advice =
            WHV_ADVISE_GPA_RANGE_POPULATE { Flags: WHV_ADVISE_GPA_RANGE_POPULATE_PREFETCH, AccessType: WHV_MEMORY_ACCESS_WRITE };
        check("WHvAdviseGpaRange", unsafe {
            advise(
                self.handle,
                &range,
                1,
                WHvAdviseGpaRangeCodePopulate,
                (&raw const advice).cast(),
                size_of::<WHV_ADVISE_GPA_RANGE_POPULATE>() as u32,
            )
        })?;
        // 再钉住：只备好的话，客户机第一次碰到每一页时 hypervisor 仍要补一次二级页表
        // （真机实测每页约 4 微秒）。钉住的页不会被换出，hypervisor 可以一次映射好。
        // 失败不要紧，只是少一层优化。
        let pinned = unsafe { advise(self.handle, &range, 1, WHvAdviseGpaRangeCodePin, ptr::null(), 0) };
        if pinned < 0 {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| log::info!("钉住客户机内存失败：{:#x}", pinned as u32));
        }
        Ok(true)
    }

    /// 登记一个门铃：客户机往 `gpa` 写任何值（任何宽度）时，hypervisor 自己把 `event` 置位、跳过那条
    /// 指令，不退出到 VMM。先试通知端口，没有再用旧接口。
    pub(crate) fn add_doorbell(&self, gpa: u64, event: *mut c_void) -> Result<DoorbellToken> {
        let data = WHV_DOORBELL_MATCH_DATA { GuestAddress: gpa, ..Default::default() };
        let mut first_error = None;
        if let (Some(create), Some(_)) = (self.api.WHvCreateNotificationPort, self.api.WHvDeleteNotificationPort) {
            let params = WHV_NOTIFICATION_PORT_PARAMETERS {
                NotificationPortType: WHvNotificationPortTypeDoorbell,
                Reserved: 0,
                Doorbell: data,
            };
            let mut port: WHV_NOTIFICATION_PORT_HANDLE = ptr::null_mut();
            match check("WHvCreateNotificationPort", unsafe { create(self.handle, &params, event, &mut port) }) {
                Ok(()) => return Ok(DoorbellToken::Port(port)),
                Err(e) => first_error = Some(e),
            }
        }
        if let (Some(register), Some(_)) =
            (self.api.WHvRegisterPartitionDoorbellEvent, self.api.WHvUnregisterPartitionDoorbellEvent)
        {
            check("WHvRegisterPartitionDoorbellEvent", unsafe { register(self.handle, &data, event) })?;
            return Ok(DoorbellToken::Match(data));
        }
        Err(first_error.unwrap_or_else(|| Error::Unsupported("WinHvPlatform.dll 里没有门铃接口".into())))
    }

    pub(crate) fn remove_doorbell(&self, token: &DoorbellToken) {
        let hr = match token {
            DoorbellToken::Port(port) => match self.api.WHvDeleteNotificationPort {
                Some(delete) => unsafe { delete(self.handle, *port) },
                None => return,
            },
            DoorbellToken::Match(data) => match self.api.WHvUnregisterPartitionDoorbellEvent {
                Some(unregister) => unsafe { unregister(self.handle, data) },
                None => return,
            },
        };
        if hr < 0 {
            log::warn!("撤销门铃失败: {:#x}", hr as u32);
        }
    }

    pub(crate) fn unmap(&self, gpa: u64, len: usize) -> Result<()> {
        check("WHvUnmapGpaRange", unsafe { (self.api.WHvUnmapGpaRange)(self.handle, gpa, len as u64) })
    }

    pub(crate) fn create_vp(&self, index: u32) -> Result<()> {
        // Flags 必须为 0。
        check("WHvCreateVirtualProcessor", unsafe { (self.api.WHvCreateVirtualProcessor)(self.handle, index, 0) })
    }

    pub(crate) fn delete_vp(&self, index: u32) {
        let hr = unsafe { (self.api.WHvDeleteVirtualProcessor)(self.handle, index) };
        if hr < 0 {
            log::warn!("WHvDeleteVirtualProcessor({index}) 失败: {:#x}", hr as u32);
        }
    }

    /// `index` 号 vCPU 一共在物理核上跑了多久（hypervisor 精确记的，不是按时钟中断抽样）。
    pub(crate) fn runtime(&self, index: u32) -> Option<std::time::Duration> {
        let get = self.api.WHvGetVirtualProcessorCounters?;
        let mut counters = WHV_PROCESSOR_RUNTIME_COUNTERS::default();
        let mut written = 0u32;
        let hr = unsafe {
            get(
                self.handle,
                index,
                WHV_PROCESSOR_COUNTER_SET_RUNTIME,
                (&mut counters as *mut WHV_PROCESSOR_RUNTIME_COUNTERS).cast(),
                size_of::<WHV_PROCESSOR_RUNTIME_COUNTERS>() as u32,
                &mut written,
            )
        };
        (hr >= 0).then(|| std::time::Duration::from_nanos(counters.TotalRuntime100ns.saturating_mul(100)))
    }

    /// 让 `index` 号 vCPU 正在进行（或下一次）的 `WHvRunVirtualProcessor` 以 `Canceled` 返回。
    pub(crate) fn cancel_run(&self, index: u32) {
        // Flags 必须为 0。
        let hr = unsafe { (self.api.WHvCancelRunVirtualProcessor)(self.handle, index, 0) };
        if hr < 0 {
            log::warn!("WHvCancelRunVirtualProcessor({index}) 失败: {:#x}", hr as u32);
        }
    }

    #[inline]
    pub(crate) fn run(&self, index: u32, exit: &mut WHV_RUN_VP_EXIT_CONTEXT) -> Result<()> {
        check("WHvRunVirtualProcessor", unsafe {
            (self.api.WHvRunVirtualProcessor)(
                self.handle,
                index,
                (exit as *mut WHV_RUN_VP_EXIT_CONTEXT).cast(),
                size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
            )
        })
    }

    #[inline]
    pub(crate) fn get_regs<const N: usize>(
        &self,
        index: u32,
        op: &'static str,
        names: &[WHV_REGISTER_NAME; N],
    ) -> Result<[WHV_REGISTER_VALUE; N]> {
        let mut values = [WHV_REGISTER_VALUE::ZERO; N];
        check(op, unsafe {
            (self.api.WHvGetVirtualProcessorRegisters)(self.handle, index, names.as_ptr(), N as u32, values.as_mut_ptr())
        })?;
        Ok(values)
    }

    #[inline]
    pub(crate) fn set_regs<const N: usize>(
        &self,
        index: u32,
        op: &'static str,
        names: &[WHV_REGISTER_NAME; N],
        values: &[WHV_REGISTER_VALUE; N],
    ) -> Result<()> {
        check(op, unsafe {
            (self.api.WHvSetVirtualProcessorRegisters)(self.handle, index, names.as_ptr(), N as u32, values.as_ptr())
        })
    }

    /// 把一个刚创建的 vCPU 置为「等待启动」：它的 `WHvRunVirtualProcessor` 会一直阻塞在 hypervisor 里，
    /// 直到客户机用 PSCI CPU_ON（arm64）或 INIT / SIPI（x64）把它启动。
    ///
    /// vCPU 创建后默认不是这个状态，必须显式写。照 QEMU 的做法读出来改完再写回，
    /// 顺手清掉 HaltSuspend / IdleSuspend。
    pub(crate) fn suspend_until_started(&self, index: u32) -> Result<()> {
        let names = [WHvRegisterInternalActivityState];
        let [state] = self.get_regs(index, "WHvGetVirtualProcessorRegisters(InternalActivityState)", &names)?;
        let state = (state.as_u64() | WHV_INTERNAL_ACTIVITY_STARTUP_SUSPEND)
            & !(WHV_INTERNAL_ACTIVITY_HALT_SUSPEND | WHV_INTERNAL_ACTIVITY_IDLE_SUSPEND);
        self.set_regs(
            index,
            "WHvSetVirtualProcessorRegisters(InternalActivityState)",
            &names,
            &[WHV_REGISTER_VALUE::from_u64(state)],
        )
    }
}

impl Drop for Partition {
    fn drop(&mut self) {
        let hr = unsafe { (self.api.WHvDeletePartition)(self.handle) };
        if hr < 0 {
            log::warn!("WHvDeletePartition 失败: {:#x}", hr as u32);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 主机自检
// ---------------------------------------------------------------------------------------------

/// 系统内部版本号，例如 26100.3915。只用来拼提示信息，不参与任何判断。
pub(crate) struct OsVersion {
    build: Option<u32>,
    revision: Option<u32>,
}

impl fmt::Display for OsVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.build, self.revision) {
            (Some(build), Some(revision)) => write!(f, "内部版本 {build}.{revision}"),
            (Some(build), None) => write!(f, "内部版本 {build}"),
            _ => write!(f, "版本未知"),
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

const CURRENT_VERSION_KEY: &str = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion";

fn os_version() -> OsVersion {
    let key = wide(CURRENT_VERSION_KEY);

    // CurrentBuildNumber 是字符串（例如 "26100"），UBR 是 DWORD（累积更新的修订号）。
    let mut text = [0u16; 32];
    let mut size = size_of::<[u16; 32]>() as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            wide("CurrentBuildNumber").as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            text.as_mut_ptr().cast(),
            &mut size,
        )
    };
    let build = (rc == ERROR_SUCCESS)
        .then(|| {
            let len = text.iter().position(|&c| c == 0).unwrap_or(text.len());
            String::from_utf16_lossy(&text[..len]).trim().parse::<u32>().ok()
        })
        .flatten();

    let mut ubr = 0u32;
    let mut size = size_of::<u32>() as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            wide("UBR").as_ptr(),
            RRF_RT_REG_DWORD,
            ptr::null_mut(),
            (&mut ubr as *mut u32).cast(),
            &mut size,
        )
    };
    let revision = (rc == ERROR_SUCCESS).then_some(ubr);

    OsVersion { build, revision }
}

fn unavailable(detail: String, fix: Option<String>) -> HostCheck {
    HostCheck { backend: BACKEND, available: false, detail, fix }
}

pub(crate) fn check_host() -> HostCheck {
    let os = os_version();

    // 1. DLL 和导出函数：缺了说明系统版本不带（这一版的）WHP。
    let api = match Api::try_get() {
        Ok(api) => api,
        Err(e) => {
            return unavailable(
                format!("{e}，系统{os}"),
                Some(format!("这个系统不带所需的 Windows Hypervisor Platform 组件，需要{}", arch::MIN_OS)),
            );
        }
    };

    // 2. hypervisor 有没有在运行。
    match api.hypervisor_present() {
        Ok(true) => {}
        Ok(false) => return hypervisor_absent(&os),
        Err(e) => {
            return unavailable(
                format!("查询 hypervisor 状态失败: {e}，系统{os}"),
                Some(format!("{ENABLE_FEATURE}。如果仍然失败，需要{}", arch::MIN_OS)),
            );
        }
    }

    // 3. 这一版 WHP 有没有本架构后端需要的功能（没有就是系统太旧）。
    if let Err((detail, fix)) = arch::check_features(api) {
        return unavailable(format!("{detail}，系统{os}"), Some(fix));
    }

    // 4. 真的建一个分区再删掉。
    if let Err(e) = arch::probe(api) {
        return unavailable(format!("试建虚拟机失败: {e}，系统{os}"), None);
    }

    let width = match api.physical_address_width() {
        Some(bits) => format!("客户机物理地址 {bits} 位，"),
        None => String::new(),
    };
    HostCheck {
        backend: BACKEND,
        available: true,
        detail: format!("可用（系统{os}，{width}{}）", arch::SUMMARY),
        fix: None,
    }
}

/// `WHvCapabilityCodeHypervisorPresent` 为假：区分「功能没启用」和「CPU / 固件不支持」。
fn hypervisor_absent(os: &OsVersion) -> HostCheck {
    // 没有 hypervisor 在运行时，这个标志反映固件有没有开启硬件虚拟化；
    // 已经有 hypervisor 在运行时它不可靠（虚拟化扩展被 hypervisor 占用了）。
    let firmware_virt = unsafe { IsProcessorFeaturePresent(PF_VIRT_FIRMWARE_ENABLED) } != 0;

    if hypervisor_running() == Some(true) {
        return unavailable(
            format!("Hyper-V 的 hypervisor 正在运行，但「Windows 虚拟机监控程序平台」功能没有启用，系统{os}"),
            Some(ENABLE_FEATURE.into()),
        );
    }

    if firmware_virt {
        return unavailable(
            format!(
                "hypervisor 没有运行（固件已开启硬件虚拟化）：「Windows 虚拟机监控程序平台」功能没有启用，\
                 或者启用后还没有重启，系统{os}"
            ),
            Some(format!(
                "{ENABLE_FEATURE}。如果已经启用并重启过，再以管理员身份运行 \
                 `bcdedit /set hypervisorlaunchtype auto` 并重启"
            )),
        );
    }

    if cfg!(target_arch = "x86_64") {
        unavailable(
            format!("hypervisor 没有运行，而且固件没有开启硬件虚拟化（或 CPU 不支持），系统{os}"),
            Some(format!(
                "先进 BIOS / UEFI 设置开启硬件虚拟化（Intel VT-x 或 AMD SVM），再{ENABLE_FEATURE}。\
                 如果固件里没有这个选项，说明这台机器的 CPU 不支持"
            )),
        )
    } else {
        // ARM64 上没有办法从用户态确认 hypervisor 是否已在运行，所以上面那个标志只能作参考。
        unavailable(
            format!(
                "hypervisor 没有运行：「Windows 虚拟机监控程序平台」功能没有启用，\
                 或者这台设备的固件不支持虚拟化（系统报告固件未开启硬件虚拟化），系统{os}"
            ),
            Some(format!(
                "先{ENABLE_FEATURE}。如果启用并重启后仍然不可用，说明这台设备的 CPU / 固件不支持虚拟化"
            )),
        )
    }
}

/// 当前是否运行在某个 hypervisor 之上。x64 用 CPUID.1:ECX[31] 判断；ARM64 上无从得知。
fn hypervisor_running() -> Option<bool> {
    #[cfg(target_arch = "x86_64")]
    {
        // 新版工具链里 `__cpuid` 已经是安全函数，旧版里还是 unsafe，两边都要能无警告编译。
        #[allow(unused_unsafe)]
        let leaf1 = unsafe { std::arch::x86_64::__cpuid(1) };
        Some(leaf1.ecx & (1 << 31) != 0)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        None
    }
}
