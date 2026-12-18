//! 播放器的主体：解析参数、组装虚拟机、开窗口。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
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

use winit::event_loop::EventLoop;

use crate::launcher::{self, Choice};
use crate::settings::{self, Settings};
use crate::window::{self, Session, UserEvent};

#[derive(Parser)]
#[command(name = "peregrine-player", version, about = "Peregrine 安卓模拟器播放器")]
struct Args {
    /// 安卓系统镜像目录（默认 ~/.peregrine/images/default）
    #[arg(long)]
    image: Option<PathBuf>,

    /// 哪台安卓：实例名（~/.peregrine/instances 下的）或数据目录的路径。默认 default；
    /// 它已经在运行时换最近用过的、没在运行的那台
    #[arg(long)]
    instance: Option<PathBuf>,

    /// 不显示启动器页面，直接按上次的设置启动
    #[arg(long, conflicts_with = "launcher")]
    quick: bool,

    /// 显示启动器页面（即使设了「下次直接快速启动」）
    #[arg(long)]
    launcher: bool,

    /// 【测试】把启动器页面画成 PNG 后退出，不开窗口
    #[arg(long, hide = true)]
    launcher_png: Option<PathBuf>,

    /// 【测试】连上已经在运行的这台安卓，把「文件」面板画成 PNG 后退出，不开窗口
    #[arg(long, hide = true)]
    files_png: Option<PathBuf>,

    /// vCPU 个数（默认：主机逻辑核数的一半，2 到 8 之间）
    #[arg(long)]
    cpus: Option<u32>,

    /// 内存大小，单位 MiB（默认 4096，或启动器里设的）
    #[arg(long)]
    mem: Option<u64>,

    /// 用户数据盘大小，单位 GiB（只在新建实例时生效；稀疏文件，用多少占多少；默认 64）
    #[arg(long, value_parser = clap::value_parser!(u64).range(4..=4096))]
    data_size: Option<u64>,

    /// 屏幕分辨率，例如 1920x1080（默认按屏幕缩放自动定，或启动器里设的清晰度）
    #[arg(long)]
    size: Option<String>,

    /// 屏幕密度（dpi）；默认按分辨率算，界面大小和 1280×720、240 dpi 时一样
    #[arg(long)]
    density: Option<u32>,

    /// 屏幕刷新率（Hz）；默认用显卡渲染时和主显示器一样（读不到时 60），软件渲染时 60。
    /// 越高触摸到画面越快，动画时也越费电
    #[arg(long)]
    refresh: Option<u32>,

    /// 键位方案（JSON 文件）
    #[arg(long)]
    profile: Option<PathBuf>,

    /// 图形渲染：auto（有 gfxstream 就用电脑的显卡，否则用 CPU）、gfxstream、software
    #[arg(long, value_parser = ["auto", "gfxstream", "software"])]
    gpu: Option<String>,

    /// 用显卡渲染时也让 CPU 把每帧画面拷到窗口上，而不是由显卡直接画（排查显示问题用，会慢一些）
    #[arg(long)]
    copy_frames: bool,

    /// 性能保持：安卓忙时让电脑保持高性能状态。auto（Windows 上插着电时开）、on、off
    #[arg(long, value_parser = ["auto", "on", "off"])]
    host_boost: Option<String>,

    /// 安卓的声音往哪去：speaker（电脑的默认输出设备）、off（不给声卡）、silent（有声卡但不出声）、
    /// wav:<文件>（录成 WAV）。不给时按启动设置里的「声音」，默认 speaker
    #[arg(long, value_name = "去向", value_parser = peregrine_runtime::AudioMode::parse)]
    audio: Option<peregrine_runtime::AudioMode>,

    /// 运行这么多秒后把画面存成 PNG 并退出（自动化测试用）
    #[arg(long, requires = "screenshot")]
    exit_after: Option<u64>,

    /// 截图保存路径，配合 --exit-after
    #[arg(long)]
    screenshot: Option<PathBuf>,

    /// 启动后当作把这个文件拖进了窗口（自动化测试用，可重复）
    #[arg(long, hide = true)]
    drop: Vec<PathBuf>,

    /// 【调试】不启动安卓，直接启动这个 Linux 内核
    #[arg(long, conflicts_with_all = ["image", "instance"])]
    kernel: Option<PathBuf>,

    /// 【调试】配合 --kernel：初始内存盘
    #[arg(long, requires = "kernel")]
    initrd: Option<PathBuf>,

    /// 【调试】配合 --kernel：内核命令行
    #[arg(long, default_value = "console=ttyAMA0", requires = "kernel")]
    cmdline: String,

    /// 【调试】配合 --kernel：磁盘镜像（raw），可重复；路径后加 ",ro" 表示只读
    #[arg(long, requires = "kernel")]
    disk: Vec<String>,

    /// 输出更多日志
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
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
    crate::ui::save_png(&frame.pixels, frame.width as usize, frame.height as usize, path)
}

/// 命令行上给的镜像目录：「再开一台」的新进程也用它。
static IMAGE_ARG: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

/// 再开一个播放器进程，先显示启动器（选另一台或新建一台）。每台安卓各占一个进程：一个出问题不连累别的。
pub fn open_another() {
    let Ok(exe) = std::env::current_exe() else { return };
    let mut command = std::process::Command::new(exe);
    command.arg("--launcher");
    if let Some(Some(image)) = IMAGE_ARG.get() {
        command.arg("--image").arg(image);
    }
    match command.spawn() {
        Ok(child) => log::info!("再开一台：新的播放器进程 {}", child.id()),
        Err(e) => log::warn!("再开一台失败：{e}"),
    }
}

pub fn main() {
    crate::i18n::init();
    let mut args = Args::parse();
    let _ = IMAGE_ARG.set(args.image.clone());
    if args.kernel.is_none() {
        args.instance = match args.instance.take() {
            Some(given) => Some(peregrine_runtime::instances::resolve(&given)),
            None => launcher::pick_instance(),
        };
    }
    let instance = args.instance.clone();
    if let (Some(png), Some(instance)) = (&args.files_png, &instance) {
        crate::logging::init(args.verbose, None);
        let rendered = peregrine_runtime::control::RunInfo::read(instance)
            .map_err(|e| anyhow::anyhow!("这台安卓没在运行（{e}）"))
            .and_then(|run| run.adb.ok_or_else(|| anyhow::anyhow!("这台安卓没开 adb")))
            .and_then(|adb| crate::files_ui::render_png(crate::files::list(adb), png, 2.0));
        if let Err(e) = &rendered {
            eprintln!("{e:#}");
        }
        std::process::exit(rendered.is_err() as i32);
    }
    if let (Some(png), Some(instance)) = (&args.launcher_png, &instance) {
        crate::logging::init(args.verbose, None);
        let image = args.image.clone().or_else(peregrine_runtime::paths::default_image_dir).unwrap_or_default();
        let code = match launcher::render_png(instance, &image, png, 2.0) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{e:#}");
                1
            }
        };
        std::process::exit(code);
    }
    crate::logging::init(args.verbose, instance.as_deref());
    crate::logging::capture_stderr();
    let code = match run(args) {
        Ok(()) => 0,
        Err(e) => {
            let message = format!("{e:#}");
            crate::logging::to_file(&message);
            crate::logging::restore_stderr();
            match crate::logging::file_path() {
                Some(log) => {
                    let log = log.display();
                    crate::notice::fatal(&t!(format!("{message}\n\n日志：{log}"), format!("{message}\n\nLog: {log}")))
                }
                None => crate::notice::fatal(&message),
            }
            1
        }
    };
    peregrine_vmm::gfxstream::exit(code)
}

/// 一台已经在跑的虚拟机，和窗口要用到的那几样东西。
struct Running {
    machine: Arc<Machine>,
    display: Display,
    touch: Arc<Mutex<TouchScreen>>,
    keyboard: Arc<Keyboard>,
    title: String,
    /// 只是为了让它活到窗口关闭（里面有控制通道和 run.json 的清理）。
    _android: Option<peregrine_runtime::AndroidVm>,
}

fn start_android(args: &Args, width: u32, height: u32) -> Result<Running> {
    let image = match &args.image {
        Some(dir) => dir.clone(),
        None => peregrine_runtime::paths::default_image_dir().context("找不到主目录，请用 --image 指明镜像目录")?,
    };
    let instance = match &args.instance {
        Some(dir) => dir.clone(),
        None => {
            peregrine_runtime::paths::default_instance_dir().context("找不到主目录，请用 --instance 指明数据目录")?
        }
    };
    if let Some(why) = crate::launcher::image_problem(&image, false) {
        bail!(why);
    }
    let mut config = peregrine_runtime::AndroidConfig::new(&image, &instance);
    config.cpus = args.cpus.unwrap_or_else(peregrine_runtime::default_cpus);
    config.memory_mb = args.mem.unwrap_or(config.memory_mb);
    config.data_gib = args.data_size.unwrap_or(config.data_gib);
    config.width = width;
    config.height = height;
    config.density = args.density.unwrap_or_else(|| settings::density_for(width.min(height)));
    config.refresh_hz = refresh_hz(args);
    if args.refresh.is_none() {
        config.software_refresh_hz = Some(60);
    }
    // 普通用户用不上串口里的 logcat，省下的陷出留给游戏。
    config.provision.serial_logcat = false;
    config.gpu_window = !args.copy_frames;
    config.host_boost = args.host_boost.as_deref().unwrap_or("auto").parse().map_err(anyhow::Error::msg)?;
    config.audio = args.audio.clone().unwrap_or(peregrine_runtime::AudioMode::Speaker);
    config.gpu = match args.gpu.as_deref().unwrap_or("auto") {
        "gfxstream" => peregrine_runtime::GpuMode::Gfxstream { library: None },
        "software" => peregrine_runtime::GpuMode::Software,
        _ => peregrine_runtime::GpuMode::Auto,
    };
    if args.verbose > 0 {
        config.serial_out = Box::new(std::io::stdout());
        config.kernel_log = true;
    }
    crate::host_watch::start(config.memory_mb);
    let vm = peregrine_runtime::start(config)?;
    if let Some(adb) = vm.adb {
        log::info!("adb 地址：{adb}");
    }
    Ok(Running {
        machine: vm.machine.clone(),
        display: vm.display.clone(),
        touch: vm.touch.clone(),
        keyboard: vm.keyboard.clone(),
        // 多开时靠标题分清是哪一台；只有默认那台时和以前一样。
        title: match instance.file_name().and_then(|n| n.to_str()) {
            Some(name) if name != "default" => format!("Peregrine · {name}"),
            _ => "Peregrine".into(),
        },
        _android: Some(vm),
    })
}

fn start_linux(args: &Args, kernel: &Path, width: u32, height: u32) -> Result<Running> {
    let kernel = std::fs::read(kernel).with_context(|| format!("读取内核 {}", kernel.display()))?;
    let initrd = match &args.initrd {
        Some(path) => Some(std::fs::read(path).with_context(|| format!("读取 initrd {}", path.display()))?),
        None => None,
    };

    let display = Display::new(width, height, refresh_hz(args));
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

    let machine = Arc::new(Machine::new(MachineConfig {
        cpus: args.cpus.unwrap_or_else(peregrine_runtime::default_cpus),
        mem_size: args.mem.unwrap_or(2048) << 20,
        kernel,
        initrd,
        cmdline: args.cmdline.clone(),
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
    Ok(Running {
        machine,
        display,
        touch: Arc::new(Mutex::new(touch)),
        keyboard: Arc::new(keyboard),
        title: "Peregrine（Linux 调试）".into(),
        _android: None,
    })
}

/// 给安卓的刷新率：命令行指定的，否则跟主显示器一样。安卓只在开机时读一次，窗口挪到别的显示器上不跟着变。
fn refresh_hz(args: &Args) -> u32 {
    if let Some(hz) = args.refresh {
        return hz.clamp(1, 480);
    }
    crate::screen::main_display_refresh_hz().map_or(60, |hz| hz.clamp(30, 240))
}

/// 命令行上没给的，用这台安卓的启动设置（`player.json`）补上；该显示启动器页面时先让用户看、改。
/// 用户在启动器里取消时返回 `false`。
fn apply_settings(args: &mut Args, image: &Path, event_loop: &mut EventLoop<UserEvent>) -> Result<bool> {
    let mut instance = args.instance.clone().context("找不到主目录，请用 --instance 指明数据目录")?;
    let shaped = args.size.is_some()
        || args.density.is_some()
        || args.mem.is_some()
        || args.cpus.is_some()
        || args.refresh.is_some()
        || args.gpu.is_some()
        || args.host_boost.is_some()
        || args.data_size.is_some();
    let automated = args.screenshot.is_some() || args.exit_after.is_some() || !args.drop.is_empty();
    let mut settings = Settings::load(&instance);
    let show = args.launcher
        || (!args.quick && !shaped && !automated && (!settings.skip_launcher || crate::screen::shift_held()));
    if show {
        match launcher::run(event_loop, &instance, image) {
            Ok(Choice::Start(chosen)) => {
                if chosen != instance {
                    // 在启动器里换了一台：日志也换到那一台的目录里。
                    crate::logging::switch_file(&chosen);
                    instance = chosen;
                }
                settings = Settings::load(&instance);
            }
            Ok(Choice::Cancel) => return Ok(false),
            Err(e) => log::warn!("启动器页面打不开（{e:#}），按上次的设置直接启动"),
        }
    }
    let resolved = settings.resolve(crate::screen::main_display().as_ref());
    if args.size.is_none() {
        args.size = Some(format!("{}x{}", resolved.width, resolved.height));
        args.density = args.density.or(Some(resolved.density));
    }
    args.mem = args.mem.or(Some(settings.memory_mb));
    args.cpus = args.cpus.or(settings.cpus);
    args.refresh = args.refresh.or(settings.refresh_hz);
    args.gpu = args.gpu.take().or(Some(settings.gpu));
    args.host_boost = args.host_boost.take().or(Some(settings.host_boost));
    if args.audio.is_none() && !settings.sound {
        args.audio = Some(peregrine_runtime::AudioMode::Off);
    }
    args.data_size = args.data_size.or(Some(settings.data_gib));
    args.instance = Some(instance);
    Ok(true)
}

fn run(mut args: Args) -> Result<()> {
    let check = peregrine_hv::check_host();
    if !check.available {
        bail!("{}不可用：{}{}", check.backend, check.detail, check.fix.map(|f| format!("\n修复方法：{f}")).unwrap_or_default());
    }
    let mut builder = EventLoop::<UserEvent>::with_user_event();
    // macOS 的菜单栏换成自己的（中文、⌘Q 先让安卓落盘再退出），见 menu.rs。
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        builder.with_default_menu(false);
    }
    let mut event_loop = builder.build()?;
    crate::menu::install(event_loop.create_proxy());
    let mut instance_dir = None;
    if args.kernel.is_none() {
        let image = match &args.image {
            Some(dir) => dir.clone(),
            None => peregrine_runtime::paths::default_image_dir().context("找不到主目录，请用 --image 指明镜像目录")?,
        };
        if !apply_settings(&mut args, &image, &mut event_loop)? {
            return Ok(());
        }
        instance_dir = args.instance.clone();
    }
    let (width, height) = parse_size(args.size.as_deref().unwrap_or("1280x720"))?;
    let density = args.density.unwrap_or_else(|| settings::density_for(width.min(height)));
    let profile = match &args.profile {
        Some(path) => {
            let text = std::fs::read_to_string(path).with_context(|| format!("读取键位方案 {}", path.display()))?;
            let profile = Profile::from_json(&text).with_context(|| format!("解析键位方案 {}", path.display()))?;
            for problem in profile.validate() {
                log::warn!("键位方案: {problem}");
            }
            profile
        }
        // 没有方案时：鼠标左键直接点击画面，键盘原样传给安卓；之后跟着前台应用换成它的方案。
        None => crate::profiles::empty(t!("默认", "Default"), None, width as f32 / height as f32),
    };

    let running = match &args.kernel {
        Some(kernel) => start_linux(&args, kernel, width, height)?,
        None => start_android(&args, width, height)?,
    };
    let Running { machine, display, touch, keyboard, title, _android } = running;
    log::info!("安卓屏幕 {width}×{height}、{density} dpi，刷新率 {} Hz", display.refresh_hz());

    let closer = machine.clone();
    let adb = _android.as_ref().and_then(|vm| vm.adb);
    let session = Session {
        title,
        take_focus: args.exit_after.is_none(),
        display: display.clone(),
        touch,
        keyboard,
        profile,
        pinned_profile: args.profile.is_some(),
        key_hints: instance_dir.as_deref().is_some_and(|dir| Settings::load(dir).key_hints),
        clipboard: instance_dir.as_deref().is_none_or(|dir| Settings::load(dir).clipboard),
        instance: instance_dir,
        boost: _android.as_ref().map(|vm| vm.boost.clone()),
        gpu_direct: !args.copy_frames && _android.as_ref().is_some_and(|vm| vm.gpu == "gfxstream"),
        // 安卓的界面按 240 dpi 时的大小显示：清晰度高的画面不会把窗口撑大，只是更细。
        ui_scale: if args.kernel.is_some() { 1.0 } else { 240.0 / density as f64 },
        adb,
        dropped: args.drop.clone(),
        recorder: _android.as_ref().map(|vm| vm.recorder.clone()),
        gnss: _android.as_ref().map(|vm| vm.gnss.clone()),
        // 关窗口不是拔电源：先让安卓把数据落盘。
        on_close: Box::new(move || peregrine_runtime::shutdown(&closer, adb)),
    };
    let watcher = machine.clone();
    let exit_after = args.exit_after;
    let result = window::run(&mut event_loop, session, move |proxy| {
        std::thread::spawn(move || {
            let reason = match exit_after {
                None => watcher.wait(),
                Some(secs) => watcher.wait_timeout(Duration::from_secs(secs)).unwrap_or(ExitReason::Stopped),
            };
            let message = match reason {
                ExitReason::Error(e) => t!(format!("虚拟机出错停机：{e}"), format!("The virtual machine stopped on an error: {e}")),
                _ => String::new(),
            };
            let _ = proxy.send_event(UserEvent::MachineExited(message));
        });
    });
    if let Some(path) = &args.screenshot {
        save_png(&display.snapshot(), path)?;
        eprintln!("截图已保存到 {}", path.display());
    }
    peregrine_runtime::shutdown(&machine, adb);
    result
}
