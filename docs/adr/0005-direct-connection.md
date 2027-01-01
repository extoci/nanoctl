# ADR 0005: Direct connection

## Status

Accepted. On by default. `features.direct_connection = false` turns it off.
It began as the `direct-connection` Lab. Amends ADR 0004, which used no STUN and
left Tailscale ACLs as the only access policy for media.

## Problem

Tailscale falls back to a DERP relay when it cannot open a direct path. DERP
runs over TCP, so one lost packet delays everything behind it. On a 5G phone
this gave a round trip of about 160 ms with spikes above 700 ms. Tailscale does
not search for the port when a mobile network picks a new one per destination
and the other end only accepts ports it has contacted.

## Decision

The host and its viewers (iPhone, Mac and Windows) look for their own path when
Tailscale uses a relay. They keep the session on Tailscale until that path works and is faster.

- The authenticated WebSocket carries addresses and one-time keys.
- Each device asks a public STUN server for its address. Cloudflare is first.
  Google is asked when Cloudflare does not answer, or on a second attempt.
- The host sends to the viewer's reported ports, then nearby ones, closest first.
  It sends at most 600 ports per address, twice, at one packet per millisecond.
  It does not search when its own network changes ports.
- The tunnel encrypts with AES-256-GCM and rejects repeated packets.
- The tunnel carries unchanged session datagrams. The host session sees a normal
  viewer roam, so capture, encoding, pacing, and repair do not change.

## Consequences

- When Tailscale uses a relay, Cloudflare and possibly Google see each device's
  public address. They do not see video, input, keys, or the other device.
- Tailscale is still required for identity, control, and fallback.
- Tailscale ACLs for `udp:*` do not apply to this path. Access still requires
  an authorized WebSocket session, and ends with it.
- Networks that pick random ports still use the relay. IPv6 is not tried yet.
- The Mac and Windows app compiles the host's packet code (`direct_wire.rs`). The
  iPhone app has its own copy, checked against the same bytes.
