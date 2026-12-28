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

#[derive(Debug, Deserialize, Serialize)]
pub enum Status {
    Missing,
    SignedOut,
    Unavailable,
    Connected(Account, Https),
    Hosts(Account, Vec<String>),
    Driver(bool),
    Started,
    Removed,
    Failed,
}

#[cfg(feature = "prealpha")]
pub const TEST_PORT: u16 = 17337;
