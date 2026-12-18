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

/// 镜像目录齐不齐，见 [`check_image`]。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageCheck {
    Ready,
    /// 一个必须的文件都没有：还没下载，或者目录指错了。
    Absent,
    /// 有一部分，缺这些（解压到一半、拷漏了）。
    Incomplete(Vec<&'static str>),
}

/// 镜像目录 `image_dir` 里启动必须要的文件齐不齐（只看在不在，很快）。
///
/// 启动前（启动器、`boot`、`image fetch`）都用它判断，和真正启动时要的是同一套文件：
/// 原来只看 `boot.img`，解压到一半、拷漏了 `super.img` 的目录也被当成齐的，点了启动才报错。
pub fn check_image(image_dir: &std::path::Path) -> ImageCheck {
    let missing = peregrine_image::cuttlefish::missing_files(image_dir);
    if missing.is_empty() {
        ImageCheck::Ready
    } else if missing.len() == peregrine_image::cuttlefish::required_files().count() {
        ImageCheck::Absent
    } else {
        ImageCheck::Incomplete(missing)
    }
}

/// 镜像目录 `image_dir` 里缺了哪些启动必须要的文件。
pub fn missing_image_files(image_dir: &std::path::Path) -> Vec<&'static str> {
    peregrine_image::cuttlefish::missing_files(image_dir)
}
