#!/bin/sh
# cargo 的运行器：先给刚编译出来的二进制签名，再执行它。
# 这样 `cargo run` 和 `cargo test` 出来的程序都能直接创建虚拟机。
set -eu
here=$(cd "$(dirname "$0")" && pwd)
"$here/macos-sign.sh" "$1"
exec "$@"
