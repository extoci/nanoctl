#[cfg_attr(not(feature = "media"), allow(dead_code))]
mod adaptive;
#[cfg(feature = "media")]
mod audio;
mod bench_host;
#[cfg(feature = "media")]
mod clipboard;
#[cfg(feature = "rtc")]
mod codec;
mod config;
#[cfg(all(feature = "media", target_os = "windows"))]
mod cursor;
mod diagnostics;
#[cfg(feature = "media")]
mod gamepad;
#[cfg(feature = "media")]
#[allow(dead_code)]
mod gamepad_wire;
#[cfg(feature = "media")]
mod input;
#[cfg(all(feature = "media", target_os = "linux"))]
mod linux_encoder;
#[cfg(all(feature = "media", target_os = "macos"))]
mod macos_encoder;
#[cfg(feature = "media")]
mod media;
#[cfg(all(feature = "media", target_os = "linux"))]
mod media_bench;
#[cfg(any(
    all(feature = "media", any(target_os = "linux", target_os = "windows")),
    test
))]
mod nv12;
#[cfg(all(feature = "media", target_os = "linux"))]
mod nvenc_encoder;
#[cfg(any(feature = "media", test))]
mod pixel_format;
mod platform;
#[cfg(any(feature = "media", all(feature = "rtc", test)))]
mod replay_bench;
#[cfg(feature = "rtc")]
mod rtc;
mod server;
mod service;
mod service_control;
#[cfg(any(windows, test))]
mod supervisor;
mod tailnet;
mod terminal;
mod tls;
mod udp_transport;
mod update;
#[cfg(all(feature = "media", target_os = "windows"))]
mod vigem_ds4;
#[cfg(all(feature = "media", target_os = "windows"))]
mod windows_encoder;

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{ColorChoice, Parser, Subcommand};
use tracing_subscriber::{
    EnvFilter, Layer,
    filter::{LevelFilter, Targets},
    layer::SubscriberExt,
    util::SubscriberInitExt,
};

use crate::config::AgentConfig;

#[derive(Debug, Parser)]
#[command(
    name = "nanoctl",
    version,
    about = "Headless nanoctl remote desktop agent",
    color = if terminal::supports_styling() { ColorChoice::Auto } else { ColorChoice::Never }
)]
struct Cli {
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Write this marker after the service has initialized and remove it on exit.
    #[arg(long, global = true)]
    ready_file: Option<PathBuf>,

    /// Bind the readiness marker to one installer transaction.
    #[arg(long, global = true)]
    ready_token: Option<String>,

    /// Append service diagnostics to this file instead of the process console.
    #[arg(long, global = true)]
    log_file: Option<PathBuf>,

    #[cfg(windows)]
    #[arg(long, hide = true)]
    supervised_worker: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Measure the real video pipeline over an in-process loopback WebRTC connection.
    #[cfg(all(feature = "media", target_os = "linux"))]
    #[command(hide = true)]
    MediaBench {
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=3600))]
        seconds: u64,
        #[arg(long)]
        json: bool,
    },
    /// Replay synthetic scenes or streaming Y4M clips through the real encode + transport pipeline.
    #[cfg(feature = "media")]
    #[command(hide = true)]
    ReplayBench {
        /// Built-in deterministic synthetic scene (ignored when --input is set).
        #[arg(long, default_value = "scroll-grid")]
        scene: String,
        /// YUV4MPEG2 (.y4m) input path or "-" to stream from stdin (0 temp disk space).
        #[arg(long)]
        input: Option<PathBuf>,
        /// Frame width for synthetic scenes (must be even, >= 160).
        #[arg(long, default_value_t = 1280)]
        width: u32,
        /// Frame height for synthetic scenes (must be even, >= 64).
        #[arg(long, default_value_t = 720)]
        height: u32,
        /// Target frame cadence in frames per second.
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u16).range(1..=240))]
        fps: u16,
        /// Measured duration in seconds (excludes warmup).
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..=3600))]
        seconds: u64,
        /// Warmup seconds excluded from measurements.
        #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(0..=60))]
        warmup_seconds: u64,
        /// Maximum video bitrate ceiling in kbps.
        #[arg(long, default_value_t = 12_000)]
        bitrate_kbps: u32,
        /// Encoder preference: auto, hardware, or software.
        #[arg(long, default_value = "auto")]
        encoder: String,
        /// Video codec: h264, hevc, or av1.
        #[arg(long, default_value = "h264")]
        codec: String,
        /// Latency mode: responsiveness, balanced, or quality.
        #[arg(long, default_value = "responsiveness")]
        latency_mode: String,
        /// Transport path: dc (low-latency data channels) or rtp.
        #[arg(long, default_value = "dc")]
        transport: String,
        /// Skip post-run decode and PSNR/SSIM quality evaluation.
        #[arg(long)]
        no_quality: bool,
        /// Maximum source reference frames retained in RAM for quality scoring.
        #[arg(long, default_value_t = 48)]
        max_ref_frames: usize,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Start the agent in this terminal, or show the viewer URL if it is already running.
    Run {
        /// Show detailed diagnostics instead of the short run status.
        #[arg(short, long)]
        verbose: bool,
        /// Write very large structured host+client diagnostic logs for offline performance analysis.
        #[arg(long)]
        dangerously_log_everything: bool,
    },
    /// Stop the running agent gracefully.
    Stop,
    /// Check configuration, Tailscale, capture, and input readiness.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Capture and encode real frames for a bounded native media acceptance run.
    #[cfg(feature = "media")]
    MediaSmoke {
        /// Duration of the run in seconds.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=3600))]
        seconds: u64,
        /// Fail instead of falling back to the software encoder.
        #[arg(long)]
        require_hardware: bool,
        /// Also decode each access unit in-process and report Y+U+V PSNR vs the source.
        /// Adds a few ms of work per frame; leave off when measuring throughput/latency.
        #[arg(long)]
        psnr: bool,
        /// Print the acceptance record as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print a paste-ready debug report, or run built-in benchmark tools (`nanoctl debug bench`).
    Debug {
        #[command(subcommand)]
        action: Option<DebugCommand>,
        /// Recent agent log lines to include.
        #[arg(long, default_value_t = diagnostics::REPORT_LOG_LINES)]
        lines: usize,
        /// Also write the report to this file.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Print the effective redacted configuration.
    Config,
    /// Print the configuration path used by this invocation.
    Paths,
    /// Print this host's preferred tailnet viewer URL.
    Url {
        /// Wait briefly for the running agent to open its tailnet listener.
        #[arg(long)]
        wait: bool,
    },
    /// Verify a signed update manifest and print the artifact for this executable.
    VerifyUpdate {
        manifest: PathBuf,
        /// Base64-encoded 32-byte Ed25519 public key.
        #[arg(long)]
        public_key: String,
    },
    /// Verify and download an update into a private staging directory.
    StageUpdate {
        manifest: PathBuf,
        /// Base64-encoded 32-byte Ed25519 public key.
        #[arg(long)]
        public_key: String,
        /// Print a machine-readable staging result.
        #[arg(long)]
        json: bool,
    },
    /// Atomically activate a verified staged update (Unix; stop the service first).
    ActivateUpdate {
        manifest: PathBuf,
        /// Base64-encoded 32-byte Ed25519 public key.
        #[arg(long)]
        public_key: String,
    },
    /// Restore the binary retained by the last update activation.
    RollbackUpdate,
    /// Commit a healthy update and delete retained rollback binaries.
    CommitUpdate,
}

#[derive(Debug, Subcommand)]
enum DebugCommand {
    /// Run built-in local or multi-host encode/transfer benchmarks (no Rust/Bun needed).
    Bench {
        #[command(subcommand)]
        command: BenchCommand,
    },
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
enum BenchCommand {
    /// Run the deterministic loopback benchmark suite directly from this executable.
    #[cfg(feature = "media")]
    Run {
        /// Suite preset: quick, full, or stress.
        #[arg(long, default_value = "quick")]
        suite: String,
        /// Comma-separated network profiles: lan,wifi,constrained,burst-loss.
        #[arg(long)]
        profiles: Option<String>,
        /// Comma-separated synthetic scenes (overrides suite scene list).
        #[arg(long)]
        scenes: Option<String>,
        /// Single local clip (.y4m or ffmpeg-supported video) to benchmark.
        #[arg(long)]
        input: Option<PathBuf>,
        /// Local folder of clips (scanned recursively, or set NANOCTL_BENCH_CORPUS).
        #[arg(long)]
        corpus: Option<PathBuf>,
        /// Maximum clips auto-discovered from --corpus (default 256; 0 = unlimited).
        #[arg(long)]
        max_clips: Option<usize>,
        /// Skip synthetic scenes and run only --corpus clips.
        #[arg(long)]
        clips_only: bool,
        /// Measured duration per case in seconds.
        #[arg(long)]
        seconds: Option<u64>,
        /// Warmup seconds excluded from measurements.
        #[arg(long, default_value_t = 2)]
        warmup_seconds: u64,
        /// Frame width (must be even, >= 160).
        #[arg(long, default_value_t = 1280)]
        width: u32,
        /// Frame height (must be even, >= 64).
        #[arg(long, default_value_t = 720)]
        height: u32,
        /// Target FPS.
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u16).range(1..=240))]
        fps: u16,
        /// Encoder preference: auto, hardware, or software.
        #[arg(long, default_value = "auto")]
        encoder: String,
        /// Video codec: h264, hevc, or av1.
        #[arg(long, default_value = "h264")]
        codec: String,
        /// Latency mode: responsiveness, balanced, or quality.
        #[arg(long, default_value = "responsiveness")]
        latency_mode: String,
        /// Transport path: dc or rtp.
        #[arg(long, default_value = "dc")]
        transport: String,
        /// Skip post-run decode and PSNR/SSIM scoring.
        #[arg(long)]
        no_quality: bool,
        /// Label saved in the JSON report.
        #[arg(long, default_value = "current")]
        label: String,
        /// Write the full SuiteRunReport JSON to this file.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Print full JSON to stdout instead of a Markdown table.
        #[arg(long)]
        json: bool,
    },
    /// Run the real nanoctl server in bench mode for multi-host WebUI benchmarking.
    Host {
        /// Initial synthetic scene (scroll-grid, code-scroll, static-burst, noise, gradient).
        #[arg(long, default_value = "scroll-grid")]
        scene: String,
        /// Optional single local clip (.y4m or ffmpeg-supported video).
        #[arg(long)]
        input: Option<PathBuf>,
        /// Local folder of clips exposed to the WebUI bench picker (scanned recursively, or NANOCTL_BENCH_CORPUS).
        #[arg(long)]
        corpus: Option<PathBuf>,
        /// Maximum clips auto-discovered from --corpus (default 256; 0 = unlimited).
        #[arg(long)]
        max_clips: Option<usize>,
        /// Directory where host+client benchmark reports and summaries are saved.
        #[arg(long)]
        out_dir: Option<PathBuf>,
        /// Stream width (must be even, >= 160).
        #[arg(long, default_value_t = 1280)]
        width: u32,
        /// Stream height (must be even, >= 64).
        #[arg(long, default_value_t = 720)]
        height: u32,
        /// Stream FPS.
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u16).range(1..=240))]
        fps: u16,
        /// Port to bind on the tailnet (defaults to 7339 so it can run alongside normal nanoctl).
        #[arg(long, default_value_t = 7339)]
        port: u16,
    },
}

#[cfg(test)]
fn quiet_console<W>(writer: W) -> impl tracing::Subscriber
where
    W: for<'a> tracing_subscriber::fmt::MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::registry().with(quiet_layer(writer))
}

fn quiet_layer<S, W>(writer: W) -> impl Layer<S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    W: for<'a> tracing_subscriber::fmt::MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_ansi(false)
        .without_time()
        .with_level(false)
        .with_target(false)
        .compact()
        .with_filter(
            Targets::new()
                .with_target("nanoctl", LevelFilter::ERROR)
                .with_target("nanoctl::status", LevelFilter::INFO),
        )
}

fn init_logging(log_file: Option<&Path>, command: &Command) -> Result<()> {
    let diagnostics = matches!(command, Command::Run { .. })
        .then(diagnostics::layer)
        .flatten();
    let registry = tracing_subscriber::registry().with(diagnostics);
    let env_filter = EnvFilter::try_from_default_env().ok();
    if log_file.is_none()
        && env_filter.is_none()
        && matches!(command, Command::Run { verbose: false, .. })
    {
        registry.with(quiet_layer(std::io::stdout)).init();
        return Ok(());
    }
    let filter = env_filter.unwrap_or_else(|| {
        EnvFilter::new(
            if matches!(
                command,
                Command::Run {
                    dangerously_log_everything: true,
                    ..
                }
            ) {
                "nanoctl=debug"
            } else {
                "nanoctl=info"
            },
        )
    });
    if let Some(path) = log_file {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create log directory {}", parent.display()))?;
        }
        rotate_log_file(path);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("cannot open log file {}", path.display()))?;
        registry
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(file)
                    .compact()
                    .with_filter(filter),
            )
            .init();
    } else {
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(terminal::supports_styling())
            .compact();
        if matches!(command, Command::Url { .. }) {
            registry
                .with(layer.with_writer(std::io::stderr).with_filter(filter))
                .init();
        } else {
            registry.with(layer.with_filter(filter)).init();
        }
    }
    Ok(())
}

async fn print_viewer_url(config: &config::TailnetConfig, wait: bool) -> Result<()> {
    let node = tailnet::real(config)
        .status()
        .await
        .context("Start Tailscale on this PC, sign in, then run nanoctl url again")?;
    if wait {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let mut listening = false;
            for ip in &node.ips {
                let connect = tokio::net::TcpStream::connect((*ip, config.port));
                if matches!(
                    tokio::time::timeout(Duration::from_millis(250), connect).await,
                    Ok(Ok(_))
                ) {
                    listening = true;
                    break;
                }
            }
            if listening {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!(
                    "Viewer is not listening yet. If nanoctl is starting, retry nanoctl url --wait shortly"
                );
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    let tls = tls::inspect(config, &node);
    if tls.config.is_none() && config.tls == config::TlsMode::Auto {
        eprintln!("{}", tls.detail);
    }
    let url = tls::viewer_url(&node, config.port, tls.config.is_some())
        .context("Tailscale has no viewer address")?;
    println!("{url}");
    Ok(())
}

async fn run(cli: Cli) -> Result<()> {
    if matches!(
        &cli.command,
        Command::Run {
            dangerously_log_everything: true,
            ..
        }
    ) {
        diagnostics::enable_dangerously_log_everything();
    }
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("cannot install TLS provider"))?;
    let config_path = cli.config.unwrap_or(AgentConfig::default_path()?);

    match cli.command {
        Command::Run { .. } => {
            let config = AgentConfig::load_or_default(&config_path)?;
            config.validate()?;
            crate::diagnostics::event(
                "host.process.start",
                serde_json::json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "platform": crate::platform::PLATFORM,
                    "arch": crate::platform::ARCHITECTURE,
                    "quality": serde_json::to_value(&config.quality).unwrap_or_default(),
                    "features": {
                        "remoteInput": config.features.remote_input,
                        "clipboard": config.features.clipboard,
                        "systemAudio": config.features.system_audio,
                    },
                }),
            );
            #[cfg(windows)]
            if cli.supervised_worker {
                return service::run_worker(config).await;
            }
            match service_control::ServiceControl::acquire()? {
                service_control::StartOutcome::Acquired(control) => {
                    tracing::info!(target: "nanoctl::status", "nanoctl {} starting", env!("CARGO_PKG_VERSION"));
                    #[cfg(windows)]
                    if cli.ready_file.is_none() && cli.ready_token.is_none() {
                        return supervisor::run(control).await;
                    }
                    service::run(config, control, cli.ready_file, cli.ready_token).await?;
                }
                service_control::StartOutcome::AlreadyRunning => {
                    if cli.ready_file.is_some() {
                        anyhow::bail!("the nanoctl background agent is already running");
                    }
                    println!("nanoctl is already running.");
                    if let Err(error) = print_viewer_url(&config.tailnet, true).await {
                        eprintln!("{error:#}");
                    }
                }
                service_control::StartOutcome::Stopping => {
                    println!("nanoctl is stopping. Retry nanoctl run when it has stopped.");
                }
            }
        }
        Command::Stop => match service_control::request_stop().await? {
            service_control::StopOutcome::Stopped => {
                println!("nanoctl background agent stopped.")
            }
            service_control::StopOutcome::AlreadyStopped => {
                println!("nanoctl background agent is already stopped.")
            }
        },
        Command::Doctor { json } => {
            let config = AgentConfig::load_or_default(&config_path)?;
            let report = platform::doctor(&config).await;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                report.print();
            }
            if !report.ready {
                std::process::exit(2);
            }
        }
        #[cfg(feature = "media")]
        Command::MediaSmoke {
            seconds,
            require_hardware,
            psnr,
            json,
        } => {
            let mut config = AgentConfig::load_or_default(&config_path)?;
            config.validate()?;
            if require_hardware {
                config.quality.encoder = crate::config::EncoderPreference::Hardware;
            }
            let report = crate::media::run_smoke(&config.quality, seconds, psnr)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                report.print();
            }
            if !report.passed {
                std::process::exit(2);
            }
        }
        #[cfg(all(feature = "media", target_os = "linux"))]
        Command::MediaBench { seconds, json } => {
            let report = media_bench::run(seconds).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{report}");
            }
        }
        #[cfg(feature = "media")]
        Command::ReplayBench {
            scene,
            input,
            width,
            height,
            fps,
            seconds,
            warmup_seconds,
            bitrate_kbps,
            encoder,
            codec,
            latency_mode,
            transport,
            no_quality,
            max_ref_frames,
            json,
        } => {
            let options = replay_bench::ReplayOptions::parse(
                &scene,
                input,
                width,
                height,
                fps,
                seconds,
                warmup_seconds,
                bitrate_kbps,
                &encoder,
                &codec,
                &latency_mode,
                &transport,
                !no_quality,
                max_ref_frames,
            )?;
            let report = replay_bench::run(options).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                replay_bench::print_summary(&report);
            }
        }
        Command::Debug {
            action: Some(DebugCommand::Bench { command }),
            ..
        } => match command {
            #[cfg(feature = "media")]
            BenchCommand::Run {
                suite,
                profiles,
                scenes,
                input,
                corpus,
                max_clips,
                clips_only,
                seconds,
                warmup_seconds,
                width,
                height,
                fps,
                encoder,
                codec,
                latency_mode,
                transport,
                no_quality,
                label,
                out,
                json,
            } => {
                let corpus_path =
                    corpus.or_else(|| std::env::var_os("NANOCTL_BENCH_CORPUS").map(PathBuf::from));
                bench_host::run_standalone_suite(
                    &suite,
                    profiles.as_deref(),
                    scenes.as_deref(),
                    input.as_deref(),
                    corpus_path.as_deref(),
                    max_clips,
                    clips_only,
                    seconds,
                    warmup_seconds,
                    width,
                    height,
                    fps,
                    &encoder,
                    &codec,
                    &latency_mode,
                    &transport,
                    no_quality,
                    &label,
                    out.as_deref(),
                    json,
                )?;
            }
            BenchCommand::Host {
                scene,
                input,
                corpus,
                max_clips,
                out_dir,
                width,
                height,
                fps,
                port,
            } => {
                let mut config = AgentConfig::load_or_default(&config_path)?;
                config.tailnet.port = port;
                config.validate()?;
                let corpus_path =
                    corpus.or_else(|| std::env::var_os("NANOCTL_BENCH_CORPUS").map(PathBuf::from));
                let bench = bench_host::BenchHostState::new(
                    &scene,
                    corpus_path.as_deref(),
                    input.as_deref(),
                    out_dir.as_deref(),
                    max_clips,
                    width,
                    height,
                    fps,
                )?;
                tracing::info!(
                    target: "nanoctl::status",
                    port,
                    width,
                    height,
                    fps,
                    clips = bench.clip_count(),
                    out_dir = %bench.out_dir().display(),
                    "nanoctl bench host starting — connect via the WebUI to start a multi-host benchmark"
                );
                service::run_bench_host(config, bench).await?;
            }
        },
        Command::Debug {
            action: None,
            lines,
            output,
        } => {
            let config = AgentConfig::load_or_default(&config_path)?;
            let report = diagnostics::report(&config, Some(&config_path), lines).await;
            print!("{report}");
            if let Some(path) = output {
                std::fs::write(&path, &report)
                    .with_context(|| format!("cannot write {}", path.display()))?;
                eprintln!("Debug report written to {}", path.display());
            }
        }
        Command::Config => {
            let config = AgentConfig::load_or_default(&config_path)?;
            println!(
                "# tailnet.serve_loopback: only enable on single-user machines when fronted by tailscale serve"
            );
            println!("{}", toml::to_string_pretty(&config)?);
        }
        Command::Paths => {
            println!("config={}", config_path.display());
        }
        Command::Url { wait } => {
            let config = AgentConfig::load_or_default(&config_path)?;
            print_viewer_url(&config.tailnet, wait).await?;
        }
        Command::VerifyUpdate {
            manifest,
            public_key,
        } => {
            let bytes = std::fs::read(&manifest)
                .with_context(|| format!("cannot read {}", manifest.display()))?;
            let artifact = update::verify_for_current_target(
                &bytes,
                &public_key,
                env!("CARGO_PKG_VERSION"),
                update::unix_time_now()?,
            )?;
            println!("{}", serde_json::to_string_pretty(&artifact)?);
        }
        Command::StageUpdate {
            manifest,
            public_key,
            json,
        } => {
            let bytes = std::fs::read(&manifest)
                .with_context(|| format!("cannot read {}", manifest.display()))?;
            let artifact = update::verify_for_current_target(
                &bytes,
                &public_key,
                env!("CARGO_PKG_VERSION"),
                update::unix_time_now()?,
            )?;
            let client = reqwest::Client::builder()
                .https_only(true)
                .redirect(reqwest::redirect::Policy::limited(3))
                .build()
                .context("cannot initialize update client")?;
            let path =
                update::stage_artifact(&client, &artifact, &update::default_staging_directory()?)
                    .await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&serde_json::json!({
                        "path": path,
                        "artifact": artifact,
                    }))?
                );
            } else {
                println!("Verified update staged at {}", path.display());
            }
        }
        Command::ActivateUpdate {
            manifest,
            public_key,
        } => {
            let bytes = std::fs::read(&manifest)
                .with_context(|| format!("cannot read {}", manifest.display()))?;
            let artifact = update::verify_for_current_target(
                &bytes,
                &public_key,
                env!("CARGO_PKG_VERSION"),
                update::unix_time_now()?,
            )?;
            let installed = update::activate_staged(&artifact)?;
            println!(
                "Activated {}. Restart the nanoctl service and run `nanoctl doctor`.",
                installed.display()
            );
        }
        Command::RollbackUpdate => {
            let installed = update::rollback_update()?;
            println!(
                "Restored {}. Restart the nanoctl service and run `nanoctl doctor`.",
                installed.display()
            );
        }
        Command::CommitUpdate => {
            update::commit_update()?;
            println!("Update committed; retained rollback binaries were removed.");
        }
    }
    Ok(())
}

/// `--log-file` (the Windows service's agent.log) is appended across restarts; start a new
/// file once it passes this size, keeping one previous `.1` copy.
const LOG_FILE_ROTATE_BYTES: u64 = 8 * 1024 * 1024;

fn rotate_log_file(path: &Path) {
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > LOG_FILE_ROTATE_BYTES) {
        let mut previous = path.as_os_str().to_owned();
        previous.push(".1");
        let _ = std::fs::rename(path, previous);
    }
}

fn append_diagnostic(log_file: Option<&Path>, message: std::fmt::Arguments<'_>) {
    if let Some(path) = log_file
        && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path)
    {
        let _ = writeln!(file, "{message}");
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let log_file = cli.log_file.clone();
    if let Some(path) = log_file.clone() {
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            append_diagnostic(Some(&path), format_args!("{panic}"));
            previous_hook(panic);
        }));
    }
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        diagnostics::append(format_args!("nanoctl: {panic}"));
        previous_hook(panic);
    }));
    if let Err(error) = init_logging(log_file.as_deref(), &cli.command) {
        append_diagnostic(
            log_file.as_deref(),
            format_args!("nanoctl command failed: {error:#}"),
        );
        return Err(error);
    }
    let result = run(cli).await;
    if let Err(error) = &result {
        diagnostics::append(format_args!("nanoctl: command failed: {error:#}"));
        append_diagnostic(
            log_file.as_deref(),
            format_args!("nanoctl command failed: {error:#}"),
        );
    }
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn log_file_rotates_only_past_the_limit() {
        let dir = std::env::temp_dir().join(format!("nanoctl-logfile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.log");
        std::fs::write(&path, b"small").unwrap();
        rotate_log_file(&path);
        assert!(path.exists());
        std::fs::write(&path, vec![b'x'; LOG_FILE_ROTATE_BYTES as usize + 1]).unwrap();
        rotate_log_file(&path);
        assert!(!path.exists());
        assert!(dir.join("agent.log.1").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn run_diagnostics_are_opt_in() {
        for (args, verbose) in [
            (vec!["nanoctl", "run"], false),
            (vec!["nanoctl", "run", "-v"], true),
            (vec!["nanoctl", "run", "--verbose"], true),
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(cli.command, Command::Run { verbose: value, .. } if value == verbose));
        }
        let cli = Cli::try_parse_from(["nanoctl", "run", "--dangerously-log-everything"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Run {
                dangerously_log_everything: true,
                ..
            }
        ));
    }

    #[test]
    fn quiet_console_prints_only_plain_status_and_agent_errors() {
        let output = Arc::new(Mutex::new(Vec::new()));
        let subscriber = quiet_console({
            let output = Arc::clone(&output);
            move || SharedOutput(Arc::clone(&output))
        });
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "nanoctl::rtc", "video REMB");
            tracing::warn!(target: "nanoctl::media", "frame discarded");
            tracing::debug!(target: "nanoctl::status", "debug details");
            tracing::info!(target: "nanoctl::status", "Viewer connected");
            tracing::warn!(target: "nanoctl::status", "Waiting for Tailscale");
            tracing::error!(target: "nanoctl::service", "Agent failed");
        });
        assert_eq!(
            *output.lock().unwrap(),
            b"Viewer connected\nWaiting for Tailscale\nAgent failed\n"
        );
    }

    struct SharedOutput(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedOutput {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}
