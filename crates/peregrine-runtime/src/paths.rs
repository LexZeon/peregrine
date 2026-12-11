//! 默认把东西放在哪：系统镜像和各台虚拟机的数据。

use std::path::PathBuf;

/// Peregrine 的数据根目录，和安装脚本的安装目录是同一个：环境变量 `PEREGRINE_HOME`；
/// 没设的话，Windows 上是 `%LOCALAPPDATA%\Peregrine`，其它系统是主目录下的 `.peregrine`。
pub fn home() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = var("PEREGRINE_HOME") {
        return Some(dir);
    }
    if cfg!(windows) {
        if let Some(local) = var("LOCALAPPDATA") {
            return Some(local.join("Peregrine"));
        }
    }
    Some(var("HOME").or_else(|| var("USERPROFILE"))?.join(".peregrine"))
}

/// 默认的系统镜像目录。
pub fn default_image_dir() -> Option<PathBuf> {
    Some(home()?.join("images").join("default"))
}

/// 默认的虚拟机数据目录。
pub fn default_instance_dir() -> Option<PathBuf> {
    Some(home()?.join("instances").join("default"))
}
