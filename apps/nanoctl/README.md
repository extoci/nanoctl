# nanoctl for Mac and Windows

This is the nanoctl window: set up a computer, see your other ones and play them.
Hosting is done by `nanoctl` from `crates/nanoctl-agent`, which ships in the same
download. People only ever install one thing, see [Setup](../../docs/SETUP.md).

## Run it from the checkout

```sh
cargo build --locked --manifest-path ../../crates/nanoctl-agent/Cargo.toml
NANOCTL_HOST="$PWD/../../crates/nanoctl-agent/target/debug/nanoctl" cargo run --locked
```

`NANOCTL_HOST` is the absolute path of the host to use. Without it, the window uses
the `nanoctl` beside its own program. The window never captures or serves anything
itself. It runs `nanoctl helper …` for accounts, certificates, sharing, updates,
Labs and logs.

Settings and added computers are in `%LOCALAPPDATA%\nanoctl\app` on Windows and
`~/Library/Application Support/nanoctl/app` on a Mac.

## Build the download

Run `packaging/release.sh` on a Mac or in Git Bash on Windows. It writes these
files and their checksums to `dist`:

- `nanoctl-windows-x64.exe` is the host with the window packed inside. Opening it
  installs or updates nanoctl, then opens the window.
- `nanoctl-macos-arm64.dmg` is for people: open it and drag `nanoctl.app`, which holds
  both programs, to Applications. Opened from the image, the app offers to install itself.
- `nanoctl-macos-arm64.zip` holds the same app for updates and `install.sh`.

### Mac signature

macOS gives Screen Recording and Accessibility to one bundle identifier and certificate.
CI signs every release with the certificate in `packaging/macos/signing-certificate.pem`,
so an update keeps them. Its key is in the repository secrets `MACOS_SIGNING_P12` and
`MACOS_SIGNING_PASSWORD`. It is self-signed: Apple does not know it, and Gatekeeper asks
once after a download. A build without the key gets a one-off signature. When the host
starts with a signature it has not seen, it clears the old permissions, since macOS would
show them as allowed and refuse them, and asks again.

## Updates

The window asks its host for a newer release after it opens and every six hours. An
**Update** button then appears on the computer list and in settings. The host
downloads the release, checks it, swaps both programs and restores the old ones if
the new host doesn't start. An open window restarts itself once nobody is connected
through it.

The button shows the download percentage and the current step. The host program and
the installer write these to `update.json` in nanoctl's folder. If an update fails,
settings show the reason. On Windows, `update.log` beside it has the installer's full
output, and the debug report includes the end of it.

## Playing another computer

The handle on the right edge opens the controls beside the picture: picture limits,
screens, sound, mouse, controllers, special keys and logs. Picture limits are saved
for each computer. Received sound keeps a 40 ms reserve and fades over lost packets.

F11 toggles full screen. With Ctrl+Alt+Shift, H opens the controls, F toggles full
screen, S shows stats, G toggles the game mouse and Q disconnects. Every other key
goes to the other computer while the window has focus, apart from those the system
keeps for itself. There are no global keyboard hooks.

Text copied on the other computer only lands here with **Copy to this computer** on.

### Session controls

- Press Ctrl+Alt+Shift+R to release remote keys and mouse buttons and leave game mouse mode.
- From a Mac, left Cmd acts as Ctrl on Windows. Right Cmd sends the Windows key.
  Turn off **Cmd works as Ctrl** under Mouse to send both Command keys unchanged.
- Under Picture, **Fit** uses the window size in physical pixels when connecting.
  After a resize or display change, Fit waits 250 ms for the window to settle.
  Opening the sidebar and minimizing the window keep the current stream size.
  The host preserves the picture’s shape and keeps its display settings.
  Choose a fixed stream limit or **Max** to remove the viewer limit.
  Selecting a picture preset returns to **Fit**.
- **Display** follows the monitor showing the viewer, up to 240 fps. A fixed
  frame rate overrides it. The host can still limit the stream. If the monitor
  cannot be read, the previous rate stays in use or the host sets the limit.
- Show stats reports the received size, network round trip (RTT) and packet loss.
  On Windows, GPU or CPU identifies the decoder. On both platforms, Draw
  measures the average time from decoder input to render completion. It excludes
  network travel and display scanout. Log everything records changes in video size.

## Look at one screen without a host

`cargo run -- --scene home` opens the computer list with sample data. The other
scenes are listed in [main.rs](src/main.rs). Headless runs never share this computer
or ask for a certificate. This saves a picture instead of opening a window:

```sh
cargo run -- --scene settings --snap settings.png
cargo run -- --script setup.json --at 5.2 --snap setup.png
```

With FFmpeg on the path, this records the whole setup:

```sh
cargo run --release --features rune/tooling -- --script setup.json --video setup.mp4 --fps 60 --frames 1770
```

### AV1 on Windows

The viewer offers AV1 first when the graphics card supports AV1 Main and Windows has a
compatible Media Foundation decoder. The host can still prefer another format.
The video format control shows the active format. Selecting AV1 allows the host
to use its CPU if the hardware encoder fails. The viewer warns when this happens.
The default connection only requests hardware AV1. If AV1 decoding fails, reconnect
recovery excludes it for that session. HEVC still requires hardware support.
H.264 can run on the CPU.
