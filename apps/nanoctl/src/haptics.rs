//! Turns the host's DualSense haptics into feedback for the controller.
//!
//! The host sends the sound that drives the controller's two actuators. A
//! DualSense on Bluetooth plays it unchanged (`haptics_player`). Every other
//! controller gets its strength as rumble.

use std::time::{Duration, Instant};

use crate::protocol::{GamepadFeedback, UdpGamepadFeedbackSequenceValidator};

const HEADER_LEN: usize = 8;
/// The controller plays its haptics at this rate, and so does the host's sound.
pub const RATE_HZ: u16 = 3_000;
/// Each update is one write to the controller. Frames arrive every 10 ms.
const RUMBLE_INTERVAL: Duration = Duration::from_millis(20);
/// Rumble stops by itself after this if the next frame is quiet or lost.
pub const RUMBLE_HOLD_MS: u16 = 60;

#[derive(Default)]
pub struct Haptics {
    slots: [Slot; 4],
}

#[derive(Default)]
struct Slot {
    sequence: Option<u32>,
    sent: Option<Instant>,
    /// The strongest frame since the last update, so short hits are not lost.
    strength: [f32; 2],
}

impl Haptics {
    /// Takes one frame: slot, sequence, sample rate, flags, stereo samples.
    pub fn accept(&mut self, payload: &[u8], now: Instant) -> Option<GamepadFeedback> {
        let (header, samples) = payload.split_at_checked(HEADER_LEN)?;
        let slot = self.slots.get_mut(usize::from(header[0]))?;
        // Flags mark 16-bit or speaker sound. Hosts send neither.
        if header[7] != 0 || samples.is_empty() || samples.len() % 2 != 0 {
            return None;
        }
        let sequence = u32::from_le_bytes(header[1..5].try_into().ok()?);
        if slot
            .sequence
            .is_some_and(|last| !UdpGamepadFeedbackSequenceValidator::is_newer(sequence, last))
        {
            return None;
        }
        slot.sequence = Some(sequence);

        for (side, strength) in slot.strength.iter_mut().enumerate() {
            let energy: f32 = samples
                .iter()
                .skip(side)
                .step_by(2)
                .map(|sample| (f32::from(*sample as i8) / 128.).powi(2))
                .sum();
            // A full-strength sine wave counts as 1.
            let level = (energy / (samples.len() / 2) as f32 * 2.).sqrt().min(1.);
            *strength = strength.max(level);
        }
        let rumble = slot
            .sent
            .is_none_or(|sent| now.duration_since(sent) >= RUMBLE_INTERVAL)
            .then(|| {
                slot.sent = Some(now);
                let [left, right] = std::mem::take(&mut slot.strength)
                    .map(|level| (level * f32::from(u16::MAX)) as u16);
                (left, right)
            });
        let playable = u16::from_le_bytes([header[5], header[6]]) == RATE_HZ;
        Some(GamepadFeedback::Haptics {
            slot: header[0],
            samples: if playable {
                samples.to_vec()
            } else {
                Vec::new()
            },
            rumble,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(sequence: u32, left: i8, right: i8) -> Vec<u8> {
        let mut frame = vec![1];
        frame.extend_from_slice(&sequence.to_le_bytes());
        frame.extend_from_slice(&RATE_HZ.to_le_bytes());
        frame.push(0);
        for index in 0..30 {
            let sign = if index % 2 == 0 { 1 } else { -1 };
            frame.extend_from_slice(&[(left * sign) as u8, (right * sign) as u8]);
        }
        frame
    }

    #[test]
    fn keeps_a_short_hit_and_ignores_late_frames() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut haptics = Haptics::default();
        let strength = |feedback| match feedback {
            Some(GamepadFeedback::Haptics {
                slot: 1,
                samples,
                rumble,
            }) => {
                assert_eq!(samples.len(), 60);
                rumble
            }
            other => panic!("expected haptics, got {other:?}"),
        };

        assert_eq!(
            strength(haptics.accept(&frame(5, 10, 0), at(0))).unwrap().1,
            0
        );
        // The hit lands between two updates and goes out with the next one.
        assert!(strength(haptics.accept(&frame(6, 0, 127), at(10))).is_none());
        let (left, right) = strength(haptics.accept(&frame(7, 0, 1), at(20))).unwrap();
        assert_eq!(left, 0);
        assert!(right > 60_000, "{right}");
        // A late copy changes nothing, and the hit is not repeated.
        assert!(haptics.accept(&frame(6, 127, 127), at(40)).is_none());
        let (_, right) = strength(haptics.accept(&frame(8, 0, 1), at(50))).unwrap();
        assert!(right < 2_000);
        assert!(haptics.accept(&[1, 2, 3], at(60)).is_none());
    }
}
