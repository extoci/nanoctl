use std::time::{Duration, Instant};

const TIERS: [f64; 3] = [1.0, 0.75, 0.5];
const DOWN_FRAMES: u16 = 90;
const UP_FRAMES: u16 = 600;
const COOLDOWN: Duration = Duration::from_secs(4);
/// A down-scale within this window after an up-scale means the machine sat
/// exactly on the tier boundary: fixed thresholds cannot settle there, so
/// each failed probe doubles the evidence the next one needs.
const OSCILLATION_WINDOW: Duration = Duration::from_secs(30);
/// Sustained stability at any tier decays the backoff so genuinely lighter
/// content is re-probed eventually.
const BACKOFF_DECAY: Duration = Duration::from_secs(120);
const MAX_UP_BACKOFF: u16 = 16;

/// Reduce resolution only when sustained processing cost exceeds the live frame interval.
/// Recovery requires spare capacity for the larger frame and lasts much longer.
pub(super) struct ResolutionScaler {
    tier: usize,
    over_frames: u16,
    under_frames: u16,
    cooldown_until: Option<Instant>,
    fps: u16,
    cost_ema: Option<f64>,
    up_backoff: u16,
    last_up: Option<Instant>,
    last_transition: Option<Instant>,
}

impl ResolutionScaler {
    pub(super) fn new(fps: u16) -> Self {
        Self {
            tier: 0,
            over_frames: 0,
            under_frames: 0,
            cooldown_until: None,
            fps,
            cost_ema: None,
            up_backoff: 1,
            last_up: None,
            last_transition: None,
        }
    }

    fn scale(&self) -> f64 {
        TIERS[self.tier]
    }

    pub(super) fn limits(&self, content: (u32, u32), caps: (u32, u32)) -> (u32, u32) {
        if self.tier == 0 {
            return caps;
        }
        // The configured limits may exceed the actual display dimensions.
        let (width, height) = super::fit_dimensions(content.0, content.1, caps.0, caps.1);
        let scaled = |side| ((f64::from(side) * self.scale()) as u32).max(2) & !1;
        (scaled(width), scaled(height))
    }

    pub(super) fn set_fps(&mut self, fps: u16) {
        if self.fps != fps {
            self.fps = fps;
            self.reset_samples();
        }
    }

    fn reset_samples(&mut self) {
        self.over_frames = 0;
        self.under_frames = 0;
        self.cost_ema = None;
    }

    pub(super) fn observe(&mut self, cost: Duration) {
        if self.up_backoff > 1
            && self
                .last_transition
                .is_some_and(|at| at.elapsed() > BACKOFF_DECAY)
        {
            self.up_backoff /= 2;
            self.last_transition = Some(Instant::now());
        }
        if self
            .cooldown_until
            .is_some_and(|until| Instant::now() < until)
        {
            return;
        }
        let cost = cost.as_secs_f64();
        let ema = self
            .cost_ema
            .map_or(cost, |previous| previous * 0.95 + cost * 0.05);
        self.cost_ema = Some(ema);
        let budget = 1.0 / f64::from(self.fps.max(1));
        let now = Instant::now();
        if ema > budget && self.tier + 1 < TIERS.len() {
            self.under_frames = 0;
            self.over_frames += 1;
            if self.over_frames < DOWN_FRAMES {
                return;
            }
            self.tier += 1;
            if self.last_up.is_some_and(|at| at.elapsed() < OSCILLATION_WINDOW) {
                self.up_backoff = (self.up_backoff.saturating_mul(2)).min(MAX_UP_BACKOFF);
            }
            self.last_up = None;
        } else if ema < budget * 0.4 && self.tier > 0 {
            self.over_frames = 0;
            self.under_frames = self.under_frames.saturating_add(1);
            if u32::from(self.under_frames) < u32::from(UP_FRAMES) * u32::from(self.up_backoff) {
                return;
            }
            self.tier -= 1;
            self.last_up = Some(now);
        } else {
            self.over_frames = 0;
            self.under_frames = 0;
            return;
        }
        self.last_transition = Some(now);
        self.reset_samples();
        self.cooldown_until = Some(Instant::now() + COOLDOWN);
        tracing::info!(
            scale = self.scale(),
            fps = self.fps,
            "adjusting capture resolution for encode cost"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_follow_display_size_and_existing_network_caps() {
        let mut scaler = ResolutionScaler::new(60);
        scaler.tier = 1;
        assert_eq!(scaler.limits((1600, 1200), (3840, 2160)), (1200, 900));
        scaler.tier = 2;
        assert_eq!(scaler.limits((1600, 1200), (800, 600)), (400, 300));
    }

    #[test]
    fn resolution_scaler_keeps_full_size_when_frames_meet_the_deadline() {
        let mut scaler = ResolutionScaler::new(60);
        for _ in 0..300 {
            scaler.observe(Duration::from_millis(15));
        }
        assert_eq!(scaler.scale(), 1.0);
    }

    #[test]
    fn resolution_scaler_discards_old_samples_after_fps_change() {
        let mut scaler = ResolutionScaler::new(60);
        for _ in 0..89 {
            scaler.observe(Duration::from_millis(40));
        }
        scaler.set_fps(30);
        scaler.observe(Duration::from_millis(10));
        assert_eq!(scaler.scale(), 1.0);
    }

    #[test]
    fn resolution_scaler_steps_down_only_after_sustained_overload() {
        let mut scaler = ResolutionScaler::new(60);
        let frame = Duration::from_millis(20);
        // Brief overload must not scale: keyframe spikes and noise stay below
        // the consecutive-frame requirement.
        for _ in 0..DOWN_FRAMES - 1 {
            scaler.observe(frame);
        }
        assert_eq!(scaler.scale(), 1.0);
        scaler.observe(frame);
        assert_eq!(scaler.scale(), 0.75);
    }

    #[test]
    fn resolution_scaler_recovers_only_after_sustained_headroom() {
        let mut scaler = ResolutionScaler::new(60);
        let frame = Duration::from_millis(20);
        for _ in 0..DOWN_FRAMES {
            scaler.observe(frame);
        }
        assert_eq!(scaler.scale(), 0.75);
        // The cooldown alone prevents a second transition.
        for _ in 0..UP_FRAMES {
            scaler.observe(frame / 4);
        }
        assert_eq!(scaler.scale(), 0.75);
        scaler.cooldown_until = None;
        for _ in 0..UP_FRAMES {
            scaler.observe(frame / 4);
        }
        assert_eq!(scaler.scale(), 1.0);
    }


    #[test]
    fn resolution_scaler_backoff_damps_boundary_oscillation() {
        let mut scaler = ResolutionScaler::new(60);
        let frame = Duration::from_millis(20);
        // Drive down, clear the cooldown, then recover up: first probe is cheap.
        for _ in 0..DOWN_FRAMES {
            scaler.observe(frame);
        }
        assert_eq!(scaler.scale(), 0.75);
        scaler.cooldown_until = None;
        for _ in 0..UP_FRAMES {
            scaler.observe(frame / 4);
        }
        assert_eq!(scaler.scale(), 1.0);
        // The boundary machine overloads again right after the probe.
        scaler.cooldown_until = None;
        for _ in 0..DOWN_FRAMES {
            scaler.observe(frame);
        }
        assert_eq!(scaler.scale(), 0.75);
        assert_eq!(scaler.up_backoff, 2);
        // The next up-probe must survive twice the evidence window.
        scaler.cooldown_until = None;
        for _ in 0..UP_FRAMES {
            scaler.observe(frame / 4);
        }
        assert_eq!(scaler.scale(), 0.75);
        for _ in 0..UP_FRAMES {
            scaler.observe(frame / 4);
        }
        assert_eq!(scaler.scale(), 1.0);
    }

    #[test]
    fn resolution_scaler_backoff_decays_after_sustained_stability() {
        let mut scaler = ResolutionScaler::new(60);
        scaler.up_backoff = 8;
        scaler.last_transition = Some(Instant::now() - BACKOFF_DECAY - Duration::from_secs(1));
        scaler.observe(Duration::from_millis(5));
        assert_eq!(scaler.up_backoff, 4);
        // The decay restarted the stability clock: no further decay right away.
        scaler.observe(Duration::from_millis(5));
        assert_eq!(scaler.up_backoff, 4);
    }

    #[test]
    fn resolution_scaler_first_overload_does_not_trigger_backoff() {
        let mut scaler = ResolutionScaler::new(60);
        let frame = Duration::from_millis(20);
        for _ in 0..DOWN_FRAMES {
            scaler.observe(frame);
        }
        assert_eq!(scaler.scale(), 0.75);
        assert_eq!(scaler.up_backoff, 1);
    }

    #[test]
    fn resolution_scaler_counters_reset_on_mixed_signal() {
        let mut scaler = ResolutionScaler::new(60);
        let frame = Duration::from_millis(20);
        for _ in 0..DOWN_FRAMES - 1 {
            scaler.observe(frame);
        }
        // A single dead-zone frame must not erase the overload run: the
        // smoothed cost absorbs isolated noise exactly so keyframe spikes and
        // jitter cannot reset progress. Sustained dead-zone input does.
        scaler.observe(frame / 2);
        scaler.observe(frame);
        assert_eq!(scaler.scale(), 0.75);
        // A run interrupted well before the threshold must reset: 60 frames
        // of overload, enough dead-zone input for the smoothed cost to leave
        // the over band, then a fresh run one short of the threshold.
        let mut scaler = ResolutionScaler::new(60);
        for _ in 0..60 {
            scaler.observe(frame);
        }
        for _ in 0..20 {
            scaler.observe(frame / 2);
        }
        for _ in 0..DOWN_FRAMES - 1 {
            scaler.observe(frame);
        }
        assert_eq!(scaler.scale(), 1.0);
    }
}
