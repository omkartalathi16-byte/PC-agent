# Download the speech model (OpenAI Whisper tiny.en, 151 MB, MIT license) and
# check that every file is exactly the one this project was tested with.
# Runs once; after that, speech recognition needs no internet.

param([Parameter(Mandatory)][string]$Dest)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'   # the progress bar makes downloads many times slower
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$source = 'https://huggingface.co/openai/whisper-tiny.en/resolve/main'
$files = [ordered]@{
    'config.json'       = 'B5366317DF280F79E6CC366F259F379674F81A8721D458ACF2E00680CCB10B1D'
    'tokenizer.json'    = '5EB60CEC1E77AEEB6869A2BB5A8E01A84C3FE5D072D75369343021FE6F5310D0'
    'model.safetensors' = 'DB59695928DED6043ADAEF491A53EF4E12DA9611184D77C53BAA691A60B958AD'
}

New-Item -ItemType Directory -Force -Path $Dest | Out-Null
foreach ($name in $files.Keys) {
    $path = Join-Path $Dest $name
    if ((Test-Path $path) -and (Get-FileHash $path).Hash -eq $files[$name]) { continue }
    Write-Host "Downloading $name..."
    $part = "$path.part"
    Invoke-WebRequest "$source/$name" -OutFile $part -UseBasicParsing
    if ((Get-FileHash $part).Hash -ne $files[$name]) {
        Remove-Item $part -Force
        throw "$name is not the file this project was tested with; not using it."
    }
    Move-Item $part $path -Force
}
Write-Host "Speech model ready in $Dest"
