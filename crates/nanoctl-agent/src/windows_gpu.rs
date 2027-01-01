//! Shared D3D11 device helpers for GPU-resident Windows capture and encode input.
//!
//! Desktop Duplication returns textures whose lifetime is owned by the duplication session.
//! The capture thread copies each frame into an independently owned texture on the same
//! device; downstream consumers can then either encode it on the GPU or explicitly read it
//! back for a CPU fallback. All immediate-context work is serialized because capture and
//! encoder workers run on different threads.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{HANDLE, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, IDXGIDevice,
    IDXGIDevice1, IDXGIKeyedMutex, IDXGIResource,
};
use windows::core::Interface;

const MAX_GPU_FRAME_TEXTURES: usize = 4;

/// Bounded retry backoff for transient GPU resource failures. Capture texture
/// allocation and zero-copy encode input can fail for reasons that clear on
/// their own — video-memory pressure, a copy-engine hiccup, a driver recovering
/// from a desktop composition change — so neither path may permanently degrade
/// to CPU readback on a single error. Each failed retry rebuilds encoder
/// state, so the interval must still protect the hot path from a genuinely
/// incompatible driver: 1s, 2s, 4s, ... capped at one minute.
pub fn gpu_retry_backoff(failures: u32) -> std::time::Duration {
    std::time::Duration::from_secs(1u64 << failures.min(6)).min(std::time::Duration::from_secs(60))
}

/// Shared retry state for GPU capture-copy and zero-copy encode input. A
/// failure schedules a bounded backoff instead of permanently disabling the
/// GPU path; a success or a device rebuild clears the slate.
#[derive(Default)]
pub struct GpuRetry {
    failures: u32,
    retry_at: Option<std::time::Instant>,
}

impl GpuRetry {
    /// Whether a GPU attempt is allowed at `now`. The first failure is free
    /// (no backoff armed yet); later attempts wait out the cooldown.
    pub fn cooled(&self, now: std::time::Instant) -> bool {
        self.retry_at.is_none_or(|retry_at| now >= retry_at)
    }

    /// Marks the start of an attempt so a concurrent cooldown does not count
    /// as a skipped probe.
    pub fn note_attempt(&mut self) {
        self.retry_at = None;
    }

    pub fn note_success(&mut self) {
        self.failures = 0;
        self.retry_at = None;
    }

    pub fn note_failure(&mut self, now: std::time::Instant) {
        self.retry_at = Some(now + gpu_retry_backoff(self.failures));
        self.failures = self.failures.saturating_add(1);
    }

    /// A device rebuild invalidates the conditions that produced earlier
    /// failures, so the replacement retries immediately.
    pub fn reset(&mut self) {
        self.failures = 0;
        self.retry_at = None;
    }

    #[cfg(test)]
    pub fn failures(&self) -> u32 {
        self.failures
    }
}

/// A short pool shortage keeps the current transform and its queued output.
/// A driver that retains every surface must eventually use bounded CPU recovery.
#[derive(Default)]
pub struct GpuPoolPressure {
    since: Option<std::time::Instant>,
}

impl GpuPoolPressure {
    pub fn can_wait(&mut self, now: std::time::Instant) -> bool {
        let since = *self.since.get_or_insert(now);
        now.saturating_duration_since(since) < std::time::Duration::from_millis(500)
    }

    pub fn reset(&mut self) {
        self.since = None;
    }
}

static NEXT_VP_GENERATION: AtomicU64 = AtomicU64::new(1);

pub type CachedInputView = Mutex<Option<(usize, u64, ID3D11VideoProcessorInputView)>>;
pub type CachedOutputView = Mutex<Option<(usize, u64, ID3D11VideoProcessorOutputView)>>;

struct CachedVideoProcessor {
    generation: u64,
    input_width: u32,
    input_height: u32,
    output_width: u32,
    output_height: u32,
    output_format: DXGI_FORMAT,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

struct CachedStagingTexture {
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    texture: ID3D11Texture2D,
}

pub struct GpuDevice {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    context_lock: Mutex<()>,
    video_processor: Mutex<Option<CachedVideoProcessor>>,
    readback_staging: Mutex<Option<CachedStagingTexture>>,
}

impl GpuDevice {
    fn from_device_and_context(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
    ) -> Result<Arc<Self>> {
        unsafe {
            let multithread = context
                .cast::<ID3D11Multithread>()
                .context("D3D11 immediate context has no multithread protection")?;
            // This call returns the previous setting, not a success flag.
            let _ = multithread.SetMultithreadProtected(true);
            if !multithread.GetMultithreadProtected().as_bool() {
                bail!("D3D11 immediate context multithread protection is disabled");
            }
            // Cap queued GPU frames to 1 (default is 3) and raise this device's
            // priority within the process. Work can still wait behind a busy
            // game unless `GpuPriorityGuard` also raises the process class.
            // `SetGPUThreadPriority(7)` requires elevation/service privileges;
            // fall back cleanly to lower positive priorities if unprivileged.
            if let Ok(dxgi_device1) = device.cast::<IDXGIDevice1>() {
                let _ = dxgi_device1.SetMaximumFrameLatency(1);
            }
            if let Ok(dxgi_device) = device.cast::<IDXGIDevice>() {
                for priority in [7, 5, 1] {
                    if dxgi_device.SetGPUThreadPriority(priority).is_ok() {
                        break;
                    }
                }
            }
            let video_device = device
                .cast::<ID3D11VideoDevice>()
                .context("D3D11 device does not expose video processing")?;
            let video_context = context
                .cast::<ID3D11VideoContext>()
                .context("D3D11 context does not expose video processing")?;
            Ok(Arc::new(Self {
                device,
                context,
                video_device,
                video_context,
                context_lock: Mutex::new(()),
                video_processor: Mutex::new(None),
                readback_staging: Mutex::new(None),
            }))
        }
    }

    pub fn create() -> Result<Arc<Self>> {
        unsafe {
            for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
                let mut device = None;
                let mut context = None;
                if let Ok(()) = D3D11CreateDevice(
                    None,
                    driver,
                    windows::Win32::Foundation::HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                ) && let (Some(device), Some(context)) = (device, context)
                {
                    return Self::from_device_and_context(device, context);
                }
            }
        }
        bail!("D3D11CreateDevice failed for hardware and WARP drivers")
    }

    /// Creates an independent D3D11 device on the same DXGI adapter so the
    /// hardware MFT and VideoProcessorBlt never contend with Desktop Duplication's
    /// `AcquireNextFrame` lock on the capture device.
    pub fn create_on_same_adapter(&self) -> Result<Arc<Self>> {
        unsafe {
            let dxgi_device: IDXGIDevice = self
                .device
                .cast()
                .context("D3D11 capture device does not expose IDXGIDevice")?;
            let adapter = dxgi_device
                .GetAdapter()
                .context("cannot query DXGI adapter for capture device")?;
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("cannot create encoder D3D11 device on capture adapter")?;
            let (Some(device), Some(context)) = (device, context) else {
                bail!("encoder D3D11CreateDevice returned no device");
            };
            Self::from_device_and_context(device, context)
        }
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    fn device_id(&self) -> usize {
        self.device.as_raw() as usize
    }

    pub fn check_health(&self) -> Result<()> {
        unsafe { self.device.GetDeviceRemovedReason() }.context("D3D11 device is unavailable")
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub fn lock_context(&self) -> MutexGuard<'_, ()> {
        self.context_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn create_texture(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        bind_flags: u32,
    ) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind_flags,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .context("D3D11 texture creation failed")?;
        }
        texture.context("D3D11 texture creation returned no texture")
    }

    fn create_shared_texture(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        bind_flags: u32,
    ) -> Result<(ID3D11Texture2D, Option<usize>)> {
        let shared_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind_flags,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
        };
        let mut texture = None;
        if unsafe {
            self.device
                .CreateTexture2D(&shared_desc, None, Some(&mut texture))
        }
        .is_ok()
            && let Some(texture) = texture
        {
            let handle = texture
                .cast::<IDXGIResource>()
                .ok()
                .and_then(|res| unsafe { res.GetSharedHandle().ok() })
                .filter(|handle| !handle.is_invalid())
                .map(|handle| handle.0 as usize);
            if handle.is_some() {
                return Ok((texture, handle));
            }
        }
        let texture = self.create_texture(width, height, format, bind_flags)?;
        Ok((texture, None))
    }

    fn open_shared_texture(&self, handle: usize) -> Result<ID3D11Texture2D> {
        let mut texture: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .OpenSharedResource(HANDLE(handle as *mut _), &mut texture)
                .context("cannot open shared capture texture on encoder D3D11 device")?;
        }
        texture.context("OpenSharedResource returned no texture")
    }

    fn copy_texture(
        &self,
        destination: &ID3D11Texture2D,
        source: &ID3D11Texture2D,
        regions: &[D3D11_BOX],
    ) {
        let _guard = self.lock_context();
        unsafe {
            if regions.is_empty() {
                self.context.CopyResource(destination, source);
            }
            for region in regions {
                self.context.CopySubresourceRegion(
                    destination,
                    0,
                    region.left,
                    region.top,
                    0,
                    source,
                    0,
                    Some(region),
                );
            }
            self.context.Flush();
        }
    }

    fn video_processor_for(
        &self,
        input_width: u32,
        input_height: u32,
        output_width: u32,
        output_height: u32,
        output_format: DXGI_FORMAT,
    ) -> Result<(u64, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)> {
        let mut cache = self
            .video_processor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = cache.as_ref()
            && cached.input_width == input_width
            && cached.input_height == input_height
            && cached.output_width == output_width
            && cached.output_height == output_height
            && cached.output_format == output_format
        {
            return Ok((
                cached.generation,
                cached.enumerator.clone(),
                cached.processor.clone(),
            ));
        }
        let mut content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: input_width,
            InputHeight: input_height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: output_width,
            OutputHeight: output_height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = unsafe {
            self.video_device
                .CreateVideoProcessorEnumerator(&content)
                .or_else(|_| {
                    content.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
                    self.video_device.CreateVideoProcessorEnumerator(&content)
                })
                .context("cannot create a D3D11 video processor enumerator")?
        };
        let input_caps = unsafe {
            enumerator
                .CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM)
                .context("cannot query D3D11 BGRA video input support")?
        };
        let output_caps = unsafe {
            enumerator
                .CheckVideoProcessorFormat(output_format)
                .context("cannot query D3D11 video output support")?
        };
        if input_caps & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 == 0
            || output_caps & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0
        {
            bail!("D3D11 video processor does not support this conversion from BGRA");
        }
        let processor = unsafe {
            self.video_device
                .CreateVideoProcessor(&enumerator, 0)
                .context("cannot create a D3D11 video processor")?
        };
        let input_rect = RECT {
            left: 0,
            top: 0,
            right: input_width as i32,
            bottom: input_height as i32,
        };
        let output_rect = RECT {
            left: 0,
            top: 0,
            right: output_width as i32,
            bottom: output_height as i32,
        };
        // Bitfield layout documented by D3D11_VIDEO_PROCESSOR_COLOR_SPACE:
        // bit 2 clear = BT.601, bits 4..5 = nominal range (1 limited, 2 full).
        let input_color = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 };
        // For BGRA output, bit 1 clear = full-range RGB.
        let output_color = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: if output_format == DXGI_FORMAT_NV12 {
                1 << 4
            } else {
                0
            },
        };
        {
            let _guard = self.lock_context();
            unsafe {
                self.video_context
                    .VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
                self.video_context
                    .VideoProcessorSetStreamColorSpace(&processor, 0, &input_color);
                self.video_context
                    .VideoProcessorSetOutputColorSpace(&processor, &output_color);
                self.video_context.VideoProcessorSetStreamSourceRect(
                    &processor,
                    0,
                    true,
                    Some(&input_rect),
                );
                self.video_context.VideoProcessorSetStreamDestRect(
                    &processor,
                    0,
                    true,
                    Some(&output_rect),
                );
                self.video_context.VideoProcessorSetOutputTargetRect(
                    &processor,
                    true,
                    Some(&output_rect),
                );
            }
        }
        let generation = NEXT_VP_GENERATION.fetch_add(1, Ordering::Relaxed);
        *cache = Some(CachedVideoProcessor {
            generation,
            input_width,
            input_height,
            output_width,
            output_height,
            output_format,
            enumerator: enumerator.clone(),
            processor: processor.clone(),
        });
        Ok((generation, enumerator, processor))
    }

    fn create_input_view(
        &self,
        input: &ID3D11Texture2D,
        enumerator: &ID3D11VideoProcessorEnumerator,
    ) -> Result<ID3D11VideoProcessorInputView> {
        let input_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                input,
                enumerator,
                &input_view_desc,
                Some(&mut input_view),
            )?;
        }
        input_view.context("D3D11 input view creation returned no view")
    }

    fn create_output_view(
        &self,
        output: &ID3D11Texture2D,
        enumerator: &ID3D11VideoProcessorEnumerator,
    ) -> Result<ID3D11VideoProcessorOutputView> {
        let output_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view = None;
        unsafe {
            self.video_device.CreateVideoProcessorOutputView(
                output,
                enumerator,
                &output_view_desc,
                Some(&mut output_view),
            )?;
        }
        output_view.context("D3D11 output view creation returned no view")
    }

    fn blt_with_views(
        &self,
        processor: &ID3D11VideoProcessor,
        input_view: ID3D11VideoProcessorInputView,
        output_view: &ID3D11VideoProcessorOutputView,
    ) -> Result<()> {
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        };
        let _guard = self.lock_context();
        unsafe {
            let result = self.video_context.VideoProcessorBlt(
                processor,
                output_view,
                0,
                std::slice::from_ref(&stream),
            );
            let _input_view = ManuallyDrop::take(&mut stream.pInputSurface);
            result.context("D3D11 color conversion failed")?;
            // Flush queued video-processor work so an asynchronous hardware MFT
            // reading this NV12 surface sees the converted frame immediately.
            self.context.Flush();
        }
        Ok(())
    }

    /// Converts a full-range BGRA texture to limited-range BT.601 NV12, or scales it
    /// and keeps it BGRA, on the GPU, reusing cached video-processor views keyed by device and
    /// processor generation.
    pub fn convert_bgra_cached(
        &self,
        input: &ID3D11Texture2D,
        (input_width, input_height): (u32, u32),
        input_view_cache: &CachedInputView,
        output: &ID3D11Texture2D,
        (output_width, output_height): (u32, u32),
        output_view_cache: &CachedOutputView,
    ) -> Result<()> {
        let output_format = texture_format(output);
        let (generation, enumerator, processor) = self.video_processor_for(
            input_width,
            input_height,
            output_width,
            output_height,
            output_format,
        )?;
        let device_id = self.device_id();
        let input_view = {
            let mut slot = input_view_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((cached_dev, cached_gen, view)) = slot.as_ref()
                && *cached_dev == device_id
                && *cached_gen == generation
            {
                view.clone()
            } else {
                let view = self.create_input_view(input, &enumerator)?;
                *slot = Some((device_id, generation, view.clone()));
                view
            }
        };
        let output_view = {
            let mut slot = output_view_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((cached_dev, cached_gen, view)) = slot.as_ref()
                && *cached_dev == device_id
                && *cached_gen == generation
            {
                view.clone()
            } else {
                let view = self.create_output_view(output, &enumerator)?;
                *slot = Some((device_id, generation, view.clone()));
                view
            }
        };
        self.blt_with_views(&processor, input_view, &output_view)
    }

    /// Converts a full-range BGRA texture to limited-range BT.601 NV12 on the GPU,
    /// matching the software fallback conversion in `nv12.rs`. Scaling is performed
    /// when the output dimensions differ from the input dimensions.
    #[cfg(test)]
    pub fn convert_bgra_to_nv12(
        &self,
        input: &ID3D11Texture2D,
        output: &ID3D11Texture2D,
    ) -> Result<()> {
        let mut input_desc = D3D11_TEXTURE2D_DESC::default();
        let mut output_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            input.GetDesc(&mut input_desc);
            output.GetDesc(&mut output_desc);
        }
        if input_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            bail!("GPU input texture is not BGRA");
        }
        if output_desc.Format != DXGI_FORMAT_NV12 {
            bail!("GPU output texture is not NV12");
        }
        let (_, enumerator, processor) = self.video_processor_for(
            input_desc.Width,
            input_desc.Height,
            output_desc.Width,
            output_desc.Height,
            output_desc.Format,
        )?;
        let input_view = self.create_input_view(input, &enumerator)?;
        let output_view = self.create_output_view(output, &enumerator)?;
        self.blt_with_views(&processor, input_view, &output_view)
    }

    /// Reads a BGRA or NV12 texture into tightly packed CPU memory. This is the
    /// deliberate compatibility fallback; production GPU-direct encode paths do
    /// not call it.
    pub fn read_texture(&self, texture: &ID3D11Texture2D) -> Result<Vec<u8>> {
        self.check_health()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            texture.GetDesc(&mut desc);
        }
        let (row_bytes, rows) = match desc.Format {
            DXGI_FORMAT_B8G8R8A8_UNORM => (desc.Width as usize * 4, desc.Height as usize),
            DXGI_FORMAT_NV12 => (
                desc.Width as usize,
                desc.Height as usize + desc.Height as usize / 2,
            ),
            format => bail!("unsupported GPU readback format {format:?}"),
        };
        let total_bytes = row_bytes
            .checked_mul(rows)
            .context("GPU readback dimensions overflow")?;
        let _guard = self.lock_context();
        let mut staging_cache = self
            .readback_staging
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let staging = if let Some(cached) = staging_cache.as_ref()
            && cached.width == desc.Width
            && cached.height == desc.Height
            && cached.format == desc.Format
        {
            cached.texture.clone()
        } else {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..desc
            };
            let mut created = None;
            unsafe {
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut created))
                    .context("cannot allocate a GPU readback texture")?;
            }
            let created = created.context("GPU readback texture creation returned no texture")?;
            *staging_cache = Some(CachedStagingTexture {
                width: desc.Width,
                height: desc.Height,
                format: desc.Format,
                texture: created.clone(),
            });
            created
        };
        unsafe {
            self.context.CopyResource(&staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("cannot map GPU readback texture")?;
            let source = mapped.pData as *const u8;
            let pitch = mapped.RowPitch as usize;
            if source.is_null() || pitch < row_bytes {
                self.context.Unmap(&staging, 0);
                bail!("GPU readback texture has an invalid row pitch");
            }
            let mut output = Vec::<u8>::with_capacity(total_bytes);
            let dst = output.as_mut_ptr();
            if pitch == row_bytes {
                std::ptr::copy_nonoverlapping(source, dst, total_bytes);
            } else {
                for row in 0..rows {
                    std::ptr::copy_nonoverlapping(
                        source.add(row * pitch),
                        dst.add(row * row_bytes),
                        row_bytes,
                    );
                }
            }
            output.set_len(total_bytes);
            self.context.Unmap(&staging, 0);
            self.check_health()?;
            Ok(output)
        }
    }
}

/// A lost device can cause an MFT to return a generic failure instead of DXGI's
/// original HRESULT. Check the error chain even after capture switches to CPU
/// input, and check the capture device itself when one is available.
pub fn is_device_lost(error: &anyhow::Error, device: Option<&GpuDevice>) -> bool {
    let is_loss = |error: &windows::core::Error| {
        matches!(
            error.code(),
            DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET | DXGI_ERROR_DEVICE_HUNG
        )
    };
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<windows::core::Error>())
        .any(is_loss)
        || device.is_some_and(|device| {
            unsafe { device.device.GetDeviceRemovedReason() }
                .as_ref()
                .is_err_and(is_loss)
        })
}

/// The pool holds the only application reference when this returns true.
/// DXGI media buffers retain the texture, so samples, separately retained buffers,
/// and textures obtained by the MFT all prevent reuse. Check before cloning.
pub fn texture_is_unshared(texture: &ID3D11Texture2D) -> bool {
    // SAFETY: balance this temporary reference without releasing the pool's owner.
    // With no external owner there is no other thread that can acquire a reference.
    unsafe {
        let unknown = &texture.vtable().base__.base__.base__;
        let references = (unknown.AddRef)(texture.as_raw());
        (unknown.Release)(texture.as_raw());
        references == 2
    }
}

#[derive(Debug)]
pub(crate) struct TextureUnavailable(windows::core::HRESULT);

impl std::fmt::Display for TextureUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DXGI texture acquisition failed: {:?}", self.0)
    }
}

impl std::error::Error for TextureUnavailable {}

pub struct GpuTexture {
    // Drop views and cross-device handles before the owning capture texture and device.
    input_view: CachedInputView,
    opened_on_encoder: Mutex<Option<(usize, ID3D11Texture2D)>>,
    shared_handle: Option<usize>,
    texture: ID3D11Texture2D,
    device: Arc<GpuDevice>,
    width: u32,
    height: u32,
}

impl GpuTexture {
    pub fn new(device: Arc<GpuDevice>, width: u32, height: u32) -> Result<Arc<Self>> {
        let (texture, shared_handle) = device.create_shared_texture(
            width,
            height,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_RENDER_TARGET.0 as u32,
        )?;
        Ok(Arc::new(Self {
            input_view: Mutex::new(None),
            opened_on_encoder: Mutex::new(None),
            shared_handle,
            texture,
            device,
            width,
            height,
        }))
    }

    pub fn device(&self) -> &Arc<GpuDevice> {
        &self.device
    }

    // Flush submits commands but does not wait for a different device to see
    // the pixels. Use the mutex on the device-local view for every access.
    // Key zero allows repeated reads, skipped frames and pool reuse in any order.
    fn with_access<T>(
        &self,
        texture: &ID3D11Texture2D,
        work: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        if !self.is_shareable() {
            return work();
        }
        let mutex = texture.cast::<IDXGIKeyedMutex>()?;
        // AcquireSync can return positive WAIT_TIMEOUT or WAIT_ABANDONED.
        // The generated Result wrapper treats both as success. Only S_OK owns it.
        // Bound contention to about one refresh at 60 Hz.
        const WAIT_MS: u32 = 16;
        let status = unsafe { (mutex.vtable().AcquireSync)(mutex.as_raw(), 0, WAIT_MS) };
        status.ok().context("cannot acquire DXGI capture texture")?;
        if status != windows::Win32::Foundation::S_OK {
            return Err(TextureUnavailable(status).into());
        }
        let result = work();
        unsafe { mutex.ReleaseSync(0) }.context("cannot release DXGI capture texture")?;
        result
    }

    pub fn copy_from(&self, source: &ID3D11Texture2D, regions: &[D3D11_BOX]) -> Result<()> {
        self.with_access(&self.texture, || {
            self.device.copy_texture(&self.texture, source, regions);
            Ok(())
        })
    }

    pub fn read_pixels(&self) -> Result<Vec<u8>> {
        self.with_access(&self.texture, || self.device.read_texture(&self.texture))
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn is_shareable(&self) -> bool {
        self.shared_handle.is_some()
    }

    fn texture_for_device(&self, target: &GpuDevice) -> Result<ID3D11Texture2D> {
        // Keep this check at the conversion boundary too. Native encoder work
        // must never take capture's immediate-context lock, even if a future
        // caller accidentally passes the capture device as its conversion target.
        anyhow::ensure!(
            target.device_id() != self.device.device_id(),
            "GPU encoder conversion requires an independent D3D11 device"
        );
        let handle = self
            .shared_handle
            .context("capture texture does not expose a DXGI shared handle")?;
        let target_id = target.device_id();
        let mut cache = self
            .opened_on_encoder
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((cached_id, texture)) = cache.as_ref()
            && *cached_id == target_id
        {
            return Ok(texture.clone());
        }
        let opened = target.open_shared_texture(handle)?;
        *cache = Some((target_id, opened.clone()));
        Ok(opened)
    }

    /// Converts this shared capture texture to NV12, or copies it as BGRA, on an independent same-adapter
    /// encoder device, reusing cached video-processor views.
    pub fn convert_on(
        &self,
        target: &GpuDevice,
        output: &ID3D11Texture2D,
        output_dims: (u32, u32),
        output_view_cache: &CachedOutputView,
    ) -> Result<()> {
        let input = self.texture_for_device(target)?;
        self.with_access(&input, || {
            if texture_format(output) == DXGI_FORMAT_B8G8R8A8_UNORM
                && output_dims == (self.width, self.height)
            {
                target.copy_texture(output, &input, &[]);
                return Ok(());
            }
            target.convert_bgra_cached(
                &input,
                (self.width, self.height),
                &self.input_view,
                output,
                output_dims,
                output_view_cache,
            )
        })
    }
}

fn texture_format(texture: &ID3D11Texture2D) -> DXGI_FORMAT {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    desc.Format
}

pub fn gpu_texture_capacity() -> usize {
    MAX_GPU_FRAME_TEXTURES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_encoder_cannot_open_input_on_the_capture_context() {
        let Ok(device) = GpuDevice::create() else {
            return;
        };
        let frame = GpuTexture::new(device.clone(), 64, 64).unwrap();
        // The conversion entry must reject this target before any context use.
        let _capture_context = device.lock_context();
        let error = frame.texture_for_device(&device).unwrap_err();
        assert!(error.to_string().contains("independent D3D11 device"));
    }

    #[test]
    fn constant_bgra_to_nv12_matches_software_conversion_on_warp() {
        let Ok(device) = GpuDevice::create() else {
            return;
        };
        let width = 64;
        let height = 64;
        let input = match device.create_texture(
            width,
            height,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_RENDER_TARGET.0 as u32,
        ) {
            Ok(texture) => texture,
            Err(_) => return,
        };
        let output = match device.create_texture(
            width,
            height,
            DXGI_FORMAT_NV12,
            D3D11_BIND_RENDER_TARGET.0 as u32,
        ) {
            Ok(texture) => texture,
            Err(_) => return,
        };
        // Fill through a staging texture because default textures are not CPU writable.
        let bgra = vec![[32_u8, 96, 160, 255]; (width * height) as usize]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let mut upload_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { input.GetDesc(&mut upload_desc) };
        upload_desc.Usage = D3D11_USAGE_STAGING;
        upload_desc.BindFlags = 0;
        upload_desc.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE.0 as u32;
        let mut upload = None;
        unsafe {
            device
                .device()
                .CreateTexture2D(&upload_desc, None, Some(&mut upload))
                .unwrap();
        }
        let upload = upload.unwrap();
        {
            let _guard = device.lock_context();
            unsafe {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                device
                    .context
                    .Map(&upload, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                    .unwrap();
                for row in 0..height as usize {
                    let dst = (mapped.pData as *mut u8).add(row * mapped.RowPitch as usize);
                    let src = &bgra[row * width as usize * 4..(row + 1) * width as usize * 4];
                    std::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len());
                }
                device.context.Unmap(&upload, 0);
                device.context.CopyResource(&input, &upload);
            }
        }
        device.convert_bgra_to_nv12(&input, &output).unwrap();
        let gpu_nv12 = device.read_texture(&output).unwrap();
        let mut cpu_nv12 = Vec::new();
        crate::nv12::pixels_to_nv12(
            &bgra,
            width,
            height,
            crate::pixel_format::PixelFormat::Bgra,
            &mut cpu_nv12,
        )
        .unwrap();
        assert_eq!(gpu_nv12.len(), cpu_nv12.len());
        for (index, (gpu, cpu)) in gpu_nv12.iter().zip(cpu_nv12.iter()).enumerate() {
            assert!(
                gpu.abs_diff(*cpu) <= 3,
                "byte {index}: gpu {gpu} != cpu {cpu}"
            );
        }
    }

    #[test]
    fn gpu_cross_device_shared_cached_conversion_matches_cpu_nv12() {
        let Ok(capture_device) = GpuDevice::create() else {
            return;
        };
        let Ok(encode_device) = capture_device.create_on_same_adapter() else {
            return;
        };
        let width = 64_u32;
        let height = 32_u32;
        let capture_tex = GpuTexture::new(capture_device.clone(), width, height).unwrap();
        let output = match encode_device.create_texture(
            width,
            height,
            DXGI_FORMAT_NV12,
            D3D11_BIND_RENDER_TARGET.0 as u32,
        ) {
            Ok(texture) => texture,
            Err(_) => return,
        };
        let output_view = Mutex::new(None);
        let upload = capture_device
            .create_texture(width, height, DXGI_FORMAT_B8G8R8A8_UNORM, 0)
            .unwrap();
        assert!(capture_tex.is_shareable());
        // A busy encoder must prevent both overwriting and reading its input.
        let opened = capture_tex.texture_for_device(&encode_device).unwrap();
        capture_tex
            .with_access(&opened, || {
                let error = capture_tex.copy_from(&upload, &[]).unwrap_err();
                assert!(error.is::<TextureUnavailable>());
                let error = capture_tex.read_pixels().unwrap_err();
                assert!(error.is::<TextureUnavailable>());
                Ok(())
            })
            .unwrap();
        // Move a bright band every frame, including after both views are cached.
        // Reading the capture texture first would force the copy to finish and
        // mask a missing handoff between the two D3D11 devices.
        for x in (0..width - 8).step_by(4) {
            let bgra: Vec<u8> = (0..width * height)
                .flat_map(|i| {
                    if (x..x + 8).contains(&(i % width)) {
                        [208, 208, 208, 255]
                    } else {
                        [48, 112, 176, 255]
                    }
                })
                .collect();
            {
                let _guard = capture_device.lock_context();
                unsafe {
                    capture_device.context().UpdateSubresource(
                        &upload,
                        0,
                        None,
                        bgra.as_ptr().cast(),
                        width * 4,
                        0,
                    );
                }
            }
            capture_tex.copy_from(&upload, &[]).unwrap();
            capture_tex
                .convert_on(&encode_device, &output, (width, height), &output_view)
                .unwrap();
            assert!(texture_is_unshared(&output));
            let gpu_nv12 = encode_device.read_texture(&output).unwrap();
            let mut cpu_nv12 = Vec::new();
            crate::nv12::pixels_to_nv12(
                &bgra,
                width,
                height,
                crate::pixel_format::PixelFormat::Bgra,
                &mut cpu_nv12,
            )
            .unwrap();
            assert_eq!(gpu_nv12.len(), cpu_nv12.len());
            for (index, (gpu, cpu)) in gpu_nv12.iter().zip(cpu_nv12.iter()).enumerate() {
                assert!(
                    gpu.abs_diff(*cpu) <= 3,
                    "band at {x}, byte {index}: gpu {gpu} != cpu {cpu}"
                );
            }
            assert_eq!(capture_tex.read_pixels().unwrap(), bgra);
        }
    }

    #[test]
    fn read_texture_reuses_staging_and_handles_dimension_changes() {
        let Ok(device) = GpuDevice::create() else {
            return;
        };
        let fill_and_read = |w: u32, h: u32, seed: u8| -> Vec<u8> {
            let tex = device
                .create_texture(
                    w,
                    h,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    D3D11_BIND_RENDER_TARGET.0 as u32,
                )
                .unwrap();
            let mut expected = vec![0u8; (w * h * 4) as usize];
            for (i, byte) in expected.iter_mut().enumerate() {
                *byte = ((i as u8).wrapping_mul(7)).wrapping_add(seed);
            }
            {
                let _guard = device.lock_context();
                unsafe {
                    device.context().UpdateSubresource(
                        &tex,
                        0,
                        None,
                        expected.as_ptr().cast(),
                        w * 4,
                        0,
                    );
                }
            }
            let actual = device.read_texture(&tex).unwrap();
            assert_eq!(actual, expected);
            actual
        };

        let _ = fill_and_read(64, 32, 1);
        let first_ptr = device
            .readback_staging
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .texture
            .as_raw();
        let _ = fill_and_read(64, 32, 2);
        let second_ptr = device
            .readback_staging
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .texture
            .as_raw();
        assert_eq!(
            first_ptr, second_ptr,
            "matching dimensions/format should reuse staging texture"
        );

        let _ = fill_and_read(96, 48, 3);
        let third_ptr = device
            .readback_staging
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .texture
            .as_raw();
        assert_ne!(
            second_ptr, third_ptr,
            "changed dimensions must replace cached staging texture"
        );
    }

    #[test]
    fn gpu_device_sets_low_frame_latency_and_high_priority() {
        let Ok(device) = GpuDevice::create() else {
            return;
        };
        let dxgi1: IDXGIDevice1 = device.device().cast().unwrap();
        let max_latency = unsafe { dxgi1.GetMaximumFrameLatency().unwrap() };
        assert_eq!(max_latency, 1, "expected DXGI max frame latency to be 1");
        let dxgi: IDXGIDevice = device.device().cast().unwrap();
        let priority = unsafe { dxgi.GetGPUThreadPriority().unwrap() };
        assert!(
            priority >= 0,
            "GPU thread priority should never be lowered below normal (got {priority})"
        );
    }

    #[test]
    #[ignore = "real GPU contention benchmark"]
    fn bench_gpu_priority_under_contention() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Instant;

        // Submission returns before the GPU runs. Wait for completion so the
        // samples include time spent queued behind the competing work.
        fn wait_for_gpu(device: &GpuDevice) {
            let desc = D3D11_QUERY_DESC {
                Query: D3D11_QUERY_EVENT,
                MiscFlags: 0,
            };
            let mut query = None;
            unsafe {
                device
                    .device()
                    .CreateQuery(&desc, Some(&mut query))
                    .unwrap();
                let query = query.unwrap();
                let _guard = device.lock_context();
                device.context().End(&query);
                let mut done = windows::core::BOOL(0);
                while !done.as_bool() {
                    device
                        .context()
                        .GetData(
                            &query,
                            Some((&raw mut done).cast()),
                            size_of::<windows::core::BOOL>() as u32,
                            0,
                        )
                        .unwrap();
                    std::hint::spin_loop();
                }
            }
        }

        let capture_dev = GpuDevice::create().expect("GpuDevice::create");
        let encode_dev = capture_dev.create_on_same_adapter().expect("same adapter");

        let dxgi: IDXGIDevice = encode_dev.device().cast().unwrap();
        let dxgi1: IDXGIDevice1 = encode_dev.device().cast().unwrap();
        let actual_prio = unsafe { dxgi.GetGPUThreadPriority().unwrap() };
        let actual_lat = unsafe { dxgi1.GetMaximumFrameLatency().unwrap() };
        eprintln!(
            "Configured encode device: GPUThreadPriority={actual_prio}, MaxFrameLatency={actual_lat}"
        );

        // Spawn 2 competing normal-priority D3D11 devices simulating a heavy 4K 3D game.
        let stop = Arc::new(AtomicBool::new(false));
        let mut load_threads = Vec::new();
        for _ in 0..2 {
            let stop_flag = stop.clone();
            load_threads.push(std::thread::spawn(move || {
                let dev = GpuDevice::create().unwrap();
                // Conversion rejects the capture device, so the load needs its own
                // second device. Without one it submits no GPU work at all.
                let target = dev.create_on_same_adapter().unwrap();
                let dxgi_load: IDXGIDevice = target.device().cast().unwrap();
                let dxgi1_load: IDXGIDevice1 = target.device().cast().unwrap();
                unsafe {
                    let _ = dxgi_load.SetGPUThreadPriority(0);
                    let _ = dxgi1_load.SetMaximumFrameLatency(3);
                }
                let src = GpuTexture::new(dev, 3840, 2160).unwrap();
                let dst = target
                    .create_texture(
                        3840,
                        2160,
                        DXGI_FORMAT_NV12,
                        D3D11_BIND_RENDER_TARGET.0 as u32,
                    )
                    .unwrap();
                let view = CachedOutputView::default();
                while !stop_flag.load(Ordering::Relaxed) {
                    // Keep up to three frames queued, like a game.
                    for _ in 0..3 {
                        src.convert_on(&target, &dst, (3840, 2160), &view).unwrap();
                    }
                    wait_for_gpu(&target);
                }
            }));
        }
        std::thread::sleep(std::time::Duration::from_millis(150));

        let cap_tex = GpuTexture::new(capture_dev.clone(), 3840, 2160).unwrap();
        let nv12_tex = encode_dev
            .create_texture(
                3840,
                2160,
                DXGI_FORMAT_NV12,
                D3D11_BIND_RENDER_TARGET.0 as u32,
            )
            .unwrap();
        let out_view = CachedOutputView::default();

        for (label, prio, lat) in [
            ("baseline(prio=0,lat=3)", 0, 3u32),
            ("tuned(prio=7,lat=1)", 7, 1u32),
        ] {
            unsafe {
                let _ = dxgi.SetGPUThreadPriority(prio);
                let _ = dxgi1.SetMaximumFrameLatency(lat);
            }
            for _ in 0..20 {
                cap_tex
                    .convert_on(&encode_dev, &nv12_tex, (3840, 2160), &out_view)
                    .unwrap();
            }
            let mut us = Vec::with_capacity(200);
            for _ in 0..200 {
                let t0 = Instant::now();
                cap_tex
                    .convert_on(&encode_dev, &nv12_tex, (3840, 2160), &out_view)
                    .unwrap();
                wait_for_gpu(&encode_dev);
                us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
            }
            us.sort_by(|a, b| a.total_cmp(b));
            eprintln!(
                "4K BGRA->NV12 under 2x4K GPU contention | {label:22} | P50={:.1}us P95={:.1}us P99={:.1}us",
                us[100], us[190], us[198]
            );
        }

        stop.store(true, Ordering::Relaxed);
        for t in load_threads {
            let _ = t.join();
        }
    }
}
