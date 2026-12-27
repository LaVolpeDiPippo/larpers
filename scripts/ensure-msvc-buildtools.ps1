#requires -Version 5.1
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'

if ($env:OS -ne 'Windows_NT') {
    throw 'This installer is only for Windows.'
}
if (-not [Environment]::Is64BitOperatingSystem -or -not [Environment]::Is64BitProcess) {
    throw 'Run this script from 64-bit Windows PowerShell. LARP targets x86_64-pc-windows-msvc.'
}

$vcComponent = 'Microsoft.VisualStudio.Component.VC.Tools.x86.x64'
$sdkComponent = 'Microsoft.VisualStudio.Component.Windows11SDK.26100'
$installerDirectory = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer'
$vswhere = Join-Path $installerDirectory 'vswhere.exe'

function Find-LarpMsvcInstance {
    if (-not (Test-Path -LiteralPath $vswhere -PathType Leaf)) {
        return $null
    }

    $matches = @(& $vswhere -latest -products '*' -requires $vcComponent $sdkComponent -property installationPath 2>$null)
    if ($LASTEXITCODE -eq 0) {
        foreach ($match in $matches) {
            if (-not [string]::IsNullOrWhiteSpace([string]$match)) {
                return ([string]$match).Trim()
            }
        }
    }
    return $null
}

$readyInstance = Find-LarpMsvcInstance
if ($readyInstance) {
    Write-Host "MSVC x64/x86 e Windows 11 SDK sono già installati: $readyInstance"
    return
}

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object -TypeName System.Security.Principal.WindowsPrincipal -ArgumentList $identity
$isAdministrator = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)

if (-not $isAdministrator) {
    Write-Host 'Per installare i soli componenti MSVC mancanti è necessaria la conferma UAC.'
    $powershellExe = Join-Path $PSHOME 'powershell.exe'
    $argumentLine = '-NoProfile -ExecutionPolicy Bypass -File "{0}"' -f $PSCommandPath

    try {
        $elevated = Start-Process -FilePath $powershellExe -Verb RunAs -ArgumentList $argumentLine -Wait -PassThru
    }
    catch {
        throw "Installazione non avviata. Concedi l'autorizzazione UAC e riprova. Dettaglio: $($_.Exception.Message)"
    }

    if ($elevated.ExitCode -ne 0) {
        throw "L'installazione dei componenti MSVC è terminata con codice $($elevated.ExitCode)."
    }

    $readyInstance = Find-LarpMsvcInstance
    if (-not $readyInstance) {
        throw 'L''installer è terminato, ma MSVC x64/x86 e Windows 11 SDK non risultano installati.'
    }

    Write-Host "Prerequisiti installati: $readyInstance"
    return
}

# Install only the compiler/linker toolset and the Windows SDK.
# Do not add a workload or --includeRecommended: those would install unrelated tools.
$buildToolsPath = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\18\BuildTools'
$bootstrapper = Join-Path $env:TEMP ('Larp-VS-BuildTools-{0}.exe' -f [Guid]::NewGuid().ToString('N'))
$bootstrapperUrl = 'https://aka.ms/vs/18/release/vs_BuildTools.exe'

try {
    Write-Host 'Download dei Microsoft Visual Studio Build Tools 2026...'
    $previousProtocol = [Net.ServicePointManager]::SecurityProtocol
    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        Invoke-WebRequest -Uri $bootstrapperUrl -OutFile $bootstrapper -UseBasicParsing
    }
    finally {
        [Net.ServicePointManager]::SecurityProtocol = $previousProtocol
    }

    $signature = Get-AuthenticodeSignature -FilePath $bootstrapper
    if ($signature.Status.ToString() -ne 'Valid' -or
        $null -eq $signature.SignerCertificate -or
        $signature.SignerCertificate.Subject -notmatch 'Microsoft Corporation') {
        throw 'Il programma scaricato non presenta una firma Authenticode valida di Microsoft Corporation.'
    }

    $arguments = '--passive --wait --norestart --nocache --installPath "{0}" --add {1} --add {2}' -f $buildToolsPath, $vcComponent, $sdkComponent
    Write-Host 'Installazione dei soli componenti richiesti:'
    Write-Host "  - $vcComponent"
    Write-Host "  - $sdkComponent"
    $process = Start-Process -FilePath $bootstrapper -ArgumentList $arguments -Wait -PassThru

    if ($process.ExitCode -notin @(0, 3010)) {
        throw "Visual Studio Build Tools ha restituito il codice $($process.ExitCode)."
    }
    if ($process.ExitCode -eq 3010) {
        Write-Warning 'Windows segnala che potrebbe essere necessario riavviare il PC.'
    }
}
finally {
    if (Test-Path -LiteralPath $bootstrapper) {
        Remove-Item -LiteralPath $bootstrapper -Force -ErrorAction SilentlyContinue
    }
}

$readyInstance = Find-LarpMsvcInstance
if (-not $readyInstance) {
    throw 'Installazione completata, ma vswhere non rileva entrambi i componenti richiesti. Controlla Visual Studio Installer.'
}

Write-Host "Prerequisiti MSVC pronti: $readyInstance"
