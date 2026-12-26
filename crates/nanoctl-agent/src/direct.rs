//! Direct connection: an encrypted path between the viewer and this host that
//! does not use Tailscale's relay. `features.direct_connection` turns it off.
//!
//! The tunnel carries the ordinary UDP session datagrams. On this side it hands
//! them to the session socket from this host's own address, so the session sees
//! the switch as a normal viewer roam and its hot paths do not change.
//! Addresses and one-time keys are exchanged over the authenticated WebSocket.
use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

/// First byte of every tunnel packet. STUN packets start with 0 or 1.
const MAGIC: u8 = 0xd1;
const HEADER: usize = 9;
const TAG: usize = 16;
const KEY: usize = 32;
const REPLAY_WINDOW: u64 = 2048;

const KIND_PROBE: u8 = 0;
const KIND_PROBE_ACK: u8 = 1;
const KIND_SESSION: u8 = 2;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const SILENCE_TIMEOUT: Duration = Duration::from_secs(15);
const STUN_TIMEOUT: Duration = Duration::from_millis(1_000);
/// Mobile carriers hand out nearby ports. Search a little below and further
/// above the ones the viewer saw, closest first.
const KNOCK_BELOW: u16 = 150;
const KNOCK_ABOVE: u16 = 400;
const KNOCK_PORTS: usize = 600;
const KNOCK_PASSES: usize = 2;
const MAX_VIEWER_ADDRESSES: usize = 8;
const MAX_VIEWER_IPS: usize = 2;
const BATCH: usize = 64;

const STUN_COOKIE: u32 = 0x2112_a442;
const CLOUDFLARE: &[&str] = &["stun.cloudflare.com:3478", "turn.cloudflare.com:3478"];
const GOOGLE: &[&str] = &["stun.l.google.com:19302", "stun.l.google.com:3478"];

fn aead_key(bytes: &[u8]) -> Result<LessSafeKey> {
    let key = UnboundKey::new(&AES_256_GCM, bytes).map_err(|_| anyhow::anyhow!("invalid key"))?;
    Ok(LessSafeKey::new(key))
}

fn nonce(counter: u64) -> Nonce {
    let mut bytes = [0_u8; 12];
    bytes[4..].copy_from_slice(&counter.to_be_bytes());
    Nonce::assume_unique_for_key(bytes)
}

/// Each key encrypts one direction of one attempt, so counters never repeat.
struct Sealer {
    key: LessSafeKey,
    counter: u64,
}

impl Sealer {
    fn new(key: &[u8]) -> Result<Self> {
        Ok(Self {
            key: aead_key(key)?,
            counter: 0,
        })
    }

    fn seal(&mut self, kind: u8, payload: &[u8], out: &mut Vec<u8>) {
        self.counter += 1;
        let mut header = [MAGIC; HEADER];
        header[1..].copy_from_slice(&self.counter.to_be_bytes());
        out.clear();
        out.extend_from_slice(&header);
        out.push(kind);
        out.extend_from_slice(payload);
        let tag = self
            .key
            .seal_in_place_separate_tag(nonce(self.counter), Aad::from(header), &mut out[HEADER..])
            .expect("a datagram is far below the AEAD size limit");
        out.extend_from_slice(tag.as_ref());
    }
}

/// Rejects packets that were already accepted or are too old to tell.
struct ReplayFilter {
    newest: u64,
    seen: [u64; (REPLAY_WINDOW / 64) as usize],
}

impl ReplayFilter {
    fn slot(counter: u64) -> (usize, u64) {
        let index = counter % REPLAY_WINDOW;
        ((index / 64) as usize, 1 << (index % 64))
    }

    fn is_fresh(&self, counter: u64) -> bool {
        if counter > self.newest {
            return true;
        }
        let (word, bit) = Self::slot(counter);
        self.newest - counter < REPLAY_WINDOW && self.seen[word] & bit == 0
    }

    fn accept(&mut self, counter: u64) {
        if counter > self.newest {
            if counter - self.newest >= REPLAY_WINDOW {
                self.seen.fill(0);
            } else {
                for skipped in self.newest + 1..counter {
                    let (word, bit) = Self::slot(skipped);
                    self.seen[word] &= !bit;
                }
            }
            self.newest = counter;
        }
        let (word, bit) = Self::slot(counter);
        self.seen[word] |= bit;
    }
}

struct Opened<'a> {
    kind: u8,
    payload: &'a [u8],
    newest: bool,
}

struct Opener {
    key: LessSafeKey,
    replay: ReplayFilter,
}

impl Opener {
    fn new(key: &[u8]) -> Result<Self> {
        Ok(Self {
            key: aead_key(key)?,
            replay: ReplayFilter {
                newest: 0,
                seen: [0; (REPLAY_WINDOW / 64) as usize],
            },
        })
    }

    fn open<'a>(&mut self, packet: &'a mut [u8]) -> Option<Opened<'a>> {
        if packet.len() < HEADER + 1 + TAG || packet[0] != MAGIC {
            return None;
        }
        let (header, body) = packet.split_at_mut(HEADER);
        let counter = u64::from_be_bytes(header[1..].try_into().ok()?);
        if !self.replay.is_fresh(counter) {
            return None;
        }
        let plain = self
            .key
            .open_in_place(nonce(counter), Aad::from(&*header), body)
            .ok()?;
        // Record the counter only after the packet proves to be genuine.
        let newest = counter > self.replay.newest;
        self.replay.accept(counter);
        let (kind, payload) = plain.split_first()?;
        Some(Opened {
            kind: *kind,
            payload,
            newest,
        })
    }
}

fn stun_request(id: &[u8; 12]) -> [u8; 20] {
    let mut packet = [0_u8; 20];
    packet[1] = 1;
    packet[4..8].copy_from_slice(&STUN_COOKIE.to_be_bytes());
    packet[8..].copy_from_slice(id);
    packet
}

fn parse_stun(packet: &[u8]) -> Option<([u8; 12], SocketAddrV4)> {
    if packet.get(..2)? != [1, 1] || packet.get(4..8)? != STUN_COOKIE.to_be_bytes() {
        return None;
    }
    let id = packet.get(8..20)?.try_into().ok()?;
    let mut rest = packet.get(20..)?;
    while rest.len() >= 4 {
        let kind = u16::from_be_bytes([rest[0], rest[1]]);
        let len = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
        let value = rest.get(4..4 + len)?;
        // XOR-MAPPED-ADDRESS, IPv4.
        if kind == 0x20 && len == 8 && value[1] == 1 {
            let port = u16::from_be_bytes([value[2], value[3]]) ^ (STUN_COOKIE >> 16) as u16;
            let ip = u32::from_be_bytes(value[4..].try_into().ok()?) ^ STUN_COOKIE;
            return Some((id, SocketAddrV4::new(Ipv4Addr::from(ip), port)));
        }
        rest = rest.get(4 + len.next_multiple_of(4)..).unwrap_or(&[]);
    }
    None
}

fn is_public(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || a >= 240
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (18..20).contains(&b)))
}

/// Asks where this socket appears from. Google is used only when it was
/// requested for a second attempt or when Cloudflare does not answer.
async fn public_addresses(
    socket: &UdpSocket,
    cloudflare: &[&str],
    google: &[&str],
    ask_google: bool,
) -> Vec<SocketAddrV4> {
    let mut found = Vec::new();
    if ask_google {
        found = ask_stun(socket, &[cloudflare, google].concat()).await;
    } else {
        found.extend(ask_stun(socket, cloudflare).await);
        if found.is_empty() {
            found = ask_stun(socket, google).await;
        }
    }
    found
}

/// Keep the STUN mapping on the socket that will accept the browser's QUIC connection.
#[cfg(feature = "web-viewer")]
pub(crate) async fn web_endpoint() -> Result<(std::net::UdpSocket, SocketAddr)> {
    let socket = bind((Ipv4Addr::UNSPECIFIED, 0).into())?;
    let addresses = public_addresses(&socket, CLOUDFLARE, GOOGLE, false).await;
    let address = addresses
        .into_iter()
        .find(|a| is_public(*a.ip()) && a.port() != 0)
        .context("no public WebTransport address")?;
    Ok((socket.into_std()?, address.into()))
}

async fn ask_stun(socket: &UdpSocket, names: &[&str]) -> Vec<SocketAddrV4> {
    let rng = SystemRandom::new();
    let deadline = tokio::time::Instant::now() + STUN_TIMEOUT;
    let mut waiting: Vec<([u8; 12], SocketAddr)> = Vec::new();
    for name in names {
        let mut id = [0_u8; 12];
        if rng.fill(&mut id).is_err() {
            continue;
        }
        if let Ok(Ok(mut hosts)) =
            tokio::time::timeout_at(deadline, tokio::net::lookup_host(name)).await
            && let Some(server) = hosts.find(SocketAddr::is_ipv4)
        {
            waiting.push((id, server));
        }
    }
    let mut found = Vec::new();
    let mut resend = tokio::time::interval(Duration::from_millis(250));
    let mut buf = [0_u8; 1500];
    while !waiting.is_empty() {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            _ = resend.tick() => {
                for (id, server) in &waiting {
                    let _ = socket.send_to(&stun_request(id), server).await;
                }
            }
            received = socket.recv_from(&mut buf) => {
                let Ok((len, from)) = received else { continue };
                if let Some((id, address)) = parse_stun(&buf[..len])
                    && let Some(at) = waiting.iter().position(|sent| *sent == (id, from))
                {
                    waiting.swap_remove(at);
                    found.push(address);
                }
            }
        }
    }
    found
}

/// True when one network address used different ports for different servers.
fn port_varies(addresses: &[SocketAddrV4]) -> bool {
    addresses.iter().enumerate().any(|(at, a)| {
        addresses[..at]
            .iter()
            .any(|b| a.ip() == b.ip() && a.port() != b.port())
    })
}

/// Where to send the first packets. The viewer's network can use a port that
/// neither side has seen, so nearby ports follow the ones it reported.
/// Searching needs a stable port on this side. Otherwise every try would open
/// another mapping on this host's router.
fn knock_plan(viewer: &[SocketAddrV4], host_port_varies: bool) -> Vec<SocketAddrV4> {
    let mut ips: Vec<Ipv4Addr> = Vec::new();
    for address in viewer {
        if !ips.contains(address.ip()) && ips.len() < MAX_VIEWER_IPS {
            ips.push(*address.ip());
        }
    }
    let fixed = !port_varies(viewer)
        && ips
            .iter()
            .any(|ip| viewer.iter().filter(|seen| seen.ip() == ip).count() > 1);
    let search = !host_port_varies && !fixed;
    let lanes: Vec<Vec<u16>> = ips
        .iter()
        .map(|ip| {
            let mut seen: Vec<u16> = viewer
                .iter()
                .filter(|address| address.ip() == ip)
                .map(SocketAddrV4::port)
                .collect();
            seen.sort_unstable();
            seen.dedup();
            if !search {
                return seen;
            }
            let first = seen[0].saturating_sub(KNOCK_BELOW).max(1024);
            let last = seen[seen.len() - 1].saturating_add(KNOCK_ABOVE);
            let mut ports: Vec<u16> = (first.min(seen[0])..=last).collect();
            ports.sort_by_key(|port| seen.iter().map(|near| near.abs_diff(*port)).min());
            ports.truncate(KNOCK_PORTS);
            ports
        })
        .collect();
    let longest = lanes.iter().map(Vec::len).max().unwrap_or(0);
    (0..longest)
        .flat_map(|at| {
            ips.iter()
                .zip(&lanes)
                .filter_map(move |(ip, ports)| Some(SocketAddrV4::new(*ip, *ports.get(at)?)))
        })
        .collect()
}

fn parse_viewer_addresses(message: &Value, allow_private: bool) -> Vec<SocketAddrV4> {
    message["addresses"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_str()?.parse::<SocketAddrV4>().ok())
        .filter(|address| address.port() != 0 && (allow_private || is_public(*address.ip())))
        .take(MAX_VIEWER_ADDRESSES)
        .collect()
}

fn bind(address: SocketAddr) -> Result<UdpSocket> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(address),
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    // A keyframe arrives in a burst. Best effort: the OS can refuse the size.
    let _ = socket.set_send_buffer_size(2 * 1024 * 1024);
    let _ = socket.set_recv_buffer_size(2 * 1024 * 1024);
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    Ok(UdpSocket::from_std(socket.into())?)
}

pub struct DirectPath {
    id: u64,
    viewer: mpsc::Sender<Vec<SocketAddrV4>>,
    allow_private: bool,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for DirectPath {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl DirectPath {
    /// Starts one attempt. `relayed` resolves to false when Tailscale already
    /// has a direct path. No public server is contacted in that case.
    pub fn start(
        message: &Value,
        session: SocketAddr,
        relayed: impl Future<Output = bool> + Send + 'static,
        outgoing: mpsc::Sender<Value>,
    ) -> Option<Self> {
        Self::start_with(message, session, relayed, outgoing, CLOUDFLARE, GOOGLE)
    }

    fn start_with(
        message: &Value,
        session: SocketAddr,
        relayed: impl Future<Output = bool> + Send + 'static,
        outgoing: mpsc::Sender<Value>,
        cloudflare: &'static [&'static str],
        google: &'static [&'static str],
    ) -> Option<Self> {
        let id = message["id"].as_u64()?;
        let ask_google = message["fallback"] == true;
        let (viewer, addresses) = mpsc::channel(2);
        let task = tokio::spawn(async move {
            let refuse = |reason: &str| json!({"type":"direct-answer","id":id,"reason":reason});
            if !relayed.await {
                let _ = outgoing.send(refuse("already-direct")).await;
                return;
            }
            let result = async {
                let outer = bind((Ipv4Addr::UNSPECIFIED, 0).into())?;
                let host = public_addresses(&outer, cloudflare, google, ask_google).await;
                ensure!(!host.is_empty(), "no public address found");
                let mut keys = [0_u8; KEY * 2];
                SystemRandom::new()
                    .fill(&mut keys)
                    .map_err(|_| anyhow::anyhow!("no randomness"))?;
                Ok((outer, host, keys))
            }
            .await;
            let (outer, host, keys) = match result {
                Ok(ready) => ready,
                Err(error) => {
                    tracing::info!(%error, "Direct connection unavailable");
                    let _ = outgoing.send(refuse("no-address")).await;
                    return;
                }
            };
            let host_port_varies = port_varies(&host);
            let mut unique = host;
            unique.sort_unstable();
            unique.dedup();
            let answer = {
                use base64::Engine as _;
                json!({
                    "type": "direct-answer",
                    "id": id,
                    "addresses": unique.iter().map(ToString::to_string).collect::<Vec<_>>(),
                    "key": base64::engine::general_purpose::STANDARD.encode(keys),
                })
            };
            if outgoing.send(answer).await.is_err() {
                return;
            }
            match run(outer, session, &keys, host_port_varies, addresses).await {
                Ok(end) => tracing::info!(end, "Direct connection ended"),
                Err(error) => tracing::info!(%error, "Direct connection failed"),
            }
        });
        Some(Self {
            id,
            viewer,
            allow_private: session.ip().is_loopback(),
            task,
        })
    }

    /// The viewer's own public addresses, one per server it asked. Repeats are
    /// kept because they show that its network does not change the port.
    pub fn viewer_addresses(&self, message: &Value) {
        if message["id"].as_u64() == Some(self.id) {
            let _ = self
                .viewer
                .try_send(parse_viewer_addresses(message, self.allow_private));
        }
    }
}

async fn run(
    outer: UdpSocket,
    session: SocketAddr,
    keys: &[u8; KEY * 2],
    host_port_varies: bool,
    mut addresses: mpsc::Receiver<Vec<SocketAddrV4>>,
) -> Result<&'static str> {
    // The session accepts this host's own tailnet address, and still checks the
    // session token inside every datagram.
    let inner = Arc::new(bind(SocketAddr::new(session.ip(), 0)).context("tunnel socket")?);
    let mut sealer = Sealer::new(&keys[..KEY])?;
    let mut opener = Opener::new(&keys[KEY..])?;
    let started = Instant::now();
    let mut heard = started;
    let mut viewer: Option<SocketAddr> = None;
    let mut knocks: VecDeque<SocketAddrV4> = VecDeque::new();
    let mut knocks_sent = 0_u32;
    let mut knocking_since = started;
    let mut knock = tokio::time::interval(Duration::from_millis(2));
    knock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut check = tokio::time::interval(Duration::from_millis(500));
    let mut from_net = vec![0_u8; 2048];
    let mut from_session = vec![0_u8; 2048];
    let mut sealed = Vec::with_capacity(2048);
    loop {
        tokio::select! {
            received = outer.recv_from(&mut from_net) => {
                // Windows reports a closed port at the other end as an error
                // on the next receive. The socket stays usable.
                let mut next = received.ok();
                let mut handled = 0;
                while let Some((len, from)) = next {
                    if let Some(packet) = opener.open(&mut from_net[..len]) {
                        heard = Instant::now();
                        if viewer.is_none() {
                            tracing::info!(
                                tries = knocks_sent,
                                after_ms = started.elapsed().as_millis() as u64,
                                "Direct connection open"
                            );
                            knocks.clear();
                        }
                        if viewer.is_none() || packet.newest {
                            viewer = Some(from);
                        }
                        match packet.kind {
                            KIND_PROBE => {
                                sealer.seal(KIND_PROBE_ACK, packet.payload, &mut sealed);
                                let _ = outer.send_to(&sealed, from).await;
                            }
                            KIND_SESSION => {
                                let _ = inner.send_to(packet.payload, session).await;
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
            }
            received = inner.recv_from(&mut from_session), if viewer.is_some() => {
                let mut next = received.ok();
                let mut handled = 0;
                while let Some((len, from)) = next {
                    if from == session && let Some(viewer) = viewer {
                        sealer.seal(KIND_SESSION, &from_session[..len], &mut sealed);
                        let _ = outer.send_to(&sealed, viewer).await;
                    }
                    handled += 1;
                    if handled == BATCH {
                        break;
                    }
                    next = inner.try_recv_from(&mut from_session).ok();
                }
            }
            Some(seen) = addresses.recv() => {
                if viewer.is_none() {
                    let plan = knock_plan(&seen, host_port_varies);
                    knocks = std::iter::repeat_n(plan, KNOCK_PASSES).flatten().collect();
                    knocking_since = Instant::now();
                    knocks_sent = 0;
                }
            }
            _ = knock.tick(), if !knocks.is_empty() => {
                // About one packet each millisecond, whatever the timer precision.
                let due = knocking_since.elapsed().as_millis() as u32 + 1;
                for _ in 0..due.saturating_sub(knocks_sent).min(20) {
                    let Some(target) = knocks.pop_front() else { break };
                    sealer.seal(KIND_PROBE, &[], &mut sealed);
                    let _ = outer.send_to(&sealed, target).await;
                    knocks_sent += 1;
                }
            }
            _ = check.tick() => {
                if viewer.is_none() && started.elapsed() >= CONNECT_TIMEOUT {
                    return Ok("no direct route");
                }
                if viewer.is_some() && heard.elapsed() >= SILENCE_TIMEOUT {
                    return Ok("viewer left");
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "direct_tests.rs"]
mod tests;
