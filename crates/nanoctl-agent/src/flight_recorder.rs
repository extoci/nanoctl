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
//! - Output rotates across bounded segments (default 1024 MiB total across 8 x 128 MiB
//!   segments). Every segment begins with a self-describing `flight.header` record.

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use directories::ProjectDirs;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

pub const SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_MAX_MB: u64 = 1024;
pub const DEFAULT_MAX_SEGMENTS: usize = 8;
pub const DEFAULT_CHANNEL_CAPACITY: usize = 16_384;
const WRITER_BUF_BYTES: usize = 256 * 1024;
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

pub fn init_from_env() {
    let env_enabled = std::env::var("NANOCTL_FLIGHT_RECORDER")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    if !env_enabled {
        return;
    }
    let max_mb = std::env::var("NANOCTL_FLIGHT_RECORDER_MAX_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok());
    let dir = std::env::var_os("NANOCTL_FLIGHT_RECORDER_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    if let Err(error) = enable(max_mb, dir) {
        tracing::warn!(%error, "cannot initialize flight recorder from environment");
    }
}

pub fn enable(max_mb: Option<u64>, dir: Option<PathBuf>) -> std::io::Result<PathBuf> {
    if let Some(instance) = GLOBAL.get() {
        ENABLED.store(true, Ordering::Release);
        return Ok(instance.active_path().to_path_buf());
    }
    let config = FlightRecorderConfig::default_with_overrides(max_mb, dir).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "cannot determine flight recorder directory",
        )
    })?;
    let instance = FlightRecorderInstance::start(config)?;
    let path = instance.active_path().to_path_buf();
    let _ = GLOBAL.set(instance);
    ENABLED.store(true, Ordering::Release);
    Ok(path)
}

pub fn active_path() -> Option<PathBuf> {
    GLOBAL
        .get()
        .map(|instance| instance.active_path().to_path_buf())
}

pub fn dropped_count() -> u64 {
    GLOBAL.get().map_or(0, |instance| instance.dropped_count())
}

#[inline]
pub fn mono_us() -> u64 {
    GLOBAL.get().map_or(0, |instance| instance.mono_us())
}

pub fn set_session_id(session_id: Option<&str>) {
    if let Some(instance) = GLOBAL.get() {
        instance.set_session_id(session_id);
    }
}

pub fn flush() {
    if let Some(instance) = GLOBAL.get() {
        instance.flush();
    }
}

pub fn shutdown() {
    ENABLED.store(false, Ordering::Release);
    if let Some(instance) = GLOBAL.get() {
        instance.flush();
    }
}

// ---------------------------------------------------------------------------
// Zero-allocation hot-path metadata structs (no raw pixels/bitstream/PCM/text)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct VideoFrameMeta {
    pub frame_id: u32,
    pub capture_mono_us: u64,
    pub dirty: bool,
    pub resize_nv12_us: u32,
    pub encode_submit_mono_us: u64,
    pub encode_complete_mono_us: u64,
    pub encode_us: u32,
    pub codec: &'static str,
    pub profile: &'static str,
    pub is_keyframe: bool,
    pub encoded_bytes: u32,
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
// Tracing layer for warnings and errors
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
            self.fields
                .insert(field.name().to_owned(), serde_json::Value::String(rendered));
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
        if level != Level::WARN && level != Level::ERROR {
            return;
        }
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
        let event_name = if level == Level::ERROR {
            "log.error"
        } else {
            "log.warn"
        };
        record_json("system", event_name, serde_json::Value::Object(obj));
    }
}

pub fn tracing_layer<S>() -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    FlightTracingLayer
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
    entries: RwLock<HashMap<u64, Arc<str>>>,
}

impl SessionTable {
    fn new() -> Self {
        let mut map = HashMap::new();
        map.insert(0, Arc::<str>::from("host"));
        Self {
            current_slot: AtomicU64::new(0),
            entries: RwLock::new(map),
        }
    }

    fn set(&self, session_id: Option<&str>) {
        let next = self.current_slot.fetch_add(1, Ordering::AcqRel) + 1;
        let label: Arc<str> = match session_id {
            Some(id) if !id.is_empty() => Arc::from(id),
            _ => Arc::from("host"),
        };
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        if entries.len() > 128 {
            let min_keep = next.saturating_sub(32);
            entries.retain(|&slot, _| slot == 0 || slot >= min_keep);
        }
        entries.insert(next, label);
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

pub struct FlightRecorderInstance {
    active_path: PathBuf,
    tx: SyncSender<WriterMessage>,
    anchor: Arc<ClockAnchor>,
    seq: AtomicU64,
    dropped_since_report: Arc<AtomicU64>,
    total_dropped: Arc<AtomicU64>,
    sessions: Arc<SessionTable>,
    join_handle: Mutex<Option<thread::JoinHandle<()>>>,
}

impl FlightRecorderInstance {
    pub fn start(config: FlightRecorderConfig) -> std::io::Result<Self> {
        create_private_dir(&config.dir)?;
        let anchor = Arc::new(ClockAnchor::now());
        let file_name = format!("flight-host-{}.jsonl", anchor.epoch_us / 1_000);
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

        // Open the initial file synchronously so start() returns an error immediately
        // if the directory is unwritable.
        let mut writer = RotatingJsonlWriter::open(writer_path, &config, &writer_anchor)?;

        let handle = thread::Builder::new()
            .name("nanoctl-flight-recorder".into())
            .spawn(move || {
                writer_loop(
                    &mut writer,
                    rx,
                    config.flush_interval,
                    &writer_anchor,
                    &writer_dropped,
                    &writer_total_dropped,
                    &writer_sessions,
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

    pub fn set_session_id(&self, session_id: Option<&str>) {
        self.sessions.set(session_id);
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
        self.enqueue(
            "udp",
            "udp.repair",
            Some(meta.frame_seq),
            EventPayload::UdpRepair(meta),
        );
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

fn writer_loop(
    writer: &mut RotatingJsonlWriter,
    rx: mpsc::Receiver<WriterMessage>,
    flush_interval: Duration,
    anchor: &ClockAnchor,
    dropped_since_report: &AtomicU64,
    total_dropped: &AtomicU64,
    sessions: &SessionTable,
) {
    let mut pending_since_flush = 0_usize;
    let mut last_flush = Instant::now();
    let mut line_buf = Vec::<u8>::with_capacity(1024);

    loop {
        let msg = match rx.recv_timeout(flush_interval) {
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
                let _ = writer.write_line(&line_buf);
                pending_since_flush += 1;
            }
        }

        match msg {
            Some(WriterMessage::Record(record)) => {
                line_buf.clear();
                format_record(&mut line_buf, &record, anchor, sessions);
                let _ = writer.write_line(&line_buf);
                pending_since_flush += 1;
            }
            Some(WriterMessage::Flush(ack)) => {
                let _ = writer.flush();
                pending_since_flush = 0;
                last_flush = Instant::now();
                let _ = ack.send(());
            }
            Some(WriterMessage::Shutdown(ack)) => {
                let _ = writer.flush();
                let _ = ack.send(());
                break;
            }
            None => {}
        }

        if pending_since_flush >= FLUSH_EVERY_RECORDS
            || (pending_since_flush > 0 && last_flush.elapsed() >= flush_interval)
        {
            let _ = writer.flush();
            pending_since_flush = 0;
            last_flush = Instant::now();
        }
    }

    let _ = writer.flush();
}

fn format_record(
    buf: &mut Vec<u8>,
    record: &Record,
    anchor: &ClockAnchor,
    sessions: &SessionTable,
) {
    let session_id = sessions.resolve(record.session_slot);
    let epoch_ms = anchor.epoch_ms_for(record.mono_us);
    let mut obj = serde_json::Map::with_capacity(20);
    obj.insert("schema_version".into(), serde_json::json!(SCHEMA_VERSION));
    obj.insert("role".into(), serde_json::json!("host"));
    obj.insert("session_id".into(), serde_json::json!(session_id.as_ref()));
    obj.insert("seq".into(), serde_json::json!(record.seq));
    obj.insert("mono_us".into(), serde_json::json!(record.mono_us));
    obj.insert("epoch_ms".into(), serde_json::json!(epoch_ms));
    obj.insert("cat".into(), serde_json::json!(record.cat));
    obj.insert("event".into(), serde_json::json!(record.event.as_ref()));
    if let Some(frame_id) = record.frame_id {
        obj.insert("frame_id".into(), serde_json::json!(frame_id));
    }

    match &record.payload {
        EventPayload::VideoFrame(m) => {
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
        EventPayload::VideoDrop(m) => {
            obj.insert("reason".into(), serde_json::json!(m.reason));
            obj.insert("queue_depth".into(), serde_json::json!(m.queue_depth));
            obj.insert("width".into(), serde_json::json!(m.width));
            obj.insert("height".into(), serde_json::json!(m.height));
        }
        EventPayload::UdpPacing(m) => {
            obj.insert("bytes".into(), serde_json::json!(m.bytes));
            obj.insert("delay_us".into(), serde_json::json!(m.delay_us));
            obj.insert("rate_bps".into(), serde_json::json!(m.rate_bps));
            obj.insert("is_repair".into(), serde_json::json!(m.is_repair));
        }
        EventPayload::UdpSocketError(m) => {
            obj.insert("op".into(), serde_json::json!(m.op));
            obj.insert("error_kind".into(), serde_json::json!(m.kind));
            if let Some(code) = m.raw_os_error {
                obj.insert("raw_os_error".into(), serde_json::json!(code));
            }
            obj.insert("bytes".into(), serde_json::json!(m.bytes));
        }
        EventPayload::UdpRepair(m) => {
            obj.insert("repair_kind".into(), serde_json::json!(m.kind));
            obj.insert("frame_seq".into(), serde_json::json!(m.frame_seq));
            obj.insert("part".into(), serde_json::json!(m.part));
            obj.insert(
                "parts_requested".into(),
                serde_json::json!(m.parts_requested),
            );
            obj.insert("parts_sent".into(), serde_json::json!(m.parts_sent));
            obj.insert("bytes".into(), serde_json::json!(m.bytes));
        }
        EventPayload::UdpLinkStats(m) => {
            obj.insert("received".into(), serde_json::json!(m.received));
            obj.insert("lost".into(), serde_json::json!(m.lost));
            obj.insert("rtt_ms".into(), serde_json::json!(m.rtt_ms));
            obj.insert("repair_bytes".into(), serde_json::json!(m.repair_bytes));
        }
        EventPayload::AudioPacket(m) => {
            obj.insert("packet_seq".into(), serde_json::json!(m.seq));
            obj.insert("rtp_timestamp".into(), serde_json::json!(m.timestamp));
            obj.insert("encode_us".into(), serde_json::json!(m.encode_us));
            obj.insert("encoded_bytes".into(), serde_json::json!(m.encoded_bytes));
            obj.insert("bitrate_kbps".into(), serde_json::json!(m.bitrate_kbps));
            obj.insert("queue_depth".into(), serde_json::json!(m.queue_depth));
            obj.insert("dropped".into(), serde_json::json!(m.dropped));
            if let Some(reason) = m.drop_reason {
                obj.insert("drop_reason".into(), serde_json::json!(reason));
            }
        }
        EventPayload::InputEvent(m) => {
            obj.insert("lane".into(), serde_json::json!(m.lane));
            obj.insert("input_kind".into(), serde_json::json!(m.kind));
            if let Some(opcode) = m.opcode {
                obj.insert("opcode".into(), serde_json::json!(opcode));
            }
            obj.insert("byte_len".into(), serde_json::json!(m.byte_len));
            obj.insert("queue_depth".into(), serde_json::json!(m.queue_depth));
            obj.insert("coalesced".into(), serde_json::json!(m.coalesced));
            obj.insert("dropped".into(), serde_json::json!(m.dropped));
            obj.insert("redacted".into(), serde_json::json!(m.redacted));
        }
        EventPayload::GamepadFeedback(m) => {
            obj.insert("slot".into(), serde_json::json!(m.slot));
            obj.insert("feedback_seq".into(), serde_json::json!(m.seq));
            obj.insert("lane".into(), serde_json::json!(m.lane));
            obj.insert("dropped_stale".into(), serde_json::json!(m.dropped_stale));
            obj.insert("left_motor".into(), serde_json::json!(m.left_motor));
            obj.insert("right_motor".into(), serde_json::json!(m.right_motor));
        }
        EventPayload::BenchTrace(m) => {
            obj.insert("stage".into(), serde_json::json!(m.stage));
            obj.insert("sequence".into(), serde_json::json!(m.sequence));
            obj.insert("bench_mono_ms".into(), serde_json::json!(m.bench_mono_ms));
        }
        EventPayload::Json(value) => {
            if let serde_json::Value::Object(map) = value {
                for (k, v) in map {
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
                        obj.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }

    if serde_json::to_writer(&mut *buf, &serde_json::Value::Object(obj)).is_err() {
        buf.extend_from_slice(b"{\"event\":\"flight.serialization_error\"}");
    }
    buf.push(b'\n');
}

struct RotatingJsonlWriter {
    path: PathBuf,
    segment_bytes: u64,
    max_segments: usize,
    max_total_bytes: u64,
    writer: BufWriter<File>,
    current_bytes: u64,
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
            writer: BufWriter::with_capacity(WRITER_BUF_BYTES, file),
            current_bytes: 0,
            segment_index: 0,
            header_template,
            anchor: Arc::clone(anchor),
        };
        this.write_header()?;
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
        self.writer.write_all(&line)?;
        self.current_bytes += line.len() as u64;
        Ok(())
    }

    fn write_line(&mut self, line: &[u8]) -> std::io::Result<()> {
        if self.current_bytes > 0
            && self.current_bytes.saturating_add(line.len() as u64) > self.segment_bytes
        {
            self.rotate()?;
        }
        self.writer.write_all(line)?;
        self.current_bytes += line.len() as u64;
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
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
        self.writer.flush()?;
        let keep_rotated = self.max_segments.saturating_sub(1);
        if keep_rotated == 0 {
            let file = truncate_private_file(&self.path)?;
            self.writer = BufWriter::with_capacity(WRITER_BUF_BYTES, file);
            self.current_bytes = 0;
            self.segment_index += 1;
            self.write_header()?;
            return Ok(());
        }

        let oldest = self.rotated_path(keep_rotated);
        if oldest.exists() {
            let _ = std::fs::remove_file(&oldest);
        }
        for generation in (1..keep_rotated).rev() {
            let from = self.rotated_path(generation);
            let to = self.rotated_path(generation + 1);
            if from.exists() {
                let _ = std::fs::rename(&from, &to);
            }
        }
        if self.path.exists() {
            let _ = std::fs::rename(&self.path, self.rotated_path(1));
        }
        let file = open_private_file(&self.path)?;
        self.writer = BufWriter::with_capacity(WRITER_BUF_BYTES, file);
        self.current_bytes = 0;
        self.segment_index += 1;
        self.write_header()?;
        self.enforce_total_budget();
        Ok(())
    }

    fn enforce_total_budget(&self) {
        let mut total = self.current_bytes;
        for generation in 1..self.max_segments {
            let candidate = self.rotated_path(generation);
            if let Ok(meta) = std::fs::metadata(&candidate) {
                if total.saturating_add(meta.len()) > self.max_total_bytes {
                    let _ = std::fs::remove_file(&candidate);
                } else {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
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
    options.create(true).append(true);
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
    fn header_and_schema_serialization() {
        let dir = tempfile::tempdir().unwrap();
        let recorder =
            FlightRecorderInstance::start(test_config(dir.path(), 1024 * 1024, 4, 256)).unwrap();
        recorder.set_session_id(Some("sess-42"));

        recorder.record_video_frame(VideoFrameMeta {
            frame_id: 7,
            capture_mono_us: 1000,
            dirty: true,
            resize_nv12_us: 220,
            encode_submit_mono_us: 1250,
            encode_complete_mono_us: 3400,
            encode_us: 2150,
            codec: "hevc",
            profile: "main",
            is_keyframe: true,
            encoded_bytes: 18432,
            target_kbps: 20_000,
            target_fps: 120,
            width: 1920,
            height: 1080,
            queue_depth: 1,
        });
        recorder.record_udp_pacing(UdpPacingMeta {
            bytes: 1200,
            delay_us: 450,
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

        let text = std::fs::read_to_string(recorder.active_path()).unwrap();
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
        let text = std::fs::read_to_string(recorder.active_path()).unwrap();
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

        for i in 0..400_u32 {
            recorder.record_video_frame(VideoFrameMeta {
                frame_id: i,
                capture_mono_us: u64::from(i) * 8333,
                dirty: true,
                resize_nv12_us: 150,
                encode_submit_mono_us: u64::from(i) * 8333 + 200,
                encode_complete_mono_us: u64::from(i) * 8333 + 1200,
                encode_us: 1000,
                codec: "h264",
                profile: "high",
                is_keyframe: i % 60 == 0,
                encoded_bytes: 12000,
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
                let content = std::fs::read_to_string(&p).unwrap();
                total_bytes += content.len() as u64;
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
            total_bytes <= max_total + 4096,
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
        });
        recorder.flush();

        let raw = std::fs::read_to_string(recorder.active_path()).unwrap();
        assert!(!raw.contains("SUPER_SECRET_PASSWORD_123"));
        assert!(!raw.contains("hunter2"));
        assert!(raw.contains("\"json.clipboard\""));
        assert!(raw.contains("\"wire.text\""));
        assert!(raw.contains("\"redacted\":true"));
    }
}
