//! `WinHvPlatformDefs.h` 里 `_AMD64_` 分支的定义。

use std::mem::{align_of, offset_of, size_of};

// ---- 寄存器名（`WHV_REGISTER_NAME`） ----

/// 通用寄存器按 RAX RCX RDX RBX RSP RBP RSI RDI R8..R15 连续编号（和指令编码里的编号一致）。
pub(crate) const WHvX64RegisterRax: u32 = 0x0000_0000;
pub(crate) const WHvX64RegisterRcx: u32 = 0x0000_0001;
pub(crate) const WHvX64RegisterRdx: u32 = 0x0000_0002;
pub(crate) const WHvX64RegisterRbx: u32 = 0x0000_0003;
pub(crate) const WHvX64RegisterR15: u32 = 0x0000_000F;
pub(crate) const WHvX64RegisterRip: u32 = 0x0000_0010;
pub(crate) const WHvX64RegisterRflags: u32 = 0x0000_0011;
/// 段寄存器按 ES CS SS DS FS GS LDTR TR 连续编号。
pub(crate) const WHvX64RegisterEs: u32 = 0x0000_0012;
pub(crate) const WHvX64RegisterTr: u32 = 0x0000_0019;
pub(crate) const WHvX64RegisterIdtr: u32 = 0x0000_001A;
pub(crate) const WHvX64RegisterGdtr: u32 = 0x0000_001B;
pub(crate) const WHvX64RegisterCr0: u32 = 0x0000_001C;
pub(crate) const WHvX64RegisterCr2: u32 = 0x0000_001D;
pub(crate) const WHvX64RegisterCr3: u32 = 0x0000_001E;
pub(crate) const WHvX64RegisterCr4: u32 = 0x0000_001F;
pub(crate) const WHvX64RegisterCr8: u32 = 0x0000_0020;
pub(crate) const WHvX64RegisterTsc: u32 = 0x0000_2000;
pub(crate) const WHvX64RegisterEfer: u32 = 0x0000_2001;
pub(crate) const WHvX64RegisterKernelGsBase: u32 = 0x0000_2002;
pub(crate) const WHvX64RegisterApicBase: u32 = 0x0000_2003;
pub(crate) const WHvX64RegisterPat: u32 = 0x0000_2004;
pub(crate) const WHvX64RegisterSysenterCs: u32 = 0x0000_2005;
pub(crate) const WHvX64RegisterSysenterEip: u32 = 0x0000_2006;
pub(crate) const WHvX64RegisterSysenterEsp: u32 = 0x0000_2007;
pub(crate) const WHvX64RegisterStar: u32 = 0x0000_2008;
pub(crate) const WHvX64RegisterLstar: u32 = 0x0000_2009;
pub(crate) const WHvX64RegisterCstar: u32 = 0x0000_200A;
pub(crate) const WHvX64RegisterSfmask: u32 = 0x0000_200B;
/// 值是 `WHV_X64_PENDING_EXCEPTION_EVENT` 等（16 字节）。
pub(crate) const WHvRegisterPendingEvent: u32 = 0x8000_0002;
/// 值是 `WHV_INTERNAL_ACTIVITY_REGISTER`。注意 x64 上的编号和 arm64（0x00000004）不同。
pub(crate) const WHvRegisterInternalActivityState: u32 = 0x8000_0005;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct WHV_X64_SEGMENT_REGISTER {
    pub Base: u64,
    pub Limit: u32,
    pub Selector: u16,
    /// 位域：SegmentType:4、NonSystemSegment:1、DescriptorPrivilegeLevel:2、Present:1、
    /// Reserved:4、Available:1、Long:1、Default:1、Granularity:1。
    pub Attributes: u16,
}

const _: () = assert!(size_of::<WHV_X64_SEGMENT_REGISTER>() == 16);

pub(crate) const WHV_X64_SEGMENT_ATTRIBUTE_LONG: u16 = 1 << 13;
pub(crate) const WHV_X64_SEGMENT_ATTRIBUTE_DEFAULT: u16 = 1 << 14;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct WHV_X64_TABLE_REGISTER {
    pub Pad: [u16; 3],
    pub Limit: u16,
    pub Base: u64,
}

const _: () = assert!(size_of::<WHV_X64_TABLE_REGISTER>() == 16);
const _: () = assert!(offset_of!(WHV_X64_TABLE_REGISTER, Limit) == 6);

// `WHV_X64_PENDING_EXCEPTION_EVENT`（16 字节，放在 `Reg128` 里）。低 64 位的布局：
// EventPending:1、EventType:3（异常是 0）、Reserved0:4、DeliverErrorCode:1、Reserved1:7、
// Vector:16，随后 32 位是 ErrorCode；高 64 位是 ExceptionParameter。
pub(crate) const WHV_X64_PENDING_EVENT_PENDING: u64 = 1 << 0;
pub(crate) const WHV_X64_PENDING_EVENT_DELIVER_ERROR_CODE: u64 = 1 << 8;
pub(crate) const WHV_X64_PENDING_EVENT_VECTOR_SHIFT: u32 = 16;
pub(crate) const WHV_X64_PENDING_EVENT_ERROR_CODE_SHIFT: u32 = 32;

// ---- `WHV_CAPABILITY_FEATURES` / `WHV_EXTENDED_VM_EXITS` 的位 ----

/// 位 1：支持内核态 LAPIC 模拟。
pub(crate) const WHV_CAPABILITY_FEATURE_LOCAL_APIC_EMULATION: u64 = 1 << 1;

pub(crate) const WHV_EXTENDED_VM_EXIT_X64_CPUID: u64 = 1 << 0;
pub(crate) const WHV_EXTENDED_VM_EXIT_X64_MSR: u64 = 1 << 1;

// ---- 分区属性 ----

/// 值是 `u32` 数组：哪些 CPUID 叶子（EAX）触发退出。
pub(crate) const WHvPartitionPropertyCodeCpuidExitList: u32 = 0x0000_1003;
/// 值是 `WHV_X64_LOCAL_APIC_EMULATION_MODE`（u32）。
pub(crate) const WHvPartitionPropertyCodeLocalApicEmulationMode: u32 = 0x0000_1005;

pub(crate) const WHvX64LocalApicEmulationModeNone: u32 = 0;
pub(crate) const WHvX64LocalApicEmulationModeXApic: u32 = 1;
pub(crate) const WHvX64LocalApicEmulationModeX2Apic: u32 = 2;

// ---- 退出原因（`WHV_RUN_VP_EXIT_REASON`） ----

pub(crate) const WHvRunVpExitReasonNone: u32 = 0x0000_0000;
pub(crate) const WHvRunVpExitReasonMemoryAccess: u32 = 0x0000_0001;
pub(crate) const WHvRunVpExitReasonX64IoPortAccess: u32 = 0x0000_0002;
pub(crate) const WHvRunVpExitReasonUnrecoverableException: u32 = 0x0000_0004;
pub(crate) const WHvRunVpExitReasonInvalidVpRegisterValue: u32 = 0x0000_0005;
pub(crate) const WHvRunVpExitReasonUnsupportedFeature: u32 = 0x0000_0006;
pub(crate) const WHvRunVpExitReasonX64InterruptWindow: u32 = 0x0000_0007;
pub(crate) const WHvRunVpExitReasonX64Halt: u32 = 0x0000_0008;
pub(crate) const WHvRunVpExitReasonX64ApicEoi: u32 = 0x0000_0009;
pub(crate) const WHvRunVpExitReasonX64MsrAccess: u32 = 0x0000_1000;
pub(crate) const WHvRunVpExitReasonX64Cpuid: u32 = 0x0000_1001;
pub(crate) const WHvRunVpExitReasonCanceled: u32 = 0x0000_2001;

// ---- 退出上下文 ----

// `WHV_X64_VP_EXECUTION_STATE` 的位。
pub(crate) const WHV_X64_VP_EXECUTION_STATE_CR0_PE: u16 = 1 << 2;
pub(crate) const WHV_X64_VP_EXECUTION_STATE_EFER_LMA: u16 = 1 << 4;

/// `WHV_X64_VP_EXIT_CONTEXT`（别名 `WHV_VP_EXIT_CONTEXT`）。
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct WHV_VP_EXIT_CONTEXT {
    pub ExecutionState: u16,
    /// 位域：`InstructionLength:4`（低 4 位）、`Cr8:4`。
    pub InstructionLengthAndCr8: u8,
    pub Reserved: u8,
    pub Reserved2: u32,
    pub Cs: WHV_X64_SEGMENT_REGISTER,
    pub Rip: u64,
    pub Rflags: u64,
}

const _: () = assert!(size_of::<WHV_VP_EXIT_CONTEXT>() == 40);
const _: () = assert!(offset_of!(WHV_VP_EXIT_CONTEXT, Cs) == 8);
const _: () = assert!(offset_of!(WHV_VP_EXIT_CONTEXT, Rip) == 24);

// `WHV_MEMORY_ACCESS_INFO`（x64 版，u32）：AccessType:2、GpaUnmapped:1、GvaValid:1。
pub(crate) const WHV_MEMORY_ACCESS_INFO_ACCESS_TYPE_MASK: u32 = 0x3;
pub(crate) const WHvMemoryAccessRead: u32 = 0;
pub(crate) const WHvMemoryAccessWrite: u32 = 1;
pub(crate) const WHvMemoryAccessExecute: u32 = 2;

/// 内存访问退出。只有故障地址和指令字节，没有解码结果。
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct WHV_MEMORY_ACCESS_CONTEXT {
    pub InstructionByteCount: u8,
    pub Reserved: [u8; 3],
    pub InstructionBytes: [u8; 16],
    pub AccessInfo: u32,
    pub Gpa: u64,
    pub Gva: u64,
}

const _: () = assert!(size_of::<WHV_MEMORY_ACCESS_CONTEXT>() == 40);
const _: () = assert!(offset_of!(WHV_MEMORY_ACCESS_CONTEXT, AccessInfo) == 20);
const _: () = assert!(offset_of!(WHV_MEMORY_ACCESS_CONTEXT, Gpa) == 24);

// `WHV_X64_IO_PORT_ACCESS_INFO`（u32）：IsWrite:1、AccessSize:3、StringOp:1、RepPrefix:1。
pub(crate) const WHV_X64_IO_PORT_ACCESS_INFO_IS_WRITE: u32 = 1 << 0;
pub(crate) const WHV_X64_IO_PORT_ACCESS_INFO_ACCESS_SIZE_SHIFT: u32 = 1;
pub(crate) const WHV_X64_IO_PORT_ACCESS_INFO_ACCESS_SIZE_MASK: u32 = 0x7;
pub(crate) const WHV_X64_IO_PORT_ACCESS_INFO_STRING_OP: u32 = 1 << 4;
pub(crate) const WHV_X64_IO_PORT_ACCESS_INFO_REP_PREFIX: u32 = 1 << 5;

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct WHV_X64_IO_PORT_ACCESS_CONTEXT {
    pub InstructionByteCount: u8,
    pub Reserved: [u8; 3],
    pub InstructionBytes: [u8; 16],
    pub AccessInfo: u32,
    pub PortNumber: u16,
    pub Reserved2: [u16; 3],
    pub Rax: u64,
    pub Rcx: u64,
    pub Rsi: u64,
    pub Rdi: u64,
    pub Ds: WHV_X64_SEGMENT_REGISTER,
    pub Es: WHV_X64_SEGMENT_REGISTER,
}

const _: () = assert!(size_of::<WHV_X64_IO_PORT_ACCESS_CONTEXT>() == 96);
const _: () = assert!(offset_of!(WHV_X64_IO_PORT_ACCESS_CONTEXT, PortNumber) == 24);
const _: () = assert!(offset_of!(WHV_X64_IO_PORT_ACCESS_CONTEXT, Rax) == 32);

/// `WHV_X64_MSR_ACCESS_INFO`（u32）的位 0：IsWrite。
pub(crate) const WHV_X64_MSR_ACCESS_INFO_IS_WRITE: u32 = 1 << 0;

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct WHV_X64_MSR_ACCESS_CONTEXT {
    pub AccessInfo: u32,
    pub MsrNumber: u32,
    pub Rax: u64,
    pub Rdx: u64,
}

const _: () = assert!(size_of::<WHV_X64_MSR_ACCESS_CONTEXT>() == 24);

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct WHV_X64_CPUID_ACCESS_CONTEXT {
    pub Rax: u64,
    pub Rcx: u64,
    pub Rdx: u64,
    pub Rbx: u64,
    pub DefaultResultRax: u64,
    pub DefaultResultRcx: u64,
    pub DefaultResultRdx: u64,
    pub DefaultResultRbx: u64,
}

const _: () = assert!(size_of::<WHV_X64_CPUID_ACCESS_CONTEXT>() == 64);

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct WHV_X64_APIC_EOI_CONTEXT {
    pub InterruptVector: u32,
}

const _: () = assert!(size_of::<WHV_X64_APIC_EOI_CONTEXT>() == 4);

/// `WHV_RUN_VP_EXIT_CONTEXT` 里的匿名联合体，只列出用到的成员；`AsUINT64[22]` 把大小撑到 176 字节。
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) union WHV_RUN_VP_EXIT_CONTEXT_u {
    pub MemoryAccess: WHV_MEMORY_ACCESS_CONTEXT,
    pub IoPortAccess: WHV_X64_IO_PORT_ACCESS_CONTEXT,
    pub MsrAccess: WHV_X64_MSR_ACCESS_CONTEXT,
    pub CpuidAccess: WHV_X64_CPUID_ACCESS_CONTEXT,
    pub ApicEoi: WHV_X64_APIC_EOI_CONTEXT,
    pub AsUINT64: [u64; 22],
}

/// 头文件要求 16 字节对齐（联合体里有含 `WHV_UINT128` 的成员），这里没列那些成员，显式标对齐。
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub(crate) struct WHV_RUN_VP_EXIT_CONTEXT {
    pub ExitReason: u32,
    pub Reserved: u32,
    pub VpContext: WHV_VP_EXIT_CONTEXT,
    pub u: WHV_RUN_VP_EXIT_CONTEXT_u,
}

const _: () = assert!(size_of::<WHV_RUN_VP_EXIT_CONTEXT>() == 224);
const _: () = assert!(align_of::<WHV_RUN_VP_EXIT_CONTEXT>() == 16);
const _: () = assert!(offset_of!(WHV_RUN_VP_EXIT_CONTEXT, VpContext) == 8);
const _: () = assert!(offset_of!(WHV_RUN_VP_EXIT_CONTEXT, u) == 48);

impl WHV_RUN_VP_EXIT_CONTEXT {
    pub(crate) const ZERO: WHV_RUN_VP_EXIT_CONTEXT = WHV_RUN_VP_EXIT_CONTEXT {
        ExitReason: 0,
        Reserved: 0,
        VpContext: WHV_VP_EXIT_CONTEXT {
            ExecutionState: 0,
            InstructionLengthAndCr8: 0,
            Reserved: 0,
            Reserved2: 0,
            Cs: WHV_X64_SEGMENT_REGISTER { Base: 0, Limit: 0, Selector: 0, Attributes: 0 },
            Rip: 0,
            Rflags: 0,
        },
        u: WHV_RUN_VP_EXIT_CONTEXT_u { AsUINT64: [0; 22] },
    };
}

// ---- WHvRequestInterrupt ----

// `WHV_INTERRUPT_TYPE`。
pub(crate) const WHvX64InterruptTypeFixed: u64 = 0;
pub(crate) const WHvX64InterruptTypeLowestPriority: u64 = 1;
pub(crate) const WHvX64InterruptTypeNmi: u64 = 4;
pub(crate) const WHvX64InterruptTypeInit: u64 = 5;
pub(crate) const WHvX64InterruptTypeSipi: u64 = 6;
pub(crate) const WHvX64InterruptTypeLocalInt1: u64 = 9;

// `WHV_INTERRUPT_CONTROL` 开头那个 u64 位域：Type:8、DestinationMode:4、TriggerMode:4、
// TargetVtl:8、Reserved:40。
pub(crate) const WHV_INTERRUPT_CONTROL_DESTINATION_MODE_SHIFT: u32 = 8;
pub(crate) const WHvX64InterruptDestinationModePhysical: u64 = 0;
pub(crate) const WHvX64InterruptDestinationModeLogical: u64 = 1;
pub(crate) const WHV_INTERRUPT_CONTROL_TRIGGER_MODE_SHIFT: u32 = 12;
pub(crate) const WHvX64InterruptTriggerModeEdge: u64 = 0;
pub(crate) const WHvX64InterruptTriggerModeLevel: u64 = 1;

/// x64 版的 `WHV_INTERRUPT_CONTROL`，和 arm64 版（32 字节）完全不同。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct WHV_INTERRUPT_CONTROL {
    /// 位域见上面的 `WHV_INTERRUPT_CONTROL_*` 常量。
    pub TypeAndModes: u64,
    /// 目的 APIC ID。
    pub Destination: u32,
    pub Vector: u32,
}

const _: () = assert!(size_of::<WHV_INTERRUPT_CONTROL>() == 16);
