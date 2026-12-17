# Builds dist\ONVIA-portable.zip: the release remote.exe and portable.txt in an ONVIA folder.
# portable.txt beside remote.exe keeps its data in ONVIA\data instead of %APPDATA%\Remote.
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot
cargo build -p app --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$stage = Join-Path $env:TEMP "onvia-portable"
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force (Join-Path $stage "ONVIA") | Out-Null
Copy-Item target\release\remote.exe (Join-Path $stage "ONVIA\remote.exe")
# UTF-8 with BOM so Notepad on any Windows 10 shows the Korean text.
$text = Get-Content packaging\portable.txt -Raw -Encoding UTF8
[IO.File]::WriteAllText((Join-Path $stage "ONVIA\portable.txt"), $text.Replace("`n", "`r`n"), (New-Object Text.UTF8Encoding $true))
New-Item -ItemType Directory -Force dist | Out-Null
$zip = "dist\ONVIA-portable.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path (Join-Path $stage "ONVIA") -DestinationPath $zip
Remove-Item -Recurse -Force $stage
$size = [math]::Round((Get-Item $zip).Length / 1MB, 1)
Write-Host "$zip ($size MB)"
