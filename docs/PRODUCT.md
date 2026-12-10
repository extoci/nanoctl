# Product

nanoctl is a self-hosted native remote desktop for devices on your Tailscale
network. Windows and macOS hosts stream directly to native iOS and Desktop
(Preview) clients over UDP — no account, relay infrastructure, or browser
viewer. See [ADR 0004](adr/0004-tailnet-native.md).

## Experience

- Install Tailscale, run the host installer, and enter the printed HTTPS
  MagicDNS address in the native client.
- Direct UDP carries AV1, HEVC, or H.264 video, Opus audio, and high-frequency
  pointer/gamepad input with RTT-aware NACK packet repair and FEC.
- Reliable WebSocket handles signaling, display switching, audio output
  selection, clipboard, and controller setup.
- Only one viewer is active per host; a new viewer replaces the previous one
  and releases held input. Unexpected disconnects automatically reconnect with
  bounded backoff.
- Multi-slot gamepad forwarding supports up to four independent virtual Xbox
  360 or DualShock 4 controllers on Windows hosts with ViGEmBus.

## Boundaries

There is no hosted nanoctl account, device inventory, control plane, enrollment
service, or STUN/TURN deployment. Tailscale provides reachability, WireGuard
encryption, and identity (owner-only by default, extensible with `allow_users`,
`allow_tags`, or Tailscale capability grants).

Native HTTPS uses `tailscale cert` after HTTPS Certificates are enabled in the
Tailscale admin console. Tailnet ACLs and host firewalls must allow TCP 7337
and dynamic UDP traffic.

nanoctl does not provide file transfer, multiple simultaneous viewers,
unattended sign-in-screen access, UAC secure-desktop control, or a public
internet gateway. Hardware encoder availability and OS capture/input consent
vary by platform; see [Platforms](PLATFORMS.md).
