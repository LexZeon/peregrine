#!/bin/sh
# 在 macOS 上构建 guest-probe（Linux arm64 静态程序）：Apple clang 出 ELF 目标文件，
# Rust 工具链自带的 rust-lld 链接。产物提交在仓库里（bench 用 include_bytes! 带上它），
# 改了 probe.c 之后重新跑一遍。
set -eu
cd "$(dirname "$0")"
LLD=$(ls "$(rustc --print sysroot)"/lib/rustlib/*/bin/rust-lld | head -1)
clang -target aarch64-linux-gnu -O2 -ffreestanding -fno-builtin -nostdlib -fno-stack-protector \
    -fno-pic -mgeneral-regs-only -c probe.c -o /tmp/guest-probe.o
"$LLD" -flavor gnu -static -e _start --build-id=none -z noexecstack -o guest-probe /tmp/guest-probe.o
rm -f /tmp/guest-probe.o
ls -l guest-probe
