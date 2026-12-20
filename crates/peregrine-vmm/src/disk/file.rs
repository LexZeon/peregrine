//! raw 镜像文件，以及各个后端共用的文件读写原语。

use std::fs::{self, File, OpenOptions};
use std::io;
use std::ops::Deref;
use std::path::Path;

use super::{Disk, IoBuf};

/// 磁盘后端打开的一个主机文件。冷路径（元数据、改长度）直接当 [`File`] 用。
///
/// Windows 上同步打开的句柄，每次读写都要先拿这个文件对象的锁：几个 IO 线程在同一个句柄上
/// 读写，实际是排着队一个个做。所以 Windows 上再用 `ReOpenFile` 给同一个文件开几个独立的
/// 文件对象（「车道」），每个 IO 线程固定走其中一条。数据都在同一份系统缓存里，
/// 从哪个句柄读写都一样。环境变量 `PEREGRINE_IO_HANDLES` 设车道数（默认 8，1 = 只用一个句柄）。
/// 其它系统的 pread / pwrite 本来就不加锁，只用一个句柄。
pub(crate) struct HostFile {
    file: File,
    #[cfg(windows)]
    lanes: Box<[File]>,
}

impl HostFile {
    pub(crate) fn new(file: File, writable: bool) -> HostFile {
        #[cfg(windows)]
        {
            // 直写（对照试验）：每个句柄都带上直写标志，主句柄也换成带标志的。
            let flags = if writable && os::write_through() { os::FILE_FLAG_WRITE_THROUGH } else { 0 };
            let file = if flags != 0 { os::reopen(&file, writable, flags).unwrap_or(file) } else { file };
            let lanes: Box<[File]> =
                (1..os::lane_count()).map_while(|_| os::reopen(&file, writable, flags)).collect();
            if writable {
                for handle in std::iter::once(&file).chain(lanes.iter()) {
                    os::freeze_times(handle);
                }
            }
            HostFile { file, lanes }
        }
        #[cfg(not(windows))]
        {
            let _ = writable;
            HostFile { file }
        }
    }

    /// 当前线程该用的句柄。
    #[inline]
    fn lane(&self) -> &File {
        #[cfg(windows)]
        {
            let i = os::thread_lane() % (self.lanes.len() + 1);
            if i > 0 {
                return &self.lanes[i - 1];
            }
        }
        &self.file
    }
}

impl Deref for HostFile {
    type Target = File;

    fn deref(&self) -> &File {
        &self.file
    }
}

/// 直接用一个主机文件（raw 镜像）当磁盘。
pub struct FileDisk {
    file: HostFile,
    size: u64,
    read_only: bool,
}

impl FileDisk {
    pub fn open(path: impl AsRef<Path>, read_only: bool) -> io::Result<FileDisk> {
        let file = HostFile::new(OpenOptions::new().read(true).write(!read_only).open(path)?, !read_only);
        let size = file.metadata()?.len();
        Ok(FileDisk { file, size, read_only })
    }

    /// 打开一块可写的 raw 盘；文件不存在就先建成 `size` 字节的全零稀疏文件。
    ///
    /// 给 `userdata`、`metadata`、`misc` 这类「出厂是空的、由安卓自己格式化」的分区用。
    /// 已经存在的文件原样打开、不改大小：里面是用户的数据，尺寸以文件为准。
    pub fn open_or_create(path: impl AsRef<Path>, size: u64) -> io::Result<FileDisk> {
        let file = HostFile::new(open_sparse(path.as_ref(), size)?, true);
        let size = file.metadata()?.len();
        Ok(FileDisk { file, size, read_only: false })
    }
}

/// 以读写方式打开 `path`；文件不存在（或是上次创建到一半留下的空文件）时，把它建成
/// `size` 字节的稀疏文件——逻辑上全是零，但不占磁盘空间。
pub(crate) fn open_sparse(path: &Path, size: u64) -> io::Result<File> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    if file.metadata()?.len() == 0 && size > 0 {
        // 必须在撑大文件之前标记：NTFS 上没有稀疏标记的文件，撑大时会真的分配空间，
        // 之后第一次往后面写还要把前面全部填零。不支持稀疏文件的文件系统（exFAT 等）上
        // 盘照样能用，只是会占满空间，所以这里只警告、不报错。
        if let Err(e) = os::mark_sparse(&file) {
            log::warn!("{}: 无法标记为稀疏文件（{e}），它会占用全部 {size} 字节", path.display());
        }
        file.set_len(size)?;
    }
    Ok(file)
}

impl Disk for FileDisk {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    unsafe fn read_at(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()> {
        rw_all(&self.file, bufs, offset, false)
    }

    unsafe fn write_at(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()> {
        rw_all(&self.file, bufs, offset, true)
    }

    fn flush(&self) -> io::Result<()> {
        flush(&self.file)
    }

    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        if self.read_only {
            return Ok(());
        }
        let end = offset.saturating_add(len).min(self.size);
        // 打洞要按文件系统的块对齐（APFS 是 4 KiB，不对齐就报 EINVAL）：只打完整落在里面的块，
        // 头尾不满一块的留着——DISCARD 只是提示，留着不影响正确性。
        let (start, end) = (offset.div_ceil(HOLE_ALIGN) * HOLE_ALIGN, end / HOLE_ALIGN * HOLE_ALIGN);
        if start >= end {
            return Ok(());
        }
        os::punch_hole(&self.file, start, end - start)
    }
}

/// 打洞的对齐单位。APFS 的块是 4 KiB；块设备也按 4 KiB 告诉安卓对齐（blk.rs 的 DISCARD_ALIGN）。
const HOLE_ALIGN: u64 = 4096;

/// 把一段主机侧的缓冲区读满 / 写完。只给打开镜像、落盘元数据这些冷路径用。
pub(crate) fn read_exact_at(file: &HostFile, buf: &mut [u8], offset: u64) -> io::Result<()> {
    unsafe { rw_all(file, &[IoBuf { ptr: buf.as_mut_ptr(), len: buf.len() }], offset, false) }
}

pub(crate) fn write_all_at(file: &HostFile, buf: &[u8], offset: u64) -> io::Result<()> {
    unsafe { rw_all(file, &[IoBuf { ptr: buf.as_ptr().cast_mut(), len: buf.len() }], offset, true) }
}

/// 在 `offset` 处把 `bufs` 依次读满或写完。
///
/// # Safety
/// 每个 [`IoBuf`] 在调用期间都必须指向有效、可写（读时）的内存。
#[inline]
pub(crate) unsafe fn rw_all(file: &HostFile, bufs: &[IoBuf], offset: u64, write: bool) -> io::Result<()> {
    os::rw_all(file.lane(), bufs, offset, write)
}

/// 见各平台的 `os::flush`。刷的是整个文件在系统缓存里的数据，和用哪个句柄写的无关。
pub(crate) fn flush(file: &HostFile) -> io::Result<()> {
    os::flush(&file.file)
}

#[cfg(unix)]
mod os {
    use super::IoBuf;
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;

    /// APFS、ext4 等文件系统上，没写过的区域本来就不占空间，不需要额外标记。
    pub fn mark_sparse(_file: &File) -> io::Result<()> {
        Ok(())
    }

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

    /// 把一段换成空洞：数据丢掉，占的磁盘空间当场还给文件系统，读回来是零。
    #[cfg(target_os = "macos")]
    pub fn punch_hole(file: &File, offset: u64, len: u64) -> io::Result<()> {
        let hole = libc::fpunchhole_t { fp_flags: 0, reserved: 0, fp_offset: offset as i64, fp_length: len as i64 };
        // SAFETY：描述符在 `file` 存活期间有效；参数结构体是本地变量，调用期间有效。
        loop {
            if let Some(r) = check(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &hole) } as isize) {
                return r.map(|_| ());
            }
        }
    }

    /// 别的 unix（只在开发时编译到）不还空间：DISCARD 只是提示。
    #[cfg(not(target_os = "macos"))]
    pub fn punch_hole(_file: &File, _offset: u64, _len: u64) -> io::Result<()> {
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
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::fs::FileExt;
    use std::os::windows::io::AsRawHandle;

    // 只用到这一个函数，自己声明比为它给 windows-sys 多开两个 feature 省事。
    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            device: *mut c_void,
            control_code: u32,
            in_buffer: *const c_void,
            in_size: u32,
            out_buffer: *mut c_void,
            out_size: u32,
            bytes_returned: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }

    const FSCTL_SET_SPARSE: u32 = 0x0009_00c4;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn SetFileTime(
            file: *mut c_void,
            creation: *const FileTime,
            last_access: *const FileTime,
            last_write: *const FileTime,
        ) -> i32;
    }

    /// 让经这个句柄的读写不再更新文件的访问 / 修改时间（时间传全 1 是 Windows 约定的「冻结」）。
    ///
    /// 否则每次写入都把修改时间记脏，接下来的每次刷盘都要连带把文件的元数据（MFT 记录和 NTFS 日志）
    /// 写下去：真机实测覆盖写 4 KiB 再刷盘 169 微秒，只刷数据 45 微秒。镜像文件的时间戳没人看。
    /// 冻结只对这一个句柄有效，所以每条车道都要做。失败不要紧，只是少一层优化。
    pub fn freeze_times(file: &File) {
        let frozen = FileTime { low: u32::MAX, high: u32::MAX };
        // SAFETY：句柄在 `file` 存活期间有效；结构体是本地变量。
        let ok = unsafe { SetFileTime(file.as_raw_handle().cast(), std::ptr::null(), &frozen, &frozen) };
        if ok == 0 {
            log::debug!("冻结文件时间戳失败：{}", io::Error::last_os_error());
        }
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn ReOpenFile(original: *mut c_void, access: u32, share: u32, flags: u32) -> *mut c_void;
    }

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    /// 和 Rust 标准库打开文件时的默认共享方式一样，新句柄才能和已有的句柄共存。
    const SHARE_ALL: u32 = 1 | 2 | 4;

    pub fn lane_count() -> usize {
        static COUNT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *COUNT.get_or_init(|| {
            std::env::var("PEREGRINE_IO_HANDLES").ok().and_then(|v| v.parse().ok()).unwrap_or(8).clamp(1, 32)
        })
    }

    pub const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;

    /// 环境变量 `PEREGRINE_WRITE_THROUGH=1`：可写的盘每次写都等数据落到盘上（对照试验）。
    /// 刷盘时主机把攒下的脏数据一段段串行写下去，分散的段越多越慢；直写让各个工作线程
    /// 同时把自己的写落盘，FLUSH 时就没多少要刷的了。
    pub fn write_through() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| {
            let on = std::env::var("PEREGRINE_WRITE_THROUGH").is_ok_and(|v| v == "1");
            if on {
                log::info!("可写的盘改为直写（PEREGRINE_WRITE_THROUGH=1）");
            }
            on
        })
    }

    /// 给同一个文件再开一个独立的文件对象（`flags` 是 CreateFile 的那些 FILE_FLAG_*）。
    /// 失败（比如共享方式不允许）就少一条车道，不算错误。
    pub fn reopen(file: &File, writable: bool, flags: u32) -> Option<File> {
        use std::os::windows::io::FromRawHandle;
        let access = GENERIC_READ | if writable { GENERIC_WRITE } else { 0 };
        // SAFETY：`file` 的句柄在调用期间有效；返回的是一个新句柄，交给 File 管理关闭。
        let handle = unsafe { ReOpenFile(file.as_raw_handle().cast(), access, SHARE_ALL, flags) };
        if handle.is_null() || handle as isize == -1 {
            log::debug!("ReOpenFile 失败：{}", io::Error::last_os_error());
            return None;
        }
        Some(unsafe { File::from_raw_handle(handle.cast()) })
    }

    /// 当前线程的车道号：每个线程第一次用时领一个递增的序号。
    #[inline]
    pub fn thread_lane() -> usize {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        std::thread_local! {
            static LANE: usize = NEXT.fetch_add(1, Ordering::Relaxed);
        }
        LANE.with(|lane| *lane)
    }


    /// 让 NTFS 把这个文件当稀疏文件：没写过的区域不分配簇。
    pub fn mark_sparse(file: &File) -> io::Result<()> {
        let mut returned = 0u32;
        // 输入缓冲区留空表示「设为稀疏」；句柄在 `file` 存活期间有效。
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle().cast(),
                FSCTL_SET_SPARSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// 多段请求在这个大小以内就经中转缓冲区一次读写完。
    const BOUNCE_MAX: usize = 4 << 20;

    std::thread_local! {
        /// 每个 IO 线程自己的中转缓冲区，只增不减（最多 [`BOUNCE_MAX`]）。
        static BOUNCE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    pub unsafe fn rw_all(file: &File, bufs: &[IoBuf], mut offset: u64, write: bool) -> io::Result<()> {
        let total: usize = bufs.iter().map(|b| b.len).sum();
        // Windows 没有 preadv：逐段读写的话，一段一次系统调用，每次约 4 微秒，客户机一次读盘
        // 常有二三十段。先整块读进中转缓冲区再分发（写反过来），多一次内存拷贝，但只进一次内核。
        if bufs.len() > 1 && total <= BOUNCE_MAX {
            return BOUNCE.with_borrow_mut(|bounce| {
                if bounce.len() < total {
                    bounce.resize(total, 0);
                }
                let tmp = bounce.as_mut_ptr();
                if write {
                    let mut at = 0;
                    for b in bufs {
                        std::ptr::copy_nonoverlapping(b.ptr, tmp.add(at), b.len);
                        at += b.len;
                    }
                    rw_one(file, tmp, total, offset, true)
                } else {
                    rw_one(file, tmp, total, offset, false)?;
                    let mut at = 0;
                    for b in bufs {
                        std::ptr::copy_nonoverlapping(tmp.add(at), b.ptr, b.len);
                        at += b.len;
                    }
                    Ok(())
                }
            });
        }
        for b in bufs {
            rw_one(file, b.ptr, b.len, offset, write)?;
            offset += b.len as u64;
        }
        Ok(())
    }

    /// 把 `[ptr, ptr+len)` 整段读满或写完。
    unsafe fn rw_one(file: &File, ptr: *mut u8, len: usize, mut offset: u64, write: bool) -> io::Result<()> {
        let mut done = 0usize;
        while done < len {
            // 这段内存可能与客户机共享；系统调用只是把它当作一段原始字节来填充或读取。
            let n = if write {
                file.seek_write(std::slice::from_raw_parts(ptr.add(done), len - done), offset)?
            } else {
                file.seek_read(std::slice::from_raw_parts_mut(ptr.add(done), len - done), offset)?
            };
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            done += n;
            offset += n as u64;
        }
        Ok(())
    }

    /// Windows 上还没做（2026-12-11 起暂停）：要 FSCTL_SET_ZERO_DATA，而且文件得是稀疏的才真还空间。
    pub fn punch_hole(_file: &File, _offset: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }

    /// 把系统缓存里的数据写到磁盘上，但不要求磁盘清空它自己的缓存——和 macOS 那边的
    /// fsync、QEMU 的默认行为一样：主机进程崩溃、系统崩溃都不丢数据，只有整机突然断电时
    /// 磁盘缓存里的那一点可能丢。`FlushFileBuffers`（Rust 的 sync_data）还会等磁盘清缓存，
    /// 实测每次 2 毫秒以上，安卓的数据库每次提交都要来一次。
    pub fn flush(file: &File) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Wdk::Storage::FileSystem::NtFlushBuffersFileEx;
        use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
        use windows_sys::Win32::System::SystemServices::FLUSH_FLAGS_NO_SYNC;
        let mut status = IO_STATUS_BLOCK::default();
        // SAFETY：句柄在 `file` 存活期间有效；不带参数缓冲区；状态块是本地变量。
        let result =
            unsafe { NtFlushBuffersFileEx(file.as_raw_handle(), FLUSH_FLAGS_NO_SYNC, std::ptr::null(), 0, &mut status) };
        if result >= 0 {
            return Ok(());
        }
        // 老系统或不支持这个标志的文件系统：退回到完整的 flush。
        file.sync_data()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::testutil::{read_vec, TempDir};

    #[test]
    fn open_or_create_makes_a_zeroed_disk_and_keeps_existing_data() {
        let dir = TempDir::new("file-create");
        // 上级目录不存在也会一并建出来。
        let path = dir.path().join("instance").join("userdata.img");
        let size = 1u64 << 30;
        {
            let disk = FileDisk::open_or_create(&path, size).unwrap();
            assert_eq!(disk.size(), size);
            assert!(!disk.read_only());
            assert!(read_vec(&disk, size - 8192, 8192).iter().all(|&b| b == 0), "新建的盘读出来全是零");
            disk.write_all_at(size - 4096, b"tail").unwrap();
            disk.write_all_at(512, b"head").unwrap();
            disk.flush().unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(&path).unwrap();
            assert_eq!(meta.len(), size);
            assert!(meta.blocks() * 512 < 1 << 20, "1 GiB 的盘只写了两处，却占了 {} 字节", meta.blocks() * 512);
        }
        // 再次打开：数据还在；就算这次要的大小不同，已有的文件也不会被改动。
        let disk = FileDisk::open_or_create(&path, 4096).unwrap();
        assert_eq!(disk.size(), size);
        assert_eq!(read_vec(&disk, 512, 4), b"head");
        assert_eq!(read_vec(&disk, size - 4096, 4), b"tail");
        // 只读打开同一个文件。
        let ro = FileDisk::open(&path, true).unwrap();
        assert!(ro.read_only());
        assert_eq!(read_vec(&ro, 512, 4), b"head");
    }

    #[test]
    fn host_buffer_helpers_round_trip() {
        let dir = TempDir::new("file-helpers");
        let file = HostFile::new(open_sparse(&dir.path().join("f.bin"), 8192).unwrap(), true);
        write_all_at(&file, b"peregrine", 4090).unwrap();
        let mut buf = [0u8; 9];
        read_exact_at(&file, &mut buf, 4090).unwrap();
        assert_eq!(&buf, b"peregrine");
        // 读到文件末尾之外要报错，而不是悄悄返回一半。
        let mut past = [0u8; 16];
        assert!(read_exact_at(&file, &mut past, 8190).is_err());
        flush(&file).unwrap();
    }

    #[test]
    fn every_thread_sees_the_same_file() {
        let dir = TempDir::new("file-lanes");
        let file = HostFile::new(open_sparse(&dir.path().join("f.bin"), 1 << 20).unwrap(), true);
        // 几个线程各自写一段（各走各的车道），再互相读对方写的。
        std::thread::scope(|s| {
            for t in 0..6u8 {
                let file = &file;
                s.spawn(move || write_all_at(file, &[t + 1; 4096], t as u64 * 4096).unwrap());
            }
        });
        std::thread::scope(|s| {
            for t in 0..6u8 {
                let file = &file;
                s.spawn(move || {
                    let other = (t + 3) % 6;
                    let mut buf = [0u8; 4096];
                    read_exact_at(file, &mut buf, other as u64 * 4096).unwrap();
                    assert!(buf.iter().all(|&b| b == other + 1));
                });
            }
        });
        flush(&file).unwrap();
    }
}
