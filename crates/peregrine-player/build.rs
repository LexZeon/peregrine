//! Windows 上把软件图标（assets/icon/peregrine.ico）编进 peregrine-player.exe：资源管理器、固定到任务栏时
//! 显示的都是 exe 里的图标。
//!
//! 不用 rc.exe（要装 Windows SDK，从 Mac 交叉检查时也没有）：.res 文件的格式很简单，这里直接写出来交给链接器，
//! MSVC 的 link.exe 和 lld-link 都直接接受 .res 输入。

use std::path::Path;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

fn main() {
    let ico = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/icon/peregrine.ico");
    println!("cargo:rerun-if-changed={}", ico.display());
    let windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if !(windows && msvc) {
        return;
    }
    let bytes = std::fs::read(&ico).expect("读不到 assets/icon/peregrine.ico");
    let res = Path::new(&std::env::var("OUT_DIR").unwrap()).join("peregrine-player.res");
    std::fs::write(&res, icon_res(&bytes)).expect("写不了 .res");
    println!("cargo:rustc-link-arg-bins={}", res.display());
}

/// 一个资源：32 字节的头（类型和名字都用数字），数据按 4 字节对齐。
fn resource(out: &mut Vec<u8>, kind: u16, id: u16, flags: u16, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    out.extend_from_slice(&[0xff, 0xff]);
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&[0xff, 0xff]);
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&0x0409u16.to_le_bytes()); // 语言：en-US，和 rc.exe 默认一样
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

/// .ico 里每张图变成一个 RT_ICON，再加一个列出它们的 RT_GROUP_ICON（编号 1，资源管理器取第一个图标组）。
fn icon_res(ico: &[u8]) -> Vec<u8> {
    let word = |at: usize| u16::from_le_bytes([ico[at], ico[at + 1]]);
    let dword = |at: usize| u32::from_le_bytes(ico[at..at + 4].try_into().unwrap());
    assert!(ico.len() >= 6 && word(0) == 0 && word(2) == 1, "不是 .ico 文件");
    let count = word(4) as usize;

    let mut out = Vec::new();
    // .res 文件以一个空资源开头。
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    out.extend_from_slice(&[0xff, 0xff, 0, 0, 0xff, 0xff, 0, 0]);
    out.extend_from_slice(&[0; 16]);

    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&(count as u16).to_le_bytes());
    for i in 0..count {
        let entry = 6 + 16 * i;
        let (size, offset) = (dword(entry + 8) as usize, dword(entry + 12) as usize);
        let id = (i + 1) as u16;
        resource(&mut out, RT_ICON, id, 0x1010, &ico[offset..offset + size]);
        // ICONDIRENTRY 的前 12 字节（宽、高、颜色数、保留、平面数、位数、大小）原样照抄，最后的文件偏移换成资源编号。
        group.extend_from_slice(&ico[entry..entry + 12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    resource(&mut out, RT_GROUP_ICON, 1, 0x1030, &group);
    out
}
