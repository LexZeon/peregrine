//! 安卓镜像处理：把 AOSP 发布的镜像包变成虚拟机能直接启动的东西。
//!
//! - [`bootimg`]：解析 `boot.img` / `init_boot.img` / `vendor_boot.img`，取出内核、
//!   各个 ramdisk、内置的命令行和 bootconfig；
//! - [`bootconfig`]：组装 bootconfig 文本、加尾部，拼出最终的 initrd；
//! - [`cuttlefish`]：给定 Cuttlefish 镜像目录和实例目录，产出一份「启动计划」——
//!   内核、initrd、命令行，以及一块组装好的系统盘。
//!
//! 这里不碰虚拟机本身：产出的东西交给机器模型去用。
//!
//! ```no_run
//! use peregrine_image::cuttlefish::{self, BootParams};
//!
//! # fn main() -> peregrine_image::Result<()> {
//! // 这两个值由机器模型的设备布局决定：系统盘所在总线的 sysfs 路径，和内核控制台。
//! let mut params = BootParams::new("3f000000.pcie", "console=ttyAMA0 earlycon=pl011,mmio32,0x4000000");
//! params.cpus = 4;
//! params.memory_mb = 4096;
//! params.set_bootconfig("androidboot.serialno", "MYDEVICE01");
//!
//! let plan = cuttlefish::plan("images/cuttlefish-arm64", ".peregrine/instances/default", &params)?;
//! // plan.kernel、plan.initrd、plan.cmdline 交给内核加载器；
//! // plan.disk 是组装好的系统盘（Arc<dyn Disk>），作为第一块 virtio-blk 设备挂上去。
//! // 这里不直接写出块设备的构造调用：那边的接口还在变，示例不该跟着它一起坏。
//! println!("系统盘 {} 字节，{} 个分区", plan.disk.size(), plan.partitions.len());
//! # Ok(())
//! # }
//! ```

use std::io;
use std::path::PathBuf;

pub mod bootconfig;
pub mod bootimg;
pub mod cuttlefish;
#[cfg(test)]
mod testutil;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("读取镜像失败: {0}")]
    Read(#[from] io::Error),
    #[error("不是{0}（魔数不对）")]
    BadMagic(&'static str),
    #[error("{kind}的头部是第 {version} 版，只支持第 3、4 版")]
    UnsupportedVersion { kind: &'static str, version: u32 },
    #[error("镜像不完整：{what}应在偏移 {offset} 处占 {size} 字节，但文件只有 {file_len} 字节")]
    Truncated { what: &'static str, offset: u64, size: u64, file_len: u64 },
    #[error("镜像头部不合法：{0}")]
    BadHeader(String),
    #[error("bootconfig: {0}")]
    BootConfig(String),
    #[error("内核命令行有 {0} 字节，超过了内核的上限 {max} 字节", max = cuttlefish::CMDLINE_MAX)]
    CmdlineTooLong(usize),
    #[error("镜像目录里缺少 {}", .0.display())]
    MissingImage(PathBuf),
    #[error("参数无效：{0}")]
    Params(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub(crate) fn io(path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Error {
        let path = path.into();
        move |source| Error::Io { path, source }
    }
}
