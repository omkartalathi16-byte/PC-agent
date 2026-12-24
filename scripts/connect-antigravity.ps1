# Connect the Antigravity desktop app, in both directions:
#   the Home key -> Antigravity's own voice mode, on and off (voice.json)
#   Antigravity -> this PC, through pc-agent as a local MCP server
#
# Restart Antigravity after running this so it loads the updated MCP config.

param([string]$Dir, [int]$Port = 8765)

$ErrorActionPreference = 'Stop'
if (-not $Dir) {
    $Dir = 'C:\ProgramData\PcAgent'
    if (-not (Test-Path "$Dir\pc-agent.exe")) { $Dir = Join-Path (Split-Path $PSScriptRoot -Parent) 'dist' }
}
$Dir = (Resolve-Path $Dir).Path
$exe = Join-Path $Dir 'pc-agent.exe'
if (-not (Test-Path $exe)) { throw "$exe is missing. Download the CI artifacts or run scripts\build.ps1 first." }

function Read-Settings([string]$path) {
    if (Test-Path $path) {
        $raw = Get-Content $path -Raw -Encoding UTF8
        if (-not [string]::IsNullOrWhiteSpace($raw)) {
            return $raw | ConvertFrom-Json
        }
    }
    New-Object PSObject
}
function Set-Value($object, [string]$name, $value) {
    $object | Add-Member -NotePropertyName $name -NotePropertyValue $value -Force
}
function Save-Settings([string]$path, $object) {
    [IO.File]::WriteAllText($path, ($object | ConvertTo-Json -Depth 50))   # UTF-8 without a byte order mark
}

# --- voice -> Antigravity -----------------------------------------------------
$file = Join-Path $Dir 'voice.json'
$voice = Read-Settings $file
$new = @{
    hotkey = 'home, ctrl+alt+m'
    app = 'Antigravity'
    app_args = ''
    window = 'Antigravity'
    text_box = 'text box'
    mode = ''
    voice_start = 'button Start Voice mode'
    voice_stop = @('button End')
    # Antigravity loads MCP servers globally, so every chat is already connected.
    chat_ready = ''
    chat_new = ''
    chat_first = ''
    answer_stop = 'button Cancel (Ctrl+D)'
    close_window = $false
    wake = @('antigravity', 'gemini')
    agent = "127.0.0.1:$Port"
}
foreach ($name in $new.Keys) { Set-Value $voice $name $new[$name] }
Save-Settings $file $voice
Write-Host "Voice settings: $file"

# --- Antigravity -> this PC ---------------------------------------------------
$configDir = Join-Path $env:USERPROFILE '.gemini\config'
$file = Join-Path $configDir 'mcp_config.json'
New-Item -ItemType Directory -Force -Path $configDir | Out-Null
if ((Test-Path $file) -and (Get-Item $file).Length -gt 0) {
    Copy-Item $file "$file.before-pc-agent" -Force
}
$agy = Read-Settings $file
if (-not $agy.mcpServers) { Set-Value $agy 'mcpServers' (New-Object PSObject) }
Set-Value $agy.mcpServers 'pc-agent' ([ordered]@{ command = $exe; args = @('mcp', '--dir', $Dir, '--port', "$Port") })
Save-Settings $file $agy
Write-Host "Antigravity MCP settings: $file"
Write-Host ''
Write-Host 'Done. Restart Antigravity so it picks up pc-agent.'
Write-Host 'Press Home (or Ctrl+Alt+M) to start and stop Antigravity voice mode.'
