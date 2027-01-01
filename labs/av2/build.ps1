# Run in a VS 2022 x64 Developer PowerShell with the Vulkan SDK on PATH.
# The resulting av2 folder goes beside each nanoctl executable.
param([string]$Destination = (Join-Path $PWD 'av2'))
$ErrorActionPreference = 'Stop'
if (!$env:VULKAN_SDK) { throw 'Install the Vulkan SDK first.' }
if (Test-Path $Destination) { throw "Choose an empty destination. $Destination already exists." }
$Destination = [IO.Path]::GetFullPath($Destination)
$work = Join-Path $env:TEMP ("nanoctl-av2-" + [guid]::NewGuid())
function Invoke-Checked([string]$program) {
    & $program @args
    if ($LASTEXITCODE) { throw "$program exited with $LASTEXITCODE" }
}
function Get-PinnedSource($dir, $url, $rev) {
    Invoke-Checked git init -q $dir
    Invoke-Checked git -C $dir fetch --depth 1 $url $rev
    Invoke-Checked git -C $dir checkout --detach $rev
}
New-Item -ItemType Directory -Path $work | Out-Null
Push-Location $work
try {
    Get-PinnedSource enc https://github.com/mizuyoukanao/anygpuav1.git 8881f119610aceab9cc88e9b291684f4185c5228
    Get-PinnedSource dec https://code.videolan.org/videolan/dav2d.git 293407c3042636831bc246392bde470ed79307ce
    Invoke-Checked python enc/tools/solo_av2_tables.py --snapshot-only
    Invoke-Checked meson setup build dec --buildtype=release --default-library=static -Db_vscrt=md -Denable_tools=false -Denable_tests=false
    Invoke-Checked meson compile -C build
    $lib = Get-ChildItem build/src -Filter '*dav2d.lib' -File | Select-Object -First 1
    if (!$lib) { throw 'Missing dav2d static library' }
    Invoke-Checked cl.exe /nologo /utf-8 /std:c++17 /EHsc /O2 /MD /D_CRT_SECURE_NO_WARNINGS `
        /Ienc/src /Idec/include /Ibuild/include "/I$env:VULKAN_SDK\Include" `
        "$PSScriptRoot\worker.cpp" enc/src/solo_av2_core.cpp $lib.FullName `
        /Fe:nanoctl-av2-v1.exe /link "/LIBPATH:$env:VULKAN_SDK\Lib" vulkan-1.lib
    New-Item -ItemType Directory -Path $Destination | Out-Null
    Copy-Item nanoctl-av2-v1.exe,enc/build/solo_av2.spv,enc/build/av2_tables.bin,enc/docs/solo-av2-notices.md -Destination $Destination
    Copy-Item enc/LICENSE (Join-Path $Destination 'anygpuav1-LICENSE.txt')
    Copy-Item dec/COPYING (Join-Path $Destination 'dav2d-COPYING.txt')
} finally {
    Pop-Location
    Remove-Item -Recurse -Force -LiteralPath $work
}
