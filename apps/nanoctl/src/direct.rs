//! Direct connection: leaves Tailscale's relay when this computer and the host can reach each
//! other without it. `crates/nanoctl-agent/src/direct.rs` is the other end.
//!
//! The session keeps its socket and its packets. Only the address it talks to changes, to a
//! port on this computer that encrypts the packets and sends them over the new path.
use std::{
    collections::VecDeque,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use base64::Engine as _;
use serde::Deserialize;
use tokio::{net::UdpSocket, sync::mpsc};

use crate::direct_wire::*;

/// Tailscale often starts on a relay and finds its own path within seconds.
const FIRST_DELAY: Duration = Duration::from_secs(4);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(8);
const ROUTE_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_LOSSES: u32 = 3;
/// Round trips to measure before the session moves.
const SAMPLES: usize = 8;
const BATCH: usize = 64;
/// Tailscale is still there, so leave a silent path early.
const MOVE_TIMEOUT: Duration = Duration::from_millis(1_500);
const SILENCE: Duration = Duration::from_millis(2_500);
/// A closed port at the old address can be reported after the move.
const LATE_ERRORS: Duration = Duration::from_secs(1);
const HELLO_EVERY: Duration = Duration::from_millis(50);

/// The host's reply to `direct-start`. `reason` says why there is no path.
#[derive(Debug, Default, Deserialize)]
pub struct Answer {
    id: u64,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    addresses: Vec<String>,
    #[serde(default)]
    key: String,
}

/// A working path: where the session can send, and how long a round trip takes.
struct Ready {
    via: SocketAddr,
    rtt: Duration,
}

/// Where the session's packets go.
pub struct Path {
    home: SocketAddr,
    hello: Vec<u8>,
    search: Option<Search>,
    direct: bool,
    moved: Option<Instant>,
    /// The host has not answered from the new address yet.
    hello_due: Option<Instant>,
    rtts: VecDeque<u64>,
}

struct Search {
    answers: mpsc::Sender<Answer>,
    ready: mpsc::Receiver<Ready>,
    lost: mpsc::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Search {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Path {
    /// `send` queues a message for the host. `None` when the host offers no direct path.
    pub fn new(
        home: SocketAddr,
        token: u64,
        hello: Vec<u8>,
        send: Option<impl Fn(String) -> bool + Send + Sync + 'static>,
    ) -> Self {
        let search = send.map(|send| {
            let (answers, answer) = mpsc::channel(4);
            let (ready, found) = mpsc::channel(1);
            let (lost, gone) = mpsc::channel(1);
            let task = tokio::spawn(search(token, home.is_ipv6(), send, answer, ready, gone));
            Search {
                answers,
                ready: found,
                lost,
                task,
            }
        });
        Self {
            home,
            hello,
            search,
            direct: false,
            moved: None,
            hello_due: None,
            rtts: VecDeque::new(),
        }
    }

    pub fn is_direct(&self) -> bool {
        self.direct
    }

    pub fn answer(&self, answer: Answer) {
        if let Some(search) = &self.search {
            let _ = search.answers.try_send(answer);
        }
    }

    /// Remembers Tailscale's round trips, to compare the new path with them.
    pub fn round_trip(&mut self, ms: u64) {
        if !self.direct {
            self.rtts.truncate(19);
            self.rtts.push_front(ms);
        }
    }

    /// Waits for a path and moves the session onto it if it is faster.
    pub async fn follow(&mut self, socket: &UdpSocket) {
        let found = match &mut self.search {
            Some(search) => search.ready.recv().await,
            None => None,
        };
        let Some(found) = found else {
            return std::future::pending().await;
        };
        let tailscale = median(self.rtts.make_contiguous());
        let worth = worth_moving(found.rtt, tailscale);
        crate::recorder::note("session.direct_path", || {
            serde_json::json!({"direct_ms": found.rtt.as_secs_f64() * 1e3,
                "tailscale_ms": tailscale, "moved": worth})
        });
        if worth {
            self.direct = true;
            self.go(socket, found.via).await;
        } else {
            self.search = None;
        }
    }

    /// Returns to Tailscale.
    async fn leave(&mut self, socket: &UdpSocket, why: &'static str) {
        self.direct = false;
        crate::recorder::note("session.direct_lost", || serde_json::json!({"why": why}));
        self.go(socket, self.home).await;
        if let Some(search) = &self.search {
            let _ = search.lost.try_send(());
        }
    }

    async fn go(&mut self, socket: &UdpSocket, to: SocketAddr) {
        let now = Instant::now();
        // Connecting a UDP socket again only changes the address it talks to.
        let _ = socket.connect(to).await;
        let _ = socket.take_error();
        self.moved = Some(now);
        self.hello_due = Some(now);
        self.keep(socket, now, now).await;
    }

    /// Call every few milliseconds. Repeats the greeting after a move and leaves a silent path.
    pub async fn keep(&mut self, socket: &UdpSocket, now: Instant, heard: Instant) {
        if let Some(due) = self.hello_due.filter(|due| now >= *due) {
            let _ = socket.send(&self.hello).await;
            self.hello_due = Some(due + HELLO_EVERY);
        }
        if !self.direct {
            return;
        }
        let waited = self.moved.map_or(Duration::ZERO, |at| now - at);
        if self.hello_due.is_some() && waited > MOVE_TIMEOUT {
            Box::pin(self.leave(socket, "no answer")).await;
        } else if now.saturating_duration_since(heard) > SILENCE && waited > SILENCE {
            Box::pin(self.leave(socket, "silent")).await;
        }
    }

    /// The host answered from the current address.
    pub fn greeted(&mut self) {
        self.hello_due = None;
    }

    /// Whether the session survives this socket error. True when a move explains it.
    pub async fn survives(&mut self, socket: &UdpSocket) -> bool {
        if self.direct {
            self.leave(socket, "socket error").await;
            return true;
        }
        self.moved.is_some_and(|at| at.elapsed() < LATE_ERRORS)
    }
}

fn median(ms: &[u64]) -> Option<u64> {
    let mut ms = ms.to_vec();
    ms.sort_unstable();
    ms.get(ms.len() / 2).copied()
}

/// A small gain is not worth the brief picture refresh of a move.
fn worth_moving(direct: Duration, tailscale_ms: Option<u64>) -> bool {
    tailscale_ms.is_none_or(|ms| direct.as_secs_f64() * 1e3 < ms as f64 * 0.9)
}

/// Decides when to look for a path. Ends when there is nothing left to try.
async fn search(
    token: u64,
    ipv6: bool,
    send: impl Fn(String) -> bool,
    mut answers: mpsc::Receiver<Answer>,
    ready: mpsc::Sender<Ready>,
    mut lost: mpsc::Receiver<()>,
) {
    let mut delay = FIRST_DELAY;
    let (mut id, mut failures, mut losses, mut rechecked) = (0_u64, 0, 0, false);
    loop {
        tokio::time::sleep(delay).await;
        id += 1;
        // Some networks reach different servers from different addresses. Ask the second
        // provider only after the first was not enough.
        let again = failures > 0;
        let mut start = serde_json::json!({"type": "direct-start", "id": id});
        if again {
            start["fallback"] = true.into();
        }
        if !send(start.to_string()) {
            return;
        }
        let answer = tokio::time::timeout(ANSWER_TIMEOUT, async {
            loop {
                match answers.recv().await {
                    Some(answer) if answer.id == id => return Some(answer),
                    Some(_) => {}
                    None => return None,
                }
            }
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
        if answer.reason.as_deref() == Some("already-direct") {
            // It can still fall back to a relay soon after connecting.
            if rechecked {
                return;
            }
            rechecked = true;
            delay = Duration::from_secs(30);
            continue;
        }
        let moved = attempt(token, ipv6, &answer, again, &send, &ready, &mut lost)
            .await
            .unwrap_or(false);
        if moved {
            losses += 1;
            failures = 0;
            delay = Duration::from_secs(5) * losses;
            if losses > MAX_LOSSES {
                return;
            }
        } else {
            failures += 1;
            delay = Duration::from_secs(1);
            if failures > 1 {
                return;
            }
        }
    }
}

/// Returns whether the session used the path, after that ends.
async fn attempt(
    token: u64,
    ipv6: bool,
    answer: &Answer,
    again: bool,
    send: &impl Fn(String) -> bool,
    ready: &mpsc::Sender<Ready>,
    lost: &mut mpsc::Receiver<()>,
) -> Result<bool> {
    let hosts: Vec<SocketAddr> = answer
        .addresses
        .iter()
        .filter_map(|text| text.parse::<SocketAddrV4>().ok())
        .filter(|address| address.port() != 0)
        .map(SocketAddr::V4)
        .take(8)
        .collect();
    anyhow::ensure!(!hosts.is_empty(), "the host has no public address");
    let keys = base64::engine::general_purpose::STANDARD.decode(&answer.key)?;
    anyhow::ensure!(keys.len() == KEY * 2, "invalid key");
    // The first half is for packets from the host, the second for packets to it.
    let opener = Opener::new(&keys[..KEY])?;
    let sealer = Sealer::new(&keys[KEY..])?;
    let outer = bind((Ipv4Addr::UNSPECIFIED, 0).into())?;
    let loopback = if ipv6 {
        (Ipv6Addr::LOCALHOST, 0).into()
    } else {
        (Ipv4Addr::LOCALHOST, 0).into()
    };
    let inner = bind(loopback).context("tunnel socket")?;
    let mine = public_addresses(&outer, CLOUDFLARE, GOOGLE, again).await;
    if !mine.is_empty() {
        let mine: Vec<_> = mine.iter().map(ToString::to_string).collect();
        send(
            serde_json::json!({"type": "direct-addresses", "id": answer.id, "addresses": mine})
                .to_string(),
        );
    }
    while lost.try_recv().is_ok() {}
    Ok(carry(outer, inner, hosts, token, sealer, opener, ready, lost).await)
}

#[allow(clippy::too_many_arguments)]
async fn carry(
    outer: UdpSocket,
    inner: UdpSocket,
    hosts: Vec<SocketAddr>,
    token: u64,
    mut sealer: Sealer,
    mut opener: Opener,
    ready: &mpsc::Sender<Ready>,
    lost: &mut mpsc::Receiver<()>,
) -> bool {
    let started = Instant::now();
    let now = || started.elapsed().as_nanos() as u64;
    let mut host: Option<SocketAddr> = None;
    let mut session: Option<SocketAddr> = None;
    let mut rtts: Vec<Duration> = Vec::with_capacity(SAMPLES);
    let mut offered = false;
    let mut probe = tokio::time::interval(Duration::from_millis(50));
    probe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut from_net = vec![0_u8; 2048];
    let mut from_session = vec![0_u8; 2048];
    let mut sealed = Vec::with_capacity(2048);
    loop {
        tokio::select! {
            received = outer.recv_from(&mut from_net) => {
                // Windows reports a closed port at the other end as an error on the next
                // receive. The socket stays usable.
                let mut next = received.ok();
                let mut handled = 0;
                while let Some((len, from)) = next {
                    if let Some(packet) = opener.open(&mut from_net[..len]) {
                        if host.is_some() && packet.newest {
                            host = Some(from);
                        }
                        match packet.kind {
                            KIND_SESSION => {
                                if let Some(session) = session {
                                    let _ = inner.send_to(packet.payload, session).await;
                                }
                            }
                            KIND_PROBE => {
                                // The host's first packet opens this network for the reply.
                                sealer.seal(KIND_PROBE_ACK, packet.payload, &mut sealed);
                                let _ = outer.send_to(&sealed, from).await;
                                if host.is_none() {
                                    sealer.seal(KIND_PROBE, &now().to_be_bytes(), &mut sealed);
                                    let _ = outer.send_to(&sealed, from).await;
                                }
                            }
                            KIND_PROBE_ACK => {
                                if let Ok(sent) = packet.payload.try_into().map(u64::from_be_bytes)
                                    && let Some(rtt) = now().checked_sub(sent)
                                {
                                    host.get_or_insert(from);
                                    if !offered {
                                        rtts.push(Duration::from_nanos(rtt));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    handled += 1;
                    if handled == BATCH {
                        break;
                    }
                    next = outer.try_recv_from(&mut from_net).ok();
                }
                if !offered && rtts.len() >= SAMPLES && let Ok(via) = inner.local_addr() {
                    offered = true;
                    rtts.sort_unstable();
                    let _ = ready.try_send(Ready { via, rtt: rtts[rtts.len() / 2] });
                }
            }
            received = inner.recv_from(&mut from_session) => {
                let mut next = received.ok();
                let mut handled = 0;
                while let Some((len, from)) = next {
                    let packet = &from_session[..len];
                    // Another app can reach this port. Only this session knows the token that
                    // follows the two header bytes.
                    if let Some(host) = host
                        && packet.get(2..10) == Some(&token.to_le_bytes()[..])
                    {
                        session = Some(from);
                        sealer.seal(KIND_SESSION, packet, &mut sealed);
                        let _ = outer.send_to(&sealed, host).await;
                    }
                    handled += 1;
                    if handled == BATCH {
                        break;
                    }
                    next = inner.try_recv_from(&mut from_session).ok();
                }
            }
            _ = lost.recv() => return offered,
            _ = probe.tick() => {
                if !offered && started.elapsed() >= ROUTE_TIMEOUT {
                    return false;
                }
                if offered {
                    // The session's own pings keep the path open now. This covers a pause.
                    probe.reset_after(Duration::from_millis(500));
                }
                let targets = host.as_ref().map_or(&hosts[..], std::slice::from_ref);
                for target in targets {
                    sealer.seal(KIND_PROBE, &now().to_be_bytes(), &mut sealed);
                    let _ = outer.send_to(&sealed, target).await;
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "direct_tests.rs"]
mod tests;
