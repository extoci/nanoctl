#[cfg(test)]
pub(crate) mod test_alloc {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, MutexGuard};

    static ALLOC_EVENTS: AtomicU64 = AtomicU64::new(0);
    static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
    static COUNTING_ENABLED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(true);

    static COUNTING_SCOPE: Mutex<()> = Mutex::new(());

    thread_local! {
        // Snapshot calls are paired around each existing measurement. Keep the
        // lock for the entire interval, not just while reading the counters.
        static GLOBAL_MEASUREMENT: RefCell<Option<MutexGuard<'static, ()>>> = const { RefCell::new(None) };
        static THREAD_MEASUREMENT: RefCell<Option<MutexGuard<'static, ()>>> = const { RefCell::new(None) };
        static THREAD_ALLOC_EVENTS: Cell<u64> = const { Cell::new(0) };
    }

    pub struct CountingAllocator;

    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if COUNTING_ENABLED.load(Ordering::Relaxed) {
                let _ = THREAD_ALLOC_EVENTS.try_with(|events| events.set(events.get() + 1));
                ALLOC_EVENTS.fetch_add(1, Ordering::Relaxed);
                ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            }
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    pub(crate) struct AllocationCountingGuard {
        previous: bool,
        _scope: MutexGuard<'static, ()>,
    }

    impl AllocationCountingGuard {
        pub(crate) fn disabled() -> Self {
            let scope = COUNTING_SCOPE.lock().unwrap_or_else(|e| e.into_inner());
            Self {
                previous: COUNTING_ENABLED.swap(false, Ordering::SeqCst),
                _scope: scope,
            }
        }
    }

    impl Drop for AllocationCountingGuard {
        fn drop(&mut self) {
            COUNTING_ENABLED.store(self.previous, Ordering::SeqCst);
        }
    }

    // All callers take a before/after pair on the same thread. A measurement
    // owns this RAII lock between snapshots, so suppression cannot start in
    // the middle of an interval. Thread exit also releases it after a panic.
    fn paired_snapshot<T>(
        scope: &'static std::thread::LocalKey<RefCell<Option<MutexGuard<'static, ()>>>>,
        read: impl FnOnce() -> T,
    ) -> T {
        scope.with(|scope| {
            let mut active = scope.borrow_mut();
            if active.is_some() {
                let result = read();
                active.take();
                result
            } else {
                *active = Some(COUNTING_SCOPE.lock().unwrap_or_else(|e| e.into_inner()));
                read()
            }
        })
    }

    pub(crate) fn allocation_snapshot() -> (u64, u64) {
        paired_snapshot(&GLOBAL_MEASUREMENT, || {
            (
                ALLOC_EVENTS.load(Ordering::Relaxed),
                ALLOC_BYTES.load(Ordering::Relaxed),
            )
        })
    }

    pub(crate) fn thread_allocation_snapshot() -> u64 {
        paired_snapshot(&THREAD_MEASUREMENT, || THREAD_ALLOC_EVENTS.with(Cell::get))
    }
    #[test]
    fn allocation_scopes_serialize_and_restore_after_panic() {
        let (measuring_tx, measuring_rx) = std::sync::mpsc::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let measurement = std::thread::spawn(move || {
            let _ = allocation_snapshot();
            measuring_tx.send(()).unwrap();
            finish_rx.recv().unwrap();
            let _ = allocation_snapshot();
        });
        measuring_rx.recv().unwrap();
        let (suppressed_tx, suppressed_rx) = std::sync::mpsc::channel();
        let suppression = std::thread::spawn(move || {
            let result = std::panic::catch_unwind(|| {
                let _guard = AllocationCountingGuard::disabled();
                suppressed_tx.send(()).unwrap();
                panic!("exercise allocation scope unwind");
            });
            assert!(result.is_err());
            // Taking a measurement lock waits for any other suppression scope.
            let _ = allocation_snapshot();
            assert!(COUNTING_ENABLED.load(Ordering::SeqCst));
            let _ = allocation_snapshot();
        });
        assert!(
            suppressed_rx
                .recv_timeout(std::time::Duration::from_millis(20))
                .is_err()
        );
        finish_tx.send(()).unwrap();
        suppressed_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        measurement.join().unwrap();
        suppression.join().unwrap();
    }
}

#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: test_alloc::CountingAllocator = test_alloc::CountingAllocator;

#[cfg(test)]
pub(crate) mod input_timing {
    use std::time::Instant;

    #[cfg_attr(not(all(target_os = "windows", feature = "media")), allow(dead_code))]
    pub(crate) fn snapshot<const N: usize>(
        counters: &[std::sync::atomic::AtomicU64; N],
    ) -> [u64; N] {
        std::array::from_fn(|i| counters[i].load(std::sync::atomic::Ordering::Relaxed))
    }

    #[cfg_attr(not(all(target_os = "windows", feature = "media")), allow(dead_code))]
    pub(crate) fn delta<const N: usize>(
        counters: &[std::sync::atomic::AtomicU64; N],
        before: [u64; N],
    ) -> [u64; N] {
        let after = snapshot(counters);
        std::array::from_fn(|i| after[i].saturating_sub(before[i]))
    }

    fn boot() -> &'static Instant {
        static BOOT: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        BOOT.get_or_init(Instant::now)
    }

    pub(crate) fn mono_us() -> u64 {
        boot().elapsed().as_micros() as u64
    }
}

#[cfg_attr(not(feature = "media"), allow(dead_code))]
mod adaptive;
#[cfg(feature = "media")]
mod audio;
#[cfg(feature = "media")]
mod bench_content;
#[cfg(any(all(windows, feature = "media"), test))]
mod capture_gate;
#[cfg(any(feature = "media", test))]
mod clipboard;
#[cfg(feature = "media")]
mod clipboard_image;
#[cfg(feature = "udp")]
mod codec;
mod config;
mod diagnostics;
#[cfg(feature = "udp")]
mod direct;
#[cfg(feature = "udp")]
mod direct_wire;
#[cfg(any(feature = "media", test))]
#[cfg_attr(not(feature = "media"), allow(dead_code))]
mod display;
#[cfg(any(all(feature = "media", target_os = "windows"), test))]
mod dxgi_recovery;
#[allow(dead_code)]
mod flight_recorder;
#[cfg(feature = "media")]
mod gamepad;
#[allow(dead_code)]
mod gamepad_wire;
#[cfg(windows)]
mod gaming;
mod helper;
#[cfg(feature = "media")]
mod input;
#[cfg(any(feature = "media", all(test, feature = "udp")))]
mod input_thread;
mod labs;
#[cfg(all(feature = "media", target_os = "linux"))]
mod linux_encoder;
mod log_file;
#[cfg(target_os = "macos")]
mod macos_app;
#[cfg(all(feature = "media", target_os = "macos"))]
mod macos_audio;
#[cfg(all(feature = "media", target_os = "macos"))]
mod macos_encoder;
#[cfg(feature = "media")]
mod media;
#[cfg(all(
    feature = "media",
    any(target_os = "linux", target_os = "windows", test)
))]
mod nv12;
#[cfg(all(feature = "media", target_os = "linux"))]
mod nvenc_encoder;
#[cfg(feature = "media")]
mod pixel_format;
mod platform;
mod privacy;
mod recording;
#[cfg(all(windows, feature = "media"))]
mod remote_cursor;
mod self_update;
#[cfg(any(feature = "media", test))]
mod sequenced_input;
mod server;
mod service;
mod service_control;
mod service_manager;
#[cfg(any(feature = "media", test))]
mod session_input;
mod setup;
mod setup_protocol;
#[cfg(all(windows, feature = "media"))]
mod sign_in;
#[cfg(any(windows, test))]
mod supervisor;
mod tailnet;
mod terminal;
#[cfg_attr(not(feature = "media"), allow(dead_code))]
mod timeline;
mod tls;
#[cfg(all(windows, feature = "media"))]
mod tray;
mod udp_transport;
mod update;
#[allow(dead_code)]
mod update_progress;
#[cfg(feature = "media")]
mod usage;
#[cfg(all(feature = "media", target_os = "windows"))]
mod vigem_ds4;
#[cfg(any(all(feature = "media", target_os = "windows"), test))]
mod vigem_ds4_encoding;
#[cfg(feature = "web-viewer")]
mod web_viewer;
#[cfg(any(all(feature = "media", target_os = "windows"), test))]
mod windows_encode_state;
#[cfg(all(feature = "media", target_os = "windows"))]
mod windows_encoder;
#[cfg(all(feature = "media", target_os = "windows"))]
mod windows_gpu;
#[cfg(all(feature = "media", target_os = "windows"))]
mod windows_gpu_priority;
mod windows_install;
#[cfg(all(feature = "media", target_os = "windows"))]
mod windows_nvenc;

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{ColorChoice, Parser, Subcommand};
use tracing_subscriber::{
    Layer,
    filter::{LevelFilter, Targets},
    layer::SubscriberExt,
    util::SubscriberInitExt,
};

use crate::config::AgentConfig;

#[derive(Debug, Parser)]
#[command(
    name = "nanoctl",
    version,
    about = "Remote desktop over Tailscale",
    help_template = "{name} {version}  ·  {about}\n\n{usage-heading} {usage}\n\n{all-args}",
    styles = terminal::help_styles(),
    disable_version_flag = true,
    arg(clap::Arg::new("version")
        .short('V')
        .visible_short_alias('v')
        .display_order(100)
        .long("version")
        .action(clap::ArgAction::Version)
        .help("Show the version")),
    color = if terminal::supports_styling() { ColorChoice::Auto } else { ColorChoice::Never }
)]
struct Cli {
    /// Use this configuration file.
    #[arg(long, global = true, value_name = "FILE", display_order = 90)]
    config: Option<PathBuf>,

    /// Write this marker after the service has initialized and remove it on exit.
    #[arg(long, global = true, hide = true)]
    ready_file: Option<PathBuf>,

    /// Bind the readiness marker to one installer transaction.
    #[arg(long, global = true, hide = true)]
    ready_token: Option<String>,

    /// Write diagnostics to a file.
    #[arg(long, global = true, value_name = "FILE", display_order = 91)]
    log_file: Option<PathBuf>,

    #[cfg(windows)]
    #[arg(long, hide = true)]
    supervised_worker: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Benchmark {
    /// Compare standard and experimental NVENC AV1 on identical gaming and scrolling frames.
    #[cfg(all(windows, feature = "media"))]
    Av1 {
        #[arg(long, default_value_t = 12000, value_parser = clap::value_parser!(u32).range(1000..=200000))]
        bitrate_kbps: u32,
        /// Compare driver completion events with synchronous output at identical quality.
        #[arg(long)]
        events: bool,
        /// Also score decoded picture similarity with this FFmpeg executable.
        #[arg(long)]
        ffmpeg: Option<PathBuf>,
    },
    /// Measure input to visible marker latency on Windows with an iPhone viewer.
    Gaming {
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(5..=120))]
        seconds: u64,
        /// Also capture PresentMon data for this game executable.
        #[arg(long, value_name = "GAME.EXE")]
        game: Option<String>,
        /// Write a self-contained waterfall report to a new file.
        #[arg(long, value_name = "REPORT.HTML")]
        output: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum ServiceCommand {
    /// Start the host now and at sign-in.
    On {
        /// Enable auto-update in the background service.
        #[arg(long, conflicts_with = "no_auto_update")]
        auto_update: bool,
        /// Disable auto-update in the background service.
        #[arg(long)]
        no_auto_update: bool,
    },
    /// Stop the host and disable automatic startup.
    Off,
    /// Show the service status.
    Status,
    /// Apply first-install service preferences.
    #[command(hide = true)]
    Onboard {
        /// Allow the first-install prompts for a fresh installation.
        #[arg(long)]
        fresh_install: bool,
    },
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Command {
    /// What the app asks of this program.
    #[command(hide = true)]
    Helper {
        #[command(subcommand)]
        action: helper::Action,
    },
    /// The Windows service of the sign-in screen Lab.
    #[cfg(all(windows, feature = "media"))]
    #[command(hide = true)]
    SignInService,
    /// The agent which that service starts.
    #[cfg(all(windows, feature = "media"))]
    #[command(hide = true)]
    SignInAgent,
    /// Measure stream performance.
    #[command(display_order = 11)]
    Bench {
        #[command(subcommand)]
        command: Benchmark,
    },
    /// Manage experimental features.
    #[command(display_order = 10)]
    Labs {
        #[command(subcommand)]
        command: Option<labs::Action>,
    },
    /// Start the host or show its URL if already running.
    #[command(display_order = 1)]
    Run {
        /// Show detailed diagnostics.
        #[arg(short, long)]
        verbose: bool,
        /// Record everything until Ctrl+C, then save one large file for coding agents. Also works
        /// while the agent is already running.
        #[arg(long, hide = true)]
        dangerously_log_everything: bool,
    },
    /// Stop the host.
    #[command(display_order = 4)]
    Stop,
    /// Install nanoctl on Windows.
    #[command(display_order = 12)]
    Install {
        /// Install without enabling automatic start at Windows sign-in.
        #[arg(long)]
        no_service: bool,
        /// Install the programs without starting to share this computer.
        #[arg(long, hide = true)]
        no_start: bool,
        /// Enable auto-update in the background service.
        #[arg(long, conflicts_with = "no_auto_update")]
        auto_update: bool,
        /// Disable auto-update in the background service.
        #[arg(long)]
        no_auto_update: bool,
        /// Delete the source executable after installation completes.
        #[arg(long)]
        cleanup_source: bool,
        /// Skip interactive confirmation prompts.
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Remove nanoctl and its background service.
    #[command(display_order = 13)]
    Uninstall {
        /// Also remove configuration files and logs.
        #[arg(long)]
        purge: bool,
        /// Skip interactive confirmation prompts.
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Manage automatic startup at sign-in.
    #[command(display_order = 5)]
    Service {
        #[command(subcommand)]
        command: Option<ServiceCommand>,
    },
    /// Install the latest verified release.
    #[command(display_order = 6)]
    Update {
        /// Check without installing.
        #[arg(long)]
        check: bool,
        /// Install a specific release.
        #[arg(long, value_name = "VERSION", conflicts_with_all = ["alpha", "track"])]
        version: Option<String>,
        /// Use alpha for this update only.
        #[arg(long, conflicts_with = "track")]
        alpha: bool,
        /// Save the update track.
        #[arg(long, alias = "channel", value_enum, value_name = "TRACK")]
        track: Option<config::UpdateChannel>,
    },
    /// Check whether this host is ready to stream.
    #[command(display_order = 7)]
    Doctor {
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Capture and encode real frames for a bounded native media acceptance run.
    #[cfg(feature = "media")]
    #[command(hide = true)]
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
    /// Encode deterministic gaming-realistic synthetic content through the real
    /// capture/encode pipeline for reproducible codec benchmarks.
    #[cfg(feature = "media")]
    #[command(hide = true)]
    MediaBench {
        /// Codec to encode: h264, hevc or av1.
        #[arg(long, default_value = "h264")]
        codec: String,
        /// Duration of the run in seconds.
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..=600))]
        seconds: u64,
        /// Content width in pixels.
        #[arg(long, default_value_t = 1920)]
        width: u32,
        /// Content height in pixels.
        #[arg(long, default_value_t = 1080)]
        height: u32,
        /// Content seed; the same seed reproduces identical frames everywhere.
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// Write the concatenated encoded bitstream here for offline quality analysis.
        #[arg(long)]
        bitstream_out: Option<PathBuf>,
        /// Write the raw RGBA source frames to this path for external quality analysis.
        #[arg(long)]
        source_out: Option<PathBuf>,
        /// Synthetic content family: "gaming" (default) or "text" (scrolling code editor).
        #[arg(long, default_value = "gaming")]
        scene: String,
        /// Stop after exactly this many generated frames instead of only the time limit.
        /// Overrides --seconds. Encoders may skip frames under bitrate pressure.
        #[arg(long)]
        frames: Option<u64>,
        /// Also decode each access unit in-process and report PSNR (H.264 only).
        #[arg(long)]
        psnr: bool,
        /// Override the encoder bitrate target in kbps.
        #[arg(long)]
        bitrate_kbps: Option<u32>,
        /// Override the frame rate cap.
        #[arg(long)]
        fps: Option<u16>,
        /// Encoder preference: auto, hardware or software.
        #[arg(long)]
        encoder: Option<String>,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create a diagnostic report.
    #[command(display_order = 8)]
    Debug {
        /// Recent agent log lines to include.
        #[arg(long, default_value_t = diagnostics::REPORT_LOG_LINES)]
        lines: usize,
        /// Also write the report to this file.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Show the current settings with secrets hidden.
    #[command(display_order = 9)]
    Config {
        /// Remove keys that nanoctl ignores from the file.
        #[arg(long)]
        clean: bool,
    },
    /// Print the configuration path used by this invocation.
    #[command(hide = true)]
    Paths,
    /// The same as `--version`, which is what the help lists.
    #[command(hide = true)]
    Version,
    /// Show the host URL for the viewer.
    #[command(display_order = 2)]
    Url {
        /// Wait briefly for the running agent to open its tailnet listener.
        #[arg(long)]
        wait: bool,
    },
    /// Open the nanoctl window.
    #[command(display_order = 3)]
    Open,
    /// Verify a signed update manifest and print the artifact for this executable.
    #[command(hide = true)]
    VerifyUpdate {
        manifest: PathBuf,
        /// Base64-encoded 32-byte Ed25519 public key.
        #[arg(long)]
        public_key: String,
    },
    /// Verify and download an update into a private staging directory.
    #[command(hide = true)]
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
    #[command(hide = true)]
    ActivateUpdate {
        manifest: PathBuf,
        /// Base64-encoded 32-byte Ed25519 public key.
        #[arg(long)]
        public_key: String,
    },
    /// Restore the binary retained by the last update activation.
    #[command(hide = true)]
    RollbackUpdate,
    /// Commit a healthy update and delete retained rollback binaries.
    #[command(hide = true)]
    CommitUpdate,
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
    let registry = tracing_subscriber::registry()
        .with(diagnostics)
        .with(flight_recorder::tracing_layer());
    let env_filter = std::env::var("RUST_LOG")
        .ok()
        .and_then(|value| value.parse::<Targets>().ok());
    if log_file.is_none()
        && env_filter.is_none()
        && matches!(command, Command::Run { verbose: false, .. })
    {
        registry.with(quiet_layer(std::io::stdout)).init();
        return Ok(());
    }
    let filter = env_filter.unwrap_or_else(|| {
        Targets::new().with_target(
            "nanoctl",
            if matches!(
                command,
                Command::Run {
                    dangerously_log_everything: true,
                    ..
                }
            ) {
                LevelFilter::DEBUG
            } else {
                LevelFilter::INFO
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
        if matches!(command, Command::Url { .. } | Command::Helper { .. }) {
            registry
                .with(layer.with_writer(std::io::stderr).with_filter(filter))
                .init();
        } else {
            registry.with(layer.with_filter(filter)).init();
        }
    }
    Ok(())
}

pub(crate) async fn resolve_viewer_url(
    config: &config::TailnetConfig,
    wait: bool,
) -> Result<String> {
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
    tls::viewer_url(&node, config.port, tls.config.is_some())
        .context("Tailscale has no viewer address")
}

async fn print_viewer_url(config: &config::TailnetConfig, wait: bool) -> Result<()> {
    let url = resolve_viewer_url(config, wait).await?;
    println!("{url}");
    Ok(())
}

/// The window is a separate program beside this one.
fn open_app() -> Result<()> {
    let name = if cfg!(windows) {
        "nanoctl-app.exe"
    } else {
        "nanoctl-app"
    };
    let app = std::fs::canonicalize(std::env::current_exe()?)?.with_file_name(name);
    if !app.is_file() {
        anyhow::bail!("The nanoctl app is not here. Install nanoctl again to get it.");
    }
    #[cfg(windows)]
    windows_install::open_as_user(&app)?;
    #[cfg(not(windows))]
    std::process::Command::new(app).spawn()?;
    Ok(())
}

async fn run(cli: Cli) -> Result<()> {
    if matches!(cli.command, Command::Run { .. } | Command::Debug { .. }) {
        labs::init()?;
    }
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("cannot install TLS provider"))?;
    let explicit_config = cli.config;
    let config_path = explicit_config
        .clone()
        .unwrap_or(AgentConfig::default_path()?);

    match cli.command {
        #[cfg(all(windows, feature = "media"))]
        Command::Bench {
            command:
                Benchmark::Av1 {
                    bitrate_kbps,
                    events,
                    ffmpeg,
                },
        } => {
            let quality = AgentConfig::load_or_default(&config_path)?.quality;
            windows_nvenc::compare(
                quality.latency_mode,
                bitrate_kbps,
                events,
                ffmpeg.as_deref(),
            )?;
        }
        Command::Bench {
            command:
                Benchmark::Gaming {
                    seconds,
                    game,
                    output,
                },
        } => {
            #[cfg(windows)]
            {
                labs::init()?;
                gaming::run(seconds, game, output)?;
            }
            #[cfg(not(windows))]
            {
                let _ = (seconds, game, output);
                anyhow::bail!("Run nanoctl bench gaming on the Windows host.");
            }
        }
        #[cfg(all(windows, feature = "media"))]
        Command::SignInService => tokio::task::block_in_place(sign_in::run_service)?,
        #[cfg(all(windows, feature = "media"))]
        Command::SignInAgent => {
            sign_in::run_agent(AgentConfig::load_or_default(&config_path)?).await?;
        }
        Command::Labs { command } => labs::run(command).await?,
        Command::Run {
            dangerously_log_everything,
            ..
        } => {
            let config = AgentConfig::load_or_default(&config_path)?;
            config.validate()?;
            crate::diagnostics::event(
                "host.process.start",
                serde_json::json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "labs": labs::active(),
                    "platform": crate::platform::PLATFORM,
                    "arch": crate::platform::ARCHITECTURE,
                    "quality": serde_json::to_value(&config.quality).unwrap_or_default(),
                    "features": {
                        "remoteInput": config.features.remote_input,
                        "clipboard": config.features.clipboard,
                        "systemAudio": config.features.system_audio,
                        "directConnection": config.features.direct_connection,
                    },
                }),
            );
            #[cfg(windows)]
            if cli.supervised_worker {
                return service::run_worker(config).await;
            }
            match service_control::ServiceControl::acquire()? {
                service_control::StartOutcome::Acquired(control) => {
                    #[cfg(target_os = "macos")]
                    macos_app::settle(config.features.remote_input);
                    tracing::info!(target: "nanoctl::status", "nanoctl {} starting", env!("CARGO_PKG_VERSION"));
                    tracing::info!(target: "nanoctl::status", elements = ?labs::active(), "Labs");
                    #[cfg(all(windows, feature = "media"))]
                    if windows_install::is_elevated() {
                        tokio::spawn(sign_in::follow_lab(config.clone()));
                    }
                    #[cfg(windows)]
                    if cli.ready_file.is_none() && cli.ready_token.is_none() {
                        loop {
                            supervisor::run(&control).await?;
                            if !service_control::take_restart() {
                                return Ok(());
                            }
                        }
                    }
                    service::run(config, control, cli.ready_file, cli.ready_token).await?;
                }
                service_control::StartOutcome::AlreadyRunning => {
                    if cli.ready_file.is_some() {
                        anyhow::bail!("the nanoctl background agent is already running");
                    }
                    println!("nanoctl is already running.");
                    if dangerously_log_everything {
                        return recording::attach().await;
                    }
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
        Command::Install {
            no_service,
            no_start,
            auto_update,
            no_auto_update,
            cleanup_source,
            yes,
        } => {
            let options = windows_install::InstallOptions {
                no_service,
                no_start,
                auto_update: if auto_update {
                    Some(true)
                } else if no_auto_update {
                    Some(false)
                } else {
                    None
                },
                cleanup_source,
                yes,
            };
            windows_install::run_install(options, explicit_config.as_deref(), &config_path).await?;
        }
        Command::Uninstall { purge, yes } => {
            let options = windows_install::UninstallOptions { purge, yes };
            windows_install::run_uninstall(options, &config_path).await?;
        }
        Command::Service { command } => {
            let action = match command.unwrap_or(ServiceCommand::Status) {
                ServiceCommand::On {
                    auto_update,
                    no_auto_update,
                } => service_manager::ServiceAction::On {
                    auto_update: if auto_update {
                        Some(true)
                    } else if no_auto_update {
                        Some(false)
                    } else {
                        None
                    },
                },
                ServiceCommand::Off => service_manager::ServiceAction::Off,
                ServiceCommand::Status => service_manager::ServiceAction::Status,
                ServiceCommand::Onboard { fresh_install } => {
                    service_manager::ServiceAction::Onboard { fresh_install }
                }
            };
            service_manager::run_service_action(action, explicit_config.as_deref(), &config_path)
                .await?;
        }
        Command::Update {
            check,
            version,
            alpha,
            track,
        } => {
            self_update::run_update(check, version, alpha, track, &config_path).await?;
        }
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
            labs::init()?;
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
        #[cfg(feature = "media")]
        Command::MediaBench {
            codec,
            seconds,
            width,
            height,
            seed,
            bitstream_out,
            source_out,
            scene,
            frames,
            bitrate_kbps,
            fps,
            encoder,
            psnr,
            json,
        } => {
            let mut config = AgentConfig::load_or_default(&config_path)?;
            if let Some(bitrate_kbps) = bitrate_kbps {
                config.quality.max_bitrate_kbps = bitrate_kbps;
            }
            if let Some(fps) = fps {
                config.quality.max_fps = fps;
            }
            if let Some(encoder) = &encoder {
                config.quality.encoder = match encoder.to_ascii_lowercase().as_str() {
                    "auto" => crate::config::EncoderPreference::Auto,
                    "hardware" => crate::config::EncoderPreference::Hardware,
                    "software" => crate::config::EncoderPreference::Software,
                    _ => anyhow::bail!("encoder must be auto, hardware or software"),
                };
            }
            config.validate()?;
            let codec = crate::codec::VideoCodec::parse(&codec)?;
            let scene_kind = crate::bench_content::SceneKind::parse(&scene)
                .ok_or_else(|| anyhow::anyhow!("scene must be gaming or text"))?;
            let report = crate::media::run_bench(
                &config.quality,
                codec,
                seconds,
                width,
                height,
                seed,
                bitstream_out.as_deref(),
                source_out.as_deref(),
                frames,
                psnr,
                scene_kind,
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "media-bench codec={} backend={} generated={} frames={} fps={:.2} bitrate_kbps={:.2} encode_p50_ms={:.2} encode_p95_ms={:.2} keyframes={}",
                    report.codec,
                    report.backend,
                    report.generated_frames,
                    report.frames,
                    report.frames_per_second,
                    report.average_bitrate_kbps,
                    report.encode_p50_milliseconds,
                    report.encode_p95_milliseconds,
                    report.keyframes,
                );
            }
        }
        Command::Debug { lines, output } => {
            let config = AgentConfig::load_or_default(&config_path)?;
            let report = diagnostics::report(&config, Some(&config_path), lines).await;
            print!("{report}");
            if let Some(path) = output {
                std::fs::write(&path, &report)
                    .with_context(|| format!("cannot write {}", path.display()))?;
                eprintln!("Debug report written to {}", path.display());
            }
        }
        Command::Config { clean: true } => {
            let removed = AgentConfig::clean(&config_path)?;
            if !removed.is_empty() {
                println!(
                    "Removed old settings that nanoctl ignores: {}",
                    removed.join(", ")
                );
            }
        }
        Command::Config { clean: false } => {
            let config = AgentConfig::load_or_default(&config_path)?;
            println!(
                "# tailnet.serve_loopback: only enable on single-user machines when fronted by tailscale serve"
            );
            println!("{}", toml::to_string_pretty(&config)?);
        }
        Command::Paths => {
            println!("config={}", config_path.display());
        }
        Command::Helper { action } => helper::run(action, &config_path).await?,
        Command::Url { wait } => {
            let config = AgentConfig::load_or_default(&config_path)?;
            print_viewer_url(&config.tailnet, wait).await?;
        }
        Command::Version => println!("nanoctl {}", env!("CARGO_PKG_VERSION")),
        Command::Open => open_app()?,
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
    flight_recorder::shutdown();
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

fn main() -> Result<()> {
    #[cfg(feature = "svt-av1")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--svt-notices")) {
        print!("{}", include_str!("svt-notices.txt"));
        return Ok(());
    }
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .thread_keep_alive(Duration::from_secs(10))
        .enable_all()
        .build()
        .context("cannot initialize async runtime")?;
    runtime.block_on(async_main())?;
    if service_control::take_restart() {
        drop(runtime);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            return Err(std::process::Command::new(std::env::current_exe()?)
                .args(std::env::args_os().skip(1))
                .exec())
            .context("cannot restart nanoctl");
        }
        // The scheduled task owns the process and its job object.
        #[cfg(windows)]
        std::process::exit(75);
    }
    Ok(())
}

async fn async_main() -> Result<()> {
    #[cfg(windows)]
    if std::env::args_os().count() <= 1 && windows_install::opened_from_explorer() {
        return windows_install::open_or_install();
    }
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
    // The supervisor holds the switch for its worker.
    #[cfg(windows)]
    let holds_switch = !cli.supervised_worker;
    #[cfg(not(windows))]
    let holds_switch = true;
    let recording = if holds_switch
        && matches!(
            cli.command,
            Command::Run {
                dangerously_log_everything: true,
                ..
            }
        ) {
        Some((recording::Switch::hold()?, cli.config.clone()))
    } else {
        None
    };
    let mut result = run(cli).await;
    if let Some((switch, config_path)) = recording {
        result = result.and(switch.finish(config_path).await);
    }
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
    fn update_is_user_facing_and_internal_commands_are_hidden() {
        use clap::CommandFactory;

        let help = Cli::command().render_help().to_string();
        assert!(help.contains("update"));
        assert!(help.contains("install"));
        assert!(help.contains("uninstall"));
        assert!(!help.contains("ready-file"));
        assert!(!help.contains("ready-token"));
        for internal in [
            "helper",
            "no-start",
            "media-smoke",
            "paths",
            "verify-update",
            "stage-update",
            "activate-update",
            "rollback-update",
            "commit-update",
        ] {
            assert!(!help.contains(internal), "{internal} leaked into help");
        }

        let cli = Cli::try_parse_from(["nanoctl", "update", "--check"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Update {
                check: true,
                version: None,
                alpha: false,
                track: None,
            }
        ));
        assert!(
            Cli::try_parse_from(["nanoctl", "rollback-update"]).is_ok(),
            "hidden compatibility command must still parse"
        );

        let run_help = Cli::command()
            .find_subcommand_mut("run")
            .unwrap()
            .render_help()
            .to_string();
        assert!(!run_help.contains("dangerously-log-everything"));
    }

    #[test]
    fn the_app_can_ask_for_everything_it_needs() {
        for args in [
            &["status"][..],
            &["check-certificate"],
            &["certificate"],
            &["find"],
            &["hosting"],
            &["share", "always"],
            &["share", "once"],
            &["share", "off"],
            &["update"],
            &["update", "--check"],
            &["labs"],
            &["labs", "--choose"],
            &["report"],
            &["report", "https://office.example.ts.net:7337"],
            &["record"],
            &[
                "send-recording",
                "https://office.example.ts.net:7337",
                "1",
                "older-file",
                "newer-file",
            ],
            &[
                "fetch-recording",
                "https://office.example.ts.net:7337",
                "folder",
            ],
            &["driver"],
        ] {
            let all = ["nanoctl", "helper"].iter().chain(args);
            assert!(Cli::try_parse_from(all).is_ok(), "{args:?}");
        }
    }

    #[test]
    fn update_cli_parses_alpha_and_track_flags() {
        let alpha = Cli::try_parse_from(["nanoctl", "update", "--alpha"]).unwrap();
        assert!(matches!(
            alpha.command,
            Command::Update {
                check: false,
                version: None,
                alpha: true,
                track: None,
            }
        ));
        let track = Cli::try_parse_from(["nanoctl", "update", "--track", "alpha"]).unwrap();
        assert!(matches!(
            track.command,
            Command::Update {
                check: false,
                version: None,
                alpha: false,
                track: Some(config::UpdateChannel::Alpha),
            }
        ));
        let alias =
            Cli::try_parse_from(["nanoctl", "update", "--channel", "stable", "--check"]).unwrap();
        assert!(matches!(
            alias.command,
            Command::Update {
                check: true,
                version: None,
                alpha: false,
                track: Some(config::UpdateChannel::Stable),
            }
        ));
        assert!(
            Cli::try_parse_from(["nanoctl", "update", "--alpha", "--track", "stable"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["nanoctl", "update", "--alpha", "--version", "3.0.0"]).is_err()
        );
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
