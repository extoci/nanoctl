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
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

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

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveBenchReportRequest {
    pub session_id: Option<String>,
    pub batch_index: Option<usize>,
    pub batch_total: Option<usize>,
    pub source: String,
    pub duration_seconds: u64,
    pub host_name: Option<String>,
    pub created_at: Option<String>,
    pub client: Value,
    #[serde(default)]
    pub client_samples: Vec<Value>,
    pub client_info: Option<Value>,
    pub host: Value,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadCorpusRequest {
    pub path: String,
    pub max_clips: Option<usize>,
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
    switch_latency_ms: Option<u64>,
    sampler_stop: Option<Arc<AtomicBool>>,
    #[cfg(feature = "media")]
    initial_pipe: Option<HashMap<&'static str, u64>>,
    #[cfg(feature = "media")]
    initial_cpu_seconds: Option<f64>,
}

pub struct BenchHostState {
    sources: Mutex<Vec<BenchSourceInfo>>,
    corpus_dir: Mutex<Option<PathBuf>>,
    max_clips: Option<usize>,
    out_dir: PathBuf,
    active: Mutex<ActiveBenchRun>,
    ready_generation: Arc<AtomicU64>,
    last_source_error: Arc<Mutex<Option<(u64, String)>>>,
    timeline: Arc<Mutex<Vec<Value>>>,
    report_lock: Mutex<()>,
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
                "mp4"
                    | "mkv"
                    | "mov"
                    | "webm"
                    | "avi"
                    | "ts"
                    | "m2ts"
                    | "m4v"
                    | "flv"
                    | "wmv"
                    | "mpg"
                    | "mpeg"
                    | "y4m"
            )
        })
}

const DEFAULT_MAX_CORPUS_CLIPS: usize = 256;
const MAX_CORPUS_SCAN_DEPTH: usize = 8;

fn collect_video_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> Result<()> {
    if depth > MAX_CORPUS_SCAN_DEPTH {
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("cannot read directory {}", dir.display()))?
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            // Best-effort descent into subfolders so one unreadable folder does
            // not abort discovery for the rest of a gaming clips directory.
            let _ = collect_video_files(&path, depth + 1, out);
        } else if path.is_file() && is_video_ext(&path) {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
pub fn discover_corpus_sources(corpus_dir: &Path) -> Result<Vec<BenchSourceInfo>> {
    discover_corpus_sources_limited(corpus_dir, Some(DEFAULT_MAX_CORPUS_CLIPS))
}

pub fn discover_corpus_sources_limited(
    corpus_dir: &Path,
    max_clips: Option<usize>,
) -> Result<Vec<BenchSourceInfo>> {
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

    let mut entries = Vec::new();
    collect_video_files(corpus_dir, 0, &mut entries)?;
    entries.sort();
    let limit = match max_clips {
        Some(0) => usize::MAX,
        Some(n) => n,
        None => DEFAULT_MAX_CORPUS_CLIPS,
    };
    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();
    for path in entries.into_iter().take(limit) {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
        let rel_parent = path
            .strip_prefix(corpus_dir)
            .ok()
            .and_then(Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_string_lossy().replace('\\', "/"));
        let slug_source = match &rel_parent {
            Some(dir_name) => format!("{dir_name}-{stem}"),
            None => stem.to_owned(),
        };
        let slug = slugify(&slug_source);
        let base_slug = if slug.is_empty() {
            format!("clip-{}", out.len() + 1)
        } else {
            slug
        };
        let mut id_slug = base_slug.clone();
        let mut suffix = 2usize;
        while !seen_ids.insert(id_slug.clone()) {
            id_slug = format!("{base_slug}-{suffix}");
            suffix += 1;
        }
        let bucket = guess_bucket(&slug_source).to_owned();
        let label = match &rel_parent {
            Some(dir_name) => format!("{dir_name} / {stem} ({bucket})"),
            None => format!("{id_slug} ({bucket})"),
        };
        out.push(BenchSourceInfo {
            id: format!("clip:{id_slug}"),
            label,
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

pub fn build_sources_limited(
    corpus_dir: Option<&Path>,
    input_file: Option<&Path>,
    max_clips: Option<usize>,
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
        if path.is_dir() {
            sources.extend(discover_corpus_sources_limited(path, max_clips)?);
        } else {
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
    }
    if let Some(dir) = corpus_dir {
        sources.extend(discover_corpus_sources_limited(dir, max_clips)?);
    }
    Ok(sources)
}

impl BenchHostState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        default_scene: &str,
        corpus_dir: Option<&Path>,
        input_file: Option<&Path>,
        out_dir: Option<&Path>,
        max_clips: Option<usize>,
        width: u32,
        height: u32,
        fps: u16,
    ) -> Result<Arc<Self>> {
        ensure!(
            width >= 160 && width.is_multiple_of(2) && height >= 64 && height.is_multiple_of(2),
            "dimensions must be even and >= 160x64"
        );
        let sources = build_sources_limited(corpus_dir, input_file, max_clips)?;
        let initial_corpus_dir = corpus_dir
            .map(Path::to_path_buf)
            .or_else(|| input_file.filter(|p| p.is_dir()).map(Path::to_path_buf));
        let initial_source = if let Some(path) = input_file.filter(|p| p.is_file()) {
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
        let resolved_out_dir = out_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("nanoctl-bench-results"));
        Ok(Arc::new(Self {
            sources: Mutex::new(sources),
            corpus_dir: Mutex::new(initial_corpus_dir),
            max_clips,
            out_dir: resolved_out_dir,
            active: Mutex::new(ActiveBenchRun {
                running: false,
                generation: 1,
                source_id: initial_source,
                width,
                height,
                fps,
                duration_secs: 15,
                started_at: None,
                switch_latency_ms: None,
                sampler_stop: None,
                #[cfg(feature = "media")]
                initial_pipe: None,
                #[cfg(feature = "media")]
                initial_cpu_seconds: None,
            }),
            ready_generation: Arc::new(AtomicU64::new(0)),
            last_source_error: Arc::new(Mutex::new(None)),
            timeline: Arc::new(Mutex::new(Vec::new())),
            report_lock: Mutex::new(()),
            #[cfg(feature = "media")]
            live_stats: Mutex::new(None),
        }))
    }

    pub fn out_dir(&self) -> &Path {
        &self.out_dir
    }

    pub fn clip_count(&self) -> usize {
        self.sources
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.kind == "clip")
            .count()
    }

    pub fn info_json(&self) -> Value {
        let active = self.active.lock().unwrap();
        let sources = self.sources.lock().unwrap().clone();
        let corpus_dir = self
            .corpus_dir
            .lock()
            .unwrap()
            .as_ref()
            .map(|p| p.display().to_string());
        json!({
            "enabled": true,
            "running": active.running,
            "source": active.source_id,
            "width": active.width,
            "height": active.height,
            "fps": active.fps,
            "outDir": self.out_dir.display().to_string(),
            "corpusDir": corpus_dir,
            "sources": sources,
        })
    }

    pub fn status_json(&self) -> Value {
        let active = self.active.lock().unwrap();
        let sources = self.sources.lock().unwrap().clone();
        let corpus_dir = self
            .corpus_dir
            .lock()
            .unwrap()
            .as_ref()
            .map(|p| p.display().to_string());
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
            "outDir": self.out_dir.display().to_string(),
            "corpusDir": corpus_dir,
            "durationSeconds": active.duration_secs,
            "elapsedSeconds": elapsed_secs,
            "sources": sources,
            "host": live_host,
        })
    }

    pub fn load_corpus(&self, req: LoadCorpusRequest) -> Result<Value> {
        let trimmed = req.path.trim().trim_matches('"');
        ensure!(!trimmed.is_empty(), "corpus folder path cannot be empty");
        let dir = PathBuf::from(trimmed);
        let limit = req.max_clips.or(self.max_clips);
        let new_sources = if dir.is_dir() {
            build_sources_limited(Some(&dir), None, limit)?
        } else if dir.is_file() {
            build_sources_limited(None, Some(&dir), limit)?
        } else {
            anyhow::bail!("folder or clip does not exist on host: {}", dir.display());
        };
        let clip_count = new_sources.iter().filter(|s| s.kind == "clip").count();
        *self.sources.lock().unwrap() = new_sources.clone();
        *self.corpus_dir.lock().unwrap() = Some(dir.clone());
        tracing::info!(
            target: "nanoctl::status",
            corpus = %dir.display(),
            clips = clip_count,
            "Reloaded bench corpus folder"
        );
        Ok(json!({
            "corpusDir": dir.display().to_string(),
            "clipCount": clip_count,
            "sources": new_sources,
        }))
    }

    fn prepare_start(&self, req: StartBenchRequest) -> Result<u64> {
        let sources = self.sources.lock().unwrap();
        let mut active = self.active.lock().unwrap();
        if let Some(prev_stop) = active.sampler_stop.take() {
            prev_stop.store(true, Ordering::Release);
        }
        if let Some(source) = req.source {
            let resolved = if source.starts_with("synthetic:") || source.starts_with("clip:") {
                source
            } else {
                format!("synthetic:{source}")
            };
            ensure!(
                sources.iter().any(|s| s.id == resolved),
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
        active.running = false;
        active.started_at = None;
        active.switch_latency_ms = None;
        active.generation = active.generation.wrapping_add(1);
        *self.last_source_error.lock().unwrap() = None;
        Ok(active.generation)
    }

    fn begin_measurement_window(&self, switch_latency_ms: Option<u64>) -> Value {
        let mut active = self.active.lock().unwrap();
        active.running = true;
        let started_at = Instant::now();
        active.started_at = Some(started_at);
        active.switch_latency_ms = switch_latency_ms;
        self.timeline.lock().unwrap().clear();

        #[cfg(feature = "media")]
        {
            let stats_opt = self.live_stats.lock().unwrap().clone();
            let initial_pipe = stats_opt
                .as_ref()
                .map(|stats| crate::replay_bench::pipeline_stats_snapshot(stats));
            let initial_cpu = crate::replay_bench::sample_process_cpu().map(|c| c.cpu_seconds);
            active.initial_pipe = initial_pipe.clone();
            active.initial_cpu_seconds = initial_cpu;

            if let (Some(stats), Ok(handle)) = (stats_opt, tokio::runtime::Handle::try_current()) {
                let stop_flag = Arc::new(AtomicBool::new(false));
                active.sampler_stop = Some(stop_flag.clone());
                let timeline = self.timeline.clone();
                handle.spawn(async move {
                    let mut prev_pipe = initial_pipe
                        .unwrap_or_else(|| crate::replay_bench::pipeline_stats_snapshot(&stats));
                    let mut prev_cpu = initial_cpu;
                    let mut prev_at = started_at;
                    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1));
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    // Skip the immediate 0ms tick so sample #1 is at ~1s.
                    ticker.tick().await;
                    while !stop_flag.load(Ordering::Acquire) {
                        ticker.tick().await;
                        if stop_flag.load(Ordering::Acquire) {
                            break;
                        }
                        let now = Instant::now();
                        let dt = now.duration_since(prev_at).as_secs_f64().max(0.001);
                        let t_sec = (now.duration_since(started_at).as_secs_f64() * 10.0).round()
                            / 10.0;
                        let cur_pipe = crate::replay_bench::pipeline_stats_snapshot(&stats);
                        let delta = |key: &'static str| -> u64 {
                            cur_pipe
                                .get(&key)
                                .copied()
                                .unwrap_or(0)
                                .saturating_sub(prev_pipe.get(&key).copied().unwrap_or(0))
                        };
                        let bytes = delta("bytes_sent");
                        let frames = delta("frames_encoded");
                        let backend_ns = delta("backend_ns");
                        let cur_cpu =
                            crate::replay_bench::sample_process_cpu().map(|c| c.cpu_seconds);
                        let cpu_percent = match (prev_cpu, cur_cpu) {
                            (Some(a), Some(b)) => Some(((b - a).max(0.0) / dt) * 100.0),
                            _ => None,
                        };
                        let rss_mb = crate::replay_bench::sample_current_rss_mb();
                        let point = json!({
                            "tSec": t_sec,
                            "sendKbps": bytes as f64 * 8.0 / dt / 1000.0,
                            "targetKbps": stats.target_kbps.load(Ordering::Relaxed),
                            "targetFps": stats.target_fps.load(Ordering::Relaxed),
                            "framesEncodedDelta": frames,
                            "avgEncodeMs": (frames > 0).then(|| backend_ns as f64 / frames as f64 / 1e6),
                            "dcBackpressureDelta": delta("dc_backpressure_events"),
                            "backpressureSkipsDelta": delta("backpressure_skips"),
                            "skippedUnchangedDelta": delta("skipped_unchanged"),
                            "keepalivesDelta": delta("keepalives"),
                            "cpuPercent": cpu_percent,
                            "rssMb": rss_mb,
                        });
                        {
                            let mut guard = timeline.lock().unwrap();
                            if guard.len() < 600 {
                                guard.push(point);
                            }
                        }
                        prev_pipe = cur_pipe;
                        prev_cpu = cur_cpu;
                        prev_at = now;
                    }
                });
            }
        }
        json!({
            "running": true,
            "generation": active.generation,
            "source": active.source_id,
            "width": active.width,
            "height": active.height,
            "fps": active.fps,
            "durationSeconds": active.duration_secs,
            "switchLatencyMs": switch_latency_ms,
        })
    }

    #[cfg(test)]
    pub fn start(&self, req: StartBenchRequest) -> Result<Value> {
        let _generation = self.prepare_start(req)?;
        Ok(self.begin_measurement_window(None))
    }

    /// Switches the active benchmark source and, when a live feeder is attached,
    /// waits until the feeder has emitted the first frame of the new source
    /// before starting the timed measurement window. Prevents FFmpeg startup
    /// pauses from leaking into `t=0..2s` as fake 0-FPS stalls.
    pub async fn start_and_wait(&self, req: StartBenchRequest) -> Result<Value> {
        let generation = self.prepare_start(req)?;
        let switch_started = Instant::now();
        #[cfg(feature = "media")]
        let has_live_feeder = self.live_stats.lock().unwrap().is_some();
        #[cfg(not(feature = "media"))]
        let has_live_feeder = false;

        let switch_latency_ms = if has_live_feeder {
            let deadline = Instant::now() + std::time::Duration::from_secs(8);
            while self.ready_generation.load(Ordering::Acquire) < generation {
                if Instant::now() >= deadline {
                    anyhow::bail!(
                        "timed out waiting 8s for benchmark source to produce its first frame"
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            if let Some((err_gen, err_msg)) = self.last_source_error.lock().unwrap().clone()
                && err_gen == generation
            {
                anyhow::bail!("{err_msg}");
            }
            Some(switch_started.elapsed().as_millis() as u64)
        } else {
            None
        };
        Ok(self.begin_measurement_window(switch_latency_ms))
    }

    pub fn stop(&self) -> Value {
        let mut active = self.active.lock().unwrap();
        if let Some(stop_flag) = active.sampler_stop.take() {
            stop_flag.store(true, Ordering::Release);
        }
        let elapsed = active
            .started_at
            .take()
            .map(|t| t.elapsed().as_secs_f64().max(0.001))
            .unwrap_or(0.0);
        let switch_latency_ms = active.switch_latency_ms.take();
        active.running = false;
        let timeline = std::mem::take(&mut *self.timeline.lock().unwrap());
        let host_env = host_env_json();

        #[cfg(feature = "media")]
        let host_summary = {
            let final_pipe = self
                .live_stats
                .lock()
                .unwrap()
                .as_ref()
                .map(|s| crate::replay_bench::pipeline_stats_snapshot(s));
            let cpu_end = crate::replay_bench::sample_process_cpu().map(|c| c.cpu_seconds);
            let process_peak_rss_mb = crate::replay_bench::sample_peak_rss_mb();
            let run_peak_rss_mb = timeline
                .iter()
                .filter_map(|pt| pt["rssMb"].as_f64())
                .reduce(f64::max)
                .or_else(crate::replay_bench::sample_current_rss_mb)
                .or(process_peak_rss_mb);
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
                "switchLatencyMs": switch_latency_ms,
                "framesEncoded": frames_encoded,
                "encodedFps": if elapsed > 0.0 { frames_encoded as f64 / elapsed } else { 0.0 },
                "sendKbpsAvg": send_kbps,
                "avgEncodeMs": (frames_encoded > 0).then(|| backend_ns as f64 / frames_encoded as f64 / 1e6),
                "avgColorConvertMs": (frames_encoded > 0).then(|| color_ns as f64 / frames_encoded as f64 / 1e6),
                "processCpuPercent": cpu_percent,
                "peakRssMb": run_peak_rss_mb,
                "processPeakRssMb": process_peak_rss_mb,
                "hostEnv": host_env,
                "pipeline": delta,
                "timeline": timeline,
            })
        };

        #[cfg(not(feature = "media"))]
        let host_summary = json!({
            "elapsedSeconds": elapsed,
            "switchLatencyMs": switch_latency_ms,
            "hostEnv": host_env,
            "timeline": timeline,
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

    /// Saves a full multi-host run (client summary + 500ms client samples +
    /// host pipeline/timeline) into `<out_dir>/<session>/`, updates the
    /// session's `summary.json`, and regenerates `report.md` for easy reading.
    pub fn save_report(&self, req: SaveBenchReportRequest) -> Result<Value> {
        ensure!(
            !req.source.trim().is_empty(),
            "benchmark report source cannot be empty"
        );
        let _guard = self.report_lock.lock().unwrap();
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let raw_session = req
            .session_id
            .as_deref()
            .map(slugify)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("session-{now_secs}"));
        let session_dir = self.out_dir.join(&raw_session);
        std::fs::create_dir_all(&session_dir).with_context(|| {
            format!(
                "cannot create benchmark output directory {}",
                session_dir.display()
            )
        })?;

        let source_slug = {
            let s = slugify(&req.source);
            if s.is_empty() { "run".to_owned() } else { s }
        };
        let filename = match req.batch_index {
            Some(idx) => format!("{idx:02}-{source_slug}.json"),
            None => format!("{now_secs}-{source_slug}.json"),
        };
        let saved_path = session_dir.join(&filename);

        let host_name = req
            .host_name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                hostname::get()
                    .ok()
                    .and_then(|h| h.into_string().ok())
                    .unwrap_or_else(|| "unknown".to_owned())
            });
        let created_at = req
            .created_at
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("unix:{now_secs}"));
        let host_env = host_env_json();

        let full_record = json!({
            "schemaVersion": 2,
            "mode": "multi-host",
            "sessionId": raw_session,
            "batchIndex": req.batch_index,
            "batchTotal": req.batch_total,
            "createdAt": created_at,
            "hostName": host_name,
            "hostEnv": host_env,
            "source": req.source,
            "durationSeconds": req.duration_seconds,
            "client": req.client,
            "clientInfo": req.client_info,
            "clientSamples": req.client_samples,
            "host": req.host,
        });
        std::fs::write(
            &saved_path,
            format!("{}\n", serde_json::to_string_pretty(&full_record)?),
        )
        .with_context(|| format!("failed to write {}", saved_path.display()))?;

        // Build compact host view (without the per-second timeline) for summary.json.
        let mut compact_host = req.host.clone();
        if let Some(obj) = compact_host.as_object_mut() {
            let timeline_len = obj
                .get("timeline")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            obj.remove("timeline");
            obj.insert("timelineSamples".to_owned(), json!(timeline_len));
        }

        let summary_entry = json!({
            "file": filename,
            "batchIndex": req.batch_index,
            "batchTotal": req.batch_total,
            "createdAt": created_at,
            "source": req.source,
            "durationSeconds": req.duration_seconds,
            "clientSampleCount": req.client_samples.len(),
            "client": req.client,
            "host": compact_host,
        });

        let summary_path = session_dir.join("summary.json");
        let mut runs: Vec<Value> = std::fs::read_to_string(&summary_path)
            .ok()
            .and_then(|txt| serde_json::from_str::<Value>(&txt).ok())
            .and_then(|v| v.get("runs").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        if let Some(existing) = runs
            .iter_mut()
            .find(|r| r.get("file").and_then(Value::as_str) == Some(filename.as_str()))
        {
            *existing = summary_entry;
        } else {
            runs.push(summary_entry);
        }

        let session_summary = json!({
            "schemaVersion": 2,
            "sessionId": raw_session,
            "hostName": host_name,
            "hostEnv": host_env,
            "clientInfo": req.client_info,
            "updatedAt": created_at,
            "runs": runs,
        });
        std::fs::write(
            &summary_path,
            format!("{}\n", serde_json::to_string_pretty(&session_summary)?),
        )
        .with_context(|| format!("failed to write {}", summary_path.display()))?;

        let markdown_path = session_dir.join("report.md");
        let markdown = render_session_markdown(&session_summary);
        std::fs::write(&markdown_path, markdown)
            .with_context(|| format!("failed to write {}", markdown_path.display()))?;

        tracing::info!(
            target: "nanoctl::status",
            path = %saved_path.display(),
            markdown = %markdown_path.display(),
            runs = session_summary["runs"].as_array().map_or(0, Vec::len),
            "Saved bench report"
        );

        Ok(json!({
            "savedPath": saved_path.display().to_string(),
            "sessionDir": session_dir.display().to_string(),
            "summaryPath": summary_path.display().to_string(),
            "markdownPath": markdown_path.display().to_string(),
            "runCount": session_summary["runs"].as_array().map_or(0, Vec::len),
        }))
    }

    fn live_host_snapshot(&self) -> Value {
        #[cfg(feature = "media")]
        {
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
        self.sources
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.id == id)
            .cloned()
    }
}

fn host_env_json() -> Value {
    json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "cpus": std::thread::available_parallelism().map(usize::from).unwrap_or(1),
        "version": env!("CARGO_PKG_VERSION"),
    })
}

fn render_session_markdown(summary: &Value) -> String {
    use std::fmt::Write as _;

    let session_id = summary["sessionId"].as_str().unwrap_or("session");
    let host_name = summary["hostName"].as_str().unwrap_or("unknown");
    let os = summary["hostEnv"]["os"].as_str().unwrap_or("?");
    let arch = summary["hostEnv"]["arch"].as_str().unwrap_or("?");
    let cpus = summary["hostEnv"]["cpus"].as_u64().unwrap_or(0);
    let version = summary["hostEnv"]["version"].as_str().unwrap_or("?");
    let updated_at = summary["updatedAt"].as_str().unwrap_or("?");
    let client_platform = summary["clientInfo"]["platform"].as_str().unwrap_or("?");
    let client_ua = summary["clientInfo"]["userAgent"].as_str().unwrap_or("?");

    let mut md = String::new();
    let _ = writeln!(
        md,
        "# nanoctl Multi-Host Benchmark Report — `{session_id}`\n"
    );
    let _ = writeln!(
        md,
        "- **Host:** `{host_name}` ({os}/{arch}, {cpus} CPUs, nanoctl {version})"
    );
    let _ = writeln!(md, "- **Client:** `{client_platform}` (`{client_ua}`)");
    let _ = writeln!(md, "- **Updated:** {updated_at}\n");

    let _ = writeln!(
        md,
        "| # | Source | Codec | Route | FPS p50/p05 | Mbps (Cli/Host) | RTT p50/p99 | Dec/Enc ms | Drops | Loss % | DC BP | Idle Skip | CPU % | Peak RSS |"
    );
    let _ = writeln!(
        md,
        "| ---: | :--- | :--- | :--- | :--- | :--- | :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: |"
    );

    let fmt = |v: Option<f64>, d: usize| v.map_or_else(|| "n/a".into(), |x| format!("{x:.d$}"));
    let mut findings: Vec<String> = Vec::new();
    let empty = Vec::new();
    let runs = summary["runs"].as_array().unwrap_or(&empty);

    for (idx, run) in runs.iter().enumerate() {
        let source = run["source"].as_str().unwrap_or("?");
        let c = &run["client"];
        let h = &run["host"];
        let p = &h["pipeline"];
        let codec = c["codec"].as_str().unwrap_or("?");
        let route = c["route"].as_str().unwrap_or("?");
        let fps50 = c["fpsP50"].as_f64();
        let fps05 = c["fpsP05"].as_f64();
        let cli_mbps = c["bitrateMbpsP50"].as_f64();
        let host_mbps = h["sendKbpsAvg"].as_f64().map(|k| k / 1000.0);
        let rtt50 = c["rttMsP50"].as_f64();
        let rtt99 = c["rttMsP99"].as_f64();
        let dec50 = c["decodeMsP50"].as_f64();
        let enc_ms = h["avgEncodeMs"].as_f64();
        let drops = c["framesDroppedDelta"].as_u64().unwrap_or(0);
        let loss = c["lossPercentAvg"].as_f64();
        let dc_bp = p["dc_backpressure_events"].as_u64().unwrap_or(0);
        let skipped = p["skipped_unchanged"].as_u64().unwrap_or(0);
        let cpu = h["processCpuPercent"].as_f64();
        let rss = h["peakRssMb"].as_f64();

        let _ = writeln!(
            md,
            "| {} | `{}` | {} | {} | {}/{} | {}/{} | {}/{}ms | {}/{} | {} | {} | {} | {} | {} | {} |",
            idx + 1,
            source,
            codec,
            route,
            fmt(fps50, 1),
            fmt(fps05, 1),
            fmt(cli_mbps, 2),
            fmt(host_mbps, 2),
            fmt(rtt50, 1),
            fmt(rtt99, 1),
            fmt(dec50, 1),
            fmt(enc_ms, 1),
            drops,
            fmt(loss, 2),
            dc_bp,
            skipped,
            fmt(cpu, 1),
            rss.map_or_else(|| "n/a".into(), |r| format!("{r:.0}MB")),
        );

        if source != "synthetic:static-burst"
            && let (Some(f50), Some(f05)) = (fps50, fps05)
        {
            let floor_threshold = (f50 * 0.75).min(48.0);
            if f05 < floor_threshold {
                findings.push(format!(
                    "- **`{source}`**: low FPS floor (p05 = {f05:.1} vs p50 = {f50:.1} fps)"
                ));
            }
        }
        if dc_bp > 0 {
            findings.push(format!(
                "- **`{source}`**: {dc_bp} DataChannel backpressure event(s) (bitrate likely exceeded link/buffer headroom)"
            ));
        }
        if let Some(l) = loss
            && l > 0.25
        {
            findings.push(format!("- **`{source}`**: elevated loss ({l:.2}% avg)"));
        }
        if let Some(e) = enc_ms
            && e > 10.0
        {
            findings.push(format!(
                "- **`{source}`**: high host encode time ({e:.1} ms avg)"
            ));
        }
        if let Some(r99) = rtt99 {
            let spike_threshold = rtt50.map_or(80.0, |p50| (p50 * 2.5).max(80.0));
            if r99 > spike_threshold {
                findings.push(format!(
                    "- **`{source}`**: RTT spike (p99 = {r99:.1} ms vs p50 = {} ms)",
                    fmt(rtt50, 1)
                ));
            }
        }
    }

    md.push_str("\n## Notable Findings\n\n");
    if findings.is_empty() {
        md.push_str("- No anomalies flagged across this session.\n");
    } else {
        for line in findings {
            md.push_str(&line);
            md.push('\n');
        }
    }

    md.push_str("\n## Raw Per-Run Files (500ms client samples + 1 Hz host timeline)\n\n");
    for run in runs {
        let file = run["file"].as_str().unwrap_or("?");
        let source = run["source"].as_str().unwrap_or("?");
        let cli_n = run["clientSampleCount"].as_u64().unwrap_or(0);
        let host_n = run["host"]["timelineSamples"].as_u64().unwrap_or(0);
        let _ = writeln!(
            md,
            "- `{file}` — `{source}` ({cli_n} client samples, {host_n} host timeline samples)"
        );
    }

    md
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
            h264_cabac: peer.h264_cabac(),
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
    let mut signaled_ready_gen = 0u64;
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
                    match std::fs::File::open(&path).and_then(|file| {
                        crate::replay_bench::Y4mReader::new(file).map_err(std::io::Error::other)
                    }) {
                        Ok(reader) => {
                            active_w = reader.width as u32;
                            active_h = reader.height as u32;
                            raw_y4m_reader = Some((path, reader));
                        }
                        Err(err) => {
                            let msg = format!("failed to open Y4M clip {}: {err}", path.display());
                            tracing::warn!("{msg}");
                            *bench.last_source_error.lock().unwrap() = Some((current_gen, msg));
                            bench.ready_generation.store(current_gen, Ordering::Release);
                            signaled_ready_gen = current_gen;
                        }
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
                    match cmd.spawn() {
                        Ok(mut child) => {
                            if let Some(stdout) = child.stdout.take() {
                                match crate::replay_bench::Y4mReader::new(stdout) {
                                    Ok(reader) => {
                                        clip_child = Some(child);
                                        clip_reader = Some(reader);
                                    }
                                    Err(err) => {
                                        let _ = child.kill();
                                        let _ = child.wait();
                                        let msg = format!(
                                            "ffmpeg failed to decode clip {}: {err}",
                                            path.display()
                                        );
                                        tracing::warn!("{msg}");
                                        *bench.last_source_error.lock().unwrap() =
                                            Some((current_gen, msg));
                                        bench
                                            .ready_generation
                                            .store(current_gen, Ordering::Release);
                                        signaled_ready_gen = current_gen;
                                    }
                                }
                            } else {
                                let _ = child.kill();
                                let _ = child.wait();
                            }
                        }
                        Err(err) => {
                            let msg = format!(
                                "cannot spawn ffmpeg for clip {} (is ffmpeg on PATH?): {err}",
                                path.display()
                            );
                            tracing::warn!("{msg}");
                            *bench.last_source_error.lock().unwrap() = Some((current_gen, msg));
                            bench.ready_generation.store(current_gen, Ordering::Release);
                            signaled_ready_gen = current_gen;
                        }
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
                _ => {
                    if signaled_ready_gen != current_gen {
                        let msg =
                            format!("clip '{source_id}' produced no decodable frames from ffmpeg");
                        tracing::warn!("{msg}");
                        *bench.last_source_error.lock().unwrap() = Some((current_gen, msg));
                        bench.ready_generation.store(current_gen, Ordering::Release);
                        signaled_ready_gen = current_gen;
                    }
                    crate::replay_bench::render_synthetic(
                        active_scene,
                        active_w as usize,
                        active_h as usize,
                        active_fps,
                        frame_id,
                        &mut rng,
                    )
                }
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

        let tag_id = if clip_reader.is_none() && raw_y4m_reader.is_none() {
            crate::replay_bench::synthetic_frame_tag(active_scene, active_fps, frame_id)
        } else {
            frame_id
        };
        crate::replay_bench::stamp_tag_rgba(
            &mut rgba,
            active_w as usize,
            active_h as usize,
            tag_id,
        );
        if !feeder.push_rgba(active_w, active_h, rgba) {
            break;
        }
        if signaled_ready_gen != current_gen {
            origin = Instant::now();
            tick = 0;
            bench.ready_generation.store(current_gen, Ordering::Release);
            signaled_ready_gen = current_gen;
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
    max_clips: Option<usize>,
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
        if path.is_dir() {
            cases.extend(discover_corpus_sources_limited(path, max_clips)?);
        } else {
            ensure!(path.is_file(), "input clip not found: {}", path.display());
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
        }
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
            cases.extend(discover_corpus_sources_limited(dir, max_clips)?);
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
        let mut quality_notes: Vec<String> = Vec::new();
        for item in results {
            let r = &item["report"];
            let (lat50, lat99, lat_prefix) = if r["latency"]["e2e_ms"]["p50"].as_f64().is_some() {
                (
                    r["latency"]["e2e_ms"]["p50"].as_f64(),
                    r["latency"]["e2e_ms"]["p99"].as_f64(),
                    "",
                )
            } else {
                (
                    r["latency"]["wire_transit_ms"]["p50"].as_f64(),
                    r["latency"]["wire_transit_ms"]["p99"].as_f64(),
                    "~",
                )
            };
            if let Some(note) = r["quality"]["note"].as_str()
                && !quality_notes.iter().any(|existing| existing == note)
            {
                quality_notes.push(note.to_owned());
            }
            println!(
                "| {} | {} | {lat_prefix}{}/{}ms | {}/{} | {}/{}dB | {:.2} | {:.1} | {} | {} |",
                item["caseId"].as_str().unwrap_or("?"),
                item["profile"].as_str().unwrap_or("?"),
                fmt(lat50, 1),
                fmt(lat99, 1),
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
        for note in quality_notes {
            eprintln!("Note: {note}");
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

        let out_dir = tempfile::tempdir().unwrap();
        let state = BenchHostState::new(
            "scroll-grid",
            Some(dir.path()),
            None,
            Some(out_dir.path()),
            None,
            1280,
            720,
            60,
        )
        .unwrap();
        let info = state.info_json();
        assert_eq!(info["enabled"], true);
        assert_eq!(info["running"], false);
        assert_eq!(info["source"], "synthetic:scroll-grid");
        assert_eq!(info["outDir"], out_dir.path().display().to_string());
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

    #[test]
    fn bench_host_discovers_more_than_12_clips_and_deduplicates_slugs() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..16 {
            std::fs::write(dir.path().join(format!("clip-{i:02}.mp4")), b"fake").unwrap();
        }
        // Two files that collapse to the same slug ("same-name").
        std::fs::write(dir.path().join("same_name.mp4"), b"fake").unwrap();
        std::fs::write(dir.path().join("same-name.mkv"), b"fake").unwrap();

        let sources = discover_corpus_sources(dir.path()).unwrap();
        assert_eq!(sources.len(), 18);
        let ids: HashSet<&str> = sources.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids.len(), 18);
        assert!(ids.contains("clip:same-name"));
        assert!(ids.contains("clip:same-name-2"));
    }

    #[test]
    fn bench_host_discovers_nested_gaming_subfolders_and_supports_live_reload() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("Valorant")).unwrap();
        std::fs::create_dir_all(dir.path().join("osu")).unwrap();
        std::fs::create_dir_all(dir.path().join(".hidden")).unwrap();
        std::fs::write(dir.path().join("Valorant").join("clutch.mp4"), b"fake").unwrap();
        std::fs::write(dir.path().join("osu").join("map.mkv"), b"fake").unwrap();
        std::fs::write(dir.path().join(".hidden").join("ignored.mp4"), b"fake").unwrap();

        let sources = discover_corpus_sources(dir.path()).unwrap();
        assert_eq!(sources.len(), 2);
        assert!(
            sources
                .iter()
                .any(|s| s.id == "clip:valorant-clutch" && s.label.contains("Valorant / clutch"))
        );
        assert!(sources.iter().any(|s| s.id == "clip:osu-map"));
        assert!(!sources.iter().any(|s| s.id.contains("ignored")));

        // Passing a directory to input_file treats it as a corpus folder.
        let via_input = BenchHostState::new(
            "scroll-grid",
            None,
            Some(dir.path()),
            None,
            None,
            1280,
            720,
            60,
        )
        .unwrap();
        assert_eq!(via_input.clip_count(), 2);

        // Live reload replaces sources with a new folder cleanly.
        let dir2 = tempfile::tempdir().unwrap();
        std::fs::write(dir2.path().join("apex-clip.mp4"), b"fake").unwrap();
        let reloaded = via_input
            .load_corpus(LoadCorpusRequest {
                path: dir2.path().display().to_string(),
                max_clips: None,
            })
            .unwrap();
        assert_eq!(reloaded["clipCount"], 1);
        assert_eq!(via_input.clip_count(), 1);
    }

    #[test]
    fn bench_host_persists_batch_reports_summary_and_markdown() {
        let out_dir = tempfile::tempdir().unwrap();
        let state = BenchHostState::new(
            "scroll-grid",
            None,
            None,
            Some(out_dir.path()),
            None,
            1280,
            720,
            60,
        )
        .unwrap();

        let first = state
            .save_report(SaveBenchReportRequest {
                session_id: Some("Mac M4 WiFi/../escape".into()),
                batch_index: Some(1),
                batch_total: Some(3),
                source: "synthetic:scroll-grid".into(),
                duration_seconds: 15,
                host_name: Some("malachite".into()),
                created_at: Some("2026-11-29T02:00:00Z".into()),
                client: json!({
                    "fpsP50": 29.9,
                    "fpsP05": 28.5,
                    "bitrateMbpsP50": 1.25,
                    "rttMsP50": 42.0,
                    "rttMsP99": 55.0,
                    "decodeMsP50": 2.1,
                    "framesDroppedDelta": 0,
                    "lossPercentAvg": 0.0,
                    "codec": "HEVC",
                    "route": "direct",
                }),
                client_samples: vec![json!({"tSec": 0.5, "fps": 30})],
                client_info: Some(json!({"platform": "MacIntel", "userAgent": "TestBrowser/1.0"})),
                host: json!({
                    "sendKbpsAvg": 1240.0,
                    "avgEncodeMs": 4.2,
                    "processCpuPercent": 12.5,
                    "peakRssMb": 148.0,
                    "pipeline": { "dc_backpressure_events": 0, "skipped_unchanged": 0 },
                    "timeline": [{ "tSec": 1.0, "sendKbps": 1240.0 }],
                }),
            })
            .unwrap();
        assert_eq!(first["runCount"], 1);

        let second = state
            .save_report(SaveBenchReportRequest {
                session_id: Some("Mac M4 WiFi/../escape".into()),
                batch_index: Some(2),
                batch_total: Some(3),
                source: "synthetic:noise".into(),
                duration_seconds: 15,
                host_name: Some("malachite".into()),
                created_at: Some("2026-11-29T02:00:20Z".into()),
                client: json!({
                    "fpsP50": 59.0,
                    "fpsP05": 43.2,
                    "bitrateMbpsP50": 4.1,
                    "rttMsP50": 12.0,
                    "rttMsP99": 115.0,
                    "decodeMsP50": 2.4,
                    "framesDroppedDelta": 3,
                    "lossPercentAvg": 0.85,
                    "codec": "AV1",
                    "route": "direct",
                }),
                client_samples: vec![
                    json!({"tSec": 0.5, "fps": 59}),
                    json!({"tSec": 1.0, "fps": 43}),
                ],
                client_info: Some(json!({"platform": "MacIntel", "userAgent": "TestBrowser/1.0"})),
                host: json!({
                    "sendKbpsAvg": 4120.0,
                    "avgEncodeMs": 4.6,
                    "processCpuPercent": 18.0,
                    "peakRssMb": 152.0,
                    "pipeline": { "dc_backpressure_events": 4, "skipped_unchanged": 0 },
                    "timeline": [{ "tSec": 1.0, "sendKbps": 4120.0 }],
                }),
            })
            .unwrap();
        assert_eq!(second["runCount"], 2);

        // Path traversal in session_id was sanitized cleanly under out_dir.
        let session_dir = PathBuf::from(second["sessionDir"].as_str().unwrap());
        assert!(session_dir.starts_with(out_dir.path()));
        assert!(session_dir.join("01-synthetic-scroll-grid.json").is_file());
        assert!(session_dir.join("02-synthetic-noise.json").is_file());

        let summary: Value = serde_json::from_str(
            &std::fs::read_to_string(session_dir.join("summary.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(summary["runs"].as_array().unwrap().len(), 2);

        let md = std::fs::read_to_string(session_dir.join("report.md")).unwrap();
        assert!(md.contains("`synthetic:scroll-grid`"));
        assert!(md.contains("`synthetic:noise`"));
        // Healthy 30fps / 42-55ms RTT scroll-grid run must NOT trigger false alarms.
        assert!(!md.contains("**`synthetic:scroll-grid`**: low FPS floor"));
        assert!(!md.contains("**`synthetic:scroll-grid`**: RTT spike"));
        // Real anomalies on noise run MUST be flagged.
        assert!(md.contains("4 DataChannel backpressure event(s)"));
        assert!(md.contains("low FPS floor (p05 = 43.2 vs p50 = 59.0 fps)"));
        assert!(md.contains("elevated loss (0.85% avg)"));
        assert!(md.contains("RTT spike (p99 = 115.0 ms vs p50 = 12.0 ms)"));
    }
}
