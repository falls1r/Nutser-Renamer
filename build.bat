@echo off
setlocal
cd /d "%~dp0"

echo Building Nutser Renamer (release)...
cargo build --release
if errorlevel 1 (
    echo.
    echo Build failed.
    pause
    exit /b 1
)

echo.
echo Build complete:
echo   %~dp0target\release\nutser-renamer.exe
echo.
pause
