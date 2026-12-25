# Architecture

A native client connects to the host API over tailnet HTTPS and WebSocket on
port 7337. The authenticated WebSocket creates a UDP session and returns its
address, port, codec, and session token. Media and frequent input reports use
UDP inside Tailscale. Reliable controls use the WebSocket.

## Host

- `server.rs` checks Tailscale identity, Host, and Origin, enforces one active
  viewer, and supervises session replacement and teardown.
- `udp_transport.rs` owns the UDP socket, session token, receiver feedback,
  bounded video repair cache, paced retransmission, and reliable controls.
- `session_input.rs` owns the reliable input queue, pointer coalescing, queued
  gamepad transitions, independent motion lanes, and OS input workers.
- `media.rs` owns capture, hardware/software encoding, the bounded encoded-frame
  slot, reference-chain recovery, rate adaptation, and UDP video delivery.
- `audio.rs` captures host output and sends sequenced Opus packets over UDP.
- `adaptive.rs` adjusts bitrate, frame rate, and resolution from fresh receiver
  evidence and measured egress, including retransmissions. Clean feedback lets
  the stream recover toward the configured ceiling.

The optional [web viewer](PROTOCOL.md#web-viewer-prototype) uses WebTransport
to reach the same UDP session. The host does not create WebRTC peers. Input remains gated
by host configuration, platform capability, and the authenticated viewer's
control permission. Teardown releases held input and disconnects virtual pads.

## iPhone

`Session.swift` owns the authenticated WebSocket, direct UDP session, reliable
controls, and reconnect state. `UdpTransport.swift` handles datagrams and RTT.
The video receiver reassembles access units and requests missing fragments.
VideoToolbox decodes frames into a latest-frame mailbox; `Video.swift` renders
them with Metal. Opus audio has its own bounded reorder and playout path.

Packet loss keeps the selected codec and transport. Decoder faults request
replacement keyframes and get a recovery window before another supported UDP
codec is tried. An unexplained stall retries the same codec once. Healthy
output restores that retry allowance. A failed transport reconnects over UDP;
exhausted video recovery reports an error instead of changing to RTP.

## Shared protocol

`packages/protocol` retains native host discovery, UDP bootstrap message
validation, input types, and extended-gamepad golden vectors used by the Rust
and Swift tests. The old browser app, SDP/ICE signaling, and WebRTC dependencies
have been removed.
