use bytes::Bytes;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub(crate) const MAX_CONTROL_MESSAGE_BYTES: usize = 64 * 1024;
const RELIABLE_CONTROL_QUEUE_CAPACITY: usize = 1024;

#[derive(Clone)]
enum InputSender {
    Reliable(tokio::sync::mpsc::Sender<Bytes>),
    Motion(Box<MotionSenders>),
}

enum InputReceiver {
    Reliable(tokio::sync::mpsc::Receiver<Bytes>),
    Motion(Box<MotionReceivers>),
}

type LatestReport = Option<Bytes>;

const GAMEPAD_QUEUE_CAPACITY: usize = 32;

/// The pointer lane keeps the latest report per kind. Gamepads cannot use one
/// coalescing slot because button press/release transitions are events, not
/// steady state; they use a small bounded queue instead. Touch contacts and
/// motion sensors each get their own coalescing watch lane so independent
/// reports cannot overwrite one another.
#[derive(Clone)]
struct MotionSenders {
    pointer: tokio::sync::watch::Sender<LatestReport>,
    gamepad: tokio::sync::mpsc::Sender<Bytes>,
    extended_gamepads: [tokio::sync::watch::Sender<LatestReport>; 16],
}

struct MotionReceivers {
    pointer: tokio::sync::watch::Receiver<LatestReport>,
    gamepad: tokio::sync::mpsc::Receiver<Bytes>,
    extended_gamepads: [tokio::sync::watch::Receiver<LatestReport>; 16],
}

fn extended_lane(slot: usize, sublane: usize) -> usize {
    slot * 4 + sublane
}

fn motion_channel() -> (MotionSenders, MotionReceivers) {
    let (pointer, pointer_receiver) = tokio::sync::watch::channel(None);
    let (gamepad, gamepad_receiver) = tokio::sync::mpsc::channel(GAMEPAD_QUEUE_CAPACITY);
    let extended = std::array::from_fn::<_, 16, _>(|_| tokio::sync::watch::channel(None));
    let (extended_senders, extended_receivers): (Vec<_>, Vec<_>) = extended.into_iter().unzip();
    (
        MotionSenders {
            pointer,
            gamepad,
            extended_gamepads: extended_senders
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
        },
        MotionReceivers {
            pointer: pointer_receiver,
            gamepad: gamepad_receiver,
            extended_gamepads: extended_receivers
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
        },
    )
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
            Self::Motion(slots) => {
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
                    changed = slots.pointer.changed() => changed.ok().map(|()| Lane::Pointer),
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
                    Lane::Gamepad(report) => Some(report),
                    Lane::Pointer => slots.pointer.borrow_and_update().clone(),
                    Lane::Extended(index) => {
                        slots.extended_gamepads[index].borrow_and_update().clone()
                    }
                }
            }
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
    if bytes.len() > MAX_CONTROL_MESSAGE_BYTES {
        return InputAdmission::Oversized;
    }
    let accepted = match sender {
        InputSender::Reliable(sender) => sender.send(bytes).await.is_ok(),
        InputSender::Motion(slots) => {
            if let Some(index) = extended_gamepad_lane_index(&bytes) {
                slots.extended_gamepads[index].send(Some(bytes)).is_ok()
            } else if is_gamepad_report(&bytes) {
                slots.gamepad.send(bytes).await.is_ok()
            } else {
                slots.pointer.send(Some(bytes)).is_ok()
            }
        }
    };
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
}

#[cfg(feature = "media")]
impl SessionInput {
    pub(crate) fn start(
        input: Arc<std::sync::Mutex<crate::input::InputController>>,
        display: tokio::sync::watch::Sender<String>,
        feedback: tokio::sync::watch::Receiver<String>,
        shutdown: tokio::sync::watch::Receiver<bool>,
        revoked: Arc<AtomicBool>,
    ) -> (Self, Vec<tokio::task::JoinHandle<()>>) {
        let (reliable, receiver) = tokio::sync::mpsc::channel(RELIABLE_CONTROL_QUEUE_CAPACITY);
        let (motion, motion_receiver) = motion_channel();
        let tasks = vec![
            spawn_input_worker(
                InputReceiver::Reliable(receiver),
                input.clone(),
                crate::input::InputLane::Reliable,
                Some(display),
                Some(feedback),
                shutdown.clone(),
                revoked.clone(),
            ),
            spawn_input_worker(
                InputReceiver::Motion(Box::new(motion_receiver)),
                input,
                crate::input::InputLane::PointerMotion,
                None,
                None,
                shutdown,
                revoked,
            ),
        ];
        (
            Self {
                reliable: InputSender::Reliable(reliable),
                motion: InputSender::Motion(Box::new(motion)),
            },
            tasks,
        )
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
#[allow(clippy::too_many_arguments)]
fn spawn_input_worker(
    mut receiver: InputReceiver,
    input: Arc<std::sync::Mutex<crate::input::InputController>>,
    lane: crate::input::InputLane,
    display_selection: Option<tokio::sync::watch::Sender<String>>,
    mut display_selection_feedback: Option<tokio::sync::watch::Receiver<String>>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    input_revoked: Arc<AtomicBool>,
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
                    let display_id = receiver.borrow().clone();
                    if display_id.is_empty() {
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
                    let input = input.clone();
                    let input_revoked = input_revoked.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        let mut input = input
                            .lock()
                            .map_err(|_| anyhow::anyhow!("input controller lock poisoned"))?;
                        if input_revoked.load(Ordering::Acquire) {
                            return Ok(None);
                        }
                        #[cfg(target_os = "linux")]
                        crate::media::trace::input(1, &bytes);
                        let result = input.dispatch(&bytes, lane);
                        #[cfg(target_os = "linux")]
                        crate::media::trace::input(2, &bytes);
                        result
                    })
                    .await;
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
