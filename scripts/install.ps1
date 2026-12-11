<#
.SYNOPSIS
  Peregrine 安装脚本（Windows 11，x64 或 ARM64）。macOS 请用 scripts/install.sh。

.DESCRIPTION
  在仓库里运行：
      powershell -ExecutionPolicy Bypass -File scripts\install.ps1 [-Edition dev|player|all] [-Prefix 目录] [-AddToPath] [-WithImage]
  不先克隆仓库、一条命令安装：
      irm https://raw.githubusercontent.com/LexZeon/peregrine/main/scripts/install.ps1 | iex

  版本（-Edition）：
      dev     只装 peregrine（给开发者和 agent 用的命令行）
      player  只装 peregrine-player（带窗口和游戏键位的播放器）
      all     两个都装（默认）

  -WithImage：装完顺便下载安卓系统镜像（约 1.3 GB，来自 AOSP 官方的 ci.android.com），
  下完就能直接启动。需要装了 peregrine 命令行（dev 或 all）。

  脚本不需要管理员权限，只往 -Prefix（默认 %LOCALAPPDATA%\Peregrine）里写东西；
  只有加了 -AddToPath 才会修改当前用户的 PATH。
  运行虚拟机需要 Windows 功能「Windows 虚拟机监控程序平台」，没开启时脚本会告诉你怎么开（那一步需要管理员权限并重启）。
#>
param(
    [ValidateSet('dev', 'player', 'all')]
    [string]$Edition = 'all',
    [string]$Prefix = $(if ($env:PEREGRINE_HOME) { $env:PEREGRINE_HOME } else { Join-Path $env:LOCALAPPDATA 'Peregrine' }),
    [string]$Ref = $(if ($env:PEREGRINE_REF) { $env:PEREGRINE_REF } else { 'main' }),
    [switch]$AddToPath,
    [switch]$WithImage
)

$ErrorActionPreference = 'Stop'
$Repo = if ($env:PEREGRINE_REPO) { $env:PEREGRINE_REPO } else { 'https://github.com/LexZeon/peregrine.git' }

function Say($text) { Write-Host "==> $text" }
function Die($text) { Write-Host "错误: $text" -ForegroundColor Red; exit 1 }

$packages = switch ($Edition) {
    'dev' { @('peregrine') }
    'player' { @('peregrine-player') }
    default { @('peregrine', 'peregrine-player') }
}

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Die "没有找到 Rust 工具链。请先安装 rustup（https://rustup.rs），并装好 Visual Studio 生成工具里的「使用 C++ 的桌面开发」，然后重新运行本脚本。"
}

# 源码从哪来：脚本就在仓库里就用这份；否则克隆（或更新）到 Prefix\src。
$src = $null
if ($PSScriptRoot -and (Test-Path (Join-Path $PSScriptRoot '..\Cargo.toml'))) {
    $src = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
}
if (-not $src) {
    if (-not (Get-Command git -ErrorAction SilentlyContinue)) { Die '没有找到 git。' }
    $src = Join-Path $Prefix 'src'
    if (Test-Path (Join-Path $src '.git')) {
        Say "更新源码 $src"
        git -C $src fetch --quiet origin $Ref
        if ($LASTEXITCODE -ne 0) { Die '拉取源码失败。' }
        git -C $src checkout --quiet FETCH_HEAD
    } else {
        Say "下载源码到 $src"
        New-Item -ItemType Directory -Force -Path $Prefix | Out-Null
        git clone --quiet --depth 1 --branch $Ref $Repo $src
        if ($LASTEXITCODE -ne 0) { Die '下载源码失败。' }
    }
}

Say "编译（$Edition 版）"
$buildArgs = @('build', '--release', '--locked')
foreach ($p in $packages) { $buildArgs += @('-p', $p) }
Push-Location $src
try {
    cargo @buildArgs
    if ($LASTEXITCODE -ne 0) { Die '编译失败，见上面的输出。' }
} finally {
    Pop-Location
}

$bin = Join-Path $Prefix 'bin'
Say "安装到 $bin"
New-Item -ItemType Directory -Force -Path $bin | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $Prefix 'profiles') | Out-Null
foreach ($p in $packages) {
    Copy-Item (Join-Path $src "target\release\$p.exe") (Join-Path $bin "$p.exe") -Force
}
Copy-Item (Join-Path $src 'profiles\*.json') (Join-Path $Prefix 'profiles') -Force -ErrorAction SilentlyContinue

if ($packages -contains 'peregrine') {
    Say '检查环境'
    & (Join-Path $bin 'peregrine.exe') doctor
    if ($LASTEXITCODE -ne 0) {
        Write-Host '环境检查没通过：按上面「修复方法」处理后（通常是开启 Windows 功能并重启），再运行 peregrine doctor 确认。' -ForegroundColor Yellow
    }
}

if ($WithImage) {
    if ($packages -notcontains 'peregrine') { throw '-WithImage 需要 peregrine 命令行，请用 -Edition dev 或 all。' }
    Say '下载安卓系统镜像'
    $env:PEREGRINE_HOME = $Prefix
    & (Join-Path $bin 'peregrine.exe') image fetch
    if ($LASTEXITCODE -ne 0) { throw '镜像下载失败，见上面的输出；之后可以单独运行 peregrine image fetch 重试（会断点续传）。' }
}

$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
if (($userPath -split ';') -notcontains $bin) {
    if ($AddToPath) {
        [Environment]::SetEnvironmentVariable('Path', "$userPath;$bin", 'User')
        Say "已把 $bin 加入当前用户的 PATH（新开的终端生效）"
    } else {
        Write-Host "`n装好了。想直接用命令名，可以加上 -AddToPath 重新运行，或手动把这个目录加入 PATH：`n    $bin"
    }
}
Say ("完成：" + ((Get-ChildItem $bin -Filter *.exe | ForEach-Object Name) -join ' '))
if ($packages -contains 'peregrine') {
    if (-not $WithImage) { Write-Host '下一步：peregrine image fetch      下载安卓系统镜像（约 1.3 GB）' }
    Write-Host '启动：  peregrine boot --quiet     无界面运行，另开终端用 peregrine shell / screenshot / tap 操作'
}
if ($packages -contains 'peregrine-player') { Write-Host '        peregrine-player           带窗口运行' }
