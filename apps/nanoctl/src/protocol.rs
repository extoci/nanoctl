// The serde wire schema intentionally retains fields the app does not render yet.
#![allow(dead_code)]

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Clone, Debug)]
pub struct Endpoint {
    pub base: Url,
    pub socket: Url,
    pub origin: String,
}

impl Endpoint {
    pub fn parse(input: &str, allow_loopback_http: bool) -> Result<Self> {
        let text = input.trim();
        let with_scheme = if text.contains("://") {
            text.to_string()
        } else {
            format!("https://{text}")
        };
        let mut url = Url::parse(&with_scheme)
            .context("Enter an HTTPS host address, optionally with a port")?;
        if url.username() != ""
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || (url.path() != "/" && !url.path().is_empty())
        {
            bail!("Enter an HTTPS host address, optionally with a port");
        }
        let host = url.host_str().unwrap_or_default();
        let loopback = host == "localhost" || host == "::1" || host.starts_with("127.");
        if url.scheme() != "https" && !(allow_loopback_http && url.scheme() == "http" && loopback) {
            bail!("Enter an HTTPS host address, optionally with a port");
        }
        // URL normalizes an explicit HTTPS port 443 away. Only default an omitted port.
        let explicit_port = text
            .trim_end_matches('/')
            .rsplit_once(':')
            .is_some_and(|(_, port)| port.parse::<u16>().is_ok());
        if !explicit_port {
            url.set_port(Some(7337))
                .map_err(|_| anyhow::anyhow!("Invalid port"))?;
        }
        url.set_path("");
        let mut socket = url.clone();
        socket
            .set_scheme(if url.scheme() == "https" { "wss" } else { "ws" })
            .map_err(|_| anyhow::anyhow!("Invalid WebSocket address"))?;
        socket.set_path("/v1/connect");
        Ok(Self {
            origin: url.as_str().trim_end_matches('/').to_string(),
            base: url,
            socket,
        })
    }

    pub fn key(&self) -> String {
        self.base.as_str().trim_end_matches('/').to_string()
    }
}

// These DTOs retain the server's camelCase names and fields not yet shown in the UI.
#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code, non_snake_case)]
pub struct DisplayInfo {
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub scaleFactor: Option<f64>,
    #[serde(default)]
    pub primary: Option<bool>,
}
#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code, non_snake_case)]
pub struct AudioOutput {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub isDefault: Option<bool>,
}
#[derive(Clone, Debug, Deserialize, Default)]
#[allow(dead_code, non_snake_case)]
pub struct Capabilities {
    pub protocolVersion: u8,
    #[serde(default)]
    pub route: bool,
    #[serde(default)]
    pub codecs: Vec<String>,
    #[serde(default)]
    pub systemAudio: Option<bool>,
    #[serde(default)]
    pub audioOutputs: Option<Vec<AudioOutput>>,
    #[serde(default)]
    pub clipboard: Option<bool>,
    #[serde(default)]
    pub input: Option<bool>,
    #[serde(default)]
    pub remoteInput: Option<bool>,
    #[serde(default)]
    pub binaryInput: Option<bool>,
    #[serde(default)]
    pub binaryWebSocketInput: Option<bool>,
    #[serde(default)]
    pub sequencedInput: Option<bool>,
    #[serde(default)]
    pub sequencedInputRecovery: Option<bool>,
    #[serde(default)]
    pub sequencedWheelInput: Option<bool>,
    #[serde(default)]
    pub gamepad: Option<bool>,
    #[serde(default)]
    pub liveRecording: Option<bool>,
    #[serde(default)]
    pub bypassLimits: Option<bool>,
    /// Whether it takes a mouse's back and forward buttons.
    #[serde(default)]
    pub mouseSideButtons: Option<bool>,
    #[serde(default)]
    pub directConnection: Option<bool>,
    /// Labs switched on at the host.
    #[serde(default)]
    pub labs: Vec<String>,
    #[serde(default)]
    pub savedRecordings: Option<bool>,
    #[serde(default)]
    pub displays: Vec<DisplayInfo>,
}
#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code, non_snake_case)]
pub struct ViewerInfo {
    pub mayControl: bool,
}
#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code, non_snake_case)]
pub struct HostInfo {
    pub hostName: String,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub displays: Option<Vec<DisplayInfo>>,
    pub remoteInput: bool,
    #[serde(default, rename = "udpTransport")]
    pub udp_transport: Option<bool>,
    pub viewer: ViewerInfo,
    pub capabilities: Capabilities,
}
impl HostInfo {
    pub fn display_list(&self) -> &[DisplayInfo] {
        self.displays
            .as_deref()
            .unwrap_or(&self.capabilities.displays)
    }
    pub fn audio_available(&self) -> bool {
        self.capabilities.systemAudio == Some(true) || self.capabilities.audioOutputs.is_some()
    }
    pub fn supports_udp(&self) -> bool {
        self.udp_transport == Some(true)
    }
}

#[derive(Debug, Deserialize)]
#[allow(dead_code, non_snake_case)]
pub struct UdpReadyInfo {
    pub address: String,
    pub port: u16,
    pub token: String,
    pub codec: String,
    pub audio: bool,
    #[serde(default)]
    pub mtu: Option<u16>,
    #[serde(default, rename = "videoRepair")]
    pub video_repair: Option<bool>,
}

pub fn end_reason(reason: String, by: Option<String>) -> String {
    match by {
        Some(device) if reason == "replaced" => format!("replaced by {device}"),
        _ => reason,
    }
}

#[derive(Debug, Deserialize)]
pub struct CursorImage {
    pub width: u32,
    pub height: u32,
    pub hot: [u32; 2],
    pub rgba: String,
}

#[derive(Debug, Clone, Copy, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Route {
    Local,
    Direct,
    Relay,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
#[allow(dead_code, non_snake_case)]
pub enum ServerMessage {
    #[serde(rename = "hello")]
    Hello {
        sessionId: String,
        host: HostInfo,
        #[serde(default)]
        udp: Option<Box<UdpReadyInfo>>,
    },
    #[serde(rename = "route")]
    Route { route: Route },
    #[cfg(any(target_os = "macos", windows, test))]
    #[serde(rename = "direct-answer")]
    DirectAnswer(crate::direct::Answer),
    #[serde(rename = "udp-ready")]
    UdpReady {
        address: String,
        port: u16,
        token: String,
        codec: String,
        audio: bool,
        #[serde(default)]
        mtu: Option<u16>,
        #[serde(default, rename = "videoRepair")]
        video_repair: Option<bool>,
    },
    #[serde(rename = "udp-resumed")]
    UdpResumed {
        address: String,
        port: u16,
        token: String,
        codec: String,
        audio: bool,
        #[serde(default)]
        mtu: Option<u16>,
        #[serde(default, rename = "videoRepair")]
        video_repair: Option<bool>,
    },
    #[serde(rename = "clipboard")]
    Clipboard { text: String },
    /// The other computer copied a picture. It has to be fetched.
    #[serde(rename = "clipboard-image")]
    ClipboardImage {},
    #[serde(rename = "udp-feedback")]
    UdpFeedback { base64: String },
    #[serde(rename = "end")]
    End {
        reason: String,
        /// The device that took over, from hosts that say so.
        #[serde(default)]
        by: Option<String>,
    },
    #[serde(rename = "cursor")]
    Cursor {
        position: Option<[f32; 2]>,
        image: Option<CursorImage>,
    },
    #[serde(rename = "av1-encoder")]
    Av1Encoder { software: bool },
    #[serde(rename = "audio-outputs")]
    AudioOutputs {
        outputs: Vec<AudioOutput>,
        selectedId: Option<String>,
    },
    /// The host started or stopped `--dangerously-log-everything`. Hosts only say so when asked.
    #[serde(rename = "recording")]
    Recording {
        enabled: bool,
        #[serde(default)]
        recordingId: Option<u64>,
    },
}

pub fn encode_udp_start_json(
    codecs: &[&str],
    audio: bool,
    max_fps: Option<u32>,
    max_bitrate_kbps: Option<u32>,
) -> String {
    let mut message = serde_json::json!({
        "type": "udp-start",
        "codecs": codecs,
        "audio": audio,
    });
    if let Some(max_fps) = max_fps {
        message["maxFps"] = max_fps.into();
    }
    if let Some(max_bitrate_kbps) = max_bitrate_kbps {
        message["maxBitrateKbps"] = max_bitrate_kbps.into();
    }
    message.to_string()
}

pub fn encode_udp_control_json(bytes: &[u8]) -> String {
    serde_json::json!({
        "type": "udp-control",
        "base64": base64::engine::general_purpose::STANDARD.encode(bytes),
    })
    .to_string()
}

pub fn encode_clipboard_json(text: &str) -> String {
    serde_json::json!({
        "type": "clipboard",
        "text": text,
    })
    .to_string()
}

pub fn encode_select_audio_output_json(output_id: Option<&str>) -> String {
    serde_json::json!({
        "type": "select-audio-output",
        "outputId": output_id,
    })
    .to_string()
}

/// Asks the host to report recordings, and with `enabled` also to start or stop one.
pub fn encode_recording_json(enabled: Option<bool>) -> String {
    let mut message = serde_json::json!({ "type": "recording" });
    if let Some(enabled) = enabled {
        message["enabled"] = enabled.into();
    }
    message.to_string()
}

pub fn encode_end_json() -> String {
    serde_json::json!({ "type": "end" }).to_string()
}

pub const UDP_PROTO_VERSION: u8 = 1;
pub const UDP_HEADER_LEN: usize = 10;
pub const UDP_REPAIR_MAX_PARTS: usize = 256;
pub const UDP_CAP_VIDEO_FEC: u8 = 1 << 0;
/// Host startup media guarantees a connected keyframe without the legacy
/// post-handshake keyframe request.
pub const UDP_CAP_CONNECTED_KEYFRAME: u8 = 1 << 1;
pub const UDP_CAP_VIDEO_PROGRESS: u8 = 1 << 2;
pub const UDP_VIDEO_REQUEST_PROGRESS: u8 = 1 << 1;
pub const VIDEO_FRAGMENT_STRIDE: usize = 1160;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UdpPacketKind {
    Hello = 0x01,
    HelloAck = 0x02,
    Ping = 0x03,
    Pong = 0x04,
    Video = 0x10,
    Audio = 0x11,
    VideoFec = 0x12,
    Input = 0x20,
    KeyframeReq = 0x21,
    LinkStats = 0x22,
    GamepadFeedback = 0x23,
    VideoRepair = 0x24,
    RttReport = 0x25,
    GamepadHaptics = 0x26,
    VideoProgress = 0x27,
}

impl UdpPacketKind {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0x01 => Some(Self::Hello),
            0x02 => Some(Self::HelloAck),
            0x03 => Some(Self::Ping),
            0x04 => Some(Self::Pong),
            0x10 => Some(Self::Video),
            0x11 => Some(Self::Audio),
            0x12 => Some(Self::VideoFec),
            0x20 => Some(Self::Input),
            0x21 => Some(Self::KeyframeReq),
            0x22 => Some(Self::LinkStats),
            0x23 => Some(Self::GamepadFeedback),
            0x24 => Some(Self::VideoRepair),
            0x25 => Some(Self::RttReport),
            0x26 => Some(Self::GamepadHaptics),
            0x27 => Some(Self::VideoProgress),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UdpPacketHeader {
    pub kind: UdpPacketKind,
    pub flags: u8,
    pub token: u64,
}

pub fn parse_udp_token(token_hex: &str) -> Result<u64> {
    if token_hex.is_empty() || token_hex.len() > 16 {
        bail!("Invalid UDP session token length");
    }
    u64::from_str_radix(token_hex, 16).context("Invalid UDP session token")
}

pub fn encode_udp_packet(kind: UdpPacketKind, flags: u8, token: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(UDP_HEADER_LEN + payload.len());
    out.push((UDP_PROTO_VERSION << 6) | (kind as u8 & 0x3F));
    out.push(flags);
    out.extend_from_slice(&token.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn decode_udp_packet(bytes: &[u8]) -> Option<(UdpPacketHeader, &[u8])> {
    if bytes.len() < UDP_HEADER_LEN {
        return None;
    }
    if (bytes[0] >> 6) != UDP_PROTO_VERSION {
        return None;
    }
    let kind = UdpPacketKind::from_u8(bytes[0] & 0x3F)?;
    let flags = bytes[1];
    let token = u64::from_le_bytes(bytes[2..10].try_into().ok()?);
    Some((
        UdpPacketHeader { kind, flags, token },
        &bytes[UDP_HEADER_LEN..],
    ))
}

/// Only the opening keyframe requests receipts. Track a small reorder window
/// without waiting for the decoder or interfering with normal video repair.
#[derive(Default)]
pub struct VideoProgress {
    frame: Option<(u32, u16)>,
    confirmed: u16,
    received: u32,
}

impl VideoProgress {
    pub fn record(&mut self, video: &[u8]) -> Option<[u8; 6]> {
        let flags = *video.get(4)?;
        let header = if flags & 4 != 0 { 17 } else { 9 };
        if flags & !4 != 3 || video.len() != header + VIDEO_FRAGMENT_STRIDE {
            return None;
        }
        let seq = u32::from_le_bytes(video[..4].try_into().unwrap());
        let part = u16::from_le_bytes([video[5], video[6]]);
        let parts = u16::from_le_bytes([video[7], video[8]]);
        let offset = part.checked_sub(self.confirmed)?;
        if offset >= 32
            || part.saturating_add(1) >= parts
            || *self.frame.get_or_insert((seq, parts)) != (seq, parts)
        {
            return None;
        }
        self.received |= 1 << offset;
        let prefix = self.received.trailing_ones() / 5 * 5;
        if prefix == 0 {
            return None;
        }
        self.received >>= prefix;
        self.confirmed += prefix as u16;
        let mut receipt = [0; 6];
        receipt[..4].copy_from_slice(&seq.to_le_bytes());
        receipt[4..].copy_from_slice(&self.confirmed.to_le_bytes());
        Some(receipt)
    }
}

pub fn encode_link_stats(received: u32, lost: u32, rtt_ms: u16) -> [u8; 10] {
    let mut out = [0u8; 10];
    out[0..4].copy_from_slice(&received.to_le_bytes());
    out[4..8].copy_from_slice(&lost.to_le_bytes());
    out[8..10].copy_from_slice(&rtt_ms.to_le_bytes());
    out
}

pub fn encode_rtt_report(rtt_ms: u16) -> [u8; 2] {
    rtt_ms.to_le_bytes()
}

pub fn encode_video_repair(seq: u32, missing_parts: &[u16]) -> Vec<u8> {
    let count = missing_parts.len().min(UDP_REPAIR_MAX_PARTS);
    let mut out = Vec::with_capacity(4 + count * 2);
    out.extend_from_slice(&seq.to_le_bytes());
    for &part in &missing_parts[..count] {
        out.extend_from_slice(&part.to_le_bytes());
    }
    out
}

pub fn decode_audio_payload(payload: &[u8]) -> Option<(u32, u32, &[u8])> {
    if payload.len() <= 8 {
        return None;
    }
    let seq = u32::from_le_bytes(payload[0..4].try_into().ok()?);
    let timestamp = u32::from_le_bytes(payload[4..8].try_into().ok()?);
    Some((seq, timestamp, &payload[8..]))
}

pub const GAMEPAD_FEEDBACK_KIND: u8 = 19;
pub const GAMEPAD_FEEDBACK_MAX_PAYLOAD: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GamepadFeedback {
    Rumble {
        slot: u8,
        low_frequency: u16,
        high_frequency: u16,
        duration_ms: u16,
    },
    TriggerRumble {
        slot: u8,
        left: u16,
        right: u16,
    },
    Led {
        slot: u8,
        red: u8,
        green: u8,
        blue: u8,
    },
    SensorRate {
        slot: u8,
        sensor: u8,
        rate_hz: u16,
    },
    AdaptiveTriggers {
        slot: u8,
        payload: Vec<u8>,
    },
    /// Sound for the two actuators, and its strength for controllers that can
    /// only rumble. `rumble` is missing when an update would come too soon.
    Haptics {
        slot: u8,
        samples: Vec<u8>,
        rumble: Option<(u16, u16)>,
    },
    Unknown {
        tag: u8,
        slot: u8,
        payload: Vec<u8>,
    },
}

pub fn decode_gamepad_feedback(data: &[u8]) -> Option<GamepadFeedback> {
    if data.len() < 4 || data[0] != GAMEPAD_FEEDBACK_KIND {
        return None;
    }
    let tag = data[1];
    let slot = data[2];
    let len = usize::from(data[3]);
    if slot > 3 || len > GAMEPAD_FEEDBACK_MAX_PAYLOAD || data.len() != 4 + len {
        return None;
    }
    let payload = &data[4..];
    match tag {
        1 if len == 6 => Some(GamepadFeedback::Rumble {
            slot,
            low_frequency: u16::from_le_bytes([payload[0], payload[1]]),
            high_frequency: u16::from_le_bytes([payload[2], payload[3]]),
            duration_ms: u16::from_le_bytes([payload[4], payload[5]]),
        }),
        2 if len == 4 => Some(GamepadFeedback::TriggerRumble {
            slot,
            left: u16::from_le_bytes([payload[0], payload[1]]),
            right: u16::from_le_bytes([payload[2], payload[3]]),
        }),
        3 if len == 3 => Some(GamepadFeedback::Led {
            slot,
            red: payload[0],
            green: payload[1],
            blue: payload[2],
        }),
        4 if len == 3 => {
            let sensor = payload[0];
            if sensor > 1 {
                return None;
            }
            Some(GamepadFeedback::SensorRate {
                slot,
                sensor,
                rate_hz: u16::from_le_bytes([payload[1], payload[2]]),
            })
        }
        5 if (1..=22).contains(&len) => Some(GamepadFeedback::AdaptiveTriggers {
            slot,
            payload: payload.to_vec(),
        }),
        6..=255 => Some(GamepadFeedback::Unknown {
            tag,
            slot,
            payload: payload.to_vec(),
        }),
        _ => None,
    }
}

/// Validates sequenced transient gamepad haptics delivered over UDP.
/// Payload format: `[u32 sequence LE][wire-v3 feedback]`.
/// Each slot has independent rumble and trigger-rumble lanes using wrapping
/// serial comparison so a delayed nonzero packet cannot restart motors after a stop.
#[derive(Default)]
pub struct UdpGamepadFeedbackSequenceValidator {
    last_sequences: [Option<u32>; 8],
}

impl UdpGamepadFeedbackSequenceValidator {
    pub fn accept(&mut self, payload: &[u8]) -> Option<GamepadFeedback> {
        if payload.len() < 8 {
            return None;
        }
        let sequence = u32::from_le_bytes(payload[0..4].try_into().ok()?);
        let feedback = decode_gamepad_feedback(&payload[4..])?;
        let lane = Self::lane(&feedback)?;
        if let Some(last) = self.last_sequences[lane] {
            if !Self::is_newer(sequence, last) {
                return None;
            }
        }
        self.last_sequences[lane] = Some(sequence);
        Some(feedback)
    }

    fn lane(feedback: &GamepadFeedback) -> Option<usize> {
        match feedback {
            GamepadFeedback::Rumble { slot, .. } if *slot <= 3 => Some(usize::from(*slot) * 2),
            GamepadFeedback::TriggerRumble { slot, .. } if *slot <= 3 => {
                Some(usize::from(*slot) * 2 + 1)
            }
            _ => None,
        }
    }

    pub fn is_newer(sequence: u32, last: u32) -> bool {
        sequence != last && sequence.wrapping_sub(last) < 0x8000_0000
    }
}

#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code, non_snake_case)]
pub struct DiscoveredHost {
    #[serde(default)]
    pub hostName: String,
    #[serde(default)]
    pub dnsName: Option<String>,
    #[serde(default)]
    pub os: Option<String>,
    #[serde(default = "yes")]
    pub online: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub codecs: Vec<String>,
    #[serde(default, rename = "latencyMs")]
    pub latency_ms: Option<f64>,
}
fn yes() -> bool {
    true
}
#[derive(Debug, Deserialize)]
pub struct HostDirectory {
    #[serde(rename = "self")]
    pub self_host: DiscoveredHost,
    pub hosts: Vec<DiscoveredHost>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct HostSettings {
    pub codec: Option<String>,
    pub max_fps: Option<u32>,
    pub max_bitrate_kbps: Option<u32>,
    pub clipboard: Option<bool>,
}
pub fn encode_key(down: bool, repeat: bool, code: &str, key: &str) -> Option<Vec<u8>> {
    let code = code.as_bytes();
    let key = key.as_bytes();
    if key.is_empty() || code.len() > 255 || key.len() > 255 {
        return None;
    }
    let mut out = Vec::with_capacity(4 + code.len() + key.len());
    out.push(13);
    out.push((!down as u8) | ((repeat as u8) << 1));
    out.push(code.len() as u8);
    out.push(key.len() as u8);
    out.extend_from_slice(code);
    out.extend_from_slice(key);
    Some(out)
}

#[inline]
pub fn encode_key_stack(
    down: bool,
    repeat: bool,
    code: &str,
    key: &str,
) -> Option<([u8; 64], usize)> {
    let code = code.as_bytes();
    let key = key.as_bytes();
    let total = 4 + code.len() + key.len();
    if key.is_empty() || code.len() > 255 || key.len() > 255 || total > 64 {
        return None;
    }
    let mut out = [0u8; 64];
    out[0] = 13;
    out[1] = (!down as u8) | ((repeat as u8) << 1);
    out[2] = code.len() as u8;
    out[3] = key.len() as u8;
    out[4..4 + code.len()].copy_from_slice(code);
    out[4 + code.len()..total].copy_from_slice(key);
    Some((out, total))
}
pub fn encode_release() -> Vec<u8> {
    vec![7]
}
pub fn encode_audio(enabled: bool) -> Vec<u8> {
    vec![9, enabled as u8]
}
pub fn encode_display(id: &str) -> Option<Vec<u8>> {
    let b = id.as_bytes();
    (b.len() <= 255).then(|| [vec![10, b.len() as u8], b.to_vec()].concat())
}
#[inline]
fn pos_le_bytes(x: f64, y: f64) -> [u8; 4] {
    let ux = (x.clamp(0.0, 1.0) * 65535.0).round() as u16;
    let uy = (y.clamp(0.0, 1.0) * 65535.0).round() as u16;
    let xb = ux.to_le_bytes();
    let yb = uy.to_le_bytes();
    [xb[0], xb[1], yb[0], yb[1]]
}

#[inline]
pub fn encode_pointer_move_array(x: f64, y: f64) -> [u8; 5] {
    let p = pos_le_bytes(x, y);
    [1, p[0], p[1], p[2], p[3]]
}

#[cfg(test)]
pub fn encode_pointer_move(x: f64, y: f64) -> Vec<u8> {
    encode_pointer_move_array(x, y).to_vec()
}
pub fn encode_pointer_relative_array(dx: i16, dy: i16) -> Option<[u8; 5]> {
    if dx == 0 && dy == 0 {
        return None;
    }
    let x = dx.to_le_bytes();
    let y = dy.to_le_bytes();
    Some([14, x[0], x[1], y[0], y[1]])
}
#[cfg(test)]
pub fn encode_pointer_relative(dx: i16, dy: i16) -> Option<Vec<u8>> {
    encode_pointer_relative_array(dx, dy).map(|a| a.to_vec())
}
#[inline]
pub fn encode_pointer_button_array(down: bool, button: u8, x: f64, y: f64) -> [u8; 6] {
    let p = pos_le_bytes(x, y);
    [
        3,
        if down { 0 } else { 0x80 } | (button & 0x07),
        p[0],
        p[1],
        p[2],
        p[3],
    ]
}

#[cfg(test)]
pub fn encode_pointer_button(down: bool, button: u8, x: f64, y: f64) -> Vec<u8> {
    encode_pointer_button_array(down, button, x, y).to_vec()
}

#[inline]
pub fn encode_pointer_button_relative_array(down: bool, button: u8) -> [u8; 6] {
    [
        3,
        if down { 0 } else { 0x80 } | 0x40 | (button & 0x07),
        0,
        0,
        0,
        0,
    ]
}

#[cfg(test)]
pub fn encode_pointer_button_relative(down: bool, button: u8) -> Vec<u8> {
    encode_pointer_button_relative_array(down, button).to_vec()
}
#[inline]
fn compact_f64_stack(value: f64) -> ([u8; 8], usize) {
    let bits = value.to_bits();
    let len = 8 - (bits.trailing_zeros() as usize / 8);
    (bits.to_be_bytes(), len)
}
#[inline]
pub fn encode_wheel_stack(x: f64, y: f64, dx: f64, dy: f64) -> ([u8; 24], usize) {
    let (xb, xlen) = compact_f64_stack(dx);
    let (yb, ylen) = compact_f64_stack(dy);
    let p = pos_le_bytes(x, y);
    let mut out = [0u8; 24];
    out[0] = 4;
    out[1..5].copy_from_slice(&p);
    out[5] = (xlen | (ylen << 4)) as u8;
    out[6..6 + xlen].copy_from_slice(&xb[..xlen]);
    let y_start = 6 + xlen;
    out[y_start..y_start + ylen].copy_from_slice(&yb[..ylen]);
    (out, y_start + ylen)
}
#[inline]
pub fn encode_wheel_relative_stack(dx: f64, dy: f64) -> ([u8; 24], usize) {
    let (mut out, len) = encode_wheel_stack(0.0, 0.0, dx, dy);
    // Wire v3 bit 6 scrolls at the host's current cursor position.
    out[len] = 0x40;
    (out, len + 1)
}
#[cfg(test)]
pub fn encode_wheel(x: f64, y: f64, dx: f64, dy: f64) -> Vec<u8> {
    let (buf, len) = encode_wheel_stack(x, y, dx, dy);
    buf[..len].to_vec()
}
#[cfg(test)]
pub fn encode_wheel_relative(dx: f64, dy: f64) -> Vec<u8> {
    let (buf, len) = encode_wheel_relative_stack(dx, dy);
    buf[..len].to_vec()
}

pub fn encode_quality(
    max_fps: Option<u32>,
    max_bitrate: Option<u32>,
    width: Option<u32>,
    height: Option<u32>,
    unlimited: bool,
) -> Vec<u8> {
    let mut v = serde_json::json!({"type":"quality"});
    // The real limits go along. They apply again once the recording ends.
    if unlimited {
        v["unlimited"] = true.into()
    }
    if let Some(x) = max_fps {
        v["maxFps"] = x.into()
    }
    if let Some(x) = max_bitrate {
        v["maxBitrateKbps"] = x.into()
    }
    if let Some(x) = width {
        v["maxWidth"] = x.into()
    }
    if let Some(x) = height {
        v["maxHeight"] = x.into()
    }
    v.to_string().into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_reports_only_the_path_kind() {
        let reply = r#"{"type":"route","route":"relay","relay":"private-name"}"#;
        let ServerMessage::Route { route } = serde_json::from_str(reply).unwrap() else {
            panic!("expected a route");
        };
        assert_eq!(serde_json::to_value(route).unwrap(), "relay");
        let old: Capabilities = serde_json::from_str(r#"{"protocolVersion":1}"#).unwrap();
        assert!(!old.route);
    }

    #[test]
    fn startup_receipts_cover_only_contiguous_video() {
        let mut progress = VideoProgress::default();
        let fragment = |part: u8, seq: u8| {
            let mut msg = vec![seq, 2, 3, 4, 3, part, 0, 40, 0];
            if part == 0 {
                msg[4] |= 4;
                msg.extend_from_slice(&[0; 8]);
            }
            msg.resize(msg.len() + 1160, 0);
            msg
        };
        for part in (0..15).filter(|&p| p != 3) {
            assert_eq!(progress.record(&fragment(part, 1)), None);
        }
        assert_eq!(progress.record(&fragment(3, 2)), None);
        assert_eq!(progress.record(&fragment(3, 1)), Some([1, 2, 3, 4, 15, 0]));
        assert_eq!(progress.record(&fragment(3, 1)), None);
        for part in 15..19 {
            assert_eq!(progress.record(&fragment(part, 1)), None);
        }
        assert_eq!(progress.record(&fragment(19, 1)), Some([1, 2, 3, 4, 20, 0]));
    }

    #[test]
    fn udp_resumed_uses_udp_ready_payload_fields() {
        let message: ServerMessage = serde_json::from_str(
            r#"{"type":"udp-resumed","address":"127.0.0.1","port":7000,"token":"0100000000000000","codec":"hevc","audio":false}"#,
        )
        .unwrap();
        let ServerMessage::UdpResumed {
            address,
            port,
            token,
            codec,
            audio,
            ..
        } = message
        else {
            panic!("expected udp-resumed");
        };
        assert_eq!(address, "127.0.0.1");
        assert_eq!(port, 7000);
        assert_eq!(token, "0100000000000000");
        assert_eq!(codec, "hevc");
        assert!(!audio);
    }

    fn sequenced_rumble(seq: u32, slot: u8, low: u16, high: u16, duration_ms: u16) -> Vec<u8> {
        let mut out = Vec::with_capacity(14);
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(&[GAMEPAD_FEEDBACK_KIND, 1, slot, 6]);
        out.extend_from_slice(&low.to_le_bytes());
        out.extend_from_slice(&high.to_le_bytes());
        out.extend_from_slice(&duration_ms.to_le_bytes());
        out
    }

    fn sequenced_trigger_rumble(seq: u32, slot: u8, left: u16, right: u16) -> Vec<u8> {
        let mut out = Vec::with_capacity(12);
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(&[GAMEPAD_FEEDBACK_KIND, 2, slot, 4]);
        out.extend_from_slice(&left.to_le_bytes());
        out.extend_from_slice(&right.to_le_bytes());
        out
    }

    #[test]
    fn endpoint_defaults() {
        let e = Endpoint::parse("host.tailnet.ts.net", false).unwrap();
        assert_eq!(e.base.port(), Some(7337));
        assert_eq!(e.socket.path(), "/v1/connect");
        for port in [443, 8443] {
            let e = Endpoint::parse(&format!("https://pc.example:{port}/"), false).unwrap();
            assert_eq!(e.socket.port_or_known_default(), Some(port));
        }
    }

    #[test]
    fn input_wire() {
        assert_eq!(encode_release(), [7]);
        assert_eq!(encode_audio(true), [9, 1]);
        assert_eq!(&encode_pointer_move(0.5, 1.0), &[1, 0, 128, 255, 255]);
        assert_eq!(encode_pointer_relative(0, 0), None);
        assert_eq!(
            encode_pointer_relative(12, -7),
            Some(vec![14, 12, 0, 249, 255])
        );
        assert_eq!(
            encode_pointer_button_relative(true, 0),
            vec![3, 0x40, 0, 0, 0, 0]
        );
        assert_eq!(
            encode_pointer_button_relative(false, 2),
            vec![3, 0xc2, 0, 0, 0, 0]
        );
        assert_eq!(
            encode_pointer_button_relative(false, 4),
            vec![3, 0xc4, 0, 0, 0, 0]
        );
    }

    #[test]
    fn relative_wheel_flags_follow_the_compact_delta_payload() {
        for (dx, dy) in [
            (0.0, 0.0),
            (0.0, -100.0),
            (2.5, 12.25),
            (f64::MIN_POSITIVE, -0.0),
        ] {
            let legacy = encode_wheel(0.0, 0.0, dx, dy);
            let relative = encode_wheel_relative(dx, dy);
            let payload_len = 6 + usize::from(relative[5] & 0x0f) + usize::from(relative[5] >> 4);
            // The host parser reads only an optional flags byte after both deltas.
            assert_eq!(relative.len(), payload_len + 1);
            assert_eq!(&relative[..payload_len], legacy);
            assert_eq!(relative[payload_len], 0x40);
        }
        assert_eq!(
            encode_wheel_relative(0.0, -100.0),
            [4, 0, 0, 0, 0, 0x20, 0xc0, 0x59, 0x40]
        );
    }

    #[test]
    fn udp_packet_round_trip_and_rejections() {
        let token = 42_u64;
        for kind in [
            UdpPacketKind::Hello,
            UdpPacketKind::HelloAck,
            UdpPacketKind::Ping,
            UdpPacketKind::Pong,
            UdpPacketKind::Video,
            UdpPacketKind::Audio,
            UdpPacketKind::VideoFec,
            UdpPacketKind::Input,
            UdpPacketKind::KeyframeReq,
            UdpPacketKind::LinkStats,
            UdpPacketKind::GamepadFeedback,
            UdpPacketKind::VideoRepair,
            UdpPacketKind::RttReport,
            UdpPacketKind::GamepadHaptics,
        ] {
            let encoded = encode_udp_packet(kind, 0x05, token, b"payload");
            let (header, payload) = decode_udp_packet(&encoded).expect("valid packet");
            assert_eq!(
                header,
                UdpPacketHeader {
                    kind,
                    flags: 0x05,
                    token,
                }
            );
            assert_eq!(payload, b"payload");
        }

        // Too short
        assert!(decode_udp_packet(&[0x41; 9]).is_none());
        // Wrong protocol version (0 and 2)
        let mut bad_ver = encode_udp_packet(UdpPacketKind::Hello, 0, token, &[]);
        bad_ver[0] = 0x01;
        assert!(decode_udp_packet(&bad_ver).is_none());
        bad_ver[0] = (2 << 6) | 0x01;
        assert!(decode_udp_packet(&bad_ver).is_none());
        // Unknown packet kind
        let mut bad_kind = encode_udp_packet(UdpPacketKind::Hello, 0, token, &[]);
        bad_kind[0] = (UDP_PROTO_VERSION << 6) | 0x3f;
        assert!(decode_udp_packet(&bad_kind).is_none());
    }

    #[test]
    fn udp_payload_helpers() {
        assert_eq!(parse_udp_token("000000000000002a").unwrap(), 42);
        assert!(parse_udp_token("").is_err());
        assert!(parse_udp_token("zzzz").is_err());

        let stats = encode_link_stats(120, 3, 18);
        assert_eq!(u32::from_le_bytes(stats[0..4].try_into().unwrap()), 120);
        assert_eq!(u32::from_le_bytes(stats[4..8].try_into().unwrap()), 3);
        assert_eq!(u16::from_le_bytes(stats[8..10].try_into().unwrap()), 18);

        assert_eq!(encode_rtt_report(42), 42u16.to_le_bytes());

        let repair = encode_video_repair(99, &[1, 4, 7]);
        assert_eq!(u32::from_le_bytes(repair[0..4].try_into().unwrap()), 99);
        assert_eq!(u16::from_le_bytes(repair[4..6].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(repair[6..8].try_into().unwrap()), 4);
        assert_eq!(u16::from_le_bytes(repair[8..10].try_into().unwrap()), 7);

        let whole_frame = encode_video_repair(100, &[]);
        assert_eq!(whole_frame.len(), 4);

        let too_many: Vec<u16> = (0..300).collect();
        let capped = encode_video_repair(101, &too_many);
        assert_eq!(capped.len(), 4 + UDP_REPAIR_MAX_PARTS * 2);

        let mut audio_pkt = Vec::new();
        audio_pkt.extend_from_slice(&7u32.to_le_bytes());
        audio_pkt.extend_from_slice(&6720u32.to_le_bytes());
        audio_pkt.extend_from_slice(&[0xfc, 0x01, 0x02]);
        let (seq, ts, opus) = decode_audio_payload(&audio_pkt).unwrap();
        assert_eq!((seq, ts, opus), (7, 6720, &[0xfc, 0x01, 0x02][..]));
        assert!(decode_audio_payload(&audio_pkt[..8]).is_none());
    }

    #[test]
    fn signaling_messages_parse_and_encode() {
        let ready: ServerMessage = serde_json::from_str(
            r#"{"type":"udp-ready","address":"100.64.0.2","port":49152,"token":"000000000000002a","codec":"hevc","audio":true,"mtu":1160,"videoRepair":true}"#,
        )
        .unwrap();
        match ready {
            ServerMessage::UdpReady {
                address,
                port,
                token,
                codec,
                audio,
                mtu,
                video_repair,
            } => {
                assert_eq!(address, "100.64.0.2");
                assert_eq!(port, 49152);
                assert_eq!(parse_udp_token(&token).unwrap(), 42);
                assert_eq!(codec, "hevc");
                assert!(audio);
                assert_eq!(mtu, Some(1160));
                assert_eq!(video_repair, Some(true));
            }
            _ => panic!("expected UdpReady"),
        }

        let start: serde_json::Value = serde_json::from_str(&encode_udp_start_json(
            &["hevc", "h264"],
            true,
            Some(60),
            Some(10_000),
        ))
        .unwrap();
        assert_eq!(start["type"], "udp-start");
        assert_eq!(start["codecs"], serde_json::json!(["hevc", "h264"]));
        assert_eq!(start["audio"], true);
        assert_eq!(start["maxFps"], 60);
        assert_eq!(start["maxBitrateKbps"], 10_000);

        let ctrl: serde_json::Value = serde_json::from_str(&encode_udp_control_json(&[7])).unwrap();
        assert_eq!(ctrl["type"], "udp-control");
        assert_eq!(ctrl["base64"], "Bw==");
    }

    #[test]
    fn sequenced_rumble_rejects_stale_duplicates_and_wraps() {
        let mut validator = UdpGamepadFeedbackSequenceValidator::default();

        // First rumble accepted
        assert_eq!(
            validator.accept(&sequenced_rumble(10, 0, 5000, 1000, 100)),
            Some(GamepadFeedback::Rumble {
                slot: 0,
                low_frequency: 5000,
                high_frequency: 1000,
                duration_ms: 100,
            })
        );
        // Stop packet with newer sequence accepted
        assert_eq!(
            validator.accept(&sequenced_rumble(11, 0, 0, 0, 0)),
            Some(GamepadFeedback::Rumble {
                slot: 0,
                low_frequency: 0,
                high_frequency: 0,
                duration_ms: 0,
            })
        );
        // Delayed nonzero packet and duplicate stop are rejected
        assert_eq!(
            validator.accept(&sequenced_rumble(10, 0, 5000, 1000, 100)),
            None
        );
        assert_eq!(validator.accept(&sequenced_rumble(11, 0, 0, 0, 0)), None);

        // Trigger rumble on same slot uses independent lane
        assert_eq!(
            validator.accept(&sequenced_trigger_rumble(1, 0, 1200, 3400)),
            Some(GamepadFeedback::TriggerRumble {
                slot: 0,
                left: 1200,
                right: 3400,
            })
        );
        assert_eq!(
            validator.accept(&sequenced_trigger_rumble(1, 0, 1200, 3400)),
            None
        );

        // Slot 1 rumble is independent from slot 0
        assert_eq!(
            validator.accept(&sequenced_rumble(1, 1, 800, 900, 50)),
            Some(GamepadFeedback::Rumble {
                slot: 1,
                low_frequency: 800,
                high_frequency: 900,
                duration_ms: 50,
            })
        );

        // Wrapping u32 sequence comparison around u32::MAX -> 0
        assert!(
            validator
                .accept(&sequenced_rumble(u32::MAX, 2, 100, 200, 0))
                .is_some()
        );
        assert!(validator.accept(&sequenced_rumble(0, 2, 0, 0, 0)).is_some());
        assert!(
            validator
                .accept(&sequenced_rumble(u32::MAX, 2, 100, 200, 0))
                .is_none()
        );

        // Non-transient feedback (LED) is rejected on the UDP lane
        let mut led = Vec::new();
        led.extend_from_slice(&1u32.to_le_bytes());
        led.extend_from_slice(&[GAMEPAD_FEEDBACK_KIND, 3, 0, 3, 255, 0, 128]);
        assert!(validator.accept(&led).is_none());
        // But decodes fine on the reliable WebSocket feedback lane
        assert_eq!(
            decode_gamepad_feedback(&led[4..]),
            Some(GamepadFeedback::Led {
                slot: 0,
                red: 255,
                green: 0,
                blue: 128,
            })
        );
    }

    #[test]
    fn stack_pointer_and_wheel_encoders_match_wire_format() {
        let pm = encode_pointer_move_array(0.5, 1.0);
        assert_eq!(pm[0], 1);
        assert_eq!(u16::from_le_bytes([pm[1], pm[2]]), 32768);
        assert_eq!(u16::from_le_bytes([pm[3], pm[4]]), 65535);

        let (wbuf, wlen) = encode_wheel_stack(0.25, 0.75, -12.5, 120.0);
        assert_eq!(wbuf[0], 4);
        assert!((6..=22).contains(&wlen));

        let (rbuf, rlen) = encode_wheel_relative_stack(-12.5, 120.0);
        assert_eq!(rbuf[0], 4);
        assert_eq!(rbuf[rlen - 1], 0x40);
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path apps/nanoctl/Cargo.toml benchmark_zero_alloc_pointer_and_wheel_encoding -- --ignored --nocapture --test-threads=1"]
    fn benchmark_zero_alloc_pointer_and_wheel_encoding() {
        use std::hint::black_box;
        use std::time::Instant;

        fn old_encode_pointer_move(x: f64, y: f64) -> Vec<u8> {
            let mut out = vec![1];
            for v in [x, y] {
                let u = (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
                out.extend_from_slice(&u.to_le_bytes());
            }
            out
        }
        fn old_compact_f64(value: f64) -> Vec<u8> {
            let mut b = value.to_be_bytes().to_vec();
            while b.last() == Some(&0) {
                b.pop();
            }
            b
        }
        fn old_encode_wheel_relative(dx: f64, dy: f64) -> Vec<u8> {
            let xb = old_compact_f64(dx);
            let yb = old_compact_f64(dy);
            let mut out = vec![4];
            for v in [0.0f64, 0.0f64] {
                let u = (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
                out.extend_from_slice(&u.to_le_bytes());
            }
            out.push((xb.len() | (yb.len() << 4)) as u8);
            out.extend(xb);
            out.extend(yb);
            out.push(0x40);
            out
        }

        const N: usize = 200_000;

        let t0 = Instant::now();
        let mut s0 = 0usize;
        for i in 0..N {
            let x = (i & 1023) as f64 / 1023.0;
            let y = ((i * 3) & 1023) as f64 / 1023.0;
            let pm = old_encode_pointer_move(black_box(x), black_box(y));
            let wh = old_encode_wheel_relative(black_box(-12.5), black_box(120.0));
            s0 = s0.wrapping_add(pm.len() + wh.len());
        }
        let old_ns = t0.elapsed().as_nanos() as f64 / N as f64;
        black_box(s0);

        let t1 = Instant::now();
        let mut s1 = 0usize;
        for i in 0..N {
            let x = (i & 1023) as f64 / 1023.0;
            let y = ((i * 3) & 1023) as f64 / 1023.0;
            let pm = encode_pointer_move_array(black_box(x), black_box(y));
            let (wh, wlen) = encode_wheel_relative_stack(black_box(-12.5), black_box(120.0));
            s1 = s1.wrapping_add(pm.len() + wlen + usize::from(wh[0]));
        }
        let new_ns = t1.elapsed().as_nanos() as f64 / N as f64;
        black_box(s1);

        eprintln!(
            "[zero-alloc-encode] N={N} pointer+wheel pairs: old_vec={old_ns:.1}ns/pair new_stack={new_ns:.1}ns/pair ({:.1}x faster, 7 allocs -> 0 allocs)",
            old_ns / new_ns.max(0.01),
        );
    }

    #[test]
    fn compact_f64_stack_matches_byte_strip_for_edge_cases() {
        for value in [
            0.0_f64,
            -0.0_f64,
            1.0,
            -120.0,
            0.5,
            -12.5,
            f64::MIN_POSITIVE,
            f64::from_bits(1),
            std::f64::consts::PI,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let expected_bytes = value.to_be_bytes();
            let mut expected_len = 8;
            while expected_len > 0 && expected_bytes[expected_len - 1] == 0 {
                expected_len -= 1;
            }
            let (got_bytes, got_len) = compact_f64_stack(value);
            assert_eq!(got_bytes, expected_bytes);
            assert_eq!(got_len, expected_len, "mismatch for {value:?}");
        }
    }
}
