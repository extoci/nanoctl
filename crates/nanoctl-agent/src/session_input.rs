use bytes::Bytes;
use std::sync::Arc;
#[cfg(any(feature = "media", test))]
use std::sync::atomic::{AtomicBool, AtomicU32};
#[cfg(any(feature = "media", test))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

pub(crate) const BINARY_SEQUENCED_INPUT: u8 = 20;
#[cfg(feature = "media")]
pub(crate) const BINARY_INPUT_RECOVERY: u8 = 21;
pub(crate) const MAX_CONTROL_MESSAGE_BYTES: usize = 64 * 1024;
const RELIABLE_CONTROL_QUEUE_CAPACITY: usize = 1024;

#[cfg(any(feature = "media", test))]
#[derive(Default)]
struct ReliableOrdering {
    admitted: AtomicU64,
    completed: AtomicU64,
}

#[derive(Clone)]
struct ReliableInputSender {
    sender: tokio::sync::mpsc::Sender<Bytes>,
    #[cfg(any(feature = "media", test))]
    ordering: Arc<ReliableOrdering>,
}

impl ReliableInputSender {
    fn new(sender: tokio::sync::mpsc::Sender<Bytes>) -> Self {
        Self {
            sender,
            #[cfg(any(feature = "media", test))]
            ordering: Arc::new(ReliableOrdering::default()),
        }
    }

    #[cfg(any(feature = "media", test))]
    fn is_idle(&self) -> bool {
        !self.sender.is_closed()
            && self.ordering.admitted.load(Ordering::Acquire)
                == self.ordering.completed.load(Ordering::Acquire)
    }
}

#[derive(Clone)]
enum InputSender {
    Reliable(ReliableInputSender),
    Motion(Box<MotionSenders>),
}

enum InputReceiver {
    Reliable(tokio::sync::mpsc::Receiver<Bytes>),
    Motion(Box<MotionReceivers>),
}

type LatestReport = Option<Bytes>;

const GAMEPAD_QUEUE_CAPACITY: usize = 32;
const WHEEL_QUEUE_CAPACITY: usize = 32;

#[cfg(all(test, feature = "media"))]
pub(crate) static FAST_KEY_STATS: [AtomicU64; 11] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// Inline container for fixed-size 5-byte pointer wire packets (kind 1 absolute
/// move or kind 14 relative move) so 1000 Hz gaming mouse traffic flows from
/// UDP recv -> `PointerState` -> `SendInput` with zero heap allocations.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum InputPacket {
    Inline5([u8; 5]),
    Gamepad(Bytes, Instant),
    Bytes(Bytes),
}

impl InputPacket {
    #[inline]
    pub(crate) fn from_slice(bytes: &[u8]) -> Self {
        if bytes.len() == 5 && matches!(bytes[0], 1 | 14) {
            Self::Inline5([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4]])
        } else {
            Self::Bytes(Bytes::copy_from_slice(bytes))
        }
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline5(arr) => arr.as_slice(),
            Self::Bytes(bytes) | Self::Gamepad(bytes, _) => bytes.as_ref(),
        }
    }

    #[inline]
    pub(crate) fn into_bytes(self) -> Bytes {
        match self {
            Self::Inline5(arr) => Bytes::copy_from_slice(&arr),
            Self::Bytes(bytes) | Self::Gamepad(bytes, _) => bytes,
        }
    }
}

impl std::ops::Deref for InputPacket {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for InputPacket {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl From<Bytes> for InputPacket {
    #[inline]
    fn from(bytes: Bytes) -> Self {
        Self::Bytes(bytes)
    }
}

impl PartialEq<Bytes> for InputPacket {
    fn eq(&self, other: &Bytes) -> bool {
        self.as_slice() == other.as_ref()
    }
}

impl PartialEq<Vec<u8>> for InputPacket {
    fn eq(&self, other: &Vec<u8>) -> bool {
        self.as_slice() == other.as_slice()
    }
}

#[derive(Default)]
struct PendingPointerMotion {
    pending_absolute: Option<InputPacket>,
    pending_relative: (i32, i32),
}

struct PointerState {
    pending: std::sync::Mutex<PendingPointerMotion>,
    notify: tokio::sync::Notify,
}

impl PointerState {
    fn new() -> Self {
        Self {
            pending: std::sync::Mutex::new(PendingPointerMotion::default()),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn push_relative(&self, dx: i32, dy: i32) {
        {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.pending_relative.0 = pending.pending_relative.0.saturating_add(dx);
            pending.pending_relative.1 = pending.pending_relative.1.saturating_add(dy);
        }
        self.notify.notify_one();
    }

    fn send_absolute(&self, packet: impl Into<InputPacket>) {
        {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.pending_absolute = Some(packet.into());
            // An absolute move ends the previous relative-motion sequence.
            pending.pending_relative = (0, 0);
        }
        self.notify.notify_one();
    }

    fn take_step(&self) -> Option<InputPacket> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        // Check both kinds under one lock so a producer cannot insert an
        // absolute move between the absolute check and the relative drain.
        let report = if let Some(absolute) = pending.pending_absolute.take() {
            absolute
        } else {
            let relative = &mut pending.pending_relative;
            if *relative == (0, 0) {
                return None;
            }
            let step_x = relative.0.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            let step_y = relative.1.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            relative.0 -= i32::from(step_x);
            relative.1 -= i32::from(step_y);
            let x = step_x.to_le_bytes();
            let y = step_y.to_le_bytes();
            InputPacket::Inline5([14, x[0], x[1], y[0], y[1]])
        };
        let more = pending.pending_relative != (0, 0);
        drop(pending);
        if more {
            self.notify.notify_one();
        }
        Some(report)
    }

    #[cfg(all(
        feature = "media",
        any(target_os = "windows", target_os = "macos", test)
    ))]
    fn is_empty(&self) -> bool {
        let Ok(pending) = self.pending.try_lock() else {
            return false;
        };
        pending.pending_absolute.is_none() && pending.pending_relative == (0, 0)
    }
}

/// The pointer lane keeps the latest absolute report while summing relative
/// mouse deltas (kind 14) so rapid FPS turns never drop movement. Wheel and
/// gamepad reports cannot use one coalescing slot because scroll/button
/// transitions are events, not steady state; they use small bounded queues
/// instead. Touch
/// contacts and motion sensors each get their own coalescing watch lane so
/// independent reports cannot overwrite one another.
#[derive(Clone)]
struct MotionSenders {
    pointer: Arc<PointerState>,
    wheel: tokio::sync::mpsc::Sender<Bytes>,
    gamepad: tokio::sync::mpsc::Sender<InputPacket>,
    extended_gamepads: [tokio::sync::watch::Sender<LatestReport>; 16],
}

struct MotionReceivers {
    pointer: Arc<PointerState>,
    wheel: tokio::sync::mpsc::Receiver<Bytes>,
    gamepad: tokio::sync::mpsc::Receiver<InputPacket>,
    extended_gamepads: [tokio::sync::watch::Receiver<LatestReport>; 16],
    next_lane: usize,
    pointer_wheel_only: bool,
}

const MOTION_LANE_COUNT: usize = 19;

impl MotionReceivers {
    fn take_ready_report(&mut self) -> Option<InputPacket> {
        if self.pointer_wheel_only {
            for offset in 0..2 {
                let lane = (self.next_lane + offset) % 2;
                let report = match lane {
                    0 => self.wheel.try_recv().ok().map(InputPacket::Bytes),
                    _ => self.pointer.take_step(),
                };
                if report.is_some() {
                    self.next_lane = (lane + 1) % 2;
                    return report;
                }
            }
            return None;
        }
        // Start after the last served lane. Even continuously ready pointer
        // and wheel producers cannot postpone a queued gamepad release.
        for offset in 0..MOTION_LANE_COUNT {
            let lane = (self.next_lane + offset) % MOTION_LANE_COUNT;
            let report = match lane {
                0 => self.wheel.try_recv().ok().map(InputPacket::Bytes),
                1 => self.pointer.take_step(),
                2 => self.gamepad.try_recv().ok(),
                index => {
                    let receiver = &mut self.extended_gamepads[index - 3];
                    if receiver.has_changed().unwrap_or(false) {
                        receiver.borrow_and_update().clone().map(InputPacket::Bytes)
                    } else {
                        None
                    }
                }
            };
            if report.is_some() {
                self.next_lane = (lane + 1) % MOTION_LANE_COUNT;
                return report;
            }
        }
        None
    }
}

fn extended_lane(slot: usize, sublane: usize) -> usize {
    slot * 4 + sublane
}

#[cfg(test)]
fn motion_channel() -> (MotionSenders, MotionReceivers) {
    motion_channel_with_gamepads(true)
}

fn motion_channel_with_gamepads(include_gamepads: bool) -> (MotionSenders, MotionReceivers) {
    let pointer = Arc::new(PointerState::new());
    let (wheel, wheel_receiver) = tokio::sync::mpsc::channel(WHEEL_QUEUE_CAPACITY);
    let (gamepad, gamepad_receiver) = tokio::sync::mpsc::channel(GAMEPAD_QUEUE_CAPACITY);
    let extended = std::array::from_fn::<_, 16, _>(|_| tokio::sync::watch::channel(None));
    let (extended_senders, extended_receivers): (Vec<_>, Vec<_>) = extended.into_iter().unzip();
    (
        MotionSenders {
            pointer: pointer.clone(),
            wheel,
            gamepad,
            extended_gamepads: extended_senders
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
        },
        MotionReceivers {
            pointer,
            wheel: wheel_receiver,
            gamepad: gamepad_receiver,
            extended_gamepads: extended_receivers
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
            next_lane: 0,
            pointer_wheel_only: !include_gamepads,
        },
    )
}

fn parse_relative_pointer_delta(bytes: &[u8]) -> Option<(i32, i32)> {
    if bytes.len() != 5 || bytes[0] != 14 {
        return None;
    }
    let dx = i16::from_le_bytes([bytes[1], bytes[2]]);
    let dy = i16::from_le_bytes([bytes[3], bytes[4]]);
    (dx != 0 || dy != 0).then_some((i32::from(dx), i32::from(dy)))
}

#[cfg(all(
    any(target_os = "windows", target_os = "macos", test),
    feature = "media"
))]
fn parse_absolute_pointer_position(bytes: &[u8]) -> Option<(f64, f64)> {
    if bytes.len() != 5 || bytes[0] != 1 {
        return None;
    }
    let x = u16::from_le_bytes([bytes[1], bytes[2]]);
    let y = u16::from_le_bytes([bytes[3], bytes[4]]);
    Some((f64::from(x) / 65535.0, f64::from(y) / 65535.0))
}

fn is_gamepad_report(bytes: &[u8]) -> bool {
    // Input wire v3: byte zero is the kind; kinds 2/12 are gamepad reports
    // and kind 11 their heartbeat. Keep this local because the input module exists
    // only with the media feature.
    matches!(bytes.first().copied(), Some(2 | 11 | 12))
}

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

impl InputReceiver {
    async fn recv(&mut self) -> Option<InputPacket> {
        match self {
            Self::Reliable(receiver) => receiver.recv().await.map(InputPacket::Bytes),
            Self::Motion(slots) => loop {
                if let Some(report) = slots.take_ready_report() {
                    return Some(report);
                }
                if slots.pointer_wheel_only {
                    enum PointerWheelLane {
                        Pointer,
                        Wheel(Bytes),
                    }
                    let lane = tokio::select! {
                        biased;
                        report = slots.wheel.recv() => report.map(PointerWheelLane::Wheel),
                        () = slots.pointer.notify.notified() => Some(PointerWheelLane::Pointer),
                    }?;
                    match lane {
                        PointerWheelLane::Wheel(report) => {
                            slots.next_lane = 1;
                            return Some(InputPacket::Bytes(report));
                        }
                        PointerWheelLane::Pointer => {
                            if let Some(packet) = slots.pointer.take_step() {
                                slots.next_lane = 0;
                                return Some(packet);
                            }
                        }
                    }
                    continue;
                }
                enum Lane {
                    Pointer,
                    Wheel(Bytes),
                    Gamepad(InputPacket),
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
                    biased;
                    report = slots.wheel.recv() => report.map(Lane::Wheel),
                    () = slots.pointer.notify.notified() => Some(Lane::Pointer),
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
                    Lane::Wheel(report) => {
                        slots.next_lane = 1;
                        return Some(InputPacket::Bytes(report));
                    }
                    Lane::Gamepad(report) => {
                        slots.next_lane = 3;
                        return Some(report);
                    }
                    Lane::Pointer => {
                        if let Some(packet) = slots.pointer.take_step() {
                            slots.next_lane = 2;
                            return Some(packet);
                        }
                    }
                    Lane::Extended(index) => {
                        slots.next_lane = (index + 4) % MOTION_LANE_COUNT;
                        return slots.extended_gamepads[index]
                            .borrow_and_update()
                            .clone()
                            .map(InputPacket::Bytes);
                    }
                }
            },
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum InputAdmission {
    Accepted,
    Oversized,
    Closed,
}

pub(crate) fn parse_audio_enabled(bytes: &[u8]) -> Option<bool> {
    (bytes.len() == 2 && bytes[0] == 9).then(|| bytes[1] != 0)
}

async fn admit_input_message(sender: &InputSender, bytes: Bytes) -> InputAdmission {
    admit_input_packet(sender, InputPacket::Bytes(bytes)).await
}

async fn admit_input_packet(sender: &InputSender, packet: InputPacket) -> InputAdmission {
    let record_enabled = crate::flight_recorder::enabled();
    let byte_len = packet.len() as u32;
    let classified = record_enabled.then(|| crate::flight_recorder::classify_input_bytes(&packet));
    if packet.len() > MAX_CONTROL_MESSAGE_BYTES {
        if let Some((kind, opcode, redacted)) = classified {
            crate::flight_recorder::record_input_event(crate::flight_recorder::InputEventMeta {
                lane: match sender {
                    InputSender::Reliable(_) => "reliable",
                    InputSender::Motion(_) => "motion",
                },
                kind,
                opcode,
                byte_len,
                queue_depth: 0,
                coalesced: false,
                dropped: true,
                redacted,
                gamepad_seq: None,
            });
        }
        return InputAdmission::Oversized;
    }
    let (accepted, lane, queue_depth, coalesced) = match sender {
        InputSender::Reliable(sender) => {
            let depth =
                RELIABLE_CONTROL_QUEUE_CAPACITY.saturating_sub(sender.sender.capacity()) as u32;
            // A cancelled capacity wait must not leave an admission behind.
            // Publish synchronously after counting, so the fast path also sees
            // messages that the worker has received but not yet completed.
            let accepted = match sender.sender.reserve().await {
                Ok(permit) => {
                    #[cfg(any(feature = "media", test))]
                    sender.ordering.admitted.fetch_add(1, Ordering::AcqRel);
                    permit.send(packet.into_bytes());
                    true
                }
                Err(_) => false,
            };
            (accepted, "reliable", depth, false)
        }
        InputSender::Motion(slots) => {
            if let Some(index) = extended_gamepad_lane_index(&packet) {
                (
                    slots.extended_gamepads[index]
                        .send(Some(packet.into_bytes()))
                        .is_ok(),
                    "gamepad_ext",
                    1,
                    true,
                )
            } else if packet.first().copied() == Some(4) {
                let depth = WHEEL_QUEUE_CAPACITY.saturating_sub(slots.wheel.capacity()) as u32;
                (
                    slots.wheel.send(packet.into_bytes()).await.is_ok(),
                    "wheel",
                    depth,
                    false,
                )
            } else if is_gamepad_report(&packet) {
                let depth = GAMEPAD_QUEUE_CAPACITY.saturating_sub(slots.gamepad.capacity()) as u32;
                (
                    slots
                        .gamepad
                        .send(InputPacket::Gamepad(packet.into_bytes(), Instant::now()))
                        .await
                        .is_ok(),
                    "gamepad",
                    depth,
                    false,
                )
            } else {
                // The gamepad queue shares the pointer consumer's lifetime.
                let accepted = if slots.gamepad.is_closed() {
                    false
                } else {
                    if let Some((dx, dy)) = parse_relative_pointer_delta(&packet) {
                        slots.pointer.push_relative(dx, dy);
                    } else {
                        slots.pointer.send_absolute(packet);
                    }
                    true
                };
                (accepted, "pointer", 1, true)
            }
        }
    };
    if let Some((kind, opcode, redacted)) = classified {
        crate::flight_recorder::record_input_event(crate::flight_recorder::InputEventMeta {
            lane,
            kind,
            opcode,
            byte_len,
            queue_depth,
            coalesced,
            dropped: !accepted,
            redacted,
            gamepad_seq: None,
        });
    }
    if accepted {
        InputAdmission::Accepted
    } else {
        InputAdmission::Closed
    }
}
/// Keep the queue receivers on the caller until the dedicated runtime starts.
/// A failed thread spawn drops its closure, so moving receivers directly into
/// that closure would leave no workers available for the fallback.
#[cfg(feature = "media")]
fn start_input_workers(
    workers: impl FnOnce() -> Vec<tokio::task::JoinHandle<()>> + Send + 'static,
) -> Vec<tokio::task::JoinHandle<()>> {
    start_input_workers_with(
        workers,
        |thread| {
            std::thread::Builder::new()
                .name("nanoctl-input".into())
                .spawn(thread)
        },
        || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("nanoctl-input-worker")
                .enable_all()
                .build()
        },
    )
}

#[cfg(any(feature = "media", test))]
fn start_input_workers_with(
    workers: impl FnOnce() -> Vec<tokio::task::JoinHandle<()>> + Send + 'static,
    spawn_thread: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<std::thread::JoinHandle<()>>,
    build_runtime: impl FnOnce() -> std::io::Result<tokio::runtime::Runtime> + Send + 'static,
) -> Vec<tokio::task::JoinHandle<()>> {
    let workers = Arc::new(std::sync::Mutex::new(Some(workers)));
    let thread_workers = workers.clone();
    let (ready, startup) = std::sync::mpsc::sync_channel(1);
    let thread = spawn_thread(Box::new(move || {
        let runtime = match build_runtime() {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        runtime.block_on(async move {
            let workers = thread_workers.lock().unwrap().take().unwrap()();
            let _ = ready.send(Ok(()));
            for worker in workers {
                let _ = worker.await;
            }
        });
    }));
    let error = match thread {
        Ok(thread) => match startup.recv() {
            Ok(Ok(())) => return Vec::new(),
            result => {
                let _ = thread.join();
                match result {
                    Ok(Err(error)) => error,
                    Err(error) => std::io::Error::other(error),
                    Ok(Ok(())) => unreachable!(),
                }
            }
        },
        Err(error) => error,
    };
    tracing::warn!(%error, "cannot start dedicated input runtime; using session runtime");
    let workers = workers.lock().unwrap().take().unwrap();
    workers()
}

/// Input queues and OS workers for native UDP sessions.
#[cfg(feature = "media")]
const GAMEPAD_INLINE_CAP: usize = 80;

#[cfg(feature = "media")]
#[derive(Clone)]
enum InlineGamepadPacket {
    Inline {
        data: [u8; GAMEPAD_INLINE_CAP],
        len: u8,
    },
    Heap(Bytes),
}

#[cfg(feature = "media")]
impl InlineGamepadPacket {
    fn from_slice(bytes: &[u8]) -> Self {
        if bytes.len() <= GAMEPAD_INLINE_CAP {
            let mut data = [0u8; GAMEPAD_INLINE_CAP];
            data[..bytes.len()].copy_from_slice(bytes);
            Self::Inline {
                data,
                len: bytes.len() as u8,
            }
        } else {
            Self::Heap(Bytes::copy_from_slice(bytes))
        }
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { data, len } => &data[..usize::from(*len)],
            Self::Heap(bytes) => bytes,
        }
    }
}

#[cfg(feature = "media")]
fn is_gamepad_wire_message(bytes: &[u8]) -> bool {
    matches!(bytes.first(), Some(2 | 11 | 12 | 15 | 16 | 17 | 18))
}

#[cfg(feature = "media")]
struct GamepadMailbox {
    ordered: std::collections::VecDeque<QueuedGamepad>,
    // Project the receiver's sequence after all ordered reports drain.
    latest_sequence: Option<u8>,
    extended_motion: [Option<QueuedGamepad>; 16],
    extended_mask: u16,
    next_extended: usize,
    prefer_extended: bool,
    shutdown: bool,
}

#[cfg(feature = "media")]
struct QueuedGamepad {
    packet: InlineGamepadPacket,
    snapshot: Option<crate::gamepad::Snapshot>,
    lane: crate::input::InputLane,
    queued: Instant,
    // Receiver's sequence immediately before this run of updates.
    previous_sequence: Option<u8>,
    _space: Option<tokio::sync::OwnedSemaphorePermit>,
}

#[cfg(feature = "media")]
impl QueuedGamepad {
    fn sparse_motion(&self) -> Option<&crate::gamepad::Snapshot> {
        if self.packet.as_slice().first() != Some(&12)
            || !matches!(self.lane, crate::input::InputLane::PointerMotion)
        {
            return None;
        }
        self.snapshot.as_ref()
    }
}

#[cfg(feature = "media")]
impl GamepadMailbox {
    fn new() -> Self {
        Self {
            ordered: std::collections::VecDeque::with_capacity(GAMEPAD_QUEUE_CAPACITY),
            latest_sequence: None,
            extended_motion: std::array::from_fn(|_| None),
            extended_mask: 0,
            next_extended: 0,
            prefer_extended: false,
            shutdown: false,
        }
    }

    fn pop_next(&mut self) -> Option<QueuedGamepad> {
        if self.extended_mask != 0 && (self.prefer_extended || self.ordered.is_empty()) {
            for offset in 0..self.extended_motion.len() {
                let idx = (self.next_extended + offset) % self.extended_motion.len();
                if (self.extended_mask & (1u16 << idx)) != 0
                    && let Some(pkt) = self.extended_motion[idx].take()
                {
                    self.extended_mask &= !(1u16 << idx);
                    self.next_extended = (idx + 1) % self.extended_motion.len();
                    self.prefer_extended = false;
                    return Some(pkt);
                }
            }
        }
        self.prefer_extended = true;
        self.ordered.pop_front()
    }

    fn enqueue(&mut self, mut item: QueuedGamepad, extended: Option<usize>) -> bool {
        if let Some(index) = extended {
            self.extended_mask |= 1u16 << index;
            return self.extended_motion[index].replace(item).is_some();
        }
        let bytes = item.packet.as_slice();
        if let Some(snapshot) = &item.snapshot {
            let sequence = bytes[1];
            // Sparse packets before a full baseline do not advance the receiver.
            // Delayed full reports still repair omitted slots, even when older.
            let advances = self
                .latest_sequence
                .map_or(bytes[0] == 2, |last| sequence.wrapping_sub(last) as i8 > 0);
            if advances {
                item.previous_sequence = self.latest_sequence.replace(sequence);
            }
            if bytes[0] == 12
                && matches!(item.lane, crate::input::InputLane::PointerMotion)
                && let Some(back) = self.ordered.back_mut()
                && let Some(previous) = back.previous_sequence
                && let Some(prior) = back.sparse_motion()
                && prior.is_analog_only_update(snapshot)
            {
                if !advances {
                    return true;
                }
                // The receiver must still see a forward step if we omit the
                // queued packet. Preserve intermediate anchors across loss.
                if sequence.wrapping_sub(previous) <= 64 {
                    back.packet = item.packet;
                    back.snapshot = item.snapshot;
                    back.queued = item.queued;
                    return true;
                }
            }
        }
        self.ordered.push_back(item);
        false
    }
}

#[cfg(feature = "media")]
#[derive(Clone)]
pub(crate) struct GamepadSender {
    shared: Arc<(std::sync::Mutex<GamepadMailbox>, std::sync::Condvar)>,
    space: Arc<tokio::sync::Semaphore>,
}

#[cfg(feature = "media")]
impl GamepadSender {
    fn new() -> Self {
        Self {
            shared: Arc::new((
                std::sync::Mutex::new(GamepadMailbox::new()),
                std::sync::Condvar::new(),
            )),
            space: Arc::new(tokio::sync::Semaphore::new(GAMEPAD_QUEUE_CAPACITY)),
        }
    }

    fn push_with_permit(
        &self,
        bytes: &[u8],
        reliable: bool,
        extended: Option<usize>,
        space: Option<tokio::sync::OwnedSemaphorePermit>,
        queued: Instant,
    ) -> bool {
        let snapshot = if extended.is_none() && matches!(bytes.first(), Some(2 | 12)) {
            crate::gamepad::Snapshot::parse_binary(&bytes[1..], bytes[0] == 12).ok()
        } else {
            None
        };
        let item = QueuedGamepad {
            packet: InlineGamepadPacket::from_slice(bytes),
            snapshot,
            lane: if reliable {
                crate::input::InputLane::Reliable
            } else {
                crate::input::InputLane::PointerMotion
            },
            queued,
            previous_sequence: None,
            _space: space,
        };
        let (lock, condvar) = &*self.shared;
        let Ok(mut mailbox) = lock.lock() else {
            return false;
        };
        if mailbox.shutdown {
            return false;
        }
        let was_empty = mailbox.ordered.is_empty() && mailbox.extended_mask == 0;
        let coalesced = mailbox.enqueue(item, extended);
        let depth = if extended.is_some() {
            1
        } else {
            mailbox.ordered.len() as u32
        };
        drop(mailbox);
        if was_empty {
            condvar.notify_one();
        }
        if crate::flight_recorder::enabled() {
            let (kind, opcode, redacted) = crate::flight_recorder::classify_input_bytes(bytes);
            crate::flight_recorder::record_input_event(crate::flight_recorder::InputEventMeta {
                lane: "gamepad",
                kind,
                opcode,
                byte_len: bytes.len() as u32,
                queue_depth: depth,
                coalesced,
                dropped: false,
                redacted,
                gamepad_seq: (bytes.first() == Some(&2))
                    .then(|| bytes.get(1).copied())
                    .flatten(),
            });
        }
        true
    }

    fn try_push_sync(&self, bytes: &[u8], reliable: bool) -> Option<bool> {
        let queued = Instant::now();
        let extended = if reliable {
            None
        } else {
            extended_gamepad_lane_index(bytes)
        };
        // Backpressure preserves button edges, detaches and touch transitions.
        // Replaceable sensor samples have independent bounded slots.
        let space = if extended.is_none() {
            match self.space.clone().try_acquire_owned() {
                Ok(permit) => Some(permit),
                Err(tokio::sync::TryAcquireError::Closed) => return Some(false),
                Err(tokio::sync::TryAcquireError::NoPermits) => return None,
            }
        } else {
            None
        };
        Some(self.push_with_permit(bytes, reliable, extended, space, queued))
    }

    async fn push(&self, bytes: &[u8], reliable: bool) -> bool {
        if let Some(accepted) = self.try_push_sync(bytes, reliable) {
            return accepted;
        }
        let queued = Instant::now();
        let Ok(permit) = self.space.clone().acquire_owned().await else {
            return false;
        };
        self.push_with_permit(bytes, reliable, None, Some(permit), queued)
    }

    fn shutdown(&self) {
        self.space.close();
        let (lock, condvar) = &*self.shared;
        if let Ok(mut mailbox) = lock.lock() {
            mailbox.shutdown = true;
            condvar.notify_all();
        }
    }
}

#[cfg(feature = "media")]
fn spawn_gamepad_lane(
    gamepads: crate::gamepad::SharedGamepads,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    revoked: Arc<AtomicBool>,
) -> Option<(GamepadSender, tokio::task::JoinHandle<()>)> {
    let sender = GamepadSender::new();
    let worker_shared = sender.shared.clone();
    let runtime = tokio::runtime::Handle::current();
    let worker_gamepads = gamepads.clone();
    let worker_revoked = revoked.clone();
    let thread = std::thread::Builder::new()
        .name("nanoctl-gamepad".into())
        .spawn(move || {
            #[cfg(feature = "udp")]
            crate::input_thread::elevate_input_thread_priority();
            let _runtime = runtime.enter();
            let mut timings = GamepadTimings::default();
            let (lock, condvar) = &*worker_shared;
            // Set while the driver has refused a report. New input still goes
            // straight through, because each slot keeps its own order.
            let mut retry_at: Option<Instant> = None;
            loop {
                let item = {
                    let mut mailbox = match lock.lock() {
                        Ok(guard) => guard,
                        Err(error) => error.into_inner(),
                    };
                    loop {
                        if mailbox.shutdown {
                            drop(mailbox);
                            timings.flush(worker_gamepads.take_activity());
                            return;
                        }
                        let wait = retry_at.map(|at| at.saturating_duration_since(Instant::now()));
                        if wait.is_some_and(|wait| wait.is_zero()) {
                            break None;
                        }
                        if let Some(next) = mailbox.pop_next() {
                            break Some(next);
                        }
                        mailbox = match wait {
                            Some(wait) => match condvar.wait_timeout(mailbox, wait) {
                                Ok((guard, _)) => guard,
                                Err(error) => error.into_inner().0,
                            },
                            None => match condvar.wait(mailbox) {
                                Ok(guard) => guard,
                                Err(error) => error.into_inner(),
                            },
                        };
                    }
                };
                if worker_revoked.load(Ordering::Acquire) {
                    retry_at = None;
                    continue;
                }
                let next_retry = || Instant::now() + crate::gamepad::RETRY_INTERVAL;
                let Some(item) = item else {
                    worker_gamepads.retry_refused();
                    retry_at = worker_gamepads.has_refused().then(next_retry);
                    continue;
                };
                let started = Instant::now();
                let byte_len = item.packet.as_slice().len();
                let result = if let Some(snapshot) = item.snapshot {
                    worker_gamepads.dispatch_snapshot_at(snapshot, started)
                } else {
                    worker_gamepads.dispatch_bytes_at(item.packet.as_slice(), item.lane, started)
                };
                if timings.record(item.queued, started, byte_len, result.is_err()) {
                    timings.flush(worker_gamepads.take_activity());
                }
                if let Err(error) = result {
                    tracing::warn!(error = %error, "gamepad message rejected");
                }
                // Steady input must not keep moving the retry back.
                retry_at = worker_gamepads
                    .has_refused()
                    .then(|| retry_at.unwrap_or_else(next_retry));
            }
        });
    let Ok(handle) = thread else {
        tracing::warn!("dedicated gamepad thread failed to start; using motion worker");
        return None;
    };
    let stop_sender = sender.clone();
    let watcher = tokio::spawn(async move {
        if !*shutdown.borrow() {
            let _ = shutdown.changed().await;
        }
        stop_sender.shutdown();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = handle.join();
            gamepads.revoke();
        })
        .await;
    });
    Some((sender, watcher))
}

#[cfg(feature = "media")]
#[derive(Clone)]
pub(crate) struct SessionInput {
    reliable: InputSender,
    motion: InputSender,
    gamepad: Option<GamepadSender>,
    input: Arc<std::sync::Mutex<crate::input::InputController>>,
    #[cfg(any(target_os = "windows", target_os = "macos", test))]
    stateless_input_injection: Arc<std::sync::Mutex<()>>,
    sequenced_next: Arc<std::sync::atomic::AtomicU32>,
    revoked: Arc<AtomicBool>,
}

#[cfg(feature = "media")]
impl SessionInput {
    pub(crate) fn start(
        input: Arc<std::sync::Mutex<crate::input::InputController>>,
        display: tokio::sync::watch::Sender<String>,
        feedback: tokio::sync::watch::Receiver<Option<crate::server::DisplaySelectionResult>>,
        shutdown: tokio::sync::watch::Receiver<bool>,
        revoked: Arc<AtomicBool>,
    ) -> (Self, Vec<tokio::task::JoinHandle<()>>) {
        let (reliable, receiver) = tokio::sync::mpsc::channel(RELIABLE_CONTROL_QUEUE_CAPACITY);
        let reliable = ReliableInputSender::new(reliable);
        let reliable_ordering = reliable.ordering.clone();
        let (sequenced_next, shared_gamepads) = {
            let guard = input.lock().unwrap_or_else(|error| error.into_inner());
            (guard.sequenced_next_shared(), guard.shared_gamepads())
        };
        #[cfg(any(target_os = "windows", target_os = "macos", test))]
        let stateless_input_injection = input
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .stateless_input_injection();
        let (gamepad, gamepad_watcher) = if let Some((sender, watcher)) =
            spawn_gamepad_lane(shared_gamepads, shutdown.clone(), revoked.clone())
        {
            (Some(sender), Some(watcher))
        } else {
            (None, None)
        };
        // When the dedicated gamepad thread is running, all gamepad packets
        // route directly to `GamepadSender` and never touch the motion worker.
        let (motion, motion_receiver) = motion_channel_with_gamepads(gamepad.is_none());
        let worker_input = input.clone();
        let worker_revoked = revoked.clone();
        let worker_shutdown = shutdown.clone();
        let mut tasks = start_input_workers(move || {
            vec![
                spawn_input_worker(
                    InputReceiver::Reliable(receiver),
                    worker_input.clone(),
                    crate::input::InputLane::Reliable,
                    Some(display),
                    Some(feedback),
                    worker_shutdown.clone(),
                    worker_revoked.clone(),
                    Some(reliable_ordering),
                ),
                spawn_input_worker(
                    InputReceiver::Motion(Box::new(motion_receiver)),
                    worker_input,
                    crate::input::InputLane::PointerMotion,
                    None,
                    None,
                    worker_shutdown,
                    worker_revoked,
                    None,
                ),
            ]
        });
        if let Some(watcher) = gamepad_watcher {
            tasks.push(watcher);
        }
        (
            Self {
                reliable: InputSender::Reliable(reliable),
                motion: InputSender::Motion(Box::new(motion)),
                gamepad,
                input,
                #[cfg(any(target_os = "windows", target_os = "macos", test))]
                stateless_input_injection,
                sequenced_next,
                revoked,
            },
            tasks,
        )
    }

    pub(crate) fn is_duplicate_sequenced_input(&self, bytes: &[u8]) -> bool {
        is_duplicate_sequenced_input(bytes, &self.sequenced_next)
    }

    /// Dispatch self-contained critical input in the already-awake network task
    /// when the reliable lane is provably idle. These events do not depend on
    /// display geometry. The admission/completion counters include messages
    /// the worker has popped but not finished, so a successful direct dispatch
    /// cannot overtake reliable input that is still queued or executing.
    pub(crate) fn try_fast_reliable_input(&self, bytes: &[u8]) -> bool {
        if !is_fast_reliable_input(bytes) {
            return false;
        }
        let InputSender::Reliable(reliable) = &self.reliable else {
            return false;
        };
        #[cfg(test)]
        FAST_KEY_STATS[0].fetch_add(1, Ordering::Relaxed);
        if !reliable.is_idle() || self.revoked.load(Ordering::Acquire) {
            #[cfg(test)]
            FAST_KEY_STATS[1].fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let Ok(mut input) = self.input.try_lock() else {
            #[cfg(test)]
            FAST_KEY_STATS[2].fetch_add(1, Ordering::Relaxed);
            return false;
        };
        // Re-check while holding the input lock. Admission increments before
        // queueing, so any reliable message that arrived before this dispatch
        // won the lock is visible here and must keep worker ordering.
        if !reliable.is_idle()
            || self.revoked.load(Ordering::Acquire)
            || !input.can_dispatch_inline(bytes)
        {
            #[cfg(test)]
            FAST_KEY_STATS[3].fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if crate::flight_recorder::enabled() {
            let (kind, opcode, redacted) = crate::flight_recorder::classify_input_bytes(bytes);
            crate::flight_recorder::record_input_event(crate::flight_recorder::InputEventMeta {
                lane: "reliable",
                kind,
                opcode,
                byte_len: bytes.len() as u32,
                queue_depth: 0,
                coalesced: false,
                dropped: false,
                redacted,
                gamepad_seq: None,
            });
        }
        #[cfg(test)]
        let fast_started = std::time::Instant::now();
        #[cfg(test)]
        FAST_KEY_STATS[4].fetch_add(1, Ordering::Relaxed);
        if let Err(error) = dispatch_locked(&mut input, bytes, crate::input::InputLane::Reliable) {
            tracing::warn!(error = %error, "control message rejected");
            if error.downcast_ref::<enigo::InputError>().is_some() {
                tracing::warn!("host OS blocked remote input");
            }
        }
        #[cfg(test)]
        {
            let elapsed = fast_started.elapsed().as_nanos() as u64;
            FAST_KEY_STATS[5].fetch_add(elapsed, Ordering::Relaxed);
            FAST_KEY_STATS[6].fetch_max(elapsed, Ordering::Relaxed);
            let bucket = if elapsed < 10_000 {
                7
            } else if elapsed < 50_000 {
                8
            } else if elapsed < 200_000 {
                9
            } else {
                10
            };
            FAST_KEY_STATS[bucket].fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    /// Synchronously dispatch positioned mouse clicks and scroll wheel events
    /// (both sequenced and unsequenced direct UDP wheel) when neither the
    /// reliable lane nor the pointer/wheel motion lanes have queued work ahead
    /// of them. Avoids the `~27–72us` async worker wakeup on every normal
    /// desktop/iOS click and trackpad scroll.
    pub(crate) fn try_fast_positioned_input(&self, bytes: &[u8], allow_button: bool) -> bool {
        if !is_fast_positioned_input(bytes, allow_button) {
            return false;
        }
        let InputSender::Reliable(reliable) = &self.reliable else {
            return false;
        };
        let InputSender::Motion(motion) = &self.motion else {
            return false;
        };
        if !reliable.is_idle()
            || self.revoked.load(Ordering::Acquire)
            || !motion.pointer.is_empty()
            || motion.wheel.capacity() != motion.wheel.max_capacity()
        {
            return false;
        }
        let Ok(mut input) = self.input.try_lock() else {
            return false;
        };
        if !reliable.is_idle()
            || self.revoked.load(Ordering::Acquire)
            || !motion.pointer.is_empty()
            || motion.wheel.capacity() != motion.wheel.max_capacity()
            || !input.can_dispatch_inline(bytes)
        {
            return false;
        }
        if crate::flight_recorder::enabled() {
            let (kind, opcode, redacted) = crate::flight_recorder::classify_input_bytes(bytes);
            crate::flight_recorder::record_input_event(crate::flight_recorder::InputEventMeta {
                lane: "reliable",
                kind,
                opcode,
                byte_len: bytes.len() as u32,
                queue_depth: 0,
                coalesced: false,
                dropped: false,
                redacted,
                gamepad_seq: None,
            });
        }
        if let Err(error) = dispatch_locked(&mut input, bytes, crate::input::InputLane::Reliable) {
            tracing::warn!(error = %error, "positioned control message rejected");
            if error.downcast_ref::<enigo::InputError>().is_some() {
                tracing::warn!("host OS blocked remote input");
            }
        }
        true
    }

    /// Synchronously admit an uncontended UDP gamepad or IMU packet straight into
    /// the dedicated `GamepadMailbox` without entering `runtime.block_on` or
    /// `tokio::select!`. Returns `None` if not a gamepad packet, dedicated gamepad
    /// thread is inactive, or the bounded queue requires async backpressure.
    #[cfg(feature = "media")]
    pub(crate) fn try_fast_gamepad(&self, bytes: &[u8]) -> Option<bool> {
        if self.revoked.load(Ordering::Acquire) {
            return Some(false);
        }
        let gamepad = self.gamepad.as_ref()?;
        if !is_gamepad_wire_message(bytes) {
            return None;
        }
        if !crate::input::valid_udp_input(bytes) {
            return Some(false);
        }
        let motion = matches!(bytes.first(), Some(2 | 12 | 17))
            || (bytes.first() == Some(&16) && bytes.get(3) == Some(&1));
        gamepad.try_push_sync(bytes, !motion)
    }

    /// Dispatch relative or absolute pointer motion directly in the already-awake
    /// UDP receiver task when the pointer slot, reliable lane, and injection fence
    /// are all idle and uncontended. Avoids the `PointerState` mutex + cross-thread
    /// `motion_worker` Tokio wakeup (~18-25 us) while preserving strict ordering
    /// with queued pointer motion, reliable clicks/keys, display changes, and
    /// revocation.
    #[cfg(any(target_os = "windows", target_os = "macos", test))]
    pub(crate) fn try_fast_pointer_motion(&self, bytes: &[u8]) -> bool {
        enum FastMotion {
            Relative(i32, i32),
            Absolute(f64, f64),
        }
        let motion_kind = if let Some((dx, dy)) = parse_relative_pointer_delta(bytes) {
            FastMotion::Relative(dx, dy)
        } else if let Some((nx, ny)) = parse_absolute_pointer_position(bytes) {
            FastMotion::Absolute(nx, ny)
        } else {
            return false;
        };
        let InputSender::Motion(motion) = &self.motion else {
            return false;
        };
        let InputSender::Reliable(reliable) = &self.reliable else {
            return false;
        };
        if !reliable.is_idle() || self.revoked.load(Ordering::Acquire) || !motion.pointer.is_empty()
        {
            return false;
        }
        let Ok(mut input) = self.input.try_lock() else {
            return false;
        };
        let Ok(_stateless_guard) = self.stateless_input_injection.try_lock() else {
            return false;
        };
        if !reliable.is_idle() || self.revoked.load(Ordering::Acquire) || !motion.pointer.is_empty()
        {
            return false;
        }
        input.note_stateless_physical_input();
        #[cfg(target_os = "macos")]
        let mac_state = input.mac_pointer_state();
        let abs_target = match motion_kind {
            FastMotion::Absolute(nx, ny) => Some(input.absolute_motion_target(nx, ny)),
            FastMotion::Relative(_, _) => None,
        };
        #[cfg(test)]
        let mock = input.mock_injection();
        drop(input);
        if crate::flight_recorder::enabled() {
            let (kind, opcode, redacted) = crate::flight_recorder::classify_input_bytes(bytes);
            crate::flight_recorder::record_input_event(crate::flight_recorder::InputEventMeta {
                lane: "pointer_motion",
                kind,
                opcode,
                byte_len: bytes.len() as u32,
                queue_depth: 0,
                coalesced: false,
                dropped: false,
                redacted,
                gamepad_seq: None,
            });
        }
        match motion_kind {
            FastMotion::Relative(dx, dy) => {
                #[cfg(test)]
                if let Some(mock) = mock {
                    mock(crate::input::test_injection::Event::MoveBy(dx, dy));
                    return true;
                }
                #[cfg(target_os = "windows")]
                let result = crate::input::inject_relative_motion(dx, dy);
                #[cfg(target_os = "macos")]
                let result = crate::input::inject_macos_relative_motion(dx, dy, mac_state);
                if let Err(error) = result {
                    tracing::warn!(error = %error, "fast relative pointer motion rejected");
                }
                true
            }
            FastMotion::Absolute(_, _) => {
                let (x, y) = abs_target.unwrap();
                #[cfg(test)]
                if let Some(mock) = mock {
                    mock(crate::input::test_injection::Event::MoveTo(x, y));
                    return true;
                }
                #[cfg(target_os = "windows")]
                let result = crate::input::inject_absolute_motion(x, y);
                #[cfg(target_os = "macos")]
                let result = crate::input::inject_macos_absolute_motion(x, y, mac_state);
                if let Err(error) = result {
                    tracing::warn!(error = %error, "fast absolute pointer motion rejected");
                }
                true
            }
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", test)))]
    pub(crate) fn try_fast_pointer_motion(&self, _bytes: &[u8]) -> bool {
        false
    }

    pub(crate) async fn send(&self, bytes: Bytes, reliable: bool) {
        if let Some(gamepad) = &self.gamepad
            && is_gamepad_wire_message(&bytes)
        {
            if self.revoked.load(Ordering::Acquire) {
                return;
            }
            let _ = gamepad.push(&bytes, reliable).await;
            return;
        }
        let sender = if reliable {
            &self.reliable
        } else {
            &self.motion
        };
        let _ = admit_input_message(sender, bytes).await;
    }

    pub(crate) async fn send_udp(&self, bytes: &[u8]) -> bool {
        if !crate::input::valid_udp_input(bytes) {
            return false;
        }
        admit_udp_bytes(
            &self.reliable,
            &self.motion,
            self.gamepad.as_ref(),
            &self.sequenced_next,
            &self.revoked,
            bytes,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) fn udp_sender(&self) -> UdpInputSender {
        UdpInputSender {
            reliable: self.reliable.clone(),
            motion: self.motion.clone(),
            gamepad: self.gamepad.clone(),
            sequenced_next: self.sequenced_next.clone(),
            revoked: self.revoked.clone(),
        }
    }
}

/// Both UDP sockets admit through these same bounded production queues.
/// Admission never waits for the OS controller lock or dispatches around a worker.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct UdpInputSender {
    reliable: InputSender,
    motion: InputSender,
    #[cfg(feature = "media")]
    gamepad: Option<GamepadSender>,
    sequenced_next: Arc<AtomicU32>,
    revoked: Arc<AtomicBool>,
}

#[cfg(any(feature = "media", test))]
fn is_duplicate_sequenced_input(bytes: &[u8], next: &AtomicU32) -> bool {
    if bytes.len() < 6 || bytes[0] != BINARY_SEQUENCED_INPUT {
        return false;
    }
    let sequence = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
    sequence < next.load(Ordering::Acquire)
}

#[cfg(any(feature = "media", test))]
async fn admit_udp_bytes(
    reliable: &InputSender,
    motion_sender: &InputSender,
    #[cfg(feature = "media")] gamepad: Option<&GamepadSender>,
    sequenced_next: &AtomicU32,
    revoked: &AtomicBool,
    bytes: &[u8],
) -> bool {
    if revoked.load(Ordering::Acquire) || is_duplicate_sequenced_input(bytes, sequenced_next) {
        return false;
    }
    // Only replaceable motion and bounded gamepad reports use this lane.
    // Keys, clicks, releases, wheel steps and touch transitions are events.
    let motion = matches!(bytes.first(), Some(1 | 2 | 11 | 12 | 14 | 17))
        || (bytes.first() == Some(&16) && bytes.get(3) == Some(&1));
    #[cfg(feature = "media")]
    if let Some(gamepad) = gamepad
        && is_gamepad_wire_message(bytes)
    {
        return gamepad.push(bytes, !motion).await;
    }
    let sender = if motion { motion_sender } else { reliable };
    admit_input_packet(sender, InputPacket::from_slice(bytes)).await == InputAdmission::Accepted
}

#[cfg(test)]
impl UdpInputSender {
    #[cfg(feature = "media")]
    pub(crate) async fn send(&self, bytes: &[u8]) -> bool {
        if !crate::input::valid_udp_input(bytes) {
            return false;
        }
        self.admit(bytes).await
    }

    pub(crate) async fn admit(&self, bytes: &[u8]) -> bool {
        admit_udp_bytes(
            &self.reliable,
            &self.motion,
            #[cfg(feature = "media")]
            self.gamepad.as_ref(),
            &self.sequenced_next,
            &self.revoked,
            bytes,
        )
        .await
    }
}

#[cfg(test)]
pub(crate) struct TestUdpQueues {
    pub(crate) sender: UdpInputSender,
    reliable: InputReceiver,
    motion: InputReceiver,
}

#[cfg(test)]
impl TestUdpQueues {
    pub(crate) fn new() -> Self {
        let (reliable, receiver) = tokio::sync::mpsc::channel(RELIABLE_CONTROL_QUEUE_CAPACITY);
        let (motion, motion_receiver) = motion_channel();
        Self {
            sender: UdpInputSender {
                reliable: InputSender::Reliable(ReliableInputSender::new(reliable)),
                motion: InputSender::Motion(Box::new(motion)),
                #[cfg(feature = "media")]
                gamepad: None,
                sequenced_next: Arc::new(AtomicU32::new(0)),
                revoked: Arc::new(AtomicBool::new(false)),
            },
            reliable: InputReceiver::Reliable(receiver),
            motion: InputReceiver::Motion(Box::new(motion_receiver)),
        }
    }

    pub(crate) async fn reliable(&mut self) -> Bytes {
        tokio::time::timeout(std::time::Duration::from_secs(2), self.reliable.recv())
            .await
            .expect("reliable input was lost")
            .expect("reliable lane closed")
            .into_bytes()
    }

    pub(crate) async fn motion(&mut self) -> Bytes {
        tokio::time::timeout(std::time::Duration::from_secs(2), self.motion.recv())
            .await
            .expect("motion input was lost")
            .expect("motion lane closed")
            .into_bytes()
    }

    pub(crate) fn revoke(&self) {
        self.sender.revoked.store(true, Ordering::Release);
    }
}

#[cfg(any(feature = "media", test))]
fn is_fast_reliable_input(bytes: &[u8]) -> bool {
    let critical = if bytes.first().copied() == Some(BINARY_SEQUENCED_INPUT) {
        if bytes.len() < 6 || bytes[5] == BINARY_SEQUENCED_INPUT {
            return false;
        }
        &bytes[5..]
    } else {
        bytes
    };
    if matches!(critical.first().copied(), Some(5 | 13)) {
        return true;
    }
    // Pointer-lock game wheel input also scrolls at the current cursor position.
    // Its compact delta lengths must mirror parse_binary_control exactly; legacy
    // absolute-position wheel input is not self-contained and stays queued.
    if critical.first().copied() == Some(4) {
        if critical.len() < 7 {
            return false;
        }
        let x_len = usize::from(critical[5] & 0x0f);
        let y_len = usize::from(critical[5] >> 4);
        if x_len > 8 || y_len > 8 {
            return false;
        }
        let payload_len = 6 + x_len + y_len;
        return critical.len() == payload_len + 1 && critical[payload_len] == 0x40;
    }
    // Pointer-lock game clicks carry no coordinates and only mutate button
    // state, so they can use the same ordered fast path as keys. These flag
    // checks mirror parse_binary_control's validation for input wire kind 3.
    critical.len() == 6
        && critical[0] == 3
        && critical[1] & 0x40 != 0
        && critical[1] & 0x38 == 0
        && (critical[1] & 0x07) <= 4
}

#[cfg(feature = "media")]
fn is_fast_positioned_input(bytes: &[u8], allow_button: bool) -> bool {
    let inner = if bytes.first().copied() == Some(BINARY_SEQUENCED_INPUT) {
        if bytes.len() < 6 || bytes[5] == BINARY_SEQUENCED_INPUT {
            return false;
        }
        &bytes[5..]
    } else {
        bytes
    };
    if inner.first().copied() == Some(4) {
        if inner.len() < 6 {
            return false;
        }
        let x_len = usize::from(inner[5] & 0x0f);
        let y_len = usize::from(inner[5] >> 4);
        if x_len > 8 || y_len > 8 {
            return false;
        }
        let payload_len = 6 + x_len + y_len;
        return inner.len() == payload_len
            || (inner.len() == payload_len + 1 && inner[payload_len] == 0x40);
    }
    allow_button
        && inner.len() == 6
        && inner[0] == 3
        && inner[1] & 0x40 == 0
        && inner[1] & 0x38 == 0
        && (inner[1] & 0x07) <= 4
}

/// Sequenced kinds that are a few SendInput calls at most: button, wheel,
/// key, release-all and extended key. Text stays on the blocking pool.
#[cfg(any(feature = "media", test))]
pub(crate) fn is_bounded_sequenced_kind(kind: u8) -> bool {
    matches!(kind, 3 | 4 | 5 | 7 | 13)
}

#[cfg(any(feature = "media", test))]
pub(crate) fn is_low_latency_input(bytes: &[u8]) -> bool {
    // Input wire v3 pointer/key packets are a few SendInput calls at most.
    // Text and gamepad updates can do unbounded or driver-dependent work, so
    // those keep using the blocking pool.
    if bytes.first().copied() == Some(BINARY_SEQUENCED_INPUT) {
        // Sequenced text can inject an unbounded string; keep it on the
        // blocking input pool while bounded keys/clicks stay low-latency.
        return bytes.get(5).copied().is_some_and(is_bounded_sequenced_kind);
    }
    matches!(bytes.first().copied(), Some(1 | 3 | 4 | 5 | 13 | 14))
}

#[cfg(feature = "media")]
pub(crate) fn dispatch_locked(
    input: &mut crate::input::InputController,
    bytes: &[u8],
    lane: crate::input::InputLane,
) -> anyhow::Result<Option<String>> {
    #[cfg(target_os = "linux")]
    crate::media::trace::input(1, bytes);
    let result = input.dispatch(bytes, lane);
    #[cfg(target_os = "linux")]
    crate::media::trace::input(2, bytes);
    result
}

#[cfg(feature = "media")]
async fn dispatch_control(
    input: &Arc<std::sync::Mutex<crate::input::InputController>>,
    bytes: impl Into<InputPacket>,
    lane: crate::input::InputLane,
    input_revoked: &Arc<AtomicBool>,
) -> Result<anyhow::Result<Option<String>>, tokio::task::JoinError> {
    let bytes = bytes.into();
    // SendInput is a short nonblocking user32 call on Windows. Keeping these
    // latency-critical packets on the input task avoids a runtime handoff and
    // a blocking-pool scheduling delay for every mouse move, click, and key.
    // If the controller is contended, fall back to the old blocking dispatch
    // rather than risking input reordering or blocking a runtime worker.
    #[cfg(any(target_os = "windows", target_os = "macos", test))]
    if matches!(lane, crate::input::InputLane::PointerMotion)
        && let Some((dx, dy)) = parse_relative_pointer_delta(&bytes)
        && let Ok(mut input) = input.try_lock()
    {
        if input_revoked.load(Ordering::Acquire) {
            return Ok(Ok(None));
        }
        let stateless_input = input.stateless_input_injection();
        input.note_stateless_physical_input();
        #[cfg(target_os = "macos")]
        let mac_state = input.mac_pointer_state();
        let _stateless_guard = stateless_input
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Revocation marks input revoked before waiting for this mutex. Check
        // again inside the mutex so a motion packet validated just before
        // revocation cannot be injected after release-all has completed.
        if input_revoked.load(Ordering::Acquire) {
            return Ok(Ok(None));
        }
        #[cfg(test)]
        let mock = input.mock_injection();
        drop(input);
        #[cfg(test)]
        if let Some(mock) = mock {
            mock(crate::input::test_injection::Event::MoveBy(dx, dy));
            return Ok(Ok(None));
        }
        #[cfg(target_os = "windows")]
        return Ok(crate::input::inject_relative_motion(dx, dy).map(|()| None));
        #[cfg(target_os = "macos")]
        return Ok(crate::input::inject_macos_relative_motion(dx, dy, mac_state).map(|()| None));
    }
    #[cfg(any(target_os = "windows", target_os = "macos", test))]
    if matches!(lane, crate::input::InputLane::PointerMotion)
        && let Some((nx, ny)) = parse_absolute_pointer_position(&bytes)
        && let Ok(mut input) = input.try_lock()
    {
        if input_revoked.load(Ordering::Acquire) {
            return Ok(Ok(None));
        }
        let target = input.absolute_motion_target(nx, ny);
        let stateless_input = input.stateless_input_injection();
        input.note_stateless_physical_input();
        #[cfg(target_os = "macos")]
        let mac_state = input.mac_pointer_state();
        let _stateless_guard = stateless_input
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if input_revoked.load(Ordering::Acquire) {
            return Ok(Ok(None));
        }
        #[cfg(test)]
        let mock = input.mock_injection();
        drop(input);
        #[cfg(test)]
        if let Some(mock) = mock {
            mock(crate::input::test_injection::Event::MoveTo(
                target.0, target.1,
            ));
            return Ok(Ok(None));
        }
        #[cfg(target_os = "windows")]
        return Ok(crate::input::inject_absolute_motion(target.0, target.1).map(|()| None));
        #[cfg(target_os = "macos")]
        return Ok(
            crate::input::inject_macos_absolute_motion(target.0, target.1, mac_state)
                .map(|()| None),
        );
    }
    if is_low_latency_input(&bytes)
        && let Ok(mut input) = input.try_lock()
        && input.can_dispatch_inline(&bytes)
    {
        if input_revoked.load(Ordering::Acquire) {
            return Ok(Ok(None));
        }
        return Ok(dispatch_locked(&mut input, &bytes, lane));
    }
    let input = Arc::clone(input);
    let input_revoked = Arc::clone(input_revoked);
    tokio::task::spawn_blocking(move || {
        let mut input = input
            .lock()
            .map_err(|_| anyhow::anyhow!("input controller lock poisoned"))?;
        if input_revoked.load(Ordering::Acquire) {
            return Ok(None);
        }
        dispatch_locked(&mut input, &bytes, lane)
    })
    .await
}

/// One window per session's UDP gamepad queue. Dispatch includes the blocking
/// pool handoff, controller lock and OS call. Never log report contents.
#[cfg(feature = "media")]
#[derive(Default)]
struct GamepadTimings {
    start: Option<Instant>,
    count: u64,
    errors: u64,
    queue_us: u64,
    max_queue_us: u64,
    dispatch_us: u64,
    max_dispatch_us: u64,
    max_bytes: usize,
}

#[cfg(feature = "media")]
impl GamepadTimings {
    /// Returns true when the window is ready to log.
    fn record(&mut self, queued: Instant, started: Instant, size: usize, failed: bool) -> bool {
        let queue_us = started.duration_since(queued).as_micros() as u64;
        let dispatch_us = started.elapsed().as_micros() as u64;
        self.count += 1;
        self.errors += u64::from(failed);
        self.queue_us += queue_us;
        self.max_queue_us = self.max_queue_us.max(queue_us);
        self.dispatch_us += dispatch_us;
        self.max_dispatch_us = self.max_dispatch_us.max(dispatch_us);
        self.max_bytes = self.max_bytes.max(size);
        self.start.get_or_insert(queued).elapsed().as_secs() >= 2
    }

    fn flush(&mut self, activity: crate::gamepad::PadActivity) {
        if self.count == 0 {
            return;
        }
        let window = std::mem::take(self);
        // The normal diagnostic log writes to disk synchronously.
        tokio::task::spawn_blocking(move || {
            tracing::info!(
                reports = window.count,
                errors = window.errors,
                changed = activity.changed,
                unread = activity.unread,
                max_payload_bytes = window.max_bytes,
                avg_queue_us = window.queue_us / window.count,
                max_queue_us = window.max_queue_us,
                avg_dispatch_us = window.dispatch_us / window.count,
                max_dispatch_us = window.max_dispatch_us,
                "UDP gamepad timing"
            );
        });
    }
}

#[cfg(feature = "media")]
#[allow(clippy::too_many_arguments)]
fn spawn_input_worker(
    mut receiver: InputReceiver,
    input: Arc<std::sync::Mutex<crate::input::InputController>>,
    lane: crate::input::InputLane,
    display_selection: Option<tokio::sync::watch::Sender<String>>,
    mut display_selection_feedback: Option<
        tokio::sync::watch::Receiver<Option<crate::server::DisplaySelectionResult>>,
    >,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    input_revoked: Arc<AtomicBool>,
    reliable_ordering: Option<Arc<ReliableOrdering>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut gamepad = GamepadTimings::default();
        let pads = input.lock().unwrap().shared_gamepads();
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                feedback = async {
                    match display_selection_feedback.as_mut() {
                        Some(receiver) => receiver.changed().await.ok(),
                        None => std::future::pending::<Option<()>>().await,
                    }
                }, if display_selection_feedback.is_some() => {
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
                    let Some(feedback) = receiver.borrow().clone() else { continue; };
                    let display_id = feedback.selected_id;
                    if display_id.is_empty() {
                        continue;
                    }
                    // A newer request may already have updated input geometry.
                    if display_selection.as_ref().is_some_and(|selection|
                        selection.borrow().as_str() != feedback.requested_id.as_str()) {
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
                    let timing = match &bytes {
                        InputPacket::Gamepad(data, queued) if data.first() != Some(&11) =>
                            Some((*queued, Instant::now(), data.len())),
                        _ => None,
                    };
                    let result = dispatch_control(
                        &input,
                        bytes,
                        lane,
                        &input_revoked,
                    )
                    .await;
                    if let Some((queued, started, size)) = timing
                        && gamepad.record(queued, started, size, !matches!(result, Ok(Ok(_))))
                    {
                        gamepad.flush(pads.take_activity());
                    }
                    if let Some(ordering) = &reliable_ordering {
                        ordering.completed.fetch_add(1, Ordering::AcqRel);
                    }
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
                                tracing::warn!("host OS blocked remote input");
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
        gamepad.flush(pads.take_activity());
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "media")]
    #[tokio::test]
    async fn sequenced_backfill_preserves_order_during_continuous_motion() {
        let input = Arc::new(std::sync::Mutex::new(
            crate::input::InputController::new().unwrap(),
        ));
        let sequenced_next = input.lock().unwrap().sequenced_next_shared();
        // One slot forces the reliable WebSocket copy to wait behind a
        // speculative UDP packet that arrived with a sequence gap.
        let (sender, mut reliable_receiver) = tokio::sync::mpsc::channel(1);
        let reliable = ReliableInputSender::new(sender);
        let (motion, receiver) = motion_channel();
        let stateless_input_injection = input.lock().unwrap().stateless_input_injection();
        let session = SessionInput {
            reliable: InputSender::Reliable(reliable.clone()),
            motion: InputSender::Motion(Box::new(motion)),
            gamepad: None,
            input: input.clone(),
            stateless_input_injection,
            sequenced_next: sequenced_next.clone(),
            revoked: Arc::new(AtomicBool::new(false)),
        };
        let mut motion_receiver = InputReceiver::Motion(Box::new(receiver));
        let packet = |sequence: u32| {
            let mut bytes = vec![BINARY_SEQUENCED_INPUT];
            bytes.extend_from_slice(&sequence.to_le_bytes());
            // Repeat clock ticks parse as keys but generate no native input.
            bytes.extend_from_slice(&[5, 2, b'a']);
            Bytes::from(bytes)
        };
        let first = packet(0);
        let second = packet(1);
        let third = packet(2);
        // Match the transport's fallback after a contended controller lock.
        {
            let _guard = input.lock().unwrap();
            assert!(!session.try_fast_reliable_input(&second));
        }
        session.send(second.clone(), true).await;
        let backfill = session.send(first.clone(), true);
        tokio::pin!(backfill);
        tokio::select! {
            biased;
            () = &mut backfill => panic!("backfill bypassed the full reliable queue"),
            _ = tokio::task::yield_now() => {}
        }

        let release = Bytes::from_static(&[12, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        session.send(release.clone(), false).await;
        let wheel = Bytes::from_static(&[4, 0, 0, 0, 0, 0, 0x40]);
        let mut release_delivered = false;
        let mut wheels = 0;
        for _ in 0..MOTION_LANE_COUNT {
            session
                .send(Bytes::from_static(&[14, 1, 0, 0, 0]), false)
                .await;
            session.send(wheel.clone(), false).await;
            for slot in 0..4 {
                for kind in [16, 17] {
                    for sublane in 0..2 {
                        session
                            .send(Bytes::from(vec![kind, slot, sublane]), false)
                            .await;
                    }
                }
            }
            let report = motion_receiver.recv().await.unwrap();
            release_delivered |= report == release;
            wheels += usize::from(report == wheel);
            assert!(!session.try_fast_reliable_input(&third));
            assert!(!session.is_duplicate_sequenced_input(&second));
        }
        assert!(release_delivered, "motion starved the gamepad release");
        assert_eq!(wheels, 1);

        // Receiving is not completion. A newer fast packet must still wait
        // while the first worker dispatch buffers sequence 1 behind the gap.
        assert_eq!(reliable_receiver.recv().await.unwrap(), second);
        assert!(!session.try_fast_reliable_input(&third));
        input
            .lock()
            .unwrap()
            .dispatch(&second, crate::input::InputLane::Reliable)
            .unwrap();
        assert_eq!(sequenced_next.load(Ordering::Acquire), 0);
        reliable.ordering.completed.fetch_add(1, Ordering::AcqRel);
        backfill.await;
        assert_eq!(reliable_receiver.recv().await.unwrap(), first);
        assert!(!session.try_fast_reliable_input(&third));
        input
            .lock()
            .unwrap()
            .dispatch(&first, crate::input::InputLane::Reliable)
            .unwrap();
        reliable.ordering.completed.fetch_add(1, Ordering::AcqRel);
        assert_eq!(sequenced_next.load(Ordering::Acquire), 2);
        assert!(session.is_duplicate_sequenced_input(&first));
        assert!(session.is_duplicate_sequenced_input(&second));
        // A copy admitted before the high-water mark advanced is also harmless.
        input
            .lock()
            .unwrap()
            .dispatch(&second, crate::input::InputLane::Reliable)
            .unwrap();
        assert_eq!(sequenced_next.load(Ordering::Acquire), 2);
        assert!(session.try_fast_reliable_input(&third));
        assert_eq!(sequenced_next.load(Ordering::Acquire), 3);
    }

    #[tokio::test]
    async fn continuous_pointer_and_wheel_cannot_starve_gamepad_release() {
        for feed_wheel in [false, true] {
            let (slots, receiver) = motion_channel();
            let mut receiver = InputReceiver::Motion(Box::new(receiver));
            // A sparse report with zero buttons releases the previously held pad.
            let release = Bytes::from_static(&[12, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            slots
                .gamepad
                .send(InputPacket::Gamepad(release.clone(), Instant::now()))
                .await
                .unwrap();
            let extended = Bytes::from_static(&[17, 3, 1]);
            slots.extended_gamepads[15]
                .send(Some(extended.clone()))
                .unwrap();
            let mut release_delivered = false;
            let mut extended_delivered = false;
            // Refill both high-rate producers before each dispatch, including all
            // coalesced extended lanes. No scheduler timing is needed to reproduce
            // the old biased-select starvation.
            for _ in 0..19 {
                slots.pointer.push_relative(1, 0);
                if feed_wheel {
                    slots
                        .wheel
                        .try_send(Bytes::from_static(&[4, 0, 0, 0, 0, 0]))
                        .unwrap();
                }
                for index in 0..15 {
                    slots.extended_gamepads[index]
                        .send(Some(Bytes::from_static(&[16, 0, 0])))
                        .unwrap();
                }
                let report = receiver.recv().await.unwrap();
                release_delivered |= report == release;
                extended_delivered |= report == extended;
            }
            assert!(
                release_delivered,
                "continuous motion starved the gamepad release"
            );
            assert!(
                extended_delivered,
                "continuous motion starved the last extended lane"
            );
        }
    }

    #[cfg(feature = "media")]
    fn assert_motion_fences_boundary(
        boundary: impl FnOnce(&mut crate::input::InputController) + Send + 'static,
    ) {
        assert_packet_fences_boundary(
            Bytes::from_static(&[14, 1, 0, 0, 0]),
            crate::input::test_injection::Event::MoveBy(1, 0),
            boundary,
        );
    }

    #[cfg(feature = "media")]
    fn assert_packet_fences_boundary(
        packet: Bytes,
        expected: crate::input::test_injection::Event,
        boundary: impl FnOnce(&mut crate::input::InputController) + Send + 'static,
    ) {
        use std::sync::{Mutex, mpsc};
        use std::time::Duration;

        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let (entered, waiting) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let paused = Mutex::new(paused);
        let blocked_event = expected.clone();
        let input = Arc::new(Mutex::new(
            crate::input::InputController::with_mock_injection(Arc::new(move |event| {
                if event == blocked_event {
                    entered.send(()).unwrap();
                    paused.lock().unwrap().recv().unwrap();
                }
                log.lock().unwrap().push(event);
            })),
        ));
        // Start with a held button so release-all exercises an actual edge.
        input
            .lock()
            .unwrap()
            .dispatch(&[3, 0x40, 0, 0, 0, 0], crate::input::InputLane::Reliable)
            .unwrap();
        events.lock().unwrap().clear();
        let moving = input.clone();
        let motion = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(dispatch_control(
                    &moving,
                    packet,
                    crate::input::InputLane::PointerMotion,
                    &Arc::new(AtomicBool::new(false)),
                ))
                .unwrap()
                .unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        let (started, starting) = mpsc::channel();
        let (finished, finishing) = mpsc::channel();
        let boundary = std::thread::spawn(move || {
            let mut input = input.lock().unwrap();
            started.send(()).unwrap();
            boundary(&mut input);
            finished.send(()).unwrap();
        });
        starting.recv_timeout(Duration::from_secs(5)).unwrap();
        let blocked = finishing.recv_timeout(Duration::from_millis(100)).is_err();
        resume.send(()).unwrap();
        motion.join().unwrap();
        boundary.join().unwrap();
        assert!(
            blocked,
            "boundary completed while admitted motion was blocked"
        );
        assert_eq!(events.lock().unwrap().first(), Some(&expected));
    }

    #[cfg(feature = "media")]
    #[test]
    fn admitted_motion_precedes_pointer_edges_and_positioning() {
        // Pointer-lock edges, positioned edges, and positioned wheel packets.
        for flags in [0x40, 0xc0, 0, 0x80] {
            assert_motion_fences_boundary(move |input| {
                input
                    .dispatch(
                        &[3, flags, 0xff, 0xff, 0xff, 0xff],
                        crate::input::InputLane::Reliable,
                    )
                    .unwrap();
            });
        }
        assert_motion_fences_boundary(|input| {
            input
                .dispatch(&[4, 0, 0, 0, 0, 0], crate::input::InputLane::PointerMotion)
                .unwrap();
        });
    }

    #[cfg(feature = "media")]
    #[test]
    fn admitted_motion_precedes_general_idle_and_revocation_releases() {
        assert_motion_fences_boundary(|input| input.release_all());
        assert_motion_fences_boundary(|input| {
            input.release_if_idle(std::time::Duration::ZERO, std::time::Duration::MAX)
        });
        assert_motion_fences_boundary(|input| input.revoke_input());
    }

    #[cfg(feature = "media")]
    #[test]
    fn admitted_absolute_motion_precedes_display_change_and_release() {
        use crate::input::test_injection::Event;
        for change_display in [false, true] {
            assert_packet_fences_boundary(
                Bytes::from_static(&[1, 0xff, 0xff, 0xff, 0xff]),
                Event::MoveTo(1919, 1079),
                move |input| {
                    if change_display {
                        input.select_mock_display();
                        assert_eq!(input.absolute_motion_target(1.0, 1.0), (4479, 1439));
                    } else {
                        input.release_all();
                    }
                },
            );
        }
    }

    #[cfg(feature = "media")]
    #[test]
    fn side_buttons_are_pressed_and_let_go_with_everything_else() {
        use crate::input::{InputLane, test_injection::Event};
        use enigo::{Button, Direction};
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = events.clone();
        let mut input =
            crate::input::InputController::with_mock_injection(Arc::new(move |event| {
                log.lock().unwrap().push(event)
            }));
        input
            .dispatch(&[3, 0x43, 0, 0, 0, 0], InputLane::Reliable)
            .unwrap();
        input
            .dispatch(&[3, 0x44, 0, 0, 0, 0], InputLane::Reliable)
            .unwrap();
        input
            .dispatch(&[3, 0xc4, 0, 0, 0, 0], InputLane::Reliable)
            .unwrap();
        input.release_all();
        assert_eq!(
            *events.lock().unwrap(),
            [
                Event::Button(Button::Back, Direction::Press),
                Event::Button(Button::Forward, Direction::Press),
                Event::Button(Button::Forward, Direction::Release),
                Event::Button(Button::Back, Direction::Release),
            ]
        );
    }

    #[cfg(feature = "media")]
    #[test]
    fn revocation_cancels_motion_waiting_at_injection_fence() {
        use std::sync::Mutex;
        use std::time::{Duration, Instant};

        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let input = Arc::new(Mutex::new(
            crate::input::InputController::with_mock_injection(Arc::new(move |event| {
                log.lock().unwrap().push(event)
            })),
        ));
        let fence = input.lock().unwrap().stateless_input_injection();
        let fence_owners = Arc::strong_count(&fence);
        let blocked = fence.lock().unwrap();
        let revoked = Arc::new(AtomicBool::new(false));
        let moving = input.clone();
        let worker_revoked = revoked.clone();
        let motion = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(dispatch_control(
                    &moving,
                    Bytes::from_static(&[14, 1, 0, 0, 0]),
                    crate::input::InputLane::PointerMotion,
                    &worker_revoked,
                ))
                .unwrap()
                .unwrap();
        });
        // Wait for dispatch to clone the fence while it owns the controller.
        // Polling the controller itself can force dispatch onto its fallback.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&fence) == fence_owners {
            assert!(
                Instant::now() < deadline,
                "motion never reached the injection fence"
            );
            std::thread::yield_now();
        }
        revoked.store(true, Ordering::Release);
        drop(blocked);
        motion.join().unwrap();
        assert!(events.lock().unwrap().is_empty());
    }

    #[test]
    fn fast_reliable_input_includes_only_self_contained_game_input() {
        for packet in [
            &[5, 0][..],
            &[13, 1][..],
            // Pointer-lock left/right/middle press and release.
            &[3, 0x40, 0, 0, 0, 0][..],
            &[3, 0xc1, 0, 0, 0, 0][..],
            &[3, 0x42, 0, 0, 0, 0][..],
            // Back and forward.
            &[3, 0x43, 0, 0, 0, 0][..],
            &[3, 0xc4, 0, 0, 0, 0][..],
            // Pointer-lock wheel input carries only deltas and scrolls at the
            // current cursor position.
            &[4, 0, 0, 0, 0, 0, 0x40][..],
            &[20, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0x40][..],
        ] {
            assert!(is_fast_reliable_input(packet), "packet {packet:x?}");
        }
        for packet in [
            // Positioned clicks are not self-contained pointer-lock clicks.
            &[3, 0x00, 0, 0, 0, 0][..],
            &[3, 0x80, 0, 0, 0, 0][..],
            // Reserved flags, invalid buttons, truncation, and other input kinds.
            &[3, 0x48, 0, 0, 0, 0][..],
            &[3, 0x45, 0, 0, 0, 0][..],
            &[3, 0x40, 0, 0, 0][..],
            &[1, 0, 0, 0, 0][..],
            &[14, 1, 0, 0, 0][..],
            // Legacy positioned wheel input, missing/extra wheel bytes, and
            // malformed compact delta lengths are not self-contained.
            &[4, 0, 0, 0, 0, 0][..],
            &[4, 0, 0, 0, 0, 0, 0][..],
            &[4, 0, 0, 0, 0, 1, 0x40][..],
            &[4, 0, 0, 0, 0, 0x90, 0, 0x40][..],
        ] {
            assert!(!is_fast_reliable_input(packet), "packet {packet:x?}");
        }
    }

    #[test]
    fn sequenced_text_stays_off_low_latency_lane() {
        assert!(is_low_latency_input(&[
            BINARY_SEQUENCED_INPUT,
            0,
            0,
            0,
            0,
            5,
            0
        ]));
        for kind in [3, 4, 7, 13] {
            assert!(is_low_latency_input(&[
                BINARY_SEQUENCED_INPUT,
                0,
                0,
                0,
                0,
                kind,
                0
            ]));
        }
        assert!(!is_low_latency_input(&[
            BINARY_SEQUENCED_INPUT,
            0,
            0,
            0,
            0,
            6,
            0,
            0
        ]));
    }

    #[tokio::test]
    async fn cancelling_backpressured_reliable_admission_preserves_fast_path() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let reliable = ReliableInputSender::new(sender);
        let sender = InputSender::Reliable(reliable.clone());
        assert_eq!(
            admit_input_message(&sender, Bytes::from_static(&[5, 1])).await,
            InputAdmission::Accepted
        );
        {
            let pending = admit_input_message(&sender, Bytes::from_static(&[5, 0]));
            tokio::pin!(pending);
            tokio::select! {
                biased;
                result = &mut pending => panic!("full queue admitted {result:?}"),
                _ = tokio::task::yield_now() => {}
            }
            // Drop the polled future while it is waiting for capacity.
        }
        assert_eq!(receiver.recv().await.unwrap().as_ref(), &[5, 1]);
        reliable.ordering.completed.fetch_add(1, Ordering::AcqRel);
        assert!(receiver.try_recv().is_err());
        assert!(reliable.is_idle());
        assert_eq!(
            admit_input_message(&sender, Bytes::from_static(&[5, 0])).await,
            InputAdmission::Accepted
        );
        assert_eq!(receiver.recv().await.unwrap().as_ref(), &[5, 0]);
        reliable.ordering.completed.fetch_add(1, Ordering::AcqRel);
        assert!(reliable.is_idle());
        drop(receiver);
        assert_eq!(
            admit_input_message(&sender, Bytes::from_static(&[5, 1])).await,
            InputAdmission::Closed
        );
        assert_eq!(reliable.ordering.admitted.load(Ordering::Acquire), 2);
    }

    #[tokio::test]
    async fn reliable_fast_path_waits_for_queued_and_executing_input() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
        let reliable = ReliableInputSender::new(sender);
        let sender = InputSender::Reliable(reliable.clone());
        assert!(reliable.is_idle());
        for packet in [&[5, 1][..], &[5, 0][..]] {
            assert_eq!(
                admit_input_message(&sender, Bytes::copy_from_slice(packet)).await,
                InputAdmission::Accepted
            );
        }
        assert!(!reliable.is_idle());
        for packet in [&[5, 1][..], &[5, 0][..]] {
            assert_eq!(receiver.recv().await.unwrap().as_ref(), packet);
            // Receiving the last queued packet does not complete its dispatch.
            assert!(!reliable.is_idle());
            reliable.ordering.completed.fetch_add(1, Ordering::AcqRel);
        }
        assert!(reliable.is_idle());
        drop(receiver);
        assert!(!reliable.is_idle());
    }

    async fn assert_fallback_delivers_both_lanes(
        spawn_thread: impl FnOnce(
            Box<dyn FnOnce() + Send>,
        ) -> std::io::Result<std::thread::JoinHandle<()>>,
        build_runtime: impl FnOnce() -> std::io::Result<tokio::runtime::Runtime> + Send + 'static,
    ) {
        let (reliable, receiver) = tokio::sync::mpsc::channel(2);
        let reliable = InputSender::Reliable(ReliableInputSender::new(reliable));
        let (motion, motion_receiver) = motion_channel();
        let motion = InputSender::Motion(Box::new(motion));
        let (shutdown, shutdown_rx) = tokio::sync::watch::channel(false);
        let (delivered, mut deliveries) = tokio::sync::mpsc::unbounded_channel();
        let tasks = start_input_workers_with(
            move || {
                [
                    InputReceiver::Reliable(receiver),
                    InputReceiver::Motion(Box::new(motion_receiver)),
                ]
                .into_iter()
                .enumerate()
                .map(|(lane, mut receiver)| {
                    let delivered = delivered.clone();
                    let mut shutdown = shutdown_rx.clone();
                    tokio::spawn(async move {
                        loop {
                            tokio::select! {
                                _ = shutdown.changed() => break,
                                bytes = receiver.recv() => {
                                    let Some(bytes) = bytes else { break; };
                                    delivered.send((lane, bytes)).unwrap();
                                }
                            }
                        }
                    })
                })
                .collect()
            },
            spawn_thread,
            build_runtime,
        );
        // Fallback handles belong to the session, just like its other tasks.
        assert_eq!(tasks.len(), 2);
        for (sender, packet) in [
            (&reliable, Bytes::from_static(&[5, 1])),
            (&reliable, Bytes::from_static(&[5, 0])),
            (&motion, Bytes::from_static(&[14, 10, 0, 20, 0])),
        ] {
            assert_eq!(
                admit_input_message(sender, packet).await,
                InputAdmission::Accepted
            );
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut keys = Vec::new();
            let mut motions = Vec::new();
            for _ in 0..3 {
                let (lane, bytes) = deliveries.recv().await.unwrap();
                if lane == 0 {
                    keys.push(bytes);
                } else {
                    motions.push(bytes);
                }
            }
            assert_eq!(
                keys,
                [Bytes::from_static(&[5, 1]), Bytes::from_static(&[5, 0])]
            );
            assert_eq!(motions, [Bytes::from_static(&[14, 10, 0, 20, 0])]);
            shutdown.send(true).unwrap();
            for task in tasks {
                task.await.unwrap();
            }
            assert!(deliveries.recv().await.is_none());
        })
        .await
        .unwrap();
        let InputSender::Reliable(reliable) = reliable else {
            unreachable!()
        };
        assert!(reliable.sender.is_closed());
        let InputSender::Motion(motion) = motion else {
            unreachable!()
        };
        assert!(motion.gamepad.is_closed());
    }

    #[tokio::test]
    async fn thread_start_failure_falls_back_without_losing_input() {
        assert_fallback_delivers_both_lanes(
            |_| Err(std::io::Error::other("thread spawn failed")),
            || panic!("runtime builder called after failed thread spawn"),
        )
        .await;
    }

    #[tokio::test]
    async fn runtime_start_failure_falls_back_without_losing_input() {
        assert_fallback_delivers_both_lanes(
            |thread| std::thread::Builder::new().spawn(thread),
            || Err(std::io::Error::other("runtime startup failed")),
        )
        .await;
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
    #[tokio::test]
    async fn bounds_control_queue_memory_and_work() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let sender = InputSender::Reliable(ReliableInputSender::new(sender));
        assert_eq!(
            admit_input_message(&sender, Bytes::from(vec![0; MAX_CONTROL_MESSAGE_BYTES])).await,
            InputAdmission::Accepted
        );
        let pending = admit_input_message(&sender, Bytes::from_static(&[1]));
        tokio::pin!(pending);
        tokio::select! {
            biased;
            admission = &mut pending => panic!("full control queue unexpectedly admitted {admission:?}"),
            _ = tokio::task::yield_now() => {}
        }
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
        let sender = InputSender::Reliable(ReliableInputSender::new(sender));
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
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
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
    #[tokio::test]
    async fn wheel_events_are_not_coalesced_away() {
        let (sender, receiver) = motion_channel();
        let sender = InputSender::Motion(Box::new(sender));
        let mut receiver = InputReceiver::Motion(Box::new(receiver));
        let wheel_a = Bytes::from_static(&[4, 0, 0, 0, 0, 0x20, 0x40, 0x49, 0x40]);
        let wheel_b = Bytes::from_static(&[4, 0, 0, 0, 0, 0x20, 0x40, 0x59, 0x40]);
        for packet in [&wheel_a, &wheel_b] {
            assert_eq!(
                admit_input_message(&sender, packet.clone()).await,
                InputAdmission::Accepted
            );
        }
        assert_eq!(receiver.recv().await.unwrap(), wheel_a);
        assert_eq!(receiver.recv().await.unwrap(), wheel_b);
    }

    #[tokio::test]
    async fn wheel_events_do_not_clear_relative_pointer_motion() {
        let (sender, receiver) = motion_channel();
        let sender = InputSender::Motion(Box::new(sender));
        let mut receiver = InputReceiver::Motion(Box::new(receiver));
        let relative = Bytes::from_static(&[14, 10, 0, 20, 0]);
        let wheel = Bytes::from_static(&[4, 0, 0, 0, 0, 0x20, 0x40, 0x49, 0x40]);
        for packet in [&relative, &wheel] {
            assert_eq!(
                admit_input_message(&sender, packet.clone()).await,
                InputAdmission::Accepted
            );
        }
        let mut delivered = vec![
            receiver.recv().await.unwrap().to_vec(),
            receiver.recv().await.unwrap().to_vec(),
        ];
        delivered.sort();
        let mut expected = vec![relative.to_vec(), wheel.to_vec()];
        expected.sort();
        assert_eq!(delivered, expected);
        tokio::select! {
            biased;
            extra = receiver.recv() => panic!("unexpected extra motion input: {extra:?}"),
            _ = tokio::task::yield_now() => {}
        }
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
    async fn absolute_pointer_discards_older_relative_motion() {
        let (sender, receiver) = motion_channel();
        let sender = InputSender::Motion(Box::new(sender));
        let mut receiver = InputReceiver::Motion(Box::new(receiver));
        for report in [
            Bytes::from_static(&[14, 10, 0, 20, 0]),
            Bytes::from_static(&[1, 100, 0, 200, 0]),
        ] {
            assert_eq!(
                admit_input_message(&sender, report).await,
                InputAdmission::Accepted
            );
        }
        assert_eq!(
            receiver.recv().await.unwrap(),
            Bytes::from_static(&[1, 100, 0, 200, 0])
        );
        tokio::select! {
            biased;
            extra = receiver.recv() => panic!("stale relative motion after absolute move: {extra:?}"),
            _ = tokio::task::yield_now() => {}
        }
    }
    #[tokio::test]
    async fn absolute_pointer_precedes_newer_relative_motion() {
        let (sender, receiver) = motion_channel();
        let sender = InputSender::Motion(Box::new(sender));
        let mut receiver = InputReceiver::Motion(Box::new(receiver));
        let absolute = Bytes::from_static(&[1, 100, 0, 200, 0]);
        let relative = Bytes::from_static(&[14, 10, 0, 20, 0]);
        for report in [&absolute, &relative] {
            assert_eq!(
                admit_input_message(&sender, report.clone()).await,
                InputAdmission::Accepted
            );
        }
        assert_eq!(receiver.recv().await.unwrap(), absolute);
        assert_eq!(receiver.recv().await.unwrap(), relative);
    }
    #[tokio::test]
    async fn relative_pointer_deltas_sum_when_coalesced() {
        let (sender, receiver) = motion_channel();
        let sender = InputSender::Motion(Box::new(sender));
        let mut receiver = InputReceiver::Motion(Box::new(receiver));
        let rel = |dx: i16, dy: i16| {
            let x = dx.to_le_bytes();
            let y = dy.to_le_bytes();
            Bytes::copy_from_slice(&[14, x[0], x[1], y[0], y[1]])
        };
        for packet in [rel(10, -5), rel(20, 15), rel(-4, 2)] {
            assert_eq!(
                admit_input_message(&sender, packet).await,
                InputAdmission::Accepted
            );
        }
        assert_eq!(receiver.recv().await.unwrap(), rel(26, 12));

        // Cancelling deltas must not emit a zero packet.
        assert_eq!(
            admit_input_message(&sender, rel(15, -8)).await,
            InputAdmission::Accepted
        );
        assert_eq!(
            admit_input_message(&sender, rel(-15, 8)).await,
            InputAdmission::Accepted
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), receiver.recv())
                .await
                .is_err()
        );

        // Overflowing i16::MAX splits cleanly across steps without losing delta.
        assert_eq!(
            admit_input_message(&sender, rel(30_000, 0)).await,
            InputAdmission::Accepted
        );
        assert_eq!(
            admit_input_message(&sender, rel(10_000, 0)).await,
            InputAdmission::Accepted
        );
        assert_eq!(receiver.recv().await.unwrap(), rel(i16::MAX, 0));
        assert_eq!(receiver.recv().await.unwrap(), rel(7_233, 0));
    }
    #[test]
    fn pointer_drain_orders_interleaved_producers() {
        let (sender, receiver) = motion_channel();
        let absolute = Bytes::from_static(&[1, 100, 0, 200, 0]);
        let relative = Bytes::from_static(&[14, 10, 0, 20, 0]);
        // The consumer has selected a pointer wake but has not locked the state.
        // Two producers then publish an absolute move followed by a delta.
        sender.pointer.push_relative(5, 6);
        std::thread::scope(|scope| {
            let (published, wait) = std::sync::mpsc::channel();
            let sender = &sender;
            let absolute = &absolute;
            let absolute_producer = scope.spawn(move || {
                sender.pointer.send_absolute(absolute.clone());
                published.send(()).unwrap();
            });
            let relative_producer = scope.spawn(move || {
                wait.recv().unwrap();
                sender.pointer.push_relative(10, 20);
            });
            absolute_producer.join().unwrap();
            relative_producer.join().unwrap();
        });
        assert_eq!(
            receiver.pointer.take_step().map(InputPacket::into_bytes),
            Some(absolute)
        );
        assert_eq!(
            receiver.pointer.take_step().map(InputPacket::into_bytes),
            Some(relative)
        );
        assert_eq!(receiver.pointer.take_step(), None);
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
        tokio::select! {
            biased;
            extra = receiver.recv() => panic!("unexpected extra extended gamepad message: {extra:?}"),
            _ = tokio::task::yield_now() => {}
        }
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
        // Drain every buffered message: 1 coalesced pointer report plus all
        // queued gamepad reports. InputReceiver::recv selects across lanes
        // without fixed priority, so pointer and gamepad delivery can
        // interleave arbitrarily while each lane preserves its own semantics.
        let mut pointers = Vec::new();
        let mut gamepads = Vec::new();
        for _ in 0..=GAMEPAD_QUEUE_CAPACITY {
            let message = receiver.recv().await.unwrap().to_vec();
            match message.first().copied() {
                Some(1) => pointers.push(message),
                Some(2) => gamepads.push(message),
                other => panic!("unexpected wire kind {other:?}"),
            }
        }
        assert_eq!(pointers, vec![pointer(GAMEPAD_QUEUE_CAPACITY as u32)]);
        let expected_gamepads: Vec<_> = (1_u32..=GAMEPAD_QUEUE_CAPACITY as u32)
            .map(gamepad)
            .collect();
        assert_eq!(gamepads, expected_gamepads);
        tokio::select! {
            biased;
            extra = receiver.recv() => panic!("unexpected extra motion message: {extra:?}"),
            _ = tokio::task::yield_now() => {}
        }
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
            delivered.push(receiver.recv().await.unwrap().into_bytes());
        }
        delivered.sort();
        let mut expected = vec![touch0, touch1, gyro, accel];
        expected.sort();
        assert_eq!(delivered, expected);
    }

    #[tokio::test]
    async fn udp_pointer_motion_uses_inline_zero_alloc_packet() {
        let mut queues = TestUdpQueues::new();
        let rel = [14u8, 5, 0, 0xfd, 0xff]; // dx=+5, dy=-3
        assert!(queues.sender.admit(&rel).await);
        match queues.motion.recv().await.unwrap() {
            InputPacket::Inline5(arr) => assert_eq!(arr, rel),
            _ => panic!("expected zero-alloc Inline5 for relative mouse"),
        }

        let abs = [1u8, 0x00, 0x80, 0x00, 0x40];
        assert!(queues.sender.admit(&abs).await);
        match queues.motion.recv().await.unwrap() {
            InputPacket::Inline5(arr) => assert_eq!(arr, abs),
            _ => panic!("expected zero-alloc Inline5 for absolute mouse"),
        }
    }

    #[tokio::test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media benchmark_agent_1000hz_pointer_zero_alloc -- --ignored --nocapture --test-threads=1"]
    async fn benchmark_agent_1000hz_pointer_zero_alloc() {
        const EVENTS: usize = 50_000;
        let rel = [14u8, 3, 0, 0xfe, 0xff];

        // Baseline: simulate old heap Bytes::copy_from_slice on admit + take_step
        let (sender_old, receiver_old) = motion_channel();
        let sender_old = InputSender::Motion(Box::new(sender_old));
        let t_old = std::time::Instant::now();
        let mut old_sum = 0i64;
        for _ in 0..EVENTS {
            let admitted = Bytes::copy_from_slice(&rel);
            assert_eq!(
                admit_input_message(&sender_old, admitted).await,
                InputAdmission::Accepted
            );
            let step = receiver_old.pointer.take_step().unwrap().into_bytes();
            let (dx, dy) = parse_relative_pointer_delta(&step).unwrap();
            old_sum += i64::from(std::hint::black_box(dx + dy));
        }
        let old_ms = t_old.elapsed().as_secs_f64() * 1000.0;

        // Candidate: zero-alloc UdpInputSender::admit -> Inline5 -> take_step -> Inline5
        let mut queues = TestUdpQueues::new();
        let t_new = std::time::Instant::now();
        let mut new_sum = 0i64;
        for _ in 0..EVENTS {
            assert!(queues.sender.admit(&rel).await);
            let step = queues.motion.recv().await.unwrap();
            let (dx, dy) = parse_relative_pointer_delta(&step).unwrap();
            new_sum += i64::from(std::hint::black_box(dx + dy));
        }
        let new_ms = t_new.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(old_sum, new_sum);

        eprintln!(
            "[agent-1000hz-pointer] {EVENTS} 1000Hz relative mouse events: heap_bytes={old_ms:.3}ms inline5_zero_alloc={new_ms:.3}ms speedup={:.2}x (100k -> 0 heap allocs)",
            old_ms / new_ms.max(1e-6),
        );
    }

    #[cfg(feature = "media")]
    #[tokio::test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media benchmark_gamepad_dispatch_latency -- --ignored --nocapture --test-threads=1"]
    async fn benchmark_gamepad_dispatch_latency() {
        use std::sync::Mutex;
        use std::time::{Duration, Instant};

        fn sparse_pad(seq: u8, buttons: u16, lx: i16) -> Vec<u8> {
            let mut pkt = vec![12u8, seq, 0x01]; // kind=12 sparse, seq, slot 0
            let mut fields = 0u8;
            if buttons != 0 {
                fields |= 1;
            }
            if lx != 0 {
                fields |= 8;
            }
            pkt.push(fields);
            if buttons != 0 {
                let mut v = u32::from(buttons);
                while v >= 0x80 {
                    pkt.push((v as u8 & 0x7f) | 0x80);
                    v >>= 7;
                }
                pkt.push(v as u8);
            }
            if lx != 0 {
                pkt.extend_from_slice(&lx.to_le_bytes());
            }
            pkt
        }

        fn percentile_us(samples: &mut [u64], pct: f64) -> u64 {
            samples.sort_unstable();
            let idx = ((samples.len() as f64 - 1.0) * pct).round() as usize;
            samples[idx.min(samples.len() - 1)]
        }

        let input = Arc::new(Mutex::new(crate::input::InputController::new().unwrap()));
        let (tx_done, mut rx_done) = tokio::sync::mpsc::unbounded_channel::<(u16, i16, Instant)>();
        let stall_us = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let stall_us_cb = stall_us.clone();
        input.lock().unwrap().install_test_gamepad_sink(
            0,
            Arc::new(move |buttons, lx| {
                let sleep = stall_us_cb.load(Ordering::Relaxed);
                if sleep > 0 {
                    std::thread::sleep(Duration::from_micros(sleep));
                }
                let _ = tx_done.send((buttons, lx, Instant::now()));
            }),
        );

        let (display, _) = tokio::sync::watch::channel(String::new());
        let (_fb_tx, fb_rx) = tokio::sync::watch::channel(None);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let revoked = Arc::new(AtomicBool::new(false));
        let (session, tasks) =
            SessionInput::start(input.clone(), display, fb_rx, shutdown_rx, revoked);
        let udp = session.udp_sender();

        // Warmup with a full baseline
        let mut full = [0u8; 16];
        full[0] = 2;
        full[1] = 1;
        full[2] = 0x01;
        assert!(udp.admit(&full).await);
        let _ = rx_done.recv().await.unwrap();

        // 1. Uncontended 500-event latency (admit -> backend update)
        let mut seq = 2u8;
        let mut uncontended_us = Vec::with_capacity(500);
        for i in 0..500u16 {
            let btn = if i % 2 == 0 { 0x1000 } else { 0 };
            let pkt = sparse_pad(seq, btn, i as i16);
            seq = seq.wrapping_add(1);
            let t0 = Instant::now();
            assert!(udp.admit(&pkt).await);
            let (_, _, t1) = rx_done.recv().await.unwrap();
            uncontended_us.push(t1.saturating_duration_since(t0).as_micros() as u64);
        }
        let u_p50 = percentile_us(&mut uncontended_us, 0.50);
        let u_p95 = percentile_us(&mut uncontended_us, 0.95);
        let u_max = *uncontended_us.last().unwrap();

        // 2. Contended: hold Mutex<InputController> for 15ms while sending 10 gamepad presses
        let input_hold = input.clone();
        let holder = std::thread::spawn(move || {
            let _guard = input_hold.lock().unwrap();
            std::thread::sleep(Duration::from_millis(15));
        });
        std::thread::sleep(Duration::from_millis(2)); // ensure lock is held
        let mut contended_us = Vec::with_capacity(10);
        for i in 0..10u16 {
            let btn = if i % 2 == 0 { 0x2000 } else { 0 };
            let pkt = sparse_pad(seq, btn, (1000 + i) as i16);
            seq = seq.wrapping_add(1);
            let t0 = Instant::now();
            assert!(udp.admit(&pkt).await);
            let (_, _, t1) = rx_done.recv().await.unwrap();
            contended_us.push(t1.saturating_duration_since(t0).as_micros() as u64);
        }
        holder.join().unwrap();
        let c_p50 = percentile_us(&mut contended_us, 0.50);
        let c_max = *contended_us.last().unwrap();

        // 3. ViGEmBus 2ms hiccup + 20 analog stick updates + press + release
        stall_us.store(2_000, Ordering::Relaxed);
        let trigger = sparse_pad(seq, 0, 2000);
        seq = seq.wrapping_add(1);
        assert!(udp.admit(&trigger).await);
        // Immediately fire 20 analog-only stick moves (same buttons=0), then press(0x1000), then release(0)
        for i in 1..=20i16 {
            let pkt = sparse_pad(seq, 0, 2000 + i);
            seq = seq.wrapping_add(1);
            assert!(udp.admit(&pkt).await);
        }
        let press = sparse_pad(seq, 0x1000, 2021);
        seq = seq.wrapping_add(1);
        assert!(udp.admit(&press).await);
        let release = sparse_pad(seq, 0, 2022);
        let t_rel = Instant::now();
        assert!(udp.admit(&release).await);

        let mut total_updates = 0usize;
        let mut saw_press = false;
        let mut release_latency_us = 0u64;
        while let Some((btn, lx, t1)) = rx_done.recv().await {
            total_updates += 1;
            if btn == 0x1000 {
                saw_press = true;
            }
            if lx == 2022 {
                release_latency_us = t1.saturating_duration_since(t_rel).as_micros() as u64;
                break;
            }
        }
        assert!(saw_press, "button press edge must never be coalesced away");

        let _ = shutdown_tx.send(true);
        for task in tasks {
            let _ = task.await;
        }

        eprintln!(
            "[bench-gamepad] uncontended: p50={u_p50}us p95={u_p95}us max={u_max}us | contended(15ms InputController lock): p50={c_p50}us max={c_max}us | 2ms-stall+20-analog+press+release: updates={total_updates} release_lat={release_latency_us}us"
        );
    }

    #[cfg(feature = "media")]
    #[tokio::test]
    async fn dedicated_gamepad_lane_dispatches_while_input_controller_locked() {
        use std::sync::Mutex;
        use std::time::Duration;

        let input = Arc::new(Mutex::new(crate::input::InputController::new().unwrap()));
        let (tx_done, mut rx_done) = tokio::sync::mpsc::unbounded_channel::<(u16, i16)>();
        input.lock().unwrap().install_test_gamepad_sink(
            0,
            Arc::new(move |buttons, lx| {
                let _ = tx_done.send((buttons, lx));
            }),
        );

        let (display, _) = tokio::sync::watch::channel(String::new());
        let (_fb_tx, fb_rx) = tokio::sync::watch::channel(None);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let revoked = Arc::new(AtomicBool::new(false));
        let (session, tasks) =
            SessionInput::start(input.clone(), display, fb_rx, shutdown_rx, revoked);
        let udp = session.udp_sender();

        // Hold Mutex<InputController> on another OS thread for the entire gamepad dispatch.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (unlock_tx, unlock_rx) = std::sync::mpsc::channel();
        let hold_input = input.clone();
        let holder = std::thread::spawn(move || {
            let _guard = hold_input.lock().unwrap();
            let _ = locked_tx.send(());
            let _ = unlock_rx.recv();
        });
        locked_rx.recv().unwrap();
        let mut full = [0u8; 16];
        full[0] = 2;
        full[1] = 1;
        full[2] = 0x01;
        full[3..5].copy_from_slice(&0x1000u16.to_le_bytes());
        assert!(udp.admit(&full).await);
        let (buttons, _) = tokio::time::timeout(Duration::from_secs(1), rx_done.recv())
            .await
            .expect("gamepad must not block on Mutex<InputController>")
            .unwrap();
        assert_eq!(buttons, 0x1000);
        let _ = unlock_tx.send(());
        holder.join().unwrap();

        let _ = shutdown_tx.send(true);
        for task in tasks {
            let _ = task.await;
        }
    }

    #[cfg(feature = "media")]
    #[tokio::test]
    async fn gamepad_mailbox_coalesces_analog_only_and_preserves_button_edges_and_ds4_flags() {
        let sender = GamepadSender::new();
        let sparse = |seq: u8, buttons: u16, lx: i16, ds4_flags: Option<u8>| {
            let mut pkt = vec![12u8, seq, 0x01];
            let mut fields = 0u8;
            if buttons != 0 {
                fields |= 1;
            }
            if lx != 0 {
                fields |= 8;
            }
            if ds4_flags.is_some() {
                fields |= 128;
            }
            pkt.push(fields);
            if buttons != 0 {
                let mut v = u32::from(buttons);
                while v >= 0x80 {
                    pkt.push((v as u8 & 0x7f) | 0x80);
                    v >>= 7;
                }
                pkt.push(v as u8);
            }
            if lx != 0 {
                pkt.extend_from_slice(&lx.to_le_bytes());
            }
            if let Some(flags) = ds4_flags {
                pkt.push(flags);
            }
            pkt
        };

        // 3 analog-only stick updates coalesce into 1 latest frame.
        assert!(sender.push(&[2, 0, 0], true).await);
        sender.shared.0.lock().unwrap().pop_next().unwrap();
        assert!(sender.push(&sparse(1, 0, 100, None), false).await);
        assert!(sender.push(&sparse(2, 0, 200, None), false).await);
        assert!(sender.push(&sparse(3, 0, 300, None), false).await);
        // Button press, DualSense touchpad/PS flag edge, and release all stay distinct.
        assert!(sender.push(&sparse(4, 0x1000, 300, None), false).await);
        assert!(
            sender
                .push(&sparse(5, 0x1000, 300, Some(0x01)), false)
                .await
        );
        assert!(sender.push(&sparse(6, 0, 300, None), false).await);
        // A delayed pre-press packet must not displace the queued release.
        assert!(sender.push(&sparse(3, 0, 300, None), false).await);

        let mut mailbox = sender.shared.0.lock().unwrap();
        let mut seqs = Vec::new();
        while let Some(item) = mailbox.pop_next() {
            seqs.push(item.packet.as_slice()[1]);
        }
        assert_eq!(seqs, vec![3, 4, 5, 6]);
    }

    #[cfg(feature = "media")]
    #[tokio::test]
    async fn gamepad_mailbox_preserves_order_and_wakes_blocked_senders_on_shutdown() {
        let sender = GamepadSender::new();
        for seq in 0..GAMEPAD_QUEUE_CAPACITY as u8 {
            assert!(sender.push(&[2, seq, 0], true).await);
        }
        let pending = sender.push(&[12, 32, 1, 0], false);
        tokio::pin!(pending);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut pending)
                .await
                .is_err()
        );
        let first = sender.shared.0.lock().unwrap().pop_next().unwrap();
        assert_eq!(first.packet.as_slice(), &[2, 0, 0]);
        drop(first);
        assert!(pending.await);
        let blocked = sender.push(&[2, 33, 0], true);
        tokio::pin!(blocked);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut blocked)
                .await
                .is_err()
        );
        sender.shutdown();
        assert!(!blocked.await);
    }

    #[cfg(feature = "media")]
    #[tokio::test]
    async fn gamepad_mailbox_keeps_release_after_loss_at_sequence_boundary() {
        let sender = GamepadSender::new();
        let pads = crate::gamepad::SharedGamepads::default();
        let (tx, mut reports) = tokio::sync::mpsc::unbounded_channel();
        pads.install_test_sink(0, Arc::new(move |buttons, _| tx.send(buttons).unwrap()));

        let mut press = [0u8; 16];
        press[0] = 2;
        press[2] = 1;
        press[4] = 0x10;
        assert!(sender.push(&press, true).await);
        // After losing 1..126, release 127 is still newer than the press.
        // The retry at 128 is only valid once 127 has been dispatched.
        for seq in [127, 128] {
            assert!(sender.push(&[12, seq, 1, 0], false).await);
        }
        let mut mailbox = sender.shared.0.lock().unwrap();
        while let Some(item) = mailbox.pop_next() {
            pads.dispatch_bytes_at(item.packet.as_slice(), item.lane, Instant::now())
                .unwrap();
        }
        assert_eq!(reports.try_recv(), Ok(0x1000));
        assert_eq!(reports.try_recv(), Ok(0));
    }

    #[cfg(feature = "media")]
    #[tokio::test]
    async fn gamepad_lane_retries_a_refused_press_without_another_report() {
        let mut press = [0u8; 16];
        press[0] = 2;
        press[2] = 1;
        press[4] = 0x10;
        // A press expires after 5 ms by design. Streaming keeps timers fast
        // enough, but a busy test machine can wake the worker later than that.
        let mut retried = None;
        for _ in 0..50 {
            let pads = crate::gamepad::SharedGamepads::default();
            let refuse = Arc::new(AtomicBool::new(true));
            let (tx, mut reports) = tokio::sync::mpsc::unbounded_channel();
            pads.install_test_driver(
                0,
                Arc::new(move |buttons| {
                    let took = !refuse.swap(false, Ordering::AcqRel);
                    if took {
                        let _ = tx.send(buttons);
                    }
                    took
                }),
            );
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            let (sender, watcher) =
                spawn_gamepad_lane(pads.clone(), shutdown_rx, Arc::new(AtomicBool::new(false)))
                    .unwrap();
            assert!(sender.push(&press, true).await);
            let wait = std::time::Duration::from_millis(100);
            if let Ok(delivered) = tokio::time::timeout(wait, reports.recv()).await {
                assert_eq!(delivered, Some(0x1000));
                retried = Some((pads, sender, shutdown_tx, watcher));
                break;
            }
            let _ = shutdown_tx.send(true);
            watcher.await.unwrap();
        }
        let (pads, sender, shutdown_tx, watcher) =
            retried.expect("the refused press waited for another report");

        // A pad that nobody reads must not block shutdown.
        pads.install_test_driver(0, Arc::new(|_| false));
        press[1] = 1;
        assert!(sender.push(&press, true).await);
        let _ = shutdown_tx.send(true);
        tokio::time::timeout(std::time::Duration::from_secs(2), watcher)
            .await
            .expect("a refused report blocked shutdown")
            .unwrap();
    }

    #[cfg(feature = "media")]
    #[tokio::test]
    async fn gamepad_mailbox_preserves_sequence_progress_across_wrap() {
        let sender = GamepadSender::new();
        assert!(sender.push(&[2, 249, 0], true).await);
        sender.shared.0.lock().unwrap().pop_next().unwrap();
        for seq in 250..550u16 {
            assert!(sender.push(&[12, seq as u8, 1, 0], false).await);
        }
        let mut mailbox = sender.shared.0.lock().unwrap();
        let mut last = 249u8;
        while let Some(item) = mailbox.pop_next() {
            let seq = item.packet.as_slice()[1];
            assert!((1..=64).contains(&seq.wrapping_sub(last)));
            last = seq;
        }
        assert_eq!(last, 549u16 as u8);
    }

    #[cfg(feature = "media")]
    #[tokio::test]
    async fn send_udp_matches_udp_sender_routing_and_validation() {
        let input = Arc::new(std::sync::Mutex::new(
            crate::input::InputController::new().unwrap(),
        ));
        let sequenced_next = input.lock().unwrap().sequenced_next_shared();
        let (reliable_tx, mut reliable_rx) = tokio::sync::mpsc::channel(8);
        let (motion_tx, motion_rx) = motion_channel();
        let stateless_input_injection = input.lock().unwrap().stateless_input_injection();
        let session = SessionInput {
            reliable: InputSender::Reliable(ReliableInputSender::new(reliable_tx)),
            motion: InputSender::Motion(Box::new(motion_tx)),
            gamepad: None,
            input,
            stateless_input_injection,
            sequenced_next,
            revoked: Arc::new(AtomicBool::new(false)),
        };
        let mut motion_rx = InputReceiver::Motion(Box::new(motion_rx));

        // Invalid/truncated UDP input must be rejected.
        assert!(!session.send_udp(&[0]).await);
        assert!(!session.send_udp(&[14, 1, 0]).await);
        // Valid relative pointer motion routes to the motion lane.
        assert!(session.send_udp(&[14, 5, 0, 0xfb, 0xff]).await);
        assert_eq!(
            motion_rx.recv().await.unwrap().as_slice(),
            &[14, 5, 0, 0xfb, 0xff]
        );
        // Valid reliable UDP input (release-all) routes to the reliable lane.
        assert!(session.send_udp(&[7]).await);
        assert_eq!(reliable_rx.recv().await.unwrap().as_ref(), &[7]);
        // Revoked session rejects further UDP input.
        session.revoked.store(true, Ordering::Release);
        assert!(!session.send_udp(&[14, 1, 0, 0, 0]).await);
    }

    #[cfg(feature = "media")]
    #[tokio::test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media benchmark_udp_input_admission_no_clone -- --ignored --nocapture --test-threads=1"]
    async fn benchmark_udp_input_admission_no_clone() {
        const EVENTS: usize = 100_000;
        let rel = [14u8, 3, 0, 0xfe, 0xff];

        let input = Arc::new(std::sync::Mutex::new(
            crate::input::InputController::new().unwrap(),
        ));
        let sequenced_next = input.lock().unwrap().sequenced_next_shared();
        let (reliable_tx, _reliable_rx) =
            tokio::sync::mpsc::channel(RELIABLE_CONTROL_QUEUE_CAPACITY);
        let (motion_tx, motion_rx) = motion_channel();
        let stateless_input_injection = input.lock().unwrap().stateless_input_injection();
        let session = SessionInput {
            reliable: InputSender::Reliable(ReliableInputSender::new(reliable_tx)),
            motion: InputSender::Motion(Box::new(motion_tx)),
            gamepad: Some(GamepadSender::new()),
            input,
            stateless_input_injection,
            sequenced_next,
            revoked: Arc::new(AtomicBool::new(false)),
        };

        // ABBA interleaved blocks: A = old `session.udp_sender().send(bytes)`, B = new `session.send_udp(bytes)`.
        let mut a_ns = Vec::new();
        let mut b_ns = Vec::new();
        for is_b in [false, true, true, false, false, true, true, false] {
            let start = Instant::now();
            for _ in 0..EVENTS {
                let ok = if is_b {
                    session.send_udp(&rel).await
                } else {
                    session.udp_sender().send(&rel).await
                };
                assert!(ok);
                let step = motion_rx.pointer.take_step().unwrap();
                std::hint::black_box(step);
            }
            let ns_per_event = start.elapsed().as_nanos() as f64 / EVENTS as f64;
            if is_b {
                b_ns.push(ns_per_event);
            } else {
                a_ns.push(ns_per_event);
            }
        }
        let a_mean = a_ns.iter().sum::<f64>() / a_ns.len() as f64;
        let b_mean = b_ns.iter().sum::<f64>() / b_ns.len() as f64;
        eprintln!(
            "[bench-udp-admit] {EVENTS}x4 ABBA 1000Hz pointer admission: old(udp_sender().send)={a_mean:.1}ns/event new(send_udp)={b_mean:.1}ns/event speedup={:.2}x (delta={:+.1}ns/event)",
            a_mean / b_mean.max(1e-6),
            b_mean - a_mean,
        );
    }

    #[tokio::test]
    async fn pointer_wheel_only_motion_receiver_alternates_fairly_and_closes_cleanly() {
        let (tx, rx) = motion_channel_with_gamepads(false);
        let mut receiver = InputReceiver::Motion(Box::new(rx));

        tx.pointer.push_relative(3, -2);
        tx.wheel
            .send(Bytes::from_static(&[4, 0, 1, 0, 0]))
            .await
            .unwrap();
        let first = receiver.recv().await.unwrap();
        let second = receiver.recv().await.unwrap();
        assert_eq!(first.as_slice()[0], 4);
        assert_eq!(second.as_slice(), &[14, 3, 0, 0xfe, 0xff]);

        // Idle wakeup through the 2-lane select path.
        let producer = tokio::spawn({
            let tx = tx.clone();
            async move {
                tokio::task::yield_now().await;
                tx.pointer.push_relative(7, 4);
            }
        });
        let woken = receiver.recv().await.unwrap();
        assert_eq!(woken.as_slice(), &[14, 7, 0, 4, 0]);
        producer.await.unwrap();

        // Dropping senders closes the receiver cleanly.
        drop(tx);
        assert!(receiver.recv().await.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media benchmark_motion_recv_2lane_vs_19lane -- --ignored --nocapture --test-threads=1"]
    async fn benchmark_motion_recv_2lane_vs_19lane() {
        const BURST_EVENTS: usize = 200_000;
        const WAKE_EVENTS: usize = 20_000;

        // 1. Burst/ready receive (take_ready_report): 19-lane scan vs 2-lane scan.
        let mut burst_old = Vec::new();
        let mut burst_new = Vec::new();
        for is_new in [false, true, true, false, false, true, true, false] {
            let (tx, rx) = motion_channel_with_gamepads(!is_new);
            let mut receiver = InputReceiver::Motion(Box::new(rx));
            let start = Instant::now();
            for _ in 0..BURST_EVENTS {
                tx.pointer.push_relative(2, -1);
                let pkt = receiver.recv().await.unwrap();
                std::hint::black_box(pkt);
            }
            let ns = start.elapsed().as_nanos() as f64 / BURST_EVENTS as f64;
            if is_new {
                burst_new.push(ns);
            } else {
                burst_old.push(ns);
            }
        }
        let burst_old_mean = burst_old.iter().sum::<f64>() / burst_old.len() as f64;
        let burst_new_mean = burst_new.iter().sum::<f64>() / burst_new.len() as f64;
        eprintln!(
            "[bench-motion-recv-burst] {BURST_EVENTS}x4 ABBA ready pointer recv: old(19-lane)={burst_old_mean:.1}ns/event new(2-lane)={burst_new_mean:.1}ns/event speedup={:.2}x (delta={:+.1}ns/event)",
            burst_old_mean / burst_new_mean.max(1e-6),
            burst_new_mean - burst_old_mean,
        );

        // 2. Idle-wakeup async receive (cross-task ping-pong, forcing select! registration + drop on every event).
        let mut wake_old = Vec::new();
        let mut wake_new = Vec::new();
        for is_new in [false, true, true, false, false, true, true, false] {
            let (tx, rx) = motion_channel_with_gamepads(!is_new);
            let mut receiver = InputReceiver::Motion(Box::new(rx));
            let (ack_tx, mut ack_rx) = tokio::sync::mpsc::channel::<()>(1);
            let producer = tokio::spawn(async move {
                for _ in 0..WAKE_EVENTS {
                    let _ = ack_rx.recv().await;
                    tx.pointer.push_relative(2, -1);
                }
            });
            let start = Instant::now();
            for _ in 0..WAKE_EVENTS {
                ack_tx.send(()).await.unwrap();
                let pkt = receiver.recv().await.unwrap();
                std::hint::black_box(pkt);
            }
            let ns = start.elapsed().as_nanos() as f64 / WAKE_EVENTS as f64;
            producer.await.unwrap();
            if is_new {
                wake_new.push(ns);
            } else {
                wake_old.push(ns);
            }
        }
        let wake_old_mean = wake_old.iter().sum::<f64>() / wake_old.len() as f64;
        let wake_new_mean = wake_new.iter().sum::<f64>() / wake_new.len() as f64;
        eprintln!(
            "[bench-motion-recv-wake] {WAKE_EVENTS}x4 ABBA idle-wakeup select! pointer recv: old(19-lane)={wake_old_mean:.1}ns/event new(2-lane)={wake_new_mean:.1}ns/event speedup={:.2}x (delta={:+.1}ns/event)",
            wake_old_mean / wake_new_mean.max(1e-6),
            wake_new_mean - wake_old_mean,
        );
    }

    #[cfg(feature = "media")]
    #[tokio::test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media benchmark_gamepad_mailbox_preparse_and_mask -- --ignored --nocapture --test-threads=1"]
    async fn benchmark_gamepad_mailbox_preparse_and_mask() {
        const EVENTS: usize = 50_000;
        // Realistic 1000Hz sparse gamepad packet (kind 12, seq, slot0 active, lx+ly+rt fields).
        let mut packets = Vec::with_capacity(256);
        for seq in 0u8..=255 {
            let lx = ((i16::from(seq) + 1).wrapping_mul(127)).to_le_bytes();
            let ly = ((i16::from(seq) + 1).wrapping_mul(-93)).to_le_bytes();
            // Sparse report: kind(12), seq, slot_mask(0x01), fields(rt=4|lx=8|ly=16), rt(1), lx(2), ly(2)
            packets.push([12u8, seq, 0x01, 4 | 8 | 16, 128, lx[0], lx[1], ly[0], ly[1]]);
        }

        // Measure enqueue + pop + parse cost: old path parsed in enqueue AND in dispatch_bytes AND scanned 16 extended slots on every pop.
        let mut old_ns = Vec::new();
        let mut new_ns = Vec::new();
        for is_new in [false, true, true, false, false, true, true, false] {
            let sender = GamepadSender::new();
            let (lock, _) = &*sender.shared;
            let start = Instant::now();
            for i in 0..EVENTS {
                let bytes = &packets[i & 255];
                assert!(sender.push(bytes, false).await);
                let item = lock.lock().unwrap().pop_next().unwrap();
                if is_new {
                    let snap = item.snapshot.unwrap();
                    std::hint::black_box(snap);
                } else {
                    // Simulate legacy extra parse in dispatch_bytes + 16-slot extended scan.
                    let snap =
                        crate::gamepad::Snapshot::parse_binary(&item.packet.as_slice()[1..], true)
                            .unwrap();
                    let mailbox = lock.lock().unwrap();
                    let mut found = false;
                    for slot in &mailbox.extended_motion {
                        found |= slot.is_some();
                    }
                    std::hint::black_box((snap, found));
                }
            }
            let ns = start.elapsed().as_nanos() as f64 / EVENTS as f64;
            if is_new {
                new_ns.push(ns);
            } else {
                old_ns.push(ns);
            }
        }
        let old_mean = old_ns.iter().sum::<f64>() / old_ns.len() as f64;
        let new_mean = new_ns.iter().sum::<f64>() / new_ns.len() as f64;
        eprintln!(
            "[bench-gamepad-mailbox] {EVENTS}x4 ABBA 1000Hz gamepad push+pop+parse: old(reparse+16scan)={old_mean:.1}ns/event new(preparse+u16mask)={new_mean:.1}ns/event speedup={:.2}x (delta={:+.1}ns/event)",
            old_mean / new_mean.max(1e-6),
            new_mean - old_mean,
        );
    }

    // Live workers briefly lock the pending pointer slot even on startup.
    // Hold both receivers idle so only the test introduces contention.
    #[cfg(feature = "media")]
    fn idle_session(
        input: Arc<std::sync::Mutex<crate::input::InputController>>,
    ) -> (SessionInput, InputReceiver, InputReceiver) {
        let queues = TestUdpQueues::new();
        let controller = input.lock().unwrap();
        let session = SessionInput {
            reliable: queues.sender.reliable,
            motion: queues.sender.motion,
            gamepad: None,
            stateless_input_injection: controller.stateless_input_injection(),
            sequenced_next: controller.sequenced_next_shared(),
            input: input.clone(),
            revoked: queues.sender.revoked,
        };
        (session, queues.reliable, queues.motion)
    }

    #[cfg(feature = "media")]
    #[test]
    fn fast_pointer_motion_dispatches_inline_and_respects_pending_motion_reliable_and_revocation() {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = events.clone();
        let input = Arc::new(std::sync::Mutex::new(
            crate::input::InputController::with_mock_injection(Arc::new(move |event| {
                recorded.lock().unwrap().push(event);
            })),
        ));
        let (session, _reliable, _motion) = idle_session(input.clone());

        let rel = [14u8, 5, 0, 0xfd, 0xff]; // dx=5, dy=-3
        let abs = [1u8, 0x00, 0x80, 0x00, 0x80];
        assert!(session.try_fast_pointer_motion(&rel));
        assert!(session.try_fast_pointer_motion(&abs));
        {
            let got = events.lock().unwrap();
            assert_eq!(got.len(), 2);
            assert_eq!(got[0], crate::input::test_injection::Event::MoveBy(5, -3));
            assert!(matches!(
                got[1],
                crate::input::test_injection::Event::MoveTo(_, _)
            ));
        }

        // Contended controller lock falls back without blocking.
        {
            let _guard = input.lock().unwrap();
            assert!(!session.try_fast_pointer_motion(&rel));
        }

        // Contended stateless injection fence falls back without blocking.
        {
            let fence = input.lock().unwrap().stateless_input_injection();
            let _guard = fence.lock().unwrap();
            assert!(!session.try_fast_pointer_motion(&rel));
        }

        // Revocation rejects fast pointer motion immediately.
        session.revoked.store(true, Ordering::Release);
        assert!(!session.try_fast_pointer_motion(&rel));
        assert!(!session.try_fast_pointer_motion(&abs));
    }

    #[cfg(feature = "media")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media benchmark_fast_pointer_motion_inline_vs_worker_wakeup -- --ignored --nocapture --test-threads=1"]
    async fn benchmark_fast_pointer_motion_inline_vs_worker_wakeup() {
        use std::sync::atomic::AtomicU64;
        use std::time::Duration;

        let delivered_at = Arc::new(AtomicU64::new(0));
        let delivered_notify = Arc::new(tokio::sync::Notify::new());
        let epoch = Instant::now();

        let d_at = delivered_at.clone();
        let d_notify = delivered_notify.clone();
        let input = Arc::new(std::sync::Mutex::new(
            crate::input::InputController::with_mock_injection(Arc::new(move |_| {
                d_at.store(epoch.elapsed().as_nanos() as u64, Ordering::Release);
                d_notify.notify_one();
            })),
        ));
        let (display, _) = tokio::sync::watch::channel(String::new());
        let (_fb_tx, fb_rx) = tokio::sync::watch::channel(None);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let revoked = Arc::new(AtomicBool::new(false));
        let (session, tasks) = SessionInput::start(input, display, fb_rx, shutdown_rx, revoked);

        const SAMPLES: usize = 500;
        let rel = [14u8, 3, 0, 0xfe, 0xff];

        for _ in 0..20 {
            assert!(session.try_fast_pointer_motion(&rel));
            let _ = delivered_notify.notified().await;
        }

        let mut old_ns = Vec::with_capacity(SAMPLES);
        let mut new_ns = Vec::with_capacity(SAMPLES);

        for i in 0..SAMPLES {
            // Pace at ~1000Hz (1ms between packets) so worker goes idle like real gaming input.
            tokio::time::sleep(Duration::from_millis(1)).await;

            // Old path: send_udp -> PointerState -> Notify -> motion_worker wakeup -> inject
            let t0 = epoch.elapsed().as_nanos() as u64;
            session.send_udp(&rel).await;
            delivered_notify.notified().await;
            let t1 = delivered_at.load(Ordering::Acquire);
            old_ns.push(t1.saturating_sub(t0));

            tokio::time::sleep(Duration::from_millis(1)).await;

            // New path: try_fast_pointer_motion -> inline lock-free inject in socket task
            let t0 = epoch.elapsed().as_nanos() as u64;
            assert!(session.try_fast_pointer_motion(&rel), "sample {i}");
            let t1 = delivered_at.load(Ordering::Acquire);
            new_ns.push(t1.saturating_sub(t0));
            delivered_notify.notified().await;
        }

        old_ns.sort_unstable();
        new_ns.sort_unstable();
        let pct = |v: &[u64], p: usize| v[(v.len() * p / 100).min(v.len() - 1)] as f64 / 1000.0;
        eprintln!(
            "[bench-fast-pointer] 1000Hz mouse arrival->inject (N={SAMPLES}):\n  OLD (send_udp -> motion_worker wakeup): p50={:.2}us p95={:.2}us p99={:.2}us max={:.2}us\n  NEW (try_fast_pointer_motion inline):   p50={:.2}us p95={:.2}us p99={:.2}us max={:.2}us\n  speedup: p50={:.1}x p95={:.1}x",
            pct(&old_ns, 50),
            pct(&old_ns, 95),
            pct(&old_ns, 99),
            *old_ns.last().unwrap() as f64 / 1000.0,
            pct(&new_ns, 50),
            pct(&new_ns, 95),
            pct(&new_ns, 99),
            *new_ns.last().unwrap() as f64 / 1000.0,
            pct(&old_ns, 50) / pct(&new_ns, 50).max(0.01),
            pct(&old_ns, 95) / pct(&new_ns, 95).max(0.01),
        );

        let _ = shutdown_tx.send(true);
        drop(session);
        for task in tasks {
            let _ = task.await;
        }
    }

    #[cfg(feature = "media")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media,udp benchmark_sync_gamepad_admission_vs_block_on -- --ignored --nocapture --test-threads=1"]
    async fn benchmark_sync_gamepad_admission_vs_block_on() {
        const EVENTS: usize = 20_000;
        let input = Arc::new(std::sync::Mutex::new(
            crate::input::InputController::with_mock_injection(Arc::new(|_| {})),
        ));
        let (display, _) = tokio::sync::watch::channel(String::new());
        let (_fb_tx, fb_rx) = tokio::sync::watch::channel(None);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let revoked = Arc::new(AtomicBool::new(false));
        let (session, tasks) =
            SessionInput::start(input, display, fb_rx, shutdown_rx.clone(), revoked);

        let runtime = tokio::runtime::Handle::current();
        let session_bg = session.clone();
        let (old_mean, new_mean) = tokio::task::spawn_blocking(move || {
            let mut cancel = shutdown_rx;
            let mut old_ns = Vec::new();
            let mut new_ns = Vec::new();
            // Alternating sparse gamepad stick report (kind 12) and DualSense IMU gyro sample (kind 17).
            let mut sparse = [12u8, 0, 1, 0x04, 0x10, 0x20];
            let imu = [17u8, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

            for is_new in [false, true, true, false] {
                let t0 = Instant::now();
                let mut accepted = 0usize;
                for i in 0..EVENTS {
                    sparse[1] = (i & 0xff) as u8;
                    let pkt: &[u8] = if i % 2 == 0 { &sparse } else { &imu };
                    let ok = if is_new {
                        session_bg.try_fast_gamepad(pkt).unwrap_or(false)
                    } else {
                        runtime.block_on(async {
                            tokio::select! {
                                biased;
                                _ = cancel.changed() => false,
                                res = session_bg.send_udp(pkt) => res,
                            }
                        })
                    };
                    accepted += usize::from(ok);
                }
                std::hint::black_box(accepted);
                let per_ev = t0.elapsed().as_nanos() as f64 / EVENTS as f64;
                if is_new {
                    new_ns.push(per_ev);
                } else {
                    old_ns.push(per_ev);
                }
            }
            (
                old_ns.iter().sum::<f64>() / old_ns.len() as f64,
                new_ns.iter().sum::<f64>() / new_ns.len() as f64,
            )
        })
        .await
        .unwrap();

        eprintln!(
            "[bench-sync-gamepad-admit] 1000Hz gamepad+IMU on dedicated OS thread (ABBA N={EVENTS}): old(block_on+select)={old_mean:.1}ns/ev new(try_fast_gamepad)={new_mean:.1}ns/ev speedup={:.2}x",
            old_mean / new_mean.max(0.1),
        );

        let _ = shutdown_tx.send(true);
        drop(session);
        for task in tasks {
            let _ = task.await;
        }
    }

    #[cfg(feature = "media")]
    #[test]
    fn fast_positioned_input_dispatches_clicks_and_wheel_inline_and_respects_gates() {
        let click_down = [3u8, 0x00, 0x00, 0x80, 0x00, 0x80];
        let click_up = [3u8, 0x80, 0x00, 0x80, 0x00, 0x80];
        // Positioned wheel: x=0.5, y=0.5, x_len=0, y_len=1, dy=12
        let wheel_pos = [4u8, 0x00, 0x80, 0x00, 0x80, 0x10, 12];
        // Unsequenced clicks must be rejected when allow_button == false
        assert!(!is_fast_positioned_input(&click_down, false));
        assert!(is_fast_positioned_input(&click_down, true));
        assert!(is_fast_positioned_input(&click_up, true));
        // Unsequenced wheel is allowed on direct UDP (allow_button == false)
        assert!(is_fast_positioned_input(&wheel_pos, false));

        let injected = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let injected_cb = injected.clone();
        let input = Arc::new(std::sync::Mutex::new(
            crate::input::InputController::with_mock_injection(Arc::new(move |ev| {
                injected_cb.lock().unwrap().push(format!("{ev:?}"));
            })),
        ));
        let (session, _reliable, _motion) = idle_session(input.clone());

        assert!(session.try_fast_positioned_input(&click_down, true));
        assert!(session.try_fast_positioned_input(&click_up, true));
        assert!(session.try_fast_positioned_input(&wheel_pos, false));
        assert!(!session.try_fast_positioned_input(&click_down, false));
        assert!(injected.lock().unwrap().len() >= 3);

        // Revocation must gate inline positioned dispatch
        session.revoked.store(true, Ordering::Release);
        assert!(!session.try_fast_positioned_input(&wheel_pos, false));
    }

    #[cfg(feature = "media")]
    #[tokio::test]
    async fn try_fast_gamepad_rejects_malformed_packets() {
        let input = Arc::new(std::sync::Mutex::new(
            crate::input::InputController::with_mock_injection(Arc::new(|_| {})),
        ));
        let (display, _) = tokio::sync::watch::channel(String::new());
        let (_fb_tx, fb_rx) = tokio::sync::watch::channel(None);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let revoked = Arc::new(AtomicBool::new(false));
        let (session, tasks) = SessionInput::start(input, display, fb_rx, shutdown_rx, revoked);

        // Truncated/malformed gamepad packets must be rejected (Some(false)), never enqueued.
        if session.gamepad.is_some() {
            assert_eq!(session.try_fast_gamepad(&[2]), Some(false));
            assert_eq!(session.try_fast_gamepad(&[16]), Some(false));
            assert_eq!(session.try_fast_gamepad(&[17, 0]), Some(false));
        }
        // Non-gamepad packets must return None so other lanes handle them.
        assert_eq!(session.try_fast_gamepad(&[14, 1, 0, 1, 0]), None);

        let _ = shutdown_tx.send(true);
        drop(session);
        for task in tasks {
            let _ = task.await;
        }
    }

    #[cfg(feature = "media")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "manual latency benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media,udp bench_fast_positioned_click_and_wheel -- --ignored --nocapture"]
    async fn bench_fast_positioned_click_and_wheel() {
        use std::time::Duration;

        let done_tx_slot = Arc::new(std::sync::Mutex::new(
            None::<std::sync::mpsc::SyncSender<Instant>>,
        ));
        let slot_cb = done_tx_slot.clone();
        let input = Arc::new(std::sync::Mutex::new(
            crate::input::InputController::with_mock_injection(Arc::new(move |ev| {
                if matches!(ev, crate::input::test_injection::Event::Wheel(_, _))
                    && let Some(tx) = slot_cb.lock().unwrap().as_ref()
                {
                    let _ = tx.try_send(Instant::now());
                }
            })),
        ));
        let (display, _) = tokio::sync::watch::channel(String::new());
        let (_fb_tx, fb_rx) = tokio::sync::watch::channel(None);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let revoked = Arc::new(AtomicBool::new(false));
        let (inline, _reliable, _motion) = idle_session(input.clone());
        let (session, tasks) = SessionInput::start(input, display, fb_rx, shutdown_rx, revoked);

        let wheel_pos = [4u8, 0x00, 0x80, 0x00, 0x80, 0x10, 12];
        const SAMPLES: usize = 400;
        let mut old_us = Vec::with_capacity(SAMPLES);
        let mut new_us = Vec::with_capacity(SAMPLES);

        for i in 0..SAMPLES {
            // Old path: send_udp -> motion_worker wakeup
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            *done_tx_slot.lock().unwrap() = Some(tx);
            let t0 = Instant::now();
            assert!(session.send_udp(&wheel_pos).await, "old sample {i}");
            let t1 = rx.recv_timeout(Duration::from_secs(2)).expect("old wheel");
            old_us.push(t1.saturating_duration_since(t0).as_nanos() as f64 / 1000.0);

            // The mock signals from inside dispatch. Wait for both wheel
            // axes and the controller lock before installing the next sink.
            drop(inline.input.lock().unwrap());
            // New path: inline try_fast_positioned_input
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            *done_tx_slot.lock().unwrap() = Some(tx);
            let t0 = Instant::now();
            assert!(
                inline.try_fast_positioned_input(&wheel_pos, false),
                "new sample {i}"
            );
            let t1 = rx.recv_timeout(Duration::from_secs(2)).expect("new wheel");
            new_us.push(t1.saturating_duration_since(t0).as_nanos() as f64 / 1000.0);
        }

        let pct = |v: &mut Vec<f64>, p: f64| -> f64 {
            v.sort_by(|a, b| a.total_cmp(b));
            let idx = ((v.len() as f64 * p) as usize).min(v.len() - 1);
            v[idx]
        };
        let old_p50 = pct(&mut old_us, 0.50);
        let old_p95 = pct(&mut old_us, 0.95);
        let old_p99 = pct(&mut old_us, 0.99);
        let old_max = *old_us.last().unwrap();
        let new_p50 = pct(&mut new_us, 0.50);
        let new_p95 = pct(&mut new_us, 0.95);
        let new_p99 = pct(&mut new_us, 0.99);
        let new_max = *new_us.last().unwrap();
        eprintln!(
            "[bench-fast-positioned] Desktop trackpad scroll arrival->inject (N={SAMPLES}):\n  OLD (send_udp -> worker wakeup):          p50={old_p50:.2}us p95={old_p95:.2}us p99={old_p99:.2}us max={old_max:.2}us\n  NEW (try_fast_positioned_input inline):   p50={new_p50:.2}us p95={new_p95:.2}us p99={new_p99:.2}us max={new_max:.2}us\n  speedup: p50={:.1}x p95={:.1}x",
            old_p50 / new_p50.max(0.01),
            old_p95 / new_p95.max(0.01),
        );

        let _ = shutdown_tx.send(true);
        drop(session);
        for task in tasks {
            let _ = task.await;
        }
    }
}
