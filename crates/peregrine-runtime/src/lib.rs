//! 安卓虚拟机的组装。
//!
//! 命令行（开发者 / agent）和播放器（普通用户）用的是同一台机器，差别只在外面套什么界面，
//! 所以「有哪些设备、插在哪、怎么启动」只在这里写一遍。

#[cfg(target_arch = "aarch64")]
mod android;
#[cfg(target_arch = "aarch64")]
pub mod audio;
#[cfg(target_arch = "aarch64")]
mod background_writer;
pub mod control;
pub mod image_fetch;
pub mod ime;
pub mod instances;
pub mod location;
pub mod paths;
#[cfg(target_arch = "aarch64")]
mod provision;
#[cfg(target_arch = "aarch64")]
pub mod record;
#[cfg(target_arch = "aarch64")]
pub mod sensors;
#[cfg(target_arch = "aarch64")]
mod shutdown;

#[cfg(target_arch = "aarch64")]
pub use android::{default_cpus, start, AndroidConfig, AndroidVm, GpuMode, DEFAULT_DATA_GIB};
#[cfg(target_arch = "aarch64")]
pub use audio::AudioMode;
#[cfg(target_arch = "aarch64")]
pub use provision::Provision;
#[cfg(target_arch = "aarch64")]
pub use sensors::Sensors;
#[cfg(target_arch = "aarch64")]
pub use shutdown::{shutdown, sync_guest};
