//! 默认把东西放在哪：系统镜像和各台虚拟机的数据。

use std::path::PathBuf;

/// Peregrine 的数据根目录：环境变量 `PEREGRINE_HOME`，没设就是主目录下的 `.peregrine`。
pub fn home() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("PEREGRINE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let base = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).filter(|v| !v.is_empty())?;
    Some(PathBuf::from(base).join(".peregrine"))
}

/// 默认的系统镜像目录。
pub fn default_image_dir() -> Option<PathBuf> {
    Some(home()?.join("images").join("default"))
}

/// 默认的虚拟机数据目录。
pub fn default_instance_dir() -> Option<PathBuf> {
    Some(home()?.join("instances").join("default"))
}
