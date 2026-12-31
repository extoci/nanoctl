# nanoctl for Android TV

Play on a TV running Android 10 or later. Sign in to the same Tailscale network
on the TV and the computer running nanoctl. Pair up to four controllers with
the TV in Android settings.

## Connect

Choose **Add a computer** and enter the full Tailscale name of your PC.
Include a port if you changed it, for example `gaming-pc.example.ts.net:17337`.
After a successful connection the TV remembers the address. It can then
complete short names on that tailnet and ask saved PCs for other computers.

Press OK on a computer to connect. Hold OK to remove it from this TV.
Back cancels a connection or a retry. If another device takes over, select
the computer again to reconnect.

## During a game

- Press OK or a direction on the remote to open the panel. Back opens it with **Disconnect**
  selected. Press OK to confirm, or Back again to keep playing.
- Press **Share** on a DualShock, **Create** on a DualSense or **View/Select**
  on another controller to open or close the panel. This button stays local.
  The panel lists each connected controller by player slot.
- Picture, frame limit, bitrate and resolution apply live. Switching codec
  reconnects. The TV remembers your choices for each PC.
- Quality leaves bitrate up to the host. Performance caps it at 20 Mbps.
  Balanced caps it at 10 Mbps and 60 fps. The TV refresh rate still applies.
- Display and audio output choices depend on the host. **Log everything**
  controls recording on a compatible PC. The recording stays on the PC.
- Rumble appears when Android exposes a controller vibrator. DualSense
  haptics are converted to rumble. Adaptive triggers and native waveform
  playback are unavailable.

The viewer uses hardware decoding, packet repair and forward error correction.
It does not yet support HDR, mouse or keyboard control, controller motion,
touchpad gestures or the direct-connection Lab.

## Build and install

Use JDK 17, Android SDK platform 35 and Build Tools 35.0.0.

```sh
cd apps/android
./gradlew testReleaseUnitTest lintRelease assembleRelease
adb connect <tv-box-address>:5555
adb install -r app/build/outputs/apk/release/app-release.apk
adb shell am start -n ai.nanoctl.tv/.MainActivity --es host <pc>.<tailnet>.ts.net
```

The last command skips typing with a remote. Add `--es codec av1`,
`--es codec hevc` or `--es codec h264` to force a codec for this session.
Preview builds use the local debug key. Use the same key for in-place updates.
