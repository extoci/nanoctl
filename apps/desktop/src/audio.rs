use anyhow::{Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

pub struct AudioPlayer {
    queue: Arc<Mutex<VecDeque<f32>>>,
    decoder: opus::Decoder,
    input_rate: u32,
    output_rate: u32,
    output_channels: usize,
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
        let queue = Arc::new(Mutex::new(VecDeque::<f32>::new()));
        let writer = queue.clone();
        let stream = device.build_output_stream(
            &config,
            move |data: &mut [f32], _| {
                if let Ok(mut q) = writer.lock() {
                    for sample in data {
                        *sample = q.pop_front().unwrap_or(0.0)
                    }
                }
            },
            |_| {},
            None,
        )?;
        stream.play()?;
        Ok(Self {
            queue,
            decoder: opus::Decoder::new(48_000, opus::Channels::Stereo)?,
            input_rate: 48_000,
            output_rate,
            output_channels,
            _stream: stream,
        })
    }

    pub fn push_opus(&mut self, packet: &[u8]) {
        let mut pcm = vec![0.0f32; 5760 * 2];
        let Ok(frames) = self.decoder.decode_float(packet, &mut pcm, false) else {
            return;
        };
        pcm.truncate(frames * 2);
        let out_frames = (frames * self.output_rate as usize) / self.input_rate as usize;
        if out_frames == 0 {
            return;
        }
        let mut stereo = Vec::with_capacity(out_frames * 2);
        for out in 0..out_frames {
            let pos = out as f32 * (frames.saturating_sub(1)) as f32
                / out_frames.saturating_sub(1).max(1) as f32;
            let index = pos.floor() as usize;
            let frac = pos - index as f32;
            let next = (index + 1).min(frames - 1);
            for ch in 0..2 {
                let a = pcm[index * 2 + ch];
                let b = pcm[next * 2 + ch];
                stereo.push(a + (b - a) * frac);
            }
        }
        let mut mapped = Vec::with_capacity(out_frames * self.output_channels);
        for frame in stereo.chunks_exact(2) {
            for ch in 0..self.output_channels {
                mapped.push(if self.output_channels == 1 {
                    (frame[0] + frame[1]) * 0.5
                } else {
                    frame[ch.min(1)]
                });
            }
        }
        if let Ok(mut q) = self.queue.lock() {
            let cap = (self.output_rate as usize / 4) * self.output_channels;
            q.extend(mapped);
            while q.len() > cap {
                q.pop_front();
            }
        }
    }
}

// CoreAudio stream objects are owned solely by the player and their callbacks only touch the
// lock-protected queue. Moving ownership to the RTP reader thread is safe on macOS.
unsafe impl Send for AudioPlayer {}
