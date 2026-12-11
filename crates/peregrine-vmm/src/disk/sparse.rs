//! Android sparse 镜像（`super.img`、`userdata.img` 的发布格式）。
//!
//! 文件由一个头和一串 chunk 组成，每个 chunk 描述展开后连续的若干块：原样的数据（RAW）、
//! 同一个 4 字节图样重复（FILL）、不关心内容（DONT_CARE），或者只是一个校验和（CRC32）。
//! 这里不把它转换成 raw 文件，而是打开时建一张「展开后偏移 → chunk」的索引，读的时候
//! 二分定位：RAW 直接从文件里对应的位置读进目标缓冲区，其余两种就地填充。8 GiB 的
//! `super` 因此不需要 8 GiB 的临时文件，首次启动也不用等转换。

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use super::cursor::Cursor;
use super::file::{read_exact_at, rw_all, Mapping};
use super::{check_range, invalid, total_len, write_denied, Disk, IoBuf};

const MAGIC: u32 = 0xed26_ff3a;
const FILE_HEADER_LEN: usize = 28;
const CHUNK_HEADER_LEN: usize = 12;

const CHUNK_RAW: u16 = 0xcac1;
const CHUNK_FILL: u16 = 0xcac2;
const CHUNK_DONT_CARE: u16 = 0xcac3;
const CHUNK_CRC32: u16 = 0xcac4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// 数据在镜像文件的这个偏移处。
    Raw { file_offset: u64 },
    /// 这个 4 字节图样从区段开头起循环。
    Fill([u8; 4]),
    /// DONT_CARE，以及图样为全零的 FILL。
    Zero,
    /// 索引末尾的哨兵。
    End,
}

/// 展开后从 `start` 到下一项 `start` 之间的一段。
#[derive(Clone, Copy)]
struct Extent {
    start: u64,
    kind: Kind,
}

/// 只读的 Android sparse 镜像，对外是展开后的 raw 盘。
pub struct SparseImage {
    file: File,
    /// 整个镜像文件的只读映射；有它就直接从映射里拷，不调 read。
    map: Option<Mapping>,
    /// 拷之前先让系统把这一段一次备好。
    prefetch: bool,
    size: u64,
    /// 按展开后的偏移排序，首尾相接地覆盖 `[0, size)`，最后一项是哨兵。
    extents: Box<[Extent]>,
}

fn u16_at(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(buf[at..at + 2].try_into().unwrap())
}

fn u32_at(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(buf[at..at + 4].try_into().unwrap())
}

impl SparseImage {
    /// 文件是不是 Android sparse 格式（只看魔数）。不是的话应该当 raw 镜像用 [`super::FileDisk`]。
    pub fn probe(path: impl AsRef<Path>) -> io::Result<bool> {
        let mut magic = [0u8; 4];
        let mut file = File::open(path)?;
        // 不足 4 字节的文件肯定不是，不算错误。
        let mut got = 0;
        while got < magic.len() {
            match file.read(&mut magic[got..])? {
                0 => return Ok(false),
                n => got += n,
            }
        }
        Ok(u32::from_le_bytes(magic) == MAGIC)
    }

    pub fn open(path: impl AsRef<Path>) -> io::Result<SparseImage> {
        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        let mut header = [0u8; FILE_HEADER_LEN];
        if file_len < header.len() as u64 {
            return Err(invalid("sparse 镜像：文件比文件头还短"));
        }
        read_exact_at(&file, &mut header, 0)?;
        if u32_at(&header, 0) != MAGIC {
            return Err(invalid("不是 Android sparse 镜像（魔数不对）"));
        }
        let major = u16_at(&header, 4);
        let file_header_len = u16_at(&header, 8) as u64;
        let chunk_header_len = u16_at(&header, 10) as u64;
        let block = u32_at(&header, 12) as u64;
        let total_blocks = u32_at(&header, 16) as u64;
        let total_chunks = u32_at(&header, 20);
        if major != 1 {
            return Err(invalid(format!("sparse 镜像：不支持的主版本号 {major}")));
        }
        // 头可以比这里认识的更长（以后的次版本可能追加字段），但不能更短。
        if file_header_len < FILE_HEADER_LEN as u64 || chunk_header_len < CHUNK_HEADER_LEN as u64 {
            return Err(invalid("sparse 镜像：头部长度字段不合法"));
        }
        // FILL 的图样是 4 字节一组、从 chunk 开头循环的；块大小是 4 的倍数才能保证
        // 相邻的 FILL 可以合并、任意块边界上图样的相位都是 0。
        if block == 0 || block % 4 != 0 {
            return Err(invalid(format!("sparse 镜像：块大小 {block} 不合法")));
        }
        let size = block * total_blocks;

        let mut extents: Vec<Extent> = Vec::with_capacity(total_chunks as usize + 1);
        let mut push = |start: u64, kind: Kind| {
            // 相邻且内容规律相同的区段（连续的零、同一个图样）合并，索引更短。
            // RAW 各有各的文件偏移，天然不会相等。
            if extents.last().is_none_or(|last| last.kind != kind) {
                extents.push(Extent { start, kind });
            }
        };
        let mut at = file_header_len;
        let mut out_block = 0u64;
        for index in 0..total_chunks {
            let mut chunk = [0u8; CHUNK_HEADER_LEN];
            if at + chunk_header_len > file_len {
                return Err(invalid(format!("sparse 镜像：第 {index} 个 chunk 的头超出文件末尾")));
            }
            read_exact_at(&file, &mut chunk, at)?;
            let kind = u16_at(&chunk, 0);
            let blocks = u32_at(&chunk, 4) as u64;
            let total = u32_at(&chunk, 8) as u64;
            let data_at = at + chunk_header_len;
            let data_len = total
                .checked_sub(chunk_header_len)
                .ok_or_else(|| invalid(format!("sparse 镜像：第 {index} 个 chunk 的长度比头还短")))?;
            let bad_len =
                || invalid(format!("sparse 镜像：第 {index} 个 chunk（类型 {kind:#x}）的数据长度 {data_len} 不对"));
            if data_at + data_len > file_len {
                return Err(invalid(format!("sparse 镜像：第 {index} 个 chunk 的数据超出文件末尾（文件被截断？）")));
            }
            let start = out_block * block;
            match kind {
                CHUNK_RAW => {
                    if data_len != blocks * block {
                        return Err(bad_len());
                    }
                    if blocks > 0 {
                        push(start, Kind::Raw { file_offset: data_at });
                    }
                }
                CHUNK_FILL => {
                    if data_len != 4 {
                        return Err(bad_len());
                    }
                    let mut pattern = [0u8; 4];
                    read_exact_at(&file, &mut pattern, data_at)?;
                    if blocks > 0 {
                        push(start, if pattern == [0; 4] { Kind::Zero } else { Kind::Fill(pattern) });
                    }
                }
                CHUNK_DONT_CARE => {
                    if data_len != 0 {
                        return Err(bad_len());
                    }
                    if blocks > 0 {
                        push(start, Kind::Zero);
                    }
                }
                // 校验和 chunk 不产生数据。这里不校验它：那要把整个镜像读一遍，
                // 而下载的完整性由更外层（zip 的 CRC、AVB）负责。
                CHUNK_CRC32 => {
                    if data_len != 4 || blocks != 0 {
                        return Err(bad_len());
                    }
                }
                other => return Err(invalid(format!("sparse 镜像：第 {index} 个 chunk 的类型 {other:#x} 不认识"))),
            }
            out_block += blocks;
            at = data_at + data_len;
        }
        if out_block != total_blocks {
            return Err(invalid(format!(
                "sparse 镜像：各 chunk 合计 {out_block} 块，与文件头里的 {total_blocks} 块不符"
            )));
        }
        extents.push(Extent { start: size, kind: Kind::End });
        let mut image = SparseImage { file, map: None, prefetch: false, size, extents: extents.into_boxed_slice() };
        match mmap_mode() {
            0 => {}
            mode => {
                if let Err(e) = image.map_file(mode == 2) {
                    log::debug!("sparse 镜像映射不了（{e}），照常用读文件");
                }
            }
        }
        Ok(image)
    }

    /// 改为从整个文件的只读映射里读。`prefetch`：每次读之前先让系统把那一段一次备好。
    fn map_file(&mut self, prefetch: bool) -> io::Result<()> {
        self.map = Some(Mapping::new(&self.file)?);
        self.prefetch = prefetch;
        Ok(())
    }
}

/// `PEREGRINE_DISK_MMAP`：0 读文件，1 从映射里拷，2 先预取再从映射里拷（对照试验用）。
fn mmap_mode() -> u8 {
    std::env::var("PEREGRINE_DISK_MMAP").ok().and_then(|v| v.parse().ok()).unwrap_or(0)
}

impl Disk for SparseImage {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_only(&self) -> bool {
        true
    }

    unsafe fn read_at(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()> {
        let end = check_range(offset, total_len(bufs), self.size)?;
        if offset == end {
            return Ok(());
        }
        // 包含 offset 的区段：最后一个起点不超过它的。offset < size，所以落不到哨兵上。
        let mut index = self.extents.partition_point(|e| e.start <= offset) - 1;
        let mut cursor = Cursor::new(bufs);
        let mut pos = offset;
        while pos < end {
            let extent = self.extents[index];
            let len = (self.extents[index + 1].start.min(end) - pos) as usize;
            let within = pos - extent.start;
            match extent.kind {
                Kind::Raw { file_offset } => {
                    let at = file_offset + within;
                    match &self.map {
                        Some(map) => cursor.take(len, |delta, iov| {
                            if self.prefetch {
                                map.prefetch(at + delta, total_len(iov) as usize);
                            }
                            map.read_into(at + delta, iov)
                        })?,
                        None => cursor.take(len, |delta, iov| rw_all(&self.file, iov, at + delta, false))?,
                    }
                }
                Kind::Fill(pattern) => cursor.fill(len, pattern, (within % 4) as usize)?,
                Kind::Zero => cursor.zero(len)?,
                Kind::End => unreachable!("偏移已经检查过，不会走到哨兵"),
            }
            pos += len as u64;
            index += 1;
        }
        Ok(())
    }

    unsafe fn write_at(&self, _offset: u64, _bufs: &[IoBuf]) -> io::Result<()> {
        Err(write_denied("sparse 镜像"))
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::testutil::{noise, read_split, read_vec, TempDir};
    use std::path::PathBuf;

    const BLOCK: usize = 4096;

    enum Chunk<'a> {
        Raw(&'a [u8]),
        Fill([u8; 4], u32),
        DontCare(u32),
        Crc32(u32),
    }

    /// 生成 sparse 镜像的字节，同时独立地算出它展开后应有的内容。
    fn build(chunks: &[Chunk]) -> (Vec<u8>, Vec<u8>) {
        let mut body = Vec::new();
        let mut expanded = Vec::new();
        let mut chunk = |kind: u16, blocks: u32, data: &[u8]| {
            body.extend_from_slice(&kind.to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
            body.extend_from_slice(&blocks.to_le_bytes());
            body.extend_from_slice(&((CHUNK_HEADER_LEN + data.len()) as u32).to_le_bytes());
            body.extend_from_slice(data);
        };
        for c in chunks {
            match *c {
                Chunk::Raw(data) => {
                    assert_eq!(data.len() % BLOCK, 0);
                    chunk(CHUNK_RAW, (data.len() / BLOCK) as u32, data);
                    expanded.extend_from_slice(data);
                }
                Chunk::Fill(pattern, blocks) => {
                    chunk(CHUNK_FILL, blocks, &pattern);
                    for _ in 0..blocks as usize * BLOCK / 4 {
                        expanded.extend_from_slice(&pattern);
                    }
                }
                Chunk::DontCare(blocks) => {
                    chunk(CHUNK_DONT_CARE, blocks, &[]);
                    expanded.resize(expanded.len() + blocks as usize * BLOCK, 0);
                }
                Chunk::Crc32(value) => chunk(CHUNK_CRC32, 0, &value.to_le_bytes()),
            }
        }
        let mut image = Vec::new();
        image.extend_from_slice(&MAGIC.to_le_bytes());
        image.extend_from_slice(&1u16.to_le_bytes());
        image.extend_from_slice(&0u16.to_le_bytes());
        image.extend_from_slice(&(FILE_HEADER_LEN as u16).to_le_bytes());
        image.extend_from_slice(&(CHUNK_HEADER_LEN as u16).to_le_bytes());
        image.extend_from_slice(&(BLOCK as u32).to_le_bytes());
        image.extend_from_slice(&((expanded.len() / BLOCK) as u32).to_le_bytes());
        image.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
        image.extend_from_slice(&0u32.to_le_bytes());
        image.extend_from_slice(&body);
        (image, expanded)
    }

    fn write(dir: &TempDir, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn sample() -> (Vec<u8>, Vec<u8>) {
        let (a, b, c) = (noise(3 * BLOCK, 1), noise(BLOCK, 2), noise(2 * BLOCK, 3));
        build(&[
            Chunk::Fill([0; 4], 1),
            Chunk::Raw(&a),
            Chunk::DontCare(2),
            Chunk::DontCare(1),
            Chunk::Fill([0x11, 0x22, 0x33, 0x44], 2),
            Chunk::Fill([0x11, 0x22, 0x33, 0x44], 1),
            Chunk::Raw(&b),
            Chunk::Raw(&c),
            Chunk::Fill([0x7f; 4], 1),
            Chunk::Crc32(0xdead_beef),
            Chunk::DontCare(3),
        ])
    }

    #[test]
    fn expands_every_chunk_kind() {
        let dir = TempDir::new("sparse-all");
        let (image, expanded) = sample();
        let path = write(&dir, "s.img", &image);
        assert!(SparseImage::probe(&path).unwrap());
        let disk = SparseImage::open(&path).unwrap();
        assert_eq!(disk.size(), expanded.len() as u64);
        assert!(disk.read_only());
        assert_eq!(read_vec(&disk, 0, expanded.len()), expanded);
        // 相邻的同类区段合并了：零、RAW、零、图样、RAW、RAW、图样、零，外加哨兵。
        assert_eq!(disk.extents.len(), 9);
    }

    #[test]
    fn mapped_reads_match_file_reads() {
        let dir = TempDir::new("sparse-map");
        let (image, expanded) = sample();
        let path = write(&dir, "s.img", &image);
        for prefetch in [false, true] {
            let mut disk = SparseImage::open(&path).unwrap();
            disk.map_file(prefetch).unwrap();
            assert_eq!(read_vec(&disk, 0, expanded.len()), expanded);
            let size = expanded.len();
            for boundary in (BLOCK..size).step_by(BLOCK) {
                let (start, end) = (boundary.saturating_sub(513), (boundary + 4099).min(size));
                assert_eq!(read_vec(&disk, start as u64, end - start), expanded[start..end], "{start}..{end}");
            }
        }
    }

    #[test]
    fn reads_across_chunk_boundaries_at_odd_offsets() {
        let dir = TempDir::new("sparse-cross");
        let (image, expanded) = sample();
        let disk = SparseImage::open(write(&dir, "s.img", &image)).unwrap();
        let size = expanded.len();
        // 每个 chunk 边界前后各取一段，起点故意不对齐（图样的相位要跟着变）。
        for boundary in (BLOCK..size).step_by(BLOCK) {
            for (before, after) in [(1usize, 1usize), (3, 9), (513, 4099), (BLOCK, 2 * BLOCK + 7)] {
                let start = boundary.saturating_sub(before);
                let end = (boundary + after).min(size);
                assert_eq!(read_vec(&disk, start as u64, end - start), expanded[start..end], "{start}..{end}");
            }
        }
        // 一个请求拆成很多段零碎的缓冲区、跨过所有 chunk。
        let lens = [1usize, 4095, 7, 8192, 0, 513, 3, 20000, 4096];
        let got = read_split(&disk, 5, size - 5, &lens);
        assert_eq!(got, expanded[5..]);
    }

    #[test]
    fn rejects_writes_and_out_of_range_reads() {
        let dir = TempDir::new("sparse-ro");
        let (image, expanded) = sample();
        let disk = SparseImage::open(write(&dir, "s.img", &image)).unwrap();
        assert!(disk.write_all_at(0, &[0u8; 512]).is_err());
        let mut buf = [0u8; 512];
        assert!(disk.read_exact_at(expanded.len() as u64 - 511, &mut buf).is_err());
        assert!(disk.read_exact_at(u64::MAX - 100, &mut buf).is_err());
        disk.read_exact_at(expanded.len() as u64 - 512, &mut buf).unwrap();
        disk.read_exact_at(expanded.len() as u64, &mut []).unwrap();
    }

    #[test]
    fn probe_tells_raw_images_apart() {
        let dir = TempDir::new("sparse-probe");
        assert!(!SparseImage::probe(write(&dir, "raw.img", &noise(8192, 9))).unwrap());
        assert!(!SparseImage::probe(write(&dir, "tiny.img", &[0x3a, 0xff])).unwrap());
        assert!(!SparseImage::probe(write(&dir, "empty.img", &[])).unwrap());
        assert!(SparseImage::probe(dir.path().join("missing.img")).is_err());
        assert!(SparseImage::open(write(&dir, "raw2.img", &noise(8192, 9))).is_err());

        // open_image 按探测结果选后端，两种格式读出来的内容一样。
        let (image, expanded) = sample();
        let sparse = crate::disk::open_image(write(&dir, "s.img", &image)).unwrap();
        let raw = crate::disk::open_image(write(&dir, "r.img", &expanded)).unwrap();
        assert_eq!(sparse.size(), raw.size());
        assert!(sparse.read_only() && raw.read_only());
        assert_eq!(read_vec(&*sparse, 4000, 30000), read_vec(&*raw, 4000, 30000));
    }

    #[test]
    fn rejects_malformed_images() {
        let dir = TempDir::new("sparse-bad");
        let data = noise(2 * BLOCK, 4);
        let (image, _) = build(&[Chunk::Raw(&data), Chunk::DontCare(1)]);

        // 文件被截断：RAW 数据不完整。
        assert!(SparseImage::open(write(&dir, "cut.img", &image[..image.len() - 100])).is_err());
        // 文件头里的总块数和 chunk 合计对不上。
        let mut wrong_total = image.clone();
        wrong_total[16..20].copy_from_slice(&9u32.to_le_bytes());
        assert!(SparseImage::open(write(&dir, "total.img", &wrong_total)).is_err());
        // 不认识的 chunk 类型。
        let mut wrong_kind = image.clone();
        wrong_kind[FILE_HEADER_LEN..FILE_HEADER_LEN + 2].copy_from_slice(&0xcac9u16.to_le_bytes());
        assert!(SparseImage::open(write(&dir, "kind.img", &wrong_kind)).is_err());
        // RAW chunk 声称的块数和实际数据长度不一致。
        let mut wrong_len = image.clone();
        wrong_len[FILE_HEADER_LEN + 4..FILE_HEADER_LEN + 8].copy_from_slice(&3u32.to_le_bytes());
        assert!(SparseImage::open(write(&dir, "len.img", &wrong_len)).is_err());
        // 主版本号不对。
        let mut wrong_version = image.clone();
        wrong_version[4] = 2;
        assert!(SparseImage::open(write(&dir, "ver.img", &wrong_version)).is_err());
        // 原样的镜像是好的。
        assert!(SparseImage::open(write(&dir, "ok.img", &image)).is_ok());
    }
}
