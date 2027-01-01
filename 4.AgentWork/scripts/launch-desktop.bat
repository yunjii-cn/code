@echo off
REM ============================================================
REM   AgentWork Desktop - launcher module entry (ASCII only)
REM   Contract: 4.AgentWork/yunjii.module.json (launch.args uses
REM             path relative to the cloned git repository root)
REM   Resolve order for aw-desktop.exe:
REM     1. AW_DESKTOP_EXE env override (prebuilt reuse / CI / tests)
REM     2. CARGO_TARGET_DIR\release when caller redirected target
REM     3. repo-local release / debug / nested src-tauri target
REM     4. cold start: pnpm install (if deps missing) + build script
REM   start /wait keeps cmd.exe alive as the supervised parent,
REM   so launcher stop (taskkill /F /T) cleans the whole tree.
REM   UM credentials: launcher injects MAYHUB_UM_* env into this
REM     process; start /wait inherits the env to aw-desktop.exe.
REM ============================================================
setlocal EnableExtensions

cd /d "%~dp0.."
set "ROOT=%CD%"

set "EXE="
if defined AW_DESKTOP_EXE if exist "%AW_DESKTOP_EXE%" set "EXE=%AW_DESKTOP_EXE%"
if not defined EXE if defined CARGO_TARGET_DIR if exist "%CARGO_TARGET_DIR%\release\aw-desktop.exe" set "EXE=%CARGO_TARGET_DIR%\release\aw-desktop.exe"
if not defined EXE if not defined CARGO_TARGET_DIR if exist "target\release\aw-desktop.exe" set "EXE=target\release\aw-desktop.exe"
if not defined EXE if not defined CARGO_TARGET_DIR if exist "target\debug\aw-desktop.exe" set "EXE=target\debug\aw-desktop.exe"
if not defined EXE if not defined CARGO_TARGET_DIR if exist "apps\desktop\src-tauri\target\release\aw-desktop.exe" set "EXE=apps\desktop\src-tauri\target\release\aw-desktop.exe"

if not defined EXE (
  echo [AW] aw-desktop.exe not found; cold-start build
  echo [AW] first cold release build uses LTO and can take 10+ minutes;
  echo [AW] progress is mirrored to the launcher instance logs ^(launcher.instance.logs^).
  where pnpm >nul 2>&1
  if errorlevel 1 (
    echo [FAIL] pnpm not found. Install pnpm 9+ ^(corepack enable pnpm^) or set AW_DESKTOP_EXE.
    exit /b 1
  )
  if not exist "apps\desktop\node_modules" (
    echo [AW] installing workspace deps: pnpm install --frozen-lockfile
    call pnpm install --frozen-lockfile
    if errorlevel 1 (
      echo [FAIL] pnpm install failed.
      exit /b 1
    )
  )
  call scripts\build-desktop.bat
  if errorlevel 1 (
    echo [FAIL] AW desktop build failed. Need Rust 1.85+ and Node 20+.
    exit /b 1
  )
  if defined CARGO_TARGET_DIR if exist "%CARGO_TARGET_DIR%\release\aw-desktop.exe" set "EXE=%CARGO_TARGET_DIR%\release\aw-desktop.exe"
  if not defined EXE if not defined CARGO_TARGET_DIR if exist "target\release\aw-desktop.exe" set "EXE=target\release\aw-desktop.exe"
)

if not defined EXE (
  echo [FAIL] aw-desktop.exe still not found after build.
  exit /b 1
)

echo [AW] Launching %ROOT%\%EXE%
start /wait "" "%EXE%" %*
set "RC=%ERRORLEVEL%"
endlocal & exit /b %RC%
