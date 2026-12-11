//! 安卓启动镜像：`boot.img`、`init_boot.img`（同一种格式）和 `vendor_boot.img`。
//!
//! 只支持头部第 3、4 版，也就是 GKI 时代（Android 11 起）的布局；更老的版本字段位置
//! 完全不同，现在的 Cuttlefish 镜像里也见不到。字段偏移来自 AOSP 的
//! `system/tools/mkbootimg/include/bootimg/bootimg.h`。
//!
//! 一个镜像几十 MiB，但其中大半是填充；这里只读头部和用得到的几段，不把整个文件读进内存。

use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::{Error, Result};

pub const BOOT_MAGIC: &[u8; 8] = b"ANDROID!";
pub const VENDOR_BOOT_MAGIC: &[u8; 8] = b"VNDRBOOT";

/// boot / init_boot 第 3、4 版的页大小是写死的。
const BOOT_PAGE: u64 = 4096;
const BOOT_HEADER_V3: u32 = 1580;
const BOOT_HEADER_V4: u32 = 1584;
const VENDOR_HEADER_V3: u32 = 2112;
const VENDOR_HEADER_V4: u32 = 2128;
const VENDOR_TABLE_ENTRY_V4: u32 = 108;

fn u32_at(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(buf[at..at + 4].try_into().unwrap())
}

fn u64_at(buf: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(buf[at..at + 8].try_into().unwrap())
}

/// 定长字段里以 NUL 结尾的字符串。
fn c_string(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn align_up(value: u64, align: u64) -> u64 {
    value.div_ceil(align) * align
}

/// 读出文件里的一段。长度来自镜像头，先和文件长度对一下再分配内存：
/// 头部损坏的镜像不该让我们去申请几个 GiB。
fn read_section<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    what: &'static str,
    offset: u64,
    size: u64,
) -> Result<Vec<u8>> {
    if offset.checked_add(size).is_none_or(|end| end > file_len) {
        return Err(Error::Truncated { what, offset, size, file_len });
    }
    let mut data = vec![0u8; size as usize];
    reader.seek(SeekFrom::Start(offset))?;
    reader.read_exact(&mut data)?;
    Ok(data)
}

/// 头部里的 `os_version` 字段：安卓版本号和安全补丁月份压在一个 32 位数里。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OsVersion(pub u32);

impl OsVersion {
    /// (主版本, 次版本, 修订号)。
    pub fn version(self) -> (u32, u32, u32) {
        let v = self.0 >> 11;
        ((v >> 14) & 0x7f, (v >> 7) & 0x7f, v & 0x7f)
    }

    /// 安全补丁级别：(年, 月)。
    pub fn patch_level(self) -> (u32, u32) {
        let p = self.0 & 0x7ff;
        (2000 + (p >> 4), p & 0xf)
    }
}

impl fmt::Display for OsVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ((a, b, c), (year, month)) = (self.version(), self.patch_level());
        write!(f, "{a}.{b}.{c}（补丁 {year}-{month:02}）")
    }
}

/// 内核镜像的封装格式，按开头的魔数判断。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelFormat {
    /// 未压缩的 arm64 `Image`。
    Arm64Image,
    /// x86 的 bzImage。
    X86BzImage,
    Gzip,
    /// LZ4 legacy 格式（`lz4 -l`，安卓的 `Image.lz4` 用的就是它）。
    Lz4Legacy,
    /// LZ4 frame 格式。
    Lz4Frame,
    /// EFI zboot（`vmlinuz.efi`）。
    EfiZboot,
    Unknown,
}

impl KernelFormat {
    pub fn detect(data: &[u8]) -> KernelFormat {
        // 先认未压缩的：arm64 Image 带 EFI 桩时也是以 "MZ" 开头的。
        if data.len() >= 64 && &data[56..60] == b"ARM\x64" {
            KernelFormat::Arm64Image
        } else if data.len() >= 0x206 && &data[0x202..0x206] == b"HdrS" {
            KernelFormat::X86BzImage
        } else if data.starts_with(&[0x1f, 0x8b]) {
            KernelFormat::Gzip
        } else if data.starts_with(&[0x02, 0x21, 0x4c, 0x18]) {
            KernelFormat::Lz4Legacy
        } else if data.starts_with(&[0x04, 0x22, 0x4d, 0x18]) {
            KernelFormat::Lz4Frame
        } else if data.len() >= 8 && data.starts_with(b"MZ") && &data[4..8] == b"zimg" {
            KernelFormat::EfiZboot
        } else {
            KernelFormat::Unknown
        }
    }

    /// 是不是 LZ4 压缩的——机器模型现有的加载器不认这两种，需要先解压。
    pub fn is_lz4(self) -> bool {
        matches!(self, KernelFormat::Lz4Legacy | KernelFormat::Lz4Frame)
    }
}

impl fmt::Display for KernelFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            KernelFormat::Arm64Image => "arm64 Image（未压缩）",
            KernelFormat::X86BzImage => "x86 bzImage",
            KernelFormat::Gzip => "gzip",
            KernelFormat::Lz4Legacy => "LZ4（legacy 格式）",
            KernelFormat::Lz4Frame => "LZ4（frame 格式）",
            KernelFormat::EfiZboot => "EFI zboot",
            KernelFormat::Unknown => "未知",
        })
    }
}

/// ramdisk 的压缩格式（只用于展示；解压是客户机内核自己的事）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RamdiskFormat {
    Lz4Legacy,
    Lz4Frame,
    Gzip,
    /// 未压缩的 cpio（newc）。
    Cpio,
    Unknown,
}

impl RamdiskFormat {
    pub fn detect(data: &[u8]) -> RamdiskFormat {
        if data.starts_with(&[0x02, 0x21, 0x4c, 0x18]) {
            RamdiskFormat::Lz4Legacy
        } else if data.starts_with(&[0x04, 0x22, 0x4d, 0x18]) {
            RamdiskFormat::Lz4Frame
        } else if data.starts_with(&[0x1f, 0x8b]) {
            RamdiskFormat::Gzip
        } else if data.starts_with(b"07070") {
            RamdiskFormat::Cpio
        } else {
            RamdiskFormat::Unknown
        }
    }
}

impl fmt::Display for RamdiskFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RamdiskFormat::Lz4Legacy => "LZ4（legacy 格式）",
            RamdiskFormat::Lz4Frame => "LZ4（frame 格式）",
            RamdiskFormat::Gzip => "gzip",
            RamdiskFormat::Cpio => "cpio（未压缩）",
            RamdiskFormat::Unknown => "未知",
        })
    }
}

/// `boot.img` 或 `init_boot.img`（头部第 3、4 版）。
///
/// 布局：一页头部，然后是内核、ramdisk、（第 4 版）签名，各自补齐到 4096 字节。
/// GKI 的 `boot.img` 只有内核，通用 ramdisk 在 `init_boot.img` 里。
#[derive(Clone)]
pub struct BootImage {
    pub header_version: u32,
    pub header_size: u32,
    pub os_version: OsVersion,
    pub cmdline: String,
    /// 第 4 版才有的启动签名长度，第 3 版为 0。
    pub signature_size: u32,
    /// 内核，原样的字节（可能是压缩的，见 [`BootImage::kernel_format`]）；没有则为空。
    pub kernel: Vec<u8>,
    pub kernel_offset: u64,
    pub ramdisk: Vec<u8>,
    pub ramdisk_offset: u64,
}

impl BootImage {
    pub fn open(path: impl AsRef<Path>) -> Result<BootImage> {
        let path = path.as_ref();
        let mut file = File::open(path).map_err(Error::io(path))?;
        BootImage::read(&mut file).map_err(|e| match e {
            Error::Read(source) => Error::Io { path: path.into(), source },
            other => other,
        })
    }

    pub fn read<R: Read + Seek>(reader: &mut R) -> Result<BootImage> {
        let file_len = reader.seek(SeekFrom::End(0))?;
        let header = read_section(reader, file_len, "头部", 0, BOOT_HEADER_V4 as u64)?;
        if &header[0..8] != BOOT_MAGIC {
            return Err(Error::BadMagic("安卓启动镜像（boot / init_boot）"));
        }
        let header_version = u32_at(&header, 40);
        let expected_size = match header_version {
            3 => BOOT_HEADER_V3,
            4 => BOOT_HEADER_V4,
            version => return Err(Error::UnsupportedVersion { kind: "启动镜像", version }),
        };
        let header_size = u32_at(&header, 20);
        if header_size != expected_size {
            return Err(Error::BadHeader(format!(
                "第 {header_version} 版头部应为 {expected_size} 字节，镜像里写的是 {header_size}"
            )));
        }
        let (kernel_size, ramdisk_size) = (u32_at(&header, 8) as u64, u32_at(&header, 12) as u64);
        let kernel_offset = BOOT_PAGE;
        let ramdisk_offset = kernel_offset + align_up(kernel_size, BOOT_PAGE);
        Ok(BootImage {
            header_version,
            header_size,
            os_version: OsVersion(u32_at(&header, 16)),
            cmdline: c_string(&header[44..44 + 1536]),
            signature_size: if header_version >= 4 { u32_at(&header, 1580) } else { 0 },
            kernel: read_section(reader, file_len, "内核", kernel_offset, kernel_size)?,
            kernel_offset,
            ramdisk: read_section(reader, file_len, "ramdisk", ramdisk_offset, ramdisk_size)?,
            ramdisk_offset,
        })
    }

    pub fn kernel_format(&self) -> KernelFormat {
        KernelFormat::detect(&self.kernel)
    }
}

impl fmt::Debug for BootImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 内核和 ramdisk 动辄几十 MiB，只打印长度。
        f.debug_struct("BootImage")
            .field("header_version", &self.header_version)
            .field("header_size", &self.header_size)
            .field("os_version", &self.os_version)
            .field("cmdline", &self.cmdline)
            .field("signature_size", &self.signature_size)
            .field("kernel_len", &self.kernel.len())
            .field("kernel_offset", &self.kernel_offset)
            .field("ramdisk_len", &self.ramdisk.len())
            .field("ramdisk_offset", &self.ramdisk_offset)
            .finish()
    }
}

/// vendor ramdisk 片段的用途。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VendorRamdiskKind {
    None,
    Platform,
    Recovery,
    Dlkm,
    Other(u32),
}

/// `vendor_boot.img` 第 4 版的 ramdisk 表里的一项：整段 vendor ramdisk 中的一个片段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VendorRamdiskEntry {
    pub size: u32,
    /// 相对 vendor ramdisk 段开头的偏移。
    pub offset: u32,
    pub kind: VendorRamdiskKind,
    pub name: String,
    pub board_id: [u32; 16],
}

/// `vendor_boot.img`（头部第 3、4 版）。
///
/// 布局：头部、vendor ramdisk、dtb、（第 4 版）ramdisk 表、bootconfig，各自补齐到
/// 头部里写明的页大小。
#[derive(Clone)]
pub struct VendorBootImage {
    pub header_version: u32,
    pub header_size: u32,
    pub page_size: u32,
    pub kernel_addr: u32,
    pub ramdisk_addr: u32,
    pub tags_addr: u32,
    pub dtb_addr: u64,
    /// 产品名（常为空）。
    pub name: String,
    pub cmdline: String,
    /// 整段 vendor ramdisk：各片段首尾相接，可以原样拼在通用 ramdisk 前面。
    pub ramdisk: Vec<u8>,
    pub ramdisk_offset: u64,
    pub dtb: Vec<u8>,
    pub dtb_offset: u64,
    /// 第 4 版的 ramdisk 表；第 3 版为空。
    pub ramdisk_table: Vec<VendorRamdiskEntry>,
    pub ramdisk_table_offset: u64,
    /// 镜像自带的 bootconfig 文本（没有尾部）；第 3 版为空。
    pub bootconfig: Vec<u8>,
    pub bootconfig_offset: u64,
}

impl VendorBootImage {
    pub fn open(path: impl AsRef<Path>) -> Result<VendorBootImage> {
        let path = path.as_ref();
        let mut file = File::open(path).map_err(Error::io(path))?;
        VendorBootImage::read(&mut file).map_err(|e| match e {
            Error::Read(source) => Error::Io { path: path.into(), source },
            other => other,
        })
    }

    pub fn read<R: Read + Seek>(reader: &mut R) -> Result<VendorBootImage> {
        let file_len = reader.seek(SeekFrom::End(0))?;
        let mut header = read_section(reader, file_len, "头部", 0, VENDOR_HEADER_V3 as u64)?;
        if &header[0..8] != VENDOR_BOOT_MAGIC {
            return Err(Error::BadMagic("vendor_boot 镜像"));
        }
        let header_version = u32_at(&header, 8);
        let expected_size = match header_version {
            3 => VENDOR_HEADER_V3,
            4 => VENDOR_HEADER_V4,
            version => return Err(Error::UnsupportedVersion { kind: "vendor_boot 镜像", version }),
        };
        if header_version >= 4 {
            header = read_section(reader, file_len, "头部", 0, VENDOR_HEADER_V4 as u64)?;
        }
        let header_size = u32_at(&header, 2096);
        if header_size != expected_size {
            return Err(Error::BadHeader(format!(
                "第 {header_version} 版头部应为 {expected_size} 字节，镜像里写的是 {header_size}"
            )));
        }
        let page_size = u32_at(&header, 12);
        if !page_size.is_power_of_two() || !(512..=1 << 20).contains(&page_size) {
            return Err(Error::BadHeader(format!("页大小 {page_size} 不合法")));
        }
        let page = page_size as u64;
        let (ramdisk_size, dtb_size) = (u32_at(&header, 24) as u64, u32_at(&header, 2100) as u64);
        let (table_size, entry_count, entry_size, bootconfig_size) = if header_version >= 4 {
            (u32_at(&header, 2112) as u64, u32_at(&header, 2116), u32_at(&header, 2120), u32_at(&header, 2124) as u64)
        } else {
            (0, 0, 0, 0)
        };

        let ramdisk_offset = align_up(expected_size as u64, page);
        let dtb_offset = ramdisk_offset + align_up(ramdisk_size, page);
        let ramdisk_table_offset = dtb_offset + align_up(dtb_size, page);
        let bootconfig_offset = ramdisk_table_offset + align_up(table_size, page);

        let mut ramdisk_table = Vec::new();
        if entry_count > 0 {
            // 表项以后可能加长，但不会比第 4 版定义的更短。
            if entry_size < VENDOR_TABLE_ENTRY_V4 || entry_count as u64 * entry_size as u64 > table_size {
                return Err(Error::BadHeader(format!(
                    "ramdisk 表：{entry_count} 项 × {entry_size} 字节，与表的总长 {table_size} 对不上"
                )));
            }
            let table = read_section(reader, file_len, "ramdisk 表", ramdisk_table_offset, table_size)?;
            for raw in table.chunks_exact(entry_size as usize).take(entry_count as usize) {
                let (size, offset) = (u32_at(raw, 0), u32_at(raw, 4));
                if offset as u64 + size as u64 > ramdisk_size {
                    return Err(Error::BadHeader(format!(
                        "ramdisk 表里的片段（偏移 {offset}，长 {size}）超出了 vendor ramdisk（{ramdisk_size} 字节）"
                    )));
                }
                let mut board_id = [0u32; 16];
                for (i, id) in board_id.iter_mut().enumerate() {
                    *id = u32_at(raw, 44 + 4 * i);
                }
                ramdisk_table.push(VendorRamdiskEntry {
                    size,
                    offset,
                    kind: match u32_at(raw, 8) {
                        0 => VendorRamdiskKind::None,
                        1 => VendorRamdiskKind::Platform,
                        2 => VendorRamdiskKind::Recovery,
                        3 => VendorRamdiskKind::Dlkm,
                        other => VendorRamdiskKind::Other(other),
                    },
                    name: c_string(&raw[12..44]),
                    board_id,
                });
            }
        }

        Ok(VendorBootImage {
            header_version,
            header_size,
            page_size,
            kernel_addr: u32_at(&header, 16),
            ramdisk_addr: u32_at(&header, 20),
            tags_addr: u32_at(&header, 2076),
            dtb_addr: u64_at(&header, 2104),
            name: c_string(&header[2080..2096]),
            cmdline: c_string(&header[28..28 + 2048]),
            ramdisk: read_section(reader, file_len, "vendor ramdisk", ramdisk_offset, ramdisk_size)?,
            ramdisk_offset,
            dtb: read_section(reader, file_len, "dtb", dtb_offset, dtb_size)?,
            dtb_offset,
            ramdisk_table,
            ramdisk_table_offset,
            bootconfig: read_section(reader, file_len, "bootconfig", bootconfig_offset, bootconfig_size)?,
            bootconfig_offset,
        })
    }
}

impl fmt::Debug for VendorBootImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VendorBootImage")
            .field("header_version", &self.header_version)
            .field("header_size", &self.header_size)
            .field("page_size", &self.page_size)
            .field("name", &self.name)
            .field("cmdline", &self.cmdline)
            .field("ramdisk_len", &self.ramdisk.len())
            .field("ramdisk_offset", &self.ramdisk_offset)
            .field("dtb_len", &self.dtb.len())
            .field("dtb_offset", &self.dtb_offset)
            .field("ramdisk_table", &self.ramdisk_table)
            .field("ramdisk_table_offset", &self.ramdisk_table_offset)
            .field("bootconfig", &String::from_utf8_lossy(&self.bootconfig))
            .field("bootconfig_offset", &self.bootconfig_offset)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{boot_image, vendor_boot_image, VendorSpec};
    use std::io::Cursor;

    fn arm64_kernel(len: usize) -> Vec<u8> {
        let mut k: Vec<u8> = (0..len).map(|i| (i * 7 + 3) as u8).collect();
        k[0..2].copy_from_slice(b"MZ");
        k[56..60].copy_from_slice(b"ARM\x64");
        k
    }

    #[test]
    fn parses_boot_v4_with_kernel_and_ramdisk() {
        let kernel = arm64_kernel(10_000);
        let ramdisk = b"\x02\x21\x4c\x18 generic ramdisk".to_vec();
        let bytes = boot_image(4, &kernel, &ramdisk, "quiet", 0x2200_01ac);
        let img = BootImage::read(&mut Cursor::new(&bytes)).unwrap();
        assert_eq!((img.header_version, img.header_size), (4, 1584));
        assert_eq!(img.kernel, kernel);
        assert_eq!(img.kernel_offset, 4096);
        assert_eq!(img.ramdisk, ramdisk);
        assert_eq!(img.ramdisk_offset, 4096 + 12288, "ramdisk 紧跟在补齐到整页的内核后面");
        assert_eq!(img.cmdline, "quiet");
        assert_eq!(img.kernel_format(), KernelFormat::Arm64Image);
        assert_eq!(RamdiskFormat::detect(&img.ramdisk), RamdiskFormat::Lz4Legacy);
        assert_eq!(img.os_version.version(), (17, 0, 0));
        assert_eq!(img.os_version.patch_level(), (2026, 12));
        assert_eq!(img.os_version.to_string(), "17.0.0（补丁 2026-12）");
        // Debug 输出里只有长度，不会把几十 MiB 的内核打出来。
        assert!(format!("{img:?}").len() < 400);
    }

    #[test]
    fn parses_init_boot_and_v3() {
        // init_boot：没有内核，ramdisk 直接在第二页。
        let ramdisk = vec![0xabu8; 5000];
        let img = BootImage::read(&mut Cursor::new(boot_image(4, &[], &ramdisk, "", 0))).unwrap();
        assert!(img.kernel.is_empty());
        assert_eq!((img.ramdisk_offset, img.ramdisk.len()), (4096, 5000));
        assert_eq!(img.kernel_format(), KernelFormat::Unknown);
        // 第 3 版：头部少一个签名长度字段，其余相同。
        let v3 = BootImage::read(&mut Cursor::new(boot_image(3, &arm64_kernel(4096), &ramdisk, "a b", 0))).unwrap();
        assert_eq!((v3.header_version, v3.header_size, v3.signature_size), (3, 1580, 0));
        assert_eq!((v3.kernel.len(), v3.ramdisk_offset, v3.cmdline.as_str()), (4096, 8192, "a b"));
    }

    #[test]
    fn rejects_bad_boot_images() {
        let good = boot_image(4, &arm64_kernel(8000), b"rd", "", 0);
        let read = |bytes: Vec<u8>| BootImage::read(&mut Cursor::new(bytes));

        let mut bad_magic = good.clone();
        bad_magic[0] = b'X';
        assert!(matches!(read(bad_magic), Err(Error::BadMagic(_))));

        let mut old = good.clone();
        old[40..44].copy_from_slice(&2u32.to_le_bytes());
        assert!(matches!(read(old), Err(Error::UnsupportedVersion { version: 2, .. })));

        // 文件在内核中间被截断。
        assert!(matches!(read(good[..6000].to_vec()), Err(Error::Truncated { what: "内核", .. })));
        // 头部里的长度大得离谱：报错，而不是去分配 4 GiB。
        let mut huge = good.clone();
        huge[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(read(huge), Err(Error::Truncated { what: "ramdisk", .. })));
        // 比头部还短。
        assert!(matches!(read(good[..100].to_vec()), Err(Error::Truncated { what: "头部", .. })));
        // header_size 与版本不符。
        let mut wrong_size = good.clone();
        wrong_size[20..24].copy_from_slice(&1580u32.to_le_bytes());
        assert!(matches!(read(wrong_size), Err(Error::BadHeader(_))));
        assert!(read(good).is_ok());
    }

    #[test]
    fn parses_vendor_boot_v4() {
        let spec = VendorSpec {
            page_size: 2048,
            cmdline: "console=none bootconfig",
            fragments: &[(1, "", b"platform ramdisk bytes"), (3, "dlkm", &[0x5a; 3000])],
            dtb: b"\xd0\x0d\xfe\xed fake dtb",
            bootconfig: b"androidboot.hardware=cutf_cvm\n",
        };
        let bytes = vendor_boot_image(&spec);
        let img = VendorBootImage::read(&mut Cursor::new(&bytes)).unwrap();
        assert_eq!((img.header_version, img.header_size, img.page_size), (4, 2128, 2048));
        assert_eq!(img.cmdline, "console=none bootconfig");
        // 头部 2128 字节占两页（2048 一页），ramdisk 从 4096 开始。
        assert_eq!(img.ramdisk_offset, 4096);
        let mut whole = b"platform ramdisk bytes".to_vec();
        whole.extend_from_slice(&[0x5a; 3000]);
        assert_eq!(img.ramdisk, whole);
        assert_eq!(img.dtb_offset, 4096 + 4096, "3022 字节的 ramdisk 占两页");
        assert_eq!(img.dtb, spec.dtb);
        assert_eq!(img.ramdisk_table_offset, img.dtb_offset + 2048);
        assert_eq!(img.bootconfig_offset, img.ramdisk_table_offset + 2048);
        assert_eq!(img.bootconfig, spec.bootconfig);
        assert_eq!(img.ramdisk_table.len(), 2);
        let (first, second) = (&img.ramdisk_table[0], &img.ramdisk_table[1]);
        assert_eq!((first.kind, first.offset, first.size), (VendorRamdiskKind::Platform, 0, 22));
        assert_eq!((second.kind, second.offset, second.size), (VendorRamdiskKind::Dlkm, 22, 3000));
        assert_eq!((first.name.as_str(), second.name.as_str()), ("", "dlkm"));
        assert_eq!(second.board_id, [0; 16]);
        assert!(format!("{img:?}").contains("cutf_cvm"));

        // 换一个页大小，各段的位置跟着变。
        let bytes = vendor_boot_image(&VendorSpec { page_size: 4096, ..spec });
        let img = VendorBootImage::read(&mut Cursor::new(bytes)).unwrap();
        assert_eq!((img.ramdisk_offset, img.dtb_offset, img.bootconfig_offset), (4096, 8192, 16384));
        assert_eq!(img.bootconfig, spec.bootconfig);
    }

    #[test]
    fn rejects_bad_vendor_boot_images() {
        let spec = VendorSpec {
            page_size: 2048,
            cmdline: "",
            fragments: &[(1, "", &[1; 100])],
            dtb: &[2; 10],
            bootconfig: b"a=b\n",
        };
        let good = vendor_boot_image(&spec);
        let read = |bytes: Vec<u8>| VendorBootImage::read(&mut Cursor::new(bytes));

        assert!(matches!(read(boot_image(4, &[], b"x", "", 0)), Err(Error::BadMagic(_))));
        let mut v2 = good.clone();
        v2[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert!(matches!(read(v2), Err(Error::UnsupportedVersion { version: 2, .. })));
        let mut page = good.clone();
        page[12..16].copy_from_slice(&3000u32.to_le_bytes());
        assert!(matches!(read(page), Err(Error::BadHeader(_))));
        // 片段超出 ramdisk。
        let mut entry = good.clone();
        let table_at = 4096 + 2048 + 2048;
        entry[table_at..table_at + 4].copy_from_slice(&101u32.to_le_bytes());
        assert!(matches!(read(entry), Err(Error::BadHeader(_))));
        // bootconfig 被截断。
        assert!(matches!(read(good[..good.len() - 2048].to_vec()), Err(Error::Truncated { what: "bootconfig", .. })));
        assert!(read(good).is_ok());
    }

    #[test]
    fn detects_kernel_formats() {
        assert_eq!(KernelFormat::detect(&arm64_kernel(64)), KernelFormat::Arm64Image);
        assert_eq!(KernelFormat::detect(&[0x1f, 0x8b, 8, 0]), KernelFormat::Gzip);
        assert_eq!(KernelFormat::detect(&[0x02, 0x21, 0x4c, 0x18, 0]), KernelFormat::Lz4Legacy);
        assert_eq!(KernelFormat::detect(&[0x04, 0x22, 0x4d, 0x18, 0]), KernelFormat::Lz4Frame);
        assert!(KernelFormat::Lz4Legacy.is_lz4() && KernelFormat::Lz4Frame.is_lz4() && !KernelFormat::Gzip.is_lz4());
        let mut bz = vec![0u8; 0x300];
        bz[0x202..0x206].copy_from_slice(b"HdrS");
        assert_eq!(KernelFormat::detect(&bz), KernelFormat::X86BzImage);
        let mut zboot = vec![0u8; 64];
        zboot[0..2].copy_from_slice(b"MZ");
        zboot[4..8].copy_from_slice(b"zimg");
        assert_eq!(KernelFormat::detect(&zboot), KernelFormat::EfiZboot);
        assert_eq!(KernelFormat::detect(b"hello"), KernelFormat::Unknown);
        assert_eq!(KernelFormat::detect(&[]), KernelFormat::Unknown);
        assert_eq!(RamdiskFormat::detect(b"070701..."), RamdiskFormat::Cpio);
        assert_eq!(RamdiskFormat::detect(&[0x1f, 0x8b]), RamdiskFormat::Gzip);
    }
}
