[CmdletBinding()]
param()

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
$Repository = if ($env:NANOCTL_REPOSITORY) { $env:NANOCTL_REPOSITORY } else { "extoci/nanoctl" }
$RequestedVersion = if ($env:NANOCTL_VERSION) { $env:NANOCTL_VERSION.Trim() } else { "latest" }

if (-not $IsWindows -and $PSVersionTable.PSEdition -eq "Core") {
  throw "This installer supports Windows. On Linux or macOS, use install.sh."
}

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $isAdmin) {
  throw "Windows requires Administrator permissions to register the nanoctl background service. Please re-run from an elevated PowerShell prompt (right-click PowerShell -> 'Run as administrator')."
}

$architecture = if ($env:PROCESSOR_ARCHITEW6432) {
  $env:PROCESSOR_ARCHITEW6432
} else {
  $env:PROCESSOR_ARCHITECTURE
}
$target = switch ($architecture.ToUpperInvariant()) {
  "AMD64" { "windows-x64" }
  "ARM64" { "windows-arm64" }
  default { throw "Unsupported Windows architecture: $architecture" }
}

$resolvedVersion = if ($RequestedVersion -eq "latest") {
  $release = Invoke-RestMethod `
    -UseBasicParsing `
    -Headers @{ Accept = "application/vnd.github+json"; "User-Agent" = "nanoctl-installer" } `
    -Uri "https://api.github.com/repos/$Repository/releases/latest"
  [string]$release.tag_name
} elseif ($RequestedVersion.StartsWith("v")) {
  $RequestedVersion
} else {
  "v$RequestedVersion"
}
if ($resolvedVersion -notmatch "^v\d+\.\d+\.\d+(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$") {
  throw "The release version '$resolvedVersion' is not a valid nanoctl semantic version."
}

$displayVersion = $resolvedVersion.Substring(1)
$baseUrl = "https://github.com/$Repository/releases/download/$resolvedVersion"
$asset = "nanoctl-$target.exe"
$installRoot = Join-Path ([Environment]::GetFolderPath("ProgramFiles")) "nanoctl"
# Only administrators can change files here, so nothing can swap the download after it is checked.
$temporary = Join-Path $installRoot ("updates\" + [Guid]::NewGuid().ToString("N"))

function Set-CurrentProcessNanoctlPath {
  param([Parameter(Mandatory = $true)][string]$Directory)

  $normalizedInstallRoot = $Directory.TrimEnd("\")
  $processEntries = @($env:Path -split ";" | Where-Object {
    $_ -and -not [string]::Equals($_.Trim().TrimEnd("\"), $normalizedInstallRoot, [StringComparison]::OrdinalIgnoreCase)
  })
  $env:Path = (@($Directory) + $processEntries) -join ";"
}

try {
  New-Item -ItemType Directory -Path $temporary -Force | Out-Null
  $download = Join-Path $temporary "nanoctl.exe"
  $checksum = Join-Path $temporary "nanoctl.exe.sha256"

  Write-Host "Downloading nanoctl $displayVersion for $target..."
  Invoke-WebRequest -UseBasicParsing "$baseUrl/$asset" -OutFile $download
  Invoke-WebRequest -UseBasicParsing "$baseUrl/$asset.sha256" -OutFile $checksum

  $expected = ((Get-Content -LiteralPath $checksum -Raw) -split "\s+")[0]
  if ($expected -notmatch "^[0-9a-fA-F]{64}$") {
    throw "The release checksum is invalid."
  }
  $actual = (Get-FileHash -LiteralPath $download -Algorithm SHA256).Hash
  if ($actual -ine $expected) {
    throw "The release checksum did not match."
  }

  $downloadVersion = (& $download --version 2>&1 | Out-String).Trim()
  if ($LASTEXITCODE -ne 0) {
    throw "The downloaded nanoctl executable did not start."
  }
  if ($downloadVersion -notmatch "(?m)^nanoctl\s+$([regex]::Escape($displayVersion))\s*$") {
    throw "The downloaded nanoctl version '$downloadVersion' does not match the requested release $displayVersion."
  }

  & $download install --yes
  if ($LASTEXITCODE -ne 0) {
    throw "nanoctl installation failed with exit code $LASTEXITCODE."
  }

  # Releases up to 3.0.1-alpha.3 install to the user's folder.
  $legacyRoot = Join-Path $env:LOCALAPPDATA "nanoctl"
  $legacyBinary = Join-Path $legacyRoot "nanoctl.exe"
  if ((Test-Path -LiteralPath $legacyBinary -PathType Leaf) -and
      (Get-FileHash -LiteralPath $legacyBinary -Algorithm SHA256).Hash -ieq $expected) {
    Set-CurrentProcessNanoctlPath -Directory $legacyRoot
  } else {
    Set-CurrentProcessNanoctlPath -Directory $installRoot
  }
} finally {
  if (Test-Path -LiteralPath $temporary) {
    Remove-Item -LiteralPath $temporary -Recurse -Force -ErrorAction SilentlyContinue
  }
  # A failed first install must not leave empty folders behind.
  foreach ($directory in @((Split-Path -Parent $temporary), $installRoot)) {
    if ((Test-Path -LiteralPath $directory) -and -not (Get-ChildItem -LiteralPath $directory -Force)) {
      Remove-Item -LiteralPath $directory -Force -ErrorAction SilentlyContinue
    }
  }
}
