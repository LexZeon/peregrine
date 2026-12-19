#!/bin/sh
# 打一个下载解压就能用的 Mac 版：Peregrine.app 里放播放器、命令行 peregrine、gfxstream 和 MoltenVK，
# 压成 dist/Peregrine-macos-arm64.zip（不带版本号：README 的 latest 下载链接一直有效），附在 GitHub release 上。
#
#   sh scripts/package-macos.sh [--gfxstream <libgfxstream_backend.dylib>] [--moltenvk <libMoltenVK.dylib>]
#
# gfxstream 默认取 ~/.peregrine/bin 里安装脚本（--with-gpu）构建的那份，MoltenVK 默认取 Homebrew 的。
# 只做本机（ad-hoc）签名、不经苹果公证：从浏览器下载的要先放行一次（发布说明里写着怎么做）。
set -eu

GFXSTREAM="${HOME}/.peregrine/bin/libgfxstream_backend.dylib"
MOLTENVK=/opt/homebrew/lib/libMoltenVK.dylib
while [ $# -gt 0 ]; do
    case "$1" in
        --gfxstream) GFXSTREAM="$2"; shift 2 ;;
        --moltenvk) MOLTENVK="$2"; shift 2 ;;
        *) echo "未知参数: $1" >&2; exit 2 ;;
    esac
done

SRC=$(cd "$(dirname "$0")/.." && pwd)
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$SRC/Cargo.toml" | head -n 1)
OUT="$SRC/dist"
TARGET="${CARGO_TARGET_DIR:-$SRC/target}"
die() { printf '错误: %s\n' "$*" >&2; exit 1; }

[ "$(uname -s)-$(uname -m)" = "Darwin-arm64" ] || die "只在 Apple 芯片的 Mac 上打包"
[ -f "$GFXSTREAM" ] || die "没有 $GFXSTREAM（先 sh scripts/install.sh --with-gpu，或用 --gfxstream 指定）"
[ -f "$MOLTENVK" ] || die "没有 $MOLTENVK（brew install molten-vk，或用 --moltenvk 指定）"
MOLTENVK_LICENSE="$(cd "$(dirname "$(realpath "$MOLTENVK")")/.." && pwd)/LICENSE"
[ -f "$MOLTENVK_LICENSE" ] || die "没找到 MoltenVK 的许可证（$MOLTENVK_LICENSE）"
GFXSTREAM_LICENSE="${HOME}/.peregrine/src-gfxstream/LICENSE"
[ -f "$GFXSTREAM_LICENSE" ] || die "没找到 gfxstream 的许可证（$GFXSTREAM_LICENSE）"

# 别把这台电脑的用户目录编进程序里（panic 信息里的源码路径）。
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME/.cargo/registry/src=/cargo --remap-path-prefix=$HOME/.cargo/git/checkouts=/cargo-git --remap-path-prefix=$SRC=/peregrine --remap-path-prefix=$HOME/.rustup=/rustup"
(cd "$SRC" && cargo build --release --locked -p peregrine -p peregrine-player --target-dir "$TARGET")

stage="$OUT/stage"
app="$stage/Peregrine.app"
rm -rf "$stage" && mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources/licenses"
cp "$TARGET/release/peregrine-player" "$TARGET/release/peregrine" "$app/Contents/MacOS/"
# 程序在自己旁边找这两个库（gfxstream.rs 的 library_path / vulkan_driver）。
cp "$GFXSTREAM" "$app/Contents/MacOS/libgfxstream_backend.dylib"
cp "$(realpath "$MOLTENVK")" "$app/Contents/MacOS/libMoltenVK.dylib"
cp "$SRC/assets/icon/Peregrine.icns" "$app/Contents/Resources/"
cp "$SRC/LICENSE" "$app/Contents/Resources/licenses/Peregrine-LICENSE"
cp "$GFXSTREAM_LICENSE" "$app/Contents/Resources/licenses/gfxstream-LICENSE"
cp "$MOLTENVK_LICENSE" "$app/Contents/Resources/licenses/MoltenVK-LICENSE"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key><string>io.github.lexzeon.peregrine</string>
    <key>CFBundleName</key><string>Peregrine</string>
    <key>CFBundleDisplayName</key><string>Peregrine</string>
    <key>CFBundleExecutable</key><string>peregrine-player</string>
    <key>CFBundleIconFile</key><string>Peregrine</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>LSMinimumSystemVersion</key><string>15.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.games</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

# 先签里面的，再签整个 app；两个程序都要虚拟化授权（命令行的 peregrine 也会自己开虚拟机）。
ent="$SRC/scripts/hypervisor.entitlements"
codesign --sign - --force "$app/Contents/MacOS/libgfxstream_backend.dylib" "$app/Contents/MacOS/libMoltenVK.dylib"
codesign --sign - --force --entitlements "$ent" "$app/Contents/MacOS/peregrine"
codesign --sign - --force --entitlements "$ent" "$app"
codesign --verify --deep --strict "$app"

for f in "$app/Contents/MacOS/"*; do
    if strings "$f" | grep -q "$HOME"; then die "$(basename "$f") 里还有本机用户目录"; fi
done

zip="$OUT/Peregrine-macos-arm64.zip"
rm -f "$zip"
# ditto 保留签名和扩展属性；--keepParent 让解压出来就是 Peregrine.app。
ditto -c -k --keepParent "$app" "$zip"
rm -rf "$stage"
shasum -a 256 "$zip"
