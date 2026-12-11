# What install.ps1 leaves for someone who never opens a terminal: the Start menu shortcut, and the icon inside
# peregrine-player.exe (crates/peregrine-player/build.rs writes it as a resource). Prints one line per check.
$lnk = Join-Path ([Environment]::GetFolderPath('Programs')) 'Peregrine.lnk'
"shortcut=$(Test-Path $lnk) $lnk"
if (Test-Path $lnk) {
    $s = (New-Object -ComObject WScript.Shell).CreateShortcut($lnk)
    $icon = $s.IconLocation -replace ',-?\d+$', ''
    "shortcut_target=$($s.TargetPath) exists=$(Test-Path $s.TargetPath) args=[$($s.Arguments)]"
    "shortcut_icon=$($s.IconLocation) exists=$(Test-Path $icon)"
}
Add-Type -Namespace PeregrineCi -Name Shell -MemberDefinition @'
[DllImport("shell32.dll", CharSet = CharSet.Unicode)]
public static extern uint ExtractIconExW(string file, int index, System.IntPtr[] large, System.IntPtr[] small, uint count);
'@
# With index -1 and no arrays, ExtractIconEx returns how many icons the file holds (0 for an exe without one).
foreach ($exe in @((Join-Path $env:LOCALAPPDATA 'Peregrine\bin\peregrine-player.exe'), 'target\release\peregrine-player.exe')) {
    "exe_icons=$([PeregrineCi.Shell]::ExtractIconExW($exe, -1, $null, $null, 0)) $exe"
}
