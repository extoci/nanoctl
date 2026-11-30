#![cfg_attr(not(feature = "media"), allow(dead_code))]
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use tokio::net::UdpSocket;
use tokio::sync::{RwLock, watch};

#[cfg(feature = "rtc")]
use crate::codec::VideoCodec;
#[cfg(feature = "media")]
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
#[cfg(feature = "media")]
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
#[cfg(feature = "media")]
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

/// Wire protocol version encoded in the top 2 bits of byte 0.
pub const UDP_PROTO_VERSION: u8 = 1;
/// Fixed header size: `[u8 version_and_kind][u8 flags][u64 session_token LE]`.
pub const UDP_HEADER_LEN: usize = 10;
/// Maximum video chunk payload inside a UDP `Video` packet so the complete
/// datagram (`10B UDP header + <=17B DCVideo header + 1160B payload = 1187B`)
/// stays below Tailscale's 1280-byte WireGuard MTU with zero IP fragmentation.
pub const UDP_VIDEO_CHUNK: usize = 1160;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketKind {
    Hello = 0x01,
    HelloAck = 0x02,
    Ping = 0x03,
    Pong = 0x04,
    Video = 0x10,
    Audio = 0x11,
    Input = 0x20,
    KeyframeReq = 0x21,
    LinkStats = 0x22,
    GamepadFeedback = 0x23,
}

impl PacketKind {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0x01 => Some(Self::Hello),
            0x02 => Some(Self::HelloAck),
            0x03 => Some(Self::Ping),
            0x04 => Some(Self::Pong),
            0x10 => Some(Self::Video),
            0x11 => Some(Self::Audio),
            0x20 => Some(Self::Input),
            0x21 => Some(Self::KeyframeReq),
            0x22 => Some(Self::LinkStats),
            0x23 => Some(Self::GamepadFeedback),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketHeader {
    pub kind: PacketKind,
    pub flags: u8,
    pub token: u64,
}

pub fn encode_packet(kind: PacketKind, flags: u8, token: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(UDP_HEADER_LEN + payload.len());
    out.push((UDP_PROTO_VERSION << 6) | (kind as u8 & 0x3F));
    out.push(flags);
    out.extend_from_slice(&token.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn decode_packet(bytes: &[u8]) -> Option<(PacketHeader, &[u8])> {
    if bytes.len() < UDP_HEADER_LEN {
        return None;
    }
    let version = bytes[0] >> 6;
    if version != UDP_PROTO_VERSION {
        return None;
    }
    let kind = PacketKind::from_u8(bytes[0] & 0x3F)?;
    let flags = bytes[1];
    let token = u64::from_le_bytes(bytes[2..10].try_into().ok()?);
    Some((PacketHeader { kind, flags, token }, &bytes[UDP_HEADER_LEN..]))
}

pub fn encode_audio_payload(seq: u32, timestamp: u32, opus: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + opus.len());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&timestamp.to_le_bytes());
    out.extend_from_slice(opus);
    out
}

pub fn parse_link_stats(payload: &[u8]) -> Option<(u32, u32, u16)> {
    if payload.len() < 10 {
        return None;
    }
    let received = u32::from_le_bytes(payload[0..4].try_into().ok()?);
    let lost = u32::from_le_bytes(payload[4..8].try_into().ok()?);
    let rtt_ms = u16::from_le_bytes(payload[8..10].try_into().ok()?);
    Some((received, lost, rtt_ms))
}

/// Shared UDP media sink used by `media.rs` (video) and `audio.rs` (Opus audio).
pub struct UdpVideoSink {
    socket: Arc<UdpSocket>,
    peer_addr: Arc<RwLock<Option<SocketAddr>>>,
    token: u64,
    connected: AtomicBool,
}

impl UdpVideoSink {
    pub fn new(socket: Arc<UdpSocket>, peer_addr: Arc<RwLock<Option<SocketAddr>>>, token: u64) -> Self {
        Self {
            socket,
            peer_addr,
            token,
            connected: AtomicBool::new(false),
        }
    }

    pub fn mark_connected(&self) {
        self.connected.store(true, Ordering::Release);
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub async fn send_video(&self, dc_video_msg: &Bytes, is_keyframe: bool) -> std::io::Result<bool> {
        let Some(peer) = *self.peer_addr.read().await else {
            return Ok(false);
        };
        let flags = u8::from(is_keyframe);
        let datagram = encode_packet(PacketKind::Video, flags, self.token, dc_video_msg);
        self.socket.send_to(&datagram, peer).await?;
        Ok(true)
    }

    pub async fn send_audio(&self, seq: u32, timestamp: u32, opus: &[u8]) -> std::io::Result<bool> {
        let Some(peer) = *self.peer_addr.read().await else {
            return Ok(false);
        };
        let payload = encode_audio_payload(seq, timestamp, opus);
        let datagram = encode_packet(PacketKind::Audio, 0, self.token, &payload);
        self.socket.send_to(&datagram, peer).await?;
        Ok(true)
    }

    pub async fn send_gamepad_feedback(&self, feedback: &[u8]) -> std::io::Result<bool> {
        let Some(peer) = *self.peer_addr.read().await else {
            return Ok(false);
        };
        let datagram = encode_packet(PacketKind::GamepadFeedback, 0, self.token, feedback);
        self.socket.send_to(&datagram, peer).await?;
        Ok(true)
    }
}

/// Bind a UDP socket on the Tailscale IPv4 address (or loopback in dev mode).
pub async fn bind_udp_socket(bind_ip: IpAddr) -> Result<UdpSocket> {
    let addr = SocketAddr::new(bind_ip, 0);
    UdpSocket::bind(addr)
        .await
        .with_context(|| format!("cannot bind UDP socket on {addr}"))
}

pub fn select_bind_ip(tailnet_ips: &[IpAddr], loopback: bool) -> IpAddr {
    if loopback {
        return IpAddr::V4(Ipv4Addr::LOCALHOST);
    }
    tailnet_ips
        .iter()
        .copied()
        .find(|ip| ip.is_ipv4() && crate::tailnet::is_tailnet_ip(*ip))
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

#[cfg(feature = "rtc")]
pub fn negotiate_codec(requested: &[String]) -> VideoCodec {
    let host_codecs = crate::codec::host_codecs();
    let mut parsed: Vec<VideoCodec> = requested
        .iter()
        .filter_map(|name| match name.to_ascii_lowercase().as_str() {
            "hevc" | "h265" => Some(VideoCodec::Hevc),
            "h264" => Some(VideoCodec::H264),
            "av1" => Some(VideoCodec::Av1),
            _ => None,
        })
        .collect();
    if parsed.is_empty() {
        parsed = vec![VideoCodec::Hevc, VideoCodec::H264];
    }
    // Honor host preference first if mutually supported, otherwise pick first
    // client-preferred codec supported by the host.
    let pref = crate::codec::host_preference();
    let preferred_first = match pref {
        crate::config::CodecPreference::Hevc => Some(VideoCodec::Hevc),
        crate::config::CodecPreference::Av1 => Some(VideoCodec::Av1),
        crate::config::CodecPreference::H264 => Some(VideoCodec::H264),
        crate::config::CodecPreference::Auto | crate::config::CodecPreference::Vp9 => None,
    };
    if let Some(p) = preferred_first
        && parsed.contains(&p)
        && host_codecs.contains(&p)
    {
        return p;
    }
    for codec in &parsed {
        if host_codecs.contains(codec) {
            return *codec;
        }
    }
    host_codecs.first().copied().unwrap_or(VideoCodec::H264)
}

#[cfg(feature = "rtc")]
pub struct UdpHostSession {
    port: u16,
    token: u64,
    codec: VideoCodec,
    audio_available: bool,
    last_activity_ms: Arc<AtomicU64>,
    started_at: Instant,
    shutdown: watch::Sender<bool>,
    #[cfg(feature = "media")]
    video_track: Arc<TrackLocalStaticSample>,
    #[cfg(feature = "media")]
    video_data_channel: Arc<crate::rtc::DataChannelVideo>,
    #[cfg(feature = "media")]
    keyframe_requests: watch::Sender<u64>,
    link_feedback: watch::Sender<Option<crate::adaptive::LinkSample>>,
    video_network: watch::Sender<Option<crate::adaptive::VideoNetworkSample>>,
    #[cfg(feature = "media")]
    viewer_limits: watch::Sender<crate::adaptive::ViewerLimits>,
    #[cfg(feature = "media")]
    display_selection: watch::Sender<String>,
    #[cfg(feature = "media")]
    display_selection_feedback: watch::Sender<String>,
    #[cfg(feature = "media")]
    connection_state: watch::Sender<RTCPeerConnectionState>,
    #[cfg(feature = "media")]
    audio_enabled: watch::Sender<bool>,
    #[cfg(feature = "media")]
    input: Option<Arc<std::sync::Mutex<crate::input::InputController>>>,
    allow_remote_input: bool,
    allow_clipboard: bool,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

#[cfg(feature = "rtc")]
impl UdpHostSession {
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        bind_ip: IpAddr,
        requested_codecs: &[String],
        client_wants_audio: bool,
        allow_remote_input: bool,
        allow_clipboard: bool,
        audio_output: Option<watch::Receiver<Option<String>>>,
    ) -> Result<Self> {
        let socket = Arc::new(bind_udp_socket(bind_ip).await?);
        let port = socket.local_addr()?.port();
        let token: u64 = uuid::Uuid::new_v4().as_u128() as u64;
        let codec = negotiate_codec(requested_codecs);
        let peer_addr: Arc<RwLock<Option<SocketAddr>>> = Arc::new(RwLock::new(None));
        let udp_sink = Arc::new(UdpVideoSink::new(socket.clone(), peer_addr.clone(), token));
        let (shutdown, shutdown_rx) = watch::channel(false);
        let started_at = Instant::now();
        let last_activity_ms = Arc::new(AtomicU64::new(0));

        let (link_feedback, _) = watch::channel(None);
        let (video_network, _) = watch::channel(None);

        #[cfg(feature = "media")]
        let (keyframe_requests, _) = watch::channel(0_u64);
        #[cfg(feature = "media")]
        let (viewer_limits, _) = watch::channel(crate::adaptive::ViewerLimits::default());
        #[cfg(feature = "media")]
        let (display_selection, _) = watch::channel(String::new());
        #[cfg(feature = "media")]
        let (display_selection_feedback, _) = watch::channel(String::new());
        #[cfg(feature = "media")]
        let (connection_state, _) = watch::channel(RTCPeerConnectionState::Connecting);
        #[cfg(feature = "media")]
        let (audio_enabled, _) = watch::channel(client_wants_audio);

        #[cfg(feature = "media")]
        let video_track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: match codec {
                    VideoCodec::H264 => webrtc::api::media_engine::MIME_TYPE_H264,
                    VideoCodec::Hevc => webrtc::api::media_engine::MIME_TYPE_HEVC,
                    VideoCodec::Av1 => webrtc::api::media_engine::MIME_TYPE_AV1,
                }
                .to_owned(),
                ..Default::default()
            },
            "udp-video".into(),
            "nanoctl".into(),
        ));

        #[cfg(feature = "media")]
        let video_data_channel = Arc::new(crate::rtc::DataChannelVideo {
            channel: std::sync::Mutex::new(None),
            idr_channel: std::sync::Mutex::new(None),
            udp_sink: Some(udp_sink.clone()),
            keyframe_requests: AtomicU64::new(0),
            needs_keyframe: AtomicBool::new(true),
            replay: crate::rtc::video_replay(),
        });

        #[cfg(feature = "media")]
        let input = if allow_remote_input {
            match crate::input::InputController::new() {
                Ok(ctrl) => Some(Arc::new(std::sync::Mutex::new(ctrl))),
                Err(error) => {
                    tracing::warn!(%error, "UDP remote input controller unavailable");
                    None
                }
            }
        } else {
            None
        };

        let mut tasks = Vec::new();
        let audio_available = cfg!(feature = "media") && client_wants_audio && audio_output.is_some();

        #[cfg(feature = "media")]
        if let Some(output) = audio_output && client_wants_audio {
            tasks.push(tokio::spawn(crate::audio::run_udp(
                udp_sink.clone(),
                connection_state.subscribe(),
                shutdown_rx.clone(),
                output,
                audio_enabled.subscribe(),
                video_network.subscribe(),
            )));
        }

        // Idle key release + gamepad rumble feedback task.
        #[cfg(feature = "media")]
        if let Some(input_ctrl) = input.clone() {
            let mut stop = shutdown_rx.clone();
            let sink_for_fb = udp_sink.clone();
            tasks.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(50));
                loop {
                    tokio::select! {
                        _ = stop.changed() => break,
                        _ = tick.tick() => {
                            let feedbacks = {
                                let mut guard = input_ctrl.lock().unwrap();
                                guard.release_if_idle(
                                    Duration::from_secs(5),
                                    Duration::from_secs(10),
                                );
                                guard.take_gamepad_feedback()
                            };
                            for fb in feedbacks {
                                let _ = sink_for_fb.send_gamepad_feedback(&fb).await;
                            }
                        }
                    }
                }
            }));
        }

        // Main UDP receive loop.
        {
            let socket = socket.clone();
            let peer_addr = peer_addr.clone();
            let udp_sink = udp_sink.clone();
            let last_activity_ms = last_activity_ms.clone();
            let link_feedback = link_feedback.clone();
            let mut stop = shutdown_rx;
            #[cfg(feature = "media")]
            let connection_state = connection_state.clone();
            #[cfg(feature = "media")]
            let keyframe_requests = keyframe_requests.clone();
            #[cfg(feature = "media")]
            let video_data_channel = video_data_channel.clone();
            #[cfg(feature = "media")]
            let input_ctrl = input.clone();
            #[cfg(feature = "media")]
            let viewer_limits = viewer_limits.clone();
            #[cfg(feature = "media")]
            let display_selection = display_selection.clone();
            #[cfg(feature = "media")]
            let audio_enabled = audio_enabled.clone();

            tasks.push(tokio::spawn(async move {
                let mut buf = vec![0_u8; 64 * 1024];
                loop {
                    let (len, from) = tokio::select! {
                        _ = stop.changed() => break,
                        res = socket.recv_from(&mut buf) => match res {
                            Ok(pair) => pair,
                            Err(error) => {
                                tracing::debug!(%error, "UDP recv error");
                                continue;
                            }
                        }
                    };
                    let Some((hdr, payload)) = decode_packet(&buf[..len]) else {
                        continue;
                    };
                    if hdr.token != token {
                        continue;
                    }
                    let elapsed_ms = started_at.elapsed().as_millis().min(u64::MAX as u128) as u64;
                    last_activity_ms.store(elapsed_ms.max(1), Ordering::Release);

                    // Update peer address seamlessly on initial HELLO or client roam.
                    {
                        let mut guard = peer_addr.write().await;
                        if *guard != Some(from) {
                            tracing::info!(
                                peer_class = crate::rtc::classify_candidate_address(&from.ip().to_string()),
                                "UDP peer endpoint locked"
                            );
                            *guard = Some(from);
                        }
                    }

                    match hdr.kind {
                        PacketKind::Hello => {
                            let ack = encode_packet(PacketKind::HelloAck, 0, token, &[]);
                            let _ = socket.send_to(&ack, from).await;
                            if !udp_sink.is_connected() {
                                udp_sink.mark_connected();
                                #[cfg(feature = "media")]
                                {
                                    connection_state.send_replace(RTCPeerConnectionState::Connected);
                                    video_data_channel.needs_keyframe.store(true, Ordering::Release);
                                    video_data_channel.keyframe_requests.fetch_add(1, Ordering::AcqRel);
                                    keyframe_requests.send_modify(|n| *n = n.wrapping_add(1));
                                }
                                tracing::info!("UDP transport connected");
                            }
                        }
                        PacketKind::Ping => {
                            let pong = encode_packet(PacketKind::Pong, 0, token, payload);
                            let _ = socket.send_to(&pong, from).await;
                        }
                        PacketKind::KeyframeReq => {
                            #[cfg(feature = "media")]
                            {
                                video_data_channel.needs_keyframe.store(true, Ordering::Release);
                                video_data_channel.keyframe_requests.fetch_add(1, Ordering::AcqRel);
                                keyframe_requests.send_modify(|n| *n = n.wrapping_add(1));
                            }
                        }
                        PacketKind::LinkStats => {
                            if let Some((received, lost, rtt_ms)) = parse_link_stats(payload) {
                                let total = received.saturating_add(lost);
                                let fraction_lost = if total > 0 {
                                    f64::from(lost) / f64::from(total)
                                } else {
                                    0.0
                                };
                                let rtt = (rtt_ms > 0).then(|| Duration::from_millis(u64::from(rtt_ms)));
                                link_feedback.send_replace(Some(crate::adaptive::LinkSample {
                                    fraction_lost,
                                    rtt,
                                    remb_kbps: None,
                                    at: Instant::now(),
                                    receiver_report_at: None,
                                    unrecovered_video_loss: lost > 0,
                                    loss_evidence: None,
                                }));
                            }
                        }
                        PacketKind::Input => {
                            #[cfg(feature = "media")]
                            handle_control_bytes(
                                payload,
                                crate::input::InputLane::PointerMotion,
                                allow_remote_input,
                                allow_clipboard,
                                &input_ctrl,
                                &viewer_limits,
                                &display_selection,
                                &audio_enabled,
                            );
                        }
                        _ => {}
                    }
                }
            }));
        }

        tracing::info!(port, codec = codec.id(), audio = audio_available, "UDP session ready");
        Ok(Self {
            port,
            token,
            codec,
            audio_available,
            last_activity_ms,
            started_at,
            shutdown,
            #[cfg(feature = "media")]
            video_track,
            #[cfg(feature = "media")]
            video_data_channel,
            #[cfg(feature = "media")]
            keyframe_requests,
            link_feedback,
            video_network,
            #[cfg(feature = "media")]
            viewer_limits,
            #[cfg(feature = "media")]
            display_selection,
            #[cfg(feature = "media")]
            display_selection_feedback,
            #[cfg(feature = "media")]
            connection_state,
            #[cfg(feature = "media")]
            audio_enabled,
            #[cfg(feature = "media")]
            input,
            allow_remote_input,
            allow_clipboard,
            tasks,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn token_hex(&self) -> String {
        format!("{:016x}", self.token)
    }

    pub fn video_codec(&self) -> VideoCodec {
        self.codec
    }

    pub fn h264_high(&self) -> bool {
        true
    }

    pub fn h264_cabac(&self) -> bool {
        true
    }

    pub fn audio_available(&self) -> bool {
        self.audio_available
    }

    pub fn connection_failed(&self) -> bool {
        let last = self.last_activity_ms.load(Ordering::Acquire);
        let elapsed = self.started_at.elapsed().as_millis() as u64;
        if last == 0 {
            elapsed >= 15_000
        } else {
            elapsed.saturating_sub(last) >= 12_000
        }
    }

    #[cfg(feature = "media")]
    pub fn handle_reliable_control(&self, bytes: &[u8]) {
        handle_control_bytes(
            bytes,
            crate::input::InputLane::Reliable,
            self.allow_remote_input,
            self.allow_clipboard,
            &self.input,
            &self.viewer_limits,
            &self.display_selection,
            &self.audio_enabled,
        );
    }

    #[cfg(not(feature = "media"))]
    pub fn handle_reliable_control(&self, _bytes: &[u8]) {
        let _ = (self.allow_remote_input, self.allow_clipboard);
    }

    #[cfg(feature = "media")]
    pub fn video_track(&self) -> Arc<TrackLocalStaticSample> {
        self.video_track.clone()
    }

    #[cfg(feature = "media")]
    pub fn video_data_channel(&self) -> Arc<crate::rtc::DataChannelVideo> {
        self.video_data_channel.clone()
    }

    #[cfg(feature = "media")]
    pub fn keyframe_requests(&self) -> watch::Receiver<u64> {
        self.keyframe_requests.subscribe()
    }

    pub fn link_feedback(&self) -> watch::Receiver<Option<crate::adaptive::LinkSample>> {
        self.link_feedback.subscribe()
    }

    pub fn video_network_sender(&self) -> watch::Sender<Option<crate::adaptive::VideoNetworkSample>> {
        self.video_network.clone()
    }

    #[cfg(feature = "media")]
    pub fn viewer_limits(&self) -> watch::Receiver<crate::adaptive::ViewerLimits> {
        self.viewer_limits.subscribe()
    }

    #[cfg(feature = "media")]
    pub fn display_selection(&self) -> watch::Receiver<String> {
        self.display_selection.subscribe()
    }

    #[cfg(feature = "media")]
    pub fn display_selection_feedback_sender(&self) -> watch::Sender<String> {
        self.display_selection_feedback.clone()
    }

    #[cfg(feature = "media")]
    pub fn connection_state(&self) -> watch::Receiver<RTCPeerConnectionState> {
        self.connection_state.subscribe()
    }

    #[cfg(feature = "media")]
    pub fn revoke_input(&self) {
        if let Some(ctrl) = &self.input {
            let mut guard = ctrl.lock().unwrap();
            guard.release_all();
            guard.revoke_gamepads();
        }
    }

    pub async fn close(mut self) {
        let _ = self.shutdown.send(true);
        #[cfg(feature = "media")]
        {
            self.connection_state
                .send_replace(RTCPeerConnectionState::Closed);
            self.revoke_input();
        }
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

#[cfg(feature = "media")]
#[allow(clippy::too_many_arguments)]
fn handle_control_bytes(
    bytes: &[u8],
    lane: crate::input::InputLane,
    allow_remote_input: bool,
    allow_clipboard: bool,
    input: &Option<Arc<std::sync::Mutex<crate::input::InputController>>>,
    viewer_limits: &watch::Sender<crate::adaptive::ViewerLimits>,
    display_selection: &watch::Sender<String>,
    audio_enabled: &watch::Sender<bool>,
) {
    if let Some(enabled) = crate::rtc::parse_audio_enabled(bytes) {
        audio_enabled.send_replace(enabled);
        return;
    }
    if let Some(limits) = crate::adaptive::ViewerLimits::parse(bytes) {
        viewer_limits.send_replace(limits);
        return;
    }
    if allow_clipboard
        && let Some(content) = crate::clipboard::parse(bytes)
        && let Some(backend) = crate::clipboard::backend()
    {
        backend.set(content);
        return;
    }
    if !allow_remote_input {
        return;
    }
    if let Some(ctrl) = input {
        let result = ctrl.lock().unwrap().dispatch(bytes, lane);
        if let Ok(Some(selected_display)) = result {
            display_selection.send_replace(selected_display);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_udp_packets() {
        let session_id: u64 = 42;
        let payload = b"hello-video";
        let raw = encode_packet(PacketKind::Video, 1, session_id, payload);
        let (hdr, body) = decode_packet(&raw).expect("valid packet should decode");
        assert_eq!(hdr.kind, PacketKind::Video);
        assert_eq!(hdr.flags, 1);
        assert_eq!(hdr.token, session_id);
        assert_eq!(body, payload);
    }

    #[test]
    fn rejects_short_or_wrong_version_packets() {
        assert!(decode_packet(&[0; 9]).is_none());
        let mut raw = encode_packet(PacketKind::Hello, 0, 42, &[]);
        raw[0] = (2 << 6) | (PacketKind::Hello as u8);
        assert!(decode_packet(&raw).is_none());
    }

    #[test]
    fn selects_tailnet_ipv4_or_loopback() {
        let ips: Vec<IpAddr> = vec![
            "fd7a:115c:a1e0::6139:ca02".parse().unwrap(),
            "100.102.202.1".parse().unwrap(),
            "192.168.1.10".parse().unwrap(),
        ];
        assert_eq!(
            select_bind_ip(&ips, false),
            "100.102.202.1".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            select_bind_ip(&ips, true),
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn parses_link_stats_payload() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&120_u32.to_le_bytes());
        buf.extend_from_slice(&3_u32.to_le_bytes());
        buf.extend_from_slice(&18_u16.to_le_bytes());
        assert_eq!(parse_link_stats(&buf), Some((120, 3, 18)));
        assert_eq!(parse_link_stats(&buf[..9]), None);
    }

    #[cfg(feature = "rtc")]
    #[tokio::test]
    async fn udp_host_session_completes_hello_and_ping_over_loopback() {
        let session = UdpHostSession::start(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &["hevc".into(), "h264".into()],
            false,
            false,
            false,
            None,
        )
        .await
        .expect("UDP host session should bind loopback");
        let port = session.port();
        let token = u64::from_str_radix(&session.token_hex(), 16).unwrap();

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let host_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);

        let hello = encode_packet(PacketKind::Hello, 0, token, &[]);
        client.send_to(&hello, host_addr).await.unwrap();
        let mut buf = [0_u8; 64];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
            .await
            .expect("HELLO_ACK should arrive promptly")
            .unwrap();
        let (hdr, _) = decode_packet(&buf[..n]).unwrap();
        assert_eq!(hdr.kind, PacketKind::HelloAck);
        assert_eq!(hdr.token, token);

        let ts: u64 = 123456789;
        let ping = encode_packet(PacketKind::Ping, 0, token, &ts.to_le_bytes());
        client.send_to(&ping, host_addr).await.unwrap();
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
            .await
            .expect("PONG should arrive promptly")
            .unwrap();
        let (hdr, payload) = decode_packet(&buf[..n]).unwrap();
        assert_eq!(hdr.kind, PacketKind::Pong);
        assert_eq!(payload, &ts.to_le_bytes());

        session.close().await;
    }
}
