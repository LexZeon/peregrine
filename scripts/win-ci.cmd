@echo off
rem Windows self-check: build, run the tests, run "peregrine doctor", optionally boot Android once.
rem After each stage the log is saved in %TEMP%\peregrine-ci-logs. If PEREGRINE_CI_LOG_REMOTE names a git remote
rem (a PRIVATE repository: the logs contain this computer's name and paths), it is also pushed there to the
rem ci-logs/<COMPUTERNAME> branch, so another machine can read the result with "git fetch". This repository is
rem public: the logs are never pushed to it.
rem
rem Usage (from any directory):
rem   scripts\win-ci.cmd            build + doctor + tests
rem   scripts\win-ci.cmd android    then fetch the system image, boot Android (a fresh instance
rem                                 named "ci"), take a screenshot and run "peregrine bench"
rem
rem (Comments are ASCII on purpose: cmd.exe reads batch files in the OEM code page.)
setlocal
cd /d "%~dp0.."
set "LOG=%TEMP%\peregrine-ci.log"
set "OUT=%TEMP%\peregrine-ci-logs"
set "EXE=target\release\peregrine.exe"
set "INST=%LOCALAPPDATA%\Peregrine\instances\ci"
set GIT_TERMINAL_PROMPT=0
set MODE=%1

rem A run that never got to ALL_DONE (a step hung, or the computer restarted) leaves its log behind, and maybe its
rem programs too: a running peregrine.exe would also keep the build below from replacing it. Keep that log and the
rem list of those programs for the next publish, then stop what that run started (nothing outside the CI instances).
if exist "%OUT%" del /q "%OUT%\unfinished*" 2>nul
if exist "%LOG%" call :unfinished

call :build > "%LOG%" 2>&1
call :publish
if /i "%MODE%"=="android" (
  call :gpu >> "%LOG%" 2>&1
  call :publish
)
call :test >> "%LOG%" 2>&1
call :publish
if /i "%MODE%"=="android" (
  call :android >> "%LOG%" 2>&1
  call :publish
  call :player >> "%LOG%" 2>&1
)
echo ALL_DONE %DATE% %TIME%>> "%LOG%"
call :publish
exit /b 0

:build
echo host=%COMPUTERNAME% arch=%PROCESSOR_ARCHITECTURE% started=%DATE% %TIME%
git log --oneline -1
rustc -vV
powershell -NoProfile -Command "$c=Get-CimInstance Win32_Processor; 'cpu=' + $c.Name + ' cores=' + $c.NumberOfCores + ' mhz=' + $c.CurrentClockSpeed + '/' + $c.MaxClockSpeed; $b=Get-CimInstance Win32_Battery; if ($b) { 'battery_status=' + $b.BatteryStatus + ' (2 = on AC power) charge=' + $b.EstimatedChargeRemaining } else { 'battery=none' }; powercfg /getactivescheme; 'overlay=' + (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Power\User\PowerSchemes' -ErrorAction SilentlyContinue).ActiveOverlayAcPowerScheme"
for /f "delims=" %%f in ('dir /s /b "%ProgramFiles(x86)%\Windows Kits\10\Include\WinHvPlatform*.h" 2^>nul') do findstr /n /c:"WHvPartitionPropertyCode" "%%f"
rem What the host GPU path on Windows will need: the GPU and its driver, a Vulkan loader and registered drivers,
rem and the tools to build gfxstream (meson/ninja or cmake, and clang-cl or MSVC).
echo == gpu probe
powershell -NoProfile -Command "Get-CimInstance Win32_VideoController | ForEach-Object { 'gpu=' + $_.Name + ' driver=' + $_.DriverVersion + ' refresh=' + $_.CurrentRefreshRate + ' res=' + $_.CurrentHorizontalResolution + 'x' + $_.CurrentVerticalResolution }; 'vulkan_loader=' + (Test-Path (Join-Path $env:SystemRoot 'System32\vulkan-1.dll')); Get-ItemProperty 'HKLM:\SOFTWARE\Khronos\Vulkan\Drivers' -ErrorAction SilentlyContinue | Out-String; foreach ($t in 'meson','ninja','clang-cl','cl','cmake','python','python3','vulkaninfo') { $c = Get-Command $t -ErrorAction SilentlyContinue; $t + '=' + $(if ($c) { $c.Source } else { 'missing' }) }"
rem What Visual Studio itself brings (cargo already uses its linker): CMake, Ninja and clang-cl are optional
rem components, and the GPU's Vulkan version and driver.
powershell -NoProfile -Command "$vs = & (Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe') -latest -products * -property installationPath; 'vs=' + $vs; foreach ($p in 'VC\Tools\Llvm\ARM64\bin\clang-cl.exe','VC\Tools\Llvm\x64\bin\clang-cl.exe','VC\Tools\Llvm\bin\clang-cl.exe','Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe','Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe') { $p + '=' + (Test-Path (Join-Path $vs $p)) }; 'msvc=' + ((Get-ChildItem (Join-Path $vs 'VC\Tools\MSVC') -Name -ErrorAction SilentlyContinue) -join ',')"
where winget 2>nul
python -m pip --version 2>nul
vulkaninfo --summary 2>nul | findstr /i /c:"apiVersion" /c:"driverVersion" /c:"deviceName" /c:"deviceType" /c:"driverName" /c:"driverInfo" /c:"Vulkan Instance Version"
echo == cargo build --release
cargo build --release
echo BUILD_EXIT=%ERRORLEVEL%
echo == doctor
%EXE% doctor
echo DOCTOR_EXIT=%ERRORLEVEL%
%EXE% doctor --json
echo == hv-bench
%EXE% hv-bench
echo HVBENCH_EXIT=%ERRORLEVEL%
exit /b 0

:gpu
rem Install the way a user would (scripts\install.ps1 -WithGpu into %LOCALAPPDATA%\Peregrine): that builds gfxstream
rem natively with llvm-mingw (scripts\build-gfxstream.ps1). The library is then copied next to
rem target\release\peregrine.exe too, so every boot below uses the GPU through the default --gpu auto.
rem (The first GPU run, with a library cross-compiled on macOS: GLES fill 3221 fps and shader 4696 fps against
rem 188 and 119 with software rendering, touch-to-frame 7.1 ms against 13.4 ms.)
rem Windows PowerShell 5.1 reads BOM-less scripts in the ANSI code page (with 936 the Chinese strings break the parse),
rem but irm keeps a BOM and a BOM at the start of a string breaks [ScriptBlock]::Create and iex. So install.ps1, the
rem script irm downloads, is ASCII only, and install-main.ps1, which it runs from the source tree, has the BOM.
rem Check the irm path, served the way raw.githubusercontent.com serves the script.
echo == powershell
start "" /b python scripts\win-ci-serve.py scripts\install.ps1 47123
ping -n 3 127.0.0.1 >nul
powershell -NoProfile -Command "$s = irm http://127.0.0.1:47123/install.ps1; 'irm first char U+{0:X4}' -f [int]$s[0]; try { [void][ScriptBlock]::Create($s); 'irm then iex: parses' } catch { 'irm then iex: PARSE FAILED' }; 'version ' + $PSVersionTable.PSVersion + ', culture ' + (Get-Culture).Name + ', ansi codepage ' + [Text.Encoding]::Default.CodePage"
echo == install -WithGpu
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\install.ps1 -Edition all -WithGpu
echo INSTALL_EXIT=%ERRORLEVEL%
copy /y "%LOCALAPPDATA%\Peregrine\bin\gfxstream_backend.dll" target\release\gfxstream_backend.dll >nul
echo GFXCOPY_EXIT=%ERRORLEVEL%
%EXE% doctor --json
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\win-ci-shortcut.ps1
exit /b 0

:test
echo == cargo test --workspace
cargo test --workspace
echo TEST_EXIT=%ERRORLEVEL%
exit /b 0

:android
echo == image fetch
%EXE% image fetch
echo FETCH_EXIT=%ERRORLEVEL%
echo == boot
rem A fresh instance every time, so one run cannot be affected by what an earlier one left behind.
if exist "%INST%" rmdir /s /q "%INST%"
set PEREGRINE_MMIO_PROFILE=1
rem PEREGRINE_MMIO_PROFILE: the --stats summary at the end also lists the 30 busiest MMIO addresses.
start "" /b cmd /c "set PEREGRINE_MMIO_PROFILE=1&& %EXE% -v --instance "%INST%" boot --quiet --no-serial-logcat --timeout 900 --stats > "%TEMP%\peregrine-boot.log" 2>&1"
set PEREGRINE_MMIO_PROFILE=
%EXE% --instance "%INST%" wait-boot --timeout 300
echo WAITBOOT_EXIT=%ERRORLEVEL%
rem Windows has no unprivileged ICMP, so ping cannot work there yet: check the network with
rem Android's own validation instead (an HTTP probe over TCP).
%EXE% --instance "%INST%" shell "getprop ro.build.fingerprint; getprop sys.boot_completed; cmd wifi status | grep 'Wifi is'; dumpsys connectivity | grep -m1 -oE 'NetworkAgentInfo.{0,200}' | grep -oE 'VALIDATED|PARTIAL_CONNECTIVITY|NOT_VALIDATED' | head -1"
echo SHELL_EXIT=%ERRORLEVEL%
echo == guest info
%EXE% --instance "%INST%" shell "nproc; grep -m1 -E 'BogoMIPS|Features' /proc/cpuinfo | cut -c1-150; grep -E 'MemTotal|MemFree' /proc/meminfo; head -1 /proc/interrupts | cut -c1-60; grep -E 'arch_timer|IPI0|IPI1' /proc/interrupts | cut -c1-110; ls /sys/block/vda/mq; grep -E ' vd[a-z] ' /proc/diskstats; grep -E '^ctxt' /proc/stat; time sh -c 'i=0; while [ $i -lt 200000 ]; do i=$((i+1)); done'"
%EXE% --instance "%INST%" info
%EXE% --instance "%INST%" shell "dumpsys SurfaceFlinger | grep -m1 GLES: | cut -c1-200"
echo == boot timeline
%EXE% --instance "%INST%" shell "cat /proc/uptime; getprop | grep -E 'boottime.(init|zygote|surfaceflinger|adbd|vold)]'; logcat -d -b events | grep -E 'boot_progress|bootanim' | cut -c1-110"
if not exist "%OUT%" mkdir "%OUT%"
%EXE% --instance "%INST%" screenshot "%OUT%\screen.png"
echo SCREENSHOT_EXIT=%ERRORLEVEL%
call :publish
echo == bench
%EXE% --instance "%INST%" bench
echo BENCH_EXIT=%ERRORLEVEL%
rem The bench above ran with the host boost on its default (auto: one lowest-priority spinner while the VM is
rem busy and the machine is on AC power). Left alone, the VM should go idle and the boost switch itself off.
ping -n 21 127.0.0.1 >nul
echo == boost after 20 s idle
%EXE% --instance "%INST%" info
ping -n 21 127.0.0.1 >nul
echo == boost after 40 s idle
%EXE% --instance "%INST%" info
rem Four guest busy loops for 5 s (20 vCPU-seconds): compare how much of that shows up in the process CPU time
rem (host_cpu_ms, tick-sampled) and in the hypervisor's vCPU runtime counters (vcpu_runtime_ms).
echo == guest busy before
%EXE% --instance "%INST%" info
%EXE% --instance "%INST%" shell "for i in 1 2 3 4; do timeout 5 sh -c 'while :; do :; done' & done; wait"
echo == guest busy after
%EXE% --instance "%INST%" info
call :swipecost "%INST%" 60
%EXE% --instance "%INST%" stop
echo STOP_EXIT=%ERRORLEVEL%
echo == boot log
ping -n 2 127.0.0.1 >nul
type "%TEMP%\peregrine-boot.log"
copy /y "%INST%\logs\hvc0-kernel.log" "%OUT%\kernel.log" >nul
rem Comparison boots, each on its own fresh instance with one experiment variable set.
rem (Earlier runs settled the others: write-through made a fresh boot 31 s instead of 8 s, skipping host flushes
rem and pinning device threads changed nothing, a guest that never WFIs boots 0.5 s faster but burns every core.)
rem The host boost was settled the same way: off, a fresh boot took 13.5-14.7 s instead of 7.8 s.
rem So was the refresh rate with software rendering: 120 Hz gave no faster touch-to-frame (15.6 ms vs 13.3 ms)
rem and cost about a fifth more guest CPU for the same swipes, so software rendering stays at 60 Hz.
call :cmpboot base PEREGRINE_CI 1 --no-serial-logcat
exit /b 0

rem call :swipecost "INSTANCE" NAME  -- 40 swipes; info before and after (frames, host_cpu_ms, vcpu_runtime_ms).
:swipecost
echo == swipe cost %2 before
%EXE% --instance %1 info
for /l %%i in (1,1,20) do (
  %EXE% --instance %1 swipe 360 1100 360 300 --ms 250 >nul
  %EXE% --instance %1 swipe 360 300 360 1100 --ms 250 >nul
)
echo == swipe cost %2 after
%EXE% --instance %1 info
exit /b 0

rem The player as a user starts it (the installed copy, with gfxstream next to it), drawing straight into its window.
rem The window shows up on this computer's screen for about two minutes.
:player
echo == player
set "PLAYER=%LOCALAPPDATA%\Peregrine\bin\peregrine-player.exe"
set "INSTP=%LOCALAPPDATA%\Peregrine\instances\ci-player"
if exist "%INSTP%" rmdir /s /q "%INSTP%"
rem The launcher page drawn to a PNG (with this system's Chinese font), pushed with the log for a look.
rem The player is a GUI program: start /wait, or cmd does not wait for it.
start /wait "" "%PLAYER%" --instance "%INSTP%" --launcher-png "%OUT%\launcher.png"
echo LAUNCHER_PNG_EXIT=%ERRORLEVEL%
rem Open it the way a user does: the launcher page, then the player window on the same event loop, with the
rem default settings ("auto" clarity from this screen's size and scaling). PEREGRINE_LAUNCHER_AUTOSTART presses
rem "quick start" after two frames.
set PEREGRINE_LAUNCHER_AUTOSTART=1
start "" /b cmd /c ""%PLAYER%" -v --launcher --instance "%INSTP%" > "%TEMP%\peregrine-player.log" 2>&1"
set PEREGRINE_LAUNCHER_AUTOSTART=
%EXE% --instance "%INSTP%" wait-boot --no-network --timeout 180
echo PLAYER_WAITBOOT_EXIT=%ERRORLEVEL%
%EXE% --instance "%INSTP%" info
type "%INSTP%\player.json"
call :publish
ping -n 4 127.0.0.1 >nul
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\win-ci-capture.ps1 -Process peregrine-player -Out "%OUT%\player"
echo PLAYER_CAPTURE_EXIT=%ERRORLEVEL%
rem Touch-to-frame here is slower than in the headless bench above (20 ms against 7-12 ms in run 14) because the
rem instance is fresh: Android is still compiling in the background. The same fresh instance booted headless
rem measured 20.6 ms, and the player a minute later 19.9 ms, so the window costs nothing measurable.
echo == player bench
%EXE% --instance "%INSTP%" bench
echo PLAYER_BENCH_EXIT=%ERRORLEVEL%
call :swipecost "%INSTP%" player
%EXE% --instance "%INSTP%" stop
echo PLAYER_STOP_EXIT=%ERRORLEVEL%
ping -n 4 127.0.0.1 >nul
tasklist /fi "imagename eq peregrine-player.exe" | findstr /i /c:"peregrine-player" >nul && echo PLAYER_STILL_RUNNING
echo == player log
type "%TEMP%\peregrine-player.log"
exit /b 0

:unfinished
findstr /c:"ALL_DONE" "%LOG%" >nul && exit /b 0
if not exist "%OUT%" mkdir "%OUT%"
copy /y "%LOG%" "%OUT%\unfinished.log" >nul
rem Everything except this run itself (this cmd and the processes above it) that mentions this script or a CI instance.
powershell -NoProfile -ExecutionPolicy Bypass -Command "$all = Get-CimInstance Win32_Process; $mine = @(); $id = $PID; while ($id -and $mine -notcontains $id) { $mine += $id; $id = ($all | Where-Object ProcessId -eq $id).ParentProcessId }; $old = @($all | Where-Object { $mine -notcontains $_.ProcessId -and ($_.CommandLine -like '*win-ci*' -or $_.CommandLine -match 'instances\\ci') }); 'peregrine processes:'; $all | Where-Object Name -like 'peregrine*' | Format-List ProcessId,ParentProcessId,Name,CreationDate,CommandLine | Out-String -Width 400; 'left by the unfinished run: ' + $old.Count; $old | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue; 'stopped ' + $_.ProcessId + ' ' + $_.Name }" > "%OUT%\unfinished-processes.txt" 2>&1
exit /b 0

:publish
if not exist "%OUT%\.git" git init -q "%OUT%"
copy /y "%LOG%" "%OUT%\ci.log" >nul
git -C "%OUT%" add -A
git -C "%OUT%" -c user.name=peregrine-ci -c user.email=peregrine-ci@users.noreply.github.com commit -q -m "%COMPUTERNAME% %DATE% %TIME%" >nul 2>&1
if defined PEREGRINE_CI_LOG_REMOTE git -C "%OUT%" push -q --force "%PEREGRINE_CI_LOG_REMOTE%" HEAD:refs/heads/ci-logs/%COMPUTERNAME% >nul 2>&1
exit /b 0

rem call :cmpboot NAME VARIABLE VALUE [BOOT ARGS, e.g. --no-serial-logcat]  -- boot a fresh instance with VARIABLE=VALUE,
rem then boot the same instance three more times (what a user sees every day after the first boot;
rem three because one boot on a machine somebody is using is too noisy to compare).
rem Prints boot timing, guest disk stats and the VMM's own counters for each.
:cmpboot
set "INSTX=%LOCALAPPDATA%\Peregrine\instances\ci-%1"
if exist "%INSTX%" rmdir /s /q "%INSTX%"
echo == boot %1 fresh
set "ITER=fresh"
call :oneboot %1 %2 %3 %4 %5
for %%n in (1 2 3) do (
  echo == boot %1 again %%n
  set "ITER=%%n"
  call :oneboot %1 %2 %3 %4 %5
)
exit /b 0

:oneboot
start "" /b cmd /c "set %2=%3&& %EXE% --instance "%INSTX%" boot %4 %5 --quiet --cmdline "log_buf_len=4M %CI_CMDLINE%" --timeout 300 > "%TEMP%\peregrine-boot-%1-%RANDOM%.log" 2>&1"
%EXE% --instance "%INSTX%" wait-boot --timeout 300
%EXE% --instance "%INSTX%" shell "logcat -d -b events | grep -E 'boot_progress_|sf_stop_bootanim' | cut -c19-110; getprop | grep -E 'ro.boottime.(init|vold|zygote|adbd)]'; grep -E ' vda ' /proc/diskstats; echo MSI_VECTORS $(grep -c MSI /proc/interrupts); grep -E 'virtio0' /proc/interrupts | tr -s ' ' | cut -c1-120"
rem Full kernel log with timestamps (the big buffer keeps it from wrapping), one file per boot.
%EXE% --instance "%INSTX%" shell dmesg > "%OUT%\dmesg-%1-%ITER%.txt"
%EXE% --instance "%INSTX%" info | findstr /c:"_ns" /c:"requests" /c:"wakeups" /c:"irqs" /c:"exits" /c:"writes" /c:"flushes"
set "SAMPLED="
if "%2"=="PEREGRINE_PC_SAMPLE_US" set "SAMPLED=1"
if defined PEREGRINE_PC_SAMPLE_US set "SAMPLED=1"
if defined SAMPLED %EXE% --instance "%INSTX%" pc-report --top 25 > "%OUT%\pc-report-%1-%ITER%.txt" 2>&1
%EXE% --instance "%INSTX%" stop
ping -n 2 127.0.0.1 >nul
exit /b 0
