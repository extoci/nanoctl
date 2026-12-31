//! Plays haptic sound on a Bluetooth DualSense.
//!
//! On Bluetooth the controller has no sound device, but takes the same sound in
//! HID output report 0x32.
//!
//! Sony does not document the report. The layout was first published by SAxense
//! (<https://github.com/egormanga/SAxense>). This code is written from
//! descriptions of it, not from that source.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use hidapi::HidDevice;

use crate::dualsense::crc32_bt_output;
use crate::haptics::RATE_HZ;

const REPORT_LEN: usize = 142;
/// Stereo samples in one report, two bytes each.
const REPORT_FRAMES: usize = 32;
const REPORT_INTERVAL: Duration =
    Duration::from_nanos(1_000_000_000 * REPORT_FRAMES as u64 / RATE_HZ as u64);
/// How much the controller itself keeps in reserve, about 70 ms. Others measured
/// dropouts at half of this, because Bluetooth writes can stall.
const CONTROLLER_BUFFER: u8 = 0x40;
/// Play once this much is waiting, so uneven network arrival causes no gaps.
const START_FRAMES: usize = 64;
/// Never fall further behind the game than this (64 ms).
const MAX_FRAMES: usize = 192;
/// No new sound for this long means that an effect ended.
const ARRIVAL_GAP: Duration = Duration::from_millis(25);
/// About 250 ms of silence after an effect. Without it the controller cuts off
/// or repeats the end.
const TAIL_REPORTS: u32 = 24;
const MAX_FAILURES: u32 = 20;

/// Cuts the arriving sound into reports, one per `REPORT_INTERVAL`.
#[derive(Default)]
struct Stream {
    samples: VecDeque<u8>,
    arrived: Option<Instant>,
    /// Enough sound is waiting to play without a gap.
    flowing: bool,
    /// Reports are going out, with sound or with the silence after it.
    active: bool,
    quiet: u32,
    sequence: u8,
    counter: u8,
}

impl Stream {
    fn push(&mut self, samples: &[u8], now: Instant) {
        self.samples.extend(samples);
        self.arrived = Some(now);
        if self.samples.len() > MAX_FRAMES * 2 {
            self.samples.drain(..self.samples.len() - START_FRAMES * 2);
        }
    }

    fn next(&mut self, now: Instant) -> Option<[u8; REPORT_LEN]> {
        let frames = self.samples.len() / 2;
        let ended = self
            .arrived
            .is_none_or(|at| now.duration_since(at) >= ARRIVAL_GAP);
        let needed = if self.flowing {
            REPORT_FRAMES
        } else {
            START_FRAMES
        };
        self.flowing = frames >= needed || (frames > 0 && ended);
        let mut pcm = [0; REPORT_FRAMES * 2];
        if self.flowing {
            if !self.active {
                self.active = true;
                self.counter = 0;
            }
            self.quiet = 0;
            let len = self.samples.len().min(pcm.len());
            for (to, from) in pcm.iter_mut().zip(self.samples.drain(..len)) {
                *to = from;
            }
        } else if !self.active {
            return None;
        } else {
            self.quiet += 1;
            if self.quiet > TAIL_REPORTS {
                self.active = false;
                return None;
            }
        }
        let report = encode_report(self.sequence, self.counter, &pcm);
        self.sequence = self.sequence.wrapping_add(1);
        self.counter = self.counter.wrapping_add(1);
        Some(report)
    }
}

fn encode_report(sequence: u8, counter: u8, pcm: &[u8; REPORT_FRAMES * 2]) -> [u8; REPORT_LEN] {
    let mut out = [0; REPORT_LEN];
    out[0] = 0x32;
    out[1] = sequence << 4;
    // Stream settings, 7 bytes.
    out[2..5].copy_from_slice(&[0x91, 7, 0xfe]);
    out[9] = CONTROLLER_BUFFER;
    out[10] = counter;
    // Signed 8-bit samples, left then right.
    out[11..13].copy_from_slice(&[0x92, pcm.len() as u8]);
    out[13..13 + pcm.len()].copy_from_slice(pcm);
    let crc = crc32_bt_output(&out[..REPORT_LEN - 4]);
    out[REPORT_LEN - 4..].copy_from_slice(&crc.to_le_bytes());
    out
}

#[derive(Default)]
struct Shared {
    stream: Mutex<Stream>,
    wake: Condvar,
    stop: AtomicBool,
    failed: AtomicBool,
}

impl Shared {
    fn stream(&self) -> MutexGuard<'_, Stream> {
        self.stream.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Plays haptics on one Bluetooth DualSense. Bluetooth writes can block for tens
/// of milliseconds, so they run on their own thread and their own handle, where
/// they cannot delay the controller's input.
pub struct Player {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl Player {
    pub fn start(device: HidDevice) -> Option<Self> {
        let shared = Arc::new(Shared::default());
        let worker = thread::Builder::new()
            .name("nanoctl-haptics".into())
            .spawn({
                let shared = shared.clone();
                move || {
                    crate::relative_mouse_relay::elevate_input_thread_priority();
                    play(&shared, |report| {
                        device
                            .write(report)
                            .map(drop)
                            .map_err(|error| error.to_string())
                    });
                }
            })
            .ok()?;
        Some(Self {
            shared,
            worker: Some(worker),
        })
    }

    /// False when the controller does not take haptics.
    pub fn push(&self, samples: &[u8]) -> bool {
        if self.shared.failed.load(Ordering::Acquire) {
            return false;
        }
        self.shared.stream().push(samples, Instant::now());
        self.shared.wake.notify_one();
        true
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        {
            let _stream = self.shared.stream();
            self.shared.stop.store(true, Ordering::Release);
        }
        self.shared.wake.notify_one();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn play(shared: &Shared, mut write: impl FnMut(&[u8]) -> Result<(), String>) {
    let mut due = Instant::now();
    let mut failures = 0;
    loop {
        let report = {
            let mut stream = shared.stream();
            loop {
                if shared.stop.load(Ordering::Acquire) {
                    return;
                }
                if let Some(report) = stream.next(Instant::now()) {
                    break report;
                }
                stream = if stream.samples.is_empty() {
                    shared.wake.wait(stream)
                } else {
                    shared
                        .wake
                        .wait_timeout(stream, Duration::from_millis(2))
                        .map(|(stream, _)| stream)
                        .map_err(|error| std::sync::PoisonError::new(error.into_inner().0))
                }
                .unwrap_or_else(|e| e.into_inner());
            }
        };
        match write(&report) {
            Ok(()) => failures = 0,
            Err(error) => {
                failures += 1;
                if failures == MAX_FAILURES {
                    crate::recorder::note(
                        "haptics.player",
                        || serde_json::json!({ "failed": error }),
                    );
                    shared.failed.store(true, Ordering::Release);
                    return;
                }
            }
        }
        // Keep the pace, but never catch up with a burst after a stall or a pause.
        let now = Instant::now();
        due += REPORT_INTERVAL;
        if due + REPORT_INTERVAL < now {
            due = now;
        }
        thread::sleep(due.saturating_duration_since(now));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_has_the_controllers_layout() {
        let mut pcm = [0; 64];
        pcm[0] = 100;
        pcm[63] = -5_i8 as u8;
        let report = encode_report(0x1a, 7, &pcm);
        assert_eq!(
            report[..13],
            [0x32, 0xa0, 0x91, 7, 0xfe, 0, 0, 0, 0, 0x40, 7, 0x92, 64]
        );
        assert_eq!((report[13], report[76]), (100, 0xfb));
        assert!(report[77..138].iter().all(|byte| *byte == 0));
        assert_eq!(report[138..], crc32_bt_output(&report[..138]).to_le_bytes());
    }

    /// The host sends 30 samples every 10 ms. The network delays each frame by
    /// 0 to 18 ms, which must not cut the effect or change its order.
    #[test]
    fn uneven_arrival_plays_every_sample_in_order_without_gaps() {
        let start = Instant::now();
        let mut stream = Stream::default();
        let mut arrivals = Vec::new();
        for index in 0..200_u64 {
            let delay = [0, 7, 18, 3, 11, 15][index as usize % 6];
            let at = (index * 10 + delay).max(arrivals.last().copied().unwrap_or(0));
            arrivals.push(at);
        }
        let mut sent = Vec::new();
        let mut played = Vec::new();
        let mut next_arrival = 0;
        for tick in 0..260_u32 {
            let now = start + REPORT_INTERVAL * tick;
            while let Some(at) = arrivals.get(next_arrival)
                && start + Duration::from_millis(*at) <= now
            {
                // Never zero, so silence in the output is a gap.
                let samples: Vec<u8> = (0..60)
                    .map(|sample| ((next_arrival * 60 + sample) % 255 + 1) as u8)
                    .collect();
                stream.push(&samples, start + Duration::from_millis(*at));
                sent.extend(samples);
                next_arrival += 1;
            }
            if let Some(report) = stream.next(now) {
                played.extend_from_slice(&report[13..77]);
            }
        }
        assert_eq!(played[..sent.len()], sent);
        // Then the silent tail, and nothing after it.
        assert!(played[sent.len()..].iter().all(|sample| *sample == 0));
        assert!(played.len() >= sent.len() + TAIL_REPORTS as usize * 64);
        assert!(!stream.active);
    }

    #[test]
    fn a_stalled_controller_skips_old_sound_and_a_tap_still_plays() {
        let start = Instant::now();
        let mut stream = Stream::default();
        for index in 0..30_u8 {
            stream.push(&[index + 1; 60], start);
            assert!(stream.samples.len() <= MAX_FRAMES * 2);
        }
        assert_eq!(stream.samples.back(), Some(&30));

        let mut stream = Stream::default();
        stream.push(&[9; 60], start);
        assert!(stream.next(start).is_none());
        let report = stream.next(start + ARRIVAL_GAP).unwrap();
        assert_eq!(report[13..73], [9; 60]);
        assert_eq!(report[73..77], [0; 4]);
    }

    #[test]
    fn a_stuck_write_never_blocks_the_input_thread() {
        let shared = Arc::new(Shared::default());
        let (started, starts) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let worker = thread::spawn({
            let shared = shared.clone();
            move || {
                play(&shared, |report| {
                    let _ = started.send(report.len());
                    let _ = released.recv();
                    Ok(())
                })
            }
        });
        let player = Player {
            shared,
            worker: Some(worker),
        };
        assert!(player.push(&[1; 128]));
        assert_eq!(starts.recv(), Ok(REPORT_LEN));
        // The write hangs until `release` goes away, so a push that waited for
        // it would hang here too.
        for _ in 0..20 {
            assert!(player.push(&[1; 60]));
        }
        drop(release);
    }
}
