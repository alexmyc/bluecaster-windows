#Requires -Version 5.1
<#
.SYNOPSIS
    Installs (or configures / uninstalls) Microsoft WHQL-signed VB-Audio Virtual
    Cable so BlueCaster Hi-Fi uses `CABLE In 16ch (VB-Audio Virtual Cable)` exclusively
    as a clean 2-channel stereo, 24-bit, 48000 Hz independent playback endpoint
    ("BlueCaster Hi-Fi Headphones") without touching built-in speakers, Secure Boot,
    or the Bluetooth adapter driver.
.DESCRIPTION
    - Verifies the exact SHA-256 of VB-Audio's official signed pack
      (VBCABLE_Driver_Pack46.zip) before extracting or running setup.
    - Installs silently (zero reboot required on Windows 10/11) if not already installed.
    - Permanently hides the inferior `CABLE Input (VB-Audio Virtual Cable)` endpoint
      via `IPolicyConfig::SetEndpointVisibility(id, FALSE)`.
    - Configures `CABLE In 16ch (VB-Audio Virtual Cable)` to 2-channel stereo,
      24-bit, 48000 Hz via `IPolicyConfig::SetDeviceFormat`.
    - Hides `CABLE In 16ch` while idle so zero `CABLE` devices clutter Windows'
      playback list until headphones actively connect.
.PARAMETER Uninstall
    Removes VB-Audio Virtual Cable cleanly via its official uninstaller.
#>
[CmdletBinding()]
param(
    [switch]$Uninstall
)

$ErrorActionPreference = "Stop"

$IsAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if (-not $IsAdmin) {
    throw "Please run this script from an Administrator PowerShell window."
}

$Workspace  = Split-Path -Parent $PSScriptRoot
$PackUrl    = "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack46.zip"
$PackSha256 = "bc44e8974191a5a2427d6c979e2dab08dbb09925f3f435dfa2f0ba3e45b6eb90"
$CacheDir   = Join-Path $Workspace "data\cache"
$ZipPath    = Join-Path $CacheDir "VBCABLE_Driver_Pack46.zip"
$ExtractDir = Join-Path $env:TEMP ("bluecaster-vbcable-" + $PID)
$CoreExe    = Join-Path $Workspace "target\release\bluecaster-core.exe"

function Find-VbCable16chEndpointKey {
    $base = "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render"
    foreach ($item in Get-ChildItem $base -ErrorAction SilentlyContinue) {
        $props = Get-ItemProperty (Join-Path $item.PSPath "Properties") -ErrorAction SilentlyContinue
        if (-not $props) { continue }
        $driver = [string]$props.'{a8b865dd-2e3d-4094-ad97-e593a70c75d6},8'
        $iface  = [string]$props.'{b3f8fa53-0004-438e-9003-51a46e139bfc},6'
        $desc   = [string]$props.'{a45c254e-df1c-4efd-8020-67d146a850e0},2'
        $isVbCable = ($driver -like "*VBAudioVAC*") -or ($iface -like "*VB-Audio Virtual Cable*")
        if (-not $isVbCable) { continue }
        if ($desc -eq "CABLE Input") { continue }
        if ($desc -like "*16ch*" -or $iface -eq "BlueCaster Hi-Fi" -or $iface -eq "Bluetooth Hi-Fi") {
            return $item
        }
    }
    return $null
}

function Resolve-TrustedUninstallExecutable {
    param([string]$RawCommand)
    $trimmed = $RawCommand.Trim()
    if ([string]::IsNullOrWhiteSpace($trimmed)) {
        throw "Registry UninstallString is empty."
    }
    # Parse executable path whether quoted ("C:\Program Files\...\setup.exe" -u) or unquoted.
    if ($trimmed.StartsWith('"')) {
        $endQuote = $trimmed.IndexOf('"', 1)
        if ($endQuote -le 1) {
            throw "Malformed quoted Registry UninstallString: $RawCommand"
        }
        $candidate = $trimmed.Substring(1, $endQuote - 1)
    } else {
        $exeIdx = $trimmed.IndexOf(".exe", [System.StringComparison]::OrdinalIgnoreCase)
        if ($exeIdx -gt 0) {
            $candidate = $trimmed.Substring(0, $exeIdx + 4)
        } else {
            $candidate = ($trimmed -split '\s+')[0]
        }
    }

    if (-not $candidate.EndsWith(".exe", [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "Refusing to invoke non-executable uninstaller target: $candidate"
    }
    if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) {
        throw "Refusing to invoke missing uninstaller executable: $candidate"
    }
    $fullPath = [System.IO.Path]::GetFullPath($candidate)
    $item = Get-Item -LiteralPath $fullPath -Force
    if (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Refusing to invoke reparse point / symlink uninstaller: $fullPath"
    }
    $curDir = Split-Path -Parent $fullPath
    while ($curDir -and (Test-Path -LiteralPath $curDir)) {
        $dirItem = Get-Item -LiteralPath $curDir -Force
        if (($dirItem.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Refusing to invoke uninstaller inside reparse point directory: $curDir"
        }
        $nextDir = Split-Path -Parent $curDir
        if ($nextDir -eq $curDir) { break }
        $curDir = $nextDir
    }
    $trustedRoots = @(
        [System.Environment]::GetFolderPath([System.Environment+SpecialFolder]::ProgramFiles),
        [System.Environment]::GetFolderPath([System.Environment+SpecialFolder]::ProgramFilesX86),
        [System.Environment]::GetFolderPath([System.Environment+SpecialFolder]::Windows)
    ) | Where-Object { -not [string]::IsNullOrWhiteSpace($_) } | ForEach-Object {
        $p = [System.IO.Path]::GetFullPath($_)
        if (-not $p.EndsWith('\')) { $p + '\' } else { $p }
    }

    $isTrusted = $false
    foreach ($root in $trustedRoots) {
        if ($fullPath.StartsWith($root, [System.StringComparison]::OrdinalIgnoreCase)) {
            $isTrusted = $true
            break
        }
    }
    if (-not $isTrusted) {
        throw "Refusing to invoke uninstaller outside %ProgramFiles%, %ProgramFiles(x86)%, or %SystemRoot%: $fullPath"
    }
    return $fullPath
}

if ($Uninstall) {
    Write-Host "=== Removing VB-Audio Virtual Cable ===" -ForegroundColor Yellow
    $regKey = "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\VB:VBCABLE {87459874-1236-4469}"
    $uninst = (Get-ItemProperty $regKey -ErrorAction SilentlyContinue).UninstallString
    if (-not $uninst) {
        Write-Host "[OK] VB-Audio Virtual Cable is not currently installed." -ForegroundColor Green
        exit 0
    }
    $exe = Resolve-TrustedUninstallExecutable -RawCommand $uninst
    Write-Host "[OK] Verified trusted uninstaller path: $exe" -ForegroundColor DarkGray
    $p = Start-Process -FilePath $exe -ArgumentList "-u", "-h" -Wait -PassThru -NoNewWindow
    Write-Host "[OK] Uninstaller exited with code $($p.ExitCode)." -ForegroundColor Green
    exit 0
}

Write-Host "=== Configuring Independent Windows Audio Endpoint (CABLE In 16ch) ===" -ForegroundColor Cyan
Write-Host "  * Microsoft WHQL-signed driver (Secure Boot stays ON, zero reboot)" -ForegroundColor DarkGray
Write-Host "  * Bluetooth adapter driver is completely untouched" -ForegroundColor DarkGray

$existing = Find-VbCable16chEndpointKey
if (-not $existing) {
    New-Item -ItemType Directory -Force -Path $CacheDir | Out-Null
    $needDownload = $true
    if (Test-Path $ZipPath) {
        $h = (Get-FileHash -Path $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($h -eq $PackSha256) {
            $needDownload = $false
            Write-Host "[OK] Using cached SHA-256 verified VBCABLE_Driver_Pack46.zip." -ForegroundColor Green
        }
    }
    if ($needDownload) {
        Write-Host "[INFO] Downloading VBCABLE_Driver_Pack46.zip from vb-audio.com..." -ForegroundColor Cyan
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        Invoke-WebRequest -Uri $PackUrl -OutFile $ZipPath -UseBasicParsing
        $h = (Get-FileHash -Path $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($h -ne $PackSha256) {
            Remove-Item $ZipPath -Force -ErrorAction SilentlyContinue
            throw "SHA-256 mismatch on downloaded VB-CABLE archive (got $h, expected $PackSha256). Aborting."
        }
        Write-Host "[OK] SHA-256 verified ($h)." -ForegroundColor Green
    }

    if (Test-Path $ExtractDir) { Remove-Item $ExtractDir -Recurse -Force }
    Expand-Archive -Path $ZipPath -DestinationPath $ExtractDir -Force
    $setupExe = Join-Path $ExtractDir "VBCABLE_Setup_x64.exe"
    if (-not (Test-Path $setupExe)) {
        throw "VBCABLE_Setup_x64.exe not found inside archive."
    }

    Write-Host "[INFO] Running VBCABLE_Setup_x64.exe -i -h (silent install)..." -ForegroundColor Cyan
    $p = Start-Process -FilePath $setupExe -ArgumentList "-i", "-h" -Wait -PassThru -NoNewWindow
    Remove-Item $ExtractDir -Recurse -Force -ErrorAction SilentlyContinue
    Write-Host "[INFO] Setup exited with code $($p.ExitCode). Waiting for CABLE In 16ch endpoint..." -ForegroundColor DarkGray

    for ($i = 0; $i -lt 20; $i++) {
        $existing = Find-VbCable16chEndpointKey
        if ($existing) { break }
        Start-Sleep -Milliseconds 500
    }
}

if (-not $existing) {
    Write-Warning "VB-Audio Virtual Cable installed, but Windows has not enumerated CABLE In 16ch yet. A quick sign-out or reboot may be needed."
    exit 1
}

if (-not (Test-Path $CoreExe)) {
    throw "bluecaster-core.exe not found at $CoreExe. Run scripts\build.ps1 -Release first."
}

Write-Host "[INFO] Permanently hiding inferior 'CABLE Input', configuring 'CABLE In 16ch' (2ch 24-bit 48000 Hz stereo), and hiding while idle..." -ForegroundColor Cyan
$env:BLUECASTER_CONFIG_DIR = Join-Path $Workspace "data"
$env:WINDOWS_LDAC_CONFIG   = Join-Path $Workspace "config\ldac_config.json"

& $CoreExe --ldac-setup-virtual-audio
$setupCode = $LASTEXITCODE
if ($setupCode -ne 0) {
    Write-Warning "bluecaster-core --ldac-setup-virtual-audio returned exit code $setupCode."
    exit $setupCode
}

Write-Host ""
Write-Host "[DONE] BlueCaster Hi-Fi Headphones independent virtual audio routing configured cleanly:" -ForegroundColor Green
Write-Host "  * Inferior 'CABLE Input' is permanently hidden." -ForegroundColor Green
Write-Host "  * 'CABLE In 16ch (VB-Audio Virtual Cable)' is set to 2ch 24-bit 48000 Hz stereo and hidden while idle." -ForegroundColor Green
Write-Host "  * When your headphones connect, BlueCaster Hi-Fi unhides 'CABLE In 16ch' and switches playback automatically," -ForegroundColor Green
Write-Host "    leaving built-in speakers 100% untouched and unmuted." -ForegroundColor Green
