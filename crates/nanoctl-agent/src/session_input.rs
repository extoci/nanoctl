use bytes::Bytes;
use std::sync::Arc;
#[cfg(feature = "media")]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub(crate) const MAX_CONTROL_MESSAGE_BYTES: usize = 64 * 1024;
const RELIABLE_CONTROL_QUEUE_CAPACITY: usize = 1024;

#[cfg(feature = "media")]
#[derive(Default)]
struct ReliableOrdering {
    admitted: AtomicU64,
    completed: AtomicU64,
}

#[derive(Clone)]
struct ReliableInputSender {
    sender: tokio::sync::mpsc::Sender<Bytes>,
    #[cfg(feature = "media")]
    ordering: Arc<ReliableOrdering>,
}

impl ReliableInputSender {
    fn new(sender: tokio::sync::mpsc::Sender<Bytes>) -> Self {
        Self {
            sender,
            #[cfg(feature = "media")]
            ordering: Arc::new(ReliableOrdering::default()),
        }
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

#[derive(Default)]
struct PendingPointerMotion {
    pending_absolute: Option<Bytes>,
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

    fn send_absolute(&self, bytes: Bytes) {
        {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.pending_absolute = Some(bytes);
            // An absolute move ends the previous relative-motion sequence.
            pending.pending_relative = (0, 0);
        }
        self.notify.notify_one();
    }

    fn take_step(&self) -> Option<Bytes> {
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
            Bytes::copy_from_slice(&[14, x[0], x[1], y[0], y[1]])
        };
        let more = pending.pending_relative != (0, 0);
        drop(pending);
        if more {
            self.notify.notify_one();
        }
        Some(report)
    }
}

/// The pointer lane keeps the latest absolute report while summing relative
/// mouse deltas (kind 14) so rapid FPS turns never drop movement. Gamepads
/// cannot use one coalescing slot because button press/release transitions are
/// events, not steady state; they use a small bounded queue instead. Touch
/// contacts and motion sensors each get their own coalescing watch lane so
/// independent reports cannot overwrite one another.
#[derive(Clone)]
struct MotionSenders {
    pointer: Arc<PointerState>,
    gamepad: tokio::sync::mpsc::Sender<Bytes>,
    extended_gamepads: [tokio::sync::watch::Sender<LatestReport>; 16],
}

struct MotionReceivers {
    pointer: Arc<PointerState>,
    gamepad: tokio::sync::mpsc::Receiver<Bytes>,
    extended_gamepads: [tokio::sync::watch::Receiver<LatestReport>; 16],
}

fn extended_lane(slot: usize, sublane: usize) -> usize {
    slot * 4 + sublane
}

fn motion_channel() -> (MotionSenders, MotionReceivers) {
    let pointer = Arc::new(PointerState::new());
    let (gamepad, gamepad_receiver) = tokio::sync::mpsc::channel(GAMEPAD_QUEUE_CAPACITY);
    let extended = std::array::from_fn::<_, 16, _>(|_| tokio::sync::watch::channel(None));
    let (extended_senders, extended_receivers): (Vec<_>, Vec<_>) = extended.into_iter().unzip();
    (
        MotionSenders {
            pointer: pointer.clone(),
            gamepad,
            extended_gamepads: extended_senders
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
        },
        MotionReceivers {
            pointer,
            gamepad: gamepad_receiver,
            extended_gamepads: extended_receivers
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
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
    async fn recv(&mut self) -> Option<Bytes> {
        match self {
            Self::Reliable(receiver) => receiver.recv().await,
            Self::Motion(slots) => loop {
                enum Lane {
                    Pointer,
                    Gamepad(Bytes),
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
                    Lane::Gamepad(report) => return Some(report),
                    Lane::Pointer => {
                        if let Some(bytes) = slots.pointer.take_step() {
                            return Some(bytes);
                        }
                    }
                    Lane::Extended(index) => {
                        return slots.extended_gamepads[index].borrow_and_update().clone();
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
    let record_enabled = crate::flight_recorder::enabled();
    let byte_len = bytes.len() as u32;
    let classified = record_enabled.then(|| crate::flight_recorder::classify_input_bytes(&bytes));
    if bytes.len() > MAX_CONTROL_MESSAGE_BYTES {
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
            });
        }
        return InputAdmission::Oversized;
    }
    let (accepted, lane, queue_depth, coalesced) = match sender {
        InputSender::Reliable(sender) => {
            let depth =
                RELIABLE_CONTROL_QUEUE_CAPACITY.saturating_sub(sender.sender.capacity()) as u32;
            // Count admission before publishing the message. If the worker
            // finishes it before this producer is rescheduled, the counters
            // can never momentarily look idle while work is still in flight.
            #[cfg(feature = "media")]
            {
                sender.ordering.admitted.fetch_add(1, Ordering::AcqRel);
            }
            (
                sender.sender.send(bytes).await.is_ok(),
                "reliable",
                depth,
                false,
            )
        }
        InputSender::Motion(slots) => {
            if let Some(index) = extended_gamepad_lane_index(&bytes) {
                (
                    slots.extended_gamepads[index].send(Some(bytes)).is_ok(),
                    "gamepad_ext",
                    1,
                    true,
                )
            } else if is_gamepad_report(&bytes) {
                let depth = GAMEPAD_QUEUE_CAPACITY.saturating_sub(slots.gamepad.capacity()) as u32;
                (
                    slots.gamepad.send(bytes).await.is_ok(),
                    "gamepad",
                    depth,
                    false,
                )
            } else {
                // The gamepad queue shares the pointer consumer's lifetime.
                let accepted = if slots.gamepad.is_closed() {
                    false
                } else {
                    if let Some((dx, dy)) = parse_relative_pointer_delta(&bytes) {
                        slots.pointer.push_relative(dx, dy);
                    } else {
                        slots.pointer.send_absolute(bytes);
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
        });
    }
    if accepted {
        InputAdmission::Accepted
    } else {
        InputAdmission::Closed
    }
}
/// Input queues and OS workers for native UDP sessions.
#[cfg(feature = "media")]
#[derive(Clone)]
pub(crate) struct SessionInput {
    reliable: InputSender,
    motion: InputSender,
    input: Arc<std::sync::Mutex<crate::input::InputController>>,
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
    ) -> Self {
        let (reliable, receiver) = tokio::sync::mpsc::channel(RELIABLE_CONTROL_QUEUE_CAPACITY);
        let reliable = ReliableInputSender::new(reliable);
        let reliable_ordering = reliable.ordering.clone();
        let (motion, motion_receiver) = motion_channel();
        let worker_input = input.clone();
        let worker_revoked = revoked.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("nanoctl-input".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_name("nanoctl-input-worker")
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        tracing::warn!(%error, "cannot initialize input runtime");
                        return;
                    }
                };
                runtime.block_on(async move {
                    let reliable_worker = spawn_input_worker(
                        InputReceiver::Reliable(receiver),
                        worker_input.clone(),
                        crate::input::InputLane::Reliable,
                        Some(display),
                        Some(feedback),
                        shutdown.clone(),
                        worker_revoked.clone(),
                        Some(reliable_ordering),
                    );
                    let motion_worker = spawn_input_worker(
                        InputReceiver::Motion(Box::new(motion_receiver)),
                        worker_input,
                        crate::input::InputLane::PointerMotion,
                        None,
                        None,
                        shutdown,
                        worker_revoked,
                        None,
                    );
                    let _ = tokio::join!(reliable_worker, motion_worker);
                });
            })
        {
            tracing::warn!(%error, "cannot start input runtime thread");
        }
        Self {
            reliable: InputSender::Reliable(reliable),
            motion: InputSender::Motion(Box::new(motion)),
            input,
            revoked,
        }
    }

    /// Dispatch a key event in the already-awake network task when the reliable
    /// lane is provably idle. Keys do not depend on display geometry. The
    /// admission/completion counters include messages the worker has popped but
    /// not finished, so a successful direct dispatch cannot overtake reliable
    /// input that is still queued or executing.
    pub(crate) fn try_fast_reliable_key(&self, bytes: &[u8]) -> bool {
        if !matches!(bytes.first().copied(), Some(5 | 13)) {
            return false;
        }
        let InputSender::Reliable(reliable) = &self.reliable else {
            return false;
        };
        if reliable.sender.is_closed()
            || reliable.ordering.admitted.load(Ordering::Acquire)
                != reliable.ordering.completed.load(Ordering::Acquire)
            || self.revoked.load(Ordering::Acquire)
        {
            return false;
        }
        let Ok(mut input) = self.input.try_lock() else {
            return false;
        };
        // Re-check while holding the input lock. Admission increments before
        // queueing, so any reliable message that arrived before this dispatch
        // won the lock is visible here and must keep worker ordering.
        if reliable.ordering.admitted.load(Ordering::Acquire)
            != reliable.ordering.completed.load(Ordering::Acquire)
            || self.revoked.load(Ordering::Acquire)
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
            });
        }
        if let Err(error) = dispatch_locked(&mut input, bytes, crate::input::InputLane::Reliable) {
            tracing::warn!(error = %error, "control message rejected");
            if error.downcast_ref::<enigo::InputError>().is_some() {
                tracing::warn!("host OS blocked remote input");
            }
        }
        true
    }

    pub(crate) async fn send(&self, bytes: Bytes, reliable: bool) {
        let sender = if reliable {
            &self.reliable
        } else {
            &self.motion
        };
        let _ = admit_input_message(sender, bytes).await;
    }
}

#[cfg(feature = "media")]
fn is_low_latency_input(bytes: &[u8]) -> bool {
    // Input wire v3 pointer/key packets are a few SendInput calls at most.
    // Text and gamepad updates can do unbounded or driver-dependent work, so
    // those keep using the blocking pool.
    matches!(bytes.first().copied(), Some(1 | 3 | 4 | 5 | 13 | 14))
}

#[cfg(feature = "media")]
fn dispatch_locked(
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
    input: Arc<std::sync::Mutex<crate::input::InputController>>,
    bytes: Bytes,
    lane: crate::input::InputLane,
    input_revoked: Arc<AtomicBool>,
) -> Result<anyhow::Result<Option<String>>, tokio::task::JoinError> {
    // SendInput is a short nonblocking user32 call on Windows. Keeping these
    // latency-critical packets on the input task avoids a runtime handoff and
    // a blocking-pool scheduling delay for every mouse move, click, and key.
    // If the controller is contended, fall back to the old blocking dispatch
    // rather than risking input reordering or blocking a runtime worker.
    if is_low_latency_input(&bytes)
        && let Ok(mut input) = input.try_lock()
    {
        if input_revoked.load(Ordering::Acquire) {
            return Ok(Ok(None));
        }
        return Ok(dispatch_locked(&mut input, &bytes, lane));
    }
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
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                feedback = async {
                    match display_selection_feedback.as_mut() {
                        Some(receiver) => receiver.changed().await.ok(),
                        None => std::future::pending::<Option<()>>().await,
                    }
                } => {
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
                    let result = dispatch_control(
                        input.clone(),
                        bytes,
                        lane,
                        input_revoked.clone(),
                    )
                    .await;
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(receiver.pointer.take_step(), Some(absolute));
        assert_eq!(receiver.pointer.take_step(), Some(relative));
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
            delivered.push(receiver.recv().await.unwrap());
        }
        delivered.sort();
        let mut expected = vec![touch0, touch1, gyro, accel];
        expected.sort();
        assert_eq!(delivered, expected);
    }
}
