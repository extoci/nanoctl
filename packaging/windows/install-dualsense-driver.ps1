<#
.SYNOPSIS
Installs the Microsoft WHLK-signed usbip-win2 driver so nanoctl can expose a
native wired Sony DualSense (VID 054C / PID 0CE6) with adaptive triggers,
2-finger touchpad, gyro/accel, RGB lightbar, speaker, and 4-channel HD haptics.

.DESCRIPTION
Downloads the official signed release from https://github.com/vadimgrn/usbip-win2/releases
and installs it silently (requires Administrator privileges; Secure Boot stays ON).
#>
[CmdletBinding()]
param(
  [string]$Version = "latest",
  [switch]$Force
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

if (-not $IsWindows -and $PSVersionTable.PSEdition -eq "Core") {
  throw "This script installs the Windows usbip-win2 driver and must run on Windows."
}

function Find-UsbipExecutable {
  if ($env:NANOCTL_USBIP_EXE -and (Test-Path -LiteralPath $env:NANOCTL_USBIP_EXE -PathType Leaf)) {
    return $env:NANOCTL_USBIP_EXE
  }
  $candidates = @(
    "C:\Program Files\USBip\usbip.exe",
    "C:\Program Files\usbip-win2\usbip.exe",
    "C:\Program Files (x86)\USBip\usbip.exe"
  )
  foreach ($candidate in $candidates) {
    if (Test-Path -LiteralPath $candidate -PathType Leaf) {
      return $candidate
    }
  }
  $cmd = Get-Command usbip.exe -ErrorAction SilentlyContinue
  if ($cmd) {
    return $cmd.Source
  }
  return $null
}

$existing = Find-UsbipExecutable
if ($existing -and -not $Force) {
  Write-Host "usbip-win2 is already installed at $existing."
  Write-Host "Run 'nanoctl doctor' to verify native DualSense readiness."
  exit 0
}

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
  throw "Installing the signed usbip-win2 driver requires an elevated PowerShell (Run as Administrator)."
}

$architecture = if ($env:PROCESSOR_ARCHITEW6432) {
  $env:PROCESSOR_ARCHITEW6432
} else {
  $env:PROCESSOR_ARCHITECTURE
}
$archToken = switch ($architecture.ToUpperInvariant()) {
  "AMD64" { "x64" }
  "ARM64" { "arm64" }
  default { throw "Unsupported Windows architecture for usbip-win2: $architecture" }
}

$headers = @{
  Accept = "application/vnd.github+json"
  "User-Agent" = "nanoctl-dualsense-installer"
}
$releaseUri = if ($Version -eq "latest") {
  "https://api.github.com/repos/vadimgrn/usbip-win2/releases/latest"
} else {
  "https://api.github.com/repos/vadimgrn/usbip-win2/releases/tags/$Version"
}

Write-Host "Querying usbip-win2 release metadata ($Version)..."
$release = Invoke-RestMethod -UseBasicParsing -Headers $headers -Uri $releaseUri
$msiAsset = $release.assets |
  Where-Object { $_.name -match "\.msi$" -and $_.name -match $archToken } |
  Select-Object -First 1
if (-not $msiAsset) {
  $msiAsset = $release.assets |
    Where-Object { $_.name -match "\.msi$" } |
    Select-Object -First 1
}
if (-not $msiAsset) {
  throw "Could not find a signed .msi asset in usbip-win2 release '$($release.tag_name)'."
}

$tempDir = Join-Path ([IO.Path]::GetTempPath()) ("nanoctl-usbip-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tempDir -Force | Out-Null
try {
  $msiPath = Join-Path $tempDir $msiAsset.name
  Write-Host "Downloading $($msiAsset.name) ($($release.tag_name))..."
  Invoke-WebRequest -UseBasicParsing -Headers $headers -Uri $msiAsset.browser_download_url -OutFile $msiPath

  Write-Host "Installing signed usbip-win2 driver (Secure Boot remains enabled)..."
  $proc = Start-Process -FilePath "msiexec.exe" -ArgumentList @("/i", "`"$msiPath`"", "/qn", "/norestart") -Wait -PassThru
  if ($proc.ExitCode -ne 0 -and $proc.ExitCode -ne 3010) {
    throw "msiexec failed with exit code $($proc.ExitCode)."
  }

  $installed = Find-UsbipExecutable
  if ($installed) {
    Write-Host "usbip-win2 installed at $installed."
  } else {
    Write-Warning "usbip-win2 MSI completed, but usbip.exe was not found in the standard install paths yet."
  }
  if ($proc.ExitCode -eq 3010) {
    Write-Warning "Windows requested a restart to finish activating the usbip-win2 driver."
  }
  Write-Host "Run 'nanoctl doctor' to verify native DualSense + HD haptics support."
}
finally {
  Remove-Item -LiteralPath $tempDir -Recurse -Force -ErrorAction SilentlyContinue
}
