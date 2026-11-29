# nanoctl Local Encode & Transfer Benchmark Suite

Run deterministic encode + transport benchmarks **on-device** using your own local clips + built-in synthetic stress scenes.

- **0 bytes of video in Git** (clips stay on your machine via `NANOCTL_BENCH_CORPUS`).
- **0 bytes of temp video on disk** (`ffmpeg` streams `.y4m` straight over a pipe into `nanoctl replay-bench`).
- **Real production pipeline:** runs `spawn_video_injected` → `HostPeer` → real WebRTC DataChannels (`nanoctl.video.v1` + `nanoctl.video-idr.v1`) → exact viewer reorder/KF-recovery logic → offline matched PSNR + SSIM scoring.

---

## 1. Standalone Inside `nanoctl` / `nanoctl.exe` (No Rust or Bun Needed!)

Drop a prebuilt `nanoctl.exe` on your Windows test PC and run directly:

```sh
# Local loopback suite (synthetic + your local clips, 0 temp video on disk)
nanoctl debug bench run --suite quick --corpus D:\clips --out C:\temp\base.json

# Multi-host real-hardware bench mode (binds port 7339 alongside normal nanoctl)
nanoctl debug bench host --corpus D:\clips --fps 60
```

When running `nanoctl debug bench host`, connect from any browser on another machine over Tailscale/LAN — the WebUI automatically shows a **Bench Mode** panel where you pick a synthetic scene or local clip, click **Start Bench**, and download combined **Host GPU + Network + Browser Client** JSON results.

## 2. Interactive Wizard (From Repo Root)

Run from the repo root (remembers your prebuilt binary, clips folder & last report):

```sh
bun run benchmark
```

## 2. Direct CLI (for Agents / Scripts)

```sh
# Synthetic quick run
bun run benchmark run --suite quick --out /tmp/base.json

# Optional: generate a starter corpus.json in your local clips folder (outside git)
bun run benchmark init-corpus ~/nanoctl-clips

# Run with your local clips + synthetic tests (0 temp video on disk)
NANOCTL_BENCH_CORPUS=~/nanoctl-clips \
  bun run benchmark run --suite quick --out /tmp/base.json
```

> **Tip for 3DMark:** Record a 20s high-bitrate/lossless clip _once_ (e.g., OBS CQP 14–16 or lossless) and drop it into `~/nanoctl-clips/`. Don't run 3DMark live during encode/transport benchmarks.

## 3. A/B Test an Improvement (Interleaved A → B → A → B)

```sh
# Compare two binaries
NANOCTL_BENCH_CORPUS=~/nanoctl-clips \
  bun run benchmark ab /path/to/nanoctl-base /path/to/nanoctl-new --repeats 2

# Or compare an env knob on the same binary (e.g. x264 vs openh264)
bun run benchmark ab ./crates/nanoctl-agent/target/release/nanoctl \
  ./crates/nanoctl-agent/target/release/nanoctl \
  --base-label openh264 --base-env NANOCTL_SOFTWARE_ENCODER=openh264 \
  --cand-label x264 --cand-env NANOCTL_SOFTWARE_ENCODER=x264
```

Exits nonzero if any cell regresses on p99 latency, worst-5% SSIM/PSNR, FPS, or >50ms stalls.

## Network Profiles (Built-in)

| Profile       | Loss | Reorder | Jitter | Bandwidth Cap |
| :------------ | :--- | :------ | :----- | :------------ |
| `lan`         | 0%   | 0%      | 0 ms   | uncapped      |
| `wifi`        | 0.5% | 1%      | 15 ms  | 25 Mbps       |
| `constrained` | 2%   | 2%      | 40 ms  | 6 Mbps        |
| `burst-loss`  | 5%   | 8%      | 60 ms  | 10 Mbps       |
