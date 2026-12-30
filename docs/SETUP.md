# Setup

1. [Install Tailscale](https://tailscale.com/download) on your devices, sign them
   into the same tailnet, and enable **DNS → HTTPS Certificates** in the Tailscale
   admin console.
2. Install nanoctl on your computers. The same app shares a computer and plays the
   others.
3. Open it and choose **Set up this computer**. Your other computers then list it.
   On an iPhone, enter the address from settings or `nanoctl url`.

No nanoctl account, enrollment token, or keyring unlock is needed. Installers
warn and continue if Tailscale is not running yet; the agent waits for
Tailscale and starts serving as soon as it comes up.

## Computers

### Windows (x64)

Download `nanoctl-windows-x64.exe` from [Releases](https://github.com/extoci/nanoctl/releases/latest)
and open it. Windows asks for permission once. The same download updates an
existing install. SmartScreen may warn because the file is not signed.

Or run this in **PowerShell as Administrator**, under your own account:

```powershell
irm https://extoci.lol/nanoctl/install.ps1 | iex
```

What it does:

- Installs the app and the host to `%ProgramFiles%\nanoctl`. The script checks the
  SHA-256 checksum first.
  Upgrades move older installs out of `%LOCALAPPDATA%\nanoctl` and keep your
  settings. Logs stay there.
- Adds nanoctl to Start and Windows Installed Apps, and `%ProgramFiles%\nanoctl` to
  your user `PATH`. `nanoctl open` opens the app from a terminal.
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

Open `nanoctl-macos-arm64.dmg` from
[Releases](https://github.com/extoci/nanoctl/releases) and drag nanoctl to
Applications. The first time, macOS blocks it because it is not notarized: choose
**Open Anyway** in **System Settings → Privacy & Security**.

Or run in Terminal:

```sh
curl -fsSL https://extoci.lol/nanoctl/install | sh
```

What it does:

- Verifies the SHA-256 checksum and puts `nanoctl.app` in `/Applications`, or in
  `~/Applications` if you can't change that folder.
- Links `~/.local/bin/nanoctl` to the host inside the app (adding `~/.local/bin` to
  your shell profile if needed).
- Installs and starts the per-user LaunchAgent
  (`~/Library/LaunchAgents/dev.nanoctl.agent.plist`), rolling back to the
  previous app if startup fails.
- Allow **Screen Recording** and **Accessibility** for `nanoctl` in **System
  Settings → Privacy & Security** so capture and input work. Every release is signed with
  the same certificate, so updates keep both.

Use `NANOCTL_VERSION=v3.0.0` to install a specific release. Manage the
LaunchAgent with `nanoctl service` (`status`, `on`, `off`), `nanoctl stop`, and
`nanoctl uninstall`.

### Foreground logging

A foreground `nanoctl run` prints short status lines (viewer URL, connections,
and errors). Use `nanoctl run --verbose` (or `RUST_LOG=...`) for detailed
console diagnostics, or `nanoctl run --log-file <path>` to write to a file.

## iPhone (iOS 17+)

- **Build with Xcode:** On a Mac with Xcode 26+, run `brew install xcodegen`
  and `cd apps/ios && xcodegen generate`, open `Nanoctl.xcodeproj`, select your
  Apple signing team (and a unique bundle ID if needed), and run on your iPhone.
- **Sideload `.ipa`:** Download `nanoctl-ios.ipa` from
  [Releases](https://github.com/extoci/nanoctl/releases/latest) and sign/install
  it with AltStore, SideStore, Sideloadly, or your own signing tool.
- **AltStore or SideStore:** Add one of these sources, and new versions show up there as updates.
  - Stable: `https://raw.githubusercontent.com/extoci/nanoctl/altstore/stable.json`
  - Alpha: `https://raw.githubusercontent.com/extoci/nanoctl/altstore/alpha.json`

Connect Tailscale on the iPhone to the same tailnet and enter the host's full
HTTPS MagicDNS address (`https://<host>.<tailnet>.ts.net:7337`). Do not
substitute the Tailscale IP: the TLS certificate is issued for the MagicDNS
name. See [iPhone instructions](../apps/ios/README.md).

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

- **Update:** Select **Update** in the app when it appears, or run `nanoctl update`
  as the desktop user (`nanoctl update --check`
  to check without installing, or `nanoctl update --version X.Y.Z` for a
  specific release). Updates preserve configuration, verify SHA-256 checksums,
  and roll back if the new binary fails startup health checks.
- **Uninstall:** Run `nanoctl uninstall` (add `--purge` to also delete config
  and logs, or `--yes` to skip confirmation). On Windows you can also uninstall
  from **Settings → Apps → Installed apps**.
