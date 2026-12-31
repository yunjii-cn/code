@echo off
REM ============================================================
REM   AgentWork Desktop - launcher module entry (ASCII only)
REM   Contract: 4.AgentWork/yunjii.module.json (launch.args uses
REM             path relative to the cloned git repository root)
REM   Behavior:
REM     1. Reuse existing aw-desktop.exe (release / debug / src-tauri)
REM     2. Build release via scripts\build-desktop.bat if missing
REM     3. start /wait keeps cmd.exe alive as the supervised parent,
REM        so launcher stop (taskkill /F /T) cleans the whole tree
REM   UM credentials: launcher injects MAYHUB_UM_* env into this
REM     process; start /wait inherits the env to aw-desktop.exe.
REM ============================================================
setlocal EnableExtensions

cd /d "%~dp0.."
set "ROOT=%CD%"

set "EXE="
if exist "target\release\aw-desktop.exe" set "EXE=target\release\aw-desktop.exe"
if not defined EXE if exist "target\debug\aw-desktop.exe" set "EXE=target\debug\aw-desktop.exe"
if not defined EXE if exist "apps\desktop\src-tauri\target\release\aw-desktop.exe" set "EXE=apps\desktop\src-tauri\target\release\aw-desktop.exe"

if not defined EXE (
  echo [AW] aw-desktop.exe not found; building release via scripts\build-desktop.bat
  call scripts\build-desktop.bat
  if errorlevel 1 (
    echo [FAIL] AW desktop build failed. Need Rust 1.85+ and Node.
    exit /b 1
  )
  if exist "target\release\aw-desktop.exe" set "EXE=target\release\aw-desktop.exe"
)

if not defined EXE (
  echo [FAIL] aw-desktop.exe still not found after build.
  exit /b 1
)

echo [AW] Launching %ROOT%\%EXE%
start /wait "" "%EXE%" %*
set "RC=%ERRORLEVEL%"
endlocal & exit /b %RC%
