//! x86 MMIO 指令的最小解码器。
//!
//! x64 上 WHP 的内存访问退出只给出故障的客户机物理地址和指令字节，不像 arm64 那样带解码结果，
//! 访问宽度、方向、目的寄存器都得自己从指令里读出来。这里只认 MOV 一族
//! （Linux 的 `readb/readw/readl/readq`、`writeb/…` 生成的就是它们）：
//!
//! | 指令                          | 操作码          |
//! |-------------------------------|-----------------|
//! | `MOV r/m, r` / `MOV r, r/m`   | 88 89 8A 8B     |
//! | `MOV r/m, imm`                | C6 /0、C7 /0    |
//! | `MOV AL/eAX, moffs` 及反向    | A0 A1 A2 A3     |
//! | `MOVZX` / `MOVSX`             | 0F B6 B7 BE BF  |
//! | `MOVSXD r64, r/m32`           | REX.W 63        |
//!
//! 其它指令（串操作、`AND/OR/TEST [mmio]`、SSE/AVX 的访存形式等）返回 `None`，
//! 由调用方当成无法处理的退出上报，而不是猜一个结果。
//!
//! 故障地址由 hypervisor 给出，所以这里不计算有效地址，只需要把 ModRM / SIB / 位移 / 立即数
//! 的长度数对，得到指令总长，用来推进 RIP。
//!
//! 这是纯逻辑，不依赖任何平台 API，单元测试在任何主机上都能跑。

/// 取指时 CPU 所处的模式。实模式 / 16 位代码段不支持。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CpuMode {
    /// 32 位保护模式（CS.D = 1）。
    Protected32,
    /// 64 位长模式（EFER.LMA = 1 且 CS.L = 1）。
    Long64,
}

/// 一个通用寄存器操作数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Gpr {
    /// 0..=15，顺序是 RAX RCX RDX RBX RSP RBP RSI RDI R8..R15。
    pub index: u8,
    /// 8 位操作数且指的是 AH / CH / DH / BH（位 8..=15）。
    pub high_byte: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MmioOp {
    /// 从内存读 `size` 字节，按 `sign_extend` 扩展到 `dst_size` 字节后写入寄存器。
    Load { reg: Gpr, dst_size: u8, sign_extend: bool },
    /// 把寄存器的低 `size` 字节写入内存。
    Store { reg: Gpr },
    /// 把立即数的低 `size` 字节写入内存。
    StoreImm { value: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MmioInsn {
    /// 指令总长（字节），用来推进 RIP。
    pub len: u8,
    /// 访存宽度：1 / 2 / 4 / 8 字节。
    pub size: u8,
    pub op: MmioOp,
}

/// x86 指令最长 15 字节。
const MAX_INSN_LEN: usize = 15;

/// 解码 `bytes` 开头的一条指令。字节不够、不是受支持的 MOV 形式、或者操作数不是内存时返回 `None`。
pub(crate) fn decode(bytes: &[u8], mode: CpuMode) -> Option<MmioInsn> {
    let bytes = &bytes[..bytes.len().min(MAX_INSN_LEN)];
    let mut pos = 0usize;
    let next = |pos: &mut usize| -> Option<u8> {
        let b = *bytes.get(*pos)?;
        *pos += 1;
        Some(b)
    };

    // 传统前缀。LOCK 和 REP 不会出现在受支持的指令上，直接拒绝。
    let mut opsize_override = false;
    let mut addrsize_override = false;
    let mut byte = next(&mut pos)?;
    loop {
        match byte {
            0x66 => opsize_override = true,
            0x67 => addrsize_override = true,
            // 段超越前缀不影响这里关心的任何东西。
            0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 => {}
            _ => break,
        }
        byte = next(&mut pos)?;
    }

    // REX 只在 64 位模式存在，而且必须紧挨着操作码。
    let mut rex = 0u8;
    if mode == CpuMode::Long64 && byte & 0xf0 == 0x40 {
        rex = byte;
        byte = next(&mut pos)?;
    }
    let rex_w = rex & 0x08 != 0;
    let rex_r = rex & 0x04 != 0;

    let opsize: u8 = if rex_w {
        8
    } else if opsize_override {
        2
    } else {
        4
    };
    // 32 位模式下 0x67 把寻址切成 16 位，ModRM 的编码完全不同，不支持。
    if mode == CpuMode::Protected32 && addrsize_override {
        return None;
    }

    // 8 位寄存器操作数：没有 REX 时编号 4..=7 是 AH CH DH BH，有 REX 时是 SPL BPL SIL DIL。
    let gpr8 = |n: u8| -> Gpr {
        if rex == 0 && (4..=7).contains(&n) {
            Gpr { index: n - 4, high_byte: true }
        } else {
            Gpr { index: n, high_byte: false }
        }
    };
    let gpr = |n: u8| -> Gpr { Gpr { index: n, high_byte: false } };

    // moffs 形式没有 ModRM，操作码后面直接跟一个地址宽度的绝对地址。
    if (0xa0..=0xa3).contains(&byte) {
        let moffs_len = match (mode, addrsize_override) {
            (CpuMode::Long64, false) => 8,
            (CpuMode::Long64, true) => 4,
            (CpuMode::Protected32, _) => 4,
        };
        pos += moffs_len;
        if pos > bytes.len() {
            return None;
        }
        let (size, op) = match byte {
            0xa0 => (1, MmioOp::Load { reg: gpr8(0), dst_size: 1, sign_extend: false }),
            0xa1 => (opsize, MmioOp::Load { reg: gpr(0), dst_size: opsize, sign_extend: false }),
            0xa2 => (1, MmioOp::Store { reg: gpr8(0) }),
            _ => (opsize, MmioOp::Store { reg: gpr(0) }),
        };
        return Some(MmioInsn { len: pos as u8, size, op });
    }

    /// 操作码决定的指令形态，ModRM 解析完之后再填具体寄存器。
    enum Form {
        Store8,
        Store,
        Load8,
        Load,
        StoreImm8,
        StoreImm,
        /// 源操作数宽度、是否符号扩展。
        LoadExtend(u8, bool),
    }
    let form = match byte {
        0x88 => Form::Store8,
        0x89 => Form::Store,
        0x8a => Form::Load8,
        0x8b => Form::Load,
        0xc6 => Form::StoreImm8,
        0xc7 => Form::StoreImm,
        // MOVSXD：只支持带 REX.W 的 r64 <- r/m32 形式。
        0x63 if mode == CpuMode::Long64 && rex_w => Form::LoadExtend(4, true),
        0x0f => match next(&mut pos)? {
            0xb6 => Form::LoadExtend(1, false),
            0xb7 => Form::LoadExtend(2, false),
            0xbe => Form::LoadExtend(1, true),
            0xbf => Form::LoadExtend(2, true),
            _ => return None,
        },
        _ => return None,
    };

    // ModRM、SIB、位移。
    let modrm = next(&mut pos)?;
    let md = modrm >> 6;
    let reg_field = ((modrm >> 3) & 7) | if rex_r { 8 } else { 0 };
    let rm = modrm & 7;
    if md == 3 {
        // 寄存器到寄存器，不可能是 MMIO。
        return None;
    }
    let mut disp_len = match md {
        0 => 0,
        1 => 1,
        _ => 4,
    };
    if rm == 4 {
        let sib = next(&mut pos)?;
        // mod = 00 且 base = 101：没有基址寄存器，后面是 disp32。
        if md == 0 && sib & 7 == 5 {
            disp_len = 4;
        }
    } else if md == 0 && rm == 5 {
        // disp32（64 位模式下是 RIP 相对寻址）。
        disp_len = 4;
    }
    pos += disp_len;
    if pos > bytes.len() {
        return None;
    }

    let (size, op) = match form {
        Form::Store8 => (1, MmioOp::Store { reg: gpr8(reg_field) }),
        Form::Store => (opsize, MmioOp::Store { reg: gpr(reg_field) }),
        Form::Load8 => (1, MmioOp::Load { reg: gpr8(reg_field), dst_size: 1, sign_extend: false }),
        Form::Load => (opsize, MmioOp::Load { reg: gpr(reg_field), dst_size: opsize, sign_extend: false }),
        Form::LoadExtend(src, sign_extend) => {
            (src, MmioOp::Load { reg: gpr(reg_field), dst_size: opsize, sign_extend })
        }
        Form::StoreImm8 | Form::StoreImm => {
            // C6 / C7 只有 /0 是 MOV。
            if (modrm >> 3) & 7 != 0 {
                return None;
            }
            let size = if matches!(form, Form::StoreImm8) { 1 } else { opsize };
            // 64 位操作数的立即数仍然只有 32 位，符号扩展到 64 位。
            let imm_len = (size as usize).min(4);
            let imm = bytes.get(pos..pos + imm_len)?;
            pos += imm_len;
            let mut raw = [0u8; 8];
            raw[..imm_len].copy_from_slice(imm);
            let mut value = u64::from_le_bytes(raw);
            if size == 8 {
                value = value as u32 as i32 as i64 as u64;
            }
            (size, MmioOp::StoreImm { value })
        }
    };
    Some(MmioInsn { len: pos as u8, size, op })
}

/// 把读到的 MMIO 值按指令语义合并进目的寄存器。`old` 是寄存器当前的 64 位值。
///
/// x86 的规则：写 64 位覆盖整个寄存器；写 32 位把高 32 位清零；写 16 位 / 8 位只改对应的位。
pub(crate) fn merge_load(old: u64, value: u64, size: u8, reg: Gpr, dst_size: u8, sign_extend: bool) -> u64 {
    let bits = size as u32 * 8;
    let mut v = if bits >= 64 { value } else { value & ((1u64 << bits) - 1) };
    if sign_extend && bits < 64 {
        let shift = 64 - bits;
        v = ((v << shift) as i64 >> shift) as u64;
    }
    match dst_size {
        8 => v,
        4 => v & 0xffff_ffff,
        2 => (old & !0xffff) | (v & 0xffff),
        _ if reg.high_byte => (old & !0xff00) | ((v & 0xff) << 8),
        _ => (old & !0xff) | (v & 0xff),
    }
}

/// 取出 `Store` 要写进内存的值：寄存器的低 `size` 字节（或 AH 一类的高字节）。
pub(crate) fn store_value(reg_value: u64, size: u8, reg: Gpr) -> u64 {
    let v = if reg.high_byte { reg_value >> 8 } else { reg_value };
    let bits = size as u32 * 8;
    if bits >= 64 {
        v
    } else {
        v & ((1u64 << bits) - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAX: u8 = 0;
    const RCX: u8 = 1;
    const RDX: u8 = 2;
    const RBX: u8 = 3;
    const RSI: u8 = 6;
    const R8: u8 = 8;
    const R9: u8 = 9;

    fn lo(index: u8) -> Gpr {
        Gpr { index, high_byte: false }
    }

    fn d64(bytes: &[u8]) -> Option<MmioInsn> {
        decode(bytes, CpuMode::Long64)
    }

    #[test]
    fn mov_load_32() {
        // mov eax, [rdi]
        let i = d64(&[0x8b, 0x07]).unwrap();
        assert_eq!(i, MmioInsn { len: 2, size: 4, op: MmioOp::Load { reg: lo(RAX), dst_size: 4, sign_extend: false } });
        // mov ecx, [rdi+0x10]
        let i = d64(&[0x8b, 0x4f, 0x10]).unwrap();
        assert_eq!((i.len, i.size), (3, 4));
        assert_eq!(i.op, MmioOp::Load { reg: lo(RCX), dst_size: 4, sign_extend: false });
        // mov edx, [rdi+0x12345678]
        let i = d64(&[0x8b, 0x97, 0x78, 0x56, 0x34, 0x12]).unwrap();
        assert_eq!((i.len, i.size), (6, 4));
        assert_eq!(i.op, MmioOp::Load { reg: lo(RDX), dst_size: 4, sign_extend: false });
    }

    #[test]
    fn mov_load_64_with_rex() {
        // mov rax, [rdi]
        let i = d64(&[0x48, 0x8b, 0x07]).unwrap();
        assert_eq!(i, MmioInsn { len: 3, size: 8, op: MmioOp::Load { reg: lo(RAX), dst_size: 8, sign_extend: false } });
        // mov r9, [r8+8]：REX.W | REX.R | REX.B
        let i = d64(&[0x4d, 0x8b, 0x48, 0x08]).unwrap();
        assert_eq!(i, MmioInsn { len: 4, size: 8, op: MmioOp::Load { reg: lo(R9), dst_size: 8, sign_extend: false } });
    }

    #[test]
    fn mov_store() {
        // mov [rdi], eax
        let i = d64(&[0x89, 0x07]).unwrap();
        assert_eq!(i, MmioInsn { len: 2, size: 4, op: MmioOp::Store { reg: lo(RAX) } });
        // mov [rdi], ax
        let i = d64(&[0x66, 0x89, 0x07]).unwrap();
        assert_eq!(i, MmioInsn { len: 3, size: 2, op: MmioOp::Store { reg: lo(RAX) } });
        // mov [rdi], r8d
        let i = d64(&[0x44, 0x89, 0x07]).unwrap();
        assert_eq!(i, MmioInsn { len: 3, size: 4, op: MmioOp::Store { reg: lo(R8) } });
    }

    #[test]
    fn byte_registers() {
        // mov [rdi], al
        let i = d64(&[0x88, 0x07]).unwrap();
        assert_eq!(i, MmioInsn { len: 2, size: 1, op: MmioOp::Store { reg: lo(RAX) } });
        // mov [rdi], ah：没有 REX 时编号 4 是 AH。
        let i = d64(&[0x88, 0x27]).unwrap();
        assert_eq!(i.op, MmioOp::Store { reg: Gpr { index: RAX, high_byte: true } });
        // mov [rdi], sil：有 REX 时编号 6 是 SIL。
        let i = d64(&[0x40, 0x88, 0x37]).unwrap();
        assert_eq!(i, MmioInsn { len: 3, size: 1, op: MmioOp::Store { reg: lo(RSI) } });
        // mov bh, [rdi]
        let i = d64(&[0x8a, 0x3f]).unwrap();
        assert_eq!(i.op, MmioOp::Load { reg: Gpr { index: RBX, high_byte: true }, dst_size: 1, sign_extend: false });
    }

    #[test]
    fn sib_and_displacement_lengths() {
        // mov eax, [rax+rcx*4]
        assert_eq!(d64(&[0x8b, 0x04, 0x88]).unwrap().len, 3);
        // mov eax, [rax+rcx*4+0x10]
        assert_eq!(d64(&[0x8b, 0x44, 0x88, 0x10]).unwrap().len, 4);
        // mov eax, [rax+rcx*4+0x12345678]
        assert_eq!(d64(&[0x8b, 0x84, 0x88, 0x78, 0x56, 0x34, 0x12]).unwrap().len, 7);
        // mov eax, [rcx*4+0x12345678]：mod=00、base=101，没有基址，带 disp32。
        assert_eq!(d64(&[0x8b, 0x04, 0x8d, 0x78, 0x56, 0x34, 0x12]).unwrap().len, 7);
        // mov eax, [rip+0x12345678]
        assert_eq!(d64(&[0x8b, 0x05, 0x78, 0x56, 0x34, 0x12]).unwrap().len, 6);
        // mov eax, [rbp+0]：mod=01、rm=101 是 rbp+disp8，不是 disp32。
        assert_eq!(d64(&[0x8b, 0x45, 0x00]).unwrap().len, 3);
        // mov eax, [r13+0]：同上，带 REX.B。
        assert_eq!(d64(&[0x41, 0x8b, 0x45, 0x00]).unwrap().len, 4);
    }

    #[test]
    fn store_immediate() {
        // mov byte ptr [rdi], 0x5a
        let i = d64(&[0xc6, 0x07, 0x5a]).unwrap();
        assert_eq!(i, MmioInsn { len: 3, size: 1, op: MmioOp::StoreImm { value: 0x5a } });
        // mov dword ptr [rdi+4], 0x11223344
        let i = d64(&[0xc7, 0x47, 0x04, 0x44, 0x33, 0x22, 0x11]).unwrap();
        assert_eq!(i, MmioInsn { len: 7, size: 4, op: MmioOp::StoreImm { value: 0x1122_3344 } });
        // mov word ptr [rdi], 0x1234
        let i = d64(&[0x66, 0xc7, 0x07, 0x34, 0x12]).unwrap();
        assert_eq!(i, MmioInsn { len: 5, size: 2, op: MmioOp::StoreImm { value: 0x1234 } });
        // mov qword ptr [rdi], -2：立即数 32 位，符号扩展。
        let i = d64(&[0x48, 0xc7, 0x07, 0xfe, 0xff, 0xff, 0xff]).unwrap();
        assert_eq!(i, MmioInsn { len: 7, size: 8, op: MmioOp::StoreImm { value: 0xffff_ffff_ffff_fffe } });
        // C7 /1 不是 MOV。
        assert!(d64(&[0xc7, 0x0f, 0, 0, 0, 0]).is_none());
    }

    #[test]
    fn extending_loads() {
        // movzx eax, byte ptr [rdi]
        let i = d64(&[0x0f, 0xb6, 0x07]).unwrap();
        assert_eq!(i, MmioInsn { len: 3, size: 1, op: MmioOp::Load { reg: lo(RAX), dst_size: 4, sign_extend: false } });
        // movzx eax, word ptr [rdi]
        let i = d64(&[0x0f, 0xb7, 0x07]).unwrap();
        assert_eq!(i, MmioInsn { len: 3, size: 2, op: MmioOp::Load { reg: lo(RAX), dst_size: 4, sign_extend: false } });
        // movsx rax, byte ptr [rdi]
        let i = d64(&[0x48, 0x0f, 0xbe, 0x07]).unwrap();
        assert_eq!(i, MmioInsn { len: 4, size: 1, op: MmioOp::Load { reg: lo(RAX), dst_size: 8, sign_extend: true } });
        // movsx eax, word ptr [rdi]
        let i = d64(&[0x0f, 0xbf, 0x07]).unwrap();
        assert_eq!(i, MmioInsn { len: 3, size: 2, op: MmioOp::Load { reg: lo(RAX), dst_size: 4, sign_extend: true } });
        // movsxd rax, dword ptr [rdi]
        let i = d64(&[0x48, 0x63, 0x07]).unwrap();
        assert_eq!(i, MmioInsn { len: 3, size: 4, op: MmioOp::Load { reg: lo(RAX), dst_size: 8, sign_extend: true } });
        // 不带 REX.W 的 63 不支持。
        assert!(d64(&[0x63, 0x07]).is_none());
    }

    #[test]
    fn moffs_forms() {
        // mov eax, [moffs64]
        let i = d64(&[0xa1, 1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        assert_eq!(i, MmioInsn { len: 9, size: 4, op: MmioOp::Load { reg: lo(RAX), dst_size: 4, sign_extend: false } });
        // mov [moffs64], al
        let i = d64(&[0xa2, 1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        assert_eq!(i, MmioInsn { len: 9, size: 1, op: MmioOp::Store { reg: lo(RAX) } });
        // 32 位模式下 moffs 是 4 字节。
        let i = decode(&[0xa3, 1, 2, 3, 4], CpuMode::Protected32).unwrap();
        assert_eq!(i, MmioInsn { len: 5, size: 4, op: MmioOp::Store { reg: lo(RAX) } });
    }

    #[test]
    fn protected32_has_no_rex() {
        // 32 位模式下 0x48 是 DEC EAX，不是 REX 前缀。
        assert!(decode(&[0x48, 0x8b, 0x07], CpuMode::Protected32).is_none());
        // mov eax, [edi]
        let i = decode(&[0x8b, 0x07], CpuMode::Protected32).unwrap();
        assert_eq!(i, MmioInsn { len: 2, size: 4, op: MmioOp::Load { reg: lo(RAX), dst_size: 4, sign_extend: false } });
        // 16 位寻址不支持。
        assert!(decode(&[0x67, 0x8b, 0x07], CpuMode::Protected32).is_none());
    }

    #[test]
    fn segment_prefix_is_skipped() {
        // mov eax, gs:[rdi]
        let i = d64(&[0x65, 0x8b, 0x07]).unwrap();
        assert_eq!((i.len, i.size), (3, 4));
    }

    #[test]
    fn rejects_unsupported() {
        // 寄存器到寄存器。
        assert!(d64(&[0x89, 0xc8]).is_none());
        // rep movsb
        assert!(d64(&[0xf3, 0xa4]).is_none());
        // lock or dword ptr [rdi], 1
        assert!(d64(&[0xf0, 0x83, 0x0f, 0x01]).is_none());
        // and dword ptr [rdi], eax
        assert!(d64(&[0x21, 0x07]).is_none());
        // 字节不够。
        assert!(d64(&[]).is_none());
        assert!(d64(&[0x8b]).is_none());
        assert!(d64(&[0x8b, 0x87, 0x78, 0x56]).is_none());
        assert!(d64(&[0xc7, 0x07, 0x44, 0x33]).is_none());
    }

    #[test]
    fn merge_load_follows_x86_register_rules() {
        let old = 0x1122_3344_5566_7788u64;
        // 64 位：整个覆盖。
        assert_eq!(merge_load(old, 0xdead_beef_0000_0001, 8, lo(RAX), 8, false), 0xdead_beef_0000_0001);
        // 32 位：高 32 位清零。
        assert_eq!(merge_load(old, 0xffff_ffff_8000_0001, 4, lo(RAX), 4, false), 0x8000_0001);
        // 16 位：只改低 16 位。
        assert_eq!(merge_load(old, 0xabcd, 2, lo(RAX), 2, false), 0x1122_3344_5566_abcd);
        // 8 位低字节 / 高字节。
        assert_eq!(merge_load(old, 0xab, 1, lo(RAX), 1, false), 0x1122_3344_5566_77ab);
        assert_eq!(
            merge_load(old, 0xab, 1, Gpr { index: RAX, high_byte: true }, 1, false),
            0x1122_3344_5566_ab88
        );
        // movzx eax, byte：零扩展到 32 位，高 32 位清零。
        assert_eq!(merge_load(old, 0x1ff, 1, lo(RAX), 4, false), 0xff);
        // movsx eax, byte：符号扩展到 32 位，高 32 位仍然清零。
        assert_eq!(merge_load(old, 0x80, 1, lo(RAX), 4, true), 0xffff_ff80);
        // movsx rax, word
        assert_eq!(merge_load(old, 0x8000, 2, lo(RAX), 8, true), 0xffff_ffff_ffff_8000);
        // movsxd rax, dword
        assert_eq!(merge_load(old, 0x8000_0000, 4, lo(RAX), 8, true), 0xffff_ffff_8000_0000);
    }

    #[test]
    fn store_value_masks_to_access_size() {
        let v = 0x1122_3344_5566_7788u64;
        assert_eq!(store_value(v, 8, lo(RAX)), v);
        assert_eq!(store_value(v, 4, lo(RAX)), 0x5566_7788);
        assert_eq!(store_value(v, 2, lo(RAX)), 0x7788);
        assert_eq!(store_value(v, 1, lo(RAX)), 0x88);
        assert_eq!(store_value(v, 1, Gpr { index: RAX, high_byte: true }), 0x77);
    }
}
