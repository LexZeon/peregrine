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
echo == hv-bench
%EXE% hv-bench
echo HVBENCH_EXIT=%ERRORLEVEL%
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
echo == boot timeline
%EXE% --instance "%INST%" shell "cat /proc/uptime; getprop | grep -E 'boottime.(init|zygote|surfaceflinger|adbd|vold)]'; logcat -d -b events | grep -E 'boot_progress|bootanim' | cut -c1-110"
if not exist "%OUT%" mkdir "%OUT%"
%EXE% --instance "%INST%" screenshot "%OUT%\screen.png"
echo SCREENSHOT_EXIT=%ERRORLEVEL%
call :publish
echo == bench
%EXE% --instance "%INST%" bench
echo BENCH_EXIT=%ERRORLEVEL%
rem Same bench with idle host cores kept busy at the lowest priority: if waking a vCPU out of WFI is slow because
rem its host core sank into a deep idle state, the disk random read and the short guest sleep get faster here.
echo == bench host-spin
%EXE% --instance "%INST%" bench --host-spin 16
%EXE% --instance "%INST%" stop
echo STOP_EXIT=%ERRORLEVEL%
echo == boot log
ping -n 2 127.0.0.1 >nul
type "%TEMP%\peregrine-boot.log"
copy /y "%INST%\logs\hvc0-kernel.log" "%OUT%\kernel.log" >nul
rem Comparison boots, each on its own fresh instance with one experiment variable set.
call :cmpboot base PEREGRINE_CI 1 --no-serial-logcat
rem Same again with the vCPU PC sampler on (1 kHz per vCPU); pc-report-pcs-*.txt say where the guest spends its time.
call :cmpboot pcs PEREGRINE_PC_SAMPLE_US 1000 --no-serial-logcat
rem Sampled again with the device threads pinned to the performance cores next to the vCPUs, as before:
rem compare how often vCPUs fail to answer the sampler (their host thread is not running).
set "PEREGRINE_PC_SAMPLE_US=1000"
call :cmpboot pcspin PEREGRINE_IO_PERF 2 --no-serial-logcat
set "PEREGRINE_PC_SAMPLE_US="
rem Guest FLUSH completes without a host flush (experiment only): how much of the boot waits on flushing.
call :cmpboot noflush PEREGRINE_BLK_FLUSH 0 --no-serial-logcat
rem Writable disks write through, so the 4 queue workers land their writes in parallel instead of a flush doing it serially.
call :cmpboot through PEREGRINE_WRITE_THROUGH 1 --no-serial-logcat
rem Guest idles by spinning instead of WFI (burns every vCPU core; experiment only): the upper bound on what
rem slow wakeups out of WFI cost.
set "CI_CMDLINE=nohlt"
call :cmpboot nohlt PEREGRINE_CI 1 --no-serial-logcat
set "CI_CMDLINE="
exit /b 0

:publish
for /f "delims=" %%u in ('git config --get remote.origin.url') do set "REMOTE=%%u"
if not exist "%OUT%\.git" git init -q "%OUT%"
copy /y "%LOG%" "%OUT%\ci.log" >nul
git -C "%OUT%" add -A
git -C "%OUT%" -c user.name=peregrine-ci -c user.email=peregrine-ci@users.noreply.github.com commit -q -m "%COMPUTERNAME% %DATE% %TIME%" >nul 2>&1
git -C "%OUT%" push -q --force "%REMOTE%" HEAD:refs/heads/ci-logs/%COMPUTERNAME% >nul 2>&1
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
