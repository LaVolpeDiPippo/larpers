@echo off
setlocal
powershell.exe -NoProfile -ExecutionPolicy Bypass -STA -File "%~dp0Start-Larp.ps1"
if errorlevel 1 (
  echo.
  echo LARP Launcher could not start. Check that Windows PowerShell 5.1 is installed.
  pause
)
