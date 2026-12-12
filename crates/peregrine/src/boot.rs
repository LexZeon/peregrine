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
    /// 解压后的安卓系统镜像目录（含 boot.img、super.img 等）；
    /// 默认 ~/.peregrine/images/default（用 peregrine image fetch 下载）
    #[arg(long)]
    image: Option<PathBuf>,
    /// vCPU 个数；默认主机逻辑核的一半（2 到 8 个）
    #[arg(long)]
    cpus: Option<u32>,
    /// 内存，MiB
    #[arg(long, default_value_t = 4096)]
    mem: u64,
    /// 用户数据盘大小，GiB（只在新建实例时生效；稀疏文件，用多少占多少）
    #[arg(long, default_value_t = peregrine_runtime::DEFAULT_DATA_GIB, value_parser = clap::value_parser!(u64).range(4..=4096))]
    data_size: u64,
    /// 屏幕大小，宽x高
    #[arg(long, default_value = "720x1280")]
    size: String,
    /// 屏幕密度（dpi）
    #[arg(long, default_value_t = 320)]
    density: u32,
    /// 屏幕刷新率（Hz）
    #[arg(long, default_value_t = 60)]
    refresh: u32,
    /// 追加或覆盖 bootconfig 参数，形如 键=值；可重复
    #[arg(long = "bootconfig", value_name = "键=值")]
    bootconfig: Vec<String>,
    /// 追加的内核参数
    #[arg(long, default_value = "")]
    cmdline: String,
    /// 不把内核日志打到终端；控制台上也只留错误（完整日志用 peregrine shell dmesg 看），
    /// 虚拟机陷出少得多
    #[arg(long)]
    quiet: bool,
    /// 不给安卓网卡
    #[arg(long)]
    no_net: bool,
    /// 让安卓能通过 10.0.2.2 访问这台电脑 127.0.0.1 上的服务（只在开发调试时用）
    #[arg(long, conflicts_with = "no_net")]
    net_host_loopback: bool,
    /// 保留锁屏（默认开机后自动关掉锁屏）
    #[arg(long)]
    keep_lock_screen: bool,
    /// 允许熄屏（默认保持亮屏）
    #[arg(long)]
    allow_sleep: bool,
    /// 开机后停掉「logcat 写到串口」的服务：空闲时陷出少一个数量级，
    /// 代价是 logs/hvc2-logcat.log 不再更新（日志改用 peregrine shell logcat 取）
    #[arg(long)]
    no_serial_logcat: bool,
    /// 不装「用电脑的输入法」（默认开机后装好并启用它，中文等文字可以直接从电脑上打进安卓）
    #[arg(long)]
    no_input_method: bool,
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
    /// 图形渲染：auto（找得到 gfxstream 的库就用主机 GPU，否则软件渲染）、gfxstream（必须用主机 GPU）、
    /// software（客户机里用 CPU）。库默认和 peregrine 放在一起，也可以用 PEREGRINE_GFXSTREAM_LIB 指定
    #[arg(long, default_value = "auto", value_parser = ["auto", "gfxstream", "software"])]
    gpu: String,
    /// 性能保持：安卓忙时让主机保持高性能状态，不被电源管理降频。auto（Windows 上插着电时开，其他系统不开）、
    /// on（忙就开）、off
    #[arg(long, default_value = "auto", value_parser = ["auto", "on", "off"])]
    host_boost: String,
    /// 安卓的声音往哪去：off（默认：不给声卡，安卓把声音丢掉）、speaker（电脑的默认输出设备）、
    /// silent（有声卡、照常放，但不出声）、wav:<文件>（录成 16 位立体声 WAV）
    #[arg(long, default_value = "off", value_name = "去向", value_parser = peregrine_runtime::AudioMode::parse)]
    audio: peregrine_runtime::AudioMode,
}

fn save_png(frame: &Frame, path: &Path) -> Result<()> {
    if frame.width == 0 || frame.height == 0 {
        // 客户机还没点亮屏幕（或已经关掉了它），没有画面可存。
        return Ok(());
    }
    let bgra: Vec<u8> = frame.pixels.iter().flat_map(|pixel| pixel.to_le_bytes()).collect();
    crate::ctl::save_png(path, frame.width, frame.height, &bgra)
}

pub fn run(args: BootArgs, target: &crate::ctl::Target) -> Result<i32> {
    let (width, height) = args
        .size
        .split_once(['x', 'X'])
        .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
        .context("--size 的格式是 宽x高，例如 720x1280")?;

    let image = match args.image {
        Some(dir) => dir,
        None => peregrine_runtime::paths::default_image_dir().context("找不到主目录，请用 --image 指明镜像目录")?,
    };
    if !image.join("boot.img").is_file() {
        anyhow::bail!(
            "{} 里没有安卓系统镜像。\n先运行 peregrine image fetch 下载（约 1.3 GB），或者用 --image 指向已经解压好的镜像目录。",
            image.display()
        );
    }
    let instance = target.dir()?;
    let mut config = AndroidConfig::new(&image, &instance);
    if let Some(cpus) = args.cpus {
        config.cpus = cpus;
    }
    config.memory_mb = args.mem;
    config.data_gib = args.data_size;
    config.width = width;
    config.height = height;
    config.density = args.density;
    config.refresh_hz = args.refresh;
    config.extra_cmdline = args.cmdline;
    config.network = !args.no_net;
    config.net_host_loopback = args.net_host_loopback;
    config.provision.skip_lock_screen = !args.keep_lock_screen;
    config.provision.stay_awake = !args.allow_sleep;
    config.provision.serial_logcat = !args.no_serial_logcat;
    config.provision.input_method = !args.no_input_method;
    config.gpu = match args.gpu.as_str() {
        "gfxstream" => peregrine_runtime::GpuMode::Gfxstream { library: None },
        "software" => peregrine_runtime::GpuMode::Software,
        _ => peregrine_runtime::GpuMode::Auto,
    };
    config.host_boost = args.host_boost.parse().map_err(anyhow::Error::msg)?;
    config.audio = args.audio;
    for item in &args.bootconfig {
        let (key, value) = item.split_once('=').with_context(|| format!("--bootconfig 的格式是 键=值：{item}"))?;
        config.bootconfig.push((key.to_string(), value.to_string()));
    }
    if !args.quiet {
        config.serial_out = Box::new(std::io::stdout());
        config.kernel_log = true;
    }

    let started = Instant::now();
    let vm = peregrine_runtime::start(config)?;
    if let Some(adb) = vm.adb {
        eprintln!("adb 地址：{adb}（adb connect {adb}）");
    }
    eprintln!("图形渲染：{}", if vm.gpu == "gfxstream" { "主机 GPU（gfxstream）" } else { "软件（客户机 CPU）" });
    eprintln!("控制通道：{}（peregrine --instance {} screenshot / tap / shell …）", vm.control.control, instance.display());
    for log in &vm.logs {
        eprintln!("日志：{}", log.display());
    }

    // Ctrl-C、终端关掉也走正常停机：不然安卓还没落盘的数据就丢了。
    {
        let (machine, adb) = (vm.machine.clone(), vm.adb);
        if let Err(e) = ctrlc::set_handler(move || peregrine_runtime::shutdown(&machine, adb)) {
            log::warn!("没能接管 Ctrl-C（{e}），按 Ctrl-C 会直接断电");
        }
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
    vm.shutdown();
    let _ = std::io::stdout().flush();

    if args.stats {
        let stats = vm.machine.stats();
        let secs = started.elapsed().as_secs_f64();
        let total = stats.total_exits();
        eprintln!("运行 {secs:.2} 秒，共陷出 {total} 次（每秒 {:.0} 次）", total as f64 / secs);
        let handling = stats.handler_nanos.load(std::sync::atomic::Ordering::Relaxed) as f64;
        eprintln!(
            "  VMM 处理陷出共用 {:.2} 秒（平均每次 {:.1} 微秒）",
            handling / 1e9,
            handling / 1e3 / total.max(1) as f64
        );
        let load = |counter: &std::sync::atomic::AtomicU64| counter.load(std::sync::atomic::Ordering::Relaxed);
        eprintln!(
            "  读寄存器 {}，写寄存器 {}，hypercall {}，WFI {}，其它 {}",
            load(&stats.mmio_reads),
            load(&stats.mmio_writes),
            load(&stats.hypercalls),
            load(&stats.wfi),
            load(&stats.other)
        );
        for (addr, write, count) in stats.mmio_profile().into_iter().take(30) {
            eprintln!("  {addr:#012x} {} {count:>9}（每秒 {:.0}）", if write { "写" } else { "读" }, count as f64 / secs);
        }
    }
    Ok(match reason {
        ExitReason::Shutdown | ExitReason::Reset | ExitReason::Stopped => 0,
        ExitReason::Error(message) => {
            eprintln!("虚拟机出错：{message}");
            1
        }
    })
}
