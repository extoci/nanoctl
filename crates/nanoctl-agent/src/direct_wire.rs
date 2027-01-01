//! Packets of the direct connection, and the question "where do I appear from?".
//! This host and the Mac and Windows app compile the same file.
//! `apps/ios/Nanoctl/DirectPath.swift` is the iPhone's copy.
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use anyhow::Result;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::net::UdpSocket;

/// First byte of every tunnel packet. STUN packets start with 0 or 1.
pub const MAGIC: u8 = 0xd1;
pub const HEADER: usize = 9;
const TAG: usize = 16;
pub const KEY: usize = 32;
pub const REPLAY_WINDOW: u64 = 2048;

pub const KIND_PROBE: u8 = 0;
pub const KIND_PROBE_ACK: u8 = 1;
pub const KIND_SESSION: u8 = 2;

const STUN_TIMEOUT: Duration = Duration::from_millis(1_000);
pub const STUN_COOKIE: u32 = 0x2112_a442;
pub const CLOUDFLARE: &[&str] = &["stun.cloudflare.com:3478", "turn.cloudflare.com:3478"];
pub const GOOGLE: &[&str] = &["stun.l.google.com:19302", "stun.l.google.com:3478"];

pub fn aead_key(bytes: &[u8]) -> Result<LessSafeKey> {
    let key = UnboundKey::new(&AES_256_GCM, bytes).map_err(|_| anyhow::anyhow!("invalid key"))?;
    Ok(LessSafeKey::new(key))
}

pub fn nonce(counter: u64) -> Nonce {
    let mut bytes = [0_u8; 12];
    bytes[4..].copy_from_slice(&counter.to_be_bytes());
    Nonce::assume_unique_for_key(bytes)
}

/// Each key encrypts one direction of one attempt, so counters never repeat.
pub struct Sealer {
    key: LessSafeKey,
    counter: u64,
}

impl Sealer {
    pub fn new(key: &[u8]) -> Result<Self> {
        Ok(Self {
            key: aead_key(key)?,
            counter: 0,
        })
    }

    pub fn seal(&mut self, kind: u8, payload: &[u8], out: &mut Vec<u8>) {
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
pub struct ReplayFilter {
    pub newest: u64,
    pub seen: [u64; (REPLAY_WINDOW / 64) as usize],
}

impl ReplayFilter {
    fn slot(counter: u64) -> (usize, u64) {
        let index = counter % REPLAY_WINDOW;
        ((index / 64) as usize, 1 << (index % 64))
    }

    pub fn is_fresh(&self, counter: u64) -> bool {
        if counter > self.newest {
            return true;
        }
        let (word, bit) = Self::slot(counter);
        self.newest - counter < REPLAY_WINDOW && self.seen[word] & bit == 0
    }

    pub fn accept(&mut self, counter: u64) {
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

pub struct Opened<'a> {
    pub kind: u8,
    pub payload: &'a [u8],
    pub newest: bool,
}

pub struct Opener {
    key: LessSafeKey,
    replay: ReplayFilter,
}

impl Opener {
    pub fn new(key: &[u8]) -> Result<Self> {
        Ok(Self {
            key: aead_key(key)?,
            replay: ReplayFilter {
                newest: 0,
                seen: [0; (REPLAY_WINDOW / 64) as usize],
            },
        })
    }

    pub fn open<'a>(&mut self, packet: &'a mut [u8]) -> Option<Opened<'a>> {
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

pub fn stun_request(id: &[u8; 12]) -> [u8; 20] {
    let mut packet = [0_u8; 20];
    packet[1] = 1;
    packet[4..8].copy_from_slice(&STUN_COOKIE.to_be_bytes());
    packet[8..].copy_from_slice(id);
    packet
}

pub fn parse_stun(packet: &[u8]) -> Option<([u8; 12], SocketAddrV4)> {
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

/// Asks where this socket appears from. Google is used only when it was
/// requested for a second attempt or when Cloudflare does not answer.
pub async fn public_addresses(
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

pub fn bind(address: SocketAddr) -> Result<UdpSocket> {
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
