# Build the isolated Windows test app. The published installer is never invoked.
$ErrorActionPreference = 'Stop'
Push-Location $PSScriptRoot
$oldHost = $env:NANOCTL_PREALPHA_HOST
try {
    $root = (Resolve-Path ../..).Path
    $target = Join-Path $root 'target/prealpha'
    $env:NANOCTL_PREALPHA_HOST = Join-Path $target 'host/release/nanoctl.exe'
    cargo rustc --manifest-path ../../crates/nanoctl-agent/Cargo.toml --target-dir "$target/host" --locked --release --bin nanoctl --features prealpha -- -C link-arg=/SUBSYSTEM:WINDOWS -C link-arg=/ENTRY:mainCRTStartup
    if ($LASTEXITCODE) { throw 'Host build failed' }
    cargo build --target-dir "$target/app" --release --locked --features prealpha
    if ($LASTEXITCODE) { throw 'Desktop build failed' }
    New-Item -ItemType Directory -Force "$root/dist" | Out-Null
    $output = "$root/dist/nanoctl-prealpha-setup.exe"
    makensis "/DPAYLOAD=$target/app/release/nanoctl-rune.exe" "/DOUTPUT=$output" prealpha.nsi
    if ($LASTEXITCODE) { throw 'Installer build failed' }
    Get-FileHash $output
} finally {
    $env:NANOCTL_PREALPHA_HOST = $oldHost
    Pop-Location
}
