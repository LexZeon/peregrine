//! `WinHvPlatformDefs.h` 里 `_ARM64_` 分支的定义。

use std::mem::{align_of, offset_of, size_of};

// ---- 寄存器名（`WHV_REGISTER_NAME`） ----

/// X0..=X28 连续编号；紧接着的 `Fp`（0x0002001D）和 `Lr`（0x0002001E）就是 X29 / X30，
/// 所以 `X0 + n` 对 n = 0..=30 都成立。0x0002001F 是 `Sp`，不属于 Xn。
pub(crate) const WHvArm64RegisterX0: u32 = 0x0002_0000;
pub(crate) const WHvArm64RegisterFp: u32 = 0x0002_001D;
pub(crate) const WHvArm64RegisterLr: u32 = 0x0002_001E;
pub(crate) const WHvArm64RegisterSp: u32 = 0x0002_001F;
pub(crate) const WHvArm64RegisterPc: u32 = 0x0002_0022;
pub(crate) const WHvArm64RegisterPstate: u32 = 0x0002_0023;
pub(crate) const WHvArm64RegisterMpidrEl1: u32 = 0x0004_0001;
/// 每个 VP 的 GIC redistributor 帧的客户机物理基址，运行前必须写。
pub(crate) const WHvArm64RegisterGicrBaseGpa: u32 = 0x0006_3000;
/// 值是 `WHV_INTERNAL_ACTIVITY_REGISTER`。注意 arm64 上的编号和 x64（0x80000005）不同。
pub(crate) const WHvRegisterInternalActivityState: u32 = 0x0000_0004;

// ---- `WHV_CAPABILITY_FEATURES` 的位 ----

/// 位 11。只在支持 ARM64 客户机的系统（Windows 11 24H2 build 26100.3915 起）上为 1。
pub(crate) const WHV_CAPABILITY_FEATURE_ARM64_SUPPORT: u64 = 1 << 11;

// ---- 分区属性 ----

pub(crate) const WHvPartitionPropertyCodeArm64IcParameters: u32 = 0x0000_1012;

pub(crate) const WHvArm64IcEmulationModeNone: u32 = 0;
pub(crate) const WHvArm64IcEmulationModeGicV3: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct WHV_ARM64_IC_GIC_V3_PARAMETERS {
    pub GicdBaseAddress: u64,
    pub GitsTranslaterBaseAddress: u64,
    pub Reserved: u32,
    pub GicLpiIntIdBits: u32,
    /// 虚拟定时器（CNTV）用的 PPI，填 INTID。
    pub GicPpiOverflowInterruptFromCntv: u32,
    /// PMU 溢出中断用的 PPI，填 INTID。
    pub GicPpiPerformanceMonitorsInterrupt: u32,
    pub Reserved1: [u32; 6],
}

const _: () = assert!(size_of::<WHV_ARM64_IC_GIC_V3_PARAMETERS>() == 56);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct WHV_ARM64_IC_PARAMETERS {
    pub EmulationMode: u32,
    pub Reserved: u32,
    pub GicV3Parameters: WHV_ARM64_IC_GIC_V3_PARAMETERS,
}

const _: () = assert!(size_of::<WHV_ARM64_IC_PARAMETERS>() == 64);
const _: () = assert!(offset_of!(WHV_ARM64_IC_PARAMETERS, GicV3Parameters) == 8);

// ---- 退出原因（`WHV_RUN_VP_EXIT_REASON`） ----

pub(crate) const WHvRunVpExitReasonNone: u32 = 0x0000_0000;
pub(crate) const WHvRunVpExitReasonUnmappedGpa: u32 = 0x8000_0000;
pub(crate) const WHvRunVpExitReasonGpaIntercept: u32 = 0x8000_0001;
pub(crate) const WHvRunVpExitReasonInvalidVpRegisterValue: u32 = 0x8000_0020;
pub(crate) const WHvRunVpExitReasonUnrecoverableException: u32 = 0x8000_0021;
pub(crate) const WHvRunVpExitReasonUnsupportedFeature: u32 = 0x8000_0022;
pub(crate) const WHvRunVpExitReasonHypercall: u32 = 0x8000_0050;
pub(crate) const WHvRunVpExitReasonSynicSintDeliverable: u32 = 0x8000_0062;
pub(crate) const WHvRunVpExitReasonArm64Reset: u32 = 0x8001_000c;
pub(crate) const WHvRunVpExitReasonCanceled: u32 = 0xFFFF_FFFF;

// ---- 退出上下文 ----

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct WHV_INTERCEPT_MESSAGE_HEADER {
    pub VpIndex: u32,
    pub InstructionLength: u8,
    /// `WHV_MEMORY_ACCESS_TYPE`：读 0、写 1、执行 2。
    pub InterceptAccessType: u8,
    pub ExecutionState: u16,
    pub Pc: u64,
    pub Cpsr: u64,
}

const _: () = assert!(size_of::<WHV_INTERCEPT_MESSAGE_HEADER>() == 24);
const _: () = assert!(offset_of!(WHV_INTERCEPT_MESSAGE_HEADER, Pc) == 8);

/// 未映射 / 被拦截的客户机物理地址访问。`Syndrome` 是 ESR_EL2 格式。
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct WHV_MEMORY_ACCESS_CONTEXT {
    pub Header: WHV_INTERCEPT_MESSAGE_HEADER,
    pub Reserved0: u32,
    pub InstructionByteCount: u8,
    pub AccessInfo: u8,
    pub Reserved1: u16,
    pub InstructionBytes: [u8; 4],
    pub Reserved2: u32,
    pub Gva: u64,
    pub Gpa: u64,
    pub Syndrome: u64,
}

const _: () = assert!(size_of::<WHV_MEMORY_ACCESS_CONTEXT>() == 64);
const _: () = assert!(offset_of!(WHV_MEMORY_ACCESS_CONTEXT, Gva) == 40);
const _: () = assert!(offset_of!(WHV_MEMORY_ACCESS_CONTEXT, Gpa) == 48);
const _: () = assert!(offset_of!(WHV_MEMORY_ACCESS_CONTEXT, Syndrome) == 56);

pub(crate) const WHvArm64ResetTypePowerOff: u32 = 0;
pub(crate) const WHvArm64ResetTypeReboot: u32 = 1;

/// 客户机通过 PSCI 请求关机或重启。
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct WHV_ARM64_RESET_CONTEXT {
    pub Header: WHV_INTERCEPT_MESSAGE_HEADER,
    pub ResetType: u32,
    pub Reserved: u32,
}

const _: () = assert!(size_of::<WHV_ARM64_RESET_CONTEXT>() == 32);
const _: () = assert!(offset_of!(WHV_ARM64_RESET_CONTEXT, ResetType) == 24);

/// `WHV_RUN_VP_EXIT_CONTEXT` 里的匿名联合体，只列出用到的成员；`AsUINT64[32]` 把大小撑到 256 字节。
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) union WHV_RUN_VP_EXIT_CONTEXT_u {
    /// 除 `Canceled` / `InvalidVpRegisterValue` 外，各种上下文都以这个头开始。
    pub Header: WHV_INTERCEPT_MESSAGE_HEADER,
    pub MemoryAccess: WHV_MEMORY_ACCESS_CONTEXT,
    pub Arm64Reset: WHV_ARM64_RESET_CONTEXT,
    pub AsUINT64: [u64; 32],
}

/// 头文件要求 16 字节对齐（联合体里有含 `WHV_UINT128` 的成员），这里没列那些成员，显式标对齐。
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub(crate) struct WHV_RUN_VP_EXIT_CONTEXT {
    pub ExitReason: u32,
    pub Reserved: u32,
    pub Reserved1: u64,
    pub u: WHV_RUN_VP_EXIT_CONTEXT_u,
}

const _: () = assert!(size_of::<WHV_RUN_VP_EXIT_CONTEXT>() == 272);
const _: () = assert!(align_of::<WHV_RUN_VP_EXIT_CONTEXT>() == 16);
const _: () = assert!(offset_of!(WHV_RUN_VP_EXIT_CONTEXT, u) == 16);

impl WHV_RUN_VP_EXIT_CONTEXT {
    pub(crate) const ZERO: WHV_RUN_VP_EXIT_CONTEXT = WHV_RUN_VP_EXIT_CONTEXT {
        ExitReason: 0,
        Reserved: 0,
        Reserved1: 0,
        u: WHV_RUN_VP_EXIT_CONTEXT_u { AsUINT64: [0; 32] },
    };
}

// ---- WHvRequestInterrupt ----

/// `WHV_INTERRUPT_TYPE`。
pub(crate) const WHvArm64InterruptTypeFixed: u64 = 0x0000;

/// `WHV_INTERRUPT_CONTROL2.Asserted`：低 32 位是 `InterruptType`，高 32 位的位域依次是
/// `Reserved1:2`、`Asserted:1`、`Retarget:1`，所以 `Asserted` 落在整个 u64 的位 34。
pub(crate) const WHV_INTERRUPT_CONTROL2_ASSERTED: u64 = 1 << 34;

/// arm64 版的 `WHV_INTERRUPT_CONTROL`，和 x64 版（16 字节）完全不同。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct WHV_INTERRUPT_CONTROL {
    pub TargetPartition: u64,
    /// `WHV_INTERRUPT_CONTROL2`。
    pub InterruptControl: u64,
    pub DestinationAddress: u64,
    /// GIC INTID。
    pub RequestedVector: u32,
    pub TargetVtl: u8,
    pub ReservedZ0: u8,
    pub ReservedZ1: u16,
}

const _: () = assert!(size_of::<WHV_INTERRUPT_CONTROL>() == 32);
const _: () = assert!(offset_of!(WHV_INTERRUPT_CONTROL, RequestedVector) == 24);
