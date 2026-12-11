use std::fs::File;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use peregrine_image::cuttlefish::{self, BootParams};
use peregrine_vmm::arch::aarch64::layout;
use peregrine_vmm::display::Display;
use peregrine_vmm::machine::{Machine, MachineConfig, VirtioConfig};
use peregrine_vmm::virtio::blk::Blk;
use peregrine_vmm::virtio::console::{Console, ConsoleInput};
use peregrine_vmm::virtio::gpu::Gpu;
use peregrine_vmm::virtio::input::{Keyboard, TouchScreen};
use peregrine_vmm::virtio::rng::Rng;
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
/// 灯光服务在 vsock 上监听的端口（官方启动器的默认值）。不告诉它端口它会用 0，绑定失败后中止。
const LIGHTS_VSOCK_PORT: u32 = 6900;

pub struct AndroidConfig {
    /// 解压后的系统镜像目录（里面有 boot.img、super.img 等）。
    pub image_dir: PathBuf,
    /// 这台虚拟机自己的可写数据放哪（用户数据、写时复制层、日志）。不存在会创建。
    pub instance_dir: PathBuf,
    pub cpus: u32,
    pub memory_mb: u64,
    pub width: u32,
    pub height: u32,
    pub density: u32,
    pub refresh_hz: u32,
    /// 内核日志（早期启动和 init 的输出）除了存进日志文件以外还写到哪，比如终端。
    pub serial_out: Box<dyn Write + Send>,
    /// 在主机的哪个地址上提供 adb（端口填 0 让系统挑）；`None` 表示不提供。
    pub adb_listen: Option<SocketAddr>,
    /// 安卓启动完成后自动做的事（关锁屏、保持亮屏……）。需要 adb，`adb_listen` 为 `None` 时不做。
    pub provision: Provision,
    /// 追加或覆盖的 bootconfig 参数。
    pub bootconfig: Vec<(String, String)>,
    /// 追加的内核参数。
    pub extra_cmdline: String,
}

impl AndroidConfig {
    /// 手机形态的默认配置：4 核、4 GiB、720×1280。
    pub fn new(image_dir: impl Into<PathBuf>, instance_dir: impl Into<PathBuf>) -> AndroidConfig {
        AndroidConfig {
            image_dir: image_dir.into(),
            instance_dir: instance_dir.into(),
            cpus: 4,
            memory_mb: 4096,
            width: 720,
            height: 1280,
            density: 320,
            refresh_hz: 60,
            serial_out: Box::new(std::io::sink()),
            adb_listen: Some(SocketAddr::from(([127, 0, 0, 1], 0))),
            provision: Provision::default(),
            bootconfig: Vec::new(),
            extra_cmdline: String::new(),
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
    _run_file: RunFile,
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
    let check = peregrine_hv::check_host();
    if !check.available {
        bail!(
            "这台电脑现在不能运行虚拟机（{}）：{}{}",
            check.backend,
            check.detail,
            check.fix.map(|fix| format!("\n修复方法：{fix}")).unwrap_or_default()
        );
    }
    std::fs::create_dir_all(&config.instance_dir)
        .with_context(|| format!("创建实例目录 {}", config.instance_dir.display()))?;
    let log_dir = config.instance_dir.join("logs");
    std::fs::create_dir_all(&log_dir).with_context(|| format!("创建日志目录 {}", log_dir.display()))?;

    // 系统盘在 PCI 上，first-stage init 靠这个路径找到它的分区。
    let boot_devices = format!("{:x}.pcie", layout::PCI_ECAM_BASE);
    // 内核控制台放在 virtio 控制台（hvc0）上，和官方启动器一样。PL011 只当 earlycon：
    // virtio 控制台是内核模块，加载之前的日志只能走它。不让 PL011 当正式控制台是因为它
    // 每输出一个字符要陷出两次（查状态、写数据），安卓开机时内核日志有几十万字符，
    // 空闲时每秒也有几千，全走它的话九成的陷出都花在打日志上。
    let console = format!("console=hvc0 earlycon=pl011,mmio32,{:#x}", layout::UART_BASE);
    let mut params = BootParams::new(boot_devices, console);
    params.cpus = config.cpus;
    params.memory_mb = config.memory_mb;
    params.display = cuttlefish::Display { width: config.width, height: config.height, density: config.density };
    params.extra_cmdline = config.extra_cmdline.clone();
    params.set_bootconfig("androidboot.vsock_lights_port", LIGHTS_VSOCK_PORT.to_string());
    params.set_bootconfig("androidboot.vsock_lights_cid", GUEST_CID.to_string());
    // Thread 网络服务要求一个大于 0 的节点号（官方用实例序号）。
    params.set_bootconfig("androidboot.openthread_node_id", "1");
    for (key, value) in &config.bootconfig {
        params.set_bootconfig(key.clone(), value.clone());
    }
    let plan = cuttlefish::plan(&config.image_dir, &config.instance_dir, &params)
        .with_context(|| format!("准备系统镜像 {}", config.image_dir.display()))?;
    log::debug!("内核命令行: {}", plan.cmdline);
    log::debug!("bootconfig:\n{}", plan.bootconfig);

    let display = Display::new(config.width, config.height, config.refresh_hz);
    let (touch_device, touch) = TouchScreen::new(config.width, config.height);
    let (keyboard_device, keyboard) = Keyboard::new();
    let (vsock_device, vsock) = Vsock::new(GUEST_CID);

    let mut devices: Vec<(u8, Box<dyn VirtioDevice>)> = vec![
        (SLOT_DISK, Box::new(Blk::new(plan.disk.clone(), "peregrine-system"))),
        (SLOT_GPU, Box::new(Gpu::new(display.clone()))),
        (SLOT_TOUCH, Box::new(touch_device)),
        (SLOT_KEYBOARD, Box::new(keyboard_device)),
        (SLOT_VSOCK, Box::new(vsock_device)),
        (SLOT_RNG, Box::new(Rng::new())),
    ];
    let serial_out = SharedOut(Arc::new(Mutex::new(config.serial_out)));
    let mut logs = Vec::new();
    let mut inputs = Vec::new();
    let (sensors_tap, sensors_rx) = sensors::control_channel();
    let mut sensors_tap = Some(sensors_tap);
    for (index, name) in CONSOLES.iter().enumerate() {
        let out: Box<dyn Write + Send> = if index < LOGGED_CONSOLES {
            let (path, file) = open_log(&log_dir, &format!("hvc{index}-{name}"))?;
            logs.push(path);
            if index == 0 {
                // 内核日志：存文件的同时也给调用方一份。
                Box::new(Tee(file, serial_out.clone()))
            } else {
                Box::new(file)
            }
        } else if index == HVC_SENSORS_CONTROL {
            Box::new(sensors_tap.take().expect("控制通道只有一路"))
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

    let adb = match config.adb_listen {
        Some(listen) => Some(vsock.forward_tcp(listen, ADB_VSOCK_PORT).context("为 adb 监听本地端口")?),
        None => None,
    };
    let touch = Arc::new(Mutex::new(touch));
    let keyboard = Arc::new(keyboard);
    let control = control::serve(control::Targets {
        machine: Arc::downgrade(&machine),
        display: display.clone(),
        touch: touch.clone(),
        keyboard: keyboard.clone(),
        sensors: sensors.clone(),
        adb,
    })
    .context("打开控制通道")?;
    control.write(&config.instance_dir).context("写 run.json")?;
    let run_file = RunFile(config.instance_dir.clone());
    machine.start().context("启动虚拟机")?;
    if let Some(adb) = adb {
        provision::spawn(config.provision, Arc::downgrade(&machine), adb).context("启动开机整备线程")?;
    }

    Ok(AndroidVm { machine, display, touch, keyboard, adb, shell, sensors, logs, control, _run_file: run_file })
}
