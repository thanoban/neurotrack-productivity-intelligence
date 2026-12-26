# Builds the program and makes the npm package file. Does not publish anything.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
cargo build --release --manifest-path "$root/Cargo.toml"
if ($LASTEXITCODE) { exit 1 }
$out = "$PSScriptRoot/vendor/win32-x64"
New-Item -ItemType Directory -Force $out | Out-Null
Copy-Item "$root/target/release/neurotrack.exe" $out
Copy-Item "$root/LICENSE", "$root/THIRD_PARTY_LICENSES.txt" $PSScriptRoot
Push-Location $PSScriptRoot
try { npm pack } finally { Pop-Location }
