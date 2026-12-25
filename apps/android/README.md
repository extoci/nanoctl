# nanoctl for Android TV (preview)

Streams a nanoctl PC to a TV box, with sound and up to four controllers.
Needs Android 10 or later and the Tailscale app signed in to your tailnet.

## Build and install

Needs JDK 17, the Android SDK (platform 35) and Gradle 8.11 or later:

```sh
cd apps/android
gradle testReleaseUnitTest assembleRelease
adb connect <tv-box-address>:5555
adb install -r app/build/outputs/apk/release/app-release.apk
adb shell am start -n ai.nanoctl.tv/.MainActivity --es host <pc>.<tailnet>.ts.net
```

The last command also saves the PC name, so you don't have to type it on a
remote. Add `--es codec av1`, `hevc` or `h264` to compare video formats.
Builds are signed with the local debug key and are not for app stores.

## Controls

- Controller: pair it with the TV box. PlayStation controllers appear on the PC as
  a DualShock 4, and all others as an Xbox controller.
- OK on the remote: show or hide the stats.
- Back on the remote: disconnect.

## Limits

No rumble, touchpad, motion, mouse, keyboard, HDR or direct-connection Lab yet.
Lost video is requested again. Error correction (FEC) is not used. The frame
rate follows the TV mode, so set the box to 60 Hz when it offers one.
