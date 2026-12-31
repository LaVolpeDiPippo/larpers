[CmdletBinding()]
param(
    [string]$TargetDir = $env:CARGO_TARGET_DIR
)

$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') {
    throw 'Build-Zen5.ps1 must run on Windows (MSVC).'
}

$repo = (Get-Item -LiteralPath (Join-Path $PSScriptRoot '..')).FullName
if (-not $TargetDir) { $TargetDir = Join-Path $repo 'target' }
$TargetDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($TargetDir)

$commitPrefix = $null
$gitCommand = Get-Command git.exe -CommandType Application -ErrorAction SilentlyContinue
if ($null -eq $gitCommand) {
    $gitCommand = Get-Command git -CommandType Application -ErrorAction SilentlyContinue
}

if ($null -ne $gitCommand) {
    # A source ZIP does not contain .git. Do not call .Trim() on an empty
    # native-command result: use the real commit when available, otherwise
    # fall back to a unique invocation ID so both ISA builds can still be
    # checked against one another.
    $gitOutput = @(& $gitCommand.Source -C $repo rev-parse --verify HEAD 2>$null)
    $gitExitCode = $LASTEXITCODE
    if ($gitExitCode -eq 0 -and $gitOutput.Count -gt 0) {
        $candidateCommit = ($gitOutput -join '').Trim()
        if ($candidateCommit -match '^[0-9a-f]{40}

function Invoke-LarpBuild([string]$BuildTargetDir, [string]$RustFlags, [switch]$SeparateHostTarget) {
    $names = @('RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS', 'CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS', 'CARGO_TARGET_DIR', 'LARP_BUILD_ID')
    $previous = @{}
    foreach ($name in $names) {
        $previous[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
    }

    Push-Location -LiteralPath $repo
    $preference = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue
        Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
        $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = $RustFlags
        $env:CARGO_TARGET_DIR = $BuildTargetDir
        $env:LARP_BUILD_ID = $buildId

        $cargoArgs = @('build', '--release', '--locked', '-p', 'larp')
        if ($SeparateHostTarget) {
            # Keep build scripts and proc-macros on the runner's baseline ISA.
            # The target-specific rustflags should optimize only the final Zen 5 target.
            $cargoArgs += @('--target', 'x86_64-pc-windows-msvc')
        }
        & cargo @cargoArgs
        if ($LASTEXITCODE -ne 0) {
            throw "Cargo build failed with exit code $LASTEXITCODE."
        }
    } finally {
        $ErrorActionPreference = $preference
        Pop-Location
        foreach ($name in $names) {
            [Environment]::SetEnvironmentVariable($name, $previous[$name], 'Process')
        }
    }
}

function Get-LarpBuildId([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Expected executable not found: $Path"
    }
    $text = [Text.Encoding]::GetEncoding(28591).GetString([IO.File]::ReadAllBytes($Path))
    $ids = @(
        [regex]::Matches($text, 'LARP-BUILD-ID:([0-9a-f]{12}-\d{14});') |
            ForEach-Object { $_.Groups[1].Value } |
            Select-Object -Unique
    )
    if ($ids.Count -ne 1) {
        throw "$Path does not contain exactly one valid LARP build ID."
    }
    return $ids[0]
}

$general = Join-Path $TargetDir 'release\larp.exe'
$zen5TargetDir = Join-Path $TargetDir 'znver5'
$zen5Built = Join-Path $zen5TargetDir 'x86_64-pc-windows-msvc\release\larp.exe'
$zen5 = Join-Path $TargetDir 'release\larp-znver5.exe'

Write-Host 'Building the standard x86-64-v3 executable...'
Invoke-LarpBuild $TargetDir '-C target-cpu=x86-64-v3'
if ((Get-LarpBuildId $general) -ne $buildId) {
    throw 'The standard executable does not carry this build ID.'
}

Write-Host 'Building the AMD Zen 5 executable in a separate Cargo target directory...'
Invoke-LarpBuild $zen5TargetDir '-C target-cpu=znver5' -SeparateHostTarget
if ((Get-LarpBuildId $zen5Built) -ne $buildId) {
    throw 'The Zen 5 executable does not carry this build ID.'
}

New-Item -ItemType Directory -Force -Path (Split-Path -Parent $zen5) | Out-Null
Copy-Item -LiteralPath $zen5Built -Destination $zen5 -Force
if ((Get-LarpBuildId $zen5) -ne $buildId) {
    throw 'The copied Zen 5 executable failed its build-ID check.'
}

Write-Host "Both executables carry build ID $buildId."
Write-Host "Standard: $general"
Write-Host "Zen 5:    $zen5"
Write-Host 'The launcher selects larp-znver5.exe only on a compatible AMD Zen 5 CPU.'
) {
            $commitPrefix = $candidateCommit.Substring(0, 12)
        }
    }
}

if ([string]::IsNullOrWhiteSpace($commitPrefix)) {
    $commitPrefix = [Guid]::NewGuid().ToString('N').Substring(0, 12)
    Write-Warning 'Git commit metadata unavailable; using a unique build ID for this build invocation.'
}
$buildId = $commitPrefix + '-' + (Get-Date).ToUniversalTime().ToString('yyyyMMddHHmmss')

function Invoke-LarpBuild([string]$BuildTargetDir, [string]$RustFlags, [switch]$SeparateHostTarget) {
    $names = @('RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS', 'CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS', 'CARGO_TARGET_DIR', 'LARP_BUILD_ID')
    $previous = @{}
    foreach ($name in $names) {
        $previous[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
    }

    Push-Location -LiteralPath $repo
    $preference = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue
        Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
        $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = $RustFlags
        $env:CARGO_TARGET_DIR = $BuildTargetDir
        $env:LARP_BUILD_ID = $buildId

        $cargoArgs = @('build', '--release', '--locked', '-p', 'larp')
        if ($SeparateHostTarget) {
            # Keep build scripts and proc-macros on the runner's baseline ISA.
            # The target-specific rustflags should optimize only the final Zen 5 target.
            $cargoArgs += @('--target', 'x86_64-pc-windows-msvc')
        }
        & cargo @cargoArgs
        if ($LASTEXITCODE -ne 0) {
            throw "Cargo build failed with exit code $LASTEXITCODE."
        }
    } finally {
        $ErrorActionPreference = $preference
        Pop-Location
        foreach ($name in $names) {
            [Environment]::SetEnvironmentVariable($name, $previous[$name], 'Process')
        }
    }
}

function Get-LarpBuildId([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Expected executable not found: $Path"
    }
    $text = [Text.Encoding]::GetEncoding(28591).GetString([IO.File]::ReadAllBytes($Path))
    $ids = @(
        [regex]::Matches($text, 'LARP-BUILD-ID:([0-9a-f]{12}-\d{14});') |
            ForEach-Object { $_.Groups[1].Value } |
            Select-Object -Unique
    )
    if ($ids.Count -ne 1) {
        throw "$Path does not contain exactly one valid LARP build ID."
    }
    return $ids[0]
}

$general = Join-Path $TargetDir 'release\larp.exe'
$zen5TargetDir = Join-Path $TargetDir 'znver5'
$zen5Built = Join-Path $zen5TargetDir 'x86_64-pc-windows-msvc\release\larp.exe'
$zen5 = Join-Path $TargetDir 'release\larp-znver5.exe'

Write-Host 'Building the standard x86-64-v3 executable...'
Invoke-LarpBuild $TargetDir '-C target-cpu=x86-64-v3'
if ((Get-LarpBuildId $general) -ne $buildId) {
    throw 'The standard executable does not carry this build ID.'
}

Write-Host 'Building the AMD Zen 5 executable in a separate Cargo target directory...'
Invoke-LarpBuild $zen5TargetDir '-C target-cpu=znver5' -SeparateHostTarget
if ((Get-LarpBuildId $zen5Built) -ne $buildId) {
    throw 'The Zen 5 executable does not carry this build ID.'
}

New-Item -ItemType Directory -Force -Path (Split-Path -Parent $zen5) | Out-Null
Copy-Item -LiteralPath $zen5Built -Destination $zen5 -Force
if ((Get-LarpBuildId $zen5) -ne $buildId) {
    throw 'The copied Zen 5 executable failed its build-ID check.'
}

Write-Host "Both executables carry build ID $buildId."
Write-Host "Standard: $general"
Write-Host "Zen 5:    $zen5"
Write-Host 'The launcher selects larp-znver5.exe only on a compatible AMD Zen 5 CPU.'
