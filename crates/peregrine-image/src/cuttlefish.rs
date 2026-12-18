//! Cuttlefish 镜像包 → 启动计划。
//!
//! 官方的流程是 `launch_cvd` 把镜像组装成盘、由 u-boot 从 `boot` 分区加载内核；我们直接
//! 启动内核，所以引导程序的那部分工作要在宿主这边做掉：
//! - 内核取自 `boot.img`，initrd 由 `vendor_boot.img` 和 `init_boot.img` 里的两个
//!   ramdisk 拼成，末尾接 bootconfig；
//! - 内核命令行 = `vendor_boot.img` 自带的那串 + 调用方给的控制台参数；
//! - bootconfig = `vendor_boot.img` 自带的 + 引导程序和 launcher 本来会加的那些
//!   `androidboot.*`（默认值见 [`default_bootconfig`]，都可以覆盖）；
//! - 各个镜像拼成一块 GPT 盘，分区名与官方一致——first-stage init 是按名字找分区的。
//!
//! 镜像目录只读不写。所有可变的东西（`super` 的写时复制层、`userdata` 等）都在实例目录里。

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use peregrine_vmm::disk::{self, CompositeDisk, CowDisk, CowOptions, Disk, FileDisk, Guid, Partition, PartitionInfo};

use crate::bootconfig::{self, BootConfig};
use crate::bootimg::{BootImage, KernelFormat, VendorBootImage};
use crate::{Error, Result};

/// arm64 内核的 `COMMAND_LINE_SIZE` 是 2048，含结尾的 NUL。
pub const CMDLINE_MAX: usize = 2047;

/// 用来派生系统盘和各分区 GUID 的标签（见 [`CompositeDisk::new`]）。
const DISK_LABEL: &str = "peregrine/cuttlefish/os";

/// 有 A/B 两个槽位的分区：(分区名, 镜像文件, 是否必须有)。官方的 `_a` 和 `_b` 指向同一个
/// 文件，这里也一样。
const SLOTTED: &[(&str, &str, bool)] = &[
    ("boot", "boot.img", true),
    ("init_boot", "init_boot.img", false),
    ("vendor_boot", "vendor_boot.img", true),
    ("vbmeta", "vbmeta.img", true),
    ("vbmeta_system", "vbmeta_system.img", false),
    ("vbmeta_system_dlkm", "vbmeta_system_dlkm.img", false),
    ("vbmeta_vendor_dlkm", "vbmeta_vendor_dlkm.img", false),
    ("pvmfw", "pvmfw.img", false),
];

/// 屏幕参数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Display {
    pub width: u32,
    pub height: u32,
    /// 像素密度（dpi），对应 `androidboot.lcd_density`。
    pub density: u32,
}

/// `userdata` 分区的来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Userdata {
    /// 实例目录里一块全零的盘（稀疏文件，不存在时按 `size` 创建），第一次启动时由安卓
    /// 自己格式化。默认用这个：fstab 里 `/data` 带 `formattable`，官方 launcher 默认也是
    /// 给一块全零的盘；镜像包里的 `fastboot-info.txt` 对 `userdata` 同样只有擦除、没有刷写。
    Blank { size: u64 },
    /// 以镜像包里的 `userdata.img`（一个空的 f2fs）为底，上面套写时复制层。
    /// 备用：调研认为两种做法都行，但哪一种都还没有实际启动验证过。
    Packaged,
}

/// 调用方（机器模型）决定的那些参数。
#[derive(Clone, Debug)]
pub struct BootParams {
    /// vCPU 个数。客户机从设备树里数 CPU，bootconfig 里没有对应的项；这里只是原样带进
    /// 计划，让机器模型和镜像用同一份配置。
    pub cpus: u32,
    /// 内存，MiB。除了给机器模型用，还决定 `androidboot.ddr_size`。
    pub memory_mb: u64,
    /// 宽高由 virtio-gpu 和触摸屏设备报给客户机，密度走 bootconfig。
    pub display: Display,
    /// `androidboot.boot_devices`：系统盘所在总线在 sysfs 里的路径，由机器的设备布局
    /// 决定（例如 ECAM 在 0x3f000000 的 PCI 主桥是 `3f000000.pcie`）。写错的话
    /// `/dev/block/by-name/` 不会生成，first-stage init 找不到 `super`。
    pub boot_devices: String,
    /// 内核控制台参数，原样接在命令行后面，例如
    /// `console=ttyAMA0 earlycon=pl011,mmio32,0x4000000`。
    pub console: String,
    /// 其它要追加的内核参数。
    pub extra_cmdline: String,
    /// `androidboot.serialno`，也是 adb 里看到的设备序列号。
    pub serial: String,
    pub userdata: Userdata,
    /// `metadata` 分区的大小（首次创建时用）。
    pub metadata_size: u64,
    /// `misc` 分区的大小（首次创建时用）。
    pub misc_size: u64,
    /// 排在最后的空白可写分区：(分区名, 大小)，放在实例目录的 `<分区名>.img`。默认只有 `frp`。
    pub extra_partitions: Vec<(String, u64)>,
    /// 对 bootconfig 的改动，在默认值之后依次应用：`Some` 是设置或替换，`None` 是删除。
    pub bootconfig: Vec<(String, Option<String>)>,
}

impl BootParams {
    /// 两个没有合理默认值的参数必须给；其余取官方 phone 配置的默认值
    /// （4 核、4096 MiB、720×1280 @ 320 dpi、8 GiB 的空白 userdata）。
    pub fn new(boot_devices: impl Into<String>, console: impl Into<String>) -> BootParams {
        BootParams {
            cpus: 4,
            memory_mb: 4096,
            display: Display { width: 720, height: 1280, density: 320 },
            boot_devices: boot_devices.into(),
            console: console.into(),
            extra_cmdline: String::new(),
            serial: "PEREGRINE0001".into(),
            userdata: Userdata::Blank { size: 8 << 30 },
            metadata_size: 64 << 20,
            misc_size: 1 << 20,
            // frp（恢复出厂设置保护）：安卓的系统服务启动时要读写这个分区，
            // 没有它「持久数据块」服务初始化超时，system_server 每十秒崩溃重启一次。
            extra_partitions: vec![("frp".into(), 1 << 20)],
            bootconfig: Vec::new(),
        }
    }

    /// 设置（或替换）一个 bootconfig 参数。
    pub fn set_bootconfig(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut BootParams {
        self.bootconfig.push((key.into(), Some(value.into())));
        self
    }

    /// 去掉一个默认的（或镜像自带的）bootconfig 参数。
    pub fn remove_bootconfig(&mut self, key: impl Into<String>) -> &mut BootParams {
        self.bootconfig.push((key.into(), None));
        self
    }
}

/// 启动一台 Cuttlefish 所需的全部东西。
pub struct BootPlan {
    /// 内核，`boot.img` 里原样的字节；封装格式见 `kernel_format`。
    pub kernel: Vec<u8>,
    pub kernel_format: KernelFormat,
    /// `vendor ramdisk ‖ 通用 ramdisk ‖ bootconfig ‖ 尾部`，可以直接交给内核。
    pub initrd: Vec<u8>,
    pub cmdline: String,
    /// initrd 末尾那份 bootconfig 的文本（已包含在 `initrd` 里，这里只是方便查看）。
    pub bootconfig: String,
    /// 系统盘：带 GPT 的组合盘，应当作为第一块 virtio-blk 设备。
    pub disk: Arc<dyn Disk>,
    pub disk_guid: Guid,
    pub partitions: Vec<PartitionInfo>,
    pub cpus: u32,
    pub memory_mb: u64,
    pub display: Display,
}

/// 无宿主后端、客户机内软件渲染（SwiftShader）时的默认 bootconfig。
///
/// 前四项是 u-boot 和 AVB 流程本来会加的，其余来自官方 launcher 的
/// `bootconfig_args.cpp` 和 crosvm 的图形配置；逐项的依据见
/// `docs/research/android-cuttlefish-boot.md` 第 2(d) 节。
pub fn default_bootconfig(params: &BootParams) -> BootConfig {
    let mut config = BootConfig::new();
    // 官方 launcher 报给客户机的 DDR 大小比实际内存多两成。
    let ddr_size = format!("{}MB", params.memory_mb * 6 / 5);
    let density = params.display.density.to_string();
    let entries: &[(&str, &str)] = &[
        ("androidboot.slot_suffix", "_a"),
        // 让 first-stage init 切到 /first_stage_ramdisk（fstab 在那里面）。
        ("androidboot.force_normal_boot", "1"),
        // orange = 设备已解锁：AVB 校验出错（包括没有 vbmeta 摘要）时照常启动。
        ("androidboot.verifiedbootstate", "orange"),
        ("androidboot.boot_devices", &params.boot_devices),
        ("androidboot.fstab_suffix", "cf.f2fs.hctr2"),
        ("androidboot.serialno", &params.serial),
        ("androidboot.ddr_size", &ddr_size),
        ("androidboot.lcd_density", &density),
        ("androidboot.setupwizard_mode", "DISABLED"),
        ("androidboot.enable_bootanimation", "1"),
        ("androidboot.serialconsole", "0"),
        ("androidboot.hw_timeout_multiplier", "3"),
        // 设备拓扑和官方的不一样，sepolicy 里的标签对不上，先不强制。
        ("androidboot.selinux", "permissive"),
        ("androidboot.enable_confirmationui", "0"),
        ("androidboot.audio.tinyalsa.ignore_output", "true"),
        ("androidboot.audio.tinyalsa.simulate_input", "true"),
        ("androidboot.wifi_impl", "virt_wifi"),
        ("androidboot.wifi_mac_prefix", "5554"),
        ("androidboot.cuttlefish_service_bluetooth_checker", "false"),
        // 没有宿主侧的 secure_env：密钥相关的 HAL 全部选客户机内的软件实现。
        // （调研的推断：/data 用了 metadata 加密，这几项不对的话它挂不上。）
        (
            "androidboot.vendor.apex.com.android.hardware.keymint",
            "com.android.hardware.keymint.rust_nonsecure",
        ),
        (
            "androidboot.vendor.apex.com.android.hardware.gatekeeper",
            "com.android.hardware.gatekeeper.nonsecure",
        ),
        (
            "androidboot.vendor.apex.com.android.hardware.secure_element",
            "com.android.hardware.secure_element",
        ),
        ("androidboot.vendor.apex.com.android.hardware.strongbox", "none"),
        ("androidboot.vendor.apex.com.android.hardware.weaver", "none"),
        // 图形：客户机内 SwiftShader，只需要 virtio-gpu 2D。
        (
            "androidboot.vendor.apex.com.android.hardware.graphics.composer",
            "com.android.hardware.graphics.composer.ranchu",
        ),
        // 「pastel」是 SwiftShader 的 Vulkan 实现在镜像里的名字。
        ("androidboot.vendor.apex.com.google.cf.vulkan", "com.google.cf.vulkan.pastel"),
        // 镜像里摄像头 HAL 有三个变体，不选一个的话 apexd 一启动就中止、整机重启。
        (
            "androidboot.vendor.apex.com.google.emulated.camera.provider.hal",
            "com.google.emulated.camera.provider.hal",
        ),
        ("androidboot.cpuvulkan.version", "4206592"),
        ("androidboot.hardware.gralloc", "minigbm"),
        ("androidboot.hardware.hwcomposer", "ranchu"),
        ("androidboot.hardware.hwcomposer.display_finder_mode", "drm"),
        ("androidboot.hardware.hwcomposer.display_framebuffer_format", "rgba"),
        ("androidboot.hardware.egl", "angle"),
        ("androidboot.hardware.vulkan", "pastel"),
        ("androidboot.opengles.version", "196609"),
    ];
    for &(key, value) in entries {
        config.set(key, value);
    }
    config
}

/// 按 `image_dir` 里的镜像和 `instance_dir` 里的实例数据做出启动计划。
///
/// 实例目录不存在会被创建；里面的文件（`super.cow`、`userdata.img`、`metadata.img`、
/// `misc.img`）不存在就新建，存在就接着用。同一个实例目录同一时间只能给一台虚拟机用。
pub fn plan(image_dir: impl AsRef<Path>, instance_dir: impl AsRef<Path>, params: &BootParams) -> Result<BootPlan> {
    let (images, instance) = (image_dir.as_ref(), instance_dir.as_ref());
    check_params(params)?;

    let boot = BootImage::open(require(images, "boot.img")?)?;
    if boot.kernel.is_empty() {
        return Err(Error::BadHeader("boot.img 里没有内核".into()));
    }
    let vendor = VendorBootImage::open(require(images, "vendor_boot.img")?)?;
    // Android 13 起通用 ramdisk 在 init_boot.img 里；更早的 GKI 镜像放在 boot.img 里。
    let init_boot = images.join("init_boot.img");
    let generic_ramdisk =
        if init_boot.exists() { BootImage::open(&init_boot)?.ramdisk } else { boot.ramdisk.clone() };
    if generic_ramdisk.is_empty() {
        return Err(Error::BadHeader("init_boot.img 和 boot.img 里都没有通用 ramdisk".into()));
    }

    // 镜像自带的参数在前，默认值和调用方的改动依次合并进去。必须合并而不是拼接：
    // 同一个键出现两次，内核会拒绝整份 bootconfig。
    let builtin = std::str::from_utf8(&vendor.bootconfig)
        .map_err(|_| Error::BootConfig("vendor_boot.img 自带的 bootconfig 不是 UTF-8 文本".into()))?;
    let mut config = BootConfig::parse(builtin)?;
    for (key, value) in default_bootconfig(params).iter() {
        config.set(key, value);
    }
    for (key, value) in &params.bootconfig {
        match value {
            Some(value) => {
                config.set(key.as_str(), value.as_str());
            }
            None => {
                config.remove(key);
            }
        }
    }
    let bootconfig = config.render()?;
    let initrd = bootconfig::build_initrd(&vendor.ramdisk, &generic_ramdisk, &bootconfig)?;

    let mut cmdline = String::new();
    let pieces = [&vendor.cmdline, &boot.cmdline, &params.console, &params.extra_cmdline];
    for word in pieces.iter().flat_map(|piece| piece.split_ascii_whitespace()) {
        if !cmdline.is_empty() {
            cmdline.push(' ');
        }
        cmdline.push_str(word);
    }
    // 没有这个词内核不会去 initrd 末尾找 bootconfig，安卓就什么参数都拿不到。
    if !cmdline.split(' ').any(|word| word == "bootconfig") {
        cmdline.push_str(" bootconfig");
    }
    if cmdline.len() > CMDLINE_MAX {
        return Err(Error::CmdlineTooLong(cmdline.len()));
    }

    let composite = assemble_disk(images, instance, params)?;
    Ok(BootPlan {
        kernel_format: boot.kernel_format(),
        kernel: boot.kernel,
        initrd,
        cmdline,
        bootconfig,
        disk_guid: composite.disk_guid(),
        partitions: composite.partitions().to_vec(),
        disk: Arc::new(composite),
        cpus: params.cpus,
        memory_mb: params.memory_mb,
        display: params.display,
    })
}

fn check_params(params: &BootParams) -> Result<()> {
    let bad = |msg: &str| Err(Error::Params(msg.into()));
    if params.cpus == 0 {
        return bad("vCPU 个数不能为 0");
    }
    if params.memory_mb == 0 {
        return bad("内存大小不能为 0");
    }
    if params.display.width == 0 || params.display.height == 0 || params.display.density == 0 {
        return bad("屏幕的宽、高、密度都不能为 0");
    }
    if params.boot_devices.trim().is_empty() {
        return bad("必须给出 androidboot.boot_devices 的值");
    }
    let sizes = [("userdata", userdata_size(params)), ("metadata", params.metadata_size), ("misc", params.misc_size)];
    let extras = params.extra_partitions.iter().map(|(name, size)| (name.as_str(), *size));
    for (name, size) in sizes.into_iter().chain(extras) {
        if size == 0 || size % 512 != 0 {
            return Err(Error::Params(format!("分区 {name} 的大小 {size} 必须是 512 的正整数倍")));
        }
    }
    Ok(())
}

fn userdata_size(params: &BootParams) -> u64 {
    match params.userdata {
        Userdata::Blank { size } => size,
        // 大小由镜像决定，这里给个合法值让检查通过。
        Userdata::Packaged => 512,
    }
}

/// 镜像目录里缺了哪些 [`plan`] 必须要的文件（按 [`Userdata::Blank`]，也就是默认的用法）。
///
/// 只看文件在不在，不打开、不解析，启动器每次打开都能调用。和 [`plan`]、组盘用的是同一张表，
/// 这里说齐了，启动时就不会再因为缺文件失败；文件坏了的话仍要到启动时才知道。
pub fn missing_files(image_dir: &Path) -> Vec<&'static str> {
    required_files().filter(|file| !image_dir.join(file).is_file()).collect()
}

/// 镜像目录里必须有的文件（按 [`Userdata::Blank`]）。
pub fn required_files() -> impl Iterator<Item = &'static str> {
    SLOTTED.iter().filter(|&&(_, _, required)| required).map(|&(_, file, _)| file).chain([SUPER_IMAGE])
}

/// 系统分区（`system`、`vendor`、`product`……）都在这一个动态分区镜像里。
const SUPER_IMAGE: &str = "super.img";

fn require(images: &Path, name: &str) -> Result<PathBuf> {
    let path = images.join(name);
    if path.is_file() {
        Ok(path)
    } else {
        Err(Error::MissingImage(path))
    }
}

/// 把镜像和实例数据拼成系统盘。分区名照官方的 `android_composite_disk_config.cc`。
fn assemble_disk(images: &Path, instance: &Path, params: &BootParams) -> Result<CompositeDisk> {
    fs::create_dir_all(instance).map_err(Error::io(instance))?;
    let mut parts = Vec::new();

    for &(name, file, required) in SLOTTED {
        let path = images.join(file);
        if !path.is_file() {
            if required {
                return Err(Error::MissingImage(path));
            }
            log::warn!("镜像目录里没有 {file}，系统盘上不会有 {name}_a / {name}_b 分区");
            continue;
        }
        let image = disk::open_image(&path).map_err(Error::io(&path))?;
        parts.push(Partition::new(format!("{name}_a"), image.clone()));
        parts.push(Partition::new(format!("{name}_b"), image));
    }

    // super 是 sparse 格式发布的，而且系统会往里写（remount、virtual A/B 的快照），
    // 所以只读地展开它，上面套一层写时复制，镜像文件本身永远不动。
    let super_image = require(images, SUPER_IMAGE)?;
    parts.push(Partition::new("super", overlay(images, &super_image, &instance.join("super.cow"))?));

    let userdata: Arc<dyn Disk> = match params.userdata {
        Userdata::Blank { size } => blank(&instance.join("userdata.img"), size)?,
        Userdata::Packaged => overlay(images, &require(images, "userdata.img")?, &instance.join("userdata.cow"))?,
    };
    parts.push(Partition::new("userdata", userdata));
    parts.push(Partition::new("metadata", blank(&instance.join("metadata.img"), params.metadata_size)?));
    parts.push(Partition::new("misc", blank(&instance.join("misc.img"), params.misc_size)?));
    for (name, size) in &params.extra_partitions {
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return Err(Error::Params(format!("额外分区的名字 {name:?} 不合法")));
        }
        parts.push(Partition::new(name.as_str(), blank(&instance.join(format!("{name}.img")), *size)?));
    }

    CompositeDisk::new(DISK_LABEL, parts).map_err(|e| Error::Params(format!("无法组装系统盘：{e}")))
}

/// 实例目录里的一块空白可写盘。
fn blank(path: &Path, size: u64) -> Result<Arc<dyn Disk>> {
    Ok(Arc::new(FileDisk::open_or_create(path, size).map_err(Error::io(path))?))
}

/// 在只读的镜像之上套写时复制层，覆盖文件放在实例目录里。
fn overlay(images: &Path, image: &Path, overlay: &Path) -> Result<Arc<dyn Disk>> {
    let base = disk::open_image(image).map_err(Error::io(image))?;
    let options = CowOptions { base_id: fingerprint(images, image)?, ..CowOptions::default() };
    Ok(Arc::new(CowDisk::open(base, overlay, options).map_err(Error::io(overlay))?))
}

/// 镜像内容的指纹，记在写时复制层的覆盖文件里。镜像目录换成了另一个 build 而实例目录
/// 还是旧的，打开时就能发现，而不是把旧的改动叠到新的系统上、得到一块坏盘。
///
/// 不读整个镜像（那要几秒钟）：取文件长度和开头 1 MiB（sparse 头、动态分区的元数据都在
/// 里面），再加上各个 vbmeta 镜像——它们记着每个系统分区哈希树的根，内容一变就跟着变。
fn fingerprint(images: &Path, image: &Path) -> Result<u64> {
    const LIMIT: u64 = 1 << 20;
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut update = |bytes: &[u8]| {
        for &b in bytes {
            hash = (hash ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    let read_head = |path: &Path| -> std::io::Result<(u64, Vec<u8>)> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let mut head = Vec::new();
        file.take(LIMIT).read_to_end(&mut head)?;
        Ok((len, head))
    };
    let (len, head) = read_head(image).map_err(Error::io(image))?;
    update(&len.to_le_bytes());
    update(&head);
    for name in ["vbmeta.img", "vbmeta_system.img", "vbmeta_system_dlkm.img", "vbmeta_vendor_dlkm.img"] {
        let path = images.join(name);
        if path.is_file() {
            let (len, head) = read_head(&path).map_err(Error::io(&path))?;
            update(name.as_bytes());
            update(&len.to_le_bytes());
            update(&head);
        }
    }
    // 0 在覆盖文件里表示「不检查」，避开它。
    Ok(hash | 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{boot_image, noise, sparse_image, vendor_boot_image, TempDir, VendorSpec};

    const VENDOR_CMDLINE: &str = "printk.devkmsg=on audit=1 init=/init bootconfig";
    const VENDOR_BOOTCONFIG: &str = "androidboot.hardware=cutf_cvm\nkernel.some.module.param=16384\n";
    const VENDOR_RAMDISK: &[u8] = b"\x02\x21\x4c\x18 vendor ramdisk";
    const GENERIC_RAMDISK: &[u8] = b"\x02\x21\x4c\x18 generic ramdisk (init_boot)";

    struct Images {
        dir: TempDir,
        kernel: Vec<u8>,
        boot: Vec<u8>,
        /// super 展开后的内容。
        super_data: Vec<u8>,
        userdata: Vec<u8>,
    }

    fn fake_super(seed: u32) -> Vec<u8> {
        // 16 块：前 3 块有数据，中间是空洞，最后 2 块有数据。
        let mut data = vec![0u8; 16 * 4096];
        data[..3 * 4096].copy_from_slice(&noise(3 * 4096, seed));
        data[14 * 4096..].copy_from_slice(&noise(2 * 4096, seed + 1));
        data
    }

    fn images() -> Images {
        let dir = TempDir::new("cf-images");
        let mut kernel = noise(9000, 1);
        kernel[56..60].copy_from_slice(b"ARM\x64");
        let boot = boot_image(4, &kernel, &[], "", 0x2200_01ac);
        let vendor = vendor_boot_image(&VendorSpec {
            page_size: 2048,
            cmdline: VENDOR_CMDLINE,
            fragments: &[(1, "", VENDOR_RAMDISK)],
            dtb: &[0xd0, 0x0d, 0xfe, 0xed],
            bootconfig: VENDOR_BOOTCONFIG.as_bytes(),
        });
        let super_data = fake_super(10);
        let mut userdata = vec![0u8; 8 * 4096];
        userdata[4096..8192].copy_from_slice(&noise(4096, 20));
        let write = |name: &str, bytes: &[u8]| std::fs::write(dir.path().join(name), bytes).unwrap();
        write("boot.img", &boot);
        write("init_boot.img", &boot_image(4, &[], GENERIC_RAMDISK, "", 0x2200_01ac));
        write("vendor_boot.img", &vendor);
        write("vbmeta.img", &noise(4096, 30));
        write("vbmeta_system.img", &noise(4096, 31));
        write("super.img", &sparse_image(&super_data));
        write("userdata.img", &sparse_image(&userdata));
        Images { dir, kernel, boot, super_data, userdata }
    }

    fn params() -> BootParams {
        let mut params = BootParams::new("3f000000.pcie", "console=ttyAMA0 earlycon=pl011,mmio32,0x4000000");
        // 测试里别真的建 8 GiB 的文件（虽然是稀疏的）。
        params.userdata = Userdata::Blank { size: 4 << 20 };
        params.metadata_size = 2 << 20;
        params
    }

    fn read(disk: &dyn Disk, offset: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        disk.read_exact_at(offset, &mut buf).unwrap();
        buf
    }

    fn part<'a>(plan: &'a BootPlan, name: &str) -> &'a PartitionInfo {
        plan.partitions.iter().find(|p| p.name == name).unwrap_or_else(|| panic!("没有分区 {name}"))
    }

    #[test]
    fn assembles_kernel_initrd_and_cmdline() {
        let images = images();
        let instance = TempDir::new("cf-instance");
        let plan = plan(images.dir.path(), instance.path(), &params()).unwrap();

        assert_eq!(plan.kernel, images.kernel);
        assert_eq!(plan.kernel_format, KernelFormat::Arm64Image);
        assert_eq!(
            plan.cmdline,
            "printk.devkmsg=on audit=1 init=/init bootconfig console=ttyAMA0 earlycon=pl011,mmio32,0x4000000"
        );
        assert_eq!((plan.cpus, plan.memory_mb), (4, 4096));
        assert_eq!(plan.display, Display { width: 720, height: 1280, density: 320 });

        // initrd：vendor ramdisk、通用 ramdisk、bootconfig、尾部，中间没有任何填充。
        let ramdisks = [VENDOR_RAMDISK, GENERIC_RAMDISK].concat();
        assert!(plan.initrd.starts_with(&ramdisks));
        assert_eq!(plan.initrd.len(), ramdisks.len() + plan.bootconfig.len() + bootconfig::TRAILER_LEN);
        assert_eq!(bootconfig::find_in_initrd(&plan.initrd).unwrap(), plan.bootconfig.as_bytes());

        // bootconfig：镜像自带的两行在最前面，后面是默认值；没有重复的键（否则解析会报错）。
        assert!(plan.bootconfig.starts_with(VENDOR_BOOTCONFIG));
        let config = BootConfig::parse(&plan.bootconfig).unwrap();
        assert_eq!(config.len(), 2 + default_bootconfig(&params()).len());
        for (key, value) in [
            ("androidboot.hardware", "cutf_cvm"),
            ("androidboot.slot_suffix", "_a"),
            ("androidboot.force_normal_boot", "1"),
            ("androidboot.verifiedbootstate", "orange"),
            ("androidboot.boot_devices", "3f000000.pcie"),
            ("androidboot.fstab_suffix", "cf.f2fs.hctr2"),
            ("androidboot.serialno", "PEREGRINE0001"),
            ("androidboot.ddr_size", "4915MB"),
            ("androidboot.lcd_density", "320"),
            ("androidboot.selinux", "permissive"),
            ("androidboot.hardware.egl", "angle"),
            ("androidboot.opengles.version", "196609"),
        ] {
            assert_eq!(config.get(key), Some(value), "{key}");
        }
    }

    #[test]
    fn bootconfig_and_cmdline_follow_the_parameters() {
        let images = images();
        let instance = TempDir::new("cf-instance");
        let mut params = params();
        params.memory_mb = 2048;
        params.display = Display { width: 1080, height: 2400, density: 420 };
        params.serial = "TEST42".into();
        params.extra_cmdline = "  loglevel=7   nokaslr ".into();
        params
            .set_bootconfig("androidboot.selinux", "enforcing")
            .set_bootconfig("androidboot.hardware", "cutf_custom")
            .set_bootconfig("androidboot.new_key", "two words")
            .remove_bootconfig("androidboot.wifi_mac_prefix")
            .remove_bootconfig("kernel.some.module.param");
        let plan = plan(images.dir.path(), instance.path(), &params).unwrap();
        let config = BootConfig::parse(&plan.bootconfig).unwrap();
        assert_eq!(config.get("androidboot.ddr_size"), Some("2457MB"));
        assert_eq!(config.get("androidboot.lcd_density"), Some("420"));
        assert_eq!(config.get("androidboot.serialno"), Some("TEST42"));
        assert_eq!(config.get("androidboot.selinux"), Some("enforcing"));
        assert_eq!(config.get("androidboot.new_key"), Some("two words"));
        assert_eq!(config.get("androidboot.wifi_mac_prefix"), None);
        assert_eq!(config.get("kernel.some.module.param"), None);
        // 覆盖镜像自带的键是原地替换，不是在后面再加一行。
        assert!(plan.bootconfig.starts_with("androidboot.hardware=cutf_custom\n"));
        assert_eq!(plan.bootconfig.matches("androidboot.hardware=").count(), 1);
        assert!(plan.cmdline.ends_with("earlycon=pl011,mmio32,0x4000000 loglevel=7 nokaslr"));
        assert_eq!(plan.display.width, 1080);

        // 命令行超长要在这里报出来，而不是让内核悄悄截断。
        params.extra_cmdline = "x".repeat(CMDLINE_MAX);
        assert!(matches!(super::plan(images.dir.path(), instance.path(), &params), Err(Error::CmdlineTooLong(_))));
    }

    #[test]
    fn system_disk_has_the_official_partitions() {
        let images = images();
        let instance = TempDir::new("cf-instance");
        let plan = plan(images.dir.path(), instance.path(), &params()).unwrap();
        let names: Vec<&str> = plan.partitions.iter().map(|p| p.name.as_str()).collect();
        // 样本目录里没有 vbmeta_*_dlkm 和 pvmfw，对应的分区被跳过。
        assert_eq!(
            names,
            [
                "boot_a", "boot_b", "init_boot_a", "init_boot_b", "vendor_boot_a", "vendor_boot_b", "vbmeta_a",
                "vbmeta_b", "vbmeta_system_a", "vbmeta_system_b", "super", "userdata", "metadata", "misc", "frp"
            ]
        );
        for p in &plan.partitions {
            let writable = matches!(p.name.as_str(), "super" | "userdata" | "metadata" | "misc" | "frp");
            assert_eq!(p.read_only, !writable, "{}", p.name);
            assert_eq!(p.offset % (1 << 20), 0);
        }
        let disk = &*plan.disk;
        assert!(!disk.read_only());

        // 两个槽位读出来都是 boot.img 的内容。
        for name in ["boot_a", "boot_b"] {
            let p = part(&plan, name);
            assert_eq!(p.size, images.boot.len() as u64);
            assert_eq!(read(disk, p.offset, images.boot.len()), images.boot);
        }
        // super 是展开后的内容；空白分区是指定的大小、全零。
        let sup = part(&plan, "super");
        assert_eq!(sup.size, images.super_data.len() as u64);
        assert_eq!(read(disk, sup.offset, images.super_data.len()), images.super_data);
        let (userdata, metadata, misc) = (part(&plan, "userdata"), part(&plan, "metadata"), part(&plan, "misc"));
        assert_eq!((userdata.size, metadata.size, misc.size), (4 << 20, 2 << 20, 1 << 20));
        assert!(read(disk, userdata.offset, 4 << 20).iter().all(|&b| b == 0));
        for file in ["super.cow", "userdata.img", "metadata.img", "misc.img"] {
            assert!(instance.path().join(file).is_file(), "实例目录里应当有 {file}");
        }

        // 同样的输入再做一次计划，分区表（含 GUID）完全一样。
        let again = super::plan(images.dir.path(), instance.path(), &params()).unwrap();
        assert_eq!((again.disk_guid, &again.partitions), (plan.disk_guid, &plan.partitions));
        assert_eq!(read(&*again.disk, 0, 1 << 20), read(disk, 0, 1 << 20));
    }

    #[test]
    fn writes_stay_in_the_instance_directory() {
        let images = images();
        let instance = TempDir::new("cf-instance");
        let snapshot = |name: &str| std::fs::read(images.dir.path().join(name)).unwrap();
        let before = (snapshot("super.img"), snapshot("boot.img"), snapshot("userdata.img"));
        let mut expect_super = images.super_data.clone();
        {
            let plan = plan(images.dir.path(), instance.path(), &params()).unwrap();
            let disk = &*plan.disk;
            let (sup, userdata) = (part(&plan, "super"), part(&plan, "userdata"));
            // 写 super：一处落在有数据的块里，一处落在空洞里。
            for (offset, data) in [(4096 + 100, noise(5000, 40)), (8 * 4096, noise(512, 41))] {
                disk.write_all_at(sup.offset + offset as u64, &data).unwrap();
                expect_super[offset..offset + data.len()].copy_from_slice(&data);
            }
            disk.write_all_at(userdata.offset + 8192, b"user data survives").unwrap();
            assert_eq!(read(disk, sup.offset, expect_super.len()), expect_super);
            // 只读分区写不进去。
            assert!(disk.write_all_at(part(&plan, "boot_a").offset, &[0u8; 512]).is_err());
            disk.flush().unwrap();
        }
        assert!(before == (snapshot("super.img"), snapshot("boot.img"), snapshot("userdata.img")), "镜像目录不能被改动");

        // 「重启」：重新做计划，改动都还在。
        let plan = plan(images.dir.path(), instance.path(), &params()).unwrap();
        let (sup, userdata) = (part(&plan, "super"), part(&plan, "userdata"));
        assert_eq!(read(&*plan.disk, sup.offset, expect_super.len()), expect_super);
        assert_eq!(read(&*plan.disk, userdata.offset + 8192, 18), b"user data survives");
        drop(plan);

        // 镜像目录换成了别的 build：旧的覆盖文件不能再用，要明确报错。
        std::fs::write(images.dir.path().join("super.img"), sparse_image(&fake_super(99))).unwrap();
        let Err(error) = super::plan(images.dir.path(), instance.path(), &params()) else {
            panic!("基础镜像变了，应当拒绝旧的覆盖文件");
        };
        assert!(error.to_string().contains("super.cow"), "{error}");
        // 换一个新的实例目录就可以。
        let fresh = TempDir::new("cf-instance");
        assert!(super::plan(images.dir.path(), fresh.path(), &params()).is_ok());
    }

    #[test]
    fn packaged_userdata_is_used_through_an_overlay() {
        let images = images();
        let instance = TempDir::new("cf-instance");
        let mut params = params();
        params.userdata = Userdata::Packaged;
        params.extra_partitions.push(("scratch".into(), 1 << 20));
        let plan = plan(images.dir.path(), instance.path(), &params).unwrap();
        let userdata = part(&plan, "userdata");
        assert_eq!(userdata.size, images.userdata.len() as u64);
        assert_eq!(read(&*plan.disk, userdata.offset, images.userdata.len()), images.userdata);
        plan.disk.write_all_at(userdata.offset, &[0xee; 4096]).unwrap();
        assert_eq!(read(&*plan.disk, userdata.offset, 4096), [0xee; 4096]);
        assert!(instance.path().join("userdata.cow").is_file());
        assert!(!instance.path().join("userdata.img").exists());
        // 额外的分区排在最后。
        assert_eq!(plan.partitions.last().unwrap().name, "scratch");
        assert!(instance.path().join("scratch.img").is_file());
        assert!(instance.path().join("frp.img").is_file(), "frp 是默认就有的");
    }

    #[test]
    fn reports_missing_images_and_bad_parameters() {
        let images = images();
        let instance = TempDir::new("cf-instance");
        let run = |params: &BootParams| super::plan(images.dir.path(), instance.path(), params);

        let mut bad = params();
        bad.cpus = 0;
        assert!(matches!(run(&bad), Err(Error::Params(_))));
        let mut bad = params();
        bad.boot_devices = " ".into();
        assert!(matches!(run(&bad), Err(Error::Params(_))));
        let mut bad = params();
        bad.userdata = Userdata::Blank { size: 1000 };
        assert!(matches!(run(&bad), Err(Error::Params(_))));
        let mut bad = params();
        bad.set_bootconfig("not a key", "1");
        assert!(matches!(run(&bad), Err(Error::BootConfig(_))));

        // 可有可无的（init_boot、vbmeta_system）不算缺。
        std::fs::remove_file(images.dir.path().join("vbmeta_system.img")).unwrap();
        assert!(missing_files(images.dir.path()).is_empty());
        let mut removed = Vec::new();
        for name in ["super.img", "vbmeta.img", "vendor_boot.img", "boot.img"] {
            std::fs::remove_file(images.dir.path().join(name)).unwrap();
            removed.push(name);
            // 启动前的检查和真正启动时要的是同一套文件。
            let mut missing = missing_files(images.dir.path());
            missing.sort_unstable();
            let mut want = removed.clone();
            want.sort_unstable();
            assert_eq!(missing, want);
            let Err(Error::MissingImage(path)) = run(&params()) else { panic!("缺 {name} 时应当报 MissingImage") };
            assert!(path.ends_with(name));
        }
        // 缺文件时不往实例目录里写任何东西：补齐镜像后直接重试就行。
        assert_eq!(std::fs::read_dir(instance.path()).map_or(0, |dir| dir.count()), 0);
    }

    #[test]
    fn falls_back_to_the_ramdisk_in_boot_img() {
        // Android 12 的 GKI：没有 init_boot.img，通用 ramdisk 在 boot.img 里；
        // vendor_boot 的命令行里也没有 bootconfig 这个词。
        let images = images();
        let instance = TempDir::new("cf-instance");
        std::fs::remove_file(images.dir.path().join("init_boot.img")).unwrap();
        let boot = boot_image(4, &images.kernel, b"ramdisk inside boot.img", "from_boot=1", 0);
        std::fs::write(images.dir.path().join("boot.img"), boot).unwrap();
        let vendor = vendor_boot_image(&VendorSpec {
            page_size: 4096,
            cmdline: "a=1",
            fragments: &[(1, "", VENDOR_RAMDISK)],
            dtb: &[],
            bootconfig: b"",
        });
        std::fs::write(images.dir.path().join("vendor_boot.img"), vendor).unwrap();
        let plan = plan(images.dir.path(), instance.path(), &params()).unwrap();
        assert!(plan.initrd.starts_with(&[VENDOR_RAMDISK, b"ramdisk inside boot.img".as_slice()].concat()));
        assert_eq!(plan.cmdline, "a=1 from_boot=1 console=ttyAMA0 earlycon=pl011,mmio32,0x4000000 bootconfig");
        assert!(plan.bootconfig.starts_with("androidboot.slot_suffix=_a\n"));
        assert!(!plan.partitions.iter().any(|p| p.name.starts_with("init_boot")));
    }
}
