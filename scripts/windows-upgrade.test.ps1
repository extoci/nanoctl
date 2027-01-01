# Installs a published release from before the Program Files move, then upgrades it with the given
# binary. Changes the real installation, so run it only on a disposable Windows machine.
param(
  [Parameter(Mandatory = $true)][string]$BinaryPath,
  [string]$FromVersion = "v3.0.1-alpha.3"
)

$ErrorActionPreference = "Stop"
if (-not $env:CI) { throw "This test replaces the installed nanoctl. Run it in CI only." }
$env:NANOCTL_AUTO_UPDATE = "off"
$new = (Resolve-Path -LiteralPath $BinaryPath).Path
$oldRoot = Join-Path $env:LOCALAPPDATA "nanoctl"
$newRoot = Join-Path $env:ProgramFiles "nanoctl"
$oldExe = Join-Path $oldRoot "nanoctl.exe"
$newExe = Join-Path $newRoot "nanoctl.exe"
$log = Join-Path $oldRoot "agent.log"
$entry = "Software\Microsoft\Windows\CurrentVersion\Uninstall\nanoctl"

function Assert($Condition, [string]$Message) {
  if (-not $Condition) { throw "FAILED: $Message" }
  Write-Host "ok: $Message"
}

function Invoke-Nanoctl([string]$Exe, [string[]]$Arguments) {
  & $Exe @Arguments | Out-Host
  $LASTEXITCODE
}

function Get-RunningAgent([string]$Exe) {
  for ($attempt = 0; $attempt -lt 150; $attempt++) {
    $found = Get-Process -Name nanoctl -ErrorAction SilentlyContinue | Where-Object { $_.Path -ieq $Exe }
    if ($found) { return $true }
    Start-Sleep -Milliseconds 200
  }
  return $false
}

function Get-UserPath {
  @([Environment]::GetEnvironmentVariable("Path", "User") -split ";" | ForEach-Object { $_.TrimEnd("\") })
}

$download = Join-Path $env:RUNNER_TEMP "nanoctl-old.exe"
$url = "https://github.com/extoci/nanoctl/releases/download/$FromVersion/nanoctl-windows-x64.exe"
Invoke-WebRequest -UseBasicParsing $url -OutFile $download
$expected = ([Text.Encoding]::ASCII.GetString((Invoke-WebRequest -UseBasicParsing "$url.sha256").Content) -split "\s+")[0]
Assert ((Get-FileHash -LiteralPath $download).Hash -ieq $expected) "downloaded $FromVersion"

try {
  Write-Host "== Old release"
  Assert ((Invoke-Nanoctl $download @("install", "--yes")) -eq 0) "installed $FromVersion"
  Assert (Get-RunningAgent $oldExe) "old agent runs from the user's folder"
  $config = ((& $oldExe paths) | Select-String "^config=(.+)$").Matches[0].Groups[1].Value.Trim()
  # Settings as a control-plane release left them, with one real choice (max_width).
  $current = Get-Content -LiteralPath $config -Raw
  Set-Content -LiteralPath $config -Encoding ascii -Value @"
device_id = "old"
control_plane_url = "https://old.example"
$current
[quality]
max_fps = 60
max_width = 1920
"@
  $configHash = (Get-FileHash -LiteralPath $config).Hash

  Write-Host "== Failed upgrade"
  # A folder in the place of the program makes the install fail after the old agent has stopped.
  New-Item -ItemType Directory -Path (Join-Path $newExe "blocker") -Force | Out-Null
  Assert ((Invoke-Nanoctl $new @("install", "--yes")) -ne 0) "blocked upgrade reports a failure"
  Assert (Test-Path -LiteralPath $oldExe -PathType Leaf) "failed upgrade keeps the old program"
  Assert (Get-RunningAgent $oldExe) "failed upgrade starts the old agent again"
  Assert ((Get-FileHash -LiteralPath $config).Hash -eq $configHash) "failed upgrade keeps the settings file"
  Remove-Item -LiteralPath $newExe -Recurse -Force

  Write-Host "== Upgrade"
  Assert ((Invoke-Nanoctl $new @("install", "--yes")) -eq 0) "upgraded"
  Assert (Get-RunningAgent $newExe) "new agent runs from Program Files"
  $task = Get-ScheduledTask -TaskName "nanoctl Agent"
  Assert ($task.Principal.RunLevel -eq "Highest") "agent runs with administrator rights"
  Assert ($task.Actions[0].Arguments.Contains($newExe)) "task starts the new program"
  Assert (-not $task.Actions[0].Arguments.Contains($oldExe)) "task does not start the old program"
  Assert (-not (Test-Path -LiteralPath $oldExe)) "old program is gone"
  Assert (-not (Test-Path -LiteralPath (Join-Path $oldRoot "run-agent.ps1"))) "old runner is gone"
  Assert (Test-Path -LiteralPath $log) "log stays in the user's folder"
  $settings = Get-Content -LiteralPath $config -Raw
  Assert ($settings -match "max_width = 1920" -and $settings -match "auto_update = false") "settings in use are kept"
  Assert ($settings -notmatch "device_id|control_plane_url|max_fps") "old settings are removed"
  $path = Get-UserPath
  Assert ($path -contains $newRoot -and $path -notcontains $oldRoot) "PATH points to Program Files only"
  Assert (Test-Path "HKLM:\$entry") "Installed Apps entry is registered for the machine"
  Assert (-not (Test-Path "HKCU:\$entry")) "old Installed Apps entry is gone"
  $write = [Security.AccessControl.FileSystemRights]"WriteData, AppendData, Delete, ChangePermissions, TakeOwnership"
  $userSids = @("S-1-5-32-545", "S-1-5-11", "S-1-1-0", [Security.Principal.WindowsIdentity]::GetCurrent().User.Value)
  foreach ($file in @($newRoot, $newExe, (Join-Path $newRoot "run-agent.ps1"))) {
    $open = (Get-Acl -LiteralPath $file).GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier]) |
      Where-Object { $_.AccessControlType -eq "Allow" -and $_.IdentityReference.Value -in $userSids -and ($_.FileSystemRights -band $write) }
    Assert (-not $open) "only administrators can change $file"
  }

  Write-Host "== Next update, stop and start"
  Assert ((Invoke-Nanoctl $new @("install", "--yes")) -eq 0) "updated again in place"
  Assert (Get-RunningAgent $newExe) "agent runs after the second update"
  Assert ((Invoke-Nanoctl $newExe @("stop")) -eq 0) "agent stops"
  Assert ((Invoke-Nanoctl $newExe @("service", "on")) -eq 0) "agent starts"

  Write-Host "== Update while an older updater keeps the log open"
  # Versions up to 3.1.0-alpha.2 pipe the installer into the host's own log. The new host must
  # start anyway, or everyone on those versions is stuck.
  $env:NANOCTL_UPDATE = "1"
  $wrapper = Join-Path $env:RUNNER_TEMP "old-updater.ps1"
  Set-Content -LiteralPath $wrapper -Value "& '$new' install --yes *>&1 | Add-Content -LiteralPath '$log' -Encoding utf8; exit `$LASTEXITCODE"
  $started = Get-Date
  & "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -File $wrapper | Out-Host
  Assert ($LASTEXITCODE -eq 0) "older updater installs this version"
  Assert (((Get-Date) - $started).TotalSeconds -lt 80) "host started without running into the timeout"
  Assert (Get-RunningAgent $newExe) "agent runs after the older updater"
  Assert ((Get-Content -LiteralPath (Join-Path $oldRoot "update.json") -Raw) -match '"done"') "installer reports that it is done"
  Remove-Item Env:NANOCTL_UPDATE

  Write-Host "== Sign-in screen Lab"
  function Get-SignInAgent {
    Get-CimInstance Win32_Process -Filter "Name = 'nanoctl.exe'" | Where-Object { $_.CommandLine -match "sign-in-agent" }
  }
  Assert ((Invoke-Nanoctl $newExe @("labs", "enable", "sign-in-screen")) -eq 0) "Lab is chosen"
  Assert ((Invoke-Nanoctl $newExe @("labs", "apply")) -eq 0) "Lab is applied"
  for ($attempt = 0; $attempt -lt 150 -and (Get-Service nanoctl-sign-in -ErrorAction SilentlyContinue).Status -ne "Running"; $attempt++) { Start-Sleep -Milliseconds 200 }
  $service = Get-CimInstance Win32_Service -Filter "Name = 'nanoctl-sign-in'"
  Assert ($service.State -eq "Running" -and $service.StartMode -eq "Auto" -and $service.StartName -eq "LocalSystem") "service runs as the system and starts with Windows"
  Start-Sleep -Seconds 2
  Assert (-not (Get-SignInAgent)) "nothing extra runs while somebody is signed in"
  # Leaves the user signed in, but puts the sign-in screen on the computer's own display.
  # CI machines would sign their user straight back in.
  $winlogon = "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon"
  Get-ItemProperty $winlogon | Select-Object AutoAdminLogon, ForceAutoLogon, AutoLogonCount | Out-Host
  Set-ItemProperty $winlogon AutoAdminLogon "0"
  Remove-ItemProperty $winlogon ForceAutoLogon -ErrorAction SilentlyContinue
  & "$env:SystemRoot\System32\qwinsta.exe" | Out-Host
  & "$env:SystemRoot\System32\tsdiscon.exe" 2>&1 | Out-Host
  Write-Host "tsdiscon: $LASTEXITCODE"
  Start-Sleep -Seconds 2
  & "$env:SystemRoot\System32\qwinsta.exe" | Out-Host
  for ($attempt = 0; $attempt -lt 150 -and -not (Get-SignInAgent); $attempt++) { Start-Sleep -Milliseconds 200 }
  $agent = Get-SignInAgent
  Assert ($agent) "agent starts at the sign-in screen"
  Assert ((Invoke-CimMethod -InputObject $agent -MethodName GetOwnerSid).Sid -eq "S-1-5-18") "it runs as the system"
  Start-Sleep -Seconds 5
  Assert ((Get-SignInAgent).ProcessId -eq $agent.ProcessId) "it keeps running"
  Assert ((Invoke-Nanoctl $new @("install", "--yes")) -eq 0) "an update works meanwhile"
  for ($attempt = 0; $attempt -lt 150 -and -not (Get-SignInAgent); $attempt++) { Start-Sleep -Milliseconds 200 }
  Assert (Get-SignInAgent) "agent is back at the sign-in screen after the update"

  Write-Host "== Uninstall"
  Assert ((Invoke-Nanoctl $newExe @("uninstall", "--yes")) -eq 0) "uninstalled"
  for ($attempt = 0; $attempt -lt 100 -and (Test-Path -LiteralPath $newRoot); $attempt++) { Start-Sleep -Milliseconds 200 }
  Assert (-not (Test-Path -LiteralPath $newRoot)) "Program Files folder is gone"
  Assert (-not (Get-ScheduledTask -TaskName "nanoctl Agent" -ErrorAction SilentlyContinue)) "task is gone"
  Assert (-not (Get-Service nanoctl-sign-in -ErrorAction SilentlyContinue)) "sign-in service is gone"
  Assert ((Get-UserPath) -notcontains $newRoot) "PATH entry is gone"
  Assert (-not (Test-Path "HKLM:\$entry")) "Installed Apps entry is gone"
  Assert (Test-Path -LiteralPath $config) "settings are kept"
} catch {
  foreach ($file in $log, (Join-Path $newRoot "sign-in.log")) {
    if (Test-Path -LiteralPath $file) { Write-Host "== $file"; Get-Content -LiteralPath $file -Tail 60 | Out-Host }
  }
  throw
}
