# nanoctl for iPhone

The native iOS viewer connects to a nanoctl host over Tailscale. Video, Opus
audio, and frequent input reports use direct UDP. Reliable controls use an
authenticated WebSocket. VideoToolbox decodes AV1, HEVC, and H.264 into Metal.

Packet loss uses repair, FEC, and bitrate adaptation while keeping the codec.
Decoder faults get a keyframe recovery window before another UDP codec is tried.
A failed connection reconnects over UDP; exhausted video recovery reports an
error.

## Install and connect

### Option 1: Build with Xcode (recommended)

1. On a Mac with Xcode 26 or newer and an iOS simulator installed, run
   `brew install xcodegen`, then `cd apps/ios && xcodegen generate`.
2. Open `Nanoctl.xcodeproj` and run the **Nanoctl** scheme. To run on an iPhone
   (iOS 17 or later), select your Signing team in Xcode and use a unique bundle
   ID if needed.

### Option 2: Sideload the unsigned `.ipa`

Download `Nanoctl-ios-unsigned.ipa` from
[Releases](https://github.com/extoci/nanoctl/releases/latest) and sign/install
it with AltStore, SideStore, Sideloadly, or your own signing workflow.

### Connect

Sign the iPhone and host into the same Tailscale network. Enter the agent's full
HTTPS MagicDNS address, e.g. `https://host.tailnet.ts.net:7337`. No token is
needed: the agent uses your Tailscale identity and access policy. Allow TCP
7337 and native UDP in tailnet policy and host firewalls.

## Controls and features

The desktop fills the screen as soon as you connect. A single glass button in
the top-right corner expands into AirPlay, touch mode, and a menu for sound,
paste, display, stream limits (frame rate, bitrate, codec, stats), and
disconnect.

Touch defaults to **trackpad** mode: drag to move the cursor, tap to click,
double-tap and hold to drag, two fingers to scroll or right-click, three fingers
to middle-click, pinch to zoom. **Direct touch** (tap where you want to click,
hold to right-click) is one tap away and remembered.

Pair up to four controllers with iOS to forward them as independent host
gamepads; each controller keeps a stable player slot while others join or leave.
The connect screen and the in-session Controllers panel show how iOS recognized
each controller, which virtual host device it maps to, its player slot, and
battery level/state when published by GameController. A DualSense or DualShock
profile requests a **virtual DualShock 4** on a Windows host with ViGEmBus;
other supported profiles request an Xbox 360. This is not a native DualSense
device on the host and does not forward adaptive triggers, touchpad, or motion.

External mice and trackpads forward absolute pointer motion, left/right/middle
buttons, and high-resolution horizontal and vertical scrolling. Hardware
keyboards forward real key down/up events, including key repeat, arrows,
function keys, and modifiers. The Keyboard button opens the iOS keyboard for
text; its accessory strip sends Escape, Tab, navigation keys, and Delete, with
latchable Shift/Ctrl/Alt/Win modifiers for shortcuts.

## External display

When iOS provides a separate external-display scene, nanoctl sends only video
there and keeps the touchpad, gamepad, and connection controls on the phone.
Direct touch is temporarily translated to trackpad input while mirroring because
the phone no longer shares the video's geometry; the saved touch mode returns
when the external display disconnects. Playback returns to the phone through the
same UDP session.

For AirPlay, use **Control Center › Screen Mirroring**; the AirPlay button in
the session controls routes sound and explains this if no second screen appears.
Split view requires iOS to expose that AirPlay route as a separate screen.

## Validation

Run the Xcode test scheme before a device build. The tests include real H.264
frame decoding after UDP repair, bounded codec recovery, and input wire
vectors. Use a signed build for physical testing and verify sustained motion,
audio, controller buttons, and recovery after a network interruption.

The standalone `Benchmark/av1-video-toolbox-proof.swift` checks actual AV1
VideoToolbox availability on Apple hardware. It does not install the app.

## Lab for H.264 and HEVC frame scanning

In Xcode, edit the Nanoctl scheme. Under Run > Arguments, set the environment
variable `NANOCTL_FAST_ANNEX_B` to `1` and restart the app. Remove the variable
to restore the default scan. AV1 does not use this setting.

For a device comparison, use a Release build and the same host, codec,
bitrate and scene in both runs. Compare CPU time in
`VTDecoder.annexBNalRanges` with Instruments. Check dropped frames and
decode time separately. The scan runs before VideoToolbox accepts the frame.

## Lab for video repair timers

In Xcode, set `NANOCTL_REUSE_REPAIR_WAKEUP` to `1` under Run > Arguments >
Environment Variables and restart the app. Remove the variable to restore
the default. The Lab keeps an earlier timer when the next packet moves the
repair deadline later. It checks the current deadline before requesting repair.

Compare Release builds on the same iPhone with the same full-screen game,
frame rate and bitrate. In Instruments, compare receiver CPU time and timer
wakeups during smooth play and packet loss. Check for late repairs, frame
drops and changes in input-to-display latency in both runs.
