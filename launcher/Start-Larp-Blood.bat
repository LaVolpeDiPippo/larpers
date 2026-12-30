@echo off
setlocal
set "LARP_BLOOD_IMDCT=1"
set "LARP_BLOOD_DLL=%~dp0..\target\release\larp_blood.dll"
set "LARP_BLOOD_ZEN5_DLL=%~dp0..\target\release\larp_blood_znver5.dll"
if not exist "%LARP_BLOOD_DLL%" (
  echo Blood backend not found: "%LARP_BLOOD_DLL%"
  echo Build it first with: powershell -ExecutionPolicy Bypass -File build.ps1 -Zen5 -Blood
  pause
  exit /b 1
)
call "%~dp0Start-Larp.bat"
exit /b %ERRORLEVEL%
