//! Shared by the host and Rune. Only return verified host names, never raw Tailscale records or keys.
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
    Removed,
    Failed,
}

#[cfg(feature = "prealpha")]
pub const TEST_PORT: u16 = 17337;
