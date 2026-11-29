use rayon::prelude::*;

use crate::types::{MediaError, PixelFormat, RawFrame};

/// Fits source dimensions inside the configured bounds without upscaling, rounding
/// down to even dimensions because every v4 encoder currently requires them.
pub(crate) fn fit_dimensions(
    width: u32,
    height: u32,
    max_width: u32,
    max_height: u32,
) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (2, 2);
    }
    let scale = (f64::from(max_width) / f64::from(width))
        .min(f64::from(max_height) / f64::from(height))
        .min(1.0);
    let fitted_width = ((f64::from(width) * scale).floor() as u32).max(2) & !1;
    let fitted_height = ((f64::from(height) * scale).floor() as u32).max(2) & !1;
    (fitted_width, fitted_height)
}

#[derive(Clone, Copy)]
struct AxisSample {
    first: usize,
    second: usize,
    second_weight: u32,
}

fn axis_samples(source: u32, target: u32) -> Vec<AxisSample> {
    let scale = f64::from(source) / f64::from(target);
    (0..target)
        .map(|target_index| {
            let center = (f64::from(target_index) + 0.5) * scale - 0.5;
            if center <= 0.0 {
                return AxisSample {
                    first: 0,
                    second: 0,
                    second_weight: 0,
                };
            }
            let first = center.floor() as usize;
            if first >= source as usize - 1 {
                return AxisSample {
                    first: source as usize - 1,
                    second: source as usize - 1,
                    second_weight: 0,
                };
            }
            AxisSample {
                first,
                second: first + 1,
                second_weight: ((center - first as f64) * 256.0).round() as u32,
            }
        })
        .collect()
}

/// Fixed-point bilinear RGBA/BGRA scaler. Channel order does not matter because
/// scaling is component-wise. Row work is parallel; scaling must never become the
/// latency bottleneck that resolution caps were meant to remove.
#[derive(Default)]
pub(crate) struct FrameScaler {
    dimensions: (u32, u32, u32, u32),
    x_samples: Vec<AxisSample>,
    y_samples: Vec<AxisSample>,
}

impl FrameScaler {
    pub(crate) fn scale(
        &mut self,
        frame: RawFrame,
        max_width: u32,
        max_height: u32,
    ) -> Result<RawFrame, MediaError> {
        let (target_width, target_height) =
            fit_dimensions(frame.width, frame.height, max_width, max_height);
        if target_width == frame.width && target_height == frame.height {
            return Ok(frame);
        }
        if !matches!(frame.format, PixelFormat::Rgba32 | PixelFormat::Bgra32) {
            return Err(MediaError::Encode(
                "configured resolution limit requires scaling non-RGBA capture".to_string(),
            ));
        }
        let source_len = (frame.width as usize)
            .checked_mul(frame.height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or(MediaError::Encode(
                "capture dimensions overflow".to_string(),
            ))?;
        if frame.pixels.len() != source_len {
            return Err(MediaError::Encode(
                "capture frame length does not match its dimensions".to_string(),
            ));
        }
        let dimensions = (frame.width, frame.height, target_width, target_height);
        if self.dimensions != dimensions {
            self.x_samples = axis_samples(frame.width, target_width);
            self.y_samples = axis_samples(frame.height, target_height);
            self.dimensions = dimensions;
        }

        let source_width = frame.width as usize;
        let target_row_bytes = target_width as usize * 4;
        let output_len = target_row_bytes * target_height as usize;
        let mut pixels = Vec::with_capacity(output_len);
        let exact_halfscale = target_width.checked_mul(2) == Some(frame.width)
            && target_height.checked_mul(2) == Some(frame.height);
        pixels
            .spare_capacity_mut()
            .par_chunks_exact_mut(target_row_bytes)
            .enumerate()
            .for_each(|(target_y, output_row)| {
                if exact_halfscale {
                    // At exactly 2:1 the bilinear sample weights are all 1/2, so every
                    // output channel is the rounded mean of a 2x2 source block. Writing
                    // that as dense row chunks lets LLVM use SIMD instead of the generic
                    // gather loop below.
                    let source_row_bytes = source_width * 4;
                    let top = &frame.pixels
                        [target_y * 2 * source_row_bytes..(target_y * 2 + 1) * source_row_bytes];
                    let bottom = &frame.pixels[(target_y * 2 + 1) * source_row_bytes
                        ..(target_y * 2 + 2) * source_row_bytes];
                    for ((output, top), bottom) in output_row
                        .chunks_exact_mut(4)
                        .zip(top.chunks_exact(8))
                        .zip(bottom.chunks_exact(8))
                    {
                        for channel in 0..4 {
                            output[channel].write(
                                ((u16::from(top[channel])
                                    + u16::from(top[channel + 4])
                                    + u16::from(bottom[channel])
                                    + u16::from(bottom[channel + 4])
                                    + 2)
                                    / 4) as u8,
                            );
                        }
                    }
                    return;
                }
                let y = self.y_samples[target_y];
                let first_row = y.first * source_width;
                let second_row = y.second * source_width;
                let wy2 = y.second_weight;
                let wy1 = 256 - wy2;
                for (target_x, x) in self.x_samples.iter().enumerate() {
                    let wx2 = x.second_weight;
                    let wx1 = 256 - wx2;
                    let first = (first_row + x.first) * 4;
                    let first_right = (first_row + x.second) * 4;
                    let second = (second_row + x.first) * 4;
                    let second_right = (second_row + x.second) * 4;
                    for channel in 0..4 {
                        let top = u32::from(frame.pixels[first + channel]) * wx1
                            + u32::from(frame.pixels[first_right + channel]) * wx2;
                        let bottom = u32::from(frame.pixels[second + channel]) * wx1
                            + u32::from(frame.pixels[second_right + channel]) * wx2;
                        output_row[target_x * 4 + channel]
                            .write(((top * wy1 + bottom * wy2 + 32_768) >> 16) as u8);
                    }
                }
            });
        // SAFETY: the parallel row pass above covers every output row exactly once, and
        // both scaling paths write all four channels of every pixel in their row. The
        // vector length is only exposed after that pass has completed; while writing, a
        // panic cannot drop uninitialized bytes because the length is still zero.
        unsafe { pixels.set_len(output_len) };

        let mut scaled = RawFrame::new(
            frame.capture_time_us,
            target_width,
            target_height,
            frame.format,
            pixels,
        );
        scaled.capture_sequence = frame.capture_sequence;
        scaled.source_generation = frame.source_generation;
        scaled.has_new_damage = frame.has_new_damage;
        Ok(scaled)
    }
}

#[cfg(test)]
mod tests {
    use super::{FrameScaler, axis_samples, fit_dimensions};
    use crate::types::{PixelFormat, RawFrame};

    #[test]
    fn fit_dimensions_preserves_aspect_and_even_encoder_dimensions() {
        assert_eq!(fit_dimensions(1600, 1200, 1920, 1080), (1440, 1080));
        assert_eq!(fit_dimensions(1280, 720, 1920, 1080), (1280, 720));
        assert_eq!(fit_dimensions(3, 3, 2, 2), (2, 2));
    }

    #[test]
    fn scaling_honors_resolution_limit_and_preserves_capture_metadata() {
        let pixels = vec![42; 1600 * 1200 * 4];
        let mut frame = RawFrame::new(123, 1600, 1200, PixelFormat::Bgra32, pixels);
        frame.capture_sequence = 77;
        frame.has_new_damage = false;
        let scaled = FrameScaler::default()
            .scale(frame, 1920, 1080)
            .expect("scaling should succeed");
        assert_eq!((scaled.width, scaled.height), (1440, 1080));
        assert_eq!(scaled.capture_time_us, 123);
        assert_eq!(scaled.capture_sequence, 77);
        assert!(!scaled.has_new_damage);
        assert_eq!(scaled.pixels.len(), 1440 * 1080 * 4);
        assert!(scaled.pixels.iter().all(|pixel| *pixel == 42));
    }

    #[test]
    fn bilinear_scaling_interpolates_channels_independently() {
        let mut pixels = Vec::new();
        for _y in 0..2 {
            for value in [0_u8, 85, 170, 255] {
                pixels.extend_from_slice(&[value, value, value, 255]);
            }
        }
        let scaled = FrameScaler::default()
            .scale(RawFrame::new(0, 4, 2, PixelFormat::Rgba32, pixels), 2, 2)
            .unwrap();
        assert_eq!((scaled.width, scaled.height), (2, 2));
        assert_eq!(scaled.pixels[2], 43);
        assert_eq!(scaled.pixels[6], 213);
        assert_eq!(scaled.pixels[3], 255);
    }

    #[test]
    fn exact_halfscale_matches_fixed_point_bilinear_reference() {
        let (width, height) = (32_u32, 16_u32);
        let pixels: Vec<u8> = (0..width as usize * height as usize * 4)
            .map(|index| ((index * 37 + index / 4 * 11) % 251) as u8)
            .collect();
        let scaled = FrameScaler::default()
            .scale(
                RawFrame::new(0, width, height, PixelFormat::Rgba32, pixels.clone()),
                width / 2,
                height / 2,
            )
            .unwrap();
        let x_samples = axis_samples(width, width / 2);
        let y_samples = axis_samples(height, height / 2);
        let mut max_error = 0_u8;
        for (target_y, y) in y_samples.iter().enumerate() {
            for (target_x, x) in x_samples.iter().enumerate() {
                for channel in 0..4 {
                    let sample = |row: usize, column: usize| {
                        u32::from(pixels[(row * width as usize + column) * 4 + channel])
                    };
                    let top = sample(y.first, x.first) * (256 - x.second_weight)
                        + sample(y.first, x.second) * x.second_weight;
                    let bottom = sample(y.second, x.first) * (256 - x.second_weight)
                        + sample(y.second, x.second) * x.second_weight;
                    let expected =
                        ((top * (256 - y.second_weight) + bottom * y.second_weight + 32_768) >> 16)
                            as u8;
                    let actual = scaled.pixels[(target_y * 16 + target_x) * 4 + channel];
                    max_error = max_error.max(actual.abs_diff(expected));
                }
            }
        }
        assert!(max_error <= 2, "max pixel error {max_error}");
    }

    #[test]
    fn scaling_rejects_planar_input_instead_of_silently_exceeding_limits() {
        let frame = RawFrame::new(0, 4, 4, PixelFormat::Nv12, vec![0; 24]);
        assert!(FrameScaler::default().scale(frame, 2, 2).is_err());
    }

    #[test]
    #[ignore = "performance benchmark; run with cargo test --release -- --ignored --nocapture"]
    fn bench_scaling_4k_and_1440p() {
        use std::time::{Duration, Instant};

        fn bench(source: (u32, u32), target: (u32, u32), frames: usize) {
            let len = source.0 as usize * source.1 as usize * 4;
            let mut pixels = vec![0_u8; len];
            for (index, byte) in pixels.iter_mut().enumerate() {
                *byte = ((index / 4 + index % 4 * 17) % 251) as u8;
            }
            let frame = RawFrame::new(0, source.0, source.1, PixelFormat::Bgra32, pixels);
            let mut scaler = FrameScaler::default();
            let warm = scaler.scale(frame.clone(), target.0, target.1).unwrap();
            assert_eq!((warm.width, warm.height), target);
            let mut times = Vec::with_capacity(frames);
            let start = Instant::now();
            for _ in 0..frames {
                let frame_start = Instant::now();
                let scaled = scaler.scale(frame.clone(), target.0, target.1).unwrap();
                times.push(frame_start.elapsed());
                std::hint::black_box(scaled);
            }
            times.sort_unstable();
            let total = start.elapsed();
            let p50 = times[frames / 2];
            let p99 = times[(frames * 99 / 100).min(frames - 1)];
            println!(
                "{}x{} -> {}x{}: p50={p50:?} p99={p99:?} total={total:?}",
                source.0, source.1, target.0, target.1
            );
            assert!(p50 < Duration::from_secs(1));
        }

        bench((3840, 2160), (1920, 1080), 60);
        bench((2560, 1440), (1280, 720), 60);
    }
}
