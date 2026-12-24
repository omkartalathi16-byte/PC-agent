# Start pc-agent and pc-voice from the dist folder, without installing anything.
#
#   scripts\start.ps1              start both (again) with admin rights
#   scripts\start.ps1 -DebugLog    the same, with detailed logs
#   scripts\start.ps1 -Normal      without admin rights
#   scripts\start.ps1 -Stop        stop both
#
# Windows asks once per start whether this may have admin rights; click Yes.
# New versions of the programs put into dist\new take the place of the old ones.
# They run until you sign out or stop them; use scripts\install.ps1 to have them
# start by themselves.

param([switch]$Stop, [switch]$DebugLog, [switch]$Normal, [int]$Port = 8765)

$ErrorActionPreference = 'Stop'
$dist = Join-Path (Split-Path $PSScriptRoot -Parent) 'dist'
$programs = 'pc-voice', 'pc-agent'

$me = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
$isAdmin = $me.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $isAdmin -and -not $Normal) {
    # Run this script again as admin, and show here what it said.
    $said = [IO.Path]::GetTempFileName()
    $flags = "-Port $Port" + $(if ($Stop) { ' -Stop' }) + $(if ($DebugLog) { ' -DebugLog' })
    $quote = { param($text) "'" + $text.Replace("'", "''") + "'" }
    $run = "try { & $(& $quote $PSCommandPath) $flags *>&1 | Out-File $(& $quote $said) -Encoding utf8; exit 0 } catch { `$_.Exception.Message | Out-File $(& $quote $said) -Append -Encoding utf8; exit 1 }"
    $code = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($run))
    Write-Host 'Windows asks now whether this may have admin rights. Click Yes.'
    try {
        $child = Start-Process powershell.exe -Verb RunAs -WindowStyle Hidden -PassThru -ArgumentList "-NoProfile -ExecutionPolicy Bypass -EncodedCommand $code"
    } catch {
        Remove-Item $said -ErrorAction SilentlyContinue
        throw 'No admin rights were given, so nothing was changed. Run this again and click Yes, or use -Normal.'
    }
    # Not -Wait: that would also wait for the agent, which keeps running.
    $null = $child.Handle
    if (-not $child.WaitForExit(90000)) { throw "The admin part did not finish. So far: $(Get-Content $said -Raw)" }
    $text = (Get-Content $said -Raw -Encoding UTF8)
    Remove-Item $said -ErrorAction SilentlyContinue
    if ($child.ExitCode -ne 0) { throw "$text".Trim() }
    Write-Host "$text".Trim()
    return
}

if (-not $isAdmin -and (Get-Process $programs -ErrorAction SilentlyContinue | Where-Object { -not $_.Path })) {
    throw 'The programs run with admin rights now, so only an admin can stop them. Run this without -Normal.'
}
Get-Process $programs -ErrorAction SilentlyContinue | Where-Object { $_.Path -like "$dist\*" } | ForEach-Object {
    # The Claude app runs its own pc-agent as a bridge; that one stays.
    $line = (Get-CimInstance Win32_Process -Filter "ProcessId=$($_.Id)" -ErrorAction SilentlyContinue).CommandLine
    if ($line -notmatch '"?\s+mcp\s') { Stop-Process -Id $_.Id -Force; $_.WaitForExit(5000) | Out-Null }
}
if ($Stop) { Write-Host 'Stopped.'; return }

foreach ($name in $programs) {
    $new = "$dist\new\$name.exe"
    if (-not (Test-Path $new)) { continue }
    # The bridge of the Claude app may still run the old one. Such a file cannot
    # be replaced, but it can get another name.
    for ($i = 1; Test-Path "$dist\$name.exe"; $i++) {
        if ($i -gt 20) { throw "$dist\$name.exe cannot be replaced." }
        $old = "$dist\$name.old$i.exe"
        if (Test-Path $old) { Remove-Item $old -Force -ErrorAction SilentlyContinue }
        if (-not (Test-Path $old)) { Move-Item "$dist\$name.exe" $old }
    }
    Move-Item $new "$dist\$name.exe"
    Write-Host "New $name.exe is in place."
}
foreach ($name in $programs) {
    if (-not (Test-Path "$dist\$name.exe")) { throw "$dist\$name.exe is missing. Run scripts\build.ps1 first." }
}
if (Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue) {
    throw "Something else already uses port $Port (an installed pc-agent?)."
}
$token = Join-Path $dist 'token.txt'
if (-not (Test-Path $token)) {
    $bytes = New-Object byte[] 32
    [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
    [IO.File]::WriteAllText($token, (($bytes | ForEach-Object { $_.ToString('x2') }) -join ''))
}
if ($DebugLog) { Set-Content (Join-Path $dist 'DEBUG') '' }

$agent = Start-Process "$dist\pc-agent.exe" -ArgumentList "serve --background --dir `"$dist`" --port $Port" -WindowStyle Hidden -PassThru
$headers = @{ Authorization = "Bearer $((Get-Content $token -Raw).Trim())" }
$system = $null
# Windows may check a new program for a while before it lets it run.
$end = (Get-Date).AddSeconds(45)
while (-not $system -and (Get-Date) -lt $end) {
    if ($agent.HasExited) { throw "The agent stopped right away (code $($agent.ExitCode)). Look at $dist\agent-audit.log, or run this again." }
    try { $system = Invoke-RestMethod "http://127.0.0.1:$Port/system" -Headers $headers -TimeoutSec 5 }
    catch { Start-Sleep -Milliseconds 250 }
}
if (-not $system) { throw "The agent does not answer. Look at $dist\agent-audit.log and agent-error.txt." }
Start-Process "$dist\pc-voice.exe" -ArgumentList "--dir `"$dist`""
Write-Host "Agent running, admin rights: $($system.admin)"
Write-Host 'Voice ready: press the shortcut key to start and stop listening.'
if (Test-Path (Join-Path $dist 'DEBUG')) { Write-Host "Detailed logs are ON in $dist" }
