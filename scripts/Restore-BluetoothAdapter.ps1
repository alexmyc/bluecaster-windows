<#
.SYNOPSIS
    Standalone Windows PowerShell 5.1 emergency restore & verification tool for
    the configured Bluetooth USB controller (config-driven via config\adapter_pin.json
    when present, or dynamic BTHUSB verification on generic PCs).

.DESCRIPTION
    -VerifyOnly : 100% read-only health check (no admin rights required, makes ZERO changes).
    Default     : Restores the configured USB Bluetooth adapter back to its pinned driver
                  (when config\adapter_pin.json is present) or native Windows BTHUSB,
                  clearing any dirty transactional WAL driver journal cleanly.
#>
param(
    [switch]$VerifyOnly,
    [string]$DriverExe = "",
    [string]$PinJson = "",
    [string]$ConfigJson = ""
)

$ErrorActionPreference = 'Stop'

$Workspace   = Split-Path -Parent $PSScriptRoot
if (-not $DriverExe)  { $DriverExe  = Join-Path $Workspace "target\release\bluecaster-driver.exe" }
if (-not $PinJson)    { $PinJson    = Join-Path $Workspace "config\adapter_pin.json" }
if (-not $ConfigJson) { $ConfigJson = Join-Path $Workspace "config\ldac_config.json" }
$JournalPath = Join-Path $Workspace "data\adapters\driver\driver_takeover_journal.json"

$Pin = $null
if (Test-Path $PinJson) {
    $Pin = Get-Content -Path $PinJson -Raw | ConvertFrom-Json
}

$ConfiguredInstanceId = ""
if ($Pin -and $Pin.instance_id) {
    $ConfiguredInstanceId = [string]$Pin.instance_id
} elseif (Test-Path $ConfigJson) {
    $cfg = Get-Content -Path $ConfigJson -Raw | ConvertFrom-Json
    if ($cfg.adapter.instance_id) { $ConfiguredInstanceId = [string]$cfg.adapter.instance_id }
}

$PinnedPrefix  = if ($Pin -and $Pin.vid_pid_prefix) { ([string]$Pin.vid_pid_prefix).TrimEnd('\') } else { "" }
$PinnedInf     = if ($Pin -and $Pin.pinned_inf)     { [string]$Pin.pinned_inf } else { "" }
$PinnedVersion = if ($Pin -and $Pin.pinned_version) { [string]$Pin.pinned_version } else { "" }
$PinnedService = if ($Pin -and $Pin.pinned_service) { [string]$Pin.pinned_service } else { "BTHUSB" }
$PinnedFilters = if ($Pin -and $Pin.pinned_lower_filters) { @($Pin.pinned_lower_filters) } else { @() }
$AdapterLabel  = if ($Pin -and $Pin.label) { [string]$Pin.label } else { "USB Bluetooth Adapter" }

function Get-AdapterStatus {
    $dev = $null
    if ($ConfiguredInstanceId) {
        $dev = Get-PnpDevice -InstanceId $ConfiguredInstanceId -ErrorAction SilentlyContinue
    }
    if (-not $dev -and $PinnedPrefix) {
        $dev = Get-PnpDevice | Where-Object { $_.InstanceId -like "$PinnedPrefix*" -and $_.Status -ne 'Unknown' } | Select-Object -First 1
        if (-not $dev) {
            $dev = Get-PnpDevice | Where-Object { $_.InstanceId -like "$PinnedPrefix*" } | Select-Object -First 1
        }
    }
    if (-not $dev) {
        $dev = Get-PnpDevice -Class Bluetooth -ErrorAction SilentlyContinue |
            Where-Object { $_.InstanceId -like 'USB\VID_*' } |
            Select-Object -First 1
    }
    if (-not $dev) {
        return $null
    }

    $props = @{}
    foreach ($p in (Get-PnpDeviceProperty -InstanceId $dev.InstanceId -ErrorAction SilentlyContinue)) {
        $props[$p.KeyName] = $p.Data
    }

    $pinConfigured = ($null -ne $Pin)
    $infOk = $true
    if ($PinnedInf) {
        $infPath = Join-Path $env:SystemRoot "INF\$PinnedInf"
        $infOk = $false
        if (Test-Path $infPath) {
            if (-not $PinnedVersion) {
                $infOk = $true
            } else {
                $raw = Get-Content -Path $infPath -Raw -ErrorAction SilentlyContinue
                if ($raw -and $raw -match [regex]::Escape($PinnedVersion)) {
                    $infOk = $true
                }
            }
        }
    }

    $filters = @($props['DEVPKEY_Device_LowerFilters'] | Where-Object { $_ })
    $isPresentOk = ($dev.Status -eq 'OK')
    $serviceMatches = ($props['DEVPKEY_Device_Service'] -ieq $PinnedService)

    $driverConfigHealthy = $serviceMatches
    if ($pinConfigured) {
        if ($PinnedInf) {
            $driverConfigHealthy = $driverConfigHealthy -and ($props['DEVPKEY_Device_DriverInfPath'] -ieq $PinnedInf)
        }
        if ($PinnedVersion) {
            $driverConfigHealthy = $driverConfigHealthy -and ($props['DEVPKEY_Device_DriverVersion'] -ieq $PinnedVersion)
        }
        foreach ($reqFilter in $PinnedFilters) {
            $driverConfigHealthy = $driverConfigHealthy -and ($filters -contains $reqFilter)
        }
    }

    $onHealthyNative = (
        $isPresentOk -and
        $driverConfigHealthy -and
        ([int]$props['DEVPKEY_Device_ProblemCode'] -eq 0)
    )

    $usbLatch = Get-PnpDevice -PresentOnly -Class USB -ErrorAction SilentlyContinue |
        Where-Object { $_.InstanceId -like 'USB\VID_0000&PID_*' -and $_.Status -eq 'Error' } |
        Select-Object -First 1

    return [PSCustomObject]@{
        Label              = $AdapterLabel
        InstanceId         = $dev.InstanceId
        Status             = $dev.Status
        PresentAndOk       = $isPresentOk
        Service            = $props['DEVPKEY_Device_Service']
        InfPath            = $props['DEVPKEY_Device_DriverInfPath']
        DriverVersion      = $props['DEVPKEY_Device_DriverVersion']
        LowerFilters       = ($filters -join ',')
        ProblemCode        = $props['DEVPKEY_Device_ProblemCode']
        PinConfigured      = $pinConfigured
        PinnedInfVerified  = $infOk
        DriverConfigOk     = $driverConfigHealthy
        OnHealthyNative    = $onHealthyNative
        UsbLatchError      = if ($usbLatch) { "$($usbLatch.InstanceId) ($($usbLatch.Problem))" } else { $null }
    }
}

$status = Get-AdapterStatus
if (-not $status) {
    Write-Error "Configured Bluetooth adapter was not found in Device Manager."
    exit 4
}

Write-Host "=== $AdapterLabel Driver Health ===" -ForegroundColor Cyan
$status | Format-List

if ($VerifyOnly) {
    if ($status.OnHealthyNative -and $status.PinnedInfVerified) {
        Write-Host "[OK] $AdapterLabel is present, running, and intact on native $($status.InfPath) ($($status.DriverVersion), Service=$($status.Service))." -ForegroundColor Green
        exit 0
    } elseif ($status.DriverConfigOk -and $status.UsbLatchError) {
        Write-Host "[WARN] Driver config IS intact, but the USB hardware port reports a latch ($($status.UsbLatchError))." -ForegroundColor Yellow
        Write-Host "       No driver reinstall is needed; perform a full cold power cycle (hold Shift + Shut down, wait 15 seconds, then power back on) if PnP rescan does not clear it." -ForegroundColor Yellow
        exit 6
    } elseif ($status.DriverConfigOk) {
        Write-Host "[WARN] Driver config IS intact, but device status is $($status.Status) (ProblemCode=$($status.ProblemCode))." -ForegroundColor Yellow
        exit 5
    } else {
        Write-Host "[WARN] Adapter is NOT on expected native Bluetooth driver (Service=$($status.Service), Inf=$($status.InfPath), Ver=$($status.DriverVersion), Status=$($status.Status))." -ForegroundColor Yellow
        exit 5
    }
}

# Require Administrator for live restore
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "Live restore requires an elevated Administrator PowerShell prompt. Re-run as Administrator (or use -VerifyOnly)."
    exit 3
}

if ($status.PinConfigured -and -not $status.PinnedInfVerified) {
    Write-Error "Pinned rollback INF $env:SystemRoot\INF\$PinnedInf ($PinnedVersion) was not found or version mismatch!"
    exit 1
}

# Stop any lingering bluecaster-core process so WinUSB handles are released cleanly
$lingering = Get-Process -Name "bluecaster-core" -ErrorAction SilentlyContinue
if ($lingering) {
    Write-Host "[INFO] Stopping lingering bluecaster-core process(es) before restore..." -ForegroundColor Yellow
    $lingering | Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 300
}

if ($status.OnHealthyNative) {
    Write-Host "[OK] $AdapterLabel is already running native $($status.InfPath) ($($status.DriverVersion)). Ensuring radio/journal state is clean..." -ForegroundColor Green
    if (Test-Path $DriverExe) {
        & $DriverExe "restore" $status.InstanceId "--journal" $JournalPath | Out-Null
    }
    exit 0
}

if ($status.DriverConfigOk) {
    Write-Host "[INFO] Driver config is already intact, but device Status=$($status.Status). Attempting PnP rescan / restart recovery..." -ForegroundColor Yellow
    & pnputil.exe /scan-devices | Out-Null
    Start-Sleep -Seconds 2
    if (Test-Path $DriverExe) {
        & $DriverExe "restore" $status.InstanceId "--journal" $JournalPath | Out-Null
    }
} else {
    Write-Host "Restoring $($status.InstanceId) to native Windows Bluetooth..." -ForegroundColor Yellow
    if (Test-Path $DriverExe) {
        & $DriverExe "restore" $status.InstanceId "--journal" $JournalPath
        $code = $LASTEXITCODE
        Write-Host "bluecaster-driver restore exited with code $code"
    } elseif ($PinnedInf) {
        Write-Warning "$DriverExe not found; attempting pnputil fallback for $PinnedInf..."
        & pnputil.exe /add-driver "$env:SystemRoot\INF\$PinnedInf" /install
    } else {
        Write-Warning "$DriverExe not found; attempting Device Manager hardware rescan..."
        & pnputil.exe /scan-devices
    }
}

Start-Sleep -Seconds 2
$after = Get-AdapterStatus
Write-Host "=== Post-Restore Verification ===" -ForegroundColor Cyan
$after | Format-List

if ($after -and $after.OnHealthyNative) {
    Write-Host "[VERIFIED] $AdapterLabel cleanly restored to $($after.InfPath) ($($after.DriverVersion), Status: OK)." -ForegroundColor Green
    exit 0
} elseif ($after -and $after.DriverConfigOk) {
    Write-Host "[INFO] Driver config IS intact." -ForegroundColor Yellow
    if ($after.UsbLatchError) {
        Write-Host "[WARN] Hardware USB port is still reporting a bus latch ($($after.UsbLatchError)). A cold shutdown (Shift + Shut down, wait 15s) resets USB power." -ForegroundColor Yellow
        exit 6
    } else {
        Write-Host "[WARN] Device Status is currently $($after.Status) (ProblemCode=$($after.ProblemCode)). Try Device Manager -> Scan for hardware changes." -ForegroundColor Yellow
        exit 5
    }
} else {
    Write-Error "[FAILED] Adapter driver config did NOT restore cleanly. Open Device Manager -> Bluetooth -> Update Driver -> Browse my computer -> Let me pick from a list."
    exit 5
}
