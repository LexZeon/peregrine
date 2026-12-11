#!/bin/sh
# 给二进制做本机签名（ad-hoc）并带上虚拟化授权。
# macOS 只允许带 com.apple.security.hypervisor 授权的程序创建虚拟机。
# 用法：scripts/macos-sign.sh <二进制>...
set -eu
here=$(cd "$(dirname "$0")" && pwd)
for bin in "$@"; do
    codesign --sign - --force --entitlements "$here/hypervisor.entitlements" "$bin" 2>/dev/null
done
