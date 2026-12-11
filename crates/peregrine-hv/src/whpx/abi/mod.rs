//! Windows Hypervisor Platform 的 C ABI，手写。
//!
//! 依据：Windows SDK 的 `WinHvPlatformDefs.h` / `WinHvPlatform.h`（微软公开的版本，版权年份 2026）。
//!
//! `windows` / `windows-sys` crate 里的 WHV 定义只有 x64 版（没有按 `target_arch` 区分），
//! 在 arm64 上常量和结构体布局都是错的，所以两种架构都在这里手写，各放一个子模块。
//! 每个结构体的大小（以及代码里用到的字段偏移）都用编译期断言钉死：
//! 头文件里有 `C_ASSERT` 的取它给出的数值，没有的按成员逐个算出并在注释里说明。
//!
//! 类型、字段和常量的名字沿用头文件，方便逐项对照。

#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals, dead_code)]

use std::ffi::c_void;
use std::mem::{align_of, size_of};

#[cfg(target_arch = "aarch64")]
mod arm64;
#[cfg(target_arch = "aarch64")]
pub(crate) use arm64::*;

#[cfg(target_arch = "x86_64")]
mod x64;
#[cfg(target_arch = "x86_64")]
pub(crate) use x64::*;

pub(crate) type HRESULT = i32;
pub(crate) type BOOL = i32;
pub(crate) type WHV_PARTITION_HANDLE = *mut c_void;

/// 头文件里的枚举（能力码、属性码、寄存器名、退出原因……）在 MSVC 下都是 32 位整数。
pub(crate) type WHV_REGISTER_NAME = u32;

/// `WHvGetVirtualProcessorRegisters` 等函数里表示「整个分区」的 VP 序号。
pub(crate) const WHV_ANY_VP: u32 = 0xFFFF_FFFF;

/// `WHV_UINT128`：头文件里是 `DECLSPEC_ALIGN(16)` 的联合体。
#[repr(C, align(16))]
#[derive(Clone, Copy, Default)]
pub(crate) struct WHV_UINT128 {
    pub Low64: u64,
    pub High64: u64,
}

const _: () = assert!(size_of::<WHV_UINT128>() == 16);
const _: () = assert!(align_of::<WHV_UINT128>() == 16);

/// `WHV_REGISTER_VALUE`：只列出用到的成员，大小和对齐由 `Reg128` 保证。
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) union WHV_REGISTER_VALUE {
    pub Reg128: WHV_UINT128,
    pub Reg64: u64,
    #[cfg(target_arch = "x86_64")]
    pub Segment: WHV_X64_SEGMENT_REGISTER,
    #[cfg(target_arch = "x86_64")]
    pub Table: WHV_X64_TABLE_REGISTER,
}

const _: () = assert!(size_of::<WHV_REGISTER_VALUE>() == 16);
const _: () = assert!(align_of::<WHV_REGISTER_VALUE>() == 16);

impl WHV_REGISTER_VALUE {
    pub(crate) const ZERO: WHV_REGISTER_VALUE = WHV_REGISTER_VALUE { Reg128: WHV_UINT128 { Low64: 0, High64: 0 } };

    #[inline]
    pub(crate) fn from_u64(value: u64) -> WHV_REGISTER_VALUE {
        WHV_REGISTER_VALUE { Reg128: WHV_UINT128 { Low64: value, High64: 0 } }
    }

    #[inline]
    pub(crate) fn as_u64(&self) -> u64 {
        // 所有成员都是普通整数，按任何一个成员读都是合法的。
        unsafe { self.Reg64 }
    }
}

// `WHV_INTERNAL_ACTIVITY_REGISTER`（8 字节，放在 `Reg64` 里）的位。
pub(crate) const WHV_INTERNAL_ACTIVITY_STARTUP_SUSPEND: u64 = 1 << 0;
pub(crate) const WHV_INTERNAL_ACTIVITY_HALT_SUSPEND: u64 = 1 << 1;
pub(crate) const WHV_INTERNAL_ACTIVITY_IDLE_SUSPEND: u64 = 1 << 2;

// ---- WHvGetCapability ----

pub(crate) const WHvCapabilityCodeHypervisorPresent: u32 = 0x0000_0000;
pub(crate) const WHvCapabilityCodeFeatures: u32 = 0x0000_0001;
pub(crate) const WHvCapabilityCodeExtendedVmExits: u32 = 0x0000_0002;
pub(crate) const WHvCapabilityCodePhysicalAddressWidth: u32 = 0x0000_100A;

/// `WHV_CAPABILITY`：只列出用到的成员。
///
/// 头文件没有给这个联合体写 `C_ASSERT`；按成员算，最大的是 `WHV_PROCESSOR_FEATURES_BANKS`
/// （`u32 + u32 + 2 × u64` = 24 字节），两种架构相同。微软的示例和 QEMU 都把整个联合体的大小
/// 传给 `WHvGetCapability`，这里照做，用 `AsUINT64` 把大小撑到 24。
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) union WHV_CAPABILITY {
    pub HypervisorPresent: BOOL,
    /// `WHV_CAPABILITY_FEATURES`，位定义见各架构模块的 `WHV_CAPABILITY_FEATURE_*`。
    pub Features: u64,
    /// `WHV_EXTENDED_VM_EXITS`。
    pub ExtendedVmExits: u64,
    pub PhysicalAddressWidth: u32,
    pub AsUINT64: [u64; 3],
}

const _: () = assert!(size_of::<WHV_CAPABILITY>() == 24);

impl WHV_CAPABILITY {
    pub(crate) const ZERO: WHV_CAPABILITY = WHV_CAPABILITY { AsUINT64: [0; 3] };
}

// ---- 分区属性（两种架构共有的） ----

pub(crate) const WHvPartitionPropertyCodeExtendedVmExits: u32 = 0x0000_0001;
/// 值是 `BOOL`。默认 TRUE（虚拟机和创建它的进程不在同一个安全域）。在 Windows ARM64 真机上
/// 试过设成 FALSE：陷出往返、跨核唤醒、开机时间都没有变化，所以保持默认。
pub(crate) const WHvPartitionPropertyCodeSeparateSecurityDomain: u32 = 0x0000_0003;
pub(crate) const WHvPartitionPropertyCodeProcessorCount: u32 = 0x0000_1fff;

// ---- WHvMapGpaRange ----

pub(crate) const WHvMapGpaRangeFlagRead: u32 = 0x0000_0001;
pub(crate) const WHvMapGpaRangeFlagWrite: u32 = 0x0000_0002;
pub(crate) const WHvMapGpaRangeFlagExecute: u32 = 0x0000_0004;

// ---- WinHvPlatform.h 的函数原型（全部是 `HRESULT WINAPI`） ----

pub(crate) type FnWHvGetCapability = unsafe extern "system" fn(
    CapabilityCode: u32,
    CapabilityBuffer: *mut c_void,
    CapabilityBufferSizeInBytes: u32,
    WrittenSizeInBytes: *mut u32,
) -> HRESULT;

pub(crate) type FnWHvCreatePartition = unsafe extern "system" fn(Partition: *mut WHV_PARTITION_HANDLE) -> HRESULT;

pub(crate) type FnWHvSetupPartition = unsafe extern "system" fn(Partition: WHV_PARTITION_HANDLE) -> HRESULT;

pub(crate) type FnWHvDeletePartition = unsafe extern "system" fn(Partition: WHV_PARTITION_HANDLE) -> HRESULT;

pub(crate) type FnWHvSetPartitionProperty = unsafe extern "system" fn(
    Partition: WHV_PARTITION_HANDLE,
    PropertyCode: u32,
    PropertyBuffer: *const c_void,
    PropertyBufferSizeInBytes: u32,
) -> HRESULT;

pub(crate) type FnWHvMapGpaRange = unsafe extern "system" fn(
    Partition: WHV_PARTITION_HANDLE,
    SourceAddress: *mut c_void,
    GuestAddress: u64,
    SizeInBytes: u64,
    Flags: u32,
) -> HRESULT;

pub(crate) type FnWHvUnmapGpaRange =
    unsafe extern "system" fn(Partition: WHV_PARTITION_HANDLE, GuestAddress: u64, SizeInBytes: u64) -> HRESULT;

pub(crate) type FnWHvCreateVirtualProcessor =
    unsafe extern "system" fn(Partition: WHV_PARTITION_HANDLE, VpIndex: u32, Flags: u32) -> HRESULT;

pub(crate) type FnWHvDeleteVirtualProcessor =
    unsafe extern "system" fn(Partition: WHV_PARTITION_HANDLE, VpIndex: u32) -> HRESULT;

pub(crate) type FnWHvRunVirtualProcessor = unsafe extern "system" fn(
    Partition: WHV_PARTITION_HANDLE,
    VpIndex: u32,
    ExitContext: *mut c_void,
    ExitContextSizeInBytes: u32,
) -> HRESULT;

pub(crate) type FnWHvCancelRunVirtualProcessor =
    unsafe extern "system" fn(Partition: WHV_PARTITION_HANDLE, VpIndex: u32, Flags: u32) -> HRESULT;

pub(crate) type FnWHvGetVirtualProcessorRegisters = unsafe extern "system" fn(
    Partition: WHV_PARTITION_HANDLE,
    VpIndex: u32,
    RegisterNames: *const WHV_REGISTER_NAME,
    RegisterCount: u32,
    RegisterValues: *mut WHV_REGISTER_VALUE,
) -> HRESULT;

pub(crate) type FnWHvSetVirtualProcessorRegisters = unsafe extern "system" fn(
    Partition: WHV_PARTITION_HANDLE,
    VpIndex: u32,
    RegisterNames: *const WHV_REGISTER_NAME,
    RegisterCount: u32,
    RegisterValues: *const WHV_REGISTER_VALUE,
) -> HRESULT;

pub(crate) type FnWHvRequestInterrupt = unsafe extern "system" fn(
    Partition: WHV_PARTITION_HANDLE,
    Interrupt: *const WHV_INTERRUPT_CONTROL,
    InterruptControlSize: u32,
) -> HRESULT;

// ---- WHvAdviseGpaRange（x64：Windows 10 20H2 起；两种架构布局相同） ----

/// `WHV_PROCESSOR_COUNTER_SET` 里的 `WHvProcessorCounterSetRuntime`。
pub(crate) const WHV_PROCESSOR_COUNTER_SET_RUNTIME: u32 = 0;

/// `WHV_PROCESSOR_RUNTIME_COUNTERS`。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct WHV_PROCESSOR_RUNTIME_COUNTERS {
    pub TotalRuntime100ns: u64,
    pub HypervisorRuntime100ns: u64,
}

pub(crate) type FnWHvGetVirtualProcessorCounters = unsafe extern "system" fn(
    Partition: WHV_PARTITION_HANDLE,
    VpIndex: u32,
    CounterSet: u32,
    Buffer: *mut c_void,
    BufferSizeInBytes: u32,
    BytesWritten: *mut u32,
) -> HRESULT;

pub(crate) type FnWHvAdviseGpaRange = unsafe extern "system" fn(
    Partition: WHV_PARTITION_HANDLE,
    GpaRanges: *const WHV_MEMORY_RANGE_ENTRY,
    GpaRangesCount: u32,
    Advice: WHV_ADVISE_GPA_RANGE_CODE,
    AdviceBuffer: *const c_void,
    AdviceBufferSizeInBytes: u32,
) -> HRESULT;

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct WHV_MEMORY_RANGE_ENTRY {
    pub GuestAddress: u64,
    pub SizeInBytes: u64,
}
const _: () = assert!(size_of::<WHV_MEMORY_RANGE_ENTRY>() == 16);

pub(crate) type WHV_ADVISE_GPA_RANGE_CODE = i32;
pub(crate) const WHvAdviseGpaRangeCodePopulate: WHV_ADVISE_GPA_RANGE_CODE = 0;
pub(crate) const WHvAdviseGpaRangeCodePin: WHV_ADVISE_GPA_RANGE_CODE = 1;

/// `WHV_ADVISE_GPA_RANGE_POPULATE_FLAGS` 的位：`Prefetch:1`、`AvoidHardFaults:1`。
pub(crate) const WHV_ADVISE_GPA_RANGE_POPULATE_PREFETCH: u32 = 1 << 0;
pub(crate) const WHV_ADVISE_GPA_RANGE_POPULATE_AVOID_HARD_FAULTS: u32 = 1 << 1;

/// `WHV_MEMORY_ACCESS_TYPE`：读 0、写 1、执行 2。
pub(crate) type WHV_MEMORY_ACCESS_TYPE = i32;
pub(crate) const WHV_MEMORY_ACCESS_WRITE: WHV_MEMORY_ACCESS_TYPE = 1;

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct WHV_ADVISE_GPA_RANGE_POPULATE {
    pub Flags: u32,
    pub AccessType: WHV_MEMORY_ACCESS_TYPE,
}
const _: () = assert!(size_of::<WHV_ADVISE_GPA_RANGE_POPULATE>() == 8);

// ---- 门铃（两种架构布局相同） ----
// 新接口是通知端口（`WHvCreateNotificationPort`，类型选门铃）；旧接口 `WHvRegisterPartitionDoorbellEvent`
// 已标为过时，但老系统只有它。ARM64 上要 Windows 11 24H2 的 26100.3915 起。

/// `WHV_DOORBELL_MATCH_DATA`：客户机往 `GuestAddress` 写（可选：只认某个值 / 某个宽度）时把事件置位。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct WHV_DOORBELL_MATCH_DATA {
    pub GuestAddress: u64,
    pub Value: u64,
    pub Length: u32,
    /// 位 0 `MatchOnValue`，位 1 `MatchOnLength`。
    pub Flags: u32,
}
const _: () = assert!(size_of::<WHV_DOORBELL_MATCH_DATA>() == 24);

pub(crate) type WHV_NOTIFICATION_PORT_TYPE = i32;
pub(crate) const WHvNotificationPortTypeDoorbell: WHV_NOTIFICATION_PORT_TYPE = 4;

/// `WHV_NOTIFICATION_PORT_PARAMETERS`：类型、保留字，再是联合体（门铃时是 `WHV_DOORBELL_MATCH_DATA`，
/// 另一个成员只有 4 字节）。
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct WHV_NOTIFICATION_PORT_PARAMETERS {
    pub NotificationPortType: WHV_NOTIFICATION_PORT_TYPE,
    pub Reserved: u32,
    pub Doorbell: WHV_DOORBELL_MATCH_DATA,
}
const _: () = assert!(size_of::<WHV_NOTIFICATION_PORT_PARAMETERS>() == 32);

pub(crate) type WHV_NOTIFICATION_PORT_HANDLE = *mut c_void;

pub(crate) type FnWHvCreateNotificationPort = unsafe extern "system" fn(
    Partition: WHV_PARTITION_HANDLE,
    Parameters: *const WHV_NOTIFICATION_PORT_PARAMETERS,
    EventHandle: *mut c_void,
    PortHandle: *mut WHV_NOTIFICATION_PORT_HANDLE,
) -> HRESULT;

pub(crate) type FnWHvDeleteNotificationPort =
    unsafe extern "system" fn(Partition: WHV_PARTITION_HANDLE, PortHandle: WHV_NOTIFICATION_PORT_HANDLE) -> HRESULT;

pub(crate) type FnWHvRegisterPartitionDoorbellEvent = unsafe extern "system" fn(
    Partition: WHV_PARTITION_HANDLE,
    MatchData: *const WHV_DOORBELL_MATCH_DATA,
    EventHandle: *mut c_void,
) -> HRESULT;

pub(crate) type FnWHvUnregisterPartitionDoorbellEvent =
    unsafe extern "system" fn(Partition: WHV_PARTITION_HANDLE, MatchData: *const WHV_DOORBELL_MATCH_DATA) -> HRESULT;
