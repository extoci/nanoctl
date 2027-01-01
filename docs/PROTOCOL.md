# Protocol

The host exposes its native-client API over tailnet HTTPS on port 7337.
Every request and WebSocket upgrade is authorized through Tailscale whois.
Types and validators live in `packages/protocol`. SDP and ICE signaling are not
accepted. There is no RTP fallback.

## Web viewer

Enable the [web viewer Lab](OPERATIONS.md#web-viewer) on the host.
On another device on the tailnet, open the HTTPS address from `nanoctl url`.
Select **Connect** to replace any active viewer. Use a browser with
WebTransport certificate pinning and WebCodecs.

**Auto** offers the codecs that both the host and browser support. The
viewer prefers configurations that accept the hardware acceleration hint,
then AV1, HEVC and H.264 in that order. The host can select its preferred
codec from the offer. If decoding fails or no frame appears for 10 seconds,
Auto reconnects without that codec. Select a specific codec before
connecting to disable fallback.

With control permission, you can use the keyboard, mouse and scroll wheel.
**Controls** includes scroll speed, game mouse speed and **Release keys and mouse**.
Use the shortcut buttons to switch apps or open Task Manager on Windows,
or to switch apps, open Spotlight or show Force Quit on macOS.
Select **Game mouse** for relative movement. Press Esc to release the pointer,
or hold it in full screen.
On Windows the viewer displays the host cursor when the host sends it.

If the host and browser support gamepads, select **Controllers** and press
a button on each controller. The viewer forwards up to four standard-mapped
controllers and plays rumble effects where supported. Switching away from
the tab disconnects the virtual controllers until you return.

Select **DualSense** for direct USB or Bluetooth access through WebHID.
Choose a DualSense or DualSense Edge in the browser permission dialog.
This mode replaces standard gamepad forwarding to avoid duplicate inputs.
It adds touch, motion and battery reports. The viewer can apply lightbar
and adaptive trigger feedback from the host. The current Windows driver
emulates a DualShock 4 and does not generate adaptive trigger effects.

Opus audio plays through WebCodecs and Web Audio. Mute stops transmission.
With clipboard and control permission, **Send text** copies local text to the
host clipboard. Paste it with the host's keyboard shortcut. **Copy from host**
writes the latest text received from the host to your clipboard. Both actions
require a click. The page never reads or writes your clipboard in the background.

The viewer uses host parity packets to recover missing video fragments before requesting retransmission.

**Controls** lets you select a display, host audio output, resolution, frame rate
and bitrate. Fit window follows the available physical pixels after a 250 ms
resize pause. Display rate uses the browser animation clock, up to 240 fps.
Host limits always apply. No physical display mode is changed. The browser
remembers these choices.

Buttons and keys use the sequenced UDP copy when the host supports it. After a
lost connection the page tries again seven times within about 30 seconds, unless
the host ended the session.

The page requests `web=1&udp=1&codecs=av1,hevc,h264&audio=1` on
the existing WebSocket, with the codec list adjusted as described above.
After `hello.udp`, each `web-path` message supplies a one-use URL,
the SHA-256 certificate hash as an array of bytes and a `direct` boolean.
The host checks the page origin and the URL. The first path also requires
the same source IP as the WebSocket. Use the host's own HTTPS listener.
The WebSocket carries reliable input and owns both paths. Closing it ends
the browser session.

With [Direct](OPERATIONS.md#direct-connection) enabled (the default),
the host checks for a Tailscale relay after three seconds. Only then does
it use STUN to find a public IPv4 address for a second QUIC listener. The
listener accepts a single authorized connection within eight seconds. This
path bypasses Tailscale's UDP rules. There are no router configuration changes
or browser-side port probes. Restrictive NATs can prevent this path from working.

The browser compares five round trips on each path. The bridge echoes a
zero byte followed by an eight-byte timestamp without touching the UDP
session. If the direct median is over 10% lower, a normal UDP Hello moves
the session. Video is sent on one path at a time. If the direct connection
closes, stops returning Pongs for 1.25 seconds or stalls video for four
seconds, the viewer sends Hello on the original path.

## HTTP

- `GET /v1/info`: host identity, displays, codecs, audio/input capabilities,
  the viewer's control permission, and `udpTransport`.
- `GET /v1/hosts`: this host and discovered tailnet hosts.
- `GET /v1/debug`: redacted host diagnostics, restricted to control permission.
- `POST /v1/diagnostics/client-log`: bounded diagnostics upload when enabled.
- `GET /v1/connect`: authenticated WebSocket upgrade.

## WebSocket

The host sends `hello` with `sessionId` and `host`. The client checks protocol
version 2 and UDP support, then sends:

```json
{ "type": "udp-start", "codecs": ["av1", "hevc", "h264"], "audio": true }
```

The host answers with `udp-ready`, including `address`, `port`, a hexadecimal
session `token`, `codec`, `audio`, `mtu`, and optional `videoRepair`. Each session
uses one codec. A codec retry starts a new UDP session. Starting a newer viewer
replaces the old session and releases its held input.

Reliable binary controls use `{"type":"udp-control","base64":"..."}`.
Clipboard text uses `{"type":"clipboard","text":"..."}` in either direction.
Reliable host gamepad feedback uses `{"type":"udp-feedback","base64":"..."}`.
Windows output selection uses `select-audio-output` with `outputId` or null;
`audio-outputs` reports available outputs and `selectedId`.
A client can send `{"type":"end"}`. The host sends `end` with a `reason` before
closing a session when possible. Closing the WebSocket also releases the UDP session.

## UDP media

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
Pong, `0x10` Video, `0x11` Audio, `0x20` Input, `0x21` KeyframeReq, `0x22`
LinkStats, and `0x23` GamepadFeedback. Kind `0x24` is VideoRepair when advertised.
Kind `0x25` is RttReport. Kind `0x26` is GamepadHaptics (host-to-viewer stereo
PCM haptics/speaker frames: `u8 slot`, little-endian `u32 sequence`, `u16 sample_rate_hz`,
`u8 flags` where bit 0 selects 16-bit little-endian stereo instead of signed 8-bit stereo
and bit 1 marks controller-speaker audio channels 1–2 instead of haptic channels 3–4,
followed by interleaved L/R PCM samples).
A valid token is required. Production peers must use a Tailscale
address. The token is sent over the authenticated WebSocket. Tailscale supplies
the encryption and network access rules for these datagrams.

The viewer repeats Hello until HelloAck arrives and sends a Ping every 250 ms.
Pong echoes the Ping's eight-byte timestamp for RTT measurement. The viewer
sends LinkStats with frame counts and RTT once per second. Between LinkStats
packets it can send RttReport, which carries a single little-endian u16 RTT in
milliseconds. Older hosts ignore RttReport.

Hello flag `0x04` offers startup video receipts. A supporting host echoes
the flag in HelloAck. For the first connected keyframe larger than 24 KiB,
the host can set `0x02` in the outer Video flags to request receipts. This
does not change the video payload, parity or repair format.

For each five consecutive full chunks received from the start of this frame,
the viewer sends VideoProgress (`0x27`) with a little-endian `u32` sequence
and `u16` cumulative chunk count. Exclude the last chunk. A receipt can
cover several groups after reordering. The host accepts only increasing
counts up to the number sent to the current peer. Confirmed bytes free
space in the original 24 KiB startup window. Timed sends also use this space.
Normal pacing continues without receipts. Loss, elevated RTT, a repair
request, a path change or frame completion ends the window.

### Route

When `capabilities.route` is true, a viewer can send `{"type":"route"}` on the
WebSocket. The host answers `{"type":"route","route":"local"}`, `direct`, or
`relay` with the relay's name in `relay`. It does not answer when the route is
unknown. The iPhone app asks three seconds after it connects or changes network,
and then every 30 seconds. It shows the answer in the stats overlay and logs.

### Direct path

When `capabilities.directConnection` is true, a viewer can send
`{"type":"direct-start","id":1}` on the WebSocket. `"fallback":true` asks the
host to use its second STUN provider too. The host answers with `direct-answer`
and the same `id`. It has either a `reason` (`already-direct`, `no-address`), or
`addresses` (`ip:port` strings) and `key`: base64 of the 32-byte host-to-viewer
key, then the 32-byte viewer-to-host key. The viewer sends its own addresses as
`{"type":"direct-addresses","id":1,"addresses":["ip:port"]}`, one per STUN server.
Older hosts list `direct-connection` in `capabilities.labs` instead.

Tunnel packets are `0xd1`, a big-endian `u64` counter, then AES-256-GCM output
with its 16-byte tag. The nonce is four zero bytes and the counter. The nine
header bytes are authenticated. The plaintext is a kind byte and a payload:
`0` probe, `1` probe answer with the same payload, `2` one session datagram.
Counters start at 1. Receivers keep a 2048-packet replay window.

Both ends send probes. After a probe answer the viewer sends a normal Hello
through the tunnel, which moves the session. A Hello from its Tailscale address
moves it back. For two seconds after a move, only a Hello can return the session
to the address it left. The tunnel adds 26 bytes to each datagram.

A failed UDP connection reconnects over UDP. Packet loss does not change the UDP
codec or transport. Persistent decoder faults first get an eight-second
keyframe recovery window with no decoded output, then try another supported
UDP codec before reporting a video recovery error. An eight-second media stall without evidence of codec
failure retries the same UDP codec once before reporting an error. A codec is never changed
to reduce bandwidth.
A session uses UDP for media and frequent input reports. WebSocket closure ends the session and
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
payloads. When `capabilities.sequencedInput` is true, critical discrete input
(pointer buttons, keys, and release-all) also sends a speculative sequenced UDP
copy; the ordered WebSocket copy remains authoritative recovery. Display
selection, audio enablement, quality limits, and noncritical discrete input use
`{"type":"udp-control","base64":"..."}` on the WebSocket. Clipboard text
uses the plain `{"type":"clipboard","text":"..."}` message in both directions
to preserve the existing 64 KiB limit without base64 expansion.

Kind `21` is a reliable-only recovery marker followed by a little-endian u32
sequence. The viewer reserves that sequence before new input. The marker consumes
one sequence. The host skips missing earlier events, discards buffered input
through the marker, releases held input, and applies later input in sequence
order. Late pre-resume copies are rejected. New UDP input cannot pass the marker.

Desktop control resume with sequenced input requires
`capabilities.sequencedInputRecovery`. The viewer retains its next critical
sequence across resume. A sequenced host without recovery receives a fresh
session instead. Hosts without sequenced input keep the existing resume path.

iOS requires `capabilities.sequencedInputRecovery` before sending sequenced input.
Hosts without it receive reliable-only critical input. After any reliable-only
text message, iOS keeps later critical input on the reliable channel until resume
or reconnect, so UDP keys cannot pass the text.

Host gamepad feedback is split by state semantics. Rumble and trigger rumble are
absolute transient motor states and use UDP GamepadFeedback packets. Their payload
is a little-endian u32 sequence followed by the wire-v3 feedback encoding. Each
slot has independent rumble and trigger-rumble sequence lanes; the viewer discards
duplicates and older sequence numbers using wrapping serial comparison, so a
delayed nonzero packet cannot restart motors after a stop. LED, sensor-rate,
adaptive-trigger, and unknown future feedback are treated as configuration or
device-state updates and use reliable WebSocket `udp-feedback` messages with a
base64 wire-v3 payload. Transient haptics are dropped when the UDP lane is
unavailable rather than reordered across the WebSocket and UDP lanes. View-only
sessions cannot inject input or access either clipboard direction.

## Video framing

Each access unit carries `[u32 sequence][u8 flags]`. Flag bit 0 marks a keyframe,
bit 1 marks fragmentation, bit 2 adds a send timestamp, and bit 3 marks an idle
heartbeat. Fragmented packets add little-endian `u16 part` and `u16 parts`.
Timestamped packets then add little-endian `u64 sent_ms`. Payloads are H.264/HEVC
Annex-B access units or AV1 low-overhead OBU temporal units. Heartbeats carry
only the next sequence watermark and do not consume a frame sequence.

The receiver reorders complete access units, repairs missing parts or whole
frames, and requests a keyframe when the reference chain cannot be recovered.
A newer keyframe can supersede an unrecoverable gap. Receiver feedback counts
actual missing frames rather than every dependent frame awaiting repair.

## Input

### Compact input

Input uses compact binary wire v3 when `capabilities.binaryInput` is true. When `capabilities.binaryWebSocketInput` is true, reliable control payloads may be sent directly as WebSocket binary frames; otherwise viewers must keep wrapping them in the JSON `udp-control` base64 form for compatibility. SCTP datagrams already preserve message boundaries, so byte zero is the kind; there is no magic or version framing. Integers are little-endian except wheel deltas, which use the exact significant big-endian bytes of each IEEE-754 f64 with trailing zero bytes omitted; a packed nibble byte stores the two 0–8 byte lengths. Malformed binary messages are invalid input.

Wheel kind `4` uses normalized unsigned u16 `x`/`y`, a packed length byte (`deltaX` length in the low nibble, `deltaY` length in the high nibble), then the two compact f64 deltas. An optional trailing flags byte sets bit 6 (`0x40`) to scroll at the current host cursor position without moving it, as for pointer buttons. All other flag bits are reserved and must be zero. Packets without this byte, or with a zero flags byte, retain the original behavior: move to `x`/`y` before scrolling. The flags byte follows the delta payload, so existing length nibbles and all legacy wheel bytes keep their meaning.

Send pointer buttons `3` and `4` only when `capabilities.mouseSideButtons` is true. Older hosts reject them as invalid input.

Kinds: `1` pointer motion with normalized unsigned u16 `x`/`y` (5 bytes); `2` full gamepad snapshot — u8 sequence, 4-bit slot mask, then 13 bytes per masked slot in ascending order: u16 buttons, u8 triggers, four i16 axes, and DualShock flags (bit 0 present, bits 1/2/3 left-trigger/right-trigger/touchpad); `3` pointer button down/up (6 bytes: kind, flags byte with bit 7 up, bit 6 relative/no-warp mode, and bits 0–2 button `0` left / `1` middle / `2` right / `3` back / `4` forward, then normalized unsigned u16 `x`/`y`); `4` wheel input with exact compact f64 deltas (6–23 bytes); `5` keyboard input — flags byte (bit0 up, bit1 repeat, bit2 named-key form), followed by either a named-key id or the UTF-8 `key` bytes; `6` text input with a u16 byte length; `7` release-all (1 byte); `8` optional keepalive probe (1 byte — current clients do not send periodic application probes because the UDP transport sends its own ping); `9` audio enablement (2 bytes); `10` display selection with a u8 identifier length. Kind `11` is a one-byte gamepad heartbeat: it proves the viewer is alive without replacing controller state. Kind `12` is a sparse gamepad snapshot with the same sequence and slot-mask header; each masked slot starts with a field mask and encodes only nonzero fields (bit0 buttons as unsigned LEB128, bits1/2 nonzero triggers, bits3–6 nonzero i16 axes little-endian, bit7 DualShock flags). Kind `13` is extended keyboard input with physical key code and key value: flags byte (bit0 up, bit1 repeat), u8 `code` byte length, u8 nonzero `key` byte length, followed by UTF-8 `code` and `key` bytes. Kind `14` is relative pointer motion for pointer-lock/game mouse mode (5 bytes): kind `14`, little-endian `i16 dx`, little-endian `i16 dy` (positive right/down; zero `(0, 0)` is rejected). Kind `14` rides the pointer motion lane and is coalesced by summing deltas rather than overwriting so high-rate turns never drop movement; hosts inject raw relative deltas (macOS `CGEvent` with `kCGMouseEventDeltaX`/`Y` and dragged event types while buttons are held; Windows `SendInput` with relative `MOUSEEVENTF_MOVE`). Kind `20` wraps a critical inner input message (kinds `3`, `5`, `7`, or `13`) as a five-byte prefix of kind `20` plus u32 sequence starting at zero for each UDP session. Capable viewers send each wrapped critical input once on UDP and once on ordered reliable WebSocket control. Hosts apply each sequence exactly once in order, buffer bounded UDP reordering, discard duplicate/late copies, and use the reliable copies to fill holes. Unchanged pads mix heartbeats with occasional reliable full snapshots so state cannot wedge inputs; any other well-formed viewer input packet shares the same liveness, so clients omit redundant heartbeats while input is already flowing. Hosts neutralize active pads after 750 ms without reports. Keyboard typematic repeats are generated by the host while a key remains held; viewers only forward one reliable repeat tick per second as liveness, and hosts ignore those ticks as input events. JSON input forms are not part of wire v3.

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
DualShock 4 controllers and all other slots as Xbox 360 controllers. Both viewers send
changes immediately and retry after 5 ms of quiet. A second retry follows at 16 ms
on desktop and 18 ms on iOS. Both refresh active pads over UDP every 50 ms while
idle to repair lost releases. Both send reliable full snapshots at least
every 2 s during active input; after 750 ms without a report the host neutralizes the current
pads. Sparse snapshots received before any full baseline are ignored without consuming their
sequence, so a delayed reliable baseline can still reset the stream. Session
teardown unplugs all pads.

Extended gamepad wire v3 messages use kinds `15`–`18` viewer-to-host. All integer fields are little-endian.
Kind `15` is arrival/capabilities (6 bytes): kind, slot u8 (0–3), controller kind u8 (`0` generic,
`1` Xbox 360, `2` DualShock 4, `3` DualSense, `4` Nintendo), requested emulation u8 (`0` auto,
`1` Xbox 360, `2` DualShock 4, `3` DualSense), then capability bitmask u16. Capability bits are `0x0001` rumble,
`0x0002` trigger rumble, `0x0004` touchpad, `0x0008` gyro, `0x0010` accelerometer, `0x0020` RGB LED,
`0x0040` battery, `0x0080` adaptive triggers, `0x0100` HD haptics, and `0x0200` controller speaker; unknown bits are reserved and ignored by receivers.
Kind `16` is touch (8 bytes): kind, slot, pointer u8 (0–1), event u8 (`0` down, `1` move, `2` up),
then normalized unsigned u16 `x` and `y`. Kind `17` is motion (19 bytes): kind, slot, sensor u8
(`0` gyro radians/s, `1` accelerometer g), timestamp microseconds u32, then IEEE-754 f32 `x`, `y`,
and `z`. Kind `18` is battery (4 bytes): kind, slot, state u8 (`0` unknown, `1` discharging,
`2` charging, `3` full, `4` wired), and percent u8 (0–100 or 255 for unknown).

Arrival, battery, and all touch events are reliable ordered WebSocket control messages; keeping touch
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

### Gaming benchmark over direct UDP

A viewer that can read the visual marker sends its usual eight-byte ping
with flags `0xb0`. During a local benchmark only, Windows returns a pong
with the same flags and appends a nonzero little-endian u16 run ID to the
echo. An ordinary pong disables tagging. The viewer also stops tagging if
the lease expires after one second. A tagged input carries a nonzero u8
sample number in the UDP flags byte. Its payload is unchanged.

The marker occupies the top left quarter of the primary display width and
1/32 of its height. Its 32 black or white cells encode the run ID, sample
number and checksum, most significant bit first. The checksum is the XOR
of the other three bytes and `0xa5`.

The presentation report uses ping flags `0xb1` with a 19-byte payload.
It does not request an echo. The fields are run ID (u16), sample (u8),
video sequence (u32) and six cumulative u16 times from the input send in
100 µs units, all little-endian. See [Operations](OPERATIONS.md#measure-input-to-display-during-a-game)
for stage definitions. The host checks the session token before handling
benchmark events. Benchmark messages do not acknowledge video or grant
pacing credit.
