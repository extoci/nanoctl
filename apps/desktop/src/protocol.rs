use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fs, path::PathBuf};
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
        if url.port_or_known_default().is_none() {
            url.set_port(Some(7337)).ok();
        }
        if url.port().is_none() {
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
    pub fn is_loopback(&self) -> bool {
        let host = self.base.host_str().unwrap_or_default().to_lowercase();
        host == "localhost" || host == "::1" || host.starts_with("127.")
    }
    pub fn uses_tailnet_media_path(&self) -> bool {
        let Some(host) = self.base.host_str().map(str::to_lowercase) else {
            return false;
        };
        if self.is_loopback() {
            return false;
        }
        if host.ends_with(".ts.net") || host.starts_with("fd7a:115c:a1e0:") {
            return true;
        }
        let octets: Vec<u8> = host.split('.').filter_map(|p| p.parse().ok()).collect();
        if octets.len() == 4 {
            return octets[0] == 100 && (64..=127).contains(&octets[1]);
        }
        !(host.contains(':') || host.ends_with(".local") || host.ends_with(".lan"))
    }
}

#[derive(Clone, Debug, Deserialize)]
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
pub struct AudioOutput {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub isDefault: Option<bool>,
}
#[derive(Clone, Debug, Deserialize, Default)]
pub struct Capabilities {
    pub protocolVersion: u8,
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
    pub gamepad: Option<bool>,
    #[serde(default)]
    pub displays: Vec<DisplayInfo>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct ViewerInfo {
    pub mayControl: bool,
}
#[derive(Clone, Debug, Deserialize)]
pub struct HostInfo {
    pub hostName: String,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub displays: Option<Vec<DisplayInfo>>,
    pub remoteInput: bool,
    pub viewer: ViewerInfo,
    pub capabilities: Capabilities,
}
impl HostInfo {
    pub fn can_control(&self) -> bool {
        self.remoteInput && self.viewer.mayControl
    }
    pub fn display_list(&self) -> &[DisplayInfo] {
        self.displays
            .as_deref()
            .unwrap_or(&self.capabilities.displays)
    }
    pub fn audio_available(&self) -> bool {
        self.capabilities.systemAudio == Some(true) || self.capabilities.audioOutputs.is_some()
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum ServerMessage {
    #[serde(rename = "hello")]
    Hello { sessionId: String, host: HostInfo },
    #[serde(rename = "signal")]
    Signal { envelope: SignalEnvelope },
    #[serde(rename = "end")]
    End { reason: String },
    #[serde(rename = "audio-outputs")]
    AudioOutputs {
        outputs: Vec<AudioOutput>,
        selectedId: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignalPayload {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdpMid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdpMLineIndex: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usernameFragment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}
impl SignalPayload {
    pub fn offer(sdp: String) -> Self {
        Self {
            kind: "offer".into(),
            sdp: Some(sdp),
            candidate: None,
            sdpMid: None,
            sdpMLineIndex: None,
            usernameFragment: None,
            reason: None,
        }
    }
    pub fn candidate(
        candidate: String,
        mid: Option<String>,
        index: Option<u16>,
        ufrag: Option<String>,
    ) -> Self {
        Self {
            kind: "ice-candidate".into(),
            sdp: None,
            candidate: Some(candidate),
            sdpMid: mid,
            sdpMLineIndex: index,
            usernameFragment: ufrag,
            reason: None,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignalEnvelope {
    pub version: u8,
    pub sessionId: String,
    pub controllerEpoch: String,
    pub hostEpoch: String,
    pub generation: u64,
    pub sequence: u64,
    pub sender: String,
    pub sentAt: u64,
    pub payload: SignalPayload,
}
impl SignalEnvelope {
    pub fn controller(
        session_id: &str,
        epoch: &str,
        sequence: u64,
        payload: SignalPayload,
    ) -> Self {
        Self {
            version: 2,
            sessionId: session_id.into(),
            controllerEpoch: epoch.into(),
            hostEpoch: String::new(),
            generation: 0,
            sequence,
            sender: "controller".into(),
            sentAt: now_ms(),
            payload,
        }
    }
    pub fn belongs(&self, session: &str, controller: &str) -> bool {
        self.version == 2
            && self.sender == "host"
            && !self.hostEpoch.is_empty()
            && self.sessionId == session
            && self.controllerEpoch == controller
            && self.generation == 0
    }
}
#[derive(Serialize)]
pub struct ClientSignal<'a> {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub envelope: &'a SignalEnvelope,
}
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Debug, Deserialize)]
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
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DesktopStore {
    #[serde(default)]
    pub recents: Vec<String>,
    #[serde(default)]
    pub last_host: String,
    #[serde(default)]
    pub show_stats: bool,
    #[serde(default = "default_true")]
    pub command_to_control: bool,
    #[serde(default)]
    pub hosts: HashMap<String, HostSettings>,
}
fn default_true() -> bool {
    true
}
impl Default for DesktopStore {
    fn default() -> Self {
        Self {
            recents: vec![],
            last_host: String::new(),
            show_stats: false,
            command_to_control: true,
            hosts: HashMap::new(),
        }
    }
}
impl DesktopStore {
    pub fn path() -> PathBuf {
        directories::ProjectDirs::from("dev", "nanoctl", "nanoctl")
            .map(|d| d.config_dir().join("desktop.json"))
            .unwrap_or_else(|| PathBuf::from("desktop.json"))
    }
    pub fn load() -> Self {
        fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    pub fn save(&self) {
        if let Some(parent) = Self::path().parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(
            Self::path(),
            serde_json::to_string_pretty(self).unwrap_or_default(),
        );
    }
    pub fn remember(&mut self, address: &str) {
        self.last_host = address.into();
        self.recents.retain(|x| x != address);
        self.recents.insert(0, address.into());
        self.recents.truncate(5);
        self.save();
    }
}

pub fn encode_key(down: bool, repeat: bool, code: &str, key: &str) -> Option<Vec<u8>> {
    let code = code.as_bytes();
    let key = key.as_bytes();
    if key.is_empty() || code.len() > 255 || key.len() > 255 {
        return None;
    }
    let mut out = vec![
        13,
        (!down as u8) | ((repeat as u8) << 1),
        code.len() as u8,
        key.len() as u8,
    ];
    out.extend_from_slice(code);
    out.extend_from_slice(key);
    Some(out)
}
pub fn encode_text(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.len() > u16::MAX as usize {
        return None;
    }
    let mut out = vec![6, (bytes.len() & 255) as u8, (bytes.len() >> 8) as u8];
    out.extend_from_slice(bytes);
    Some(out)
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
pub fn encode_pointer_move(x: f64, y: f64) -> Vec<u8> {
    let mut out = vec![1];
    put_pos(&mut out, x, y);
    out
}
pub fn encode_pointer_button(down: bool, button: u8, x: f64, y: f64) -> Vec<u8> {
    let mut out = vec![3, if down { 0 } else { 0x80 } | button];
    put_pos(&mut out, x, y);
    out
}
fn put_pos(out: &mut Vec<u8>, x: f64, y: f64) {
    for v in [x, y] {
        let u = (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
        out.extend_from_slice(&u.to_le_bytes())
    }
}
fn compact_f64(value: f64) -> Vec<u8> {
    let mut b = value.to_be_bytes().to_vec();
    while b.last() == Some(&0) {
        b.pop();
    }
    b
}
pub fn encode_wheel(x: f64, y: f64, dx: f64, dy: f64) -> Vec<u8> {
    let xb = compact_f64(dx);
    let yb = compact_f64(dy);
    let mut out = vec![4];
    put_pos(&mut out, x, y);
    out.push((xb.len() | (yb.len() << 4)) as u8);
    out.extend(xb);
    out.extend(yb);
    out
}
pub fn encode_quality(
    max_fps: Option<u32>,
    max_bitrate: Option<u32>,
    width: Option<u32>,
    height: Option<u32>,
) -> Vec<u8> {
    let mut v = serde_json::json!({"type":"quality"});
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

pub fn tailnet_ipv4_candidate(sdp: &str) -> bool {
    let f: Vec<&str> = sdp.split_whitespace().collect();
    if f.len() <= 5 {
        return false;
    }
    let o: Vec<u8> = f[4].split('.').filter_map(|x| x.parse().ok()).collect();
    o.len() == 4 && o[0] == 100 && (64..=127).contains(&o[1])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn endpoint_defaults() {
        let e = Endpoint::parse("host.tailnet.ts.net", false).unwrap();
        assert_eq!(e.base.port(), Some(7337));
        assert_eq!(e.socket.path(), "/v1/connect");
    }
    #[test]
    fn input_wire() {
        assert_eq!(encode_release(), [7]);
        assert_eq!(encode_audio(true), [9, 1]);
        assert_eq!(&encode_pointer_move(0.5, 1.0), &[1, 0, 128, 255, 255]);
    }
}
