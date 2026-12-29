# Operations

There is no hosted nanoctl service, database, signaling queue, TURN credential,
or enrollment endpoint to operate. Each host runs a per-user agent that serves
native clients directly over Tailscale.

## Routine checks

```sh
tailscale status
nanoctl doctor
nanoctl url
nanoctl update --check
nanoctl config
```

`nanoctl doctor` checks configuration, Tailscale CLI discovery, tailnet state,
MagicDNS, TLS certificate/URL, display capture, hardware encoder, and input
readiness. Missing Tailscale does not block installation; `doctor` reports the
host as not ready until Tailscale is running.

Enable **DNS → HTTPS Certificates** in the Tailscale admin console. With
`tailnet.tls = "auto"`, `tailscale cert` issues a private certificate, checked
daily and renewed within 14 days of expiry. A failed renewal keeps the existing
valid certificate.

## Service and upgrades

- **Windows:** `nanoctl service` shows running, sign-in startup, and background
  auto-update state; `nanoctl service on` / `nanoctl service off` toggle it.
  Underlying Scheduled Task: `Get-ScheduledTask -TaskName "nanoctl Agent" -TaskPath "\"`.
  Logs: `%LOCALAPPDATA%\nanoctl\agent.log`.
- **macOS:** `nanoctl service` shows running and LaunchAgent state;
  `nanoctl service on` / `nanoctl service off` toggle it. Underlying
  LaunchAgent: `~/Library/LaunchAgents/dev.nanoctl.agent.plist`
  (`launchctl print gui/$(id -u)/dev.nanoctl.agent`).

The app shows an **Update** button when there is a newer release. Or run
`nanoctl update` as the desktop user to download the latest verified
release, check its SHA-256, replace the app and host, and verify the
restarted service stays healthy (rolling back automatically on failure). Use
`nanoctl update --check` to inspect availability without installing,
`nanoctl update --alpha` for a one-shot check/install of the latest alpha
release, or `nanoctl update --version X.Y.Z` to select a specific version.

To persist an update track in `config.toml` (`service.update_channel`) so manual
and background auto-updates stay on it across releases:

```sh
nanoctl update --track alpha   # stay on alpha + newer stable releases
nanoctl update --track stable  # follow stable releases only
```

When no track is explicitly configured, stable installs follow stable releases
and prerelease installs (`-alpha`, `-rc`) follow newer prereleases and the final
stable release. If an installation is too old or damaged to self-update, re-run
the installer from [Setup](SETUP.md).

## Direct connection

Tailscale sends traffic through a relay when it cannot find a direct path. This
is common on mobile data and adds delay. The iPhone app then looks for its own
encrypted path to the host.

The session starts on Tailscale. It moves about five seconds later if a direct
path works and is at least 10% faster. The stats overlay then shows
`direct, outside tailnet`. It returns to Tailscale within a few seconds if the
path drops or the phone changes network.

Each device asks Cloudflare for its public address, and Google if that is not
enough. They see the address, not your screen, input, or keys. Nothing is asked
when Tailscale already has a direct path. Tailscale ACLs do not filter this
path, but it still needs an authorized session. Some mobile networks cannot be
reached this way and stay on the relay. The Mac and Windows app does not use it.

To turn it off, add this to the host's `config.toml` and restart the agent:

```toml
[features]
direct_connection = false
```

## Labs

Run `nanoctl labs` on the host as the user who runs the agent. Use the arrow
keys to select an Element. Press Space to toggle it. Esc discards your edits
and keeps changes you staged before opening the menu. Enter applies all changes
and restarts the running agent once. This disconnects active sessions.

You can also stage several changes from the command line.

```sh
nanoctl labs list
nanoctl labs enable <id> [<id> ...]
nanoctl labs disable <id>
nanoctl labs apply
```

Use `nanoctl labs reset --apply` to turn off all Elements. A stopped agent
stays stopped. Each update clears applied and pending Elements. Use
`nanoctl debug` to see the applied selection.

### Web viewer

Enable the viewer on the host.

```sh
nanoctl labs enable web-viewer
nanoctl labs apply
nanoctl url --wait
```

Open the printed HTTPS address in a browser with
WebTransport and WebCodecs. Use the host’s own HTTPS listener. Select
**Connect** to replace the current session. The usual tailnet permissions
apply. The [viewer](PROTOCOL.md#web-viewer) supports video and input.
Audio and clipboard are unavailable. The host also tries a faster path when
Tailscale uses a relay, unless you turn off [Direct](#direct-connection).

Run `nanoctl labs disable web-viewer` and `nanoctl labs apply` to remove
the page and disable browser connections.

### GPU capture on Windows

Hardware encoders, including NVIDIA NVENC, read captured frames directly on
the GPU. If the driver rejects that input, nanoctl reads the pixels through
the CPU and tries the GPU again later.

To compare both paths, disconnect the viewer and run
`nanoctl media-smoke --seconds 30 --require-hardware --json` in the same game
scene with and without `NANOCTL_GPU_CAPTURE=0` set in the terminal. The
variable turns GPU capture off. `native_zero_copy_encodes` counts frames that
stayed on the GPU. Compare `capture_to_encode_p95_milliseconds` and the
game's frame rate. Leave `--psnr` off because it requires CPU access to the
pixels.

#### Measure input to display during a game

Use the updated Windows agent and iPhone app. Connect one viewer with
control permission. Stream the full primary display. Use borderless mode
so the marker in the top left stays visible. Run this command in the same
Windows desktop session as the agent, at the same privilege level.

```powershell
nanoctl bench gaming
```

Play with the iPhone controls or a controller paired to the phone. The
command waits up to 60 seconds for the viewer. Recording starts when the
viewer responds and lasts 60 seconds. Open the printed HTML file locally.
It contains the waterfall, sample data and host frame timings. It needs no
web server. No screen images, input payloads or session tokens are saved.

To include game frame times, put `PresentMon.exe` on PATH and pass the
game process name. Replace `Game.exe` with the actual name. The report
includes the raw PresentMon CSV. Review process information before sharing.

```powershell
nanoctl bench gaming --game Game.exe --seconds 60 --output session.html
```

Select a bar to inspect one input. The report opens on the slowest match.
The iPhone timestamps an outgoing UDP input at most twice a second. After
the host handles the packet, it changes the marker. The phone checks the
marker in the decoded frame after Metal reports presentation. The total
uses one clock. It excludes physical controller delay, the game's own
response and panel response. The overlay itself can change how Windows
composes the game. Compare with a run without the overlay.

The first bar ends when the viewer starts assembling the frame. It includes
both network directions and host work. Host timings for the matching UDP
sequence are separate because send and assembly can overlap. A single-packet
frame has zero assembly time. Saved `ticks` are cumulative tenths of a
millisecond. The six boundaries are first part, complete frame, decode
submission, decoded frame in the mailbox, render start and presentation.

Orange bars are tagged inputs received by the host without a matching
report. The viewer stops looking after 500 ms. A lost report, covered marker,
unsupported pixel format or long stall can all cause a miss. Packets lost
before host receipt are outside the count. When the phone records its own
log, each `bench.marker_missed` event names the stage that lost the marker. Check coverage before comparing
percentiles. Use 5 to 120 seconds per run. Reconnect between runs if you
need to change the viewer or host settings.

#### Check the cost to the game

Use [PresentMon](https://github.com/GameTechDev/PresentMon/releases) on
the Windows host. Pick a repeatable game replay and warm it up first.
Capture the same 60 seconds three times. Start with the viewer disconnected
(`local.csv`), then connect with the Element off (`stream.csv`), then
reconnect with it on (`lab.csv`). Keep the game settings, display mode,
viewer resolution, codec and requested FPS fixed. Use a live stream because
`media-smoke` does not apply the live process priority boost.

Replace `Game.exe` and change the output filename for each run. The delay
gives you time to switch back to the game.

```powershell
PresentMon.exe --process_name Game.exe --v1_metrics --delay 10 --timed 60 --terminate_after_timed --output_file local.csv
```

From the repo root, compare the three files with Python 3.

```powershell
python scripts/bench_game_frames.py local.csv stream.csv lab.csv
```

For a different duration, match `--seconds` to PresentMon's `--timed` value.
Each recording must be within 5% of that duration and of the other runs.
Use one process and swap chain per file. Keep dropped frames in the CSV.
`submitted` measures how often the game submits frames. `displayed` measures
how long frames stay on the host screen. Higher p99 times mean longer stalls.
Check both along with `dropped_percent`. A dropped present can occur when
the game runs faster than the display. These numbers cannot measure viewer
latency. Check stream delivery and input latency separately. Repeat with
the two streaming runs in reverse order to check for thermal drift.

#### Partial GPU copies on Windows

The optional `dxgi-damage-copy` Element copies one rectangle around all
changes since the GPU texture was last used. It also skips the move query
when DXGI reports a full-screen update. It does not enable GPU capture.

Keep GPU capture on for both runs. First test with
`dxgi-damage-copy` off. Then run `nanoctl labs enable dxgi-damage-copy`
and `nanoctl labs apply`. Repeat the same desktop and game scenes. Check
for stale pixels after scrolling or moving windows. To revert, run
`nanoctl labs disable dxgi-damage-copy` and `nanoctl labs apply`.

Windows starts the capture-to-encode timer after the DXGI copy step.
Check `capture_copy_mean_milliseconds` separately. For GPU capture, this
measures CPU time to submit the copy. The GPU can finish it later.

To check how much of the desktop DXGI copies, compare `dxgi_gpu_copy_bytes`
with `dxgi_gpu_full_frame_bytes` in the same run. Both count requested
pixel bytes. Both are zero when the GPU capture path is inactive. Expect
similar counts in full-screen games and fewer copied bytes when changes
stay in one area. Use game frame times to check the impact on play.

### GPU priority for streaming

While a stream is active on Windows, nanoctl asks the GPU scheduler to run
its work before the game's. Otherwise capture and encoding can wait behind
game frames when the GPU is full. nanoctl requests the high class. It never
requests realtime, which can hang NVENC on some NVIDIA drivers.

Windows can refuse this when the process does not run as administrator. The
background agent does. If Windows refuses, streaming still works and the log
says so.
`nanoctl media-smoke --json` reports the current class as
`gpu_scheduling_class`.

### Share CPU frames with the hardware encoder

The optional `shared-cpu-frames` Element lets the hardware encoder read
the same pixels as the capture or resize worker. It is off by default.
If an encoder times out, it can keep that buffer until it stops reading.
The next frame can use another buffer. Software encoding and frames
that stay on the GPU do not use this Element.

For an NVENC comparison, set `NANOCTL_GPU_CAPTURE=0` in both runs.
Disconnect the viewer, then run
`nanoctl media-smoke --seconds 30 --require-hardware --json`.
Run `nanoctl labs enable shared-cpu-frames` and `nanoctl labs apply`.
Repeat the test with the same scene, resolution and backend.
Check that `shared_cpu_submissions` changes from zero to a positive count.
If both counts are zero, the test did not exercise the Element.
Compare `encode_p95_milliseconds` and `fresh_frames` across runs.
To revert, run `nanoctl labs disable shared-cpu-frames` and `nanoctl labs apply`.

### Skip redundant Windows capture copies

The optional `dxgi-skip-replay` Element skips old pixel updates that the
current frame will overwrite. It applies to DXGI capture in CPU memory.
Full-screen motion usually leaves no old updates to replay.

With GPU capture off and the viewer disconnected, scroll in a window
and run `nanoctl media-smoke --seconds 30 --json`. Run
`nanoctl labs enable dxgi-skip-replay` and `nanoctl labs apply`, then repeat.
Check `dxgi_replay_bytes_skipped` for a positive count. Compare
`capture_copy_mean_milliseconds` on the same build. This metric now includes
replay time with the Element both off and on. Check for stale pixels when
moving and resizing windows. To revert, run `nanoctl labs disable dxgi-skip-replay`
and `nanoctl labs apply`.

### Read Windows capture buffers directly

The optional `dxgi-mapped-readback` Element lets the CPU read full updates
directly from Windows staging textures. It skips one screen copy. Small
desktop updates and GPU-only capture keep their usual paths. The pool holds
up to three textures (about 95 MiB at 4K). Capture uses a normal copy if all
three are busy. Some drivers read mapped memory slowly or pad each row.
Padded rows disable the experiment for that capture session.

Disconnect the viewer and set `NANOCTL_GPU_CAPTURE=0`. Use the same
`shared-cpu-frames` setting in both runs. Play a repeatable full-screen
game replay and run `nanoctl media-smoke --seconds 30 --json`.
Run `nanoctl labs enable dxgi-mapped-readback` and `nanoctl labs apply`,
then repeat. Check that `dxgi_mapped_frames` increases from zero. Compare
`capture_copy_mean_milliseconds`, `encode_p95_milliseconds` and `fresh_frames`.
A faster capture can still cost more time in the encoder. Check for stale
pixels when you switch back to a desktop window and resize it.
To revert, run `nanoctl labs disable dxgi-mapped-readback` and `nanoctl labs apply`.

### Keep a spare Windows capture buffer

The optional `dxgi-spare-frame` Element keeps one spare CPU buffer when
several frames finish together. It can save an allocation when capture
runs ahead of encoding. It can retain about 32 MiB at 4K. Capture discards
the spare on a size change, partial desktop update or successful GPU or
mapped capture. A spare is always overwritten in full.

Set `NANOCTL_GPU_CAPTURE=0` and keep `dxgi-mapped-readback` off. With the viewer
disconnected, run a high-refresh game replay and use
`nanoctl media-smoke --seconds 30 --json`. Run
`nanoctl labs enable dxgi-spare-frame` and `nanoctl labs apply`, then repeat.
Check `dxgi_spare_reuses`. Zero means the spare did not save an allocation.
Compare `capture_copy_mean_milliseconds` and `fresh_frames` on the same
build. The CPU copy timer includes buffer selection and allocation with
the Element both off and on. Check game frame times with a connected viewer.
To revert, run `nanoctl labs disable dxgi-spare-frame` and `nanoctl labs apply`.

### Add an Element

Register a boolean Element in `crates/nanoctl-agent/src/labs.rs`. Use a stable
ID and a short title. Describe the change and its tradeoff. List conflicting
IDs on both Elements. Check `crate::labs::active().contains(ID)` during setup
and select the implementation there. Keep Labs checks out of the hot path.
The agent includes applied IDs in diagnostics and flight recorder headers.

## Debugging

`nanoctl debug` prints a Markdown report ready to paste into an issue: version,
OS, `doctor` checks, codecs, encoder backends, displays, redacted config, every
distinct warning and error with counts, and the last 400 lines of the agent log
(`--lines N` to change, `--output FILE` to save to disk).

The agent always keeps a rotating info-level diagnostic log at
`<local data dir>/nanoctl/logs/diagnostics.log` (2 MB, one rotated `.log.1`);
`RUST_LOG` overrides its level. Native clients can also copy or export session
diagnostics when connected with control permission.

### Record everything

`nanoctl run --dangerously-log-everything` records every step of a stream, from
capture to display, for coding agents to study. It works while nanoctl is already
running, without a restart:

1. Run the command on the host and play until the problem happens.
2. Press Ctrl+C. The command prints the path of one `.jsonl` file.

The iPhone app can also start it: open Debug logs and turn on **Log everything**
while connected. Turning it off saves the file on the host.

So can the Mac and Windows app: open the controls beside the picture, then **Logs**.
Its events carry the iPhone's role, with the real platform beside it.

A connected iPhone or Windows viewer records too. It sends its events after
recording stops, and the host puts both sides on one clock. If the command itself started the agent,
Ctrl+C also stops the agent. The file then has only host events.

The file starts with `dump.summary` (freezes, timing percentiles, slowest frames,
warnings) and one `dump.second` line per second. The `nanoctl debug` report and
every event follow. Files are in `<local data dir>/nanoctl/logs/dumps`, and the
newest five are kept.

The file has no pixels, audio, typed text, clipboard contents or credentials. It
does have device names, IP addresses and logins, so do not post it publicly.
Recording uses extra CPU and up to about 1 GB of disk on each side, plus the
saved files.

## Troubleshooting

| Symptom                  | Check                                                                                                              |
| ------------------------ | ------------------------------------------------------------------------------------------------------------------ |
| No URL / no listener     | Tailscale installed, running, and signed in; `tailscale status --json`; `tailnet.tailscale_cli` override           |
| 403 Forbidden            | Tailnet identity in response; node owner, `allow_users`, `allow_tags`, or capability grant ([Policy](SECURITY.md)) |
| TLS / connection refused | Enable HTTPS Certificates in Tailscale admin console; use the MagicDNS hostname, not the Tailscale IP              |
| Connects but no video    | Host capture permissions (macOS Screen Recording), active display, UDP firewall/ACL rules, `nanoctl doctor`        |
| No gamepad on Windows    | Install [ViGEmBus](https://github.com/nefarius/ViGEmBus/releases) and verify input permission                      |
| Another viewer took over | Expected single-viewer behavior; reconnect explicitly when ready                                                   |
| Very low FPS / kbps      | Move a window or scroll before sampling; idle desktop capture is intentionally sparse                              |

Never set `NANOCTL_DEV_LOOPBACK_USER` in a deployed service. Keep
`tailnet.serve_loopback = false` unless explicitly accepting the single-user
`tailscale serve` trust tradeoff.
