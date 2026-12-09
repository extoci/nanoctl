//! BT.601 limited-range RGBA/BGRA to NV12 conversion for encoders that take system-memory NV12.
//! Uses the `yuv` crate's runtime-dispatched SIMD, with persistent workers for large frames.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

use anyhow::{Context, Result, bail};

use crate::pixel_format::PixelFormat;

#[cfg(test)]
pub fn rgba_to_nv12(rgba: &[u8], width: u32, height: u32, output: &mut Vec<u8>) -> Result<()> {
    pixels_to_nv12(rgba, width, height, PixelFormat::Rgba, output)
}

#[cfg(any(target_os = "linux", test))]
pub fn pixels_to_nv12(
    rgba: &[u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    output: &mut Vec<u8>,
) -> Result<()> {
    let width = width as usize;
    let height = height as usize;
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        bail!("NV12 dimensions must be non-zero and even");
    }
    let pixels = width
        .checked_mul(height)
        .context("frame dimensions overflow")?;
    if rgba.len() != pixels.checked_mul(4).context("RGBA frame size overflow")? {
        bail!("RGBA frame length does not match its dimensions");
    }
    // Every byte is overwritten, so a reused buffer of the right size needs no clearing.
    output.resize(pixels + pixels / 2, 0);
    pixels_to_nv12_slice(rgba, width as u32, height as u32, format, output)
}

const PARALLEL_PIXEL_THRESHOLD: usize = 1_920 * 1_080;
const BASE_CONVERT_THREADS: usize = 4;
const HIGH_RES_PIXEL_THRESHOLD: usize = 2_560 * 1_440;
const MAX_CONVERT_THREADS: usize = 8;
static BAND_POOL: OnceLock<BandPool> = OnceLock::new();

struct BandJob {
    rgba: *const [u8],
    luma: *mut [u8],
    chroma: *mut [u8],
    width: usize,
    row_stride: usize,
    height: usize,
    format: PixelFormat,
    #[cfg(test)]
    panic: bool,
}

// SAFETY: BandPool::convert creates jobs from disjoint, even-row slices. Its
// BandFrame guard waits for every job before those slices can expire or be reused.
unsafe impl Send for BandJob {}

impl BandJob {
    // SAFETY: The caller must keep these buffers live and exclusively reserve
    // the output band until this method returns. Each job is consumed only once.
    unsafe fn convert(self) -> Result<()> {
        // SAFETY: These pointers retain the original slices' lengths. The output
        // bands are disjoint, and BandFrame keeps their buffers live until completion.
        let (rgba, luma, chroma) = unsafe { (&*self.rgba, &mut *self.luma, &mut *self.chroma) };
        convert_nv12_band_strided(
            rgba,
            luma,
            chroma,
            self.width,
            self.row_stride,
            self.height,
            self.format,
        )
    }
}

#[derive(Default)]
struct BandState {
    jobs: [Option<BandJob>; MAX_CONVERT_THREADS - 1],
    pending: usize,
    error: Option<anyhow::Error>,
}

#[derive(Default)]
struct BandWorkers {
    state: Mutex<BandState>,
    ready: Condvar,
    ready_high: Condvar,
    done: Condvar,
}

struct BandPool {
    caller: Mutex<()>,
    shared: Arc<BandWorkers>,
    workers: usize,
}

impl BandPool {
    fn new() -> Self {
        let threads = std::thread::available_parallelism()
            .map_or(1, |count| count.get().min(MAX_CONVERT_THREADS));
        Self::with_threads(threads)
    }

    fn with_threads(threads: usize) -> Self {
        let mut pool = Self {
            caller: Mutex::new(()),
            shared: Arc::default(),
            workers: 0,
        };
        for index in 0..threads.clamp(1, MAX_CONVERT_THREADS) - 1 {
            let shared = Arc::clone(&pool.shared);
            if std::thread::Builder::new()
                .name(format!("nv12-band-{index}"))
                .spawn(move || band_worker(&shared, index))
                .is_err()
            {
                // Keep any workers already started, or fall back to the caller.
                break;
            }
            pool.workers += 1;
        }
        pool
    }

    #[cfg(test)]
    fn convert(
        &self,
        rgba: &[u8],
        luma: &mut [u8],
        chroma: &mut [u8],
        width: usize,
        height: usize,
        format: PixelFormat,
    ) -> Result<()> {
        self.convert_strided(rgba, luma, chroma, width, width, height, format)
    }

    #[allow(clippy::too_many_arguments)]
    fn convert_strided(
        &self,
        rgba: &[u8],
        luma: &mut [u8],
        chroma: &mut [u8],
        width: usize,
        row_stride: usize,
        height: usize,
        format: PixelFormat,
    ) -> Result<()> {
        // Serialize frames so no call can overwrite another call's jobs/results.
        // Keep this guard alive through conversion and every error/unwind path.
        let mut frame = BandFrame {
            shared: &self.shared,
            _caller: self.caller.lock().unwrap_or_else(PoisonError::into_inner),
            complete: false,
        };
        let max_threads = if width * height >= HIGH_RES_PIXEL_THRESHOLD {
            MAX_CONVERT_THREADS
        } else {
            BASE_CONVERT_THREADS
        };
        let active_threads = (self.workers + 1).min(max_threads);
        let pairs_per_band = (height / 2).div_ceil(active_threads);
        let mut bands = rgba
            .chunks(pairs_per_band * 2 * width * 4)
            .zip(luma.chunks_mut(pairs_per_band * 2 * row_stride))
            .zip(chroma.chunks_mut(pairs_per_band * row_stride));
        let ((first_rgba, first_luma), first_chroma) = bands.next().expect("non-empty frame");
        let mut jobs = [const { None }; MAX_CONVERT_THREADS - 1];
        let mut pending = 0;
        for (index, ((rgba, luma), chroma)) in bands.enumerate() {
            jobs[index] = Some(BandJob {
                rgba: rgba as *const [u8],
                luma: luma as *mut [u8],
                chroma: chroma as *mut [u8],
                width,
                row_stride,
                height: luma.len() / row_stride,
                format,
                #[cfg(test)]
                panic: false,
            });
            pending += 1;
        }
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.jobs = jobs;
            state.pending = pending;
            state.error = None;
        }
        self.shared.ready.notify_all();
        if pending >= BASE_CONVERT_THREADS {
            self.shared.ready_high.notify_all();
        }
        let first_height = first_luma.len() / row_stride;
        let result = convert_nv12_band_strided(
            first_rgba,
            first_luma,
            first_chroma,
            width,
            row_stride,
            first_height,
            format,
        );
        // Wait even when band 0 failed. Drop also waits if band 0 panics.
        let worker_error = frame.wait();
        result?;
        match worker_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

struct BandFrame<'a> {
    shared: &'a BandWorkers,
    _caller: MutexGuard<'a, ()>,
    complete: bool,
}

impl BandFrame<'_> {
    fn wait(&mut self) -> Option<anyhow::Error> {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut state = self
            .shared
            .done
            .wait_while(state, |state| state.pending != 0)
            .unwrap_or_else(PoisonError::into_inner);
        self.complete = true;
        state.error.take()
    }
}

impl Drop for BandFrame<'_> {
    fn drop(&mut self) {
        if !self.complete {
            drop(self.wait());
        }
    }
}

fn band_worker(shared: &BandWorkers, index: usize) {
    let ready = if index < BASE_CONVERT_THREADS - 1 {
        &shared.ready
    } else {
        &shared.ready_high
    };
    loop {
        let job = {
            let state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            let mut state = ready
                .wait_while(state, |state| state.jobs[index].is_none())
                .unwrap_or_else(PoisonError::into_inner);
            state.jobs[index].take().expect("worker has a job")
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(test)]
            if job.panic {
                panic!("injected NV12 worker panic");
            }
            // SAFETY: The publishing caller holds BandFrame until all jobs finish.
            unsafe { job.convert() }
        }))
        .unwrap_or_else(|payload| {
            // A custom panic payload could panic again in Drop. Do not let it
            // kill a persistent worker and strand this or a later frame.
            std::mem::forget(payload);
            Err(anyhow::anyhow!("NV12 worker panicked"))
        });
        let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(error) = result {
            state.error = Some(error);
        }
        state.pending -= 1;
        if state.pending == 0 {
            shared.done.notify_one();
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw")]
#[allow(clippy::too_many_arguments)]
unsafe fn convert_nv12_strided_avx512bw(
    rgba: &[u8],
    rgba_stride: usize,
    luma: &mut [u8],
    luma_stride: usize,
    chroma: &mut [u8],
    chroma_stride: usize,
    width: usize,
    height: usize,
    format: PixelFormat,
) {
    use std::arch::x86_64::{
        _mm_storeu_si128, _mm512_add_epi32, _mm512_avg_epu8, _mm512_castps_si512,
        _mm512_castsi512_ps, _mm512_cvtepi32_epi8, _mm512_loadu_si512, _mm512_madd_epi16,
        _mm512_maddubs_epi16, _mm512_moveldup_ps, _mm512_set1_epi16, _mm512_set1_epi32,
        _mm512_set1_epi64, _mm512_srai_epi32, _mm512_srli_epi32, _mm512_srli_epi64,
    };

    let (y_bytes, u_bytes, v_bytes): ([i8; 4], [i8; 4], [i8; 4]) = match format {
        PixelFormat::Rgba => ([33, 65, 12, 0], [-38, -74, 112, 0], [112, -94, -18, 0]),
        PixelFormat::Bgra => ([12, 65, 33, 0], [112, -74, -38, 0], [-18, -94, 112, 0]),
    };
    let y_coef = _mm512_set1_epi32(i32::from_le_bytes(y_bytes.map(|b| b as u8)));
    let u_word = u32::from_le_bytes(u_bytes.map(|b| b as u8)) as u64;
    let v_word = u32::from_le_bytes(v_bytes.map(|b| b as u8)) as u64;
    let uv_coef = _mm512_set1_epi64((u_word | (v_word << 32)) as i64);
    let ones = _mm512_set1_epi16(1);
    let y_bias = _mm512_set1_epi32(16 * 128 + 64);
    let uv_bias = _mm512_set1_epi32(128 * 256 + 128);

    let (r_idx, g_idx, b_idx) = match format {
        PixelFormat::Rgba => (0usize, 1usize, 2usize),
        PixelFormat::Bgra => (2usize, 1usize, 0usize),
    };

    let mut y = 0usize;
    while y < height {
        let src0_row = &rgba[y * rgba_stride..y * rgba_stride + width * 4];
        let src1_row = &rgba[(y + 1) * rgba_stride..(y + 1) * rgba_stride + width * 4];
        let (y0_rest, y1_rest) = luma[y * luma_stride..].split_at_mut(luma_stride);
        let y0_row = &mut y0_rest[..width];
        let y1_row = &mut y1_rest[..width];
        let uv_row = &mut chroma[(y / 2) * chroma_stride..(y / 2) * chroma_stride + width];

        let mut x = 0usize;
        while x + 16 <= width {
            unsafe {
                let row0 = _mm512_loadu_si512(src0_row.as_ptr().add(x * 4).cast());
                let row1 = _mm512_loadu_si512(src1_row.as_ptr().add(x * 4).cast());

                let p0 = _mm512_maddubs_epi16(row0, y_coef);
                let luma0 =
                    _mm512_srli_epi32(_mm512_add_epi32(_mm512_madd_epi16(p0, ones), y_bias), 7);
                _mm_storeu_si128(
                    y0_row.as_mut_ptr().add(x).cast(),
                    _mm512_cvtepi32_epi8(luma0),
                );

                let p1 = _mm512_maddubs_epi16(row1, y_coef);
                let luma1 =
                    _mm512_srli_epi32(_mm512_add_epi32(_mm512_madd_epi16(p1, ones), y_bias), 7);
                _mm_storeu_si128(
                    y1_row.as_mut_ptr().add(x).cast(),
                    _mm512_cvtepi32_epi8(luma1),
                );

                let vavg = _mm512_avg_epu8(row0, row1);
                let avg2x2 = _mm512_avg_epu8(vavg, _mm512_srli_epi64(vavg, 32));
                let dup = _mm512_castps_si512(_mm512_moveldup_ps(_mm512_castsi512_ps(avg2x2)));
                let uv_partial = _mm512_maddubs_epi16(dup, uv_coef);
                let uv = _mm512_srai_epi32(
                    _mm512_add_epi32(_mm512_madd_epi16(uv_partial, ones), uv_bias),
                    8,
                );
                _mm_storeu_si128(uv_row.as_mut_ptr().add(x).cast(), _mm512_cvtepi32_epi8(uv));
            }
            x += 16;
        }

        while x < width {
            let p00 = &src0_row[x * 4..x * 4 + 4];
            let p01 = &src0_row[(x + 1) * 4..(x + 1) * 4 + 4];
            let p10 = &src1_row[x * 4..x * 4 + 4];
            let p11 = &src1_row[(x + 1) * 4..(x + 1) * 4 + 4];

            let luma_of = |p: &[u8]| -> u8 {
                let r = i32::from(p[r_idx]);
                let g = i32::from(p[g_idx]);
                let b = i32::from(p[b_idx]);
                ((33 * r + 65 * g + 12 * b + (16 * 128 + 64)) >> 7) as u8
            };
            y0_row[x] = luma_of(p00);
            y0_row[x + 1] = luma_of(p01);
            y1_row[x] = luma_of(p10);
            y1_row[x + 1] = luma_of(p11);

            let avg2 = |c: usize| -> i32 {
                let v0 = (u16::from(p00[c]) + u16::from(p10[c]) + 1) >> 1;
                let v1 = (u16::from(p01[c]) + u16::from(p11[c]) + 1) >> 1;
                i32::from((v0 + v1 + 1) >> 1)
            };
            let r = avg2(r_idx);
            let g = avg2(g_idx);
            let b = avg2(b_idx);
            uv_row[x] = ((-38 * r - 74 * g + 112 * b + (128 * 256 + 128)) >> 8) as u8;
            uv_row[x + 1] = ((112 * r - 94 * g - 18 * b + (128 * 256 + 128)) >> 8) as u8;
            x += 2;
        }
        y += 2;
    }
}

#[cfg(test)]
fn convert_nv12_band(
    rgba: &[u8],
    luma: &mut [u8],
    chroma: &mut [u8],
    width: usize,
    band_height: usize,
    format: PixelFormat,
) -> Result<()> {
    convert_nv12_band_strided(rgba, luma, chroma, width, width, band_height, format)
}

fn convert_nv12_band_strided(
    rgba: &[u8],
    luma: &mut [u8],
    chroma: &mut [u8],
    width: usize,
    row_stride: usize,
    band_height: usize,
    format: PixelFormat,
) -> Result<()> {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx512bw") {
        unsafe {
            convert_nv12_strided_avx512bw(
                rgba,
                width * 4,
                luma,
                row_stride,
                chroma,
                row_stride,
                width,
                band_height,
                format,
            );
        }
        return Ok(());
    }
    convert_nv12_band_yuv(rgba, luma, chroma, width, row_stride, band_height, format)
}

fn convert_nv12_band_yuv(
    rgba: &[u8],
    luma: &mut [u8],
    chroma: &mut [u8],
    width: usize,
    row_stride: usize,
    band_height: usize,
    format: PixelFormat,
) -> Result<()> {
    let mut planar = yuv::YuvBiPlanarImageMut {
        y_plane: yuv::BufferStoreMut::Borrowed(luma),
        y_stride: row_stride as u32,
        uv_plane: yuv::BufferStoreMut::Borrowed(chroma),
        uv_stride: row_stride as u32,
        width: width as u32,
        height: band_height as u32,
    };
    let stride = (width * 4) as u32;
    let result = match format {
        PixelFormat::Rgba => yuv::rgba_to_yuv_nv12(
            &mut planar,
            rgba,
            stride,
            yuv::YuvRange::Limited,
            yuv::YuvStandardMatrix::Bt601,
            yuv::YuvConversionMode::Balanced,
        ),
        PixelFormat::Bgra => yuv::bgra_to_yuv_nv12(
            &mut planar,
            rgba,
            stride,
            yuv::YuvRange::Limited,
            yuv::YuvStandardMatrix::Bt601,
            yuv::YuvConversionMode::Balanced,
        ),
    };
    result.map_err(|error| anyhow::anyhow!("pixel input to NV12 conversion failed: {error}"))?;
    Ok(())
}

pub fn pixels_to_nv12_slice(
    rgba: &[u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    output: &mut [u8],
) -> Result<()> {
    let w = width as usize;
    let h = height as usize;
    let pixels = w.checked_mul(h).context("frame dimensions overflow")?;
    let nv12_len = pixels
        .checked_add(pixels / 2)
        .context("NV12 size overflows")?;
    if output.len() != nv12_len {
        bail!("NV12 output length does not match its dimensions");
    }
    pixels_to_nv12_strided(rgba, width, height, format, output, w)
}

/// Converts packed RGBA/BGRA pixels directly into a strided NV12 surface
/// (`y_stride == uv_stride == row_stride`), avoiding an intermediate packed
/// scratch buffer and copy when writing into a mapped D3D11 staging texture.
pub fn pixels_to_nv12_strided(
    rgba: &[u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    output: &mut [u8],
    row_stride: usize,
) -> Result<()> {
    let width = width as usize;
    let height = height as usize;
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        bail!("NV12 dimensions must be non-zero and even");
    }
    if row_stride < width || row_stride > u32::MAX as usize {
        bail!("NV12 row stride is invalid for frame width");
    }
    let pixels = width
        .checked_mul(height)
        .context("frame dimensions overflow")?;
    if rgba.len() != pixels.checked_mul(4).context("RGBA frame size overflow")? {
        bail!("RGBA frame length does not match its dimensions");
    }
    let y_len = row_stride
        .checked_mul(height)
        .context("NV12 luma plane size overflows")?;
    let uv_len = row_stride
        .checked_mul(height / 2)
        .context("NV12 chroma plane size overflows")?;
    let required_len = y_len
        .checked_add(uv_len)
        .context("NV12 strided size overflows")?;
    if output.len() < required_len {
        bail!("NV12 strided output buffer is too small");
    }
    let (luma, chroma) = output[..required_len].split_at_mut(y_len);
    if pixels < PARALLEL_PIXEL_THRESHOLD || height < 64 {
        return convert_nv12_band_strided(rgba, luma, chroma, width, row_stride, height, format);
    }
    let pool = BAND_POOL.get_or_init(BandPool::new);
    if pool.workers == 0 {
        return convert_nv12_band_strided(rgba, luma, chroma, width, row_stride, height, format);
    }
    // Even-row boundaries keep every 2x2 chroma block in one band, preserving
    // byte-for-byte equality with single-threaded SIMD conversion.
    pool.convert_strided(rgba, luma, chroma, width, row_stride, height, format)
}

/// Converts one even-aligned rectangle inside a persistent full-frame NV12 image.
/// `output` must already contain the previous conversion of the same packed-pixel
/// dimensions; unchanged pixels outside the rectangle are preserved.
struct Nv12Rect {
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
}

fn pixels_to_nv12_rect_slice(
    rgba: &[u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    rect: Nv12Rect,
    output: &mut [u8],
) -> Result<()> {
    let Nv12Rect {
        left,
        top,
        right,
        bottom,
    } = rect;
    let width = width as usize;
    let height = height as usize;
    let pixels = width
        .checked_mul(height)
        .context("NV12 frame dimensions overflow")?;
    if rgba.len() != pixels.checked_mul(4).context("RGBA frame size overflow")? {
        bail!("RGBA frame length does not match its dimensions");
    }
    if output.len()
        != pixels
            .checked_add(pixels / 2)
            .context("NV12 size overflows")?
    {
        bail!("NV12 output length does not match its dimensions");
    }
    if !left.is_multiple_of(2)
        || !top.is_multiple_of(2)
        || !right.is_multiple_of(2)
        || !bottom.is_multiple_of(2)
        || right > width
        || bottom > height
        || left >= right
        || top >= bottom
    {
        bail!("invalid partial NV12 conversion rectangle");
    }
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx512bw") {
        let rect_width = right - left;
        let rect_height = bottom - top;
        let (luma, chroma) = output.split_at_mut(pixels);
        let rgba_start = (top * width + left) * 4;
        let luma_start = top * width + left;
        let chroma_start = (top / 2) * width + left;
        unsafe {
            convert_nv12_strided_avx512bw(
                &rgba[rgba_start..],
                width * 4,
                &mut luma[luma_start..],
                width,
                &mut chroma[chroma_start..],
                width,
                rect_width,
                rect_height,
                format,
            );
        }
        return Ok(());
    }
    // `yuv` walks stride-sized rows and therefore needs the padding after
    // the final row to exist in the slice, even though it converts only
    // `right - left` pixels. For a rectangle ending at the bottom edge
    // that padding is outside the frame unless the slice starts at the
    // left edge. Convert the preceding rows at their original width so
    // tall damage strips only widen for their final two rows.
    let top = if bottom == height && left != 0 && bottom - top > 2 {
        pixels_to_nv12_rect_slice(
            rgba,
            width as u32,
            height as u32,
            format,
            Nv12Rect {
                left,
                top,
                right,
                bottom: bottom - 2,
            },
            output,
        )?;
        bottom - 2
    } else {
        top
    };
    let left = if bottom == height { 0 } else { left };
    let rect_width = right - left;
    let rect_height = bottom - top;
    let (luma, chroma) = output.split_at_mut(pixels);
    let y_offset = top * width + left;
    let y_len = rect_height * width;
    let chroma_left = left / 2;
    let chroma_top = top / 2;
    let chroma_offset = chroma_top * width + chroma_left * 2;
    let chroma_len = (rect_height / 2) * width;
    let mut planar = yuv::YuvBiPlanarImageMut {
        y_plane: yuv::BufferStoreMut::Borrowed(&mut luma[y_offset..y_offset + y_len]),
        y_stride: width as u32,
        uv_plane: yuv::BufferStoreMut::Borrowed(
            &mut chroma[chroma_offset..chroma_offset + chroma_len],
        ),
        uv_stride: width as u32,
        width: rect_width as u32,
        height: rect_height as u32,
    };
    let stride = width * 4;
    let input_offset = (top * width + left) * 4;
    let input_len = rect_height * stride;
    let input = &rgba[input_offset..input_offset + input_len];
    let result = match format {
        PixelFormat::Rgba => yuv::rgba_to_yuv_nv12(
            &mut planar,
            input,
            stride as u32,
            yuv::YuvRange::Limited,
            yuv::YuvStandardMatrix::Bt601,
            yuv::YuvConversionMode::Balanced,
        ),
        PixelFormat::Bgra => yuv::bgra_to_yuv_nv12(
            &mut planar,
            input,
            stride as u32,
            yuv::YuvRange::Limited,
            yuv::YuvStandardMatrix::Bt601,
            yuv::YuvConversionMode::Balanced,
        ),
    };
    result.map_err(|error| {
        anyhow::anyhow!("partial pixel input to NV12 conversion failed: {error}")
    })?;
    Ok(())
}

/// Converts only macroblocks marked dirty (`0`) in a row-major 16x16 constant
/// map inside a persistent full-frame NV12 image. Fragmented or large damage
/// falls back to the exact full-frame path; an empty damage set is a no-op.
pub fn pixels_to_nv12_constant_mb_slice(
    rgba: &[u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    constant_mb: &[u8],
    output: &mut [u8],
) -> Result<()> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        bail!("NV12 dimensions must be non-zero and even");
    }
    let mb_width = (width as usize).div_ceil(16);
    let mb_height = (height as usize).div_ceil(16);
    if constant_mb.len() != mb_width * mb_height {
        bail!("constant macroblock map does not match NV12 dimensions");
    }
    let dirty = constant_mb.iter().filter(|value| **value == 0).count();
    if dirty == 0 {
        return Ok(());
    }
    if dirty * 10 >= constant_mb.len() * 3 {
        return pixels_to_nv12_slice(rgba, width, height, format, output);
    }
    let width_usize = width as usize;
    let height_usize = height as usize;
    let mut rects: Vec<(usize, usize, usize, usize)> = Vec::new();
    for mb_y in 0..mb_height {
        let mut x = 0;
        while x < mb_width {
            if constant_mb[mb_y * mb_width + x] != 0 {
                x += 1;
                continue;
            }
            let start = x;
            while x < mb_width && constant_mb[mb_y * mb_width + x] == 0 {
                x += 1;
            }
            if let Some(rect) = rects
                .iter_mut()
                .find(|rect| rect.0 == start && rect.1 == x && rect.3 == mb_y)
            {
                rect.3 = mb_y + 1;
            } else {
                rects.push((start, x, mb_y, mb_y + 1));
            }
        }
    }
    for (x0, x1, y0, y1) in rects {
        pixels_to_nv12_rect_slice(
            rgba,
            width,
            height,
            format,
            Nv12Rect {
                left: (x0 * 16).min(width_usize),
                top: (y0 * 16).min(height_usize),
                right: (x1 * 16).min(width_usize),
                bottom: (y1 * 16).min(height_usize),
            },
            output,
        )?;
    }
    Ok(())
}

/// The dirty-share threshold at which sparse persistent conversion plus a full
/// NV12 copy is expected to beat converting every pixel again.
pub fn sparse_constant_mb(constant_mb: &[u8]) -> bool {
    let dirty = constant_mb.iter().filter(|value| **value == 0).count();
    dirty * 10 < constant_mb.len() * 3
}

#[cfg(test)]
fn convert_band(
    rgba: &[u8],
    luma: &mut [u8],
    chroma: &mut [u8],
    width: usize,
    format: PixelFormat,
) {
    match format {
        PixelFormat::Rgba => convert_band_impl::<false>(rgba, luma, chroma, width),
        PixelFormat::Bgra => convert_band_impl::<true>(rgba, luma, chroma, width),
    }
}

#[cfg(test)]
fn convert_band_impl<const BGRA: bool>(
    rgba: &[u8],
    luma: &mut [u8],
    chroma: &mut [u8],
    width: usize,
) {
    let (r, g, b) = if BGRA { (2, 1, 0) } else { (0, 1, 2) };

    for ((rows, luma_rows), uv) in rgba
        .chunks_exact(width * 8)
        .zip(luma.chunks_exact_mut(width * 2))
        .zip(chroma.chunks_exact_mut(width))
    {
        let (top, bottom) = rows.split_at(width * 4);
        let (y_top, y_bottom) = luma_rows.split_at_mut(width);
        for ((((top, bottom), y_top), y_bottom), uv) in top
            .chunks_exact(8)
            .zip(bottom.chunks_exact(8))
            .zip(y_top.chunks_exact_mut(2))
            .zip(y_bottom.chunks_exact_mut(2))
            .zip(uv.chunks_exact_mut(2))
        {
            let pixels = [&top[..4], &top[4..], &bottom[..4], &bottom[4..]];
            y_top[0] = luma_of(pixels[0], r, g, b);
            y_top[1] = luma_of(pixels[1], r, g, b);
            y_bottom[0] = luma_of(pixels[2], r, g, b);
            y_bottom[1] = luma_of(pixels[3], r, g, b);
            let sum = |channel: usize| -> i32 {
                pixels
                    .iter()
                    .map(|pixel| i32::from(pixel[channel]))
                    .sum::<i32>()
                    / 4
            };
            let (r, g, b) = (sum(r), sum(g), sum(b));
            uv[0] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            uv[1] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
        }
    }
}

#[inline(always)]
#[cfg(test)]
fn luma_of(pixel: &[u8], ri: usize, gi: usize, bi: usize) -> u8 {
    let r = i32::from(pixel[ri]);
    let g = i32::from(pixel[gi]);
    let b = i32::from(pixel[bi]);
    (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8
}

#[cfg(test)]
mod tests {
    use super::{
        PixelFormat, PoisonError, convert_band, pixels_to_nv12, pixels_to_nv12_constant_mb_slice,
        rgba_to_nv12, sparse_constant_mb,
    };
    use proptest::prelude::*;

    /// The previous two-pass scalar conversion, kept as the bit-exact reference.
    fn reference(rgba: &[u8], width: usize, height: usize) -> Vec<u8> {
        let pixels = width * height;
        let mut output = vec![0; pixels + pixels / 2];
        for row in 0..height {
            for column in 0..width {
                let offset = (row * width + column) * 4;
                let r = i32::from(rgba[offset]);
                let g = i32::from(rgba[offset + 1]);
                let b = i32::from(rgba[offset + 2]);
                output[row * width + column] =
                    (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8;
            }
        }
        for row in (0..height).step_by(2) {
            for column in (0..width).step_by(2) {
                let (mut r, mut g, mut b) = (0_i32, 0_i32, 0_i32);
                for y in 0..2 {
                    for x in 0..2 {
                        let offset = ((row + y) * width + column + x) * 4;
                        r += i32::from(rgba[offset]);
                        g += i32::from(rgba[offset + 1]);
                        b += i32::from(rgba[offset + 2]);
                    }
                }
                let (r, g, b) = (r / 4, g / 4, b / 4);
                let chroma = pixels + (row / 2) * width + column;
                output[chroma] =
                    (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                output[chroma + 1] =
                    (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            }
        }
        output
    }

    /// The previous multi-threaded scalar conversion, retained only as a benchmark baseline.
    fn parallel_scalar(rgba: &[u8], width: usize, height: usize, format: PixelFormat) -> Vec<u8> {
        let pixels = width * height;
        let mut output = vec![0; pixels + pixels / 2];
        let (luma, chroma) = output.split_at_mut(pixels);
        let threads = std::thread::available_parallelism().map_or(1, |count| count.get().min(8));
        let row_pairs_per_band = (height / 2).div_ceil(threads);
        let mut bands = rgba
            .chunks(row_pairs_per_band * 2 * width * 4)
            .zip(luma.chunks_mut(row_pairs_per_band * 2 * width))
            .zip(chroma.chunks_mut(row_pairs_per_band * width));
        let Some(((first_rgba, first_luma), first_chroma)) = bands.next() else {
            return output;
        };
        std::thread::scope(|scope| {
            for ((rgba, luma), chroma) in bands {
                scope.spawn(move || convert_band(rgba, luma, chroma, width, format));
            }
            convert_band(first_rgba, first_luma, first_chroma, width, format);
        });
        output
    }

    fn noise(len: usize) -> Vec<u8> {
        let mut state = 0x2545_f491_u32;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect()
    }

    #[test]
    fn converts_black_and_white() {
        let rgba = [
            0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255,
        ];
        let mut output = Vec::new();
        rgba_to_nv12(&rgba, 2, 2, &mut output).unwrap();
        assert_eq!(output, [16, 235, 16, 235, 128, 128]);
    }

    #[test]
    fn matches_the_scalar_reference_on_single_and_multi_threaded_sizes() {
        let mut output = vec![7; 3];
        for (width, height) in [(2, 2), (6, 4), (1_280, 720), (1_922, 1_082)] {
            let rgba = noise(width * height * 4);
            rgba_to_nv12(&rgba, width as u32, height as u32, &mut output).unwrap();
            let expected = reference(&rgba, width, height);
            let max_diff = output
                .iter()
                .zip(&expected)
                .map(|(actual, expected)| actual.abs_diff(*expected))
                .max()
                .unwrap();
            assert!(max_diff <= 1, "{width}x{height} max_diff={max_diff}");
        }
    }

    #[test]
    fn bgra_input_matches_swizzled_rgba_reference() {
        for (width, height) in [(6, 4), (1_280, 720)] {
            let bgra = noise(width * height * 4);
            let mut rgba = bgra.clone();
            for pixel in rgba.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
            let mut from_bgra = Vec::new();
            let mut expected = Vec::new();
            pixels_to_nv12(
                &bgra,
                width as u32,
                height as u32,
                PixelFormat::Bgra,
                &mut from_bgra,
            )
            .unwrap();
            rgba_to_nv12(&rgba, width as u32, height as u32, &mut expected).unwrap();
            assert_eq!(from_bgra, expected, "{width}x{height}");
            let scalar = reference(&rgba, width, height);
            let max_diff = from_bgra
                .iter()
                .zip(&scalar)
                .map(|(actual, expected)| actual.abs_diff(*expected))
                .max()
                .unwrap();
            assert!(max_diff <= 1, "{width}x{height} max_diff={max_diff}");
        }
    }

    fn change_pixels(
        frame: &mut [u8],
        width: usize,
        left: usize,
        top: usize,
        right: usize,
        bottom: usize,
    ) {
        for y in top..bottom {
            for x in left..right {
                let offset = (y * width + x) * 4;
                frame[offset] = frame[offset].wrapping_add(91);
                frame[offset + 1] = frame[offset + 1].wrapping_add(47);
                frame[offset + 2] = frame[offset + 2].wrapping_add(13);
            }
        }
    }

    #[test]
    fn sparse_constant_conversion_matches_full_frames() {
        let (width, height) = (64_usize, 128_usize);
        let before = noise(width * height * 4);
        let mut after = before.clone();
        change_pixels(&mut after, width, 16, 16, 32, height);
        let mut persistent = Vec::new();
        pixels_to_nv12(
            &before,
            width as u32,
            height as u32,
            PixelFormat::Rgba,
            &mut persistent,
        )
        .unwrap();
        let mb_width = width.div_ceil(16);
        let mb_height = height.div_ceil(16);
        let mut map = vec![1_u8; mb_width * mb_height];
        for y in 1..mb_height {
            map[y * mb_width + 1] = 0;
        }
        pixels_to_nv12_constant_mb_slice(
            &after,
            width as u32,
            height as u32,
            PixelFormat::Rgba,
            &map,
            &mut persistent,
        )
        .unwrap();
        let mut expected = Vec::new();
        pixels_to_nv12(
            &after,
            width as u32,
            height as u32,
            PixelFormat::Rgba,
            &mut expected,
        )
        .unwrap();
        assert_eq!(persistent, expected);
    }

    #[test]
    fn sparse_constant_conversion_covers_partial_edge_macroblocks() {
        let (width, height) = (34_usize, 18_usize);
        let before = noise(width * height * 4);
        let mut after = before.clone();
        change_pixels(&mut after, width, 32, 16, 34, 18);
        let mut persistent = Vec::new();
        pixels_to_nv12(
            &before,
            width as u32,
            height as u32,
            PixelFormat::Bgra,
            &mut persistent,
        )
        .unwrap();
        let mb_width = width.div_ceil(16);
        let mb_height = height.div_ceil(16);
        let mut map = vec![1_u8; mb_width * mb_height];
        map[mb_width + 2] = 0;
        pixels_to_nv12_constant_mb_slice(
            &after,
            width as u32,
            height as u32,
            PixelFormat::Bgra,
            &map,
            &mut persistent,
        )
        .unwrap();
        let mut expected = Vec::new();
        pixels_to_nv12(
            &after,
            width as u32,
            height as u32,
            PixelFormat::Bgra,
            &mut expected,
        )
        .unwrap();
        assert_eq!(persistent, expected);
    }

    #[test]
    fn empty_constant_map_is_a_conversion_noop_and_dense_damage_uses_full_conversion() {
        let (width, height) = (64_usize, 48_usize);
        let before = noise(width * height * 4);
        let mut after = before.clone();
        change_pixels(&mut after, width, 0, 0, width, height);
        let mut persistent = Vec::new();
        pixels_to_nv12(
            &before,
            width as u32,
            height as u32,
            PixelFormat::Rgba,
            &mut persistent,
        )
        .unwrap();
        let unchanged = persistent.clone();
        let mb_width = width.div_ceil(16);
        let mb_height = height.div_ceil(16);
        let constant = vec![1_u8; mb_width * mb_height];
        assert!(sparse_constant_mb(&constant));
        pixels_to_nv12_constant_mb_slice(
            &after,
            width as u32,
            height as u32,
            PixelFormat::Rgba,
            &constant,
            &mut persistent,
        )
        .unwrap();
        assert_eq!(persistent, unchanged);

        let dense = vec![0_u8; mb_width * mb_height];
        assert!(!sparse_constant_mb(&dense));
        pixels_to_nv12_constant_mb_slice(
            &after,
            width as u32,
            height as u32,
            PixelFormat::Rgba,
            &dense,
            &mut persistent,
        )
        .unwrap();
        let mut expected = Vec::new();
        pixels_to_nv12(
            &after,
            width as u32,
            height as u32,
            PixelFormat::Rgba,
            &mut expected,
        )
        .unwrap();
        assert_eq!(persistent, expected);
    }

    proptest! {
        #[test]
        fn constant_conversion_matches_full_frames_for_arbitrary_sparse_geometry(
            width in (1_u32..=32).prop_map(|width| width * 2),
            height in (1_u32..=32).prop_map(|height| height * 2),
            blocks in proptest::collection::vec(any::<bool>(), 16),
            bgra in any::<bool>(),
        ) {
            let (width_usize, height_usize) = (width as usize, height as usize);
            let mb_width = width_usize.div_ceil(16);
            let mb_height = height_usize.div_ceil(16);
            let mb_len = mb_width * mb_height;
            let map: Vec<u8> = blocks[..mb_len]
                .iter()
                .map(|constant| u8::from(*constant))
                .collect();
            let format = if bgra { PixelFormat::Bgra } else { PixelFormat::Rgba };
            let before = noise(width_usize * height_usize * 4);
            let mut after = before.clone();
            for mb_y in 0..mb_height {
                for mb_x in 0..mb_width {
                    if map[mb_y * mb_width + mb_x] == 0 {
                        change_pixels(
                            &mut after,
                            width_usize,
                            (mb_x * 16).min(width_usize),
                            (mb_y * 16).min(height_usize),
                            ((mb_x + 1) * 16).min(width_usize),
                            ((mb_y + 1) * 16).min(height_usize),
                        );
                    }
                }
            }
            let mut persistent = Vec::new();
            pixels_to_nv12(
                &before,
                width,
                height,
                format,
                &mut persistent,
            )
            .unwrap();
            pixels_to_nv12_constant_mb_slice(
                &after,
                width,
                height,
                format,
                &map,
                &mut persistent,
            )
            .unwrap();
            let mut expected = Vec::new();
            pixels_to_nv12(&after, width, height, format, &mut expected).unwrap();
            prop_assert_eq!(persistent, expected);
        }
    }

    #[test]
    fn rejects_odd_or_mismatched_frames() {
        let mut output = Vec::new();
        assert!(rgba_to_nv12(&[0; 12], 3, 1, &mut output).is_err());
        assert!(rgba_to_nv12(&[0; 12], 2, 2, &mut output).is_err());
        assert!(
            pixels_to_nv12_constant_mb_slice(&[0; 12], 3, 1, PixelFormat::Rgba, &[1], &mut [0; 4],)
                .is_err()
        );
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release benchmark_sparse_1080p -- --ignored --nocapture"]
    fn benchmark_sparse_1080p() {
        let (width, height) = (1_920_usize, 1_080_usize);
        let before = noise(width * height * 4);
        let mb_width = width.div_ceil(16);
        let mb_height = height.div_ceil(16);
        for tall_strips in [false, true] {
            let mut after = before.clone();
            let mut map = vec![1_u8; mb_width * mb_height];
            if tall_strips {
                // Separate scrolling columns reach the bottom edge. These must
                // not each widen into an overlapping full-height conversion.
                for column in 0..8 {
                    let mb_x = column * 15 + 1;
                    change_pixels(&mut after, width, mb_x * 16, 0, (mb_x + 2) * 16, height);
                    for y in 0..mb_height {
                        map[y * mb_width + mb_x..y * mb_width + mb_x + 2].fill(0);
                    }
                }
            } else {
                // A cursor/drag-sized damage patch.
                change_pixels(&mut after, width, 800, 500, 864, 564);
                for y in 31..=35 {
                    for x in 50..=54 {
                        map[y * mb_width + x] = 0;
                    }
                }
            }
            let mut scratch = Vec::new();
            pixels_to_nv12(
                &before,
                width as u32,
                height as u32,
                PixelFormat::Bgra,
                &mut scratch,
            )
            .unwrap();
            let mut output = vec![0_u8; scratch.len()];
            let iterations = 100;
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                pixels_to_nv12(
                    &after,
                    width as u32,
                    height as u32,
                    PixelFormat::Bgra,
                    &mut output,
                )
                .unwrap();
                std::hint::black_box(&output);
            }
            let full_ms = started.elapsed().as_secs_f64() * 1_000.0 / iterations as f64;
            let expected = output.clone();
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                pixels_to_nv12_constant_mb_slice(
                    &after,
                    width as u32,
                    height as u32,
                    PixelFormat::Bgra,
                    &map,
                    &mut scratch,
                )
                .unwrap();
                output.copy_from_slice(&scratch);
                std::hint::black_box(&output);
            }
            let sparse_ms = started.elapsed().as_secs_f64() * 1_000.0 / iterations as f64;
            assert_eq!(scratch, expected);
            let workload = if tall_strips {
                "eight scrolling columns"
            } else {
                "64x64 damage"
            };
            println!(
                "1080p BGRA->NV12 {workload}: full {full_ms:.3} ms, sparse+copy {sparse_ms:.3} ms ({:.1}x less conversion-path time)",
                full_ms / sparse_ms
            );
        }
    }

    #[test]
    fn parallel_bands_are_bit_exact_with_single_threaded_simd() {
        for (width, height) in [(1_280_usize, 720_usize), (1_920, 1_080), (2_560, 1_440)] {
            for format in [PixelFormat::Rgba, PixelFormat::Bgra] {
                let input = noise(width * height * 4);
                let pixels = width * height;
                let mut single = vec![0_u8; pixels + pixels / 2];
                {
                    let (luma, chroma) = single.split_at_mut(pixels);
                    super::convert_nv12_band(&input, luma, chroma, width, height, format).unwrap();
                }
                let mut parallel = vec![0_u8; pixels + pixels / 2];
                super::pixels_to_nv12_slice(
                    &input,
                    width as u32,
                    height as u32,
                    format,
                    &mut parallel,
                )
                .unwrap();
                assert_eq!(parallel, single, "{width}x{height} {format:?}");
            }
        }
    }

    fn persistent_test_pool() -> &'static super::BandPool {
        static POOL: std::sync::OnceLock<super::BandPool> = std::sync::OnceLock::new();
        let pool = POOL.get_or_init(|| super::BandPool::with_threads(super::MAX_CONVERT_THREADS));
        // Exercise all workers even on test runners with only one CPU.
        assert_eq!(pool.workers, super::MAX_CONVERT_THREADS - 1);
        pool
    }

    #[test]
    fn persistent_pool_handles_repeated_frames_and_concurrent_callers() {
        let pool = persistent_test_pool();
        let start = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            for caller in 0..3 {
                let start = &start;
                scope.spawn(move || {
                    let mut output = Vec::new();
                    start.wait();
                    for frame in 0..6 {
                        let (width, height) = [
                            (1_280, 720),
                            (1_922, 1_082),
                            (2_560, 1_440),
                            (18, 66),
                            (2_562, 1_442),
                        ][(caller + frame) % 5];
                        let format = if (caller + frame + frame / 4) % 2 == 0 {
                            PixelFormat::Rgba
                        } else {
                            PixelFormat::Bgra
                        };
                        let pixels = width * height;
                        let mut input = noise(pixels * 4);
                        change_pixels(&mut input, width, caller, frame, width, height);
                        let mut expected = vec![0; pixels + pixels / 2];
                        let (luma, chroma) = expected.split_at_mut(pixels);
                        super::convert_nv12_band(&input, luma, chroma, width, height, format)
                            .unwrap();
                        output.resize(expected.len(), 0);
                        output.fill(0xa5);
                        let (luma, chroma) = output.split_at_mut(pixels);
                        pool.convert(&input, luma, chroma, width, height, format)
                            .unwrap();
                        assert_eq!(
                            output, expected,
                            "caller {caller}, frame {frame}, {format:?}"
                        );
                    }
                });
            }
        });
    }

    #[test]
    fn persistent_pool_finishes_jobs_on_worker_and_caller_panics() {
        let pool = persistent_test_pool();
        let (width, height) = (1_280, 720);
        let pixels = width * height;
        let input = noise(pixels * 4);
        let mut output = vec![0; pixels + pixels / 2];
        let mut expected = output.clone();
        let (luma, chroma) = expected.split_at_mut(pixels);
        super::convert_nv12_band(&input, luma, chroma, width, height, PixelFormat::Bgra).unwrap();
        for worker_panics in [true, false] {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut frame = super::BandFrame {
                    shared: &pool.shared,
                    _caller: pool.caller.lock().unwrap_or_else(PoisonError::into_inner),
                    complete: false,
                };
                let (luma, chroma) = output.split_at_mut(pixels);
                {
                    let mut state = pool.shared.state.lock().unwrap();
                    state.jobs[0] = Some(super::BandJob {
                        rgba: input.as_slice() as *const [u8],
                        luma: luma as *mut [u8],
                        chroma: chroma as *mut [u8],
                        width,
                        row_stride: width,
                        height,
                        format: PixelFormat::Bgra,
                        panic: worker_panics,
                    });
                    state.pending = 1;
                }
                pool.shared.ready.notify_all();
                if worker_panics {
                    assert_eq!(frame.wait().unwrap().to_string(), "NV12 worker panicked");
                } else {
                    panic!("injected NV12 caller panic");
                }
            }));
            assert_eq!(result.is_err(), !worker_panics);
            if !worker_panics {
                // The caller's unwind must wait until the worker has written every byte.
                assert_eq!(output, expected);
            }
            output.fill(0xa5);
            let (luma, chroma) = output.split_at_mut(pixels);
            pool.convert(&input, luma, chroma, width, height, PixelFormat::Bgra)
                .unwrap();
            assert_eq!(output, expected);
        }
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features media nv12::tests::benchmark_realistic_sizes -- --ignored --nocapture"]
    fn benchmark_realistic_sizes() {
        for (label, width, height) in [
            ("720p ", 1_280_usize, 720_usize),
            ("1080p", 1_920_usize, 1_080_usize),
            ("1440p", 2_560_usize, 1_440_usize),
            ("4K   ", 3_840_usize, 2_160_usize),
        ] {
            let input = noise(width * height * 4);
            let pixels = width * height;
            let mut single_out = vec![0_u8; pixels + pixels / 2];
            let mut par_out = vec![0_u8; pixels + pixels / 2];

            // Warmup
            for _ in 0..5 {
                let (luma, chroma) = single_out.split_at_mut(pixels);
                super::convert_nv12_band(&input, luma, chroma, width, height, PixelFormat::Bgra)
                    .unwrap();
                super::pixels_to_nv12_slice(
                    &input,
                    width as u32,
                    height as u32,
                    PixelFormat::Bgra,
                    &mut par_out,
                )
                .unwrap();
            }
            assert_eq!(par_out, single_out);

            let iters = 40;
            let mut single_ms = Vec::with_capacity(iters);
            for _ in 0..iters {
                let t = std::time::Instant::now();
                let (luma, chroma) = single_out.split_at_mut(pixels);
                super::convert_nv12_band(&input, luma, chroma, width, height, PixelFormat::Bgra)
                    .unwrap();
                std::hint::black_box(&single_out);
                single_ms.push(t.elapsed().as_secs_f64() * 1_000.0);
            }
            let mut par_ms = Vec::with_capacity(iters);
            for _ in 0..iters {
                let t = std::time::Instant::now();
                super::pixels_to_nv12_slice(
                    &input,
                    width as u32,
                    height as u32,
                    PixelFormat::Bgra,
                    &mut par_out,
                )
                .unwrap();
                std::hint::black_box(&par_out);
                par_ms.push(t.elapsed().as_secs_f64() * 1_000.0);
            }
            single_ms.sort_by(|a, b| a.total_cmp(b));
            par_ms.sort_by(|a, b| a.total_cmp(b));
            let s_p50 = single_ms[iters / 2];
            let s_p95 = single_ms[(iters * 95) / 100];
            let p_p50 = par_ms[iters / 2];
            let p_p95 = par_ms[(iters * 95) / 100];
            println!(
                "{label} BGRA->NV12 | single-SIMD P50={s_p50:.3}ms P95={s_p95:.3}ms | band-parallel SIMD P50={p_p50:.3}ms P95={p_p95:.3}ms ({:.2}x)",
                s_p50 / p_p50
            );
        }
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release nv12 -- --ignored --nocapture"]
    fn benchmark_4k() {
        let (width, height) = (3_840, 2_160);
        let rgba = noise(width * height * 4);
        let mut output = Vec::new();
        let started = std::time::Instant::now();
        for _ in 0..20 {
            std::hint::black_box(reference(&rgba, width, height));
        }
        let reference_ms = started.elapsed().as_secs_f64() * 1_000.0 / 20.0;
        let started = std::time::Instant::now();
        for _ in 0..20 {
            std::hint::black_box(parallel_scalar(&rgba, width, height, PixelFormat::Rgba));
        }
        let scalar_ms = started.elapsed().as_secs_f64() * 1_000.0 / 20.0;
        let started = std::time::Instant::now();
        for _ in 0..20 {
            rgba_to_nv12(&rgba, width as u32, height as u32, &mut output).unwrap();
        }
        let fast_ms = started.elapsed().as_secs_f64() * 1_000.0 / 20.0;
        println!(
            "4K RGBA->NV12: reference {reference_ms:.2} ms, scalar-parallel {scalar_ms:.2} ms, SIMD {fast_ms:.2} ms"
        );
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features media nv12::tests::benchmark_thread_scaling -- --ignored --nocapture --test-threads=1"]
    fn benchmark_thread_scaling() {
        let sizes = [
            ("1080p", 1_920usize, 1_080usize),
            ("1440p", 2_560, 1_440),
            ("4K   ", 3_840, 2_160),
        ];
        let pool4 = super::BandPool::with_threads(super::BASE_CONVERT_THREADS);
        let pool_adaptive = super::BandPool::with_threads(super::MAX_CONVERT_THREADS);
        let blocks = 6usize;
        let iters_per_block = 15usize;

        for (label, width, height) in sizes {
            let pixels = width * height;
            let mut scene = crate::bench_content::GamingScene::new(width, height, 1);
            let frames: Vec<_> = (0..8)
                .map(|_| {
                    let mut bgra = scene.next_frame().to_vec();
                    for pixel in bgra.chunks_exact_mut(4) {
                        pixel.swap(0, 2);
                    }
                    bgra
                })
                .collect();
            let mut out4 = vec![0u8; pixels + pixels / 2];
            let mut out_new = vec![0u8; pixels + pixels / 2];

            for input in &frames {
                let (y, uv) = out4.split_at_mut(pixels);
                pool4
                    .convert(input, y, uv, width, height, PixelFormat::Bgra)
                    .unwrap();
                let (y, uv) = out_new.split_at_mut(pixels);
                pool_adaptive
                    .convert(input, y, uv, width, height, PixelFormat::Bgra)
                    .unwrap();
                assert!(out4 == out_new, "conversion mismatch at {label}");
            }

            let mut ms4 = Vec::with_capacity(blocks * iters_per_block);
            let mut ms_new = Vec::with_capacity(blocks * iters_per_block);

            for b in 0..blocks {
                let run = |pool: &super::BandPool, out: &mut [u8], times: &mut Vec<f64>| {
                    for i in 0..iters_per_block {
                        let input = &frames[(b * iters_per_block + i) % frames.len()];
                        let t = std::time::Instant::now();
                        let (y, uv) = out.split_at_mut(pixels);
                        pool.convert(input, y, uv, width, height, PixelFormat::Bgra)
                            .unwrap();
                        std::hint::black_box(&*out);
                        times.push(t.elapsed().as_secs_f64() * 1_000.0);
                    }
                };
                if b % 2 == 0 {
                    run(&pool4, &mut out4, &mut ms4);
                    run(&pool_adaptive, &mut out_new, &mut ms_new);
                } else {
                    run(&pool_adaptive, &mut out_new, &mut ms_new);
                    run(&pool4, &mut out4, &mut ms4);
                }
            }
            ms4.sort_by(|a, b| a.total_cmp(b));
            ms_new.sort_by(|a, b| a.total_cmp(b));
            let n = ms4.len();
            let o50 = ms4[n / 2];
            let o95 = ms4[(n * 95) / 100];
            let n50 = ms_new[n / 2];
            let n95 = ms_new[(n * 95) / 100];
            println!(
                "NV12_THREADS {label} | 4T P50={o50:.3}ms P95={o95:.3}ms | adaptive(4T/8T) P50={n50:.3}ms P95={n95:.3}ms | speedup={:.2}x (P95 {:.2}x)",
                o50 / n50,
                o95 / n95,
            );
        }
    }

    #[test]
    fn pixels_to_nv12_strided_matches_packed_for_tight_and_padded_pitches() {
        for (width, height) in [(320usize, 180usize), (1_920, 1_080)] {
            let input = noise(width * height * 4);
            let rows = height + height / 2;
            for format in [PixelFormat::Rgba, PixelFormat::Bgra] {
                let mut packed = vec![0u8; width * rows];
                super::pixels_to_nv12_slice(
                    &input,
                    width as u32,
                    height as u32,
                    format,
                    &mut packed,
                )
                .unwrap();

                for pitch in [width, (width + 255) & !255, width + 256] {
                    let mut strided = vec![0x5a_u8; pitch * rows];
                    super::pixels_to_nv12_strided(
                        &input,
                        width as u32,
                        height as u32,
                        format,
                        &mut strided,
                        pitch,
                    )
                    .unwrap();
                    for row in 0..rows {
                        assert_eq!(
                            &strided[row * pitch..row * pitch + width],
                            &packed[row * width..(row + 1) * width],
                            "mismatch at {width}x{height} pitch={pitch} row={row} format={format:?}"
                        );
                        assert!(
                            strided[row * pitch + width..(row + 1) * pitch]
                                .iter()
                                .all(|&value| value == 0x5a)
                        );
                    }
                }
            }
        }
        let small = vec![0u8; 4 * 4 * 4];
        let mut buf = vec![0u8; 64];
        assert!(
            super::pixels_to_nv12_strided(&small, 4, 4, PixelFormat::Bgra, &mut buf, 2).is_err()
        );
        let mut short = vec![0u8; 10];
        assert!(
            super::pixels_to_nv12_strided(&small, 4, 4, PixelFormat::Bgra, &mut short, 4).is_err()
        );
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features media nv12::tests::benchmark_strided_nv12_direct_upload -- --ignored --nocapture"]
    fn benchmark_strided_nv12_direct_upload() {
        use std::time::Instant;

        // Compare old NVENC CPU upload (BGRA->packed nv12_scratch + pitched row copy
        // into mapped D3D11 staging surface) vs new single-pass direct strided write.
        let workloads = [
            ("1080p BGRA->NV12", 1_920usize, 1_080usize, 2_048usize),
            ("1440p BGRA->NV12", 2_560usize, 1_440usize, 2_560usize),
            ("4K    BGRA->NV12", 3_840usize, 2_160usize, 4_096usize),
        ];
        let blocks = 4usize;
        let iters_per_block = 15usize;

        for (label, width, height, pitch) in workloads {
            let input = noise(width * height * 4);
            let rows = height + height / 2;
            let mut scratch = vec![0u8; width * rows];
            let mut staging_old = vec![0u8; pitch * rows];
            let mut staging_new = vec![0u8; pitch * rows];
            let mut old_ms = Vec::with_capacity(blocks * iters_per_block);
            let mut new_ms = Vec::with_capacity(blocks * iters_per_block);

            for b in 0..blocks {
                let run_old = |scratch: &mut [u8], staging: &mut [u8], out: &mut Vec<f64>| {
                    for _ in 0..iters_per_block {
                        let start = Instant::now();
                        super::pixels_to_nv12_slice(
                            &input,
                            width as u32,
                            height as u32,
                            PixelFormat::Bgra,
                            scratch,
                        )
                        .unwrap();
                        if pitch == width {
                            staging.copy_from_slice(scratch);
                        } else {
                            for row in 0..rows {
                                staging[row * pitch..row * pitch + width]
                                    .copy_from_slice(&scratch[row * width..(row + 1) * width]);
                            }
                        }
                        std::hint::black_box(&*staging);
                        out.push(start.elapsed().as_secs_f64() * 1_000.0);
                    }
                };
                let run_new = |staging: &mut [u8], out: &mut Vec<f64>| {
                    for _ in 0..iters_per_block {
                        let start = Instant::now();
                        staging.fill(0);
                        super::pixels_to_nv12_strided(
                            &input,
                            width as u32,
                            height as u32,
                            PixelFormat::Bgra,
                            staging,
                            pitch,
                        )
                        .unwrap();
                        std::hint::black_box(&*staging);
                        out.push(start.elapsed().as_secs_f64() * 1_000.0);
                    }
                };

                if b % 2 == 0 {
                    run_old(&mut scratch, &mut staging_old, &mut old_ms);
                    run_new(&mut staging_new, &mut new_ms);
                } else {
                    run_new(&mut staging_new, &mut new_ms);
                    run_old(&mut scratch, &mut staging_old, &mut old_ms);
                }
            }

            for row in 0..rows {
                assert_eq!(
                    &staging_old[row * pitch..row * pitch + width],
                    &staging_new[row * pitch..row * pitch + width],
                );
            }
            old_ms.sort_by(|a, b| a.total_cmp(b));
            new_ms.sort_by(|a, b| a.total_cmp(b));
            let n = old_ms.len();
            let o50 = old_ms[n / 2];
            let o95 = old_ms[(n * 95) / 100];
            let n50 = new_ms[n / 2];
            let n95 = new_ms[(n * 95) / 100];
            println!(
                "NV12_STRIDED {label} (pitch={pitch}) | old(scratch+copy) P50={o50:.3}ms P95={o95:.3}ms | new(direct) P50={n50:.3}ms P95={n95:.3}ms | speedup={:.2}x (saved {:.2}ms/frame)",
                o50 / n50.max(0.0001),
                o50 - n50,
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media,udp benchmark_nv12_avx512bw -- --ignored --nocapture --test-threads=1"]
    fn benchmark_nv12_avx512bw() {
        if !std::arch::is_x86_feature_detected!("avx512bw") {
            return;
        }
        let sizes = [
            ("1080p", 1_920usize, 1_080usize),
            ("1440p", 2_560usize, 1_440usize),
            ("4K", 3_840usize, 2_160usize),
        ];
        let blocks = 6usize;
        let iters_per_block = 10usize;
        for (label, width, height) in sizes {
            let bgra = noise(width * height * 4);
            let pixels = width * height;
            let mut out_yuv = vec![0u8; pixels + pixels / 2];
            let mut out_512 = vec![0u8; pixels + pixels / 2];
            let mut yuv_ms = Vec::with_capacity(blocks * iters_per_block);
            let mut avx512_ms = Vec::with_capacity(blocks * iters_per_block);

            for b in 0..blocks {
                let run_yuv = |out: &mut [u8], times: &mut Vec<f64>| {
                    for _ in 0..iters_per_block {
                        let t0 = std::time::Instant::now();
                        let (luma, chroma) = out.split_at_mut(pixels);
                        super::convert_nv12_band_yuv(
                            &bgra,
                            luma,
                            chroma,
                            width,
                            width,
                            height,
                            PixelFormat::Bgra,
                        )
                        .unwrap();
                        std::hint::black_box(&*out);
                        times.push(t0.elapsed().as_secs_f64() * 1_000.0);
                    }
                };
                let run_512 = |out: &mut [u8], times: &mut Vec<f64>| {
                    for _ in 0..iters_per_block {
                        let t0 = std::time::Instant::now();
                        let (luma, chroma) = out.split_at_mut(pixels);
                        unsafe {
                            super::convert_nv12_strided_avx512bw(
                                &bgra,
                                width * 4,
                                luma,
                                width,
                                chroma,
                                width,
                                width,
                                height,
                                PixelFormat::Bgra,
                            );
                        }
                        std::hint::black_box(&*out);
                        times.push(t0.elapsed().as_secs_f64() * 1_000.0);
                    }
                };
                if b % 2 == 0 {
                    run_yuv(&mut out_yuv, &mut yuv_ms);
                    run_512(&mut out_512, &mut avx512_ms);
                } else {
                    run_512(&mut out_512, &mut avx512_ms);
                    run_yuv(&mut out_yuv, &mut yuv_ms);
                }
            }

            let max_diff = out_yuv
                .iter()
                .zip(&out_512)
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap();
            assert!(max_diff <= 2, "{label} max_diff={max_diff}");
            yuv_ms.sort_by(|a, b| a.total_cmp(b));
            avx512_ms.sort_by(|a, b| a.total_cmp(b));
            let n = yuv_ms.len();
            let o50 = yuv_ms[n / 2];
            let o95 = yuv_ms[n * 95 / 100];
            let n50 = avx512_ms[n / 2];
            let n95 = avx512_ms[n * 95 / 100];
            println!(
                "NV12_AVX512 {label:<6} | yuv-avx2-1t P50={o50:.3}ms P95={o95:.3}ms | avx512bw-1t P50={n50:.3}ms P95={n95:.3}ms | speedup={:.2}x (P95 {:.2}x) max_diff={max_diff}",
                o50 / n50.max(0.001),
                o95 / n95.max(0.001),
            );
        }
    }
}
