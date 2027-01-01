use crate::audio::AudioPlayer;
use crate::audio_startup::AudioStartup;
use crate::control_writer::ControlWriter;
#[cfg(all(test, target_os = "macos"))]
use crate::decoder::ParameterSets;
use crate::decoder::{Codec, Decoder, SendFrame};
use crate::protocol::*;
use anyhow::{Context, Result, anyhow};
use async_channel::{Receiver, Sender};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use smallvec::SmallVec;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpStream, UdpSocket},
    sync::watch,
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::{Message, client::IntoClientRequest},
};

fn encode_udp_packet_into_slice(
    kind: UdpPacketKind,
    flags: u8,
    token: u64,
    payload: &[u8],
    out: &mut [u8],
) -> usize {
    let total = UDP_HEADER_LEN + payload.len();
    debug_assert!(total <= out.len());
    out[0] = (UDP_PROTO_VERSION << 6) | (kind as u8 & 0x3F);
    out[1] = flags;
    out[2..10].copy_from_slice(&token.to_le_bytes());
    out[10..total].copy_from_slice(payload);
    total
}

async fn send_udp_fast(socket: &UdpSocket, buf: &[u8]) -> std::io::Result<usize> {
    match socket.try_send(buf) {
        Ok(n) => Ok(n),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => socket.send(buf).await,
        Err(error) => Err(error),
    }
}

// Keys, gamepad snapshots/detaches, and control JSON share negotiation and
// fallback encoding so older hosts keep receiving the existing envelope.
fn encode_websocket_control(payload: Vec<u8>, binary_capability: Option<bool>) -> Message {
    if binary_capability == Some(true) {
        Message::Binary(payload.into())
    } else {
        Message::Text(encode_udp_control_json(&payload).into())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StreamStats {
    pub fed: usize,
    pub keyframe_requests: usize,
    pub fps: usize,
    pub bitrate_kbps: u32,
    pub rtt_ms: Option<u64>,
    pub packet_loss_percent: f64,
    pub codec: &'static str,
}

#[allow(dead_code)]
pub enum Event {
    Progress(&'static str),
    Cursor(Option<[f32; 2]>, Option<crate::protocol::CursorImage>),
    ActiveCodec(&'static str),
    EncoderNotice(Option<&'static str>),
    Timeline(crate::timeline::Session),
    Host(Box<HostInfo>),
    Frame {
        generation: u64,
        frame: SendFrame,
    },
    Stats(StreamStats),
    Route(crate::protocol::Route),
    Log(String),
    Closed {
        generation: u64,
        reason: String,
        reconnecting: bool,
    },
    ClipboardText(String),
    ClipboardImage,
    AudioOutputs(Vec<AudioOutput>, Option<String>),
    /// The recording the host is making, if any.
    Recording(Option<u64>),
    InputReady,
}

// Discovery is independent of the currently connected session.
pub enum AppEvent {
    Session {
        session_id: u64,
        event: Event,
    },
    Hosts {
        generation: u64,
        hosts: Vec<DiscoveredHost>,
    },
}

#[derive(Clone)]
struct SessionEvents {
    session_id: u64,
    sender: Sender<AppEvent>,
}

impl SessionEvents {
    async fn send(&self, event: Event) -> Result<(), async_channel::SendError<AppEvent>> {
        self.sender
            .send(AppEvent::Session {
                session_id: self.session_id,
                event,
            })
            .await
    }

    fn try_send(&self, event: Event) -> Result<(), async_channel::TrySendError<AppEvent>> {
        self.sender.try_send(AppEvent::Session {
            session_id: self.session_id,
            event,
        })
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
#[derive(Debug)]
pub struct RelativeInputReceipt(Arc<tokio::sync::Notify>);

#[cfg(any(target_os = "macos", target_os = "windows", test))]
impl RelativeInputReceipt {
    pub(crate) fn new(notify: Arc<tokio::sync::Notify>) -> Self {
        Self(notify)
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
impl Drop for RelativeInputReceipt {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[derive(Debug)]
pub enum Command {
    Input(Vec<u8>),
    PreSequencedInput {
        token: u64,
        payload: Vec<u8>,
    },
    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    RelativeInput {
        bytes: [u8; 5],
        processed: RelativeInputReceipt,
    },
    ControlJson(String),
    ClipboardText(String),
    /// `None` follows the host's own default.
    AudioOutput(Option<String>),
    /// Start or stop recording on the host, or only ask it to report.
    Recording(Option<bool>),
    Disconnect,
}

#[derive(Clone)]
pub(crate) struct DirectUdpTarget {
    socket: Arc<UdpSocket>,
    token: u64,
    sequenced_input: bool,
    sequenced_wheel_input: bool,
    critical_input_sequence: Arc<std::sync::atomic::AtomicU32>,
}

#[derive(Clone, Default)]
pub(crate) struct DirectUdpSlot {
    target: Arc<std::sync::RwLock<Option<DirectUdpTarget>>>,
}

pub(crate) struct DirectUdpGuard {
    slot: DirectUdpSlot,
}

impl Drop for DirectUdpGuard {
    fn drop(&mut self) {
        self.slot.clear();
    }
}

impl DirectUdpSlot {
    fn install(&self, target: DirectUdpTarget) -> DirectUdpGuard {
        if let Ok(mut guard) = self.target.write() {
            *guard = Some(target);
        }
        DirectUdpGuard { slot: self.clone() }
    }

    #[cfg(test)]
    pub(crate) fn install_for_test(&self, socket: Arc<UdpSocket>, token: u64) -> DirectUdpGuard {
        self.install(DirectUdpTarget {
            socket,
            token,
            sequenced_input: true,
            sequenced_wheel_input: true,
            critical_input_sequence: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        })
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut guard) = self.target.write() {
            *guard = None;
        }
    }

    #[inline]
    pub(crate) fn try_send_relative(&self, dx: i16, dy: i16) -> bool {
        if dx == 0 && dy == 0 {
            return false;
        }
        let Ok(guard) = self.target.read() else {
            return false;
        };
        let Some(target) = guard.as_ref() else {
            return false;
        };
        let tok = target.token.to_le_bytes();
        let x = dx.to_le_bytes();
        let y = dy.to_le_bytes();
        let pkt = [
            (UDP_PROTO_VERSION << 6) | (UdpPacketKind::Input as u8 & 0x3F),
            0,
            tok[0],
            tok[1],
            tok[2],
            tok[3],
            tok[4],
            tok[5],
            tok[6],
            tok[7],
            14,
            x[0],
            x[1],
            y[0],
            y[1],
        ];
        socket2::SockRef::from(&*target.socket).send(&pkt).is_ok()
    }

    pub(crate) fn try_send_raw_udp(&self, bytes: &[u8]) -> bool {
        let Ok(guard) = self.target.read() else {
            return false;
        };
        let Some(target) = guard.as_ref() else {
            return false;
        };
        let sock = socket2::SockRef::from(&*target.socket);
        Self::send_packet_on(&sock, target.token, bytes)
    }

    fn send_packet_on(sock: &socket2::SockRef<'_>, token: u64, bytes: &[u8]) -> bool {
        let total = UDP_HEADER_LEN + bytes.len();
        if total <= 128 {
            let mut pkt = [0u8; 128];
            let len = encode_udp_packet_into_slice(UdpPacketKind::Input, 0, token, bytes, &mut pkt);
            sock.send(&pkt[..len]).is_ok()
        } else {
            let pkt = encode_udp_packet(UdpPacketKind::Input, 0, token, bytes);
            sock.send(&pkt).is_ok()
        }
    }
}

pub(crate) enum DirectUdpDispatch {
    Sent,
    PreSequenced { token: u64, payload: Vec<u8> },
    Fallback,
}

impl DirectUdpSlot {
    pub(crate) fn dispatch_input(&self, bytes: &[u8]) -> DirectUdpDispatch {
        let Ok(guard) = self.target.read() else {
            return DirectUdpDispatch::Fallback;
        };
        let Some(target) = guard.as_ref() else {
            return DirectUdpDispatch::Fallback;
        };
        let sock = socket2::SockRef::from(&*target.socket);
        if uses_direct_udp_input(bytes, target.sequenced_wheel_input) {
            let total = UDP_HEADER_LEN + bytes.len();
            let ok = if total <= 128 {
                let mut pkt = [0u8; 128];
                let len = encode_udp_packet_into_slice(
                    UdpPacketKind::Input,
                    0,
                    target.token,
                    bytes,
                    &mut pkt,
                );
                sock.send(&pkt[..len]).is_ok()
            } else {
                let pkt = encode_udp_packet(UdpPacketKind::Input, 0, target.token, bytes);
                sock.send(&pkt).is_ok()
            };
            return if ok {
                DirectUdpDispatch::Sent
            } else {
                DirectUdpDispatch::Fallback
            };
        }
        if !target.sequenced_input
            || !is_sequenced_critical_input(bytes, target.sequenced_wheel_input)
        {
            return DirectUdpDispatch::Fallback;
        }
        let seq = target
            .critical_input_sequence
            .fetch_add(1, Ordering::Relaxed);
        let seq_len = 5 + bytes.len();
        let total = UDP_HEADER_LEN + seq_len;
        let payload = if total <= 128 {
            // Encode UDP header + sequenced prefix + payload directly onto the stack and
            // fire the UDP head-start BEFORE allocating the Vec<u8> for the reliable backup.
            let mut pkt = [0u8; 128];
            pkt[0] = (UDP_PROTO_VERSION << 6) | (UdpPacketKind::Input as u8 & 0x3F);
            pkt[1] = 0;
            pkt[2..10].copy_from_slice(&target.token.to_le_bytes());
            pkt[10] = 20;
            pkt[11..15].copy_from_slice(&seq.to_le_bytes());
            pkt[15..total].copy_from_slice(bytes);
            let _ = sock.send(&pkt[..total]);
            pkt[UDP_HEADER_LEN..total].to_vec()
        } else {
            let mut sequenced = Vec::with_capacity(seq_len);
            sequenced.push(20);
            sequenced.extend_from_slice(&seq.to_le_bytes());
            sequenced.extend_from_slice(bytes);
            let pkt = encode_udp_packet(UdpPacketKind::Input, 0, target.token, &sequenced);
            let _ = sock.send(&pkt);
            sequenced
        };
        DirectUdpDispatch::PreSequenced {
            token: target.token,
            payload,
        }
    }
}

#[derive(Clone)]
pub struct SessionHandle {
    pub session_id: u64,
    pub commands: Sender<Command>,
    pub wants: Arc<AtomicBool>,
    pub(crate) direct_udp: DirectUdpSlot,
}

impl SessionHandle {
    pub fn send_input(&self, b: Vec<u8>) {
        if self.commands.is_closed() {
            return;
        }
        match self.direct_udp.dispatch_input(&b) {
            DirectUdpDispatch::Sent => {}
            DirectUdpDispatch::PreSequenced { token, payload } => {
                if let Err(async_channel::TrySendError::Full(Command::PreSequencedInput {
                    payload,
                    ..
                })) = self
                    .commands
                    .try_send(Command::PreSequencedInput { token, payload })
                {
                    // Reliable backup channel is saturated; fire a redundant UDP
                    // copy of the same sequence (host deduplicates by sequence).
                    let _ = self.direct_udp.try_send_raw_udp(&payload);
                }
            }
            DirectUdpDispatch::Fallback => {
                let _ = self.commands.try_send(Command::Input(b));
            }
        }
    }
    pub fn send_input_slice(&self, b: &[u8]) {
        if self.commands.is_closed() {
            return;
        }
        match self.direct_udp.dispatch_input(b) {
            DirectUdpDispatch::Sent => {}
            DirectUdpDispatch::PreSequenced { token, payload } => {
                if let Err(async_channel::TrySendError::Full(Command::PreSequencedInput {
                    payload,
                    ..
                })) = self
                    .commands
                    .try_send(Command::PreSequencedInput { token, payload })
                {
                    // Reliable backup channel is saturated; fire a redundant UDP
                    // copy of the same sequence (host deduplicates by sequence).
                    let _ = self.direct_udp.try_send_raw_udp(&payload);
                }
            }
            DirectUdpDispatch::Fallback => {
                let _ = self.commands.try_send(Command::Input(b.to_vec()));
            }
        }
    }
    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    pub(crate) fn try_send_relative_direct_udp(&self, dx: i16, dy: i16) -> bool {
        self.direct_udp.try_send_relative(dx, dy)
    }
    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    pub(crate) fn direct_udp_slot(&self) -> DirectUdpSlot {
        self.direct_udp.clone()
    }
    pub fn send_control(&self, s: String) {
        let _ = self.commands.try_send(Command::ControlJson(s));
    }
    pub fn send_clipboard(&self, s: String) {
        let _ = self.commands.try_send(Command::ClipboardText(s));
    }
    pub fn send_audio_output(&self, s: String) {
        self.choose_audio_output(Some(s));
    }
    pub fn choose_audio_output(&self, id: Option<String>) {
        let _ = self.commands.try_send(Command::AudioOutput(id));
    }
    pub fn send_recording(&self, enabled: Option<bool>) {
        let _ = self.commands.try_send(Command::Recording(enabled));
    }
    pub fn disconnect(&self) {
        self.wants.store(false, Ordering::SeqCst);
        self.direct_udp.clear();
        let _ = self.commands.try_send(Command::Input(vec![7]));
        let _ = self.commands.try_send(Command::Disconnect);
    }
}

pub async fn run(
    endpoint: Endpoint,
    events: Sender<AppEvent>,
    settings: HostSettings,
) -> SessionHandle {
    static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
    let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    let events = SessionEvents {
        session_id,
        sender: events,
    };
    let (tx, rx) = async_channel::bounded(1024);
    let wants = Arc::new(AtomicBool::new(true));
    let direct_udp = DirectUdpSlot::default();
    let h = SessionHandle {
        session_id,
        commands: tx,
        wants: wants.clone(),
        direct_udp: direct_udp.clone(),
    };
    let out = h.clone();
    tokio::spawn(async move {
        connect_loop_with_direct_udp(endpoint, events, settings, rx, wants, direct_udp).await;
    });
    out
}

#[derive(Default)]
struct ResumeState {
    token: Option<String>,
    host: Option<HostInfo>,
    gamepad_sequence: Arc<AtomicU8>,
    critical_input_sequence: Arc<std::sync::atomic::AtomicU32>,
}

const UDP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

// Cold capability discovery can try AV1, HEVC, then H.264. Each codec can
// enumerate several hardware MFTs with a two-second startup budget per candidate,
// in addition to activation/destruction and waiting for the shared probe worker.
// A five-second network-silence budget is therefore not a capability budget.
// Native drivers have no total completion bound. One minute is an operational
// failure deadline, not a guarantee that every valid driver finishes in time.
const SIGNALING_STAGE_TIMEOUT: Duration = Duration::from_secs(60);

async fn signaling_stage<T>(
    stage: &'static str,
    timeout_duration: Duration,
    future: impl std::future::Future<Output = T>,
) -> Result<T> {
    tokio::time::timeout(timeout_duration, future)
        .await
        .map_err(|_| anyhow!("Timed out waiting for {stage}"))
}

#[cfg(test)]
async fn connect_loop(
    endpoint: Endpoint,
    events: SessionEvents,
    settings: HostSettings,
    commands: Receiver<Command>,
    wants: Arc<AtomicBool>,
) {
    connect_loop_with_direct_udp(
        endpoint,
        events,
        settings,
        commands,
        wants,
        DirectUdpSlot::default(),
    )
    .await;
}

async fn connect_loop_with_direct_udp(
    endpoint: Endpoint,
    events: SessionEvents,
    settings: HostSettings,
    commands: Receiver<Command>,
    wants: Arc<AtomicBool>,
    direct_udp: DirectUdpSlot,
) {
    #[cfg(target_os = "macos")]
    crate::decoder::spawn_decoder_prewarm();
    // Owned by this session, so reconnects retain failures and switching hosts resets them.
    let mut failed_codecs = FailedCodecs::default();
    let mut resume = ResumeState::default();
    let mut attempt = 0u32;
    let mut generation = 0u64;
    while wants.load(Ordering::SeqCst) {
        attempt += 1;
        generation += 1;
        let mut gamepad_task = SessionTask(None);
        let result = {
            let connection = connect_once_with_direct_udp(
                &endpoint,
                &events,
                &settings,
                &commands,
                &direct_udp,
                &mut gamepad_task,
                &mut failed_codecs,
                &mut resume,
                generation,
                SIGNALING_STAGE_TIMEOUT,
                UDP_HANDSHAKE_TIMEOUT,
            );
            tokio::pin!(connection);
            loop {
                tokio::select! {
                    result = &mut connection => break Some(result),
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {
                        if !wants.load(Ordering::SeqCst) {
                            break None;
                        }
                    }
                }
            }
        };
        // Also join after cancellation of connect_once during a blocked write.
        gamepad_task.stop().await;
        match result {
            Some(Ok(reason)) => {
                let _ = events
                    .send(Event::Closed {
                        generation,
                        reason,
                        reconnecting: false,
                    })
                    .await;
                break;
            }
            Some(Err(e)) => {
                if !wants.load(Ordering::SeqCst) {
                    break;
                }
                let text = format!("{e:#}");
                let fatal = text.contains("No supported video codecs remain")
                    || text.contains("replaced")
                    || text.contains("Another viewer")
                    || text.contains("Authentication")
                    || !wants.load(Ordering::SeqCst);
                let _ = events
                    .send(Event::Closed {
                        generation,
                        reason: text,
                        reconnecting: !fatal,
                    })
                    .await;
                if fatal {
                    break;
                }
                // Stay cancellable during reconnect backoff: one long sleep
                // would ignore Disconnect for up to 30 seconds.
                let mut remaining = reconnect_delay(attempt);
                while wants.load(Ordering::SeqCst) && !remaining.is_zero() {
                    let slice = remaining.min(Duration::from_millis(100));
                    tokio::time::sleep(slice).await;
                    remaining = remaining.saturating_sub(slice);
                }
            }
            None => break,
        }
    }
}

fn reconnect_delay(attempt: u32) -> Duration {
    if attempt == 1 {
        // A transient control drop should be retried while the agent's UDP
        // session is still healthy enough to resume. Later attempts keep the
        // existing conservative backoff for unreachable hosts.
        Duration::from_millis(100)
    } else {
        Duration::from_secs((attempt * 3).min(30).into())
    }
}

const AUDIO_STARTUP_BUFFER_PACKETS: usize = 8;
type StartupAudioPacket = (u32, u32, Vec<u8>, Instant);

fn buffer_startup_audio_packet(
    pending: &mut VecDeque<StartupAudioPacket>,
    sequence: u32,
    timestamp: u32,
    opus: &[u8],
    arrived: Instant,
) {
    pending.push_back((sequence, timestamp, opus.to_vec(), arrived));
    while pending.len() > AUDIO_STARTUP_BUFFER_PACKETS {
        pending.pop_front();
    }
}

fn poll_audio_startup(
    startup: &mut Option<AudioStartup<AudioPlayer>>,
    player: &mut Option<AudioPlayer>,
    pending: &mut VecDeque<StartupAudioPacket>,
    enabled: bool,
) {
    if player.is_some() {
        return;
    }
    let Some(started) = startup.as_mut().and_then(AudioStartup::poll) else {
        return;
    };
    *startup = None;
    if let Some(mut started_player) = started {
        started_player.set_enabled(enabled);
        for (sequence, timestamp, opus, arrived) in pending.drain(..) {
            started_player.push_packet(sequence, timestamp, &opus, arrived);
        }
        *player = Some(started_player);
    } else {
        pending.clear();
    }
}

fn codec_id(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "h264",
        Codec::Hevc => "hevc",
        Codec::Av1 => "av1",
        #[cfg(windows)]
        Codec::Av2 => "av2",
    }
}

fn codec_from_str(name: &str) -> Option<Codec> {
    #[cfg(windows)]
    if name == "av2" {
        return Some(Codec::Av2);
    }
    if name.eq_ignore_ascii_case("av1") {
        return Some(Codec::Av1);
    }
    if name.eq_ignore_ascii_case("hevc") || name.eq_ignore_ascii_case("h265") {
        Some(Codec::Hevc)
    } else if name.eq_ignore_ascii_case("h264") {
        Some(Codec::H264)
    } else {
        None
    }
}

#[derive(Default)]
struct FailedCodecs {
    codecs: Vec<Codec>,
}

impl FailedCodecs {
    fn record(&mut self, codec: Codec) {
        if !self.codecs.contains(&codec) {
            self.codecs.push(codec);
        }
    }

    fn available(&self, host_codecs: &[String]) -> Vec<String> {
        host_codecs
            .iter()
            .filter(|name| codec_from_str(name).is_some_and(|codec| !self.codecs.contains(&codec)))
            .cloned()
            .collect()
    }
}

fn requested_codecs(host: &[String], offered: &[&'static str]) -> Vec<&'static str> {
    offered
        .iter()
        .copied()
        .filter(|id| host.iter().any(|name| name.eq_ignore_ascii_case(id)))
        .collect()
}

fn local_codec_names() -> Vec<String> {
    let mut codecs = Vec::new();
    if Codec::Av1.hardware() {
        codecs.push("av1".to_owned());
    }
    if Codec::Hevc.hardware() {
        codecs.push("hevc".to_owned());
    }
    codecs.push("h264".to_owned());
    codecs
}

fn offered_codecs(preference: Option<&str>, failed: &FailedCodecs) -> Vec<&'static str> {
    let names = local_codec_names();
    #[cfg(windows)]
    let names = {
        let mut names = names;
        if preference == Some("av2") && crate::decoder::av2_installed() {
            names.push("av2".into());
        }
        names
    };
    let available = failed.available(&names);
    requested_codec_order(&available, Codec::negotiate(&available, preference))
}

struct ConnectTrace {
    enabled: bool,
    session_id: u64,
    started: Instant,
}

// A stalled stderr reader must never hold up video, input or link feedback.
// Share a single bounded queue across reconnects and drop excess diagnostics.
fn stream_stats_log() -> Option<&'static std::sync::mpsc::SyncSender<String>> {
    use std::io::Write;
    use std::sync::mpsc::{SyncSender, sync_channel};

    static LOG: OnceLock<Option<SyncSender<String>>> = OnceLock::new();
    LOG.get_or_init(|| {
        if std::env::var("NANOCTL_STREAM_STATS").as_deref() != Ok("1") {
            return None;
        }
        let (tx, rx) = sync_channel::<String>(16);
        std::thread::Builder::new()
            .name("stream-stats".into())
            .spawn(move || {
                for line in rx {
                    if writeln!(std::io::stderr(), "{line}").is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(tx)
    })
    .as_ref()
}

impl ConnectTrace {
    fn new(session_id: u64) -> Self {
        Self {
            enabled: std::env::var("NANOCTL_CONNECT_TRACE")
                .ok()
                .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes")),
            session_id,
            started: Instant::now(),
        }
    }

    fn mark(&self, stage: &'static str) {
        if self.enabled {
            eprintln!(
                "{}",
                serde_json::json!({
                    "type": "connect-stage",
                    "sessionId": self.session_id,
                    "stage": stage,
                    "elapsedMs": self.started.elapsed().as_secs_f64() * 1000.0,
                })
            );
        }
    }
}

fn requested_codec_order(available: &[String], primary: Codec) -> Vec<&'static str> {
    let fallback_order = [Codec::Av1, Codec::Hevc, Codec::H264];
    let mut out = Vec::new();
    for codec in std::iter::once(primary).chain(fallback_order) {
        let id = codec_id(codec);
        if !out.contains(&id)
            && available
                .iter()
                .any(|name| codec_from_str(name) == Some(codec))
        {
            out.push(id);
        }
    }
    out
}

fn is_udp_input_kind(kind: u8) -> bool {
    matches!(kind, 1 | 4 | 11 | 12 | 14 | 17)
}

fn uses_direct_udp_input(bytes: &[u8], sequenced_wheel_input: bool) -> bool {
    bytes.first().is_some_and(|&kind| is_udp_input_kind(kind))
        && !(sequenced_wheel_input && is_at_current_wheel(bytes))
}

fn is_at_current_wheel(bytes: &[u8]) -> bool {
    if bytes.len() < 6 || bytes[0] != 4 {
        return false;
    }
    let x_len = usize::from(bytes[5] & 0x0f);
    let y_len = usize::from(bytes[5] >> 4);
    let payload_len = 6 + x_len + y_len;
    bytes.len() == payload_len + 1 && bytes[payload_len] == 0x40
}

fn is_repeat_key_input(bytes: &[u8]) -> bool {
    matches!(bytes.first().copied(), Some(5 | 13))
        && bytes.get(1).is_some_and(|flags| flags & 2 != 0)
}

fn is_sequenced_critical_input(bytes: &[u8], sequenced_wheel_input: bool) -> bool {
    (matches!(bytes.first().copied(), Some(3 | 5 | 7 | 13))
        || (sequenced_wheel_input && is_at_current_wheel(bytes)))
        && !is_repeat_key_input(bytes)
}

/// Hosts reject WebSocket messages and clipboard text of this size or more.
const HOST_MESSAGE_LIMIT: usize = 64 * 1024;

/// How long a disconnect waits for the host to confirm an unread paste.
const PASTE_CLOSE_TIMEOUT: Duration = Duration::from_millis(150);
const GAMEPAD_REPEAT_RETRY: Duration = Duration::from_millis(5);
const GAMEPAD_FINAL_RETRY: Duration = Duration::from_millis(16);
const GAMEPAD_ACTIVE_REFRESH: Duration = Duration::from_millis(50);
const GAMEPAD_FULL_REFRESH: Duration = Duration::from_secs(2);

struct GamepadRecoverySchedule {
    next_full: Instant,
    next_state: Instant,
    final_retry: Option<Instant>,
}

impl GamepadRecoverySchedule {
    fn new(now: Instant) -> Self {
        Self {
            next_full: now,
            next_state: now,
            final_retry: None,
        }
    }

    fn next_deadline(&self) -> Instant {
        self.next_state.min(self.next_full)
    }

    fn record_sparse_sent(&mut self, now: Instant, changed: bool) {
        if changed {
            self.next_state = now + GAMEPAD_REPEAT_RETRY;
            self.final_retry = Some(now + GAMEPAD_FINAL_RETRY);
        } else {
            // Keep the previous 16 ms retry for outages that outlast the fast copy.
            self.next_state = self
                .final_retry
                .take()
                .filter(|at| *at > now)
                .unwrap_or(now + GAMEPAD_ACTIVE_REFRESH);
        }
    }

    /// A paste is in the way of the full report. Try again soon.
    fn defer_full(&mut self, now: Instant) {
        self.next_full = now + GAMEPAD_ACTIVE_REFRESH;
        self.next_state = self.next_state.max(now + GAMEPAD_REPEAT_RETRY);
    }

    fn record_full_sent(&mut self, now: Instant) {
        self.next_full = now + GAMEPAD_FULL_REFRESH;
        self.next_state = now + GAMEPAD_ACTIVE_REFRESH;
        self.final_retry = None;
    }
}

fn send_critical_input_retry_wave(
    retries: &mut VecDeque<(Vec<u8>, u8)>,
    mut send: impl FnMut(&[u8]),
) {
    for _ in 0..retries.len() {
        let Some((pkt, remaining)) = retries.pop_front() else {
            break;
        };
        send(&pkt);
        if remaining > 1 {
            retries.push_back((pkt, remaining - 1));
        }
    }
}

fn should_request_startup_keyframe(hello_ack_flags: u8, resumed: bool) -> bool {
    resumed || hello_ack_flags & UDP_CAP_CONNECTED_KEYFRAME == 0
}

// Decoder submission can succeed without producing a frame. Only output callbacks
// advance this clock. Packet activity, including Pong, cannot extend the deadline.
#[derive(Default)]
struct DecoderOutput {
    last_frame: Option<Instant>,
    frames: usize,
    fault: bool,
    last_error: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum RecoveryAction {
    Continue,
    Keyframe,
    Reconnect,
}

struct VideoRecovery {
    last_frame: Instant,
    // Pace decoder recovery work separately from the shared wire-request gate.
    // A suppressed attempt never consumes a request from that gate.
    last_attempt: Option<Instant>,
    fault: bool,
    decoded_frame: bool,
}

impl VideoRecovery {
    // A playback failure policy, not a bound on RTT or native startup work.
    // Require a decoder fault after proven output. Ordinary media silence and
    // first-frame startup retain their existing eight-second allowance.
    const EXHAUSTED_GRACE: Duration = Duration::from_millis(2_500);

    fn new(now: Instant) -> Self {
        Self {
            last_frame: now,
            last_attempt: None,
            fault: false,
            decoded_frame: false,
        }
    }

    fn observe(&mut self, output: &mut DecoderOutput) {
        if let Some(at) = output.last_frame {
            if at > self.last_frame {
                self.last_frame = at;
                self.last_attempt = None;
                self.fault = false;
                self.decoded_frame = true;
            }
        }
        self.fault |= std::mem::take(&mut output.fault);
    }

    fn reconnect_error(
        &self,
        codec: Codec,
        failed: &mut FailedCodecs,
        last_error: Option<&str>,
    ) -> anyhow::Error {
        if self.fault {
            failed.record(codec);
            anyhow!(
                "{} decoder recovery failed: {}",
                codec_id(codec),
                last_error.unwrap_or("No decoded output after recovery")
            )
        } else {
            anyhow!("Video recovery timed out")
        }
    }

    fn maintain(
        &mut self,
        video: &mut VideoReassembler,
        output: &mut DecoderOutput,
        now: Instant,
    ) -> (RecoveryAction, VideoActions) {
        let last_frame = self.last_frame;
        self.observe(output);
        if self.last_frame > last_frame {
            video.recovery_requests = 0;
            video.last_recovery_request = None;
        }
        let decision = self.poll(now, video);
        let mut actions = match decision {
            RecoveryAction::Reconnect => return (decision, VideoActions::new()),
            RecoveryAction::Keyframe => video.on_decoder_fault(now),
            RecoveryAction::Continue => VideoActions::new(),
        };
        actions.extend(video.poll(now));
        (decision, actions)
    }

    fn poll(&mut self, now: Instant, video: &VideoReassembler) -> RecoveryAction {
        let silent = now.saturating_duration_since(self.last_frame);
        let exhausted = self.decoded_frame
            && self.fault
            && video.recovery_requests >= VideoReassembler::MAX_RECOVERY_REQUESTS
            && video
                .last_recovery_request
                .is_some_and(|at| now.saturating_duration_since(at) >= Self::EXHAUSTED_GRACE);
        if silent >= Duration::from_secs(8) || exhausted {
            return RecoveryAction::Reconnect;
        }
        if (self.fault || silent >= Duration::from_secs(2))
            && video.recovery_requests < VideoReassembler::MAX_RECOVERY_REQUESTS
            && self
                .last_attempt
                .is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_secs(1))
        {
            self.last_attempt = Some(now);
            return RecoveryAction::Keyframe;
        }
        RecoveryAction::Continue
    }
}

fn record_decoder_fault(
    output: &std::sync::Mutex<DecoderOutput>,
    events: &SessionEvents,
    error: String,
) {
    let mut output = output.lock().unwrap();
    output.fault = true;
    if output.last_error.as_ref() != Some(&error) {
        let _ = events.try_send(Event::Log(error.clone()));
    }
    output.last_error = Some(error);
}

// Abort on cancellation as well as normal teardown. Dropping a Tokio handle
// alone detaches the task and would leave the controller outputs active.
struct SessionTask(Option<tokio::task::JoinHandle<()>>);

impl SessionTask {
    async fn stop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl Drop for SessionTask {
    fn drop(&mut self) {
        if let Some(handle) = &self.0 {
            handle.abort();
        }
    }
}

// HelloAck carries no echoed timestamp. After any retransmission its origin
// is ambiguous, so Karn's rule applies to this startup sample as well.
#[derive(Default)]
struct HelloRttSample {
    first_sent: Option<Instant>,
    retransmitted: bool,
}

impl HelloRttSample {
    fn sent(&mut self, now: Instant) {
        if self.first_sent.is_some() {
            self.retransmitted = true;
        } else {
            self.first_sent = Some(now);
        }
    }

    fn ack(&self, now: Instant) -> Option<Duration> {
        if self.retransmitted {
            None
        } else {
            self.first_sent
                .map(|sent| now.saturating_duration_since(sent))
        }
    }
}

async fn send_udp_hello(socket: &UdpSocket, packet: &[u8], sample: &mut HelloRttSample) {
    let sent_at = Instant::now();
    if socket.send(packet).await.is_ok() {
        sample.sent(sent_at);
    }
}

struct RttTracker {
    origin: Instant,
    latest_sent_ms: Option<u64>,
    latest_received_at: Option<Instant>,
    rtt_ms: Option<u64>,
}

impl RttTracker {
    fn new(origin: Instant) -> Self {
        Self {
            origin,
            latest_sent_ms: None,
            latest_received_at: None,
            rtt_ms: None,
        }
    }

    fn seed(&mut self, sample: Duration, now: Instant) {
        self.latest_received_at = Some(now);
        self.rtt_ms = Some(sample.as_millis().max(1) as u64);
    }

    fn timestamp_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.origin).as_millis() as u64
    }

    fn record_pong(&mut self, sent_ms: u64, now: Instant) -> Option<u64> {
        let arrived_ms = self.timestamp_ms(now);
        let delta = arrived_ms.checked_sub(sent_ms)?;
        if delta >= 10_000 {
            return None;
        }
        if self.latest_sent_ms.is_some_and(|prev| sent_ms <= prev) {
            return None;
        }
        self.latest_sent_ms = Some(sent_ms);
        self.latest_received_at = Some(now);
        self.rtt_ms = Some(delta);
        Some(delta)
    }

    fn current_ms(&self, now: Instant) -> Option<u64> {
        let received_at = self.latest_received_at?;
        if now.saturating_duration_since(received_at) > Duration::from_secs(2) {
            return None;
        }
        self.rtt_ms
    }

    fn wire_rtt_ms(&self, now: Instant) -> Option<u16> {
        self.current_ms(now)
            .map(|ms| ms.clamp(1, u16::MAX as u64) as u16)
    }
}

type RustlsConfigCache = Option<(Instant, Arc<rustls::ClientConfig>)>;

fn load_rustls_client_config() -> Result<Arc<rustls::ClientConfig>> {
    let rustls_native_certs::CertificateResult { certs, errors, .. } =
        rustls_native_certs::load_native_certs();
    if certs.is_empty() {
        return Err(anyhow!(
            "no native root CA certificates found (errors: {errors:?})"
        ));
    }
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(certs);
    Ok(Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

fn rustls_client_config() -> Result<Arc<rustls::ClientConfig>> {
    // Loading native roots touches the operating-system trust store and can cost
    // milliseconds. Reuse the immutable parsed store for reconnects, but expire it
    // so trust-store changes are picked up without restarting the app.
    const TLS_ROOT_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
    static CONFIG: OnceLock<std::sync::Mutex<RustlsConfigCache>> = OnceLock::new();
    let cache = CONFIG.get_or_init(|| std::sync::Mutex::new(None));
    if let Some((loaded_at, config)) = cache.lock().unwrap().as_ref()
        && loaded_at.elapsed() < TLS_ROOT_CACHE_TTL
    {
        return Ok(config.clone());
    }
    let config = load_rustls_client_config()?;
    *cache.lock().unwrap() = Some((Instant::now(), config.clone()));
    Ok(config)
}

fn udp_hello_tick_due(tick: u32) -> bool {
    // Three attempts in the first 20 ms bound the cost of losing the initial
    // Hello/HelloAck exchange to two extra datagrams, then fall back to the
    // ordinary 50 ms cadence while ticking at 10 ms.
    tick < 3 || (tick - 3) % 5 == 4
}

const UDP_RECV_BUF_TIERS: [usize; 4] = [4 * 1024 * 1024, 2 * 1024 * 1024, 1024 * 1024, 512 * 1024];
/// DSCP EF (46 << 2 = 0xB8): Expedited Forwarding / WMM AC_VO so viewer->host
/// 1000Hz pointer, keyboard, and gamepad datagrams skip Wi-Fi Best Effort queues.
#[cfg(not(target_os = "windows"))]
const UDP_INPUT_DSCP_EF_TOS: u32 = 0xB8;

fn tune_udp_socket(socket: &socket2::Socket, ipv4: bool) {
    for size in UDP_RECV_BUF_TIERS {
        if socket.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if ipv4 {
            let _ = socket.set_tos_v4(UDP_INPUT_DSCP_EF_TOS);
        } else {
            let _ = socket.set_tclass_v6(UDP_INPUT_DSCP_EF_TOS);
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // Apple sys/socket.h: SO_NET_SERVICE_TYPE (0x1116) = NET_SERVICE_TYPE_VO (4)
        // routes outbound UDP input datagrams into the WMM AC_VO hardware TX queue.
        const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
        const NET_SERVICE_TYPE_VO: libc::c_int = 4;
        let service_type = NET_SERVICE_TYPE_VO;
        unsafe {
            let _ = libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                SO_NET_SERVICE_TYPE,
                (&raw const service_type).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
    #[cfg(target_os = "windows")]
    let _ = ipv4;
}

async fn bind_udp_for_target(target: SocketAddr) -> Result<UdpSocket> {
    let local: SocketAddr = match target.ip() {
        IpAddr::V4(ip) if ip.is_loopback() => (Ipv4Addr::LOCALHOST, 0).into(),
        IpAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        IpAddr::V6(ip) if ip.is_loopback() => (Ipv6Addr::LOCALHOST, 0).into(),
        IpAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let domain = if local.is_ipv4() {
        socket2::Domain::IPV4
    } else {
        socket2::Domain::IPV6
    };
    let socket = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))
        .context("Failed to create local UDP socket")?;
    socket
        .set_nonblocking(true)
        .context("Failed to configure nonblocking UDP socket")?;
    tune_udp_socket(&socket, local.is_ipv4());
    socket
        .bind(&local.into())
        .context("Failed to bind local UDP socket")?;
    let std_socket: std::net::UdpSocket = socket.into();
    let socket = UdpSocket::from_std(std_socket).context("Failed to register UDP socket")?;
    socket
        .connect(target)
        .await
        .context("Failed to connect UDP socket to host")?;
    Ok(socket)
}

/// DSCP AF41 (0x22 << 2 = 0x88) for reliable control WebSocket TCP frames
/// (sequenced key/click backups, text, gamepad feedback).
#[cfg(not(target_os = "windows"))]
const CONTROL_TCP_DSCP_AF41_TOS: u32 = 0x88;

fn tune_control_tcp_socket(stream: &TcpStream) {
    stream.set_nodelay(true).ok();
    #[cfg(not(target_os = "windows"))]
    {
        let sock = socket2::SockRef::from(stream);
        if let Ok(local) = stream.local_addr() {
            if local.is_ipv4() {
                let _ = sock.set_tos_v4(CONTROL_TCP_DSCP_AF41_TOS);
            } else {
                let _ = sock.set_tclass_v6(CONTROL_TCP_DSCP_AF41_TOS);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // Apple sys/socket.h: SO_NET_SERVICE_TYPE (0x1116) = NET_SERVICE_TYPE_RD (8)
        // matches iOS URLRequest.networkServiceType = .responsiveData so reliable
        // WebSocket key/click backups & rumble feedback avoid Best-Effort Wi-Fi queues.
        const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
        const NET_SERVICE_TYPE_RD: libc::c_int = 8;
        let service_type = NET_SERVICE_TYPE_RD;
        unsafe {
            let _ = libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                SO_NET_SERVICE_TYPE,
                (&raw const service_type).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
}

async fn connect_websocket<R: IntoClientRequest + Unpin>(
    request: R,
    scheme: &str,
    host: &str,
    port: u16,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>> {
    // Preparing rustls roots is independent of TCP setup. Overlap it on first use,
    // then reuse the immutable parsed trust store for later connects/reconnects.
    let tls_config = (scheme == "wss").then(|| tokio::task::spawn_blocking(rustls_client_config));
    let socket = connect_tcp_fastest(host, port)
        .await
        .context("Could not reach the host")?;
    tune_control_tcp_socket(&socket);
    let connector = if let Some(config) = tls_config {
        Connector::Rustls(
            config
                .await
                .context("TLS root preparation task failed")?
                .context("Could not load native TLS roots")?,
        )
    } else {
        Connector::Plain
    };
    let (ws, _) = client_async_tls_with_config(request, socket, None, Some(connector))
        .await
        .context("Could not establish the host WebSocket")?;
    Ok(ws)
}

// Authentication runs before the upgrade and can spend five seconds in a
// Tailscale identity lookup. Reserve another ten seconds for DNS/TCP/TLS,
// handler scheduling, and the upgrade. This is a failure policy, not a measured
// upper bound on successful host authentication.
const SIGNALING_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

async fn connect_signaling_websocket<R: IntoClientRequest + Unpin>(
    request: R,
    scheme: &str,
    host: &str,
    port: u16,
    timeout_duration: Duration,
) -> Result<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>> {
    // Drop the whole connection future on timeout or caller cancellation.
    let connect = connect_websocket(request, scheme, host, port);
    let result = tokio::time::timeout(timeout_duration, connect).await;
    let result = result.map_err(|_| anyhow!("Timed out connecting to the host"))?;
    let ws = result?;
    Ok(ws)
}

async fn connect_tcp_addresses(addrs: Vec<SocketAddr>) -> Result<TcpStream> {
    if addrs.is_empty() {
        return Err(anyhow!("host resolved to no addresses"));
    }
    if let [addr] = addrs.as_slice() {
        return TcpStream::connect(*addr).await.map_err(Into::into);
    }

    let mut attempts = futures_util::stream::FuturesUnordered::new();
    for addr in addrs {
        attempts.push(async move { (addr, TcpStream::connect(addr).await) });
    }
    let mut errors = Vec::new();
    while let Some((addr, result)) = attempts.next().await {
        match result {
            Ok(socket) => return Ok(socket),
            Err(error) => errors.push(format!("{addr}: {error}")),
        }
    }
    Err(anyhow!(errors.join("; ")))
}

async fn connect_tcp_fastest(host: &str, port: u16) -> Result<TcpStream> {
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("Could not resolve host {host:?}"))?
        .collect();
    connect_tcp_addresses(addrs).await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn connect_once(
    endpoint: &Endpoint,
    events: &SessionEvents,
    settings: &HostSettings,
    commands: &Receiver<Command>,
    gamepad_task: &mut SessionTask,
    failed_codecs: &mut FailedCodecs,
    resume: &mut ResumeState,
    generation: u64,
    signaling_timeout: Duration,
    udp_handshake_timeout: Duration,
) -> Result<String> {
    connect_once_with_direct_udp(
        endpoint,
        events,
        settings,
        commands,
        &DirectUdpSlot::default(),
        gamepad_task,
        failed_codecs,
        resume,
        generation,
        signaling_timeout,
        udp_handshake_timeout,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn connect_once_with_direct_udp(
    endpoint: &Endpoint,
    events: &SessionEvents,
    settings: &HostSettings,
    commands: &Receiver<Command>,
    direct_udp: &DirectUdpSlot,
    gamepad_task: &mut SessionTask,
    failed_codecs: &mut FailedCodecs,
    resume: &mut ResumeState,
    generation: u64,
    signaling_timeout: Duration,
    udp_handshake_timeout: Duration,
) -> Result<String> {
    let trace = Arc::new(ConnectTrace::new(events.session_id));
    trace.mark("connect_start");
    let _ = events.send(Event::Progress("Signaling")).await;
    let offered = offered_codecs(settings.codec.as_deref(), failed_codecs);
    if offered.is_empty() {
        return Err(anyhow!("No supported video codecs remain"));
    }
    let mut socket_url = endpoint.socket.clone();
    {
        let mut query = socket_url.query_pairs_mut();
        query.append_pair("udp", "1");
        query.append_pair("cursor", "1");
        query.append_pair("codecs", &offered.join(","));
        // Auto can offer AV1 first too. Only an explicit choice permits CPU encoding.
        if settings.codec.as_deref() == Some("av1") && offered.first() == Some(&"av1") {
            query.append_pair("softwareAv1", "1");
        }
        query.append_pair("audio", "1");
        if let Some(max_fps) = settings.max_fps {
            query.append_pair("maxFps", &max_fps.to_string());
        }
        if let Some(max_bitrate_kbps) = settings.max_bitrate_kbps {
            query.append_pair("maxBitrateKbps", &max_bitrate_kbps.to_string());
        }
    }
    // Sequenced input can leave a hole when both copies die with the old
    // control connection. Such a session needs a host release boundary. A
    // fresh session gives older sequenced hosts a new controller and UDP token.
    let attempting_resume = failed_codecs.codecs.is_empty()
        && resume.token.is_some()
        && resume.host.as_ref().is_some_and(|host| {
            host.capabilities.sequencedInput != Some(true)
                || host.capabilities.sequencedInputRecovery == Some(true)
        });
    if attempting_resume {
        socket_url
            .query_pairs_mut()
            .append_pair("resume", resume.token.as_deref().unwrap());
    }
    let mut request = socket_url
        .as_str()
        .into_client_request()
        .context("Invalid WebSocket address")?;
    request.headers_mut().insert(
        "Origin",
        endpoint
            .origin
            .parse()
            .context("Invalid WebSocket origin")?,
    );
    let host = match endpoint
        .socket
        .host()
        .context("WebSocket address has no host")?
    {
        url::Host::Ipv6(address) => address.to_string(),
        host => host.to_string(),
    };
    let port = endpoint
        .socket
        .port_or_known_default()
        .context("WebSocket address has no port")?;
    let ws = connect_signaling_websocket(
        request,
        endpoint.socket.scheme(),
        &host,
        port,
        SIGNALING_CONNECT_TIMEOUT,
    )
    .await?;
    trace.mark("websocket_connected");
    let (mut write, mut read) = ws.split();

    // A resumed control socket already owns a media session. Older agents
    // close it on a second udp-start, so wait for their reply before fallback.
    if !attempting_resume {
        let start_msg =
            encode_udp_start_json(&offered, true, settings.max_fps, settings.max_bitrate_kbps);
        write
            .send(Message::Text(start_msg.into()))
            .await
            .context("Failed to start UDP session")?;
        trace.mark("udp_start_sent");
    }

    let first = signaling_stage("the host hello", signaling_timeout, read.next()).await?;
    let first = match first {
        Some(Ok(Message::Text(t))) => t.to_string(),
        Some(Ok(_)) => return Err(anyhow!("Unexpected host response")),
        Some(Err(e)) => return Err(e.into()),
        None => return Err(anyhow!("Host closed before signaling started")),
    };
    trace.mark("hello_received");
    let first: ServerMessage = serde_json::from_str(&first).context("Invalid host hello")?;
    let (host, immediate_ready, resumed) = match first {
        ServerMessage::Hello {
            sessionId: session_id,
            host,
            udp,
        } => {
            let _ = events
                .send(Event::Timeline(crate::timeline::Session::start(
                    &session_id,
                )))
                .await;
            resume.token = None;
            resume.gamepad_sequence.store(0, Ordering::Relaxed);
            resume.critical_input_sequence.store(0, Ordering::Relaxed);
            resume.host = Some(host.clone());
            let ready = udp.map(|udp| {
                (
                    udp.address,
                    udp.port,
                    udp.token,
                    udp.codec,
                    udp.audio,
                    udp.video_repair.unwrap_or(false),
                )
            });
            (host, ready, false)
        }
        ServerMessage::UdpResumed {
            address,
            port,
            token,
            codec,
            audio,
            mtu: _,
            video_repair,
        } => {
            if !attempting_resume || resume.token.as_deref() != Some(token.as_str()) {
                return Err(anyhow!("Host resumed an unexpected UDP session"));
            }
            let Some(host) = resume.host.clone() else {
                return Err(anyhow!("Host resumed without a prior host description"));
            };
            (
                host,
                Some((
                    address,
                    port,
                    token,
                    codec,
                    audio,
                    video_repair.unwrap_or(false),
                )),
                true,
            )
        }
        _ => return Err(anyhow!("Host did not start the session")),
    };
    let _ = events.send(Event::Host(Box::new(host.clone()))).await;
    if host.capabilities.protocolVersion > 2 {
        return Err(anyhow!("This host requires a newer nanoctl app"));
    }
    if !host.supports_udp() {
        return Err(anyhow!("This host does not support direct UDP transport"));
    }
    let binary_ws_input = host.capabilities.binaryWebSocketInput;
    let sequenced_input = host.capabilities.sequencedInput.unwrap_or(false);
    let sequenced_wheel_input =
        sequenced_input && host.capabilities.sequencedWheelInput.unwrap_or(false);

    // Retain the host intersection as a validation gate. The already-pipelined
    // offer is intentionally broader: the host is the authority on its encode
    // capabilities and ignores codecs it cannot produce.
    let codecs = requested_codecs(&host.capabilities.codecs, &offered);
    if codecs.is_empty() {
        return Err(anyhow!("No supported video codecs remain"));
    }
    if attempting_resume && !resumed && immediate_ready.is_none() {
        let start_msg = encode_udp_start_json(
            &codecs,
            host.audio_available(),
            settings.max_fps,
            settings.max_bitrate_kbps,
        );
        write
            .send(Message::Text(start_msg.into()))
            .await
            .context("Failed to start UDP session")?;
        trace.mark("udp_start_sent");
    }

    let _ = events.send(Event::Progress("Networking")).await;
    let (address, port, token_hex, ready_codec, audio_enabled, video_repair) = match immediate_ready
    {
        Some(ready) => ready,
        None => loop {
            let message =
                signaling_stage("UDP session readiness", signaling_timeout, read.next()).await?;
            match message {
                Some(Ok(Message::Text(t))) => {
                    let server: ServerMessage =
                        serde_json::from_str(&t).context("Invalid signaling message")?;
                    match server {
                        ServerMessage::UdpReady {
                            address,
                            port,
                            token,
                            codec,
                            audio,
                            mtu: _,
                            video_repair,
                        }
                        | ServerMessage::UdpResumed {
                            address,
                            port,
                            token,
                            codec,
                            audio,
                            mtu: _,
                            video_repair,
                        } => {
                            break (
                                address,
                                port,
                                token,
                                codec,
                                audio,
                                video_repair.unwrap_or(false),
                            );
                        }
                        ServerMessage::AudioOutputs {
                            outputs,
                            selectedId,
                        } => {
                            let _ = events.send(Event::AudioOutputs(outputs, selectedId)).await;
                        }
                        ServerMessage::End { reason, by } => return Ok(end_reason(reason, by)),
                        ServerMessage::Hello { .. }
                        | ServerMessage::Route { .. }
                        | ServerMessage::DirectAnswer(_)
                        | ServerMessage::Clipboard { .. }
                        | ServerMessage::ClipboardImage {}
                        | ServerMessage::Cursor { .. }
                        | ServerMessage::Av1Encoder { .. }
                        | ServerMessage::Recording { .. }
                        | ServerMessage::UdpFeedback { .. } => {}
                    }
                }
                Some(Ok(Message::Close(_))) | None => {
                    return Err(anyhow!("Host closed before UDP session was ready"));
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.into()),
            }
        },
    };

    trace.mark("udp_ready_received");
    let codec = codec_from_str(&ready_codec)
        .filter(|codec| codecs.contains(&codec_id(*codec)))
        .ok_or_else(|| anyhow!("Host selected an unrequested codec: {ready_codec}"))?;
    // A failed shader startup can close the stream before the decoder sees
    // a packet. Keep AV2 out of automatic retries until the next manual connect.
    #[cfg(windows)]
    if codec == Codec::Av2 {
        failed_codecs.record(codec);
    }
    let _ = events.send(Event::ActiveCodec(codec_id(codec))).await;
    let notice = match (settings.codec.as_deref(), codec) {
        #[cfg(windows)]
        (Some("av2"), Codec::Av2) => Some("Experimental AV2. CPU decoding is active."),
        (Some("av2"), _) => Some("AV2 unavailable. Using a fallback format."),
        (Some("av1"), Codec::Hevc) => Some("AV1 unavailable. Using HEVC."),
        (Some("av1"), Codec::H264) => Some("AV1 unavailable. Using H.264."),
        _ => None,
    };
    if notice.is_some() {
        let _ = events.send(Event::EncoderNotice(notice)).await;
    }
    let token = parse_udp_token(&token_hex)?;
    let ip: IpAddr = address
        .parse()
        .with_context(|| format!("Invalid UDP address {address:?}"))?;
    let target = SocketAddr::new(ip, port);
    let socket = Arc::new(bind_udp_for_target(target).await?);
    trace.mark("udp_socket_ready");

    if resumed && sequenced_input {
        // Kind 21 releases held input and skips lost pre-resume sequences.
        // It consumes a sequence, so new speculative UDP input cannot pass
        // the release, and late old UDP input stays below the host boundary.
        // Reserve before awaiting: cancellation may leave the write buffered.
        let seq = resume
            .critical_input_sequence
            .fetch_add(1, Ordering::Relaxed);
        let mut marker = vec![21];
        marker.extend_from_slice(&seq.to_le_bytes());
        write
            .send(encode_websocket_control(marker, binary_ws_input))
            .await
            .context("Failed to recover input after control resume")?;
    }

    // Repeat UDP Hello until HelloAck arrives or its startup wait expires. The first few
    // retries are closer together because losing the initial exchange otherwise
    // adds a whole 50 ms cadence before media startup can even begin.
    let hello_pkt = encode_udp_packet(
        UdpPacketKind::Hello,
        UDP_CAP_VIDEO_FEC | UDP_CAP_CONNECTED_KEYFRAME | UDP_CAP_VIDEO_PROGRESS,
        token,
        &[],
    );
    let handshake_start = Instant::now();
    let mut hello_tick = tokio::time::interval(Duration::from_millis(10));
    let mut hello_tick_index = 0_u32;
    let mut recv_buf = vec![0u8; 65_536];
    let mut hello_rtt = HelloRttSample::default();
    let (hello_ack_flags, handshake_rtt) = loop {
        tokio::select! {
            _ = hello_tick.tick() => {
                if handshake_start.elapsed() > udp_handshake_timeout {
                    return Err(anyhow!("UDP handshake timed out"));
                }
                if udp_hello_tick_due(hello_tick_index) {
                    send_udp_hello(&socket, &hello_pkt, &mut hello_rtt).await;
                }
                hello_tick_index = hello_tick_index.wrapping_add(1);
            }
            recv = socket.recv(&mut recv_buf) => {
                if let Ok(len) = recv {
                    if let Some((header, _)) = decode_udp_packet(&recv_buf[..len]) {
                        if header.token == token && header.kind == UdpPacketKind::HelloAck {
                            break (header.flags, hello_rtt.ack(Instant::now()));
                        }
                    }
                }
            }
            ws_msg = read.next() => {
                match ws_msg {
                    Some(Ok(Message::Text(t))) => {
                        if let Ok(server) = serde_json::from_str::<ServerMessage>(&t) {
                            match server {
                                ServerMessage::End { reason, by } => return Ok(end_reason(reason, by)),
                                ServerMessage::Cursor { position, image } => {
                                    let _ = events.send(Event::Cursor(position, image)).await;
                                }
                                ServerMessage::Av1Encoder { software } => {
                                    let _ = events.send(Event::EncoderNotice(software.then_some(
                                        "Software AV1. Host CPU use may increase.",
                                    ))).await;
                                }
                                ServerMessage::AudioOutputs { outputs, selectedId } => {
                                    let _ = events.send(Event::AudioOutputs(outputs, selectedId)).await;
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        return Err(anyhow!("Signaling socket closed during UDP handshake"));
                    }
                    Some(Err(e)) => return Err(e.into()),
                    _ => {}
                }
            }
            cmd = commands.recv() => {
                if matches!(cmd, Ok(Command::Disconnect) | Err(_)) {
                    let _ = write.send(Message::Text(encode_end_json().into())).await;
                    let _ = write.send(Message::Close(None)).await;
                    let _ = write.close().await;
                    return Ok("Disconnected".into());
                }
            }
        }
    };

    trace.mark("udp_hello_ack");
    resume.token = Some(token_hex.clone());
    let _direct_udp_guard = direct_udp.install(DirectUdpTarget {
        socket: socket.clone(),
        token,
        sequenced_input,
        sequenced_wheel_input,
        critical_input_sequence: resume.critical_input_sequence.clone(),
    });

    let _ = events.send(Event::Progress("Media")).await;
    let _ = events.send(Event::InputReady).await;
    trace.mark("input_ready");

    let (frame_tx, frame_rx) = std::sync::mpsc::channel();
    let mut decoder = Decoder::new(codec, frame_tx);
    trace.mark("decoder_created");
    let decoder_output = Arc::new(std::sync::Mutex::new(DecoderOutput::default()));
    let output = decoder_output.clone();
    let ev = events.clone();
    let frame_trace = trace.clone();
    std::thread::spawn(move || {
        while let Ok(x) = frame_rx.recv() {
            match x {
                Ok(f) => {
                    let mut state = output.lock().unwrap();
                    state.last_frame = Some(Instant::now());
                    state.frames += 1;
                    if state.frames == 1 {
                        frame_trace.mark("first_frame_decoded");
                    }
                    state.fault = false;
                    state.last_error = None;
                    drop(state);
                    let _ = ev.try_send(Event::Frame {
                        generation,
                        frame: f,
                    });
                }
                Err(e) => {
                    record_decoder_fault(&output, &ev, e);
                }
            }
        }
    });

    let mut audio_player: Option<AudioPlayer> = None;
    let mut audio_output_enabled = true;
    let mut audio_startup = audio_enabled.then(|| AudioStartup::new(|| AudioPlayer::start().ok()));
    let mut pending_audio_startup = VecDeque::new();
    poll_audio_startup(
        &mut audio_startup,
        &mut audio_player,
        &mut pending_audio_startup,
        audio_output_enabled,
    );

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (feedback_tx, feedback_rx) = async_channel::unbounded();
    // The handshake is done, so one task writes from here on. Nothing else waits
    // for the socket. Dropping the task with this function closes the connection.
    let mut socket_writer = SessionTask(None);
    let (control, writer_task, mut writer_failure) = ControlWriter::new(write);
    socket_writer.0 = Some(tokio::spawn(writer_task));
    // Gamepad polling: full snapshots ride reliable WS `udp-control`, heartbeats ride UDP `Input`.
    *gamepad_task = {
        let socket_gp = socket.clone();
        let control_gp = control.clone();
        let binary_ws_input_gp = binary_ws_input;
        let mut stop_gp = shutdown_rx.clone();
        let gamepad_sequence = resume.gamepad_sequence.clone();
        SessionTask(Some(tokio::spawn(async move {
            let mut gamepads = crate::gamepad::SessionGamepads::new();
            let mut sequence = gamepad_sequence.load(Ordering::Relaxed);
            let mut last_snapshot: Vec<u8> = Vec::with_capacity(64);
            let mut report_buf: Vec<u8> = Vec::with_capacity(64);
            let mut sparse_buf: Vec<u8> = Vec::with_capacity(64);
            let mut motion_buf: Vec<[u8; 19]> = Vec::with_capacity(8);
            let mut touch_move_buf: Vec<[u8; 8]> = Vec::with_capacity(4);
            let mut late_touches = crate::gamepad::LateTouches::default();
            let mut reliable_buf: Vec<Vec<u8>> = Vec::with_capacity(8);
            let mut schedule = GamepadRecoverySchedule::new(Instant::now());
            let input_events = gamepads.input_events();
            let mut tick = tokio::time::interval(Duration::from_millis(16));
            let mut armed_wake_at = schedule.next_deadline();
            let recovery_sleep = tokio::time::sleep_until(armed_wake_at.into());
            tokio::pin!(recovery_sleep);
            loop {
                let wake_at = schedule.next_deadline();
                if wake_at != armed_wake_at {
                    armed_wake_at = wake_at;
                    recovery_sleep.as_mut().reset(wake_at.into());
                }
                tokio::select! {
                    _ = stop_gp.changed() => break,
                    Ok(feedback) = feedback_rx.recv() => {
                        gamepads.feedback(feedback);
                        continue;
                    }
                    _ = tick.tick() => {}
                    Ok(()) = input_events.recv() => {}
                    _ = &mut recovery_sleep, if !last_snapshot.is_empty() => {}
                }
                {
                    let now = Instant::now();
                    let next_seq = sequence.wrapping_add(1);
                    let has_report = gamepads.collect_tick(
                        now,
                        next_seq,
                        &mut report_buf,
                        &mut motion_buf,
                        &mut touch_move_buf,
                        &mut reliable_buf,
                    );
                    // Send latency-critical UDP gamepad, IMU motion, and touchpad
                    // move packets FIRST, before reliable extended metadata or
                    // full-snapshot sync.
                    let mut send_full_ws = false;
                    let mut sparse_sent = false;
                    let mut changed = false;
                    let pasting = control_gp.paste_in_flight(now);
                    if has_report {
                        changed = last_snapshot.is_empty() || last_snapshot[2..] != report_buf[2..];
                        if changed || now >= schedule.next_deadline() {
                            let prev =
                                (!last_snapshot.is_empty()).then_some(last_snapshot.as_slice());
                            // During a paste, refreshes stay on UDP.
                            let full_due = now >= schedule.next_full && !pasting;
                            // A state change that lands on the periodic full
                            // refresh still goes out over UDP first. The full
                            // report reuses its sequence as the new baseline.
                            let sparse = crate::gamepad::sparse_snapshot_for_update_into(
                                prev,
                                &report_buf,
                                full_due && !changed,
                                &mut sparse_buf,
                            );
                            if sparse {
                                sequence = next_seq;
                                gamepad_sequence.store(sequence, Ordering::Relaxed);
                                let mut pkt = [0u8; 80];
                                let len = encode_udp_packet_into_slice(
                                    UdpPacketKind::Input,
                                    0,
                                    token,
                                    &sparse_buf,
                                    &mut pkt,
                                );
                                sparse_sent = send_udp_fast(&socket_gp, &pkt[..len]).await.is_ok();
                            }
                            send_full_ws = !sparse_sent || full_due;
                        }
                    }
                    for motion in &motion_buf {
                        let mut pkt = [0u8; 64];
                        let len = encode_udp_packet_into_slice(
                            UdpPacketKind::Input,
                            0,
                            token,
                            motion,
                            &mut pkt,
                        );
                        let _ = send_udp_fast(&socket_gp, &pkt[..len]).await;
                    }
                    if !pasting {
                        late_touches.clear();
                    }
                    for touch_move in &touch_move_buf {
                        if late_touches.skips_move(touch_move) {
                            continue;
                        }
                        let mut pkt = [0u8; 32];
                        let len = encode_udp_packet_into_slice(
                            UdpPacketKind::Input,
                            0,
                            token,
                            touch_move,
                            &mut pkt,
                        );
                        let _ = send_udp_fast(&socket_gp, &pkt[..len]).await;
                    }
                    for extended in reliable_buf.drain(..) {
                        late_touches.queued(&extended, pasting);
                        let message = encode_websocket_control(extended, binary_ws_input_gp);
                        control_gp.send(message).await;
                    }
                    let mut full_sent = false;
                    if send_full_ws {
                        let message =
                            encode_websocket_control(report_buf.clone(), binary_ws_input_gp);
                        if let Some(written) = control_gp.try_send_report(message, now) {
                            sequence = next_seq;
                            gamepad_sequence.store(sequence, Ordering::Relaxed);
                            // Newer reports must not run ahead of this one.
                            if written.await.is_err() {
                                break;
                            }
                            full_sent = true;
                        }
                    }
                    if changed {
                        // The host notes the same number when it arrives. No buttons or sticks.
                        crate::recorder::note("input.gamepad_sent", || {
                            serde_json::json!({"gamepad_seq": next_seq, "udp": sparse_sent,
                                "control": full_sent, "send_us": now.elapsed().as_micros() as u64})
                        });
                    }
                    if full_sent {
                        schedule.record_full_sent(now);
                        if sparse_sent && changed {
                            // Its UDP copy can be lost while the WebSocket is stalled.
                            schedule.record_sparse_sent(now, true);
                        }
                        std::mem::swap(&mut last_snapshot, &mut report_buf);
                    } else if sparse_sent {
                        schedule.record_sparse_sent(now, changed);
                        std::mem::swap(&mut last_snapshot, &mut report_buf);
                    } else if !has_report && !last_snapshot.is_empty() {
                        let message =
                            encode_websocket_control(vec![2, next_seq, 0], binary_ws_input_gp);
                        if let Some(written) = control_gp.try_send_report(message, now) {
                            sequence = next_seq;
                            gamepad_sequence.store(sequence, Ordering::Relaxed);
                            last_snapshot.clear();
                            schedule = GamepadRecoverySchedule::new(now);
                            if written.await.is_err() {
                                break;
                            }
                        }
                    }
                    if !full_sent && now >= schedule.next_deadline() && !last_snapshot.is_empty() {
                        schedule.defer_full(now);
                    }
                }
            }
        })))
    };

    let now = Instant::now();
    let mut recovery = VideoRecovery::new(now);
    let mut video = VideoReassembler::new(video_repair);
    let mut rtt = RttTracker::new(now);
    if let Some(sample) = handshake_rtt {
        rtt.seed(sample, now);
        video.update_rtt_ms(Some(sample.as_secs_f64() * 1000.0), now);
    }
    let mut feedback_validator = UdpGamepadFeedbackSequenceValidator::default();
    let mut haptics = crate::haptics::Haptics::default();
    let mut last_received = Instant::now();
    let mut last_fed = 0usize;
    let mut last_stats = Instant::now();
    let mut udp_bytes_since_stats = 0u64;
    let mut link_stats = SessionLinkStats::default();
    let mut progress = VideoProgress::default();

    let mut critical_input_retries = VecDeque::new();
    let mut ping_tick = tokio::time::interval(Duration::from_millis(250));
    let mut maint_tick = tokio::time::interval(Duration::from_millis(10));
    // Keep retry waves separate after a stalled media loop.
    maint_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
    let stats_log = stream_stats_log();

    // Fresh sessions can use the negotiated connected keyframe. A resumed
    // viewer has a fresh decoder and must request an IDR immediately.
    if should_request_startup_keyframe(hello_ack_flags, resumed) {
        for action in video.begin(Instant::now()) {
            apply_video_action(
                action,
                &mut decoder,
                &socket,
                token,
                &mut video,
                &decoder_output,
                events,
            )
            .await;
        }
    } else {
        video.defer_startup_keyframe(Instant::now());
    }
    if let Some(wire_rtt) = rtt.wire_rtt_ms(Instant::now()) {
        let pkt = encode_udp_packet(
            UdpPacketKind::RttReport,
            0,
            token,
            &encode_rtt_report(wire_rtt),
        );
        let _ = socket.send(&pkt).await;
    }

    const UDP_RECV_BATCH_LIMIT: usize = 64;

    let mut path = crate::direct::Path::new(
        target,
        token,
        hello_pkt,
        (host.capabilities.directConnection == Some(true)).then(|| {
            let control = control.clone();
            move |message: String| control.try_send(Message::Text(message.into())).is_ok()
        }),
    );

    let result: Result<String> = loop {
        tokio::select! {
            recv = socket.recv(&mut recv_buf) => {
                let mut next_len = match recv {
                    Ok(n) => Some(n),
                    Err(_) if path.survives(&socket).await => continue,
                    Err(e) => break Err(e.into()),
                };
                let mut processed = 0usize;
                let mut fatal_err: Option<std::io::Error> = None;
                while let Some(len) = next_len {
                    // Decode/apply can await, so later datagrams in the batch need
                    // their own timestamp for RTT, jitter and repair timing.
                    let now = Instant::now();
                    udp_bytes_since_stats = udp_bytes_since_stats.saturating_add(len as u64);
                    if let Some((header, payload)) = decode_udp_packet(&recv_buf[..len])
                        && header.token == token
                    {
                        last_received = now;
                        match header.kind {
                            UdpPacketKind::HelloAck => path.greeted(),
                            UdpPacketKind::Pong => {
                                if payload.len() >= 8 {
                                    let sent_ms =
                                        u64::from_le_bytes(payload[0..8].try_into().unwrap());
                                    if let Some(sample_ms) = rtt.record_pong(sent_ms, now) {
                                        path.round_trip(sample_ms);
                                        video.update_rtt_ms(Some(sample_ms as f64), now);
                                        if let Some(wire_rtt) = rtt.wire_rtt_ms(now) {
                                            let pkt = encode_udp_packet(
                                                UdpPacketKind::RttReport,
                                                0,
                                                token,
                                                &encode_rtt_report(wire_rtt),
                                            );
                                            let _ = socket.send(&pkt).await;
                                        }
                                    }
                                }
                            }
                            UdpPacketKind::Video => {
                                if header.flags & UDP_VIDEO_REQUEST_PROGRESS != 0
                                    && let Some(receipt) = progress.record(payload)
                                {
                                    let mut packet = [0; UDP_HEADER_LEN + 6];
                                    encode_udp_packet_into_slice(UdpPacketKind::VideoProgress, 0, token, &receipt, &mut packet);
                                    let _ = socket.try_send(&packet);
                                }
                                let actions = video.receive(payload, now);
                                for action in actions {
                                    apply_video_action(action, &mut decoder, &socket, token, &mut video, &decoder_output, events).await;
                                }
                            }
                            UdpPacketKind::VideoFec => {
                                let actions = video.receive_fec(payload, now);
                                for action in actions {
                                    apply_video_action(action, &mut decoder, &socket, token, &mut video, &decoder_output, events).await;
                                }
                            }
                            UdpPacketKind::Audio => {
                                if let Some((seq, ts, opus)) = decode_audio_payload(payload) {
                                    if let Some(player) = &mut audio_player {
                                        player.push_packet(seq, ts, opus, now);
                                    } else if audio_startup.is_some() {
                                        buffer_startup_audio_packet(
                                            &mut pending_audio_startup,
                                            seq,
                                            ts,
                                            opus,
                                            now,
                                        );
                                    }
                                }
                            }
                            UdpPacketKind::GamepadFeedback => {
                                if let Some(feedback) = feedback_validator.accept(payload) {
                                    let _ = feedback_tx.try_send(feedback);
                                }
                            }
                            UdpPacketKind::GamepadHaptics => {
                                if let Some(frame) = haptics.accept(payload, Instant::now()) {
                                    let _ = feedback_tx.try_send(frame);
                                }
                            }
                            _ => {}
                        }
                    }
                    processed += 1;
                    if processed >= UDP_RECV_BATCH_LIMIT {
                        break;
                    }
                    match socket.try_recv(&mut recv_buf) {
                        Ok(n) => next_len = Some(n),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            fatal_err = Some(e);
                            break;
                        }
                    }
                }
                if let Some(e) = fatal_err
                    && !path.survives(&socket).await
                {
                    break Err(e.into());
                }
            }
            ws_msg = read.next() => {
                match ws_msg {
                    Some(Ok(Message::Text(t))) => {
                        let server: ServerMessage = match serde_json::from_str(&t) {
                            Ok(s) => s,
                            Err(_) => continue,
                        };
                        match server {
                            ServerMessage::Clipboard { text } => {
                                let _ = events.try_send(Event::ClipboardText(text));
                            }
                            ServerMessage::ClipboardImage {} => {
                                let _ = events.try_send(Event::ClipboardImage);
                            }
                            ServerMessage::UdpFeedback { base64 } => {
                                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(base64) {
                                    if let Some(feedback) = decode_gamepad_feedback(&bytes) {
                                        let _ = feedback_tx.try_send(feedback);
                                    }
                                }
                            }
                            ServerMessage::DirectAnswer(answer) => path.answer(answer),
                            ServerMessage::Route { route } => {
                                // The host only sees its own end of the tunnel.
                                let route = if path.is_direct() {
                                    crate::protocol::Route::Direct
                                } else {
                                    route
                                };
                                let _ = events.try_send(Event::Route(route));
                            }
                            ServerMessage::Cursor { position, image } => {
                                let _ = events.send(Event::Cursor(position, image)).await;
                            }
                            ServerMessage::Av1Encoder { software } => {
                                let _ = events.send(Event::EncoderNotice(software.then_some(
                                    "Software AV1. Host CPU use may increase.",
                                ))).await;
                            }
                            ServerMessage::AudioOutputs { outputs, selectedId } => {
                                let _ = events.send(Event::AudioOutputs(outputs, selectedId)).await;
                            }
                            ServerMessage::Recording { enabled, recordingId } => {
                                let id = recordingId.filter(|_| enabled);
                                let _ = events.send(Event::Recording(id)).await;
                            }
                            ServerMessage::End { reason, by } => break Ok(end_reason(reason, by)),
                            ServerMessage::Hello { .. }
                            | ServerMessage::UdpReady { .. }
                            | ServerMessage::UdpResumed { .. } => {}
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        break Err(anyhow!("Signaling socket closed"));
                    }
                    Some(Ok(Message::Pong(payload))) => control.pong(&payload),
                    Some(Ok(_)) => {}
                    Some(Err(e)) => break Err(e.into()),
                }
            }
            Ok(error) = &mut writer_failure => break Err(error.into()),
            cmd = commands.recv() => {
                match cmd {
                    Ok(Command::Input(b)) => {
                        if let Some(&kind) = b.first() {
                            if kind == 9 && b.len() >= 2 {
                                audio_output_enabled = b[1] != 0;
                                if let Some(player) = &mut audio_player {
                                    player.set_enabled(audio_output_enabled);
                                }
                            }
                            if uses_direct_udp_input(&b, sequenced_wheel_input) {
                                if UDP_HEADER_LEN + b.len() <= 128 {
                                    let mut pkt = [0u8; 128];
                                    let len = encode_udp_packet_into_slice(
                                        UdpPacketKind::Input,
                                        0,
                                        token,
                                        &b,
                                        &mut pkt,
                                    );
                                    let _ = send_udp_fast(&socket, &pkt[..len]).await;
                                } else {
                                    let pkt = encode_udp_packet(UdpPacketKind::Input, 0, token, &b);
                                    let _ = send_udp_fast(&socket, &pkt).await;
                                }
                            } else {
                                let (payload, udp_copy) = if sequenced_input && is_sequenced_critical_input(&b, sequenced_wheel_input) {
                                    let seq = resume
                                        .critical_input_sequence
                                        .fetch_add(1, Ordering::Relaxed);
                                    let mut sequenced = Vec::with_capacity(b.len() + 5);
                                    sequenced.push(20);
                                    sequenced.extend_from_slice(&seq.to_le_bytes());
                                    sequenced.extend_from_slice(&b);
                                    let pkt = encode_udp_packet(
                                        UdpPacketKind::Input,
                                        0,
                                        token,
                                        &sequenced,
                                    );
                                    (sequenced, Some(pkt))
                                } else {
                                    (b, None)
                                };
                                // Give UDP a head start without delaying reliable delivery.
                                if let Some(pkt) = &udp_copy {
                                    let _ = socket.try_send(pkt);
                                }
                                let message = encode_websocket_control(payload, binary_ws_input);
                                if let Err(stalled) = control.try_send(message) {
                                    break Err(stalled.into());
                                }
                                if let Some(pkt) = udp_copy {
                                    // Preserve the second copy and bounded retry waves.
                                    let _ = send_udp_fast(&socket, &pkt).await;
                                    if critical_input_retries.len() < 16 {
                                        let waves = if video.lost > 0 { 4 } else { 1 };
                                        critical_input_retries.push_back((pkt, waves));
                                    }
                                }
                            }
                        }
                    }
                    Ok(Command::PreSequencedInput { token: cmd_token, payload }) => {
                        let (payload, udp_copy) = if cmd_token == token {
                            let pkt = encode_udp_packet(
                                UdpPacketKind::Input,
                                0,
                                token,
                                &payload,
                            );
                            (payload, Some(pkt))
                        } else if payload.len() > 5 {
                            let inner = &payload[5..];
                            if sequenced_input && is_sequenced_critical_input(inner, sequenced_wheel_input) {
                                let seq = resume
                                    .critical_input_sequence
                                    .fetch_add(1, Ordering::Relaxed);
                                let mut sequenced = Vec::with_capacity(inner.len() + 5);
                                sequenced.push(20);
                                sequenced.extend_from_slice(&seq.to_le_bytes());
                                sequenced.extend_from_slice(inner);
                                let pkt = encode_udp_packet(
                                    UdpPacketKind::Input,
                                    0,
                                    token,
                                    &sequenced,
                                );
                                let _ = socket.try_send(&pkt);
                                (sequenced, Some(pkt))
                            } else {
                                (inner.to_vec(), None)
                            }
                        } else {
                            continue;
                        };
                        // A busy WebSocket writer should not delay a ready UDP
                        // backup. Keep the asynchronous fallback on backpressure.
                        let sent = udp_copy.as_ref().is_some_and(|pkt| socket.try_send(pkt).is_ok());
                        let message = encode_websocket_control(payload, binary_ws_input);
                        if let Err(stalled) = control.try_send(message) {
                            break Err(stalled.into());
                        }
                        if let Some(pkt) = udp_copy {
                            if !sent {
                                let _ = send_udp_fast(&socket, &pkt).await;
                            }
                            if critical_input_retries.len() < 16 {
                                let waves = if video.lost > 0 { 4 } else { 1 };
                                critical_input_retries.push_back((pkt, waves));
                            }
                        }
                    }
                    #[cfg(any(target_os = "macos", target_os = "windows", test))]
                    Ok(Command::RelativeInput { bytes, processed }) => {
                        let mut pkt = [0u8; 32];
                        let len = encode_udp_packet_into_slice(
                            UdpPacketKind::Input,
                            0,
                            token,
                            &bytes,
                            &mut pkt,
                        );
                        let _ = send_udp_fast(&socket, &pkt[..len]).await;
                        // Hold the receipt through transport admission. The relay can
                        // enqueue only one motion command until this sender is dropped.
                        drop(processed);
                    }
                    Ok(Command::ControlJson(s)) => {
                        let message = encode_websocket_control(s.into_bytes(), binary_ws_input);
                        if let Err(stalled) = control.try_send(message) {
                            break Err(stalled.into());
                        }
                    }
                    Ok(Command::ClipboardText(t)) => {
                        let msg = encode_clipboard_json(&t);
                        if msg.len() < HOST_MESSAGE_LIMIT {
                            if let Err(stalled) = control.try_send_paste(Message::Text(msg.into())) {
                                break Err(stalled.into());
                            }
                        } else {
                            // The host closes the connection on a larger message.
                            let _ = events.try_send(Event::Log(
                                "Clipboard text is too large to send".into(),
                            ));
                        }
                    }
                    Ok(Command::AudioOutput(id)) => {
                        let msg = encode_select_audio_output_json(id.as_deref());
                        if let Err(stalled) = control.try_send(Message::Text(msg.into())) {
                            break Err(stalled.into());
                        }
                    }
                    Ok(Command::Recording(enabled)) => {
                        let msg = encode_recording_json(enabled);
                        if let Err(stalled) = control.try_send(Message::Text(msg.into())) {
                            break Err(stalled.into());
                        }
                    }
                    Ok(Command::Disconnect) | Err(_) => {
                        gamepad_task.stop().await;
                        let unread_pong = control.paste_in_flight(Instant::now());
                        control.close(Message::Text(encode_end_json().into())).await;
                        if unread_pong {
                            // Closing a socket with unread data resets it, and the
                            // host could then miss the end message.
                            let _ = tokio::time::timeout(PASTE_CLOSE_TIMEOUT, async {
                                while let Some(Ok(_)) = read.next().await {}
                            })
                            .await;
                        }
                        break Ok("Disconnected".into());
                    }
                }
            }
            _ = ping_tick.tick() => {
                let now = Instant::now();
                if now.saturating_duration_since(last_received) > Duration::from_secs(8) {
                    break Err(anyhow!("UDP connection lost"));
                }
                let ts = rtt.timestamp_ms(now).to_le_bytes();
                let pkt = encode_udp_packet(UdpPacketKind::Ping, 0, token, &ts);
                let _ = socket.send(&pkt).await;
            }
            _ = path.follow(&socket) => {
                if path.is_direct() {
                    let _ = events.try_send(Event::Route(crate::protocol::Route::Direct));
                }
            }
            _ = maint_tick.tick() => {
                let now = Instant::now();
                path.keep(&socket, now, last_received).await;
                send_critical_input_retry_wave(&mut critical_input_retries, |pkt| {
                    let _ = socket.try_send(pkt);
                });
                if let Some((received, lost)) = link_stats.startup_report(&video) {
                    let rtt_wire = rtt.wire_rtt_ms(now).unwrap_or(0);
                    let stats_payload = encode_link_stats(received, lost, rtt_wire);
                    let pkt = encode_udp_packet(UdpPacketKind::LinkStats, 0, token, &stats_payload);
                    let _ = socket.send(&pkt).await;
                }
                #[cfg(target_os = "macos")]
                if let Err(error) = decoder.poll_error() {
                    record_decoder_fault(&decoder_output, events, format!("{error:#}"));
                }
                let (decision, actions) = recovery.maintain(&mut video, &mut decoder_output.lock().unwrap(), now);
                if decision == RecoveryAction::Reconnect {
                    let output = decoder_output.lock().unwrap();
                    break Err(recovery.reconnect_error(codec, failed_codecs, output.last_error.as_deref()));
                }
                for action in actions {
                    apply_video_action(action, &mut decoder, &socket, token, &mut video, &decoder_output, events).await;
                }
                poll_audio_startup(
                    &mut audio_startup,
                    &mut audio_player,
                    &mut pending_audio_startup,
                    audio_output_enabled,
                );
                if let Some(player) = &mut audio_player {
                    player.poll(now);
                }
            }
            _ = stats_tick.tick() => {
                let now = Instant::now();
                let ((received, lost), (report_received, report_lost)) =
                    link_stats.regular_report(&mut video);
                let rtt_wire = rtt.wire_rtt_ms(now).unwrap_or(0);
                let stats_payload = encode_link_stats(report_received, report_lost, rtt_wire);
                let pkt = encode_udp_packet(UdpPacketKind::LinkStats, 0, token, &stats_payload);
                let _ = socket.send(&pkt).await;

                let elapsed = last_stats.elapsed().as_secs_f64().max(0.001);
                let fps = ((video.fed - last_fed) as f64 / elapsed).round() as usize;
                let total_link_packets = received.saturating_add(lost);
                let packet_loss_percent = if total_link_packets == 0 {
                    0.0
                } else {
                    lost as f64 * 100.0 / total_link_packets as f64
                };
                let bitrate_kbps = ((udp_bytes_since_stats as f64 * 8.0) / elapsed / 1000.0).round() as u32;
                udp_bytes_since_stats = 0;
                let stats = StreamStats {
                    fed: video.fed,
                    keyframe_requests: video.kf_requests,
                    fps,
                    bitrate_kbps,
                    rtt_ms: rtt.current_ms(now),
                    packet_loss_percent,
                    codec: codec_id(codec),
                };
                if let Some(log) = stats_log {
                    let decoded = decoder_output.lock().unwrap().frames;
                    let _ = log.try_send(serde_json::json!({
                        "type": "stream-stats",
                        "sessionId": events.session_id,
                        "codec": stats.codec,
                        "fps": stats.fps,
                        "bitrate_kbps": stats.bitrate_kbps,
                        "rtt_ms": stats.rtt_ms,
                        "packet_loss_percent": stats.packet_loss_percent,
                        "fed_total": video.fed,
                        "decoded_total": decoded,
                    }).to_string());
                }
                let _ = events.send(Event::Stats(stats)).await;
                last_fed = video.fed;
                last_stats = now;
            }
        }
    };

    let _ = shutdown_tx.send(true);
    gamepad_task.stop().await;
    result
}

async fn send_keyframe_request(socket: &UdpSocket, token: u64) -> std::io::Result<usize> {
    let packet = encode_udp_packet(UdpPacketKind::KeyframeReq, 0, token, &[]);
    socket.send(&packet).await
}

async fn apply_video_action(
    action: VideoAction,
    decoder: &mut Decoder,
    socket: &UdpSocket,
    token: u64,
    video: &mut VideoReassembler,
    output: &std::sync::Mutex<DecoderOutput>,
    events: &SessionEvents,
) {
    match action {
        VideoAction::Decode { seq, au, key } => {
            crate::recorder::note(
                "video.decoder_input",
                || serde_json::json!({"frame_id": seq, "bytes": au.len(), "keyframe": key}),
            );
            #[cfg(windows)]
            let (result, au) = {
                let mut au = au;
                (decoder.decode_owned(&mut au, key, seq), au)
            };
            #[cfg(not(windows))]
            let result = decoder.decode(&au, key, seq);
            video.recycle_decoded_frame(au);
            if let Err(error) = result {
                record_decoder_fault(output, events, format!("{error:#}"));
                for follow_up in video.on_decoder_fault(Instant::now()) {
                    if let VideoAction::RequestKeyframe = follow_up {
                        let _ = send_keyframe_request(socket, token).await;
                    }
                }
            }
        }
        VideoAction::RequestKeyframe => {
            let _ = send_keyframe_request(socket, token).await;
        }
        VideoAction::RequestRepair { seq, missing_parts } => {
            let payload = encode_video_repair(seq, &missing_parts);
            let pkt = encode_udp_packet(UdpPacketKind::VideoRepair, 0, token, &payload);
            let _ = socket.send(&pkt).await;
        }
    }
}

// The first frames of a session are reported at once. So are the first clean
// frames after a second without video: the host spreads packets out after a
// pause until a report proves that the link still delivers them. Keep the
// counters until the regular tick so the UI includes the full second, then
// subtract them from the host report so each frame is reported only once.
#[derive(Default)]
struct SessionLinkStats {
    startup_reported: bool,
    resuming: bool,
    startup_counts: (u32, u32),
}

impl SessionLinkStats {
    fn startup_report(&mut self, video: &VideoReassembler) -> Option<(u32, u32)> {
        let counts = video.peek_link_stats();
        if self.startup_reported || counts.0 == 0 {
            return None;
        }
        // One lost frame out of two looks like heavy loss. The regular report
        // has the full second of evidence.
        if self.resuming && counts.1 > 0 {
            return None;
        }
        self.startup_reported = true;
        self.startup_counts = counts;
        Some(counts)
    }

    fn regular_report(&mut self, video: &mut VideoReassembler) -> ((u32, u32), (u32, u32)) {
        let counts = video.take_link_stats();
        // A regular report can win the select before the maintenance tick.
        if counts.0 > 0 {
            self.startup_reported = true;
        } else if self.startup_reported {
            self.startup_reported = false;
            self.resuming = true;
        }
        let sent = std::mem::take(&mut self.startup_counts);
        let report = (
            counts.0.saturating_sub(sent.0),
            counts.1.saturating_sub(sent.1),
        );
        (counts, report)
    }
}

const VIDEO_FEC_FLAG: u8 = 0x10;
const VIDEO_FEC_HEADER_LEN: usize = 10;
const VIDEO_FEC_MAX_DATA_SHARDS: usize = 239;
const VIDEO_FEC_MAX_PARITY_SHARDS: usize = 16;
const VIDEO_FEC_MAX_SHARD_LEN: usize = 2 + VIDEO_FRAGMENT_STRIDE;
const VIDEO_MAX_TRACKED_PARTS: usize = 1024;
const VIDEO_PART_BITMAP_WORDS: usize = VIDEO_MAX_TRACKED_PARTS / 64;

struct Gf256Tables {
    exp: [u8; 512],
    log: [u8; 256],
}

fn gf256_tables() -> &'static Gf256Tables {
    static TABLES: std::sync::OnceLock<Gf256Tables> = std::sync::OnceLock::new();
    TABLES.get_or_init(|| {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x = 1u16;
        for i in 0..255 {
            exp[i] = x as u8;
            exp[i + 255] = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if x & 0x100 != 0 {
                x ^= 0x11d;
            }
        }
        exp[510] = exp[0];
        exp[511] = exp[1];
        Gf256Tables { exp, log }
    })
}

#[inline]
fn gf256_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    let tables = gf256_tables();
    tables.exp[usize::from(tables.log[usize::from(a)]) + usize::from(tables.log[usize::from(b)])]
}

#[inline]
fn gf256_inv(a: u8) -> u8 {
    debug_assert_ne!(a, 0);
    let tables = gf256_tables();
    tables.exp[255 - usize::from(tables.log[usize::from(a)])]
}

#[inline]
fn cauchy_coef(parity_idx: usize, data_idx: usize, parity_count: usize) -> u8 {
    gf256_inv((parity_idx as u8) ^ ((parity_count + data_idx) as u8))
}

#[repr(align(16))]
struct Gf256NibbleTables {
    lo: [u8; 16],
    hi: [u8; 16],
}

impl Gf256NibbleTables {
    const fn new(coef: u8) -> Self {
        let mut lo = [0u8; 16];
        let mut hi = [0u8; 16];
        let mut i = 0u8;
        while i < 16 {
            lo[i as usize] = gf256_mul_const(coef, i);
            hi[i as usize] = gf256_mul_const(coef, i << 4);
            i += 1;
        }
        Self { lo, hi }
    }
}

const fn gf256_mul_const(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0u8;
    let mut i = 0;
    while i < 8 {
        if (b & 1) != 0 {
            product ^= a;
        }
        let carry = a & 0x80;
        a <<= 1;
        if carry != 0 {
            a ^= 0x1d;
        }
        b >>= 1;
        i += 1;
    }
    product
}

static GF256_NIBBLE_TABLES: [Gf256NibbleTables; 256] = {
    let mut tables = [const {
        Gf256NibbleTables {
            lo: [0; 16],
            hi: [0; 16],
        }
    }; 256];
    let mut coef = 0usize;
    while coef < 256 {
        tables[coef] = Gf256NibbleTables::new(coef as u8);
        coef += 1;
    }
    tables
};

#[inline]
fn gf256_nibble_tables() -> &'static [Gf256NibbleTables; 256] {
    &GF256_NIBBLE_TABLES
}

#[inline]
fn gf256_mul_via_table(tables: &Gf256NibbleTables, byte: u8) -> u8 {
    tables.lo[usize::from(byte & 0x0f)] ^ tables.hi[usize::from(byte >> 4)]
}

#[inline]
fn gf256_xor_mul_scalar(dst: &mut [u8], src: &[u8], tables: &Gf256NibbleTables) {
    debug_assert_eq!(dst.len(), src.len());
    for (d, s) in dst.iter_mut().zip(src) {
        *d ^= tables.lo[usize::from(s & 0x0f)] ^ tables.hi[usize::from(s >> 4)];
    }
}

#[inline]
fn gf256_mul_in_place_scalar(bytes: &mut [u8], tables: &Gf256NibbleTables) {
    for byte in bytes {
        *byte = tables.lo[usize::from(*byte & 0x0f)] ^ tables.hi[usize::from(*byte >> 4)];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn gf256_xor_mul_ssse3(dst: &mut [u8], src: &[u8], tables: &Gf256NibbleTables) {
    use std::arch::x86_64::{
        _mm_and_si128, _mm_loadu_si128, _mm_set1_epi8, _mm_shuffle_epi8, _mm_srli_epi16,
        _mm_storeu_si128, _mm_xor_si128,
    };
    let len = src.len().min(dst.len());
    let mut offset = 0;
    unsafe {
        let low_mask = _mm_set1_epi8(0x0f);
        let lo = _mm_loadu_si128(tables.lo.as_ptr().cast());
        let hi = _mm_loadu_si128(tables.hi.as_ptr().cast());
        while offset + 16 <= len {
            let input = _mm_loadu_si128(src.as_ptr().add(offset).cast());
            let lo_idx = _mm_and_si128(input, low_mask);
            let hi_idx = _mm_and_si128(_mm_srli_epi16(input, 4), low_mask);
            let product = _mm_xor_si128(_mm_shuffle_epi8(lo, lo_idx), _mm_shuffle_epi8(hi, hi_idx));
            let current = _mm_loadu_si128(dst.as_ptr().add(offset).cast());
            _mm_storeu_si128(
                dst.as_mut_ptr().add(offset).cast(),
                _mm_xor_si128(current, product),
            );
            offset += 16;
        }
    }
    gf256_xor_mul_scalar(&mut dst[offset..len], &src[offset..len], tables);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn gf256_xor_mul_4_ssse3(
    d0: &mut [u8],
    d1: &mut [u8],
    d2: &mut [u8],
    d3: &mut [u8],
    src: &[u8],
    tables: [&Gf256NibbleTables; 4],
) {
    use std::arch::x86_64::{
        _mm_and_si128, _mm_loadu_si128, _mm_set1_epi8, _mm_shuffle_epi8, _mm_srli_epi16,
        _mm_storeu_si128, _mm_xor_si128,
    };
    let len = src
        .len()
        .min(d0.len())
        .min(d1.len())
        .min(d2.len())
        .min(d3.len());
    let mut offset = 0;
    unsafe {
        let low_mask = _mm_set1_epi8(0x0f);
        let lo0 = _mm_loadu_si128(tables[0].lo.as_ptr().cast());
        let hi0 = _mm_loadu_si128(tables[0].hi.as_ptr().cast());
        let lo1 = _mm_loadu_si128(tables[1].lo.as_ptr().cast());
        let hi1 = _mm_loadu_si128(tables[1].hi.as_ptr().cast());
        let lo2 = _mm_loadu_si128(tables[2].lo.as_ptr().cast());
        let hi2 = _mm_loadu_si128(tables[2].hi.as_ptr().cast());
        let lo3 = _mm_loadu_si128(tables[3].lo.as_ptr().cast());
        let hi3 = _mm_loadu_si128(tables[3].hi.as_ptr().cast());
        while offset + 16 <= len {
            let input = _mm_loadu_si128(src.as_ptr().add(offset).cast());
            let lo_idx = _mm_and_si128(input, low_mask);
            let hi_idx = _mm_and_si128(_mm_srli_epi16(input, 4), low_mask);

            let p0 = _mm_xor_si128(_mm_shuffle_epi8(lo0, lo_idx), _mm_shuffle_epi8(hi0, hi_idx));
            let c0 = _mm_loadu_si128(d0.as_ptr().add(offset).cast());
            _mm_storeu_si128(d0.as_mut_ptr().add(offset).cast(), _mm_xor_si128(c0, p0));

            let p1 = _mm_xor_si128(_mm_shuffle_epi8(lo1, lo_idx), _mm_shuffle_epi8(hi1, hi_idx));
            let c1 = _mm_loadu_si128(d1.as_ptr().add(offset).cast());
            _mm_storeu_si128(d1.as_mut_ptr().add(offset).cast(), _mm_xor_si128(c1, p1));

            let p2 = _mm_xor_si128(_mm_shuffle_epi8(lo2, lo_idx), _mm_shuffle_epi8(hi2, hi_idx));
            let c2 = _mm_loadu_si128(d2.as_ptr().add(offset).cast());
            _mm_storeu_si128(d2.as_mut_ptr().add(offset).cast(), _mm_xor_si128(c2, p2));

            let p3 = _mm_xor_si128(_mm_shuffle_epi8(lo3, lo_idx), _mm_shuffle_epi8(hi3, hi_idx));
            let c3 = _mm_loadu_si128(d3.as_ptr().add(offset).cast());
            _mm_storeu_si128(d3.as_mut_ptr().add(offset).cast(), _mm_xor_si128(c3, p3));

            offset += 16;
        }
    }
    if offset < len {
        let src_tail = &src[offset..len];
        gf256_xor_mul_scalar(&mut d0[offset..len], src_tail, tables[0]);
        gf256_xor_mul_scalar(&mut d1[offset..len], src_tail, tables[1]);
        gf256_xor_mul_scalar(&mut d2[offset..len], src_tail, tables[2]);
        gf256_xor_mul_scalar(&mut d3[offset..len], src_tail, tables[3]);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn gf256_xor_mul_avx2(dst: &mut [u8], src: &[u8], tables: &Gf256NibbleTables) {
    use std::arch::x86_64::{
        _mm_loadu_si128, _mm256_and_si256, _mm256_broadcastsi128_si256, _mm256_loadu_si256,
        _mm256_set1_epi8, _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_storeu_si256,
        _mm256_xor_si256,
    };
    let len = src.len().min(dst.len());
    let mut offset = 0;
    unsafe {
        let low_mask = _mm256_set1_epi8(0x0f);
        let lo = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables.lo.as_ptr().cast()));
        let hi = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables.hi.as_ptr().cast()));
        while offset + 32 <= len {
            let input = _mm256_loadu_si256(src.as_ptr().add(offset).cast());
            let lo_idx = _mm256_and_si256(input, low_mask);
            let hi_idx = _mm256_and_si256(_mm256_srli_epi16(input, 4), low_mask);
            let product = _mm256_xor_si256(
                _mm256_shuffle_epi8(lo, lo_idx),
                _mm256_shuffle_epi8(hi, hi_idx),
            );
            let current = _mm256_loadu_si256(dst.as_ptr().add(offset).cast());
            _mm256_storeu_si256(
                dst.as_mut_ptr().add(offset).cast(),
                _mm256_xor_si256(current, product),
            );
            offset += 32;
        }
        if offset < len {
            gf256_xor_mul_ssse3(&mut dst[offset..len], &src[offset..len], tables);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn gf256_xor_mul_4_avx2(
    d0: &mut [u8],
    d1: &mut [u8],
    d2: &mut [u8],
    d3: &mut [u8],
    src: &[u8],
    tables: [&Gf256NibbleTables; 4],
) {
    use std::arch::x86_64::{
        _mm_loadu_si128, _mm256_and_si256, _mm256_broadcastsi128_si256, _mm256_loadu_si256,
        _mm256_set1_epi8, _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_storeu_si256,
        _mm256_xor_si256,
    };
    let len = src
        .len()
        .min(d0.len())
        .min(d1.len())
        .min(d2.len())
        .min(d3.len());
    let mut offset = 0;
    unsafe {
        let low_mask = _mm256_set1_epi8(0x0f);
        let lo0 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[0].lo.as_ptr().cast()));
        let hi0 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[0].hi.as_ptr().cast()));
        let lo1 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[1].lo.as_ptr().cast()));
        let hi1 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[1].hi.as_ptr().cast()));
        let lo2 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[2].lo.as_ptr().cast()));
        let hi2 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[2].hi.as_ptr().cast()));
        let lo3 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[3].lo.as_ptr().cast()));
        let hi3 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[3].hi.as_ptr().cast()));
        while offset + 32 <= len {
            let input = _mm256_loadu_si256(src.as_ptr().add(offset).cast());
            let lo_idx = _mm256_and_si256(input, low_mask);
            let hi_idx = _mm256_and_si256(_mm256_srli_epi16(input, 4), low_mask);

            let p0 = _mm256_xor_si256(
                _mm256_shuffle_epi8(lo0, lo_idx),
                _mm256_shuffle_epi8(hi0, hi_idx),
            );
            let c0 = _mm256_loadu_si256(d0.as_ptr().add(offset).cast());
            _mm256_storeu_si256(d0.as_mut_ptr().add(offset).cast(), _mm256_xor_si256(c0, p0));

            let p1 = _mm256_xor_si256(
                _mm256_shuffle_epi8(lo1, lo_idx),
                _mm256_shuffle_epi8(hi1, hi_idx),
            );
            let c1 = _mm256_loadu_si256(d1.as_ptr().add(offset).cast());
            _mm256_storeu_si256(d1.as_mut_ptr().add(offset).cast(), _mm256_xor_si256(c1, p1));

            let p2 = _mm256_xor_si256(
                _mm256_shuffle_epi8(lo2, lo_idx),
                _mm256_shuffle_epi8(hi2, hi_idx),
            );
            let c2 = _mm256_loadu_si256(d2.as_ptr().add(offset).cast());
            _mm256_storeu_si256(d2.as_mut_ptr().add(offset).cast(), _mm256_xor_si256(c2, p2));

            let p3 = _mm256_xor_si256(
                _mm256_shuffle_epi8(lo3, lo_idx),
                _mm256_shuffle_epi8(hi3, hi_idx),
            );
            let c3 = _mm256_loadu_si256(d3.as_ptr().add(offset).cast());
            _mm256_storeu_si256(d3.as_mut_ptr().add(offset).cast(), _mm256_xor_si256(c3, p3));

            offset += 32;
        }
        if offset < len {
            gf256_xor_mul_4_ssse3(
                &mut d0[offset..len],
                &mut d1[offset..len],
                &mut d2[offset..len],
                &mut d3[offset..len],
                &src[offset..len],
                tables,
            );
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn gf256_mul_in_place_ssse3(bytes: &mut [u8], tables: &Gf256NibbleTables) {
    use std::arch::x86_64::{
        _mm_and_si128, _mm_loadu_si128, _mm_set1_epi8, _mm_shuffle_epi8, _mm_srli_epi16,
        _mm_storeu_si128, _mm_xor_si128,
    };
    let len = bytes.len();
    let mut offset = 0;
    unsafe {
        let low_mask = _mm_set1_epi8(0x0f);
        let lo = _mm_loadu_si128(tables.lo.as_ptr().cast());
        let hi = _mm_loadu_si128(tables.hi.as_ptr().cast());
        while offset + 16 <= len {
            let input = _mm_loadu_si128(bytes.as_ptr().add(offset).cast());
            let lo_idx = _mm_and_si128(input, low_mask);
            let hi_idx = _mm_and_si128(_mm_srli_epi16(input, 4), low_mask);
            let product = _mm_xor_si128(_mm_shuffle_epi8(lo, lo_idx), _mm_shuffle_epi8(hi, hi_idx));
            _mm_storeu_si128(bytes.as_mut_ptr().add(offset).cast(), product);
            offset += 16;
        }
    }
    gf256_mul_in_place_scalar(&mut bytes[offset..len], tables);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn gf256_mul_in_place_avx2(bytes: &mut [u8], tables: &Gf256NibbleTables) {
    use std::arch::x86_64::{
        _mm_loadu_si128, _mm256_and_si256, _mm256_broadcastsi128_si256, _mm256_loadu_si256,
        _mm256_set1_epi8, _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_storeu_si256,
        _mm256_xor_si256,
    };
    let len = bytes.len();
    let mut offset = 0;
    unsafe {
        let low_mask = _mm256_set1_epi8(0x0f);
        let lo = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables.lo.as_ptr().cast()));
        let hi = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables.hi.as_ptr().cast()));
        while offset + 32 <= len {
            let input = _mm256_loadu_si256(bytes.as_ptr().add(offset).cast());
            let lo_idx = _mm256_and_si256(input, low_mask);
            let hi_idx = _mm256_and_si256(_mm256_srli_epi16(input, 4), low_mask);
            let product = _mm256_xor_si256(
                _mm256_shuffle_epi8(lo, lo_idx),
                _mm256_shuffle_epi8(hi, hi_idx),
            );
            _mm256_storeu_si256(bytes.as_mut_ptr().add(offset).cast(), product);
            offset += 32;
        }
        if offset < len {
            gf256_mul_in_place_ssse3(&mut bytes[offset..len], tables);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn gf256_xor_mul_avx512bw(dst: &mut [u8], src: &[u8], tables: &Gf256NibbleTables) {
    use std::arch::x86_64::{
        _mm_loadu_si128, _mm512_and_si512, _mm512_broadcast_i32x4, _mm512_loadu_si512,
        _mm512_set1_epi8, _mm512_shuffle_epi8, _mm512_srli_epi16, _mm512_storeu_si512,
        _mm512_xor_si512,
    };

    let len = dst.len().min(src.len());
    let mut offset = 0;
    unsafe {
        let low_mask = _mm512_set1_epi8(0x0f);
        let lo = _mm512_broadcast_i32x4(_mm_loadu_si128(tables.lo.as_ptr().cast()));
        let hi = _mm512_broadcast_i32x4(_mm_loadu_si128(tables.hi.as_ptr().cast()));
        while offset + 64 <= len {
            let input = _mm512_loadu_si512(src.as_ptr().add(offset).cast());
            let lo_idx = _mm512_and_si512(input, low_mask);
            let hi_idx = _mm512_and_si512(_mm512_srli_epi16(input, 4), low_mask);
            let product = _mm512_xor_si512(
                _mm512_shuffle_epi8(lo, lo_idx),
                _mm512_shuffle_epi8(hi, hi_idx),
            );
            let current = _mm512_loadu_si512(dst.as_ptr().add(offset).cast());
            _mm512_storeu_si512(
                dst.as_mut_ptr().add(offset).cast(),
                _mm512_xor_si512(current, product),
            );
            offset += 64;
        }
        if offset < len {
            gf256_xor_mul_avx2(&mut dst[offset..len], &src[offset..len], tables);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn gf256_xor_mul_4_avx512bw(
    d0: &mut [u8],
    d1: &mut [u8],
    d2: &mut [u8],
    d3: &mut [u8],
    src: &[u8],
    tables: [&Gf256NibbleTables; 4],
) {
    use std::arch::x86_64::{
        _mm_loadu_si128, _mm512_and_si512, _mm512_broadcast_i32x4, _mm512_loadu_si512,
        _mm512_set1_epi8, _mm512_shuffle_epi8, _mm512_srli_epi16, _mm512_storeu_si512,
        _mm512_xor_si512,
    };

    let len = src
        .len()
        .min(d0.len())
        .min(d1.len())
        .min(d2.len())
        .min(d3.len());
    let mut offset = 0;
    unsafe {
        let low_mask = _mm512_set1_epi8(0x0f);
        let lo0 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[0].lo.as_ptr().cast()));
        let hi0 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[0].hi.as_ptr().cast()));
        let lo1 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[1].lo.as_ptr().cast()));
        let hi1 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[1].hi.as_ptr().cast()));
        let lo2 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[2].lo.as_ptr().cast()));
        let hi2 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[2].hi.as_ptr().cast()));
        let lo3 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[3].lo.as_ptr().cast()));
        let hi3 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[3].hi.as_ptr().cast()));

        while offset + 64 <= len {
            let input = _mm512_loadu_si512(src.as_ptr().add(offset).cast());
            let lo_idx = _mm512_and_si512(input, low_mask);
            let hi_idx = _mm512_and_si512(_mm512_srli_epi16(input, 4), low_mask);

            let p0 = _mm512_xor_si512(
                _mm512_shuffle_epi8(lo0, lo_idx),
                _mm512_shuffle_epi8(hi0, hi_idx),
            );
            let c0 = _mm512_loadu_si512(d0.as_ptr().add(offset).cast());
            _mm512_storeu_si512(d0.as_mut_ptr().add(offset).cast(), _mm512_xor_si512(c0, p0));

            let p1 = _mm512_xor_si512(
                _mm512_shuffle_epi8(lo1, lo_idx),
                _mm512_shuffle_epi8(hi1, hi_idx),
            );
            let c1 = _mm512_loadu_si512(d1.as_ptr().add(offset).cast());
            _mm512_storeu_si512(d1.as_mut_ptr().add(offset).cast(), _mm512_xor_si512(c1, p1));

            let p2 = _mm512_xor_si512(
                _mm512_shuffle_epi8(lo2, lo_idx),
                _mm512_shuffle_epi8(hi2, hi_idx),
            );
            let c2 = _mm512_loadu_si512(d2.as_ptr().add(offset).cast());
            _mm512_storeu_si512(d2.as_mut_ptr().add(offset).cast(), _mm512_xor_si512(c2, p2));

            let p3 = _mm512_xor_si512(
                _mm512_shuffle_epi8(lo3, lo_idx),
                _mm512_shuffle_epi8(hi3, hi_idx),
            );
            let c3 = _mm512_loadu_si512(d3.as_ptr().add(offset).cast());
            _mm512_storeu_si512(d3.as_mut_ptr().add(offset).cast(), _mm512_xor_si512(c3, p3));

            offset += 64;
        }
        if offset < len {
            gf256_xor_mul_4_avx2(
                &mut d0[offset..len],
                &mut d1[offset..len],
                &mut d2[offset..len],
                &mut d3[offset..len],
                &src[offset..len],
                tables,
            );
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn gf256_mul_in_place_avx512bw(bytes: &mut [u8], tables: &Gf256NibbleTables) {
    use std::arch::x86_64::{
        _mm_loadu_si128, _mm512_and_si512, _mm512_broadcast_i32x4, _mm512_loadu_si512,
        _mm512_set1_epi8, _mm512_shuffle_epi8, _mm512_srli_epi16, _mm512_storeu_si512,
        _mm512_xor_si512,
    };

    let len = bytes.len();
    let mut offset = 0;
    unsafe {
        let low_mask = _mm512_set1_epi8(0x0f);
        let lo = _mm512_broadcast_i32x4(_mm_loadu_si128(tables.lo.as_ptr().cast()));
        let hi = _mm512_broadcast_i32x4(_mm_loadu_si128(tables.hi.as_ptr().cast()));
        while offset + 64 <= len {
            let input = _mm512_loadu_si512(bytes.as_ptr().add(offset).cast());
            let lo_idx = _mm512_and_si512(input, low_mask);
            let hi_idx = _mm512_and_si512(_mm512_srli_epi16(input, 4), low_mask);
            let product = _mm512_xor_si512(
                _mm512_shuffle_epi8(lo, lo_idx),
                _mm512_shuffle_epi8(hi, hi_idx),
            );
            _mm512_storeu_si512(bytes.as_mut_ptr().add(offset).cast(), product);
            offset += 64;
        }
        if offset < len {
            gf256_mul_in_place_avx2(&mut bytes[offset..len], tables);
        }
    }
}

#[cfg(target_arch = "aarch64")]
unsafe fn gf256_xor_mul_neon(dst: &mut [u8], src: &[u8], tables: &Gf256NibbleTables) {
    use std::arch::aarch64::{
        vandq_u8, vdupq_n_u8, veorq_u8, vld1q_u8, vqtbl1q_u8, vshrq_n_u8, vst1q_u8,
    };
    let len = src.len().min(dst.len());
    let mut offset = 0;
    unsafe {
        let low_mask = vdupq_n_u8(0x0f);
        let lo = vld1q_u8(tables.lo.as_ptr());
        let hi = vld1q_u8(tables.hi.as_ptr());
        while offset + 16 <= len {
            let input = vld1q_u8(src.as_ptr().add(offset));
            let lo_idx = vandq_u8(input, low_mask);
            let hi_idx = vshrq_n_u8::<4>(input);
            let product = veorq_u8(vqtbl1q_u8(lo, lo_idx), vqtbl1q_u8(hi, hi_idx));
            let current = vld1q_u8(dst.as_ptr().add(offset));
            vst1q_u8(dst.as_mut_ptr().add(offset), veorq_u8(current, product));
            offset += 16;
        }
    }
    gf256_xor_mul_scalar(&mut dst[offset..len], &src[offset..len], tables);
}

#[cfg(target_arch = "aarch64")]
unsafe fn gf256_xor_mul_4_neon(
    d0: &mut [u8],
    d1: &mut [u8],
    d2: &mut [u8],
    d3: &mut [u8],
    src: &[u8],
    tables: [&Gf256NibbleTables; 4],
) {
    use std::arch::aarch64::{
        vandq_u8, vdupq_n_u8, veorq_u8, vld1q_u8, vqtbl1q_u8, vshrq_n_u8, vst1q_u8,
    };
    let len = src
        .len()
        .min(d0.len())
        .min(d1.len())
        .min(d2.len())
        .min(d3.len());
    let mut offset = 0;
    unsafe {
        let low_mask = vdupq_n_u8(0x0f);
        let lo0 = vld1q_u8(tables[0].lo.as_ptr());
        let hi0 = vld1q_u8(tables[0].hi.as_ptr());
        let lo1 = vld1q_u8(tables[1].lo.as_ptr());
        let hi1 = vld1q_u8(tables[1].hi.as_ptr());
        let lo2 = vld1q_u8(tables[2].lo.as_ptr());
        let hi2 = vld1q_u8(tables[2].hi.as_ptr());
        let lo3 = vld1q_u8(tables[3].lo.as_ptr());
        let hi3 = vld1q_u8(tables[3].hi.as_ptr());
        while offset + 16 <= len {
            let input = vld1q_u8(src.as_ptr().add(offset));
            let lo_idx = vandq_u8(input, low_mask);
            let hi_idx = vshrq_n_u8::<4>(input);

            let p0 = veorq_u8(vqtbl1q_u8(lo0, lo_idx), vqtbl1q_u8(hi0, hi_idx));
            let c0 = vld1q_u8(d0.as_ptr().add(offset));
            vst1q_u8(d0.as_mut_ptr().add(offset), veorq_u8(c0, p0));

            let p1 = veorq_u8(vqtbl1q_u8(lo1, lo_idx), vqtbl1q_u8(hi1, hi_idx));
            let c1 = vld1q_u8(d1.as_ptr().add(offset));
            vst1q_u8(d1.as_mut_ptr().add(offset), veorq_u8(c1, p1));

            let p2 = veorq_u8(vqtbl1q_u8(lo2, lo_idx), vqtbl1q_u8(hi2, hi_idx));
            let c2 = vld1q_u8(d2.as_ptr().add(offset));
            vst1q_u8(d2.as_mut_ptr().add(offset), veorq_u8(c2, p2));

            let p3 = veorq_u8(vqtbl1q_u8(lo3, lo_idx), vqtbl1q_u8(hi3, hi_idx));
            let c3 = vld1q_u8(d3.as_ptr().add(offset));
            vst1q_u8(d3.as_mut_ptr().add(offset), veorq_u8(c3, p3));

            offset += 16;
        }
    }
    if offset < len {
        let src_tail = &src[offset..len];
        gf256_xor_mul_scalar(&mut d0[offset..len], src_tail, tables[0]);
        gf256_xor_mul_scalar(&mut d1[offset..len], src_tail, tables[1]);
        gf256_xor_mul_scalar(&mut d2[offset..len], src_tail, tables[2]);
        gf256_xor_mul_scalar(&mut d3[offset..len], src_tail, tables[3]);
    }
}

#[cfg(target_arch = "aarch64")]
unsafe fn gf256_mul_in_place_neon(bytes: &mut [u8], tables: &Gf256NibbleTables) {
    use std::arch::aarch64::{
        vandq_u8, vdupq_n_u8, veorq_u8, vld1q_u8, vqtbl1q_u8, vshrq_n_u8, vst1q_u8,
    };
    let len = bytes.len();
    let mut offset = 0;
    unsafe {
        let low_mask = vdupq_n_u8(0x0f);
        let lo = vld1q_u8(tables.lo.as_ptr());
        let hi = vld1q_u8(tables.hi.as_ptr());
        while offset + 16 <= len {
            let input = vld1q_u8(bytes.as_ptr().add(offset));
            let lo_idx = vandq_u8(input, low_mask);
            let hi_idx = vshrq_n_u8::<4>(input);
            let product = veorq_u8(vqtbl1q_u8(lo, lo_idx), vqtbl1q_u8(hi, hi_idx));
            vst1q_u8(bytes.as_mut_ptr().add(offset), product);
            offset += 16;
        }
    }
    gf256_mul_in_place_scalar(&mut bytes[offset..len], tables);
}

#[inline]
fn gf256_xor_mul(dst: &mut [u8], src: &[u8], coef: u8) {
    debug_assert_eq!(dst.len(), src.len());
    if coef == 0 {
        return;
    }
    if coef == 1 {
        for (d, s) in dst.iter_mut().zip(src) {
            *d ^= *s;
        }
        return;
    }
    let tables = &gf256_nibble_tables()[usize::from(coef)];
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx512bw") {
            unsafe { gf256_xor_mul_avx512bw(dst, src, tables) };
            return;
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            unsafe { gf256_xor_mul_avx2(dst, src, tables) };
            return;
        }
        if std::arch::is_x86_feature_detected!("ssse3") {
            unsafe { gf256_xor_mul_ssse3(dst, src, tables) };
            return;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { gf256_xor_mul_neon(dst, src, tables) };
        return;
    }
    #[allow(unreachable_code)]
    gf256_xor_mul_scalar(dst, src, tables);
}

fn xor_mul_in_place(bytes: &mut [u8], coef: u8) {
    if coef == 1 {
        return;
    }
    if coef == 0 {
        bytes.fill(0);
        return;
    }
    let tables = &gf256_nibble_tables()[usize::from(coef)];
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx512bw") {
            unsafe { gf256_mul_in_place_avx512bw(bytes, tables) };
            return;
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            unsafe { gf256_mul_in_place_avx2(bytes, tables) };
            return;
        }
        if std::arch::is_x86_feature_detected!("ssse3") {
            unsafe { gf256_mul_in_place_ssse3(bytes, tables) };
            return;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { gf256_mul_in_place_neon(bytes, tables) };
        return;
    }
    #[allow(unreachable_code)]
    gf256_mul_in_place_scalar(bytes, tables);
}

pub type VideoActions = SmallVec<[VideoAction; 2]>;

#[derive(Debug, PartialEq, Eq)]
pub enum VideoAction {
    Decode {
        seq: u32,
        au: Vec<u8>,
        key: bool,
    },
    RequestKeyframe,
    RequestRepair {
        seq: u32,
        missing_parts: SmallVec<[u16; 16]>,
    },
}

#[derive(Default)]
struct FecWorkspace {
    matrix: Vec<u8>,
    rhs: Vec<u8>,
    missing: Vec<usize>,
    parity_rows: Vec<(usize, usize, usize)>,
}

struct FragmentedFrame {
    key: bool,
    parts: u16,
    storage: Vec<u8>,
    part_lengths: [u16; VIDEO_MAX_TRACKED_PARTS],
    received_parts: [u64; VIDEO_PART_BITMAP_WORDS],
    count: u16,
    first_seen: Instant,
    last_seen: Instant,
    highest_part: u16,
    hole_exposed_at: Option<Instant>,
    fec_parity_count: u8,
    fec_lengths: [u16; VIDEO_FEC_MAX_PARITY_SHARDS],
    fec_received: u16,
    fec_storage: Vec<u8>,
}

impl FragmentedFrame {
    fn empty() -> Self {
        Self {
            key: false,
            parts: 0,
            storage: Vec::new(),
            part_lengths: [0; VIDEO_MAX_TRACKED_PARTS],
            received_parts: [0; VIDEO_PART_BITMAP_WORDS],
            count: 0,
            first_seen: Instant::now(),
            last_seen: Instant::now(),
            highest_part: 0,
            hole_exposed_at: None,
            fec_parity_count: 0,
            fec_lengths: [0; VIDEO_FEC_MAX_PARITY_SHARDS],
            fec_received: 0,
            fec_storage: Vec::new(),
        }
    }

    fn reset(&mut self, key: bool, parts: u16, now: Instant, storage: Vec<u8>) {
        self.key = key;
        self.parts = parts;
        self.storage = storage;
        self.part_lengths[..usize::from(parts)].fill(0);
        self.received_parts.fill(0);
        self.count = 0;
        self.first_seen = now;
        self.last_seen = now;
        self.highest_part = 0;
        self.hole_exposed_at = None;
        self.fec_parity_count = 0;
        self.fec_lengths.fill(0);
        self.fec_received = 0;
    }

    fn has_part(&self, part: usize) -> bool {
        self.received_parts[part / 64] & (1u64 << (part % 64)) != 0
    }

    fn write_data(&mut self, part: usize, payload: &[u8]) -> bool {
        if part >= usize::from(self.parts)
            || payload.len() > VIDEO_FRAGMENT_STRIDE
            || self.has_part(part)
        {
            return false;
        }
        let start = part * VIDEO_FRAGMENT_STRIDE;
        // Reuse initialized bytes from the previous frame. Only zero a gap
        // when a fragment arrives beyond the initialized prefix.
        let end = start + payload.len();
        if end <= self.storage.len() {
            self.storage[start..end].copy_from_slice(payload);
        } else {
            self.storage.resize(start, 0);
            self.storage.extend_from_slice(payload);
        }
        self.part_lengths[part] = payload.len() as u16;
        self.received_parts[part / 64] |= 1u64 << (part % 64);
        self.count += 1;
        self.highest_part = self.highest_part.max(part as u16);
        true
    }

    fn write_fec(&mut self, parity_idx: usize, parity_count: usize, shard: &[u8]) -> bool {
        if parity_idx >= parity_count
            || parity_count > VIDEO_FEC_MAX_PARITY_SHARDS
            || shard.len() > VIDEO_FEC_MAX_SHARD_LEN
        {
            return false;
        }
        let stride = VIDEO_FEC_MAX_SHARD_LEN;
        let required = parity_count * stride;
        if self.fec_storage.len() < required {
            self.fec_storage.resize(required, 0);
        }
        if self.fec_lengths[parity_idx] == 0 {
            let start = parity_idx * stride;
            self.fec_storage[start..start + shard.len()].copy_from_slice(shard);
            self.fec_lengths[parity_idx] = shard.len() as u16;
            self.fec_received += 1;
        }
        self.fec_parity_count = parity_count as u8;
        true
    }

    fn finish(&mut self) -> Vec<u8> {
        assert_eq!(self.count, self.parts);
        let parts = usize::from(self.parts);
        // Only a short non-final fragment can leave a gap to compact.
        if parts > 0
            && self.part_lengths[..parts - 1]
                .iter()
                .all(|&len| usize::from(len) == VIDEO_FRAGMENT_STRIDE)
        {
            self.storage.truncate(
                (parts - 1) * VIDEO_FRAGMENT_STRIDE + usize::from(self.part_lengths[parts - 1]),
            );
            return std::mem::take(&mut self.storage);
        }
        let mut write = 0usize;
        for part in 0..parts {
            let len = usize::from(self.part_lengths[part]);
            let start = part * VIDEO_FRAGMENT_STRIDE;
            if start != write {
                self.storage.copy_within(start..start + len, write);
            }
            write += len;
        }
        self.storage.truncate(write);
        std::mem::take(&mut self.storage)
    }
}

struct ReorderedFrame {
    au: Vec<u8>,
    key: bool,
    first_seen: Instant,
}

struct RepairRequestState {
    sent_at: Instant,
    retry_at: Instant,
    attempts: u32,
}

/// Fast non-cryptographic hasher for bounded internal `u32` sequence tables.
/// Keyframe tracking retains randomized hashing because it has no size bound.
#[derive(Default)]
struct SeqHasher(u64);

impl std::hash::Hasher for SeqHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h = (h ^ u64::from(b)).wrapping_mul(0x517cc1b727220a95);
        }
        self.0 = h;
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = u64::from(i).wrapping_mul(0x517cc1b727220a95);
    }
}

type SeqBuildHasher = std::hash::BuildHasherDefault<SeqHasher>;
type SeqMap<V> = HashMap<u32, V, SeqBuildHasher>;
type SeqSet = HashSet<u32, SeqBuildHasher>;

pub struct VideoReassembler {
    repair_enabled: bool,
    rtt_ms: Option<f64>,
    fragments: SeqMap<Box<FragmentedFrame>>,
    #[allow(clippy::vec_box)]
    spare_fragment_frames: Vec<Box<FragmentedFrame>>,
    frame_buffers: Vec<Vec<u8>>,
    fec_workspace: FecWorkspace,
    reordered: SeqMap<ReorderedFrame>,
    repair_requests: SeqMap<RepairRequestState>,
    repair_gap: Option<(u32, Instant)>,
    completed_sequences: SeqSet,
    completed_order: VecDeque<u32>,
    missing_sequences: SeqSet,
    missing_order: VecDeque<u32>,
    loss_scan_seq: Option<u32>,
    keyframe_seqs_in_flight: HashSet<u32>,
    keyframe_in_flight_at: Option<Instant>,
    peer_sends_fec: bool,
    expected: Option<u32>,
    last_delivered_seq: Option<u32>,
    newest: Option<u32>,
    waiting_key: bool,
    last_kf: Option<Instant>,
    startup_keyframe_grace_started: Option<Instant>,
    recovery_requests: u8,
    last_recovery_request: Option<Instant>,
    received: u32,
    lost: u32,
    pub gaps: usize,
    pub kf_requests: usize,
    pub fed: usize,
    pub late: usize,
}

impl VideoReassembler {
    const REORDER_AGE: Duration = Duration::from_millis(400);
    const PRUNED_PARTIAL_LOSS_AGE: Duration = Duration::from_millis(120);
    const KEYFRAME_INFLIGHT_RETRY_AGE: Duration = Duration::from_millis(1_200);
    const REPAIR_INITIAL_DELAY: Duration = Duration::from_millis(8);
    const KEYFRAME_COOLDOWN: Duration = Duration::from_millis(400);
    const MAX_RECOVERY_REQUESTS: u8 = 8;
    const STARTUP_KEYFRAME_GRACE: Duration = Duration::from_millis(750);

    pub fn new(repair_enabled: bool) -> Self {
        Self {
            repair_enabled,
            rtt_ms: None,
            fragments: SeqMap::default(),
            spare_fragment_frames: Vec::new(),
            frame_buffers: Vec::new(),
            fec_workspace: FecWorkspace::default(),
            reordered: SeqMap::default(),
            repair_requests: SeqMap::default(),
            repair_gap: None,
            completed_sequences: SeqSet::default(),
            completed_order: VecDeque::new(),
            missing_sequences: SeqSet::default(),
            missing_order: VecDeque::new(),
            loss_scan_seq: None,
            keyframe_seqs_in_flight: HashSet::new(),
            keyframe_in_flight_at: None,
            peer_sends_fec: false,
            expected: None,
            last_delivered_seq: None,
            newest: None,
            waiting_key: true,
            last_kf: None,
            startup_keyframe_grace_started: None,
            recovery_requests: 0,
            last_recovery_request: None,
            received: 0,
            lost: 0,
            gaps: 0,
            kf_requests: 0,
            fed: 0,
            late: 0,
        }
    }

    fn window(&self) -> usize {
        if self.repair_enabled { 64 } else { 16 }
    }

    fn partial_window(&self) -> i32 {
        if self.repair_enabled { 64 } else { 16 }
    }

    fn keyframe_reorder_age(&self) -> Duration {
        if self.repair_enabled {
            Duration::from_millis(1_200)
        } else {
            Duration::from_secs(10)
        }
    }

    fn repair_retry_interval(&self) -> Duration {
        match self.rtt_ms {
            Some(ms) if ms.is_finite() && ms >= 0.0 => {
                Duration::from_secs_f64((ms / 1000.0 + 0.02).max(0.04))
            }
            _ => Duration::from_millis(80),
        }
    }

    fn repair_backoff(attempts: u32) -> u32 {
        1u32 << attempts.saturating_sub(1).min(2)
    }

    pub fn begin(&mut self, now: Instant) -> VideoActions {
        let mut actions = VideoActions::new();
        self.request_keyframe_throttled(now, false, &mut actions);
        actions
    }

    pub fn defer_startup_keyframe(&mut self, now: Instant) {
        self.startup_keyframe_grace_started = Some(now);
    }

    pub fn update_rtt_ms(&mut self, value: Option<f64>, now: Instant) {
        self.rtt_ms = value.filter(|v| v.is_finite() && *v >= 0.0);
        let interval = self.repair_retry_interval();
        for req in self.repair_requests.values_mut() {
            let candidate = req.sent_at + interval * Self::repair_backoff(req.attempts);
            // A fresh Pong can replace the provisional handshake sample.
            // Apply lower RTTs to pending repairs before their retention expires.
            req.retry_at = candidate.max(now);
        }
    }

    pub fn peek_link_stats(&self) -> (u32, u32) {
        (self.received, self.lost)
    }

    pub fn take_link_stats(&mut self) -> (u32, u32) {
        let out = (self.received, self.lost);
        self.received = 0;
        self.lost = 0;
        out
    }

    fn checkout_frame_buffer(&mut self, required: usize) -> Vec<u8> {
        let mut best_fit: Option<(usize, usize)> = None;
        let mut largest: Option<(usize, usize)> = None;
        for (idx, buf) in self.frame_buffers.iter().enumerate() {
            let cap = buf.capacity();
            if cap >= required {
                if best_fit.is_none_or(|(_, best_cap)| cap < best_cap) {
                    best_fit = Some((idx, cap));
                }
            } else if largest.is_none_or(|(_, max_cap)| cap > max_cap) {
                largest = Some((idx, cap));
            }
        }
        let mut buffer = match best_fit.or(largest) {
            Some((idx, _)) => self.frame_buffers.swap_remove(idx),
            None => Vec::new(),
        };
        if buffer.capacity() < required {
            buffer.reserve(required - buffer.len());
        }
        buffer
    }

    fn recycle_frame_buffer(&mut self, buffer: Vec<u8>) {
        if buffer.capacity() > 0
            && buffer.capacity() <= 2 * 1024 * 1024
            && self.frame_buffers.len() < 12
        {
            self.frame_buffers.push(buffer);
        }
    }

    pub(crate) fn recycle_decoded_frame(&mut self, buffer: Vec<u8>) {
        self.recycle_frame_buffer(buffer);
    }

    fn checkout_fragment(
        &mut self,
        key: bool,
        parts: u16,
        now: Instant,
    ) -> Option<Box<FragmentedFrame>> {
        if usize::from(parts) > VIDEO_MAX_TRACKED_PARTS {
            return None;
        }
        let storage = self.checkout_frame_buffer(usize::from(parts) * VIDEO_FRAGMENT_STRIDE);
        let mut entry = self
            .spare_fragment_frames
            .pop()
            .unwrap_or_else(|| Box::new(FragmentedFrame::empty()));
        entry.reset(key, parts, now, storage);
        Some(entry)
    }

    fn recycle_fragment_entry(&mut self, mut entry: Box<FragmentedFrame>) {
        let storage = std::mem::take(&mut entry.storage);
        self.recycle_frame_buffer(storage);
        if self.spare_fragment_frames.len() < 8 {
            self.spare_fragment_frames.push(entry);
        }
    }

    fn clear_fragmented_frames(&mut self) {
        let entries: Vec<_> = self.fragments.drain().map(|(_, entry)| entry).collect();
        for entry in entries {
            self.recycle_fragment_entry(entry);
        }
    }

    fn recycle_reordered(&mut self, entry: ReorderedFrame) {
        self.recycle_frame_buffer(entry.au);
    }

    fn clear_reordered_frames(&mut self) {
        let entries: Vec<_> = self.reordered.drain().map(|(_, entry)| entry).collect();
        for entry in entries {
            self.recycle_reordered(entry);
        }
    }

    pub fn on_decoder_fault(&mut self, now: Instant) -> VideoActions {
        let mut actions = VideoActions::new();
        self.waiting_key = true;
        self.clear_reordered_frames();
        self.request_keyframe_throttled(now, false, &mut actions);
        actions
    }

    pub fn poll(&mut self, now: Instant) -> VideoActions {
        let mut actions = VideoActions::new();
        self.expire_reorder_state(now, &mut actions);
        if self.waiting_key {
            self.request_keyframe_throttled(now, true, &mut actions);
        }
        actions
    }

    /// Older in-flight keyframes may initialize playback before the first
    /// delivery or after a gap, but a delayed keyframe must never move playback
    /// backward across an already presented frame.
    fn can_accept_older_key(&self, seq: u32) -> bool {
        if !self.waiting_key {
            return false;
        }
        let Some(last_delivered) = self.last_delivered_seq else {
            return true;
        };
        seq_distance(seq, last_delivered) > 0
    }

    fn is_keyframe_in_flight(&self, now: Instant) -> bool {
        !self.keyframe_seqs_in_flight.is_empty()
            && self.keyframe_in_flight_at.is_some_and(|at| {
                now.saturating_duration_since(at) < Self::KEYFRAME_INFLIGHT_RETRY_AGE
            })
    }

    fn request_keyframe_throttled(
        &mut self,
        now: Instant,
        respect_in_flight: bool,
        actions: &mut VideoActions,
    ) {
        if respect_in_flight && self.is_keyframe_in_flight(now) {
            return;
        }
        if respect_in_flight
            && self.startup_keyframe_grace_started.is_some_and(|started| {
                now.saturating_duration_since(started) < Self::STARTUP_KEYFRAME_GRACE
            })
        {
            return;
        }
        if self
            .last_kf
            .is_some_and(|last| now.saturating_duration_since(last) < Self::KEYFRAME_COOLDOWN)
        {
            return;
        }
        if self.recovery_requests >= Self::MAX_RECOVERY_REQUESTS {
            return;
        }
        self.startup_keyframe_grace_started = None;
        self.recovery_requests += 1;
        self.last_kf = Some(now);
        self.last_recovery_request = Some(now);
        self.kf_requests += 1;
        actions.push(VideoAction::RequestKeyframe);
    }

    fn count_missing_video_frames(&mut self, end: u32) {
        let Some(expected) = self.expected else {
            return;
        };
        let start = self
            .loss_scan_seq
            .filter(|s| seq_distance(*s, expected) > 0)
            .unwrap_or(expected);
        let distance = seq_distance(end, start);
        if distance <= 0 {
            return;
        }
        let mut seq = end.wrapping_sub(distance.min(256) as u32);
        while seq != end {
            if !self.fragments.contains_key(&seq) {
                self.count_missing_video_frame(seq);
            }
            seq = seq.wrapping_add(1);
        }
        self.loss_scan_seq = Some(end);
    }

    fn count_missing_video_frame(&mut self, seq: u32) {
        if self.completed_sequences.contains(&seq) || !self.missing_sequences.insert(seq) {
            return;
        }
        self.lost += 1;
        self.missing_order.push_back(seq);
        if self.missing_order.len() > 256 {
            if let Some(old) = self.missing_order.pop_front() {
                self.missing_sequences.remove(&old);
            }
        }
    }

    fn note_reference_chain_loss(&mut self, now: Instant, actions: &mut VideoActions) {
        self.waiting_key = true;
        self.gaps += 1;
        self.clear_reordered_frames();
        self.request_keyframe_throttled(now, false, actions);
    }

    fn refresh_repair_state(&mut self, now: Instant) {
        let expected = self.expected;
        self.repair_requests
            .retain(|seq, _| self.fragments.contains_key(seq) || Some(*seq) == expected);
        if !self.repair_enabled || self.waiting_key {
            self.repair_gap = None;
            return;
        }
        let (Some(expected), Some(newest)) = (self.expected, self.newest) else {
            self.repair_gap = None;
            return;
        };
        if seq_distance(newest, expected) <= 0 {
            self.repair_gap = None;
            return;
        }
        if self.repair_gap.is_none_or(|(seq, _)| seq != expected) {
            self.repair_gap = Some((expected, now));
        }
    }

    fn repair_deadline(&self, seq: u32, initial: Instant) -> Instant {
        if self.repair_requests.is_empty() {
            return initial;
        }
        match self.repair_requests.get(&seq) {
            Some(req) => initial.max(req.retry_at),
            None => initial,
        }
    }

    fn record_repair(&mut self, seq: u32, now: Instant) {
        let attempts = self
            .repair_requests
            .get(&seq)
            .map_or(1, |r| (r.attempts + 1).min(3));
        let retry_at = now + self.repair_retry_interval() * Self::repair_backoff(attempts);
        self.repair_requests.insert(
            seq,
            RepairRequestState {
                sent_at: now,
                retry_at,
                attempts,
            },
        );
    }

    fn request_missing_parts(&mut self, now: Instant, actions: &mut VideoActions) {
        if !self.repair_enabled {
            return;
        }
        self.refresh_repair_state(now);
        if !self.fragments.is_empty() {
            let mut to_request: SmallVec<[(u32, SmallVec<[u16; 16]>); 4]> = SmallVec::new();
            for (&seq, entry) in &self.fragments {
                if let Some(expected) = self.expected {
                    if seq_distance(seq, expected) < 0 && !(entry.key && self.waiting_key) {
                        continue;
                    }
                }
                let tail_due =
                    now >= self.repair_deadline(seq, entry.last_seen + Self::REPAIR_INITIAL_DELAY);
                let hole_due = entry.hole_exposed_at.is_some_and(|hole| {
                    now >= self.repair_deadline(seq, hole + Self::REPAIR_INITIAL_DELAY)
                });
                if !tail_due && !hole_due {
                    continue;
                }
                // When an interior hole triggers while the tail is still arriving,
                // NACK only holes below the highest observed fragment. Once the
                // tail itself is due, include every missing fragment.
                let limit = if tail_due {
                    usize::from(entry.parts)
                } else {
                    usize::from(entry.highest_part).min(usize::from(entry.parts))
                };
                let missing: SmallVec<[u16; 16]> = (0..limit)
                    .filter(|part| !entry.has_part(*part))
                    .take(UDP_REPAIR_MAX_PARTS)
                    .map(|part| part as u16)
                    .collect();
                if !missing.is_empty() {
                    to_request.push((seq, missing));
                }
            }
            if to_request.len() > 1 {
                to_request.sort_by_key(|(seq, _)| *seq);
            }
            for (seq, missing_parts) in to_request {
                self.record_repair(seq, now);
                actions.push(VideoAction::RequestRepair { seq, missing_parts });
            }
        }

        if let Some((expected, since)) = self.repair_gap {
            if !self.fragments.contains_key(&expected) {
                let deadline = self.repair_deadline(expected, since + Self::REPAIR_INITIAL_DELAY);
                if now >= deadline {
                    self.record_repair(expected, now);
                    actions.push(VideoAction::RequestRepair {
                        seq: expected,
                        missing_parts: SmallVec::new(),
                    });
                }
            }
            if now.saturating_duration_since(since) >= Self::REORDER_AGE {
                self.count_missing_video_frame(expected);
                self.note_reference_chain_loss(now, actions);
                self.repair_gap = None;
            }
        }
    }

    fn expire_reorder_state(&mut self, now: Instant, actions: &mut VideoActions) {
        self.request_missing_parts(now, actions);
        if self.fragments.is_empty() && self.reordered.is_empty() {
            return;
        }
        let mut expired = false;
        let expected = self.expected;
        let newest = self.newest;
        let waiting_key = self.waiting_key;
        let keyframe_age = self.keyframe_reorder_age();
        let partial_window = self.partial_window();
        let repair_enabled = self.repair_enabled;

        if !self.fragments.is_empty() {
            let mut drop_stale: SmallVec<[(u32, bool); 4]> = SmallVec::new();
            let mut drop_expired: SmallVec<[(u32, bool); 4]> = SmallVec::new();
            for (&seq, entry) in &self.fragments {
                if entry.key
                    && waiting_key
                    && now.saturating_duration_since(entry.first_seen) < keyframe_age
                {
                    continue;
                }
                if expected.is_some_and(|exp| seq_distance(seq, exp) < 0) {
                    drop_stale.push((seq, entry.key));
                    continue;
                }
                if entry.key && now.saturating_duration_since(entry.first_seen) < keyframe_age {
                    continue;
                }
                let distance = newest.map_or(0, |n| seq_distance(n, seq));
                if (!repair_enabled && distance > partial_window)
                    || now.saturating_duration_since(entry.first_seen) >= Self::REORDER_AGE
                {
                    drop_expired.push((seq, entry.key));
                }
            }
            for (seq, is_key) in drop_stale {
                if let Some(entry) = self.fragments.remove(&seq) {
                    self.recycle_fragment_entry(entry);
                }
                if is_key {
                    self.keyframe_seqs_in_flight.remove(&seq);
                }
            }
            for (seq, is_key) in drop_expired {
                if let Some(entry) = self.fragments.remove(&seq) {
                    self.recycle_fragment_entry(entry);
                }
                if is_key {
                    self.keyframe_seqs_in_flight.remove(&seq);
                }
                self.count_missing_video_frame(seq);
                self.count_missing_video_frames(seq);
                expired = true;
            }
        }

        if !self.reordered.is_empty() {
            let hold_for_key_repair =
                self.repair_enabled && self.waiting_key && self.is_keyframe_in_flight(now);
            let retention = if hold_for_key_repair {
                keyframe_age
            } else {
                Self::REORDER_AGE
            };
            let mut drop_reordered_stale: SmallVec<[u32; 4]> = SmallVec::new();
            let mut drop_reordered_expired: SmallVec<[u32; 4]> = SmallVec::new();
            for (&seq, entry) in &self.reordered {
                if expected.is_some_and(|exp| seq_distance(seq, exp) < 0) {
                    drop_reordered_stale.push(seq);
                    continue;
                }
                if now.saturating_duration_since(entry.first_seen) >= retention {
                    drop_reordered_expired.push(seq);
                }
            }
            for seq in drop_reordered_stale {
                if let Some(entry) = self.reordered.remove(&seq) {
                    self.recycle_reordered(entry);
                }
            }
            for seq in drop_reordered_expired {
                if let Some(entry) = self.reordered.remove(&seq) {
                    self.recycle_reordered(entry);
                }
                self.count_missing_video_frames(seq);
                expired = true;
            }
        }
        if expired && !self.waiting_key {
            self.note_reference_chain_loss(now, actions);
        }
    }

    fn deliver(
        &mut self,
        seq: u32,
        au: Vec<u8>,
        key: bool,
        now: Instant,
        actions: &mut VideoActions,
    ) {
        self.expected = Some(seq.wrapping_add(1));
        if self.waiting_key {
            if !key {
                self.recycle_frame_buffer(au);
                self.request_keyframe_throttled(now, true, actions);
                return;
            }
            self.waiting_key = false;
            self.last_kf = None;
        }
        self.fed += 1;
        self.last_delivered_seq = Some(seq);
        actions.push(VideoAction::Decode { seq, au, key });
    }

    pub fn receive_fec(&mut self, bytes: &[u8], now: Instant) -> VideoActions {
        let mut actions = VideoActions::new();
        // [seq u32][flags 0x10|key][parity_idx u16][parts u16][parity_count u8][shard]
        if bytes.len() <= VIDEO_FEC_HEADER_LEN
            || bytes.len() - VIDEO_FEC_HEADER_LEN > VIDEO_FEC_MAX_SHARD_LEN
        {
            return actions;
        }
        let seq = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        let flags = bytes[4];
        if flags & VIDEO_FEC_FLAG == 0 {
            return actions;
        }
        let key = flags & 1 != 0;
        let parity_idx = usize::from(u16::from_le_bytes(bytes[5..7].try_into().unwrap()));
        let parts = usize::from(u16::from_le_bytes(bytes[7..9].try_into().unwrap()));
        let parity_count = usize::from(bytes[9]);
        if !(2..=VIDEO_FEC_MAX_DATA_SHARDS).contains(&parts)
            || parity_count == 0
            || parity_count > VIDEO_FEC_MAX_PARITY_SHARDS
            || parts + parity_count > 255
            || parity_idx >= parity_count
        {
            return actions;
        }

        self.peer_sends_fec = true;
        if self
            .newest
            .is_none_or(|newest| seq_distance(seq, newest) > 0)
        {
            self.newest = Some(seq);
        }
        self.expire_reorder_state(now, &mut actions);
        if self.completed_sequences.contains(&seq) {
            let allow_retry = self.repair_enabled
                && self.expected.is_some_and(|exp| seq_distance(seq, exp) >= 0)
                && !self.reordered.contains_key(&seq);
            if !allow_retry {
                return actions;
            }
        }
        if !(key && self.can_accept_older_key(seq))
            && self
                .expected
                .is_some_and(|expected| seq_distance(seq, expected) < 0)
        {
            self.late += 1;
            return actions;
        }
        if self.waiting_key && !key {
            self.request_keyframe_throttled(now, true, &mut actions);
        }

        let entry = if let Some(entry) = self.fragments.get_mut(&seq) {
            entry
        } else {
            let Some(entry) = self.checkout_fragment(key, parts as u16, now) else {
                return actions;
            };
            self.fragments.entry(seq).or_insert(entry)
        };
        if entry.parts as usize != parts
            || entry.key != key
            || (entry.fec_parity_count != 0 && entry.fec_parity_count as usize != parity_count)
        {
            return actions;
        }
        entry.last_seen = now;
        if !entry.write_fec(parity_idx, parity_count, &bytes[VIDEO_FEC_HEADER_LEN..]) {
            return actions;
        }
        update_hole_exposure(entry, now, self.peer_sends_fec);
        if !try_fec_recover_entry(entry, &mut self.fec_workspace) {
            if self.fragments.len() > 32 {
                self.clear_fragmented_frames();
                if !self.waiting_key {
                    self.note_reference_chain_loss(now, &mut actions);
                }
            }
            return actions;
        }
        let Some(mut entry) = self.fragments.remove(&seq) else {
            return actions;
        };
        self.repair_requests.remove(&seq);
        let joined = entry.finish();
        self.recycle_fragment_entry(entry);
        self.accept_complete_frame(seq, joined, key, now, &mut actions);
        actions
    }

    fn accept_complete_frame(
        &mut self,
        seq: u32,
        au: Vec<u8>,
        key: bool,
        now: Instant,
        actions: &mut VideoActions,
    ) {
        if key {
            self.keyframe_seqs_in_flight.remove(&seq);
            self.keyframe_in_flight_at = Some(now);
        }

        if self.expected.is_none() {
            self.expected = Some(seq);
        }
        let mut expected = self.expected.unwrap_or(seq);
        let mut diff = seq_distance(seq, expected);
        if diff < 0 && key && self.can_accept_older_key(seq) {
            expected = seq;
            self.expected = Some(seq);
            diff = 0;
        }
        if diff >= 0 && self.completed_sequences.insert(seq) {
            if !self.missing_sequences.contains(&seq) {
                self.received += 1;
            }
            self.completed_order.push_back(seq);
            if self.completed_order.len() > 256 {
                if let Some(old) = self.completed_order.pop_front() {
                    self.completed_sequences.remove(&old);
                }
            }
        }
        if diff < 0 {
            self.late += 1;
            self.recycle_frame_buffer(au);
            return;
        }
        if key {
            self.count_missing_video_frames(seq);
            let partial_window = self.partial_window();
            let waiting_key = self.waiting_key;
            let older_partials: Vec<(u32, bool, Duration)> = self
                .fragments
                .iter()
                .filter(|(buffered, _)| seq_distance(**buffered, seq) < 0)
                .map(|(&buffered, entry)| {
                    (
                        buffered,
                        entry.key,
                        now.saturating_duration_since(entry.first_seen),
                    )
                })
                .collect();
            for (buffered, is_key_entry, age) in older_partials {
                if waiting_key
                    && !is_key_entry
                    && (age >= Self::PRUNED_PARTIAL_LOSS_AGE
                        || seq_distance(seq, buffered) > partial_window)
                {
                    self.count_missing_video_frame(buffered);
                }
                if let Some(entry) = self.fragments.remove(&buffered) {
                    self.recycle_fragment_entry(entry);
                }
                if is_key_entry {
                    self.keyframe_seqs_in_flight.remove(&buffered);
                }
            }
        }

        let mut deliver_now = diff == 0 && (key || !self.waiting_key);
        if diff > 0 && key {
            deliver_now = true;
            let superseded: Vec<u32> = self
                .reordered
                .keys()
                .filter(|buffered| seq_distance(**buffered, seq) < 0)
                .copied()
                .collect();
            for buffered in superseded {
                if let Some(entry) = self.reordered.remove(&buffered) {
                    self.recycle_reordered(entry);
                }
            }
        } else if diff > 0 || (self.waiting_key && !key) {
            self.reordered.insert(
                seq,
                ReorderedFrame {
                    au,
                    key,
                    first_seen: now,
                },
            );
            if self.reordered.len() > self.window() && !self.waiting_key {
                if let Some(newest) = self.newest {
                    self.count_missing_video_frames(newest);
                }
                self.note_reference_chain_loss(now, actions);
            }
            return;
        }
        let _ = expected;
        if deliver_now {
            self.deliver(seq, au, key, now, actions);
        }
        while !self.waiting_key {
            let Some(exp) = self.expected else {
                break;
            };
            let Some(entry) = self.reordered.remove(&exp) else {
                break;
            };
            self.deliver(exp, entry.au, entry.key, now, actions);
        }
    }

    pub fn receive(&mut self, bytes: &[u8], now: Instant) -> VideoActions {
        let mut actions = VideoActions::new();
        if bytes.len() < 5 {
            return actions;
        }
        let seq = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let flags = bytes[4];
        if flags & !0x0f != 0 {
            return actions;
        }
        let key = flags & 1 != 0;
        let fragmented = flags & 2 != 0;
        let timestamped = flags & 4 != 0;
        let heartbeat = flags & 8 != 0;
        let mut offset = 5usize;
        let (mut part, mut parts) = (0u16, 1u16);
        if fragmented {
            if bytes.len() < offset + 4 {
                return actions;
            }
            part = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
            parts = u16::from_le_bytes([bytes[offset + 2], bytes[offset + 3]]);
            offset += 4;
            if parts == 0 || part >= parts {
                return actions;
            }
        }
        if timestamped {
            if bytes.len() < offset + 8 {
                return actions;
            }
            offset += 8;
        }
        if self
            .newest
            .is_none_or(|newest| seq_distance(seq, newest) > 0)
        {
            self.newest = Some(seq);
        }
        if heartbeat {
            if bytes.len() != offset {
                return actions;
            }
            if let Some(expected) = self.expected {
                if seq_distance(seq, expected) > 0 {
                    if self.repair_enabled {
                        self.expire_reorder_state(now, &mut actions);
                    } else {
                        self.count_missing_video_frames(seq);
                        if !self.waiting_key {
                            self.note_reference_chain_loss(now, &mut actions);
                        }
                    }
                }
            }
            return actions;
        }
        if bytes.len() <= offset {
            return actions;
        }
        // Fast path: when only this exact in-flight frame exists with no
        // reordered frames, no repair gap, no exposed interior hole, and
        // neither repair nor reorder deadlines have elapsed, expire_reorder_state
        // is guaranteed to be a no-op.
        let skip_expire = self.reordered.is_empty()
            && self.repair_gap.is_none()
            && self.fragments.len() == 1
            && self.expected.is_none_or(|exp| exp == seq)
            && self.newest == Some(seq)
            && self.fragments.get(&seq).is_some_and(|entry| {
                entry.hole_exposed_at.is_none()
                    && now.saturating_duration_since(entry.last_seen) < Self::REPAIR_INITIAL_DELAY
                    && now.saturating_duration_since(entry.first_seen) < Self::REORDER_AGE
            });
        if !skip_expire {
            self.expire_reorder_state(now, &mut actions);
        }

        if self.completed_sequences.contains(&seq) {
            let allow_retry = self.repair_enabled
                && self.expected.is_some_and(|exp| seq_distance(seq, exp) >= 0)
                && !self.reordered.contains_key(&seq);
            if !allow_retry {
                return actions;
            }
        }

        if !(key && self.can_accept_older_key(seq))
            && self
                .expected
                .is_some_and(|expected| seq_distance(seq, expected) < 0)
        {
            self.late += 1;
            return actions;
        }
        if key && parts > 1 {
            self.keyframe_seqs_in_flight.insert(seq);
            self.keyframe_in_flight_at = Some(now);
        }
        if self.waiting_key && !key {
            self.request_keyframe_throttled(now, true, &mut actions);
        }

        let mut au;
        if fragmented {
            if parts == 1 || usize::from(parts) > VIDEO_MAX_TRACKED_PARTS {
                return actions;
            }
            let payload = &bytes[offset..];
            if payload.len() > VIDEO_FRAGMENT_STRIDE {
                return actions;
            }
            let entry = if let Some(entry) = self.fragments.get_mut(&seq) {
                entry
            } else {
                let Some(entry) = self.checkout_fragment(key, parts, now) else {
                    return actions;
                };
                self.fragments.entry(seq).or_insert(entry)
            };
            if entry.parts != parts || entry.key != key {
                return actions;
            }
            entry.last_seen = now;
            entry.write_data(usize::from(part), payload);
            update_hole_exposure(entry, now, self.peer_sends_fec);
            if entry.count < entry.parts
                && (entry.fec_received == 0
                    || !try_fec_recover_entry(entry, &mut self.fec_workspace))
            {
                if self.fragments.len() > 32 {
                    self.clear_fragmented_frames();
                    if !self.waiting_key {
                        self.note_reference_chain_loss(now, &mut actions);
                    }
                }
                return actions;
            }
            if entry.count < entry.parts {
                return actions;
            }
            let Some(mut entry) = self.fragments.remove(&seq) else {
                return actions;
            };
            self.repair_requests.remove(&seq);
            au = entry.finish();
            self.recycle_fragment_entry(entry);
        } else {
            au = self.checkout_frame_buffer(bytes.len() - offset);
            au.clear();
            au.extend_from_slice(&bytes[offset..]);
        }

        self.accept_complete_frame(seq, au, key, now, &mut actions);
        actions
    }
}

fn update_hole_exposure(entry: &mut FragmentedFrame, now: Instant, peer_sends_fec: bool) {
    let highest = usize::from(entry.highest_part);
    if entry.count == 0 || highest < 3 {
        entry.hole_exposed_at = None;
        return;
    }
    // `highest_part` is a received fragment, so the inclusive span below it
    // minus the unique received count is exactly the number of interior holes.
    let interior_missing = highest + 1 - usize::from(entry.count);
    if interior_missing == 0 {
        entry.hole_exposed_at = None;
        return;
    }
    if entry.fec_parity_count == 0 && !(entry.key && peer_sends_fec) {
        if entry.hole_exposed_at.is_none() {
            entry.hole_exposed_at = Some(now);
        }
        return;
    }
    let fec_allowance = usize::from(entry.fec_parity_count).max(if entry.key { 3 } else { 0 });
    if interior_missing > fec_allowance {
        if entry.hole_exposed_at.is_none() {
            entry.hole_exposed_at = Some(now);
        }
    } else {
        entry.hole_exposed_at = None;
    }
}

fn xor_mul_flat_row(
    rows: &mut [u8],
    target_row: usize,
    source_row: usize,
    stride: usize,
    coef: u8,
) {
    if target_row == source_row {
        return;
    }
    let source_start = source_row * stride;
    let target_start = target_row * stride;
    if target_row < source_row {
        let (target_half, source_half) = rows.split_at_mut(source_start);
        gf256_xor_mul(
            &mut target_half[target_start..target_start + stride],
            &source_half[..stride],
            coef,
        );
    } else {
        let (source_half, target_half) = rows.split_at_mut(target_start);
        gf256_xor_mul(
            &mut target_half[..stride],
            &source_half[source_start..source_start + stride],
            coef,
        );
    }
}

fn try_fec_recover_entry(entry: &mut FragmentedFrame, workspace: &mut FecWorkspace) -> bool {
    let parts = usize::from(entry.parts);
    let missing_count = parts - usize::from(entry.count);
    if missing_count == 0 {
        return true;
    }
    if entry.fec_parity_count == 0 || usize::from(entry.fec_received) < missing_count {
        return false;
    }
    let parity_count = usize::from(entry.fec_parity_count);
    workspace.missing.clear();
    workspace
        .missing
        .extend((0..parts).filter(|part| !entry.has_part(*part)));
    let recovery_count = workspace.missing.len();
    if recovery_count > VIDEO_FEC_MAX_PARITY_SHARDS {
        return false;
    }
    workspace.parity_rows.clear();
    for index in 0..parity_count {
        let len = usize::from(entry.fec_lengths[index]);
        if len != 0 {
            workspace
                .parity_rows
                .push((index, index * VIDEO_FEC_MAX_SHARD_LEN, len));
            if workspace.parity_rows.len() == recovery_count {
                break;
            }
        }
    }
    if workspace.parity_rows.len() < recovery_count {
        return false;
    }
    let shard_len = workspace.parity_rows[0].2;
    if !(2..=VIDEO_FEC_MAX_SHARD_LEN).contains(&shard_len) {
        return false;
    }
    if workspace
        .parity_rows
        .iter()
        .any(|(_, _, len)| *len != shard_len)
    {
        return false;
    }
    for part in 0..parts {
        if entry.has_part(part) && 2 + usize::from(entry.part_lengths[part]) > shard_len {
            return false;
        }
    }

    workspace.matrix.clear();
    workspace.matrix.resize(recovery_count * recovery_count, 0);
    workspace.rhs.clear();
    workspace.rhs.resize(recovery_count * shard_len, 0);

    for row in 0..recovery_count {
        let (parity_idx, parity_start, parity_len) = workspace.parity_rows[row];
        let row_bytes = &mut workspace.rhs[row * shard_len..(row + 1) * shard_len];
        row_bytes.copy_from_slice(&entry.fec_storage[parity_start..parity_start + parity_len]);
        for (column, missing_idx) in workspace.missing.iter().enumerate() {
            workspace.matrix[row * recovery_count + column] =
                cauchy_coef(parity_idx, *missing_idx, parity_count);
        }
    }

    let nibble_tables = gf256_nibble_tables();
    #[cfg(target_arch = "x86_64")]
    let use_avx512bw = std::arch::is_x86_feature_detected!("avx512bw");
    #[cfg(target_arch = "x86_64")]
    let use_avx2 = !use_avx512bw && std::arch::is_x86_feature_detected!("avx2");
    #[cfg(target_arch = "x86_64")]
    let use_ssse3 = !use_avx512bw && !use_avx2 && std::arch::is_x86_feature_detected!("ssse3");

    let mut row_coefs = [0u8; VIDEO_FEC_MAX_PARITY_SHARDS];
    for data_idx in 0..parts {
        if !entry.has_part(data_idx) {
            continue;
        }
        let len = usize::from(entry.part_lengths[data_idx]);
        let len_bytes = (len as u16).to_le_bytes();
        let start = data_idx * VIDEO_FRAGMENT_STRIDE;
        let chunk = &entry.storage[start..start + len];
        for (row, slot) in row_coefs.iter_mut().enumerate().take(recovery_count) {
            let parity_idx = workspace.parity_rows[row].0;
            let coef = cauchy_coef(parity_idx, data_idx, parity_count);
            *slot = coef;
            let table = &nibble_tables[usize::from(coef)];
            let row_base = row * shard_len;
            workspace.rhs[row_base] ^= gf256_mul_via_table(table, len_bytes[0]);
            workspace.rhs[row_base + 1] ^= gf256_mul_via_table(table, len_bytes[1]);
        }

        let mut row = 0;
        while row + 4 <= recovery_count {
            let base = row * shard_len;
            let group = &mut workspace.rhs[base..base + 4 * shard_len];
            let (r0, rest) = group.split_at_mut(shard_len);
            let (r1, rest) = rest.split_at_mut(shard_len);
            let (r2, r3) = rest.split_at_mut(shard_len);
            let d0 = &mut r0[2..2 + len];
            let d1 = &mut r1[2..2 + len];
            let d2 = &mut r2[2..2 + len];
            let d3 = &mut r3[2..2 + len];
            let tables = [
                &nibble_tables[usize::from(row_coefs[row])],
                &nibble_tables[usize::from(row_coefs[row + 1])],
                &nibble_tables[usize::from(row_coefs[row + 2])],
                &nibble_tables[usize::from(row_coefs[row + 3])],
            ];
            #[cfg(target_arch = "x86_64")]
            {
                if use_avx512bw {
                    unsafe { gf256_xor_mul_4_avx512bw(d0, d1, d2, d3, chunk, tables) };
                    row += 4;
                    continue;
                }
                if use_avx2 {
                    unsafe { gf256_xor_mul_4_avx2(d0, d1, d2, d3, chunk, tables) };
                    row += 4;
                    continue;
                }
                if use_ssse3 {
                    unsafe { gf256_xor_mul_4_ssse3(d0, d1, d2, d3, chunk, tables) };
                    row += 4;
                    continue;
                }
            }
            #[cfg(target_arch = "aarch64")]
            {
                unsafe { gf256_xor_mul_4_neon(d0, d1, d2, d3, chunk, tables) };
                row += 4;
                continue;
            }
            #[allow(unreachable_code)]
            {
                gf256_xor_mul_scalar(d0, chunk, tables[0]);
                gf256_xor_mul_scalar(d1, chunk, tables[1]);
                gf256_xor_mul_scalar(d2, chunk, tables[2]);
                gf256_xor_mul_scalar(d3, chunk, tables[3]);
                row += 4;
            }
        }

        while row < recovery_count {
            let coef = row_coefs[row];
            if coef != 0 {
                let row_base = row * shard_len;
                let dst = &mut workspace.rhs[row_base + 2..row_base + 2 + len];
                if coef == 1 {
                    for (d, s) in dst.iter_mut().zip(chunk) {
                        *d ^= *s;
                    }
                } else {
                    let table = &nibble_tables[usize::from(coef)];
                    #[cfg(target_arch = "x86_64")]
                    {
                        if use_avx512bw {
                            unsafe { gf256_xor_mul_avx512bw(dst, chunk, table) };
                            row += 1;
                            continue;
                        }
                        if use_avx2 {
                            unsafe { gf256_xor_mul_avx2(dst, chunk, table) };
                            row += 1;
                            continue;
                        }
                        if use_ssse3 {
                            unsafe { gf256_xor_mul_ssse3(dst, chunk, table) };
                            row += 1;
                            continue;
                        }
                    }
                    #[cfg(target_arch = "aarch64")]
                    {
                        unsafe { gf256_xor_mul_neon(dst, chunk, table) };
                        row += 1;
                        continue;
                    }
                    #[allow(unreachable_code)]
                    gf256_xor_mul_scalar(dst, chunk, table);
                }
            }
            row += 1;
        }
    }

    for column in 0..recovery_count {
        let mut pivot_row = None;
        for row in column..recovery_count {
            if workspace.matrix[row * recovery_count + column] != 0 {
                pivot_row = Some(row);
                break;
            }
        }
        let Some(pivot_row) = pivot_row else {
            return false;
        };
        if pivot_row != column {
            for index in 0..recovery_count {
                workspace.matrix.swap(
                    pivot_row * recovery_count + index,
                    column * recovery_count + index,
                );
            }
            for index in 0..shard_len {
                workspace
                    .rhs
                    .swap(pivot_row * shard_len + index, column * shard_len + index);
            }
        }
        let inverse_pivot = gf256_inv(workspace.matrix[column * recovery_count + column]);
        if inverse_pivot != 1 {
            for index in column..recovery_count {
                let offset = column * recovery_count + index;
                workspace.matrix[offset] = gf256_mul(workspace.matrix[offset], inverse_pivot);
            }
            xor_mul_in_place(
                &mut workspace.rhs[column * shard_len..(column + 1) * shard_len],
                inverse_pivot,
            );
        }
        for row in 0..recovery_count {
            if row == column {
                continue;
            }
            let factor = workspace.matrix[row * recovery_count + column];
            if factor == 0 {
                continue;
            }
            for index in column..recovery_count {
                let source = workspace.matrix[column * recovery_count + index];
                let target = row * recovery_count + index;
                workspace.matrix[target] ^= gf256_mul(factor, source);
            }
            xor_mul_flat_row(&mut workspace.rhs, row, column, shard_len, factor);
        }
    }

    for row in 0..recovery_count {
        let base = row * shard_len;
        let len = usize::from(u16::from_le_bytes([
            workspace.rhs[base],
            workspace.rhs[base + 1],
        ]));
        if len > VIDEO_FRAGMENT_STRIDE || 2 + len > shard_len {
            return false;
        }
    }
    for (row, missing_idx) in workspace.missing.iter().enumerate() {
        let base = row * shard_len;
        let len = usize::from(u16::from_le_bytes([
            workspace.rhs[base],
            workspace.rhs[base + 1],
        ]));
        entry.write_data(*missing_idx, &workspace.rhs[base + 2..base + 2 + len]);
    }
    entry.count == entry.parts
}

fn seq_distance(newer: u32, older: u32) -> i32 {
    newer.wrapping_sub(older) as i32
}

#[cfg(test)]
#[path = "session_handshake_tests.rs"]
mod handshake_wire_tests;

#[cfg(test)]
#[path = "session_recovery_tests.rs"]
mod recovery_wire_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn repeated_submission_faults_keep_one_log_and_the_error() {
        let t0 = Instant::now();
        let output = std::sync::Mutex::new(DecoderOutput::default());
        let (sender, receiver) = async_channel::unbounded();
        let events = SessionEvents {
            session_id: 1,
            sender,
        };
        let message = "VideoToolbox rejected a frame (-12909)";
        for _ in 0..2 {
            record_decoder_fault(&output, &events, message.into());
        }
        let mut recovery = VideoRecovery::new(t0);
        let mut video = VideoReassembler::new(true);
        video.begin(t0);
        recovery.maintain(
            &mut video,
            &mut output.lock().unwrap(),
            t0 + Duration::from_millis(10),
        );
        assert!(recovery.fault);
        assert_eq!(output.lock().unwrap().last_error.as_deref(), Some(message));
        assert!(
            matches!(receiver.try_recv().unwrap(), AppEvent::Session { event: Event::Log(error), .. } if error == message)
        );
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn standalone_reassembler_has_a_bounded_default_request_budget() {
        let t0 = Instant::now();
        let mut video = VideoReassembler::new(false);
        let mut requests = video.begin(t0).len();
        for ms in (10..8_000).step_by(10) {
            requests += video.on_decoder_fault(t0 + Duration::from_millis(ms)).len();
            requests += video.poll(t0 + Duration::from_millis(ms)).len();
        }
        assert_eq!(requests, 8);
    }

    use super::*;

    fn test_host_hello(codecs: &[&str]) -> String {
        serde_json::json!({
            "type": "hello",
            "sessionId": "test-session",
            "host": {
                "hostName": "test-host",
                "platform": "macos",
                "version": "test",
                "displays": [],
                "remoteInput": true,
                "udpTransport": true,
                "viewer": { "mayControl": true },
                "capabilities": {
                    "protocolVersion": 2,
                    "codecs": codecs,
                    "displays": [],
                    "systemAudio": false,
                    "binaryWebSocketInput": true
                }
            }
        })
        .to_string()
    }

    async fn answer_udp_hello(
        socket: UdpSocket,
        token: u64,
        mut stop: watch::Receiver<bool>,
        input_tx: tokio::sync::mpsc::UnboundedSender<()>,
    ) {
        let mut buf = [0_u8; 1024];
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                received = socket.recv_from(&mut buf) => {
                    let Ok((len, peer)) = received else { break };
                    if let Some((header, _)) = decode_udp_packet(&buf[..len])
                        && header.token == token
                    {
                        if header.kind == UdpPacketKind::Hello {
                            let ack = encode_udp_packet(
                                UdpPacketKind::HelloAck,
                                header.flags & UDP_CAP_VIDEO_FEC,
                                token,
                                &[],
                            );
                            let _ = socket.send_to(&ack, peer).await;
                        }
                        if header.kind == UdpPacketKind::Input {
                            let _ = input_tx.send(());
                        }
                    }
                }
            }
        }
    }

    async fn exercise_fresh_start(prestarted: bool) {
        const TOKEN: u64 = 0x0102_0304_0506_0708;
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_port = udp.local_addr().unwrap().port();
        let (udp_stop, udp_stop_rx) = watch::channel(false);
        let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel();
        let udp_task = tokio::spawn(answer_udp_hello(udp, TOKEN, udp_stop_rx, input_tx));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(
                stream,
                |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 response: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    let query: HashMap<_, _> = url::form_urlencoded::parse(
                        request.uri().query().unwrap_or_default().as_bytes(),
                    ).into_owned().collect();
                    assert_eq!(query.get("udp").map(String::as_str), Some("1"));
                    // Clients with AV1 hardware decode append "av1" after the preferred codec.
                    let codecs: Vec<_> = query["codecs"].split(',').collect();
                    assert_eq!(codecs.first(), Some(&"h264"));
                    assert!(!codecs.contains(&"hevc"), "a failed decoder must stay out of the query offer");
                    assert_eq!(query.get("audio").map(String::as_str), Some("1"));
                    assert_eq!(query.get("maxFps").map(String::as_str), Some("30"));
                    assert_eq!(query.get("maxBitrateKbps").map(String::as_str), Some("500"));
                    Ok(response)
                },
            ).await.unwrap();
            let first = tokio::time::timeout(Duration::from_secs(1), ws.next())
                .await
                .expect("pipelined udp-start before hello")
                .expect("websocket stream ended")
                .expect("websocket read failed");
            let Message::Text(first_text) = first else {
                panic!("first client message was not text");
            };
            first_tx
                .send(serde_json::from_str::<serde_json::Value>(&first_text).unwrap())
                .map_err(|_| ())
                .unwrap();
            let ready = serde_json::json!({
                "type": "udp-ready", "address": "127.0.0.1", "port": udp_port,
                "token": format!("{TOKEN:016x}"), "codec": "h264", "audio": false
            });
            let mut hello: serde_json::Value =
                serde_json::from_str(&test_host_hello(&["h264"])).unwrap();
            if prestarted {
                hello["udp"] = ready.clone();
            }
            ws.send(Message::Text(hello.to_string().into()))
                .await
                .unwrap();
            // A modern agent also answers the compatibility start with the
            // existing ready payload. An older host sends only this follow-up.
            ws.send(Message::Text(ready.to_string().into()))
                .await
                .unwrap();
            while let Some(message) = ws.next().await {
                match message.unwrap() {
                    Message::Text(text) => {
                        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                        assert_ne!(
                            value["type"], "udp-start",
                            "fresh hello must not cause another start"
                        );
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });

        let endpoint = Endpoint::parse(&format!("http://{addr}"), true).unwrap();
        let (event_tx, event_rx) = async_channel::unbounded();
        let events = SessionEvents {
            session_id: 77,
            sender: event_tx,
        };
        let (command_tx, command_rx) = async_channel::bounded(8);
        let input_command_tx = command_tx.clone();
        let input_ready_listener = tokio::spawn(async move {
            while let Ok(AppEvent::Session { event, .. }) = event_rx.recv().await {
                if matches!(event, Event::InputReady) {
                    let _ = input_command_tx.send(Command::Input(vec![1, 0])).await;
                    break;
                }
            }
        });
        let input_seen = Arc::new(AtomicBool::new(false));
        let disconnect_command_tx = command_tx.clone();
        let input_seen_observer = input_seen.clone();
        let input_observer = tokio::spawn(async move {
            if tokio::time::timeout(Duration::from_secs(1), input_rx.recv())
                .await
                .ok()
                .flatten()
                .is_some()
            {
                input_seen_observer.store(true, Ordering::Release);
                let _ = disconnect_command_tx.send(Command::Disconnect).await;
            }
        });
        let mut gamepad_task = SessionTask(None);
        let mut failed = FailedCodecs::default();
        failed.record(Codec::Hevc);
        let settings = HostSettings {
            codec: Some("h264".into()),
            max_fps: Some(30),
            max_bitrate_kbps: Some(500),
            ..Default::default()
        };
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            connect_once(
                &endpoint,
                &events,
                &settings,
                &command_rx,
                &mut gamepad_task,
                &mut failed,
                &mut ResumeState::default(),
                1,
                SIGNALING_STAGE_TIMEOUT,
                UDP_HANDSHAKE_TIMEOUT,
            ),
        )
        .await
        .expect("connect_once should finish after disconnect")
        .unwrap();
        assert_eq!(result, "Disconnected");
        assert!(
            input_seen.load(Ordering::Acquire),
            "input must reach the UDP endpoint after InputReady"
        );
        input_observer.abort();

        let first = first_rx.await.unwrap();
        assert_eq!(first["type"], "udp-start");
        assert_eq!(first["audio"], true);
        assert_eq!(first["maxFps"], 30);
        assert_eq!(first["maxBitrateKbps"], 500);
        assert_eq!(first["codecs"][0], "h264");
        assert!(
            !first["codecs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|codec| codec == "hevc"),
            "a decoder fault from the previous attempt must stay out of the pipelined offer"
        );
        input_ready_listener.abort();
        let _ = udp_stop.send(true);
        tokio::time::timeout(Duration::from_secs(1), udp_task)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server should observe the client close")
            .unwrap();
    }

    // A resume-capable agent predates idempotent udp-start. Sending that
    // message to its resumed socket would close the existing media session.
    async fn exercise_control_resume(accept_resume: bool, failed_codec: bool) {
        const TOKEN: u64 = 0x0102_0304_0506_0708;
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_port = udp.local_addr().unwrap().port();
        let (udp_stop, udp_stop_rx) = watch::channel(false);
        let (input_tx, _) = tokio::sync::mpsc::unbounded_channel();
        let udp_task = tokio::spawn(answer_udp_hello(udp, TOKEN, udp_stop_rx, input_tx));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(
                stream,
                move |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                      response: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    let query = request.uri().query().unwrap_or_default();
                    assert_eq!(query.contains("resume=0102030405060708"), !failed_codec);
                    Ok(response)
                },
            ).await.unwrap();
            if !failed_codec {
                assert!(
                    tokio::time::timeout(Duration::from_millis(40), ws.next())
                        .await
                        .is_err(),
                    "a resume attempt must wait for the host response"
                );
            }
            let ready = serde_json::json!({
                "type": if accept_resume { "udp-resumed" } else { "udp-ready" },
                "address": "127.0.0.1", "port": udp_port,
                "token": format!("{TOKEN:016x}"), "codec": "h264", "audio": false
            });
            if !accept_resume {
                ws.send(Message::Text(test_host_hello(&["h264"]).into()))
                    .await
                    .unwrap();
                let start = ws.next().await.unwrap().unwrap();
                let Message::Text(start) = start else {
                    panic!("expected fallback start")
                };
                let start: serde_json::Value = serde_json::from_str(&start).unwrap();
                assert_eq!(start["type"], "udp-start");
                assert!(
                    !start["codecs"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|c| c == "hevc")
                        || !failed_codec
                );
            }
            ws.send(Message::Text(ready.to_string().into()))
                .await
                .unwrap();
            while let Some(message) = ws.next().await {
                match message.unwrap() {
                    Message::Text(text) => {
                        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                        assert_ne!(
                            value["type"], "udp-start",
                            "second start destroys old-agent resume"
                        );
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });
        let endpoint = Endpoint::parse(&format!("http://{addr}"), true).unwrap();
        let (event_tx, event_rx) = async_channel::unbounded();
        let events = SessionEvents {
            session_id: 78,
            sender: event_tx,
        };
        let (command_tx, command_rx) = async_channel::bounded(8);
        let disconnect = tokio::spawn(async move {
            while let Ok(AppEvent::Session { event, .. }) = event_rx.recv().await {
                if matches!(event, Event::InputReady) {
                    command_tx.send(Command::Disconnect).await.unwrap();
                    return;
                }
            }
        });
        let ServerMessage::Hello { host, .. } =
            serde_json::from_str(&test_host_hello(&["h264"])).unwrap()
        else {
            unreachable!()
        };
        let mut resume = ResumeState {
            token: Some(format!("{TOKEN:016x}")),
            host: Some(host),
            gamepad_sequence: Arc::new(AtomicU8::new(47)),
            critical_input_sequence: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        };
        let mut failed = FailedCodecs::default();
        if failed_codec {
            failed.record(Codec::Hevc);
        }
        let mut gamepad = SessionTask(None);
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            connect_once(
                &endpoint,
                &events,
                &HostSettings::default(),
                &command_rx,
                &mut gamepad,
                &mut failed,
                &mut resume,
                1,
                SIGNALING_STAGE_TIMEOUT,
                UDP_HANDSHAKE_TIMEOUT,
            ),
        )
        .await
        .expect("resume or fallback completes")
        .unwrap();
        assert_eq!(result, "Disconnected");
        assert_eq!(resume.token.as_deref(), Some("0102030405060708"));
        assert_eq!(
            resume.gamepad_sequence.load(Ordering::Relaxed),
            if accept_resume { 47 } else { 0 }
        );
        assert!(
            gamepad.0.is_none(),
            "old sender must be joined before retry"
        );
        disconnect.await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .unwrap()
            .unwrap();
        let _ = udp_stop.send(true);
        udp_task.await.unwrap();
    }

    #[tokio::test]
    async fn old_agent_control_resume_never_receives_udp_start() {
        exercise_control_resume(true, false).await;
    }

    #[tokio::test]
    async fn failed_resume_sends_one_fallback_start_after_hello() {
        exercise_control_resume(false, false).await;
    }

    #[tokio::test]
    async fn codec_recovery_skips_resume_and_pipelines_filtered_offer() {
        exercise_control_resume(false, true).await;
    }

    // Wire peer only. It models host sequence admission and the advertised
    // kind-21 release boundary, without creating an OS input controller.
    #[derive(Default)]
    struct ResumeInputPeer {
        next: u32,
        pending: std::collections::BTreeMap<u32, Vec<u8>>,
        applied: Vec<Vec<u8>>,
    }

    impl ResumeInputPeer {
        fn input(&mut self, payload: &[u8]) {
            assert_eq!(payload[0], 20);
            let sequence = u32::from_le_bytes(payload[1..5].try_into().unwrap());
            if sequence < self.next {
                return;
            }
            self.pending
                .entry(sequence)
                .or_insert_with(|| payload[5..].to_vec());
            while let Some(payload) = self.pending.remove(&self.next) {
                self.applied.push(payload);
                self.next += 1;
            }
        }

        fn recover(&mut self, payload: &[u8]) {
            assert_eq!(
                payload[0], 21,
                "resume must send a reliable release boundary"
            );
            assert_eq!(payload.len(), 5);
            let sequence = u32::from_le_bytes(payload[1..5].try_into().unwrap());
            assert_eq!(
                sequence, 2,
                "the boundary follows every allocated old event"
            );
            assert!(sequence >= self.next);
            self.pending.retain(|&seq, _| seq > sequence);
            self.next = sequence;
            let mut release = vec![20];
            release.extend_from_slice(&sequence.to_le_bytes());
            release.push(7);
            self.input(&release);
        }
    }

    async fn exercise_critical_input_resume(
        sequenced: bool,
        recovery: bool,
        prestarted: bool,
        reject_resume: bool,
        connected_keyframe: bool,
    ) {
        const TOKEN: u64 = 0x0102_0304_0506_0708;
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_port = udp.local_addr().unwrap().port();
        let (packet_tx, mut packets) = tokio::sync::mpsc::unbounded_channel();
        let udp_task = tokio::spawn(async move {
            let mut buf = [0; 2048];
            while let Ok((len, peer)) = udp.recv_from(&mut buf).await {
                let Some((header, payload)) = decode_udp_packet(&buf[..len]) else {
                    continue;
                };
                if header.kind == UdpPacketKind::Hello {
                    udp.send_to(
                        &encode_udp_packet(
                            UdpPacketKind::HelloAck,
                            if connected_keyframe {
                                header.flags & UDP_CAP_CONNECTED_KEYFRAME
                            } else {
                                0
                            },
                            header.token,
                            &[],
                        ),
                        peer,
                    )
                    .await
                    .unwrap();
                }
                if packet_tx
                    .send((header.kind, header.token, payload.to_vec()))
                    .is_err()
                {
                    break;
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let down_a = encode_key(true, false, "KeyA", "a").unwrap();
        let down_b = encode_key(true, false, "KeyB", "b").unwrap();
        let down_c = encode_key(true, false, "KeyC", "c").unwrap();
        let expected_a = down_a.clone();
        let expected_c = down_c.clone();
        let server = tokio::spawn(async move {
            let mut host = ResumeInputPeer::default();
            let mut late_packet = Vec::new();
            for attempt in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_hdr_async(
                    stream,
                    move |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                          response| {
                        let query: HashMap<_, _> = url::form_urlencoded::parse(
                            request.uri().query().unwrap_or_default().as_bytes(),
                        )
                        .into_owned()
                        .collect();
                        assert_eq!(query.get("maxFps").map(String::as_str), Some("30"));
                        assert_eq!(query.get("maxBitrateKbps").map(String::as_str), Some("500"));
                        let has_resume = request
                            .uri()
                            .query()
                            .unwrap_or_default()
                            .contains("resume=0102030405060708");
                        assert_eq!(
                            has_resume,
                            attempt == 1 && (!sequenced || recovery),
                            "sequenced hosts without recovery need a fresh session"
                        );
                        Ok(response)
                    },
                )
                .await
                .unwrap();
                let attempted_resume = attempt == 1 && (!sequenced || recovery);
                let resumed = attempted_resume && !reject_resume;
                let token = if attempt == 1 && !resumed {
                    TOKEN + 1
                } else {
                    TOKEN
                };
                if attempted_resume {
                    assert!(
                        tokio::time::timeout(Duration::from_millis(30), ws.next())
                            .await
                            .is_err(),
                        "no eager start while a resume response is pending"
                    );
                } else {
                    let start = ws.next().await.unwrap().unwrap().into_text().unwrap();
                    let start: serde_json::Value = serde_json::from_str(&start).unwrap();
                    assert_eq!(start["type"], "udp-start");
                    assert_eq!(start["maxFps"], 30, "caps precede readiness and InputReady");
                    assert_eq!(start["maxBitrateKbps"], 500);
                }
                let ready = serde_json::json!({"type": if resumed { "udp-resumed" } else { "udp-ready" },
                    "address":"127.0.0.1", "port":udp_port, "token":format!("{token:016x}"),
                    "codec":"h264", "audio":false});
                if !resumed {
                    let mut hello: serde_json::Value =
                        serde_json::from_str(&test_host_hello(&["h264"])).unwrap();
                    hello["host"]["capabilities"]["sequencedInput"] = sequenced.into();
                    hello["host"]["capabilities"]["sequencedInputRecovery"] = recovery.into();
                    if prestarted {
                        hello["udp"] = ready.clone();
                    }
                    ws.send(Message::Text(hello.to_string().into()))
                        .await
                        .unwrap();
                    if attempted_resume && !prestarted {
                        let fallback = ws.next().await.unwrap().unwrap().into_text().unwrap();
                        assert_eq!(
                            serde_json::from_str::<serde_json::Value>(&fallback).unwrap()["type"],
                            "udp-start"
                        );
                    }
                    host = ResumeInputPeer::default();
                }
                // A fresh eager compatibility start receives the same readiness.
                // A rejected resume with embedded readiness sends no fallback start.
                if resumed || !prestarted || !attempted_resume {
                    ws.send(Message::Text(ready.to_string().into()))
                        .await
                        .unwrap();
                }
                let boundary = if resumed && recovery {
                    let marker = ws.next().await.unwrap().unwrap();
                    let Message::Binary(marker) = marker else {
                        panic!("expected a reliable binary recovery marker")
                    };
                    assert_eq!(
                        u32::from_le_bytes(marker[1..5].try_into().unwrap()),
                        2,
                        "resume must continue beyond both old critical events"
                    );
                    assert_eq!(
                        marker[0], 21,
                        "resume must send a reliable release boundary before new input"
                    );
                    Some(marker)
                } else {
                    None
                };
                let count = if attempt == 0 { 2 } else { 1 };
                let mut wire = Vec::new();
                for _ in 0..count {
                    let message = ws.next().await.unwrap().unwrap();
                    let Message::Binary(payload) = message else {
                        panic!("expected binary critical input")
                    };
                    wire.push(payload.to_vec());
                }
                if attempt == 0 {
                    if sequenced {
                        host.input(&wire[0]);
                        assert_eq!(host.next, 1);
                        assert_eq!(host.applied, [expected_a.clone()]);
                        late_packet = wire[1].clone();
                        assert_eq!(u32::from_le_bytes(late_packet[1..5].try_into().unwrap()), 1);
                        // Both copies of event 1 fail admission at the old host.
                        // Reading its WS frame models a write buffered before loss.
                        while let Some((kind, _, bytes)) = packets.recv().await {
                            if kind == UdpPacketKind::Input && bytes == late_packet {
                                late_packet = bytes;
                                break;
                            }
                        }
                    } else {
                        assert_eq!(wire[0], expected_a);
                    }
                    ws.close(None).await.unwrap();
                } else {
                    // A fresh viewer decoder still requests an IDR on resume.
                    let mut idr = false;
                    let mut udp_input = None;
                    while !idr || (sequenced && udp_input.is_none()) {
                        let received = if connected_keyframe {
                            tokio::time::timeout(Duration::from_millis(500), packets.recv()).await
                                .expect("resumed decoder must request an IDR before startup grace expires")
                        } else {
                            packets.recv().await
                        };
                        let (kind, packet_token, bytes) = received.unwrap();
                        if packet_token != token {
                            continue;
                        }
                        idr |= kind == UdpPacketKind::KeyframeReq;
                        if kind == UdpPacketKind::Input && bytes == wire[0] {
                            udp_input = Some(bytes);
                        }
                    }
                    if sequenced {
                        if let Some(boundary) = boundary {
                            // Delay WS admission until new UDP input has overtaken it.
                            host.input(udp_input.as_deref().unwrap());
                            assert_eq!(host.next, 1, "lost old event leaves a gap");
                            assert_eq!(
                                host.applied,
                                [expected_a.clone()],
                                "UDP cannot pass the boundary"
                            );
                            host.recover(&boundary);
                            assert_eq!(
                                host.applied,
                                [expected_a.clone(), vec![7], expected_c.clone()]
                            );
                            let before = host.applied.clone();
                            host.input(&late_packet);
                            host.input(&wire[0]);
                            assert_eq!(
                                host.applied, before,
                                "late old UDP and duplicate new input must be rejected"
                            );
                            assert_eq!(host.next, 4);
                        } else {
                            assert_ne!(
                                token, TOKEN,
                                "fresh fallback must replace the old UDP token"
                            );
                            // The old packet cannot enter this token's input controller.
                            assert_eq!(u32::from_le_bytes(wire[0][1..5].try_into().unwrap()), 0);
                            host.input(&wire[0]);
                            assert_eq!(host.applied, [expected_c.clone()]);
                        }
                    } else {
                        assert_eq!(wire[0], expected_c);
                    }
                    ws.send(Message::Text(
                        serde_json::json!({"type":"end", "reason":"test complete"})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                }
            }
        });
        let endpoint = Endpoint::parse(&format!("http://{addr}"), true).unwrap();
        let mut resume = ResumeState::default();
        let mut failed = FailedCodecs::default();
        for attempt in 0..2 {
            let (event_tx, event_rx) = async_channel::unbounded();
            let events = SessionEvents {
                session_id: 79,
                sender: event_tx,
            };
            let (command_tx, command_rx) = async_channel::bounded(8);
            let inputs = if attempt == 0 {
                vec![down_a.clone(), down_b.clone()]
            } else {
                vec![down_c.clone()]
            };
            let input_task = tokio::spawn(async move {
                while let Ok(AppEvent::Session { event, .. }) = event_rx.recv().await {
                    if matches!(event, Event::InputReady) {
                        for payload in &inputs {
                            command_tx
                                .send(Command::Input(payload.clone()))
                                .await
                                .unwrap()
                        }
                        // Keep the command channel open until connect_once ends.
                        std::future::pending::<()>().await;
                    }
                }
            });
            let mut gamepad = SessionTask(None);
            let result = tokio::time::timeout(
                Duration::from_secs(3),
                connect_once(
                    &endpoint,
                    &events,
                    &HostSettings {
                        max_fps: Some(30),
                        max_bitrate_kbps: Some(500),
                        ..Default::default()
                    },
                    &command_rx,
                    &mut gamepad,
                    &mut failed,
                    &mut resume,
                    attempt + 1,
                    SIGNALING_STAGE_TIMEOUT,
                    UDP_HANDSHAKE_TIMEOUT,
                ),
            )
            .await;
            input_task.abort();
            let _ = input_task.await;
            gamepad.stop().await;
            let result = result.expect("critical-input reconnect must complete");
            if attempt == 0 {
                assert!(result.is_err())
            } else {
                assert_eq!(result.unwrap(), "test complete")
            }
        }
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .unwrap()
            .unwrap();
        udp_task.abort();
        let _ = udp_task.await;
    }

    #[tokio::test]
    async fn negotiated_keyframe_resume_preserves_immediate_idr_and_input_boundary() {
        exercise_critical_input_resume(true, true, true, false, true).await;
    }

    #[tokio::test]
    async fn critical_input_resume_recovers_lost_event_and_rejects_late_udp() {
        exercise_critical_input_resume(true, true, false, false, false).await;
    }

    #[tokio::test]
    async fn critical_input_resume_uses_fresh_session_without_host_recovery() {
        exercise_critical_input_resume(true, false, false, false, false).await;
    }

    #[tokio::test]
    async fn critical_input_resume_keeps_older_unsequenced_hosts_working() {
        exercise_critical_input_resume(false, false, false, false, false).await;
    }

    #[tokio::test]
    async fn prestart_critical_input_resume_preserves_recovery_boundary_and_counter() {
        exercise_critical_input_resume(true, true, true, false, false).await;
    }

    #[tokio::test]
    async fn prestart_critical_input_without_recovery_uses_new_token_and_sequence_zero() {
        exercise_critical_input_resume(true, false, true, false, false).await;
    }

    #[tokio::test]
    async fn prestart_rejected_resume_uses_embedded_ready_without_a_fallback_start() {
        exercise_critical_input_resume(true, true, true, true, false).await;
    }

    #[tokio::test]
    async fn critical_input_resume_cancellation_closes_socket_before_input_ready() {
        const TOKEN: u64 = 0x0102_0304_0506_0708;
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_port = udp.local_addr().unwrap().port();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::Text(serde_json::json!({"type":"udp-resumed", "address":"127.0.0.1", "port":udp_port, "token":format!("{TOKEN:016x}"), "codec":"h264", "audio":false}).to_string().into())).await.unwrap();
            let marker = ws.next().await.unwrap().unwrap();
            assert_eq!(marker, Message::Binary(vec![21, 47, 0, 0, 0].into()));
            let mut buf = [0; 128];
            let (len, _) = udp.recv_from(&mut buf).await.unwrap();
            let (header, _) = decode_udp_packet(&buf[..len]).unwrap();
            assert_eq!(header.kind, UdpPacketKind::Hello);
            // Withhold HelloAck so cancellation happens before InputReady.
            cancel_tx.send(()).unwrap();
            assert!(matches!(
                ws.next().await,
                None | Some(Err(_)) | Some(Ok(Message::Close(_)))
            ));
        });
        let mut hello: serde_json::Value =
            serde_json::from_str(&test_host_hello(&["h264"])).unwrap();
        hello["host"]["capabilities"]["sequencedInput"] = true.into();
        hello["host"]["capabilities"]["sequencedInputRecovery"] = true.into();
        let ServerMessage::Hello { host, .. } = serde_json::from_value(hello).unwrap() else {
            unreachable!()
        };
        let mut resume = ResumeState {
            token: Some(format!("{TOKEN:016x}")),
            host: Some(host),
            critical_input_sequence: Arc::new(std::sync::atomic::AtomicU32::new(47)),
            ..Default::default()
        };
        let endpoint = Endpoint::parse(&format!("http://{addr}"), true).unwrap();
        let (event_tx, event_rx) = async_channel::unbounded();
        let events = SessionEvents {
            session_id: 80,
            sender: event_tx,
        };
        let (_command_tx, command_rx) = async_channel::bounded(8);
        let mut gamepad = SessionTask(None);
        let mut failed = FailedCodecs::default();
        let settings = HostSettings::default();
        {
            let connection = connect_once(
                &endpoint,
                &events,
                &settings,
                &command_rx,
                &mut gamepad,
                &mut failed,
                &mut resume,
                2,
                SIGNALING_STAGE_TIMEOUT,
                UDP_HANDSHAKE_TIMEOUT,
            );
            tokio::pin!(connection);
            tokio::select! {
                result = &mut connection => panic!("connection ended before cancellation: {result:?}"),
                result = tokio::time::timeout(Duration::from_secs(2), cancel_rx) => result.unwrap().unwrap(),
            }
        }
        assert_eq!(
            resume.critical_input_sequence.load(Ordering::Relaxed),
            48,
            "a possibly buffered marker retains its sequence on cancellation"
        );
        assert!(
            gamepad.0.is_none(),
            "no gamepad sender before UDP admission"
        );
        while let Ok(AppEvent::Session { event, .. }) = event_rx.try_recv() {
            assert!(!matches!(event, Event::InputReady));
        }
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn old_fresh_host_ignores_query_and_uses_one_pipelined_start() {
        exercise_fresh_start(false).await;
    }

    #[tokio::test]
    async fn prestart_hello_and_followup_ready_do_not_repeat_start() {
        exercise_fresh_start(true).await;
    }

    #[tokio::test]
    async fn prestart_rejects_an_excluded_codec_before_udp_or_input_ready() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await.unwrap().unwrap();
            let mut hello: serde_json::Value =
                serde_json::from_str(&test_host_hello(&["hevc", "h264"])).unwrap();
            hello["udp"] = serde_json::json!({
                "address": "127.0.0.1", "port": 9, "token": "0102030405060708",
                "codec": "hevc", "audio": false
            });
            ws.send(Message::Text(hello.to_string().into()))
                .await
                .unwrap();
        });
        let endpoint = Endpoint::parse(&format!("http://{addr}"), true).unwrap();
        let (sender, events) = async_channel::unbounded();
        let (commands, receiver) = async_channel::unbounded();
        let mut failed = FailedCodecs::default();
        failed.record(Codec::Hevc);
        let error = connect_once(
            &endpoint,
            &SessionEvents {
                session_id: 79,
                sender,
            },
            &HostSettings::default(),
            &receiver,
            &mut SessionTask(None),
            &mut failed,
            &mut ResumeState::default(),
            1,
            SIGNALING_STAGE_TIMEOUT,
            UDP_HANDSHAKE_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Host selected an unrequested codec: hevc")
        );
        while let Ok(AppEvent::Session { event, .. }) = events.try_recv() {
            assert!(!matches!(event, Event::InputReady));
        }
        drop(commands);
        server.await.unwrap();
    }

    async fn delayed_socket_copy(
        mut read: tokio::io::ReadHalf<tokio::net::TcpStream>,
        mut write: tokio::io::WriteHalf<tokio::net::TcpStream>,
        delay: Duration,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buf = [0_u8; 16 * 1024];
        while let Ok(len) = read.read(&mut buf).await {
            if len == 0 {
                break;
            }
            tokio::time::sleep(delay).await;
            if write.write_all(&buf[..len]).await.is_err() {
                break;
            }
        }
    }

    async fn signaling_benchmark_server(listener: tokio::net::TcpListener) {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                // Real hosts compute capabilities before hello. Pipelining lets
                // udp-start cross the network during that server-side work.
                tokio::time::sleep(Duration::from_millis(20)).await;
                if ws
                    .send(Message::Text(test_host_hello(&["h264"]).into()))
                    .await
                    .is_err()
                {
                    return;
                }
                while let Some(Ok(message)) = ws.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    if serde_json::from_str::<serde_json::Value>(&text)
                        .ok()
                        .is_some_and(|value| value["type"] == "udp-start")
                    {
                        let _ = ws
                            .send(Message::Text(
                                serde_json::json!({
                                    "type": "udp-ready",
                                    "address": "127.0.0.1",
                                    "port": 1,
                                    "token": "0000000000000001",
                                    "codec": "h264",
                                    "audio": false
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    }
                }
            });
        }
    }

    async fn measure_signaling(url: &str, pipelined: bool) -> Duration {
        let started = Instant::now();
        let (ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let (write, mut read) = ws.split();
        let write = Arc::new(tokio::sync::Mutex::new(write));
        let start = Message::Text(encode_udp_start_json(&["h264"], false, None, None).into());
        if pipelined {
            write.lock().await.send(start.clone()).await.unwrap();
        }
        let hello = tokio::time::timeout(Duration::from_secs(2), read.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(hello.into_text().unwrap().contains("\"type\":\"hello\""));
        if !pipelined {
            write.lock().await.send(start).await.unwrap();
        }
        let ready = tokio::time::timeout(Duration::from_secs(2), read.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            ready
                .into_text()
                .unwrap()
                .contains("\"type\":\"udp-ready\"")
        );
        started.elapsed()
    }

    fn percentile(sorted: &[u128], percentile: f64) -> u128 {
        sorted[((sorted.len() - 1) as f64 * percentile).round() as usize]
    }

    #[tokio::test]
    #[ignore = "manual controlled-latency benchmark"]
    async fn benchmark_pipelined_signaling_round_trips() {
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let server = tokio::spawn(signaling_benchmark_server(upstream));
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        const ONE_WAY_DELAY: Duration = Duration::from_millis(25);
        let proxy_task = tokio::spawn(async move {
            while let Ok((client, _)) = proxy.accept().await {
                let Ok(server) = tokio::net::TcpStream::connect(upstream_addr).await else {
                    continue;
                };
                let (client_read, client_write) = tokio::io::split(client);
                let (server_read, server_write) = tokio::io::split(server);
                tokio::spawn(delayed_socket_copy(
                    client_read,
                    server_write,
                    ONE_WAY_DELAY,
                ));
                tokio::spawn(delayed_socket_copy(
                    server_read,
                    client_write,
                    ONE_WAY_DELAY,
                ));
            }
        });
        let url = format!("ws://{proxy_addr}/v1/connect");
        for pipelined in [false, true] {
            let mut samples = Vec::new();
            for _ in 0..30 {
                samples.push(measure_signaling(&url, pipelined).await.as_micros());
            }
            samples.sort_unstable();
            eprintln!(
                "{}",
                serde_json::json!({
                    "type": "signaling-benchmark",
                    "pipelined": pipelined,
                    "oneWayDelayMs": ONE_WAY_DELAY.as_millis(),
                    "hostSetupDelayMs": 20,
                    "iterations": samples.len(),
                    "p50Ms": percentile(&samples, 0.50) as f64 / 1000.0,
                    "p95Ms": percentile(&samples, 0.95) as f64 / 1000.0,
                    "p99Ms": percentile(&samples, 0.99) as f64 / 1000.0,
                })
            );
        }
        server.abort();
        proxy_task.abort();
    }

    #[tokio::test]
    async fn reconnect_backoff_stays_cancellable() {
        let endpoint = Endpoint::parse("http://127.0.0.1:9", true).unwrap();
        let (events_tx, events_rx) = async_channel::unbounded();
        let events = SessionEvents {
            session_id: 1,
            sender: events_tx,
        };
        let (_commands_tx, commands_rx) = async_channel::bounded(1);
        let wants = Arc::new(AtomicBool::new(true));
        let task_wants = wants.clone();
        let task = tokio::spawn(connect_loop(
            endpoint,
            events,
            HostSettings::default(),
            commands_rx,
            task_wants,
        ));
        // Wait for the first failure to enter backoff, then disconnect.
        let mut entered_backoff = false;
        for _ in 0..1000 {
            if let Ok(AppEvent::Session {
                event: Event::Closed {
                    reconnecting: true, ..
                },
                ..
            }) = events_rx.try_recv()
            {
                entered_backoff = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(entered_backoff, "connection-refused should enter backoff");
        let started = Instant::now();
        wants.store(false, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("cancel during backoff must not wait out the reconnect delay")
            .unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn signaling_connect_timeout_cancels_a_hung_websocket_upgrade() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let request = format!("ws://127.0.0.1:{port}/v1/connect")
            .into_client_request()
            .unwrap();
        let started = Instant::now();
        let error = connect_signaling_websocket(
            request,
            "ws",
            "127.0.0.1",
            port,
            Duration::from_millis(20),
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Timed out connecting to the host")
        );
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn signaling_timeout_and_cancellation_close_the_connecting_socket() {
        use tokio::io::AsyncReadExt;

        for cancel in [false, true] {
            let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let port = listener.local_addr().unwrap().port();
            let (request_sent, request_received) = tokio::sync::oneshot::channel();
            let host = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    assert_eq!(stream.read(&mut byte).await.unwrap(), 1);
                    request.push(byte[0]);
                }
                let request = String::from_utf8(request).unwrap();
                assert!(request.starts_with("GET /v1/connect?probe=preserved HTTP/1.1\r\n"));
                assert!(
                    request
                        .to_ascii_lowercase()
                        .contains("origin: http://test\r\n")
                );
                request_sent.send(()).unwrap();
                assert_eq!(stream.read(&mut byte).await.unwrap(), 0);
            });
            let mut request = format!("ws://127.0.0.1:{port}/v1/connect?probe=preserved")
                .into_client_request()
                .unwrap();
            request
                .headers_mut()
                .insert("Origin", "http://test".parse().unwrap());
            let client = tokio::spawn(connect_signaling_websocket(
                request,
                "ws",
                "127.0.0.1",
                port,
                if cancel {
                    Duration::from_secs(30)
                } else {
                    Duration::from_millis(100)
                },
            ));
            tokio::time::timeout(Duration::from_secs(2), request_received)
                .await
                .unwrap()
                .unwrap();
            if cancel {
                client.abort();
                assert!(client.await.unwrap_err().is_cancelled());
            } else {
                let error = tokio::time::timeout(Duration::from_secs(2), client)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("Timed out connecting to the host")
                );
            }
            tokio::time::timeout(Duration::from_secs(2), host)
                .await
                .expect("timeout and cancellation must close the connecting socket")
                .unwrap();
        }
    }

    #[tokio::test]
    async fn signaling_connect_allows_slow_successful_host_authentication() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let host = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            // Authentication precedes the upgrade. A five-second Tailscale
            // identity lookup plus handler work must not exhaust the client budget.
            tokio::time::sleep(Duration::from_secs(6)).await;
            tokio_tungstenite::accept_async(stream).await.unwrap()
        });
        let result = connect_signaling_websocket(
            format!("ws://{address}/v1/connect"),
            "ws",
            "127.0.0.1",
            address.port(),
            SIGNALING_CONNECT_TIMEOUT,
        )
        .await;
        let succeeded = result.is_ok();
        host.abort();
        let _ = host.await;
        assert!(
            succeeded,
            "a successful authentication must have time to upgrade: {result:?}"
        );
    }

    #[tokio::test]
    async fn tcp_candidate_race_reaches_listener_behind_blackhole() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let reachable = listener.local_addr().unwrap();
        let blackhole = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), reachable.port());
        let started = Instant::now();
        let socket = tokio::time::timeout(
            Duration::from_millis(500),
            connect_tcp_addresses(vec![blackhole, reachable]),
        )
        .await
        .expect("raced connect should not wait for the blackhole")
        .unwrap();
        assert_eq!(socket.peer_addr().unwrap(), reachable);
        println!(
            "raced connect with blackhole first: {:.3} ms",
            started.elapsed().as_secs_f64() * 1000.0
        );
    }

    #[test]
    fn first_reconnect_retries_quickly_before_backing_off() {
        assert_eq!(reconnect_delay(1), Duration::from_millis(100));
        assert_eq!(reconnect_delay(2), Duration::from_secs(6));
        assert_eq!(reconnect_delay(20), Duration::from_secs(30));
    }

    #[tokio::test]
    async fn connect_loop_retries_promptly_and_cancels_the_later_backoff() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let host = tokio::spawn(async move {
            // Close two TCP connections before upgrade to force two real
            // connection failures without starting media or input devices.
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                drop(stream);
            }
        });
        let endpoint = Endpoint::parse(&format!("http://{address}"), true).unwrap();
        let (sender, events) = async_channel::unbounded();
        let (_commands, commands) = async_channel::bounded(1);
        let wants = Arc::new(AtomicBool::new(true));
        let mut connection = tokio::spawn(connect_loop(
            endpoint,
            SessionEvents {
                session_id: 1,
                sender,
            },
            HostSettings::default(),
            commands,
            wants.clone(),
        ));
        for generation in 1..=2 {
            let budget = if generation == 1 {
                Duration::from_secs(5)
            } else {
                // Allow scheduling slack while rejecting the old one-second
                // first retry. This observes the production connect loop.
                Duration::from_millis(750)
            };
            tokio::time::timeout(budget, async {
                loop {
                    if let AppEvent::Session {
                        event:
                            Event::Closed {
                                generation: actual,
                                reconnecting,
                                ..
                            },
                        ..
                    } = events.recv().await.unwrap()
                    {
                        assert_eq!(actual, generation);
                        assert!(reconnecting);
                        break;
                    }
                }
            })
            .await
            .expect("the first retry must finish before the old one-second delay");
        }
        host.await.unwrap();
        // The second failure enters the unchanged six-second backoff.
        // Disconnect must still finish after at most one 100 ms sleep slice.
        wants.store(false, Ordering::SeqCst);
        let stopped = tokio::time::timeout(Duration::from_millis(500), &mut connection).await;
        if stopped.is_err() {
            connection.abort();
            let _ = connection.await;
        }
        stopped
            .expect("disconnect must cancel the later reconnect backoff")
            .unwrap();
    }

    #[tokio::test]
    async fn udp_socket_receive_buffer_is_tuned_for_startup_bursts() {
        let socket = bind_udp_for_target(SocketAddr::from((Ipv4Addr::LOCALHOST, 9)))
            .await
            .unwrap();
        let actual = socket2::SockRef::from(&socket).recv_buffer_size().unwrap();
        assert!(
            actual >= 512 * 1024,
            "UDP receive buffer remained at {actual} bytes"
        );
    }

    async fn udp_startup_burst_received(tuned: bool, datagrams: usize, bytes: usize) -> usize {
        let sender = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let target = sender.local_addr().unwrap();
        let receiver = if tuned {
            bind_udp_for_target(target).await.unwrap()
        } else {
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            socket.connect(target).await.unwrap();
            socket
        };
        sender.connect(receiver.local_addr().unwrap()).unwrap();
        let payload = vec![0x5au8; bytes];
        for _ in 0..datagrams {
            let _ = sender.send(&payload);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut received = 0usize;
        let mut buf = vec![0u8; bytes];
        while let Ok(Ok(_)) =
            tokio::time::timeout(Duration::from_millis(20), receiver.recv(&mut buf)).await
        {
            received += 1;
        }
        received
    }

    #[tokio::test]
    #[ignore = "opt-in benchmark: cargo test udp_startup_burst_buffer_benchmark -- --ignored --nocapture --test-threads=1"]
    async fn udp_startup_burst_buffer_benchmark() {
        const DATAGRAMS: usize = 1_200;
        const BYTES: usize = 1_200;
        let mut results = Vec::new();
        for tuned in [false, true] {
            let mut runs = Vec::new();
            for _ in 0..5 {
                runs.push(udp_startup_burst_received(tuned, DATAGRAMS, BYTES).await);
            }
            results.push(serde_json::json!({
                "tuned": tuned,
                "datagrams": DATAGRAMS,
                "bytesPerDatagram": BYTES,
                "received": runs,
            }));
        }
        println!("{}", serde_json::to_string_pretty(&results).unwrap());
    }

    #[test]
    fn audio_startup_buffer_is_bounded_and_keeps_newest_packets() {
        let now = Instant::now();
        let mut pending = VecDeque::new();
        for sequence in 0..10 {
            buffer_startup_audio_packet(
                &mut pending,
                sequence,
                48000 + sequence,
                &[sequence as u8],
                now,
            );
        }
        assert_eq!(pending.len(), AUDIO_STARTUP_BUFFER_PACKETS);
        assert_eq!(pending.front().unwrap().0, 2);
        assert_eq!(pending.back().unwrap().0, 9);
        assert_eq!(pending.front().unwrap().1, 48002);
        assert_eq!(pending.back().unwrap().2, vec![9]);
    }

    #[test]
    fn websocket_input_capability_selects_binary_or_base64_for_all_control_sends() {
        let key = vec![13, 0, 4, 1, b'K', b'e', b'y', b'W', b'w'];
        let gamepad_snapshot = vec![2, 1, 1, 0, 0, 0, 128, 128, 128, 128];
        let gamepad_detach = vec![2, 2, 0];
        let control_json = br#"{"type":"release"}"#.to_vec();
        for capability in [Some(true), Some(false), None] {
            for payload in [&key, &gamepad_snapshot, &gamepad_detach, &control_json] {
                let message = encode_websocket_control(payload.clone(), capability);
                match (capability, message) {
                    (Some(true), Message::Binary(bytes)) => assert_eq!(&bytes[..], payload),
                    (Some(false) | None, Message::Text(text)) => {
                        let envelope: serde_json::Value =
                            serde_json::from_str(text.as_str()).unwrap();
                        assert_eq!(envelope["type"], "udp-control");
                        let decoded = base64::engine::general_purpose::STANDARD
                            .decode(envelope["base64"].as_str().unwrap())
                            .unwrap();
                        assert_eq!(&decoded, payload);
                    }
                    (_, message) => {
                        panic!("wrong frame for capability {capability:?}: {message:?}")
                    }
                }
            }
        }
    }

    #[test]
    fn absent_websocket_input_capability_preserves_older_host_fallback() {
        let capabilities: Capabilities =
            serde_json::from_value(serde_json::json!({"protocolVersion":3})).unwrap();
        assert_eq!(capabilities.binaryWebSocketInput, None);
        assert!(matches!(
            encode_websocket_control(vec![2, 1, 0], capabilities.binaryWebSocketInput),
            Message::Text(_)
        ));
    }

    #[tokio::test]
    #[ignore = "uses the public echo.websocket.org service"]
    async fn rustls_websocket_completes_tls_and_websocket_handshakes() {
        let request = "wss://echo.websocket.org"
            .into_client_request()
            .expect("echo WebSocket request");
        let mut ws = tokio::time::timeout(
            Duration::from_secs(10),
            connect_websocket(request, "wss", "echo.websocket.org", 443),
        )
        .await
        .expect("public TLS WebSocket connect timed out")
        .expect("public TLS WebSocket connect failed");
        ws.send(Message::Text("nanoctl-tls-test".into()))
            .await
            .expect("echo send");
        let expected = Message::Text("nanoctl-tls-test".into());
        for _ in 0..4 {
            let reply = tokio::time::timeout(Duration::from_secs(10), ws.next())
                .await
                .expect("echo reply timed out")
                .expect("echo connection closed")
                .expect("echo reply failed");
            if reply == expected {
                return;
            }
        }
        panic!("echo service did not return the test message");
    }

    #[test]
    fn rustls_client_config_is_cached_across_reconnects() {
        let first = rustls_client_config().expect("native TLS roots");
        let second = rustls_client_config().expect("cached native TLS roots");
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn udp_offer_intersection_matches_post_hello_codec_order() {
        let host = vec!["HEVC".into(), "h264".into()];
        assert_eq!(requested_codecs(&host, &["h264"]), ["h264"]);
        assert_eq!(requested_codecs(&host, &["h264", "hevc"]), ["h264", "hevc"]);
        assert_eq!(requested_codecs(&host, &["av1", "hevc"]), ["hevc"]);
        assert!(requested_codecs(&host, &["av1"]).is_empty());
    }

    #[test]
    fn critical_input_retry_waves_are_spaced_and_bounded() {
        let mut retries = VecDeque::from([(vec![1], 4), (vec![2], 2)]);
        let mut waves = Vec::new();
        for _ in 0..4 {
            let mut wave = Vec::new();
            send_critical_input_retry_wave(&mut retries, |pkt| wave.push(pkt[0]));
            waves.push(wave);
        }
        assert_eq!(waves, vec![vec![1, 2], vec![1, 2], vec![1], vec![1]]);
        assert!(retries.is_empty());
    }

    #[test]
    fn gamepad_recovery_deadlines_preserve_reliable_refresh() {
        let start = Instant::now();
        let mut schedule = GamepadRecoverySchedule::new(start);
        assert_eq!(schedule.next_deadline(), start);
        schedule.record_full_sent(start);
        assert_eq!(schedule.next_deadline(), start + Duration::from_millis(50));
        let change = start + Duration::from_millis(20);
        schedule.record_sparse_sent(change, true);
        assert_eq!(schedule.next_deadline(), change + Duration::from_millis(5));
        schedule.record_sparse_sent(schedule.next_deadline(), false);
        assert_eq!(schedule.next_deadline(), change + Duration::from_millis(16));
        schedule.record_sparse_sent(schedule.next_deadline(), false);
        assert_eq!(schedule.next_deadline(), change + Duration::from_millis(66));
        schedule.record_sparse_sent(start + Duration::from_millis(1999), true);
        assert_eq!(schedule.next_deadline(), start + Duration::from_secs(2));
    }

    #[test]
    fn benchmark_gamepad_drop_recovery_old_vs_new() {
        // Evaluate every millisecond of a two-second baseline cycle. A reliable
        // refresh can beat a retry if a release falls near the cycle boundary.
        let start = Instant::now();
        for (outage_ms, expected) in [(1, 5), (12, 16), (35, 66)] {
            let mut before = Vec::new();
            let mut after = Vec::new();
            for offset in 1..2000 {
                let mut schedule = GamepadRecoverySchedule::new(start);
                schedule.record_full_sent(start);
                let release = start + Duration::from_millis(offset);
                schedule.record_sparse_sent(release, true);
                let mut next = schedule.next_deadline();
                while next < schedule.next_full && next < release + Duration::from_millis(outage_ms)
                {
                    schedule.record_sparse_sent(next, false);
                    next = schedule.next_deadline();
                }
                let full = 2000 - offset;
                let old_ms = if outage_ms <= 16 { full.min(16) } else { full };
                let new_ms = next.duration_since(release).as_millis() as u64;
                assert!(new_ms <= old_ms);
                before.push(old_ms);
                after.push(new_ms);
            }
            before.sort_unstable();
            after.sort_unstable();
            let mid = before.len() / 2;
            eprintln!(
                "outage={outage_ms}ms median={} -> {}ms max={} -> {}ms",
                before[mid],
                after[mid],
                before.last().unwrap(),
                after.last().unwrap()
            );
            assert_eq!(after[mid], expected);
        }
    }

    #[test]
    fn udp_hello_retry_burst_is_bounded_then_returns_to_normal_cadence() {
        let due: Vec<u32> = (0..20).filter(|tick| udp_hello_tick_due(*tick)).collect();
        assert_eq!(due, [0, 1, 2, 7, 12, 17]);
    }

    #[test]
    fn failed_codecs_survive_reconnects_and_cannot_be_requested_again() {
        let host = vec!["HEVC".into(), "h264".into()];
        let mut failed = FailedCodecs::default();
        let initial = offered_codecs(Some("hevc"), &failed);
        assert!(initial.contains(&"h264"));
        assert_eq!(initial.contains(&"hevc"), Codec::Hevc.hardware());
        failed.record(Codec::Hevc);
        failed.record(Codec::Hevc);
        assert_eq!(failed.codecs.len(), 1);
        for _ in 0..3 {
            let offered = offered_codecs(Some("hevc"), &failed);
            assert_eq!(requested_codecs(&host, &offered), ["h264"]);
        }
        failed.record(Codec::H264);
        assert!(requested_codecs(&host, &offered_codecs(None, &failed)).is_empty());
        assert_eq!(
            offered_codecs(Some("hevc"), &FailedCodecs::default()),
            initial
        );
    }

    #[test]
    fn failed_codec_progression_is_av1_then_hevc_then_h264() {
        let host = vec!["AV1".into(), "HEVC".into(), "h264".into()];
        let mut failed = FailedCodecs::default();
        assert_eq!(
            requested_codec_order(&failed.available(&host), Codec::Av1),
            ["av1", "hevc", "h264"]
        );
        let t0 = Instant::now();
        let mut recovery = VideoRecovery::new(t0);
        recovery.observe(&mut DecoderOutput {
            fault: true,
            ..Default::default()
        });
        assert_eq!(
            recovery.poll(t0 + Duration::from_secs(8), &VideoReassembler::new(false)),
            RecoveryAction::Reconnect
        );
        assert!(
            recovery
                .reconnect_error(Codec::Av1, &mut failed, Some("AV1 hardware fault"))
                .to_string()
                .contains("AV1 hardware fault")
        );
        assert_eq!(
            requested_codec_order(&failed.available(&host), Codec::Av1),
            ["hevc", "h264"]
        );
        assert_eq!(
            requested_codecs(&host, &offered_codecs(Some("hevc"), &failed)),
            if Codec::Hevc.hardware() {
                vec!["hevc", "h264"]
            } else {
                vec!["h264"]
            }
        );
        recovery.reconnect_error(Codec::Hevc, &mut failed, Some("HEVC hardware fault"));
        assert_eq!(
            requested_codecs(&host, &offered_codecs(Some("av1"), &failed)),
            ["h264"]
        );
        let fresh = FailedCodecs::default();
        assert_eq!(
            requested_codec_order(&fresh.available(&host), Codec::Av1)[0],
            "av1"
        );
    }

    #[test]
    fn media_silence_and_successful_recovery_do_not_exclude_a_codec() {
        let t0 = Instant::now();
        let mut recovery = VideoRecovery::new(t0);
        let mut failed = FailedCodecs::default();
        assert_eq!(
            recovery.poll(t0 + Duration::from_secs(8), &VideoReassembler::new(false)),
            RecoveryAction::Reconnect
        );
        recovery.reconnect_error(Codec::Hevc, &mut failed, None);
        assert!(failed.codecs.is_empty());
        recovery.observe(&mut DecoderOutput {
            fault: true,
            ..Default::default()
        });
        recovery.observe(&mut DecoderOutput {
            last_frame: Some(t0 + Duration::from_secs(9)),
            ..Default::default()
        });
        assert!(!recovery.fault);
        recovery.reconnect_error(Codec::Hevc, &mut failed, None);
        assert!(failed.codecs.is_empty());
    }

    #[tokio::test]
    async fn connect_times_out_when_host_never_sends_hello() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
            drop(ws);
        });
        let endpoint = Endpoint::parse(&format!("http://127.0.0.1:{port}"), true).unwrap();
        let (events_tx, _events_rx) = async_channel::unbounded();
        let events = SessionEvents {
            session_id: 1,
            sender: events_tx,
        };
        let settings = HostSettings {
            codec: None,
            max_fps: None,
            max_bitrate_kbps: None,
            clipboard: None,
        };
        let (_commands_tx, commands_rx) = async_channel::bounded(1);
        let mut gamepad_task = SessionTask(None);
        let mut failed_codecs = FailedCodecs::default();
        let started = Instant::now();
        let error = connect_once(
            &endpoint,
            &events,
            &settings,
            &commands_rx,
            &mut gamepad_task,
            &mut failed_codecs,
            &mut ResumeState::default(),
            1,
            Duration::from_millis(20),
            UDP_HANDSHAKE_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Timed out waiting for the host hello")
        );
        assert!(started.elapsed() < Duration::from_millis(500));
        server.abort();
    }

    #[tokio::test]
    async fn cold_codec_fallback_can_finish_before_the_signaling_deadline() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            // Model the serial AV1, HEVC, H.264 fallback sequence, including
            // small activation/drop overhead. This checks client tolerance;
            // it does not claim an upper bound on native driver execution.
            for _ in ["av1", "hevc", "h264"] {
                tokio::time::sleep(Duration::from_millis(2100)).await;
            }
            let hello = serde_json::json!({
                "type":"hello", "sessionId":"cold-fallback",
                "host": { "hostName":"test", "remoteInput":true, "udpTransport":true,
                    "viewer":{"mayControl":true},
                    "capabilities":{"protocolVersion":2,"codecs":["h264"]} }
            });
            ws.send(Message::Text(hello.to_string().into()))
                .await
                .unwrap();
            let request = ws.next().await.unwrap().unwrap();
            assert!(request.to_text().unwrap().contains("udp-start"));
            ws.send(Message::Text(
                r#"{"type":"end","reason":"cold-fallback-complete"}"#.into(),
            ))
            .await
            .unwrap();
        });
        let endpoint = Endpoint::parse(&format!("http://127.0.0.1:{port}"), true).unwrap();
        let (sender, _events) = async_channel::unbounded();
        let events = SessionEvents {
            session_id: 1,
            sender,
        };
        let settings = HostSettings {
            codec: None,
            max_fps: None,
            max_bitrate_kbps: None,
            clipboard: None,
        };
        let (_commands, commands) = async_channel::bounded(1);
        let mut gamepad = SessionTask(None);
        let result = connect_once(
            &endpoint,
            &events,
            &settings,
            &commands,
            &mut gamepad,
            &mut FailedCodecs::default(),
            &mut ResumeState::default(),
            1,
            SIGNALING_STAGE_TIMEOUT,
            UDP_HANDSHAKE_TIMEOUT,
        )
        .await;
        if result.is_err() {
            server.abort();
        }
        let server_result = server.await;
        assert_eq!(result.unwrap(), "cold-fallback-complete");
        server_result.unwrap();
    }

    #[tokio::test]
    async fn signaling_timeout_drops_work_and_cancellation_does_not_detach_it() {
        struct Work(std::sync::Arc<AtomicBool>);
        impl Drop for Work {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        for cancel in [false, true] {
            let dropped = Arc::new(AtomicBool::new(false));
            let work = Work(dropped.clone());
            let future = signaling_stage("probe", Duration::from_millis(10), async move {
                let _work = work;
                std::future::pending::<()>().await;
            });
            if cancel {
                let task = tokio::spawn(future);
                tokio::task::yield_now().await;
                task.abort();
                let _ = task.await;
            } else {
                assert!(future.await.is_err());
            }
            assert!(dropped.load(Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn connect_times_out_when_udp_ready_never_arrives() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let hello = serde_json::json!({
                "type":"hello",
                "sessionId":"test",
                "host":{
                    "hostName":"test",
                    "remoteInput":true,
                    "udpTransport":true,
                    "viewer":{"mayControl":true},
                    "capabilities":{
                        "protocolVersion":2,
                        "codecs":["h264"]
                    }
                }
            });
            ws.send(Message::Text(hello.to_string().into()))
                .await
                .unwrap();
            let _udp_start = ws.next().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            drop(ws);
        });
        let endpoint = Endpoint::parse(&format!("http://127.0.0.1:{port}"), true).unwrap();
        let (events_tx, _events_rx) = async_channel::unbounded();
        let events = SessionEvents {
            session_id: 1,
            sender: events_tx,
        };
        let settings = HostSettings {
            codec: None,
            max_fps: None,
            max_bitrate_kbps: None,
            clipboard: None,
        };
        let (_commands_tx, commands_rx) = async_channel::bounded(1);
        let mut gamepad_task = SessionTask(None);
        let mut failed_codecs = FailedCodecs::default();
        let started = Instant::now();
        let error = connect_once(
            &endpoint,
            &events,
            &settings,
            &commands_rx,
            &mut gamepad_task,
            &mut failed_codecs,
            &mut ResumeState::default(),
            1,
            Duration::from_millis(20),
            UDP_HANDSHAKE_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Timed out waiting for UDP session readiness")
        );
        assert!(started.elapsed() < Duration::from_millis(500));
        server.abort();
    }

    #[tokio::test]
    async fn udp_handshake_timeout_cancels_an_unreachable_candidate() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let dead_udp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let dead_udp_port = dead_udp.local_addr().unwrap().port();
        drop(dead_udp);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let hello = serde_json::json!({
                "type":"hello",
                "sessionId":"test",
                "host":{
                    "hostName":"test",
                    "remoteInput":true,
                    "udpTransport":true,
                    "viewer":{"mayControl":true},
                    "capabilities":{
                        "protocolVersion":2,
                        "codecs":["h264"]
                    }
                }
            });
            ws.send(Message::Text(hello.to_string().into()))
                .await
                .unwrap();
            let _udp_start = ws.next().await;
            let ready = serde_json::json!({
                "type":"udp-ready",
                "address":"127.0.0.1",
                "port":dead_udp_port,
                "token":format!("{dead_udp_port:016x}"),
                "codec":"h264",
                "audio":false,
                "mtu":1160,
                "videoRepair":true
            });
            ws.send(Message::Text(ready.to_string().into()))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
            drop(ws);
        });
        let endpoint = Endpoint::parse(&format!("http://127.0.0.1:{port}"), true).unwrap();
        let (events_tx, _events_rx) = async_channel::unbounded();
        let events = SessionEvents {
            session_id: 1,
            sender: events_tx,
        };
        let settings = HostSettings {
            codec: None,
            max_fps: None,
            max_bitrate_kbps: None,
            clipboard: None,
        };
        let (_commands_tx, commands_rx) = async_channel::bounded(1);
        let mut gamepad_task = SessionTask(None);
        let mut failed_codecs = FailedCodecs::default();
        let started = Instant::now();
        let error = connect_once(
            &endpoint,
            &events,
            &settings,
            &commands_rx,
            &mut gamepad_task,
            &mut failed_codecs,
            &mut ResumeState::default(),
            1,
            SIGNALING_STAGE_TIMEOUT,
            Duration::from_millis(20),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("UDP handshake timed out"));
        assert!(started.elapsed() < Duration::from_millis(500));
        server.abort();
    }

    #[tokio::test]
    async fn oversized_paste_is_refused_and_a_large_one_keeps_later_input() {
        const TOKEN: u64 = 0x5150;
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let udp_port = udp.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buf = [0; 2048];
            while let Ok((len, peer)) = udp.recv_from(&mut buf).await {
                if decode_udp_packet(&buf[..len])
                    .is_some_and(|(header, _)| header.kind == UdpPacketKind::Hello)
                {
                    let ack = encode_udp_packet(UdpPacketKind::HelloAck, 0, TOKEN, &[]);
                    let _ = udp.send_to(&ack, peer).await;
                }
            }
        });
        let host = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            // The limits every host uses.
            let limits = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
                .max_message_size(Some(HOST_MESSAGE_LIMIT))
                .max_frame_size(Some(HOST_MESSAGE_LIMIT));
            let mut ws = tokio_tungstenite::accept_async_with_config(stream, Some(limits))
                .await
                .unwrap();
            ws.send(Message::Text(test_host_hello(&["h264"]).into()))
                .await
                .unwrap();
            let ready = serde_json::json!({"type":"udp-ready", "address":"127.0.0.1",
                "port":udp_port, "token":format!("{TOKEN:016x}"), "codec":"h264", "audio":false});
            ws.send(Message::Text(ready.to_string().into()))
                .await
                .unwrap();
            let mut seen = Vec::new();
            while let Some(Ok(message)) = ws.next().await {
                match message {
                    Message::Text(text) => {
                        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let kind = value["type"].as_str().unwrap().to_owned();
                        seen.push((kind, value["text"].as_str().map_or(0, str::len)));
                    }
                    Message::Binary(bytes) => seen.push(("binary".into(), bytes.len())),
                    _ => {}
                }
            }
            seen
        });
        let endpoint = Endpoint::parse(&format!("http://127.0.0.1:{port}"), true).unwrap();
        let (events_tx, events_rx) = async_channel::unbounded();
        let events = SessionEvents {
            session_id: 1,
            sender: events_tx,
        };
        let (commands, commands_rx) = async_channel::bounded(16);
        let refused = tokio::spawn(async move {
            let mut refused = false;
            while let Ok(AppEvent::Session { event, .. }) = events_rx.recv().await {
                match event {
                    Event::InputReady => {
                        for command in [
                            Command::ClipboardText("x".repeat(HOST_MESSAGE_LIMIT)),
                            Command::ClipboardText("y".repeat(60_000)),
                            Command::ControlJson("{}".into()),
                            Command::Disconnect,
                        ] {
                            commands.send(command).await.unwrap();
                        }
                    }
                    Event::Log(text) => refused |= text.contains("too large"),
                    _ => {}
                }
            }
            refused
        });
        let mut gamepad_task = SessionTask(None);
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            connect_once(
                &endpoint,
                &events,
                &HostSettings {
                    codec: None,
                    max_fps: None,
                    max_bitrate_kbps: None,
                    clipboard: None,
                },
                &commands_rx,
                &mut gamepad_task,
                &mut FailedCodecs::default(),
                &mut ResumeState::default(),
                1,
                SIGNALING_STAGE_TIMEOUT,
                UDP_HANDSHAKE_TIMEOUT,
            ),
        )
        .await
        .unwrap();
        assert_eq!(result.unwrap(), "Disconnected");
        drop(events);
        assert!(refused.await.unwrap());
        let mut seen = host.await.unwrap();
        // The controller task may add its own messages on a machine with a pad.
        seen.retain(|(kind, _)| kind != "udp-start");
        let clipboard: Vec<_> = seen
            .iter()
            .filter(|(kind, _)| kind == "clipboard")
            .collect();
        assert_eq!(clipboard, [&("clipboard".to_string(), 60_000)]);
        assert!(seen.contains(&("binary".into(), 2)));
        assert_eq!(seen.last().unwrap().0, "end");
    }

    #[test]
    fn pointer_motion_uses_udp_but_button_transitions_use_reliable_control() {
        assert!(is_udp_input_kind(encode_pointer_move(0.5, 0.5)[0]));
        for down in [true, false] {
            assert!(!is_udp_input_kind(
                encode_pointer_button(down, 0, 0.5, 0.5)[0]
            ));
        }
        assert!(!is_udp_input_kind(encode_release()[0]));
    }

    #[test]
    fn only_at_current_wheel_is_critical() {
        assert!(is_at_current_wheel(
            &crate::protocol::encode_wheel_relative(0.0, -100.0)
        ));
        assert!(!is_at_current_wheel(&crate::protocol::encode_wheel(
            0.5, 0.5, 0.0, -100.0
        )));
        assert!(!is_at_current_wheel(&encode_pointer_move(0.5, 0.5)));
        assert!(!is_at_current_wheel(&[4, 0, 0, 0, 0, 0x11, 0, 0x40]));
    }

    #[test]
    fn game_wheel_keeps_legacy_udp_path_without_sequence_support() {
        let wheel = crate::protocol::encode_wheel_relative(0.0, -100.0);
        assert!(uses_direct_udp_input(&wheel, false));
        assert!(!uses_direct_udp_input(&wheel, true));
        let absolute = crate::protocol::encode_wheel(0.5, 0.5, 0.0, -100.0);
        assert!(uses_direct_udp_input(&absolute, true));
    }

    #[test]
    fn repeated_keys_stay_off_the_sequenced_critical_path() {
        let fresh = crate::protocol::encode_key(true, false, "KeyW", "w").unwrap();
        let repeat = crate::protocol::encode_key(true, true, "KeyW", "w").unwrap();
        let release = crate::protocol::encode_key(false, false, "KeyW", "w").unwrap();
        let wheel = crate::protocol::encode_wheel_relative(0.0, -100.0);
        let positioned = crate::protocol::encode_wheel(0.5, 0.5, 0.0, -100.0);
        for supported in [false, true] {
            assert!(is_sequenced_critical_input(&fresh, supported));
            assert!(!is_sequenced_critical_input(&repeat, supported));
            assert!(is_sequenced_critical_input(&release, supported));
            assert_eq!(is_sequenced_critical_input(&wheel, supported), supported);
            assert!(!is_sequenced_critical_input(&positioned, supported));
        }
    }

    #[test]
    fn startup_keyframe_request_depends_on_host_capability() {
        assert!(should_request_startup_keyframe(0, false));
        assert!(should_request_startup_keyframe(UDP_CAP_VIDEO_FEC, false));
        assert!(!should_request_startup_keyframe(
            UDP_CAP_CONNECTED_KEYFRAME,
            false
        ));
        assert!(!should_request_startup_keyframe(
            UDP_CAP_CONNECTED_KEYFRAME | UDP_CAP_VIDEO_FEC,
            false
        ));
        assert!(should_request_startup_keyframe(
            UDP_CAP_CONNECTED_KEYFRAME,
            true
        ));
        assert!(should_request_startup_keyframe(
            UDP_CAP_CONNECTED_KEYFRAME | UDP_CAP_VIDEO_FEC,
            true
        ));
    }

    #[test]
    fn guaranteed_startup_keyframe_is_deferred_but_still_recoverable() {
        let start = Instant::now();
        let mut video = VideoReassembler::new(true);
        video.defer_startup_keyframe(start);
        assert!(video.poll(start).is_empty());
        assert!(
            video
                .poll(start + VideoReassembler::STARTUP_KEYFRAME_GRACE)
                .contains(&VideoAction::RequestKeyframe)
        );
    }

    #[test]
    fn link_stats_reports_once_at_startup_then_on_regular_ticks() {
        let t0 = Instant::now();
        let mut video = VideoReassembler::new(false);
        let mut stats = SessionLinkStats::default();
        assert_eq!(stats.startup_report(&video), None);
        assert_eq!(stats.regular_report(&mut video), ((0, 0), (0, 0)));

        // The first complete frame follows a lost frame. Its loss must survive
        // all later clean frames and maintenance ticks until the regular tick.
        video.receive(&video_packet(1, true, b"key"), t0);
        video.receive(&video_packet(3, true, b"key"), t0);
        assert_eq!(stats.startup_report(&video), Some((2, 1)));
        let mut host_total = (2, 1);
        let mut ui_total = (0, 0);
        let mut next_seq = 4;
        for second in 0..3 {
            for tick in 1..=100 {
                let now = t0 + Duration::from_millis(second * 1000 + tick * 10);
                if tick % 2 == 0 {
                    video.receive(&video_packet(next_seq, true, b"frame"), now);
                    // A missing frame in each reporting period.
                    next_seq += if tick == 50 { 2 } else { 1 };
                }
                video.poll(now);
                assert_eq!(stats.startup_report(&video), None);
            }
            let (ui, host) = stats.regular_report(&mut video);
            assert_eq!(
                ui,
                (
                    if second == 0 { 52 } else { 50 },
                    if second == 0 { 2 } else { 1 }
                )
            );
            assert_eq!(host, (50, 1));
            host_total.0 += host.0;
            host_total.1 += host.1;
            ui_total.0 += ui.0;
            ui_total.1 += ui.1;
            assert_eq!(video.peek_link_stats(), (0, 0));
        }
        assert_eq!(host_total, (152, 4));
        assert_eq!(ui_total, host_total);
    }

    #[test]
    fn video_after_a_pause_is_reported_at_once_unless_frames_were_lost() {
        let t0 = Instant::now();
        let mut video = VideoReassembler::new(false);
        let mut stats = SessionLinkStats::default();
        video.receive(&video_packet(1, true, b"key"), t0);
        assert_eq!(stats.startup_report(&video), Some((1, 0)));
        assert_eq!(stats.regular_report(&mut video), ((1, 0), (0, 0)));

        for (first, lost) in [(2, false), (4, false), (7, true)] {
            // Reading a page: a second without any video frame.
            assert_eq!(stats.regular_report(&mut video), ((0, 0), (0, 0)));
            assert_eq!(stats.startup_report(&video), None);
            video.receive(&video_packet(first, true, b"scroll"), t0);
            let early = stats.startup_report(&video);
            assert_eq!(early, (!lost).then_some((1, 0)));
            video.receive(&video_packet(first + 1, true, b"scroll"), t0);
            assert_eq!(stats.startup_report(&video), None, "one early report");
            // The regular report adds the rest, and loses nothing.
            let (ui, host) = stats.regular_report(&mut video);
            assert_eq!(ui, (2, u32::from(lost)));
            let early = early.unwrap_or_default();
            assert_eq!((host.0 + early.0, host.1 + early.1), ui);
        }
    }

    #[test]
    fn regular_link_stats_with_media_satisfies_startup_report() {
        let mut video = VideoReassembler::new(false);
        let mut stats = SessionLinkStats::default();
        video.receive(&video_packet(1, true, b"key"), Instant::now());
        assert_eq!(stats.regular_report(&mut video), ((1, 0), (1, 0)));
        video.receive(&video_packet(2, false, b"frame"), Instant::now());
        assert_eq!(stats.startup_report(&video), None);
        assert_eq!(stats.regular_report(&mut video), ((1, 0), (1, 0)));
    }

    #[test]
    fn link_stats_peek_does_not_consume_and_take_reports_once() {
        let mut video = VideoReassembler::new(false);
        assert_eq!(video.peek_link_stats(), (0, 0));
        video.received = 7;
        video.lost = 2;
        assert_eq!(video.peek_link_stats(), (7, 2));
        assert_eq!(video.peek_link_stats(), (7, 2));
        assert_eq!(video.take_link_stats(), (7, 2));
        assert_eq!(video.peek_link_stats(), (0, 0));
        assert_eq!(video.take_link_stats(), (0, 0));
    }

    #[test]
    fn decoder_fault_request_ends_startup_grace_and_preserves_cooldown() {
        let t0 = Instant::now();
        let mut video = VideoReassembler::new(true);
        video.defer_startup_keyframe(t0);
        for ms in (0..10).step_by(1) {
            assert!(video.poll(t0 + Duration::from_millis(ms)).is_empty());
            assert_eq!(video.recovery_requests, 0);
        }
        assert_eq!(
            video.on_decoder_fault(t0 + Duration::from_millis(10)).len(),
            1
        );
        assert_eq!(video.recovery_requests, 1);
        assert!(video.poll(t0 + Duration::from_millis(409)).is_empty());
        assert_eq!(video.recovery_requests, 1);
        assert_eq!(video.poll(t0 + Duration::from_millis(410)).len(), 1);
        assert_eq!(video.recovery_requests, 2);
    }

    #[tokio::test]
    async fn disconnect_joins_gamepad_task_under_websocket_write_backpressure() {
        use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
        let (client, _unread_peer) = tokio::io::duplex(1);
        let ws = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let (writer, _) = ws.split();
        let writer = Arc::new(tokio::sync::Mutex::new(writer));
        let task_writer = writer.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let stopped = Arc::new(AtomicBool::new(false));
        struct StopOutput(Arc<AtomicBool>);
        impl Drop for StopOutput {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let task_stopped = stopped.clone();
        let mut task = SessionTask(Some(tokio::spawn(async move {
            let _output = StopOutput(task_stopped);
            let mut writer = task_writer.lock().await;
            let _ = started_tx.send(());
            writer
                .send(Message::Text(encode_udp_control_json(&[2, 1, 0]).into()))
                .await
                .unwrap();
        })));
        started_rx.await.unwrap();
        assert!(writer.try_lock().is_err());
        tokio::time::timeout(Duration::from_secs(1), task.stop())
            .await
            .unwrap();
        assert!(stopped.load(Ordering::SeqCst));
        assert!(writer.try_lock().is_ok());
    }

    fn video_packet(seq: u32, key: bool, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + payload.len());
        out.extend_from_slice(&seq.to_le_bytes());
        out.push(if key { 1 } else { 0 });
        out.extend_from_slice(payload);
        out
    }

    fn video_fragment(seq: u32, key: bool, part: u16, parts: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(9 + payload.len());
        out.extend_from_slice(&seq.to_le_bytes());
        out.push((if key { 1 } else { 0 }) | 2);
        out.extend_from_slice(&part.to_le_bytes());
        out.extend_from_slice(&parts.to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn video_actions<const N: usize>(items: [VideoAction; N]) -> VideoActions {
        items.into_iter().collect()
    }

    fn decode_actions(seq: u32, au: Vec<u8>, key: bool) -> VideoActions {
        let mut actions = VideoActions::new();
        actions.push(VideoAction::Decode { seq, au, key });
        actions
    }

    fn video_heartbeat(next_seq: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(5);
        out.extend_from_slice(&next_seq.to_le_bytes());
        out.push(8);
        out
    }

    #[test]
    fn recycled_frame_compacts_short_reordered_and_duplicate_parts() {
        let mut frame = FragmentedFrame::empty();
        let mut storage = vec![0xaa; VIDEO_FRAGMENT_STRIDE * 4];
        let allocation = storage.as_ptr();
        let chunks: [&[u8]; 4] = [b"abc", &[42; VIDEO_FRAGMENT_STRIDE], b"d", b"end"];
        for order in [[0, 1, 2, 3], [3, 2, 1, 0], [1, 3, 0, 2]] {
            frame.reset(false, 4, Instant::now(), storage);
            for part in order {
                assert!(frame.write_data(part, chunks[part]));
                assert!(!frame.write_data(part, b"duplicate"));
            }
            storage = frame.finish();
            assert_eq!(storage.as_ptr(), allocation);
            assert_eq!(storage, chunks.concat());
        }
        storage.resize(VIDEO_FRAGMENT_STRIDE * 4, 0xbb);
        frame.reset(false, 2, Instant::now(), storage);
        assert!(frame.write_data(1, b"end"));
        assert!(frame.write_data(0, chunks[1]));
        assert_eq!(frame.finish(), [chunks[1], &b"end"[..]].concat());
    }

    #[test]
    fn reassembles_fragmented_frames_and_repairs_missing_part() {
        let t0 = Instant::now();
        let mut rx = VideoReassembler::new(true);

        // Keyframe seq 1 in 3 parts, missing part 1
        assert!(
            rx.receive(&video_fragment(1, true, 0, 3, b"AAA"), t0)
                .is_empty()
        );
        assert!(
            rx.receive(&video_fragment(1, true, 2, 3, b"CCC"), t0)
                .is_empty()
        );

        // Before 8 ms initial repair delay, no repair yet
        assert!(rx.poll(t0 + Duration::from_millis(5)).is_empty());

        // After 8 ms, NACK repair requests missing part [1]
        let actions = rx.poll(t0 + Duration::from_millis(10));
        assert!(actions.contains(&VideoAction::RequestRepair {
            seq: 1,
            missing_parts: vec![1].into(),
        }));

        // Retransmitted part 1 arrives -> complete keyframe delivered
        let delivered = rx.receive(
            &video_fragment(1, true, 1, 3, b"BBB"),
            t0 + Duration::from_millis(25),
        );
        assert_eq!(delivered, decode_actions(1, b"AAABBBCCC".to_vec(), true));
    }

    #[test]
    fn requests_whole_frame_repair_and_backs_off_with_rtt() {
        let t0 = Instant::now();
        let mut rx = VideoReassembler::new(true);
        rx.update_rtt_ms(Some(50.0), t0);

        // Deliver keyframe seq 10
        let a = rx.receive(&video_packet(10, true, b"K10"), t0);
        assert_eq!(a.len(), 1);

        // Delta seq 12 arrives while seq 11 is wholly missing
        let a = rx.receive(
            &video_packet(12, false, b"D12"),
            t0 + Duration::from_millis(2),
        );
        assert!(a.is_empty());

        // Trigger repair_gap tracking and wait >8 ms
        let _ = rx.poll(t0 + Duration::from_millis(3));
        let req1 = rx.poll(t0 + Duration::from_millis(12));
        assert_eq!(
            req1,
            video_actions([VideoAction::RequestRepair {
                seq: 11,
                missing_parts: SmallVec::new(),
            }])
        );

        // RTT = 50 ms -> retry interval = 70 ms; must not retry at +50 ms
        assert!(rx.poll(t0 + Duration::from_millis(60)).is_empty());

        // Retries at +70 ms after first attempt
        let req2 = rx.poll(t0 + Duration::from_millis(85));
        assert_eq!(
            req2,
            video_actions([VideoAction::RequestRepair {
                seq: 11,
                missing_parts: SmallVec::new(),
            }])
        );

        // Missing seq 11 arrives -> both 11 and buffered 12 decode in order
        let recovered = rx.receive(
            &video_packet(11, false, b"D11"),
            t0 + Duration::from_millis(95),
        );
        assert_eq!(
            recovered,
            video_actions([
                VideoAction::Decode {
                    seq: 11,
                    au: b"D11".to_vec(),
                    key: false,
                },
                VideoAction::Decode {
                    seq: 12,
                    au: b"D12".to_vec(),
                    key: false,
                },
            ])
        );
        let (received, lost) = rx.take_link_stats();
        assert_eq!((received, lost), (3, 0));
    }

    #[test]
    fn keyframe_supersedes_gap_and_heartbeat_detects_tail_loss() {
        let t0 = Instant::now();
        let mut rx = VideoReassembler::new(false);

        assert_eq!(rx.receive(&video_packet(1, true, b"K1"), t0).len(), 1);
        // Heartbeat with watermark 3 exposes missing seq 2
        let actions = rx.receive(&video_heartbeat(3), t0 + Duration::from_millis(50));
        assert_eq!(actions, video_actions([VideoAction::RequestKeyframe]));
        assert_eq!(rx.gaps, 1);

        // Newer keyframe seq 5 jumps ahead and resumes decoding
        let resumed = rx.receive(
            &video_packet(5, true, b"K5"),
            t0 + Duration::from_millis(100),
        );
        assert_eq!(resumed, decode_actions(5, b"K5".to_vec(), true));
        let (received, lost) = rx.take_link_stats();
        assert_eq!(received, 2);
        assert!(lost >= 1);
    }

    fn fec_shard_packet(
        seq: u32,
        key: bool,
        parity_idx: u16,
        parts: u16,
        parity_count: u8,
        shard: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(VIDEO_FEC_HEADER_LEN + shard.len());
        out.extend_from_slice(&seq.to_le_bytes());
        out.push(VIDEO_FEC_FLAG | u8::from(key));
        out.extend_from_slice(&parity_idx.to_le_bytes());
        out.extend_from_slice(&parts.to_le_bytes());
        out.push(parity_count);
        out.extend_from_slice(shard);
        out
    }

    fn encode_test_parity(chunks: &[Vec<u8>], parity_count: usize) -> Vec<Vec<u8>> {
        let max_len = chunks.iter().map(Vec::len).max().unwrap_or(0);
        (0..parity_count)
            .map(|parity_idx| {
                let mut shard = vec![0u8; 2 + max_len];
                for (data_idx, chunk) in chunks.iter().enumerate() {
                    let coef = cauchy_coef(parity_idx, data_idx, parity_count);
                    let len = (chunk.len() as u16).to_le_bytes();
                    shard[0] ^= gf256_mul(coef, len[0]);
                    shard[1] ^= gf256_mul(coef, len[1]);
                    gf256_xor_mul(&mut shard[2..2 + chunk.len()], chunk, coef);
                }
                shard
            })
            .collect()
    }

    #[test]
    fn gf256_static_tables_and_simd_kernels_match_scalar_reference() {
        let tables = gf256_nibble_tables();
        for coef in 0..=u8::MAX {
            let table = &tables[usize::from(coef)];
            for byte in 0..=u8::MAX {
                assert_eq!(
                    gf256_mul_via_table(table, byte),
                    gf256_mul(coef, byte),
                    "nibble table mismatch coef={coef} byte={byte}"
                );
            }
        }

        let lengths = [
            0usize, 1, 7, 15, 16, 17, 31, 32, 33, 63, 64, 65, 1159, 1160, 1162,
        ];
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        let mut simd_backends_tested = Vec::new();
        for &len in &lengths {
            let src: Vec<u8> = (0..len)
                .map(|i| ((i.wrapping_mul(131) ^ (i >> 3) ^ 0x5a) & 0xff) as u8)
                .collect();
            let base: Vec<u8> = (0..len)
                .map(|i| ((i.wrapping_mul(73) ^ 0xa5) & 0xff) as u8)
                .collect();

            for coef in [0u8, 1, 2, 17, 128, 255] {
                let mut expected_xor = base.clone();
                gf256_xor_mul_scalar(&mut expected_xor, &src, &tables[usize::from(coef)]);
                let mut got_xor = base.clone();
                gf256_xor_mul(&mut got_xor, &src, coef);
                assert_eq!(got_xor, expected_xor, "xor_mul len={len} coef={coef}");

                let mut expected_mul = src.clone();
                gf256_mul_in_place_scalar(&mut expected_mul, &tables[usize::from(coef)]);
                let mut got_mul = src.clone();
                xor_mul_in_place(&mut got_mul, coef);
                assert_eq!(got_mul, expected_mul, "mul_in_place len={len} coef={coef}");
            }

            let coefs = [3u8, 19, 129, 241];
            let mut exp = [base.clone(), base.clone(), base.clone(), base.clone()];
            for (dst, &coef) in exp.iter_mut().zip(&coefs) {
                gf256_xor_mul_scalar(dst, &src, &tables[usize::from(coef)]);
            }
            let tbls = [
                &tables[usize::from(coefs[0])],
                &tables[usize::from(coefs[1])],
                &tables[usize::from(coefs[2])],
                &tables[usize::from(coefs[3])],
            ];
            #[cfg(target_arch = "x86_64")]
            {
                if std::arch::is_x86_feature_detected!("ssse3") {
                    let mut got = [base.clone(), base.clone(), base.clone(), base.clone()];
                    let (a, rest) = got.split_at_mut(1);
                    let (b, rest) = rest.split_at_mut(1);
                    let (c, d) = rest.split_at_mut(1);
                    unsafe {
                        gf256_xor_mul_4_ssse3(
                            &mut a[0], &mut b[0], &mut c[0], &mut d[0], &src, tbls,
                        );
                    }
                    assert_eq!(got, exp, "4_ssse3 mismatch len={len}");
                    if !simd_backends_tested.contains(&"ssse3") {
                        simd_backends_tested.push("ssse3");
                    }
                }
                if std::arch::is_x86_feature_detected!("avx2") {
                    let mut got = [base.clone(), base.clone(), base.clone(), base.clone()];
                    let (a, rest) = got.split_at_mut(1);
                    let (b, rest) = rest.split_at_mut(1);
                    let (c, d) = rest.split_at_mut(1);
                    unsafe {
                        gf256_xor_mul_4_avx2(
                            &mut a[0], &mut b[0], &mut c[0], &mut d[0], &src, tbls,
                        );
                    }
                    assert_eq!(got, exp, "4_avx2 mismatch len={len}");
                    if !simd_backends_tested.contains(&"avx2") {
                        simd_backends_tested.push("avx2");
                    }
                }
            }
            #[cfg(target_arch = "aarch64")]
            {
                let mut got = [base.clone(), base.clone(), base.clone(), base.clone()];
                let (a, rest) = got.split_at_mut(1);
                let (b, rest) = rest.split_at_mut(1);
                let (c, d) = rest.split_at_mut(1);
                unsafe {
                    gf256_xor_mul_4_neon(&mut a[0], &mut b[0], &mut c[0], &mut d[0], &src, tbls);
                }
                assert_eq!(got, exp, "4_neon mismatch len={len}");
                if !simd_backends_tested.contains(&"neon4") {
                    simd_backends_tested.push("neon4");
                }
            }
        }
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        println!(
            "gf256_simd_backend_execution: tested={} lengths={lengths:?}",
            simd_backends_tested.join("+")
        );
    }

    #[test]
    fn video_fec_recovers_multi_packet_losses_with_variable_tail_bit_for_bit() {
        let t0 = Instant::now();
        let mut rx = VideoReassembler::new(true);
        let parts = 24usize;
        let parity_count = 4usize;
        let chunks: Vec<Vec<u8>> = (0..parts)
            .map(|part| {
                let len = if part == parts - 1 { 317 } else { 1160 };
                (0..len)
                    .map(|i| ((part * 37 + i * 13) & 0xff) as u8)
                    .collect()
            })
            .collect();
        let parity = encode_test_parity(&chunks, parity_count);
        let dropped = [0usize, 7, 15, 23];
        for (part, chunk) in chunks.iter().enumerate() {
            if dropped.contains(&part) {
                continue;
            }
            let actions = rx.receive(
                &video_fragment(42, true, part as u16, parts as u16, chunk),
                t0 + Duration::from_millis(part as u64),
            );
            assert!(
                actions
                    .iter()
                    .all(|action| !matches!(action, VideoAction::Decode { .. }))
            );
        }
        let mut recovered = VideoActions::new();
        for (parity_idx, shard) in parity.iter().enumerate() {
            let actions = rx.receive_fec(
                &fec_shard_packet(
                    42,
                    true,
                    parity_idx as u16,
                    parts as u16,
                    parity_count as u8,
                    shard,
                ),
                t0 + Duration::from_millis(30 + parity_idx as u64),
            );
            recovered.extend(actions);
        }
        let expected = chunks.concat();
        assert_eq!(recovered, decode_actions(42, expected, true));
    }

    #[test]
    fn video_fec_matches_agent_ios_wire_golden_vectors_bit_for_bit() {
        fn hex_bytes(bytes: &str) -> Vec<u8> {
            (0..bytes.len())
                .step_by(2)
                .map(|index| u8::from_str_radix(&bytes[index..index + 2], 16).unwrap())
                .collect()
        }
        let t0 = Instant::now();
        let mut rx = VideoReassembler::new(true);
        let seq = 0x1234_5678;
        let chunks = [
            (0_u8..16).collect::<Vec<u8>>(),
            (0_u8..16).map(|i| 255 - i).collect::<Vec<u8>>(),
            vec![0xaa, 0x55, 0x00, 0xff, 0x42],
        ];
        assert!(
            rx.receive(&video_fragment(seq, true, 0, 3, &chunks[0]), t0,)
                .is_empty()
        );
        let golden = [
            hex_bytes("78563412110000030002b500f17da12d3eda542ea2d8562c572da3d9"),
            hex_bytes("78563412110100030002f200d39a054ce57ef08a067cf288f389077d"),
        ];
        let mut recovered = VideoActions::new();
        for (index, packet) in golden.iter().enumerate() {
            recovered.extend(rx.receive_fec(packet, t0 + Duration::from_millis(index as u64 + 1)));
        }
        assert_eq!(
            recovered,
            decode_actions(seq, chunks.concat(), true),
            "recovery must match the shared agent/iOS wire vectors"
        );
    }

    #[test]
    fn delayed_older_keyframes_never_move_playback_backward() {
        let t0 = Instant::now();
        let mut rx = VideoReassembler::new(true);
        assert_eq!(rx.receive(&video_packet(10, true, b"K10"), t0).len(), 1);
        let _ = rx.on_decoder_fault(t0 + Duration::from_millis(10));

        let stale = rx.receive(
            &video_packet(8, true, b"K8-stale"),
            t0 + Duration::from_millis(20),
        );
        assert!(
            stale
                .iter()
                .all(|action| !matches!(action, VideoAction::Decode { .. }))
        );

        let newer = rx.receive(
            &video_packet(11, true, b"K11"),
            t0 + Duration::from_millis(30),
        );
        assert_eq!(newer, decode_actions(11, b"K11".to_vec(), true));
    }

    #[test]
    fn rtt_tracker_ignores_stale_and_out_of_order_pongs() {
        let origin = Instant::now();
        let mut tracker = RttTracker::new(origin);

        assert_eq!(
            tracker.record_pong(100, origin + Duration::from_millis(125)),
            Some(25)
        );
        assert_eq!(
            tracker.wire_rtt_ms(origin + Duration::from_millis(130)),
            Some(25)
        );
        // Older pong ignored
        assert_eq!(
            tracker.record_pong(90, origin + Duration::from_millis(135)),
            None
        );
        // Stale after 2 seconds
        assert_eq!(tracker.current_ms(origin + Duration::from_secs(3)), None);
    }

    #[test]
    fn hello_retransmissions_do_not_seed_media_rtt() {
        let t0 = Instant::now();
        let mut sample = HelloRttSample::default();
        assert_eq!(sample.ack(t0), None);
        sample.sent(t0);
        assert_eq!(
            sample.ack(t0 + Duration::from_millis(20)),
            Some(Duration::from_millis(20))
        );
        for ms in (50..2_000).step_by(50) {
            sample.sent(t0 + Duration::from_millis(ms));
        }
        assert_eq!(sample.ack(t0 + Duration::from_secs(2)), None);
        let rx = VideoReassembler::new(true);
        assert!(rx.repair_retry_interval() < VideoReassembler::KEYFRAME_INFLIGHT_RETRY_AGE);
    }

    #[test]
    fn fresh_rtt_advances_pending_repairs_before_keyframe_retention() {
        let t0 = Instant::now();
        let mut rx = VideoReassembler::new(true);
        rx.update_rtt_ms(Some(2_000.0), t0);
        rx.receive(&video_fragment(42, true, 0, 2, b"K0"), t0);
        assert!(
            rx.poll(t0 + Duration::from_millis(10))
                .iter()
                .any(|a| matches!(a, VideoAction::RequestRepair { .. }))
        );
        assert!(rx.repair_requests[&42].retry_at > t0 + Duration::from_millis(1_200));
        let fresh = t0 + Duration::from_millis(100);
        rx.update_rtt_ms(Some(20.0), fresh);
        assert_eq!(rx.repair_requests[&42].retry_at, fresh);
        assert!(
            rx.poll(fresh)
                .iter()
                .any(|a| matches!(a, VideoAction::RequestRepair { seq: 42, .. }))
        );
        assert!(
            rx.receive(
                &video_fragment(42, true, 1, 2, b"K1"),
                fresh + Duration::from_millis(20)
            )
            .iter()
            .any(|a| matches!(a, VideoAction::Decode { seq: 42, .. }))
        );
    }

    #[test]
    fn udp_handshake_rtt_seed_remains_usable_until_first_pong() {
        let origin = Instant::now();
        let mut tracker = RttTracker::new(origin);
        tracker.seed(Duration::from_millis(300), origin);
        assert_eq!(tracker.wire_rtt_ms(origin), Some(300));
        assert_eq!(
            tracker.record_pong(0, origin + Duration::from_millis(20)),
            Some(20)
        );
        assert_eq!(
            tracker.wire_rtt_ms(origin + Duration::from_millis(21)),
            Some(20)
        );
    }

    #[test]
    fn sequence_wraparound_preserves_forward_order_and_rejects_stale_frames() {
        let t0 = Instant::now();
        let mut rx = VideoReassembler::new(true);
        let key = rx.receive(&video_packet(u32::MAX, true, b"Kmax"), t0);
        assert_eq!(key, decode_actions(u32::MAX, b"Kmax".to_vec(), true));
        let wrapped = rx.receive(
            &video_packet(0, false, b"D0"),
            t0 + Duration::from_millis(16),
        );
        assert_eq!(wrapped, decode_actions(0, b"D0".to_vec(), false));
        let stale = rx.receive(
            &video_packet(u32::MAX - 1, true, b"Kstale"),
            t0 + Duration::from_millis(32),
        );
        assert!(
            stale
                .iter()
                .all(|action| !matches!(action, VideoAction::Decode { .. }))
        );
    }

    #[test]
    fn video_fec_handles_interleaved_parity_and_insufficient_shards_without_corruption() {
        let t0 = Instant::now();
        let mut rx = VideoReassembler::new(true);
        let parts = 12usize;
        let parity_count = 3usize;
        let chunks: Vec<Vec<u8>> = (0..parts)
            .map(|part| {
                let len = match part {
                    3 => 91,
                    11 => 517,
                    _ => 1160,
                };
                (0..len)
                    .map(|i| ((part * 53 + i * 7) & 0xff) as u8)
                    .collect()
            })
            .collect();
        let parity = encode_test_parity(&chunks, parity_count);
        let dropped = [3usize, 5, 11];

        // First parity arriving before all data creates a partial entry but cannot yet recover.
        assert!(
            rx.receive_fec(
                &fec_shard_packet(77, true, 2, parts as u16, parity_count as u8, &parity[2]),
                t0,
            )
            .is_empty()
        );
        for (part, chunk) in chunks.iter().enumerate() {
            if dropped.contains(&part) {
                continue;
            }
            assert!(
                rx.receive(
                    &video_fragment(77, true, part as u16, parts as u16, chunk),
                    t0 + Duration::from_micros(part as u64 * 100),
                )
                .iter()
                .all(|action| !matches!(action, VideoAction::Decode { .. }))
            );
        }
        // One additional shard is insufficient for three missing data shards.
        assert!(
            rx.receive_fec(
                &fec_shard_packet(77, true, 0, parts as u16, parity_count as u8, &parity[0]),
                t0 + Duration::from_millis(2),
            )
            .is_empty()
        );
        let recovered = rx.receive_fec(
            &fec_shard_packet(77, true, 1, parts as u16, parity_count as u8, &parity[1]),
            t0 + Duration::from_millis(3),
        );
        assert_eq!(recovered, decode_actions(77, chunks.concat(), true));
    }

    #[test]
    fn sustained_35mbps_fragmented_4k_stream_completes_every_frame() {
        let t0 = Instant::now();
        let mut rx = VideoReassembler::new(true);
        let full = [0x5au8; VIDEO_FRAGMENT_STRIDE];
        let mut decoded = 0usize;
        for frame in 0..300u32 {
            let key = frame.is_multiple_of(120);
            let size: usize = if key { 235_000 } else { 57_000 };
            let parts = size.div_ceil(VIDEO_FRAGMENT_STRIDE);
            let seq = frame + 1;
            for part in 0..parts {
                let len = if part == parts - 1 {
                    size - part * VIDEO_FRAGMENT_STRIDE
                } else {
                    VIDEO_FRAGMENT_STRIDE
                };
                let actions = rx.receive(
                    &video_fragment(seq, key, part as u16, parts as u16, &full[..len]),
                    t0 + Duration::from_micros(u64::from(frame) * 16_666 + part as u64 * 180),
                );
                decoded += actions
                    .iter()
                    .filter(|action| matches!(action, VideoAction::Decode { seq: got, .. } if *got == seq))
                    .count();
                for action in actions {
                    if let VideoAction::Decode { au, .. } = action {
                        rx.recycle_decoded_frame(au);
                    }
                }
            }
        }
        assert_eq!(decoded, 300);
        assert_eq!(rx.gaps, 0);
    }

    #[cfg(test)]
    mod hot_path_benchmarks {
        #![allow(dead_code)]

        use super::*;
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::collections::BTreeMap;
        use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

        const UDP_VIDEO_CHUNK: usize = 1160;
        const FRAME_COUNT: usize = 300;
        const WARMUP_FRAMES: usize = 30;
        const ONE_WAY_US: u64 = 10_000;
        const REPAIR_TURNAROUND_US: u64 = 20_000;

        struct CountingAllocator;

        static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
        static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

        unsafe impl GlobalAlloc for CountingAllocator {
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                let ptr = unsafe { System.alloc(layout) };
                if !ptr.is_null() {
                    ALLOC_COUNT.fetch_add(1, AtomicOrdering::Relaxed);
                    ALLOC_BYTES.fetch_add(layout.size() as u64, AtomicOrdering::Relaxed);
                }
                ptr
            }

            unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
                unsafe { System.dealloc(ptr, layout) }
            }
        }

        #[global_allocator]
        static BENCH_ALLOCATOR: CountingAllocator = CountingAllocator;

        #[derive(Default, Clone, Copy)]
        struct AllocSnapshot {
            count: u64,
            bytes: u64,
        }

        impl AllocSnapshot {
            fn now() -> Self {
                Self {
                    count: ALLOC_COUNT.load(AtomicOrdering::Relaxed),
                    bytes: ALLOC_BYTES.load(AtomicOrdering::Relaxed),
                }
            }

            fn delta(self, before: Self) -> Self {
                Self {
                    count: self.count - before.count,
                    bytes: self.bytes - before.bytes,
                }
            }
        }

        struct BenchFrame {
            seq: u32,
            key: bool,
            capture_us: u64,
            packets: Vec<Vec<u8>>,
            parity_packets: Vec<Vec<u8>>,
            lost_initially: Vec<bool>,
            parity_lost_initially: Vec<bool>,
        }

        #[derive(Clone)]
        enum BenchEvent {
            Poll,
            SendFrame {
                frame: usize,
            },
            SendRepair {
                frame: usize,
                part: usize,
            },
            Data {
                frame: usize,
                part: usize,
                repair: bool,
            },
            Parity {
                frame: usize,
                part: usize,
            },
        }

        #[derive(Default)]
        struct BenchMetrics {
            latencies_ms: Vec<f64>,
            receive_cpu_ns: Vec<u64>,
            receive_allocs: Vec<u64>,
            receive_alloc_bytes: Vec<u64>,
            completed: usize,
            fec_recovered: usize,
            repair_requests: usize,
            keyframe_requests: usize,
        }

        fn percentile(sorted: &mut [f64], q: f64) -> f64 {
            if sorted.is_empty() {
                return 0.0;
            }
            sorted.sort_by(f64::total_cmp);
            let index = ((sorted.len() - 1) as f64 * q).round() as usize;
            sorted[index]
        }

        fn stats(values: &[f64]) -> serde_json::Value {
            let mut sorted = values.to_vec();
            let mean = if values.is_empty() {
                0.0
            } else {
                values.iter().sum::<f64>() / values.len() as f64
            };
            let variance = if values.is_empty() {
                0.0
            } else {
                values
                    .iter()
                    .map(|value| (*value - mean).powi(2))
                    .sum::<f64>()
                    / values.len() as f64
            };
            serde_json::json!({
                "mean": mean,
                "p50": percentile(&mut sorted, 0.50),
                "p95": percentile(&mut sorted, 0.95),
                "p99": percentile(&mut sorted, 0.99),
                "variance": variance,
                "samples": values.len(),
            })
        }

        fn bench_cpu_features() -> serde_json::Value {
            let mut simd_features: Vec<&str> = Vec::new();
            #[cfg(target_arch = "x86_64")]
            {
                if std::arch::is_x86_feature_detected!("ssse3") {
                    simd_features.push("ssse3");
                }
                if std::arch::is_x86_feature_detected!("avx2") {
                    simd_features.push("avx2");
                }
            }
            #[cfg(target_arch = "aarch64")]
            {
                simd_features.push("neon");
            }
            serde_json::json!({
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "simd_features": simd_features,
                "cpu_pinning": "not pinned by this harness",
            })
        }

        fn rng_next(state: &mut u64) -> u64 {
            *state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *state >> 32
        }

        fn frame_size(profile: &str, frame: usize) -> usize {
            let key = frame.is_multiple_of(120);
            match (profile, key) {
                ("1080p60", true) => 92_000 + (frame * 7_919) % 22_000,
                ("1080p60", false) => 23_000 + (frame * 7_919) % 11_000,
                ("4k60", true) => 235_000 + (frame * 7_919) % 55_000,
                ("4k60", false) => 57_000 + (frame * 7_919) % 25_000,
                _ => unreachable!(),
            }
        }

        fn gf256_multiply_table() -> &'static [u8; 256 * 256] {
            static TABLE: std::sync::OnceLock<Box<[u8; 256 * 256]>> = std::sync::OnceLock::new();
            TABLE.get_or_init(|| {
                let mut exp = [0u8; 512];
                let mut log = [0u8; 256];
                let mut x = 1u16;
                for i in 0..255 {
                    exp[i] = x as u8;
                    exp[i + 255] = x as u8;
                    log[x as usize] = i as u8;
                    x <<= 1;
                    if x & 0x100 != 0 {
                        x ^= 0x11d;
                    }
                }
                let mut table = Box::new([0u8; 256 * 256]);
                for a in 1..256 {
                    for b in 1..256 {
                        table[(a << 8) | b] = exp[log[a] as usize + log[b] as usize];
                    }
                }
                table
            })
        }

        fn gf256_mul(a: u8, b: u8) -> u8 {
            gf256_multiply_table()[(usize::from(a) << 8) | usize::from(b)]
        }

        fn gf256_inv(a: u8) -> u8 {
            let mut result = 1u8;
            for _ in 0..254 {
                result = gf256_mul(result, a);
            }
            result
        }

        fn cauchy_coef(parity_idx: usize, data_idx: usize, parity_count: usize) -> u8 {
            gf256_inv((parity_idx as u8) ^ ((parity_count + data_idx) as u8))
        }

        fn encode_parity(chunks: &[Vec<u8>], parity_count: usize) -> Vec<Vec<u8>> {
            let max_len = chunks.iter().map(Vec::len).max().unwrap_or(0);
            (0..parity_count)
                .map(|parity_idx| {
                    let mut shard = vec![0u8; 2 + max_len];
                    for (data_idx, chunk) in chunks.iter().enumerate() {
                        let coef = cauchy_coef(parity_idx, data_idx, parity_count);
                        let len = chunk.len() as u16;
                        shard[0] ^= gf256_mul(coef, len.to_le_bytes()[0]);
                        shard[1] ^= gf256_mul(coef, len.to_le_bytes()[1]);
                        for (out, &byte) in shard[2..2 + chunk.len()].iter_mut().zip(chunk) {
                            *out ^= gf256_mul(coef, byte);
                        }
                    }
                    shard
                })
                .collect()
        }

        fn video_fragment_packet(
            seq: u32,
            key: bool,
            part: u16,
            parts: u16,
            payload: &[u8],
        ) -> Vec<u8> {
            let mut out = Vec::with_capacity(9 + payload.len());
            out.extend_from_slice(&seq.to_le_bytes());
            out.push((if key { 1 } else { 0 }) | 2);
            out.extend_from_slice(&part.to_le_bytes());
            out.extend_from_slice(&parts.to_le_bytes());
            out.extend_from_slice(payload);
            out
        }

        fn fec_packet(
            seq: u32,
            key: bool,
            part: u16,
            parts: u16,
            parity_count: u8,
            shard: &[u8],
        ) -> Vec<u8> {
            let mut out = Vec::with_capacity(10 + shard.len());
            out.extend_from_slice(&seq.to_le_bytes());
            out.push(0x10 | u8::from(key));
            out.extend_from_slice(&part.to_le_bytes());
            out.extend_from_slice(&parts.to_le_bytes());
            out.push(parity_count);
            out.extend_from_slice(shard);
            out
        }

        fn loss_marks(count: usize, loss_rate: f64, seed: u64) -> Vec<bool> {
            let mut out = vec![false; count];
            let mut rng = seed;
            let mut burst_left = 0usize;
            for slot in &mut out {
                if burst_left > 0 {
                    *slot = true;
                    burst_left -= 1;
                    continue;
                }
                // Burst starts at half the target rate and average length two,
                // producing clustered loss at approximately the requested rate.
                if (rng_next(&mut rng) % 1_000_000) as f64 / 1_000_000.0 < loss_rate / 2.0 {
                    *slot = true;
                    burst_left = 1 + (rng_next(&mut rng) % 2) as usize;
                }
            }
            out
        }

        fn parity_count_for(parts: usize, key: bool, loss_rate: f64) -> usize {
            if !(2..=239).contains(&parts) {
                return 0;
            }
            if key {
                return (parts * 15).div_ceil(100).clamp(2, 16);
            }
            let percent = (loss_rate * 250.0).ceil().clamp(10.0, 25.0) as usize;
            (parts * percent).div_ceil(100).clamp(1, 12)
        }

        fn build_scenario(profile: &str, loss_rate: f64) -> Vec<BenchFrame> {
            let mut frames = Vec::with_capacity(FRAME_COUNT);
            for index in 0..FRAME_COUNT {
                let key = index % 120 == 0;
                let size = frame_size(profile, index);
                let mut rng = (index as u64 + 1).wrapping_mul(0x9e3779b97f4a7c15);
                let payload: Vec<u8> = (0..size)
                    .map(|i| {
                        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                        ((rng >> 32) as u8) ^ (i as u8)
                    })
                    .collect();
                let chunks: Vec<&[u8]> = payload.chunks(UDP_VIDEO_CHUNK).collect();
                let chunk_vecs: Vec<Vec<u8>> = chunks.iter().map(|chunk| chunk.to_vec()).collect();
                let seq = index as u32 + 1;
                let parts = chunk_vecs.len();
                let packets = chunk_vecs
                    .iter()
                    .enumerate()
                    .map(|(part, chunk)| {
                        video_fragment_packet(seq, key, part as u16, parts as u16, chunk)
                    })
                    .collect::<Vec<_>>();
                let parity_count = parity_count_for(parts, key, loss_rate);
                let parity_shards = encode_parity(&chunk_vecs, parity_count);
                let parity_packets = parity_shards
                    .iter()
                    .enumerate()
                    .map(|(part, shard)| {
                        fec_packet(
                            seq,
                            key,
                            part as u16,
                            parts as u16,
                            parity_count as u8,
                            shard,
                        )
                    })
                    .collect::<Vec<_>>();
                let shard_count = packets.len() + parity_packets.len();
                let losses = loss_marks(shard_count, loss_rate, 42 + index as u64);
                let lost_initially = losses[..packets.len()].to_vec();
                let parity_lost_initially = losses[packets.len()..].to_vec();
                let capture_us = (index as u64 * 1_000_000) / 60;
                frames.push(BenchFrame {
                    seq,
                    key,
                    capture_us,
                    packets,
                    parity_packets,
                    lost_initially,
                    parity_lost_initially,
                });
            }
            frames
        }

        fn serialize_packet(
            link_busy_until_us: &mut u64,
            ready_us: u64,
            packet_len: usize,
            wire_rate: f64,
        ) -> u64 {
            let duration_us = (packet_len as f64 * 8.0 / wire_rate * 1_000_000.0).ceil() as u64;
            *link_busy_until_us = (*link_busy_until_us).max(ready_us) + duration_us;
            *link_busy_until_us
        }

        #[test]
        fn shared_link_serializes_overlapping_frames_and_repairs() {
            let mut link_busy_until_us = 0;
            let wire_rate = 8_000_000.0;
            // A frame's data and parity still occupy the link when the next
            // frame and then a repair become ready to send.
            let data = serialize_packet(&mut link_busy_until_us, 0, 1000, wire_rate);
            let parity = serialize_packet(&mut link_busy_until_us, 0, 1000, wire_rate);
            let next_frame = serialize_packet(&mut link_busy_until_us, 500, 1000, wire_rate);
            let repair = serialize_packet(&mut link_busy_until_us, 700, 1000, wire_rate);
            let next_repair = serialize_packet(&mut link_busy_until_us, 700, 1000, wire_rate);
            assert_eq!(
                [data, parity, next_frame, repair, next_repair],
                [1000, 2000, 3000, 4000, 5000]
            );
            assert_eq!(
                serialize_packet(&mut link_busy_until_us, 10_000, 1000, wire_rate),
                11_000
            );
        }

        fn run_reassembly_scenario(profile: &str, loss_rate: f64) -> serde_json::Value {
            let frames = build_scenario(profile, loss_rate);
            let bitrate = if profile == "1080p60" {
                15_000_000.0
            } else {
                35_000_000.0
            };
            let wire_rate = bitrate * 1.5;
            let mut events: BTreeMap<(u64, u32), BenchEvent> = BTreeMap::new();
            let mut event_id = 0u32;
            let mut jitter_rng = 12345u64;
            for (index, frame) in frames.iter().enumerate() {
                events.insert(
                    (frame.capture_us, event_id),
                    BenchEvent::SendFrame { frame: index },
                );
                event_id += 1;
            }
            let end_us = frames.last().map_or(0, |frame| frame.capture_us) + 2_000_000;
            for at in (0..end_us).step_by(5_000) {
                events.insert((at, event_id), BenchEvent::Poll);
                event_id += 1;
            }

            let base = Instant::now();
            let mut rx = VideoReassembler::new(true);
            let measure_after_us = frames[WARMUP_FRAMES].capture_us;
            let mut metrics = BenchMetrics::default();
            let mut completed_at: Vec<Option<u64>> = vec![None; frames.len()];
            let mut repair_rng = 77u64;
            let mut link_busy_until_us = 0u64;
            while let Some(((at, _), event)) = events.pop_first() {
                let now = base + Duration::from_micros(at);
                let actions = match event {
                    BenchEvent::SendFrame { frame: index } => {
                        let frame = &frames[index];
                        for (part, packet) in frame.packets.iter().enumerate() {
                            let sent_at = serialize_packet(
                                &mut link_busy_until_us,
                                at,
                                packet.len(),
                                wire_rate,
                            );
                            if !frame.lost_initially[part] {
                                let jitter = rng_next(&mut jitter_rng) % 2_000;
                                events.insert(
                                    (sent_at + ONE_WAY_US + jitter, event_id),
                                    BenchEvent::Data {
                                        frame: index,
                                        part,
                                        repair: false,
                                    },
                                );
                                event_id += 1;
                            }
                        }
                        for (part, packet) in frame.parity_packets.iter().enumerate() {
                            let sent_at = serialize_packet(
                                &mut link_busy_until_us,
                                at,
                                packet.len(),
                                wire_rate,
                            );
                            if !frame.parity_lost_initially[part] {
                                let jitter = rng_next(&mut jitter_rng) % 2_000;
                                events.insert(
                                    (sent_at + ONE_WAY_US + jitter, event_id),
                                    BenchEvent::Parity { frame: index, part },
                                );
                                event_id += 1;
                            }
                        }
                        continue;
                    }
                    BenchEvent::SendRepair { frame, part } => {
                        let sent_at = serialize_packet(
                            &mut link_busy_until_us,
                            at,
                            frames[frame].packets[part].len(),
                            wire_rate,
                        );
                        let jitter = rng_next(&mut jitter_rng) % 2_000;
                        events.insert(
                            (sent_at + ONE_WAY_US + jitter, event_id),
                            BenchEvent::Data {
                                frame,
                                part,
                                repair: true,
                            },
                        );
                        event_id += 1;
                        continue;
                    }
                    BenchEvent::Poll => {
                        let started = Instant::now();
                        let before = AllocSnapshot::now();
                        let actions = rx.poll(now);
                        let after = AllocSnapshot::now();
                        let elapsed = started.elapsed().as_nanos() as u64;
                        let delta = after.delta(before);
                        if at >= measure_after_us {
                            metrics.receive_cpu_ns.push(elapsed);
                            metrics.receive_allocs.push(delta.count);
                            metrics.receive_alloc_bytes.push(delta.bytes);
                        }
                        actions
                    }
                    BenchEvent::Data {
                        frame,
                        part,
                        repair,
                    } => {
                        if repair
                            && (rng_next(&mut repair_rng) % 1_000_000) as f64 / 1_000_000.0
                                < loss_rate
                        {
                            continue;
                        }
                        let packet = &frames[frame].packets[part];
                        let started = Instant::now();
                        let before = AllocSnapshot::now();
                        let actions = rx.receive(packet, now);
                        let after = AllocSnapshot::now();
                        let elapsed = started.elapsed().as_nanos() as u64;
                        let delta = after.delta(before);
                        if at >= measure_after_us {
                            metrics.receive_cpu_ns.push(elapsed);
                            metrics.receive_allocs.push(delta.count);
                            metrics.receive_alloc_bytes.push(delta.bytes);
                        }
                        actions
                    }
                    BenchEvent::Parity { frame, part } => {
                        let packet = &frames[frame].parity_packets[part];
                        let started = Instant::now();
                        let before = AllocSnapshot::now();
                        let actions = rx.receive_fec(packet, now);
                        let after = AllocSnapshot::now();
                        let elapsed = started.elapsed().as_nanos() as u64;
                        let delta = after.delta(before);
                        if at >= measure_after_us {
                            metrics.receive_cpu_ns.push(elapsed);
                            metrics.receive_allocs.push(delta.count);
                            metrics.receive_alloc_bytes.push(delta.bytes);
                        }
                        actions
                    }
                };
                for action in actions {
                    match action {
                        VideoAction::Decode { seq, au, .. } => {
                            let index = (seq - 1) as usize;
                            if index < frames.len() && completed_at[index].is_none() {
                                completed_at[index] = Some(at);
                                if index >= WARMUP_FRAMES {
                                    metrics.completed += 1;
                                }
                            }
                            rx.recycle_decoded_frame(au);
                        }
                        VideoAction::RequestKeyframe => metrics.keyframe_requests += 1,
                        VideoAction::RequestRepair { seq, missing_parts } => {
                            metrics.repair_requests += 1;
                            let index = (seq - 1) as usize;
                            if index >= frames.len() {
                                continue;
                            }
                            let parts: Vec<usize> = if missing_parts.is_empty() {
                                (0..frames[index].packets.len()).collect()
                            } else {
                                missing_parts
                                    .iter()
                                    .map(|part| usize::from(*part))
                                    .collect()
                            };
                            for part in parts {
                                if part < frames[index].packets.len() {
                                    events.insert(
                                        // The request reaches the sender before
                                        // the response traverses the shared link.
                                        (at + REPAIR_TURNAROUND_US - ONE_WAY_US, event_id),
                                        BenchEvent::SendRepair { frame: index, part },
                                    );
                                    event_id += 1;
                                }
                            }
                        }
                    }
                }
            }
            metrics.latencies_ms = frames
                .iter()
                .enumerate()
                .zip(&completed_at)
                .filter_map(|((index, frame), complete)| {
                    (index >= WARMUP_FRAMES)
                        .then_some(*complete)
                        .flatten()
                        .map(|done| (done - frame.capture_us) as f64 / 1000.0)
                })
                .collect();
            let completed_payload_bytes: usize = frames
                .iter()
                .enumerate()
                .zip(&completed_at)
                .filter(|((index, _), complete)| *index >= WARMUP_FRAMES && complete.is_some())
                .map(|((_, frame), _)| {
                    frame
                        .packets
                        .iter()
                        .map(|packet| packet.len().saturating_sub(9))
                        .sum::<usize>()
                })
                .sum();
            let measured_duration_s = (FRAME_COUNT - WARMUP_FRAMES) as f64 / 60.0;
            let alloc_frames = metrics.completed.max(1) as f64;
            let total_allocs: u64 = metrics.receive_allocs.iter().sum();
            let total_alloc_bytes: u64 = metrics.receive_alloc_bytes.iter().sum();
            let total_cpu_ns: u64 = metrics.receive_cpu_ns.iter().sum();
            let cpu_ms: Vec<f64> = metrics
                .receive_cpu_ns
                .iter()
                .map(|v| *v as f64 / 1e6)
                .collect();
            serde_json::json!({
                "profile": profile,
                "loss_rate": loss_rate,
                "frames": FRAME_COUNT,
                "measured_frames": FRAME_COUNT - WARMUP_FRAMES,
                "completed_frames": metrics.completed,
                "incomplete_frames": FRAME_COUNT - WARMUP_FRAMES - metrics.completed,
                "completion_percent": metrics.completed as f64 * 100.0 / (FRAME_COUNT - WARMUP_FRAMES) as f64,
                "media_goodput_mbps": completed_payload_bytes as f64 * 8.0 / measured_duration_s / 1e6,
                "offered_video_bitrate_mbps": bitrate / 1e6,
                "latency_ms": stats(&metrics.latencies_ms),
                "receive_cpu_ms_per_call": stats(&cpu_ms),
                "receive_cpu_ms_total": total_cpu_ns as f64 / 1e6,
                "allocations_per_completed_frame": total_allocs as f64 / alloc_frames,
                "allocated_bytes_per_completed_frame": total_alloc_bytes as f64 / alloc_frames,
                "repair_requests": metrics.repair_requests,
                "keyframe_requests": metrics.keyframe_requests,
            })
        }

        fn annexb_test_frame(size: usize, seed: usize) -> Vec<u8> {
            let slices = 4;
            let mut out = Vec::with_capacity(size + slices * 8);
            let payload_len = size / slices;
            for slice in 0..slices {
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.push(if slice == 0 { 5 } else { 1 });
                for i in 1..payload_len {
                    let mut byte = (i.wrapping_mul(37) ^ seed.wrapping_mul(113) ^ slice) as u8;
                    let len = out.len();
                    if byte == 1 && len >= 2 && out[len - 1] == 0 && out[len - 2] == 0 {
                        // Compressed H.264 uses emulation prevention exactly so
                        // payload bytes do not accidentally form a start code.
                        byte = 3;
                    }
                    out.push(byte);
                }
            }
            out
        }

        #[cfg(target_os = "macos")]
        fn run_conversion_benchmark(profile: &str) -> serde_json::Value {
            let sizes = [
                frame_size(profile, 1),
                frame_size(profile, 2),
                frame_size(profile, 3),
            ];
            let frames: Vec<Vec<u8>> = sizes
                .iter()
                .enumerate()
                .map(|(i, size)| annexb_test_frame(*size, i + 1))
                .collect();
            let mut scratch = Vec::new();
            let mut parameters = ParameterSets::default();
            // Warm the reusable output allocation outside the measured region.
            for frame in &frames {
                crate::decoder::avcc_into(frame, Codec::H264, &mut parameters, &mut scratch);
            }
            let mut cpu_ns = Vec::new();
            let mut alloc_counts = Vec::new();
            let mut alloc_bytes = Vec::new();
            for iteration in 0..FRAME_COUNT {
                let frame = &frames[iteration % frames.len()];
                let before = AllocSnapshot::now();
                let started = Instant::now();
                crate::decoder::avcc_into(frame, Codec::H264, &mut parameters, &mut scratch);
                cpu_ns.push(started.elapsed().as_nanos() as u64);
                let delta = AllocSnapshot::now().delta(before);
                alloc_counts.push(delta.count);
                alloc_bytes.push(delta.bytes);
            }
            let cpu_ms: Vec<f64> = cpu_ns.iter().map(|v| *v as f64 / 1e6).collect();
            serde_json::json!({
                "profile": profile,
                "conversion_cpu_ms_per_frame": stats(&cpu_ms),
                "allocations_per_frame": alloc_counts.iter().sum::<u64>() as f64 / FRAME_COUNT as f64,
                "allocated_bytes_per_frame": alloc_bytes.iter().sum::<u64>() as f64 / FRAME_COUNT as f64,
            })
        }

        #[cfg(target_os = "macos")]
        fn ffmpeg_h264_access_units(profile: &str) -> Option<Vec<Vec<u8>>> {
            let (size, bitrate) = if profile == "1080p60" {
                ("1920x1080", "15M")
            } else {
                ("3840x2160", "35M")
            };
            let output = std::process::Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc2=size={size}:rate=60"),
                    "-frames:v",
                    "72",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "veryfast",
                    "-tune",
                    "zerolatency",
                    "-x264-params",
                    "keyint=120:min-keyint=120:aud=1:scenecut=0",
                    "-b:v",
                    bitrate,
                    "-maxrate",
                    bitrate,
                    "-bufsize",
                    "8M",
                    "-f",
                    "h264",
                    "-",
                ])
                .output()
                .ok()?;
            if !output.status.success() || output.stdout.is_empty() {
                return None;
            }
            let mut units = Vec::new();
            let mut current = Vec::new();
            for nal in crate::decoder::annexb_nals(&output.stdout) {
                let nal_type = nal.first().map(|first| first & 0x1f).unwrap_or(0);
                if nal_type == 9 {
                    if !current.is_empty() {
                        units.push(std::mem::take(&mut current));
                    }
                    continue;
                }
                current.extend_from_slice(&[0, 0, 1]);
                current.extend_from_slice(nal);
            }
            if !current.is_empty() {
                units.push(current);
            }
            (units.len() >= 30).then_some(units)
        }

        #[cfg(target_os = "macos")]
        fn h264_unit_is_key(au: &[u8]) -> bool {
            crate::decoder::annexb_nals(au)
                .iter()
                .any(|nal| nal.first().is_some_and(|first| first & 0x1f == 5))
        }

        #[cfg(target_os = "macos")]
        fn av1_scrolling_workload(width: usize, height: usize) -> String {
            // Two dense editor panes scroll beneath fixed app chrome. Text edges,
            // line numbers, code blocks and colored previews stress screen-content
            // prediction at full resolution, with a full viewport of motion per second.
            let scale = height / 1080;
            let font = 16 * scale;
            let line = 24 * scale;
            let page_height = height * 4;
            let mut filters = vec![format!(
                "color=c=0x171b25:size={width}x{page_height}:rate=60"
            )];
            let code = [
                "pub async fn receive_video_frame(socket, decoder) {",
                "    let packet = socket.receive().await?;",
                "    let frame = video.assemble(packet.sequence(), packet.data());",
                "    if frame.is_keyframe() { decoder.reset_references(); }",
                "    decoder.submit(frame.data(), frame.sequence())?;",
                "    renderer.present(decoder.next_frame().await?);",
                "    stats.record_latency(frame.timestamp().elapsed());",
                "}",
            ];
            for row in 0..page_height / line {
                for pane in 0..2 {
                    let x = pane * (width / 2) + 32 * scale;
                    let y = row * line;
                    let color = ["0xc1cad9", "0x7db6ee", "0x9bd5a5", "0xe9b881"][row % 4];
                    filters.push(format!(
                        "drawtext=font=Menlo:fontsize={font}:fontcolor={color}:x={x}:y={y}:text='{:04}  {}'",
                        row + 1, code[(row + pane * 3) % code.len()]
                    ));
                }
                if row % 12 == 0 {
                    filters.push(format!(
                        "drawbox=x={}:y={}:w={}:h={}:color=0x315e80:t=fill",
                        width - 260 * scale,
                        row * line,
                        200 * scale,
                        16 * scale
                    ));
                }
            }
            filters.push(format!(
                "crop={width}:{height}:0:'mod(n*{}, {})'",
                18 * scale,
                page_height - height
            ));
            filters.push(format!(
                "drawbox=x=0:y=0:w=iw:h={}:color=0x293345:t=fill",
                48 * scale
            ));
            filters.push(format!("drawtext=font=Menlo:fontsize={font}:fontcolor=white:x=32:y={}:text='nanoctl     session.rs                          decoder.rs'", 16 * scale));
            filters.join(",")
        }

        #[cfg(target_os = "macos")]
        fn ffmpeg_av1_temporal_units(profile: &str) -> Result<Vec<Vec<u8>>> {
            let (width, height, bitrate) = if profile == "1080p60" {
                (1920, 1080, "15M")
            } else {
                (3840, 2160, "35M")
            };
            let output = std::process::Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &av1_scrolling_workload(width, height),
                    "-frames:v",
                    "72",
                    "-pix_fmt",
                    "yuv420p",
                    "-c:v",
                    "libsvtav1",
                    "-preset",
                    "8",
                    "-g",
                    "120",
                    // SVT low-delay prediction disables reordered B frames and
                    // lookahead, matching the host's no-reordering streaming mode.
                    "-svtav1-params",
                    "pred-struct=1:lookahead=0:enable-tf=0:rc=2",
                    "-b:v",
                    bitrate,
                    "-bsf:v",
                    "av1_metadata=td=insert",
                    "-f",
                    "obu",
                    "-",
                ])
                .output()
                .context("Could not run ffmpeg for the AV1 scrolling fixture")?;
            if !output.status.success() {
                return Err(anyhow!(
                    "AV1 fixture encoding failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                ));
            }
            let units: Vec<Vec<u8>> = crate::decoder::av1_temporal_units(&output.stdout)
                .into_iter()
                .map(|unit| unit.to_vec())
                .collect();
            if units.len() != 72 {
                return Err(anyhow!(
                    "AV1 fixture contains {} frames, expected 72",
                    units.len()
                ));
            }
            Ok(units)
        }

        #[cfg(target_os = "macos")]
        enum Av1Benchmark {
            Completed(serde_json::Value),
            SkippedUnsupported,
        }

        #[cfg(target_os = "macos")]
        fn av1_benchmark_report(
            profile: &str,
            outcome: Result<Av1Benchmark>,
        ) -> Result<serde_json::Value> {
            Ok(match outcome? {
                Av1Benchmark::Completed(report) => report,
                Av1Benchmark::SkippedUnsupported => serde_json::json!({
                    "profile": profile,
                    "decode_benchmark": "skipped",
                    "reason": "VideoToolbox AV1 hardware decode unavailable",
                }),
            })
        }

        #[cfg(target_os = "macos")]
        fn benchmark_callback<T>(
            outcome: std::result::Result<
                std::result::Result<T, String>,
                std::sync::mpsc::RecvTimeoutError,
            >,
            index: usize,
        ) -> Result<T> {
            outcome
                .with_context(|| {
                    format!("AV1 decoder callback timeout or disconnect on frame {index}")
                })?
                .map_err(|error| anyhow!("AV1 decoder callback failed on frame {index}: {error}"))
        }

        #[cfg(target_os = "macos")]
        fn run_av1_decode_benchmark(profile: &str) -> Result<Av1Benchmark> {
            if !Codec::Av1.hardware() {
                return Ok(Av1Benchmark::SkippedUnsupported);
            }
            let frames = ffmpeg_av1_temporal_units(profile)?;
            let (sender, receiver) = std::sync::mpsc::channel();
            let mut decoder = Decoder::new(Codec::Av1, sender);
            let mut latency_ms = Vec::new();
            let mut submit_cpu_ms = Vec::new();
            let mut alloc_counts = Vec::new();
            let mut alloc_bytes = Vec::new();
            let mut output_format = None;
            let mut stage_ns = [
                Vec::<u64>::new(),
                Vec::<u64>::new(),
                Vec::<u64>::new(),
                Vec::<u64>::new(),
                Vec::<u64>::new(),
            ];
            let warmup = 3usize;
            for (index, au) in frames.iter().enumerate() {
                let key = index == 0;
                let before = AllocSnapshot::now();
                let started = Instant::now();
                decoder
                    .decode(au, key, index as u32 + 1)
                    .with_context(|| format!("AV1 decode submit failed on frame {index}"))?;
                let stages = decoder.last_decode_stage_ns;
                let submit_ns = started.elapsed().as_nanos() as u64;
                let outcome = receiver.recv_timeout(Duration::from_millis(250));
                let latency = started.elapsed().as_nanos() as u64;
                let delta = AllocSnapshot::now().delta(before);
                let frame = benchmark_callback(outcome, index)?;
                if output_format.is_none() {
                    output_format = Some((
                        frame.0.get_width(),
                        frame.0.get_height(),
                        frame.0.get_pixel_format(),
                    ));
                }
                if index >= warmup {
                    latency_ms.push(latency as f64 / 1e6);
                    submit_cpu_ms.push(submit_ns as f64 / 1e6);
                    alloc_counts.push(delta.count);
                    alloc_bytes.push(delta.bytes);
                    for (stage, value) in stage_ns.iter_mut().zip(stages) {
                        stage.push(value);
                    }
                }
            }
            let measured = latency_ms.len().max(1) as f64;
            Ok(Av1Benchmark::Completed(serde_json::json!({
                "profile": profile,
                "decode_benchmark": "videotoolbox-av1-scrolling-editor-low-delay",
                "frames": frames.len(),
                "measured_frames": latency_ms.len(),
                "output": output_format.map(|(width, height, pixel_format)| serde_json::json!({
                    "width": width,
                    "height": height,
                    "pixel_format_fourcc": String::from_utf8_lossy(&pixel_format.to_be_bytes()).to_string(),
                    "pixel_format": pixel_format,
                })),
                "decode_plus_handoff_latency_ms": stats(&latency_ms),
                "submit_cpu_ms_per_frame": stats(&submit_cpu_ms),
                "submit_stage_ms": {
                    "obu_scan": stats(&stage_ns[0].iter().map(|v| *v as f64 / 1e6).collect::<Vec<_>>()),
                    "block_create": stats(&stage_ns[1].iter().map(|v| *v as f64 / 1e6).collect::<Vec<_>>()),
                    "temporal_unit_copy": stats(&stage_ns[2].iter().map(|v| *v as f64 / 1e6).collect::<Vec<_>>()),
                    "sample_create": stats(&stage_ns[3].iter().map(|v| *v as f64 / 1e6).collect::<Vec<_>>()),
                    "videotoolbox_submit": stats(&stage_ns[4].iter().map(|v| *v as f64 / 1e6).collect::<Vec<_>>()),
                },
                "rust_allocations_per_frame": alloc_counts.iter().sum::<u64>() as f64 / measured,
                "rust_allocated_bytes_per_frame": alloc_bytes.iter().sum::<u64>() as f64 / measured,
            })))
        }

        #[cfg(target_os = "macos")]
        fn run_decode_benchmark(profile: &str) -> serde_json::Value {
            let Some(frames) = ffmpeg_h264_access_units(profile) else {
                return serde_json::json!({
                    "profile": profile,
                    "decode_benchmark": "skipped",
                    "reason": "ffmpeg/libx264 H.264 fixture generation failed",
                });
            };
            let (sender, receiver) = std::sync::mpsc::channel();
            let mut decoder = Decoder::new(Codec::H264, sender);
            let mut latency_ms = Vec::new();
            let mut submit_cpu_ms = Vec::new();
            let mut alloc_counts = Vec::new();
            let mut alloc_bytes = Vec::new();
            let mut stage_ns = [
                Vec::<u64>::new(),
                Vec::<u64>::new(),
                Vec::<u64>::new(),
                Vec::<u64>::new(),
                Vec::<u64>::new(),
            ];
            let warmup = 3usize;
            for (index, au) in frames.iter().enumerate() {
                let key = h264_unit_is_key(au);
                let before = AllocSnapshot::now();
                let started = Instant::now();
                if let Err(error) = decoder.decode(au, key, index as u32 + 1) {
                    return serde_json::json!({
                        "profile": profile,
                        "decode_benchmark": "failed",
                        "error": format!("decode submit failed: {error:#}"),
                    });
                }
                let stages = decoder.last_decode_stage_ns;
                let submit_ns = started.elapsed().as_nanos() as u64;
                let outcome = receiver.recv_timeout(Duration::from_millis(250));
                let latency = started.elapsed().as_nanos() as u64;
                let delta = AllocSnapshot::now().delta(before);
                match outcome {
                    Ok(Ok(_frame)) => {}
                    Ok(Err(error)) => {
                        return serde_json::json!({
                            "profile": profile,
                            "decode_benchmark": "failed",
                            "error": format!("decoder callback failed: {error}"),
                        });
                    }
                    Err(error) => {
                        return serde_json::json!({
                            "profile": profile,
                            "decode_benchmark": "failed",
                            "error": format!("decoder callback timeout: {error}"),
                        });
                    }
                }
                if index >= warmup {
                    latency_ms.push(latency as f64 / 1e6);
                    submit_cpu_ms.push(submit_ns as f64 / 1e6);
                    alloc_counts.push(delta.count);
                    alloc_bytes.push(delta.bytes);
                    for (stage, value) in stage_ns.iter_mut().zip(stages) {
                        stage.push(value);
                    }
                }
            }
            let measured = latency_ms.len().max(1) as f64;
            serde_json::json!({
                "profile": profile,
                "decode_benchmark": "videotoolbox-real-h264-testsrc2",
                "frames": frames.len(),
                "measured_frames": latency_ms.len(),
                "decode_plus_handoff_latency_ms": stats(&latency_ms),
                "submit_cpu_ms_per_frame": stats(&submit_cpu_ms),
                "submit_stage_ms": {
                    "annexb_scan": stats(&stage_ns[0].iter().map(|v| *v as f64 / 1e6).collect::<Vec<_>>()),
                    "block_create": stats(&stage_ns[1].iter().map(|v| *v as f64 / 1e6).collect::<Vec<_>>()),
                    "avcc_copy": stats(&stage_ns[2].iter().map(|v| *v as f64 / 1e6).collect::<Vec<_>>()),
                    "sample_create": stats(&stage_ns[3].iter().map(|v| *v as f64 / 1e6).collect::<Vec<_>>()),
                    "videotoolbox_submit": stats(&stage_ns[4].iter().map(|v| *v as f64 / 1e6).collect::<Vec<_>>()),
                },
                "rust_allocations_per_frame": alloc_counts.iter().sum::<u64>() as f64 / measured,
                "rust_allocated_bytes_per_frame": alloc_bytes.iter().sum::<u64>() as f64 / measured,
            })
        }

        #[cfg(target_os = "macos")]
        #[test]
        #[ignore = "requires ffmpeg with drawtext; run alongside the AV1 decode benchmark"]
        fn av1_scrolling_fixture_moves_both_panes_and_keeps_toolbar_fixed() {
            for (width, height) in [(1920, 1080), (3840, 2160)] {
                let output = std::process::Command::new("ffmpeg")
                    .args([
                        "-hide_banner",
                        "-loglevel",
                        "error",
                        "-f",
                        "lavfi",
                        "-i",
                        &av1_scrolling_workload(width, height),
                        "-frames:v",
                        "2",
                        "-pix_fmt",
                        "rgb24",
                        "-f",
                        "rawvideo",
                        "-",
                    ])
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let frame_bytes = width * height * 3;
                assert_eq!(output.stdout.len(), frame_bytes * 2);
                let (first, second) = output.stdout.split_at(frame_bytes);
                let toolbar_bytes = width * (48 * height / 1080) * 3;
                assert_eq!(&first[..toolbar_bytes], &second[..toolbar_bytes]);
                let mut changed = [0usize; 2];
                for (index, (a, b)) in first
                    .chunks_exact(3)
                    .zip(second.chunks_exact(3))
                    .enumerate()
                {
                    if a != b {
                        changed[(index % width) / (width / 2)] += 1;
                    }
                }
                for count in changed {
                    assert!(
                        count > width * height / 40,
                        "too little scrolling motion: {count}"
                    );
                }
            }
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn av1_benchmark_propagates_submission_callback_and_timeout_errors() {
            use std::sync::mpsc::RecvTimeoutError;
            for error in [
                anyhow!("VideoToolbox rejected a frame (-12909)"),
                benchmark_callback::<()>(Ok(Err("callback fault -12911".into())), 4).unwrap_err(),
                benchmark_callback::<()>(Err(RecvTimeoutError::Timeout), 5).unwrap_err(),
                benchmark_callback::<()>(Err(RecvTimeoutError::Disconnected), 6).unwrap_err(),
            ] {
                assert!(av1_benchmark_report("1080p60", Err(error)).is_err());
            }
            let skipped =
                av1_benchmark_report("1080p60", Ok(Av1Benchmark::SkippedUnsupported)).unwrap();
            assert_eq!(skipped["decode_benchmark"], "skipped");
            let report = serde_json::json!({"frames": 72});
            assert_eq!(
                av1_benchmark_report("1080p60", Ok(Av1Benchmark::Completed(report.clone())))
                    .unwrap(),
                report
            );
            assert_eq!(benchmark_callback(Ok(Ok(42)), 0).unwrap(), 42);
        }

        #[cfg(target_os = "macos")]
        #[test]
        #[ignore = "opt-in benchmark: cargo test av1_decode_benchmark -- --ignored --nocapture --test-threads=1"]
        fn av1_decode_benchmark() {
            let scenarios: Vec<serde_json::Value> = ["1080p60", "4k60"]
                .into_iter()
                .map(|profile| {
                    av1_benchmark_report(profile, run_av1_decode_benchmark(profile)).unwrap()
                })
                .collect();
            let text = serde_json::to_string_pretty(&serde_json::json!({
                "benchmark": "av1-decode",
                "model": "SVT-AV1 low-delay 60 Hz fullscreen scrolling editor with fixed chrome and two dense text panes",
                "scenarios": scenarios,
            }))
            .unwrap();
            println!("{text}");
            std::fs::create_dir_all("target").unwrap();
            std::fs::write("target/av1-decode-benchmark.json", format!("{text}\n")).unwrap();
        }

        #[test]
        #[ignore = "opt-in benchmark: cargo test hot_path_benchmark -- --ignored --nocapture --test-threads=1"]
        fn hot_path_benchmark_suite() {
            let mut scenarios = Vec::new();
            for profile in ["1080p60", "4k60"] {
                for loss in [0.0, 0.02, 0.05, 0.08] {
                    scenarios.push(run_reassembly_scenario(profile, loss));
                }
                #[cfg(target_os = "macos")]
                scenarios.push(run_conversion_benchmark(profile));
                #[cfg(target_os = "macos")]
                scenarios.push(run_decode_benchmark(profile));
                #[cfg(target_os = "macos")]
                scenarios.push(
                    av1_benchmark_report(profile, run_av1_decode_benchmark(profile)).unwrap(),
                );
            }
            let json = serde_json::json!({
                "benchmark": "video-hot-path",
                "model": "synthetic pseudo-random payloads with key/delta frame-size variation and clustered loss, 20ms repair turnaround, 10ms one-way, <=2ms jitter",
                "methodology": {
                    "payload": "pseudo-random bytes sized by a key/delta frame model; not encoded video and not a gaming or screen-content certification",
                    "network_clock": "simulated event time independent of CPU time",
                    "cpu_timing_scope": "individual VideoReassembler::poll, receive, and receive_fec calls including allocation-counter reads; excludes socket receipt, outer protocol parsing, action handling, decode, and presentation",
                    "warmup_frames_excluded": WARMUP_FRAMES,
                    "latency_scope": "completed measured frames only; incomplete frames are excluded from latency samples",
                    "aggregation": "one run per scenario; this harness neither compares against a pinned baseline nor computes multi-run medians",
                    "cpu": bench_cpu_features(),
                },
                "scenarios": scenarios,
            });
            let text = serde_json::to_string_pretty(&json).unwrap();
            println!("{text}");
            std::fs::create_dir_all("target").unwrap();
            std::fs::write("target/video-hot-path-benchmark.json", format!("{text}\n")).unwrap();
        }

        #[tokio::test]
        #[ignore = "UDP batch drain loopback benchmark"]
        async fn bench_udp_recv_batch_drain() {
            let rx_sock = socket2::Socket::new(
                socket2::Domain::IPV4,
                socket2::Type::DGRAM,
                Some(socket2::Protocol::UDP),
            )
            .unwrap();
            rx_sock.set_nonblocking(true).unwrap();
            rx_sock.set_recv_buffer_size(4 * 1024 * 1024).unwrap();
            rx_sock
                .bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
                .unwrap();
            let rx_std: std::net::UdpSocket = rx_sock.into();
            let rx_addr = rx_std.local_addr().unwrap();
            let tx_std = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            tx_std.connect(rx_addr).unwrap();
            rx_std.connect(tx_std.local_addr().unwrap()).unwrap();
            let rx = tokio::net::UdpSocket::from_std(rx_std).unwrap();

            let pkt = [0xabu8; 1200];
            let mut buf = [0u8; 2048];
            let mut tick1 = tokio::time::interval(Duration::from_millis(250));
            let mut tick2 = tokio::time::interval(Duration::from_millis(10));
            let mut tick3 = tokio::time::interval(Duration::from_secs(1));

            for (label, burst) in [
                ("1080p60 delta (45 pkts)", 45usize),
                ("4K60 IDR (250 pkts)", 250usize),
            ] {
                let iters = 100usize;
                let mut single_us = Vec::with_capacity(iters);
                for _ in 0..iters {
                    for _ in 0..burst {
                        tx_std.send(&pkt).unwrap();
                    }
                    let t0 = Instant::now();
                    let mut count = 0;
                    while count < burst {
                        tokio::select! {
                            res = rx.recv(&mut buf) => {
                                std::hint::black_box(res.unwrap());
                                let _ = Instant::now();
                                count += 1;
                            }
                            _ = tick1.tick() => {}
                            _ = tick2.tick() => {}
                            _ = tick3.tick() => {}
                        }
                    }
                    single_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
                }

                let mut batch_us = Vec::with_capacity(iters);
                for _ in 0..iters {
                    for _ in 0..burst {
                        tx_std.send(&pkt).unwrap();
                    }
                    let t0 = Instant::now();
                    let mut count = 0;
                    while count < burst {
                        tokio::select! {
                            res = rx.recv(&mut buf) => {
                                let mut next = Some(res.unwrap());
                                let _now = Instant::now();
                                let mut n = 0;
                                while let Some(len) = next {
                                    std::hint::black_box(len);
                                    count += 1;
                                    n += 1;
                                    if n >= 64 || count >= burst {
                                        break;
                                    }
                                    match rx.try_recv(&mut buf) {
                                        Ok(l) => next = Some(l),
                                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                                        Err(e) => panic!("{e}"),
                                    }
                                }
                            }
                            _ = tick1.tick() => {}
                            _ = tick2.tick() => {}
                            _ = tick3.tick() => {}
                        }
                    }
                    batch_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
                }

                single_us.sort_by(|a, b| a.total_cmp(b));
                batch_us.sort_by(|a, b| a.total_cmp(b));
                eprintln!(
                    "{label:24} | 1-pkt select P50={:.1}us P95={:.1}us | 64-pkt batch P50={:.1}us P95={:.1}us ({:.2}x)",
                    single_us[iters / 2],
                    single_us[(iters * 95) / 100],
                    batch_us[iters / 2],
                    batch_us[(iters * 95) / 100],
                    single_us[iters / 2] / batch_us[iters / 2],
                );
            }
        }

        #[test]
        #[ignore = "release benchmark for eager versus on-demand fragment initialization"]
        fn benchmark_video_reassembler_zero_fill() {
            for parts in [30, 80, 150, 230] {
                let required = parts * VIDEO_FRAGMENT_STRIDE;
                let payload: Vec<u8> = (0..required - 460)
                    .map(|i| (i.wrapping_mul(31) ^ (i >> 5)) as u8)
                    .collect();
                for cleared in [false, true] {
                    let mut frame = FragmentedFrame::empty();
                    let mut buffers = [Vec::with_capacity(required), Vec::with_capacity(required)];
                    let mut samples = [Vec::new(), Vec::new()];
                    for block in 0..6 {
                        for mode in [block % 2, 1 - block % 2] {
                            for _ in 0..200 {
                                let mut storage = std::mem::take(&mut buffers[mode]);
                                // A decoder returns a populated buffer. An empty buffer
                                // models a first frame or a jump in frame size.
                                if cleared {
                                    storage.clear();
                                }
                                let start = Instant::now();
                                if mode == 0 {
                                    storage.resize(required, 0);
                                }
                                frame.reset(parts >= 150, parts as u16, start, storage);
                                for (part, bytes) in
                                    payload.chunks(VIDEO_FRAGMENT_STRIDE).enumerate()
                                {
                                    assert!(frame.write_data(part, bytes));
                                }
                                buffers[mode] = frame.finish();
                                samples[mode].push(start.elapsed().as_nanos());
                                assert_eq!(buffers[mode], payload);
                            }
                        }
                    }
                    for (label, mut times) in ["eager", "on-demand"].into_iter().zip(samples) {
                        times.sort_unstable();
                        eprintln!(
                            "{parts} parts cleared={cleared} {label} P50={}ns P95={}ns",
                            times[times.len() / 2],
                            times[times.len() * 95 / 100],
                        );
                    }
                }
            }
        }

        #[cfg(target_arch = "x86_64")]
        #[test]
        fn gf256_avx512bw_kernels_match_scalar() {
            if !std::arch::is_x86_feature_detected!("avx512bw") {
                return;
            }
            let tables = gf256_nibble_tables();
            for len in [1usize, 15, 16, 31, 32, 63, 64, 65, 127, 128, 700, 1160] {
                let src: Vec<u8> = (0..len)
                    .map(|i| ((i.wrapping_mul(41) ^ (i >> 2)) & 0xff) as u8)
                    .collect();
                let t0 = &tables[usize::from(cauchy_coef(0, 2, 4))];
                let mut d_ref = vec![0x3c_u8; len];
                let mut d_512 = d_ref.clone();
                gf256_xor_mul_scalar(&mut d_ref, &src, t0);
                unsafe { gf256_xor_mul_avx512bw(&mut d_512, &src, t0) };
                assert_eq!(d_512, d_ref, "1-way mismatch at len={len}");

                let mut ip_ref = src.clone();
                let mut ip_512 = src.clone();
                gf256_mul_in_place_scalar(&mut ip_ref, t0);
                unsafe { gf256_mul_in_place_avx512bw(&mut ip_512, t0) };
                assert_eq!(ip_512, ip_ref, "in-place mismatch at len={len}");

                let mut r_ref = [
                    vec![0x11_u8; len],
                    vec![0x22_u8; len],
                    vec![0x33_u8; len],
                    vec![0x44_u8; len],
                ];
                let mut r_512 = r_ref.clone();
                let ts = [
                    &tables[usize::from(cauchy_coef(0, 7, 8))],
                    &tables[usize::from(cauchy_coef(1, 7, 8))],
                    &tables[usize::from(cauchy_coef(2, 7, 8))],
                    &tables[usize::from(cauchy_coef(3, 7, 8))],
                ];
                for i in 0..4 {
                    gf256_xor_mul_scalar(&mut r_ref[i], &src, ts[i]);
                }
                let (s0, rest) = r_512.split_at_mut(1);
                let (s1, rest) = rest.split_at_mut(1);
                let (s2, s3) = rest.split_at_mut(1);
                unsafe {
                    gf256_xor_mul_4_avx512bw(
                        &mut s0[0], &mut s1[0], &mut s2[0], &mut s3[0], &src, ts,
                    );
                }
                assert_eq!(r_512, r_ref, "4-way mismatch at len={len}");
            }
        }

        #[cfg(target_arch = "x86_64")]
        #[test]
        #[ignore = "timing benchmark: cargo test --release --manifest-path apps/nanoctl/Cargo.toml benchmark_fec_avx512bw -- --ignored --nocapture --test-threads=1"]
        fn benchmark_fec_avx512bw() {
            if !std::arch::is_x86_feature_detected!("avx512bw")
                || !std::arch::is_x86_feature_detected!("avx2")
            {
                return;
            }
            let tables = gf256_nibble_tables();
            let workloads = [
                ("1080p60 delta (30 parts, 4 lost)", 30usize, 4usize),
                ("1080p60 keyframe (180 parts, 12 lost)", 180usize, 12usize),
                ("4K60 keyframe (239 parts, 16 lost)", 239usize, 16usize),
            ];
            let blocks = 6usize;
            let iters_per_block = 30usize;
            let shard_len = 1162usize;

            for (label, parts, lost) in workloads {
                let chunks: Vec<Vec<u8>> = (0..parts)
                    .map(|p| {
                        let len: usize = if p + 1 == parts { 700 } else { 1160 };
                        (0..len)
                            .map(|i| ((i.wrapping_mul(31) ^ p.wrapping_mul(97)) & 0xff) as u8)
                            .collect()
                    })
                    .collect();
                let mut avx2_us = Vec::with_capacity(blocks * iters_per_block);
                let mut avx512_us = Vec::with_capacity(blocks * iters_per_block);
                let mut rhs2 = vec![0u8; lost * shard_len];
                let mut rhs512 = vec![0u8; lost * shard_len];

                let run = |rhs: &mut [u8], use_512: bool, out: &mut Vec<f64>| {
                    for _ in 0..iters_per_block {
                        rhs.fill(0);
                        let t = Instant::now();
                        for (part, chunk) in chunks.iter().enumerate() {
                            let mut row = 0;
                            while row + 4 <= lost {
                                let base = row * shard_len;
                                let group = &mut rhs[base..base + 4 * shard_len];
                                let (r0, rest) = group.split_at_mut(shard_len);
                                let (r1, rest) = rest.split_at_mut(shard_len);
                                let (r2, r3) = rest.split_at_mut(shard_len);
                                let ts = [
                                    &tables
                                        [usize::from(super::super::cauchy_coef(row, part, lost))],
                                    &tables[usize::from(super::super::cauchy_coef(
                                        row + 1,
                                        part,
                                        lost,
                                    ))],
                                    &tables[usize::from(super::super::cauchy_coef(
                                        row + 2,
                                        part,
                                        lost,
                                    ))],
                                    &tables[usize::from(super::super::cauchy_coef(
                                        row + 3,
                                        part,
                                        lost,
                                    ))],
                                ];
                                unsafe {
                                    if use_512 {
                                        gf256_xor_mul_4_avx512bw(
                                            &mut r0[2..2 + chunk.len()],
                                            &mut r1[2..2 + chunk.len()],
                                            &mut r2[2..2 + chunk.len()],
                                            &mut r3[2..2 + chunk.len()],
                                            chunk,
                                            ts,
                                        );
                                    } else {
                                        gf256_xor_mul_4_avx2(
                                            &mut r0[2..2 + chunk.len()],
                                            &mut r1[2..2 + chunk.len()],
                                            &mut r2[2..2 + chunk.len()],
                                            &mut r3[2..2 + chunk.len()],
                                            chunk,
                                            ts,
                                        );
                                    }
                                }
                                row += 4;
                            }
                        }
                        std::hint::black_box(&*rhs);
                        out.push(t.elapsed().as_secs_f64() * 1_000_000.0);
                    }
                };

                for b in 0..blocks {
                    if b % 2 == 0 {
                        run(&mut rhs2, false, &mut avx2_us);
                        run(&mut rhs512, true, &mut avx512_us);
                    } else {
                        run(&mut rhs512, true, &mut avx512_us);
                        run(&mut rhs2, false, &mut avx2_us);
                    }
                }
                assert_eq!(rhs2, rhs512);
                avx2_us.sort_by(|a, b| a.total_cmp(b));
                avx512_us.sort_by(|a, b| a.total_cmp(b));
                let n = avx2_us.len();
                let o50 = avx2_us[n / 2];
                let o95 = avx2_us[(n * 95) / 100];
                let n50 = avx512_us[n / 2];
                let n95 = avx512_us[(n * 95) / 100];
                println!(
                    "DESKTOP_FEC_AVX512 {label:38} | avx2 P50={o50:6.2}us P95={o95:6.2}us | avx512bw P50={n50:6.2}us P95={n95:6.2}us | speedup={:.2}x (P95 {:.2}x)",
                    o50 / n50.max(0.01),
                    o95 / n95.max(0.01),
                );
            }
        }
    }

    #[tokio::test]
    async fn direct_udp_slot_bypasses_command_channel_and_preserves_reliable_routing() {
        let host_rx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let host_addr = host_rx.local_addr().unwrap();
        let client_tx = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        client_tx.connect(host_addr).await.unwrap();

        let (commands, cmd_rx) = async_channel::bounded(16);
        let direct_udp = DirectUdpSlot::default();
        let handle = SessionHandle {
            session_id: 1,
            commands,
            wants: Arc::new(AtomicBool::new(true)),
            direct_udp: direct_udp.clone(),
        };

        let seq = Arc::new(std::sync::atomic::AtomicU32::new(10));
        let guard = direct_udp.install(DirectUdpTarget {
            socket: client_tx,
            token: 0x1234_5678_9abc_def0,
            sequenced_input: true,
            sequenced_wheel_input: true,
            critical_input_sequence: seq.clone(),
        });

        // Relative mouse motion bypasses the command channel and lands directly on UDP.
        let rel = vec![14u8, 5, 0, 0xfb, 0xff];
        handle.send_input(rel.clone());
        assert!(cmd_rx.try_recv().is_err());
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(1), host_rx.recv(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let (hdr, payload) = decode_udp_packet(&buf[..n]).unwrap();
        assert_eq!(hdr.kind, UdpPacketKind::Input);
        assert_eq!(hdr.token, 0x1234_5678_9abc_def0);
        assert_eq!(payload, rel.as_slice());

        // Non-sequenced reliable control (e.g. audio toggle) still routes solely through Command::Input.
        handle.send_input(vec![9, 1]);
        assert!(matches!(cmd_rx.try_recv(), Ok(Command::Input(b)) if b == [9, 1]));

        // Sequenced critical input (wheel / key / click / release) sends its UDP head-start
        // immediately off-loop AND queues PreSequencedInput for reliable WebSocket backup.
        let wheel = crate::protocol::encode_wheel_relative(0.0, 120.0);
        handle.send_input(wheel.clone());
        let n = tokio::time::timeout(Duration::from_secs(1), host_rx.recv(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let (hdr, udp_payload) = decode_udp_packet(&buf[..n]).unwrap();
        assert_eq!(hdr.kind, UdpPacketKind::Input);
        assert_eq!(udp_payload[0], 20);
        assert_eq!(
            u32::from_le_bytes(udp_payload[1..5].try_into().unwrap()),
            10
        );
        assert_eq!(&udp_payload[5..], wheel.as_slice());
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(Command::PreSequencedInput { token: 0x1234_5678_9abc_def0, payload })
                if payload == udp_payload
        ));
        assert_eq!(seq.load(Ordering::Relaxed), 11);

        // Dropping the guard clears the direct target so future motion falls back to commands.
        drop(guard);
        handle.send_input(rel.clone());
        assert!(matches!(cmd_rx.try_recv(), Ok(Command::Input(b)) if b == rel));
    }

    #[tokio::test]
    async fn presequenced_input_handles_closed_and_full_command_channel() {
        let host_rx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let host_addr = host_rx.local_addr().unwrap();
        let viewer_tx = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
        viewer_tx.connect(host_addr).await.unwrap();

        let (cmd_tx, cmd_rx) = async_channel::bounded(1);
        let direct_udp = DirectUdpSlot::default();
        let seq = Arc::new(std::sync::atomic::AtomicU32::new(1));
        let _guard = direct_udp.install(DirectUdpTarget {
            socket: viewer_tx,
            token: 0xfeed_face_cafe_beef,
            sequenced_input: true,
            sequenced_wheel_input: true,
            critical_input_sequence: seq,
        });
        let handle = SessionHandle {
            session_id: 1,
            commands: cmd_tx,
            wants: Arc::new(AtomicBool::new(true)),
            direct_udp,
        };

        // Fill the 1-slot command channel so the next PreSequencedInput gets Full.
        handle.send_input(vec![9, 1]);
        let click = crate::protocol::encode_pointer_button(true, 0, 0.5, 0.5);
        handle.send_input_slice(&click);

        // Must receive TWO identical sequenced UDP copies (head-start + full-channel fallback).
        let mut buf1 = [0u8; 64];
        let n1 = tokio::time::timeout(Duration::from_secs(1), host_rx.recv(&mut buf1))
            .await
            .unwrap()
            .unwrap();
        let mut buf2 = [0u8; 64];
        let n2 = tokio::time::timeout(Duration::from_secs(1), host_rx.recv(&mut buf2))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf1[..n1], &buf2[..n2]);
        let (_, p1) = decode_udp_packet(&buf1[..n1]).unwrap();
        assert_eq!(p1[0], 20);
        assert_eq!(u32::from_le_bytes(p1[1..5].try_into().unwrap()), 1);

        // Closed command channel must not emit any UDP packet.
        drop(cmd_rx);
        handle.send_input_slice(&click);
        let res = tokio::time::timeout(Duration::from_millis(30), host_rx.recv(&mut buf1)).await;
        assert!(res.is_err(), "closed session must not send UDP input");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "timing benchmark: cargo test --release --manifest-path apps/nanoctl/Cargo.toml benchmark_direct_udp_input_under_video_decode_load -- --ignored --nocapture --test-threads=1"]
    async fn benchmark_direct_udp_input_under_video_decode_load() {
        const EVENTS: usize = 200;
        // Receive on a separate std::net::UdpSocket (representing the remote host, independent
        // of the viewer's Tokio runtime) so we measure true viewer-send -> host-recv latency.
        let host_rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        host_rx
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let host_addr = host_rx.local_addr().unwrap();
        let client_tx = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        client_tx.connect(host_addr).await.unwrap();
        let token = 0xfeed_face_cafe_beefu64;

        let (commands, cmd_rx) = async_channel::bounded::<Command>(1024);
        let direct_udp = DirectUdpSlot::default();
        let handle = SessionHandle {
            session_id: 1,
            commands,
            wants: Arc::new(AtomicBool::new(true)),
            direct_udp: direct_udp.clone(),
        };

        // Simulate the session video/decode select! loop with 120fps (8.3ms) frames where
        // each frame decode occupies the session task for ~2ms.
        let loop_sock = client_tx.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_loop = stop.clone();
        let session_loop = tokio::spawn(async move {
            let mut frame_tick = tokio::time::interval(Duration::from_micros(8_333));
            while !stop_loop.load(Ordering::Relaxed) {
                tokio::select! {
                    _ = frame_tick.tick() => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    cmd = cmd_rx.recv() => {
                        if let Ok(Command::Input(b)) = cmd {
                            let pkt = encode_udp_packet(UdpPacketKind::Input, 0, token, &b);
                            let _ = loop_sock.send(&pkt).await;
                        } else {
                            break;
                        }
                    }
                }
            }
        });

        let mut old_us = Vec::new();
        let mut new_us = Vec::new();
        let mut buf = [0u8; 64];
        for is_new in [false, true, true, false] {
            let _guard = is_new.then(|| {
                direct_udp.install(DirectUdpTarget {
                    socket: client_tx.clone(),
                    token,
                    sequenced_input: true,
                    sequenced_wheel_input: true,
                    critical_input_sequence: Arc::new(std::sync::atomic::AtomicU32::new(0)),
                })
            });
            for i in 0..EVENTS {
                let rel = vec![14u8, (i & 0x7f) as u8, 0, 1, 0];
                let t0 = Instant::now();
                handle.send_input(rel);
                let _ = host_rx.recv(&mut buf).unwrap();
                let us = t0.elapsed().as_secs_f64() * 1_000_000.0;
                if is_new {
                    new_us.push(us);
                } else {
                    old_us.push(us);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = handle.commands.send(Command::Disconnect).await;
        let _ = session_loop.await;

        old_us.sort_by(|a, b| a.total_cmp(b));
        new_us.sort_by(|a, b| a.total_cmp(b));
        let p = |v: &[f64], pct: usize| v[(v.len() * pct / 100).min(v.len() - 1)];
        eprintln!(
            "[bench-direct-udp] 1000Hz mouse under 120fps/2ms decode load: old(session-loop) P50={:.1}us P95={:.1}us P99={:.1}us max={:.1}us | new(direct-udp) P50={:.1}us P95={:.1}us P99={:.1}us max={:.1}us | P95 speedup={:.1}x",
            p(&old_us, 50),
            p(&old_us, 95),
            p(&old_us, 99),
            old_us[old_us.len() - 1],
            p(&new_us, 50),
            p(&new_us, 95),
            p(&new_us, 99),
            new_us[new_us.len() - 1],
            p(&old_us, 95) / p(&new_us, 95).max(0.1),
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "timing benchmark: cargo test --release --manifest-path apps/nanoctl/Cargo.toml benchmark_offloop_sequenced_key_click_under_video_decode_load -- --ignored --nocapture --test-threads=1"]
    async fn benchmark_offloop_sequenced_key_click_under_video_decode_load() {
        const EVENTS: usize = 200;
        let host_rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        host_rx
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let host_addr = host_rx.local_addr().unwrap();
        let client_tx = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        client_tx.connect(host_addr).await.unwrap();
        let token = 0xfeed_face_cafe_beefu64;

        let (commands, cmd_rx) = async_channel::bounded::<Command>(1024);
        let direct_udp = DirectUdpSlot::default();
        let handle = SessionHandle {
            session_id: 1,
            commands,
            wants: Arc::new(AtomicBool::new(true)),
            direct_udp: direct_udp.clone(),
        };

        let loop_sock = client_tx.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_loop = stop.clone();
        let session_loop = tokio::spawn(async move {
            let mut frame_tick = tokio::time::interval(Duration::from_micros(8_333));
            let mut seq = 0u32;
            while !stop_loop.load(Ordering::Relaxed) {
                tokio::select! {
                    _ = frame_tick.tick() => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Ok(Command::Input(b)) => {
                                let mut sequenced = Vec::with_capacity(b.len() + 5);
                                sequenced.push(20);
                                sequenced.extend_from_slice(&seq.to_le_bytes());
                                sequenced.extend_from_slice(&b);
                                seq = seq.wrapping_add(1);
                                let pkt = encode_udp_packet(UdpPacketKind::Input, 0, token, &sequenced);
                                let _ = loop_sock.send(&pkt).await;
                            }
                            Ok(Command::PreSequencedInput { .. }) => {
                                // Reliable WebSocket backup runs asynchronously; UDP head-start already landed.
                            }
                            _ => break,
                        }
                    }
                }
            }
        });

        let key_down = crate::protocol::encode_key(true, false, "KeyW", "w").unwrap();
        let click = crate::protocol::encode_pointer_button_relative(true, 0);
        let mut old_us = Vec::new();
        let mut new_us = Vec::new();
        let mut buf = [0u8; 128];
        for is_new in [false, true, true, false] {
            let _guard = is_new.then(|| {
                direct_udp.install(DirectUdpTarget {
                    socket: client_tx.clone(),
                    token,
                    sequenced_input: true,
                    sequenced_wheel_input: true,
                    critical_input_sequence: Arc::new(std::sync::atomic::AtomicU32::new(0)),
                })
            });
            for i in 0..EVENTS {
                let payload = if i % 2 == 0 {
                    key_down.clone()
                } else {
                    click.clone()
                };
                let t0 = Instant::now();
                handle.send_input(payload);
                let _ = host_rx.recv(&mut buf).unwrap();
                let us = t0.elapsed().as_secs_f64() * 1_000_000.0;
                if is_new {
                    new_us.push(us);
                } else {
                    old_us.push(us);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = handle.commands.send(Command::Disconnect).await;
        let _ = session_loop.await;

        old_us.sort_by(|a, b| a.total_cmp(b));
        new_us.sort_by(|a, b| a.total_cmp(b));
        let p = |v: &[f64], pct: usize| v[(v.len() * pct / 100).min(v.len() - 1)];
        eprintln!(
            "[bench-sequenced-udp] key+click under 120fps/2ms decode load: old(session-loop) P50={:.1}us P95={:.1}us P99={:.1}us max={:.1}us | new(off-loop-udp) P50={:.1}us P95={:.1}us P99={:.1}us max={:.1}us | P95 speedup={:.1}x",
            p(&old_us, 50),
            p(&old_us, 95),
            p(&old_us, 99),
            old_us[old_us.len() - 1],
            p(&new_us, 50),
            p(&new_us, 95),
            p(&new_us, 99),
            new_us[new_us.len() - 1],
            p(&old_us, 95) / p(&new_us, 95).max(0.1),
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn tune_udp_socket_marks_dscp_ef_and_macos_vo_service_type() {
        let v4 = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .unwrap();
        tune_udp_socket(&v4, true);
        assert_eq!(v4.tos_v4().unwrap(), UDP_INPUT_DSCP_EF_TOS);

        let v6 = socket2::Socket::new(
            socket2::Domain::IPV6,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .unwrap();
        tune_udp_socket(&v6, false);
        assert_eq!(v6.tclass_v6().unwrap(), UDP_INPUT_DSCP_EF_TOS);

        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;
            const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
            const NET_SERVICE_TYPE_VO: libc::c_int = 4;
            for sock in [&v4, &v6] {
                let mut val: libc::c_int = 0;
                let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                let rc = unsafe {
                    libc::getsockopt(
                        sock.as_raw_fd(),
                        libc::SOL_SOCKET,
                        SO_NET_SERVICE_TYPE,
                        (&raw mut val).cast::<libc::c_void>(),
                        &raw mut len,
                    )
                };
                assert_eq!(rc, 0);
                assert_eq!(val, NET_SERVICE_TYPE_VO);
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn tune_control_tcp_socket_sets_nodelay_dscp_af41_and_macos_responsive_data() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        tune_control_tcp_socket(&client);
        assert!(client.nodelay().unwrap());
        assert_eq!(
            socket2::SockRef::from(&client).tos_v4().unwrap(),
            CONTROL_TCP_DSCP_AF41_TOS
        );
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;
            const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
            const NET_SERVICE_TYPE_RD: libc::c_int = 8;
            let mut val: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    client.as_raw_fd(),
                    libc::SOL_SOCKET,
                    SO_NET_SERVICE_TYPE,
                    (&raw mut val).cast::<libc::c_void>(),
                    &raw mut len,
                )
            };
            assert_eq!(rc, 0);
            assert_eq!(val, NET_SERVICE_TYPE_RD);
        }
    }
}
