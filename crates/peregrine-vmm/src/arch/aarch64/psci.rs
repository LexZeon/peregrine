//! PSCI / SMCCC 调用号与返回值。
//!
//! 只有在后端不替我们处理 PSCI 时才用得上（Hypervisor.framework）。
//! Windows 的 WHPX 在 hypervisor 内部实现了 PSCI。

pub const PSCI_VERSION: u32 = 0x8400_0000;
pub const CPU_SUSPEND: u32 = 0xc400_0001;
pub const CPU_OFF: u32 = 0x8400_0002;
pub const CPU_ON: u32 = 0xc400_0003;
pub const AFFINITY_INFO: u32 = 0xc400_0004;
pub const MIGRATE_INFO_TYPE: u32 = 0x8400_0006;
pub const SYSTEM_OFF: u32 = 0x8400_0008;
pub const SYSTEM_RESET: u32 = 0x8400_0009;
pub const PSCI_FEATURES: u32 = 0x8400_000a;
pub const SMCCC_VERSION: u32 = 0x8000_0000;

pub const SUCCESS: i64 = 0;
pub const NOT_SUPPORTED: i64 = -1;
pub const INVALID_PARAMETERS: i64 = -2;
pub const ALREADY_ON: i64 = -4;

/// PSCI 1.0
pub const VERSION_1_0: i64 = 0x0001_0000;
/// SMCCC 1.1
pub const SMCCC_1_1: i64 = 0x0001_0001;
/// MIGRATE_INFO_TYPE：不存在需要迁移的可信 OS。
pub const TOS_NOT_PRESENT: i64 = 2;

/// AFFINITY_INFO 的返回值。
pub const AFFINITY_ON: i64 = 0;
pub const AFFINITY_OFF: i64 = 1;

/// `PSCI_FEATURES` 查询的函数是否受支持。
pub fn is_supported(function: u32) -> bool {
    matches!(
        function,
        PSCI_VERSION
            | CPU_SUSPEND
            | CPU_OFF
            | CPU_ON
            | AFFINITY_INFO
            | MIGRATE_INFO_TYPE
            | SYSTEM_OFF
            | SYSTEM_RESET
            | PSCI_FEATURES
            | SMCCC_VERSION
    )
}
