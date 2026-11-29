//! Built-in benchmark runner (`nanoctl debug bench run`) and multi-host bench
//! server mode (`nanoctl debug bench host`).
//!
//! - `debug bench run` executes the local loopback replay suite directly from
//!   `nanoctl` / `nanoctl.exe` without requiring Rust, Bun, or a repo checkout.
//! - `debug bench host` starts the real nanoctl server in bench mode: instead
//!   of desktop capture, connected viewers receive deterministic synthetic
//!   scenes or streaming local clips over real Tailscale/WebRTC hardware and
//!   can trigger/stop timed runs from the WebUI via `/v1/bench/*`.

#[cfg(feature = "media")]
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
#[cfg(feature = "media")]
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(feature = "media")]
use anyhow::bail;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchSourceInfo {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub bucket: String,
    #[serde(skip_serializing)]
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub path: Option<PathBuf>,
    #[serde(skip_serializing)]
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub start_sec: Option<f64>,
    #[serde(skip_serializing)]
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub seconds: Option<u64>,
    #[serde(skip_serializing)]
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub width: Option<u32>,
    #[serde(skip_serializing)]
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub height: Option<u32>,
    #[serde(skip_serializing)]
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub fps: Option<u16>,
}

#[derive(Deserialize)]
struct ManifestFile {
    clips: Vec<ManifestClip>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManifestClip {
    id: Option<String>,
    path: String,
    bucket: Option<String>,
    start_sec: Option<f64>,
    seconds: Option<u64>,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<u16>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartBenchRequest {
    pub source: Option<String>,
    pub seconds: Option<u64>,
    pub fps: Option<u16>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

struct ActiveBenchRun {
    running: bool,
    generation: u64,
    source_id: String,
    width: u32,
    height: u32,
    fps: u16,
    duration_secs: u64,
    started_at: Option<Instant>,
    #[cfg(feature = "media")]
    initial_pipe: Option<HashMap<&'static str, u64>>,
    #[cfg(feature = "media")]
    initial_cpu_seconds: Option<f64>,
}

pub struct BenchHostState {
    sources: Vec<BenchSourceInfo>,
    active: Mutex<ActiveBenchRun>,
    #[cfg(feature = "media")]
    live_stats: Mutex<Option<Arc<crate::media::PipelineStats>>>,
}

const SYNTHETIC_LIST: [(&str, &str); 5] = [
    ("scroll-grid", "Scroll Grid (motion estimation)"),
    ("code-scroll", "Code Scroll (crisp text / 4:2:0)"),
    ("static-burst", "Static Burst (idle wakeup / pacer)"),
    ("noise", "Per-Pixel Noise (worst-case ceiling)"),
    ("gradient", "Dark Gradient (banding / AQ)"),
];

fn slugify(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_owned()
}

fn guess_bucket(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.contains("3d") || lower.contains("game") || lower.contains("fps") {
        "3d"
    } else if lower.contains("code") || lower.contains("ide") || lower.contains("text") {
        "text"
    } else if lower.contains("dark") || lower.contains("grad") {
        "dark"
    } else if lower.contains("desk") || lower.contains("browser") || lower.contains("scroll") {
        "desktop"
    } else {
        "mixed"
    }
}

fn is_video_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp4" | "mkv" | "mov" | "webm" | "avi" | "ts" | "y4m"
            )
        })
}

pub fn discover_corpus_sources(corpus_dir: &Path) -> Result<Vec<BenchSourceInfo>> {
    ensure!(
        corpus_dir.is_dir(),
        "corpus directory does not exist: {}",
        corpus_dir.display()
    );
    let manifest_path = corpus_dir.join("corpus.json");
    if manifest_path.is_file() {
        let text = std::fs::read_to_string(&manifest_path)
            .with_context(|| format!("cannot read {}", manifest_path.display()))?;
        let manifest: ManifestFile = serde_json::from_str(&text)
            .with_context(|| format!("invalid JSON in {}", manifest_path.display()))?;
        let mut out = Vec::new();
        for clip in manifest.clips {
            let p = PathBuf::from(&clip.path);
            let abs = if p.is_absolute() {
                p
            } else {
                corpus_dir.join(p)
            };
            ensure!(
                abs.is_file(),
                "clip not found: {} (from {})",
                abs.display(),
                manifest_path.display()
            );
            let stem = abs.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
            let id_slug = clip
                .id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| slugify(stem));
            let bucket = clip
                .bucket
                .unwrap_or_else(|| guess_bucket(&id_slug).to_owned());
            out.push(BenchSourceInfo {
                id: format!("clip:{id_slug}"),
                label: format!("{id_slug} ({bucket})"),
                kind: "clip".to_owned(),
                bucket,
                path: Some(abs),
                start_sec: clip.start_sec,
                seconds: clip.seconds,
                width: clip.width,
                height: clip.height,
                fps: clip.fps,
            });
        }
        return Ok(out);
    }

    let mut entries: Vec<PathBuf> = std::fs::read_dir(corpus_dir)?
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| p.is_file() && is_video_ext(p))
        .collect();
    entries.sort();
    let mut out = Vec::new();
    for path in entries.into_iter().take(12) {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
        let slug = slugify(stem);
        let id_slug = if slug.is_empty() {
            format!("clip-{}", out.len() + 1)
        } else {
            slug
        };
        let bucket = guess_bucket(&id_slug).to_owned();
        out.push(BenchSourceInfo {
            id: format!("clip:{id_slug}"),
            label: format!("{id_slug} ({bucket})"),
            kind: "clip".to_owned(),
            bucket,
            path: Some(path),
            start_sec: None,
            seconds: None,
            width: None,
            height: None,
            fps: None,
        });
    }
    Ok(out)
}

pub fn build_sources(
    corpus_dir: Option<&Path>,
    input_file: Option<&Path>,
) -> Result<Vec<BenchSourceInfo>> {
    let mut sources: Vec<BenchSourceInfo> = SYNTHETIC_LIST
        .iter()
        .map(|(name, label)| BenchSourceInfo {
            id: format!("synthetic:{name}"),
            label: (*label).to_owned(),
            kind: "synthetic".to_owned(),
            bucket: "synthetic".to_owned(),
            path: None,
            start_sec: None,
            seconds: None,
            width: None,
            height: None,
            fps: None,
        })
        .collect();
    if let Some(path) = input_file {
        ensure!(path.is_file(), "input clip not found: {}", path.display());
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("input");
        let slug = slugify(stem);
        sources.push(BenchSourceInfo {
            id: format!("clip:{slug}"),
            label: format!("{slug} (input)"),
            kind: "clip".to_owned(),
            bucket: guess_bucket(stem).to_owned(),
            path: Some(path.to_path_buf()),
            start_sec: None,
            seconds: None,
            width: None,
            height: None,
            fps: None,
        });
    }
    if let Some(dir) = corpus_dir {
        sources.extend(discover_corpus_sources(dir)?);
    }
    Ok(sources)
}

impl BenchHostState {
    pub fn new(
        default_scene: &str,
        corpus_dir: Option<&Path>,
        input_file: Option<&Path>,
        width: u32,
        height: u32,
        fps: u16,
    ) -> Result<Arc<Self>> {
        ensure!(
            width >= 160 && width.is_multiple_of(2) && height >= 64 && height.is_multiple_of(2),
            "dimensions must be even and >= 160x64"
        );
        let sources = build_sources(corpus_dir, input_file)?;
        let initial_source = if let Some(path) = input_file {
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("input");
            format!("clip:{}", slugify(stem))
        } else {
            let candidate =
                if default_scene.starts_with("synthetic:") || default_scene.starts_with("clip:") {
                    default_scene.to_owned()
                } else {
                    format!("synthetic:{default_scene}")
                };
            ensure!(
                sources.iter().any(|s| s.id == candidate),
                "unknown bench source '{default_scene}'"
            );
            candidate
        };
        Ok(Arc::new(Self {
            sources,
            active: Mutex::new(ActiveBenchRun {
                running: false,
                generation: 1,
                source_id: initial_source,
                width,
                height,
                fps,
                duration_secs: 15,
                started_at: None,
                #[cfg(feature = "media")]
                initial_pipe: None,
                #[cfg(feature = "media")]
                initial_cpu_seconds: None,
            }),
            #[cfg(feature = "media")]
            live_stats: Mutex::new(None),
        }))
    }

    pub fn info_json(&self) -> Value {
        let active = self.active.lock().unwrap();
        json!({
            "enabled": true,
            "running": active.running,
            "source": active.source_id,
            "width": active.width,
            "height": active.height,
            "fps": active.fps,
            "sources": self.sources,
        })
    }

    pub fn status_json(&self) -> Value {
        let active = self.active.lock().unwrap();
        let elapsed_secs = active
            .started_at
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        let live_host = self.live_host_snapshot();
        json!({
            "enabled": true,
            "running": active.running,
            "generation": active.generation,
            "source": active.source_id,
            "width": active.width,
            "height": active.height,
            "fps": active.fps,
            "durationSeconds": active.duration_secs,
            "elapsedSeconds": elapsed_secs,
            "sources": self.sources,
            "host": live_host,
        })
    }

    pub fn start(&self, req: StartBenchRequest) -> Result<Value> {
        let mut active = self.active.lock().unwrap();
        if let Some(source) = req.source {
            let resolved = if source.starts_with("synthetic:") || source.starts_with("clip:") {
                source
            } else {
                format!("synthetic:{source}")
            };
            ensure!(
                self.sources.iter().any(|s| s.id == resolved),
                "unknown bench source '{resolved}'"
            );
            active.source_id = resolved;
        }
        if let Some(w) = req.width {
            ensure!(
                w >= 160 && w.is_multiple_of(2),
                "width must be even and >= 160"
            );
            active.width = w;
        }
        if let Some(h) = req.height {
            ensure!(
                h >= 64 && h.is_multiple_of(2),
                "height must be even and >= 64"
            );
            active.height = h;
        }
        if let Some(fps) = req.fps {
            ensure!((1..=240).contains(&fps), "fps must be 1..=240");
            active.fps = fps;
        }
        active.duration_secs = req.seconds.unwrap_or(15).clamp(3, 600);
        active.running = true;
        active.generation = active.generation.wrapping_add(1);
        active.started_at = Some(Instant::now());
        #[cfg(feature = "media")]
        {
            active.initial_pipe = self
                .live_stats
                .lock()
                .unwrap()
                .as_ref()
                .map(|stats| crate::replay_bench::pipeline_stats_snapshot(stats));
            active.initial_cpu_seconds =
                crate::replay_bench::sample_process_cpu().map(|c| c.cpu_seconds);
        }
        Ok(json!({
            "running": true,
            "generation": active.generation,
            "source": active.source_id,
            "width": active.width,
            "height": active.height,
            "fps": active.fps,
            "durationSeconds": active.duration_secs,
        }))
    }

    pub fn stop(&self) -> Value {
        let mut active = self.active.lock().unwrap();
        let elapsed = active
            .started_at
            .take()
            .map(|t| t.elapsed().as_secs_f64().max(0.001))
            .unwrap_or(0.0);
        active.running = false;

        #[cfg(feature = "media")]
        let host_summary = {
            let final_pipe = self
                .live_stats
                .lock()
                .unwrap()
                .as_ref()
                .map(|s| crate::replay_bench::pipeline_stats_snapshot(s));
            let cpu_end = crate::replay_bench::sample_process_cpu().map(|c| c.cpu_seconds);
            let peak_rss_mb = crate::replay_bench::sample_peak_rss_mb();
            let cpu_percent = match (active.initial_cpu_seconds.take(), cpu_end) {
                (Some(s), Some(e)) if elapsed > 0.0 => Some(((e - s).max(0.0) / elapsed) * 100.0),
                _ => None,
            };
            let initial_pipe = active.initial_pipe.take();
            let mut delta = serde_json::Map::new();
            if let Some(end_map) = &final_pipe {
                for (k, v) in end_map {
                    let start_v = initial_pipe
                        .as_ref()
                        .and_then(|m| m.get(k))
                        .copied()
                        .unwrap_or(0);
                    delta.insert((*k).to_owned(), json!(v.saturating_sub(start_v)));
                }
            }
            let frames_encoded = delta
                .get("frames_encoded")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let backend_ns = delta.get("backend_ns").and_then(Value::as_u64).unwrap_or(0);
            let color_ns = delta
                .get("color_convert_ns")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let bytes_sent = delta.get("bytes_sent").and_then(Value::as_u64).unwrap_or(0);
            let send_kbps = if elapsed > 0.0 {
                bytes_sent as f64 * 8.0 / elapsed / 1000.0
            } else {
                0.0
            };
            json!({
                "elapsedSeconds": elapsed,
                "framesEncoded": frames_encoded,
                "encodedFps": if elapsed > 0.0 { frames_encoded as f64 / elapsed } else { 0.0 },
                "sendKbpsAvg": send_kbps,
                "avgEncodeMs": (frames_encoded > 0).then(|| backend_ns as f64 / frames_encoded as f64 / 1e6),
                "avgColorConvertMs": (frames_encoded > 0).then(|| color_ns as f64 / frames_encoded as f64 / 1e6),
                "processCpuPercent": cpu_percent,
                "peakRssMb": peak_rss_mb,
                "pipeline": delta,
            })
        };

        #[cfg(not(feature = "media"))]
        let host_summary = json!({
            "elapsedSeconds": elapsed,
        });

        json!({
            "running": false,
            "source": active.source_id,
            "width": active.width,
            "height": active.height,
            "fps": active.fps,
            "host": host_summary,
        })
    }

    fn live_host_snapshot(&self) -> Value {
        #[cfg(feature = "media")]
        {
            use std::sync::atomic::Ordering;
            if let Some(stats) = self.live_stats.lock().unwrap().as_ref() {
                return json!({
                    "connected": true,
                    "framesEncoded": stats.frames_encoded.load(Ordering::Relaxed),
                    "sendKbps": stats.send_kbps.load(Ordering::Relaxed),
                    "targetKbps": stats.target_kbps.load(Ordering::Relaxed),
                    "targetFps": stats.target_fps.load(Ordering::Relaxed),
                    "encodedWidth": stats.encoded_width.load(Ordering::Relaxed),
                    "encodedHeight": stats.encoded_height.load(Ordering::Relaxed),
                });
            }
        }
        json!({ "connected": false })
    }

    #[cfg(feature = "media")]
    fn find_source(&self, id: &str) -> Option<BenchSourceInfo> {
        self.sources.iter().find(|s| s.id == id).cloned()
    }
}

#[cfg(feature = "media")]
pub fn spawn_host_media(
    peer: &crate::rtc::HostPeer,
    config: &crate::config::AgentConfig,
    bench: Arc<BenchHostState>,
) -> crate::media::VideoPipeline {
    let (init_w, init_h, init_fps) = {
        let a = bench.active.lock().unwrap();
        (a.width, a.height, a.fps)
    };
    let (pipeline, feeder) = crate::media::spawn_video_injected(
        peer.video_track(),
        peer.video_data_channel(),
        peer.keyframe_requests(),
        peer.link_feedback(),
        peer.video_network_sender(),
        peer.viewer_limits(),
        peer.display_selection(),
        peer.display_selection_feedback_sender(),
        peer.connection_state(),
        crate::media::VideoQuality {
            max_bitrate_kbps: config.quality.max_bitrate_kbps,
            max_fps: init_fps,
            max_width: config.quality.max_width.max(init_w),
            max_height: config.quality.max_height.max(init_h),
            latency_mode: config.quality.latency_mode,
            encoder_preference: config.quality.encoder,
            codec: peer.video_codec(),
            h264_high: peer.h264_high(),
        },
        init_w,
        init_h,
    );
    *bench.live_stats.lock().unwrap() = Some(pipeline.stats.clone());

    let _ = std::thread::Builder::new()
        .name("nanoctl-bench-host-feeder".into())
        .spawn(move || {
            run_live_feeder(bench, feeder);
        });
    pipeline
}

#[cfg(feature = "media")]
fn run_live_feeder(bench: Arc<BenchHostState>, feeder: crate::media::FrameFeeder) {
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let mut current_gen = 0u64;
    let mut active_scene = crate::replay_bench::SyntheticScene::ScrollGrid;
    let mut active_w = 1280u32;
    let mut active_h = 720u32;
    let mut active_fps = 60u16;
    let mut clip_child: Option<std::process::Child> = None;
    let mut clip_reader: Option<crate::replay_bench::Y4mReader<std::process::ChildStdout>> = None;
    let mut raw_y4m_reader: Option<(PathBuf, crate::replay_bench::Y4mReader<std::fs::File>)> = None;
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let mut frame_id = 1u32;
    let mut origin = Instant::now();
    let mut tick = 0u32;

    loop {
        let (generation, source_id, w, h, fps) = {
            let a = bench.active.lock().unwrap();
            (a.generation, a.source_id.clone(), a.width, a.height, a.fps)
        };
        if generation != current_gen {
            current_gen = generation;
            active_w = w;
            active_h = h;
            active_fps = fps.max(1);
            origin = Instant::now();
            tick = 0;
            if let Some(mut child) = clip_child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            clip_reader = None;
            raw_y4m_reader = None;

            if let Some(scene_name) = source_id.strip_prefix("synthetic:") {
                active_scene = crate::replay_bench::SyntheticScene::parse(scene_name)
                    .unwrap_or(crate::replay_bench::SyntheticScene::ScrollGrid);
            } else if let Some(src) = bench.find_source(&source_id)
                && let Some(path) = src.path
            {
                let is_y4m = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("y4m"));
                if is_y4m {
                    if let Ok(file) = std::fs::File::open(&path)
                        && let Ok(reader) = crate::replay_bench::Y4mReader::new(file)
                    {
                        active_w = reader.width as u32;
                        active_h = reader.height as u32;
                        raw_y4m_reader = Some((path, reader));
                    }
                } else {
                    let vf = format!(
                        "fps={active_fps},scale={active_w}:{active_h}:force_original_aspect_ratio=decrease,pad={active_w}:{active_h}:(ow-iw)/2:(oh-ih)/2:black,setsar=1"
                    );
                    let mut cmd = Command::new("ffmpeg");
                    cmd.args(["-hide_banner", "-loglevel", "error", "-stream_loop", "-1"]);
                    if let Some(start) = src.start_sec
                        && start > 0.0
                    {
                        cmd.args(["-ss", &start.to_string()]);
                    }
                    cmd.arg("-i")
                        .arg(&path)
                        .args([
                            "-an",
                            "-sn",
                            "-dn",
                            "-vf",
                            &vf,
                            "-pix_fmt",
                            "yuv420p",
                            "-f",
                            "yuv4mpegpipe",
                            "-",
                        ])
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null());
                    if let Ok(mut child) = cmd.spawn()
                        && let Some(stdout) = child.stdout.take()
                        && let Ok(reader) = crate::replay_bench::Y4mReader::new(stdout)
                    {
                        clip_child = Some(child);
                        clip_reader = Some(reader);
                    }
                }
            }
        }

        let mut rgba = if let Some(reader) = clip_reader.as_mut() {
            match reader.next_frame() {
                Ok(Some(i420)) => i420.to_rgba().unwrap_or_else(|_| {
                    crate::replay_bench::render_synthetic(
                        active_scene,
                        active_w as usize,
                        active_h as usize,
                        active_fps,
                        frame_id,
                        &mut rng,
                    )
                }),
                _ => crate::replay_bench::render_synthetic(
                    active_scene,
                    active_w as usize,
                    active_h as usize,
                    active_fps,
                    frame_id,
                    &mut rng,
                ),
            }
        } else if let Some((path, reader)) = raw_y4m_reader.as_mut() {
            match reader.next_frame() {
                Ok(Some(i420)) => i420.to_rgba().unwrap_or_default(),
                Ok(None) => {
                    if let Ok(file) = std::fs::File::open(path.as_path())
                        && let Ok(fresh) = crate::replay_bench::Y4mReader::new(file)
                    {
                        *reader = fresh;
                    }
                    continue;
                }
                Err(_) => continue,
            }
        } else {
            crate::replay_bench::render_synthetic(
                active_scene,
                active_w as usize,
                active_h as usize,
                active_fps,
                frame_id,
                &mut rng,
            )
        };

        crate::replay_bench::stamp_tag_rgba(
            &mut rgba,
            active_w as usize,
            active_h as usize,
            frame_id,
        );
        if !feeder.push_rgba(active_w, active_h, rgba) {
            break;
        }
        frame_id = frame_id.wrapping_add(1).max(1);
        tick = tick.wrapping_add(1);
        let interval = Duration::from_secs_f64(1.0 / f64::from(active_fps));
        let due = origin + interval.saturating_mul(tick);
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }

    if let Some(mut child) = clip_child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    feeder.finish();
}

#[cfg(feature = "media")]
#[derive(Clone, Copy)]
struct ProfileSpec {
    name: &'static str,
    loss_ppm: u64,
    reorder_ppm: u64,
    jitter_ms: u64,
    bandwidth_kbps: u64,
    bitrate_ceiling_kbps: u32,
}

#[cfg(feature = "media")]
fn profile_by_name(name: &str) -> Result<ProfileSpec> {
    match name {
        "lan" => Ok(ProfileSpec {
            name: "lan",
            loss_ppm: 0,
            reorder_ppm: 0,
            jitter_ms: 0,
            bandwidth_kbps: 0,
            bitrate_ceiling_kbps: 20_000,
        }),
        "wifi" => Ok(ProfileSpec {
            name: "wifi",
            loss_ppm: 5_000,
            reorder_ppm: 10_000,
            jitter_ms: 15,
            bandwidth_kbps: 25_000,
            bitrate_ceiling_kbps: 20_000,
        }),
        "constrained" => Ok(ProfileSpec {
            name: "constrained",
            loss_ppm: 20_000,
            reorder_ppm: 20_000,
            jitter_ms: 40,
            bandwidth_kbps: 6_000,
            bitrate_ceiling_kbps: 12_000,
        }),
        "burst-loss" => Ok(ProfileSpec {
            name: "burst-loss",
            loss_ppm: 50_000,
            reorder_ppm: 80_000,
            jitter_ms: 60,
            bandwidth_kbps: 10_000,
            bitrate_ceiling_kbps: 12_000,
        }),
        other => bail!(
            "unknown network profile '{other}' (expected lan, wifi, constrained, or burst-loss)"
        ),
    }
}

#[cfg(feature = "media")]
#[allow(clippy::too_many_arguments)]
pub fn run_standalone_suite(
    suite: &str,
    profiles_arg: Option<&str>,
    scene_arg: Option<&str>,
    input_arg: Option<&Path>,
    corpus_dir: Option<&Path>,
    clips_only: bool,
    seconds_override: Option<u64>,
    warmup_seconds: u64,
    width: u32,
    height: u32,
    fps: u16,
    encoder: &str,
    codec: &str,
    latency_mode: &str,
    transport: &str,
    no_quality: bool,
    label: &str,
    out_path: Option<&Path>,
    json_out: bool,
) -> Result<()> {
    use std::process::{Command, Stdio};

    let (default_scenes, default_profiles, default_seconds): (Vec<&str>, Vec<&str>, u64) =
        match suite {
            "quick" => (
                vec!["scroll-grid", "code-scroll", "noise"],
                vec!["lan", "wifi"],
                6,
            ),
            "full" => (
                vec![
                    "scroll-grid",
                    "code-scroll",
                    "static-burst",
                    "noise",
                    "gradient",
                ],
                vec!["lan", "wifi", "constrained", "burst-loss"],
                10,
            ),
            "stress" => (
                vec!["noise", "static-burst"],
                vec!["constrained", "burst-loss"],
                10,
            ),
            other => bail!("unknown suite '{other}' (expected quick, full, or stress)"),
        };

    let profiles: Vec<ProfileSpec> = match profiles_arg {
        Some(raw) => raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(profile_by_name)
            .collect::<Result<Vec<_>>>()?,
        None => default_profiles
            .into_iter()
            .map(profile_by_name)
            .collect::<Result<Vec<_>>>()?,
    };
    let seconds = seconds_override.unwrap_or(default_seconds);

    let mut cases: Vec<BenchSourceInfo> = Vec::new();
    if let Some(path) = input_arg {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("input");
        cases.push(BenchSourceInfo {
            id: format!("clip:{}", slugify(stem)),
            label: stem.to_owned(),
            kind: "clip".to_owned(),
            bucket: guess_bucket(stem).to_owned(),
            path: Some(path.to_path_buf()),
            start_sec: None,
            seconds: None,
            width: None,
            height: None,
            fps: None,
        });
    } else {
        if !clips_only {
            let scene_names: Vec<&str> = match scene_arg {
                Some(raw) => raw
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect(),
                None => default_scenes,
            };
            for name in scene_names {
                crate::replay_bench::SyntheticScene::parse(name)?;
                cases.push(BenchSourceInfo {
                    id: format!("synthetic:{name}"),
                    label: name.to_owned(),
                    kind: "synthetic".to_owned(),
                    bucket: "synthetic".to_owned(),
                    path: None,
                    start_sec: None,
                    seconds: None,
                    width: None,
                    height: None,
                    fps: None,
                });
            }
        }
        if let Some(dir) = corpus_dir {
            cases.extend(discover_corpus_sources(dir)?);
        }
    }
    ensure!(!cases.is_empty(), "no benchmark cases selected");

    let exe = std::env::current_exe().context("cannot determine nanoctl executable path")?;
    let mut results = Vec::new();

    for profile in &profiles {
        for case in &cases {
            let case_seconds = case.seconds.unwrap_or(seconds);
            let case_w = case.width.unwrap_or(width);
            let case_h = case.height.unwrap_or(height);
            let case_fps = case.fps.unwrap_or(fps);
            eprintln!("[{label}] {} @ {}...", case.id, profile.name);

            let mut cmd = Command::new(&exe);
            cmd.arg("replay-bench")
                .args(["--seconds", &case_seconds.to_string()])
                .args(["--warmup-seconds", &warmup_seconds.to_string()])
                .args(["--fps", &case_fps.to_string()])
                .args(["--bitrate-kbps", &profile.bitrate_ceiling_kbps.to_string()])
                .args(["--encoder", encoder])
                .args(["--codec", codec])
                .args(["--latency-mode", latency_mode])
                .args(["--transport", transport])
                .arg("--json")
                .env(
                    "RUST_LOG",
                    std::env::var("RUST_LOG").unwrap_or_else(|_| "error".into()),
                )
                .env("NANOCTL_TEST_VIDEO_LOSS_PPM", profile.loss_ppm.to_string())
                .env(
                    "NANOCTL_TEST_VIDEO_REORDER_PPM",
                    profile.reorder_ppm.to_string(),
                )
                .env(
                    "NANOCTL_TEST_VIDEO_JITTER_MS",
                    profile.jitter_ms.to_string(),
                )
                .env(
                    "NANOCTL_TEST_VIDEO_BANDWIDTH_KBPS",
                    profile.bandwidth_kbps.to_string(),
                );
            if no_quality {
                cmd.arg("--no-quality");
            }

            let mut ffmpeg_child: Option<std::process::Child> = None;
            if let Some(scene) = case.id.strip_prefix("synthetic:") {
                cmd.args([
                    "--scene",
                    scene,
                    "--width",
                    &case_w.to_string(),
                    "--height",
                    &case_h.to_string(),
                ])
                .stdin(Stdio::null());
            } else if let Some(path) = &case.path {
                let is_y4m = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("y4m"));
                if is_y4m {
                    cmd.arg("--input").arg(path).stdin(Stdio::null());
                } else {
                    let vf = format!(
                        "fps={case_fps},scale={case_w}:{case_h}:force_original_aspect_ratio=decrease,pad={case_w}:{case_h}:(ow-iw)/2:(oh-ih)/2:black,setsar=1"
                    );
                    let mut ff = Command::new("ffmpeg");
                    ff.args(["-hide_banner", "-loglevel", "error", "-stream_loop", "-1"]);
                    if let Some(start) = case.start_sec
                        && start > 0.0
                    {
                        ff.args(["-ss", &start.to_string()]);
                    }
                    ff.arg("-i")
                        .arg(path)
                        .args([
                            "-t",
                            &(case_seconds + warmup_seconds + 2).to_string(),
                            "-an",
                            "-sn",
                            "-dn",
                            "-vf",
                            &vf,
                            "-pix_fmt",
                            "yuv420p",
                            "-f",
                            "yuv4mpegpipe",
                            "-",
                        ])
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::inherit());
                    let mut child = ff.spawn().context(
                        "cannot run ffmpeg (install ffmpeg on PATH to stream MP4/MKV clips)",
                    )?;
                    let stdout = child.stdout.take().context("ffmpeg stdout unavailable")?;
                    cmd.args(["--input", "-"]).stdin(Stdio::from(stdout));
                    ffmpeg_child = Some(child);
                }
            }

            let output = cmd.output().context("failed to run nanoctl replay-bench")?;
            if let Some(mut ff) = ffmpeg_child {
                let _ = ff.kill();
                let _ = ff.wait();
            }
            ensure!(
                output.status.success(),
                "replay-bench failed for {} @ {}: {}",
                case.id,
                profile.name,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            let report: Value = serde_json::from_slice(&output.stdout)
                .context("invalid JSON returned by replay-bench")?;
            results.push(json!({
                "caseId": case.id,
                "bucket": case.bucket,
                "sourceKind": case.kind,
                "profile": profile.name,
                "report": report,
            }));
        }
    }

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let suite_report = json!({
        "schemaVersion": 1,
        "label": label,
        "createdAt": format!("unix:{now_secs}"),
        "gitCommit": Value::Null,
        "host": {
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "cpus": std::thread::available_parallelism().map(usize::from).unwrap_or(1),
        },
        "binary": exe.display().to_string(),
        "results": results,
    });

    if let Some(path) = out_path {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&suite_report)?),
        )?;
        eprintln!("Saved report: {}", path.display());
    }

    if json_out {
        println!("{}", serde_json::to_string_pretty(&suite_report)?);
    } else {
        println!("## Benchmark Run: {label}");
        println!();
        println!(
            "| Case | Net | e2e p50/p99 | SSIM p50/p05 | PSNR p50/p05 | Wire Mbps | FPS | Stalls | KF |"
        );
        println!("| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |");
        let fmt = |v: Option<f64>, d: usize| v.map_or_else(|| "n/a".into(), |x| format!("{x:.d$}"));
        for item in results {
            let r = &item["report"];
            println!(
                "| {} | {} | {}/{}ms | {}/{} | {}/{}dB | {:.2} | {:.1} | {} | {} |",
                item["caseId"].as_str().unwrap_or("?"),
                item["profile"].as_str().unwrap_or("?"),
                fmt(r["latency"]["e2e_ms"]["p50"].as_f64(), 1),
                fmt(r["latency"]["e2e_ms"]["p99"].as_f64(), 1),
                fmt(r["quality"]["ssim"]["p50"].as_f64(), 4),
                fmt(r["quality"]["ssim"]["p05"].as_f64(), 4),
                fmt(r["quality"]["psnr_db"]["p50"].as_f64(), 1),
                fmt(r["quality"]["psnr_db"]["p05"].as_f64(), 1),
                r["bitrate"]["wire_mbps_avg"].as_f64().unwrap_or(0.0),
                r["delivery"]["delivered_fps"].as_f64().unwrap_or(0.0),
                r["delivery"]["stalls_gt_50ms"].as_u64().unwrap_or(0),
                r["delivery"]["keyframes_received"].as_u64().unwrap_or(0),
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bench_host_discovers_sources_and_runs_start_stop_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("3dmark-demo.mp4"), b"fake").unwrap();
        std::fs::write(dir.path().join("ide-scroll.mkv"), b"fake").unwrap();

        let state =
            BenchHostState::new("scroll-grid", Some(dir.path()), None, 1280, 720, 60).unwrap();
        let info = state.info_json();
        assert_eq!(info["enabled"], true);
        assert_eq!(info["running"], false);
        assert_eq!(info["source"], "synthetic:scroll-grid");
        let sources = info["sources"].as_array().unwrap();
        assert!(sources.iter().any(|s| s["id"] == "clip:3dmark-demo"));
        assert!(sources.iter().any(|s| s["id"] == "clip:ide-scroll"));

        let started = state
            .start(StartBenchRequest {
                source: Some("clip:3dmark-demo".into()),
                seconds: Some(12),
                fps: Some(60),
                width: None,
                height: None,
            })
            .unwrap();
        assert_eq!(started["running"], true);
        assert_eq!(started["source"], "clip:3dmark-demo");

        assert!(
            state
                .start(StartBenchRequest {
                    source: Some("clip:does-not-exist".into()),
                    seconds: None,
                    fps: None,
                    width: None,
                    height: None,
                })
                .is_err()
        );

        let stopped = state.stop();
        assert_eq!(stopped["running"], false);
        assert_eq!(stopped["source"], "clip:3dmark-demo");
    }
}
