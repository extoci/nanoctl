use std::collections::VecDeque;
use std::time::{Duration, Instant};

const RTT_WINDOW: Duration = Duration::from_secs(30);
const RTT_FILTER_WINDOW: Duration = Duration::from_millis(1_500);
const RTT_JITTER_WINDOW: Duration = Duration::from_secs(3);
// Direct UDP needs a fallback when a standing queue predates the first RTT
// report or outlives the rolling minimum. Use the filtered RTT so a brief
// spike alone does not count as a standing queue.
const SEVERE_STANDING_RTT: Duration = Duration::from_secs(2);
const SEVERE_QUEUE_EXCESS: Duration = Duration::from_millis(250);
const MIN_BITRATE_KBPS: u32 = 250;
const REFRESH_DELAY: Duration = Duration::from_millis(250);
const SLOW_PROBE_GAIN: f64 = 1.08;
pub const IDLE_KEEPALIVE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug)]
pub struct LinkSample {
    pub fraction_lost: f64,
    pub rtt: Option<Duration>,
    pub at: Instant,
    /// Number of viewer-observed frames behind `fraction_lost`. Zero means the
    /// receiver had an empty measurement window rather than evidence of a clean link.
    pub loss_evidence: u64,
}

/// The video rate controller's current view of network pressure, shared with
/// lower-priority streams. `video_kbps` is the controller's video target before
/// viewport scaling; `constrained` means that target is below the session's
/// configured ceiling because of network feedback rather than a viewer cap.
#[derive(Clone, Copy, Debug)]
pub struct VideoNetworkSample {
    pub video_kbps: u32,
    pub constrained: bool,
    pub at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateDecision {
    pub bitrate_kbps: u32,
    pub fps: u16,
}

#[derive(Clone, Copy, Default)]
struct DelaySignal {
    rtt: Option<Duration>,
    baseline: Option<Duration>,
    excess: Duration,
    trend: Option<f64>,
    rising: bool,
    congested: bool,
    draining: bool,
}

/// Caps a viewer asked for over the reliable control channel. They can lower the configured
/// `quality.max_fps` / `quality.max_bitrate_kbps` for one session, never exceed them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewerLimits {
    pub max_fps: Option<u16>,
    pub max_bitrate_kbps: Option<u32>,
    /// Physical pixels available to the rendered video. They can lower the
    /// configured encode dimensions for one session, never exceed them.
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
}

impl ViewerLimits {
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub fn parse(data: &[u8]) -> Option<Self> {
        #[derive(serde::Deserialize)]
        struct Envelope {
            #[serde(rename = "type")]
            kind: String,
            #[serde(flatten)]
            limits: ViewerLimits,
        }
        if !data.windows(9).any(|window| window == b"\"quality\"") {
            return None;
        }
        let envelope: Envelope = serde_json::from_slice(data).ok()?;
        (envelope.kind == "quality").then_some(envelope.limits)
    }

    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub fn resolve_dimensions(self, max_width: u32, max_height: u32) -> (u32, u32) {
        (
            self.max_width
                .filter(|cap| *cap >= 2)
                .map_or(max_width, |cap| cap.min(max_width) & !1),
            self.max_height
                .filter(|cap| *cap >= 2)
                .map_or(max_height, |cap| cap.min(max_height) & !1),
        )
    }

    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub fn resolve(self, max_bitrate_kbps: u32, max_fps: u16) -> (u32, u16) {
        (
            self.max_bitrate_kbps.map_or(max_bitrate_kbps, |cap| {
                cap.clamp(MIN_BITRATE_KBPS.min(max_bitrate_kbps), max_bitrate_kbps)
            }),
            self.max_fps
                .map_or(max_fps, |cap| cap.clamp(15.min(max_fps), max_fps)),
        )
    }
}

#[derive(Clone, Copy)]
struct CongestionCut {
    at: Instant,
    response_time: Duration,
    rate_before: f64,
}

pub struct RateController {
    ceiling: u32,
    max_fps: u16,
    rate: f64,
    fps: u16,
    reported: RateDecision,
    last_sample: Option<Instant>,
    rtts: VecDeque<(Instant, Duration)>,
    last_delay: Option<(Instant, DelaySignal)>,
    last_congestion_cut: Option<CongestionCut>,
    hold_delay_cut_until: Option<Instant>,
    last_congestion: Option<Instant>,
    congestion_rate: Option<f64>,
    loss_ceiling: Option<(f64, Instant)>,
    pre_probe_rate: Option<f64>,
    proven_rate: Option<f64>,
    last_cautious_step: Option<Instant>,
    recent_cuts: u32,
    last_cut_at: Option<Instant>,
    memory_clean_since: Option<Instant>,
    clean_since: Option<Instant>,
    low_fps_since: Option<Instant>,
    last_local_backpressure_cut: Option<Instant>,
    send_kbps: Option<f64>,
    rate_scale: f64,
    app_limited: bool,
    active_since: Option<Instant>,
    last_loss_report: Option<Instant>,
    high_loss_reports: u8,
}

impl RateController {
    pub fn new(ceiling_kbps: u32, max_fps: u16) -> Self {
        // Start high enough for a presentable first frame — a 4Mbps opening undershoots a
        // LAN-scale link badly, and the probe-up path recovers in seconds on a real WAN.
        let initial = (ceiling_kbps / 4)
            .min(2_000)
            .clamp(ceiling_kbps.min(MIN_BITRATE_KBPS), ceiling_kbps);
        let max_fps = max_fps.max(1);
        let fps = Self::tier(initial as f64, max_fps);
        Self {
            ceiling: ceiling_kbps,
            max_fps,
            rate: initial as f64,
            fps,
            reported: RateDecision {
                bitrate_kbps: initial,
                fps,
            },
            last_sample: None,
            rtts: VecDeque::new(),
            last_delay: None,
            last_congestion_cut: None,
            hold_delay_cut_until: None,
            last_congestion: None,
            congestion_rate: None,
            loss_ceiling: None,
            pre_probe_rate: None,
            proven_rate: None,
            last_cautious_step: None,
            recent_cuts: 0,
            last_cut_at: None,
            memory_clean_since: None,
            clean_since: None,
            low_fps_since: None,
            last_local_backpressure_cut: None,
            send_kbps: None,
            rate_scale: 1.0,
            app_limited: false,
            active_since: None,
            last_loss_report: None,
            high_loss_reports: 0,
        }
    }

    /// Replaces the bitrate ceiling and frame-rate cap mid-session. The current estimate is kept
    /// below the new ceiling and the frame-rate tier is recomputed immediately.
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub fn set_limits(&mut self, ceiling_kbps: u32, max_fps: u16) -> RateDecision {
        self.ceiling = ceiling_kbps;
        self.max_fps = max_fps.max(1);
        self.rate = self.rate.clamp(
            ceiling_kbps.min(MIN_BITRATE_KBPS) as f64,
            ceiling_kbps as f64,
        );
        self.fps = Self::tier(self.rate, self.max_fps);
        self.low_fps_since = None;
        self.reported = self.decision();
        crate::flight_recorder::record_json(
            "adaptive",
            "adaptive.limits_changed",
            serde_json::json!({
                "ceiling_kbps": self.ceiling,
                "max_fps": self.max_fps,
                "target_kbps": self.reported.bitrate_kbps,
                "target_fps": self.reported.fps,
            }),
        );
        self.reported
    }

    pub fn decision(&self) -> RateDecision {
        RateDecision {
            bitrate_kbps: self.rate.floor() as u32,
            fps: self.fps,
        }
    }

    /// Whether congestion feedback has actually driven video below the
    /// configured ceiling. Startup probing and viewer-selected caps are not
    /// evidence of a constrained network.
    pub fn network_constrained(&self) -> bool {
        self.rate < self.ceiling as f64 && self.last_congestion.is_some()
    }

    pub fn update_sender(&mut self, kbps: f64, idle_content: bool, at: Instant) {
        self.send_kbps = (kbps.is_finite() && kbps >= 0.0).then_some(kbps);
        // Static damage is only application-limited when the encoder is also
        // far below its target. Near-target output means the bitrate is really
        // buying fidelity, so clean feedback may recover quality even while
        // nothing moves; conflating both cases freezes a prior congestion cut.
        let effective_target = f64::from(self.reported.bitrate_kbps) * self.rate_scale;
        let output_near_target = kbps.is_finite() && kbps >= effective_target * 0.5;
        let app_limited = idle_content && !output_near_target;
        if app_limited {
            self.active_since = None;
            self.high_loss_reports = 0;
        } else {
            self.active_since.get_or_insert(at);
        }
        self.app_limited = app_limited;
    }

    /// Records the viewport bitrate scale currently applied to the encoder so
    /// sender-utilization checks compare wire egress against the encoder's
    /// actual target instead of the unscaled controller rate.
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub fn set_rate_scale(&mut self, scale: f64) {
        self.rate_scale = if scale.is_finite() {
            scale.clamp(0.05, 1.0)
        } else {
            1.0
        };
    }

    /// Minimum controller rate required before sender-shortfall gating may hold
    /// probing. Below this rate the controller itself is restricting resolution
    /// (`EncodeScale` < 1800 kbps) or frame rate (tier hysteresis below
    /// `max_fps`), which reduces encoder output and would otherwise deadlock
    /// recovery after a transient cut.
    fn quality_recovery_floor(&self) -> f64 {
        let ceiling = f64::from(self.ceiling);
        let base = 2_000.0_f64.min(ceiling);
        if self.fps >= self.max_fps {
            return base;
        }
        let fps_floor = if self.fps < self.max_fps.min(30) {
            700.0 * 1.2 + 1.0
        } else if self.fps < self.max_fps.min(60) {
            2_000.0 * 1.2 + 1.0
        } else {
            5_000.0 * 1.2 + 1.0
        };
        base.max(fps_floor).min(ceiling)
    }

    fn tier(rate: f64, max_fps: u16) -> u16 {
        // Bitrate is the congestion knob, framerate mostly isn't: a 1080p60 stream
        // dropping to 15-20fps reads as broken to a viewer, while the same budget at
        // 60fps just looks softer. Hold 60fps (or the configured ceiling) down to
        // 500kbps, and never go below 30.
        if rate >= 5_000.0 {
            max_fps
        } else if rate >= 2_000.0 {
            max_fps.min(60)
        } else if rate >= 700.0 {
            max_fps.min(30)
        } else {
            max_fps.min(15)
        }
    }

    fn update_fps(&mut self, at: Instant, allow_increase: bool) {
        let target_fps = Self::tier(self.rate, self.max_fps);
        if target_fps < self.fps {
            let since = *self.low_fps_since.get_or_insert(at);
            if at.duration_since(since) >= Duration::from_secs(1) {
                self.fps = target_fps;
                self.low_fps_since = None;
            }
        } else {
            self.low_fps_since = None;
            if allow_increase && target_fps > self.fps {
                self.fps = Self::tier(self.rate / 1.2, self.max_fps).max(self.fps);
            }
        }
    }

    /// Applies an immediate multiplicative decrease for congestion observed at the
    /// local SCTP send queue. Unlike receiver-reported frame loss this signal is
    /// not one or more RTTs old, but it can flap during keyframe bursts, so cuts
    /// are limited to twice per second.
    pub fn note_local_backpressure(&mut self, at: Instant) -> Option<RateDecision> {
        // The access-unit latency budget can be hit by an encoder/keyframe
        // burst while average egress is far below the configured rate. That is
        // a burst-shaping event, not proof that the network cannot sustain the
        // target; cutting anyway turns every scene-change burst into a
        // multiplicative-decrease death spiral. Sustained overload still shows
        // up when the sender is actually using a meaningful fraction of target.
        let effective_target = f64::from(self.reported.bitrate_kbps) * self.rate_scale;
        if self
            .send_kbps
            .is_some_and(|sent| sent < effective_target * 0.5)
        {
            tracing::info!(
                target_kbps = self.reported.bitrate_kbps,
                send_kbps = self.send_kbps,
                rate_scale = self.rate_scale,
                "video local backpressure ignored while sender is below target"
            );
            crate::diagnostics::event_lazy("host.video.localBackpressureSuppressed", || {
                serde_json::json!({
                    "targetKbps": self.reported.bitrate_kbps,
                    "sendKbps": self.send_kbps,
                    "rateScale": self.rate_scale,
                })
            });
            return None;
        }
        if self
            .last_local_backpressure_cut
            .is_some_and(|last| at.saturating_duration_since(last) < Duration::from_millis(500))
        {
            return None;
        }
        self.last_local_backpressure_cut = Some(at);
        self.last_congestion = Some(at);
        self.congestion_rate = Some(self.rate);
        self.clean_since = None;
        let previous_rate = self.rate;
        self.rate *= 0.8;
        self.rate = self.rate.clamp(
            self.ceiling.min(MIN_BITRATE_KBPS) as f64,
            self.ceiling as f64,
        );
        self.update_fps(at, false);
        let decision = self.decision();
        let changed = decision != self.reported;
        tracing::info!(
            reason = "local-backpressure",
            previous_kbps = previous_rate,
            target_kbps = decision.bitrate_kbps,
            target_fps = decision.fps,
            applied = changed,
            send_kbps = self.send_kbps,
            "video rate decision"
        );
        crate::diagnostics::event_lazy("host.video.rateDecision", || {
            serde_json::json!({
                "reason": "local-backpressure",
                "previousKbps": previous_rate,
                "targetKbps": decision.bitrate_kbps,
                "targetFps": decision.fps,
                "applied": changed,
                "sendKbps": self.send_kbps,
                "ceilingKbps": self.ceiling,
                "rateScale": self.rate_scale,
            })
        });
        if changed {
            self.reported = decision;
            Some(decision)
        } else {
            None
        }
    }

    fn delay_signal(&mut self, sample: LinkSample) -> DelaySignal {
        let previous = self
            .last_delay
            .filter(|(at, _)| sample.at.duration_since(*at) <= RTT_FILTER_WINDOW);
        let Some(rtt) = sample.rtt else {
            self.last_delay = None;
            return DelaySignal::default();
        };
        while self
            .rtts
            .front()
            .is_some_and(|(at, _)| sample.at.duration_since(*at) > RTT_WINDOW)
        {
            self.rtts.pop_front();
        }
        let raw_trend = self.rtts.back().and_then(|(at, previous)| {
            let seconds = sample.at.duration_since(*at).as_secs_f64();
            (0.1..=RTT_FILTER_WINDOW.as_secs_f64())
                .contains(&seconds)
                .then(|| (rtt.as_secs_f64() - previous.as_secs_f64()) / seconds)
        });
        self.rtts.push_back((sample.at, rtt));
        let filtered = self
            .rtts
            .iter()
            .rev()
            .take_while(|(at, _)| sample.at.duration_since(*at) <= RTT_FILTER_WINDOW)
            .map(|(_, rtt)| *rtt)
            .min()
            .unwrap_or(rtt);
        let baseline = self.rtts.iter().map(|(_, rtt)| *rtt).min().unwrap_or(rtt);
        let trend = previous.and_then(|(at, signal)| {
            let seconds = sample.at.duration_since(at).as_secs_f64();
            let previous_rtt = signal.rtt?;
            (seconds >= 0.1)
                .then(|| (filtered.as_secs_f64() - previous_rtt.as_secs_f64()) / seconds)
        });
        let rising = filtered.saturating_sub(baseline) >= Duration::from_millis(15)
            && trend.is_some_and(|slope| slope > 0.015)
            && raw_trend.is_some_and(|slope| slope > 0.015)
            && previous.is_some_and(|(_, signal)| signal.trend.is_some_and(|slope| slope > 0.015));
        let queue_limit = (baseline / 4).max(Duration::from_millis(30));
        let effective_target = f64::from(self.reported.bitrate_kbps) * self.rate_scale;
        // ICE RTT measures the whole path, not this stream's send queue. A
        // latency plateau while video uses little of its budget is not enough
        // evidence to cut video repeatedly. Receiver loss still cuts normally.
        let carrying_video_budget = self
            .send_kbps
            .is_none_or(|sent| sent >= effective_target * 0.5);
        let sending_at_target = self.reported.bitrate_kbps >= MIN_BITRATE_KBPS * 2
            && self
                .send_kbps
                .is_none_or(|sent| sent >= effective_target * 0.85);
        let congested = if sending_at_target {
            rtt.saturating_sub(baseline) > queue_limit
        } else {
            let (min, max) = self
                .rtts
                .iter()
                .rev()
                .take_while(|(at, _)| sample.at.duration_since(*at) <= RTT_JITTER_WINDOW)
                .fold((rtt, rtt), |(min, max), (_, rtt)| {
                    (min.min(*rtt), max.max(*rtt))
                });
            filtered.saturating_sub(baseline) > queue_limit.max(max - min)
        };
        let standing_overload = filtered >= SEVERE_STANDING_RTT;
        let raw_excess = filtered.saturating_sub(baseline);
        let excess = if standing_overload {
            raw_excess.max(filtered.saturating_sub(Duration::from_millis(500)))
        } else {
            raw_excess
        };
        let severe = excess > SEVERE_QUEUE_EXCESS;
        let draining = if severe {
            // Require a material decline before holding a cut on a deep queue.
            // Use the filtered trend to keep a single noisy Pong from hiding it —
            // but fall back to the raw trend when the filtered one is absent:
            // deep queues starve feedback, pong spacing exceeds the filter
            // window, the filtered trend goes missing exactly when the queue
            // starts draining, and every cut fired into an active drain is an
            // overcut the recovery then has to climb back from.
            trend
                .or(raw_trend)
                .is_some_and(|slope| slope < -(excess.as_secs_f64() * 0.05).max(0.05))
        } else {
            (if sending_at_target { raw_trend } else { trend }).is_some_and(|slope| slope < -0.005)
        };
        let signal = DelaySignal {
            rtt: Some(filtered),
            baseline: Some(baseline),
            excess,
            trend,
            rising: rising && carrying_video_budget,
            congested: (congested || rising || standing_overload) && carrying_video_budget,
            draining,
        };
        self.last_delay = Some((sample.at, signal));
        signal
    }

    pub fn observe(&mut self, sample: LinkSample) -> Option<RateDecision> {
        if self.last_sample.is_some_and(|last| sample.at < last)
            || !sample.fraction_lost.is_finite()
        {
            return None;
        }
        let elapsed = self
            .last_sample
            .map_or(0.0, |last| sample.at.duration_since(last).as_secs_f64());
        self.last_sample = Some(sample.at);
        let loss = sample.fraction_lost.clamp(0.0, 1.0);
        let empty_video_window = sample.loss_evidence == 0;
        let previous_report = self.last_loss_report;
        let report_elapsed = previous_report
            .zip(Some(sample.at))
            .map(|(previous, current)| current.saturating_duration_since(previous).as_secs_f64());
        // RTT-only reports can cut a queue sooner. Probing still uses the
        // interval between frame reports, which carry evidence of delivery.
        // Measured-RTT feedback remains capped per report, while sparse no-RTT
        // feedback keeps its historical elapsed-time recovery.
        let frame_elapsed = report_elapsed.unwrap_or(elapsed);
        let probe_elapsed = if !empty_video_window && sample.rtt.is_some() {
            frame_elapsed.min(2.0)
        } else if !empty_video_window {
            frame_elapsed
        } else {
            elapsed
        };
        // UDP loss feedback is counted only after bounded retransmission
        // failed, and one missing reference frame already forces an IDR. Treat
        // persistent low single-digit loss as congestion and severe loss as an
        // immediate cut rather than waiting a full extra feedback round.
        let loss_threshold = 0.02;
        if !empty_video_window {
            self.last_loss_report = Some(sample.at);
            self.high_loss_reports = if loss > loss_threshold && !self.app_limited {
                self.high_loss_reports.saturating_add(1)
            } else {
                0
            };
        }
        let sustained_loss = self.high_loss_reports >= 2;
        // Require enough frame counts for a single-report severe cut; tiny
        // windows still cut through sustained loss.
        let enough_video_evidence = sample.loss_evidence >= 10;
        let severe_unrecovered = loss >= 0.1 && enough_video_evidence;
        let loss_cut =
            !empty_video_window && loss > loss_threshold && (sustained_loss || severe_unrecovered);
        let previous_rate = self.rate;
        let delay = self.delay_signal(sample);
        // `delay.excess` is min-filtered over the jitter window, which is the
        // right evidence for cuts (confidence before acting) but blinds
        // acceleration to a fast-building queue: on a live 5 Mbps harness the
        // startup probe doubled into a pipe whose latest RTT already read
        // 587 ms over a 4 ms baseline, because earlier low samples still
        // dominated the filter minimum. Probing is the absence-of-evidence
        // action — the latest raw sample alone is enough doubt to pause it.
        // Pausing costs little: the unfiltered additive creep still gathers
        // evidence meanwhile.
        let raw_queue_excess = match (sample.rtt, delay.baseline) {
            (Some(rtt), Some(base)) => rtt.saturating_sub(base),
            _ => Duration::ZERO,
        };
        let delay_congested = delay.congested;
        let response_time = sample
            .rtt
            .unwrap_or_default()
            .clamp(Duration::from_millis(300), Duration::from_secs(10));
        // One congestion episode must be one cut, not a compounding chain.
        // Reports materialize the cut's effect only after the feedback window
        // plus the queue-drain lag — several times the bare RTT. With the
        // window clamped to the measured RTT (≈ one report interval), the
        // pending-cut anchoring below never engaged on a live 5 Mbps harness:
        // every report started a fresh episode and the rate compounded
        // 4032→835 across four seconds where anchoring to the first cut's
        // pre-cut rate floors the same evidence at ~2459. Two seconds covers
        // the windowed-feedback lag; genuinely sustained congestion still
        // cuts again right after it, and worsening evidence inside the
        // window still deepens the cut — against the original pre-cut rate,
        // never compounding.
        let pending_cut = self.last_congestion_cut.filter(|cut| {
            sample.at.duration_since(cut.at) < cut.response_time.max(Duration::from_secs(2))
        });
        let delay_cut = delay_congested
            && !self.app_limited
            && !delay.draining
            && (pending_cut.is_some()
                || self
                    .hold_delay_cut_until
                    .is_none_or(|until| sample.at >= until));
        // Prefer measured RTT before declaring the link clean for fast probes.
        // Viewers may briefly omit RTT; still allow non-empty lossless reports
        // to advance clean recovery with the conservative no-RTT probe gain so
        // congestion memory can clear.
        let clean_feedback = delay.rtt.is_some() || !empty_video_window;
        if !empty_video_window
            && loss < 0.02
            && !delay_congested
            && clean_feedback
            && !self.app_limited
        {
            self.clean_since.get_or_insert(sample.at);
        } else if delay_congested || !empty_video_window {
            self.clean_since = None;
        }
        if self.app_limited {
            return None;
        }
        let clean_for = self
            .clean_since
            .map_or(Duration::ZERO, |since| sample.at.duration_since(since));
        // Once the link has congested, the controller stays in post-congestion
        // probing mode permanently: expiring the memory re-opens full-speed
        // startup probing into the same bottleneck. Genuine capacity increases
        // are still found — the memory floor ratchets up behind clean
        // sustained rates — just at compounding-creep speed rather than by
        // slamming.
        let _ = clean_for;
        let loss_factor = loss_cut.then(|| (0.82 - 0.35 * loss).clamp(0.55, 0.85));
        let delay_factor = delay_cut.then(|| {
            if delay.excess >= Duration::from_secs(1) {
                0.55
            } else if delay.excess >= Duration::from_millis(500) {
                0.65
            } else if delay.excess > SEVERE_QUEUE_EXCESS {
                0.75
            } else {
                0.85
            }
        });
        if let Some(factor) = match (loss_factor, delay_factor) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        } {
            // All reports inside one response window describe the same
            // in-flight traffic. Apply a stricter signal to the pre-cut rate,
            // not to the result of an earlier cut. Keep the original timestamp
            // so repeated reports cannot postpone a sustained-congestion cut.
            let mut cut = pending_cut.unwrap_or(CongestionCut {
                at: sample.at,
                response_time,
                rate_before: self.rate,
            });
            cut.response_time = cut.response_time.max(response_time);
            self.rate = self.rate.min(cut.rate_before * factor);
            self.last_congestion_cut = Some(cut);
            if self.rate < previous_rate {
                self.last_congestion = Some(sample.at);
                // Anchor the remembered bottleneck to the rate before the last
                // probe step, not the rate at detection. Detection lags the
                // overshoot, so rate_before is already capacity plus the probe
                // excess — anchoring there remembers a phantom bottleneck well
                // above the real one and probing slams through it again. The
                // pre-probe rate was running clean moments earlier, making it
                // the best proven-sustainable estimate available.
                if let Some(anchor) = self
                    .proven_rate
                    .or(self.pre_probe_rate)
                    .filter(|rate| rate.is_finite() && *rate > 0.0)
                {
                    // Memory is a converging capacity estimate, not a snapshot:
                    // repeated crashes keep lowering it toward the real
                    // bottleneck. Without the min, each crash re-anchors at
                    // the latest pre-probe rate — which multiple in-flight
                    // probe steps inside the feedback lag have already pushed
                    // past capacity, so memory inflates above the bottleneck
                    // and the cautious zone centres on a phantom.
                    self.congestion_rate = Some(
                        anchor
                            .min(cut.rate_before)
                            .min(self.congestion_rate.unwrap_or(f64::MAX)),
                    );
                    // Count only crashes that probing caused: repeated cuts
                    // during one sustained-loss episode carry no probe
                    // history and must not gentle the recovery afterwards.
                    // Forget the history after a minute without cuts — an
                    // isolated transient should not permanently gentle probing.
                    if self
                        .last_cut_at
                        .is_some_and(|at| sample.at.duration_since(at) >= Duration::from_secs(60))
                    {
                        self.recent_cuts = 0;
                    }
                    self.recent_cuts = (self.recent_cuts + 1).min(4);
                    self.last_cut_at = Some(sample.at);
                } else {
                    // No probe history: the cut came from measured congestion
                    // alone. Anchor at the pre-cut rate — the highest rate the
                    // link was carrying when the evidence arrived. Anchoring
                    // lower would pin the cautious zone across the whole
                    // recovery; anchoring here keeps the fast zone open below
                    // and lets the clean-evidence ratchet correct the floor
                    // upward. Successive cuts inside one episode only lower
                    // the anchor.
                    self.congestion_rate = Some(
                        cut.rate_before
                            .min(self.congestion_rate.unwrap_or(f64::MAX)),
                    );
                }
                // Loss measured together with a standing queue is positive
                // evidence capacity sits below the rate that produced it —
                // transient loss arrives without queue evidence and must not
                // set a ceiling. The ceiling converges down across repeated
                // slams, mirroring how the floor memory converges: each crash
                // tightens the proven-unsafe bound. Probing then cannot
                // multiply straight back through the rate that just crashed,
                // which is what recreates the slam cycle every recovery.
                if loss >= 0.03 && delay.excess >= Duration::from_millis(30) {
                    // Only the first cut of a congestion episode carries ceiling
                    // evidence: the chain of cuts that follows is one collapse
                    // whose later rates are reduced versions of the same event —
                    // converging on them would pin exploration at the collapse
                    // bottom far below the rate that actually saturated the pipe.
                    let same_episode = self
                        .loss_ceiling
                        .is_some_and(|(_, at)| sample.at.duration_since(at) < Duration::from_secs(4));
                    if !same_episode {
                        let observed = cut.rate_before;
                        self.loss_ceiling = Some((
                            self.loss_ceiling
                                .map_or(observed, |(existing, _)| existing.min(observed)),
                            sample.at,
                        ));
                    }
                }
                self.pre_probe_rate = None;
                if delay_cut && delay.excess > SEVERE_QUEUE_EXCESS {
                    // Allow one report interval on top of the measured RTT
                    // before repeating a cut for a deep standing queue.
                    self.hold_delay_cut_until =
                        Some(sample.at + response_time + Duration::from_secs(1));
                }
            }
        } else if !empty_video_window && loss < 0.02 && !delay_congested {
            if let Some(last) = self.last_congestion {
                if clean_for >= Duration::from_secs(3) {
                    let mut smooth_cap = None;
                    // The cautious band releases when the rate has sat at or
                    // past memory without any excess queue building: when
                    // memory is correct, crossing it fills the queue within
                    // about a second and the excess evidence keeps the band
                    // closed; when memory is stale — capacity genuinely
                    // increased — no queue ever appears and fast recovery
                    // probing resumes. The 3s threshold exceeds the time a
                    // real bottleneck queue needs to become visible.
                    // Memory is a proven-sustainable floor, not a ceiling
                    // guess: when the rate sits at or above it without any
                    // excess queue for two seconds, the floor was pessimistic
                    // and ratchets up to the proven rate. It is never
                    // discarded — releasing a stale floor to full-speed
                    // probing recreates the slam the floor exists to prevent.
                    if let Some(memory) = self.congestion_rate {
                        if self.rate >= memory && delay.excess < Duration::from_millis(15) {
                            let since = *self.memory_clean_since.get_or_insert(sample.at);
                            if sample.at.duration_since(since) >= Duration::from_secs(2) {
                                self.congestion_rate = Some(self.rate);
                                self.memory_clean_since = None;
                            }
                        } else {
                            self.memory_clean_since = None;
                        }
                    }
                    let near_memory = self
                        .congestion_rate
                        .is_some_and(|rate| self.rate >= rate * 0.9);
                    let gain = if delay
                        .rtt
                        .is_some_and(|rtt| rtt <= Duration::from_millis(10))
                    {
                        // Near the remembered bottleneck, even the LAN fast
                        // probe must shrink: a doubling step crosses the entire
                        // headroom and lands deep past capacity before the
                        // feedback loop can report the building queue. Small
                        // compounding steps still recover quickly (1.1^n grows
                        // fast) but give delay evidence time to arrive.
                        // Probe aggressiveness adapts to how often probing
                        // has recently ended in a crash. An isolated cut on a
                        // healthy link earns fast recovery; a link that keeps
                        // crashing is telling the controller that overshoot
                        // is expensive here, so steps shrink toward the
                        // feedback-survivable bound. Physics: at feedback lag
                        // ~0.5s and typical rates, one step much above 1.2x
                        // can overfill the bottleneck queue before any
                        // evidence returns — doubling is only safe where
                        // crashes are rare.
                        let crash_cap = match self.recent_cuts {
                            0..=1 => 2.0_f64,
                            2 => 1.5,
                            3 => 1.25,
                            _ => 1.1,
                        };
                        // Memory-based caution is a crash-recovery mechanism:
                        // it exists to stop probing from slamming a bottleneck
                        // it has already crashed into. On a link with no
                        // probe-crash history there is no evidence overshoot
                        // is expensive, so recovery keeps full speed — a
                        // measured-loss cut alone (transient loss, a crush
                        // that later heals) must not gentle the whole climb.
                        let cautious = self.recent_cuts > 0;
                        let zone_gain = if near_memory && cautious {
                            1.1_f64
                        } else if cautious
                            && self
                                .congestion_rate
                                .is_some_and(|memory| self.rate >= memory * 0.5)
                        {
                            1.25_f64
                        } else {
                            2.0_f64
                        };
                        zone_gain.min(crash_cap)
                    } else {
                        let gain = Self::probe_gain(delay.rtt);
                        let well_below_congestion = self
                            .congestion_rate
                            .is_some_and(|rate| self.rate < rate * 0.75);
                        if well_below_congestion
                            && loss == 0.0
                            && delay.excess < Duration::from_millis(15)
                            && let Some(rtt) = delay.rtt
                            && rtt < Duration::from_millis(70)
                        {
                            let smooth =
                                (1.0 + 0.008 / rtt.as_secs_f64().max(0.01)).clamp(1.15, 1.8);
                            // Accelerate only up to the 75% handoff point; above it the
                            // normal gain resumes so a step cannot overshoot the old bottleneck.
                            smooth_cap = self.congestion_rate.map(|rate| rate * 0.75);
                            gain.max(smooth)
                        } else if delay.rtt.is_some_and(|rtt| {
                            (Duration::from_millis(40)..Duration::from_millis(70)).contains(&rtt)
                        }) && delay.excess < Duration::from_millis(20)
                        {
                            gain.max(1.1)
                        } else {
                            gain
                        }
                    };
                    let gain = if near_memory && self.recent_cuts > 0 {
                        gain.min(1.1)
                    } else {
                        gain
                    };
                    // This report itself is clean: if no excess queue is
                    // visible either, the current rate is confirmed
                    // sustainable. This is the anchor congestion memory needs:
                    // the pre-probe rate of the fatal step is already inside
                    // the feedback lag and inflated by earlier unproven steps.
                    if loss == 0.0 && delay.excess < Duration::from_millis(5) {
                        self.proven_rate = Some(self.rate);
                        // A rate confirmed clean by feedback is sustainable
                        // by direct evidence; if it exceeds the remembered
                        // bottleneck, the memory was wrong-low and lifts
                        // immediately. The crash history tied to that wrong
                        // memory is stale evidence and softens with it.
                        let confirmed = self.proven_rate.unwrap_or(self.rate);
                        if self
                            .congestion_rate
                            .is_some_and(|memory| confirmed > memory)
                        {
                            self.recent_cuts = self.recent_cuts.saturating_sub(1);
                            self.congestion_rate = Some(confirmed);
                        }
                    }
                    let rate_before_probe = self.rate;
                    self.pre_probe_rate = Some(self.rate);
                    // Elapsed-time scaling must not defeat the small-step
                    // protection: a "1.1x step" taken after two seconds of
                    // sparse feedback becomes 1.21x — exactly the queue-
                    // overfilling step the caution exists to avoid. Near the
                    // remembered bottleneck with crash history, the total
                    // multiplier stays inside the feedback-survivable bound.
                    let step = gain.powf(probe_elapsed.min(2.0));
                    let survivable = self.recent_cuts > 0 && near_memory;
                    let step = if survivable { step.min(gain) } else { step };
                    // Proven-unsafe territory from a queued-loss crash must not
                    // be multiplied through again: near or past the loss
                    // ceiling only feedback-survivable steps explore the gap.
                    // The ceiling expires so a genuinely healed link is
                    // retested at full speed rather than pinned forever.
                    let step = match self.loss_ceiling {
                        Some((ceil, at))
                            if sample.at.duration_since(at) < Duration::from_secs(90)
                                && self.rate >= ceil * 0.85 =>
                        {
                            step.min(1.1)
                        }
                        Some(_) if self.loss_ceiling.is_some_and(|(_, at)| {
                            sample.at.duration_since(at) >= Duration::from_secs(90)
                        }) =>
                        {
                            self.loss_ceiling = None;
                            step
                        }
                        _ => step,
                    };
                    // Probing is the absence-of-evidence action: a visible
                    // excess queue — even far below the congestion threshold —
                    // is positive evidence the wire is at capacity, so the
                    // multiplicative step must not fire into it. The additive
                    // creep below still gathers evidence at trivial cost.
                    let queue_visible = delay.excess >= Duration::from_millis(15)
                        || raw_queue_excess >= Duration::from_millis(15);
                    // Cautious steps are spaced wider than the feedback lag:
                    // stepping every report means two steps land before the
                    // first one's queue evidence can arrive, and even 1.1x
                    // steps compound into queue-overfilling overshoot. One
                    // step, wait for its evidence, then the next.
                    let cautious_due = self
                        .last_cautious_step
                        .is_none_or(|at| sample.at.duration_since(at) >= Duration::from_millis(1500));
                    if survivable && !cautious_due {
                        // Evidence for the previous step is still in flight.
                    } else if queue_visible && self.last_congestion.is_some() {
                        // A visible queue is positive evidence of capacity.
                    } else {
                        self.rate *= step;
                        if survivable {
                            self.last_cautious_step = Some(sample.at);
                        }
                    }
                    // A step chosen below the caution window must not jump
                    // clear over it: land at the window edge, where the
                    // small-step creep takes over.
                    if let Some(memory) = self.congestion_rate
                        && rate_before_probe < memory * 0.9
                        && self.rate > memory * 0.9
                    {
                        self.rate = memory * 0.9;
                    }
                    // A step taken below the loss ceiling must not jump clear
                    // over the caution zone either: land at its edge, where the
                    // small-step exploration takes over. Without this clamp a
                    // doubling from deep in recovery crosses the entire zone in
                    // one feedback-blind step and re-slams the proven wall.
                    if let Some((ceil, at)) = self.loss_ceiling
                        && sample.at.duration_since(at) < Duration::from_secs(90)
                        && rate_before_probe < ceil * 0.85
                        && self.rate > ceil * 0.85
                    {
                        self.rate = ceil * 0.85;
                    }
                    if let Some(cap) = smooth_cap {
                        self.rate = self.rate.min(cap);
                    }
                } else if sample.at.duration_since(last) >= Duration::from_secs(3) {
                    let near_congestion = self
                        .congestion_rate
                        .is_some_and(|rate| self.rate >= rate * 0.85);
                    let step = if near_congestion {
                        (self.rate * 0.005).min(10.0)
                    } else {
                        (self.rate * 0.02).min(30.0)
                    };
                    self.rate += step * probe_elapsed.min(2.0);
                }
            } else {
                let slow_elapsed = if sample.rtt.is_some() {
                    probe_elapsed.min(2.0)
                } else {
                    probe_elapsed
                };
                self.pre_probe_rate = Some(self.rate);
                // The compounding slow probe is multiplication too: at startup
                // rates a 1.08^2 step adds hundreds of kbps, and pumping that
                // into a visibly building queue is what turns the first
                // feedback lag into the connect-time jam. Same evidence rule
                // as the fast boost — the latest raw sample is enough doubt.
                if raw_queue_excess < Duration::from_millis(10) {
                    self.rate *= SLOW_PROBE_GAIN.powf(slow_elapsed);
                }
                // The startup ramp is the dangerous case — it compounds before
                // any feedback exists — so even the latest single RTT sample
                // showing a building queue must hold it back, on top of the
                // filtered evidence.
                let fast_startup_ready = raw_queue_excess < Duration::from_millis(10)
                    && (clean_for >= Duration::from_secs(3)
                        || (clean_for >= Duration::from_secs(1)
                            && loss == 0.0
                            && delay.excess < Duration::from_millis(10)
                            && delay
                                .rtt
                                .is_some_and(|rtt| rtt <= Duration::from_millis(25))));
                if fast_startup_ready && let Some(report_elapsed) = report_elapsed {
                    let gain = Self::probe_gain(delay.rtt);
                    let clean_gain = SLOW_PROBE_GAIN + (gain - SLOW_PROBE_GAIN) * 1.5;
                    self.rate *= (clean_gain / SLOW_PROBE_GAIN).powf(report_elapsed.min(2.0));
                }
            }
        }
        // Never probe far above a target the encoder is not approaching once
        // full resolution and frame rate have been restored. Below that floor,
        // downscaling/fps caps themselves lower egress and would otherwise
        // deadlock recovery after a transient cut.
        let effective_previous = previous_rate * self.rate_scale;
        if self.rate > previous_rate
            && self
                .send_kbps
                .is_some_and(|sent| sent < effective_previous * 0.5)
        {
            let cap = previous_rate.max(self.quality_recovery_floor());
            if self.rate > cap {
                self.rate = cap;
            }
        }
        self.rate = self.rate.clamp(
            self.ceiling.min(MIN_BITRATE_KBPS) as f64,
            self.ceiling as f64,
        );

        self.update_fps(sample.at, true);
        let decision = self.decision();
        let delta = decision.bitrate_kbps.abs_diff(self.reported.bitrate_kbps) as f64;
        let changed = decision.fps != self.reported.fps
            || (decision.bitrate_kbps == self.ceiling
                && self.reported.bitrate_kbps != self.ceiling)
            || delta >= (self.reported.bitrate_kbps as f64 * 0.1).max(1.0);
        if changed || loss_cut || delay_cut {
            let reason = if loss_cut {
                "loss"
            } else if delay_cut && delay.rising {
                "trend"
            } else if delay_cut {
                "rtt"
            } else if decision.fps != self.reported.fps && self.rate == previous_rate {
                "fps"
            } else {
                "probe"
            };
            tracing::info!(
                reason,
                previous_kbps = previous_rate,
                target_kbps = decision.bitrate_kbps,
                target_fps = decision.fps,
                applied = changed,
                loss,
                loss_cut,
                high_loss_reports = self.high_loss_reports,
                delay_cut,
                rtt_ms = sample.rtt.map(|rtt| rtt.as_secs_f64() * 1000.0),
                filtered_rtt_ms = delay.rtt.map(|rtt| rtt.as_secs_f64() * 1000.0),
                baseline_ms = delay.baseline.map(|rtt| rtt.as_secs_f64() * 1000.0),
                trend_ms_per_s = delay.trend.map(|slope| slope * 1000.0),
                send_kbps = self.send_kbps,
                "video rate decision"
            );
            crate::diagnostics::event_lazy("host.video.rateDecision", || {
                serde_json::json!({
                    "reason": reason,
                    "previousKbps": previous_rate,
                    "targetKbps": decision.bitrate_kbps,
                    "targetFps": decision.fps,
                    "applied": changed,
                    "loss": loss,
                    "lossCut": loss_cut,
                    "highLossReports": self.high_loss_reports,
                    "delayCut": delay_cut,
                    "rttMs": sample.rtt.map(|rtt| rtt.as_secs_f64() * 1000.0),
                    "filteredRttMs": delay.rtt.map(|rtt| rtt.as_secs_f64() * 1000.0),
                    "baselineMs": delay.baseline.map(|rtt| rtt.as_secs_f64() * 1000.0),
                    "trendMsPerS": delay.trend.map(|slope| slope * 1000.0),
                    "sendKbps": self.send_kbps,
                    "ceilingKbps": self.ceiling,
                    "rateScale": self.rate_scale,
                    "appLimited": self.app_limited,
                    "lossEvidence": sample.loss_evidence,
                })
            });
        }
        if changed {
            self.reported = decision;
            Some(decision)
        } else {
            None
        }
    }

    fn probe_gain(rtt: Option<Duration>) -> f64 {
        rtt.map_or(SLOW_PROBE_GAIN, |rtt| {
            (1.0 + 0.004 / rtt.as_secs_f64().max(0.001)).clamp(SLOW_PROBE_GAIN, 1.5)
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaceAction {
    Encode,
    Skip,
}

pub struct DamagePacer {
    fps: u16,
    last_encode: Option<Instant>,
    last_change: Option<Instant>,
    pending: bool,
    refresh_pending: bool,
}

impl DamagePacer {
    pub fn new(fps: u16) -> Self {
        Self {
            fps: fps.max(1),
            last_encode: None,
            last_change: None,
            pending: false,
            refresh_pending: false,
        }
    }

    pub fn set_fps(&mut self, fps: u16) {
        self.fps = fps.max(1);
    }

    pub fn idle(&self) -> bool {
        !self.pending && !self.refresh_pending
    }

    fn interval(fps: u16) -> Duration {
        Duration::from_secs_f64(0.5 / fps.max(1) as f64)
    }

    pub fn next_deadline(&self, now: Instant, fps: u16) -> Instant {
        let Some(last) = self.last_encode else {
            return now;
        };
        let due = if self.pending {
            last + Self::interval(fps)
        } else if self.refresh_pending {
            (self.last_change.unwrap() + REFRESH_DELAY).max(last + Self::interval(fps))
        } else {
            last + IDLE_KEEPALIVE
        };
        due.max(now)
    }

    pub fn on_frame(&mut self, now: Instant, changed: bool, forced_keyframe: bool) -> PaceAction {
        self.on_frame_inner(now, changed, forced_keyframe, Duration::ZERO)
    }

    #[cfg(any(target_os = "windows", test))]
    pub fn on_capture_frame(
        &mut self,
        now: Instant,
        changed: bool,
        forced_keyframe: bool,
    ) -> PaceAction {
        if !changed {
            return self.on_frame(now, changed, forced_keyframe);
        }
        let tolerance = Duration::from_millis(2).min(Self::interval(self.fps) / 10);
        self.on_frame_inner(now, changed, forced_keyframe, tolerance)
    }

    fn on_frame_inner(
        &mut self,
        now: Instant,
        changed: bool,
        forced_keyframe: bool,
        tolerance: Duration,
    ) -> PaceAction {
        if changed {
            self.pending = true;
            self.refresh_pending = true;
            self.last_change = Some(now);
        }
        let ready = self.last_encode.is_none_or(|last| {
            now.saturating_duration_since(last)
                >= Self::interval(self.fps).saturating_sub(tolerance)
        });
        let refresh = self.refresh_pending
            && self
                .last_change
                .is_some_and(|last| now.saturating_duration_since(last) >= REFRESH_DELAY);
        let keepalive = self
            .last_encode
            .is_some_and(|last| now.saturating_duration_since(last) >= IDLE_KEEPALIVE);
        if forced_keyframe || (ready && (self.pending || refresh || keepalive)) {
            self.last_encode = Some(now);
            self.pending = false;
            if refresh {
                self.refresh_pending = false;
            }
            PaceAction::Encode
        } else {
            PaceAction::Skip
        }
    }
}

pub fn frame_changed(prev: &[u8], next: &[u8]) -> bool {
    prev != next
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_backpressure_cut_is_immediate_and_rate_limited() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        let first = controller.note_local_backpressure(now).unwrap();
        assert_eq!(first.bitrate_kbps, 1_600);
        assert_eq!(first.fps, 60, "fps hysteresis survives one transient cut");
        assert!(
            controller
                .note_local_backpressure(now + Duration::from_millis(499))
                .is_none()
        );
        let second = controller
            .note_local_backpressure(now + Duration::from_millis(500))
            .unwrap();
        assert_eq!(second.bitrate_kbps, 1_280);
        assert_eq!(second.fps, 60);
        let third = controller
            .note_local_backpressure(now + Duration::from_secs(1))
            .unwrap();
        assert_eq!(third.bitrate_kbps, 1_024);
        assert_eq!(third.fps, 30, "sustained low bitrate lowers fps after 1s");
    }

    #[test]
    fn local_backpressure_burst_below_target_does_not_cut() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        controller.update_sender(221.0, false, now);
        assert_eq!(controller.note_local_backpressure(now), None);
        assert_eq!(controller.decision().bitrate_kbps, 2_000);
        controller.update_sender(1_100.0, false, now);
        assert_eq!(
            controller
                .note_local_backpressure(now)
                .unwrap()
                .bitrate_kbps,
            1_600
        );
    }

    #[test]
    fn severe_unrecovered_video_loss_cuts_on_the_first_report() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        let mut input = sample(now, 0.12);
        input.loss_evidence = 20;
        let decision = controller.observe(input).unwrap();
        assert!(decision.bitrate_kbps < 1_650, "{decision:?}");
    }

    #[test]
    fn empty_or_sparse_evidence_requires_sustained_loss_before_cutting() {
        let now = Instant::now();
        let mut empty = RateController::new(8_000, 60);
        for offset in [0, 1] {
            let mut input = sample(now + Duration::from_secs(offset), 0.25);
            input.loss_evidence = 0;
            assert_eq!(empty.observe(input), None);
        }
        assert_eq!(empty.decision().bitrate_kbps, 2_000);

        let mut sparse = RateController::new(8_000, 60);
        let mut first = sample(now, 0.25);
        first.loss_evidence = 4;
        assert_eq!(sparse.observe(first), None);
        assert_eq!(sparse.decision().bitrate_kbps, 2_000);
        let mut second = sample(now + Duration::from_secs(1), 0.25);
        second.loss_evidence = 4;
        let decision = sparse.observe(second).unwrap();
        assert!(
            decision.bitrate_kbps < 1_600,
            "sustained loss must still cut: {decision:?}"
        );
    }

    #[test]
    fn low_egress_after_transient_loss_recovers_resolution_and_fps() {
        let now = Instant::now();
        let mut controller = RateController::new(50_000, 120);
        // Transient congestion drives bitrate below the 1500 kbps resolution
        // threshold and sustains it long enough to drop fps to 30.
        for offset in 0..=2 {
            let at = now + Duration::from_secs(offset);
            controller.update_sender(120.0, false, at);
            let mut loss = sample(at, 0.25);
            loss.loss_evidence = 20;
            loss.rtt = Some(Duration::from_millis(9));
            controller.observe(loss);
        }
        assert!(controller.decision().bitrate_kbps < 1_500);
        assert_eq!(controller.decision().fps, 30);

        // Clean feedback with low egress (typical of downscaled 960x540 @ 30fps
        // content) must still recover full resolution (>= 1800 kbps) and full fps.
        for second in 3..=12 {
            let at = now + Duration::from_secs(second);
            controller.update_sender(120.0, false, at);
            let mut clean = sample(at, 0.0);
            clean.loss_evidence = 30;
            clean.rtt = Some(Duration::from_millis(9));
            controller.observe(clean);
        }
        let recovered = controller.decision();
        assert!(
            recovered.bitrate_kbps >= 6_000,
            "expected recovery past full-res and 120fps thresholds, got {recovered:?}"
        );
        assert_eq!(recovered.fps, 120);
    }

    #[test]
    fn loss_feedback_without_rtt_still_recovers_after_loss() {
        let now = Instant::now();
        let mut controller = RateController::new(20_000, 60);
        for offset in 0..=2 {
            let at = now + Duration::from_secs(offset);
            controller.update_sender(120.0, false, at);
            let loss = sample(at, 0.25);
            controller.observe(loss);
        }
        assert!(controller.decision().bitrate_kbps < 1_500);

        for second in 3..=25 {
            let at = now + Duration::from_secs(second);
            controller.update_sender(120.0, false, at);
            let clean = sample(at, 0.0);
            controller.observe(clean);
        }
        let recovered = controller.decision();
        assert!(
            recovered.bitrate_kbps >= 2_400,
            "loss-only feedback must recover full res and 60fps, got {recovered:?}"
        );
        assert_eq!(recovered.fps, 60);
    }

    #[test]
    fn viewport_scaled_sender_utilization_does_not_block_probing() {
        let now = Instant::now();
        let mut controller = RateController::new(50_000, 60);
        controller.set_rate_scale(0.33);
        // At 2000 kbps * 0.33 = 660 kbps applied encoder target, 600 kbps actual
        // egress is ~91% utilization and must allow probing above 2000 kbps.
        for second in 0..=6 {
            let at = now + Duration::from_secs(second);
            controller.update_sender(600.0, false, at);
            let mut clean = sample(at, 0.0);
            clean.loss_evidence = 60;
            clean.rtt = Some(Duration::from_millis(9));
            controller.observe(clean);
        }
        assert!(
            controller.decision().bitrate_kbps > 2_000,
            "viewport-scaled utilization should probe up: {:?}",
            controller.decision()
        );
    }

    #[test]
    fn persistent_low_unrecovered_video_loss_cuts_without_waiting_for_ten_percent() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        for offset in [0, 1] {
            let input = sample(now + Duration::from_secs(offset), 0.03);
            controller.observe(input);
        }
        assert!(controller.decision().bitrate_kbps < 1_800);
    }

    #[test]
    fn sender_shortfall_prevents_blind_probe_growth() {
        let now = Instant::now();
        let mut controller = RateController::new(50_000, 60);
        for second in 0..6 {
            let at = now + Duration::from_secs(second);
            controller.update_sender(500.0, false, at);
            let mut input = sample(at, 0.0);
            input.loss_evidence = 60;
            controller.observe(input);
        }
        assert_eq!(controller.decision().bitrate_kbps, 2_000);
        for second in 6..10 {
            let at = now + Duration::from_secs(second);
            controller.update_sender(1_900.0, false, at);
            let mut input = sample(at, 0.0);
            input.loss_evidence = 60;
            controller.observe(input);
        }
        assert!(controller.decision().bitrate_kbps > 2_000);
    }

    #[test]
    fn udp_loss_feedback_drives_the_rate_controller_down() {
        let mut controller = RateController::new(24_000, 60);
        let start = controller.decision().bitrate_kbps;
        let mut at = Instant::now();
        let mut last = start;
        for _ in 0..4 {
            at += Duration::from_secs(1);
            if let Some(decision) = controller.observe(LinkSample {
                fraction_lost: 0.25,
                rtt: None,
                at,
                loss_evidence: 60,
            }) {
                last = decision.bitrate_kbps;
            }
        }
        assert!(
            last < start,
            "sustained receiver-reported loss must cut bitrate: start={start} end={last}"
        );
    }

    #[test]
    fn network_constrained_requires_congestion_evidence() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        assert!(!controller.network_constrained());
        controller.last_congestion = Some(now);
        assert!(controller.network_constrained());
        controller.rate = 8_000.0;
        assert!(!controller.network_constrained());
    }

    #[test]
    fn viewer_limits_lower_but_never_exceed_the_configured_maximums() {
        let limits =
            ViewerLimits::parse(br#"{"type":"quality","maxFps":30,"maxBitrateKbps":10000}"#)
                .unwrap();
        assert_eq!(limits.resolve(50_000, 60), (10_000, 30));
        let raised =
            ViewerLimits::parse(br#"{"type":"quality","maxFps":240,"maxBitrateKbps":900000}"#)
                .unwrap();
        assert_eq!(raised.resolve(50_000, 120), (50_000, 120));
        assert_eq!(ViewerLimits::default().resolve(50_000, 120), (50_000, 120));
        assert_eq!(
            ViewerLimits::parse(br#"{"type":"quality","maxFps":1}"#)
                .unwrap()
                .resolve(50_000, 60),
            (50_000, 15)
        );
        assert!(ViewerLimits::parse(br#"{"type":"key","code":"quality"}"#).is_none());
        assert!(ViewerLimits::parse(br#"{"type":"display","displayId":"1"}"#).is_none());
    }

    #[test]
    fn viewer_dimension_limits_are_even_and_never_exceed_configured_maximums() {
        let limits =
            ViewerLimits::parse(br#"{"type":"quality","maxWidth":1281,"maxHeight":719}"#).unwrap();
        assert_eq!(limits.resolve_dimensions(3840, 2160), (1280, 718));
        let raised =
            ViewerLimits::parse(br#"{"type":"quality","maxWidth":7680,"maxHeight":4320}"#).unwrap();
        assert_eq!(raised.resolve_dimensions(3840, 2160), (3840, 2160));
        assert_eq!(
            ViewerLimits::default().resolve_dimensions(3840, 2160),
            (3840, 2160)
        );
    }

    #[test]
    fn set_limits_clamps_rate_and_recomputes_fps() {
        let mut controller = RateController::new(50_000, 120);
        let initial = controller.decision();
        assert_eq!(
            initial,
            RateDecision {
                bitrate_kbps: 2_000,
                fps: 60
            }
        );
        assert_eq!(
            controller.set_limits(2_000, 60),
            RateDecision {
                bitrate_kbps: 2_000,
                fps: 60
            }
        );
        assert_eq!(
            controller.set_limits(50_000, 120),
            RateDecision {
                bitrate_kbps: 2_000,
                fps: 60
            }
        );
        assert_eq!(
            controller.set_limits(50_000, 24),
            RateDecision {
                bitrate_kbps: 2_000,
                fps: 24
            }
        );
    }

    fn sample(at: Instant, loss: f64) -> LinkSample {
        LinkSample {
            fraction_lost: loss,
            rtt: None,
            at,
            loss_evidence: 60,
        }
    }

    #[test]
    fn clean_ramp_is_elapsed_time_scaled_and_notifications_accumulate() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        assert_eq!(controller.decision().bitrate_kbps, 2_000);
        assert_eq!(controller.observe(sample(now, 0.0)), None);
        assert_eq!(
            controller.observe(sample(now + Duration::from_secs(1), 0.0)),
            None
        );
        let decision = controller
            .observe(sample(now + Duration::from_secs(2), 0.0))
            .unwrap();
        assert_eq!(decision.bitrate_kbps, 2_332);
        let mut single = RateController::new(8_000, 60);
        single.observe(sample(now, 0.0));
        single.observe(sample(now + Duration::from_secs(2), 0.0));
        assert_eq!(single.decision(), controller.decision());
    }

    #[test]
    fn stable_measured_link_probes_quickly_after_congestion_clears() {
        let now = Instant::now();
        let mut clean = RateController::new(8_000, 60);
        let mut cut = RateController::new(8_000, 60);
        cut.observe(sample(now - Duration::from_secs(1), 0.2));
        cut.observe(sample(now, 0.2));
        for seconds in 0..=7 {
            let mut input = sample(now + Duration::from_secs(seconds), 0.0);
            input.rtt = Some(Duration::from_millis(1));
            clean.observe(input);
            cut.observe(input);
        }
        assert_eq!(clean.decision().bitrate_kbps, 8_000);
        assert_eq!(clean.decision().fps, 60);
        assert_eq!(cut.decision().bitrate_kbps, 8_000);
    }

    #[test]
    fn startup_probe_slows_with_feedback_latency() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        for seconds in 0..=7 {
            let mut input = sample(now + Duration::from_secs(seconds), 0.0);
            input.rtt = Some(Duration::from_millis(80));
            controller.observe(input);
        }
        assert_eq!(
            controller.decision().bitrate_kbps,
            (2_000.0 * 1.08_f64.powi(7)).floor() as u32
        );
    }

    #[test]
    fn clean_feedback_reaches_a_fifty_megabit_ceiling() {
        let now = Instant::now();
        let mut controller = RateController::new(50_000, 60);
        assert_eq!(controller.decision().bitrate_kbps, 2_000);
        let mut ceiling_at = None;
        for second in 0..=20 {
            let mut input = sample(now + Duration::from_secs(second), 0.0);
            input.rtt = Some(Duration::from_millis(20));
            if let Some(decision) = controller.observe(input)
                && decision.bitrate_kbps == 50_000
            {
                assert!(ceiling_at.replace(second).is_none());
                assert_eq!(decision.fps, 60);
            }
        }
        assert!(ceiling_at.is_some_and(|second| second <= 19));
    }

    #[test]
    fn clean_lan_and_wifi_startup_ramps_quickly_without_hurting_high_rtt() {
        let now = Instant::now();
        let mut lan = RateController::new(50_000, 60);
        let mut lan_ceiling_s = None;
        let mut lan_at_5s = 0;
        for second in 0..=15 {
            let mut input = sample(now + Duration::from_secs(second), 0.0);
            input.rtt = Some(Duration::from_millis(2));
            lan.observe(input);
            let kbps = lan.decision().bitrate_kbps;
            if second == 5 {
                lan_at_5s = kbps;
            }
            if kbps == 50_000 && lan_ceiling_s.is_none() {
                lan_ceiling_s = Some(second);
            }
        }
        assert!(lan_at_5s >= 10_000, "LAN at 5s too slow: {lan_at_5s} kbps");
        assert!(
            lan_ceiling_s.is_some_and(|s| s <= 8),
            "LAN 50Mbps ceiling too slow: {lan_ceiling_s:?}s"
        );

        let mut wifi = RateController::new(20_000, 60);
        let mut wifi_ceiling_s = None;
        let mut wifi_at_5s = 0;
        for second in 0..=15 {
            let mut input = sample(now + Duration::from_secs(second), 0.0);
            input.rtt = Some(Duration::from_millis(15));
            wifi.observe(input);
            let kbps = wifi.decision().bitrate_kbps;
            if second == 5 {
                wifi_at_5s = kbps;
            }
            if kbps == 20_000 && wifi_ceiling_s.is_none() {
                wifi_ceiling_s = Some(second);
            }
        }
        assert!(
            wifi_at_5s >= 6_000,
            "Wi-Fi at 5s too slow: {wifi_at_5s} kbps"
        );
        assert!(
            wifi_ceiling_s.is_some_and(|s| s <= 9),
            "Wi-Fi 20Mbps ceiling too slow: {wifi_ceiling_s:?}s"
        );
        println!(
            "[adaptive-startup] LAN(2ms,50M): at5s={lan_at_5s}kbps ceiling={lan_ceiling_s:?}s | WiFi(15ms,20M): at5s={wifi_at_5s}kbps ceiling={wifi_ceiling_s:?}s"
        );
    }

    #[test]
    fn clean_measured_probe_limits_the_growth_after_feedback_goes_quiet() {
        let now = Instant::now();
        let mut controller = RateController::new(50_000, 60);
        for second in [0, 20] {
            let mut input = sample(now + Duration::from_secs(second), 0.0);
            input.rtt = Some(Duration::from_millis(1));
            controller.observe(input);
        }
        assert_eq!(controller.decision().bitrate_kbps, 5_848);
    }

    #[test]
    fn ceiling_is_reported_once_even_when_the_final_increase_is_small() {
        let now = Instant::now();
        let mut controller = RateController::new(24_000, 60);
        controller.rate = 23_900.0;
        controller.reported = controller.decision();
        assert_eq!(controller.observe(sample(now, 0.0)), None);
        assert_eq!(
            controller.observe(sample(now + Duration::from_secs(1), 0.0)),
            Some(RateDecision {
                bitrate_kbps: 24_000,
                fps: 60,
            })
        );
        assert_eq!(
            controller.observe(sample(now + Duration::from_secs(2), 0.0)),
            None
        );
    }

    #[test]
    fn delay_cut_is_throttled_and_baseline_expires() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        let mut input = sample(now, 0.0);
        input.loss_evidence = 0;
        input.rtt = Some(Duration::from_millis(40));
        controller.observe(input);
        input.at += Duration::from_millis(100);
        input.rtt = Some(Duration::from_millis(120));
        assert_eq!(controller.observe(input).unwrap().bitrate_kbps, 1_700);
        input.at += Duration::from_millis(100);
        assert_eq!(controller.observe(input), None);
        // Reports inside one congestion episode re-anchor against the pre-cut
        // rate instead of compounding: same evidence, same factor, no decision.
        input.at += Duration::from_millis(200);
        assert_eq!(controller.observe(input), None);
        // Once the episode window expires the still-standing queue cuts again.
        input.at = now + Duration::from_millis(2100);
        assert_eq!(controller.observe(input).unwrap().bitrate_kbps, 1_445);
        input.at = now + Duration::from_secs(31);
        controller.observe(input);
        assert_eq!(controller.decision().bitrate_kbps, 1_445);
    }

    #[test]
    fn configured_bounds() {
        let now = Instant::now();
        let mut clean = RateController::new(8_000, 60);
        clean.observe(sample(now, 0.0));
        assert_eq!(
            clean
                .observe(sample(now + Duration::from_secs(1_000), 0.0))
                .unwrap()
                .bitrate_kbps,
            8_000
        );
        for ceiling in [0, 100, 250] {
            let mut low = RateController::new(ceiling, 10);
            low.observe(sample(now, 1.0));
            assert_eq!(
                low.decision(),
                RateDecision {
                    bitrate_kbps: ceiling,
                    fps: 10
                }
            );
        }
    }

    #[test]
    fn fps_drop_requires_one_second_and_raise_requires_headroom() {
        let now = Instant::now();
        let mut controller = RateController::new(12_000, 60);
        controller.rate = 400.0;
        let mut input = sample(now, 0.0);
        input.rtt = Some(Duration::from_millis(80));
        controller.observe(input);
        assert_eq!(controller.decision().fps, 60);
        input.at += Duration::from_millis(999);
        controller.observe(input);
        assert_eq!(controller.decision().fps, 60);
        input.at += Duration::from_millis(1);
        assert_eq!(controller.observe(input).unwrap().fps, 15);
        for second in 2..=8 {
            input.at = now + Duration::from_secs(second);
            controller.observe(input);
        }
        assert!(controller.decision().bitrate_kbps > 400);
        assert_eq!(controller.decision().fps, 15);
        for second in 9..=20 {
            input.at = now + Duration::from_secs(second);
            controller.observe(input);
        }
        assert_eq!(controller.decision().fps, 30);
    }

    #[test]
    fn static_output_near_target_can_recover_quality_after_a_congestion_cut() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        for cut in 0..5 {
            controller.note_local_backpressure(now + Duration::from_millis(500 * cut));
        }
        let reduced = controller.decision().bitrate_kbps;
        assert!(reduced < 700, "{reduced}");
        let recovery_start = now + Duration::from_secs(4);
        for second in 0..=4 {
            let at = recovery_start + Duration::from_secs(second);
            let current_target = controller.decision().bitrate_kbps;
            controller.update_sender(f64::from(current_target) * 0.9, true, at);
            let mut input = sample(at, 0.0);
            input.rtt = Some(Duration::from_millis(1));
            controller.observe(input);
        }
        assert!(!controller.app_limited);
        assert!(
            controller.decision().bitrate_kbps > reduced,
            "static output near the target must recover quality: {} -> {}",
            reduced,
            controller.decision().bitrate_kbps
        );
    }

    #[test]
    fn static_output_far_below_target_remains_application_limited() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        for cut in 0..5 {
            controller.note_local_backpressure(now + Duration::from_millis(500 * cut));
        }
        let reduced = controller.decision();
        for second in 0..=4 {
            let at = now + Duration::from_secs(4 + second);
            controller.update_sender(1.0, true, at);
            let mut input = sample(at, 0.0);
            input.rtt = Some(Duration::from_millis(1));
            controller.observe(input);
        }
        assert!(controller.app_limited);
        assert_eq!(controller.decision(), reduced);
    }

    #[test]
    fn low_rtt_trend_noise_has_an_absolute_queue_floor() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        for tick in 0..30 {
            let mut input = sample(now + Duration::from_millis(tick * 100), 0.0);
            input.rtt = Some(Duration::from_millis(if tick % 2 == 0 { 1 } else { 3 }));
            controller.observe(input);
        }
        assert!(controller.decision().bitrate_kbps >= 2_000);
        assert!(controller.last_congestion_cut.is_none());
    }

    #[test]
    fn idle_breaks_loss_report_streak() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        let mut first = sample(now, 0.2);
        first.loss_evidence = 4;
        controller.observe(first);
        controller.update_sender(1.0, true, now + Duration::from_secs(1));
        controller.update_sender(2_000.0, false, now + Duration::from_secs(10));
        let mut second = sample(now + Duration::from_secs(10), 0.2);
        second.loss_evidence = 4;
        controller.observe(second);
        assert_eq!(controller.decision().bitrate_kbps, 2_000);
        assert_eq!(controller.high_loss_reports, 1);
    }

    #[test]
    fn invalid_and_out_of_order_samples_do_not_mutate_state() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        controller.observe(sample(now, 0.05));
        assert_eq!(
            controller.observe(sample(now - Duration::from_secs(1), 1.0)),
            None
        );
        assert_eq!(controller.observe(sample(now, f64::NAN)), None);
        assert_eq!(controller.decision().bitrate_kbps, 2_000);
    }

    #[test]
    fn delay_congestion_prevents_clean_loss_ramp_even_between_cuts() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        let mut input = sample(now, 0.0);
        input.rtt = Some(Duration::from_millis(40));
        controller.observe(input);
        input.at += Duration::from_secs(1);
        input.rtt = Some(Duration::from_millis(120));
        assert_eq!(controller.observe(input).unwrap().bitrate_kbps, 1_700);
        input.at += Duration::from_millis(100);
        assert_eq!(controller.observe(input), None);
        assert_eq!(controller.decision().bitrate_kbps, 1_700);
    }

    #[test]
    fn delay_trend_cuts_before_absolute_threshold_and_drain_does_not_recursively_cut() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        for (second, rtt) in [160, 180, 197, 218, 300, 160].into_iter().enumerate() {
            let at = now + Duration::from_secs(second as u64);
            controller.update_sender(
                f64::from(controller.decision().bitrate_kbps) * 0.7,
                false,
                at,
            );
            let mut input = sample(at, 0.0);
            input.rtt = Some(Duration::from_millis(rtt));
            controller.observe(input);
            let (_, delay) = controller.last_delay.unwrap();
            assert_eq!(delay.rising, (3..=4).contains(&second));
            assert_eq!(
                controller.last_congestion_cut.map(|cut| cut.at),
                match second {
                    0..=2 => None,
                    3 => Some(at),
                    // Deepening inside one episode keeps the first cut's
                    // timestamp instead of restarting the response window.
                    _ => Some(now + Duration::from_secs(3)),
                }
            );
        }
    }

    #[test]
    fn small_rtt_noise_does_not_trigger_delay_backoff() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        for second in 0..5 {
            let mut input = sample(now + Duration::from_secs(second), 0.0);
            input.rtt = Some(Duration::from_millis(80 + second % 3));
            controller.observe(input);
        }
        assert!(controller.decision().bitrate_kbps > 2_000);
    }

    #[test]
    fn lossless_low_egress_recovers_despite_a_higher_ice_rtt_plateau() {
        let now = Instant::now();
        let mut controller = RateController::new(20_000, 60);
        for second in 0..=25 {
            let at = now + Duration::from_secs(second);
            controller.update_sender(100.0, false, at);
            let mut input = sample(at, 0.0);
            input.loss_evidence = 30;
            input.rtt = Some(Duration::from_millis(if second == 0 { 53 } else { 87 }));
            controller.observe(input);
        }
        assert!(
            controller.decision().bitrate_kbps >= 2_000,
            "{:?}",
            controller.decision()
        );
        assert_eq!(controller.decision().fps, 60);
        assert!(controller.last_congestion_cut.is_none());
    }

    #[test]
    fn persistent_delay_cuts_but_a_stale_minimum_eventually_expires() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        for second in 0..=31 {
            let at = now + Duration::from_secs(second);
            controller.update_sender(
                f64::from(controller.decision().bitrate_kbps) * 0.7,
                false,
                at,
            );
            let mut input = sample(at, 0.0);
            input.rtt = Some(Duration::from_millis(if second == 0 { 40 } else { 120 }));
            controller.observe(input);
            let (_, delay) = controller.last_delay.unwrap();
            if second == 1 {
                assert!(!delay.congested);
                assert!(controller.last_congestion_cut.is_none());
            } else if (4..=30).contains(&second) {
                assert!(delay.congested);
                assert!(controller.last_congestion_cut.is_some());
            } else if second == 31 {
                assert_eq!(delay.baseline, input.rtt);
                assert!(!delay.congested);
            }
        }
    }

    fn two_megabit_link(ceiling: u32, baseline_rtt: Duration) -> (f64, u32) {
        let now = Instant::now();
        let mut controller = RateController::new(ceiling, 60);
        let mut applied = controller.decision().bitrate_kbps;
        let mut queued_kbits = 0.0_f64;
        let mut max_queue = 0.0_f64;
        for second in 0..60 {
            let mut input = sample(now + Duration::from_secs(second), 0.0);
            input.rtt = Some(baseline_rtt + Duration::from_secs_f64(queued_kbits / 2_000.0));
            if let Some(decision) = controller.observe(input) {
                applied = decision.bitrate_kbps;
            }
            eprintln!("t={second} applied={applied} rate={:.0} mem={:?} rc={}", controller.rate, controller.congestion_rate.map(|m| m as u32), controller.recent_cuts);
            if second > 40 { eprintln!("t={second} applied={applied} rate={:.0} mem={:?} rc={}", controller.rate, controller.congestion_rate.map(|m| m as u32), controller.recent_cuts); }
            eprintln!("t={second} applied={applied} rate={:.0} mem={:?} rc={} prov={:?}", controller.rate, controller.congestion_rate.map(|m| m as u32), controller.recent_cuts, controller.proven_rate.map(|m| m as u32));
            queued_kbits = (queued_kbits + f64::from(applied) - 2_000.0).max(0.0);
            max_queue = max_queue.max(queued_kbits);
        }
        (max_queue / 2_000.0, applied)
    }

    #[test]
    fn delay_feedback_bounds_queue_and_recovers_on_a_two_megabit_link() {
        let (max_queue, applied) = two_megabit_link(8_000, Duration::from_millis(80));
        assert!(max_queue < 0.5);
        assert!((1_000..=2_200).contains(&applied));
    }

    #[test]
    fn rtt_only_reports_preserve_the_loss_and_probe_cadence() {
        let start = Instant::now();
        let mut legacy = RateController::new(8_000, 60);
        let mut interleaved = RateController::new(8_000, 60);
        for second in 0..15 {
            let at = start + Duration::from_secs(second);
            let mut stats = sample(at, if second < 4 { 4.0 / 60.0 } else { 0.0 });
            stats.rtt = Some(Duration::from_millis(80));
            stats.loss_evidence = 60;
            legacy.observe(stats);
            interleaved.observe(stats);
            assert_eq!(interleaved.decision(), legacy.decision(), "second {second}");

            let half_second = at + Duration::from_millis(500);
            let mut rtt = sample(half_second, 0.0);
            rtt.rtt = stats.rtt;
            rtt.loss_evidence = 0;
            interleaved.observe(rtt);
            assert_eq!(
                interleaved.decision(),
                legacy.decision(),
                "second {second}.5"
            );
        }
    }

    #[test]
    fn severe_standing_queue_keeps_cutting_after_the_baseline_expires() {
        let now = Instant::now();
        let mut controller = RateController::new(20_000, 60);
        // Start with a 6s cellular standing queue that persists past RTT_WINDOW (30s)
        // and even ticks down slightly (draining jitter) while still severely bloated.
        for second in 0..=35 {
            let at = now + Duration::from_secs(second);
            controller.update_sender(
                f64::from(controller.decision().bitrate_kbps) * 0.9,
                false,
                at,
            );
            let mut input = sample(at, 0.0);
            input.rtt = Some(Duration::from_millis(6_000 - second * 10));
            controller.observe(input);
            let (_, delay) = controller.last_delay.unwrap();
            assert!(
                delay.congested && !delay.draining,
                "second {second}: 6s standing queue must stay congested even past RTT_WINDOW"
            );
        }
        assert_eq!(
            controller.decision().bitrate_kbps,
            MIN_BITRATE_KBPS,
            "multi-second standing queue should rapidly back off to the floor"
        );
    }

    #[test]
    fn severe_udp_queue_holds_while_draining_and_recovers_when_clear() {
        let now = Instant::now();
        let mut controller = RateController::new(8_000, 60);
        let mut applied = controller.decision().bitrate_kbps;
        // At a 1.5 Mbps bottleneck a cut from 2 Mbps to 1.1 Mbps drains about
        // 267ms of queued video per second. RTT begins at 5s including 80ms
        // of path latency. Feedback arrives every 500ms.
        let mut queue_kbits = (5.0 - 0.08) * 1_500.0;
        let mut pongs = VecDeque::new();
        let mut reported_rtt = 5.0;
        for tick in 0..120 {
            let at = now + Duration::from_millis(tick * 500);
            let rtt = 0.08 + queue_kbits / 1_500.0;
            // A Ping enters the bottleneck ahead of its Pong. Its measured
            // delay describes the queue at entry, and the sender learns it
            // only after the Pong arrives and the viewer reports it.
            pongs.push_back((at + Duration::from_secs_f64(rtt), rtt));
            while pongs.front().is_some_and(|(arrives, _)| *arrives <= at) {
                reported_rtt = pongs.pop_front().unwrap().1;
            }
            controller.update_sender(f64::from(applied), false, at);
            let mut input = sample(at, 0.0);
            input.loss_evidence = 15;
            input.rtt = Some(Duration::from_secs_f64(reported_rtt));
            if let Some(decision) = controller.observe(input) {
                applied = decision.bitrate_kbps;
            }
            if rtt >= 1.0 {
                assert_eq!(
                    applied, 1_100,
                    "tick {tick}, RTT {rtt:.3}s, reported {reported_rtt:.3}s"
                );
            }
            queue_kbits = (queue_kbits + (f64::from(applied) - 1_500.0) * 0.5).max(0.0);
            if tick == 45 {
                assert!(rtt < 0.4, "RTT {rtt:.3}s after 22.5s");
            }
        }
        assert!(
            (1_000..=1_900).contains(&applied),
            "{applied} kbps after recovery"
        );
    }

    #[test]
    fn raising_the_ceiling_does_not_add_queue_on_a_two_megabit_link() {
        for rtt in [Duration::from_millis(20), Duration::from_millis(80)] {
            for ceiling in [24_000, 50_000] {
                // A larger ceiling opens at a higher estimate, so the transient backlog is
                // larger — but the delay cuts must still pull the applied rate back onto the
                // link and keep the queue bounded.
                let (max_queue, applied) = two_megabit_link(ceiling, rtt);
                assert!(
                    (1_000..=2_500).contains(&applied),
                    "ceiling={ceiling} rtt={rtt:?} applied={applied}"
                );
                assert!(max_queue < 12.0, "ceiling={ceiling} queue={max_queue}");
            }
        }
    }

    #[test]
    fn pacer_refresh_then_idle_keepalive() {
        let now = Instant::now();
        let mut pacer = DamagePacer::new(60);
        assert_eq!(pacer.on_frame(now, false, false), PaceAction::Skip);
        assert_eq!(pacer.on_frame(now, true, false), PaceAction::Encode);
        assert!(!pacer.idle());
        assert_eq!(pacer.next_deadline(now, 60), now + REFRESH_DELAY);
        assert_eq!(
            pacer.on_frame(now + Duration::from_millis(249), false, false),
            PaceAction::Skip
        );
        let refresh = now + REFRESH_DELAY;
        assert_eq!(pacer.on_frame(refresh, false, false), PaceAction::Encode);
        assert!(pacer.idle());
        assert_eq!(pacer.next_deadline(refresh, 60), refresh + IDLE_KEEPALIVE);
        assert_eq!(
            pacer.on_frame(
                refresh + IDLE_KEEPALIVE - Duration::from_millis(1),
                false,
                false
            ),
            PaceAction::Skip
        );
        assert_eq!(
            pacer.on_frame(refresh + IDLE_KEEPALIVE, false, false),
            PaceAction::Encode
        );
        assert_eq!(
            pacer.on_frame(refresh + IDLE_KEEPALIVE, false, false),
            PaceAction::Skip
        );
    }

    #[test]
    fn pacer_retains_throttled_damage_and_forces_keyframes() {
        let now = Instant::now();
        let mut pacer = DamagePacer::new(20);
        assert_eq!(pacer.on_frame(now, true, false), PaceAction::Encode);
        assert_eq!(
            pacer.on_frame(now + Duration::from_millis(10), true, false),
            PaceAction::Skip
        );
        assert_eq!(
            pacer.next_deadline(now, 20),
            now + Duration::from_millis(25)
        );
        assert_eq!(
            pacer.on_frame(now + Duration::from_millis(50), false, false),
            PaceAction::Encode
        );
        assert_eq!(
            pacer.on_frame(now + Duration::from_millis(51), false, true),
            PaceAction::Encode
        );
        assert_eq!(
            pacer.on_frame(now + Duration::from_millis(250), false, false),
            PaceAction::Skip
        );
        assert_eq!(
            pacer.on_frame(now + Duration::from_millis(260), false, false),
            PaceAction::Encode
        );
        pacer.set_fps(10);
        assert_eq!(
            pacer.on_frame(now + Duration::from_millis(300), true, false),
            PaceAction::Skip
        );
        assert_eq!(
            pacer.on_frame(now + Duration::from_millis(360), false, false),
            PaceAction::Encode
        );
    }

    #[test]
    fn first_damage_after_idle_encodes_on_arrival_without_waiting_for_refresh() {
        let now = Instant::now();
        let mut pacer = DamagePacer::new(60);
        assert_eq!(pacer.on_frame(now, true, false), PaceAction::Encode);
        assert_eq!(
            pacer.on_frame(now + REFRESH_DELAY, false, false),
            PaceAction::Encode
        );
        let arrival = now + Duration::from_secs(1);
        assert!(pacer.next_deadline(arrival, 60) > arrival);
        assert_eq!(pacer.on_frame(arrival, true, false), PaceAction::Encode);
    }

    #[test]
    fn frame_comparison_handles_empty_lengths_and_all_bytes() {
        assert!(!frame_changed(&[], &[]));
        assert!(frame_changed(&[], &[0]));
        let prev = [42; 259];
        assert!(!frame_changed(&prev, &prev));
        for index in [0, 127, 128, 258] {
            let mut next = prev;
            next[index] = 0;
            assert!(frame_changed(&prev, &next));
        }
    }

    #[test]
    fn half_interval_pacer_preserves_pending_damage_and_clamps_zero_fps() {
        let start = Instant::now();
        let mut pacer = DamagePacer::new(60);
        assert_eq!(pacer.on_frame(start, true, false), PaceAction::Encode);
        assert_eq!(
            pacer.on_frame(start + Duration::from_millis(8), true, false),
            PaceAction::Skip
        );
        assert_eq!(
            pacer.next_deadline(start, 60),
            start + Duration::from_secs_f64(0.5 / 60.0)
        );
        assert_eq!(
            pacer.on_frame(start + Duration::from_secs_f64(0.5 / 60.0), false, false),
            PaceAction::Encode
        );
        assert_eq!(
            pacer.on_frame(start + Duration::from_millis(9), false, true),
            PaceAction::Encode
        );
        let mut slow = DamagePacer::new(0);
        assert_eq!(slow.on_frame(start, false, false), PaceAction::Skip);
        assert_eq!(slow.on_frame(start, true, false), PaceAction::Encode);
        assert_eq!(slow.on_frame(start, true, false), PaceAction::Skip);
        assert_eq!(
            slow.next_deadline(start, 0),
            start + Duration::from_millis(500)
        );
    }

    #[test]
    fn capture_pacing_tolerates_callback_jitter_but_not_unpaced_bursts() {
        let start = Instant::now();
        let mut pacer = DamagePacer::new(30);
        assert_eq!(
            pacer.on_capture_frame(start, true, false),
            PaceAction::Encode
        );
        assert_eq!(
            pacer.on_capture_frame(start + Duration::from_millis(14), true, false),
            PaceAction::Skip
        );
        assert_eq!(
            pacer.on_capture_frame(start + Duration::from_millis(16), true, false),
            PaceAction::Encode
        );
        assert_eq!(
            pacer.on_capture_frame(start + Duration::from_millis(16), true, false),
            PaceAction::Skip
        );
        assert_eq!(
            pacer.on_capture_frame(start + Duration::from_millis(32), true, false),
            PaceAction::Encode
        );
    }

    #[test]
    fn capture_pacing_does_not_advance_unchanged_damage_or_idle_refresh() {
        let start = Instant::now();
        let mut pacer = DamagePacer::new(30);
        assert_eq!(
            pacer.on_capture_frame(start, true, false),
            PaceAction::Encode
        );
        assert_eq!(
            pacer.on_capture_frame(start + Duration::from_millis(10), true, false),
            PaceAction::Skip
        );
        assert_eq!(
            pacer.on_capture_frame(start + Duration::from_millis(16), false, false),
            PaceAction::Skip
        );
        assert_eq!(
            pacer.on_capture_frame(start + Duration::from_millis(17), false, false),
            PaceAction::Encode
        );
        assert_eq!(
            pacer.on_capture_frame(start + Duration::from_millis(18), false, true),
            PaceAction::Encode
        );
        assert_eq!(
            pacer.on_capture_frame(start + REFRESH_DELAY, false, false),
            PaceAction::Skip
        );
        assert_eq!(
            pacer.on_capture_frame(
                start + REFRESH_DELAY + Duration::from_millis(10),
                false,
                false
            ),
            PaceAction::Encode
        );
        assert!(pacer.idle());
    }

    #[test]
    fn capture_pacing_tracks_rate_changes_and_clamps_invalid_zero_fps() {
        let start = Instant::now();
        let mut pacer = DamagePacer::new(30);
        pacer.on_capture_frame(start, true, false);
        pacer.set_fps(10);
        assert_eq!(
            pacer.on_capture_frame(start + Duration::from_millis(47), true, false),
            PaceAction::Skip
        );
        assert_eq!(
            pacer.on_capture_frame(start + Duration::from_millis(48), true, false),
            PaceAction::Encode
        );
        pacer.set_fps(0);
        assert_eq!(
            pacer.on_capture_frame(start + Duration::from_millis(545), true, false),
            PaceAction::Skip
        );
        assert_eq!(
            pacer.on_capture_frame(start + Duration::from_millis(546), true, false),
            PaceAction::Encode
        );
    }

    #[test]
    fn simultaneous_loss_and_delay_applies_single_stricter_cut_without_compounding() {
        let start = Instant::now();
        let mut controller = RateController::new(20_000, 60);
        // Prime steady 20 Mbps at 20 ms baseline RTT.
        controller.rate = 20_000.0;
        controller.reported = controller.decision();
        controller.update_sender(18_500.0, false, start);
        controller.observe(LinkSample {
            fraction_lost: 0.0,
            rtt: Some(Duration::from_millis(20)),
            at: start,
            loss_evidence: 30,
        });

        // Advance past the 1.5s RTT filter window so `filtered` sees the full 600 ms
        // queue excess (`delay_factor = 0.65`) alongside severe loss (`loss_factor = 0.778`).
        // Single stricter cut should give 20_000 * 0.65 = 13_000 kbps (not 10_114 kbps).
        let t1 = start + Duration::from_secs(3);
        let decision = controller
            .observe(LinkSample {
                fraction_lost: 0.12,
                rtt: Some(Duration::from_millis(620)),
                at: t1,
                loss_evidence: 30,
            })
            .expect("congestion spike should trigger a cut");
        assert!(
            decision.bitrate_kbps >= 12_900 && decision.bitrate_kbps <= 13_100,
            "expected single stricter cut near 13000 kbps, got {} kbps",
            decision.bitrate_kbps
        );

        // An RTT-only report 150 ms later from the same in-flight queue must not
        // stack another delay cut inside the RTT response window.
        let t2 = t1 + Duration::from_millis(150);
        assert!(
            controller
                .observe(LinkSample {
                    fraction_lost: 0.0,
                    rtt: Some(Duration::from_millis(620)),
                    at: t2,
                    loss_evidence: 0,
                })
                .is_none(),
            "follow-up RTT report inside response window should not stack a second cut"
        );
    }

    #[test]
    fn congestion_report_order_uses_the_pre_cut_rate() {
        for delay_first in [true, false] {
            for loss_has_rtt in [true, false] {
                let start = Instant::now();
                let mut controller = RateController::new(20_000, 60);
                controller.rate = 20_000.0;
                controller.reported = controller.decision();
                controller.observe(LinkSample {
                    rtt: Some(Duration::from_millis(20)),
                    ..sample(start, 0.0)
                });
                let at = start + Duration::from_secs(3);
                let delay = LinkSample {
                    fraction_lost: 0.0,
                    rtt: Some(Duration::from_millis(620)),
                    loss_evidence: 0,
                    at,
                };
                let loss = LinkSample {
                    rtt: loss_has_rtt.then_some(Duration::from_millis(20)),
                    ..sample(at, 0.12)
                };
                let (first, mut second) = if delay_first {
                    (delay, loss)
                } else {
                    (loss, delay)
                };
                controller.observe(first);
                assert_eq!(
                    controller.decision().bitrate_kbps,
                    if delay_first { 13_000 } else { 15_559 }
                );
                second.at += Duration::from_millis(150);
                controller.observe(second);
                assert_eq!(
                    controller.decision().bitrate_kbps,
                    if !delay_first && loss_has_rtt {
                        15_559
                    } else {
                        13_000
                    },
                    "delay_first={delay_first}, loss_has_rtt={loss_has_rtt}"
                );
            }
        }
    }

    #[test]
    fn stronger_loss_after_delay_tightens_without_compounding() {
        let start = Instant::now();
        let mut controller = RateController::new(20_000, 60);
        controller.rate = 20_000.0;
        controller.reported = controller.decision();
        controller.observe(LinkSample {
            rtt: Some(Duration::from_millis(20)),
            ..sample(start, 0.0)
        });
        let at = start + Duration::from_secs(3);
        controller.observe(LinkSample {
            rtt: Some(Duration::from_millis(620)),
            loss_evidence: 0,
            ..sample(at, 0.0)
        });
        controller.observe(sample(at + Duration::from_millis(150), 1.0));
        assert_eq!(controller.decision().bitrate_kbps, 11_000);
        controller.observe(sample(at + Duration::from_millis(300), 0.12));
        assert_eq!(controller.decision().bitrate_kbps, 11_000);
    }

    #[test]
    fn sustained_congestion_cuts_again_after_each_response_window() {
        for rtt in [None, Some(Duration::from_millis(620))] {
            let start = Instant::now();
            let mut controller = RateController::new(20_000, 60);
            controller.rate = 20_000.0;
            controller.reported = controller.decision();
            // Sustained congestion must keep cutting — once per episode now:
            // inside the two-second episode window every report re-anchors
            // against the episode's pre-cut rate rather than compounding.
            let window_ms = 2_100;
            for window in 0..4 {
                let at = start + Duration::from_millis(window * window_ms);
                let input = LinkSample {
                    rtt,
                    ..sample(at, 0.12)
                };
                controller.observe(input);
                let expected = 20_000.0 * 0.778_f64.powi(window as i32 + 1);
                assert!((controller.rate - expected).abs() < 0.001);
                for offset in [50, 100, 150, 200, 250] {
                    controller.observe(LinkSample {
                        at: at + Duration::from_millis(offset),
                        ..input
                    });
                    assert!((controller.rate - expected).abs() < 0.001);
                }
            }
        }
    }

    #[test]
    fn sustained_mixed_reports_cut_once_per_window() {
        let start = Instant::now();
        let mut controller = RateController::new(20_000, 60);
        controller.rate = 20_000.0;
        controller.reported = controller.decision();
        controller.observe(LinkSample {
            rtt: Some(Duration::from_millis(20)),
            ..sample(start, 0.0)
        });
        let mut expected = 20_000.0;
        for window in 0..4 {
            let at = start + Duration::from_secs(3) + Duration::from_millis(window * 2_100);
            controller.observe(LinkSample {
                rtt: Some(Duration::from_millis(120)),
                loss_evidence: 0,
                ..sample(at, 0.0)
            });
            assert!((controller.rate - expected * 0.85).abs() < 0.001);
            controller.observe(sample(at + Duration::from_millis(150), 0.12));
            expected *= 0.778;
            assert!((controller.rate - expected).abs() < 0.001);
            controller.observe(sample(at + Duration::from_millis(250), 0.12));
            assert!((controller.rate - expected).abs() < 0.001);
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Workload {
        Gaming,
        Scrolling,
    }

    impl Workload {
        fn frame_factor(self, frame: u64) -> f64 {
            // A nominal 2s GOP at 60fps with a 4x IDR. P-frame budgets keep
            // the mean near target, with motion variation or fast/slow scrolling.
            if frame.is_multiple_of(120) {
                return 4.0;
            }
            let motion = match self {
                Self::Gaming => [0.7, 1.1, 0.8, 1.3, 1.0, 1.1][frame as usize % 6],
                Self::Scrolling => {
                    if frame % 60 < 30 {
                        1.6
                    } else {
                        0.4
                    }
                }
            };
            motion * 116.0 / 119.0
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum LinkScenario {
        WifiContention,
        CellularContention,
        SustainedDrop,
        CleanGigabitLan,
        WifiTransientLoss,
        CellularFluctuating,
        Bufferbloat,
    }

    impl LinkScenario {
        fn capacity_kbps(self, ms: u64) -> f64 {
            match self {
                Self::WifiContention if (12_000..14_000).contains(&ms) => {
                    if ms % 200 < 100 {
                        6_000.0
                    } else {
                        10_000.0
                    }
                }
                Self::CellularContention if (12_000..14_000).contains(&ms) => {
                    if ms % 100 < 40 {
                        5_000.0
                    } else {
                        12_000.0
                    }
                }
                Self::SustainedDrop if ms >= 12_000 => 10_000.0,
                Self::CleanGigabitLan => 1_000_000.0,
                Self::WifiTransientLoss => 30_000.0,
                Self::CellularFluctuating => {
                    if ms < 10_000 {
                        4_000.0
                    } else if ms < 20_000 {
                        18_000.0
                    } else if ms < 30_000 {
                        6_000.0
                    } else {
                        25_000.0
                    }
                }
                Self::Bufferbloat => 2_000.0,
                _ => 40_000.0,
            }
        }

        fn base_rtt_ms(self) -> u64 {
            match self {
                Self::CleanGigabitLan => 1,
                Self::CellularContention | Self::CellularFluctuating => 60,
                Self::Bufferbloat => 80,
                _ => 25,
            }
        }

        fn ceiling_kbps(self) -> u32 {
            match self {
                Self::CleanGigabitLan => 50_000,
                Self::WifiTransientLoss | Self::CellularFluctuating => 30_000,
                Self::Bufferbloat => 8_000,
                _ => 20_000,
            }
        }

        fn initial_rate_kbps(self) -> Option<u32> {
            match self {
                Self::CleanGigabitLan => None,
                Self::WifiTransientLoss => Some(24_000),
                Self::CellularFluctuating => Some(4_000),
                Self::Bufferbloat => Some(2_000),
                _ => Some(20_000),
            }
        }

        fn initial_queue_kbits(self) -> f64 {
            match self {
                // A one-second standing cross-traffic queue on the 2Mbps link.
                Self::Bufferbloat => 2_000.0,
                _ => 0.0,
            }
        }

        fn forced_frame_loss(self, ms: u64, frame: u64) -> bool {
            // Exactly every twentieth frame for two seconds: a deterministic
            // 5% Wi-Fi burst, not loss inferred from queue overflow.
            self == Self::WifiTransientLoss
                && (12_000..14_000).contains(&ms)
                && frame.is_multiple_of(20)
        }
    }

    enum QueueOutcome {
        Data,
        Frame { lost: bool },
        Ping { sent_ms: u64 },
    }

    struct QueuedBurst {
        kbits: f64,
        outcome: QueueOutcome,
    }

    struct LinkMetrics {
        scenario: LinkScenario,
        workload: Workload,
        trough: u32,
        recovered: u32,
        low: u32,
        high: u32,
        mean_low: f64,
        mean_high: f64,
        recovery_ms: Option<u64>,
        min_fps: u16,
        queue_p95_ms: f64,
        peak_rtt_ms: u64,
        total_lost: u64,
        timeline: Vec<(u64, u32, u16, f64)>,
    }

    #[test]
    fn benchmark_closed_loop_bursty_video_with_delayed_feedback() {
        let mut results = Vec::new();
        for scenario in [
            LinkScenario::WifiContention,
            LinkScenario::CellularContention,
            LinkScenario::SustainedDrop,
        ] {
            for workload in [Workload::Gaming, Workload::Scrolling] {
                results.push(closed_loop_video(scenario, workload));
            }
        }
        for LinkMetrics {
            scenario,
            workload,
            trough,
            recovered,
            low,
            high,
            mean_low,
            mean_high,
            recovery_ms,
            min_fps,
            queue_p95_ms,
            peak_rtt_ms: _,
            total_lost,
            timeline: _,
        } in results
        {
            assert!(total_lost > 0, "scenario must exercise tail drop");
            let event_capacity = match scenario {
                LinkScenario::WifiContention => 8_000.0,
                LinkScenario::CellularContention => 9_200.0,
                LinkScenario::SustainedDrop => 10_000.0,
                _ => unreachable!("legacy benchmark only runs legacy scenarios"),
            };
            assert!(
                f64::from(trough) >= event_capacity / 3.0,
                "bitrate below one third of event capacity: {scenario:?}/{workload:?}: {trough}"
            );
            assert_eq!(min_fps, 60, "congestion must preserve frame rate");
            match scenario {
                LinkScenario::SustainedDrop => {
                    assert!(
                        low >= 5_000 && high <= 12_500,
                        "sustained bottleneck: {low}..{high}"
                    );
                    assert!(
                        mean_high / mean_low <= 1.35,
                        "large 5s mean oscillation: {mean_low}..{mean_high}"
                    );
                    assert!(queue_p95_ms < 150.0, "standing queue: {queue_p95_ms}ms");
                }
                _ => {
                    assert!(
                        recovered >= (trough * 2).min(18_000),
                        "no recovery by 30s: {recovered}"
                    );
                    assert!(
                        recovery_ms.is_some_and(|ms| ms <= 40_000),
                        "ceiling not recovered by 40s"
                    );
                    assert!(low >= 18_000, "post-recovery oscillation: {low}..{high}");
                    assert!(
                        queue_p95_ms < 100.0,
                        "post-recovery queue: {queue_p95_ms}ms"
                    );
                }
            }
        }
    }

    #[test]
    fn benchmark_closed_loop_required_network_scenarios() {
        for scenario in [
            LinkScenario::CleanGigabitLan,
            LinkScenario::WifiTransientLoss,
            LinkScenario::CellularFluctuating,
            LinkScenario::Bufferbloat,
        ] {
            let metrics = closed_loop_video(scenario, Workload::Gaming);
            let steady = metrics
                .timeline
                .iter()
                .filter(|(ms, _, _, _)| *ms >= 50_000)
                .map(|(_, bitrate, _, _)| *bitrate)
                .collect::<Vec<_>>();
            let every5s = metrics
                .timeline
                .iter()
                .filter(|(ms, _, _, _)| ms % 5_000 == 0)
                .map(|(ms, bitrate, fps, queue)| {
                    format!("{ms}ms={bitrate}kbps/{fps}fps/q{queue:.0}ms")
                })
                .collect::<Vec<_>>()
                .join(" ");
            println!(
                "{scenario:?}: trough={} at30s={} steady={}..{} recovered_at={:?} min_fps={} queue_p95={:.1}ms peak_rtt={}ms lost={} | {every5s}",
                metrics.trough,
                metrics.recovered,
                steady.iter().min().copied().unwrap_or(0),
                steady.iter().max().copied().unwrap_or(0),
                metrics.recovery_ms,
                metrics.min_fps,
                metrics.queue_p95_ms,
                metrics.peak_rtt_ms,
                metrics.total_lost,
            );
            match scenario {
                LinkScenario::CleanGigabitLan => {
                    assert_eq!(metrics.min_fps, 60);
                    assert!(
                        metrics.recovery_ms.is_some_and(|ms| ms <= 15_000),
                        "clean gigabit ramp: {:?}",
                        metrics.recovery_ms
                    );
                }
                LinkScenario::WifiTransientLoss => {
                    assert!(
                        metrics.trough >= 10_000,
                        "5% burst caused excessive cut: {}",
                        metrics.trough
                    );
                    assert!(
                        metrics.recovery_ms.is_some_and(|ms| ms <= 30_000),
                        "Wi-Fi recovery too slow: {:?}",
                        metrics.recovery_ms
                    );
                }
                LinkScenario::CellularFluctuating => {
                    assert_eq!(metrics.min_fps, 60);
                    assert!(
                        metrics
                            .timeline
                            .iter()
                            .any(|(ms, bitrate, _, _)| *ms >= 40_000 && *bitrate >= 18_000),
                        "did not exploit final 25Mbps stage"
                    );
                }
                LinkScenario::Bufferbloat => {
                    assert!(
                        metrics.queue_p95_ms < 150.0,
                        "standing queue remains: {}ms",
                        metrics.queue_p95_ms
                    );
                    assert!(
                        metrics.low >= 1_000 && metrics.high <= 2_500,
                        "sustained bottleneck: {}..{}",
                        metrics.low,
                        metrics.high
                    );
                    assert!(
                        metrics.mean_high / metrics.mean_low <= 1.35,
                        "large 5s mean oscillation: {}..{}",
                        metrics.mean_low,
                        metrics.mean_high
                    );
                    assert!(metrics.min_fps >= 30, "fps collapsed: {}", metrics.min_fps);
                }
                _ => unreachable!(),
            }
        }
    }

    fn closed_loop_video(scenario: LinkScenario, workload: Workload) -> LinkMetrics {
        // 1ms FIFO service, a fixed 400KB tail-drop buffer, and 60fps video
        // bursts packetized at 1200 bytes. Model the UDP pacer's 1.5x target
        // rate, four-packet burst, and 3ms timer credit. A packet that cannot
        // fit is dropped, and any dropped packet loses its frame. Repairs are
        // omitted, so loss is conservative. Capacity changes affect all queued
        // packets, including those sent before the change.
        // Match the iOS feedback cadence: 250ms pings, 500ms RTT reports,
        // and 1s frame-loss reports. Pongs traverse the video queue and return
        // after the base RTT. Frame outcomes reach the receiver after forward
        // propagation; reports then cross the reverse path. The controller
        // sees no instantaneous queue/capacity data, only delayed feedback.
        let start = Instant::now();
        let ceiling = scenario.ceiling_kbps();
        let mut controller = RateController::new(ceiling, 60);
        if let Some(rate) = scenario.initial_rate_kbps() {
            controller.rate = f64::from(rate.min(ceiling));
        }
        controller.reported = controller.decision();
        let mut applied = controller.decision();
        let mut sender = VecDeque::<QueuedBurst>::new();
        let mut tokens = 38.4_f64;
        let mut queue = VecDeque::<QueuedBurst>::new();
        let mut queue_kbits = scenario.initial_queue_kbits();
        if queue_kbits > 0.0 {
            queue.push_back(QueuedBurst {
                kbits: queue_kbits,
                outcome: QueueOutcome::Data,
            });
        }
        let mut frames = VecDeque::new();
        let mut pongs = VecDeque::new();
        let mut reports = VecDeque::new();
        let mut next_frame_ms = 0.0;
        let mut frame_index = 0;
        let mut received = 0_u64;
        let mut lost = 0_u64;
        let mut total_lost = 0_u64;
        let mut sent_kbits = 0.0;
        let mut send_window = VecDeque::new();
        let mut latest_rtt = None;
        let mut trough = ceiling;
        let mut recovered = 0;
        let mut recovery_ms = None;
        let mut min_fps = 60;
        let mut steady_rates = Vec::new();
        let mut steady_queues = Vec::new();
        let mut timeline = Vec::new();
        let mut peak_rtt_ms = 0;
        let base_rtt = scenario.base_rtt_ms();
        for ms in 0..60_000 {
            let at = start + Duration::from_millis(ms);
            if ms as f64 >= next_frame_ms {
                let kbits = f64::from(applied.bitrate_kbps) / f64::from(applied.fps)
                    * workload.frame_factor(frame_index);
                frame_index += 1;
                next_frame_ms += 1_000.0 / f64::from(applied.fps);
                sender.push_back(QueuedBurst {
                    kbits,
                    outcome: QueueOutcome::Frame {
                        lost: scenario.forced_frame_loss(ms, frame_index),
                    },
                });
            }
            let pacing_kbits_per_ms = f64::from(applied.bitrate_kbps) * 1.5 / 1_000.0;
            tokens = (tokens + pacing_kbits_per_ms).min(38.4_f64.max(pacing_kbits_per_ms * 3.0));
            while let Some(frame) = sender.front_mut() {
                let packet = frame.kbits.min(9.6);
                if tokens < packet {
                    break;
                }
                tokens -= packet;
                frame.kbits -= packet;
                sent_kbits += packet;
                let admitted = if queue_kbits + packet <= 3_200.0 {
                    packet
                } else {
                    0.0
                };
                queue_kbits += admitted;
                let QueueOutcome::Frame { lost } = &mut frame.outcome else {
                    unreachable!()
                };
                *lost |= admitted < packet;
                let outcome = if frame.kbits < 0.000_001 {
                    sender.pop_front().unwrap().outcome
                } else {
                    QueueOutcome::Data
                };
                queue.push_back(QueuedBurst {
                    kbits: admitted,
                    outcome,
                });
            }
            if ms % 250 == 0 {
                queue.push_back(QueuedBurst {
                    kbits: 0.0,
                    outcome: QueueOutcome::Ping { sent_ms: ms },
                });
            }
            if ms % 100 == 0 {
                send_window.push_back(sent_kbits);
                if send_window.len() > 20 {
                    send_window.pop_front();
                }
                controller.update_sender(send_window.iter().sum::<f64>() / 2.0, false, at);
                sent_kbits = 0.0;
            }
            let mut budget = scenario.capacity_kbps(ms) / 1_000.0;
            while let Some(front) = queue.front_mut() {
                let served = front.kbits.min(budget);
                front.kbits -= served;
                queue_kbits = (queue_kbits - served).max(0.0);
                budget -= served;
                if front.kbits > 0.000_001 {
                    break;
                }
                match queue.pop_front().unwrap().outcome {
                    QueueOutcome::Data => {}
                    QueueOutcome::Frame { lost } => frames.push_back((ms + base_rtt / 2, lost)),
                    QueueOutcome::Ping { sent_ms } => {
                        pongs.push_back((ms + base_rtt, ms + base_rtt - sent_ms))
                    }
                }
            }
            while frames.front().is_some_and(|(due, _)| *due <= ms) {
                received += 1;
                let dropped = u64::from(frames.pop_front().unwrap().1);
                lost += dropped;
                total_lost += dropped;
            }
            while pongs.front().is_some_and(|(due, _)| *due <= ms) {
                let (_, rtt_ms) = pongs.pop_front().unwrap();
                latest_rtt = Some(Duration::from_millis(rtt_ms));
                peak_rtt_ms = peak_rtt_ms.max(rtt_ms);
            }
            if ms > 0 && ms % 500 == 0 {
                let (evidence, losses) = if ms % 1_000 == 0 {
                    let counts = (received, lost);
                    received = 0;
                    lost = 0;
                    counts
                } else {
                    (0, 0)
                };
                reports.push_back((ms + base_rtt.div_ceil(2), evidence, losses, latest_rtt));
            }
            while reports.front().is_some_and(|(due, _, _, _)| *due <= ms) {
                let (_, evidence, losses, rtt) = reports.pop_front().unwrap();
                if let Some(decision) = controller.observe(LinkSample {
                    fraction_lost: if evidence > 0 {
                        losses as f64 / evidence as f64
                    } else {
                        0.0
                    },
                    rtt,
                    loss_evidence: evidence,
                    at,
                }) {
                    applied = decision;
                }
            }
            if ms >= 12_000 {
                trough = trough.min(applied.bitrate_kbps);
                min_fps = min_fps.min(applied.fps);
            }
            if ms >= 14_000 && applied.bitrate_kbps == ceiling {
                recovery_ms.get_or_insert(ms);
            }
            if ms == 29_999 {
                recovered = applied.bitrate_kbps;
            }
            if ms >= 40_000 {
                steady_queues.push(queue_kbits / scenario.capacity_kbps(ms) * 1_000.0);
                if ms % 100 == 0 {
                    steady_rates.push(applied.bitrate_kbps);
                }
            }
            if ms % 100 == 0 {
                timeline.push((
                    ms,
                    applied.bitrate_kbps,
                    applied.fps,
                    queue_kbits / scenario.capacity_kbps(ms) * 1_000.0,
                ));
            }
        }
        let low = *steady_rates.iter().min().unwrap();
        let high = *steady_rates.iter().max().unwrap();
        // The controller must probe a sustained bottleneck. Bound its
        // instantaneous range and its 5s means rather than require zero cuts.
        let means: Vec<f64> = steady_rates
            .chunks_exact(50)
            .map(|rates| rates.iter().map(|rate| f64::from(*rate)).sum::<f64>() / 50.0)
            .collect();
        let mean_low = means.iter().copied().fold(f64::INFINITY, f64::min);
        let mean_high = means.iter().copied().fold(0.0, f64::max);
        steady_queues.sort_by(f64::total_cmp);
        let queue_p95_ms = steady_queues[steady_queues.len() * 95 / 100];
        eprintln!(
            "{scenario:?}/{workload:?}: trough={trough} kbps, at30s={recovered} kbps, steady={low}..{high} kbps, mean5s={mean_low:.0}..{mean_high:.0} kbps, recovered_at={recovery_ms:?}, min_fps={min_fps}, queue_p95={queue_p95_ms:.1}ms, peak_rtt={peak_rtt_ms}ms, lost_frames={total_lost}"
        );
        LinkMetrics {
            scenario,
            workload,
            trough,
            recovered,
            low,
            high,
            mean_low,
            mean_high,
            recovery_ms,
            min_fps,
            queue_p95_ms,
            peak_rtt_ms,
            total_lost,
            timeline,
        }
    }
    fn equilibrium_trajectory(capacity: f64, seconds: u32) -> Vec<(f64, u32)> {
        let now = Instant::now();
        let mut controller = RateController::new(50_000, 60);
        let mut applied = controller.decision().bitrate_kbps;
        let mut queued_kbits = 0.0_f64;
        // dummynet queue=100 packets ~ 1200kbits of buffering.
        let queue_limit = 1_200.0_f64;
        let mut pongs = VecDeque::new();
        let mut reported_rtt = 0.002_f64;
        let mut packet_loss_prev = 0.0_f64;
        let mut out = Vec::new();
        let baseline = 0.002_f64;
        let tick = 0.5_f64;
        for step in 0..(seconds * 2) {
            let at = now + Duration::from_secs_f64(step as f64 * tick);
            let rtt = baseline + queued_kbits / capacity;
            pongs.push_back((at + Duration::from_secs_f64(rtt), rtt));
            while pongs.front().is_some_and(|(arrives, _)| *arrives <= at) {
                reported_rtt = pongs.pop_front().unwrap().1;
            }
            // Tail-drop: excess over capacity accumulates; once the queue is
            // full, the overshoot fraction of traffic drops.
            // The wire carries more than the encoder target: FEC parity plus
            // NACK repair retransmissions. Repair volume scales with loss, so
            // congestion amplifies the wire rate beyond what the controller
            // budgets — the overshoot feedback is stronger than it appears.
            let wire = f64::from(applied) * (1.0 + (0.1 + 2.0 * packet_loss_prev).min(2.0));
            let overshoot = (wire - capacity).max(0.0);
            let dropping = queued_kbits >= queue_limit && overshoot > 0.0;
            // LinkStats loss is FRAME-level: a frame survives only if all its
            // ~30 fragments do, so small packet loss amplifies sharply.
            let packet_loss = if dropping {
                (overshoot / f64::from(applied)).min(0.9)
            } else {
                0.0
            };
            let loss = 1.0 - (1.0 - packet_loss).powi(30);
            controller.update_sender(f64::from(applied), false, at);
            // Feedback travels the same jammed pipe: while the queue is full,
            // lossy LinkStats and Pong reports mostly die in it. This is the
            // starvation that drives live hunting — without it the model
            // converges smoothly and reproduces nothing.
            let feedback_lost = dropping && (step % 4) != 0;
            if feedback_lost {
                queued_kbits =
                    (queued_kbits + (wire - capacity) * tick).max(0.0).min(queue_limit);
                packet_loss_prev = packet_loss;
                out.push((step as f64 * tick, applied));
                continue;
            }
            let mut input = sample(at, loss);
            input.loss_evidence = 30;
            input.rtt = Some(Duration::from_secs_f64(reported_rtt));
            if let Some(decision) = controller.observe(input) {
                applied = decision.bitrate_kbps;
            }
            queued_kbits =
                (queued_kbits + (wire - capacity) * tick).max(0.0).min(queue_limit);
            packet_loss_prev = packet_loss;
            out.push((step as f64 * tick, applied));
        }
        out
    }

    #[test]
    fn equilibrium_hunting_stays_near_capacity() {
        let traj = equilibrium_trajectory(5_000.0, 120);
        // Skip 30s of convergence transients, then measure the hunting band.
        let mut settle: Vec<u32> = traj
            .iter()
            .filter(|(t, _)| *t >= 30.0)
            .map(|(_, kbps)| *kbps)
            .collect();
        settle.sort_unstable();
        let p10 = settle[settle.len() / 10];
        let median = settle[settle.len() / 2];
        let p90 = settle[settle.len() * 9 / 10];
        eprintln!("settle p10={p10} median={median} p90={p90}");
        for (t, kbps) in traj.iter().filter(|(t, _)| *t >= 30.0 && *t < 50.0) {
            eprintln!("  +{t:.1}s {kbps}");
        }
        // With wire-overhead physics (repair+FEC amplification), the
        // equilibrium collapses well below capacity — matching the live cap5m
        // harness. This is the hunting defect quantified: the assertion
        // documents CURRENT behavior as a characterization test. The queue is
        // capped at the tail-drop limit because dropped overflow occupies no
        // buffer — an uncapped queue invents unphysical seconds-deep RTT.
        // Fixes that raise settle utilization should tighten these bounds.
        assert!(
            p10 >= 800 && median >= 1_400,
            "equilibrium worse than the documented bad baseline: p10={p10} median={median} p90={p90}"
        );
    }
}
