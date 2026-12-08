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

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlayoutFrame {
    Packet(PendingAudioPacket),
    Concealment,
}

enum PlayoutFrameRef<'a> {
    Packet { timestamp: u32, opus: &'a [u8] },
    Concealment,
}

/// Sequence and timing policy for 20 ms UDP Opus audio.
/// Primes at least a 40 ms reserve before playback, bounds queued/pending audio
/// to keep latency low, discards stale/duplicate packets, and conceals up to
/// two consecutive missing frames before jumping to the nearest live packet.
pub struct OpusAudioPlayout {
    pub queued_buffers: usize,
    pub is_playing: bool,
    pub expected_sequence: Option<u32>,
    // Updated from the callback queue, not accumulated elapsed playback time.
    queued_until: Option<Instant>,
    callback_duration: Duration,
    pub pending: HashMap<u32, PendingAudioPacket>,
    spare_packets: Vec<Vec<u8>>,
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
    pub const MAX_PENDING_PACKETS: usize = 3;
    pub const MAX_CONCEALED_FRAMES: usize = 2;

    pub fn new() -> Self {
        Self {
            queued_buffers: 0,
            is_playing: false,
            expected_sequence: None,
            queued_until: None,
            callback_duration: Duration::ZERO,
            pending: HashMap::new(),
            spare_packets: Vec::with_capacity(Self::MAX_PENDING_PACKETS + 1),
            priming_deadline: None,
            primed_duration: Duration::ZERO,
            concealed_frames: 0,
            last_arrival: None,
        }
    }

    fn recycle_packet(&mut self, mut opus: Vec<u8>) {
        opus.clear();
        if self.spare_packets.len() < Self::MAX_PENDING_PACKETS + 1 {
            self.spare_packets.push(opus);
        }
    }

    fn clear_pending(&mut self) {
        let cap = Self::MAX_PENDING_PACKETS + 1;
        for (_, mut pkt) in self.pending.drain() {
            if self.spare_packets.len() < cap {
                pkt.opus.clear();
                self.spare_packets.push(pkt.opus);
            }
        }
    }

    pub fn reset(&mut self) {
        self.queued_buffers = 0;
        self.is_playing = false;
        self.expected_sequence = None;
        self.queued_until = None;
        self.callback_duration = Duration::ZERO;
        self.clear_pending();
        self.priming_deadline = None;
        self.primed_duration = Duration::ZERO;
        self.concealed_frames = 0;
        self.last_arrival = None;
    }

    fn prepare_receive(&mut self, sequence: u32, now: Instant) -> bool {
        if let Some(last) = self.last_arrival {
            if now.saturating_duration_since(last) > Self::DTX_RESET_GAP {
                self.clear_pending();
                self.expected_sequence = None;
            }
        }
        if let Some(expected) = self.expected_sequence {
            let distance = sequence.wrapping_sub(expected) as i32;
            if distance < 0 || self.pending.contains_key(&sequence) {
                return false;
            }
        } else {
            self.expected_sequence = Some(sequence);
        }
        self.last_arrival = Some(now);
        true
    }

    fn trim_pending(&mut self) {
        if self.pending.len() <= Self::MAX_PENDING_PACKETS {
            return;
        }
        let Some(expected) = self.expected_sequence else {
            return;
        };
        let mut ordered = [0u32; Self::MAX_PENDING_PACKETS + 4];
        let count = self.pending.len().min(ordered.len());
        for (slot, &seq) in ordered.iter_mut().zip(self.pending.keys()) {
            *slot = seq;
        }
        let slice = &mut ordered[..count];
        slice.sort_unstable_by_key(|seq| seq.wrapping_sub(expected));
        let trim = count - Self::MAX_PENDING_PACKETS;
        for &old in &slice[..trim] {
            if let Some(removed) = self.pending.remove(&old) {
                self.recycle_packet(removed.opus);
            }
        }
        self.expected_sequence = Some(slice[trim]);
    }

    #[cfg(test)]
    pub fn receive(&mut self, sequence: u32, timestamp: u32, opus: Vec<u8>, now: Instant) {
        if !self.prepare_receive(sequence, now) {
            return;
        }
        self.pending
            .insert(sequence, PendingAudioPacket { timestamp, opus });
        self.trim_pending();
    }

    pub fn receive_slice(&mut self, sequence: u32, timestamp: u32, opus: &[u8], now: Instant) {
        if !self.prepare_receive(sequence, now) {
            return;
        }
        let mut buf = self
            .spare_packets
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(opus.len().max(256)));
        buf.clear();
        buf.extend_from_slice(opus);
        self.pending.insert(
            sequence,
            PendingAudioPacket {
                timestamp,
                opus: buf,
            },
        );
        self.trim_pending();
    }

    fn next_frame_ref(&mut self, now: Instant) -> Option<PlayoutFrameRef<'_>> {
        if self.queued_buffers >= self.max_queued_buffers() {
            return None;
        }
        let sequence = self.expected_sequence?;
        if self.pending.contains_key(&sequence) {
            let packet = &self.pending[&sequence];
            return Some(PlayoutFrameRef::Packet {
                timestamp: packet.timestamp,
                opus: &packet.opus,
            });
        }
        if self.queued_buffers == 0 || self.concealed_frames >= Self::MAX_CONCEALED_FRAMES {
            let next = self
                .pending
                .keys()
                .copied()
                .min_by_key(|seq| seq.wrapping_sub(sequence))?;
            self.expected_sequence = Some(next);
            let packet = &self.pending[&next];
            return Some(PlayoutFrameRef::Packet {
                timestamp: packet.timestamp,
                opus: &packet.opus,
            });
        }
        let deadline = self.next_wakeup()?;
        if now >= deadline {
            return Some(PlayoutFrameRef::Concealment);
        }
        None
    }

    #[cfg(test)]
    pub fn next_frame(&mut self, now: Instant) -> Option<PlayoutFrame> {
        match self.next_frame_ref(now)? {
            PlayoutFrameRef::Packet { timestamp, opus } => {
                Some(PlayoutFrame::Packet(PendingAudioPacket {
                    timestamp,
                    opus: opus.to_vec(),
                }))
            }
            PlayoutFrameRef::Concealment => Some(PlayoutFrame::Concealment),
        }
    }

    fn scheduling_lead(&self) -> Duration {
        self.callback_duration + Self::SCHEDULING_MARGIN
    }

    fn priming_reserve(&self) -> Duration {
        // The queue can lose one callback chunk as soon as playback starts.
        // After that, retain a packet interval before the concealment deadline,
        // which itself needs a callback chunk plus a polling interval of lead.
        Self::RESERVE_DURATION
            .max(self.callback_duration + Self::FRAME_DURATION + self.scheduling_lead())
    }

    fn max_queued_buffers(&self) -> usize {
        // Bound latency to the device's startup reserve plus two packet slots.
        // A fixed four-slot limit cannot prime callbacks larger than 25 ms.
        let reserve_frames = self
            .priming_reserve()
            .as_nanos()
            .div_ceil(Self::FRAME_DURATION.as_nanos()) as usize;
        reserve_frames.max(2) + 2
    }

    /// Commits a scheduled frame. Returns `true` when the device reserve is ready
    /// or priming has exhausted its concealment budget, so audio should start.
    pub fn did_schedule(&mut self, duration: Duration, concealed: bool, now: Instant) -> bool {
        debug_assert!(self.queued_buffers < self.max_queued_buffers());
        let Some(sequence) = self.expected_sequence else {
            return false;
        };
        if let Some(removed) = self.pending.remove(&sequence) {
            self.recycle_packet(removed.opus);
        }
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
            self.priming_deadline = Some(now + self.priming_reserve());
        }
        // A short burst must still play after its priming timeout, even when
        // the bounded concealment budget cannot fill the whole device reserve.
        let priming_timed_out = concealed && self.concealed_frames == Self::MAX_CONCEALED_FRAMES;
        if self.primed_duration + Duration::from_micros(1) < self.priming_reserve()
            && !priming_timed_out
        {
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
            || self.queued_buffers >= self.max_queued_buffers()
            || self.concealed_frames >= Self::MAX_CONCEALED_FRAMES
        {
            return None;
        }
        if let Some(until) = self.queued_until {
            // A callback can consume its whole chunk immediately after a poll.
            // Keep enough samples for that chunk and the next polling interval.
            return Some(until.checked_sub(self.scheduling_lead()).unwrap_or(until));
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

    /// Records the trailing samples of a decoded or PLC-synthesized frame
    /// without requesting a fade-in on the next frame.
    pub fn record_tail(&mut self, pcm: &[f32]) {
        let frames = pcm.len() / self.channels;
        if frames == 0 {
            return;
        }
        let tail_frames = Self::FADE_OUT_FRAMES.min(frames);
        let start = (frames - tail_frames) * self.channels;
        self.last_tail.clear();
        self.last_tail
            .extend_from_slice(&pcm[start..frames * self.channels]);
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
        self.record_tail(pcm);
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
    callback_samples: usize,
}

impl SharedAudioBuffer {
    fn render(&mut self, data: &mut [f32]) {
        self.callback_samples = self.callback_samples.max(data.len());
        if !self.playing {
            data.fill(0.0);
            return;
        }
        let needed = data.len();
        let available = self.samples.len();
        let to_copy = needed.min(available);
        if to_copy > 0 {
            let (first, second) = self.samples.as_slices();
            let first_copy = to_copy.min(first.len());
            data[..first_copy].copy_from_slice(&first[..first_copy]);
            let remaining = to_copy - first_copy;
            if remaining > 0 {
                data[first_copy..to_copy].copy_from_slice(&second[..remaining]);
            }
            self.samples.drain(..to_copy);
        }
        if to_copy < needed {
            data[to_copy..].fill(0.0);
            self.playing = false;
        } else if self.samples.is_empty() {
            self.playing = false;
        }
    }

    fn sync_playout(
        &self,
        playout: &mut OpusAudioPlayout,
        rate: u32,
        channels: usize,
        now: Instant,
    ) {
        let slot_samples =
            ((OPUS_FRAME_SAMPLES * rate as usize) / INPUT_RATE as usize).max(1) * channels;
        let remaining_buffers = self.samples.len().div_ceil(slot_samples);
        while playout.queued_buffers > remaining_buffers {
            playout.did_complete();
        }
        playout.queued_buffers = remaining_buffers;
        playout.is_playing = self.playing && !self.samples.is_empty();
        let duration = self.sample_duration(self.samples.len(), rate, channels);
        let previous_reserve = playout.priming_reserve();
        // Before the first callback, allow for a 20 ms output chunk. Silent
        // callbacks also report demand, so normal priming uses the device size.
        playout.callback_duration = if self.callback_samples == 0 {
            OpusAudioPlayout::FRAME_DURATION
        } else {
            self.sample_duration(self.callback_samples, rate, channels)
        };
        // If the device reports a larger callback after the first packet,
        // allow the full reserve to arrive before priming can request PLC.
        let reserve_increase = playout.priming_reserve().saturating_sub(previous_reserve);
        if let Some(deadline) = playout.priming_deadline.as_mut() {
            *deadline += reserve_increase;
        }
        playout.queued_until = playout.is_playing.then_some(now + duration);
        if !playout.is_playing {
            playout.primed_duration = duration;
            if self.samples.is_empty() {
                playout.priming_deadline = None;
            }
        }
    }

    fn sample_duration(&self, samples: usize, rate: u32, channels: usize) -> Duration {
        Duration::from_secs_f64(samples as f64 / (f64::from(rate) * channels as f64))
    }

    fn append(
        &mut self,
        playout: &mut OpusAudioPlayout,
        samples: &[f32],
        concealed: bool,
        rate: u32,
        channels: usize,
        now: Instant,
    ) {
        // The callback may have drained the queue during decoding. Reconcile
        // completion, priming, and restart while the caller holds its mutex.
        self.sync_playout(playout, rate, channels, now);
        let duration = self.sample_duration(samples.len(), rate, channels);
        let should_start = playout.did_schedule(duration, concealed, now);
        self.samples.extend(samples);
        let slot_samples =
            ((OPUS_FRAME_SAMPLES * rate as usize) / INPUT_RATE as usize).max(1) * channels;
        let cap_samples = slot_samples * playout.max_queued_buffers();
        if self.samples.len() > cap_samples {
            let excess = self.samples.len() - cap_samples;
            self.samples.drain(..excess);
        }
        if should_start {
            self.playing = true;
        }
        self.sync_playout(playout, rate, channels, now);
    }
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
        let initial_samples = (output_rate as usize / 10) * output_channels;
        let shared = Arc::new(Mutex::new(SharedAudioBuffer {
            samples: VecDeque::with_capacity(initial_samples),
            playing: false,
            callback_samples: 0,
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
                buf.render(data);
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
        self.playout.receive_slice(sequence, timestamp, opus, now);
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

    fn sync_completed_buffers(&mut self, now: Instant) {
        if let Ok(buf) = self.shared.lock() {
            buf.sync_playout(
                &mut self.playout,
                self.output_rate,
                self.output_channels,
                now,
            );
        }
    }

    fn drain_ready(&mut self, now: Instant) {
        self.sync_completed_buffers(now);
        while let Some(frame) = self.playout.next_frame_ref(now) {
            let (decoded_frames, concealed) = decode_playout_frame(
                &mut self.decoder,
                &mut self.concealer,
                &mut self.last_timestamp,
                &mut self.pcm_scratch,
                frame,
            );

            let pcm_len = decoded_frames * INPUT_CHANNELS;
            let samples =
                if self.output_rate == INPUT_RATE && self.output_channels == INPUT_CHANNELS {
                    &self.pcm_scratch[..pcm_len]
                } else {
                    resample_and_map(
                        &self.pcm_scratch[..pcm_len],
                        INPUT_RATE,
                        self.output_rate,
                        self.output_channels,
                        &mut self.resample_scratch,
                        &mut self.mapped_scratch,
                    );
                    &self.mapped_scratch
                };
            if let Ok(mut buf) = self.shared.lock() {
                buf.append(
                    &mut self.playout,
                    samples,
                    concealed,
                    self.output_rate,
                    self.output_channels,
                    now,
                );
            }
        }
    }
}

fn decode_playout_frame(
    decoder: &mut opus::Decoder,
    concealer: &mut OpusAudioConcealer,
    last_timestamp: &mut Option<u32>,
    pcm_scratch: &mut [f32],
    frame: PlayoutFrameRef<'_>,
) -> (usize, bool) {
    match frame {
        PlayoutFrameRef::Packet { timestamp, opus } => {
            if let Some(last) = *last_timestamp {
                if timestamp.wrapping_sub(last) > (OPUS_FRAME_SAMPLES as u32) * 4 {
                    if let Ok(fresh) = opus::Decoder::new(INPUT_RATE, opus::Channels::Stereo) {
                        *decoder = fresh;
                    }
                }
            }
            *last_timestamp = Some(timestamp);
            match decoder.decode_float(opus, pcm_scratch, false) {
                Ok(frames) if frames > 0 => {
                    let len = frames * INPUT_CHANNELS;
                    concealer.process_decoded(&mut pcm_scratch[..len]);
                    (frames, false)
                }
                _ => {
                    let len = OPUS_FRAME_SAMPLES * INPUT_CHANNELS;
                    concealer.write_concealed(&mut pcm_scratch[..len]);
                    (OPUS_FRAME_SAMPLES, true)
                }
            }
        }
        PlayoutFrameRef::Concealment => {
            // Prefer Opus's built-in packet loss concealment (LPC/MDCT pitch
            // continuation) over fading to silence; fall back to the tail
            // concealer only if native PLC fails.
            let plc_len = OPUS_FRAME_SAMPLES * INPUT_CHANNELS;
            match decoder.decode_float(&[], &mut pcm_scratch[..plc_len], false) {
                Ok(frames) if frames > 0 => {
                    let len = frames * INPUT_CHANNELS;
                    concealer.record_tail(&pcm_scratch[..len]);
                    (frames, true)
                }
                _ => {
                    concealer.write_concealed(&mut pcm_scratch[..plc_len]);
                    (OPUS_FRAME_SAMPLES, true)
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
    let resampled: &[f32] = if output_rate == input_rate {
        stereo_in
    } else {
        resample_scratch.clear();
        resample_scratch.reserve(out_frames * INPUT_CHANNELS);
        let denom = out_frames.saturating_sub(1).max(1) as f32;
        let max_idx = in_frames.saturating_sub(1);
        let step = max_idx as f32 / denom;
        for out in 0..out_frames {
            let pos = out as f32 * step;
            let idx = (pos as usize).min(max_idx);
            let frac = pos - idx as f32;
            let next = (idx + 1).min(max_idx);
            let a_base = idx * INPUT_CHANNELS;
            let b_base = next * INPUT_CHANNELS;
            let a0 = stereo_in[a_base];
            let a1 = stereo_in[a_base + 1];
            resample_scratch.push(a0 + (stereo_in[b_base] - a0) * frac);
            resample_scratch.push(a1 + (stereo_in[b_base + 1] - a1) * frac);
        }
        resample_scratch.as_slice()
    };
    mapped_scratch.clear();
    mapped_scratch.reserve(out_frames * output_channels);
    if output_channels == 1 {
        for frame in resampled.chunks_exact(INPUT_CHANNELS) {
            mapped_scratch.push((frame[0] + frame[1]) * 0.5);
        }
    } else if output_channels == INPUT_CHANNELS {
        mapped_scratch.extend_from_slice(resampled);
    } else {
        for frame in resampled.chunks_exact(INPUT_CHANNELS) {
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

    fn prime_buffer(now: Instant, callback_frames: usize) -> (SharedAudioBuffer, OpusAudioPlayout) {
        let mut buf = SharedAudioBuffer {
            samples: VecDeque::new(),
            playing: false,
            callback_samples: callback_frames * INPUT_CHANNELS,
        };
        let mut playout = OpusAudioPlayout::new();
        buf.sync_playout(&mut playout, 48_000, 2, now);
        for sequence in 0..playout.max_queued_buffers() as u32 {
            playout.receive(sequence, sequence * 960, vec![1], now);
            assert!(matches!(
                playout.next_frame(now),
                Some(PlayoutFrame::Packet(_))
            ));
            buf.append(&mut playout, &vec![1.0; 960 * 2], false, 48_000, 2, now);
            if buf.playing {
                break;
            }
        }
        assert!(buf.playing);
        (buf, playout)
    }

    #[test]
    fn callback_underrun_between_accounting_and_append_recovers() {
        let now = Instant::now();
        let (mut buf, mut playout) = prime_buffer(now, 256);
        let sequence = playout.expected_sequence.unwrap();
        playout.receive(sequence, sequence * 960, vec![2], now);
        buf.sync_playout(&mut playout, 48_000, 2, now);
        assert!(matches!(
            playout.next_frame(now),
            Some(PlayoutFrame::Packet(_))
        ));

        // The callback drains the queue while the selected packet is decoded.
        while buf.playing {
            buf.render(&mut vec![0.0; 256 * 2]);
        }
        assert!(!buf.playing);
        buf.append(&mut playout, &vec![0.5; 960 * 2], false, 48_000, 2, now);
        assert!(!buf.playing);
        assert_eq!(playout.queued_buffers, 1);
        assert_eq!(playout.is_playing, buf.playing);

        // Further packets must rebuild the startup reserve with accurate
        // accounting, even when the callback drains during packet decoding.
        for sequence in sequence + 1..sequence + 16 {
            playout.receive(sequence, sequence * 960, vec![3], now);
            assert!(matches!(
                playout.next_frame(now),
                Some(PlayoutFrame::Packet(_))
            ));
            buf.append(&mut playout, &vec![0.5; 960 * 2], false, 48_000, 2, now);
            if buf.playing {
                break;
            }
        }
        assert!(buf.playing);
        assert!(playout.primed_duration >= playout.priming_reserve());
        let mut output = vec![0.0; 256 * 2];
        buf.render(&mut output);
        assert!(output.iter().all(|&sample| sample == 0.5));
    }

    #[test]
    fn lost_tail_is_concealed_before_callback_underrun() {
        for callback_frames in [256, 512, 1024, 2048] {
            for poll_phase_ms in 0..10 {
                let t0 = Instant::now();
                let (mut buf, mut playout) = prime_buffer(t0, callback_frames);
                let expected_sequence = playout.expected_sequence.unwrap()
                    + OpusAudioPlayout::MAX_CONCEALED_FRAMES as u32;
                let mut next_callback = Duration::ZERO;
                let callback_period = Duration::from_secs_f64(callback_frames as f64 / 48_000.0);
                let mut next_poll = Duration::from_millis(poll_phase_ms);
                let mut concealed = 0;
                // No later packets arrive. Fill both permitted PLC frames before
                // either callback can run past the previous frame's tail.
                while concealed < OpusAudioPlayout::MAX_CONCEALED_FRAMES {
                    if next_callback <= next_poll {
                        assert!(
                            buf.playing,
                            "callback={callback_frames}, phase={poll_phase_ms}"
                        );
                        assert!(
                            buf.samples.len() >= callback_frames * 2,
                            "underrun before PLC: callback={callback_frames}, phase={poll_phase_ms}, time={next_callback:?}"
                        );
                        buf.render(&mut vec![0.0; callback_frames * 2]);
                        next_callback += callback_period;
                    } else {
                        let now = t0 + next_poll;
                        buf.sync_playout(&mut playout, 48_000, 2, now);
                        while let Some(frame) = playout.next_frame(now) {
                            assert_eq!(frame, PlayoutFrame::Concealment);
                            buf.append(&mut playout, &vec![0.0; 960 * 2], true, 48_000, 2, now);
                            concealed += 1;
                        }
                        next_poll += OpusAudioPlayout::SCHEDULING_MARGIN;
                    }
                }
                assert_eq!(playout.expected_sequence, Some(expected_sequence));
            }
        }
    }

    #[test]
    fn single_packet_starts_after_bounded_priming_concealment() {
        for callback_frames in [256, 512, 1024, 2048] {
            let t0 = Instant::now();
            let mut buf = SharedAudioBuffer {
                samples: VecDeque::new(),
                playing: false,
                callback_samples: callback_frames * INPUT_CHANNELS,
            };
            let mut playout = OpusAudioPlayout::new();
            playout.receive(0, 0, vec![1], t0);
            let pcm = vec![1.0; OPUS_FRAME_SAMPLES * INPUT_CHANNELS];
            buf.append(&mut playout, &pcm, false, 48_000, 2, t0);
            assert!(!buf.playing);
            let deadline = playout.next_wakeup().unwrap();
            assert_eq!(playout.next_frame(deadline - Duration::from_nanos(1)), None);
            while let Some(frame) = playout.next_frame(deadline) {
                assert_eq!(frame, PlayoutFrame::Concealment);
                buf.append(&mut playout, &pcm, true, 48_000, 2, deadline);
            }
            assert!(buf.playing, "callback={callback_frames}");
            assert!(playout.concealed_frames <= OpusAudioPlayout::MAX_CONCEALED_FRAMES);
            let mut output = vec![0.0; callback_frames * INPUT_CHANNELS];
            buf.render(&mut output);
            assert!(output.iter().all(|&sample| sample == 1.0));
        }
    }

    #[derive(Debug, Default)]
    struct StreamStats {
        discarded: usize,
        concealed: usize,
        underruns: usize,
        scheduled: usize,
        started_at: Option<Duration>,
    }

    fn simulate_stream(
        callback_frames: usize,
        callback_phase_ms: u64,
        poll_phase_ms: u64,
        segments: &[(Duration, u32)],
    ) -> (Vec<StreamStats>, Vec<usize>) {
        let t0 = Instant::now();
        let callback_period = Duration::from_secs_f64(callback_frames as f64 / 48_000.0);
        let mut buf = SharedAudioBuffer {
            samples: VecDeque::new(),
            playing: false,
            callback_samples: 0,
        };
        let mut playout = OpusAudioPlayout::new();
        let packets: Vec<_> = segments
            .iter()
            .flat_map(|&(start, count)| {
                (0..count).map(move |i| start + OpusAudioPlayout::FRAME_DURATION * i)
            })
            .collect();
        let &(last_start, last_count) = segments.last().unwrap();
        let end = last_start + OpusAudioPlayout::FRAME_DURATION * last_count;
        let mut stats: Vec<_> = segments.iter().map(|_| StreamStats::default()).collect();
        let mut delivered_samples = vec![0; packets.len()];
        let mut next_callback = Duration::from_millis(callback_phase_ms);
        let mut next_poll = Duration::from_millis(poll_phase_ms);
        let mut sequence = 0;
        let mut output = vec![0.0; callback_frames * INPUT_CHANNELS];
        let mut record_output = |output: &[f32]| {
            for &sample in output {
                if sample > 0.0 {
                    delivered_samples[sample as usize - 1] += 1;
                }
            }
        };
        loop {
            let next_packet = packets.get(sequence).copied().unwrap_or(end);
            let event = next_packet.min(next_callback).min(next_poll);
            if event >= end {
                break;
            }
            let now = t0 + event;
            let active_segment = segments.iter().position(|&(start, count)| {
                event >= start && event < start + OpusAudioPlayout::FRAME_DURATION * count
            });
            if event == next_packet {
                playout.receive(sequence as u32, sequence as u32 * 960, vec![1], now);
                stats[active_segment.unwrap()].discarded +=
                    usize::from(!playout.pending.contains_key(&(sequence as u32)));
                sequence += 1;
            } else if event == next_callback {
                if let Some(segment) = active_segment {
                    if stats[segment].started_at.is_some()
                        && (!buf.playing || buf.samples.len() < output.len())
                    {
                        stats[segment].underruns += 1;
                    }
                }
                buf.render(&mut output);
                record_output(&output);
                next_callback += callback_period;
                continue;
            } else {
                next_poll += OpusAudioPlayout::SCHEDULING_MARGIN;
            }
            buf.sync_playout(&mut playout, 48_000, 2, now);
            while let Some(frame) = playout.next_frame(now) {
                // Each real packet has a distinct sample value, so callback
                // output proves that no decoded samples were trimmed or lost.
                let (value, concealed) = match frame {
                    PlayoutFrame::Packet(packet) => ((packet.timestamp / 960 + 1) as f32, false),
                    PlayoutFrame::Concealment => (0.0, true),
                };
                let pcm = vec![value; OPUS_FRAME_SAMPLES * INPUT_CHANNELS];
                buf.append(&mut playout, &pcm, concealed, 48_000, 2, now);
                if let Some(segment) = active_segment {
                    stats[segment].concealed += usize::from(concealed);
                    stats[segment].scheduled += usize::from(!concealed);
                    if buf.playing {
                        stats[segment].started_at.get_or_insert(event);
                    }
                }
            }
        }
        // Drain the final real packets without requesting PLC for the stream's
        // end. A partial final callback is an expected end, not an underrun.
        while buf.playing {
            buf.render(&mut output);
            record_output(&output);
        }
        (stats, delivered_samples)
    }

    #[test]
    fn continuous_lossless_stream_never_discards_conceals_or_underruns() {
        for callback_frames in [256, 512, 1024, 2048] {
            let callback_period = Duration::from_secs_f64(callback_frames as f64 / 48_000.0);
            for callback_phase_ms in 0..callback_period.as_millis() as u64 + 1 {
                for poll_phase_ms in 0..10 {
                    let (stats, delivered) = simulate_stream(
                        callback_frames,
                        callback_phase_ms,
                        poll_phase_ms,
                        &[(Duration::ZERO, 100)],
                    );
                    let stats = &stats[0];
                    let context = format!(
                        "callback={callback_frames}, callback_phase={callback_phase_ms}, poll_phase={poll_phase_ms}: {stats:?}"
                    );
                    assert_eq!(
                        (
                            stats.discarded,
                            stats.concealed,
                            stats.underruns,
                            stats.scheduled
                        ),
                        (0, 0, 0, 100),
                        "{context}"
                    );
                    assert!(
                        stats
                            .started_at
                            .is_some_and(|start| start <= Duration::from_millis(140)),
                        "playback did not start promptly: {context}"
                    );
                    assert!(
                        delivered
                            .iter()
                            .all(|&samples| samples == OPUS_FRAME_SAMPLES * INPUT_CHANNELS),
                        "decoded samples lost: {context}"
                    );
                }
            }
        }
    }

    #[test]
    fn pause_and_resume_reprimes_without_discard_or_spurious_concealment() {
        for callback_frames in [256, 512, 1024, 2048] {
            let callback_period = Duration::from_secs_f64(callback_frames as f64 / 48_000.0);
            for callback_phase_ms in 0..callback_period.as_millis() as u64 + 1 {
                for poll_phase_ms in 0..10 {
                    // 50 on-time packets, a 300 ms pause, then 105 on-time packets.
                    let resume = Duration::from_millis(1300);
                    let (stats, delivered) = simulate_stream(
                        callback_frames,
                        callback_phase_ms,
                        poll_phase_ms,
                        &[(Duration::ZERO, 50), (resume, 105)],
                    );
                    let resumed = &stats[1];
                    let context = format!(
                        "callback={callback_frames}, callback_phase={callback_phase_ms}, poll_phase={poll_phase_ms}: {resumed:?}"
                    );
                    assert_eq!(
                        (
                            resumed.discarded,
                            resumed.concealed,
                            resumed.underruns,
                            resumed.scheduled
                        ),
                        (0, 0, 0, 105),
                        "{context}"
                    );
                    assert!(
                        resumed
                            .started_at
                            .is_some_and(|start| start > resume
                                && start <= resume + Duration::from_millis(140)),
                        "resume did not re-prime promptly: {context}"
                    );
                    assert!(
                        delivered[50..]
                            .iter()
                            .all(|&samples| samples == OPUS_FRAME_SAMPLES * INPUT_CHANNELS),
                        "resumed samples lost: {context}"
                    );
                }
            }
        }
    }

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
        playout.receive(2, 1920, vec![99], t0 + Duration::from_millis(6));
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
        playout.receive(3, 2880, vec![7, 8], t0 + Duration::from_millis(12));
        assert!(playout.next_frame(t0 + Duration::from_millis(12)).is_some());
        playout.did_schedule(
            OpusAudioPlayout::FRAME_DURATION,
            false,
            t0 + Duration::from_millis(12),
        );
        assert_eq!(playout.queued_buffers, playout.max_queued_buffers());
        // The queue remains bounded at four 20 ms frames.
        playout.receive(4, 3840, vec![9], t0 + Duration::from_millis(12));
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

        // The replacement for AudioSequence must keep its bounded reorder window.
        for seq in 501..1_000 {
            playout.receive(seq, seq * 960, vec![4], t0 + Duration::from_millis(250));
            assert!(playout.pending.len() <= OpusAudioPlayout::MAX_PENDING_PACKETS);
        }
        let pending = playout.pending.clone();
        playout.receive(501, 0, vec![99], t0 + Duration::from_millis(251));
        assert_eq!(playout.pending, pending);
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

    #[test]
    fn opus_native_plc_preserves_waveform_continuity_over_dropped_packet() {
        let mut encoder = opus::Encoder::new(
            INPUT_RATE,
            opus::Channels::Stereo,
            opus::Application::LowDelay,
        )
        .unwrap();
        encoder.set_bitrate(opus::Bitrate::Bits(128_000)).unwrap();
        let mut decoder = opus::Decoder::new(INPUT_RATE, opus::Channels::Stereo).unwrap();
        let mut concealer = OpusAudioConcealer::new(INPUT_CHANNELS);
        let mut last_ts = None;
        let mut pcm_scratch = vec![0.0f32; MAX_OPUS_DECODE_FRAMES * INPUT_CHANNELS];

        let mut encoded_packets = Vec::new();
        let mut phase = 0.0f32;
        for frame_idx in 0..12u32 {
            let mut input = vec![0.0f32; OPUS_FRAME_SAMPLES * INPUT_CHANNELS];
            for i in 0..OPUS_FRAME_SAMPLES {
                let t = phase + i as f32 / INPUT_RATE as f32;
                let left = 0.45 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
                    + 0.20 * (2.0 * std::f32::consts::PI * 880.0 * t).sin();
                let right = 0.45 * (2.0 * std::f32::consts::PI * 330.0 * t).sin()
                    + 0.20 * (2.0 * std::f32::consts::PI * 660.0 * t).sin();
                input[i * 2] = left;
                input[i * 2 + 1] = right;
            }
            phase += OPUS_FRAME_SAMPLES as f32 / INPUT_RATE as f32;
            let mut out = vec![0u8; 512];
            let n = encoder.encode_float(&input, &mut out).unwrap();
            out.truncate(n);
            encoded_packets.push((frame_idx * OPUS_FRAME_SAMPLES as u32, out));
        }

        let mut normal_rms = 0.0f32;
        for (ts, pkt) in &encoded_packets[..8] {
            let (frames, concealed) = decode_playout_frame(
                &mut decoder,
                &mut concealer,
                &mut last_ts,
                &mut pcm_scratch,
                PlayoutFrameRef::Packet {
                    timestamp: *ts,
                    opus: pkt,
                },
            );
            assert_eq!(frames, OPUS_FRAME_SAMPLES);
            assert!(!concealed);
            let len = frames * INPUT_CHANNELS;
            normal_rms =
                (pcm_scratch[..len].iter().map(|s| s * s).sum::<f32>() / len as f32).sqrt();
        }

        // Drop packet 8 and synthesize PLC via Opus native PLC.
        let (plc_frames, concealed) = decode_playout_frame(
            &mut decoder,
            &mut concealer,
            &mut last_ts,
            &mut pcm_scratch,
            PlayoutFrameRef::Concealment,
        );
        assert_eq!(plc_frames, OPUS_FRAME_SAMPLES);
        assert!(concealed);
        let plc_len = plc_frames * INPUT_CHANNELS;
        let plc_rms =
            (pcm_scratch[..plc_len].iter().map(|s| s * s).sum::<f32>() / plc_len as f32).sqrt();
        // Native Opus PLC must keep real energy across the lost 20 ms frame
        // instead of dropping to 15 ms of hard silence.
        assert!(
            plc_rms > normal_rms * 0.45,
            "expected native Opus PLC to preserve continuity (plc_rms={plc_rms:.4}, normal_rms={normal_rms:.4})"
        );
        // The second half of the 20 ms frame must still carry synthesized signal.
        let second_half_rms = (pcm_scratch[plc_len / 2..plc_len]
            .iter()
            .map(|s| s * s)
            .sum::<f32>()
            / (plc_len / 2) as f32)
            .sqrt();
        assert!(
            second_half_rms > normal_rms * 0.25,
            "second half of concealed frame went silent: {second_half_rms:.4}"
        );
    }

    #[test]
    fn shared_audio_buffer_bulk_render_matches_wraparound_and_underrun() {
        let mut buf = SharedAudioBuffer {
            samples: VecDeque::with_capacity(64),
            playing: true,
            callback_samples: 0,
        };
        // Force a VecDeque wraparound by pushing, draining half, then pushing more.
        buf.samples.extend((0..48).map(|i| i as f32));
        buf.samples.drain(..32);
        buf.samples.extend((48..80).map(|i| i as f32));
        let (a, b) = buf.samples.as_slices();
        assert!(
            !a.is_empty() && !b.is_empty(),
            "expected wrapped ringbuffer"
        );

        let mut out = vec![-1.0f32; 40];
        buf.render(&mut out);
        assert!(buf.playing);
        assert_eq!(out, (32..72).map(|i| i as f32).collect::<Vec<_>>());

        // Partial underrun fills remainder with silence and clears playing.
        let mut tail = vec![-1.0f32; 16];
        buf.render(&mut tail);
        assert!(!buf.playing);
        assert_eq!(
            &tail[..8],
            &(72..80).map(|i| i as f32).collect::<Vec<_>>()[..]
        );
        assert!(tail[8..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn playout_receive_slice_reuses_packet_buffers_in_steady_state() {
        let mut playout = OpusAudioPlayout::new();
        let t0 = Instant::now();
        let payload = [0xAAu8; 160];
        for seq in 0..32u32 {
            let now = t0 + Duration::from_millis(20 * u64::from(seq));
            playout.receive_slice(seq, seq * 960, &payload, now);
            assert!(matches!(
                playout.next_frame_ref(now),
                Some(PlayoutFrameRef::Packet { opus, .. }) if opus == payload
            ));
            playout.did_schedule(OpusAudioPlayout::FRAME_DURATION, false, now);
            playout.did_complete();
        }
        assert!(
            !playout.spare_packets.is_empty(),
            "recycled packet buffers should be retained for reuse"
        );
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path apps/desktop/Cargo.toml --bin nanoctl-desktop audio::tests::benchmark_audio_playout_hot_path -- --ignored --nocapture --test-threads=1"]
    fn benchmark_audio_playout_hot_path() {
        // 1. Realtime callback render: 10,000 callbacks of 512 stereo frames (~106 s of audio).
        let callbacks = 10_000usize;
        let callback_samples = 512 * INPUT_CHANNELS;
        let chunk: Vec<f32> = (0..OPUS_FRAME_SAMPLES * INPUT_CHANNELS)
            .map(|i| (i as f32 * 0.01).sin())
            .collect();

        // Baseline scalar pop_front loop
        let mut scalar_samples = VecDeque::with_capacity(OPUS_FRAME_SAMPLES * INPUT_CHANNELS * 4);
        let mut out = vec![0.0f32; callback_samples];
        let t_scalar = Instant::now();
        for _ in 0..callbacks {
            if scalar_samples.len() < callback_samples {
                scalar_samples.extend(&chunk);
            }
            for s in &mut out {
                *s = scalar_samples.pop_front().unwrap_or(0.0);
            }
        }
        let scalar_ms = t_scalar.elapsed().as_secs_f64() * 1000.0;
        std::hint::black_box(&out);

        // New bulk as_slices + copy_from_slice + drain
        let mut buf = SharedAudioBuffer {
            samples: VecDeque::with_capacity(OPUS_FRAME_SAMPLES * INPUT_CHANNELS * 4),
            playing: true,
            callback_samples,
        };
        let t_bulk = Instant::now();
        for _ in 0..callbacks {
            if buf.samples.len() < callback_samples {
                buf.samples.extend(&chunk);
                buf.playing = true;
            }
            buf.render(&mut out);
        }
        let bulk_ms = t_bulk.elapsed().as_secs_f64() * 1000.0;
        std::hint::black_box(&out);

        // 2. Resample + channel map: 48 kHz stereo -> 48 kHz 7.1 surround (5,000 frames = 100 s)
        let mut res = Vec::with_capacity(OPUS_FRAME_SAMPLES * INPUT_CHANNELS * 2);
        let mut mapped = Vec::with_capacity(OPUS_FRAME_SAMPLES * 8 * 2);
        let t_map = Instant::now();
        for _ in 0..5_000 {
            resample_and_map(&chunk, 48_000, 48_000, 8, &mut res, &mut mapped);
        }
        let map_ms = t_map.elapsed().as_secs_f64() * 1000.0;
        std::hint::black_box(&mapped);

        // 3. Opus native PLC vs legacy tail fade-to-silence RMS continuity
        let mut encoder = opus::Encoder::new(
            INPUT_RATE,
            opus::Channels::Stereo,
            opus::Application::LowDelay,
        )
        .unwrap();
        encoder.set_bitrate(opus::Bitrate::Bits(128_000)).unwrap();
        let mut decoder = opus::Decoder::new(INPUT_RATE, opus::Channels::Stereo).unwrap();
        let mut concealer_new = OpusAudioConcealer::new(INPUT_CHANNELS);
        let mut concealer_old = OpusAudioConcealer::new(INPUT_CHANNELS);
        let mut pcm = vec![0.0f32; MAX_OPUS_DECODE_FRAMES * INPUT_CHANNELS];
        let mut last_ts = None;
        let mut phase = 0.0f32;
        let mut normal_rms = 0.0f32;
        for f in 0..10u32 {
            let mut input = vec![0.0f32; OPUS_FRAME_SAMPLES * INPUT_CHANNELS];
            for i in 0..OPUS_FRAME_SAMPLES {
                let t = phase + i as f32 / INPUT_RATE as f32;
                input[i * 2] = 0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                input[i * 2 + 1] = 0.5 * (2.0 * std::f32::consts::PI * 330.0 * t).sin();
            }
            phase += OPUS_FRAME_SAMPLES as f32 / INPUT_RATE as f32;
            let mut pkt = vec![0u8; 512];
            let n = encoder.encode_float(&input, &mut pkt).unwrap();
            let (frames, _) = decode_playout_frame(
                &mut decoder,
                &mut concealer_new,
                &mut last_ts,
                &mut pcm,
                PlayoutFrameRef::Packet {
                    timestamp: f * 960,
                    opus: &pkt[..n],
                },
            );
            let len = frames * INPUT_CHANNELS;
            concealer_old.process_decoded(&mut pcm[..len]);
            normal_rms = (pcm[..len].iter().map(|s| s * s).sum::<f32>() / len as f32).sqrt();
        }
        let mut old_plc = vec![0.0f32; OPUS_FRAME_SAMPLES * INPUT_CHANNELS];
        concealer_old.write_concealed(&mut old_plc);
        let old_rms = (old_plc.iter().map(|s| s * s).sum::<f32>() / old_plc.len() as f32).sqrt();
        let (plc_frames, _) = decode_playout_frame(
            &mut decoder,
            &mut concealer_new,
            &mut last_ts,
            &mut pcm,
            PlayoutFrameRef::Concealment,
        );
        let new_len = plc_frames * INPUT_CHANNELS;
        let new_rms = (pcm[..new_len].iter().map(|s| s * s).sum::<f32>() / new_len as f32).sqrt();

        eprintln!(
            "[audio-perf] callback render (10k x 512 stereo): scalar={scalar_ms:.3}ms bulk={bulk_ms:.3}ms speedup={:.2}x",
            scalar_ms / bulk_ms.max(1e-6)
        );
        eprintln!(
            "[audio-perf] 48kHz stereo->7.1 map (5k frames): {map_ms:.3}ms ({:.3}us/frame)",
            map_ms * 1000.0 / 5000.0
        );
        eprintln!(
            "[audio-perf] 20ms packet drop RMS continuity: normal={normal_rms:.4} old_fade_silence={old_rms:.4} ({:.1}%) opus_native_plc={new_rms:.4} ({:.1}%)",
            100.0 * old_rms / normal_rms,
            100.0 * new_rms / normal_rms,
        );
    }
}
