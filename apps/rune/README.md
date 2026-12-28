# nanoctl desktop experiment

## Windows pre-alpha

Run `./build-prealpha.ps1` with the Windows MSVC toolchain, the host media
build prerequisites and NSIS 3 with `makensis` on PATH. Distribute only
`dist/nanoctl-prealpha-setup.exe`. The installer puts **nanoctl Pre-alpha**
in `%LOCALAPPDATA%\Programs\nanoctl Pre-alpha` and adds it to Start and
Installed apps for the current user. Delete the downloaded installer after use.

Both welcome buttons check the signed-in Tailscale account. **Set up this
computer** asks before publishing a new hostname. A current certificate for
that name in the published app lets setup skip the prompt. The test host reads
only the public certificate from that app and gets its own files from Tailscale.
The test host can renew a previously approved certificate. The driver link opens
the ViGEmBus release page. Install it manually or select **Not now**.
The last Continue starts a per-user background host. The power icon becomes
the sun once the host has an HTTPS listener on its Tailscale address.
Select **Copy address** and open the address on your other device.

After setup, nanoctl opens on your computers. Click one to connect, or type an
address. Only computers on your own account are listed. Clicking an offline one
tries to reach it for 20 seconds. Right-click an address you added to remove it.

The desktop plays inside the window. The handle on the right edge opens the
controls beside the picture:

- Full screen, sound, stats and Disconnect. Stats include how long a picture
  takes on this PC, from arriving to being drawn.
- **Copy to this computer** is off by default. When on, text copied on the other
  computer also lands on this clipboard. **Send my clipboard** goes the other way.
- **Picture** has the three presets, plus frame rate, bitrate and video format.
  These are remembered for each computer.
- **Screen**, **Plays on**, **Mouse and scroll**, **Controllers** and
  **Special keys**.
- **Logs** has **Log everything** and a debug report. See
  [Record everything](../../docs/OPERATIONS.md#record-everything).

F11 also toggles full screen. With Ctrl+Alt+Shift, H opens the controls, F
toggles full screen, S shows stats, G toggles the game mouse and Q disconnects.
Every other key goes to the other computer while the window has focus, apart from
those Windows keeps for itself. There are no global keyboard hooks. Ctrl+V sends
this computer's clipboard first.

A Mac draws its own cursor into the picture, so the local one is hidden there.
The left Ctrl key works as Cmd on a Mac. The right one stays Ctrl. You can turn
this off.

The button at the top right of the computer list opens settings: sign-in startup,
this computer's address, the defaults for new connections, Labs, logs, running
setup again and **Reset everything**. Applying a change in Labs restarts the
host, which interrupts anyone connected to this computer.

The pre-alpha uses port 17337 and stores its files in
`%LOCALAPPDATA%\nanoctl-prealpha`. The optional sign-in entry is named
`nanoctl-prealpha` under the current user’s Run key. Closing the window keeps
the host running. To update, close the old window and run the new download.
A host change interrupts pre-alpha connections. Setup and the startup choice
survive. **Run setup again** in settings returns to the welcome screen without
stopping the host.

The background host owns the Windows tray icon. Click it to open nanoctl.
Right-click to disconnect the current viewer or stop hosting. Stopping the
host leaves the sign-in preference unchanged. Reopen nanoctl to start it again.

When a viewer connects, the host shows its Tailscale device name and whether
it can control the PC. Hover over the notification to keep it open. Disconnect
ends only that session. Resuming the same session does not repeat the notice.

**Reset everything** in settings stops the test host and removes its startup entry and local
data. To also remove the application and shortcut, close the window and select
**nanoctl Pre-alpha** in **Settings > Apps > Installed apps**, then **Uninstall**.
Tailscale and ViGEmBus are shared.
Changing the Tailscale account affects the entire machine. Issued certificates
may leave public DNS names in certificate transparency logs.

## Run the standalone setup experiment

Build the matching host and start Rune from this directory.

```sh
cargo build --locked --manifest-path ../../crates/nanoctl-agent/Cargo.toml
cargo run --locked
```

**Set up this computer** reads the local Tailscale account through the host.
If necessary, install Tailscale or sign in there, then select **Check again**.
The host checks HTTPS for this device. **Get certificate** authorizes the host
to reuse or request a certificate for the displayed name. Issuance can publish
that DNS name. The host checks both the account and name again before issuance.

Without the pre-alpha feature, live setup stops after certificate verification. It does not install
the controller driver, change startup settings or start remote access.

Rune looks for the host beside its executable, then in the checkout’s debug
output for debug builds, then in the normal install location. Set
`NANOCTL_RUNE_AGENT` to an absolute path to override this search.

## Preview the complete design

Run `cargo run -- --scene preview` to simulate Windows setup through the
sunrise and computer list. Replay returns to Welcome. Headless runs default
to this preview. Headless `--scene live` permits account and HTTPS checks
only. It cannot issue a certificate.

**Connect to my computer** plays the laptop zoom. Continue with the sample
account to test the empty Tailnet screen and retry animation.

Run `cargo run -- --scene connected` for a connected desktop, or use `controls`,
`connecting`, `reconnecting` and `taken-over` for its other states. `home`,
`home-two`, `home-three` and `home-list` show the computer list. `settings` and
`labs` show those pages. `controls-picture`, `controls-mouse`, `controls-output`,
`controls-pads`, `controls-keys` and `controls-logs` open one part of the controls.

## Compare latency on a Mac

1. Build both apps in release mode. Use the same Mac, host, network, display
   refresh rate and window size. Use default stream settings in GPUI. Confirm
   that codec, stream resolution and frame rate match for both runs.
2. On the host, show a frame counter over a repeatable game replay or scrolling
   scene. Film the host and Mac displays together at 240 fps or faster.
3. After a warm-up, sample the same 30 seconds in each run. For each visible
   counter change, measure how many camera frames pass before the Mac shows
   that number. Convert to milliseconds using the camera frame rate. Record
   skipped numbers separately. Compare the median and 95th percentile across
   three alternating runs per app.
4. Rune also logs time from submission to GPU completion every 300 completed
   frames. This excludes capture, transport, decode and display scanout.
   Use the camera results for the comparison.

## Preview Tailscale setup

Run `cargo run -- --scene install` for a computer without Tailscale, or
`cargo run -- --scene signed-out` for one that needs to sign in. Choose either
welcome button. Installation and browser sign-in are simulated. Cancel returns
to the sign-in screen. Switching accounts first asks for confirmation because
the change would apply to the whole computer.

Run `cargo run -- --scene existing` and select **Set up this computer** to
preview a PC with HTTPS enabled and the controller driver already installed.

## Check the HTTPS timing

Run `cargo run -- --scene instant`, then click **Continue** on the sample
account. Repeat with `--scene midway` and `--scene slow`. All three simulate
a host with HTTPS enabled. The result arrives after 0, 0.85 or 4 seconds.

The dots take 1.7 seconds to form the lock. The check runs at the same time.
The lock closes when both are complete. An early result waits only for the
remaining motion. A late result closes the lock immediately.

## Inspect the animation without a host

```sh
cargo run -- --script setup.json --at 1.0 --snap welcome.png
cargo run -- --script setup.json --at 3.7 --snap zoom.png
cargo run -- --script setup.json --at 5.2 --snap tailscale.png
cargo run -- --script setup.json --at 6.8 --snap merge.png
cargo run -- --script setup.json --at 15.0 --snap lock.png
cargo run -- --script setup.json --at 15.65 --snap transition.png
cargo run -- --script setup.json --at 16.4 --snap controller.png
```

With FFmpeg on the path, record the full walkthrough with
`cargo run --release --features rune/tooling -- --script setup.json --video setup.mp4 --fps 60 --frames 1770`.
Headless runs never start a live session.

The [setup](../../docs/design/setup-mockup.html) and
[notification](../../docs/design/connected-toast-mockup.html) mockups are visual
references. The executable does not load them.
