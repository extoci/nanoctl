//! Shared by the host and the app. Only return verified host names, never raw Tailscale records or keys.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Account {
    pub login: String,
    pub dns: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Https {
    Disabled,
    Available,
    Blocked,
    Ready,
    Failed,
}

/// One of the user's own computers. `url` is set only while its nanoctl host answers.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Computer {
    pub name: String,
    pub dns: String,
    pub os: String,
    pub ip: String,
    pub url: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum Status {
    Missing,
    SignedOut,
    Unavailable,
    Connected(Account, Https),
    Hosts(Account, Vec<Computer>),
    Driver(bool),
    Started,
    Failed,
}

/// Whether this computer can be reached, and whether that comes back after signing in.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Hosting {
    pub running: bool,
    /// Only known while it is running.
    pub at_sign_in: bool,
    /// It was shared before, so turning it on again needs no setup.
    #[serde(default)]
    pub set_up: bool,
}

/// One Labs Element, as the settings screen shows it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Lab {
    pub id: String,
    pub title: String,
    pub description: String,
    pub tradeoff: String,
    pub on: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum EncoderPreference {
    #[default]
    Auto,
    Hardware,
    Software,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LatencyMode {
    #[default]
    Responsiveness,
    Balanced,
    Quality,
}

/// Settings shared by the window and host. No addresses, credentials or access lists.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Advanced {
    pub alpha: bool,
    pub explicit_track: bool,
    pub auto_update: bool,
    pub host: HostOptions,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HostOptions {
    pub remote_input: bool,
    pub clipboard: bool,
    pub system_audio: bool,
    pub direct_connection: bool,
    pub encoder: EncoderPreference,
    pub latency_mode: LatencyMode,
    pub max_fps: u16,
    pub max_bitrate_kbps: u32,
    pub resolution: (u32, u32),
}
