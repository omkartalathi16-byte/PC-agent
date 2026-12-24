# Build pc-agent.exe and pc-voice.exe into the dist folder.
#
#   scripts\build.ps1              both programs and the speech model
#   scripts\build.ps1 -SkipVoice   only pc-agent.exe
#
# Works with either Rust toolchain. If the GNU one is installed it is used,
# because it needs no Microsoft build tools.

param([switch]$SkipVoice)

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$dist = Join-Path $root 'dist'
New-Item -ItemType Directory -Force -Path $dist | Out-Null

$gnu = 'stable-x86_64-pc-windows-gnu'
$toolchain = @()
if ((Get-Command rustup -ErrorAction SilentlyContinue) -and ((rustup toolchain list) -match "^$gnu")) {
    $toolchain = @("+$gnu")
}

# The GNU tools cannot handle a space in the build path (as in "C:\Users\First
# Last"), so use the folder's short name, or a folder without spaces.
$target = Join-Path $root 'target'
New-Item -ItemType Directory -Force -Path $target | Out-Null
$target = (New-Object -ComObject Scripting.FileSystemObject).GetFolder($target).ShortPath
if ($target -match ' ') { $target = Join-Path $env:ProgramData 'pc-agent-build' }

$before = $env:CARGO_TARGET_DIR
$env:CARGO_TARGET_DIR = $target
Push-Location $root
try {
    cargo @toolchain build --release
    if ($LASTEXITCODE) { throw 'Building pc-agent failed.' }
    Copy-Item "$target\release\pc-agent.exe" $dist -Force
    if (-not $SkipVoice) {
        cargo @toolchain build --release -p pc-voice
        if ($LASTEXITCODE) { throw 'Building pc-voice failed.' }
        Copy-Item "$target\release\pc-voice.exe" $dist -Force
        & "$PSScriptRoot\get-voice-model.ps1" -Dest (Join-Path $dist 'voice-model')
    }
} finally {
    Pop-Location
    $env:CARGO_TARGET_DIR = $before
}
Write-Host "Done: $dist"
