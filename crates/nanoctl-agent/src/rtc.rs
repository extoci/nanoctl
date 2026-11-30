use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use crate::codec::VideoCodec;
use anyhow::{Context, Result};
#[cfg(any(feature = "media", test))]
use bytes::Bytes;
use interceptor::registry::Registry;
use serde::{Deserialize, Serialize};
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{
    MIME_TYPE_AV1, MIME_TYPE_H264, MIME_TYPE_HEVC, MIME_TYPE_OPUS, MediaEngine,
};
use webrtc::api::setting_engine::SettingEngine;
#[cfg(feature = "media")]
use webrtc::data_channel::RTCDataChannel;
#[cfg(feature = "media")]
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::ice_transport::ice_candidate::{RTCIceCandidate, RTCIceCandidateInit};
use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::policy::ice_transport_policy::RTCIceTransportPolicy;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtcp::payload_feedbacks::receiver_estimated_maximum_bitrate::ReceiverEstimatedMaximumBitrate;
use webrtc::rtcp::receiver_report::ReceiverReport;
use webrtc::rtcp::reception_report::ReceptionReport;
use webrtc::rtcp::transport_feedbacks::transport_layer_nack::TransportLayerNack;
use webrtc::rtp::extension::abs_send_time_extension::unix2ntp;
use webrtc::rtp_transceiver::RTCPFeedback;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTCRtpHeaderExtensionCapability, RTPCodecType,
};
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

use crate::adaptive::{LinkSample, VideoNetworkSample};

fn websocket_ice_ip_allowed(ip: std::net::IpAddr, dev_loopback: bool) -> bool {
    (ip.is_ipv4() && crate::tailnet::is_tailnet_ip(ip)) || (dev_loopback && ip.is_loopback())
}

pub(crate) fn classify_candidate_address(address: &str) -> &'static str {
    if address.ends_with(".local") {
        return "mdns";
    }
    match address.parse::<std::net::IpAddr>() {
        Ok(ip) if ip.is_loopback() => "loopback",
        Ok(ip) if ip.is_ipv4() && crate::tailnet::is_tailnet_ip(ip) => "tailnet-v4",
        Ok(ip) if ip.is_ipv6() && crate::tailnet::is_tailnet_ip(ip) => "tailnet-v6",
        Ok(std::net::IpAddr::V4(_)) => "v4",
        Ok(std::net::IpAddr::V6(_)) => "v6",
        Err(_) => "unknown",
    }
}

fn reception_report_sample(
    report: &ReceptionReport,
    video_ssrc: u32,
    remb_kbps: Option<u32>,
    compact_ntp: u32,
    at: Instant,
) -> Option<LinkSample> {
    if report.ssrc != video_ssrc {
        return None;
    }
    let ticks = compact_ntp
        .wrapping_sub(report.last_sender_report)
        .wrapping_sub(report.delay);
    let rtt = (report.last_sender_report != 0 && (1..=10 * 65_536).contains(&ticks))
        .then(|| Duration::from_secs_f64(f64::from(ticks) / 65_536.0));
    Some(LinkSample {
        fraction_lost: f64::from(report.fraction_lost) / 256.0,
        rtt,
        remb_kbps,
        at,
        receiver_report_at: Some(at),
        unrecovered_video_loss: false,
        loss_evidence: None,
    })
}

const PROTOCOL_VERSION: u8 = 2;
const MIN_SUPPORTED_PROTOCOL_VERSION: u8 = 1;
const MAX_ICE_GENERATION: u64 = 1_000_000;
// Level 5.2 is the highest H.264 level supported by the configured 4K60 release envelope. The
// WebRTC matcher treats the level byte asymmetrically, so this remains compatible with Chromium's
// lower-level offer while no longer advertising a 720p30 ceiling for a 4K-capable sender.
#[cfg(any(feature = "media", test))]
pub(crate) const MAX_CONTROL_MESSAGE_BYTES: usize = 64 * 1024;
#[cfg(any(feature = "media", test))]
const RELIABLE_CONTROL_QUEUE_CAPACITY: usize = 1024;

fn negotiated_video_fmtp(negotiated: &crate::codec::NegotiatedCodec) -> String {
    match negotiated.codec {
        VideoCodec::H264 => format!(
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={}",
            negotiated.h264_profile_level_id()
        ),
        VideoCodec::Hevc | VideoCodec::Av1 => negotiated.offered_fmtp.clone(),
    }
}

/// Registers exactly the video profile nanoctl is willing to send. Registering every
/// H.264 profile lets webrtc-rs discard partial High/Main matches in favor of an exact
/// Baseline match, producing a Baseline-only answer while codec.rs believed CABAC was
/// legal. With one exact video capability the answer payload is unambiguous.
fn media_engine_for_negotiated(negotiated: &crate::codec::NegotiatedCodec) -> Result<MediaEngine> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_codec(
        RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                rtcp_feedback: vec![],
            },
            payload_type: 111,
            ..Default::default()
        },
        RTPCodecType::Audio,
    )?;
    let feedback = vec![
        RTCPFeedback {
            typ: "goog-remb".to_owned(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "ccm".to_owned(),
            parameter: "fir".to_owned(),
        },
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: "pli".to_owned(),
        },
    ];
    let mime_type = match negotiated.codec {
        VideoCodec::H264 => MIME_TYPE_H264,
        VideoCodec::Hevc => MIME_TYPE_HEVC,
        VideoCodec::Av1 => MIME_TYPE_AV1,
    };
    media_engine.register_codec(
        RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability {
                mime_type: mime_type.to_owned(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line: negotiated_video_fmtp(negotiated),
                rtcp_feedback: feedback,
            },
            payload_type: negotiated.payload_type,
            ..Default::default()
        },
        RTPCodecType::Video,
    )?;
    Ok(media_engine)
}

fn video_payload_attribute(line: &str) -> Option<&str> {
    for prefix in ["a=rtpmap:", "a=fmtp:", "a=rtcp-fb:"] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return rest.split_whitespace().next();
        }
    }
    None
}

/// Narrows the first offered video m-section to the exact payload codec.rs selected.
/// webrtc-rs intentionally ignores H.264's level byte when matching fmtp, so an offer
/// containing High 4.0/4.1/4.2/5.1 otherwise produces several answer payloads even
/// though only one encoder configuration exists. The original offer remains the
/// controller-facing description; this filtered copy only constrains local answer
/// generation.
fn offer_with_only_negotiated_video_payload(
    offer_sdp: &str,
    negotiated: &crate::codec::NegotiatedCodec,
) -> String {
    let payload = negotiated.payload_type.to_string();
    let mut filtered = Vec::new();
    let mut in_video = false;
    let mut filtered_video = false;
    for line in offer_sdp.lines() {
        if line.starts_with("m=") {
            if !filtered_video && line.starts_with("m=video ") {
                let mut parts = line.split_whitespace();
                let (Some(media), Some(port), Some(protocol)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    return offer_sdp.to_owned();
                };
                filtered.push(format!("{media} {port} {protocol} {payload}"));
                in_video = true;
                filtered_video = true;
                continue;
            }
            in_video = false;
        }
        if in_video
            && video_payload_attribute(line).is_some_and(|attribute_payload| {
                attribute_payload != "*" && attribute_payload != payload
            })
        {
            continue;
        }
        filtered.push(line.to_owned());
    }
    let mut sdp = filtered.join("\r\n");

    sdp.push_str("\r\n");

    sdp
}

#[cfg(any(feature = "media", test))]
#[derive(Clone)]
enum InputSender {
    Reliable(tokio::sync::mpsc::Sender<Bytes>),
    Motion(Box<MotionSenders>),
}

#[cfg(any(feature = "media", test))]
enum InputReceiver {
    Reliable(tokio::sync::mpsc::Receiver<Bytes>),
    Motion(Box<MotionReceivers>),
}

#[cfg(any(feature = "media", test))]
type LatestReport = Option<Bytes>;

#[cfg(any(feature = "media", test))]
const GAMEPAD_QUEUE_CAPACITY: usize = 32;

#[cfg(any(feature = "media", test))]
#[derive(Clone, Default)]
struct GamepadFeedbackState {
    revision: u64,
    messages: std::collections::BTreeMap<(u8, u8, u8), (u64, Bytes)>,
}

#[cfg(any(feature = "media", test))]
impl GamepadFeedbackState {
    fn publish(&mut self, messages: Vec<Vec<u8>>) {
        for message in messages {
            // These packets come from the validated host encoder, not the network.
            let tag = message[1];
            let slot = message[2];
            let sensor = if tag == 4 { message[4] } else { 0 };
            self.revision = self.revision.wrapping_add(1);
            self.messages
                .insert((slot, tag, sensor), (self.revision, message.into()));
        }
    }
}

/// The pointer lane keeps the latest report per kind. Gamepads cannot use one
/// coalescing slot because button press/release transitions are events, not
/// steady state; they use a small bounded queue instead. Touch contacts and
/// motion sensors each get their own coalescing watch lane so independent
/// reports cannot overwrite one another.
#[cfg(any(feature = "media", test))]
#[derive(Clone)]
struct MotionSenders {
    pointer: tokio::sync::watch::Sender<LatestReport>,
    gamepad: tokio::sync::mpsc::Sender<Bytes>,
    extended_gamepads: [tokio::sync::watch::Sender<LatestReport>; 16],
}

#[cfg(any(feature = "media", test))]
struct MotionReceivers {
    pointer: tokio::sync::watch::Receiver<LatestReport>,
    gamepad: tokio::sync::mpsc::Receiver<Bytes>,
    extended_gamepads: [tokio::sync::watch::Receiver<LatestReport>; 16],
}

#[cfg(any(feature = "media", test))]
fn extended_lane(slot: usize, sublane: usize) -> usize {
    slot * 4 + sublane
}

#[cfg(any(feature = "media", test))]
fn motion_channel() -> (MotionSenders, MotionReceivers) {
    let (pointer, pointer_receiver) = tokio::sync::watch::channel(None);
    let (gamepad, gamepad_receiver) = tokio::sync::mpsc::channel(GAMEPAD_QUEUE_CAPACITY);
    let extended = std::array::from_fn::<_, 16, _>(|_| tokio::sync::watch::channel(None));
    let (extended_senders, extended_receivers): (Vec<_>, Vec<_>) = extended.into_iter().unzip();
    (
        MotionSenders {
            pointer,
            gamepad,
            extended_gamepads: extended_senders
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
        },
        MotionReceivers {
            pointer: pointer_receiver,
            gamepad: gamepad_receiver,
            extended_gamepads: extended_receivers
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
        },
    )
}

#[cfg(any(feature = "media", test))]
fn is_gamepad_report(bytes: &[u8]) -> bool {
    // Input wire v3: byte zero is the kind; kinds 2/12 are gamepad reports
    // and kind 11 their heartbeat. Keep this local because the input module exists
    // only with the media feature.
    matches!(bytes.first().copied(), Some(2 | 11 | 12))
}

#[cfg(any(feature = "media", test))]
fn extended_gamepad_lane_index(bytes: &[u8]) -> Option<usize> {
    let slot = usize::from(*bytes.get(1)?);
    if slot >= 4 {
        return None;
    }
    match bytes.first().copied() {
        Some(16) => {
            (bytes.get(2).copied()? < 2).then(|| extended_lane(slot, usize::from(bytes[2])))
        }
        Some(17) => match bytes.get(2).copied()? {
            0 => Some(extended_lane(slot, 2)),
            1 => Some(extended_lane(slot, 3)),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(any(feature = "media", test))]
impl InputReceiver {
    async fn recv(&mut self) -> Option<Bytes> {
        match self {
            Self::Reliable(receiver) => receiver.recv().await,
            Self::Motion(slots) => {
                enum Lane {
                    Pointer,
                    Gamepad(Bytes),
                    Extended(usize),
                }
                let [
                    e0,
                    e1,
                    e2,
                    e3,
                    e4,
                    e5,
                    e6,
                    e7,
                    e8,
                    e9,
                    e10,
                    e11,
                    e12,
                    e13,
                    e14,
                    e15,
                ] = &mut slots.extended_gamepads;
                let lane = tokio::select! {
                    changed = slots.pointer.changed() => changed.ok().map(|()| Lane::Pointer),
                    report = slots.gamepad.recv() => report.map(Lane::Gamepad),
                    changed = e0.changed() => changed.ok().map(|()| Lane::Extended(0)),
                    changed = e1.changed() => changed.ok().map(|()| Lane::Extended(1)),
                    changed = e2.changed() => changed.ok().map(|()| Lane::Extended(2)),
                    changed = e3.changed() => changed.ok().map(|()| Lane::Extended(3)),
                    changed = e4.changed() => changed.ok().map(|()| Lane::Extended(4)),
                    changed = e5.changed() => changed.ok().map(|()| Lane::Extended(5)),
                    changed = e6.changed() => changed.ok().map(|()| Lane::Extended(6)),
                    changed = e7.changed() => changed.ok().map(|()| Lane::Extended(7)),
                    changed = e8.changed() => changed.ok().map(|()| Lane::Extended(8)),
                    changed = e9.changed() => changed.ok().map(|()| Lane::Extended(9)),
                    changed = e10.changed() => changed.ok().map(|()| Lane::Extended(10)),
                    changed = e11.changed() => changed.ok().map(|()| Lane::Extended(11)),
                    changed = e12.changed() => changed.ok().map(|()| Lane::Extended(12)),
                    changed = e13.changed() => changed.ok().map(|()| Lane::Extended(13)),
                    changed = e14.changed() => changed.ok().map(|()| Lane::Extended(14)),
                    changed = e15.changed() => changed.ok().map(|()| Lane::Extended(15)),
                }?;
                match lane {
                    Lane::Gamepad(report) => Some(report),
                    Lane::Pointer => slots.pointer.borrow_and_update().clone(),
                    Lane::Extended(index) => {
                        slots.extended_gamepads[index].borrow_and_update().clone()
                    }
                }
            }
        }
    }
}

#[cfg(any(feature = "media", test))]
#[derive(Debug, PartialEq, Eq)]
enum InputAdmission {
    Accepted,
    Oversized,
    Closed,
}

#[cfg(any(feature = "media", test))]
pub(crate) fn parse_audio_enabled(bytes: &[u8]) -> Option<bool> {
    (bytes.len() == 2 && bytes[0] == 9).then(|| bytes[1] != 0)
}

#[cfg(any(feature = "media", test))]
async fn admit_input_message(sender: &InputSender, bytes: Bytes) -> InputAdmission {
    if bytes.len() > MAX_CONTROL_MESSAGE_BYTES {
        return InputAdmission::Oversized;
    }
    let accepted = match sender {
        InputSender::Reliable(sender) => sender.send(bytes).await.is_ok(),
        InputSender::Motion(slots) => {
            if let Some(index) = extended_gamepad_lane_index(&bytes) {
                slots.extended_gamepads[index].send(Some(bytes)).is_ok()
            } else if is_gamepad_report(&bytes) {
                slots.gamepad.send(bytes).await.is_ok()
            } else {
                slots.pointer.send(Some(bytes)).is_ok()
            }
        }
    };
    if accepted {
        InputAdmission::Accepted
    } else {
        InputAdmission::Closed
    }
}

pub struct HostPeer {
    peer: Arc<RTCPeerConnection>,
    publisher: SignalPublisher,
    session_id: String,
    sequence: Arc<AtomicU64>,
    controller_epoch: String,
    host_epoch: String,
    ice_generation: Arc<AtomicU64>,
    publication_lock: Arc<tokio::sync::Mutex<()>>,
    ice_ufrag_generations: Arc<tokio::sync::RwLock<HashMap<String, u64>>>,
    terminal: Arc<AtomicBool>,
    #[cfg(feature = "media")]
    connection_state: tokio::sync::watch::Sender<RTCPeerConnectionState>,
    rtcp_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    #[cfg(feature = "media")]
    input_tasks: tokio::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    #[cfg(feature = "media")]
    keyframe_requests: tokio::sync::watch::Sender<u64>,
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    link_feedback: tokio::sync::watch::Sender<Option<LinkSample>>,
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    video_network: tokio::sync::watch::Sender<Option<VideoNetworkSample>>,
    #[cfg(feature = "media")]
    display_selection: tokio::sync::watch::Sender<String>,
    #[cfg(feature = "media")]
    display_selection_feedback: tokio::sync::watch::Sender<String>,
    #[cfg(feature = "media")]
    viewer_limits: tokio::sync::watch::Sender<crate::adaptive::ViewerLimits>,
    #[cfg(feature = "media")]
    input_shutdown: tokio::sync::watch::Sender<bool>,
    #[cfg(feature = "media")]
    input_revoked: Arc<AtomicBool>,
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    video: Arc<TrackLocalStaticSample>,
    /// Optional viewer-created unreliable channel carrying compressed access
    /// units straight to WebCodecs, bypassing the track's jitter buffer.
    #[cfg(feature = "media")]
    video_data_channel: Arc<DataChannelVideo>,
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    negotiated: crate::codec::NegotiatedCodec,
}

/// Viewer-created unreliable data channel carrying raw compressed access units
/// straight to WebCodecs. The viewer can request a keyframe by sending `KF`
/// when it detects a sequence gap. `idr_channel` is the reliable channel
/// (`nanoctl.video-idr.v1`) used to deliver keyframes, which are too large
/// to survive partial reliability.
#[cfg(feature = "media")]
pub(crate) struct DataChannelVideo {
    pub channel: std::sync::Mutex<Option<Arc<RTCDataChannel>>>,
    pub idr_channel: std::sync::Mutex<Option<Arc<RTCDataChannel>>>,
    pub udp_sink: Option<Arc<crate::udp_transport::UdpVideoSink>>,
    pub keyframe_requests: AtomicU64,
    pub needs_keyframe: AtomicBool,
    pub replay: Arc<std::sync::Mutex<VideoReplay>>,
}

/// The most recent complete keyframe, kept so a freshly attached viewer can
/// show a warm frame while the encoder produces a fresh keyframe. Delta tails
/// are deliberately not retained: replaying them can burst megabytes into SCTP
/// and make the decoder catch up through stale video instead of presenting the
/// current desktop.
#[cfg(any(feature = "media", test))]
#[derive(Default)]
pub(crate) struct VideoReplay {
    idr: Vec<Bytes>,
    pending_idr: Vec<Bytes>,
    codec: Option<crate::codec::VideoCodec>,
}

/// A reference-counted keyframe. Cloning the snapshot is cheap; messages are
/// shared with the live send path instead of copied a second time.
#[cfg(any(feature = "media", test))]
pub(crate) type VideoReplaySnapshot = Vec<Bytes>;

/// The replay window outlives a single peer connection: a freshly attached
/// viewer replays the previous stream's latest keyframe while a fresh one is
/// encoded.
#[cfg(feature = "media")]
static VIDEO_REPLAY: std::sync::OnceLock<Arc<std::sync::Mutex<VideoReplay>>> =
    std::sync::OnceLock::new();

#[cfg(feature = "media")]
pub(crate) fn video_replay() -> Arc<std::sync::Mutex<VideoReplay>> {
    VIDEO_REPLAY
        .get_or_init(|| Arc::new(std::sync::Mutex::new(VideoReplay::default())))
        .clone()
}

#[cfg(any(feature = "media", test))]
impl VideoReplay {
    /// Records a wire-format video message. `is_idr`, `part` and `parts` come
    /// from the message header the producer already computed.
    pub fn push(
        &mut self,
        codec: crate::codec::VideoCodec,
        is_idr: bool,
        part: u16,
        parts: u16,
        message: Bytes,
    ) {
        if is_idr {
            if part == 0 {
                self.pending_idr.clear();
            }
            self.pending_idr.push(message);
            if part + 1 == parts {
                self.idr = std::mem::take(&mut self.pending_idr);
                self.codec = Some(codec);
            }
        }
    }

    /// Installs a ready-made keyframe only while the window is still empty.
    /// Checking and installing under one lock keeps a warm frame from ever
    /// overwriting a live stream's keyframe.
    pub fn seed(&mut self, codec: crate::codec::VideoCodec, idr: Vec<Bytes>) -> bool {
        if !self.idr.is_empty() || !self.pending_idr.is_empty() {
            return false;
        }
        self.idr = idr;
        self.codec = Some(codec);
        true
    }

    /// Clones the warm keyframe for a newly attached channel — but only when
    /// it belongs to the codec the new pipeline actually encodes. The window
    /// outlives sessions, so a codec switch otherwise replays the previous
    /// codec's parameter sets into a decoder expecting another format, which
    /// is exactly how AV1 sessions received HEVC bits and never decoded.
    pub fn snapshot(&self, codec: crate::codec::VideoCodec) -> Option<VideoReplaySnapshot> {
        if self.idr.is_empty() || self.codec != Some(codec) {
            return None;
        }
        Some(self.idr.clone())
    }
}

#[derive(Clone)]
struct SignalPublisher {
    inner: SignalPublisherInner,
    gate: Arc<tokio::sync::Mutex<()>>,
    closed: Arc<AtomicBool>,
}

#[derive(Clone)]
enum SignalPublisherInner {
    WebSocket(tokio::sync::mpsc::Sender<serde_json::Value>),
    #[cfg(test)]
    Test(tokio::sync::mpsc::UnboundedSender<TestSignal>),
    #[cfg(test)]
    FlakyTest {
        sender: tokio::sync::mpsc::UnboundedSender<TestSignal>,
        failures: Arc<AtomicU64>,
    },
}

#[cfg(test)]
#[derive(Debug)]
struct TestSignal {
    session_id: String,
    sequence: u64,
    envelope: String,
}

impl SignalPublisher {
    fn websocket(sender: tokio::sync::mpsc::Sender<serde_json::Value>) -> Self {
        Self {
            inner: SignalPublisherInner::WebSocket(sender),
            gate: Arc::new(tokio::sync::Mutex::new(())),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(test)]
    fn test(sender: tokio::sync::mpsc::UnboundedSender<TestSignal>) -> Self {
        Self {
            inner: SignalPublisherInner::Test(sender),
            gate: Arc::new(tokio::sync::Mutex::new(())),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(test)]
    fn flaky_test(
        sender: tokio::sync::mpsc::UnboundedSender<TestSignal>,
        failures: Arc<AtomicU64>,
    ) -> Self {
        Self {
            inner: SignalPublisherInner::FlakyTest { sender, failures },
            gate: Arc::new(tokio::sync::Mutex::new(())),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    async fn send(&self, session_id: &str, sequence: u64, envelope: &str) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            anyhow::bail!("signal publisher is closed");
        }
        let _gate = self.gate.lock().await;
        if self.closed.load(Ordering::Acquire) {
            anyhow::bail!("signal publisher is closed");
        }
        self.send_locked(
            session_id,
            sequence,
            envelope,
            std::time::Duration::from_secs(5),
            false,
        )
        .await
    }

    async fn send_terminal(&self, session_id: &str, sequence: u64, envelope: &str) -> Result<()> {
        let _gate = self.gate.lock().await;
        self.closed.store(true, Ordering::Release);
        self.send_locked(
            session_id,
            sequence,
            envelope,
            std::time::Duration::from_secs(2),
            true,
        )
        .await
    }

    async fn send_locked(
        &self,
        session_id: &str,
        sequence: u64,
        envelope: &str,
        attempt_timeout: std::time::Duration,
        terminal: bool,
    ) -> Result<()> {
        let mut last_error = None;
        for attempt in 0..3 {
            let result = match tokio::time::timeout(
                attempt_timeout,
                self.send_once(session_id, sequence, envelope),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Err(anyhow::anyhow!("signal publication timed out")),
            };
            match result {
                Ok(()) => return Ok(()),
                Err(error) => {
                    last_error = Some(error);
                    if !terminal && self.closed.load(Ordering::Acquire) {
                        break;
                    }
                    if attempt < 2 {
                        tokio::time::sleep(std::time::Duration::from_millis(25 * (1 << attempt)))
                            .await;
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("signal publication failed")))
    }

    async fn send_once(&self, session_id: &str, sequence: u64, envelope: &str) -> Result<()> {
        match &self.inner {
            SignalPublisherInner::WebSocket(sender) => {
                let _ = (session_id, sequence);
                sender.send(serde_json::json!({"type":"signal","envelope":serde_json::from_str::<serde_json::Value>(envelope)?})).await
                    .map_err(|_| anyhow::anyhow!("WebSocket receiver closed"))
            }
            #[cfg(test)]
            SignalPublisherInner::Test(sender) => sender
                .send(TestSignal {
                    session_id: session_id.to_owned(),
                    sequence,
                    envelope: envelope.to_owned(),
                })
                .map_err(|_| anyhow::anyhow!("test signal receiver closed")),
            #[cfg(test)]
            SignalPublisherInner::FlakyTest { sender, failures } => {
                if failures
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                        remaining.checked_sub(1)
                    })
                    .is_ok()
                {
                    anyhow::bail!("injected transient signal failure");
                }
                sender
                    .send(TestSignal {
                        session_id: session_id.to_owned(),
                        sequence,
                        envelope: envelope.to_owned(),
                    })
                    .map_err(|_| anyhow::anyhow!("test signal receiver closed"))
            }
        }
    }

    fn close_now(&self) {
        self.closed.store(true, Ordering::Release);
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignalEnvelope {
    version: u8,
    session_id: String,
    #[serde(default)]
    controller_epoch: Option<String>,
    #[serde(default)]
    host_epoch: Option<String>,
    #[serde(default)]
    generation: Option<u64>,
    sequence: u64,
    sender: String,
    sent_at: u64,
    payload: SignalPayload,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum SignalPayload {
    Offer {
        sdp: String,
    },
    IceCandidate {
        candidate: String,
        #[serde(rename = "sdpMid")]
        sdp_mid: Option<String>,
        #[serde(rename = "sdpMLineIndex")]
        sdp_mline_index: Option<u16>,
        #[serde(rename = "usernameFragment", default)]
        username_fragment: Option<String>,
    },
    IceComplete,
    End {
        reason: String,
    },
    #[serde(other)]
    Unsupported,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OutgoingEnvelope<'a> {
    version: u8,
    session_id: &'a str,
    controller_epoch: &'a str,
    host_epoch: &'a str,
    generation: u64,
    sequence: u64,
    sender: &'static str,
    sent_at: u64,
    payload: OutgoingPayload,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum OutgoingPayload {
    Answer {
        sdp: String,
    },
    IceCandidate {
        candidate: String,
        #[serde(rename = "sdpMid")]
        sdp_mid: Option<String>,
        #[serde(rename = "sdpMLineIndex")]
        sdp_mline_index: Option<u16>,
        #[serde(rename = "usernameFragment")]
        username_fragment: Option<String>,
    },
    IceComplete,
    End {
        reason: String,
    },
}

#[cfg(feature = "media")]
async fn forward_clipboard(
    backend: crate::clipboard::Backend,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    output: Arc<RTCDataChannel>,
    revoked: Arc<AtomicBool>,
) {
    let mut changes = backend.changes.clone();
    changes.borrow_and_update();
    if !revoked.load(Ordering::Acquire)
        && let Some(message) = backend.current()
    {
        let _ = output.send_text(message).await;
    }
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            result = changes.changed() => {
                if result.is_err() || revoked.load(Ordering::Acquire) { break; }
                let message = changes.borrow_and_update().clone();
                if let Some(message) = message {
                    let _ = output.send_text(message).await;
                }
            }
        }
    }
}

#[cfg(all(feature = "media", target_os = "windows"))]
async fn forward_cursor(
    output: Arc<RTCDataChannel>,
    mut pointer: tokio::sync::watch::Receiver<Option<Arc<RTCDataChannel>>>,
    input: Arc<std::sync::Mutex<crate::input::InputController>>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    while output.ready_state()
        == webrtc::data_channel::data_channel_state::RTCDataChannelState::Connecting
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if output.ready_state() != webrtc::data_channel::data_channel_state::RTCDataChannelState::Open {
        return;
    }
    let motion_output = loop {
        let current = { pointer.borrow().as_ref().cloned() };
        if let Some(channel) = current {
            while channel.ready_state()
                == webrtc::data_channel::data_channel_state::RTCDataChannelState::Connecting
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if channel.ready_state()
                == webrtc::data_channel::data_channel_state::RTCDataChannelState::Open
            {
                break channel;
            }
            return;
        }
        if pointer.changed().await.is_err() {
            return;
        }
    };
    tracing::debug!("cursor metadata forwarder started");
    let mut interval = tokio::time::interval(Duration::from_millis(33));
    let mut shape_key: Option<usize> = None;
    let mut sequence = 0_u32;
    let mut tick = 0_u32;
    let mut last_sent: Option<(i32, i32, bool)> = None;
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = interval.tick() => {
                let sample = match crate::cursor::sample(shape_key) {
                    Ok(sample) => sample,
                    Err(error) => {
                        tracing::debug!(%error, "cursor sample failed");
                        continue;
                    }
                };
                if let Some(shape) = sample.shape.as_ref() {
                    let message = serde_json::json!({
                        "type": "cursorShape",
                        "width": shape.width,
                        "height": shape.height,
                        "hotspotX": shape.hotspot_x,
                        "hotspotY": shape.hotspot_y,
                        "pixels": STANDARD.encode(&shape.rgba),
                    });
                    if output.send_text(message.to_string()).await.is_ok() {
                        shape_key = Some(sample.shape_key);
                    }
                }
                let Some((origin_x, origin_y, width, height)) = input
                    .lock()
                    .ok()
                    .map(|controller| controller.display_geometry())
                else {
                    continue;
                };
                if width == 0 || height == 0 {
                    continue;
                }
                let x = (sample.x - origin_x) as f64 / width as f64;
                let y = (sample.y - origin_y) as f64 / height as f64;
                let visible = sample.visible
                    && (0.0..=1.0).contains(&x)
                    && (0.0..=1.0).contains(&y);
                tick = tick.wrapping_add(1);
                let position = (sample.x, sample.y, visible);
                if last_sent == Some(position) && !tick.is_multiple_of(15) {
                    continue;
                }
                last_sent = Some(position);
                sequence = sequence.wrapping_add(1);
                let message = serde_json::json!({
                    "type": "cursor",
                    "seq": sequence,
                    "x": (x * 10_000.0).round() / 10_000.0,
                    "y": (y * 10_000.0).round() / 10_000.0,
                    "visible": visible,
                });
                if motion_output.buffered_amount().await <= 32 * 1024
                    && let Err(error) = motion_output.send_text(message.to_string()).await
                {
                    tracing::debug!(%error, "cursor position send failed");
                    break;
                }
            }
        }
    }
}

impl HostPeer {
    #[allow(clippy::too_many_arguments)]
    pub async fn answer_with_host_epoch(
        sender: tokio::sync::mpsc::Sender<serde_json::Value>,
        session_id: String,
        serialized_offer: &str,
        ice_servers: Vec<RTCIceServer>,
        ice_transport_policy: RTCIceTransportPolicy,
        host_epoch: String,
        allow_remote_input: bool,
        allow_clipboard: bool,
        audio_output: Option<tokio::sync::watch::Receiver<Option<String>>>,
    ) -> Result<Self> {
        Self::answer_with_publisher(
            SignalPublisher::websocket(sender),
            session_id,
            serialized_offer,
            ice_servers,
            ice_transport_policy,
            host_epoch,
            allow_remote_input,
            allow_clipboard,
            audio_output,
            false,
        )
        .await
    }

    #[cfg(feature = "media")]
    pub(crate) async fn answer_loopback_bench(
        sender: tokio::sync::mpsc::Sender<serde_json::Value>,
        session_id: String,
        serialized_offer: &str,
        host_epoch: String,
    ) -> Result<Self> {
        Self::answer_with_publisher(
            SignalPublisher::websocket(sender),
            session_id,
            serialized_offer,
            Vec::new(),
            RTCIceTransportPolicy::All,
            host_epoch,
            false,
            false,
            None,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn answer_with_publisher(
        publisher: SignalPublisher,
        session_id: String,
        serialized_offer: &str,
        ice_servers: Vec<RTCIceServer>,
        ice_transport_policy: RTCIceTransportPolicy,
        host_epoch: String,
        allow_remote_input: bool,
        allow_clipboard: bool,
        audio_output: Option<tokio::sync::watch::Receiver<Option<String>>>,
        force_loopback_ice: bool,
    ) -> Result<Self> {
        let (offer, initial_generation, controller_epoch) =
            parse_offer(serialized_offer, &session_id)?;
        if controller_epoch.is_empty()
            || controller_epoch.len() > 128
            || host_epoch.is_empty()
            || host_epoch.len() > 128
        {
            anyhow::bail!("peer epoch is invalid");
        }
        let negotiated = crate::codec::negotiate(
            &offer,
            &crate::codec::host_codecs(),
            crate::codec::host_preference(),
        );
        tracing::info!(codec = negotiated.codec.id(), "negotiated video codec");
        let mut media_engine = media_engine_for_negotiated(&negotiated)?;
        media_engine.register_header_extension(
            RTCRtpHeaderExtensionCapability {
                uri: "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay".to_owned(),
            },
            RTPCodecType::Video,
            None,
        )?;
        let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
        let mut settings = SettingEngine::default();
        let dev_loopback = force_loopback_ice || crate::server::dev_user().is_some();
        if matches!(publisher.inner, SignalPublisherInner::WebSocket(_)) {
            settings.set_include_loopback_candidate(dev_loopback);
            settings.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::Disabled);
            settings.set_ip_filter(Box::new(move |ip| {
                if force_loopback_ice {
                    return ip.is_ipv4() && ip.is_loopback();
                }
                // Tailscale nodes always have a CGNAT IPv4 address. Advertising
                // the companion ULA IPv6 address lets ICE family priority pick
                // it on some viewers; when Windows IPv6 tunnel binding/routing
                // is broken that pair is one-way (host ICE connects, viewer
                // never receives responses, DTLS stalls). Prefer the universally
                // available IPv4 leg instead of publishing a nondeterministic path.
                websocket_ice_ip_allowed(ip, dev_loopback)
            }));
        }
        let api = APIBuilder::new()
            .with_setting_engine(settings)
            .with_media_engine(media_engine)
            .with_interceptor_registry(registry)
            .build();
        #[cfg(not(feature = "media"))]
        let _ = (allow_remote_input, allow_clipboard, audio_output);
        let peer = Arc::new(
            api.new_peer_connection(RTCConfiguration {
                ice_servers,
                ice_transport_policy,
                ..Default::default()
            })
            .await?,
        );
        // ICE-state visibility host-side: the client log cannot distinguish
        // "host never saw the checks" from "host answered but the response
        // died", and these transitions are the only ground truth for that.
        let dtls_transport = peer.sctp().transport();
        peer.on_ice_connection_state_change(Box::new(move |state| {
            let dtls_transport = Arc::clone(&dtls_transport);
            Box::pin(async move {
                let pair = match state {
                    RTCIceConnectionState::Connected
                    | RTCIceConnectionState::Completed
                    | RTCIceConnectionState::Disconnected
                    | RTCIceConnectionState::Failed => {
                        dtls_transport
                            .ice_transport()
                            .get_selected_candidate_pair()
                            .await
                    }
                    _ => None,
                };
                if let Some(pair) = pair {
                    let local_type = pair.local.typ.to_string();
                    let local_class = classify_candidate_address(&pair.local.address);
                    let remote_type = pair.remote.typ.to_string();
                    let remote_class = classify_candidate_address(&pair.remote.address);
                    tracing::info!(
                        state = %state,
                        local_type = %local_type,
                        local_class,
                        remote_type = %remote_type,
                        remote_class,
                        "ice connection state"
                    );
                    crate::diagnostics::event(
                        "host.rtc.iceState",
                        serde_json::json!({
                            "state": state.to_string(),
                            "localType": local_type,
                            "localClass": local_class,
                            "remoteType": remote_type,
                            "remoteClass": remote_class,
                        }),
                    );
                } else {
                    tracing::info!(state = %state, "ice connection state");
                    crate::diagnostics::event(
                        "host.rtc.iceState",
                        serde_json::json!({"state": state.to_string()}),
                    );
                }
            })
        }));
        #[cfg(feature = "media")]
        let (connection_state, _) = tokio::sync::watch::channel(RTCPeerConnectionState::New);
        peer.on_peer_connection_state_change({
            #[cfg(feature = "media")]
            let connection_state = connection_state.clone();
            Box::new(move |state| {
                #[cfg(feature = "media")]
                connection_state.send_replace(state);
                tracing::info!(state = %state, "peer connection state");
                crate::diagnostics::event(
                    "host.rtc.connectionState",
                    serde_json::json!({"state": state.to_string()}),
                );
                Box::pin(async {})
            })
        });
        peer.sctp().transport().on_state_change(Box::new(|state| {
            tracing::info!(state = %state, "dtls transport state");
            crate::diagnostics::event(
                "host.rtc.dtlsState",
                serde_json::json!({"state": state.to_string()}),
            );
            Box::pin(async {})
        }));
        #[cfg(feature = "media")]
        let (display_selection, _) = tokio::sync::watch::channel(String::new());
        #[cfg(feature = "media")]
        let (viewer_limits, _) =
            tokio::sync::watch::channel(crate::adaptive::ViewerLimits::default());
        #[cfg(feature = "media")]
        let (audio_enabled, _) = tokio::sync::watch::channel(true);
        let (link_feedback, _) = tokio::sync::watch::channel(None);
        let (video_network, _) = tokio::sync::watch::channel(None);
        #[cfg(feature = "media")]
        let (display_selection_feedback, display_selection_feedback_receiver) =
            tokio::sync::watch::channel(String::new());
        #[cfg(feature = "media")]
        let (input_shutdown, input_shutdown_receiver) = tokio::sync::watch::channel(false);
        #[cfg(feature = "media")]
        let input_revoked = Arc::new(AtomicBool::new(false));
        #[cfg(feature = "media")]
        let mut input_tasks = Vec::new();
        #[cfg(feature = "media")]
        let video_data_channel = Arc::new(DataChannelVideo {
            channel: std::sync::Mutex::new(None),
            idr_channel: std::sync::Mutex::new(None),
            udp_sink: None,
            keyframe_requests: AtomicU64::new(0),
            needs_keyframe: AtomicBool::new(false),
            replay: video_replay(),
        });
        #[cfg(feature = "media")]
        {
            let (gamepad_feedback_sender, gamepad_feedback_receiver) =
                tokio::sync::watch::channel(GamepadFeedbackState::default());
            let gamepad_feedback_receiver =
                Arc::new(std::sync::Mutex::new(Some(gamepad_feedback_receiver)));
            let input = if allow_remote_input {
                match crate::input::InputController::new() {
                    Ok(input) => Some(Arc::new(std::sync::Mutex::new(input))),
                    Err(error) => {
                        tracing::warn!(error = %error, "remote input is unavailable");
                        None
                    }
                }
            } else {
                None
            };
            if let Some(input) = &input {
                let input = Arc::downgrade(input);
                let mut shutdown = input_shutdown.subscribe();
                let feedback_sender = gamepad_feedback_sender.clone();
                input_tasks.push(tokio::spawn(async move {
                    let mut interval = tokio::time::interval(Duration::from_millis(10));
                    let mut tick = 0_u8;
                    loop {
                        tokio::select! {
                            _ = shutdown.changed() => break,
                            _ = interval.tick() => {
                                let Some(input) = input.upgrade() else {
                                    break;
                                };
                                let feedback = if let Ok(mut input) = input.lock() {
                                    input.pump_key_repeats(Instant::now());
                                    tick = tick.wrapping_add(1);
                                    if tick.is_multiple_of(5) {
                                        // Gamepad viewers heartbeat every 250ms while idle. Three
                                        // missed heartbeats mean the transport or viewer is badly
                                        // impaired; don't let a held stick/button keep driving.
                                        input.release_if_idle(
                                            Duration::from_secs(2),
                                            Duration::from_millis(750),
                                        );
                                    }
                                    input.take_gamepad_feedback()
                                } else {
                                    Vec::new()
                                };
                                if !feedback.is_empty() {
                                    feedback_sender.send_modify(|state| state.publish(feedback));
                                }
                            }
                        }
                    }
                }));
            }
            let (control_sender, control_receiver) =
                tokio::sync::mpsc::channel(RELIABLE_CONTROL_QUEUE_CAPACITY);
            let (pointer_sender, pointer_receiver) = motion_channel();
            #[cfg(target_os = "windows")]
            let (cursor_pointer_sender, cursor_pointer_receiver) =
                tokio::sync::watch::channel(None::<Arc<RTCDataChannel>>);
            let blocked_notices = InputBlockedNotices::default();
            if let Some(input) = &input {
                input_tasks.push(spawn_input_worker(
                    InputReceiver::Reliable(control_receiver),
                    input.clone(),
                    crate::input::InputLane::Reliable,
                    Some(display_selection.clone()),
                    Some(display_selection_feedback_receiver),
                    input_shutdown_receiver.clone(),
                    input_revoked.clone(),
                    blocked_notices.clone(),
                ));
                input_tasks.push(spawn_input_worker(
                    InputReceiver::Motion(Box::new(pointer_receiver)),
                    input.clone(),
                    crate::input::InputLane::PointerMotion,
                    None,
                    None,
                    input_shutdown_receiver,
                    input_revoked.clone(),
                    blocked_notices.clone(),
                ));
            }
            let input_revoked_for_channel = input_revoked.clone();
            let input_shutdown_for_channel = input_shutdown.clone();
            let clipboard = if allow_clipboard {
                crate::clipboard::backend()
            } else {
                None
            };
            let clipboard_shutdown = input_shutdown.subscribe();
            let video_dc_for_channel = video_data_channel.clone();
            let viewer_limits_for_channel = viewer_limits.clone();
            let audio_enabled_for_channel = audio_enabled.clone();
            let link_feedback_for_channel = link_feedback.clone();
            let gamepad_feedback_receiver_for_channel = gamepad_feedback_receiver.clone();
            // The data-channel video path carries the encoder's exact
            // temporal units: H.264/HEVC Annex-B or AV1 low-overhead OBUs.
            // A viewer in "auto" may open the channels before negotiation
            // decides the codec, so they are closed again when unsupported.
            let video_dc_codec_ok = matches!(
                negotiated.codec,
                crate::codec::VideoCodec::H264
                    | crate::codec::VideoCodec::Hevc
                    | crate::codec::VideoCodec::Av1
            );
            peer.on_data_channel(Box::new(move |channel: Arc<RTCDataChannel>| {
                let input = input.clone();
                let viewer_limits = viewer_limits_for_channel.clone();
                let input_revoked = input_revoked_for_channel.clone();
                let link_feedback = link_feedback_for_channel.clone();
                if channel.label() == "nanoctl.video.v1"
                    || channel.label() == "nanoctl.video-idr.v1"
                {
                    if !video_dc_codec_ok {
                        tracing::info!(
                            codec = negotiated.codec.id(),
                            "video data channel ignored: negotiated codec cannot use data-channel video"
                        );
                        return Box::pin(async {});
                    }
                    let is_idr = channel.label() == "nanoctl.video-idr.v1";
                    tracing::info!(idr = is_idr, "video data channel opened");
                    crate::diagnostics::event(
                        "host.rtc.videoDataChannelOpen",
                        serde_json::json!({"idr": is_idr, "codec": negotiated.codec.id()}),
                    );
                    let slot = video_dc_for_channel.clone();
                    if is_idr {
                        *slot.idr_channel.lock().unwrap() = Some(channel.clone());
                    } else {
                        // Publish the resync requirement with the channel so a
                        // just-encoded delta can never race ahead of the fresh
                        // keyframe this attachment is about to request.
                        slot.needs_keyframe.store(true, Ordering::Release);
                        *slot.channel.lock().unwrap() = Some(channel.clone());
                    }
                    let kf = video_dc_for_channel.clone();
                    channel.on_message(Box::new(move |message| {
                        if message.data.as_ref() == b"KF" {
                            tracing::info!("video data channel keyframe request received");
                            crate::diagnostics::event(
                                "host.video.keyframeRequest",
                                serde_json::json!({"idr": is_idr}),
                            );
                            kf.keyframe_requests.fetch_add(1, Ordering::Relaxed);
                        }
                        Box::pin(async {})
                    }));
                    channel.on_close(Box::new(move || {
                        crate::diagnostics::event(
                            "host.rtc.videoDataChannelClose",
                            serde_json::json!({"idr": is_idr}),
                        );
                        if is_idr {
                            *slot.idr_channel.lock().unwrap() = None;
                        } else {
                            *slot.channel.lock().unwrap() = None;
                        }
                        Box::pin(async {})
                    }));
                    return Box::pin(async {});
                }
                if channel.label() == "nanoctl.clipboard.v1" {
                    if let Some(backend) = clipboard.clone() {
                        let initial_backend = backend.clone();
                        let shutdown = clipboard_shutdown.clone();
                        let output = channel.clone();
                        let revoked = input_revoked.clone();
                        channel.on_open(Box::new(move || {
                            tokio::spawn(forward_clipboard(
                                initial_backend.clone(),
                                shutdown.clone(),
                                output.clone(),
                                revoked.clone(),
                            ));
                            Box::pin(async {})
                        }));
                        channel.on_message(Box::new(move |message: DataChannelMessage| {
                            if message.is_string
                                && !input_revoked.load(Ordering::Acquire)
                                && let Some(text) = crate::clipboard::parse(&message.data)
                            {
                                backend.set(text);
                            }
                            Box::pin(async {})
                        }));
                    }
                    return Box::pin(async {});
                }
                let reliable = channel.label() == "nanoctl.control.v1";
                if input.is_none() {
                    // View-only sessions still adjust stream quality and transport.
                    if reliable {
                        let audio_enabled = audio_enabled_for_channel.clone();
                        channel.on_message(Box::new(move |message: DataChannelMessage| {
                            if message.is_string
                                && let Some(limits) =
                                    crate::adaptive::ViewerLimits::parse(&message.data)
                            {
                                tracing::info!(?limits, "viewer quality limits received");
                                crate::diagnostics::event(
                                    "host.control.viewerLimits",
                                    serde_json::json!({
                                        "maxBitrateKbps": limits.max_bitrate_kbps,
                                        "maxWidth": limits.max_width,
                                        "maxHeight": limits.max_height,
                                        "maxFps": limits.max_fps,
                                    }),
                                );
                                viewer_limits.send_replace(limits);
                                return Box::pin(async {});
                            }
                            if message.is_string
                                && let Some(stats) = crate::adaptive::parse_link_stats(&message.data)
                            {
                                crate::diagnostics::event(
                                    "host.control.linkStats",
                                    serde_json::json!({
                                        "loss": stats.loss,
                                        "lost": stats.lost,
                                        "received": stats.received,
                                        "rttMs": stats.rtt.map(|rtt| rtt.as_secs_f64() * 1000.0),
                                    }),
                                );
                                link_feedback.send_replace(Some(crate::adaptive::LinkSample {
                                    fraction_lost: stats.loss,
                                    rtt: stats.rtt,
                                    remb_kbps: None,
                                    at: std::time::Instant::now(),
                                    receiver_report_at: Some(std::time::Instant::now()),
                                    unrecovered_video_loss: true,
                                    loss_evidence: stats
                                        .lost
                                        .zip(stats.received)
                                        .map(|(lost, received)| lost + received),
                                }));
                                return Box::pin(async {});
                            }
                            if let Some(enabled) = parse_audio_enabled(&message.data) {
                                audio_enabled.send_replace(enabled);
                            }
                            Box::pin(async {})
                        }));
                    }
                    return Box::pin(async {});
                }
                #[cfg(all(feature = "media", target_os = "windows"))]
                if channel.label() == "nanoctl.cursor.v1" {
                    cursor_pointer_sender.send_replace(Some(channel.clone()));
                }
                if reliable {
                    blocked_notices.attach(&channel);
                    #[cfg(all(feature = "media", target_os = "windows"))]
                    if let Some(cursor_input) = input.clone() {
                        tokio::spawn(forward_cursor(
                            channel.clone(),
                            cursor_pointer_receiver.clone(),
                            cursor_input,
                            input_shutdown_for_channel.subscribe(),
                        ));
                    }
                }
                if channel.label() == "nanoctl.control.v1"
                    && let Some(mut feedback) = gamepad_feedback_receiver_for_channel
                        .lock()
                        .ok()
                        .and_then(|mut receiver| receiver.take())
                {
                    let feedback_channel = channel.clone();
                    let mut shutdown = input_shutdown_for_channel.subscribe();
                    tokio::spawn(async move {
                        let mut delivered = std::collections::BTreeMap::new();
                        let mut retry = tokio::time::interval(Duration::from_millis(20));
                        loop {
                            tokio::select! {
                                _ = shutdown.changed() => break,
                                changed = feedback.changed() => {
                                    if changed.is_err() { break; }
                                }
                                _ = retry.tick() => {}
                            }
                            if feedback_channel.ready_state()
                                != webrtc::data_channel::data_channel_state::RTCDataChannelState::Open
                                || feedback_channel.buffered_amount().await > 4096
                            {
                                continue;
                            }
                            let latest = feedback.borrow_and_update().clone();
                            for (key, (revision, bytes)) in latest.messages {
                                if delivered.get(&key) == Some(&revision) { continue; }
                                // Retry the latest value after congestion. Intermediate amplitudes
                                // can be replaced, while sensor requests and stops remain pending.
                                match tokio::time::timeout(
                                    Duration::from_millis(100), feedback_channel.send(&bytes)
                                ).await {
                                    Ok(Ok(_)) => { delivered.insert(key, revision); }
                                    _ => break,
                                }
                            }
                        }
                    });
                }
                let sender = match channel.label() {
                    "nanoctl.control.v1" => InputSender::Reliable(control_sender.clone()),
                    "nanoctl.pointer.v1" | "nanoctl.gamepad.v1" => {
                        InputSender::Motion(Box::new(pointer_sender.clone()))
                    }
                    _ => return Box::pin(async {}),
                };
                let message_input = input.clone();
                let weak_channel = Arc::downgrade(&channel);
                let audio_enabled = audio_enabled_for_channel.clone();
                channel.on_message(Box::new(move |message: DataChannelMessage| {
                    if reliable {
                        if message.is_string
                            && let Some(limits) = crate::adaptive::ViewerLimits::parse(&message.data)
                        {
                            tracing::info!(?limits, "viewer quality limits received");
                            viewer_limits.send_replace(limits);
                            return Box::pin(async {});
                        }
                        if message.is_string
                            && let Some(stats) = crate::adaptive::parse_link_stats(&message.data)
                        {
                            link_feedback.send_replace(Some(crate::adaptive::LinkSample {
                                fraction_lost: stats.loss,
                                rtt: stats.rtt,
                                remb_kbps: None,
                                at: std::time::Instant::now(),
                                receiver_report_at: Some(std::time::Instant::now()),
                                unrecovered_video_loss: true,
                                loss_evidence: stats
                                    .lost
                                    .zip(stats.received)
                                    .map(|(lost, received)| lost + received),
                            }));
                            return Box::pin(async {});
                        }
                        if let Some(enabled) = parse_audio_enabled(&message.data) {
                            audio_enabled.send_replace(enabled);
                            return Box::pin(async {});
                        }
                    }
                    #[cfg(target_os = "linux")]
                    crate::media::trace::input(0, &message.data);
                    let sender = sender.clone();
                    let input = message_input.clone();
                    let weak_channel = weak_channel.clone();
                    let input_revoked = input_revoked.clone();
                    Box::pin(async move {
                        let binary_input = crate::input::is_binary_input_message(&message.data);
                        if (!message.is_string && !binary_input)
                            || input_revoked.load(Ordering::Acquire)
                        {
                            return;
                        }
                        let admission = admit_input_message(&sender, message.data).await;
                        if admission != InputAdmission::Accepted {
                            input_revoked.store(true, Ordering::Release);
                            tracing::warn!(?admission, "input rejected; closing control channel");
                            tokio::spawn(async move {
                                if let Some(channel) = weak_channel.upgrade() {
                                    let _ = channel.close().await;
                                }
                            });
                            tokio::task::spawn_blocking(move || {
                                if let Some(input) = input
                                    && let Ok(mut input) = input.lock()
                                {
                                    input.release_all();
                                    input.revoke_gamepads();
                                }
                            });
                        }
                    })
                }));
                channel.on_close(Box::new(move || {
                    let input = input.clone();
                    Box::pin(async move {
                        if let Some(input) = input
                            && let Ok(mut input) = input.lock()
                        {
                            input.release_all();
                            // A close can be transient (ICE restart): idle the
                            // emulated pads but keep them plugged in.
                            if reliable {
                                input.neutralize_gamepads();
                            }
                        }
                    })
                }));
                Box::pin(async {})
            }));
        }
        #[cfg(feature = "media")]
        if let Some(output) = audio_output
            && offer.lines().any(|line| line.starts_with("m=audio "))
        {
            let audio = Arc::new(
                webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP::new(
                    RTCRtpCodecCapability {
                        mime_type: webrtc::api::media_engine::MIME_TYPE_OPUS.into(),
                        clock_rate: 48_000,
                        channels: 2,
                        sdp_fmtp_line: "minptime=10;useinbandfec=1;stereo=1".into(),
                        ..Default::default()
                    },
                    "system-audio".into(),
                    "nanoctl-audio".into(),
                ),
            );
            let sender = peer.add_track(audio.clone()).await?;
            input_tasks.push(tokio::spawn(crate::audio::run(
                audio,
                peer.clone(),
                input_shutdown.subscribe(),
                output,
                audio_enabled.subscribe(),
                video_network.subscribe(),
            )));
            let mut shutdown = input_shutdown.subscribe();
            input_tasks.push(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = shutdown.changed() => break,
                        result = sender.read_rtcp() => { if result.is_err() { break; } }
                    }
                }
            }));
        }
        let video = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: match negotiated.codec {
                    VideoCodec::H264 => MIME_TYPE_H264,
                    VideoCodec::Hevc => MIME_TYPE_HEVC,
                    VideoCodec::Av1 => MIME_TYPE_AV1,
                }
                .to_owned(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line: negotiated_video_fmtp(&negotiated),
                rtcp_feedback: vec![
                    RTCPFeedback {
                        typ: "nack".to_owned(),
                        parameter: "".to_owned(),
                    },
                    RTCPFeedback {
                        typ: "nack".to_owned(),
                        parameter: "pli".to_owned(),
                    },
                    RTCPFeedback {
                        typ: "ccm".to_owned(),
                        parameter: "fir".to_owned(),
                    },
                    RTCPFeedback {
                        typ: "goog-remb".to_owned(),
                        parameter: "".to_owned(),
                    },
                ],
            },
            "desktop".to_owned(),
            "nanoctl".to_owned(),
        ));
        let sender = peer.add_track(video.clone()).await?;
        #[cfg(feature = "media")]
        let (keyframe_requests, _) = tokio::sync::watch::channel(0_u64);
        #[cfg(feature = "media")]
        let keyframe_feedback = keyframe_requests.clone();
        let link_samples = link_feedback.clone();
        let video_ssrc = sender
            .get_parameters()
            .await
            .encodings
            .first()
            .context("video sender has no encoding")?
            .ssrc;
        let rtcp_task = tokio::spawn(async move {
            let mut remb_kbps = None;
            let mut feedback = FeedbackSummary::default();
            let mut latest_sample: Option<LinkSample> = None;
            while let Ok((packets, _attributes)) = sender.read_rtcp().await {
                let at = std::time::Instant::now();
                if packets.iter().any(|packet| {
                    packet.as_any().is::<PictureLossIndication>()
                        || packet.as_any().is::<FullIntraRequest>()
                }) {
                    feedback.keyframe_requests += 1;
                }
                let compact_ntp = (unix2ntp(SystemTime::now()) >> 16) as u32;
                #[cfg(feature = "media")]
                {
                    if packets.iter().any(|packet| {
                        packet.as_any().is::<PictureLossIndication>()
                            || packet.as_any().is::<FullIntraRequest>()
                    }) {
                        keyframe_feedback.send_modify(|generation| {
                            *generation = generation.wrapping_add(1);
                        });
                    }
                }
                let previous_remb = remb_kbps;
                for packet in &packets {
                    if let Some(nack) = packet.as_any().downcast_ref::<TransportLayerNack>() {
                        tracing::debug!(
                            video_ssrc,
                            media_ssrc = nack.media_ssrc,
                            nack_pairs = nack.nacks.len(),
                            "video NACK"
                        );
                        feedback.nacks += 1;
                        feedback.nack_pairs += nack.nacks.len() as u64;
                    }
                    if let Some(estimate) = packet
                        .as_any()
                        .downcast_ref::<ReceiverEstimatedMaximumBitrate>()
                        && estimate.bitrate.is_finite()
                        && estimate.bitrate > 0.0
                    {
                        let kbps = (estimate.bitrate / 1_000.0).min(u32::MAX as f32) as u32;
                        tracing::debug!(video_ssrc, remb_kbps = kbps, "video REMB");
                        remb_kbps = Some(kbps.max(1));
                        feedback.record_remb(kbps);
                    }
                }
                let mut reported = false;
                for report in packets
                    .iter()
                    .filter_map(|packet| packet.as_any().downcast_ref::<ReceiverReport>())
                    .flat_map(|packet| &packet.reports)
                {
                    if let Some(sample) =
                        reception_report_sample(report, video_ssrc, remb_kbps, compact_ntp, at)
                    {
                        tracing::debug!(
                            video_ssrc,
                            lsr = report.last_sender_report,
                            dlsr = report.delay,
                            compact_ntp,
                            fraction_lost = sample.fraction_lost,
                            total_lost = report.total_lost,
                            rtt_ms = sample.rtt.map(|rtt| rtt.as_secs_f64() * 1000.0),
                            "video receiver report"
                        );
                        latest_sample = Some(sample);
                        link_samples.send_replace(Some(sample));
                        reported = true;
                    }
                }
                if let Some(summary) = feedback.take_due(at) {
                    tracing::info!(
                        video_ssrc,
                        nacks = summary.nacks,
                        nack_pairs = summary.nack_pairs,
                        keyframe_requests = summary.keyframe_requests,
                        remb_min_kbps = summary.remb_min_kbps,
                        remb_last_kbps = summary.remb_last_kbps,
                        "video feedback (last {}s)",
                        FEEDBACK_SUMMARY_INTERVAL.as_secs()
                    );
                }
                if !reported && remb_kbps != previous_remb {
                    let mut sample = latest_sample.unwrap_or(LinkSample {
                        fraction_lost: 0.0,
                        rtt: None,
                        remb_kbps,
                        at,
                        receiver_report_at: None,
                        unrecovered_video_loss: false,
                        loss_evidence: None,
                    });
                    sample.at = at;
                    sample.remb_kbps = remb_kbps;
                    latest_sample = Some(sample);
                    link_samples.send_replace(Some(sample));
                }
            }
        });

        // Host signal sequences must not collide with a previous in-memory peer after an agent
        // restart. They stay below JavaScript's safe integer limit because Convex stores them as
        // JSON numbers; the browser replays recent host rows by insertion time rather than using
        // this fresh seed as a cross-process ordering cursor.
        let initial_sequence = host_sequence_seed();
        let sequence = Arc::new(AtomicU64::new(initial_sequence.saturating_add(1)));
        let ice_generation = Arc::new(AtomicU64::new(initial_generation));
        let ice_ufrag_generations = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        let terminal = Arc::new(AtomicBool::new(false));
        // ICE callbacks are asynchronous and can run as soon as local description is installed.
        // Serialize them with the answer publication so a browser never observes a host
        // candidate before the SDP that gives that candidate a remote description.
        let publication_lock = Arc::new(tokio::sync::Mutex::new(()));
        let controller_epoch_for_ice = controller_epoch.clone();
        let host_epoch_for_ice = host_epoch.clone();
        peer.on_ice_candidate({
            let publisher = publisher.clone();
            let session_id = session_id.clone();
            let sequence = sequence.clone();
            let ice_generation = ice_generation.clone();
            let ice_ufrag_generations = ice_ufrag_generations.clone();
            let publication_lock = publication_lock.clone();
            Box::new(move |candidate: Option<RTCIceCandidate>| {
                let publisher = publisher.clone();
                let session_id = session_id.clone();
                let sequence = sequence.clone();
                let ice_generation = ice_generation.clone();
                let ice_ufrag_generations = ice_ufrag_generations.clone();
                let publication_lock = publication_lock.clone();
                let controller_epoch = controller_epoch_for_ice.clone();
                let host_epoch = host_epoch_for_ice.clone();
                Box::pin(async move {
                    let _publication_guard = publication_lock.lock().await;
                    let (payload, generation) = match candidate {
                        Some(candidate) => match candidate.to_json() {
                            Ok(candidate) => {
                                let current_generation = ice_generation.load(Ordering::Acquire);
                                let generation =
                                    if let Some(ufrag) = candidate.username_fragment.as_deref() {
                                        ice_ufrag_generations
                                            .read()
                                            .await
                                            .get(ufrag)
                                            .copied()
                                            .unwrap_or(current_generation)
                                    } else {
                                        current_generation
                                    };
                                (
                                    OutgoingPayload::IceCandidate {
                                        candidate: candidate.candidate,
                                        sdp_mid: candidate.sdp_mid,
                                        sdp_mline_index: candidate.sdp_mline_index,
                                        username_fragment: candidate.username_fragment,
                                    },
                                    generation,
                                )
                            }
                            Err(_) => return,
                        },
                        None => (
                            OutgoingPayload::IceComplete,
                            ice_generation.load(Ordering::Acquire),
                        ),
                    };
                    let index = sequence.fetch_add(1, Ordering::Relaxed);
                    if let Ok(envelope) = serialize_with_generation(
                        &session_id,
                        &controller_epoch,
                        &host_epoch,
                        generation,
                        index,
                        payload,
                    ) {
                        let _ = publisher.send(&session_id, index, &envelope).await;
                    }
                })
            })
        });

        let _publication_guard = publication_lock.lock().await;
        let answerer_offer = offer_with_only_negotiated_video_payload(&offer, &negotiated);
        peer.set_remote_description(RTCSessionDescription::offer(answerer_offer)?)
            .await?;
        let answer = peer.create_answer(None).await?;
        peer.set_local_description(answer).await?;
        let local = peer
            .local_description()
            .await
            .context("WebRTC answer was not created")?;
        let accepted = crate::codec::accepted_negotiation(&local.sdp, &negotiated)?;
        if accepted.codec != negotiated.codec
            || accepted.payload_type != negotiated.payload_type
            || (accepted.codec == VideoCodec::H264
                && !accepted.h264_profile_level_id()[..4]
                    .eq_ignore_ascii_case(&negotiated.h264_profile_level_id()[..4]))
        {
            anyhow::bail!(
                "WebRTC answer changed the configured video payload or profile: expected {negotiated:?}, accepted {accepted:?}"
            );
        }
        let negotiated = accepted;
        tracing::info!(
            codec = negotiated.codec.id(),
            h264_profile = ?negotiated.h264_profile,
            h264_cabac_allowed = negotiated.h264_profile.allows_cabac(),
            "accepted video codec payload"
        );
        remember_ice_ufrag(&ice_ufrag_generations, &local.sdp, initial_generation).await;
        let envelope = serialize_with_generation(
            &session_id,
            &controller_epoch,
            &host_epoch,
            initial_generation,
            initial_sequence,
            OutgoingPayload::Answer { sdp: local.sdp },
        )?;
        publisher
            .send(&session_id, initial_sequence, &envelope)
            .await?;
        drop(_publication_guard);
        Ok(Self {
            peer,
            publisher,
            session_id,
            sequence,
            controller_epoch,
            host_epoch,
            ice_generation,
            publication_lock,
            ice_ufrag_generations,
            terminal,
            #[cfg(feature = "media")]
            connection_state,
            rtcp_task: tokio::sync::Mutex::new(Some(rtcp_task)),
            #[cfg(feature = "media")]
            input_tasks: tokio::sync::Mutex::new(input_tasks),
            #[cfg(feature = "media")]
            keyframe_requests,
            link_feedback,
            video_network,
            #[cfg(feature = "media")]
            display_selection,
            #[cfg(feature = "media")]
            display_selection_feedback,
            #[cfg(feature = "media")]
            viewer_limits,
            #[cfg(feature = "media")]
            input_shutdown,
            #[cfg(feature = "media")]
            input_revoked,
            video,
            #[cfg(feature = "media")]
            video_data_channel,
            negotiated,
        })
    }

    pub async fn add_signal(
        &self,
        serialized: &str,
        expected_session: &str,
        expected_sequence: u64,
    ) -> Result<bool> {
        if serialized.len() > 1_100_000 {
            anyhow::bail!("signal exceeds maximum size");
        }
        let envelope: SignalEnvelope = serde_json::from_str(serialized)?;
        if !supported_version(envelope.version)
            || envelope.session_id != expected_session
            || envelope.sequence != expected_sequence
            || envelope.sender != "controller"
            || envelope.sent_at == 0
            || envelope.controller_epoch.as_deref().unwrap_or("") != self.controller_epoch
        {
            anyhow::bail!("signal identity does not match the session");
        }
        let envelope_generation = envelope.generation.unwrap_or(0);
        if !envelope.host_epoch.as_deref().unwrap_or("").is_empty() {
            anyhow::bail!("controller signal cannot carry a host epoch");
        }
        if envelope_generation > MAX_ICE_GENERATION {
            anyhow::bail!("ICE generation is too large");
        }
        match envelope.payload {
            SignalPayload::IceCandidate {
                candidate,
                sdp_mid,
                sdp_mline_index,
                username_fragment,
            } => {
                let generation = envelope_generation;
                if generation != self.ice_generation.load(Ordering::Acquire) {
                    anyhow::bail!("ICE candidate belongs to an inactive generation");
                }
                if candidate.is_empty()
                    || candidate.len() > 8_192
                    || sdp_mid.as_ref().is_some_and(|value| value.len() > 256)
                    || username_fragment
                        .as_ref()
                        .is_some_and(|value| value.is_empty() || value.len() > 256)
                {
                    anyhow::bail!("ICE candidate is invalid");
                }
                self.peer
                    .add_ice_candidate(RTCIceCandidateInit {
                        candidate,
                        sdp_mid,
                        sdp_mline_index,
                        username_fragment,
                    })
                    .await?;
                Ok(true)
            }
            SignalPayload::IceComplete => {
                let generation = envelope_generation;
                if generation != self.ice_generation.load(Ordering::Acquire) {
                    anyhow::bail!("ICE completion belongs to an inactive generation");
                }
                self.peer
                    .add_ice_candidate(RTCIceCandidateInit {
                        candidate: String::new(),
                        sdp_mid: None,
                        sdp_mline_index: None,
                        username_fragment: None,
                    })
                    .await?;
                Ok(true)
            }
            SignalPayload::End { reason } => {
                if reason.is_empty() || reason.len() > 512 {
                    anyhow::bail!("end reason is invalid");
                }
                if envelope_generation != self.ice_generation.load(Ordering::Acquire) {
                    anyhow::bail!("end signal belongs to an inactive generation");
                }
                tracing::info!(reason_bytes = reason.len(), "controller ended session");
                self.close().await?;
                Ok(false)
            }
            SignalPayload::Offer { sdp } => {
                if sdp.is_empty() || sdp.len() > 1_000_000 {
                    anyhow::bail!("restart offer SDP is invalid");
                }
                let generation = envelope_generation;
                let current_generation = self.ice_generation.load(Ordering::Acquire);
                // The initial generation-0 offer was already consumed by `answer`. Any later
                // offer must explicitly advance the ICE generation; accepting another gen-0
                // offer would let a delayed/duplicated bootstrap replace a live peer.
                if generation <= current_generation {
                    anyhow::bail!("restart offer belongs to an inactive generation");
                }
                let _publication_guard = self.publication_lock.lock().await;
                let restart = crate::codec::accepted_negotiation(&sdp, &self.negotiated)?;
                if restart.payload_type != self.negotiated.payload_type
                    || (restart.codec == VideoCodec::H264
                        && !restart.h264_profile_level_id()[..4]
                            .eq_ignore_ascii_case(&self.negotiated.h264_profile_level_id()[..4]))
                {
                    anyhow::bail!("ICE restart changed the selected video payload or profile");
                }
                let sdp = offer_with_only_negotiated_video_payload(&sdp, &self.negotiated);
                self.peer
                    .set_remote_description(RTCSessionDescription::offer(sdp)?)
                    .await?;
                let answer = self.peer.create_answer(None).await?;
                self.peer.set_local_description(answer).await?;
                let local = self
                    .peer
                    .local_description()
                    .await
                    .context("WebRTC restart answer was not created")?;
                remember_ice_ufrag(&self.ice_ufrag_generations, &local.sdp, generation).await;
                self.ice_generation.store(generation, Ordering::Release);
                let index = self.sequence.fetch_add(1, Ordering::Relaxed);
                let response = serialize_with_generation(
                    &self.session_id,
                    &self.controller_epoch,
                    &self.host_epoch,
                    generation,
                    index,
                    OutgoingPayload::Answer { sdp: local.sdp },
                )?;
                self.publisher
                    .send(&self.session_id, index, &response)
                    .await?;
                Ok(true)
            }
            SignalPayload::Unsupported => Ok(true),
        }
    }

    pub async fn close(&self) -> Result<()> {
        self.terminal.store(true, Ordering::Release);
        #[cfg(feature = "media")]
        self.revoke_input();
        #[cfg(feature = "media")]
        let _ = self.input_shutdown.send(true);
        // Do not wait behind an in-flight control-plane publication while the WebRTC peer is
        // still alive. A slow signal request must never make native teardown unbounded.
        self.publisher.close_now();
        let close_result = self.peer.close().await;
        self.join_auxiliary_tasks().await;
        close_result?;
        Ok(())
    }

    pub async fn fail(&self, reason: &str) -> Result<()> {
        if self.terminal.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        #[cfg(feature = "media")]
        self.revoke_input();
        #[cfg(feature = "media")]
        let _ = self.input_shutdown.send(true);
        let reason = reason.chars().take(256).collect::<String>();
        let index = self.sequence.fetch_add(1, Ordering::Relaxed);
        let envelope = serialize_with_generation(
            &self.session_id,
            &self.controller_epoch,
            &self.host_epoch,
            self.ice_generation.load(Ordering::Acquire),
            index,
            OutgoingPayload::End { reason },
        )?;
        let signal_result = self
            .publisher
            .send_terminal(&self.session_id, index, &envelope)
            .await;
        let close_result = self.peer.close().await;
        self.join_auxiliary_tasks().await;
        signal_result?;
        close_result?;
        Ok(())
    }

    async fn join_auxiliary_tasks(&self) {
        if let Some(task) = self.rtcp_task.lock().await.take() {
            task.abort();
            let _ = task.await;
        }
        #[cfg(feature = "media")]
        {
            let tasks = std::mem::take(&mut *self.input_tasks.lock().await);
            for task in tasks {
                let _ = task.await;
            }
        }
    }

    pub fn connection_failed(&self) -> bool {
        self.peer.connection_state() == RTCPeerConnectionState::Failed
    }

    #[cfg(feature = "media")]
    pub fn connection_state(&self) -> tokio::sync::watch::Receiver<RTCPeerConnectionState> {
        self.connection_state.subscribe()
    }

    /// Revoke data-channel input before asynchronous peer/media teardown begins. This closes the
    /// handoff window where a stale browser could still enqueue a click or key after the control
    /// plane has assigned the session to a replacement host.
    #[cfg(feature = "media")]
    pub fn revoke_input(&self) {
        self.input_revoked.store(true, Ordering::Release);
        let _ = self.input_shutdown.send(true);
    }

    #[cfg(feature = "media")]
    pub fn h264_high(&self) -> bool {
        self.negotiated.h264_high
    }

    #[cfg(feature = "media")]
    pub fn h264_cabac(&self) -> bool {
        self.negotiated.h264_cabac
    }

    #[cfg(feature = "media")]
    pub fn video_codec(&self) -> VideoCodec {
        self.negotiated.codec
    }

    #[cfg(feature = "media")]
    pub fn video_track(&self) -> Arc<TrackLocalStaticSample> {
        self.video.clone()
    }

    #[cfg(feature = "media")]
    pub fn video_data_channel(&self) -> Arc<DataChannelVideo> {
        self.video_data_channel.clone()
    }

    #[cfg(feature = "media")]
    pub fn keyframe_requests(&self) -> tokio::sync::watch::Receiver<u64> {
        self.keyframe_requests.subscribe()
    }

    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub fn link_feedback(&self) -> tokio::sync::watch::Receiver<Option<LinkSample>> {
        self.link_feedback.subscribe()
    }

    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub fn video_network_sender(&self) -> tokio::sync::watch::Sender<Option<VideoNetworkSample>> {
        self.video_network.clone()
    }

    #[cfg(feature = "media")]
    pub fn viewer_limits(&self) -> tokio::sync::watch::Receiver<crate::adaptive::ViewerLimits> {
        self.viewer_limits.subscribe()
    }

    #[cfg(feature = "media")]
    pub fn display_selection(&self) -> tokio::sync::watch::Receiver<String> {
        self.display_selection.subscribe()
    }

    #[cfg(feature = "media")]
    pub fn display_selection_feedback_sender(&self) -> tokio::sync::watch::Sender<String> {
        self.display_selection_feedback.clone()
    }
}

#[cfg(feature = "media")]
const INPUT_BLOCKED_NOTICE: &str = r#"{"type":"inputBlocked"}"#;
#[cfg(feature = "media")]
const INPUT_BLOCKED_NOTICE_INTERVAL: Duration = Duration::from_secs(5);

#[cfg(feature = "media")]
/// Tells the viewer when the host OS refuses injected input (for example Windows UIPI while an
/// elevated window, UAC prompt or the lock screen is in front), at most once per interval.
#[derive(Clone, Default)]
struct InputBlockedNotices(Arc<std::sync::Mutex<InputBlockedState>>);

#[cfg(feature = "media")]
#[derive(Default)]
struct InputBlockedState {
    channel: Option<std::sync::Weak<RTCDataChannel>>,
    last_sent: Option<Instant>,
}

#[cfg(feature = "media")]
impl InputBlockedNotices {
    fn attach(&self, channel: &Arc<RTCDataChannel>) {
        if let Ok(mut state) = self.0.lock() {
            state.channel = Some(Arc::downgrade(channel));
        }
    }

    fn notify(&self) {
        let Ok(mut state) = self.0.lock() else {
            return;
        };
        if state
            .last_sent
            .is_some_and(|sent| sent.elapsed() < INPUT_BLOCKED_NOTICE_INTERVAL)
        {
            return;
        }
        let Some(channel) = state.channel.as_ref().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        state.last_sent = Some(Instant::now());
        tokio::spawn(async move {
            let _ = channel.send_text(INPUT_BLOCKED_NOTICE.to_owned()).await;
        });
    }
}

/// Input queues and OS workers shared by SCTP and direct UDP sessions.
#[cfg(feature = "media")]
#[derive(Clone)]
pub(crate) struct SessionInput {
    reliable: InputSender,
    motion: InputSender,
}

#[cfg(feature = "media")]
impl SessionInput {
    pub(crate) fn start(
        input: Arc<std::sync::Mutex<crate::input::InputController>>,
        display: tokio::sync::watch::Sender<String>,
        feedback: tokio::sync::watch::Receiver<String>,
        shutdown: tokio::sync::watch::Receiver<bool>,
        revoked: Arc<AtomicBool>,
    ) -> (Self, Vec<tokio::task::JoinHandle<()>>) {
        let (reliable, receiver) = tokio::sync::mpsc::channel(RELIABLE_CONTROL_QUEUE_CAPACITY);
        let (motion, motion_receiver) = motion_channel();
        let tasks = vec![
            spawn_input_worker(
                InputReceiver::Reliable(receiver),
                input.clone(),
                crate::input::InputLane::Reliable,
                Some(display),
                Some(feedback),
                shutdown.clone(),
                revoked.clone(),
                InputBlockedNotices::default(),
            ),
            spawn_input_worker(
                InputReceiver::Motion(Box::new(motion_receiver)),
                input,
                crate::input::InputLane::PointerMotion,
                None,
                None,
                shutdown,
                revoked,
                InputBlockedNotices::default(),
            ),
        ];
        (
            Self {
                reliable: InputSender::Reliable(reliable),
                motion: InputSender::Motion(Box::new(motion)),
            },
            tasks,
        )
    }

    pub(crate) async fn send(&self, bytes: Bytes, reliable: bool) {
        let sender = if reliable {
            &self.reliable
        } else {
            &self.motion
        };
        let _ = admit_input_message(sender, bytes).await;
    }
}

#[cfg(feature = "media")]
#[allow(clippy::too_many_arguments)]
fn spawn_input_worker(
    mut receiver: InputReceiver,
    input: Arc<std::sync::Mutex<crate::input::InputController>>,
    lane: crate::input::InputLane,
    display_selection: Option<tokio::sync::watch::Sender<String>>,
    mut display_selection_feedback: Option<tokio::sync::watch::Receiver<String>>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    input_revoked: Arc<AtomicBool>,
    blocked_notices: InputBlockedNotices,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                feedback = async {
                    match display_selection_feedback.as_mut() {
                        Some(receiver) => receiver.changed().await.ok(),
                        None => std::future::pending::<Option<()>>().await,
                    }
                } => {
                    let Some(()) = feedback else {
                        display_selection_feedback = None;
                        continue;
                    };
                    if *shutdown.borrow() {
                        break;
                    }
                    let Some(receiver) = display_selection_feedback.as_ref() else {
                        continue;
                    };
                    let display_id = receiver.borrow().clone();
                    if display_id.is_empty() {
                        continue;
                    }
                    let input = input.clone();
                    let input_revoked = input_revoked.clone();
                    match tokio::task::spawn_blocking(move || {
                        if input_revoked.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        let mut input = input
                            .lock()
                            .map_err(|_| anyhow::anyhow!("input controller lock poisoned"))?;
                        if input_revoked.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        input.select_display(&display_id)
                    })
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => tracing::warn!(error = %error, "display feedback rejected"),
                        Err(error) => {
                            tracing::warn!(error = %error, "display feedback worker stopped unexpectedly");
                            break;
                        }
                    }
                }
                bytes = receiver.recv() => {
                    let Some(bytes) = bytes else {
                        break;
                    };
                    if *shutdown.borrow() {
                        break;
                    }
                    let input = input.clone();
                    let input_revoked = input_revoked.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        let mut input = input
                            .lock()
                            .map_err(|_| anyhow::anyhow!("input controller lock poisoned"))?;
                        if input_revoked.load(Ordering::Acquire) {
                            return Ok(None);
                        }
                        #[cfg(target_os = "linux")]
                        crate::media::trace::input(1, &bytes);
                        let result = input.dispatch(&bytes, lane);
                        #[cfg(target_os = "linux")]
                        crate::media::trace::input(2, &bytes);
                        result
                    })
                    .await;
                    match result {
                        Ok(Ok(Some(display_id))) => {
                            if let Some(selection) = &display_selection {
                                selection.send_replace(display_id);
                            }
                        }
                        Ok(Ok(None)) => {}
                        Ok(Err(error)) => {
                            tracing::warn!(error = %error, "control message rejected");
                            if error.downcast_ref::<enigo::InputError>().is_some() {
                                blocked_notices.notify();
                            }
                        }
                        Err(error) => {
                            tracing::warn!(error = %error, "input worker stopped unexpectedly");
                            break;
                        }
                    }
                }
            }
        }
        if matches!(lane, crate::input::InputLane::Reliable)
            && let Ok(mut input) = input.lock()
        {
            input.revoke_gamepads();
        }
    })
}

fn parse_offer(serialized: &str, expected_session: &str) -> Result<(String, u64, String)> {
    if serialized.len() > 1_100_000 {
        anyhow::bail!("signal exceeds maximum size");
    }
    let envelope: SignalEnvelope =
        serde_json::from_str(serialized).context("offer envelope is invalid")?;
    if !supported_version(envelope.version)
        || envelope.session_id != expected_session
        || envelope.sender != "controller"
        || envelope.sent_at == 0
        || !envelope.host_epoch.as_deref().unwrap_or("").is_empty()
    {
        anyhow::bail!("offer identity does not match the session");
    }
    let controller_epoch = envelope.controller_epoch.unwrap_or_default();
    if controller_epoch.len() > 128 {
        anyhow::bail!("controller epoch is too long");
    }
    let generation = envelope.generation.unwrap_or(0);
    if generation > MAX_ICE_GENERATION {
        anyhow::bail!("ICE generation is too large");
    }
    match envelope.payload {
        SignalPayload::Offer { sdp } if !sdp.is_empty() && sdp.len() <= 1_000_000 => {
            Ok((sdp, generation, controller_epoch))
        }
        _ => anyhow::bail!("signal is not a valid offer"),
    }
}

pub fn is_offer_for_session(serialized: &str, expected_session: &str) -> bool {
    parse_offer(serialized, expected_session).is_ok()
}

#[cfg(test)]
pub fn offer_generation_and_epoch(
    serialized: &str,
    expected_session: &str,
) -> Result<(u64, String)> {
    parse_offer(serialized, expected_session)
        .map(|(_, generation, controller_epoch)| (generation, controller_epoch))
}

#[cfg(test)]
fn serialize(session_id: &str, sequence: u64, payload: OutgoingPayload) -> Result<String> {
    serialize_with_generation(session_id, "", "", 0, sequence, payload)
}

pub(crate) fn host_epoch_seed() -> String {
    format!("host-{}", uuid::Uuid::new_v4())
}

fn host_sequence_seed() -> u64 {
    // Keep sequence numbers exactly representable by JavaScript clients.
    let random = (uuid::Uuid::new_v4().as_u128() & ((1_u128 << 53) - 1)) as u64;
    random.clamp(1, 9_007_199_254_740_991_u64 - 4_096)
}

fn serialize_with_generation(
    session_id: &str,
    controller_epoch: &str,
    host_epoch: &str,
    generation: u64,
    sequence: u64,
    payload: OutgoingPayload,
) -> Result<String> {
    Ok(serde_json::to_string(&OutgoingEnvelope {
        version: PROTOCOL_VERSION,
        session_id,
        controller_epoch,
        host_epoch,
        generation,
        sequence,
        sender: "host",
        sent_at: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_millis() as u64,
        payload,
    })?)
}

async fn remember_ice_ufrag(
    generations: &tokio::sync::RwLock<HashMap<String, u64>>,
    sdp: &str,
    generation: u64,
) {
    let Some(ufrag) = sdp
        .lines()
        .find_map(|line| line.trim().strip_prefix("a=ice-ufrag:"))
        .filter(|value| !value.is_empty() && value.len() <= 256)
    else {
        return;
    };
    generations
        .write()
        .await
        .insert(ufrag.to_owned(), generation);
}

fn supported_version(version: u8) -> bool {
    (MIN_SUPPORTED_PROTOCOL_VERSION..=PROTOCOL_VERSION).contains(&version)
}

const FEEDBACK_SUMMARY_INTERVAL: Duration = Duration::from_secs(10);

/// Viewer RTCP feedback folded into one info line per interval: per-packet NACK and REMB
/// lines would otherwise crowd everything else out of the diagnostics log tail.
#[derive(Debug, Default, PartialEq)]
struct FeedbackSummary {
    nacks: u64,
    nack_pairs: u64,
    keyframe_requests: u64,
    remb_min_kbps: Option<u32>,
    remb_last_kbps: Option<u32>,
    since: Option<Instant>,
}

impl FeedbackSummary {
    fn record_remb(&mut self, kbps: u32) {
        self.remb_min_kbps = Some(self.remb_min_kbps.map_or(kbps, |min| min.min(kbps)));
        self.remb_last_kbps = Some(kbps);
    }

    fn take_due(&mut self, now: Instant) -> Option<Self> {
        let since = *self.since.get_or_insert(now);
        if now.duration_since(since) < FEEDBACK_SUMMARY_INTERVAL {
            return None;
        }
        let summary = std::mem::take(self);
        self.since = Some(now);
        (summary.nacks > 0 || summary.keyframe_requests > 0 || summary.remb_last_kbps.is_some())
            .then_some(summary)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn feedback_summary_reports_once_per_interval() {
        let start = std::time::Instant::now();
        let mut feedback = FeedbackSummary::default();
        assert_eq!(feedback.take_due(start), None);
        feedback.nacks = 3;
        feedback.nack_pairs = 5;
        feedback.record_remb(9_000);
        feedback.record_remb(7_000);
        feedback.record_remb(8_000);
        assert_eq!(feedback.take_due(start + Duration::from_secs(5)), None);
        let summary = feedback
            .take_due(start + FEEDBACK_SUMMARY_INTERVAL)
            .expect("due");
        assert_eq!(
            (
                summary.nacks,
                summary.nack_pairs,
                summary.remb_min_kbps,
                summary.remb_last_kbps
            ),
            (3, 5, Some(7_000), Some(8_000))
        );
        assert_eq!(
            feedback.take_due(start + FEEDBACK_SUMMARY_INTERVAL * 2),
            None
        );
    }

    use super::*;
    use proptest::prelude::*;
    use serde_json::Value;
    use tokio::time::{Duration, Instant, timeout};
    use webrtc::peer_connection::offer_answer_options::RTCOfferOptions;
    use webrtc::rtp_transceiver::{
        RTCRtpTransceiverInit, rtp_codec::RTPCodecType,
        rtp_transceiver_direction::RTCRtpTransceiverDirection,
    };

    #[test]
    fn websocket_ice_keeps_tailnet_ipv4_and_loopback_only() {
        assert!(websocket_ice_ip_allowed(
            "100.102.202.1".parse().unwrap(),
            false
        ));
        assert!(!websocket_ice_ip_allowed(
            "fd7a:115c:a1e0::6139:ca02".parse().unwrap(),
            false
        ));
        assert!(!websocket_ice_ip_allowed(
            "192.168.1.20".parse().unwrap(),
            false
        ));
        assert!(websocket_ice_ip_allowed("127.0.0.1".parse().unwrap(), true));
        assert!(websocket_ice_ip_allowed("::1".parse().unwrap(), true));
        assert!(!websocket_ice_ip_allowed(
            "127.0.0.1".parse().unwrap(),
            false
        ));
        assert_eq!(classify_candidate_address("100.102.202.1"), "tailnet-v4");
        assert_eq!(
            classify_candidate_address("fd7a:115c:a1e0::6139:ca02"),
            "tailnet-v6"
        );
        assert_eq!(classify_candidate_address("192.168.1.20"), "v4");
        assert_eq!(classify_candidate_address("fe80::1"), "v6");
        assert_eq!(classify_candidate_address("127.0.0.1"), "loopback");
        assert_eq!(classify_candidate_address("host.local"), "mdns");
    }

    #[test]
    fn parses_audio_enabled_control() {
        assert_eq!(parse_audio_enabled(&[9, 0]), Some(false));
        assert_eq!(parse_audio_enabled(&[9, 1]), Some(true));
        assert_eq!(
            parse_audio_enabled(br#"{"type":"audio","enabled":true}"#),
            None
        );
        assert_eq!(parse_audio_enabled(&[9]), None);
    }

    #[test]
    fn video_replay_snapshot_shares_keyframe_allocations_and_drops_deltas() {
        let mut replay = VideoReplay::default();
        let idr = Bytes::from(vec![1, 2, 3, 4]);
        let delta = Bytes::from(vec![5, 6, 7]);
        replay.push(crate::codec::VideoCodec::H264, true, 0, 1, idr.clone());
        replay.push(crate::codec::VideoCodec::H264, false, 0, 1, delta);

        let idr_replay = replay
            .snapshot(crate::codec::VideoCodec::H264)
            .expect("complete replay window");
        assert_eq!(idr_replay.len(), 1);
        assert_eq!(idr_replay[0].as_ptr(), idr.as_ptr());
        assert_eq!(idr_replay[0].len(), idr.len());
    }

    #[test]
    fn video_replay_requires_complete_keyframe_and_resets_at_next_idr() {
        let mut replay = VideoReplay::default();
        assert!(replay.seed(
            crate::codec::VideoCodec::H264,
            vec![Bytes::from_static(b"seed-idr")]
        ));
        assert!(!replay.seed(
            crate::codec::VideoCodec::H264,
            vec![Bytes::from_static(b"replacement")]
        ));
        assert_eq!(
            replay
                .snapshot(crate::codec::VideoCodec::H264)
                .unwrap()
                .len(),
            1
        );

        let mut replay = VideoReplay::default();
        replay.push(
            crate::codec::VideoCodec::H264,
            true,
            0,
            2,
            Bytes::from_static(b"first-half"),
        );
        assert!(replay.snapshot(crate::codec::VideoCodec::H264).is_none());
        replay.push(
            crate::codec::VideoCodec::H264,
            true,
            1,
            2,
            Bytes::from_static(b"second-half"),
        );
        assert_eq!(
            replay
                .snapshot(crate::codec::VideoCodec::H264)
                .unwrap()
                .len(),
            2
        );
        replay.push(
            crate::codec::VideoCodec::H264,
            false,
            0,
            1,
            Bytes::from_static(b"delta"),
        );
        assert_eq!(
            replay
                .snapshot(crate::codec::VideoCodec::H264)
                .unwrap()
                .len(),
            2
        );
        replay.push(
            crate::codec::VideoCodec::H264,
            true,
            0,
            1,
            Bytes::from_static(b"new-idr"),
        );
        assert_eq!(
            replay
                .snapshot(crate::codec::VideoCodec::H264)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn receiver_report_sample_converts_loss_rtt_and_remb() {
        let at = std::time::Instant::now();
        let report = super::ReceptionReport {
            ssrc: 42,
            fraction_lost: 64,
            last_sender_report: 100 * 65_536,
            delay: 65_536 / 2,
            ..Default::default()
        };
        let sample =
            super::reception_report_sample(&report, 42, Some(3_000), 101 * 65_536, at).unwrap();
        assert_eq!(sample.fraction_lost, 0.25);
        assert_eq!(sample.rtt, Some(std::time::Duration::from_millis(500)));
        assert_eq!(sample.remb_kbps, Some(3_000));
        assert_eq!(sample.at, at);
        assert!(super::reception_report_sample(&report, 43, None, 101 * 65_536, at).is_none());
    }

    #[test]
    fn receiver_report_sample_rejects_invalid_rtt_but_preserves_loss() {
        let at = std::time::Instant::now();
        for (last_sender_report, delay, now) in [
            (0, 0, 65_536),
            (2 * 65_536, 0, 65_536),
            (65_536, 2 * 65_536, 2 * 65_536),
            (65_536, 0, 65_536),
            (65_536, 0, 11 * 65_536 + 1),
        ] {
            let report = super::ReceptionReport {
                ssrc: 42,
                fraction_lost: 255,
                last_sender_report,
                delay,
                ..Default::default()
            };
            let sample = super::reception_report_sample(&report, 42, None, now, at).unwrap();
            assert!(sample.rtt.is_none());
            assert_eq!(sample.fraction_lost, 255.0 / 256.0);
            assert!(sample.remb_kbps.is_none());
        }
    }

    #[test]
    fn receiver_report_sample_handles_compact_ntp_wrap_and_rtt_boundaries() {
        let at = std::time::Instant::now();
        for (last_sender_report, delay, now, expected_ms) in [
            (u32::MAX - 65_535, 32_768, 0, 500),
            (65_536, 0, 11 * 65_536, 10_000),
        ] {
            let report = super::ReceptionReport {
                ssrc: 42,
                last_sender_report,
                delay,
                ..Default::default()
            };
            let sample = super::reception_report_sample(&report, 42, None, now, at).unwrap();
            assert_eq!(
                sample.rtt,
                Some(std::time::Duration::from_millis(expected_ms))
            );
            assert_eq!(sample.fraction_lost, 0.0);
        }
    }

    #[test]
    fn missing_feedback_and_zero_rtt_do_not_lower_the_initial_rate() {
        let start = std::time::Instant::now();
        let mut controller = crate::adaptive::RateController::new(24_000, 60);
        let initial = controller.decision();
        for second in 0..=30 {
            let at = start + Duration::from_secs(second);
            controller.update_sender(3_000.0, false, at);
            if second < 5 {
                assert_eq!(controller.decision(), initial);
                continue;
            }
            let (last_sender_report, ticks) = match second {
                5 => (0, 65_536),
                6 => (65_536, 0),
                _ => (65_536, 2_621),
            };
            let report = super::ReceptionReport {
                ssrc: 42,
                last_sender_report,
                ..Default::default()
            };
            let sample =
                super::reception_report_sample(&report, 42, None, 65_536 + ticks, at).unwrap();
            controller.observe(sample);
            assert!(controller.decision().bitrate_kbps >= initial.bitrate_kbps);
            assert_eq!(controller.decision().fps, initial.fps);
        }
    }

    #[test]
    fn rejects_cross_session_offer() {
        let value = r#"{"version":1,"sessionId":"other","sequence":0,"sender":"controller","sentAt":1,"payload":{"type":"offer","sdp":"v=0"}}"#;
        assert!(parse_offer(value, "expected").is_err());
    }

    #[test]
    fn accepts_initial_generation_and_rejects_missing_timestamp_offer() {
        let nonzero_sequence = r#"{"version":1,"sessionId":"session","sequence":7,"sender":"controller","sentAt":1,"payload":{"type":"offer","sdp":"v=0"}}"#;
        let restart_generation = r#"{"version":2,"sessionId":"session","controllerEpoch":"controller-a","generation":1,"sequence":0,"sender":"controller","sentAt":1,"payload":{"type":"offer","sdp":"v=0"}}"#;
        let missing_timestamp = r#"{"version":1,"sessionId":"session","sequence":0,"sender":"controller","sentAt":0,"payload":{"type":"offer","sdp":"v=0"}}"#;
        assert!(parse_offer(nonzero_sequence, "session").is_ok());
        assert!(parse_offer(restart_generation, "session").is_ok());
        assert_eq!(
            offer_generation_and_epoch(restart_generation, "session").unwrap(),
            (1, "controller-a".to_owned())
        );
        assert!(parse_offer(missing_timestamp, "session").is_err());
    }

    #[test]
    fn does_not_mistake_candidate_text_for_an_offer() {
        let value = r#"{"version":1,"sessionId":"session","sequence":0,"sender":"controller","sentAt":1,"payload":{"type":"ice-candidate","candidate":"candidate with \\\"type\\\":\\\"offer\\\" text","sdpMid":"0","sdpMLineIndex":0}}"#;
        assert!(!is_offer_for_session(value, "session"));
    }

    #[test]
    fn serializes_host_identity() {
        let value = serialize("session", 3, OutgoingPayload::IceComplete).unwrap();
        assert!(value.contains(r#""sender":"host""#));
        assert!(value.contains(r#""sequence":3"#));
    }

    #[tokio::test]
    async fn terminal_signal_retries_after_normal_publication_is_closed() {
        let (signals_tx, mut signals_rx) = tokio::sync::mpsc::unbounded_channel();
        let publisher = SignalPublisher::flaky_test(signals_tx, Arc::new(AtomicU64::new(1)));
        publisher
            .send_terminal("session", 9, "terminal")
            .await
            .expect("terminal publication should retry once");
        let signal = signals_rx
            .recv()
            .await
            .expect("terminal signal should arrive");
        assert_eq!(signal.session_id, "session");
        assert_eq!(signal.sequence, 9);
        assert_eq!(signal.envelope, "terminal");
    }

    #[test]
    fn serializes_bounded_terminal_negotiation_reason() {
        let value = serialize(
            "session",
            0,
            OutgoingPayload::End {
                reason: "agent could not initialize the remote desktop session".to_owned(),
            },
        )
        .unwrap();
        let envelope: Value = serde_json::from_str(&value).unwrap();
        assert_eq!(envelope["sequence"], 0);
        assert_eq!(envelope["payload"]["type"], "end");
        assert_eq!(
            envelope["payload"]["reason"],
            "agent could not initialize the remote desktop session"
        );
    }

    #[test]
    fn serializes_terminal_media_status() {
        let value = serialize(
            "session",
            4,
            OutgoingPayload::End {
                reason: "media pipeline failed".to_owned(),
            },
        )
        .unwrap();
        assert!(value.contains(r#""type":"end""#));
        assert!(value.contains(r#""reason":"media pipeline failed""#));
    }

    #[tokio::test]
    async fn bounds_control_queue_memory_and_work() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let sender = InputSender::Reliable(sender);
        assert_eq!(
            admit_input_message(&sender, Bytes::from(vec![0; MAX_CONTROL_MESSAGE_BYTES])).await,
            InputAdmission::Accepted
        );
        let pending = admit_input_message(&sender, Bytes::from_static(&[1]));
        tokio::pin!(pending);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut pending)
                .await
                .is_err()
        );
        assert_eq!(
            receiver.try_recv().unwrap().len(),
            MAX_CONTROL_MESSAGE_BYTES
        );
        assert_eq!(pending.await, InputAdmission::Accepted);
        assert_eq!(receiver.recv().await.unwrap(), vec![1]);
        assert_eq!(
            admit_input_message(&sender, Bytes::from(vec![0; MAX_CONTROL_MESSAGE_BYTES + 1])).await,
            InputAdmission::Oversized
        );
        drop(receiver);
        assert_eq!(
            admit_input_message(&sender, Bytes::from_static(&[0])).await,
            InputAdmission::Closed
        );
    }

    #[tokio::test]
    async fn reliable_key_and_text_bursts_arrive_in_order_without_pacing() {
        let (sender, receiver) = tokio::sync::mpsc::channel(RELIABLE_CONTROL_QUEUE_CAPACITY);
        let sender = InputSender::Reliable(sender);
        let mut receiver = InputReceiver::Reliable(receiver);
        let events: Vec<_> = (0..3000).map(|index| {
            let event = match index % 3 {
                0 => serde_json::json!({"type":"key", "action":"down", "code":"KeyA", "key":"a", "repeat":false, "sequence":index}),
                1 => serde_json::json!({"type":"key", "action":"up", "code":"KeyA", "key":"a", "repeat":false, "sequence":index}),
                _ => serde_json::json!({"type":"text", "text":format!("commit-{index}-日本語"), "sequence":index}),
            };
            serde_json::to_vec(&event).unwrap()
        }).collect();
        for event in &events[..1000] {
            assert_eq!(
                admit_input_message(&sender, Bytes::from(event.clone())).await,
                InputAdmission::Accepted
            );
        }
        let expected = events.clone();
        let producer = tokio::spawn(async move {
            for event in &events[1000..] {
                assert_eq!(
                    admit_input_message(&sender, Bytes::from(event.clone())).await,
                    InputAdmission::Accepted
                );
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            for event in expected {
                assert_eq!(receiver.recv().await.unwrap(), event);
            }
            producer.await.unwrap();
            assert!(receiver.recv().await.is_none());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn saturated_gamepad_queue_delivers_the_final_release() {
        let (sender, receiver) = motion_channel();
        let sender = InputSender::Motion(Box::new(sender));
        let mut receiver = InputReceiver::Motion(Box::new(receiver));
        for _ in 0..GAMEPAD_QUEUE_CAPACITY {
            assert_eq!(
                admit_input_message(&sender, Bytes::from_static(&[12, 1])).await,
                InputAdmission::Accepted
            );
        }
        let (admission, reports) = tokio::join!(
            admit_input_message(&sender, Bytes::from_static(&[12, 0])),
            async {
                let mut reports = Vec::new();
                for _ in 0..=GAMEPAD_QUEUE_CAPACITY {
                    reports.push(receiver.recv().await.unwrap());
                }
                reports
            }
        );
        assert_eq!(admission, InputAdmission::Accepted);
        assert_eq!(reports.last().unwrap().as_ref(), &[12, 0]);
    }

    #[test]
    fn feedback_mailbox_retains_negotiation_and_latest_stop_under_congestion() {
        let mut state = GamepadFeedbackState::default();
        state.publish(vec![
            vec![19, 4, 0, 3, 0, 120, 0],
            vec![19, 4, 0, 3, 1, 120, 0],
        ]);
        for amplitude in 0..100_u8 {
            state.publish(vec![vec![19, 1, 0, 6, amplitude, 0, 0, 0, 0, 0]]);
        }
        let stop = vec![19, 1, 0, 6, 0, 0, 0, 0, 0, 0];
        state.publish(vec![stop.clone()]);
        assert_eq!(state.messages.len(), 3);
        assert_eq!(state.messages[&(0, 1, 0)].1.as_ref(), stop.as_slice());
        assert_eq!(state.messages[&(0, 4, 0)].1[5], 120);
        assert_eq!(state.messages[&(0, 4, 1)].1[5], 120);
        let revision = state.messages[&(0, 1, 0)].0;
        state.publish(vec![stop]);
        assert_ne!(state.messages[&(0, 1, 0)].0, revision);
    }

    #[tokio::test]
    async fn pointer_motion_is_coalesced_to_the_latest_event() {
        let (sender, receiver) = motion_channel();
        let sender = InputSender::Motion(Box::new(sender));
        let mut receiver = InputReceiver::Motion(Box::new(receiver));
        for index in 0_u32..500 {
            assert_eq!(
                admit_input_message(&sender, Bytes::from(index.to_be_bytes().to_vec())).await,
                InputAdmission::Accepted
            );
        }
        assert_eq!(
            receiver.recv().await.unwrap().as_ref(),
            499_u32.to_be_bytes()
        );
    }

    #[tokio::test]
    async fn extended_gamepad_motion_coalesces_per_controller_slot() {
        let (sender, receiver) = motion_channel();
        let sender = InputSender::Motion(Box::new(sender));
        let mut receiver = InputReceiver::Motion(Box::new(receiver));
        let touch = |slot: u8, x: u8| Bytes::from(vec![16, slot, 0, 1, x, 0, 0, 0]);
        for message in [touch(0, 1), touch(1, 2), touch(0, 3)] {
            assert_eq!(
                admit_input_message(&sender, message).await,
                InputAdmission::Accepted
            );
        }
        let mut delivered = [
            receiver.recv().await.unwrap().to_vec(),
            receiver.recv().await.unwrap().to_vec(),
        ];
        delivered.sort();
        assert_eq!(
            delivered,
            [vec![16, 0, 0, 1, 3, 0, 0, 0], vec![16, 1, 0, 1, 2, 0, 0, 0]]
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), receiver.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn gamepad_snapshots_and_pointer_motion_coalesce_in_separate_slots() {
        let (sender, receiver) = motion_channel();
        let sender = InputSender::Motion(Box::new(sender));
        let mut receiver = InputReceiver::Motion(Box::new(receiver));
        let pointer = |x: u32| {
            let x = x.min(65535) as u16;
            vec![1, x as u8, (x >> 8) as u8, 0, 0]
        };
        let gamepad = |x: u32| {
            let x = x.min(32767) as u16;
            vec![
                2,
                1,
                0,
                0,
                0,
                0,
                0,
                x as u8,
                (x >> 8) as u8,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            ]
        };
        // Each viewer frame sends its pointer move just before the frame's gamepad poll.
        for frame in 1_u32..=GAMEPAD_QUEUE_CAPACITY as u32 {
            for message in [pointer(frame), gamepad(frame)] {
                assert_eq!(
                    admit_input_message(&sender, Bytes::from(message)).await,
                    InputAdmission::Accepted
                );
            }
        }
        let mut delivered = vec![
            receiver.recv().await.unwrap().to_vec(),
            receiver.recv().await.unwrap().to_vec(),
        ];
        delivered.sort();
        assert_eq!(
            delivered,
            [pointer(GAMEPAD_QUEUE_CAPACITY as u32), gamepad(1)]
        );
        assert_eq!(receiver.recv().await.unwrap().to_vec(), gamepad(2));
        assert_eq!(receiver.recv().await.unwrap().to_vec(), gamepad(3));
    }

    #[tokio::test]
    async fn extended_touch_and_motion_use_independent_coalescing_lanes() {
        let (sender, receiver) = motion_channel();
        let sender = InputSender::Motion(Box::new(sender));
        let mut receiver = InputReceiver::Motion(Box::new(receiver));
        let touch0 = Bytes::from_static(&[16, 0, 0, 1, 0, 2, 0]);
        let touch1 = Bytes::from_static(&[16, 0, 1, 3, 0, 4, 0]);
        let gyro = Bytes::from_static(&[17, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let accel = Bytes::from_static(&[17, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        for message in [touch0.clone(), touch1.clone(), gyro.clone(), accel.clone()] {
            assert_eq!(
                admit_input_message(&sender, message).await,
                InputAdmission::Accepted
            );
        }
        let mut delivered = Vec::new();
        for _ in 0..4 {
            delivered.push(receiver.recv().await.unwrap());
        }
        delivered.sort();
        let mut expected = vec![touch0, touch1, gyro, accel];
        expected.sort();
        assert_eq!(delivered, expected);
    }

    proptest! {
        #[test]
        fn arbitrary_signaling_text_never_bypasses_offer_identity(
            version in any::<u8>(),
            sequence in any::<u64>(),
            sender in ".{0,32}",
            sent_at in any::<u64>(),
            session_id in ".{0,64}",
            expected_session in ".{0,64}",
            sdp in ".{0,2048}",
        ) {
            let envelope = serde_json::json!({
                "version": version,
                "sessionId": session_id,
                "sequence": sequence,
                "sender": sender,
                "sentAt": sent_at,
                "payload": {"type": "offer", "sdp": sdp},
            })
            .to_string();
            let accepted = parse_offer(&envelope, &expected_session).is_ok();
            let should_accept = supported_version(version)
                && session_id == expected_session
                && sender == "controller"
                && sent_at != 0
                && !sdp.is_empty();
            prop_assert_eq!(accepted, should_accept);
        }

        #[test]
        fn arbitrary_text_does_not_panic_the_signaling_parser(
            serialized in proptest::collection::vec(any::<u8>(), 0..4096),
            expected_session in ".{0,64}",
        ) {
            if let Ok(text) = std::str::from_utf8(&serialized) {
                let _ = is_offer_for_session(text, &expected_session);
            }
        }
    }

    #[tokio::test]
    async fn production_host_rejects_malformed_sdp() {
        let malformed_offer = serde_json::json!({
            "version": PROTOCOL_VERSION,
            "sessionId": "malformed-session",
            "sequence": 0,
            "sender": "controller",
            "sentAt": 1,
            "payload": {"type": "offer", "sdp": "not-an-sdp"},
        })
        .to_string();
        let (signals_tx, _signals_rx) = tokio::sync::mpsc::unbounded_channel();

        let result = HostPeer::answer_with_publisher(
            SignalPublisher::test(signals_tx),
            "malformed-session".to_owned(),
            &malformed_offer,
            Vec::new(),
            RTCIceTransportPolicy::All,
            "host-test".to_owned(),
            false,
            false,
            None,
            false,
        )
        .await;

        assert!(result.is_err(), "malformed SDP must not create a host peer");
    }

    async fn browser_style_offer(profiles: &[&str]) -> String {
        let mut media_engine = MediaEngine::default();
        media_engine
            .register_codec(
                RTCRtpCodecParameters {
                    capability: RTCRtpCodecCapability {
                        mime_type: MIME_TYPE_OPUS.to_owned(),
                        clock_rate: 48_000,
                        channels: 2,
                        sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                        ..Default::default()
                    },
                    payload_type: 111,
                    ..Default::default()
                },
                RTPCodecType::Audio,
            )
            .unwrap();
        media_engine
            .register_header_extension(
                RTCRtpHeaderExtensionCapability {
                    uri: "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay".to_owned(),
                },
                RTPCodecType::Video,
                None,
            )
            .unwrap();
        for (index, profile) in profiles.iter().enumerate() {
            media_engine
                .register_codec(
                    RTCRtpCodecParameters {
                        capability: RTCRtpCodecCapability {
                            mime_type: MIME_TYPE_H264.to_owned(),
                            clock_rate: 90_000,
                            channels: 0,
                            sdp_fmtp_line: format!(
                                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={profile}"
                            ),
                            rtcp_feedback: vec![
                                RTCPFeedback { typ: "goog-remb".into(), parameter: String::new() },
                                RTCPFeedback { typ: "ccm".into(), parameter: "fir".into() },
                            ],
                        },
                        payload_type: 96 + index as u8,
                        ..Default::default()
                    },
                    RTPCodecType::Video,
                )
                .unwrap();
        }
        let registry = register_default_interceptors(Registry::new(), &mut media_engine).unwrap();
        let controller = APIBuilder::new()
            .with_media_engine(media_engine)
            .with_interceptor_registry(registry)
            .build()
            .new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap();
        controller
            .add_transceiver_from_kind(
                RTPCodecType::Video,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    send_encodings: vec![],
                }),
            )
            .await
            .unwrap();
        controller
            .add_transceiver_from_kind(
                RTPCodecType::Audio,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    send_encodings: vec![],
                }),
            )
            .await
            .unwrap();
        let offer = controller.create_offer(None).await.unwrap();
        controller.set_local_description(offer).await.unwrap();
        let sdp = controller
            .local_description()
            .await
            .expect("browser-style offer")
            .sdp;
        controller.close().await.unwrap();
        sdp
    }

    async fn answer_sdp_for_offer(offer_sdp: String) -> String {
        let session_id = "browser-profile-test";
        let serialized_offer = serde_json::json!({
            "version": PROTOCOL_VERSION,
            "sessionId": session_id,
            "controllerEpoch": "controller-test",
            "hostEpoch": "",
            "sequence": 0,
            "sender": "controller",
            "sentAt": 1,
            "payload": {"type": "offer", "sdp": offer_sdp},
        })
        .to_string();
        let (signals_tx, mut signals_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = HostPeer::answer_with_publisher(
            SignalPublisher::test(signals_tx),
            session_id.to_owned(),
            &serialized_offer,
            Vec::new(),
            RTCIceTransportPolicy::All,
            "host-test".to_owned(),
            false,
            false,
            None,
            false,
        )
        .await
        .unwrap();
        let signal = timeout(Duration::from_secs(3), signals_rx.recv())
            .await
            .unwrap()
            .expect("host answer signal");
        host.close().await.unwrap();
        let envelope: Value = serde_json::from_str(&signal.envelope).unwrap();
        assert_eq!(envelope["payload"]["type"].as_str(), Some("answer"));
        let answer = envelope["payload"]["sdp"].as_str().unwrap();
        assert_eq!(
            crate::codec::accepted_negotiation(answer, &host.negotiated).unwrap(),
            host.negotiated,
        );
        answer.to_owned()
    }

    fn h264_answer_profiles(answer_sdp: &str) -> Vec<String> {
        answer_sdp
            .lines()
            .filter_map(|line| line.strip_prefix("a=fmtp:"))
            .filter_map(|line| line.split_once("profile-level-id="))
            .map(|(_, rest)| rest[..6].to_ascii_lowercase())
            .collect()
    }

    async fn assert_browser_answer(profiles: &[&str], expected: &str) -> String {
        let answer = answer_sdp_for_offer(browser_style_offer(profiles).await).await;
        let accepted = h264_answer_profiles(&answer);
        assert_eq!(accepted, vec![expected.to_owned()], "answer SDP: {answer}");
        let video_payloads = answer
            .lines()
            .find(|line| line.starts_with("m=video "))
            .unwrap();
        let payloads: Vec<_> = video_payloads.split_whitespace().skip(3).collect();
        assert_eq!(payloads.len(), 1, "answer SDP: {answer}");
        let pt = payloads[0];
        for feedback in ["nack", "nack pli", "goog-remb", "ccm fir", "transport-cc"] {
            assert!(
                answer
                    .lines()
                    .any(|line| line == format!("a=rtcp-fb:{pt} {feedback}")),
                "missing {feedback}: {answer}"
            );
        }
        assert!(answer.contains("a=rtpmap:111 opus/48000/2"), "{answer}");
        assert!(answer.contains("minptime=10;useinbandfec=1"), "{answer}");
        assert!(
            answer.contains("http://www.webrtc.org/experiments/rtp-hdrext/playout-delay"),
            "{answer}"
        );
        assert!(
            answer.contains(
                "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01"
            ),
            "{answer}"
        );
        answer
    }

    #[tokio::test]
    async fn chrome_constrained_high_offer_answers_high_not_baseline() {
        assert_browser_answer(&["42e01f", "4d001f", "640c1f"], "640c1f").await;
    }

    #[tokio::test]
    async fn firefox_main_offer_answers_unconstrained_main() {
        assert_browser_answer(&["42e01f", "4d001f"], "4d001f").await;
    }

    #[tokio::test]
    async fn firefox_constrained_main_is_baseline_and_never_cabac() {
        let answer = assert_browser_answer(&["42e01f", "4de01f"], "42e01f").await;
        let accepted = crate::codec::accepted_negotiation(
            &answer,
            &crate::codec::negotiate(
                &browser_style_offer(&["42e01f", "4de01f"]).await,
                &[VideoCodec::H264],
                crate::config::CodecPreference::Auto,
            ),
        )
        .unwrap();
        assert_eq!(accepted.h264_profile, crate::codec::H264Profile::Baseline);
        assert!(!accepted.h264_profile.allows_cabac());
    }

    #[tokio::test]
    async fn safari_constrained_high_offer_answers_high_not_baseline() {
        assert_browser_answer(&["42e01f", "640c1f"], "640c1f").await;
    }

    #[tokio::test]
    async fn multiple_high_levels_answer_only_the_selected_payload() {
        assert_browser_answer(
            &["42e01f", "640028", "640029", "64002a", "640033"],
            "640028",
        )
        .await;
    }

    #[tokio::test]
    async fn constrained_main_only_offer_keeps_its_payload_and_disables_cabac() {
        assert_browser_answer(&["4de01f"], "4de01f").await;
    }

    #[tokio::test]
    async fn production_host_peer_connects_to_a_real_controller_peer() {
        // Offer Main alone so this connection and ICE restart exercise Main, while
        // the browser tests above cover preference for High when it is also offered.
        let main = crate::codec::negotiate(
            "m=video 9 RTP 116\r\na=rtpmap:116 H264/90000\r\na=fmtp:116 packetization-mode=1;profile-level-id=4d001f\r\n",
            &[VideoCodec::H264],
            crate::config::CodecPreference::Auto,
        );
        let mut media_engine = media_engine_for_negotiated(&main).unwrap();
        media_engine
            .register_codec(
                RTCRtpCodecParameters {
                    capability: RTCRtpCodecCapability {
                        mime_type: MIME_TYPE_H264.to_owned(),
                        clock_rate: 90_000,
                        sdp_fmtp_line:
                            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=4d002a"
                                .to_owned(),
                        ..Default::default()
                    },
                    payload_type: 117,
                    ..Default::default()
                },
                RTPCodecType::Video,
            )
            .unwrap();
        let registry = register_default_interceptors(Registry::new(), &mut media_engine).unwrap();
        let controller = Arc::new(
            APIBuilder::new()
                .with_media_engine(media_engine)
                .with_interceptor_registry(registry)
                .build()
                .new_peer_connection(RTCConfiguration::default())
                .await
                .unwrap(),
        );
        controller
            .add_transceiver_from_kind(
                RTPCodecType::Video,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    send_encodings: vec![],
                }),
            )
            .await
            .unwrap();
        let control = controller
            .create_data_channel("nanoctl.control.v1", None)
            .await
            .unwrap();
        let opened = Arc::new(tokio::sync::Notify::new());
        control.on_open({
            let opened = opened.clone();
            Box::new(move || {
                let opened = opened.clone();
                Box::pin(async move {
                    opened.notify_one();
                })
            })
        });

        let offer = controller.create_offer(None).await.unwrap();
        controller.set_local_description(offer).await.unwrap();
        let mut gathering_complete = controller.gathering_complete_promise().await;
        let _ = gathering_complete.recv().await;
        let offer = controller.local_description().await.unwrap();
        let session_id = "integration-session";
        let serialized_offer = serde_json::json!({
            "version": PROTOCOL_VERSION,
            "sessionId": session_id,
            "controllerEpoch": "controller-test",
            "hostEpoch": "",
            "sequence": 0,
            "sender": "controller",
            "sentAt": 1,
            "payload": {"type": "offer", "sdp": offer.sdp},
        })
        .to_string();

        let (signals_tx, mut signals_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = HostPeer::answer_with_publisher(
            SignalPublisher::test(signals_tx),
            session_id.to_owned(),
            &serialized_offer,
            Vec::new(),
            RTCIceTransportPolicy::All,
            "host-test".to_owned(),
            false,
            false,
            None,
            false,
        )
        .await
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut answer_applied = false;
        let mut answer_sdp = None;
        let mut first_signal = true;
        while Instant::now() < deadline
            && (controller.connection_state() != RTCPeerConnectionState::Connected
                || !answer_applied)
        {
            let Some(signal) = timeout(Duration::from_millis(250), signals_rx.recv())
                .await
                .ok()
                .flatten()
            else {
                continue;
            };
            assert_eq!(signal.session_id, session_id);
            let envelope: Value = serde_json::from_str(&signal.envelope).unwrap();
            assert_eq!(envelope["sequence"].as_u64(), Some(signal.sequence));
            if first_signal {
                assert_eq!(envelope["payload"]["type"].as_str(), Some("answer"));
                first_signal = false;
            }
            match envelope["payload"]["type"].as_str() {
                Some("answer") => {
                    assert!(signal.sequence > 0);
                    let sdp = envelope["payload"]["sdp"].as_str().unwrap().to_owned();
                    answer_sdp = Some(sdp.clone());
                    controller
                        .set_remote_description(RTCSessionDescription::answer(sdp).unwrap())
                        .await
                        .unwrap();
                    answer_applied = true;
                }
                Some("ice-candidate") => {
                    controller
                        .add_ice_candidate(RTCIceCandidateInit {
                            candidate: envelope["payload"]["candidate"]
                                .as_str()
                                .unwrap()
                                .to_owned(),
                            sdp_mid: envelope["payload"]["sdpMid"].as_str().map(str::to_owned),
                            sdp_mline_index: envelope["payload"]["sdpMLineIndex"]
                                .as_u64()
                                .map(|value| value as u16),
                            username_fragment: None,
                        })
                        .await
                        .unwrap();
                }
                Some("ice-complete") => {}
                other => panic!("unexpected host signal: {other:?}"),
            }
        }

        assert!(answer_applied, "host did not publish its SDP answer");
        let answer_sdp = answer_sdp.expect("answer sdp was captured");
        assert!(
            answer_sdp.contains("a=fmtp:116") && answer_sdp.contains("4d00"),
            "host answer must keep the offered Main H.264 payload: {answer_sdp}"
        );
        assert_eq!(
            controller.connection_state(),
            RTCPeerConnectionState::Connected
        );
        timeout(Duration::from_secs(3), opened.notified())
            .await
            .expect("negotiated control channel did not open");

        let malformed_candidate = serde_json::json!({
            "version": PROTOCOL_VERSION,
            "sessionId": session_id,
            "controllerEpoch": "controller-test",
            "hostEpoch": "",
            "sequence": 1,
            "sender": "controller",
            "sentAt": 2,
            "payload": {
                "type": "ice-candidate",
                "candidate": "",
                "sdpMid": "0",
                "sdpMLineIndex": 0,
            },
        })
        .to_string();
        assert!(
            host.add_signal(&malformed_candidate, session_id, 1)
                .await
                .is_err(),
            "malformed ICE candidate must be rejected"
        );

        while signals_rx.try_recv().is_ok() {}
        let initial_remote_sdp = controller.remote_description().await.unwrap().sdp;
        let restart_offer = controller
            .create_offer(Some(RTCOfferOptions {
                ice_restart: true,
                ..Default::default()
            }))
            .await
            .unwrap();
        controller
            .set_local_description(restart_offer)
            .await
            .unwrap();
        let mut restart_gathering_complete = controller.gathering_complete_promise().await;
        let _ = restart_gathering_complete.recv().await;
        let restart_offer = controller.local_description().await.unwrap();
        let restart_envelope = serde_json::json!({
            "version": PROTOCOL_VERSION,
            "sessionId": session_id,
            "controllerEpoch": "controller-test",
            "hostEpoch": "",
            "generation": 1,
            "sequence": 2,
            "sender": "controller",
            "sentAt": 3,
            "payload": {"type": "offer", "sdp": restart_offer.sdp},
        })
        .to_string();
        assert!(
            host.add_signal(&restart_envelope, session_id, 2)
                .await
                .unwrap()
        );

        let restart_deadline = Instant::now() + Duration::from_secs(10);
        let mut restart_answer_applied = false;
        let mut pending_candidates = Vec::new();
        while Instant::now() < restart_deadline && !restart_answer_applied {
            let Some(signal) = timeout(Duration::from_millis(250), signals_rx.recv())
                .await
                .ok()
                .flatten()
            else {
                continue;
            };
            let envelope: Value = serde_json::from_str(&signal.envelope).unwrap();
            match envelope["payload"]["type"].as_str() {
                Some("answer") if signal.sequence > 0 => {
                    let sdp = envelope["payload"]["sdp"].as_str().unwrap().to_owned();
                    assert_ne!(sdp, initial_remote_sdp);
                    assert_eq!(
                        sdp.lines().find(|line| line.starts_with("m=video ")),
                        Some("m=video 9 UDP/TLS/RTP/SAVPF 116"),
                        "ICE restart must keep the selected payload: {sdp}",
                    );
                    controller
                        .set_remote_description(RTCSessionDescription::answer(sdp).unwrap())
                        .await
                        .unwrap();
                    restart_answer_applied = true;
                }
                Some("ice-candidate") => pending_candidates.push(envelope),
                Some("ice-complete") => {}
                Some("answer") => {}
                other => panic!("unexpected host restart signal: {other:?}"),
            }
        }
        assert!(
            restart_answer_applied,
            "host did not publish an ICE restart answer"
        );
        for envelope in pending_candidates {
            controller
                .add_ice_candidate(RTCIceCandidateInit {
                    candidate: envelope["payload"]["candidate"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                    sdp_mid: envelope["payload"]["sdpMid"].as_str().map(str::to_owned),
                    sdp_mline_index: envelope["payload"]["sdpMLineIndex"]
                        .as_u64()
                        .map(|value| value as u16),
                    username_fragment: None,
                })
                .await
                .unwrap();
        }
        timeout(Duration::from_secs(10), async {
            while controller.connection_state() != RTCPeerConnectionState::Connected {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("controller did not reconnect after ICE restart");

        let weak_peer = Arc::downgrade(&host.peer);
        let weak_video = Arc::downgrade(&host.video);
        host.close().await.unwrap();
        controller.close().await.unwrap();
        drop(host);
        timeout(Duration::from_secs(2), async {
            while weak_peer.strong_count() != 0 || weak_video.strong_count() != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("closed host peer and video track must be released");
    }
}
