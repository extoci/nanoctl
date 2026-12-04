use crate::audio::AudioPlayer;
#[cfg(test)]
use crate::decoder::ParameterSets;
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
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    net::UdpSocket,
    sync::{Mutex, watch},
};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

#[derive(Clone, Debug, PartialEq)]
pub struct StreamStats {
    pub fps: usize,
    pub bitrate_kbps: u32,
    pub rtt_ms: Option<u64>,
    pub packet_loss_percent: f64,
    pub codec: &'static str,
}

#[allow(dead_code)]
pub enum Event {
    Progress(&'static str),
    Host(Box<HostInfo>),
    Frame {
        generation: u64,
        frame: SendFrame,
    },
    Stats(StreamStats),
    Log(String),
    Closed {
        generation: u64,
        reason: String,
        reconnecting: bool,
    },
    ClipboardText(String),
    AudioOutputs(Vec<AudioOutput>, Option<String>),
    InputReady,
}

// Discovery is independent of the currently connected session.
pub enum AppEvent {
    Session { session_id: u64, event: Event },
    Hosts(Vec<DiscoveredHost>),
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
    pub session_id: u64,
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
    let h = SessionHandle {
        session_id,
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
    events: SessionEvents,
    settings: HostSettings,
    commands: Receiver<Command>,
    wants: Arc<AtomicBool>,
) {
    let mut attempt = 0u32;
    let mut generation = 0u64;
    while wants.load(Ordering::SeqCst) {
        attempt += 1;
        generation += 1;
        let mut gamepad_task = SessionTask(None);
        let result = {
            let connection = connect_once(
                &endpoint,
                &events,
                &settings,
                &commands,
                &mut gamepad_task,
                generation,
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
                let fatal = text.contains("replaced")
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
    events: &SessionEvents,
    settings: &HostSettings,
    commands: &Receiver<Command>,
    gamepad_task: &mut SessionTask,
    generation: u64,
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
    let hello_pkt = encode_udp_packet(UdpPacketKind::Hello, UDP_CAP_VIDEO_FEC, token, &[]);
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
                    let _ = ev.try_send(Event::Frame {
                        generation,
                        frame: f,
                    });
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

    let mut recovery = VideoRecovery::new(Instant::now());
    let mut video = VideoReassembler::new(video_repair);
    let mut rtt = RttTracker::new(Instant::now());
    let mut feedback_validator = UdpGamepadFeedbackSequenceValidator::default();
    let mut last_received = Instant::now();
    let mut last_fed = 0usize;
    let mut last_stats = Instant::now();
    let mut udp_bytes_since_stats = 0u64;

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
                udp_bytes_since_stats = udp_bytes_since_stats.saturating_add(len as u64);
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
                    UdpPacketKind::VideoFec => {
                        let actions = video.receive_fec(payload, now);
                        for action in actions {
                            apply_video_action(action, &mut decoder, &socket, token, &mut video).await;
                        }
                    }
                    UdpPacketKind::Audio => {
                        if let Some((seq, ts, opus)) = decode_audio_payload(payload) {
                            if let Some(player) = &mut audio_player {
                                player.push_packet(seq, ts, opus, now);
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
                            if kind == 9 && b.len() >= 2 {
                                if let Some(player) = &mut audio_player {
                                    player.set_enabled(b[1] != 0);
                                }
                            }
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
                if let Some(player) = &mut audio_player {
                    player.poll(now);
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
                let decoded_frames = decoder_output.lock().unwrap().frames;
                let _ = decoded_frames;
                let total_link_packets = received.saturating_add(lost);
                let packet_loss_percent = if total_link_packets == 0 {
                    0.0
                } else {
                    lost as f64 * 100.0 / total_link_packets as f64
                };
                let bitrate_kbps = ((udp_bytes_since_stats as f64 * 8.0) / elapsed / 1000.0).round() as u32;
                udp_bytes_since_stats = 0;
                let _ = events
                    .send(Event::Stats(StreamStats {
                        fps,
                        bitrate_kbps,
                        rtt_ms: rtt.current_ms(now),
                        packet_loss_percent,
                        codec: codec_id(codec),
                    }))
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

const VIDEO_FEC_FLAG: u8 = 0x10;
const VIDEO_FEC_HEADER_LEN: usize = 10;
const VIDEO_FEC_MAX_DATA_SHARDS: usize = 239;
const VIDEO_FEC_MAX_PARITY_SHARDS: usize = 16;
const VIDEO_FEC_MAX_SHARD_LEN: usize = 2 + 1160;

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

struct Gf256NibbleTables {
    lo: [u8; 16],
    hi: [u8; 16],
}

impl Gf256NibbleTables {
    #[inline]
    fn new(coef: u8) -> Self {
        let mut lo = [0u8; 16];
        let mut hi = [0u8; 16];
        for i in 0..16u8 {
            lo[usize::from(i)] = gf256_mul(coef, i);
            hi[usize::from(i)] = gf256_mul(coef, i << 4);
        }
        Self { lo, hi }
    }
}

#[inline]
fn gf256_xor_mul_scalar(dst: &mut [u8], src: &[u8], tables: &Gf256NibbleTables) {
    debug_assert_eq!(dst.len(), src.len());
    for (d, s) in dst.iter_mut().zip(src) {
        *d ^= tables.lo[usize::from(s & 0x0f)] ^ tables.hi[usize::from(s >> 4)];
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

#[inline]
fn gf256_xor_mul(dst: &mut [u8], src: &[u8], coef: u8) {
    debug_assert_eq!(dst.len(), src.len());
    if coef == 1 {
        for (d, s) in dst.iter_mut().zip(src) {
            *d ^= *s;
        }
        return;
    }
    let tables = Gf256NibbleTables::new(coef);
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("ssse3") {
            unsafe { gf256_xor_mul_ssse3(dst, src, &tables) };
            return;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { gf256_xor_mul_neon(dst, src, &tables) };
        return;
    }
    #[allow(unreachable_code)]
    gf256_xor_mul_scalar(dst, src, &tables);
}

fn xor_mul_in_place(bytes: &mut [u8], coef: u8) {
    if coef == 1 {
        return;
    }
    let tables = Gf256NibbleTables::new(coef);
    for byte in bytes {
        *byte = tables.lo[usize::from(*byte & 0x0f)] ^ tables.hi[usize::from(*byte >> 4)];
    }
}

fn fec_recover_chunks(
    parts: usize,
    parity_count: usize,
    received_data: &[Option<Vec<u8>>],
    received_parity: &[(usize, &[u8])],
) -> Option<Vec<Vec<u8>>> {
    if parts < 2
        || parts > VIDEO_FEC_MAX_DATA_SHARDS
        || parity_count == 0
        || parity_count > VIDEO_FEC_MAX_PARITY_SHARDS
        || parts + parity_count > 255
        || received_data.len() != parts
    {
        return None;
    }
    let missing: Vec<usize> = (0..parts).filter(|&i| received_data[i].is_none()).collect();
    if missing.is_empty() {
        return Some(received_data.iter().map(|c| c.clone().unwrap()).collect());
    }
    let recovery_count = missing.len();
    if received_parity.len() < recovery_count || recovery_count > VIDEO_FEC_MAX_PARITY_SHARDS {
        return None;
    }
    let chosen = &received_parity[..recovery_count];
    let shard_len = chosen.first()?.1.len();
    if shard_len < 2
        || shard_len > VIDEO_FEC_MAX_SHARD_LEN
        || chosen.iter().any(|(_, shard)| shard.len() != shard_len)
        || received_data
            .iter()
            .flatten()
            .any(|chunk| 2 + chunk.len() > shard_len)
    {
        return None;
    }

    let mut matrix = vec![vec![0u8; recovery_count]; recovery_count];
    let mut rhs = vec![vec![0u8; shard_len]; recovery_count];
    let mut padded = vec![0u8; shard_len];
    for (row, (parity_idx, parity)) in chosen.iter().enumerate() {
        rhs[row].copy_from_slice(parity);
        for (data_idx, chunk) in received_data.iter().enumerate() {
            let Some(chunk) = chunk else { continue };
            let coef = cauchy_coef(*parity_idx, data_idx, parity_count);
            let len = (chunk.len() as u16).to_le_bytes();
            rhs[row][0] ^= gf256_mul(coef, len[0]);
            rhs[row][1] ^= gf256_mul(coef, len[1]);
            padded[2..2 + chunk.len()].copy_from_slice(chunk);
            padded[2 + chunk.len()..].fill(0);
            gf256_xor_mul(&mut rhs[row][2..], &padded[2..], coef);
        }
        for (column, missing_idx) in missing.iter().enumerate() {
            matrix[row][column] = cauchy_coef(*parity_idx, *missing_idx, parity_count);
        }
    }

    for column in 0..recovery_count {
        let pivot_row = (column..recovery_count).find(|&row| matrix[row][column] != 0)?;
        if pivot_row != column {
            matrix.swap(pivot_row, column);
            rhs.swap(pivot_row, column);
        }
        let inverse_pivot = gf256_inv(matrix[column][column]);
        if inverse_pivot != 1 {
            for value in &mut matrix[column][column..recovery_count] {
                *value = gf256_mul(*value, inverse_pivot);
            }
            xor_mul_in_place(&mut rhs[column], inverse_pivot);
        }
        for row in 0..recovery_count {
            if row == column {
                continue;
            }
            let factor = matrix[row][column];
            if factor == 0 {
                continue;
            }
            for index in column..recovery_count {
                matrix[row][index] ^= gf256_mul(factor, matrix[column][index]);
            }
            let (source_row, target_row) = if row < column {
                let (target_half, source_half) = rhs.split_at_mut(column);
                (&source_half[0][..], &mut target_half[row][..])
            } else {
                let (source_half, target_half) = rhs.split_at_mut(row);
                (&source_half[column][..], &mut target_half[0][..])
            };
            gf256_xor_mul(target_row, source_row, factor);
        }
    }

    let mut result: Vec<Option<Vec<u8>>> = received_data.to_vec();
    for (row, missing_idx) in missing.iter().enumerate() {
        let len = usize::from(u16::from_le_bytes([rhs[row][0], rhs[row][1]]));
        if 2 + len > shard_len {
            return None;
        }
        result[*missing_idx] = Some(rhs[row][2..2 + len].to_vec());
    }
    result.into_iter().collect()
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
    highest_part: u16,
    hole_exposed_at: Option<Instant>,
    fec_parity_count: u8,
    fec_shards: Vec<Option<Vec<u8>>>,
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
    peer_sends_fec: bool,
    expected: Option<u32>,
    last_delivered_seq: Option<u32>,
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
            peer_sends_fec: false,
            expected: None,
            last_delivered_seq: None,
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
            let hole_seen = entry.hole_exposed_at.unwrap_or(entry.last_seen);
            let deadline = self.repair_deadline(seq, hole_seen + Self::REPAIR_INITIAL_DELAY);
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
        self.last_delivered_seq = Some(seq);
        actions.push(VideoAction::Decode { seq, au, key });
    }

    pub fn receive_fec(&mut self, bytes: &[u8], now: Instant) -> Vec<VideoAction> {
        let mut actions = Vec::new();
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

        let entry = self
            .fragments
            .entry(seq)
            .or_insert_with(|| FragmentedFrame {
                key,
                parts: parts as u16,
                got: vec![None; parts],
                count: 0,
                first_seen: now,
                last_seen: now,
                highest_part: 0,
                hole_exposed_at: None,
                fec_parity_count: 0,
                fec_shards: Vec::new(),
            });
        if entry.parts as usize != parts
            || entry.key != key
            || (entry.fec_parity_count != 0 && entry.fec_parity_count as usize != parity_count)
        {
            return actions;
        }
        entry.last_seen = now;
        entry.fec_parity_count = parity_count as u8;
        if entry.fec_shards.len() < parity_count {
            entry.fec_shards.resize_with(parity_count, || None);
        }
        if entry.fec_shards[parity_idx].is_none() {
            entry.fec_shards[parity_idx] = Some(bytes[VIDEO_FEC_HEADER_LEN..].to_vec());
        }
        update_hole_exposure(entry, now, self.peer_sends_fec);
        let Some(joined) = try_fec_recover_entry(entry) else {
            if self.fragments.len() > 32 {
                self.fragments.clear();
                if !self.waiting_key {
                    self.note_reference_chain_loss(now, &mut actions);
                }
            }
            return actions;
        };
        self.fragments.remove(&seq);
        self.repair_requests.remove(&seq);
        self.accept_complete_frame(seq, joined, key, now, &mut actions);
        actions
    }

    fn accept_complete_frame(
        &mut self,
        seq: u32,
        au: Vec<u8>,
        key: bool,
        now: Instant,
        actions: &mut Vec<VideoAction>,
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
                self.note_reference_chain_loss(now, actions);
            }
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
                    highest_part: part,
                    hole_exposed_at: None,
                    fec_parity_count: 0,
                    fec_shards: Vec::new(),
                });
            if entry.parts != parts || entry.key != key || usize::from(part) >= entry.got.len() {
                return actions;
            }
            entry.last_seen = now;
            entry.highest_part = entry.highest_part.max(part);
            if entry.got[usize::from(part)].is_none() {
                entry.got[usize::from(part)] = Some(au);
                entry.count += 1;
            }
            update_hole_exposure(entry, now, self.peer_sends_fec);
            if entry.count < entry.parts {
                if let Some(recovered) = try_fec_recover_entry(entry) {
                    self.fragments.remove(&seq);
                    self.repair_requests.remove(&seq);
                    au = recovered;
                } else {
                    if self.fragments.len() > 32 {
                        self.fragments.clear();
                        if !self.waiting_key {
                            self.note_reference_chain_loss(now, &mut actions);
                        }
                    }
                    return actions;
                }
            } else if let Some(entry) = self.fragments.remove(&seq) {
                let total: usize = entry.got.iter().flatten().map(Vec::len).sum();
                au = Vec::with_capacity(total);
                for piece in entry.got.into_iter().flatten() {
                    au.extend_from_slice(&piece);
                }
            } else {
                return actions;
            }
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

fn try_fec_recover_entry(entry: &mut FragmentedFrame) -> Option<Vec<u8>> {
    let missing_count = usize::from(entry.parts) - usize::from(entry.count);
    if missing_count == 0 || entry.fec_parity_count == 0 {
        return None;
    }
    let parity: Vec<(usize, &[u8])> = entry
        .fec_shards
        .iter()
        .enumerate()
        .filter_map(|(index, shard)| shard.as_deref().map(|bytes| (index, bytes)))
        .collect();
    if parity.len() < missing_count {
        return None;
    }
    let recovered = fec_recover_chunks(
        usize::from(entry.parts),
        usize::from(entry.fec_parity_count),
        &entry.got,
        &parity,
    )?;
    let total = recovered.iter().map(Vec::len).sum();
    let mut joined = Vec::with_capacity(total);
    for piece in recovered {
        joined.extend_from_slice(&piece);
    }
    Some(joined)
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
        let mut recovered = Vec::new();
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
        assert_eq!(
            recovered,
            vec![VideoAction::Decode {
                seq: 42,
                au: expected,
                key: true,
            }]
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
        assert_eq!(
            newer,
            vec![VideoAction::Decode {
                seq: 11,
                au: b"K11".to_vec(),
                key: true,
            }]
        );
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

    #[cfg(test)]
    mod hot_path_benchmarks {
        #![allow(dead_code)]

        use super::*;
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::collections::BTreeMap;
        use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

        const UDP_VIDEO_CHUNK: usize = 1160;
        const FRAME_COUNT: usize = 300;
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
            serde_json::json!({
                "mean": mean,
                "p50": percentile(&mut sorted, 0.50),
                "p95": percentile(&mut sorted, 0.95),
                "p99": percentile(&mut sorted, 0.99),
            })
        }

        fn rng_next(state: &mut u64) -> u64 {
            *state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *state >> 32
        }

        fn frame_size(profile: &str, frame: usize) -> usize {
            let key = frame % 120 == 0;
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
            if parts < 2 || parts > 239 {
                return 0;
            }
            if key {
                return (parts * 15).div_ceil(100).clamp(2, 16);
            }
            let percent = (loss_rate * 250.0).ceil().clamp(10.0, 25.0) as usize;
            (parts * percent).div_ceil(100).clamp(1, 12)
        }

        fn build_scenario(profile: &str, loss_rate: f64) -> Vec<BenchFrame> {
            let bitrate = if profile == "1080p60" {
                15_000_000.0
            } else {
                35_000_000.0
            };
            let wire_rate = bitrate * 1.5;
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
                let _serialization_us = (size as f64 * 8.0 / wire_rate * 1_000_000.0) as u64;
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
                let mut offset = 0u64;
                for (part, packet) in frame.packets.iter().enumerate() {
                    if !frame.lost_initially[part] {
                        let jitter = (rng_next(&mut jitter_rng) % 2_000) as u64;
                        let at = frame.capture_us + ONE_WAY_US + offset + jitter;
                        events.insert(
                            (at, event_id),
                            BenchEvent::Data {
                                frame: index,
                                part,
                                repair: false,
                            },
                        );
                        event_id += 1;
                    }
                    offset += (packet.len() as f64 * 8.0 / wire_rate * 1_000_000.0) as u64;
                }
                for (part, packet) in frame.parity_packets.iter().enumerate() {
                    if !frame.parity_lost_initially[part] {
                        let jitter = (rng_next(&mut jitter_rng) % 2_000) as u64;
                        let at = frame.capture_us + ONE_WAY_US + offset + jitter;
                        events.insert((at, event_id), BenchEvent::Parity { frame: index, part });
                        event_id += 1;
                    }
                    offset += (packet.len() as f64 * 8.0 / wire_rate * 1_000_000.0) as u64;
                }
            }
            let end_us = frames.last().map_or(0, |frame| frame.capture_us) + 2_000_000;
            for at in (0..end_us).step_by(5_000) {
                events.insert((at, event_id), BenchEvent::Poll);
                event_id += 1;
            }

            let base = Instant::now();
            let mut rx = VideoReassembler::new(true);
            let mut metrics = BenchMetrics::default();
            let mut completed_at: Vec<Option<u64>> = vec![None; frames.len()];
            let mut repair_rng = 77u64;
            while let Some(((at, _), event)) = events.pop_first() {
                let now = base + Duration::from_micros(at);
                let actions = match event {
                    BenchEvent::Poll => {
                        let started = Instant::now();
                        let before = AllocSnapshot::now();
                        let actions = rx.poll(now);
                        metrics
                            .receive_cpu_ns
                            .push(started.elapsed().as_nanos() as u64);
                        let delta = AllocSnapshot::now().delta(before);
                        metrics.receive_allocs.push(delta.count);
                        metrics.receive_alloc_bytes.push(delta.bytes);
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
                        metrics
                            .receive_cpu_ns
                            .push(started.elapsed().as_nanos() as u64);
                        let delta = AllocSnapshot::now().delta(before);
                        metrics.receive_allocs.push(delta.count);
                        metrics.receive_alloc_bytes.push(delta.bytes);
                        actions
                    }
                    BenchEvent::Parity { frame, part } => {
                        let packet = &frames[frame].parity_packets[part];
                        let started = Instant::now();
                        let before = AllocSnapshot::now();
                        let actions = rx.receive_fec(packet, now);
                        metrics
                            .receive_cpu_ns
                            .push(started.elapsed().as_nanos() as u64);
                        let delta = AllocSnapshot::now().delta(before);
                        metrics.receive_allocs.push(delta.count);
                        metrics.receive_alloc_bytes.push(delta.bytes);
                        actions
                    }
                };
                for action in actions {
                    match action {
                        VideoAction::Decode { seq, .. } => {
                            let index = (seq - 1) as usize;
                            if index < frames.len() && completed_at[index].is_none() {
                                completed_at[index] = Some(at);
                                metrics.completed += 1;
                            }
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
                                        (at + REPAIR_TURNAROUND_US, event_id),
                                        BenchEvent::Data {
                                            frame: index,
                                            part,
                                            repair: true,
                                        },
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
                .zip(&completed_at)
                .filter_map(|(frame, complete)| {
                    complete.map(|done| (done - frame.capture_us) as f64 / 1000.0)
                })
                .collect();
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
                "completed_frames": metrics.completed,
                "completion_percent": metrics.completed as f64 * 100.0 / FRAME_COUNT as f64,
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
                    out.push((i.wrapping_mul(37) ^ seed.wrapping_mul(113) ^ slice) as u8);
                }
            }
            out
        }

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

        #[test]
        #[ignore = "opt-in benchmark: cargo test hot_path_benchmark -- --ignored --nocapture --test-threads=1"]
        fn hot_path_benchmark_suite() {
            let mut scenarios = Vec::new();
            for profile in ["1080p60", "4k60"] {
                for loss in [0.02, 0.05, 0.08] {
                    scenarios.push(run_reassembly_scenario(profile, loss));
                }
                scenarios.push(run_conversion_benchmark(profile));
            }
            let json = serde_json::json!({
                "benchmark": "desktop-video-hot-path",
                "model": "high-motion bursty keyframes and deltas, 20ms repair turnaround, 10ms one-way, <=2ms jitter",
                "scenarios": scenarios,
            });
            let text = serde_json::to_string_pretty(&json).unwrap();
            println!("{text}");
            std::fs::create_dir_all("target").unwrap();
            std::fs::write(
                "target/desktop-video-hot-path-benchmark.json",
                format!("{text}\n"),
            )
            .unwrap();
        }
    }
}
