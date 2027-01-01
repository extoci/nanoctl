#![cfg_attr(not(feature = "media"), allow(dead_code))]
#[cfg(all(windows, feature = "media"))]
#[path = "udp_segmentation.rs"]
mod segmentation;
#[cfg(all(windows, feature = "media"))]
#[path = "video_deadlines.rs"]
mod video_deadlines;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use tokio::net::UdpSocket;
use tokio::sync::watch;

#[cfg(feature = "udp")]
use crate::codec::VideoCodec;
#[cfg(any(feature = "media", test))]
use crate::gamepad_wire::encode_feedback;
use crate::gamepad_wire::{
    FeedbackMessage, GAMEPAD_FEEDBACK_MAX_PAYLOAD, encode_feedback_into, transient_feedback_lane,
};

/// Wire protocol version encoded in the top 2 bits of byte 0.
pub const UDP_PROTO_VERSION: u8 = 1;
/// Client capability flag in `Hello.flags` (and echoed in `HelloAck.flags`):
/// receiver understands `PacketKind::VideoFec` GF(2^8) Reed-Solomon parity shards.
pub const UDP_CAP_VIDEO_FEC: u8 = 1 << 0;
/// Client capability flag in `Hello.flags` (and echoed in `HelloAck.flags`):
/// the host startup pipeline guarantees a connected keyframe, so the viewer
/// does not need to send the compatibility startup keyframe request.
pub const UDP_CAP_CONNECTED_KEYFRAME: u8 = 1 << 1;
/// The viewer can acknowledge a contiguous prefix of the opening keyframe.
pub const UDP_CAP_VIDEO_PROGRESS: u8 = 1 << 2;
const UDP_CAP_SUPPORTED: u8 =
    UDP_CAP_VIDEO_FEC | UDP_CAP_CONNECTED_KEYFRAME | UDP_CAP_VIDEO_PROGRESS;
// Outer Video header only. The video payload, cached repairs and FEC stay identical.
const UDP_VIDEO_REQUEST_PROGRESS: u8 = 1 << 1;
// Four groups fit in the startup window. One lost receipt still leaves
// room for the next cumulative one without waiting for a pacing tick.
const VIDEO_PROGRESS_INTERVAL: u16 = 5;
/// Fixed header size: `[u8 version_and_kind][u8 flags][u64 session_token LE]`.
pub const UDP_HEADER_LEN: usize = 10;
/// Maximum video chunk payload inside a UDP `Video` packet so the complete
/// datagram (`10B UDP header + <=17B DCVideo header + 1160B payload = 1187B`)
/// stays below Tailscale's 1280-byte WireGuard MTU with zero IP fragmentation.
pub const UDP_VIDEO_CHUNK: usize = 1160;
const UDP_GAMEPAD_FEEDBACK_SEQUENCE_LEN: usize = 4;
const UDP_GAMEPAD_FEEDBACK_LANES: usize = 8;

// Video packets carry a compact sequence/flags header and optional fragment
// indices. The fragmenter borrows the frame and writes directly into the
// pooled datagram. Repair and FEC copies live behind the UDP sink boundary.
const VIDEO_FLAG_KEYFRAME: u8 = 1;
const VIDEO_FLAG_FRAGMENTED: u8 = 2;
const VIDEO_FLAG_TIMESTAMP: u8 = 4;

#[cfg(test)]
pub(crate) const VIDEO_FRAGMENT_HEADER_MAX_LEN: usize = 5 + 4 + 8;

pub(crate) struct VideoFragmenter<'a> {
    seq: u32,
    flags: u8,
    parts: u16,
    timestamped: bool,
    sent_ms: u64,
    data: &'a [u8],
    chunk: usize,
}

impl<'a> VideoFragmenter<'a> {
    pub(crate) fn new(seq: u32, is_keyframe: bool, data: &'a [u8], chunk: usize) -> Self {
        let timestamped = Self::timestamped(seq, is_keyframe);
        let sent_ms = if timestamped {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default()
        } else {
            0
        };
        Self::new_inner(seq, is_keyframe, data, chunk, sent_ms)
    }

    #[cfg(test)]
    pub(crate) fn new_with_sent_ms_for_test(
        seq: u32,
        is_keyframe: bool,
        data: &'a [u8],
        chunk: usize,
        sent_ms: u64,
    ) -> Self {
        Self::new_inner(seq, is_keyframe, data, chunk, sent_ms)
    }

    fn new_inner(seq: u32, is_keyframe: bool, data: &'a [u8], chunk: usize, sent_ms: u64) -> Self {
        let parts = data.len().div_ceil(chunk).max(1) as u16;
        let timestamped = Self::timestamped(seq, is_keyframe);
        let mut flags = if is_keyframe { VIDEO_FLAG_KEYFRAME } else { 0 };
        if parts > 1 {
            flags |= VIDEO_FLAG_FRAGMENTED;
        }
        Self {
            seq,
            flags,
            parts,
            timestamped,
            sent_ms,
            data,
            chunk,
        }
    }

    #[inline]
    fn timestamped(seq: u32, is_keyframe: bool) -> bool {
        is_keyframe || seq.is_multiple_of(16)
    }

    #[inline]
    pub(crate) fn parts(&self) -> u16 {
        self.parts
    }

    #[inline]
    fn includes_timestamp(&self, part: u16) -> bool {
        // iOS samples transit on receipt. Keep both the first sample and
        // the final paced packet, even if the first packet needs repair.
        self.timestamped && (part == 0 || part == self.parts - 1)
    }

    #[inline]
    pub(crate) fn header_len_for_part(&self, part: u16) -> usize {
        5 + usize::from(self.parts > 1) * 4 + usize::from(self.includes_timestamp(part)) * 8
    }

    #[inline]
    pub(crate) fn total_message_bytes(&self) -> usize {
        let base_header = 5 + usize::from(self.parts > 1) * 4;
        let timestamps = if self.timestamped {
            self.parts.min(2)
        } else {
            0
        };
        usize::from(self.parts) * base_header + usize::from(timestamps) * 8 + self.data.len()
    }

    #[inline]
    pub(crate) fn wire_bytes(&self) -> usize {
        self.total_message_bytes() + usize::from(self.parts) * UDP_HEADER_LEN
    }

    #[inline]
    fn part_payload(&self, part: u16) -> &'a [u8] {
        let start = usize::from(part) * self.chunk;
        let end = (start + self.chunk).min(self.data.len());
        &self.data[start..end]
    }

    #[inline]
    fn append_part_into(&self, part: u16, chunk: &[u8], dst: &mut Vec<u8>) {
        let include_timestamp = self.includes_timestamp(part);
        let flags = if include_timestamp {
            self.flags | VIDEO_FLAG_TIMESTAMP
        } else {
            self.flags
        };
        dst.extend_from_slice(&self.seq.to_le_bytes());
        dst.push(flags);
        if self.parts > 1 {
            dst.extend_from_slice(&part.to_le_bytes());
            dst.extend_from_slice(&self.parts.to_le_bytes());
        }
        if include_timestamp {
            dst.extend_from_slice(&self.sent_ms.to_le_bytes());
        }
        dst.extend_from_slice(chunk);
    }

    fn write_datagram(&self, part: u16, token: u64, dst: &mut Vec<u8>) -> &'a [u8] {
        let chunk = self.part_payload(part);
        begin_packet(
            PacketKind::Video,
            self.flags & VIDEO_FLAG_KEYFRAME,
            token,
            self.header_len_for_part(part) + chunk.len(),
            dst,
        );
        self.append_part_into(part, chunk, dst);
        chunk
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn write_part_into(&self, part: u16, dst: &mut Vec<u8>) {
        dst.clear();
        self.append_part_into(part, self.part_payload(part), dst);
    }
}

/// A receipt frees space inside the original startup window. Every paced byte
/// consumes space, including bytes sent by the normal timer while an ACK is in
/// flight. Thus a delayed receipt cannot be spent on top of the timed rate.
struct StartupWindow {
    seq: u32,
    sent: u16,
    confirmed: u16,
    outstanding: usize,
}

impl StartupWindow {
    fn confirm(&mut self, seq: u32, parts: u16) -> bool {
        if seq != self.seq
            || parts <= self.confirmed
            || parts > self.sent
            || !parts.is_multiple_of(VIDEO_PROGRESS_INTERVAL)
        {
            return false;
        }
        // Only full, non-final fragments are eligible. Leave the first
        // packet's extra timestamp charged for the lifetime of the frame.
        let bytes = usize::from(parts - self.confirmed) * (UDP_HEADER_LEN + 9 + UDP_VIDEO_CHUNK);
        let Some(outstanding) = self.outstanding.checked_sub(bytes) else {
            return false;
        };
        self.outstanding = outstanding;
        self.confirmed = parts;
        true
    }
}

/// Shares one byte budget across new video and repairs.
struct UdpPacer {
    lan_frame_credit: bool,
    lan_until: Option<Instant>,
    target_bytes_per_second: f64,
    frame_floor: f64,
    repair_floor: f64,
    tokens: f64,
    last_refill: Instant,
    frame_credit: f64,
    // Unused part of the one-shot startup grant. Every paced byte consumes it.
    startup_credit: f64,
    startup_window: Option<StartupWindow>,
    congested_until: Option<Instant>,
    clean_until: Option<Instant>,
    last_frame_at: Option<Instant>,
    rtt_floor_ms: Option<u16>,
}

impl UdpPacer {
    const HEADROOM: f64 = 1.5;
    /// Pace on a link that just proved clean. At the normal pace one large frame
    /// takes most of a frame interval to leave, and the frames behind it wait.
    /// Going faster than this mostly moves the wait into the network's queue.
    const CLEAN_HEADROOM: f64 = 2.5;
    const MIN_TARGET_KBPS: u32 = 250;
    const BURST_BYTES: f64 = (4 * (UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 17)) as f64;
    const TIMER_CREDIT: Duration = Duration::from_millis(3);
    const MIN_SLEEP: Duration = Duration::from_millis(1);
    // Leave time for network jitter and repair within the viewer's 400ms delta
    // and 1.2s keyframe assembly windows, including on older viewers.
    const DELTA_PACING_BUDGET: Duration = Duration::from_millis(100);
    const KEYFRAME_PACING_BUDGET: Duration = Duration::from_millis(600);
    // One bounded startup burst: the network is necessarily idle before the first
    // decodable frame, so smoothing that small IDR at the conservative startup rate
    // only delays playback. A capable viewer can free space in this window
    // by confirming receipt. The timer never depends on that feedback.
    const INITIAL_KEYFRAME_BURST_BYTES: usize = 24 * 1024;
    // Line-rate bursting covers typical delta frames fully (48KB is a 20Mbps
    // 60fps frame) and the latency-critical head of a keyframe, while bounding
    // the worst transient queue a congestion-detection miss can create.
    const FRAME_BURST_CAP: f64 = (48 * 1024) as f64;
    const CONGESTION_MEMORY: Duration = Duration::from_secs(4);
    const CLEAN_FEEDBACK_FRESHNESS: Duration = Duration::from_secs(2);
    // A game that fills the host delays Pongs by 10 to 20 ms on an idle LAN.
    // Spreading frames cannot shorten that delay, it only adds to it. This is
    // the same allowance that the bitrate controller uses.
    const RTT_ALLOWANCE_MS: u32 = 30;

    fn new(now: Instant) -> Self {
        let initial_rate = Self::target_rate(Self::MIN_TARGET_KBPS);
        Self {
            lan_frame_credit: false,
            lan_until: None,
            target_bytes_per_second: initial_rate,
            frame_floor: 0.0,
            repair_floor: 0.0,
            tokens: Self::BURST_BYTES,
            last_refill: now,
            frame_credit: 0.0,
            startup_credit: 0.0,
            startup_window: None,
            congested_until: None,
            clean_until: None,
            last_frame_at: None,
            rtt_floor_ms: None,
        }
    }

    fn start_frame(&mut self, wire_bytes: usize, target_kbps: u32, keyframe: bool, now: Instant) {
        self.startup_credit = 0.0;
        self.startup_window = None;
        if self.last_frame_at.is_some_and(|last| {
            now.saturating_duration_since(last) >= Self::CLEAN_FEEDBACK_FRESHNESS
        }) {
            self.reset_path(now);
        }
        self.last_frame_at = Some(now);
        // Price the idle gap at the old rate, but cap the earned bytes by
        // the frame about to be sent. A small delta must not limit the next one.
        // The Lab can spend up to 20 ms of target video bytes on a delta.
        // Never grant tokens or change the refill rate. Keep keyframes bounded.
        let cap = if self.lan_frame_credit && !keyframe && self.repair_floor == 0.0 {
            (f64::from(target_kbps) * 2.5).clamp(Self::FRAME_BURST_CAP, 96.0 * 1024.0)
        } else {
            Self::FRAME_BURST_CAP
        };
        self.frame_credit = (wire_bytes as f64).min(cap);
        self.refill(now);
        let budget = if keyframe {
            Self::KEYFRAME_PACING_BUDGET
        } else {
            Self::DELTA_PACING_BUDGET
        };
        self.target_bytes_per_second = Self::target_rate(target_kbps);
        // A scene change can exceed the encoder's average bitrate. Spread
        // that frame over its budget when the ordinary rate would take longer.
        self.frame_floor = wire_bytes as f64 / budget.as_secs_f64();
        self.tokens = self.tokens.min(self.credit_ceiling(now));
    }

    fn start_initial_keyframe_frame(&mut self, wire_bytes: usize, target_kbps: u32, now: Instant) {
        self.start_frame(wire_bytes, target_kbps, true, now);
        self.startup_credit = wire_bytes.min(Self::INITIAL_KEYFRAME_BURST_BYTES) as f64;
        self.tokens = self.tokens.max(self.startup_credit);
    }

    fn begin_startup_window(&mut self, seq: u32, now: Instant) -> bool {
        if self.startup_credit == 0.0 || self.congested_until.is_some_and(|until| now < until) {
            return false;
        }
        self.startup_window = Some(StartupWindow {
            seq,
            sent: 0,
            confirmed: 0,
            outstanding: Self::INITIAL_KEYFRAME_BURST_BYTES - self.startup_credit as usize,
        });
        true
    }

    fn finish_frame(&mut self, now: Instant) {
        self.refill(now);
        self.frame_floor = 0.0;
        self.frame_credit = self.frame_credit.min(Self::FRAME_BURST_CAP);
        self.startup_credit = 0.0;
        self.startup_window = None;
        self.tokens = self.tokens.min(self.credit_ceiling(now));
    }

    fn set_repair_rate(&mut self, bytes_per_second: f64, now: Instant) {
        self.refill(now);
        self.repair_floor = bytes_per_second;
        self.tokens = self.tokens.min(self.credit_ceiling(now));
    }

    /// Updates the congestion estimate from the viewer's feedback. Loss or an
    /// RTT inflated well above its observed floor means the link is saturated
    /// and frames must keep spreading; a clean report proves the feedback loop
    /// works. Only fresh reports of delivered media permit frame bursts.
    fn note_link_stats(&mut self, received: u32, lost: u32, rtt_ms: u16, now: Instant) {
        self.refill(now);
        if rtt_ms > 0 {
            self.rtt_floor_ms = Some(match self.rtt_floor_ms {
                Some(floor) => floor.min(rtt_ms),
                None => rtt_ms,
            });
        }
        let inflated = match self.rtt_floor_ms {
            Some(floor) if rtt_ms > 0 => {
                let floor = u32::from(floor).max(2);
                u32::from(rtt_ms) > floor + (floor / 2 + 8).max(Self::RTT_ALLOWANCE_MS)
            }
            _ => false,
        };
        // RTT-only reports can revoke extra credit but cannot renew it.
        if self.lan_frame_credit {
            if lost > 0
                || !(1..=8).contains(&rtt_ms)
                || self
                    .rtt_floor_ms
                    .is_some_and(|floor| rtt_ms.saturating_sub(floor) >= 2)
            {
                self.lan_until = None;
            } else if received >= 30 && self.congested_until.is_none_or(|until| now >= until) {
                self.lan_until = Some(now + Self::CLEAN_FEEDBACK_FRESHNESS);
            }
        }
        if lost > 0 || inflated {
            self.startup_window = None;
            self.congested_until = Some(now + Self::CONGESTION_MEMORY);
            self.clean_until = None;
        } else if received > 0 && self.congested_until.is_none_or(|until| now >= until) {
            self.clean_until = Some(now + Self::CLEAN_FEEDBACK_FRESHNESS);
        }
        self.tokens = self.tokens.min(self.credit_ceiling(now));
    }

    fn reset_path(&mut self, now: Instant) {
        self.lan_until = None;
        self.startup_window = None;
        self.clean_until = None;
        self.rtt_floor_ms = None;
        self.last_frame_at = None;
        self.frame_credit = 0.0;
        self.startup_credit = 0.0;
        self.refill(now);
    }

    fn start_repair(
        &mut self,
        bytes: usize,
        keyframe: bool,
        arrival: Instant,
        now: Instant,
    ) -> Option<Instant> {
        self.startup_window = None;
        self.lan_until = None;
        self.frame_credit = self.frame_credit.min(Self::FRAME_BURST_CAP);
        let budget = if keyframe {
            KEYFRAME_REPAIR_BUDGET
        } else {
            DELTA_REPAIR_BUDGET
        };
        let deadline = arrival + budget;
        if now >= deadline {
            return None;
        }
        // Use the same byte budget as live video. Size this batch to leave
        // room for scheduling and new packets before the request expires.
        let remaining = deadline.duration_since(now);
        let pacing_window = remaining.mul_f64(0.75).max(budget / 2);
        self.set_repair_rate(bytes as f64 / pacing_window.as_secs_f64(), now);
        Some(deadline)
    }

    fn target_rate(kbps: u32) -> f64 {
        f64::from(kbps.max(Self::MIN_TARGET_KBPS)) * 125.0 * Self::HEADROOM
    }

    fn clean(&self, now: Instant) -> bool {
        self.clean_until.is_some_and(|until| now < until)
            && self.congested_until.is_none_or(|until| now >= until)
    }

    fn rate(&self, now: Instant) -> f64 {
        let boost = if self.clean(now) {
            Self::CLEAN_HEADROOM / Self::HEADROOM
        } else {
            1.0
        };
        (self.target_bytes_per_second * boost)
            .max(self.frame_floor)
            .max(self.repair_floor)
    }

    /// Charges bytes only when the caller can send them. A caller that sleeps
    /// must check again with the actual wake time before sending.
    #[cfg(test)]
    fn delay_for(&mut self, bytes: usize, now: Instant) -> Duration {
        self.delay_with_floor(bytes, now, Self::MIN_SLEEP, None)
    }

    /// Charges as many whole packets as the budget covers right now, up to `max`.
    /// Returns 0 without charging when fewer than two fit.
    #[cfg(all(windows, feature = "media"))]
    fn take_ready(&mut self, stride: usize, max: u16, now: Instant) -> u16 {
        self.refill(now);
        let count = ((self.tokens / stride as f64) as u16).min(max);
        if count < 2 {
            return 0;
        }
        let bytes = (stride * usize::from(count)) as f64;
        self.tokens -= bytes;
        self.startup_credit = (self.startup_credit - bytes).max(0.0);
        count
    }

    fn delay_with_floor(
        &mut self,
        bytes: usize,
        now: Instant,
        floor: Duration,
        remaining: Option<usize>,
    ) -> Duration {
        self.refill(now);
        let confirmed_space = self.startup_window.as_ref().is_some_and(|window| {
            window.confirmed > 0 && window.outstanding + bytes <= Self::INITIAL_KEYFRAME_BURST_BYTES
        });
        if self.tokens >= bytes as f64 || confirmed_space {
            self.tokens = (self.tokens - bytes as f64).max(0.0);
            self.startup_credit = (self.startup_credit - bytes as f64).max(0.0);
            if let Some(window) = &mut self.startup_window {
                window.outstanding += bytes;
            }
            return Duration::ZERO;
        }
        let deficit = Duration::from_secs_f64((bytes as f64 - self.tokens) / self.rate(now));
        // If the entire tail will fit before the normal timer floor, request
        // just that wait. Every packet still has to earn its own credit.
        if deficit < floor
            && let Some(left) = remaining
        {
            let tail =
                Duration::from_secs_f64((left.max(bytes) as f64 - self.tokens) / self.rate(now));
            // Round up past fractional nanoseconds to cover the last byte.
            return (tail + Duration::from_nanos(1))
                .max(Duration::from_micros(1))
                .min(floor);
        }
        deficit.max(floor)
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.rate(now)).min(self.credit_ceiling(now));
        self.last_refill = now;
    }

    fn credit_ceiling(&self, now: Instant) -> f64 {
        // Congestion and stale proof discard adaptive credit immediately. Only
        // the unused startup grant may exceed that ceiling. Refill cannot
        // restore startup bytes already spent by video, FEC or repair traffic.
        self.burst(now).max(self.startup_credit)
    }

    fn burst(&self, now: Instant) -> f64 {
        // Preserve throughput when packet spacing is below timer resolution.
        let base = Self::BURST_BYTES.max(self.rate(now) * Self::TIMER_CREDIT.as_secs_f64());
        // Fresh loss-free media delivery permits frame-sized credit between
        // frames. The normal refill rate still limits sustained traffic. Loss,
        // stale feedback and path changes restore the ordinary packet ceiling.
        if self.clean(now) {
            let cap = if self.lan_until.is_some_and(|until| now < until) {
                self.frame_credit
            } else {
                self.frame_credit.min(Self::FRAME_BURST_CAP)
            };
            base.max(cap)
        } else {
            base
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketKind {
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

impl PacketKind {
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
    Some((
        PacketHeader { kind, flags, token },
        &bytes[UDP_HEADER_LEN..],
    ))
}

fn begin_packet(kind: PacketKind, flags: u8, token: u64, payload_len: usize, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(UDP_HEADER_LEN + payload_len);
    out.push((UDP_PROTO_VERSION << 6) | (kind as u8 & 0x3F));
    out.push(flags);
    out.extend_from_slice(&token.to_le_bytes());
}

fn encode_packet_into(kind: PacketKind, flags: u8, token: u64, payload: &[u8], out: &mut Vec<u8>) {
    begin_packet(kind, flags, token, payload.len(), out);
    out.extend_from_slice(payload);
}

const UDP_PACKET_POOL_BUFFERS: usize = 16;

struct PooledUdpPacket<'a> {
    bytes: Option<Vec<u8>>,
    pool: &'a Mutex<Vec<Vec<u8>>>,
}

impl PooledUdpPacket<'_> {
    fn as_slice(&self) -> &[u8] {
        self.bytes.as_deref().unwrap_or_default()
    }

    fn len(&self) -> usize {
        self.bytes.as_ref().map_or(0, Vec::len)
    }
}

fn checkout_pooled_packet(pool: &Mutex<Vec<Vec<u8>>>) -> PooledUdpPacket<'_> {
    let mut bytes = pool.lock().unwrap().pop().unwrap_or_default();
    bytes.clear();
    PooledUdpPacket {
        bytes: Some(bytes),
        pool,
    }
}

fn encode_pooled_packet<'a>(
    pool: &'a Mutex<Vec<Vec<u8>>>,
    kind: PacketKind,
    flags: u8,
    token: u64,
    payload: &[u8],
) -> PooledUdpPacket<'a> {
    let mut packet = checkout_pooled_packet(pool);
    encode_packet_into(kind, flags, token, payload, packet.bytes.as_mut().unwrap());
    packet
}

fn encode_audio_pooled_packet<'a>(
    pool: &'a Mutex<Vec<Vec<u8>>>,
    token: u64,
    seq: u32,
    timestamp: u32,
    opus: &[u8],
) -> PooledUdpPacket<'a> {
    let mut packet = checkout_pooled_packet(pool);
    let bytes = packet.bytes.as_mut().unwrap();
    begin_packet(PacketKind::Audio, 0, token, 8 + opus.len(), bytes);
    bytes.extend_from_slice(&seq.to_le_bytes());
    bytes.extend_from_slice(&timestamp.to_le_bytes());
    bytes.extend_from_slice(opus);
    packet
}

fn encode_feedback_pooled_packet<'a>(
    pool: &'a Mutex<Vec<Vec<u8>>>,
    token: u64,
    sequence: u32,
    feedback: &FeedbackMessage,
) -> Result<PooledUdpPacket<'a>, &'static str> {
    let mut packet = checkout_pooled_packet(pool);
    let bytes = packet.bytes.as_mut().unwrap();
    begin_packet(
        PacketKind::GamepadFeedback,
        0,
        token,
        UDP_GAMEPAD_FEEDBACK_SEQUENCE_LEN + 4 + GAMEPAD_FEEDBACK_MAX_PAYLOAD,
        bytes,
    );
    bytes.extend_from_slice(&sequence.to_le_bytes());
    encode_feedback_into(feedback, bytes)?;
    Ok(packet)
}

impl Drop for PooledUdpPacket<'_> {
    fn drop(&mut self) {
        let Some(mut bytes) = self.bytes.take() else {
            return;
        };
        let mut pool = self.pool.lock().unwrap();
        if pool.len() < UDP_PACKET_POOL_BUFFERS {
            bytes.clear();
            pool.push(bytes);
        }
    }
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

const REPAIR_FRAME_LIMIT: usize = 64;
const REPAIR_BYTE_LIMIT: usize = 16 * 1024 * 1024;
const REPAIR_MAX_PARTS: usize = 256;
const REPAIR_AGE: Duration = Duration::from_millis(1_500);
const DELTA_REPAIR_BUDGET: Duration = Duration::from_millis(200);
const KEYFRAME_REPAIR_BUDGET: Duration = Duration::from_millis(450);

const REPAIR_COOLDOWN: Duration = Duration::from_millis(40);
const EARLY_REPAIR_GAP: Duration = Duration::from_millis(15);

struct RepairFrame {
    early_retry_used: bool,
    seq: u32,
    chunks: Vec<RepairPart>,
    bytes: usize,
    stored: Instant,
}

impl RepairFrame {
    fn new() -> Self {
        Self {
            early_retry_used: false,
            seq: 0,
            chunks: Vec::with_capacity(64),
            bytes: 0,
            stored: Instant::now(),
        }
    }
}

struct RepairPart {
    part: u16,
    chunk: RepairChunk,
}

#[derive(Clone, Copy)]
struct RepairChunk {
    slab: u8,
    offset: u32,
    len: u32,
    next_repair_at: Option<Instant>,
}

#[derive(Default)]
struct RepairSlab {
    storage: Vec<u8>,
    used: usize,
    live_bytes: usize,
}

#[derive(Default)]
struct RepairBatchEntry {
    part: u16,
    offset: usize,
    len: usize,
}

#[derive(Default)]
struct RepairBatch {
    storage: Vec<u8>,
    entries: Vec<RepairBatchEntry>,
}

impl RepairBatch {
    fn clear(&mut self) {
        self.storage.clear();
        self.entries.clear();
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn first_payload(&self) -> Option<&[u8]> {
        let entry = self.entries.first()?;
        Some(&self.storage[entry.offset..entry.offset + entry.len])
    }

    fn iter(&self) -> impl Iterator<Item = (u16, &[u8])> {
        self.entries.iter().map(|entry| {
            (
                entry.part,
                &self.storage[entry.offset..entry.offset + entry.len],
            )
        })
    }
}

const REPAIR_SLAB_LEN: usize = 1024 * 1024;
const REPAIR_SLAB_COUNT: usize = REPAIR_BYTE_LIMIT / REPAIR_SLAB_LEN + 2;

struct VideoRepairCache {
    frames: std::collections::VecDeque<RepairFrame>,
    spare_frames: Vec<RepairFrame>,
    slabs: Vec<RepairSlab>,
    active_slab: usize,
    requested_scratch: RepairBatch,
    request_marks: [u64; 1024],
    bytes: usize,
}

impl Default for VideoRepairCache {
    fn default() -> Self {
        Self {
            frames: Default::default(),
            spare_frames: (0..REPAIR_FRAME_LIMIT + 8)
                .map(|_| RepairFrame::new())
                .collect(),
            slabs: (0..REPAIR_SLAB_COUNT)
                .map(|_| RepairSlab::default())
                .collect(),
            active_slab: 0,
            requested_scratch: RepairBatch::default(),
            request_marks: [0; 1024],
            bytes: 0,
        }
    }
}

#[inline]
fn find_chunk_index(chunks: &[RepairPart], part: u16) -> Option<usize> {
    let direct = usize::from(part);
    if chunks.get(direct).is_some_and(|entry| entry.part == part) {
        return Some(direct);
    }
    chunks.binary_search_by_key(&part, |entry| entry.part).ok()
}

fn push_repair_if_eligible(
    out: &mut RepairBatch,
    slabs: &[RepairSlab],
    part: u16,
    chunk: &RepairChunk,
    arrival: Instant,
    early: bool,
) {
    if !early
        && chunk
            .next_repair_at
            .is_some_and(|deadline| arrival < deadline)
    {
        return;
    }
    let slab = &slabs[usize::from(chunk.slab)];
    let start = chunk.offset as usize;
    let end = start + chunk.len as usize;
    let bytes = &slab.storage[start..end];
    let offset = out.storage.len();
    out.storage.extend_from_slice(bytes);
    out.entries.push(RepairBatchEntry {
        part,
        offset,
        len: bytes.len(),
    });
}

impl VideoRepairCache {
    fn remember(&mut self, message: &[u8], now: Instant) {
        if message.len() < 5 || message[4] & 8 != 0 || message.len() > REPAIR_SLAB_LEN {
            return;
        }
        let seq = u32::from_le_bytes(message[..4].try_into().unwrap());
        let fragmented = message[4] & 2 != 0;
        let (part, parts_hint) = if fragmented {
            let Some(bytes) = message.get(5..7) else {
                return;
            };
            let part = u16::from_le_bytes(bytes.try_into().unwrap());
            let parts = message
                .get(7..9)
                .and_then(|bytes| bytes.try_into().ok())
                .map(u16::from_le_bytes)
                .unwrap_or(0);
            (part, usize::from(parts))
        } else {
            (0, 1)
        };
        self.remember_part(seq, part, parts_hint, message, now);
    }

    fn remember_part(
        &mut self,
        seq: u32,
        part: u16,
        parts_hint: usize,
        message: &[u8],
        now: Instant,
    ) {
        if message.len() < 5 || message.len() > REPAIR_SLAB_LEN {
            return;
        }
        if self.frames.back().is_none_or(|frame| frame.seq != seq) {
            while self
                .frames
                .front()
                .is_some_and(|frame| now.duration_since(frame.stored) > REPAIR_AGE)
                || self.frames.len() >= REPAIR_FRAME_LIMIT
            {
                self.remove_oldest();
            }
            let mut frame = self.spare_frames.pop().unwrap_or_else(RepairFrame::new);
            frame.early_retry_used = false;
            frame.seq = seq;
            frame.bytes = 0;
            frame.stored = now;
            frame.chunks.clear();
            let parts_hint = parts_hint.min(4096);
            if frame.chunks.capacity() < parts_hint {
                // Round up compact lists to absorb frame size variation.
                frame.chunks.reserve_exact(parts_hint.next_power_of_two());
            }
            self.frames.push_back(frame);
        }

        let stored = self.write_to_slab(message);
        let chunk = RepairChunk {
            slab: stored.0,
            offset: stored.1 as u32,
            len: message.len() as u32,
            next_repair_at: None,
        };
        let replaced = {
            let frame = self.frames.back_mut().unwrap();
            let replaced = if frame.chunks.last().is_none_or(|last| last.part < part) {
                // Normal sequential packet send: append in O(1) without binary search.
                frame.chunks.push(RepairPart { part, chunk });
                None
            } else {
                match frame.chunks.binary_search_by_key(&part, |entry| entry.part) {
                    Ok(index) => {
                        let old = frame.chunks[index].chunk;
                        frame.bytes -= old.len as usize;
                        frame.chunks[index].chunk = chunk;
                        Some(old)
                    }
                    Err(index) => {
                        frame.chunks.insert(index, RepairPart { part, chunk });
                        None
                    }
                }
            };
            frame.bytes += message.len();
            replaced
        };
        if let Some(old) = replaced {
            self.release_chunk(old);
            self.bytes -= old.len as usize;
        }
        self.bytes += message.len();
        while self.bytes > REPAIR_BYTE_LIMIT {
            self.remove_oldest();
        }
    }

    fn write_to_slab(&mut self, message: &[u8]) -> (u8, usize) {
        let len = message.len();
        let mut slab_index = self.active_slab;
        loop {
            if self.slabs[slab_index].used + len <= REPAIR_SLAB_LEN {
                break;
            }
            if let Some(free) =
                (0..REPAIR_SLAB_COUNT).find(|&index| self.slabs[index].live_bytes == 0)
            {
                self.slabs[free].used = 0;
                slab_index = free;
                self.active_slab = free;
                break;
            }
            self.remove_oldest();
        }
        let slab = &mut self.slabs[slab_index];
        let offset = slab.used;
        if offset + len <= slab.storage.len() {
            slab.storage[offset..offset + len].copy_from_slice(message);
        } else {
            // Reserve once and initialize only bytes supplied by packets.
            // A recycled slab can have a partially initialized last packet.
            if slab.storage.capacity() == 0 {
                slab.storage.reserve_exact(REPAIR_SLAB_LEN);
            }
            slab.storage.truncate(offset);
            slab.storage.extend_from_slice(message);
        }
        slab.used += len;
        slab.live_bytes += len;
        (slab_index as u8, offset)
    }

    fn release_chunk(&mut self, chunk: RepairChunk) {
        let slab = &mut self.slabs[usize::from(chunk.slab)];
        slab.live_bytes = slab.live_bytes.saturating_sub(chunk.len as usize);
    }

    fn recycle_frame(&mut self, mut frame: RepairFrame) {
        frame.chunks.clear();
        frame.bytes = 0;
        if self.spare_frames.len() < 8 && frame.chunks.capacity() <= 4096 {
            self.spare_frames.push(frame);
        }
    }

    fn remove_oldest(&mut self) {
        if let Some(frame) = self.frames.pop_front() {
            self.bytes -= frame.bytes;
            for part in &frame.chunks {
                self.release_chunk(part.chunk);
            }
            self.recycle_frame(frame);
        }
    }

    fn recycle_requested(&mut self, mut messages: RepairBatch) {
        messages.clear();
        if messages.storage.capacity() > self.requested_scratch.storage.capacity()
            || messages.entries.capacity() > self.requested_scratch.entries.capacity()
        {
            self.requested_scratch = messages;
        }
    }

    fn requested(&mut self, request: &[u8], arrival: Instant, now: Instant) -> RepairBatch {
        if request.len() < 4
            || !(request.len() - 4).is_multiple_of(2)
            || request.len() > 4 + REPAIR_MAX_PARTS * 2
        {
            return RepairBatch::default();
        }
        let seq = u32::from_le_bytes(request[..4].try_into().unwrap());
        // NACK repair requests almost always target the newest frames at the back of the queue.
        let Some(frame_index) = self.frames.iter().rposition(|frame| frame.seq == seq) else {
            return RepairBatch::default();
        };
        if now.duration_since(self.frames[frame_index].stored) > REPAIR_AGE {
            return RepairBatch::default();
        }
        let mut out = std::mem::take(&mut self.requested_scratch);
        out.clear();
        let frame = &self.frames[frame_index];
        let slabs = &self.slabs;
        if request.len() == 4 {
            for entry in frame.chunks.iter().take(REPAIR_MAX_PARTS) {
                push_repair_if_eligible(&mut out, slabs, entry.part, &entry.chunk, arrival, false);
            }
            return out;
        }
        let mut marked_positions = [0_usize; REPAIR_MAX_PARTS];
        let mut marked = 0_usize;
        for part in request[4..]
            .chunks_exact(2)
            .map(|part| u16::from_le_bytes(part.try_into().unwrap()))
        {
            let Some(index) = find_chunk_index(&frame.chunks, part) else {
                continue;
            };
            let word = index / 64;
            let bit = 1_u64 << (index % 64);
            if self.request_marks[word] & bit != 0 {
                continue;
            }
            self.request_marks[word] |= bit;
            marked_positions[marked] = index;
            marked += 1;
            let chunk = &frame.chunks[index].chunk;
            // A low-RTT viewer retries at 15 ms, then 45 ms. Allow 3 ms of
            // jitter, but never accelerate a whole frame or a list of parts.
            let early = request.len() == 6
                && !frame.early_retry_used
                && chunk.next_repair_at.is_some_and(|deadline| {
                    let remaining = deadline.saturating_duration_since(arrival);
                    remaining <= REPAIR_COOLDOWN - Duration::from_millis(12)
                        && deadline.saturating_duration_since(now) >= EARLY_REPAIR_GAP
                });
            push_repair_if_eligible(&mut out, slabs, part, chunk, arrival, early);
        }
        for &index in &marked_positions[..marked] {
            self.request_marks[index / 64] &= !(1_u64 << (index % 64));
        }
        out
    }

    fn mark_repair_sent(&mut self, sequence: u32, part: u16, now: Instant) {
        let Some(frame) = self.frames.iter_mut().rfind(|frame| frame.seq == sequence) else {
            return;
        };
        let Some(index) = find_chunk_index(&frame.chunks, part) else {
            return;
        };
        let chunk = &mut frame.chunks[index].chunk;
        if chunk.next_repair_at.is_some() {
            frame.early_retry_used = true;
        }
        if let Some(deadline) = chunk.next_repair_at
            && now < deadline
        {
            // One extra packet per frame. Preserve the ordinary retry deadline
            // after a second loss, unless pacing delayed this send.
            chunk.next_repair_at = Some(deadline.max(now + EARLY_REPAIR_GAP));
        } else {
            chunk.next_repair_at = Some(now + REPAIR_COOLDOWN);
        }
    }
}

const VIDEO_FEC_FLAG: u8 = 0x10;
const VIDEO_FEC_HEADER_LEN: usize = 10;
const VIDEO_FEC_MAX_DATA_SHARDS: usize = 239;
const VIDEO_FEC_MAX_PARITY_SHARDS: usize = 16;
const VIDEO_FEC_LOSS_MEMORY: Duration = Duration::from_secs(10);

struct Gf256Tables {
    exp: [u8; 512],
    log: [u8; 256],
}

fn gf256_tables() -> &'static Gf256Tables {
    static TABLES: std::sync::OnceLock<Gf256Tables> = std::sync::OnceLock::new();
    TABLES.get_or_init(|| {
        let mut exp = [0_u8; 512];
        let mut log = [0_u8; 256];
        let mut x: u16 = 1;
        for i in 0..255 {
            exp[i] = x as u8;
            exp[i + 255] = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if x & 0x100 != 0 {
                x ^= 0x11d;
            }
        }
        exp[510] = exp[0];
        exp[511] = exp[1];
        Gf256Tables { exp, log }
    })
}

#[cfg(test)]
#[inline]
fn gf256_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    let t = gf256_tables();
    t.exp[usize::from(t.log[usize::from(a)]) + usize::from(t.log[usize::from(b)])]
}

#[inline]
fn gf256_inv(a: u8) -> u8 {
    debug_assert_ne!(a, 0);
    let t = gf256_tables();
    t.exp[255 - usize::from(t.log[usize::from(a)])]
}

#[inline]
fn cauchy_coef(parity_idx: usize, data_idx: usize, parity_count: usize) -> u8 {
    let x = parity_idx as u8;
    let y = (parity_count + data_idx) as u8;
    gf256_inv(x ^ y)
}

fn parse_video_fragment_header(video_msg: &[u8]) -> Option<(u32, bool, u16, u16, &[u8])> {
    if video_msg.len() < 5 {
        return None;
    }
    let flags = video_msg[4];
    // Skip heartbeats or unfragmented single-datagram frames.
    if flags & 8 != 0 || flags & 2 == 0 {
        return None;
    }
    if video_msg.len() < 9 {
        return None;
    }
    let seq = u32::from_le_bytes(video_msg[0..4].try_into().ok()?);
    let is_keyframe = flags & 1 != 0;
    let part = u16::from_le_bytes(video_msg[5..7].try_into().ok()?);
    let parts = u16::from_le_bytes(video_msg[7..9].try_into().ok()?);
    let mut offset = 9;
    if flags & 4 != 0 {
        offset += 8;
    }
    if parts < 2 || part >= parts || video_msg.len() <= offset {
        return None;
    }
    Some((seq, is_keyframe, part, parts, &video_msg[offset..]))
}

#[derive(Default)]
struct VideoFecPolicy {
    last_loss_at: Option<Instant>,
    smoothed_loss_bps: u16,
}

impl VideoFecPolicy {
    fn note_repair_request(&mut self, now: Instant) {
        self.last_loss_at = Some(now);
        self.smoothed_loss_bps = self.smoothed_loss_bps.max(200);
    }

    fn note_link_stats(&mut self, received: u32, lost: u32, now: Instant) {
        let total = received.saturating_add(lost);
        if total == 0 {
            return;
        }
        let sample_bps = ((u64::from(lost) * 10_000) / u64::from(total)).min(10_000) as u16;
        if lost > 0 {
            self.last_loss_at = Some(now);
            self.smoothed_loss_bps = if self.smoothed_loss_bps == 0 {
                sample_bps.max(200)
            } else {
                ((u32::from(self.smoothed_loss_bps) * 3 + u32::from(sample_bps) * 5) / 8).max(200)
                    as u16
            };
        } else if self
            .last_loss_at
            .is_none_or(|at| now.saturating_duration_since(at) >= VIDEO_FEC_LOSS_MEMORY)
        {
            self.smoothed_loss_bps = 0;
        } else {
            self.smoothed_loss_bps = (self.smoothed_loss_bps / 2).max(100);
        }
    }

    fn parity_count(
        &self,
        parts: usize,
        is_keyframe: bool,
        startup_keyframe: bool,
        now: Instant,
    ) -> usize {
        if !(2..=VIDEO_FEC_MAX_DATA_SHARDS).contains(&parts) {
            return 0;
        }
        let max_allowed = VIDEO_FEC_MAX_PARITY_SHARDS.min(255 - parts);
        if max_allowed == 0 {
            return 0;
        }
        if is_keyframe {
            let percent = if startup_keyframe { 33 } else { 15 };
            let minimum = if startup_keyframe { 4 } else { 2 };
            return parts
                .saturating_mul(percent)
                .div_ceil(100)
                .clamp(minimum, max_allowed);
        }
        let loss_active = self
            .last_loss_at
            .is_some_and(|at| now.saturating_duration_since(at) < VIDEO_FEC_LOSS_MEMORY);
        if !loss_active {
            return 0;
        }
        let pct = ((u32::from(self.smoothed_loss_bps) * 25).div_ceil(1_000)).clamp(10, 25) as usize;
        parts
            .saturating_mul(pct)
            .div_ceil(100)
            .clamp(1, 12.min(max_allowed))
    }
}

#[derive(Default)]
struct VideoFecAccumulator {
    seq: u32,
    is_keyframe: bool,
    parts: usize,
    parity_count: usize,
    max_chunk_len: usize,
    received: usize,
    received_parts: [u64; 4],
    parity_storage: Vec<u8>,
}

const VIDEO_FEC_MAX_SHARD_LEN: usize = 2 + UDP_VIDEO_CHUNK;
const VIDEO_FEC_PACKET_STRIDE: usize = VIDEO_FEC_HEADER_LEN + VIDEO_FEC_MAX_SHARD_LEN;

impl VideoFecAccumulator {
    fn reset(&mut self) {
        self.parts = 0;
        self.parity_count = 0;
        self.max_chunk_len = 0;
        self.received = 0;
        self.received_parts = [0; 4];
    }

    fn recycle_parity_storage(&mut self, mut storage: Vec<u8>) {
        storage.clear();
        if storage.capacity() > self.parity_storage.capacity() {
            self.parity_storage = storage;
        }
    }

    fn begin_frame(&mut self, seq: u32, is_keyframe: bool, parts: usize, parity_count: usize) {
        self.seq = seq;
        self.is_keyframe = is_keyframe;
        self.parts = parts;
        self.parity_count = parity_count;
        self.max_chunk_len = 0;
        self.received = 0;
        self.received_parts = [0; 4];
        self.parity_storage.clear();
        self.parity_storage
            .resize(VIDEO_FEC_PACKET_STRIDE * parity_count, 0);
        for p in 0..parity_count {
            let packet = &mut self.parity_storage
                [p * VIDEO_FEC_PACKET_STRIDE..(p + 1) * VIDEO_FEC_PACKET_STRIDE];
            packet[0..4].copy_from_slice(&seq.to_le_bytes());
            packet[4] = VIDEO_FEC_FLAG | u8::from(is_keyframe);
            packet[5..7].copy_from_slice(&(p as u16).to_le_bytes());
            packet[7..9].copy_from_slice(&(parts as u16).to_le_bytes());
            packet[9] = parity_count as u8;
        }
    }

    fn push_and_maybe_encode(
        &mut self,
        seq: u32,
        is_keyframe: bool,
        part: u16,
        parts: u16,
        chunk: &[u8],
        parity_count: usize,
    ) -> Option<VideoFecParityBatch> {
        let parts_usize = usize::from(parts);
        let part_usize = usize::from(part);
        if !(2..=VIDEO_FEC_MAX_DATA_SHARDS).contains(&parts_usize)
            || part_usize >= parts_usize
            || chunk.len() > UDP_VIDEO_CHUNK
        {
            return None;
        }
        // Link feedback can change the policy between fragments. Keep this
        // frame's coefficients and contributions until the next sequence.
        if self.parts != parts_usize || self.seq != seq {
            self.begin_frame(seq, is_keyframe, parts_usize, parity_count);
        }
        if self.parity_count == 0 {
            return None;
        }
        let word = part_usize / 64;
        let bit = 1_u64 << (part_usize % 64);
        if self.received_parts[word] & bit != 0 {
            if self.received < self.parts {
                return None;
            }
        } else {
            self.received_parts[word] |= bit;
            self.received += 1;
            self.max_chunk_len = self.max_chunk_len.max(chunk.len());
            let len_bytes = (chunk.len() as u16).to_le_bytes();
            let nibble_tables = gf256_nibble_tables();
            let mut coefs = [0_u8; VIDEO_FEC_MAX_PARITY_SHARDS];
            for (p, slot) in coefs.iter_mut().enumerate().take(self.parity_count) {
                *slot = cauchy_coef(p, part_usize, self.parity_count);
            }
            accumulate_fec_parity_rows(
                &mut self.parity_storage,
                self.parity_count,
                &coefs[..self.parity_count],
                len_bytes,
                chunk,
                nibble_tables,
            );
        }
        if self.received < self.parts {
            return None;
        }
        let shard_len = 2 + self.max_chunk_len;
        let batch = VideoFecParityBatch {
            storage: std::mem::take(&mut self.parity_storage),
            packet_stride: VIDEO_FEC_PACKET_STRIDE,
            packet_len: VIDEO_FEC_HEADER_LEN + shard_len,
            count: self.parity_count,
        };
        self.reset();
        Some(batch)
    }
}

struct VideoFecParityBatch {
    storage: Vec<u8>,
    packet_stride: usize,
    packet_len: usize,
    count: usize,
}

struct VideoFecParityBatchIter<'a> {
    batch: &'a VideoFecParityBatch,
    next: usize,
}

impl<'a> Iterator for VideoFecParityBatchIter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.next >= self.batch.count {
            return None;
        }
        let start = self.next * self.batch.packet_stride;
        self.next += 1;
        Some(&self.batch.storage[start..start + self.batch.packet_len])
    }
}

impl VideoFecParityBatch {
    fn iter(&self) -> VideoFecParityBatchIter<'_> {
        VideoFecParityBatchIter {
            batch: self,
            next: 0,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.count
    }

    fn into_storage(self) -> Vec<u8> {
        self.storage
    }
}

#[repr(align(16))]
struct Gf256NibbleTables {
    lo: [u8; 16],
    hi: [u8; 16],
}

impl Gf256NibbleTables {
    const fn new(coef: u8) -> Self {
        let mut lo = [0_u8; 16];
        let mut hi = [0_u8; 16];
        let mut i = 0_u8;
        while i < 16 {
            lo[i as usize] = gf256_mul_const(coef, i);
            hi[i as usize] = gf256_mul_const(coef, i << 4);
            i += 1;
        }
        Self { lo, hi }
    }
}

const fn gf256_mul_const(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0_u8;
    let mut i = 0;
    while i < 8 {
        if (b & 1) != 0 {
            product ^= a;
        }
        let carry = a & 0x80;
        a <<= 1;
        if carry != 0 {
            a ^= 0x1d;
        }
        b >>= 1;
        i += 1;
    }
    product
}

static GF256_NIBBLE_TABLES: [Gf256NibbleTables; 256] = {
    let mut tables = [const {
        Gf256NibbleTables {
            lo: [0; 16],
            hi: [0; 16],
        }
    }; 256];
    let mut coef = 0_usize;
    while coef < 256 {
        tables[coef] = Gf256NibbleTables::new(coef as u8);
        coef += 1;
    }
    tables
};

#[inline]
fn gf256_nibble_tables() -> &'static [Gf256NibbleTables; 256] {
    &GF256_NIBBLE_TABLES
}

#[inline]
fn gf256_mul_via_table(tables: &Gf256NibbleTables, byte: u8) -> u8 {
    tables.lo[usize::from(byte & 0x0f)] ^ tables.hi[usize::from(byte >> 4)]
}

#[inline]
fn gf256_xor_mul_scalar(dst: &mut [u8], src: &[u8], tables: &Gf256NibbleTables) {
    debug_assert_eq!(dst.len(), src.len());
    for (d, s) in dst.iter_mut().zip(src) {
        *d ^= tables.lo[usize::from(s & 0x0f)] ^ tables.hi[usize::from(s >> 4)];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn gf256_xor_mul_ssse3(dst: &mut [u8], src: &[u8], tables: &Gf256NibbleTables) {
    use std::arch::x86_64::{
        _mm_and_si128, _mm_loadu_si128, _mm_set1_epi8, _mm_shuffle_epi8, _mm_srli_epi16,
        _mm_storeu_si128, _mm_xor_si128,
    };

    let len = src.len().min(dst.len());
    let mut offset = 0;
    unsafe {
        let low_mask = _mm_set1_epi8(0x0f);
        let lo = _mm_loadu_si128(tables.lo.as_ptr().cast());
        let hi = _mm_loadu_si128(tables.hi.as_ptr().cast());
        while offset + 16 <= len {
            let input = _mm_loadu_si128(src.as_ptr().add(offset).cast());
            let lo_idx = _mm_and_si128(input, low_mask);
            let hi_idx = _mm_and_si128(_mm_srli_epi16(input, 4), low_mask);
            let product = _mm_xor_si128(_mm_shuffle_epi8(lo, lo_idx), _mm_shuffle_epi8(hi, hi_idx));
            let current = _mm_loadu_si128(dst.as_ptr().add(offset).cast());
            _mm_storeu_si128(
                dst.as_mut_ptr().add(offset).cast(),
                _mm_xor_si128(current, product),
            );
            offset += 16;
        }
    }
    gf256_xor_mul_scalar(&mut dst[offset..len], &src[offset..len], tables);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn gf256_xor_mul_4_ssse3(
    d0: &mut [u8],
    d1: &mut [u8],
    d2: &mut [u8],
    d3: &mut [u8],
    src: &[u8],
    tables: [&Gf256NibbleTables; 4],
) {
    use std::arch::x86_64::{
        _mm_and_si128, _mm_loadu_si128, _mm_set1_epi8, _mm_shuffle_epi8, _mm_srli_epi16,
        _mm_storeu_si128, _mm_xor_si128,
    };

    let len = src
        .len()
        .min(d0.len())
        .min(d1.len())
        .min(d2.len())
        .min(d3.len());
    let mut offset = 0;
    unsafe {
        let low_mask = _mm_set1_epi8(0x0f);
        let lo0 = _mm_loadu_si128(tables[0].lo.as_ptr().cast());
        let hi0 = _mm_loadu_si128(tables[0].hi.as_ptr().cast());
        let lo1 = _mm_loadu_si128(tables[1].lo.as_ptr().cast());
        let hi1 = _mm_loadu_si128(tables[1].hi.as_ptr().cast());
        let lo2 = _mm_loadu_si128(tables[2].lo.as_ptr().cast());
        let hi2 = _mm_loadu_si128(tables[2].hi.as_ptr().cast());
        let lo3 = _mm_loadu_si128(tables[3].lo.as_ptr().cast());
        let hi3 = _mm_loadu_si128(tables[3].hi.as_ptr().cast());

        while offset + 16 <= len {
            let input = _mm_loadu_si128(src.as_ptr().add(offset).cast());
            let lo_idx = _mm_and_si128(input, low_mask);
            let hi_idx = _mm_and_si128(_mm_srli_epi16(input, 4), low_mask);

            let p0 = _mm_xor_si128(_mm_shuffle_epi8(lo0, lo_idx), _mm_shuffle_epi8(hi0, hi_idx));
            let c0 = _mm_loadu_si128(d0.as_ptr().add(offset).cast());
            _mm_storeu_si128(d0.as_mut_ptr().add(offset).cast(), _mm_xor_si128(c0, p0));

            let p1 = _mm_xor_si128(_mm_shuffle_epi8(lo1, lo_idx), _mm_shuffle_epi8(hi1, hi_idx));
            let c1 = _mm_loadu_si128(d1.as_ptr().add(offset).cast());
            _mm_storeu_si128(d1.as_mut_ptr().add(offset).cast(), _mm_xor_si128(c1, p1));

            let p2 = _mm_xor_si128(_mm_shuffle_epi8(lo2, lo_idx), _mm_shuffle_epi8(hi2, hi_idx));
            let c2 = _mm_loadu_si128(d2.as_ptr().add(offset).cast());
            _mm_storeu_si128(d2.as_mut_ptr().add(offset).cast(), _mm_xor_si128(c2, p2));

            let p3 = _mm_xor_si128(_mm_shuffle_epi8(lo3, lo_idx), _mm_shuffle_epi8(hi3, hi_idx));
            let c3 = _mm_loadu_si128(d3.as_ptr().add(offset).cast());
            _mm_storeu_si128(d3.as_mut_ptr().add(offset).cast(), _mm_xor_si128(c3, p3));

            offset += 16;
        }
    }
    if offset < len {
        let src_tail = &src[offset..len];
        gf256_xor_mul_scalar(&mut d0[offset..len], src_tail, tables[0]);
        gf256_xor_mul_scalar(&mut d1[offset..len], src_tail, tables[1]);
        gf256_xor_mul_scalar(&mut d2[offset..len], src_tail, tables[2]);
        gf256_xor_mul_scalar(&mut d3[offset..len], src_tail, tables[3]);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn gf256_xor_mul_avx2(dst: &mut [u8], src: &[u8], tables: &Gf256NibbleTables) {
    use std::arch::x86_64::{
        _mm_loadu_si128, _mm256_and_si256, _mm256_broadcastsi128_si256, _mm256_loadu_si256,
        _mm256_set1_epi8, _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_storeu_si256,
        _mm256_xor_si256,
    };

    let len = src.len().min(dst.len());
    let mut offset = 0;
    unsafe {
        let low_mask = _mm256_set1_epi8(0x0f);
        let lo = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables.lo.as_ptr().cast()));
        let hi = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables.hi.as_ptr().cast()));
        while offset + 32 <= len {
            let input = _mm256_loadu_si256(src.as_ptr().add(offset).cast());
            let lo_idx = _mm256_and_si256(input, low_mask);
            let hi_idx = _mm256_and_si256(_mm256_srli_epi16(input, 4), low_mask);
            let product = _mm256_xor_si256(
                _mm256_shuffle_epi8(lo, lo_idx),
                _mm256_shuffle_epi8(hi, hi_idx),
            );
            let current = _mm256_loadu_si256(dst.as_ptr().add(offset).cast());
            _mm256_storeu_si256(
                dst.as_mut_ptr().add(offset).cast(),
                _mm256_xor_si256(current, product),
            );
            offset += 32;
        }
        if offset < len {
            gf256_xor_mul_ssse3(&mut dst[offset..len], &src[offset..len], tables);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn gf256_xor_mul_4_avx2(
    d0: &mut [u8],
    d1: &mut [u8],
    d2: &mut [u8],
    d3: &mut [u8],
    src: &[u8],
    tables: [&Gf256NibbleTables; 4],
) {
    use std::arch::x86_64::{
        _mm_loadu_si128, _mm256_and_si256, _mm256_broadcastsi128_si256, _mm256_loadu_si256,
        _mm256_set1_epi8, _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_storeu_si256,
        _mm256_xor_si256,
    };

    let len = src
        .len()
        .min(d0.len())
        .min(d1.len())
        .min(d2.len())
        .min(d3.len());
    let mut offset = 0;
    unsafe {
        let low_mask = _mm256_set1_epi8(0x0f);
        let lo0 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[0].lo.as_ptr().cast()));
        let hi0 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[0].hi.as_ptr().cast()));
        let lo1 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[1].lo.as_ptr().cast()));
        let hi1 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[1].hi.as_ptr().cast()));
        let lo2 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[2].lo.as_ptr().cast()));
        let hi2 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[2].hi.as_ptr().cast()));
        let lo3 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[3].lo.as_ptr().cast()));
        let hi3 = _mm256_broadcastsi128_si256(_mm_loadu_si128(tables[3].hi.as_ptr().cast()));

        while offset + 32 <= len {
            let input = _mm256_loadu_si256(src.as_ptr().add(offset).cast());
            let lo_idx = _mm256_and_si256(input, low_mask);
            let hi_idx = _mm256_and_si256(_mm256_srli_epi16(input, 4), low_mask);

            let p0 = _mm256_xor_si256(
                _mm256_shuffle_epi8(lo0, lo_idx),
                _mm256_shuffle_epi8(hi0, hi_idx),
            );
            let c0 = _mm256_loadu_si256(d0.as_ptr().add(offset).cast());
            _mm256_storeu_si256(d0.as_mut_ptr().add(offset).cast(), _mm256_xor_si256(c0, p0));

            let p1 = _mm256_xor_si256(
                _mm256_shuffle_epi8(lo1, lo_idx),
                _mm256_shuffle_epi8(hi1, hi_idx),
            );
            let c1 = _mm256_loadu_si256(d1.as_ptr().add(offset).cast());
            _mm256_storeu_si256(d1.as_mut_ptr().add(offset).cast(), _mm256_xor_si256(c1, p1));

            let p2 = _mm256_xor_si256(
                _mm256_shuffle_epi8(lo2, lo_idx),
                _mm256_shuffle_epi8(hi2, hi_idx),
            );
            let c2 = _mm256_loadu_si256(d2.as_ptr().add(offset).cast());
            _mm256_storeu_si256(d2.as_mut_ptr().add(offset).cast(), _mm256_xor_si256(c2, p2));

            let p3 = _mm256_xor_si256(
                _mm256_shuffle_epi8(lo3, lo_idx),
                _mm256_shuffle_epi8(hi3, hi_idx),
            );
            let c3 = _mm256_loadu_si256(d3.as_ptr().add(offset).cast());
            _mm256_storeu_si256(d3.as_mut_ptr().add(offset).cast(), _mm256_xor_si256(c3, p3));

            offset += 32;
        }
        if offset < len {
            gf256_xor_mul_4_ssse3(
                &mut d0[offset..len],
                &mut d1[offset..len],
                &mut d2[offset..len],
                &mut d3[offset..len],
                &src[offset..len],
                tables,
            );
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn gf256_xor_mul_avx512bw(dst: &mut [u8], src: &[u8], tables: &Gf256NibbleTables) {
    use std::arch::x86_64::{
        _mm_loadu_si128, _mm512_and_si512, _mm512_broadcast_i32x4, _mm512_loadu_si512,
        _mm512_set1_epi8, _mm512_shuffle_epi8, _mm512_srli_epi16, _mm512_storeu_si512,
        _mm512_xor_si512,
    };

    let len = dst.len().min(src.len());
    let mut offset = 0;
    unsafe {
        let low_mask = _mm512_set1_epi8(0x0f);
        let lo_tbl = _mm512_broadcast_i32x4(_mm_loadu_si128(tables.lo.as_ptr().cast()));
        let hi_tbl = _mm512_broadcast_i32x4(_mm_loadu_si128(tables.hi.as_ptr().cast()));
        while offset + 64 <= len {
            let input = _mm512_loadu_si512(src.as_ptr().add(offset).cast());
            let lo_idx = _mm512_and_si512(input, low_mask);
            let hi_idx = _mm512_and_si512(_mm512_srli_epi16(input, 4), low_mask);
            let prod = _mm512_xor_si512(
                _mm512_shuffle_epi8(lo_tbl, lo_idx),
                _mm512_shuffle_epi8(hi_tbl, hi_idx),
            );
            let cur = _mm512_loadu_si512(dst.as_ptr().add(offset).cast());
            _mm512_storeu_si512(
                dst.as_mut_ptr().add(offset).cast(),
                _mm512_xor_si512(cur, prod),
            );
            offset += 64;
        }
        if offset < len {
            gf256_xor_mul_avx2(&mut dst[offset..len], &src[offset..len], tables);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn gf256_xor_mul_4_avx512bw(
    d0: &mut [u8],
    d1: &mut [u8],
    d2: &mut [u8],
    d3: &mut [u8],
    src: &[u8],
    tables: [&Gf256NibbleTables; 4],
) {
    use std::arch::x86_64::{
        _mm_loadu_si128, _mm512_and_si512, _mm512_broadcast_i32x4, _mm512_loadu_si512,
        _mm512_set1_epi8, _mm512_shuffle_epi8, _mm512_srli_epi16, _mm512_storeu_si512,
        _mm512_xor_si512,
    };

    let len = src
        .len()
        .min(d0.len())
        .min(d1.len())
        .min(d2.len())
        .min(d3.len());
    let mut offset = 0;
    unsafe {
        let low_mask = _mm512_set1_epi8(0x0f);
        let lo0 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[0].lo.as_ptr().cast()));
        let hi0 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[0].hi.as_ptr().cast()));
        let lo1 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[1].lo.as_ptr().cast()));
        let hi1 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[1].hi.as_ptr().cast()));
        let lo2 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[2].lo.as_ptr().cast()));
        let hi2 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[2].hi.as_ptr().cast()));
        let lo3 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[3].lo.as_ptr().cast()));
        let hi3 = _mm512_broadcast_i32x4(_mm_loadu_si128(tables[3].hi.as_ptr().cast()));

        while offset + 64 <= len {
            let input = _mm512_loadu_si512(src.as_ptr().add(offset).cast());
            let lo_idx = _mm512_and_si512(input, low_mask);
            let hi_idx = _mm512_and_si512(_mm512_srli_epi16(input, 4), low_mask);

            let p0 = _mm512_xor_si512(
                _mm512_shuffle_epi8(lo0, lo_idx),
                _mm512_shuffle_epi8(hi0, hi_idx),
            );
            let c0 = _mm512_loadu_si512(d0.as_ptr().add(offset).cast());
            _mm512_storeu_si512(d0.as_mut_ptr().add(offset).cast(), _mm512_xor_si512(c0, p0));

            let p1 = _mm512_xor_si512(
                _mm512_shuffle_epi8(lo1, lo_idx),
                _mm512_shuffle_epi8(hi1, hi_idx),
            );
            let c1 = _mm512_loadu_si512(d1.as_ptr().add(offset).cast());
            _mm512_storeu_si512(d1.as_mut_ptr().add(offset).cast(), _mm512_xor_si512(c1, p1));

            let p2 = _mm512_xor_si512(
                _mm512_shuffle_epi8(lo2, lo_idx),
                _mm512_shuffle_epi8(hi2, hi_idx),
            );
            let c2 = _mm512_loadu_si512(d2.as_ptr().add(offset).cast());
            _mm512_storeu_si512(d2.as_mut_ptr().add(offset).cast(), _mm512_xor_si512(c2, p2));

            let p3 = _mm512_xor_si512(
                _mm512_shuffle_epi8(lo3, lo_idx),
                _mm512_shuffle_epi8(hi3, hi_idx),
            );
            let c3 = _mm512_loadu_si512(d3.as_ptr().add(offset).cast());
            _mm512_storeu_si512(d3.as_mut_ptr().add(offset).cast(), _mm512_xor_si512(c3, p3));

            offset += 64;
        }
        if offset < len {
            gf256_xor_mul_4_avx2(
                &mut d0[offset..len],
                &mut d1[offset..len],
                &mut d2[offset..len],
                &mut d3[offset..len],
                &src[offset..len],
                tables,
            );
        }
    }
}

#[cfg(target_arch = "aarch64")]
unsafe fn gf256_xor_mul_neon(dst: &mut [u8], src: &[u8], tables: &Gf256NibbleTables) {
    use std::arch::aarch64::{
        vandq_u8, vdupq_n_u8, veorq_u8, vld1q_u8, vqtbl1q_u8, vshrq_n_u8, vst1q_u8,
    };

    let len = src.len().min(dst.len());
    let mut offset = 0;
    unsafe {
        let low_mask = vdupq_n_u8(0x0f);
        let lo = vld1q_u8(tables.lo.as_ptr());
        let hi = vld1q_u8(tables.hi.as_ptr());
        while offset + 16 <= len {
            let input = vld1q_u8(src.as_ptr().add(offset));
            let lo_idx = vandq_u8(input, low_mask);
            let hi_idx = vshrq_n_u8::<4>(input);
            let product = veorq_u8(vqtbl1q_u8(lo, lo_idx), vqtbl1q_u8(hi, hi_idx));
            let current = vld1q_u8(dst.as_ptr().add(offset));
            vst1q_u8(dst.as_mut_ptr().add(offset), veorq_u8(current, product));
            offset += 16;
        }
    }
    gf256_xor_mul_scalar(&mut dst[offset..len], &src[offset..len], tables);
}

#[cfg(target_arch = "aarch64")]
unsafe fn gf256_xor_mul_4_neon(
    d0: &mut [u8],
    d1: &mut [u8],
    d2: &mut [u8],
    d3: &mut [u8],
    src: &[u8],
    tables: [&Gf256NibbleTables; 4],
) {
    use std::arch::aarch64::{
        vandq_u8, vdupq_n_u8, veorq_u8, vld1q_u8, vqtbl1q_u8, vshrq_n_u8, vst1q_u8,
    };

    let len = src
        .len()
        .min(d0.len())
        .min(d1.len())
        .min(d2.len())
        .min(d3.len());
    let mut offset = 0;
    unsafe {
        let low_mask = vdupq_n_u8(0x0f);
        let lo0 = vld1q_u8(tables[0].lo.as_ptr());
        let hi0 = vld1q_u8(tables[0].hi.as_ptr());
        let lo1 = vld1q_u8(tables[1].lo.as_ptr());
        let hi1 = vld1q_u8(tables[1].hi.as_ptr());
        let lo2 = vld1q_u8(tables[2].lo.as_ptr());
        let hi2 = vld1q_u8(tables[2].hi.as_ptr());
        let lo3 = vld1q_u8(tables[3].lo.as_ptr());
        let hi3 = vld1q_u8(tables[3].hi.as_ptr());
        while offset + 16 <= len {
            let input = vld1q_u8(src.as_ptr().add(offset));
            let lo_idx = vandq_u8(input, low_mask);
            let hi_idx = vshrq_n_u8::<4>(input);

            let p0 = veorq_u8(vqtbl1q_u8(lo0, lo_idx), vqtbl1q_u8(hi0, hi_idx));
            let c0 = vld1q_u8(d0.as_ptr().add(offset));
            vst1q_u8(d0.as_mut_ptr().add(offset), veorq_u8(c0, p0));

            let p1 = veorq_u8(vqtbl1q_u8(lo1, lo_idx), vqtbl1q_u8(hi1, hi_idx));
            let c1 = vld1q_u8(d1.as_ptr().add(offset));
            vst1q_u8(d1.as_mut_ptr().add(offset), veorq_u8(c1, p1));

            let p2 = veorq_u8(vqtbl1q_u8(lo2, lo_idx), vqtbl1q_u8(hi2, hi_idx));
            let c2 = vld1q_u8(d2.as_ptr().add(offset));
            vst1q_u8(d2.as_mut_ptr().add(offset), veorq_u8(c2, p2));

            let p3 = veorq_u8(vqtbl1q_u8(lo3, lo_idx), vqtbl1q_u8(hi3, hi_idx));
            let c3 = vld1q_u8(d3.as_ptr().add(offset));
            vst1q_u8(d3.as_mut_ptr().add(offset), veorq_u8(c3, p3));

            offset += 16;
        }
    }
    if offset < len {
        let src_tail = &src[offset..len];
        gf256_xor_mul_scalar(&mut d0[offset..len], src_tail, tables[0]);
        gf256_xor_mul_scalar(&mut d1[offset..len], src_tail, tables[1]);
        gf256_xor_mul_scalar(&mut d2[offset..len], src_tail, tables[2]);
        gf256_xor_mul_scalar(&mut d3[offset..len], src_tail, tables[3]);
    }
}

fn accumulate_fec_parity_rows(
    parity_storage: &mut [u8],
    parity_count: usize,
    coefs: &[u8],
    len_bytes: [u8; 2],
    chunk: &[u8],
    nibble_tables: &[Gf256NibbleTables; 256],
) {
    let payload_start = VIDEO_FEC_HEADER_LEN + 2;
    let payload_end = payload_start + chunk.len();

    for (p, &coef) in coefs.iter().enumerate().take(parity_count) {
        if coef == 0 {
            continue;
        }
        let table = &nibble_tables[usize::from(coef)];
        let row = &mut parity_storage[p * VIDEO_FEC_PACKET_STRIDE + VIDEO_FEC_HEADER_LEN..];
        row[0] ^= gf256_mul_via_table(table, len_bytes[0]);
        row[1] ^= gf256_mul_via_table(table, len_bytes[1]);
    }

    #[cfg(target_arch = "x86_64")]
    let use_avx512bw = std::arch::is_x86_feature_detected!("avx512bw");
    #[cfg(target_arch = "x86_64")]
    let use_avx2 = !use_avx512bw && std::arch::is_x86_feature_detected!("avx2");
    #[cfg(target_arch = "x86_64")]
    let use_ssse3 = !use_avx512bw && !use_avx2 && std::arch::is_x86_feature_detected!("ssse3");

    let mut p = 0;
    while p + 4 <= parity_count {
        let base = p * VIDEO_FEC_PACKET_STRIDE;
        let group = &mut parity_storage[base..base + 4 * VIDEO_FEC_PACKET_STRIDE];
        let (r0, rest) = group.split_at_mut(VIDEO_FEC_PACKET_STRIDE);
        let (r1, rest) = rest.split_at_mut(VIDEO_FEC_PACKET_STRIDE);
        let (r2, r3) = rest.split_at_mut(VIDEO_FEC_PACKET_STRIDE);
        let d0 = &mut r0[payload_start..payload_end];
        let d1 = &mut r1[payload_start..payload_end];
        let d2 = &mut r2[payload_start..payload_end];
        let d3 = &mut r3[payload_start..payload_end];
        let tables = [
            &nibble_tables[usize::from(coefs[p])],
            &nibble_tables[usize::from(coefs[p + 1])],
            &nibble_tables[usize::from(coefs[p + 2])],
            &nibble_tables[usize::from(coefs[p + 3])],
        ];

        #[cfg(target_arch = "x86_64")]
        {
            if use_avx512bw {
                unsafe { gf256_xor_mul_4_avx512bw(d0, d1, d2, d3, chunk, tables) };
                p += 4;
                continue;
            }
            if use_avx2 {
                unsafe { gf256_xor_mul_4_avx2(d0, d1, d2, d3, chunk, tables) };
                p += 4;
                continue;
            }
            if use_ssse3 {
                unsafe { gf256_xor_mul_4_ssse3(d0, d1, d2, d3, chunk, tables) };
                p += 4;
                continue;
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            unsafe { gf256_xor_mul_4_neon(d0, d1, d2, d3, chunk, tables) };
            p += 4;
            continue;
        }
        #[allow(unreachable_code)]
        {
            gf256_xor_mul_scalar(d0, chunk, tables[0]);
            gf256_xor_mul_scalar(d1, chunk, tables[1]);
            gf256_xor_mul_scalar(d2, chunk, tables[2]);
            gf256_xor_mul_scalar(d3, chunk, tables[3]);
            p += 4;
        }
    }

    while p < parity_count {
        let coef = coefs[p];
        if coef != 0 {
            let base = p * VIDEO_FEC_PACKET_STRIDE;
            let dst = &mut parity_storage[base + payload_start..base + payload_end];
            if coef == 1 {
                for (d, s) in dst.iter_mut().zip(chunk) {
                    *d ^= *s;
                }
            } else {
                let table = &nibble_tables[usize::from(coef)];
                #[cfg(target_arch = "x86_64")]
                {
                    if use_avx512bw {
                        unsafe { gf256_xor_mul_avx512bw(dst, chunk, table) };
                        p += 1;
                        continue;
                    }
                    if use_avx2 {
                        unsafe { gf256_xor_mul_avx2(dst, chunk, table) };
                        p += 1;
                        continue;
                    }
                    if use_ssse3 {
                        unsafe { gf256_xor_mul_ssse3(dst, chunk, table) };
                        p += 1;
                        continue;
                    }
                }
                #[cfg(target_arch = "aarch64")]
                {
                    unsafe { gf256_xor_mul_neon(dst, chunk, table) };
                    p += 1;
                    continue;
                }
                #[allow(unreachable_code)]
                gf256_xor_mul_scalar(dst, chunk, table);
            }
        }
        p += 1;
    }
}

#[cfg(test)]
#[inline]
fn gf256_xor_mul(dst: &mut [u8], src: &[u8], coef: u8) {
    debug_assert_eq!(dst.len(), src.len());
    if coef == 0 {
        return;
    }
    if coef == 1 {
        for (d, s) in dst.iter_mut().zip(src) {
            *d ^= *s;
        }
        return;
    }
    let tables = &gf256_nibble_tables()[usize::from(coef)];
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            unsafe { gf256_xor_mul_avx2(dst, src, tables) };
            return;
        }
        if std::arch::is_x86_feature_detected!("ssse3") {
            unsafe { gf256_xor_mul_ssse3(dst, src, tables) };
            return;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { gf256_xor_mul_neon(dst, src, tables) };
        return;
    }
    #[allow(unreachable_code)]
    gf256_xor_mul_scalar(dst, src, tables);
}

/// Sends without a Tokio readiness round-trip when the socket has buffer room,
/// falling back to the async path only when the kernel reports `WouldBlock`.
async fn send_datagram_fast(
    socket: &UdpSocket,
    buf: &[u8],
    peer: SocketAddr,
) -> std::io::Result<usize> {
    match socket.try_send_to(buf, peer) {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            socket.send_to(buf, peer).await
        }
        result => result,
    }
}

/// Shared UDP media sink used by `media.rs` (video) and `audio.rs` (Opus audio).
pub struct UdpVideoSink {
    #[cfg(windows)]
    pub(crate) gaming: crate::gaming::Probe,
    socket: Arc<UdpSocket>,
    peer_addr: Arc<RwLock<Option<SocketAddr>>>,
    token: u64,
    #[cfg(all(windows, feature = "media"))]
    segment_video: AtomicBool,
    #[cfg(all(windows, feature = "media"))]
    deadlines: Option<video_deadlines::Deadlines>,
    connected: AtomicBool,
    peer_caps: AtomicU8,
    initial_keyframe_burst_pending: AtomicBool,
    sending_initial_keyframe: AtomicBool,
    pacing: Mutex<UdpPacer>,
    progress: tokio::sync::Notify,
    repair: Mutex<VideoRepairCache>,
    repair_bytes: AtomicU64,
    fec_policy: Mutex<VideoFecPolicy>,
    fec_accumulator: Mutex<VideoFecAccumulator>,
    fec_bytes: AtomicU64,
    packet_pool: Mutex<Vec<Vec<u8>>>,
    gamepad_feedback_sequences: Mutex<[u32; UDP_GAMEPAD_FEEDBACK_LANES]>,
    video_started: watch::Sender<bool>,
}

impl UdpVideoSink {
    pub fn new(
        socket: Arc<UdpSocket>,
        peer_addr: Arc<RwLock<Option<SocketAddr>>>,
        token: u64,
    ) -> Self {
        let pacing = UdpPacer::new(Instant::now());
        #[cfg(feature = "media")]
        let pacing = UdpPacer {
            lan_frame_credit: crate::labs::active().contains(crate::labs::LAN_FRAME_CREDIT),
            ..pacing
        };
        Self {
            #[cfg(all(windows, feature = "media"))]
            segment_video: AtomicBool::new(segmentation::supported(&socket)),
            #[cfg(all(windows, feature = "media"))]
            deadlines: if crate::labs::active().contains(crate::labs::VIDEO_DEADLINES) {
                video_deadlines::Deadlines::start()
            } else {
                None
            },
            socket,
            peer_addr,
            token,
            #[cfg(windows)]
            gaming: Default::default(),
            connected: AtomicBool::new(false),
            peer_caps: AtomicU8::new(0),
            initial_keyframe_burst_pending: AtomicBool::new(true),
            sending_initial_keyframe: AtomicBool::new(false),
            pacing: Mutex::new(pacing),
            progress: tokio::sync::Notify::new(),
            repair: Mutex::new(VideoRepairCache::default()),
            repair_bytes: AtomicU64::new(0),
            fec_policy: Default::default(),
            fec_accumulator: Default::default(),
            fec_bytes: AtomicU64::new(0),
            packet_pool: Mutex::new(Vec::new()),
            gamepad_feedback_sequences: Mutex::new([0; UDP_GAMEPAD_FEEDBACK_LANES]),
            video_started: watch::channel(false).0,
        }
    }

    /// First encoded video frame reached the writer: capture and encoder
    /// startup are complete, so other capture subsystems may start now.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn video_started(&self) -> watch::Receiver<bool> {
        self.video_started.subscribe()
    }

    /// Called only for a real encoded frame, before the writer can drop it
    /// while the UDP handshake is pending. Heartbeats never pass this point.
    pub fn note_encoded_video_frame(&self) {
        if !*self.video_started.borrow() {
            self.video_started.send_replace(true);
        }
    }

    pub fn set_peer_caps(&self, caps: u8) {
        self.peer_caps.store(caps, Ordering::Release);
    }

    pub fn peer_supports_video_fec(&self) -> bool {
        self.peer_caps.load(Ordering::Acquire) & UDP_CAP_VIDEO_FEC != 0
    }

    pub fn note_repair_request(&self, now: Instant) {
        self.pacing.lock().unwrap().startup_window = None;
        self.fec_policy.lock().unwrap().note_repair_request(now);
    }

    fn note_video_progress(&self, payload: &[u8]) {
        let Ok(payload) = <&[u8; 6]>::try_from(payload) else {
            return;
        };
        let seq = u32::from_le_bytes(payload[..4].try_into().unwrap());
        let parts = u16::from_le_bytes([payload[4], payload[5]]);
        let can_send = self
            .pacing
            .lock()
            .unwrap()
            .startup_window
            .as_mut()
            .is_some_and(|window| {
                window.confirm(seq, parts)
                    && window.outstanding < UdpPacer::INITIAL_KEYFRAME_BURST_BYTES
            });
        if can_send {
            self.progress.notify_one();
        }
    }

    pub fn note_link_stats(&self, received: u32, lost: u32, rtt_ms: u16, now: Instant) {
        self.fec_policy
            .lock()
            .unwrap()
            .note_link_stats(received, lost, now);
        self.pacing
            .lock()
            .unwrap()
            .note_link_stats(received, lost, rtt_ms, now);
    }

    pub fn take_fec_bytes(&self) -> u64 {
        self.fec_bytes.swap(0, Ordering::Relaxed)
    }

    /// Drain parity and repair traffic into the production sender rate window.
    pub fn take_video_overhead_bytes(&self) -> u64 {
        self.take_repair_bytes() + self.take_fec_bytes()
    }

    pub fn mark_connected(&self) {
        self.connected.store(true, Ordering::Release);
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub(crate) fn start_video_frame(&self, bytes: usize, target_kbps: u32, keyframe: bool) {
        let initial_keyframe = keyframe
            && self.is_connected()
            && self
                .initial_keyframe_burst_pending
                .swap(false, Ordering::AcqRel);
        let mut pacing = self.pacing.lock().unwrap();
        if initial_keyframe {
            self.sending_initial_keyframe.store(true, Ordering::Release);
            pacing.start_initial_keyframe_frame(bytes, target_kbps, Instant::now());
        } else {
            pacing.start_frame(bytes, target_kbps, keyframe, Instant::now());
        }
    }

    pub(crate) fn finish_video_frame(&self) {
        self.sending_initial_keyframe
            .store(false, Ordering::Release);
        let mut pacing = self.pacing.lock().unwrap();
        pacing.finish_frame(Instant::now());
    }

    async fn pace_video(&self, bytes: usize, is_repair: bool) {
        self.pace_with_floor(bytes, is_repair, UdpPacer::MIN_SLEEP, None)
            .await;
    }

    async fn pace_with_floor(
        &self,
        bytes: usize,
        is_repair: bool,
        floor: Duration,
        remaining: Option<usize>,
    ) {
        #[cfg(all(windows, feature = "media"))]
        let deadlines = self
            .deadlines
            .as_ref()
            .filter(|_| remaining.is_some() && !is_repair);
        #[cfg(all(windows, feature = "media"))]
        let floor = if deadlines.is_some() {
            floor.min(Duration::from_micros(500))
        } else {
            floor
        };
        loop {
            let (started, delay, rate_bps, can_confirm) = {
                let mut pacing = self.pacing.lock().unwrap();
                let now = Instant::now();
                (
                    now,
                    pacing.delay_with_floor(bytes, now, floor, remaining),
                    pacing.rate(now) as u64,
                    pacing.startup_window.is_some() && !is_repair,
                )
            };
            if delay.is_zero() {
                return;
            }
            let precise = if can_confirm {
                // A lost ACK leaves the ordinary timer in charge.
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {},
                    _ = self.progress.notified() => {},
                }
                false
            } else {
                #[cfg(all(windows, feature = "media"))]
                if let Some(timer) = deadlines {
                    timer.sleep(started + delay).await
                } else {
                    tokio::time::sleep(delay).await;
                    false
                }
                #[cfg(not(all(windows, feature = "media")))]
                {
                    tokio::time::sleep(delay).await;
                    false
                }
            };
            if crate::flight_recorder::enabled() {
                crate::flight_recorder::record_udp_pacing(crate::flight_recorder::UdpPacingMeta {
                    bytes: bytes as u32,
                    delay_us: delay.as_micros().min(u64::MAX as u128) as u64,
                    actual_us: started.elapsed().as_micros() as u64,
                    precise,
                    rate_bps,
                    is_repair,
                });
            }
        }
    }

    fn current_peer(&self) -> Option<SocketAddr> {
        *self
            .peer_addr
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub async fn send_video(&self, video_msg: &[u8], is_keyframe: bool) -> std::io::Result<bool> {
        let Some(peer) = self.current_peer() else {
            return Ok(false);
        };
        let flags = u8::from(is_keyframe);
        let datagram = encode_pooled_packet(
            &self.packet_pool,
            PacketKind::Video,
            flags,
            self.token,
            video_msg,
        );
        self.pace_video(datagram.len(), false).await;
        if let Err(error) = send_datagram_fast(&self.socket, datagram.as_slice(), peer).await {
            crate::flight_recorder::record_udp_socket_error(
                crate::flight_recorder::UdpSocketErrorMeta {
                    op: "send_video",
                    kind: io_error_kind_label(error.kind()),
                    raw_os_error: error.raw_os_error(),
                    bytes: datagram.len() as u32,
                },
            );
            return Err(error);
        }
        let now = Instant::now();
        self.repair.lock().unwrap().remember(video_msg, now);
        if self.peer_supports_video_fec()
            && let Some((seq, frag_key, part, parts, chunk)) =
                parse_video_fragment_header(video_msg)
        {
            let parity_count = self.fec_policy.lock().unwrap().parity_count(
                usize::from(parts),
                frag_key,
                frag_key && self.sending_initial_keyframe.load(Ordering::Acquire),
                now,
            );
            let parity_packets = self.fec_accumulator.lock().unwrap().push_and_maybe_encode(
                seq,
                frag_key,
                part,
                parts,
                chunk,
                parity_count,
            );
            if let Some(batch) = parity_packets {
                let mut send_result = Ok(());
                for payload in batch.iter() {
                    let fec_datagram = encode_pooled_packet(
                        &self.packet_pool,
                        PacketKind::VideoFec,
                        flags,
                        self.token,
                        payload,
                    );
                    self.pace_video(fec_datagram.len(), false).await;
                    if let Err(error) =
                        send_datagram_fast(&self.socket, fec_datagram.as_slice(), peer).await
                    {
                        crate::flight_recorder::record_udp_socket_error(
                            crate::flight_recorder::UdpSocketErrorMeta {
                                op: "send_video_fec",
                                kind: io_error_kind_label(error.kind()),
                                raw_os_error: error.raw_os_error(),
                                bytes: fec_datagram.len() as u32,
                            },
                        );
                        send_result = Err(error);
                        break;
                    }
                    self.fec_bytes
                        .fetch_add(fec_datagram.len() as u64, Ordering::Relaxed);
                }
                self.fec_accumulator
                    .lock()
                    .unwrap()
                    .recycle_parity_storage(batch.into_storage());
                send_result?;
            }
        }
        Ok(true)
    }

    /// Sends all fragments from a zero-allocation `VideoFragmenter` while amortizing
    /// peer lookup, packet-buffer checkout, and FEC policy evaluation once per frame.
    pub async fn send_video_fragmenter(
        &self,
        fragmenter: &VideoFragmenter<'_>,
    ) -> std::io::Result<Option<u64>> {
        let Some(peer) = self.current_peer() else {
            return Ok(None);
        };
        let is_keyframe = fragmenter.flags & VIDEO_FLAG_KEYFRAME != 0;
        let mut datagram = checkout_pooled_packet(&self.packet_pool);
        let mut sent = 0_u64;

        let fec_parts = fragmenter.parts();
        let fec_parts_usize = usize::from(fec_parts);
        let initial = is_keyframe && self.sending_initial_keyframe.load(Ordering::Acquire);
        let request_progress = initial
            && self.peer_caps.load(Ordering::Acquire) & UDP_CAP_VIDEO_PROGRESS != 0
            && fragmenter.chunk == UDP_VIDEO_CHUNK
            && fragmenter.wire_bytes() > UdpPacer::INITIAL_KEYFRAME_BURST_BYTES
            && self
                .pacing
                .lock()
                .unwrap()
                .begin_startup_window(fragmenter.seq, Instant::now());
        let parity_count = if self.peer_supports_video_fec()
            && (2..=VIDEO_FEC_MAX_DATA_SHARDS).contains(&fec_parts_usize)
        {
            self.fec_policy.lock().unwrap().parity_count(
                fec_parts_usize,
                is_keyframe,
                initial,
                Instant::now(),
            )
        } else {
            0
        };

        let tail = (!is_keyframe && parity_count == 0).then(|| fragmenter.wire_bytes());
        let floor = UdpPacer::MIN_SLEEP;
        #[cfg(all(windows, feature = "media"))]
        let mut floor = floor;
        let mut next = 0;
        while next < fec_parts {
            #[cfg(all(windows, feature = "media"))]
            if !initial
                && (!is_keyframe || parity_count > 0)
                && self.segment_video.load(Ordering::Relaxed)
            {
                let count = self
                    .send_ready_group(fragmenter, next, peer, &mut datagram)
                    .await?;
                if count != 0 {
                    // A group never contains the final fragment. Feed the original
                    // chunks in order, leaving parity transmission to the tail.
                    if parity_count > 0 {
                        // Grouped sends reach the next token deadline sooner.
                        // Let the timer round the actual deficit once. Always
                        // recheck credit on wake, even for sub-millisecond waits.
                        if self.segment_video.load(Ordering::Relaxed) {
                            floor = Duration::from_micros(1);
                        } else {
                            floor = UdpPacer::MIN_SLEEP;
                        }
                        let mut fec = self.fec_accumulator.lock().unwrap();
                        for part in next..next + count {
                            let batch = fec.push_and_maybe_encode(
                                fragmenter.seq,
                                is_keyframe,
                                part,
                                fec_parts,
                                fragmenter.part_payload(part),
                                parity_count,
                            );
                            debug_assert!(batch.is_none());
                        }
                    }
                    sent += datagram.len() as u64;
                    next += count;
                    continue;
                }
            }
            let part = next;
            next += 1;
            let bytes = datagram.bytes.as_mut().unwrap();
            let chunk = fragmenter.write_datagram(part, self.token, bytes);
            if request_progress {
                bytes[1] |= UDP_VIDEO_REQUEST_PROGRESS;
            }
            let datagram_len = datagram.len();
            let remaining = tail.map(|total| total.saturating_sub(sent as usize));
            self.pace_with_floor(datagram_len, false, floor, remaining)
                .await;
            if let Err(error) = send_datagram_fast(&self.socket, datagram.as_slice(), peer).await {
                crate::flight_recorder::record_udp_socket_error(
                    crate::flight_recorder::UdpSocketErrorMeta {
                        op: "send_video",
                        kind: io_error_kind_label(error.kind()),
                        raw_os_error: error.raw_os_error(),
                        bytes: datagram_len as u32,
                    },
                );
                return Err(error);
            }
            sent += datagram_len as u64;
            if request_progress
                && part + 1 < fec_parts
                && (part + 1).is_multiple_of(VIDEO_PROGRESS_INTERVAL)
                && let Some(window) = &mut self.pacing.lock().unwrap().startup_window
            {
                window.sent = part + 1;
            }
            let now = Instant::now();
            let video_msg = &datagram.as_slice()[UDP_HEADER_LEN..];
            self.repair.lock().unwrap().remember_part(
                fragmenter.seq,
                part,
                fec_parts_usize,
                video_msg,
                now,
            );
            if parity_count > 0 {
                let parity_packets = self.fec_accumulator.lock().unwrap().push_and_maybe_encode(
                    fragmenter.seq,
                    is_keyframe,
                    part,
                    fec_parts,
                    chunk,
                    parity_count,
                );
                if let Some(batch) = parity_packets {
                    let mut send_result = Ok(());
                    for payload in batch.iter() {
                        encode_packet_into(
                            PacketKind::VideoFec,
                            u8::from(is_keyframe),
                            self.token,
                            payload,
                            datagram.bytes.as_mut().unwrap(),
                        );
                        let fec_len = datagram.len();
                        self.pace_with_floor(fec_len, false, floor, None).await;
                        if let Err(error) =
                            send_datagram_fast(&self.socket, datagram.as_slice(), peer).await
                        {
                            crate::flight_recorder::record_udp_socket_error(
                                crate::flight_recorder::UdpSocketErrorMeta {
                                    op: "send_video_fec",
                                    kind: io_error_kind_label(error.kind()),
                                    raw_os_error: error.raw_os_error(),
                                    bytes: fec_len as u32,
                                },
                            );
                            send_result = Err(error);
                            break;
                        }
                        self.fec_bytes.fetch_add(fec_len as u64, Ordering::Relaxed);
                    }
                    self.fec_accumulator
                        .lock()
                        .unwrap()
                        .recycle_parity_storage(batch.into_storage());
                    send_result?;
                }
            }
        }
        Ok(Some(sent))
    }

    async fn resend_video(&self, request: &[u8], arrival: Instant) {
        let Some(peer) = self.current_peer() else {
            return;
        };
        let sequence = request
            .get(..4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_le_bytes)
            .unwrap_or(0);
        let parts_requested = request.len().saturating_sub(4) / 2;
        let now = Instant::now();
        if now.duration_since(arrival) >= KEYFRAME_REPAIR_BUDGET {
            crate::flight_recorder::record_udp_repair(crate::flight_recorder::UdpRepairMeta {
                kind: "expired",
                frame_seq: sequence,
                part: 0,
                parts_requested: parts_requested as u16,
                parts_sent: 0,
                bytes: 0,
            });
            return;
        }
        let messages = self.repair.lock().unwrap().requested(request, arrival, now);
        let Some(first) = messages.first_payload() else {
            crate::flight_recorder::record_udp_repair(crate::flight_recorder::UdpRepairMeta {
                kind: "miss",
                frame_seq: sequence,
                part: 0,
                parts_requested: parts_requested as u16,
                parts_sent: 0,
                bytes: 0,
            });
            return;
        };
        let is_keyframe = first[4] & 1 != 0;
        let bytes: usize = messages
            .iter()
            .map(|(_, message)| message.len() + UDP_HEADER_LEN)
            .sum();
        let Some(deadline) =
            self.pacing
                .lock()
                .unwrap()
                .start_repair(bytes, is_keyframe, arrival, now)
        else {
            crate::flight_recorder::record_udp_repair(crate::flight_recorder::UdpRepairMeta {
                kind: "expired",
                frame_seq: sequence,
                part: 0,
                parts_requested: parts_requested as u16,
                parts_sent: 0,
                bytes: 0,
            });
            return;
        };
        let mut parts_sent = 0_u16;
        let mut bytes_sent = 0_u32;
        let _ = tokio::time::timeout_at(deadline.into(), async {
            for (part, message) in messages.iter() {
                let flags = u8::from(message[4] & 1 != 0);
                let packet = encode_pooled_packet(
                    &self.packet_pool,
                    PacketKind::Video,
                    flags,
                    self.token,
                    message,
                );
                self.pace_video(packet.len(), true).await;
                if Instant::now() >= deadline {
                    break;
                }
                if let Err(error) = send_datagram_fast(&self.socket, packet.as_slice(), peer).await
                {
                    crate::flight_recorder::record_udp_socket_error(
                        crate::flight_recorder::UdpSocketErrorMeta {
                            op: "resend_video",
                            kind: io_error_kind_label(error.kind()),
                            raw_os_error: error.raw_os_error(),
                            bytes: packet.len() as u32,
                        },
                    );
                    return Err(error);
                }
                self.repair
                    .lock()
                    .unwrap()
                    .mark_repair_sent(sequence, part, Instant::now());
                self.repair_bytes
                    .fetch_add(packet.len() as u64, Ordering::Relaxed);
                parts_sent = parts_sent.saturating_add(1);
                bytes_sent = bytes_sent.saturating_add(packet.len() as u32);
            }
            Ok::<_, std::io::Error>(())
        })
        .await;
        self.repair.lock().unwrap().recycle_requested(messages);
        crate::flight_recorder::record_udp_repair(crate::flight_recorder::UdpRepairMeta {
            kind: "sent",
            frame_seq: sequence,
            part: 0,
            parts_requested: parts_requested as u16,
            parts_sent,
            bytes: bytes_sent,
        });
        self.pacing
            .lock()
            .unwrap()
            .set_repair_rate(0.0, Instant::now());
    }

    pub fn take_repair_bytes(&self) -> u64 {
        self.repair_bytes.swap(0, Ordering::Relaxed)
    }

    pub async fn send_audio(&self, seq: u32, timestamp: u32, opus: &[u8]) -> std::io::Result<bool> {
        let Some(peer) = self.current_peer() else {
            return Ok(false);
        };
        let datagram =
            encode_audio_pooled_packet(&self.packet_pool, self.token, seq, timestamp, opus);
        if let Err(error) = send_datagram_fast(&self.socket, datagram.as_slice(), peer).await {
            crate::flight_recorder::record_udp_socket_error(
                crate::flight_recorder::UdpSocketErrorMeta {
                    op: "send_audio",
                    kind: io_error_kind_label(error.kind()),
                    raw_os_error: error.raw_os_error(),
                    bytes: datagram.len() as u32,
                },
            );
            return Err(error);
        }
        Ok(true)
    }

    /// Haptics are sound: a lost or late frame is skipped, never repeated.
    #[cfg(feature = "media")]
    pub async fn send_gamepad_haptics(
        &self,
        frame: &crate::gamepad_wire::GamepadHapticsFrame,
    ) -> std::io::Result<()> {
        let Some(peer) = self.current_peer().filter(|_| self.is_connected()) else {
            return Ok(());
        };
        let mut packet = checkout_pooled_packet(&self.packet_pool);
        let bytes = packet.bytes.as_mut().unwrap();
        begin_packet(
            PacketKind::GamepadHaptics,
            0,
            self.token,
            crate::gamepad_wire::GAMEPAD_HAPTICS_HEADER_LEN + frame.samples.len(),
            bytes,
        );
        crate::gamepad_wire::encode_haptics_frame_into(frame, bytes)
            .map_err(std::io::Error::other)?;
        send_datagram_fast(&self.socket, packet.as_slice(), peer)
            .await
            .map(drop)
    }

    pub async fn send_gamepad_feedback(&self, feedback: &FeedbackMessage) -> std::io::Result<bool> {
        let Some(lane) = transient_feedback_lane(feedback) else {
            return Ok(false);
        };
        if !self.is_connected() {
            return Ok(false);
        }
        let Some(peer) = self.current_peer() else {
            return Ok(false);
        };
        let sequence = {
            let mut sequences = self.gamepad_feedback_sequences.lock().unwrap();
            sequences[lane] = sequences[lane].wrapping_add(1);
            sequences[lane]
        };
        let datagram =
            encode_feedback_pooled_packet(&self.packet_pool, self.token, sequence, feedback)
                .map_err(std::io::Error::other)?;
        if let Err(error) = send_datagram_fast(&self.socket, datagram.as_slice(), peer).await {
            crate::flight_recorder::record_udp_socket_error(
                crate::flight_recorder::UdpSocketErrorMeta {
                    op: "send_gamepad_feedback",
                    kind: io_error_kind_label(error.kind()),
                    raw_os_error: error.raw_os_error(),
                    bytes: datagram.len() as u32,
                },
            );
            return Err(error);
        }
        if crate::flight_recorder::enabled() {
            let (slot, lane_name, left_motor, right_motor) = match feedback {
                FeedbackMessage::Rumble {
                    slot,
                    low_frequency,
                    high_frequency,
                    ..
                } => (
                    *slot,
                    "rumble",
                    (*low_frequency >> 8) as u8,
                    (*high_frequency >> 8) as u8,
                ),
                FeedbackMessage::TriggerRumble { slot, left, right } => (
                    *slot,
                    "trigger_rumble",
                    (*left >> 8) as u8,
                    (*right >> 8) as u8,
                ),
                _ => (0, "other", 0, 0),
            };
            crate::flight_recorder::record_gamepad_feedback(
                crate::flight_recorder::GamepadFeedbackMeta {
                    slot,
                    seq: sequence,
                    lane: lane_name,
                    dropped_stale: false,
                    left_motor,
                    right_motor,
                },
            );
        }
        Ok(true)
    }
}

/// Desired UDP socket buffer sizes for bursty video keyframes and audio/input
/// traffic. macOS defaults UDP SO_SNDBUF to 9 KiB and Windows to 64 KiB, which
/// silently drops datagrams on large IDR frames before they reach the wire.
/// How long packets from the path a viewer just left can still arrive.
#[cfg(feature = "udp")]
const LATE_PATH_WINDOW: Duration = Duration::from_secs(2);
const UDP_SEND_BUF_TIERS: [usize; 3] = [2 * 1024 * 1024, 1024 * 1024, 512 * 1024];
const UDP_RECV_BUF_TIERS: [usize; 2] = [512 * 1024, 256 * 1024];
/// DSCP CS4 (32 << 2 = 0x80): interactive multimedia / WMM AC_VI.
#[cfg(unix)]
const UDP_DSCP_CS4_TOS: u32 = 0x80;

fn io_error_kind_label(kind: std::io::ErrorKind) -> &'static str {
    match kind {
        std::io::ErrorKind::WouldBlock => "would_block",
        std::io::ErrorKind::Interrupted => "interrupted",
        std::io::ErrorKind::ConnectionReset => "connection_reset",
        std::io::ErrorKind::ConnectionRefused => "connection_refused",
        std::io::ErrorKind::TimedOut => "timed_out",
        std::io::ErrorKind::PermissionDenied => "permission_denied",
        std::io::ErrorKind::OutOfMemory => "out_of_memory",
        _ => "other",
    }
}

fn tune_udp_socket(socket: &socket2::Socket, bind_ip: IpAddr) {
    let mut send_buf_set = None;
    for size in UDP_SEND_BUF_TIERS {
        if socket.set_send_buffer_size(size).is_ok() {
            send_buf_set = Some(size);
            break;
        }
    }
    let mut recv_buf_set = None;
    for size in UDP_RECV_BUF_TIERS {
        if socket.set_recv_buffer_size(size).is_ok() {
            recv_buf_set = Some(size);
            break;
        }
    }
    let dscp_ok = set_udp_traffic_class(socket, bind_ip);
    crate::flight_recorder::record_json(
        "udp",
        "udp.socket_tuned",
        serde_json::json!({
            "send_buf_requested": send_buf_set,
            "send_buf_actual": socket.send_buffer_size().ok(),
            "recv_buf_requested": recv_buf_set,
            "recv_buf_actual": socket.recv_buffer_size().ok(),
            "dscp_ok": dscp_ok,
            "ipv4": bind_ip.is_ipv4(),
        }),
    );
}

#[cfg(unix)]
fn set_udp_traffic_class(socket: &socket2::Socket, bind_ip: IpAddr) -> bool {
    let dscp_ok = if bind_ip.is_ipv4() {
        socket.set_tos_v4(UDP_DSCP_CS4_TOS).is_ok()
    } else {
        socket.set_tclass_v6(UDP_DSCP_CS4_TOS).is_ok()
    };
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SO_NET_SERVICE_TYPE = NET_SERVICE_TYPE_VI (Interactive Video) maps
        // outbound media + gamepad feedback/haptics to the Wi-Fi WMM AC_VI TX queue.
        const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
        const NET_SERVICE_TYPE_VI: libc::c_int = 3;
        let service_type = NET_SERVICE_TYPE_VI;
        unsafe {
            let _ = libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                SO_NET_SERVICE_TYPE,
                (&raw const service_type).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
    dscp_ok
}

#[cfg(not(unix))]
fn set_udp_traffic_class(_socket: &socket2::Socket, _bind_ip: IpAddr) -> bool {
    // Windows ignores IP_TOS/IPV6_TCLASS unless a qWave QoS policy applies.
    // Leave packets unmarked there rather than claiming unsupported DSCP behavior.
    false
}

/// Bind a UDP socket on the Tailscale IPv4 address (or loopback in dev mode).
pub async fn bind_udp_socket(bind_ip: IpAddr) -> Result<UdpSocket> {
    let addr = SocketAddr::new(bind_ip, 0);
    let domain = if bind_ip.is_ipv4() {
        socket2::Domain::IPV4
    } else {
        socket2::Domain::IPV6
    };
    let socket = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))
        .with_context(|| format!("cannot create UDP socket for {addr}"))?;
    socket
        .set_nonblocking(true)
        .with_context(|| format!("cannot configure nonblocking UDP socket for {addr}"))?;
    tune_udp_socket(&socket, bind_ip);
    socket
        .bind(&addr.into())
        .with_context(|| format!("cannot bind UDP socket on {addr}"))?;
    let std_socket: std::net::UdpSocket = socket.into();
    UdpSocket::from_std(std_socket).with_context(|| format!("cannot register UDP socket on {addr}"))
}

pub fn select_bind_ip(tailnet_ips: &[IpAddr], loopback: bool) -> Result<IpAddr> {
    if loopback {
        return Ok(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    tailnet_ips
        .iter()
        .copied()
        .find(|ip| ip.is_ipv4() && crate::tailnet::is_tailnet_ip(*ip))
        .context("no Tailscale IPv4 address is available for UDP")
}

#[cfg(feature = "udp")]
pub fn negotiate_codec(requested: &[String]) -> Result<VideoCodec> {
    let host_codecs = crate::codec::host_codecs();
    let parsed: Vec<VideoCodec> = requested
        .iter()
        .filter_map(|name| match name.to_ascii_lowercase().as_str() {
            "hevc" | "h265" => Some(VideoCodec::Hevc),
            "h264" => Some(VideoCodec::H264),
            "av1" => Some(VideoCodec::Av1),
            _ => None,
        })
        .collect();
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
        return Ok(p);
    }
    for codec in &parsed {
        if host_codecs.contains(codec) {
            return Ok(*codec);
        }
    }
    anyhow::bail!("no mutually supported UDP video codec")
}

#[cfg(feature = "udp")]
#[derive(Clone, Copy, Default)]
pub struct LinkFeedback {
    frames: Option<crate::adaptive::LinkSample>,
    rtt: Option<crate::adaptive::LinkSample>,
}

#[cfg(feature = "udp")]
impl LinkFeedback {
    pub(crate) fn reports_after(
        self,
        last: Option<Instant>,
    ) -> [Option<crate::adaptive::LinkSample>; 2] {
        let mut reports = [self.frames, self.rtt];
        reports.sort_by_key(|report| report.map(|sample| sample.at));
        reports.map(|report| report.filter(|sample| last.is_none_or(|at| sample.at > at)))
    }
}

#[cfg(feature = "udp")]
pub struct UdpHostSession {
    bind_ip: IpAddr,
    port: u16,
    token: u64,
    codec: VideoCodec,
    pub(crate) allow_software_av1: bool,
    audio_available: bool,
    last_activity_ms: Arc<AtomicU64>,
    roam_count: Arc<AtomicU64>,
    started_at: Instant,
    shutdown: watch::Sender<bool>,
    #[cfg(feature = "media")]
    video_stream: Arc<VideoStream>,
    #[cfg(feature = "media")]
    keyframe_requests: watch::Sender<u64>,
    link_feedback: watch::Sender<LinkFeedback>,
    video_network: watch::Sender<Option<crate::adaptive::VideoNetworkSample>>,
    viewer_limits: watch::Sender<crate::adaptive::ViewerLimits>,
    #[cfg(feature = "media")]
    display_selection: watch::Sender<String>,
    #[cfg(feature = "media")]
    display_selection_feedback: watch::Sender<Option<crate::server::DisplaySelectionResult>>,
    #[cfg(feature = "media")]
    connection_state: watch::Sender<ConnectionState>,
    #[cfg(feature = "media")]
    input: Option<Arc<std::sync::Mutex<crate::input::InputController>>>,
    #[cfg(feature = "media")]
    controls: UdpControls,
    #[cfg(all(test, feature = "media"))]
    input_maintenance_contended: Arc<AtomicBool>,
    #[cfg(test)]
    test_sink: Arc<UdpVideoSink>,
    peer_addr: Arc<RwLock<Option<SocketAddr>>>,
    direct: Option<crate::direct::DirectPath>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    #[cfg(feature = "media")]
    input_thread: Option<crate::input_thread::InputReceiverThread>,
}

#[cfg(feature = "udp")]
impl UdpHostSession {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        bind_ip: IpAddr,
        requested_codecs: &[String],
        client_wants_audio: bool,
        allow_remote_input: bool,
        allow_clipboard: bool,
        audio_output: Option<watch::Receiver<Option<String>>>,
        outgoing: tokio::sync::mpsc::Sender<serde_json::Value>,
    ) -> Result<Self> {
        Self::start_selected(
            bind_ip,
            negotiate_codec(requested_codecs)?,
            false,
            client_wants_audio,
            allow_remote_input,
            allow_clipboard,
            audio_output,
            outgoing,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn start_selected(
        bind_ip: IpAddr,
        codec: VideoCodec,
        allow_software_av1: bool,
        client_wants_audio: bool,
        allow_remote_input: bool,
        allow_clipboard: bool,
        audio_output: Option<watch::Receiver<Option<String>>>,
        outgoing: tokio::sync::mpsc::Sender<serde_json::Value>,
    ) -> Result<Self> {
        let socket = Arc::new(bind_udp_socket(bind_ip).await?);
        let port = socket.local_addr()?.port();
        let token: u64 = uuid::Uuid::new_v4().as_u128() as u64;
        let peer_addr: Arc<RwLock<Option<SocketAddr>>> = Arc::new(RwLock::new(None));
        let udp_sink = Arc::new(UdpVideoSink::new(socket.clone(), peer_addr.clone(), token));
        let (shutdown, shutdown_rx) = watch::channel(false);
        let started_at = Instant::now();
        let last_activity_ms = Arc::new(AtomicU64::new(0));
        let roam_count = Arc::new(AtomicU64::new(0));

        let (link_feedback, _) = watch::channel(LinkFeedback::default());
        let (video_network, _) = watch::channel(None);

        #[cfg(feature = "media")]
        let (keyframe_requests, _) = watch::channel(0_u64);
        let (viewer_limits, _) = watch::channel(crate::adaptive::ViewerLimits::default());
        #[cfg(feature = "media")]
        let (display_selection, _) = watch::channel(String::new());
        #[cfg(feature = "media")]
        let (display_selection_feedback, _) = watch::channel(None);
        #[cfg(feature = "media")]
        let (connection_state, _) = watch::channel(ConnectionState::Connecting);
        #[cfg(feature = "media")]
        let (audio_enabled, _) = watch::channel(client_wants_audio);

        #[cfg(feature = "media")]
        let video_stream = Arc::new(VideoStream {
            udp_sink: udp_sink.clone(),
            needs_keyframe: AtomicBool::new(true),
            roam_keyframe_requests: AtomicU64::new(0),
            recovery_wake: crate::media::RecoveryWake::default(),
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
        #[cfg(all(test, feature = "media"))]
        let input_maintenance_contended = Arc::new(AtomicBool::new(false));
        #[cfg(not(feature = "media"))]
        let _ = (outgoing, allow_remote_input, allow_clipboard);
        #[cfg(feature = "media")]
        let revoked = Arc::new(AtomicBool::new(false));
        #[cfg(all(feature = "media", windows))]
        let feedback_ready = input.as_ref().map(|ctrl| {
            ctrl.lock()
                .unwrap()
                .shared_gamepads()
                .enable_feedback_wake()
        });
        #[cfg(all(feature = "media", not(windows)))]
        let feedback_ready: Option<Arc<tokio::sync::Notify>> = None;
        #[cfg(feature = "media")]
        let input_queue = input.as_ref().map(|input| {
            let (queue, workers) = crate::session_input::SessionInput::start(
                input.clone(),
                display_selection.clone(),
                display_selection_feedback.subscribe(),
                shutdown_rx.clone(),
                revoked.clone(),
            );
            tasks.extend(workers);
            queue
        });
        #[cfg(feature = "media")]
        let clipboard = allow_clipboard.then(crate::clipboard::backend).flatten();
        #[cfg(feature = "media")]
        if let Some(backend) = clipboard.clone() {
            let mut changes = backend.changes.clone();
            let mut stop = shutdown_rx.clone();
            let outgoing = outgoing.clone();
            let revoked = revoked.clone();
            tasks.push(tokio::spawn(async move {
                changes.borrow_and_update();
                let mut next = backend.current();
                loop {
                    if revoked.load(Ordering::Acquire) {
                        break;
                    }
                    if let Some(message) = next.take() {
                        // Clipboard is JSON text, so no base64 expansion is needed.
                        if let Ok(value) = serde_json::from_str(&message) {
                            tokio::select! {
                                _ = stop.changed() => break,
                                result = outgoing.send(value) => if result.is_err() { break; },
                            }
                        }
                    }
                    tokio::select! {
                        _ = stop.changed() => break,
                        result = changes.changed() => {
                            if result.is_err() { break; }
                            next = changes.borrow_and_update().clone();
                        }
                    }
                }
            }));
        }
        #[cfg(feature = "media")]
        let controls = UdpControls {
            input: input_queue,
            clipboard,
            viewer_limits: viewer_limits.clone(),
            display_selection: display_selection.clone(),
            audio_enabled: audio_enabled.clone(),
            revoked,
        };
        let audio_available =
            cfg!(feature = "media") && client_wants_audio && audio_output.is_some();

        #[cfg(feature = "media")]
        let input_thread = controls.input.as_ref().and_then(|input| {
            crate::input_thread::spawn(bind_ip, token, input.clone(), shutdown_rx.clone())
        });

        #[cfg(feature = "media")]
        if let Some(output) = audio_output
            && client_wants_audio
        {
            tasks.push(tokio::spawn(crate::audio::run_udp(
                udp_sink.clone(),
                connection_state.subscribe(),
                shutdown_rx.clone(),
                output,
                audio_enabled.subscribe(),
                video_network.subscribe(),
            )));
        }

        // Match the reliable control lane's key repeats, idle release and gamepad liveness.
        #[cfg(feature = "media")]
        if let Some(input_ctrl) = input.clone() {
            let shared_gamepads = input_ctrl
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .shared_gamepads();
            let revoked = controls.revoked.clone();
            let mut stop = shutdown_rx.clone();
            let outgoing = outgoing.clone();
            let feedback_sink = udp_sink.clone();
            #[cfg(test)]
            let input_maintenance_contended = input_maintenance_contended.clone();
            tasks.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(10));
                loop {
                    let maintenance = tokio::select! {
                        _ = stop.changed() => break,
                        _ = tick.tick() => true,
                        _ = async { feedback_ready.as_ref().unwrap().notified().await }, if feedback_ready.is_some() => false,
                    };
                    if revoked.load(Ordering::Acquire) {
                        break;
                    }
                    if maintenance {
                        match input_ctrl.try_lock() {
                            Ok(mut guard) => {
                                guard.pump_key_repeats(Instant::now());
                                guard.release_keys_if_idle(Duration::from_secs(2));
                            }
                            Err(std::sync::TryLockError::WouldBlock) => {
                                #[cfg(test)]
                                input_maintenance_contended.store(true, Ordering::Release);
                            }
                            Err(error) => panic!("input controller lock poisoned: {error}"),
                        }
                    }
                    for frame in shared_gamepads.try_haptics() {
                        let _ = feedback_sink.send_gamepad_haptics(&frame).await;
                    }
                    let feedbacks = shared_gamepads
                        .try_feedback(maintenance.then_some(Duration::from_millis(750)));
                    for feedback in feedbacks {
                        if transient_feedback_lane(&feedback).is_some() {
                            let _ = feedback_sink.send_gamepad_feedback(&feedback).await;
                            continue;
                        }
                        let Ok(encoded) = encode_feedback(&feedback) else {
                            continue;
                        };
                        use base64::Engine as _;
                        let message = serde_json::json!({
                            "type": "udp-feedback",
                            "base64": base64::engine::general_purpose::STANDARD.encode(encoded)
                        });
                        tokio::select! {
                            _ = stop.changed() => return,
                            result = outgoing.send(message) => if result.is_err() { return; },
                        }
                    }
                }
            }));
        }

        let (repair_requests, mut repairs) = tokio::sync::mpsc::channel::<(Instant, Vec<u8>)>(16);
        {
            let sink = udp_sink.clone();
            let mut stop = shutdown_rx.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = stop.changed() => break,
                        request = repairs.recv() => {
                            let Some((arrival, request)) = request else { break; };
                            tokio::select! {
                                _ = stop.changed() => break,
                                _ = sink.resend_video(&request, arrival) => {},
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
            let roam_count = roam_count.clone();
            let link_feedback = link_feedback.clone();
            let mut stop = shutdown_rx;
            #[cfg(feature = "media")]
            let connection_state = connection_state.clone();
            #[cfg(feature = "media")]
            let keyframe_requests = keyframe_requests.clone();
            #[cfg(feature = "media")]
            let video_stream = video_stream.clone();
            #[cfg(feature = "media")]
            let controls = controls.clone();

            tasks.push(tokio::spawn(async move {
                const RECV_BATCH_LIMIT: usize = 32;
                let mut buf = vec![0_u8; 64 * 1024];
                let mut cached_peer: Option<SocketAddr> = None;
                let mut left_peer: Option<(SocketAddr, Instant)> = None;
                loop {
                    let first = tokio::select! {
                        _ = stop.changed() => break,
                        res = socket.recv_from(&mut buf) => match res {
                            Ok(pair) => pair,
                            Err(error) => {
                                crate::flight_recorder::record_udp_socket_error(
                                    crate::flight_recorder::UdpSocketErrorMeta {
                                        op: "recv_from",
                                        kind: io_error_kind_label(error.kind()),
                                        raw_os_error: error.raw_os_error(),
                                        bytes: 0,
                                    },
                                );
                                tracing::debug!(%error, "UDP recv error");
                                continue;
                            }
                        }
                    };
                    let mut next = Some(first);
                    let mut processed = 0usize;
                    let mut any_valid = false;
                    while let Some((len, from)) = next {
                        if let Some((hdr, payload)) = decode_packet(&buf[..len])
                            && hdr.token == token
                            && (hdr.kind != PacketKind::VideoProgress || cached_peer == Some(from))
                            && (cached_peer == Some(from)
                                || crate::tailnet::is_tailnet_ip(from.ip())
                                || (bind_ip.is_loopback() && from.ip().is_loopback()))
                        {
                            any_valid = true;

                            // Update peer address seamlessly on initial HELLO or client roam.
                            // Fast path compares the task-local cached peer with zero lock traffic.
                            let mut roamed = false;
                            // A relay can deliver the old path's last packets after
                            // the viewer moved to a faster one. Only a new Hello
                            // moves the session back.
                            let late = hdr.kind != PacketKind::Hello
                                && cached_peer != Some(from)
                                && left_peer.is_some_and(|(peer, at)| {
                                    peer == from && at.elapsed() < LATE_PATH_WINDOW
                                });
                            if cached_peer != Some(from) && !late {
                                let mut guard = peer_addr
                                    .write()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                if *guard != Some(from) {
                                    let peer_class = if from.ip().is_loopback() {
                                        "loopback"
                                    } else {
                                        "tailnet"
                                    };
                                    roamed = guard.is_some();
                                    if roamed {
                                        left_peer = guard.map(|peer| (peer, Instant::now()));
                                        roam_count.fetch_add(1, Ordering::Relaxed);
                                    }
                                    crate::flight_recorder::record_json(
                                        "udp",
                                        "udp.peer_changed",
                                        serde_json::json!({
                                            "peer_class": peer_class,
                                            "port": from.port(),
                                            "initial": !roamed,
                                            "roamed": roamed,
                                        }),
                                    );
                                    tracing::info!(peer_class, roamed, "UDP peer endpoint locked");
                                    if roamed {
                                        udp_sink.pacing.lock().unwrap().reset_path(Instant::now());
                                    }
                                    *guard = Some(from);
                                }
                                cached_peer = *guard;
                            }
                            if roamed && udp_sink.is_connected() {
                                #[cfg(feature = "media")]
                                {
                                    video_stream.needs_keyframe.store(true, Ordering::Release);
                                    video_stream
                                        .roam_keyframe_requests
                                        .fetch_add(1, Ordering::AcqRel);
                                    keyframe_requests.send_modify(|n| *n = n.wrapping_add(1));
                                    video_stream.wake_for_recovery();
                                }
                                tracing::info!("UDP peer roamed; requesting immediate keyframe");
                            }

                            match hdr.kind {
                                PacketKind::Hello => {
                                    let negotiated_caps = hdr.flags & UDP_CAP_SUPPORTED;
                                    udp_sink.set_peer_caps(negotiated_caps);
                                    let ack = encode_packet(
                                        PacketKind::HelloAck,
                                        negotiated_caps,
                                        token,
                                        &[],
                                    );
                                    let _ = socket.send_to(&ack, from).await;
                                    if !udp_sink.is_connected() {
                                        udp_sink.mark_connected();
                                        #[cfg(feature = "media")]
                                        {
                                            connection_state
                                                .send_replace(ConnectionState::Connected);
                                            if hdr.flags & UDP_CAP_CONNECTED_KEYFRAME == 0 {
                                                // Legacy viewers expect an explicit connect IDR. Viewers
                                                // offering the capability know the startup pipeline already
                                                // either sends its initial IDR after connect or recovers one
                                                // when that IDR was dropped while disconnected.
                                                video_stream
                                                    .needs_keyframe
                                                    .store(true, Ordering::Release);
                                                keyframe_requests
                                                    .send_modify(|n| *n = n.wrapping_add(1));
                                                video_stream.wake_for_recovery();
                                            }
                                        }
                                        tracing::info!("UDP transport connected");
                                    }
                                }
                                PacketKind::Ping => {
                                    #[cfg(windows)]
                                    let pong = udp_sink.gaming.reply(hdr.flags, payload).map(
                                        |(flags, bytes)| {
                                            encode_packet(PacketKind::Pong, flags, token, &bytes)
                                        },
                                    );
                                    #[cfg(not(windows))]
                                    let pong =
                                        Some(encode_packet(PacketKind::Pong, 0, token, payload));
                                    if let Some(pong) = pong {
                                        let _ = socket.send_to(&pong, from).await;
                                    }
                                }
                                PacketKind::KeyframeReq => {
                                    crate::flight_recorder::record_json(
                                        "udp",
                                        "udp.keyframe_req",
                                        serde_json::json!({}),
                                    );
                                    #[cfg(feature = "media")]
                                    {
                                        video_stream.needs_keyframe.store(true, Ordering::Release);
                                        keyframe_requests.send_modify(|n| *n = n.wrapping_add(1));
                                        video_stream.wake_for_recovery();
                                    }
                                }
                                PacketKind::VideoProgress => {
                                    udp_sink.note_video_progress(payload);
                                }
                                PacketKind::VideoRepair => {
                                    let now = Instant::now();
                                    udp_sink.note_repair_request(now);
                                    if payload.len() <= 4 + REPAIR_MAX_PARTS * 2 {
                                        let seq = payload
                                            .get(..4)
                                            .and_then(|b| b.try_into().ok())
                                            .map(u32::from_le_bytes)
                                            .unwrap_or(0);
                                        let parts = payload.len().saturating_sub(4) / 2;
                                        let dropped = repair_requests
                                            .try_send((now, payload.to_vec()))
                                            .is_err();
                                        crate::flight_recorder::record_udp_repair(
                                            crate::flight_recorder::UdpRepairMeta {
                                                kind: if dropped {
                                                    "queue_full"
                                                } else {
                                                    "nack_rx"
                                                },
                                                frame_seq: seq,
                                                part: 0,
                                                parts_requested: parts as u16,
                                                parts_sent: 0,
                                                bytes: payload.len() as u32,
                                            },
                                        );
                                    }
                                }
                                PacketKind::LinkStats | PacketKind::RttReport => {
                                    let report = if hdr.kind == PacketKind::RttReport {
                                        payload
                                            .try_into()
                                            .ok()
                                            .map(u16::from_le_bytes)
                                            .filter(|rtt| *rtt != 0)
                                            .map(|rtt| (0, 0, rtt))
                                    } else {
                                        parse_link_stats(payload)
                                    };
                                    if let Some((received, lost, rtt_ms)) = report {
                                        crate::flight_recorder::record_udp_link_stats(
                                            crate::flight_recorder::UdpLinkStatsMeta {
                                                received,
                                                lost,
                                                rtt_ms,
                                                repair_bytes: udp_sink
                                                    .repair_bytes
                                                    .load(Ordering::Relaxed),
                                            },
                                        );
                                        let total = received.saturating_add(lost);
                                        let fraction_lost = if total > 0 {
                                            f64::from(lost) / f64::from(total)
                                        } else {
                                            0.0
                                        };
                                        let rtt = (rtt_ms > 0)
                                            .then(|| Duration::from_millis(u64::from(rtt_ms)));
                                        let at = Instant::now();
                                        if hdr.kind == PacketKind::LinkStats {
                                            udp_sink.note_link_stats(received, lost, rtt_ms, at);
                                        } else {
                                            // RTT-only feedback can revoke clean proof
                                            // on inflation, but cannot prove delivery.
                                            udp_sink.note_link_stats(0, 0, rtt_ms, at);
                                        }
                                        let sample = crate::adaptive::LinkSample {
                                            fraction_lost,
                                            rtt,
                                            at,
                                            loss_evidence: u64::from(total),
                                        };
                                        link_feedback.send_modify(|feedback| {
                                            if hdr.kind == PacketKind::RttReport {
                                                feedback.rtt = Some(sample);
                                            } else {
                                                feedback.frames = Some(sample);
                                            }
                                        });
                                    }
                                }
                                PacketKind::Input => {
                                    #[cfg(feature = "media")]
                                    controls
                                        .handle(
                                            payload,
                                            payload.first().copied()
                                                == Some(
                                                    crate::session_input::BINARY_SEQUENCED_INPUT,
                                                ),
                                        )
                                        .await;
                                    #[cfg(windows)]
                                    udp_sink.gaming.input(hdr.flags);
                                }
                                _ => {}
                            }
                        }
                        processed += 1;
                        if processed >= RECV_BATCH_LIMIT {
                            break;
                        }
                        match socket.try_recv_from(&mut buf) {
                            Ok(pair) => next = Some(pair),
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(error) => {
                                crate::flight_recorder::record_udp_socket_error(
                                    crate::flight_recorder::UdpSocketErrorMeta {
                                        op: "recv_from",
                                        kind: io_error_kind_label(error.kind()),
                                        raw_os_error: error.raw_os_error(),
                                        bytes: 0,
                                    },
                                );
                                tracing::debug!(%error, "UDP recv error");
                                break;
                            }
                        }
                    }
                    if any_valid {
                        let elapsed_ms =
                            started_at.elapsed().as_millis().min(u64::MAX as u128) as u64;
                        last_activity_ms.store(elapsed_ms.max(1), Ordering::Release);
                    }
                }
            }));
        }

        tracing::info!(
            port,
            codec = codec.id(),
            audio = audio_available,
            "UDP session ready"
        );
        Ok(Self {
            bind_ip,
            port,
            token,
            codec,
            allow_software_av1,
            audio_available,
            last_activity_ms,
            roam_count,
            started_at,
            shutdown,
            #[cfg(feature = "media")]
            video_stream,
            #[cfg(feature = "media")]
            keyframe_requests,
            link_feedback,
            video_network,
            viewer_limits,
            #[cfg(feature = "media")]
            display_selection,
            #[cfg(feature = "media")]
            display_selection_feedback,
            #[cfg(feature = "media")]
            connection_state,
            #[cfg(feature = "media")]
            input,
            #[cfg(feature = "media")]
            controls,
            #[cfg(all(test, feature = "media"))]
            input_maintenance_contended,
            #[cfg(test)]
            test_sink: udp_sink,
            peer_addr,
            direct: None,
            tasks,
            #[cfg(feature = "media")]
            input_thread,
        })
    }

    pub fn bind_ip(&self) -> IpAddr {
        self.bind_ip
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn token_hex(&self) -> String {
        format!("{:016x}", self.token)
    }

    pub fn matches_token(&self, token_hex: &str) -> bool {
        token_hex.len() == 16 && u64::from_str_radix(token_hex, 16).ok() == Some(self.token)
    }

    /// The viewer's current session address. During a direct connection this
    /// is the tunnel on this host.
    pub fn viewer_ip(&self) -> Option<IpAddr> {
        let peer = *self.peer_addr.read().unwrap_or_else(|e| e.into_inner());
        peer.map(|peer| peer.ip())
    }

    /// Looks for a path that avoids Tailscale's relay. A new attempt replaces
    /// the previous one. The session stays on Tailscale until the viewer moves.
    pub fn start_direct(
        &mut self,
        message: &serde_json::Value,
        relayed: impl Future<Output = bool> + Send + 'static,
        outgoing: tokio::sync::mpsc::Sender<serde_json::Value>,
    ) {
        let session = SocketAddr::new(self.bind_ip, self.port);
        self.direct = None;
        self.direct = crate::direct::DirectPath::start(message, session, relayed, outgoing);
    }

    pub fn direct_viewer_addresses(&self, message: &serde_json::Value) {
        if let Some(direct) = &self.direct {
            direct.viewer_addresses(message);
        }
    }

    pub fn roam_count(&self) -> u64 {
        self.roam_count.load(Ordering::Acquire)
    }

    pub fn ready_payload(&self, kind: &str) -> serde_json::Value {
        serde_json::json!({
            "type": kind,
            "port": self.port(),
            "address": self.bind_ip().to_string(),
            "token": self.token_hex(),
            "codec": self.video_codec().id(),
            "audio": self.audio_available(),
            "mtu": UDP_VIDEO_CHUNK,
            "videoRepair": true,
        })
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

    pub async fn handle_reliable_control(&self, bytes: &[u8]) {
        #[cfg(feature = "media")]
        self.controls.handle(bytes, true).await;
        #[cfg(not(feature = "media"))]
        let _ = bytes;
    }

    pub async fn handle_reliable_control_bytes(&self, bytes: Bytes) {
        #[cfg(feature = "media")]
        self.controls.handle_owned(bytes).await;
        #[cfg(not(feature = "media"))]
        let _ = bytes;
    }

    #[cfg(feature = "media")]
    pub fn video_stream(&self) -> Arc<VideoStream> {
        self.video_stream.clone()
    }

    #[cfg(feature = "media")]
    pub fn keyframe_requests(&self) -> watch::Receiver<u64> {
        self.keyframe_requests.subscribe()
    }

    pub fn link_feedback(&self) -> watch::Receiver<LinkFeedback> {
        self.link_feedback.subscribe()
    }

    pub fn video_network_sender(
        &self,
    ) -> watch::Sender<Option<crate::adaptive::VideoNetworkSample>> {
        self.video_network.clone()
    }

    pub fn viewer_limits(&self) -> watch::Receiver<crate::adaptive::ViewerLimits> {
        self.viewer_limits.subscribe()
    }

    pub fn seed_viewer_limits(&self, limits: crate::adaptive::ViewerLimits) {
        self.viewer_limits.send_replace(limits);
    }

    #[cfg(feature = "media")]
    pub fn display_selection(&self) -> watch::Receiver<String> {
        self.display_selection.subscribe()
    }

    #[cfg(feature = "media")]
    pub fn select_display(&self, display_id: &str) {
        // Capture validates the target. Input geometry follows capture feedback.
        self.display_selection.send_replace(display_id.to_owned());
    }

    #[cfg(feature = "media")]
    pub fn display_selection_feedback_sender(
        &self,
    ) -> watch::Sender<Option<crate::server::DisplaySelectionResult>> {
        self.display_selection_feedback.clone()
    }

    #[cfg(feature = "media")]
    pub fn connection_state(&self) -> watch::Receiver<ConnectionState> {
        self.connection_state.subscribe()
    }

    #[cfg(feature = "media")]
    pub fn revoke_input(&self) {
        self.controls.revoked.store(true, Ordering::Release);
        if let Some(ctrl) = &self.input {
            let mut guard = ctrl.lock().unwrap();
            guard.revoke_input();
        }
    }

    #[cfg(all(test, feature = "media"))]
    pub(crate) fn test_control_permissions(&self) -> (bool, bool) {
        (self.input.is_some(), self.controls.clipboard.is_some())
    }

    pub async fn close(mut self) {
        let _ = self.shutdown.send(true);
        drop(self.direct.take());
        #[cfg(feature = "media")]
        drop(self.input_thread.take());
        #[cfg(feature = "media")]
        {
            self.connection_state.send_replace(ConnectionState::Closed);
            self.revoke_input();
        }
        for task in self.tasks.drain(..) {
            task.abort();
            let _ = task.await;
        }
    }
}

#[cfg(feature = "udp")]
impl Drop for UdpHostSession {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        #[cfg(feature = "media")]
        drop(self.input_thread.take());
        #[cfg(feature = "media")]
        self.revoke_input();
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[cfg(feature = "media")]
#[derive(Clone)]
struct UdpControls {
    input: Option<crate::session_input::SessionInput>,
    clipboard: Option<crate::clipboard::Backend>,
    viewer_limits: watch::Sender<crate::adaptive::ViewerLimits>,
    display_selection: watch::Sender<String>,
    audio_enabled: watch::Sender<bool>,
    revoked: Arc<AtomicBool>,
}

#[cfg(feature = "media")]
impl UdpControls {
    fn try_handle_inline(&self, bytes: &[u8], reliable: bool) -> bool {
        if self.revoked.load(Ordering::Acquire) {
            return true;
        }
        if let Some(input) = &self.input
            && input.is_duplicate_sequenced_input(bytes)
        {
            return true;
        }
        if reliable {
            if let Some(enabled) = crate::session_input::parse_audio_enabled(bytes) {
                self.audio_enabled.send_replace(enabled);
                return true;
            }
            if let Some(limits) = crate::adaptive::ViewerLimits::parse(bytes) {
                self.viewer_limits.send_replace(limits);
                return true;
            }
            if let Some(content) = crate::clipboard::parse(bytes) {
                if let Some(backend) = &self.clipboard {
                    backend.set(content);
                }
                return true;
            }
        }
        if let Some(input) = &self.input {
            let allow_reliable = reliable
                || bytes.first().copied() == Some(crate::session_input::BINARY_SEQUENCED_INPUT);
            if allow_reliable && input.try_fast_reliable_input(bytes) {
                return true;
            }
            if input.try_fast_pointer_motion(bytes) {
                return true;
            }
            if input.try_fast_gamepad(bytes).is_some() {
                return true;
            }
            input.try_fast_positioned_input(bytes, allow_reliable)
        } else {
            if reliable && bytes.first() == Some(&10) {
                // Display selection also belongs to view-only sessions.
                if let Ok(display) = std::str::from_utf8(bytes.get(2..).unwrap_or_default())
                    && bytes.get(1).copied().map(usize::from) == Some(display.len())
                    && !display.is_empty()
                {
                    self.display_selection.send_replace(display.to_owned());
                }
            }
            true
        }
    }

    async fn handle(&self, bytes: &[u8], reliable: bool) {
        if self.try_handle_inline(bytes, reliable) {
            return;
        }
        if let Some(input) = &self.input {
            if reliable {
                input.send(Bytes::copy_from_slice(bytes), true).await;
            } else {
                input.send_udp(bytes).await;
            }
        }
    }

    async fn handle_owned(&self, bytes: Bytes) {
        if self.try_handle_inline(&bytes, true) {
            return;
        }
        if let Some(input) = &self.input {
            input.send(bytes, true).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn tune_udp_socket_sets_dscp_cs4_and_macos_vi_service_type() {
        use std::os::fd::AsRawFd;
        const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
        const NET_SERVICE_TYPE_VI: libc::c_int = 3;

        let socket = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .unwrap();
        tune_udp_socket(&socket, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(socket.tos_v4().unwrap(), UDP_DSCP_CS4_TOS);
        let mut val: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                SO_NET_SERVICE_TYPE,
                (&raw mut val).cast::<libc::c_void>(),
                &raw mut len,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(val, NET_SERVICE_TYPE_VI);
    }

    #[cfg(feature = "media")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn both_input_sockets_preserve_wheel_backfill_and_recovery_during_worker_contention() {
        let session = UdpHostSession::start(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &["h264".into()],
            false,
            true,
            false,
            None,
            tokio::sync::mpsc::channel(8).0,
        )
        .await
        .unwrap();
        let input = session
            .input
            .as_ref()
            .expect("input controller unavailable")
            .clone();
        let next = input.lock().unwrap().sequenced_next_shared();
        let dedicated_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let dedicated_address = dedicated_socket.local_addr().unwrap();
        let dedicated = crate::input_thread::spawn_on_socket(
            dedicated_socket,
            session.token,
            Duration::ZERO,
            session.controls.input.as_ref().unwrap().clone(),
            session.shutdown.subscribe(),
        )
        .unwrap();
        let main_address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), session.port());
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        // Confirm both receivers and the client's I/O registration before
        // forcing contention. These packets do not admit or dispatch input.
        let mut buf = [0; 2048];
        for (address, kind, expected) in [
            (main_address, PacketKind::Hello, PacketKind::HelloAck),
            (dedicated_address, PacketKind::Ping, PacketKind::Pong),
        ] {
            client
                .send_to(&encode_packet(kind, 0, session.token, &[]), address)
                .await
                .unwrap();
            let (len, from) =
                tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
                    .await
                    .expect("input socket did not become ready")
                    .unwrap();
            let (header, payload) = decode_packet(&buf[..len]).unwrap();
            assert_eq!(from, address);
            assert_eq!(header.kind, expected);
            assert!(payload.is_empty());
        }
        session
            .input_maintenance_contended
            .store(false, Ordering::Release);
        let (locked, acquired) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            let _guard = input.lock().unwrap();
            let _ = locked.send(());
            blocked.recv_timeout(Duration::from_secs(5))
        });
        acquired.await.unwrap();
        // Exercise maintenance while the real controller is held. One session
        // runtime worker makes a blocking maintenance lock stop the main socket.
        tokio::time::timeout(Duration::from_secs(2), async {
            while !session.input_maintenance_contended.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("maintenance did not observe controller contention");
        let packet = |sequence: u32| {
            let mut bytes = vec![crate::session_input::BINARY_SEQUENCED_INPUT];
            bytes.extend_from_slice(&sequence.to_le_bytes());
            // A zero-delta wheel exercises the current kind-4 wrapper without
            // injecting a key, button, scroll, or pointer movement.
            bytes.extend_from_slice(&[4, 0, 0, 0, 0, 0, 0x40]);
            bytes
        };
        for (address, sequence) in [
            (main_address, 3),
            (dedicated_address, 2),
            (main_address, 3),
            (dedicated_address, 1),
        ] {
            client
                .send_to(
                    &encode_packet(PacketKind::Input, 0, session.token, &packet(sequence)),
                    address,
                )
                .await
                .unwrap();
            // A Pong from the same socket proves its earlier admission returned
            // while the actual input worker still waits for the controller.
            client
                .send_to(
                    &encode_packet(PacketKind::Ping, 0, session.token, b"admitted"),
                    address,
                )
                .await
                .unwrap();
            let (len, from) =
                tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
                    .await
                    .unwrap_or_else(|error| {
                        panic!("no Pong for input sequence {sequence} on {address}: {error}")
                    })
                    .unwrap();
            let (header, payload) = decode_packet(&buf[..len]).unwrap();
            assert_eq!(from, address);
            assert_eq!(header.kind, PacketKind::Pong);
            assert_eq!(payload, b"admitted");
        }
        assert_eq!(next.load(Ordering::Acquire), 0);
        // The missing first event arrives through the real reliable fallback.
        // Its kind 20 wrapper must survive queue admission to close the gap.
        session.handle_reliable_control(&packet(0)).await;
        release.send(()).unwrap();
        blocker
            .await
            .unwrap()
            .expect("controller contention ended before reliable backfill");
        tokio::time::timeout(Duration::from_secs(2), async {
            while next.load(Ordering::Acquire) != 4 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("sequenced UDP input was lost before reliable backfill");
        // Every completed sequence must be filtered on both socket senders.
        let sender = session.controls.input.as_ref().unwrap().udp_sender();
        assert!(!sender.send(&packet(1)).await);
        assert!(!sender.clone().send(&packet(2)).await);
        assert_eq!(next.load(Ordering::Acquire), 4);
        let mut recovery = vec![crate::session_input::BINARY_INPUT_RECOVERY];
        recovery.extend_from_slice(&6_u32.to_le_bytes());
        // Both socket routes must keep recovery on the reliable transport.
        // Sequence 4 is lost. Sequence 5 precedes recovery; 7 must wait for it.
        for (address, sequence) in [(main_address, 5), (dedicated_address, 7)] {
            for payload in [&packet(sequence)[..], &recovery] {
                client
                    .send_to(
                        &encode_packet(PacketKind::Input, 0, session.token, payload),
                        address,
                    )
                    .await
                    .unwrap();
            }
            client
                .send_to(
                    &encode_packet(PacketKind::Ping, 0, session.token, b"recovery pending"),
                    address,
                )
                .await
                .unwrap();
            let (len, from) =
                tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
                    .await
                    .unwrap()
                    .unwrap();
            let (header, payload) = decode_packet(&buf[..len]).unwrap();
            assert_eq!(from, address);
            assert_eq!(header.kind, PacketKind::Pong);
            assert_eq!(payload, b"recovery pending");
        }
        assert!(!sender.send(&recovery).await);
        assert_eq!(next.load(Ordering::Acquire), 4);
        session.handle_reliable_control(&recovery).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while next.load(Ordering::Acquire) != 8 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reliable recovery did not release buffered wheel input");
        // Stale copies cannot re-open the skipped range on either socket.
        for address in [main_address, dedicated_address] {
            for sequence in [0, 4, 5, 6, 7] {
                assert!(!sender.send(&packet(sequence)).await);
                client
                    .send_to(
                        &encode_packet(PacketKind::Input, 0, session.token, &packet(sequence)),
                        address,
                    )
                    .await
                    .unwrap();
            }
            client
                .send_to(
                    &encode_packet(PacketKind::Ping, 0, session.token, b"late copies"),
                    address,
                )
                .await
                .unwrap();
            let (len, from) =
                tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
                    .await
                    .unwrap()
                    .unwrap();
            let (header, payload) = decode_packet(&buf[..len]).unwrap();
            assert_eq!(from, address);
            assert_eq!(header.kind, PacketKind::Pong);
            assert_eq!(payload, b"late copies");
        }
        session.handle_reliable_control(&packet(5)).await;
        assert_eq!(next.load(Ordering::Acquire), 8);
        drop(dedicated);
        let _reused = std::net::UdpSocket::bind(dedicated_address)
            .expect("dedicated receiver leaked its socket");
    }

    #[cfg(feature = "udp")]
    #[tokio::test]
    async fn seeded_viewer_limits_are_visible_before_media_subscribes() {
        let session = UdpHostSession::start(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &["h264".into()],
            false,
            false,
            false,
            None,
            tokio::sync::mpsc::channel(8).0,
        )
        .await
        .unwrap();
        let limits = crate::adaptive::ViewerLimits {
            max_fps: Some(60),
            max_bitrate_kbps: Some(10_000),
            ..Default::default()
        };
        session.seed_viewer_limits(limits);
        assert_eq!(*session.viewer_limits().borrow(), limits);
        session.close().await;
    }

    #[cfg(feature = "udp")]
    #[tokio::test]
    async fn repairs_a_lost_udp_video_fragment_without_replacing_the_session() {
        let session = UdpHostSession::start(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &["h264".into()],
            false,
            false,
            false,
            None,
            tokio::sync::mpsc::channel(8).0,
        )
        .await
        .unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let host = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), session.port());
        let token = u64::from_str_radix(&session.token_hex(), 16).unwrap();
        client
            .send_to(&encode_packet(PacketKind::Hello, 0, token, &[]), host)
            .await
            .unwrap();
        let mut buf = vec![0; 2048];
        client.recv_from(&mut buf).await.unwrap();
        for is_key in [true, false] {
            let seq: u32 = if is_key { 100 } else { 101 };
            let missing: u16 = 23;
            let mut lost = None;
            session.test_sink.start_video_frame(
                60 * (UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 9),
                2_000,
                is_key,
            );
            for part in 0..60_u16 {
                let mut fragment = seq.to_le_bytes().to_vec();
                fragment.push(2 | u8::from(is_key));
                fragment.extend_from_slice(&part.to_le_bytes());
                fragment.extend_from_slice(&60_u16.to_le_bytes());
                fragment.extend_from_slice(&[part as u8; UDP_VIDEO_CHUNK]);
                session
                    .test_sink
                    .send_video(&Bytes::from(fragment.clone()), is_key)
                    .await
                    .unwrap();
                let (n, _) = client.recv_from(&mut buf).await.unwrap();
                assert_eq!(decode_packet(&buf[..n]).unwrap().1, fragment);
                if part == missing {
                    lost = Some(fragment);
                }
            }
            session.test_sink.finish_video_frame();
            // Simulate one missing datagram at the receiver, then ask for only
            // that part through the actual UDP receive loop. No reconnect/IDR.
            let mut nack = vec![(UDP_PROTO_VERSION << 6) | 0x24, 0];
            nack.extend_from_slice(&token.to_le_bytes());
            nack.extend_from_slice(&seq.to_le_bytes());
            nack.extend_from_slice(&missing.to_le_bytes());
            client.send_to(&nack, host).await.unwrap();
            let (n, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
                .await
                .expect("the host must repair a missing fragment in the live UDP session")
                .unwrap();
            assert_eq!(decode_packet(&buf[..n]).unwrap().1, lost.unwrap());
        }
        // Exercise the same repair wire format used by older viewers after a
        // sharp rate cut. Cover an entire missing IDR and a burst of lost
        // delta fragments, in addition to the wholly missing delta.
        for (seq, parts, is_key, whole_frame) in [
            (102_u32, 20_u16, false, true),
            (103, 60, true, true),
            (104, 20, false, false),
        ] {
            session.test_sink.start_video_frame(
                usize::from(parts) * (UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 9),
                250,
                is_key,
            );
            for part in 0..parts {
                let mut fragment = seq.to_le_bytes().to_vec();
                fragment.push(2 | u8::from(is_key));
                fragment.extend_from_slice(&part.to_le_bytes());
                fragment.extend_from_slice(&parts.to_le_bytes());
                fragment.extend_from_slice(&[part as u8; UDP_VIDEO_CHUNK]);
                session
                    .test_sink
                    .send_video(&Bytes::from(fragment), is_key)
                    .await
                    .unwrap();
                client.recv_from(&mut buf).await.unwrap();
            }
            session.test_sink.finish_video_frame();
            let missing = if whole_frame { 0..parts } else { 1..parts };
            let mut request = seq.to_le_bytes().to_vec();
            if !whole_frame {
                for part in missing.clone() {
                    request.extend_from_slice(&part.to_le_bytes());
                }
            }
            let nack = encode_packet(PacketKind::VideoRepair, 0, token, &request);
            client.send_to(&nack, host).await.unwrap();
            // A repair batch stops at its production deadline. Slow scheduling
            // can leave parts for a later NACK, just as on the viewer path.
            // Keep the socket watchdog separate from the simulated-clock test
            // that checks pacing against viewer assembly deadlines.
            let mut pending = missing.collect::<std::collections::BTreeSet<_>>();
            let budget = if is_key {
                KEYFRAME_REPAIR_BUDGET
            } else {
                DELTA_REPAIR_BUDGET
            };
            let mut retry = tokio::time::interval(budget);
            retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            retry.tick().await;
            tokio::time::timeout(Duration::from_secs(2), async {
                while !pending.is_empty() {
                    tokio::select! {
                        received = client.recv_from(&mut buf) => {
                            let (n, _) = received.unwrap();
                            let (header, fragment) = decode_packet(&buf[..n]).unwrap();
                            assert_eq!(header.token, token);
                            assert_eq!(header.kind, PacketKind::Video);
                            assert_eq!(&fragment[..4], &seq.to_le_bytes());
                            let part = u16::from_le_bytes(fragment[5..7].try_into().unwrap());
                            assert!(part < parts);
                            assert_eq!(&fragment[7..9], &parts.to_le_bytes());
                            assert_eq!(&fragment[9..], &[part as u8; UDP_VIDEO_CHUNK]);
                            pending.remove(&part);
                        }
                        _ = retry.tick() => {
                            let mut request = seq.to_le_bytes().to_vec();
                            for part in &pending {
                                request.extend_from_slice(&part.to_le_bytes());
                            }
                            let nack = encode_packet(PacketKind::VideoRepair, 0, token, &request);
                            client.send_to(&nack, host).await.unwrap();
                        }
                    }
                }
            })
            .await
            .expect("the host must deliver all requested fragments in the live UDP session");
        }
        session.close().await;
    }

    /// Drives one frame through the pacer with a simulated clock and returns
    /// how long the frame takes to fully emit.
    fn simulate_frame(
        pacer: &mut UdpPacer,
        wire_bytes: usize,
        target_kbps: u32,
        keyframe: bool,
        now: &mut Instant,
    ) -> Duration {
        let datagram = UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 9;
        let parts = wire_bytes.div_ceil(datagram);
        let started = *now;
        pacer.start_frame(parts * datagram, target_kbps, keyframe, *now);
        for _ in 0..parts {
            loop {
                let delay = pacer.delay_for(datagram, *now);
                if delay.is_zero() {
                    break;
                }
                *now += delay.max(Duration::from_micros(100));
            }
        }
        pacer.finish_frame(*now);
        now.saturating_duration_since(started)
    }

    #[test]
    fn lan_credit_requires_fresh_delivery_and_only_spends_earned_bytes() {
        let start = Instant::now();
        let mut pacer = UdpPacer::new(start);
        pacer.lan_frame_credit = true;
        pacer.start_frame(75_000, 35_000, false, start);
        pacer.finish_frame(start);
        let mut now = start + Duration::from_millis(17);
        pacer.note_link_stats(0, 0, 4, now);
        assert!(!simulate_frame(&mut pacer, 75_000, 35_000, false, &mut now).is_zero());
        pacer.note_link_stats(60, 0, 4, now);
        now += Duration::from_millis(17);
        assert!(simulate_frame(&mut pacer, 75_000, 35_000, false, &mut now).is_zero());
        assert!(!simulate_frame(&mut pacer, 75_000, 35_000, false, &mut now).is_zero());
        now += Duration::from_millis(17);
        pacer.start_frame(150_000, 35_000, true, now);
        assert_eq!(pacer.tokens, UdpPacer::FRAME_BURST_CAP);
        pacer.finish_frame(now);
        now += Duration::from_millis(17);
        pacer.start_frame(150_000, 35_000, false, now);
        assert_eq!(pacer.tokens, 87_500.0);
        pacer.note_link_stats(0, 0, 6, now);
        assert_eq!(pacer.tokens, UdpPacer::FRAME_BURST_CAP);
        pacer.note_link_stats(60, 0, 4, now);
        now += UdpPacer::CLEAN_FEEDBACK_FRESHNESS;
        pacer.note_link_stats(1, 0, 4, now);
        assert_eq!(pacer.burst(now), UdpPacer::FRAME_BURST_CAP);
        pacer.note_link_stats(60, 0, 4, now);
        assert_eq!(pacer.burst(now), 87_500.0);
        pacer.start_repair(1_180, false, now, now).unwrap();
        assert_eq!(pacer.burst(now), UdpPacer::FRAME_BURST_CAP);
        pacer.set_repair_rate(0.0, now);
        pacer.finish_frame(now);
        pacer.start_frame(150_000, 50_000, false, now);
        assert!(pacer.tokens < UdpPacer::FRAME_BURST_CAP);
        pacer.finish_frame(now);
        pacer.note_link_stats(60, 0, 4, now);
        now += Duration::from_millis(17);
        pacer.start_frame(150_000, 50_000, false, now);
        assert_eq!(pacer.tokens, 96.0 * 1024.0);
        pacer.note_link_stats(59, 1, 4, now);
        assert!(pacer.tokens < UdpPacer::FRAME_BURST_CAP);
    }

    #[test]
    fn proven_clean_link_bursts_steady_state_frames_at_line_rate() {
        let mut now = Instant::now();
        let mut pacer = UdpPacer::new(now);
        // A 20Mbps 60fps stream produces ~42KB frames every 16.7ms. Before any
        // feedback the pacer is unproven and must spread at 1.5x target.
        let frame_bytes = 41_667usize;
        let spread = simulate_frame(&mut pacer, frame_bytes, 20_000, false, &mut now);
        assert!(
            spread > Duration::from_millis(5),
            "unproven links keep conservative spreading, got {spread:?}"
        );
        // A clean report proves the feedback loop. Steady-state frames then
        // emit at line rate because credit accumulates to a frame's size
        // during the idle gap between frames.
        now += Duration::from_millis(16);
        pacer.note_link_stats(60, 0, 10, now);
        // Proof changes the ceiling. Credit still comes from normal refill.
        now += Duration::from_millis(16);
        for frame in 0..10 {
            // Alternate small UI updates with full motion. Both fit in the
            // credit earned over one frame interval on this clean link.
            let bytes = if frame % 2 == 0 { 6_000 } else { frame_bytes };
            let spread = simulate_frame(&mut pacer, bytes, 20_000, false, &mut now);
            assert!(
                spread < Duration::from_millis(1),
                "proven-clean steady-state frame {frame} must complete nearly immediately, got {spread:?}"
            );
            now += Duration::from_millis(16) - spread.min(Duration::from_millis(16));
        }
        // Sustained overproduction stays rate-limited: back-to-back frames
        // with no idle gap cannot accumulate burst credit. The first frame
        // still carries the previous idle gap's inventory, so measure only
        // the frames after it: each must spread at the token rate as before.
        simulate_frame(&mut pacer, frame_bytes, 20_000, false, &mut now);
        for frame in 0..3 {
            let spread = simulate_frame(&mut pacer, frame_bytes, 20_000, false, &mut now);
            assert!(
                spread > Duration::from_millis(5),
                "sustained back-to-back frame {frame} must stay rate-limited, got {spread:?}"
            );
        }
    }

    #[test]
    fn loss_and_rtt_inflation_restore_spreading() {
        let mut now = Instant::now();
        let mut pacer = UdpPacer::new(now);
        let frame_bytes = 41_667usize;
        // Establish the stream rate with an unproven spread frame first, then
        // prove the link clean and idle so burst credit can accumulate.
        simulate_frame(&mut pacer, frame_bytes, 20_000, false, &mut now);
        now += Duration::from_millis(16);
        pacer.note_link_stats(60, 0, 10, now);
        now += Duration::from_millis(16);
        let burst = simulate_frame(&mut pacer, frame_bytes, 20_000, false, &mut now);
        assert!(
            burst < Duration::from_millis(1),
            "clean link should burst, got {burst:?}"
        );
        // Loss revokes bursting for the congestion memory window.
        now += Duration::from_millis(16);
        pacer.note_link_stats(57, 3, 10, now);
        now += Duration::from_millis(16);
        let spread = simulate_frame(&mut pacer, frame_bytes, 20_000, false, &mut now);
        assert!(
            spread > Duration::from_millis(5),
            "loss must restore spreading, got {spread:?}"
        );
        // Clean reports inside the memory window do not re-prove the link.
        now += Duration::from_millis(16);
        pacer.note_link_stats(60, 0, 10, now);
        now += Duration::from_millis(16);
        let spread = simulate_frame(&mut pacer, frame_bytes, 20_000, false, &mut now);
        assert!(
            spread > Duration::from_millis(5),
            "congestion memory must hold, got {spread:?}"
        );
        // After the memory window a clean report re-proves the link.
        now += UdpPacer::CONGESTION_MEMORY;
        simulate_frame(&mut pacer, frame_bytes, 20_000, false, &mut now);
        pacer.note_link_stats(60, 0, 10, now);
        now += Duration::from_millis(16);
        let burst = simulate_frame(&mut pacer, frame_bytes, 20_000, false, &mut now);
        assert!(
            burst < Duration::from_millis(1),
            "re-proven link should burst, got {burst:?}"
        );
        // RTT inflated far above its floor also revokes bursting.
        now += Duration::from_millis(16);
        pacer.note_link_stats(0, 0, 60, now);
        now += Duration::from_millis(16);
        let spread = simulate_frame(&mut pacer, frame_bytes, 20_000, false, &mut now);
        assert!(
            spread > Duration::from_millis(5),
            "RTT inflation must restore spreading, got {spread:?}"
        );
    }

    #[test]
    fn busy_game_host_keeps_bursting_on_a_clean_lan() {
        // Once-a-second reports from an Android TV on Wi-Fi. A pause menu, then
        // a game that fills the host, then the menu again: (RTT ms, fps, Mbps).
        // No frame was lost, and the RTT rose while the bitrate fell.
        let reports = [
            (6, 62, 5.1),
            (9, 60, 6.3),
            (8, 60, 9.7),
            (7, 60, 15.8),
            (7, 60, 26.1),
            (7, 59, 26.8),
            (13, 35, 14.8),
            (15, 36, 15.6),
            (20, 37, 15.4),
            (23, 36, 16.2),
            (24, 34, 15.6),
            (19, 40, 17.7),
            (17, 35, 14.7),
            (11, 58, 25.7),
            (11, 60, 26.9),
        ];
        let mut now = Instant::now();
        let mut pacer = UdpPacer::new(now);
        let mut gameplay = Vec::new();
        for (rtt, fps, mbps) in reports {
            let bytes = (mbps * 1e6 / 8.0 / f64::from(fps)) as usize;
            for _ in 0..fps {
                let spread = simulate_frame(&mut pacer, bytes, 30_000, false, &mut now);
                if fps <= 40 {
                    gameplay.push(spread);
                }
                now += Duration::from_secs_f64(1.0 / f64::from(fps)).saturating_sub(spread);
            }
            pacer.note_link_stats(fps, 0, rtt, now);
        }
        gameplay.sort();
        let (median, longest) = (gameplay[gameplay.len() / 2], *gameplay.last().unwrap());
        println!("gameplay frame send time: median {median:?}, longest {longest:?}");
        assert!(longest < Duration::from_millis(3), "{median:?} {longest:?}");
        // A real queue still restores spreading at once.
        pacer.note_link_stats(60, 0, 40, now);
        assert!(pacer.clean_until.is_none());
    }

    #[test]
    fn clean_proof_requires_media_and_expires_despite_rtt_only_feedback() {
        let t0 = Instant::now();
        let mut pacer = UdpPacer::new(t0);
        pacer.start_frame(48_000, 20_000, false, t0);
        let base = pacer.burst(t0);
        let base_rate = pacer.rate(t0);
        for (received, lost, rtt) in [(0, 0, 0), (0, 0, 10)] {
            pacer.note_link_stats(received, lost, rtt, t0);
            assert_eq!(pacer.burst(t0), base);
        }
        pacer.note_link_stats(60, 0, 10, t0);
        assert_eq!(pacer.burst(t0), 48_000.0);
        assert!(pacer.rate(t0) > base_rate);
        let almost_stale = t0 + UdpPacer::CLEAN_FEEDBACK_FRESHNESS - Duration::from_millis(1);
        pacer.note_link_stats(0, 0, 10, almost_stale);
        let stale = t0 + UdpPacer::CLEAN_FEEDBACK_FRESHNESS;
        pacer.refill(stale);
        assert_eq!(pacer.burst(stale), base);
        assert!(pacer.tokens <= base);
        assert_eq!(pacer.rate(stale), base_rate);
        pacer.note_link_stats(0, 0, 10, stale);
        assert_eq!(pacer.burst(stale), base);
        pacer.note_link_stats(60, 0, 10, stale);
        assert!(pacer.burst(stale) > base);
        pacer.note_link_stats(0, 0, 60, stale);
        assert_eq!(pacer.burst(stale), base);
        assert_eq!(pacer.rate(stale), base_rate);
        let cooldown = stale + UdpPacer::CONGESTION_MEMORY;
        pacer.note_link_stats(0, 0, 10, cooldown);
        assert_eq!(pacer.burst(cooldown), base);
        pacer.note_link_stats(60, 0, 10, cooldown);
        assert!(pacer.burst(cooldown) > base);
    }

    #[test]
    fn idle_and_roam_discard_proof_and_accumulated_adaptive_credit() {
        let t0 = Instant::now();
        let mut pacer = UdpPacer::new(t0);
        pacer.start_frame(48_000, 20_000, false, t0);
        pacer.note_link_stats(60, 0, 10, t0);
        let resume = t0 + UdpPacer::CLEAN_FEEDBACK_FRESHNESS;
        // Even a late report about pre-idle media does not authorize a burst
        // when capture resumes after an idle period.
        pacer.note_link_stats(60, 0, 10, resume);
        pacer.start_frame(48_000, 20_000, false, resume);
        assert!(pacer.clean_until.is_none());
        let base = pacer.burst(resume);
        assert!(pacer.tokens <= base);
        pacer.note_link_stats(60, 0, 10, resume);
        pacer.refill(resume + Duration::from_millis(30));
        assert!(pacer.tokens > base);
        pacer.reset_path(resume + Duration::from_millis(30));
        assert!(pacer.clean_until.is_none());
        assert!(pacer.rtt_floor_ms.is_none());
        assert!(pacer.tokens <= pacer.burst(resume + Duration::from_millis(30)));
        // A new path must prove media delivery, even if its RTT looks healthy.
        pacer.note_link_stats(0, 0, 40, resume + Duration::from_millis(31));
        assert!(pacer.clean_until.is_none());
    }

    #[test]
    fn an_early_viewer_report_ends_packet_spreading_after_a_pause() {
        // Read for five seconds, then scroll for one second at 60 fps on a clean
        // link with a 6 ms round trip. Compare the regular report, up to a
        // second later, with one that follows the first frame.
        // At 40 Mbps a frame exceeds the 48 KB burst, so part of it stays spread.
        let frame = Duration::from_micros(16_667);
        for (mbps, saves_ms) in [(8, 5), (20, 5), (40, 3)] {
            let kbps = mbps * 1_000;
            let mut results = Vec::new();
            for early in [false, true] {
                let mut now = Instant::now();
                let mut pacer = UdpPacer::new(now);
                let mut spread = Vec::new();
                for part in 0..2 {
                    now += Duration::from_secs(5);
                    let start = now;
                    let report = if early {
                        // One round trip and the viewer's 10 ms maintenance tick.
                        start + Duration::from_millis(16)
                    } else {
                        start + Duration::from_secs(1)
                    };
                    let mut reported = false;
                    spread.clear();
                    for index in 0..60_u32 {
                        now = now.max(start + frame * index);
                        if !reported && now >= report {
                            reported = true;
                            pacer.note_link_stats(index.max(1), 0, 6, now);
                        }
                        // Scrolled text varies around the average frame size.
                        let average = mbps as usize * 1_000_000 / 8 / 60;
                        let bytes = average * (80 + (index as usize * 37) % 41) / 100;
                        spread.push(simulate_frame(&mut pacer, bytes, kbps, false, &mut now));
                    }
                    assert_eq!(spread.len(), 60, "pause {part}");
                }
                spread.sort();
                results.push((spread[30], spread[57]));
            }
            println!(
                "simulated scroll after a pause at {mbps} Mbps: median/p95 send time {:?} -> {:?}",
                results[0], results[1]
            );
            assert!(results[1].0 + Duration::from_millis(saves_ms) <= results[0].0);
            assert!(results[1].1 <= results[0].1);
        }
    }

    #[test]
    fn short_tail_wait_rechecks_credit_after_a_competing_repair() {
        let now = Instant::now();
        let mut pacer = UdpPacer::new(now);
        pacer.start_frame(64_000, 32_000, false, now);
        pacer.tokens = 0.0;
        let floor = UdpPacer::MIN_SLEEP;
        assert_eq!(pacer.delay_for(1_100, now), floor);
        assert_eq!(
            pacer.delay_with_floor(1_100, now, floor, Some(12_000)),
            floor
        );
        // At 6 MB/s, the remaining 2,400 bytes need 400 us.
        let delay = pacer.delay_with_floor(1_100, now, floor, Some(2_400));
        assert!(delay.abs_diff(Duration::from_micros(400)) <= Duration::from_nanos(1));
        let wake = now + delay;
        assert!(pacer.delay_for(1_100, wake).is_zero());
        assert!(pacer.delay_for(1_100, wake).is_zero());
        let retry = pacer.delay_with_floor(1_100, wake, floor, Some(1_300));
        assert!(retry > Duration::ZERO && retry < floor);
        assert!(pacer.delay_for(1_100, wake + retry).is_zero());
        assert!(pacer.delay_for(200, wake + retry).is_zero());
        assert!(!pacer.delay_for(1, wake + retry).is_zero());
    }

    #[test]
    fn midburst_congestion_clamps_credit_for_video_fec_and_repairs() {
        let t0 = Instant::now();
        let now = t0 + Duration::from_millis(30);
        let mut pacer = UdpPacer::new(t0);
        let datagram = UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 17;
        pacer.start_frame(90_000, 20_000, true, t0);
        pacer.note_link_stats(60, 0, 10, t0);
        pacer.refill(now);
        assert_eq!(pacer.tokens, UdpPacer::FRAME_BURST_CAP);
        for _ in 0..5 {
            assert!(pacer.delay_for(datagram, now).is_zero());
        }
        pacer.note_link_stats(59, 1, 10, now);
        let remaining = pacer.tokens;
        assert!(remaining <= pacer.burst(now));
        assert!(remaining < UdpPacer::FRAME_BURST_CAP / 2.0);
        pacer.start_repair(3 * datagram, true, now, now).unwrap();
        // Interleave new video, FEC and repairs at the same instant. None of
        // these consumers gets a separate burst or restores discarded credit.
        for _ in 0..3 {
            assert!(pacer.delay_for(datagram, now).is_zero());
            assert!(pacer.delay_for(datagram, now).is_zero());
            assert!(pacer.delay_for(datagram, now).is_zero());
        }
        assert_eq!(pacer.tokens, remaining - (9 * datagram) as f64);
        assert!(!pacer.delay_for(datagram, now).is_zero());
        pacer.finish_frame(now);
        pacer.start_frame(90_000, 20_000, true, now);
        assert!(
            !pacer.delay_for(datagram, now).is_zero(),
            "a later keyframe cannot restore credit"
        );
    }

    #[test]
    fn variable_gaming_and_scrolling_frames_share_one_pacing_budget() {
        let t0 = Instant::now();
        let mut now = t0;
        let mut pacer = UdpPacer::new(now);
        let datagram = UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 17;
        let target_kbps = 20_000;
        let mut charged = 0usize;
        let mut next_feedback = t0 + Duration::from_secs(1);
        let mut state = 0x1234_5678u32;
        let mut congested_frames = 0;
        for frame in 0..720 {
            let scheduled = t0 + Duration::from_micros(frame * 16_667);
            now = now.max(scheduled);
            if now >= next_feedback {
                // A short loss episode in a long, active gaming/scrolling run.
                let lost = u32::from((180..240).contains(&frame));
                pacer.note_link_stats(60 - lost, lost, 10, now);
                next_feedback = now + Duration::from_secs(1);
            }
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let keyframe = frame % 180 == 0;
            // High motion alternates with small UI changes and text scrolling.
            // Scene cuts create 180 KiB keyframes. Sizes include datagram headers.
            let bytes = if keyframe {
                180 * 1024
            } else {
                match (frame / 60) % 3 {
                    0 => 30_000 + state as usize % 35_000,
                    1 => 2_000 + state as usize % 10_000,
                    _ => 18_000 + state as usize % 27_000,
                }
            };
            let video_parts = bytes.div_ceil(datagram);
            let fec_parts = if (180..480).contains(&frame) {
                video_parts.div_ceil(10)
            } else {
                0
            };
            let repair_parts = if (180..240).contains(&frame) { 3 } else { 0 };
            let wire_bytes = (video_parts + fec_parts) * datagram;
            if frame == 0 {
                pacer.start_initial_keyframe_frame(wire_bytes, target_kbps, now);
            } else {
                pacer.start_frame(wire_bytes, target_kbps, keyframe, now);
            }
            let started = now;
            if repair_parts > 0 {
                pacer
                    .start_repair(repair_parts * datagram, keyframe, now, now)
                    .unwrap();
            }
            // Video, parity and requested repairs all call the same pacer.
            for _ in 0..video_parts + fec_parts + repair_parts {
                loop {
                    let delay = pacer.delay_for(datagram, now);
                    if delay.is_zero() {
                        break;
                    }
                    now += delay;
                }
                charged += datagram;
            }
            pacer.set_repair_rate(0.0, now);
            pacer.finish_frame(now);
            assert!(now - started <= Duration::from_millis(100));
            if !keyframe && (240..360).contains(&frame) && bytes > 40_000 {
                congested_frames += 1;
                assert!(now > started, "congestion must retain packet spreading");
            }
            // The one shared ledger cannot create sustained extra bandwidth.
            assert!(
                charged as f64
                    <= UdpPacer::INITIAL_KEYFRAME_BURST_BYTES as f64
                        + (now - t0).as_secs_f64() * UdpPacer::target_rate(target_kbps)
                        + 1.0
            );
            assert!(pacer.tokens <= UdpPacer::FRAME_BURST_CAP);
        }
        assert!(congested_frames > 0);
    }

    #[test]
    fn repair_pacing_finishes_before_viewer_expiry() {
        let datagram = UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 9;
        // Match DCVideoReceiver's UDP expiry windows in DCVideo.swift.
        for (parts, keyframe, viewer_window) in [
            (20, false, Duration::from_millis(400)),
            (60, true, Duration::from_millis(1_200)),
        ] {
            let first_seen = Instant::now();
            let mut now = first_seen;
            let mut pacer = UdpPacer::new(now);
            let send_parts = |pacer: &mut UdpPacer, now: &mut Instant| {
                for _ in 0..parts {
                    loop {
                        let delay = pacer.delay_for(datagram, *now);
                        if delay.is_zero() {
                            break;
                        }
                        // Model coarse timer wakes without wall-clock sleeps.
                        *now += delay.max(Duration::from_millis(16));
                        assert!(*now - first_seen < viewer_window);
                    }
                }
            };
            // Repeat the live socket test's low-rate whole-frame losses.
            pacer.start_frame(parts * datagram, 250, keyframe, now);
            send_parts(&mut pacer, &mut now);
            pacer.finish_frame(now);
            // Allow 40ms to detect loss and send the NACK, then 20ms queued
            // at the host and 20ms for the repaired packets to return.
            let arrival = now + Duration::from_millis(40);
            now = arrival + Duration::from_millis(20);
            let deadline = pacer
                .start_repair(parts * datagram, keyframe, arrival, now)
                .unwrap();
            let return_transit = Duration::from_millis(20);
            assert!(deadline + return_transit - first_seen < viewer_window);
            send_parts(&mut pacer, &mut now);
            assert!(now < deadline, "every repair must fit the host budget");
            assert!(now + return_transit - first_seen < viewer_window);
            assert!(
                pacer
                    .start_repair(parts * datagram, keyframe, arrival, deadline)
                    .is_none(),
                "queued requests must expire at the original deadline"
            );
        }
    }

    #[tokio::test]
    async fn heartbeats_do_not_mark_video_startup() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sink = UdpVideoSink::new(socket, Arc::new(RwLock::new(None)), 42);
        let started = sink.video_started();
        for seq in 0_u32..3 {
            let mut heartbeat = seq.to_le_bytes().to_vec();
            heartbeat.push(8);
            assert!(
                !sink
                    .send_video(&Bytes::from(heartbeat), false)
                    .await
                    .unwrap()
            );
            assert!(!*started.borrow());
        }
        // This is the writer's encoded-frame notification. It must not depend
        // on a connected peer, because the handshake can still be pending.
        sink.note_encoded_video_frame();
        assert!(*started.borrow());
        assert!(!sink.is_connected());
    }

    #[tokio::test]
    async fn repairs_share_the_live_video_pacing_budget() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer = Arc::new(RwLock::new(Some(client.local_addr().unwrap())));
        let sink = UdpVideoSink::new(socket, peer, 42);
        let datagram = UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 5;
        let fragment = |sequence: u32| {
            let mut payload = vec![0; datagram - UDP_HEADER_LEN];
            payload[..4].copy_from_slice(&sequence.to_le_bytes());
            Bytes::from(payload)
        };
        // Requests for four cached fragments arrive while six new ones are
        // being sent. With a shared four-packet burst, the rest cost >=75ms.
        for part in 0..4_u16 {
            let mut payload = vec![0; UDP_VIDEO_CHUNK + 9];
            payload[4] = 2;
            payload[5..7].copy_from_slice(&part.to_le_bytes());
            payload[7..9].copy_from_slice(&4_u16.to_le_bytes());
            sink.repair
                .lock()
                .unwrap()
                .remember(&Bytes::from(payload), Instant::now());
        }
        sink.start_video_frame(6 * datagram, 500, true);
        let started = Instant::now();
        let request = [0, 0, 0, 0, 0, 0, 1, 0, 2, 0, 3, 0];
        tokio::join!(sink.resend_video(&request, started), async {
            for sequence in 1..=6 {
                assert!(sink.send_video(&fragment(sequence), false).await.unwrap());
            }
        });
        sink.finish_video_frame();
        assert_eq!(sink.take_repair_bytes(), (4 * (datagram + 4)) as u64);
        assert!(started.elapsed() >= Duration::from_millis(70));
    }

    #[tokio::test]
    async fn queued_retries_repair_parts_left_by_an_expired_or_partial_send() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer = Arc::new(RwLock::new(Some(client.local_addr().unwrap())));
        let sink = UdpVideoSink::new(socket, peer, 42);
        let sequence = 7_u32;
        let parts = 20_u16;
        let datagram = (UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 9) as u64;
        for part in 0..parts {
            let mut payload = vec![0; UDP_VIDEO_CHUNK + 9];
            payload[..4].copy_from_slice(&sequence.to_le_bytes());
            payload[4] = 2;
            payload[5..7].copy_from_slice(&part.to_le_bytes());
            payload[7..9].copy_from_slice(&parts.to_le_bytes());
            sink.repair
                .lock()
                .unwrap()
                .remember(&Bytes::from(payload), Instant::now());
        }

        let send = async {
            // The worker has just finished a long keyframe repair. The first
            // queued delta request is already stale. The next has 45ms left.
            let now = Instant::now();
            let request = sequence.to_le_bytes();
            sink.resend_video(&request, now - Duration::from_millis(230))
                .await;
            assert_eq!(sink.take_repair_bytes(), 0);
            sink.resend_video(&request, now - Duration::from_millis(155))
                .await;
            let partial = sink.take_repair_bytes() / datagram;
            assert!(
                (1..u64::from(parts)).contains(&partial),
                "partial repair sent {partial} parts"
            );

            // This request was queued before the partial send. It must still
            // send the remaining fragments and skip the ones just sent.
            sink.resend_video(&request, now).await;
            assert_eq!(
                sink.take_repair_bytes() / datagram,
                u64::from(parts) - partial
            );
        };
        let receive = async {
            let mut buf = vec![0; 2048];
            for part in 0..parts {
                let (size, _) = client.recv_from(&mut buf).await.unwrap();
                let (_, payload) = decode_packet(&buf[..size]).unwrap();
                assert_eq!(&payload[5..7], &part.to_le_bytes());
            }
        };
        let ((), received) =
            tokio::join!(send, tokio::time::timeout(Duration::from_secs(5), receive));
        received.expect("the queued retries must deliver every missing fragment");
    }

    #[test]
    fn early_repair_is_selective_and_preserves_the_next_retry() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut cache = VideoRepairCache::default();
        for part in 0..2 {
            cache.remember(&[7, 0, 0, 0, 2, part, 0, 2, 0, 42], start);
            cache.mark_repair_sent(7, u16::from(part), start);
        }
        let request = [7, 0, 0, 0, 0, 0];
        assert!(cache.requested(&request, at(11), at(15)).is_empty());
        assert!(cache.requested(&request, at(15), at(29)).is_empty());
        assert!(cache.requested(&request[..4], at(15), at(15)).is_empty());
        assert!(
            cache
                .requested(&[7, 0, 0, 0, 0, 0, 1, 0], at(15), at(15))
                .is_empty()
        );
        assert!(!cache.requested(&request, at(15), at(15)).is_empty());
        cache.mark_repair_sent(7, 0, at(16));
        assert!(
            cache
                .requested(&[7, 0, 0, 0, 1, 0], at(20), at(20))
                .is_empty()
        );
        assert!(cache.requested(&request, at(39), at(39)).is_empty());
        assert!(!cache.requested(&request, at(45), at(45)).is_empty());
        cache.mark_repair_sent(7, 0, at(45));
        assert!(cache.requested(&request, at(60), at(60)).is_empty());

        // Pacing can delay an accepted early repair. A queued retry
        // must still leave a gap after the actual send.
        let next = [8, 0, 0, 0, 0, 0];
        cache.remember(&[8, 0, 0, 0, 2, 0, 0, 2, 0, 42], start);
        cache.mark_repair_sent(8, 0, start);
        assert!(!cache.requested(&next, at(15), at(15)).is_empty());
        cache.mark_repair_sent(8, 0, at(35));
        assert!(cache.requested(&next, at(45), at(45)).is_empty());
        assert!(!cache.requested(&next, at(50), at(50)).is_empty());
    }

    #[test]
    fn video_repair_is_bounded_by_age_request_size_and_duplicate_parts() {
        let now = Instant::now();
        let mut cache = VideoRepairCache::default();
        let message = Bytes::from_static(&[7, 0, 0, 0, 2, 0, 0, 2, 0, 1]);
        cache.remember(&message, now);
        let batch = cache.requested(&[7, 0, 0, 0, 0, 0, 0, 0], now, now);
        let repaired: Vec<(u16, &[u8])> = batch.iter().collect();
        assert_eq!(repaired, vec![(0, message.as_ref())]);
        cache.mark_repair_sent(7, 0, now);
        let retry = now + Duration::from_millis(11);
        assert!(
            cache
                .requested(&[7, 0, 0, 0, 0, 0], retry, retry)
                .is_empty()
        );
        assert!(cache.requested(&[7, 0, 0, 0], now, now).is_empty());
        assert!(
            cache
                .requested(&[7, 0, 0, 0, 1], now, now + Duration::from_secs(1))
                .is_empty()
        );
        assert!(
            cache
                .requested(&[0; 4 + 257 * 2], now, now + Duration::from_secs(1))
                .is_empty()
        );
        assert!(
            cache
                .requested(&[7, 0, 0, 0], now, now + Duration::from_secs(2))
                .is_empty()
        );
    }

    #[test]
    fn video_repair_cache_handles_dense_sparse_and_out_of_order_parts() {
        let mut cache = VideoRepairCache::default();
        let now = Instant::now();
        let make_part = |seq: u32, part: u16, total: u16, tag: u8| {
            let mut bytes = vec![tag; 16];
            bytes[..4].copy_from_slice(&seq.to_le_bytes());
            bytes[4] = 2;
            bytes[5..7].copy_from_slice(&part.to_le_bytes());
            bytes[7..9].copy_from_slice(&total.to_le_bytes());
            Bytes::from(bytes)
        };

        // Dense sequential frame (O(1) append + O(1) direct index lookup).
        for part in 0..8_u16 {
            cache.remember(&make_part(10, part, 8, part as u8), now);
        }
        // Sparse out-of-order frame (binary-search fallback + duplicate overwrite).
        cache.remember(&make_part(11, 5, 8, 50), now);
        cache.remember(&make_part(11, 2, 8, 20), now);
        cache.remember(&make_part(11, 5, 8, 55), now);

        let mut req_dense = Vec::new();
        req_dense.extend_from_slice(&10_u32.to_le_bytes());
        req_dense.extend_from_slice(&3_u16.to_le_bytes());
        req_dense.extend_from_slice(&7_u16.to_le_bytes());
        let dense = cache.requested(&req_dense, now, now);
        let dense_tags: Vec<(u16, u8)> = dense.iter().map(|(p, b)| (p, b[15])).collect();
        assert_eq!(dense_tags, vec![(3, 3), (7, 7)]);

        let mut req_sparse = Vec::new();
        req_sparse.extend_from_slice(&11_u32.to_le_bytes());
        req_sparse.extend_from_slice(&2_u16.to_le_bytes());
        req_sparse.extend_from_slice(&5_u16.to_le_bytes());
        req_sparse.extend_from_slice(&4_u16.to_le_bytes());
        let sparse = cache.requested(&req_sparse, now, now);
        let sparse_tags: Vec<(u16, u8)> = sparse.iter().map(|(p, b)| (p, b[15])).collect();
        assert_eq!(sparse_tags, vec![(2, 20), (5, 55)]);

        cache.mark_repair_sent(11, 5, now);
        let after_mark = cache.requested(&req_sparse, now, now);
        let after_tags: Vec<(u16, u8)> = after_mark.iter().map(|(p, b)| (p, b[15])).collect();
        assert_eq!(after_tags, vec![(2, 20)]);
    }

    #[test]
    fn compact_cache_reuses_slabs_without_overwriting_live_repairs() {
        let mut cache = VideoRepairCache::default();
        let start = Instant::now();
        for seq in 0..800_u32 {
            let now = start + Duration::from_secs_f64(f64::from(seq) / 60.0);
            let mut packet = [0; UDP_VIDEO_CHUNK + 9];
            packet[..4].copy_from_slice(&seq.to_le_bytes());
            for part in 0..24_u16 {
                packet[5..7].copy_from_slice(&part.to_le_bytes());
                let len = if part == 23 {
                    10 + seq as usize
                } else {
                    packet.len()
                };
                cache.remember_part(seq, part, 24, &packet[..len], now);
            }
            if let Some(oldest) = seq.checked_sub(63) {
                let batch = cache.requested(&oldest.to_le_bytes(), now, now);
                assert_eq!(batch.entries.len(), 24);
                for (part, bytes) in batch.iter() {
                    assert_eq!(&bytes[..4], &oldest.to_le_bytes());
                    assert_eq!(&bytes[5..7], &part.to_le_bytes());
                    if part == 23 {
                        assert_eq!(bytes.len(), 10 + oldest as usize);
                    }
                }
                cache.recycle_requested(batch);
            }
        }
        let allocated = cache
            .slabs
            .iter()
            .filter(|s| s.storage.capacity() > 0)
            .count();
        assert!(allocated <= 3);
    }

    #[test]
    fn video_repair_cache_does_not_grow_with_stream_length() {
        let mut cache = VideoRepairCache::default();
        let now = Instant::now();
        for seq in 0..96_u32 {
            for part in 0..256_u16 {
                let mut bytes = vec![0; 9 + UDP_VIDEO_CHUNK];
                bytes[..4].copy_from_slice(&seq.to_le_bytes());
                bytes[4] = 2;
                bytes[5..7].copy_from_slice(&part.to_le_bytes());
                bytes[7..9].copy_from_slice(&256_u16.to_le_bytes());
                cache.remember(&Bytes::from(bytes), now);
                assert!(cache.bytes <= REPAIR_BYTE_LIMIT);
                assert!(cache.frames.len() <= REPAIR_FRAME_LIMIT);
            }
        }
        assert!(cache.requested(&[0, 0, 0, 0], now, now).is_empty());
        assert!(!cache.requested(&95_u32.to_le_bytes(), now, now).is_empty());
    }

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
            select_bind_ip(&ips, false).unwrap(),
            "100.102.202.1".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            select_bind_ip(&ips, true).unwrap(),
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn refuses_wildcard_bind_and_unsupported_codec() {
        assert!(select_bind_ip(&[], false).is_err());
        assert!(select_bind_ip(&["192.168.1.1".parse().unwrap()], false).is_err());
        #[cfg(feature = "udp")]
        {
            assert!(negotiate_codec(&[]).is_err());
            assert!(negotiate_codec(&["vp9".into()]).is_err());
        }
    }

    #[cfg(feature = "udp")]
    #[tokio::test]
    async fn udp_reports_cut_congested_video_and_probe_back_to_the_ceiling() {
        let session = UdpHostSession::start(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &["h264".into()],
            false,
            false,
            false,
            None,
            tokio::sync::mpsc::channel(8).0,
        )
        .await
        .unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), session.port());
        let token = u64::from_str_radix(&session.token_hex(), 16).unwrap();
        let mut feedback = session.link_feedback();
        let mut controller = crate::adaptive::RateController::new(50_000, 120);
        let initial = controller.decision().bitrate_kbps;
        let now = Instant::now();
        let mut lowest = initial;
        // Each report represents one second of active 60 fps content. Four
        // congested windows precede a clean, actively used link, so sender
        // egress supplies evidence for probes rather than idle speculation.
        for second in 0..65 {
            let (received, lost) = if second < 4 {
                (45_u32, 15_u32)
            } else {
                (60, 0)
            };
            let mut payload = Vec::new();
            payload.extend_from_slice(&received.to_le_bytes());
            payload.extend_from_slice(&lost.to_le_bytes());
            payload.extend_from_slice(&25_u16.to_le_bytes());
            client
                .send_to(
                    &encode_packet(PacketKind::LinkStats, 0, token, &payload),
                    address,
                )
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), feedback.changed())
                .await
                .unwrap()
                .unwrap();
            let mut sample = feedback.borrow_and_update().frames.unwrap();
            assert_eq!(sample.loss_evidence, 60);
            // Advance the modeled report time without adding a minute to the suite.
            let at = now + Duration::from_secs(second);
            sample.at = at;
            controller.update_sender(
                f64::from(controller.decision().bitrate_kbps) * 0.9,
                false,
                at,
            );
            controller.observe(sample);
            lowest = lowest.min(controller.decision().bitrate_kbps);
        }
        assert!(lowest < initial, "congestion must cut the rate");
        assert_eq!(
            controller.decision().bitrate_kbps,
            50_000,
            "clean active feedback must recover to the configured ceiling"
        );
        assert_eq!(controller.decision().fps, 120);
        session.close().await;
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

    #[cfg(feature = "udp")]
    #[tokio::test]
    async fn udp_host_session_completes_hello_and_ping_over_loopback() {
        let session = UdpHostSession::start(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &["hevc".into(), "h264".into()],
            false,
            false,
            false,
            None,
            tokio::sync::mpsc::channel(8).0,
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

        let mut feedback = session.link_feedback();
        let stats = [18, 0, 0, 0, 2, 0, 0, 0, 52, 0];
        client
            .send_to(
                &encode_packet(PacketKind::LinkStats, 0, token, &stats),
                host_addr,
            )
            .await
            .unwrap();
        let rtt = encode_packet(PacketKind::RttReport, 0, token, &53_u16.to_le_bytes());
        client.send_to(&rtt, host_addr).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while feedback.borrow().rtt.is_none() || feedback.borrow().frames.is_none() {
                feedback.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let [Some(stats), Some(rtt)] = feedback.borrow_and_update().reports_after(None) else {
            panic!("both frame and RTT feedback must survive until the reader catches up");
        };
        assert_eq!(stats.loss_evidence, 20);
        assert_eq!(stats.fraction_lost, 0.1);
        assert_eq!(rtt.rtt, Some(Duration::from_millis(53)));
        assert_eq!(rtt.loss_evidence, 0);

        session.close().await;
    }

    #[test]
    fn startup_receipts_reuse_only_delivered_bytes() {
        let now = Instant::now();
        let bytes = UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 9;
        let mut pacer = UdpPacer::new(now);
        pacer.start_initial_keyframe_frame(100 * bytes, 2_000, now);
        assert!(pacer.begin_startup_window(42, now));
        for _ in 0..20 {
            assert!(pacer.delay_for(bytes, now).is_zero());
        }
        assert!(!pacer.delay_for(bytes, now).is_zero());
        let window = pacer.startup_window.as_mut().unwrap();
        window.sent = 15;
        assert!(!window.confirm(41, 5));
        assert!(!window.confirm(42, 7));
        assert!(!window.confirm(42, 20));
        assert!(window.confirm(42, 5));
        assert!(!window.confirm(42, 5));
        for _ in 0..5 {
            assert!(pacer.delay_for(bytes, now).is_zero());
        }
        assert!(!pacer.delay_for(bytes, now).is_zero());

        // A late receipt must account for packets sent on the timer.
        let later = now + Duration::from_millis(12);
        let mut timed = 0;
        while pacer.delay_for(bytes, later).is_zero() {
            timed += 1;
        }
        assert!(timed > 0);
        assert!(pacer.startup_window.as_mut().unwrap().confirm(42, 15));
        for _ in timed..10 {
            assert!(pacer.delay_for(bytes, later).is_zero());
        }
        assert!(!pacer.delay_for(bytes, later).is_zero());
        pacer.note_link_stats(10, 1, 10, later);
        assert!(pacer.startup_window.is_none());
        pacer.finish_frame(later);
        pacer.start_frame(100 * bytes, 2_000, true, later);
        assert!(!pacer.begin_startup_window(43, later));
    }

    #[test]
    fn startup_remainder_survives_congestion_but_is_shared_and_never_refilled() {
        let t0 = Instant::now();
        let datagram = UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 17;
        let mut pacer = UdpPacer::new(t0);
        pacer.start_initial_keyframe_frame(40 * datagram, 250, t0);
        // Interleave video, parity and repairs during the opening keyframe.
        pacer.start_repair(3 * datagram, true, t0, t0).unwrap();
        for _ in 0..8 {
            assert!(pacer.delay_for(datagram, t0).is_zero());
        }
        let remainder = UdpPacer::INITIAL_KEYFRAME_BURST_BYTES as f64 - (8 * datagram) as f64;
        assert_eq!(pacer.startup_credit, remainder);
        pacer.note_link_stats(10, 1, 10, t0);
        assert_eq!(pacer.tokens, remainder);
        // A refill during congestion preserves only the unspent grant, even
        // after elapsed time. It does not refill the consumed startup bytes.
        let now = t0 + Duration::from_millis(1);
        pacer.refill(now);
        assert_eq!(pacer.tokens, remainder);
        let mut immediate = 8;
        while pacer.delay_for(datagram, now).is_zero() {
            immediate += 1;
        }
        assert_eq!(immediate, UdpPacer::INITIAL_KEYFRAME_BURST_BYTES / datagram);
        assert!(pacer.startup_credit < datagram as f64);
        pacer.finish_frame(now);
        assert_eq!(pacer.startup_credit, 0.0);
        pacer.start_frame(40 * datagram, 250, true, now);
        assert!(!pacer.delay_for(datagram, now).is_zero());
    }

    #[test]
    fn startup_grant_does_not_protect_adaptive_credit_from_loss_or_expiry() {
        let t0 = Instant::now();
        let datagram = UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 17;
        for expire in [false, true] {
            let mut pacer = UdpPacer::new(t0);
            // Live deltas can precede the first keyframe eligible for a grant.
            pacer.start_frame(90_000, 20_000, false, t0);
            pacer.note_link_stats(60, 0, 10, t0);
            let now = t0 + Duration::from_millis(30);
            pacer.start_initial_keyframe_frame(90_000, 20_000, now);
            assert_eq!(pacer.tokens, UdpPacer::FRAME_BURST_CAP);
            for _ in 0..4 {
                assert!(pacer.delay_for(datagram, now).is_zero());
            }
            let remainder = pacer.startup_credit;
            assert!(pacer.tokens > remainder);
            if expire {
                pacer.refill(t0 + UdpPacer::CLEAN_FEEDBACK_FRESHNESS);
            } else {
                pacer.note_link_stats(0, 0, 60, now);
            }
            assert_eq!(pacer.tokens, remainder);
            assert_eq!(
                pacer.startup_credit,
                UdpPacer::INITIAL_KEYFRAME_BURST_BYTES as f64 - (4 * datagram) as f64
            );
            pacer.reset_path(t0 + UdpPacer::CLEAN_FEEDBACK_FRESHNESS);
            assert_eq!(pacer.startup_credit, 0.0);
            assert!(pacer.tokens <= pacer.burst(t0 + UdpPacer::CLEAN_FEEDBACK_FRESHNESS));
        }
    }

    #[test]
    fn initial_keyframe_burst_is_bounded_and_one_shot() {
        let start = Instant::now();
        let datagram = UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 17;
        let mut pacer = UdpPacer::new(start);
        let initial_parts = 10;
        pacer.start_initial_keyframe_frame(initial_parts * datagram, 250, start);
        for _ in 0..initial_parts {
            assert!(pacer.delay_for(datagram, start).is_zero());
        }
        pacer.finish_frame(start);

        let restart = start + Duration::from_secs(1);
        pacer.start_frame(initial_parts * datagram, 250, true, restart);
        let mut ordinary_immediate = 0;
        for _ in 0..initial_parts {
            if !pacer.delay_for(datagram, restart).is_zero() {
                break;
            }
            ordinary_immediate += 1;
        }
        assert!(
            ordinary_immediate <= 4,
            "later keyframes keep the ordinary four-packet burst, got {ordinary_immediate}"
        );

        let mut bounded = UdpPacer::new(start);
        let parts = 40;
        bounded.start_initial_keyframe_frame(parts * datagram, 250, start);
        let mut initial_immediate = 0;
        for _ in 0..parts {
            if !bounded.delay_for(datagram, start).is_zero() {
                break;
            }
            initial_immediate += 1;
        }
        assert_eq!(
            initial_immediate,
            UdpPacer::INITIAL_KEYFRAME_BURST_BYTES / datagram,
            "only the bounded startup credit drains immediately"
        );
        assert!(initial_immediate < parts);
    }

    #[tokio::test]
    async fn initial_keyframe_burst_requires_connection_and_is_one_shot() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = Arc::new(RwLock::new(None));
        let sink = UdpVideoSink::new(socket, peer, 42);
        let datagram = UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 17;
        let bytes = 10 * datagram;

        sink.start_video_frame(bytes, 250, true);
        {
            let pacing = sink.pacing.lock().unwrap();
            assert!(
                pacing.tokens <= pacing.burst(Instant::now()),
                "disconnected media must not consume the startup credit"
            );
        }
        sink.finish_video_frame();

        sink.mark_connected();
        sink.start_video_frame(bytes, 250, true);
        {
            let pacing = sink.pacing.lock().unwrap();
            assert!(
                pacing.tokens > pacing.burst(Instant::now()),
                "the first connected keyframe receives startup credit"
            );
        }
        sink.finish_video_frame();
        sink.start_video_frame(bytes, 250, true);
        {
            let pacing = sink.pacing.lock().unwrap();
            assert!(
                pacing.tokens <= pacing.burst(Instant::now()),
                "later keyframes use ordinary pacing"
            );
        }
    }

    #[test]
    fn udp_pacer_spreads_a_large_recovery_frame_after_a_rate_cut() {
        let start = Instant::now();
        let mut pacer = UdpPacer::new(start);
        let datagram = UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 17;
        let bytes = 175 * datagram;
        pacer.start_frame(bytes, 250, true, start);

        let mut now = start;
        let mut queued = 0.0_f64;
        let mut peak_queue = 0.0_f64;
        // A 200 KiB recovery frame on a 2 Mbps link with 2ms timer ticks.
        for _ in 0..175 {
            loop {
                let delay = pacer.delay_for(datagram, now);
                if delay.is_zero() {
                    break;
                }
                let wait = Duration::from_millis(delay.as_nanos().div_ceil(2_000_000) as u64 * 2);
                queued = (queued - wait.as_secs_f64() * 250_000.0).max(0.0);
                now += wait;
            }
            queued += datagram as f64;
            peak_queue = peak_queue.max(queued);
        }
        assert!(
            (Duration::from_millis(550)..=UdpPacer::KEYFRAME_PACING_BUDGET)
                .contains(&(now - start))
        );
        assert!(
            peak_queue / 250_000.0 < 0.25,
            "peak queued bytes: {peak_queue}"
        );
    }

    #[test]
    fn udp_pacer_preserves_high_rate_throughput_with_coarse_timer_ticks() {
        let start = Instant::now();
        let mut pacer = UdpPacer::new(start);
        let datagram = UDP_VIDEO_CHUNK + UDP_HEADER_LEN + 17;
        let mut now = start;
        // Roughly 100 Mbps at 60 fps, with a much larger opening keyframe
        // and alternating light and heavy delta frames during motion.
        let mut wakes = [1, 2, 2, 3].into_iter().cycle();
        for frame in 0..60 {
            let due = start + Duration::from_secs_f64(f64::from(frame) / 60.0);
            let packets = if frame == 0 {
                600
            } else {
                [210, 135, 195, 160][frame as usize % 4]
            };
            now = now.max(due);
            pacer.start_frame(packets * datagram, 100_000, frame == 0, now);
            for _ in 0..packets {
                loop {
                    let delay = pacer.delay_for(datagram, now);
                    if delay.is_zero() {
                        break;
                    }
                    now += delay.max(Duration::from_millis(wakes.next().unwrap()));
                }
            }
            pacer.finish_frame(now);
            let budget = if frame < 8 { 45 } else { 20 };
            assert!(
                now - due < Duration::from_millis(budget),
                "frame {frame}: {:?}",
                now - due
            );
        }
    }

    #[tokio::test]
    async fn bind_udp_socket_enlarges_kernel_buffers() {
        let socket = bind_udp_socket(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await
            .expect("tuned UDP socket should bind");
        let sock_ref = socket2::SockRef::from(&socket);
        let send_size = sock_ref.send_buffer_size().unwrap();
        let recv_size = sock_ref.recv_buffer_size().unwrap();
        assert!(
            send_size >= 64 * 1024,
            "expected enlarged UDP send buffer, got {send_size}"
        );
        assert!(
            recv_size >= 64 * 1024,
            "expected enlarged UDP recv buffer, got {recv_size}"
        );
    }

    #[tokio::test]
    async fn udp_sink_sequences_transient_gamepad_feedback_by_lane() {
        let host = Arc::new(
            bind_udp_socket(IpAddr::V4(Ipv4Addr::LOCALHOST))
                .await
                .unwrap(),
        );
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = Arc::new(RwLock::new(Some(client.local_addr().unwrap())));
        let token = 0xfeed_face_cafe_beef_u64;
        let sink = UdpVideoSink::new(host, peer_addr, token);
        let rumble = FeedbackMessage::Rumble {
            slot: 2,
            low_frequency: 10_000,
            high_frequency: 20_000,
            duration_ms: 250,
        };
        let stop = FeedbackMessage::Rumble {
            slot: 2,
            low_frequency: 0,
            high_frequency: 0,
            duration_ms: 0,
        };
        let trigger = FeedbackMessage::TriggerRumble {
            slot: 2,
            left: 4_660,
            right: 22_136,
        };

        assert!(!sink.send_gamepad_feedback(&rumble).await.unwrap());
        sink.mark_connected();
        assert!(
            !sink
                .send_gamepad_feedback(&FeedbackMessage::Led {
                    slot: 2,
                    red: 255,
                    green: 128,
                    blue: 0,
                })
                .await
                .unwrap()
        );
        assert!(
            !sink
                .send_gamepad_feedback(&FeedbackMessage::SensorRate {
                    slot: 2,
                    sensor: crate::gamepad_wire::SensorKind::Gyro,
                    rate_hz: 100,
                })
                .await
                .unwrap()
        );
        assert!(sink.send_gamepad_feedback(&rumble).await.unwrap());
        assert!(sink.send_gamepad_feedback(&stop).await.unwrap());
        assert!(sink.send_gamepad_feedback(&trigger).await.unwrap());

        let mut buf = [0_u8; 64];
        for (sequence, message) in [(1, &rumble), (2, &stop), (1, &trigger)] {
            let (n, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
                .await
                .expect("UDP gamepad feedback should arrive")
                .unwrap();
            let (hdr, body) = decode_packet(&buf[..n]).unwrap();
            assert_eq!(hdr.kind, PacketKind::GamepadFeedback);
            assert_eq!(hdr.token, token);
            assert_eq!(
                u32::from_le_bytes(
                    body[..UDP_GAMEPAD_FEEDBACK_SEQUENCE_LEN]
                        .try_into()
                        .unwrap()
                ),
                sequence
            );
            assert_eq!(
                &body[UDP_GAMEPAD_FEEDBACK_SEQUENCE_LEN..],
                encode_feedback(message).unwrap().as_slice()
            );
        }
    }

    #[cfg(feature = "udp")]
    #[tokio::test]
    async fn udp_hello_ack_echoes_only_supported_and_offered_capabilities() {
        for (offered, expected) in [
            (0, 0),
            (UDP_CAP_VIDEO_PROGRESS, UDP_CAP_VIDEO_PROGRESS),
            (
                UDP_CAP_CONNECTED_KEYFRAME | UDP_CAP_VIDEO_FEC,
                UDP_CAP_CONNECTED_KEYFRAME | UDP_CAP_VIDEO_FEC,
            ),
        ] {
            let session = UdpHostSession::start(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                &["h264".into()],
                false,
                false,
                false,
                None,
                tokio::sync::mpsc::channel(8).0,
            )
            .await
            .unwrap();
            let host = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), session.port());
            let token = u64::from_str_radix(&session.token_hex(), 16).unwrap();
            let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            client
                .send_to(
                    &encode_packet(PacketKind::Hello, offered | 0x80, token, &[]),
                    host,
                )
                .await
                .unwrap();
            let mut buf = [0_u8; 64];
            let (n, _) = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buf))
                .await
                .expect("hello ack")
                .unwrap();
            let (header, _) = decode_packet(&buf[..n]).unwrap();
            assert_eq!(header.kind, PacketKind::HelloAck);
            assert_eq!(header.flags, expected);
        }
    }

    #[cfg(feature = "media")]
    #[tokio::test]
    async fn initial_hello_legacy_keyframe_depends_on_connected_keyframe_capability() {
        for (offered, expect_request) in [(0, true), (UDP_CAP_CONNECTED_KEYFRAME, false)] {
            let session = UdpHostSession::start(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                &["h264".into()],
                false,
                false,
                false,
                None,
                tokio::sync::mpsc::channel(8).0,
            )
            .await
            .unwrap();
            let mut requests = session.keyframe_requests();
            let initial = *requests.borrow_and_update();
            let host = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), session.port());
            let token = u64::from_str_radix(&session.token_hex(), 16).unwrap();
            let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            client
                .send_to(&encode_packet(PacketKind::Hello, offered, token, &[]), host)
                .await
                .unwrap();
            let mut buf = [0_u8; 64];
            let _ = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buf))
                .await
                .expect("hello ack")
                .unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(
                *requests.borrow_and_update() > initial,
                expect_request,
                "offered={offered}"
            );
        }
    }

    #[cfg(feature = "udp")]
    #[tokio::test]
    async fn udp_roam_migrates_peer_endpoint_with_same_token_and_rejects_wrong_token() {
        let session = UdpHostSession::start(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &["h264".into()],
            false,
            false,
            false,
            None,
            tokio::sync::mpsc::channel(8).0,
        )
        .await
        .unwrap();
        let host = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), session.port());
        let token_hex = session.token_hex();
        assert!(session.matches_token(&token_hex));
        assert!(!session.matches_token("0000000000000000"));
        assert!(!session.matches_token("short"));
        let token = u64::from_str_radix(&token_hex, 16).unwrap();

        #[cfg(feature = "media")]
        let mut kf_rx = session.keyframe_requests();

        let client_wifi = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_cell = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let intruder = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        // Initial HELLO on Wi-Fi socket.
        client_wifi
            .send_to(&encode_packet(PacketKind::Hello, 0, token, &[]), host)
            .await
            .unwrap();
        let mut buf = [0_u8; 2048];
        let (n, _) = tokio::time::timeout(Duration::from_secs(1), client_wifi.recv_from(&mut buf))
            .await
            .expect("initial HELLO_ACK")
            .unwrap();
        assert_eq!(
            decode_packet(&buf[..n]).unwrap().0.kind,
            PacketKind::HelloAck
        );
        assert_eq!(session.roam_count(), 0);
        #[cfg(feature = "media")]
        assert_eq!(
            session
                .video_stream()
                .roam_keyframe_requests
                .load(Ordering::Acquire),
            0
        );
        #[cfg(feature = "media")]
        let kf_before_roam = *kf_rx.borrow_and_update();

        {
            let now = Instant::now();
            let mut pacing = session.test_sink.pacing.lock().unwrap();
            pacing.start_frame(48_000, 20_000, false, now);
            pacing.note_link_stats(60, 0, 10, now);
            assert!(pacing.clean_until.is_some());
        }

        // Intruder with wrong token must not hijack peer_addr or increment roam_count.
        intruder
            .send_to(&encode_packet(PacketKind::Hello, 0, token ^ 1, &[]), host)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(session.roam_count(), 0);

        assert!(
            session
                .test_sink
                .pacing
                .lock()
                .unwrap()
                .clean_until
                .is_some()
        );

        // Seamless roam to cellular socket with same authenticated token.
        let roam_started = Instant::now();
        client_cell
            .send_to(&encode_packet(PacketKind::Hello, 0, token, &[]), host)
            .await
            .unwrap();
        let (n, _) = tokio::time::timeout(Duration::from_secs(1), client_cell.recv_from(&mut buf))
            .await
            .expect("roam HELLO_ACK")
            .unwrap();
        assert_eq!(
            decode_packet(&buf[..n]).unwrap().0.kind,
            PacketKind::HelloAck
        );
        assert!(roam_started.elapsed() < Duration::from_millis(200));
        assert_eq!(session.roam_count(), 1);
        {
            let pacing = session.test_sink.pacing.lock().unwrap();
            assert!(pacing.clean_until.is_none());
            assert!(pacing.rtt_floor_ms.is_none());
            assert!(pacing.tokens <= pacing.burst(Instant::now()));
        }
        #[cfg(feature = "media")]
        assert_eq!(
            session
                .video_stream()
                .roam_keyframe_requests
                .load(Ordering::Acquire),
            1
        );
        #[cfg(feature = "media")]
        assert!(
            *kf_rx.borrow_and_update() > kf_before_roam,
            "roam must request an immediate keyframe"
        );

        // Subsequent video packets must route to the migrated cellular socket.
        let frame = Bytes::from_static(&[1, 0, 0, 0, 1, 0xaa, 0xbb]);
        assert!(session.test_sink.send_video(&frame, true).await.unwrap());
        let (n, _) = tokio::time::timeout(Duration::from_secs(1), client_cell.recv_from(&mut buf))
            .await
            .expect("video routed to roamed socket")
            .unwrap();
        assert_eq!(decode_packet(&buf[..n]).unwrap().1, &frame[..]);

        session.close().await;
    }

    pub(super) fn fec_recover_chunks(
        parts: usize,
        parity_count: usize,
        received_data: &[Option<Vec<u8>>],
        received_parity: &[(usize, Vec<u8>)],
    ) -> Option<Vec<Vec<u8>>> {
        let missing: Vec<usize> = (0..parts).filter(|&i| received_data[i].is_none()).collect();
        if missing.is_empty() {
            return Some(received_data.iter().map(|c| c.clone().unwrap()).collect());
        }
        let r = missing.len();
        if received_parity.len() < r {
            return None;
        }
        let shard_len = received_parity[0].1.len();
        let mut matrix = vec![vec![0_u8; r]; r];
        let mut rhs = vec![vec![0_u8; shard_len]; r];
        let mut data_buf = vec![0_u8; shard_len];
        for (row, (parity_idx, parity_bytes)) in received_parity.iter().take(r).enumerate() {
            rhs[row].copy_from_slice(parity_bytes);
            for (c, maybe_chunk) in received_data.iter().enumerate() {
                let Some(chunk) = maybe_chunk else { continue };
                let coef = cauchy_coef(*parity_idx, c, parity_count);
                if coef == 0 {
                    continue;
                }
                data_buf[0..2].copy_from_slice(&(chunk.len() as u16).to_le_bytes());
                data_buf[2..2 + chunk.len()].copy_from_slice(chunk);
                data_buf[2 + chunk.len()..shard_len].fill(0);
                for (d, s) in rhs[row].iter_mut().zip(&data_buf) {
                    *d ^= gf256_mul(coef, *s);
                }
            }
            for (col, &missing_idx) in missing.iter().enumerate() {
                matrix[row][col] = cauchy_coef(*parity_idx, missing_idx, parity_count);
            }
        }
        // Gauss-Jordan elimination over GF(2^8).
        for col in 0..r {
            let pivot_row = (col..r).find(|&row| matrix[row][col] != 0)?;
            if pivot_row != col {
                matrix.swap(pivot_row, col);
                rhs.swap(pivot_row, col);
            }
            let inv_pivot = gf256_inv(matrix[col][col]);
            if inv_pivot != 1 {
                for v in &mut matrix[col][col..r] {
                    *v = gf256_mul(*v, inv_pivot);
                }
                for b in &mut rhs[col] {
                    *b = gf256_mul(*b, inv_pivot);
                }
            }
            for row in 0..r {
                if row == col {
                    continue;
                }
                let factor = matrix[row][col];
                if factor == 0 {
                    continue;
                }
                let (src_mat, dst_mat) = if row < col {
                    let (a, b) = matrix.split_at_mut(col);
                    (&b[0], &mut a[row])
                } else {
                    let (a, b) = matrix.split_at_mut(row);
                    (&a[col], &mut b[0])
                };
                for (d, &s) in dst_mat[col..r].iter_mut().zip(&src_mat[col..r]) {
                    *d ^= gf256_mul(factor, s);
                }
                let (src_row, dst_row) = if row < col {
                    let (a, b) = rhs.split_at_mut(col);
                    (&b[0], &mut a[row])
                } else {
                    let (a, b) = rhs.split_at_mut(row);
                    (&a[col], &mut b[0])
                };
                for (d, &s) in dst_row.iter_mut().zip(src_row.iter()) {
                    *d ^= gf256_mul(factor, s);
                }
            }
        }
        let mut out: Vec<Option<Vec<u8>>> = received_data.to_vec();
        for (i, &missing_idx) in missing.iter().enumerate() {
            let len = u16::from_le_bytes([rhs[i][0], rhs[i][1]]) as usize;
            if 2 + len > shard_len {
                return None;
            }
            out[missing_idx] = Some(rhs[i][2..2 + len].to_vec());
        }
        Some(out.into_iter().map(Option::unwrap).collect())
    }

    type FusedGf256Kernel =
        unsafe fn(&mut [u8], &mut [u8], &mut [u8], &mut [u8], &[u8], [&Gf256NibbleTables; 4]);

    fn check_fused_gf256_backend(name: &str, kernel: FusedGf256Kernel) {
        let tables = gf256_nibble_tables();
        for len in [
            0_usize, 1, 7, 15, 16, 17, 31, 32, 33, 63, 64, 65, 1159, 1160,
        ] {
            let source: Vec<u8> = (0..len + 2)
                .map(|i| (i.wrapping_mul(131) ^ (i >> 3) ^ 0x5a) as u8)
                .collect();
            let src = &source[1..len + 1];
            for coefs in [[0, 1, 2, 255], [17, 128, 63, 7], [255, 17, 1, 0]] {
                // Offset slices test unaligned access. Prefix and suffix bytes
                // remain in the comparison to detect writes past either end.
                let mut actual: [Vec<u8>; 4] = std::array::from_fn(|row| {
                    (0..len + 2)
                        .map(|i| (i.wrapping_mul(73) ^ row.wrapping_mul(41) ^ 0xa5) as u8)
                        .collect()
                });
                let mut expected = actual.clone();
                for (row, &coef) in expected.iter_mut().zip(&coefs) {
                    for (dst, &byte) in row[1..len + 1].iter_mut().zip(src) {
                        *dst ^= gf256_mul(coef, byte);
                    }
                }
                let [d0, d1, d2, d3] = &mut actual;
                // The caller gates this exact backend on its CPU feature.
                unsafe {
                    kernel(
                        &mut d0[1..len + 1],
                        &mut d1[1..len + 1],
                        &mut d2[1..len + 1],
                        &mut d3[1..len + 1],
                        src,
                        coefs.map(|coef| &tables[usize::from(coef)]),
                    );
                }
                assert_eq!(actual, expected, "{name} len={len} coefs={coefs:?}");
            }
        }
        eprintln!("FEC fused backend={name} executed=true lengths=14 coefficient_sets=3");
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn gf256_fused_ssse3_matches_reference() {
        if std::arch::is_x86_feature_detected!("ssse3") {
            check_fused_gf256_backend("ssse3", gf256_xor_mul_4_ssse3);
        } else {
            eprintln!("FEC fused backend=ssse3 executed=false reason=unsupported");
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn gf256_fused_avx2_matches_reference() {
        if std::arch::is_x86_feature_detected!("avx2") {
            check_fused_gf256_backend("avx2", gf256_xor_mul_4_avx2);
        } else {
            eprintln!("FEC fused backend=avx2 executed=false reason=unsupported");
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn gf256_fused_neon_matches_reference() {
        check_fused_gf256_backend("neon", gf256_xor_mul_4_neon);
    }

    #[test]
    fn gf256_static_tables_and_simd_kernels_match_scalar_reference() {
        let tables = gf256_nibble_tables();
        for coef in 0..=u8::MAX {
            let table = &tables[usize::from(coef)];
            for byte in 0..=u8::MAX {
                assert_eq!(
                    gf256_mul_via_table(table, byte),
                    gf256_mul(coef, byte),
                    "nibble table mismatch for coef={coef} byte={byte}"
                );
            }
        }

        let lengths = [
            0_usize, 1, 7, 15, 16, 17, 31, 32, 33, 63, 64, 65, 1159, 1160,
        ];
        for &len in &lengths {
            let src: Vec<u8> = (0..len)
                .map(|i| ((i.wrapping_mul(131) ^ (i >> 3) ^ 0x5a) & 0xff) as u8)
                .collect();
            let base: Vec<u8> = (0..len)
                .map(|i| ((i.wrapping_mul(73) ^ 0xa5) & 0xff) as u8)
                .collect();

            for coef in [0_u8, 1, 2, 17, 128, 255] {
                let mut expected = base.clone();
                gf256_xor_mul_scalar(&mut expected, &src, &tables[usize::from(coef)]);

                let mut dispatched = base.clone();
                gf256_xor_mul(&mut dispatched, &src, coef);
                assert_eq!(
                    dispatched, expected,
                    "dispatch mismatch len={len} coef={coef}"
                );

                #[cfg(target_arch = "x86_64")]
                {
                    if std::arch::is_x86_feature_detected!("ssse3") {
                        let mut got = base.clone();
                        unsafe { gf256_xor_mul_ssse3(&mut got, &src, &tables[usize::from(coef)]) };
                        assert_eq!(got, expected, "ssse3 mismatch len={len} coef={coef}");
                    }
                    if std::arch::is_x86_feature_detected!("avx2") {
                        let mut got = base.clone();
                        unsafe { gf256_xor_mul_avx2(&mut got, &src, &tables[usize::from(coef)]) };
                        assert_eq!(got, expected, "avx2 mismatch len={len} coef={coef}");
                    }
                }
            }

            // Verify 4-row fused SIMD kernels and full parity accumulation for every parity_count.
            for parity_count in 1..=VIDEO_FEC_MAX_PARITY_SHARDS {
                let mut coefs = [0_u8; VIDEO_FEC_MAX_PARITY_SHARDS];
                for (p, slot) in coefs.iter_mut().enumerate().take(parity_count) {
                    *slot = cauchy_coef(p, len % 239, parity_count);
                }
                let len_bytes = (len as u16).to_le_bytes();
                let mut expected_storage = vec![0x3c_u8; parity_count * VIDEO_FEC_PACKET_STRIDE];
                let mut actual_storage = expected_storage.clone();

                for (p, &coef) in coefs.iter().enumerate().take(parity_count) {
                    let row = &mut expected_storage[p * VIDEO_FEC_PACKET_STRIDE
                        + VIDEO_FEC_HEADER_LEN
                        ..p * VIDEO_FEC_PACKET_STRIDE + VIDEO_FEC_PACKET_STRIDE];
                    row[0] ^= gf256_mul(coef, len_bytes[0]);
                    row[1] ^= gf256_mul(coef, len_bytes[1]);
                    gf256_xor_mul_scalar(&mut row[2..2 + len], &src, &tables[usize::from(coef)]);
                }

                accumulate_fec_parity_rows(
                    &mut actual_storage,
                    parity_count,
                    &coefs[..parity_count],
                    len_bytes,
                    &src,
                    tables,
                );
                assert_eq!(
                    actual_storage, expected_storage,
                    "accumulate_fec_parity_rows mismatch len={len} parity_count={parity_count}"
                );
            }
        }
    }

    #[test]
    fn video_fec_recovers_arbitrary_multi_packet_losses_with_variable_tail() {
        let mut acc = VideoFecAccumulator::default();
        let parts = 24_u16;
        let parity_count = 4_usize;
        let chunks: Vec<Vec<u8>> = (0..parts)
            .map(|p| {
                let len = if p == parts - 1 { 317 } else { UDP_VIDEO_CHUNK };
                (0..len)
                    .map(|i| ((usize::from(p) * 37 + i * 13) & 0xff) as u8)
                    .collect()
            })
            .collect();
        let mut parity_packets = None;
        for (p, chunk) in chunks.iter().enumerate() {
            let res = acc.push_and_maybe_encode(42, true, p as u16, parts, chunk, parity_count);
            if p + 1 < usize::from(parts) {
                assert!(res.is_none());
            } else {
                parity_packets = res;
            }
        }
        let parity_packets = parity_packets.expect("last fragment should emit parity shards");
        assert_eq!(parity_packets.len(), parity_count);
        for (idx, pkt) in parity_packets.iter().enumerate() {
            assert_eq!(u32::from_le_bytes(pkt[0..4].try_into().unwrap()), 42);
            assert_eq!(pkt[4], VIDEO_FEC_FLAG | 1);
            assert_eq!(
                u16::from_le_bytes(pkt[5..7].try_into().unwrap()),
                idx as u16
            );
            assert_eq!(u16::from_le_bytes(pkt[7..9].try_into().unwrap()), parts);
            assert_eq!(pkt[9], parity_count as u8);
            assert!(
                UDP_HEADER_LEN + pkt.len() <= 1280,
                "FEC datagram {} must fit inside 1280B WireGuard MTU",
                UDP_HEADER_LEN + pkt.len()
            );
        }

        // Drop 4 fragments including the short tail fragment and recover bit-for-bit.
        let dropped = [0_usize, 7, 15, 23];
        let received_data: Vec<Option<Vec<u8>>> = chunks
            .iter()
            .enumerate()
            .map(|(i, c)| (!dropped.contains(&i)).then(|| c.clone()))
            .collect();
        let received_parity: Vec<(usize, Vec<u8>)> = parity_packets
            .iter()
            .enumerate()
            .map(|(i, p)| (i, p[VIDEO_FEC_HEADER_LEN..].to_vec()))
            .collect();
        let recovered = fec_recover_chunks(
            usize::from(parts),
            parity_count,
            &received_data,
            &received_parity,
        )
        .expect("GF(2^8) Cauchy RS should recover any 4 dropped shards");
        assert_eq!(recovered, chunks);
    }

    #[test]
    fn video_fec_keeps_initial_parity_count_when_feedback_changes_mid_frame() {
        let chunks: Vec<Vec<u8>> = (0..60_usize)
            .map(|part| {
                let len = if part == 59 { 317 } else { UDP_VIDEO_CHUNK };
                (0..len).map(|i| (part * 37 + i * 13) as u8).collect()
            })
            .collect();
        let mut acc = VideoFecAccumulator::default();
        for updated_count in [9, 0] {
            let mut parity = None;
            for (part, chunk) in chunks.iter().enumerate() {
                let count = if part <= 29 { 6 } else { updated_count };
                let batch = acc.push_and_maybe_encode(42, false, part as u16, 60, chunk, count);
                if part < 59 {
                    assert!(batch.is_none());
                } else {
                    parity = batch;
                }
            }
            let parity = parity.expect("feedback changes must not discard earlier fragments");
            assert_eq!(parity.len(), 6);
            let expected = encode_test_parity(42, false, &chunks, 6);
            assert!(parity.iter().eq(expected.iter().map(Vec::as_slice)));
            let dropped = [0, 7, 28, 29, 30, 59];
            let received_data: Vec<_> = chunks
                .iter()
                .enumerate()
                .map(|(part, chunk)| (!dropped.contains(&part)).then(|| chunk.clone()))
                .collect();
            let received_parity: Vec<_> = parity
                .iter()
                .enumerate()
                .map(|(part, packet)| (part, packet[VIDEO_FEC_HEADER_LEN..].to_vec()))
                .collect();
            assert_eq!(
                fec_recover_chunks(60, 6, &received_data, &received_parity).unwrap(),
                chunks
            );
            acc.recycle_parity_storage(parity.into_storage());

            // The next sequence adopts the updated policy, including disabling FEC.
            let mut next = None;
            for (part, chunk) in chunks.iter().enumerate() {
                next = acc.push_and_maybe_encode(43, false, part as u16, 60, chunk, updated_count);
            }
            assert_eq!(
                next.as_ref().map_or(0, VideoFecParityBatch::len),
                updated_count
            );
        }
        // Enabling FEC mid-frame also waits until the next sequence.
        for (part, chunk) in chunks.iter().enumerate() {
            let count = if part <= 29 { 0 } else { 9 };
            assert!(
                acc.push_and_maybe_encode(44, false, part as u16, 60, chunk, count)
                    .is_none()
            );
        }
        let mut next = None;
        for (part, chunk) in chunks.iter().enumerate() {
            next = acc.push_and_maybe_encode(45, false, part as u16, 60, chunk, 9);
        }
        assert_eq!(next.unwrap().len(), 9);
    }

    fn encode_test_parity(
        seq: u32,
        is_keyframe: bool,
        chunks: &[Vec<u8>],
        parity_count: usize,
    ) -> Vec<Vec<u8>> {
        let mut acc = VideoFecAccumulator::default();
        let mut batch = None;
        for (part, chunk) in chunks.iter().enumerate() {
            batch = acc.push_and_maybe_encode(
                seq,
                is_keyframe,
                part as u16,
                chunks.len() as u16,
                chunk,
                parity_count,
            );
        }
        batch
            .expect("complete frame must emit parity")
            .iter()
            .map(<[u8]>::to_vec)
            .collect()
    }

    fn assert_bit_exact_fec_recovery(
        seq: u32,
        chunks: &[Vec<u8>],
        parity_count: usize,
        dropped: &[usize],
    ) {
        let parity_packets = encode_test_parity(seq, true, chunks, parity_count);
        assert_eq!(parity_packets.len(), parity_count);
        for (idx, packet) in parity_packets.iter().enumerate() {
            assert_eq!(u32::from_le_bytes(packet[0..4].try_into().unwrap()), seq);
            assert_eq!(packet[4], VIDEO_FEC_FLAG | 1);
            assert_eq!(
                u16::from_le_bytes(packet[5..7].try_into().unwrap()),
                idx as u16
            );
            assert_eq!(
                u16::from_le_bytes(packet[7..9].try_into().unwrap()),
                chunks.len() as u16
            );
            assert_eq!(packet[9], parity_count as u8);
        }
        let received_data: Vec<Option<Vec<u8>>> = chunks
            .iter()
            .enumerate()
            .map(|(index, chunk)| (!dropped.contains(&index)).then(|| chunk.clone()))
            .collect();
        let received_parity: Vec<(usize, Vec<u8>)> = parity_packets
            .iter()
            .enumerate()
            .map(|(index, packet)| (index, packet[VIDEO_FEC_HEADER_LEN..].to_vec()))
            .collect();
        let recovered =
            fec_recover_chunks(chunks.len(), parity_count, &received_data, &received_parity)
                .expect("enough Cauchy parity shards must recover the burst");
        assert_eq!(
            recovered, chunks,
            "recovered payload must be bit-for-bit exact"
        );
    }

    fn test_hex(bytes: &str) -> Vec<u8> {
        assert!(bytes.len().is_multiple_of(2));
        (0..bytes.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&bytes[index..index + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn video_fec_matches_ios_wire_golden_vectors() {
        let chunks = vec![
            (0_u8..16).collect::<Vec<u8>>(),
            (0_u8..16).map(|i| 255 - i).collect(),
            vec![0xaa, 0x55, 0x00, 0xff, 0x42],
        ];
        let parity = encode_test_parity(0x1234_5678, true, &chunks, 2);
        let expected = vec![
            test_hex("78563412110000030002b500f17da12d3eda542ea2d8562c572da3d9"),
            test_hex("78563412110100030002f200d39a054ce57ef08a067cf288f389077d"),
        ];
        assert_eq!(parity, expected);
    }

    #[test]
    fn video_fec_bit_exact_for_every_shard_count_variable_tails_and_sequence_wrap() {
        for parts in 2..=VIDEO_FEC_MAX_DATA_SHARDS {
            let parity_count = (parts % 7 + 1)
                .min(VIDEO_FEC_MAX_PARITY_SHARDS)
                .min(255 - parts);
            let full_len = if parts % 17 == 0 { UDP_VIDEO_CHUNK } else { 64 };
            let tail_len = 1 + (parts * 37) % UDP_VIDEO_CHUNK;
            let chunks: Vec<Vec<u8>> = (0..parts)
                .map(|part| {
                    let len = if part + 1 == parts {
                        tail_len
                    } else {
                        full_len
                    };
                    (0..len)
                        .map(|i| (i.wrapping_mul(29) ^ part.wrapping_mul(11) ^ parts) as u8)
                        .collect()
                })
                .collect();
            let seq = u32::MAX - parts as u32;
            let burst_len = parity_count.min(parts);
            let dropped: Vec<usize> = (0..burst_len)
                .map(|offset| (parts / 3 + offset) % parts)
                .collect();
            assert_bit_exact_fec_recovery(seq, &chunks, parity_count, &dropped);
        }
        for seq in [0, 1, u32::MAX - 1, u32::MAX] {
            let chunks: Vec<Vec<u8>> = (0..17)
                .map(|part| vec![part as u8; if part == 16 { 191 } else { UDP_VIDEO_CHUNK }])
                .collect();
            assert_bit_exact_fec_recovery(seq, &chunks, 4, &[3, 4, 5, 16]);
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(48))]
        #[test]
        fn video_fec_recovers_bursts_with_variable_tails_proptest(
            parts in 2..=80_usize,
            parity_count in 1..=8_usize,
            tail_len in 1..=UDP_VIDEO_CHUNK,
            loss_seed in proptest::prelude::any::<usize>(),
            seq in proptest::prelude::any::<u32>(),
        ) {
            let chunks: Vec<Vec<u8>> = (0..parts)
                .map(|part| {
                    let len = if part + 1 == parts { tail_len } else { UDP_VIDEO_CHUNK };
                    (0..len)
                        .map(|i| (i as u8) ^ (part as u8).wrapping_mul(19) ^ (seq as u8))
                        .collect()
                })
                .collect();
            let burst_len = 1 + loss_seed % parity_count;
            let burst_start = (loss_seed / parity_count) % parts;
            let mut dropped: Vec<usize> = (0..burst_len)
                .map(|offset| (burst_start + offset) % parts)
                .collect();
            dropped.sort_unstable();
            dropped.dedup();
            assert_bit_exact_fec_recovery(seq, &chunks, parity_count, &dropped);
        }
    }

    #[test]
    fn video_fec_policy_zero_overhead_on_clean_lan_and_adapts_to_loss() {
        let mut policy = VideoFecPolicy::default();
        let t0 = Instant::now();
        // Clean LAN: keyframes get ~15% parity (min 2), deltas get 0.
        assert_eq!(policy.parity_count(20, true, false, t0), 3);
        assert_eq!(policy.parity_count(20, true, true, t0), 7);
        assert_eq!(policy.parity_count(6, true, true, t0), 4);
        assert_eq!(policy.parity_count(20, false, false, t0), 0);

        // Loss / repair request immediately activates delta FEC.
        policy.note_repair_request(t0 + Duration::from_millis(50));
        let delta_parity = policy.parity_count(20, false, false, t0 + Duration::from_millis(60));
        assert!(
            delta_parity >= 2,
            "expected delta parity >= 2, got {delta_parity}"
        );

        // Higher packet loss scales delta FEC up without exceeding cap.
        policy.note_link_stats(90, 10, t0 + Duration::from_millis(200));
        let heavy_parity = policy.parity_count(20, false, false, t0 + Duration::from_millis(250));
        assert!(heavy_parity >= delta_parity);
        assert!(heavy_parity <= 12);

        // After 10s of clean delivery, delta FEC decays back to 0.
        assert_eq!(
            policy.parity_count(20, false, false, t0 + Duration::from_secs(11)),
            0
        );
    }

    #[tokio::test]
    async fn first_connected_keyframe_gets_extra_bounded_fec_only_once() {
        fn fragment(seq: u32, part: u16, parts: u16) -> Bytes {
            let mut msg = Vec::with_capacity(9 + 64);
            msg.extend_from_slice(&seq.to_le_bytes());
            msg.push(2 | 1);
            msg.extend_from_slice(&part.to_le_bytes());
            msg.extend_from_slice(&parts.to_le_bytes());
            msg.extend_from_slice(&[part as u8; 64]);
            Bytes::from(msg)
        }

        let host = Arc::new(
            bind_udp_socket(IpAddr::V4(Ipv4Addr::LOCALHOST))
                .await
                .unwrap(),
        );
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = Arc::new(RwLock::new(Some(client.local_addr().unwrap())));
        let sink = UdpVideoSink::new(host, peer_addr, 42);
        sink.set_peer_caps(UDP_CAP_VIDEO_FEC);
        sink.mark_connected();

        let parts = 6_u16;
        sink.start_video_frame(6 * 128, 100_000, true);
        for part in 0..parts {
            sink.send_video(&fragment(20, part, parts), true)
                .await
                .unwrap();
        }
        sink.finish_video_frame();

        sink.start_video_frame(6 * 128, 100_000, true);
        for part in 0..parts {
            sink.send_video(&fragment(21, part, parts), true)
                .await
                .unwrap();
        }
        sink.finish_video_frame();

        let mut first = (0_usize, 0_usize);
        let mut later = (0_usize, 0_usize);
        let mut buf = [0_u8; 2048];
        for _ in 0..18 {
            let (n, _) = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let (hdr, payload) = decode_packet(&buf[..n]).unwrap();
            let seq = u32::from_le_bytes(payload[0..4].try_into().unwrap());
            let counts = if seq == 20 { &mut first } else { &mut later };
            match hdr.kind {
                PacketKind::Video => counts.0 += 1,
                PacketKind::VideoFec => counts.1 += 1,
                other => panic!("unexpected packet kind {other:?}"),
            }
        }
        assert_eq!(
            first,
            (6, 4),
            "first connected keyframe keeps four parity shards"
        );
        assert_eq!(
            later,
            (6, 2),
            "later keyframes keep the ordinary bounded parity"
        );
    }

    #[tokio::test]
    async fn udp_sink_negotiates_fec_and_accounts_parity_and_repair_wire_bytes() {
        fn make_video_fragment(seq: u32, is_key: bool, part: u16, parts: u16) -> Bytes {
            let mut msg = Vec::with_capacity(9 + 64);
            msg.extend_from_slice(&seq.to_le_bytes());
            msg.push(2 | u8::from(is_key));
            msg.extend_from_slice(&part.to_le_bytes());
            msg.extend_from_slice(&parts.to_le_bytes());
            msg.extend_from_slice(&[part as u8; 64]);
            Bytes::from(msg)
        }

        let host = Arc::new(
            bind_udp_socket(IpAddr::V4(Ipv4Addr::LOCALHOST))
                .await
                .unwrap(),
        );
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = Arc::new(RwLock::new(Some(client.local_addr().unwrap())));
        let session_id = 42_u64;
        let sink = UdpVideoSink::new(host, peer_addr, session_id);

        // Without capability flag: 0 VideoFec packets sent.
        for part in 0..4_u16 {
            let frag = make_video_fragment(10, true, part, 4);
            sink.send_video(&frag, true).await.unwrap();
        }
        assert_eq!(sink.take_fec_bytes(), 0);
        let mut buf = [0_u8; 2048];
        for _ in 0..4 {
            let (n, _) = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let (hdr, _) = decode_packet(&buf[..n]).unwrap();
            assert_eq!(hdr.kind, PacketKind::Video);
        }

        // With UDP_CAP_VIDEO_FEC negotiated: keyframe emits >= 2 VideoFec packets.
        sink.set_peer_caps(UDP_CAP_VIDEO_FEC);
        for part in 0..4_u16 {
            let frag = make_video_fragment(11, true, part, 4);
            sink.send_video(&frag, true).await.unwrap();
        }
        let mut parity_wire_bytes = 0_u64;
        let mut video_count = 0;
        let mut fec_count = 0;
        for _ in 0..6 {
            let (n, _) = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let (hdr, _) = decode_packet(&buf[..n]).unwrap();
            match hdr.kind {
                PacketKind::Video => video_count += 1,
                PacketKind::VideoFec => {
                    fec_count += 1;
                    parity_wire_bytes += n as u64;
                }
                other => panic!("unexpected packet kind {other:?}"),
            }
        }
        assert_eq!(video_count, 4);
        assert_eq!(fec_count, 2);
        assert!(parity_wire_bytes > 0);
        let mut request = 11_u32.to_le_bytes().to_vec();
        request.extend_from_slice(&0_u16.to_le_bytes());
        sink.resend_video(&request, Instant::now()).await;
        let (repair_bytes, _) =
            tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            decode_packet(&buf[..repair_bytes]).unwrap().0.kind,
            PacketKind::Video
        );
        // This is the same drain the producer adds to bytes_sent and send_window
        // before passing its measured rate to the congestion controller.
        assert_eq!(
            sink.take_video_overhead_bytes(),
            parity_wire_bytes + repair_bytes as u64
        );
        assert_eq!(sink.take_video_overhead_bytes(), 0);
    }

    #[tokio::test]
    #[ignore = "agent UDP recv batch drain + peer lookup benchmark"]
    async fn bench_agent_udp_recv_batch_and_peer_lookup() {
        let tx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let rx_addr = rx.local_addr().unwrap();
        let tx_addr = tx.local_addr().unwrap();
        let session_id = 42_u64;
        let pkt = encode_packet(PacketKind::Input, 0, session_id, &[0x42_u8; 32]);

        let async_peer = Arc::new(tokio::sync::RwLock::new(Some(tx_addr)));
        let sync_peer = Arc::new(RwLock::new(Some(tx_addr)));

        let pct = |v: &mut [u128], p: usize| -> f64 {
            v.sort_unstable();
            v[(v.len() - 1) * p / 100] as f64 / 1000.0
        };

        for (label, burst) in [
            ("1000Hz input burst (16 pkts)", 16usize),
            ("input+NACK burst (64 pkts)", 64usize),
        ] {
            let iters = 150usize;
            let mut single_ns = Vec::with_capacity(iters);
            let mut batch_ns = Vec::with_capacity(iters);
            let mut buf = vec![0_u8; 64 * 1024];

            for _ in 0..iters {
                for _ in 0..burst {
                    tx.send_to(&pkt, rx_addr).await.unwrap();
                }
                let (_stop_tx, mut stop_rx) = watch::channel(false);
                let t0 = Instant::now();
                let mut got = 0usize;
                while got < burst {
                    let (len, from) = tokio::select! {
                        _ = stop_rx.changed() => break,
                        res = rx.recv_from(&mut buf) => res.unwrap(),
                    };
                    if let Some((hdr, _)) = decode_packet(&buf[..len])
                        && hdr.token == session_id
                        && *async_peer.read().await == Some(from)
                    {
                        got += 1;
                    }
                }
                single_ns.push(t0.elapsed().as_nanos());

                for _ in 0..burst {
                    tx.send_to(&pkt, rx_addr).await.unwrap();
                }
                let (_stop_tx2, mut stop_rx2) = watch::channel(false);
                let mut cached_peer: Option<SocketAddr> = Some(tx_addr);
                let t1 = Instant::now();
                let mut got = 0usize;
                while got < burst {
                    let first = tokio::select! {
                        _ = stop_rx2.changed() => break,
                        res = rx.recv_from(&mut buf) => res.unwrap(),
                    };
                    let mut next = Some(first);
                    let mut processed = 0usize;
                    while let Some((len, from)) = next {
                        if let Some((hdr, _)) = decode_packet(&buf[..len])
                            && hdr.token == session_id
                        {
                            if cached_peer != Some(from) {
                                cached_peer = *sync_peer.read().unwrap();
                            }
                            got += 1;
                        }
                        processed += 1;
                        if processed >= 32 || got >= burst {
                            break;
                        }
                        match rx.try_recv_from(&mut buf) {
                            Ok(pair) => next = Some(pair),
                            Err(_) => break,
                        }
                    }
                }
                batch_ns.push(t1.elapsed().as_nanos());
            }

            let s50 = pct(&mut single_ns, 50);
            let s95 = pct(&mut single_ns, 95);
            let b50 = pct(&mut batch_ns, 50);
            let b95 = pct(&mut batch_ns, 95);
            println!(
                "{label:<28} | old 1-pkt+tokio::RwLock P50={s50:.1}us P95={s95:.1}us | new 32-pkt+cached P50={b50:.1}us P95={b95:.1}us ({:.2}x)",
                s50 / b50.max(0.001)
            );
        }
    }

    #[tokio::test]
    async fn send_video_fragmenter_matches_per_packet_wire_output_and_fec() {
        async fn drain(client: &UdpSocket) -> Vec<Vec<u8>> {
            let mut buf = [0_u8; 2048];
            let mut packets = Vec::new();
            while let Ok(Ok((n, _))) =
                tokio::time::timeout(Duration::from_millis(200), client.recv_from(&mut buf)).await
            {
                packets.push(buf[..n].to_vec());
            }
            packets
        }

        let host = Arc::new(
            bind_udp_socket(IpAddr::V4(Ipv4Addr::LOCALHOST))
                .await
                .unwrap(),
        );
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = Arc::new(RwLock::new(Some(client.local_addr().unwrap())));
        let batched = UdpVideoSink::new(host.clone(), peer_addr.clone(), 77);
        let per_packet = UdpVideoSink::new(host, peer_addr, 77);
        batched.set_peer_caps(UDP_CAP_VIDEO_FEC);
        per_packet.set_peer_caps(UDP_CAP_VIDEO_FEC);

        let data: Vec<u8> = (0..4 * 64 + 17).map(|i| i as u8).collect();
        let fragmenter = VideoFragmenter::new_with_sent_ms_for_test(21, true, &data, 64, 1234);
        let mut fragment_buf = Vec::new();
        let sent = batched
            .send_video_fragmenter(&fragmenter)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sent, fragmenter.wire_bytes() as u64);
        let batched_wire = drain(&client).await;

        for part in 0..fragmenter.parts() {
            fragmenter.write_part_into(part, &mut fragment_buf);
            assert!(per_packet.send_video(&fragment_buf, true).await.unwrap());
        }
        let per_packet_wire = drain(&client).await;

        assert_eq!(batched_wire, per_packet_wire);
        let fec_count = batched_wire
            .iter()
            .filter(|packet| decode_packet(packet).unwrap().0.kind == PacketKind::VideoFec)
            .count();
        assert_eq!(
            batched_wire.len() - fec_count,
            usize::from(fragmenter.parts())
        );
        assert!(fec_count > 0);
        assert_eq!(
            batched.fec_bytes.load(Ordering::Relaxed),
            per_packet.fec_bytes.load(Ordering::Relaxed)
        );

        // Every fragment must be in the repair cache as soon as the frame is sent.
        let mut request = 21_u32.to_le_bytes().to_vec();
        request.extend_from_slice(&2_u16.to_le_bytes());
        batched.resend_video(&request, Instant::now()).await;
        let repaired = drain(&client).await;
        assert_eq!(repaired.len(), 1);
        let (hdr, payload) = decode_packet(&repaired[0]).unwrap();
        assert_eq!(hdr.kind, PacketKind::Video);
        fragmenter.write_part_into(2, &mut fragment_buf);
        assert_eq!(payload, fragment_buf.as_slice());

        peer_addr_none_returns_unavailable(&fragmenter).await;
    }

    async fn peer_addr_none_returns_unavailable(fragmenter: &VideoFragmenter<'_>) {
        let host = Arc::new(
            bind_udp_socket(IpAddr::V4(Ipv4Addr::LOCALHOST))
                .await
                .unwrap(),
        );
        let sink = UdpVideoSink::new(host, Arc::new(RwLock::new(None)), 77);
        assert_eq!(sink.send_video_fragmenter(fragmenter).await.unwrap(), None);
    }

    #[tokio::test]
    #[ignore = "timing benchmark: cargo test --release --features media udp_transport::tests::benchmark_send_video_frame_loopback -- --ignored --nocapture"]
    async fn benchmark_send_video_frame_loopback() {
        let host = Arc::new(
            bind_udp_socket(IpAddr::V4(Ipv4Addr::LOCALHOST))
                .await
                .unwrap(),
        );
        let client = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer_addr = Arc::new(RwLock::new(Some(client.local_addr().unwrap())));
        let sink = UdpVideoSink::new(host, peer_addr, 99);
        sink.set_peer_caps(UDP_CAP_VIDEO_FEC);

        // Drain loopback socket on a background task so OS receive buffers never stall sends.
        let drain_client = Arc::clone(&client);
        let drain = tokio::spawn(async move {
            let mut buf = [0_u8; 2048];
            while drain_client.recv_from(&mut buf).await.is_ok() {}
        });

        let workloads = [
            ("1080p60 delta    ( 30 frags)", 30_usize, false),
            ("1080p60 keyframe (150 frags)", 150_usize, true),
            ("4K60    delta    ( 80 frags)", 80_usize, false),
            ("4K60    keyframe (375 frags)", 375_usize, true),
        ];

        let mut seq = 1_u32;
        let mut fragment_buf = Vec::new();
        for (label, parts, is_key) in workloads {
            let data: Vec<u8> = (0..parts * UDP_VIDEO_CHUNK)
                .map(|i| (i * 31) as u8)
                .collect();
            let iters = 80usize;
            let mut old_us = Vec::with_capacity(iters);
            let mut new_us = Vec::with_capacity(iters);

            for _ in 0..iters {
                let fragmenter = VideoFragmenter::new(seq, is_key, &data, UDP_VIDEO_CHUNK);
                seq = seq.wrapping_add(1);
                sink.start_video_frame(fragmenter.wire_bytes(), 1_000_000, is_key);
                let start = Instant::now();
                for part in 0..fragmenter.parts() {
                    fragmenter.write_part_into(part, &mut fragment_buf);
                    sink.send_video(&fragment_buf, is_key).await.unwrap();
                }
                old_us.push(start.elapsed().as_nanos() as f64 / 1000.0);
                sink.finish_video_frame();
            }

            for _ in 0..iters {
                let fragmenter = VideoFragmenter::new(seq, is_key, &data, UDP_VIDEO_CHUNK);
                seq = seq.wrapping_add(1);
                sink.start_video_frame(fragmenter.wire_bytes(), 1_000_000, is_key);
                let start = Instant::now();
                sink.send_video_fragmenter(&fragmenter).await.unwrap();
                new_us.push(start.elapsed().as_nanos() as f64 / 1000.0);
                sink.finish_video_frame();
            }

            old_us.sort_by(|a, b| a.total_cmp(b));
            new_us.sort_by(|a, b| a.total_cmp(b));
            let old_p50 = old_us[iters / 2];
            let new_p50 = new_us[iters / 2];
            let old_p95 = old_us[(iters * 95) / 100];
            let new_p95 = new_us[(iters * 95) / 100];
            println!(
                "{label} | old P50={old_p50:.1}us P95={old_p95:.1}us | new P50={new_p50:.1}us P95={new_p95:.1}us ({:.2}x)",
                old_p50 / new_p50.max(0.01)
            );
        }

        drain.abort();
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features media udp_transport::tests::benchmark_udp_single_copy_packetization -- --ignored --nocapture"]
    fn benchmark_udp_single_copy_packetization() {
        let workloads = [
            ("1080p60 AV1 delta    ( 30 frags)", 30_usize, false),
            ("1080p60 AV1 keyframe (150 frags)", 150_usize, true),
            ("4K60    AV1 delta    ( 80 frags)", 80_usize, false),
            ("4K60    AV1 keyframe (375 frags)", 375_usize, true),
        ];

        let mut seq = 1_u32;
        let blocks = 4_usize;
        let iters_per_block = 100_usize;

        for (label, parts, is_key) in workloads {
            let mut rng = 0x85eb_ca6b_u32;
            let data: Vec<u8> = (0..parts * UDP_VIDEO_CHUNK)
                .map(|_| {
                    rng ^= rng << 13;
                    rng ^= rng >> 17;
                    rng ^= rng << 5;
                    rng as u8
                })
                .collect();
            let flags = u8::from(is_key);
            let session_id = 77_u64;
            let mut fragment_buf = Vec::with_capacity(UDP_VIDEO_CHUNK + 32);
            let mut datagram = Vec::with_capacity(UDP_HEADER_LEN + UDP_VIDEO_CHUNK + 32);
            let mut old_repair = VideoRepairCache::default();
            let mut new_repair = VideoRepairCache::default();
            let mut old_us = Vec::with_capacity(blocks * iters_per_block);
            let mut new_us = Vec::with_capacity(blocks * iters_per_block);

            for b in 0..blocks {
                let run_old = |seq: &mut u32,
                               fragment_buf: &mut Vec<u8>,
                               datagram: &mut Vec<u8>,
                               repair: &mut VideoRepairCache,
                               out: &mut Vec<f64>| {
                    for _ in 0..iters_per_block {
                        let fragmenter = VideoFragmenter::new(*seq, is_key, &data, UDP_VIDEO_CHUNK);
                        *seq = seq.wrapping_add(1);
                        let now = Instant::now();
                        let start = Instant::now();
                        for part in 0..fragmenter.parts() {
                            fragmenter.write_part_into(part, fragment_buf);
                            let video_msg = fragment_buf.as_slice();
                            encode_packet_into(
                                PacketKind::Video,
                                flags,
                                session_id,
                                video_msg,
                                datagram,
                            );
                            std::hint::black_box(datagram.as_slice());
                            repair.remember(video_msg, now);
                            let parsed = parse_video_fragment_header(video_msg);
                            std::hint::black_box(parsed);
                        }
                        out.push(start.elapsed().as_nanos() as f64 / 1000.0);
                    }
                };
                let run_new = |seq: &mut u32,
                               datagram: &mut Vec<u8>,
                               repair: &mut VideoRepairCache,
                               out: &mut Vec<f64>| {
                    for _ in 0..iters_per_block {
                        let fragmenter = VideoFragmenter::new(*seq, is_key, &data, UDP_VIDEO_CHUNK);
                        *seq = seq.wrapping_add(1);
                        let fec_parts = fragmenter.parts();
                        let fec_parts_usize = usize::from(fec_parts);
                        let now = Instant::now();
                        let start = Instant::now();
                        for part in 0..fec_parts {
                            let chunk = fragmenter.write_datagram(part, session_id, datagram);
                            std::hint::black_box(datagram.as_slice());
                            let video_msg = &datagram[UDP_HEADER_LEN..];
                            repair.remember_part(
                                fragmenter.seq,
                                part,
                                fec_parts_usize,
                                video_msg,
                                now,
                            );
                            std::hint::black_box((fragmenter.seq, is_key, part, fec_parts, chunk));
                        }
                        out.push(start.elapsed().as_nanos() as f64 / 1000.0);
                    }
                };

                if b % 2 == 0 {
                    run_old(
                        &mut seq,
                        &mut fragment_buf,
                        &mut datagram,
                        &mut old_repair,
                        &mut old_us,
                    );
                    run_new(&mut seq, &mut datagram, &mut new_repair, &mut new_us);
                } else {
                    run_new(&mut seq, &mut datagram, &mut new_repair, &mut new_us);
                    run_old(
                        &mut seq,
                        &mut fragment_buf,
                        &mut datagram,
                        &mut old_repair,
                        &mut old_us,
                    );
                }
            }

            old_us.sort_by(|a, b| a.total_cmp(b));
            new_us.sort_by(|a, b| a.total_cmp(b));
            let n = old_us.len();
            let o50 = old_us[n / 2];
            let o95 = old_us[(n * 95) / 100];
            let n50 = new_us[n / 2];
            let n95 = new_us[(n * 95) / 100];
            println!(
                "UDP_SINGLE_COPY {label} | old(2-copy) P50={o50:6.2}us P95={o95:6.2}us | new(1-copy) P50={n50:6.2}us P95={n95:6.2}us | speedup={:.2}x (P95 {:.2}x)",
                o50 / n50.max(0.01),
                o95 / n95.max(0.01),
            );
        }
    }
}

#[cfg(feature = "media")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionState {
    Connecting,
    Connected,
    Closed,
}

#[cfg(feature = "media")]
pub(crate) struct VideoStream {
    pub udp_sink: Arc<UdpVideoSink>,
    pub needs_keyframe: AtomicBool,
    /// Authenticated endpoint roams require one decoder-recovery IDR even if
    /// ordinary keyframe requests are still inside their congestion cooldown.
    pub roam_keyframe_requests: AtomicU64,
    pub recovery_wake: crate::media::RecoveryWake,
}

#[cfg(feature = "media")]
impl VideoStream {
    pub(crate) fn wake_for_recovery(&self) {
        self.recovery_wake.notify();
    }
}

#[cfg(test)]
#[path = "udp_video_fragment_tests.rs"]
mod video_fragment_tests;

#[cfg(test)]
#[path = "udp_fec_benchmark.rs"]
mod fec_benchmark;

#[cfg(test)]
#[path = "udp_perf_benchmark.rs"]
mod perf_benchmark;

#[cfg(test)]
#[path = "input_benchmark.rs"]
mod input_benchmark;

#[cfg(all(test, target_arch = "x86_64"))]
mod fec_avx512bw_tests {
    use super::*;

    #[test]
    fn fec_avx512bw_matches_scalar_across_lengths_and_parity_counts() {
        if !std::arch::is_x86_feature_detected!("avx512bw") {
            return;
        }
        let tables = gf256_nibble_tables();
        for chunk_len in [
            1usize,
            15,
            16,
            31,
            32,
            63,
            64,
            65,
            127,
            128,
            700,
            UDP_VIDEO_CHUNK,
        ] {
            let chunk: Vec<u8> = (0..chunk_len)
                .map(|i| ((i.wrapping_mul(37) ^ (i >> 3)) & 0xff) as u8)
                .collect();
            let mut d_ref = vec![0x5a_u8; chunk_len];
            let mut d_512 = d_ref.clone();
            let t0 = &tables[usize::from(cauchy_coef(0, 3, 4))];
            gf256_xor_mul_scalar(&mut d_ref, &chunk, t0);
            unsafe { gf256_xor_mul_avx512bw(&mut d_512, &chunk, t0) };
            assert_eq!(d_512, d_ref, "1-way mismatch at len={chunk_len}");

            let mut r_ref = [
                vec![0x11_u8; chunk_len],
                vec![0x22_u8; chunk_len],
                vec![0x33_u8; chunk_len],
                vec![0x44_u8; chunk_len],
            ];
            let mut r_512 = r_ref.clone();
            let ts = [
                &tables[usize::from(cauchy_coef(0, 5, 8))],
                &tables[usize::from(cauchy_coef(1, 5, 8))],
                &tables[usize::from(cauchy_coef(2, 5, 8))],
                &tables[usize::from(cauchy_coef(3, 5, 8))],
            ];
            for i in 0..4 {
                gf256_xor_mul_scalar(&mut r_ref[i], &chunk, ts[i]);
            }
            let (s0, rest) = r_512.split_at_mut(1);
            let (s1, rest) = rest.split_at_mut(1);
            let (s2, s3) = rest.split_at_mut(1);
            unsafe {
                gf256_xor_mul_4_avx512bw(
                    &mut s0[0], &mut s1[0], &mut s2[0], &mut s3[0], &chunk, ts,
                );
            }
            assert_eq!(r_512, r_ref, "4-way mismatch at len={chunk_len}");
        }
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features media udp_transport::fec_avx512bw_tests::benchmark_fec_avx512bw -- --ignored --nocapture --test-threads=1"]
    fn benchmark_fec_avx512bw() {
        if !std::arch::is_x86_feature_detected!("avx512bw")
            || !std::arch::is_x86_feature_detected!("avx2")
        {
            println!("CPU lacks avx512bw or avx2; skipping");
            return;
        }
        let tables = gf256_nibble_tables();
        let workloads = [
            ("1080p60 delta (30 parts, 4 parity)", 30usize, 4usize),
            ("1080p60 keyframe (180 parts, 16 parity)", 180usize, 16usize),
            ("1440p120 delta (60 parts, 4 parity)", 60usize, 4usize),
            ("4K60 keyframe (239 parts, 16 parity)", 239usize, 16usize),
        ];
        let blocks = 6usize;
        let iters_per_block = 30usize;

        for (label, parts, parity_count) in workloads {
            let chunks: Vec<Vec<u8>> = (0..parts)
                .map(|part| {
                    let len = if part + 1 == parts {
                        700
                    } else {
                        UDP_VIDEO_CHUNK
                    };
                    (0..len)
                        .map(|i| ((i.wrapping_mul(31) ^ part.wrapping_mul(97)) & 0xff) as u8)
                        .collect()
                })
                .collect();
            let mut avx2_us = Vec::with_capacity(blocks * iters_per_block);
            let mut avx512_us = Vec::with_capacity(blocks * iters_per_block);
            let mut buf2 = vec![0u8; VIDEO_FEC_PACKET_STRIDE * parity_count];
            let mut buf512 = vec![0u8; VIDEO_FEC_PACKET_STRIDE * parity_count];

            let run = |buf: &mut [u8], use_512: bool, out: &mut Vec<f64>| {
                for _ in 0..iters_per_block {
                    buf.fill(0);
                    let t = Instant::now();
                    for (part, chunk) in chunks.iter().enumerate() {
                        let payload_start = VIDEO_FEC_HEADER_LEN + 2;
                        let payload_end = payload_start + chunk.len();
                        let mut p = 0;
                        while p + 4 <= parity_count {
                            let base = p * VIDEO_FEC_PACKET_STRIDE;
                            let group = &mut buf[base..base + 4 * VIDEO_FEC_PACKET_STRIDE];
                            let (r0, rest) = group.split_at_mut(VIDEO_FEC_PACKET_STRIDE);
                            let (r1, rest) = rest.split_at_mut(VIDEO_FEC_PACKET_STRIDE);
                            let (r2, r3) = rest.split_at_mut(VIDEO_FEC_PACKET_STRIDE);
                            let ts = [
                                &tables[usize::from(cauchy_coef(p, part, parity_count))],
                                &tables[usize::from(cauchy_coef(p + 1, part, parity_count))],
                                &tables[usize::from(cauchy_coef(p + 2, part, parity_count))],
                                &tables[usize::from(cauchy_coef(p + 3, part, parity_count))],
                            ];
                            unsafe {
                                if use_512 {
                                    gf256_xor_mul_4_avx512bw(
                                        &mut r0[payload_start..payload_end],
                                        &mut r1[payload_start..payload_end],
                                        &mut r2[payload_start..payload_end],
                                        &mut r3[payload_start..payload_end],
                                        chunk,
                                        ts,
                                    );
                                } else {
                                    gf256_xor_mul_4_avx2(
                                        &mut r0[payload_start..payload_end],
                                        &mut r1[payload_start..payload_end],
                                        &mut r2[payload_start..payload_end],
                                        &mut r3[payload_start..payload_end],
                                        chunk,
                                        ts,
                                    );
                                }
                            }
                            p += 4;
                        }
                    }
                    std::hint::black_box(&*buf);
                    out.push(t.elapsed().as_secs_f64() * 1_000_000.0);
                }
            };

            for b in 0..blocks {
                if b % 2 == 0 {
                    run(&mut buf2, false, &mut avx2_us);
                    run(&mut buf512, true, &mut avx512_us);
                } else {
                    run(&mut buf512, true, &mut avx512_us);
                    run(&mut buf2, false, &mut avx2_us);
                }
            }
            assert_eq!(buf2, buf512);
            avx2_us.sort_by(|a, b| a.total_cmp(b));
            avx512_us.sort_by(|a, b| a.total_cmp(b));
            let n = avx2_us.len();
            let o50 = avx2_us[n / 2];
            let o95 = avx2_us[(n * 95) / 100];
            let n50 = avx512_us[n / 2];
            let n95 = avx512_us[(n * 95) / 100];
            println!(
                "FEC_AVX512 {label:40} | avx2 P50={o50:6.2}us P95={o95:6.2}us | avx512bw P50={n50:6.2}us P95={n95:6.2}us | speedup={:.2}x (P95 {:.2}x)",
                o50 / n50.max(0.01),
                o95 / n95.max(0.01),
            );
        }
    }
}
