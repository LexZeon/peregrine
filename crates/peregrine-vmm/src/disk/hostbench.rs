//! 主机文件系统的「写一块 + 刷盘」各要多久（`peregrine hv-bench` 用，不进客户机）。
//!
//! 客户机里一次 fsync 最终变成覆盖文件上的写入和刷盘。全新实例开机时写的几乎都是没写过的位置：
//! 稀疏文件里每次都要新分配空间、改文件系统的元数据，刷盘时元数据也得落盘。分开量写到新位置、
//! 覆盖已有位置、普通文件追加，以及不同的刷盘方式，才知道慢在哪一步。

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::time::Instant;

use super::file::{self, HostFile};

const BLOCK: usize = 4096;
const ROUNDS: u64 = 200;
/// 稀疏文件的大小，和安卓的数据盘差不多。
const SPARSE_LEN: u64 = 4 << 30;
/// 「新位置」之间隔开的距离：大于 NTFS 稀疏文件的分配粒度（64 KiB），每次都落进新的空洞。
const STRIDE: u64 = 1 << 20;

/// 一项测试的结果：名字，以及每次的微秒数（或者出错的原因）。
pub type Row = (String, Result<f64, String>);

/// 在 `dir` 里建临时文件做测试，做完删掉。
pub fn run(dir: &Path) -> io::Result<Vec<Row>> {
    std::fs::create_dir_all(dir)?;
    let sparse_path = dir.join("hostbench-sparse.bin");
    let plain_path = dir.join("hostbench-plain.bin");
    let _cleanup = Cleanup(vec![sparse_path.clone(), plain_path.clone()]);
    let data = vec![0x5au8; BLOCK];
    let mut rows = Vec::new();

    let sparse = HostFile::new(file::open_sparse(&sparse_path, SPARSE_LEN)?, true);
    let default = Flush::Default;
    // 写到没写过的位置（每次一个新空洞），每次都刷盘。
    rows.push(measure("稀疏文件 写新位置+刷盘", |i| {
        write(&sparse, i * STRIDE, &data)?;
        flush(&sparse, default)
    }));
    // 同一批位置再写一遍：空间已经分配好了。
    rows.push(measure("稀疏文件 覆盖已有+刷盘", |i| {
        write(&sparse, i * STRIDE, &data)?;
        flush(&sparse, default)
    }));
    // 紧挨着往后写：16 次里有 1 次碰到新的 64 KiB。
    rows.push(measure("稀疏文件 顺序新位置+刷盘", |i| {
        write(&sparse, SPARSE_LEN / 2 + i * BLOCK as u64, &data)?;
        flush(&sparse, default)
    }));
    rows.push(measure("稀疏文件 写新位置不刷", |i| write(&sparse, STRIDE / 2 + i * STRIDE, &data)));
    flush(&sparse, default).map_err(io::Error::other)?;
    rows.push(measure("没有新写入时刷盘", |_| flush(&sparse, default)));
    // 换几种刷盘方式：各写一批新位置，再各覆盖一遍。
    for (index, &mode) in Flush::VARIANTS.iter().enumerate() {
        let base = (index as u64 + 1) * (SPARSE_LEN / 8) + STRIDE / 4;
        rows.push(measure(&format!("稀疏 写新位置+{}", mode.name()), |i| {
            write(&sparse, base + i * STRIDE, &data)?;
            flush(&sparse, mode)
        }));
        rows.push(measure(&format!("稀疏 覆盖已有+{}", mode.name()), |i| {
            write(&sparse, base + i * STRIDE, &data)?;
            flush(&sparse, mode)
        }));
    }
    // 客户机的一次 FLUSH 前面通常不只一页：开机时平均每次 FLUSH 前写了十来页，分散在各处。
    // 先把一块 16 MiB 的区域写满（空间分配好），再量一次刷盘要落多少页时花多久。
    let dense = SPARSE_LEN - (16 << 20);
    let chunk = vec![0x3cu8; 1 << 20];
    for m in 0..16u64 {
        write(&sparse, dense + (m << 20), &chunk).map_err(io::Error::other)?;
    }
    flush(&sparse, default).map_err(io::Error::other)?;
    let page = |n: u64| dense + (n * 7919 % 4096) * BLOCK as u64;
    rows.push(measure("覆盖 1 页+刷盘", |i| {
        write(&sparse, page(i), &data)?;
        flush(&sparse, default)
    }));
    rows.push(measure("覆盖分散的 16 页+刷盘", |i| {
        for k in 0..16 {
            write(&sparse, page(i * 16 + k), &data)?;
        }
        flush(&sparse, default)
    }));
    rows.push(measure("覆盖连续的 16 页+刷盘", |i| {
        write(&sparse, dense + (i % 256) * (64 << 10), &chunk[..64 << 10])?;
        flush(&sparse, default)
    }));
    rows.push(measure("覆盖分散的 16 页不刷", |i| {
        for k in 0..16 {
            write(&sparse, page(i * 16 + k), &data)?;
        }
        Ok(())
    }));
    drop(sparse);

    // 直写：每次写都等数据落到盘上（Windows 的 FILE_FLAG_WRITE_THROUGH，unix 的 O_DSYNC）。
    // 这样 FLUSH 时几乎没有要刷的，几个工作线程的写也能同时落盘，而不是刷盘时一段段串行写。
    let through = open_flagged(&sparse_path, WRITE_THROUGH)?;
    rows.push(measure("直写 覆盖 1 页", |i| raw_write(&through, page(i), &data)));
    rows.push(measure("直写 覆盖分散的 16 页", |i| {
        for k in 0..16 {
            raw_write(&through, page(i * 16 + k), &data)?;
        }
        Ok(())
    }));
    drop(through);
    rows.push(parallel("直写 4 线程共写分散的 16 页", &sparse_path, WRITE_THROUGH, &data, page));
    #[cfg(windows)]
    {
        // 不经过系统缓存：缓冲区和偏移都要按扇区对齐。
        let mut raw = vec![0x6bu8; 2 * BLOCK];
        let at = raw.as_mut_ptr().align_offset(BLOCK);
        let aligned = &raw[at..at + BLOCK];
        let unbuffered = open_flagged(&sparse_path, WRITE_THROUGH | NO_BUFFERING)?;
        rows.push(measure("无缓存直写 覆盖 1 页", |i| raw_write(&unbuffered, page(i), aligned)));
        drop(unbuffered);
        rows.push(parallel(
            "无缓存直写 4 线程共写分散的 16 页",
            &sparse_path,
            WRITE_THROUGH | NO_BUFFERING,
            aligned,
            page,
        ));
    }

    // 普通（非稀疏）文件：在末尾追加，每次都刷盘。
    let plain =
        HostFile::new(OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&plain_path)?, true);
    rows.push(measure("普通文件 末尾追加+刷盘", |i| {
        write(&plain, i * BLOCK as u64, &data)?;
        flush(&plain, default)
    }));
    // 先把文件撑大（不写数据），再从已写部分的末尾接着往后写。
    plain.set_len(64 << 20)?;
    let start = ROUNDS * 2 * BLOCK as u64;
    rows.push(measure("普通文件 先撑大再顺序写+刷盘", |i| {
        write(&plain, start + i * BLOCK as u64, &data)?;
        flush(&plain, default)
    }));
    Ok(rows)
}

fn measure(name: &str, mut step: impl FnMut(u64) -> Result<(), String>) -> Row {
    let started = Instant::now();
    for i in 0..ROUNDS {
        if let Err(e) = step(i) {
            return (name.into(), Err(e));
        }
    }
    (name.into(), Ok(started.elapsed().as_secs_f64() * 1e6 / ROUNDS as f64))
}

/// 4 个线程各用自己的句柄，每轮一共写 16 页（每个线程 4 页），返回平均每轮多久。
fn parallel(name: &str, path: &Path, flags: Flags, data: &[u8], page: impl Fn(u64) -> u64 + Sync) -> Row {
    const THREADS: u64 = 4;
    let files = match (0..THREADS).map(|_| open_flagged(path, flags)).collect::<io::Result<Vec<File>>>() {
        Ok(files) => files,
        Err(e) => return (name.into(), Err(e.to_string())),
    };
    let page = &page;
    let started = Instant::now();
    let result: Result<(), String> = std::thread::scope(|scope| {
        let workers: Vec<_> = files
            .iter()
            .zip(0..THREADS)
            .map(|(file, t)| {
                scope.spawn(move || {
                    for i in 0..ROUNDS {
                        for k in 0..4 {
                            raw_write(file, page(i * 16 + t * 4 + k), data)?;
                        }
                    }
                    Ok(())
                })
            })
            .collect();
        workers.into_iter().try_for_each(|w| w.join().unwrap_or_else(|_| Err("线程崩溃".into())))
    });
    match result {
        Ok(()) => (name.into(), Ok(started.elapsed().as_secs_f64() * 1e6 / ROUNDS as f64)),
        Err(e) => (name.into(), Err(e)),
    }
}

#[cfg(windows)]
type Flags = u32;
#[cfg(windows)]
const WRITE_THROUGH: Flags = 0x8000_0000;
#[cfg(windows)]
const NO_BUFFERING: Flags = 0x2000_0000;
#[cfg(unix)]
type Flags = i32;
#[cfg(unix)]
const WRITE_THROUGH: Flags = libc::O_DSYNC;

/// 用额外的打开标志再开一个独立的句柄（不经过 [`HostFile`]：它给每个线程重开的句柄不带这些标志）。
fn open_flagged(path: &Path, flags: Flags) -> io::Result<File> {
    #[cfg(windows)]
    use std::os::windows::fs::OpenOptionsExt;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new().read(true).write(true).custom_flags(flags).open(path)
}

fn raw_write(file: &File, offset: u64, data: &[u8]) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        match file.seek_write(data, offset) {
            Ok(n) if n == data.len() => Ok(()),
            Ok(n) => Err(format!("只写进 {n} 字节")),
            Err(e) => Err(io_error(e)),
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.write_all_at(data, offset).map_err(io_error)
    }
}

fn io_error(e: io::Error) -> String {
    e.to_string()
}

fn write(file: &HostFile, offset: u64, data: &[u8]) -> Result<(), String> {
    file::write_all_at(file, data, offset).map_err(io_error)
}

struct Cleanup(Vec<std::path::PathBuf>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 刷盘方式。`Default` 是虚拟机实际用的那种（见 `file::flush`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flush {
    Default,
    /// Windows：只刷文件数据，不刷元数据（FLUSH_FLAGS_FILE_DATA_ONLY），也不等磁盘清缓存。
    #[cfg_attr(not(windows), allow(dead_code))]
    DataOnlyNoSync,
    /// Windows：数据加上读回数据必需的元数据（FLUSH_FLAGS_FILE_DATA_SYNC_ONLY，类似 fdatasync）。
    #[cfg_attr(not(windows), allow(dead_code))]
    DataSync,
    /// 完整的刷盘：还要等磁盘把自己的缓存清掉（Windows 的 FlushFileBuffers，macOS 的 F_FULLFSYNC）。
    Full,
}

impl Flush {
    #[cfg(windows)]
    const VARIANTS: &'static [Flush] = &[Flush::DataOnlyNoSync, Flush::DataSync, Flush::Full];
    #[cfg(not(windows))]
    const VARIANTS: &'static [Flush] = &[Flush::Full];

    fn name(self) -> &'static str {
        match self {
            Flush::Default => "默认刷盘",
            Flush::DataOnlyNoSync => "只刷数据",
            Flush::DataSync => "数据同步",
            Flush::Full => "完整刷盘",
        }
    }
}

fn flush(file: &HostFile, mode: Flush) -> Result<(), String> {
    if mode == Flush::Default {
        return file::flush(file).map_err(io_error);
    }
    os_flush(file, mode).map_err(io_error)
}

#[cfg(windows)]
fn os_flush(file: &File, mode: Flush) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Wdk::Storage::FileSystem::NtFlushBuffersFileEx;
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    const FILE_DATA_ONLY: u32 = 0x1;
    const NO_SYNC: u32 = 0x2;
    const FILE_DATA_SYNC_ONLY: u32 = 0x4;
    let flags = match mode {
        Flush::DataOnlyNoSync => FILE_DATA_ONLY | NO_SYNC,
        Flush::DataSync => FILE_DATA_SYNC_ONLY,
        Flush::Full | Flush::Default => 0,
    };
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY：句柄在 `file` 存活期间有效；不带参数缓冲区；状态块是本地变量。
    let result = unsafe { NtFlushBuffersFileEx(file.as_raw_handle(), flags, std::ptr::null(), 0, &mut status) };
    if result < 0 {
        return Err(io::Error::other(format!("NtFlushBuffersFileEx 返回 {:#x}", result as u32)));
    }
    Ok(())
}

#[cfg(unix)]
fn os_flush(file: &File, _mode: Flush) -> io::Result<()> {
    // Rust 的 sync_data 在 macOS 上就是 F_FULLFSYNC。
    file.sync_data()
}
