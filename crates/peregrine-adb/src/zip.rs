//! 读 zip 包：分包的安装包（.xapk、.apks、.apkm）都是 zip。
//!
//! 只做装包要用的：列出里面的文件、按需读出其中一个。支持「存储」和 deflate 两种压缩、ZIP64（带 OBB 数据包的
//! 游戏常常超过 4 GiB），读的时候核对 CRC；不支持加密和分卷。为这点功能引入 zip 库不划算（它连带十几个依赖）。

use std::io::{self, Read, Seek, SeekFrom};

use flate2::read::DeflateDecoder;

const EOCD: u32 = 0x0605_4b50;
const ZIP64_LOCATOR: u32 = 0x0706_4b50;
const ZIP64_EOCD: u32 = 0x0606_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const LOCAL: u32 = 0x0403_4b50;
/// 目录区最多读这么大（几十万个文件也够），防止坏文件让我们分配巨量内存。
const MAX_DIRECTORY: u64 = 64 << 20;

/// 包里的一个文件。
#[derive(Clone, Debug)]
pub struct Entry {
    /// 包里的路径，用 `/` 分隔。
    pub name: String,
    /// 解压后的字节数。
    pub size: u64,
    compressed: u64,
    method: u16,
    crc: u32,
    header_offset: u64,
    encrypted: bool,
}

impl Entry {
    pub fn encrypted(&self) -> bool {
        self.encrypted
    }
}

pub struct Archive<R> {
    source: R,
    len: u64,
    entries: Vec<Entry>,
}

fn bad(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

impl<R: Read + Seek> Archive<R> {
    /// 读出目录。不是 zip、或者是分卷 / 坏掉的 zip 时报 `InvalidData`。
    pub fn open(mut source: R) -> io::Result<Archive<R>> {
        let len = source.seek(SeekFrom::End(0))?;
        // 目录结束记录在最后，后面最多跟 65535 字节的注释。
        let tail_len = len.min(22 + 0xFFFF);
        source.seek(SeekFrom::Start(len - tail_len))?;
        let mut tail = vec![0; tail_len as usize];
        source.read_exact(&mut tail)?;
        let at = (0..tail.len().saturating_sub(21))
            .rev()
            .find(|&i| u32_at(&tail, i) == EOCD)
            .ok_or_else(|| bad("不是 zip 文件"))?;
        let eocd = &tail[at..];
        if u16_at(eocd, 4) != 0 || u16_at(eocd, 6) != 0 {
            return Err(bad("不支持分卷的 zip"));
        }
        let mut count = u64::from(u16_at(eocd, 10));
        let mut dir_size = u64::from(u32_at(eocd, 12));
        let mut dir_offset = u64::from(u32_at(eocd, 16));
        let eocd_offset = len - tail_len + at as u64;
        if count == 0xFFFF || dir_size == 0xFFFF_FFFF || dir_offset == 0xFFFF_FFFF {
            // ZIP64：结束记录前面紧挨着一个定位记录，指向 64 位的结束记录。
            let locator_offset = eocd_offset.checked_sub(20).ok_or_else(|| bad("ZIP64 定位记录缺失"))?;
            let mut locator = [0u8; 20];
            source.seek(SeekFrom::Start(locator_offset))?;
            source.read_exact(&mut locator)?;
            if u32_at(&locator, 0) != ZIP64_LOCATOR {
                return Err(bad("ZIP64 定位记录缺失"));
            }
            let mut record = [0u8; 56];
            source.seek(SeekFrom::Start(u64_at(&locator, 8)))?;
            source.read_exact(&mut record)?;
            if u32_at(&record, 0) != ZIP64_EOCD {
                return Err(bad("ZIP64 目录结束记录不对"));
            }
            count = u64_at(&record, 32);
            dir_size = u64_at(&record, 40);
            dir_offset = u64_at(&record, 48);
        }
        if dir_size > MAX_DIRECTORY || dir_offset.checked_add(dir_size).is_none_or(|end| end > len) {
            return Err(bad("目录区的位置不对，文件可能不完整"));
        }
        source.seek(SeekFrom::Start(dir_offset))?;
        let mut dir = vec![0; dir_size as usize];
        source.read_exact(&mut dir)?;
        let entries = parse_directory(&dir, count)?;
        Ok(Archive { source, len, entries })
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// 读出第 `index` 个文件（解压后的内容）。读完最后一个字节时核对 CRC，不对就报错。
    pub fn reader(&mut self, index: usize) -> io::Result<EntryReader<'_>> {
        let entry = self.entries.get(index).ok_or_else(|| bad("没有这个文件"))?.clone();
        if entry.encrypted {
            return Err(bad(format!("{} 加了密", entry.name)));
        }
        let mut local = [0u8; 30];
        self.source.seek(SeekFrom::Start(entry.header_offset))?;
        self.source.read_exact(&mut local)?;
        if u32_at(&local, 0) != LOCAL {
            return Err(bad(format!("{} 的位置不对，文件可能不完整", entry.name)));
        }
        let data = entry.header_offset + 30 + u64::from(u16_at(&local, 26)) + u64::from(u16_at(&local, 28));
        if data.checked_add(entry.compressed).is_none_or(|end| end > self.len) {
            return Err(bad(format!("{} 超出了文件末尾，文件可能不完整", entry.name)));
        }
        self.source.seek(SeekFrom::Start(data))?;
        let raw = (&mut self.source as &mut dyn Read).take(entry.compressed);
        let inner: Box<dyn Read + '_> = match entry.method {
            0 if entry.compressed == entry.size => Box::new(raw),
            0 => return Err(bad(format!("{} 的大小前后不一致", entry.name))),
            8 => Box::new(DeflateDecoder::new(raw)),
            other => return Err(bad(format!("{} 用了不支持的压缩方式 {other}", entry.name))),
        };
        Ok(EntryReader { inner, left: entry.size, crc: entry.crc, hasher: crc32fast::Hasher::new(), name: entry.name })
    }
}

fn parse_directory(dir: &[u8], count: u64) -> io::Result<Vec<Entry>> {
    // 每条目录记录至少 46 字节，条数不可能比这更多。
    if count > dir.len() as u64 / 46 {
        return Err(bad("目录区的条数不对"));
    }
    let mut entries = Vec::with_capacity(count as usize);
    let mut p = 0;
    for _ in 0..count {
        if dir.len() < p + 46 || u32_at(dir, p) != CENTRAL {
            return Err(bad("目录区坏了"));
        }
        let flags = u16_at(dir, p + 8);
        let method = u16_at(dir, p + 10);
        let crc = u32_at(dir, p + 16);
        let mut compressed = u64::from(u32_at(dir, p + 20));
        let mut size = u64::from(u32_at(dir, p + 24));
        let (name_len, extra_len, comment_len) =
            (usize::from(u16_at(dir, p + 28)), usize::from(u16_at(dir, p + 30)), usize::from(u16_at(dir, p + 32)));
        let mut header_offset = u64::from(u32_at(dir, p + 42));
        let end = p + 46 + name_len + extra_len + comment_len;
        if dir.len() < end {
            return Err(bad("目录区坏了"));
        }
        let name = &dir[p + 46..p + 46 + name_len];
        let mut extra = &dir[p + 46 + name_len..p + 46 + name_len + extra_len];
        // ZIP64 扩展字段：只放那些 32 位里写着 0xFFFFFFFF 的值，按解压后大小、压缩后大小、本地头位置的顺序。
        while extra.len() >= 4 {
            let (id, len) = (u16_at(extra, 0), usize::from(u16_at(extra, 2)));
            let body = extra.get(4..4 + len).ok_or_else(|| bad("目录区的扩展字段坏了"))?;
            if id == 1 {
                let mut fields = body.as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c));
                for value in [&mut size, &mut compressed, &mut header_offset] {
                    if *value == 0xFFFF_FFFF {
                        *value = fields.next().ok_or_else(|| bad("ZIP64 扩展字段太短"))?;
                    }
                }
            }
            extra = &extra[4 + len..];
        }
        entries.push(Entry {
            // 有的 Windows 压缩工具用反斜杠分隔目录。
            name: String::from_utf8_lossy(name).replace('\\', "/"),
            size,
            compressed,
            method,
            crc,
            header_offset,
            encrypted: flags & 1 != 0,
        });
        p = end;
    }
    Ok(entries)
}

/// 见 [`Archive::reader`]。
pub struct EntryReader<'a> {
    inner: Box<dyn Read + 'a>,
    left: u64,
    crc: u32,
    hasher: crc32fast::Hasher,
    name: String,
}

impl Read for EntryReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        let want = buf.len().min(self.left.min(usize::MAX as u64) as usize);
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("{} 比目录里写的短", self.name)));
        }
        self.hasher.update(&buf[..n]);
        self.left -= n as u64;
        // 在交出最后一块之前核对：读的一方拿够字节数就不会再来读，等到读出 0 再查就晚了。
        if self.left == 0 && self.hasher.clone().finalize() != self.crc {
            return Err(bad(format!("{} 的校验和不对，文件损坏了", self.name)));
        }
        Ok(n)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::{Cursor, Write};

    use super::*;

    pub(crate) enum Method {
        Stored,
        Deflate,
    }

    /// 测试用：写一个 zip。`zip64` 时每个文件都用 ZIP64 扩展字段记大小和位置，目录也用 ZIP64 的结束记录。
    pub(crate) fn build(files: &[(&str, &[u8], Method)], zip64: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data, method) in files {
            let (code, body) = match method {
                Method::Stored => (0u16, data.to_vec()),
                Method::Deflate => {
                    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                    enc.write_all(data).unwrap();
                    (8, enc.finish().unwrap())
                }
            };
            let crc = crc32fast::hash(data);
            let offset = out.len() as u64;
            out.extend(LOCAL.to_le_bytes());
            out.extend([20, 0, 0, 0]);
            out.extend(code.to_le_bytes());
            out.extend([0; 4]);
            out.extend(crc.to_le_bytes());
            out.extend((body.len() as u32).to_le_bytes());
            out.extend((data.len() as u32).to_le_bytes());
            out.extend((name.len() as u16).to_le_bytes());
            out.extend(0u16.to_le_bytes());
            out.extend(name.as_bytes());
            out.extend(&body);

            let mut extra = Vec::new();
            if zip64 {
                extra.extend(1u16.to_le_bytes());
                extra.extend(24u16.to_le_bytes());
                extra.extend((data.len() as u64).to_le_bytes());
                extra.extend((body.len() as u64).to_le_bytes());
                extra.extend(offset.to_le_bytes());
            }
            let small = |v: u64| if zip64 { 0xFFFF_FFFFu32 } else { v as u32 };
            central.extend(CENTRAL.to_le_bytes());
            central.extend([20, 0, 20, 0, 0, 0]);
            central.extend(code.to_le_bytes());
            central.extend([0; 4]);
            central.extend(crc.to_le_bytes());
            central.extend(small(body.len() as u64).to_le_bytes());
            central.extend(small(data.len() as u64).to_le_bytes());
            central.extend((name.len() as u16).to_le_bytes());
            central.extend((extra.len() as u16).to_le_bytes());
            central.extend([0; 10]); // 注释长度、起始分卷、内部属性、外部属性
            central.extend(small(offset).to_le_bytes());
            central.extend(name.as_bytes());
            central.extend(&extra);
        }
        let dir_offset = out.len() as u64;
        out.extend(&central);
        if zip64 {
            let record = out.len() as u64;
            out.extend(ZIP64_EOCD.to_le_bytes());
            out.extend(44u64.to_le_bytes());
            out.extend([45, 0, 45, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            out.extend((files.len() as u64).to_le_bytes());
            out.extend((files.len() as u64).to_le_bytes());
            out.extend((central.len() as u64).to_le_bytes());
            out.extend(dir_offset.to_le_bytes());
            out.extend(ZIP64_LOCATOR.to_le_bytes());
            out.extend(0u32.to_le_bytes());
            out.extend(record.to_le_bytes());
            out.extend(1u32.to_le_bytes());
        }
        out.extend(EOCD.to_le_bytes());
        out.extend([0; 4]);
        let count = if zip64 { 0xFFFF } else { files.len() as u16 };
        out.extend(count.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend((if zip64 { 0xFFFF_FFFF } else { central.len() as u32 }).to_le_bytes());
        out.extend((if zip64 { 0xFFFF_FFFF } else { dir_offset as u32 }).to_le_bytes());
        out.extend(3u16.to_le_bytes());
        out.extend(b"hi!");
        out
    }

    fn read_all(archive: &mut Archive<Cursor<Vec<u8>>>, index: usize) -> io::Result<Vec<u8>> {
        let mut data = Vec::new();
        archive.reader(index)?.read_to_end(&mut data)?;
        Ok(data)
    }

    #[test]
    fn stored_and_deflated_files_read_back() {
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        for zip64 in [false, true] {
            let bytes = build(
                &[("base.apk", &big, Method::Stored), ("dir\\config.en.apk", b"hello hello hello", Method::Deflate)],
                zip64,
            );
            let mut archive = Archive::open(Cursor::new(bytes)).unwrap();
            let names: Vec<_> = archive.entries().iter().map(|e| (e.name.clone(), e.size)).collect();
            assert_eq!(names, [("base.apk".to_string(), 300_000), ("dir/config.en.apk".to_string(), 17)]);
            assert_eq!(read_all(&mut archive, 1).unwrap(), b"hello hello hello");
            assert_eq!(read_all(&mut archive, 0).unwrap(), big);
        }
    }

    #[test]
    fn corruption_is_reported_before_the_last_byte_is_handed_out() {
        let mut bytes = build(&[("a.obb", b"0123456789", Method::Stored)], false);
        bytes[30 + 5 + 9] ^= 1; // 改坏数据的最后一个字节
        let mut archive = Archive::open(Cursor::new(bytes)).unwrap();
        let mut reader = archive.reader(0).unwrap();
        let mut buf = [0u8; 10];
        let err = reader.read(&mut buf).unwrap_err();
        assert!(err.to_string().contains("校验和不对"), "{err}");
    }

    #[test]
    fn not_a_zip_and_truncated_files_are_rejected() {
        assert!(Archive::open(Cursor::new(b"PK nothing here".to_vec())).is_err());
        let bytes = build(&[("a.apk", b"data", Method::Stored)], false);
        // 去掉开头：目录指向的位置对不上了。
        let shifted = bytes[10..].to_vec();
        let opened = Archive::open(Cursor::new(shifted));
        assert!(opened.is_err() || opened.unwrap().reader(0).is_err());
    }

    #[test]
    fn encrypted_entries_are_refused() {
        let mut bytes = build(&[("base.apk", b"secret", Method::Stored)], false);
        let central = bytes.windows(4).position(|w| w == CENTRAL.to_le_bytes()).unwrap();
        bytes[central + 8] |= 1;
        let mut archive = Archive::open(Cursor::new(bytes)).unwrap();
        assert!(archive.reader(0).err().unwrap().to_string().contains("加了密"));
    }
}
