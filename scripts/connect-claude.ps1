# Connect the Claude desktop app, in both directions:
#   the Copilot key -> Claude's own voice mode, on and off (voice.json)
#   the Claude app -> this PC, through pc-agent as a local tool
#
# Quit the Claude app first (tray icon > Quit): it reads its settings only when
# it starts. A copy of its settings file is kept next to it.

param([string]$Dir, [int]$Port = 8765)

$ErrorActionPreference = 'Stop'
if (-not $Dir) {
    $Dir = 'C:\ProgramData\PcAgent'
    if (-not (Test-Path "$Dir\pc-agent.exe")) { $Dir = Join-Path (Split-Path $PSScriptRoot -Parent) 'dist' }
}
$Dir = (Resolve-Path $Dir).Path
$exe = Join-Path $Dir 'pc-agent.exe'
if (-not (Test-Path $exe)) { throw "$exe is missing. Run scripts\build.ps1 first." }

$running = Get-Process claude -ErrorAction SilentlyContinue | Where-Object { $_.Path -match '\\WindowsApps\\Claude_|\\AnthropicClaude\\' }
if ($running) { throw 'The Claude app is still running. Quit it from its icon next to the clock, then run this again.' }

function Read-Settings([string]$path) {
    if (Test-Path $path) { Get-Content $path -Raw -Encoding UTF8 | ConvertFrom-Json } else { New-Object PSObject }
}
function Set-Value($object, [string]$name, $value) {
    $object | Add-Member -NotePropertyName $name -NotePropertyValue $value -Force
}
function Save-Settings([string]$path, $object) {
    [IO.File]::WriteAllText($path, ($object | ConvertTo-Json -Depth 50))   # UTF-8 without a byte order mark
}

# --- voice -> Claude ----------------------------------------------------------
$file = Join-Path $Dir 'voice.json'
$voice = Read-Settings $file
$new = @{
    hotkey = 'copilot, ctrl+alt+m'; app = 'Claude'; app_args = ''; window = 'Claude'; text_box = 'text box'
    mode = 'radio Claude'; voice_start = 'button Use voice mode'; voice_stop = @('button Stop', 'button Cancel')
    # A chat can use this PC when Claude shows this next to the message box. If the
    # open chat cannot, the shortcut starts a new one with this first message.
    chat_ready = "button $([Net.Dns]::GetHostName()), Connected"; chat_new = 'link New'
    chat_first = 'I control this PC by voice from this chat. For everything on this PC, including websites and apps, use the pc-agent tools. Their answers already show the screen as text, so take a screenshot only when that is not enough. Do what I ask right away and answer in one or two short spoken sentences. Reply to this message with just: Ready.'
    wake = @('claude', 'claud', 'cloud', 'clod'); agent = "127.0.0.1:$Port"
}
foreach ($name in $new.Keys) { Set-Value $voice $name $new[$name] }
Save-Settings $file $voice
Write-Host "Voice settings: $file"

# --- Claude -> this PC --------------------------------------------------------
$file = Join-Path $env:APPDATA 'Claude\claude_desktop_config.json'
if (Test-Path $file) {
    Copy-Item $file "$file.before-pc-agent" -Force
} else {
    New-Item -ItemType Directory -Force -Path (Split-Path $file) | Out-Null
}
$claude = Read-Settings $file
if (-not $claude.mcpServers) { Set-Value $claude 'mcpServers' (New-Object PSObject) }
Set-Value $claude.mcpServers 'pc-agent' ([ordered]@{ command = $exe; args = @('mcp', '--dir', $Dir, '--port', "$Port") })
Save-Settings $file $claude
Write-Host "Claude settings: $file (old version: $file.before-pc-agent)"
Write-Host ''
Write-Host 'Done. Start the agent (scripts\start.ps1), then open the Claude app.'
Write-Host 'Whether Claude asks before it uses your PC is set next to its message box ("Permission mode").'
