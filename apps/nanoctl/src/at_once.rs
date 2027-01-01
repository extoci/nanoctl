//! When to draw a decoded picture on a screen that shows one picture per refresh.
//!
//! Waiting for the refresh to draw costs a whole refresh, because the drawing only shows at the one
//! after it. Drawing at once avoids that, but the screen queues what it is given. A second picture
//! for the same refresh would make every later one a refresh late. So the second one waits, and a
//! newer picture that arrives in time takes its place.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Hearing when a picture reached the screen can make the window draw once more. So only ask for one
/// in this many.
pub const REPORT_EVERY: u64 = 8;

#[derive(Debug, PartialEq)]
pub enum Plan {
    Now,
    /// Another picture already has the next refresh. Draw this one then, unless a newer one comes.
    Hold(Instant),
    /// Something else is drawing the window all the time, such as the moving cursor. Join in.
    Refresh,
}

pub struct AtOnce {
    refresh: Duration,
    /// When something last reached the screen.
    shown: Option<Instant>,
    /// How long before a refresh a picture has to be drawn to make it. Learned on the way.
    lead: Duration,
    /// The last refresh that has a picture coming.
    taken: Option<Instant>,
    /// Pictures on their way, with the refresh they are meant for and whether it was close.
    planned: VecDeque<(u64, Instant, bool)>,
    /// When the window last drew the same picture again.
    repeats: [Option<Instant>; 2],
}

impl AtOnce {
    pub fn new(refresh_hz: Option<u32>) -> Self {
        let refresh = refresh(refresh_hz);
        Self {
            refresh,
            shown: None,
            lead: refresh * 2 / 5,
            taken: None,
            planned: VecDeque::new(),
            repeats: [None; 2],
        }
    }

    /// The window may have moved to another screen.
    pub fn on_screen(&mut self, refresh_hz: Option<u32>) {
        if self.refresh != refresh(refresh_hz) {
            *self = Self::new(refresh_hz);
        }
    }

    pub fn lead(&self) -> Duration {
        self.lead
    }

    /// The first refresh at or after `time`.
    fn refresh_after(&self, time: Instant) -> Option<Instant> {
        let shown = self.shown?;
        let count = time
            .saturating_duration_since(shown)
            .as_nanos()
            .div_ceil(self.refresh.as_nanos());
        Some(shown + self.refresh * u32::try_from(count).ok()?)
    }

    fn plan(&mut self, id: u64, target: Instant, close: bool) -> Plan {
        self.taken = Some(target);
        if self.planned.len() == 16 {
            self.planned.pop_front();
        }
        self.planned.push_back((id, target, close));
        Plan::Now
    }

    /// Picture `id` has just been decoded.
    pub fn arrived(&mut self, id: u64, now: Instant) -> Plan {
        let busy = now.checked_sub(Duration::from_millis(100));
        if self.repeats[0].is_some() && self.repeats[0] > busy {
            return Plan::Refresh;
        }
        // Nothing has been shown yet, so there is no rhythm to follow.
        let Some(target) = self.refresh_after(now + self.lead) else {
            return Plan::Refresh;
        };
        match self.taken {
            Some(taken) if taken + self.refresh / 2 > target => {
                Plan::Hold(taken + self.refresh - self.lead)
            }
            _ => self.plan(id, target, target - now < self.lead * 5 / 4),
        }
    }

    /// The wait of picture `id` is over and no newer one came.
    pub fn due(&mut self, id: u64) -> Plan {
        let Some(taken) = self.taken else {
            return Plan::Refresh;
        };
        self.plan(id, taken + self.refresh, true)
    }

    /// The window drew picture `id`, which may be one it drew before.
    pub fn drew(&mut self, id: u64, repeat: bool, now: Instant) {
        if repeat {
            self.repeats = [self.repeats[1], Some(now)];
        } else if self.planned.iter().any(|p| p.0 == id) {
            return;
        }
        let next = self.refresh_after(now + self.refresh / 5);
        self.taken = next.max(self.taken.map(|taken| taken + self.refresh));
        // Nothing is ever this far ahead. The rhythm changed.
        if self.taken > Some(now + self.refresh * 4) {
            self.taken = next;
        }
    }

    /// Picture `id` reached the screen.
    pub fn shown(&mut self, id: u64, at: Instant) {
        self.shown = Some(at);
        let Some(index) = self.planned.iter().position(|p| p.0 == id) else {
            return;
        };
        let (_, target, close) = self.planned.drain(..=index).next_back().unwrap();
        let half = self.refresh / 2;
        if at > target + half {
            self.lead = (self.lead + self.refresh / 16).min(self.refresh * 3 / 4);
            self.taken = self.taken.map(|taken| taken + self.refresh);
        } else if at + half < target {
            self.lead = (self.lead - self.refresh / 32).max(self.refresh / 5);
            self.taken = self.taken.map(|taken| taken - self.refresh);
        } else if close {
            self.lead = (self.lead - self.refresh / 1024).max(self.refresh / 5);
        }
    }
}

fn refresh(hz: Option<u32>) -> Duration {
    Duration::from_secs(1) / hz.unwrap_or(60).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REFRESH: Duration = Duration::from_nanos(1_000_000_000 / 60);

    /// Plays decode times in microseconds on a 60 Hz screen that queues what it is given. Returns
    /// how long each picture that was shown took, and the longest queue.
    fn play(decoded: &[u64], drawing: Duration, at_once: bool, phase: u64) -> (Vec<f64>, u32) {
        let start = Instant::now();
        let at = |us: u64| start + Duration::from_micros(us);
        let screen = at(decoded[0] + phase);
        let refresh_after = |time: Instant| {
            (time.saturating_duration_since(screen).as_nanos()).div_ceil(REFRESH.as_nanos()) as u32
        };
        let mut rule = AtOnce::new(Some(60));
        let (mut queue_end, mut deepest) = (0, 0);
        let mut ready = VecDeque::new();
        let mut waits = Vec::new();
        let mut held: Option<(usize, Instant)> = None;
        let mut pending: Option<usize> = None;
        let mut tick = 1;
        let mut i = 0;
        while i < decoded.len() {
            let arrival = at(decoded[i]);
            let next_tick = screen + REFRESH * tick;
            let wake = held
                .map_or(arrival, |held| held.1.min(arrival))
                .min(next_tick);
            while let Some(&(id, shown)) = ready.front()
                && shown <= wake
            {
                if id % REPORT_EVERY == 0 {
                    rule.shown(id, shown);
                }
                ready.pop_front();
            }
            let mut draw = |picture: usize, now: Instant, rule: &mut AtOnce| {
                let first = refresh_after(now + drawing).max(1);
                let slot = first.max(queue_end + 1);
                deepest = deepest.max(slot - first);
                queue_end = slot;
                let shown = screen + REFRESH * slot;
                waits.push((shown - at(decoded[picture])).as_secs_f64() * 1e3);
                ready.push_back((picture as u64, shown));
                rule.drew(picture as u64, false, now);
            };
            if let Some((picture, due)) = held
                && due <= wake
            {
                held = None;
                // Timers are late.
                let now = due + Duration::from_micros(700);
                assert_eq!(rule.due(picture as u64), Plan::Now);
                draw(picture, now, &mut rule);
            } else if arrival <= next_tick {
                let plan = if at_once {
                    rule.arrived(i as u64, arrival)
                } else {
                    Plan::Refresh
                };
                held = None;
                match plan {
                    Plan::Now => draw(i, arrival, &mut rule),
                    Plan::Hold(until) => held = Some((i, until)),
                    Plan::Refresh => pending = Some(i),
                }
                i += 1;
            } else {
                if let Some(picture) = pending.take() {
                    draw(picture, next_tick, &mut rule);
                }
                tick += 1;
            }
        }
        (waits, deepest)
    }

    fn typical(mut waits: Vec<f64>) -> f64 {
        waits.sort_by(f64::total_cmp);
        waits[waits.len() / 2]
    }

    #[test]
    fn pictures_reach_the_screen_sooner_and_never_pile_up() {
        // Uneven arrivals, like in recordings of games over Wi-Fi.
        let mut seed = 7u64;
        let decoded: Vec<u64> = (0..3_000u64)
            .map(|n| {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                50_000 + n * 16_667 + (seed >> 33) % 7_000
            })
            .collect();
        for drawing in [Duration::from_millis(3), Duration::from_millis(8)] {
            let (mut before, mut after) = (Vec::new(), Vec::new());
            for phase in (0..16_000).step_by(2_000) {
                before.extend(play(&decoded, drawing, false, phase).0);
                let (waits, queue) = play(&decoded, drawing, true, phase);
                assert!(queue <= 2, "{queue} refreshes behind");
                after.extend(waits);
            }
            assert!(after.len() > before.len());
            assert!(typical(after) < typical(before) - 5.);
        }
    }
}
