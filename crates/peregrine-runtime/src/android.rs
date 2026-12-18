use std::fs::File;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use peregrine_image::cuttlefish::{self, BootParams};
use peregrine_vmm::arch::aarch64::layout;
use peregrine_vmm::display::Display;
use peregrine_vmm::gfxstream;
use peregrine_vmm::machine::{Machine, MachineConfig, VirtioConfig};
use peregrine_vmm::virtio::blk::Blk;
use peregrine_vmm::virtio::console::{Console, ConsoleInput};
use peregrine_vmm::virtio::gpu::{Accel, Gpu};
use peregrine_vmm::virtio::input::{Keyboard, TouchScreen};
use peregrine_vmm::net::{Nat, NatConfig};
use peregrine_vmm::virtio::net::Net;
use peregrine_vmm::virtio::rng::Rng;
use peregrine_vmm::virtio::snd::Sound;
use peregrine_vmm::virtio::vsock::Vsock;
use peregrine_vmm::virtio::VirtioDevice;

use crate::control::{self, RunInfo};
use crate::provision::{self, Provision};
use crate::sensors::{self, Sensors};

/// 安卓里的 adbd 自己监听的 vsock 端口。
/// （官方启动器对外的 6520 是主机上的 TCP 端口，不是客户机里的。）
const ADB_VSOCK_PORT: u32 = 5555;
/// 客户机在 vsock 里的地址。
const GUEST_CID: u64 = 3;

// PCI 槽位。显卡必须在 00:02.0：安卓的 SELinux 策略把这个位置写死了。
// 控制台按槽位从小到大依次成为 hvc0、hvc1……，所以它们必须连着排、顺序不能动。
const SLOT_DISK: u8 = 1;
const SLOT_GPU: u8 = 2;
const SLOT_CONSOLE_FIRST: u8 = 3;
const SLOT_TOUCH: u8 = 23;
const SLOT_KEYBOARD: u8 = 24;
const SLOT_VSOCK: u8 = 25;
const SLOT_RNG: u8 = 26;
/// 三块网卡，按槽位顺序在安卓里依次叫 eth0、eth1、eth2。Cuttlefish 镜像按名字分配用途：
/// eth0 给移动数据（要配合调制解调器模拟器，还没做）、eth1 是受限的有线网、eth2 给 Wi-Fi
/// （安卓在它上面套一层虚拟 Wi-Fi 网卡 wlan0，热点名叫 VirtWifi）。真正通网的是第三块，
/// 前两块没插网线，只是占住名字。
const SLOT_NET_MOBILE: u8 = 27;
const SLOT_NET_ETHERNET: u8 = 28;
const SLOT_NET_WIFI: u8 = 29;
/// 声卡。安卓里是唯一的一块，所以总是 0 号声卡，音频服务就认这个。
const SLOT_SOUND: u8 = 30;
/// 内存气球：只用来把安卓空出来的内存还给电脑（空闲页上报）。
#[cfg(target_os = "macos")]
const SLOT_BALLOON: u8 = 31;

/// 各路控制台，下标就是 hvc 编号，编号和用途照官方启动器的约定（镜像里的硬件服务按编号打开它们）。
///
/// 前三路的输出存成日志。其余是各硬件服务通往「主机侧模拟器」的通道（蓝牙、定位、传感器……）。
/// 传感器那两路由 [`crate::sensors`] 应答；别的模拟器还没有，但设备必须存在：好几个服务打不开
/// 自己那一路就直接中止并被反复拉起，而系统服务会一直等它们，安卓就卡在开机动画上。
/// 没人应答的通道只是让对应功能不可用。
const CONSOLES: [&str; 20] = [
    "kernel",
    "shell",
    "logcat",
    "keymaster",
    "gatekeeper",
    "bluetooth",
    "gnss",
    "location",
    "confirmationui",
    "uwb",
    "oemlock",
    "keymint",
    "nfc",
    "weaver",
    "mcu-control",
    "mcu-uart",
    "ti50",
    "jcardsim",
    "sensors-control",
    "sensors-data",
];
/// 这几路的输出值得留下来看。
const LOGGED_CONSOLES: usize = 3;
const HVC_SENSORS_CONTROL: usize = 18;
const HVC_SENSORS_DATA: usize = 19;
/// 定位服务问位置的那路（`/dev/gnss1`），见 [`crate::location`]。
const HVC_LOCATION: usize = 7;
/// 灯光服务在 vsock 上监听的端口（官方启动器的默认值）。不告诉它端口它会用 0，绑定失败后中止。
const LIGHTS_VSOCK_PORT: u32 = 6900;

pub struct AndroidConfig {
    /// 解压后的系统镜像目录（里面有 boot.img、super.img 等）。
    pub image_dir: PathBuf,
    /// 这台虚拟机自己的可写数据放哪（用户数据、写时复制层、日志）。不存在会创建。
    pub instance_dir: PathBuf,
    pub cpus: u32,
    pub memory_mb: u64,
    /// 用户数据盘（`/data`）多大，GiB。盘是稀疏文件，用多少占多少；只在新建实例（盘还不存在）时起作用，
    /// 已有的实例保持原来的大小。
    pub data_gib: u64,
    pub width: u32,
    pub height: u32,
    pub density: u32,
    pub refresh_hz: u32,
    /// 最后用的是软件渲染时改用这个刷新率。软件渲染时触摸到画面的延迟花在 CPU 画图上，刷新率加倍
    /// 并不更快（Windows ARM64 上 120 Hz 13.3 → 15.6 毫秒），只是出帧加倍、多耗约两成 CPU。
    pub software_refresh_hz: Option<u32>,
    /// 内核日志（早期启动和 init 的输出）除了存进日志文件以外还写到哪，比如终端。
    pub serial_out: Box<dyn Write + Send>,
    /// 把完整的内核日志（包括 init 的每一行）都送到控制台。调试启动问题时打开；
    /// 关着的时候控制台上只有错误，虚拟机陷出少得多。
    pub kernel_log: bool,
    /// 在主机的哪个地址上提供 adb（端口填 0 让系统挑）；`None` 表示不提供。
    pub adb_listen: Option<SocketAddr>,
    /// 让安卓能上网：给它一块网卡，经用户态 NAT 出去（不需要管理员权限，也不改主机的网络设置）。
    /// 安卓里看到的是连着名叫 VirtWifi 的 Wi-Fi。
    pub network: bool,
    /// 让安卓里的程序能通过网关地址 10.0.2.2 访问主机 127.0.0.1 上的服务。
    /// 默认关闭：安卓应用是不可信代码，主机回环上常有只打算给本机用的服务。
    pub net_host_loopback: bool,
    /// 安卓启动完成后自动做的事（关锁屏、保持亮屏……）。需要 adb，`adb_listen` 为 `None` 时不做。
    pub provision: Provision,
    /// 追加或覆盖的 bootconfig 参数。
    pub bootconfig: Vec<(String, String)>,
    /// 追加的内核参数。
    pub extra_cmdline: String,
    /// 安卓的图形怎么渲染。
    pub gpu: GpuMode,
    /// 有窗口要显示画面（播放器）：主机 GPU 渲染时让渲染器准备好直接画到窗口上，
    /// 画面不用每帧从显存读回再由 CPU 拷到窗口。
    pub gpu_window: bool,
    /// 性能保持：虚拟机忙时不让主机的电源管理降频（见 `peregrine_hv::HostBoost`）。
    /// 环境变量 `PEREGRINE_HOST_BOOST`（auto / on / off）优先。
    pub host_boost: peregrine_hv::BoostMode,
    /// 安卓的声音往哪去。环境变量 `PEREGRINE_AUDIO_OUT` 优先。
    pub audio: crate::AudioMode,
}

/// 安卓的图形渲染方式。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum GpuMode {
    /// 找得到 gfxstream 的库就用主机 GPU，找不到或初始化失败就退回软件渲染。
    #[default]
    Auto,
    /// 客户机里用 CPU 渲染（SwiftShader），只需要 2D 显示。兼容性最好，但游戏跑不动。
    Software,
    /// 主机 GPU 渲染：客户机的 Vulkan（以及跑在 Vulkan 上的 GLES）经 virtio-gpu 交给
    /// gfxstream。需要 `libgfxstream_backend`（`library` 为 `None` 时按默认位置找）。
    Gfxstream { library: Option<PathBuf> },
}

/// 默认给安卓几个核：主机逻辑核的一半，至少 2 个、最多 8 个（给主机留一半：界面、
/// 设备线程和用户自己的其它程序都要用）。实测从 4 核加到 8 核，Mac 上开机动画从 2.6 秒
/// 提前到 2.4 秒，Windows ARM64 上桌面从 10.8 秒提前到 9.3 秒。
/// 新实例用户数据盘的默认大小，GiB。大型游戏装好后还要在游戏里下载几十 GB 的资源，8 GiB 远远不够；
/// 盘是稀疏文件，定大一些不占空间。
pub const DEFAULT_DATA_GIB: u64 = 64;

pub fn default_cpus() -> u32 {
    (std::thread::available_parallelism().map_or(2, |n| n.get() as u32) / 2).clamp(2, 8)
}

impl AndroidConfig {
    /// 手机形态的默认配置：[`default_cpus`] 个核、4 GiB、720×1280。
    pub fn new(image_dir: impl Into<PathBuf>, instance_dir: impl Into<PathBuf>) -> AndroidConfig {
        AndroidConfig {
            image_dir: image_dir.into(),
            instance_dir: instance_dir.into(),
            cpus: default_cpus(),
            memory_mb: 4096,
            data_gib: DEFAULT_DATA_GIB,
            width: 720,
            height: 1280,
            density: 320,
            refresh_hz: 60,
            software_refresh_hz: None,
            serial_out: Box::new(std::io::sink()),
            kernel_log: false,
            adb_listen: Some(SocketAddr::from(([127, 0, 0, 1], 0))),
            network: true,
            net_host_loopback: false,
            provision: Provision::default(),
            bootconfig: Vec::new(),
            extra_cmdline: String::new(),
            gpu: GpuMode::Auto,
            gpu_window: false,
            host_boost: peregrine_hv::BoostMode::Auto,
            audio: crate::AudioMode::Off,
        }
    }
}

/// 一台正在运行的安卓虚拟机，以及从主机这边操作它的各个把手。
pub struct AndroidVm {
    pub machine: Arc<Machine>,
    pub display: Display,
    /// 触摸屏。界面和控制通道都会往里注入，所以加了锁。
    pub touch: Arc<Mutex<TouchScreen>>,
    pub keyboard: Arc<Keyboard>,
    /// adb 在主机上的地址：`adb connect` 它，或者用内置的 adb 客户端连。
    pub adb: Option<SocketAddr>,
    /// 往安卓的串口 shell（hvc1）里输入。只有 bootconfig 打开了串口控制台时那头才有人听。
    pub shell: ConsoleInput,
    /// 传感器读数（加速度、陀螺仪、光线……），可以随时改。
    pub sensors: Sensors,
    /// 各路控制台的输出存成的日志文件。
    pub logs: Vec<PathBuf>,
    /// 控制通道的地址和口令；同样的内容写在实例目录的 `run.json` 里，虚拟机销毁时删掉。
    pub control: RunInfo,
    /// 实际用的渲染方式：`"gfxstream"`（主机 GPU）或 `"software"`。
    pub gpu: &'static str,
    /// 性能保持的状态。
    pub boost: Arc<peregrine_hv::HostBoost>,
    /// 声音的去向（`AudioMode::name`）：`"off"`、`"speaker"`……
    pub audio: &'static str,
    /// 录屏（命令行和播放器共用，同一时间只录一段）。
    pub recorder: crate::record::Recorder,
    /// 定位模拟。
    pub gnss: crate::location::Gnss,
    _finish_recording: FinishRecording,
    _run_file: RunFile,
    /// 放在最后：其余的都放掉（run.json 删掉）之后才解开，别人才能再启动这台。
    _lock: crate::instances::Lock,
}

impl AndroidVm {
    /// 停机：先让安卓把数据落盘，再断电。
    pub fn shutdown(&self) {
        crate::shutdown::shutdown(&self.machine, self.adb);
    }
}

/// 虚拟机没了的时候还在录：把文件写完（MP4 不写完结尾就打不开）。
struct FinishRecording(crate::record::Recorder);

impl Drop for FinishRecording {
    fn drop(&mut self) {
        if self.0.status().is_some() {
            if let Err(e) = self.0.stop() {
                log::warn!("关机时收尾录屏失败：{e}");
            }
        }
    }
}

/// 实例目录里的 `run.json`：在就表示这台虚拟机正在运行。
struct RunFile(PathBuf);

impl Drop for RunFile {
    fn drop(&mut self) {
        RunInfo::remove(&self.0);
    }
}

/// 几个写入方共用的一个输出（早期串口和内核控制台先后往同一个地方写）。
#[derive(Clone)]
struct SharedOut(Arc<Mutex<Box<dyn Write + Send>>>);

impl Write for SharedOut {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.lock().unwrap().flush()
    }
}

/// 一份写两处。第二处出错不影响第一处（终端关了日志文件照常记）。
struct Tee<A, B>(A, B);

impl<A: Write, B: Write> Write for Tee<A, B> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write_all(bytes)?;
        let _ = self.1.write_all(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = self.1.flush();
        self.0.flush()
    }
}

fn open_log(dir: &Path, name: &str) -> Result<(PathBuf, File)> {
    let path = dir.join(format!("{name}.log"));
    let file = File::create(&path).with_context(|| format!("创建日志文件 {}", path.display()))?;
    Ok((path, file))
}

/// 组装并启动。返回时虚拟机已经在跑，安卓进到桌面还需要一段时间。
pub fn start(config: AndroidConfig) -> Result<AndroidVm> {
    let boost_mode = match std::env::var("PEREGRINE_HOST_BOOST") {
        Ok(v) => v.parse().map_err(|e: String| anyhow::anyhow!("环境变量 PEREGRINE_HOST_BOOST：{e}"))?,
        Err(_) => config.host_boost,
    };
    // 从开机就开始看：开机是最忙的时候。
    let boost = Arc::new(peregrine_hv::HostBoost::start(boost_mode));
    let check = peregrine_hv::check_host();
    if !check.available {
        bail!(
            "这台电脑现在不能运行虚拟机（{}）：{}{}",
            check.backend,
            check.detail,
            check.fix.map(|fix| format!("\n修复方法：{fix}")).unwrap_or_default()
        );
    }
    // 先占住这台安卓，再碰它的盘：同一个实例开两次会把用户数据写坏。
    let lock = crate::instances::Lock::acquire(&config.instance_dir)?;
    let log_dir = config.instance_dir.join("logs");
    std::fs::create_dir_all(&log_dir).with_context(|| format!("创建日志目录 {}", log_dir.display()))?;

    // 系统盘在 PCI 上，first-stage init 靠这个路径找到它的分区。
    let boot_devices = format!("{:x}.pcie", layout::PCI_ECAM_BASE);
    // 内核控制台放在 virtio 控制台（hvc0）上，和官方启动器一样。PL011 只当 earlycon：
    // virtio 控制台是内核模块，加载之前的日志只能走它。不让 PL011 当正式控制台是因为它
    // 每输出一个字符要陷出两次（查状态、写数据），安卓开机时内核日志有几十万字符，
    // 空闲时每秒也有几千，全走它的话九成的陷出都花在打日志上。
    //
    // 控制台默认只输出「错误」及以上（loglevel=4）：安卓的 init 和 servicemanager 平时就不停地往
    // 内核日志里写（找不到某个硬件服务之类），每一行都要陷出通知一次。被挡在控制台外的日志并没有丢，
    // 仍然在内核的环形缓冲区里，`peregrine shell dmesg` 能看到。
    let level = if config.kernel_log { "" } else { " loglevel=4" };
    // loglevel 要写在 earlycon 前面：内核按顺序处理这些早期参数，earlycon 一注册就把已有的日志
    // 按当时的级别补打一遍。写在后面时那一遍是按默认级别打的，开机最早期 PL011 上多出近千个字符
    // （每个字符陷出两次，Windows 上合计约 35 毫秒）。
    let console = format!("console=hvc0{level} earlycon=pl011,mmio32,{:#x}", layout::UART_BASE);
    let mut params = BootParams::new(boot_devices, console);
    params.cpus = config.cpus;
    params.memory_mb = config.memory_mb;
    params.userdata = cuttlefish::Userdata::Blank { size: config.data_gib << 30 };
    let data_disk = config.instance_dir.join("userdata.img");
    if let Ok(meta) = std::fs::metadata(&data_disk) {
        let have = meta.len() >> 30;
        if meta.len() > 0 && have != config.data_gib {
            log::info!("这个实例的用户数据盘是 {have} GiB（新建时定的），要的 {} GiB 只对新实例生效", config.data_gib);
        }
    }
    params.display = cuttlefish::Display { width: config.width, height: config.height, density: config.density };
    // 不要 swiotlb（DMA 回弹缓冲区）：我们的 virtio 设备都不声明 ACCESS_PLATFORM，驱动直接用客户机
    // 物理地址，用不上它。内核默认在物理 4 GiB 下面分 64 MiB 并清零，Windows 上第一次碰这些页要
    // hypervisor 逐页补映射，PC 采样看到开机最早期 vCPU0 在这里花了 90 毫秒（Mac 上 10 毫秒）。
    // 放在用户附加参数前面，用户要的话还能自己再改。
    params.extra_cmdline = format!("swiotlb=noforce {}", config.extra_cmdline);
    params.set_bootconfig("androidboot.vsock_lights_port", LIGHTS_VSOCK_PORT.to_string());
    params.set_bootconfig("androidboot.vsock_lights_cid", GUEST_CID.to_string());
    // Thread 网络服务要求一个大于 0 的节点号（官方用实例序号）。
    params.set_bootconfig("androidboot.openthread_node_id", "1");
    let renderer = |library: Option<PathBuf>| {
        gfxstream::renderer(&gfxstream::Options {
            library,
            flags: gfxstream::RENDERER_USE_VK
                | if config.gpu_window { gfxstream::RENDERER_VULKAN_NATIVE_SWAPCHAIN } else { 0 },
            width: config.width,
            height: config.height,
        })
    };
    let renderer = match &config.gpu {
        GpuMode::Software => None,
        GpuMode::Gfxstream { library } => Some(
            renderer(library.clone()).map_err(|e| anyhow::anyhow!("主机 GPU 渲染器（gfxstream）初始化失败：{e}"))?,
        ),
        GpuMode::Auto if gfxstream::default_library().is_file() => match renderer(None) {
            Ok(r) => Some(r),
            Err(e) => {
                log::warn!("主机 GPU 渲染器初始化失败，改用软件渲染：{e}");
                None
            }
        },
        GpuMode::Auto => None,
    };
    let accel = match renderer {
        None => None,
        Some(renderer) => {
            log::info!("主机 GPU 渲染：{}", renderer.path.display());
            // 客户机的 GLES 仍用 ANGLE，只是它下面的 Vulkan 从 CPU 实现（pastel）换成 gfxstream 的
            // 编码器（ranchu）：主机只需要 Vulkan，macOS 上没有可用的主机 GLES。
            // 和 Cuttlefish 官方 gfxstream_guest_angle 模式的参数一致。
            params.set_bootconfig("androidboot.hardware.vulkan", "ranchu");
            params.set_bootconfig("androidboot.cpuvulkan.version", "0");
            params.set_bootconfig("androidboot.hardware.gltransport", "virtio-gpu-asg");
            // ANGLE 在分块渲染的显卡（Apple 的就是）上模拟 GL_EXT_multisampled_render_to_texture：隐式的
            // 多重采样颜色图像带「输入附件」用途，又要求延迟分配（无存储）的显存。MoltenVK 不让带输入附件的
            // 图像用无存储显存，于是分配失败，那一遍画的东西全丢（设置页只剩色块、电池图标成了噪点）。
            // 关掉这个模拟，应用改用普通的多重采样再解析。镜像的 init 脚本把它转成
            // debug.angle.feature_overrides_disabled。
            #[cfg(target_os = "macos")]
            params.set_bootconfig(
                "androidboot.hardware.angle_feature_overrides_disabled",
                "enableMultisampledRenderToTexture",
            );
            Some(Accel {
                renderer,
                capsets: vec![gfxstream::CAPSET_GFXSTREAM_VULKAN, gfxstream::CAPSET_GFXSTREAM_COMPOSER],
            })
        }
    };
    let audio = config.audio.clone().with_env_override();
    let has_sound = audio != crate::AudioMode::Off;
    if has_sound {
        // 默认（没有声卡时）音频服务把声音直接丢掉；有了声卡就让它写到 0 号声卡。
        // 麦克风仍然用模拟的（静音），不碰主机的麦克风。
        params.set_bootconfig("androidboot.audio.tinyalsa.ignore_output", "false");
    }
    for (key, value) in &config.bootconfig {
        params.set_bootconfig(key.clone(), value.clone());
    }
    let plan = cuttlefish::plan(&config.image_dir, &config.instance_dir, &params)
        .with_context(|| format!("准备系统镜像 {}", config.image_dir.display()))?;
    log::debug!("内核命令行: {}", plan.cmdline);
    log::debug!("bootconfig:\n{}", plan.bootconfig);

    let refresh_hz = match (&accel, config.software_refresh_hz) {
        (None, Some(hz)) => hz,
        _ => config.refresh_hz,
    };
    let display = Display::new(config.width, config.height, refresh_hz);
    let (touch_device, touch) = TouchScreen::new(config.width, config.height);
    let (keyboard_device, keyboard) = Keyboard::new();
    let (vsock_device, vsock) = Vsock::new(GUEST_CID);

    let gpu = if accel.is_some() { "gfxstream" } else { "software" };
    // 显卡渲染时没人每帧要像素：画面要么由 GPU 直接画到窗口上（播放器），要么根本没人看（命令行），
    // 截图时再从显存读一次。窗口要靠 CPU 画画面的话由界面自己改回来。
    display.set_pixels_on_demand(accel.is_some());
    let mut devices: Vec<(u8, Box<dyn VirtioDevice>)> = vec![
        (SLOT_DISK, Box::new(Blk::new(plan.disk.clone(), "peregrine-system"))),
        (
            SLOT_GPU,
            Box::new(match accel {
                Some(accel) => Gpu::accelerated(display.clone(), accel),
                None => Gpu::new(display.clone()),
            }),
        ),
        (SLOT_TOUCH, Box::new(touch_device)),
        (SLOT_KEYBOARD, Box::new(keyboard_device)),
        (SLOT_VSOCK, Box::new(vsock_device)),
        (SLOT_RNG, Box::new(Rng::new())),
    ];
    // Windows 上没实测过（开发暂停），先不加。
    #[cfg(target_os = "macos")]
    let balloon = {
        let (device, stats) = peregrine_vmm::virtio::balloon::Balloon::new();
        devices.push((SLOT_BALLOON, Box::new(device)));
        Some(stats)
    };
    #[cfg(not(target_os = "macos"))]
    let balloon = None;
    let has_balloon = balloon.is_some();
    if config.network {
        let nat = Nat::new(NatConfig { host_loopback: config.net_host_loopback, ..NatConfig::default() })
            .context("初始化用户态网络")?;
        let mac = nat.config().guest_mac;
        devices.push((SLOT_NET_MOBILE, Box::new(Net::unplugged([0x52, 0x54, 0x00, 0x12, 0x34, 0x50]))));
        devices.push((SLOT_NET_ETHERNET, Box::new(Net::unplugged([0x52, 0x54, 0x00, 0x12, 0x34, 0x51]))));
        devices.push((SLOT_NET_WIFI, Box::new(Net::new(Box::new(nat), mac))));
    }
    let audio_name = audio.name();
    let mut sound_tap = None;
    if audio != crate::AudioMode::Off {
        let out = crate::audio::output(audio).context("启动放音线程")?;
        let sound = Sound::new(out);
        sound_tap = Some(sound.tap());
        devices.push((SLOT_SOUND, Box::new(sound)));
    }
    let serial_out = SharedOut(Arc::new(Mutex::new(config.serial_out)));
    let mut logs = Vec::new();
    let mut inputs = Vec::new();
    let (sensors_tap, sensors_rx) = sensors::control_channel();
    let mut sensors_tap = Some(sensors_tap);
    let (gnss_tap, gnss_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let mut gnss_tap = Some(gnss_tap);
    for (index, name) in CONSOLES.iter().enumerate() {
        let out: Box<dyn Write + Send> = if index < LOGGED_CONSOLES {
            let (path, file) = open_log(&log_dir, &format!("hvc{index}-{name}"))?;
            logs.push(path);
            // 写文件放到后台线程：这些写都发生在 vCPU 处理陷出的时候。
            let sink: Box<dyn Write + Send> = if index == 0 {
                // 内核日志：存文件的同时也给调用方一份。
                Box::new(Tee(file, serial_out.clone()))
            } else {
                Box::new(file)
            };
            Box::new(crate::background_writer::BackgroundWriter::new(&format!("hvc{index}"), sink).context("启动日志线程")?)
        } else if index == HVC_SENSORS_CONTROL {
            Box::new(sensors_tap.take().expect("控制通道只有一路"))
        } else if index == HVC_LOCATION {
            Box::new(ChannelWriter(gnss_tap.take().expect("定位只有一路")))
        } else {
            Box::new(std::io::sink())
        };
        let (device, input) = Console::new(out);
        inputs.push(input);
        devices.push((SLOT_CONSOLE_FIRST + index as u8, Box::new(device)));
    }
    let sensors =
        sensors::spawn(sensors_rx, inputs[HVC_SENSORS_CONTROL].clone(), inputs[HVC_SENSORS_DATA].clone())
            .context("启动传感器线程")?;
    let shell = inputs[1].clone();
    let gnss = crate::location::Gnss::new(Some(&config.instance_dir));
    let location_input = inputs[HVC_LOCATION].clone();
    crate::location::spawn(gnss.clone(), gnss_rx, move |bytes| location_input.send(bytes)).context("启动定位线程")?;

    let machine = Machine::new(MachineConfig {
        cpus: plan.cpus,
        mem_size: plan.memory_mb << 20,
        kernel: plan.kernel,
        initrd: Some(plan.initrd),
        cmdline: plan.cmdline,
        serial_out: Box::new(serial_out),
        virtio: devices.into_iter().map(|(slot, device)| VirtioConfig::pci_at(device, slot)).collect(),
    })
    .context("创建虚拟机")?;
    let machine = Arc::new(machine);
    let weak = Arc::downgrade(&machine);
    boost.set_guest_time(move || weak.upgrade()?.vcpu_runtime());

    let adb = match config.adb_listen {
        Some(listen) => Some(vsock.forward_tcp(listen, ADB_VSOCK_PORT).context("为 adb 监听本地端口")?),
        None => None,
    };
    let touch = Arc::new(Mutex::new(touch));
    let keyboard = Arc::new(keyboard);
    let stage = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let recorder = crate::record::Recorder::new(display.clone(), sound_tap);
    let control = control::serve(control::Targets {
        machine: Arc::downgrade(&machine),
        display: display.clone(),
        touch: touch.clone(),
        keyboard: keyboard.clone(),
        sensors: sensors.clone(),
        adb,
        stage: stage.clone(),
        gpu,
        audio: audio_name,
        boost: boost.clone(),
        balloon,
        recorder: recorder.clone(),
        gnss: gnss.clone(),
    })
    .context("打开控制通道")?;
    control.write(&config.instance_dir).context("写 run.json")?;
    let run_file = RunFile(config.instance_dir.clone());
    if let Some(sampling) = pc_sampling(&log_dir)? {
        machine.sample_pcs(sampling).context("打开 PC 采样")?;
    }
    machine.start().context("启动虚拟机")?;
    if let Some(adb) = adb {
        let mut provision = config.provision;
        provision.connect_wifi &= config.network;
        provision.sound = has_sound;
        provision.balloon = has_balloon;
        provision::spawn(provision, Arc::downgrade(&machine), adb, stage).context("启动开机整备线程")?;
    }

    Ok(AndroidVm {
        machine,
        display,
        touch,
        keyboard,
        adb,
        shell,
        sensors,
        logs,
        control,
        gpu,
        boost,
        audio: audio_name,
        recorder: recorder.clone(),
        gnss,
        _finish_recording: FinishRecording(recorder),
        _run_file: run_file,
        _lock: lock,
    })
}

/// 排查性能用：环境变量 `PEREGRINE_PC_SAMPLE_US` 设成采样间隔（微秒）时，开机后定时采样
/// 各个 vCPU 正在执行的地址，`PEREGRINE_PC_SAMPLE_SECS` 秒后（默认 20）写到
/// `<实例>/logs/pc-samples.bin`，再用 `peregrine pc-report` 看时间花在哪些函数上。
fn pc_sampling(log_dir: &Path) -> Result<Option<peregrine_vmm::sampler::PcSampleConfig>> {
    let env = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok());
    let Some(interval) = env("PEREGRINE_PC_SAMPLE_US").filter(|&us| us > 0) else { return Ok(None) };
    let out = log_dir.join("pc-samples.bin");
    // 上一次留下的结果先删掉，免得 pc-report 读到旧的。
    match std::fs::remove_file(&out) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("删除旧的 {}", out.display())),
    }
    Ok(Some(peregrine_vmm::sampler::PcSampleConfig {
        interval: std::time::Duration::from_micros(interval),
        duration: std::time::Duration::from_secs(env("PEREGRINE_PC_SAMPLE_SECS").unwrap_or(20)),
        out,
    }))
}

/// 控制台的输出端：把客户机写来的字节转给处理线程（处理线程往回答话要用同一路控制台的输入，不能在
/// 设备处理写入的当口直接答）。
struct ChannelWriter(std::sync::mpsc::Sender<Vec<u8>>);

impl Write for ChannelWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let _ = self.0.send(bytes.to_vec());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
