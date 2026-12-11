//! `peregrine boot`：不开窗口启动安卓，日志打到终端，可以定时截图。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Args;
use peregrine_runtime::AndroidConfig;
use peregrine_vmm::display::Frame;
use peregrine_vmm::machine::ExitReason;

#[derive(Args)]
pub struct BootArgs {
    /// 解压后的安卓系统镜像目录（含 boot.img、super.img 等）
    #[arg(long)]
    image: PathBuf,
    /// 这台虚拟机的数据目录（用户数据、日志）；不存在会创建
    #[arg(long)]
    instance: PathBuf,
    /// vCPU 个数
    #[arg(long, default_value_t = 4)]
    cpus: u32,
    /// 内存，MiB
    #[arg(long, default_value_t = 4096)]
    mem: u64,
    /// 屏幕大小，宽x高
    #[arg(long, default_value = "720x1280")]
    size: String,
    /// 屏幕密度（dpi）
    #[arg(long, default_value_t = 320)]
    density: u32,
    /// 追加或覆盖 bootconfig 参数，形如 键=值；可重复
    #[arg(long = "bootconfig", value_name = "键=值")]
    bootconfig: Vec<String>,
    /// 追加的内核参数
    #[arg(long, default_value = "")]
    cmdline: String,
    /// 不把内核日志打到终端
    #[arg(long)]
    quiet: bool,
    /// 运行多少秒后自动停止
    #[arg(long)]
    timeout: Option<u64>,
    /// 把屏幕存成 PNG（停止时存一次）
    #[arg(long)]
    screenshot: Option<PathBuf>,
    /// 每隔多少秒覆盖保存一次截图（配合 --screenshot）
    #[arg(long, value_name = "秒")]
    screenshot_every: Option<u64>,
    /// 结束时打印陷出统计
    #[arg(long)]
    stats: bool,
}

fn save_png(frame: &Frame, path: &Path) -> Result<()> {
    if frame.width == 0 || frame.height == 0 {
        // 客户机还没点亮屏幕（或已经关掉了它），没有画面可存。
        return Ok(());
    }
    let file = std::fs::File::create(path).with_context(|| format!("创建 {}", path.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    let mut rgb = Vec::with_capacity(frame.pixels.len() * 3);
    for pixel in &frame.pixels {
        rgb.extend_from_slice(&[(pixel >> 16) as u8, (pixel >> 8) as u8, *pixel as u8]);
    }
    writer.write_image_data(&rgb)?;
    Ok(())
}

pub fn run(args: BootArgs) -> Result<i32> {
    let (width, height) = args
        .size
        .split_once(['x', 'X'])
        .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
        .context("--size 的格式是 宽x高，例如 720x1280")?;

    let mut config = AndroidConfig::new(&args.image, &args.instance);
    config.cpus = args.cpus;
    config.memory_mb = args.mem;
    config.width = width;
    config.height = height;
    config.density = args.density;
    config.extra_cmdline = args.cmdline;
    for item in &args.bootconfig {
        let (key, value) = item.split_once('=').with_context(|| format!("--bootconfig 的格式是 键=值：{item}"))?;
        config.bootconfig.push((key.to_string(), value.to_string()));
    }
    if !args.quiet {
        config.serial_out = Box::new(std::io::stdout());
    }

    let started = Instant::now();
    let vm = peregrine_runtime::start(config)?;
    if let Some(adb) = vm.adb {
        eprintln!("adb 地址：{adb}（adb connect {adb}）");
    }
    for log in &vm.logs {
        eprintln!("日志：{}", log.display());
    }

    let deadline = args.timeout.map(|secs| started + Duration::from_secs(secs));
    let tick = Duration::from_secs(args.screenshot_every.unwrap_or(3600).max(1));
    let reason = loop {
        let wait = match deadline {
            Some(deadline) => deadline.saturating_duration_since(Instant::now()).min(tick),
            None => tick,
        };
        if let Some(reason) = vm.machine.wait_timeout(wait) {
            break reason;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break ExitReason::Stopped;
        }
        if let (Some(path), Some(_)) = (&args.screenshot, args.screenshot_every) {
            save_png(&vm.display.snapshot(), path)?;
        }
    };
    if let Some(path) = &args.screenshot {
        save_png(&vm.display.snapshot(), path)?;
    }
    vm.machine.stop();
    let _ = std::io::stdout().flush();

    if args.stats {
        let stats = vm.machine.stats();
        let secs = started.elapsed().as_secs_f64();
        let total = stats.total_exits();
        eprintln!("运行 {secs:.2} 秒，共陷出 {total} 次（每秒 {:.0} 次）", total as f64 / secs);
    }
    Ok(match reason {
        ExitReason::Shutdown | ExitReason::Reset | ExitReason::Stopped => 0,
        ExitReason::Error(message) => {
            eprintln!("虚拟机出错：{message}");
            1
        }
    })
}
