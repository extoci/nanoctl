# nanoctl

Native remote desktop over Tailscale. Windows and macOS hosts stream video,
audio, and input directly to native clients over UDP. The iPhone app uses
VideoToolbox and Metal for AV1, HEVC, and H.264 playback.

## Install the host

Sign the host and client into the same Tailscale network. Enable HTTPS
certificates in the Tailscale admin console. The agent obtains and renews its
certificate with `tailscale cert`.

On Windows, run:

```powershell
irm https://github.com/extoci/nanoctl/releases/latest/download/install.ps1 | iex
```

For macOS, use the installer from the selected release. Installers verify
checksums, preserve configuration, and restore the previous binary if startup
fails. Prerelease installations can select a version with `NANOCTL_VERSION`.

Run `nanoctl url` to print the host address. Enter that HTTPS MagicDNS address
in the native client. The host exposes an API on port 7337; it does not serve a
browser viewer. Run `nanoctl update` to install newer verified releases. See
[setup](docs/SETUP.md) and [iPhone build instructions](apps/ios/README.md).

## Streaming and input

Video uses direct UDP with selective packet repair. Receiver loss and round-trip
time control bitrate and frame rate. The bitrate can rise again when the link
recovers. Congestion does not change the codec. Reliable control, clipboard,
and controller setup use the authenticated WebSocket.

Only one viewer is active at a time. A new connection replaces the previous
viewer and releases its held input. The host owner has access by default;
allowed users, tags, and Tailscale grants can extend access or allow viewing only.
See [security](docs/SECURITY.md) for policy and network rules.

Windows gamepad forwarding supports native PlayStation 5 DualSense controllers
(adaptive triggers, 2-finger touchpad, gyro/accel, RGB lightbar, speaker, and
4-channel HD haptics) via the Microsoft WHLK-signed
[usbip-win2](https://github.com/vadimgrn/usbip-win2/releases) driver
(`packaging/windows/install-dualsense-driver.ps1`), with automatic fallback to
[ViGEmBus](https://github.com/nefarius/ViGEmBus/releases) for Xbox 360 and
DualShock 4 controllers. Pair the controller with the client device. The host
supports up to four virtual controllers. Run `nanoctl doctor` to inspect driver
readiness; input permission and host driver readiness are separate from the
client detecting a paired controller.

## Develop

```sh
bun install --frozen-lockfile
bun run check
bun run build:agent
```

Cargo builds the host directly. It does not need browser assets or a WebRTC SDK.
Release hosts target Windows x64 and macOS arm64.

- [Architecture](docs/ARCHITECTURE.md)
- [Protocol](docs/PROTOCOL.md)
- [Testing](docs/TESTING.md)
- [Security](docs/SECURITY.md)
