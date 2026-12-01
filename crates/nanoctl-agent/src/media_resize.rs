use crate::display::RgbaImage;
use anyhow::{Context, Result, ensure};
use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};

#[derive(Default)]
pub(super) struct RgbaResizer {
    resizer: Resizer,
}

impl RgbaResizer {
    pub(super) fn resize(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        target_width: u32,
        target_height: u32,
    ) -> Result<RgbaImage> {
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
        let mut output = Image::new(target_width, target_height, PixelType::U8x4);
        self.resizer.resize(
            &source,
            &mut output,
            &ResizeOptions::new()
                .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
                .use_alpha(false),
        )?;
        RgbaImage::from_raw(target_width, target_height, output.into_vec())
            .context("resizer returned invalid RGBA pixels")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::Rgba;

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
}
