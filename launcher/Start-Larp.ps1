#requires -version 5.1
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing

$script:Root = Split-Path -Parent $PSScriptRoot
$script:ConfigDir = Join-Path $env:APPDATA 'LarpLauncher'
$script:ConfigFile = Join-Path $script:ConfigDir 'settings.json'
$script:Boxes = @{}
$script:Process = $null
$script:ProgressFile = $null
$script:LogDirectory = ''
$script:RuntimeLog = ''
$script:ConsoleLog = ''
$script:BuildIdCache = @{}
$script:Zen5SelectionReason = ''
$script:LogModeValues = @('off','normal','ultimate')
$script:DStorageOrderingValues = @('weighted','fifo')
$gameExeName = 'game_scarlett_master.exe'

function Test-GameFolder([string]$Path) {
    if ([string]::IsNullOrWhiteSpace($Path)) { return $false }
    Test-Path -LiteralPath (Join-Path $Path $gameExeName) -PathType Leaf
}
function Find-LarpExecutable {
    $paths = @('bin\larp.exe','target\diag\larp.exe','target\release\larp.exe','target\debug\larp.exe','larp.exe') | ForEach-Object { Join-Path $script:Root $_ }
    foreach ($path in $paths) { if (Test-Path -LiteralPath $path -PathType Leaf) { return (Resolve-Path -LiteralPath $path).Path } }
    return ''
}

# Scan a release marker in bounded chunks: executables can be tens of MiB, and
# the launcher must not read them into memory just to validate a sibling build.
function Get-LarpBuildId([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return $null }
    try {
        $meta = Get-Item -LiteralPath $Path -ErrorAction Stop
        $cacheKey = '{0}|{1}|{2}' -f $meta.FullName,$meta.Length,$meta.LastWriteTimeUtc.Ticks
        if ($script:BuildIdCache.ContainsKey($cacheKey)) { return $script:BuildIdCache[$cacheKey] }

        $stream = [System.IO.File]::OpenRead($meta.FullName)
        $found = $null
        $ambiguous = $false
        $carry = ''
        $buffer = New-Object byte[] 65536
        try {
            while (($read = $stream.Read($buffer,0,$buffer.Length)) -gt 0) {
                $chunk = [System.Text.Encoding]::ASCII.GetString($buffer,0,$read)
                $combined = $carry + $chunk
                foreach ($match in [regex]::Matches($combined,'LARP-BUILD-ID:([0-9a-f]{12}-[0-9]{14});')) {
                    $id = $match.Groups[1].Value
                    if ($null -ne $found -and $found -cne $id) {
                        $ambiguous = $true
                        break
                    }
                    $found = $id
                }
                if ($ambiguous) { break }
                $keep = [Math]::Min(128,$combined.Length)
                $carry = $combined.Substring($combined.Length-$keep)
            }
        } finally {
            $stream.Dispose()
        }
        if ($ambiguous) { $found = $null }
        $script:BuildIdCache[$cacheKey] = $found
        return $found
    } catch {
        return $null
    }
}

function Get-LaunchExecutable([string]$Configured) {
    $script:Zen5SelectionReason = ''
    $general = (Resolve-Path -LiteralPath $Configured -ErrorAction Stop).Path
    if ([System.IO.Path]::GetFileName($general) -ine 'larp.exe') { return $general }

    $zen5 = Join-Path (Split-Path -Parent $general) 'larp-znver5.exe'
    if (-not (Test-Path -LiteralPath $zen5 -PathType Leaf)) { return $general }

    # The generic binary performs the same feature checks as the Rust target.
    # Older builds without this private command fail closed to the generic exe.
    $compatible = $false
    try {
        $null = & $general 'check-znver5' 2>$null
        $compatible = ($LASTEXITCODE -eq 0)
    } catch {
        $compatible = $false
    }
    if (-not $compatible) {
        $script:Zen5SelectionReason = 'Build Zen 5 non selezionata: CPU/OS non compatibile; uso x86-64-v3.'
        return $general
    }

    $generalId = Get-LarpBuildId $general
    $zen5Id = Get-LarpBuildId $zen5
    if ($null -eq $generalId -or $null -eq $zen5Id -or $generalId -cne $zen5Id) {
        $script:Zen5SelectionReason = 'Build Zen 5 non selezionata: gli eseguibili non hanno lo stesso identificativo di release.'
        return $general
    }

    $script:Zen5SelectionReason = 'CPU Zen 5 e istruzioni OS verificate: uso larp-znver5.exe.'
    return $zen5
}

function Find-GameFolder([string]$Saved) {
    $candidates = @($Saved)
    $legacy = Join-Path $script:Root 'game-dir.txt'
    if (Test-Path -LiteralPath $legacy -PathType Leaf) { $candidates += (Get-Content -LiteralPath $legacy -ErrorAction SilentlyContinue | Select-Object -First 1) }
    $candidates += @($script:Root,(Join-Path $script:Root 'game'),(Join-Path $script:Root 'GTA VI'),
        (Join-Path $env:USERPROFILE 'Games\GTA VI'),(Join-Path $env:USERPROFILE 'Games\Grand Theft Auto VI'),
        (Join-Path $env:USERPROFILE 'Documents\Games\GTA VI'),(Join-Path $env:USERPROFILE 'Downloads\GTA VI'))
    foreach ($candidate in $candidates) { if (Test-GameFolder $candidate) { return (Resolve-Path -LiteralPath $candidate).Path } }

    $roots = @((Join-Path $env:USERPROFILE 'Games'),(Join-Path $env:USERPROFILE 'Documents\Games'),
        (Join-Path $env:USERPROFILE 'Downloads'),(Join-Path $env:USERPROFILE 'Desktop'),
        (Join-Path $env:ProgramFiles 'Rockstar Games'),(Join-Path ([Environment]::GetEnvironmentVariable('ProgramFiles(x86)')) 'Rockstar Games'))
    foreach ($drive in [System.IO.DriveInfo]::GetDrives()) {
        if ($drive.IsReady -and $drive.DriveType -eq [System.IO.DriveType]::Fixed) {
            foreach ($folder in @('Games','GameDumps','Rockstar Games')) { $roots += Join-Path $drive.RootDirectory.FullName $folder }
        }
    }
    $queue = New-Object System.Collections.Queue
    foreach ($path in ($roots | Select-Object -Unique)) { if ($path -and (Test-Path -LiteralPath $path -PathType Container)) { $queue.Enqueue(@{Path=$path;Depth=0}) } }
    $seen = @{}; $visited = 0
    $skip = @('Windows','ProgramData','AppData','System Volume Information','$Recycle.Bin','node_modules','.git','target')
    while ($queue.Count -gt 0 -and $visited -lt 1200) {
        $item = $queue.Dequeue(); $path = [string]$item.Path
        if ($seen.ContainsKey($path)) { continue }; $seen[$path] = $true; $visited++
        if (Test-GameFolder $path) { return (Resolve-Path -LiteralPath $path).Path }
        if ($item.Depth -ge 4) { continue }
        foreach ($child in (Get-ChildItem -LiteralPath $path -Directory -Force -ErrorAction SilentlyContinue)) {
            if (($child.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -eq 0 -and $skip -notcontains $child.Name) {
                $queue.Enqueue(@{Path=$child.FullName;Depth=($item.Depth+1)})
            }
        }
    }
    return ''
}
function Get-Setting($Object,[string]$Name,[string]$Fallback) {
    if ($null -ne $Object) { $property=$Object.PSObject.Properties[$Name]; if ($null -ne $property -and -not [string]::IsNullOrWhiteSpace([string]$property.Value)) { return [string]$property.Value } }
    return $Fallback
}

# Query the actual active display mode, not the DPI-scaled WinForms bounds.
# Borderless rendering at the title's Series X default (3840x2160) on a
# smaller monitor wastes a large fraction of the RX 9060 XT's pixel budget.
if (-not ('LarpDisplayMode' -as [type])) {
    Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

public static class LarpDisplayMode {
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Auto)]
    public struct DEVMODE {
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string dmDeviceName;
        public short dmSpecVersion;
        public short dmDriverVersion;
        public short dmSize;
        public short dmDriverExtra;
        public int dmFields;
        public int dmPositionX;
        public int dmPositionY;
        public int dmDisplayOrientation;
        public int dmDisplayFixedOutput;
        public short dmColor;
        public short dmDuplex;
        public short dmYResolution;
        public short dmTTOption;
        public short dmCollate;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string dmFormName;
        public short dmLogPixels;
        public int dmBitsPerPel;
        public int dmPelsWidth;
        public int dmPelsHeight;
        public int dmDisplayFlags;
        public int dmDisplayFrequency;
        public int dmICMMethod;
        public int dmICMIntent;
        public int dmMediaType;
        public int dmDitherType;
        public int dmReserved1;
        public int dmReserved2;
        public int dmPanningWidth;
        public int dmPanningHeight;
    }

    [DllImport("user32.dll", CharSet = CharSet.Auto, SetLastError = true)]
    private static extern bool EnumDisplaySettings(string deviceName, int modeNum, ref DEVMODE mode);

    public static string CurrentResolution() {
        DEVMODE mode = new DEVMODE();
        mode.dmSize = (short)Marshal.SizeOf(typeof(DEVMODE));
        if (!EnumDisplaySettings(null, -1, ref mode)) return null;
        if (mode.dmPelsWidth < 640 || mode.dmPelsHeight < 480 ||
            mode.dmPelsWidth > 16384 || mode.dmPelsHeight > 8640) return null;
        return mode.dmPelsWidth.ToString() + "x" + mode.dmPelsHeight.ToString();
    }
}
"@ -ErrorAction Stop
}
function Get-PrimaryDisplayResolution {
    try {
        $mode = [LarpDisplayMode]::CurrentResolution()
        if (-not [string]::IsNullOrWhiteSpace($mode)) { return $mode }
    } catch { }
    # WMI is a secondary source; WinForms bounds are the last resort because
    # an unaware PowerShell host can report DPI-scaled logical dimensions.
    try {
        $controller = Get-CimInstance -ClassName Win32_VideoController -ErrorAction Stop |
            Where-Object { $_.CurrentHorizontalResolution -ge 640 -and $_.CurrentVerticalResolution -ge 480 } |
            Select-Object -First 1
        if ($null -ne $controller) {
            return ('{0}x{1}' -f [int]$controller.CurrentHorizontalResolution,[int]$controller.CurrentVerticalResolution)
        }
    } catch { }
    try {
        $bounds = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
        if ($bounds.Width -ge 640 -and $bounds.Height -ge 480) { return ('{0}x{1}' -f $bounds.Width,$bounds.Height) }
    } catch { }
    return ''
}

$config = $null
if (Test-Path -LiteralPath $script:ConfigFile -PathType Leaf) { try { $config = Get-Content -LiteralPath $script:ConfigFile -Raw | ConvertFrom-Json } catch {} }
$defaultExe = Get-Setting $config 'LarpExecutable' (Find-LarpExecutable)
if ([string]::IsNullOrWhiteSpace($defaultExe) -or -not (Test-Path -LiteralPath $defaultExe -PathType Leaf)) { $defaultExe = Find-LarpExecutable }
$defaultGame = Find-GameFolder (Get-Setting $config 'GameDirectory' '')
$cacheDefault = Join-Path $env:LOCALAPPDATA 'larp\cache'
$dataDefault = Join-Path $env:LOCALAPPDATA 'larp\data'
$defaultCache = Get-Setting $config 'CacheDirectory' $cacheDefault
$defaultData = Get-Setting $config 'DataDirectory' $dataDefault
$defaultPipelines = Get-Setting $config 'PipelineDirectory' (Join-Path $defaultCache 'pipelines')
function Find-ExistingDirectory([string]$Saved,[string[]]$Candidates) {
    if (-not [string]::IsNullOrWhiteSpace($Saved) -and (Test-Path -LiteralPath $Saved -PathType Container)) {
        return (Resolve-Path -LiteralPath $Saved).Path
    }
    foreach ($candidate in $Candidates) {
        if (-not [string]::IsNullOrWhiteSpace($candidate) -and (Test-Path -LiteralPath $candidate -PathType Container)) {
            return (Resolve-Path -LiteralPath $candidate).Path
        }
    }
    return ''
}
$binaryDirectory = if (-not [string]::IsNullOrWhiteSpace($defaultExe)) { Split-Path -Parent $defaultExe } else { Join-Path $script:Root 'bin' }
$defaultShaders = Find-ExistingDirectory (Get-Setting $config 'ShaderReplaceDirectory' '') @(
    (Join-Path $binaryDirectory 'shader-replace'),
    (Join-Path $script:Root 'bin\shader-replace'),
    (Join-Path $script:Root 'shaders\replace'),
    (Join-Path $script:Root 'shader-replace'))
$defaultDlss = Find-ExistingDirectory (Get-Setting $config 'DlssDirectory' '') @(
    (Join-Path $binaryDirectory 'dlss'), (Join-Path $script:Root 'bin\dlss'), (Join-Path $script:Root 'dlss'))
$defaultFsr = Find-ExistingDirectory (Get-Setting $config 'FsrDirectory' '') @(
    (Join-Path $binaryDirectory 'fsr'), (Join-Path $script:Root 'bin\fsr'), (Join-Path $script:Root 'fsr'))

$form = New-Object System.Windows.Forms.Form
$form.Text = 'LARP Launcher'
$form.StartPosition = 'CenterScreen'
$form.Size = New-Object System.Drawing.Size(940,920)
$form.MinimumSize = New-Object System.Drawing.Size(880,860)
$form.Font = New-Object System.Drawing.Font('Segoe UI',9)
$form.BackColor = [System.Drawing.Color]::FromArgb(28,31,38)
$form.ForeColor = [System.Drawing.Color]::FromArgb(235,238,243)
$header = New-Object System.Windows.Forms.Label
$header.Text = 'LARP  |  AMD / Windows'
$header.Font = New-Object System.Drawing.Font('Segoe UI',19,[System.Drawing.FontStyle]::Bold)
$header.Location = New-Object System.Drawing.Point(22,16); $header.Size = New-Object System.Drawing.Size(600,38)
$form.Controls.Add($header)
$subtitle = New-Object System.Windows.Forms.Label
$subtitle.Text = 'Rilevamento automatico dei percorsi con possibilità di modificarli.'
$subtitle.Location = New-Object System.Drawing.Point(24,58); $subtitle.Size = New-Object System.Drawing.Size(850,24)
$subtitle.ForeColor = [System.Drawing.Color]::FromArgb(175,184,198); $form.Controls.Add($subtitle)
$panel = New-Object System.Windows.Forms.Panel
$panel.Location = New-Object System.Drawing.Point(22,92); $panel.Size = New-Object System.Drawing.Size(880,362)
$panel.Anchor = 'Top,Left,Right'; $panel.BackColor = [System.Drawing.Color]::FromArgb(38,42,51); $form.Controls.Add($panel)

function Add-PathField([string]$Key,[string]$Label,[string]$Value,[int]$Y,[switch]$Executable) {
    $labelControl = New-Object System.Windows.Forms.Label; $labelControl.Text=$Label
    $labelControl.Location = New-Object System.Drawing.Point(14,($Y+4)); $labelControl.Size=New-Object System.Drawing.Size(160,22); $panel.Controls.Add($labelControl)
    $textBox = New-Object System.Windows.Forms.TextBox; $textBox.Text=$Value
    $textBox.Location=New-Object System.Drawing.Point(178,$Y); $textBox.Size=New-Object System.Drawing.Size(600,25); $textBox.Anchor='Top,Left,Right'; $panel.Controls.Add($textBox)
    $script:Boxes[$Key]=$textBox
    $browse = New-Object System.Windows.Forms.Button; $browse.Text='Sfoglia...'
    $browse.Location=New-Object System.Drawing.Point(790,($Y-1)); $browse.Size=New-Object System.Drawing.Size(78,28); $browse.Anchor='Top,Right'; $browse.FlatStyle='Flat'; $panel.Controls.Add($browse)
    $browse.Add_Click({
        if ($Executable) {
            $dialog = New-Object System.Windows.Forms.OpenFileDialog; $dialog.Filter='larp.exe|larp.exe|Executable (*.exe)|*.exe|Tutti i file (*.*)|*.*'
            if ($textBox.Text -and (Test-Path -LiteralPath $textBox.Text)) { $dialog.InitialDirectory=Split-Path -Parent $textBox.Text }
            if ($dialog.ShowDialog() -eq 'OK') { $textBox.Text=$dialog.FileName }
        } else {
            $dialog = New-Object System.Windows.Forms.FolderBrowserDialog; $dialog.ShowNewFolderButton=$true
            if ($textBox.Text -and (Test-Path -LiteralPath $textBox.Text -PathType Container)) { $dialog.SelectedPath=$textBox.Text }
            if ($dialog.ShowDialog() -eq 'OK') { $textBox.Text=$dialog.SelectedPath }
        }
    }.GetNewClosure())
}
Add-PathField 'LarpExecutable' 'Eseguibile LARP' $defaultExe 16 -Executable
Add-PathField 'GameDirectory' 'Cartella gioco' $defaultGame 59
Add-PathField 'CacheDirectory' 'Cache shader' $defaultCache 102
Add-PathField 'PipelineDirectory' 'Cache pipeline' $defaultPipelines 145
Add-PathField 'DataDirectory' 'Dati / salvataggi' $defaultData 188
Add-PathField 'ShaderReplaceDirectory' 'Shader sostitutivi' $defaultShaders 231
Add-PathField 'DlssDirectory' 'DLSS (opzionale)' $defaultDlss 274
Add-PathField 'FsrDirectory' 'AMD FSR SDK 2.4' $defaultFsr 317

$detect = New-Object System.Windows.Forms.Button; $detect.Text='Rileva percorsi'
$detect.Location=New-Object System.Drawing.Point(22,466); $detect.Size=New-Object System.Drawing.Size(145,32); $detect.FlatStyle='Flat'; $form.Controls.Add($detect)
$save = New-Object System.Windows.Forms.Button; $save.Text='Salva percorsi'
$save.Location=New-Object System.Drawing.Point(177,466); $save.Size=New-Object System.Drawing.Size(145,32); $save.FlatStyle='Flat'; $form.Controls.Add($save)
$openLogs = New-Object System.Windows.Forms.Button; $openLogs.Text='Apri cartella log'
$openLogs.Location=New-Object System.Drawing.Point(332,466); $openLogs.Size=New-Object System.Drawing.Size(145,32); $openLogs.FlatStyle='Flat'; $form.Controls.Add($openLogs)
$exportLogs = New-Object System.Windows.Forms.Button; $exportLogs.Text='Crea ZIP log'
$exportLogs.Location=New-Object System.Drawing.Point(487,466); $exportLogs.Size=New-Object System.Drawing.Size(145,32); $exportLogs.FlatStyle='Flat'; $form.Controls.Add($exportLogs)
$consoleLabel = New-Object System.Windows.Forms.Label; $consoleLabel.Text='Profilo console'
$consoleLabel.Location=New-Object System.Drawing.Point(22,515); $consoleLabel.Size=New-Object System.Drawing.Size(98,22); $form.Controls.Add($consoleLabel)
$console = New-Object System.Windows.Forms.ComboBox; $console.DropDownStyle='DropDownList'
[void]$console.Items.AddRange(@('Series S (8–12 GB VRAM)','Series X (16 GB+ VRAM)'))
$console.SelectedIndex=0; $console.Location=New-Object System.Drawing.Point(125,510); $console.Size=New-Object System.Drawing.Size(250,26); $form.Controls.Add($console)
$inputLabel = New-Object System.Windows.Forms.Label; $inputLabel.Text='Input'
$inputLabel.Location=New-Object System.Drawing.Point(395,515); $inputLabel.Size=New-Object System.Drawing.Size(42,22); $form.Controls.Add($inputLabel)
$inputMode = New-Object System.Windows.Forms.ComboBox; $inputMode.DropDownStyle='DropDownList'
[void]$inputMode.Items.AddRange(@('Automatico','Mouse e tastiera','Controller'))
$inputMode.SelectedIndex=0; $inputMode.Location=New-Object System.Drawing.Point(440,510); $inputMode.Size=New-Object System.Drawing.Size(205,26); $form.Controls.Add($inputMode)
$threadLabel = New-Object System.Windows.Forms.Label; $threadLabel.Text='Thread preload'
$threadLabel.Location=New-Object System.Drawing.Point(22,553); $threadLabel.Size=New-Object System.Drawing.Size(100,22); $form.Controls.Add($threadLabel)
$threads = New-Object System.Windows.Forms.ComboBox; $threads.DropDownStyle='DropDownList'
[void]$threads.Items.AddRange(@('Automatico','low','medium','high','max','4','6','8','12','16','24','32'))
$threads.SelectedIndex=0; $threads.Location=New-Object System.Drawing.Point(125,548); $threads.Size=New-Object System.Drawing.Size(140,26); $form.Controls.Add($threads)
$outputResolutionLabel = New-Object System.Windows.Forms.Label
$outputResolutionLabel.Text='Risoluzione uscita'
$outputResolutionLabel.Location=New-Object System.Drawing.Point(22,584)
$outputResolutionLabel.Size=New-Object System.Drawing.Size(100,22)
$form.Controls.Add($outputResolutionLabel)
$outputResolution = New-Object System.Windows.Forms.ComboBox
$outputResolution.DropDownStyle='DropDownList'
[void]$outputResolution.Items.AddRange(@(
    'Auto (monitor principale)',
    '1920x1080',
    '2560x1440',
    '3440x1440',
    '3840x2160',
    '5120x1440'
))
$outputResolution.SelectedIndex=0
$outputResolution.Location=New-Object System.Drawing.Point(125,579)
$outputResolution.Size=New-Object System.Drawing.Size(250,26)
$form.Controls.Add($outputResolution)
$outputResolutionTip = New-Object System.Windows.Forms.ToolTip
$outputResolutionTip.SetToolTip($outputResolution, 'Auto usa la risoluzione fisica attiva del monitor, non le dimensioni logiche ridotte dallo scaling Windows. Viene applicata prima della creazione della swapchain.')
$fgHelp = New-Object System.Windows.Forms.Label
$fgHelp.Text='Frame Generation: gestiscila dal menu F10; su AMD richiede Upscaler = FSR.'
$fgHelp.Location=New-Object System.Drawing.Point(282,550)
$fgHelp.Size=New-Object System.Drawing.Size(590,24)
$fgHelp.ForeColor=[System.Drawing.Color]::FromArgb(220,226,236)
$form.Controls.Add($fgHelp)
$fsrFgProxy = New-Object System.Windows.Forms.CheckBox
$fsrFgProxy.Text='Usa swap chain AMD proprietaria (sperimentale)'
$fsrFgProxy.Checked=$false
$fsrFgProxy.Location=New-Object System.Drawing.Point(282,606)
$fsrFgProxy.Size=New-Object System.Drawing.Size(360,24)
$fsrFgProxy.ForeColor=[System.Drawing.Color]::FromArgb(220,226,236)
$form.Controls.Add($fsrFgProxy)
$antiLag2 = New-Object System.Windows.Forms.CheckBox
$antiLag2.Text='AMD Radeon Anti-Lag 2 (pausa automatica con Frame Generation)'
$antiLag2.Checked=$false
$antiLag2.Location=New-Object System.Drawing.Point(282,631)
$antiLag2.Size=New-Object System.Drawing.Size(380,22)
$antiLag2.ForeColor=[System.Drawing.Color]::FromArgb(220,226,236)
$form.Controls.Add($antiLag2)
$pipelineHoldDrawn = New-Object System.Windows.Forms.CheckBox
$pipelineHoldDrawn.Text='Avvio rapido: attesa solo pipeline gia'' usate'
$pipelineHoldDrawn.Checked=$false
$pipelineHoldDrawn.Location=New-Object System.Drawing.Point(22,656)
$pipelineHoldDrawn.Size=New-Object System.Drawing.Size(410,22)
$pipelineHoldDrawn.ForeColor=[System.Drawing.Color]::FromArgb(220,226,236)
$form.Controls.Add($pipelineHoldDrawn)
$descriptorStripesLabel = New-Object System.Windows.Forms.Label
$descriptorStripesLabel.Text='Lock descrittori'
$descriptorStripesLabel.Location=New-Object System.Drawing.Point(445,659)
$descriptorStripesLabel.Size=New-Object System.Drawing.Size(108,22)
$form.Controls.Add($descriptorStripesLabel)
$descriptorStripes = New-Object System.Windows.Forms.ComboBox
$descriptorStripes.DropDownStyle='DropDownList'
[void]$descriptorStripes.Items.AddRange(@(
    '0 - Standard | 64 lock | 4 KiB',
    '1 - Bilanciato | 1.024 lock | 64 KiB',
    '2 - Parallelismo alto | 16.384 lock | 1 MiB'
))
$descriptorStripes.SelectedIndex=0
$descriptorStripes.Location=New-Object System.Drawing.Point(560,654)
$descriptorStripes.Size=New-Object System.Drawing.Size(340,26)
$form.Controls.Add($descriptorStripes)
$descriptorStripesTip = New-Object System.Windows.Forms.ToolTip
$descriptorStripesTip.SetToolTip($descriptorStripes, 'Sceglie quante stripe di lock proteggono gli slot dei descrittori. Il runtime legge la scelta quando crea gli heap; la modifica richiede un nuovo avvio di LARP.')
$dstorageOrderingLabel = New-Object System.Windows.Forms.Label
$dstorageOrderingLabel.Text = 'Ordinamento DS'
$dstorageOrderingLabel.Location = New-Object System.Drawing.Point(445,687)
$dstorageOrderingLabel.Size = New-Object System.Drawing.Size(108,22)
$form.Controls.Add($dstorageOrderingLabel)
$dstorageOrdering = New-Object System.Windows.Forms.ComboBox
$dstorageOrdering.DropDownStyle = 'DropDownList'
[void]$dstorageOrdering.Items.AddRange(@('Weighted (attuale)','FIFO (Vodka)'))
$dstorageOrdering.SelectedIndex = 0
$dstorageOrdering.Location = New-Object System.Drawing.Point(560,682)
$dstorageOrdering.Size = New-Object System.Drawing.Size(340,26)
$form.Controls.Add($dstorageOrdering)
$dstorageOrderingTip = New-Object System.Windows.Forms.ToolTip
$dstorageOrderingTip.SetToolTip($dstorageOrdering, 'Weighted mantiene lo scheduler equo attuale. FIFO (Vodka) ordina in FIFO le richieste DirectStorage real-time; la scelta si applica al prossimo avvio del gioco.')
$logsGroup = New-Object System.Windows.Forms.GroupBox
$logsGroup.Text = 'Logs'
$logsGroup.Location = New-Object System.Drawing.Point(642,457)
$logsGroup.Size = New-Object System.Drawing.Size(260,48)
$logsGroup.Anchor = 'Top,Right'
$logsGroup.ForeColor = [System.Drawing.Color]::FromArgb(220,226,236)
$logsGroup.BackColor = $form.BackColor
$logMode = New-Object System.Windows.Forms.ComboBox
$logMode.DropDownStyle = 'DropDownList'
[void]$logMode.Items.AddRange(@('Disattivati','Normali','Ultimate'))
$logMode.SelectedIndex = 1
$logMode.Location = New-Object System.Drawing.Point(10,18)
$logMode.Size = New-Object System.Drawing.Size(238,24)
$logsGroup.Controls.Add($logMode)
$form.Controls.Add($logsGroup)
$logsTip = New-Object System.Windows.Forms.ToolTip
$logsTip.SetToolTip($logMode, 'Disattivati: tracing spento, restano i rapporti di crash. Normali: eventi standard in log-*.log. Ultimate: tutti gli eventi TRACE in ulog-*.log; aumenta il carico CPU e la dimensione dei file.')
$hint = New-Object System.Windows.Forms.Label
$hint.Text='PRELOAD OFFLINE: compila il catalogo senza avviare il gioco. Serve un primo avvio normale per creare il catalogo; la compilazione usa comunque RAM.'
$hint.Location=New-Object System.Drawing.Point(22,712); $hint.Size=New-Object System.Drawing.Size(880,18); $hint.ForeColor=[System.Drawing.Color]::FromArgb(175,184,198); $form.Controls.Add($hint)
$preload = New-Object System.Windows.Forms.Button; $preload.Text='Precarica offline shader + pipeline'
$preload.Location=New-Object System.Drawing.Point(675,505); $preload.Size=New-Object System.Drawing.Size(227,40); $preload.Anchor='Top,Right'
$preload.FlatStyle='Flat'; $preload.BackColor=[System.Drawing.Color]::FromArgb(67,93,143); $preload.ForeColor=[System.Drawing.Color]::White; $form.Controls.Add($preload)
$launch = New-Object System.Windows.Forms.Button; $launch.Text='Avvia LARP'
$launch.Location=New-Object System.Drawing.Point(675,551); $launch.Size=New-Object System.Drawing.Size(227,40); $launch.Anchor='Top,Right'
$launch.FlatStyle='Flat'; $launch.BackColor=[System.Drawing.Color]::FromArgb(50,125,88); $launch.ForeColor=[System.Drawing.Color]::White; $form.Controls.Add($launch)
$progressLabel = New-Object System.Windows.Forms.Label; $progressLabel.Text='Preload: nessuna attivita'
$progressLabel.Location=New-Object System.Drawing.Point(22,736); $progressLabel.Size=New-Object System.Drawing.Size(880,20); $progressLabel.Anchor='Bottom,Left,Right'
$progressLabel.ForeColor=[System.Drawing.Color]::FromArgb(210,218,232); $form.Controls.Add($progressLabel)
$progress = New-Object System.Windows.Forms.ProgressBar; $progress.Minimum=0; $progress.Maximum=1000; $progress.Value=0; $progress.Style='Continuous'
$progress.Location=New-Object System.Drawing.Point(22,759); $progress.Size=New-Object System.Drawing.Size(880,16); $progress.Anchor='Bottom,Left,Right'; $form.Controls.Add($progress)
$status = New-Object System.Windows.Forms.Label; $status.Text='Pronto'
$status.Location=New-Object System.Drawing.Point(22,783); $status.Size=New-Object System.Drawing.Size(880,22); $status.Anchor='Bottom,Left,Right'
$status.ForeColor=[System.Drawing.Color]::FromArgb(125,202,159); $form.Controls.Add($status)
$log = New-Object System.Windows.Forms.TextBox; $log.Multiline=$true; $log.ReadOnly=$true; $log.ScrollBars='Vertical'
$log.Location=New-Object System.Drawing.Point(22,809); $log.Size=New-Object System.Drawing.Size(880,65); $log.Anchor='Bottom,Left,Right'
$log.BackColor=[System.Drawing.Color]::FromArgb(19,22,28); $log.ForeColor=[System.Drawing.Color]::FromArgb(215,220,230); $form.Controls.Add($log)
$timer = New-Object System.Windows.Forms.Timer; $timer.Interval=700

function Read-OptionsValue([string]$Name) {
    $optionsPath = Join-Path $script:Root 'options.ini'
    if (-not (Test-Path -LiteralPath $optionsPath -PathType Leaf)) { return $null }
    # File.ReadAllText honours UTF-8/UTF-16 BOMs, including files saved by PowerShell 5.
    $contents = [System.IO.File]::ReadAllText($optionsPath)
    foreach ($line in ($contents -split '\r?\n')) {
        $entry = ($line -split '[;#]', 2)[0].Trim()
        if ([string]::IsNullOrWhiteSpace($entry)) { continue }
        $parts = $entry -split '=', 2
        if ($parts.Count -eq 2 -and [string]::Equals($parts[0].Trim(), $Name, [System.StringComparison]::OrdinalIgnoreCase)) {
            return $parts[1].Trim()
        }
    }
    return $null
}

function Read-Settings {
    $selectedLogMode = $script:LogModeValues[[Math]::Max(0,[Math]::Min(2,$logMode.SelectedIndex))]
    $selectedDStorageOrdering = $script:DStorageOrderingValues[[Math]::Max(0,[Math]::Min(1,$dstorageOrdering.SelectedIndex))]
    return @{ LarpExecutable=$script:Boxes.LarpExecutable.Text.Trim(); GameDirectory=$script:Boxes.GameDirectory.Text.Trim();
        CacheDirectory=$script:Boxes.CacheDirectory.Text.Trim(); PipelineDirectory=$script:Boxes.PipelineDirectory.Text.Trim();
        DataDirectory=$script:Boxes.DataDirectory.Text.Trim(); ShaderReplaceDirectory=$script:Boxes.ShaderReplaceDirectory.Text.Trim();
        DlssDirectory=$script:Boxes.DlssDirectory.Text.Trim(); FsrDirectory=$script:Boxes.FsrDirectory.Text.Trim();
        OutputResolution=[string]$outputResolution.SelectedItem;
        Console=$console.SelectedIndex; Input=$inputMode.SelectedIndex; Threads=[string]$threads.SelectedItem; LogMode=$selectedLogMode;
        FsrExperimentalSwapChain=[bool]$fsrFgProxy.Checked;
        PipelineHoldDrawn=[bool]$pipelineHoldDrawn.Checked; AntiLag2=[bool]$antiLag2.Checked;
        DescriptorStripes=[int]$descriptorStripes.SelectedIndex; DirectStorageOrdering=$selectedDStorageOrdering }
}
function Save-Settings {
    if (-not (Test-Path -LiteralPath $script:ConfigDir -PathType Container)) { New-Item -ItemType Directory -Path $script:ConfigDir -Force | Out-Null }
    Read-Settings | ConvertTo-Json -Depth 3 | Set-Content -LiteralPath $script:ConfigFile -Encoding UTF8
    $log.AppendText("Configurazione salvata.`r`n")
}
function Get-LarpLogDirectory {
    $settings = Read-Settings
    if ([string]::IsNullOrWhiteSpace($settings.LarpExecutable)) { throw 'Seleziona prima larp.exe.' }
    $exeDirectory = Split-Path -Path $settings.LarpExecutable -Parent
    $directory = Join-Path $exeDirectory 'logs'
    if (-not (Test-Path -LiteralPath $directory -PathType Container)) {
        New-Item -ItemType Directory -Path $directory -Force | Out-Null
    }
    return $directory
}
function Ensure-D3D12AgilityRuntime([string]$Executable) {
    $exeDirectory = Split-Path -Path $Executable -Parent
    $runtimeDirectory = Join-Path $exeDirectory 'D3D12'
    $corePath = Join-Path $runtimeDirectory 'D3D12Core.dll'
    $layersPath = Join-Path $runtimeDirectory 'd3d12SDKLayers.dll'

    $currentVersion = ''
    if (Test-Path -LiteralPath $corePath -PathType Leaf) {
        try { $currentVersion = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($corePath).FileVersion } catch {}
    }
    $versionMatch = [regex]::Match([string]$currentVersion, '^(?<major>\d+)\.(?<minor>\d+)\.(?<patch>\d+)')
    $usableVersion = $false
    if ($versionMatch.Success) {
        $major = [int]$versionMatch.Groups['major'].Value
        $minor = [int]$versionMatch.Groups['minor'].Value
        $patch = [int]$versionMatch.Groups['patch'].Value
        $usableVersion = ($major -eq 1 -and ($minor -gt 620 -or ($minor -eq 620 -and $patch -ge 2)))
    }
    if ($usableVersion) {
        $log.AppendText(("D3D12 Agility: runtime {0} trovato accanto a larp.exe." -f $currentVersion) + [Environment]::NewLine)
        if (-not (Test-Path -LiteralPath $layersPath -PathType Leaf)) {
            $log.AppendText("D3D12 Agility: d3d12SDKLayers.dll non presente; DRED verrà comunque richiesto al runtime." + [Environment]::NewLine)
        }
        return
    }

    $packageUrl = 'https://api.nuget.org/v3-flatcontainer/microsoft.direct3d.d3d12/1.620.2/microsoft.direct3d.d3d12.1.620.2.nupkg'
    $expectedSha512 = 'd683ff7f5726906c3f43d299f6cdd4b1cad22f8329ccd27b3492d0a1413d9904102b8d543419bec3b3545c86bf49f6a500ebf42d95c999aa0969e5d693032735'
    $workDirectory = Join-Path $env:TEMP ('LarpLauncher-D3D12-' + [Guid]::NewGuid().ToString('N'))
    $packagePath = Join-Path $workDirectory 'Microsoft.Direct3D.D3D12.1.620.2.nupkg'

    try {
        New-Item -ItemType Directory -Path $workDirectory -Force | Out-Null
        $previousProtocol = [Net.ServicePointManager]::SecurityProtocol
        try {
            [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
            $log.AppendText("D3D12 Agility: download del runtime Microsoft 1.620.2 da NuGet..." + [Environment]::NewLine)
            Invoke-WebRequest -Uri $packageUrl -OutFile $packagePath -UseBasicParsing -TimeoutSec 180 -ErrorAction Stop | Out-Null
        } finally {
            [Net.ServicePointManager]::SecurityProtocol = $previousProtocol
        }

        $actualSha512 = (Get-FileHash -LiteralPath $packagePath -Algorithm SHA512 -ErrorAction Stop).Hash.ToLowerInvariant()
        if ($actualSha512 -ne $expectedSha512) {
            throw 'Hash SHA-512 del pacchetto NuGet non corrispondente; il runtime non verrà installato.'
        }

        $extractDirectory = Join-Path $workDirectory 'extract'
        # NuGet packages are ZIP containers, but Expand-Archive rejects the .nupkg extension on Windows PowerShell 5.1.
        Add-Type -AssemblyName System.IO.Compression.FileSystem -ErrorAction Stop
        [System.IO.Compression.ZipFile]::ExtractToDirectory($packagePath, $extractDirectory)
        $sourceDirectory = Join-Path $extractDirectory 'build\native\bin\x64'
        $sourceCore = Join-Path $sourceDirectory 'D3D12Core.dll'
        $sourceLayers = Join-Path $sourceDirectory 'd3d12SDKLayers.dll'
        foreach ($sourceFile in @($sourceCore,$sourceLayers)) {
            if (-not (Test-Path -LiteralPath $sourceFile -PathType Leaf)) {
                throw ("Il pacchetto verificato non contiene {0}." -f [System.IO.Path]::GetFileName($sourceFile))
            }
        }

        $downloadedVersion = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($sourceCore).FileVersion
        if ($downloadedVersion -notmatch '^1\.620\.2(\.|$)') {
            throw ("Versione inattesa di D3D12Core.dll nel pacchetto: {0}." -f $downloadedVersion)
        }

        New-Item -ItemType Directory -Path $runtimeDirectory -Force | Out-Null
        Copy-Item -LiteralPath $sourceCore -Destination $corePath -Force
        Copy-Item -LiteralPath $sourceLayers -Destination $layersPath -Force
        $installedVersion = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($corePath).FileVersion
        if ($installedVersion -notmatch '^1\.620\.2(\.|$)') {
            throw ("Verifica finale di D3D12Core.dll non riuscita: {0}." -f $installedVersion)
        }
        $log.AppendText(("D3D12 Agility: Microsoft runtime {0} installato e hash SHA-512 verificato in {1}." -f $installedVersion,$runtimeDirectory) + [Environment]::NewLine)
    } catch {
        $failure = $_.Exception.Message
        $log.AppendText(("D3D12 Agility: installazione automatica non riuscita: {0}" -f $failure) + [Environment]::NewLine)
        throw ("LARP non è stato avviato perché manca il runtime D3D12 Agility SDK richiesto. Connettiti a NuGet e riprova. Dettaglio: {0}" -f $failure)
    } finally {
        if (Test-Path -LiteralPath $workDirectory -PathType Container) {
            Remove-Item -LiteralPath $workDirectory -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

function Write-FsrSdkDiagnostics([string]$Path,[string]$Executable) {
    $exeDirectory = Split-Path -Path $Executable -Parent
    $osVersion = [Environment]::OSVersion.Version
    if ($osVersion.Major -lt 10 -or ($osVersion.Major -eq 10 -and $osVersion.Build -lt 22000)) {
        $log.AppendText("AMD FSR: Windows $($osVersion.Major).$($osVersion.Build) rilevato. FSR Frame Generation ML 4.0.2 richiede Windows 11; il runtime può offrire il fallback analitico 3.1.6. Verifica le versioni nel log LARP.`r`n")
    } else {
        $log.AppendText("AMD FSR: Windows $($osVersion.Major).$($osVersion.Build) rilevato; requisito OS per FSR Frame Generation ML 4.0.2 soddisfatto.`r`n")
    }
    $configuredPath = $Path
    $loaderName = 'amd_fidelityfx_loader_dx12.dll'
    $configuredUsable = -not [string]::IsNullOrWhiteSpace($Path) -and
        (Test-Path -LiteralPath $Path -PathType Container) -and
        (Test-Path -LiteralPath (Join-Path $Path $loaderName) -PathType Leaf)
    if (-not $configuredUsable) {
        $fallbackPath = Join-Path $exeDirectory 'fsr'
        $fallbackUsable = (Test-Path -LiteralPath $fallbackPath -PathType Container) -and
            (Test-Path -LiteralPath (Join-Path $fallbackPath $loaderName) -PathType Leaf)
        if ($fallbackUsable) {
            $Path = $fallbackPath
            $log.AppendText("AMD FSR: uso il percorso automatico accanto a larp.exe: $Path`r`n")
        } else {
            if ([string]::IsNullOrWhiteSpace($configuredPath)) {
                $log.AppendText("AMD FSR: percorso personalizzato non impostato e loader non trovato nella cartella automatica fsr accanto a larp.exe.`r`n")
            } else {
                $log.AppendText("AMD FSR: il percorso configurato non contiene ${loaderName}: $configuredPath; loader automatico non trovato in $fallbackPath.`r`n")
            }
            $Path = $null
        }
    }

    if ($Path) {
        $expected = @(
            'amd_fidelityfx_loader_dx12.dll',
            'amd_fidelityfx_upscaler_dx12.dll',
            'amd_fidelityfx_framegeneration_dx12.dll'
        )
        $missing = @()
        foreach ($file in $expected) {
            if (-not (Test-Path -LiteralPath (Join-Path $Path $file) -PathType Leaf)) { $missing += $file }
        }
        if ($missing.Count -gt 0) {
            $log.AppendText("AMD FSR: cartella incompleta ($Path); DLL mancanti: $($missing -join ', '). Il runtime potrebbe non offrire upscaling o Frame Generation.`r`n")
        } else {
            $badSignatures = @()
            foreach ($file in $expected) {
                try {
                    $signature = Get-AuthenticodeSignature -FilePath (Join-Path $Path $file) -ErrorAction Stop
                    if ($signature.Status -ne 'Valid') { $badSignatures += "$file ($($signature.Status))" }
                } catch { $badSignatures += "$file (verifica non riuscita)" }
            }
            if ($badSignatures.Count -eq 0) {
                $log.AppendText("AMD FSR: loader, upscaler e frame generation presenti; firme Authenticode valide. Il log LARP confermerà le versioni effettivamente offerte.`r`n")
            } else {
                $log.AppendText("AMD FSR: attenzione, firme Authenticode non valide o non verificabili: $($badSignatures -join ', ').`r`n")
            }
        }
    }

    $agilityCore = Join-Path $exeDirectory 'D3D12\D3D12Core.dll'
    if (Test-Path -LiteralPath $agilityCore -PathType Leaf) {
        $log.AppendText("D3D12 Agility: D3D12Core.dll presente accanto a larp.exe.`r`n")
    } else {
        $log.AppendText("D3D12 Agility: D3D12\D3D12Core.dll non trovato accanto a larp.exe; verifica che il pacchetto includa il runtime D3D12 Agility richiesto dalla versione FSR FG installata.`r`n")
    }
}
function Start-Larp([bool]$Preload) {
    try {
        $settings=Read-Settings
        if ([string]::IsNullOrWhiteSpace($settings.LarpExecutable) -or -not (Test-Path -LiteralPath $settings.LarpExecutable -PathType Leaf)) { throw 'larp.exe non trovato: selezionalo nel primo campo.' }
        $launchExe = Get-LaunchExecutable $settings.LarpExecutable
        if (-not $Preload -and -not (Test-GameFolder $settings.GameDirectory)) { throw "La cartella scelta deve contenere $gameExeName." }
        foreach ($path in @($settings.CacheDirectory,$settings.DataDirectory,$settings.PipelineDirectory)) {
            if ([string]::IsNullOrWhiteSpace($path)) { throw 'Imposta i percorsi cache, pipeline e dati.' }
            if (-not (Test-Path -LiteralPath $path -PathType Container)) { New-Item -ItemType Directory -Path $path -Force | Out-Null }
        }
        Save-Settings
        Ensure-D3D12AgilityRuntime $launchExe
        if (-not $Preload) { Write-FsrSdkDiagnostics $settings.FsrDirectory $launchExe }
        $env:LARP_ROOT=$script:Root
        if (-not $Preload -and -not [string]::IsNullOrWhiteSpace($settings.GameDirectory)) { $env:LARP_GAME_DIR=$settings.GameDirectory }
        else { Remove-Item Env:\LARP_GAME_DIR -ErrorAction SilentlyContinue }
        $env:LARP_CACHE_DIR=$settings.CacheDirectory
        $env:LARP_DATA_DIR=$settings.DataDirectory
        $env:LARP_PIPELINE_CACHE_DIR=$settings.PipelineDirectory
        if (-not $Preload) {
            $ordering = [string]$settings.DirectStorageOrdering
            if ($script:DStorageOrderingValues -notcontains $ordering) { $ordering = 'weighted' }
            $env:LARP_DSTORAGE_ORDERING = $ordering
            $orderingLabel = if ($ordering -eq 'fifo') { 'FIFO (Vodka)' } else { 'Weighted (attuale)' }
            $log.AppendText(("Ordinamento DirectStorage: {0}; applicato al prossimo avvio del gioco." -f $orderingLabel) + [Environment]::NewLine)
        } else {
            Remove-Item Env:\LARP_DSTORAGE_ORDERING -ErrorAction SilentlyContinue
        }
        if (-not $Preload) {
            $chosenResolution = [string]$settings.OutputResolution
            if ([string]::IsNullOrWhiteSpace($chosenResolution) -or $chosenResolution -eq 'Auto (monitor principale)') {
                $chosenResolution = Get-PrimaryDisplayResolution
                if ([string]::IsNullOrWhiteSpace($chosenResolution)) {
                    throw 'Non riesco a rilevare la risoluzione fisica del monitor. Scegli una risoluzione manuale nel launcher.'
                }
                $resolutionSource = 'monitor principale'
            } else {
                $resolutionSource = 'selezione manuale'
            }
            if ($chosenResolution -notmatch '^(?<w>[0-9]{3,5})x(?<h>[0-9]{3,5})$') {
                throw "Risoluzione non valida: $chosenResolution."
            }
            $resolutionWidth = [int]$Matches['w']
            $resolutionHeight = [int]$Matches['h']
            if ($resolutionWidth -lt 640 -or $resolutionHeight -lt 480 -or
                $resolutionWidth -gt 16384 -or $resolutionHeight -gt 8640) {
                throw "Risoluzione fuori dai limiti supportati: $chosenResolution."
            }
            $env:LARP_RESOLUTION = $chosenResolution
            $log.AppendText(("Risoluzione di rendering: {0} ({1}); applicata prima della creazione della swapchain." -f $chosenResolution,$resolutionSource) + [Environment]::NewLine)
        } else {
            Remove-Item Env:\LARP_RESOLUTION -ErrorAction SilentlyContinue
        }
        # AMD's release option is kept in options.ini; the runtime consumes the
        # same value through LARP_FSR_FG_VERSION. Blank/missing leaves any
        # caller-provided environment value untouched.
        $fsrFgVersion = Read-OptionsValue 'fsr_fg_version'
        if (-not [string]::IsNullOrWhiteSpace($fsrFgVersion)) {
            $env:LARP_FSR_FG_VERSION = $fsrFgVersion
            $log.AppendText("AMD FSR Frame Generation provider: $fsrFgVersion (options.ini)." + [Environment]::NewLine)
        }

        # Descriptor lock striping is selected before larp.exe starts. The
        # runtime reads it when each descriptor heap is created, so changing
        # the selection requires starting a new LARP process.
        if (-not $Preload) {
            $descriptorMode = [Math]::Max(0,[Math]::Min(2,[int]$settings.DescriptorStripes))
            $descriptorLockCounts = @(64,1024,16384)
            $descriptorMemory = @('4 KiB','64 KiB','1 MiB')
            $env:LARP_DESCRIPTOR_STRIPES = [string]$descriptorMode
            $lockMessage = 'Descriptor locks: mode ' + [string]$descriptorMode + ' (' + [string]$descriptorLockCounts[$descriptorMode] + ' locks, about ' + $descriptorMemory[$descriptorMode] + ' per heap).'
            $log.AppendText($lockMessage + [Environment]::NewLine)
        } else {
            Remove-Item Env:\LARP_DESCRIPTOR_STRIPES -ErrorAction SilentlyContinue
        }

        # DRED is low-overhead and records the exact GPU command/page fault on device removal.
        # Keep the full D3D12 debug layer off unless a later DRED report asks for it.
        $env:LARP_D3D12_DRED='1'
        Remove-Item Env:\LARP_AGILITY -ErrorAction SilentlyContinue
        $log.AppendText("D3D12 diagnostics: DRED breadcrumbs and page-fault data enabled." + [Environment]::NewLine)

        # Apply the selected runtime tracing mode before either the game or offline preloader starts.
        # The release build is capped at INFO; diagnostic builds can expose DEBUG and TRACE.
        switch ([string]$settings.LogMode) {
            'off' {
                $env:LARP_LOG_MODE = 'off'
                $env:LARP_LOG = 'off'
                $logModeLabel = 'Disattivati'
            }
            'ultimate' {
                $env:LARP_LOG_MODE = 'ultimate'
                $env:LARP_LOG = 'trace'
                $logModeLabel = 'Ultimate (TRACE completo)'
            }
            default {
                $env:LARP_LOG_MODE = 'normal'
                $env:LARP_LOG = 'debug'
                $logModeLabel = 'Normali'
            }
        }
        # Standard streams are redirected by Start-Process below. Do not let an
        # inherited LARP_LOG_FILE create a second writer to the same runtime log.
        Remove-Item Env:\LARP_LOG_FILE -ErrorAction SilentlyContinue
        $log.AppendText("Modalità log: $logModeLabel.`r`n")

        $optionalPaths=@{ LARP_SHADER_REPLACE=$settings.ShaderReplaceDirectory; LARP_DLSS_PATH=$settings.DlssDirectory; LARP_FSR_PATH=$settings.FsrDirectory }
        foreach ($key in $optionalPaths.Keys) {
            $path=[string]$optionalPaths[$key]
            $validDirectory = -not [string]::IsNullOrWhiteSpace($path) -and (Test-Path -LiteralPath $path -PathType Container)
            if ($key -eq 'LARP_FSR_PATH' -and $validDirectory) {
                $validDirectory = Test-Path -LiteralPath (Join-Path $path 'amd_fidelityfx_loader_dx12.dll') -PathType Leaf
                if (-not $validDirectory) {
                    $log.AppendText("AMD FSR: il percorso selezionato non contiene amd_fidelityfx_loader_dx12.dll; provo il percorso automatico accanto a larp.exe.`r`n")
                }
            }
            if ($validDirectory) { Set-Item -Path ("Env:\"+$key) -Value $path }
            else { Remove-Item -Path ("Env:\"+$key) -ErrorAction SilentlyContinue }
        }

        # Frame generation and its provider remain user-editable in the in-game
        # F10 menu. Never pin them in the launcher environment: that marks both
        # settings as fixed and prevents turning interpolation on or off there.
        Remove-Item Env:\LARP_FRAME_GENERATION,Env:\LARP_FRAME_GENERATOR -ErrorAction SilentlyContinue
        if (-not $Preload) {
            $log.AppendText("Frame Generation: controllo dal menu F10; su AMD richiede Upscaler = FSR.`r`n")
        }
        if (-not $Preload -and $settings.FsrExperimentalSwapChain) {
            $env:LARP_FSR_FG_PROXY='1'
        } else {
            Remove-Item Env:\LARP_FSR_FG_PROXY -ErrorAction SilentlyContinue
        }

        if (-not $Preload -and $settings.PipelineHoldDrawn) {
            $env:LARP_PIPELINE_HOLD='drawn'
        } else {
            Remove-Item Env:\LARP_PIPELINE_HOLD -ErrorAction SilentlyContinue
        }

        if (-not $Preload -and $settings.AntiLag2) {
            $env:LARP_ANTILAG2='1'
        } else {
            Remove-Item Env:\LARP_ANTILAG2 -ErrorAction SilentlyContinue
        }

        if ($Preload) {
            Remove-Item Env:\LARP_CONTROLS,Env:\LARP_PROMPTS -ErrorAction SilentlyContinue
        } else {
            switch ($inputMode.SelectedIndex) {
                1 { $env:LARP_CONTROLS='mnk'; $env:LARP_PROMPTS='keys' }
                2 { $env:LARP_CONTROLS='pad'; $env:LARP_PROMPTS='auto' }
                default { Remove-Item Env:\LARP_CONTROLS,Env:\LARP_PROMPTS -ErrorAction SilentlyContinue }
            }
        }

        # This is now a separate CLI command. Do not trigger the legacy
        # in-game preload branch through an inherited environment variable.
        Remove-Item Env:\LARP_PRELOAD,Env:\LARP_PRELOAD_CPU,Env:\LARP_COMPILER_GUARD -ErrorAction SilentlyContinue
        if ($settings.Threads -and $settings.Threads -ne 'Automatico') { $env:LARP_PRELOAD_THREADS=$settings.Threads }
        else { Remove-Item Env:\LARP_PRELOAD_THREADS -ErrorAction SilentlyContinue }

        $script:TaskIsPreload = $Preload
        if ($Preload) {
            $script:ProgressFile = Join-Path $settings.PipelineDirectory 'preload-progress.txt'
            Remove-Item -LiteralPath $script:ProgressFile -Force -ErrorAction SilentlyContinue
            $env:LARP_PRELOAD_PROGRESS_FILE = $script:ProgressFile
            $progress.Value = 0
            $progressLabel.Text = 'Preload: preparazione del catalogo pipeline...'
            $status.Text = 'LARP: precaricamento offline avviato.'
            $argsList=@('preload')
            $commandText=([System.IO.Path]::GetFileName($launchExe) + ' preload (offline, senza caricare il gioco)')
        } else {
            $script:ProgressFile = $null
            Remove-Item Env:\LARP_PRELOAD_PROGRESS_FILE -ErrorAction SilentlyContinue
            $consoleName=if ($console.SelectedIndex -eq 1) {'series-x'} else {'series-s'}
            $game=Join-Path $settings.GameDirectory $gameExeName
            $argsList=@('run',('"'+$game+'"'),'--console',$consoleName,'--execute')
            $commandText=([System.IO.Path]::GetFileName($launchExe) + ' run "' + $game + '" --console ' + $consoleName + ' --execute')
        }
        $script:LogDirectory = Get-LarpLogDirectory
        $stamp = Get-Date -Format 'yyyyMMdd-HHmmss-fff'
        $runtimePrefix = if ($settings.LogMode -eq 'ultimate') { 'ulog' } else { 'log' }
        $script:ConsoleLog = Join-Path $script:LogDirectory "larp-console-$stamp.log"
        $script:RuntimeLog = Join-Path $script:LogDirectory "$runtimePrefix-$stamp.log"
        $script:Process=Start-Process -FilePath $launchExe -ArgumentList $argsList -WorkingDirectory $script:Root -RedirectStandardOutput $script:ConsoleLog -RedirectStandardError $script:RuntimeLog -PassThru
        $timer.Start()
        $preload.Enabled=$false
        $launch.Enabled=$false
        $taskName=if ($Preload) {'precaricamento offline shader/pipeline'} else {'gioco'}
        $status.Text="LARP: $taskName avviato (PID $($script:Process.Id))."
        if (-not [string]::IsNullOrWhiteSpace($script:Zen5SelectionReason)) {
            $log.AppendText($script:Zen5SelectionReason + [Environment]::NewLine)
        }
        $log.AppendText('Avviato: ' + $commandText + [Environment]::NewLine)
        $log.AppendText("Log runtime: $script:RuntimeLog`r`nLog console: $script:ConsoleLog`r`n")
        if ($Preload) { $log.AppendText("Il gioco NON e' stato avviato ne' mappato. Al completamento premi Avvia LARP." + [Environment]::NewLine) }
    } catch { [System.Windows.Forms.MessageBox]::Show($_.Exception.Message,'LARP Launcher','OK','Warning') | Out-Null }
}

$detect.Add_Click({
    $status.Text='Ricerca automatica del gioco...'; $form.Refresh()
    $game=Find-GameFolder $script:Boxes.GameDirectory.Text
    if ($game) { $script:Boxes.GameDirectory.Text=$game; $status.Text="Gioco trovato: $game" }
    else { $status.Text='Gioco non trovato: usa Sfoglia... per scegliere la cartella.' }
    $exe=Find-LarpExecutable; if ($exe) { $script:Boxes.LarpExecutable.Text=$exe }
})
$save.Add_Click({ try { Save-Settings; $status.Text="Percorsi salvati in $script:ConfigFile" } catch { [System.Windows.Forms.MessageBox]::Show($_.Exception.Message,'LARP Launcher') | Out-Null } })
$openLogs.Add_Click({
    try {
        $directory = Get-LarpLogDirectory
        Start-Process -FilePath 'explorer.exe' -ArgumentList ('"' + $directory + '"')
    } catch { [System.Windows.Forms.MessageBox]::Show($_.Exception.Message,'LARP Launcher','OK','Warning') | Out-Null }
})
$exportLogs.Add_Click({
    try {
        if ($null -ne $script:Process -and -not $script:Process.HasExited) {
            throw 'Chiudi prima LARP/GTA 6, poi crea il pacchetto diagnostico.'
        }
        $settings = Read-Settings
        if ([string]::IsNullOrWhiteSpace($settings.LarpExecutable) -or -not (Test-Path -LiteralPath $settings.LarpExecutable -PathType Leaf)) {
            throw 'larp.exe non trovato: selezionalo nel primo campo.'
        }
        $directory = Get-LarpLogDirectory
        if (-not [string]::IsNullOrWhiteSpace($settings.DataDirectory)) { $env:LARP_DATA_DIR = $settings.DataDirectory }
        $zipProcess = Start-Process -FilePath $settings.LarpExecutable -ArgumentList @('zip-logs') -WorkingDirectory $script:Root -Wait -PassThru -NoNewWindow
        if ($zipProcess.ExitCode -ne 0) { throw "larp zip-logs terminato con codice $($zipProcess.ExitCode)." }
        $status.Text = 'Pacchetto diagnostico creato.'
        $log.AppendText("Pacchetto diagnostico creato in $directory. Allegalo alla chat.`r`n")
        Start-Process -FilePath 'explorer.exe' -ArgumentList ('"' + $directory + '"')
    } catch { [System.Windows.Forms.MessageBox]::Show($_.Exception.Message,'LARP Launcher','OK','Warning') | Out-Null }
})
$preload.Add_Click({ Start-Larp $true })
$launch.Add_Click({ Start-Larp $false })
function Update-PreloadProgress {
    if ([string]::IsNullOrWhiteSpace($script:ProgressFile) -or -not (Test-Path -LiteralPath $script:ProgressFile -PathType Leaf)) { return }
    try {
        $values = @{}
        foreach ($line in [System.IO.File]::ReadAllLines($script:ProgressFile)) {
            $parts = $line -split '=',2
            if ($parts.Count -eq 2) { $values[$parts[0]] = $parts[1] }
        }
        $phase = [string]$values['phase']
        $processed = [int64]$values['processed']
        $total = [int64]$values['total']
        if ($total -gt 0) {
            $ratio = [Math]::Min(1.0, [double]$processed / [double]$total)
            $progress.Value = [Math]::Max(0,[Math]::Min(1000,[int][Math]::Round($ratio * 1000)))
            $percent = $ratio * 100.0
            $rate = [double]::Parse([string]$values['rate_pps'],[System.Globalization.CultureInfo]::InvariantCulture)
            $etaSeconds = [int64]$values['eta_s']
            $etaText = if ($etaSeconds -ge 0) { '{0:N0} s' -f $etaSeconds } else { 'calcolo...' }
            $created = [int64]$values['created']
            $loaded = [int64]$values['loaded']
            $cached = [int64]$values['cached']
            $manifestCached = [int64]$values['manifest_cached']
            $deferredRam = [int64]$values['deferred_ram']
            $deferredGpu = [int64]$values['deferred_gpu']
            $skippedPolicy = [int64]$values['skipped_policy']
            $failed = [int64]$values['failed']
            $reused = $loaded + $cached + $manifestCached
            $deferred = $deferredRam + $deferredGpu
            $progressLabel.Text = ('Pipeline: {0:N0} / {1:N0} ({2:N1}%) | {3:N1}/s | ETA {4} | nuove {5:N0}, cache {6:N0}, rinviate {7:N0}, escluse {8:N0}, errori {9:N0}' -f $processed,$total,$percent,$rate,$etaText,$created,$reused,$deferred,$skippedPolicy,$failed)
        } else {
            $progressLabel.Text = "Preload: $phase..."
            $progress.Value = 0
        }
        switch ($phase) {
            'preparing' { $status.Text = 'Lettura del catalogo e preparazione degli shader...' }
            'compiling' { $status.Text = 'Compilazione / caricamento delle pipeline in corso...' }
            'saving' { $status.Text = 'Pipeline elaborate: scrittura delle cache del driver su disco...' }
            'completed' { $status.Text = 'Preload offline completato senza rinvii. Ora puoi avviare LARP.' }
            'completed_partial' { $status.Text = 'Preload completato parzialmente: alcune pipeline saranno compilate su richiesta o sono state escluse per sicurezza.' }
            'failed' { $status.Text = 'Preload offline non riuscito: controlla il log.' }
            default { }
        }
    } catch { }
}
$timer.Add_Tick({
    if ($script:TaskIsPreload) { Update-PreloadProgress }
    if ($null -ne $script:Process) { try { if ($script:Process.HasExited) {
        $exitCode=$script:Process.ExitCode
        $timer.Stop()
        if ($script:TaskIsPreload -and $exitCode -eq 0) {
            $progress.Value = 1000
            $finalPhase = 'completed'
            if ($script:ProgressFile -and (Test-Path -LiteralPath $script:ProgressFile)) {
                foreach ($line in [System.IO.File]::ReadAllLines($script:ProgressFile)) {
                    $parts = $line -split '=',2
                    if ($parts.Count -eq 2 -and $parts[0] -eq 'phase') { $finalPhase = $parts[1]; break }
                }
            }
            if ($finalPhase -eq 'completed_partial') {
                $status.Text='Preload parziale: alcune pipeline sono state rinviate, escluse o non compilate. Controlla il riepilogo.'
            } else {
                $status.Text='Preload offline completato. Ora puoi avviare LARP.'
            }
            # Keep the detailed counters written by Update-PreloadProgress visible.
            $log.AppendText("Pipeline offline elaborate e cache del driver salvate. Il gioco non e' stato caricato in questa fase." + [Environment]::NewLine)
        } elseif ($script:TaskIsPreload) {
            $status.Text="Preload offline non riuscito (codice $exitCode)."
            $log.AppendText("Preload fallito. Se manca il catalogo, avvia prima il gioco normalmente una volta e chiudilo per salvare le pipeline." + [Environment]::NewLine)
        } else {
            $status.Text="LARP terminato (codice $exitCode)."
            $log.AppendText("Processo terminato con codice $exitCode." + [Environment]::NewLine)
        }
        $script:Process.Dispose()
        $script:Process=$null
        $script:TaskIsPreload=$false
        $preload.Enabled=$true
        $launch.Enabled=$true
    } } catch {} }
})
if ($null -ne $config) {
    if ($config.PSObject.Properties['OutputResolution']) {
        $savedResolution = [string]$config.OutputResolution
        if (-not [string]::IsNullOrWhiteSpace($savedResolution)) {
            $resolutionIndex = $outputResolution.Items.IndexOf($savedResolution)
            if ($resolutionIndex -lt 0 -and $savedResolution -match '^[0-9]{3,5}x[0-9]{3,5}$') {
                [void]$outputResolution.Items.Add($savedResolution)
                $resolutionIndex = $outputResolution.Items.IndexOf($savedResolution)
            }
            if ($resolutionIndex -ge 0) { $outputResolution.SelectedIndex = $resolutionIndex }
        }
    }
    if ($config.PSObject.Properties['Console']) { $console.SelectedIndex=[Math]::Max(0,[Math]::Min(1,[int]$config.Console)) }
    if ($config.PSObject.Properties['Input']) { $inputMode.SelectedIndex=[Math]::Max(0,[Math]::Min(2,[int]$config.Input)) }
    if ($config.PSObject.Properties['Threads']) { $index=$threads.Items.IndexOf([string]$config.Threads); if ($index -ge 0) { $threads.SelectedIndex=$index } }
    if ($config.PSObject.Properties['FsrExperimentalSwapChain']) { $fsrFgProxy.Checked=[bool]$config.FsrExperimentalSwapChain }
    if ($config.PSObject.Properties['PipelineHoldDrawn']) { $pipelineHoldDrawn.Checked=[bool]$config.PipelineHoldDrawn }
    if ($config.PSObject.Properties['AntiLag2']) { $antiLag2.Checked=[bool]$config.AntiLag2 }
    if ($config.PSObject.Properties['DescriptorStripes']) {
        $mode = [int]$config.DescriptorStripes
        if ($mode -lt 0 -or $mode -gt 2) { $mode = 0 }
        $descriptorStripes.SelectedIndex = $mode
    }
    if ($config.PSObject.Properties['DirectStorageOrdering']) {
        $savedOrdering = ([string]$config.DirectStorageOrdering).Trim().ToLowerInvariant()
        $dstorageOrdering.SelectedIndex = if ($savedOrdering -eq 'fifo') { 1 } else { 0 }
    }
    if ($config.PSObject.Properties['LogMode']) {
        $savedLogMode = [string]$config.LogMode
        if ($savedLogMode -eq 'all') { $savedLogMode = 'ultimate' }
        $savedLogIndex = [array]::IndexOf($script:LogModeValues, $savedLogMode)
        $logMode.SelectedIndex = if ($savedLogIndex -ge 0) { $savedLogIndex } else { 1 }
    }
}
$logMode.Add_SelectedIndexChanged({
    try {
        Save-Settings
        $status.Text = 'Modalità log salvata: sarà applicata al prossimo avvio.'
    } catch {
        [System.Windows.Forms.MessageBox]::Show($_.Exception.Message,'LARP Launcher','OK','Warning') | Out-Null
    }
})
$dstorageOrdering.Add_SelectedIndexChanged({
    try {
        Save-Settings
        $mode = if ($dstorageOrdering.SelectedIndex -eq 1) { 'FIFO (Vodka)' } else { 'Weighted (attuale)' }
        $status.Text = "Ordinamento DirectStorage salvato: $mode. Sarà applicato al prossimo avvio."
    } catch {
        [System.Windows.Forms.MessageBox]::Show($_.Exception.Message,'LARP Launcher','OK','Warning') | Out-Null
    }
})
if (-not $defaultExe) { $status.Text='larp.exe non trovato. Compila con cargo build --release -p larp oppure seleziona il binario.'; $status.ForeColor=[System.Drawing.Color]::FromArgb(238,184,112) }
elseif (-not $defaultGame) { $status.Text='Gioco non trovato: seleziona la cartella con game_scarlett_master.exe.'; $status.ForeColor=[System.Drawing.Color]::FromArgb(238,184,112) }
[void]$form.ShowDialog()
