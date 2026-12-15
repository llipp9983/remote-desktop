# Builds dist\RemoteSetup.exe: the release remote.exe, wrapped in the installer.
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot
cargo build -p app --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo build --release --manifest-path installer\Cargo.toml
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item installer\target\release\RemoteSetup.exe dist\RemoteSetup.exe -Force
$size = [math]::Round((Get-Item dist\RemoteSetup.exe).Length / 1MB, 1)
Write-Host "dist\RemoteSetup.exe ($size MB)"
