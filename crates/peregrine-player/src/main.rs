//! `peregrine-player`：带窗口的播放器。

mod keys;
mod scale;
mod window;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Parser;
use peregrine_keymap::Profile;
use peregrine_vmm::disk::FileDisk;
use peregrine_vmm::display::{Display, Frame};
use peregrine_vmm::machine::{ExitReason, Machine, MachineConfig, VirtioConfig};
use peregrine_vmm::virtio::blk::Blk;
use peregrine_vmm::virtio::gpu::Gpu;
use peregrine_vmm::virtio::input::{Keyboard, TouchScreen};
use peregrine_vmm::virtio::rng::Rng;
use peregrine_vmm::virtio::VirtioDevice;

use window::{Session, UserEvent};

#[derive(Parser)]
#[command(name = "peregrine-player", version, about = "Peregrine 安卓模拟器播放器")]
struct Args {
    /// 内核镜像
    #[arg(long)]
    kernel: PathBuf,

    /// 初始内存盘
    #[arg(long)]
    initrd: Option<PathBuf>,

    /// 内核命令行
    #[arg(long, default_value = "console=ttyAMA0")]
    cmdline: String,

    /// vCPU 个数（默认：主机逻辑核数，最多 8）
    #[arg(long)]
    cpus: Option<u32>,

    /// 内存大小，单位 MiB
    #[arg(long, default_value_t = 4096)]
    mem: u64,

    /// 磁盘镜像（raw），可重复；路径后加 ",ro" 表示只读
    #[arg(long)]
    disk: Vec<String>,

    /// 屏幕分辨率，例如 1080x2400
    #[arg(long, default_value = "1280x720")]
    size: String,

    /// 屏幕刷新率
    #[arg(long, default_value_t = 60)]
    refresh: u32,

    /// 键位方案（JSON 文件）
    #[arg(long)]
    profile: Option<PathBuf>,

    /// 运行这么多秒后把画面存成 PNG 并退出（自动化测试用）
    #[arg(long, requires = "screenshot")]
    exit_after: Option<u64>,

    /// 截图保存路径，配合 --exit-after
    #[arg(long)]
    screenshot: Option<PathBuf>,

    /// 输出更多日志
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
}

struct Logger;

impl log::Log for Logger {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        eprintln!("[{}] {}", record.level(), record.args());
    }

    fn flush(&self) {}
}

fn parse_size(text: &str) -> Result<(u32, u32)> {
    let parsed = text.split_once(['x', 'X']).and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)));
    match parsed {
        Some((w, h)) if (64..=8192).contains(&w) && (64..=8192).contains(&h) => Ok((w, h)),
        _ => bail!("分辨率 {text:?} 无效，应形如 1080x2400（每边 64–8192）"),
    }
}

fn save_png(frame: &Frame, path: &Path) -> Result<()> {
    if frame.width == 0 {
        bail!("客户机还没有输出任何画面");
    }
    let file = std::fs::File::create(path).with_context(|| format!("创建 {}", path.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    let mut rgb = Vec::with_capacity(frame.pixels.len() * 3);
    for p in &frame.pixels {
        rgb.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, *p as u8]);
    }
    writer.write_image_data(&rgb)?;
    Ok(())
}

fn main() {
    let args = Args::parse();
    let _ = log::set_logger(&Logger);
    log::set_max_level(match args.verbose {
        0 => log::LevelFilter::Warn,
        1 => log::LevelFilter::Info,
        _ => log::LevelFilter::Debug,
    });
    if let Err(e) = run(args) {
        eprintln!("错误: {e:#}");
        std::process::exit(1);
    }
}

fn run(args: Args) -> Result<()> {
    let check = peregrine_hv::check_host();
    if !check.available {
        bail!("{}不可用：{}{}", check.backend, check.detail, check.fix.map(|f| format!("\n修复方法：{f}")).unwrap_or_default());
    }
    let (width, height) = parse_size(&args.size)?;
    let profile = match &args.profile {
        Some(path) => {
            let text = std::fs::read_to_string(path).with_context(|| format!("读取键位方案 {}", path.display()))?;
            let profile = Profile::from_json(&text).with_context(|| format!("解析键位方案 {}", path.display()))?;
            for problem in profile.validate() {
                log::warn!("键位方案: {problem}");
            }
            profile
        }
        // 没有方案时：鼠标左键直接点击画面，键盘原样传给安卓。
        None => Profile {
            name: "默认".into(),
            package: None,
            description: String::new(),
            aspect: width as f32 / height as f32,
            mappings: Vec::new(),
        },
    };

    let kernel = std::fs::read(&args.kernel).with_context(|| format!("读取内核 {}", args.kernel.display()))?;
    let initrd = match &args.initrd {
        Some(path) => Some(std::fs::read(path).with_context(|| format!("读取 initrd {}", path.display()))?),
        None => None,
    };

    let display = Display::new(width, height, args.refresh);
    let (touch_device, touch) = TouchScreen::new(width, height);
    let (keyboard_device, keyboard) = Keyboard::new();
    let mut virtio: Vec<Box<dyn VirtioDevice>> = vec![
        Box::new(Rng::new()),
        Box::new(Gpu::new(display.clone())),
        Box::new(touch_device),
        Box::new(keyboard_device),
    ];
    for (i, spec) in args.disk.iter().enumerate() {
        let (path, read_only) = match spec.strip_suffix(",ro") {
            Some(path) => (path, true),
            None => (spec.as_str(), false),
        };
        let disk = FileDisk::open(path, read_only).with_context(|| format!("打开磁盘 {path}"))?;
        virtio.push(Box::new(Blk::new(Arc::new(disk), &format!("peregrine-disk{i}"))));
    }

    let cpus = args.cpus.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get() as u32).min(8));
    let machine = Arc::new(Machine::new(MachineConfig {
        cpus,
        mem_size: args.mem << 20,
        kernel,
        initrd,
        cmdline: args.cmdline,
        serial_out: Box::new(std::io::stdout()),
        virtio: virtio.into_iter().map(VirtioConfig::mmio).collect(),
    })?);
    machine.start()?;

    // 终端输入转给客户机串口，方便调试。
    let serial = machine.clone();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 256];
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 {
                break;
            }
            serial.serial_input(&buf[..n]);
        }
    });

    let closer = machine.clone();
    let session = Session {
        title: "Peregrine".into(),
        take_focus: args.exit_after.is_none(),
        display: display.clone(),
        touch,
        keyboard,
        profile,
        on_close: Box::new(move || closer.stop()),
    };
    let watcher = machine.clone();
    let exit_after = args.exit_after;
    let result = window::run(session, move |proxy| {
        std::thread::spawn(move || {
            let reason = match exit_after {
                None => watcher.wait(),
                Some(secs) => watcher.wait_timeout(Duration::from_secs(secs)).unwrap_or(ExitReason::Stopped),
            };
            let message = match reason {
                ExitReason::Error(e) => format!("虚拟机出错停机：{e}"),
                _ => String::new(),
            };
            let _ = proxy.send_event(UserEvent::MachineExited(message));
        });
    });
    if let Some(path) = &args.screenshot {
        save_png(&display.snapshot(), path)?;
        eprintln!("截图已保存到 {}", path.display());
    }
    machine.stop();
    result
}
