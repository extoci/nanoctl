//! Windows loopback input-latency benchmark using realistic gaming-shaped input
//! and video traffic. This is intentionally an ignored test: it moves the real
//! cursor and injects real keys/buttons on the host running it.
//!
//! Run with:
//! `cargo test --release --features media input_benchmark -- --ignored --nocapture --test-threads=1`

use serde::Serialize;
use std::time::Duration;

#[derive(Clone, Debug, Serialize)]
struct Summary {
    attempted: usize,
    succeeded: usize,
    timed_out: usize,
    mean_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
}

#[derive(Default)]
struct Measurements {
    attempted: usize,
    timed_out: usize,
    samples: Vec<Duration>,
}

impl Measurements {
    fn record(&mut self, latency: Option<Duration>) {
        self.attempted += 1;
        if let Some(latency) = latency {
            self.samples.push(latency);
        } else {
            self.timed_out += 1;
        }
    }

    /// Record a timeout as a lower-bound latency sample. A packet missing at
    /// the deadline took at least that long (and may have been dropped), so
    /// the cap penalizes loss without claiming a percentile benefit.
    #[cfg_attr(not(all(target_os = "windows", feature = "media")), allow(dead_code))]
    fn record_capped(&mut self, latency: Option<Duration>, timeout: Duration) {
        self.attempted += 1;
        if latency.is_none() {
            self.timed_out += 1;
        }
        self.samples.push(latency.unwrap_or(timeout));
    }

    fn summary(&self) -> anyhow::Result<Summary> {
        // Missing more than 10% of probes makes latency percentiles misleading.
        anyhow::ensure!(!self.samples.is_empty(), "input probe produced no samples");
        anyhow::ensure!(
            self.samples.len() >= self.attempted - self.attempted / 10,
            "insufficient input probe coverage: {}/{} succeeded",
            self.samples.len(),
            self.attempted
        );
        let mut samples_ms: Vec<f64> = self
            .samples
            .iter()
            .map(|sample| sample.as_secs_f64() * 1_000.0)
            .collect();
        samples_ms.sort_by(f64::total_cmp);
        let pick = |p: f64| samples_ms[((samples_ms.len() - 1) as f64 * p).ceil() as usize];
        Ok(Summary {
            attempted: self.attempted,
            succeeded: self.attempted - self.timed_out,
            timed_out: self.timed_out,
            mean_ms: samples_ms.iter().sum::<f64>() / samples_ms.len() as f64,
            p50_ms: pick(0.50),
            p95_ms: pick(0.95),
            p99_ms: pick(0.99),
            max_ms: samples_ms[samples_ms.len() - 1],
        })
    }
}

// Counters cover measured key/click phases only. Warmup and teardown cannot
// satisfy a workload gate. Keep this independent of Win32 for negative controls.
#[cfg_attr(not(all(target_os = "windows", feature = "media")), allow(dead_code))]
mod workload {
    use super::*;
    #[derive(Default)]
    pub(super) struct Sends(std::sync::Mutex<[u64; 3]>);

    impl Sends {
        pub fn snapshot(&self) -> [u64; 3] {
            *self.0.lock().unwrap()
        }
        pub fn record(&self, delivered: bool) {
            let mut counts = self.0.lock().unwrap();
            counts[0] += 1;
            counts[if delivered { 1 } else { 2 }] += 1;
        }
    }

    // Delivered counts successful local UDP sends. Applied counts backend log
    // updates for gamepads, or observed Raw Input events for background wheel.
    #[derive(Debug, Serialize)]
    pub(super) struct Phase {
        pub seconds: f64,
        pub configured_hz: f64,
        pub minimum_applied_hz: f64,
        pub attempted: u64,
        pub delivered: u64,
        pub failed: u64,
        pub applied: u64,
        pub attempted_hz: f64,
        pub delivered_hz: f64,
        pub applied_hz: f64,
        pub complete: bool,
    }

    impl Phase {
        pub fn measured(
            start: [u64; 3],
            end: [u64; 3],
            applied: u64,
            elapsed: Duration,
            configured_hz: f64,
        ) -> Self {
            let [attempted, delivered, failed] = std::array::from_fn(|i| end[i] - start[i]);
            let seconds = elapsed.as_secs_f64();
            let minimum_applied_hz = configured_hz * 0.8;
            let applied_hz = applied as f64 / seconds;
            Self {
                seconds,
                configured_hz,
                minimum_applied_hz,
                attempted,
                delivered,
                failed,
                applied,
                attempted_hz: attempted as f64 / seconds,
                delivered_hz: delivered as f64 / seconds,
                applied_hz,
                complete: seconds > 0.0
                    && attempted > 0
                    && attempted == delivered + failed
                    && failed == 0
                    && applied > 0
                    && applied <= delivered + 1
                    && applied_hz >= minimum_applied_hz,
            }
        }
    }

    // Only the benchmark's positive LX/LY analog reports qualify. Lifecycle,
    // extended, and neutral release records are not workload updates.
    pub(super) fn gamepad_updates(contents: &str) -> u64 {
        contents
            .lines()
            .filter(|line| {
                let fields: Vec<_> = line.split_whitespace().collect();
                fields.len() == 8
                    && fields[0] == "0"
                    && fields.iter().all(|v| v.parse::<i32>().is_ok())
                    && fields[4]
                        .parse::<i32>()
                        .is_ok_and(|v| (4000..=24000).contains(&v))
                    && fields[5]
                        .parse::<i32>()
                        .is_ok_and(|v| (4000..=24000).contains(&v))
            })
            .count() as u64
    }

    pub(super) fn fresh_gamepad_log(path: &std::path::Path) -> anyhow::Result<()> {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        Ok(())
    }

    pub(super) fn gamepad_since(path: &std::path::Path, start: &str) -> anyhow::Result<u64> {
        let current = std::fs::read_to_string(path)?;
        anyhow::ensure!(
            current.starts_with(start),
            "gamepad log was replaced or truncated"
        );
        Ok(gamepad_updates(&current[start.len()..]))
    }

    pub(super) const ENCODER_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 60);

    #[derive(Serialize)]
    pub(super) struct EncoderIdentity {
        pub(super) scene: &'static str,
        pub(super) width: u32,
        pub(super) height: u32,
        pub(super) configured_fps: u16,
        pub(super) bitrate_kbps: u32,
        pub(super) codec: &'static str,
        pub(super) latency_mode: &'static str,
        pub(super) pixel_format: &'static str,
    }

    pub(super) const ENCODER_IDENTITY: EncoderIdentity = EncoderIdentity {
        scene: "tiles-pan-sprites-v1",
        width: 1920,
        height: 1080,
        configured_fps: 60,
        bitrate_kbps: 25_000,
        codec: "h264",
        latency_mode: "responsiveness",
        pixel_format: "rgba",
    };

    #[derive(Clone, Debug, Default, Serialize)]
    pub(super) struct BackendHistory {
        segments: Vec<BackendSegment>,
        transitions: usize,
        mixed: bool,
    }

    #[derive(Clone, Debug, Serialize)]
    struct BackendSegment {
        backend: &'static str,
        attempted: u64,
        nonempty_frames: u64,
        empty_outputs: u64,
        failed: u64,
    }

    impl BackendHistory {
        fn record(&mut self, backends: &[&'static str], output: Result<usize, ()>) {
            for (index, &backend) in backends.iter().enumerate() {
                if self
                    .segments
                    .last()
                    .is_none_or(|last| last.backend != backend)
                {
                    self.segments.push(BackendSegment {
                        backend,
                        attempted: 0,
                        nonempty_frames: 0,
                        empty_outputs: 0,
                        failed: 0,
                    });
                }
                let segment = self.segments.last_mut().unwrap();
                segment.attempted += 1;
                // Earlier attempts failed inside the encoder, even if the
                // fallback succeeded and the outer encode call returned Ok.
                match if index + 1 == backends.len() {
                    output
                } else {
                    Err(())
                } {
                    Ok(0) => segment.empty_outputs += 1,
                    Ok(_) => segment.nonempty_frames += 1,
                    Err(()) => segment.failed += 1,
                }
            }
            self.transitions = self.segments.len().saturating_sub(1);
            self.mixed = self.transitions > 0;
        }

        pub fn label(&self) -> &'static str {
            if self.mixed {
                "mixed"
            } else {
                self.final_backend()
            }
        }

        pub fn final_backend(&self) -> &'static str {
            self.segments
                .last()
                .map_or("uninitialized", |last| last.backend)
        }
    }

    #[derive(Debug, Serialize)]
    pub(super) struct EncoderPhase {
        pub seconds: f64,
        pub configured_fps: u64,
        pub expected_frames: u64,
        pub attempted: u64,
        pub nonempty_frames: u64,
        pub empty_outputs: u64,
        pub failed: u64,
        pub bytes: u64,
        pub nonempty_fps: f64,
        pub missed_deadlines: u64,
        pub max_progress_gap_ms: f64,
        pub complete: bool,
        pub backend_history: BackendHistory,
        #[serde(skip)]
        started: std::time::Instant,
        #[serde(skip)]
        last_progress: std::time::Instant,
    }

    #[derive(Default)]
    pub(super) struct EncoderProgress(std::sync::Mutex<EncoderState>);

    #[derive(Default)]
    struct EncoderState {
        phase: Option<EncoderPhase>,
        backends: BackendHistory,
    }

    impl EncoderProgress {
        pub fn begin_phase(&self, now: std::time::Instant) {
            self.0.lock().unwrap().phase = Some(EncoderPhase {
                seconds: 0.0,
                configured_fps: 60,
                expected_frames: 0,
                attempted: 0,
                nonempty_frames: 0,
                empty_outputs: 0,
                failed: 0,
                bytes: 0,
                nonempty_fps: 0.0,
                missed_deadlines: 0,
                max_progress_gap_ms: 0.0,
                complete: false,
                backend_history: BackendHistory::default(),
                started: now,
                last_progress: now,
            });
        }
        pub fn attempt(&self, now: std::time::Instant) {
            if let Some(phase) = self.0.lock().unwrap().phase.as_mut()
                && now >= phase.started
            {
                phase.attempted += 1;
            }
        }
        pub fn record(
            &self,
            started: std::time::Instant,
            finished: std::time::Instant,
            output: Result<usize, ()>,
        ) {
            self.record_with_backends(started, finished, output, &[]);
        }

        pub fn backend_history(&self) -> BackendHistory {
            self.0.lock().unwrap().backends.clone()
        }

        pub fn record_with_backends(
            &self,
            started: std::time::Instant,
            finished: std::time::Instant,
            output: Result<usize, ()>,
            backends: &[&'static str],
        ) {
            let mut state = self.0.lock().unwrap();
            state.backends.record(backends, output);
            if let Some(phase) = state.phase.as_mut()
                && started >= phase.started
            {
                phase.backend_history.record(backends, output);
                if finished.duration_since(started) > ENCODER_INTERVAL {
                    phase.missed_deadlines += 1;
                }
                match output {
                    Ok(0) => phase.empty_outputs += 1,
                    Ok(bytes) => {
                        phase.nonempty_frames += 1;
                        phase.bytes += bytes as u64;
                        phase.max_progress_gap_ms = phase.max_progress_gap_ms.max(
                            finished.duration_since(phase.last_progress).as_secs_f64() * 1000.0,
                        );
                        phase.last_progress = finished;
                    }
                    Err(()) => phase.failed += 1,
                }
            }
        }
        pub fn end_phase(&self, now: std::time::Instant) -> EncoderPhase {
            let mut phase = self
                .0
                .lock()
                .unwrap()
                .phase
                .take()
                .expect("encoder phase started");
            phase.seconds = now.duration_since(phase.started).as_secs_f64();
            phase.expected_frames = (phase.seconds * phase.configured_fps as f64).floor() as u64;
            phase.nonempty_fps = phase.nonempty_frames as f64 / phase.seconds;
            phase.max_progress_gap_ms = phase
                .max_progress_gap_ms
                .max(now.duration_since(phase.last_progress).as_secs_f64() * 1000.0);
            // This proves at least 45 fps for a 60 fps target, not sustained
            // 60 fps. Require no errors or stalled tail as well.
            // Skip/deadline counts remain in the report for cross-run comparison.
            phase.complete = phase.seconds > 0.0
                && phase.nonempty_frames > 0
                && phase.nonempty_fps >= phase.configured_fps as f64 * 0.75
                && phase.failed == 0
                && phase.max_progress_gap_ms <= 100.0;
            phase
        }
    }

    // Native encoders cannot be cancelled inside an encode call. Signal first,
    // then allow at most three seconds to exit. If native code hangs, stop this
    // test process so a detached encoder cannot contaminate later tests.
    pub(super) struct NativeLoad {
        pub stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<anyhow::Result<()>>>,
    }
    impl NativeLoad {
        pub fn new(
            stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
            thread: std::thread::JoinHandle<anyhow::Result<()>>,
        ) -> Self {
            Self {
                stop,
                thread: Some(thread),
            }
        }
        pub fn finish(&mut self) -> anyhow::Result<()> {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            let Some(thread) = self.thread.take() else {
                return Ok(());
            };
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while !thread.is_finished() {
                if std::time::Instant::now() >= deadline {
                    eprintln!("encoder shutdown exceeded three seconds; aborting test process");
                    std::process::abort();
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            thread
                .join()
                .map_err(|_| anyhow::anyhow!("encoder load thread panicked"))?
        }
    }
    impl Drop for NativeLoad {
        fn drop(&mut self) {
            if let Err(error) = self.finish() {
                eprintln!("encoder shutdown failed: {error}");
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn encoder_requires_nonempty_sustained_output_in_each_phase() {
            let progress = EncoderProgress::default();
            let start = std::time::Instant::now();
            for output in [Ok(0), Ok(1024), Err(())] {
                progress.begin_phase(start);
                progress.attempt(start);
                progress.record(start, start + Duration::from_millis(100), output);
                let phase = progress.end_phase(start + Duration::from_secs(2));
                assert!(!phase.complete);
                assert_eq!(phase.attempted, 1);
                assert_eq!(phase.missed_deadlines, 1);
                assert_eq!(phase.empty_outputs, u64::from(output == Ok(0)));
                assert_eq!(phase.failed, u64::from(output.is_err()));
            }
            progress.begin_phase(start);
            for index in 0..60 {
                let frame = start + Duration::from_nanos(index * 1_000_000_000 / 60);
                progress.attempt(frame);
                progress.record(frame, frame + Duration::from_millis(1), Ok(1024));
            }
            let phase = progress.end_phase(start + Duration::from_secs(1));
            assert!(phase.complete);
            assert_eq!(phase.nonempty_frames, 60);
            assert_eq!(phase.bytes, 60 * 1024);

            for (frames, should_complete) in [(45_u64, true), (44_u64, false)] {
                progress.begin_phase(start);
                for index in 0..frames {
                    let frame = start + Duration::from_nanos(index * 1_000_000_000 / frames);
                    progress.attempt(frame);
                    progress.record(frame, frame + Duration::from_millis(20), Ok(1024));
                }
                let phase = progress.end_phase(start + Duration::from_secs(1));
                assert_eq!(phase.complete, should_complete);
                assert_eq!(phase.nonempty_frames, frames);
                assert_eq!(phase.missed_deadlines, frames);
            }

            // Rounding expected_frames down must not certify less than 45 fps.
            progress.begin_phase(start);
            for index in 0..45 {
                let frame = start + Duration::from_nanos(index * 1_000_000_000 / 45);
                progress.attempt(frame);
                progress.record(frame, frame + Duration::from_millis(1), Ok(1024));
            }
            let phase = progress.end_phase(start + Duration::from_millis(1010));
            assert!(phase.nonempty_fps < 45.0);
            assert!(!phase.complete);

            // Warmup completions cannot validate a new phase, nor can a loaded
            // phase borrow progress from the preceding key phase.
            progress.begin_phase(start + Duration::from_secs(1));
            progress.record(start, start + Duration::from_secs(1), Ok(1024));
            let stalled = progress.end_phase(start + Duration::from_secs(2));
            assert!(!stalled.complete);
            assert_eq!(stalled.nonempty_frames, 0);
            assert_eq!(stalled.max_progress_gap_ms, 1000.0);
        }

        #[test]
        fn backend_history_keeps_hidden_failures_and_excludes_warmup_from_phases() {
            let progress = EncoderProgress::default();
            let start = std::time::Instant::now();
            progress.record_with_backends(start, start, Ok(100), &["hardware-a"]);
            progress.begin_phase(start + Duration::from_secs(1));
            // A warmup encode that finishes after begin_phase is still warmup.
            progress.record_with_backends(
                start,
                start + Duration::from_secs(1),
                Ok(100),
                &["hardware-a"],
            );
            let frame = start + Duration::from_secs(1);
            progress.attempt(frame);
            progress.record_with_backends(
                frame,
                frame + Duration::from_millis(1),
                Ok(100),
                &["hardware-a", "hardware-b", "software-openh264"],
            );
            let phase = progress.end_phase(frame + Duration::from_millis(16));
            assert_eq!(phase.failed, 0);
            assert_eq!(phase.nonempty_frames, 1);
            assert_eq!(phase.backend_history.label(), "mixed");
            assert_eq!(phase.backend_history.transitions, 2);
            assert_eq!(phase.backend_history.segments[0].failed, 1);
            assert_eq!(phase.backend_history.segments[0].attempted, 1);
            assert_eq!(phase.backend_history.segments[1].failed, 1);
            assert_eq!(phase.backend_history.segments[2].nonempty_frames, 1);
            assert_eq!(progress.backend_history().segments[0].attempted, 3);

            progress.begin_phase(frame + Duration::from_secs(1));
            let next = frame + Duration::from_secs(1);
            progress.attempt(next);
            progress.record_with_backends(next, next, Ok(100), &["software-openh264"]);
            let phase = progress.end_phase(next + Duration::from_millis(16));
            assert!(!phase.backend_history.mixed);
            assert_eq!(phase.backend_history.final_backend(), "software-openh264");
            assert_eq!(phase.backend_history.segments.len(), 1);
            let retained = serde_json::to_value(progress.backend_history()).unwrap();
            assert_eq!(retained["mixed"], true);
            assert_eq!(retained["segments"][0]["failed"], 1);
        }

        #[test]
        fn native_load_signals_and_joins_on_success_error_and_cancel() {
            use std::sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            };
            for cancel in [false, true] {
                let stop = Arc::new(AtomicBool::new(false));
                let observed_stop = stop.clone();
                let thread = std::thread::spawn(move || {
                    while !observed_stop.load(Ordering::Acquire) {
                        std::thread::yield_now();
                    }
                    Ok(())
                });
                let mut owner = NativeLoad::new(stop.clone(), thread);
                if cancel {
                    drop(owner);
                } else {
                    owner.finish().unwrap();
                }
                assert!(stop.load(Ordering::Acquire));
            }
            let stop = Arc::new(AtomicBool::new(false));
            let thread = std::thread::spawn(|| anyhow::bail!("encode failed"));
            let mut owner = NativeLoad::new(stop.clone(), thread);
            assert!(
                owner
                    .finish()
                    .unwrap_err()
                    .to_string()
                    .contains("encode failed")
            );
            assert!(stop.load(Ordering::Acquire));
        }

        #[test]
        fn gamepad_log_must_be_fresh_and_checked() {
            let temp = tempfile::tempdir().unwrap();
            // A directory cannot be removed as a log file. Do not ignore that error.
            assert!(fresh_gamepad_log(temp.path()).is_err());
            let path = temp.path().join("gamepad.log");
            let stale = "0 0 0 0 14000 15000 0 0\n".repeat(100);
            std::fs::write(&path, &stale).unwrap();
            assert_eq!(gamepad_since(&path, &stale).unwrap(), 0);
            fresh_gamepad_log(&path).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
            assert!(gamepad_since(&path, &stale).is_err());
        }

        #[test]
        fn stale_and_lifecycle_records_cannot_validate_disabled_gamepad_load() {
            let update = "0 0 0 0 14000 15000 0 0\n";
            let stale = update.repeat(100);
            let mut current = stale.clone();
            current.push_str("0 attached\n0 detached\n0 extended state\n0 0 0 0 0 0 0 0\n");
            assert_eq!(gamepad_updates(&current[stale.len()..]), 0);
            let disabled = Phase::measured([0; 3], [0; 3], 0, Duration::from_secs(2), 120.0);
            assert!(!disabled.complete);
            let undelivered =
                Phase::measured([0; 3], [240, 0, 240], 0, Duration::from_secs(2), 120.0);
            assert!(!undelivered.complete);
            let active = Phase::measured(
                [10, 10, 0],
                [250, 250, 0],
                239,
                Duration::from_secs(2),
                120.0,
            );
            assert!(active.complete);
        }
    }
}

const WS_DEADLINE: Duration = Duration::from_secs(3);

// Keep correlation independent of Win32 so packet and timeout handling can be
// tested without injecting input. This module is used only by the benchmark.
#[cfg_attr(not(all(target_os = "windows", feature = "media")), allow(dead_code))]
mod raw_input_probe {
    use std::time::{Duration, Instant};

    #[derive(Clone, Copy)]
    pub(super) enum Packet {
        Other,
        Mouse {
            relative: bool,
            buttons: u16,
            delta: (i32, i32),
            // Raw vertical/horizontal wheel deltas in Windows wheel units.
            wheel: (i32, i32),
        },
        Key {
            vkey: u16,
            down: bool,
        },
    }

    struct Pending {
        delta: (i16, i16),
        started: Instant,
        timeout: Duration,
        latency: Option<Duration>,
    }

    pub(super) struct RawInputProbe {
        next_sample: i16,
        pending: Option<Pending>,
        aborted: bool,
    }

    impl RawInputProbe {
        pub(super) const fn new() -> Self {
            Self {
                next_sample: 0,
                pending: None,
                aborted: false,
            }
        }

        pub(super) fn begin(&mut self, started: Instant, timeout: Duration) -> Option<(i16, i16)> {
            if self.aborted || self.pending.is_some() {
                return None;
            }
            // Never reuse a delta, including across idle/video scenarios. These
            // values cannot match the background aim stream, which is +/-18.
            // Production SendInput carries these deltas without a custom marker.
            let delta = (
                1024_i16.checked_add(self.next_sample)?,
                (-2048_i16).checked_sub(self.next_sample)?,
            );
            self.next_sample = self.next_sample.checked_add(1)?;
            self.pending = Some(Pending {
                delta,
                started,
                timeout,
                latency: None,
            });
            Some(delta)
        }

        pub(super) fn observe(&mut self, packet: Packet, received: Instant) {
            let Packet::Mouse {
                relative: true,
                buttons: 0,
                delta,
                ..
            } = packet
            else {
                return;
            };
            if let Some(pending) = &mut self.pending
                && delta == (i32::from(pending.delta.0), i32::from(pending.delta.1))
                && let Some(latency) = received.checked_duration_since(pending.started)
                && latency < pending.timeout
                && pending.latency.is_none()
            {
                pending.latency = Some(latency);
            }
        }

        pub(super) fn ready(&self) -> bool {
            self.pending.as_ref().is_some_and(|p| p.latency.is_some())
        }

        pub(super) fn finish(&mut self) -> Option<Duration> {
            let latency = self.pending.take().and_then(|p| p.latency);
            // A timeout ends this run. There is no sleep-based queue barrier and
            // no next sample that a delayed injection could accidentally satisfy.
            self.aborted |= latency.is_none();
            latency
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn mouse(delta: (i16, i16)) -> Packet {
            Packet::Mouse {
                relative: true,
                buttons: 0,
                delta: (i32::from(delta.0), i32::from(delta.1)),
                wheel: (0, 0),
            }
        }

        #[test]
        fn only_current_relative_motion_completes_a_probe() {
            let mut probe = RawInputProbe::new();
            let started = Instant::now();
            let delta = probe.begin(started, Duration::from_millis(100)).unwrap();
            let received = started + Duration::from_millis(2);
            for packet in [
                Packet::Other,
                mouse((delta.0 + 1, delta.1)),
                mouse((delta.0, delta.1 + 1)),
                mouse((18, -18)),
                Packet::Mouse {
                    relative: false,
                    buttons: 0,
                    delta: (i32::from(delta.0), i32::from(delta.1)),
                    wheel: (0, 0),
                },
            ] {
                probe.observe(packet, received);
                assert!(!probe.ready());
            }
            // Button down/up, vertical wheel and horizontal wheel must not
            // complete a probe, even if the same packet contains its delta.
            for buttons in [0x0001, 0x0002, 0x0400, 0x0800] {
                probe.observe(
                    Packet::Mouse {
                        relative: true,
                        buttons,
                        delta: (i32::from(delta.0), i32::from(delta.1)),
                        wheel: (0, 0),
                    },
                    received,
                );
                assert!(!probe.ready());
            }
            probe.observe(mouse(delta), started - Duration::from_millis(1));
            assert!(!probe.ready());
            probe.observe(mouse(delta), received);
            assert_eq!(probe.finish(), Some(Duration::from_millis(2)));

            let next = probe.begin(received, Duration::from_millis(100)).unwrap();
            assert_ne!(delta, next);
            probe.observe(mouse(delta), received);
            assert!(!probe.ready());
            probe.observe(mouse(next), received + Duration::from_millis(1));
            assert_eq!(probe.finish(), Some(Duration::from_millis(1)));
        }

        #[test]
        fn timeout_aborts_instead_of_accepting_a_late_sample() {
            let mut probe = RawInputProbe::new();
            let started = Instant::now();
            let timeout = Duration::from_millis(100);
            let delta = probe.begin(started, timeout).unwrap();
            probe.observe(mouse(delta), started + timeout);
            assert!(!probe.ready());
            assert_eq!(probe.finish(), None);
            probe.observe(mouse(delta), started + timeout + Duration::from_millis(1));
            assert!(!probe.ready());
            assert!(probe.begin(started + timeout, timeout).is_none());
        }
    }
}

// Wheel probes are independent from relative-motion probes so a wheel packet
// carrying no movement can still be correlated exactly by its raw wheel delta.
#[cfg_attr(not(all(target_os = "windows", feature = "media")), allow(dead_code))]
mod wheel_input_probe {
    use std::time::{Duration, Instant};

    struct Pending {
        units: i32,
        started: Instant,
        timeout: Duration,
        latency: Option<Duration>,
    }

    pub(super) struct WheelInputProbe {
        next_sample: i32,
        background_applied: u64,
        pending: Option<Pending>,
    }

    impl WheelInputProbe {
        pub(super) const fn new() -> Self {
            Self {
                next_sample: 0,
                background_applied: 0,
                pending: None,
            }
        }

        pub(super) fn begin(&mut self, started: Instant, timeout: Duration) -> Option<i32> {
            if self.pending.is_some() {
                return None;
            }
            // Negative because raw vertical wheel input is up-positive. The
            // sequence is globally unique across idle/video scenarios, so a
            // late packet can never satisfy a later probe after a timeout.
            let units = (-240_i32).checked_sub(self.next_sample.checked_mul(12)?)?;
            self.next_sample = self.next_sample.checked_add(1)?;
            self.pending = Some(Pending {
                units,
                started,
                timeout,
                latency: None,
            });
            Some(units)
        }

        pub(super) fn observe(&mut self, wheel: (i32, i32), buttons: u16, received: Instant) {
            if buttons & 0x0400 == 0 || buttons & 0x0800 != 0 {
                return;
            }
            if wheel == (-120, 0) {
                self.background_applied += 1;
            }
            if let Some(pending) = &mut self.pending
                && wheel.0 == pending.units
                && let Some(latency) = received.checked_duration_since(pending.started)
                && latency < pending.timeout
                && pending.latency.is_none()
            {
                pending.latency = Some(latency);
            }
        }

        pub(super) fn background_applied(&self) -> u64 {
            self.background_applied
        }

        pub(super) fn ready(&self) -> bool {
            self.pending.as_ref().is_some_and(|p| p.latency.is_some())
        }

        pub(super) fn finish(&mut self) -> Option<Duration> {
            self.pending.take().and_then(|p| p.latency)
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::udp_transport::input_benchmark::workload::Phase;
        #[test]
        fn isolated_probes_do_not_prove_background_wheel_load() {
            let mut probe = WheelInputProbe::new();
            let start = Instant::now();
            for _ in 0..32 {
                let units = probe.begin(start, Duration::from_millis(100)).unwrap();
                probe.observe((units, 0), 0x0400, start + Duration::from_millis(1));
                assert!(probe.finish().is_some());
            }
            assert_eq!(probe.background_applied(), 0);
            assert!(
                !Phase::measured(
                    [0; 3],
                    [0; 3],
                    probe.background_applied(),
                    Duration::from_secs(2),
                    30.0
                )
                .complete
            );
            for _ in 0..60 {
                probe.observe((-120, 0), 0x0400, start);
            }
            assert!(
                Phase::measured(
                    [0; 3],
                    [60, 60, 0],
                    probe.background_applied(),
                    Duration::from_secs(2),
                    30.0
                )
                .complete
            );
            assert!(
                !Phase::measured([0; 3], [60, 60, 0], 10, Duration::from_secs(2), 30.0).complete
            );
        }
    }
}

#[cfg_attr(not(all(target_os = "windows", feature = "media")), allow(dead_code))]
async fn read_ws_frame<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
) -> anyhow::Result<(u8, Vec<u8>)> {
    use tokio::io::AsyncReadExt;
    tokio::time::timeout(WS_DEADLINE, async {
        let mut header = [0; 2];
        reader.read_exact(&mut header).await?;
        anyhow::ensure!(
            header[0] & 0xf0 == 0x80,
            "fragmented or extended WebSocket frame unsupported"
        );
        anyhow::ensure!(header[1] & 0x80 == 0, "server frame must not be masked");
        let opcode = header[0] & 0x0f;
        anyhow::ensure!(
            matches!(opcode, 1 | 2 | 8 | 9 | 10),
            "unsupported WebSocket opcode"
        );
        let len = match header[1] {
            126 => u64::from(reader.read_u16().await?),
            127 => reader.read_u64().await?,
            n => u64::from(n),
        };
        anyhow::ensure!(len <= 1024 * 1024, "WebSocket frame exceeds 1 MiB");
        anyhow::ensure!(
            opcode < 8 || len <= 125,
            "oversized WebSocket control frame"
        );
        let mut payload = vec![0; len as usize];
        reader.read_exact(&mut payload).await?;
        Ok((opcode, payload))
    })
    .await?
}

#[cfg(all(target_os = "windows", feature = "media"))]
mod windows {
    use super::super::*;
    use super::raw_input_probe::{Packet as RawPacket, RawInputProbe};
    use super::wheel_input_probe::WheelInputProbe;
    use super::*;
    use ::windows::Win32::Foundation::{
        HANDLE, HWND, LPARAM, LRESULT, RECT, WAIT_FAILED, WAIT_OBJECT_0, WPARAM,
    };
    use ::windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use ::windows::Win32::System::Threading::WaitForSingleObject;
    use ::windows::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, MOUSE_MOVE_RELATIVE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
        RID_INPUT, RIDEV_INPUTSINK, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE, RegisterRawInputDevices,
    };
    use ::windows::Win32::UI::WindowsAndMessaging::{
        ClipCursor, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG,
        MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostQuitMessage,
        QS_ALLINPUT, RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, WM_CLOSE,
        WM_DESTROY, WM_INPUT, WM_QUIT, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP,
    };
    use std::os::windows::io::AsRawHandle;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    static WS_CLIENT_TIMING: [[std::sync::atomic::AtomicU64; 5]; 2] =
        [const { [const { std::sync::atomic::AtomicU64::new(0) }; 5] }; 2];
    static DIRECT_DISPATCH_STATS: [std::sync::atomic::AtomicU64; 6] =
        [const { std::sync::atomic::AtomicU64::new(0) }; 6];

    const VK_LBUTTON: i32 = 0x01;
    const VK_W: i32 = 0x57;
    const VK_A: i32 = 0x41;
    const VK_S: i32 = 0x53;
    const VK_D: i32 = 0x44;
    const SM_CXSCREEN: i32 = 0;
    const SM_CYSCREEN: i32 = 1;
    static RAW_INPUT_PROBE: Mutex<RawInputProbe> = Mutex::new(RawInputProbe::new());
    static WHEEL_INPUT_PROBE: Mutex<WheelInputProbe> = Mutex::new(WheelInputProbe::new());

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetCursorPos(point: *mut Point) -> i32;
        fn SetCursorPos(x: i32, y: i32) -> i32;
        fn GetAsyncKeyState(key: i32) -> i16;
        fn GetSystemMetrics(index: i32) -> i32;
    }

    #[derive(Serialize)]
    struct ScenarioReport {
        pointer_udp_ms: Vec<f64>,
        key_down_host_queue_ms: Vec<f64>,
        key_up_host_queue_ms: Vec<f64>,
        mouse_down_host_queue_ms: Vec<f64>,
        mouse_up_host_queue_ms: Vec<f64>,
        isolated_relative_raw_input_udp_ms: Vec<f64>,
        wheel_host_queue_ms: Vec<f64>,
        wheel_phases: std::collections::BTreeMap<String, workload::Phase>,
        gamepad_reports: u64,
        gamepad_phases: std::collections::BTreeMap<String, workload::Phase>,
        encoder_frames: u64,
        encoder_bytes: u64,
        encoder_enabled: bool,
        encoder_identity: Option<workload::EncoderIdentity>,
        encoder_backend: String,
        encoder_requested_backend: &'static str,
        encoder_final_backend: &'static str,
        encoder_backend_history: workload::BackendHistory,
        encoder_workload: String,
        encoder_phases: std::collections::BTreeMap<String, workload::EncoderPhase>,
    }

    #[derive(Serialize)]
    struct BenchmarkReport {
        schema_version: u32,
        workload: &'static str,
        video: &'static str,
        summaries: std::collections::BTreeMap<String, Summary>,
        scenarios: std::collections::BTreeMap<String, ScenarioReport>,
    }

    fn encode_absolute_move(x: f64, y: f64) -> Vec<u8> {
        let x = (x.clamp(0.0, 1.0) * 65535.0).round() as u16;
        let y = (y.clamp(0.0, 1.0) * 65535.0).round() as u16;
        vec![1, x as u8, (x >> 8) as u8, y as u8, (y >> 8) as u8]
    }

    fn encode_relative_move(dx: i16, dy: i16) -> Vec<u8> {
        let x = dx.to_le_bytes();
        let y = dy.to_le_bytes();
        vec![14, x[0], x[1], y[0], y[1]]
    }

    fn encode_gamepad_full(sequence: u8, lx: i16, ly: i16) -> Vec<u8> {
        let mut out = vec![2, sequence, 1, 0, 0, 0, 0];
        for axis in [lx, ly, 0, 0] {
            out.extend_from_slice(&axis.to_le_bytes());
        }
        out.push(0);
        out
    }

    fn encode_gamepad_sparse_axes(sequence: u8, lx: i16, ly: i16) -> Vec<u8> {
        assert!(lx != 0 && ly != 0, "sparse gamepad axes omit zero fields");
        let mut out = vec![12, sequence, 1, 8 | 16];
        out.extend_from_slice(&lx.to_le_bytes());
        out.extend_from_slice(&ly.to_le_bytes());
        out
    }

    fn encode_key_ex(code: &str, key: &str, down: bool) -> Vec<u8> {
        let code = code.as_bytes();
        let key = key.as_bytes();
        assert!(code.len() <= 255 && key.len() <= 255);
        let mut out = vec![13, u8::from(!down), code.len() as u8, key.len() as u8];
        out.extend_from_slice(code);
        out.extend_from_slice(key);
        out
    }

    fn encode_mouse_button(down: bool, x: f64, y: f64, at_current: bool) -> Vec<u8> {
        let xu = (x.clamp(0.0, 1.0) * 65535.0).round() as u16;
        let yu = (y.clamp(0.0, 1.0) * 65535.0).round() as u16;
        vec![
            3,
            if down { 0 } else { 0x80 } | (u8::from(at_current) * 0x40),
            xu as u8,
            (xu >> 8) as u8,
            yu as u8,
            (yu >> 8) as u8,
        ]
    }

    fn compact_f64(value: f64) -> Vec<u8> {
        let mut bytes = value.to_be_bytes().to_vec();
        while bytes.last() == Some(&0) {
            bytes.pop();
        }
        bytes
    }

    fn encode_wheel_relative(dx: f64, dy: f64) -> Vec<u8> {
        let xb = compact_f64(dx);
        let yb = compact_f64(dy);
        let mut out = vec![4, 0, 0, 0, 0, (xb.len() | (yb.len() << 4)) as u8];
        out.extend(xb);
        out.extend(yb);
        out.push(0x40);
        out
    }

    // Lock-free log of the latest raw-input key/button event per virtual key
    // and direction, as nanoseconds since KEY_EVENT_EPOCH. Spin-polling
    // GetAsyncKeyState in the observer thread measurably inflates the SendInput
    // syscall cost under observation, so key probes must be event-driven.
    static KEY_EVENT_LOG: [std::sync::atomic::AtomicU64; 512] =
        [const { std::sync::atomic::AtomicU64::new(0) }; 512];
    static KEY_EVENT_EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

    fn key_event_epoch() -> &'static Instant {
        KEY_EVENT_EPOCH.get_or_init(Instant::now)
    }

    fn log_key_event(vk: i32, down: bool, at: Instant) {
        if !(0..256).contains(&vk) {
            return;
        }
        let nanos = at.saturating_duration_since(*key_event_epoch()).as_nanos() as u64;
        KEY_EVENT_LOG[(vk as usize) * 2 + usize::from(down)]
            .store(nanos.max(1), AtomicOrdering::Release);
    }

    fn key_event_since(vk: i32, down: bool, started: Instant) -> bool {
        if !(0..256).contains(&vk) {
            return false;
        }
        let stored = KEY_EVENT_LOG[(vk as usize) * 2 + usize::from(down)]
            .load(AtomicOrdering::Acquire);
        if stored == 0 {
            return false;
        }
        let start = started
            .saturating_duration_since(*key_event_epoch())
            .as_nanos() as u64;
        stored >= start
    }

    fn cursor_pos() -> Point {
        let mut point = Point::default();
        unsafe { GetCursorPos(&mut point) };
        point
    }

    fn read_raw_packet(lparam: LPARAM) -> RawPacket {
        // RAWINPUT provides the required alignment. A fixed buffer is enough
        // for a mouse packet; larger HID packets fail the read and are ignored.
        let mut packet = RAWINPUT::default();
        let mut size = size_of::<RAWINPUT>() as u32;
        let copied = unsafe {
            GetRawInputData(
                HRAWINPUT(lparam.0 as *mut std::ffi::c_void),
                RID_INPUT,
                Some((&mut packet as *mut RAWINPUT).cast()),
                &mut size,
                size_of::<RAWINPUTHEADER>() as u32,
            )
        };
        if copied == u32::MAX || packet.header.dwSize != copied {
            return RawPacket::Other;
        }
        if packet.header.dwType == RIM_TYPEKEYBOARD.0 {
            let needed = (size_of::<RAWINPUTHEADER>()
                + size_of::<::windows::Win32::UI::Input::RAWKEYBOARD>())
                as u32;
            if copied < needed {
                return RawPacket::Other;
            }
            // Read the union only after checking its type and complete size.
            // RI_KEY_BREAK (0x01) marks a release; anything else is a press.
            let keyboard = unsafe { packet.data.keyboard };
            return RawPacket::Key {
                vkey: keyboard.VKey,
                down: keyboard.Flags & 0x01 == 0,
            };
        }
        if packet.header.dwType != RIM_TYPEMOUSE.0 || copied != size_of::<RAWINPUT>() as u32 {
            return RawPacket::Other;
        }
        // Read the union only after checking its type and complete mouse size.
        let mouse = unsafe { packet.data.mouse };
        let buttons = unsafe { mouse.Anonymous.Anonymous.usButtonFlags };
        let button_data = unsafe { mouse.Anonymous.Anonymous.usButtonData } as i16 as i32;
        RawPacket::Mouse {
            relative: mouse.usFlags == MOUSE_MOVE_RELATIVE,
            buttons,
            delta: (mouse.lLastX, mouse.lLastY),
            wheel: (
                if buttons & 0x0400 != 0 {
                    button_data
                } else {
                    0
                },
                if buttons & 0x0800 != 0 {
                    button_data
                } else {
                    0
                },
            ),
        }
    }

    unsafe extern "system" fn benchmark_window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == WM_INPUT {
            let packet = read_raw_packet(lparam);
            let received = Instant::now();
            match &packet {
                RawPacket::Key { vkey, down } => {
                    log_key_event(i32::from(*vkey), *down, received);
                }
                RawPacket::Mouse { buttons, .. } => {
                    for (flag_down, flag_up, vk) in [
                        (0x0001_u16, 0x0002_u16, 0x01_i32),
                        (0x0004, 0x0008, 0x02),
                        (0x0010, 0x0020, 0x04),
                    ] {
                        if buttons & flag_down != 0 {
                            log_key_event(vk, true, received);
                        }
                        if buttons & flag_up != 0 {
                            log_key_event(vk, false, received);
                        }
                    }
                }
                RawPacket::Other => {}
            }
            RAW_INPUT_PROBE.lock().unwrap().observe(packet, received);
            if let RawPacket::Mouse { buttons, wheel, .. } = packet {
                WHEEL_INPUT_PROBE
                    .lock()
                    .unwrap()
                    .observe(wheel, buttons, received);
            }
        }
        if message == WM_CLOSE || message == WM_DESTROY {
            // The owner destroys the window after its message loop exits.
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }

    const WINDOW_DEADLINE: Duration = Duration::from_secs(5);

    fn pump_window_messages(shutdown: &AtomicBool) -> windows_core::Result<()> {
        let mut message = MSG::default();
        while !shutdown.load(AtomicOrdering::Acquire) {
            if unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                if message.message == WM_QUIT {
                    break;
                }
                unsafe {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            } else {
                // The timeout observes shutdown even when the message queue is
                // full or no close message can be posted. Idle waits do not spin.
                let result = unsafe {
                    MsgWaitForMultipleObjectsEx(None, 50, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                };
                if result == WAIT_FAILED {
                    return Err(windows_core::Error::from_thread());
                }
            }
        }
        Ok(())
    }

    struct OwnerWindow(HWND);

    impl Drop for OwnerWindow {
        fn drop(&mut self) {
            if let Err(error) = unsafe { DestroyWindow(self.0) } {
                eprintln!("cannot destroy benchmark window: {error}");
            }
        }
    }

    /// A small no-activate window gives injected clicks a stable, lightweight
    /// recipient instead of accidentally activating whatever happened to be
    /// under the cursor on the benchmark machine. Clipping the cursor models a
    /// pointer-locked game and keeps relative aim inside that recipient.
    struct BenchmarkWindow {
        clip: RECT,
        center: Point,
        shutdown: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl BenchmarkWindow {
        fn start() -> anyhow::Result<Self> {
            let (ready, created) = std::sync::mpsc::channel::<Result<(RECT, Point), String>>();
            let shutdown = Arc::new(AtomicBool::new(false));
            let stopped = shutdown.clone();
            let thread = std::thread::Builder::new()
                .name("nanoctl-input-bench-window".into())
                .spawn(move || {
                    let created_window = unsafe {
                        (|| -> windows_core::Result<(HWND, RECT, Point)> {
                            let instance = GetModuleHandleW(None)?;
                            let class_name = ::windows::core::w!("nanoctl-input-benchmark-window");
                            let class = WNDCLASSW {
                                lpfnWndProc: Some(benchmark_window_proc),
                                hInstance: instance.into(),
                                lpszClassName: class_name,
                                ..Default::default()
                            };
                            // The class can already exist when scenarios run twice in one process.
                            let _ = RegisterClassW(&class);
                            let (screen_width, screen_height) = primary_size();
                            let width = 400.min(screen_width.max(1));
                            let height = 300.min(screen_height.max(1));
                            let left = ((screen_width - width) / 2).max(0);
                            let top = ((screen_height - height) / 2).max(0);
                            let hwnd = CreateWindowExW(
                                WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                                class_name,
                                ::windows::core::w!("nanoctl input benchmark"),
                                WS_POPUP,
                                left,
                                top,
                                width,
                                height,
                                None,
                                None,
                                Some(instance.into()),
                                None,
                            )?;
                            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                            let clip = RECT {
                                left,
                                top,
                                right: left + width,
                                bottom: top + height,
                            };
                            let center = Point {
                                x: left + width / 2,
                                y: top + height / 2,
                            };
                            Ok((hwnd, clip, center))
                        })()
                    };
                    match created_window {
                        Ok((hwnd, clip, center)) => {
                            let _window = OwnerWindow(hwnd);
                            let raw_mouse = RAWINPUTDEVICE {
                                usUsagePage: 0x01,
                                usUsage: 0x02,
                                dwFlags: RIDEV_INPUTSINK,
                                hwndTarget: hwnd,
                            };
                            let raw_keyboard = RAWINPUTDEVICE {
                                usUsagePage: 0x01,
                                usUsage: 0x06,
                                dwFlags: RIDEV_INPUTSINK,
                                hwndTarget: hwnd,
                            };
                            if let Err(error) = unsafe {
                                RegisterRawInputDevices(
                                    &[raw_mouse, raw_keyboard],
                                    size_of::<RAWINPUTDEVICE>() as u32,
                                )
                            } {
                                let _ = ready.send(Err(error.to_string()));
                                return;
                            }
                            if ready.send(Ok((clip, center))).is_ok()
                                && let Err(error) = pump_window_messages(&stopped)
                            {
                                eprintln!("benchmark window message wait failed: {error}");
                            }
                        }
                        Err(error) => {
                            let _ = ready.send(Err(error.to_string()));
                        }
                    }
                })?;
            // Own the thread before waiting for startup. Every error path must
            // signal shutdown and join it, including startup timeout.
            let mut owner = Self {
                clip: RECT::default(),
                center: Point::default(),
                shutdown,
                thread: Some(thread),
            };
            let (clip, center) = created
                .recv_timeout(WINDOW_DEADLINE)
                .map_err(|error| anyhow::anyhow!("benchmark window thread stopped: {error}"))?
                .map_err(|error| {
                    anyhow::anyhow!("cannot create benchmark input window: {error}")
                })?;
            owner.clip = clip;
            owner.center = center;
            Ok(owner)
        }
    }

    impl Drop for BenchmarkWindow {
        fn drop(&mut self) {
            self.shutdown.store(true, AtomicOrdering::Release);
            if let Some(thread) = self.thread.take() {
                let result = unsafe {
                    WaitForSingleObject(
                        HANDLE(thread.as_raw_handle()),
                        WINDOW_DEADLINE.as_millis() as u32,
                    )
                };
                if result != WAIT_OBJECT_0 {
                    // A stuck native call cannot be cancelled safely. Do not
                    // detach a thread that still owns a visible window.
                    eprintln!("benchmark window shutdown failed: {result:?}");
                    std::process::abort();
                }
                if thread.join().is_err() {
                    eprintln!("benchmark window thread panicked");
                }
            }
        }
    }

    #[test]
    fn window_shutdown_does_not_require_a_message_queue_slot() {
        use ::windows::Win32::System::Threading::GetCurrentThreadId;
        use ::windows::Win32::UI::WindowsAndMessaging::{PM_NOREMOVE, PostThreadMessageW, WM_NULL};

        let shutdown = Arc::new(AtomicBool::new(false));
        let stopped = shutdown.clone();
        let (ready, created) = std::sync::mpsc::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            // Create only a message queue. This test never shows a window,
            // clips the cursor, or injects physical input.
            let mut message = MSG::default();
            let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
            ready.send(unsafe { GetCurrentThreadId() }).unwrap();
            if paused.recv_timeout(WINDOW_DEADLINE).is_ok() {
                pump_window_messages(&stopped).unwrap();
            }
        });
        let owner = BenchmarkWindow {
            clip: RECT::default(),
            center: Point::default(),
            shutdown,
            thread: Some(thread),
        };
        let thread_id = created.recv_timeout(WINDOW_DEADLINE).unwrap();
        let queue_full = (0..100_000).any(|_| unsafe {
            PostThreadMessageW(thread_id, WM_NULL, WPARAM(0), LPARAM(0)).is_err()
        });
        let close_failed =
            unsafe { PostThreadMessageW(thread_id, WM_CLOSE, WPARAM(0), LPARAM(0)).is_err() };
        resume.send(()).unwrap();
        drop(owner); // Must stop and join despite the failed close post.
        assert!(queue_full, "could not fill the window message queue");
        assert!(close_failed, "close post succeeded despite a full queue");
    }

    /// Revocation takes the input-controller lock, so no in-flight or queued
    /// injection can move the pointer after the original position is restored.
    struct ScenarioGuard {
        cursor: Point,
        window: Option<BenchmarkWindow>,
        clip_cursor: bool,
        session: Option<UdpHostSession>,
        tasks: Vec<tokio::task::JoinHandle<()>>,
        desktop_restored: bool,
        stop_signal: Arc<AtomicBool>,
        encoder_threads: Vec<workload::NativeLoad>,
    }

    impl ScenarioGuard {
        fn new() -> anyhow::Result<Self> {
            let mut cursor = Point::default();
            anyhow::ensure!(
                unsafe { GetCursorPos(&mut cursor) } != 0,
                "cannot save cursor position"
            );
            Ok(Self {
                cursor,
                window: None,
                clip_cursor: false,
                session: None,
                tasks: Vec::new(),
                encoder_threads: Vec::new(),
                stop_signal: Arc::new(AtomicBool::new(false)),
                desktop_restored: false,
            })
        }

        fn restore_desktop(&mut self) {
            if self.desktop_restored {
                return;
            }
            self.desktop_restored = true;
            if self.clip_cursor {
                let _ = unsafe { ClipCursor(None) };
            }
            if unsafe { SetCursorPos(self.cursor.x, self.cursor.y) } == 0 {
                eprintln!("cannot restore cursor position");
            }
            // Restore input state before any wait for the window owner.
            drop(self.window.take());
        }

        async fn stop(&mut self) -> anyhow::Result<()> {
            self.stop_signal.store(true, AtomicOrdering::Release);
            let mut failure = None;
            for task in &self.tasks {
                task.abort();
            }
            for task in self.tasks.drain(..) {
                match tokio::time::timeout(WS_DEADLINE, task).await {
                    Ok(Err(error)) if !error.is_cancelled() => {
                        failure = Some(anyhow::anyhow!("benchmark load panicked: {error}"))
                    }
                    Err(error) => failure = Some(error.into()),
                    _ => {}
                }
            }
            if let Some(session) = self.session.take() {
                tokio::time::timeout(WS_DEADLINE * 2, session.close()).await?;
            }
            self.restore_desktop();
            for mut thread in self.encoder_threads.drain(..) {
                if let Err(error) = thread.finish() {
                    failure = Some(error);
                }
            }
            failure.map_or(Ok(()), Err)
        }
    }

    impl Drop for ScenarioGuard {
        fn drop(&mut self) {
            self.stop_signal.store(true, AtomicOrdering::Release);
            for task in &self.tasks {
                task.abort();
            }
            // UdpHostSession::drop revokes input and aborts its workers.
            drop(self.session.take());
            self.restore_desktop();
            // Input release, cursor, and window cleanup precede bounded native waits.
            self.encoder_threads.clear();
        }
    }

    fn key_down(vk: i32) -> bool {
        (unsafe { GetAsyncKeyState(vk) } & -32768) != 0
    }

    fn primary_size() -> (i32, i32) {
        unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
    }

    fn expected_pointer(x: f64, y: f64) -> Point {
        let (width, height) = primary_size();
        Point {
            x: (x * f64::from(width - 1)).round() as i32,
            y: (y * f64::from(height - 1)).round() as i32,
        }
    }

    #[derive(Clone, Copy)]
    enum Probe {
        Cursor(Point),
        Key { vk: i32, down: bool },
        RawMouse,
        RawWheel,
    }

    impl Probe {
        fn ready(self, started: Instant) -> bool {
            match self {
                Self::Cursor(target) => {
                    let point = cursor_pos();
                    (point.x - target.x).abs() <= 2 && (point.y - target.y).abs() <= 2
                }
                // Event-driven raw-input match: one atomic load instead of a
                // hammered GetAsyncKeyState syscall in the observer loop.
                Self::Key { vk, down } => key_event_since(vk, down, started),
                Self::RawMouse => RAW_INPUT_PROBE.lock().unwrap().ready(),
                Self::RawWheel => WHEEL_INPUT_PROBE.lock().unwrap().ready(),
            }
        }
    }

    /// OS-state observer isolated from the Tokio runtime being measured. Without
    /// this thread the benchmark would mostly measure observer-task scheduling
    /// whenever synthetic video traffic keeps runtime workers busy.
    struct InputObserver {
        probes: std::sync::mpsc::Sender<(
            Probe,
            Instant,
            Duration,
            tokio::sync::oneshot::Sender<Option<Duration>>,
        )>,
    }

    impl InputObserver {
        fn start() -> Self {
            let (probes, receiver) = std::sync::mpsc::channel::<(
                Probe,
                Instant,
                Duration,
                tokio::sync::oneshot::Sender<Option<Duration>>,
            )>();
            std::thread::Builder::new()
                .name("nanoctl-input-bench-observer".into())
                .spawn(move || {
                    loop {
                        let next = receiver.try_recv();
                        let Ok((probe, started, timeout, response)) = next else {
                            if matches!(next, Err(std::sync::mpsc::TryRecvError::Disconnected)) {
                                break;
                            }
                            std::hint::spin_loop();
                            continue;
                        };
                        let result = loop {
                            if probe.ready(started) {
                                break Some(started.elapsed());
                            }
                            if started.elapsed() >= timeout {
                                break None;
                            }
                            std::hint::spin_loop();
                        };
                        let _ = response.send(result);
                    }
                })
                .unwrap();
            Self { probes }
        }

        async fn measure(
            &self,
            probe: Probe,
            started: Instant,
            timeout: Duration,
        ) -> Option<Duration> {
            let (response, result) = tokio::sync::oneshot::channel();
            self.probes.send((probe, started, timeout, response)).ok()?;
            result.await.ok().flatten()
        }
    }

    fn make_video_fragment(seq: u32, key: bool, part: u16, parts: u16, payload: usize) -> Bytes {
        let mut message = Vec::with_capacity(payload + 9);
        message.extend_from_slice(&seq.to_le_bytes());
        message.push(2 | u8::from(key));
        message.extend_from_slice(&part.to_le_bytes());
        message.extend_from_slice(&parts.to_le_bytes());
        for index in 0..payload {
            message.push(
                (index.wrapping_mul(31) ^ usize::from(part).wrapping_mul(17) ^ seq as usize) as u8,
            );
        }
        Bytes::from(message)
    }

    fn gaming_frame(seq: u32) -> (bool, Vec<Bytes>, usize) {
        let key = seq.is_multiple_of(120);
        let payload = if key {
            120_000 + (seq as usize * 13_007) % 130_000
        } else {
            20_000 + (seq as usize * 7_919) % 20_000
        };
        let parts = payload.div_ceil(UDP_VIDEO_CHUNK) as u16;
        let mut remaining = payload;
        let mut messages = Vec::with_capacity(usize::from(parts));
        for part in 0..parts {
            let chunk = remaining.min(UDP_VIDEO_CHUNK);
            remaining -= chunk;
            messages.push(make_video_fragment(seq, key, part, parts, chunk));
        }
        (key, messages, payload)
    }

    fn spawn_gaming_video_load(
        sink: Arc<UdpVideoSink>,
        stop: Arc<AtomicBool>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut seq = 0_u32;
            while !stop.load(AtomicOrdering::Acquire) {
                let frame_started = Instant::now();
                let (key, messages, payload) = gaming_frame(seq);
                seq = seq.wrapping_add(1);
                sink.start_video_frame(payload, 25_000, key);
                for message in &messages {
                    if sink.send_video(message, key).await.is_err() {
                        return;
                    }
                }
                sink.finish_video_frame();
                // The pacer already smooths datagrams to a realistic bitrate; this
                // cap preserves the 60 fps frame cadence of a game instead of
                // collapsing all frames into one continuous burst.
                let frame_interval = Duration::from_micros(16_666);
                if frame_started.elapsed() < frame_interval {
                    tokio::time::sleep(frame_interval - frame_started.elapsed()).await;
                }
            }
        })
    }

    #[derive(Clone, Copy)]
    enum BenchmarkEncoderBackend {
        Software,
        Production,
    }

    impl BenchmarkEncoderBackend {
        fn name(self) -> &'static str {
            match self {
                Self::Software => "software",
                Self::Production => "production",
            }
        }
    }

    fn benchmark_encoder_backend() -> anyhow::Result<BenchmarkEncoderBackend> {
        match std::env::var("NANOCTL_INPUT_BENCH_ENCODER_BACKEND")
            .as_deref()
            .unwrap_or("software")
        {
            "software" => Ok(BenchmarkEncoderBackend::Software),
            "production" | "auto" => Ok(BenchmarkEncoderBackend::Production),
            other => anyhow::bail!("unsupported input benchmark encoder backend {other:?}"),
        }
    }

    fn spawn_encoder_input_load(
        stop: Arc<AtomicBool>,
        frames: Arc<std::sync::atomic::AtomicU64>,
        bytes: Arc<std::sync::atomic::AtomicU64>,
        progress: Arc<workload::EncoderProgress>,
        backend: BenchmarkEncoderBackend,
    ) -> workload::NativeLoad {
        let worker_stop = stop.clone();
        let thread = std::thread::Builder::new()
            .name("nanoctl-input-bench-encoder".into())
            .spawn(move || {
                // Production streaming workers use a high-resolution timer and
                // MMCSS; the synthetic load must compete under the same
                // scheduling environment instead of measuring an artificially
                // weak encoder thread.
                #[cfg(windows)]
                let _timer_resolution = crate::media::TimerResolutionGuard::acquire();
                let _mmcss = crate::media::register_mmcss();
                const WIDTH: u32 = workload::ENCODER_IDENTITY.width;
                const HEIGHT: u32 = workload::ENCODER_IDENTITY.height;
                let width = WIDTH as usize;
                let height = HEIGHT as usize;
                let mut base = vec![0_u8; width * height * 4];
                // Deterministic game-like texture: correlated tiles, hard geometry
                // edges, smooth gradients, and sprites keep motion-estimation work
                // realistic without turning every pixel into incompressible noise.
                for y in 0..height {
                    for x in 0..width {
                        let offset = (y * width + x) * 4;
                        let tile_noise = (((x / 8) as u32).wrapping_mul(37)
                            ^ ((y / 8) as u32).wrapping_mul(91))
                            as u8;
                        let edge = u8::from(x % 64 < 2 || y % 64 < 2) * 48;
                        base[offset] = ((x / 7 + y / 3) as u8)
                            .wrapping_add(tile_noise / 3)
                            .wrapping_add(edge);
                        base[offset + 1] = ((x / 5 + y / 11) as u8)
                            .wrapping_add(tile_noise / 5)
                            .wrapping_add(edge / 2);
                        base[offset + 2] =
                            ((x / 13 + y / 17) as u8).wrapping_add(255 - tile_noise / 2);
                        base[offset + 3] = 255;
                    }
                }
                let mut frame = vec![0_u8; width * height * 4];
                let mut encoder = match backend {
                    BenchmarkEncoderBackend::Software => {
                        crate::media::EncoderBackend::software_selected(
                            false,
                            workload::ENCODER_IDENTITY.bitrate_kbps,
                            workload::ENCODER_IDENTITY.configured_fps,
                            crate::config::LatencyMode::Responsiveness,
                            (WIDTH, HEIGHT),
                        )?
                    }
                    BenchmarkEncoderBackend::Production => {
                        crate::media::EncoderBackend::production_selected(
                            workload::ENCODER_IDENTITY.bitrate_kbps,
                            workload::ENCODER_IDENTITY.configured_fps,
                            crate::config::LatencyMode::Responsiveness,
                            (WIDTH, HEIGHT),
                        )?
                    }
                };
                let frame_interval = workload::ENCODER_INTERVAL;
                let mut index = 0_u32;
                while !worker_stop.load(AtomicOrdering::Acquire) {
                    let started = Instant::now();
                    progress.attempt(started);
                    // Horizontal camera pan makes most macroblocks move every frame,
                    // while the moving sprites add localized occlusion/detail.
                    let shift = ((index as usize) * 7) % width;
                    for y in 0..height {
                        let row = y * width * 4;
                        let split = row + (width - shift) * 4;
                        let next = row + width * 4;
                        frame[row + shift * 4..next].copy_from_slice(&base[row..split]);
                        frame[row..row + shift * 4].copy_from_slice(&base[split..next]);
                    }
                    for sprite in 0..5_u32 {
                        let sx = ((index.wrapping_mul(11 + sprite * 5) + sprite * 311) as usize)
                            % (width - 180);
                        let sy = ((index.wrapping_mul(7 + sprite * 3) + sprite * 197) as usize)
                            % (height - 120);
                        for y in sy..sy + 120 {
                            for x in sx..sx + 180 {
                                let offset = (y * width + x) * 4;
                                frame[offset] = (x as u8).wrapping_add(index as u8);
                                frame[offset + 1] = (y as u8).wrapping_add(sprite as u8 * 31);
                                frame[offset + 2] = 255_u8.wrapping_sub(index as u8);
                                frame[offset + 3] = 255;
                            }
                        }
                    }
                    let image =
                        crate::display::ImageBuffer::from_raw(WIDTH, HEIGHT, frame.as_slice())
                            .ok_or_else(|| anyhow::anyhow!("invalid synthetic encoder frame"))?;
                    let (encoded, backends) = encoder.encode_with_backend_history(&image);
                    progress.record_with_backends(
                        started,
                        Instant::now(),
                        encoded
                            .as_ref()
                            .map(|output| output.bytes.len())
                            .map_err(|_| ()),
                        &backends,
                    );
                    let encoded = encoded?;
                    if !encoded.bytes.is_empty() {
                        frames.fetch_add(1, AtomicOrdering::Relaxed);
                        bytes.fetch_add(encoded.bytes.len() as u64, AtomicOrdering::Relaxed);
                    }
                    index = index.wrapping_add(1);
                    if started.elapsed() < frame_interval {
                        std::thread::sleep(frame_interval - started.elapsed());
                    }
                }
                Ok(())
            })
            .expect("cannot spawn input benchmark encoder thread");
        workload::NativeLoad::new(stop, thread)
    }

    fn spawn_udp_drain(
        client: Arc<tokio::net::UdpSocket>,
        stop: Arc<AtomicBool>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut buf = vec![0_u8; 2048];
            while !stop.load(AtomicOrdering::Acquire) {
                let _ = client.recv_from(&mut buf).await;
            }
        })
    }

    async fn measure_pointer_udp(
        observer: &InputObserver,
        client: &tokio::net::UdpSocket,
        host: SocketAddr,
        token: u64,
        samples: usize,
    ) -> Measurements {
        let positions = [(0.22, 0.28), (0.78, 0.72), (0.76, 0.25), (0.24, 0.75)];
        let mut latencies = Measurements::default();
        for index in 0..samples {
            let (x, y) = positions[index % positions.len()];
            let target = expected_pointer(x, y);
            let payload = encode_absolute_move(x, y);
            let packet = encode_packet(PacketKind::Input, 0, token, &payload);
            let started = Instant::now();
            client.send_to(&packet, host).await.unwrap();
            latencies.record(
                observer
                    .measure(Probe::Cursor(target), started, Duration::from_millis(100))
                    .await,
            );
        }
        latencies
    }

    async fn measure_relative_raw_input(
        observer: &InputObserver,
        client: &tokio::net::UdpSocket,
        host: SocketAddr,
        token: u64,
        samples: usize,
    ) -> anyhow::Result<Measurements> {
        let mut latencies = Measurements::default();
        for _ in 0..samples {
            let started = Instant::now();
            let timeout = Duration::from_millis(100);
            let (dx, dy) = RAW_INPUT_PROBE
                .lock()
                .unwrap()
                .begin(started, timeout)
                .ok_or_else(|| anyhow::anyhow!("raw-input probe aborted or exhausted"))?;
            let payload = encode_relative_move(dx, dy);
            let packet = encode_packet(PacketKind::Input, 0, token, &payload);
            client.send_to(&packet, host).await?;
            let _ = observer.measure(Probe::RawMouse, started, timeout).await;
            // Use the window's receipt time, not the observer's next poll. Stop
            // on the first timeout rather than attributing a late packet to a
            // later sample. No production routing or injection override is used.
            let latency = RAW_INPUT_PROBE.lock().unwrap().finish().ok_or_else(|| {
                anyhow::anyhow!("relative raw-input probe timed out; benchmark aborted")
            })?;
            latencies.record(Some(latency));
        }
        Ok(latencies)
    }

    async fn measure_wheel(
        observer: &InputObserver,
        client: &tokio::net::UdpSocket,
        host: SocketAddr,
        token: u64,
    ) -> anyhow::Result<Option<Duration>> {
        let started = Instant::now();
        let timeout = Duration::from_millis(100);
        let expected_raw_units = WHEEL_INPUT_PROBE
            .lock()
            .unwrap()
            .begin(started, timeout)
            .ok_or_else(|| anyhow::anyhow!("wheel raw-input probe busy"))?;
        let viewer_units = -expected_raw_units;
        let pixels = f64::from(viewer_units) / 1.2;
        anyhow::ensure!(
            (pixels * 1.2).round() as i32 == viewer_units,
            "wheel probe pixel conversion is not exact"
        );
        let payload = encode_wheel_relative(0.0, pixels);
        let packet = encode_packet(PacketKind::Input, 0, token, &payload);
        client.send_to(&packet, host).await?;
        let _ = observer.measure(Probe::RawWheel, started, timeout).await;
        // Missing samples are meaningful under wheel load: the production lane
        // may coalesce one scroll event over another. Record the timeout as a
        // missing sample instead of aborting the whole scenario.
        Ok(WHEEL_INPUT_PROBE.lock().unwrap().finish())
    }

    async fn measure_key(
        observer: &InputObserver,
        session: &UdpHostSession,
        code: &str,
        key: &str,
        vk: i32,
    ) -> anyhow::Result<(Duration, Duration)> {
        let down = encode_key_ex(code, key, true);
        let started = Instant::now();
        session.handle_reliable_control(&down).await;
        let down_latency = observer
            .measure(
                Probe::Key { vk, down: true },
                started,
                Duration::from_millis(100),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(35)).await;
        let up = encode_key_ex(code, key, false);
        let started = Instant::now();
        session.handle_reliable_control(&up).await;
        let up_latency = observer
            .measure(
                Probe::Key { vk, down: false },
                started,
                Duration::from_millis(100),
            )
            .await;
        // Never leave the probe before sending the release. A failed press may
        // still be queued; aborting the scenario revokes it before another probe.
        let up_latency = up_latency.ok_or_else(|| {
            anyhow::anyhow!("input release timed out; neutral OS state unconfirmed")
        })?;
        let down_latency = down_latency
            .ok_or_else(|| anyhow::anyhow!("input press timed out; scenario aborted"))?;
        Ok((down_latency, up_latency))
    }

    async fn measure_click(
        observer: &InputObserver,
        session: &UdpHostSession,
        at_current: bool,
    ) -> anyhow::Result<(Duration, Duration)> {
        let down = encode_mouse_button(true, 0.5, 0.5, at_current);
        let started = Instant::now();
        session.handle_reliable_control(&down).await;
        let down_latency = observer
            .measure(
                Probe::Key {
                    vk: VK_LBUTTON,
                    down: true,
                },
                started,
                Duration::from_millis(100),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(35)).await;
        let up = encode_mouse_button(false, 0.5, 0.5, at_current);
        let started = Instant::now();
        session.handle_reliable_control(&up).await;
        let up_latency = observer
            .measure(
                Probe::Key {
                    vk: VK_LBUTTON,
                    down: false,
                },
                started,
                Duration::from_millis(100),
            )
            .await;
        // Never leave the probe before sending the release. A failed press may
        // still be queued; aborting the scenario revokes it before another probe.
        let up_latency = up_latency.ok_or_else(|| {
            anyhow::anyhow!("input release timed out; neutral OS state unconfirmed")
        })?;
        let down_latency = down_latency
            .ok_or_else(|| anyhow::anyhow!("input press timed out; scenario aborted"))?;
        Ok((down_latency, up_latency))
    }

    async fn run_scenario(
        label: &str,
        video_load: bool,
        scenarios: &mut std::collections::BTreeMap<String, ScenarioReport>,
        summaries: &mut std::collections::BTreeMap<String, Summary>,
    ) -> anyhow::Result<()> {
        let mut guard = ScenarioGuard::new()?;
        guard.window = Some(BenchmarkWindow::start()?);
        let window = guard.window.as_ref().unwrap();
        unsafe {
            ClipCursor(Some(&window.clip))?;
            guard.clip_cursor = true;
            anyhow::ensure!(
                SetCursorPos(window.center.x, window.center.y) != 0,
                "cannot center cursor in benchmark window"
            );
        }
        let session = UdpHostSession::start(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &["h264".into()],
            false,
            true,
            false,
            None,
            tokio::sync::mpsc::channel(8).0,
        )
        .await
        .unwrap();
        anyhow::ensure!(session.input.is_some(), "input injection unavailable");
        guard.session = Some(session);
        let session = guard.session.as_ref().unwrap();
        let client = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let host = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), session.port());
        client
            .send_to(
                &encode_packet(PacketKind::Hello, 0, session_token(session), &[]),
                host,
            )
            .await
            .unwrap();
        let mut buf = [0_u8; 256];
        tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buf))
            .await
            .expect("hello ack")
            .unwrap();

        let stop = guard.stop_signal.clone();
        let drain = spawn_udp_drain(client.clone(), stop.clone());
        let video =
            video_load.then(|| spawn_gaming_video_load(session.test_sink.clone(), stop.clone()));
        let encoder_enabled =
            video_load && std::env::var_os("NANOCTL_INPUT_BENCH_ENCODER").is_some();
        let encoder_frames = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let encoder_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let encoder_progress = Arc::new(workload::EncoderProgress::default());
        let encoder_backend = if encoder_enabled {
            benchmark_encoder_backend()?
        } else {
            BenchmarkEncoderBackend::Software
        };
        let mut encoder_phases = std::collections::BTreeMap::new();
        if encoder_enabled {
            guard.encoder_threads.push(spawn_encoder_input_load(
                stop.clone(),
                encoder_frames.clone(),
                encoder_bytes.clone(),
                encoder_progress.clone(),
                encoder_backend,
            ));
        }

        // Background mouse motion is part of the gaming workload: discrete WASD and
        // click events must not queue behind a 120 Hz aim stream.
        let motion_client = client.clone();
        let motion_stop = stop.clone();
        let motion_pause = Arc::new(AtomicBool::new(false));
        let motion_paused = motion_pause.clone();
        let token = session_token(session);
        let motion = tokio::spawn(async move {
            let mut index = 0_u32;
            while !motion_stop.load(AtomicOrdering::Acquire) {
                let phase = f64::from(index) * 0.06;
                let dx = (-phase.sin() * 18.0).round() as i16;
                let dy = (phase.cos() * 18.0).round() as i16;
                if !motion_paused.load(AtomicOrdering::Acquire) {
                    let payload = encode_relative_move(dx, dy);
                    let packet = encode_packet(PacketKind::Input, 0, token, &payload);
                    let _ = motion_client.send_to(&packet, host).await;
                    index = index.wrapping_add(1);
                }
                tokio::time::sleep(Duration::from_micros(8_333)).await;
            }
        });

        // Precision/continuous scrolling is part of the harder controller-and-mouse
        // workload. One full notch at jittered 30 Hz has raw delta -120.
        // Isolated probes use unique deltas of -240 or less.
        let wheel_pause = Arc::new(AtomicBool::new(false));
        let wheel_sends = Arc::new(workload::Sends::default());
        let wheel = video_load.then(|| {
            let sends = wheel_sends.clone();
            let wheel_client = client.clone();
            let wheel_stop = stop.clone();
            let payload = encode_wheel_relative(0.0, 100.0);
            let packet = encode_packet(PacketKind::Input, 0, token, &payload);
            let wheel_paused = wheel_pause.clone();
            tokio::spawn(async move {
                // Keep the mean near 30 Hz but decorrelate wheel events from the
                // fixed key/pointer probe cadence. An exactly periodic stream can
                // otherwise phase-lock with the benchmark and manufacture
                // interference that a human scroll burst does not have.
                let mut jitter = 0x9e3779b9_u32;
                while !wheel_stop.load(AtomicOrdering::Acquire) {
                    if !wheel_paused.load(AtomicOrdering::Acquire) {
                        sends.record(wheel_client.send_to(&packet, host).await.is_ok());
                    }
                    jitter = jitter.wrapping_mul(1664525).wrapping_add(1013904223);
                    let period_micros = 25_000 + u64::from(jitter >> 24) * 60;
                    tokio::time::sleep(Duration::from_micros(period_micros)).await;
                }
            })
        });

        let gamepad_reports = std::env::var_os("NANOCTL_INPUT_BENCH_GAMEPAD").map(|_| {
            std::env::var_os("NANOCTL_DEV_GAMEPAD_REPORTS")
                .map(std::path::PathBuf::from)
                .expect("NANOCTL_INPUT_BENCH_GAMEPAD requires NANOCTL_DEV_GAMEPAD_REPORTS")
        });
        if let Some(path) = &gamepad_reports {
            workload::fresh_gamepad_log(path)?;
        }
        let gamepad_sends = Arc::new(workload::Sends::default());
        if gamepad_reports.is_some() {
            let sends = gamepad_sends.clone();
            let gamepad_client = client.clone();
            let gamepad_stop = stop.clone();
            let gamepad_host = host;
            let gamepad_token = token;
            let gamepad = tokio::spawn(async move {
                let mut sequence = 0_u8;
                let mut phase = 0.0_f64;
                let mut first = true;
                while !gamepad_stop.load(AtomicOrdering::Acquire) {
                    phase += 0.06;
                    // Stay away from zero because sparse reports omit unchanged
                    // zero-valued fields by wire-format design.
                    let lx = (14_000.0 + phase.sin() * 10_000.0).round() as i16;
                    let ly = (14_000.0 + phase.cos() * 10_000.0).round() as i16;
                    let payload = if first {
                        encode_gamepad_full(sequence, lx, ly)
                    } else {
                        encode_gamepad_sparse_axes(sequence, lx, ly)
                    };
                    first = false;
                    sequence = sequence.wrapping_add(1);
                    let packet = encode_packet(PacketKind::Input, 0, gamepad_token, &payload);
                    sends.record(gamepad_client.send_to(&packet, gamepad_host).await.is_ok());
                    tokio::time::sleep(Duration::from_micros(8_333)).await;
                }
            });
            guard.tasks.push(gamepad);
        }
        guard.tasks.push(motion);
        guard.tasks.push(drain);
        if let Some(wheel) = wheel {
            guard.tasks.push(wheel);
        }
        if let Some(video) = video {
            guard.tasks.push(video);
        }
        let session = guard.session.as_ref().unwrap();
        let observer = InputObserver::start();
        // Warm up workers and the input controller before measuring. Clicks use the
        // pointer-lock/at-current form because this scenario models game input.
        for _ in 0..8 {
            measure_click(&observer, session, true).await?;
        }
        // Individual absolute-motion probes would be overwritten by the continuous
        // aim stream by design (that lane intentionally keeps only the newest
        // position). Pause the stream briefly so pointer probes measure transport
        // and injection latency rather than coalescing drops; keys and clicks below
        // still run against the active 120 Hz stream.
        motion_pause.store(true, AtomicOrdering::Release);
        wheel_pause.store(true, AtomicOrdering::Release);
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Absolute probes target the whole primary display. Re-clip and recenter
        // before the pointer-lock motion stream and click measurements resume.
        unsafe { ClipCursor(None)? };
        let pointer = measure_pointer_udp(&observer, &client, host, token, 96).await;
        let window = guard.window.as_ref().unwrap();
        unsafe {
            ClipCursor(Some(&window.clip))?;
            SetCursorPos(window.center.x, window.center.y);
        }
        // These are isolated relative-delivery probes. Aim remains paused;
        // synthetic video continues when enabled. Unique deltas reject queued
        // aim and absolute input without treating a sleep as a queue barrier.
        let relative_raw = measure_relative_raw_input(&observer, &client, host, token, 96).await?;
        motion_pause.store(false, AtomicOrdering::Release);
        wheel_pause.store(false, AtomicOrdering::Release);
        let keys = [
            (VK_W, "KeyW", "w"),
            (VK_A, "KeyA", "a"),
            (VK_S, "KeyS", "s"),
            (VK_D, "KeyD", "d"),
        ];
        let mut key_downs = Measurements::default();
        let mut key_ups = Measurements::default();
        let mut wheel_phases = std::collections::BTreeMap::new();
        let mut gamepad_phases = std::collections::BTreeMap::new();
        let gamepad_start = gamepad_reports
            .as_ref()
            .map(std::fs::read_to_string)
            .transpose()?;
        let sends_start = gamepad_sends.snapshot();
        let wheel_sends_start = wheel_sends.snapshot();
        let wheel_applied_start = WHEEL_INPUT_PROBE.lock().unwrap().background_applied();
        let phase_started = Instant::now();
        if encoder_enabled {
            encoder_progress.begin_phase(Instant::now());
        }
        for index in 0..48 {
            let (vk, code, key) = keys[index % keys.len()];
            let (down, up) = measure_key(&observer, session, code, key, vk).await?;
            key_downs.record(Some(down));
            key_ups.record(Some(up));
        }
        if encoder_enabled {
            encoder_phases.insert("keys".into(), encoder_progress.end_phase(Instant::now()));
        }
        if video_load {
            wheel_phases.insert(
                "keys".into(),
                workload::Phase::measured(
                    wheel_sends_start,
                    wheel_sends.snapshot(),
                    WHEEL_INPUT_PROBE.lock().unwrap().background_applied() - wheel_applied_start,
                    phase_started.elapsed(),
                    30.0,
                ),
            );
        }
        if let (Some(path), Some(start)) = (&gamepad_reports, &gamepad_start) {
            gamepad_phases.insert(
                "keys".into(),
                workload::Phase::measured(
                    sends_start,
                    gamepad_sends.snapshot(),
                    workload::gamepad_since(path, start)?,
                    phase_started.elapsed(),
                    120.0,
                ),
            );
        }
        let gamepad_start = gamepad_reports
            .as_ref()
            .map(std::fs::read_to_string)
            .transpose()?;
        let sends_start = gamepad_sends.snapshot();
        let wheel_sends_start = wheel_sends.snapshot();
        let wheel_applied_start = WHEEL_INPUT_PROBE.lock().unwrap().background_applied();
        let phase_started = Instant::now();
        let mut mouse_downs = Measurements::default();
        let mut mouse_ups = Measurements::default();
        if encoder_enabled {
            encoder_progress.begin_phase(Instant::now());
        }
        for _ in 0..32 {
            let (down, up) = measure_click(&observer, session, true).await?;
            mouse_downs.record(Some(down));
            mouse_ups.record(Some(up));
        }
        if encoder_enabled {
            encoder_phases.insert("clicks".into(), encoder_progress.end_phase(Instant::now()));
        }
        if video_load {
            wheel_phases.insert(
                "clicks".into(),
                workload::Phase::measured(
                    wheel_sends_start,
                    wheel_sends.snapshot(),
                    WHEEL_INPUT_PROBE.lock().unwrap().background_applied() - wheel_applied_start,
                    phase_started.elapsed(),
                    30.0,
                ),
            );
        }
        if let (Some(path), Some(start)) = (&gamepad_reports, &gamepad_start) {
            gamepad_phases.insert(
                "clicks".into(),
                workload::Phase::measured(
                    sends_start,
                    gamepad_sends.snapshot(),
                    workload::gamepad_since(path, start)?,
                    phase_started.elapsed(),
                    120.0,
                ),
            );
        }
        let gamepad_start = gamepad_reports
            .as_ref()
            .map(std::fs::read_to_string)
            .transpose()?;
        let sends_start = gamepad_sends.snapshot();
        let wheel_sends_start = wheel_sends.snapshot();
        let wheel_applied_start = WHEEL_INPUT_PROBE.lock().unwrap().background_applied();
        let phase_started = Instant::now();
        let mut wheels = Measurements::default();
        // Keep the measured window long enough to observe the concurrent load.
        let mut wheel_tick = tokio::time::interval(Duration::from_secs_f64(1.0 / 60.0));
        wheel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        if encoder_enabled {
            encoder_progress.begin_phase(Instant::now());
        }
        for _ in 0..32 {
            wheel_tick.tick().await;
            wheels.record_capped(
                measure_wheel(&observer, &client, host, token).await?,
                Duration::from_millis(100),
            );
        }
        if encoder_enabled {
            encoder_phases.insert("wheels".into(), encoder_progress.end_phase(Instant::now()));
        }
        if video_load {
            wheel_phases.insert(
                "wheels".into(),
                workload::Phase::measured(
                    wheel_sends_start,
                    wheel_sends.snapshot(),
                    WHEEL_INPUT_PROBE.lock().unwrap().background_applied() - wheel_applied_start,
                    phase_started.elapsed(),
                    30.0,
                ),
            );
        }
        if let (Some(path), Some(start)) = (&gamepad_reports, &gamepad_start) {
            gamepad_phases.insert(
                "wheels".into(),
                workload::Phase::measured(
                    sends_start,
                    gamepad_sends.snapshot(),
                    workload::gamepad_since(path, start)?,
                    phase_started.elapsed(),
                    120.0,
                ),
            );
        }

        stop.store(true, AtomicOrdering::Release);
        guard.stop().await?;
        anyhow::ensure!(
            wheel_phases.values().all(|phase| phase.complete),
            "wheel load incomplete during measured phases: {wheel_phases:?}"
        );
        let gamepad_report_count = gamepad_phases.values().map(|phase| phase.applied).sum();
        anyhow::ensure!(
            gamepad_phases.values().all(|phase| phase.complete),
            "gamepad load incomplete during measured phases: {gamepad_phases:?}"
        );
        // A slow encoder remains counterevidence in the report. The A/B runner
        // must mark all latency comparisons unverified for incomplete phases.

        for (name, measurements) in [
            ("pointer_udp", &pointer),
            ("isolated_relative_raw_input_udp", &relative_raw),
            ("key_down_host_queue", &key_downs),
            ("key_up_host_queue", &key_ups),
            ("mouse_down_host_queue", &mouse_downs),
            ("mouse_up_host_queue", &mouse_ups),
            ("wheel_host_queue", &wheels),
        ] {
            summaries.insert(format!("{label}.{name}"), measurements.summary()?);
        }

        scenarios.insert(
            label.to_owned(),
            ScenarioReport {
                pointer_udp_ms: pointer
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
                isolated_relative_raw_input_udp_ms: relative_raw
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
                key_down_host_queue_ms: key_downs
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
                key_up_host_queue_ms: key_ups
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
                mouse_down_host_queue_ms: mouse_downs
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
                mouse_up_host_queue_ms: mouse_ups
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
                wheel_host_queue_ms: wheels
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
                gamepad_reports: gamepad_report_count,
                gamepad_phases,
                wheel_phases,
                encoder_frames: encoder_frames.load(AtomicOrdering::Relaxed),
                encoder_bytes: encoder_bytes.load(AtomicOrdering::Relaxed),
                encoder_enabled,
                encoder_identity: encoder_enabled.then_some(workload::ENCODER_IDENTITY),
                encoder_backend: if encoder_enabled { encoder_progress.backend_history().label() } else { "disabled" }.to_owned(),
                encoder_requested_backend: if encoder_enabled { encoder_backend.name() } else { "disabled" },
                encoder_final_backend: if encoder_enabled { encoder_progress.backend_history().final_backend() } else { "disabled" },
                encoder_backend_history: encoder_progress.backend_history(),
                encoder_workload: match encoder_backend {
                    BenchmarkEncoderBackend::Software => "deterministic 1080p software H.264 CPU stress targeting 60 fps; completion proves at least 45 fps; no capture, hardware encoding, or delivery of encoded output",
                    BenchmarkEncoderBackend::Production => "deterministic 1080p production-selected H.264 stress targeting 60 fps; completion proves at least 45 fps; no capture or delivery of encoded output",
                }
                .to_owned(),
                encoder_phases,

            },
        );
        Ok(())
    }

    fn session_token(session: &UdpHostSession) -> u64 {
        u64::from_str_radix(&session.token_hex(), 16).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "benchmark moves the real cursor and injects real input"]
    async fn windows_gaming_input_latency_benchmark() {
        let mut scenarios = std::collections::BTreeMap::new();
        let mut summaries = std::collections::BTreeMap::new();
        let cancelled = async {
            let path = std::env::var_os("NANOCTL_INPUT_BENCH_CANCEL");
            loop {
                if path
                    .as_ref()
                    .is_some_and(|path| std::path::Path::new(path).exists())
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::select! {
            _ = cancelled => panic!("input benchmark cancelled by cleanup owner"),
            _ = async {
        run_scenario("idle", false, &mut scenarios, &mut summaries)
            .await
            .unwrap();
        run_scenario(
            "gaming_video_1080p60_25mbps_motion120hz_wheel30hz",
            true,
            &mut scenarios,
            &mut summaries,
        )
        .await
        .unwrap();
            } => {}
        }
        let report = BenchmarkReport {
            schema_version: 4,
            workload: "WASD taps and left clicks during 120 Hz circular aim; isolated absolute and correlated relative UDP motion with aim paused",
            video: "synthetic 1080p60 gaming-sized H.264 UDP frames at 25 Mbps when enabled",
            summaries,
            scenarios,
        };
        let json = serde_json::to_string_pretty(&report).unwrap();
        println!("input-latency-benchmark {json}");
        if let Some(path) = std::env::var_os("NANOCTL_INPUT_BENCH_OUT") {
            std::fs::write(&path, &json).unwrap();
        }
    }

    async fn ws_connect_control(addr: SocketAddr) -> anyhow::Result<tokio::net::TcpStream> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream =
            tokio::time::timeout(WS_DEADLINE, tokio::net::TcpStream::connect(addr)).await??;
        stream.set_nodelay(true)?;
        let request = format!(
            "GET /v1/connect HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nTailscale-User-Login: owner@example.com\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            port = addr.port()
        );
        tokio::time::timeout(WS_DEADLINE, stream.write_all(request.as_bytes())).await??;
        let response = tokio::time::timeout(WS_DEADLINE, async {
            let mut response = Vec::new();
            while !response.ends_with(b"\r\n\r\n") {
                anyhow::ensure!(
                    response.len() < 16 * 1024,
                    "HTTP upgrade header exceeds 16 KiB"
                );
                response.push(stream.read_u8().await?);
            }
            anyhow::Ok(response)
        })
        .await??;
        anyhow::ensure!(
            response.starts_with(b"HTTP/1.1 101 "),
            "WebSocket upgrade rejected"
        );
        Ok(stream)
    }

    async fn ws_send_frame(
        stream: &mut tokio::net::TcpStream,
        opcode: u8,
        payload: &[u8],
    ) -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;
        anyhow::ensure!(payload.len() <= 65535, "benchmark frame too large");
        let mask = [0x12, 0x34, 0x56, 0x78];
        let mut frame = vec![0x80 | opcode];
        if payload.len() < 126 {
            frame.push(0x80 | payload.len() as u8);
        } else {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        tokio::time::timeout(WS_DEADLINE, stream.write_all(&frame)).await??;
        Ok(())
    }

    async fn ws_send_text(stream: &mut tokio::net::TcpStream, text: &str) -> anyhow::Result<()> {
        ws_send_frame(stream, 1, text.as_bytes()).await
    }

    async fn ws_recv(stream: &mut tokio::net::TcpStream, expected: u8) -> anyhow::Result<Vec<u8>> {
        tokio::time::timeout(WS_DEADLINE, async {
            loop {
                let (opcode, payload) = read_ws_frame(stream).await?;
                match opcode {
                    8 => anyhow::bail!("WebSocket closed during benchmark"),
                    9 => ws_send_frame(stream, 10, &payload).await?,
                    _ if opcode == expected => return Ok(payload),
                    10 | 1 | 2 => {}
                    _ => unreachable!(),
                }
            }
        })
        .await?
    }

    async fn ws_recv_json(stream: &mut tokio::net::TcpStream) -> anyhow::Result<serde_json::Value> {
        Ok(serde_json::from_slice(&ws_recv(stream, 1).await?)?)
    }

    async fn ws_recv_opcode(stream: &mut tokio::net::TcpStream) -> anyhow::Result<u8> {
        ws_recv(stream, 10).await?;
        Ok(10)
    }

    // Both transports use this check before the next method can inject a key.
    fn confirmed_pair(
        down: anyhow::Result<Option<Duration>>,
        up: anyhow::Result<Option<Duration>>,
    ) -> anyhow::Result<(Duration, Duration)> {
        let up =
            up?.ok_or_else(|| anyhow::anyhow!("key release timed out; neutral state unconfirmed"))?;
        let down =
            down?.ok_or_else(|| anyhow::anyhow!("key press timed out; comparison aborted"))?;
        Ok((down, up))
    }

    async fn websocket_edge(
        observer: &InputObserver,
        stream: &mut tokio::net::TcpStream,
        code: &str,
        key: &str,
        vk: i32,
        down: bool,
        binary: bool,
    ) -> anyhow::Result<Option<Duration>> {
        use base64::Engine as _;
        let started = Instant::now();
        let serialize_started = Instant::now();
        let payload = encode_key_ex(code, key, down);
        let text = (!binary).then(|| serde_json::json!({"type":"udp-control", "base64":base64::engine::general_purpose::STANDARD.encode(&payload)}).to_string());
        let serialize_ns = serialize_started.elapsed().as_nanos() as u64;
        let send_started = Instant::now();
        if let Some(text) = text {
            ws_send_text(stream, &text).await?;
        } else {
            ws_send_frame(stream, 2, &payload).await?;
        }
        let send_ns = send_started.elapsed().as_nanos() as u64;
        WS_CLIENT_TIMING[usize::from(binary)][0].fetch_add(1, AtomicOrdering::Relaxed);
        WS_CLIENT_TIMING[usize::from(binary)][1].fetch_add(serialize_ns, AtomicOrdering::Relaxed);
        WS_CLIENT_TIMING[usize::from(binary)][2].fetch_max(serialize_ns, AtomicOrdering::Relaxed);
        WS_CLIENT_TIMING[usize::from(binary)][3].fetch_add(send_ns, AtomicOrdering::Relaxed);
        WS_CLIENT_TIMING[usize::from(binary)][4].fetch_max(send_ns, AtomicOrdering::Relaxed);
        Ok(observer
            .measure(Probe::Key { vk, down }, started, Duration::from_millis(100))
            .await)
    }

    async fn measure_websocket_key(
        observer: &InputObserver,
        stream: &mut tokio::net::TcpStream,
        code: &str,
        key: &str,
        vk: i32,
        binary: bool,
    ) -> anyhow::Result<(Duration, Duration)> {
        anyhow::ensure!(!key_down(vk), "key is not neutral before probe");
        let down = websocket_edge(observer, stream, code, key, vk, true, binary).await;
        tokio::time::sleep(Duration::from_millis(14)).await;
        // Attempt release even when the press write or observation failed.
        let up = websocket_edge(observer, stream, code, key, vk, false, binary).await;
        confirmed_pair(down, up)
    }

    #[allow(clippy::too_many_arguments)]
    async fn sequenced_websocket_edge(
        observer: &InputObserver,
        stream: &mut tokio::net::TcpStream,
        udp: &tokio::net::UdpSocket,
        host: SocketAddr,
        token: u64,
        sequence: &mut u32,
        code: &str,
        key: &str,
        vk: i32,
        down: bool,
    ) -> anyhow::Result<Option<Duration>> {
        let started = Instant::now();
        let payload = encode_key_ex(code, key, down);
        let mut sequenced = Vec::with_capacity(payload.len() + 5);
        sequenced.push(20);
        sequenced.extend_from_slice(&sequence.to_le_bytes());
        sequenced.extend_from_slice(&payload);
        *sequence = sequence.wrapping_add(1);
        // Match the desktop viewer: authoritative ordered WebSocket copy first,
        // speculative UDP copy second. The host deduplicates the two copies.
        ws_send_frame(stream, 2, &sequenced).await?;
        udp.send_to(
            &encode_packet(PacketKind::Input, 0, token, &sequenced),
            host,
        )
        .await?;
        Ok(observer
            .measure(Probe::Key { vk, down }, started, Duration::from_millis(100))
            .await)
    }

    #[allow(clippy::too_many_arguments)]
    async fn measure_sequenced_websocket_key(
        observer: &InputObserver,
        stream: &mut tokio::net::TcpStream,
        udp: &tokio::net::UdpSocket,
        host: SocketAddr,
        token: u64,
        sequence: &mut u32,
        code: &str,
        key: &str,
        vk: i32,
    ) -> anyhow::Result<(Duration, Duration)> {
        anyhow::ensure!(!key_down(vk), "key is not neutral before sequenced probe");
        let down = sequenced_websocket_edge(
            observer, stream, udp, host, token, sequence, code, key, vk, true,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(14)).await;
        let up = sequenced_websocket_edge(
            observer, stream, udp, host, token, sequence, code, key, vk, false,
        )
        .await;
        confirmed_pair(down, up)
    }

    async fn direct_edge(
        observer: &InputObserver,
        input: &mut crate::input::InputController,
        code: &str,
        key: &str,
        vk: i32,
        down: bool,
    ) -> anyhow::Result<Option<Duration>> {
        let started = Instant::now();
        let payload = encode_key_ex(code, key, down);
        let dispatch_started = Instant::now();
        let result = input.dispatch(&payload, crate::input::InputLane::Reliable);
        let dispatch_ns = dispatch_started.elapsed().as_nanos() as u64;
        let offset = if down { 0 } else { 3 };
        DIRECT_DISPATCH_STATS[offset].fetch_add(1, AtomicOrdering::Relaxed);
        DIRECT_DISPATCH_STATS[offset + 1].fetch_add(dispatch_ns, AtomicOrdering::Relaxed);
        DIRECT_DISPATCH_STATS[offset + 2].fetch_max(dispatch_ns, AtomicOrdering::Relaxed);
        result?;
        Ok(observer
            .measure(Probe::Key { vk, down }, started, Duration::from_millis(100))
            .await)
    }

    async fn measure_direct_key(
        observer: &InputObserver,
        input: &mut crate::input::InputController,
        code: &str,
        key: &str,
        vk: i32,
    ) -> anyhow::Result<(Duration, Duration)> {
        anyhow::ensure!(!key_down(vk), "direct key probe is not neutral");
        let down = direct_edge(observer, input, code, key, vk, true).await;
        tokio::time::sleep(Duration::from_millis(14)).await;
        let up = direct_edge(observer, input, code, key, vk, false).await;
        confirmed_pair(down, up)
    }

    struct BenchmarkServer {
        shutdown: Option<tokio::sync::oneshot::Sender<()>>,
        done: std::sync::mpsc::Receiver<Result<(), String>>,
        thread: Option<std::thread::JoinHandle<()>>,
        runtime: tokio::runtime::Handle,
    }

    impl BenchmarkServer {
        async fn start(
            state: Arc<crate::server::ServerState>,
        ) -> anyhow::Result<(Self, SocketAddr)> {
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let thread = std::thread::Builder::new().name("nanoctl-input-bench-server".into()).spawn(move || {
                let result = (|| -> anyhow::Result<()> {
                    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build()?;
                    let cleanup_state = state.clone();
                    let server_state = state.clone();
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runtime.block_on(async move {
                        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                        let addr = listener.local_addr()?;
                        let _ = started_tx.send((addr, tokio::runtime::Handle::current()));
                        let app = crate::server::router(server_state, false);
                        let mut server = tokio::spawn(async move {
                            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await
                        });
                        let result = tokio::select! {
                            result = &mut server => result.map_err(anyhow::Error::from).and_then(|r| r.map_err(anyhow::Error::from)),
                            _ = shutdown_rx => Ok(()), // A dropped sender also stops the session.
                        };
                        // Stop input/media while the runtime and WS task are alive.
                        let stopped = tokio::time::timeout(WS_DEADLINE * 2, state.stop()).await;
                        if !server.is_finished() {
                            server.abort();
                            let _ = tokio::time::timeout(WS_DEADLINE, server).await;
                        }
                        stopped?;
                        result
                    })));
                    // Also covers panic in setup, serving, or the shutdown path.
                    let stopped = runtime.block_on(async { tokio::time::timeout(WS_DEADLINE * 2, cleanup_state.stop()).await });
                    runtime.shutdown_timeout(WS_DEADLINE);
                    stopped?;
                    anyhow::ensure!(!cleanup_state.shutdown_failed.load(AtomicOrdering::Acquire), "active session teardown failed");
                    result.map_err(|_| anyhow::anyhow!("benchmark server panicked"))?
                })();
                let _ = done_tx.send(result.map_err(|error| error.to_string()));
            })?;
            // Construct the owner before awaiting startup, so cancellation also
            // drops the sender and joins the server.
            let runtime = tokio::runtime::Handle::current();
            let mut owner = Self {
                shutdown: Some(shutdown_tx),
                done: done_rx,
                thread: Some(thread),
                runtime,
            };
            let (addr, runtime) = tokio::time::timeout(WS_DEADLINE, started_rx).await??;
            owner.runtime = runtime;
            Ok((owner, addr))
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            if self.thread.is_none() {
                return Ok(());
            }
            if let Some(shutdown) = self.shutdown.take() {
                let _ = shutdown.send(());
            }
            let result = self
                .done
                .recv_timeout(WS_DEADLINE * 4)
                .map_err(|error| anyhow::anyhow!("benchmark server teardown failed: {error}"))?;
            if let Some(thread) = self.thread.take() {
                thread
                    .join()
                    .map_err(|_| anyhow::anyhow!("benchmark server thread panicked"))?;
            }
            result.map_err(anyhow::Error::msg)
        }
    }

    impl Drop for BenchmarkServer {
        fn drop(&mut self) {
            if let Err(error) = self.stop() {
                if std::thread::panicking() {
                    eprintln!("{error}");
                } else {
                    panic!("{error}");
                }
            }
        }
    }

    struct WebsocketScenario {
        guard: ScenarioGuard,
        server: Option<BenchmarkServer>,
    }

    impl Drop for WebsocketScenario {
        fn drop(&mut self) {
            // Server teardown revokes input before ScenarioGuard restores state.
            drop(self.server.take());
        }
    }

    async fn run_websocket_scenario() -> anyhow::Result<()> {
        let mut config = crate::config::AgentConfig::default();
        config.tailnet.serve_loopback = true;
        config.features.system_audio = false;
        config.features.remote_input = true;
        config.tailnet.allow_users = vec!["owner@example.com".into()];
        let fake = Arc::new(crate::tailnet::FakeTailnet {
            node: crate::tailnet::Node {
                ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                owner: "owner@example.com".into(),
                ..Default::default()
            },
            identity: crate::tailnet::Identity {
                login: "owner@example.com".into(),
                ..Default::default()
            },
        });
        let state = crate::server::ServerState::new(config, fake);
        let mut owner = WebsocketScenario {
            guard: ScenarioGuard::new()?,
            server: None,
        };
        let (server, addr) = BenchmarkServer::start(state).await?;
        let server_runtime = server.runtime.clone();
        owner.server = Some(server);
        let mut websocket = ws_connect_control(addr).await?;
        anyhow::ensure!(
            ws_recv_json(&mut websocket).await?["type"] == "hello",
            "missing hello"
        );
        ws_send_text(
            &mut websocket,
            r#"{"type":"udp-start","codecs":["h264"],"audio":false}"#,
        )
        .await?;
        let ready = ws_recv_json(&mut websocket).await?;
        anyhow::ensure!(
            ready["type"] == "udp-ready",
            "UDP session unavailable: {ready}"
        );
        let port = ready["port"]
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("missing UDP port"))? as u16;
        let token = u64::from_str_radix(
            ready["token"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing token"))?,
            16,
        )?;
        let udp = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await?);
        let host = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        udp.send_to(&encode_packet(PacketKind::Hello, 0, token, &[]), host)
            .await?;
        let mut buf = [0; 256];
        tokio::time::timeout(WS_DEADLINE, udp.recv_from(&mut buf)).await??;
        let stop = Arc::new(AtomicBool::new(false));
        owner
            .guard
            .tasks
            .push(spawn_udp_drain(udp.clone(), stop.clone()));

        // Controlled transport video shares the server runtime and network with
        // the input session. Desktop capture contents cannot define this load.
        let video_session = tokio::time::timeout(
            WS_DEADLINE,
            server_runtime.spawn(async {
                UdpHostSession::start(
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    &["h264".into()],
                    false,
                    false,
                    false,
                    None,
                    tokio::sync::mpsc::channel(8).0,
                )
                .await
            }),
        )
        .await???;
        let video_host = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), video_session.port());
        let video_udp = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await?);
        video_udp
            .send_to(
                &encode_packet(PacketKind::Hello, 0, session_token(&video_session), &[]),
                video_host,
            )
            .await?;
        tokio::time::timeout(WS_DEADLINE, video_udp.recv_from(&mut buf)).await??;
        let delivered = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let received = delivered.clone();
        owner.guard.tasks.push(tokio::spawn(async move {
            let mut buffer = [0; 2048];
            while let Ok((size, _)) = video_udp.recv_from(&mut buffer).await {
                if decode_packet(&buffer[..size]).is_some_and(|(p, _)| p.kind == PacketKind::Video)
                {
                    received.fetch_add(size as u64, AtomicOrdering::Relaxed);
                }
            }
        }));
        {
            let _entered = server_runtime.enter();
            owner.guard.tasks.push(spawn_gaming_video_load(
                video_session.test_sink.clone(),
                stop.clone(),
            ));
        }
        owner.guard.session = Some(video_session);
        let motion_stop = stop.clone();
        let motion_udp = udp.clone();
        owner.guard.tasks.push(tokio::spawn(async move {
            let mut index = 0u32;
            while !motion_stop.load(AtomicOrdering::Acquire) {
                let phase = f64::from(index) * 0.06;
                let packet = encode_packet(
                    PacketKind::Input,
                    0,
                    token,
                    &encode_relative_move(
                        (-phase.sin() * 18.0).round() as i16,
                        (phase.cos() * 18.0).round() as i16,
                    ),
                );
                if motion_udp.send_to(&packet, host).await.is_err() {
                    break;
                }
                index = index.wrapping_add(1);
                tokio::time::sleep(Duration::from_micros(8_333)).await;
            }
        }));
        let observer = InputObserver::start();
        let mut critical_sequence = 0u32;
        for _ in 0..8 {
            for binary in [false, true] {
                measure_websocket_key(&observer, &mut websocket, "KeyW", "w", VK_W, binary).await?;
            }
            measure_sequenced_websocket_key(
                &observer,
                &mut websocket,
                &udp,
                host,
                token,
                &mut critical_sequence,
                "KeyW",
                "w",
                VK_W,
            )
            .await?;
        }
        let keys = [
            (VK_W, "KeyW", "w"),
            (VK_A, "KeyA", "a"),
            (VK_S, "KeyS", "s"),
            (VK_D, "KeyD", "d"),
        ];
        let mut downs = Measurements::default();
        let mut ups = Measurements::default();
        let mut binary_downs = Measurements::default();
        let mut binary_ups = Measurements::default();
        let mut pings = Measurements::default();
        for _ in 0..64 {
            let started = Instant::now();
            ws_send_frame(&mut websocket, 9, b"x").await?;
            anyhow::ensure!(ws_recv_opcode(&mut websocket).await? == 10, "missing pong");
            pings.record(Some(started.elapsed()));
        }
        // The allocation scope serializes benchmark runs. Reset maxima after
        // warm-up, since a maximum cannot be recovered with a counter delta.
        for counter in &crate::session_input::FAST_KEY_STATS {
            counter.store(0, AtomicOrdering::Relaxed);
        }
        for counters in &WS_CLIENT_TIMING {
            for counter in counters {
                counter.store(0, AtomicOrdering::Relaxed);
            }
        }
        for counter in &DIRECT_DISPATCH_STATS {
            counter.store(0, AtomicOrdering::Relaxed);
        }
        let mut direct_input = crate::input::InputController::new()?;
        let mut direct_downs = Measurements::default();
        let mut direct_ups = Measurements::default();
        let mut sequenced_downs = Measurements::default();
        let mut sequenced_ups = Measurements::default();
        let ws_before = crate::input_timing::snapshot(&crate::server::WS_CONTROL_TIMING);
        let fast_before = crate::input_timing::snapshot(&crate::session_input::FAST_KEY_STATS);
        let binary_before = crate::input_timing::snapshot(&crate::server::WS_BINARY_CONTROL_TIMING);
        let video_started = Instant::now();
        let video_before = delivered.load(AtomicOrdering::Relaxed);
        for index in 0..64 {
            let (vk, code, key) = keys[index % keys.len()];
            let before = delivered.load(AtomicOrdering::Relaxed);
            // Every key is tested through all methods. Rotate the first method
            // on each group so binary/text are not tied to key or run order.
            for offset in 0..4 {
                let method = (offset + index) % 4;
                let measured = match method {
                    0 => {
                        measure_websocket_key(&observer, &mut websocket, code, key, vk, false).await
                    }
                    1 => {
                        measure_websocket_key(&observer, &mut websocket, code, key, vk, true).await
                    }
                    2 => measure_direct_key(&observer, &mut direct_input, code, key, vk).await,
                    _ => {
                        measure_sequenced_websocket_key(
                            &observer,
                            &mut websocket,
                            &udp,
                            host,
                            token,
                            &mut critical_sequence,
                            code,
                            key,
                            vk,
                        )
                        .await
                    }
                };
                let (down_samples, up_samples) = match method {
                    0 => (&mut downs, &mut ups),
                    1 => (&mut binary_downs, &mut binary_ups),
                    2 => (&mut direct_downs, &mut direct_ups),
                    _ => (&mut sequenced_downs, &mut sequenced_ups),
                };
                match measured {
                    Ok((down, up)) => {
                        down_samples.record(Some(down));
                        up_samples.record(Some(up));
                    }
                    Err(error) => {
                        down_samples.record(None);
                        up_samples.record(None);
                        anyhow::bail!(
                            "comparison method {method} failed after {} attempts, {} successes, {} failed probes: {error}",
                            down_samples.attempted,
                            down_samples.samples.len(),
                            down_samples.attempted - down_samples.samples.len()
                        );
                    }
                }
                anyhow::ensure!(
                    !key_down(vk),
                    "key release unconfirmed between comparison methods"
                );
            }
            // Check every eight probes so a short initial burst cannot qualify.
            if index % 8 == 0 {
                let deadline = Instant::now();
                while delivered.load(AtomicOrdering::Relaxed) == before
                    && deadline.elapsed() < Duration::from_millis(250)
                {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                anyhow::ensure!(
                    delivered.load(AtomicOrdering::Relaxed) > before,
                    "synthetic video delivery stalled"
                );
            }
        }
        // A pong confirms the server finished every earlier control frame
        // before the interval counters are read.
        ws_send_frame(&mut websocket, 9, b"measurement-end").await?;
        ws_recv_opcode(&mut websocket).await?;
        let ws_timing = crate::input_timing::delta(&crate::server::WS_CONTROL_TIMING, ws_before);
        let fast_key_stats =
            crate::input_timing::delta(&crate::session_input::FAST_KEY_STATS, fast_before);
        let ws_client_timing = [
            crate::input_timing::snapshot(&WS_CLIENT_TIMING[0]),
            crate::input_timing::snapshot(&WS_CLIENT_TIMING[1]),
        ];
        let binary_ws_timing =
            crate::input_timing::delta(&crate::server::WS_BINARY_CONTROL_TIMING, binary_before);
        let direct_dispatch_stats = crate::input_timing::snapshot(&DIRECT_DISPATCH_STATS);
        anyhow::ensure!(
            ws_timing[0] == (downs.attempted * 2) as u64
                && binary_ws_timing[0]
                    == ((binary_downs.attempted + sequenced_downs.attempted) * 2) as u64,
            "server profiling did not cover all text and binary input edges"
        );
        let video_bytes = delivered.load(AtomicOrdering::Relaxed) - video_before;
        let video_seconds = video_started.elapsed().as_secs_f64();
        anyhow::ensure!(
            video_bytes as f64 / video_seconds >= 1_000_000.0,
            "insufficient synthetic video delivery: {video_bytes} bytes in {video_seconds:.3}s"
        );
        let summaries = std::collections::BTreeMap::from([
            ("websocket_gaming.key_down_text_path", downs.summary()?),
            (
                "websocket_gaming.key_down_binary_path",
                binary_downs.summary()?,
            ),
            ("websocket_gaming.key_up_binary_path", binary_ups.summary()?),
            ("websocket_gaming.key_up_text_path", ups.summary()?),
            (
                "websocket_gaming.websocket_ping_roundtrip",
                pings.summary()?,
            ),
            (
                "websocket_gaming.key_down_sequenced_udp",
                sequenced_downs.summary()?,
            ),
            (
                "websocket_gaming.key_up_sequenced_udp",
                sequenced_ups.summary()?,
            ),
            (
                "websocket_gaming.key_down_direct_floor",
                direct_downs.summary()?,
            ),
            (
                "websocket_gaming.key_up_direct_floor",
                direct_ups.summary()?,
            ),
        ]);
        let server_timing = |values: [u64; 8]| {
            serde_json::json!({
                "edges":values[0], "parse_ns":values[1], "decode_ns":values[2], "handle_ns":values[3],
                "before_handle_us":values[4], "receive_to_handled_us":values[5],
            })
        };
        let client_timing = |values: [u64; 5]| {
            serde_json::json!({
                "edges":values[0], "serialization_ns":values[1], "max_serialization_ns":values[2],
                "send_ns":values[3], "max_send_ns":values[4],
            })
        };
        let report = serde_json::json!({
            "summaries": summaries,
            "ws_text_control_timing":server_timing(ws_timing),
            "ws_binary_control_timing":server_timing(binary_ws_timing),
            "ws_client_timing":{"text":client_timing(ws_client_timing[0]), "binary":client_timing(ws_client_timing[1])},
            "fast_key_stats":{
                "attempts":fast_key_stats[0], "ordering_busy":fast_key_stats[1], "lock_busy":fast_key_stats[2],
                "recheck_busy":fast_key_stats[3], "dispatched":fast_key_stats[4], "dispatch_ns":fast_key_stats[5], "max_dispatch_ns":fast_key_stats[6],
                "under_10us":fast_key_stats[7], "under_50us":fast_key_stats[8], "under_200us":fast_key_stats[9], "at_least_200us":fast_key_stats[10],
            },
            "direct_dispatch_stats":{
                "down":{"edges":direct_dispatch_stats[0], "dispatch_ns":direct_dispatch_stats[1], "max_dispatch_ns":direct_dispatch_stats[2]},
                "up":{"edges":direct_dispatch_stats[3], "dispatch_ns":direct_dispatch_stats[4], "max_dispatch_ns":direct_dispatch_stats[5]},
            },
            "video":{"workload":"synthetic 1080p60 gaming UDP", "fps":60, "target_kbps":25000, "delivered_bytes":video_bytes, "measurement_seconds":video_seconds},
        });
        println!(
            "websocket-input-benchmark {}",
            serde_json::to_string_pretty(&report)?
        );
        if let Some(path) = std::env::var_os("NANOCTL_INPUT_BENCH_OUT") {
            std::fs::write(path, serde_json::to_vec_pretty(&report)?)?;
        }
        ws_send_text(&mut websocket, r#"{"type":"end"}"#).await?;
        drop(websocket);
        stop.store(true, AtomicOrdering::Release);
        owner.guard.stop().await?;
        owner.server.as_mut().unwrap().stop()?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "benchmark moves the real cursor and injects real input"]
    async fn windows_websocket_gaming_input_latency_benchmark() {
        let _allocations = crate::test_alloc::AllocationCountingGuard::disabled();
        run_websocket_scenario().await.unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn websocket_reader_consumes_short_16bit_and_64bit_payloads() {
        for (tag, len) in [(7u8, 7usize), (126, 300), (127, 70_000)] {
            let payload = vec![b'x'; len];
            let mut bytes = vec![0x81, tag];
            match tag {
                126 => bytes.extend_from_slice(&(len as u16).to_be_bytes()),
                127 => bytes.extend_from_slice(&(len as u64).to_be_bytes()),
                _ => {}
            }
            bytes.extend_from_slice(&payload);
            bytes.extend_from_slice(&[0x8a, 1, b'p']);
            let mut reader = bytes.as_slice();
            assert_eq!(read_ws_frame(&mut reader).await.unwrap(), (1, payload));
            assert_eq!(read_ws_frame(&mut reader).await.unwrap(), (10, vec![b'p']));
            assert!(reader.is_empty());
        }
    }

    #[tokio::test]
    async fn websocket_reader_rejects_fragmentation_and_oversized_frames() {
        for bytes in [
            &[0x01, 0][..],
            &[0x81, 127, 0, 0, 0, 0, 0, 0x20, 0, 0][..],
            &[0x89, 126, 0, 126][..],
        ] {
            assert!(read_ws_frame(&mut &bytes[..]).await.is_err());
        }
    }

    #[test]
    fn rejects_empty_and_insufficient_probe_coverage() {
        let mut measurements = Measurements::default();
        assert!(measurements.summary().is_err());
        for _ in 0..10 {
            measurements.record(None);
        }
        assert!(measurements.summary().is_err());
        for _ in 0..80 {
            measurements.record(Some(Duration::from_millis(1)));
        }
        assert!(measurements.summary().is_err());
        for _ in 0..10 {
            measurements.record(Some(Duration::from_millis(1)));
        }
        let summary = measurements.summary().unwrap();
        assert_eq!(
            (summary.attempted, summary.succeeded, summary.timed_out),
            (100, 90, 10)
        );
        assert_eq!(summary.mean_ms, 1.0);
    }

    #[test]
    fn summarizes_successes_without_counting_timeouts_as_zero_latency() {
        let mut measurements = Measurements::default();
        for ms in 1..=9 {
            measurements.record(Some(Duration::from_millis(ms)));
        }
        measurements.record(None);
        let summary = measurements.summary().unwrap();
        assert_eq!(
            (summary.attempted, summary.succeeded, summary.timed_out),
            (10, 9, 1)
        );
        assert_eq!(summary.mean_ms, 5.0);
        assert_eq!(summary.p50_ms, 5.0);
        assert_eq!(summary.p95_ms, 9.0);
        assert_eq!(summary.p99_ms, 9.0);
        assert_eq!(summary.max_ms, 9.0);
    }
}
