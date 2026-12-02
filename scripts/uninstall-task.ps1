<#
.SYNOPSIS
    Remove SpaceWin's logon autostart: the \SpaceWin-Tray scheduled task and the HKCU Run entry.

.DESCRIPTION
    Undoes scripts\install-task.ps1 and deploy.ps1 -InstallStartup. A task registered with
    -Elevated can only be removed from an elevated PowerShell (Run as administrator).
    A running daemon keeps running until you quit it (tray icon > Quit, or 'spacewin quit').
    Config, session and log files are left in place.

.PARAMETER RemoveInstallDir
    Also delete the admin-only copy made by install-task.ps1 -Elevated (needs an elevated
    PowerShell). Quit SpaceWin first.

.PARAMETER InstallDir
    Folder to delete with -RemoveInstallDir. Default: %ProgramFiles%\SpaceWin.
#>
param(
    [switch]$RemoveInstallDir,
    [string]$InstallDir
)

$ErrorActionPreference = 'Stop'
$TaskName = 'SpaceWin-Tray'
$TaskPath = '\'

$task = Get-ScheduledTask -TaskName $TaskName -TaskPath $TaskPath -ErrorAction SilentlyContinue
if ($task) {
    try {
        Unregister-ScheduledTask -TaskName $TaskName -TaskPath $TaskPath -Confirm:$false
        Write-Host "[SpaceWin] Removed scheduled task \$TaskName"
    } catch {
        throw ("Could not remove \${TaskName}: $($_.Exception.Message) " +
            "An elevated task can only be removed from an elevated PowerShell (Run as administrator).")
    }
} else {
    Write-Host "[SpaceWin] No \$TaskName task found (an elevated task is only visible from an elevated PowerShell)."
}

$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
if (Get-ItemProperty -Path $runKey -Name 'SpaceWin' -ErrorAction SilentlyContinue) {
    Remove-ItemProperty -Path $runKey -Name 'SpaceWin'
    Write-Host "[SpaceWin] Removed HKCU Run entry 'SpaceWin'"
}

if ($RemoveInstallDir) {
    if (-not $InstallDir) {
        $InstallDir = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'SpaceWin'
    }
    if (Test-Path -LiteralPath $InstallDir) {
        $daemon = Join-Path $InstallDir 'spacewin-daemon.exe'
        if (-not (Test-Path -LiteralPath $daemon)) {
            throw "$InstallDir does not look like a SpaceWin install folder (no spacewin-daemon.exe); not deleting it."
        }
        Remove-Item -LiteralPath $InstallDir -Recurse -Force
        Write-Host "[SpaceWin] Deleted $InstallDir"
    }
}

$running = @(Get-Process -Name 'spacewin-daemon' -ErrorAction SilentlyContinue)
if ($running.Count -gt 0) {
    Write-Host "[SpaceWin] spacewin-daemon is still running; quit it from the tray icon or with 'spacewin quit'."
}
