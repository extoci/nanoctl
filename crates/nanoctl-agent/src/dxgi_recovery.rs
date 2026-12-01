use std::time::Duration;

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

#[cfg(test)]
mod tests {
    use super::*;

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
