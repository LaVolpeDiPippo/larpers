@echo off
setlocal
cd /d "%~dp0.."
set "TAURI_LAUNCHER="

for %%P in (
  "%~dp0larp-launcher.exe"
  "%~dp0src-tauri\target\release\larp-launcher.exe"
  "%~dp0..\target\release\larp-launcher.exe"
) do (
  if not defined TAURI_LAUNCHER if exist "%%~fP" set "TAURI_LAUNCHER=%%~fP"
)

if defined TAURI_LAUNCHER (
  start "" "%TAURI_LAUNCHER%"
  exit /b 0
)

echo [INFO] Tauri launcher not found. Starting the PowerShell compatibility launcher.
powershell.exe -NoProfile -ExecutionPolicy Bypass -STA -File "%~dp0Start-Larp.ps1"
if errorlevel 1 (
  echo.
  echo LARP Launcher could not start. Check that Windows PowerShell 5.1 is installed.
  pause
)
