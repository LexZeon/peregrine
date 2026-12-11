//! 对一个真实的 Cuttlefish 镜像目录跑一遍：解析启动镜像、做出启动计划、检查组合盘。
//!
//! ```text
//! cargo run --release -p peregrine-image --example cf_inspect -- <镜像目录> <实例目录> [选项]
//!
//!   --export <文件>        把组合盘的开头 2 MiB 和末尾 1 MiB 导出成一个与盘等长的稀疏文件
//!   --export-full <文件>   把整块盘导出成稀疏文件（全零的部分留成空洞）
//!   --full                 把 super 分区从头到尾与参考展开结果逐字节比较（默认只抽查）
//!   --write-test           往 super 分区写入再读回，确认写入只落在实例目录、镜像文件没变
//! ```
//!
//! 镜像目录只读。检查用的参考实现（GPT 解析、sparse 展开）都是这个文件里另写的，
//! 故意不复用库里的代码：两份实现对同一份数据得出相同的结果才算数。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use peregrine_image::bootconfig;
use peregrine_image::bootimg::{BootImage, RamdiskFormat, VendorBootImage};
use peregrine_image::cuttlefish::{self, BootParams, BootPlan};
use peregrine_vmm::disk::Disk;

type Check<T = ()> = Result<T, Box<dyn std::error::Error>>;

const MIB: u64 = 1 << 20;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut positional = Vec::new();
    let mut options = Options::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--export" => options.export = args.next().map(PathBuf::from),
            "--export-full" => options.export_full = args.next().map(PathBuf::from),
            "--full" => options.full = true,
            "--write-test" => options.write_test = true,
            _ => positional.push(PathBuf::from(arg)),
        }
    }
    let [images, instance] = positional.as_slice() else {
        eprintln!("用法: cf_inspect <镜像目录> <实例目录> [--export <文件>] [--export-full <文件>] [--full] [--write-test]");
        return ExitCode::from(2);
    };
    match run(images, instance, &options) {
        Ok(()) => {
            println!("\n全部检查通过。");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("\n检查失败: {e}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Default)]
struct Options {
    export: Option<PathBuf>,
    export_full: Option<PathBuf>,
    full: bool,
    write_test: bool,
}

fn run(images: &Path, instance: &Path, options: &Options) -> Check {
    section("启动镜像头部");
    print_boot_image("boot.img", &BootImage::open(images.join("boot.img"))?);
    print_boot_image("init_boot.img", &BootImage::open(images.join("init_boot.img"))?);
    print_vendor_boot(&VendorBootImage::open(images.join("vendor_boot.img"))?);

    section("启动计划");
    // 这两个值取决于机器模型怎么摆设备；这里用调研文档里的例子，只为了把流程走通。
    let params = BootParams::new("3f000000.pcie", "console=ttyAMA0 earlycon=pl011,mmio32,0x4000000");
    let started = Instant::now();
    let plan = cuttlefish::plan(images, instance, &params)?;
    println!("生成耗时 {:.0} ms", started.elapsed().as_secs_f64() * 1000.0);
    print_plan(&plan)?;

    section("组合盘的 GPT（用本文件里独立写的解析器检查）");
    let disk = &*plan.disk;
    let entries = check_gpt(disk)?;
    check(entries.len() == plan.partitions.len(), "分区个数与计划一致")?;
    println!(" #  名字                         起始扇区       末扇区           大小  分区 GUID");
    for (i, (entry, info)) in entries.iter().zip(&plan.partitions).enumerate() {
        println!(
            "{:>2}  {:<24} {:>12} {:>12} {:>14}  {}{}",
            i + 1,
            entry.name,
            entry.first_lba,
            entry.last_lba,
            human((entry.last_lba - entry.first_lba + 1) * 512),
            format_guid(&entry.guid),
            if info.read_only { "  只读" } else { "" },
        );
        let same = entry.name == info.name
            && entry.first_lba * 512 == info.offset
            && (entry.last_lba + 1) * 512 == info.offset + info.size
            && format_guid(&entry.guid) == info.guid.to_string();
        check(same, "解析出的表项与计划里的分区信息一致")?;
    }

    if let Some(path) = &options.export {
        section("导出盘头和盘尾");
        export(disk, path, &[(0, 2 * MIB), (disk.size() - MIB, MIB)])?;
    }
    if let Some(path) = &options.export_full {
        section("导出整块盘");
        export(disk, path, &[(0, disk.size())])?;
    }

    section("从组合盘读回，与原始镜像文件比较");
    let raw_images = [
        ("boot_a", "boot.img"),
        ("boot_b", "boot.img"),
        ("init_boot_a", "init_boot.img"),
        ("vendor_boot_b", "vendor_boot.img"),
        ("vbmeta_a", "vbmeta.img"),
    ];
    for (partition, file) in raw_images {
        compare_raw(&plan, partition, &images.join(file))?;
    }
    let mut reference = SparseReference::open(&images.join("super.img"))?;
    let super_part = partition(&plan, "super")?;
    check(super_part.size == reference.size, "super 分区的大小等于 sparse 镜像展开后的大小")?;
    // 动态分区（LP）元数据的魔数：位置对了才读得到。
    let geometry = read_u32(disk, super_part.offset + 4096)?;
    check(geometry == 0x616c_4467, "super 偏移 4096 处是 LP 几何信息的魔数 0x616c4467")?;
    println!("super @ {}: 偏移 4096 处读到 LP 几何信息魔数 {geometry:#x}", super_part.offset);
    compare_sparse(disk, super_part.offset, "super", &mut reference, options.full)?;

    // 镜像包里的 userdata.img 默认不用（userdata 是实例目录里的空白盘），但它是另一个
    // 真实的 sparse 样本，而且小：直接用库展开，从头到尾比一遍。
    let userdata_image = images.join("userdata.img");
    if userdata_image.is_file() {
        let mut reference = SparseReference::open(&userdata_image)?;
        let expanded = peregrine_vmm::disk::open_image(&userdata_image)?;
        check(expanded.size() == reference.size && expanded.read_only(), "userdata.img 被识别为 sparse 并只读展开")?;
        let f2fs = read_u32(&*expanded, 1024)?;
        println!("userdata.img: 展开后偏移 1024 处的魔数 {f2fs:#x}{}", if f2fs == 0xf2f5_2010 { "（f2fs 超级块）" } else { "" });
        compare_sparse(&*expanded, 0, "userdata.img", &mut reference, true)?;
    }

    if options.write_test {
        section("写入测试（写时复制）");
        write_test(&plan, &mut reference, images, instance)?;
    }

    section("实例目录");
    for entry in std::fs::read_dir(instance)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_file() {
            println!("{:<16} 逻辑大小 {:>10}，实际占用 {:>10}", entry.file_name().to_string_lossy(), human(meta.len()), human(allocated(&meta)));
        }
    }
    Ok(())
}

fn section(title: &str) {
    println!("\n== {title} ==");
}

fn check(ok: bool, what: &str) -> Check {
    if ok {
        Ok(())
    } else {
        Err(format!("不成立：{what}").into())
    }
}

fn human(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 30 => format!("{:.2} GiB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.2} MiB", b as f64 / (1u64 << 20) as f64),
        b if b >= 1 << 10 => format!("{:.1} KiB", b as f64 / 1024.0),
        b => format!("{b} B"),
    }
}

#[cfg(unix)]
fn allocated(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.blocks() * 512
}

#[cfg(not(unix))]
fn allocated(meta: &std::fs::Metadata) -> u64 {
    meta.len()
}

fn hex_head(data: &[u8]) -> String {
    data.iter().take(8).map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
}

fn print_boot_image(name: &str, img: &BootImage) {
    println!("{name}:");
    println!("  header_version={}  header_size={}  os_version={:#010x} → 安卓 {}", img.header_version, img.header_size, img.os_version.0, img.os_version);
    println!("  cmdline={:?}  signature_size={}", img.cmdline, img.signature_size);
    if img.kernel.is_empty() {
        println!("  内核: 无");
    } else {
        println!("  内核: 偏移 {}，{} 字节，格式 {}，开头 {}", img.kernel_offset, img.kernel.len(), img.kernel_format(), hex_head(&img.kernel));
        if img.kernel.len() >= 64 && &img.kernel[56..60] == b"ARM\x64" {
            let field = |at: usize| u64::from_le_bytes(img.kernel[at..at + 8].try_into().unwrap());
            println!("        arm64 Image 头: text_offset={:#x}  image_size={} 字节  flags={:#x}", field(8), field(16), field(24));
        }
    }
    if img.ramdisk.is_empty() {
        println!("  ramdisk: 无");
    } else {
        println!("  ramdisk: 偏移 {}，{} 字节，格式 {}，开头 {}", img.ramdisk_offset, img.ramdisk.len(), RamdiskFormat::detect(&img.ramdisk), hex_head(&img.ramdisk));
    }
}

fn print_vendor_boot(img: &VendorBootImage) {
    println!("vendor_boot.img:");
    println!("  header_version={}  header_size={}  page_size={}  name={:?}", img.header_version, img.header_size, img.page_size, img.name);
    println!("  kernel_addr={:#x}  ramdisk_addr={:#x}  tags_addr={:#x}  dtb_addr={:#x}", img.kernel_addr, img.ramdisk_addr, img.tags_addr, img.dtb_addr);
    println!("  cmdline={:?}", img.cmdline);
    println!("  vendor ramdisk: 偏移 {}，{} 字节，格式 {}，开头 {}", img.ramdisk_offset, img.ramdisk.len(), RamdiskFormat::detect(&img.ramdisk), hex_head(&img.ramdisk));
    println!("  dtb: 偏移 {}，{} 字节，开头 {}", img.dtb_offset, img.dtb.len(), hex_head(&img.dtb));
    println!("  ramdisk 表: 偏移 {}，{} 项", img.ramdisk_table_offset, img.ramdisk_table.len());
    for (i, e) in img.ramdisk_table.iter().enumerate() {
        println!("    [{i}] 类型 {:?}  偏移 {}  长度 {}  名字 {:?}", e.kind, e.offset, e.size, e.name);
    }
    println!("  bootconfig: 偏移 {}，{} 字节:", img.bootconfig_offset, img.bootconfig.len());
    for line in String::from_utf8_lossy(&img.bootconfig).lines() {
        println!("    {line}");
    }
}

fn print_plan(plan: &BootPlan) -> Check {
    println!("内核: {} 字节，格式 {}", plan.kernel.len(), plan.kernel_format);
    if plan.kernel_format.is_lz4() {
        println!("  注意：内核是 LZ4 压缩的，现有的加载器（裸 Image / gzip / EFI zboot）不认，需要先解压");
    }
    println!("initrd: 共 {} 字节", plan.initrd.len());
    // 自检：像内核那样从 initrd 末尾把 bootconfig 找出来。
    let text = bootconfig::find_in_initrd(&plan.initrd)?;
    let trailer = &plan.initrd[plan.initrd.len() - bootconfig::TRAILER_LEN..];
    let size = u32::from_le_bytes(trailer[0..4].try_into().unwrap());
    let sum = u32::from_le_bytes(trailer[4..8].try_into().unwrap());
    println!("  bootconfig 尾部: size={size}  checksum={sum:#010x}  magic={:?}", String::from_utf8_lossy(&trailer[8..]));
    check(text == plan.bootconfig.as_bytes(), "从 initrd 末尾找回的 bootconfig 与计划里的文本一致")?;
    check(size as usize == text.len() && sum == text.iter().map(|&b| b as u32).sum::<u32>(), "尾部的长度与校验和正确")?;
    println!("  自校验通过：{} 字节 ramdisk + {} 字节 bootconfig + {} 字节尾部", plan.initrd.len() - text.len() - bootconfig::TRAILER_LEN, text.len(), bootconfig::TRAILER_LEN);
    println!("内核命令行（{} 字节）:\n  {}", plan.cmdline.len(), plan.cmdline);
    println!("bootconfig（{} 行）:", plan.bootconfig.lines().count());
    for line in plan.bootconfig.lines() {
        println!("  {line}");
    }
    println!("系统盘: {} 字节（{}），盘 GUID {}，{} 个分区", plan.disk.size(), human(plan.disk.size()), plan.disk_guid, plan.partitions.len());
    println!("机器参数: {} 个 vCPU，{} MiB 内存，屏幕 {}×{} @ {} dpi", plan.cpus, plan.memory_mb, plan.display.width, plan.display.height, plan.display.density);
    Ok(())
}

// ---------------------------------------------------------------------------------------
// 独立的 GPT 解析：照 UEFI 规范直接读字节，CRC 用 crc32fast（库里用的是自己的查表实现）。
// ---------------------------------------------------------------------------------------

struct GptEntry {
    name: String,
    guid: [u8; 16],
    first_lba: u64,
    last_lba: u64,
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// GUID 在盘上是「前三段小端、后两段原样」。
fn format_guid(g: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        g[3], g[2], g[1], g[0], g[5], g[4], g[7], g[6], g[8], g[9], g[10], g[11], g[12], g[13], g[14], g[15]
    )
}

struct GptHeader {
    this_lba: u64,
    other_lba: u64,
    first_usable: u64,
    last_usable: u64,
    disk_guid: [u8; 16],
    entries_lba: u64,
    entries: Vec<GptEntry>,
}

fn read_gpt_header(disk: &dyn Disk, lba: u64, label: &str) -> Check<GptHeader> {
    let mut sector = [0u8; 512];
    disk.read_exact_at(lba * 512, &mut sector)?;
    check(&sector[0..8] == b"EFI PART", &format!("{label} GPT 头的签名是 EFI PART"))?;
    check(le32(&sector, 8) == 0x0001_0000, &format!("{label} GPT 头的版本是 1.0"))?;
    let header_len = le32(&sector, 12) as usize;
    check((92..=512).contains(&header_len), "GPT 头长度合理")?;
    let mut zeroed = sector[..header_len].to_vec();
    zeroed[16..20].fill(0);
    check(crc32fast::hash(&zeroed) == le32(&sector, 16), &format!("{label} GPT 头的 CRC32 正确"))?;
    let (entries_lba, count, entry_len) = (le64(&sector, 72), le32(&sector, 80) as usize, le32(&sector, 84) as usize);
    check(entry_len == 128 && count == 128, "表项是 128 个 × 128 字节")?;
    let mut table = vec![0u8; count * entry_len];
    disk.read_exact_at(entries_lba * 512, &mut table)?;
    check(crc32fast::hash(&table) == le32(&sector, 88), &format!("{label}分区表项的 CRC32 正确"))?;
    let linux_fs = [0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4];
    let mut entries = Vec::new();
    for raw in table.chunks_exact(entry_len) {
        if raw.iter().all(|&b| b == 0) {
            continue;
        }
        check(raw[0..16] == linux_fs, "分区类型是 Linux filesystem")?;
        let units: Vec<u16> = raw[56..128].chunks_exact(2).map(|u| u16::from_le_bytes([u[0], u[1]])).take_while(|&u| u != 0).collect();
        entries.push(GptEntry {
            name: String::from_utf16(&units)?,
            guid: raw[16..32].try_into().unwrap(),
            first_lba: le64(raw, 32),
            last_lba: le64(raw, 40),
        });
    }
    println!(
        "{label} GPT 头 @ 扇区 {lba}: 签名、头 CRC {:#010x}、表项 CRC {:#010x} 均正确；表项在扇区 {entries_lba}，{} 个分区",
        le32(&sector, 16),
        le32(&sector, 88),
        entries.len()
    );
    Ok(GptHeader {
        this_lba: le64(&sector, 24),
        other_lba: le64(&sector, 32),
        first_usable: le64(&sector, 40),
        last_usable: le64(&sector, 48),
        disk_guid: sector[56..72].try_into().unwrap(),
        entries_lba,
        entries,
    })
}

fn check_gpt(disk: &dyn Disk) -> Check<Vec<GptEntry>> {
    let sectors = disk.size() / 512;
    check(disk.size() % MIB == 0, "盘的大小是 1 MiB 的整数倍")?;
    let mut mbr = [0u8; 512];
    disk.read_exact_at(0, &mut mbr)?;
    check(mbr[510..512] == [0x55, 0xaa], "MBR 签名 55 AA")?;
    check(mbr[450] == 0xee && le32(&mbr, 454) == 1, "MBR 第一项是从扇区 1 开始的 0xEE 保护分区")?;
    check(le32(&mbr, 458) as u64 == (sectors - 1).min(0xffff_ffff), "保护分区盖住整块盘")?;
    println!("保护性 MBR: 类型 0xEE，起始扇区 1，{} 个扇区", le32(&mbr, 458));

    let primary = read_gpt_header(disk, 1, "主")?;
    check(primary.this_lba == 1 && primary.other_lba == sectors - 1 && primary.entries_lba == 2, "主 GPT 头里的位置字段正确")?;
    let backup = read_gpt_header(disk, sectors - 1, "备份")?;
    check(backup.this_lba == sectors - 1 && backup.other_lba == 1 && backup.entries_lba == sectors - 33, "备份 GPT 头里的位置字段正确")?;
    check(primary.disk_guid == backup.disk_guid, "主备的盘 GUID 一致")?;
    check((primary.first_usable, primary.last_usable) == (34, sectors - 34), "可用区间是 34 ..= 总扇区数-34")?;
    check((backup.first_usable, backup.last_usable) == (34, sectors - 34), "备份头里的可用区间相同")?;
    check(primary.entries.len() == backup.entries.len(), "主备表项个数一致")?;
    let mut previous_end = primary.first_usable - 1;
    for (a, b) in primary.entries.iter().zip(&backup.entries) {
        check(a.name == b.name && a.guid == b.guid && a.first_lba == b.first_lba && a.last_lba == b.last_lba, "主备表项内容一致")?;
        check(a.first_lba % 2048 == 0, "分区按 1 MiB 对齐")?;
        check(a.first_lba > previous_end && a.last_lba >= a.first_lba && a.last_lba <= primary.last_usable, "分区不重叠且在可用区间内")?;
        previous_end = a.last_lba;
    }
    println!("盘 GUID {}，共 {sectors} 个扇区", format_guid(&primary.disk_guid));
    Ok(primary.entries)
}

// ---------------------------------------------------------------------------------------
// 导出
// ---------------------------------------------------------------------------------------

/// 把组合盘的若干区间写进一个与盘等长的文件，全零的块跳过不写（留成空洞）。
fn export(disk: &dyn Disk, path: &Path, ranges: &[(u64, u64)]) -> Check {
    const STEP: u64 = 4 * MIB;
    let started = Instant::now();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut out = File::create(path)?;
    out.set_len(disk.size())?;
    let mut buf = vec![0u8; STEP as usize];
    let mut written = 0u64;
    for &(start, len) in ranges {
        let mut pos = start;
        while pos < start + len {
            let n = (start + len - pos).min(STEP) as usize;
            disk.read_exact_at(pos, &mut buf[..n])?;
            if buf[..n].iter().any(|&b| b != 0) {
                out.seek(SeekFrom::Start(pos))?;
                out.write_all(&buf[..n])?;
                written += n as u64;
            }
            pos += n as u64;
        }
    }
    out.sync_all()?;
    println!("已导出到 {}：逻辑大小 {}，写入 {}，耗时 {:.1} 秒", path.display(), human(disk.size()), human(written), started.elapsed().as_secs_f64());
    Ok(())
}

// ---------------------------------------------------------------------------------------
// 读回比较
// ---------------------------------------------------------------------------------------

fn partition<'a>(plan: &'a BootPlan, name: &str) -> Check<&'a peregrine_vmm::disk::PartitionInfo> {
    plan.partitions.iter().find(|p| p.name == name).ok_or_else(|| format!("组合盘上没有分区 {name}").into())
}

/// raw 镜像：整个分区与文件逐字节比较。
fn compare_raw(plan: &BootPlan, name: &str, file: &Path) -> Check {
    let part = partition(plan, name)?;
    let expect = std::fs::read(file)?;
    check(part.size == (expect.len() as u64).div_ceil(512) * 512, "分区大小等于文件大小（按扇区取整）")?;
    let mut got = vec![0u8; expect.len()];
    // 故意用不对齐的步长分段读，顺带检验跨请求的偏移换算。
    let mut pos = 0usize;
    while pos < got.len() {
        let n = (got.len() - pos).min(1_000_003);
        plan.disk.read_exact_at(part.offset + pos as u64, &mut got[pos..pos + n])?;
        pos += n;
    }
    check(got == expect, &format!("{name} 的内容与 {} 一致", file.display()))?;
    println!("{name:<14} @ {:>12}: 全部 {} 字节与 {} 一致", part.offset, expect.len(), file.file_name().unwrap().to_string_lossy());
    Ok(())
}

/// Android sparse 镜像的参考展开：顺序走一遍所有 chunk 记下位置，读的时候线性查找。
/// 写法上和库里的 `SparseImage`（二分、游标、合并区段）没有共同之处。
struct SparseReference {
    file: File,
    size: u64,
    /// (展开后的起始偏移, 展开后的长度, 类型, 数据在文件里的偏移)
    chunks: Vec<(u64, u64, u16, u64)>,
}

impl SparseReference {
    fn open(path: &Path) -> Check<SparseReference> {
        let mut file = File::open(path)?;
        let mut header = [0u8; 28];
        file.read_exact(&mut header)?;
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        check(le32(&header, 0) == 0xed26_ff3a, &format!("{name} 是 Android sparse 格式"))?;
        let file_header_len = u16::from_le_bytes([header[8], header[9]]) as u64;
        let chunk_header_len = u16::from_le_bytes([header[10], header[11]]) as u64;
        let (block, total_blocks, total_chunks) = (le32(&header, 12) as u64, le32(&header, 16) as u64, le32(&header, 20));
        let mut chunks = Vec::new();
        let (mut at, mut out) = (file_header_len, 0u64);
        for _ in 0..total_chunks {
            let mut chunk = [0u8; 12];
            file.seek(SeekFrom::Start(at))?;
            file.read_exact(&mut chunk)?;
            let kind = u16::from_le_bytes([chunk[0], chunk[1]]);
            let (blocks, total) = (le32(&chunk, 4) as u64, le32(&chunk, 8) as u64);
            chunks.push((out, blocks * block, kind, at + chunk_header_len));
            out += blocks * block;
            at += total;
        }
        check(out == total_blocks * block, "各 chunk 的块数之和等于文件头里的总块数")?;
        check(at == file.metadata()?.len(), "最后一个 chunk 正好在文件末尾结束")?;
        let count = |kind: u16| chunks.iter().filter(|c| c.2 == kind).count();
        let mut nonzero_fills = 0;
        for chunk in chunks.iter().filter(|c| c.2 == 0xcac2) {
            let mut pattern = [0u8; 4];
            file.seek(SeekFrom::Start(chunk.3))?;
            file.read_exact(&mut pattern)?;
            nonzero_fills += (pattern != [0; 4]) as usize;
        }
        println!(
            "{name}: sparse，块大小 {block}，共 {total_blocks} 块（展开后 {}），{} 个 chunk：RAW {} / FILL {}（其中图样非零的 {nonzero_fills} 个）/ DONT_CARE {} / CRC32 {}",
            human(out),
            chunks.len(),
            count(0xcac1),
            count(0xcac2),
            count(0xcac3),
            count(0xcac4)
        );
        Ok(SparseReference { file, size: out, chunks })
    }

    /// 展开后 `[offset, offset + buf.len())` 的内容。
    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Check {
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let &(start, len, kind, data_at) =
                self.chunks.iter().find(|c| pos >= c.0 && pos < c.0 + c.1).ok_or("偏移超出 sparse 镜像")?;
            let n = ((start + len - pos) as usize).min(buf.len() - done);
            let out = &mut buf[done..done + n];
            match kind {
                0xcac1 => {
                    self.file.seek(SeekFrom::Start(data_at + (pos - start)))?;
                    self.file.read_exact(out)?;
                }
                0xcac2 => {
                    let mut pattern = [0u8; 4];
                    self.file.seek(SeekFrom::Start(data_at))?;
                    self.file.read_exact(&mut pattern)?;
                    for (i, byte) in out.iter_mut().enumerate() {
                        *byte = pattern[((pos - start) as usize + i) % 4];
                    }
                }
                0xcac3 => out.fill(0),
                other => return Err(format!("意外的 chunk 类型 {other:#x}").into()),
            }
            done += n;
        }
        Ok(())
    }
}

fn read_u32(disk: &dyn Disk, offset: u64) -> Check<u32> {
    let mut bytes = [0u8; 4];
    disk.read_exact_at(offset, &mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

/// 把 `disk` 上从 `base` 开始的一段与 sparse 镜像的参考展开比较：所有 chunk 边界、
/// 一批随机位置，`full` 时从头到尾。
fn compare_sparse(disk: &dyn Disk, base: u64, name: &str, reference: &mut SparseReference, full: bool) -> Check {
    let mut got = vec![0u8; 4 * MIB as usize];
    let mut expect = vec![0u8; 4 * MIB as usize];
    let mut compare = |reference: &mut SparseReference, offset: u64, len: usize| -> Check {
        disk.read_exact_at(base + offset, &mut got[..len])?;
        reference.read(offset, &mut expect[..len])?;
        check(got[..len] == expect[..len], &format!("{name} 偏移 {offset} 起的 {len} 字节与参考展开一致"))
    };

    // 每个 chunk 的边界两侧各 4 KiB（外加一段不对齐的），再加头尾。
    let boundaries: Vec<u64> = reference.chunks.iter().map(|c| c.0).filter(|&start| start > 0).collect();
    for &boundary in &boundaries {
        compare(reference, boundary - 4096, 8192)?;
        compare(reference, boundary - 513, 1026)?;
    }
    compare(reference, 0, 65536)?;
    compare(reference, reference.size - 65536, 65536)?;
    println!("{name}: {} 处 chunk 边界两侧的数据全部一致", boundaries.len());

    // 伪随机抽查：偏移和长度都不对齐。
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let samples = 3000;
    let mut bytes = 0u64;
    for _ in 0..samples {
        let len = (next() % (512 * 1024) + 1) as usize;
        let offset = next() % (reference.size - len as u64);
        compare(reference, offset, len)?;
        bytes += len as u64;
    }
    println!("{name}: 随机抽查 {samples} 段、共 {} 全部一致", human(bytes));

    if full {
        let started = Instant::now();
        let mut pos = 0u64;
        while pos < reference.size {
            let len = (reference.size - pos).min(4 * MIB) as usize;
            compare(reference, pos, len)?;
            pos += len as u64;
        }
        println!(
            "{name}: 完整比较，全部 {} 字节（{}）与参考展开一致，耗时 {:.1} 秒",
            reference.size,
            human(reference.size),
            started.elapsed().as_secs_f64()
        );
    }
    Ok(())
}

/// 文件内容的简单指纹（FNV-1a），用来确认镜像文件没被动过。
fn file_fingerprint(path: &Path) -> Check<(u64, u64)> {
    let mut file = File::open(path)?;
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut buf = vec![0u8; 4 * MIB as usize];
    let mut len = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        // 每 8 字节取一个字参与运算，比逐字节快一个数量级，对「有没有被改」足够敏感。
        for word in buf[..n].chunks(8) {
            let mut bytes = [0u8; 8];
            bytes[..word.len()].copy_from_slice(word);
            hash = (hash ^ u64::from_le_bytes(bytes)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        len += n as u64;
    }
    Ok((len, hash))
}

fn write_test(plan: &BootPlan, reference: &mut SparseReference, images: &Path, instance: &Path) -> Check {
    let part = partition(plan, "super")?;
    let disk = &*plan.disk;
    let image = images.join("super.img");
    let before = file_fingerprint(&image)?;

    // 两处：一处在有数据的区域里、不对齐（要先从 sparse 镜像补全整簇）；一处在末尾的空洞里。
    // 有数据的那处挑最大的 RAW chunk 的中间，避开盘头的动态分区元数据。
    let raw_chunk = reference.chunks.iter().filter(|c| c.2 == 0xcac1).max_by_key(|c| c.1).ok_or("没有 RAW chunk")?;
    check(raw_chunk.1 >= 64 * 1024, "最大的 RAW chunk 至少 64 KiB")?;
    let spots = [(raw_chunk.0 + raw_chunk.1 / 2 + 123, 10_000usize), (reference.size - 8192, 4096)];
    let mut originals = Vec::new();
    for (i, &(offset, len)) in spots.iter().enumerate() {
        let mut original = vec![0u8; len];
        disk.read_exact_at(part.offset + offset, &mut original)?;
        let pattern: Vec<u8> = (0..len).map(|k| (k as u8).wrapping_mul(31).wrapping_add(i as u8 + 1)).collect();
        disk.write_all_at(part.offset + offset, &pattern)?;
        let mut back = vec![0u8; len];
        disk.read_exact_at(part.offset + offset, &mut back)?;
        check(back == pattern, "写进去的数据能原样读回")?;
        // 写入点前后的数据不能受影响。
        let mut around = vec![0u8; 4096];
        let mut expect = vec![0u8; 4096];
        disk.read_exact_at(part.offset + offset - 4096, &mut around)?;
        reference.read(offset - 4096, &mut expect)?;
        check(around == expect, "写入点之前的 4 KiB 没有被波及")?;
        println!("super 偏移 {offset}: 写入 {len} 字节并读回一致");
        originals.push(original);
    }
    disk.flush()?;
    check(file_fingerprint(&image)? == before, "写入之后 super.img 文件的长度和内容指纹都没变")?;
    println!("super.img 本身没有变化（{} 字节，指纹 {:#018x}）；写入落在 {}", before.0, before.1, instance.join("super.cow").display());

    // 把原来的内容写回去，让实例保持干净。
    for (&(offset, _), original) in spots.iter().zip(&originals) {
        disk.write_all_at(part.offset + offset, original)?;
    }
    disk.flush()?;
    let mut got = vec![0u8; 16384];
    let mut expect = vec![0u8; 16384];
    for &(offset, _) in &spots {
        let start = (offset - 4096).min(reference.size - 16384);
        disk.read_exact_at(part.offset + start, &mut got)?;
        reference.read(start, &mut expect)?;
        check(got == expect, "恢复之后这一段又与镜像一致")?;
    }
    println!("已恢复原内容");
    Ok(())
}
