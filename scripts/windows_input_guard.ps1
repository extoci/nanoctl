# External owner for physical-input benchmarks. Never run this on a working desktop.
param([Parameter(Mandatory=$true)][string]$ConfigPath)
$ErrorActionPreference = 'Stop'
$config = Get-Content -Raw -Encoding UTF8 -LiteralPath $ConfigPath | ConvertFrom-Json
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class BenchmarkInputState {
    [StructLayout(LayoutKind.Sequential)] public struct Point { public int X, Y; }
    [StructLayout(LayoutKind.Sequential)] public struct Rect { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")] public static extern bool GetCursorPos(out Point point);
    [DllImport("user32.dll")] public static extern bool GetClipCursor(out Rect rect);
    [DllImport("user32.dll")] public static extern bool ClipCursor(ref Rect rect);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern short GetAsyncKeyState(int key);
    [DllImport("user32.dll")] public static extern void keybd_event(byte key, byte scan, uint flags, UIntPtr extra);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint x, uint y, uint data, UIntPtr extra);
    // CommandLineToArgvW quoting, including trailing backslashes and empty arguments.
    public static string Quote(string value) {
        var result = new System.Text.StringBuilder("\"");
        int slashes = 0;
        foreach (char c in value) {
            if (c == '\\') { slashes++; continue; }
            result.Append('\\', c == '\"' ? slashes * 2 + 1 : slashes);
            result.Append(c);
            slashes = 0;
        }
        result.Append('\\', slashes * 2);
        return result.Append('\"').ToString();
    }
}
'@
$mutex = New-Object System.Threading.Mutex($false, 'Global\Nanoctl.PhysicalInputBenchmark.v1')
$locked = $false
$captured = $false
$child = $null
$exitCode = 1
try {
    try { $locked = $mutex.WaitOne(0) } catch [System.Threading.AbandonedMutexException] { $locked = $true }
    if (-not $locked) { throw 'Another physical-input benchmark owns the desktop.' }
    # These are the only keys and buttons used by the gaming input test.
    foreach ($key in @(0x57, 0x41, 0x53, 0x44, 0x01)) {
        if (([BenchmarkInputState]::GetAsyncKeyState($key) -band 0x8000) -ne 0) {
            throw 'Release WASD and the left mouse button before running the benchmark.'
        }
    }
    $point = New-Object BenchmarkInputState+Point
    $clip = New-Object BenchmarkInputState+Rect
    if (-not [BenchmarkInputState]::GetCursorPos([ref]$point) -or
        -not [BenchmarkInputState]::GetClipCursor([ref]$clip)) { throw 'Cannot capture cursor state.' }
    $captured = $true
    $info = New-Object System.Diagnostics.ProcessStartInfo
    $info.FileName = $config.command
    $info.Arguments = (($config.args | ForEach-Object { [BenchmarkInputState]::Quote([string]$_) }) -join ' ')
    $info.WorkingDirectory = $config.cwd
    $info.UseShellExecute = $false
    $info.EnvironmentVariables['NANOCTL_INPUT_BENCH_CANCEL'] = $config.cancelPath
    $child = [System.Diagnostics.Process]::Start($info)
    $deadline = [DateTime]::UtcNow.AddMilliseconds($config.timeoutMs)
    while (-not $child.WaitForExit(100)) {
        $parent = Get-Process -Id $config.parentPid -ErrorAction SilentlyContinue
        if ([DateTime]::UtcNow -ge $deadline -or -not $parent -or (Test-Path -LiteralPath $config.cancelPath)) {
            # Rust polls this file and drops the running scenario before we force termination.
            [IO.File]::WriteAllText($config.cancelPath, 'stop')
            if (-not $child.WaitForExit(5000)) { break }
        }
    }
    if (-not $child.HasExited) { $exitCode = 124 }
    elseif (Test-Path -LiteralPath $config.cancelPath) { $exitCode = 124 }
    else { $exitCode = $child.ExitCode }
} finally {
    try {
        if ($child -and -not $child.HasExited) {
            $killer = Start-Process -FilePath taskkill.exe -ArgumentList @('/pid', $child.Id, '/t', '/f') -PassThru -NoNewWindow
            if (-not $killer.WaitForExit(5000)) { $killer.Kill(); throw 'Process tree cleanup timed out.' }
            if ($killer.ExitCode -ne 0 -and -not $child.HasExited) { throw 'Cannot stop the input process tree.' }
            if (-not $child.WaitForExit(5000)) { throw 'Input process survived cleanup.' }
        }
    } finally {
        try {

            if ($captured) {
                # Never release unrelated keys. The controlled keys were all up at acquisition.
                foreach ($key in @(0x57, 0x41, 0x53, 0x44)) {
                    [BenchmarkInputState]::keybd_event($key, 0, 2, [UIntPtr]::Zero)
                }
                [BenchmarkInputState]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
                $clipRestored = [BenchmarkInputState]::ClipCursor([ref]$clip)
                $cursorRestored = [BenchmarkInputState]::SetCursorPos($point.X, $point.Y)
                if (-not $clipRestored -or -not $cursorRestored) { throw 'Cannot restore cursor state.' }
            }
        } finally {
            if ($locked) { $mutex.ReleaseMutex() }
            $mutex.Dispose()
        }
    }
}
exit $exitCode
