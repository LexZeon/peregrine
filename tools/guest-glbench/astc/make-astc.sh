#!/bin/sh
# 生成 ASTC 测试数据，给 `glbench astc` 和 `vkastc` 用（只在 Apple Silicon 的 Mac 上试过）：
# 用安装脚本下载的 gfxstream 里自带的 astc-encoder 源码编出 astcenc，生成两张测试图（gen.c），
# 编成 4×4、6×6、8×8、12×12 和 sRGB 4×4，再用 astcenc 自己解出来当标准答案（ref-*.ktx）。
#
#   sh make-astc.sh <输出目录>
#   把 <输出目录>/data/*.astc 推到安卓的同一个目录（比如 /data/local/tmp/astc/），在那里跑
#   `glbench astc <目录>` 或 `vkastc <目录>`，把它写出的 *.out 拉回 <读回目录>，然后
#   <输出目录>/check <输出目录> <读回目录>          （glbench 的）
#   <输出目录>/check <输出目录> <读回目录> vk       （vkastc 的）
set -eu
OUT=$(mkdir -p "$1" && cd "$1" && pwd)
HERE=$(cd "$(dirname "$0")" && pwd)
SRC=${ASTCENC_SRC:-$HOME/.peregrine/src-gfxstream/third_party/astc-encoder/Source}
mkdir -p "$OUT/astcenc" "$OUT/data"
printf '#define VERSION_STRING "gfxstream"\n#define YEAR_STRING ""\n' > "$OUT/astcenc/astcenccli_version.h"
clang++ -std=c++17 -O2 -DASTCENC_NEON=1 -DASTCENC_SSE=0 -DASTCENC_AVX=0 -DASTCENC_POPCNT=0 -DASTCENC_F16C=0 \
    -I"$OUT/astcenc" -I"$SRC" "$SRC"/astcenc_*.cpp "$SRC"/astcenccli_*.cpp -o "$OUT/astcenc/astcenc"
clang -O2 "$HERE/gen.c" -o "$OUT/gen"
clang -O2 "$HERE/check.c" -o "$OUT/check"
cd "$OUT"
./gen 0 2048 a.tga
./gen 1 2048 b.tga
./gen 0 1024 a1.tga
E=./astcenc/astcenc
for b in 4x4 6x6 8x8 12x12; do $E -cl a.tga "data/t$b.astc" "$b" -fast -silent; done
$E -cs a.tga data/s4x4.astc 4x4 -fast -silent
$E -cl b.tga data/u8x8.astc 8x8 -fast -silent
$E -cl a1.tga data/m8x8.astc 8x8 -fast -silent
for n in t4x4 t6x6 t8x8 t12x12 u8x8 m8x8; do $E -dl "data/$n.astc" "ref-$n.ktx" -silent; done
$E -ds data/s4x4.astc ref-s4x4.ktx -silent
rm -f a.tga b.tga a1.tga
ls data
