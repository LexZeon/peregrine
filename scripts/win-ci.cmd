@echo off
rem Windows self-check: build, run the tests, run "peregrine doctor", optionally boot Android once.
rem After each stage the log is pushed to the ci-logs/<COMPUTERNAME> branch of this repository,
rem so another machine can read the result with "git fetch".
rem
rem Usage (from any directory):
rem   scripts\win-ci.cmd            build + doctor + tests
rem   scripts\win-ci.cmd android    then fetch the system image, boot Android and take a screenshot
rem
rem The log branches are a development aid. They contain this computer's name and paths:
rem delete them before the repository is made public.
rem (Comments are ASCII on purpose: cmd.exe reads batch files in the OEM code page.)
setlocal
cd /d "%~dp0.."
set "LOG=%TEMP%\peregrine-ci.log"
set "OUT=%TEMP%\peregrine-ci-logs"
set "EXE=target\release\peregrine.exe"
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
start "" /b cmd /c "%EXE% boot --quiet --no-serial-logcat --timeout 150 --stats > "%TEMP%\peregrine-boot.log" 2>&1"
%EXE% wait-boot --timeout 140
echo WAITBOOT_EXIT=%ERRORLEVEL%
%EXE% shell "getprop ro.build.fingerprint; getprop sys.boot_completed; cmd wifi status | grep 'Wifi is'; ping -c 2 -W 3 1.1.1.1 | tail -2"
echo SHELL_EXIT=%ERRORLEVEL%
if not exist "%OUT%" mkdir "%OUT%"
%EXE% screenshot "%OUT%\screen.png"
echo SCREENSHOT_EXIT=%ERRORLEVEL%
%EXE% stop
echo == boot log
ping -n 3 127.0.0.1 >nul
type "%TEMP%\peregrine-boot.log"
exit /b 0

:publish
for /f "delims=" %%u in ('git config --get remote.origin.url') do set "REMOTE=%%u"
if not exist "%OUT%\.git" git init -q "%OUT%"
copy /y "%LOG%" "%OUT%\ci.log" >nul
git -C "%OUT%" add -A
git -C "%OUT%" -c user.name=peregrine-ci -c user.email=peregrine-ci@users.noreply.github.com commit -q -m "%COMPUTERNAME% %DATE% %TIME%" >nul 2>&1
git -C "%OUT%" push -q --force "%REMOTE%" HEAD:refs/heads/ci-logs/%COMPUTERNAME% >nul 2>&1
exit /b 0
