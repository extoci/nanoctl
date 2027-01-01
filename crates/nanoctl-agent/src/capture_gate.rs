//! Holds screen capture back until the encoder can use another picture.
//!
//! A game can change the screen far more often than the stream sends frames. Capturing every change
//! copies pictures that nobody sees, on the same GPU that draws the game.
use std::{
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

/// The shortest time between two captures while the encoder is late. It keeps the waiting picture
/// fresh without going back to copying every change.
const REFRESH: Duration = Duration::from_millis(2);
/// Look for a stopped session at least this often.
const LONGEST_WAIT: Duration = Duration::from_millis(100);

#[derive(Default)]
pub(crate) struct CaptureGate {
    wanted: Mutex<Option<Instant>>,
    moved: Condvar,
}

impl CaptureGate {
    /// The encoder takes no new picture before `at`.
    pub(crate) fn want(&self, at: Option<Instant>) {
        let Ok(mut wanted) = self.wanted.lock() else {
            return;
        };
        if *wanted != at {
            *wanted = at;
            drop(wanted);
            self.moved.notify_one();
        }
    }

    /// Wait until the encoder can use a picture newer than the one captured at `previous`.
    pub(crate) fn wait(&self, previous: Option<Instant>) {
        let Some(previous) = previous else { return };
        let give_up = Instant::now() + LONGEST_WAIT;
        let Ok(mut wanted) = self.wanted.lock() else {
            return;
        };
        loop {
            let now = Instant::now();
            let left = due(previous, *wanted).min(give_up);
            let left = left.saturating_duration_since(now);
            if left.is_zero() {
                return;
            }
            match self.moved.wait_timeout(wanted, left) {
                Ok((next, _)) => wanted = next,
                Err(_) => return,
            }
        }
    }
}

fn due(previous: Instant, wanted: Option<Instant>) -> Instant {
    let refresh = previous + REFRESH;
    wanted.map_or(refresh, |at| at.max(refresh))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adaptive::{DamagePacer, PaceAction};

    /// Plays a game that changes the screen `hz` times a second and returns
    /// (pictures captured, pictures encoded, oldest encoded picture).
    fn play(hz: u32, cap: u16, encode: Duration, gated: bool) -> (u32, u32, Duration) {
        let start = Instant::now();
        let end = start + Duration::from_secs(10);
        let step = Duration::from_micros(100);
        let mut pacer = DamagePacer::new(cap);
        let (mut now, mut next_change) = (start, start);
        let (mut screen, mut waiting) = (None, None);
        let (mut captured_at, mut wanted, mut busy_until) = (None, None, start);
        let (mut captures, mut encodes, mut oldest) = (0, 0, Duration::ZERO);
        while now < end {
            if now >= next_change {
                screen = Some(now);
                next_change += Duration::from_secs_f64(1.0 / f64::from(hz));
            }
            let open = !gated || captured_at.is_none_or(|previous| now >= due(previous, wanted));
            if open && let Some(shown) = screen.take() {
                waiting = Some(shown);
                captured_at = Some(now);
                captures += 1;
            }
            if now >= busy_until {
                let fresh: Option<Instant> = waiting.take();
                if let Some(shown) = fresh
                    && pacer.on_capture_frame(now, true, false) == PaceAction::Encode
                {
                    encodes += 1;
                    oldest = oldest.max(now - shown);
                    busy_until = now + encode;
                }
                wanted = pacer.accepts_from();
            }
            now += step;
        }
        (captures, encodes, oldest)
    }

    #[test]
    fn an_uncapped_game_is_copied_once_per_sent_frame() {
        let encode = Duration::from_millis(3);
        for (hz, cap) in [(960, 60), (450, 60), (1000, 120)] {
            let (before, sent_before, _) = play(hz, cap, encode, false);
            let (after, sent, oldest) = play(hz, cap, encode, true);
            assert!(
                sent + 2 >= sent_before,
                "{hz}/{cap}: {sent_before} to {sent}"
            );
            assert!(after <= sent + sent / 20, "{hz}/{cap}: {after} for {sent}");
            assert!(before > after * 3, "{hz}/{cap}: {before} to {after}");
            // The newest picture is never older than one frame of the game.
            let newest = Duration::from_secs_f64(1.0 / f64::from(hz)) + Duration::from_micros(200);
            assert!(oldest <= newest, "{hz}/{cap}: {oldest:?}");
        }
    }

    #[test]
    fn a_game_at_the_cap_or_below_loses_no_frames() {
        for (hz, cap) in [(60, 60), (45, 60), (30, 60), (120, 120)] {
            let encode = Duration::from_millis(3);
            let (_, before, _) = play(hz, cap, encode, false);
            let (_, after, _) = play(hz, cap, encode, true);
            assert!(after + 1 >= before, "{hz}/{cap}: {before} to {after}");
        }
    }

    #[test]
    fn a_slow_encoder_still_gets_a_recent_picture() {
        let (_, _, oldest) = play(960, 60, Duration::from_millis(40), true);
        assert!(oldest <= Duration::from_millis(4), "{oldest:?}");
    }

    #[test]
    fn a_new_time_wakes_a_waiting_capture() {
        let gate = CaptureGate::default();
        let now = Instant::now();
        gate.want(Some(now + Duration::from_secs(5)));
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                gate.wait(Some(now));
                now.elapsed()
            });
            std::thread::sleep(Duration::from_millis(10));
            gate.want(Some(now));
            assert!(waiting.join().unwrap() < LONGEST_WAIT);
        });
    }
}
