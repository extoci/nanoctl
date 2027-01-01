# AV2 streaming Lab for Windows

Use two Windows x64 PCs running this build. The host needs a Vulkan GPU.
The viewer decodes on the CPU. Both need the Vulkan loader because they
run the same worker. The worker is built separately from the app.

## Build the worker once

Open an x64 Developer PowerShell for Visual Studio 2022. Install the C++ build
tools, Vulkan SDK, Git, Python 3, Meson, Ninja and NASM. From the repository root
run the following on the host.

```powershell
.\labs\av2\build.ps1
python labs/av2/smoke.py av2/nanoctl-av2-v1.exe
```

The smoke test checks moving frames, a bitrate change and a fresh decoder
joining at a forced keyframe. It does not measure real-time performance.

## Try it

1. Close nanoctl. Copy the complete `av2` directory beside the host agent
   executable and beside the viewer app executable. Keep the notices inside.
2. On the host, enable **Stream AV2 with Vulkan** in Labs and restart the agent.
3. Connect from the viewer with control enabled. Under **Video format** select
   **AV2 Lab**. The stream reconnects. Look for **AV2** in stream stats.
4. Start at 720p and 30 fps. Compare the same moving scene with AV1 at the
   same bitrate. Check game fps, decode time and dropped frames.

Auto never requests AV2. Missing host support falls back during negotiation.
After an AV2 connection fails, automatic retries skip AV2. Select it manually
to try again. To remove it, switch back to AV1, disable the Lab, close both
apps and remove the two worker folders.

The encoder uses Vulkan compute and shares GPU time with the game. Shader
startup can take several seconds, including after a resize. Each frame crosses
a local pipe in system memory. This path supports 8-bit SDR only. Use trusted
hosts and viewers. The worker runs with the same permissions as nanoctl.
