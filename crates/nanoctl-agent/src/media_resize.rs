#[cfg(test)]
use anyhow::Context;
use anyhow::{Result, ensure};
use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};
#[cfg(test)]
use xcap::image::RgbaImage;

#[derive(Default)]
pub(super) struct RgbaResizer {
    resizer: Resizer,
}

impl RgbaResizer {
    pub(super) fn resize_into(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        target_width: u32,
        target_height: u32,
        output_pixels: &mut Vec<u8>,
    ) -> Result<()> {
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
        let source = ImageRef::new(width, height, pixels, PixelType::U8x4)?;
        let output_len = target_width as usize * target_height as usize * 4;
        if output_pixels.len() != output_len {
            output_pixels.resize(output_len, 0);
        }
        let mut output = Image::from_slice_u8(
            target_width,
            target_height,
            output_pixels.as_mut_slice(),
            PixelType::U8x4,
        )?;
        self.resizer.resize(
            &source,
            &mut output,
            &ResizeOptions::new()
                .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
                .use_alpha(false),
        )?;
        Ok(())
    }

    #[cfg(test)]
    fn resize(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        target_width: u32,
        target_height: u32,
    ) -> Result<RgbaImage> {
        let mut output = Vec::new();
        self.resize_into(
            pixels,
            width,
            height,
            target_width,
            target_height,
            &mut output,
        )?;
        xcap::image::RgbaImage::from_raw(target_width, target_height, output)
            .context("resizer returned invalid RGBA pixels")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xcap::image::{Rgba, imageops};

    #[test]
    fn triangle_matches_reference_across_dimensions_and_reuses_scratch() {
        let source = RgbaImage::from_fn(80, 60, |x, y| {
            Rgba([(x * 3) as u8, (y * 4) as u8, ((x + y) * 7) as u8, 255])
        });
        let mut resizer = RgbaResizer::default();
        for (width, height) in [(48, 36), (80, 60), (32, 24), (96, 72), (2, 2)] {
            let expected = imageops::resize(&source, width, height, imageops::FilterType::Triangle);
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
    #[ignore = "timing benchmark: cargo test --release media::resize::tests::resize_benchmark -- --ignored --nocapture"]
    fn resize_benchmark() {
        let (width, height, target_width, target_height) = (1600_u32, 1200_u32, 1280_u32, 720_u32);
        let source = xcap::image::RgbaImage::from_fn(width, height, |x, y| {
            xcap::image::Rgba([
                (x % 251) as u8,
                (y % 241) as u8,
                ((x * 3 + y * 7) % 239) as u8,
                255,
            ])
        });
        let iterations = 20;
        let reference_started = std::time::Instant::now();
        let mut reference = None;
        for _ in 0..iterations {
            reference = Some(imageops::resize(
                &source,
                target_width,
                target_height,
                imageops::FilterType::Triangle,
            ));
        }
        let reference_elapsed = reference_started.elapsed();
        let reference = reference.unwrap();

        let mut resizer = RgbaResizer::default();
        let mut scratch = Vec::new();
        let fast_started = std::time::Instant::now();
        for _ in 0..iterations {
            resizer
                .resize_into(
                    source.as_raw(),
                    width,
                    height,
                    target_width,
                    target_height,
                    &mut scratch,
                )
                .unwrap();
        }
        let fast_elapsed = fast_started.elapsed();
        let max_diff = scratch
            .iter()
            .zip(reference.as_raw())
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or_default();
        let different = scratch
            .iter()
            .zip(reference.as_raw())
            .filter(|(a, b)| a != b)
            .count();
        let mse = scratch
            .iter()
            .zip(reference.as_raw())
            .map(|(a, b)| {
                let diff = f64::from(a.abs_diff(*b));
                diff * diff
            })
            .sum::<f64>()
            / scratch.len() as f64;
        let psnr = if mse == 0.0 {
            f64::INFINITY
        } else {
            10.0 * (255.0_f64 * 255.0 / mse).log10()
        };
        assert!(max_diff <= 1);
        assert!(psnr > 50.0);
        eprintln!(
            "resize output bytes: different={different}/{} max_diff={max_diff} psnr={psnr:.2}dB",
            scratch.len()
        );
        eprintln!(
            "1600x1200 -> 1280x720 RGBA resize: imageops {:.3}ms/frame, fast_image_resize reusable-output {:.3}ms/frame ({:.1}x faster)",
            reference_elapsed.as_secs_f64() * 1e3 / iterations as f64,
            fast_elapsed.as_secs_f64() * 1e3 / iterations as f64,
            reference_elapsed.as_secs_f64() / fast_elapsed.as_secs_f64(),
        );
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
}
