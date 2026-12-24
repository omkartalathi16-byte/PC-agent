# Install or update pc-agent (and pc-voice) on this Windows PC.
# Run in an ADMIN PowerShell.
#
# What it does:
#   1. Finds the programs in dist\, next to this script or in the repo root,
#      or builds them with scripts\build.ps1.
#   2. Installs to C:\ProgramData\PcAgent with a generated 32-byte token that
#      only admins, SYSTEM and you can read.
#   3. Starts the agent at every logon with highest privileges (full control).
#   4. Starts pc-voice at every logon, also with highest privileges: otherwise
#      Windows hides the shortcut key from it while an admin window is in front.
#      The microphone stays off until you press the key (Ctrl+Alt+M).
#   5. Publishes the agent inside the tailnet only: tailscale serve --bg 8765
#      (HTTPS on this machine's MagicDNS name, never the public internet).
#   6. Health-checks the agent without printing the token.
#
# Safe to run again to update. Undo with scripts\uninstall.ps1.

param(
    [string]$InstallDir = 'C:\ProgramData\PcAgent',
    [int]$Port = 8765,
    [switch]$SkipVoice,
    [switch]$DebugLog,
    [switch]$SkipTailscaleServe
)

$ErrorActionPreference = 'Stop'

$me = [Security.Principal.WindowsIdentity]::GetCurrent()
$isAdmin = ([Security.Principal.WindowsPrincipal] $me).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $isAdmin) { throw 'Run this script in an admin PowerShell.' }

# --- 1. Find or build the programs --------------------------------------------
$root = Split-Path $PSScriptRoot -Parent
$places = @((Join-Path $root 'dist'), $PSScriptRoot, $root)
function Find-File([string]$name) {
    $places | ForEach-Object { Join-Path $_ $name } | Where-Object { Test-Path $_ } | Select-Object -First 1
}
$wanted = @('pc-agent.exe')
if (-not $SkipVoice) { $wanted += 'pc-voice.exe' }
if ($wanted | Where-Object { -not (Find-File $_) }) {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw "Not found: $($wanted -join ', '). Download them from GitHub Actions into $root\dist and run this again."
    }
    Write-Host 'Programs not found; building them...'
    & "$PSScriptRoot\build.ps1" -SkipVoice:$SkipVoice
}

# --- 2. Stop what is running, then copy ---------------------------------------
foreach ($task in 'PcAgent', 'PcVoice') {
    Stop-ScheduledTask -TaskName $task -ErrorAction SilentlyContinue
    Unregister-ScheduledTask -TaskName $task -Confirm:$false -ErrorAction SilentlyContinue
}
# A running exe cannot be replaced.
Get-Process pc-agent, pc-voice -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -like "$InstallDir\*" } |
    ForEach-Object { Stop-Process -Id $_.Id -Force; $_.WaitForExit(5000) | Out-Null }

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
foreach ($name in $wanted) {
    $from = Find-File $name
    Copy-Item $from (Join-Path $InstallDir $name) -Force
    Write-Host "Installed $name from $from"
}
if (-not $SkipVoice) {
    $model = Join-Path $InstallDir 'voice-model'
    $local = Find-File 'voice-model'
    if ($local) { Copy-Item $local $InstallDir -Recurse -Force }
    & "$PSScriptRoot\get-voice-model.ps1" -Dest $model   # checks the files, downloads what is missing
}
# Left over from versions before 0.2.
Remove-Item (Join-Path $InstallDir 'run-agent.cmd') -ErrorAction SilentlyContinue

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

# Everything in the folder: admins, SYSTEM and you only. SIDs, because group
# names are different on Windows in other languages.
icacls $InstallDir /inheritance:r /grant '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' "*$($me.User.Value):(OI)(CI)F" | Out-Null
if ($LASTEXITCODE) { throw "Could not protect $InstallDir." }
icacls "$InstallDir\*" /reset /T /Q | Out-Null
if ($LASTEXITCODE) { throw "Could not protect the files in $InstallDir." }

# The detailed logs, for finding problems. Delete the file to turn them off.
if ($DebugLog) { Set-Content (Join-Path $InstallDir 'DEBUG') '' }

if (-not $SkipVoice -and $Port -ne 8765) {
    $file = Join-Path $InstallDir 'voice.json'
    $json = if (Test-Path $file) { Get-Content $file -Raw | ConvertFrom-Json } else { New-Object psobject }
    $json | Add-Member -NotePropertyName agent -NotePropertyValue "127.0.0.1:$Port" -Force
    $json | ConvertTo-Json | Set-Content $file -Encoding utf8
}

# --- 3 and 4. Start at logon --------------------------------------------------
# Without the battery settings, Windows would not start the programs on a
# laptop running on battery, and would stop them when it is unplugged.
$settings = New-ScheduledTaskSettingsSet -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1) `
    -ExecutionTimeLimit (New-TimeSpan -Seconds 0) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $me.Name
function Start-AtLogon([string]$task, [string]$exe, [string]$arguments, [string]$level) {
    $action = New-ScheduledTaskAction -Execute (Join-Path $InstallDir $exe) -Argument $arguments
    $principal = New-ScheduledTaskPrincipal -UserId $me.Name -RunLevel $level -LogonType Interactive
    Register-ScheduledTask -TaskName $task -Action $action -Trigger $trigger -Principal $principal -Settings $settings | Out-Null
    Start-ScheduledTask -TaskName $task
    Write-Host "Scheduled task '$task' registered and started."
}
Start-AtLogon 'PcAgent' 'pc-agent.exe' "serve --dir `"$InstallDir`" --port $Port --background" 'Highest'
if (-not $SkipVoice) { Start-AtLogon 'PcVoice' 'pc-voice.exe' "--dir `"$InstallDir`"" 'Highest' }

# --- 5. Publish inside the tailnet only ---------------------------------------
if (-not $SkipTailscaleServe) {
    if (Get-Command tailscale -ErrorAction SilentlyContinue) {
        tailscale serve --bg $Port
        $status = tailscale status --json | ConvertFrom-Json
        Write-Host "Tailnet URL: https://$($status.Self.DNSName.TrimEnd('.'))/"
    } else {
        Write-Warning "Tailscale not found. Install it, sign in, then run: tailscale serve --bg $Port"
    }
}

# --- 6. Health check (token never printed) ------------------------------------
$headers = @{ Authorization = "Bearer $((Get-Content $tokenFile -Raw).Trim())" }
$health = $null
foreach ($try in 1..20) {
    try { $health = Invoke-RestMethod "http://127.0.0.1:$Port/health" -Headers $headers -TimeoutSec 5; break }
    catch { Start-Sleep -Milliseconds 500 }
}
if ($health) {
    $system = Invoke-RestMethod "http://127.0.0.1:$Port/system" -Headers $headers -TimeoutSec 10
    Write-Host "Health OK: version $($health.version) on $($health.hostname), admin rights: $($system.admin)"
} else {
    Write-Warning "The agent does not answer. Look at $InstallDir\agent-audit.log and agent-error.txt."
}

Write-Host ''
Write-Host 'Done. Token file (keep private, never commit or paste in chat):'
Write-Host "  $tokenFile"
if (Test-Path (Join-Path $InstallDir 'DEBUG')) { Write-Host "Detailed logs are ON: $InstallDir\agent-debug.log and voice.log" }
Write-Host "Kill switch: create $InstallDir\STOP, or stop the PcAgent task."
if (-not $SkipVoice) {
    Write-Host "Voice: press Ctrl+Alt+M and say `"Muse, ...`". Settings: $InstallDir\voice.json"
}
