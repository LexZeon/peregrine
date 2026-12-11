//! 写时复制层：基础镜像只读，所有写入落到实例目录里的一个「覆盖文件」。
//!
//! # 覆盖文件的格式
//!
//! ```text
//! 0          文件头（64 字节，整数都是小端）
//!              0   8  魔数 "PGRNCOW\0"
//!              8   4  版本，目前是 1
//!             12   4  log2(簇大小)
//!             16   8  虚拟盘的字节数（等于基础镜像的大小）
//!             24   8  基础镜像的标识，0 表示不检查
//!             32   8  位图的偏移，固定 4096
//!             40   8  数据区的偏移 data_off（位图之后，按 1 MiB 对齐）
//!             48  12  保留，全零
//!             60   4  前 60 字节的 CRC32
//! 4096       位图：每簇 1 位（字节内低位在前），置 1 表示这一簇的数据在覆盖文件里
//! data_off   数据区，与虚拟盘等长：第 i 簇固定放在 data_off + i × 簇大小
//! ```
//!
//! 数据区是「直接映射」的：一簇在不在覆盖文件里由位图决定，在的话位置由簇号算出来，
//! 不需要 qcow2 那样的两级查找表，也没有簇分配器。代价是覆盖文件的逻辑长度等于整块盘，
//! 所以它必须是稀疏文件（没写过的簇不占空间）——创建时已经按平台处理了。
//!
//! 默认一簇 4 KiB，和客户机文件系统的块、主机的页一样大：安卓的写入几乎都是整块对齐的，
//! 于是首次写入某一簇时不需要先从基础镜像把它读出来补全。位图也不大，8 GiB 的盘 256 KiB。
//!
//! # 崩溃一致性
//!
//! 约束只有一条：**落到文件里的位图上某一位为 1，这一簇的数据必须已经完整落盘。**
//! 为此：
//! - 写入时先把数据写进覆盖文件（不满一簇的部分先从基础镜像补全），再置内存里的位；
//! - `flush` 时先 fsync 数据，再把改过的位图块写进文件，再 fsync 一次。
//!
//! 位只会从 0 变 1，所以位图写到一半崩溃也没关系：已经变成 1 的位，数据都在第一次 fsync
//! 里落盘了；还是 0 的位回退到基础镜像，相当于丢掉了客户机还没 flush 的写入——这正是
//! 带写缓存的磁盘在掉电时允许的行为。

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::cursor::Cursor;
use super::file::{self, open_sparse, read_exact_at, rw_all, write_all_at, HostFile};
use super::{align_up, check_range, crc32, invalid, total_len, Disk, IoBuf};

const MAGIC: [u8; 8] = *b"PGRNCOW\0";
const VERSION: u32 = 1;
const HEADER_LEN: usize = 64;
const BITMAP_OFFSET: u64 = 4096;
/// 位图按这个粒度记脏、写回文件。
const BITMAP_BLOCK: usize = 4096;
const WORDS_PER_BLOCK: usize = BITMAP_BLOCK / 8;
/// 数据区按这个边界对齐，客户机里对齐的写入在主机文件里也是对齐的。
const DATA_ALIGN: u64 = 1 << 20;

/// 打开覆盖文件时的选项。
#[derive(Clone, Copy, Debug)]
pub struct CowOptions {
    /// 簇大小（字节），必须是 512 到 64 MiB 之间的 2 的幂。只在新建覆盖文件时生效，
    /// 已有的覆盖文件沿用它自己记录的值。
    pub cluster_size: u32,
    /// 基础镜像的标识（比如内容指纹），0 表示不检查。记在覆盖文件头里；再次打开时如果
    /// 对不上就拒绝使用——把旧的覆盖数据叠到换过的基础镜像上只会得到一块坏盘。
    pub base_id: u64,
}

impl Default for CowOptions {
    fn default() -> CowOptions {
        CowOptions { cluster_size: 4096, base_id: 0 }
    }
}

/// 需要互斥的那部分状态：新簇的分配和位图落盘。
struct Alloc {
    /// 位图的哪些块改过、还没写回文件。
    dirty: Box<[bool]>,
    any_dirty: bool,
    /// 一簇大小的中转缓冲区，补全不满一簇的写入时用；预先分配，写路径上不碰堆。
    scratch: Box<[u8]>,
}

pub struct CowDisk {
    base: Arc<dyn Disk>,
    overlay: HostFile,
    size: u64,
    /// log2(簇大小)。
    shift: u32,
    data_off: u64,
    /// 第 i 位为 1：第 i 簇的数据在覆盖文件里。读路径无锁地查它。
    bitmap: Box<[AtomicU64]>,
    /// 覆盖文件里有写入之后还没 fsync 的数据。
    unsynced: AtomicBool,
    alloc: Mutex<Alloc>,
}

struct Header {
    shift: u32,
    size: u64,
    base_id: u64,
    data_off: u64,
}

impl Header {
    fn new(shift: u32, size: u64, base_id: u64) -> Header {
        let clusters = size.div_ceil(1 << shift);
        let bitmap_len = align_up(clusters.div_ceil(8), BITMAP_BLOCK as u64);
        Header { shift, size, base_id, data_off: align_up(BITMAP_OFFSET + bitmap_len, DATA_ALIGN) }
    }

    fn encode(&self) -> [u8; HEADER_LEN] {
        let mut h = [0u8; HEADER_LEN];
        h[0..8].copy_from_slice(&MAGIC);
        h[8..12].copy_from_slice(&VERSION.to_le_bytes());
        h[12..16].copy_from_slice(&self.shift.to_le_bytes());
        h[16..24].copy_from_slice(&self.size.to_le_bytes());
        h[24..32].copy_from_slice(&self.base_id.to_le_bytes());
        h[32..40].copy_from_slice(&BITMAP_OFFSET.to_le_bytes());
        h[40..48].copy_from_slice(&self.data_off.to_le_bytes());
        let crc = crc32(&h[..HEADER_LEN - 4]);
        h[HEADER_LEN - 4..].copy_from_slice(&crc.to_le_bytes());
        h
    }

    fn decode(h: &[u8; HEADER_LEN]) -> io::Result<Header> {
        let u32_at = |at: usize| u32::from_le_bytes(h[at..at + 4].try_into().unwrap());
        let u64_at = |at: usize| u64::from_le_bytes(h[at..at + 8].try_into().unwrap());
        if h[0..8] != MAGIC {
            return Err(invalid("不是 Peregrine 的 COW 覆盖文件（魔数不对）"));
        }
        if u32_at(HEADER_LEN - 4) != crc32(&h[..HEADER_LEN - 4]) {
            return Err(invalid("COW 覆盖文件头的校验和不对，文件已损坏"));
        }
        if u32_at(8) != VERSION {
            return Err(invalid(format!("COW 覆盖文件的版本 {} 不支持", u32_at(8))));
        }
        let header = Header { shift: u32_at(12), size: u64_at(16), base_id: u64_at(24), data_off: u64_at(40) };
        // 布局完全由簇大小和盘大小决定；和重新算出来的不一致说明是别的实现写的，不敢用。
        let valid = (9..=26).contains(&header.shift)
            && u64_at(32) == BITMAP_OFFSET
            && header.data_off == Header::new(header.shift, header.size, 0).data_off;
        if !valid {
            return Err(invalid("COW 覆盖文件头里的布局字段不合法"));
        }
        Ok(header)
    }
}

impl CowDisk {
    /// 在 `base` 之上打开（不存在则新建）覆盖文件 `overlay`。`base` 只会被读。
    pub fn open(base: Arc<dyn Disk>, overlay: impl AsRef<Path>, options: CowOptions) -> io::Result<CowDisk> {
        let path = overlay.as_ref();
        let size = base.size();
        let fail = |msg: String| invalid(format!("{}: {msg}", path.display()));
        if !options.cluster_size.is_power_of_two() || !(9..=26).contains(&options.cluster_size.trailing_zeros()) {
            return Err(fail(format!("簇大小 {} 不合法", options.cluster_size)));
        }
        let fresh = Header::new(options.cluster_size.trailing_zeros(), size, options.base_id);
        let file_len = fresh.data_off.checked_add(size).ok_or_else(|| fail("盘太大".into()))?;

        // 新文件直接建成最终长度的稀疏文件，这时里面全是零。
        let overlay = HostFile::new(open_sparse(path, file_len)?, true);
        let actual_len = overlay.metadata()?.len();
        let mut first = [0u8; BITMAP_OFFSET as usize];
        let have = actual_len.min(BITMAP_OFFSET) as usize;
        read_exact_at(&overlay, &mut first[..have], 0)?;
        let header = if actual_len == file_len && first == [0u8; BITMAP_OFFSET as usize] {
            // 全新的文件，或者上次创建时还没写完文件头就中断了：位图一位都不可能落过盘，
            // （重新）初始化是安全的。文件头写完立刻 fsync，之后才会有数据进来。
            // 长度也要对得上才算数：别人的文件开头同样可能有一段零（文件系统镜像就是），
            // 不能因此就把它当成空的覆盖文件写上去。
            write_all_at(&overlay, &fresh.encode(), 0)?;
            file::flush(&overlay)?;
            fresh
        } else {
            let raw: &[u8; HEADER_LEN] = first[..HEADER_LEN].try_into().unwrap();
            let header = Header::decode(raw).map_err(|e| fail(e.to_string()))?;
            if header.size != size {
                return Err(fail(format!(
                    "覆盖文件是为 {} 字节的盘建的，而基础镜像现在是 {size} 字节；基础镜像换过了，需要重置这个实例",
                    header.size
                )));
            }
            if header.base_id != 0 && options.base_id != 0 && header.base_id != options.base_id {
                return Err(fail("覆盖文件对应的不是现在这个基础镜像（标识不一致）；基础镜像换过了，需要重置这个实例".into()));
            }
            if actual_len < header.data_off + size {
                return Err(fail("覆盖文件被截断了".into()));
            }
            header
        };

        let cluster = 1u64 << header.shift;
        let clusters = size.div_ceil(cluster);
        let words = clusters.div_ceil(64) as usize;
        let mut bytes = vec![0u8; words * 8];
        read_exact_at(&overlay, &mut bytes, BITMAP_OFFSET)?;
        let bitmap: Box<[AtomicU64]> =
            bytes.chunks_exact(8).map(|w| AtomicU64::new(u64::from_le_bytes(w.try_into().unwrap()))).collect();
        let alloc = Alloc {
            dirty: vec![false; words.div_ceil(WORDS_PER_BLOCK)].into_boxed_slice(),
            any_dirty: false,
            scratch: vec![0u8; cluster as usize].into_boxed_slice(),
        };
        Ok(CowDisk {
            base,
            overlay,
            size,
            shift: header.shift,
            data_off: header.data_off,
            bitmap,
            unsynced: AtomicBool::new(false),
            alloc: Mutex::new(alloc),
        })
    }

    pub fn cluster_size(&self) -> u64 {
        1 << self.shift
    }

    /// 已经写进覆盖文件的簇数（诊断用）。
    pub fn allocated_clusters(&self) -> u64 {
        self.bitmap.iter().map(|w| w.load(Ordering::Acquire).count_ones() as u64).sum()
    }

    fn lock(&self) -> MutexGuard<'_, Alloc> {
        // 持锁时即使 panic，位图也只可能少置位（数据写了、位没置），照常使用是安全的。
        self.alloc.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[inline]
    fn present(&self, cluster: u64) -> bool {
        self.bitmap[(cluster / 64) as usize].load(Ordering::Acquire) >> (cluster % 64) & 1 != 0
    }

    /// 从 `cluster` 起有多少个连续的簇与它状态相同（最多数 `max` 个），以及这个状态。
    #[inline]
    fn run(&self, cluster: u64, max: u64) -> (bool, u64) {
        let present = self.present(cluster);
        let (mut at, mut count) = (cluster, 0u64);
        while count < max {
            let bit = at % 64;
            let word = self.bitmap[(at / 64) as usize].load(Ordering::Acquire);
            // 让「与起点状态相同」统一表示成 1，再把当前簇移到最低位：低位连续的 1 的个数
            // 就是这个字里还能连着走多少簇（移位补进来的高位是 0，正好充当终点）。
            let same = (if present { word } else { !word }) >> bit;
            let ones = (!same).trailing_zeros() as u64;
            let step = ones.min(64 - bit).min(max - count);
            count += step;
            at += step;
            if ones < 64 - bit {
                break;
            }
        }
        (present, count)
    }

    /// 把 `[first, last]` 这些簇标成「在覆盖文件里」，并记下位图的哪些块需要落盘。
    fn mark_present(&self, alloc: &mut Alloc, first: u64, last: u64) {
        let (first_word, last_word) = ((first / 64) as usize, (last / 64) as usize);
        for index in first_word..=last_word {
            let lo = if index == first_word { first % 64 } else { 0 };
            let hi = if index == last_word { last % 64 } else { 63 };
            let mask = (!0u64 >> (63 - hi)) & (!0u64 << lo);
            if self.bitmap[index].fetch_or(mask, Ordering::AcqRel) & mask != mask {
                alloc.dirty[index / WORDS_PER_BLOCK] = true;
                alloc.any_dirty = true;
            }
        }
    }

    /// 把基础镜像的 `[from, to)`（不超过一簇）原样拷进覆盖文件的同一位置。
    fn copy_up(&self, alloc: &mut Alloc, from: u64, to: u64) -> io::Result<()> {
        let buf = &mut alloc.scratch[..(to - from) as usize];
        self.base.read_exact_at(from, buf)?;
        write_all_at(&self.overlay, buf, self.data_off + from)
    }

    /// `flush` 的主体。调用方持有分配锁，所以这期间不会有新的位被置上：
    /// 第二步写进文件的位，数据一定都在第一步里落盘了。
    fn commit(&self, alloc: &mut Alloc) -> io::Result<()> {
        file::flush(&self.overlay)?;
        if !alloc.any_dirty {
            return Ok(());
        }
        for block in 0..alloc.dirty.len() {
            if !alloc.dirty[block] {
                continue;
            }
            let mut bytes = [0u8; BITMAP_BLOCK];
            let words = self.bitmap.iter().skip(block * WORDS_PER_BLOCK).take(WORDS_PER_BLOCK);
            for (word, out) in words.zip(bytes.chunks_exact_mut(8)) {
                out.copy_from_slice(&word.load(Ordering::Acquire).to_le_bytes());
            }
            write_all_at(&self.overlay, &bytes, BITMAP_OFFSET + (block * BITMAP_BLOCK) as u64)?;
        }
        file::flush(&self.overlay)?;
        // 到这里才算数；中途失败的话脏标记都还在，下次 flush 会重来。
        alloc.dirty.fill(false);
        alloc.any_dirty = false;
        Ok(())
    }
}

impl Disk for CowDisk {
    fn size(&self) -> u64 {
        self.size
    }

    unsafe fn read_at(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()> {
        let end = check_range(offset, total_len(bufs), self.size)?;
        if offset == end {
            return Ok(());
        }
        let last = (end - 1) >> self.shift;
        let mut cursor = Cursor::new(bufs);
        let mut pos = offset;
        // 状态相同的连续簇合成一次读。最常见的情况是整个请求都在同一边，
        // 这时游标会把调用方的缓冲区数组原样交下去，和直接读下层没有区别。
        while pos < end {
            let cluster = pos >> self.shift;
            let (present, count) = self.run(cluster, last - cluster + 1);
            let stop = ((cluster + count) << self.shift).min(end);
            let len = (stop - pos) as usize;
            if present {
                let at = self.data_off + pos;
                cursor.take(len, |delta, iov| rw_all(&self.overlay, iov, at + delta, false))?;
            } else {
                cursor.take(len, |delta, iov| self.base.read_at(pos + delta, iov))?;
            }
            pos = stop;
        }
        Ok(())
    }

    unsafe fn write_at(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()> {
        let end = check_range(offset, total_len(bufs), self.size)?;
        if offset == end {
            return Ok(());
        }
        let (first, last) = (offset >> self.shift, (end - 1) >> self.shift);
        let count = last - first + 1;
        if self.run(first, count) == (true, count) {
            // 涉及的簇都已经在覆盖文件里：原地覆盖，不用拿锁。
            rw_all(&self.overlay, bufs, self.data_off + offset, true)?;
        } else {
            // 有新簇。拿到锁之后不会再有别人置位，下面看到的状态是准的。
            let mut alloc = self.lock();
            // 头尾两簇如果是新的、这次又只写了其中一部分，先从基础镜像把剩下的部分补上，
            // 这样置位之后整簇都可以从覆盖文件读。
            let head = first << self.shift;
            if offset > head && !self.present(first) {
                self.copy_up(&mut alloc, head, offset)?;
            }
            let tail = ((last + 1) << self.shift).min(self.size);
            if end < tail && !self.present(last) {
                self.copy_up(&mut alloc, end, tail)?;
            }
            rw_all(&self.overlay, bufs, self.data_off + offset, true)?;
            // 数据都写进去了才置位；中途出错的话这些簇仍然读基础镜像。
            self.mark_present(&mut alloc, first, last);
        }
        // 必须在数据写完之后才置：flush 是先清这个标记再 fsync 的，反过来的话，
        // 一次与 flush 并发的写入可能既没赶上那次 fsync、标记又被清掉了。
        self.unsynced.store(true, Ordering::Release);
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        let mut alloc = self.lock();
        let unsynced = self.unsynced.swap(false, Ordering::AcqRel);
        if !unsynced && !alloc.any_dirty {
            // 上次 flush 之后没有写入：客户机的日志提交经常连发 FLUSH，省掉空的 fsync。
            return Ok(());
        }
        let result = self.commit(&mut alloc);
        if result.is_err() {
            self.unsynced.store(true, Ordering::Release);
        }
        result
    }
}

impl Drop for CowDisk {
    fn drop(&mut self) {
        // 正常退出时把映射落盘：客户机没来得及发 FLUSH 的写入也尽量留住。
        if let Err(e) = self.flush() {
            log::warn!("COW 覆盖文件在关闭时落盘失败: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::testutil::{noise, read_split, read_vec, write_split, MemDisk, TempDir};

    const CLUSTER: usize = 4096;

    fn open(base: &Arc<MemDisk>, dir: &TempDir) -> CowDisk {
        CowDisk::open(base.clone(), dir.path().join("overlay.cow"), CowOptions::default()).unwrap()
    }

    /// 在 `model` 上做同样的修改，然后整盘比对。
    fn write_both(disk: &CowDisk, model: &mut [u8], offset: usize, data: &[u8]) {
        disk.write_all_at(offset as u64, data).unwrap();
        model[offset..offset + data.len()].copy_from_slice(data);
        assert_eq!(read_vec(disk, 0, model.len()), model, "写入 {offset}+{} 之后内容不对", data.len());
    }

    #[test]
    fn reads_fall_through_to_base_until_written() {
        let dir = TempDir::new("cow-read");
        let original = noise(10 * CLUSTER, 1);
        let base = Arc::new(MemDisk::new(original.clone(), true));
        let disk = open(&base, &dir);
        assert_eq!(disk.size(), original.len() as u64);
        assert!(!disk.read_only());
        assert_eq!(disk.allocated_clusters(), 0);
        assert_eq!(read_vec(&disk, 0, original.len()), original);
        // 整个请求都没被写过时应当只读基础盘一次（缓冲区原样传下去），多段缓冲区也一样。
        let before = base.reads.load(Ordering::Relaxed);
        assert_eq!(read_split(&disk, 100, 30000, &[7, 4096, 513]), original[100..30100]);
        assert_eq!(base.reads.load(Ordering::Relaxed), before + 1);
    }

    #[test]
    fn partial_cluster_writes_keep_the_rest_of_the_cluster() {
        let dir = TempDir::new("cow-partial");
        let original = noise(10 * CLUSTER + 1000, 2);
        let base = Arc::new(MemDisk::new(original.clone(), true));
        let disk = open(&base, &dir);
        let mut model = original.clone();

        // 簇中间的一小段：头尾都要从基础盘补全。
        write_both(&disk, &mut model, CLUSTER + 100, &noise(200, 10));
        assert_eq!(disk.allocated_clusters(), 1);
        // 跨三簇、两头都不对齐。
        write_both(&disk, &mut model, 3 * CLUSTER - 1, &noise(CLUSTER + 2, 11));
        assert_eq!(disk.allocated_clusters(), 4);
        // 整簇对齐的写入不需要读基础盘。
        let reads = base.reads.load(Ordering::Relaxed);
        disk.write_all_at(6 * CLUSTER as u64, &noise(2 * CLUSTER, 12)).unwrap();
        assert_eq!(base.reads.load(Ordering::Relaxed), reads, "对齐写入不应触发补全");
        model[6 * CLUSTER..8 * CLUSTER].copy_from_slice(&noise(2 * CLUSTER, 12));
        // 已经在覆盖层的簇再写一部分：原地改。
        write_both(&disk, &mut model, CLUSTER + 150, &noise(3000, 13));
        // 末尾那个不满一簇的簇。
        write_both(&disk, &mut model, 10 * CLUSTER + 10, &noise(500, 14));
        write_both(&disk, &mut model, 10 * CLUSTER + 990, &[0xaa; 10]);
        // 一头在覆盖层、一头不在，缓冲区切得很碎。
        let data = noise(3 * CLUSTER, 15);
        write_split(&disk, (7 * CLUSTER + 512) as u64, &data, &[3, 4096, 511, 1]).unwrap();
        model[7 * CLUSTER + 512..10 * CLUSTER + 512].copy_from_slice(&data);
        assert_eq!(read_split(&disk, 0, model.len(), &[4095, 2, 8193, 100]), model);

        assert_eq!(base.snapshot(), original, "基础镜像一个字节都不能变");
        assert_eq!(base.writes.load(Ordering::Relaxed), 0);
        assert!(disk.write_all_at(model.len() as u64 - 1, &[0, 0]).is_err(), "越界写要报错");
    }

    #[test]
    fn data_survives_reopen() {
        let dir = TempDir::new("cow-reopen");
        let original = noise(40 * CLUSTER, 3);
        let base = Arc::new(MemDisk::new(original.clone(), true));
        let mut model = original.clone();
        {
            let disk = open(&base, &dir);
            write_both(&disk, &mut model, 5 * CLUSTER + 7, &noise(3 * CLUSTER, 20));
            write_both(&disk, &mut model, 39 * CLUSTER, &noise(CLUSTER, 21));
            disk.flush().unwrap();
            // flush 之后的写入靠关闭时的落盘保住。
            write_both(&disk, &mut model, 0, &noise(100, 22));
        }
        let disk = open(&base, &dir);
        assert_eq!(disk.allocated_clusters(), 6);
        assert_eq!(read_vec(&disk, 0, model.len()), model);
        // 重开之后继续写、再重开。
        write_both(&disk, &mut model, 20 * CLUSTER, &noise(2 * CLUSTER, 23));
        drop(disk);
        assert_eq!(read_vec(&open(&base, &dir), 0, model.len()), model);
        assert_eq!(base.snapshot(), original);
    }

    #[test]
    fn unflushed_writes_roll_back_to_base_after_a_crash() {
        let dir = TempDir::new("cow-crash");
        let original = noise(16 * CLUSTER, 4);
        let base = Arc::new(MemDisk::new(original.clone(), true));
        let mut model = original.clone();

        let disk = open(&base, &dir);
        write_both(&disk, &mut model, 2 * CLUSTER, &noise(CLUSTER, 30));
        disk.flush().unwrap();
        let durable = model.clone();
        // 这两次写入之后没有 flush 就「崩溃」了（forget：不跑析构里的落盘）。
        write_both(&disk, &mut model, 9 * CLUSTER + 5, &noise(100, 31));
        write_both(&disk, &mut model, 2 * CLUSTER + 8, &[0x5a; 16]);
        std::mem::forget(disk);

        let disk = open(&base, &dir);
        let after = read_vec(&disk, 0, original.len());
        // 新簇的映射没落盘：读到的是基础镜像里完整的旧数据，而不是覆盖文件里的内容。
        assert_eq!(after[9 * CLUSTER..10 * CLUSTER], original[9 * CLUSTER..10 * CLUSTER]);
        assert_eq!(disk.allocated_clusters(), 1);
        // 已映射的簇是原地改的；这里进程没有真的死，改动还在页缓存里，所以读得到。
        // （真掉电时这 16 字节可能丢，那是未 flush 写入的正常命运。）
        let mut expect = durable.clone();
        expect[2 * CLUSTER + 8..2 * CLUSTER + 24].fill(0x5a);
        assert_eq!(after, expect);
    }

    #[test]
    fn flush_writes_the_bitmap_and_skips_when_clean() {
        let dir = TempDir::new("cow-flush");
        let base = Arc::new(MemDisk::new(noise(100 * CLUSTER, 5), true));
        let disk = open(&base, &dir);
        let on_disk = |cluster: usize| {
            let mut byte = [0u8];
            read_exact_at(&disk.overlay, &mut byte, BITMAP_OFFSET + (cluster / 8) as u64).unwrap();
            byte[0] >> (cluster % 8) & 1 == 1
        };
        disk.write_all_at(70 * CLUSTER as u64, &noise(3 * CLUSTER, 40)).unwrap();
        assert!(!on_disk(70), "flush 之前映射不应出现在文件里");
        disk.flush().unwrap();
        assert!(!on_disk(69) && on_disk(70) && on_disk(71) && on_disk(72) && !on_disk(73));
        {
            let alloc = disk.lock();
            assert!(!alloc.any_dirty && alloc.dirty.iter().all(|d| !d));
        }
        assert!(!disk.unsynced.load(Ordering::Relaxed));
        disk.flush().unwrap();
        // 原地覆盖不改位图，但数据要 fsync。
        disk.write_all_at(71 * CLUSTER as u64, &[1; 512]).unwrap();
        assert!(disk.unsynced.load(Ordering::Relaxed));
        assert!(!disk.lock().any_dirty);
        disk.flush().unwrap();
        assert!(!disk.unsynced.load(Ordering::Relaxed));
    }

    #[test]
    fn run_scans_across_word_boundaries() {
        let dir = TempDir::new("cow-run");
        let base = Arc::new(MemDisk::new(vec![0u8; 300 * 512], true));
        let options = CowOptions { cluster_size: 512, ..Default::default() };
        let disk = CowDisk::open(base, dir.path().join("o.cow"), options).unwrap();
        assert_eq!(disk.run(0, 300), (false, 300));
        assert_eq!(disk.run(10, 5), (false, 5));
        disk.write_all_at(60 * 512, &vec![1u8; 140 * 512]).unwrap(); // 簇 60..200
        assert_eq!(disk.run(0, 300), (false, 60));
        assert_eq!(disk.run(60, 240), (true, 140));
        assert_eq!(disk.run(63, 1), (true, 1));
        assert_eq!(disk.run(64, 236), (true, 136));
        assert_eq!(disk.run(199, 101), (true, 1));
        assert_eq!(disk.run(200, 100), (false, 100));
        disk.write_all_at(0, &vec![1u8; 60 * 512]).unwrap();
        disk.write_all_at(200 * 512, &vec![1u8; 100 * 512]).unwrap();
        assert_eq!(disk.run(0, 300), (true, 300));
        assert_eq!(disk.allocated_clusters(), 300);
    }

    #[test]
    fn rejects_overlays_that_belong_to_another_base() {
        let dir = TempDir::new("cow-mismatch");
        let path = dir.path().join("o.cow");
        let base = Arc::new(MemDisk::new(noise(8 * CLUSTER, 6), true));
        let tagged = |id| CowOptions { base_id: id, ..Default::default() };
        drop(CowDisk::open(base.clone(), &path, tagged(0x1111)).unwrap());
        // 同一个基础镜像、同一个标识：可以。不提供标识：不检查。
        drop(CowDisk::open(base.clone(), &path, tagged(0x1111)).unwrap());
        drop(CowDisk::open(base.clone(), &path, tagged(0)).unwrap());
        // 标识变了，或者盘的大小变了：拒绝。
        assert!(CowDisk::open(base.clone(), &path, tagged(0x2222)).is_err());
        let bigger = Arc::new(MemDisk::new(noise(9 * CLUSTER, 6), true));
        assert!(CowDisk::open(bigger, &path, tagged(0x1111)).is_err());
        // 已有覆盖文件沿用它自己的簇大小。
        let reopened = CowDisk::open(base.clone(), &path, CowOptions { cluster_size: 65536, base_id: 0 }).unwrap();
        assert_eq!(reopened.cluster_size(), 4096);
        drop(reopened);

        // 不是覆盖文件的东西不能被悄悄覆盖掉。
        let other = dir.path().join("notes.txt");
        std::fs::write(&other, b"this is not an overlay, please keep it around for me. thanks a lot!").unwrap();
        assert!(CowDisk::open(base.clone(), &other, tagged(0)).is_err());
        assert!(std::fs::read(&other).unwrap().starts_with(b"this is not"));
        // 文件头损坏。
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[16] ^= 1;
        let broken = dir.path().join("broken.cow");
        std::fs::write(&broken, &bytes).unwrap();
        assert!(CowDisk::open(base.clone(), &broken, tagged(0)).is_err());
        // 非法的簇大小。
        assert!(CowDisk::open(base, dir.path().join("x.cow"), CowOptions { cluster_size: 1000, base_id: 0 }).is_err());
    }

    /// 测试里用的小随机数发生器（xorshift）。
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 16) as usize
        }
    }

    #[test]
    fn random_operations_match_a_plain_buffer() {
        // 不是簇的整数倍、也不是 64 簇的整数倍：位图的最后一个字和最后一簇都是不满的。
        let size = 150 * CLUSTER + 777;
        let dir = TempDir::new("cow-random");
        let original = noise(size, 7);
        let base = Arc::new(MemDisk::new(original.clone(), true));
        let mut model = original.clone();
        let mut disk = open(&base, &dir);
        let mut rng = Rng(0x1234_5678_9abc_def1);
        let lens = [[4096usize, 4096], [1, 511], [8192, 3], [100, 100]];
        for step in 0..3000 {
            // 长度偏小的居多，偶尔来一个跨很多簇的。
            let len = match rng.next() % 10 {
                0 => rng.next() % (20 * CLUSTER),
                1..=4 => rng.next() % 600,
                _ => (rng.next() % 4 + 1) * CLUSTER / if rng.next() % 2 == 0 { 1 } else { 8 },
            }
            .min(size);
            let offset = match rng.next() % 3 {
                0 => rng.next() % (size - len + 1),
                _ => (rng.next() % (size - len + 1)) / 512 * 512,
            };
            match rng.next() % 20 {
                0..=8 => {
                    let data = noise(len, step);
                    write_split(&disk, offset as u64, &data, &lens[rng.next() % lens.len()]).unwrap();
                    model[offset..offset + len].copy_from_slice(&data);
                }
                9..=17 => {
                    let got = read_split(&disk, offset as u64, len, &lens[rng.next() % lens.len()]);
                    assert_eq!(got, model[offset..offset + len], "第 {step} 步：读 {offset}+{len}");
                }
                18 => disk.flush().unwrap(),
                _ => {
                    // 关掉重开。
                    drop(disk);
                    disk = open(&base, &dir);
                }
            }
        }
        assert_eq!(read_vec(&disk, 0, size), model);
        drop(disk);
        assert_eq!(read_vec(&open(&base, &dir), 0, size), model);
        assert_eq!(base.snapshot(), original);
    }

    #[test]
    fn concurrent_writers_sharing_clusters_do_not_clobber_each_other() {
        // 四个线程各自拥有互相交错的 1000 字节条带：条带不对齐簇，所以相邻线程不断地
        // 同时往同一个新簇里写各自的那一部分——补全整簇时不能把别人刚写的数据盖回去。
        const THREADS: usize = 4;
        const STRIPE: usize = 1000;
        let size = 256 * CLUSTER;
        let dir = TempDir::new("cow-threads");
        let original = noise(size, 8);
        let base = Arc::new(MemDisk::new(original.clone(), true));
        let disk = Arc::new(open(&base, &dir));
        let stripes = size / STRIPE;

        let handles: Vec<_> = (0..THREADS)
            .map(|t| {
                let disk = disk.clone();
                std::thread::spawn(move || {
                    let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ (t as u64 + 1) << 32);
                    let mut mine: Vec<(usize, Vec<u8>)> = Vec::new();
                    for step in 0..2000 {
                        let stripe = (rng.next() % (stripes / THREADS)) * THREADS + t;
                        let start = stripe * STRIPE + rng.next() % 200;
                        let len = rng.next() % (STRIPE - 200) + 1;
                        let data = noise(len, (t * 1_000_000 + step) as u32);
                        disk.write_all_at(start as u64, &data).unwrap();
                        assert_eq!(read_vec(&*disk, start as u64, len), data, "自己条带里刚写的数据应当读得回来");
                        mine.push((start, data));
                        if step % 97 == 0 {
                            disk.flush().unwrap();
                        }
                    }
                    mine
                })
            })
            .collect();
        let mut model = original.clone();
        for handle in handles {
            // 各线程的条带互不重叠，所以按线程依次回放就是最终结果。
            for (start, data) in handle.join().unwrap() {
                model[start..start + data.len()].copy_from_slice(&data);
            }
        }
        assert_eq!(read_vec(&*disk, 0, size), model);
        drop(disk);
        assert_eq!(read_vec(&open(&base, &dir), 0, size), model, "重开之后内容不变");
        assert_eq!(base.snapshot(), original);
    }

    #[cfg(unix)]
    #[test]
    fn overlay_is_sparse() {
        use std::os::unix::fs::MetadataExt;

        /// 一块很大的全零只读盘，不占内存。
        struct Zeros(u64);
        impl Disk for Zeros {
            fn size(&self) -> u64 {
                self.0
            }
            fn read_only(&self) -> bool {
                true
            }
            unsafe fn read_at(&self, _offset: u64, bufs: &[IoBuf]) -> io::Result<()> {
                Cursor::new(bufs).zero(total_len(bufs) as usize)
            }
            unsafe fn write_at(&self, _offset: u64, _bufs: &[IoBuf]) -> io::Result<()> {
                unreachable!()
            }
            fn flush(&self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = TempDir::new("cow-sparse");
        let path = dir.path().join("big.cow");
        let size = 8u64 << 30;
        let disk = CowDisk::open(Arc::new(Zeros(size)), &path, CowOptions::default()).unwrap();
        disk.write_all_at(size - 4096, &[7u8; 4096]).unwrap();
        disk.write_all_at(3 << 30, &[9u8; 100]).unwrap();
        disk.flush().unwrap();
        assert_eq!(read_vec(&disk, size - 4096, 4096), [7u8; 4096]);
        let meta = std::fs::metadata(&path).unwrap();
        assert!(meta.len() > size, "逻辑长度覆盖整块盘");
        let used = meta.blocks() * 512;
        assert!(used < 16 << 20, "8 GiB 的盘只写了两簇，覆盖文件却占了 {used} 字节");
    }
}
