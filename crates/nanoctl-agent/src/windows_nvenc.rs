// Direct Windows hardware encoding through NVIDIA's `nvEncodeAPI64.dll` with
// zero-copy D3D11 NV12 surfaces (`NV_ENC_DEVICE_TYPE_DIRECTX`).
//
// Dynamically loads `nvEncodeAPI64.dll` at runtime (no CUDA SDK dependency).
// On non-NVIDIA GPUs or when a GPU lacks the requested codec (e.g. AV1 on
// Turing/Ampere), `with_codec` returns an error so `EncoderBackend` falls
// through to `WindowsEncoder` (Media Foundation hardware MFT).

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::NonNull;
use std::slice;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

use crate::codec::VideoCodec;
use crate::config::LatencyMode;
use crate::media::{EncodedFrame, FrameEncoder, PixelFormat, RgbaFrame};
use crate::windows_gpu::{CachedOutputView, GpuDevice, GpuRetry, GpuTexture};

const ERROR_BUFFER_LEN: usize = 256;
const MAX_RECYCLED_OUTPUT_BUFFERS: usize = 2;
const MAX_RECYCLED_OUTPUT_CAPACITY: usize = 4 * 1024 * 1024;

unsafe extern "C" {
    fn nanoctl_win_nvenc_thread_cycles() -> u64;
    fn nanoctl_win_nvenc_probe() -> c_int;
    fn nanoctl_win_nvenc_open(
        d3d11_device: *mut c_void,
        d3d11_texture: *mut c_void,
        codec: u32,
        h264_high: u32,
        width: u32,
        height: u32,
        bitrate: u32,
        fps: u32,
        quality: u32,
        av1_lab: u32,
        events: u32,
        full_color: u32,
        target_quality: u32,
        error: *mut c_char,
        len: usize,
    ) -> *mut c_void;
    fn nanoctl_win_nvenc_average_qp(handle: *const c_void) -> u32;
    fn nanoctl_win_nvenc_close(handle: *mut c_void);
    fn nanoctl_win_nvenc_set_bitrate(
        handle: *mut c_void,
        bitrate: u32,
        error: *mut c_char,
        len: usize,
    ) -> c_int;
    fn nanoctl_win_nvenc_encode(
        handle: *mut c_void,
        timestamp: u64,
        force_keyframe: c_int,
        callback: extern "C" fn(*mut c_void, *const u8, usize),
        user: *mut c_void,
        error: *mut c_char,
        len: usize,
    ) -> c_int;
}

extern "C" fn copy_encoded_output(user: *mut c_void, data: *const u8, len: usize) {
    let output = unsafe { &mut *(user as *mut Vec<u8>) };
    output.clear();
    if !data.is_null() && len > 0 {
        // Avoid doubling a large delta buffer past the pool limit when a
        // larger keyframe would still fit within the recycling budget.
        if output.capacity() > MAX_RECYCLED_OUTPUT_CAPACITY / 2 && len > output.capacity() {
            output.reserve_exact(len);
        }
        output.extend_from_slice(unsafe { slice::from_raw_parts(data, len) });
    }
}

fn c_error(buffer: &[c_char]) -> String {
    let text = unsafe { CStr::from_ptr(buffer.as_ptr()) };
    text.to_string_lossy().into_owned()
}

fn codec_id(codec: VideoCodec) -> u32 {
    match codec {
        VideoCodec::H264 => 0,
        VideoCodec::Hevc => 1,
        VideoCodec::Av2 => unreachable!("Vulkan AV2 uses a dedicated backend"),
        VideoCodec::Av1 => 2,
    }
}

fn quality_level(mode: LatencyMode) -> u32 {
    match mode {
        LatencyMode::Responsiveness => 0,
        LatencyMode::Balanced => 1,
        LatencyMode::Quality => 2,
    }
}

struct MappedUpload<'a> {
    context: &'a ID3D11DeviceContext,
    staging: &'a ID3D11Texture2D,
}

impl Drop for MappedUpload<'_> {
    fn drop(&mut self) {
        // Created only after Map succeeds, while the context lock is held.
        unsafe { self.context.Unmap(self.staging, 0) };
    }
}

struct NvencSession {
    handle: NonNull<c_void>,
    // Keep the registered D3D11 input texture and owning device alive until
    // `nanoctl_win_nvenc_close` finishes unregistering and destroying the session.
    input_texture: ID3D11Texture2D,
    input_view: CachedOutputView,
    cpu_staging: Option<ID3D11Texture2D>,
    encode_device: Arc<GpuDevice>,
    capture_device: Option<Arc<GpuDevice>>,
    width: u32,
    height: u32,
}

impl Drop for NvencSession {
    fn drop(&mut self) {
        unsafe { nanoctl_win_nvenc_close(self.handle.as_ptr()) };
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct SessionOptions {
    quality: bool,
    events: bool,
    /// 4:4:4 chroma from a BGRA input texture, HEVC only.
    full_color: bool,
    /// Stop spending bits once the picture looks right.
    target_quality: bool,
}

impl SessionOptions {
    fn input_format(self) -> DXGI_FORMAT {
        if self.full_color {
            DXGI_FORMAT_B8G8R8A8_UNORM
        } else {
            DXGI_FORMAT_NV12
        }
    }
}

pub struct WindowsNvencEncoder {
    codec: VideoCodec,
    options: SessionOptions,
    h264_high: bool,
    session: Option<NvencSession>,
    gpu_retry: GpuRetry,
    bitrate_kbps: u32,
    max_fps: u16,
    latency_mode: LatencyMode,
    timestamp: u64,
    force_keyframe: bool,
    recycled_outputs: Vec<Vec<u8>>,
}

impl WindowsNvencEncoder {
    pub fn with_codec(
        codec: VideoCodec,
        h264_high: bool,
        bitrate_kbps: u32,
        max_fps: u16,
        latency_mode: LatencyMode,
        dimensions: (u32, u32),
        full_color: bool,
    ) -> Result<Self> {
        let lab =
            codec == VideoCodec::Av1 && crate::labs::active().contains(crate::labs::NVENC_AV1);
        Self::open(
            codec,
            h264_high,
            bitrate_kbps,
            max_fps,
            latency_mode,
            dimensions,
            SessionOptions {
                quality: lab,
                events: codec == VideoCodec::Av1
                    && crate::labs::active().contains(crate::labs::NVENC_EVENTS),
                full_color: full_color && codec == VideoCodec::Hevc,
                target_quality: crate::labs::active().contains(crate::labs::TARGET_QUALITY),
            },
        )
    }

    fn open(
        codec: VideoCodec,
        h264_high: bool,
        bitrate_kbps: u32,
        max_fps: u16,
        latency_mode: LatencyMode,
        (probe_width, probe_height): (u32, u32),
        options: SessionOptions,
    ) -> Result<Self> {
        if unsafe { nanoctl_win_nvenc_probe() } == 0 {
            bail!("nvEncodeAPI64.dll (>= 12.1) is not available on this host");
        }
        let mut encoder = Self {
            codec,
            options,
            h264_high,
            session: None,
            gpu_retry: GpuRetry::default(),
            bitrate_kbps,
            max_fps,
            latency_mode,
            timestamp: 0,
            force_keyframe: false,
            recycled_outputs: Vec::with_capacity(MAX_RECYCLED_OUTPUT_BUFFERS),
        };
        let probe_device = GpuDevice::create().context("cannot create D3D11 device for NVENC")?;
        encoder.open_session(probe_device, None, probe_width, probe_height)?;
        Ok(encoder)
    }

    fn open_session(
        &mut self,
        encode_device: Arc<GpuDevice>,
        capture_device: Option<Arc<GpuDevice>>,
        width: u32,
        height: u32,
    ) -> Result<()> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            bail!("NVENC dimensions must be non-zero and even");
        }
        // Release the previous session before opening a new one so single-session
        // or session-limited consumer GPUs do not hold two sessions concurrently.
        self.session = None;
        let mut error = [0 as c_char; ERROR_BUFFER_LEN];
        let mut open = |options: SessionOptions| {
            let texture = encode_device.create_texture(
                width,
                height,
                options.input_format(),
                D3D11_BIND_RENDER_TARGET.0 as u32,
            )?;
            let handle = unsafe {
                nanoctl_win_nvenc_open(
                    encode_device.device().as_raw(),
                    texture.as_raw(),
                    codec_id(self.codec),
                    u32::from(self.h264_high),
                    width,
                    height,
                    self.bitrate_kbps.saturating_mul(1_000).max(1),
                    u32::from(self.max_fps.max(1)),
                    quality_level(self.latency_mode),
                    u32::from(options.quality),
                    u32::from(options.events),
                    u32::from(options.full_color),
                    u32::from(options.target_quality),
                    error.as_mut_ptr(),
                    error.len(),
                )
            };
            NonNull::new(handle)
                .map(|handle| (handle, texture))
                .ok_or_else(|| anyhow!("{}", c_error(&error)))
        };
        let mut result = open(self.options);
        if let Err(error) = &result
            && self.options.events
        {
            tracing::warn!(%error, "NVENC event mode unavailable, retrying synchronous output");
            self.options.events = false;
            result = open(self.options);
        }
        if let Err(error) = &result
            && self.options.target_quality
        {
            tracing::warn!(%error, "Target quality Lab unavailable, filling the bitrate");
            self.options.target_quality = false;
            result = open(self.options);
        }
        if let Err(error) = &result
            && self.options.quality
        {
            tracing::warn!(%error, "NVENC AV1 Lab unavailable, using standard settings");
            self.options.quality = false;
            result = open(self.options);
        }
        if let Err(error) = &result
            && self.options.full_color
        {
            tracing::warn!(%error, "4:4:4 Lab unavailable, using 4:2:0");
            self.options.full_color = false;
            result = open(self.options);
        }
        let (handle, input_texture) = result?;
        if self.options.target_quality {
            tracing::info!(codec = self.codec.label(), "NVENC targets picture quality");
        }
        if self.codec == VideoCodec::Hevc {
            tracing::info!(
                full_color = self.options.full_color,
                width,
                height,
                "NVENC HEVC session"
            );
        }
        if self.codec == VideoCodec::Av1 {
            tracing::info!(
                lab = self.options.quality,
                events = self.options.events,
                width,
                height,
                "NVENC AV1 session"
            );
        }
        self.session = Some(NvencSession {
            handle,
            input_texture,
            input_view: Mutex::new(None),
            cpu_staging: None,
            encode_device,
            capture_device,
            width,
            height,
        });
        self.force_keyframe = true;
        Ok(())
    }

    fn store_recycled_output(&mut self, mut buf: Vec<u8>) {
        if buf.capacity() == 0 || buf.capacity() > MAX_RECYCLED_OUTPUT_CAPACITY {
            return;
        }
        buf.clear();
        if self.recycled_outputs.len() < MAX_RECYCLED_OUTPUT_BUFFERS {
            self.recycled_outputs.push(buf);
        }
    }

    fn take_output_buffer(&mut self) -> Vec<u8> {
        self.recycled_outputs.pop().unwrap_or_default()
    }

    fn encode_registered_surface(&mut self, width: u32, height: u32) -> Result<EncodedFrame> {
        let handle = self
            .session
            .as_ref()
            .context("Windows NVENC session is not initialized")?
            .handle;
        let mut bytes = self.take_output_buffer();
        let mut error = [0 as c_char; ERROR_BUFFER_LEN];
        let status = unsafe {
            nanoctl_win_nvenc_encode(
                handle.as_ptr(),
                self.timestamp,
                c_int::from(self.force_keyframe),
                copy_encoded_output,
                (&mut bytes as *mut Vec<u8>).cast(),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status != 0 {
            self.store_recycled_output(bytes);
            bail!("{}", c_error(&error));
        }
        self.timestamp = self.timestamp.wrapping_add(1);
        self.force_keyframe = false;
        Ok(EncodedFrame {
            bytes,
            width,
            height,
        })
    }

    fn upload_cpu(&mut self, image: &RgbaFrame<'_>, format: PixelFormat) -> Result<()> {
        let width = image.width();
        let height = image.height();
        let session = self
            .session
            .as_mut()
            .context("Windows NVENC session is not initialized")?;
        let staging = match session.cpu_staging.as_ref() {
            Some(tex) => tex.clone(),
            None => {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: self.options.input_format(),
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    MiscFlags: 0,
                };
                let mut created = None;
                unsafe {
                    session
                        .encode_device
                        .device()
                        .CreateTexture2D(&desc, None, Some(&mut created))
                        .context("cannot allocate a staging texture for NVENC CPU upload")?;
                }
                let created = created.context("staging texture creation returned no texture")?;
                session.cpu_staging = Some(created.clone());
                created
            }
        };
        let _guard = session.encode_device.lock_context();
        let upload = if self.options.full_color {
            upload_bgra_texture
        } else {
            upload_nv12_texture
        };
        upload(
            session.encode_device.context(),
            &staging,
            &session.input_texture,
            image,
            format,
        )
    }
}

/// Keeps every pixel's own color, for NVENC to encode as 4:4:4.
fn upload_bgra_texture(
    context: &ID3D11DeviceContext,
    staging: &ID3D11Texture2D,
    destination: &ID3D11Texture2D,
    image: &RgbaFrame<'_>,
    format: PixelFormat,
) -> Result<()> {
    let row_bytes = image.width() as usize * 4;
    unsafe {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
            .context("cannot map BGRA staging texture for NVENC")?;
        let upload = MappedUpload { context, staging };
        let pitch = mapped.RowPitch as usize;
        let dst = mapped.pData as *mut u8;
        if dst.is_null() || pitch < row_bytes {
            bail!("BGRA staging texture has invalid row pitch");
        }
        for (y, row) in image.as_raw().chunks_exact(row_bytes).enumerate() {
            let out = dst.add(y * pitch);
            std::ptr::copy_nonoverlapping(row.as_ptr(), out, row_bytes);
            if format == PixelFormat::Rgba {
                for pixel in slice::from_raw_parts_mut(out, row_bytes).chunks_exact_mut(4) {
                    pixel.swap(0, 2);
                }
            }
        }
        drop(upload);
        context.CopyResource(destination, staging);
        context.Flush();
    }
    Ok(())
}

fn upload_nv12_texture(
    context: &ID3D11DeviceContext,
    staging: &ID3D11Texture2D,
    destination: &ID3D11Texture2D,
    image: &RgbaFrame<'_>,
    format: PixelFormat,
) -> Result<()> {
    let width = image.width();
    let height = image.height();
    let rows = height as usize + height as usize / 2;
    let row_bytes = width as usize;
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        staging.GetDesc(&mut desc);
        if desc.Width != width || desc.Height != height || desc.Format != DXGI_FORMAT_NV12 {
            bail!("invalid NV12 staging texture dimensions or format");
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
            .context("cannot map NV12 staging texture for NVENC")?;
        let upload = MappedUpload { context, staging };
        let pitch = mapped.RowPitch as usize;
        let dst = mapped.pData as *mut u8;
        if dst.is_null() || pitch < row_bytes {
            bail!("NV12 staging texture has invalid row pitch");
        }
        let total_bytes = pitch
            .checked_mul(rows)
            .filter(|&size| size <= isize::MAX as usize)
            .context("NV12 staging texture size overflows")?;
        // A fresh write mapping may contain uninitialized pixels and padding.
        // Initialize both planes before borrowing the allocation as bytes.
        dst.write_bytes(0, total_bytes);
        let dst_slice = slice::from_raw_parts_mut(dst, total_bytes);
        crate::nv12::pixels_to_nv12_strided(
            image.as_raw(),
            width,
            height,
            format,
            dst_slice,
            pitch,
        )?;
        drop(upload);
        context.CopyResource(destination, staging);
        context.Flush();
    }
    Ok(())
}

impl FrameEncoder for WindowsNvencEncoder {
    fn device_lost(&mut self) {
        self.gpu_retry.reset();
        self.session = None;
        self.force_keyframe = true;
    }

    fn force_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn recycle_output_buffer(&mut self, buf: Vec<u8>) {
        self.store_recycled_output(buf);
    }

    fn set_bitrate(&mut self, target_kbps: u32) -> Result<()> {
        self.bitrate_kbps = target_kbps;
        let Some(session) = self.session.as_ref() else {
            return Ok(());
        };
        let mut error = [0 as c_char; ERROR_BUFFER_LEN];
        let status = unsafe {
            nanoctl_win_nvenc_set_bitrate(
                session.handle.as_ptr(),
                target_kbps.saturating_mul(1_000).max(1),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status != 0 {
            // Fall back to reopening on the next frame if dynamic reconfig fails.
            tracing::debug!(
                codec = self.codec.label(),
                error = %c_error(&error),
                "NVENC dynamic bitrate update failed; reopening on next frame"
            );
            self.session = None;
        }
        Ok(())
    }

    fn encode(&mut self, image: &RgbaFrame<'_>) -> Result<EncodedFrame> {
        self.encode_format(image, PixelFormat::Rgba)
    }

    fn encode_format(
        &mut self,
        image: &RgbaFrame<'_>,
        format: PixelFormat,
    ) -> Result<EncodedFrame> {
        let width = image.width();
        let height = image.height();
        let needs_reopen = self
            .session
            .as_ref()
            .is_none_or(|s| s.width != width || s.height != height);
        if needs_reopen {
            let device = self
                .session
                .as_ref()
                .map(|s| s.encode_device.clone())
                .map_or_else(GpuDevice::create, Ok)?;
            self.open_session(device, None, width, height)?;
        }
        self.upload_cpu(image, format)?;
        self.encode_registered_surface(width, height)
    }

    fn supports_d3d11(&self) -> bool {
        true
    }

    fn encode_d3d11(
        &mut self,
        gpu: &GpuTexture,
        target_width: u32,
        target_height: u32,
    ) -> Result<Option<EncodedFrame>> {
        if !self.gpu_retry.cooled(Instant::now()) {
            return Ok(None);
        }
        let result = self.encode_gpu_frame(gpu, target_width, target_height);
        match &result {
            Ok(_) => self.gpu_retry.note_success(),
            // The caller handles device loss and falls back to CPU upload for
            // other errors. Avoid retrying an unsupported GPU path every frame.
            Err(_) => self.gpu_retry.note_failure(Instant::now()),
        }
        result.map(Some)
    }

    fn average_qp(&self) -> Option<u32> {
        let session = self.session.as_ref()?;
        Some(unsafe { nanoctl_win_nvenc_average_qp(session.handle.as_ptr()) })
    }

    fn buffered_frames(&self) -> usize {
        0
    }
}

impl WindowsNvencEncoder {
    fn encode_gpu_frame(
        &mut self,
        gpu: &GpuTexture,
        target_width: u32,
        target_height: u32,
    ) -> Result<EncodedFrame> {
        let capture_device = gpu.device().clone();
        capture_device.check_health()?;
        // The probe already opened NVENC on an independent device. Reuse it
        // when the dimensions match. Opening the shared texture below checks
        // compatibility before we associate the session with this capture.
        let needs_reopen = self.session.as_ref().is_none_or(|s| {
            s.width != target_width
                || s.height != target_height
                || s.capture_device
                    .as_ref()
                    .is_some_and(|dev| !Arc::ptr_eq(dev, &capture_device))
        });
        if needs_reopen {
            let encode_device = crate::windows_encode_state::isolated_gpu_device(
                &capture_device,
                gpu.is_shareable(),
                || capture_device.create_on_same_adapter(),
            )?;
            self.open_session(
                encode_device,
                Some(capture_device.clone()),
                target_width,
                target_height,
            )?;
        }
        let session = self
            .session
            .as_mut()
            .context("Windows NVENC session is unavailable")?;
        gpu.convert_on(
            &session.encode_device,
            &session.input_texture,
            (target_width, target_height),
            &session.input_view,
        )?;
        session.capture_device.get_or_insert(capture_device);
        self.encode_registered_surface(target_width, target_height)
    }
}

mod bench;
pub(crate) use bench::compare;

#[cfg(test)]
mod tests {
    use super::*;

    fn test_encoder_shell() -> WindowsNvencEncoder {
        WindowsNvencEncoder {
            codec: VideoCodec::Av1,
            options: SessionOptions::default(),
            h264_high: false,
            session: None,
            gpu_retry: GpuRetry::default(),
            bitrate_kbps: 20_000,
            max_fps: 120,
            latency_mode: LatencyMode::Balanced,
            timestamp: 0,
            force_keyframe: false,
            recycled_outputs: Vec::with_capacity(MAX_RECYCLED_OUTPUT_BUFFERS),
        }
    }

    #[test]
    fn nvenc_recycles_growing_keyframes_without_retaining_stale_bytes() {
        let mut enc = test_encoder_shell();
        let payload = vec![0x53; 3 * 1024 * 1024];
        enc.recycle_output_buffer(vec![0xab; MAX_RECYCLED_OUTPUT_CAPACITY / 2 + 1]);
        let mut frame = enc.take_output_buffer();
        copy_encoded_output(
            (&mut frame as *mut Vec<u8>).cast(),
            payload.as_ptr(),
            payload.len(),
        );
        assert_eq!(frame, payload);
        let allocation = frame.as_ptr();
        enc.recycle_output_buffer(frame);
        let mut next = enc.take_output_buffer();
        assert_eq!(next.as_ptr(), allocation);
        copy_encoded_output((&mut next as *mut Vec<u8>).cast(), payload.as_ptr(), 37);
        assert_eq!(next, payload[..37]);
        copy_encoded_output((&mut next as *mut Vec<u8>).cast(), std::ptr::null(), 0);
        assert!(next.is_empty());
    }

    #[test]
    fn nvenc_h264_and_hevc_encode_d3d11_cpu_and_reconfigure_bitrate() {
        if unsafe { nanoctl_win_nvenc_probe() } == 0 {
            return;
        }
        let gpu_dev = GpuDevice::create().expect("GpuDevice::create");
        let (w, h) = (1280u32, 720u32);
        let tex = GpuTexture::new(gpu_dev.clone(), w, h).expect("GpuTexture::new");
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let i = (y * w as usize + x) * 4;
                bgra[i] = ((x ^ y) & 0xff) as u8;
                bgra[i + 1] = ((x * 3) & 0xff) as u8;
                bgra[i + 2] = ((y * 5) & 0xff) as u8;
                bgra[i + 3] = 255;
            }
        }
        let source = gpu_dev
            .create_texture(
                w,
                h,
                windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                0,
            )
            .unwrap();
        {
            let _g = gpu_dev.lock_context();
            unsafe {
                gpu_dev.context().UpdateSubresource(
                    &source,
                    0,
                    None,
                    bgra.as_ptr().cast(),
                    w * 4,
                    0,
                );
                gpu_dev.context().Flush();
            }
        }

        tex.copy_from(&source, &[]).unwrap();
        for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            let mut enc = WindowsNvencEncoder::with_codec(
                codec,
                true,
                8_000,
                60,
                LatencyMode::Responsiveness,
                (w, h),
                false,
            )
            .expect("WindowsNvencEncoder::with_codec");
            let probe_device = enc.session.as_ref().unwrap().encode_device.clone();
            let first = enc.encode_d3d11(&tex, w, h).unwrap().unwrap();
            assert!(Arc::ptr_eq(
                &probe_device,
                &enc.session.as_ref().unwrap().encode_device
            ));
            assert!(!first.bytes.is_empty());
            assert!(
                crate::codec::is_coded_keyframe(codec, &first.bytes),
                "{codec:?} first frame must be a keyframe"
            );
            assert!(
                crate::codec::has_parameter_sets(codec, &first.bytes),
                "{codec:?} first frame must contain parameter sets"
            );

            enc.set_bitrate(12_000).unwrap();
            let second = enc.encode_d3d11(&tex, w, h).unwrap().unwrap();
            assert!(!second.bytes.is_empty());

            enc.force_keyframe();
            let forced = enc.encode_d3d11(&tex, w, h).unwrap().unwrap();
            assert!(crate::codec::is_coded_keyframe(codec, &forced.bytes));
            assert!(crate::codec::has_parameter_sets(codec, &forced.bytes));

            let cpu_view = RgbaFrame::from_raw(w, h, &bgra).unwrap();
            let cpu_frame = enc.encode_format(&cpu_view, PixelFormat::Bgra).unwrap();
            assert!(!cpu_frame.bytes.is_empty());
        }
    }
}
