#!/bin/sh
# Peregrine 安装脚本（macOS，Apple Silicon）。Windows 请用 scripts/install.ps1。
#
# 在仓库里运行：
#   sh scripts/install.sh [--edition dev|player|all] [--prefix 目录] [--with-image] [--with-gpu] [--app-dir 目录 | --no-app]
# 不先克隆仓库、一条命令安装：
#   curl -fsSL https://raw.githubusercontent.com/LexZeon/peregrine/main/scripts/install.sh | sh -s -- --edition all
#
# 版本（--edition）：
#   dev     只装 peregrine（给开发者和 agent 用的命令行）
#   player  只装 peregrine-player（带窗口和游戏键位的播放器）
#   all     两个都装（默认）
#
# --with-image：装完顺便下载安卓系统镜像（约 1.3 GB，来自 AOSP 官方的 ci.android.com），
# 下完就能直接启动。需要装了 peregrine 命令行（dev 或 all）。
#
# --with-gpu：再构建 gfxstream（Google 的主机渲染器，Apache-2.0），让安卓用这台 Mac 的显卡渲染，
# 比软件渲染快几十倍。需要 meson、ninja 和 MoltenVK（brew install meson ninja molten-vk）；
# 缺了就跳过这一步并提示，照样装好（安卓用软件渲染）。
#
# 装了播放器（player 或 all）时，还在「应用程序」（/Applications，写不了就是 ~/Applications）里放一个
# Peregrine.app：带图标，双击打开启动器页面。--app-dir 换地方，--no-app 不放。
#
# 脚本不需要管理员权限，只往 --prefix（默认 ~/.peregrine）和上面那个 Peregrine.app 里写东西。
set -eu

EDITION=all
PREFIX="${PEREGRINE_HOME:-$HOME/.peregrine}"
REPO="${PEREGRINE_REPO:-https://github.com/LexZeon/peregrine.git}"
REF="${PEREGRINE_REF:-main}"
WITH_IMAGE=0
WITH_GPU=0
APP_DIR=""
NO_APP=0
BUNDLE_ID=io.github.lexzeon.peregrine
# 测过的 gfxstream 版本（2026-12-10）。换版本要按 docs/research/gpu.md 重新测一遍。
GFXSTREAM_REPO="${PEREGRINE_GFXSTREAM_REPO:-https://github.com/google/gfxstream.git}"
GFXSTREAM_REF="${PEREGRINE_GFXSTREAM_REF:-603c844ab8330772e43a0fdb8b19d56888aeb16c}"

while [ $# -gt 0 ]; do
    case "$1" in
        --edition) EDITION="$2"; shift 2 ;;
        --prefix) PREFIX="$2"; shift 2 ;;
        --ref) REF="$2"; shift 2 ;;
        --with-image) WITH_IMAGE=1; shift ;;
        --with-gpu) WITH_GPU=1; shift ;;
        --app-dir) APP_DIR="$2"; shift 2 ;;
        --no-app) NO_APP=1; shift ;;
        -h|--help) awk 'NR > 1 { if (/^set -eu/) exit; sub(/^# ?/, ""); print }' "$0"; exit 0 ;;
        *) echo "未知参数: $1（--help 查看用法）" >&2; exit 2 ;;
    esac
done

case "$EDITION" in
    dev) PACKAGES="peregrine" ;;
    player) PACKAGES="peregrine-player" ;;
    all) PACKAGES="peregrine peregrine-player" ;;
    *) echo "--edition 只能是 dev、player 或 all" >&2; exit 2 ;;
esac

say() { printf '==> %s\n' "$*"; }
die() { printf '错误: %s\n' "$*" >&2; exit 1; }

[ "$(uname -s)" = "Darwin" ] || die "这个脚本只支持 macOS；Windows 请运行 scripts/install.ps1。"
[ "$(uname -m)" = "arm64" ] || die "只支持 Apple Silicon（arm64）的 Mac。"
major=$(sw_vers -productVersion | cut -d. -f1)
[ "$major" -ge 15 ] || die "需要 macOS 15 或更新版本（当前 $(sw_vers -productVersion)）：内核态中断控制器从 macOS 15 开始提供。"

command -v cargo >/dev/null 2>&1 || die "没有找到 Rust 工具链。请先安装（https://rustup.rs）：
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
装好后重新运行本脚本。"
command -v codesign >/dev/null 2>&1 || die "没有找到 codesign。请先安装 Xcode 命令行工具：xcode-select --install"

# 源码从哪来：脚本就在仓库里就用这份；否则克隆（或更新）到 PREFIX/src。
SRC=""
if [ -f "$0" ]; then
    here=$(cd "$(dirname "$0")" && pwd)
    [ -f "$here/../Cargo.toml" ] && SRC=$(cd "$here/.." && pwd)
fi
if [ -z "$SRC" ]; then
    command -v git >/dev/null 2>&1 || die "没有找到 git。"
    SRC="$PREFIX/src"
    if [ -d "$SRC/.git" ]; then
        say "更新源码 $SRC"
        git -C "$SRC" fetch --quiet origin "$REF"
        git -C "$SRC" checkout --quiet FETCH_HEAD
    else
        say "下载源码到 $SRC"
        mkdir -p "$PREFIX"
        git clone --quiet --depth 1 --branch "$REF" "$REPO" "$SRC"
    fi
fi

say "编译（$EDITION 版）"
args=""
for p in $PACKAGES; do args="$args -p $p"; done
# shellcheck disable=SC2086
(cd "$SRC" && cargo build --release --locked $args)

say "安装到 $PREFIX/bin"
mkdir -p "$PREFIX/bin" "$PREFIX/profiles"
for p in $PACKAGES; do
    cp "$SRC/target/release/$p" "$PREFIX/bin/$p"
    # macOS 只允许带虚拟化授权的程序创建虚拟机；这里做本机（ad-hoc）签名。
    codesign --sign - --force --entitlements "$SRC/scripts/hypervisor.entitlements" "$PREFIX/bin/$p" 2>/dev/null
done
cp "$SRC"/profiles/*.json "$PREFIX/profiles/" 2>/dev/null || true

# 显卡渲染：构建 gfxstream 的主机库，放到 peregrine 旁边（peregrine 启动时在自己旁边找它）。
# 这一步失败不影响别的：打个警告，安卓照样能用软件渲染。
build_gfxstream() {
    gsrc="$1"
    say "下载 gfxstream（$GFXSTREAM_REF）"
    mkdir -p "$gsrc" || return 1
    [ -d "$gsrc/.git" ] || git -C "$gsrc" init --quiet || return 1
    git -C "$gsrc" fetch --quiet --depth 1 "$GFXSTREAM_REPO" "$GFXSTREAM_REF" || return 1
    git -C "$gsrc" checkout --quiet --force FETCH_HEAD || return 1
    # 我们的补丁（按屏幕缩放比例直接画到窗口上等），见 scripts/gfxstream-patches。
    # 上面的 checkout --force 已经把上次打过的还原了，这里每次重新打。
    for patch in "$SRC"/scripts/gfxstream-patches/*.patch; do
        [ -f "$patch" ] || continue
        git -C "$gsrc" apply "$patch" || { printf '打补丁 %s 失败\n' "$(basename "$patch")" >&2; return 1; }
    done
    say "编译 gfxstream（约半分钟）"
    if [ ! -f "$gsrc/build-host/build.ninja" ]; then
        # 上次配置到一半失败留下的目录先删掉，meson 不接着用半截的构建目录。
        rm -rf "$gsrc/build-host"
        (cd "$gsrc" && meson setup -Ddefault_library=shared -Dgfxstream-build=host -Dbuildtype=release build-host >/dev/null) || return 1
    fi
    meson compile -C "$gsrc/build-host" >/dev/null || return 1
}
GPU_NOTE=""
if [ "$WITH_GPU" = 1 ]; then
    missing=""
    for tool in git meson ninja; do command -v "$tool" >/dev/null 2>&1 || missing="$missing $tool"; done
    [ -f /opt/homebrew/lib/libMoltenVK.dylib ] || [ -f /usr/local/lib/libMoltenVK.dylib ] || missing="$missing molten-vk"
    if [ -n "$missing" ]; then
        GPU_NOTE="没装显卡渲染：缺$missing。装上（brew install meson ninja molten-vk）后重新运行本脚本并加 --with-gpu。"
        printf '警告: %s\n' "$GPU_NOTE" >&2
    else
        if build_gfxstream "$PREFIX/src-gfxstream"; then
            cp "$PREFIX/src-gfxstream/build-host/host/libgfxstream_backend.0.dylib" "$PREFIX/bin/libgfxstream_backend.dylib"
            codesign --sign - --force "$PREFIX/bin/libgfxstream_backend.dylib" 2>/dev/null
            GPU_NOTE="显卡渲染已装好：安卓会用这台 Mac 的显卡（--gpu software 可以换回软件渲染）。"
        else
            GPU_NOTE="显卡渲染没装成（见上面的报错），安卓会用软件渲染。"
            printf '警告: %s\n' "$GPU_NOTE" >&2
        fi
    fi
fi

# 「应用程序」里的 Peregrine.app。播放器和 gfxstream 的库各复制一份进去，app 自成一体：
# 程序在自己旁边找 gfxstream，换了安装目录也通过 LSEnvironment 告诉它。
xml_escape() { printf '%s' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g'; }
install_app() {
    app="$1/Peregrine.app"
    if [ -e "$app" ]; then
        id=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$app/Contents/Info.plist" 2>/dev/null || true)
        if [ "$id" != "$BUNDLE_ID" ]; then
            printf '警告: %s 已经存在、不是 Peregrine 装的，没有覆盖它。\n' "$app" >&2
            return 1
        fi
    fi
    mkdir -p "$1" || return 1
    # 先在旁边拼好、签好，最后一步换上：中途失败不会留下打不开的半个 app。
    new="$1/.Peregrine.app.new"
    rm -rf "$new"
    mkdir -p "$new/Contents/MacOS" "$new/Contents/Resources" || return 1
    cp "$PREFIX/bin/peregrine-player" "$new/Contents/MacOS/peregrine-player" || return 1
    cp "$SRC/assets/icon/Peregrine.icns" "$new/Contents/Resources/Peregrine.icns" || return 1
    if [ -f "$PREFIX/bin/libgfxstream_backend.dylib" ]; then
        cp "$PREFIX/bin/libgfxstream_backend.dylib" "$new/Contents/MacOS/" || return 1
        codesign --sign - --force "$new/Contents/MacOS/libgfxstream_backend.dylib" 2>/dev/null || return 1
    fi
    version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$SRC/Cargo.toml" | head -n 1)
    cat > "$new/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
    <key>CFBundleName</key><string>Peregrine</string>
    <key>CFBundleDisplayName</key><string>Peregrine</string>
    <key>CFBundleExecutable</key><string>peregrine-player</string>
    <key>CFBundleIconFile</key><string>Peregrine</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>${version:-0.1.0}</string>
    <key>CFBundleVersion</key><string>${version:-0.1.0}</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>LSMinimumSystemVersion</key><string>15.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.games</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>LSEnvironment</key>
    <dict>
        <key>PEREGRINE_HOME</key><string>$(xml_escape "$PREFIX")</string>
    </dict>
</dict>
</plist>
PLIST
    codesign --sign - --force --entitlements "$SRC/scripts/hypervisor.entitlements" "$new" 2>/dev/null || return 1
    rm -rf "$app" && mv "$new" "$app" || return 1
    # 让启动台和聚焦搜索马上认出它（不登记也行，只是要等系统自己发现）。
    lsregister=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
    [ -x "$lsregister" ] && "$lsregister" -f "$app" >/dev/null 2>&1
    return 0
}
APP_NOTE=""
case " $PACKAGES " in
    *" peregrine-player "*)
        if [ "$NO_APP" = 0 ]; then
            if [ -z "$APP_DIR" ]; then
                if [ -w /Applications ]; then APP_DIR=/Applications; else APP_DIR="$HOME/Applications"; fi
            fi
            say "放进「应用程序」：$APP_DIR/Peregrine.app"
            if install_app "$APP_DIR"; then
                APP_NOTE="「应用程序」里的 Peregrine 双击就能打开（先显示启动器：快速启动，或者改清晰度等设置再启动）。"
            else
                rm -rf "$APP_DIR/.Peregrine.app.new"
                printf '警告: Peregrine.app 没放成（见上面的报错），命令行的 peregrine-player 照样能用。\n' >&2
            fi
        fi
        ;;
esac

say "检查环境"
first=$(echo "$PACKAGES" | cut -d' ' -f1)
if [ "$first" = "peregrine" ]; then
    "$PREFIX/bin/peregrine" doctor || die "环境检查没通过，见上面的输出。"
fi

if [ "$WITH_IMAGE" = 1 ]; then
    [ "$first" = "peregrine" ] || die "--with-image 需要 peregrine 命令行，请用 --edition dev 或 all。"
    say "下载安卓系统镜像"
    PEREGRINE_HOME="$PREFIX" "$PREFIX/bin/peregrine" image fetch
fi

case ":$PATH:" in
    *":$PREFIX/bin:"*) ;;
    *) printf '\n装好了。把下面这行加进你的 shell 配置（比如 ~/.zshrc）就能直接用命令名：\n    export PATH="%s/bin:$PATH"\n' "$PREFIX" ;;
esac
say "完成：$(ls "$PREFIX/bin" | tr '\n' ' ')"
[ -z "$GPU_NOTE" ] || printf '%s\n' "$GPU_NOTE"
[ -z "$APP_NOTE" ] || printf '%s\n' "$APP_NOTE"
if [ "$first" = "peregrine" ]; then
    [ "$WITH_IMAGE" = 1 ] || printf '下一步：peregrine image fetch      下载安卓系统镜像（约 1.3 GB）\n'
    printf '启动：  peregrine boot --quiet     无界面运行，另开终端用 peregrine shell / screenshot / tap 操作\n'
fi
case " $PACKAGES " in *" peregrine-player "*) printf '        peregrine-player           带窗口运行\n' ;; esac
