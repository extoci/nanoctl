use crate::audio::AudioPlayer;
use crate::decoder::{Codec, Decoder, SendFrame};
use crate::protocol::*;
use anyhow::{Context, Result, anyhow};
use async_channel::{Receiver, Sender};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    net::UdpSocket,
    sync::{Mutex, watch},
};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

#[derive(Clone)]
pub enum Event {
    Progress(&'static str),
    Host(Box<HostInfo>),
    Frame(SendFrame),
    Stats(String),
    Log(String),
    Error(String),
    Closed { reason: String, reconnecting: bool },
    ClipboardAvailable,
    ClipboardText(String),
    Hosts(Vec<DiscoveredHost>),
    AudioOutputs(Vec<AudioOutput>, Option<String>),
    InputReady,
}

#[derive(Debug)]
pub enum Command {
    Input(Vec<u8>),
    ControlJson(String),
    ClipboardText(String),
    AudioOutput(String),
    Disconnect,
}

#[derive(Clone)]
pub struct SessionHandle {
    pub commands: Sender<Command>,
    pub wants: Arc<AtomicBool>,
}

impl SessionHandle {
    pub fn send_input(&self, b: Vec<u8>) {
        let _ = self.commands.try_send(Command::Input(b));
    }
    pub fn send_control(&self, s: String) {
        let _ = self.commands.try_send(Command::ControlJson(s));
    }
    pub fn send_clipboard(&self, s: String) {
        let _ = self.commands.try_send(Command::ClipboardText(s));
    }
    pub fn send_audio_output(&self, s: String) {
        let _ = self.commands.try_send(Command::AudioOutput(s));
    }
    pub fn disconnect(&self) {
        self.wants.store(false, Ordering::SeqCst);
        let _ = self.commands.try_send(Command::Input(vec![7]));
        let _ = self.commands.try_send(Command::Disconnect);
    }
}

pub async fn run(
    endpoint: Endpoint,
    events: Sender<Event>,
    settings: HostSettings,
) -> SessionHandle {
    let (tx, rx) = async_channel::bounded(1024);
    let wants = Arc::new(AtomicBool::new(true));
    let h = SessionHandle {
        commands: tx,
        wants: wants.clone(),
    };
    let out = h.clone();
    tokio::spawn(async move {
        connect_loop(endpoint, events, settings, rx, wants).await;
    });
    out
}

async fn connect_loop(
    endpoint: Endpoint,
    events: Sender<Event>,
    settings: HostSettings,
    commands: Receiver<Command>,
    wants: Arc<AtomicBool>,
) {
    let mut attempt = 0u32;
    while wants.load(Ordering::SeqCst) {
        attempt += 1;
        let mut gamepad_task = SessionTask(None);
        let result = {
            let connection =
                connect_once(&endpoint, &events, &settings, &commands, &mut gamepad_task);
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
                let fatal = text.contains("replaced")
                    || text.contains("Another viewer")
                    || text.contains("Authentication")
                    || !wants.load(Ordering::SeqCst);
                let _ = events
                    .send(Event::Closed {
                        reason: text,
                        reconnecting: !fatal,
                    })
                    .await;
                if fatal {
                    break;
                }
                let delay = if attempt == 1 {
                    1
                } else {
                    (attempt * 3).min(30)
                };
                tokio::time::sleep(Duration::from_secs(delay.into())).await;
            }
            None => break,
        }
    }
}

fn codec_id(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "h264",
        Codec::Hevc => "hevc",
    }
}

fn codec_from_str(name: &str) -> Option<Codec> {
    if name.eq_ignore_ascii_case("hevc") || name.eq_ignore_ascii_case("h265") {
        Some(Codec::Hevc)
    } else if name.eq_ignore_ascii_case("h264") {
        Some(Codec::H264)
    } else {
        None
    }
}

fn requested_codecs(host_codecs: &[String], preference: Option<&str>) -> Vec<&'static str> {
    let primary = Codec::negotiate(host_codecs, preference);
    let mut out = vec![codec_id(primary)];
    let secondary = match primary {
        Codec::Hevc => Codec::H264,
        Codec::H264 => Codec::Hevc,
    };
    let secondary_id = codec_id(secondary);
    if host_codecs
        .iter()
        .any(|c| c.eq_ignore_ascii_case(secondary_id))
    {
        out.push(secondary_id);
    }
    out
}

fn is_udp_input_kind(kind: u8) -> bool {
    matches!(kind, 1 | 4 | 11 | 12 | 14 | 17)
}

// Decoder submission can succeed without producing a frame. Only output callbacks
// advance this clock. Packet activity, including Pong, cannot extend the deadline.
#[derive(Default)]
struct DecoderOutput {
    last_frame: Option<Instant>,
    frames: usize,
    fault: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum RecoveryAction {
    Continue,
    Keyframe,
    Reconnect,
}

struct VideoRecovery {
    last_frame: Instant,
    last_request: Option<Instant>,
    requests: u8,
    fault: bool,
}

impl VideoRecovery {
    fn new(now: Instant) -> Self {
        Self {
            last_frame: now,
            last_request: None,
            requests: 0,
            fault: false,
        }
    }

    fn observe(&mut self, output: &mut DecoderOutput) {
        if let Some(at) = output.last_frame {
            if at > self.last_frame {
                self.last_frame = at;
                self.last_request = None;
                self.requests = 0;
                self.fault = false;
            }
        }
        self.fault |= std::mem::take(&mut output.fault);
    }

    fn poll(&mut self, now: Instant) -> RecoveryAction {
        let silent = now.saturating_duration_since(self.last_frame);
        if silent >= Duration::from_secs(8) {
            return RecoveryAction::Reconnect;
        }
        if (self.fault || silent >= Duration::from_secs(2))
            && self.requests < 4
            && self
                .last_request
                .is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_secs(1))
        {
            self.requests += 1;
            self.last_request = Some(now);
            return RecoveryAction::Keyframe;
        }
        RecoveryAction::Continue
    }
}

// Keep a small reorder window, then skip missing packets instead of adding
// unbounded latency to audio. Comparisons also work across sequence wraparound.
#[derive(Default)]
struct AudioSequence {
    expected: Option<u32>,
    pending: HashMap<u32, (Instant, Vec<u8>)>,
}

impl AudioSequence {
    const WINDOW: i32 = 8;
    const WAIT: Duration = Duration::from_millis(20);

    fn receive(&mut self, seq: u32, opus: &[u8], now: Instant) -> Vec<Vec<u8>> {
        let expected = *self.expected.get_or_insert(seq);
        if seq_distance(seq, expected) < 0 || self.pending.contains_key(&seq) {
            return Vec::new();
        }
        if seq_distance(seq, expected) >= Self::WINDOW {
            self.expected = Some(seq);
            self.pending
                .retain(|buffered, _| seq_distance(*buffered, seq) >= 0);
        }
        self.pending.insert(seq, (now, opus.to_vec()));
        self.poll(now)
    }

    fn poll(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(expected) = self.expected {
            if let Some((_, bytes)) = self.pending.remove(&expected) {
                out.push(bytes);
                self.expected = Some(expected.wrapping_add(1));
                continue;
            }
            if self
                .pending
                .values()
                .any(|(at, _)| now.saturating_duration_since(*at) >= Self::WAIT)
            {
                self.expected = self
                    .pending
                    .keys()
                    .copied()
                    .min_by_key(|seq| seq_distance(*seq, expected));
                continue;
            }
            break;
        }
        out
    }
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

async fn bind_udp_for_target(target: SocketAddr) -> Result<UdpSocket> {
    let local: SocketAddr = match target.ip() {
        IpAddr::V4(ip) if ip.is_loopback() => (Ipv4Addr::LOCALHOST, 0).into(),
        IpAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        IpAddr::V6(ip) if ip.is_loopback() => (Ipv6Addr::LOCALHOST, 0).into(),
        IpAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let socket = UdpSocket::bind(local)
        .await
        .context("Failed to bind local UDP socket")?;
    socket
        .connect(target)
        .await
        .context("Failed to connect UDP socket to host")?;
    Ok(socket)
}

async fn connect_once(
    endpoint: &Endpoint,
    events: &Sender<Event>,
    settings: &HostSettings,
    commands: &Receiver<Command>,
    gamepad_task: &mut SessionTask,
) -> Result<String> {
    let _ = events.send(Event::Progress("Signaling")).await;
    let mut request = endpoint
        .socket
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
    let (ws, _) = tokio_tungstenite::connect_async(request)
        .await
        .context("Could not reach the host")?;
    let (write, mut read) = ws.split();
    let write = Arc::new(Mutex::new(write));

    let hello = match read.next().await {
        Some(Ok(Message::Text(t))) => t.to_string(),
        Some(Ok(_)) => return Err(anyhow!("Unexpected host response")),
        Some(Err(e)) => return Err(e.into()),
        None => return Err(anyhow!("Host closed before signaling started")),
    };
    let hello: ServerMessage = serde_json::from_str(&hello).context("Invalid host hello")?;
    let ServerMessage::Hello { sessionId: _, host } = hello else {
        return Err(anyhow!("Host did not start the session"));
    };
    let _ = events.send(Event::Host(Box::new(host.clone()))).await;
    if host.capabilities.protocolVersion > 2 {
        return Err(anyhow!("This host requires a newer nanoctl app"));
    }
    if !host.supports_udp() {
        return Err(anyhow!("This host does not support direct UDP transport"));
    }

    let codecs = requested_codecs(&host.capabilities.codecs, settings.codec.as_deref());
    let start_msg = encode_udp_start_json(&codecs, host.audio_available());
    write
        .lock()
        .await
        .send(Message::Text(start_msg.into()))
        .await
        .context("Failed to start UDP session")?;

    let _ = events.send(Event::Progress("Networking")).await;
    let (address, port, token_hex, ready_codec, audio_enabled, video_repair) = loop {
        match read.next().await {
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
                    ServerMessage::End { reason } => return Ok(reason),
                    ServerMessage::Hello { .. }
                    | ServerMessage::Clipboard { .. }
                    | ServerMessage::UdpFeedback { .. } => {}
                }
            }
            Some(Ok(Message::Close(_))) | None => {
                return Err(anyhow!("Host closed before UDP session was ready"));
            }
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(e.into()),
        }
    };

    let token = parse_udp_token(&token_hex)?;
    let ip: IpAddr = address
        .parse()
        .with_context(|| format!("Invalid UDP address {address:?}"))?;
    let target = SocketAddr::new(ip, port);
    let socket = Arc::new(bind_udp_for_target(target).await?);

    // Repeat UDP Hello every 50 ms until HelloAck arrives (8 s timeout).
    let hello_pkt = encode_udp_packet(UdpPacketKind::Hello, 0, token, &[]);
    let handshake_start = Instant::now();
    let mut hello_tick = tokio::time::interval(Duration::from_millis(50));
    let mut recv_buf = vec![0u8; 65_536];
    loop {
        tokio::select! {
            _ = hello_tick.tick() => {
                if handshake_start.elapsed() > Duration::from_secs(8) {
                    return Err(anyhow!("UDP handshake timed out"));
                }
                let _ = socket.send(&hello_pkt).await;
            }
            recv = socket.recv(&mut recv_buf) => {
                if let Ok(len) = recv {
                    if let Some((header, _)) = decode_udp_packet(&recv_buf[..len]) {
                        if header.token == token && header.kind == UdpPacketKind::HelloAck {
                            break;
                        }
                    }
                }
            }
            ws_msg = read.next() => {
                match ws_msg {
                    Some(Ok(Message::Text(t))) => {
                        if let Ok(server) = serde_json::from_str::<ServerMessage>(&t) {
                            match server {
                                ServerMessage::End { reason } => return Ok(reason),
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
                    let mut writer = write.lock().await;
                    let _ = writer.send(Message::Text(encode_end_json().into())).await;
                    let _ = writer.send(Message::Close(None)).await;
                    let _ = writer.close().await;
                    return Ok("Disconnected".into());
                }
            }
        }
    }

    let _ = events.send(Event::Progress("Media")).await;
    let _ = events.send(Event::InputReady).await;

    let codec = codec_from_str(&ready_codec)
        .unwrap_or_else(|| Codec::negotiate(&host.capabilities.codecs, settings.codec.as_deref()));
    let (frame_tx, frame_rx) = std::sync::mpsc::channel();
    let mut decoder = Decoder::new(codec, frame_tx);
    let decoder_output = Arc::new(std::sync::Mutex::new(DecoderOutput::default()));
    let output = decoder_output.clone();
    let ev = events.clone();
    std::thread::spawn(move || {
        while let Ok(x) = frame_rx.recv() {
            match x {
                Ok(f) => {
                    let mut state = output.lock().unwrap();
                    state.last_frame = Some(Instant::now());
                    state.frames += 1;
                    state.fault = false;
                    drop(state);
                    let _ = ev.try_send(Event::Frame(f));
                }
                Err(e) => {
                    output.lock().unwrap().fault = true;
                    let _ = ev.try_send(Event::Log(e));
                }
            }
        }
    });

    let mut audio_player = if audio_enabled {
        AudioPlayer::start().ok()
    } else {
        None
    };

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (feedback_tx, feedback_rx) = async_channel::unbounded();
    // Gamepad polling: full snapshots ride reliable WS `udp-control`, heartbeats ride UDP `Input`.
    *gamepad_task = {
        let socket_gp = socket.clone();
        let write_gp = write.clone();
        let mut stop_gp = shutdown_rx.clone();
        SessionTask(Some(tokio::spawn(async move {
            let mut gamepads = crate::gamepad::SessionGamepads::new();
            let mut sequence = 0u8;
            let mut last_snapshot: Option<Vec<u8>> = None;
            let mut last_full_sent = Instant::now() - Duration::from_secs(3);
            let mut last_heartbeat = Instant::now() - Duration::from_secs(1);
            let mut tick = tokio::time::interval(Duration::from_millis(16));
            loop {
                tokio::select! {
                    _ = stop_gp.changed() => break,
                    Ok(feedback) = feedback_rx.recv() => gamepads.feedback(feedback),
                    _ = tick.tick() => {
                        let now = Instant::now();
                        let next_seq = sequence.wrapping_add(1);
                        if let Some(report) = gamepads.full_snapshot(next_seq) {
                            let changed = last_snapshot
                                .as_ref()
                                .is_none_or(|prev| prev[2..] != report[2..]);
                            if changed || now.duration_since(last_full_sent) >= Duration::from_secs(2) {
                                sequence = next_seq;
                                last_snapshot = Some(report.clone());
                                last_full_sent = now;
                                last_heartbeat = now;
                                let msg = encode_udp_control_json(&report);
                                if write_gp.lock().await.send(Message::Text(msg.into())).await.is_err() {
                                    break;
                                }
                            } else if now.duration_since(last_heartbeat) >= Duration::from_millis(250) {
                                last_heartbeat = now;
                                let pkt = encode_udp_packet(UdpPacketKind::Input, 0, token, &[11]);
                                let _ = socket_gp.send(&pkt).await;
                            }
                        } else if last_snapshot.is_some() {
                            sequence = next_seq;
                            last_snapshot = None;
                            last_full_sent = now;
                            let detach = [2u8, sequence, 0];
                            let msg = encode_udp_control_json(&detach);
                            if write_gp.lock().await.send(Message::Text(msg.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        })))
    };

    let mut audio_sequence = AudioSequence::default();
    let mut recovery = VideoRecovery::new(Instant::now());
    let mut video = VideoReassembler::new(video_repair);
    let mut rtt = RttTracker::new(Instant::now());
    let mut feedback_validator = UdpGamepadFeedbackSequenceValidator::default();
    let mut last_received = Instant::now();
    let mut last_fed = 0usize;
    let mut last_stats = Instant::now();

    let mut ping_tick = tokio::time::interval(Duration::from_millis(250));
    let mut maint_tick = tokio::time::interval(Duration::from_millis(10));
    let mut stats_tick = tokio::time::interval(Duration::from_secs(1));

    // Request an initial keyframe immediately after handshake.
    for action in video.begin(Instant::now()) {
        apply_video_action(action, &mut decoder, &socket, token, &mut video).await;
    }

    let result: Result<String> = loop {
        tokio::select! {
            recv = socket.recv(&mut recv_buf) => {
                let len = match recv {
                    Ok(n) => n,
                    Err(e) => break Err(e.into()),
                };
                let now = Instant::now();
                let Some((header, payload)) = decode_udp_packet(&recv_buf[..len]) else {
                    continue;
                };
                if header.token != token {
                    continue;
                }
                last_received = now;
                match header.kind {
                    UdpPacketKind::Pong => {
                        if payload.len() >= 8 {
                            let sent_ms = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                            if let Some(sample_ms) = rtt.record_pong(sent_ms, now) {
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
                        let actions = video.receive(payload, now);
                        for action in actions {
                            apply_video_action(action, &mut decoder, &socket, token, &mut video).await;
                        }
                    }
                    UdpPacketKind::Audio => {
                        if let Some((seq, _ts, opus)) = decode_audio_payload(payload) {
                            for packet in audio_sequence.receive(seq, opus, now) {
                                if let Some(player) = &mut audio_player {
                                    player.push_opus(&packet);
                                }
                            }
                        }
                    }
                    UdpPacketKind::GamepadFeedback => {
                        if let Some(feedback) = feedback_validator.accept(payload) {
                            let _ = feedback_tx.try_send(feedback);
                        }
                    }
                    _ => {}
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
                            ServerMessage::UdpFeedback { base64 } => {
                                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(base64) {
                                    if let Some(feedback) = decode_gamepad_feedback(&bytes) {
                                        let _ = feedback_tx.try_send(feedback);
                                    }
                                }
                            }
                            ServerMessage::AudioOutputs { outputs, selectedId } => {
                                let _ = events.send(Event::AudioOutputs(outputs, selectedId)).await;
                            }
                            ServerMessage::End { reason } => break Ok(reason),
                            ServerMessage::Hello { .. } | ServerMessage::UdpReady { .. } => {}
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        break Err(anyhow!("Signaling socket closed"));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => break Err(e.into()),
                }
            }
            cmd = commands.recv() => {
                match cmd {
                    Ok(Command::Input(b)) => {
                        if let Some(&kind) = b.first() {
                            if is_udp_input_kind(kind) {
                                let pkt = encode_udp_packet(UdpPacketKind::Input, 0, token, &b);
                                let _ = socket.send(&pkt).await;
                            } else {
                                let msg = encode_udp_control_json(&b);
                                let _ = write.lock().await.send(Message::Text(msg.into())).await;
                            }
                        }
                    }
                    Ok(Command::ControlJson(s)) => {
                        let msg = encode_udp_control_json(s.as_bytes());
                        let _ = write.lock().await.send(Message::Text(msg.into())).await;
                    }
                    Ok(Command::ClipboardText(t)) => {
                        let msg = encode_clipboard_json(&t);
                        let _ = write.lock().await.send(Message::Text(msg.into())).await;
                    }
                    Ok(Command::AudioOutput(id)) => {
                        let msg = encode_select_audio_output_json(Some(&id));
                        let _ = write.lock().await.send(Message::Text(msg.into())).await;
                    }
                    Ok(Command::Disconnect) | Err(_) => {
                        gamepad_task.stop().await;
                        let mut writer = write.lock().await;
                        let _ = writer.send(Message::Text(encode_end_json().into())).await;
                        let _ = writer.send(Message::Close(None)).await;
                        let _ = writer.close().await;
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
            _ = maint_tick.tick() => {
                let now = Instant::now();
                let last_frame = recovery.last_frame;
                recovery.observe(&mut decoder_output.lock().unwrap());
                if recovery.last_frame > last_frame {
                    video.recovery_requests = 0;
                }
                match recovery.poll(now) {
                    RecoveryAction::Reconnect => break Err(anyhow!("Video recovery timed out")),
                    RecoveryAction::Keyframe => {
                        for action in video.on_decoder_fault(now) {
                            apply_video_action(action, &mut decoder, &socket, token, &mut video).await;
                        }
                    }
                    RecoveryAction::Continue => {}
                }
                for packet in audio_sequence.poll(now) {
                    if let Some(player) = &mut audio_player {
                        player.push_opus(&packet);
                    }
                }
                let actions = video.poll(now);
                for action in actions {
                    apply_video_action(action, &mut decoder, &socket, token, &mut video).await;
                }
            }
            _ = stats_tick.tick() => {
                let now = Instant::now();
                let (received, lost) = video.take_link_stats();
                let rtt_wire = rtt.wire_rtt_ms(now).unwrap_or(0);
                let stats_payload = encode_link_stats(received, lost, rtt_wire);
                let pkt = encode_udp_packet(UdpPacketKind::LinkStats, 0, token, &stats_payload);
                let _ = socket.send(&pkt).await;

                let elapsed = last_stats.elapsed().as_secs_f64().max(0.001);
                let fps = ((video.fed - last_fed) as f64 / elapsed).round() as usize;
                let rtt_suffix = rtt
                    .current_ms(now)
                    .map(|ms| format!("  {ms} ms"))
                    .unwrap_or_default();
                let decoded_frames = decoder_output.lock().unwrap().frames;
                let _ = events
                    .send(Event::Stats(format!(
                        "{fps} fps  {} fed  {} decoded  {} dropped  {} gaps  {} kf{rtt_suffix}",
                        video.fed, decoded_frames, decoder.dropped, video.gaps, video.kf_requests
                    )))
                    .await;
                last_fed = video.fed;
                last_stats = now;
            }
        }
    };

    let _ = shutdown_tx.send(true);
    gamepad_task.stop().await;
    result
}

async fn apply_video_action(
    action: VideoAction,
    decoder: &mut Decoder,
    socket: &UdpSocket,
    token: u64,
    video: &mut VideoReassembler,
) {
    match action {
        VideoAction::Decode { seq, au, key } => {
            if decoder.decode(&au, key, seq).is_err() {
                for follow_up in video.on_decoder_fault(Instant::now()) {
                    if let VideoAction::RequestKeyframe = follow_up {
                        let pkt = encode_udp_packet(UdpPacketKind::KeyframeReq, 0, token, &[]);
                        let _ = socket.send(&pkt).await;
                    }
                }
            }
        }
        VideoAction::RequestKeyframe => {
            let pkt = encode_udp_packet(UdpPacketKind::KeyframeReq, 0, token, &[]);
            let _ = socket.send(&pkt).await;
        }
        VideoAction::RequestRepair { seq, missing_parts } => {
            let payload = encode_video_repair(seq, &missing_parts);
            let pkt = encode_udp_packet(UdpPacketKind::VideoRepair, 0, token, &payload);
            let _ = socket.send(&pkt).await;
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum VideoAction {
    Decode { seq: u32, au: Vec<u8>, key: bool },
    RequestKeyframe,
    RequestRepair { seq: u32, missing_parts: Vec<u16> },
}

struct FragmentedFrame {
    key: bool,
    parts: u16,
    got: Vec<Option<Vec<u8>>>,
    count: u16,
    first_seen: Instant,
    last_seen: Instant,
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

pub struct VideoReassembler {
    repair_enabled: bool,
    rtt_ms: Option<f64>,
    fragments: HashMap<u32, FragmentedFrame>,
    reordered: HashMap<u32, ReorderedFrame>,
    repair_requests: HashMap<u32, RepairRequestState>,
    repair_gap: Option<(u32, Instant)>,
    completed_sequences: HashSet<u32>,
    completed_order: VecDeque<u32>,
    missing_sequences: HashSet<u32>,
    missing_order: VecDeque<u32>,
    loss_scan_seq: Option<u32>,
    keyframe_seqs_in_flight: HashSet<u32>,
    keyframe_in_flight_at: Option<Instant>,
    expected: Option<u32>,
    newest: Option<u32>,
    waiting_key: bool,
    last_kf: Option<Instant>,
    recovery_requests: u8,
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

    pub fn new(repair_enabled: bool) -> Self {
        Self {
            repair_enabled,
            rtt_ms: None,
            fragments: HashMap::new(),
            reordered: HashMap::new(),
            repair_requests: HashMap::new(),
            repair_gap: None,
            completed_sequences: HashSet::new(),
            completed_order: VecDeque::new(),
            missing_sequences: HashSet::new(),
            missing_order: VecDeque::new(),
            loss_scan_seq: None,
            keyframe_seqs_in_flight: HashSet::new(),
            keyframe_in_flight_at: None,
            expected: None,
            newest: None,
            waiting_key: true,
            last_kf: None,
            recovery_requests: 0,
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

    pub fn begin(&mut self, now: Instant) -> Vec<VideoAction> {
        let mut actions = Vec::new();
        self.request_keyframe_throttled(now, false, &mut actions);
        actions
    }

    pub fn update_rtt_ms(&mut self, value: Option<f64>, _now: Instant) {
        self.rtt_ms = value.filter(|v| v.is_finite() && *v >= 0.0);
        let interval = self.repair_retry_interval();
        for req in self.repair_requests.values_mut() {
            let candidate = req.sent_at + interval * Self::repair_backoff(req.attempts);
            if candidate > req.retry_at {
                req.retry_at = candidate;
            }
        }
    }

    pub fn take_link_stats(&mut self) -> (u32, u32) {
        let out = (self.received, self.lost);
        self.received = 0;
        self.lost = 0;
        out
    }

    pub fn on_decoder_fault(&mut self, now: Instant) -> Vec<VideoAction> {
        let mut actions = Vec::new();
        self.waiting_key = true;
        self.reordered.clear();
        self.request_keyframe_throttled(now, false, &mut actions);
        actions
    }

    pub fn poll(&mut self, now: Instant) -> Vec<VideoAction> {
        let mut actions = Vec::new();
        self.expire_reorder_state(now, &mut actions);
        if self.waiting_key {
            self.request_keyframe_throttled(now, true, &mut actions);
        }
        actions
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
        actions: &mut Vec<VideoAction>,
    ) {
        if respect_in_flight && self.is_keyframe_in_flight(now) {
            return;
        }
        if self
            .last_kf
            .is_some_and(|last| now.saturating_duration_since(last) < Self::KEYFRAME_COOLDOWN)
        {
            return;
        }
        if self.recovery_requests >= 8 {
            return;
        }
        self.recovery_requests += 1;
        self.last_kf = Some(now);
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

    fn note_reference_chain_loss(&mut self, now: Instant, actions: &mut Vec<VideoAction>) {
        self.waiting_key = true;
        self.gaps += 1;
        self.reordered.clear();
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

    fn request_missing_parts(&mut self, now: Instant, actions: &mut Vec<VideoAction>) {
        if !self.repair_enabled {
            return;
        }
        self.refresh_repair_state(now);
        let mut to_request: Vec<(u32, Vec<u16>)> = Vec::new();
        for (&seq, entry) in &self.fragments {
            if let Some(expected) = self.expected {
                if seq_distance(seq, expected) < 0 && !(entry.key && self.waiting_key) {
                    continue;
                }
            }
            let deadline = self.repair_deadline(seq, entry.last_seen + Self::REPAIR_INITIAL_DELAY);
            if now < deadline {
                continue;
            }
            let missing: Vec<u16> = entry
                .got
                .iter()
                .enumerate()
                .filter_map(|(i, slot)| slot.is_none().then_some(i as u16))
                .take(UDP_REPAIR_MAX_PARTS)
                .collect();
            if !missing.is_empty() {
                to_request.push((seq, missing));
            }
        }
        to_request.sort_by_key(|(seq, _)| *seq);
        for (seq, missing_parts) in to_request {
            self.record_repair(seq, now);
            actions.push(VideoAction::RequestRepair { seq, missing_parts });
        }

        if let Some((expected, since)) = self.repair_gap {
            if !self.fragments.contains_key(&expected) {
                let deadline = self.repair_deadline(expected, since + Self::REPAIR_INITIAL_DELAY);
                if now >= deadline {
                    self.record_repair(expected, now);
                    actions.push(VideoAction::RequestRepair {
                        seq: expected,
                        missing_parts: Vec::new(),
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

    fn expire_reorder_state(&mut self, now: Instant, actions: &mut Vec<VideoAction>) {
        self.request_missing_parts(now, actions);
        let mut expired = false;
        let expected = self.expected;
        let newest = self.newest;
        let waiting_key = self.waiting_key;
        let keyframe_age = self.keyframe_reorder_age();
        let partial_window = self.partial_window();
        let repair_enabled = self.repair_enabled;

        let mut drop_stale = Vec::new();
        let mut drop_expired = Vec::new();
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
            self.fragments.remove(&seq);
            if is_key {
                self.keyframe_seqs_in_flight.remove(&seq);
            }
        }
        for (seq, is_key) in drop_expired {
            self.fragments.remove(&seq);
            if is_key {
                self.keyframe_seqs_in_flight.remove(&seq);
            }
            self.count_missing_video_frame(seq);
            self.count_missing_video_frames(seq);
            expired = true;
        }

        let hold_for_key_repair =
            self.repair_enabled && self.waiting_key && self.is_keyframe_in_flight(now);
        let retention = if hold_for_key_repair {
            keyframe_age
        } else {
            Self::REORDER_AGE
        };
        let mut drop_reordered_stale = Vec::new();
        let mut drop_reordered_expired = Vec::new();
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
            self.reordered.remove(&seq);
        }
        for seq in drop_reordered_expired {
            self.reordered.remove(&seq);
            self.count_missing_video_frames(seq);
            expired = true;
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
        actions: &mut Vec<VideoAction>,
    ) {
        self.expected = Some(seq.wrapping_add(1));
        if self.waiting_key {
            if !key {
                self.request_keyframe_throttled(now, true, actions);
                return;
            }
            self.waiting_key = false;
            self.last_kf = None;
        }
        self.fed += 1;
        actions.push(VideoAction::Decode { seq, au, key });
    }

    pub fn receive(&mut self, bytes: &[u8], now: Instant) -> Vec<VideoAction> {
        let mut actions = Vec::new();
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
        self.expire_reorder_state(now, &mut actions);

        if self.completed_sequences.contains(&seq) {
            let allow_retry = self.repair_enabled
                && self.expected.is_some_and(|exp| seq_distance(seq, exp) >= 0)
                && !self.reordered.contains_key(&seq);
            if !allow_retry {
                return actions;
            }
        }

        if !(key && self.waiting_key)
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

        let mut au = bytes[offset..].to_vec();
        if fragmented {
            let entry = self
                .fragments
                .entry(seq)
                .or_insert_with(|| FragmentedFrame {
                    key,
                    parts,
                    got: vec![None; parts as usize],
                    count: 0,
                    first_seen: now,
                    last_seen: now,
                });
            if entry.parts != parts || entry.key != key || usize::from(part) >= entry.got.len() {
                return actions;
            }
            entry.last_seen = now;
            if entry.got[usize::from(part)].is_none() {
                entry.got[usize::from(part)] = Some(au);
                entry.count += 1;
            }
            if entry.count < entry.parts {
                if self.fragments.len() > 32 {
                    self.fragments.clear();
                    if !self.waiting_key {
                        self.note_reference_chain_loss(now, &mut actions);
                    }
                }
                return actions;
            }
            let Some(entry) = self.fragments.remove(&seq) else {
                return actions;
            };
            let total: usize = entry.got.iter().flatten().map(Vec::len).sum();
            au = Vec::with_capacity(total);
            for piece in entry.got.into_iter().flatten() {
                au.extend_from_slice(&piece);
            }
        }

        if key {
            self.keyframe_seqs_in_flight.remove(&seq);
            self.keyframe_in_flight_at = Some(now);
        }

        if self.expected.is_none() {
            self.expected = Some(seq);
        }
        let mut expected = self.expected.unwrap_or(seq);
        let mut diff = seq_distance(seq, expected);
        if diff < 0 && key && self.waiting_key {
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
            return actions;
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
                self.fragments.remove(&buffered);
                if is_key_entry {
                    self.keyframe_seqs_in_flight.remove(&buffered);
                }
            }
        }

        let mut deliver_now = diff == 0 && (key || !self.waiting_key);
        if diff > 0 && key {
            deliver_now = true;
            self.reordered
                .retain(|buffered, _| seq_distance(*buffered, seq) >= 0);
        } else if diff > 0 || (self.waiting_key && !key) {
            self.reordered.insert(
                seq,
                ReorderedFrame {
                    au: au.clone(),
                    key,
                    first_seen: now,
                },
            );
            if self.reordered.len() > self.window() && !self.waiting_key {
                if let Some(newest) = self.newest {
                    self.count_missing_video_frames(newest);
                }
                self.note_reference_chain_loss(now, &mut actions);
            }
        }
        let _ = expected;
        if deliver_now {
            self.deliver(seq, au, key, now, &mut actions);
        }
        while !self.waiting_key {
            let Some(exp) = self.expected else {
                break;
            };
            let Some(entry) = self.reordered.remove(&exp) else {
                break;
            };
            self.deliver(exp, entry.au, entry.key, now, &mut actions);
        }
        actions
    }
}

fn seq_distance(newer: u32, older: u32) -> i32 {
    newer.wrapping_sub(older) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn pong_activity_cannot_extend_the_video_deadline() {
        let t0 = Instant::now();
        let mut recovery = VideoRecovery::new(t0);
        let mut rtt = RttTracker::new(t0);
        let mut requests = 0;
        for ms in (250..8_000).step_by(250) {
            let now = t0 + Duration::from_millis(ms);
            assert!(rtt.record_pong(ms - 20, now).is_some());
            if recovery.poll(now) == RecoveryAction::Keyframe {
                requests += 1;
            }
        }
        assert_eq!(requests, 4);
        assert_eq!(
            recovery.poll(t0 + Duration::from_secs(8)),
            RecoveryAction::Reconnect
        );
    }

    #[test]
    fn repeated_decoder_faults_do_not_reset_recovery_but_output_does() {
        let t0 = Instant::now();
        let mut recovery = VideoRecovery::new(t0);
        let mut output = DecoderOutput::default();
        for second in 0..8 {
            output.fault = true;
            recovery.observe(&mut output);
            assert_ne!(
                recovery.poll(t0 + Duration::from_secs(second)),
                RecoveryAction::Reconnect
            );
        }
        assert_eq!(
            recovery.poll(t0 + Duration::from_secs(8)),
            RecoveryAction::Reconnect
        );
        output.last_frame = Some(t0 + Duration::from_secs(8));
        recovery.observe(&mut output);
        assert_eq!(
            recovery.poll(t0 + Duration::from_secs(9)),
            RecoveryAction::Continue
        );
        assert_eq!(
            recovery.poll(t0 + Duration::from_secs(10)),
            RecoveryAction::Keyframe
        );
        assert_eq!(
            recovery.poll(t0 + Duration::from_secs(16)),
            RecoveryAction::Reconnect
        );
    }

    #[test]
    fn keyframe_requests_are_bounded_until_decoded_output_resumes() {
        let t0 = Instant::now();
        let mut video = VideoReassembler::new(false);
        let mut requests = video.begin(t0).len();
        for ms in (10..8_000).step_by(10) {
            requests += video.on_decoder_fault(t0 + Duration::from_millis(ms)).len();
            requests += video.poll(t0 + Duration::from_millis(ms)).len();
        }
        assert_eq!(requests, 8);
    }

    #[test]
    fn audio_reorders_small_gaps_and_rejects_duplicate_and_stale_packets() {
        let t0 = Instant::now();
        let mut audio = AudioSequence::default();
        assert_eq!(audio.receive(10, b"a", t0), vec![b"a".to_vec()]);
        assert!(audio.receive(12, b"c", t0).is_empty());
        assert!(audio.receive(12, b"duplicate", t0).is_empty());
        assert_eq!(
            audio.receive(11, b"b", t0),
            vec![b"b".to_vec(), b"c".to_vec()]
        );
        assert!(audio.receive(11, b"stale", t0).is_empty());
        assert!(audio.receive(14, b"e", t0).is_empty());
        assert!(audio.poll(t0 + Duration::from_millis(19)).is_empty());
        assert_eq!(
            audio.poll(t0 + Duration::from_millis(20)),
            vec![b"e".to_vec()]
        );
        assert!(audio.receive(13, b"late", t0).is_empty());
    }

    #[test]
    fn audio_wraps_sequence_and_bounds_memory_during_large_gaps() {
        let t0 = Instant::now();
        let mut audio = AudioSequence::default();
        assert_eq!(audio.receive(u32::MAX, b"a", t0), vec![b"a".to_vec()]);
        assert!(audio.receive(1, b"c", t0).is_empty());
        assert_eq!(
            audio.receive(0, b"b", t0),
            vec![b"b".to_vec(), b"c".to_vec()]
        );
        for seq in 3..1_000 {
            audio.receive(seq, b"x", t0);
            assert!(audio.pending.len() < AudioSequence::WINDOW as usize);
        }
        assert!(audio.receive(1, b"stale", t0).is_empty());
    }

    #[tokio::test]
    async fn disconnect_joins_gamepad_task_under_websocket_write_backpressure() {
        use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
        let (client, _unread_peer) = tokio::io::duplex(1);
        let ws = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let (writer, _) = ws.split();
        let writer = Arc::new(Mutex::new(writer));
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

    fn video_heartbeat(next_seq: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(5);
        out.extend_from_slice(&next_seq.to_le_bytes());
        out.push(8);
        out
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
            missing_parts: vec![1],
        }));

        // Retransmitted part 1 arrives -> complete keyframe delivered
        let delivered = rx.receive(
            &video_fragment(1, true, 1, 3, b"BBB"),
            t0 + Duration::from_millis(25),
        );
        assert_eq!(
            delivered,
            vec![VideoAction::Decode {
                seq: 1,
                au: b"AAABBBCCC".to_vec(),
                key: true,
            }]
        );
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
            vec![VideoAction::RequestRepair {
                seq: 11,
                missing_parts: vec![],
            }]
        );

        // RTT = 50 ms -> retry interval = 70 ms; must not retry at +50 ms
        assert!(rx.poll(t0 + Duration::from_millis(60)).is_empty());

        // Retries at +70 ms after first attempt
        let req2 = rx.poll(t0 + Duration::from_millis(85));
        assert_eq!(
            req2,
            vec![VideoAction::RequestRepair {
                seq: 11,
                missing_parts: vec![],
            }]
        );

        // Missing seq 11 arrives -> both 11 and buffered 12 decode in order
        let recovered = rx.receive(
            &video_packet(11, false, b"D11"),
            t0 + Duration::from_millis(95),
        );
        assert_eq!(
            recovered,
            vec![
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
            ]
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
        assert_eq!(actions, vec![VideoAction::RequestKeyframe]);
        assert_eq!(rx.gaps, 1);

        // Newer keyframe seq 5 jumps ahead and resumes decoding
        let resumed = rx.receive(
            &video_packet(5, true, b"K5"),
            t0 + Duration::from_millis(100),
        );
        assert_eq!(
            resumed,
            vec![VideoAction::Decode {
                seq: 5,
                au: b"K5".to_vec(),
                key: true,
            }]
        );
        let (received, lost) = rx.take_link_stats();
        assert_eq!(received, 2);
        assert!(lost >= 1);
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
}
