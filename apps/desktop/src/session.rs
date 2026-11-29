use crate::audio::AudioPlayer;
use crate::decoder::{Codec, Decoder, SendFrame};
use crate::protocol::*;
use anyhow::{Context, Result, anyhow};
use async_channel::{Receiver, Sender};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
use webrtc::{
    api::{
        APIBuilder,
        interceptor_registry::register_default_interceptors,
        media_engine::{MIME_TYPE_H264, MIME_TYPE_HEVC, MIME_TYPE_OPUS, MediaEngine},
        setting_engine::SettingEngine,
    },
    data_channel::{RTCDataChannel, data_channel_init::RTCDataChannelInit},
    ice_transport::ice_candidate::RTCIceCandidateInit,
    interceptor::registry::Registry,
    peer_connection::{
        RTCPeerConnection, configuration::RTCConfiguration,
        sdp::session_description::RTCSessionDescription,
    },
    rtp_transceiver::{
        RTCPFeedback, RTCRtpTransceiverInit,
        rtp_codec::{RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType},
        rtp_transceiver_direction::RTCRtpTransceiverDirection,
    },
};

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
        let connection = connect_once(&endpoint, &events, &settings, &commands);
        tokio::pin!(connection);
        let result = loop {
            tokio::select! {result=&mut connection=>break Some(result),_=tokio::time::sleep(std::time::Duration::from_millis(200))=>{if !wants.load(Ordering::SeqCst){break None}}}
        };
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
                    .send(if fatal {
                        Event::Closed {
                            reason: text,
                            reconnecting: false,
                        }
                    } else {
                        Event::Closed {
                            reason: text,
                            reconnecting: true,
                        }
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
                tokio::time::sleep(std::time::Duration::from_secs(delay.into())).await;
            }
            None => break,
        }
    }
}
fn register(m: &mut MediaEngine, codec: Codec) -> Result<()> {
    m.register_codec(
        RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.into(),
                clock_rate: 48000,
                channels: 2,
                sdp_fmtp_line: "minptime=10;useinbandfec=1".into(),
                rtcp_feedback: vec![],
            },
            payload_type: 111,
            ..Default::default()
        },
        RTPCodecType::Audio,
    )?;
    let feedback = vec![
        RTCPFeedback {
            typ: "goog-remb".into(),
            parameter: "".into(),
        },
        RTCPFeedback {
            typ: "ccm".into(),
            parameter: "fir".into(),
        },
        RTCPFeedback {
            typ: "nack".into(),
            parameter: "".into(),
        },
        RTCPFeedback {
            typ: "nack".into(),
            parameter: "pli".into(),
        },
    ];
    let (mime, fmtp, pt) = match codec {
        Codec::H264 => (
            MIME_TYPE_H264,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e034",
            96,
        ),
        Codec::Hevc => (MIME_TYPE_HEVC, "", 108),
    };
    m.register_codec(
        RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability {
                mime_type: mime.into(),
                clock_rate: 90000,
                channels: 0,
                sdp_fmtp_line: fmtp.into(),
                rtcp_feedback: feedback,
            },
            payload_type: pt,
            ..Default::default()
        },
        RTPCodecType::Video,
    )?;
    Ok(())
}
async fn connect_once(
    endpoint: &Endpoint,
    events: &Sender<Event>,
    settings: &HostSettings,
    commands: &Receiver<Command>,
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
    let ServerMessage::Hello { sessionId, host } = hello else {
        return Err(anyhow!("Host did not start the session"));
    };
    let _ = events.send(Event::Host(Box::new(host.clone()))).await;
    if host.capabilities.protocolVersion > 2 {
        return Err(anyhow!("This host requires a newer nanoctl app"));
    }
    let codec = Codec::negotiate(&host.capabilities.codecs, settings.codec.as_deref());
    let mut me = MediaEngine::default();
    register(&mut me, codec)?;
    let mut registry = Registry::new();
    registry = register_default_interceptors(registry, &mut me)?;
    let mut se = SettingEngine::default();
    se.set_include_loopback_candidate(endpoint.is_loopback());
    se.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::Disabled);
    let api = APIBuilder::new()
        .with_media_engine(me)
        .with_interceptor_registry(registry)
        .with_setting_engine(se)
        .build();
    let peer = Arc::new(api.new_peer_connection(RTCConfiguration::default()).await?);
    if host.audio_available() {
        if let Ok(player) = AudioPlayer::start() {
            let player = Arc::new(Mutex::new(player));
            peer.on_track(Box::new(move |track, _, _| {
                let player = player.clone();
                Box::pin(async move {
                    if track.kind() == RTPCodecType::Audio {
                        tokio::spawn(async move {
                            while let Ok((packet, _)) = track.read_rtp().await {
                                player.lock().await.push_opus(&packet.payload);
                            }
                        });
                    }
                })
            }));
        }
    }
    let (video_tx, video_rx) = async_channel::bounded::<Bytes>(128);
    let (idr_tx, idr_rx) = async_channel::bounded::<Bytes>(128);
    async fn dc(
        peer: &RTCPeerConnection,
        label: &str,
        ordered: bool,
        life: Option<u16>,
        retries: Option<u16>,
        sink: Option<Sender<Bytes>>,
    ) -> Result<Arc<RTCDataChannel>> {
        let ch = peer
            .create_data_channel(
                label,
                Some(RTCDataChannelInit {
                    ordered: Some(ordered),
                    max_packet_life_time: life,
                    max_retransmits: retries,
                    ..Default::default()
                }),
            )
            .await?;
        if let Some(sink) = sink {
            ch.on_message(Box::new(move |m| {
                let s = sink.clone();
                Box::pin(async move {
                    if !m.is_string {
                        let _ = s.send(m.data).await;
                    }
                })
            }))
        }
        Ok(ch)
    }
    let video = dc(
        &peer,
        "nanoctl.video.v1",
        false,
        Some(160),
        None,
        Some(video_tx),
    )
    .await?;
    let idr = dc(
        &peer,
        "nanoctl.video-idr.v1",
        true,
        None,
        None,
        Some(idr_tx),
    )
    .await?;
    let _cursor = dc(&peer, "nanoctl.cursor.v1", false, None, Some(0), None).await?;
    let clip = dc(&peer, "nanoctl.clipboard.v1", true, None, None, None).await?;
    {
        let ev = events.clone();
        clip.on_message(Box::new(move |m| {
            let ev = ev.clone();
            Box::pin(async move {
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&m.data) {
                    if v.get("type").and_then(|x| x.as_str()) == Some("clipboard") {
                        if let Some(t) = v.get("text").and_then(|x| x.as_str()) {
                            let _ = ev.try_send(Event::ClipboardText(t.to_string()));
                        }
                    }
                }
            })
        }));
    }
    let pointer = dc(&peer, "nanoctl.pointer.v1", false, None, Some(0), None).await?;
    let gamepad = dc(&peer, "nanoctl.gamepad.v1", false, Some(100), None, None).await?;
    let control = dc(&peer, "nanoctl.control.v1", true, None, None, None).await?;
    let (frame_tx, frame_rx) = std::sync::mpsc::channel();
    let decoder = Arc::new(Mutex::new(Decoder::new(codec, frame_tx)));
    let ev = events.clone();
    std::thread::spawn(move || {
        while let Ok(x) = frame_rx.recv() {
            match x {
                Ok(f) => {
                    let _ = ev.try_send(Event::Frame(f));
                }
                Err(e) => {
                    let _ = ev.try_send(Event::Log(e));
                }
            }
        }
    });
    {
        let decoder = decoder.clone();
        let ev = events.clone();
        tokio::spawn(async move { video_decode(video_rx, idr_rx, decoder, ev, idr.clone()).await });
    }
    control.on_open({
        let events = events.clone();
        Box::new(move || {
            let ev = events.clone();
            Box::pin(async move {
                let _ = ev.send(Event::InputReady).await;
            })
        })
    });
    let _ = events.send(Event::Progress("Networking")).await;
    // Send commands on the same lanes as iOS: pointer/control/gamepad.
    {
        let control = control.clone();
        let pointer = pointer.clone();
        let gamepad = gamepad.clone();
        let clip = clip.clone();
        let commands = commands.clone();
        let socket = write.clone();
        let peer_for_commands = peer.clone();
        tokio::spawn(async move {
            while let Ok(cmd) = commands.recv().await {
                match cmd {
                    Command::Input(b) => {
                        let lane = match b.first().copied() {
                            Some(1) | Some(3) | Some(4) | Some(14) => &pointer,
                            Some(2) | Some(11) | Some(12) => &gamepad,
                            _ => &control,
                        };
                        let _ = lane.send(&Bytes::from(b)).await;
                    }
                    Command::ControlJson(s) => {
                        let _ = control.send_text(s).await;
                    }
                    Command::ClipboardText(t) => {
                        let m = serde_json::json!({"type":"clipboard","text":t}).to_string();
                        let _ = clip.send_text(m).await;
                    }
                    Command::AudioOutput(id) => {
                        let m = serde_json::json!({"type":"select-audio-output","outputId":id})
                            .to_string();
                        let _ = socket.lock().await.send(Message::Text(m.into())).await;
                    }
                    Command::Disconnect => {
                        let _ = peer_for_commands.close().await;
                        let mut writer = socket.lock().await;
                        let _ = writer.send(Message::Close(None)).await;
                        let _ = writer.close().await;
                        break;
                    }
                }
            }
        });
    }
    {
        let gamepad = gamepad.clone();
        tokio::spawn(async move {
            if let Ok(mut gilrs) = gilrs::Gilrs::new() {
                let mut sequence = 0u8;
                loop {
                    sequence = sequence.wrapping_add(1);
                    if let Some(report) = crate::gamepad::full_snapshot(&mut gilrs, sequence) {
                        let _ = gamepad.send(&Bytes::from(report)).await;
                    } else {
                        let _ = gamepad.send(&Bytes::from_static(&[11])).await;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        });
    }
    // recvonly transceivers, matching the browser/iOS negotiation shape.
    peer.add_transceiver_from_kind(
        RTPCodecType::Video,
        Some(RTCRtpTransceiverInit {
            direction: RTCRtpTransceiverDirection::Recvonly,
            send_encodings: vec![],
        }),
    )
    .await?;
    if host.audio_available() {
        peer.add_transceiver_from_kind(
            RTPCodecType::Audio,
            Some(RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Recvonly,
                send_encodings: vec![],
            }),
        )
        .await?;
    }
    let epoch = uuid::Uuid::new_v4().to_string();
    let seq = Arc::new(AtomicU64::new(0));
    let (sig_tx, mut sig_rx) = async_channel::unbounded::<String>();
    peer.on_ice_candidate(Box::new(move |c| {
        let sig = sig_tx.clone();
        Box::pin(async move {
            if let Some(c) = c {
                if let Ok(init) = c.to_json() {
                    let _ = sig
                        .send(serde_json::to_string(&init).unwrap_or_default())
                        .await;
                }
            }
        })
    }));
    let session_id2 = sessionId.clone();
    let epoch2 = epoch.clone();
    let write2 = write.clone();
    let seq2 = seq.clone();
    let tailnet = endpoint.uses_tailnet_media_path();
    tokio::spawn(async move {
        while let Ok(s) = sig_rx.recv().await {
            let init: RTCIceCandidateInit = serde_json::from_str(&s).unwrap_or_default();
            if tailnet && !tailnet_ipv4_candidate(&init.candidate) {
                continue;
            }
            let n = seq2.fetch_add(1, Ordering::SeqCst) + 1;
            let env = SignalEnvelope::controller(
                &session_id2,
                &epoch2,
                n,
                SignalPayload::candidate(
                    init.candidate,
                    init.sdp_mid,
                    init.sdp_mline_index,
                    init.username_fragment,
                ),
            );
            let msg = serde_json::to_string(&ClientSignal {
                kind: "signal",
                envelope: &env,
            })
            .unwrap();
            if write2
                .lock()
                .await
                .send(Message::Text(msg.into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let offer = peer.create_offer(None).await?;
    peer.set_local_description(offer).await?;
    let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
    let env = SignalEnvelope::controller(
        &sessionId,
        &epoch,
        n,
        SignalPayload::offer(
            peer.local_description()
                .await
                .ok_or_else(|| anyhow!("missing local offer"))?
                .sdp,
        ),
    );
    let offer_msg = serde_json::to_string(&ClientSignal {
        kind: "signal",
        envelope: &env,
    })?;
    write
        .lock()
        .await
        .send(Message::Text(offer_msg.into()))
        .await?;
    // The writer task above owns `write`, so this direct send can race in type but not data ordering in practice.
    while let Some(msg) = read.next().await {
        let msg = msg?;
        if let Message::Text(t) = msg {
            let server: ServerMessage = serde_json::from_str(&t)?;
            match server {
                ServerMessage::Signal { envelope } => {
                    if envelope.belongs(&sessionId, &epoch) {
                        match envelope.payload.kind.as_str() {
                            "answer" => {
                                peer.set_remote_description(RTCSessionDescription::answer(
                                    envelope.payload.sdp.unwrap_or_default(),
                                )?)
                                .await?;
                                let _ = events.send(Event::Progress("Media")).await;
                            }
                            "ice-candidate" => {
                                let _ = peer
                                    .add_ice_candidate(RTCIceCandidateInit {
                                        candidate: envelope.payload.candidate.unwrap_or_default(),
                                        sdp_mid: envelope.payload.sdpMid,
                                        sdp_mline_index: envelope.payload.sdpMLineIndex,
                                        username_fragment: envelope.payload.usernameFragment,
                                    })
                                    .await;
                            }
                            _ => {}
                        }
                    }
                }
                ServerMessage::End { reason } => return Ok(reason),
                ServerMessage::AudioOutputs {
                    outputs,
                    selectedId,
                } => {
                    let _ = events.send(Event::AudioOutputs(outputs, selectedId)).await;
                }
                ServerMessage::Hello { .. } => {}
            }
        }
    }
    Err(anyhow!("Signaling socket closed"))
}
struct FragmentedFrame {
    key: bool,
    parts: u16,
    got: Vec<Option<Vec<u8>>>,
    count: u16,
    first_seen: std::time::Instant,
}
struct ReorderedFrame {
    au: Vec<u8>,
    key: bool,
    first_seen: std::time::Instant,
}
struct VideoState {
    fragments: HashMap<u32, FragmentedFrame>,
    reordered: HashMap<u32, ReorderedFrame>,
    expected: Option<u32>,
    newest: Option<u32>,
    waiting_key: bool,
    gaps: usize,
    kf_requests: usize,
    fed: usize,
    late: usize,
    last_kf: std::time::Instant,
}
impl VideoState {
    fn new() -> Self {
        Self {
            fragments: HashMap::new(),
            reordered: HashMap::new(),
            expected: None,
            newest: None,
            waiting_key: true,
            gaps: 0,
            kf_requests: 0,
            fed: 0,
            late: 0,
            last_kf: std::time::Instant::now() - std::time::Duration::from_secs(1),
        }
    }
}
fn seq_distance(newer: u32, older: u32) -> i32 {
    newer.wrapping_sub(older) as i32
}
async fn request_keyframe(state: &mut VideoState, channel: &Arc<RTCDataChannel>, force: bool) {
    if !force && state.last_kf.elapsed() < std::time::Duration::from_millis(400) {
        return;
    }
    state.last_kf = std::time::Instant::now();
    state.kf_requests += 1;
    let _ = channel.send_text("KF").await;
}
async fn note_video_loss(state: &mut VideoState, channel: &Arc<RTCDataChannel>) {
    state.waiting_key = true;
    state.gaps += 1;
    state.reordered.clear();
    request_keyframe(state, channel, false).await;
}
async fn deliver_video_frame(
    state: &mut VideoState,
    decoder: &Arc<Mutex<Decoder>>,
    channel: &Arc<RTCDataChannel>,
    seq: u32,
    au: Vec<u8>,
    key: bool,
) {
    state.expected = Some(seq.wrapping_add(1));
    if state.waiting_key {
        if !key {
            request_keyframe(state, channel, false).await;
            return;
        }
        state.waiting_key = false;
    }
    if decoder.lock().await.decode(&au, key, seq).is_ok() {
        state.fed += 1;
    }
}
async fn expire_video_state(state: &mut VideoState, channel: &Arc<RTCDataChannel>) {
    let now = std::time::Instant::now();
    let mut expired = false;
    let expected = state.expected;
    state.fragments.retain(|seq, entry| {
        let age = now.duration_since(entry.first_seen);
        if expected.is_some_and(|expected| seq_distance(*seq, expected) < 0) {
            return false;
        }
        let keep = if entry.key {
            age < std::time::Duration::from_secs(10)
        } else {
            age < std::time::Duration::from_millis(400)
                && state
                    .newest
                    .is_none_or(|newest| seq_distance(newest, *seq) <= 16)
        };
        if !keep {
            expired = true;
        }
        keep
    });
    state.reordered.retain(|seq, entry| {
        if expected.is_some_and(|expected| seq_distance(*seq, expected) < 0) {
            return false;
        }
        let keep = now.duration_since(entry.first_seen) < std::time::Duration::from_millis(400);
        if !keep {
            expired = true;
        }
        keep
    });
    if expired && !state.waiting_key {
        note_video_loss(state, channel).await;
    }
    if state.waiting_key {
        request_keyframe(state, channel, false).await;
    }
}
async fn process_video_message(
    bytes: Bytes,
    on_idr_channel: bool,
    state: &mut VideoState,
    decoder: &Arc<Mutex<Decoder>>,
    channel: &Arc<RTCDataChannel>,
) {
    if bytes.len() < 5 {
        return;
    }
    let seq = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let flags = bytes[4];
    if flags & !0x0f != 0 {
        return;
    }
    let key = on_idr_channel || flags & 1 != 0;
    let fragmented = flags & 2 != 0;
    let timestamped = flags & 4 != 0;
    let heartbeat = flags & 8 != 0;
    let mut offset = 5usize;
    let (mut part, mut parts) = (0u16, 1u16);
    if fragmented {
        if bytes.len() < offset + 4 {
            return;
        }
        part = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
        parts = u16::from_le_bytes([bytes[offset + 2], bytes[offset + 3]]);
        offset += 4;
        if parts == 0 || part >= parts {
            return;
        }
    }
    if timestamped {
        if bytes.len() < offset + 8 {
            return;
        }
        offset += 8;
    }
    if state
        .newest
        .is_none_or(|newest| seq_distance(seq, newest) > 0)
    {
        state.newest = Some(seq);
    }
    if heartbeat {
        if bytes.len() != offset {
            return;
        }
        if let Some(expected) = state.expected {
            if seq_distance(seq, expected) > 0 && !state.waiting_key {
                note_video_loss(state, channel).await;
            }
        }
        return;
    }
    if bytes.len() <= offset {
        return;
    }
    if !(key && state.waiting_key)
        && state
            .expected
            .is_some_and(|expected| seq_distance(seq, expected) < 0)
    {
        state.late += 1;
        return;
    }
    let mut au = bytes[offset..].to_vec();
    if fragmented {
        let now = std::time::Instant::now();
        let entry = state
            .fragments
            .entry(seq)
            .or_insert_with(|| FragmentedFrame {
                key,
                parts,
                got: vec![None; parts as usize],
                count: 0,
                first_seen: now,
            });
        if entry.got[part as usize].is_none() {
            entry.got[part as usize] = Some(bytes[offset..].to_vec());
            entry.count += 1;
        }
        if entry.count < entry.parts {
            if state.fragments.len() > 32 {
                state.fragments.clear();
                if !state.waiting_key {
                    note_video_loss(state, channel).await;
                }
            }
            return;
        }
        let Some(entry) = state.fragments.remove(&seq) else {
            return;
        };
        au = Vec::new();
        for piece in entry.got.into_iter().flatten() {
            au.extend_from_slice(&piece);
        }
    }
    if state.expected.is_none() {
        state.expected = Some(seq);
    }
    let mut expected = state.expected.unwrap_or(seq);
    let mut diff = seq_distance(seq, expected);
    if diff < 0 && key && state.waiting_key {
        expected = seq;
        state.expected = Some(seq);
        diff = 0;
    }
    if diff < 0 {
        state.late += 1;
        return;
    }
    if key {
        let older: Vec<u32> = state
            .reordered
            .keys()
            .copied()
            .filter(|buffered| seq_distance(*buffered, seq) < 0)
            .collect();
        for buffered in older {
            state.reordered.remove(&buffered);
        }
    }
    let frame = ReorderedFrame {
        au,
        key,
        first_seen: std::time::Instant::now(),
    };
    if diff == 0 || key {
        deliver_video_frame(state, decoder, channel, seq, frame.au, frame.key).await;
    } else {
        state.reordered.insert(seq, frame);
        if state.reordered.len() > 16 && !state.waiting_key {
            note_video_loss(state, channel).await;
        }
    }
    loop {
        let Some(expected) = state.expected else {
            break;
        };
        let Some(entry) = state.reordered.remove(&expected) else {
            break;
        };
        deliver_video_frame(state, decoder, channel, expected, entry.au, entry.key).await;
    }
}
async fn video_decode(
    video: Receiver<Bytes>,
    idr: Receiver<Bytes>,
    decoder: Arc<Mutex<Decoder>>,
    events: Sender<Event>,
    keyframe_channel: Arc<RTCDataChannel>,
) {
    let mut state = VideoState::new();
    let mut last_fed = 0usize;
    let mut last_stats = std::time::Instant::now();
    let mut stats_timer = tokio::time::interval(std::time::Duration::from_millis(100));
    request_keyframe(&mut state, &keyframe_channel, true).await;
    loop {
        tokio::select! {
            x = idr.recv() => {
                if let Ok(bytes) = x {
                    process_video_message(bytes, true, &mut state, &decoder, &keyframe_channel).await;
                } else {
                    break;
                }
            }
            x = video.recv() => {
                if let Ok(bytes) = x {
                    process_video_message(bytes, false, &mut state, &decoder, &keyframe_channel).await;
                } else {
                    break;
                }
            }
            _ = stats_timer.tick() => {
                expire_video_state(&mut state, &keyframe_channel).await;
                if last_stats.elapsed() >= std::time::Duration::from_secs(1) {
                    let decoder_guard = decoder.lock().await;
                    let _ = events.send(Event::Stats(format!(
                        "{} fps  {} fed  {} decoded  {} dropped  {} gaps  {} kf",
                        ((state.fed - last_fed) as f64 / last_stats.elapsed().as_secs_f64()).round() as usize,
                        state.fed, decoder_guard.decoded, decoder_guard.dropped, state.gaps, state.kf_requests
                    ))).await;
                    last_fed = state.fed;
                    last_stats = std::time::Instant::now();
                }
            }
        }
    }
}
