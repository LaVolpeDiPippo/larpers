#requires -Version 5.1
[CmdletBinding()]
param(
    [switch]$Zen5,
    [switch]$Blood
)

$ErrorActionPreference = 'Stop'

if ($env:OS -ne 'Windows_NT') {
    throw 'LARP Windows build requires Windows and the MSVC toolchain.'
}
if (-not [Environment]::Is64BitProcess) {
    throw 'Open 64-bit Windows PowerShell 5.1 and run this script again.'
}
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw 'Cargo non è disponibile. Installa prima Rust tramite https://rustup.rs/ e riapri PowerShell.'
}

$repo = (Get-Item -LiteralPath $PSScriptRoot).FullName
$ensureMsvc = Join-Path $repo 'scripts\ensure-msvc-buildtools.ps1'
if (-not (Test-Path -LiteralPath $ensureMsvc -PathType Leaf)) {
    throw "Prerequisite installer not found: $ensureMsvc"
}

# Installs missing compiler components with a UAC prompt; the actual build
# remains in the current, non-elevated PowerShell session.
& $ensureMsvc

$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$vcComponent = 'Microsoft.VisualStudio.Component.VC.Tools.x86.x64'
$sdkComponent = 'Microsoft.VisualStudio.Component.Windows11SDK.26100'
$vsInstance = @(& $vswhere -latest -products '*' -requires $vcComponent $sdkComponent -property installationPath 2>$null)
if ($LASTEXITCODE -ne 0 -or $vsInstance.Count -eq 0 -or [string]::IsNullOrWhiteSpace([string]$vsInstance[0])) {
    throw 'Non trovo un''installazione MSVC completa dopo il controllo dei prerequisiti.'
}

$vsDevCmd = Join-Path ([string]$vsInstance[0]).Trim() 'Common7\Tools\VsDevCmd.bat'
if (-not (Test-Path -LiteralPath $vsDevCmd -PathType Leaf)) {
    throw "VsDevCmd.bat non trovato: $vsDevCmd"
}

if ($Zen5) {
    $zen5Script = Join-Path $repo 'scripts\build-zen5.ps1'
    if (-not (Test-Path -LiteralPath $zen5Script -PathType Leaf)) {
        throw "Zen 5 build script not found: $zen5Script"
    }
    $buildCommand = 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "{0}"' -f $zen5Script
}
else {
    $buildCommand = 'cargo build --release -p larp'
}

if ($Blood) {
    $bloodScript = Join-Path $repo 'scripts\build-blood.ps1'
    if (-not (Test-Path -LiteralPath $bloodScript -PathType Leaf)) {
        throw "Blood build script not found: $bloodScript"
    }
    # Keep Blood inside the same VsDevCmd-configured child environment as Rust.
    # The Blood builder always creates a portable x86-64-v3 DLL and, when this
    # build also has a Zen 5 runtime, adds a separately guarded znver5 DLL.
    $bloodZen5 = if ($Zen5) { '1' } else { '0' }
    $buildCommand = '{0} && set LARP_BUILD_ZEN5={1} && powershell.exe -NoProfile -ExecutionPolicy Bypass -File "{2}"' -f $buildCommand, $bloodZen5, $bloodScript
}

# VsDevCmd configures PATH, INCLUDE and LIB for this child process only.
# No machine/user environment variables are changed permanently.
$cmdFile = Join-Path $env:TEMP ('larp-build-{0}.cmd' -f [Guid]::NewGuid().ToString('N'))
$cmdLines = @(
    '@echo off'
    ('call "{0}" -no_logo -arch=amd64 -host_arch=amd64' -f $vsDevCmd)
    'if errorlevel 1 exit /b %errorlevel%'
    'where.exe link.exe >nul 2>&1'
    'if errorlevel 1 exit /b 9009'
    $buildCommand
    'exit /b %errorlevel%'
)

Push-Location -LiteralPath $repo
try {
    Set-Content -LiteralPath $cmdFile -Value $cmdLines -Encoding ASCII
    if ($Zen5) {
        Write-Host 'Avvio della build standard + AMD Zen 5 tramite MSVC...'
    }
    else {
        Write-Host 'Avvio di cargo build --release -p larp tramite MSVC...'
    }

    & $env:ComSpec /d /c ('"{0}"' -f $cmdFile)
    $buildExitCode = $LASTEXITCODE
}
finally {
    Pop-Location
    if (Test-Path -LiteralPath $cmdFile) {
        Remove-Item -LiteralPath $cmdFile -Force -ErrorAction SilentlyContinue
    }
}

if ($buildExitCode -ne 0) {
    throw "Build terminata con codice $buildExitCode."
}


Write-Host 'Build completata correttamente.'
