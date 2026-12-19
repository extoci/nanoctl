//! Always-on diagnostics log and the paste-ready `nanoctl debug` report built from it.

use std::{
    fmt::Write as _,
    fs::{File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use directories::ProjectDirs;
use tracing_subscriber::{
    Layer,
    filter::{LevelFilter, Targets},
    fmt::{
        format::Writer,
        time::{FormatTime, SystemTime as TracingSystemTime},
    },
    registry::LookupSpan,
};

use crate::config::AgentConfig;

/// Rotate at this size, keeping one previous file: bounded disk use, hours of history.
const LOG_LIMIT: u64 = 2 * 1024 * 1024;
pub const REPORT_LOG_LINES: usize = 400;

pub fn log_path() -> Option<PathBuf> {
    ProjectDirs::from("dev", "nanoctl", "nanoctl").map(|project| {
        project
            .data_local_dir()
            .join("logs")
            .join("diagnostics.log")
    })
}

fn logs_directory() -> Option<PathBuf> {
    ProjectDirs::from("dev", "nanoctl", "nanoctl")
        .map(|project| project.data_local_dir().join("logs"))
}

/// `dangerously-log-everything` is intentionally disk-hungry, but still bounded:
/// each side keeps the current file plus seven 64 MiB rotations. The ordinary
/// diagnostics log remains small and separate so the verbose stream cannot
/// evict the baseline debugging history.
const DANGEROUS_LOG_LIMIT: u64 = 64 * 1024 * 1024;
const DANGEROUS_LOG_ROTATIONS: usize = 7;
const MAX_CLIENT_LOG_BATCH_BYTES: usize = 256 * 1024;
const MAX_CLIENT_LOG_LINE_BYTES: usize = 16 * 1024;
const MAX_CLIENT_LOG_LINES_PER_BATCH: usize = 1_000;

static DANGEROUS_ENABLED: AtomicBool = AtomicBool::new(false);
static PROCESS_STARTED: OnceLock<Instant> = OnceLock::new();
static HOST_EVENTS: OnceLock<Option<EventLog>> = OnceLock::new();
static CLIENT_EVENTS: OnceLock<Option<EventLog>> = OnceLock::new();

struct EventLog {
    path: PathBuf,
    state: Mutex<Option<(File, u64)>>,
    sequence: AtomicU64,
}

impl EventLog {
    fn open(path: &Path) -> std::io::Result<(File, u64)> {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(path)?;
        let size = file.metadata()?.len();
        Ok((file, size))
    }

    fn rotated(path: &Path, generation: usize) -> PathBuf {
        if generation == 0 {
            return path.to_owned();
        }
        path.with_extension(format!("ndjson.{generation}"))
    }

    fn rotate(path: &Path) {
        let oldest = Self::rotated(path, DANGEROUS_LOG_ROTATIONS);
        if oldest.exists() {
            let _ = std::fs::remove_file(&oldest);
        }
        for generation in (1..DANGEROUS_LOG_ROTATIONS).rev() {
            let from = Self::rotated(path, generation);
            let to = Self::rotated(path, generation + 1);
            if from.exists() {
                if generation + 1 > DANGEROUS_LOG_ROTATIONS {
                    let _ = std::fs::remove_file(&from);
                } else {
                    let _ = std::fs::rename(&from, &to);
                }
            }
        }
        if path.exists() {
            let _ = std::fs::rename(path, Self::rotated(path, 1));
        }
    }

    fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state
            .as_ref()
            .is_none_or(|(_, size)| *size + bytes.len() as u64 >= DANGEROUS_LOG_LIMIT)
        {
            if state.take().is_some() {
                Self::rotate(&self.path);
            }
            *state = Some(Self::open(&self.path)?);
        }
        let (file, size) = state.as_mut().expect("event log opened");
        file.write_all(bytes)?;
        *size += bytes.len() as u64;
        Ok(())
    }

    /// Allocating a sequence and writing while holding the same mutex keeps
    /// file order identical to sequence order even when several media/RTC
    /// tasks emit diagnostics concurrently.
    fn write_host_event(&self, event: &str, fields: serde_json::Value) -> std::io::Result<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut object = serde_json::Map::new();
        object.insert("v".into(), serde_json::json!(1));
        object.insert("side".into(), serde_json::json!("host"));
        object.insert("event".into(), serde_json::json!(event));
        object.insert(
            "seq".into(),
            serde_json::json!(self.sequence.fetch_add(1, Ordering::Relaxed) + 1),
        );
        object.insert("tsMs".into(), serde_json::json!(epoch_ms()));
        object.insert("monoMs".into(), serde_json::json!(monotonic_ms()));
        if let serde_json::Value::Object(fields) = fields {
            object.extend(fields);
        }
        let mut line = serde_json::to_string(&serde_json::Value::Object(object))
            .unwrap_or_else(|_| "{\"event\":\"diagnostics.serialization-error\"}".into());
        line.push('\n');
        let bytes = line.as_bytes();
        if state
            .as_ref()
            .is_none_or(|(_, size)| *size + bytes.len() as u64 >= DANGEROUS_LOG_LIMIT)
        {
            if state.take().is_some() {
                Self::rotate(&self.path);
            }
            *state = Some(Self::open(&self.path)?);
        }
        let (file, size) = state.as_mut().expect("event log opened");
        file.write_all(bytes)?;
        *size += bytes.len() as u64;
        Ok(())
    }
}

fn event_log(slot: &'static OnceLock<Option<EventLog>>, name: &str) -> Option<&'static EventLog> {
    slot.get_or_init(|| {
        let path = logs_directory()?.join(name);
        private_directory(path.parent()?).ok()?;
        let (file, size) = EventLog::open(&path).ok()?;
        Some(EventLog {
            path,
            state: Mutex::new(Some((file, size))),
            sequence: AtomicU64::new(0),
        })
    })
    .as_ref()
}

fn host_event_log() -> Option<&'static EventLog> {
    event_log(&HOST_EVENTS, "dangerous-host.ndjson")
}

fn client_event_log() -> Option<&'static EventLog> {
    event_log(&CLIENT_EVENTS, "dangerous-client.ndjson")
}

fn monotonic_ms() -> u128 {
    PROCESS_STARTED
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis()
}

fn epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

pub fn dangerously_enabled() -> bool {
    DANGEROUS_ENABLED.load(Ordering::Acquire)
        || std::env::var("NANOCTL_DANGEROUSLY_LOG_EVERYTHING")
            .ok()
            .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes"))
}

pub fn enable_dangerously_log_everything() {
    DANGEROUS_ENABLED.store(true, Ordering::Release);
    event(
        "diagnostics.enabled",
        serde_json::json!({
            "mode": "dangerously-log-everything",
            "hostLog": logs_directory().map(|path| path.join("dangerous-host.ndjson").display().to_string()),
            "clientLog": logs_directory().map(|path| path.join("dangerous-client.ndjson").display().to_string()),
            "rotationBytes": DANGEROUS_LOG_LIMIT,
            "rotations": DANGEROUS_LOG_ROTATIONS,
        }),
    );
}

/// Paths the user should zip after a dangerous-logging run. They are paths, not
/// evidence that both files have been written yet.
pub fn dangerous_log_paths() -> Vec<PathBuf> {
    logs_directory()
        .map(|directory| {
            vec![
                directory.join("dangerous-host.ndjson"),
                directory.join("dangerous-client.ndjson"),
            ]
        })
        .unwrap_or_default()
}

/// Appends one structured host event. Fields must be metadata only: timings,
/// counters, sizes, states and correlation identifiers — never pixels,
/// compressed bitstream contents, clipboard text, key contents or credentials.
pub fn event(event: &str, fields: serde_json::Value) {
    event_lazy(event, move || fields);
}

/// Appends one structured host event whose fields are built only when at least
/// one structured recording mode is enabled.
pub fn event_lazy(event: &str, fields: impl FnOnce() -> serde_json::Value) {
    event_lazy_routed(
        event,
        fields,
        crate::flight_recorder::enabled(),
        dangerously_enabled(),
        |event, fields| crate::flight_recorder::record_dynamic_json("diagnostics", event, fields),
        |event, fields| {
            if let Some(log) = host_event_log() {
                let _ = log.write_host_event(event, fields);
            }
        },
    );
}

fn event_lazy_routed(
    event: &str,
    fields: impl FnOnce() -> serde_json::Value,
    flight_enabled: bool,
    dangerous_enabled: bool,
    record_flight: impl FnOnce(&str, serde_json::Value),
    record_dangerous: impl FnOnce(&str, serde_json::Value),
) {
    if !flight_enabled && !dangerous_enabled {
        return;
    }
    let fields = fields();
    if flight_enabled {
        record_flight(event, fields.clone());
    }
    if dangerous_enabled {
        record_dangerous(event, fields);
    }
}

/// Validates and appends a browser-uploaded NDJSON batch. The endpoint accepts
/// only structured objects from the client side; arbitrary text cannot poison
/// the machine-correlated log stream.
pub fn append_client_ndjson(batch: &str) -> std::result::Result<usize, String> {
    if !dangerously_enabled() {
        return Err("dangerous logging is not enabled".into());
    }
    if batch.len() > MAX_CLIENT_LOG_BATCH_BYTES {
        return Err(format!(
            "client log batch exceeds {} bytes",
            MAX_CLIENT_LOG_BATCH_BYTES
        ));
    }
    let Some(log) = client_event_log() else {
        return Err("client event log is unavailable".into());
    };
    let mut accepted = 0_usize;
    let mut out = String::with_capacity(batch.len());
    for line in batch.lines().filter(|line| !line.trim().is_empty()) {
        if accepted >= MAX_CLIENT_LOG_LINES_PER_BATCH {
            return Err("client log batch has too many lines".into());
        }
        if line.len() > MAX_CLIENT_LOG_LINE_BYTES {
            return Err("client log line is too large".into());
        }
        let value: serde_json::Value = serde_json::from_str(line)
            .map_err(|_| "client log line is not valid JSON".to_owned())?;
        let object = value
            .as_object()
            .ok_or_else(|| "client log line is not an object".to_owned())?;
        if object.get("side").and_then(serde_json::Value::as_str) != Some("client")
            || object
                .get("event")
                .and_then(serde_json::Value::as_str)
                .is_none_or(|event| event.is_empty() || event.len() > 128)
        {
            return Err("client log line is missing a valid side/event".into());
        }
        out.push_str(line);
        out.push('\n');
        accepted += 1;
    }
    log.write(out.as_bytes())
        .map_err(|error| format!("cannot write client event log: {error}"))?;
    Ok(accepted)
}

struct RotatingLog {
    path: PathBuf,
    state: Mutex<Option<(File, u64)>>,
}

impl RotatingLog {
    fn open(path: &Path) -> std::io::Result<(File, u64)> {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(path)?;
        let size = file.metadata()?.len();
        Ok((file, size))
    }

    fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.as_ref().is_none_or(|(_, size)| *size >= LOG_LIMIT) {
            if state.take().is_some() {
                let _ = std::fs::rename(&self.path, self.path.with_extension("log.1"));
            }
            *state = Some(Self::open(&self.path)?);
        }
        let (file, size) = state.as_mut().expect("log opened");
        file.write_all(bytes)?;
        *size += bytes.len() as u64;
        Ok(())
    }
}

struct LogWriter(&'static RotatingLog);

impl Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn private_directory(directory: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

static LOG: OnceLock<Option<RotatingLog>> = OnceLock::new();

fn rotating_log(path: PathBuf) -> Option<&'static RotatingLog> {
    LOG.get_or_init(|| {
        private_directory(path.parent()?).ok()?;
        let (file, size) = RotatingLog::open(&path).ok()?;
        Some(RotatingLog {
            path,
            state: Mutex::new(Some((file, size))),
        })
    })
    .as_ref()
}

/// Info-level agent events, independent of the console verbosity, so `nanoctl debug` and the
/// viewer's debug copy always have history. `RUST_LOG` raises or lowers the level.
pub fn layer<S>() -> Option<impl Layer<S>>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    let log = rotating_log(log_path()?)?;
    let filter = std::env::var("RUST_LOG")
        .ok()
        .and_then(|value| value.parse::<Targets>().ok())
        .unwrap_or_else(|| Targets::new().with_target("nanoctl", LevelFilter::INFO));
    Some(
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(move || LogWriter(log))
            .with_filter(filter),
    )
}

/// Appends a raw line (panics, fatal command errors) once the diagnostics log is open.
pub fn append(message: std::fmt::Arguments<'_>) {
    if let Some(log) = LOG.get().and_then(Option::as_ref) {
        let _ = log.write(format!("{} ERROR {message}\n", now()).as_bytes());
    }
}

/// The last `lines` lines across the rotated and current log files.
pub fn tail(path: &Path, lines: usize) -> Option<String> {
    let text = read_log(path)?;
    let all: Vec<&str> = text.lines().collect();
    Some(all[all.len().saturating_sub(lines)..].join("\n"))
}

fn read_log(path: &Path) -> Option<String> {
    let mut text = std::fs::read_to_string(path.with_extension("log.1")).unwrap_or_default();
    text.push_str(&std::fs::read_to_string(path).ok()?);
    Some(text)
}

const REPORT_WARNINGS: usize = 40;

/// Distinct WARN/ERROR lines from the whole log, so failures older than the tail survive:
/// `(count, last timestamp, line without timestamp)`, most recent last.
fn warnings(text: &str, limit: usize) -> Vec<(usize, &str, &str)> {
    let mut seen: Vec<(usize, &str, &str)> = Vec::new();
    for line in text.lines() {
        let Some((time, rest)) = line.split_once(' ') else {
            continue;
        };
        let rest = rest.trim_start();
        if !(rest.starts_with("WARN ") || rest.starts_with("ERROR ")) {
            continue;
        }
        if let Some(index) = seen.iter().position(|(_, _, known)| *known == rest) {
            let (count, _, _) = seen.remove(index);
            seen.push((count + 1, time, rest));
        } else {
            seen.push((1, time, rest));
        }
    }
    let skip = seen.len().saturating_sub(limit);
    seen.split_off(skip)
}

fn os_version() -> String {
    fn output(program: &str, arguments: &[&str]) -> Option<String> {
        let mut command = std::process::Command::new(program);
        command.args(arguments).stdin(std::process::Stdio::null());
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
        let output = command.output().ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .filter(|text| !text.is_empty())
    }
    #[cfg(target_os = "linux")]
    let name = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("PRETTY_NAME="))
                .map(|name| name.trim_matches('"').to_owned())
        });
    #[cfg(target_os = "macos")]
    let name = output("sw_vers", &["-productVersion"]).map(|version| format!("macOS {version}"));
    #[cfg(windows)]
    let name = output("cmd", &["/C", "ver"]);
    #[cfg(unix)]
    let kernel = output("uname", &["-sr"]);
    #[cfg(not(unix))]
    let kernel: Option<String> = None;
    match (name, kernel) {
        (Some(name), Some(kernel)) => format!("{name} ({kernel})"),
        (Some(name), None) | (None, Some(name)) => name,
        (None, None) => "unknown".into(),
    }
}

fn features() -> String {
    let features: Vec<&str> = [
        ("media", cfg!(feature = "media")),
        ("udp", cfg!(feature = "udp")),
        ("x264", cfg!(feature = "x264")),
    ]
    .into_iter()
    .filter_map(|(name, enabled)| enabled.then_some(name))
    .collect();
    if features.is_empty() {
        "none".into()
    } else {
        features.join(", ")
    }
}

pub fn now() -> String {
    let mut time = String::new();
    let _ = TracingSystemTime.format_time(&mut Writer::new(&mut time));
    time
}

/// A Markdown report a user can paste to a person or coding agent: build, OS, readiness,
/// encoder/codec/display capabilities, redacted configuration, and recent agent logs.
pub async fn report(config: &AgentConfig, config_path: Option<&Path>, lines: usize) -> String {
    let doctor = crate::platform::doctor(config).await;
    format_report(config, config_path, lines, doctor).await
}

pub async fn viewer_report(config: &AgentConfig, node: crate::tailnet::Node) -> String {
    let doctor = crate::platform::viewer_doctor(config, node);
    format_report(config, None, REPORT_LOG_LINES, doctor).await
}

async fn format_report(
    config: &AgentConfig,
    config_path: Option<&Path>,
    lines: usize,
    doctor: crate::platform::DoctorReport,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# nanoctl debug report\n");
    let _ = writeln!(
        out,
        "Generated {}. Contains tailnet names, IPs and logins; review before sharing publicly.\n",
        now()
    );
    let _ = writeln!(out, "## Host\n");
    let _ = writeln!(out, "- version: {}", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(out, "- Labs: {:?}", crate::labs::active());
    let _ = writeln!(
        out,
        "- target: {}-{}",
        crate::platform::PLATFORM,
        crate::platform::ARCHITECTURE
    );
    let _ = writeln!(out, "- os: {}", os_version());
    let _ = writeln!(out, "- features: {}", features());
    #[cfg(feature = "media")]
    let _ = writeln!(
        out,
        "- max fps: {} (configured {})",
        crate::media::effective_max_fps(config.quality.max_fps),
        config.quality.max_fps
    );

    let _ = writeln!(
        out,
        "\n## Doctor ({})\n",
        if doctor.ready { "ready" } else { "not ready" }
    );
    for check in &doctor.checks {
        let _ = writeln!(
            out,
            "- {} {}: {}",
            if check.ok { "ok" } else { "FAIL" },
            check.name,
            check.detail
        );
    }

    #[cfg(feature = "media")]
    crate::media::ensure_codecs_probed_async(config.quality.encoder).await;
    let capabilities = crate::platform::capabilities(
        config.features.remote_input,
        config.features.clipboard && config.features.remote_input,
        config.features.system_audio,
        config.quality.encoder,
    );
    let _ = writeln!(
        out,
        "\n## Capabilities\n\n```json\n{}\n```",
        serde_json::to_string_pretty(&capabilities).unwrap_or_default()
    );

    if dangerously_enabled() {
        let _ = writeln!(out, "\n## Dangerous diagnostic logs\n");
        for path in dangerous_log_paths() {
            let _ = writeln!(out, "- `{}`", path.display());
        }
        let _ = writeln!(
            out,
            "\nZip these `.ndjson` files (including numbered rotations) for offline performance analysis.\n"
        );
    }

    if crate::flight_recorder::enabled() {
        let _ = writeln!(out, "\n## Flight recorder\n");
        if let Some(path) = crate::flight_recorder::active_path() {
            let _ = writeln!(out, "- active log: `{}`", path.display());
        }
        let _ = writeln!(
            out,
            "- dropped records: {}",
            crate::flight_recorder::dropped_count()
        );
        let _ = writeln!(
            out,
            "- writer errors: {}",
            crate::flight_recorder::writer_error_count()
        );
        if let Some(error) = crate::flight_recorder::last_writer_error() {
            let _ = writeln!(out, "- last writer error: {error}");
        }
    }

    let _ = writeln!(out, "\n## Configuration\n");
    if let Some(path) = config_path {
        let _ = writeln!(out, "Path: `{}`\n", path.display());
    }
    let _ = writeln!(
        out,
        "```toml\n{}```",
        toml::to_string_pretty(config).unwrap_or_default()
    );

    let log = log_path().and_then(|path| read_log(&path));
    if let Some(text) = &log {
        let distinct = warnings(text, REPORT_WARNINGS);
        let _ = writeln!(out, "\n## Warnings and errors (whole log)\n");
        if distinct.is_empty() {
            let _ = writeln!(out, "None.");
        } else {
            let _ = writeln!(out, "```text");
            for (count, time, line) in distinct {
                let _ = writeln!(out, "{count}x last {time} {line}");
            }
            let _ = writeln!(out, "```");
        }
    }

    let _ = writeln!(out, "\n## Recent agent log\n");
    match log_path() {
        Some(path) => match log.as_deref().and(tail(&path, lines)) {
            Some(log) => {
                let _ = writeln!(out, "Last {lines} lines of `{}`:\n", path.display());
                let _ = writeln!(out, "```text\n{log}\n```");
            }
            None => {
                let _ = writeln!(
                    out,
                    "No log at `{}` yet; the agent writes it while `nanoctl run` is active.",
                    path.display()
                );
            }
        },
        None => {
            let _ = writeln!(out, "This OS has no local data directory for logs.");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_event_skips_field_construction_when_recording_is_disabled() {
        let builds = std::cell::Cell::new(0);
        event_lazy_routed(
            "test.event",
            || {
                builds.set(builds.get() + 1);
                serde_json::json!({ "value": 1 })
            },
            false,
            false,
            |_, _| panic!("flight recorder must not receive a disabled event"),
            |_, _| panic!("dangerous log must not receive a disabled event"),
        );
        assert_eq!(builds.get(), 0);
    }

    #[test]
    fn lazy_event_reaches_each_recording_mode() {
        let builds = std::cell::Cell::new(0);
        let flight_events = std::cell::RefCell::new(Vec::new());
        let dangerous_events = std::cell::RefCell::new(Vec::new());
        for (flight_enabled, dangerous_enabled) in [(true, false), (false, true), (true, true)] {
            builds.set(0);
            flight_events.borrow_mut().clear();
            dangerous_events.borrow_mut().clear();
            event_lazy_routed(
                "test.event",
                || {
                    builds.set(builds.get() + 1);
                    serde_json::json!({ "value": 1 })
                },
                flight_enabled,
                dangerous_enabled,
                |event, fields| {
                    assert_eq!(event, "test.event");
                    flight_events.borrow_mut().push(fields);
                },
                |event, fields| {
                    assert_eq!(event, "test.event");
                    dangerous_events.borrow_mut().push(fields);
                },
            );
            assert_eq!(builds.get(), 1);
            assert_eq!(
                flight_events.borrow().len(),
                usize::from(flight_enabled),
                "flight_enabled={flight_enabled} dangerous_enabled={dangerous_enabled}"
            );
            assert_eq!(
                dangerous_events.borrow().len(),
                usize::from(dangerous_enabled),
                "flight_enabled={flight_enabled} dangerous_enabled={dangerous_enabled}"
            );
            if flight_enabled {
                assert_eq!(flight_events.borrow()[0], serde_json::json!({ "value": 1 }));
            }
            if dangerous_enabled {
                assert_eq!(
                    dangerous_events.borrow()[0],
                    serde_json::json!({ "value": 1 })
                );
            }
        }
    }

    #[test]
    fn rotates_and_tails_across_files() {
        let dir = std::env::temp_dir().join(format!("nanoctl-diag-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("diagnostics.log");
        let log = RotatingLog {
            path: path.clone(),
            state: Mutex::new(None),
        };
        let line = format!("{}\n", "x".repeat(1023));
        for _ in 0..(LOG_LIMIT / 1024) {
            log.write(line.as_bytes()).unwrap();
        }
        log.write(b"after rotation\n").unwrap();
        assert!(path.with_extension("log.1").exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after rotation\n");
        let tail = tail(&path, 2).unwrap();
        assert_eq!(tail, format!("{}\nafter rotation", "x".repeat(1023)));
        assert!(super::tail(&dir.join("missing.log"), 5).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn warnings_are_distinct_counted_and_most_recent_last() {
        let text = "\
t1  WARN nanoctl::media: hardware encode failed
t2  INFO nanoctl::rtc: negotiated video codec
t3 ERROR nanoctl: panicked at src/media.rs
t4  WARN nanoctl::media: hardware encode failed
garbage";
        assert_eq!(
            warnings(text, 10),
            vec![
                (1, "t3", "ERROR nanoctl: panicked at src/media.rs"),
                (2, "t4", "WARN nanoctl::media: hardware encode failed"),
            ]
        );
        assert_eq!(warnings(text, 1).len(), 1);
    }

    #[tokio::test]
    async fn viewer_report_uses_the_server_snapshot_and_reports_poll_failure() {
        let config = AgentConfig::default();
        let node = crate::tailnet::Node {
            ips: vec!["100.64.0.1".parse().unwrap()],
            ..Default::default()
        };
        let current = viewer_report(&config, node).await;
        assert!(current.contains("ok tailnet (server snapshot): running; IPs=[100.64.0.1]"));
        let missing = viewer_report(&config, Default::default()).await;
        assert!(missing.contains("FAIL tailnet (server snapshot): no current server status"));
        assert!(missing.contains("## Recent agent log"));
    }

    #[tokio::test]
    async fn report_has_every_section() {
        let report = report(&AgentConfig::default(), Some(Path::new("/tmp/c.toml")), 10).await;
        for section in [
            "# nanoctl debug report",
            "## Host",
            "- version: ",
            "## Doctor",
            "## Capabilities",
            "## Configuration",
            "Path: `/tmp/c.toml`",
            "## Recent agent log",
        ] {
            assert!(report.contains(section), "missing {section}:\n{report}");
        }
    }
}
