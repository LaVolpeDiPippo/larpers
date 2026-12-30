#requires -Version 5.1
[CmdletBinding()]
param(
    [string]$BloodExe = $env:BLOOD_EXE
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
    $command = Get-Command blood.exe -ErrorAction SilentlyContinue
    if ($null -eq $command) { $command = Get-Command blood -ErrorAction SilentlyContinue }
    if ($null -eq $command) {
        throw 'Blood CLI non trovato. Installa Blood v0.0.28 o successivo per Windows x64 e riapri PowerShell.'
    }
    $BloodExe = $command.Source
}
if (-not (Test-Path -LiteralPath $BloodExe -PathType Leaf)) {
    throw "Blood executable not found: $BloodExe"
}
$BloodExe = (Resolve-Path -LiteralPath $BloodExe).Path

# Blood's Windows native backend uses Clang and lld-link in addition to the
# MSVC import libraries and Windows SDK.
$llvmCandidates = @((Join-Path $env:ProgramFiles 'LLVM\bin'))
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
if (Test-Path -LiteralPath $vswhere -PathType Leaf) {
    $vsInstance = @(& $vswhere -latest -products '*' -property installationPath 2>$null)
    if ($LASTEXITCODE -eq 0 -and $vsInstance.Count -gt 0) {
        $llvmCandidates += Join-Path ([string]$vsInstance[0]).Trim() 'VC\Tools\Llvm\bin'
    }
}
$llvmCandidates = $llvmCandidates | Where-Object { Test-Path -LiteralPath $_ -PathType Container }
foreach ($tool in @('clang.exe', 'lld-link.exe')) {
    if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
        foreach ($candidate in $llvmCandidates) {
            if (Test-Path -LiteralPath (Join-Path $candidate $tool) -PathType Leaf) {
                $env:PATH = $candidate + ';' + $env:PATH
                break
            }
        }
        if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
            throw "$tool non trovato. Blood su Windows richiede Clang 16+ e lld-link.exe, oltre a MSVC e Windows SDK."
        }
    }
}

$package = Join-Path $repo 'blood\imdct'
if (-not (Test-Path -LiteralPath (Join-Path $package 'package.blood') -PathType Leaf)) {
    throw "Blood package manifest not found: $package"
}

$target = Join-Path $repo 'target\release'
New-Item -ItemType Directory -Force -Path $target | Out-Null
$dll = Join-Path $target 'larp_blood.dll'
$header = Join-Path $target 'larp_blood.h'

function Invoke-BloodNativeBuild([string]$OutputDll, [string]$OutputHeader, [string]$CpuProfile) {
    $env:BLOOD_CPU = $CpuProfile
    Write-Host "Building Blood XMA DLL for Clang CPU profile '$CpuProfile'..."
    & $BloodExe build larp_blood_imdct --emit cdylib --emit-header $OutputHeader --target x86_64-pc-windows-msvc -o $OutputDll
    if ($LASTEXITCODE -ne 0) {
        throw "Blood DLL build for '$CpuProfile' failed with exit code $LASTEXITCODE."
    }
    if (-not (Test-Path -LiteralPath $OutputDll -PathType Leaf) -or
        -not (Test-Path -LiteralPath $OutputHeader -PathType Leaf)) {
        throw "Blood did not produce the DLL and C header for '$CpuProfile'."
    }
}

$previousBloodCpu = [Environment]::GetEnvironmentVariable('BLOOD_CPU', 'Process')
try {
    Push-Location -LiteralPath $package
    try {
        Write-Host 'Loading and checking the Blood XMA package...'
        & $BloodExe load --stage-only .
        if ($LASTEXITCODE -ne 0) { throw "blood load failed with exit code $LASTEXITCODE." }

        & $BloodExe check .
        if ($LASTEXITCODE -ne 0) { throw "blood check failed with exit code $LASTEXITCODE." }

        & $BloodExe lint .
        if ($LASTEXITCODE -ne 0) { throw "blood lint failed with exit code $LASTEXITCODE." }

        & $BloodExe test .
        if ($LASTEXITCODE -ne 0) { throw "blood test failed with exit code $LASTEXITCODE." }

        # This is the safe, portable profile used when the launcher cannot
        # verify that the host supports the Zen 5 executable.
        Invoke-BloodNativeBuild $dll $header 'x86-64-v3'

        if ($env:LARP_BUILD_ZEN5 -eq '1') {
            $zen5Dll = Join-Path $target 'larp_blood_znver5.dll'
            $zen5Header = Join-Path $target 'larp_blood_znver5.h'
            Remove-Item -LiteralPath $zen5Dll, $zen5Header -Force -ErrorAction SilentlyContinue

            $clang = Get-Command clang.exe -ErrorAction SilentlyContinue
            if ($null -eq $clang) {
                throw 'clang.exe disappeared before the Zen 5 target probe.'
            }

            # LLVM added -march=znver5 in LLVM 19. Older Clang versions may
            # still build the portable DLL, but must not be asked for znver5.
            $probeOutput = '' | & $clang.Source --target=x86_64-pc-windows-msvc -march=znver5 -x c -fsyntax-only - 2>&1
            $clangSupportsZen5 = ($LASTEXITCODE -eq 0)
            if ($clangSupportsZen5) {
                Invoke-BloodNativeBuild $zen5Dll $zen5Header 'znver5'
                Write-Host "Zen 5 Blood DLL: $zen5Dll"
            }
            else {
                Write-Warning 'Installed Clang does not recognize -march=znver5; only the portable x86-64-v3 Blood DLL was built. Install LLVM 19 or newer for the Zen 5 DLL.'
            }
        }
    }
    finally {
        Pop-Location
    }
}
finally {
    if ($null -eq $previousBloodCpu) {
        Remove-Item Env:BLOOD_CPU -ErrorAction SilentlyContinue
    }
    else {
        $env:BLOOD_CPU = $previousBloodCpu
    }
}

Write-Host "Blood DLL: $dll"
Write-Host "C header:  $header"
