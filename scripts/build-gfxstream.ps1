<#
.SYNOPSIS
  在 Windows 上构建 gfxstream（Google 的主机渲染器，Apache-2.0），让安卓用这台电脑的显卡渲染。

.DESCRIPTION
  scripts\install.ps1 -WithGpu 调用它，也可以单独运行：
      powershell -ExecutionPolicy Bypass -File scripts\build-gfxstream.ps1 -Source <peregrine 源码目录> -WorkDir <工作目录> -Out <生成的 dll>

  gfxstream 的 meson 构建在 Windows 上用的是 MinGW 风格的编译参数，所以用 llvm-mingw（clang + libc++）编译，不用 MSVC。
  它对外是 C 接口，和 MSVC 编译的 peregrine 混用没有问题；C++ 运行库静态链接进去，DLL 只依赖系统自带的库。

  用到的东西都放在 -WorkDir 里，不需要管理员权限，也不改系统设置：
      tools\llvm-mingw-...   编译器：github.com/mstorsjo/llvm-mingw 的发布包（固定版本，核对 SHA256）
      tools\meson-venv       装 meson 和 ninja 的 Python 虚拟环境
      src-gfxstream          gfxstream 源码（固定提交，打上 scripts\gfxstream-patches 的补丁）和构建目录
  需要本机已有 git 和 Python 3。第一次要下载约 190 MB、编译一两分钟；之后只重新编译改过的部分。
  （这个文件带 UTF-8 BOM：Windows PowerShell 5.1 读不带 BOM 的脚本时按系统的 ANSI 代码页解码，中文会乱。）
#>
param(
    [Parameter(Mandatory = $true)][string]$Source,
    [Parameter(Mandatory = $true)][string]$WorkDir,
    [Parameter(Mandatory = $true)][string]$Out,
    # 生成哪种 CPU 的 DLL，要和 peregrine.exe 一致。默认跟 rustc 的目标走（cargo 就是按它编译 peregrine 的）。
    [ValidateSet('', 'aarch64', 'x86_64')][string]$Arch = ''
)

# 不用 'Stop'：Windows PowerShell 5.1 在输出被重定向时（比如 agent 在后台运行）会把外部程序写到 stderr 的
# 进度信息当成错误。外部程序一律看退出码；PowerShell 自己的命令出错由下面的 trap 接住。
$ErrorActionPreference = 'Continue'
$ProgressPreference = 'SilentlyContinue'

# 测过的 gfxstream 版本，和 scripts/install.sh 保持一致。换版本要按 docs/research/gpu.md 重新测一遍。
$GfxstreamRepo = if ($env:PEREGRINE_GFXSTREAM_REPO) { $env:PEREGRINE_GFXSTREAM_REPO } else { 'https://github.com/google/gfxstream.git' }
$GfxstreamRef = if ($env:PEREGRINE_GFXSTREAM_REF) { $env:PEREGRINE_GFXSTREAM_REF } else { '603c844ab8330772e43a0fdb8b19d56888aeb16c' }
$LlvmMingwRelease = '20261202'
$LlvmMingwSha256 = @{
    'aarch64' = 'cd0f47fbc4ce22b9b584fc57e0b9a0107fca4230c462c26302415834fa880d0a'
    'x86_64'  = '89853ceeae5863c9e69b13576d0da910b586aff5b250a3a4c2951cd71b497158'
}
$PythonPackages = @('meson==1.12.1', 'ninja==1.13.2')

function Say($text) { Write-Host "==> $text" }
function Fail($text) { Write-Host "错误: $text" -ForegroundColor Red; exit 1 }
trap { Fail $_.Exception.Message }

# 运行外部程序：stderr 并进 stdout、按普通文字输出（不让 5.1 包成错误记录），失败时中止。
# 以 - 开头的参数要加引号传，否则 PowerShell 会把它当成这个函数自己的参数名。
function Run([string]$What, [string]$Exe) {
    $rest = $args
    & $Exe @rest 2>&1 | ForEach-Object { "$_" }
    if ($LASTEXITCODE -ne 0) { Fail "${What}失败（退出码 $LASTEXITCODE），见上面的输出。" }
}

# 同上，但输出只在失败时显示最后几十行（编译的输出有上千行）。
function RunQuiet([string]$What, [string]$Exe) {
    $rest = $args
    $output = & $Exe @rest 2>&1 | ForEach-Object { "$_" }
    if ($LASTEXITCODE -ne 0) {
        $output | Select-Object -Last 60 | ForEach-Object { Write-Host $_ }
        Fail "${What}失败（退出码 $LASTEXITCODE），见上面的输出。"
    }
}

function Find-Python {
    foreach ($candidate in @(@('py', '-3'), @('python'), @('python3'))) {
        if (-not (Get-Command $candidate[0] -ErrorAction SilentlyContinue)) { continue }
        $exe = $candidate[0]
        $pre = @($candidate | Select-Object -Skip 1)
        # WindowsApps 里的 python.exe 可能只是打开应用商店的占位程序：真跑一下看版本。
        $ok = & $exe @pre -c 'import sys; print(sys.version_info >= (3, 8))' 2>$null
        if ($LASTEXITCODE -eq 0 -and "$ok".Trim() -eq 'True') { return , $candidate }
    }
    return $null
}

# 换成绝对路径：下面有的地方用 .NET 读写文件，它的当前目录和 PowerShell 的不是一回事。
$Source = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Source)
$WorkDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($WorkDir)
$Out = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Out)

if (-not (Get-Command git -ErrorAction SilentlyContinue)) { Fail '没有找到 git。' }
$patchDir = Join-Path $Source 'scripts\gfxstream-patches'
if (-not (Test-Path -LiteralPath $patchDir)) { Fail "-Source 不是 peregrine 的源码目录（没有 $patchDir）。" }

$tools = Join-Path $WorkDir 'tools'
New-Item -ItemType Directory -Force -Path $tools -ErrorAction Stop | Out-Null

# 编译器本身按这台电脑的 CPU 选（ARM64 上跑 x64 版会慢很多）；哪个版本都能编出两种 CPU 的 DLL。
# 读注册表里系统的值：在 x64 模拟下运行的 PowerShell 里，环境变量 PROCESSOR_ARCHITECTURE 是 AMD64。
$osArch = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment').PROCESSOR_ARCHITECTURE
$toolArch = if ($osArch -eq 'ARM64') { 'aarch64' } else { 'x86_64' }
if (-not $Arch) {
    $Arch = $toolArch
    if (Get-Command rustc -ErrorAction SilentlyContinue) {
        $rustHost = "$(& rustc -vV 2>$null | Where-Object { $_ -like 'host:*' })"
        if ($rustHost -match 'aarch64') { $Arch = 'aarch64' } elseif ($rustHost -match 'x86_64') { $Arch = 'x86_64' }
    }
}
$triple = "$Arch-w64-mingw32"
$cross = $Arch -ne $toolArch

# llvm-mingw
$package = "llvm-mingw-$LlvmMingwRelease-ucrt-$toolArch"
$llvm = Join-Path $tools $package
$llvmBin = Join-Path $llvm 'bin'
if (-not (Test-Path -LiteralPath (Join-Path $llvmBin "$triple-clang++.exe"))) {
    $zip = Join-Path $tools "$package.zip"
    Say "下载 llvm-mingw $LlvmMingwRelease（约 190 MB）"
    Run '下载 llvm-mingw' 'curl.exe' '-fL' '-sS' '--retry' '3' '-o' $zip "https://github.com/mstorsjo/llvm-mingw/releases/download/$LlvmMingwRelease/$package.zip"
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $zip -ErrorAction Stop).Hash.ToLowerInvariant()
    if ($hash -ne $LlvmMingwSha256[$toolArch]) {
        Remove-Item -LiteralPath $zip -Force
        Fail "下载的 llvm-mingw 校验和不对（$hash），已经删掉，请重试。"
    }
    Say '解压 llvm-mingw'
    $partial = "$llvm.partial"
    foreach ($dir in @($partial, $llvm)) {
        if (Test-Path -LiteralPath $dir) { Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction Stop }
    }
    New-Item -ItemType Directory -Force -Path $partial -ErrorAction Stop | Out-Null
    Run '解压 llvm-mingw' 'tar.exe' '-xf' $zip '-C' $partial
    Move-Item -LiteralPath (Join-Path $partial $package) -Destination $llvm -ErrorAction Stop
    Remove-Item -LiteralPath $partial, $zip -Recurse -Force
}

# meson 和 ninja：装进自己的虚拟环境，不碰用户的 Python。
$venv = Join-Path $tools 'meson-venv'
$venvPython = Join-Path $venv 'Scripts\python.exe'
$stamp = Join-Path $venv 'peregrine-packages.txt'
$wanted = $PythonPackages -join ' '
if (-not (Test-Path -LiteralPath $venvPython) -or "$(Get-Content -LiteralPath $stamp -ErrorAction SilentlyContinue)" -ne $wanted) {
    Say '准备 meson 和 ninja（装在单独的 Python 虚拟环境里）'
    if (-not (Test-Path -LiteralPath $venvPython)) {
        $python = Find-Python
        if (-not $python) {
            Fail '没有找到 Python 3（3.8 以上）。装好后（https://www.python.org/downloads/ ，或 winget install Python.Python.3.13）重新运行。'
        }
        $pre = @($python | Select-Object -Skip 1)
        Run '建 Python 虚拟环境' $python[0] @pre '-m' 'venv' $venv
    }
    Run '安装 meson 和 ninja' $venvPython '-m' 'pip' 'install' '--quiet' '--disable-pip-version-check' @PythonPackages
    Set-Content -LiteralPath $stamp -Value $wanted -ErrorAction Stop
}
$meson = Join-Path $venv 'Scripts\meson.exe'

# gfxstream 源码。保持 LF 换行（Windows 上的 git 默认检出成 CRLF，补丁是按 LF 生成的）。
$gsrc = Join-Path $WorkDir 'src-gfxstream'
Say "下载 gfxstream（$GfxstreamRef）"
New-Item -ItemType Directory -Force -Path $gsrc -ErrorAction Stop | Out-Null
if (-not (Test-Path -LiteralPath (Join-Path $gsrc '.git'))) { Run '准备 gfxstream 源码目录' 'git' '-C' $gsrc 'init' '--quiet' }
Run '设置 gfxstream 源码目录' 'git' '-C' $gsrc 'config' 'core.autocrlf' 'false'
Run '设置 gfxstream 源码目录' 'git' '-C' $gsrc 'config' 'core.longpaths' 'true'
Run '下载 gfxstream' 'git' '-C' $gsrc 'fetch' '--quiet' '--depth' '1' $GfxstreamRepo $GfxstreamRef
# --force 顺带把上次打过的补丁还原，下面每次重新打。
Run '检出 gfxstream' 'git' '-C' $gsrc 'checkout' '--quiet' '--force' 'FETCH_HEAD'
$tmpPatch = Join-Path $tools 'current.patch'
foreach ($patch in Get-ChildItem -LiteralPath $patchDir -Filter '*.patch' | Sort-Object Name) {
    # 仓库在 Windows 上检出时补丁可能被转成了 CRLF，先统一回 LF。
    $text = [IO.File]::ReadAllText($patch.FullName).Replace("`r`n", "`n")
    [IO.File]::WriteAllText($tmpPatch, $text, (New-Object Text.UTF8Encoding $false))
    Run "打补丁 $($patch.Name) " 'git' '-C' $gsrc 'apply' $tmpPatch
}
Remove-Item -LiteralPath $tmpPatch -Force

# 编译器写进 meson 的机器描述文件；它变了（比如换了 llvm-mingw 版本）就从头配置。
# python：gfxstream 的 meson.build 要 python3 跑代码生成脚本，Windows 上通常只有 python.exe，直接指定虚拟环境里的。
$bin = $llvmBin.Replace('\', '/')
$lines = @(
    '[binaries]'
    "python = '$($venvPython.Replace('\', '/'))'"
    "c = '$bin/$triple-clang.exe'"
    "cpp = '$bin/$triple-clang++.exe'"
    "ar = '$bin/llvm-ar.exe'"
    "strip = '$bin/llvm-strip.exe'"
    "windres = '$bin/$triple-windres.exe'"
)
if ($cross) {
    $lines += @('', '[host_machine]', "system = 'windows'", "cpu_family = '$Arch'", "cpu = '$Arch'", "endian = 'little'")
}
$machineText = ($lines -join "`n") + "`n"
$machineFile = Join-Path $tools "gfxstream-$Arch.ini"
$build = Join-Path $gsrc "build-$Arch"
if (-not (Test-Path -LiteralPath $machineFile) -or [IO.File]::ReadAllText($machineFile) -ne $machineText) {
    [IO.File]::WriteAllText($machineFile, $machineText)
    if (Test-Path -LiteralPath $build) { Remove-Item -LiteralPath $build -Recurse -Force -ErrorAction Stop }
}

$env:Path = "$(Join-Path $venv 'Scripts');$llvmBin;$env:Path"
if (-not (Test-Path -LiteralPath (Join-Path $build 'build.ninja'))) {
    # 上次配置到一半失败留下的目录先删掉，meson 不接着用半截的构建目录。
    if (Test-Path -LiteralPath $build) { Remove-Item -LiteralPath $build -Recurse -Force -ErrorAction Stop }
    Say "配置 gfxstream（$triple）"
    $kind = if ($cross) { '--cross-file' } else { '--native-file' }
    # -static：libc++ 和 libunwind 静态链接进 DLL，用户机器上不需要另外的运行库。
    RunQuiet '配置 gfxstream' $meson 'setup' $kind $machineFile '-Ddefault_library=shared' '-Dgfxstream-build=host' `
        '-Dbuildtype=release' '-Dc_link_args=-static' '-Dcpp_link_args=-static' $build $gsrc
}
Say '编译 gfxstream（第一次约一两分钟）'
RunQuiet '编译 gfxstream' $meson 'compile' '-C' $build

$dll = Join-Path $build 'host\libgfxstream_backend-0.dll'
if (-not (Test-Path -LiteralPath $dll)) { Fail "编译完了却没有 $dll。" }
$outDir = Split-Path -Parent $Out
if ($outDir) { New-Item -ItemType Directory -Force -Path $outDir -ErrorAction Stop | Out-Null }
try {
    Copy-Item -LiteralPath $dll -Destination $Out -Force -ErrorAction Stop
} catch {
    Fail "复制到 $Out 失败：$($_.Exception.Message)（正在运行的安卓会占用它：先关掉播放器、运行 peregrine stop，再重试）"
}
Say "显卡渲染库：$Out"
exit 0
