@echo off
REM ============================================================
REM   AgentWork Desktop - reproducible build entry (ASCII only)
REM   Usage:
REM     scripts\build-desktop.bat                 -> release exe (no installer)
REM     set AW_DESKTOP_BUNDLES=nsis && scripts\build-desktop.bat
REM   Cold start: installs workspace deps via pnpm when missing.
REM ============================================================
setlocal EnableExtensions

cd /d "%~dp0.."
set "ROOT=%CD%"

echo [1/5] Checking toolchain...
where cargo >nul 2>&1
if errorlevel 1 (
  if defined CARGO_HOME if exist "%CARGO_HOME%\bin\cargo.exe" set "PATH=%CARGO_HOME%\bin;%PATH%"
)
if not defined CARGO_BUILD_JOBS set "CARGO_BUILD_JOBS=1"
where cargo >nul 2>&1
if errorlevel 1 (
  echo [FAIL] cargo not found. Install Rust 1.85+ or set CARGO_HOME.
  exit /b 1
)
where node >nul 2>&1
if errorlevel 1 (
  echo [FAIL] node not found.
  exit /b 1
)
where pnpm >nul 2>&1
if errorlevel 1 (
  echo [FAIL] pnpm not found. Install pnpm 9+ ^(corepack enable pnpm^).
  exit /b 1
)
echo [OK] cargo / node / pnpm ready, CARGO_BUILD_JOBS=%CARGO_BUILD_JOBS%

echo [2/5] Building desktop frontend (generates .build-version)...
if not exist "apps\desktop\node_modules" (
  echo [2.1/5] Installing workspace deps: pnpm install --frozen-lockfile
  call pnpm install --frozen-lockfile
  if errorlevel 1 (
    echo [FAIL] pnpm install failed.
    exit /b 1
  )
)
call pnpm --filter @aw/desktop build
if errorlevel 1 (
  echo [FAIL] frontend build failed.
  exit /b 1
)

set "BUNDLES=%AW_DESKTOP_BUNDLES%"
if not defined BUNDLES (
  echo [3/5] Building release exe ^(cargo build --release -p aw-desktop^)...
  call cargo build --release -p aw-desktop
  if errorlevel 1 (
    echo [FAIL] release build failed.
    exit /b 1
  )
) else (
  echo [3/5] Building installer bundle ^(%BUNDLES%^)...
  call npx tauri build --bundles %BUNDLES%
  if errorlevel 1 (
    echo [FAIL] tauri build failed.
    exit /b 1
  )
)

echo [4/5] Locating executable...
set "EXE="
if defined CARGO_TARGET_DIR (
  if exist "%CARGO_TARGET_DIR%\release\aw-desktop.exe" set "EXE=%CARGO_TARGET_DIR%\release\aw-desktop.exe"
) else (
  if exist "target\release\aw-desktop.exe" set "EXE=target\release\aw-desktop.exe"
  if not defined EXE if exist "apps\desktop\src-tauri\target\release\aw-desktop.exe" set "EXE=apps\desktop\src-tauri\target\release\aw-desktop.exe"
)
if not defined EXE (
  echo [FAIL] aw-desktop.exe not found ^(looked in CARGO_TARGET_DIR\release or target\release^).
  exit /b 1
)
echo [OK] %EXE%

echo [5/5] Verifying release artifact...
python -X utf8 scripts\verify_desktop_release.py --exe "%EXE%"
if errorlevel 1 (
  echo [FAIL] release verification failed.
  exit /b 1
)
echo [DONE] Desktop build ready: %ROOT%\%EXE%
endlocal
exit /b 0
