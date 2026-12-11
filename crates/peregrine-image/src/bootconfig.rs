//! bootconfig：内核命令行放不下、或者只给用户态看的启动参数。
//!
//! 安卓把 `androidboot.*` 这些参数从命令行挪到了 bootconfig 里。它是一段 `键=值` 的文本，
//! 接在 initrd 的最后面，再跟一个尾部让内核能从 initrd 末尾倒着找到它：
//!
//! ```text
//! [vendor ramdisk][通用 ramdisk][bootconfig 文本][长度 u32][校验和 u32]["#BOOTCONFIG\n"]
//! ```
//!
//! 长度和校验和（逐字节求和）都是小端，覆盖的范围是文本部分。内核命令行里还得有
//! `bootconfig` 这个词，内核才会去找它。

use std::collections::HashSet;

use crate::{Error, Result};

/// 尾部最后的 12 字节。
pub const MAGIC: &[u8; 12] = b"#BOOTCONFIG\n";
/// 尾部总长：长度、校验和、魔数。
pub const TRAILER_LEN: usize = 4 + 4 + MAGIC.len();
/// 文本的长度上限。内核要求长度严格小于 `XBC_DATA_MAX`（32767）。
pub const MAX_SIZE: usize = 32766;
/// 节点数上限（键里每个词、每个值各算一个节点）。新内核放宽到了 8192，这里按老的算。
pub const MAX_NODES: usize = 1024;

fn error(msg: impl Into<String>) -> Error {
    Error::BootConfig(msg.into())
}

/// 一组有序的 `键=值`。同一个键只出现一次——内核遇到重复定义的键会拒绝整份 bootconfig，
/// 所以往镜像自带的那份里追加参数时必须是「合并」而不是「拼接」。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootConfig {
    entries: Vec<(String, String)>,
}

impl BootConfig {
    pub fn new() -> BootConfig {
        BootConfig::default()
    }

    /// 解析一段 bootconfig 文本。只认 AOSP 构建系统生成的那种平铺写法：每行一个
    /// `键 = 值`，值可以带引号、可以是逗号分隔的数组，`#` 开头的是注释。花括号嵌套、
    /// `+=`、`:=` 这些写法不支持，遇到就报错，而不是猜着处理。
    pub fn parse(text: &str) -> Result<BootConfig> {
        let mut config = BootConfig::new();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim_matches(|c: char| c.is_whitespace() || c == '\0');
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let unsupported = || error(format!("第 {} 行的写法不支持：{line}", index + 1));
            let (key, value) = line.split_once('=').ok_or_else(unsupported)?;
            let key = key.trim_end();
            if !valid_key(key) {
                return Err(unsupported());
            }
            let elements = split_array(value).ok_or_else(unsupported)?;
            if config.get(key).is_some() {
                return Err(error(format!("键 {key} 重复定义")));
            }
            config.entries.push((key.to_owned(), elements.join(",")));
        }
        Ok(config)
    }

    /// 设置一个键：已有就替换它的值（位置不变），没有就加到末尾。
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut BootConfig {
        let (key, value) = (key.into(), value.into());
        match self.entries.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = value,
            None => self.entries.push((key, value)),
        }
        self
    }

    pub fn remove(&mut self, key: &str) -> Option<String> {
        let index = self.entries.iter().position(|(k, _)| k == key)?;
        Some(self.entries.remove(index).1)
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 生成文本，每行一个 `键=值`。同时检查键和值能不能照原样表达，以及内核的两个上限。
    pub fn render(&self) -> Result<String> {
        let mut text = String::new();
        for (key, value) in &self.entries {
            if !valid_key(key) {
                return Err(error(format!("键 {key:?} 不合法（只能由字母、数字、- 和 _ 组成，用 . 分层）")));
            }
            text.push_str(key);
            text.push('=');
            // 逗号在 bootconfig 里分隔数组元素，安卓读回来时又会用逗号把它们接上，
            // 所以含逗号的值照数组写出去，每个元素各自决定要不要引号。
            for (i, element) in value.split(',').enumerate() {
                if i > 0 {
                    text.push(',');
                }
                text.push_str(&quote(element).ok_or_else(|| error(format!("键 {key} 的值 {value:?} 没法写进 bootconfig")))?);
            }
            text.push('\n');
        }
        if text.len() > MAX_SIZE {
            return Err(error(format!("文本有 {} 字节，超过上限 {MAX_SIZE}", text.len())));
        }
        let nodes = self.node_count();
        if nodes > MAX_NODES {
            return Err(error(format!("共 {nodes} 个节点，超过上限 {MAX_NODES}")));
        }
        Ok(text)
    }

    /// 内核把 bootconfig 存成一棵树：键按 `.` 拆成的每个词是一个节点（公共前缀共用），
    /// 每个值（数组的每个元素）也是一个节点。
    fn node_count(&self) -> usize {
        let mut words: HashSet<&str> = HashSet::new();
        let mut values = 0;
        for (key, value) in &self.entries {
            words.extend(key.match_indices('.').map(|(at, _)| &key[..at]));
            words.insert(key);
            values += value.split(',').count();
        }
        words.len() + values
    }
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.split('.').all(|word| {
            !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

/// 把一个值写成 bootconfig 认的形式：没有特殊字符就原样写，否则加引号。
/// bootconfig 的引号里不能转义，所以同时含有两种引号、或者含控制字符的值无法表达。
fn quote(value: &str) -> Option<String> {
    if value.chars().any(|c| c.is_control()) {
        return None;
    }
    let plain = !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.:/@+=%".contains(&b));
    if plain {
        Some(value.to_owned())
    } else if !value.contains('"') {
        Some(format!("\"{value}\""))
    } else if !value.contains('\'') {
        Some(format!("'{value}'"))
    } else {
        None
    }
}

/// 把 `=` 右边拆成数组元素并去掉引号。遇到不支持的写法（没闭合的引号、行内注释、
/// 分号、花括号）返回 `None`。
fn split_array(value: &str) -> Option<Vec<String>> {
    let mut elements = Vec::new();
    let mut rest = value.trim();
    loop {
        let (element, after) = match rest.chars().next() {
            Some(q @ ('"' | '\'')) => {
                let close = rest[1..].find(q)? + 1;
                (&rest[1..close], rest[close + 1..].trim_start())
            }
            _ => {
                let end = rest.find(',').unwrap_or(rest.len());
                let element = rest[..end].trim_end();
                if element.contains(['"', '\'', '#', ';', '{', '}']) {
                    return None;
                }
                (element, &rest[end..])
            }
        };
        elements.push(element.to_owned());
        match after.strip_prefix(',') {
            Some(next) => rest = next.trim_start(),
            None if after.is_empty() => return Some(elements),
            None => return None,
        }
    }
}

/// bootconfig 的校验和：所有字节之和。
pub fn checksum(data: &[u8]) -> u32 {
    data.iter().fold(0u32, |sum, &b| sum.wrapping_add(b as u32))
}

/// 在 `out` 后面接上 bootconfig 文本和尾部。
///
/// 文本和尾部之间不加对齐填充，和 AOSP 引导程序用的 libxbc 一致；内核两种都认。
pub fn append_with_trailer(out: &mut Vec<u8>, text: &[u8]) -> Result<()> {
    if text.is_empty() {
        return Err(error("文本是空的（内核会把长度为 0 的 bootconfig 当成错误）"));
    }
    if text.len() > MAX_SIZE {
        return Err(error(format!("文本有 {} 字节，超过上限 {MAX_SIZE}", text.len())));
    }
    out.reserve(text.len() + TRAILER_LEN);
    out.extend_from_slice(text);
    out.extend_from_slice(&(text.len() as u32).to_le_bytes());
    out.extend_from_slice(&checksum(text).to_le_bytes());
    out.extend_from_slice(MAGIC);
    Ok(())
}

/// 拼出最终交给内核的 initrd：`vendor ramdisk ‖ 通用 ramdisk ‖ bootconfig 文本 ‖ 尾部`。
///
/// 两个 ramdisk 之间不能有填充：内核解完第一个压缩流之后，紧接着就得是下一个流的魔数。
pub fn build_initrd(vendor_ramdisk: &[u8], generic_ramdisk: &[u8], bootconfig: &str) -> Result<Vec<u8>> {
    let mut initrd =
        Vec::with_capacity(vendor_ramdisk.len() + generic_ramdisk.len() + bootconfig.len() + TRAILER_LEN);
    initrd.extend_from_slice(vendor_ramdisk);
    initrd.extend_from_slice(generic_ramdisk);
    append_with_trailer(&mut initrd, bootconfig.as_bytes())?;
    Ok(initrd)
}

/// 像内核那样从 initrd 的末尾把 bootconfig 找出来（`init/main.c` 的
/// `get_boot_config_from_initrd`）：认魔数，按长度往回数，核对校验和。
/// 返回文本部分。用来在把 initrd 交给客户机之前自检。
pub fn find_in_initrd(initrd: &[u8]) -> Result<&[u8]> {
    // 引导程序可能把 initrd 的长度补齐到 4 字节，所以内核会容忍魔数后面有至多 3 个字节。
    let magic_end = (0..4)
        .filter_map(|pad| initrd.len().checked_sub(pad))
        .find(|&end| end >= MAGIC.len() && &initrd[end - MAGIC.len()..end] == MAGIC)
        .ok_or_else(|| error("initrd 末尾没有 #BOOTCONFIG 魔数"))?;
    let trailer = magic_end.checked_sub(TRAILER_LEN).ok_or_else(|| error("尾部不完整"))?;
    let size = u32::from_le_bytes(initrd[trailer..trailer + 4].try_into().unwrap()) as usize;
    let sum = u32::from_le_bytes(initrd[trailer + 4..trailer + 8].try_into().unwrap());
    let start = trailer
        .checked_sub(size)
        .ok_or_else(|| error(format!("尾部记录的长度 {size} 比整个 initrd 还大")))?;
    if size == 0 || size > MAX_SIZE {
        return Err(error(format!("尾部记录的长度 {size} 不在内核接受的范围内")));
    }
    let text = &initrd[start..trailer];
    if checksum(text) != sum {
        return Err(error(format!("校验和不对：尾部记录的是 {sum:#x}，实际是 {:#x}", checksum(text))));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_plain_and_quoted_values() {
        let mut config = BootConfig::new();
        config
            .set("androidboot.slot_suffix", "_a")
            .set("androidboot.boot_devices", "pci0000:00/0000:00:07.0,pci0000:00/0000:00:08.0")
            .set("androidboot.fstab_suffix", "cf.f2fs.hctr2")
            .set("kernel.note", "two words")
            .set("kernel.quote", "say \"hi\"")
            .set("kernel.empty", "")
            .set("kernel.list", "a b,c");
        assert_eq!(
            config.render().unwrap(),
            "androidboot.slot_suffix=_a\n\
             androidboot.boot_devices=pci0000:00/0000:00:07.0,pci0000:00/0000:00:08.0\n\
             androidboot.fstab_suffix=cf.f2fs.hctr2\n\
             kernel.note=\"two words\"\n\
             kernel.quote='say \"hi\"'\n\
             kernel.empty=\"\"\n\
             kernel.list=\"a b\",c\n"
        );
        // 写出去的文本再读回来，得到同一组键值。
        assert_eq!(BootConfig::parse(&config.render().unwrap()).unwrap(), config);
    }

    #[test]
    fn set_replaces_in_place_and_remove_deletes() {
        let mut config = BootConfig::new();
        config.set("a", "1").set("b", "2").set("c", "3");
        config.set("b", "two");
        assert_eq!(config.render().unwrap(), "a=1\nb=two\nc=3\n");
        assert_eq!(config.remove("a").as_deref(), Some("1"));
        assert_eq!(config.remove("a"), None);
        assert_eq!((config.get("b"), config.get("a"), config.len()), (Some("two"), None, 2));
        assert_eq!(config.iter().collect::<Vec<_>>(), [("b", "two"), ("c", "3")]);
    }

    #[test]
    fn parses_the_flat_syntax_aosp_generates() {
        let text = "androidboot.hardware=cutf_cvm\n\
                    kernel.vmw_vsock_virtio_transport_common.virtio_transport_max_vsock_pkt_buf_size=16384\n";
        let config = BootConfig::parse(text).unwrap();
        assert_eq!(config.get("androidboot.hardware"), Some("cutf_cvm"));
        assert_eq!(config.len(), 2);
        assert_eq!(config.render().unwrap(), text);

        let config = BootConfig::parse("# 注释\n\n  a.b = \"x y\" , 'z' ,w  \r\nc =\nd = \"\"\n\0\0").unwrap();
        assert_eq!(config.iter().collect::<Vec<_>>(), [("a.b", "x y,z,w"), ("c", ""), ("d", "")]);

        let rejected = [
            "a {\n b = 1\n}\n",
            "a += 1\n",
            "a := 1\n",
            "a = 1; b = 2\n",
            "just-a-key\n",
            "a = \"open\n",
            "a = 1 # c\n",
            "a=1\na=2\n",
        ];
        for bad in rejected {
            assert!(BootConfig::parse(bad).is_err(), "{bad:?} 应当被拒绝");
        }
    }

    #[test]
    fn render_rejects_what_the_kernel_would() {
        let render = |key: &str, value: &str| BootConfig::new().set(key, value).render();
        assert!(render("androidboot.x", "ok").is_ok());
        for key in ["", "a..b", ".a", "a b", "a=b", "键"] {
            assert!(render(key, "v").is_err(), "键 {key:?} 应当被拒绝");
        }
        assert!(render("a", "line\nbreak").is_err());
        assert!(render("a", "both \" and '").is_err());

        // 长度上限。
        let mut big = BootConfig::new();
        big.set("k", "x".repeat(MAX_SIZE - 3));
        assert_eq!(big.render().unwrap().len(), MAX_SIZE);
        big.set("k", "x".repeat(MAX_SIZE - 2));
        assert!(big.render().is_err());

        // 节点上限：公共前缀只算一次，所以 a.k0..a.k510 是 1 + 511 个词加 511 个值。
        let mut many = BootConfig::new();
        for i in 0..511 {
            many.set(format!("a.k{i}"), "1");
        }
        assert_eq!(many.node_count(), 1023);
        assert!(many.render().is_ok());
        many.set("b", "1,2");
        assert_eq!(many.node_count(), 1026);
        assert!(many.render().is_err());
    }

    #[test]
    fn trailer_has_the_documented_layout() {
        let text = b"androidboot.hardware=cutf_cvm\n";
        let mut out = b"RAMDISK".to_vec();
        append_with_trailer(&mut out, text).unwrap();
        let mut expect = b"RAMDISK".to_vec();
        expect.extend_from_slice(text);
        expect.extend_from_slice(&30u32.to_le_bytes());
        // 30 个字节加起来是 2991（用别的工具另算的），小端即 af 0b 00 00。
        assert_eq!(checksum(text), 2991);
        expect.extend_from_slice(&[0xaf, 0x0b, 0x00, 0x00]);
        expect.extend_from_slice(b"#BOOTCONFIG\n");
        assert_eq!(out, expect);
        assert_eq!(out.len(), 7 + 30 + TRAILER_LEN);

        assert!(append_with_trailer(&mut Vec::new(), b"").is_err());
        assert!(append_with_trailer(&mut Vec::new(), &vec![b'x'; MAX_SIZE + 1]).is_err());
        assert!(append_with_trailer(&mut Vec::new(), &vec![b'x'; MAX_SIZE]).is_ok());
    }

    #[test]
    fn initrd_is_vendor_then_generic_then_bootconfig() {
        let vendor = b"\x02\x21\x4c\x18VENDOR".as_slice();
        let generic = b"\x02\x21\x4c\x18GENERIC".as_slice();
        let text = "a=1\nb=2\n";
        let initrd = build_initrd(vendor, generic, text).unwrap();
        assert!(initrd.starts_with(vendor));
        assert_eq!(&initrd[vendor.len()..vendor.len() + generic.len()], generic, "两个 ramdisk 之间没有填充");
        assert_eq!(initrd.len(), vendor.len() + generic.len() + text.len() + TRAILER_LEN);
        assert_eq!(find_in_initrd(&initrd).unwrap(), text.as_bytes());

        // 内核容忍魔数后面有至多 3 个填充字节。
        let mut padded = initrd.clone();
        padded.extend_from_slice(&[0, 0, 0]);
        assert_eq!(find_in_initrd(&padded).unwrap(), text.as_bytes());
        padded.push(0);
        assert!(find_in_initrd(&padded).is_err());

        // 文本被改动、长度被改动，都能发现。
        let mut corrupt = initrd.clone();
        corrupt[vendor.len() + generic.len()] ^= 1;
        assert!(find_in_initrd(&corrupt).is_err());
        let mut wrong_size = initrd.clone();
        let at = initrd.len() - TRAILER_LEN;
        wrong_size[at..at + 4].copy_from_slice(&7u32.to_le_bytes());
        assert!(find_in_initrd(&wrong_size).is_err());
        wrong_size[at..at + 4].copy_from_slice(&1_000_000u32.to_le_bytes());
        assert!(find_in_initrd(&wrong_size).is_err());
        assert!(find_in_initrd(b"no trailer here").is_err());
        assert!(find_in_initrd(MAGIC).is_err());
    }
}
