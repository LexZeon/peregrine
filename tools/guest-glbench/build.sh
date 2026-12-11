#!/bin/sh
# 在 macOS 上构建 guest-glbench（安卓 arm64 的动态链接程序），不需要 NDK：
# Apple clang 出目标文件，Rust 工具链自带的 rust-lld 链接，链接用的共享库从正在运行的安卓里拉：
#
#   peregrine pull /system/lib64/libEGL.so libs/      （libGLESv2.so、libc.so 同理）
#   sh build.sh libs
#
# 用法：peregrine push glbench /data/local/tmp/ && peregrine shell /data/local/tmp/glbench [宽 高 秒数]
set -eu
LIBS=$(cd "$1" && pwd)
cd "$(dirname "$0")"
LLD=$(ls "$(rustc --print sysroot)"/lib/rustlib/*/bin/rust-lld | head -1)
OBJ=$(mktemp -t glbench).o
clang -target aarch64-linux-android34 -O2 -fPIE -ffreestanding -nostdlib -fno-stack-protector -c glbench.c -o "$OBJ"
"$LLD" -flavor gnu -pie --dynamic-linker=/system/bin/linker64 -z now -z relro --hash-style=gnu \
    --build-id=none -z noexecstack -e _start -o glbench "$OBJ" \
    "$LIBS/libEGL.so" "$LIBS/libGLESv2.so" "$LIBS/libc.so"
rm -f "$OBJ"
ls -l glbench
