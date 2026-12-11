//! 把 arm64 Linux 内核、initrd、设备树放进客户机内存。
//!
//! 支持的内核格式：
//! - 裸 `Image`
//! - gzip 压缩的 `Image.gz`
//! - EFI zboot（`vmlinuz.efi`，发行版内核常见）里的 gzip 负载

use std::io::Read;

use crate::mem::{GuestMemory, MemError};

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("不是 arm64 Linux 内核镜像（缺少 ARM\\x64 魔数）")]
    NotArm64Image,
    #[error("内核解压失败: {0}")]
    Decompress(std::io::Error),
    #[error("不支持的 EFI zboot 压缩方式: {0}")]
    UnsupportedZboot(String),
    #[error("内存不够放下内核、initrd 和设备树（需要 {need:#x}，可用 {have:#x}）")]
    TooSmall { need: u64, have: u64 },
    #[error("设备树超过 2MB")]
    FdtTooLarge,
    #[error(transparent)]
    Mem(#[from] MemError),
}

const ARM64_MAGIC: &[u8; 4] = b"ARM\x64";
const SZ_2M: u64 = 2 << 20;

/// 内核装好之后的位置信息。
#[derive(Clone, Copy, Debug)]
pub struct Loaded {
    /// 第一个 vCPU 的入口地址。
    pub entry: u64,
    /// 内核（含 BSS）占用的末尾，之后的内存可以放 initrd。
    pub kernel_end: u64,
}

fn align_up(v: u64, a: u64) -> u64 {
    v.div_ceil(a) * a
}

/// 把各种封装剥掉，得到裸的 arm64 `Image`。
pub fn unpack_kernel(data: &[u8]) -> Result<Vec<u8>, LoadError> {
    if is_image(data) {
        return Ok(data.to_vec());
    }
    // gzip
    if data.starts_with(&[0x1f, 0x8b]) {
        let image = gunzip(data)?;
        return if is_image(&image) { Ok(image) } else { Err(LoadError::NotArm64Image) };
    }
    // EFI zboot：MZ 头，偏移 4 处是 "zimg"，随后是负载偏移、长度，偏移 0x18 处是压缩算法名。
    if data.len() > 0x40 && data.starts_with(b"MZ") && &data[4..8] == b"zimg" {
        let off = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(data[12..16].try_into().unwrap()) as usize;
        let algo: String =
            data[0x18..0x20].iter().take_while(|b| **b != 0).map(|b| *b as char).collect();
        let payload = data.get(off..off.saturating_add(len)).ok_or(LoadError::NotArm64Image)?;
        if algo != "gzip" {
            return Err(LoadError::UnsupportedZboot(algo));
        }
        let image = gunzip(payload)?;
        return if is_image(&image) { Ok(image) } else { Err(LoadError::NotArm64Image) };
    }
    Err(LoadError::NotArm64Image)
}

fn is_image(data: &[u8]) -> bool {
    data.len() >= 64 && &data[0x38..0x3c] == ARM64_MAGIC
}

fn gunzip(data: &[u8]) -> Result<Vec<u8>, LoadError> {
    let mut out = Vec::with_capacity(data.len() * 3);
    flate2::read::MultiGzDecoder::new(data).read_to_end(&mut out).map_err(LoadError::Decompress)?;
    Ok(out)
}

/// 把裸 `Image` 拷进内存。
pub fn load_kernel(mem: &GuestMemory, image: &[u8]) -> Result<Loaded, LoadError> {
    if !is_image(image) {
        return Err(LoadError::NotArm64Image);
    }
    let text_offset = u64::from_le_bytes(image[8..16].try_into().unwrap());
    let image_size = u64::from_le_bytes(image[16..24].try_into().unwrap());
    // image_size 为 0 的是 3.17 之前的老内核，按约定偏移固定为 0x80000。
    let (text_offset, mem_size) = if image_size == 0 {
        (0x80000, image.len() as u64)
    } else {
        (text_offset, image_size.max(image.len() as u64))
    };
    let base = align_up(mem.base(), SZ_2M) + text_offset;
    let end = base + mem_size;
    if end > mem.end() {
        return Err(LoadError::TooSmall { need: end - mem.base(), have: mem.len() as u64 });
    }
    mem.write(base, image)?;
    Ok(Loaded { entry: base, kernel_end: end })
}

/// initrd 和设备树的安放位置。
#[derive(Clone, Copy, Debug)]
pub struct Placement {
    pub initrd: Option<(u64, u64)>,
    pub fdt_addr: u64,
}

/// 在内核之后依次安排 initrd 和设备树的位置（都按 2MB 对齐）。
pub fn place_after_kernel(mem: &GuestMemory, kernel_end: u64, initrd_len: u64) -> Result<Placement, LoadError> {
    let mut cursor = align_up(kernel_end, SZ_2M);
    let initrd = if initrd_len > 0 {
        let start = cursor;
        cursor = align_up(start + initrd_len, SZ_2M);
        Some((start, start + initrd_len))
    } else {
        None
    };
    let fdt_addr = cursor;
    let need = fdt_addr + SZ_2M;
    if need > mem.end() {
        return Err(LoadError::TooSmall { need: need - mem.base(), have: mem.len() as u64 });
    }
    Ok(Placement { initrd, fdt_addr })
}

pub fn write_fdt(mem: &GuestMemory, addr: u64, blob: &[u8]) -> Result<(), LoadError> {
    if blob.len() as u64 > SZ_2M {
        return Err(LoadError::FdtTooLarge);
    }
    Ok(mem.write(addr, blob)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn fake_image(text_offset: u64, image_size: u64) -> Vec<u8> {
        let mut img = vec![0u8; 4096];
        img[8..16].copy_from_slice(&text_offset.to_le_bytes());
        img[16..24].copy_from_slice(&image_size.to_le_bytes());
        img[0x38..0x3c].copy_from_slice(ARM64_MAGIC);
        img[100] = 0xab;
        img
    }

    #[test]
    fn loads_raw_image_at_text_offset() {
        let mem = GuestMemory::new(0x4000_0000, 64 << 20).unwrap();
        let loaded = load_kernel(&mem, &fake_image(0, 0x10_0000)).unwrap();
        assert_eq!(loaded.entry, 0x4000_0000);
        assert_eq!(loaded.kernel_end, 0x4010_0000);
        assert_eq!(mem.read_obj::<u8>(0x4000_0000 + 100).unwrap(), 0xab);
        let old = load_kernel(&mem, &fake_image(0, 0)).unwrap();
        assert_eq!(old.entry, 0x4008_0000);
    }

    #[test]
    fn unpacks_gzip_and_zboot() {
        let raw = fake_image(0, 0x2000);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&raw).unwrap();
        let gz = gz.finish().unwrap();
        assert_eq!(unpack_kernel(&gz).unwrap(), raw);

        let mut zboot = vec![0u8; 0x100];
        zboot[..2].copy_from_slice(b"MZ");
        zboot[4..8].copy_from_slice(b"zimg");
        zboot[8..12].copy_from_slice(&0x100u32.to_le_bytes());
        zboot[12..16].copy_from_slice(&(gz.len() as u32).to_le_bytes());
        zboot[0x18..0x1c].copy_from_slice(b"gzip");
        zboot.extend_from_slice(&gz);
        assert_eq!(unpack_kernel(&zboot).unwrap(), raw);

        assert!(matches!(unpack_kernel(b"not a kernel at all, definitely not, no way, nope, really not one"), Err(LoadError::NotArm64Image)));
    }

    #[test]
    fn places_initrd_and_fdt_without_overlap() {
        let mem = GuestMemory::new(0x4000_0000, 64 << 20).unwrap();
        let p = place_after_kernel(&mem, 0x4012_3456, 3 << 20).unwrap();
        assert_eq!(p.initrd, Some((0x4020_0000, 0x4050_0000)));
        assert_eq!(p.fdt_addr, 0x4060_0000);
        assert!(place_after_kernel(&mem, 0x4012_3456, 62 << 20).is_err());
    }
}
