# Remove pc-agent from this PC. Run in an ADMIN PowerShell.
# Keeps the install directory (token, logs) unless -RemoveData is passed.

param(
    [string]$InstallDir = 'C:\ProgramData\PcAgent',
    [switch]$RemoveData
)

$ErrorActionPreference = 'Stop'

Stop-ScheduledTask -TaskName 'PcAgent' -ErrorAction SilentlyContinue
Unregister-ScheduledTask -TaskName 'PcAgent' -Confirm:$false -ErrorAction SilentlyContinue
Get-Process pc-agent -ErrorAction SilentlyContinue | Stop-Process -Force

if (Get-Command tailscale -ErrorAction SilentlyContinue) {
    tailscale serve --https=443 off 2>$null
    Write-Host 'Tailscale serve for the agent turned off.'
}

if ($RemoveData -and (Test-Path $InstallDir)) {
    Remove-Item $InstallDir -Recurse -Force
    Write-Host "Removed $InstallDir (including token and logs)."
} else {
    Write-Host "Agent stopped and task removed. Data kept in $InstallDir (use -RemoveData to delete)."
}
