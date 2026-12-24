# Remove pc-agent and pc-voice from this PC. Run in an ADMIN PowerShell.
# Keeps the install directory (token, settings, logs) unless -RemoveData is passed.

param(
    [string]$InstallDir = 'C:\ProgramData\PcAgent',
    [switch]$RemoveData
)

$ErrorActionPreference = 'Stop'

foreach ($task in 'PcVoice', 'PcAgent') {
    Stop-ScheduledTask -TaskName $task -ErrorAction SilentlyContinue
    Unregister-ScheduledTask -TaskName $task -Confirm:$false -ErrorAction SilentlyContinue
}
Get-Process pc-agent, pc-voice -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -like "$InstallDir\*" } |
    ForEach-Object { Stop-Process -Id $_.Id -Force; $_.WaitForExit(5000) | Out-Null }

if (Get-Command tailscale -ErrorAction SilentlyContinue) {
    tailscale serve --https=443 off 2>$null
    Write-Host 'Tailscale serve for the agent turned off.'
}

if ($RemoveData -and (Test-Path $InstallDir)) {
    Remove-Item $InstallDir -Recurse -Force
    Write-Host "Removed $InstallDir (including token, settings and logs)."
} else {
    Write-Host "Programs stopped and tasks removed. Data kept in $InstallDir (use -RemoveData to delete)."
}
