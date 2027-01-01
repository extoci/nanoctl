<p align="center">
  <img src="apps/nanoctl/assets/icon.png" width="104" height="104" alt="">
</p>

<h1 align="center">nanoctl</h1>

<p align="center">
  Play games and control your PC or Mac from another computer, your iPhone or an Android TV.
</p>

<p align="center">
  <a href="https://github.com/extoci/nanoctl/releases"><strong>Downloads</strong></a> ·
  <a href="#first-connection">First connection</a> ·
  <a href="docs/OPERATIONS.md#troubleshooting">Troubleshooting</a> ·
  <a href="docs/SECURITY.md">Security</a>
</p>

Play a game on your Windows PC from the couch, or open a file on your Mac
while you're away. nanoctl streams the screen and sound to your device and
sends your keyboard, mouse and controller input back.
[Tailscale](https://tailscale.com/download) connects your devices and handles
sign-in. You don't need a nanoctl account.

## Download

Install nanoctl on both devices. On Windows and Mac, one app lets you share
your computer and connect to others.

Open the [newest release](https://github.com/extoci/nanoctl/releases) and choose
the file for your device under **Assets**.

| Device                    | Download                  | How to install                                                                               |
| ------------------------- | ------------------------- | -------------------------------------------------------------------------------------------- |
| Windows 10 or 11 (x64)    | `nanoctl-windows-x64.exe` | Run the installer. It adds nanoctl to Start.                                                 |
| macOS 14+ (Apple Silicon) | `nanoctl-macos-arm64.dmg` | Open the disk image and drag nanoctl to Applications.                                        |
| iPhone (iOS 17+)          | `nanoctl-ios.ipa`         | [Sign and sideload the app, or build it with Xcode](apps/ios/README.md#install-and-connect). |

The release also has an early preview for Android TV, `nanoctl-android-tv-early-prealpha.apk`.
It needs Android 10 or later. See [how to install it](apps/android/README.md#install).

<details>
<summary>Opening nanoctl on a Mac for the first time</summary>

Apple hasn't notarized nanoctl. If macOS blocks it, open **System Settings →
Privacy & Security** and choose **Open Anyway**.

To share your Mac, grant nanoctl **Screen Recording** so you can see the desktop
and **Accessibility** so you can control it.

</details>

Can't install an app on the device you're using? Enable the
[web viewer](docs/OPERATIONS.md#web-viewer) in Labs on the computer you want to control.

## First connection

1. **On both devices**, install [Tailscale](https://tailscale.com/download) and
   sign in to the same network. In the [Tailscale DNS settings](https://login.tailscale.com/admin/dns),
   enable **HTTPS Certificates** once for that network.
2. **On the computer you want to control**, open nanoctl and choose **Set up this computer**.
   Leave it awake with your desktop account signed in.
3. **On the device you're using**, open nanoctl and connect.
   - **Windows or Mac** · Choose **Connect to my computer**, then select the computer under **Your computers**.
   - **iPhone** · Enter the address shown in nanoctl settings on the computer you set up.

By default, only you can connect. [Grant someone else access](docs/SECURITY.md#authorization)
if you want them to watch or take control. A new connection ends the previous session.

## Playing games

Pair your controller with the device you're playing on. For a Windows gaming PC,
install [ViGEmBus](https://github.com/nefarius/ViGEmBus/releases) on that PC.
You can use up to four controllers at once.

For **DualSense** adaptive triggers and haptics, enable the
[DualSense Lab](docs/OPERATIONS.md#dualsense-windows-experimental) on the Windows PC.
Pair the controller over Bluetooth with a Mac or Windows viewer for full haptics.

On **iPhone**, [use the screen as a trackpad or play on a TV with AirPlay](apps/ios/README.md#controls-and-features).

## Help and settings

| I want to…                            | Where to start                                                                               |
| ------------------------------------- | -------------------------------------------------------------------------------------------- |
| Find this computer's address          | Run `nanoctl url` on it.                                                                     |
| Check why a connection fails          | Run `nanoctl doctor`, then see [Troubleshooting](docs/OPERATIONS.md#troubleshooting).        |
| Update now or change startup settings | Run `nanoctl update` or see [Service and upgrades](docs/OPERATIONS.md#service-and-upgrades). |
| Record a session for troubleshooting  | See [Log everything](docs/OPERATIONS.md#record-everything).                                  |

## Development

The native apps stream AV1, HEVC or H.264 video and Opus audio over UDP.
nanoctl adjusts bitrate and frame rate as network conditions change.
See [Architecture](docs/ARCHITECTURE.md) and [Protocol](docs/PROTOCOL.md)
for how streaming, input and packet recovery work.

```sh
bun install --frozen-lockfile
bun run check
bun run build:agent
```

[Setup](docs/SETUP.md) · [Platform requirements](docs/PLATFORMS.md) · [Run the desktop app](apps/nanoctl/README.md#run-it-from-the-checkout) · [Testing](docs/TESTING.md) · [MIT license](LICENSE)
