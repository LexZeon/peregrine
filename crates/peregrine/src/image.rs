//! `peregrine image`：取系统镜像。
//!
//! 镜像是 AOSP 持续集成每天产出的 Cuttlefish 虚拟设备镜像，从 ci.android.com 匿名下载。
//! 下载和解压交给系统自带的 `curl` 和 `unzip` / `tar`（macOS 和 Windows 10 以后都带），
//! 这样断点续传、代理、证书都跟着用户系统的设置走。

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use peregrine_runtime::paths::{check_image, ImageCheck};

/// 实际启动验证过的那一版。换别的版本可能要调 bootconfig（各版本的硬件服务不一样）。
const VERIFIED_BUILD: &str = "17174557";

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

/// 这台电脑要用的镜像：虚拟机和主机同架构。
fn product() -> Result<&'static str> {
    match std::env::consts::ARCH {
        "aarch64" => Ok("aosp_cf_arm64_only_phone"),
        "x86_64" => Ok("aosp_cf_x86_64_only_phone"),
        other => bail!("不支持的主机架构 {other}"),
    }
}

/// 某个构建的镜像包的下载地址（会跳转到带签名的存储地址）。
fn image_url(product: &str, build: &str) -> String {
    format!("https://ci.android.com/builds/submitted/{build}/{product}-userdebug/latest/raw/{product}-img-{build}.zip")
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

fn run_tool(command: &mut Command, what: &str) -> Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let status = command.status().with_context(|| format!("运行 {program} 失败（系统里没有这个命令？）"))?;
    if !status.success() {
        bail!("{what}失败（{program} 退出码 {}）", status.code().map_or("未知".to_string(), |c| c.to_string()));
    }
    Ok(())
}

fn fetch(build: &str, dest: &Path, force: bool) -> Result<()> {
    if !build.bytes().all(|b| b.is_ascii_digit()) || build.is_empty() {
        bail!("构建号应该是一串数字，例如 {VERIFIED_BUILD}");
    }
    // 不全的（解压到一半、拷漏了）照样重新下载，解压时覆盖。
    if check_image(dest) == ImageCheck::Ready && !force {
        println!("{} 里已经有镜像了（要重新下载请加 --force）", dest.display());
        return Ok(());
    }
    let product = product()?;
    let url = image_url(product, build);
    std::fs::create_dir_all(dest).with_context(|| format!("创建 {}", dest.display()))?;
    let zip = dest.join(format!("{product}-img-{build}.zip.part"));

    println!("下载 {url}");
    // -C - 断点续传：下到一半断了，重跑这条命令接着下。
    run_tool(
        Command::new("curl").args(["--fail", "--location", "--retry", "3", "--continue-at", "-", "--output"]).arg(&zip).arg(&url),
        "下载",
    )?;

    println!("解压到 {}", dest.display());
    if cfg!(windows) {
        // Windows 自带的 tar 是 bsdtar，认得 zip。
        run_tool(Command::new("tar").arg("-xf").arg(&zip).arg("-C").arg(dest), "解压")?;
    } else {
        run_tool(Command::new("unzip").arg("-o").arg("-q").arg(&zip).arg("-d").arg(dest), "解压")?;
    }
    let missing = peregrine_runtime::paths::missing_image_files(dest);
    if !missing.is_empty() {
        bail!("解压出来的内容里没有 {}，这个构建的镜像包可能不是预期的格式", missing.join("、"));
    }
    std::fs::remove_file(&zip).ok();
    let note = format!("{{\n  \"product\": \"{product}\",\n  \"build\": \"{build}\",\n  \"source\": \"{url}\"\n}}\n");
    std::fs::write(dest.join("image.json"), note).ok();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_follows_the_ci_layout() {
        assert_eq!(
            image_url("aosp_cf_arm64_only_phone", "17174557"),
            "https://ci.android.com/builds/submitted/17174557/aosp_cf_arm64_only_phone-userdebug/latest/raw/aosp_cf_arm64_only_phone-img-17174557.zip"
        );
    }

    #[test]
    fn build_id_must_be_numeric() {
        let dir = std::env::temp_dir().join(format!("peregrine-image-test-{}", std::process::id()));
        // 构建号会拼进网址，不是数字的一律拒绝，在碰网络和磁盘之前就返回。
        for bad in ["", "latest", "123/../x", "12 34"] {
            assert!(fetch(bad, &dir, false).is_err(), "{bad:?}");
        }
        assert!(!dir.exists());
    }
}
