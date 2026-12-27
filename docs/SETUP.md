# Setup

1. [Install Tailscale](https://tailscale.com/download) on the host and client
   device, sign into the same tailnet, and enable **DNS → HTTPS Certificates**
   in the Tailscale admin console.
2. Install the host agent under your interactive desktop user account (on
   Windows, open PowerShell as Administrator so Windows Task Scheduler allows
   registering the sign-in task; on macOS, run as your normal user without
   `sudo`).
3. Run `nanoctl url` and enter the printed HTTPS MagicDNS address in the native
   iPhone or Desktop (Preview) client.

No nanoctl account, enrollment token, or keyring unlock is needed. Installers
warn and continue if Tailscale is not running yet; the agent waits for
Tailscale and starts serving as soon as it comes up.

## Host installation

### Windows (x64)

Run in **PowerShell as Administrator** (under your desktop user account):

```powershell
irm https://extoci.lol/nanoctl/install.ps1 | iex
```

Or download `nanoctl-windows-x64.exe` from
[Releases](https://github.com/extoci/nanoctl/releases/latest) and right-click →
**Run as administrator** for a one-prompt guided install.

What it does:

- Verifies the SHA-256 checksum and installs to `%ProgramFiles%\nanoctl`.
  Upgrades move older installs out of `%LOCALAPPDATA%\nanoctl` and keep your
  settings. Logs stay there.
- Adds `%ProgramFiles%\nanoctl` to your user `PATH` and registers nanoctl in
  Windows Installed Apps.
- Registers a hidden per-user Scheduled Task (`nanoctl Agent`) with sign-in
  startup **on** and background auto-update **on** by default, and starts the
  agent immediately.

Override defaults during automated installs with `NANOCTL_SERVICE=off`,
`NANOCTL_AUTO_UPDATE=off`, or `NANOCTL_VERSION=3.0.0`. Change them any time
afterward:

```powershell
nanoctl service                       # show running, sign-in, and auto-update status
nanoctl service on --auto-update      # enable sign-in startup + auto-update and start now
nanoctl service on --no-auto-update   # enable sign-in startup without auto-update
nanoctl service off                   # disable sign-in startup and stop the agent
nanoctl stop                          # stop the running agent without changing sign-in startup
nanoctl run                           # run in the foreground (or print URL if already running)
```

### macOS (Apple Silicon)

Run in Terminal:

```sh
curl -fsSL https://extoci.lol/nanoctl/install | sh
```

What it does:

- Verifies the SHA-256 checksum and installs `~/.local/bin/nanoctl` (adding
  `~/.local/bin` to your shell profile if needed).
- Installs and starts the per-user LaunchAgent
  (`~/Library/LaunchAgents/dev.nanoctl.agent.plist`), rolling back to the
  previous binary if startup fails.
- Allow **Screen Recording** and **Accessibility** for `nanoctl` in **System
  Settings → Privacy & Security** so capture and input work.

Use `NANOCTL_VERSION=v3.0.0` to install a specific release. Manage the
LaunchAgent with `nanoctl service` (`status`, `on`, `off`), `nanoctl stop`, and
`nanoctl uninstall`.

### Foreground logging

A foreground `nanoctl run` prints short status lines (viewer URL, connections,
and errors). Use `nanoctl run --verbose` (or `RUST_LOG=...`) for detailed
console diagnostics, or `nanoctl run --log-file <path>` to write to a file.

## Client setup

### iPhone (iOS 17+)

- **Build with Xcode:** On a Mac with Xcode 26+, run `brew install xcodegen`
  and `cd apps/ios && xcodegen generate`, open `Nanoctl.xcodeproj`, select your
  Apple signing team (and a unique bundle ID if needed), and run on your iPhone.
- **Sideload `.ipa`:** Download `Nanoctl-ios-unsigned.ipa` from
  [Releases](https://github.com/extoci/nanoctl/releases/latest) and sign/install
  it with AltStore, SideStore, Sideloadly, or your own signing tool.

Connect Tailscale on the iPhone to the same tailnet and enter the host's full
HTTPS MagicDNS address (`https://<host>.<tailnet>.ts.net:7337`). Do not
substitute the Tailscale IP: the TLS certificate is issued for the MagicDNS
name. See [iPhone instructions](../apps/ios/README.md).

### Desktop (Preview)

- **macOS (Apple Silicon):** Download `nanoctl-desktop-macos-arm64.zip` from
  [Releases](https://github.com/extoci/nanoctl/releases/latest), unzip, and
  copy `Nanoctl.app` to `/Applications`. Because the bundle is ad-hoc signed,
  clear quarantine on first launch if macOS blocks it:
  `xattr -dr com.apple.quarantine /Applications/Nanoctl.app`.
- **Windows (x64):** Download and launch `nanoctl-desktop-windows-x64.exe` from
  [Releases](https://github.com/extoci/nanoctl/releases/latest).

## HTTPS

Default `tailnet.tls = "auto"` runs `tailscale cert` for the host's MagicDNS
FQDN and renews automatically within 14 days of expiry. Grant the desktop user
certificate-issuance permission if `tailscaled` requires it.

If certificate issuance fails and no valid certificate exists, the agent warns
and falls back to `http://` (still WireGuard-encrypted over Tailscale), but
native remote clients require valid HTTPS. Run `nanoctl doctor` to see why
issuance failed and `nanoctl url` for the active address.

## Configuration and access

No config file is needed for defaults. Run `nanoctl config` to print the
effective redacted configuration. Optional `config.toml` example:

```toml
[tailnet]
port = 7337
tls = "auto"
allow_users = ["alice@example.com"]
allow_tags = []
# Only enable on single-user machines when fronted by tailscale serve.
serve_loopback = false
discover_peers = true # Probe online tailnet peers for the client host picker
# tailscale_cli = "/custom/path/to/tailscale"

[features]
remote_input = true
clipboard = true
system_audio = true
# Look for a faster path when Tailscale uses a relay. Asks Cloudflare or Google
# for this host's public address. See Operations.
direct_connection = true
```

An empty `allow_users` authorizes the host node's owner by default; a nonempty
list replaces that default. Tailscale grants can authorize control or view-only
access through `extoci.lol/cap/nanoctl`; tagged callers also require
`allow_tags`. See [Security](SECURITY.md#authorization).

Allow TCP 7337 and dynamic UDP traffic through tailnet ACLs and host firewalls.
Restart the agent (`nanoctl stop` then `nanoctl service on`, or restart
`nanoctl run`) after editing `config.toml`.

Updates remove settings that nanoctl ignores from `config.toml` and list them.
Run `nanoctl config --clean` to do this yourself.

Clipboard and system audio default to enabled. Clipboard is restricted to
controlling viewers; system audio is available to view-only viewers too. Windows
captures the default output device via WASAPI loopback.

Native HTTPS does not require `tailscale serve`. Never expose the listener
through a public reverse proxy or Tailscale Funnel.

## Updating and uninstalling

- **Update:** Run `nanoctl update` as the desktop user (`nanoctl update --check`
  to check without installing, or `nanoctl update --version X.Y.Z` for a
  specific release). Updates preserve configuration, verify SHA-256 checksums,
  and roll back if the new binary fails startup health checks.
- **Uninstall:** Run `nanoctl uninstall` (add `--purge` to also delete config
  and logs, or `--yes` to skip confirmation). On Windows you can also uninstall
  from **Settings → Apps → Installed apps**.
