//! 下载安卓系统镜像：命令行的 `peregrine image fetch` 和播放器启动器的「下载系统镜像」共用。
//!
//! 镜像是 AOSP 持续集成每天产出的 Cuttlefish 虚拟设备镜像，从 ci.android.com 匿名下载。
//! 下载和解压交给系统自带的 `curl` 和 `unzip` / `tar`（macOS 和 Windows 10 以后都带），
//! 这样断点续传、代理、证书都跟着用户系统的设置走。

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::paths::{check_image, missing_image_files, ImageCheck};

/// 实际启动验证过的那一版。换别的版本可能要调 bootconfig（各版本的硬件服务不一样）。
pub const VERIFIED_BUILD: &str = "17174557";

/// 这台电脑要用的镜像：虚拟机和主机同架构。
pub fn product() -> Result<&'static str> {
    match std::env::consts::ARCH {
        "aarch64" => Ok("aosp_cf_arm64_only_phone"),
        "x86_64" => Ok("aosp_cf_x86_64_only_phone"),
        other => bail!("不支持的主机架构 {other}"),
    }
}

/// 某个构建的镜像包的下载地址（会跳转到带签名的存储地址）。
pub fn image_url(product: &str, build: &str) -> String {
    format!("https://ci.android.com/builds/submitted/{build}/{product}-userdebug/latest/raw/{product}-img-{build}.zip")
}

/// 下到哪一步了。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    /// 开始下载（命令行打印网址用）。
    Start,
    /// 已经下了多少字节；`total` 是整个包多大（问不到时 `None`）。
    Download { done: u64, total: Option<u64> },
    Unpack,
}

/// 结果：本来就有，还是这次下好的。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fetched {
    AlreadyThere,
    Done,
}

/// 下载构建 `build` 的镜像并解压到 `dest`。`meter`：让 curl 在终端画它自己的进度条（命令行用；
/// 播放器里关掉，不然进度条刷进日志）。`step` 在调用线程上被调用，下载时约每 250 毫秒一次。
pub fn fetch(build: &str, dest: &Path, force: bool, meter: bool, step: &dyn Fn(Step)) -> Result<Fetched> {
    if !build.bytes().all(|b| b.is_ascii_digit()) || build.is_empty() {
        bail!("构建号应该是一串数字，例如 {VERIFIED_BUILD}");
    }
    // 不全的（解压到一半、拷漏了）照样重新下载，解压时覆盖。
    if check_image(dest) == ImageCheck::Ready && !force {
        return Ok(Fetched::AlreadyThere);
    }
    let product = product()?;
    let url = image_url(product, build);
    std::fs::create_dir_all(dest).with_context(|| format!("创建 {}", dest.display()))?;
    let zip = dest.join(format!("{product}-img-{build}.zip.part"));

    step(Step::Start);
    let total = if meter { None } else { total_size(&url) };
    // --continue-at -：断点续传，下到一半断了再来一次接着下。
    let mut curl = Command::new("curl");
    curl.args(["--fail", "--location", "--retry", "3", "--continue-at", "-", "--output"]).arg(&zip).arg(&url);
    if !meter {
        curl.args(["--silent", "--show-error"]).stdout(Stdio::null());
    }
    let mut child = curl.spawn().context("运行 curl 失败（系统里没有这个命令？）")?;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let done = std::fs::metadata(&zip).map_or(0, |m| m.len());
        step(Step::Download { done, total });
        std::thread::sleep(Duration::from_millis(250));
    };
    if !status.success() {
        bail!("下载失败（curl 退出码 {}）。再来一次会接着下", status.code().map_or("未知".to_string(), |c| c.to_string()));
    }

    step(Step::Unpack);
    let mut unpack = if cfg!(windows) {
        // Windows 自带的 tar 是 bsdtar，认得 zip。
        let mut c = Command::new("tar");
        c.arg("-xf").arg(&zip).arg("-C").arg(dest);
        c
    } else {
        let mut c = Command::new("unzip");
        c.arg("-o").arg("-q").arg(&zip).arg("-d").arg(dest);
        c
    };
    let status = unpack.status().context("运行解压程序失败")?;
    if !status.success() {
        bail!("解压失败（退出码 {}）", status.code().map_or("未知".to_string(), |c| c.to_string()));
    }
    let missing = missing_image_files(dest);
    if !missing.is_empty() {
        bail!("解压出来的内容里没有 {}，这个构建的镜像包可能不是预期的格式", missing.join("、"));
    }
    std::fs::remove_file(&zip).ok();
    let note = format!("{{\n  \"product\": \"{product}\",\n  \"build\": \"{build}\",\n  \"source\": \"{url}\"\n}}\n");
    std::fs::write(dest.join("image.json"), note).ok();
    Ok(Fetched::Done)
}

/// 整个包多大。ci.android.com 不认 HEAD（回 404），所以只要第一个字节，从 Content-Range 里读总长。
fn total_size(url: &str) -> Option<u64> {
    let out = Command::new("curl")
        .args(["--silent", "--location", "--max-time", "20", "--range", "0-0", "--dump-header", "-", "--output"])
        .arg(if cfg!(windows) { "NUL" } else { "/dev/null" })
        .arg(url)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    parse_total(&String::from_utf8_lossy(&out.stdout))
}

/// 从（可能好几段跳转的）响应头里找最后一个 `Content-Range: bytes 0-0/总长`。
fn parse_total(headers: &str) -> Option<u64> {
    headers
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim().eq_ignore_ascii_case("content-range").then(|| value.trim().rsplit_once('/')?.1.parse().ok())?
        })
        .next_back()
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
            assert!(fetch(bad, &dir, false, false, &|_| {}).is_err(), "{bad:?}");
        }
        assert!(!dir.exists());
    }

    #[test]
    fn total_comes_from_the_last_content_range() {
        let headers = "HTTP/2 307\r\ncontent-length: 750\r\nlocation: https://x\r\n\r\nHTTP/2 206\r\n\
                       Content-Range: bytes 0-0/1314229765\r\ncontent-length: 1\r\n\r\n";
        assert_eq!(parse_total(headers), Some(1314229765));
        assert_eq!(parse_total("HTTP/2 404\r\ncontent-length: 255\r\n"), None);
        assert_eq!(parse_total("content-range: bytes 0-0/*\r\n"), None);
    }
}
