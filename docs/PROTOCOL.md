# Protocol

All requests go to the host agent, normally over tailnet HTTPS on port 7337.
Every request and WebSocket upgrade is authorized through Tailscale whois.
There are no bearer credentials, enrollment, polling or hosted signaling.
Types and validators live in `packages/protocol`.

## HTTP

- `GET /` and hashed static assets: embedded viewer, CSP and anti-framing headers.
- `GET /v1/info`: no-store JSON:

  ```json
  {
    "hostName": "desktop",
    "platform": "linux",
    "version": "3.0.0-alpha.38",
    "displays": [
      {
        "id": "59",
        "name": "Display",
        "width": 1920,
        "height": 1080,
        "scaleFactor": 1,
        "primary": true
      }
    ],
    "remoteInput": true,
    "capabilities": {
      "protocolVersion": 2,
      "platform": "linux",
      "architecture": "x64",
      "codecs": ["av1", "hevc", "h264"],
      "encoderBackends": ["software-openh264"],
      "ready": true,
      "readiness": "ready",
      "input": true,
      "remoteInput": true,
      "binaryInput": true,
      "clipboard": true,
      "systemAudio": true,
      "displays": []
    },
    "viewer": {
      "identity": {
        "login": "owner@example.com",
        "displayName": "Owner",
        "tags": []
      },
      "mayControl": true
    }
  }
  ```

  Actual `capabilities.displays` repeats the enumerated display list.
  `remoteInput` reflects config, viewer policy and platform availability.

- Unauthorized requests return 403 with an explanation including the identity seen.

## WebSocket

Upgrade `GET /v1/connect` using `wss:` for HTTPS, otherwise `ws:`, with matching Host
and Origin. Each message/frame is capped at 64 KiB. One socket is one session.

Server hello has shape `{type:"hello", sessionId:string, host:HostInfo}`, where
`host` is the complete info **object**, not a serialized string.
Both directions exchange an object-valued v2 envelope:

```json
{
  "type": "signal",
  "envelope": {
    "version": 2,
    "sessionId": "<hello sessionId>",
    "controllerEpoch": "<browser epoch>",
    "hostEpoch": "",
    "generation": 0,
    "sequence": 1,
    "sender": "controller",
    "sentAt": 1700000000000,
    "payload": { "type": "offer", "sdp": "..." }
  }
}
```

The first browser signal must be an offer. Preserve the controller epoch and increase
sequence numbers; host replies use their own nonempty host epoch and `sender:"host"`.
Ignore stale session/epoch/generation traffic. ICE restart stays within the live
lifecycle; socket reconnect creates a new session.

Payloads: `offer` / `answer` with `sdp`; `ice-candidate` with `candidate`,
`sdpMid`, `sdpMLineIndex`, `usernameFragment`; `ice-complete`; `end` with `reason`.
Terminal socket messages are `{"type":"end","reason":"replaced"}` (or another reason).
A newer authorized socket replaces the active session. Socket closure ends the session.

## Media and input

WebRTC uses empty ICE servers, tailnet host candidates, AV1, HEVC or H.264 RTP (the
host answers with the first offered codec in `capabilities.codecs`), DTLS-SRTP video and
SCTP data channels. No application-level TURN/STUN is used; Tailscale may relay its
underlying encrypted transport through DERP. Reliable control carries discrete commands;
the lossy pointer lane avoids accumulating stale motion. View-only sessions never enable
host input or clipboard access. System audio is available to view-only sessions too.

A `quality` control message may include optional positive `maxWidth`/`maxHeight`
physical-pixel caps in addition to rate caps. They describe the viewer's rendered video
viewport. Hosts clamp them to configured encode dimensions, fit the source aspect ratio
inside them, scale the bitrate ceiling by the measured 0.8 power of the viewport/source pixel
ratio, and force a keyframe when they change. Omitted dimensions preserve the configured
encode size, so older iOS and web viewers remain compatible.

### Direct UDP for native viewers

A media-capable host advertises `hello.host.udpTransport: true`. Native viewers
can send `{"type":"udp-start","codecs":["hevc","h264"],"audio":true}` on the
same authenticated WebSocket. The codec list must contain a codec that both
endpoints support. The host replies with `udp-ready`, containing `address`,
`port`, a 16-digit hexadecimal `token`, `codec`, `audio`, `mtu: 1160`, and
`videoRepair: true` when selective retransmission is supported.
`address` is the actual bound Tailscale IPv4 address, or IPv4 loopback in explicit
development mode. The agent refuses a wildcard bind. Using the advertised
address avoids a DNS choice of IPv6 for an IPv4-only socket.

Each UDP datagram starts with a ten-byte header: version `1` in the top two bits
of byte zero, packet kind in its lower six bits, a flags byte, and a little-endian
u64 session token. Kinds are `0x01` Hello, `0x02` HelloAck, `0x03` Ping, `0x04`
Pong, `0x10` Video, `0x11` Audio, `0x20` Input, `0x21` KeyframeReq, and `0x22`
LinkStats. Kind `0x24` is VideoRepair when advertised. A valid token is required. Production peers must use a Tailscale
address. The token is sent over the authenticated WebSocket. Tailscale supplies
the encryption and network access rules for these datagrams.

The viewer repeats Hello until HelloAck arrives and sends a Ping each second.
Pong echoes the Ping's eight-byte timestamp for RTT measurement. A failed UDP
connection causes iOS to reconnect through WebRTC H.264. Packet loss does not change the UDP
codec or transport. Persistent decoder faults first get an eight-second
keyframe recovery window with no decoded output, then try another supported
UDP codec before WebRTC. An eight-second media stall without evidence of codec
failure retries the same UDP codec once before WebRTC. A codec is never changed
to reduce bandwidth.
A session uses either UDP or WebRTC. WebSocket closure ends the session and
releases input.

Video payloads use the data-channel frame header below. Both keyframes and
deltas use chunks of at most 1160 payload bytes. Including the largest frame
header, UDP transport header, UDP header, and IPv4 header costs at most 1215
bytes, below the Tailscale MTU. With `videoRepair`, the viewer requests missing
chunks with a little-endian u32 frame sequence followed by up to 256 u16 part
indices. A request containing only a sequence asks for the first 256 chunks of
a wholly missing frame; later requests identify the remaining parts. The host
retains at most 64 frames and 16 MiB for 1.5 seconds, bounds and paces repairs on
a separate worker, and includes repair traffic in measured egress. The viewer
retries gaps before requesting a replacement keyframe. UDP loss feedback drives
bitrate adaptation without reconnecting through the SCTP loss fallback. Decoder
and transport failure watchdogs remain active. Older UDP hosts use replacement
keyframes without selective retransmission.

Audio payloads contain little-endian u32 sequence and 48 kHz timestamp fields,
then one raw 20 ms stereo Opus packet. Sequence numbers remain monotonic within
the session, including output-device changes. iOS waits 40 ms for reordering,
bounds queued audio, discards stale and duplicate packets, and inserts silence
for missing packets. A long gap resets playout and decoder state.

LinkStats contains little-endian u32 received-frame and lost-frame counts, then
u16 RTT milliseconds. These are one-second observation windows. Each report
supplies fresh direct-video feedback to the existing rate controller. Measured
congestion can reduce the rate. Clean active reports allow upward probes back
to the configured ceiling. Empty idle windows do not count as frame-loss evidence.

Pointer motion and repeatable gamepad state use UDP Input packets with wire v3
payloads. Discrete input, display selection, audio enablement, and quality limits
use `{"type":"udp-control","base64":"..."}` on the WebSocket. Clipboard text
uses the plain `{"type":"clipboard","text":"..."}` message in both directions
to preserve the existing 64 KiB limit without base64 expansion. Host gamepad
feedback uses reliable WebSocket `udp-feedback` messages with a base64 wire v3
payload, so rumble stops and sensor settings cannot disappear with a lost UDP
packet. View-only sessions cannot inject input or access either clipboard direction.

### Video over data channel

A viewer may also create `nanoctl.video.v1` (unordered, `maxPacketLifeTime: 80`) and
`nanoctl.video-idr.v1` (reliable, ordered) to receive compressed access units directly,
bypassing the RTP jitter buffer. H.264 and HEVC payloads use Annex-B; AV1 payloads use
low-overhead OBU temporal units (the formats WebCodecs consumes). Each message is
`[u32 seq][u8 flags][optional u16 part][optional u16 parts][optional u64 sent_ms][payload chunk]`
with all integers little-endian. Flags bit0 marks a keyframe, bit1 marks fragmentation (the
part fields are present), bit2 marks a sender timestamp, and bit3 marks an idle heartbeat.
Unfragmented delta frames normally cost only five header bytes; keyframes and every sixteenth
delta carry `sent_ms` for transit telemetry. `parts` splits large access units into ~48 KiB chunks.
A heartbeat is exactly the five-byte header: its sequence field is the host's next live
sequence watermark rather than a frame sequence, so it does not advance the expected sequence.
While the desktop is unchanged the agent sends these heartbeats instead of re-encoding and
transmitting identical frames; if the watermark is ahead of the decoder, the final delta before
the idle period was lost.
Deltas ride the unordered bounded-retransmit channel and keyframes the reliable one. A sequence gap breaks
the reference chain: the viewer drops post-gap deltas and sends the text `KF` on the
video channel until a keyframe arrives. While `nanoctl.video.v1` is open the agent
suppresses delta-frame writes on the RTP track automatically — a viewer decoding the
data channel drops the RTP copy, so those samples are duplicate bandwidth. Keyframes
still go to RTP, which keeps RTCP round-trip and loss reports meaningful for adaptive
bitrate. When the video channel closes, the agent resumes full RTP delivery and forces
a keyframe so the resumed track's reference chain is fresh.

### System audio

When `capabilities.systemAudio` is true, the viewer offers an additional recvonly audio
transceiver. The agent sends a separate Opus RTP track: 48 kHz stereo, 20 ms frames,
restricted-lowdelay encoding, fmtp `minptime=10;useinbandfec=1;stereo=1`.
The Opus target stays at 128 kbps with comfortable network headroom and steps down to
96/64/48 kbps when the video rate controller proves the link is constrained, so scarce capacity is
spent on video first; bitrate changes are in-band and need no decoder reset. RTCP is
drained independently, and bounded audio queues drop stale work rather than
blocking video. Capture starts after the peer connects and stops with the session.

`features.system_audio` defaults to true. Configuration files saved by control-plane releases
(they contain `control_plane_url`) pinned it to false; that saved value is treated as unset.
Linux requires `parec` and a reachable
PulseAudio/PipeWire-pulse server; capture reads `@DEFAULT_MONITOR@`, not the microphone.
Windows uses WASAPI output-device loopback. macOS system audio is unsupported and
advertised false. Opus is bundled statically, so no runtime libopus installation is needed.
The browser starts muted; **Tap for sound** or **Enable sound** opts in for the session, and
**Mute sound** disables playback again. If the browser blocks playback, **Tap to resume sound**
retries it with a gesture. Audio is host-to-viewer
only and does not require permission to control the host.

### Clipboard

Text clipboard sync uses a viewer-created reliable ordered SCTP channel labeled
`nanoctl.clipboard.v1`. Both directions carry JSON `{"type":"clipboard","text":"..."}`.
The serialized UTF-8 message must be smaller than 64 KiB. Invalid, binary, non-string
text and oversized messages are ignored; oversized host clipboard text is logged and skipped.
Sync requires `features.clipboard` (default true), a media build with an available OS
clipboard backend, and permission to control the host. View-only sessions get neither direction.
The agent keeps its clipboard owner thread alive and polls every 350 ms. Viewer-originated
text is not echoed back. The browser writes host text when focused, retaining only the latest
pending text otherwise. It reads local text on paste and focus/visibility regain, suppressing
echoes. Clipboard permissions and a secure browser context are required; denied browser APIs
are silently ignored. A remote paste shortcut sends local clipboard text before its key event.

### Compact input

Input uses compact binary wire v3 when `capabilities.binaryInput` is true. SCTP datagrams already preserve message boundaries, so byte zero is the kind; there is no magic or version framing. Integers are little-endian except wheel deltas, which use the exact significant big-endian bytes of each IEEE-754 f64 with trailing zero bytes omitted; a packed nibble byte stores the two 0–8 byte lengths. Malformed binary messages are invalid input.

Kinds: `1` pointer motion with normalized unsigned u16 `x`/`y` (5 bytes); `2` full gamepad snapshot — u8 sequence, 4-bit slot mask, then 13 bytes per masked slot in ascending order: u16 buttons, u8 triggers, four i16 axes, and DualShock flags (bit 0 present, bits 1/2/3 left-trigger/right-trigger/touchpad); `3` pointer button down/up (6 bytes); `4` wheel input with exact compact f64 deltas (6–22 bytes); `5` keyboard input — flags byte (bit0 up, bit1 repeat, bit2 named-key form), followed by either a named-key id or the UTF-8 `key` bytes; `6` text input with a u16 byte length; `7` release-all (1 byte); `8` optional keepalive probe (1 byte — current clients do not send periodic application probes because SCTP and media traffic already keep the association alive); `9` audio enablement (2 bytes); `10` display selection with a u8 identifier length. Kind `11` is a one-byte gamepad heartbeat: it proves the viewer is alive without replacing controller state. Kind `12` is a sparse gamepad snapshot with the same sequence and slot-mask header; each masked slot starts with a field mask and encodes only nonzero fields (bit0 buttons as unsigned LEB128, bits1/2 nonzero triggers, bits3–6 nonzero i16 axes little-endian, bit7 DualShock flags). Unchanged pads mix heartbeats with occasional reliable full snapshots so state cannot wedge inputs; any other well-formed viewer input packet shares the same liveness, so clients omit redundant heartbeats while input is already flowing. Hosts neutralize active pads after 750 ms without reports. Keyboard typematic repeats are generated by the host while a key remains held; viewers only forward one reliable repeat tick per second as liveness, and hosts ignore those ticks as input events. JSON input forms are not part of wire v3.

### Gamepads

When `capabilities.gamepad` is true, an opted-in viewer with control permission sends
binary gamepad snapshots with a u8 sequence; stale or reordered snapshots are discarded.
Kind-2 full snapshots rebase all four slots and unplug slots absent from the mask. They ride
the reliable control channel (`nanoctl.control.v1`) because they are the baseline for sparse
state. Kind-12 sparse snapshots and heartbeats ride the unordered bounded-retransmit gamepad channel
(`nanoctl.gamepad.v1`, `maxPacketLifeTime: 100`); sparse snapshots name only slots whose state differs from the last full baseline,
and omitted slots keep their current host state. Each sparse slot entry remains absolute
rather than delta-encoded: zero-valued buttons, triggers, and axes are omitted behind the
field mask, so any received entry completely repairs that slot even after earlier packet
loss. Empty detach snapshots also use the reliable control channel because they are one-shot
control transitions rather than repeatable state. The host coalesces pointer motion and
queues gamepad snapshots in a separate bounded lane. A full queue applies backpressure
so a release cannot be discarded behind older pressed states.

Slots are 0–3, buttons use XInput flags, triggers are unsigned 8-bit values, and axes are
signed 16-bit values with positive Y up. The host presents slots with DualShock flags as
DualShock 4 controllers and all other slots as Xbox 360 controllers. The viewer sends a
change immediately and repeats it only briefly as a final-state anchor while bounded SCTP
retransmission repairs loss, then keeps an unchanged pad alive with heartbeats every 250 ms and reliable full
snapshots at least every 2 s; after 750 ms without a report the host neutralizes the current
pads. Sparse snapshots received before any full baseline are ignored without consuming their
sequence, so a delayed reliable baseline can still reset the stream. Channel or session
teardown unplugs all pads.

Extended gamepad wire v3 messages use kinds `15`–`18` viewer-to-host. All integer fields are little-endian.
Kind `15` is arrival/capabilities (6 bytes): kind, slot u8 (0–3), controller kind u8 (`0` generic,
`1` Xbox 360, `2` DualShock 4, `3` DualSense, `4` Nintendo), requested emulation u8 (`0` auto,
`1` Xbox 360, `2` DualShock 4), then capability bitmask u16. Capability bits are `0x0001` rumble,
`0x0002` trigger rumble, `0x0004` touchpad, `0x0008` gyro, `0x0010` accelerometer, `0x0020` RGB LED,
`0x0040` battery, and `0x0080` adaptive triggers; unknown bits are reserved and ignored by receivers.
Kind `16` is touch (8 bytes): kind, slot, pointer u8 (0–1), event u8 (`0` down, `1` move, `2` up),
then normalized unsigned u16 `x` and `y`. Kind `17` is motion (19 bytes): kind, slot, sensor u8
(`0` gyro radians/s, `1` accelerometer g), timestamp microseconds u32, then IEEE-754 f32 `x`, `y`,
and `z`. Kind `18` is battery (4 bytes): kind, slot, state u8 (`0` unknown, `1` discharging,
`2` charging, `3` full, `4` wired), and percent u8 (0–100 or 255 for unknown).

Arrival, battery, and all touch events are reliable ordered control-channel messages; keeping touch
moves on that lane prevents a delayed move from overtaking its release. High-rate motion samples ride
the unordered bounded-retransmit gamepad channel and may be coalesced to the latest sample per
sensor. Existing kind-2/11/12 clients remain valid unchanged; extended messages supplement
rather than replace those snapshots, and hosts ignore extended state for slots/capabilities that were
not advertised by arrival.

Kind `19` is host-to-viewer feedback on the reliable control channel: kind, feedback tag u8, slot u8,
payload length u8, then at most 64 payload bytes. Tags are `1` rumble — low-frequency u16,
high-frequency u16, duration milliseconds u16 (`0` means continuous until another rumble update); `2` trigger rumble — left u16 and right u16; `3` LED —
red, green, blue u8; `4` sensor rate — sensor u8 and rate Hz u16; `5` adaptive triggers — opaque
1–22 byte payload. Tags `6`–`255` are reserved for forward-compatible feedback and must be preserved
as unknown tag/slot/payload rather than reinterpreted. Feedback for a disconnected slot is ignored.
