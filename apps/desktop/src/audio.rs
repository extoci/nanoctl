use anyhow::{Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const INPUT_RATE: u32 = 48_000;
const INPUT_CHANNELS: usize = 2;
const OPUS_FRAME_SAMPLES: usize = 960; // 20 ms at 48 kHz
const MAX_OPUS_DECODE_FRAMES: usize = 5760;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingAudioPacket {
    pub timestamp: u32,
    pub opus: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlayoutFrame {
    Packet(PendingAudioPacket),
    Concealment,
}

/// Sequence and timing policy for 20 ms UDP Opus audio.
/// Primes a 40 ms reserve before starting playback, bounds queued/pending audio
/// to keep latency low, discards stale/duplicate packets, and conceals up to
/// two consecutive missing frames before jumping to the nearest live packet.
pub struct OpusAudioPlayout {
    pub queued_buffers: usize,
    pub is_playing: bool,
    pub expected_sequence: Option<u32>,
    pub queued_until: Option<Instant>,
    pub pending: HashMap<u32, PendingAudioPacket>,
    priming_deadline: Option<Instant>,
    primed_duration: Duration,
    concealed_frames: usize,
    last_arrival: Option<Instant>,
}

impl Default for OpusAudioPlayout {
    fn default() -> Self {
        Self::new()
    }
}

impl OpusAudioPlayout {
    pub const FRAME_DURATION: Duration = Duration::from_millis(20);
    pub const RESERVE_DURATION: Duration = Duration::from_millis(40);
    pub const SCHEDULING_MARGIN: Duration = Duration::from_millis(10);
    pub const DTX_RESET_GAP: Duration = Duration::from_millis(150);
    pub const MAX_QUEUED_BUFFERS: usize = 3;
    pub const MAX_PENDING_PACKETS: usize = 3;
    pub const MAX_CONCEALED_FRAMES: usize = 2;

    pub fn new() -> Self {
        Self {
            queued_buffers: 0,
            is_playing: false,
            expected_sequence: None,
            queued_until: None,
            pending: HashMap::new(),
            priming_deadline: None,
            primed_duration: Duration::ZERO,
            concealed_frames: 0,
            last_arrival: None,
        }
    }

    pub fn reset(&mut self) {
        self.queued_buffers = 0;
        self.is_playing = false;
        self.expected_sequence = None;
        self.queued_until = None;
        self.pending.clear();
        self.priming_deadline = None;
        self.primed_duration = Duration::ZERO;
        self.concealed_frames = 0;
        self.last_arrival = None;
    }

    pub fn receive(&mut self, sequence: u32, timestamp: u32, opus: Vec<u8>, now: Instant) {
        if let Some(last) = self.last_arrival {
            if now.saturating_duration_since(last) > Self::DTX_RESET_GAP {
                self.pending.clear();
                self.expected_sequence = None;
            }
        }
        if let Some(expected) = self.expected_sequence {
            let distance = sequence.wrapping_sub(expected) as i32;
            if distance < 0 {
                return;
            }
        } else {
            self.expected_sequence = Some(sequence);
        }
        self.last_arrival = Some(now);
        self.pending
            .insert(sequence, PendingAudioPacket { timestamp, opus });
        if self.pending.len() > Self::MAX_PENDING_PACKETS {
            if let Some(expected) = self.expected_sequence {
                let mut ordered: Vec<u32> = self.pending.keys().copied().collect();
                ordered.sort_by_key(|seq| seq.wrapping_sub(expected));
                let trim = ordered.len() - Self::MAX_PENDING_PACKETS;
                for &old in &ordered[..trim] {
                    self.pending.remove(&old);
                }
                self.expected_sequence = Some(ordered[trim]);
            }
        }
    }

    pub fn next_frame(&mut self, now: Instant) -> Option<PlayoutFrame> {
        if self.queued_buffers >= Self::MAX_QUEUED_BUFFERS {
            return None;
        }
        let sequence = self.expected_sequence?;
        if let Some(packet) = self.pending.get(&sequence) {
            return Some(PlayoutFrame::Packet(packet.clone()));
        }
        if self.queued_buffers == 0 || self.concealed_frames >= Self::MAX_CONCEALED_FRAMES {
            let next = self
                .pending
                .keys()
                .copied()
                .min_by_key(|seq| seq.wrapping_sub(sequence))?;
            let packet = self.pending.get(&next)?.clone();
            self.expected_sequence = Some(next);
            return Some(PlayoutFrame::Packet(packet));
        }
        let deadline = self.next_wakeup()?;
        if now >= deadline {
            return Some(PlayoutFrame::Concealment);
        }
        None
    }

    /// Commits a scheduled frame. Returns `true` when the 40 ms reserve is ready
    /// and audio output should start/resume.
    pub fn did_schedule(&mut self, duration: Duration, concealed: bool, now: Instant) -> bool {
        debug_assert!(self.queued_buffers < Self::MAX_QUEUED_BUFFERS);
        let Some(sequence) = self.expected_sequence else {
            return false;
        };
        self.pending.remove(&sequence);
        self.expected_sequence = Some(sequence.wrapping_add(1));
        self.concealed_frames = if concealed {
            self.concealed_frames + 1
        } else {
            0
        };
        self.queued_buffers += 1;
        if self.is_playing {
            self.queued_until = Some(self.queued_until.unwrap_or(now) + duration);
            return false;
        }
        self.primed_duration += duration;
        if self.priming_deadline.is_none() {
            self.priming_deadline = Some(now + Self::RESERVE_DURATION);
        }
        if self.primed_duration + Duration::from_micros(1) < Self::RESERVE_DURATION {
            return false;
        }
        self.is_playing = true;
        self.queued_until = Some(now + self.primed_duration);
        self.priming_deadline = None;
        true
    }

    pub fn did_complete(&mut self) {
        if self.queued_buffers == 0 {
            return;
        }
        self.queued_buffers -= 1;
        if self.queued_buffers == 0 {
            self.is_playing = false;
            self.queued_until = None;
            self.priming_deadline = None;
            self.primed_duration = Duration::ZERO;
        }
    }

    pub fn next_wakeup(&self) -> Option<Instant> {
        if self.queued_buffers == 0
            || self.queued_buffers >= Self::MAX_QUEUED_BUFFERS
            || self.concealed_frames >= Self::MAX_CONCEALED_FRAMES
        {
            return None;
        }
        if let Some(until) = self.queued_until {
            return Some(until.checked_sub(Self::SCHEDULING_MARGIN).unwrap_or(until));
        }
        self.priming_deadline
    }
}

/// Smoothly fades out on dropped Opus packets and fades back in on recovery so
/// single-packet UDP drops do not produce hard-zero clicks/pops.
pub struct OpusAudioConcealer {
    channels: usize,
    last_tail: Vec<f32>,
    needs_fade_in: bool,
}

impl OpusAudioConcealer {
    pub const FADE_OUT_FRAMES: usize = 240; // 5 ms at 48 kHz
    pub const FADE_IN_FRAMES: usize = 96; // 2 ms at 48 kHz

    pub fn new(channels: usize) -> Self {
        let ch = channels.max(1);
        Self {
            channels: ch,
            last_tail: Vec::with_capacity(Self::FADE_OUT_FRAMES * ch),
            needs_fade_in: false,
        }
    }

    pub fn reset(&mut self) {
        self.last_tail.clear();
        self.needs_fade_in = false;
    }

    /// Records the trailing samples of a valid decoded interleaved PCM frame
    /// and applies a short linear fade-in if the previous frame was concealed.
    pub fn process_decoded(&mut self, pcm: &mut [f32]) {
        let frames = pcm.len() / self.channels;
        if frames == 0 {
            return;
        }
        if self.needs_fade_in {
            let ramp = Self::FADE_IN_FRAMES.min(frames);
            for i in 0..ramp {
                let gain = i as f32 / ramp as f32;
                let base = i * self.channels;
                for ch in 0..self.channels {
                    pcm[base + ch] *= gain;
                }
            }
            self.needs_fade_in = false;
        }
        let tail_frames = Self::FADE_OUT_FRAMES.min(frames);
        let start = (frames - tail_frames) * self.channels;
        self.last_tail.clear();
        self.last_tail
            .extend_from_slice(&pcm[start..frames * self.channels]);
    }

    /// Writes a concealed interleaved PCM frame: mirrors and smoothly fades the
    /// previous frame's tail to zero on the first drop, then emits silence on
    /// consecutive drops so the waveform stays continuous without buzzing.
    pub fn write_concealed(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        let total_frames = out.len() / self.channels;
        let tail_frames = self.last_tail.len() / self.channels;
        if tail_frames > 0 && total_frames > 0 {
            let ramp = tail_frames.min(total_frames);
            for i in 0..ramp {
                let gain = (ramp - i) as f32 / ramp as f32;
                let src_frame = tail_frames - 1 - i;
                let src_base = src_frame * self.channels;
                let dst_base = i * self.channels;
                for ch in 0..self.channels {
                    out[dst_base + ch] = self.last_tail[src_base + ch] * gain;
                }
            }
            self.last_tail.clear();
        }
        self.needs_fade_in = true;
    }
}

struct SharedAudioBuffer {
    samples: VecDeque<f32>,
    playing: bool,
}

pub struct AudioPlayer {
    shared: Arc<Mutex<SharedAudioBuffer>>,
    decoder: opus::Decoder,
    playout: OpusAudioPlayout,
    concealer: OpusAudioConcealer,
    enabled: bool,
    last_timestamp: Option<u32>,
    output_rate: u32,
    output_channels: usize,
    pcm_scratch: Vec<f32>,
    resample_scratch: Vec<f32>,
    mapped_scratch: Vec<f32>,
    _stream: cpal::Stream,
}

impl AudioPlayer {
    pub fn start() -> Result<Self> {
        let host = cpal::default_host();
        let Some(device) = host.default_output_device() else {
            bail!("No audio output device")
        };
        let supported = device.default_output_config()?;
        if supported.sample_format() != cpal::SampleFormat::F32 {
            bail!("Audio output does not use f32 samples")
        }
        let config: cpal::StreamConfig = supported.into();
        let output_rate = config.sample_rate.0;
        let output_channels = config.channels as usize;
        let cap_samples = (output_rate as usize / 10) * output_channels;
        let shared = Arc::new(Mutex::new(SharedAudioBuffer {
            samples: VecDeque::with_capacity(cap_samples),
            playing: false,
        }));
        let reader = shared.clone();
        let stream = device.build_output_stream(
            &config,
            move |data: &mut [f32], _| {
                // Never block the real-time audio callback on lock contention.
                let Ok(mut buf) = reader.try_lock() else {
                    data.fill(0.0);
                    return;
                };
                if !buf.playing {
                    data.fill(0.0);
                    return;
                }
                for sample in data.iter_mut() {
                    if let Some(s) = buf.samples.pop_front() {
                        *sample = s;
                    } else {
                        *sample = 0.0;
                        buf.playing = false;
                    }
                }
            },
            |_| {},
            None,
        )?;
        stream.play()?;
        Ok(Self {
            shared,
            decoder: opus::Decoder::new(INPUT_RATE, opus::Channels::Stereo)?,
            playout: OpusAudioPlayout::new(),
            concealer: OpusAudioConcealer::new(INPUT_CHANNELS),
            enabled: true,
            last_timestamp: None,
            output_rate,
            output_channels,
            pcm_scratch: vec![0.0f32; MAX_OPUS_DECODE_FRAMES * INPUT_CHANNELS],
            resample_scratch: Vec::with_capacity(OPUS_FRAME_SAMPLES * INPUT_CHANNELS * 2),
            mapped_scratch: Vec::with_capacity(OPUS_FRAME_SAMPLES * output_channels * 2),
            _stream: stream,
        })
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        self.reset_playout();
    }

    pub fn push_packet(&mut self, sequence: u32, timestamp: u32, opus: &[u8], now: Instant) {
        if !self.enabled || opus.is_empty() {
            return;
        }
        self.playout
            .receive(sequence, timestamp, opus.to_vec(), now);
        self.drain_ready(now);
    }

    pub fn poll(&mut self, now: Instant) {
        if !self.enabled {
            return;
        }
        self.drain_ready(now);
    }

    fn reset_playout(&mut self) {
        self.playout.reset();
        self.concealer.reset();
        self.last_timestamp = None;
        if let Ok(decoder) = opus::Decoder::new(INPUT_RATE, opus::Channels::Stereo) {
            self.decoder = decoder;
        }
        if let Ok(mut buf) = self.shared.lock() {
            buf.samples.clear();
            buf.playing = false;
        }
    }

    fn sync_completed_buffers(&mut self) {
        let samples_per_frame_slot =
            ((OPUS_FRAME_SAMPLES * self.output_rate as usize) / INPUT_RATE as usize).max(1)
                * self.output_channels;
        let remaining_buffers = if let Ok(buf) = self.shared.lock() {
            if buf.samples.is_empty() {
                0
            } else {
                buf.samples.len().div_ceil(samples_per_frame_slot)
            }
        } else {
            return;
        };
        while self.playout.queued_buffers > remaining_buffers {
            self.playout.did_complete();
        }
    }

    fn drain_ready(&mut self, now: Instant) {
        self.sync_completed_buffers();
        while let Some(frame) = self.playout.next_frame(now) {
            let (decoded_frames, concealed) = match frame {
                PlayoutFrame::Packet(pkt) => {
                    if let Some(last) = self.last_timestamp {
                        if pkt.timestamp.wrapping_sub(last) > (OPUS_FRAME_SAMPLES as u32) * 4 {
                            if let Ok(decoder) =
                                opus::Decoder::new(INPUT_RATE, opus::Channels::Stereo)
                            {
                                self.decoder = decoder;
                            }
                        }
                    }
                    self.last_timestamp = Some(pkt.timestamp);
                    match self
                        .decoder
                        .decode_float(&pkt.opus, &mut self.pcm_scratch, false)
                    {
                        Ok(frames) if frames > 0 => {
                            let len = frames * INPUT_CHANNELS;
                            self.concealer.process_decoded(&mut self.pcm_scratch[..len]);
                            (frames, false)
                        }
                        _ => {
                            let len = OPUS_FRAME_SAMPLES * INPUT_CHANNELS;
                            self.concealer.write_concealed(&mut self.pcm_scratch[..len]);
                            (OPUS_FRAME_SAMPLES, true)
                        }
                    }
                }
                PlayoutFrame::Concealment => {
                    let len = OPUS_FRAME_SAMPLES * INPUT_CHANNELS;
                    self.concealer.write_concealed(&mut self.pcm_scratch[..len]);
                    (OPUS_FRAME_SAMPLES, true)
                }
            };

            let pcm_len = decoded_frames * INPUT_CHANNELS;
            let duration = Duration::from_secs_f64(decoded_frames as f64 / f64::from(INPUT_RATE));
            let should_start = self.playout.did_schedule(duration, concealed, now);

            let cap_samples = ((self.output_rate as usize * 80) / 1000) * self.output_channels;
            if self.output_rate == INPUT_RATE && self.output_channels == INPUT_CHANNELS {
                if let Ok(mut buf) = self.shared.lock() {
                    buf.samples.extend(&self.pcm_scratch[..pcm_len]);
                    while buf.samples.len() > cap_samples {
                        buf.samples.pop_front();
                    }
                    if should_start {
                        buf.playing = true;
                    }
                }
            } else {
                resample_and_map(
                    &self.pcm_scratch[..pcm_len],
                    INPUT_RATE,
                    self.output_rate,
                    self.output_channels,
                    &mut self.resample_scratch,
                    &mut self.mapped_scratch,
                );
                if let Ok(mut buf) = self.shared.lock() {
                    buf.samples.extend(&self.mapped_scratch);
                    while buf.samples.len() > cap_samples {
                        buf.samples.pop_front();
                    }
                    if should_start {
                        buf.playing = true;
                    }
                }
            }
        }
    }
}

fn resample_and_map(
    stereo_in: &[f32],
    input_rate: u32,
    output_rate: u32,
    output_channels: usize,
    resample_scratch: &mut Vec<f32>,
    mapped_scratch: &mut Vec<f32>,
) {
    let in_frames = stereo_in.len() / INPUT_CHANNELS;
    if in_frames == 0 || output_channels == 0 {
        mapped_scratch.clear();
        return;
    }
    let out_frames = (in_frames * output_rate as usize) / input_rate as usize;
    if out_frames == 0 {
        mapped_scratch.clear();
        return;
    }
    resample_scratch.clear();
    if output_rate == input_rate {
        resample_scratch.extend_from_slice(stereo_in);
    } else {
        resample_scratch.reserve(out_frames * INPUT_CHANNELS);
        let denom = out_frames.saturating_sub(1).max(1) as f32;
        let max_idx = in_frames.saturating_sub(1);
        for out in 0..out_frames {
            let pos = out as f32 * max_idx as f32 / denom;
            let idx = pos.floor() as usize;
            let frac = pos - idx as f32;
            let next = (idx + 1).min(max_idx);
            for ch in 0..INPUT_CHANNELS {
                let a = stereo_in[idx * INPUT_CHANNELS + ch];
                let b = stereo_in[next * INPUT_CHANNELS + ch];
                resample_scratch.push(a + (b - a) * frac);
            }
        }
    }
    mapped_scratch.clear();
    mapped_scratch.reserve(out_frames * output_channels);
    for frame in resample_scratch.chunks_exact(INPUT_CHANNELS) {
        if output_channels == 1 {
            mapped_scratch.push((frame[0] + frame[1]) * 0.5);
        } else {
            for ch in 0..output_channels {
                mapped_scratch.push(frame[ch.min(1)]);
            }
        }
    }
}

// CoreAudio/WASAPI stream objects are owned solely by the player and their callbacks only touch
// the lock-protected buffer. Moving ownership to the UDP reader task is safe.
unsafe impl Send for AudioPlayer {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playout_primes_40ms_reserve_and_reorders_packets() {
        let t0 = Instant::now();
        let mut playout = OpusAudioPlayout::new();

        // Packet 0 arrives -> schedules but does not start yet (only 20 ms primed)
        playout.receive(0, 0, vec![1, 2], t0);
        assert!(matches!(
            playout.next_frame(t0),
            Some(PlayoutFrame::Packet(p)) if p.opus == [1, 2]
        ));
        assert!(!playout.did_schedule(OpusAudioPlayout::FRAME_DURATION, false, t0));
        assert!(!playout.is_playing);

        // Packet 2 arrives out of order before packet 1 -> held until packet 1 or deadline
        playout.receive(2, 1920, vec![5, 6], t0 + Duration::from_millis(5));
        assert_eq!(playout.next_frame(t0 + Duration::from_millis(5)), None);

        // Packet 1 arrives -> drains 1 (starts playback at 40 ms reserve) then 2
        playout.receive(1, 960, vec![3, 4], t0 + Duration::from_millis(10));
        assert!(matches!(
            playout.next_frame(t0 + Duration::from_millis(10)),
            Some(PlayoutFrame::Packet(p)) if p.opus == [3, 4]
        ));
        assert!(playout.did_schedule(
            OpusAudioPlayout::FRAME_DURATION,
            false,
            t0 + Duration::from_millis(10)
        ));
        assert!(playout.is_playing);
        assert!(matches!(
            playout.next_frame(t0 + Duration::from_millis(10)),
            Some(PlayoutFrame::Packet(p)) if p.opus == [5, 6]
        ));
        assert!(!playout.did_schedule(
            OpusAudioPlayout::FRAME_DURATION,
            false,
            t0 + Duration::from_millis(10)
        ));
        assert_eq!(playout.queued_buffers, 3);
        // Queue full at 3 buffers -> bounded latency
        playout.receive(3, 2880, vec![7, 8], t0 + Duration::from_millis(12));
        assert_eq!(playout.next_frame(t0 + Duration::from_millis(12)), None);
    }

    #[test]
    fn playout_conceals_missing_packet_and_bounds_consecutive_plc() {
        let t0 = Instant::now();
        let mut playout = OpusAudioPlayout::new();

        // Prime two frames so playback is active
        playout.receive(10, 0, vec![1], t0);
        let _ = playout.next_frame(t0);
        playout.did_schedule(OpusAudioPlayout::FRAME_DURATION, false, t0);
        playout.receive(11, 960, vec![2], t0);
        let _ = playout.next_frame(t0);
        assert!(playout.did_schedule(OpusAudioPlayout::FRAME_DURATION, false, t0));

        // Packet 12 is lost; packet 15 arrives later
        playout.did_complete();
        let wakeup = playout.next_wakeup().expect("scheduled wakeup");
        assert_eq!(playout.next_frame(wakeup), Some(PlayoutFrame::Concealment));
        playout.did_schedule(OpusAudioPlayout::FRAME_DURATION, true, wakeup);

        // Second consecutive concealment
        playout.did_complete();
        let wakeup2 = playout.next_wakeup().expect("second wakeup");
        assert_eq!(playout.next_frame(wakeup2), Some(PlayoutFrame::Concealment));
        playout.did_schedule(OpusAudioPlayout::FRAME_DURATION, true, wakeup2);

        // After MAX_CONCEALED_FRAMES (2), jump directly to retained packet 15
        playout.receive(15, 4800, vec![15], wakeup2);
        playout.did_complete();
        assert!(matches!(
            playout.next_frame(wakeup2),
            Some(PlayoutFrame::Packet(p)) if p.opus == [15]
        ));
        assert_eq!(playout.expected_sequence, Some(15));
    }

    #[test]
    fn playout_discards_stale_handles_wraparound_and_dtx_reset() {
        let t0 = Instant::now();
        let mut playout = OpusAudioPlayout::new();

        playout.receive(u32::MAX, 0, vec![1], t0);
        assert!(playout.next_frame(t0).is_some());
        playout.did_schedule(OpusAudioPlayout::FRAME_DURATION, false, t0);

        // Stale packet before wraparound discarded
        playout.receive(u32::MAX, 0, vec![99], t0 + Duration::from_millis(5));
        assert!(playout.pending.is_empty());

        // Wrapped sequence 0 accepted
        playout.receive(0, 960, vec![2], t0 + Duration::from_millis(10));
        assert_eq!(playout.pending.len(), 1);

        // After >150 ms DTX pause, sequence window resets cleanly
        playout.receive(500, 48_000, vec![3], t0 + Duration::from_millis(250));
        assert_eq!(playout.expected_sequence, Some(500));
        assert_eq!(playout.pending.len(), 1);
    }

    #[test]
    fn concealer_fades_out_smoothly_silences_consecutive_and_fades_in() {
        let mut concealer = OpusAudioConcealer::new(2);
        let mut decoded = vec![1.0f32; OPUS_FRAME_SAMPLES * 2];
        concealer.process_decoded(&mut decoded);

        // First concealed frame starts at 1.0 (matching previous tail) and ramps to 0
        let mut plc1 = vec![0.0f32; OPUS_FRAME_SAMPLES * 2];
        concealer.write_concealed(&mut plc1);
        assert!((plc1[0] - 1.0).abs() < 1e-6);
        assert!((plc1[1] - 1.0).abs() < 1e-6);
        assert!(plc1[(OpusAudioConcealer::FADE_OUT_FRAMES - 1) * 2] > 0.0);
        assert_eq!(plc1[OpusAudioConcealer::FADE_OUT_FRAMES * 2], 0.0);

        // Second consecutive concealed frame is pure silence
        let mut plc2 = vec![9.0f32; OPUS_FRAME_SAMPLES * 2];
        concealer.write_concealed(&mut plc2);
        assert!(plc2.iter().all(|&s| s == 0.0));

        // Next decoded frame fades in from 0 over FADE_IN_FRAMES
        let mut recovered = vec![1.0f32; OPUS_FRAME_SAMPLES * 2];
        concealer.process_decoded(&mut recovered);
        assert_eq!(recovered[0], 0.0);
        assert_eq!(recovered[1], 0.0);
        assert!(recovered[(OpusAudioConcealer::FADE_IN_FRAMES / 2) * 2] > 0.4);
        assert!((recovered[OpusAudioConcealer::FADE_IN_FRAMES * 2] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn resample_and_map_handles_mono_and_rate_conversion() {
        let stereo = vec![0.25f32, 0.75, 0.5, 0.5, 1.0, 0.0, 0.0, 1.0];
        let mut res = Vec::new();
        let mut mapped = Vec::new();
        resample_and_map(&stereo, 48_000, 48_000, 1, &mut res, &mut mapped);
        assert_eq!(mapped, vec![0.5, 0.5, 0.5, 0.5]);

        resample_and_map(&stereo, 48_000, 96_000, 2, &mut res, &mut mapped);
        assert_eq!(mapped.len(), 8 * 2);
    }
}
