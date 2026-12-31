#[cfg(feature = "media")]
use std::time::{Duration, Instant};

#[cfg(feature = "media")]
use anyhow::Result;
use serde::Deserialize;

use crate::gamepad_wire::{
    BatteryState, CAPABILITY_ACCEL, CAPABILITY_BATTERY, CAPABILITY_GYRO, CAPABILITY_TOUCHPAD,
    ControllerKind, EmulationMode, FeedbackMessage, InputMessage,
};
#[cfg(feature = "media")]
use crate::gamepad_wire::{CAPABILITY_HD_HAPTICS, GamepadHapticsFrame};

#[cfg(all(feature = "media", any(windows, test)))]
#[path = "gamepad_dualsense.rs"]
mod dualsense;
#[cfg(all(feature = "media", windows))]
#[path = "gamepad_dualsense_windows.rs"]
mod dualsense_windows;
#[cfg(feature = "media")]
#[path = "gamepad_refusals.rs"]
mod refusals;
#[cfg(feature = "media")]
use refusals::Delivery;
#[cfg(feature = "media")]
pub(crate) use refusals::RETRY_INTERVAL;

const MAX_PADS: usize = 4;
const MOTION_RATE_HZ: u16 = 100;
const FEEDBACK_RENEWAL: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Report(u16, u8, u8, i16, i16, i16, i16);

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Ds4Buttons {
    left_trigger_pressed: bool,
    right_trigger_pressed: bool,
    touchpad_pressed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PadKind {
    Xbox360,
    DualShock4,
    DualSense,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PadReport {
    state: Report,
    ds4: Option<Ds4Buttons>,
}

impl PadReport {
    fn kind(self) -> PadKind {
        if self.ds4.is_some() {
            PadKind::DualShock4
        } else {
            PadKind::Xbox360
        }
    }

    /// Only sticks or triggers differ, so the newer report can replace the older.
    #[cfg(feature = "media")]
    fn same_edges(&self, next: &Self) -> bool {
        self.state.0 == next.state.0 && self.ds4 == next.ds4
    }

    fn neutral(kind: PadKind) -> Self {
        Self {
            state: Report::default(),
            ds4: matches!(kind, PadKind::DualShock4 | PadKind::DualSense).then(Ds4Buttons::default),
        }
    }
}

#[derive(Deserialize)]
struct WireDs4Pad {
    slot: usize,
    #[serde(flatten)]
    buttons: Ds4Buttons,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireSnapshot {
    pads: Vec<WirePad>,
    #[serde(default)]
    dual_shock4: Vec<WireDs4Pad>,
}

// Each entry is [slot, buttons, left trigger, right trigger, LX, LY, RX, RY].
#[derive(Deserialize)]
struct WirePad(usize, u16, u8, u8, i16, i16, i16, i16);

#[derive(Debug, Deserialize)]
#[serde(try_from = "WireSnapshot")]
pub struct Snapshot([Option<PadReport>; MAX_PADS], bool, u8);

impl Snapshot {
    /// Returns true when both snapshots carry the same framing (sparse vs full),
    /// active slots, digital button masks, and DualShock flags — meaning only
    /// analog sticks or triggers changed and an older queued frame can be
    /// overwritten in place without losing any button edge.
    #[cfg(feature = "media")]
    pub(crate) fn is_analog_only_update(&self, next: &Self) -> bool {
        self.1 == next.1
            && self.0.iter().zip(&next.0).all(|(a, b)| match (a, b) {
                (None, None) => true,
                (Some(a), Some(b)) => a.same_edges(b),
                _ => false,
            })
    }

    /// Parses wire-v3 gamepad state: u8 sequence, u4 slot mask, then 13 bytes
    /// for each masked slot in ascending order — u16 buttons, u8 LT/RT,
    /// i16 LX/LY/RX/RY, and u8 DualShock flags. In sparse reports masked slots
    /// are absolute replacement state and omitted slots are unchanged.
    pub(crate) fn parse_binary(data: &[u8], sparse: bool) -> Result<Self, &'static str> {
        if data.len() < 2 {
            return Err("truncated gamepad report");
        }
        let sequence = data[0];
        let mask = data[1];
        if mask & !0x0f != 0 {
            return Err("invalid gamepad slot mask");
        }
        let count = mask.count_ones() as usize;
        let mut pads = [None; MAX_PADS];
        let mut offset = 2;
        if !sparse && data.len() - offset != count * 13 {
            return Err("invalid gamepad report length");
        }
        for (slot, pad_entry) in pads.iter_mut().enumerate() {
            if mask & (1 << slot) == 0 {
                continue;
            }
            let (buttons, left_trigger, right_trigger, axes, ds4_flags) = if sparse {
                let Some(&fields) = data.get(offset) else {
                    return Err("truncated sparse gamepad report");
                };
                offset += 1;
                let take = |offset: &mut usize, len: usize| -> Result<&[u8], &'static str> {
                    let end = offset
                        .checked_add(len)
                        .ok_or("invalid sparse gamepad length")?;
                    let bytes = data
                        .get(*offset..end)
                        .ok_or("truncated sparse gamepad report")?;
                    *offset = end;
                    Ok(bytes)
                };
                let mut buttons = 0;
                let mut triggers = [0, 0];
                let mut axes = [0, 0, 0, 0];
                let mut ds4_flags = None;
                if fields & 1 != 0 {
                    let mut value = 0_u32;
                    for shift in (0..=21).step_by(7) {
                        let byte = take(&mut offset, 1)?[0];
                        value |= u32::from(byte & 0x7f) << shift;
                        if byte & 0x80 == 0 {
                            buttons = u16::try_from(value)
                                .map_err(|_| "invalid sparse gamepad buttons")?;
                            if buttons == 0 {
                                return Err("invalid sparse gamepad buttons");
                            }
                            break;
                        }
                        if shift == 21 {
                            return Err("invalid sparse gamepad buttons");
                        }
                    }
                }
                if fields & 2 != 0 {
                    triggers[0] = take(&mut offset, 1)?[0];
                    if triggers[0] == 0 {
                        return Err("invalid sparse gamepad trigger");
                    }
                }
                if fields & 4 != 0 {
                    triggers[1] = take(&mut offset, 1)?[0];
                    if triggers[1] == 0 {
                        return Err("invalid sparse gamepad trigger");
                    }
                }
                for (bit, axis) in axes.iter_mut().enumerate() {
                    if fields & (8 << bit) != 0 {
                        let bytes = take(&mut offset, 2)?;
                        *axis = i16::from_le_bytes([bytes[0], bytes[1]]);
                        if *axis == 0 {
                            return Err("invalid sparse gamepad axis");
                        }
                    }
                }
                if fields & 128 != 0 {
                    ds4_flags = Some(take(&mut offset, 1)?[0]);
                }
                (buttons, triggers[0], triggers[1], axes, ds4_flags)
            } else {
                let entry = &data[offset..offset + 13];
                offset += 13;
                if entry[12] & !0x0f != 0 {
                    return Err("invalid DualShock 4 flags");
                }
                let axis = |index: usize| i16::from_le_bytes([entry[index], entry[index + 1]]);
                (
                    u16::from_le_bytes([entry[0], entry[1]]),
                    entry[2],
                    entry[3],
                    [axis(4), axis(6), axis(8), axis(10)],
                    (entry[12] & 1 != 0).then_some(entry[12]),
                )
            };
            let ds4 = if let Some(flags) = ds4_flags {
                if flags & !0x0f != 0 || flags & 1 == 0 {
                    return Err("invalid DualShock 4 flags");
                }
                Some(Ds4Buttons {
                    left_trigger_pressed: flags & 0x02 != 0,
                    right_trigger_pressed: flags & 0x04 != 0,
                    touchpad_pressed: flags & 0x08 != 0,
                })
            } else {
                None
            };
            *pad_entry = Some(PadReport {
                state: Report(
                    buttons,
                    left_trigger,
                    right_trigger,
                    axes[0],
                    axes[1],
                    axes[2],
                    axes[3],
                ),
                ds4,
            });
        }
        if offset != data.len() {
            return Err("invalid gamepad report length");
        }
        for pad in pads.iter().flatten() {
            if pad.state.0 & !0xf7ff != 0 {
                return Err("invalid gamepad slot or buttons");
            }
        }
        Ok(Self(pads, sparse, sequence))
    }
}

impl TryFrom<WireSnapshot> for Snapshot {
    type Error = &'static str;

    fn try_from(wire: WireSnapshot) -> Result<Self, Self::Error> {
        let mut pads = [None; MAX_PADS];
        for WirePad(slot, buttons, lt, rt, lx, ly, rx, ry) in wire.pads {
            if slot >= MAX_PADS || pads[slot].is_some() || buttons & !0xf7ff != 0 {
                return Err("invalid gamepad slot or buttons");
            }
            pads[slot] = Some(PadReport {
                state: Report(buttons, lt, rt, lx, ly, rx, ry),
                ds4: None,
            });
        }
        for entry in wire.dual_shock4 {
            let Some(report) = pads.get_mut(entry.slot).and_then(Option::as_mut) else {
                return Err("invalid DualShock 4 slot");
            };
            if report.ds4.replace(entry.buttons).is_some() {
                return Err("duplicate DualShock 4 slot");
            }
        }
        Ok(Self(pads, false, 0))
    }
}

#[cfg(feature = "media")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpdateStatus {
    Applied,
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    Retry,
}

#[cfg(feature = "media")]
trait GamepadBackend: Send {
    fn update(&mut self, report: PadReport) -> Result<UpdateStatus>;
    /// Returns whether the driver took a report for it.
    fn update_extended(&mut self, _state: &ExtendedPadState) -> Result<bool> {
        Ok(false)
    }
    /// Keep extended state for the next report without sending one now.
    fn store_extended(&mut self, _state: &ExtendedPadState) {}
    /// Returns whether the driver took a repeated report.
    fn maintain(&mut self) -> bool {
        false
    }
    fn poll_feedback(&mut self) -> Vec<FeedbackMessage> {
        Vec::new()
    }
    fn poll_haptics(&mut self) -> Vec<GamepadHapticsFrame> {
        Vec::new()
    }
}

#[cfg(feature = "media")]
struct Pad {
    kind: PadKind,
    target: Box<dyn GamepadBackend>,
    last: Option<PadReport>,
}

#[cfg(feature = "media")]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExtendedPadState {
    pub(crate) arrival: Option<(ControllerKind, EmulationMode, u16)>,
    pub(crate) touches: [Option<(u16, u16)>; 2],
    pub(crate) gyro: Option<(u32, f32, f32, f32)>,
    pub(crate) accel: Option<(u32, f32, f32, f32)>,
    pub(crate) battery: Option<(BatteryState, u8)>,
}

#[cfg(feature = "media")]
impl ExtendedPadState {
    fn capabilities(&self) -> u16 {
        self.arrival.map_or(0, |(_, _, capabilities)| capabilities)
    }

    fn effective_kind(&self, fallback: PadKind) -> PadKind {
        self.effective_kind_with_dualsense(fallback, dualsense_available())
    }

    fn effective_kind_with_dualsense(&self, fallback: PadKind, dualsense: bool) -> PadKind {
        let Some((controller, emulation, _)) = self.arrival else {
            return fallback;
        };
        let playstation_target = |native_dualsense: bool| {
            if native_dualsense && dualsense {
                PadKind::DualSense
            } else {
                PadKind::DualShock4
            }
        };
        match emulation {
            EmulationMode::Xbox360 => PadKind::Xbox360,
            EmulationMode::DualShock4 => PadKind::DualShock4,
            EmulationMode::DualSense => playstation_target(true),
            EmulationMode::Auto => match controller {
                ControllerKind::DualSense => playstation_target(true),
                ControllerKind::DualShock4 => PadKind::DualShock4,
                ControllerKind::Xbox360 => PadKind::Xbox360,
                ControllerKind::Generic | ControllerKind::Nintendo => fallback,
            },
        }
    }
}

#[cfg(feature = "media")]
#[derive(Default)]
pub struct Gamepads {
    feedback_ready: Option<std::sync::Arc<tokio::sync::Notify>>,
    pads: [Option<Pad>; MAX_PADS],
    extended: [ExtendedPadState; MAX_PADS],
    pending_feedback: Vec<FeedbackMessage>,
    feedback_renewals: [[Option<(FeedbackMessage, Instant)>; 2]; MAX_PADS],
    last_snapshot: Option<Instant>,
    sequence: Option<i64>,
    full_sequence: Option<i64>,
    slot_sequences: [Option<i64>; MAX_PADS],
    waiting_for_full: bool,
    refusals: [refusals::Refusals<PadReport>; MAX_PADS],
    activity: PadActivity,
}

/// What reached the virtual pads since the last diagnostic line. Counts only,
/// never which button or stick moved.
#[cfg(feature = "media")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PadActivity {
    /// Reports whose buttons, sticks or triggers differed from the previous one.
    pub(crate) changed: u64,
    /// Reports the driver did not take because Windows was not reading the pad.
    pub(crate) unread: u64,
}

#[cfg(feature = "media")]
impl Gamepads {
    #[cfg(test)]
    pub(crate) fn install_test_sink(
        &mut self,
        slot: usize,
        on_update: std::sync::Arc<dyn Fn(u16, i16) + Send + Sync>,
    ) {
        struct TestSinkPad(std::sync::Arc<dyn Fn(u16, i16) + Send + Sync>);
        impl GamepadBackend for TestSinkPad {
            fn update(&mut self, report: PadReport) -> Result<UpdateStatus> {
                (self.0)(report.state.0, report.state.3);
                Ok(UpdateStatus::Applied)
            }
        }
        self.pads[slot] = Some(Pad {
            kind: PadKind::Xbox360,
            target: Box::new(TestSinkPad(on_update)),
            last: None,
        });
    }

    #[cfg(test)]
    pub fn update(&mut self, snapshot: Snapshot) -> Result<()> {
        self.update_at(snapshot, Instant::now())
    }

    pub(crate) fn update_at(&mut self, snapshot: Snapshot, now: Instant) -> Result<()> {
        #[cfg(test)]
        if self.pads.iter().any(Option::is_some) {
            return self.update_with_availability_at(snapshot, || true, now);
        }
        self.update_with_availability_at(snapshot, available, now)
    }

    #[cfg(test)]
    fn update_with_availability(
        &mut self,
        snapshot: Snapshot,
        backend_available: impl FnOnce() -> bool,
    ) -> Result<()> {
        self.update_with_availability_at(snapshot, backend_available, Instant::now())
    }

    fn update_with_availability_at(
        &mut self,
        snapshot: Snapshot,
        backend_available: impl FnOnce() -> bool,
        now: Instant,
    ) -> Result<()> {
        let sparse = snapshot.1;
        // Unwrap against the latest global state, which advances with sparse
        // reports. Full snapshots and omitted slots can lag by many wraps.
        // The wire's half-range rule still bounds each report's distance from
        // the latest state, but no longer bounds the age of an idle slot.
        let sequence = self.sequence.map_or(i64::from(snapshot.2), |last| {
            last + i64::from(snapshot.2.wrapping_sub(last as u8) as i8)
        });
        let last = if sparse {
            self.sequence
        } else {
            self.full_sequence
        };
        if last.is_some_and(|last| sequence <= last) {
            return Ok(());
        }
        let missing_base = self.sequence.is_none() || self.waiting_for_full;
        if sparse && missing_base {
            // Do not consume a sparse sequence before the first full baseline.
            self.waiting_for_full = true;
            return Ok(());
        }
        if self.sequence.is_none_or(|last| sequence > last) {
            self.sequence = Some(sequence);
        }
        if !sparse {
            self.full_sequence = Some(sequence);
            self.waiting_for_full = false;
        }
        // Reliable full snapshots can arrive after newer sparse UDP reports.
        // Track the baseline independently, then apply only slots whose state
        // is newer. A delayed detach still removes omitted controllers without
        // rolling back newer button/axis reports on controllers that remain.
        let apply_slots = std::array::from_fn::<_, MAX_PADS, _>(|slot| {
            let applies = (!sparse || snapshot.0[slot].is_some())
                && self.slot_sequences[slot].is_none_or(|last| sequence > last);
            if applies {
                self.slot_sequences[slot] = Some(sequence);
            }
            applies
        });
        self.last_snapshot = Some(now);
        let kinds = std::array::from_fn::<_, MAX_PADS, _>(|slot| {
            snapshot.0[slot].map(|report| self.extended[slot].effective_kind(report.kind()))
        });
        for (slot, report) in snapshot.0.iter().enumerate() {
            if !apply_slots[slot] {
                continue;
            }
            if !sparse && report.is_none() {
                if self.pads[slot].is_some() || self.extended[slot].arrival.is_some() {
                    self.pads[slot] = None;
                    self.refusals[slot].clear();
                    self.extended[slot] = ExtendedPadState::default();
                    self.stop_feedback(slot);
                }
            } else if report.is_some()
                && self.pads[slot].as_ref().map(|pad| pad.kind) != kinds[slot]
            {
                self.pads[slot] = None;
                self.refusals[slot].clear();
                self.stop_feedback(slot);
            }
        }
        if !backend_available() {
            return Ok(());
        }
        let mut error = None;
        for (slot, (current, report)) in self.pads.iter_mut().zip(snapshot.0).enumerate() {
            if !apply_slots[slot] {
                continue;
            }
            let (Some(report), Some(kind)) = (report, kinds[slot]) else {
                continue;
            };
            let send = |report| {
                apply(
                    current,
                    slot,
                    kind,
                    report,
                    &self.extended[slot],
                    self.feedback_ready.as_ref(),
                    &mut self.activity,
                )
            };
            let result: Result<()> =
                self.refusals[slot].submit(report, now, PadReport::same_edges, send);
            if let Err(err) = result {
                *current = None;
                error = Some(err);
            }
        }
        error.map_or(Ok(()), Err)
    }

    /// Offer refused reports to the driver again. A slot with nothing refused
    /// gets no driver call.
    fn retry_refused(&mut self, now: Instant) {
        for slot in 0..MAX_PADS {
            self.retry_refused_slot(slot, now);
        }
    }

    /// Targets repeat their last accepted buttons here. A slot that still has
    /// a refused report skips that, so old buttons cannot take its read.
    /// Neutral reports have no retry deadline, so they wait for this tick.
    fn maintain(&mut self, now: Instant) {
        self.retry_refused(now);
        for slot in 0..MAX_PADS {
            self.retry_neutral_slot(slot);
        }
        for (pad, refusals) in self.pads.iter_mut().zip(&mut self.refusals) {
            if let Some(pad) = pad
                && !refusals.is_waiting()
                && pad.target.maintain()
            {
                refusals.note_read();
            }
        }
    }

    fn retry_neutral_slot(&mut self, slot: usize) {
        let Some(pad) = &mut self.pads[slot] else {
            return;
        };
        let result: Result<()> = self.refusals[slot].retry_neutral(|neutral| {
            if pad.last == Some(neutral) {
                return Ok(Delivery::Unchanged);
            }
            Ok(match pad.target.update(neutral)? {
                UpdateStatus::Applied => {
                    pad.last = Some(neutral);
                    Delivery::Taken
                }
                UpdateStatus::Retry => Delivery::Refused,
            })
        });
        if let Err(error) = result {
            tracing::warn!(%error, slot, "gamepad neutral report failed");
            self.pads[slot] = None;
        }
    }

    fn retry_refused_slot(&mut self, slot: usize, now: Instant) {
        let current = &mut self.pads[slot];
        let refusals = &mut self.refusals[slot];
        if refusals.is_empty() {
            return;
        }
        let Some(kind) = current.as_ref().map(|pad| pad.kind) else {
            refusals.clear();
            return;
        };
        // `unread` counts reports, not attempts.
        let unread = self.activity.unread;
        let result: Result<()> = refusals.retry(now, |report| {
            apply(
                current,
                slot,
                kind,
                report,
                &self.extended[slot],
                self.feedback_ready.as_ref(),
                &mut self.activity,
            )
        });
        self.activity.unread = unread;
        if let Err(error) = result {
            tracing::warn!(%error, slot, "gamepad report retry failed");
            self.pads[slot] = None;
        }
    }

    pub fn update_extended(&mut self, message: InputMessage) -> Result<()> {
        let slot = match &message {
            InputMessage::Arrival { slot, .. }
            | InputMessage::Touch { slot, .. }
            | InputMessage::Motion { slot, .. }
            | InputMessage::Battery { slot, .. } => usize::from(*slot),
        };
        let state = &mut self.extended[slot];
        match message {
            InputMessage::Arrival {
                controller_kind,
                emulation,
                capabilities,
                ..
            } => {
                let arrival = (controller_kind, emulation, capabilities);
                state.arrival = Some(arrival);
                let ds4_motion_target = matches!(
                    emulation,
                    EmulationMode::DualShock4 | EmulationMode::DualSense
                ) || (emulation == EmulationMode::Auto
                    && matches!(
                        controller_kind,
                        ControllerKind::DualShock4 | ControllerKind::DualSense
                    ));
                for (sensor, capability) in [
                    (crate::gamepad_wire::SensorKind::Gyro, CAPABILITY_GYRO),
                    (crate::gamepad_wire::SensorKind::Accel, CAPABILITY_ACCEL),
                ] {
                    self.pending_feedback.push(FeedbackMessage::SensorRate {
                        slot: slot as u8,
                        sensor,
                        rate_hz: if ds4_motion_target && capabilities & capability != 0 {
                            MOTION_RATE_HZ
                        } else {
                            0
                        },
                    });
                }
                if capabilities & CAPABILITY_TOUCHPAD == 0 {
                    state.touches = [None, None];
                }
                if capabilities & CAPABILITY_GYRO == 0 {
                    state.gyro = None;
                }
                if capabilities & CAPABILITY_ACCEL == 0 {
                    state.accel = None;
                }
                if capabilities & CAPABILITY_BATTERY == 0 {
                    state.battery = None;
                }
            }
            InputMessage::Touch {
                pointer,
                event,
                x,
                y,
                ..
            } => {
                if state.capabilities() & CAPABILITY_TOUCHPAD == 0 {
                    return Ok(());
                }
                let next = match event {
                    crate::gamepad_wire::TouchEvent::Up => None,
                    _ => Some((x, y)),
                };
                let touch = &mut state.touches[usize::from(pointer)];
                if *touch == next {
                    return Ok(());
                }
                *touch = next;
            }
            InputMessage::Motion {
                sensor,
                timestamp_us,
                x,
                y,
                z,
                ..
            } => match sensor {
                crate::gamepad_wire::SensorKind::Gyro
                    if state.capabilities() & CAPABILITY_GYRO != 0
                        && state.gyro.is_none_or(|(previous, ..)| {
                            timestamp_us != previous
                                && timestamp_us.wrapping_sub(previous) < (1 << 31)
                        }) =>
                {
                    state.gyro = Some((timestamp_us, x, y, z));
                }
                crate::gamepad_wire::SensorKind::Accel
                    if state.capabilities() & CAPABILITY_ACCEL != 0
                        && state.accel.is_none_or(|(previous, ..)| {
                            timestamp_us != previous
                                && timestamp_us.wrapping_sub(previous) < (1 << 31)
                        }) =>
                {
                    state.accel = Some((timestamp_us, x, y, z));
                }
                _ => return Ok(()),
            },
            InputMessage::Battery {
                state: battery_state,
                percent,
                ..
            } => {
                let next = Some((battery_state, percent));
                if state.capabilities() & CAPABILITY_BATTERY == 0 || state.battery == next {
                    return Ok(());
                }
                state.battery = next;
            }
        }
        // Extended state repeats the last accepted buttons in its own driver
        // report. Refused buttons go first so it cannot take their read.
        self.retry_refused_slot(slot, Instant::now());
        self.retry_neutral_slot(slot);
        if let Some(pad) = &mut self.pads[slot] {
            if self.refusals[slot].is_waiting() {
                // The refused report carries it.
                pad.target.store_extended(&self.extended[slot]);
            } else if pad.target.update_extended(&self.extended[slot])? {
                self.refusals[slot].note_read();
            }
        }
        Ok(())
    }

    /// Haptics from the game, for viewers that can play them.
    fn take_haptics(&mut self) -> Vec<GamepadHapticsFrame> {
        let mut frames = Vec::new();
        for (pad, extended) in self.pads.iter_mut().zip(&self.extended) {
            if let Some(pad) = pad {
                let taken = pad.target.poll_haptics();
                if extended.capabilities() & CAPABILITY_HD_HAPTICS != 0 {
                    frames.extend(taken);
                }
            }
        }
        frames
    }

    pub fn take_feedback(&mut self) -> Vec<FeedbackMessage> {
        let mut feedback = std::mem::take(&mut self.pending_feedback);
        for pad in self.pads.iter_mut().flatten() {
            feedback.extend(pad.target.poll_feedback());
        }
        let has_renewals = self.feedback_renewals.iter().flatten().any(Option::is_some);
        if feedback.is_empty() && !has_renewals {
            return feedback;
        }
        let now = Instant::now();
        for message in &feedback {
            let (slot, family, continuous) = match message {
                FeedbackMessage::Rumble {
                    slot,
                    low_frequency,
                    high_frequency,
                    duration_ms,
                } => (
                    usize::from(*slot),
                    0,
                    *duration_ms == 0 && (*low_frequency != 0 || *high_frequency != 0),
                ),
                FeedbackMessage::TriggerRumble { slot, left, right } => {
                    (usize::from(*slot), 1, *left != 0 || *right != 0)
                }
                _ => continue,
            };
            if slot < MAX_PADS {
                self.feedback_renewals[slot][family] = continuous.then(|| (message.clone(), now));
            }
        }
        for renewal in self.feedback_renewals.iter_mut().flatten() {
            let should_renew = renewal
                .as_ref()
                .is_some_and(|(_, since)| now.duration_since(*since) >= FEEDBACK_RENEWAL);
            if should_renew {
                let (message, since) = renewal.as_mut().expect("checked above");
                feedback.push(message.clone());
                *since = now;
            }
        }
        feedback
    }

    fn stop_feedback(&mut self, slot: usize) {
        self.feedback_renewals[slot] = [None, None];
        self.pending_feedback.extend([
            FeedbackMessage::Rumble {
                slot: slot as u8,
                low_frequency: 0,
                high_frequency: 0,
                duration_ms: 0,
            },
            FeedbackMessage::TriggerRumble {
                slot: slot as u8,
                left: 0,
                right: 0,
            },
        ]);
    }

    /// A heartbeat proves the viewer is alive but carries no replacement
    /// state. Once pads have been neutralized it must not resurrect them.
    pub fn heartbeat(&mut self) {
        if self.last_snapshot.is_some() {
            self.last_snapshot = Some(Instant::now());
        }
    }

    /// Zero every attached pad without unplugging it, so a transient channel
    /// loss does not look like the controller was removed.
    pub fn neutralize(&mut self) {
        self.last_snapshot = None;
        self.feedback_renewals = Default::default();
        for slot in 0..MAX_PADS {
            // A refused press must not arrive after the neutral state.
            self.refusals[slot].clear();
            if let Some(pad) = &mut self.pads[slot] {
                self.pending_feedback.extend([
                    FeedbackMessage::Rumble {
                        slot: slot as u8,
                        low_frequency: 0,
                        high_frequency: 0,
                        duration_ms: 0,
                    },
                    FeedbackMessage::TriggerRumble {
                        slot: slot as u8,
                        left: 0,
                        right: 0,
                    },
                ]);
                self.extended[slot].touches = [None, None];
                self.extended[slot].gyro = None;
                self.extended[slot].accel = None;
                // One report carries both. A separate one would repeat the old
                // buttons and take the read that the neutral state needs.
                pad.target.store_extended(&self.extended[slot]);
                self.refusals[slot].set_neutral(PadReport::neutral(pad.kind));
                self.retry_neutral_slot(slot);
            }
        }
    }

    pub fn neutralize_if_idle(&mut self, timeout: Duration) {
        if self
            .last_snapshot
            .is_some_and(|last| last.elapsed() >= timeout)
        {
            self.neutralize();
        }
    }
}

#[cfg(feature = "media")]
#[derive(Default)]
struct GamepadState {
    gamepads: Gamepads,
    revoked: bool,
}

/// Independent lock + lock-free liveness timestamp for gamepad state so
/// ViGEmBus driver calls never contend with mouse/keyboard `InputController`.
#[cfg(feature = "media")]
#[derive(Clone)]
pub(crate) struct SharedGamepads {
    state: std::sync::Arc<std::sync::Mutex<GamepadState>>,
    origin: Instant,
    liveness_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

#[cfg(feature = "media")]
impl Default for SharedGamepads {
    fn default() -> Self {
        Self {
            state: std::sync::Arc::new(std::sync::Mutex::new(GamepadState::default())),
            origin: Instant::now(),
            liveness_ms: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }
}

#[cfg(feature = "media")]
impl SharedGamepads {
    /// Lock-free liveness update called by non-gamepad input paths so mouse and
    /// keyboard traffic never blocks on ViGEmBus driver I/O.
    pub(crate) fn note_liveness(&self) {
        self.note_liveness_at(Instant::now());
    }

    pub(crate) fn note_liveness_at(&self, now: Instant) {
        let ms = (now.saturating_duration_since(self.origin).as_millis() as u64).saturating_add(1);
        self.liveness_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    fn recent_liveness(&self, timeout: Duration) -> bool {
        let recorded = self.liveness_ms.load(std::sync::atomic::Ordering::Relaxed);
        if recorded == 0 {
            return false;
        }
        let now_ms = Instant::now()
            .saturating_duration_since(self.origin)
            .as_millis() as u64;
        now_ms.saturating_sub(recorded - 1) < timeout.as_millis() as u64
    }

    pub(crate) fn update(&self, snapshot: Snapshot) -> Result<()> {
        self.update_at(snapshot, Instant::now())
    }

    pub(crate) fn update_at(&self, snapshot: Snapshot, now: Instant) -> Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("gamepad controller lock poisoned"))?;
        if !state.revoked {
            state.gamepads.update_at(snapshot, now)?;
        }
        Ok(())
    }

    pub(crate) fn heartbeat(&self) {
        self.note_liveness();
        if let Ok(mut state) = self.state.try_lock()
            && !state.revoked
        {
            state.gamepads.heartbeat();
        }
    }

    pub(crate) fn update_extended(&self, message: crate::gamepad_wire::InputMessage) -> Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("gamepad controller lock poisoned"))?;
        if !state.revoked {
            state.gamepads.update_extended(message)?;
        }
        Ok(())
    }

    pub(crate) fn dispatch_snapshot_at(&self, snapshot: Snapshot, now: Instant) -> Result<()> {
        self.note_liveness_at(now);
        self.update_at(snapshot, now)
    }

    pub(crate) fn has_refused(&self) -> bool {
        self.state.lock().is_ok_and(|state| {
            state
                .gamepads
                .refusals
                .iter()
                .any(|refusals| !refusals.is_empty())
        })
    }

    pub(crate) fn retry_refused(&self) {
        if let Ok(mut state) = self.state.lock()
            && !state.revoked
        {
            state.gamepads.retry_refused(Instant::now());
        }
    }

    pub(crate) fn dispatch_bytes_at(
        &self,
        bytes: &[u8],
        lane: crate::input::InputLane,
        now: Instant,
    ) -> Result<()> {
        match bytes.first().copied() {
            Some(2 | 12) => {
                let snapshot = Snapshot::parse_binary(&bytes[1..], bytes[0] == 12)
                    .map_err(anyhow::Error::msg)?;
                self.note_liveness_at(now);
                self.update_at(snapshot, now)
            }
            Some(11) => {
                if bytes.len() != 1 {
                    anyhow::bail!("invalid binary gamepad heartbeat length");
                }
                self.heartbeat();
                Ok(())
            }
            Some(
                crate::gamepad_wire::GAMEPAD_ARRIVAL_KIND
                | crate::gamepad_wire::GAMEPAD_TOUCH_KIND
                | crate::gamepad_wire::GAMEPAD_MOTION_KIND
                | crate::gamepad_wire::GAMEPAD_BATTERY_KIND,
            ) => {
                let message =
                    crate::gamepad_wire::parse_input(bytes).map_err(anyhow::Error::msg)?;
                if matches!(lane, crate::input::InputLane::PointerMotion)
                    && !matches!(
                        message,
                        crate::gamepad_wire::InputMessage::Touch {
                            event: crate::gamepad_wire::TouchEvent::Move,
                            ..
                        } | crate::gamepad_wire::InputMessage::Motion { .. }
                    )
                {
                    anyhow::bail!(
                        "only pointer motion and gamepad reports are accepted on the pointer channel"
                    );
                }
                self.note_liveness_at(now);
                self.update_extended(message)
            }
            _ => anyhow::bail!("packet is not a gamepad wire message"),
        }
    }

    #[cfg(test)]
    pub(crate) fn neutralize_if_idle(&self, timeout: Duration) {
        if self.recent_liveness(timeout) {
            return;
        }
        if let Ok(mut state) = self.state.lock()
            && !state.revoked
        {
            state.gamepads.neutralize_if_idle(timeout);
        }
    }

    #[cfg(windows)]
    pub(crate) fn enable_feedback_wake(&self) -> std::sync::Arc<tokio::sync::Notify> {
        let ready = std::sync::Arc::new(tokio::sync::Notify::new());
        self.state.lock().unwrap().gamepads.feedback_ready = Some(ready.clone());
        ready
    }

    // A busy driver leaves feedback queued for the next notification or tick.
    pub(crate) fn try_feedback(&self, maintenance: Option<Duration>) -> Vec<FeedbackMessage> {
        let Ok(mut state) = self.state.try_lock() else {
            return Vec::new();
        };
        if state.revoked {
            return Vec::new();
        }
        if let Some(timeout) = maintenance {
            if !self.recent_liveness(timeout) {
                state.gamepads.neutralize_if_idle(timeout);
            }
            // A feedback wake must never submit extra controller reports.
            state.gamepads.maintain(Instant::now());
        }
        state.gamepads.take_feedback()
    }

    pub(crate) fn try_haptics(&self) -> Vec<GamepadHapticsFrame> {
        match self.state.try_lock() {
            Ok(mut state) if !state.revoked => state.gamepads.take_haptics(),
            _ => Vec::new(),
        }
    }

    pub(crate) fn take_activity(&self) -> PadActivity {
        self.state
            .lock()
            .map(|mut state| std::mem::take(&mut state.gamepads.activity))
            .unwrap_or_default()
    }

    pub(crate) fn revoke(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.revoked = true;
            state.gamepads = Gamepads::default();
        }
    }

    #[cfg(test)]
    pub(crate) fn install_test_sink(
        &self,
        slot: usize,
        on_update: std::sync::Arc<dyn Fn(u16, i16) + Send + Sync>,
    ) {
        let mut state = self.state.lock().unwrap();
        state.gamepads.install_test_sink(slot, on_update);
    }

    /// `take` returns whether the driver takes a report with these buttons.
    #[cfg(test)]
    pub(crate) fn install_test_driver(
        &self,
        slot: usize,
        take: std::sync::Arc<dyn Fn(u16) -> bool + Send + Sync>,
    ) {
        struct TestDriver(std::sync::Arc<dyn Fn(u16) -> bool + Send + Sync>);
        impl GamepadBackend for TestDriver {
            fn update(&mut self, report: PadReport) -> Result<UpdateStatus> {
                Ok(if (self.0)(report.state.0) {
                    UpdateStatus::Applied
                } else {
                    UpdateStatus::Retry
                })
            }
        }
        self.state.lock().unwrap().gamepads.pads[slot] = Some(Pad {
            kind: PadKind::Xbox360,
            target: Box::new(TestDriver(take)),
            last: None,
        });
    }
}

#[cfg(feature = "media")]
fn apply(
    current: &mut Option<Pad>,
    slot: usize,
    kind: PadKind,
    report: PadReport,
    extended: &ExtendedPadState,
    feedback_ready: Option<&std::sync::Arc<tokio::sync::Notify>>,
    activity: &mut PadActivity,
) -> Result<Delivery> {
    if current.is_none() {
        *current = Some(Pad {
            kind,
            target: attach(slot, kind, feedback_ready.cloned())?,
            last: None,
        });
    }
    if let Some(pad) = current {
        if pad.last.is_none() {
            pad.target.update_extended(extended)?;
        }
        if pad.last != Some(report) {
            match pad.target.update(report)? {
                UpdateStatus::Applied => {
                    activity.changed += 1;
                    pad.last = Some(report);
                    return Ok(Delivery::Taken);
                }
                UpdateStatus::Retry => {
                    activity.unread += 1;
                    return Ok(Delivery::Refused);
                }
            }
        }
    }
    Ok(Delivery::Unchanged)
}

#[cfg(feature = "media")]
pub fn dualsense_available() -> bool {
    #[cfg(windows)]
    return dualsense_windows::available();
    #[cfg(not(windows))]
    false
}

#[cfg(feature = "media")]
pub fn available() -> bool {
    #[cfg(any(debug_assertions, test))]
    if mock_path().is_some() {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        // A failed probe can precede driver startup or installation. Keep a
        // successful probe, but allow a later capability refresh to retry failure.
        static AVAILABLE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        if AVAILABLE.get().is_some() {
            return true;
        }
        match vigem_client::Client::connect() {
            Ok(_) => {
                let _ = AVAILABLE.set(());
                true
            }
            Err(error) => {
                tracing::warn!(%error, "gamepad forwarding unavailable; check that ViGEmBus is installed");
                false
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    false
}

#[cfg(feature = "media")]
fn attach(
    _slot: usize,
    _kind: PadKind,
    _feedback_ready: Option<std::sync::Arc<tokio::sync::Notify>>,
) -> Result<Box<dyn GamepadBackend>> {
    #[cfg(any(debug_assertions, test))]
    if let Some(path) = mock_path() {
        use std::io::Write;
        let mut out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        let kind = match _kind {
            PadKind::Xbox360 => "xbox360",
            PadKind::DualShock4 => "dualShock4",
            PadKind::DualSense => "dualSense",
        };
        writeln!(out, "{_slot} attached {kind}")?;
        return Ok(Box::new(MockPad {
            slot: _slot,
            out,
            feedback: Vec::new(),
        }));
    }
    #[cfg(target_os = "windows")]
    {
        use anyhow::Context;

        if _kind == PadKind::DualSense && dualsense_available() {
            return Ok(Box::new(dualsense_windows::DualSense::plug(
                _slot,
                _feedback_ready,
            )?));
        }
        let client = vigem_client::Client::connect().context("ViGEmBus connect")?;
        match _kind {
            PadKind::Xbox360 => {
                let mut target =
                    vigem_client::Xbox360Wired::new(client, vigem_client::TargetId::XBOX360_WIRED);
                target.plugin().context("ViGEmBus Xbox 360 plugin")?;
                target
                    .wait_ready()
                    .context("ViGEmBus Xbox 360 wait_ready")?;
                let feedback = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let feedback_pending =
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                if let Ok(notification) = target.request_notification() {
                    let feedback = std::sync::Arc::clone(&feedback);
                    let feedback_pending = std::sync::Arc::clone(&feedback_pending);
                    let slot = _slot as u8;
                    std::mem::drop(notification.spawn_thread(move |_, data| {
                        let mut pending = feedback.lock().unwrap();
                        if pending.len() >= 64 {
                            pending.remove(0);
                        }
                        pending.push(FeedbackMessage::Rumble {
                            slot,
                            low_frequency: u16::from(data.large_motor) * 257,
                            high_frequency: u16::from(data.small_motor) * 257,
                            duration_ms: 0,
                        });
                        feedback_pending.store(true, std::sync::atomic::Ordering::Release);
                        drop(pending);
                        if let Some(ready) = &_feedback_ready {
                            ready.notify_one();
                        }
                    }));
                }
                Ok(Box::new(Xbox360Backend {
                    target,
                    feedback,
                    feedback_pending,
                }))
            }
            PadKind::DualShock4 | PadKind::DualSense => {
                let mut target =
                    crate::vigem_ds4::Ds4ExTarget::new(client, _slot as u8, _feedback_ready)?;
                target.plugin().context("ViGEmBus DualShock 4 plugin")?;
                target
                    .wait_ready()
                    .context("ViGEmBus DualShock 4 wait_ready")?;
                Ok(Box::new(target))
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    anyhow::bail!("gamepad forwarding unavailable")
}

// ViGEmBus returns STATUS_NO_MORE_ENTRIES (Win32 ERROR_NO_MORE_ITEMS = 259)
// when a report is submitted before Windows has queued a pending HID read IRP.
#[cfg(all(feature = "media", target_os = "windows"))]
const ERROR_NO_MORE_ITEMS: u32 = 259;

#[cfg(all(feature = "media", target_os = "windows"))]
fn map_vigem_update(result: Result<(), vigem_client::Error>) -> Result<UpdateStatus> {
    match result {
        Ok(()) => Ok(UpdateStatus::Applied),
        Err(
            vigem_client::Error::WinError(ERROR_NO_MORE_ITEMS)
            | vigem_client::Error::TargetNotReady,
        ) => Ok(UpdateStatus::Retry),
        Err(error) => Err(error.into()),
    }
}

#[cfg(all(feature = "media", target_os = "windows"))]
struct Xbox360Backend {
    target: vigem_client::Xbox360Wired<vigem_client::Client>,
    feedback: std::sync::Arc<std::sync::Mutex<Vec<FeedbackMessage>>>,
    feedback_pending: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(all(feature = "media", target_os = "windows"))]
impl GamepadBackend for Xbox360Backend {
    fn update(&mut self, report: PadReport) -> Result<UpdateStatus> {
        let Report(buttons, lt, rt, lx, ly, rx, ry) = report.state;
        map_vigem_update(self.target.update(&vigem_client::XGamepad {
            buttons: buttons.into(),
            left_trigger: lt,
            right_trigger: rt,
            thumb_lx: lx,
            thumb_ly: ly,
            thumb_rx: rx,
            thumb_ry: ry,
        }))
    }

    fn poll_feedback(&mut self) -> Vec<FeedbackMessage> {
        if !self
            .feedback_pending
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Vec::new();
        }
        let mut pending = self.feedback.lock().unwrap();
        self.feedback_pending
            .store(false, std::sync::atomic::Ordering::Release);
        std::mem::take(&mut *pending)
    }
}

#[cfg(any(test, target_os = "windows", debug_assertions))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ds4Report {
    pub(crate) sticks: [u8; 4],
    pub(crate) buttons: u16,
    pub(crate) special: u8,
    pub(crate) triggers: [u8; 2],
}

#[cfg(any(test, target_os = "windows", debug_assertions))]
fn encode_ds4(Report(buttons, lt, rt, lx, ly, rx, ry): Report, ds4: Ds4Buttons) -> Ds4Report {
    let x = i8::from(buttons & 0x8 != 0) - i8::from(buttons & 0x4 != 0);
    let y = i8::from(buttons & 0x2 != 0) - i8::from(buttons & 0x1 != 0);
    let hat = match (x, y) {
        (0, -1) => 0,
        (1, -1) => 1,
        (1, 0) => 2,
        (1, 1) => 3,
        (0, 1) => 4,
        (-1, 1) => 5,
        (-1, 0) => 6,
        (-1, -1) => 7,
        _ => 8,
    };
    let mut mapped = hat | (buttons & 0x0300);
    for (from, to) in [
        (0x1000, 0x0020), // A -> Cross
        (0x2000, 0x0040), // B -> Circle
        (0x4000, 0x0010), // X -> Square
        (0x8000, 0x0080), // Y -> Triangle
        (0x0020, 0x1000), // Back -> Share
        (0x0010, 0x2000), // Start -> Options
        (0x0040, 0x4000), // L3
        (0x0080, 0x8000), // R3
    ] {
        if buttons & from != 0 {
            mapped |= to;
        }
    }
    let axis = |value: i16| ((i32::from(value) + 32768) >> 8) as u8;
    Ds4Report {
        sticks: [
            axis(lx),
            axis(ly.saturating_neg()),
            axis(rx),
            axis(ry.saturating_neg()),
        ],
        buttons: mapped
            | (u16::from(ds4.left_trigger_pressed) << 10)
            | (u16::from(ds4.right_trigger_pressed) << 11),
        special: u8::from(buttons & 0x0400 != 0) | (u8::from(ds4.touchpad_pressed) << 1),
        triggers: [lt, rt],
    }
}

#[cfg(all(feature = "media", target_os = "windows"))]
impl GamepadBackend for crate::vigem_ds4::Ds4ExTarget {
    fn update(&mut self, report: PadReport) -> Result<UpdateStatus> {
        let encoded = encode_ds4(report.state, report.ds4.unwrap_or_default());
        match self.update_ex(encoded) {
            Ok(()) => {
                self.note_report(encoded);
                Ok(UpdateStatus::Applied)
            }
            Err(ERROR_NO_MORE_ITEMS) => Ok(UpdateStatus::Retry),
            Err(error) => Err(anyhow::anyhow!(
                "ViGEmBus DS4 extended update failed: Win32 error {error}"
            )),
        }
    }

    fn update_extended(&mut self, state: &ExtendedPadState) -> Result<bool> {
        if self.set_extended(state)
            && let Some(report) = self.last_report()
        {
            match self.update_ex(report) {
                Ok(()) => {
                    self.mark_extended_retry(false);
                    return Ok(true);
                }
                Err(ERROR_NO_MORE_ITEMS) => self.mark_extended_retry(true),
                Err(error) => {
                    return Err(anyhow::anyhow!(
                        "ViGEmBus DS4 extended update failed: Win32 error {error}"
                    ));
                }
            }
        }
        Ok(false)
    }

    fn store_extended(&mut self, state: &ExtendedPadState) {
        if self.set_extended(state) {
            // The next accepted report clears this. Otherwise maintenance
            // sends the change.
            self.mark_extended_retry(true);
        }
    }

    fn maintain(&mut self) -> bool {
        self.maintain_reports()
    }

    fn poll_feedback(&mut self) -> Vec<FeedbackMessage> {
        self.poll_feedback()
    }
}

#[cfg(all(feature = "media", any(debug_assertions, test)))]
fn mock_path() -> Option<std::ffi::OsString> {
    // Unit-test binaries use this to benchmark gamepad input without a kernel
    // driver. Interactive debug builds still require the explicit loopback
    // development identity because production sessions must never use a file
    // as a gamepad backend accidentally.
    #[cfg(not(test))]
    crate::server::dev_user()?;
    std::env::var_os("NANOCTL_DEV_GAMEPAD_REPORTS")
}

#[cfg(all(feature = "media", any(debug_assertions, test)))]
struct MockPad {
    slot: usize,
    out: std::fs::File,
    feedback: Vec<FeedbackMessage>,
}

#[cfg(all(feature = "media", any(debug_assertions, test)))]
impl MockPad {
    #[cfg(test)]
    #[allow(dead_code)]
    fn queue_feedback(&mut self, feedback: FeedbackMessage) {
        self.feedback.push(feedback);
    }
}

#[cfg(all(feature = "media", any(debug_assertions, test)))]
impl GamepadBackend for MockPad {
    fn update(&mut self, report: PadReport) -> Result<UpdateStatus> {
        use std::io::Write;
        if let Some(ds4) = report.ds4 {
            let encoded = encode_ds4(report.state, ds4);
            let [lx, ly, rx, ry] = encoded.sticks;
            let [lt, rt] = encoded.triggers;
            writeln!(
                self.out,
                "{} dualShock4 {} {} {lt} {rt} {lx} {ly} {rx} {ry}",
                self.slot, encoded.buttons, encoded.special
            )?;
        } else {
            let Report(buttons, lt, rt, lx, ly, rx, ry) = report.state;
            writeln!(
                self.out,
                "{} {buttons} {lt} {rt} {lx} {ly} {rx} {ry}",
                self.slot
            )?;
        }
        Ok(UpdateStatus::Applied)
    }

    fn update_extended(&mut self, state: &ExtendedPadState) -> Result<bool> {
        use std::io::Write;
        writeln!(self.out, "{} extended {:?}", self.slot, state)?;
        Ok(true)
    }

    fn store_extended(&mut self, state: &ExtendedPadState) {
        let _ = self.update_extended(state);
    }

    fn poll_feedback(&mut self) -> Vec<FeedbackMessage> {
        std::mem::take(&mut self.feedback)
    }
}

#[cfg(all(feature = "media", any(debug_assertions, test)))]
impl Drop for MockPad {
    fn drop(&mut self) {
        use std::io::Write;
        let _ = writeln!(self.out, "{} detached", self.slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(pads: &str) -> serde_json::Result<Snapshot> {
        serde_json::from_str(&format!(r#"{{"pads":{pads}}}"#))
    }

    #[test]
    fn decodes_quantized_reports_by_slot() {
        let report = snapshot("[[2,4096,64,255,-32768,32767,0,1]]").unwrap();
        assert_eq!(
            report.0,
            [
                None,
                None,
                Some(PadReport {
                    state: Report(4096, 64, 255, -32768, 32767, 0, 1),
                    ds4: None,
                }),
                None
            ]
        );
        let empty = snapshot("[]").unwrap();
        assert_eq!(empty.0, [None; MAX_PADS]);
    }

    #[test]
    fn decodes_binary_reports_by_slot() {
        let report = Snapshot::parse_binary(
            &[
                7, 4, 0x01, 0x10, 7, 8, 0x00, 0x80, 0xff, 0x7f, 0xff, 0xff, 0x01, 0x00, 0x0b,
            ],
            false,
        )
        .unwrap();
        assert_eq!(report.2, 7);
        assert_eq!(
            report.0[2],
            Some(PadReport {
                state: Report(0x1001, 7, 8, -32768, 32767, -1, 1),
                ds4: Some(Ds4Buttons {
                    left_trigger_pressed: true,
                    right_trigger_pressed: false,
                    touchpad_pressed: true,
                }),
            })
        );
        assert!(
            Snapshot::parse_binary(&[0, 0], false)
                .unwrap()
                .0
                .iter()
                .all(Option::is_none)
        );
        for invalid in [
            &[][..],
            &[1],
            &[1, 0x10],
            &[1, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10],
        ] {
            assert!(
                Snapshot::parse_binary(invalid, false).is_err(),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn decodes_sparse_binary_reports_with_zero_fields_omitted() {
        let report = Snapshot::parse_binary(
            &[
                9, 4, 0xff, 0x81, 0x20, 7, 8, 0x00, 0x80, 0xff, 0x7f, 0xff, 0xff, 0x01, 0x00, 0x0b,
            ],
            true,
        )
        .unwrap();
        assert_eq!(report.2, 9);
        assert!(report.1);
        assert_eq!(
            report.0[2],
            Some(PadReport {
                state: Report(0x1001, 7, 8, -32768, 32767, -1, 1),
                ds4: Some(Ds4Buttons {
                    left_trigger_pressed: true,
                    right_trigger_pressed: false,
                    touchpad_pressed: true,
                }),
            })
        );

        let report = Snapshot::parse_binary(&[10, 2, 12, 7, 0xfe, 0xff], true).unwrap();
        assert_eq!(
            report.0[1],
            Some(PadReport {
                state: Report(0, 0, 7, -2, 0, 0, 0),
                ds4: None,
            })
        );
        for invalid in [
            &[10, 2][..],
            &[10, 2, 0x80],
            &[10, 2, 1, 0],
            &[10, 2, 0x40, 0],
            &[10, 2, 0, 0],
        ] {
            assert!(
                Snapshot::parse_binary(invalid, true).is_err(),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn rejects_invalid_reports() {
        for invalid in [
            "[[4,0,0,0,0,0,0,0]]",
            "[[0,0,0,0,0,0,0,0],[0,0,0,0,0,0,0,0]]",
            "[[0,2048,0,0,0,0,0,0]]",
            "[[0,0,256,0,0,0,0,0]]",
            "[[0,0,0,0,-32769,0,0,0]]",
            "[[0,0,0,0,0,0,0]]",
        ] {
            assert!(snapshot(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn validates_playstation_metadata_by_slot() {
        let input = |entries: &[usize]| {
            serde_json::from_value::<Snapshot>(serde_json::json!({
                "pads": [[0,0,0,0,0,0,0,0], [2,0,0,0,0,0,0,0]],
                "dualShock4": entries.iter().map(|slot| serde_json::json!({
                    "slot": slot,
                    "leftTriggerPressed": true,
                    "rightTriggerPressed": false,
                    "touchpadPressed": true,
                })).collect::<Vec<_>>(),
            }))
        };
        let report = input(&[2]).unwrap();
        assert_eq!(report.0[0].unwrap().kind(), PadKind::Xbox360);
        assert_eq!(report.0[2].unwrap().kind(), PadKind::DualShock4);
        assert_eq!(
            report.0[2].unwrap().ds4,
            Some(Ds4Buttons {
                left_trigger_pressed: true,
                right_trigger_pressed: false,
                touchpad_pressed: true,
            })
        );
        for invalid in [&[1][..], &[4], &[2, 2]] {
            assert!(input(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn encodes_dualshock_buttons_and_axes() {
        let buttons = Ds4Buttons {
            left_trigger_pressed: false,
            right_trigger_pressed: true,
            touchpad_pressed: true,
        };
        assert_eq!(
            encode_ds4(
                Report(0xf7f9, 64, 211, -32768, 32767, 32767, -32768),
                buttons
            ),
            Ds4Report {
                sticks: [0, 0, 255, 255],
                buttons: 0xfbf1,
                special: 3,
                triggers: [64, 211],
            }
        );
        let neutral = PadReport::neutral(PadKind::DualShock4);
        assert_eq!(
            encode_ds4(neutral.state, neutral.ds4.unwrap()),
            Ds4Report {
                sticks: [128; 4],
                buttons: 8,
                special: 0,
                triggers: [0; 2],
            }
        );
    }

    #[test]
    fn encodes_dualshock_dpad_as_a_hat() {
        for (mask, expected) in [
            (1, 0),
            (9, 1),
            (8, 2),
            (10, 3),
            (2, 4),
            (6, 5),
            (4, 6),
            (5, 7),
            (15, 8),
        ] {
            assert_eq!(
                encode_ds4(Report(mask, 0, 0, 0, 0, 0, 0), Ds4Buttons::default()).buttons,
                expected
            );
        }
    }

    #[cfg(feature = "media")]
    mod media_tests {
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};

        use super::*;

        struct ScriptedPad {
            outcomes: VecDeque<Result<UpdateStatus>>,
            updates: Arc<Mutex<Vec<PadReport>>>,
        }

        impl GamepadBackend for ScriptedPad {
            fn update(&mut self, report: PadReport) -> Result<UpdateStatus> {
                self.updates.lock().unwrap().push(report);
                self.outcomes
                    .pop_front()
                    .unwrap_or(Ok(UpdateStatus::Applied))
            }
        }

        #[test]
        fn activity_separates_movement_from_reports_windows_never_read() {
            struct Driver(Arc<Mutex<UpdateStatus>>);
            impl GamepadBackend for Driver {
                fn update(&mut self, _: PadReport) -> Result<UpdateStatus> {
                    Ok(*self.0.lock().unwrap())
                }
            }

            let shared = SharedGamepads::default();
            let status = Arc::new(Mutex::new(UpdateStatus::Applied));
            shared.state.lock().unwrap().gamepads.pads[0] = Some(Pad {
                kind: PadKind::Xbox360,
                target: Box::new(Driver(status.clone())),
                last: None,
            });
            let send = |sequence, buttons| {
                let mut pads = [None; MAX_PADS];
                pads[0] = Some(PadReport {
                    state: Report(buttons, 0, 0, 0, 0, 0, 0),
                    ds4: None,
                });
                shared.update(Snapshot(pads, false, sequence)).unwrap();
            };
            // One press, held for three reports, is one change.
            for sequence in 1..=3 {
                send(sequence, 0x1000);
            }
            let activity = shared.take_activity();
            assert_eq!((activity.changed, activity.unread), (1, 0));
            *status.lock().unwrap() = UpdateStatus::Retry;
            for sequence in 4..=6 {
                send(sequence, 0);
            }
            let activity = shared.take_activity();
            assert_eq!((activity.changed, activity.unread), (0, 3));
            assert_eq!(shared.take_activity(), PadActivity::default());
        }

        #[test]
        fn feedback_wake_drains_after_contention_without_running_driver_maintenance() {
            struct FeedbackPad {
                queued: Option<FeedbackMessage>,
                ticks: Arc<Mutex<usize>>,
            }

            impl GamepadBackend for FeedbackPad {
                fn update(&mut self, _: PadReport) -> Result<UpdateStatus> {
                    panic!("unexpected driver update")
                }

                fn maintain(&mut self) -> bool {
                    *self.ticks.lock().unwrap() += 1;
                    false
                }

                fn poll_feedback(&mut self) -> Vec<FeedbackMessage> {
                    self.queued.take().into_iter().collect()
                }
            }

            let shared = SharedGamepads::default();
            let ticks = Arc::new(Mutex::new(0));
            let rumble = FeedbackMessage::Rumble {
                slot: 0,
                low_frequency: 100,
                high_frequency: 500,
                duration_ms: 20,
            };
            let mut state = shared.state.lock().unwrap();
            state.gamepads.pads[0] = Some(Pad {
                kind: PadKind::DualShock4,
                target: Box::new(FeedbackPad {
                    queued: Some(rumble.clone()),
                    ticks: ticks.clone(),
                }),
                last: None,
            });
            assert!(shared.try_feedback(None).is_empty());
            drop(state);
            assert_eq!(shared.try_feedback(None), [rumble]);
            assert_eq!(*ticks.lock().unwrap(), 0);
            assert!(
                shared
                    .try_feedback(Some(Duration::from_millis(750)))
                    .is_empty()
            );
            assert_eq!(*ticks.lock().unwrap(), 1);
        }

        #[test]
        fn transient_retry_keeps_pad_attached_and_retries_same_report() {
            let updates = Arc::new(Mutex::new(Vec::new()));
            let mut slot = Some(Pad {
                kind: PadKind::DualShock4,
                target: Box::new(ScriptedPad {
                    outcomes: VecDeque::from([Ok(UpdateStatus::Retry), Ok(UpdateStatus::Applied)]),
                    updates: Arc::clone(&updates),
                }),
                last: None,
            });
            let report = PadReport {
                state: Report(0x1000, 128, 0, 100, -100, 0, 0),
                ds4: Some(Ds4Buttons::default()),
            };

            apply(
                &mut slot,
                0,
                report.kind(),
                report,
                &ExtendedPadState::default(),
                None,
                &mut PadActivity::default(),
            )
            .unwrap();
            assert!(slot.is_some());
            assert_eq!(slot.as_ref().unwrap().last, None);

            apply(
                &mut slot,
                0,
                report.kind(),
                report,
                &ExtendedPadState::default(),
                None,
                &mut PadActivity::default(),
            )
            .unwrap();
            assert_eq!(slot.as_ref().unwrap().last, Some(report));

            // Subsequent identical snapshot is deduplicated once applied.
            apply(
                &mut slot,
                0,
                report.kind(),
                report,
                &ExtendedPadState::default(),
                None,
                &mut PadActivity::default(),
            )
            .unwrap();
            assert_eq!(updates.lock().unwrap().as_slice(), &[report, report]);
        }

        #[cfg(debug_assertions)]
        #[test]
        fn mock_pad_delivers_queued_feedback_once() {
            let path = std::env::temp_dir().join(format!(
                "nanoctl-mock-pad-{}-{}.log",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let out = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .unwrap();
            let mut pad = MockPad {
                slot: 2,
                out,
                feedback: Vec::new(),
            };
            let feedback = FeedbackMessage::Led {
                slot: 2,
                red: 1,
                green: 2,
                blue: 3,
            };
            pad.queue_feedback(feedback.clone());
            assert_eq!(pad.poll_feedback(), vec![feedback]);
            assert!(pad.poll_feedback().is_empty());
            let _ = std::fs::remove_file(path);
        }

        #[test]
        fn neutralize_idles_pads_but_keeps_them_attached() {
            let updates = Arc::new(Mutex::new(Vec::new()));
            let mut gamepads = Gamepads::default();
            gamepads.pads[0] = Some(Pad {
                kind: PadKind::DualShock4,
                target: Box::new(ScriptedPad {
                    outcomes: VecDeque::new(),
                    updates: Arc::clone(&updates),
                }),
                last: None,
            });
            gamepads.last_snapshot = Some(Instant::now());
            gamepads.extended[0].touches[0] = Some((1, 2));
            gamepads.extended[0].gyro = Some((1, 1.0, 2.0, 3.0));
            gamepads.extended[0].accel = Some((1, 0.0, 0.0, 1.0));

            gamepads.neutralize();
            assert!(gamepads.pads[0].is_some());
            assert_eq!(gamepads.extended[0].touches, [None, None]);
            assert_eq!(gamepads.extended[0].gyro, None);
            assert_eq!(gamepads.extended[0].accel, None);
            assert_eq!(gamepads.last_snapshot, None);
            assert_eq!(
                updates.lock().unwrap().as_slice(),
                &[PadReport::neutral(PadKind::DualShock4)]
            );
            assert_eq!(
                gamepads.take_feedback(),
                [
                    FeedbackMessage::Rumble {
                        slot: 0,
                        low_frequency: 0,
                        high_frequency: 0,
                        duration_ms: 0,
                    },
                    FeedbackMessage::TriggerRumble {
                        slot: 0,
                        left: 0,
                        right: 0,
                    },
                ]
            );
        }

        #[test]
        fn continuous_feedback_is_renewed_before_client_watchdogs_expire() {
            let mut gamepads = Gamepads::default();
            let rumble = FeedbackMessage::Rumble {
                slot: 0,
                low_frequency: 1,
                high_frequency: 2,
                duration_ms: 0,
            };
            gamepads.pending_feedback.push(rumble.clone());
            assert_eq!(
                gamepads.take_feedback().as_slice(),
                std::slice::from_ref(&rumble)
            );
            assert!(gamepads.take_feedback().is_empty());
            if let Some((_, since)) = &mut gamepads.feedback_renewals[0][0] {
                *since = Instant::now() - FEEDBACK_RENEWAL;
            }
            assert_eq!(gamepads.take_feedback(), [rumble]);
        }

        #[test]
        fn detach_clears_attachment_and_motor_leases_and_reconnect_requests_motion() {
            let mut gamepads = Gamepads::default();
            let arrival = || InputMessage::Arrival {
                slot: 0,
                controller_kind: ControllerKind::DualSense,
                emulation: EmulationMode::Auto,
                capabilities: CAPABILITY_GYRO | CAPABILITY_ACCEL,
            };
            gamepads.update_extended(arrival()).unwrap();
            assert_eq!(gamepads.take_feedback().len(), 2);
            gamepads.feedback_renewals[0][0] = Some((
                FeedbackMessage::Rumble {
                    slot: 0,
                    low_frequency: 65535,
                    high_frequency: 0,
                    duration_ms: 0,
                },
                Instant::now() - FEEDBACK_RENEWAL,
            ));
            gamepads
                .update(Snapshot([None; MAX_PADS], false, 1))
                .unwrap();
            assert_eq!(gamepads.extended[0].arrival, None);
            assert!(gamepads.feedback_renewals[0].iter().all(Option::is_none));
            let stops = gamepads.take_feedback();
            assert!(stops.contains(&FeedbackMessage::Rumble {
                slot: 0,
                low_frequency: 0,
                high_frequency: 0,
                duration_ms: 0,
            }));
            gamepads.update_extended(arrival()).unwrap();
            let requests = gamepads.take_feedback();
            assert_eq!(requests.len(), 2);
            assert!(requests.iter().all(|message| matches!(
                message,
                FeedbackMessage::SensorRate {
                    rate_hz: MOTION_RATE_HZ,
                    ..
                }
            )));
        }

        #[test]
        fn independent_motor_leases_stop_on_neutralize() {
            let mut gamepads = Gamepads::default();
            gamepads.pending_feedback.extend([
                FeedbackMessage::Rumble {
                    slot: 0,
                    low_frequency: 1,
                    high_frequency: 0,
                    duration_ms: 0,
                },
                FeedbackMessage::TriggerRumble {
                    slot: 0,
                    left: 2,
                    right: 0,
                },
            ]);
            assert_eq!(gamepads.take_feedback().len(), 2);
            for (_, since) in gamepads.feedback_renewals[0].iter_mut().flatten() {
                *since = Instant::now() - FEEDBACK_RENEWAL;
            }
            assert_eq!(gamepads.take_feedback().len(), 2);
            gamepads.neutralize();
            assert!(gamepads.take_feedback().is_empty());
        }

        #[test]
        fn motion_rejects_reordered_samples_and_accepts_timestamp_rollover() {
            let mut gamepads = Gamepads::default();
            gamepads
                .update_extended(InputMessage::Arrival {
                    slot: 0,
                    controller_kind: ControllerKind::DualSense,
                    emulation: EmulationMode::Auto,
                    capabilities: CAPABILITY_GYRO,
                })
                .unwrap();
            let sample = |timestamp_us, x| InputMessage::Motion {
                slot: 0,
                sensor: crate::gamepad_wire::SensorKind::Gyro,
                timestamp_us,
                x,
                y: 0.0,
                z: 0.0,
            };
            gamepads.update_extended(sample(u32::MAX - 2, 1.0)).unwrap();
            gamepads.update_extended(sample(4, 2.0)).unwrap();
            gamepads.update_extended(sample(u32::MAX, 3.0)).unwrap();
            assert_eq!(gamepads.extended[0].gyro, Some((4, 2.0, 0.0, 0.0)));
        }

        fn scripted_pad(report: PadReport) -> Pad {
            Pad {
                kind: report.kind(),
                target: Box::new(ScriptedPad {
                    outcomes: VecDeque::new(),
                    updates: Arc::new(Mutex::new(Vec::new())),
                }),
                last: Some(report),
            }
        }

        #[test]
        fn delayed_partial_detach_releases_held_pad_without_rolling_back_newer_sparse_state() {
            let held = PadReport {
                state: Report(0x1000, 0, 0, 0, 0, 0, 0),
                ds4: None,
            };
            let released = PadReport::neutral(PadKind::Xbox360);
            let mut gamepads = Gamepads::default();
            gamepads.pads[0] = Some(scripted_pad(held));
            gamepads.pads[1] = Some(scripted_pad(held));
            gamepads
                .update_with_availability(
                    Snapshot([Some(held), Some(held), None, None], false, 1),
                    || true,
                )
                .unwrap();
            // Sequence 2 detaches slot 0 over WS. Sequence 3 reaches the host
            // over UDP first, releasing slot 1 while leaving omitted slots alone.
            gamepads
                .update_with_availability(
                    Snapshot([None, Some(released), None, None], true, 3),
                    || true,
                )
                .unwrap();
            assert_eq!(gamepads.pads[0].as_ref().unwrap().last, Some(held));
            gamepads
                .update_with_availability(
                    Snapshot([None, Some(held), None, None], false, 2),
                    || true,
                )
                .unwrap();
            assert!(gamepads.pads[0].is_none());
            assert_eq!(gamepads.pads[1].as_ref().unwrap().last, Some(released));
            assert_eq!(gamepads.sequence, Some(3));
            assert_eq!(gamepads.full_sequence, Some(2));
            // Old reliable baselines cannot recreate the detached pad. Stale
            // sparse reports cannot restore the surviving pad's held button.
            gamepads
                .update_with_availability(
                    Snapshot([Some(held), Some(held), None, None], false, 1),
                    || panic!("stale full accepted"),
                )
                .unwrap();
            gamepads
                .update_with_availability(Snapshot([None, Some(held), None, None], true, 2), || {
                    panic!("stale sparse accepted")
                })
                .unwrap();
            assert!(gamepads.pads[0].is_none());
            assert_eq!(gamepads.pads[1].as_ref().unwrap().last, Some(released));
        }

        #[test]
        fn delayed_full_attach_preserves_newer_sparse_buttons_and_sequence_wrap() {
            let held = PadReport {
                state: Report(0x1000, 0, 0, 0, 0, 0, 0),
                ds4: None,
            };
            let released = PadReport::neutral(PadKind::Xbox360);
            let mut gamepads = Gamepads::default();
            gamepads.pads[1] = Some(scripted_pad(released));
            gamepads
                .update_with_availability(
                    Snapshot([None, Some(released), None, None], false, 254),
                    || true,
                )
                .unwrap();
            // Simulate an attached backend to keep this test independent of
            // virtual-controller drivers and physical input.
            gamepads.pads[0] = Some(scripted_pad(held));
            gamepads
                .update_with_availability(
                    Snapshot([Some(released), Some(released), None, None], true, 0),
                    || true,
                )
                .unwrap();
            gamepads
                .update_with_availability(
                    Snapshot([Some(held), Some(released), None, None], false, 255),
                    || true,
                )
                .unwrap();
            assert_eq!(gamepads.pads[0].as_ref().unwrap().last, Some(released));
            assert_eq!(gamepads.sequence, Some(256));
            assert_eq!(gamepads.full_sequence, Some(255));
            // A later full detach and an older duplicate exercise both lanes.
            gamepads
                .update_with_availability(Snapshot([None; MAX_PADS], false, 1), || true)
                .unwrap();
            gamepads
                .update_with_availability(
                    Snapshot([Some(held), Some(held), None, None], false, 255),
                    || panic!("stale full accepted"),
                )
                .unwrap();
            assert!(gamepads.pads.iter().all(Option::is_none));
        }

        #[test]
        fn full_snapshots_detach_and_reattach_after_long_sparse_runs() {
            let held = PadReport {
                state: Report(0x1000, 0, 0, 0, 0, 0, 0),
                ds4: None,
            };
            let released = PadReport::neutral(PadKind::Xbox360);
            for start in [0_u16, 250] {
                for count in [129_u16, 257, 385] {
                    let mut gamepads = Gamepads::default();
                    gamepads.pads[0] = Some(scripted_pad(held));
                    gamepads.pads[1] = Some(scripted_pad(released));
                    gamepads
                        .update_with_availability(
                            Snapshot([Some(held), Some(released), None, None], false, start as u8),
                            || true,
                        )
                        .unwrap();
                    for sequence in start + 1..=start + count {
                        gamepads
                            .update_with_availability(
                                Snapshot([None, Some(released), None, None], true, sequence as u8),
                                || true,
                            )
                            .unwrap();
                    }
                    let detach = start + count + 1;
                    gamepads
                        .update_with_availability(
                            Snapshot([None, Some(released), None, None], false, detach as u8),
                            || true,
                        )
                        .unwrap();
                    assert!(gamepads.pads[0].is_none(), "start={start}, count={count}");
                    for sequence in detach + 1..=detach + count {
                        gamepads
                            .update_with_availability(
                                Snapshot([None, Some(released), None, None], true, sequence as u8),
                                || true,
                            )
                            .unwrap();
                    }
                    // Supply a new backend without requiring a virtual-controller driver.
                    gamepads.pads[0] = Some(scripted_pad(released));
                    gamepads
                        .update_with_availability(
                            Snapshot(
                                [Some(held), Some(released), None, None],
                                false,
                                (detach + count + 1) as u8,
                            ),
                            || true,
                        )
                        .unwrap();
                    assert_eq!(gamepads.pads[0].as_ref().unwrap().last, Some(held));
                }
            }
        }

        #[test]
        fn sparse_report_updates_slot_after_long_omission() {
            let held = PadReport {
                state: Report(0x1000, 0, 0, 0, 0, 0, 0),
                ds4: None,
            };
            let released = PadReport::neutral(PadKind::Xbox360);
            let mut gamepads = Gamepads::default();
            gamepads.pads[1] = Some(scripted_pad(released));
            gamepads
                .update_with_availability(
                    Snapshot([None, Some(released), None, None], false, 250),
                    || true,
                )
                .unwrap();
            for sequence in 251..=379_u16 {
                gamepads
                    .update_with_availability(
                        Snapshot([None, Some(released), None, None], true, sequence as u8),
                        || true,
                    )
                    .unwrap();
            }
            gamepads.pads[0] = Some(scripted_pad(released));
            gamepads
                .update_with_availability(
                    Snapshot([Some(held), None, None, None], true, 380_u16 as u8),
                    || true,
                )
                .unwrap();
            assert_eq!(gamepads.pads[0].as_ref().unwrap().last, Some(held));
        }

        #[test]
        fn delayed_full_after_long_sparse_run_preserves_newer_state_and_membership() {
            let held = PadReport {
                state: Report(0x1000, 0, 0, 0, 0, 0, 0),
                ds4: None,
            };
            let released = PadReport::neutral(PadKind::Xbox360);
            for start in [0_u16, 250] {
                for count in [129_u16, 257, 385] {
                    let mut gamepads = Gamepads::default();
                    gamepads.pads[0] = Some(scripted_pad(held));
                    gamepads.pads[1] = Some(scripted_pad(held));
                    gamepads
                        .update_with_availability(
                            Snapshot([Some(held), Some(held), None, None], false, start as u8),
                            || true,
                        )
                        .unwrap();
                    for sequence in start + 1..=start + count {
                        gamepads
                            .update_with_availability(
                                Snapshot([None, Some(held), None, None], true, sequence as u8),
                                || true,
                            )
                            .unwrap();
                    }
                    let detach = start + count + 1;
                    // A release on UDP overtakes the reliable detach snapshot.
                    gamepads
                        .update_with_availability(
                            Snapshot([None, Some(released), None, None], true, (detach + 1) as u8),
                            || true,
                        )
                        .unwrap();
                    gamepads
                        .update_with_availability(
                            Snapshot([None, Some(held), None, None], false, detach as u8),
                            || true,
                        )
                        .unwrap();
                    assert!(gamepads.pads[0].is_none(), "start={start}, count={count}");
                    assert_eq!(gamepads.pads[1].as_ref().unwrap().last, Some(released));
                    for (sparse, sequence) in [(false, detach - 1), (false, detach), (true, detach)]
                    {
                        gamepads
                            .update_with_availability(
                                Snapshot(
                                    [Some(held), Some(held), None, None],
                                    sparse,
                                    sequence as u8,
                                ),
                                || panic!("stale report accepted"),
                            )
                            .unwrap();
                    }
                    assert!(gamepads.pads[0].is_none());
                    assert_eq!(gamepads.pads[1].as_ref().unwrap().last, Some(released));
                }
            }
        }

        #[test]
        fn dropped_sparse_before_baseline_does_not_consume_its_sequence() {
            let mut gamepads = Gamepads::default();
            let report = PadReport {
                state: Report(0x1000, 0, 0, 0, 0, 0, 0),
                ds4: None,
            };
            let mut slots = [None, None, None, None];
            slots[0] = Some(report);

            gamepads.update(Snapshot(slots, true, 5)).unwrap();
            assert_eq!(gamepads.sequence, None);
            assert!(gamepads.waiting_for_full);

            gamepads.update(Snapshot(slots, false, 4)).unwrap();
            assert_eq!(gamepads.sequence, Some(4));
            assert!(!gamepads.waiting_for_full);
        }

        #[test]
        fn extended_state_is_gated_by_advertised_capabilities() {
            let mut gamepads = Gamepads::default();
            let touch = |slot| InputMessage::Touch {
                slot,
                pointer: 0,
                event: crate::gamepad_wire::TouchEvent::Down,
                x: 1,
                y: 2,
            };
            gamepads.update_extended(touch(0)).unwrap();
            assert_eq!(gamepads.extended[0].touches[0], None);

            gamepads
                .update_extended(InputMessage::Arrival {
                    slot: 0,
                    controller_kind: ControllerKind::DualShock4,
                    emulation: EmulationMode::Auto,
                    capabilities: CAPABILITY_TOUCHPAD | CAPABILITY_GYRO,
                })
                .unwrap();
            assert!(
                gamepads
                    .take_feedback()
                    .contains(&FeedbackMessage::SensorRate {
                        slot: 0,
                        sensor: crate::gamepad_wire::SensorKind::Gyro,
                        rate_hz: MOTION_RATE_HZ,
                    })
            );
            gamepads.update_extended(touch(0)).unwrap();
            assert_eq!(gamepads.extended[0].touches[0], Some((1, 2)));
            gamepads
                .update_extended(InputMessage::Motion {
                    slot: 0,
                    sensor: crate::gamepad_wire::SensorKind::Accel,
                    timestamp_us: 1,
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                })
                .unwrap();
            assert_eq!(gamepads.extended[0].accel, None);

            gamepads
                .update_extended(InputMessage::Arrival {
                    slot: 0,
                    controller_kind: ControllerKind::DualShock4,
                    emulation: EmulationMode::Auto,
                    capabilities: 0,
                })
                .unwrap();
            assert_eq!(gamepads.extended[0].touches[0], None);
        }

        #[test]
        fn neutralize_if_idle_keeps_pad_on_retry_and_drops_on_fatal_error() {
            let updates = Arc::new(Mutex::new(Vec::new()));
            let mut gamepads = Gamepads::default();
            gamepads.pads[0] = Some(Pad {
                kind: PadKind::Xbox360,
                target: Box::new(ScriptedPad {
                    outcomes: VecDeque::from([
                        Ok(UpdateStatus::Retry),
                        Err(anyhow::anyhow!("bus disconnected")),
                    ]),
                    updates: Arc::clone(&updates),
                }),
                last: None,
            });

            gamepads.last_snapshot = Some(Instant::now() - Duration::from_secs(5));
            gamepads.neutralize_if_idle(Duration::from_secs(1));
            assert!(gamepads.pads[0].is_some());
            assert_eq!(gamepads.pads[0].as_ref().unwrap().last, None);

            gamepads.last_snapshot = Some(Instant::now() - Duration::from_secs(5));
            gamepads.neutralize_if_idle(Duration::from_secs(1));
            assert!(gamepads.pads[0].is_none());
        }

        /// A driver that takes one report for each count in `reads`. Like the
        /// DualShock target, extended state repeats the last accepted report.
        struct ReadLimitedPad {
            slot: usize,
            reads: Arc<Mutex<[usize; MAX_PADS]>>,
            taken: Arc<Mutex<Vec<(usize, u16)>>>,
            last: Option<PadReport>,
        }

        impl GamepadBackend for ReadLimitedPad {
            fn update(&mut self, report: PadReport) -> Result<UpdateStatus> {
                let reads = &mut self.reads.lock().unwrap()[self.slot];
                if *reads == 0 {
                    return Ok(UpdateStatus::Retry);
                }
                *reads -= 1;
                self.last = Some(report);
                self.taken.lock().unwrap().push((self.slot, report.state.0));
                Ok(UpdateStatus::Applied)
            }

            fn update_extended(&mut self, _: &ExtendedPadState) -> Result<bool> {
                Ok(self.maintain())
            }

            // Active motion makes the DualShock target repeat its last report.
            fn maintain(&mut self) -> bool {
                self.last
                    .is_some_and(|last| self.update(last).unwrap() == UpdateStatus::Applied)
            }
        }

        type ReadLimited = (
            SharedGamepads,
            Arc<Mutex<[usize; MAX_PADS]>>,
            Arc<Mutex<Vec<(usize, u16)>>>,
        );

        fn read_limited_pads() -> ReadLimited {
            let shared = SharedGamepads::default();
            let reads = Arc::new(Mutex::new([0; MAX_PADS]));
            let taken = Arc::new(Mutex::new(Vec::new()));
            for slot in 0..2 {
                shared.state.lock().unwrap().gamepads.pads[slot] = Some(Pad {
                    kind: PadKind::DualShock4,
                    target: Box::new(ReadLimitedPad {
                        slot,
                        reads: reads.clone(),
                        taken: taken.clone(),
                        last: None,
                    }),
                    last: None,
                });
            }
            (shared, reads, taken)
        }

        fn sparse(sequence: u8, slot: usize, buttons: u16) -> Snapshot {
            let mut pads = [None; MAX_PADS];
            pads[slot] = Some(PadReport {
                state: Report(buttons, 0, 0, 0, 0, 0, 0),
                ds4: Some(Ds4Buttons::default()),
            });
            Snapshot(pads, true, sequence)
        }

        fn baseline(shared: &SharedGamepads, reads: &Mutex<[usize; MAX_PADS]>, now: Instant) {
            *reads.lock().unwrap() = [1; MAX_PADS];
            let mut full = sparse(0, 0, 0);
            full.0[1] = full.0[0];
            full.1 = false;
            shared.update_at(full, now).unwrap();
            *reads.lock().unwrap() = [0; MAX_PADS];
        }

        #[test]
        fn refused_slot_does_not_delay_another_slot() {
            let (shared, reads, taken) = read_limited_pads();
            let now = Instant::now();
            baseline(&shared, &reads, now);
            taken.lock().unwrap().clear();
            *reads.lock().unwrap() = [0, 2, 0, 0];
            shared.update_at(sparse(1, 0, 0x1000), now).unwrap();
            shared.update_at(sparse(2, 1, 0x2000), now).unwrap();
            shared.update_at(sparse(3, 1, 0), now).unwrap();
            assert_eq!(*taken.lock().unwrap(), [(1, 0x2000), (1, 0)]);
            assert!(shared.has_refused());
        }

        #[test]
        fn extended_state_cannot_overtake_or_undo_refused_buttons() {
            let (shared, reads, taken) = read_limited_pads();
            // Every submit uses one instant, so test delays cannot end the retries.
            let now = Instant::now() + Duration::from_secs(60);
            baseline(&shared, &reads, now);
            shared
                .update_extended(InputMessage::Arrival {
                    slot: 0,
                    controller_kind: ControllerKind::DualShock4,
                    emulation: EmulationMode::Auto,
                    capabilities: CAPABILITY_GYRO,
                })
                .unwrap();
            taken.lock().unwrap().clear();
            shared.update_at(sparse(1, 0, 0x1000), now).unwrap();
            shared.update_at(sparse(2, 0, 0), now).unwrap();
            for timestamp_us in 1..=4 {
                reads.lock().unwrap()[0] = 1;
                shared
                    .update_extended(InputMessage::Motion {
                        slot: 0,
                        sensor: crate::gamepad_wire::SensorKind::Gyro,
                        timestamp_us,
                        x: 1.0,
                        y: 0.0,
                        z: 0.0,
                    })
                    .unwrap();
            }
            // Press, release, then only the newest accepted buttons.
            assert_eq!(
                *taken.lock().unwrap(),
                [(0, 0x1000), (0, 0), (0, 0), (0, 0)]
            );
            assert!(!shared.has_refused());
        }

        #[test]
        fn neutralize_detach_and_revoke_drop_refused_reports() {
            for end in 0..3 {
                let (shared, reads, taken) = read_limited_pads();
                let now = Instant::now();
                baseline(&shared, &reads, now);
                taken.lock().unwrap().clear();
                shared.update_at(sparse(1, 0, 0x1000), now).unwrap();
                assert!(shared.has_refused());
                match end {
                    0 => shared.state.lock().unwrap().gamepads.neutralize(),
                    1 => shared
                        .update_at(Snapshot([None; MAX_PADS], false, 2), now)
                        .unwrap(),
                    _ => shared.revoke(),
                }
                assert!(!shared.has_refused());
                *reads.lock().unwrap() = [9; MAX_PADS];
                shared.retry_refused();
                assert!(taken.lock().unwrap().is_empty());
            }
        }

        #[test]
        fn unchanged_report_does_not_restart_retries_for_an_unread_pad() {
            let (shared, reads, _) = read_limited_pads();
            let now = Instant::now();
            baseline(&shared, &reads, now);
            // Nothing reads the pad. The press expires, and its release equals
            // the last report the driver took, so it needs no driver call.
            shared.update_at(sparse(1, 0, 0x1000), now).unwrap();
            assert!(shared.has_refused());
            let later = now + Duration::from_millis(20);
            shared.update_at(sparse(2, 0, 0), later).unwrap();
            assert!(!shared.has_refused());
            shared.update_at(sparse(3, 0, 0x1000), later).unwrap();
            assert!(!shared.has_refused(), "the unread pad retried again");
        }

        #[test]
        fn accepted_motion_restores_fast_retries() {
            for maintenance in [false, true] {
                let (shared, reads, _) = read_limited_pads();
                let start = Instant::now();
                baseline(&shared, &reads, start);
                shared
                    .update_extended(InputMessage::Arrival {
                        slot: 0,
                        controller_kind: ControllerKind::DualShock4,
                        emulation: EmulationMode::Auto,
                        capabilities: CAPABILITY_GYRO,
                    })
                    .unwrap();
                // A press expires unread, and its release needs no driver call.
                shared.update_at(sparse(1, 0, 0x1000), start).unwrap();
                let later = start + Duration::from_millis(20);
                shared.update_at(sparse(2, 0, 0), later).unwrap();
                // Then the game reads the pad again, but motion takes the read.
                reads.lock().unwrap()[0] = 1;
                if maintenance {
                    shared.try_feedback(TICK);
                } else {
                    shared
                        .update_extended(InputMessage::Motion {
                            slot: 0,
                            sensor: crate::gamepad_wire::SensorKind::Gyro,
                            timestamp_us: 1,
                            x: 1.0,
                            y: 0.0,
                            z: 0.0,
                        })
                        .unwrap();
                }
                assert_eq!(reads.lock().unwrap()[0], 0);
                shared.update_at(sparse(3, 0, 0x1000), later).unwrap();
                assert!(shared.has_refused(), "maintenance={maintenance}");
            }
        }

        const TICK: Option<Duration> = Some(Duration::from_millis(750));

        #[test]
        fn maintenance_leaves_the_next_read_to_a_refused_press() {
            let (shared, reads, taken) = read_limited_pads();
            // Test delays cannot end the retries.
            let now = Instant::now() + Duration::from_secs(60);
            baseline(&shared, &reads, now);
            taken.lock().unwrap().clear();
            shared.update_at(sparse(1, 0, 0x1000), now).unwrap();
            reads.lock().unwrap()[0] = 1;
            shared.try_feedback(TICK);
            assert_eq!(*taken.lock().unwrap(), [(0, 0x1000)]);
            assert!(!shared.has_refused());
            // With nothing refused, the target can repeat its report again.
            reads.lock().unwrap()[0] = 1;
            shared.try_feedback(TICK);
            assert_eq!(*taken.lock().unwrap(), [(0, 0x1000), (0, 0x1000)]);
        }

        fn held_press() -> ReadLimited {
            let (shared, reads, taken) = read_limited_pads();
            let now = Instant::now();
            baseline(&shared, &reads, now);
            reads.lock().unwrap()[0] = 1;
            shared.update_at(sparse(1, 0, 0x1000), now).unwrap();
            assert_eq!(taken.lock().unwrap().last(), Some(&(0, 0x1000)));
            taken.lock().unwrap().clear();
            (shared, reads, taken)
        }

        #[test]
        fn neutralize_does_not_spend_a_read_on_the_old_buttons() {
            let (shared, reads, taken) = held_press();
            reads.lock().unwrap()[0] = 1;
            shared.state.lock().unwrap().gamepads.neutralize();
            assert_eq!(*taken.lock().unwrap(), [(0, 0)]);
        }

        #[test]
        fn refused_neutral_is_sent_when_the_pad_is_read_again() {
            let (shared, reads, taken) = held_press();
            shared.state.lock().unwrap().gamepads.neutralize();
            shared.try_feedback(TICK);
            // Longer than the retry window of a refused press.
            std::thread::sleep(Duration::from_millis(10));
            assert!(taken.lock().unwrap().is_empty());
            reads.lock().unwrap()[0] = 1;
            shared.try_feedback(TICK);
            assert_eq!(*taken.lock().unwrap(), [(0, 0)]);
        }

        #[test]
        fn refused_neutral_precedes_extended_state() {
            let (shared, reads, taken) = held_press();
            shared
                .update_extended(InputMessage::Arrival {
                    slot: 0,
                    controller_kind: ControllerKind::DualShock4,
                    emulation: EmulationMode::Auto,
                    capabilities: CAPABILITY_GYRO,
                })
                .unwrap();
            shared.state.lock().unwrap().gamepads.neutralize();
            reads.lock().unwrap()[0] = 1;
            shared
                .update_extended(InputMessage::Motion {
                    slot: 0,
                    sensor: crate::gamepad_wire::SensorKind::Gyro,
                    timestamp_us: 1,
                    x: 1.0,
                    y: 0.0,
                    z: 0.0,
                })
                .unwrap();
            assert_eq!(*taken.lock().unwrap(), [(0, 0)]);
        }

        #[test]
        fn refused_neutral_never_replaces_newer_input() {
            // The newer state is either new to the driver or what it already has.
            for buttons in [0x2000, 0x1000] {
                for accepted in [true, false] {
                    let (shared, reads, taken) = held_press();
                    shared.state.lock().unwrap().gamepads.neutralize();
                    reads.lock().unwrap()[0] = usize::from(accepted);
                    shared
                        .update_at(sparse(2, 0, buttons), Instant::now())
                        .unwrap();
                    reads.lock().unwrap()[0] = 9;
                    std::thread::sleep(Duration::from_millis(10));
                    for _ in 0..3 {
                        shared.try_feedback(TICK);
                    }
                    assert!(taken.lock().unwrap().iter().all(|(_, taken)| *taken != 0));
                }
            }
        }

        #[test]
        fn dualsense_emulation_selects_native_when_available_and_falls_back_to_ds4() {
            let state = ExtendedPadState {
                arrival: Some((
                    ControllerKind::DualSense,
                    EmulationMode::Auto,
                    CAPABILITY_GYRO | CAPABILITY_ACCEL,
                )),
                ..Default::default()
            };
            assert_eq!(
                state.effective_kind_with_dualsense(PadKind::Xbox360, true),
                PadKind::DualSense
            );
            assert_eq!(
                state.effective_kind_with_dualsense(PadKind::Xbox360, false),
                PadKind::DualShock4
            );

            let explicit = ExtendedPadState {
                arrival: Some((ControllerKind::Generic, EmulationMode::DualSense, 0)),
                ..Default::default()
            };
            assert_eq!(
                explicit.effective_kind_with_dualsense(PadKind::Xbox360, true),
                PadKind::DualSense
            );
            assert_eq!(
                explicit.effective_kind_with_dualsense(PadKind::Xbox360, false),
                PadKind::DualShock4
            );

            let mut gamepads = Gamepads::default();
            gamepads
                .update_extended(InputMessage::Arrival {
                    slot: 0,
                    controller_kind: ControllerKind::DualSense,
                    emulation: EmulationMode::DualSense,
                    capabilities: CAPABILITY_GYRO | CAPABILITY_ACCEL,
                })
                .unwrap();
            let feedback = gamepads.take_feedback();
            assert!(feedback.contains(&FeedbackMessage::SensorRate {
                slot: 0,
                sensor: crate::gamepad_wire::SensorKind::Gyro,
                rate_hz: MOTION_RATE_HZ,
            }));
            assert!(feedback.contains(&FeedbackMessage::SensorRate {
                slot: 0,
                sensor: crate::gamepad_wire::SensorKind::Accel,
                rate_hz: MOTION_RATE_HZ,
            }));
        }
    }

    #[test]
    fn parse_binary_direct_matches_wire_snapshot_for_full_and_sparse_ds4() {
        let mut full = vec![42u8, 0b0011];
        // Slot 0: buttons=0x1010, lt=120, rt=240, axes=(1200, -3400, 5600, -7800), ds4=0x0b
        full.extend_from_slice(&0x1010u16.to_le_bytes());
        full.push(120);
        full.push(240);
        for axis in [1200i16, -3400, 5600, -7800] {
            full.extend_from_slice(&axis.to_le_bytes());
        }
        full.push(0x0b);
        // Slot 1: buttons=0x0001, lt=0, rt=50, axes=(0, 0, 100, -200), xbox (ds4=0)
        full.extend_from_slice(&0x0001u16.to_le_bytes());
        full.push(0);
        full.push(50);
        for axis in [0i16, 0, 100, -200] {
            full.extend_from_slice(&axis.to_le_bytes());
        }
        full.push(0x00);

        let parsed = Snapshot::parse_binary(&full, false).unwrap();
        assert!(!parsed.1);
        assert_eq!(parsed.2, 42);
        let p0 = parsed.0[0].unwrap();
        assert_eq!(p0.state, Report(0x1010, 120, 240, 1200, -3400, 5600, -7800));
        assert_eq!(
            p0.ds4,
            Some(Ds4Buttons {
                left_trigger_pressed: true,
                right_trigger_pressed: false,
                touchpad_pressed: true,
            })
        );
        let p1 = parsed.0[1].unwrap();
        assert_eq!(p1.state, Report(0x0001, 0, 50, 0, 0, 100, -200));
        assert_eq!(p1.ds4, None);
        assert_eq!(parsed.0[2], None);
        assert_eq!(parsed.0[3], None);

        // Invalid button bit 0x0800 must still fail with exact error
        let mut bad_buttons = full.clone();
        bad_buttons[2..4].copy_from_slice(&0x0800u16.to_le_bytes());
        assert_eq!(
            Snapshot::parse_binary(&bad_buttons, false).unwrap_err(),
            "invalid gamepad slot or buttons"
        );
    }

    #[test]
    #[ignore = "timing benchmark: run with --release -- --ignored --nocapture"]
    fn benchmark_250hz_agent_parse_binary_zero_alloc() {
        use std::hint::black_box;
        use std::time::Instant;

        // 64 realistic 250Hz 2-DualSense sparse packets
        let packets: Vec<Vec<u8>> = (0..64u8)
            .map(|i| {
                let mut pkt = vec![i, 0b0011];
                for slot in 0..2u8 {
                    // fields: buttons + lt + rt + lx + ly + rx + ry + ds4 = 0xff
                    pkt.push(0xff);
                    // 1-byte varint buttons (non-zero, valid)
                    pkt.push((i.wrapping_add(slot * 17) & 0x3f) | 1);
                    pkt.push(i.wrapping_mul(3).wrapping_add(1).max(1));
                    pkt.push(255u8.saturating_sub(i.wrapping_mul(2)).max(1));
                    for a in 0..4i16 {
                        let val = ((i as i16 + 1) * 300 + a * 500 + (slot as i16) * 200)
                            .wrapping_sub(10_000);
                        let val = if val == 0 { 1 } else { val };
                        pkt.extend_from_slice(&val.to_le_bytes());
                    }
                    pkt.push(0x01 | ((i & 3) << 1));
                }
                pkt
            })
            .collect();

        let iters = 100_000usize;

        // Baseline: building WireSnapshot { pads: Vec, dual_shock4: Vec } + TryFrom
        let t0 = Instant::now();
        let mut old_acc = 0u64;
        for i in 0..iters {
            let data = &packets[i & 63];
            let parsed = Snapshot::parse_binary(data, true).unwrap();
            let mut pads = Vec::with_capacity(2);
            let mut ds4 = Vec::with_capacity(2);
            for (slot, pad) in parsed.0.iter().enumerate() {
                if let Some(p) = pad {
                    pads.push(WirePad(
                        slot, p.state.0, p.state.1, p.state.2, p.state.3, p.state.4, p.state.5,
                        p.state.6,
                    ));
                    if let Some(b) = p.ds4 {
                        ds4.push(WireDs4Pad { slot, buttons: b });
                    }
                }
            }
            let snap = Snapshot::try_from(WireSnapshot {
                pads,
                dual_shock4: ds4,
            })
            .unwrap();
            old_acc = old_acc.wrapping_add(black_box(snap.0[0].unwrap().state.3 as u64));
        }
        let old_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // Optimized: direct zero-alloc Snapshot::parse_binary
        let t1 = Instant::now();
        let mut new_acc = 0u64;
        for i in 0..iters {
            let data = &packets[i & 63];
            let snap = Snapshot::parse_binary(black_box(data), true).unwrap();
            new_acc = new_acc.wrapping_add(black_box(snap.0[0].unwrap().state.3 as u64));
        }
        let new_ms = t1.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(old_acc, new_acc);
        println!(
            "[agent-gamepad-parse] {iters} 250Hz 2-DualSense packets: old_2alloc={old_ms:.2}ms new_0alloc={new_ms:.2}ms speedup={:.2}x (200k -> 0 heap allocs)",
            old_ms / new_ms,
        );
    }
}
