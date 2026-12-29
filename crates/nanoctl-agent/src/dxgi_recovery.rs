use std::time::{Duration, Instant};

/// A foreground change normally produces new pixels. Give the compositor
/// time to deliver them before reopening a silent duplication session.
#[derive(Default)]
pub(crate) struct ForegroundChange {
    previous: Option<usize>,
    waiting_since: Option<Instant>,
}

impl ForegroundChange {
    pub(crate) fn observe(&mut self, now: Instant, window: usize, on_display: bool) {
        // Windows briefly has no foreground window during some switches.
        if window == 0 || self.previous.replace(window).is_none_or(|id| id == window) {
            return;
        }
        self.waiting_since = on_display.then_some(now);
    }

    pub(crate) fn clear(&mut self) {
        self.waiting_since = None;
    }

    pub(crate) fn stalled(&self, now: Instant) -> bool {
        self.waiting_since
            .is_some_and(|at| now.duration_since(at) >= Duration::from_millis(350))
    }
}

/// Limits rebuilds until capture proves the replacement session is healthy.
#[derive(Default)]
pub(crate) struct DxgiRecoveryBudget {
    consecutive_recoveries: u8,
}

impl DxgiRecoveryBudget {
    /// Reserve a rebuild attempt, including attempts whose creation succeeds.
    /// The first transition is immediate; repeated failures back off to 1s.
    pub(crate) fn next_recovery_delay(&mut self) -> Option<Duration> {
        if self.consecutive_recoveries >= 5 {
            return None;
        }
        let delay = match self.consecutive_recoveries {
            0 => Duration::ZERO,
            n => Duration::from_millis((250_u64 << (n - 1)).min(1_000)),
        };
        self.consecutive_recoveries += 1;
        Some(delay)
    }

    /// Call only after a frame, or a clean timeout with a current factory.
    /// Successful device creation alone does not establish capture health.
    pub(crate) fn record_healthy_capture(&mut self) {
        self.consecutive_recoveries = 0;
    }
}

/// Decides whether a quiet capture session can be rebuilt on its current GPU
/// device. A new device makes the encoder open a new session, which starts with
/// a small low-quality keyframe. Doing that on a still screen is visible.
#[derive(Default)]
pub(crate) struct QuietRebuild {
    delivered: bool,
}

impl QuietRebuild {
    pub(crate) fn record_frame(&mut self) {
        self.delivered = true;
    }

    /// A live session sends its first frame right after a rebuild. If the last
    /// one sent nothing, the device may be the problem, so replace it as well.
    pub(crate) fn keep_device(&mut self, healthy: bool) -> bool {
        std::mem::take(&mut self.delivered) && healthy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_switch_without_new_pixels_shortens_the_idle_timeout() {
        let mut change = ForegroundChange::default();
        let start = Instant::now();
        let later = start + Duration::from_millis(400);
        change.observe(start, 1, true);
        change.observe(start, 0, false);
        assert!(!change.stalled(later));
        change.observe(start, 2, false);
        assert!(!change.stalled(later));
        change.observe(start, 3, true);
        assert!(!change.stalled(start + Duration::from_millis(300)));
        change.clear(); // A normal switch delivered a frame.
        change.observe(later, 3, true);
        assert!(!change.stalled(later));
        change.observe(later, 4, true);
        change.observe(later + Duration::from_millis(200), 4, true);
        assert!(change.stalled(later + Duration::from_millis(400)));
        change.clear(); // One recovery per switch.
        assert!(!change.stalled(later + Duration::from_secs(2)));
    }

    #[test]
    fn a_still_screen_keeps_its_device_but_a_silent_session_gets_a_new_one() {
        let mut quiet = QuietRebuild::default();
        // Still screen: every rebuild delivers one frame, then goes quiet.
        for _ in 0..100 {
            quiet.record_frame();
            assert!(quiet.keep_device(true));
        }
        // Dead session: the last rebuild delivered nothing.
        assert!(!quiet.keep_device(true));
        assert!(!quiet.keep_device(true));
        // A replacement that works can be kept again, unless it is lost.
        quiet.record_frame();
        assert!(quiet.keep_device(true));
        quiet.record_frame();
        assert!(!quiet.keep_device(false));
    }

    #[test]
    fn successful_rebuilds_with_immediate_capture_errors_back_off_and_stop() {
        let mut budget = DxgiRecoveryBudget::default();
        // Each replacement is created successfully but immediately reports
        // access loss or a stale factory. Creation must not renew the budget.
        let delays: Vec<_> = (0..5)
            .map(|_| budget.next_recovery_delay().expect("rebuild allowed"))
            .collect();
        assert_eq!(
            delays,
            [0, 250, 500, 1_000, 1_000].map(Duration::from_millis)
        );
        assert_eq!(budget.next_recovery_delay(), None);
        assert_eq!(budget.next_recovery_delay(), None);
    }

    #[test]
    fn healthy_capture_restores_the_full_budget_for_later_transitions() {
        let mut budget = DxgiRecoveryBudget::default();
        for _ in 0..10 {
            assert_eq!(budget.next_recovery_delay(), Some(Duration::ZERO));
            assert_eq!(
                budget.next_recovery_delay(),
                Some(Duration::from_millis(250))
            );
            budget.record_healthy_capture();
        }
        for _ in 0..5 {
            assert!(budget.next_recovery_delay().is_some());
        }
        assert_eq!(budget.next_recovery_delay(), None);
    }
}
