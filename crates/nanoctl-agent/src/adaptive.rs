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
/// How fast the bitrate grows per second on a nearby link that has never been
/// full. The first seconds of a session are blurry until it gets there.
const FIRST_CLIMB_GAIN: f64 = 3.0;
/// Stop raising the bitrate once round trips grow by this much. Our own
/// packets are starting to queue.
const PROBE_QUEUE_LIMIT: Duration = Duration::from_millis(20);
/// RTT spread can hide a queue only up to this size. A queue that is still
/// building also spreads the RTT samples.
const MAX_JITTER_ALLOWANCE: Duration = Duration::from_millis(60);
/// Share of the estimated link rate that video may target.
const LINK_SHARE: f64 = 0.9;
const LINK_PROBE_GAIN: f64 = 1.01;
const LINK_EVENT: Duration = Duration::from_secs(3);
const LINK_ESTIMATE_HOLD: Duration = Duration::from_secs(10);
const LINK_ESTIMATE_FAST: Duration = Duration::from_secs(30);
/// A link that fills up again below this multiple of the last rate has a real
/// limit. One that carried more only had a bad moment.
const SAME_LINK_RATE: f64 = 1.25;
/// The send rate is an average, so two overflows of one link can read this far
/// apart while the bitrate climbs.
const SAME_OVERFLOW_RATE: f64 = 1.6;
/// Frames lost when video overfills a router with a small buffer. Random Wi-Fi
/// loss is much lower.
const OVERFLOW_LOSS: f64 = 0.2;
/// A link that carried the full bitrate this long can't be slower than that.
const FULL_RATE_PROOF: Duration = Duration::from_secs(3);
/// Overflows further apart than this don't confirm each other.
const OVERFLOW_MEMORY: Duration = Duration::from_secs(60);
/// With round trips this short, a queue is seen before it grows large, so a
/// link that filled up once can be tried again right away.
const SHORT_RTT: Duration = Duration::from_millis(25);
/// This many slow Pongs that the video can't have caused, within
/// `NOISE_WINDOW`, mean a busy computer. Single Pongs then prove nothing.
const NOISE_PONGS: usize = 4;
const NOISE_WINDOW: Duration = Duration::from_secs(10);
/// How long the RTT has to stay high to count while Pongs are noisy.
const NOISY_RTT_WINDOW: Duration = Duration::from_millis(750);
/// How often viewers send a Ping.
const PING_INTERVAL: Duration = Duration::from_millis(250);
/// How long after a cut a fast drain can still prove it wrong.
const UNDO_CUT_WINDOW: Duration = Duration::from_secs(2);
/// How long a proven rate keeps single slow Pongs from cutting the bitrate.
const PROVEN_RATE_HOLD: Duration = Duration::from_secs(10);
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
/// lower-priority streams. `video_kbps` is the controller's video target.
/// `constrained` means that target is below the session's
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

/// The most a stream can ask for while "Bypass limits" is on.
const BYPASS_FPS: u16 = 240;
const BYPASS_BITRATE_KBPS: u32 = 300_000;

/// Caps a viewer asked for over the reliable control channel. They can lower the configured
/// `quality.max_fps` / `quality.max_bitrate_kbps` for one session, never exceed them.
/// `unlimited` is the exception. It is for stress tests and works only during a recording.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewerLimits {
    pub max_fps: Option<u16>,
    pub max_bitrate_kbps: Option<u32>,
    /// Physical pixels available to the rendered video. They can lower the
    /// configured encode dimensions for one session, never exceed them.
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    #[serde(default)]
    pub unlimited: bool,
}

impl ViewerLimits {
    /// Bypassing the limits needs a recording to go with it.
    pub fn during(self, recording: bool) -> Self {
        Self {
            unlimited: self.unlimited && recording,
            ..self
        }
    }

    pub fn parse(data: &[u8]) -> Option<Self> {
        #[derive(serde::Deserialize)]
        struct Envelope {
            #[serde(rename = "type")]
            kind: String,
            #[serde(flatten)]
            limits: ViewerLimits,
        }
        if !matches!(
            data.first().copied(),
            Some(b'{' | b' ' | b'\t' | b'\r' | b'\n')
        ) || !data.windows(9).any(|window| window == b"\"quality\"")
        {
            return None;
        }
        let envelope: Envelope = serde_json::from_slice(data).ok()?;
        (envelope.kind == "quality").then_some(envelope.limits)
    }

    pub fn resolve_dimensions(self, max_width: u32, max_height: u32) -> (u32, u32) {
        if self.unlimited {
            return (max_width, max_height);
        }
        (
            self.max_width
                .filter(|cap| *cap >= 2)
                .map_or(max_width, |cap| cap.min(max_width) & !1),
            self.max_height
                .filter(|cap| *cap >= 2)
                .map_or(max_height, |cap| cap.min(max_height) & !1),
        )
    }

    pub fn resolve(self, max_bitrate_kbps: u32, max_fps: u16) -> (u32, u16) {
        if self.unlimited {
            return (
                max_bitrate_kbps.max(BYPASS_BITRATE_KBPS),
                max_fps.max(BYPASS_FPS),
            );
        }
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

/// The send rate at which the link last started to queue or drop video.
#[derive(Clone, Copy)]
struct LinkEstimate {
    kbps: f64,
    /// `kbps` without the growth since.
    measured: f64,
    /// The link filled up at about this rate more than once.
    confirmed: bool,
    target: f64,
    at: Instant,
    updated: Instant,
}

/// The controller's state before a cut that only a slow Pong caused.
#[derive(Clone, Copy)]
struct BeforeCut {
    at: Instant,
    rate: f64,
    link: Option<LinkEstimate>,
    peak_utilization: f64,
    last_congestion: Option<Instant>,
    congestion_rate: Option<f64>,
    clean_since: Option<Instant>,
}

pub struct RateController {
    link: Option<LinkEstimate>,
    /// Largest share of the target that video used when the link filled up.
    /// Calm scenes use much less than heavy ones.
    peak_utilization: f64,
    ceiling: u32,
    max_fps: u16,
    rate: f64,
    fps: u16,
    reported: RateDecision,
    last_sample: Option<Instant>,
    rtts: VecDeque<(Instant, Duration)>,
    last_delay: Option<(Instant, DelaySignal)>,
    last_ping: Option<(Instant, Duration)>,
    /// A rate that the link must be able to carry, see `note_drain`.
    proven_kbps: Option<(Instant, f64)>,
    /// When and at what rate video last overfilled the link without a delay
    /// that showed it coming.
    overflow: Option<(Instant, f64)>,
    /// How long the link has carried the full bitrate without loss.
    full_rate_for: Duration,
    /// Slow Pongs that the video can't have caused, see `note_noise`.
    noise: VecDeque<Instant>,
    /// What to go back to if the last delay cut turns out to be wrong.
    before_cut: Option<BeforeCut>,
    last_congestion_cut: Option<CongestionCut>,
    hold_delay_cut_until: Option<Instant>,
    last_congestion: Option<Instant>,
    congestion_rate: Option<f64>,
    clean_since: Option<Instant>,
    low_fps_since: Option<Instant>,
    last_local_backpressure_cut: Option<Instant>,
    send_kbps: Option<f64>,
    /// The fastest half second within the time `send_kbps` covers.
    peak_kbps: Option<f64>,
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
            link: None,
            peak_utilization: 0.0,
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
            last_ping: None,
            proven_kbps: None,
            overflow: None,
            full_rate_for: Duration::ZERO,
            noise: VecDeque::new(),
            before_cut: None,
            last_congestion_cut: None,
            hold_delay_cut_until: None,
            last_congestion: None,
            congestion_rate: None,
            clean_since: None,
            low_fps_since: None,
            last_local_backpressure_cut: None,
            send_kbps: None,
            peak_kbps: None,
            app_limited: false,
            active_since: None,
            last_loss_report: None,
            high_loss_reports: 0,
        }
    }

    /// Replaces the bitrate ceiling and frame-rate cap mid-session. The current estimate is kept
    /// below the new ceiling and the frame-rate tier is recomputed immediately.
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
        let target = f64::from(self.reported.bitrate_kbps);
        let output_near_target = kbps.is_finite() && kbps >= target * 0.5;
        let app_limited = idle_content && !output_near_target;
        if app_limited {
            self.active_since = None;
            self.high_loss_reports = 0;
        } else {
            self.active_since.get_or_insert(at);
        }
        self.app_limited = app_limited;
    }

    pub fn update_send_peak(&mut self, kbps: f64) {
        self.peak_kbps = Some(kbps);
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
        let target = f64::from(self.reported.bitrate_kbps);
        if self.send_kbps.is_some_and(|sent| sent < target * 0.5) {
            tracing::info!(
                target_kbps = self.reported.bitrate_kbps,
                send_kbps = self.send_kbps,
                "video local backpressure ignored while sender is below target"
            );
            crate::diagnostics::event_lazy("host.video.localBackpressureSuppressed", || {
                serde_json::json!({
                    "targetKbps": self.reported.bitrate_kbps,
                    "sendKbps": self.send_kbps,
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
            })
        });
        if changed {
            self.reported = decision;
            Some(decision)
        } else {
            None
        }
    }

    /// A game that fills the host delays single Pongs by 30 to 200 ms on an
    /// idle link. That looks like a queue, but a queue can only drain with the
    /// capacity that video leaves unused. When the RTT falls faster than that
    /// while video keeps sending, the link is faster than the current rate.
    fn note_drain(&mut self, at: Instant, rtt: Duration) {
        // Reports repeat the latest RTT until the next Pong arrives.
        if self.last_ping.is_some_and(|(_, previous)| previous == rtt) {
            return;
        }
        let Some((since, previous)) = self.last_ping.replace((at, rtt)) else {
            return;
        };
        let drained = previous.saturating_sub(rtt);
        let target = f64::from(self.reported.bitrate_kbps);
        // A queue also drains when a calm scene sends less.
        let Some(sent) = self.send_kbps.filter(|sent| *sent >= target * 0.85) else {
            return;
        };
        if drained < Duration::from_millis(15) {
            return;
        }
        // Time between the two Pings, not their Pongs: Pongs bunch up while a
        // deep queue drains.
        let elapsed = (at.saturating_duration_since(since) + drained).max(PING_INTERVAL);
        let spare = (drained.as_secs_f64() / elapsed.as_secs_f64()).min(0.5);
        let kbps = sent.min(target) / (1.0 - spare);
        if self.proven_kbps.is_none_or(|(proven_at, proven)| {
            kbps >= proven || at.saturating_duration_since(proven_at) > PROVEN_RATE_HOLD
        }) {
            self.proven_kbps = Some((at, kbps));
        }
    }

    /// Counts slow Pongs that arrive although video never went faster than what
    /// the link carried before. Video can't have queued then, so a computer was
    /// too busy to answer. Scrolling sends in bursts, so the average is not
    /// enough.
    fn note_noise(&mut self, sample: LinkSample, delay: &DelaySignal) {
        while self
            .noise
            .front()
            .is_some_and(|at| sample.at.duration_since(*at) >= NOISE_WINDOW)
        {
            self.noise.pop_front();
        }
        let (Some(link), Some(rtt), Some(baseline), Some(peak)) =
            (self.link, sample.rtt, delay.baseline, self.peak_kbps)
        else {
            return;
        };
        // Reports repeat the latest RTT until the next Pong arrives.
        let new_pong = self
            .rtts
            .iter()
            .rev()
            .nth(1)
            .is_some_and(|(_, previous)| *previous != rtt);
        if new_pong
            && peak < link.kbps
            && rtt.saturating_sub(baseline) > Duration::from_millis(30)
            && delay.excess < Duration::from_millis(10)
        {
            self.noise.push_back(sample.at);
        }
    }

    /// The lowest RTT within `window`.
    fn lowest_rtt(&self, at: Instant, window: Duration) -> Option<Duration> {
        self.rtts
            .iter()
            .rev()
            .take_while(|(sampled, _)| at.duration_since(*sampled) <= window)
            .map(|(_, rtt)| *rtt)
            .min()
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
        self.note_drain(sample.at, rtt);
        let filtered = self.lowest_rtt(sample.at, RTT_FILTER_WINDOW).unwrap_or(rtt);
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
        let target = f64::from(self.reported.bitrate_kbps);
        // ICE RTT measures the whole path, not this stream's send queue. A
        // latency plateau while video uses little of its budget is not enough
        // evidence to cut video repeatedly. Receiver loss still cuts normally.
        let carrying_video_budget = self.send_kbps.is_none_or(|sent| sent >= target * 0.5);
        let sending_at_target = self.reported.bitrate_kbps >= MIN_BITRATE_KBPS * 2
            && self.send_kbps.is_none_or(|sent| sent >= target * 0.85);
        let congested = if sending_at_target {
            // One slow Pong cuts at once, unless the link has just proven that
            // it carries this rate or a computer is busy. Then the RTT has to
            // stay high.
            let proven = self.proven_kbps.is_some_and(|(at, kbps)| {
                target <= kbps && sample.at.saturating_duration_since(at) <= PROVEN_RATE_HOLD
            });
            let rtt = if proven {
                filtered
            } else if self.noise.len() >= NOISE_PONGS {
                self.lowest_rtt(sample.at, NOISY_RTT_WINDOW).unwrap_or(rtt)
            } else {
                rtt
            };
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
            filtered.saturating_sub(baseline)
                > queue_limit.max((max - min).min(MAX_JITTER_ALLOWANCE))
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
            // Use the filtered trend to keep a single noisy Pong from hiding it.
            trend.is_some_and(|slope| slope < -(excess.as_secs_f64() * 0.05).max(0.05))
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
        let decision = self.observe_sample(sample);
        if crate::flight_recorder::enabled() {
            let ms = |value: Duration| value.as_secs_f64() * 1000.0;
            let delay = self.last_delay.map(|(_, delay)| delay).unwrap_or_default();
            crate::flight_recorder::record_json(
                "adaptive",
                "adaptive.sample",
                serde_json::json!({
                    "loss": sample.fraction_lost,
                    "loss_evidence": sample.loss_evidence,
                    "rtt_ms": sample.rtt.map(ms),
                    "filtered_rtt_ms": delay.rtt.map(ms),
                    "baseline_rtt_ms": delay.baseline.map(ms),
                    "queue_ms": ms(delay.excess),
                    "congested": delay.congested,
                    "draining": delay.draining,
                    "app_limited": self.app_limited,
                    "send_kbps": self.send_kbps,
                    "send_peak_kbps": self.peak_kbps,
                    "rate_kbps": self.rate,
                    "ceiling_kbps": self.ceiling,
                    "fps": self.fps,
                    "link_kbps": self.link.map(|link| link.kbps),
                    "link_limit_kbps": self.link_limit(),
                    "link_confirmed": self.link.map(|link| link.confirmed),
                    "noisy_pongs": self.noise.len(),
                    "overflow_kbps": self.overflow.map(|(_, kbps)| kbps),
                    "peak_utilization": self.peak_utilization,
                    "changed": decision.is_some(),
                }),
            );
        }
        decision
    }

    fn observe_sample(&mut self, sample: LinkSample) -> Option<RateDecision> {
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
        let before = BeforeCut {
            at: sample.at,
            rate: self.rate,
            link: self.link,
            peak_utilization: self.peak_utilization,
            last_congestion: self.last_congestion,
            congestion_rate: self.congestion_rate,
            clean_since: self.clean_since,
        };
        let delay = self.delay_signal(sample);
        if loss_cut {
            self.noise.clear();
        } else {
            self.note_noise(sample, &delay);
        }
        let undone = self.undo_wrong_cut(sample, loss_cut, delay.congested);
        let delay_congested = delay.congested;
        let response_time = sample
            .rtt
            .unwrap_or_default()
            .clamp(Duration::from_millis(300), Duration::from_secs(10));
        let pending_cut = self
            .last_congestion_cut
            .filter(|cut| sample.at.duration_since(cut.at) < cut.response_time);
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
        if !empty_video_window && clean_for >= Duration::from_secs(10) {
            self.last_congestion = None;
            self.congestion_rate = None;
        }
        // Loss without a queue can be random Wi-Fi loss, which says nothing
        // about how much the link can carry. Heavy loss at the same rate twice
        // is a limit: a small router buffer overflows before the RTT shows it.
        if !empty_video_window
            && loss == 0.0
            && self.rate >= f64::from(self.ceiling)
            && self.send_kbps.is_some_and(|sent| sent >= self.rate * 0.85)
        {
            self.full_rate_for += Duration::from_secs_f64(frame_elapsed.min(2.0));
        }
        let overflowed = loss_cut && loss >= OVERFLOW_LOSS && self.note_overflow(sample.at);
        let queued = delay_cut || overflowed || (loss_cut && delay.excess > PROBE_QUEUE_LIMIT);
        self.update_link(sample.at, queued, clean_for, delay.baseline);
        if overflowed && let Some(link) = &mut self.link {
            link.confirmed = true;
        }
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
            if loss_cut {
                self.before_cut = None;
            } else if self
                .before_cut
                .is_none_or(|saved| sample.at.duration_since(saved.at) > UNDO_CUT_WINDOW)
            {
                self.before_cut = Some(before);
            }
            if self.rate < previous_rate {
                self.last_congestion = Some(sample.at);
                self.congestion_rate = Some(cut.rate_before);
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
                    let gain = if delay
                        .rtt
                        .is_some_and(|rtt| rtt <= Duration::from_millis(10))
                    {
                        2.0_f64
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
                    self.rate *= gain.powf(probe_elapsed.min(2.0));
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
                self.rate *= SLOW_PROBE_GAIN.powf(slow_elapsed);
                let fast_startup_ready = clean_for >= Duration::from_secs(3)
                    || (clean_for >= Duration::from_secs(1)
                        && loss == 0.0
                        && delay.excess < Duration::from_millis(10)
                        && delay
                            .rtt
                            .is_some_and(|rtt| rtt <= Duration::from_millis(25)));
                if fast_startup_ready && let Some(report_elapsed) = report_elapsed {
                    let gain = Self::probe_gain(delay.rtt);
                    let first_climb = loss == 0.0
                        && self.link.is_none()
                        && self.overflow.is_none()
                        && delay.excess < Duration::from_millis(5)
                        && delay
                            .rtt
                            .is_some_and(|rtt| rtt <= Duration::from_millis(10));
                    // One report says nothing about a longer silence before it.
                    let (clean_gain, seconds) = if first_climb {
                        (FIRST_CLIMB_GAIN, report_elapsed.min(1.0))
                    } else {
                        (
                            SLOW_PROBE_GAIN + (gain - SLOW_PROBE_GAIN) * 1.5,
                            report_elapsed.min(2.0),
                        )
                    };
                    self.rate *= (clean_gain / SLOW_PROBE_GAIN).powf(seconds);
                }
            }
        }
        // Never probe far above a target the encoder is not approaching once
        // full resolution and frame rate have been restored. Below that floor,
        // downscaling/fps caps themselves lower egress and would otherwise
        // deadlock recovery after a transient cut.
        if self.rate > previous_rate
            && self
                .send_kbps
                .is_some_and(|sent| sent < previous_rate * 0.5)
        {
            let cap = previous_rate.max(self.quality_recovery_floor());
            if self.rate > cap {
                self.rate = cap;
            }
        }
        if self.rate > previous_rate {
            if delay.excess > PROBE_QUEUE_LIMIT.max(delay.baseline.unwrap_or_default() / 4) {
                self.rate = previous_rate;
            } else if let Some(limit) = self.link_limit() {
                self.rate = self.rate.min(limit.max(previous_rate));
            }
        }
        self.rate = self.rate.clamp(
            self.ceiling.min(MIN_BITRATE_KBPS) as f64,
            self.ceiling as f64,
        );

        self.update_fps(sample.at, true);
        // A 5 Mbps cap can never meet the 6 Mbps upshift threshold. Once
        // delivery at the cap is stable, use the same tier as set_limits.
        if previous_rate == f64::from(self.ceiling)
            && self.rate == previous_rate
            && self.last_congestion.is_none()
            && clean_for >= Duration::from_secs(3)
            && enough_video_evidence
            && loss == 0.0
            && sample.rtt.is_some()
            && report_elapsed.is_some_and(|seconds| seconds > 0.0 && seconds <= 2.0)
        {
            self.fps = Self::tier(self.rate, self.max_fps);
        }
        let decision = self.decision();
        let delta = decision.bitrate_kbps.abs_diff(self.reported.bitrate_kbps) as f64;
        let changed = decision.fps != self.reported.fps
            || (decision.bitrate_kbps == self.ceiling
                && self.reported.bitrate_kbps != self.ceiling)
            || delta >= (self.reported.bitrate_kbps as f64 * 0.1).max(1.0);
        if changed || loss_cut || delay_cut {
            let reason = if undone {
                "undo"
            } else if loss_cut {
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

    /// One slow Pong lowers the bitrate at once, because a real queue grows
    /// fast. If the delay is then gone sooner than a link at the old rate could
    /// have sent its queue, there was none: Wi-Fi paused or a computer was busy.
    fn undo_wrong_cut(&mut self, sample: LinkSample, loss_cut: bool, congested: bool) -> bool {
        let Some(before) = self.before_cut else {
            return false;
        };
        if loss_cut || sample.at.duration_since(before.at) > UNDO_CUT_WINDOW {
            self.before_cut = None;
            return false;
        }
        if congested
            // A link that filled up before really does have a limit.
            || before.link.is_some()
            || !self
                .proven_kbps
                .is_some_and(|(at, kbps)| at > before.at && kbps >= before.rate)
        {
            return false;
        }
        self.before_cut = None;
        self.rate = self.rate.max(before.rate);
        self.link = before.link;
        self.peak_utilization = before.peak_utilization;
        self.last_congestion = before.last_congestion;
        self.congestion_rate = before.congestion_rate;
        self.clean_since = before.clean_since;
        self.last_congestion_cut = None;
        self.hold_delay_cut_until = None;
        true
    }

    /// Whether video overfilled the link at about the same rate before.
    fn note_overflow(&mut self, at: Instant) -> bool {
        let Some(sent) = self.send_kbps else {
            return false;
        };
        // A delay cut often comes just before the loss report.
        let rate = self
            .last_congestion_cut
            .filter(|cut| at.duration_since(cut.at) < LINK_EVENT)
            .map_or(self.rate, |cut| cut.rate_before);
        let kbps = if std::mem::take(&mut self.full_rate_for) >= FULL_RATE_PROOF {
            f64::INFINITY
        } else {
            sent.min(rate)
        };
        let previous = self.overflow;
        // Reports about the same overflow don't confirm it.
        if previous.is_some_and(|(before, _)| at.duration_since(before) < LINK_EVENT) {
            return false;
        }
        self.overflow = Some((at, kbps));
        previous.is_some_and(|(before, last)| {
            at.duration_since(before) < OVERFLOW_MEMORY
                && kbps.is_finite()
                && kbps <= last * SAME_OVERFLOW_RATE
                && last <= kbps * SAME_OVERFLOW_RATE
        })
    }

    /// Remembers what the link carried when it became congested. The estimate
    /// holds for a while, then grows so a faster link is found again. The first
    /// one grows at once, because most links only had a bad moment.
    fn update_link(
        &mut self,
        at: Instant,
        congested: bool,
        clean_for: Duration,
        baseline: Option<Duration>,
    ) {
        let Some(sent) = self.send_kbps else { return };
        let target = self.rate;
        if congested {
            if let Some(link) = &self.link
                && at.duration_since(link.at) < LINK_EVENT
            {
                // Still the same event. The rate has been cut since, so compare
                // with the target that filled the link.
                self.peak_utilization = self.peak_utilization.max((sent / link.target).min(1.0));
            } else if sent >= target * 0.5 {
                self.peak_utilization = self.peak_utilization.max((sent / target).min(1.0));
                let measured = sent.min(target).max(f64::from(MIN_BITRATE_KBPS));
                self.link = Some(LinkEstimate {
                    kbps: measured,
                    measured,
                    confirmed: self.link.is_some_and(|link| {
                        link.confirmed || measured <= link.measured * SAME_LINK_RATE
                    }),
                    target,
                    at,
                    updated: at,
                });
            }
            return;
        }
        let Some(link) = &mut self.link else { return };
        if clean_for >= Duration::from_secs(3) {
            let age = at.duration_since(link.at);
            let seconds = at.duration_since(link.updated).as_secs_f64().min(2.0);
            // A calm scene says nothing about what the link can carry.
            let try_again = !link.confirmed
                && sent >= target * 0.85
                && baseline.is_some_and(|rtt| rtt <= SHORT_RTT);
            if age >= LINK_ESTIMATE_FAST || try_again {
                link.kbps *= SLOW_PROBE_GAIN.powf(seconds);
            } else if age >= LINK_ESTIMATE_HOLD {
                link.kbps *= LINK_PROBE_GAIN.powf(seconds);
            }
        }
        link.updated = at;
        // The link carries twice its limit without a queue, so it got faster.
        // Someone walked back into Wi-Fi range.
        let outdated = clean_for >= Duration::from_secs(3) && sent >= link.measured * 2.0;
        if outdated || link.kbps * LINK_SHARE >= f64::from(self.ceiling) {
            self.link = None;
            self.peak_utilization = 0.0;
        }
    }

    /// The highest target whose heaviest scenes still fit the link.
    fn link_limit(&self) -> Option<f64> {
        let link = self.link?;
        let utilization = self.peak_utilization.max(0.5);
        Some((link.kbps * LINK_SHARE / utilization).max(self.quality_recovery_floor()))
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
    /// When the next frame would go out at exactly `fps`. A frame may run up to
    /// half an interval early, so capture jitter adds no wait, but the average
    /// stays at the cap even when the screen changes faster.
    slot: Option<Instant>,
    last_change: Option<Instant>,
    pending: bool,
    refresh_pending: bool,
    /// Keep accepting early captures without letting them advance the schedule.
    steady: bool,
}

impl DamagePacer {
    pub fn new(fps: u16) -> Self {
        Self {
            fps: fps.max(1),
            last_encode: None,
            slot: None,
            last_change: None,
            pending: false,
            refresh_pending: false,
            steady: false,
        }
    }

    /// Hold exactly `fps` when the screen always has a newer picture ready.
    /// Otherwise every early capture pulls the next slot forward with it.
    #[cfg(any(all(target_os = "windows", feature = "media"), test))]
    pub fn steady(mut self, steady: bool) -> Self {
        self.steady = steady;
        self
    }

    /// Move the schedule so that frames reach the viewer at a better moment.
    #[cfg(any(all(target_os = "windows", feature = "media"), test))]
    pub fn shift(&mut self, micros: i64) {
        let limit = Self::early(self.fps) / 4;
        let by = Duration::from_micros(micros.unsigned_abs()).min(limit);
        self.slot = self.slot.and_then(|slot| {
            if micros < 0 {
                slot.checked_sub(by)
            } else {
                slot.checked_add(by)
            }
        });
    }

    pub fn set_fps(&mut self, fps: u16) {
        let fps = fps.max(1);
        if fps != self.fps {
            self.fps = fps;
            self.slot = self.last_encode.map(|last| last + Self::frame(fps));
        }
    }

    pub fn idle(&self) -> bool {
        !self.pending && !self.refresh_pending
    }

    fn frame(fps: u16) -> Duration {
        Self::early(fps) * 2
    }

    /// How early a frame may be.
    fn early(fps: u16) -> Duration {
        Duration::from_secs_f64(0.5 / f64::from(fps.max(1)))
    }

    pub fn next_deadline(&self, now: Instant) -> Instant {
        let (Some(last), Some(slot)) = (self.last_encode, self.slot) else {
            return now;
        };
        let ready = slot - Self::early(self.fps);
        let due = if self.pending {
            ready
        } else if self.refresh_pending {
            (self.last_change.unwrap() + REFRESH_DELAY).max(ready)
        } else {
            last + IDLE_KEEPALIVE
        };
        due.max(now)
    }

    /// A new capture is refused before this moment.
    #[cfg(any(all(target_os = "windows", feature = "media"), test))]
    pub fn accepts_from(&self) -> Option<Instant> {
        let early = Self::early(self.fps);
        self.slot
            .and_then(|slot| slot.checked_sub(early + Self::capture_tolerance(self.fps)))
    }

    #[cfg(any(target_os = "windows", test))]
    fn capture_tolerance(fps: u16) -> Duration {
        Duration::from_millis(2).min(Self::early(fps) / 10)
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
        let tolerance = Self::capture_tolerance(self.fps);
        self.on_frame_inner(now, changed, forced_keyframe, tolerance)
    }

    /// Remember damage without advancing the encode clock while the writer is busy.
    pub(crate) fn defer_change(&mut self, now: Instant) {
        self.pending = true;
        self.refresh_pending = true;
        self.last_change = Some(now);
    }

    fn on_frame_inner(
        &mut self,
        now: Instant,
        changed: bool,
        forced_keyframe: bool,
        tolerance: Duration,
    ) -> PaceAction {
        if changed {
            self.defer_change(now);
        }
        let early = Self::early(self.fps);
        let ready = self.slot.is_none_or(|slot| now + early + tolerance >= slot);
        let refresh = self.refresh_pending
            && self
                .last_change
                .is_some_and(|last| now.saturating_duration_since(last) >= REFRESH_DELAY);
        let keepalive = self
            .last_encode
            .is_some_and(|last| now.saturating_duration_since(last) >= IDLE_KEEPALIVE);
        if forced_keyframe || (ready && (self.pending || refresh || keepalive)) {
            self.last_encode = Some(now);
            // A forced keyframe may ignore the slot, but must not push it far away.
            let ahead = if self.steady {
                early + tolerance
            } else {
                early
            };
            let from = self.slot.map_or(now, |slot| slot.clamp(now, now + ahead));
            self.slot = Some(from + Self::frame(self.fps));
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
    fn limits_are_bypassed_only_during_a_recording() {
        let asked = ViewerLimits::parse(
            br#"{"type":"quality","unlimited":true,"maxFps":60,"maxWidth":1280,"maxHeight":720}"#,
        )
        .unwrap();
        assert_eq!(asked.during(true).resolve(50_000, 120), (300_000, 240));
        assert_eq!(
            asked.during(true).resolve_dimensions(3840, 2160),
            (3840, 2160)
        );
        assert_eq!(asked.during(false).resolve(50_000, 120), (50_000, 60));
        assert_eq!(
            asked.during(false).resolve_dimensions(3840, 2160),
            (1280, 720)
        );
    }

    #[test]
    fn viewer_dimension_limits_are_even_and_never_exceed_configured_maximums() {
        let limits =
            ViewerLimits::parse(br#"{"type":"quality","maxWidth":1281,"maxHeight":719}"#).unwrap();
        assert_eq!(limits.resolve_dimensions(3840, 2160), (1280, 718));
        assert_eq!(limits.resolve(100_000, 120), (100_000, 120));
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
        assert!(lan_at_5s >= 50_000, "LAN at 5s too slow: {lan_at_5s} kbps");
        assert!(
            lan_ceiling_s.is_some_and(|s| s <= 4),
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
        assert!(controller.decision().bitrate_kbps <= 6_500);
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
        input.at += Duration::from_millis(200);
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
    fn capped_fps_recovery_waits_for_clean_delivery_and_respects_viewer_limits() {
        let start = Instant::now();
        for (cap, max_fps, before, after) in [
            (700, 60, 15, 30),
            (2_000, 60, 30, 60),
            (4_999, 120, 60, 60),
            (5_000, 90, 60, 90),
            (5_000, 120, 60, 120),
            (5_500, 120, 60, 120),
        ] {
            let mut controller = RateController::new(cap, max_fps);
            let mut report = sample(start, 0.0);
            report.rtt = Some(Duration::from_millis(8));
            for _ in 0..20 {
                controller.observe(report);
                if controller.decision().bitrate_kbps == cap {
                    break;
                }
                report.at += Duration::from_secs(1);
            }
            assert_eq!(controller.decision().bitrate_kbps, cap);
            assert_eq!(controller.decision().fps, before);
            report.at += Duration::from_secs(1);
            report.loss_evidence = 0;
            controller.observe(report);
            assert_eq!(controller.decision().fps, before);
            report.at += Duration::from_secs(1);
            report.loss_evidence = u64::from(before);
            controller.observe(report);
            assert_eq!(controller.decision().fps, after);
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
                    3..=4 => Some(at),
                    _ => Some(at - Duration::from_secs(1)),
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

    /// RTTs in ms, 250 ms apart, from a Mac that streamed a game over an idle
    /// link. No video was lost.
    const BUSY_HOST_RTTS: [u64; 48] = [
        31, 12, 29, 10, 20, 38, 19, 32, 8, 32, 6, 9, 5, 10, 35, 36, 41, 7, 10, 20, 73, 41, 36, 8,
        31, 27, 46, 43, 7, 10, 22, 26, 19, 8, 27, 44, 54, 15, 26, 23, 13, 10, 6, 37, 27, 5, 19, 44,
    ];

    #[test]
    fn slow_pongs_from_a_busy_host_do_not_hold_the_bitrate_down() {
        // Where the recording starts decides which Pongs hit which bitrate.
        let mut total = 0.0;
        for offset in 0..BUSY_HOST_RTTS.len() {
            let now = Instant::now();
            let mut controller = RateController::new(100_000, 60);
            for tick in 0..240 {
                let at = now + PING_INTERVAL * tick as u32;
                let rate = f64::from(controller.decision().bitrate_kbps);
                controller.update_sender(rate, false, at);
                // Game frames vary in size.
                controller.update_send_peak(rate * 1.1);
                let mut input = sample(at, 0.0);
                let rtt = BUSY_HOST_RTTS[(tick + offset) % BUSY_HOST_RTTS.len()];
                input.rtt = Some(Duration::from_millis(rtt));
                controller.observe(input);
                total += rate;
            }
        }
        let mean = total / (240 * BUSY_HOST_RTTS.len()) as f64;
        println!("busy host: mean={mean:.0}kbps");
        // Before noisy Pongs were recognized: 3,700 kbps.
        assert!(mean > 30_000.0, "wasted bandwidth: {mean}");
    }

    #[test]
    fn a_draining_queue_never_proves_more_than_the_link_carries() {
        let now = Instant::now();
        let mut controller = RateController::new(50_000, 60);
        let link = 10_000.0;
        let mut queue_ms = 0.0_f64;
        for tick in 0..480 {
            let at = now + PING_INTERVAL * tick;
            let sent = f64::from(controller.decision().bitrate_kbps);
            controller.update_sender(sent, false, at);
            let mut input = sample(at, 0.0);
            input.rtt = Some(Duration::from_secs_f64((20.0 + queue_ms) / 1_000.0));
            controller.observe(input);
            if let Some((_, proven)) = controller.proven_kbps {
                assert!(proven <= link * 1.01, "tick {tick}: {proven} kbps");
            }
            let applied = f64::from(controller.decision().bitrate_kbps);
            queue_ms = (queue_ms + (applied - link) / link * 250.0).max(0.0);
        }
        assert!(controller.last_congestion_cut.is_some());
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
        assert_eq!(pacer.next_deadline(now), now + REFRESH_DELAY);
        assert_eq!(
            pacer.on_frame(now + Duration::from_millis(249), false, false),
            PaceAction::Skip
        );
        let refresh = now + REFRESH_DELAY;
        assert_eq!(pacer.on_frame(refresh, false, false), PaceAction::Encode);
        assert!(pacer.idle());
        assert_eq!(pacer.next_deadline(refresh), refresh + IDLE_KEEPALIVE);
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
        assert_eq!(pacer.next_deadline(now), now + Duration::from_millis(25));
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
        assert!(pacer.next_deadline(arrival) > arrival);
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
    fn writer_backpressure_keeps_the_last_change_until_the_next_encode_slot() {
        let start = Instant::now();
        let mut pacer = DamagePacer::new(120);
        assert_eq!(pacer.on_frame(start, true, false), PaceAction::Encode);
        let blocked = start + Duration::from_millis(2);
        pacer.defer_change(blocked);
        assert_eq!(pacer.on_frame(blocked, false, false), PaceAction::Skip);
        let due = start + DamagePacer::early(120);
        assert_eq!(pacer.next_deadline(blocked), due);
        assert_eq!(pacer.on_frame(due, false, false), PaceAction::Encode);
        assert_eq!(pacer.next_deadline(due), blocked + REFRESH_DELAY);
        assert_eq!(
            pacer.on_frame(blocked + REFRESH_DELAY, false, false),
            PaceAction::Encode
        );
        assert!(pacer.idle());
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
            PaceAction::Skip
        );
        assert_eq!(
            pacer.on_capture_frame(start + Duration::from_millis(50), true, false),
            PaceAction::Encode
        );
    }

    /// Plays `seconds` of a game on a `hz` display into a viewer that asked for
    /// `cap` frames, with capture callbacks up to `jitter_us` late. Returns the
    /// frames encoded and the longest gap between two of them.
    fn play(hz: u32, cap: u16, jitter_us: u64, seconds: u32) -> (u32, Duration) {
        play_with(DamagePacer::new(cap), hz, jitter_us, seconds)
    }

    fn play_with(mut pacer: DamagePacer, hz: u32, jitter_us: u64, seconds: u32) -> (u32, Duration) {
        let start = Instant::now();
        let mut random = 7_u64;
        let mut captures = (0..hz * seconds)
            .map(|i| {
                random = random
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                let jitter = (random >> 33) % (jitter_us + 1);
                start
                    + Duration::from_secs_f64(f64::from(i) / f64::from(hz))
                    + Duration::from_micros(jitter)
            })
            .peekable();
        let (mut count, mut last, mut longest) = (0, start, Duration::ZERO);
        let mut now = start;
        // Like the encoder thread, wake for a capture or for the pacer deadline.
        while let Some(&capture) = captures.peek() {
            let deadline = pacer.next_deadline(now);
            let fresh = count == 0 || capture <= deadline;
            now = now.max(if fresh { capture } else { deadline });
            if fresh {
                captures.next();
            }
            if pacer.on_capture_frame(now, fresh, false) == PaceAction::Encode {
                count += 1;
                longest = longest.max(now - last);
                last = now;
            }
        }
        (count, longest)
    }

    #[test]
    fn a_fast_display_does_not_exceed_the_viewer_cap() {
        for (hz, cap) in [
            (240, 120),
            (240, 60),
            (165, 120),
            (144, 120),
            (144, 60),
            (360, 120),
        ] {
            let (count, longest) = play(hz, cap, 1_500, 10);
            let wanted = u32::from(cap) * 10;
            assert!(
                (wanted * 97 / 100..=wanted + 2).contains(&count),
                "{hz} Hz with a cap of {cap} sent {count} frames"
            );
            assert!(
                longest <= DamagePacer::frame(cap) * 2,
                "{hz}/{cap}: {longest:?}"
            );
        }
    }

    #[test]
    fn a_display_at_the_cap_keeps_every_frame() {
        for hz in [30, 60, 120] {
            for steady in [false, true] {
                let pacer = DamagePacer::new(hz as u16).steady(steady);
                let (count, _) = play_with(pacer, hz, 1_500, 10);
                assert_eq!(count, hz * 10, "{hz} Hz, steady: {steady}");
            }
        }
    }

    #[test]
    fn an_uncapped_game_holds_the_cap_on_a_steady_schedule() {
        for (hz, cap) in [(450, 60), (1000, 120), (144, 60), (165, 120)] {
            let (count, longest) = play_with(DamagePacer::new(cap).steady(true), hz, 300, 20);
            let wanted = u32::from(cap) * 20;
            assert!(
                (wanted * 97 / 100..=wanted + 2).contains(&count),
                "{hz} Hz with a cap of {cap} sent {count} frames"
            );
            assert!(longest <= DamagePacer::frame(cap) * 2, "{hz}/{cap}");
        }
    }

    #[test]
    fn a_shift_moves_later_frames_once_and_stays_bounded() {
        let start = Instant::now();
        let frame = DamagePacer::frame(60);
        let mut pacer = DamagePacer::new(60).steady(true);
        pacer.shift(1_000); // Nothing is scheduled yet.
        assert_eq!(pacer.on_frame(start, true, false), PaceAction::Encode);
        pacer.defer_change(start);
        let due = pacer.next_deadline(start);
        pacer.shift(1_000);
        let later = due + Duration::from_millis(1);
        assert_eq!(pacer.next_deadline(start), later);
        assert_eq!(pacer.on_frame(later, true, false), PaceAction::Encode);
        pacer.defer_change(later);
        assert_eq!(pacer.next_deadline(later), later + frame);
        pacer.shift(-1_000);
        assert_eq!(pacer.next_deadline(later), due + frame);
        pacer.shift(i64::MIN);
        assert_eq!(
            pacer.next_deadline(later),
            due + frame - DamagePacer::early(60) / 4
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
            let window_ms = if rtt.is_some() { 620 } else { 300 };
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
            let at = start + Duration::from_secs(3) + Duration::from_millis(window * 300);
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
        /// Calm scenes that use half the bitrate budget, then heavy ones that
        /// use all of it. The encoder cannot save up the unused budget.
        GameScenes,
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
                Self::GameScenes => {
                    let scene = if frame % 900 < 720 { 0.55 } else { 1.0 };
                    scene * [0.7, 1.1, 0.8, 1.3, 1.0, 1.1][frame as usize % 6]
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
        /// Taken from a real session: 11 Mbps, 51ms RTT and about 200ms of
        /// router buffer, with the default 100 Mbps ceiling.
        SlowHomeUplink,
        /// The same link with a computer that is too busy to answer in time.
        SlowHomeUplinkBusyHost,
        /// A nearby 35 Mbps link whose router drops video before the RTT grows.
        SmallRouterBuffer,
        /// A laptop that leaves Wi-Fi range for a minute and comes back.
        OutOfWifiRange,
        /// Taken from a real session: a fast link that stops for 50 to 200 ms
        /// every few seconds, then carries on. Nothing gets lost.
        WifiStalls,
        /// Taken from a real session: a fast link that drops to 30 Mbps for a
        /// second, loses frames, then is as fast as before.
        WifiDips,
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
                Self::SlowHomeUplink | Self::SlowHomeUplinkBusyHost => 11_000.0,
                Self::WifiStalls => {
                    const STALLS: [(u64, u64); 9] = [
                        (21_000, 110),
                        (28_000, 60),
                        (41_000, 50),
                        (54_000, 80),
                        (54_250, 90),
                        (69_000, 130),
                        (83_000, 60),
                        (96_000, 200),
                        (108_000, 80),
                    ];
                    if STALLS
                        .iter()
                        .any(|(from, length)| (*from..from + length).contains(&ms))
                    {
                        0.001
                    } else {
                        300_000.0
                    }
                }
                Self::SmallRouterBuffer => 35_000.0,
                Self::OutOfWifiRange if (20_000..80_000).contains(&ms) => 1_000.0,
                Self::OutOfWifiRange => 300_000.0,
                Self::WifiDips => {
                    if [22_000, 54_000, 97_000]
                        .iter()
                        .any(|from| (*from..from + 1_000).contains(&ms))
                    {
                        30_000.0
                    } else {
                        300_000.0
                    }
                }
                _ => 40_000.0,
            }
        }

        fn base_rtt_ms(self) -> u64 {
            match self {
                Self::CleanGigabitLan => 1,
                Self::WifiStalls | Self::WifiDips => 5,
                Self::SmallRouterBuffer => 8,
                Self::OutOfWifiRange => 5,
                Self::CellularContention | Self::CellularFluctuating => 60,
                Self::Bufferbloat => 80,
                Self::SlowHomeUplink | Self::SlowHomeUplinkBusyHost => 51,
                _ => 25,
            }
        }

        fn ceiling_kbps(self) -> u32 {
            match self {
                Self::CleanGigabitLan => 50_000,
                Self::WifiTransientLoss | Self::CellularFluctuating => 30_000,
                Self::Bufferbloat => 8_000,
                Self::SlowHomeUplink
                | Self::SlowHomeUplinkBusyHost
                | Self::WifiStalls
                | Self::WifiDips
                | Self::SmallRouterBuffer
                | Self::OutOfWifiRange => 100_000,
                _ => 20_000,
            }
        }

        fn initial_rate_kbps(self) -> Option<u32> {
            match self {
                Self::CleanGigabitLan
                | Self::SlowHomeUplink
                | Self::SlowHomeUplinkBusyHost
                | Self::WifiStalls
                | Self::WifiDips
                | Self::SmallRouterBuffer
                | Self::OutOfWifiRange => None,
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

        fn duration_ms(self) -> u64 {
            match self {
                Self::SlowHomeUplink
                | Self::SlowHomeUplinkBusyHost
                | Self::SmallRouterBuffer
                | Self::OutOfWifiRange => 300_000,
                Self::WifiStalls | Self::WifiDips => 120_000,
                _ => 60_000,
            }
        }

        fn buffer_kbits(self) -> f64 {
            match self {
                Self::SlowHomeUplink | Self::SlowHomeUplinkBusyHost | Self::SmallRouterBuffer => {
                    2_200.0
                }
                Self::WifiStalls => 40_000.0,
                _ => 3_200.0,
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
                    assert!(recovered >= trough * 2, "no recovery by 30s: {recovered}");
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
    fn benchmark_game_on_a_slow_home_uplink_keeps_the_queue_short() {
        let metrics = closed_loop_video(LinkScenario::SlowHomeUplink, Workload::GameScenes);
        let mut queues: Vec<f64> = metrics.timeline.iter().map(|sample| sample.3).collect();
        queues.sort_by(f64::total_cmp);
        let p95 = queues[queues.len() * 95 / 100];
        let over_50 =
            queues.iter().filter(|queue| **queue > 50.0).count() as f64 / queues.len() as f64;
        let mean = metrics
            .timeline
            .iter()
            .skip(200)
            .map(|s| f64::from(s.1))
            .sum::<f64>()
            / (metrics.timeline.len() - 200) as f64;
        println!(
            "game on slow uplink: queue p50={:.0}ms p95={p95:.0}ms max={:.0}ms, over 50ms {:.0}% of the time, mean target={mean:.0}kbps, lost={}",
            queues[queues.len() / 2],
            queues[queues.len() - 1],
            over_50 * 100.0,
            metrics.total_lost,
        );
        // Before link estimates: p95 192ms, over 50ms 15% of the time, 857 lost.
        assert!(p95 < 60.0, "standing queue adds input delay: {p95}ms");
        assert!(over_50 < 0.06, "queue too often: {over_50}");
        assert!(metrics.total_lost < 150, "lost {}", metrics.total_lost);
        assert!(mean > 9_500.0, "wasted bandwidth: {mean}");
    }

    #[test]
    fn short_wifi_stalls_do_not_hold_the_bitrate_down() {
        let metrics = closed_loop_video(LinkScenario::WifiStalls, Workload::Gaming);
        let after_start: Vec<u32> = metrics
            .timeline
            .iter()
            .filter(|sample| sample.0 >= 15_000)
            .map(|sample| sample.1)
            .collect();
        let mean =
            after_start.iter().map(|kbps| f64::from(*kbps)).sum::<f64>() / after_start.len() as f64;
        let full = after_start.iter().filter(|kbps| **kbps >= 99_000).count() as f64
            / after_start.len() as f64;
        // Without the undo: mean 95,300 kbps, at full bitrate 61% of the time.
        assert!(mean > 97_000.0, "wasted bandwidth: {mean}");
        assert!(full > 0.75, "at full bitrate only {full}");
        assert_eq!(metrics.total_lost, 0);
    }

    #[test]
    fn a_short_wifi_dip_does_not_hold_the_bitrate_down() {
        let metrics = closed_loop_video(LinkScenario::WifiDips, Workload::Gaming);
        let after_start: Vec<u32> = metrics
            .timeline
            .iter()
            .filter(|sample| sample.0 >= 15_000)
            .map(|sample| sample.1)
            .collect();
        let mean =
            after_start.iter().map(|kbps| f64::from(*kbps)).sum::<f64>() / after_start.len() as f64;
        let full = after_start.iter().filter(|kbps| **kbps >= 99_000).count() as f64
            / after_start.len() as f64;
        // Before retrying at once: mean 86,500 kbps, at full bitrate 44% of the time.
        assert!(mean > 89_000.0, "wasted bandwidth: {mean}");
        assert!(full > 0.7, "at full bitrate only {full}");
    }

    #[test]
    fn a_small_router_buffer_does_not_overflow_again_and_again() {
        // Key frames hit the link at other moments in each run.
        let (mut lost, mut mean) = (0, 0.0);
        for first_frame in [0, 111, 257, 433] {
            let metrics = closed_loop_video_from(
                LinkScenario::SmallRouterBuffer,
                Workload::Gaming,
                first_frame,
            );
            lost += metrics.total_lost / 4;
            mean += metrics.timeline.iter().map(|s| f64::from(s.1)).sum::<f64>()
                / metrics.timeline.len() as f64
                / 4.0;
        }
        println!("small router buffer: lost={lost} mean target={mean:.0}kbps");
        // Before overflows were remembered: 990 lost, mean 27,100 kbps.
        assert!(lost < 300, "lost {lost}");
        assert!(mean > 29_000.0, "wasted bandwidth: {mean}");
    }

    #[test]
    fn the_bitrate_returns_soon_after_coming_back_into_wifi_range() {
        for first_frame in [0, 111, 257, 433] {
            let metrics =
                closed_loop_video_from(LinkScenario::OutOfWifiRange, Workload::Gaming, first_frame);
            let full = metrics
                .timeline
                .iter()
                .find(|sample| sample.0 >= 80_000 && sample.1 >= 99_000)
                .map(|sample| (sample.0 - 80_000) / 1_000)
                .expect("never returned to the full bitrate");
            println!(
                "back in Wi-Fi range: full bitrate after {full}s, lost {}",
                metrics.total_lost
            );
            // It took 78 to 89 s while the old limit was kept.
            assert!(full < 50, "full bitrate after {full}s");
        }
    }

    #[test]
    fn a_busy_host_on_a_slow_link_keeps_the_queue_short() {
        let metrics = closed_loop_video(LinkScenario::SlowHomeUplinkBusyHost, Workload::GameScenes);
        let mut queues: Vec<f64> = metrics.timeline.iter().map(|sample| sample.3).collect();
        queues.sort_by(f64::total_cmp);
        let p95 = queues[queues.len() * 95 / 100];
        let mean = metrics.timeline.iter().map(|s| f64::from(s.1)).sum::<f64>()
            / metrics.timeline.len() as f64;
        println!("busy host on slow uplink: queue p95={p95:.0}ms mean target={mean:.0}kbps");
        assert!(p95 < 75.0, "standing queue adds input delay: {p95}ms");
        assert!(mean > 8_000.0, "wasted bandwidth: {mean}");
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
        closed_loop_video_from(scenario, workload, 0)
    }

    fn closed_loop_video_from(
        scenario: LinkScenario,
        workload: Workload,
        first_frame: u64,
    ) -> LinkMetrics {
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
        let mut frame_index = first_frame;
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
        for ms in 0..scenario.duration_ms() {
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
                let admitted = if queue_kbits + packet <= scenario.buffer_kbits() {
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
                let half_seconds = send_window.make_contiguous().windows(5);
                controller.update_send_peak(
                    half_seconds
                        .map(|kbits| kbits.iter().sum::<f64>())
                        .fold(0.0, f64::max)
                        * 2.0,
                );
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
                let (_, mut rtt_ms) = pongs.pop_front().unwrap();
                if scenario == LinkScenario::SlowHomeUplinkBusyHost {
                    rtt_ms += BUSY_HOST_RTTS[(ms / 250) as usize % BUSY_HOST_RTTS.len()] - 5;
                }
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
}
