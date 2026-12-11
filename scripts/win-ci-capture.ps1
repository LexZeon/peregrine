# CI helper for scripts\win-ci.cmd: save what a process's main window shows, two ways.
#   <Out>-printwindow.png  PrintWindow(PW_RENDERFULLCONTENT): the window renders itself, children included,
#                          even when something covers it
#   <Out>-screen.png       a copy of the screen where the window is (what the user sees, if nothing covers it)
# (ASCII only: Windows PowerShell 5.1 reads BOM-less scripts in the ANSI code page.)
param(
    [string]$Process = 'peregrine-player',
    [Parameter(Mandatory = $true)][string]$Out
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class CiWindow {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hwnd, IntPtr hdc, uint flags);
}
'@
# Physical pixels, like the window itself.
[void][CiWindow]::SetProcessDPIAware()
$p = Get-Process -Name $Process -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne [IntPtr]::Zero } | Select-Object -First 1
if (-not $p) { Write-Host "capture: no window for $Process"; exit 1 }
$hwnd = $p.MainWindowHandle
$r = New-Object CiWindow+RECT
[void][CiWindow]::GetWindowRect($hwnd, [ref]$r)
$w = $r.Right - $r.Left
$h = $r.Bottom - $r.Top
Write-Host "capture: window ${w}x${h} at $($r.Left),$($r.Top)"

$bmp = New-Object System.Drawing.Bitmap $w, $h
$g = [System.Drawing.Graphics]::FromImage($bmp)
$hdc = $g.GetHdc()
$ok = [CiWindow]::PrintWindow($hwnd, $hdc, 2)
$g.ReleaseHdc($hdc)
$g.Dispose()
$bmp.Save("$Out-printwindow.png", [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose()

$bmp = New-Object System.Drawing.Bitmap $w, $h
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($r.Left, $r.Top, 0, 0, $bmp.Size)
$g.Dispose()
$bmp.Save("$Out-screen.png", [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose()
Write-Host "capture: printwindow=$ok saved $Out-printwindow.png and $Out-screen.png"
