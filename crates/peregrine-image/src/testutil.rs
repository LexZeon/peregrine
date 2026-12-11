//! 单元测试用的镜像生成器：照着格式定义从零拼出小样本，不依赖任何真实镜像。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// 测试用的临时目录，离开作用域时删除。
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("peregrine-image-{tag}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 可重复的伪随机字节。
pub fn noise(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
    (0..len)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 24) as u8
        })
        .collect()
}

fn pad_to(out: &mut Vec<u8>, align: usize) {
    out.resize(out.len().div_ceil(align) * align, 0);
}

fn put_u32(out: &mut [u8], at: usize, value: u32) {
    out[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// `boot.img` / `init_boot.img`，头部第 3 或第 4 版。
pub fn boot_image(version: u32, kernel: &[u8], ramdisk: &[u8], cmdline: &str, os_version: u32) -> Vec<u8> {
    let mut out = vec![0u8; 4096];
    out[0..8].copy_from_slice(b"ANDROID!");
    put_u32(&mut out, 8, kernel.len() as u32);
    put_u32(&mut out, 12, ramdisk.len() as u32);
    put_u32(&mut out, 16, os_version);
    put_u32(&mut out, 20, if version >= 4 { 1584 } else { 1580 });
    put_u32(&mut out, 40, version);
    out[44..44 + cmdline.len()].copy_from_slice(cmdline.as_bytes());
    out.extend_from_slice(kernel);
    pad_to(&mut out, 4096);
    out.extend_from_slice(ramdisk);
    pad_to(&mut out, 4096);
    out
}

#[derive(Clone, Copy)]
pub struct VendorSpec<'a> {
    pub page_size: u32,
    pub cmdline: &'a str,
    /// (类型, 名字, 内容)，依次拼成整段 vendor ramdisk。
    pub fragments: &'a [(u32, &'a str, &'a [u8])],
    pub dtb: &'a [u8],
    pub bootconfig: &'a [u8],
}

/// `vendor_boot.img`，头部第 4 版。
pub fn vendor_boot_image(spec: &VendorSpec) -> Vec<u8> {
    let page = spec.page_size as usize;
    let ramdisk: Vec<u8> = spec.fragments.iter().flat_map(|f| f.2.iter().copied()).collect();
    let mut table = Vec::new();
    let mut offset = 0u32;
    for &(kind, name, data) in spec.fragments {
        let mut entry = [0u8; 108];
        put_u32(&mut entry, 0, data.len() as u32);
        put_u32(&mut entry, 4, offset);
        put_u32(&mut entry, 8, kind);
        entry[12..12 + name.len()].copy_from_slice(name.as_bytes());
        table.extend_from_slice(&entry);
        offset += data.len() as u32;
    }

    let mut out = vec![0u8; 2128];
    out[0..8].copy_from_slice(b"VNDRBOOT");
    put_u32(&mut out, 8, 4);
    put_u32(&mut out, 12, spec.page_size);
    put_u32(&mut out, 16, 0x1000_8000);
    put_u32(&mut out, 20, 0x1100_0000);
    put_u32(&mut out, 24, ramdisk.len() as u32);
    out[28..28 + spec.cmdline.len()].copy_from_slice(spec.cmdline.as_bytes());
    put_u32(&mut out, 2076, 0x1000_0100);
    put_u32(&mut out, 2096, 2128);
    put_u32(&mut out, 2100, spec.dtb.len() as u32);
    put_u32(&mut out, 2112, table.len() as u32);
    put_u32(&mut out, 2116, spec.fragments.len() as u32);
    put_u32(&mut out, 2120, 108);
    put_u32(&mut out, 2124, spec.bootconfig.len() as u32);
    for section in [&ramdisk[..], spec.dtb, &table, spec.bootconfig] {
        pad_to(&mut out, page);
        out.extend_from_slice(section);
    }
    pad_to(&mut out, page);
    out
}

/// Android sparse 镜像：把 `expanded` 按 4096 字节分块，全零的块写成 DONT_CARE，
/// 其余写成 RAW。
pub fn sparse_image(expanded: &[u8]) -> Vec<u8> {
    const BLOCK: usize = 4096;
    assert_eq!(expanded.len() % BLOCK, 0);
    let mut body = Vec::new();
    let mut chunks = 0u32;
    for block in expanded.chunks(BLOCK) {
        let zero = block.iter().all(|&b| b == 0);
        body.extend_from_slice(&(if zero { 0xcac3u16 } else { 0xcac1 }).to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&(12 + if zero { 0 } else { BLOCK as u32 }).to_le_bytes());
        if !zero {
            body.extend_from_slice(block);
        }
        chunks += 1;
    }
    let mut out = Vec::new();
    out.extend_from_slice(&0xed26_ff3au32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&28u16.to_le_bytes());
    out.extend_from_slice(&12u16.to_le_bytes());
    out.extend_from_slice(&(BLOCK as u32).to_le_bytes());
    out.extend_from_slice(&((expanded.len() / BLOCK) as u32).to_le_bytes());
    out.extend_from_slice(&chunks.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&body);
    out
}
