//! Exercise the real encoder without applying Labs or changing a running host.
use super::*;
use crate::bench_content::{BenchScene, SceneKind};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1080;
const FPS: u16 = 60;
const FRAMES: usize = 180;
const WARMUP: usize = 30;

fn scene(kind: SceneKind) -> BenchScene {
    BenchScene::new(kind, WIDTH as usize, HEIGHT as usize, 1)
}

pub(crate) fn compare(
    mode: LatencyMode,
    kbps: u32,
    events: bool,
    ffmpeg: Option<&Path>,
) -> Result<()> {
    println!("NVENC AV1 1080p60 · {mode:?} · {kbps} kbps · {FRAMES} frames per run");
    println!("Lower encode times and smaller bursts are better. Higher SSIM is better.");
    if ffmpeg.is_none() {
        println!("Add --ffmpeg ffmpeg.exe to measure decoded picture similarity.");
    }
    for (kind, order) in [
        (SceneKind::Gaming, [false, true]),
        (SceneKind::TextScroll, [true, false]),
    ] {
        for lab in order {
            let options = SessionOptions {
                quality: lab && !events,
                events: lab && events,
                ..Default::default()
            };
            let mut encoder = WindowsNvencEncoder::open(
                VideoCodec::Av1,
                false,
                kbps,
                FPS,
                mode,
                (WIDTH, HEIGHT),
                options,
            )?;
            anyhow::ensure!(
                encoder.options == options,
                "driver rejected the NVENC AV1 Lab"
            );
            let mut content = scene(kind);
            let mut cycles = 0u64;
            let mut times = Vec::new();
            let mut sizes = Vec::new();
            let mut stream = Vec::new();
            for index in 0..FRAMES {
                let image = RgbaFrame::from_raw(WIDTH, HEIGHT, content.next_frame()).unwrap();
                encoder.upload_cpu(&image, PixelFormat::Rgba)?;
                let before = unsafe { nanoctl_win_nvenc_thread_cycles() };
                let start = Instant::now();
                let mut frame = encoder.encode_registered_surface(WIDTH, HEIGHT)?;
                let ms = start.elapsed().as_secs_f64() * 1000.0;
                let after = unsafe { nanoctl_win_nvenc_thread_cycles() };
                let info = crate::codec::prepare_av1_access_unit(&mut frame.bytes)?;
                anyhow::ensure!(info.frames == 1, "expected one AV1 picture per input");
                if index == 0 {
                    crate::codec::validate_initial_access_unit(VideoCodec::Av1, &frame.bytes)?;
                }
                if index >= WARMUP {
                    anyhow::ensure!(
                        before != 0 && after >= before,
                        "thread cycle counter unavailable"
                    );
                    cycles += after - before;
                    times.push(ms);
                    sizes.push(frame.bytes.len());
                }
                if ffmpeg.is_some() {
                    // The raw OBU demuxer needs a boundary even when NVENC omits it.
                    if info.temporal_delimiter_end == 0 {
                        stream.extend_from_slice(&[0x12, 0]);
                    }
                    stream.extend_from_slice(&frame.bytes);
                }
                encoder.recycle_output_buffer(frame.bytes);
            }
            drop(encoder);
            times.sort_unstable_by(f64::total_cmp);
            sizes.sort_unstable();
            let p95 = (times.len() * 95).div_ceil(100) - 1;
            let rate = sizes.iter().sum::<usize>() as f64 * 8.0 * f64::from(FPS)
                / sizes.len() as f64
                / 1000.0;
            let label = if !lab {
                "Standard"
            } else if events {
                "Events"
            } else {
                "Quality Lab"
            };
            let cycles = cycles / times.len() as u64;
            let score = match ffmpeg {
                Some(exe) => format!(" · SSIM {:.5}", similarity(exe, kind, &stream)?),
                None => String::new(),
            };
            println!(
                "{kind:?} {label} · encode p50 {:.2} ms p95 {:.2} ms · {cycles} thread cycles/frame · {rate:.0} kbps · p95 frame {} bytes{score}",
                times[times.len() / 2],
                times[p95],
                sizes[p95]
            );
        }
    }
    Ok(())
}

// Replay the same uncompressed NV12 frames, outside the timed encode pass.
fn similarity(exe: &Path, kind: SceneKind, stream: &[u8]) -> Result<f64> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("video.obu"), stream)?;
    // Raw inputs default to 25 fps. Some FFmpeg versions carry that rate
    // through SSIM and round multiple 60 Hz frames to the same output DTS.
    let fps = FPS.to_string();
    let filter = format!(
        "[0:v]settb=1/{FPS},setpts=N[a];[1:v]settb=1/{FPS},setpts=N[b];[a][b]ssim=stats_file=scores:shortest=1"
    );
    let mut child = Command::new(exe)
        .current_dir(dir.path())
        .args(["-v", "error", "-xerror"])
        .args(["-f", "obu", "-framerate", &fps, "-i", "video.obu"])
        .args(["-f", "rawvideo", "-pixel_format", "nv12"])
        .args([
            "-video_size",
            "1920x1080",
            "-framerate",
            &fps,
            "-i",
            "pipe:0",
        ])
        .args(["-filter_complex", &filter, "-r", &fps, "-f", "null", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .context("could not start FFmpeg for AV1 quality scoring")?;
    let feed = (|| -> Result<()> {
        let mut input = child.stdin.take().unwrap();
        let mut reference = scene(kind);
        let mut nv12 = vec![0; (WIDTH * HEIGHT * 3 / 2) as usize];
        for _ in 0..FRAMES {
            crate::nv12::pixels_to_nv12_slice(
                reference.next_frame(),
                WIDTH,
                HEIGHT,
                PixelFormat::Rgba,
                &mut nv12,
            )?;
            input.write_all(&nv12)?;
        }
        Ok(())
    })();
    anyhow::ensure!(
        child.wait()?.success(),
        "FFmpeg failed to score the AV1 stream"
    );
    feed?;
    let scores = std::fs::read_to_string(dir.path().join("scores"))?;
    let values: Vec<f64> = scores
        .split_whitespace()
        .filter_map(|s| s.strip_prefix("All:"))
        .map(str::parse)
        .collect::<Result<_, _>>()?;
    anyhow::ensure!(values.len() == FRAMES, "incomplete AV1 quality comparison");
    Ok(values[WARMUP..].iter().sum::<f64>() / (FRAMES - WARMUP) as f64)
}
