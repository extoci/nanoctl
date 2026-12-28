# nanoctl desktop experiment

## Run host setup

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

Live setup currently stops after certificate verification. It does not install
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

For a live session on macOS,
set the host address before launch. Use the same HTTPS address as in the desktop app.

```sh
NANOCTL_RUNE_HOST=https://your-host.your-tailnet.ts.net cargo run --release
```

Click **Connect to my computer**, then **Continue** to start the session.
The account shown in the preview is sample data. The live connection uses
your current Tailscale identity and the address above. This can take over an
existing session. **Disconnect** ends it. The preview uses the desktop app's
session and VideoToolbox decoder. It has no keyboard or mouse forwarding.
Live streaming requires macOS.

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
