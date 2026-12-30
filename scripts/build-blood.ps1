#requires -Version 5.1
[CmdletBinding()]
param(
    [string]$BloodExe = ''
)

$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') {
    throw 'The LARP Blood backend currently targets native Windows x64.'
}
if (-not [Environment]::Is64BitProcess) {
    throw 'Run this script from 64-bit PowerShell.'
}

$repo = (Get-Item -LiteralPath (Join-Path $PSScriptRoot '..')).FullName
if ([string]::IsNullOrWhiteSpace($BloodExe)) {
    $command = Get-Command blood -ErrorAction SilentlyContinue
    if ($null -eq $command) {
        throw 'Blood CLI non trovato. Installa Blood v0.0.28 per Windows x64 e riapri PowerShell.'
    }
    $BloodExe = $command.Source
}
if (-not (Test-Path -LiteralPath $BloodExe -PathType Leaf)) {
    throw "Blood executable not found: $BloodExe"
}

$package = Join-Path $repo 'blood\imdct'
if (-not (Test-Path -LiteralPath (Join-Path $package 'package.blood') -PathType Leaf)) {
    throw "Blood package manifest not found: $package"
}

$target = Join-Path $repo 'target\release'
New-Item -ItemType Directory -Force -Path $target | Out-Null
$dll = Join-Path $target 'larp_blood.dll'
$header = Join-Path $target 'larp_blood.h'

Write-Host 'Building the opt-in Blood XMA IMDCT DLL (Windows x64)...'
& $BloodExe build $package --emit cdylib --emit-header $header --target x86_64-pc-windows-msvc -o $dll
if ($LASTEXITCODE -ne 0) {
    throw "Blood DLL build failed with exit code $LASTEXITCODE."
}
if (-not (Test-Path -LiteralPath $dll -PathType Leaf) -or
    -not (Test-Path -LiteralPath $header -PathType Leaf)) {
    throw 'Blood did not produce both larp_blood.dll and its C header.'
}

Write-Host "Blood DLL: $dll"
Write-Host "C header:  $header"
