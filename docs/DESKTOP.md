# Native desktop app implementation plan

This document is the implementation plan and capability checklist for the GPUI desktop app. The iOS app is the interface reference; the web viewer is the additional protocol capability reference.

## Architecture

- `apps/desktop`: Rust/GPUI macOS application. It owns UI, connection state, native media decode, input capture while focused, clipboard consent, stream settings, reconnection, and desktop-owned local-agent lifecycle.
- `crates/nanoctl-agent`: remains the independent CLI/agent. It gains only a `nanoctl desktop` launcher subcommand; CLI-only builds do not depend on GPUI.
- `packaging/macos`: builds a launchable `Nanoctl.app` bundle containing the desktop executable and the agent binary used when no independent CLI installation exists.
- Signaling uses `wss:/v1/connect` (`hello` → `udp-start` → `udp-ready`, plus `udp-control`, `clipboard`, `audio-outputs`, and `udp-feedback`). Media and high-frequency input run over direct UDP using the 10-byte session-token framing (`Hello`/`HelloAck`, `Ping`/`Pong`, `Video`, `Audio`, `Input`, `KeyframeReq`, `LinkStats`, `GamepadFeedback`, `VideoRepair`, and `RttReport`). H.264/HEVC access units decode through real-time IOSurface-backed VideoToolbox sessions; decoded `CVPixelBuffer`s are painted through GPUI's native surface path.
- Input uses binary wire v3: lossy pointer, wheel, and gamepad heartbeats over UDP `Input`; discrete controls and keyboard use sequenced UDP copies plus ordered WebSocket `udp-control` recovery when negotiated (otherwise WebSocket only); full gamepad snapshots use WebSocket `udp-control`. Sequenced gamepad rumble arrives over UDP `GamepadFeedback` (with WebSocket `udp-feedback` fallback). No global hooks are used.

## Implementation stages

1. Native session path first: endpoint parsing, discovery, WebSocket signaling (`hello` / `udp-start` / `udp-ready`), direct-UDP handshake/RTT/liveness, video fragment reassembly with RTT-aware NACK repair and keyframe recovery, VideoToolbox decode, GPUI surface rendering.
2. Input and session controls: pointer, wheel, keyboard including Command-to-Control policy for Windows hosts, focus-loss release, display selection, quality caps, audio toggle, host audio output selection, clipboard consent and explicit paste, reconnect/disconnect.
3. Connect and settings UI matching iOS structure: address entry, tailnet discovery, recents, progress diagnostics, collapsing controls, stream presets/statistics/logs, local sharing settings.
4. Packaging and CLI integration: `.app` bundle, bundled agent fallback, existing-agent detection, `nanoctl desktop` launcher, exact documentation.
5. Validation on the macOS VM: compile checks, protocol/state tests, launch inspection, loopback host where available, lifecycle/focus/permission paths, performance evidence only from realistic motion.

## Capability checklist

| Capability                                            | Desktop disposition                                                                                     |
| ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------- |
| Manual address connection                             | Port from iOS.                                                                                          |
| Tailnet discovery through recent/seed agents          | Port from iOS `/v1/hosts` behavior.                                                                     |
| Recent connections, forget, persistence               | Port from iOS, desktop storage.                                                                         |
| Connection progress, failure detail, diagnostics      | Port iOS signaling/networking/media stages and hints.                                                   |
| Same-window connect/disconnect                        | Required desktop adaptation.                                                                            |
| Aspect-preserving fit without host resolution changes | Required desktop adaptation.                                                                            |
| Collapsing session controls                           | Port iOS chrome, adapted to pointer/keyboard.                                                           |
| Video codecs automatic/HEVC/H.264/AV1                 | Use host capability intersection and honest decoder support.                                            |
| Direct UDP video                                      | Primary low-latency path with fragment reassembly and RTT-aware NACK repair, matching iOS.              |
| Hardware video decode                                 | Real-time IOSurface-backed VideoToolbox with generation-safe recovery on parameter-set changes.         |
| System audio receive                                  | Direct-UDP Opus receive with 40 ms reserve, bounded queue, and smooth fade PLC, default enabled.        |
| Host audio output selection                           | Existing websocket selection message.                                                                   |
| Keyboard input                                        | Binary KeyEx input with physical key identity where GPUI exposes it; release on focus loss/disconnect.  |
| Command-to-Control on Windows hosts                   | Enabled by default, configurable per user.                                                              |
| Mouse and wheel input                                 | Existing binary input lanes, normalized remote coordinates.                                             |
| Relative mouse/cursor handling                        | Implement web viewer's cursor and relative-input protocol where host supports it.                       |
| Gamepad forwarding/status                             | Poll native macOS game controllers and forward wire v3 reports; expose status.                          |
| Clipboard permission per computer                     | Ask once, remember allow/deny, settings override, no clipboard access before consent.                   |
| Remote clipboard receive                              | Write locally only after permission.                                                                    |
| Paste to host                                         | Explicit action only; no continuous automatic synchronization.                                          |
| Display selection                                     | Existing binary display command.                                                                        |
| Stream preset/frame-rate/bitrate/codec preferences    | Per-computer persisted settings, iOS defaults.                                                          |
| Statistics overlay                                    | Real transport/decode statistics, no simulated values.                                                  |
| Logs and diagnostic export                            | Native log view/export plus host debug report when authorized.                                          |
| Fullscreen                                            | Native macOS fullscreen control.                                                                        |
| Automatic reconnect                                   | Bounded backoff after unexpected failure; explicit stop cancels. Replacement is terminal.               |
| Local agent integration                               | Settings screen, existing CLI discovery, no duplicate independent agents, desktop-owned child lifetime. |
| Packaging and `nanoctl desktop`                       | `.app` bundle and clear absent-app instruction.                                                         |
| Windows x64 boundaries                                | Keep media/input/platform code separated; Windows support is not completed in this PR.                  |

## Explicit non-goals for this PR

- No Electron, browser shell, embedded web viewer, new dashboard, tabs, command palette, global input hooks, start-at-login controls, or new background service.
- No persistent hosting after the desktop app exits when the desktop app started the agent.
- No silent download or installation of the desktop app or agent.

## Build, launch and installation

Build the unsigned development bundle on macOS Apple Silicon:

```sh
packaging/macos/build-desktop-app.sh target/desktop/Nanoctl.app
```

The script creates `target/desktop/Nanoctl.app` with:

- `Contents/MacOS/nanoctl-desktop` — the GPUI desktop executable.
- `Contents/MacOS/nanoctl-agent` — the agent binary used by the desktop app when no CLI installation exists.

Launch it directly with:

```sh
open target/desktop/Nanoctl.app
```

Install it for `nanoctl desktop` by copying it to either supported location:

```sh
cp -R target/desktop/Nanoctl.app /Applications/Nanoctl.app
# or
mkdir -p "$HOME/Library/Application Support/nanoctl"
cp -R target/desktop/Nanoctl.app "$HOME/Library/Application Support/nanoctl/Nanoctl.app"
```

Then run:

```sh
nanoctl desktop
```

The CLI also checks app copies beside the current executable and the legacy `nanoctl-desktop` executable fallback in `$HOME/Library/Application Support/nanoctl/bin`. If no app is installed, `nanoctl desktop` prints these build/install instructions and does not download anything. CLI-only builds remain independent of GPUI because the launcher is ordinary process-spawning code in the existing CLI crate.

## Implemented behavior in this PR

- Native Rust/GPUI macOS window; no browser, Electron or embedded web viewer. The connect flow ports the iOS home layout to desktop: a centered nanoctl title, capsule address field, prominent accent Connect button, grouped tailnet and recent-host rows, and a small Settings section for desktop-only local sharing. Sessions use the iOS pattern of a collapsed top-right glass control that expands into circular quick actions and a compact host/stream menu.
- Manual address entry, persisted recents, and tailnet discovery seeded through `/v1/hosts` on recent agents.
- Same-window connect/disconnect session flow.
- WebSocket `/v1/connect` direct-UDP negotiation (`hello` → `udp-start` → `udp-ready`) and reliable `udp-control` / `clipboard` / `audio-outputs` / `udp-feedback` messages (no `webrtc` dependency).
- Direct-UDP media transport with 10-byte session-token headers, 50 ms `Hello`/`HelloAck` handshake, 250 ms `Ping`/`Pong` RTT tracking, 8 s liveness watchdog, `RttReport`, and 1 s `LinkStats`.
- Direct-UDP video with fragmented-frame reassembly, bounded reorder handling, RTT-aware `VideoRepair` NACKs (missing part indices and whole-frame requests with exponential backoff), heartbeat gap detection, and throttled `KeyframeReq` recovery.
- H.264/HEVC real-time IOSurface-backed VideoToolbox decode with reusable AVCC scratch buffers, merged VPS/SPS/PPS tracking, and generation-safe async callback invalidation on resolution/keyframe changes; decoded full-range `CVPixelBuffer`s render through GPUI's native surface element with aspect-preserving containment.
- Direct-UDP Opus audio receive with a 40 ms primed reserve, 3-buffer bounded latency cap, wrapping-sequence reordering, DTX pause reset, and smooth fade-out/fade-in PLC through the default macOS output device, enabled by default, with a session mute toggle.
- Keyboard, pointer, buttons, wheel, and sequenced gamepad rumble feedback over binary input wire v3. Input is only sent from the focused session window, input release is sent on window deactivation and disconnect, and Command maps to Control by default on Windows hosts.
- Display cycling, audio-output cycling, quality presets, statistics overlay, native fullscreen and explicit paste-to-host.
- Per-computer clipboard consent. Remote clipboard text is not written locally before consent, and consent decisions persist. There is no continuous local-to-remote synchronization.
- Automatic bounded reconnect after unexpected signaling/transport failures; explicit disconnect cancels retries.
- Settings-screen local sharing control. It prefers the existing CLI binary at `$HOME/Library/Application Support/nanoctl/bin/nanoctl`; otherwise it uses the bundled agent. A desktop-started agent is killed when the app exits.
- macOS `.app` packaging and `nanoctl desktop` launcher lookup.

## Current limitations

These are real limitations, not hidden deferrals:

- AV1 receive is not implemented. The client does not advertise AV1 decode support.
- Video uses the direct-UDP transport with RTT-aware NACK repair and keyframe recovery; there is no legacy WebRTC or RTP fallback.
- Cursor-shape/position messages and relative mouse capture are not implemented.
- Gamepad polling and wire snapshots exist, but controller behavior has not been validated on this VM and the full sparse repeat/refresh behavior from the web viewer is not implemented.
- Keyboard key identity is approximate for punctuation and non-US layouts because GPUI exposes browser-like key text but not a complete native physical-scan-code map. Left/right modifier distinction is not preserved.
- Clipboard consent can be remembered through the initial Allow/Deny prompt, but there is not yet a polished settings control to revise a stored decision.
- Connection diagnostics are status text and basic statistics. There is no log viewer or diagnostic export yet.
- Stream preferences are limited to the three preset combinations; detailed codec/frame-rate/bitrate controls and viewport-size quality reporting are not complete.
- Local-agent ownership is child-process based. The app does not yet perform a complete version compatibility handshake or perfectly distinguish every independently running agent before spawning another local process.
- Windows platform boundaries are isolated conceptually (media/session/input modules), but Windows support is not implemented or built.
- macOS accessibility labeling, keyboard navigation and focus behavior are minimal and need a dedicated pass.

## Validation evidence on this VM

Validated on the macOS Apple Silicon VM against `nanoctl debug bench host --scene scroll-grid --port 7339` with `NANOCTL_DEV_LOOPBACK_USER=bench`:

- The desktop app launched as a native executable.
- Manual loopback connection completed WebSocket signaling, WebRTC offer/answer, DTLS/SCTP connection and both video data channels.
- The host logged `negotiated video codec codec="hevc"`, `peer connection state state=connected`, both video data channels open, and video IDR transmission.
- The running app displayed the moving synthetic scroll-grid scene through VideoToolbox/GPUI and showed `Connected` status. After implementing reorder/keyframe recovery, the image continued advancing for roughly a minute, beyond the earlier failure point around 409 submitted frames.
- Disconnect returned to the connect screen in the same window and closed the client WebSocket: only the bench host listener remained in `lsof` afterward. The connect screen did not retain a stale connected/error status.
- The statistics overlay reported realistic live rates (about 59-60 fps on the scroll-grid bench) instead of a stale zero or burst total.
- Clicks on clipboard/session controls did not produce host `control message rejected` warnings, verifying that control input is not forwarded to the remote pointer lane.

The scroll-grid bench scene is realistic motion suitable for codec/quality validation. This VM does not provide a physical gamepad or a separate Tailscale host, so controller behavior and tailnet-to-tailnet connectivity could not be exercised here. Audio decoded/played through the default output path only insofar as loopback media provided an audio track; audible output could not be independently verified in the VM.

Automated checks:

- `cargo test --manifest-path apps/desktop/Cargo.toml`
- `cargo check --manifest-path crates/nanoctl-agent/Cargo.toml --no-default-features`
