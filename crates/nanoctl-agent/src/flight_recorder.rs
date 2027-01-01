//! Opt-in, high-volume, zero-hot-path-stall flight recorder ("black-box" session logger).
//!
//! Captures structured JSONL/NDJSON metadata for every non-frame event and per-frame
//! timing/metadata record across video, UDP transport, adaptive rate control, audio,
//! input/gamepad/haptics, signaling, and system lifecycle — never raw video/audio
//! payloads, pixels, compressed bitstreams, PCM samples, or sensitive clipboard/typed text.
//!
//! Architecture:
//! - Hot paths check a single `AtomicBool` (`Ordering::Relaxed`) when disabled.
//! - When enabled, producers construct lightweight stack structs and call `try_send` on
//!   a bounded MPSC channel (`sync_channel`) feeding a dedicated background writer thread.
//! - If disk I/O falls behind and the channel fills, records are dropped rather than
//!   blocking capture/encode/transport/input threads, and a `telemetry.dropped` record
//!   logs the drop count once space returns.
//! - Output is compressed and rotates across bounded segments (default 1024 MiB total across
//!   8 x 128 MiB segments, more than ten hours of streaming). Every segment begins with a self-describing `flight.header` record.

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::log_file::Writer;
use directories::ProjectDirs;
use tracing::{Event, Level, Metadata, Subscriber, subscriber::Interest};
use tracing_subscriber::{
    Layer,
    filter::LevelFilter,
    layer::{Context, Filter},
    registry::LookupSpan,
};

pub const SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_MAX_MB: u64 = 1024;
pub const DEFAULT_MAX_SEGMENTS: usize = 8;
pub const DEFAULT_CHANNEL_CAPACITY: usize = 16_384;
const FLUSH_INTERVAL: Duration = Duration::from_millis(500);
const FLUSH_EVERY_RECORDS: usize = 1024;

static ENABLED: AtomicBool = AtomicBool::new(false);
static GLOBAL: OnceLock<FlightRecorderInstance> = OnceLock::new();

#[derive(Debug, Clone)]
pub struct FlightRecorderConfig {
    pub dir: PathBuf,
    pub max_total_bytes: u64,
    pub max_segments: usize,
    pub channel_capacity: usize,
    pub flush_interval: Duration,
}

impl FlightRecorderConfig {
    pub fn default_with_overrides(max_mb: Option<u64>, dir: Option<PathBuf>) -> Option<Self> {
        let dir = dir.or_else(default_dir)?;
        let max_mb = max_mb.unwrap_or(DEFAULT_MAX_MB).clamp(1, 65_536);
        Some(Self {
            dir,
            max_total_bytes: max_mb.saturating_mul(1024 * 1024),
            max_segments: DEFAULT_MAX_SEGMENTS,
            channel_capacity: DEFAULT_CHANNEL_CAPACITY,
            flush_interval: FLUSH_INTERVAL,
        })
    }

    fn segment_bytes(&self) -> u64 {
        let segments = self.max_segments.max(1) as u64;
        (self.max_total_bytes / segments).max(4096)
    }
}

pub fn default_dir() -> Option<PathBuf> {
    ProjectDirs::from("dev", "nanoctl", "nanoctl").map(|project| {
        project
            .data_local_dir()
            .join("logs")
            .join("flight-recorder")
    })
}

#[inline]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Starts or resumes recording. Safe to call while a stream is running.
pub fn enable() -> std::io::Result<()> {
    if GLOBAL.get().is_none() {
        let config = FlightRecorderConfig::default_with_overrides(None, None).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "cannot determine flight recorder directory",
            )
        })?;
        let _ = GLOBAL.set(FlightRecorderInstance::start(config)?);
    }
    ENABLED.store(true, Ordering::Release);
    rebuild_log_filter();
    Ok(())
}

/// Every retained segment, oldest first, including those of a worker that
/// crashed and was replaced.
pub fn files() -> Vec<PathBuf> {
    let Some(dir) = default_dir() else {
        return Vec::new();
    };
    files_in(&dir)
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<(String, std::cmp::Reverse<u32>, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !is_recorder_file(&name) {
                return None;
            }
            let (stamp, generation) = name.split_once(".jsonl")?;
            let generation = generation
                .trim_start_matches(".gz")
                .trim_start_matches('.')
                .parse()
                .unwrap_or(0);
            Some((
                stamp.to_owned(),
                std::cmp::Reverse(generation),
                entry.path(),
            ))
        })
        .collect();
    files.sort_unstable();
    files.into_iter().map(|(_, _, path)| path).collect()
}

pub fn active_path() -> Option<PathBuf> {
    GLOBAL
        .get()
        .map(|instance| instance.active_path().to_path_buf())
}

pub fn writer_error_count() -> u64 {
    GLOBAL.get().map_or(0, |instance| {
        instance.writer_diagnostics.errors.load(Ordering::Relaxed)
    })
}

pub fn last_writer_error() -> Option<String> {
    GLOBAL.get().and_then(|instance| {
        instance
            .writer_diagnostics
            .last_error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    })
}

pub fn dropped_count() -> u64 {
    GLOBAL.get().map_or(0, |instance| instance.dropped_count())
}

#[inline]
pub fn mono_us() -> u64 {
    GLOBAL.get().map_or(0, |instance| instance.mono_us())
}

#[must_use]
pub fn set_session_id(session_id: &str) -> Option<SessionGuard> {
    GLOBAL
        .get()
        .map(|instance| instance.set_session_id(session_id))
}

pub fn flush() {
    if let Some(instance) = GLOBAL.get() {
        instance.flush();
    }
}

pub fn shutdown() {
    if ENABLED.swap(false, Ordering::AcqRel) {
        rebuild_log_filter();
    }
    if let Some(instance) = GLOBAL.get() {
        instance.flush();
    }
}

// ---------------------------------------------------------------------------
// Zero-allocation hot-path metadata structs (no raw pixels/bitstream/PCM/text)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct VideoFrameMeta {
    /// Encode attempt ID, retained through the transport handoff. Transport records
    /// map this ID to `udp_seq`; repair records use only the wire `frame_seq`.
    pub frame_id: u32,
    pub capture_mono_us: u64,
    pub dirty: bool,
    pub resize_nv12_us: u32,
    pub encode_submit_mono_us: u64,
    pub encode_complete_mono_us: u64,
    pub encode_us: u32,
    /// Time the frame waited between capture and encoding.
    pub queue_us: u32,
    /// Time this loop waited for the capture or the pacer.
    pub capture_wait_us: u32,
    pub codec: &'static str,
    pub profile: &'static str,
    pub is_keyframe: bool,
    pub encoded_bytes: u32,
    /// On the codec's own scale. Lower is sharper.
    pub average_qp: Option<u32>,
    pub target_kbps: u32,
    pub target_fps: u16,
    pub width: u32,
    pub height: u32,
    pub queue_depth: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct VideoDropMeta {
    pub frame_id: Option<u32>,
    pub reason: &'static str,
    pub queue_depth: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct UdpPacingMeta {
    pub bytes: u32,
    pub delay_us: u64,
    pub actual_us: u64,
    pub rate_bps: u64,
    pub is_repair: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct UdpSocketErrorMeta {
    pub op: &'static str,
    pub kind: &'static str,
    pub raw_os_error: Option<i32>,
    pub bytes: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct UdpRepairMeta {
    pub kind: &'static str,
    pub frame_seq: u32,
    pub part: u16,
    pub parts_requested: u16,
    pub parts_sent: u16,
    pub bytes: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct UdpLinkStatsMeta {
    pub received: u32,
    pub lost: u32,
    pub rtt_ms: u16,
    pub repair_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct AudioPacketMeta {
    pub seq: u32,
    pub timestamp: u32,
    pub encode_us: u32,
    pub encoded_bytes: u32,
    pub bitrate_kbps: u32,
    pub queue_depth: u32,
    pub dropped: bool,
    pub drop_reason: Option<&'static str>,
}

#[derive(Debug, Clone, Copy)]
pub struct InputEventMeta {
    pub lane: &'static str,
    pub kind: &'static str,
    pub opcode: Option<u8>,
    pub byte_len: u32,
    pub queue_depth: u32,
    pub coalesced: bool,
    pub dropped: bool,
    pub redacted: bool,
    /// The number of a controller report. The viewer notes when it sent the same one.
    pub gamepad_seq: Option<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct GamepadFeedbackMeta {
    pub slot: u8,
    pub seq: u32,
    pub lane: &'static str,
    pub dropped_stale: bool,
    pub left_motor: u8,
    pub right_motor: u8,
}

#[derive(Debug, Clone, Copy)]
pub struct BenchTraceMeta {
    pub stage: &'static str,
    pub sequence: u32,
    pub bench_mono_ms: f64,
}

// ---------------------------------------------------------------------------
// Global recording entrypoints
// ---------------------------------------------------------------------------

#[inline]
pub fn record_video_frame(meta: VideoFrameMeta) {
    if !enabled() {
        return;
    }
    if let Some(instance) = GLOBAL.get() {
        instance.record_video_frame(meta);
    }
}

#[inline]
pub fn record_video_drop(meta: VideoDropMeta) {
    if !enabled() {
        return;
    }
    if let Some(instance) = GLOBAL.get() {
        instance.record_video_drop(meta);
    }
}

#[inline]
pub fn record_udp_pacing(meta: UdpPacingMeta) {
    if !enabled() {
        return;
    }
    if let Some(instance) = GLOBAL.get() {
        instance.record_udp_pacing(meta);
    }
}

#[inline]
pub fn record_udp_socket_error(meta: UdpSocketErrorMeta) {
    if !enabled() {
        return;
    }
    if let Some(instance) = GLOBAL.get() {
        instance.record_udp_socket_error(meta);
    }
}

#[inline]
pub fn record_udp_repair(meta: UdpRepairMeta) {
    if !enabled() {
        return;
    }
    if let Some(instance) = GLOBAL.get() {
        instance.record_udp_repair(meta);
    }
}

#[inline]
pub fn record_udp_link_stats(meta: UdpLinkStatsMeta) {
    if !enabled() {
        return;
    }
    if let Some(instance) = GLOBAL.get() {
        instance.record_udp_link_stats(meta);
    }
}

#[inline]
pub fn record_audio_packet(meta: AudioPacketMeta) {
    if !enabled() {
        return;
    }
    if let Some(instance) = GLOBAL.get() {
        instance.record_audio_packet(meta);
    }
}

#[inline]
pub fn record_input_event(meta: InputEventMeta) {
    if !enabled() {
        return;
    }
    if let Some(instance) = GLOBAL.get() {
        instance.record_input_event(meta);
    }
}

#[inline]
pub fn record_gamepad_feedback(meta: GamepadFeedbackMeta) {
    if !enabled() {
        return;
    }
    if let Some(instance) = GLOBAL.get() {
        instance.record_gamepad_feedback(meta);
    }
}

#[inline]
pub fn record_bench_trace(stage: &'static str, sequence: u32, bench_mono_ms: f64) {
    if !enabled() {
        return;
    }
    if let Some(instance) = GLOBAL.get() {
        instance.record_bench_trace(BenchTraceMeta {
            stage,
            sequence,
            bench_mono_ms,
        });
    }
}

#[inline]
pub fn record_json(cat: &'static str, event: &'static str, fields: serde_json::Value) {
    if !enabled() {
        return;
    }
    if let Some(instance) = GLOBAL.get() {
        instance.record_json(cat, std::borrow::Cow::Borrowed(event), None, fields);
    }
}

#[inline]
pub fn record_dynamic_json(cat: &'static str, event: &str, fields: serde_json::Value) {
    if !enabled() {
        return;
    }
    if let Some(instance) = GLOBAL.get() {
        instance.record_json(cat, std::borrow::Cow::Owned(event.to_owned()), None, fields);
    }
}

#[inline]
pub fn record_json_with_frame(
    cat: &'static str,
    event: &'static str,
    frame_id: u32,
    fields: serde_json::Value,
) {
    if !enabled() {
        return;
    }
    if let Some(instance) = GLOBAL.get() {
        instance.record_json(
            cat,
            std::borrow::Cow::Borrowed(event),
            Some(frame_id),
            fields,
        );
    }
}

/// Classifies raw wire input bytes into metadata only — never records typed text,
/// key characters, or clipboard contents.
pub fn classify_input_bytes(bytes: &[u8]) -> (&'static str, Option<u8>, bool) {
    let Some(&first) = bytes.first() else {
        return ("empty", None, false);
    };
    if first == b'{' {
        // JSON control messages (key/text/clipboard/display/audio): redact text & clipboard payloads.
        let kind = if let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) {
            match value.get("type").and_then(serde_json::Value::as_str) {
                Some("key") => "json.key",
                Some("text") => return ("json.text", None, true),
                Some("clipboard") => return ("json.clipboard", None, true),
                Some("mouse") => "json.mouse",
                Some("touch") => "json.touch",
                Some("gamepad") => "json.gamepad",
                Some("audio") => "json.audio",
                Some("display") => "json.display",
                Some("viewport") => "json.viewport",
                _ => "json.other",
            }
        } else {
            "json.malformed"
        };
        return (kind, None, kind == "json.key");
    }
    let (kind, redacted) = match first {
        1 => ("wire.mouse_move", false),
        2 => ("wire.gamepad", false),
        3 => ("wire.mouse_button", false),
        4 => ("wire.mouse_wheel", false),
        5 => ("wire.key", true),
        6 => ("wire.text", true),
        7 => ("wire.clipboard", true),
        8 => ("wire.touch", false),
        12 => ("wire.gamepad_ext", false),
        16 => ("wire.gamepad_touch", false),
        17 => ("wire.gamepad_motion", false),
        _ => ("wire.other", false),
    };
    (kind, Some(first), redacted)
}

// ---------------------------------------------------------------------------
// Tracing layer: the normal log, down to debug level
// ---------------------------------------------------------------------------

struct TracingVisitor {
    message: String,
    fields: serde_json::Map<String, serde_json::Value>,
}

impl TracingVisitor {
    fn new() -> Self {
        Self {
            message: String::new(),
            fields: serde_json::Map::new(),
        }
    }
}

impl tracing::field::Visit for TracingVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let rendered = format!("{value:?}");
        if field.name() == "message" {
            self.message = rendered;
        } else {
            // Many numbers arrive as text. Keep them as numbers, so a reader can compare them.
            let value = rendered
                .parse::<f64>()
                .ok()
                .and_then(serde_json::Number::from_f64)
                .map_or_else(
                    || serde_json::Value::String(rendered),
                    serde_json::Value::Number,
                );
            self.fields.insert(field.name().to_owned(), value);
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_owned();
        } else {
            self.fields.insert(
                field.name().to_owned(),
                serde_json::Value::String(value.to_owned()),
            );
        }
    }

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        self.fields
            .insert(field.name().to_owned(), serde_json::json!(value));
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.fields
            .insert(field.name().to_owned(), serde_json::json!(value));
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.fields
            .insert(field.name().to_owned(), serde_json::json!(value));
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.fields
            .insert(field.name().to_owned(), serde_json::json!(value));
    }
}

struct FlightTracingFilter;

impl FlightTracingFilter {
    fn wants(metadata: &Metadata<'_>) -> bool {
        enabled()
            && metadata.target().starts_with("nanoctl")
            && !metadata.target().starts_with("nanoctl::flight_recorder")
            && *metadata.level() <= Level::DEBUG
    }
}

/// Debug callsites are off, not just filtered, while nothing records. Some of
/// them do extra work per frame. `rebuild_log_filter` applies a change.
impl<S: Subscriber> Filter<S> for FlightTracingFilter {
    fn enabled(&self, metadata: &Metadata<'_>, _ctx: &Context<'_, S>) -> bool {
        Self::wants(metadata)
    }

    fn callsite_enabled(&self, metadata: &'static Metadata<'static>) -> Interest {
        if Self::wants(metadata) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(if enabled() {
            LevelFilter::DEBUG
        } else {
            LevelFilter::OFF
        })
    }
}

fn rebuild_log_filter() {
    tracing::callsite::rebuild_interest_cache();
}

pub struct FlightTracingLayer;

impl<S> Layer<S> for FlightTracingLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        if !enabled() {
            return;
        }
        let meta = event.metadata();
        let level = *meta.level();
        if meta.target().starts_with("nanoctl::flight_recorder") {
            return;
        }
        let mut visitor = TracingVisitor::new();
        event.record(&mut visitor);
        let mut obj = visitor.fields;
        obj.insert(
            "level".into(),
            serde_json::Value::String(level.as_str().to_ascii_lowercase()),
        );
        obj.insert(
            "target".into(),
            serde_json::Value::String(meta.target().to_owned()),
        );
        obj.insert("message".into(), serde_json::Value::String(visitor.message));
        let event_name = match level {
            Level::ERROR => "log.error",
            Level::WARN => "log.warn",
            Level::INFO => "log.info",
            _ => "log.debug",
        };
        record_json("system", event_name, serde_json::Value::Object(obj));
    }
}

pub fn tracing_layer<S>() -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    FlightTracingLayer.with_filter(FlightTracingFilter)
}

// ---------------------------------------------------------------------------
// Core lock-free-producer / background-writer instance
// ---------------------------------------------------------------------------

enum WriterMessage {
    Record(Record),
    Flush(mpsc::SyncSender<()>),
    Shutdown(mpsc::SyncSender<()>),
}

struct Record {
    seq: u64,
    mono_us: u64,
    session_slot: u64,
    cat: &'static str,
    event: std::borrow::Cow<'static, str>,
    frame_id: Option<u32>,
    payload: EventPayload,
}

enum EventPayload {
    VideoFrame(VideoFrameMeta),
    VideoDrop(VideoDropMeta),
    UdpPacing(UdpPacingMeta),
    UdpSocketError(UdpSocketErrorMeta),
    UdpRepair(UdpRepairMeta),
    UdpLinkStats(UdpLinkStatsMeta),
    AudioPacket(AudioPacketMeta),
    InputEvent(InputEventMeta),
    GamepadFeedback(GamepadFeedbackMeta),
    BenchTrace(BenchTraceMeta),
    Json(serde_json::Value),
}

struct SessionTable {
    current_slot: AtomicU64,
    next_slot: AtomicU64,
    entries: RwLock<HashMap<u64, Arc<str>>>,
}

#[must_use = "keep the guard until the session ends"]
pub struct SessionGuard {
    sessions: Arc<SessionTable>,
    slot: u64,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        // A replaced session can finish after its successor has started.
        let _ = self.sessions.current_slot.compare_exchange(
            self.slot,
            0,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
    }
}

impl SessionTable {
    fn new() -> Self {
        let mut map = HashMap::new();
        map.insert(0, Arc::<str>::from("host"));
        Self {
            current_slot: AtomicU64::new(0),
            next_slot: AtomicU64::new(1),
            entries: RwLock::new(map),
        }
    }

    fn set(&self, session_id: &str) -> u64 {
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let next = self.next_slot.fetch_add(1, Ordering::Relaxed);
        let label: Arc<str> = if session_id.is_empty() {
            Arc::from("host")
        } else {
            Arc::from(session_id)
        };
        if entries.len() > 128 {
            let min_keep = next.saturating_sub(32);
            entries.retain(|&slot, _| slot == 0 || slot >= min_keep);
        }
        entries.insert(next, label);
        // Publish only after the label exists, and serialize concurrent setters.
        self.current_slot.store(next, Ordering::Release);
        next
    }

    #[inline]
    fn current_slot(&self) -> u64 {
        self.current_slot.load(Ordering::Relaxed)
    }

    fn resolve(&self, slot: u64) -> Arc<str> {
        let entries = self
            .entries
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        entries
            .get(&slot)
            .cloned()
            .unwrap_or_else(|| Arc::from("host"))
    }
}

struct ClockAnchor {
    boot: Instant,
    epoch_us: u64,
}

impl ClockAnchor {
    fn now() -> Self {
        let boot = Instant::now();
        let epoch_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_micros() as u64)
            .unwrap_or(0);
        Self { boot, epoch_us }
    }

    #[inline]
    fn mono_us(&self) -> u64 {
        self.boot.elapsed().as_micros() as u64
    }

    #[inline]
    fn epoch_ms_for(&self, mono_us: u64) -> u64 {
        self.epoch_us.saturating_add(mono_us) / 1_000
    }
}

#[derive(Default)]
struct WriterDiagnostics {
    errors: AtomicU64,
    last_error: Mutex<Option<String>>,
}

impl WriterDiagnostics {
    fn failed(&self, error: std::io::Error, lost_records: usize, total_dropped: &AtomicU64) {
        self.errors.fetch_add(1, Ordering::Relaxed);
        total_dropped.fetch_add(lost_records as u64, Ordering::Relaxed);
        *self
            .last_error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(error.to_string());
    }
}

pub struct FlightRecorderInstance {
    active_path: PathBuf,
    tx: SyncSender<WriterMessage>,
    anchor: Arc<ClockAnchor>,
    seq: AtomicU64,
    dropped_since_report: Arc<AtomicU64>,
    total_dropped: Arc<AtomicU64>,
    sessions: Arc<SessionTable>,
    writer_diagnostics: Arc<WriterDiagnostics>,
    join_handle: Mutex<Option<thread::JoinHandle<()>>>,
}

impl FlightRecorderInstance {
    pub fn start(config: FlightRecorderConfig) -> std::io::Result<Self> {
        create_private_dir(&config.dir)?;
        let anchor = Arc::new(ClockAnchor::now());
        static FILE_ID: AtomicU64 = AtomicU64::new(0);
        let file_name = format!(
            "flight-host-{}-{}-{}.jsonl.gz",
            anchor.epoch_us,
            std::process::id(),
            FILE_ID.fetch_add(1, Ordering::Relaxed)
        );
        let active_path = config.dir.join(file_name);

        let (tx, rx) = mpsc::sync_channel::<WriterMessage>(config.channel_capacity.max(1));
        let dropped_since_report = Arc::new(AtomicU64::new(0));
        let total_dropped = Arc::new(AtomicU64::new(0));
        let sessions = Arc::new(SessionTable::new());

        let writer_path = active_path.clone();
        let writer_anchor = Arc::clone(&anchor);
        let writer_dropped = Arc::clone(&dropped_since_report);
        let writer_total_dropped = Arc::clone(&total_dropped);
        let writer_sessions = Arc::clone(&sessions);
        let writer_diagnostics = Arc::new(WriterDiagnostics::default());
        let diagnostics = Arc::clone(&writer_diagnostics);

        // Open the initial file synchronously so start() returns an error immediately
        // if the directory is unwritable.
        let mut writer = RotatingJsonlWriter::open(writer_path, &config, &writer_anchor)?;

        let handle = thread::Builder::new()
            .name("nanoctl-flight-recorder".into())
            .spawn(move || {
                writer_loop(
                    &mut writer,
                    rx,
                    WriterState {
                        flush_interval: config.flush_interval,
                        anchor: &writer_anchor,
                        dropped_since_report: &writer_dropped,
                        total_dropped: &writer_total_dropped,
                        sessions: &writer_sessions,
                        diagnostics: &diagnostics,
                    },
                );
            })
            .map_err(std::io::Error::other)?;

        Ok(Self {
            active_path,
            tx,
            anchor,
            seq: AtomicU64::new(0),
            dropped_since_report,
            total_dropped,
            sessions,
            writer_diagnostics,
            join_handle: Mutex::new(Some(handle)),
        })
    }

    pub fn active_path(&self) -> &Path {
        &self.active_path
    }

    #[inline]
    pub fn mono_us(&self) -> u64 {
        self.anchor.mono_us()
    }

    pub fn dropped_count(&self) -> u64 {
        self.total_dropped.load(Ordering::Relaxed)
    }

    pub fn set_session_id(&self, session_id: &str) -> SessionGuard {
        SessionGuard {
            sessions: Arc::clone(&self.sessions),
            slot: self.sessions.set(session_id),
        }
    }

    pub fn flush(&self) {
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        if self.tx.send(WriterMessage::Flush(done_tx)).is_ok() {
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        }
    }

    pub fn shutdown(&self) {
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        if self.tx.send(WriterMessage::Shutdown(done_tx)).is_ok() {
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        }
        if let Some(handle) = self
            .join_handle
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }

    #[inline]
    fn enqueue(
        &self,
        cat: &'static str,
        event: impl Into<std::borrow::Cow<'static, str>>,
        frame_id: Option<u32>,
        payload: EventPayload,
    ) {
        let record = Record {
            seq: self.seq.fetch_add(1, Ordering::Relaxed) + 1,
            mono_us: self.anchor.mono_us(),
            session_slot: self.sessions.current_slot(),
            cat,
            event: event.into(),
            frame_id,
            payload,
        };
        match self.tx.try_send(WriterMessage::Record(record)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.dropped_since_report.fetch_add(1, Ordering::Relaxed);
                self.total_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub fn record_video_frame(&self, meta: VideoFrameMeta) {
        self.enqueue(
            "video",
            "video.frame",
            Some(meta.frame_id),
            EventPayload::VideoFrame(meta),
        );
    }

    #[inline]
    pub fn record_video_drop(&self, meta: VideoDropMeta) {
        self.enqueue(
            "video",
            "video.drop",
            meta.frame_id,
            EventPayload::VideoDrop(meta),
        );
    }

    #[inline]
    pub fn record_udp_pacing(&self, meta: UdpPacingMeta) {
        self.enqueue("udp", "udp.pacing", None, EventPayload::UdpPacing(meta));
    }

    #[inline]
    pub fn record_udp_socket_error(&self, meta: UdpSocketErrorMeta) {
        self.enqueue(
            "udp",
            "udp.socket_error",
            None,
            EventPayload::UdpSocketError(meta),
        );
    }

    #[inline]
    pub fn record_udp_repair(&self, meta: UdpRepairMeta) {
        self.enqueue("udp", "udp.repair", None, EventPayload::UdpRepair(meta));
    }

    #[inline]
    pub fn record_udp_link_stats(&self, meta: UdpLinkStatsMeta) {
        self.enqueue(
            "udp",
            "udp.link_stats",
            None,
            EventPayload::UdpLinkStats(meta),
        );
    }

    #[inline]
    pub fn record_audio_packet(&self, meta: AudioPacketMeta) {
        self.enqueue(
            "audio",
            "audio.packet",
            None,
            EventPayload::AudioPacket(meta),
        );
    }

    #[inline]
    pub fn record_input_event(&self, meta: InputEventMeta) {
        self.enqueue("input", "input.event", None, EventPayload::InputEvent(meta));
    }

    #[inline]
    pub fn record_gamepad_feedback(&self, meta: GamepadFeedbackMeta) {
        self.enqueue(
            "input",
            "gamepad.feedback",
            None,
            EventPayload::GamepadFeedback(meta),
        );
    }

    #[inline]
    pub fn record_bench_trace(&self, meta: BenchTraceMeta) {
        self.enqueue(
            "bench",
            "bench.trace",
            Some(meta.sequence),
            EventPayload::BenchTrace(meta),
        );
    }

    #[inline]
    pub fn record_json(
        &self,
        cat: &'static str,
        event: impl Into<std::borrow::Cow<'static, str>>,
        frame_id: Option<u32>,
        fields: serde_json::Value,
    ) {
        self.enqueue(cat, event, frame_id, EventPayload::Json(fields));
    }
}

impl Drop for FlightRecorderInstance {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------
// Background writer loop & rotating JSONL writer
// ---------------------------------------------------------------------------

struct WriterState<'a> {
    flush_interval: Duration,
    anchor: &'a ClockAnchor,
    dropped_since_report: &'a AtomicU64,
    total_dropped: &'a AtomicU64,
    sessions: &'a SessionTable,
    diagnostics: &'a WriterDiagnostics,
}

fn writer_loop<W: Write>(
    writer: &mut W,
    rx: mpsc::Receiver<WriterMessage>,
    state: WriterState<'_>,
) {
    let WriterState {
        flush_interval,
        anchor,
        dropped_since_report,
        total_dropped,
        sessions,
        diagnostics,
    } = state;
    let mut pending_since_flush = 0_usize;
    let mut last_flush = Instant::now();
    let mut line_buf = Vec::<u8>::with_capacity(1024);
    let mut cached_session: Option<(u64, Arc<str>)> = None;

    loop {
        let msg = match receive_message(&rx, pending_since_flush > 0, flush_interval) {
            Ok(msg) => Some(msg),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        let dropped = dropped_since_report.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            let total = total_dropped.load(Ordering::Relaxed);
            let mono_us = anchor.mono_us();
            let drop_json = serde_json::json!({
                "schema_version": SCHEMA_VERSION,
                "role": "host",
                "session_id": sessions.resolve(sessions.current_slot()).as_ref(),
                "mono_us": mono_us,
                "epoch_ms": anchor.epoch_ms_for(mono_us),
                "cat": "telemetry",
                "event": "telemetry.dropped",
                "dropped_count": dropped,
                "total_dropped": total,
            });
            line_buf.clear();
            if serde_json::to_writer(&mut line_buf, &drop_json).is_ok() {
                line_buf.push(b'\n');
                write_record(
                    writer,
                    &line_buf,
                    &mut pending_since_flush,
                    diagnostics,
                    total_dropped,
                );
            }
        }

        match msg {
            Some(WriterMessage::Record(record)) => {
                line_buf.clear();
                let session_id = match &cached_session {
                    Some((slot, id)) if *slot == record.session_slot => id.as_ref(),
                    _ => {
                        let resolved = sessions.resolve(record.session_slot);
                        cached_session = Some((record.session_slot, resolved));
                        cached_session.as_ref().unwrap().1.as_ref()
                    }
                };
                format_record_with_session(&mut line_buf, &record, anchor, session_id);
                write_record(
                    writer,
                    &line_buf,
                    &mut pending_since_flush,
                    diagnostics,
                    total_dropped,
                );
            }
            Some(WriterMessage::Flush(ack)) => {
                flush_writer(writer, &mut pending_since_flush, diagnostics, total_dropped);
                last_flush = Instant::now();
                let _ = ack.send(());
            }
            Some(WriterMessage::Shutdown(ack)) => {
                flush_writer(writer, &mut pending_since_flush, diagnostics, total_dropped);
                let _ = ack.send(());
                break;
            }
            None => {}
        }

        if pending_since_flush >= FLUSH_EVERY_RECORDS
            || (pending_since_flush > 0 && last_flush.elapsed() >= flush_interval)
        {
            flush_writer(writer, &mut pending_since_flush, diagnostics, total_dropped);
            last_flush = Instant::now();
        }
    }

    flush_writer(writer, &mut pending_since_flush, diagnostics, total_dropped);
}

fn receive_message(
    rx: &mpsc::Receiver<WriterMessage>,
    pending: bool,
    interval: Duration,
) -> Result<WriterMessage, mpsc::RecvTimeoutError> {
    if pending {
        rx.recv_timeout(interval)
    } else {
        rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
    }
}

fn write_record<W: Write>(
    writer: &mut W,
    line: &[u8],
    pending: &mut usize,
    diagnostics: &WriterDiagnostics,
    total_dropped: &AtomicU64,
) {
    match writer.write_all(line) {
        Ok(()) => *pending += 1,
        Err(error) => {
            diagnostics.failed(error, *pending + 1, total_dropped);
            *pending = 0;
        }
    }
}

fn flush_writer<W: Write>(
    writer: &mut W,
    pending: &mut usize,
    diagnostics: &WriterDiagnostics,
    total_dropped: &AtomicU64,
) {
    if let Err(error) = writer.flush() {
        diagnostics.failed(error, *pending, total_dropped);
    }
    *pending = 0;
}

fn format_record_with_session(
    buf: &mut Vec<u8>,
    record: &Record,
    anchor: &ClockAnchor,
    session_id: &str,
) {
    let start_len = buf.len();
    if serialize_record_json(buf, record, anchor, session_id).is_err() {
        buf.truncate(start_len);
        buf.extend_from_slice(b"{\"event\":\"flight.serialization_error\"}");
    }
    buf.push(b'\n');
}

fn serialize_record_json(
    buf: &mut Vec<u8>,
    record: &Record,
    anchor: &ClockAnchor,
    session_id: &str,
) -> serde_json::Result<()> {
    use serde::ser::{SerializeMap, Serializer};

    let epoch_ms = anchor.epoch_ms_for(record.mono_us);
    let mut ser = serde_json::Serializer::new(buf);
    let mut map = ser.serialize_map(None)?;
    map.serialize_entry("schema_version", &SCHEMA_VERSION)?;
    map.serialize_entry("role", "host")?;
    map.serialize_entry("session_id", session_id)?;
    map.serialize_entry("seq", &record.seq)?;
    map.serialize_entry("mono_us", &record.mono_us)?;
    map.serialize_entry("epoch_ms", &epoch_ms)?;
    map.serialize_entry("cat", record.cat)?;
    map.serialize_entry("event", record.event.as_ref())?;
    let json_overrides_frame_id = matches!(
        &record.payload,
        EventPayload::Json(serde_json::Value::Object(obj)) if obj.contains_key("frame_id")
    );
    if let Some(frame_id) = record.frame_id
        && !json_overrides_frame_id
    {
        map.serialize_entry("frame_id", &frame_id)?;
    }

    match &record.payload {
        EventPayload::VideoFrame(m) => {
            map.serialize_entry("capture_mono_us", &m.capture_mono_us)?;
            map.serialize_entry("dirty", &m.dirty)?;
            map.serialize_entry("resize_nv12_us", &m.resize_nv12_us)?;
            map.serialize_entry("encode_submit_mono_us", &m.encode_submit_mono_us)?;
            map.serialize_entry("encode_complete_mono_us", &m.encode_complete_mono_us)?;
            map.serialize_entry("encode_us", &m.encode_us)?;
            map.serialize_entry("queue_us", &m.queue_us)?;
            map.serialize_entry("capture_wait_us", &m.capture_wait_us)?;
            map.serialize_entry("codec", m.codec)?;
            map.serialize_entry("profile", m.profile)?;
            map.serialize_entry("is_keyframe", &m.is_keyframe)?;
            map.serialize_entry("encoded_bytes", &m.encoded_bytes)?;
            if let Some(qp) = m.average_qp {
                map.serialize_entry("average_qp", &qp)?;
            }
            map.serialize_entry("target_kbps", &m.target_kbps)?;
            map.serialize_entry("target_fps", &m.target_fps)?;
            map.serialize_entry("width", &m.width)?;
            map.serialize_entry("height", &m.height)?;
            map.serialize_entry("queue_depth", &m.queue_depth)?;
        }
        EventPayload::VideoDrop(m) => {
            map.serialize_entry("reason", m.reason)?;
            map.serialize_entry("queue_depth", &m.queue_depth)?;
            map.serialize_entry("width", &m.width)?;
            map.serialize_entry("height", &m.height)?;
        }
        EventPayload::UdpPacing(m) => {
            map.serialize_entry("bytes", &m.bytes)?;
            map.serialize_entry("delay_us", &m.delay_us)?;
            map.serialize_entry("actual_us", &m.actual_us)?;
            map.serialize_entry("rate_bps", &m.rate_bps)?;
            map.serialize_entry("is_repair", &m.is_repair)?;
        }
        EventPayload::UdpSocketError(m) => {
            map.serialize_entry("op", m.op)?;
            map.serialize_entry("error_kind", m.kind)?;
            if let Some(code) = m.raw_os_error {
                map.serialize_entry("raw_os_error", &code)?;
            }
            map.serialize_entry("bytes", &m.bytes)?;
        }
        EventPayload::UdpRepair(m) => {
            map.serialize_entry("repair_kind", m.kind)?;
            map.serialize_entry("frame_seq", &m.frame_seq)?;
            map.serialize_entry("part", &m.part)?;
            map.serialize_entry("parts_requested", &m.parts_requested)?;
            map.serialize_entry("parts_sent", &m.parts_sent)?;
            map.serialize_entry("bytes", &m.bytes)?;
        }
        EventPayload::UdpLinkStats(m) => {
            map.serialize_entry("received", &m.received)?;
            map.serialize_entry("lost", &m.lost)?;
            map.serialize_entry("rtt_ms", &m.rtt_ms)?;
            map.serialize_entry("repair_bytes", &m.repair_bytes)?;
        }
        EventPayload::AudioPacket(m) => {
            map.serialize_entry("packet_seq", &m.seq)?;
            map.serialize_entry("rtp_timestamp", &m.timestamp)?;
            map.serialize_entry("encode_us", &m.encode_us)?;
            map.serialize_entry("encoded_bytes", &m.encoded_bytes)?;
            map.serialize_entry("bitrate_kbps", &m.bitrate_kbps)?;
            map.serialize_entry("queue_depth", &m.queue_depth)?;
            map.serialize_entry("dropped", &m.dropped)?;
            if let Some(reason) = m.drop_reason {
                map.serialize_entry("drop_reason", reason)?;
            }
        }
        EventPayload::InputEvent(m) => {
            map.serialize_entry("lane", m.lane)?;
            map.serialize_entry("input_kind", m.kind)?;
            if let Some(opcode) = m.opcode {
                map.serialize_entry("opcode", &opcode)?;
            }
            map.serialize_entry("byte_len", &m.byte_len)?;
            map.serialize_entry("queue_depth", &m.queue_depth)?;
            map.serialize_entry("coalesced", &m.coalesced)?;
            map.serialize_entry("dropped", &m.dropped)?;
            map.serialize_entry("redacted", &m.redacted)?;
            if let Some(sequence) = m.gamepad_seq {
                map.serialize_entry("gamepad_seq", &sequence)?;
            }
        }
        EventPayload::GamepadFeedback(m) => {
            map.serialize_entry("slot", &m.slot)?;
            map.serialize_entry("feedback_seq", &m.seq)?;
            map.serialize_entry("lane", m.lane)?;
            map.serialize_entry("dropped_stale", &m.dropped_stale)?;
            map.serialize_entry("left_motor", &m.left_motor)?;
            map.serialize_entry("right_motor", &m.right_motor)?;
        }
        EventPayload::BenchTrace(m) => {
            map.serialize_entry("stage", m.stage)?;
            map.serialize_entry("sequence", &m.sequence)?;
            map.serialize_entry("bench_mono_ms", &m.bench_mono_ms)?;
        }
        EventPayload::Json(value) => {
            if let serde_json::Value::Object(obj) = value {
                for (k, v) in obj {
                    if !matches!(
                        k.as_str(),
                        "schema_version"
                            | "role"
                            | "session_id"
                            | "seq"
                            | "mono_us"
                            | "epoch_ms"
                            | "cat"
                            | "event"
                    ) {
                        map.serialize_entry(k.as_str(), v)?;
                    }
                }
            }
        }
    }

    map.end()
}

struct RotatingJsonlWriter {
    path: PathBuf,
    segment_bytes: u64,
    max_segments: usize,
    max_total_bytes: u64,
    writer: Writer,
    /// Everything in the folder except the file being written.
    other_bytes: u64,
    failed: bool,
    segment_index: u64,
    header_template: serde_json::Value,
    anchor: Arc<ClockAnchor>,
}

impl RotatingJsonlWriter {
    fn open(
        path: PathBuf,
        config: &FlightRecorderConfig,
        anchor: &Arc<ClockAnchor>,
    ) -> std::io::Result<Self> {
        let segment_bytes = config.segment_bytes();
        let max_segments = config.max_segments.max(1);
        let host = hostname::get()
            .ok()
            .and_then(|s| s.into_string().ok())
            .unwrap_or_else(|| "unknown".into());
        let header_template = serde_json::json!({
            "schema_version": SCHEMA_VERSION,
            "role": "host",
            "cat": "flight",
            "event": "flight.header",
            "clock_anchor": {
                "epoch_ms": anchor.epoch_us / 1_000,
                "epoch_us": anchor.epoch_us,
                "mono_us": 0,
            },
            "build": {
                "version": env!("CARGO_PKG_VERSION"),
                "labs": crate::labs::active(),
                "sha": option_env!("NANOCTL_BUILD_SHA").unwrap_or("unknown"),
                "os": crate::platform::PLATFORM,
                "arch": crate::platform::ARCHITECTURE,
                "hostname": host,
            },
            "config": {
                "max_total_bytes": config.max_total_bytes,
                "segment_bytes": segment_bytes,
                "max_segments": max_segments,
            },
        });

        let file = open_private_file(&path)?;
        let mut this = Self {
            path,
            segment_bytes,
            max_segments,
            max_total_bytes: config.max_total_bytes,
            writer: Writer::new(file),
            other_bytes: 0,
            failed: false,
            segment_index: 0,
            header_template,
            anchor: Arc::clone(anchor),
        };
        this.enforce_total_budget(0)?;
        this.write_header()?;
        this.flush()?;
        Ok(this)
    }

    fn write_header(&mut self) -> std::io::Result<()> {
        let mono_us = self.anchor.mono_us();
        let mut header = self.header_template.clone();
        if let Some(obj) = header.as_object_mut() {
            obj.insert("mono_us".into(), serde_json::json!(mono_us));
            obj.insert(
                "epoch_ms".into(),
                serde_json::json!(self.anchor.epoch_ms_for(mono_us)),
            );
            obj.insert("segment".into(), serde_json::json!(self.segment_index));
        }
        let mut line = serde_json::to_vec(&header).unwrap_or_default();
        line.push(b'\n');
        self.reserve_bytes(line.len() as u64)?;
        self.writer.write_all(&line)
    }

    fn write_line(&mut self, line: &[u8]) -> std::io::Result<()> {
        if self.failed {
            return Err(std::io::Error::other(
                "flight recorder writer stopped after a disk error",
            ));
        }
        let result = self.append_line(line);
        if result.is_err() {
            // Do not append again after a partial write or a failed rotation.
            self.failed = true;
        }
        result
    }

    fn append_line(&mut self, line: &[u8]) -> std::io::Result<()> {
        if !self.fits(line.len() as u64, self.segment_bytes)? {
            self.rotate()?;
        }
        self.reserve_bytes(line.len() as u64)?;
        self.writer.write_all(line)
    }

    fn reserve_bytes(&mut self, additional: u64) -> std::io::Result<()> {
        let limit = self.max_total_bytes.saturating_sub(self.other_bytes);
        if !self.fits(additional, limit)? {
            self.enforce_total_budget(additional)?;
        }
        Ok(())
    }

    /// Bytes that wait for compression count in full, so compress them before giving up.
    fn fits(&mut self, additional: u64, limit: u64) -> std::io::Result<bool> {
        if self.writer.size() + additional > limit {
            self.writer.flush()?;
        }
        Ok(self.writer.size() + additional <= limit)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let result = self.writer.flush();
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn rotated_path(&self, generation: usize) -> PathBuf {
        if generation == 0 {
            return self.path.clone();
        }
        let mut os = self.path.as_os_str().to_os_string();
        os.push(format!(".{generation}"));
        PathBuf::from(os)
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        self.flush()?;
        let keep_rotated = self.max_segments.saturating_sub(1);
        if keep_rotated == 0 {
            // Close it first, or its ending lands in the emptied file.
            self.writer.finish()?;
            self.writer = Writer::new(truncate_private_file(&self.path)?);
            self.segment_index += 1;
            self.enforce_total_budget(0)?;
            self.write_header()?;
            return Ok(());
        }

        let oldest = self.rotated_path(keep_rotated);
        if oldest.exists() {
            std::fs::remove_file(&oldest)?;
        }
        for generation in (1..keep_rotated).rev() {
            let from = self.rotated_path(generation);
            let to = self.rotated_path(generation + 1);
            if from.exists() {
                std::fs::rename(&from, &to)?;
            }
        }
        if self.path.exists() {
            std::fs::rename(&self.path, self.rotated_path(1))?;
        }
        self.writer = Writer::new(open_private_file(&self.path)?);
        self.segment_index += 1;
        self.enforce_total_budget(0)?;
        self.write_header()?;
        Ok(())
    }

    fn enforce_total_budget(&mut self, additional: u64) -> std::io::Result<()> {
        let mut total = 0_u64;
        let mut candidates = Vec::new();
        for entry in std::fs::read_dir(self.path.parent().unwrap())? {
            let entry = entry?;
            if entry.path() == self.path || !entry.file_type()?.is_file() {
                continue;
            }
            let meta = entry.metadata()?;
            total = total.saturating_add(meta.len());
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if is_recorder_file(&name) {
                candidates.push((meta.modified()?, entry.path(), meta.len()));
            }
        }
        let additional = additional.saturating_add(self.writer.size());
        candidates.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        for (_, path, bytes) in candidates {
            if total.saturating_add(additional) <= self.max_total_bytes {
                break;
            }
            std::fs::remove_file(path)?;
            total = total.saturating_sub(bytes);
        }
        self.other_bytes = total;
        if total.saturating_add(additional) > self.max_total_bytes {
            return Err(std::io::Error::other(
                "flight recorder disk budget exhausted",
            ));
        }
        Ok(())
    }
}

impl Write for RotatingJsonlWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.write_line(buf).map(|()| buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        RotatingJsonlWriter::flush(self)
    }
}

fn is_recorder_file(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("flight-host-") else {
        return false;
    };
    let Some((stamp, suffix)) = rest.split_once(".jsonl") else {
        return false;
    };
    // Earlier versions did not compress.
    let suffix = suffix.strip_prefix(".gz").unwrap_or(suffix);
    !stamp.is_empty()
        && stamp.bytes().all(|b| b.is_ascii_digit() || b == b'-')
        && (suffix.is_empty()
            || suffix.strip_prefix('.').is_some_and(|generation| {
                !generation.is_empty() && generation.bytes().all(|b| b.is_ascii_digit())
            }))
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn open_private_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn truncate_private_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_receive_blocks_until_a_message_arrives() {
        let (tx, rx) = mpsc::sync_channel(1);
        let (result_tx, result_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let result = receive_message(&rx, false, Duration::ZERO);
            result_tx.send(result.is_ok()).unwrap();
        });
        let idle = result_rx.recv_timeout(Duration::from_millis(30));
        let (ack, _) = mpsc::sync_channel(1);
        tx.send(WriterMessage::Flush(ack)).unwrap();
        handle.join().unwrap();
        assert!(matches!(idle, Err(mpsc::RecvTimeoutError::Timeout)));
        assert!(result_rx.recv().unwrap());

        let (_tx, rx) = mpsc::sync_channel(1);
        assert!(matches!(
            receive_message(&rx, true, Duration::ZERO),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
    }

    struct FaultWriter {
        fail_write: bool,
        fail_flush: bool,
    }

    impl Write for FaultWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.fail_write {
                Err(std::io::Error::other("injected write failure"))
            } else {
                Ok(buf.len())
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            if self.fail_flush {
                Err(std::io::Error::other("injected flush failure"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn writer_loop_accounts_for_write_and_flush_failures() {
        for fail_write in [true, false] {
            let mut writer = FaultWriter {
                fail_write,
                fail_flush: !fail_write,
            };
            let (tx, rx) = mpsc::sync_channel(4);
            for seq in 1..=2 {
                tx.send(WriterMessage::Record(Record {
                    seq,
                    mono_us: 0,
                    session_slot: 0,
                    cat: "test",
                    event: "test.record".into(),
                    frame_id: None,
                    payload: EventPayload::Json(serde_json::json!({})),
                }))
                .unwrap();
            }
            let (ack, _) = mpsc::sync_channel(1);
            tx.send(WriterMessage::Shutdown(ack)).unwrap();
            let diagnostics = WriterDiagnostics::default();
            let total_dropped = AtomicU64::new(0);
            writer_loop(
                &mut writer,
                rx,
                WriterState {
                    flush_interval: Duration::from_secs(60),
                    anchor: &ClockAnchor::now(),
                    dropped_since_report: &AtomicU64::new(0),
                    total_dropped: &total_dropped,
                    sessions: &SessionTable::new(),
                    diagnostics: &diagnostics,
                },
            );
            assert_eq!(total_dropped.load(Ordering::Relaxed), 2);
            assert!(diagnostics.errors.load(Ordering::Relaxed) > 0);
            let last_error = diagnostics.last_error.lock().unwrap();
            assert_eq!(
                last_error.as_deref(),
                Some(if fail_write {
                    "injected write failure"
                } else {
                    "injected flush failure"
                })
            );
        }
    }

    #[test]
    fn disabled_recorder_does_not_enable_debug() {
        use tracing_subscriber::{filter::LevelFilter, layer::SubscriberExt};
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_filter(LevelFilter::INFO))
            .with(tracing_layer());
        tracing::subscriber::with_default(subscriber, || {
            assert!(!enabled());
            assert!(!tracing::enabled!(tracing::Level::DEBUG));
            assert!(tracing::enabled!(tracing::Level::INFO));
        });
    }

    #[test]
    fn retention_covers_prior_process_file_sets() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path(), 16 * 1024, 4, 32);
        let anchor = Arc::new(ClockAnchor::now());
        let oldest = dir.path().join("flight-host-1000.jsonl.1");
        std::fs::write(&oldest, vec![b'x'; 8100]).unwrap();
        let newer = dir.path().join("flight-host-2000.jsonl");
        std::fs::write(&newer, vec![b'x'; 8100]).unwrap();
        for start in 3000..3004 {
            let path = dir.path().join(format!("flight-host-{start}.jsonl"));
            let mut writer = RotatingJsonlWriter::open(path, &config, &anchor).unwrap();
            if start == 3000 {
                assert!(!oldest.exists(), "prune the oldest file first");
                assert!(newer.exists(), "retain newer files while space permits");
            }
            for _ in 0..6 {
                writer.write_line(&noise(2000)).unwrap();
            }
            writer.flush().unwrap();
            let total: u64 = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().metadata().unwrap().len())
                .sum();
            assert!(
                total <= config.max_total_bytes,
                "directory contains {total} bytes"
            );
        }
        assert!(!oldest.exists());
        assert!(!newer.exists());
    }

    #[test]
    fn failed_rotation_preserves_accounting_and_stops_growth() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path(), 8192, 2, 32);
        let anchor = Arc::new(ClockAnchor::now());
        let path = dir.path().join("flight-host-3000.jsonl");
        let mut writer = RotatingJsonlWriter::open(path.clone(), &config, &anchor).unwrap();
        writer.write_line(&noise(3000)).unwrap();
        writer.flush().unwrap();
        let before = std::fs::metadata(&path).unwrap().len();
        // A directory at a segment destination makes rotation fail on every supported OS.
        std::fs::create_dir(writer.rotated_path(1)).unwrap();
        for _ in 0..10 {
            assert!(writer.write_line(&noise(3000)).is_err());
        }
        assert_eq!(std::fs::metadata(path).unwrap().len(), before);
        assert!(before <= config.max_total_bytes);
    }

    /// Bytes that do not compress.
    fn noise(len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).unwrap();
        bytes
    }

    fn test_config(
        dir: &Path,
        max_total_bytes: u64,
        max_segments: usize,
        cap: usize,
    ) -> FlightRecorderConfig {
        FlightRecorderConfig {
            dir: dir.to_path_buf(),
            max_total_bytes,
            max_segments,
            channel_capacity: cap,
            flush_interval: Duration::from_millis(20),
        }
    }

    #[test]
    fn replaced_session_teardown_preserves_active_session() {
        let dir = tempfile::tempdir().unwrap();
        let recorder =
            FlightRecorderInstance::start(test_config(dir.path(), 1024 * 1024, 4, 256)).unwrap();
        let session_a = recorder.set_session_id("session-a");
        recorder.record_json("session", "test.session_a", None, serde_json::json!({}));
        let session_b = recorder.set_session_id("session-b");
        drop(session_a);
        recorder.record_json("session", "test.session_b", None, serde_json::json!({}));
        drop(session_b);
        recorder.record_json("session", "test.host", None, serde_json::json!({}));
        recorder.flush();

        let text = crate::log_file::read_to_string(recorder.active_path());
        let records: Vec<serde_json::Value> = text
            .lines()
            .skip(1)
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 3);
        assert_eq!(records[0]["session_id"], "session-a");
        assert_eq!(records[1]["session_id"], "session-b");
        assert_eq!(records[2]["session_id"], "host");
    }

    #[test]
    fn header_and_schema_serialization() {
        let dir = tempfile::tempdir().unwrap();
        let recorder =
            FlightRecorderInstance::start(test_config(dir.path(), 1024 * 1024, 4, 256)).unwrap();
        let _session = recorder.set_session_id("sess-42");

        recorder.record_video_frame(VideoFrameMeta {
            frame_id: 7,
            capture_mono_us: 1000,
            dirty: true,
            resize_nv12_us: 220,
            encode_submit_mono_us: 1250,
            encode_complete_mono_us: 3400,
            encode_us: 2150,
            queue_us: 0,
            capture_wait_us: 0,
            codec: "hevc",
            profile: "main",
            is_keyframe: true,
            encoded_bytes: 18432,
            average_qp: None,
            target_kbps: 20_000,
            target_fps: 120,
            width: 1920,
            height: 1080,
            queue_depth: 1,
        });
        recorder.record_udp_pacing(UdpPacingMeta {
            bytes: 1200,
            delay_us: 450,
            actual_us: 520,
            rate_bps: 2_500_000,
            is_repair: false,
        });
        recorder.record_audio_packet(AudioPacketMeta {
            seq: 99,
            timestamp: 48_000,
            encode_us: 110,
            encoded_bytes: 160,
            bitrate_kbps: 128,
            queue_depth: 0,
            dropped: false,
            drop_reason: None,
        });
        recorder.record_gamepad_feedback(GamepadFeedbackMeta {
            slot: 0,
            seq: 5,
            lane: "rumble",
            dropped_stale: false,
            left_motor: 128,
            right_motor: 64,
        });
        recorder.flush();

        let text = crate::log_file::read_to_string(recorder.active_path());
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 5, "header + 4 events");

        let header = &lines[0];
        assert_eq!(header["schema_version"], SCHEMA_VERSION);
        assert_eq!(header["event"], "flight.header");
        assert_eq!(header["role"], "host");
        assert!(header["clock_anchor"]["epoch_us"].as_u64().unwrap() > 0);
        assert_eq!(header["clock_anchor"]["mono_us"], 0);

        let video = &lines[1];
        assert_eq!(video["event"], "video.frame");
        assert_eq!(video["session_id"], "sess-42");
        assert_eq!(video["frame_id"], 7);
        assert_eq!(video["encoded_bytes"], 18432);
        assert_eq!(video["is_keyframe"], true);
        assert_eq!(video["seq"], 1);

        let pacing = &lines[2];
        assert_eq!(pacing["event"], "udp.pacing");
        assert_eq!(pacing["delay_us"], 450);
        assert_eq!(pacing["actual_us"], 520);
        assert_eq!(pacing["seq"], 2);

        let audio = &lines[3];
        assert_eq!(audio["event"], "audio.packet");
        assert_eq!(audio["packet_seq"], 99);
        assert_eq!(audio["seq"], 3);

        let feedback = &lines[4];
        assert_eq!(feedback["event"], "gamepad.feedback");
        assert_eq!(feedback["left_motor"], 128);
        assert_eq!(feedback["seq"], 4);
    }

    #[test]
    fn high_rate_non_blocking_backpressure_never_stalls() {
        let dir = tempfile::tempdir().unwrap();
        // Tiny channel capacity (4) so a tight producer burst forces backpressure drops.
        let recorder =
            FlightRecorderInstance::start(test_config(dir.path(), 4 * 1024 * 1024, 4, 4)).unwrap();

        let started = Instant::now();
        for i in 0..20_000_u32 {
            recorder.record_udp_pacing(UdpPacingMeta {
                bytes: 1200,
                delay_us: u64::from(i),
                actual_us: u64::from(i),
                rate_bps: 2_000_000,
                is_repair: false,
            });
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "producer must never stall on disk I/O (took {elapsed:?})"
        );
        recorder.flush();

        // Even if the writer kept up on a fast SSD, total written + dropped must equal 20,000.
        let text = crate::log_file::read_to_string(recorder.active_path());
        let mut pacing_written = 0_u64;
        let mut drop_events_total = 0_u64;
        for line in text.lines() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            match v["event"].as_str() {
                Some("udp.pacing") => pacing_written += 1,
                Some("telemetry.dropped") => {
                    drop_events_total += v["dropped_count"].as_u64().unwrap_or(0);
                }
                _ => {}
            }
        }
        let dropped = recorder.dropped_count();
        assert_eq!(pacing_written + dropped, 20_000);
        if dropped > 0 {
            assert_eq!(drop_events_total, dropped);
        }
    }

    #[test]
    fn rotation_and_size_cap_enforcement() {
        let dir = tempfile::tempdir().unwrap();
        // 24 KiB max across 4 segments => 6 KiB per segment.
        let max_total = 24 * 1024;
        let recorder =
            FlightRecorderInstance::start(test_config(dir.path(), max_total, 4, 4096)).unwrap();

        for i in 0..2_000_u32 {
            recorder.record_video_frame(VideoFrameMeta {
                frame_id: i,
                capture_mono_us: u64::from(i) * 8333,
                dirty: true,
                resize_nv12_us: 150,
                encode_submit_mono_us: u64::from(i) * 8333 + 200,
                encode_complete_mono_us: u64::from(i) * 8333 + 1200,
                encode_us: 1000,
                queue_us: 0,
                capture_wait_us: 0,
                codec: "h264",
                profile: "high",
                is_keyframe: i % 60 == 0,
                encoded_bytes: 12000,
                average_qp: None,
                target_kbps: 15_000,
                target_fps: 120,
                width: 1920,
                height: 1080,
                queue_depth: 0,
            });
        }
        recorder.flush();

        let base = recorder.active_path();
        let mut total_bytes = 0_u64;
        let mut files_found = 0_usize;
        for generation in 0..4 {
            let p = if generation == 0 {
                base.to_path_buf()
            } else {
                let mut os = base.as_os_str().to_os_string();
                os.push(format!(".{generation}"));
                PathBuf::from(os)
            };
            if p.exists() {
                files_found += 1;
                let content = crate::log_file::read_to_string(&p);
                total_bytes += std::fs::metadata(&p).unwrap().len();
                let first: serde_json::Value =
                    serde_json::from_str(content.lines().next().unwrap()).unwrap();
                assert_eq!(first["event"], "flight.header");
            }
        }
        assert!(files_found >= 2, "expected rotation to create segments");
        let mut overflow = base.as_os_str().to_os_string();
        overflow.push(".4");
        assert!(
            !PathBuf::from(overflow).exists(),
            "must not exceed max_segments"
        );
        assert!(
            total_bytes <= max_total,
            "total bytes {total_bytes} exceeded cap {max_total}"
        );
    }

    #[test]
    fn redacts_sensitive_clipboard_and_text_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let recorder =
            FlightRecorderInstance::start(test_config(dir.path(), 1024 * 1024, 4, 256)).unwrap();

        let secret_clipboard = br#"{"type":"clipboard","text":"SUPER_SECRET_PASSWORD_123"}"#;
        let (kind, opcode, redacted) = classify_input_bytes(secret_clipboard);
        assert_eq!(kind, "json.clipboard");
        assert!(redacted);
        recorder.record_input_event(InputEventMeta {
            lane: "control",
            kind,
            opcode,
            byte_len: secret_clipboard.len() as u32,
            queue_depth: 1,
            coalesced: false,
            dropped: false,
            redacted,
            gamepad_seq: None,
        });

        let secret_text = b"\x06hunter2-secret-keystroke";
        let (kind2, opcode2, redacted2) = classify_input_bytes(secret_text);
        assert_eq!(kind2, "wire.text");
        assert_eq!(opcode2, Some(6));
        assert!(redacted2);
        recorder.record_input_event(InputEventMeta {
            lane: "control",
            kind: kind2,
            opcode: opcode2,
            byte_len: secret_text.len() as u32,
            queue_depth: 2,
            coalesced: false,
            dropped: false,
            redacted: redacted2,
            gamepad_seq: None,
        });
        recorder.flush();

        let raw = crate::log_file::read_to_string(recorder.active_path());
        assert!(!raw.contains("SUPER_SECRET_PASSWORD_123"));
        assert!(!raw.contains("hunter2"));
        assert!(raw.contains("\"json.clipboard\""));
        assert!(raw.contains("\"wire.text\""));
        assert!(raw.contains("\"redacted\":true"));
    }

    #[test]
    fn streaming_format_record_preserves_json_schema_and_buffer_reuse() {
        let anchor = ClockAnchor::now();
        let mut buf = Vec::with_capacity(1024);
        let initial_ptr = buf.as_ptr();
        let record = Record {
            seq: 7,
            mono_us: 123_456,
            session_slot: 1,
            cat: "video",
            event: std::borrow::Cow::Borrowed("video.frame"),
            frame_id: Some(99),
            payload: EventPayload::VideoFrame(VideoFrameMeta {
                frame_id: 99,
                capture_mono_us: 120_000,
                dirty: true,
                resize_nv12_us: 850,
                encode_submit_mono_us: 121_000,
                encode_complete_mono_us: 123_400,
                encode_us: 2_400,
                queue_us: 0,
                capture_wait_us: 0,
                codec: "h264",
                profile: "nvenc",
                is_keyframe: false,
                encoded_bytes: 18_432,
                average_qp: None,
                target_kbps: 20_000,
                target_fps: 60,
                width: 2560,
                height: 1440,
                queue_depth: 1,
            }),
        };
        format_record_with_session(&mut buf, &record, &anchor, "sess-1");
        assert_eq!(buf.as_ptr(), initial_ptr);
        assert_eq!(buf.last(), Some(&b'\n'));
        let parsed: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(parsed["schema_version"], SCHEMA_VERSION);
        assert_eq!(parsed["role"], "host");
        assert_eq!(parsed["session_id"], "sess-1");
        assert_eq!(parsed["frame_id"], 99);
        assert_eq!(parsed["codec"], "h264");
        assert_eq!(parsed["encoded_bytes"], 18_432);
        assert_eq!(parsed["width"], 2560);
        assert_eq!(parsed["height"], 1440);
    }

    #[test]
    #[ignore = "timing benchmark: run with --release -- --ignored --nocapture"]
    fn benchmark_flight_recorder_streaming_json() {
        use std::hint::black_box;

        let anchor = ClockAnchor::now();
        let sessions = SessionTable::new();
        let slot = sessions.set("gaming-session-4k60");
        let video_record = Record {
            seq: 1,
            mono_us: 500_000,
            session_slot: slot,
            cat: "video",
            event: std::borrow::Cow::Borrowed("video.frame"),
            frame_id: Some(100),
            payload: EventPayload::VideoFrame(VideoFrameMeta {
                frame_id: 100,
                capture_mono_us: 495_000,
                dirty: true,
                resize_nv12_us: 900,
                encode_submit_mono_us: 496_000,
                encode_complete_mono_us: 499_800,
                encode_us: 3_800,
                queue_us: 0,
                capture_wait_us: 0,
                codec: "h264",
                profile: "nvenc",
                is_keyframe: false,
                encoded_bytes: 24_576,
                average_qp: None,
                target_kbps: 25_000,
                target_fps: 60,
                width: 3840,
                height: 2160,
                queue_depth: 1,
            }),
        };
        let iters = 50_000usize;
        let mut buf = Vec::with_capacity(1024);

        // Baseline: RwLock resolve + serde_json::Map (24 heap allocations/event)
        let t0 = Instant::now();
        let mut old_bytes = 0usize;
        for _ in 0..iters {
            buf.clear();
            let sid = sessions.resolve(video_record.session_slot);
            let epoch_ms = anchor.epoch_ms_for(video_record.mono_us);
            let mut obj = serde_json::Map::with_capacity(24);
            obj.insert("schema_version".into(), serde_json::json!(SCHEMA_VERSION));
            obj.insert("role".into(), serde_json::json!("host"));
            obj.insert("session_id".into(), serde_json::json!(sid.as_ref()));
            obj.insert("seq".into(), serde_json::json!(video_record.seq));
            obj.insert("mono_us".into(), serde_json::json!(video_record.mono_us));
            obj.insert("epoch_ms".into(), serde_json::json!(epoch_ms));
            obj.insert("cat".into(), serde_json::json!(video_record.cat));
            obj.insert(
                "event".into(),
                serde_json::json!(video_record.event.as_ref()),
            );
            if let Some(frame_id) = video_record.frame_id {
                obj.insert("frame_id".into(), serde_json::json!(frame_id));
            }
            if let EventPayload::VideoFrame(m) = &video_record.payload {
                obj.insert(
                    "capture_mono_us".into(),
                    serde_json::json!(m.capture_mono_us),
                );
                obj.insert("dirty".into(), serde_json::json!(m.dirty));
                obj.insert("resize_nv12_us".into(), serde_json::json!(m.resize_nv12_us));
                obj.insert(
                    "encode_submit_mono_us".into(),
                    serde_json::json!(m.encode_submit_mono_us),
                );
                obj.insert(
                    "encode_complete_mono_us".into(),
                    serde_json::json!(m.encode_complete_mono_us),
                );
                obj.insert("encode_us".into(), serde_json::json!(m.encode_us));
                obj.insert("codec".into(), serde_json::json!(m.codec));
                obj.insert("profile".into(), serde_json::json!(m.profile));
                obj.insert("is_keyframe".into(), serde_json::json!(m.is_keyframe));
                obj.insert("encoded_bytes".into(), serde_json::json!(m.encoded_bytes));
                obj.insert("target_kbps".into(), serde_json::json!(m.target_kbps));
                obj.insert("target_fps".into(), serde_json::json!(m.target_fps));
                obj.insert("width".into(), serde_json::json!(m.width));
                obj.insert("height".into(), serde_json::json!(m.height));
                obj.insert("queue_depth".into(), serde_json::json!(m.queue_depth));
            }
            serde_json::to_writer(&mut buf, &serde_json::Value::Object(obj)).unwrap();
            buf.push(b'\n');
            old_bytes += black_box(buf.len());
        }
        let old_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // Optimized: cached session_id + streaming SerializeMap (0 heap allocations/event)
        let t1 = Instant::now();
        let mut new_bytes = 0usize;
        let cached_id = sessions.resolve(video_record.session_slot);
        for _ in 0..iters {
            buf.clear();
            format_record_with_session(&mut buf, &video_record, &anchor, cached_id.as_ref());
            new_bytes += black_box(buf.len());
        }
        let new_ms = t1.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(old_bytes, new_bytes);
        println!(
            "[flight-recorder-json] {iters} 4K60 VideoFrame records: old_map={old_ms:.2}ms new_stream={new_ms:.2}ms speedup={:.2}x (1.2M+ -> 0 heap allocs)",
            old_ms / new_ms,
        );
    }
}
