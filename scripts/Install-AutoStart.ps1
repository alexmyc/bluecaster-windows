#Requires -Version 5.1
<#
.SYNOPSIS
    Installs or uninstalls ACL-hardened AtStartup SYSTEM crash recovery AND
    silent Windows logon auto-start for BlueCaster (Bluetooth Hi-Fi).
.DESCRIPTION
    Enforces a strict atomic installation order so logon auto-start is NEVER
    registered unless crash recovery is installed, ACL-locked, and verified:
      1. Deploys bluecaster-driver.exe into %ProgramFiles%\BlueCaster\ with
         icacls inheritance stripped (write: SYSTEM + Administrators; Users: RX).
      2. Creates %ProgramData%\BlueCaster\ for the WAL recovery journal and
         boot-recovery.log with icacls inheritance stripped (write: SYSTEM +
         Administrators; Users: R).
      3. Registers and verifies "Bluetooth Hi-Fi Boot Recovery" (AtStartup,
         NT AUTHORITY\SYSTEM, RunLevel Highest) before user logon so any crash,
         force-kill, or power loss restores native BTHUSB automatically.
      4. Only after Boot Recovery verification succeeds, registers interactive
         "Bluetooth Hi-Fi Auto-Start" (AtLogOn, current user, RunLevel Highest).
.PARAMETER Uninstall
    Removes both Scheduled Tasks and the protected binary cleanly.
.PARAMETER Status
    Displays registration state, principal, trigger, executable path, and
    directory ACL verification for both tasks without modifying anything.
.PARAMETER StartNow
    After installing, immediately starts the user tray task in the background.
.EXAMPLE
    .\Install-AutoStart.ps1
    .\Install-AutoStart.ps1 -StartNow
    .\Install-AutoStart.ps1 -Status
    .\Install-AutoStart.ps1 -Uninstall
#>
[CmdletBinding()]
param(
    [switch]$Uninstall,
    [switch]$Status,
    [switch]$StartNow
)

$ErrorActionPreference = "Stop"

$TaskName           = "Bluetooth Hi-Fi Auto-Start"
$BootRecoveryTask   = "Bluetooth Hi-Fi Boot Recovery"
$Workspace          = Split-Path -Parent $PSScriptRoot
$CoreExe            = Join-Path $Workspace "target\release\bluecaster-core.exe"
$DriverExe          = Join-Path $Workspace "target\release\bluecaster-driver.exe"
$ProtectedDir       = Join-Path $env:ProgramFiles "BlueCaster"
$ProtectedDriverExe = Join-Path $ProtectedDir "bluecaster-driver.exe"
$RecoveryDataDir    = Join-Path $env:ProgramData "BlueCaster"
$JournalPath        = Join-Path $RecoveryDataDir "driver_takeover_journal.json"
$BootLogPath        = Join-Path $RecoveryDataDir "boot-recovery.log"
$CoreArgs           = "--background --ldac-auto"
$BootArgs           = "restore-dirty --journal `"$JournalPath`" --log `"$BootLogPath`""
$TargetUser         = $env:USERNAME

function Test-IsAdministrator {
    $principal = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Assert-NotReparsePoint {
    param([string]$TargetPath)
    if (Test-Path -LiteralPath $TargetPath) {
        $item = Get-Item -LiteralPath $TargetPath -Force
        if (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Refusing to configure reparse point / symlink path: $TargetPath"
        }
    }
}

function Test-AclLocked {
    param(
        [string]$TargetPath,
        [bool]$AllowUsersExecute
    )
    if (-not (Test-Path -LiteralPath $TargetPath)) {
        return @{ Ok = $false; Detail = "path missing" }
    }
    $item = Get-Item -LiteralPath $TargetPath -Force
    if (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
        return @{ Ok = $false; Detail = "reparse point detected" }
    }
    $acl = Get-Acl -LiteralPath $TargetPath
    if (-not $acl.AreAccessRulesProtected) {
        return @{ Ok = $false; Detail = "ACL inheritance is NOT disabled" }
    }
    # Pure write/mutation bits ONLY (do NOT include composite Modify/Write, which embed Read/Synchronize).
    $writeMask = [System.Security.AccessControl.FileSystemRights]::WriteData -bor
                 [System.Security.AccessControl.FileSystemRights]::AppendData -bor
                 [System.Security.AccessControl.FileSystemRights]::WriteExtendedAttributes -bor
                 [System.Security.AccessControl.FileSystemRights]::DeleteSubdirectoriesAndFiles -bor
                 [System.Security.AccessControl.FileSystemRights]::WriteAttributes -bor
                 [System.Security.AccessControl.FileSystemRights]::Delete -bor
                 [System.Security.AccessControl.FileSystemRights]::TakeOwnership -bor
                 [System.Security.AccessControl.FileSystemRights]::ChangePermissions
    $hasSystemFull = $false
    $hasAdminFull  = $false
    foreach ($rule in $acl.Access) {
        if ($rule.AccessControlType -ne [System.Security.AccessControl.AccessControlType]::Allow) { continue }
        $id = $rule.IdentityReference.Value
        $isTrusted = ($id -ieq "NT AUTHORITY\SYSTEM") -or ($id -ieq "BUILTIN\Administrators")
        if ($id -ieq "NT AUTHORITY\SYSTEM" -and (($rule.FileSystemRights -band [System.Security.AccessControl.FileSystemRights]::FullControl) -eq [System.Security.AccessControl.FileSystemRights]::FullControl)) {
            $hasSystemFull = $true
        }
        if ($id -ieq "BUILTIN\Administrators" -and (($rule.FileSystemRights -band [System.Security.AccessControl.FileSystemRights]::FullControl) -eq [System.Security.AccessControl.FileSystemRights]::FullControl)) {
            $hasAdminFull = $true
        }
        if (-not $isTrusted) {
            if (($rule.FileSystemRights -band $writeMask) -ne 0) {
                return @{ Ok = $false; Detail = "untrusted principal '$id' has write/modify rights ($($rule.FileSystemRights))" }
            }
            if ((-not $AllowUsersExecute) -and (($rule.FileSystemRights -band [System.Security.AccessControl.FileSystemRights]::ExecuteFile) -ne 0)) {
                return @{ Ok = $false; Detail = "untrusted principal '$id' has unexpected execute rights on data dir" }
            }
        }
    }
    if (-not ($hasSystemFull -and $hasAdminFull)) {
        return @{ Ok = $false; Detail = "missing FullControl for SYSTEM or Administrators" }
    }
    return @{ Ok = $true; Detail = "inheritance disabled; write restricted to SYSTEM + Administrators" }
}

function Test-BootRecoveryIntegrity {
    param([switch]$ThrowOnFailure)
    $issues = New-Object System.Collections.Generic.List[string]

    $binAcl = Test-AclLocked -TargetPath $ProtectedDriverExe -AllowUsersExecute $true
    if (-not $binAcl.Ok) { $issues.Add("Protected binary '$ProtectedDriverExe': $($binAcl.Detail)") }

    $dirAcl = Test-AclLocked -TargetPath $ProtectedDir -AllowUsersExecute $true
    if (-not $dirAcl.Ok) { $issues.Add("Protected dir '$ProtectedDir': $($dirAcl.Detail)") }

    $dataAcl = Test-AclLocked -TargetPath $RecoveryDataDir -AllowUsersExecute $false
    if (-not $dataAcl.Ok) { $issues.Add("Recovery data dir '$RecoveryDataDir': $($dataAcl.Detail)") }

    $bootTask = Get-ScheduledTask -TaskName $BootRecoveryTask -ErrorAction SilentlyContinue
    if (-not $bootTask) {
        if (Test-IsAdministrator) {
            $issues.Add("Scheduled Task '$BootRecoveryTask' is not registered")
        }
    } else {
        $act = $bootTask.Actions | Select-Object -First 1
        $trg = $bootTask.Triggers | Select-Object -First 1
        $uid = $bootTask.Principal.UserId
        if ($uid -notmatch '^(NT AUTHORITY\\)?SYSTEM$') {
            $issues.Add("Task principal expected SYSTEM, got '$uid'")
        }
        if ($trg.CimClass.CimClassName -ne "MSFT_TaskBootTrigger") {
            $issues.Add("Task trigger expected AtStartup (MSFT_TaskBootTrigger), got '$($trg.CimClass.CimClassName)'")
        }
        if ($act.Execute -ine $ProtectedDriverExe) {
            $issues.Add("Task Execute expected '$ProtectedDriverExe', got '$($act.Execute)'")
        }
    }

    if ($ThrowOnFailure -and $issues.Count -gt 0) {
        throw ("Boot Recovery preflight verification failed:`n  - " + ($issues -join "`n  - "))
    }
    return @{
        Ok      = ($issues.Count -eq 0)
        Issues  = $issues
        BinAcl  = $binAcl
        DirAcl  = $dirAcl
        DataAcl = $dataAcl
    }
}

function Show-TaskDetails {
    param([string]$Name)
    $task = Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue
    if (-not $task) {
        if ($Name -eq $BootRecoveryTask -and (-not (Test-IsAdministrator))) {
            Write-Host "[INFO] Scheduled Task '$Name' requires Administrator PowerShell to inspect Task Scheduler metadata." -ForegroundColor Yellow
            return
        }
        Write-Host "[INFO] Scheduled Task '$Name' is NOT currently installed." -ForegroundColor Yellow
        return
    }
    $act = $task.Actions | Select-Object -First 1
    $trg = $task.Triggers | Select-Object -First 1
    Write-Host "[OK] Scheduled Task '$Name' is installed:" -ForegroundColor Green
    Write-Host ("  State                      : {0}" -f $task.State)
    Write-Host ("  UserId / RunLevel          : {0} ({1})" -f $task.Principal.UserId, $task.Principal.RunLevel)
    Write-Host ("  Trigger                    : {0}" -f $trg.CimClass.CimClassName)
    Write-Host ("  Execute                    : {0}" -f $act.Execute)
    Write-Host ("  Arguments                  : {0}" -f $act.Arguments)
    Write-Host ("  WorkingDirectory           : {0}" -f $act.WorkingDirectory)
    Write-Host ("  DisallowStartIfOnBatteries : {0}" -f $task.Settings.DisallowStartIfOnBatteries)
    Write-Host ("  StopIfGoingOnBatteries     : {0}" -f $task.Settings.StopIfGoingOnBatteries)
    Write-Host ("  ExecutionTimeLimit         : {0}" -f $task.Settings.ExecutionTimeLimit)
}

function Show-TaskStatus {
    Show-TaskDetails -Name $BootRecoveryTask
    Show-TaskDetails -Name $TaskName
    $check = Test-BootRecoveryIntegrity
    Write-Host ("[{0}] Protected binary ACL ({1}): {2}" -f $(if ($check.BinAcl.Ok) { "OK" } else { "WARN" }), $ProtectedDriverExe, $check.BinAcl.Detail) -ForegroundColor $(if ($check.BinAcl.Ok) { "Green" } else { "Yellow" })
    Write-Host ("[{0}] Protected dir ACL    ({1}): {2}" -f $(if ($check.DirAcl.Ok) { "OK" } else { "WARN" }), $ProtectedDir, $check.DirAcl.Detail) -ForegroundColor $(if ($check.DirAcl.Ok) { "Green" } else { "Yellow" })
    Write-Host ("[{0}] Recovery data ACL    ({1}): {2}" -f $(if ($check.DataAcl.Ok) { "OK" } else { "WARN" }), $RecoveryDataDir, $check.DataAcl.Detail) -ForegroundColor $(if ($check.DataAcl.Ok) { "Green" } else { "Yellow" })
    if (-not $check.Ok) {
        foreach ($iss in $check.Issues) {
            Write-Host "  [ISSUE] $iss" -ForegroundColor Red
        }
    }
}

if ($Status) {
    Show-TaskStatus
    exit 0
}

if (-not (Test-IsAdministrator)) {
    Write-Host "[ERROR] Administrator privileges are required to register/remove RunLevel Highest Scheduled Tasks." -ForegroundColor Red
    Write-Host "        Re-run this script from an Administrator PowerShell window." -ForegroundColor Yellow
    exit 1
}

if ($Uninstall) {
    # Fail-safe guard: never remove SYSTEM Boot Recovery while a dirty WAL journal
    # exists and has not been cleanly restored back to native Windows Bluetooth.
    if ((Test-Path -LiteralPath $ProtectedDriverExe) -and (Test-Path -LiteralPath $JournalPath)) {
        Assert-NotReparsePoint -TargetPath $ProtectedDriverExe
        Assert-NotReparsePoint -TargetPath $RecoveryDataDir
        Assert-NotReparsePoint -TargetPath $JournalPath
        Write-Host "[INFO] Checking WAL driver journal via '$ProtectedDriverExe restore-dirty' before uninstall..." -ForegroundColor Cyan
        $prevEap = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        try {
            & $ProtectedDriverExe restore-dirty --journal $JournalPath --log $BootLogPath
            $restoreExit = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $prevEap
        }
        if ($restoreExit -ne 0) {
            Write-Host "[ERROR] Dirty WAL driver journal could not be restored (restore-dirty exit code $restoreExit)." -ForegroundColor Red
            Write-Host "        Aborting -Uninstall and preserving '$BootRecoveryTask', '$ProtectedDriverExe', and '$JournalPath'." -ForegroundColor Yellow
            Write-Host "        Run scripts\Restore-BluetoothAdapter.ps1 as Administrator to recover native Bluetooth first." -ForegroundColor Yellow
            exit $restoreExit
        }
        Write-Host "[OK] WAL driver journal verified clean/restored; proceeding with uninstall." -ForegroundColor Green
    }

    foreach ($name in @($TaskName, $BootRecoveryTask)) {
        $existing = Get-ScheduledTask -TaskName $name -ErrorAction SilentlyContinue
        if ($existing) {
            Unregister-ScheduledTask -TaskName $name -Confirm:$false
            Write-Host "[OK] Removed Scheduled Task '$name'." -ForegroundColor Green
        } else {
            Write-Host "[INFO] Scheduled Task '$name' is not installed." -ForegroundColor DarkGray
        }
    }
    if (Test-Path -LiteralPath $ProtectedDriverExe) {
        Remove-Item -LiteralPath $ProtectedDriverExe -Force
        Write-Host "[OK] Removed protected driver binary '$ProtectedDriverExe'." -ForegroundColor Green
    }
    if ((Test-Path -LiteralPath $ProtectedDir) -and (@(Get-ChildItem -LiteralPath $ProtectedDir -Force).Count -eq 0)) {
        Remove-Item -LiteralPath $ProtectedDir -Force
        Write-Host "[OK] Removed empty protected directory '$ProtectedDir'." -ForegroundColor Green
    }
    exit 0
}

if (-not (Test-Path -LiteralPath $CoreExe)) {
    throw "Release binary not found at $CoreExe. Run scripts\build.ps1 -Release first."
}
if (-not (Test-Path -LiteralPath $DriverExe)) {
    throw "Driver helper binary not found at $DriverExe. Run scripts\build.ps1 -Release first."
}

# === PHASE 1 (ATOMIC ORDER): Deploy & ACL-lock %ProgramFiles%\BlueCaster\ ===
Assert-NotReparsePoint -TargetPath $ProtectedDir
Assert-NotReparsePoint -TargetPath $ProtectedDriverExe
Assert-NotReparsePoint -TargetPath $RecoveryDataDir
Assert-NotReparsePoint -TargetPath $JournalPath
Assert-NotReparsePoint -TargetPath $BootLogPath

New-Item -ItemType Directory -Force -Path $ProtectedDir | Out-Null
Copy-Item -LiteralPath $DriverExe -Destination $ProtectedDriverExe -Force

& icacls $ProtectedDir /inheritance:r /grant:r "NT AUTHORITY\SYSTEM:(OI)(CI)F" "BUILTIN\Administrators:(OI)(CI)F" "BUILTIN\Users:(OI)(CI)RX" | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "Failed to lock down ACLs on '$ProtectedDir' (icacls exit code $LASTEXITCODE)."
}
& icacls $ProtectedDriverExe /inheritance:r /grant:r "NT AUTHORITY\SYSTEM:F" "BUILTIN\Administrators:F" "BUILTIN\Users:RX" | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "Failed to lock down ACLs on '$ProtectedDriverExe' (icacls exit code $LASTEXITCODE)."
}

# === PHASE 2 (ATOMIC ORDER): Create & ACL-lock %ProgramData%\BlueCaster\ ===
New-Item -ItemType Directory -Force -Path $RecoveryDataDir | Out-Null
& icacls $RecoveryDataDir /inheritance:r /grant:r "NT AUTHORITY\SYSTEM:(OI)(CI)F" "BUILTIN\Administrators:(OI)(CI)F" "BUILTIN\Users:(OI)(CI)R" | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "Failed to lock down ACLs on '$RecoveryDataDir' (icacls exit code $LASTEXITCODE)."
}

# === PHASE 3 (ATOMIC ORDER): Register & Verify SYSTEM AtStartup Boot Recovery ===
$bootAction = New-ScheduledTaskAction `
    -Execute $ProtectedDriverExe `
    -Argument $BootArgs `
    -WorkingDirectory $ProtectedDir

$bootTrigger = New-ScheduledTaskTrigger -AtStartup

$bootPrincipal = New-ScheduledTaskPrincipal `
    -UserId "NT AUTHORITY\SYSTEM" `
    -LogonType ServiceAccount `
    -RunLevel Highest

$bootSettings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -ExecutionTimeLimit (New-TimeSpan -Minutes 2) `
    -MultipleInstances IgnoreNew `
    -StartWhenAvailable

$bootSettings.DisallowStartIfOnBatteries = $false
$bootSettings.StopIfGoingOnBatteries     = $false

$bootDesc = "Checks BlueCaster (Bluetooth Hi-Fi) WAL driver journal at boot (SYSTEM) and restores native BTHUSB automatically if a prior crash or power cut left the adapter on WinUSB."

$null = Register-ScheduledTask `
    -TaskName $BootRecoveryTask `
    -Description $bootDesc `
    -Action $bootAction `
    -Trigger $bootTrigger `
    -Principal $bootPrincipal `
    -Settings $bootSettings `
    -Force

# Mandatory post-install verification: abort BEFORE registering interactive Auto-Start if anything is wrong.
$null = Test-BootRecoveryIntegrity -ThrowOnFailure
Write-Host "[OK] Verified ACL-hardened SYSTEM Boot Recovery task, protected binary, and %ProgramData%\BlueCaster\ ACLs." -ForegroundColor Green

# === PHASE 4 (ONLY AFTER BOOT RECOVERY VERIFIED): Register Interactive Auto-Start ===
$runKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
foreach ($legacyName in @("BlueCaster", "A2DPWB")) {
    if (Get-ItemProperty -Path $runKey -Name $legacyName -ErrorAction SilentlyContinue) {
        Remove-ItemProperty -Path $runKey -Name $legacyName -ErrorAction SilentlyContinue
        Write-Host "[INFO] Removed legacy HKCU Run entry '$legacyName' (replaced by elevated Task Scheduler task)." -ForegroundColor DarkGray
    }
}

$action = New-ScheduledTaskAction `
    -Execute $CoreExe `
    -Argument $CoreArgs `
    -WorkingDirectory $Workspace

$trigger = New-ScheduledTaskTrigger -AtLogOn -User $TargetUser

$principal = New-ScheduledTaskPrincipal `
    -UserId $TargetUser `
    -LogonType Interactive `
    -RunLevel Highest

$settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -MultipleInstances IgnoreNew `
    -StartWhenAvailable

$settings.DisallowStartIfOnBatteries = $false
$settings.StopIfGoingOnBatteries     = $false
$settings.ExecutionTimeLimit         = "PT0S"

$description = "Starts BlueCaster (Bluetooth Hi-Fi) silently in the Windows System Tray at logon with event-driven LDAC/AAC/SBC-XQ auto-switch and native Bluetooth safety watchdog."

$null = Register-ScheduledTask `
    -TaskName $TaskName `
    -Description $description `
    -Action $action `
    -Trigger $trigger `
    -Principal $principal `
    -Settings $settings `
    -Force

Show-TaskStatus

if ($StartNow) {
    $running = Get-Process -Name "bluecaster-core" -ErrorAction SilentlyContinue
    if ($running) {
        Write-Host "[INFO] Bluetooth Hi-Fi is already running (PID $($running.Id -join ', ')); skipping immediate task launch." -ForegroundColor Yellow
    } else {
        Start-ScheduledTask -TaskName $TaskName
        Write-Host "[OK] Started '$TaskName' immediately — check the bottom-right Windows System Tray." -ForegroundColor Cyan
    }
}
