<#
.SYNOPSIS
    Build SpaceWin (CLI + GUI tray daemon) in release mode, stage to publish\, and optionally install startup.
#>
param(
    [switch]$InstallStartup,
    [switch]$Launch,
    [switch]$Paused
)

$ErrorActionPreference = 'Stop'
$RepoRoot = Split-Path -Parent $PSScriptRoot
$PublishDir = Join-Path $RepoRoot 'publish'
$PublishCli = Join-Path $PublishDir 'spacewin.exe'
$PublishDaemon = Join-Path $PublishDir 'spacewin-daemon.exe'
$TargetCli = Join-Path $RepoRoot 'target\release\spacewin.exe'
$TargetDaemon = Join-Path $RepoRoot 'target\release\spacewin-daemon.exe'

Push-Location $RepoRoot
try {
    $ErrorActionPreference = 'Continue'
    Write-Host "[SpaceWin] Running unit tests..."
    cargo test
    if ($LASTEXITCODE -ne 0) { throw "cargo test failed" }

    Write-Host "[SpaceWin] Building release binaries..."
    cargo build --release
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed" }
    $ErrorActionPreference = 'Stop'

    # Gracefully stop any running daemon before replacing publish\spacewin-daemon.exe
    $running = Get-Process -Name 'spacewin-daemon','spacewin' -ErrorAction SilentlyContinue
    if ($running) {
        Write-Host "[SpaceWin] Stopping running instance gracefully..."
        if (Test-Path $PublishCli) {
            & $PublishCli quit 2>$null | Out-Null
            Start-Sleep -Milliseconds 400
        }
        Get-Process -Name 'spacewin-daemon' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 200
    }

    New-Item -ItemType Directory -Force -Path $PublishDir | Out-Null
    Copy-Item -Force $TargetCli $PublishCli
    Copy-Item -Force $TargetDaemon $PublishDaemon
    $cliMb = [Math]::Round((Get-Item $PublishCli).Length / 1MB, 2)
    $daemonMb = [Math]::Round((Get-Item $PublishDaemon).Length / 1MB, 2)
    Write-Host "[SpaceWin] Staged $PublishCli ($cliMb MB) + $PublishDaemon ($daemonMb MB)"

    if ($InstallStartup) {
        $runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
        Set-ItemProperty -Path $runKey -Name 'SpaceWin' -Value "`"$PublishDaemon`""
        Write-Host "[SpaceWin] Registered HKCU Run login startup ($PublishDaemon)."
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
