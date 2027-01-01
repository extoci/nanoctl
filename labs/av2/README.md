# AV2 streaming Lab

A Windows PC with a Vulkan GPU encodes. The Mac and Windows apps decode on the CPU. Everything
ships inside the normal downloads, so there is nothing to install.

## Try it

1. On the Windows PC, turn on **Stream AV2 with Vulkan** in Labs and restart the agent.
2. Connect from the Mac or Windows app with control on. Under **Video format** choose **AV2 Lab**.
   The stream reconnects and its stats show **AV2**.
3. Start at 720p and 30 fps. Compare the same moving scene with AV1 at the same bitrate. Look at
   game fps, decode time and dropped frames.

Auto never picks AV2. If AV2 fails, the app goes back to another format and only tries AV2 again
when you choose it. The first start can take several seconds while the GPU compiles the shaders, and
so can a change of size. It is 8-bit SDR only, and every frame crosses a pipe to a separate worker.

## How it is built

`build.sh` makes the worker from pinned versions of [dav2d](https://code.videolan.org/videolan/dav2d)
(decode) and [anygpuav1](https://github.com/mizuyoukanao/anygpuav1) (encode). Both are BSD-2.

- `.github/workflows/av2.yml` builds the Windows worker on Linux. It encodes moving frames on a
  software GPU, changes the bitrate, joins late at a keyframe and compares the pictures. A Mac then
  decodes the same stream. This does not measure speed.
- `NANOCTL_AV2` names the folder with the result. The Windows agent embeds those files and installs
  them as `av2` beside `nanoctl.exe`. The Mac app keeps the worker in `Contents/Helpers`.
- `pipe.rs` runs the worker for both sides and stops it if a driver hangs.

Without `NANOCTL_AV2` you get a build that has no AV2.
