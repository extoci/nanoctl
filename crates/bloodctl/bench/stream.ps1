# Streams both test scenes from a host process to a viewer process on this
# computer, with and without packet loss, and prints the viewer's report.
# Usage: pwsh bench/stream.ps1 PROGRAM [SECONDS]
param([Parameter(Mandatory)][string]$Program, [int]$Seconds = 10)
$ErrorActionPreference = 'Stop'
$program = (Resolve-Path $Program).Path
$log = New-TemporaryFile
$failed = $false
try {
    foreach ($scene in 'gaming', 'scrolling') {
        foreach ($loss in 0, 5) {
            $options = '--config', "$log.toml", 'host', '--test-scene', $scene, '--test-token', '77', '--port', '7400'
            $server = Start-Process $program -ArgumentList $options -PassThru -NoNewWindow -RedirectStandardError $log
            try {
                Start-Sleep -Milliseconds 500
                Write-Output "== $scene, $loss% loss"
                $report = & $program view self --test-seconds $Seconds --test-loss $loss --test-token 77 --port 7400
                Write-Output $report
                # Half of 60 fps, because CI machines encode and decode without a GPU.
                if ($LASTEXITCODE -ne 0 -or $report -notmatch 'frames=(\d+)' -or [int]$Matches[1] -lt 30 * $Seconds) { $failed = $true }
                # The host prints its encode times and exits after the viewer.
                $null = $server.WaitForExit(3000)
            } finally {
                Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue
                $server.WaitForExit()
            }
            Get-Content $log
        }
    }
} finally {
    Remove-Item $log -Force
}
if ($failed) { throw 'a stream failed or was too slow' }
