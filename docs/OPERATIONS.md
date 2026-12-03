# Operations

There is no hosted nanoctl service, database, signaling queue, TURN credential or
enrollment endpoint to operate. Each host serves its own embedded viewer over Tailscale.

## Routine checks

```sh
tailscale status
nanoctl doctor
nanoctl url
nanoctl update --check
nanoctl config
```

Doctor checks config, CLI discovery, Tailscale state, addresses, MagicDNS, TLS URL,
capture, encoder and input. Missing Tailscale does not prevent installation or the
background agent waiting for it; doctor correctly reports that the host is not ready.
The URL command may fail until Tailscale is running.

Enable HTTPS in the Tailscale admin console's DNS settings. With `tls="auto"`,
`tailscale cert` issues a private native-HTTPS certificate, checked daily and renewed
within 14 days of expiry. A failed renewal retains a valid certificate. If issuance
fails and no valid certificate exists, inspect the warning, grant certificate permission
to the agent user, and fix HTTPS configuration; the agent falls back to HTTP meanwhile.

## Service and upgrades

- Linux: `systemctl --user status nanoctl.service`;
  logs: `journalctl --user -u nanoctl.service`.
- macOS: `launchctl print gui/$(id -u)/dev.nanoctl.agent`;
  registration: `~/Library/LaunchAgents/dev.nanoctl.agent.plist`.
- Windows: `nanoctl service` shows the agent, sign-in startup and background auto-update
  state; `nanoctl service on` and `nanoctl service off` change startup. The underlying
  task is `Get-ScheduledTask -TaskName "nanoctl Agent" -TaskPath "\"`;
  logs: `%LOCALAPPDATA%\nanoctl\agent.log`.

Run `nanoctl update` as the same desktop user. The command resolves the latest
release, downloads the matching release installer, and lets that installer enforce
download checksums, atomic binary activation, service registration and startup
rollback. Windows starts a small PowerShell updater that waits for the running
executable to exit before replacing it; the agent restarts automatically when
the update completes.
Use `nanoctl update --check` to check without installing, or `nanoctl update
--version X.Y.Z` to select a specific release. Unix startup validation verifies
that the same service PID survives startup. Config stays in place; v2 credentials
are removed best-effort only after success. No keyring or setup-code interaction
is required. If the installation is too old or damaged to run `nanoctl update`,
run the release installer again manually. Low-level signed-manifest commands
remain available to packaging helpers but are hidden from the user-facing CLI.

## Debugging

`nanoctl debug` prints a Markdown report to paste into an issue or coding agent: version,
OS, doctor checks, codecs, encoder backends, displays, redacted configuration, every distinct warning and error in the log with counts, and the last
400 lines of the agent log (`--lines N` to change, `--output FILE` to also save it). The agent
always keeps an info-level log, independent of console verbosity, at
`<local data dir>/nanoctl/logs/diagnostics.log` (2 MB, one rotated `.log.1`); `RUST_LOG`
changes its level. In the viewer, Details → Copy debug info copies the same host report plus
browser codec support, the last two minutes of stats and the session event timeline; it
downloads a file instead when the clipboard is unavailable. The host report requires control
permission.

## Troubleshooting

| Symptom                   | Check                                                                                                         |
| ------------------------- | ------------------------------------------------------------------------------------------------------------- |
| No URL / no listener      | Tailscale installed, running and signed in; `tailscale status --json`; agent CLI path                         |
| 403                       | Identity in response; node owner, `allow_users`, allowed source tags, capability grant; [policy](SECURITY.md) |
| WebSocket rejected        | Same-origin page; correct Host, listener scheme and port; avoid arbitrary proxies                             |
| Negotiates but no video   | Host capture permissions, available display, UDP firewall/policy and encoder diagnostic                       |
| Keyboard lock unavailable | Use native HTTPS, a supporting browser and fullscreen                                                         |
| Another viewer took over  | Expected single-session behavior; reconnect deliberately                                                      |
| Very low FPS/kbps         | Compare multiple stats samples while changing the desktop; idle capture can be sparse                         |

The stats route is the WebRTC candidate type, not proof that Tailscale itself is using
a direct path instead of DERP. Use Tailscale diagnostics for the underlying route.
Never set `NANOCTL_DEV_LOOPBACK_USER` in a deployed service. Keep loopback serving off
unless deliberately accepting the single-user `tailscale serve` trust tradeoff.
