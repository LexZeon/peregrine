//! adb 协议的客户端实现。
//!
//! 模拟器要装应用、跑 shell、取日志、传文件，这些都是 adbd 提供的服务。这里直接实现协议，
//! 所以普通用户不需要另外安装 Android SDK 里的 adb，开发者版也能在进程内完成这些操作。
//!
//! 目前不支持需要密钥认证的设备（userdebug / eng 系统镜像默认不要求认证）。

mod conn;
pub mod package;
mod services;
mod zip;

pub use conn::{Adb, AdbStream, AdbWriter, DeviceInfo};
pub use services::{InstallSession, ShellChunk, ShellOutput};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("连接出错：{0}")]
    Io(#[from] std::io::Error),
    #[error("对方不按协议来：{0}")]
    Protocol(String),
    #[error("设备要求密钥认证，目前不支持（user 版系统镜像才会这样）")]
    AuthRequired,
    #[error("设备拒绝了服务 `{0}`")]
    OpenRefused(String),
    #[error("安装失败：{0}")]
    InstallFailed(String),
    #[error("文件传输失败：{0}")]
    Sync(String),
    #[error("安装包有问题：{0}")]
    BadPackage(String),
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests;
