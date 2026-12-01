use gilrs::{Axis, Button, Gamepad, Gilrs};

fn axis(v: f32, invert: bool) -> i16 {
    let v = v.clamp(-1.0, 1.0) * if invert { -1.0 } else { 1.0 };
    (v * if v < 0.0 { 32768.0 } else { 32767.0 }).round() as i16
}
fn trigger(pad: &Gamepad<'_>, button: Button) -> u8 {
    pad.button_data(button)
        .map(|x| (x.value().clamp(0.0, 1.0) * 255.0).round() as u8)
        .unwrap_or(0)
}
pub fn full_snapshot(gilrs: &mut Gilrs, sequence: u8) -> Option<Vec<u8>> {
    while let Some(_) = gilrs.next_event() {}
    let pads: Vec<_> = gilrs
        .gamepads()
        .filter(|(_, p)| p.is_connected())
        .take(4)
        .collect();
    if pads.is_empty() {
        return None;
    }
    let mut out = vec![2, sequence, 0];
    let mut records = Vec::new();
    for (slot, (_, pad)) in pads.into_iter().enumerate() {
        out[2] |= 1 << slot;
        let mut buttons = 0u16;
        for (button, flag) in [
            (Button::South, 0x1000),
            (Button::East, 0x2000),
            (Button::West, 0x4000),
            (Button::North, 0x8000),
            (Button::LeftTrigger, 0x0100),
            (Button::RightTrigger, 0x0200),
            (Button::Select, 0x0020),
            (Button::Start, 0x0010),
            (Button::LeftThumb, 0x0040),
            (Button::RightThumb, 0x0080),
            (Button::DPadUp, 0x0001),
            (Button::DPadDown, 0x0002),
            (Button::DPadLeft, 0x0004),
            (Button::DPadRight, 0x0008),
            (Button::Mode, 0x0400),
        ] {
            if pad.is_pressed(button) {
                buttons |= flag
            }
        }
        records.extend_from_slice(&buttons.to_le_bytes());
        records.push(trigger(&pad, Button::LeftTrigger2));
        records.push(trigger(&pad, Button::RightTrigger2));
        for (axis_id, invert) in [
            (Axis::LeftStickX, false),
            (Axis::LeftStickY, true),
            (Axis::RightStickX, false),
            (Axis::RightStickY, true),
        ] {
            records.extend_from_slice(&axis(pad.value(axis_id), invert).to_le_bytes());
        }
        records.push(0);
    }
    out.extend_from_slice(&records);
    Some(out)
}
