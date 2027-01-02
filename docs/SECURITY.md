# Security

## Trust and threats

nanoctl 3 has no hosted nanoctl control plane, enrollment endpoint, device secret or
hosted signaling database. A host exposes its native-client API only on Tailscale addresses. Tailscale's identity/network infrastructure and the host OS remain trusted.
UDP over Tailscale uses WireGuard
for encryption and a session token issued over the authenticated WebSocket.
A DERP relay does not decrypt media.

When Tailscale uses a relay, the host and the iPhone, Mac or Windows app look for a
direct path and can send UDP outside Tailscale. This is on by default. To turn it off, set
`direct_connection = false` under `[features]` on the host. The host makes
two random AES-256-GCM keys for each attempt, one per direction, and sends them
over the authenticated WebSocket. Changed, repeated, and unauthenticated packets
are dropped before they reach the session, which still checks its own token. The
host opens a port on all interfaces for this path only while a session uses it.
Cloudflare, and Google as a fallback, see each device's public address.
Tailscale ACLs do not filter this traffic. Ending the session closes the path.

The optional [web viewer](PROTOCOL.md#web-viewer) uses the same host setting.
Only the host uses STUN for this path. The browser uses WebTransport with TLS 1.3
and checks the certificate hash from the authenticated WebSocket.

Threats include unauthorized tailnet users, malicious browser origins, DNS rebinding,
untrusted local users, compromised clients/hosts, and stale packets after session replacement.
A permitted control session has the interactive user's desktop privileges. On Windows
this includes administrator windows, because the background agent runs with administrator
rights. Its program and update downloads live in Program Files, where only administrators
can change them. It only starts a Tailscale CLI from Program Files, and background updates
ignore `NANOCTL_REPOSITORY`. Settings and logs stay in the user's folders, so any program
running as that user can still change who may connect. nanoctl does not isolate applications or protect an already compromised endpoint.

## Authorization

The agent obtains the connecting peer through `tailscale whois --json <ip:port>`.
Tagged callers must first match `tailnet.allow_tags`, even if they have a capability.
Then policy is:

1. Capability `extoci.lol/cap/nanoctl`: any `{"control":true}` entry grants control;
   otherwise a present capability (`[{}]` or `[{"control":false}]`) is view-only.
2. An allowed tag grants control for a tagged caller without a capability.
3. A login in `tailnet.allow_users` grants control. If that list is empty, only
   the owner of the host's Tailscale node is allowed by default.
4. Otherwise deny (403).

Network grants/ACLs must independently allow the connection. Example to merge into
your tailnet policy (replace the destination with the host's Tailscale IP):

```json
{
  "grants": [
    {
      "src": ["alice@example.com"],
      "dst": ["100.100.1.2"],
      "ip": ["tcp:7337", "udp:*"],
      "app": {
        "extoci.lol/cap/nanoctl": [{ "control": true }]
      }
    }
  ]
}
```

Use `{"control":false}` for view-only. TCP carries authenticated native-client controls; UDP allows dynamic native media ports. Add allowed source tags to the host config when
using tagged controller nodes. Capabilities come from whois, not browser headers.

## HTTPS and WebSocket boundary

Enable HTTPS certificates in the Tailscale admin console. Default `tls="auto"` uses
`tailscale cert`, owner-only certificate/key storage, daily renewal checks and renewal
within 14 days of expiry. Failed renewal retains an existing valid cert; without one
the agent warns and falls back to HTTP. HTTP is still WireGuard-encrypted on the
tailnet but does not provide a normal browser secure context.

Host must identify this node (tailnet IP, MagicDNS FQDN or host name). WebSocket
Origin must match that Host and actual HTTP/HTTPS listener scheme. The viewer uses
the authenticated native API. The host retains no-store API responses, nosniff,
anti-framing headers, and strict Host/Origin checks.

## Loopback is not an identity boundary

`serve_loopback=false` by default. **Only enable it on single-user machines fronted
by tailscale serve.** Local OS users can forge `Tailscale-User-Login`; Host/Origin
checks do not stop a malicious local process. Opt-in serve traffic accepts HTTP or
HTTPS Origin for the same Host without trusting X-Forwarded-Proto.

`NANOCTL_DEV_LOOPBACK_USER` skips the login for local connections, including loopback
UDP. Only debug builds read it. Releases ignore it.

Installers keep the settings in use and remove ignored keys; deletion of old platform
keyring credentials is best-effort, not remote revocation. Keep OS and Tailscale
patches current and restrict who can change the binary, config and service.
