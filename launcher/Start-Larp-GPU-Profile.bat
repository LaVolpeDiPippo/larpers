@echo off
setlocal
rem Enable per-draw / dispatch GPU timestamps for one diagnostic gameplay session.
rem DRED is also enabled by the normal launcher; set it here for clarity and portability.
set "LARP_CARD_TIMES=1"
set "LARP_D3D12_DRED=1"
set "LARP_SESSION_WATCH=1"
call "%~dp0Start-Larp.bat"
exit /b %ERRORLEVEL%
