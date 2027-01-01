# Platforms

Hosts require an interactive desktop user session, Tailscale running and signed
in, and network/firewall policy allowing the agent's TCP port (7337 by default)
plus direct UDP media traffic. No enrollment or keyring credential is needed.
The agent locates the Tailscale CLI on `PATH`, at the standard macOS app path,
or in Windows Program Files (override with `tailnet.tailscale_cli`). When
nanoctl runs as administrator on Windows, it only starts a Tailscale CLI from
Program Files.

## Windows (x64)

Targets Windows 10 1903+ and Windows 11. The installer places `nanoctl.exe`
and the app window under `%ProgramFiles%\nanoctl`, adds them to user `PATH`, registers Installed
Apps uninstall metadata, and creates a hidden interactive-user Scheduled Task
(`nanoctl Agent`). The task runs with administrator rights, so clicks and
typing also work in administrator windows. If you start `nanoctl run`
yourself, use an administrator terminal to get the same result. Logs are
owner-protected. PID/version/token ready markers and startup stability checks
gate transactional updates.

DXGI Desktop Duplication / Windows.Graphics.Capture supplies frames, hardware
NVENC or Media Foundation encodes video (with OpenH264 software fallback),
WASAPI loopback captures system audio, and [ViGEmBus](https://github.com/nefarius/ViGEmBus/releases)
provides virtual Xbox 360 and DualShock 4 gamepads. Windows still blocks
remote control of the lock screen and of UAC prompts on the secure desktop.
The sign-in screen after a restart has [a Lab](OPERATIONS.md#sign-in-screen-windows-experimental).

## macOS (Apple Silicon)

Targets macOS 14+ on Apple Silicon. A per-user LaunchAgent keeps capture and
input inside the logged-in GUI session. Grant **Screen Recording** and
**Accessibility** to nanoctl in **System Settings → Privacy &
Security**; macOS does not allow installers to grant these silently. The
Tailscale CLI is discovered automatically at
`/Applications/Tailscale.app/Contents/MacOS/Tailscale`.

macOS 15+ uses low-queue-depth ScreenCaptureKit (including cursor), falling
back to AVCapture on macOS 14 or startup failure. VideoToolbox provides
real-time hardware encoding.

## Encoder selection

`quality.encoder = "auto"` (default) tries the native hardware encoder first
and falls back to OpenH264 if hardware is unavailable or fails during encoding
or reconfiguration. After a fallback, the replacement starts with a fresh
keyframe and stays active for that session. Set `"hardware"` to fail instead of
using software encoding, or `"software"` to skip hardware. `nanoctl doctor`
reports the probed backend.

## Codec selection

`quality.codec = "auto"` (default) negotiates the most efficient codec both the
host encoder and native client hardware decoder support: AV1, then HEVC, then
H.264. Clients can override the preferred codec per host in stream settings.
Setting `"av1"`, `"hevc"`, or `"h264"` in host config pins the host preference.
H.264 is always available through software fallback.

At startup the agent probes each advanced codec and only advertises codecs that
opened cleanly (`capabilities.codecs`). If an AV1/HEVC encoder later fails, it
is withdrawn for the rest of the process and subsequent sessions negotiate
H.264.

| Codec | Windows                                                       | macOS                  |
| ----- | ------------------------------------------------------------- | ---------------------- |
| AV1   | NVENC / Media Foundation hardware MFT (RTX 40, Arc, RX 7000+) | —                      |
| HEVC  | NVENC / Media Foundation hardware MFT                         | VideoToolbox           |
| H.264 | NVENC, Media Foundation, OpenH264                             | VideoToolbox, OpenH264 |

## Frame rate and bitrate

`[quality] max_fps` (24–240; default `0` follows the primary display's refresh
rate, or 60 when unknown) and `max_bitrate_kbps` set the host ceilings. The
adaptive rate controller stays below both, ramping bitrate with link headroom
and lowering frame rate only under severe congestion.

Clients can send live frame-rate and bitrate caps on the control channel
without reconnecting (clamped to host ceilings). macOS capture follows the
display refresh rate up to 240 Hz.

## Native clients and HTTPS

Native clients (iOS 17+, Mac and Windows) require valid HTTPS certificates
issued via `tailscale cert` for the host's MagicDNS hostname. See
[Setup](SETUP.md), [Security](SECURITY.md), and [Testing](TESTING.md).
