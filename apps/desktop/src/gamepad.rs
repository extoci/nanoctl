use crate::controller_hub::{ControllerCommand, ControllerHub, ControllerState};
use crate::protocol::GamepadFeedback;

fn axis(v: f32) -> i16 {
    if !v.is_finite() {
        return 0;
    }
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
        let controllers = self.hub.snapshot().controllers;
        update_slots(&mut self.slots, &controllers);
        let mut out = vec![2, sequence, 0];
        for (slot, id) in self.slots.iter().enumerate() {
            let Some(pad) = controllers.iter().find(|pad| Some(&pad.id) == id.as_ref()) else {
                continue;
            };
            out[2] |= 1 << slot;
            append_record(&mut out, pad);
        }
        (out[2] != 0).then_some(out)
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
    fn axis_clamps_and_sanitizes_non_finite() {
        assert_eq!(axis(0.0), 0);
        assert_eq!(axis(1.0), i16::MAX);
        assert_eq!(axis(-1.0), i16::MIN);
        assert_eq!(axis(2.5), i16::MAX);
        assert_eq!(axis(-2.5), i16::MIN);
        assert_eq!(axis(f32::NAN), 0);
        assert_eq!(axis(f32::INFINITY), 0);
        assert_eq!(axis(f32::NEG_INFINITY), 0);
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
}
