# nanoctl

Native remote desktop over Tailscale. Windows and macOS hosts stream video,
audio, and input directly to native clients over UDP with AV1, HEVC, and H.264.
No nanoctl account or relay service is required. The experimental
[web viewer](docs/OPERATIONS.md#web-viewer) is available in Labs and is off by default.

If Tailscale can only reach your PC through its relay, the experimental
`direct-connection` [Lab](docs/OPERATIONS.md#direct-connection) looks for a faster path.

## Install the host

Sign the host and client into the same Tailscale network, and enable
**DNS → HTTPS Certificates** in the Tailscale admin console.

### Windows (x64)

Run in **PowerShell as Administrator** (under your desktop user account):

```powershell
irm https://extoci.lol/nanoctl/install.ps1 | iex
```

You can also download `nanoctl-windows-x64.exe` from
[Releases](https://github.com/extoci/nanoctl/releases/latest) and right-click →
**Run as administrator**. Installation registers a hidden per-user background
task with sign-in startup and background auto-update enabled by default.

### macOS (Apple Silicon)

Run in Terminal as your normal desktop user (not `sudo`):

```sh
curl -fsSL https://extoci.lol/nanoctl/install | sh
```

Installs `~/.local/bin/nanoctl` as a per-user LaunchAgent. Allow **Screen
Recording** and **Accessibility** for `nanoctl` when macOS prompts.

Run `nanoctl url` to print the host's HTTPS MagicDNS address (port 7337) and
enter it in a native client. Use `nanoctl update` to update, `nanoctl service`
to manage background startup, and `nanoctl doctor` to check host readiness. See
[Setup](docs/SETUP.md) for configuration and firewall details.

## Get a client

### iPhone (iOS 17+)

Bring your own Xcode, or sideload the unsigned `.ipa` from
[Releases](https://github.com/extoci/nanoctl/releases/latest):

- **Xcode:** Install Xcode 26+ and `brew install xcodegen`, run
  `cd apps/ios && xcodegen generate`, open `Nanoctl.xcodeproj`, select your
  signing team, and run on your iPhone.
- **Sideload:** Download `Nanoctl-ios-unsigned.ipa` from Releases and sign it
  with your preferred tool (AltStore, SideStore, Sideloadly, etc.).

See [iPhone instructions](apps/ios/README.md) for controls, AirPlay external
display, and gamepad support.

### Desktop (Preview)

Native Rust/GPUI viewer for macOS and Windows — currently in **Preview**:

- **macOS (Apple Silicon):** Download `nanoctl-desktop-macos-arm64.zip` from
  [Releases](https://github.com/extoci/nanoctl/releases/latest) and move
  `Nanoctl.app` to `/Applications`. The app is ad-hoc signed; if Gatekeeper
  blocks launch, run `xattr -dr com.apple.quarantine /Applications/Nanoctl.app`.
- **Windows (x64):** Download and run `nanoctl-desktop-windows-x64.exe` from
  [Releases](https://github.com/extoci/nanoctl/releases/latest).

## Streaming, input, and controllers

Video, Opus audio, and high-frequency input run over direct UDP with selective
packet repair and FEC. Receiver loss and round-trip time drive bitrate and frame
rate while keeping the negotiated codec. Reliable control, clipboard, display
switching, and controller setup use an authenticated WebSocket.

Only one viewer is active at a time; a new connection replaces the previous
viewer and releases held input. The host owner has access by default;
`allow_users`, `allow_tags`, and Tailscale grants extend access or grant
view-only access. See [Security](docs/SECURITY.md).

Windows gamepad forwarding requires
[ViGEmBus](https://github.com/nefarius/ViGEmBus/releases). Pair up to four
controllers with the client device; the host exposes independent virtual Xbox
360 or DualShock 4 controllers.

## Develop

```sh
bun install --frozen-lockfile
bun run check
bun run build:agent
```

Release hosts target Windows x64 and macOS arm64.

- [Setup](docs/SETUP.md)
- [Operations](docs/OPERATIONS.md)
- [Platforms](docs/PLATFORMS.md)
- [Security](docs/SECURITY.md)
- [Architecture](docs/ARCHITECTURE.md)
- [Protocol](docs/PROTOCOL.md)
- [Testing](docs/TESTING.md)
