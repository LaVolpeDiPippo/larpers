@echo off
setlocal EnableExtensions
title Build LARP Tauri Launcher

cd /d "%~dp0"
if errorlevel 1 (
  echo [ERRORE] Impossibile accedere alla cartella del launcher.
  pause
  exit /b 1
)

echo.
echo ==========================================
echo       LARP - Compilazione launcher Tauri
echo ==========================================
echo.

where node >nul 2>&1
if errorlevel 1 (
  echo [ERRORE] Node.js non e' installato o non e' nel PATH.
  echo Installa Node.js LTS da https://nodejs.org/ e riapri questo file.
  pause
  exit /b 1
)

where cargo >nul 2>&1
if errorlevel 1 (
  echo [ERRORE] Rust/Cargo non e' installato o non e' nel PATH.
  echo Installa Rust da https://rustup.rs/ e riapri questo file.
  pause
  exit /b 1
)

set "PNPM_CMD=pnpm"
where pnpm >nul 2>&1
if errorlevel 1 (
  where corepack >nul 2>&1
  if errorlevel 1 (
    echo [ERRORE] pnpm e Corepack non sono disponibili.
    echo Installa pnpm 10 oppure una versione LTS di Node.js con Corepack.
    pause
    exit /b 1
  )
  set "PNPM_CMD=corepack pnpm@10"
)

echo [1/3] Verifica e installazione dipendenze frontend...
call %PNPM_CMD% install --frozen-lockfile
if errorlevel 1 (
  echo.
  echo [ERRORE] Installazione dipendenze non riuscita.
  echo Controlla la connessione e la versione di Node.js/pnpm.
  pause
  exit /b 1
)

echo.
echo [2/3] Compilazione frontend e launcher Tauri...
call %PNPM_CMD% tauri build
if errorlevel 1 (
  echo.
  echo [ERRORE] Compilazione Tauri non riuscita.
  echo Controlla il messaggio di errore qui sopra.
  pause
  exit /b 1
)

echo.
echo [3/3] Compilazione completata.
echo.
echo Eseguibile previsto:
echo %~dp0src-tauri\target\release\larp-launcher.exe
echo.
echo Nota: la posizione esatta dell'eseguibile dipende dal target Cargo configurato.
echo.
pause
exit /b 0
