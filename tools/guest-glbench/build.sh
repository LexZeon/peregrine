#!/bin/sh
# 在 macOS 上构建 guest-glbench（安卓 arm64 的动态链接程序），不需要 NDK：
# Apple clang 出目标文件，Rust 工具链自带的 rust-lld 链接，链接用的共享库从正在运行的安卓里拉：
#
#   peregrine pull /system/lib64/libEGL.so libs/libEGL.so      （libGLESv2.so、libc.so、libvulkan.so、libaaudio.so、libm.so 同理）
#   sh build.sh libs
#
# 用法：peregrine push glbench /data/local/tmp/glbench && peregrine shell /data/local/tmp/glbench [宽 高 秒数]
#       ASTC 压缩纹理的测试（glbench astc、vkastc）要的数据和对照程序见 astc/make-astc.sh。
set -eu
LIBS=$(cd "$1" && pwd)
cd "$(dirname "$0")"
LLD=$(ls "$(rustc --print sysroot)"/lib/rustlib/*/bin/rust-lld | head -1)
OBJ=$(mktemp -t glbench).o
clang -target aarch64-linux-android34 -O2 -fPIE -ffreestanding -nostdlib -fno-stack-protector -c glbench.c -o "$OBJ"
"$LLD" -flavor gnu -pie --dynamic-linker=/system/bin/linker64 -z now -z relro --hash-style=gnu \
    --build-id=none -z noexecstack -e _start -o glbench "$OBJ" \
    "$LIBS/libEGL.so" "$LIBS/libGLESv2.so" "$LIBS/libc.so"
ls -l glbench
# vkastc（Vulkan 的 ASTC 测试）要 Vulkan 头文件和 libvulkan.so，有才编。头文件默认用安装脚本下载的 gfxstream 里的。
VK_INCLUDE=${VK_INCLUDE:-$HOME/.peregrine/src-gfxstream/third_party/vulkan/include}
if [ -f "$LIBS/libvulkan.so" ] && [ -f "$VK_INCLUDE/vulkan/vulkan_core.h" ]; then
    clang -target aarch64-linux-android34 -O2 -fPIE -ffreestanding -nostdlib -fno-stack-protector -I"$VK_INCLUDE" \
        -c vkastc.c -o "$OBJ"
    "$LLD" -flavor gnu -pie --dynamic-linker=/system/bin/linker64 -z now -z relro --hash-style=gnu \
        --build-id=none -z noexecstack -e _start -o vkastc "$OBJ" "$LIBS/libvulkan.so" "$LIBS/libc.so"
    ls -l vkastc
    # vkcoherent：「主机可见 + 一致」显存是不是真的一致（见 docs/research/gpu.md「绝区零建模闪黑」）。
    clang -target aarch64-linux-android34 -O2 -fPIE -ffreestanding -nostdlib -fno-stack-protector -I"$VK_INCLUDE" \
        -c vkcoherent.c -o "$OBJ"
    "$LLD" -flavor gnu -pie --dynamic-linker=/system/bin/linker64 -z now -z relro --hash-style=gnu \
        --build-id=none -z noexecstack -e _start -o vkcoherent "$OBJ" "$LIBS/libvulkan.so" "$LIBS/libc.so"
    ls -l vkcoherent
fi
# tone（AAudio 放正弦波，测声音的整条路）要 libaaudio.so 和 libm.so，有才编。
if [ -f "$LIBS/libaaudio.so" ] && [ -f "$LIBS/libm.so" ]; then
    clang -target aarch64-linux-android34 -O2 -fPIE -ffreestanding -nostdlib -fno-stack-protector -c tone.c -o "$OBJ"
    "$LLD" -flavor gnu -pie --dynamic-linker=/system/bin/linker64 -z now -z relro --hash-style=gnu \
        --build-id=none -z noexecstack -e _start -o tone "$OBJ" "$LIBS/libaaudio.so" "$LIBS/libm.so" "$LIBS/libc.so"
    ls -l tone
fi
rm -f "$OBJ"
