//! Ownership and recovery rules shared by Windows GPU encoding and its tests.

use std::time::{Duration, Instant};

/// A timed-out encoder can retain its immediate-context lock. Capture and CPU
/// readback must never use that context, including on later frames.
pub(crate) fn isolated_gpu_device<T>(
    capture: &std::sync::Arc<T>,
    shareable: bool,
    create: impl FnOnce() -> anyhow::Result<std::sync::Arc<T>>,
) -> anyhow::Result<std::sync::Arc<T>> {
    anyhow::ensure!(
        shareable,
        "GPU encoder input requires a shared capture texture"
    );
    let encoder = create()?;
    anyhow::ensure!(
        !std::sync::Arc::ptr_eq(capture, &encoder),
        "GPU encoder requires an independent D3D11 device"
    );
    Ok(encoder)
}

pub(crate) struct SurfacePool<T> {
    surfaces: Vec<T>,
    capacity: usize,
}

impl<T: Clone> SurfacePool<T> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            surfaces: Vec::new(),
            capacity,
        }
    }

    /// Inspect ownership before cloning. A submitted sample, its buffer, or an
    /// encoder-held texture reference must prevent reuse, even after output arrives.
    pub(crate) fn acquire<E>(
        &mut self,
        is_unshared: impl Fn(&T) -> bool,
        create: impl FnOnce() -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        if let Some(surface) = self.surfaces.iter().find(|surface| is_unshared(surface)) {
            return Ok(Some(surface.clone()));
        }
        if self.surfaces.len() == self.capacity {
            return Ok(None);
        }
        let surface = create()?;
        self.surfaces.push(surface.clone());
        Ok(Some(surface))
    }
}

pub(crate) struct DeviceRecovery<K> {
    lost_device: Option<K>,
}

impl<K> Default for DeviceRecovery<K> {
    fn default() -> Self {
        Self { lost_device: None }
    }
}

impl<K: PartialEq> DeviceRecovery<K> {
    pub(crate) fn record_loss(&mut self, device: K) {
        self.lost_device = Some(device);
    }

    /// Keep dropping cached frames until capture supplies a replacement device.
    pub(crate) fn accepts(&mut self, device: &K) -> bool {
        if self.lost_device.as_ref() == Some(device) {
            return false;
        }
        self.lost_device = None;
        true
    }
}

/// What an asynchronous hardware encoder reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EncoderEvent {
    NeedInput,
    HaveOutput,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputEvent {
    Ready,
    /// The encoder accepts more input and has not finished a frame yet.
    NotYet,
    /// The encoder neither finished a frame nor asked for input.
    TimedOut,
}

/// Waits for the next finished frame. An encoder that can start another frame
/// says so while it still works on this one, so a request for input does not
/// mean that the output needs more input. Once input is possible, wait until
/// `yield_at` and then let the caller continue.
///
/// Every request permits exactly one input, so count them all.
pub(crate) fn wait_for_encoder_output<E>(
    input_requests: &mut u32,
    may_yield: bool,
    yield_at: Instant,
    deadline: Instant,
    mut next_event: impl FnMut(Instant) -> Result<Option<EncoderEvent>, E>,
) -> Result<OutputEvent, E> {
    loop {
        let yields = may_yield && *input_requests > 0;
        let until = if yields {
            yield_at.min(deadline)
        } else {
            deadline
        };
        match next_event(until)? {
            Some(EncoderEvent::HaveOutput) => return Ok(OutputEvent::Ready),
            Some(EncoderEvent::NeedInput) => *input_requests += 1,
            Some(EncoderEvent::Other) => {}
            None if yields => return Ok(OutputEvent::NotYet),
            None => return Ok(OutputEvent::TimedOut),
        }
    }
}

/// Limits how long to wait for a frame from an encoder that already accepts the
/// next one. One frame interval costs no frame rate. An encoder that needs more
/// time, or that really holds frames back until more input arrives, stops being
/// waited for after a few misses and is only tried again now and then.
#[derive(Default)]
pub(crate) struct OutputPatience {
    misses: u32,
    skip: u32,
    backoff: u32,
    /// The wait for the newest submitted frame.
    current: Option<Wait>,
}

struct Wait {
    until: Instant,
    patient: bool,
}

impl OutputPatience {
    const MISSES: u32 = 3;
    const FIRST_BACKOFF: u32 = 120;
    const MAX_BACKOFF: u32 = 3_840;
    /// An event that is already queued still needs a moment to arrive.
    const POLL: Duration = Duration::from_millis(1);

    /// Call once per submitted frame. Returns when to stop waiting for it.
    /// `started` includes color conversion, so the whole encode call stays
    /// within one frame interval.
    pub(crate) fn submitted(
        &mut self,
        started: Instant,
        interval: Duration,
        now: Instant,
    ) -> Instant {
        let patient = self.skip == 0;
        self.skip = self.skip.saturating_sub(1);
        let poll = now + Self::POLL;
        let until = if patient {
            (started + interval).max(poll)
        } else {
            poll
        };
        self.current = Some(Wait { until, patient });
        until
    }

    /// Returns when to stop waiting for a frame submitted earlier.
    pub(crate) fn resume(&self, now: Instant) -> Instant {
        let poll = now + Self::POLL;
        self.current
            .as_ref()
            .map_or(poll, |wait| wait.until.max(poll))
    }

    /// Records the end of a wait. Frames come out in order, so the newest one
    /// is still due while the encoder holds any.
    pub(crate) fn received(&mut self, output: bool, still_buffered: bool) {
        if output && still_buffered {
            return;
        }
        if !self.current.take().is_some_and(|wait| wait.patient) {
            return;
        }
        if output {
            *self = Self::default();
            return;
        }
        self.misses += 1;
        if self.misses >= Self::MISSES {
            self.backoff = (self.backoff * 2).clamp(Self::FIRST_BACKOFF, Self::MAX_BACKOFF);
            self.skip = self.backoff;
            // A single miss is enough after the first pause.
            self.misses = Self::MISSES - 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::sync::Arc;

    fn acquire(pool: &mut SurfacePool<Arc<()>>) -> Option<Arc<()>> {
        pool.acquire::<Infallible>(
            |surface| Arc::strong_count(surface) == 1,
            || Ok(Arc::new(())),
        )
        .unwrap()
    }

    #[test]
    fn pool_growth_and_encoder_references_prevent_early_reuse() {
        let mut pool = SurfacePool::new(2);
        let sample = acquire(&mut pool).unwrap();
        let buffer = sample.clone();
        let texture = sample.clone();
        let second = acquire(&mut pool).unwrap();
        assert!(!Arc::ptr_eq(&sample, &second));
        assert!(acquire(&mut pool).is_none());
        drop(sample);
        assert!(acquire(&mut pool).is_none());
        drop(buffer);
        assert!(acquire(&mut pool).is_none());
        let first_address = Arc::as_ptr(&texture);
        drop(texture);
        let reused = acquire(&mut pool).unwrap();
        assert_eq!(Arc::as_ptr(&reused), first_address);
        assert!(!Arc::ptr_eq(&reused, &second));
    }

    #[test]
    fn recovery_drops_stale_frames_and_accepts_replacement_devices() {
        let mut recovery = DeviceRecovery::default();
        assert!(recovery.accepts(&1));
        recovery.record_loss(1);
        for _ in 0..10 {
            assert!(!recovery.accepts(&1));
        }
        assert!(recovery.accepts(&2));
        assert!(recovery.accepts(&2));
        recovery.record_loss(2);
        assert!(!recovery.accepts(&2));
        assert!(recovery.accepts(&3));
    }

    #[test]
    fn gpu_input_requires_shareable_pixels_and_an_independent_device() {
        let capture = Arc::new(());
        assert!(
            isolated_gpu_device(&capture, false, || panic!(
                "non-shareable input created a device"
            ))
            .is_err()
        );
        assert!(
            isolated_gpu_device(&capture, true, || anyhow::bail!("device creation failed"))
                .is_err()
        );
        assert!(isolated_gpu_device(&capture, true, || Ok(capture.clone())).is_err());
        let independent = Arc::new(());
        let chosen = isolated_gpu_device(&capture, true, || Ok(independent.clone())).unwrap();
        assert!(Arc::ptr_eq(&chosen, &independent));
    }

    const FRAME: Duration = Duration::from_nanos(16_666_667);

    /// An asynchronous encoder on a virtual clock. It asks for the next frame
    /// right after it accepts one and finishes frames in order.
    struct FakeEncoder {
        now: Instant,
        busy_until: Instant,
        events: std::collections::VecDeque<(Instant, EncoderEvent)>,
        requests: u32,
        /// Submission times of frames that have not come out yet.
        inside: std::collections::VecDeque<Instant>,
        /// Frames that stay inside until newer input arrives.
        held: usize,
        held_encode: std::collections::VecDeque<Duration>,
        patience: OutputPatience,
        /// Frames that finished while the encoder refused input.
        ready: std::collections::VecDeque<Instant>,
        patient: bool,
    }

    impl FakeEncoder {
        fn new(held: usize, patient: bool) -> Self {
            let now = Instant::now();
            Self {
                now,
                busy_until: now,
                events: [(now, EncoderEvent::NeedInput)].into(),
                requests: 0,
                inside: Default::default(),
                held,
                held_encode: Default::default(),
                patience: OutputPatience::default(),
                ready: Default::default(),
                patient,
            }
        }

        /// Returns the capture time of the frame that came out, if any.
        fn receive(&mut self, yield_at: Instant, deadline: Instant) -> Option<Instant> {
            if let Some(source) = self.ready.pop_front() {
                return Some(source);
            }
            let (events, now) = (&mut self.events, &mut self.now);
            let may_yield = self.inside.len() < 4;
            let result = wait_for_encoder_output::<Infallible>(
                &mut self.requests,
                may_yield,
                yield_at,
                deadline,
                |until| {
                    let until = until.max(*now);
                    if events.front().is_some_and(|(at, _)| *at <= until) {
                        let (at, event) = events.pop_front().unwrap();
                        *now = at.max(*now);
                        return Ok(Some(event));
                    }
                    *now = until;
                    Ok(None)
                },
            )
            .unwrap();
            (result == OutputEvent::Ready).then(|| self.inside.pop_front().unwrap())
        }

        fn encode(&mut self, captured: Instant, encode: Duration) -> Option<Instant> {
            let started = self.now;
            while self.requests == 0 {
                let (at, event) = self.events.pop_front().expect("input is never refused");
                self.now = at.max(self.now);
                if event == EncoderEvent::NeedInput {
                    self.requests += 1;
                } else {
                    self.ready.push_back(self.inside.pop_front().unwrap());
                }
            }
            self.requests -= 1;
            self.inside.push_back(captured);
            self.events.push_back((self.now, EncoderEvent::NeedInput));
            self.held_encode.push_back(encode);
            if self.held_encode.len() > self.held {
                let encode = self.held_encode.pop_front().unwrap();
                self.busy_until = self.busy_until.max(self.now) + encode;
                self.events
                    .push_back((self.busy_until, EncoderEvent::HaveOutput));
            }
            self.events.make_contiguous().sort_by_key(|(at, _)| *at);
            if !self.patient {
                return self.receive(self.now, self.now + FRAME * 30);
            }
            let until = self.patience.submitted(started, FRAME, self.now);
            let output = self.receive(until, self.now + FRAME * 30);
            self.patience
                .received(output.is_some(), !self.inside.is_empty());
            output
        }

        fn finish(&mut self) -> Option<Instant> {
            if !self.patient || self.inside.is_empty() && self.ready.is_empty() {
                return None;
            }
            let until = self.patience.resume(self.now);
            let output = self.receive(until, until);
            self.patience
                .received(output.is_some(), !self.inside.is_empty());
            output
        }
    }

    /// Sends 60 fps motion through the encoder. Returns capture-to-output
    /// delays, and the longest time that one frame held up the capture loop.
    fn stream(
        encoder: &mut FakeEncoder,
        frames: u32,
        encode: impl Fn(u32) -> Duration,
    ) -> (Vec<Duration>, Duration) {
        let start = encoder.now;
        let mut delays = Vec::new();
        let mut longest = Duration::ZERO;
        for index in 0..frames {
            let captured = start + FRAME * index;
            encoder.now = encoder.now.max(captured);
            let began = encoder.now;
            if let Some(source) = encoder.encode(captured, encode(index)) {
                delays.push(encoder.now - source);
                while let Some(source) = encoder.finish() {
                    delays.push(encoder.now - source);
                }
            }
            longest = longest.max(encoder.now - began);
        }
        (delays, longest)
    }

    fn percentile(delays: &mut [Duration], percent: usize) -> Duration {
        delays.sort();
        delays[(delays.len() - 1) * percent / 100]
    }

    /// 3 to 9 ms per frame, with a game that delays every 90th one to 24 ms.
    fn gaming(index: u32) -> Duration {
        if index % 90 == 89 {
            return Duration::from_millis(24);
        }
        Duration::from_micros(3_000 + u64::from(index.wrapping_mul(2_654_435_761) >> 16) % 6_000)
    }

    #[test]
    fn steady_scrolling_leaves_the_encoder_without_waiting_for_the_next_frame() {
        // Text scrolling takes 3 to 5 ms per frame on a quiet GPU.
        let scroll = |index: u32| Duration::from_micros(3_000 + u64::from(index * 37 % 2_000));
        let [old, new] = [false, true].map(|patient| {
            let mut encoder = FakeEncoder::new(0, patient);
            let (mut delays, _) = stream(&mut encoder, 600, scroll);
            [50, 99].map(|p| percentile(&mut delays, p))
        });
        println!("simulated scrolling p50/p99: {old:?} -> {new:?}");
        assert!(old[0] >= FRAME - Duration::from_micros(1));
        assert!(new[1] <= Duration::from_millis(5));
    }

    #[test]
    fn a_frame_does_not_wait_inside_an_encoder_that_accepts_input_early() {
        let mut results = Vec::new();
        for patient in [false, true] {
            let mut encoder = FakeEncoder::new(0, patient);
            let (mut delays, longest) = stream(&mut encoder, 1_800, gaming);
            let result = [50, 95, 99].map(|p| percentile(&mut delays, p));
            println!("simulated gaming, patient={patient}: {result:?}, longest wait {longest:?}");
            results.push((result, longest, delays.len()));
        }
        let (old, new) = (&results[0], &results[1]);
        // Before, each finished frame came out with a later one, and one slow
        // frame added another frame of delay for the rest of the stream.
        assert!(old.0[0] >= FRAME);
        assert!(new.0[0] < Duration::from_millis(7));
        assert!(new.0[1] < Duration::from_millis(10));
        // One slow frame must not leave the stream a frame behind.
        assert!(new.0[2] < old.0[2] + FRAME / 2);
        assert!(new.1 <= FRAME + Duration::from_millis(1));
        assert!(new.2 >= old.2);
    }

    #[test]
    fn a_slow_or_buffering_encoder_soon_stops_being_waited_for() {
        // Nothing helps an encoder that needs 25 ms per frame, or one that holds
        // two frames until newer input arrives. Neither may slow down capture.
        for (held, encode) in [(0, 25), (2, 4)] {
            let mut encoder = FakeEncoder::new(held, true);
            let mut waits = 0;
            for index in 0..6_000_u32 {
                let captured = encoder.now;
                // The slow encoder accepts at most two frames at a time.
                if encoder.inside.len() > held + 1 {
                    encoder.now = encoder.now.max(encoder.busy_until);
                }
                let before = encoder.now;
                encoder.encode(captured, Duration::from_millis(encode));
                waits += u32::from(encoder.now - before > FRAME / 2);
                encoder.finish();
                assert!(encoder.now - before <= FRAME * 2, "frame {index}");
                encoder.now = encoder.now.max(captured + FRAME);
            }
            println!("simulated held={held} encode={encode} ms: {waits} long waits in 6000 frames");
            assert!(waits < 60, "{waits}");
        }
    }

    #[test]
    fn every_input_request_is_kept_and_allows_one_frame() {
        let now = Instant::now();
        let mut requests = 0;
        let mut events = [
            EncoderEvent::NeedInput,
            EncoderEvent::Other,
            EncoderEvent::NeedInput,
            EncoderEvent::HaveOutput,
        ]
        .into_iter();
        let mut next = |_| Ok::<_, Infallible>(events.next());
        let wait = |requests: &mut u32, may_yield, next: &mut dyn FnMut(_) -> _| {
            wait_for_encoder_output(requests, may_yield, now, now, next).unwrap()
        };
        assert_eq!(wait(&mut requests, true, &mut next), OutputEvent::Ready);
        assert_eq!(requests, 2);
        assert_eq!(wait(&mut requests, true, &mut next), OutputEvent::NotYet);
        // A full encoder must finish a frame before it gets more input.
        assert_eq!(wait(&mut requests, false, &mut next), OutputEvent::TimedOut);
    }
}
