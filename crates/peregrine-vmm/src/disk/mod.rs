//! 磁盘后端：virtio-blk 背后真正存数据的东西。
//!
//! 接口直接收「客户机内存里的若干段缓冲区」，后端用一次向量化系统调用把数据
//! 从文件读进客户机内存（或反过来），中间不经过任何主机侧的拷贝。
//!
//! 后端可以一层套一层，每一层都只是把请求换个偏移、原样交给下一层：
//! - [`FileDisk`]：一个 raw 镜像文件；
//! - [`SparseImage`]：把 Android sparse 镜像只读地呈现为展开后的 raw 盘；
//! - [`CowDisk`]：套在任意只读盘上的写时复制层，写入落到另一个文件里；
//! - [`CompositeDisk`]：把若干块盘拼成一块带 GPT 分区表的盘。

use std::io;
use std::path::Path;
use std::sync::Arc;

mod composite;
mod cow;
mod cursor;
mod file;
pub mod hostbench;
mod sparse;
#[cfg(test)]
mod testutil;

pub use composite::{CompositeDisk, Guid, Partition, PartitionInfo};
pub use cow::{CowDisk, CowOptions};
pub use file::FileDisk;
pub use sparse::SparseImage;

/// 一段主机可直接访问的缓冲区。布局与 POSIX `struct iovec` 相同，可以原样交给内核。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct IoBuf {
    pub ptr: *mut u8,
    pub len: usize,
}

pub trait Disk: Send + Sync + 'static {
    /// 字节数。
    fn size(&self) -> u64;

    fn read_only(&self) -> bool {
        false
    }

    /// 从 `offset` 起读满所有缓冲区。
    ///
    /// # Safety
    /// 每段缓冲区在调用期间必须是有效、可写的内存。
    unsafe fn read_at(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()>;

    /// 把所有缓冲区写到 `offset` 起的位置。
    ///
    /// # Safety
    /// 每段缓冲区在调用期间必须是有效、可读的内存。
    unsafe fn write_at(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()>;

    /// 把已写入的数据交给存储设备。
    fn flush(&self) -> io::Result<()>;

    /// 客户机说 `offset` 起 `len` 字节不再用了（virtio-blk 的 DISCARD，安卓删文件后 TRIM 时发）：
    /// 能把背后的空间还给主机就还掉。这只是提示——virtio 不承诺之后读回零，内容随便——
    /// 所以还不了的后端（只读盘、COW 层）什么都不做也是对的。
    fn discard(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }

    /// 读满一段主机侧的缓冲区。给镜像解析、导出、测试这类不在客户机 IO 路径上的调用方用，
    /// 省得它们自己拼 [`IoBuf`]、写 `unsafe`。
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        // 独占借用保证了这段内存在调用期间有效且可写。
        unsafe { self.read_at(offset, &[IoBuf { ptr: buf.as_mut_ptr(), len: buf.len() }]) }
    }

    /// 把一段主机侧的缓冲区整个写下去。用途同 [`Disk::read_exact_at`]。
    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        // 写路径只读这段内存；`IoBuf` 用 `*mut` 只是为了和 iovec 同布局。
        unsafe { self.write_at(offset, &[IoBuf { ptr: buf.as_ptr().cast_mut(), len: buf.len() }]) }
    }
}

/// 以只读方式打开一个镜像文件，自动识别格式：Android sparse 镜像用 [`SparseImage`]
/// 展开，其它一律当作 raw 镜像交给 [`FileDisk`]。
pub fn open_image(path: impl AsRef<Path>) -> io::Result<Arc<dyn Disk>> {
    let path = path.as_ref();
    Ok(if SparseImage::probe(path)? {
        Arc::new(SparseImage::open(path)?)
    } else {
        Arc::new(FileDisk::open(path, true)?)
    })
}

/// 请求里所有缓冲区的总字节数。
#[inline]
pub(crate) fn total_len(bufs: &[IoBuf]) -> u64 {
    bufs.iter().map(|b| b.len as u64).sum()
}

/// 检查 `[offset, offset + len)` 落在 `size` 字节的盘内，返回区间末尾。
///
/// 多层后端都要把请求换算成下层的偏移，越界的请求如果放过去，轻则读到别的分区，
/// 重则把文件写长，所以每一层入口都先过这一关。
#[inline]
pub(crate) fn check_range(offset: u64, len: u64, size: u64) -> io::Result<u64> {
    match offset.checked_add(len) {
        Some(end) if end <= size => Ok(end),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("访问越界：偏移 {offset:#x} 长度 {len:#x}，盘只有 {size:#x} 字节"),
        )),
    }
}

pub(crate) fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

pub(crate) fn write_denied(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, format!("{what}是只读的，不能写入"))
}

/// CRC-32（IEEE 802.3，GPT 和 zlib 用的那一种）。
///
/// 只在建分区表、读写覆盖文件头时算几十 KB 的数据，查表法足够，不值得为它引入依赖。
pub(crate) fn crc32(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
                k += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    !data.iter().fold(!0u32, |crc, &b| TABLE[((crc ^ b as u32) & 0xff) as usize] ^ (crc >> 8))
}

pub(crate) fn align_up(value: u64, align: u64) -> u64 {
    value.div_ceil(align) * align
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_known_vectors() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(&[0u8; 32]), 0x190a_55ad);
    }

    #[test]
    fn range_check_rejects_overflow_and_overrun() {
        assert_eq!(check_range(0, 512, 512).unwrap(), 512);
        assert_eq!(check_range(512, 0, 512).unwrap(), 512);
        assert!(check_range(1, 512, 512).is_err());
        assert!(check_range(u64::MAX, 2, u64::MAX).is_err());
    }
}
