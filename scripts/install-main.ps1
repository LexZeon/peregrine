<#
.SYNOPSIS
  Peregrine 安装脚本（Windows 11，x64 或 ARM64）的主体。macOS 请用 scripts/install.sh。

.DESCRIPTION
  不要直接运行这个文件：入口是 scripts\install.ps1，它找到（或下载）源码后把参数原样交过来，另加 -Source。
  在仓库里运行：
      powershell -ExecutionPolicy Bypass -File scripts\install.ps1 [-Edition dev|player|all] [-Prefix 目录] [-AddToPath] [-WithImage] [-WithGpu] [-NoShortcut]
  不先克隆仓库、一条命令安装：
      irm https://raw.githubusercontent.com/LexZeon/peregrine/main/scripts/install.ps1 | iex

  版本（-Edition）：
      dev     只装 peregrine（给开发者和 agent 用的命令行）
      player  只装 peregrine-player（带窗口和游戏键位的播放器）
      all     两个都装（默认）

  -WithImage：装完顺便下载安卓系统镜像（约 1.3 GB，来自 AOSP 官方的 ci.android.com），
  下完就能直接启动。需要装了 peregrine 命令行（dev 或 all）。

  -WithGpu：再构建 gfxstream（Google 的主机渲染器，Apache-2.0），让安卓用这台电脑的显卡渲染
  （比软件渲染快十几到几十倍）。要本机有 git 和 Python 3；编译器（llvm-mingw）和 meson 下载到 -Prefix 里，
  第一次约多下载 190 MB、多花一两分钟。这一步失败不影响别的，安卓会用软件渲染。见 scripts\build-gfxstream.ps1。

  装了播放器（player 或 all）时，在当前用户的开始菜单里加一个带图标的「Peregrine」，点开是启动器页面；
  -NoShortcut 不加。

  脚本不需要管理员权限，只往 -Prefix（默认 %LOCALAPPDATA%\Peregrine）和开始菜单里写东西；
  只有加了 -AddToPath 才会修改当前用户的 PATH。
  运行虚拟机需要 Windows 功能「Windows 虚拟机监控程序平台」，没开启时脚本会告诉你怎么开（那一步需要管理员权限并重启）。
#>
param(
    # peregrine 的源码目录（install.ps1 给）。
    [Parameter(Mandatory = $true)][string]$Source,
    [ValidateSet('dev', 'player', 'all')]
    [string]$Edition = 'all',
    [string]$Prefix = $(if ($env:PEREGRINE_HOME) { $env:PEREGRINE_HOME } else { Join-Path $env:LOCALAPPDATA 'Peregrine' }),
    [switch]$AddToPath,
    [switch]$WithImage,
    [switch]$WithGpu,
    [switch]$NoShortcut
)

# 这个文件带 UTF-8 BOM：Windows PowerShell 5.1 按系统的 ANSI 代码页读不带 BOM 的脚本，中文系统（936）上中文字符串会
# 吃掉后面的引号，整个脚本解析失败。它只从文件读（install.ps1 调用），所以可以带 BOM；irm | iex 下载的 install.ps1
# 不能带（5.1 的 irm 不去掉 BOM，iex 就解析不了），那个文件只用 ASCII。
$ErrorActionPreference = 'Stop'

function Say($text) { Write-Host "==> $text" }
# 用 throw 不用 exit：irm | iex 运行时 exit 会把用户的 PowerShell 窗口直接关掉，来不及看报错。
function Die($text) { throw "错误: $text" }

# 运行外部程序（之后看 $LASTEXITCODE）。Windows PowerShell 5.1 在输出被重定向时（比如 agent 在后台运行本脚本）
# 会把外部程序写到 stderr 的进度信息包成错误记录，在 'Stop' 下第一行就中止脚本：这时把 stderr 并进 stdout、
# 当普通文字输出。直接在终端里运行时照原样输出（保留颜色和进度条）。
# 不声明参数：否则 git -C 这类参数会被 PowerShell 按前缀匹配成这个函数自己的参数。
function Invoke-Native {
    # 只有一个参数时 $exe, $rest = $args 会让 $rest 成为字符串，展开时被拆成一个个字符：一律用数组。
    $exe = $args[0]
    $rest = @($args | Select-Object -Skip 1)
    $saved = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        if ([Console]::IsOutputRedirected -or [Console]::IsErrorRedirected) {
            & $exe @rest 2>&1 | ForEach-Object { "$_" } | Out-Host
        } else {
            & $exe @rest | Out-Host
        }
    } finally {
        $ErrorActionPreference = $saved
    }
}

$packages = switch ($Edition) {
    'dev' { @('peregrine') }
    'player' { @('peregrine-player') }
    default { @('peregrine', 'peregrine-player') }
}

$src = $Source

Say "编译（$Edition 版）"
$buildArgs = @('build', '--release', '--locked')
foreach ($p in $packages) { $buildArgs += @('-p', $p) }
Push-Location $src
try {
    Invoke-Native cargo @buildArgs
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

# 显卡渲染：gfxstream 的库放到 peregrine 旁边（peregrine 和播放器启动时在自己旁边找它）。
$gpuNote = $null
if ($WithGpu) {
    Say '构建显卡渲染（gfxstream）'
    $saved = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    & (Join-Path $src 'scripts\build-gfxstream.ps1') -Source $src -WorkDir $Prefix -Out (Join-Path $bin 'gfxstream_backend.dll')
    $gpuExit = $LASTEXITCODE
    $ErrorActionPreference = $saved
    if ($gpuExit -eq 0) {
        $gpuNote = '显卡渲染已装好：安卓会用这台电脑的显卡（--gpu software 可以换回软件渲染）。'
    } else {
        $gpuNote = '显卡渲染没装成（见上面的报错），安卓会用软件渲染。'
        Write-Host "警告: $gpuNote" -ForegroundColor Yellow
    }
}

# 开始菜单里的 Peregrine（当前用户的，不需要管理员权限）。图标文件放在安装目录里，快捷方式指着它。
$shortcutNote = $null
if (($packages -contains 'peregrine-player') -and -not $NoShortcut) {
    try {
        $icon = Join-Path $Prefix 'peregrine.ico'
        Copy-Item (Join-Path $src 'assets\icon\peregrine.ico') $icon -Force
        $lnk = Join-Path ([Environment]::GetFolderPath('Programs')) 'Peregrine.lnk'
        $shell = New-Object -ComObject WScript.Shell
        $shortcut = $shell.CreateShortcut($lnk)
        $shortcut.TargetPath = Join-Path $bin 'peregrine-player.exe'
        $shortcut.WorkingDirectory = $Prefix
        $shortcut.IconLocation = "$icon,0"
        $shortcut.Description = 'Peregrine 安卓模拟器'
        # 装在别处时（-Prefix / PEREGRINE_HOME）快捷方式带不了环境变量，直接告诉播放器镜像和数据在哪。
        $defaultPrefix = Join-Path $env:LOCALAPPDATA 'Peregrine'
        if ($Prefix.TrimEnd('\') -ne $defaultPrefix.TrimEnd('\')) {
            $shortcut.Arguments = ('--image "{0}" --instance "{1}"' -f (Join-Path $Prefix 'images\default'), (Join-Path $Prefix 'instances\default'))
        }
        $shortcut.Save()
        [void][Runtime.InteropServices.Marshal]::ReleaseComObject($shell)
        Say "开始菜单里加了 Peregrine：$lnk"
        $shortcutNote = '开始菜单里的 Peregrine 点开就能用（先显示启动器：快速启动，或者改清晰度等设置再启动）。'
    } catch {
        Write-Host "警告: 开始菜单快捷方式没建成（$_），命令行的 peregrine-player 照样能用。" -ForegroundColor Yellow
    }
}

if ($packages -contains 'peregrine') {
    Say '检查环境'
    Invoke-Native (Join-Path $bin 'peregrine.exe') doctor
    if ($LASTEXITCODE -ne 0) {
        Write-Host '环境检查没通过：按上面「修复方法」处理后（通常是开启 Windows 功能并重启），再运行 peregrine doctor 确认。' -ForegroundColor Yellow
    }
}

if ($WithImage) {
    if ($packages -notcontains 'peregrine') { throw '-WithImage 需要 peregrine 命令行，请用 -Edition dev 或 all。' }
    Say '下载安卓系统镜像'
    $env:PEREGRINE_HOME = $Prefix
    Invoke-Native (Join-Path $bin 'peregrine.exe') image fetch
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
if ($gpuNote) { Write-Host $gpuNote }
if ($shortcutNote) { Write-Host $shortcutNote }
if ($packages -contains 'peregrine') {
    if (-not $WithImage) { Write-Host '下一步：peregrine image fetch      下载安卓系统镜像（约 1.3 GB）' }
    Write-Host '启动：  peregrine boot --quiet     无界面运行，另开终端用 peregrine shell / screenshot / tap 操作'
}
if ($packages -contains 'peregrine-player') { Write-Host '        peregrine-player           带窗口运行' }
