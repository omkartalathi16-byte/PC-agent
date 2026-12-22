# Install pc-agent on this Windows PC. Run in an ADMIN PowerShell.
#
# What it does:
#   1. Finds pc-agent.exe next to this script / repo root / target\release,
#      or builds it with cargo if none exists.
#   2. Installs to C:\ProgramData\PcAgent with a generated 32-byte token.
#   3. Registers a scheduled task that starts the agent at logon with
#      highest privileges for the current user.
#   4. Publishes it inside the tailnet only: tailscale serve --bg 8765
#      (HTTPS on this machine's MagicDNS name, never the public internet).
#   5. Health-checks the local endpoint without printing the token.
#
# Undo with scripts\uninstall.ps1.

param(
    [string]$InstallDir = 'C:\ProgramData\PcAgent',
    [int]$Port = 8765,
    [switch]$SkipTailscaleServe
)

$ErrorActionPreference = 'Stop'

$isAdmin = ([Security.Principal.WindowsPrincipal] [Security.Principal.WindowsIdentity]::GetCurrent()
    ).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $isAdmin) { throw 'Run this script in an admin PowerShell.' }

# --- 1. Locate or build the binary -------------------------------------------
$repoRoot = Split-Path $PSScriptRoot -Parent
$candidates = @(
    (Join-Path $PSScriptRoot 'pc-agent.exe'),
    (Join-Path $repoRoot 'pc-agent.exe'),
    (Join-Path $repoRoot 'target\release\pc-agent.exe')
)
$exe = $candidates | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $exe) {
    if (Get-Command cargo -ErrorAction SilentlyContinue) {
        Write-Host 'No pc-agent.exe found; building with cargo...'
        Push-Location $repoRoot
        try { cargo build --release } finally { Pop-Location }
        $exe = Join-Path $repoRoot 'target\release\pc-agent.exe'
    } else {
        throw 'pc-agent.exe not found and cargo is not installed. Download the build artifact from GitHub Actions, place pc-agent.exe next to this script, and re-run.'
    }
}
Write-Host "Using binary: $exe"

# --- 2. Install files + token -------------------------------------------------
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
Copy-Item $exe (Join-Path $InstallDir 'pc-agent.exe') -Force

$tokenFile = Join-Path $InstallDir 'token.txt'
if (-not (Test-Path $tokenFile)) {
    $bytes = New-Object byte[] 32
    [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
    $token = ($bytes | ForEach-Object { $_.ToString('x2') }) -join ''
    Set-Content -Path $tokenFile -Value $token -NoNewline -Encoding ascii
    Write-Host 'Generated a new agent token.'
} else {
    Write-Host 'Keeping the existing agent token.'
}
# Token and install dir: admins + SYSTEM + current user only.
icacls $InstallDir /inheritance:r /grant 'Administrators:F' /grant 'SYSTEM:F' /grant "$env:USERNAME:F" | Out-Null
icacls $tokenFile /inheritance:r /grant 'Administrators:F' /grant 'SYSTEM:F' /grant "$env:USERNAME:R" | Out-Null

# Wrapper so the scheduled task carries the environment.
$wrapper = Join-Path $InstallDir 'run-agent.cmd'
@"
@echo off
set AGENT_TOKEN_FILE=$tokenFile
set AGENT_BIND=127.0.0.1:$Port
set AGENT_AUDIT_LOG=$InstallDir\agent-audit.log
set AGENT_STOP_FILE=$InstallDir\STOP
"$InstallDir\pc-agent.exe" serve >> "$InstallDir\agent.log" 2>&1
"@ | Set-Content -Path $wrapper -Encoding ascii

# --- 3. Scheduled task at logon, highest privileges ---------------------------
$taskName = 'PcAgent'
Unregister-ScheduledTask -TaskName $taskName -Confirm:$false -ErrorAction SilentlyContinue
$action = New-ScheduledTaskAction -Execute $wrapper
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME
$principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -RunLevel Highest -LogonType Interactive
$settings = New-ScheduledTaskSettingsSet -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1) `
    -ExecutionTimeLimit (New-TimeSpan -Seconds 0)
Register-ScheduledTask -TaskName $taskName -Action $action -Trigger $trigger `
    -Principal $principal -Settings $settings | Out-Null
Start-ScheduledTask -TaskName $taskName
Write-Host "Scheduled task '$taskName' registered and started."

# --- 4. Publish inside the tailnet only ---------------------------------------
if (-not $SkipTailscaleServe) {
    if (Get-Command tailscale -ErrorAction SilentlyContinue) {
        tailscale serve --bg $Port
        $status = tailscale status --json | ConvertFrom-Json
        $dns = $status.Self.DNSName.TrimEnd('.')
        Write-Host "Tailnet URL: https://$dns/"
    } else {
        Write-Warning 'Tailscale CLI not found. Install Tailscale, sign in, then run: tailscale serve --bg 8765'
    }
}

# --- 5. Health check (token never printed) ------------------------------------
Start-Sleep -Seconds 2
$token = (Get-Content $tokenFile -Raw).Trim()
try {
    $health = Invoke-RestMethod -Uri "http://127.0.0.1:$Port/health" `
        -Headers @{ Authorization = "Bearer $token" } -TimeoutSec 5
    Write-Host "Health OK: version $($health.version) on $($health.hostname)"
} catch {
    Write-Warning "Health check failed: $_  (see $InstallDir\agent.log)"
}

Write-Host ''
Write-Host 'Done. Token file (keep private, never commit or paste in chat):'
Write-Host "  $tokenFile"
Write-Host 'Kill switch: create C:\ProgramData\PcAgent\STOP, or stop the PcAgent task.'
