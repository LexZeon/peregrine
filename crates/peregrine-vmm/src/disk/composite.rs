//! 把若干块盘拼成一块带 GPT 分区表的虚拟盘。
//!
//! ```text
//! 扇区 0            保护性 MBR
//! 扇区 1            主 GPT 头
//! 扇区 2..34        主分区表项（128 项 × 128 字节）
//! 1 MiB 起          各个分区，每个都从 1 MiB 的整数倍开始
//! 最后 33 个扇区     备份分区表项，然后是备份 GPT 头（最后一个扇区）
//! ```
//!
//! 安卓的镜像包是一个分区一个文件；客户机要的是一块分好区的盘。分区表在构造时一次生成、
//! 放在内存里，读它就是一次内存拷贝；读写分区则是换算偏移之后原样交给对应的成员盘，
//! 不经过任何中转。分区之间的空隙读出来是零；分区表和空隙都不可写。

use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use super::cursor::Cursor;
use super::{align_up, check_range, crc32, invalid, total_len, write_denied, Disk, IoBuf};

const SECTOR: u64 = 512;
/// 分区的对齐粒度，也是整块盘大小的粒度。
const ALIGN: u64 = 1 << 20;
const ENTRY_COUNT: usize = 128;
const ENTRY_LEN: usize = 128;
const ENTRIES_LEN: usize = ENTRY_COUNT * ENTRY_LEN;
/// 盘头：MBR + GPT 头 + 分区表项。
const HEAD_LEN: u64 = 2 * SECTOR + ENTRIES_LEN as u64;
/// 盘尾：分区表项 + GPT 头。
const TAIL_LEN: u64 = ENTRIES_LEN as u64 + SECTOR;
const GPT_HEADER_LEN: usize = 92;
/// 分区名最多 36 个 UTF-16 码元。
const NAME_UNITS: usize = 36;

/// GUID，按书写顺序保存（即 RFC 9562 的大端字节序）。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Guid([u8; 16]);

impl Guid {
    /// 「Linux 文件系统数据」分区类型：0FC63DAF-8483-4772-8E79-3D69D8477DE4。
    pub const LINUX_FILESYSTEM: Guid =
        Guid([0x0f, 0xc6, 0x3d, 0xaf, 0x84, 0x83, 0x47, 0x72, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4]);

    /// 由名字确定性地派生一个 GUID（第 8 版，即「自定义算法」）。
    ///
    /// 同样的输入永远得到同样的结果，所以分区的 PARTUUID、盘的 GUID 不会每次启动都变。
    /// 这个算法因此也是对外格式的一部分：改了它，已有实例看到的 GUID 就全变了。
    pub fn derive(namespace: &str, name: &str) -> Guid {
        let hash = |basis: u64| {
            // FNV-1a；命名空间和名字之间垫一个 0，免得 ("ab","c") 和 ("a","bc") 撞在一起。
            let mut h = basis;
            for &byte in namespace.as_bytes().iter().chain(&[0u8]).chain(name.as_bytes()) {
                h = (h ^ byte as u64).wrapping_mul(0x0000_0100_0000_01b3);
            }
            // FNV 的高位搅得不够匀，再过一遍 splitmix64 的收尾。
            h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            h ^ (h >> 31)
        };
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&hash(0xcbf2_9ce4_8422_2325).to_be_bytes());
        bytes[8..].copy_from_slice(&hash(0x6c62_272e_07bb_0142).to_be_bytes());
        bytes[6] = bytes[6] & 0x0f | 0x80; // 版本 8
        bytes[8] = bytes[8] & 0x3f | 0x80; // RFC 变体
        Guid(bytes)
    }

    /// GPT 里的存放形式：前三个字段小端，后两个字段照原样。
    pub fn to_gpt_bytes(self) -> [u8; 16] {
        let mut b = self.0;
        b[0..4].reverse();
        b[4..6].reverse();
        b[6..8].reverse();
        b
    }

    pub fn from_gpt_bytes(bytes: [u8; 16]) -> Guid {
        // 字段内的字节反转是它自己的逆运算。
        Guid(Guid(bytes).to_gpt_bytes())
    }
}

impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, byte) in self.0.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                f.write_str("-")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// 组合盘的一个分区：名字，以及提供内容的盘。
pub struct Partition {
    pub name: String,
    pub disk: Arc<dyn Disk>,
}

impl Partition {
    pub fn new(name: impl Into<String>, disk: Arc<dyn Disk>) -> Partition {
        Partition { name: name.into(), disk }
    }
}

/// 分区在组合盘里的位置（都是字节）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionInfo {
    pub name: String,
    pub guid: Guid,
    pub offset: u64,
    /// 分区表里登记的长度：成员盘的大小向上取整到扇区。
    pub size: u64,
    pub read_only: bool,
}

enum Kind {
    /// 分区表所在的区域，内容在内存里。
    Table(Box<[u8]>),
    /// 第几个成员盘。
    Member(usize),
    /// 空隙，读出来是零。
    Gap,
    /// 末尾的哨兵。
    End,
}

/// 从 `start` 到下一项 `start` 之间的一段。
struct Region {
    start: u64,
    kind: Kind,
}

struct Member {
    disk: Arc<dyn Disk>,
    writable: bool,
    /// 上次 flush 之后被写过。一次 FLUSH 因此只落盘真正写过的成员，
    /// 而不是把十几个分区背后的文件挨个 fsync 一遍。
    dirty: AtomicBool,
    /// 同一成员的 flush 排队做。没有它的话，两个队列同时来 FLUSH 时，后一个看到标记已经被前一个
    /// 清掉就直接返回成功了，而前一个的 fsync 还没做完：客户机以为落盘了的数据其实还没落。
    flushing: Mutex<()>,
}

pub struct CompositeDisk {
    size: u64,
    read_only: bool,
    disk_guid: Guid,
    /// 按偏移排序、首尾相接地覆盖整块盘，最后一项是哨兵。
    regions: Box<[Region]>,
    /// 与 `partitions` 一一对应。
    members: Box<[Member]>,
    partitions: Box<[PartitionInfo]>,
}

impl CompositeDisk {
    /// 按给定顺序把各个分区拼成一块盘。
    ///
    /// `label` 用来派生盘和各分区的 GUID：同一个 `label` 加同样的分区名，每次得到的
    /// GUID 都一样；两块不同的盘应当用不同的 `label`。
    pub fn new(label: &str, partitions: Vec<Partition>) -> io::Result<CompositeDisk> {
        if partitions.len() > ENTRY_COUNT {
            return Err(invalid(format!("分区太多：{} 个，GPT 表只放得下 {ENTRY_COUNT} 个", partitions.len())));
        }
        let too_big = || invalid("组合盘太大");
        let mut infos: Vec<PartitionInfo> = Vec::with_capacity(partitions.len());
        let mut end = HEAD_LEN;
        for part in &partitions {
            let name = part.name.as_str();
            if name.is_empty() || name.encode_utf16().count() > NAME_UNITS || name.contains('\0') {
                return Err(invalid(format!("分区名 {name:?} 不合法（1 到 {NAME_UNITS} 个 UTF-16 码元）")));
            }
            if infos.iter().any(|other| other.name == name) {
                return Err(invalid(format!("分区名 {name} 重复")));
            }
            let (len, read_only) = (part.disk.size(), part.disk.read_only());
            if len == 0 {
                return Err(invalid(format!("分区 {name} 是空的")));
            }
            // 只读成员可以不是扇区的整数倍，尾巴补零就行；可写成员不行——客户机写最后
            // 一个扇区时，超出成员盘的那部分没有地方放。
            if !read_only && len % SECTOR != 0 {
                return Err(invalid(format!("可写分区 {name} 的大小 {len} 不是 {SECTOR} 的整数倍")));
            }
            let offset = align_up(end, ALIGN);
            let size = len.checked_next_multiple_of(SECTOR).ok_or_else(too_big)?;
            end = offset.checked_add(size).ok_or_else(too_big)?;
            infos.push(PartitionInfo {
                name: name.to_owned(),
                guid: Guid::derive(label, &format!("partition/{name}")),
                offset,
                size,
                read_only,
            });
        }
        let size = end
            .checked_add(TAIL_LEN)
            .and_then(|v| v.checked_next_multiple_of(ALIGN))
            .ok_or_else(too_big)?;
        let disk_guid = Guid::derive(label, "disk");
        let (head, tail) = build_tables(disk_guid, size, &infos);

        let mut regions = vec![Region { start: 0, kind: Kind::Table(head) }];
        let mut covered = HEAD_LEN;
        for (index, (info, part)) in infos.iter().zip(&partitions).enumerate() {
            if info.offset > covered {
                regions.push(Region { start: covered, kind: Kind::Gap });
            }
            regions.push(Region { start: info.offset, kind: Kind::Member(index) });
            covered = info.offset + part.disk.size();
        }
        if size - TAIL_LEN > covered {
            regions.push(Region { start: covered, kind: Kind::Gap });
        }
        regions.push(Region { start: size - TAIL_LEN, kind: Kind::Table(tail) });
        regions.push(Region { start: size, kind: Kind::End });

        let members: Box<[Member]> = partitions
            .into_iter()
            .map(|part| Member {
                writable: !part.disk.read_only(),
                disk: part.disk,
                dirty: AtomicBool::new(false),
                flushing: Mutex::new(()),
            })
            .collect();
        Ok(CompositeDisk {
            size,
            read_only: members.iter().all(|m| !m.writable),
            disk_guid,
            regions: regions.into_boxed_slice(),
            members,
            partitions: infos.into_boxed_slice(),
        })
    }

    pub fn partitions(&self) -> &[PartitionInfo] {
        &self.partitions
    }

    pub fn disk_guid(&self) -> Guid {
        self.disk_guid
    }

    /// 包含 `offset` 的那一段：最后一个起点不超过它的。调用前已确认 `offset < size`。
    #[inline]
    fn locate(&self, offset: u64) -> usize {
        self.regions.partition_point(|r| r.start <= offset) - 1
    }

    fn describe(&self, region: &Region) -> String {
        match region.kind {
            Kind::Member(index) => format!("分区 {} ", self.partitions[index].name),
            Kind::Table(_) => "GPT 分区表".into(),
            Kind::Gap | Kind::End => "分区之间的空隙".into(),
        }
    }
}

/// 生成盘头（保护性 MBR、主 GPT 头、表项）和盘尾（表项、备份 GPT 头）。
fn build_tables(disk_guid: Guid, size: u64, parts: &[PartitionInfo]) -> (Box<[u8]>, Box<[u8]>) {
    let sectors = size / SECTOR;
    let (head_sectors, tail_sectors) = (HEAD_LEN / SECTOR, TAIL_LEN / SECTOR);

    let mut entries = vec![0u8; ENTRIES_LEN];
    for (entry, part) in entries.chunks_exact_mut(ENTRY_LEN).zip(parts) {
        entry[0..16].copy_from_slice(&Guid::LINUX_FILESYSTEM.to_gpt_bytes());
        entry[16..32].copy_from_slice(&part.guid.to_gpt_bytes());
        entry[32..40].copy_from_slice(&(part.offset / SECTOR).to_le_bytes());
        // 末扇区是闭区间。
        entry[40..48].copy_from_slice(&((part.offset + part.size) / SECTOR - 1).to_le_bytes());
        // 48..56 是属性位，全零。
        for (unit, out) in part.name.encode_utf16().zip(entry[56..].chunks_exact_mut(2)) {
            out.copy_from_slice(&unit.to_le_bytes());
        }
    }
    let entries_crc = crc32(&entries);

    let header = |this: u64, other: u64, entries_at: u64| {
        let mut h = [0u8; SECTOR as usize];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&(GPT_HEADER_LEN as u32).to_le_bytes());
        h[24..32].copy_from_slice(&this.to_le_bytes());
        h[32..40].copy_from_slice(&other.to_le_bytes());
        // 可用区间：盘头之后、盘尾之前（闭区间）。
        h[40..48].copy_from_slice(&head_sectors.to_le_bytes());
        h[48..56].copy_from_slice(&(sectors - tail_sectors - 1).to_le_bytes());
        h[56..72].copy_from_slice(&disk_guid.to_gpt_bytes());
        h[72..80].copy_from_slice(&entries_at.to_le_bytes());
        h[80..84].copy_from_slice(&(ENTRY_COUNT as u32).to_le_bytes());
        h[84..88].copy_from_slice(&(ENTRY_LEN as u32).to_le_bytes());
        h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        // 头自己的 CRC 是在该字段为零的情况下算的。
        let crc = crc32(&h[..GPT_HEADER_LEN]);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        h
    };

    // 保护性 MBR：一个类型 0xEE 的分区占住整块盘，不认识 GPT 的工具就不会把它当成空盘。
    let mut mbr = [0u8; SECTOR as usize];
    mbr[447..450].copy_from_slice(&[0x00, 0x02, 0x00]);
    mbr[450] = 0xee;
    mbr[451..454].copy_from_slice(&[0xff, 0xff, 0xff]);
    mbr[454..458].copy_from_slice(&1u32.to_le_bytes());
    mbr[458..462].copy_from_slice(&u32::try_from(sectors - 1).unwrap_or(u32::MAX).to_le_bytes());
    mbr[510..512].copy_from_slice(&[0x55, 0xaa]);

    let mut head = Vec::with_capacity(HEAD_LEN as usize);
    head.extend_from_slice(&mbr);
    head.extend_from_slice(&header(1, sectors - 1, 2));
    head.extend_from_slice(&entries);
    let mut tail = Vec::with_capacity(TAIL_LEN as usize);
    tail.extend_from_slice(&entries);
    tail.extend_from_slice(&header(sectors - 1, 1, sectors - tail_sectors));
    (head.into_boxed_slice(), tail.into_boxed_slice())
}

impl Disk for CompositeDisk {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    unsafe fn read_at(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()> {
        let end = check_range(offset, total_len(bufs), self.size)?;
        if offset == end {
            return Ok(());
        }
        let mut index = self.locate(offset);
        let mut cursor = Cursor::new(bufs);
        let mut pos = offset;
        // 绝大多数请求落在一个分区里：循环只走一圈，游标把缓冲区数组原样交给成员盘。
        while pos < end {
            let region = &self.regions[index];
            let len = (self.regions[index + 1].start.min(end) - pos) as usize;
            let within = pos - region.start;
            match &region.kind {
                Kind::Member(member) => {
                    let disk = &self.members[*member].disk;
                    cursor.take(len, |delta, iov| disk.read_at(within + delta, iov))?;
                }
                Kind::Table(bytes) => cursor.copy_from(&bytes[within as usize..within as usize + len])?,
                Kind::Gap => cursor.zero(len)?,
                Kind::End => unreachable!("偏移已经检查过，不会走到哨兵"),
            }
            pos += len as u64;
            index += 1;
        }
        Ok(())
    }

    unsafe fn write_at(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()> {
        let end = check_range(offset, total_len(bufs), self.size)?;
        if offset == end {
            return Ok(());
        }
        let first = self.locate(offset);
        // 先确认涉及的每一段都可写再动手：不能前半个请求已经写进了一个分区，
        // 才发现后半个落在只读的分区上。
        let mut index = first;
        while self.regions[index].start < end {
            let region = &self.regions[index];
            if !matches!(region.kind, Kind::Member(member) if self.members[member].writable) {
                return Err(write_denied(&self.describe(region)));
            }
            index += 1;
        }
        let mut index = first;
        let mut cursor = Cursor::new(bufs);
        let mut pos = offset;
        while pos < end {
            let region = &self.regions[index];
            let len = (self.regions[index + 1].start.min(end) - pos) as usize;
            let within = pos - region.start;
            let Kind::Member(member) = region.kind else { unreachable!("上面已经确认过都是成员盘") };
            let member = &self.members[member];
            cursor.take(len, |delta, iov| member.disk.write_at(within + delta, iov))?;
            // 写完才置：flush 是先清标记再落盘的（道理同 COW 层的 unsynced）。
            member.dirty.store(true, Ordering::Release);
            pos += len as u64;
            index += 1;
        }
        Ok(())
    }

    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        let end = check_range(offset, len, self.size)?;
        if offset == end {
            return Ok(());
        }
        let mut index = self.locate(offset);
        let mut pos = offset;
        // 只转给可写的成员盘；分区表、空隙、只读分区上的就忽略（DISCARD 只是提示）。
        while pos < end {
            let region = &self.regions[index];
            let next = self.regions[index + 1].start.min(end);
            if let Kind::Member(member) = region.kind {
                let member = &self.members[member];
                if member.writable {
                    member.disk.discard(pos - region.start, next - pos)?;
                    // 打洞改的是文件的块映射，下一次 FLUSH 要把它落盘。
                    member.dirty.store(true, Ordering::Release);
                }
            }
            pos = next;
            index += 1;
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        let mut result = Ok(());
        for member in self.members.iter().filter(|m| m.writable) {
            // 标记是 flush 开始时清的，所以不拿锁看到「没写过」并不说明落盘了：可能有一个
            // flush 正在刷它。必须排在它后面。没有争用时加一次锁只要几十纳秒。
            let _turn = member.flushing.lock().unwrap_or_else(PoisonError::into_inner);
            if !member.dirty.swap(false, Ordering::AcqRel) {
                continue;
            }
            if let Err(e) = member.disk.flush() {
                // 留着标记下次重试；其余成员照样落盘，最后报告第一个错误。
                member.dirty.store(true, Ordering::Release);
                result = result.and(Err(e));
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::testutil::{noise, read_split, read_vec, write_split, MemDisk};
    use crate::disk::IoBuf;

    const MIB: usize = 1 << 20;

    // ---- 独立于生成代码的 GPT 解析：照着 UEFI 规范从字节里读，CRC 也换一种算法另算 ----

    fn crc32_bitwise(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 == 1 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
            }
        }
        crc ^ 0xffff_ffff
    }

    fn le32(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    fn le64(b: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
    }

    #[derive(Debug, PartialEq)]
    struct Entry {
        type_guid: [u8; 16],
        guid: [u8; 16],
        first_lba: u64,
        last_lba: u64,
        attributes: u64,
        name: String,
    }

    #[derive(Debug, PartialEq)]
    struct Gpt {
        this_lba: u64,
        other_lba: u64,
        first_usable: u64,
        last_usable: u64,
        disk_guid: [u8; 16],
        entries_lba: u64,
        entries: Vec<Entry>,
    }

    fn parse_gpt(image: &[u8], header_lba: u64) -> Gpt {
        let h = &image[header_lba as usize * 512..][..512];
        assert_eq!(&h[0..8], b"EFI PART", "签名");
        assert_eq!(le32(h, 8), 0x0001_0000, "版本 1.0");
        let header_len = le32(h, 12) as usize;
        assert_eq!(header_len, 92);
        let mut zeroed = h[..header_len].to_vec();
        zeroed[16..20].fill(0);
        assert_eq!(le32(h, 16), crc32_bitwise(&zeroed), "头部 CRC");
        assert_eq!(le32(h, 20), 0, "保留字段");
        assert!(h[header_len..].iter().all(|&b| b == 0), "头之后到扇区末尾应为零");
        let (entries_lba, count, entry_len) = (le64(h, 72), le32(h, 80) as usize, le32(h, 84) as usize);
        assert_eq!((count, entry_len), (128, 128));
        let table = &image[entries_lba as usize * 512..][..count * entry_len];
        assert_eq!(le32(h, 88), crc32_bitwise(table), "表项 CRC");
        let mut entries = Vec::new();
        for raw in table.chunks_exact(entry_len) {
            if raw.iter().all(|&b| b == 0) {
                continue;
            }
            let units: Vec<u16> = raw[56..128]
                .chunks_exact(2)
                .map(|u| u16::from_le_bytes([u[0], u[1]]))
                .take_while(|&u| u != 0)
                .collect();
            entries.push(Entry {
                type_guid: raw[0..16].try_into().unwrap(),
                guid: raw[16..32].try_into().unwrap(),
                first_lba: le64(raw, 32),
                last_lba: le64(raw, 40),
                attributes: le64(raw, 48),
                name: String::from_utf16(&units).unwrap(),
            });
        }
        Gpt {
            this_lba: le64(h, 24),
            other_lba: le64(h, 32),
            first_usable: le64(h, 40),
            last_usable: le64(h, 48),
            disk_guid: h[56..72].try_into().unwrap(),
            entries_lba,
            entries,
        }
    }

    // ---- 测试用的盘 ----

    struct Fixture {
        disk: CompositeDisk,
        members: Vec<Arc<MemDisk>>,
    }

    /// (名字, 大小, 是否只读)
    fn fixture(label: &str, spec: &[(&str, usize, bool)]) -> Fixture {
        let members: Vec<Arc<MemDisk>> = spec
            .iter()
            .enumerate()
            .map(|(i, &(_, len, read_only))| Arc::new(MemDisk::new(noise(len, 100 + i as u32), read_only)))
            .collect();
        let parts = spec.iter().zip(&members).map(|(&(name, ..), m)| Partition::new(name, m.clone())).collect();
        Fixture { disk: CompositeDisk::new(label, parts).unwrap(), members }
    }

    fn sample() -> Fixture {
        fixture(
            "test",
            &[
                ("boot_a", 3000, true),         // 只读、不是扇区的整数倍
                ("misc", MIB, false),           // 正好 1 MiB：与下一个分区紧挨着
                ("userdata", MIB + 4096, false),
                ("元数据🙂", 8192, true),       // 非 ASCII、含 BMP 之外的字符
                ("metadata", 512, false),
            ],
        )
    }

    #[test]
    fn gpt_passes_an_independent_parser() {
        let f = sample();
        let size = f.disk.size() as usize;
        assert_eq!(size % MIB, 0);
        let image = read_vec(&f.disk, 0, size);
        let sectors = (size / 512) as u64;

        // 保护性 MBR。
        assert_eq!(&image[510..512], &[0x55, 0xaa]);
        assert_eq!(image[446 + 4], 0xee);
        assert_eq!(le32(&image, 446 + 8), 1);
        assert_eq!(le32(&image, 446 + 12) as u64, sectors - 1);
        assert!(image[..446].iter().all(|&b| b == 0));
        assert!(image[462..510].iter().all(|&b| b == 0), "其余三个 MBR 分区项为空");

        let primary = parse_gpt(&image, 1);
        assert_eq!((primary.this_lba, primary.other_lba, primary.entries_lba), (1, sectors - 1, 2));
        assert_eq!((primary.first_usable, primary.last_usable), (34, sectors - 34));
        let backup = parse_gpt(&image, sectors - 1);
        assert_eq!((backup.this_lba, backup.other_lba, backup.entries_lba), (sectors - 1, 1, sectors - 33));
        assert_eq!(primary.entries, backup.entries, "主备表项一致");
        assert_eq!(primary.disk_guid, backup.disk_guid);
        assert_eq!((backup.first_usable, backup.last_usable), (34, sectors - 34));
        assert_eq!(primary.disk_guid, f.disk.disk_guid().to_gpt_bytes());

        let names: Vec<&str> = primary.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["boot_a", "misc", "userdata", "元数据🙂", "metadata"]);
        // 0FC63DAF-8483-4772-8E79-3D69D8477DE4 在盘上的字节序。
        let linux_fs = [0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4];
        let sizes_in_sectors = [6u64, 2048, 2056, 16, 1];
        let mut previous_end = 33;
        for ((entry, info), sectors_len) in primary.entries.iter().zip(f.disk.partitions()).zip(sizes_in_sectors) {
            assert_eq!(entry.type_guid, linux_fs);
            assert_eq!(entry.attributes, 0);
            assert_eq!(entry.first_lba % 2048, 0, "{} 应按 1 MiB 对齐", entry.name);
            assert!(entry.first_lba > previous_end, "分区不能重叠");
            assert_eq!(entry.last_lba - entry.first_lba + 1, sectors_len);
            assert!(entry.last_lba <= primary.last_usable);
            assert_eq!((entry.first_lba * 512, sectors_len * 512), (info.offset, info.size));
            assert_eq!(entry.guid, info.guid.to_gpt_bytes());
            previous_end = entry.last_lba;
        }
        let mut guids: Vec<_> = primary.entries.iter().map(|e| e.guid).collect();
        guids.sort();
        guids.dedup();
        assert_eq!(guids.len(), 5, "分区 GUID 互不相同");
        assert!(!f.disk.read_only());
    }

    #[test]
    fn guids_are_stable_and_derived_from_names() {
        let spec = [("super", 4096usize, true), ("misc", 4096, false)];
        let (a, b) = (fixture("os", &spec), fixture("os", &spec));
        assert_eq!(read_vec(&a.disk, 0, 34 * 512), read_vec(&b.disk, 0, 34 * 512), "分区表逐字节相同");
        assert_eq!(a.disk.partitions(), b.disk.partitions());

        let other = fixture("data", &spec);
        assert_ne!(a.disk.disk_guid(), other.disk.disk_guid());
        assert_ne!(a.disk.partitions()[0].guid, other.disk.partitions()[0].guid);
        assert_ne!(a.disk.partitions()[0].guid, a.disk.partitions()[1].guid);

        // 把算法钉死：这个值变了，说明已有实例的 GUID 会跟着变。
        let guid = Guid::derive("peregrine", "super");
        assert_eq!(guid.to_string(), PINNED_GUID);
        let text = guid.to_string();
        assert_eq!(&text[14..15], "8", "版本 8");
        assert!(matches!(&text[19..20], "8" | "9" | "a" | "b"), "RFC 变体");
        assert_eq!(Guid::from_gpt_bytes(guid.to_gpt_bytes()), guid);
        assert_eq!(Guid::LINUX_FILESYSTEM.to_string(), "0fc63daf-8483-4772-8e79-3d69d8477de4");
        assert_ne!(Guid::derive("ab", "c"), Guid::derive("a", "bc"));
    }

    const PINNED_GUID: &str = "6a9604be-fe07-8d58-9c93-7b0a2e7413ed";

    #[test]
    fn reads_span_tables_gaps_and_partitions() {
        let f = sample();
        let size = f.disk.size() as usize;
        let image = read_vec(&f.disk, 0, size);
        // 照着分区表独立地拼出期望的整盘内容。
        let mut expect = vec![0u8; size];
        for (info, member) in f.disk.partitions().iter().zip(&f.members) {
            let data = member.snapshot();
            expect[info.offset as usize..info.offset as usize + data.len()].copy_from_slice(&data);
        }
        let (head, tail) = (34 * 512, size - 33 * 512);
        assert_eq!(image[head..tail], expect[head..tail], "分区内容与空隙");
        assert!(image[head..MIB].iter().all(|&b| b == 0), "表项之后到第一个分区之前是零");
        // boot_a 只有 3000 字节，分区占 6 个扇区，多出来的 72 字节读出来是零。
        assert!(image[MIB + 3000..MIB + 3072].iter().all(|&b| b == 0));

        // 各种跨边界的读：分区表→空隙→分区，分区→分区，分区→空隙→备份表，缓冲区切得很碎。
        let lens = [1usize, 511, 4096, 3, 70000, 513];
        for (start, len) in [
            (0usize, MIB + 4096),
            (34 * 512 - 5, 10),
            (MIB + 2990, 200),
            (2 * MIB - 4096, 3 * MIB),
            (3 * MIB - 1, 2),
            (size - MIB - 100, MIB + 100),
            (size - 512, 512),
            (513, size - 1024),
        ] {
            assert_eq!(read_split(&f.disk, start as u64, len, &lens), image[start..start + len], "{start}+{len}");
        }
        // 落在一个分区里的请求只调用成员盘一次。
        let before = f.members[2].reads.load(Ordering::Relaxed);
        read_split(&f.disk, f.disk.partitions()[2].offset + 512, 65536, &[4096, 512]);
        assert_eq!(f.members[2].reads.load(Ordering::Relaxed), before + 1);
        // 越界。
        let mut buf = [0u8; 1024];
        assert!(f.disk.read_exact_at(size as u64 - 512, &mut buf).is_err());
    }

    #[test]
    fn discards_reach_writable_members_only() {
        let f = sample();
        let parts = f.disk.partitions().to_vec();
        let (boot, misc, userdata) = (&parts[0], &parts[1], &parts[2]);
        // 从盘头（分区表）一直到 userdata 里 8 KiB：分区表、只读的 boot_a、空隙都跳过，
        // misc 整个、userdata 的开头按各自的偏移收到。
        f.disk.discard(0, userdata.offset + 8192).unwrap();
        assert!(f.members[0].discards.lock().unwrap().is_empty(), "只读分区不碰");
        assert_eq!(*f.members[1].discards.lock().unwrap(), [(0, misc.size)]);
        assert_eq!(*f.members[2].discards.lock().unwrap(), [(0, 8192)]);
        assert!(boot.offset > 0);
        // 打过洞的成员下次 FLUSH 要落盘。
        f.disk.flush().unwrap();
        assert_eq!(f.members[1].flushes.load(Ordering::Relaxed), 1);
        assert_eq!(f.members[2].flushes.load(Ordering::Relaxed), 1);
        assert!(f.disk.discard(f.disk.size() - 512, 1024).is_err(), "越界");
    }

    #[test]
    fn writes_reach_the_right_member_or_fail_cleanly() {
        let f = sample();
        let parts = f.disk.partitions().to_vec();
        let (misc, userdata) = (&parts[1], &parts[2]);
        assert_eq!(misc.offset + misc.size, userdata.offset, "这两个分区应当紧挨着");

        // 分区内部。
        f.disk.write_all_at(userdata.offset + 4096, &[0xabu8; 1024]).unwrap();
        assert_eq!(f.members[2].snapshot()[4096..5120], [0xab; 1024]);

        // 跨过两个可写分区的边界，缓冲区切得很碎。
        let data = noise(8192, 77);
        write_split(&f.disk, userdata.offset - 4096, &data, &[100, 3000, 1, 4000, 2000]).unwrap();
        assert_eq!(f.members[1].snapshot()[MIB - 4096..], data[..4096]);
        assert_eq!(f.members[2].snapshot()[..4096], data[4096..]);
        assert_eq!(read_vec(&f.disk, userdata.offset - 4096, 8192), data);

        // 写只读分区、分区表、空隙：都报错。
        let (boot, table_offsets) = (&parts[0], [0u64, 512, 1024, f.disk.size() - 512]);
        assert!(f.disk.write_all_at(boot.offset, &[0u8; 512]).is_err());
        for offset in table_offsets {
            assert!(f.disk.write_all_at(offset, &[0u8; 512]).is_err(), "偏移 {offset} 是分区表");
        }
        assert!(f.disk.write_all_at(boot.offset + 4096, &[0u8; 512]).is_err(), "boot_a 之后是空隙");
        assert!(f.disk.write_all_at(f.disk.size() - 512, &[0u8; 1024]).is_err(), "越界");

        // 一个请求前半在可写分区、后半在空隙（userdata 之后）：整个请求失败，前半也不能落下去。
        let before = (f.members[2].snapshot(), f.members[2].writes.load(Ordering::Relaxed));
        let tail = userdata.offset + userdata.size - 512;
        assert!(f.disk.write_all_at(tail, &[0x77u8; 1024]).is_err());
        assert_eq!((f.members[2].snapshot(), f.members[2].writes.load(Ordering::Relaxed)), before);

        // 只读成员从头到尾没被写过。
        assert_eq!(f.members[0].writes.load(Ordering::Relaxed) + f.members[3].writes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn flush_only_reaches_members_written_since_last_flush() {
        let f = sample();
        let flushes =
            |f: &Fixture| -> Vec<usize> { f.members.iter().map(|m| m.flushes.load(Ordering::Relaxed)).collect() };
        f.disk.flush().unwrap();
        assert_eq!(flushes(&f), [0, 0, 0, 0, 0], "没写过就不用落盘");
        f.disk.write_all_at(f.disk.partitions()[2].offset, &[1u8; 512]).unwrap();
        f.disk.flush().unwrap();
        assert_eq!(flushes(&f), [0, 0, 1, 0, 0]);
        f.disk.flush().unwrap();
        assert_eq!(flushes(&f), [0, 0, 1, 0, 0]);
        f.disk.write_all_at(f.disk.partitions()[1].offset, &[1u8; 512]).unwrap();
        f.disk.write_all_at(f.disk.partitions()[4].offset, &[1u8; 512]).unwrap();
        f.disk.flush().unwrap();
        assert_eq!(flushes(&f), [0, 1, 1, 0, 1]);
    }

    /// flush 会停住、直到放行的盘：看并发的第二个 flush 会不会抢在第一个完成之前返回。
    struct GatedDisk {
        inner: MemDisk,
        entered: std::sync::mpsc::SyncSender<()>,
        gate: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl Disk for GatedDisk {
        fn size(&self) -> u64 {
            self.inner.size()
        }
        unsafe fn read_at(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()> {
            self.inner.read_at(offset, bufs)
        }
        unsafe fn write_at(&self, offset: u64, bufs: &[IoBuf]) -> io::Result<()> {
            self.inner.write_at(offset, bufs)
        }
        fn flush(&self) -> io::Result<()> {
            let _ = self.entered.send(());
            let _ = self.gate.lock().unwrap().recv();
            self.inner.flush()
        }
    }

    #[test]
    fn a_concurrent_flush_waits_for_the_one_in_progress() {
        use std::sync::mpsc;
        use std::time::Duration;
        let (entered_tx, entered) = mpsc::sync_channel(4);
        let (open, gate) = mpsc::channel();
        let member =
            Arc::new(GatedDisk { inner: MemDisk::new(vec![0u8; MIB], false), entered: entered_tx, gate: Mutex::new(gate) });
        let disk = Arc::new(CompositeDisk::new("gated", vec![Partition::new("userdata", member.clone())]).unwrap());
        disk.write_all_at(disk.partitions()[0].offset, &[1u8; 512]).unwrap();

        let first = std::thread::spawn({
            let disk = disk.clone();
            move || disk.flush().unwrap()
        });
        entered.recv().unwrap();
        // 第一个 flush 停在成员盘里；这时第二个 flush 不能先返回。
        let (done_tx, done) = mpsc::channel();
        let second = std::thread::spawn({
            let disk = disk.clone();
            move || {
                disk.flush().unwrap();
                done_tx.send(()).unwrap();
            }
        });
        assert!(done.recv_timeout(Duration::from_millis(100)).is_err(), "第二个 flush 抢在第一个落盘之前返回了");
        open.send(()).unwrap();
        first.join().unwrap();
        done.recv_timeout(Duration::from_secs(5)).unwrap();
        second.join().unwrap();
        // 第二个排到时写入已经落盘，不用再刷一次。
        assert_eq!(member.inner.flushes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn rejects_bad_layouts() {
        let disk = |len: usize, read_only: bool| -> Arc<dyn Disk> { Arc::new(MemDisk::new(vec![0u8; len], read_only)) };
        let build = |parts: Vec<Partition>| CompositeDisk::new("x", parts);
        assert!(build(vec![Partition::new("a", disk(512, false)), Partition::new("a", disk(512, false))]).is_err());
        assert!(build(vec![Partition::new("", disk(512, false))]).is_err());
        assert!(build(vec![Partition::new("a".repeat(37), disk(512, false))]).is_err());
        assert!(build(vec![Partition::new("a".repeat(36), disk(512, false))]).is_ok());
        assert!(build(vec![Partition::new("empty", disk(0, true))]).is_err());
        assert!(build(vec![Partition::new("odd", disk(1000, false))]).is_err());
        assert!(build(vec![Partition::new("odd", disk(1000, true))]).is_ok());
        let many = |n: usize| (0..n).map(|i| Partition::new(format!("p{i}"), disk(512, true))).collect::<Vec<_>>();
        assert!(build(many(129)).is_err());
        let full = build(many(128)).unwrap();
        assert!(full.read_only(), "成员全部只读时整块盘只读");
        assert_eq!(full.partitions().len(), 128);
        // 没有分区也是一块合法的（空的）GPT 盘。
        let empty = build(Vec::new()).unwrap();
        assert_eq!(empty.size(), MIB as u64);
        parse_gpt(&read_vec(&empty, 0, MIB), 1);
    }
}
