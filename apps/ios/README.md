# nanoctl for iPhone

The native viewer connects to a nanoctl host over Tailscale. Video, Opus audio,
and frequent input reports use direct UDP. Reliable controls use an authenticated
WebSocket. VideoToolbox decodes AV1, HEVC, and H.264 into Metal.

Packet loss uses repair and bitrate adaptation while keeping the codec. Decoder
faults get a keyframe recovery window before another UDP codec is tried. A failed
connection reconnects over UDP. Exhausted video recovery reports an error. The
app has no WebRTC dependency or RTP fallback.

## Build and connect

1. On a Mac with Xcode 26 or newer and an iOS simulator installed, run
   `brew install xcodegen`, then `cd apps/ios && xcodegen generate`.
2. Open `Nanoctl.xcodeproj` and run the **Nanoctl** scheme. To run on an iPhone
   (iOS 17 or later), select your Signing team in Xcode and use a unique bundle ID if needed.
3. Sign the iPhone and host into the same Tailscale network. Use the agent's full HTTPS
   MagicDNS address, e.g. `https://host.tailnet.ts.net:7337`. No token is needed: the
   agent uses the existing tailnet identity and access policy. Allow the agent port
   and native UDP in tailnet policy and host firewalls. There is no STUN or TURN
   fallback, and the app does not bypass TLS validation.

The desktop fills the screen as soon as you connect. A single glass button in the
top-right corner expands into AirPlay, touch mode and a menu for sound, paste,
display, stream limits (frame rate, bitrate, codec, stats) and disconnect.

Touch defaults to **trackpad** mode, like the web viewer: drag to move the cursor,
tap to click, double-tap and hold to drag, two fingers to scroll or right-click,
three fingers to middle-click, pinch to zoom. **Direct touch** (tap where you want to
click, hold to right-click) is one tap away and remembered. Pair up to four
controllers with iOS to forward them as independent host gamepads; each controller
keeps a stable player slot while others join or leave. The connect screen and the
in-session Controllers panel show how iOS recognized each controller, which virtual
host device it maps to, its player slot, and battery level/state when GameController
publishes it. The app uses native
controller change events instead of polling; only active-input liveness and idle
keepalive use a timer. A DualSense or DualShock profile requests a **virtual
DualShock 4** on a Windows host with ViGEm; other supported profiles request an
Xbox 360. This is not a native DualSense device on the host, and does not forward
rumble, adaptive triggers, touchpad, or motion.

External mice and trackpads forward absolute pointer motion, left/right/middle
buttons, and high-resolution horizontal and vertical scrolling. Hardware keyboards
forward real key down/up events, including key repeat, arrows,
function keys and modifiers. The Keyboard button opens the iOS keyboard for text;
its accessory strip sends Escape, Tab, navigation keys and Delete, with latchable
Shift/Ctrl/Alt/Win modifiers for shortcuts. Text and key input use the same compact
binary wire format as the web viewer.

## External display, no tvOS app

When iOS provides a separate external-display scene, nanoctl sends only video there
and keeps the touchpad, gamepad and connection controls on the phone. Direct touch is
temporarily translated to trackpad input while mirroring because the phone no longer
shares the video's geometry; the saved touch mode returns when the external display
disconnects. Playback returns to the phone through the same UDP session.

For AirPlay, use **Control Center › Screen Mirroring**; the AirPlay button in the
session controls routes sound and explains this if no second screen appears. The split view requires iOS to
expose that AirPlay route as a separate screen. A mirrored-only route cannot show
different phone and TV content; this prototype does not implement a separate AirPlay
transport or promise split view on all receivers. The Simulator can exercise the
external scene, but does not measure AirPlay.

## Validation

Run the Xcode test scheme before a device build. The tests include real H.264
frame decoding after UDP repair, bounded codec recovery, and input wire vectors.
Use a signed build for physical testing. Check sustained motion, audio,
controller buttons, and recovery after a network interruption.

The standalone `Benchmark/av1-video-toolbox-proof.swift` checks actual AV1
VideoToolbox availability on Apple hardware. It does not install the app.
