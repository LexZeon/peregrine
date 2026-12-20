//! 各个后端的单元测试共用的小工具。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;

use super::{check_range, total_len, write_denied, Disk, IoBuf};

/// 测试用的临时目录，离开作用域时删除。
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("peregrine-disk-{tag}-{}-{seq}", std::process::id()));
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

/// 内存里的盘，记录被调用的次数，可以设成只读。
pub struct MemDisk {
    data: Mutex<Vec<u8>>,
    read_only: bool,
    pub reads: AtomicUsize,
    pub writes: AtomicUsize,
    pub flushes: AtomicUsize,
    /// 收到的 discard（偏移、长度）。
    pub discards: Mutex<Vec<(u64, u64)>>,
}

impl MemDisk {
    pub fn new(data: Vec<u8>, read_only: bool) -> MemDisk {
        MemDisk {
            data: Mutex::new(data),
            read_only,
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            flushes: AtomicUsize::new(0),
            discards: Mutex::new(Vec::new()),
        }
    }

    pub fn snapshot(&self) -> Vec<u8> {
        self.data.lock().unwrap().clone()
    }
}

impl Disk for MemDisk {
    fn size(&self) -> u64 {
        self.data.lock().unwrap().len() as u64
    }

    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        check_range(offset, len, self.size())?;
        self.discards.lock().unwrap().push((offset, len));
        Ok(())
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    unsafe fn read_at(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()> {
        let data = self.data.lock().unwrap();
        check_range(offset, total_len(bufs), data.len() as u64)?;
        self.reads.fetch_add(1, Ordering::Relaxed);
        let mut at = offset as usize;
        for b in bufs {
            std::ptr::copy_nonoverlapping(data[at..].as_ptr(), b.ptr, b.len);
            at += b.len;
        }
        Ok(())
    }

    unsafe fn write_at(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()> {
        if self.read_only {
            return Err(write_denied("测试盘"));
        }
        let mut data = self.data.lock().unwrap();
        check_range(offset, total_len(bufs), data.len() as u64)?;
        self.writes.fetch_add(1, Ordering::Relaxed);
        let mut at = offset as usize;
        for b in bufs {
            std::ptr::copy_nonoverlapping(b.ptr, data[at..].as_mut_ptr(), b.len);
            at += b.len;
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        self.flushes.fetch_add(1, Ordering::Relaxed);
        Ok(())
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

pub fn read_vec(disk: &dyn Disk, offset: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0xccu8; len];
    disk.read_exact_at(offset, &mut buf).unwrap();
    buf
}

/// 把 `mem` 切成一串缓冲区，长度按 `lens` 循环取，直到切完。
fn split(mem: &mut [u8], lens: &[usize]) -> Vec<IoBuf> {
    assert!(lens.iter().any(|&l| l > 0));
    let mut bufs = Vec::new();
    let mut at = 0;
    for &want in lens.iter().cycle() {
        if at == mem.len() {
            break;
        }
        let len = want.min(mem.len() - at);
        bufs.push(IoBuf { ptr: mem[at..].as_mut_ptr(), len });
        at += len;
    }
    bufs
}

/// 同 [`read_vec`]，但把一个请求拆成很多段缓冲区，用来检验后端对缓冲区边界的处理。
pub fn read_split(disk: &dyn Disk, offset: u64, len: usize, lens: &[usize]) -> Vec<u8> {
    let mut buf = vec![0xccu8; len];
    let bufs = split(&mut buf, lens);
    unsafe { disk.read_at(offset, &bufs) }.unwrap();
    buf
}

pub fn write_split(disk: &dyn Disk, offset: u64, data: &[u8], lens: &[usize]) -> io::Result<()> {
    let mut copy = data.to_vec();
    let bufs = split(&mut copy, lens);
    unsafe { disk.write_at(offset, &bufs) }
}
