//! Peregrine 的机器模型：客户机内存、设备总线、各种虚拟设备，以及把它们和
//! 虚拟化后端拼成一台虚拟机的 [`machine`]。

pub mod arch;
pub mod bus;
pub mod devices;
pub mod disk;
pub mod display;
pub mod gfxstream;
pub mod irq;
#[cfg(target_arch = "aarch64")]
pub mod machine;
pub mod mem;
pub mod net;
pub mod pci;
pub mod sampler;
pub mod virtio;
pub mod wake;
