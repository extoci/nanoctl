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

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::core::Interface;

use crate::codec::VideoCodec;
use crate::config::LatencyMode;
use crate::media::{EncodedFrame, FrameEncoder, PixelFormat, RgbaFrame};
use crate::windows_gpu::{CachedOutputView, GpuDevice, GpuTexture};

const ERROR_BUFFER_LEN: usize = 256;

unsafe extern "C" {
    fn nanoctl_win_nvenc_probe() -> c_int;
    fn nanoctl_win_nvenc_open(
        d3d11_device: *mut c_void,
        d3d11_nv12_texture: *mut c_void,
        codec: u32,
        h264_high: u32,
        width: u32,
        height: u32,
        bitrate: u32,
        fps: u32,
        quality: u32,
        error: *mut c_char,
        len: usize,
    ) -> *mut c_void;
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
        is_idr_out: *mut c_int,
        error: *mut c_char,
        len: usize,
    ) -> c_int;
}

extern "C" fn copy_encoded_output(user: *mut c_void, data: *const u8, len: usize) {
    let output = unsafe { &mut *(user as *mut Vec<u8>) };
    output.clear();
    if !data.is_null() && len > 0 {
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

struct NvencSession {
    handle: NonNull<c_void>,
    // Keep the registered D3D11 NV12 texture and owning device alive until
    // `nanoctl_win_nvenc_close` finishes unregistering and destroying the session.
    nv12_texture: ID3D11Texture2D,
    nv12_output_view: CachedOutputView,
    cpu_staging_nv12: Option<ID3D11Texture2D>,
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

pub struct WindowsNvencEncoder {
    codec: VideoCodec,
    h264_high: bool,
    session: Option<NvencSession>,
    bitrate_kbps: u32,
    max_fps: u16,
    latency_mode: LatencyMode,
    timestamp: u64,
    force_keyframe: bool,
    last_frame_is_keyframe: Option<bool>,
    nv12_scratch: Vec<u8>,
}

impl WindowsNvencEncoder {
    pub fn with_codec(
        codec: VideoCodec,
        h264_high: bool,
        bitrate_kbps: u32,
        max_fps: u16,
        latency_mode: LatencyMode,
        (probe_width, probe_height): (u32, u32),
    ) -> Result<Self> {
        if unsafe { nanoctl_win_nvenc_probe() } == 0 {
            bail!("nvEncodeAPI64.dll (>= 12.1) is not available on this host");
        }
        let mut encoder = Self {
            codec,
            h264_high,
            session: None,
            bitrate_kbps,
            max_fps,
            latency_mode,
            timestamp: 0,
            force_keyframe: false,
            last_frame_is_keyframe: None,
            nv12_scratch: Vec::new(),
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
        let nv12_texture = encode_device.create_texture(
            width,
            height,
            DXGI_FORMAT_NV12,
            D3D11_BIND_RENDER_TARGET.0 as u32,
        )?;
        let mut error = [0 as c_char; ERROR_BUFFER_LEN];
        let handle = unsafe {
            nanoctl_win_nvenc_open(
                encode_device.device().as_raw(),
                nv12_texture.as_raw(),
                codec_id(self.codec),
                u32::from(self.h264_high),
                width,
                height,
                self.bitrate_kbps.saturating_mul(1_000).max(1),
                u32::from(self.max_fps.max(1)),
                quality_level(self.latency_mode),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let handle = NonNull::new(handle).ok_or_else(|| anyhow!("{}", c_error(&error)))?;
        self.session = Some(NvencSession {
            handle,
            nv12_texture,
            nv12_output_view: Mutex::new(None),
            cpu_staging_nv12: None,
            encode_device,
            capture_device,
            width,
            height,
        });
        self.force_keyframe = true;
        Ok(())
    }

    fn encode_registered_surface(&mut self, width: u32, height: u32) -> Result<EncodedFrame> {
        self.last_frame_is_keyframe = None;
        let session = self
            .session
            .as_ref()
            .context("Windows NVENC session is not initialized")?;
        let mut bytes = Vec::new();
        let mut is_idr: c_int = 0;
        let mut error = [0 as c_char; ERROR_BUFFER_LEN];
        let status = unsafe {
            nanoctl_win_nvenc_encode(
                session.handle.as_ptr(),
                self.timestamp,
                c_int::from(self.force_keyframe),
                copy_encoded_output,
                (&mut bytes as *mut Vec<u8>).cast(),
                &mut is_idr,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if status != 0 {
            bail!("{}", c_error(&error));
        }
        self.timestamp = self.timestamp.wrapping_add(1);
        self.force_keyframe = false;
        // Delta frames (99%+ of frames) are guaranteed non-keyframes directly from
        // NVENC's lock.pictureType, skipping bitstream scanning in media.rs. On IDRs,
        // return None so media.rs still verifies in-band sequence headers / SPS+PPS.
        self.last_frame_is_keyframe = (is_idr == 0).then_some(false);
        Ok(EncodedFrame {
            bytes,
            width,
            height,
        })
    }

    fn upload_cpu_nv12(&mut self, width: u32, height: u32) -> Result<()> {
        let session = self
            .session
            .as_mut()
            .context("Windows NVENC session is not initialized")?;
        let staging = match session.cpu_staging_nv12.as_ref() {
            Some(tex) => tex.clone(),
            None => {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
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
                        .context("cannot allocate NV12 staging texture for NVENC CPU upload")?;
                }
                let created =
                    created.context("NV12 staging texture creation returned no texture")?;
                session.cpu_staging_nv12 = Some(created.clone());
                created
            }
        };
        let rows = height as usize + height as usize / 2;
        let row_bytes = width as usize;
        let _guard = session.encode_device.lock_context();
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            session
                .encode_device
                .context()
                .Map(&staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                .context("cannot map NV12 staging texture for NVENC")?;
            let pitch = mapped.RowPitch as usize;
            let dst = mapped.pData as *mut u8;
            if dst.is_null() || pitch < row_bytes {
                session.encode_device.context().Unmap(&staging, 0);
                bail!("NV12 staging texture has invalid row pitch");
            }
            if pitch == row_bytes {
                std::ptr::copy_nonoverlapping(self.nv12_scratch.as_ptr(), dst, row_bytes * rows);
            } else {
                for row in 0..rows {
                    std::ptr::copy_nonoverlapping(
                        self.nv12_scratch.as_ptr().add(row * row_bytes),
                        dst.add(row * pitch),
                        row_bytes,
                    );
                }
            }
            session.encode_device.context().Unmap(&staging, 0);
            session
                .encode_device
                .context()
                .CopyResource(&session.nv12_texture, &staging);
            session.encode_device.context().Flush();
        }
        Ok(())
    }
}

impl FrameEncoder for WindowsNvencEncoder {
    fn device_lost(&mut self) {
        self.session = None;
        self.force_keyframe = true;
        self.last_frame_is_keyframe = None;
    }

    fn force_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn last_frame_is_keyframe(&self) -> Option<bool> {
        self.last_frame_is_keyframe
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
        let nv12_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(3))
            .map(|n| n / 2)
            .context("NV12 frame dimensions overflow")?;
        if self.nv12_scratch.len() != nv12_len {
            self.nv12_scratch.resize(nv12_len, 0);
        }
        crate::nv12::pixels_to_nv12_slice(
            image.as_raw(),
            width,
            height,
            format,
            &mut self.nv12_scratch,
        )?;
        self.upload_cpu_nv12(width, height)?;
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
        let capture_device = gpu.device().clone();
        capture_device.check_health()?;
        let needs_reopen = self.session.as_ref().is_none_or(|s| {
            s.width != target_width
                || s.height != target_height
                || s.capture_device
                    .as_ref()
                    .is_none_or(|dev| !Arc::ptr_eq(dev, &capture_device))
        });
        if needs_reopen {
            let encode_device = crate::windows_encode_state::isolated_gpu_device(
                &capture_device,
                gpu.is_shareable(),
                || capture_device.create_on_same_adapter(),
            )?;
            self.open_session(
                encode_device,
                Some(capture_device),
                target_width,
                target_height,
            )?;
        }
        let session = self
            .session
            .as_ref()
            .context("Windows NVENC session is unavailable")?;
        gpu.convert_to_nv12_on(
            &session.encode_device,
            &session.nv12_texture,
            (target_width, target_height),
            &session.nv12_output_view,
        )?;
        Ok(Some(
            self.encode_registered_surface(target_width, target_height)?,
        ))
    }

    fn buffered_frames(&self) -> usize {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        {
            let _g = gpu_dev.lock_context();
            unsafe {
                gpu_dev.context().UpdateSubresource(
                    tex.texture(),
                    0,
                    None,
                    bgra.as_ptr().cast(),
                    w * 4,
                    0,
                );
                gpu_dev.context().Flush();
            }
        }

        for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            let mut enc = WindowsNvencEncoder::with_codec(
                codec,
                true,
                8_000,
                60,
                LatencyMode::Responsiveness,
                (w, h),
            )
            .expect("WindowsNvencEncoder::with_codec");
            let first = enc.encode_d3d11(&tex, w, h).unwrap().unwrap();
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
