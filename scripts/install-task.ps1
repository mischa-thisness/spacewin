<#
.SYNOPSIS
    Register SpaceWin as a logon Scheduled Task (\SpaceWin-Tray).

.DESCRIPTION
    By default the task starts spacewin-daemon.exe at logon with your normal (non-elevated)
    token, like the HKCU Run entry from deploy.ps1 -InstallStartup. No admin rights are needed.
    Windows belonging to elevated (Run as administrator) apps are then left alone.

    -Elevated registers the task with RunLevel Highest instead, so SpaceWin can also tile
    elevated windows without a UAC prompt at logon. The daemon then runs with your full admin
    token, so its executable must not be replaceable by an ordinary process: the script copies
    spacewin-daemon.exe and spacewin.exe into an admin-only folder (default
    %ProgramFiles%\SpaceWin) and refuses any executable that a non-admin account could modify,
    replace or plant a DLL next to. Rerun it from an elevated PowerShell after every rebuild to
    refresh that copy. Elevated mode needs an elevated PowerShell (Run as administrator).

    Remove the task and the HKCU Run entry with scripts\uninstall-task.ps1.

.PARAMETER ExePath
    Daemon executable to register. Default: publish\spacewin-daemon.exe (normal mode) or the
    copy in -InstallDir (elevated mode). With -Elevated the file must already sit in an
    admin-only folder; it is checked and never copied.

.PARAMETER Elevated
    Run the daemon with the highest available privileges (admin token).

.PARAMETER InstallDir
    Elevated mode only: admin-only folder to copy the binaries into. Default: %ProgramFiles%\SpaceWin.

.PARAMETER SourceDir
    Elevated mode only: folder holding the freshly built binaries. Default: publish\.

.PARAMETER StartNow
    Start the task immediately after registering it.

.EXAMPLE
    .\scripts\install-task.ps1 -StartNow
    Normal-integrity logon task for publish\spacewin-daemon.exe.

.EXAMPLE
    .\scripts\install-task.ps1 -Elevated -StartNow
    From an elevated PowerShell: copy publish\*.exe to %ProgramFiles%\SpaceWin and register an
    elevated logon task for that copy.
#>
param(
    [string]$ExePath,
    [switch]$Elevated,
    [string]$InstallDir,
    [string]$SourceDir,
    [switch]$StartNow
)

$ErrorActionPreference = 'Stop'
$RepoRoot = Split-Path -Parent $PSScriptRoot
$TaskName = 'SpaceWin-Tray'
$TaskPath = '\'

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
# DOMAIN\user, AzureAD\user or COMPUTER\user: works for local, domain and Entra ID accounts.
$UserId = $identity.Name
$isAdmin = ([Security.Principal.WindowsPrincipal]$identity).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator)

# SIDs allowed to modify an executable that runs with an admin token.
$TrustedSids = @(
    'S-1-5-18',     # NT AUTHORITY\SYSTEM
    'S-1-5-32-544', # BUILTIN\Administrators
    'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464' # NT SERVICE\TrustedInstaller
)
# Access bits that let a holder replace, rename or re-ACL the file or folder, or add files to it:
# WRITE_DATA/ADD_FILE, APPEND_DATA/ADD_SUBDIRECTORY, DELETE_CHILD, DELETE, WRITE_DAC,
# WRITE_OWNER, GENERIC_ALL, GENERIC_WRITE.
$WriteMask = 0x2 -bor 0x4 -bor 0x40 -bor 0x10000 -bor 0x40000 -bor 0x80000 -bor 0x10000000 -bor 0x40000000
# For parent folders only renaming or re-ACLing matters (adding siblings is harmless):
# DELETE_CHILD, DELETE, WRITE_DAC, WRITE_OWNER, GENERIC_ALL.
$AncestorMask = 0x40 -bor 0x10000 -bor 0x40000 -bor 0x80000 -bor 0x10000000
# A volume root cannot be renamed, so DELETE on it is harmless (C:\ commonly grants
# Authenticated Users Modify on the root itself).
$RootMask = 0x40 -bor 0x40000 -bor 0x80000 -bor 0x10000000

function Get-SidLabel([string]$Sid) {
    try {
        (New-Object Security.Principal.SecurityIdentifier($Sid)).Translate(
            [Security.Principal.NTAccount]).Value
    } catch {
        $Sid
    }
}

# Reasons why a non-admin could modify $Path, or an empty list.
function Get-WritableReasons([string]$Path, [int64]$Mask) {
    $reasons = @()
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        $reasons += "$Path is a symbolic link or junction"
    }
    $acl = Get-Acl -LiteralPath $Path
    $owner = $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value
    if ($TrustedSids -notcontains $owner) {
        # An owner can always rewrite the DACL.
        $reasons += "$Path is owned by $(Get-SidLabel $owner)"
    }
    foreach ($ace in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
        if ($ace.AccessControlType -ne [Security.AccessControl.AccessControlType]::Allow) { continue }
        if ($ace.PropagationFlags -band [Security.AccessControl.PropagationFlags]::InheritOnly) { continue }
        $sid = $ace.IdentityReference.Value
        if ($TrustedSids -contains $sid) { continue }
        $rights = [int64]([int]$ace.FileSystemRights) -band 0xFFFFFFFFL
        if ($rights -band $Mask) {
            $reasons += "$(Get-SidLabel $sid) has $($ace.FileSystemRights) on $Path"
        }
    }
    $reasons
}

# Refuse to run $Exe with an admin token unless only admins can change it, its folder
# (DLL planting) or any parent folder (rename and replace).
function Assert-AdminOnly([string]$Exe) {
    if ($Exe.StartsWith('\\')) {
        throw "Refusing $Exe for an elevated task: network paths cannot be protected locally."
    }
    $reasons = @()
    $reasons += @(Get-WritableReasons $Exe $WriteMask)
    $dir = Split-Path -Parent $Exe
    $reasons += @(Get-WritableReasons $dir $WriteMask)
    $parent = Split-Path -Parent $dir
    while ($parent) {
        $next = Split-Path -Parent $parent
        $mask = if ($next) { $AncestorMask } else { $RootMask }
        $reasons += @(Get-WritableReasons $parent $mask)
        $parent = $next
    }
    if ($reasons.Count -gt 0) {
        throw ("Refusing to register $Exe as an elevated task: a non-admin process could replace it " +
            "and run code with your admin token at the next logon.`n  " + ($reasons -join "`n  ") +
            "`nInstall it into an admin-only folder (omit -ExePath to use %ProgramFiles%\SpaceWin), " +
            "or register a normal task without -Elevated.")
    }
}

# Copy the built binaries into an admin-only folder and return the daemon path there.
function Install-ElevatedCopy([string]$From, [string]$To) {
    $srcDaemon = Join-Path $From 'spacewin-daemon.exe'
    if (-not (Test-Path -LiteralPath $srcDaemon)) {
        throw "Missing $srcDaemon. Run scripts\deploy.ps1 first or pass -SourceDir."
    }
    if (-not (Test-Path -LiteralPath $To)) {
        # A new folder under %ProgramFiles% inherits Users: read and execute only.
        New-Item -ItemType Directory -Path $To | Out-Null
    }
    # Check the folder before copying into it, so a pre-planted folder is never trusted.
    $dirReasons = @(Get-WritableReasons $To $WriteMask)
    if ($dirReasons.Count -gt 0) {
        throw ("Refusing to install into ${To}: " + ($dirReasons -join '; '))
    }
    $dstDaemon = Join-Path $To 'spacewin-daemon.exe'
    $busy = @(Get-Process -Name 'spacewin-daemon', 'spacewin' -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and $_.Path.StartsWith($To.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase) })
    if ($busy.Count -gt 0) {
        throw ("SpaceWin is running from $To (PID $(($busy | ForEach-Object Id) -join ', ')). " +
            "Quit it from the tray icon or with 'spacewin quit', then rerun this script.")
    }
    foreach ($name in 'spacewin-daemon.exe', 'spacewin.exe') {
        $src = Join-Path $From $name
        if (Test-Path -LiteralPath $src) {
            Copy-Item -Force -LiteralPath $src -Destination (Join-Path $To $name)
        }
    }
    Write-Host "[SpaceWin] Installed binaries from $From to $To"
    $dstDaemon
}

$existing = Get-ScheduledTask -TaskName $TaskName -TaskPath $TaskPath -ErrorAction SilentlyContinue
$existingElevated = $existing -and $existing.Principal.RunLevel -eq 'Highest'
if ($existingElevated -and -not $isAdmin) {
    throw ("The existing \$TaskName task runs elevated and can only be replaced from an elevated " +
        "PowerShell (Run as administrator). Rerun this script there, or remove it with " +
        "scripts\uninstall-task.ps1 from an elevated PowerShell.")
}

if ($Elevated) {
    if (-not $isAdmin) {
        throw "-Elevated needs an elevated PowerShell (Run as administrator)."
    }
    if ($ExePath) {
        if ($InstallDir -or $SourceDir) {
            throw "-ExePath registers an already installed file; do not combine it with -InstallDir or -SourceDir."
        }
        if (-not (Test-Path -LiteralPath $ExePath)) { throw "Missing $ExePath." }
        $DaemonExe = (Resolve-Path -LiteralPath $ExePath).ProviderPath
    } else {
        if (-not $InstallDir) {
            # Known-folder lookup, not $env:ProgramFiles, which a user-level variable can override.
            $InstallDir = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'SpaceWin'
        }
        if (-not $SourceDir) { $SourceDir = Join-Path $RepoRoot 'publish' }
        $DaemonExe = Install-ElevatedCopy $SourceDir $InstallDir
    }
    Assert-AdminOnly $DaemonExe
    $RunLevel = 'Highest'
} else {
    if ($InstallDir -or $SourceDir) {
        throw "-InstallDir and -SourceDir apply only with -Elevated."
    }
    $DaemonExe = if ($ExePath) { $ExePath } else { Join-Path $RepoRoot 'publish\spacewin-daemon.exe' }
    if (-not (Test-Path -LiteralPath $DaemonExe)) {
        throw "Missing $DaemonExe. Run scripts\deploy.ps1 first or pass -ExePath."
    }
    $DaemonExe = (Resolve-Path -LiteralPath $DaemonExe).ProviderPath
    $RunLevel = 'Limited'
}

$principal = New-ScheduledTaskPrincipal `
    -UserId $UserId `
    -LogonType Interactive `
    -RunLevel $RunLevel

$trigger = New-ScheduledTaskTrigger -AtLogOn -User $UserId
$action = New-ScheduledTaskAction -Execute $DaemonExe
# Priority 4 is normal priority; the Task Scheduler default (7) is below normal, which delays
# hotkeys and tiling under load.
$settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -MultipleInstances IgnoreNew `
    -Priority 4

Register-ScheduledTask `
    -TaskName $TaskName `
    -TaskPath $TaskPath `
    -Principal $principal `
    -Trigger $trigger `
    -Action $action `
    -Settings $settings `
    -Force | Out-Null

# Remove HKCU Run duplicate so SpaceWin only starts once at logon via \SpaceWin-Tray
Remove-ItemProperty -Path 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run' -Name 'SpaceWin' -ErrorAction SilentlyContinue

if ($Elevated) {
    Write-Host "[SpaceWin] Registered elevated logon task \$TaskName for $UserId -> $DaemonExe"
    Write-Host "[SpaceWin] After rebuilding, rerun this script with -Elevated from an elevated PowerShell to update the installed copy."
} else {
    Write-Host "[SpaceWin] Registered logon task \$TaskName (normal privileges) for $UserId -> $DaemonExe"
    if ($existingElevated) {
        Write-Host "[SpaceWin] Replaced the previous elevated task. A daemon it started keeps running elevated until you quit it."
    }
}

if ($StartNow) {
    Start-ScheduledTask -TaskName $TaskName -TaskPath $TaskPath
    Write-Host "[SpaceWin] Started \$TaskName (it exits at once if SpaceWin is already running; quit that instance first)."
}
