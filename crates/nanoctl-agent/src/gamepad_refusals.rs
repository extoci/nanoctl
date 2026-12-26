//! Controller states that the virtual pad driver refused, for one slot.
//!
//! ViGEmBus takes a report only while Windows has a read waiting on the pad.
//! Two reports close together can both arrive before the next read. Without a
//! retry here, the refused state waits for the viewer's next copy (5 ms at
//! best), and a release can erase a press that no game ever saw.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Delay between attempts. Windows waits in whole milliseconds.
pub(crate) const RETRY_INTERVAL: Duration = Duration::from_millis(1);
/// The viewer repeats a change after 5 ms, so retries stop there. A pad that
/// nobody reads gets no more retries until the driver takes a report again.
const RETRY_WINDOW: Duration = Duration::from_millis(5);
const MAX_QUEUED: usize = 8;

/// What the driver did with one report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    Taken,
    Refused,
    /// The driver already had this state, so there was no driver call. This
    /// says nothing about whether anyone reads the pad.
    Unchanged,
}

/// The only path for button and stick state to a pad. States go out in order,
/// so a retry can never replace a newer state that the driver already took.
#[derive(Debug)]
pub(crate) struct Refusals<T> {
    queued: VecDeque<T>,
    /// First refusal since the driver last took a report.
    since: Option<Instant>,
    /// Neutral state for a pad whose viewer went quiet. No viewer repeat will
    /// correct held buttons then, so this has no retry deadline. Any newer
    /// state removes it.
    neutral: Option<T>,
}

impl<T> Default for Refusals<T> {
    fn default() -> Self {
        Self {
            queued: VecDeque::new(),
            since: None,
            neutral: None,
        }
    }
}

impl<T: Copy> Refusals<T> {
    /// Send `report` behind any refused states. `same_edges` allows a newer state to replace the last
    /// refused one when no button changed between them.
    pub(crate) fn submit<E>(
        &mut self,
        report: T,
        now: Instant,
        same_edges: impl FnOnce(&T, &T) -> bool,
        send: impl FnMut(T) -> Result<Delivery, E>,
    ) -> Result<(), E> {
        self.neutral = None;
        self.expire(now);
        let full = self.queued.len() >= MAX_QUEUED;
        match self.queued.back_mut() {
            Some(last) if full || same_edges(last, &report) => *last = report,
            _ => self.queued.push_back(report),
        }
        // A new report still gets one attempt after an unread pad's window
        // expires. Only its older queued states have been discarded.
        self.drain(now, send)
    }

    pub(crate) fn retry<E>(
        &mut self,
        now: Instant,
        send: impl FnMut(T) -> Result<Delivery, E>,
    ) -> Result<(), E> {
        // A delayed worker wake must not deliver an old button edge after
        // the retry window has ended.
        self.expire(now);
        self.drain(now, send)
    }

    fn drain<E>(
        &mut self,
        now: Instant,
        mut send: impl FnMut(T) -> Result<Delivery, E>,
    ) -> Result<(), E> {
        while let Some(&report) = self.queued.front() {
            match send(report) {
                Ok(Delivery::Taken) => {
                    self.queued.pop_front();
                    self.since = None;
                }
                Ok(Delivery::Unchanged) => {
                    self.queued.pop_front();
                }
                Ok(Delivery::Refused) => {
                    self.since.get_or_insert(now);
                    break;
                }
                Err(error) => {
                    self.clear();
                    return Err(error);
                }
            }
        }
        self.expire(now);
        Ok(())
    }

    /// Replace everything still waiting with the neutral state.
    pub(crate) fn set_neutral(&mut self, neutral: T) {
        self.clear();
        self.neutral = Some(neutral);
    }

    pub(crate) fn retry_neutral<E>(
        &mut self,
        send: impl FnOnce(T) -> Result<Delivery, E>,
    ) -> Result<(), E> {
        if let Some(neutral) = self.neutral.take()
            && send(neutral)? == Delivery::Refused
        {
            self.neutral = Some(neutral);
        }
        Ok(())
    }

    /// The driver took a report that did not go through this queue, such as
    /// motion. Someone reads the pad, so the next refusal is worth retrying.
    pub(crate) fn note_read(&mut self) {
        self.since = None;
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Whether nothing needs a fast retry. A neutral state does not.
    pub(crate) fn is_empty(&self) -> bool {
        self.queued.is_empty()
    }

    /// Whether any state still waits for a read, including a neutral one.
    pub(crate) fn is_waiting(&self) -> bool {
        !self.queued.is_empty() || self.neutral.is_some()
    }

    /// Old states must not arrive late. The viewer's repeats take over.
    fn expire(&mut self, now: Instant) {
        if self
            .since
            .is_some_and(|since| now.saturating_duration_since(since) >= RETRY_WINDOW)
        {
            self.queued.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (buttons, stick)
    type State = (u16, i16);

    /// Takes one report for each count in `reads`.
    #[derive(Default)]
    struct Driver {
        reads: usize,
        attempts: usize,
        taken: Vec<State>,
    }

    impl Driver {
        fn send(&mut self, state: State) -> Result<Delivery, ()> {
            if self.taken.last() == Some(&state) {
                return Ok(Delivery::Unchanged);
            }
            self.attempts += 1;
            if self.reads == 0 {
                return Ok(Delivery::Refused);
            }
            self.reads -= 1;
            self.taken.push(state);
            Ok(Delivery::Taken)
        }
    }

    fn submit(refusals: &mut Refusals<State>, driver: &mut Driver, state: State, now: Instant) {
        refusals
            .submit(state, now, |a, b| a.0 == b.0, |state| driver.send(state))
            .unwrap();
    }

    #[test]
    fn refused_press_goes_out_before_its_release_and_sticks_stay_current() {
        let now = Instant::now();
        let mut refusals = Refusals::default();
        let mut driver = Driver::default();
        submit(&mut refusals, &mut driver, (1, 10), now);
        submit(&mut refusals, &mut driver, (1, 20), now);
        submit(&mut refusals, &mut driver, (0, 20), now);
        submit(&mut refusals, &mut driver, (0, 30), now);
        for _ in 0..3 {
            driver.reads = 1;
            refusals.retry(now, |state| driver.send(state)).unwrap();
        }
        assert_eq!(driver.taken, [(1, 20), (0, 30)]);
        assert!(refusals.is_empty());
    }

    #[test]
    fn no_retry_follows_a_newer_accepted_state() {
        // Every pattern of driver readiness over twelve attempts.
        for pattern in 0u32..1 << 12 {
            let start = Instant::now();
            let mut refusals = Refusals::default();
            let mut taken: Vec<State> = Vec::new();
            for step in 0..12u32 {
                let now = start + Duration::from_micros(700) * step;
                let mut ready = pattern & (1 << step) != 0;
                let send = |state| {
                    let took = std::mem::take(&mut ready);
                    if took {
                        taken.push(state);
                    }
                    Ok::<_, ()>(if took {
                        Delivery::Taken
                    } else {
                        Delivery::Refused
                    })
                };
                if step % 3 == 2 {
                    refusals.retry(now, send).unwrap();
                } else {
                    // The stick value is the age of the state.
                    let state = ((step / 2 % 2) as u16, step as i16);
                    refusals
                        .submit(state, now, |a, b| a.0 == b.0, send)
                        .unwrap();
                }
            }
            assert!(taken.is_sorted_by(|a, b| a.1 < b.1), "{pattern:b}");
        }
    }

    #[test]
    fn unread_pad_stops_retrying_until_the_driver_takes_a_report() {
        let start = Instant::now();
        let mut refusals = Refusals::default();
        let mut driver = Driver::default();
        submit(&mut refusals, &mut driver, (1, 0), start);
        refusals
            .retry(start + RETRY_WINDOW, |state| driver.send(state))
            .unwrap();
        assert!(refusals.is_empty());
        assert_eq!(driver.attempts, 1);
        // Later reports get one attempt each, as without this queue.
        for step in 1..=100 {
            let now = start + RETRY_WINDOW + Duration::from_millis(step);
            submit(&mut refusals, &mut driver, (step as u16, 0), now);
            assert!(refusals.is_empty());
        }
        assert_eq!(driver.attempts, 101);
        // Delivery makes the next refusal worth retrying again.
        let now = start + Duration::from_secs(1);
        driver.reads = 1;
        submit(&mut refusals, &mut driver, (1, 0), now);
        submit(&mut refusals, &mut driver, (0, 0), now);
        assert!(!refusals.is_empty());
        assert_eq!(driver.taken, [(1, 0)]);
    }

    #[test]
    fn unchanged_state_does_not_restart_the_retry_window() {
        let start = Instant::now();
        let mut refusals = Refusals::default();
        let mut driver = Driver {
            reads: 1,
            ..Default::default()
        };
        submit(&mut refusals, &mut driver, (0, 0), start);
        submit(&mut refusals, &mut driver, (1, 0), start);
        assert!(!refusals.is_empty());
        let later = start + RETRY_WINDOW;
        submit(&mut refusals, &mut driver, (0, 0), later);
        assert!(refusals.is_empty());
        submit(&mut refusals, &mut driver, (1, 0), later);
        assert!(refusals.is_empty());
        assert_eq!(driver.taken, [(0, 0)]);
    }

    #[test]
    fn neutral_waits_without_a_deadline_until_newer_input() {
        let start = Instant::now();
        let mut refusals = Refusals::default();
        let mut driver = Driver::default();
        submit(&mut refusals, &mut driver, (1, 0), start);
        refusals.set_neutral((0, 0));
        assert!(refusals.is_empty() && refusals.is_waiting());
        for _ in 0..100 {
            refusals.retry_neutral(|state| driver.send(state)).unwrap();
        }
        assert!(refusals.is_waiting());
        driver.reads = 1;
        refusals.retry_neutral(|state| driver.send(state)).unwrap();
        assert_eq!(driver.taken, [(0, 0)]);
        assert!(!refusals.is_waiting());

        refusals.set_neutral((0, 0));
        submit(&mut refusals, &mut driver, (2, 0), start);
        driver.reads = 9;
        refusals.retry(start, |state| driver.send(state)).unwrap();
        refusals.retry_neutral(|state| driver.send(state)).unwrap();
        assert_eq!(driver.taken, [(0, 0), (2, 0)]);
    }

    #[test]
    fn a_delayed_retry_does_not_deliver_an_expired_press() {
        let start = Instant::now();
        let mut refusals = Refusals::default();
        let mut driver = Driver::default();
        submit(&mut refusals, &mut driver, (1, 0), start);
        driver.reads = 1;
        refusals
            .retry(start + RETRY_WINDOW, |state| driver.send(state))
            .unwrap();
        assert!(driver.taken.is_empty());
        assert!(refusals.is_empty());
        assert_eq!(driver.attempts, 1);
    }

    #[test]
    fn queue_is_bounded_and_keeps_the_final_state() {
        let now = Instant::now();
        let mut refusals = Refusals::default();
        let mut driver = Driver::default();
        for buttons in 0..100 {
            submit(&mut refusals, &mut driver, (buttons, 0), now);
        }
        driver.reads = 100;
        refusals.retry(now, |state| driver.send(state)).unwrap();
        assert_eq!(driver.taken.len(), MAX_QUEUED);
        assert_eq!(driver.taken.last(), Some(&(99, 0)));
    }
}
