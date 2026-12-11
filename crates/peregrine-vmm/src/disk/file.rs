//! raw 镜像文件，以及各个后端共用的文件读写原语。

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

use super::{total_len, Disk, IoBuf};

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

    /// 打开一块可写的 raw 盘；文件不存在就先建成 `size` 字节的全零稀疏文件。
    ///
    /// 给 `userdata`、`metadata`、`misc` 这类「出厂是空的、由安卓自己格式化」的分区用。
    /// 已经存在的文件原样打开、不改大小：里面是用户的数据，尺寸以文件为准。
    pub fn open_or_create(path: impl AsRef<Path>, size: u64) -> io::Result<FileDisk> {
        let file = open_sparse(path.as_ref(), size)?;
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
}

/// 一个只读文件整个映射进本进程的地址空间。读变成一次内存拷贝：不进内核，也不经过
/// 系统的文件缓存接口（Windows 的缓存管理器在几 GB 的文件里随机读，要反复建立映射视图）。
///
/// 映射期间文件不能被截短：被截掉的部分一读就是 SIGBUS / 访问违例。所以只给镜像目录里
/// 只读的系统镜像用——本程序从不改它们，Windows 上被映射着的文件也删不掉、截不短。
pub struct Mapping {
    ptr: *mut u8,
    len: usize,
}

// 只读的映射，可以在线程间共享。
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Mapping {
    pub fn new(file: &File) -> io::Result<Mapping> {
        let len = usize::try_from(file.metadata()?.len()).map_err(|_| io::Error::other("文件太大，映射不下"))?;
        if len == 0 {
            return Err(io::Error::other("空文件不用映射"));
        }
        let ptr = os::map_readonly(file, len)?;
        Ok(Mapping { ptr, len })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY：映射在 self 活着期间一直有效、只读。
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    /// 告诉系统马上要读 `[offset, offset+len)`：一次把这些页备好，而不是读的时候逐页缺页。
    pub fn prefetch(&self, offset: u64, len: usize) {
        let Ok(offset) = usize::try_from(offset) else { return };
        if offset >= self.len {
            return;
        }
        let len = len.min(self.len - offset);
        // SAFETY：范围在映射之内；这只是给系统的提示，不改内存。
        unsafe { os::prefetch(self.ptr.add(offset), len) }
    }

    /// 从 `offset` 起依次填满各段缓冲区。
    ///
    /// # Safety
    /// 每段缓冲区在调用期间必须是有效、可写的内存。
    pub unsafe fn read_into(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()> {
        let end = offset.checked_add(total_len(bufs)).ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        if end > self.len as u64 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let mut src = self.ptr.add(offset as usize);
        for b in bufs {
            std::ptr::copy_nonoverlapping(src, b.ptr, b.len);
            src = src.add(b.len);
        }
        Ok(())
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY：ptr/len 正是 map_readonly 给的那一段，之后不再用。
        unsafe { os::unmap(self.ptr, self.len) }
    }
}

/// 把一段主机侧的缓冲区读满 / 写完。只给打开镜像、落盘元数据这些冷路径用。
pub(crate) fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    unsafe { os::rw_all(file, &[IoBuf { ptr: buf.as_mut_ptr(), len: buf.len() }], offset, false) }
}

pub(crate) fn write_all_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    unsafe { os::rw_all(file, &[IoBuf { ptr: buf.as_ptr().cast_mut(), len: buf.len() }], offset, true) }
}

pub(crate) use os::{flush, rw_all};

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

    pub fn map_readonly(file: &File, len: usize) -> io::Result<*mut u8> {
        // SAFETY：只读、共享映射整个文件；描述符在调用期间有效（映射建好后不再依赖它）。
        let p = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_SHARED, file.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(p.cast())
    }

    pub unsafe fn unmap(ptr: *mut u8, len: usize) {
        libc::munmap(ptr.cast(), len);
    }

    pub unsafe fn prefetch(ptr: *mut u8, len: usize) {
        // madvise 要求起点按页对齐。
        let page = (libc::sysconf(libc::_SC_PAGESIZE) as usize).max(4096);
        let start = ptr as usize & !(page - 1);
        libc::madvise(start as *mut libc::c_void, len + (ptr as usize - start), libc::MADV_WILLNEED);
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

    pub fn map_readonly(file: &File, len: usize) -> io::Result<*mut u8> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::{CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, PAGE_READONLY};
        let _ = len;
        // SAFETY：句柄在 `file` 存活期间有效；大小填 0 表示整个文件。
        let mapping = unsafe {
            CreateFileMappingW(file.as_raw_handle(), std::ptr::null(), PAGE_READONLY, 0, 0, std::ptr::null())
        };
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
        let error = io::Error::last_os_error();
        // 视图自己持有映射对象，句柄可以先关。
        unsafe { CloseHandle(mapping) };
        if view.Value.is_null() {
            return Err(error);
        }
        Ok(view.Value.cast())
    }

    pub unsafe fn unmap(ptr: *mut u8, _len: usize) {
        use windows_sys::Win32::System::Memory::{UnmapViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS};
        UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: ptr.cast() });
    }

    pub unsafe fn prefetch(ptr: *mut u8, len: usize) {
        use windows_sys::Win32::System::Memory::{PrefetchVirtualMemory, WIN32_MEMORY_RANGE_ENTRY};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let range = WIN32_MEMORY_RANGE_ENTRY { VirtualAddress: ptr.cast(), NumberOfBytes: len };
        PrefetchVirtualMemory(GetCurrentProcess(), 1, &range, 0);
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
    fn a_mapping_reads_the_same_bytes_as_the_file() {
        let dir = TempDir::new("file-map");
        let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, &data).unwrap();
        let map = Mapping::new(&File::open(&path).unwrap()).unwrap();
        assert_eq!(map.len(), data.len());
        assert_eq!(map.as_slice(), &data[..]);
        let (mut a, mut b) = (vec![0u8; 5000], vec![0u8; 70_001]);
        let bufs = [IoBuf { ptr: a.as_mut_ptr(), len: a.len() }, IoBuf { ptr: b.as_mut_ptr(), len: b.len() }];
        map.prefetch(12_345, 75_001);
        unsafe { map.read_into(12_345, &bufs).unwrap() };
        assert_eq!(a, data[12_345..17_345]);
        assert_eq!(b, data[17_345..87_346]);
        // 越过文件末尾要报错。
        assert!(unsafe { map.read_into(data.len() as u64 - 4000, &bufs) }.is_err());
        map.prefetch(u64::MAX, 10);
        assert!(Mapping::new(&File::open(dir.path().join("empty")).or_else(|_| {
            std::fs::write(dir.path().join("empty"), b"")?;
            File::open(dir.path().join("empty"))
        }).unwrap()).is_err());
    }

    #[test]
    fn host_buffer_helpers_round_trip() {
        let dir = TempDir::new("file-helpers");
        let file = open_sparse(&dir.path().join("f.bin"), 8192).unwrap();
        write_all_at(&file, b"peregrine", 4090).unwrap();
        let mut buf = [0u8; 9];
        read_exact_at(&file, &mut buf, 4090).unwrap();
        assert_eq!(&buf, b"peregrine");
        // 读到文件末尾之外要报错，而不是悄悄返回一半。
        let mut past = [0u8; 16];
        assert!(read_exact_at(&file, &mut past, 8190).is_err());
        flush(&file).unwrap();
    }
}
