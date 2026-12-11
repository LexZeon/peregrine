@echo off
rem Windows self-check: build, run the tests, run "peregrine doctor", optionally boot Android once.
rem After each stage the log is pushed to the ci-logs/<COMPUTERNAME> branch of this repository,
rem so another machine can read the result with "git fetch".
rem
rem Usage (from any directory):
rem   scripts\win-ci.cmd            build + doctor + tests
rem   scripts\win-ci.cmd android    then fetch the system image, boot Android (a fresh instance
rem                                 named "ci"), take a screenshot and run "peregrine bench"
rem
rem The log branches are a development aid. They contain this computer's name and paths:
rem delete them before the repository is made public.
rem (Comments are ASCII on purpose: cmd.exe reads batch files in the OEM code page.)
setlocal
cd /d "%~dp0.."
set "LOG=%TEMP%\peregrine-ci.log"
set "OUT=%TEMP%\peregrine-ci-logs"
set "EXE=target\release\peregrine.exe"
set "INST=%LOCALAPPDATA%\Peregrine\instances\ci"
set GIT_TERMINAL_PROMPT=0
set MODE=%1

call :build > "%LOG%" 2>&1
call :publish
call :test >> "%LOG%" 2>&1
call :publish
if /i "%MODE%"=="android" (
  call :android >> "%LOG%" 2>&1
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
echo == cargo build --release
cargo build --release
echo BUILD_EXIT=%ERRORLEVEL%
echo == doctor
%EXE% doctor
echo DOCTOR_EXIT=%ERRORLEVEL%
%EXE% doctor --json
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
start "" /b cmd /c "%EXE% -v --instance "%INST%" boot --quiet --no-serial-logcat --timeout 900 --stats > "%TEMP%\peregrine-boot.log" 2>&1"
set PEREGRINE_MMIO_PROFILE=
%EXE% --instance "%INST%" wait-boot --timeout 300
echo WAITBOOT_EXIT=%ERRORLEVEL%
rem Windows has no unprivileged ICMP, so ping cannot work there yet: check the network with
rem Android's own validation instead (an HTTP probe over TCP).
%EXE% --instance "%INST%" shell "getprop ro.build.fingerprint; getprop sys.boot_completed; cmd wifi status | grep 'Wifi is'; dumpsys connectivity | grep -m1 -oE 'NetworkAgentInfo.{0,200}' | grep -oE 'VALIDATED|PARTIAL_CONNECTIVITY|NOT_VALIDATED' | head -1"
echo SHELL_EXIT=%ERRORLEVEL%
echo == guest info
%EXE% --instance "%INST%" shell "nproc; grep -m1 -E 'BogoMIPS|Features' /proc/cpuinfo | cut -c1-150; grep -E 'MemTotal|MemFree' /proc/meminfo; head -1 /proc/interrupts | cut -c1-60; grep -E 'arch_timer|IPI0|IPI1' /proc/interrupts | cut -c1-110; grep -m1 Features /proc/cpuinfo; grep . /sys/devices/system/cpu/vulnerabilities/spec* | cut -c1-120; dmesg | grep -iE 'spectre|ssbd|bhb|mitigat|smccc' | head -8 | cut -c1-150"
echo == boot timeline
%EXE% --instance "%INST%" shell "cat /proc/uptime; getprop | grep -E 'boottime.(init|zygote|surfaceflinger|adbd|vold)]'; logcat -d -b events | grep -E 'boot_progress|bootanim' | cut -c1-110"
if not exist "%OUT%" mkdir "%OUT%"
%EXE% --instance "%INST%" screenshot "%OUT%\screen.png"
echo SCREENSHOT_EXIT=%ERRORLEVEL%
call :publish
echo == bench
%EXE% --instance "%INST%" bench
echo BENCH_EXIT=%ERRORLEVEL%
%EXE% --instance "%INST%" stop
echo STOP_EXIT=%ERRORLEVEL%
echo == boot log
ping -n 2 127.0.0.1 >nul
type "%TEMP%\peregrine-boot.log"
copy /y "%INST%\logs\hvc0-kernel.log" "%OUT%\kernel.log" >nul
rem Same fresh-instance boot with 8 vCPUs, to see how boot time scales with cores here.
echo == boot cpus8
set "INST8=%LOCALAPPDATA%\Peregrine\instances\ci8"
if exist "%INST8%" rmdir /s /q "%INST8%"
start "" /b cmd /c "%EXE% --instance "%INST8%" boot --cpus 8 --quiet --no-serial-logcat --timeout 300 > "%TEMP%\peregrine-boot8.log" 2>&1"
%EXE% --instance "%INST8%" wait-boot --timeout 300
%EXE% --instance "%INST8%" shell "nproc; logcat -d -b events | grep -E 'boot_progress_start|sf_stop_bootanim' | cut -c1-110"
%EXE% --instance "%INST8%" stop
rem Experiment: same security domain as the process (no side-channel flushes on VM entry/exit).
echo == boot ssd0
set "INST9=%LOCALAPPDATA%\Peregrine\instances\ci9"
if exist "%INST9%" rmdir /s /q "%INST9%"
start "" /b cmd /c "set PEREGRINE_WHPX_SSD=0&& %EXE% -v --instance "%INST9%" boot --quiet --no-serial-logcat --timeout 300 > "%TEMP%\peregrine-boot9.log" 2>&1"
%EXE% --instance "%INST9%" wait-boot --timeout 300
%EXE% --instance "%INST9%" push tools\guest-probe\guest-probe /data/local/tmp/guest-probe
%EXE% --instance "%INST9%" shell "logcat -d -b events | grep -E 'boot_progress_start|sf_stop_bootanim' | cut -c1-110; chmod 755 /data/local/tmp/guest-probe; /data/local/tmp/guest-probe"
%EXE% --instance "%INST9%" bench --json > "%TEMP%\peregrine-bench9.json"
findstr /c:"exit_round_trip" /c:"touch_to_frame" /c:"disk_random_read_us" /c:"guest_" /c:"cpu_loop_ms" /c:"memory_" "%TEMP%\peregrine-bench9.json"
%EXE% --instance "%INST9%" stop
ping -n 2 127.0.0.1 >nul
type "%TEMP%\peregrine-boot9.log"
exit /b 0

:publish
for /f "delims=" %%u in ('git config --get remote.origin.url') do set "REMOTE=%%u"
if not exist "%OUT%\.git" git init -q "%OUT%"
copy /y "%LOG%" "%OUT%\ci.log" >nul
git -C "%OUT%" add -A
git -C "%OUT%" -c user.name=peregrine-ci -c user.email=peregrine-ci@users.noreply.github.com commit -q -m "%COMPUTERNAME% %DATE% %TIME%" >nul 2>&1
git -C "%OUT%" push -q --force "%REMOTE%" HEAD:refs/heads/ci-logs/%COMPUTERNAME% >nul 2>&1
exit /b 0
