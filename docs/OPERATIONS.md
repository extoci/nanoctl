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

In **Settings > Advanced**, select **Stable** or **Alpha** under **Update track**
and click **Apply**. Selecting Stable keeps the current build until a newer
stable release is available. On Windows, you can also turn on **Install updates
at sign-in**. Update preferences do not interrupt sharing.

The same page controls remote input, clipboard text, system audio, direct
connections, encoding and video limits. Applying host changes restarts sharing
once and disconnects active viewers.

To set the same update track from the command line, use one of these commands.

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
is common on mobile data and adds delay. The iPhone, Mac and Windows apps then
look for their own encrypted path to the host.

The session starts on Tailscale. It moves about five seconds later if a direct
path works and is at least 10% faster. The stats overlay then shows
`direct, outside tailnet` on iPhone and `Direct` on Mac and Windows. It returns to Tailscale within a few seconds if the
path drops or the device changes network.

Each device asks Cloudflare for its public address, and Google if that is not
enough. They see the address, not your screen, input, or keys. Nothing is asked
when Tailscale already has a direct path. Tailscale ACLs do not filter this
path, but it still needs an authorized session. Some mobile networks cannot be
reached this way and stay on the relay. A recording has `session.direct_path` with
both round trips, and `session.direct_lost` when the path ends.

To turn it off, disable **Allow direct connections** in **Settings > Advanced**
and click **Apply**. Or add this to the host's `config.toml` and restart the agent:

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
Select **Mute** to stop sound. Use **Send text** and
**Copy from host** to transfer clipboard text with control permission.
In full screen, Chromium browsers also send Alt+Tab, Esc and the Windows key to
the host. Hold Esc to leave. A dropped connection comes back by itself.
**Controls** also has **Log everything**, as in the apps. The recording then
includes what the browser saw.
The host also tries a faster path when
Tailscale uses a relay, unless you turn off [Direct](#direct-connection).

Run `nanoctl labs disable web-viewer` and `nanoctl labs apply` to remove
the page and disable browser connections.

### Advanced clipboard sharing

With `advanced-clipboard`, copy and paste also work for pictures and screenshots.
Use the Mac or Windows app with the same version or later. Pasting into the host
sends the picture first. To get pictures the other way, turn on **Copy to this
computer** in the controls. The host keeps them in memory only. They need the
same control permission as clipboard text. When a program copies text and a
picture together, such as a spreadsheet, the text wins. Files are not shared.

### 4:4:4 color (Windows, NVIDIA)

Video normally stores one color for every four pixels, which blurs small colored
text. With `full-color`, NVENC gets the original pixels and encodes HEVC 4:4:4.
Use the Mac app with the same version or later and choose **HEVC**. Other apps and
codecs keep 4:2:0, and so does a GPU that cannot encode 4:4:4.

Compare red or blue text on a dark background with the Element off and on, then
a fast game at your usual bitrate. In a **Log everything** recording, look for
`full_color` in `NVENC HEVC session`, then compare `decode_us` and the encode time.

### DualSense (Windows, experimental)

With this Lab, games on the host see a real DualSense instead of a DualShock 4,
so they use adaptive triggers and haptics. A DualSense connected to the Mac or
Windows app over Bluetooth plays the real haptics. Every other controller, and a
DualSense on a cable or an iPhone, plays them as rumble.

1. Install [USBip 0.9.8.1](https://github.com/vadimgrn/usbip-win2/releases/tag/v.0.9.8.1)
   on the host. It restarts USB devices while it installs, then the PC. Make a
   restore point first: this is a third-party kernel driver.
   Do not install it on a PC that starts Windows from a USB drive, which can stop
   starting (usbip-win2 issue 201). Versions before 0.9.8.0 do not work.
2. Run `nanoctl labs enable dualsense` and `nanoctl labs apply`, or turn the Lab
   on in the app.
3. Turn off Steam Input for the game, or Steam can hide the controller.

The driver only connects to nanoctl on the same PC. If it is missing or fails,
games get the DualShock 4 as before, and `agent.log` says why.

### Sign-in screen (Windows, experimental)

The agent runs as you, so it only starts after you sign in. This Lab covers the time before that.

1. In the Tailscale menu on the PC, turn on **Preferences > Run unattended**. Without it the PC is
   offline until somebody signs in.
2. Turn on **Sign in to Windows from afar** in Labs, apply, and check that `agent.log` says the Lab
   is ready.
3. Restart the PC and connect. Click once to get to the password field, type it and press Enter. The
   stream ends when Windows signs you in and comes back a few seconds later.

Do the first test within reach of the PC. Sound, clipboard and controllers are off until you sign
in. A PC that asks for Ctrl+Alt+Del first does not work yet, and neither does a drive that asks for
a BitLocker PIN. The lock screen of somebody who is signed in does not either.

The Windows service `nanoctl-sign-in` runs as the system. While the PC's own screen has nobody signed
in, it runs the installed `nanoctl.exe` there with `sign-in.toml`, a copy of your settings that only
administrators can change. The same people can connect as usual. Labs are off in that agent. Its log
is `C:\Windows\System32\config\systemprofile\AppData\Local\nanoctl\nanoctl\data\logs\diagnostics.log`.
Turning the Lab off, updating or uninstalling removes the service.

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

#### Compare AV1 settings on an NVIDIA host

On Windows, run the comparison between sessions so the game and another
encode do not compete for GPU time. It leaves the host’s Labs unchanged.

```powershell
nanoctl bench av1
nanoctl bench av1 --bitrate-kbps 12000 --ffmpeg ffmpeg.exe
```

Both runs compare standard NVENC with **Clearer motion with NVIDIA AV1**
at the same bitrate target and host latency setting. The second command
also uses FFmpeg to compare decoded frames against the original NV12 pixels.
Use an absolute path if FFmpeg is outside PATH.

The test encodes 180 frames each of gaming and scrolling text at 1080p60,
skips the first 30 for scoring and reverses the order for the second scene.
Check actual bitrate alongside SSIM (higher means a closer match), p95 frame
size and p95 encode time. Timing starts after upload submission and ends when
the compressed frame is ready. It excludes transport and display.

To try it live, turn on **Settings > Labs > Clearer motion with NVIDIA AV1**
on the host, apply and reconnect with AV1. Check for `NVENC AV1 session`
with `lab=true` in the host log. If the driver rejects the settings, streaming
retries with the standard encoder and the benchmark reports an error.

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

#### Capture only the frames that get sent

A game can draw hundreds of frames a second for a 60 fps stream. Without this, capture
copies nearly all of them and most are never sent. The `capture-on-demand` Element waits until
the encoder can take another frame, then copies the newest picture. Between captures it holds the
last frame, so Windows merges the updates in between instead of copying each one.

Use a game that runs well above the stream's frame rate and record the same scene with **Log
everything**, first with the Element off. In the host samples, `frames_captured` should fall close
to `frames_encoded`. Compare `capture_us` and the game's own frame rate, and check that the age of
captured frames in `video.desktop_update` does not rise.

#### Time frames to the viewer's screen

Frames that arrive just after a screen refresh wait for the next one, and two
that arrive within one refresh cost a dropped frame. The `display-sync` Element
on a Windows host holds the exact frame rate cap. Once a second, the Mac app
measures how long frames waited and asks the host to send up to 1.5 ms sooner
or later. It aims for frames to be ready 5 ms before a refresh, or 30% of a
refresh on faster screens. Without a steady rhythm, such as a game running
below the screen's rate, the Mac app doesn't ask for a change.

Record the same scene twice with **Log everything**, first with the Element off.
Compare `refresh_wait_us` in the viewer samples. In the detailed events, count
the decoded frames without a `video.render_commit`. Those never reached the
screen. `frame_shifts` in the host samples shows that the host took the requests.

#### Send large frames sooner on fast local networks

Frames up to 48 KiB leave at once on a clean connection. Larger ones are spread over several
milliseconds, so a slow link doesn't drop them. The `lan-frame-credit` Element lets frames of up to
20 ms of video, at most 256 KiB, leave at once too. It needs a best round trip of 8 ms or less, and
stops for four seconds after a lost packet or a round trip that is more than 30 ms above the best.

Record the same scene twice with **Log everything**, first with the Element off. Compare `send_us` in
`video.transport` for frames with more than 48 KiB in `bytes_sent`. Part of that time can move into
the network, so also compare `loss`, `repair_bytes` and `rtt_ms` in the link reports. Test on Wi-Fi
and on a cable.

#### Send only what the picture needs

NVENC normally fills the bitrate it is given, even when the picture already looks right. Those extra
bytes take time to send. With the `target-quality` Element, the bitrate becomes a limit. Each frame
stops growing at a fixed quality, and a busy scene can still use the whole bitrate. It works with
H.264, HEVC and AV1 on NVIDIA, also together with `nvenc-av1`.

The bitrate target rises only while the stream uses at least half of it. After a calm scene it can be
lower than the connection allows, and takes a few seconds to climb.

Record the same scene twice with **Log everything**, first with the Element off. In `video.frame`,
compare `encoded_bytes` with `average_qp`, which says how coarsely a frame was compressed. Lower is
sharper, and each codec has its own scale. Frames smaller than the limit should keep a steady
`average_qp`. Then compare `send_us` in `video.transport`, and look at text and dark scenes for
softness.

#### Draw each frame as soon as it arrives

The Mac app normally draws when its screen refreshes. A decoded frame waits for that, and then for
the refresh after it to be shown. The `draw-at-once` Element makes the Mac app draw right away, so a
frame that is ready in time is on the screen one refresh sooner.

The screen shows one frame per refresh and queues the rest, so a second frame for the same refresh
waits. A newer one that arrives in time takes its place. The Mac app learns from real on-screen times
how long the drawing takes. While something else draws the window all the time, such as the cursor on
the desktop, it goes back to drawing on the refresh. Expect the gain in games.

With `display-sync` also on, the Mac app asks the host for frames that leave room for the drawing.

Record the same scene twice with **Log everything**, first with the Element off. Compare
`arrival_to_screen_us` in `video.on_screen`, which covers one frame in eight. It uses the time at
which the Mac says the frame was on the screen. Older recordings don't have it. Don't use
`arrival_to_drawn_us` in `video.render_complete` for this, because it stops when the app notices that
the drawing is done. Also count the decoded frames without a `video.render_commit`. Those never
reached the screen. `video.draw` tells which frames were drawn at once, and `drawing_us` in the viewer
samples is the time the app leaves for the drawing.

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

### Check CPU capture and hardware encoding

The hardware encoder can read the original capture or resize buffer.
If the encoder times out, it keeps that buffer until it stops reading.
The next frame can use another buffer.

Disconnect the viewer, set `NANOCTL_GPU_CAPTURE=0` and scroll in a window.
Run `nanoctl media-smoke --seconds 30 --require-hardware --json`.
A positive `shared_cpu_submissions` count confirms that the encoder used
shared frames. On Windows, `dxgi_replay_bytes_skipped` counts bytes that
capture skipped because the next update replaced those pixels.

### Read Windows capture buffers directly

The optional `dxgi-mapped-readback` Element lets the CPU read full updates
directly from Windows staging textures. It skips one screen copy. Small
desktop updates and GPU-only capture keep their usual paths. The pool holds
up to three textures (about 95 MiB at 4K). Capture uses a normal copy if all
three are busy. Some drivers read mapped memory slowly or pad each row.
Padded rows disable the experiment for that capture session.

Disconnect the viewer and set `NANOCTL_GPU_CAPTURE=0`. Play a repeatable full-screen
game replay and run `nanoctl media-smoke --seconds 30 --json`.
Run `nanoctl labs enable dxgi-mapped-readback` and `nanoctl labs apply`,
then repeat. Check that `dxgi_mapped_frames` increases from zero. Compare
`capture_copy_mean_milliseconds`, `encode_p95_milliseconds` and `fresh_frames`.
A faster capture can still cost more time in the encoder. Check for stale
pixels when you switch back to a desktop window and resize it.
To revert, run `nanoctl labs disable dxgi-mapped-readback` and `nanoctl labs apply`.

### Large Windows capture updates

When a single update covers at least 75% of the screen, CPU capture copies
the full image and discards old patches. This avoids saving large copies of
the same window. A small update immediately afterwards can need a full copy
to bring an older buffer up to date.

When several buffers return together during large updates, capture can keep
one spare of up to 32 MiB. It overwrites the entire spare before use and
drops it on a size change, a small update or successful GPU or mapped capture.
Run `nanoctl media-smoke --seconds 30 --json` during a high-refresh game replay.
Check `dxgi_spare_reuses` for the number of allocations avoided.

### Add an Element

Register a boolean Element in `crates/nanoctl-agent/src/labs.rs`. Use a stable
ID and a short title. Describe the change and its tradeoff. List conflicting
IDs on both Elements. Check `crate::labs::active().contains(ID)` during setup
and select the implementation there. Keep Labs checks out of the hot path.
The agent includes applied IDs in diagnostics, recording headers and `dump.summary`.

Every Lab ships with a way to see whether it worked, because its first real test is a recording
with **Log everything**:

- Log decisions with `tracing::debug!` and named fields, like `gap_us = 4200`. While recording, every
  `nanoctl` log line from debug level up becomes a `log.*` event. There is nothing to register.
- Add running totals to the one-second samples. See [Basic session history](#basic-session-history).
- For one event per frame, call `flight_recorder::record_json` on the host or `recorder::note` in the
  app. Both do nothing unless a recording runs, and neither waits for the disk.
- Add a short section above that says what to record and which numbers should change.
- Never log what people type, copy, see or hear. Names, addresses and logins are fine in a log line:
  `privacy.rs` replaces them when a report or recording is handed over.

Before you ask for a test, record once and check that your events are in the file.

## Debugging

`nanoctl debug` prints a Markdown report ready to paste into an issue: version,
OS, `doctor` checks, codecs, encoder backends, displays, redacted config, every
distinct warning and error with counts, and the last 400 lines of the agent log
(`--lines N` to change, `--output FILE` to save to disk).

The agent always keeps a rotating info-level diagnostic log at
`<local data dir>/nanoctl/logs/diagnostics.log` (2 MB, one rotated `.log.1`);
`RUST_LOG` overrides its level. Native clients can also copy or export session
diagnostics when connected with control permission.

### Basic session history

Use **Copy debug report** during a session. The desktop app and iOS include
their own recent samples and request the host report. If the host is unreachable,
you still get the local side. Device names, addresses and logins are replaced, as in
[recordings](#record-everything). The host writes the final window to its existing rotating
diagnostic log at disconnect so a later `nanoctl debug` can see it.

Look for `host.video` and `viewer.video` rows. Each endpoint keeps 60 samples
in memory, normally about one minute. Match the numeric session prefix across
devices. Compare consecutive counters on each device using its own elapsed time.
A new pipeline can reset counters. Wall clocks can disagree.

- Rising skipped-unchanged counts can explain a quiet desktop.
- If capture advances and encoded frames stop, check attempts and backpressure.
- If bytes sent advance while viewer feed stops, inspect loss and keyframe requests.
- If feed advances while decode stops, inspect decoder events. On desktop,
  `drawn_in_window` counts newly presented frames since the previous sample.

On the host and the desktop app, a stage that receives at least 5 frames between two
samples and finishes none counts as a stall. The report keeps the last stall of each stage
(`encoder`, `decoder`, `screen`) with about 20 seconds before it and 10 after it, however long
ago it was in that session. A minimized window draws nothing, so check for that before
blaming `screen`. To watch another stage, add its two counters to `STAGES` in `timeline.rs`.

For a new Lab or optimization, add numeric evidence to the existing stats tick
in `PipelineStats::sample_timeline`, the desktop `Event::Stats` handler or iOS
`collectStats`. Use cumulative counters for work, retries and drops. Include
units in timing names. Keep field names static. Never include user data, raw
errors, media or input values. The same sample goes into detailed recordings.
Use the existing flight recorder for individual frames or decisions. Keep
serialization, file writes and blocking calls off the frame path.

### Record everything

`nanoctl run --dangerously-log-everything` records every step of a stream, from
capture to display, for coding agents to study. It works while nanoctl is already
running, without a restart:

1. Run the command on the host and play until the problem happens.
2. Press Ctrl+C. The command prints the path of one `.jsonl.gz` file.
   `gunzip -c` or 7-Zip opens it.

The iPhone app can also start it: open Debug logs and turn on **Log everything**
while connected. Turning it off saves the file on the host.

So can the Mac and Windows app: open the controls beside the picture, then **Logs**.

For a stress test, turn on **Bypass limits** under it. The stream then ignores the viewer's screen,
window size and quality preset: full size, up to 240 fps and 300 Mbps. It still slows down when the
network or the encoder can't keep up. The normal limits return when the recording ends. The
recording has an `adaptive.limits_changed` event for each switch.

You don't need to look for the file on the host. In the Mac and Windows app, **Download last
recording** in **Logs** puts it in your Downloads folder. In the iPhone app, **Get recording** in
Debug logs downloads one and opens the share sheet. Both need permission to control the host.
Older recording formats use the iPhone role for all viewers. Check `platform` for the actual OS.

A connected iPhone, Mac or Windows viewer records too. It sends its events after
recording stops, and the host puts both sides on one clock. If the command itself started the agent,
Ctrl+C also stops the agent. The file then has only host events.

The file starts with `dump.summary` (freezes, timing percentiles, slowest frames,
warnings) and one `dump.second` line per second. The `nanoctl debug` report and
every event follow. CPU use is a share of the whole computer or phone, as Task Manager shows
it: `host_cpu_percent` is nanoctl, `computer_cpu_percent` is everything on the host (Windows
only) and `viewer_cpu_percent` is the app that
watches. The summary has the averages. Files are in `<local data dir>/nanoctl/logs/dumps`, and the
newest five are kept.

The file has no pixels, audio, typed text, clipboard contents or credentials. Names of devices and
people, addresses and logins are replaced by words like `this-host`, `device-2` or `public-ip-3`. The
same one always gets the same word within a file. nanoctl knows the names in your tailnet, so a name
that only appears inside another program's error message can remain.

`input.gamepad_sent` on the viewer and `input.event` on the host share `gamepad_seq`, the number
of a controller report. It repeats after 256 reports. Together they show how long input took to
arrive. The buttons and sticks themselves are not recorded.
Both sides compress while they record, so an hour takes about 100 MB on the host and 20 MB on the
other computer. The host keeps up to 1 GB and the Mac and Windows app 512 MB, more than ten hours.
The iPhone keeps 1 GB uncompressed, about two hours. When one is full, its oldest events go first.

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
