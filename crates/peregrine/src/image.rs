//! `peregrine image`：取系统镜像。
//!
//! 下载本身在 `peregrine_runtime::image_fetch`（播放器的启动器也用）。

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use peregrine_runtime::image_fetch::{self, Fetched, Step, VERIFIED_BUILD};
use peregrine_runtime::paths::{check_image, ImageCheck};

#[derive(Subcommand)]
pub enum ImageCommand {
    /// 从 ci.android.com 下载 AOSP 的安卓系统镜像并解压（约 1.3 GB，解压后约 2 GB）
    Fetch {
        /// 构建号（默认是实际启动验证过的那一版）
        #[arg(long, default_value = VERIFIED_BUILD)]
        build: String,
        /// 解压到哪（默认 ~/.peregrine/images/default）
        #[arg(long)]
        dest: Option<PathBuf>,
        /// 目标目录里已经有镜像时也重新下载
        #[arg(long)]
        force: bool,
    },
    /// 打印默认的镜像目录
    Path,
}

/// 启动前确认镜像目录 `image` 里启动要的文件都在，不在就说缺什么、怎么补。
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))] // 只有 boot 用
pub fn ensure_ready(image: &Path) -> Result<()> {
    let fetch = match default_dest() {
        Ok(default) if default == image => "peregrine image fetch".to_string(),
        _ => format!("peregrine image fetch --dest {}", image.display()),
    };
    match check_image(image) {
        ImageCheck::Ready => Ok(()),
        ImageCheck::Absent => bail!(
            "{} 里没有安卓系统镜像。\n先运行 {fetch} 下载（约 1.3 GB），或者用 --image 指向已经解压好的镜像目录。",
            image.display()
        ),
        ImageCheck::Incomplete(missing) => bail!(
            "{} 里的安卓系统镜像不全，缺 {}（可能解压到一半，或者拷漏了）。\n运行 {fetch} 重新下载补齐，或者用 --image 指向完整的镜像目录。",
            image.display(),
            missing.join("、")
        ),
    }
}

fn default_dest() -> Result<PathBuf> {
    peregrine_runtime::paths::default_image_dir().context("找不到主目录，请用 --dest 指明目录")
}

fn fetch(build: &str, dest: &Path, force: bool) -> Result<()> {
    let url = image_fetch::image_url(image_fetch::product()?, build);
    let fetched = image_fetch::fetch(build, dest, force, true, &|step| match step {
        Step::Start => println!("下载 {url}"),
        Step::Unpack => println!("解压到 {}", dest.display()),
        Step::Download { .. } => {}
    })?;
    if fetched == Fetched::AlreadyThere {
        println!("{} 里已经有镜像了（要重新下载请加 --force）", dest.display());
        return Ok(());
    }
    println!("镜像已就绪：{}", dest.display());
    if build != VERIFIED_BUILD {
        println!("注意：实际启动验证过的是构建 {VERIFIED_BUILD}，别的版本可能需要调整启动参数。");
    }
    Ok(())
}

pub fn run(command: ImageCommand) -> Result<i32> {
    match command {
        ImageCommand::Fetch { build, dest, force } => {
            let dest = match dest {
                Some(dest) => dest,
                None => default_dest()?,
            };
            fetch(&build, &dest, force)?;
        }
        ImageCommand::Path => println!("{}", default_dest()?.display()),
    }
    Ok(0)
}
