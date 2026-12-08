use crate::controller_hub::{ControllerCommand, ControllerHub, ControllerState};
use crate::protocol::GamepadFeedback;

fn axis(v: f32) -> i16 {
    let v = v.clamp(-1.0, 1.0);
    (v * if v < 0.0 { 32768.0 } else { 32767.0 }).round() as i16
}

// Input and output share the hub's device IDs. Keep slots stable when a lower
// numbered controller disconnects, so feedback still targets the reported pad.
pub struct SessionGamepads {
    hub: ControllerHub,
    slots: [Option<String>; 4],
}

impl SessionGamepads {
    pub fn new() -> Self {
        Self {
            hub: ControllerHub::start(),
            slots: Default::default(),
        }
    }

    pub fn full_snapshot(&mut self, sequence: u8) -> Option<Vec<u8>> {
        let slots = &mut self.slots;
        self.hub
            .with_controllers(|controllers| encode_full_snapshot(slots, controllers, sequence))
    }

    pub fn input_events(&self) -> async_channel::Receiver<()> {
        self.hub.input_events()
    }

    pub fn feedback(&self, feedback: GamepadFeedback) {
        let slot = match &feedback {
            GamepadFeedback::Rumble { slot, .. }
            | GamepadFeedback::TriggerRumble { slot, .. }
            | GamepadFeedback::Led { slot, .. }
            | GamepadFeedback::SensorRate { slot, .. }
            | GamepadFeedback::AdaptiveTriggers { slot, .. }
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

fn encode_full_snapshot(
    slots: &mut [Option<String>; 4],
    controllers: &[ControllerState],
    sequence: u8,
) -> Option<Vec<u8>> {
    update_slots(slots, controllers);
    let mut out = Vec::with_capacity(3 + controllers.len().min(4) * 13);
    out.extend_from_slice(&[2, sequence, 0]);
    for (slot, id) in slots.iter().enumerate() {
        let Some(pad) = controllers.iter().find(|pad| Some(&pad.id) == id.as_ref()) else {
            continue;
        };
        out[2] |= 1 << slot;
        append_record(&mut out, pad);
    }
    (out[2] != 0).then_some(out)
}

fn update_slots(slots: &mut [Option<String>; 4], controllers: &[ControllerState]) {
    for id in slots.iter_mut() {
        if id
            .as_ref()
            .is_some_and(|id| !controllers.iter().any(|pad| &pad.id == id))
        {
            *id = None;
        }
    }
    for pad in controllers {
        if slots.iter().any(|id| id.as_ref() == Some(&pad.id)) {
            continue;
        }
        if let Some(slot) = slots.iter_mut().find(|id| id.is_none()) {
            *slot = Some(pad.id.clone());
        }
    }
}

// A sparse report cannot remove an omitted slot. Send membership changes on
// the reliable lane, including attachment and partial controller detach.
pub(crate) fn sparse_snapshot_for_update(
    previous: Option<&[u8]>,
    full: &[u8],
    full_due: bool,
) -> Option<Vec<u8>> {
    if full_due || previous.and_then(|snapshot| snapshot.get(2)) != full.get(2) {
        return None;
    }
    sparse_snapshot_from_full(full)
}

/// Converts the fixed-width full gamepad snapshot into the compact sparse
/// wire form. Sparse records are absolute replacement state for their slots;
/// zero-valued fields are omitted, while omitted slots remain unchanged.
pub(crate) fn sparse_snapshot_from_full(full: &[u8]) -> Option<Vec<u8>> {
    if full.len() < 3 || full[0] != 2 {
        return None;
    }
    let sequence = full[1];
    let mask = full[2];
    if mask & !0x0f != 0 {
        return None;
    }
    let count = mask.count_ones() as usize;
    if full.len() != 3 + count * 13 {
        return None;
    }
    // Worst-case sparse slot size is 1 (flags) + 3 (varint buttons) + 2 (triggers) + 8 (axes) + 1 (ds4) = 15 bytes.
    let mut out = Vec::with_capacity(3 + count * 15);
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
    Some(out)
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
    out.push(0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller_hub::preview_dualsense_state;
    use crate::dualsense::{DualSenseColorway, DualSenseOutput};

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
    #[ignore = "timing benchmark: cargo test --release --manifest-path apps/desktop/Cargo.toml benchmark_gamepad_250hz_snapshot_zero_clone -- --ignored --nocapture --test-threads=1"]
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
}
