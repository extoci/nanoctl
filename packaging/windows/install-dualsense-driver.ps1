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
  "User-Agent" = "nanoctl-dualsense-installer"
}

function Resolve-UsbipReleaseTag {
  param([string]$RequestedVersion)
  if ($RequestedVersion -ne "latest") {
    return $RequestedVersion
  }
  # Follow the public GitHub web redirect first so unauthenticated installs do
  # not fail on api.github.com per-IP rate limits.
  $request = [System.Net.HttpWebRequest]::Create("https://github.com/vadimgrn/usbip-win2/releases/latest")
  $request.AllowAutoRedirect = $false
  $request.UserAgent = "nanoctl-dualsense-installer"
  try {
    $response = $request.GetResponse()
    try {
      $location = $response.Headers["Location"]
    } finally {
      $response.Close()
    }
  } catch [System.Net.WebException] {
    $location = $_.Exception.Response.Headers["Location"]
  }
  if ($location -and $location -match "/releases/tag/([^/?#]+)") {
    return $Matches[1]
  }
  $apiHeaders = @{
    Accept = "application/vnd.github+json"
    "User-Agent" = "nanoctl-dualsense-installer"
  }
  $release = Invoke-RestMethod -UseBasicParsing -Headers $apiHeaders -Uri "https://api.github.com/repos/vadimgrn/usbip-win2/releases/latest"
  return $release.tag_name
}

function Resolve-UsbipInstallerAsset {
  param(
    [string]$Tag,
    [string]$ArchToken
  )
  $assetsUrl = "https://github.com/vadimgrn/usbip-win2/releases/expanded_assets/$Tag"
  $html = (Invoke-WebRequest -UseBasicParsing -Headers $headers -Uri $assetsUrl).Content
  $hrefs = [regex]::Matches($html, 'href="(/vadimgrn/usbip-win2/releases/download/[^"]+\.(?:exe|msi))"') |
    ForEach-Object { $_.Groups[1].Value } |
    Select-Object -Unique
  $match = $hrefs | Where-Object { $_ -match "(?i)$ArchToken.*\.(exe|msi)$" } | Select-Object -First 1
  if (-not $match) {
    $match = $hrefs | Where-Object { $_ -match "(?i)\.(exe|msi)$" } | Select-Object -First 1
  }
  if (-not $match) {
    throw "Could not find a signed installer (.exe or .msi) asset in usbip-win2 release '$Tag'."
  }
  return @{
    Name = [IO.Path]::GetFileName($match)
    Url = "https://github.com$match"
  }
}

Write-Host "Resolving usbip-win2 release ($Version)..."
$resolvedTag = Resolve-UsbipReleaseTag -RequestedVersion $Version
$installerAsset = Resolve-UsbipInstallerAsset -Tag $resolvedTag -ArchToken $archToken

$tempDir = Join-Path ([IO.Path]::GetTempPath()) ("nanoctl-usbip-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tempDir -Force | Out-Null
try {
  $installerPath = Join-Path $tempDir $installerAsset.Name
  Write-Host "Downloading $($installerAsset.Name) ($resolvedTag)..."
  Invoke-WebRequest -UseBasicParsing -Headers $headers -Uri $installerAsset.Url -OutFile $installerPath

  Write-Host "Installing signed usbip-win2 driver (Secure Boot remains enabled)..."
  if ($installerPath -match "\.msi$") {
    $proc = Start-Process -FilePath "msiexec.exe" -ArgumentList @("/i", "`"$installerPath`"", "/qn", "/norestart") -Wait -PassThru
  } else {
    # usbip-win2 ships a signed Inno Setup installer (USBip-<ver>-<arch>.exe).
    $proc = Start-Process -FilePath $installerPath -ArgumentList @("/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/SP-") -Wait -PassThru
  }
  if ($proc.ExitCode -ne 0 -and $proc.ExitCode -ne 3010) {
    throw "usbip-win2 installer failed with exit code $($proc.ExitCode)."
  }

  $installed = Find-UsbipExecutable
  if ($installed) {
    Write-Host "usbip-win2 installed at $installed."
  } else {
    Write-Warning "usbip-win2 installer completed, but usbip.exe was not found in the standard install paths yet."
  }
  if ($proc.ExitCode -eq 3010) {
    Write-Warning "Windows requested a restart to finish activating the usbip-win2 driver."
  }
  Write-Host "Run 'nanoctl doctor' to verify native DualSense + HD haptics support."
}
finally {
  Remove-Item -LiteralPath $tempDir -Recurse -Force -ErrorAction SilentlyContinue
}
