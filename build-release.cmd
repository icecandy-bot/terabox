@echo off
REM One-click build: compiles both executables and packs them, together with
REM the source tree, into a single zip file.
REM
REM This launcher is intentionally ASCII-only (no Chinese characters) so that
REM cmd.exe can parse it under any code page. All the work is done by
REM build-release.ps1, which is saved as UTF-8 with BOM.
REM
REM Requirements: Rust (MSVC toolchain), Visual Studio Build Tools (Desktop C++)
REM and the WinFsp SDK/runtime (https://winfsp.dev).

setlocal
cd /d "%~dp0"

where powershell >nul 2>nul
if errorlevel 1 (
    echo [ERROR] Windows PowerShell was not found.
    echo         Build manually instead: cargo build --release
    pause
    exit /b 1
)

powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0build-release.ps1" %*
set "RC=%ERRORLEVEL%"

echo.
if not "%RC%"=="0" (
    echo [ERROR] Build failed with exit code %RC%. Read the messages above.
) else (
    echo [OK] Package written next to this file: TeraBoxDriveAgent-windows-x64-v*.zip
)
pause
exit /b %RC%
