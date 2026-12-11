//! 磁盘后端：virtio-blk 背后真正存数据的东西。
//!
//! 接口直接收「客户机内存里的若干段缓冲区」，后端用一次向量化系统调用把数据
//! 从文件读进客户机内存（或反过来），中间不经过任何主机侧的拷贝。

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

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
}

/// 直接用一个主机文件（raw 镜像）当磁盘。
pub struct FileDisk {
    file: File,
    size: u64,
    read_only: bool,
}

impl FileDisk {
    pub fn open(path: impl AsRef<Path>, read_only: bool) -> io::Result<FileDisk> {
        let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let size = file.metadata()?.len();
        Ok(FileDisk { file, size, read_only })
    }
}

impl Disk for FileDisk {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    unsafe fn read_at(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()> {
        os::rw_all(&self.file, bufs, offset, false)
    }

    unsafe fn write_at(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()> {
        os::rw_all(&self.file, bufs, offset, true)
    }

    fn flush(&self) -> io::Result<()> {
        os::flush(&self.file)
    }
}

#[cfg(unix)]
mod os {
    use super::IoBuf;
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;

    fn check(n: isize) -> Option<io::Result<usize>> {
        if n >= 0 {
            return Some(Ok(n as usize));
        }
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            None
        } else {
            Some(Err(e))
        }
    }

    pub unsafe fn rw_all(file: &File, bufs: &[IoBuf], offset: u64, write: bool) -> io::Result<()> {
        let fd = file.as_raw_fd();
        let total: usize = bufs.iter().map(|b| b.len).sum();
        if total == 0 {
            return Ok(());
        }
        // 快路径：一次系统调用搞定整个请求。
        let iov = bufs.as_ptr().cast::<libc::iovec>();
        let first = loop {
            let n = if write {
                libc::pwritev(fd, iov, bufs.len() as libc::c_int, offset as libc::off_t)
            } else {
                libc::preadv(fd, iov, bufs.len() as libc::c_int, offset as libc::off_t)
            };
            if let Some(r) = check(n) {
                break r?;
            }
        };
        if first == total {
            return Ok(());
        }
        // 慢路径：内核只完成了一部分，逐段补齐。
        let mut done = first;
        let mut skip = first;
        for b in bufs {
            if skip >= b.len {
                skip -= b.len;
                continue;
            }
            let mut p = b.ptr.add(skip);
            let mut left = b.len - skip;
            skip = 0;
            while left > 0 {
                let at = (offset + done as u64) as libc::off_t;
                let n = if write {
                    libc::pwrite(fd, p.cast(), left, at)
                } else {
                    libc::pread(fd, p.cast(), left, at)
                };
                let Some(r) = check(n) else { continue };
                let r = r?;
                if r == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                p = p.add(r);
                left -= r;
                done += r;
            }
        }
        Ok(())
    }

    pub fn flush(file: &File) -> io::Result<()> {
        // 用 fsync 而不是 macOS 上的 F_FULLFSYNC（Rust 的 sync_data 走后者）：后者每次要等
        // 存储设备清空自己的缓存，慢两个数量级。这里和 QEMU 的默认行为一致。
        loop {
            if let Some(r) = check(unsafe { libc::fsync(file.as_raw_fd()) } as isize) {
                return r.map(|_| ());
            }
        }
    }
}

#[cfg(windows)]
mod os {
    use super::IoBuf;
    use std::fs::File;
    use std::io;
    use std::os::windows::fs::FileExt;

    pub unsafe fn rw_all(file: &File, bufs: &[IoBuf], mut offset: u64, write: bool) -> io::Result<()> {
        for b in bufs {
            let mut done = 0usize;
            while done < b.len {
                // 这段内存与客户机共享；系统调用只是把它当作一段原始字节来填充或读取。
                let n = if write {
                    file.seek_write(std::slice::from_raw_parts(b.ptr.add(done), b.len - done), offset)?
                } else {
                    file.seek_read(std::slice::from_raw_parts_mut(b.ptr.add(done), b.len - done), offset)?
                };
                if n == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                done += n;
                offset += n as u64;
            }
        }
        Ok(())
    }

    pub fn flush(file: &File) -> io::Result<()> {
        file.sync_data()
    }
}
