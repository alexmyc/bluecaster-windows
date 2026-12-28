#Requires -Version 5.1
<#
.SYNOPSIS
    Installs or uninstalls BlueCaster Hi-Fi v2.1.1 with true
    Medium-Integrity privilege separation:
      - ACL-hardened %ProgramFiles%\BlueCaster\ binaries
      - AtStartup SYSTEM Boot Recovery task
      - Minimal LocalSystem BlueCasterDriverBroker SCM service (5-verb IPC)
      - Unprivileged Medium-Integrity (RunLevel Limited) logon tray task
.DESCRIPTION
    Enforces a strict atomic installation order so logon auto-start is NEVER
    registered unless crash recovery and the privileged broker are installed,
    ACL-locked, and verified, and ensures NO privileged service or task runs
    from a user-writable build directory:
      1. Deploys BOTH bluecaster-driver.exe and bluecaster-core.exe into
         %ProgramFiles%\BlueCaster\ with icacls inheritance stripped (write:
         SYSTEM + Administrators; Users: RX) and prints their SHA-256 hashes.
      2. Creates %ProgramData%\BlueCaster\ for the WAL recovery journal,
         adapter_pin.json (copied if present), broker_allowed_sid.txt
         (installing user's SID), boot-recovery.log, and driver-broker.log with
         icacls inheritance stripped (write: SYSTEM + Administrators; Users: R).
      3. Registers and verifies "BlueCaster Hi-Fi Boot Recovery" (AtStartup,
         NT AUTHORITY\SYSTEM, RunLevel Highest) before user logon so any crash,
         force-kill, or power loss restores native BTHUSB automatically.
      4. Registers and starts the minimal "BlueCasterDriverBroker" SCM service
         (NT AUTHORITY\LocalSystem, Auto-Start) executing
         %ProgramFiles%\BlueCaster\bluecaster-driver.exe broker-service.
         Exposes a strict 5-verb allowlist with server-derived %ProgramData%
         paths and installer SID binding over an SDDL-protected local named
         pipe (driver switch/restore/journal recovery + MAC-scoped BTHENUM
         audio guard + hardware-verified VB-CABLE endpoint lifecycle) with
         zero audio codecs, zero BTstack code, and zero network stack.
      5. Only after Boot Recovery and Driver Broker verification succeed,
         removes legacy HKCU Run startup entries (logging each removed entry)
         and registers interactive "BlueCaster Hi-Fi Auto-Start" (AtLogOn,
         RunLevel Limited / Medium Integrity) executing
         %ProgramFiles%\BlueCaster\bluecaster-core.exe with explicit
         --workspace "<workspace>" so local config\ and data\ resolve cleanly.
.PARAMETER Uninstall
    Verifies/recovers any dirty WAL journal via restore-dirty first (aborting
    if recovery fails), then stops and removes BlueCasterDriverBroker, both
    Scheduled Tasks, and protected binaries.
.PARAMETER Status
    Displays registration state, principal, trigger, executable paths, service
    status, and directory/binary ACL verification without modifying anything.
.PARAMETER StartNow
    After installing, immediately starts the Medium-Integrity tray task.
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

$TaskName           = "BlueCaster Hi-Fi Auto-Start"
$BootRecoveryTask   = "BlueCaster Hi-Fi Boot Recovery"
$LegacyTaskNames    = @("Bluetooth Hi-Fi Auto-Start", "Bluetooth Hi-Fi Boot Recovery")
$BrokerServiceName  = "BlueCasterDriverBroker"
$SidSystem          = "S-1-5-18"
$SidAdministrators  = "S-1-5-32-544"
$SidUsers           = "S-1-5-32-545"
$BrokerDisplayName  = "BlueCaster Privileged Driver Broker"
$BrokerDescription  = "Minimal LocalSystem PnP & virtual-audio broker allowing Medium-Integrity BlueCaster to switch/restore verified USB Bluetooth drivers, guard BTHENUM audio profiles, and manage the VB-CABLE virtual endpoint via a strict 5-verb allowlist."
$Workspace          = Split-Path -Parent $PSScriptRoot
$CoreExe            = Join-Path $Workspace "target\release\bluecaster-core.exe"
$DriverExe          = Join-Path $Workspace "target\release\bluecaster-driver.exe"
$ProtectedDir       = Join-Path $env:ProgramFiles "BlueCaster"
$ProtectedDriverExe = Join-Path $ProtectedDir "bluecaster-driver.exe"
$ProtectedCoreExe   = Join-Path $ProtectedDir "bluecaster-core.exe"
$RecoveryDataDir    = Join-Path $env:ProgramData "BlueCaster"
$JournalPath        = Join-Path $RecoveryDataDir "driver_takeover_journal.json"
$BootLogPath        = Join-Path $RecoveryDataDir "boot-recovery.log"
$BrokerLogPath      = Join-Path $RecoveryDataDir "driver-broker.log"
$AllowedSidPath     = Join-Path $RecoveryDataDir "broker_allowed_sid.txt"
$ProtectedPinPath   = Join-Path $RecoveryDataDir "adapter_pin.json"
$WorkspacePinPath   = Join-Path $Workspace "config\adapter_pin.json"
$CoreArgs           = "--background --ldac-auto --workspace `"$Workspace`""
$BootArgs           = "restore-dirty --journal `"$JournalPath`" --log `"$BootLogPath`""
$BrokerBinPath      = "`"$ProtectedDriverExe`" broker-service --log `"$BrokerLogPath`""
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

function Assert-TrustedOwnerTree {
    param([string]$TargetPath)
    if (-not (Test-Path -LiteralPath $TargetPath)) {
        return
    }
    $queue = New-Object 'System.Collections.Generic.Queue[string]'
    $queue.Enqueue($TargetPath)
    while ($queue.Count -gt 0) {
        $cur = $queue.Dequeue()
        Assert-NotReparsePoint -TargetPath $cur
        $acl = Get-Acl -LiteralPath $cur -ErrorAction Stop
        $ownerSid = $acl.GetOwner([System.Security.Principal.SecurityIdentifier]).Value
        if ($ownerSid -ne $SidSystem -and $ownerSid -ne $SidAdministrators) {
            throw "Refusing untrusted owner SID '$ownerSid' on protected path '$cur' (expected $SidSystem or $SidAdministrators; possible directory squatting)."
        }
        $item = Get-Item -LiteralPath $cur -Force -ErrorAction Stop
        if ($item.PSIsContainer) {
            foreach ($child in Get-ChildItem -LiteralPath $cur -Force -ErrorAction Stop) {
                $queue.Enqueue($child.FullName)
            }
        }
    }
}

function Test-JournalStateCleanWithoutDriver {
    param([string]$Path)
    Assert-NotReparsePoint -TargetPath $Path
    try {
        $raw = Get-Content -LiteralPath $Path -Raw -ErrorAction Stop
        $parsed = $raw | ConvertFrom-Json -ErrorAction Stop
    } catch {
        return @{
            Clean  = $false
            Reason = "WAL driver journal '$Path' is unreadable or malformed JSON ($($_.Exception.Message))"
        }
    }
    $state = [string]$parsed.state
    if ([string]::IsNullOrWhiteSpace($state) -or ($state -ine "RESTORED")) {
        return @{
            Clean  = $false
            Reason = "WAL driver journal '$Path' is NOT in RESTORED state (state='$state', instance='$($parsed.instance_id)')"
        }
    }
    return @{
        Clean  = $true
        Reason = "state=$state"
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
    $ownerSid = $acl.GetOwner([System.Security.Principal.SecurityIdentifier]).Value
    if ($ownerSid -ne $SidSystem -and $ownerSid -ne $SidAdministrators) {
        return @{ Ok = $false; Detail = "untrusted owner SID '$ownerSid' (expected $SidSystem or $SidAdministrators)" }
    }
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
        $sid = try {
            $rule.IdentityReference.Translate([System.Security.Principal.SecurityIdentifier]).Value
        } catch {
            $id
        }
        $isTrusted = ($sid -eq $SidSystem) -or ($sid -eq $SidAdministrators)
        if ($sid -eq $SidSystem -and (($rule.FileSystemRights -band [System.Security.AccessControl.FileSystemRights]::FullControl) -eq [System.Security.AccessControl.FileSystemRights]::FullControl)) {
            $hasSystemFull = $true
        }
        if ($sid -eq $SidAdministrators -and (($rule.FileSystemRights -band [System.Security.AccessControl.FileSystemRights]::FullControl) -eq [System.Security.AccessControl.FileSystemRights]::FullControl)) {
            $hasAdminFull = $true
        }
        if (-not $isTrusted) {
            if (($rule.FileSystemRights -band $writeMask) -ne 0) {
                return @{ Ok = $false; Detail = "untrusted principal '$id' ($sid) has write/modify rights ($($rule.FileSystemRights))" }
            }
            if ((-not $AllowUsersExecute) -and (($rule.FileSystemRights -band [System.Security.AccessControl.FileSystemRights]::ExecuteFile) -ne 0)) {
                return @{ Ok = $false; Detail = "untrusted principal '$id' ($sid) has unexpected execute rights on data dir" }
            }
        }
    }
    if (-not ($hasSystemFull -and $hasAdminFull)) {
        return @{ Ok = $false; Detail = "missing FullControl for $SidSystem or $SidAdministrators" }
    }
    return @{ Ok = $true; Detail = "inheritance disabled; owner & write restricted to $SidSystem + $SidAdministrators" }
}

function Test-BootRecoveryIntegrity {
    param([switch]$ThrowOnFailure)
    $issues = New-Object System.Collections.Generic.List[string]

    $binAcl = Test-AclLocked -TargetPath $ProtectedDriverExe -AllowUsersExecute $true
    if (-not $binAcl.Ok) { $issues.Add("Protected driver binary '$ProtectedDriverExe': $($binAcl.Detail)") }

    $coreAcl = Test-AclLocked -TargetPath $ProtectedCoreExe -AllowUsersExecute $true
    if (-not $coreAcl.Ok) { $issues.Add("Protected core binary '$ProtectedCoreExe': $($coreAcl.Detail)") }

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
        if ($uid -notmatch '^(NT AUTHORITY\\)?SYSTEM$|^S-1-5-18$') {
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
        throw ("Boot Recovery / protected binary verification failed:`n  - " + ($issues -join "`n  - "))
    }
    return @{
        Ok      = ($issues.Count -eq 0)
        Issues  = $issues
        BinAcl  = $binAcl
        CoreAcl = $coreAcl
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

function Show-BrokerServiceStatus {
    $svc = Get-Service -Name $BrokerServiceName -ErrorAction SilentlyContinue
    if (-not $svc) {
        Write-Host "[INFO] SCM Service '$BrokerServiceName' is NOT currently installed." -ForegroundColor Yellow
        return
    }
    $cim = Get-CimInstance -ClassName Win32_Service -Filter "Name='$BrokerServiceName'" -ErrorAction SilentlyContinue
    Write-Host "[OK] SCM Service '$BrokerServiceName' is installed:" -ForegroundColor Green
    Write-Host ("  Status                     : {0}" -f $svc.Status)
    if ($cim) {
        Write-Host ("  StartMode / Account        : {0} ({1})" -f $cim.StartMode, $cim.StartName)
        Write-Host ("  PathName                   : {0}" -f $cim.PathName)
    }
}

function Show-TaskStatus {
    Show-TaskDetails -Name $BootRecoveryTask
    Show-BrokerServiceStatus
    Show-TaskDetails -Name $TaskName
    $check = Test-BootRecoveryIntegrity
    Write-Host ("[{0}] Protected driver ACL ({1}): {2}" -f $(if ($check.BinAcl.Ok) { "OK" } else { "WARN" }), $ProtectedDriverExe, $check.BinAcl.Detail) -ForegroundColor $(if ($check.BinAcl.Ok) { "Green" } else { "Yellow" })
    Write-Host ("[{0}] Protected core ACL   ({1}): {2}" -f $(if ($check.CoreAcl.Ok) { "OK" } else { "WARN" }), $ProtectedCoreExe, $check.CoreAcl.Detail) -ForegroundColor $(if ($check.CoreAcl.Ok) { "Green" } else { "Yellow" })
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
    Write-Host "[ERROR] Administrator privileges are required to register/remove the LocalSystem Driver Broker and Scheduled Tasks." -ForegroundColor Red
    Write-Host "        Re-run this script from an Administrator PowerShell window." -ForegroundColor Yellow
    exit 1
}

if ($Uninstall) {
    # Fail-safe guard: never remove SYSTEM Boot Recovery or Driver Broker while
    # a dirty or unreadable WAL journal exists and has not been cleanly restored
    # back to native Windows Bluetooth — even if bluecaster-driver.exe is missing.
    if (Test-Path -LiteralPath $JournalPath) {
        Assert-NotReparsePoint -TargetPath $RecoveryDataDir
        Assert-NotReparsePoint -TargetPath $JournalPath
        if (Test-Path -LiteralPath $ProtectedDriverExe) {
            Assert-NotReparsePoint -TargetPath $ProtectedDriverExe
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
                Write-Host "        Aborting -Uninstall and preserving '$BootRecoveryTask', '$BrokerServiceName', '$ProtectedDriverExe', and '$JournalPath'." -ForegroundColor Yellow
                Write-Host "        Run scripts\Restore-BluetoothAdapter.ps1 as Administrator to recover native Bluetooth first." -ForegroundColor Yellow
                exit $restoreExit
            }
            Write-Host "[OK] WAL driver journal verified clean/restored; proceeding with uninstall." -ForegroundColor Green
        } else {
            $jCheck = Test-JournalStateCleanWithoutDriver -Path $JournalPath
            if (-not $jCheck.Clean) {
                Write-Host "[ERROR] Protected driver binary '$ProtectedDriverExe' is missing and $($jCheck.Reason)." -ForegroundColor Red
                Write-Host "        Aborting -Uninstall and preserving '$BootRecoveryTask', '$BrokerServiceName', and '$JournalPath' so native Bluetooth recovery metadata is not lost." -ForegroundColor Yellow
                Write-Host "        Run scripts\Restore-BluetoothAdapter.ps1 as Administrator to recover native Bluetooth first." -ForegroundColor Yellow
                exit 1
            }
            Write-Host "[OK] Protected driver binary is absent, but WAL driver journal is cleanly $($jCheck.Reason); proceeding with uninstall." -ForegroundColor Green
        }
    }

    if (Get-Process -Name "bluecaster-core" -ErrorAction SilentlyContinue) {
        $quitExe = if (Test-Path -LiteralPath $ProtectedCoreExe) { $ProtectedCoreExe } elseif (Test-Path -LiteralPath $CoreExe) { $CoreExe } else { $null }
        if ($quitExe) {
            Write-Host "[INFO] Asking running bluecaster-core to exit cleanly before removing binaries..." -ForegroundColor DarkGray
            Start-Process -FilePath $quitExe -ArgumentList "--quit" -Wait -NoNewWindow -ErrorAction SilentlyContinue
            for ($i = 0; $i -lt 25 -and (Get-Process -Name "bluecaster-core" -ErrorAction SilentlyContinue); $i++) {
                Start-Sleep -Milliseconds 200
            }
        }
    }

    $brokerSvc = Get-Service -Name $BrokerServiceName -ErrorAction SilentlyContinue
    if ($brokerSvc) {
        if ($brokerSvc.Status -ne [System.ServiceProcess.ServiceControllerStatus]::Stopped) {
            Write-Host "[INFO] Stopping SCM service '$BrokerServiceName'..." -ForegroundColor DarkGray
            Stop-Service -Name $BrokerServiceName -Force -ErrorAction Stop
            $brokerSvc.WaitForStatus([System.ServiceProcess.ServiceControllerStatus]::Stopped, (New-TimeSpan -Seconds 15))
        }
        & sc.exe delete $BrokerServiceName | Out-Null
        if ($LASTEXITCODE -ne 0) {
            throw "Failed to delete SCM service '$BrokerServiceName' (sc.exe exit code $LASTEXITCODE)."
        }
        Write-Host "[OK] Removed SCM service '$BrokerServiceName'." -ForegroundColor Green
    } else {
        Write-Host "[INFO] SCM service '$BrokerServiceName' is not installed." -ForegroundColor DarkGray
    }

    foreach ($name in @($TaskName, $BootRecoveryTask) + $LegacyTaskNames) {
        $existing = Get-ScheduledTask -TaskName $name -ErrorAction SilentlyContinue
        if ($existing) {
            Unregister-ScheduledTask -TaskName $name -Confirm:$false
            Write-Host "[OK] Removed Scheduled Task '$name'." -ForegroundColor Green
        } else {
            Write-Host "[INFO] Scheduled Task '$name' is not installed." -ForegroundColor DarkGray
        }
    }
    foreach ($bin in @($ProtectedCoreExe, $ProtectedDriverExe, $AllowedSidPath, $ProtectedPinPath)) {
        if (Test-Path -LiteralPath $bin) {
            Remove-Item -LiteralPath $bin -Force
            Write-Host "[OK] Removed protected file '$bin'." -ForegroundColor Green
        }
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
Assert-NotReparsePoint -TargetPath $ProtectedCoreExe
Assert-NotReparsePoint -TargetPath $RecoveryDataDir
Assert-NotReparsePoint -TargetPath $JournalPath
Assert-NotReparsePoint -TargetPath $BootLogPath
Assert-NotReparsePoint -TargetPath $BrokerLogPath
Assert-NotReparsePoint -TargetPath $AllowedSidPath
Assert-NotReparsePoint -TargetPath $ProtectedPinPath

# Stop running tray process and broker service gracefully so protected binaries can be updated cleanly
if (Get-Process -Name "bluecaster-core" -ErrorAction SilentlyContinue) {
    Write-Host "[INFO] Stopping running bluecaster-core cleanly via --quit before updating protected binaries..." -ForegroundColor DarkGray
    Start-Process -FilePath $CoreExe -ArgumentList "--quit" -Wait -NoNewWindow -ErrorAction SilentlyContinue
    for ($i = 0; $i -lt 25 -and (Get-Process -Name "bluecaster-core" -ErrorAction SilentlyContinue); $i++) {
        Start-Sleep -Milliseconds 200
    }
}
$existingBroker = Get-Service -Name $BrokerServiceName -ErrorAction SilentlyContinue
if ($existingBroker -and $existingBroker.Status -ne [System.ServiceProcess.ServiceControllerStatus]::Stopped) {
    Write-Host "[INFO] Stopping running '$BrokerServiceName' service before updating binary..." -ForegroundColor DarkGray
    Stop-Service -Name $BrokerServiceName -Force -ErrorAction Stop
    $existingBroker.WaitForStatus([System.ServiceProcess.ServiceControllerStatus]::Stopped, (New-TimeSpan -Seconds 15))
}

Assert-TrustedOwnerTree -TargetPath $ProtectedDir
New-Item -ItemType Directory -Force -Path $ProtectedDir | Out-Null
Copy-Item -LiteralPath $DriverExe -Destination $ProtectedDriverExe -Force
Copy-Item -LiteralPath $CoreExe   -Destination $ProtectedCoreExe   -Force

& icacls $ProtectedDir /inheritance:r /grant:r "*${SidSystem}:(OI)(CI)F" "*${SidAdministrators}:(OI)(CI)F" "*${SidUsers}:(OI)(CI)RX" | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "Failed to lock down ACLs on '$ProtectedDir' (icacls exit code $LASTEXITCODE)."
}
foreach ($bin in @($ProtectedDriverExe, $ProtectedCoreExe)) {
    & icacls $bin /inheritance:r /grant:r "*${SidSystem}:F" "*${SidAdministrators}:F" "*${SidUsers}:RX" | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "Failed to lock down ACLs on '$bin' (icacls exit code $LASTEXITCODE)."
    }
}

$driverHash = (Get-FileHash -LiteralPath $ProtectedDriverExe -Algorithm SHA256).Hash
$coreHash   = (Get-FileHash -LiteralPath $ProtectedCoreExe   -Algorithm SHA256).Hash
Write-Host "[OK] Installed protected binaries to '$ProtectedDir' (write: $SidSystem + $SidAdministrators only):" -ForegroundColor Green
Write-Host ("  bluecaster-driver.exe SHA-256 : {0}" -f $driverHash) -ForegroundColor DarkGray
Write-Host ("  bluecaster-core.exe   SHA-256 : {0}" -f $coreHash)   -ForegroundColor DarkGray

# === PHASE 2 (ATOMIC ORDER): Verify owner & ACL-lock %ProgramData%\BlueCaster\ ===
Assert-TrustedOwnerTree -TargetPath $RecoveryDataDir
New-Item -ItemType Directory -Force -Path $RecoveryDataDir | Out-Null
& icacls $RecoveryDataDir /inheritance:r /grant:r "*${SidSystem}:(OI)(CI)F" "*${SidAdministrators}:(OI)(CI)F" "*${SidUsers}:(OI)(CI)R" | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "Failed to lock down ACLs on '$RecoveryDataDir' (icacls exit code $LASTEXITCODE)."
}

# Persist the installing user's Windows SID into ACL-locked %ProgramData%\BlueCaster\broker_allowed_sid.txt
# so BlueCasterDriverBroker strictly binds pipe DACL & per-command authorization to this user SID.
$InstallingUserSid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
if ($InstallingUserSid -notmatch '^S-1-[0-9-]+$') {
    throw "Resolved installing user SID '$InstallingUserSid' is invalid."
}
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($AllowedSidPath, ($InstallingUserSid + "`n"), $utf8NoBom)
& icacls $AllowedSidPath /inheritance:r /grant:r "*${SidSystem}:F" "*${SidAdministrators}:F" "*${SidUsers}:R" | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "Failed to lock down ACLs on '$AllowedSidPath' (icacls exit code $LASTEXITCODE)."
}
Write-Host "[OK] Persisted ACL-locked broker caller SID ($InstallingUserSid) to '$AllowedSidPath'." -ForegroundColor Green

# Copy optional machine adapter_pin.json read-only into %ProgramData%\BlueCaster\adapter_pin.json
# (leaving workspace config\adapter_pin.json completely untouched).
if (Test-Path -LiteralPath $WorkspacePinPath) {
    Assert-NotReparsePoint -TargetPath $WorkspacePinPath
    Copy-Item -LiteralPath $WorkspacePinPath -Destination $ProtectedPinPath -Force
    & icacls $ProtectedPinPath /inheritance:r /grant:r "*${SidSystem}:F" "*${SidAdministrators}:F" "*${SidUsers}:R" | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "Failed to lock down ACLs on '$ProtectedPinPath' (icacls exit code $LASTEXITCODE)."
    }
    Write-Host "[OK] Synced ACL-locked adapter pin to '$ProtectedPinPath'." -ForegroundColor Green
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

$bootDesc = "Checks BlueCaster Hi-Fi WAL driver journal at boot (SYSTEM) and restores native BTHUSB automatically if a prior crash or power cut left the adapter on WinUSB."

$null = Register-ScheduledTask `
    -TaskName $BootRecoveryTask `
    -Description $bootDesc `
    -Action $bootAction `
    -Trigger $bootTrigger `
    -Principal $bootPrincipal `
    -Settings $bootSettings `
    -Force

# Mandatory post-install verification: abort BEFORE registering broker or interactive Auto-Start if anything is wrong.
$null = Test-BootRecoveryIntegrity -ThrowOnFailure
Write-Host "[OK] Verified ACL-hardened SYSTEM Boot Recovery task, protected binaries, and %ProgramData%\BlueCaster\ ACLs." -ForegroundColor Green

# === PHASE 4 (ATOMIC ORDER): Install & Start Minimal LocalSystem Driver Broker ===
# Use PowerShell's native New-Service (direct Win32 CreateServiceW, defaulting to
# LocalSystem) instead of sc.exe create/config because PowerShell 5.1 strips inner
# double quotes around spaces in binPath= arguments (causing sc.exe exit code 1639).
if ($existingBroker) {
    # Service was already stopped in Phase 1; delete and wait for SCM removal so
    # New-Service cleanly applies the exact BinaryPathName without hitting error 1072.
    & sc.exe delete $BrokerServiceName | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "Failed to remove existing SCM service '$BrokerServiceName' before update (sc.exe exit code $LASTEXITCODE)."
    }
    for ($i = 0; $i -lt 50 -and (Get-Service -Name $BrokerServiceName -ErrorAction SilentlyContinue); $i++) {
        Start-Sleep -Milliseconds 200
    }
    if (Get-Service -Name $BrokerServiceName -ErrorAction SilentlyContinue) {
        throw "Existing SCM service '$BrokerServiceName' is still pending deletion (close Services MMC or retry)."
    }
}
$null = New-Service `
    -Name $BrokerServiceName `
    -BinaryPathName $BrokerBinPath `
    -DisplayName $BrokerDisplayName `
    -StartupType Automatic `
    -Description $BrokerDescription `
    -ErrorAction Stop
& sc.exe failure $BrokerServiceName reset= 86400 actions= restart/3000/restart/5000/restart/10000 | Out-Null
if ($LASTEXITCODE -ne 0) {
    Write-Host "[WARN] sc.exe failure returned exit code $LASTEXITCODE for '$BrokerServiceName' (service still usable)." -ForegroundColor Yellow
}
Start-Service -Name $BrokerServiceName -ErrorAction Stop
$brokerRef = Get-Service -Name $BrokerServiceName -ErrorAction Stop
$brokerRef.WaitForStatus([System.ServiceProcess.ServiceControllerStatus]::Running, (New-TimeSpan -Seconds 15))
Write-Host "[OK] Started minimal LocalSystem SCM service '$BrokerServiceName' (strict 5-verb IPC allowlist)." -ForegroundColor Green

# === PHASE 5 (ONLY AFTER RECOVERY + BROKER VERIFIED): Register Medium-Integrity Auto-Start ===
$runKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
foreach ($legacyTask in $LegacyTaskNames) {
    if (Get-ScheduledTask -TaskName $legacyTask -ErrorAction SilentlyContinue) {
        Unregister-ScheduledTask -TaskName $legacyTask -Confirm:$false
        Write-Host "[INFO] Removed legacy Scheduled Task '$legacyTask' (replaced by '$TaskName' / '$BootRecoveryTask')." -ForegroundColor Cyan
    }
}
foreach ($legacyName in @("BlueCaster", "A2DPWB")) {
    $legacyVal = Get-ItemProperty -Path $runKey -Name $legacyName -ErrorAction SilentlyContinue
    if ($legacyVal) {
        Remove-ItemProperty -Path $runKey -Name $legacyName -ErrorAction Stop
        Write-Host "[INFO] Removed legacy HKCU\Software\Microsoft\Windows\CurrentVersion\Run startup entry '$legacyName' (replaced by protected-path Medium-Integrity Scheduled Task)." -ForegroundColor Cyan
    }
}

$action = New-ScheduledTaskAction `
    -Execute $ProtectedCoreExe `
    -Argument $CoreArgs `
    -WorkingDirectory $Workspace

$trigger = New-ScheduledTaskTrigger -AtLogOn -User $TargetUser

# TRUE MEDIUM-INTEGRITY PRIVILEGE SEPARATION:
# bluecaster-core.exe runs unprivileged (RunLevel Limited / Standard User).
# All privileged SetupAPI / BTHPORT operations are brokered via BlueCasterDriverBroker.
$principal = New-ScheduledTaskPrincipal `
    -UserId $TargetUser `
    -LogonType Interactive `
    -RunLevel Limited

$settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -MultipleInstances IgnoreNew `
    -StartWhenAvailable

$settings.DisallowStartIfOnBatteries = $false
$settings.StopIfGoingOnBatteries     = $false
$settings.ExecutionTimeLimit         = "PT0S"

$description = "Starts BlueCaster Hi-Fi silently at Medium Integrity (Standard User) from ACL-protected %ProgramFiles%\BlueCaster\ in the Windows System Tray at logon, delegating PnP driver switching to BlueCasterDriverBroker."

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
        Write-Host "[INFO] BlueCaster Hi-Fi is already running (PID $($running.Id -join ', ')); skipping immediate task launch." -ForegroundColor Yellow
    } else {
        Start-ScheduledTask -TaskName $TaskName
        Write-Host "[OK] Started '$TaskName' at Medium Integrity from '$ProtectedCoreExe' — check the bottom-right Windows System Tray." -ForegroundColor Cyan
    }
}
