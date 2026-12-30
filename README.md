# nanoctl

Native remote desktop over Tailscale. Windows and macOS hosts stream video,
audio, and input directly to native clients over UDP with AV1, HEVC, and H.264.
No nanoctl account or relay service is required. The experimental
[web viewer](docs/OPERATIONS.md#web-viewer) is available in Labs and is off by default.

If Tailscale can only reach your PC through its relay, the iPhone app looks for a
faster [direct connection](docs/OPERATIONS.md#direct-connection).

## Install on a computer

One download has everything: share this computer, and play your others. Sign your
devices into the same Tailscale network, and enable **DNS → HTTPS Certificates**
in the Tailscale admin console.

### Windows (x64)

Download `nanoctl-windows-x64.exe` from [Releases](https://github.com/extoci/nanoctl/releases/latest)
and open it. It installs nanoctl, adds it to Start and opens it.

Or run this in **PowerShell as Administrator**, under your own account:

```powershell
irm https://extoci.lol/nanoctl/install.ps1 | iex
```

### macOS (Apple Silicon)

Download `nanoctl-macos-arm64.dmg` from
[Releases](https://github.com/extoci/nanoctl/releases), open it and drag nanoctl to
Applications. nanoctl is not notarized by Apple, so the first time you open it, go to
**System Settings → Privacy & Security** and choose **Open Anyway**.

Or run this in Terminal as your normal user (not `sudo`), which skips that step and
adds the `nanoctl` command:

```sh
curl -fsSL https://extoci.lol/nanoctl/install | sh
```

Allow **Screen Recording** and **Accessibility** when macOS asks. Updates keep them.

nanoctl updates itself. `nanoctl update` does it now, `nanoctl service` manages
background startup, `nanoctl url` prints this computer's address and
`nanoctl doctor` checks that it is ready. See [Setup](docs/SETUP.md) for details.

## Install on an iPhone (iOS 17+)

Bring your own Xcode, or sideload the `.ipa` from
[Releases](https://github.com/extoci/nanoctl/releases/latest):

- **Xcode:** Install Xcode 26+ and `brew install xcodegen`, run
  `cd apps/ios && xcodegen generate`, open `Nanoctl.xcodeproj`, select your
  signing team, and run on your iPhone.
- **Sideload:** Download `nanoctl-ios.ipa` from Releases and sign it
  with your preferred tool (AltStore, SideStore, Sideloadly, etc.).

See [iPhone instructions](apps/ios/README.md) for controls, AirPlay external
display, and gamepad support.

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

Releases have one file each for Windows x64, macOS arm64 and iOS.

- [Setup](docs/SETUP.md)
- [Operations](docs/OPERATIONS.md)
- [Platforms](docs/PLATFORMS.md)
- [Security](docs/SECURITY.md)
- [Architecture](docs/ARCHITECTURE.md)
- [Protocol](docs/PROTOCOL.md)
- [Testing](docs/TESTING.md)
