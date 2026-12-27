#Requires -Version 5.1
<#
.SYNOPSIS
    Launches BlueCaster Hi-Fi in silent Windows System Tray mode (Standby / Native Windows BT).
    Hover over the bottom-right BlueCaster Hi-Fi tray icon for live status, Left-click for the
    interactive Codec / Device flyout, or Right-click for the quick menu.
#>
[CmdletBinding()]
param(
    [switch]$DryRun,
    [switch]$AllowExperimental,
    [switch]$ForceUnsupported
)

$ErrorActionPreference = "Stop"

$Workspace = Split-Path -Parent $PSScriptRoot
$CoreExe   = Join-Path $Workspace "target\release\bluecaster-core.exe"
if (-not (Test-Path $CoreExe)) {
    throw "Release binary not found at $CoreExe. Run scripts\build.ps1 -Release first."
}

$env:BLUECASTER_CONFIG_DIR = Join-Path $Workspace "data"
$env:WINDOWS_LDAC_CONFIG   = Join-Path $Workspace "config\ldac_config.json"

$argsList = @("--background", "--ldac-auto")
if ($DryRun) {
    $argsList += "--dry-run-tray"
}
if ($AllowExperimental) {
    $argsList += "--allow-experimental"
}
if ($ForceUnsupported) {
    $argsList += "--force-unsupported"
}

$p = Start-Process -FilePath $CoreExe -ArgumentList $argsList -PassThru
Write-Host "[OK] BlueCaster Hi-Fi System Tray started (PID $($p.Id)) — check the bottom-right Windows taskbar notification area." -ForegroundColor Green
Write-Host "     Hover = live status tooltip | Left-click = Codec & Device flyout | Right-click = menu." -ForegroundColor Cyan
