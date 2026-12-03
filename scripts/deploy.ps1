<#
.SYNOPSIS
    Build SpaceWin (CLI + GUI tray daemon) in release mode, stage to publish\, and optionally install startup.
.PARAMETER SkipTests
    Skip the debug `cargo test --locked` run before the release build (for example right after
    the tests already passed locally or in CI).
#>
param(
    [switch]$InstallStartup,
    [switch]$Launch,
    [switch]$Paused,
    [switch]$SkipTests
)

$ErrorActionPreference = 'Stop'
$RepoRoot = Split-Path -Parent $PSScriptRoot
$PublishDir = Join-Path $RepoRoot 'publish'
$PublishCli = Join-Path $PublishDir 'spacewin.exe'
$PublishDaemon = Join-Path $PublishDir 'spacewin-daemon.exe'
$TargetCli = Join-Path $RepoRoot 'target\release\spacewin.exe'
$TargetDaemon = Join-Path $RepoRoot 'target\release\spacewin-daemon.exe'

$SessionId = (Get-Process -Id $PID).SessionId

# spacewin-daemon processes in this logon session.
function Get-SessionDaemon {
    @(Get-Process -Name 'spacewin-daemon' -ErrorAction SilentlyContinue |
        Where-Object { $_.SessionId -eq $SessionId })
}

function Wait-DaemonExit([int]$TimeoutMs) {
    $deadline = (Get-Date).AddMilliseconds($TimeoutMs)
    while ((Get-SessionDaemon).Count -gt 0 -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 100
    }
    (Get-SessionDaemon).Count -eq 0
}

# Ask the running daemon to quit (it restores window frames and clears session.json), and only
# force-stop it if it has not exited after about 5 seconds.
function Stop-SpaceWinDaemon {
    if ((Get-SessionDaemon).Count -eq 0) { return }
    Write-Host "[SpaceWin] Stopping running instance gracefully..."
    # Prefer the staged CLI (same build as the running daemon); fall back to the fresh build.
    $quitCli = @($PublishCli, $TargetCli) | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
    if ($quitCli) {
        # A CLI that cannot reach the daemon writes to stderr; the exit wait below decides.
        try { & $quitCli quit 2>$null | Out-Null } catch { }
    }
    if (Wait-DaemonExit 5000) { return }

    $left = Get-SessionDaemon
    Write-Warning ("[SpaceWin] spacewin-daemon (PID $(($left | ForEach-Object Id) -join ', ')) did not quit within 5 s; " +
        "force-stopping it. Tiled windows keep their tiled frames until SpaceWin restores them.")
    try {
        $left | Stop-Process -Force -ErrorAction Stop
    } catch {
        throw ("Could not stop spacewin-daemon: $($_.Exception.Message) It probably runs elevated " +
            "(\SpaceWin-Tray -Elevated): quit it from the tray icon, or rerun this script from an elevated PowerShell.")
    }
    if (-not (Wait-DaemonExit 2000)) {
        throw "spacewin-daemon is still running; quit it from the tray icon and rerun this script."
    }
}

# Copy $Source over $Destination. A running copy (for example `spacewin --mcp` started by an
# MCP client from publish\) locks the file against overwriting but not against renaming, so on
# failure the old file is moved aside and the new build put in place.
function Install-Binary([string]$Source, [string]$Destination) {
    Get-ChildItem -LiteralPath (Split-Path -Parent $Destination) -Filter "$(Split-Path -Leaf $Destination).old-*" -ErrorAction SilentlyContinue |
        Remove-Item -Force -ErrorAction SilentlyContinue
    try {
        Copy-Item -Force -LiteralPath $Source -Destination $Destination
    } catch {
        if (-not (Test-Path -LiteralPath $Destination)) { throw }
        $old = "$Destination.old-$((Get-Date).ToString('yyyyMMddHHmmss'))"
        Move-Item -LiteralPath $Destination -Destination $old
        Copy-Item -LiteralPath $Source -Destination $Destination
        $users = @(Get-Process -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -and $_.Path -ieq $Destination } | ForEach-Object { "$($_.Name) (PID $($_.Id))" })
        Write-Warning ("[SpaceWin] $Destination was in use$(if ($users) { ' by ' + ($users -join ', ') }); " +
            "the previous build was moved to $old. Restart those processes (for example your MCP client) " +
            "to pick up the new build; the .old file is removed on the next deploy.")
    }
}

function Get-TrayTask {
    Get-ScheduledTask -TaskName 'SpaceWin-Tray' -TaskPath '\' -ErrorAction SilentlyContinue
}

Push-Location $RepoRoot
try {
    $ErrorActionPreference = 'Continue'
    if ($SkipTests) {
        Write-Host "[SpaceWin] Skipping unit tests (-SkipTests)."
    } else {
        Write-Host "[SpaceWin] Running unit tests..."
        cargo test --locked
        if ($LASTEXITCODE -ne 0) { throw "cargo test --locked failed" }
    }

    Write-Host "[SpaceWin] Building release binaries..."
    cargo build --release --locked
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release --locked failed" }
    $ErrorActionPreference = 'Stop'

    # Gracefully stop any running daemon before replacing publish\spacewin-daemon.exe
    Stop-SpaceWinDaemon

    New-Item -ItemType Directory -Force -Path $PublishDir | Out-Null
    Install-Binary $TargetCli $PublishCli
    Install-Binary $TargetDaemon $PublishDaemon
    $cliMb = [Math]::Round((Get-Item $PublishCli).Length / 1MB, 2)
    $daemonMb = [Math]::Round((Get-Item $PublishDaemon).Length / 1MB, 2)
    Write-Host "[SpaceWin] Staged $PublishCli ($cliMb MB) + $PublishDaemon ($daemonMb MB)"

    $task = Get-TrayTask
    if ($task) {
        $taskExe = @($task.Actions | ForEach-Object Execute) -join ', '
        if ($taskExe.Trim('"') -ine $PublishDaemon) {
            Write-Host ("[SpaceWin] The \SpaceWin-Tray logon task runs $taskExe, not this build. " +
                "Rerun scripts\install-task.ps1 -Elevated from an elevated PowerShell to install it there.")
        }
    }

    if ($InstallStartup) {
        if ($task) {
            # Two autostart entries race for the single-instance mutex and the task can silently lose.
            Write-Host ("[SpaceWin] Skipped HKCU Run login startup: the \SpaceWin-Tray logon task already starts SpaceWin. " +
                "Remove it with scripts\uninstall-task.ps1 first if you want the Run entry instead.")
        } else {
            $runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
            Set-ItemProperty -Path $runKey -Name 'SpaceWin' -Value "`"$PublishDaemon`""
            Write-Host "[SpaceWin] Registered HKCU Run login startup ($PublishDaemon)."
        }
    }

    if ($Launch) {
        $argList = @()
        if ($Paused) { $argList += '--paused' }
        Start-Process -FilePath $PublishDaemon -ArgumentList $argList
        Write-Host "[SpaceWin] Launched spacewin-daemon.exe."
    }
}
finally {
    Pop-Location
}
