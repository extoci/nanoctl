use anyhow::{Context, Result, ensure};
use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};

#[derive(Default)]
pub(super) struct RgbaResizer {
    resizer: Resizer,
    workers: Vec<Resizer>,
    output: Vec<u8>,
}

const PARALLEL_PIXEL_THRESHOLD: usize = 1280 * 720;
const MAX_RESIZE_THREADS: usize = 4;

impl RgbaResizer {
    /// Resizes packed 8-bit RGBA/BGRA pixels into a persistent output buffer,
    /// avoiding multi-megabyte per-frame heap allocations on steady-state frames
    /// and splitting large frames into exact horizontal SIMD bands.
    pub(super) fn resize_into(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        target_width: u32,
        target_height: u32,
    ) -> Result<&[u8]> {
        ensure!(
            width > 0 && height > 0 && target_width > 0 && target_height > 0,
            "resize dimensions must be non-zero"
        );
        ensure!(
            (width as usize)
                .checked_mul(height as usize)
                .and_then(|n| n.checked_mul(4))
                == Some(pixels.len()),
            "resize pixels do not match RGBA dimensions"
        );
        let target_pixels = (target_width as usize)
            .checked_mul(target_height as usize)
            .context("resize target dimensions overflow")?;
        let output_len = target_pixels
            .checked_mul(4)
            .context("resize target dimensions overflow")?;
        if self.output.len() != output_len {
            self.output.resize(output_len, 0);
        }
        let source = ImageRef::new(width, height, pixels, PixelType::U8x4)?;
        let threads = if target_pixels >= PARALLEL_PIXEL_THRESHOLD && target_height >= 64 {
            std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_RESIZE_THREADS))
        } else {
            1
        };
        if threads <= 1 {
            let mut output = Image::from_slice_u8(
                target_width,
                target_height,
                &mut self.output,
                PixelType::U8x4,
            )?;
            self.resizer.resize(
                &source,
                &mut output,
                &ResizeOptions::new()
                    .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
                    .use_alpha(false),
            )?;
            return Ok(&self.output);
        }

        if self.workers.len() < threads - 1 {
            self.workers.resize_with(threads - 1, Resizer::new);
        }
        let rows_per_band = (target_height as usize).div_ceil(threads);
        let row_bytes = target_width as usize * 4;
        let y_scale = f64::from(height) / f64::from(target_height);
        let src_w = f64::from(width);

        let mut dst_bands: Vec<(usize, usize, &mut [u8])> = Vec::with_capacity(threads);
        let mut rest = self.output.as_mut_slice();
        let mut y0 = 0usize;
        while y0 < target_height as usize {
            let y1 = (y0 + rows_per_band).min(target_height as usize);
            let band_bytes = (y1 - y0) * row_bytes;
            let (band_slice, remaining) = rest.split_at_mut(band_bytes);
            dst_bands.push((y0, y1, band_slice));
            rest = remaining;
            y0 = y1;
        }

        let resize_band =
            |resizer: &mut Resizer, y0: usize, y1: usize, dst_slice: &mut [u8]| -> Result<()> {
                let band_h = (y1 - y0) as u32;
                let mut dst =
                    Image::from_slice_u8(target_width, band_h, dst_slice, PixelType::U8x4)?;
                let crop_top = y0 as f64 * y_scale;
                let crop_h = (y1 - y0) as f64 * y_scale;
                let options = ResizeOptions::new()
                    .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
                    .use_alpha(false)
                    .crop(0.0, crop_top, src_w, crop_h);
                resizer.resize(&source, &mut dst, &options)?;
                Ok(())
            };

        let mut bands_iter = dst_bands.into_iter();
        let Some((first_y0, first_y1, first_slice)) = bands_iter.next() else {
            return Ok(&self.output);
        };
        let worker_slice = &mut self.workers[..threads - 1];
        let mut results: Vec<Result<()>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(threads - 1);
            for ((y0, y1, slice), worker) in bands_iter.zip(worker_slice.iter_mut()) {
                handles.push(scope.spawn(move || resize_band(worker, y0, y1, slice)));
            }
            let first_res = resize_band(&mut self.resizer, first_y0, first_y1, first_slice);
            let mut out = Vec::with_capacity(threads);
            out.push(first_res);
            for handle in handles {
                out.push(
                    handle
                        .join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("resize worker panicked"))),
                );
            }
            out
        });
        for res in results.drain(..) {
            res?;
        }
        Ok(&self.output)
    }

    #[cfg(test)]
    pub(super) fn resize(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        target_width: u32,
        target_height: u32,
    ) -> Result<crate::display::RgbaImage> {
        let raw = self
            .resize_into(pixels, width, height, target_width, target_height)?
            .to_vec();
        crate::display::RgbaImage::from_raw(target_width, target_height, raw)
            .context("resizer returned invalid RGBA pixels")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::{Rgba, RgbaImage};

    /// Separable triangle-filter convolution reference (identical kernel to
    /// `fast_image_resize::FilterType::Bilinear` and `imageops::FilterType::Triangle`).
    fn reference_triangle_resize(source: &RgbaImage, target_w: u32, target_h: u32) -> RgbaImage {
        #[allow(clippy::too_many_arguments)]
        fn resample_1d(
            src: &[u8],
            src_len: usize,
            dst_len: usize,
            stride: usize,
            pixel_step: usize,
            dst: &mut [u8],
            dst_stride: usize,
            dst_step: usize,
            lines: usize,
        ) {
            let ratio = src_len as f64 / dst_len as f64;
            let filter_scale = ratio.max(1.0);
            let support = filter_scale;
            let mut weights = Vec::new();
            for out_idx in 0..dst_len {
                let center = (out_idx as f64 + 0.5) * ratio;
                let left = ((center - support).floor() as isize).max(0) as usize;
                let right = ((center + support).ceil() as isize).min(src_len as isize) as usize;
                weights.clear();
                let mut sum = 0.0f64;
                for i in left..right {
                    let dist = ((i as f64 + 0.5) - center).abs() / filter_scale;
                    let w = (1.0 - dist).max(0.0);
                    if w > 0.0 {
                        weights.push((i, w));
                        sum += w;
                    }
                }
                for line in 0..lines {
                    let mut acc = [0.0f64; 4];
                    for &(i, w) in &weights {
                        let off = line * stride + i * pixel_step;
                        for c in 0..4 {
                            acc[c] += f64::from(src[off + c]) * w;
                        }
                    }
                    let out_off = line * dst_stride + out_idx * dst_step;
                    for c in 0..4 {
                        dst[out_off + c] = (acc[c] / sum).round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }

        let sw = source.width() as usize;
        let sh = source.height() as usize;
        let tw = target_w as usize;
        let th = target_h as usize;
        let mut horiz = vec![0u8; tw * sh * 4];
        resample_1d(
            source.as_raw(),
            sw,
            tw,
            sw * 4,
            4,
            &mut horiz,
            tw * 4,
            4,
            sh,
        );
        let mut out = vec![0u8; tw * th * 4];
        resample_1d(&horiz, sh, th, 4, tw * 4, &mut out, 4, tw * 4, tw);
        RgbaImage::from_raw(target_w, target_h, out).unwrap()
    }

    #[test]
    fn triangle_matches_reference_across_dimensions_and_reuses_scratch() {
        let source = RgbaImage::from_fn(80, 60, |x, y| {
            Rgba([(x * 3) as u8, (y * 4) as u8, ((x + y) * 7) as u8, 255])
        });
        let mut resizer = RgbaResizer::default();
        for (width, height) in [(48, 36), (80, 60), (32, 24), (96, 72), (2, 2)] {
            let expected = reference_triangle_resize(&source, width, height);
            let actual = resizer
                .resize(source.as_raw(), 80, 60, width, height)
                .unwrap();
            assert_eq!(actual.dimensions(), expected.dimensions());
            for (actual, expected) in actual.as_raw().iter().zip(expected.as_raw()) {
                assert!(actual.abs_diff(*expected) <= 2, "{actual} != {expected}");
            }
        }
    }

    #[test]
    fn triangle_preserves_constant_rgba_without_premultiplication() {
        let source = RgbaImage::from_pixel(80, 60, Rgba([23, 42, 199, 17]));
        let output = RgbaResizer::default()
            .resize(source.as_raw(), 80, 60, 48, 36)
            .unwrap();
        assert!(output.pixels().all(|pixel| pixel.0 == [23, 42, 199, 17]));
    }

    #[test]
    fn triangle_rejects_empty_invalid_or_mismatched_buffers() {
        let mut resizer = RgbaResizer::default();
        assert!(resizer.resize(&[], 0, 0, 48, 36).is_err());
        assert!(resizer.resize(&[0; 16], 2, 2, 0, 0).is_err());
        assert!(resizer.resize(&[0; 15], 2, 2, 1, 1).is_err());
        assert!(resizer.resize(&[0; 17], 2, 2, 1, 1).is_err());
    }

    #[test]
    fn reuses_output_buffer_across_same_size_frames() {
        let source = RgbaImage::from_fn(80, 60, |x, y| {
            Rgba([(x * 3) as u8, (y * 4) as u8, ((x + y) * 7) as u8, 255])
        });
        let mut resizer = RgbaResizer::default();
        let first_ptr = resizer
            .resize_into(source.as_raw(), 80, 60, 48, 36)
            .unwrap()
            .as_ptr();
        let second = resizer
            .resize_into(source.as_raw(), 80, 60, 48, 36)
            .unwrap();
        assert_eq!(second.as_ptr(), first_ptr);
        assert_eq!(second.len(), 48 * 36 * 4);
    }

    #[test]
    fn parallel_bands_match_single_threaded_resizer() {
        for (sw, sh, tw, th) in [
            (2560u32, 1440u32, 1920u32, 1080u32),
            (1920, 1080, 1280, 720),
        ] {
            let mut src = vec![0u8; sw as usize * sh as usize * 4];
            let mut state = 0x1234_5678_u32;
            for b in &mut src {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                *b = state as u8;
            }
            let mut single = Resizer::new();
            let s = ImageRef::new(sw, sh, &src, PixelType::U8x4).unwrap();
            let mut expected = Image::new(tw, th, PixelType::U8x4);
            single
                .resize(
                    &s,
                    &mut expected,
                    &ResizeOptions::new()
                        .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
                        .use_alpha(false),
                )
                .unwrap();

            let mut parallel = RgbaResizer::default();
            let actual = parallel.resize_into(&src, sw, sh, tw, th).unwrap();
            let max_diff = actual
                .iter()
                .zip(expected.buffer())
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap();
            assert!(
                max_diff <= 1,
                "{sw}x{sh}->{tw}x{th}: parallel band resize drifted by {max_diff}"
            );
        }
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features media media::resize::tests::benchmark_resize_realistic -- --ignored --nocapture"]
    fn benchmark_resize_realistic() {
        fn gaming_frame(width: usize, height: usize, frame_idx: usize) -> Vec<u8> {
            let mut buf = vec![0u8; width * height * 4];
            let mut rng = 0x9e37_79b9_u32 ^ (frame_idx as u32).wrapping_mul(0x85eb_ca6b);
            let shift_x = frame_idx * 7;
            let shift_y = frame_idx * 3;
            for y in 0..height {
                let gy = (y + shift_y) % height;
                let row_off = y * width * 4;
                for x in 0..width {
                    rng ^= rng << 13;
                    rng ^= rng >> 17;
                    rng ^= rng << 5;
                    let gx = (x + shift_x) % width;
                    let grid = if (gx % 64 < 2) || (gy % 64 < 2) {
                        48u8
                    } else {
                        0u8
                    };
                    let noise = (rng & 31) as u8;
                    let off = row_off + x * 4;
                    buf[off] = ((gx * 255 / width) as u8)
                        .saturating_add(grid)
                        .saturating_add(noise);
                    buf[off + 1] = ((gy * 255 / height) as u8).saturating_add(noise >> 1);
                    buf[off + 2] = (((gx ^ gy) & 255) as u8).wrapping_add(noise);
                    buf[off + 3] = 255;
                }
            }
            buf
        }

        fn scalar_bilinear(src: &[u8], sw: usize, sh: usize, tw: usize, th: usize) -> Vec<u8> {
            let mut out = vec![0u8; tw * th * 4];
            let x_scale = sw as f32 / tw as f32;
            let y_scale = sh as f32 / th as f32;
            let x_samples: Vec<(usize, usize, f32)> = (0..tw)
                .map(|tx| {
                    let sx = ((tx as f32 + 0.5) * x_scale - 0.5).clamp(0.0, (sw - 1) as f32);
                    let x0 = sx.floor() as usize;
                    let x1 = (x0 + 1).min(sw - 1);
                    (x0, x1, sx - x0 as f32)
                })
                .collect();
            for ty in 0..th {
                let sy = ((ty as f32 + 0.5) * y_scale - 0.5).clamp(0.0, (sh - 1) as f32);
                let y0 = sy.floor() as usize;
                let y1 = (y0 + 1).min(sh - 1);
                let fy = sy - y0 as f32;
                let row0 = y0 * sw * 4;
                let row1 = y1 * sw * 4;
                let dst_row = ty * tw * 4;
                for (tx, &(x0, x1, fx)) in x_samples.iter().enumerate() {
                    let i00 = row0 + x0 * 4;
                    let i10 = row0 + x1 * 4;
                    let i01 = row1 + x0 * 4;
                    let i11 = row1 + x1 * 4;
                    let w00 = (1.0 - fx) * (1.0 - fy);
                    let w10 = fx * (1.0 - fy);
                    let w01 = (1.0 - fx) * fy;
                    let w11 = fx * fy;
                    let dst = dst_row + tx * 4;
                    for c in 0..4 {
                        let v = src[i00 + c] as f32 * w00
                            + src[i10 + c] as f32 * w10
                            + src[i01 + c] as f32 * w01
                            + src[i11 + c] as f32 * w11;
                        out[dst + c] = v.round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
            out
        }

        fn measure(mut f: impl FnMut(), trials: usize, iters: usize) -> (f64, f64, f64) {
            for _ in 0..3 {
                f();
            }
            let (mut p50s, mut p95s, mut p99s) = (Vec::new(), Vec::new(), Vec::new());
            for _ in 0..trials {
                let mut s = Vec::with_capacity(iters);
                for _ in 0..iters {
                    let t0 = std::time::Instant::now();
                    f();
                    s.push(t0.elapsed().as_secs_f64() * 1000.0);
                }
                s.sort_by(|a, b| a.total_cmp(b));
                p50s.push(s[iters / 2]);
                p95s.push(s[(iters * 95 / 100).min(iters - 1)]);
                p99s.push(s[(iters * 99 / 100).min(iters - 1)]);
            }
            p50s.sort_by(|a, b| a.total_cmp(b));
            p95s.sort_by(|a, b| a.total_cmp(b));
            p99s.sort_by(|a, b| a.total_cmp(b));
            (p50s[trials / 2], p95s[trials / 2], p99s[trials / 2])
        }

        for (label, sw, sh, tw, th) in [
            ("4K->1080p", 3840u32, 2160u32, 1920u32, 1080u32),
            ("1440p->1080p", 2560, 1440, 1920, 1080),
            ("4K->1440p", 3840, 2160, 2560, 1440),
        ] {
            let src = gaming_frame(sw as usize, sh as usize, 1);
            let scalar = measure(
                || {
                    std::hint::black_box(scalar_bilinear(
                        &src,
                        sw as usize,
                        sh as usize,
                        tw as usize,
                        th as usize,
                    ));
                },
                3,
                15,
            );
            let mut alloc_resizer = Resizer::new();
            let simd_alloc = measure(
                || {
                    let s = ImageRef::new(sw, sh, &src, PixelType::U8x4).unwrap();
                    let mut out = Image::new(tw, th, PixelType::U8x4);
                    alloc_resizer
                        .resize(
                            &s,
                            &mut out,
                            &ResizeOptions::new()
                                .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
                                .use_alpha(false),
                        )
                        .unwrap();
                    std::hint::black_box(out.into_vec());
                },
                3,
                40,
            );
            let mut reuse_resizer = RgbaResizer::default();
            let simd_reuse = measure(
                || {
                    let out = reuse_resizer.resize_into(&src, sw, sh, tw, th).unwrap();
                    std::hint::black_box(out);
                },
                3,
                40,
            );
            println!(
                "{label:<12} | scalar P50={:.3}ms P95={:.3}ms | simd+alloc P50={:.3}ms P95={:.3}ms | simd+reuse P50={:.3}ms P95={:.3}ms (vs scalar {:.1}x, vs alloc {:.2}x)",
                scalar.0,
                scalar.1,
                simd_alloc.0,
                simd_alloc.1,
                simd_reuse.0,
                simd_reuse.1,
                scalar.0 / simd_reuse.0,
                simd_alloc.0 / simd_reuse.0,
            );
        }
    }
}
