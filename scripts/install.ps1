# Peregrine installer for Windows 11 (x64 or ARM64). On macOS use scripts/install.sh.
#
#     irm https://raw.githubusercontent.com/LexZeon/peregrine/main/scripts/install.ps1 | iex
#     & ([scriptblock]::Create((irm https://raw.githubusercontent.com/LexZeon/peregrine/main/scripts/install.ps1))) -WithImage -WithGpu
#     powershell -ExecutionPolicy Bypass -File scripts\install.ps1 [-Edition dev|player|all] [-Prefix DIR] [-AddToPath] [-WithImage] [-WithGpu] [-NoShortcut]
#
# The options are explained (in Chinese) in scripts\install-main.ps1 and AGENTS.md. This file only finds the source
# (the repository it sits in, or a clone in PREFIX\src) and hands over to scripts\install-main.ps1.
#
# Why two files: Windows PowerShell 5.1 reads a script file without a BOM in the ANSI code page, so Chinese text breaks
# the parse on a Chinese system (code page 936); with a BOM, "irm | iex" fails instead, because 5.1's irm keeps the BOM
# in the string. So this file, which irm downloads, is ASCII only (its few messages are escaped and decoded with
# [regex]::Unescape), and install-main.ps1, which is only ever read from a file, has a BOM.
param(
    [ValidateSet('dev', 'player', 'all')]
    [string]$Edition = 'all',
    [string]$Prefix = $(if ($env:PEREGRINE_HOME) { $env:PEREGRINE_HOME } else { Join-Path $env:LOCALAPPDATA 'Peregrine' }),
    [string]$Ref = $(if ($env:PEREGRINE_REF) { $env:PEREGRINE_REF } else { 'main' }),
    [switch]$AddToPath,
    [switch]$WithImage,
    [switch]$WithGpu,
    [switch]$NoShortcut
)

$ErrorActionPreference = 'Stop'
$Repo = if ($env:PEREGRINE_REPO) { $env:PEREGRINE_REPO } else { 'https://github.com/LexZeon/peregrine.git' }

function T($escaped) { [regex]::Unescape($escaped) }
function Say($text) { Write-Host "==> $text" }
# throw, not exit: under "irm | iex", exit would close the user's PowerShell window before they can read the error.
function Die($text) { throw ((T '\u9519\u8bef: ') + $text) }

# Run a program, then look at $LASTEXITCODE. When the output is redirected (an agent running this in the background),
# Windows PowerShell 5.1 wraps whatever a program writes to stderr in error records, and with 'Stop' the first one
# ends the script: so merge stderr into stdout as plain text then. Same as Invoke-Native in install-main.ps1.
function Invoke-Native {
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

# Checked before downloading anything.
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) { Die (T '\u6ca1\u6709\u627e\u5230 Rust \u5de5\u5177\u94fe\u3002\u8bf7\u5148\u5b89\u88c5 rustup\uff08https://rustup.rs\uff09\uff0c\u5e76\u88c5\u597d Visual Studio \u751f\u6210\u5de5\u5177\u91cc\u7684\u300c\u4f7f\u7528 C++ \u7684\u684c\u9762\u5f00\u53d1\u300d\uff0c\u7136\u540e\u91cd\u65b0\u8fd0\u884c\u672c\u811a\u672c\u3002') }

$src = $null
if ($PSScriptRoot -and (Test-Path (Join-Path $PSScriptRoot '..\Cargo.toml'))) {
    $src = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
}
if (-not $src) {
    if (-not (Get-Command git -ErrorAction SilentlyContinue)) { Die (T '\u6ca1\u6709\u627e\u5230 git\u3002') }
    $src = Join-Path $Prefix 'src'
    if (Test-Path (Join-Path $src '.git')) {
        Say ((T '\u66f4\u65b0\u6e90\u7801 ') + $src)
        Invoke-Native git -C $src fetch --quiet origin $Ref
        if ($LASTEXITCODE -ne 0) { Die (T '\u62c9\u53d6\u6e90\u7801\u5931\u8d25\u3002') }
        Invoke-Native git -C $src checkout --quiet FETCH_HEAD
    } else {
        Say ((T '\u4e0b\u8f7d\u6e90\u7801\u5230 ') + $src)
        New-Item -ItemType Directory -Force -Path $Prefix | Out-Null
        Invoke-Native git clone --quiet --depth 1 --branch $Ref $Repo $src
        if ($LASTEXITCODE -ne 0) { Die (T '\u4e0b\u8f7d\u6e90\u7801\u5931\u8d25\u3002') }
    }
}

& (Join-Path $src 'scripts\install-main.ps1') -Source $src -Edition $Edition -Prefix $Prefix `
    -AddToPath:$AddToPath -WithImage:$WithImage -WithGpu:$WithGpu -NoShortcut:$NoShortcut
