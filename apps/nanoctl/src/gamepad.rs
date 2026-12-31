use crate::controller_hub::{ControllerCommand, ControllerHub, ControllerKind, ControllerState};
use crate::dualsense::Transport;
use crate::protocol::GamepadFeedback;
use std::{
    sync::{
        Mutex,
        atomic::{AtomicU8, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

const GAMEPAD_ARRIVAL_KIND: u8 = 15;
const GAMEPAD_TOUCH_KIND: u8 = 16;
const GAMEPAD_MOTION_KIND: u8 = 17;
const GAMEPAD_BATTERY_KIND: u8 = 18;

const CAPABILITY_RUMBLE: u16 = 0x0001;
const CAPABILITY_TOUCHPAD: u16 = 0x0004;
const CAPABILITY_GYRO: u16 = 0x0008;
const CAPABILITY_ACCEL: u16 = 0x0010;
const CAPABILITY_RGB_LED: u16 = 0x0020;
const CAPABILITY_BATTERY: u16 = 0x0040;
const CAPABILITY_ADAPTIVE_TRIGGERS: u16 = 0x0080;
const CAPABILITY_HD_HAPTICS: u16 = 0x0100;
const CAPABILITY_SPEAKER: u16 = 0x0200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ArrivalSignature {
    controller_kind: u8,
    emulation: u8,
    capabilities: u16,
}

/// The controller the host pretends to have in each slot: 0 decides by itself, 1 is an Xbox 360
/// controller, 2 a DualShock 4 and 3 a DualSense.
pub static EMULATION: [AtomicU8; 4] = [const { AtomicU8::new(0) }; 4];

/// What the settings show about a connected controller.
#[derive(Clone, Debug, PartialEq)]
pub struct Pad {
    pub name: String,
    pub battery: Option<u8>,
    pub charging: bool,
}

static PADS: Mutex<[Option<Pad>; 4]> = Mutex::new([const { None }; 4]);

/// Which session filled `PADS`, so an older one that ends late leaves them alone.
static OWNER: AtomicU32 = AtomicU32::new(0);

/// The controllers of the running session, by slot.
pub fn pads() -> [Option<Pad>; 4] {
    PADS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[derive(Default)]
struct SlotRuntime {
    arrival: Option<ArrivalSignature>,
    touches: [Option<(u16, u16)>; 2],
    battery: Option<(u8, u8)>,
    gyro: MotionPacer,
    accel: MotionPacer,
}

/// Paces motion samples to the rate the host asked for, like the iOS client.
///
/// Due times advance by the interval instead of restarting at each send.
/// Controller reports rarely land exactly on a deadline, so counting from the
/// last send would turn a 100 Hz request into 83 Hz with 4 ms reports.
#[derive(Default)]
struct MotionPacer {
    rate_hz: u16,
    next_due: Option<Instant>,
}

impl MotionPacer {
    /// A new rate starts at the next sample. Repeating the current rate, which
    /// the host may do, keeps the schedule.
    fn set_rate(&mut self, rate_hz: u16) {
        if rate_hz != self.rate_hz {
            self.next_due = None;
        }
        self.rate_hz = rate_hz;
    }

    /// Returns whether a sample is due at `now` and schedules the next one.
    fn take_due(&mut self, now: Instant) -> bool {
        if self.rate_hz == 0 {
            return false;
        }
        let due = self.next_due.unwrap_or(now);
        if now < due {
            return false;
        }
        let interval = Duration::from_nanos(1_000_000_000_u64.div_ceil(u64::from(self.rate_hz)));
        // Never schedule in the past, so a gap is not followed by a burst.
        self.next_due = Some((due + interval).max(now));
        true
    }
}

fn axis(v: f32) -> i16 {
    let v = v.clamp(-1.0, 1.0);
    (v * if v < 0.0 { 32768.0 } else { 32767.0 }).round() as i16
}

// Input and output share the hub's device IDs. Keep slots stable when a lower
// numbered controller disconnects, so feedback still targets the reported pad.
pub struct SessionGamepads {
    hub: ControllerHub,
    slots: [Option<String>; 4],
    runtimes: [SlotRuntime; 4],
    started_at: Instant,
    owner: u32,
}

impl SessionGamepads {
    pub fn new() -> Self {
        Self {
            hub: ControllerHub::start(),
            slots: Default::default(),
            runtimes: Default::default(),
            started_at: Instant::now(),
            owner: OWNER.fetch_add(1, Ordering::Relaxed) + 1,
        }
    }

    /// Collects the full gamepad snapshot, due IMU motion packets, touchpad
    /// move packets, and any changed reliable extended messages in a single
    /// snapshot lock + slot sync, reusing caller buffers to avoid per-tick
    /// heap allocations on the 1000Hz gamepad path.
    pub fn collect_tick(
        &mut self,
        now: Instant,
        sequence: u8,
        report_buf: &mut Vec<u8>,
        motion_buf: &mut Vec<[u8; 19]>,
        touch_move_buf: &mut Vec<[u8; 8]>,
        reliable_buf: &mut Vec<Vec<u8>>,
    ) -> bool {
        let timestamp_us = now.duration_since(self.started_at).as_micros() as u32;
        let slots = &mut self.slots;
        let runtimes = &mut self.runtimes;
        report_buf.clear();
        motion_buf.clear();
        touch_move_buf.clear();
        reliable_buf.clear();
        let (slots_changed, has_report) = self.hub.with_controllers(|controllers| {
            let slots_changed = sync_slots(slots, runtimes, controllers);
            let matched = match_slots(slots, controllers);
            drain_extended_reliable_into(&matched, runtimes, touch_move_buf, reliable_buf);
            drain_extended_motion_into(&matched, runtimes, now, timestamp_us, motion_buf);
            let has_report = encode_full_snapshot_into(&matched, sequence, report_buf);
            // Both only change with a controller or its battery, never with input.
            if slots_changed || reliable_buf.iter().any(|m| m[0] != GAMEPAD_TOUCH_KIND) {
                *PADS.lock().unwrap_or_else(|e| e.into_inner()) = matched.map(|pad| {
                    pad.map(|pad| Pad {
                        name: pad.name.clone(),
                        battery: pad.battery_percent,
                        charging: pad.charging,
                    })
                });
            }
            (slots_changed, has_report)
        });
        if slots_changed {
            self.update_motion_wanted();
        }
        has_report
    }

    fn update_motion_wanted(&self) {
        self.hub.set_motion_wanted(
            self.runtimes
                .iter()
                .any(|runtime| runtime.gyro.rate_hz > 0 || runtime.accel.rate_hz > 0),
        );
    }

    pub fn input_events(&self) -> async_channel::Receiver<()> {
        self.hub.input_events()
    }

    pub fn feedback(&mut self, feedback: GamepadFeedback) {
        if let GamepadFeedback::SensorRate {
            slot,
            sensor,
            rate_hz,
        } = &feedback
        {
            if let Some(runtime) = self.runtimes.get_mut(usize::from(*slot)) {
                match *sensor {
                    0 => runtime.gyro.set_rate(*rate_hz),
                    1 => runtime.accel.set_rate(*rate_hz),
                    _ => {}
                }
            }
            self.update_motion_wanted();
            return;
        }
        let slot = match &feedback {
            GamepadFeedback::Rumble { slot, .. }
            | GamepadFeedback::TriggerRumble { slot, .. }
            | GamepadFeedback::Led { slot, .. }
            | GamepadFeedback::SensorRate { slot, .. }
            | GamepadFeedback::AdaptiveTriggers { slot, .. }
            | GamepadFeedback::Haptics { slot, .. }
            | GamepadFeedback::Unknown { slot, .. } => *slot,
        };
        if let Some(Some(id)) = self.slots.get(usize::from(slot)) {
            self.hub.send(ControllerCommand::HostFeedback {
                id: id.clone(),
                feedback,
            });
        }
    }
}

impl Drop for SessionGamepads {
    fn drop(&mut self) {
        if OWNER.load(Ordering::Relaxed) != self.owner {
            return;
        }
        *PADS.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
    }
}

fn match_slots<'a>(
    slots: &[Option<String>; 4],
    controllers: &'a [ControllerState],
) -> [Option<&'a ControllerState>; 4] {
    std::array::from_fn(|slot| {
        let id = slots[slot].as_deref()?;
        controllers.iter().find(|pad| pad.id == id)
    })
}

fn encode_full_snapshot_into(
    matched: &[Option<&ControllerState>; 4],
    sequence: u8,
    out: &mut Vec<u8>,
) -> bool {
    out.clear();
    out.reserve(3 + 4 * 13);
    out.extend_from_slice(&[2, sequence, 0]);
    for (slot, pad) in matched.iter().enumerate() {
        let Some(pad) = pad else {
            continue;
        };
        out[2] |= 1 << slot;
        append_record(out, pad);
    }
    out[2] != 0
}

#[cfg(test)]
fn encode_full_snapshot(
    slots: &mut [Option<String>; 4],
    controllers: &[ControllerState],
    sequence: u8,
) -> Option<Vec<u8>> {
    update_slots(slots, controllers);
    let matched = match_slots(slots, controllers);
    let mut out = Vec::with_capacity(3 + controllers.len().min(4) * 13);
    encode_full_snapshot_into(&matched, sequence, &mut out).then_some(out)
}

fn arrival_signature(pad: &ControllerState, slot: usize) -> ArrivalSignature {
    let controller_kind = match pad.kind {
        ControllerKind::DualSense | ControllerKind::DualSenseEdge => 3,
        ControllerKind::DualShock4 => 2,
        ControllerKind::Generic => 0,
    };
    let mut capabilities = CAPABILITY_RUMBLE;
    if pad.has_touchpad {
        capabilities |= CAPABILITY_TOUCHPAD;
    }
    if pad.has_imu {
        capabilities |= CAPABILITY_GYRO | CAPABILITY_ACCEL;
    }
    if pad.has_hid_output && pad.kind.is_playstation() {
        capabilities |= CAPABILITY_RGB_LED;
    }
    if pad.battery_percent.is_some() {
        capabilities |= CAPABILITY_BATTERY;
    }
    if pad.has_adaptive_triggers {
        capabilities |= CAPABILITY_ADAPTIVE_TRIGGERS;
    }
    if pad.kind.is_dualsense() {
        capabilities |= CAPABILITY_HD_HAPTICS | CAPABILITY_SPEAKER;
    }
    ArrivalSignature {
        controller_kind,
        // Auto lets DualSense-capable hosts spawn native DualSense while
        // older ViGEm hosts fall back cleanly to DualShock 4.
        emulation: EMULATION[slot].load(Ordering::Relaxed),
        capabilities,
    }
}

fn battery_wire(pad: &ControllerState) -> Option<(u8, u8)> {
    let percent = pad.battery_percent?.min(100);
    let state = if pad.transport == Some(Transport::Usb) && !pad.charging && percent == 100 {
        4 // Wired
    } else if pad.charging {
        2 // Charging
    } else if percent == 100 {
        3 // Full
    } else {
        1 // Discharging
    };
    Some((state, percent))
}

#[cfg(test)]
fn drain_extended_reliable_for_slots(
    slots: &[Option<String>; 4],
    runtimes: &mut [SlotRuntime; 4],
    controllers: &[ControllerState],
) -> Vec<Vec<u8>> {
    let matched = match_slots(slots, controllers);
    let mut touch_moves = Vec::new();
    let mut out = Vec::new();
    drain_extended_reliable_into(&matched, runtimes, &mut touch_moves, &mut out);
    out
}

fn drain_extended_reliable_into(
    matched: &[Option<&ControllerState>; 4],
    runtimes: &mut [SlotRuntime; 4],
    touch_moves: &mut Vec<[u8; 8]>,
    out: &mut Vec<Vec<u8>>,
) {
    for (slot, pad) in matched.iter().enumerate() {
        let Some(pad) = pad else {
            continue;
        };
        let slot_u8 = slot as u8;
        let runtime = &mut runtimes[slot];
        let arrival = arrival_signature(pad, slot);
        if runtime.arrival != Some(arrival) {
            runtime.arrival = Some(arrival);
            runtime.battery = None;
            let caps = arrival.capabilities.to_le_bytes();
            out.push(vec![
                GAMEPAD_ARRIVAL_KIND,
                slot_u8,
                arrival.controller_kind,
                arrival.emulation,
                caps[0],
                caps[1],
            ]);
        }
        if pad.has_touchpad {
            for (pointer, touch) in pad.touches.iter().enumerate() {
                let next = touch.active.then(|| {
                    (
                        (touch.norm_x() * 65535.0).round() as u16,
                        (touch.norm_y() * 65535.0).round() as u16,
                    )
                });
                let previous = runtime.touches[pointer];
                if next == previous {
                    continue;
                }
                let (event, (x, y)) = match (previous, next) {
                    (None, Some(pos)) => (0u8, pos),
                    (Some(_), Some(pos)) => (1u8, pos),
                    (Some(pos), None) => (2u8, pos),
                    (None, None) => continue,
                };
                runtime.touches[pointer] = next;
                let xb = x.to_le_bytes();
                let yb = y.to_le_bytes();
                let msg = [
                    GAMEPAD_TOUCH_KIND,
                    slot_u8,
                    pointer as u8,
                    event,
                    xb[0],
                    xb[1],
                    yb[0],
                    yb[1],
                ];
                if event == 1 {
                    // Touch::Move is replaceable motion and belongs on UDP
                    // (matching the agent's InputLane::PointerMotion routing)
                    // with zero heap allocation per 1000Hz touchpad sample.
                    touch_moves.push(msg);
                } else {
                    out.push(msg.to_vec());
                }
            }
        }
        if let Some(battery) = battery_wire(pad)
            && runtime.battery != Some(battery)
        {
            runtime.battery = Some(battery);
            out.push(vec![GAMEPAD_BATTERY_KIND, slot_u8, battery.0, battery.1]);
        }
    }
}

#[cfg(test)]
fn drain_extended_motion_for_slots(
    slots: &[Option<String>; 4],
    runtimes: &mut [SlotRuntime; 4],
    controllers: &[ControllerState],
    now: Instant,
    timestamp_us: u32,
) -> Vec<Vec<u8>> {
    let matched = match_slots(slots, controllers);
    let mut fixed = Vec::new();
    drain_extended_motion_into(&matched, runtimes, now, timestamp_us, &mut fixed);
    fixed.into_iter().map(|m| m.to_vec()).collect()
}

fn drain_extended_motion_into(
    matched: &[Option<&ControllerState>; 4],
    runtimes: &mut [SlotRuntime; 4],
    now: Instant,
    timestamp_us: u32,
    out: &mut Vec<[u8; 19]>,
) {
    for (slot, pad) in matched.iter().enumerate() {
        let Some(pad) = pad else {
            continue;
        };
        if !pad.has_imu {
            continue;
        }
        let slot_u8 = slot as u8;
        let runtime = &mut runtimes[slot];
        let ts = timestamp_us.to_le_bytes();
        if pad.imu.gyro.iter().all(|v| v.is_finite()) && runtime.gyro.take_due(now) {
            let mut msg = [0u8; 19];
            msg[0] = GAMEPAD_MOTION_KIND;
            msg[1] = slot_u8;
            msg[2] = 0;
            msg[3..7].copy_from_slice(&ts);
            msg[7..11].copy_from_slice(&pad.imu.gyro[0].to_le_bytes());
            msg[11..15].copy_from_slice(&pad.imu.gyro[1].to_le_bytes());
            msg[15..19].copy_from_slice(&pad.imu.gyro[2].to_le_bytes());
            out.push(msg);
        }
        if pad.imu.accel.iter().all(|v| v.is_finite()) && runtime.accel.take_due(now) {
            let mut msg = [0u8; 19];
            msg[0] = GAMEPAD_MOTION_KIND;
            msg[1] = slot_u8;
            msg[2] = 1;
            msg[3..7].copy_from_slice(&ts);
            msg[7..11].copy_from_slice(&pad.imu.accel[0].to_le_bytes());
            msg[11..15].copy_from_slice(&pad.imu.accel[1].to_le_bytes());
            msg[15..19].copy_from_slice(&pad.imu.accel[2].to_le_bytes());
            out.push(msg);
        }
    }
}

/// Clears per-slot extended state whenever a slot's controller changes.
/// Returns whether any slot changed.
fn sync_slots(
    slots: &mut [Option<String>; 4],
    runtimes: &mut [SlotRuntime; 4],
    controllers: &[ControllerState],
) -> bool {
    let changed = update_slots(slots, controllers);
    for (slot, runtime) in runtimes.iter_mut().enumerate() {
        if changed & (1 << slot) != 0 {
            *runtime = SlotRuntime::default();
        }
    }
    changed != 0
}

/// Returns a bitmask of slots whose controller changed.
fn update_slots(slots: &mut [Option<String>; 4], controllers: &[ControllerState]) -> u8 {
    let mut changed = 0;
    for (slot, id) in slots.iter_mut().enumerate() {
        if id
            .as_ref()
            .is_some_and(|id| !controllers.iter().any(|pad| &pad.id == id))
        {
            *id = None;
            changed |= 1 << slot;
        }
    }
    for pad in controllers {
        if slots.iter().any(|id| id.as_ref() == Some(&pad.id)) {
            continue;
        }
        if let Some((slot, id)) = slots.iter_mut().enumerate().find(|(_, id)| id.is_none()) {
            *id = Some(pad.id.clone());
            changed |= 1 << slot;
        }
    }
    changed
}

// A sparse report cannot remove an omitted slot. Send membership changes on
// the reliable lane, including attachment and partial controller detach.
#[cfg(test)]
pub(crate) fn sparse_snapshot_for_update(
    previous: Option<&[u8]>,
    full: &[u8],
    full_due: bool,
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    sparse_snapshot_for_update_into(previous, full, full_due, &mut out).then_some(out)
}

/// Touches whose Down is queued behind a paste. The host treats a Move without
/// a contact as a new touch, so their moves must not go ahead over UDP.
#[derive(Default)]
pub(crate) struct LateTouches([[bool; 2]; 4]);

impl LateTouches {
    pub(crate) fn queued(&mut self, message: &[u8], pasting: bool) {
        if pasting
            && let [GAMEPAD_TOUCH_KIND, slot, pointer, 0, ..] = *message
            && let Some(late) = self.touch(slot, pointer)
        {
            *late = true;
        }
    }

    pub(crate) fn skips_move(&mut self, message: &[u8; 8]) -> bool {
        self.touch(message[1], message[2]).is_some_and(|late| *late)
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    fn touch(&mut self, slot: u8, pointer: u8) -> Option<&mut bool> {
        self.0
            .get_mut(usize::from(slot))?
            .get_mut(usize::from(pointer))
    }
}

pub(crate) fn sparse_snapshot_for_update_into(
    previous: Option<&[u8]>,
    full: &[u8],
    full_due: bool,
    out: &mut Vec<u8>,
) -> bool {
    if full_due || previous.and_then(|snapshot| snapshot.get(2)) != full.get(2) {
        return false;
    }
    sparse_snapshot_from_full_into(full, out)
}

/// Converts the fixed-width full gamepad snapshot into the compact sparse
/// wire form. Sparse records are absolute replacement state for their slots;
/// zero-valued fields are omitted, while omitted slots remain unchanged.
#[cfg(test)]
pub(crate) fn sparse_snapshot_from_full(full: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    sparse_snapshot_from_full_into(full, &mut out).then_some(out)
}

pub(crate) fn sparse_snapshot_from_full_into(full: &[u8], out: &mut Vec<u8>) -> bool {
    if full.len() < 3 || full[0] != 2 {
        return false;
    }
    let sequence = full[1];
    let mask = full[2];
    if mask & !0x0f != 0 {
        return false;
    }
    let count = mask.count_ones() as usize;
    if full.len() != 3 + count * 13 {
        return false;
    }
    out.clear();
    out.reserve(3 + count * 15);
    out.extend_from_slice(&[12, sequence, mask]);
    for slot in 0..count {
        let record = &full[3 + slot * 13..3 + (slot + 1) * 13];
        let buttons = u16::from_le_bytes([record[0], record[1]]);
        let left = record[2];
        let right = record[3];
        let axes = [
            i16::from_le_bytes([record[4], record[5]]),
            i16::from_le_bytes([record[6], record[7]]),
            i16::from_le_bytes([record[8], record[9]]),
            i16::from_le_bytes([record[10], record[11]]),
        ];
        let ds4_flags = record[12];
        let mut fields = 0u8;
        if buttons != 0 {
            fields |= 1;
        }
        if left != 0 {
            fields |= 2;
        }
        if right != 0 {
            fields |= 4;
        }
        for (bit, axis) in axes.iter().enumerate() {
            if *axis != 0 {
                fields |= 8 << bit;
            }
        }
        if ds4_flags != 0 {
            fields |= 128;
        }
        out.push(fields);
        if buttons != 0 {
            let mut compact = buttons;
            loop {
                let byte = (compact & 0x7f) as u8;
                compact >>= 7;
                out.push(if compact == 0 { byte } else { byte | 0x80 });
                if compact == 0 {
                    break;
                }
            }
        }
        if left != 0 {
            out.push(left);
        }
        if right != 0 {
            out.push(right);
        }
        for axis in axes {
            if axis != 0 {
                out.extend_from_slice(&axis.to_le_bytes());
            }
        }
        if ds4_flags != 0 {
            out.push(ds4_flags);
        }
    }
    true
}

fn append_record(out: &mut Vec<u8>, pad: &ControllerState) {
    let b = &pad.buttons;
    let mut buttons = 0u16;
    for (pressed, flag) in [
        (b.cross, 0x1000),
        (b.circle, 0x2000),
        (b.square, 0x4000),
        (b.triangle, 0x8000),
        (b.l1, 0x0100),
        (b.r1, 0x0200),
        (b.create, 0x0020),
        (b.options, 0x0010),
        (b.l3, 0x0040),
        (b.r3, 0x0080),
        (b.dpad_up, 0x0001),
        (b.dpad_down, 0x0002),
        (b.dpad_left, 0x0004),
        (b.dpad_right, 0x0008),
        (b.ps, 0x0400),
    ] {
        if pressed {
            buttons |= flag;
        }
    }
    out.extend_from_slice(&buttons.to_le_bytes());
    out.push(pad.l2_analog);
    out.push(pad.r2_analog);
    // Hub sticks use +Y up, as required by the host wire format.
    for v in [
        pad.left_stick[0],
        pad.left_stick[1],
        pad.right_stick[0],
        pad.right_stick[1],
    ] {
        out.extend_from_slice(&axis(v).to_le_bytes());
    }
    let ds4_flags = if pad.kind.is_playstation() {
        let mut flags = 0x01u8;
        if b.l2 || pad.l2_analog > 0 {
            flags |= 0x02;
        }
        if b.r2 || pad.r2_analog > 0 {
            flags |= 0x04;
        }
        if b.touchpad {
            flags |= 0x08;
        }
        flags
    } else {
        0
    };
    out.push(ds4_flags);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller_hub::preview_dualsense_state;
    use crate::dualsense::{DualSenseColorway, DualSenseOutput};

    #[test]
    fn only_moves_of_touches_that_start_during_a_paste_are_skipped() {
        let message = |pointer, event| [GAMEPAD_TOUCH_KIND, 1, pointer, event, 0, 0, 0, 0];
        let mut late = LateTouches::default();
        late.queued(&message(0, 0), false);
        late.queued(&message(1, 0), true);
        assert!(!late.skips_move(&message(0, 1)));
        assert!(late.skips_move(&message(1, 1)));
        late.clear();
        assert!(!late.skips_move(&message(1, 1)));
    }

    #[test]
    fn sparse_snapshot_matches_ios_golden_vectors() {
        let full = [
            2, 9, 4, 0x01, 0x10, 7, 8, 0x00, 0x80, 0xff, 0x7f, 0xff, 0xff, 0x01, 0x00, 0x0b,
        ];
        assert_eq!(
            sparse_snapshot_from_full(&full),
            Some(vec![
                12, 9, 4, 0xff, 0x81, 0x20, 7, 8, 0x00, 0x80, 0xff, 0x7f, 0xff, 0xff, 0x01, 0x00,
                0x0b,
            ])
        );

        let compact = [2, 10, 2, 0, 0, 0, 7, 0xfe, 0xff, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            sparse_snapshot_from_full(&compact),
            Some(vec![12, 10, 2, 12, 7, 0xfe, 0xff])
        );
        assert_eq!(sparse_snapshot_from_full(&[2, 0, 0]), Some(vec![12, 0, 0]));
        assert_eq!(sparse_snapshot_from_full(&[12, 0, 0]), None);
        assert_eq!(sparse_snapshot_from_full(&[2, 0, 0x10]), None);
        assert_eq!(sparse_snapshot_from_full(&[2, 0, 1]), None);
    }

    #[test]
    fn membership_changes_use_reliable_full_snapshots_between_periodic_refreshes() {
        let full = |sequence, mask: u8| {
            let mut report = vec![2, sequence, mask];
            report.resize(3 + mask.count_ones() as usize * 13, 0);
            report
        };
        let attached = full(1, 0b0011);
        assert_eq!(sparse_snapshot_for_update(None, &attached, false), None);
        let detached = full(2, 0b0010);
        assert_eq!(
            sparse_snapshot_for_update(Some(&attached), &detached, false),
            None
        );
        let mut released = full(3, 0b0010);
        released[3] = 1;
        assert_eq!(
            sparse_snapshot_for_update(Some(&detached), &released, false),
            sparse_snapshot_from_full(&released)
        );
        let reattached = full(4, 0b0011);
        assert_eq!(
            sparse_snapshot_for_update(Some(&released), &reattached, false),
            None
        );
        assert_eq!(
            sparse_snapshot_for_update(Some(&released), &released, true),
            None
        );
    }

    #[test]
    fn disconnect_keeps_feedback_slots_on_the_reported_controller() {
        let mut first = preview_dualsense_state(
            0.0,
            DualSenseOutput::default(),
            false,
            DualSenseColorway::MIDNIGHT_BLACK,
        );
        first.id = "first".into();
        let mut second = first.clone();
        second.id = "second".into();
        let mut slots = Default::default();
        update_slots(&mut slots, &[first, second.clone()]);
        update_slots(&mut slots, &[second]);
        assert_eq!(slots, [None, Some("second".into()), None, None]);
    }

    #[test]
    fn encode_full_snapshot_matches_expected_wire_format_without_cloning_snapshot() {
        let mut pad = preview_dualsense_state(
            0.0,
            DualSenseOutput::default(),
            false,
            DualSenseColorway::MIDNIGHT_BLACK,
        );
        pad.id = "hid:dualsense-0".into();
        pad.buttons.cross = true;
        pad.left_stick = [0.5, -0.5];
        pad.l2_analog = 128;
        let mut slots = Default::default();
        let bytes = encode_full_snapshot(&mut slots, std::slice::from_ref(&pad), 7).unwrap();
        assert_eq!(bytes.len(), 3 + 13);
        assert_eq!(&bytes[..3], &[2, 7, 1]);
        assert_eq!(slots[0].as_deref(), Some("hid:dualsense-0"));
        assert!(encode_full_snapshot(&mut slots, &[], 8).is_none());
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path apps/nanoctl/Cargo.toml benchmark_gamepad_250hz_snapshot_zero_clone -- --ignored --nocapture --test-threads=1"]
    fn benchmark_gamepad_250hz_snapshot_zero_clone() {
        use crate::controller_hub::ControllerSnapshot;
        use std::sync::Mutex;
        use std::time::Instant;

        const TICKS: usize = 50_000; // 200s of 250Hz 2-player DualSense gaming
        let controllers: Vec<ControllerState> = (0..2)
            .map(|idx| {
                let mut pad = preview_dualsense_state(
                    0.0,
                    DualSenseOutput::default(),
                    false,
                    DualSenseColorway::MIDNIGHT_BLACK,
                );
                pad.id = format!("hid:dualsense-usb-{idx}");
                pad.buttons.cross = idx == 0;
                pad.left_stick = [0.42, -0.37];
                pad.r2_analog = 200;
                pad
            })
            .collect();
        let snap = Mutex::new(ControllerSnapshot {
            controllers,
            hid_available: true,
            hid_error: None,
        });

        // Baseline: clone entire ControllerSnapshot on every 250Hz tick + un-presized Vec
        let mut slots_old = Default::default();
        let t_old = Instant::now();
        let mut old_bytes = 0usize;
        for tick in 0..TICKS {
            let cloned = snap.lock().unwrap().clone().controllers;
            update_slots(&mut slots_old, &cloned);
            let mut out = vec![2, tick as u8, 0];
            for (slot, id) in slots_old.iter().enumerate() {
                if let Some(pad) = cloned.iter().find(|pad| Some(&pad.id) == id.as_ref()) {
                    out[2] |= 1 << slot;
                    append_record(&mut out, pad);
                }
            }
            let sparse = sparse_snapshot_from_full(&out).unwrap();
            old_bytes += std::hint::black_box(sparse.len());
        }
        let old_ms = t_old.elapsed().as_secs_f64() * 1000.0;

        // Candidate: borrow controllers under snapshot lock + pre-sized buffers
        let mut slots_new = Default::default();
        let t_new = Instant::now();
        let mut new_bytes = 0usize;
        for tick in 0..TICKS {
            let out = {
                let guard = snap.lock().unwrap();
                encode_full_snapshot(&mut slots_new, &guard.controllers, tick as u8).unwrap()
            };
            let sparse = sparse_snapshot_from_full(&out).unwrap();
            new_bytes += std::hint::black_box(sparse.len());
        }
        let new_ms = t_new.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(old_bytes, new_bytes);

        eprintln!(
            "[gamepad-250hz-snapshot] {TICKS} 250Hz ticks (2 DualSense): clone_snapshot={old_ms:.3}ms borrow_zero_clone={new_ms:.3}ms speedup={:.2}x",
            old_ms / new_ms.max(1e-6),
        );
    }

    #[test]
    fn sparse_snapshot_into_reuses_buffer_and_matches_allocating_wire_bytes() {
        let mut prev = vec![2, 1, 0b0011];
        prev.resize(3 + 2 * 13, 0);
        let mut full = prev.clone();
        full[1] = 2;
        full[3] = 0x10;
        full[4] = 0x30;
        full[5] = 200;
        full[7..9].copy_from_slice(&12_345i16.to_le_bytes());
        full[16] = 0x04;
        full[19] = 180;
        full[22..24].copy_from_slice(&(-9_000i16).to_le_bytes());

        let expected = sparse_snapshot_for_update(Some(&prev), &full, false).unwrap();
        let mut scratch = Vec::with_capacity(64);
        let initial_ptr = scratch.as_ptr();
        for seq in 2..20u8 {
            full[1] = seq;
            assert!(sparse_snapshot_for_update_into(
                Some(&prev),
                &full,
                false,
                &mut scratch
            ));
            if seq == 2 {
                assert_eq!(scratch, expected);
            }
            assert_eq!(scratch.as_ptr(), initial_ptr);
        }
        assert!(!sparse_snapshot_for_update_into(
            Some(&prev),
            &full,
            true,
            &mut scratch
        ));
    }

    #[test]
    #[ignore = "timing benchmark: run with --release -- --ignored --nocapture"]
    fn benchmark_250hz_gamepad_sparse_udp_zero_alloc() {
        use crate::protocol::{
            UDP_HEADER_LEN, UDP_PROTO_VERSION, UdpPacketKind, encode_udp_packet,
        };
        use std::hint::black_box;
        use std::time::Instant;

        let mut prev = vec![2, 0, 0b0011];
        prev.resize(3 + 2 * 13, 0);
        let mut reports: Vec<Vec<u8>> = (0..64u8)
            .map(|i| {
                let mut r = vec![2, i, 0b0011];
                r.resize(3 + 2 * 13, 0);
                r[3] = i & 0x7f;
                r[4] = (i.wrapping_mul(3)) & 0x3f;
                r[5] = i.wrapping_mul(4);
                r[6] = 255 - i.wrapping_mul(3);
                r[7..9].copy_from_slice(&((i as i16) * 400 - 12_000).to_le_bytes());
                r[9..11].copy_from_slice(&((i as i16) * 300 - 8_000).to_le_bytes());
                r[16] = (i.wrapping_mul(7)) & 0x7f;
                r[19] = i.wrapping_mul(2);
                r[20..22].copy_from_slice(&((i as i16) * 350 - 10_000).to_le_bytes());
                r
            })
            .collect();
        let token = 0x1122_3344_5566_7788u64;
        let ticks = 100_000usize;

        // Baseline: sparse_snapshot_for_update + report.clone() + encode_udp_packet (3 allocs/tick)
        let t0 = Instant::now();
        let mut old_acc = 0u64;
        let mut last_old: Option<Vec<u8>> = Some(prev.clone());
        for i in 0..ticks {
            let report = &reports[i & 63];
            let sparse = sparse_snapshot_for_update(last_old.as_deref(), report, false).unwrap();
            last_old = Some(report.clone());
            let pkt = encode_udp_packet(UdpPacketKind::Input, 0, token, &sparse);
            old_acc = old_acc.wrapping_add(black_box(pkt[pkt.len() - 1]) as u64);
        }
        let old_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // Optimized: sparse_snapshot_for_update_into + stack UDP encode (0 allocs/tick)
        let t1 = Instant::now();
        let mut new_acc = 0u64;
        let mut sparse_buf = Vec::with_capacity(64);
        let mut udp_buf = [0u8; 80];
        let mut last_new = &prev[..];
        for i in 0..ticks {
            let report = &reports[i & 63];
            assert!(sparse_snapshot_for_update_into(
                Some(last_new),
                report,
                false,
                &mut sparse_buf
            ));
            last_new = report.as_slice();
            let total = UDP_HEADER_LEN + sparse_buf.len();
            udp_buf[0] = (UDP_PROTO_VERSION << 6) | (UdpPacketKind::Input as u8 & 0x3F);
            udp_buf[1] = 0;
            udp_buf[2..10].copy_from_slice(&token.to_le_bytes());
            udp_buf[10..total].copy_from_slice(&sparse_buf);
            new_acc = new_acc.wrapping_add(black_box(udp_buf[total - 1]) as u64);
        }
        let new_ms = t1.elapsed().as_secs_f64() * 1000.0;
        let _ = &mut reports;

        assert_eq!(old_acc, new_acc);
        println!(
            "[gamepad-250hz-udp] {ticks} 250Hz ticks (2 DualSense): old_3alloc={old_ms:.2}ms new_0alloc={new_ms:.2}ms speedup={:.2}x (300k -> 0 heap allocs)",
            old_ms / new_ms,
        );
    }

    #[test]
    fn motion_samples_hold_the_requested_rate_between_report_boundaries() {
        let sent_times = |report_ms: u64, total_ms: u64| {
            let start = Instant::now();
            let mut pacer = MotionPacer::default();
            pacer.set_rate(100);
            (0..total_ms)
                .step_by(report_ms as usize)
                .filter(|ms| pacer.take_due(start + Duration::from_millis(*ms)))
                .collect::<Vec<_>>()
        };
        // 250 Hz reports cannot hit every 10 ms deadline, but the average holds.
        assert_eq!(sent_times(4, 41), vec![0, 12, 20, 32, 40]);
        assert_eq!(sent_times(4, 10_000).len(), 1_000);
        assert_eq!(sent_times(1, 10_000).len(), 1_000);
    }

    #[test]
    fn motion_pacer_restarts_on_rate_changes_and_does_not_burst_after_a_gap() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut pacer = MotionPacer::default();
        assert!(!pacer.take_due(at(0)));

        // A faster rate must not wait out the old one-second deadline.
        pacer.set_rate(1);
        assert!(pacer.take_due(at(0)));
        assert!(!pacer.take_due(at(5)));
        pacer.set_rate(100);
        assert!(pacer.take_due(at(5)));

        // The host repeating its request keeps the schedule.
        pacer.set_rate(100);
        assert!(!pacer.take_due(at(9)));
        assert!(pacer.take_due(at(15)));

        // 40 samples were missed. At most one is made up.
        let sent = (415..435).filter(|ms| pacer.take_due(at(*ms))).count();
        assert_eq!(sent, 3);

        // Stopping and restarting samples immediately.
        pacer.set_rate(0);
        assert!(!pacer.take_due(at(500)));
        pacer.set_rate(100);
        assert!(pacer.take_due(at(501)));
    }

    #[test]
    fn dualsense_sets_playstation_flags_and_emits_extended_arrival_touch_battery_and_motion() {
        let mut pad = preview_dualsense_state(
            0.0,
            DualSenseOutput::default(),
            false,
            DualSenseColorway::MIDNIGHT_BLACK,
        );
        pad.id = "sony-0".into();
        pad.buttons.l2 = true;
        pad.buttons.r2 = false;
        pad.r2_analog = 0;
        pad.buttons.touchpad = true;
        pad.touches[0] = crate::dualsense::TouchPoint {
            id: 1,
            active: true,
            x: 960,
            y: 540,
            max_x: 1920,
            max_y: 1080,
        };
        pad.touches[1].active = false;
        pad.battery_percent = Some(80);
        pad.charging = true;
        pad.imu.gyro = [0.5, -0.25, 1.0];
        pad.imu.accel = [0.0, 1.0, 0.0];

        let mut record = Vec::new();
        append_record(&mut record, &pad);
        assert_eq!(record.len(), 13);
        assert_eq!(record[12], 0x01 | 0x02 | 0x08);

        let slots = [Some("sony-0".into()), None, None, None];
        let mut runtimes: [SlotRuntime; 4] = Default::default();
        let reliable =
            drain_extended_reliable_for_slots(&slots, &mut runtimes, std::slice::from_ref(&pad));
        assert_eq!(reliable.len(), 3);
        assert_eq!(reliable[0][0], GAMEPAD_ARRIVAL_KIND);
        assert_eq!(reliable[0][2], 3); // DualSense
        assert_eq!(reliable[0][3], 0); // Auto
        let caps = u16::from_le_bytes([reliable[0][4], reliable[0][5]]);
        assert_ne!(caps & CAPABILITY_ADAPTIVE_TRIGGERS, 0);
        assert_ne!(caps & CAPABILITY_HD_HAPTICS, 0);
        assert_ne!(caps & CAPABILITY_SPEAKER, 0);
        assert_eq!(reliable[1][0], GAMEPAD_TOUCH_KIND);
        assert_eq!(reliable[1][3], 0); // Down
        assert_eq!(reliable[2], vec![GAMEPAD_BATTERY_KIND, 0, 2, 80]);

        // Unchanged state does not re-emit reliable packets.
        assert!(
            drain_extended_reliable_for_slots(&slots, &mut runtimes, std::slice::from_ref(&pad))
                .is_empty()
        );

        // Touch::Move routes to the zero-alloc UDP touch_moves buffer, while
        // Touch::Up stays on the reliable buffer.
        pad.touches[0].x = 1200;
        let mut touch_moves = Vec::new();
        let mut reliable_after_move = Vec::new();
        let matched = match_slots(&slots, std::slice::from_ref(&pad));
        drain_extended_reliable_into(
            &matched,
            &mut runtimes,
            &mut touch_moves,
            &mut reliable_after_move,
        );
        assert_eq!(touch_moves.len(), 1);
        assert_eq!(touch_moves[0][0], GAMEPAD_TOUCH_KIND);
        assert_eq!(touch_moves[0][3], 1); // Move
        assert!(reliable_after_move.is_empty());

        pad.touches[0].active = false;
        touch_moves.clear();
        let matched = match_slots(&slots, std::slice::from_ref(&pad));
        drain_extended_reliable_into(
            &matched,
            &mut runtimes,
            &mut touch_moves,
            &mut reliable_after_move,
        );
        assert!(touch_moves.is_empty());
        assert_eq!(reliable_after_move.len(), 1);
        assert_eq!(reliable_after_move[0][0], GAMEPAD_TOUCH_KIND);
        assert_eq!(reliable_after_move[0][3], 2); // Up

        // Motion is gated on host sensor-rate feedback.
        let now = Instant::now();
        assert!(
            drain_extended_motion_for_slots(
                &slots,
                &mut runtimes,
                std::slice::from_ref(&pad),
                now,
                1000
            )
            .is_empty()
        );
        runtimes[0].gyro.set_rate(100);
        runtimes[0].accel.set_rate(100);
        let motion = drain_extended_motion_for_slots(
            &slots,
            &mut runtimes,
            std::slice::from_ref(&pad),
            now,
            1000,
        );
        assert_eq!(motion.len(), 2);
        assert_eq!(motion[0][0], GAMEPAD_MOTION_KIND);
        assert_eq!(motion[0][2], 0);
        assert_eq!(motion[1][0], GAMEPAD_MOTION_KIND);
        assert_eq!(motion[1][2], 1);
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path apps/nanoctl/Cargo.toml benchmark_gamepad_single_pass_zero_alloc_tick -- --ignored --nocapture --test-threads=1"]
    fn benchmark_gamepad_single_pass_zero_alloc_tick() {
        use std::hint::black_box;
        use std::time::Duration;

        let mut pad = preview_dualsense_state(
            0.0,
            DualSenseOutput::default(),
            false,
            DualSenseColorway::MIDNIGHT_BLACK,
        );
        pad.id = "sony-0".into();
        pad.has_imu = true;
        pad.imu.gyro = [0.12, -0.34, 0.56];
        pad.imu.accel = [0.01, 0.98, -0.02];
        let controllers = [pad];

        const TICKS: usize = 50_000;
        let base = Instant::now();
        let mut old_ns = Vec::new();
        let mut new_ns = Vec::new();

        for is_new in [false, true, true, false] {
            let mut slots: [Option<String>; 4] = Default::default();
            let mut runtimes: [SlotRuntime; 4] = Default::default();
            sync_slots(&mut slots, &mut runtimes, &controllers);
            // Warm up arrival/battery so steady-state mirrors 1000Hz gameplay with 1000Hz IMU.
            let _ = drain_extended_reliable_for_slots(&slots, &mut runtimes, &controllers);
            runtimes[0].gyro.set_rate(1000);
            runtimes[0].accel.set_rate(1000);

            let mut report_buf = Vec::with_capacity(64);
            let mut sparse_buf = Vec::with_capacity(64);
            let mut motion_buf = Vec::with_capacity(8);
            let mut reliable_buf = Vec::with_capacity(8);
            let mut last_snapshot = Vec::with_capacity(64);

            let t0 = Instant::now();
            let mut acc = 0usize;
            for i in 0..TICKS {
                let now = base + Duration::from_millis(i as u64 + 1);
                let seq = (i & 0xff) as u8;
                if is_new {
                    report_buf.clear();
                    motion_buf.clear();
                    reliable_buf.clear();
                    sync_slots(&mut slots, &mut runtimes, &controllers);
                    let matched = match_slots(&slots, &controllers);
                    let mut touch_move_buf = Vec::new();
                    drain_extended_reliable_into(
                        &matched,
                        &mut runtimes,
                        &mut touch_move_buf,
                        &mut reliable_buf,
                    );
                    drain_extended_motion_into(
                        &matched,
                        &mut runtimes,
                        now,
                        i as u32 * 1000,
                        &mut motion_buf,
                    );
                    if encode_full_snapshot_into(&matched, seq, &mut report_buf) {
                        let prev = (!last_snapshot.is_empty()).then_some(last_snapshot.as_slice());
                        if sparse_snapshot_for_update_into(
                            prev,
                            &report_buf,
                            false,
                            &mut sparse_buf,
                        ) {
                            acc = acc.wrapping_add(sparse_buf.len());
                        }
                        std::mem::swap(&mut last_snapshot, &mut report_buf);
                    }
                    acc = acc.wrapping_add(motion_buf.len() + reliable_buf.len());
                } else {
                    sync_slots(&mut slots, &mut runtimes, &controllers);
                    let rel =
                        drain_extended_reliable_for_slots(&slots, &mut runtimes, &controllers);
                    sync_slots(&mut slots, &mut runtimes, &controllers);
                    let mot = drain_extended_motion_for_slots(
                        &slots,
                        &mut runtimes,
                        &controllers,
                        now,
                        i as u32 * 1000,
                    );
                    sync_slots(&mut slots, &mut runtimes, &controllers);
                    if let Some(report) = encode_full_snapshot(&mut slots, &controllers, seq) {
                        let prev = (!last_snapshot.is_empty()).then_some(last_snapshot.as_slice());
                        if sparse_snapshot_for_update_into(prev, &report, false, &mut sparse_buf) {
                            acc = acc.wrapping_add(sparse_buf.len());
                        }
                        last_snapshot = report;
                    }
                    acc = acc.wrapping_add(mot.len() + rel.len());
                }
            }
            black_box(acc);
            let ns_per_tick = t0.elapsed().as_nanos() as f64 / TICKS as f64;
            if is_new {
                new_ns.push(ns_per_tick);
            } else {
                old_ns.push(ns_per_tick);
            }
        }

        let old_mean = old_ns.iter().sum::<f64>() / old_ns.len() as f64;
        let new_mean = new_ns.iter().sum::<f64>() / new_ns.len() as f64;
        eprintln!(
            "[bench-gamepad-tick] 1000Hz DualSense + IMU tick (ABBA N={TICKS}): old(3-pass+alloc)={old_mean:.1}ns/tick new(1-pass+zero-alloc)={new_mean:.1}ns/tick speedup={:.2}x",
            old_mean / new_mean.max(0.1),
        );
    }
}
