use std::{
    marker::PhantomData,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
};

use anyhow::{Context, Result, ensure};
use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};

#[derive(Default)]
pub(super) struct RgbaResizer {
    resizer: Resizer,
    half_scratch: Vec<u8>,
    workers: Vec<ResizeWorker>,
    thread_limit: Option<usize>,
    output: Arc<Vec<u8>>,
}

const PARALLEL_PIXEL_THRESHOLD: usize = 1280 * 720;
const PARALLEL_SOURCE_PIXEL_THRESHOLD: usize = 1920 * 1080;
const HIGH_RES_HALF_SOURCE_PIXEL_THRESHOLD: usize = 3840 * 2160;
const BASE_RESIZE_THREADS: usize = 4;
const MAX_RESIZE_THREADS: usize = 8;

/// A job borrows the full source and one disjoint destination band.
struct BandJob<'a> {
    source: &'a [u8],
    output: &'a mut [u8],
    width: u32,
    height: u32,
    target_width: u32,
    target_height: u32,
    band_y0: u32,
    band_height: u32,
    crop_top: f64,
    crop_height: f64,
    #[cfg(test)]
    panic: bool,
}

#[inline]
fn is_exact_half_downscale(width: u32, height: u32, target_width: u32, target_height: u32) -> bool {
    target_width >= 4
        && target_height >= 4
        && width == target_width.saturating_mul(2)
        && height == target_height.saturating_mul(2)
}

#[inline]
fn downscale_2x_vertical_row_scalar(r0: &[u8], r1: &[u8], r2: &[u8], r3: &[u8], out: &mut [u8]) {
    for i in 0..out.len() {
        let sum =
            u16::from(r0[i]) + 3 * (u16::from(r1[i]) + u16::from(r2[i])) + u16::from(r3[i]) + 4;
        out[i] = (sum >> 3) as u8;
    }
}

#[inline]
fn downscale_2x_vertical_edge_row(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    first_heavy: bool,
    out: &mut [u8],
) {
    if first_heavy {
        for i in 0..out.len() {
            let sum = 3 * (u16::from(r0[i]) + u16::from(r1[i])) + u16::from(r2[i]) + 3;
            out[i] = (sum / 7) as u8;
        }
    } else {
        for i in 0..out.len() {
            let sum = u16::from(r0[i]) + 3 * (u16::from(r1[i]) + u16::from(r2[i])) + 3;
            out[i] = (sum / 7) as u8;
        }
    }
}

#[inline]
fn downscale_2x_horizontal_row_scalar(vrow: &[u8], dst: &mut [u8], target_width: usize) {
    // Left edge (x = 0): weights [3, 3, 1] / 7.
    for c in 0..4 {
        let sum = 3 * (u16::from(vrow[c]) + u16::from(vrow[4 + c])) + u16::from(vrow[8 + c]) + 3;
        dst[c] = (sum / 7) as u8;
    }
    // Interior (1..target_width - 1): weights [1, 3, 3, 1] / 8.
    for x in 1..target_width - 1 {
        let s = (2 * x - 1) * 4;
        let d = x * 4;
        for c in 0..4 {
            let sum = u16::from(vrow[s + c])
                + 3 * (u16::from(vrow[s + 4 + c]) + u16::from(vrow[s + 8 + c]))
                + u16::from(vrow[s + 12 + c])
                + 4;
            dst[d + c] = (sum >> 3) as u8;
        }
    }
    // Right edge (x = target_width - 1): weights [1, 3, 3] / 7.
    let s = (2 * target_width - 3) * 4;
    let d = (target_width - 1) * 4;
    for c in 0..4 {
        let sum = u16::from(vrow[s + c])
            + 3 * (u16::from(vrow[s + 4 + c]) + u16::from(vrow[s + 8 + c]))
            + 3;
        dst[d + c] = (sum / 7) as u8;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn downscale_2x_vertical_row_avx2(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    out: &mut [u8],
) {
    use std::arch::x86_64::{
        _mm256_add_epi16, _mm256_loadu_si256, _mm256_packus_epi16, _mm256_set1_epi16,
        _mm256_setzero_si256, _mm256_slli_epi16, _mm256_srli_epi16, _mm256_storeu_si256,
        _mm256_unpackhi_epi8, _mm256_unpacklo_epi8,
    };

    let len = out.len();
    let mut offset = 0usize;
    let zero = _mm256_setzero_si256();
    let four = _mm256_set1_epi16(4);

    // Process 32 bytes (8 RGBA pixels) per iteration in-lane:
    // unpacklo/unpackhi + packus_epi16 preserves exact byte order with zero cross-lane permutes.
    while offset + 32 <= len {
        unsafe {
            let v0 = _mm256_loadu_si256(r0.as_ptr().add(offset).cast());
            let v1 = _mm256_loadu_si256(r1.as_ptr().add(offset).cast());
            let v2 = _mm256_loadu_si256(r2.as_ptr().add(offset).cast());
            let v3 = _mm256_loadu_si256(r3.as_ptr().add(offset).cast());

            let a_lo = _mm256_unpacklo_epi8(v0, zero);
            let b_lo = _mm256_unpacklo_epi8(v1, zero);
            let c_lo = _mm256_unpacklo_epi8(v2, zero);
            let d_lo = _mm256_unpacklo_epi8(v3, zero);
            let bc_lo = _mm256_add_epi16(b_lo, c_lo);
            let bc3_lo = _mm256_add_epi16(bc_lo, _mm256_slli_epi16(bc_lo, 1));
            let res_lo = _mm256_srli_epi16(
                _mm256_add_epi16(_mm256_add_epi16(a_lo, d_lo), _mm256_add_epi16(bc3_lo, four)),
                3,
            );

            let a_hi = _mm256_unpackhi_epi8(v0, zero);
            let b_hi = _mm256_unpackhi_epi8(v1, zero);
            let c_hi = _mm256_unpackhi_epi8(v2, zero);
            let d_hi = _mm256_unpackhi_epi8(v3, zero);
            let bc_hi = _mm256_add_epi16(b_hi, c_hi);
            let bc3_hi = _mm256_add_epi16(bc_hi, _mm256_slli_epi16(bc_hi, 1));
            let res_hi = _mm256_srli_epi16(
                _mm256_add_epi16(_mm256_add_epi16(a_hi, d_hi), _mm256_add_epi16(bc3_hi, four)),
                3,
            );

            let packed = _mm256_packus_epi16(res_lo, res_hi);
            _mm256_storeu_si256(out.as_mut_ptr().add(offset).cast(), packed);
        }
        offset += 32;
    }

    if offset < len {
        downscale_2x_vertical_row_scalar(
            &r0[offset..len],
            &r1[offset..len],
            &r2[offset..len],
            &r3[offset..len],
            &mut out[offset..len],
        );
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn downscale_2x_horizontal_row_avx2(vrow: &[u8], dst: &mut [u8], target_width: usize) {
    use std::arch::x86_64::{
        _mm256_add_epi16, _mm256_castps_si256, _mm256_castsi256_ps, _mm256_loadu_si256,
        _mm256_packus_epi16, _mm256_permute4x64_epi64, _mm256_set1_epi16, _mm256_setzero_si256,
        _mm256_shuffle_ps, _mm256_slli_epi16, _mm256_srli_epi16, _mm256_storeu_si256,
        _mm256_unpackhi_epi8, _mm256_unpacklo_epi8,
    };

    // Left edge (x = 0): weights [3, 3, 1] / 7.
    for c in 0..4 {
        let sum = 3 * (u16::from(vrow[c]) + u16::from(vrow[4 + c])) + u16::from(vrow[8 + c]) + 3;
        dst[c] = (sum / 7) as u8;
    }

    let zero = _mm256_setzero_si256();
    let four = _mm256_set1_epi16(4);
    let mut x = 1usize;
    // Each SIMD step outputs 8 pixels [x..x+8) (32 bytes) and reads up to source pixel 2x + 17.
    while x + 9 <= target_width {
        unsafe {
            let base = (2 * x - 1) * 4;
            let v0 = _mm256_castsi256_ps(_mm256_loadu_si256(vrow.as_ptr().add(base).cast()));
            let v1 = _mm256_castsi256_ps(_mm256_loadu_si256(vrow.as_ptr().add(base + 32).cast()));
            let v2 = _mm256_castsi256_ps(_mm256_loadu_si256(vrow.as_ptr().add(base + 8).cast()));
            let v3 = _mm256_castsi256_ps(_mm256_loadu_si256(vrow.as_ptr().add(base + 40).cast()));

            // Each vector holds 8 pixels in lane order [0, 1, 4, 5 | 2, 3, 6, 7].
            let a8 = _mm256_castps_si256(_mm256_shuffle_ps(v0, v1, 0x88));
            let b8 = _mm256_castps_si256(_mm256_shuffle_ps(v0, v1, 0xDD));
            let c8 = _mm256_castps_si256(_mm256_shuffle_ps(v2, v3, 0x88));
            let d8 = _mm256_castps_si256(_mm256_shuffle_ps(v2, v3, 0xDD));

            let a_lo = _mm256_unpacklo_epi8(a8, zero);
            let b_lo = _mm256_unpacklo_epi8(b8, zero);
            let c_lo = _mm256_unpacklo_epi8(c8, zero);
            let d_lo = _mm256_unpacklo_epi8(d8, zero);
            let bc_lo = _mm256_add_epi16(b_lo, c_lo);
            let bc3_lo = _mm256_add_epi16(bc_lo, _mm256_slli_epi16(bc_lo, 1));
            let res_lo = _mm256_srli_epi16(
                _mm256_add_epi16(_mm256_add_epi16(a_lo, d_lo), _mm256_add_epi16(bc3_lo, four)),
                3,
            );

            let a_hi = _mm256_unpackhi_epi8(a8, zero);
            let b_hi = _mm256_unpackhi_epi8(b8, zero);
            let c_hi = _mm256_unpackhi_epi8(c8, zero);
            let d_hi = _mm256_unpackhi_epi8(d8, zero);
            let bc_hi = _mm256_add_epi16(b_hi, c_hi);
            let bc3_hi = _mm256_add_epi16(bc_hi, _mm256_slli_epi16(bc_hi, 1));
            let res_hi = _mm256_srli_epi16(
                _mm256_add_epi16(_mm256_add_epi16(a_hi, d_hi), _mm256_add_epi16(bc3_hi, four)),
                3,
            );

            // Pack in-lane -> [out0, out1, out4, out5 | out2, out3, out6, out7],
            // then permute 64-bit chunks [0, 2, 1, 3] -> [out0..out7].
            let packed = _mm256_packus_epi16(res_lo, res_hi);
            let ordered = _mm256_permute4x64_epi64::<0xD8>(packed);
            _mm256_storeu_si256(dst.as_mut_ptr().add(x * 4).cast(), ordered);
        }
        x += 8;
    }

    while x + 1 < target_width {
        let s = (2 * x - 1) * 4;
        let d = x * 4;
        for c in 0..4 {
            let sum = u16::from(vrow[s + c])
                + 3 * (u16::from(vrow[s + 4 + c]) + u16::from(vrow[s + 8 + c]))
                + u16::from(vrow[s + 12 + c])
                + 4;
            dst[d + c] = (sum >> 3) as u8;
        }
        x += 1;
    }

    // Right edge (x = target_width - 1): weights [1, 3, 3] / 7.
    let s = (2 * target_width - 3) * 4;
    let d = (target_width - 1) * 4;
    for c in 0..4 {
        let sum = u16::from(vrow[s + c])
            + 3 * (u16::from(vrow[s + 4 + c]) + u16::from(vrow[s + 8 + c]))
            + 3;
        dst[d + c] = (sum / 7) as u8;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn downscale_2x_vertical_row_avx512bw(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    out: &mut [u8],
) {
    use std::arch::x86_64::{
        _mm256_loadu_si256, _mm256_storeu_si256, _mm512_add_epi16, _mm512_cvtepi16_epi8,
        _mm512_cvtepu8_epi16, _mm512_set1_epi16, _mm512_slli_epi16, _mm512_srli_epi16,
    };

    let len = out.len();
    let mut offset = 0usize;
    let four = _mm512_set1_epi16(4);

    while offset + 32 <= len {
        unsafe {
            let a = _mm512_cvtepu8_epi16(_mm256_loadu_si256(r0.as_ptr().add(offset).cast()));
            let b = _mm512_cvtepu8_epi16(_mm256_loadu_si256(r1.as_ptr().add(offset).cast()));
            let c = _mm512_cvtepu8_epi16(_mm256_loadu_si256(r2.as_ptr().add(offset).cast()));
            let d = _mm512_cvtepu8_epi16(_mm256_loadu_si256(r3.as_ptr().add(offset).cast()));
            let bc = _mm512_add_epi16(b, c);
            let bc3 = _mm512_add_epi16(bc, _mm512_slli_epi16(bc, 1));
            let sum = _mm512_add_epi16(_mm512_add_epi16(a, d), _mm512_add_epi16(bc3, four));
            let res = _mm512_srli_epi16(sum, 3);
            let packed = _mm512_cvtepi16_epi8(res);
            _mm256_storeu_si256(out.as_mut_ptr().add(offset).cast(), packed);
        }
        offset += 32;
    }

    if offset < len {
        unsafe {
            downscale_2x_vertical_row_avx2(
                &r0[offset..len],
                &r1[offset..len],
                &r2[offset..len],
                &r3[offset..len],
                &mut out[offset..len],
            );
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
unsafe fn downscale_2x_horizontal_row_avx512bw(vrow: &[u8], dst: &mut [u8], target_width: usize) {
    use std::arch::x86_64::{
        _mm256_storeu_si256, _mm512_add_epi16, _mm512_castsi512_si256, _mm512_cvtepi16_epi8,
        _mm512_cvtepu8_epi16, _mm512_loadu_si512, _mm512_permutexvar_epi32, _mm512_set1_epi16,
        _mm512_setr_epi32, _mm512_slli_epi16, _mm512_srli_epi16,
    };

    // Left edge (x = 0): weights [3, 3, 1] / 7.
    for c in 0..4 {
        let sum = 3 * (u16::from(vrow[c]) + u16::from(vrow[4 + c])) + u16::from(vrow[8 + c]) + 3;
        dst[c] = (sum / 7) as u8;
    }

    let four = _mm512_set1_epi16(4);
    let idx_even = _mm512_setr_epi32(0, 2, 4, 6, 8, 10, 12, 14, 0, 0, 0, 0, 0, 0, 0, 0);
    let idx_odd = _mm512_setr_epi32(1, 3, 5, 7, 9, 11, 13, 15, 0, 0, 0, 0, 0, 0, 0, 0);
    let mut x = 1usize;
    // Each SIMD step outputs 8 pixels [x..x+8) and reads bytes up to (2x + 17) * 4.
    while x + 9 <= target_width {
        unsafe {
            let base = (2 * x - 1) * 4;
            let v0 = _mm512_loadu_si512(vrow.as_ptr().add(base).cast());
            let v1 = _mm512_loadu_si512(vrow.as_ptr().add(base + 8).cast());

            let a8 = _mm512_castsi512_si256(_mm512_permutexvar_epi32(idx_even, v0));
            let b8 = _mm512_castsi512_si256(_mm512_permutexvar_epi32(idx_odd, v0));
            let c8 = _mm512_castsi512_si256(_mm512_permutexvar_epi32(idx_even, v1));
            let d8 = _mm512_castsi512_si256(_mm512_permutexvar_epi32(idx_odd, v1));

            let a = _mm512_cvtepu8_epi16(a8);
            let b = _mm512_cvtepu8_epi16(b8);
            let c = _mm512_cvtepu8_epi16(c8);
            let d = _mm512_cvtepu8_epi16(d8);

            let bc = _mm512_add_epi16(b, c);
            let bc3 = _mm512_add_epi16(bc, _mm512_slli_epi16(bc, 1));
            let sum = _mm512_add_epi16(_mm512_add_epi16(a, d), _mm512_add_epi16(bc3, four));
            let res = _mm512_srli_epi16(sum, 3);
            let packed = _mm512_cvtepi16_epi8(res);
            _mm256_storeu_si256(dst.as_mut_ptr().add(x * 4).cast(), packed);
        }
        x += 8;
    }

    while x + 1 < target_width {
        let s = (2 * x - 1) * 4;
        let d = x * 4;
        for c in 0..4 {
            let sum = u16::from(vrow[s + c])
                + 3 * (u16::from(vrow[s + 4 + c]) + u16::from(vrow[s + 8 + c]))
                + u16::from(vrow[s + 12 + c])
                + 4;
            dst[d + c] = (sum >> 3) as u8;
        }
        x += 1;
    }

    // Right edge (x = target_width - 1): weights [1, 3, 3] / 7.
    let s = (2 * target_width - 3) * 4;
    let d = (target_width - 1) * 4;
    for c in 0..4 {
        let sum = u16::from(vrow[s + c])
            + 3 * (u16::from(vrow[s + 4 + c]) + u16::from(vrow[s + 8 + c]))
            + 3;
        dst[d + c] = (sum / 7) as u8;
    }
}

#[derive(Clone, Copy)]
struct HalfBandGeometry {
    src_width: usize,
    src_height: usize,
    target_width: usize,
    target_height: usize,
    band_y0: usize,
    band_height: usize,
}

fn downscale_2x_band(
    source: &[u8],
    output: &mut [u8],
    geom: HalfBandGeometry,
    scratch: &mut Vec<u8>,
) {
    let HalfBandGeometry {
        src_width,
        src_height,
        target_width,
        target_height,
        band_y0,
        band_height,
    } = geom;
    let src_stride = src_width * 4;
    let dst_stride = target_width * 4;
    if scratch.len() != src_stride {
        scratch.resize(src_stride, 0);
    }

    #[cfg(target_arch = "x86_64")]
    let use_avx512bw = std::arch::is_x86_feature_detected!("avx512bw");
    #[cfg(target_arch = "x86_64")]
    let use_avx2 = !use_avx512bw && std::arch::is_x86_feature_detected!("avx2");

    for dy in 0..band_height {
        let y = band_y0 + dy;
        if y == 0 {
            downscale_2x_vertical_edge_row(
                &source[0..src_stride],
                &source[src_stride..2 * src_stride],
                &source[2 * src_stride..3 * src_stride],
                true,
                scratch,
            );
        } else if y + 1 == target_height {
            let base = (src_height - 3) * src_stride;
            downscale_2x_vertical_edge_row(
                &source[base..base + src_stride],
                &source[base + src_stride..base + 2 * src_stride],
                &source[base + 2 * src_stride..base + 3 * src_stride],
                false,
                scratch,
            );
        } else {
            let base = (2 * y - 1) * src_stride;
            let r0 = &source[base..base + src_stride];
            let r1 = &source[base + src_stride..base + 2 * src_stride];
            let r2 = &source[base + 2 * src_stride..base + 3 * src_stride];
            let r3 = &source[base + 3 * src_stride..base + 4 * src_stride];
            #[cfg(target_arch = "x86_64")]
            if use_avx512bw {
                unsafe { downscale_2x_vertical_row_avx512bw(r0, r1, r2, r3, scratch) };
            } else if use_avx2 {
                unsafe { downscale_2x_vertical_row_avx2(r0, r1, r2, r3, scratch) };
            } else {
                downscale_2x_vertical_row_scalar(r0, r1, r2, r3, scratch);
            }
            #[cfg(not(target_arch = "x86_64"))]
            downscale_2x_vertical_row_scalar(r0, r1, r2, r3, scratch);
        }

        let dst_row = &mut output[dy * dst_stride..(dy + 1) * dst_stride];
        #[cfg(target_arch = "x86_64")]
        if use_avx512bw {
            unsafe { downscale_2x_horizontal_row_avx512bw(scratch, dst_row, target_width) };
        } else if use_avx2 {
            unsafe { downscale_2x_horizontal_row_avx2(scratch, dst_row, target_width) };
        } else {
            downscale_2x_horizontal_row_scalar(scratch, dst_row, target_width);
        }
        #[cfg(not(target_arch = "x86_64"))]
        downscale_2x_horizontal_row_scalar(scratch, dst_row, target_width);
    }
}

impl BandJob<'_> {
    fn resize(self, resizer: &mut Resizer, half_scratch: &mut Vec<u8>) -> Result<()> {
        #[cfg(test)]
        assert!(!self.panic, "injected resize worker panic");
        if is_exact_half_downscale(
            self.width,
            self.height,
            self.target_width,
            self.target_height,
        ) {
            downscale_2x_band(
                self.source,
                self.output,
                HalfBandGeometry {
                    src_width: self.width as usize,
                    src_height: self.height as usize,
                    target_width: self.target_width as usize,
                    target_height: self.target_height as usize,
                    band_y0: self.band_y0 as usize,
                    band_height: self.band_height as usize,
                },
                half_scratch,
            );
            return Ok(());
        }
        let source = ImageRef::new(self.width, self.height, self.source, PixelType::U8x4)?;
        let mut output = Image::from_slice_u8(
            self.target_width,
            self.band_height,
            self.output,
            PixelType::U8x4,
        )?;
        resizer.resize(
            &source,
            &mut output,
            &ResizeOptions::new()
                .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
                .use_alpha(false)
                .crop(0.0, self.crop_top, f64::from(self.width), self.crop_height),
        )?;
        Ok(())
    }
}

// Only the worker reads these pointers. PendingBand keeps the source and output
// borrowed until completion, including when the calling thread unwinds.
struct RawBandJob {
    source: *const u8,
    source_len: usize,
    output: *mut u8,
    output_len: usize,
    width: u32,
    height: u32,
    target_width: u32,
    target_height: u32,
    band_y0: u32,
    band_height: u32,
    crop_top: f64,
    crop_height: f64,
    #[cfg(test)]
    panic: bool,
}

// SAFETY: submit's caller retains the borrows until PendingBand waits for the
// worker. Source access is shared; output bands are split with split_at_mut.
unsafe impl Send for RawBandJob {}

impl RawBandJob {
    unsafe fn resize(self, resizer: &mut Resizer, half_scratch: &mut Vec<u8>) -> Result<()> {
        // SAFETY: submit's caller keeps these slices alive and prevents other
        // access to this output band until the completion message is received.
        let source = unsafe { std::slice::from_raw_parts(self.source, self.source_len) };
        let output = unsafe { std::slice::from_raw_parts_mut(self.output, self.output_len) };
        BandJob {
            source,
            output,
            width: self.width,
            height: self.height,
            target_width: self.target_width,
            target_height: self.target_height,
            band_y0: self.band_y0,
            band_height: self.band_height,
            crop_top: self.crop_top,
            crop_height: self.crop_height,
            #[cfg(test)]
            panic: self.panic,
        }
        .resize(resizer, half_scratch)
    }
}

struct ResizeWorker {
    jobs: SyncSender<Option<RawBandJob>>,
    completed: Receiver<Result<()>>,
    thread: Option<JoinHandle<()>>,
}

impl ResizeWorker {
    fn new() -> Result<Self> {
        let (jobs, incoming) = sync_channel::<Option<RawBandJob>>(1);
        let (finished, completed) = sync_channel(1);
        let thread = thread::Builder::new()
            .name("resize-band".into())
            .spawn(move || {
                let mut resizer = Resizer::new();
                let mut half_scratch = Vec::new();
                while let Ok(Some(job)) = incoming.recv() {
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        // SAFETY: PendingBand waits before the buffers can be
                        // released. The worker completes all access before send.
                        unsafe { job.resize(&mut resizer, &mut half_scratch) }
                    }))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("resize worker panicked")));
                    if finished.send(result).is_err() {
                        break;
                    }
                }
            })
            .context("start resize worker")?;
        Ok(Self {
            jobs,
            completed,
            thread: Some(thread),
        })
    }

    /// The returned guard must be joined or dropped, never forgotten. Its
    /// borrows must remain valid until then, even if the caller panics.
    unsafe fn submit<'a>(&'a mut self, job: BandJob<'a>) -> Result<PendingBand<'a>> {
        self.jobs
            .send(Some(RawBandJob {
                source: job.source.as_ptr(),
                source_len: job.source.len(),
                output: job.output.as_mut_ptr(),
                output_len: job.output.len(),
                width: job.width,
                height: job.height,
                target_width: job.target_width,
                target_height: job.target_height,
                band_y0: job.band_y0,
                band_height: job.band_height,
                crop_top: job.crop_top,
                crop_height: job.crop_height,
                #[cfg(test)]
                panic: job.panic,
            }))
            .map_err(|_| anyhow::anyhow!("resize worker stopped"))?;
        Ok(PendingBand {
            worker: self,
            pending: true,
            borrow: PhantomData,
        })
    }
}

impl Drop for ResizeWorker {
    fn drop(&mut self) {
        let _ = self.jobs.send(None);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct PendingBand<'a> {
    worker: &'a mut ResizeWorker,
    pending: bool,
    borrow: PhantomData<BandJob<'a>>,
}

impl PendingBand<'_> {
    fn join(mut self) -> Result<()> {
        let result = self.worker.completed.recv();
        self.pending = false;
        result.context("resize worker stopped")?
    }
}

impl Drop for PendingBand<'_> {
    fn drop(&mut self) {
        if self.pending {
            let _ = self.worker.completed.recv();
        }
    }
}

impl RgbaResizer {
    pub(super) fn resize_shared(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        target_width: u32,
        target_height: u32,
    ) -> Result<Arc<Vec<u8>>> {
        self.resize_into(pixels, width, height, target_width, target_height)?;
        Ok(self.output.clone())
    }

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
        self.resize_into_with_threshold(
            pixels,
            width,
            height,
            target_width,
            target_height,
            PARALLEL_PIXEL_THRESHOLD,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn resize_into_with_threshold(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        target_width: u32,
        target_height: u32,
        parallel_threshold: usize,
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
        let source_pixels = (width as usize)
            .checked_mul(height as usize)
            .context("resize source dimensions overflow")?;
        let target_pixels = (target_width as usize)
            .checked_mul(target_height as usize)
            .context("resize target dimensions overflow")?;
        let output_len = target_pixels
            .checked_mul(4)
            .context("resize target dimensions overflow")?;
        // A timed-out encoder can still be reading the last output. Start
        // fresh in that case, without copying pixels we will overwrite.
        if Arc::get_mut(&mut self.output).is_none() {
            self.output = Arc::default();
        }
        let dst = Arc::get_mut(&mut self.output).unwrap();
        if dst.len() != output_len {
            dst.resize(output_len, 0);
        }
        let source = ImageRef::new(width, height, pixels, PixelType::U8x4)?;
        let parallel_eligible = target_height >= 64
            && (target_pixels >= parallel_threshold
                || (parallel_threshold == PARALLEL_PIXEL_THRESHOLD
                    && source_pixels >= PARALLEL_SOURCE_PIXEL_THRESHOLD));
        let threads = if parallel_eligible {
            let limit = *self.thread_limit.get_or_insert_with(|| {
                thread::available_parallelism().map_or(1, |n| n.get().min(MAX_RESIZE_THREADS))
            });
            let budget = if parallel_threshold == 0
                || (is_exact_half_downscale(width, height, target_width, target_height)
                    && source_pixels >= HIGH_RES_HALF_SOURCE_PIXEL_THRESHOLD)
            {
                MAX_RESIZE_THREADS
            } else {
                BASE_RESIZE_THREADS
            };
            limit.min(budget)
        } else {
            1
        };
        if threads <= 1 {
            if is_exact_half_downscale(width, height, target_width, target_height) {
                downscale_2x_band(
                    pixels,
                    dst,
                    HalfBandGeometry {
                        src_width: width as usize,
                        src_height: height as usize,
                        target_width: target_width as usize,
                        target_height: target_height as usize,
                        band_y0: 0,
                        band_height: target_height as usize,
                    },
                    &mut self.half_scratch,
                );
                return Ok(dst);
            }
            let mut output =
                Image::from_slice_u8(target_width, target_height, dst, PixelType::U8x4)?;
            self.resizer.resize(
                &source,
                &mut output,
                &ResizeOptions::new()
                    .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
                    .use_alpha(false),
            )?;
            return Ok(dst);
        }

        while self.workers.len() < threads - 1 {
            self.workers.push(ResizeWorker::new()?);
        }
        let rows_per_band = (target_height as usize).div_ceil(threads);
        let row_bytes = target_width as usize * 4;
        let src_height = f64::from(height);
        // Shared boundaries prevent independently rounded starts and heights
        // from extending a crop beyond the image. Endpoints are exact.
        let boundaries: [f64; MAX_RESIZE_THREADS + 1] = std::array::from_fn(|i| {
            let row = (i * rows_per_band).min(target_height as usize);
            if row == target_height as usize {
                src_height
            } else {
                row as f64 * src_height / f64::from(target_height)
            }
        });
        let mut rest = dst.as_mut_slice();
        let mut first = None;
        let mut pending: [Option<PendingBand<'_>>; MAX_RESIZE_THREADS - 1] =
            std::array::from_fn(|_| None);
        let mut workers = self.workers.iter_mut();
        for band in 0..threads {
            let y0 = band * rows_per_band;
            let y1 = (y0 + rows_per_band).min(target_height as usize);
            let (output, remaining) = rest.split_at_mut((y1 - y0) * row_bytes);
            rest = remaining;
            let crop_top = boundaries[band];
            let crop_height = (boundaries[band + 1] - crop_top).min(src_height - crop_top);
            let job = BandJob {
                source: pixels,
                output,
                width,
                height,
                target_width,
                target_height,
                band_y0: y0 as u32,
                band_height: (y1 - y0) as u32,
                crop_top,
                crop_height,
                #[cfg(test)]
                panic: false,
            };
            if band == 0 {
                first = Some(job);
            } else {
                // SAFETY: guards stay local and always join or drop before this
                // function returns or unwinds. Source is shared and each output
                // slice is disjoint. No buffer is resized while guards exist.
                pending[band - 1] = Some(unsafe { workers.next().unwrap().submit(job)? });
            }
        }
        // Do not return an error until every worker has finished. The guards
        // also wait if band zero panics or a later submission fails.
        let result = first
            .unwrap()
            .resize(&mut self.resizer, &mut self.half_scratch);
        for band in pending.into_iter().flatten() {
            band.join()?;
        }
        result?;
        Ok(dst)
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
    fn shared_resize_preserves_in_flight_pixels_then_reuses_the_output() {
        let mut resizer = RgbaResizer::default();
        let resize = |resizer: &mut RgbaResizer, value| {
            resizer
                .resize_shared(&vec![value; 80 * 60 * 4], 80, 60, 40, 30)
                .unwrap()
        };
        let held = resize(&mut resizer, 17);
        let next = resize(&mut resizer, 83);
        assert!(held.iter().all(|&pixel| pixel == 17));
        assert!(next.iter().all(|&pixel| pixel == 83));
        let address = next.as_ptr();
        drop(next);
        assert_eq!(resize(&mut resizer, 99).as_ptr(), address);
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

    /// Resizes noise at each size on 2 to 8 threads, and requires every byte to be
    /// within 1 of the single-threaded result.
    fn assert_parallel_bands_match(sizes: &[(u32, u32, u32, u32)]) {
        let source_len = |sw: u32, sh: u32| sw as usize * sh as usize * 4;
        // Every size reads a prefix of one noise stream. Unoptimized test builds
        // spend seconds per frame generating it, so do that only once.
        let mut noise = vec![0u8; sizes.iter().map(|s| source_len(s.0, s.1)).max().unwrap()];
        let mut state = 0x1234_5678_u32;
        for b in &mut noise {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *b = state as u8;
        }
        for (sw, sh, tw, th) in sizes.iter().copied() {
            let src = &noise[..source_len(sw, sh)];
            let mut single = Resizer::new();
            let s = ImageRef::new(sw, sh, src, PixelType::U8x4).unwrap();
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

            for threads in [2, 3, BASE_RESIZE_THREADS, MAX_RESIZE_THREADS] {
                let mut parallel = RgbaResizer {
                    thread_limit: Some(threads),
                    ..RgbaResizer::default()
                };
                // Force the parallel path even for small frames and on one CPU.
                let actual = parallel
                    .resize_into_with_threshold(src, sw, sh, tw, th, 0)
                    .unwrap();
                assert_eq!(actual.len(), expected.buffer().len());
                // Bands nearly always match exactly. Comparing whole chunks first
                // keeps the per-byte walk, slow without optimization, for the rest.
                let max_diff = actual
                    .chunks(256)
                    .zip(expected.buffer().chunks(256))
                    .filter(|(a, b)| a != b)
                    .flat_map(|(a, b)| a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)))
                    .max()
                    .unwrap_or(0);
                assert!(
                    max_diff <= 1,
                    "{sw}x{sh}->{tw}x{th}, {threads} threads: drifted by {max_diff}"
                );
                assert_eq!(parallel.workers.len(), threads - 1);
            }
        }
    }

    fn near_native_sizes(range: std::ops::Range<u32>) -> Vec<(u32, u32, u32, u32)> {
        range
            .map(|i| (1913 + 2 * i, 1073 + 2 * i, 1877 + 2 * i, 1049 + i))
            .collect()
    }

    // These sizes are split over several tests so they fill idle test threads.
    // As one test they ran alone for up to a minute after the suite was done.
    #[test]
    fn parallel_bands_match_single_threaded_resizer() {
        assert_parallel_bands_match(&[
            (2560u32, 1440u32, 1920u32, 1080u32),
            (1920, 1080, 1280, 720),
            (1920, 1080, 1890, 1064),
            (1919, 1079, 1889, 1063),
            (1921, 1081, 1277, 719),
            (2573, 1447, 1913, 1073),
            (1081, 1921, 721, 1279),
            (853, 479, 641, 359),
            (127, 97, 83, 67),
            (83, 67, 127, 97),
            (541, 3, 193, 67),
            (17, 199, 103, 131),
            (1, 1, 7, 67),
        ]);
    }

    #[test]
    fn parallel_bands_match_single_threaded_resizer_near_native_0_to_3() {
        assert_parallel_bands_match(&near_native_sizes(0..4));
    }

    #[test]
    fn parallel_bands_match_single_threaded_resizer_near_native_4_to_7() {
        assert_parallel_bands_match(&near_native_sizes(4..8));
    }

    #[test]
    fn parallel_bands_match_single_threaded_resizer_near_native_8_to_11() {
        assert_parallel_bands_match(&near_native_sizes(8..12));
    }

    #[test]
    fn workers_and_buffers_survive_frame_changes_errors_and_panics() {
        let source = vec![73; 127 * 97 * 4];
        let mut resizer = RgbaResizer {
            thread_limit: Some(4),
            ..RgbaResizer::default()
        };
        let first = resizer
            .resize_into_with_threshold(&source, 127, 97, 83, 67, 0)
            .unwrap()
            .as_ptr();
        let worker_ids: Vec<_> = resizer
            .workers
            .iter()
            .map(|w| w.thread.as_ref().unwrap().thread().id())
            .collect();
        for value in [19, 201, 53] {
            let frame = vec![value; source.len()];
            let output = resizer
                .resize_into_with_threshold(&frame, 127, 97, 83, 67, 0)
                .unwrap();
            assert_eq!(output.as_ptr(), first);
            assert!(output.iter().all(|&b| b == value));
            assert_eq!(
                resizer
                    .workers
                    .iter()
                    .map(|w| w.thread.as_ref().unwrap().thread().id())
                    .collect::<Vec<_>>(),
                worker_ids
            );
        }

        let worker = &mut resizer.workers[0];
        let mut output = vec![0; 83 * 67 * 4];
        for (crop_height, panic) in [(200.0, false), (97.0, true)] {
            // SAFETY: the guard is joined before either local buffer is used.
            let pending = unsafe {
                worker.submit(BandJob {
                    source: &source,
                    output: &mut output,
                    width: 127,
                    height: 97,
                    target_width: 83,
                    target_height: 67,
                    band_y0: 0,
                    band_height: 67,
                    crop_top: 0.0,
                    crop_height,
                    panic,
                })
            }
            .unwrap();
            assert!(pending.join().is_err());
        }
        let caller_panic = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: the guard is dropped during unwinding, before buffers.
            let _pending = unsafe {
                worker.submit(BandJob {
                    source: &source,
                    output: &mut output,
                    width: 127,
                    height: 97,
                    target_width: 83,
                    target_height: 67,
                    band_y0: 0,
                    band_height: 67,
                    crop_top: 0.0,
                    crop_height: 97.0,
                    panic: false,
                })
            }
            .unwrap();
            panic!("injected caller panic");
        }));
        assert!(caller_panic.is_err());
        assert!(output.iter().all(|&b| b == 73));
        // A new frame must still use all three original workers after both
        // worker and caller panics. Dropping the resizer then joins each worker.
        resizer
            .resize_into_with_threshold(&source, 127, 97, 83, 67, 0)
            .unwrap();
        assert_eq!(
            resizer
                .workers
                .iter()
                .map(|w| w.thread.as_ref().unwrap().thread().id())
                .collect::<Vec<_>>(),
            worker_ids
        );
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

        fn measure(mut f: impl FnMut(usize), trials: usize, iters: usize) -> (f64, f64, f64) {
            for frame in 0..3 {
                f(frame);
            }
            let (mut p50s, mut p95s, mut p99s) = (Vec::new(), Vec::new(), Vec::new());
            for trial in 0..trials {
                let mut s = Vec::with_capacity(iters);
                for frame in 0..iters {
                    let t0 = std::time::Instant::now();
                    f(3 + trial * iters + frame);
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
            // Generate motion before timing so only resize work is measured.
            let frames: Vec<_> = (0..16)
                .map(|i| gaming_frame(sw as usize, sh as usize, i))
                .collect();
            let scalar = measure(
                |frame| {
                    std::hint::black_box(scalar_bilinear(
                        &frames[frame % frames.len()],
                        sw as usize,
                        sh as usize,
                        tw as usize,
                        th as usize,
                    ));
                },
                3,
                40,
            );
            let mut alloc_resizer = Resizer::new();
            let simd_alloc = measure(
                |frame| {
                    let s = ImageRef::new(sw, sh, &frames[frame % frames.len()], PixelType::U8x4)
                        .unwrap();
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
                |frame| {
                    let out = reuse_resizer
                        .resize_into(&frames[frame % frames.len()], sw, sh, tw, th)
                        .unwrap();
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

    #[test]
    fn exact_half_downscale_matches_fast_image_resize_and_reference() {
        for (sw, sh) in [
            (16u32, 16u32),
            (22, 18),
            (80, 60),
            (1280, 720),
            (1920, 1080),
        ] {
            let tw = sw / 2;
            let th = sh / 2;
            let mut src = vec![0u8; sw as usize * sh as usize * 4];
            let mut state = 0x51a7_9e31_u32;
            for b in &mut src {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                *b = state as u8;
            }
            let mut single = Resizer::new();
            let s = ImageRef::new(sw, sh, &src, PixelType::U8x4).unwrap();
            let mut fir_out = Image::new(tw, th, PixelType::U8x4);
            single
                .resize(
                    &s,
                    &mut fir_out,
                    &ResizeOptions::new()
                        .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
                        .use_alpha(false),
                )
                .unwrap();

            for threads in [1usize, 4] {
                let mut resizer = RgbaResizer {
                    thread_limit: Some(threads),
                    ..RgbaResizer::default()
                };
                let actual = resizer
                    .resize_into_with_threshold(&src, sw, sh, tw, th, 0)
                    .unwrap();
                let max_diff_fir = actual
                    .iter()
                    .zip(fir_out.buffer())
                    .map(|(a, b)| a.abs_diff(*b))
                    .max()
                    .unwrap();
                assert!(
                    max_diff_fir <= 1,
                    "{sw}x{sh}->{tw}x{th} ({threads}t): drifted by {max_diff_fir} vs fast_image_resize"
                );
                if sw <= 80 {
                    let img = RgbaImage::from_raw(sw, sh, src.clone()).unwrap();
                    let expected = reference_triangle_resize(&img, tw, th);
                    let max_diff_ref = actual
                        .iter()
                        .zip(expected.as_raw())
                        .map(|(a, b)| a.abs_diff(*b))
                        .max()
                        .unwrap();
                    assert!(
                        max_diff_ref <= 1,
                        "{sw}x{sh}->{tw}x{th} ({threads}t): drifted by {max_diff_ref} vs reference"
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features media media::resize::tests::benchmark_half_downscale_realistic -- --ignored --nocapture"]
    fn benchmark_half_downscale_realistic() {
        fn gaming_frame(width: usize, height: usize, frame: usize) -> Vec<u8> {
            let mut pixels = vec![0u8; width * height * 4];
            let shift = (frame * 11) % width;
            for y in 0..height {
                let row = y * width * 4;
                for x in 0..width {
                    let off = row + x * 4;
                    let sx = (x + shift) % width;
                    pixels[off] = ((sx * 255) / width) as u8;
                    pixels[off + 1] = ((y * 255) / height) as u8;
                    pixels[off + 2] = ((sx ^ y).wrapping_add(frame * 17)) as u8;
                    pixels[off + 3] = 255;
                }
            }
            pixels
        }

        for (label, sw, sh, tw, th) in [
            ("4K->1080p", 3840u32, 2160u32, 1920u32, 1080u32),
            ("1440p->720p", 2560, 1440, 1280, 720),
            ("1080p->540p", 1920, 1080, 960, 540),
        ] {
            let frames: Vec<_> = (0..8)
                .map(|i| gaming_frame(sw as usize, sh as usize, i))
                .collect();

            // Baseline: fast_image_resize with 4-thread parallel bands (prior path).
            let mut fir = Resizer::new();
            let mut fir_out = Image::new(tw, th, PixelType::U8x4);
            for i in 0..3 {
                let s = ImageRef::new(sw, sh, &frames[i % frames.len()], PixelType::U8x4).unwrap();
                fir.resize(
                    &s,
                    &mut fir_out,
                    &ResizeOptions::new()
                        .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
                        .use_alpha(false),
                )
                .unwrap();
            }
            let iters = 60usize;
            let mut fir_1t = Vec::with_capacity(iters);
            for i in 0..iters {
                let t0 = std::time::Instant::now();
                let s = ImageRef::new(sw, sh, &frames[i % frames.len()], PixelType::U8x4).unwrap();
                fir.resize(
                    &s,
                    &mut fir_out,
                    &ResizeOptions::new()
                        .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
                        .use_alpha(false),
                )
                .unwrap();
                std::hint::black_box(fir_out.buffer());
                fir_1t.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            fir_1t.sort_by(|a, b| a.total_cmp(b));

            // New: RgbaResizer with exact 2:1 AVX2 fast path (same thread pool).
            let mut resizer = RgbaResizer::default();
            for i in 0..3 {
                std::hint::black_box(
                    resizer
                        .resize_into(&frames[i % frames.len()], sw, sh, tw, th)
                        .unwrap(),
                );
            }
            let mut new_ms = Vec::with_capacity(iters);
            for i in 0..iters {
                let t0 = std::time::Instant::now();
                let out = resizer
                    .resize_into(&frames[i % frames.len()], sw, sh, tw, th)
                    .unwrap();
                std::hint::black_box(out);
                new_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            new_ms.sort_by(|a, b| a.total_cmp(b));

            println!(
                "HALF_RESIZE {label:<12} | fir-1t P50={:.3}ms P95={:.3}ms | avx2-2x P50={:.3}ms P95={:.3}ms | speedup={:.2}x",
                fir_1t[iters / 2],
                fir_1t[iters * 95 / 100],
                new_ms[iters / 2],
                new_ms[iters * 95 / 100],
                fir_1t[iters / 2] / new_ms[iters / 2],
            );
        }
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features media media::resize::tests::benchmark_resize_thread_scaling -- --ignored --nocapture --test-threads=1"]
    fn benchmark_resize_thread_scaling() {
        let cases = [
            ("4K->1080p", 3840u32, 2160u32, 1920u32, 1080u32),
            ("4K->1440p", 3840, 2160, 2560, 1440),
            ("1440p->1080p", 2560, 1440, 1920, 1080),
            ("1440p->720p", 2560, 1440, 1280, 720),
            ("1080p->540p", 1920, 1080, 960, 540),
            ("1080p->360p", 1920, 1080, 640, 360),
            ("1080p->480p", 1920, 1080, 854, 480),
            ("4K->540p", 3840, 2160, 960, 540),
        ];
        let blocks = 6usize;
        let iters_per_block = 10usize;

        for (label, sw, sh, tw, th) in cases {
            let mut scene = crate::bench_content::GamingScene::new(sw as usize, sh as usize, 1);
            let frames: Vec<_> = (0..8).map(|_| scene.next_frame().to_vec()).collect();

            // Old: capped at 4 threads and only parallel when target_pixels >= 1280*720.
            let mut old_resizer = RgbaResizer {
                thread_limit: Some(
                    if (tw as usize) * (th as usize) >= PARALLEL_PIXEL_THRESHOLD {
                        4
                    } else {
                        1
                    },
                ),
                ..Default::default()
            };
            // New: adaptive 4T/8T with source_pixels parallel threshold.
            let mut new_resizer = RgbaResizer::default();

            // Warmup & bit-exact check
            for src in &frames {
                let a = old_resizer.resize_into(src, sw, sh, tw, th).unwrap();
                let b = new_resizer.resize_into(src, sw, sh, tw, th).unwrap();
                assert!(a == b, "mismatch on {label}");
            }

            let mut old_ms = Vec::with_capacity(blocks * iters_per_block);
            let mut new_ms = Vec::with_capacity(blocks * iters_per_block);
            for b in 0..blocks {
                let run = |r: &mut RgbaResizer, out: &mut Vec<f64>| {
                    for i in 0..iters_per_block {
                        let src = &frames[(b * iters_per_block + i) % frames.len()];
                        let t0 = std::time::Instant::now();
                        let slice = r.resize_into(src, sw, sh, tw, th).unwrap();
                        std::hint::black_box(slice);
                        out.push(t0.elapsed().as_secs_f64() * 1000.0);
                    }
                };
                if b % 2 == 0 {
                    run(&mut old_resizer, &mut old_ms);
                    run(&mut new_resizer, &mut new_ms);
                } else {
                    run(&mut new_resizer, &mut new_ms);
                    run(&mut old_resizer, &mut old_ms);
                }
            }
            old_ms.sort_by(|a, b| a.total_cmp(b));
            new_ms.sort_by(|a, b| a.total_cmp(b));
            let n = old_ms.len();
            let o50 = old_ms[n / 2];
            let o95 = old_ms[(n * 95) / 100];
            let n50 = new_ms[n / 2];
            let n95 = new_ms[(n * 95) / 100];
            println!(
                "RESIZE_THREADS {label:<12} | old P50={o50:6.3}ms P95={o95:6.3}ms | new P50={n50:6.3}ms P95={n95:6.3}ms | speedup={:.2}x (P95 {:.2}x)",
                o50 / n50,
                o95 / n95,
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn downscale_2x_avx512bw_matches_scalar_bit_exact() {
        if !std::arch::is_x86_feature_detected!("avx512bw") {
            return;
        }
        for target_width in [
            4usize, 7, 8, 9, 10, 15, 16, 17, 31, 32, 33, 640, 960, 1280, 1920,
        ] {
            let src_width = target_width * 2;
            let stride = src_width * 4;
            let make_row = |seed: usize| -> Vec<u8> {
                (0..stride)
                    .map(|i| ((i.wrapping_mul(37) ^ seed.wrapping_mul(91) ^ (i >> 3)) & 0xff) as u8)
                    .collect()
            };
            let r0 = make_row(1);
            let r1 = make_row(2);
            let r2 = make_row(3);
            let r3 = make_row(4);
            let mut v_scalar = vec![0u8; stride];
            let mut v_512 = vec![0u8; stride];
            downscale_2x_vertical_row_scalar(&r0, &r1, &r2, &r3, &mut v_scalar);
            unsafe { downscale_2x_vertical_row_avx512bw(&r0, &r1, &r2, &r3, &mut v_512) };
            assert_eq!(
                v_512, v_scalar,
                "vertical mismatch at target_width={target_width}"
            );

            let mut h_scalar = vec![0u8; target_width * 4];
            let mut h_512 = vec![0u8; target_width * 4];
            downscale_2x_horizontal_row_scalar(&v_scalar, &mut h_scalar, target_width);
            unsafe { downscale_2x_horizontal_row_avx512bw(&v_scalar, &mut h_512, target_width) };
            assert_eq!(
                h_512, h_scalar,
                "horizontal mismatch at target_width={target_width}"
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    #[ignore = "timing benchmark: cargo test --release -p nanoctl-agent benchmark_downscale_2x_avx512bw -- --ignored --nocapture --test-threads=1"]
    fn benchmark_downscale_2x_avx512bw() {
        if !std::arch::is_x86_feature_detected!("avx512bw")
            || !std::arch::is_x86_feature_detected!("avx2")
        {
            return;
        }
        let cases = [
            ("1080p->540p", 1920usize, 1080usize),
            ("1440p->720p", 2560usize, 1440usize),
            ("4K->1080p", 3840usize, 2160usize),
        ];
        let blocks = 6usize;
        let iters_per_block = 10usize;
        for (label, sw, sh) in cases {
            let tw = sw / 2;
            let th = sh / 2;
            let src_stride = sw * 4;
            let dst_stride = tw * 4;
            let src: Vec<u8> = (0..sw * sh * 4)
                .map(|i| ((i.wrapping_mul(29) ^ (i >> 5)) & 0xff) as u8)
                .collect();
            let mut out_avx2 = vec![0u8; tw * th * 4];
            let mut out_avx512 = vec![0u8; tw * th * 4];
            let mut scratch = vec![0u8; src_stride];
            let mut avx2_ms = Vec::with_capacity(blocks * iters_per_block);
            let mut avx512_ms = Vec::with_capacity(blocks * iters_per_block);

            let mut run = |out: &mut [u8], use_512: bool, times: &mut Vec<f64>| {
                for _ in 0..iters_per_block {
                    let t0 = std::time::Instant::now();
                    for y in 1..th - 1 {
                        let base = (2 * y - 1) * src_stride;
                        let r0 = &src[base..base + src_stride];
                        let r1 = &src[base + src_stride..base + 2 * src_stride];
                        let r2 = &src[base + 2 * src_stride..base + 3 * src_stride];
                        let r3 = &src[base + 3 * src_stride..base + 4 * src_stride];
                        let dst_row = &mut out[y * dst_stride..(y + 1) * dst_stride];
                        unsafe {
                            if use_512 {
                                downscale_2x_vertical_row_avx512bw(r0, r1, r2, r3, &mut scratch);
                                downscale_2x_horizontal_row_avx512bw(&scratch, dst_row, tw);
                            } else {
                                downscale_2x_vertical_row_avx2(r0, r1, r2, r3, &mut scratch);
                                downscale_2x_horizontal_row_avx2(&scratch, dst_row, tw);
                            }
                        }
                    }
                    std::hint::black_box(&*out);
                    times.push(t0.elapsed().as_secs_f64() * 1000.0);
                }
            };

            for b in 0..blocks {
                if b % 2 == 0 {
                    run(&mut out_avx2, false, &mut avx2_ms);
                    run(&mut out_avx512, true, &mut avx512_ms);
                } else {
                    run(&mut out_avx512, true, &mut avx512_ms);
                    run(&mut out_avx2, false, &mut avx2_ms);
                }
            }
            assert_eq!(out_avx2, out_avx512);
            avx2_ms.sort_by(|a, b| a.total_cmp(b));
            avx512_ms.sort_by(|a, b| a.total_cmp(b));
            let n = avx2_ms.len();
            let o50 = avx2_ms[n / 2];
            let o95 = avx2_ms[n * 95 / 100];
            let n50 = avx512_ms[n / 2];
            let n95 = avx512_ms[n * 95 / 100];
            println!(
                "RESIZE_AVX512 {label:<12} | avx2 P50={o50:.3}ms P95={o95:.3}ms | avx512bw P50={n50:.3}ms P95={n95:.3}ms | speedup={:.2}x (P95 {:.2}x)",
                o50 / n50.max(0.001),
                o95 / n95.max(0.001),
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn downscale_2x_avx2_32b_matches_scalar_bit_exact() {
        if !std::arch::is_x86_feature_detected!("avx2") {
            return;
        }
        for &tw in &[
            4_usize, 7, 8, 9, 10, 15, 16, 17, 31, 32, 33, 640, 960, 1280, 1920,
        ] {
            let sw = tw * 2;
            let row_bytes = sw * 4;
            let mk = |seed: usize| -> Vec<u8> {
                (0..row_bytes)
                    .map(|i| ((i.wrapping_mul(37 + seed) ^ (i >> 2)) & 0xff) as u8)
                    .collect()
            };
            let (r0, r1, r2, r3) = (mk(1), mk(2), mk(3), mk(4));
            let mut v_scalar = vec![0u8; row_bytes];
            let mut v_avx2 = vec![0u8; row_bytes];
            super::downscale_2x_vertical_row_scalar(&r0, &r1, &r2, &r3, &mut v_scalar);
            unsafe { super::downscale_2x_vertical_row_avx2(&r0, &r1, &r2, &r3, &mut v_avx2) };
            assert_eq!(v_avx2, v_scalar, "vertical mismatch at tw={tw}");

            let mut h_scalar = vec![0u8; tw * 4];
            let mut h_avx2 = vec![0u8; tw * 4];
            super::downscale_2x_horizontal_row_scalar(&v_scalar, &mut h_scalar, tw);
            unsafe { super::downscale_2x_horizontal_row_avx2(&v_avx2, &mut h_avx2, tw) };
            assert_eq!(h_avx2, h_scalar, "horizontal mismatch at tw={tw}");
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media,udp benchmark_downscale_2x_avx2_32b -- --ignored --nocapture --test-threads=1"]
    fn benchmark_downscale_2x_avx2_32b() {
        if !std::arch::is_x86_feature_detected!("avx2") {
            return;
        }

        #[target_feature(enable = "avx2")]
        unsafe fn vertical_old_16b(r0: &[u8], r1: &[u8], r2: &[u8], r3: &[u8], out: &mut [u8]) {
            use std::arch::x86_64::{
                _mm_loadu_si128, _mm_packus_epi16, _mm_storeu_si128, _mm256_add_epi16,
                _mm256_castsi256_si128, _mm256_cvtepu8_epi16, _mm256_extracti128_si256,
                _mm256_set1_epi16, _mm256_slli_epi16, _mm256_srli_epi16,
            };
            let len = out.len();
            let mut offset = 0usize;
            let four = _mm256_set1_epi16(4);
            while offset + 16 <= len {
                unsafe {
                    let a = _mm256_cvtepu8_epi16(_mm_loadu_si128(r0.as_ptr().add(offset).cast()));
                    let b = _mm256_cvtepu8_epi16(_mm_loadu_si128(r1.as_ptr().add(offset).cast()));
                    let c = _mm256_cvtepu8_epi16(_mm_loadu_si128(r2.as_ptr().add(offset).cast()));
                    let d = _mm256_cvtepu8_epi16(_mm_loadu_si128(r3.as_ptr().add(offset).cast()));
                    let bc = _mm256_add_epi16(b, c);
                    let bc3 = _mm256_add_epi16(bc, _mm256_slli_epi16(bc, 1));
                    let sum = _mm256_add_epi16(_mm256_add_epi16(a, d), _mm256_add_epi16(bc3, four));
                    let res = _mm256_srli_epi16(sum, 3);
                    let packed = _mm_packus_epi16(
                        _mm256_castsi256_si128(res),
                        _mm256_extracti128_si256(res, 1),
                    );
                    _mm_storeu_si128(out.as_mut_ptr().add(offset).cast(), packed);
                }
                offset += 16;
            }
            if offset < len {
                super::downscale_2x_vertical_row_scalar(
                    &r0[offset..len],
                    &r1[offset..len],
                    &r2[offset..len],
                    &r3[offset..len],
                    &mut out[offset..len],
                );
            }
        }

        #[target_feature(enable = "avx2")]
        unsafe fn horizontal_old_16b(vrow: &[u8], dst: &mut [u8], target_width: usize) {
            use std::arch::x86_64::{
                _mm_alignr_epi8, _mm_castps_si128, _mm_castsi128_ps, _mm_loadu_si128,
                _mm_packus_epi16, _mm_shuffle_ps, _mm_srli_si128, _mm_storeu_si128,
                _mm256_add_epi16, _mm256_castsi256_si128, _mm256_cvtepu8_epi16,
                _mm256_extracti128_si256, _mm256_set1_epi16, _mm256_slli_epi16, _mm256_srli_epi16,
            };
            for c in 0..4 {
                let sum =
                    3 * (u16::from(vrow[c]) + u16::from(vrow[4 + c])) + u16::from(vrow[8 + c]) + 3;
                dst[c] = (sum / 7) as u8;
            }
            let four = _mm256_set1_epi16(4);
            let mut x = 1usize;
            while x + 5 < target_width {
                unsafe {
                    let base = (2 * x - 1) * 4;
                    let v0 = _mm_loadu_si128(vrow.as_ptr().add(base).cast());
                    let v1 = _mm_loadu_si128(vrow.as_ptr().add(base + 16).cast());
                    let v2 = _mm_loadu_si128(vrow.as_ptr().add(base + 32).cast());
                    let a8 = _mm_castps_si128(_mm_shuffle_ps(
                        _mm_castsi128_ps(v0),
                        _mm_castsi128_ps(v1),
                        0x88,
                    ));
                    let b8 = _mm_castps_si128(_mm_shuffle_ps(
                        _mm_castsi128_ps(v0),
                        _mm_castsi128_ps(v1),
                        0xDD,
                    ));
                    let c8 = _mm_alignr_epi8::<4>(v2, a8);
                    let d8 = _mm_alignr_epi8::<4>(_mm_srli_si128::<4>(v2), b8);
                    let a = _mm256_cvtepu8_epi16(a8);
                    let b = _mm256_cvtepu8_epi16(b8);
                    let c = _mm256_cvtepu8_epi16(c8);
                    let d = _mm256_cvtepu8_epi16(d8);
                    let bc = _mm256_add_epi16(b, c);
                    let bc3 = _mm256_add_epi16(bc, _mm256_slli_epi16(bc, 1));
                    let sum = _mm256_add_epi16(_mm256_add_epi16(a, d), _mm256_add_epi16(bc3, four));
                    let res = _mm256_srli_epi16(sum, 3);
                    let packed = _mm_packus_epi16(
                        _mm256_castsi256_si128(res),
                        _mm256_extracti128_si256(res, 1),
                    );
                    _mm_storeu_si128(dst.as_mut_ptr().add(x * 4).cast(), packed);
                }
                x += 4;
            }
            while x + 1 < target_width {
                let s = (2 * x - 1) * 4;
                let d = x * 4;
                for c in 0..4 {
                    let sum = u16::from(vrow[s + c])
                        + 3 * (u16::from(vrow[s + 4 + c]) + u16::from(vrow[s + 8 + c]))
                        + u16::from(vrow[s + 12 + c])
                        + 4;
                    dst[d + c] = (sum >> 3) as u8;
                }
                x += 1;
            }
            let s = (2 * target_width - 3) * 4;
            let d = (target_width - 1) * 4;
            for c in 0..4 {
                let sum = u16::from(vrow[s + c])
                    + 3 * (u16::from(vrow[s + 4 + c]) + u16::from(vrow[s + 8 + c]))
                    + 3;
                dst[d + c] = (sum / 7) as u8;
            }
        }

        let cases = [
            (
                "1080p->540p",
                1920usize,
                1080usize,
                960usize,
                540usize,
                60usize,
            ),
            ("1440p->720p", 2560, 1440, 1280, 720, 40),
            ("4K->1080p", 3840, 2160, 1920, 1080, 24),
        ];
        for &(label, sw, sh, tw, th, iters) in &cases {
            let src_stride = sw * 4;
            let dst_stride = tw * 4;
            let src: Vec<u8> = (0..src_stride * sh)
                .map(|i| ((i.wrapping_mul(131) ^ (i >> 3)) & 0xff) as u8)
                .collect();
            let mut vrow = vec![0u8; src_stride];
            let mut out_old = vec![0u8; dst_stride * th];
            let mut out_new = vec![0u8; dst_stride * th];

            let run_pass = |use_new: bool, out: &mut [u8], vrow: &mut [u8]| {
                for y in 0..th {
                    if y == 0 {
                        super::downscale_2x_vertical_edge_row(
                            &src[..src_stride],
                            &src[src_stride..2 * src_stride],
                            &src[2 * src_stride..3 * src_stride],
                            true,
                            vrow,
                        );
                    } else if y + 1 == th {
                        let base = (sh - 3) * src_stride;
                        super::downscale_2x_vertical_edge_row(
                            &src[base..base + src_stride],
                            &src[base + src_stride..base + 2 * src_stride],
                            &src[base + 2 * src_stride..base + 3 * src_stride],
                            false,
                            vrow,
                        );
                    } else {
                        let base = (2 * y - 1) * src_stride;
                        let r0 = &src[base..base + src_stride];
                        let r1 = &src[base + src_stride..base + 2 * src_stride];
                        let r2 = &src[base + 2 * src_stride..base + 3 * src_stride];
                        let r3 = &src[base + 3 * src_stride..base + 4 * src_stride];
                        if use_new {
                            unsafe { super::downscale_2x_vertical_row_avx2(r0, r1, r2, r3, vrow) };
                        } else {
                            unsafe { vertical_old_16b(r0, r1, r2, r3, vrow) };
                        }
                    }
                    let dst = &mut out[y * dst_stride..(y + 1) * dst_stride];
                    if use_new {
                        unsafe { super::downscale_2x_horizontal_row_avx2(vrow, dst, tw) };
                    } else {
                        unsafe { horizontal_old_16b(vrow, dst, tw) };
                    }
                }
            };

            run_pass(false, &mut out_old, &mut vrow);
            run_pass(true, &mut out_new, &mut vrow);
            assert_eq!(out_old, out_new, "bit-exactness mismatch for {label}");

            let mut old_ms = Vec::with_capacity(iters);
            let mut new_ms = Vec::with_capacity(iters);
            for _ in 0..iters {
                let t0 = std::time::Instant::now();
                run_pass(false, &mut out_old, &mut vrow);
                std::hint::black_box(&out_old);
                old_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

                let t1 = std::time::Instant::now();
                run_pass(true, &mut out_new, &mut vrow);
                std::hint::black_box(&out_new);
                new_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
            }
            old_ms.sort_by(|a, b| a.total_cmp(b));
            new_ms.sort_by(|a, b| a.total_cmp(b));
            println!(
                "RESIZE_AVX2_32B {label:<12} | avx2-16b P50={:.3}ms P95={:.3}ms | avx2-32b P50={:.3}ms P95={:.3}ms | speedup={:.2}x (P95 {:.2}x)",
                old_ms[iters / 2],
                old_ms[iters * 95 / 100],
                new_ms[iters / 2],
                new_ms[iters * 95 / 100],
                old_ms[iters / 2] / new_ms[iters / 2],
                old_ms[iters * 95 / 100] / new_ms[iters * 95 / 100],
            );
        }
    }
}
