[CmdletBinding()]
param(
    [ValidateSet('Auto','x86-64-v3','znver2','znver3','znver4','znver5')]
    [string]$CpuTarget = 'Auto',
    [ValidateSet('Release','Diag')]
    [string]$Profile = 'Release'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent

foreach ($tool in @('cargo','rustc')) {
    if (!(Get-Command $tool -ErrorAction SilentlyContinue)) {
        throw "Required tool unavailable: $tool"
    }
}

if ($CpuTarget -eq 'Auto') {
    $cpuNames = @()
    try {
        $cpuNames = @(Get-CimInstance -ClassName Win32_Processor -ErrorAction Stop |
            ForEach-Object { [string]$_.Name })
    } catch {
        Write-Warning "Could not identify the CPU; using the portable x86-64-v3 target."
    }

    if (($cpuNames -join ' ') -match '(?i)\b9\d{3}X(?:3D)?\b') {
        $CpuTarget = 'znver5'
    } else {
        $CpuTarget = 'x86-64-v3'
    }
}

$profileName = $Profile.ToLowerInvariant()
$targetDir = Join-Path $root 'target'
$exe = Join-Path $targetDir (Join-Path $profileName 'larp.exe')
$logDir = Join-Path $root 'build'
New-Item -ItemType Directory -Path $logDir -Force | Out-Null
$log = Join-Path $logDir ("build-" + $CpuTarget + "-" + $profileName + ".log")

$previousEncodedFlags = $env:CARGO_ENCODED_RUSTFLAGS
$previousRustFlags = $env:RUSTFLAGS
$flags = @('-C', ("target-cpu=" + $CpuTarget))

Push-Location $root
try {
    # Override .cargo/config.toml only for this process and restore the caller's
    # environment in finally, including when Cargo fails.
    $env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
    $env:RUSTFLAGS = $null

    $cargoArgs = @('build','--locked','--profile',$profileName,'-p','larp')
    if ($Profile -eq 'Diag') {
        $cargoArgs += @('--features','diagnostics')
    }

    Write-Output "CPU_TARGET=$CpuTarget"
    Write-Output "PROFILE=$profileName"
    & cargo @cargoArgs 2>&1 | Tee-Object -FilePath $log
    if ($LASTEXITCODE -ne 0) {
        throw "Cargo build failed; see $log"
    }
    if (!(Test-Path -LiteralPath $exe -PathType Leaf)) {
        throw "Build completed but executable was not found at $exe"
    }
    Write-Output "BUILT=$exe"
    Write-Output "BUILD_LOG=$log"
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previousEncodedFlags
    $env:RUSTFLAGS = $previousRustFlags
    Pop-Location
}
