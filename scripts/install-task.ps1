<#
.SYNOPSIS
    Register SpaceWin as an elevated logon Scheduled Task (\SpaceWin-Tray) with
    InteractiveToken + HighestAvailable (zero UAC prompt at logon), allowing SpaceWin
    to tile both standard and elevated windows cleanly while accepting Medium-IL CLI IPC.
#>
param(
    [string]$ExePath,
    [switch]$StartNow
)

$ErrorActionPreference = 'Stop'
$RepoRoot = Split-Path -Parent $PSScriptRoot
$DaemonExe = if ($ExePath) {
    $ExePath
} else {
    Join-Path $RepoRoot 'publish\spacewin-daemon.exe'
}
if (-not (Test-Path $DaemonExe)) {
    throw "Missing $DaemonExe — run scripts\deploy.ps1 first or pass -ExePath."
}

$principal = New-ScheduledTaskPrincipal `
    -UserId "$env:COMPUTERNAME\$env:USERNAME" `
    -LogonType Interactive `
    -RunLevel Highest

$trigger = New-ScheduledTaskTrigger -AtLogOn -User "$env:COMPUTERNAME\$env:USERNAME"
$action = New-ScheduledTaskAction -Execute $DaemonExe
$settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -MultipleInstances IgnoreNew

Register-ScheduledTask `
    -TaskName 'SpaceWin-Tray' `
    -TaskPath '\' `
    -Principal $principal `
    -Trigger $trigger `
    -Action $action `
    -Settings $settings `
    -Force | Out-Null

# Remove HKCU Run duplicate so SpaceWin only starts once at logon via \SpaceWin-Tray
Remove-ItemProperty -Path 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run' -Name 'SpaceWin' -ErrorAction SilentlyContinue

Write-Host "[SpaceWin] Registered elevated logon task \SpaceWin-Tray -> $DaemonExe"

if ($StartNow) {
    Start-ScheduledTask -TaskName 'SpaceWin-Tray' -TaskPath '\'
    Write-Host "[SpaceWin] Started \SpaceWin-Tray"
}
