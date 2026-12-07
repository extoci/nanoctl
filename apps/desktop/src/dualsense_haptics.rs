//! DualSense HD haptics and controller speaker playback for macOS desktop.
//!
//! Supports both:
//! - **USB (4-channel CoreAudio via `cpal`)**: channels 1–2 drive the DualSense
//!   built-in speaker / headphone jack (`HAPTICS_FLAG_SPEAKER_AUDIO`), and
//!   channels 3–4 drive the L/R HD haptics voice-coil actuators.
//! - **Bluetooth (HID report `0x32`)**: encodes 3 kHz 8-bit signed stereo PCM
//!   chunks (64 stereo frames = 128 bytes per report) with DualSense Bluetooth
//!   CRC-32 framing.

use crate::dualsense::crc32_bt_output;
use crate::protocol::{GamepadHapticsFrame, HAPTICS_FLAG_PCM16_LE, HAPTICS_FLAG_SPEAKER_AUDIO};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const BT_HAPTICS_SAMPLE_RATE_HZ: u32 = 3_000;
pub const BT_HAPTICS_CHUNK_FRAMES: usize = 64;
pub const BT_HAPTICS_CHUNK_BYTES: usize = BT_HAPTICS_CHUNK_FRAMES * 2;
pub const BT_HAPTICS_REPORT_LEN: usize = 142;

const MAX_BUFFER_MS: usize = 100;
const USB_PROBE_INTERVAL: Duration = Duration::from_secs(2);

/// Decode a wire `GamepadHapticsFrame` into normalized stereo `[-1.0, 1.0]` samples.
pub fn decode_haptics_stereo_f32(frame: &GamepadHapticsFrame) -> Vec<[f32; 2]> {
    if (frame.flags & HAPTICS_FLAG_PCM16_LE) != 0 {
        frame
            .samples
            .chunks_exact(4)
            .map(|c| {
                let l = i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0;
                let r = i16::from_le_bytes([c[2], c[3]]) as f32 / 32768.0;
                [l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0)]
            })
            .collect()
    } else {
        frame
            .samples
            .chunks_exact(2)
            .map(|c| {
                let l = (c[0] as i8) as f32 / 128.0;
                let r = (c[1] as i8) as f32 / 128.0;
                [l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0)]
            })
            .collect()
    }
}

/// Linearly resample stereo `f32` frames from `src_rate` Hz to `dst_rate` Hz.
pub fn resample_stereo_f32(input: &[[f32; 2]], src_rate: u32, dst_rate: u32) -> Vec<[f32; 2]> {
    if input.is_empty() || src_rate == 0 || dst_rate == 0 {
        return Vec::new();
    }
    if src_rate == dst_rate {
        return input.to_vec();
    }
    let out_len = ((input.len() as u64 * dst_rate as u64).div_ceil(src_rate as u64)) as usize;
    let mut out = Vec::with_capacity(out_len);
    let ratio = src_rate as f64 / dst_rate as f64;
    let last_idx = input.len() - 1;
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = (pos as usize).min(last_idx);
        let next = (idx + 1).min(last_idx);
        let frac = (pos - idx as f64) as f32;
        let a = input[idx];
        let b = input[next];
        out.push([a[0] + (b[0] - a[0]) * frac, a[1] + (b[1] - a[1]) * frac]);
    }
    out
}

/// Convert a `GamepadHapticsFrame` into 3 kHz signed 8-bit interleaved stereo PCM
/// suitable for DualSense Bluetooth HID report `0x32`.
pub fn haptics_frame_to_bt_pcm_i8(frame: &GamepadHapticsFrame) -> Vec<u8> {
    let stereo = decode_haptics_stereo_f32(frame);
    let resampled = resample_stereo_f32(
        &stereo,
        u32::from(frame.sample_rate_hz),
        BT_HAPTICS_SAMPLE_RATE_HZ,
    );
    let mut out = Vec::with_capacity(resampled.len() * 2);
    for [l, r] in resampled {
        let li = (l * 127.0).round().clamp(-128.0, 127.0) as i8;
        let ri = (r * 127.0).round().clamp(-128.0, 127.0) as i8;
        out.push(li as u8);
        out.push(ri as u8);
    }
    out
}

/// Encode a Sony DualSense Bluetooth HID `0x32` haptic audio report (142 bytes).
///
/// `pcm_i8_stereo` should contain up to 128 bytes (64 stereo frames at 3 kHz);
/// shorter chunks are zero-padded.
pub fn encode_dualsense_bt_haptics_report(
    sequence: u8,
    pcm_i8_stereo: &[u8],
) -> [u8; BT_HAPTICS_REPORT_LEN] {
    let mut out = [0u8; BT_HAPTICS_REPORT_LEN];
    out[0] = 0x32;
    // Rolling 4-bit packet sequence in the high nibble, audio/haptics stream tag in low nibble.
    out[1] = ((sequence & 0x0f) << 4) | 0x02;
    // Sub-packet header: 64 stereo haptic frames (0x11 = haptics packet tag, 0x07 = 128-byte payload).
    out[2] = 0x11;
    out[3] = 0x07;
    out[4] = sequence;
    let copy_len = pcm_i8_stereo.len().min(BT_HAPTICS_CHUNK_BYTES);
    out[10..10 + copy_len].copy_from_slice(&pcm_i8_stereo[..copy_len]);
    let crc = crc32_bt_output(&out[..BT_HAPTICS_REPORT_LEN - 4]);
    out[BT_HAPTICS_REPORT_LEN - 4..].copy_from_slice(&crc.to_le_bytes());
    out
}

struct SharedDualSenseAudio {
    speaker: VecDeque<[f32; 2]>,
    haptics: VecDeque<[f32; 2]>,
    max_frames: usize,
    last_haptics: [f32; 2],
    last_speaker: [f32; 2],
}

impl SharedDualSenseAudio {
    fn new(sample_rate: u32) -> Self {
        let max_frames = ((sample_rate as usize) * MAX_BUFFER_MS / 1000).max(256);
        Self {
            speaker: VecDeque::with_capacity(max_frames),
            haptics: VecDeque::with_capacity(max_frames),
            max_frames,
            last_haptics: [0.0, 0.0],
            last_speaker: [0.0, 0.0],
        }
    }

    fn push(&mut self, is_speaker: bool, frames: &[[f32; 2]]) {
        let queue = if is_speaker {
            &mut self.speaker
        } else {
            &mut self.haptics
        };
        for &frame in frames {
            if queue.len() >= self.max_frames {
                queue.pop_front();
            }
            queue.push_back(frame);
        }
    }
}

/// Manages an optional 4-channel CoreAudio output stream targeting a USB-connected
/// Sony DualSense (`DualSense Wireless Controller` / `Wireless Controller`).
pub struct DualSenseUsbAudioPlayer {
    active: Option<ActiveUsbAudio>,
    last_probe: Option<Instant>,
}

struct ActiveUsbAudio {
    shared: Arc<Mutex<SharedDualSenseAudio>>,
    sample_rate: u32,
    _stream: cpal::Stream,
}

impl Default for DualSenseUsbAudioPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl DualSenseUsbAudioPlayer {
    pub fn new() -> Self {
        Self {
            active: None,
            last_probe: None,
        }
    }

    pub fn push_frame(&mut self, frame: &GamepadHapticsFrame) {
        self.ensure_stream();
        let Some(active) = &self.active else {
            return;
        };
        let stereo = decode_haptics_stereo_f32(frame);
        let resampled =
            resample_stereo_f32(&stereo, u32::from(frame.sample_rate_hz), active.sample_rate);
        if resampled.is_empty() {
            return;
        }
        let is_speaker = (frame.flags & HAPTICS_FLAG_SPEAKER_AUDIO) != 0;
        if let Ok(mut guard) = active.shared.lock() {
            guard.push(is_speaker, &resampled);
        }
    }

    pub fn clear(&mut self) {
        if let Some(active) = &self.active
            && let Ok(mut guard) = active.shared.lock()
        {
            guard.speaker.clear();
            guard.haptics.clear();
        }
    }

    fn ensure_stream(&mut self) {
        if self.active.is_some() {
            return;
        }
        let now = Instant::now();
        if self
            .last_probe
            .is_some_and(|last| now.duration_since(last) < USB_PROBE_INTERVAL)
        {
            return;
        }
        self.last_probe = Some(now);
        self.active = open_dualsense_usb_audio_stream();
    }
}

fn is_dualsense_audio_device_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("dualsense") || lower.contains("wireless controller")
}

fn open_dualsense_usb_audio_stream() -> Option<ActiveUsbAudio> {
    let host = cpal::default_host();
    let devices = host.output_devices().ok()?;
    for device in devices {
        let Ok(name) = device.name() else {
            continue;
        };
        if !is_dualsense_audio_device_name(&name) {
            continue;
        }
        let Ok(supported) = device.default_output_config() else {
            continue;
        };
        if supported.channels() < 4 || supported.sample_format() != cpal::SampleFormat::F32 {
            continue;
        }
        let config: cpal::StreamConfig = supported.into();
        let sample_rate = config.sample_rate.0;
        let channels = config.channels as usize;
        let shared = Arc::new(Mutex::new(SharedDualSenseAudio::new(sample_rate)));
        let reader = shared.clone();
        let Ok(stream) = device.build_output_stream(
            &config,
            move |output: &mut [f32], _| {
                let mut guard = match reader.lock() {
                    Ok(g) => g,
                    Err(_) => {
                        output.fill(0.0);
                        return;
                    }
                };
                for frame in output.chunks_exact_mut(channels) {
                    let spk = if let Some(s) = guard.speaker.pop_front() {
                        guard.last_speaker = s;
                        s
                    } else {
                        // Soft exponential decay on underrun to avoid clicks.
                        guard.last_speaker =
                            [guard.last_speaker[0] * 0.92, guard.last_speaker[1] * 0.92];
                        guard.last_speaker
                    };
                    let hap = if let Some(h) = guard.haptics.pop_front() {
                        guard.last_haptics = h;
                        h
                    } else {
                        guard.last_haptics =
                            [guard.last_haptics[0] * 0.92, guard.last_haptics[1] * 0.92];
                        guard.last_haptics
                    };
                    frame[0] = spk[0];
                    frame[1] = spk[1];
                    frame[2] = hap[0];
                    frame[3] = hap[1];
                    for extra in frame.iter_mut().skip(4) {
                        *extra = 0.0;
                    }
                }
            },
            |_err| {},
            None,
        ) else {
            continue;
        };
        if stream.play().is_ok() {
            return Some(ActiveUsbAudio {
                shared,
                sample_rate,
                _stream: stream,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_i8_and_i16_stereo_frames() {
        let i8_frame = GamepadHapticsFrame {
            slot: 0,
            sequence: 1,
            sample_rate_hz: 3000,
            flags: 0,
            samples: vec![64, (-64i8) as u8],
        };
        let decoded = decode_haptics_stereo_f32(&i8_frame);
        assert_eq!(decoded.len(), 1);
        assert!((decoded[0][0] - 0.5).abs() < 0.01);
        assert!((decoded[0][1] + 0.5).abs() < 0.01);

        let mut pcm16 = Vec::new();
        pcm16.extend_from_slice(&16384i16.to_le_bytes());
        pcm16.extend_from_slice(&(-16384i16).to_le_bytes());
        let i16_frame = GamepadHapticsFrame {
            slot: 0,
            sequence: 2,
            sample_rate_hz: 48000,
            flags: HAPTICS_FLAG_PCM16_LE | HAPTICS_FLAG_SPEAKER_AUDIO,
            samples: pcm16,
        };
        let decoded16 = decode_haptics_stereo_f32(&i16_frame);
        assert_eq!(decoded16.len(), 1);
        assert!((decoded16[0][0] - 0.5).abs() < 0.001);
        assert!((decoded16[0][1] + 0.5).abs() < 0.001);
    }

    #[test]
    fn resample_3khz_to_48khz_expands_by_16x() {
        let src = vec![[0.0, 0.0], [1.0, -1.0]];
        let dst = resample_stereo_f32(&src, 3000, 48000);
        assert_eq!(dst.len(), 32);
        assert!((dst[0][0] - 0.0).abs() < 1e-6);
        assert!((dst[16][0] - 1.0).abs() < 1e-6);
        assert!((dst[16][1] + 1.0).abs() < 1e-6);
    }

    #[test]
    fn bt_haptics_report_0x32_has_valid_crc32_and_payload() {
        let pcm = [0x22u8; BT_HAPTICS_CHUNK_BYTES];
        let report = encode_dualsense_bt_haptics_report(5, &pcm);
        assert_eq!(report.len(), BT_HAPTICS_REPORT_LEN);
        assert_eq!(report[0], 0x32);
        assert_eq!(report[1], (5 << 4) | 0x02);
        assert_eq!(&report[10..10 + BT_HAPTICS_CHUNK_BYTES], &pcm);
        let expected_crc = crc32_bt_output(&report[..BT_HAPTICS_REPORT_LEN - 4]);
        let actual_crc =
            u32::from_le_bytes(report[BT_HAPTICS_REPORT_LEN - 4..].try_into().unwrap());
        assert_eq!(actual_crc, expected_crc);
    }

    #[test]
    fn dualsense_audio_device_name_matching() {
        assert!(is_dualsense_audio_device_name(
            "DualSense Wireless Controller"
        ));
        assert!(is_dualsense_audio_device_name("Wireless Controller"));
        assert!(!is_dualsense_audio_device_name("MacBook Pro Speakers"));
    }
}
