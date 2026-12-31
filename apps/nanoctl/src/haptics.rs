//! Plays a game's DualSense haptics as rumble.
//!
//! The host sends the sound that drives the controller's two actuators. A
//! controller on Bluetooth has no sound output to play it on, so its strength
//! sets the rumble instead, which works on every connection.

use std::time::{Duration, Instant};

use crate::protocol::{GamepadFeedback, UdpGamepadFeedbackSequenceValidator};

const HEADER_LEN: usize = 8;
/// Each update is one write to the controller. Frames arrive every 10 ms.
const UPDATE_INTERVAL: Duration = Duration::from_millis(20);
/// Rumble stops by itself after this if the next frame is quiet or lost.
const HOLD_MS: u16 = 60;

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
    pub fn rumble(&mut self, payload: &[u8], now: Instant) -> Option<GamepadFeedback> {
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
        if slot
            .sent
            .is_some_and(|sent| now.duration_since(sent) < UPDATE_INTERVAL)
        {
            return None;
        }
        slot.sent = Some(now);
        let [left, right] =
            std::mem::take(&mut slot.strength).map(|level| (level * f32::from(u16::MAX)) as u16);
        Some(GamepadFeedback::Rumble {
            slot: header[0],
            low_frequency: left,
            high_frequency: right,
            duration_ms: HOLD_MS,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(sequence: u32, left: i8, right: i8) -> Vec<u8> {
        let mut frame = vec![1];
        frame.extend_from_slice(&sequence.to_le_bytes());
        frame.extend_from_slice(&3000_u16.to_le_bytes());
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
            Some(GamepadFeedback::Rumble {
                slot: 1,
                low_frequency,
                high_frequency,
                ..
            }) => (low_frequency, high_frequency),
            other => panic!("expected rumble, got {other:?}"),
        };

        assert_eq!(strength(haptics.rumble(&frame(5, 10, 0), at(0))).1, 0);
        // The hit lands between two updates and goes out with the next one.
        assert!(haptics.rumble(&frame(6, 0, 127), at(10)).is_none());
        let (left, right) = strength(haptics.rumble(&frame(7, 0, 1), at(20)));
        assert_eq!(left, 0);
        assert!(right > 60_000, "{right}");
        // A late copy changes nothing, and the hit is not repeated.
        assert!(haptics.rumble(&frame(6, 127, 127), at(40)).is_none());
        assert!(strength(haptics.rumble(&frame(8, 0, 1), at(50))).1 < 2_000);
        assert!(haptics.rumble(&[1, 2, 3], at(60)).is_none());
    }
}
