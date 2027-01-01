// Windows hardware H.264 encoding through an asynchronous Media Foundation Transform.
//
// Only transforms returned by `MFT_ENUM_FLAG_HARDWARE` are accepted. The inbox software MFT is
// deliberately not used here: `quality.encoder = "hardware"` must never be a mislabeled software
// path, while `auto` can still fall back to OpenH264 in `media.rs`.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::ptr;
use std::slice;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::codec::VideoCodec;
use crate::config::LatencyMode;
use crate::media::{EncodedFrame, FrameEncoder};
use crate::windows_encode_state::{
    EncoderEvent, OutputEvent, OutputPatience, SurfacePool, wait_for_encoder_output,
};
use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::{E_NOTIMPL, S_OK, VARIANT_TRUE};
use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_RENDER_TARGET, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4,
};
use windows::core::{Interface, Ref};

const MFT_STARTUP_BUDGET: Duration = Duration::from_secs(2);
const MFT_FRAME_BUDGET: Duration = Duration::from_millis(500);
const MAX_BUFFERED_MFT_INPUTS: u8 = 4;
const DEFAULT_H264_REF_FRAMES: u32 = 4;
const MAX_NV12_SURFACES: usize = 8;
const MAX_RECYCLED_OUTPUT_BUFFERS: usize = 2;
const MAX_RECYCLED_OUTPUT_CAPACITY: usize = 4 * 1024 * 1024;

fn parse_h264_ref_frames(value: Option<&str>) -> u32 {
    value
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|value| (1..=16).contains(value))
        .unwrap_or(DEFAULT_H264_REF_FRAMES)
}

fn h264_ref_frames() -> u32 {
    parse_h264_ref_frames(std::env::var("NANOCTL_MF_H264_REF_FRAMES").ok().as_deref())
}

fn quality_speed(mode: LatencyMode) -> u32 {
    match mode {
        LatencyMode::Responsiveness => 20,
        LatencyMode::Balanced => 40,
        LatencyMode::Quality => 85,
    }
}

struct MediaFoundationRuntime;

impl MediaFoundationRuntime {
    fn start() -> Result<Self> {
        // SAFETY: this worker owns its COM apartment and balances both successful initializations
        // in Drop. `spawn_video` constructs and uses the encoder on the same blocking thread.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .context("cannot initialize the Media Foundation COM apartment")?;
            if let Err(error) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
                CoUninitialize();
                return Err(error).context("cannot start Media Foundation");
            }
        }
        Ok(Self)
    }
}

impl Drop for MediaFoundationRuntime {
    fn drop(&mut self) {
        // SAFETY: paired with successful calls in `start` and dropped on the owning thread.
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

/// `IMFAsyncResult` is handed across the Media Foundation MTA work-queue thread
/// to the encoder thread calling `EndGetEvent`.
struct SendAsyncResult(IMFAsyncResult);

// SAFETY: Media Foundation's async event contract delivers the `IMFAsyncResult`
// on a work-queue thread for consumption by `EndGetEvent` on the caller's MTA thread.
unsafe impl Send for SendAsyncResult {}

#[derive(Default)]
struct EventSlotState {
    result: Option<Option<SendAsyncResult>>,
    closed: bool,
}

type EventSlot = Arc<(Mutex<EventSlotState>, Condvar)>;

/// Wakes the encoder thread as soon as `METransformNeedInput` or
/// `METransformHaveOutput` arrives instead of polling with `sleep(1ms)`, whose
/// Windows timer quantization measured 1.2-6.5 ms (24 ms spikes) on the T4 host.
///
/// The waiter closes this slot before shutdown to release any result that holds
/// a reference back to the callback, and to reject late results.
#[windows::core::implement(IMFAsyncCallback)]
struct MftEventCallback {
    slot: EventSlot,
}

impl IMFAsyncCallback_Impl for MftEventCallback_Impl {
    fn GetParameters(&self, _pdwflags: *mut u32, _pdwqueue: *mut u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Invoke(&self, result: Ref<'_, IMFAsyncResult>) -> windows::core::Result<()> {
        let mut guard = self
            .slot
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.closed {
            return Ok(());
        }
        guard.result = Some(result.as_ref().cloned().map(SendAsyncResult));
        self.slot.1.notify_one();
        Ok(())
    }
}

struct MftEventWaiter {
    callback: IMFAsyncCallback,
    slot: EventSlot,
    pending: bool,
}

impl MftEventWaiter {
    fn new() -> Self {
        let slot: EventSlot = Arc::new((Mutex::new(EventSlotState::default()), Condvar::new()));
        let callback: IMFAsyncCallback = MftEventCallback { slot: slot.clone() }.into();
        Self {
            callback,
            slot,
            pending: false,
        }
    }

    fn close(&self) {
        let result = {
            let mut guard = self
                .slot
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.closed = true;
            guard.result.take()
        };
        self.slot.1.notify_all();
        // Release COM references outside the slot lock.
        drop(result);
    }

    /// Returns the next event type, or `None` once `deadline` passes. A wait that
    /// times out stays armed so the late event is consumed by the next call.
    fn next_event(
        &mut self,
        events: &IMFMediaEventGenerator,
        deadline: Instant,
    ) -> Result<Option<u32>> {
        if !self.pending {
            {
                let mut guard = self
                    .slot
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.closed {
                    return Ok(None);
                }
                guard.result = None;
            }
            unsafe {
                events
                    .BeginGetEvent(&self.callback, None)
                    .context("cannot arm hardware MFT event wait")?;
            }
            self.pending = true;
        }
        let async_result = {
            let mut guard = self
                .slot
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if guard.closed {
                    break None;
                }
                if let Some(result) = guard.result.take() {
                    break Some(result);
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break None;
                }
                guard = self
                    .slot
                    .1
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0;
            }
        };
        let Some(async_result) = async_result else {
            return Ok(None);
        };
        self.pending = false;
        let event = unsafe {
            events
                .EndGetEvent(async_result.as_ref().map(|wrapped| &wrapped.0))
                .context("cannot read a hardware MFT event")?
        };
        let status = unsafe { event.GetStatus()? };
        status
            .ok()
            .context("hardware MFT reported a failed media event")?;
        Ok(Some(unsafe { event.GetType()? }))
    }
}

impl Drop for MftEventWaiter {
    fn drop(&mut self) {
        self.close();
    }
}

const MAX_POOLED_INPUT_SAMPLES: usize = 6;

struct PooledMfSample {
    sample: IMFSample,
    buffer: IMFMediaBuffer,
    capacity: u32,
}

impl PooledMfSample {
    fn new(capacity: u32) -> Result<Self> {
        // SAFETY: MFCreateMemoryBuffer and MFCreateSample return owned COM objects.
        unsafe {
            let buffer = MFCreateMemoryBuffer(capacity)
                .context("cannot allocate a Media Foundation memory buffer")?;
            let sample = MFCreateSample().context("cannot allocate a Media Foundation sample")?;
            sample.AddBuffer(&buffer)?;
            Ok(Self {
                sample,
                buffer,
                capacity,
            })
        }
    }

    /// True only when neither the MFT nor any other caller retains either the
    /// sample or its underlying buffer.
    fn is_exclusively_owned(&self) -> bool {
        // SAFETY: balance each temporary AddRef/Release without releasing the pool's owner.
        // IMFSample inherits IMFAttributes -> IUnknown (expected refcount 1 + 1 temporary = 2).
        // IMFMediaBuffer inherits IUnknown directly, and is referenced by both `self.sample`
        // and `self.buffer` (expected refcount 2 + 1 temporary = 3).
        unsafe {
            let sample_unknown = &self.sample.vtable().base__.base__;
            let sample_refs = (sample_unknown.AddRef)(self.sample.as_raw());
            (sample_unknown.Release)(self.sample.as_raw());
            if sample_refs != 2 {
                return false;
            }
            let buffer_unknown = &self.buffer.vtable().base__;
            let buffer_refs = (buffer_unknown.AddRef)(self.buffer.as_raw());
            (buffer_unknown.Release)(self.buffer.as_raw());
            buffer_refs == 3
        }
    }
}

struct ActiveEncoder {
    activation: IMFActivate,
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    event_waiter: MftEventWaiter,
    width: u32,
    height: u32,
    output_buffer_size: u32,
    provides_output_samples: bool,
    /// Frames the transform has asked for and not received yet.
    input_requests: u32,
    patience: OutputPatience,
    buffered_inputs: u8,
    pending_outputs: VecDeque<Vec<u8>>,
    input_samples: Vec<PooledMfSample>,
    output_sample: Option<PooledMfSample>,
    recycled_outputs: Vec<Vec<u8>>,
    peak_bitrate_configured: bool,
    sequence_header: Option<Vec<u8>>,
    last_frame_is_keyframe: Option<bool>,
    shut_down: bool,
}

impl ActiveEncoder {
    fn request_keyframe(&self) -> Result<()> {
        let codec: ICodecAPI = self
            .transform
            .cast()
            .context("hardware MFT does not expose ICodecAPI")?;
        unsafe {
            codec
                .IsSupported(&CODECAPI_AVEncVideoForceKeyFrame)
                .context("hardware MFT does not support forced keyframes")?;
        }
        // The safe SetValue wrapper maps S_FALSE (not applied) to Ok; an AV1/HEVC
        // recovery IDR that silently did not apply would leave the viewer frozen.
        if !set_ui4_property_exact(&codec, &CODECAPI_AVEncVideoForceKeyFrame, 1) {
            bail!("hardware MFT rejected a forced keyframe");
        }
        Ok(())
    }

    fn shutdown(&mut self) -> Result<()> {
        self.event_waiter.close();
        self.input_samples.clear();
        self.output_sample = None;
        if self.shut_down {
            return Ok(());
        }
        // Buffered output is intentionally discarded when a desktop session ends or the encoder
        // is reconfigured. Notify and flush before deactivating the object so vendor MFTs release
        // their hardware session synchronously.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            self.activation
                .ShutdownObject()
                .context("cannot shut down hardware MFT activation")?;
        }
        self.shut_down = true;
        Ok(())
    }
}

impl Drop for ActiveEncoder {
    fn drop(&mut self) {
        // Best-effort fallback for early returns. Normal replacement calls `shutdown` explicitly
        // and refuses to activate a second hardware session if the old one cannot be released.
        let _ = self.shutdown();
    }
}

struct ActivatedTransformGuard {
    activation: Option<IMFActivate>,
    transform: Option<IMFTransform>,
}

impl ActivatedTransformGuard {
    fn new(activation: IMFActivate, transform: IMFTransform) -> Self {
        Self {
            activation: Some(activation),
            transform: Some(transform),
        }
    }

    fn transform(&self) -> &IMFTransform {
        self.transform
            .as_ref()
            .expect("activated transform guard always owns a transform")
    }

    fn into_parts(mut self) -> (IMFActivate, IMFTransform) {
        let activation = self
            .activation
            .take()
            .expect("activated transform guard always owns an activation");
        let transform = self
            .transform
            .take()
            .expect("activated transform guard always owns a transform");
        (activation, transform)
    }
}

impl Drop for ActivatedTransformGuard {
    fn drop(&mut self) {
        // Armed immediately after ActivateObject: every later setup failure deactivates the MFT.
        if let Some(transform) = &self.transform {
            unsafe {
                let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            }
        }
        if let Some(activation) = &self.activation {
            unsafe {
                let _ = activation.ShutdownObject();
            }
        }
    }
}

#[derive(Clone)]
struct PooledNv12Surface {
    // D3D11 video-processor views hold an internal resource reference that does not
    // bump the public COM refcount checked by `texture_is_unshared`, so caching the
    // view per pooled texture keeps retention detection exact.
    output_view: Arc<crate::windows_gpu::CachedOutputView>,
    texture: ID3D11Texture2D,
}

struct GpuEncoderState {
    capture_device: Arc<crate::windows_gpu::GpuDevice>,
    // Same-adapter device that owns NV12 conversion and the MFT, isolated from
    // Desktop Duplication's AcquireNextFrame on the capture device.
    encode_device: Arc<crate::windows_gpu::GpuDevice>,
    manager: IMFDXGIDeviceManager,
    nv12_pool: SurfacePool<PooledNv12Surface>,
    pool_pressure: crate::windows_gpu::GpuPoolPressure,
}

pub struct WindowsEncoder {
    h264_high: bool,
    _runtime: MediaFoundationRuntime,
    codec: VideoCodec,
    active: Option<ActiveEncoder>,
    bitrate_kbps: u32,
    max_fps: u16,
    latency_mode: LatencyMode,
    reconfigure: bool,
    force_keyframe: bool,
    timestamp: i64,
    nv12_scratch: Vec<u8>,
    nv12_scratch_valid: bool,
    gpu: Option<GpuEncoderState>,
    /// Bounded retry state for GPU-direct input failures. Conversion/sharing
    /// errors are often transient (video-memory pressure, a copy-engine or
    /// driver hiccup); disabling zero-copy input for the rest of the session
    /// on one error paid a full-frame CPU readback and conversion on every
    /// frame forever. Retries are bounded because a genuinely incompatible
    /// driver must not pay a rebuild every frame.
    gpu_retry: crate::windows_gpu::GpuRetry,
}

impl Drop for WindowsEncoder {
    fn drop(&mut self) {
        // Release the transform and its event generator before MediaFoundationRuntime calls
        // MFShutdown. The capture worker is reused across sessions, so relying on field-drop
        // ordering here makes a close→reopen race unnecessarily easy to trigger.
        if let Some(mut active) = self.active.take() {
            let _ = active.shutdown();
        }
        self.gpu = None;
    }
}

impl WindowsEncoder {
    pub fn with_codec(
        codec: VideoCodec,
        h264_high: bool,
        bitrate_kbps: u32,
        max_fps: u16,
        latency_mode: LatencyMode,
        (probe_width, probe_height): (u32, u32),
    ) -> Result<Self> {
        let runtime = MediaFoundationRuntime::start()?;
        let mut encoder = Self {
            _runtime: runtime,
            codec,
            h264_high,
            active: None,
            bitrate_kbps,
            max_fps,
            latency_mode,
            reconfigure: false,
            force_keyframe: false,
            timestamp: 0,
            nv12_scratch: Vec::new(),
            nv12_scratch_valid: false,
            gpu: None,
            gpu_retry: crate::windows_gpu::GpuRetry::default(),
        };
        // `doctor` calls this constructor. Configure a real encoder rather than treating an
        // enumeration result as proof that its media types and buffers work.
        // A tiny synthetic probe is rejected by several otherwise usable hardware MFTs. Probe
        // with the actual (already capped) capture dimensions so the service does not silently
        // fall back to OpenH264 before the first real frame.
        encoder.recreate_active(probe_width, probe_height)?;
        Ok(encoder)
    }
}

impl FrameEncoder for WindowsEncoder {
    fn device_lost(&mut self) {
        // A removed device can also make shutdown fail. Release its objects
        // without treating that failure as a permanent loss of the backend.
        if let Some(mut active) = self.active.take() {
            let _ = active.shutdown();
        }
        self.gpu = None;
        self.reconfigure = true;
        self.force_keyframe = true;
        self.nv12_scratch_valid = false;
        // Device loss already resets the encode pipeline; the rebuilt device
        // gets a clean GPU-input slate instead of inheriting the old backoff.
        self.gpu_retry.reset();
    }

    fn force_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn recycle_output_buffer(&mut self, mut buf: Vec<u8>) {
        if buf.capacity() == 0 || buf.capacity() > MAX_RECYCLED_OUTPUT_CAPACITY {
            return;
        }
        buf.clear();
        if let Some(active) = self.active.as_mut()
            && active.recycled_outputs.len() < MAX_RECYCLED_OUTPUT_BUFFERS
        {
            active.recycled_outputs.push(buf);
        }
    }

    fn set_bitrate(&mut self, target_kbps: u32) -> Result<()> {
        self.bitrate_kbps = target_kbps;
        self.reconfigure = !self.active.as_ref().is_some_and(|active| {
            let Ok(codec) = active.transform.cast::<ICodecAPI>() else {
                return false;
            };
            let mean = target_kbps.saturating_mul(1_000);
            let peak = target_kbps.saturating_mul(2_000);
            let mean_applied = is_property_modifiable(&codec, &CODECAPI_AVEncCommonMeanBitRate)
                && set_ui4_property_exact(&codec, &CODECAPI_AVEncCommonMeanBitRate, mean);
            // A peak accepted at startup remains enforced even when the
            // driver cannot change it while streaming. Treat that update
            // as requiring encoder replacement; ignoring it leaves the
            // opening peak (often only 2x the 2Mbps probe rate) as a
            // permanent ceiling while the mean keeps increasing.
            let peak_applied = !active.peak_bitrate_configured
                || (is_property_modifiable(&codec, &CODECAPI_AVEncCommonMaxBitRate)
                    && set_ui4_property_exact(&codec, &CODECAPI_AVEncCommonMaxBitRate, peak));
            mean_applied && peak_applied
        });
        Ok(())
    }

    fn encode(&mut self, image: &crate::media::RgbaFrame<'_>) -> Result<EncodedFrame> {
        self.encode_format(image, crate::media::PixelFormat::Rgba)
    }

    fn encode_format(
        &mut self,
        image: &crate::media::RgbaFrame<'_>,
        format: crate::media::PixelFormat,
    ) -> Result<EncodedFrame> {
        self.encode_frame(image, format, None)
    }

    fn encode_format_with_constant_mb(
        &mut self,
        image: &crate::media::RgbaFrame<'_>,
        format: crate::media::PixelFormat,
        constant_mb: Option<&[u8]>,
    ) -> Result<EncodedFrame> {
        self.encode_frame(image, format, constant_mb)
    }

    fn supports_d3d11(&self) -> bool {
        true
    }

    fn encode_d3d11(
        &mut self,
        gpu: &crate::windows_gpu::GpuTexture,
        target_width: u32,
        target_height: u32,
    ) -> Result<Option<EncodedFrame>> {
        self.encode_gpu_frame(gpu, target_width, target_height)
    }

    fn buffered_frames(&self) -> usize {
        self.active.as_ref().map_or(0, |active| {
            usize::from(active.buffered_inputs) + active.pending_outputs.len()
        })
    }

    fn finish_buffered(&mut self) -> Result<Option<EncodedFrame>> {
        let Some(active) = self.active.as_mut() else {
            return Ok(None);
        };
        if active.buffered_inputs == 0 && active.pending_outputs.is_empty() {
            return Ok(None);
        }
        let until = active.patience.resume(Instant::now());
        let bytes = wait_for_output(active, until, until)?.filter(|bytes| !bytes.is_empty());
        active
            .patience
            .received(bytes.is_some(), active.buffered_inputs > 0);
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        Ok(Some(EncodedFrame {
            bytes: repair_output(active, bytes, self.codec)?,
            width: active.width,
            height: active.height,
        }))
    }

    fn last_frame_is_keyframe(&self) -> Option<bool> {
        self.active
            .as_ref()
            .and_then(|active| active.last_frame_is_keyframe)
    }
}

impl WindowsEncoder {
    fn encode_frame(
        &mut self,
        image: &crate::media::RgbaFrame<'_>,
        format: crate::media::PixelFormat,
        constant_mb: Option<&[u8]>,
    ) -> Result<EncodedFrame> {
        let width = image.width();
        let height = image.height();
        let dimensions_changed = self
            .active
            .as_ref()
            .is_none_or(|active| active.width != width || active.height != height);
        if self.reconfigure || dimensions_changed || self.gpu.is_some() {
            self.recreate_active(width, height)?;
            self.gpu = None;
            self.reconfigure = false;
            self.force_keyframe = false;
        } else if self.force_keyframe {
            let forced_in_place = self
                .active
                .as_ref()
                .is_some_and(|active| active.request_keyframe().is_ok());
            if !forced_in_place {
                // Hardware keyframe control is optional. Recreate only as a compatibility fallback,
                // and release the old MFT before activating its replacement.
                self.recreate_active(width, height)?;
            }
            self.force_keyframe = false;
        }
        let started = Instant::now();
        let pixels = (width as usize)
            .checked_mul(height as usize)
            .context("NV12 frame dimensions overflow")?;
        let nv12_len = pixels
            .checked_add(pixels / 2)
            .context("NV12 frame size overflows")?;
        let use_scratch = match constant_mb {
            Some(constant_mb) if crate::nv12::sparse_constant_mb(constant_mb) => {
                self.prepare_sparse_nv12(image, format, constant_mb, nv12_len)?
            }
            _ => false,
        };
        if !use_scratch {
            // Dense damage already pays for a full conversion. Keep the direct
            // no-copy path there and force the next sparse frame to rebuild the
            // persistent image rather than trusting stale unchanged blocks.
            self.nv12_scratch_valid = false;
        }
        let duration = 10_000_000_i64 / i64::from(self.max_fps);
        let timestamp = self.timestamp;
        let nv12_scratch = &self.nv12_scratch;
        let active = self
            .active
            .as_mut()
            .context("Media Foundation encoder was not initialized")?;
        let sample = acquire_input_sample(
            &mut active.input_samples,
            nv12_len,
            timestamp,
            duration,
            |output| {
                if use_scratch {
                    output.copy_from_slice(nv12_scratch);
                    Ok(())
                } else {
                    crate::nv12::pixels_to_nv12_slice(image.as_raw(), width, height, format, output)
                }
            },
        )?;
        let bytes = submit_and_receive(active, &sample, self.codec, started, self.max_fps)?;
        self.timestamp = self.timestamp.saturating_add(duration);
        Ok(EncodedFrame {
            bytes,
            width,
            height,
        })
    }

    fn encode_gpu_frame(
        &mut self,
        gpu: &crate::windows_gpu::GpuTexture,
        width: u32,
        height: u32,
    ) -> Result<Option<EncodedFrame>> {
        if !self.gpu_retry.cooled(Instant::now()) {
            return Ok(None);
        }
        // Cooldown elapsed (or no failure yet): probe the GPU-direct path. A
        // failure below rearms the backoff; a success clears the count.
        self.gpu_retry.note_attempt();
        match self.encode_gpu_frame_inner(gpu, width, height) {
            Ok(Some(frame)) => {
                self.gpu_retry.note_success();
                Ok(Some(frame))
            }
            Ok(None) => Ok(None),
            Err(error)
                if crate::windows_gpu::is_device_lost(&error, Some(gpu.device()))
                    || self.gpu.as_ref().is_some_and(|state| {
                        crate::windows_gpu::is_device_lost(&error, Some(&state.encode_device))
                    }) =>
            {
                Err(error)
            }
            Err(error) => {
                // Fall back to CPU-uploaded input on the same Media Foundation hardware
                // encoder instead of disqualifying hardware encoding for AV1/HEVC/H.264.
                tracing::warn!(
                    codec = self.codec.label(),
                    %error,
                    "GPU-direct hardware encode failed; falling back to CPU-uploaded hardware encode"
                );
                if let Some(mut active) = self.active.take() {
                    let _ = active.shutdown();
                }
                self.gpu = None;
                self.gpu_retry.note_failure(Instant::now());
                self.reconfigure = true;
                self.force_keyframe = true;
                Ok(None)
            }
        }
    }

    fn encode_gpu_frame_inner(
        &mut self,
        gpu: &crate::windows_gpu::GpuTexture,
        width: u32,
        height: u32,
    ) -> Result<Option<EncodedFrame>> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            bail!("Media Foundation encoder dimensions must be non-zero and even");
        }
        // CPU damage is relative to the preceding frame, including GPU input.
        // The next sparse CPU frame must rebuild pixels that changed on the GPU.
        self.nv12_scratch_valid = false;
        let capture_device = gpu.device().clone();
        capture_device.check_health()?;
        let dimensions_changed = self
            .active
            .as_ref()
            .is_none_or(|active| active.width != width || active.height != height);
        let device_changed = self
            .gpu
            .as_ref()
            .is_none_or(|state| !Arc::ptr_eq(&state.capture_device, &capture_device));
        if device_changed
            && self.gpu.as_ref().is_some_and(|state| {
                state.capture_device.check_health().is_err()
                    || state.encode_device.check_health().is_err()
            })
        {
            // Capture may have recovered before this worker sees the TDR.
            // A failed shutdown on the old device must not reject the new one.
            self.device_lost();
        }
        if self.reconfigure || dimensions_changed || device_changed {
            // A timed-out owner may still hold its context lock inside the driver.
            // Sharing capture's context would also block CPU readback and later
            // capture frames. Reject GPU input when isolation is unavailable;
            // encode_gpu_frame retains the CPU-upload path and GPU retry backoff.
            let encode_device = crate::windows_encode_state::isolated_gpu_device(
                &capture_device,
                gpu.is_shareable(),
                || capture_device.create_on_same_adapter(),
            )?;
            let mut reset_token = 0;
            let mut manager = None;
            unsafe {
                MFCreateDXGIDeviceManager(&mut reset_token, &mut manager)
                    .context("cannot allocate the Media Foundation DXGI device manager")?;
            }
            let manager = manager.context("DXGI device manager creation returned no object")?;
            unsafe {
                manager
                    .ResetDevice(encode_device.device(), reset_token)
                    .context("cannot bind DXGI encoder device to Media Foundation")?;
                self.recreate_active_with_manager(width, height, Some(&manager))?;
            }
            self.gpu = Some(GpuEncoderState {
                capture_device,
                encode_device,
                manager,
                nv12_pool: SurfacePool::new(MAX_NV12_SURFACES),
                pool_pressure: Default::default(),
            });
            self.reconfigure = false;
            self.force_keyframe = false;
        } else if self.force_keyframe {
            let forced_in_place = self
                .active
                .as_ref()
                .is_some_and(|active| active.request_keyframe().is_ok());
            if !forced_in_place {
                let manager = self
                    .gpu
                    .as_ref()
                    .map(|state| state.manager.clone())
                    .context("GPU encoder device manager is unavailable")?;
                self.recreate_active_with_manager(width, height, Some(&manager))?;
            }
            self.force_keyframe = false;
        }

        let started = Instant::now();
        let state = self
            .gpu
            .as_mut()
            .context("GPU encoder state is unavailable")?;
        let encode_device = state.encode_device.clone();
        let surface = state.nv12_pool.acquire(
            |entry| crate::windows_gpu::texture_is_unshared(&entry.texture),
            || -> Result<PooledNv12Surface> {
                let texture = encode_device.create_texture(
                    width,
                    height,
                    windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12,
                    D3D11_BIND_RENDER_TARGET.0 as u32,
                )?;
                Ok(PooledNv12Surface {
                    output_view: Arc::new(Mutex::new(None)),
                    texture,
                })
            },
        )?;
        let Some(surface) = surface else {
            if !state.pool_pressure.can_wait(Instant::now()) {
                bail!("hardware MFT retained the NV12 surface pool beyond the watchdog deadline");
            }
            // Drain output without submitting a CPU frame. Returning Some, even
            // for empty output, keeps the caller from replacing this transform.
            let active = self.active.as_mut().context("GPU encoder is unavailable")?;
            let now = Instant::now();
            let yield_at = active.patience.resume(now);
            let bytes =
                receive_encoded_output(active, yield_at, now + MFT_FRAME_BUDGET, self.codec)?;
            return Ok(Some(EncodedFrame {
                bytes,
                width,
                height,
            }));
        };
        state.pool_pressure.reset();
        gpu.convert_to_nv12_on(
            &encode_device,
            &surface.texture,
            (width, height),
            &surface.output_view,
        )?;

        let duration = 10_000_000_i64 / i64::from(self.max_fps);
        let sample = create_dxgi_input_sample(&surface.texture, self.timestamp, duration)?;
        self.timestamp = self.timestamp.saturating_add(duration);
        let active = self
            .active
            .as_mut()
            .context("Media Foundation encoder was not initialized")?;
        let bytes = submit_and_receive(active, &sample, self.codec, started, self.max_fps)?;
        Ok(Some(EncodedFrame {
            bytes,
            width,
            height,
        }))
    }

    /// Maintains the persistent NV12 image used only for sparse damage. Media
    /// Foundation input samples cannot be reused safely because vendor encoders
    /// may retain references, so the updated image is copied into each fresh
    /// sample; below the sparse threshold, skipped SIMD conversion is much
    /// larger than that linear copy.
    fn prepare_sparse_nv12(
        &mut self,
        image: &crate::media::RgbaFrame<'_>,
        format: crate::media::PixelFormat,
        constant_mb: &[u8],
        nv12_len: usize,
    ) -> Result<bool> {
        if self.nv12_scratch.len() != nv12_len {
            self.nv12_scratch.resize(nv12_len, 0);
            self.nv12_scratch_valid = false;
        }
        if self.nv12_scratch_valid {
            self.nv12_scratch_valid = false;
            crate::nv12::pixels_to_nv12_constant_mb_slice(
                image.as_raw(),
                image.width(),
                image.height(),
                format,
                constant_mb,
                &mut self.nv12_scratch,
            )?;
        } else {
            crate::nv12::pixels_to_nv12_slice(
                image.as_raw(),
                image.width(),
                image.height(),
                format,
                &mut self.nv12_scratch,
            )?;
        }
        self.nv12_scratch_valid = true;
        Ok(true)
    }

    fn recreate_active(&mut self, width: u32, height: u32) -> Result<()> {
        self.recreate_active_with_manager(width, height, None)
    }

    fn recreate_active_with_manager(
        &mut self,
        width: u32,
        height: u32,
        dxgi_manager: Option<&IMFDXGIDeviceManager>,
    ) -> Result<()> {
        // `Option::take` is deliberately a separate statement: evaluating `Some(create_active())`
        // first leaves two hardware MFT sessions alive at once and fails on single-session GPUs.
        if let Some(mut active) = self.active.take() {
            active
                .shutdown()
                .context("cannot release previous hardware MFT before replacement")?;
        }
        let active = self.create_active(width, height, dxgi_manager)?;
        // Request an IDR for a new session, including replacement after a TDR.
        // Drivers without this optional control still start with an initial IDR.
        let _ = active.request_keyframe();
        self.active = Some(active);
        Ok(())
    }

    fn create_active(
        &self,
        width: u32,
        height: u32,
        dxgi_manager: Option<&IMFDXGIDeviceManager>,
    ) -> Result<ActiveEncoder> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            bail!("Media Foundation encoder dimensions must be non-zero and even");
        }
        let mut last_error = anyhow!(
            "no NV12-to-{} hardware MFT is installed",
            self.codec.label()
        );
        for activation in enumerate_hardware_encoders(self.codec)? {
            // SAFETY: an enumerated encoder activation is valid on the current COM thread.
            let activated = unsafe { activation.ActivateObject::<IMFTransform>() };
            match activated {
                Ok(transform) => match self.configure_active(
                    ActivatedTransformGuard::new(activation, transform),
                    width,
                    height,
                    dxgi_manager,
                ) {
                    Ok(active) => return Ok(active),
                    Err(error) => last_error = error,
                },
                Err(error) => last_error = error.into(),
            }
        }
        Err(last_error).context(format!(
            "no hardware MFT accepted the {} settings",
            self.codec.label()
        ))
    }

    fn configure_active(
        &self,
        activated: ActivatedTransformGuard,
        width: u32,
        height: u32,
        dxgi_manager: Option<&IMFDXGIDeviceManager>,
    ) -> Result<ActiveEncoder> {
        let transform = activated.transform();
        let attributes = unsafe {
            transform
                .GetAttributes()
                .context("hardware MFT has no attribute store")?
        };
        unsafe {
            if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                attributes
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                    .context("cannot unlock asynchronous hardware MFT")?;
            }
            // MF_LOW_LATENCY is an optional encoder capability. Requiring every vendor MFT to
            // accept the pipeline attribute made valid hardware encoders look unavailable; the
            // encoder still uses no frame reordering and a bounded output wait below.
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
        }
        let mut peak_bitrate_configured = false;
        if let Ok(codec) = transform.cast::<ICodecAPI>() {
            let low_latency = VARIANT {
                Anonymous: VARIANT_0 {
                    Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                        vt: VT_BOOL,
                        wReserved1: 0,
                        wReserved2: 0,
                        wReserved3: 0,
                        Anonymous: VARIANT_0_0_0 {
                            boolVal: VARIANT_TRUE,
                        },
                    }),
                },
            };
            // SAFETY: these optional codec properties take scalar variants.
            unsafe {
                let _ = codec.SetValue(&CODECAPI_AVLowLatencyMode, &low_latency);
                let _ = codec.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &ui4_variant(0));
                // Unrepairable IDRs already force a keyframe through the
                // RTCP loss path, so periodic IDRs are pure overhead. Vendor
                // MFTs default to ~2s; best-effort.
                let _ = codec.SetValue(&CODECAPI_AVEncMPVGOPSize, &ui4_variant(u32::MAX));
                // Unconstrained VBR targets MeanBitRate as an average instead
                // of treating it as a ceiling that easy content may undershoot
                // indefinitely. This spends the adaptive controller's budget on
                // fidelity during motion while still allowing frame-to-frame
                // variation. Vendor MFTs without the property keep their default.
                let unconstrained_vbr = set_ui4_property_exact(
                    &codec,
                    &CODECAPI_AVEncCommonRateControlMode,
                    eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32,
                );
                // MF_MT_AVG_BITRATE is enough for Microsoft's H.264 MFT, but
                // vendor AV1 MFTs also consume the codec property during
                // initialization. Set both forms of the opening mean.
                let _ = codec.SetValue(
                    &CODECAPI_AVEncCommonMeanBitRate,
                    &ui4_variant(self.bitrate_kbps.saturating_mul(1_000)),
                );
                // Microsoft's encoder applies MaxBitRate to peak-constrained
                // VBR, but unconstrained VBR has no portable peak cap. Only
                // request the fallback 2x peak when the rate-control mode was
                // not accepted, and track it so runtime updates cannot leave a
                // stale cap behind.
                if !unconstrained_vbr {
                    peak_bitrate_configured = set_ui4_property_exact(
                        &codec,
                        &CODECAPI_AVEncCommonMaxBitRate,
                        self.bitrate_kbps.saturating_mul(2_000),
                    );
                }
                // Microsoft's quality-vs-speed scale is ascending: 0 is
                // lower quality/faster and 100 is higher quality/slower.
                let _ = codec.SetValue(
                    &CODECAPI_AVEncCommonQualityVsSpeed,
                    &ui4_variant(quality_speed(self.latency_mode)),
                );
                // Vendor low-latency MFTs can default to one reference frame
                // (NVIDIA exposes 1 of a 0..16 range). Multiple past references
                // add no frame-reordering latency with B-frames disabled, but let
                // scrolling desktops and repeated game/UI motion predict from older
                // matching frames across H.264, HEVC, and AV1.
                let _ = codec.SetValue(
                    &CODECAPI_AVEncVideoMaxNumRefFrame,
                    &ui4_variant(h264_ref_frames()),
                );
                if self.codec == VideoCodec::H264 && self.h264_high {
                    let _ = codec.SetValue(&CODECAPI_AVEncH264CABACEnable, &low_latency);
                }
            }
        }
        if let Some(manager) = dxgi_manager {
            unsafe {
                transform
                    .ProcessMessage(
                        MFT_MESSAGE_SET_D3D_MANAGER,
                        Interface::as_raw(manager) as usize,
                    )
                    .context("hardware MFT rejected the DXGI device manager")?;
            }
        }
        let events: IMFMediaEventGenerator = transform
            .cast()
            .context("hardware MFT has no asynchronous event interface")?;
        let (subtype, profile) = output_format(self.codec, self.h264_high);
        let output_bitrate = self.bitrate_kbps.saturating_mul(1_000);
        let output = create_encoder_output_type(
            &subtype,
            profile,
            width,
            height,
            self.max_fps,
            output_bitrate,
        )?;
        tag_video_color_metadata(&output);
        // SAFETY: output-before-input is required by the Microsoft H.264 encoder contract, and
        // stream IDs are zero for an encoder MFT. A rejected type leaves the stream unset, so the
        // bounded retry can install the equivalent untagged type.
        set_stream_type_with_fallback(
            &output,
            || {
                create_encoder_output_type(
                    &subtype,
                    profile,
                    width,
                    height,
                    self.max_fps,
                    output_bitrate,
                )
            },
            |media_type| unsafe { transform.SetOutputType(0, media_type, 0) },
            "encoder output",
        )?;
        let input = create_video_type(&MFVideoFormat_NV12, width, height, self.max_fps, None)?;
        tag_video_color_metadata(&input);
        // SAFETY: stream IDs are zero for an encoder MFT. A rejected type leaves the stream unset,
        // so the bounded retry can install the equivalent untagged type.
        set_stream_type_with_fallback(
            &input,
            || create_video_type(&MFVideoFormat_NV12, width, height, self.max_fps, None),
            |media_type| unsafe { transform.SetInputType(0, media_type, 0) },
            "NV12 input",
        )?;
        // SAFETY: the configured stream IDs are zero for an encoder MFT.
        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)
                .context("cannot flush hardware MFT")?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .context("cannot begin hardware MFT streaming")?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("cannot start hardware MFT stream")?;
        }
        let output_info = unsafe {
            transform
                .GetOutputStreamInfo(0)
                .context("cannot query hardware MFT output buffer")?
        };
        let pixel_bound = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_mul(2))
            .context("Media Foundation frame dimensions overflow")?;
        let output_buffer_size = output_info.cbSize.max(pixel_bound).max(64 * 1024);
        let provides_output_samples =
            output_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
        let (activation, transform) = activated.into_parts();
        let mut active = ActiveEncoder {
            activation,
            transform,
            events,
            event_waiter: MftEventWaiter::new(),
            width,
            height,
            output_buffer_size,
            provides_output_samples,
            input_requests: 0,
            patience: OutputPatience::default(),
            buffered_inputs: 0,
            pending_outputs: VecDeque::new(),
            input_samples: Vec::with_capacity(MAX_POOLED_INPUT_SAMPLES),
            output_sample: None,
            recycled_outputs: Vec::new(),
            peak_bitrate_configured,
            sequence_header: None,
            last_frame_is_keyframe: None,
            shut_down: false,
        };
        wait_until_input_needed(&mut active, Instant::now() + MFT_STARTUP_BUDGET)?;
        Ok(active)
    }
}

fn output_format(codec: VideoCodec, h264_high: bool) -> (windows::core::GUID, u32) {
    match codec {
        VideoCodec::H264 if h264_high => (MFVideoFormat_H264, eAVEncH264VProfile_High.0 as u32),
        VideoCodec::H264 => (MFVideoFormat_H264, eAVEncH264VProfile_Base.0 as u32),
        VideoCodec::Hevc => (MFVideoFormat_HEVC, eAVEncH265VProfile_Main_420_8.0 as u32),
        VideoCodec::Av2 => unreachable!("Vulkan AV2 uses a dedicated backend"),
        VideoCodec::Av1 => (MFVideoFormat_AV1, eAVEncAV1VProfile_Main_420_8.0 as u32),
    }
}

fn sequence_header(codec: VideoCodec, transform: &IMFTransform) -> Option<Vec<u8>> {
    // SAFETY: stream zero owns the output media type; GetBlob writes into the provided slice.
    unsafe {
        let media_type = transform.GetOutputCurrentType(0).ok()?;
        let size = media_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()? as usize;
        if size == 0 || size > 64 * 1024 {
            return None;
        }
        let mut bytes = vec![0; size];
        media_type
            .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut bytes, None)
            .ok()?;
        extract_sequence_header_blob(codec, &bytes)
    }
}

fn extract_sequence_header_blob(codec: VideoCodec, bytes: &[u8]) -> Option<Vec<u8>> {
    match codec {
        VideoCodec::Av2 => unreachable!("Vulkan AV2 uses a dedicated backend"),
        VideoCodec::Av1 => crate::codec::extract_av1_sequence_header(bytes),
        VideoCodec::H264 | VideoCodec::Hevc => {
            crate::codec::has_parameter_sets(codec, bytes).then(|| bytes.to_vec())
        }
    }
}

fn repair_access_unit_headers(
    codec: VideoCodec,
    bytes: &mut Vec<u8>,
    cached_header: &mut Option<Vec<u8>>,
    fetch_mft_header: impl FnOnce() -> Option<Vec<u8>>,
) -> Option<bool> {
    if codec == VideoCodec::Av1 {
        let Ok(info) = crate::codec::prepare_av1_access_unit(bytes) else {
            return Some(false);
        };
        if let Some(range) = info.sequence_header {
            if cached_header.is_none() {
                *cached_header = Some(bytes[range].to_vec());
            }
            return Some(info.coded_keyframe);
        }
        if info.coded_keyframe {
            if cached_header.is_none() {
                *cached_header = fetch_mft_header();
            }
            if let Some(headers) = cached_header.as_deref() {
                crate::codec::prepend_av1_sequence_header_at(
                    headers,
                    info.temporal_delimiter_end,
                    bytes,
                );
                return Some(crate::codec::is_keyframe(codec, bytes));
            }
        }
        return Some(false);
    }
    let coded_keyframe = crate::codec::prepare_access_unit(codec, bytes);
    if coded_keyframe && !crate::codec::has_parameter_sets(codec, bytes) {
        if cached_header.is_none() {
            *cached_header = fetch_mft_header();
        }
        if let Some(headers) = cached_header.as_deref() {
            let mut prefixed = headers.to_vec();
            prefixed.append(bytes);
            *bytes = prefixed;
            return Some(crate::codec::is_keyframe(codec, bytes));
        }
    }
    Some(coded_keyframe)
}

fn ui4_variant(value: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: value },
            }),
        },
    }
}

fn is_modifiable_hresult(hr: windows::core::HRESULT) -> bool {
    hr == S_OK || hr == E_NOTIMPL
}

fn is_property_modifiable(codec: &ICodecAPI, api: &windows::core::GUID) -> bool {
    // NVIDIA's hardware MFTs return E_NOTIMPL from IsModifiable even for properties
    // that SetValue accepts dynamically (such as MeanBitRate). Only treat an explicit
    // S_FALSE (or unexpected error) as non-modifiable; SetValue still checks S_OK.
    is_modifiable_hresult(unsafe { codec.IsModifiable(api) })
}

fn set_ui4_property_exact(codec: &ICodecAPI, api: &windows::core::GUID, value: u32) -> bool {
    let value = ui4_variant(value);
    // The safe wrapper collapses S_FALSE into Ok(()), but ICodecAPI uses
    // S_FALSE when a property was not applied. Inspect the exact HRESULT.
    unsafe { (Interface::vtable(codec).SetValue)(Interface::as_raw(codec), api, &value) == S_OK }
}

fn enumerate_hardware_encoders(codec: VideoCodec) -> Result<Vec<IMFActivate>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: output_format(codec, false).0,
    };
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    let mut activations: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0_u32;
    // SAFETY: Media Foundation allocates an array of `count` initialized interface pointers.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input),
            Some(&output),
            &mut activations,
            &mut count,
        )
        .context("cannot enumerate Media Foundation hardware encoders")?;
    }
    if activations.is_null() {
        bail!("no NV12-to-{} hardware MFT is installed", codec.label());
    }
    if count == 0 {
        unsafe {
            CoTaskMemFree(Some(activations.cast()));
        }
        bail!("no NV12-to-{} hardware MFT is installed", codec.label());
    }
    // SAFETY: the successful call above returned exactly `count` slots. Taking each Option moves
    // ownership of its COM reference before the backing pointer array is freed.
    let available = unsafe { slice::from_raw_parts_mut(activations, count as usize) };
    let owned: Vec<IMFActivate> = available.iter_mut().filter_map(Option::take).collect();
    unsafe {
        CoTaskMemFree(Some(activations.cast()));
    }
    Ok(owned)
}

fn set_stream_type_with_fallback(
    tagged_type: &IMFMediaType,
    create_untagged_type: impl FnOnce() -> Result<IMFMediaType>,
    mut set_type: impl FnMut(&IMFMediaType) -> windows::core::Result<()>,
    stream_name: &'static str,
) -> Result<()> {
    if let Err(error) = set_type(tagged_type) {
        tracing::debug!(
            %error,
            stream = stream_name,
            "hardware MFT rejected a color-tagged media type; retrying untagged"
        );
        let untagged_type = create_untagged_type()?;
        set_type(&untagged_type)
            .with_context(|| format!("hardware MFT rejected {stream_name} settings"))?;
    }
    Ok(())
}

fn create_encoder_output_type(
    subtype: &windows::core::GUID,
    profile: u32,
    width: u32,
    height: u32,
    fps: u16,
    bitrate: u32,
) -> Result<IMFMediaType> {
    let output = create_video_type(subtype, width, height, fps, Some(bitrate))?;
    // SAFETY: both attributes use the integer types required by the Media Foundation encoder
    // contract.
    unsafe {
        output
            .SetUINT32(&MF_MT_COMPRESSED, 1)
            .context("cannot mark encoder output as compressed")?;
        output
            .SetUINT32(&MF_MT_MPEG2_PROFILE, profile)
            .context("cannot request encoder profile")?;
    }
    Ok(output)
}

fn tag_video_color_metadata(media_type: &IMFMediaType) {
    // `nv12.rs` applies a limited-range BT.601 matrix to nonlinear sRGB desktop bytes. Tagging
    // BT.709 transfer makes decoders reproduce those midtones through the wrong transfer curve;
    // BT.709 primaries are the sRGB primaries.
    // SAFETY: the media type is a live COM object and every attribute uses its required u32 type.
    unsafe {
        let _ = media_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT601.0 as u32);
        let _ = media_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
        let _ = media_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        let _ = media_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_sRGB.0 as u32);
    }
}

fn create_video_type(
    subtype: &windows::core::GUID,
    width: u32,
    height: u32,
    fps: u16,
    bitrate: Option<u32>,
) -> Result<IMFMediaType> {
    let media_type = unsafe { MFCreateMediaType().context("cannot allocate a video media type")? };
    let packed_size = (u64::from(width) << 32) | u64::from(height);
    let packed_rate = (u64::from(fps) << 32) | 1;
    // SAFETY: all attributes use the types required by the Media Foundation H.264 contract.
    unsafe {
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media_type.SetUINT64(&MF_MT_FRAME_SIZE, packed_size)?;
        media_type.SetUINT64(&MF_MT_FRAME_RATE, packed_rate)?;
        media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1_u64 << 32) | 1)?;
        media_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        if let Some(bitrate) = bitrate {
            media_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate.max(1))?;
        }
    }
    Ok(media_type)
}

fn create_dxgi_input_sample(
    texture: &ID3D11Texture2D,
    timestamp: i64,
    duration: i64,
) -> Result<IMFSample> {
    unsafe {
        let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)
            .context("cannot wrap the NV12 GPU surface in a media buffer")?;
        if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>()
            && let Ok(length) = buffer2d.GetContiguousLength()
        {
            buffer
                .SetCurrentLength(length)
                .context("cannot set the NV12 GPU surface buffer length")?;
        }
        let sample = MFCreateSample().context("cannot allocate an input media sample")?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(timestamp)?;
        sample.SetSampleDuration(duration)?;
        Ok(sample)
    }
}

fn submit_and_receive(
    active: &mut ActiveEncoder,
    sample: &IMFSample,
    codec: VideoCodec,
    started: Instant,
    max_fps: u16,
) -> Result<Vec<u8>> {
    let interval = Duration::from_secs(1) / u32::from(max_fps.max(1));
    let deadline = Instant::now() + MFT_FRAME_BUDGET;
    wait_until_input_needed(active, deadline)?;

    // SAFETY: stream zero and the sample are configured for this transform; all pointer
    // ownership is held by projected COM wrappers.
    unsafe {
        active
            .transform
            .ProcessInput(0, sample, 0)
            .context("Media Foundation rejected an NV12 frame")?;
    }
    active.input_requests -= 1;
    active.buffered_inputs = active.buffered_inputs.saturating_add(1);
    let yield_at = active.patience.submitted(started, interval, Instant::now());
    let bytes = receive_encoded_output(active, yield_at, deadline, codec)?;
    active
        .patience
        .received(!bytes.is_empty(), active.buffered_inputs > 0);
    Ok(bytes)
}

fn receive_encoded_output(
    active: &mut ActiveEncoder,
    yield_at: Instant,
    deadline: Instant,
    codec: VideoCodec,
) -> Result<Vec<u8>> {
    let bytes = wait_for_output(active, yield_at, deadline)?
        .context("hardware MFT produced no output before the watchdog deadline")?;
    repair_output(active, bytes, codec)
}

fn repair_output(
    active: &mut ActiveEncoder,
    mut bytes: Vec<u8>,
    codec: VideoCodec,
) -> Result<Vec<u8>> {
    active.last_frame_is_keyframe = None;
    if bytes.is_empty() {
        return Ok(bytes);
    }
    if codec != VideoCodec::Av1 {
        validate_annex_b(&bytes)?;
    }
    // Decoder configuration is not just a startup concern. Most vendor MFTs emit
    // sequence headers only in their first access unit, so repair IDRs must have
    // the cached configuration prepended when the driver omits it.
    let transform = &active.transform;
    active.last_frame_is_keyframe =
        repair_access_unit_headers(codec, &mut bytes, &mut active.sequence_header, || {
            sequence_header(codec, transform)
        });
    Ok(bytes)
}

fn fill_pooled_input_sample(
    slot: &PooledMfSample,
    byte_len: usize,
    length: u32,
    timestamp: i64,
    duration: i64,
    fill: impl FnOnce(&mut [u8]) -> Result<()>,
) -> Result<IMFSample> {
    // SAFETY: the locked buffer has capacity >= `length` bytes and is always unlocked before return.
    unsafe {
        let mut destination = ptr::null_mut();
        slot.buffer
            .Lock(&mut destination, None, None)
            .context("cannot lock an NV12 media buffer")?;
        let output = slice::from_raw_parts_mut(destination, byte_len);
        let fill_result = fill(output);
        let unlock_result = slot.buffer.Unlock();
        fill_result?;
        unlock_result.context("cannot unlock an NV12 media buffer")?;
        slot.buffer
            .SetCurrentLength(length)
            .context("cannot set NV12 media buffer length")?;
        slot.sample.SetSampleTime(timestamp)?;
        slot.sample.SetSampleDuration(duration)?;
        Ok(slot.sample.clone())
    }
}

fn acquire_input_sample(
    pool: &mut Vec<PooledMfSample>,
    byte_len: usize,
    timestamp: i64,
    duration: i64,
    fill: impl FnOnce(&mut [u8]) -> Result<()>,
) -> Result<IMFSample> {
    let length = u32::try_from(byte_len).context("NV12 frame is too large")?;
    if let Some(slot) = pool
        .iter()
        .find(|slot| slot.capacity == length && slot.is_exclusively_owned())
    {
        return fill_pooled_input_sample(slot, byte_len, length, timestamp, duration, fill);
    }
    let slot = PooledMfSample::new(length)?;
    let sample = fill_pooled_input_sample(&slot, byte_len, length, timestamp, duration, fill)?;
    if pool.len() < MAX_POOLED_INPUT_SAMPLES {
        pool.push(slot);
    }
    Ok(sample)
}

fn acquire_output_sample(
    cached: &mut Option<PooledMfSample>,
    output_buffer_size: u32,
) -> Result<IMFSample> {
    if let Some(slot) = cached.as_ref()
        && slot.capacity >= output_buffer_size
        && slot.is_exclusively_owned()
    {
        unsafe {
            slot.buffer
                .SetCurrentLength(0)
                .context("cannot reset cached output media buffer length")?;
        }
        return Ok(slot.sample.clone());
    }
    let slot = PooledMfSample::new(output_buffer_size)?;
    let sample = slot.sample.clone();
    *cached = Some(slot);
    Ok(sample)
}

#[cfg(test)]
fn create_input_sample(
    byte_len: usize,
    timestamp: i64,
    duration: i64,
    fill: impl FnOnce(&mut [u8]) -> Result<()>,
) -> Result<IMFSample> {
    let length = u32::try_from(byte_len).context("NV12 frame is too large")?;
    let slot = PooledMfSample::new(length)?;
    fill_pooled_input_sample(&slot, byte_len, length, timestamp, duration, fill)
}

fn wait_until_input_needed(active: &mut ActiveEncoder, deadline: Instant) -> Result<()> {
    if active.input_requests > 0 {
        return Ok(());
    }
    while Instant::now() < deadline {
        match next_transform_event(active, deadline)? {
            Some(event_type) if event_type == METransformNeedInput.0 as u32 => {
                active.input_requests += 1;
                return Ok(());
            }
            Some(event_type) if event_type == METransformHaveOutput.0 as u32 => {
                let bytes = pull_output(active)?;
                active.pending_outputs.push_back(bytes);
            }
            Some(_) => {}
            None => break,
        }
    }
    bail!("hardware MFT did not request input before the watchdog deadline")
}

/// Returns the oldest finished frame, or an empty one when the transform can
/// take more input and nothing finished by `yield_at`. `None` means that the
/// transform did neither before `deadline`.
fn wait_for_output(
    active: &mut ActiveEncoder,
    yield_at: Instant,
    deadline: Instant,
) -> Result<Option<Vec<u8>>> {
    if let Some(bytes) = active.pending_outputs.pop_front() {
        return Ok(Some(bytes));
    }
    let may_yield = active.buffered_inputs < MAX_BUFFERED_MFT_INPUTS;
    let events = &active.events;
    let waiter = &mut active.event_waiter;
    let event = wait_for_encoder_output(
        &mut active.input_requests,
        may_yield,
        yield_at,
        deadline,
        |until| -> Result<Option<EncoderEvent>> {
            // A queued event can be returned even after the wait expires.
            // Keep the watchdog effective if the driver keeps posting events.
            if Instant::now() >= deadline {
                return Ok(None);
            }
            Ok(waiter.next_event(events, until)?.map(|event| {
                if event == METransformHaveOutput.0 as u32 {
                    EncoderEvent::HaveOutput
                } else if event == METransformNeedInput.0 as u32 {
                    EncoderEvent::NeedInput
                } else {
                    EncoderEvent::Other
                }
            }))
        },
    )?;
    match event {
        OutputEvent::Ready => pull_output(active).map(Some),
        OutputEvent::NotYet => Ok(Some(Vec::new())),
        OutputEvent::TimedOut => Ok(None),
    }
}

fn next_transform_event(active: &mut ActiveEncoder, deadline: Instant) -> Result<Option<u32>> {
    active.event_waiter.next_event(&active.events, deadline)
}

fn pull_output(active: &mut ActiveEncoder) -> Result<Vec<u8>> {
    let supplied_sample = if active.provides_output_samples {
        None
    } else {
        // A conservative buffer bound prevents a driver-reported zero size from creating an empty
        // output buffer. Reuse the exclusively-owned sample/buffer across frames to avoid
        // multi-megabyte OS allocations and page faults on every frame.
        Some(acquire_output_sample(
            &mut active.output_sample,
            active.output_buffer_size,
        )?)
    };
    let mut output = [MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: 0,
        pSample: ManuallyDrop::new(supplied_sample),
        dwStatus: 0,
        pEvents: ManuallyDrop::new(None),
    }];
    let mut status = 0_u32;
    let result = unsafe { active.transform.ProcessOutput(0, &mut output, &mut status) };
    if let Err(error) = result {
        release_output_slots(&mut output);
        if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
            bail!("low-latency hardware MFT buffered a frame instead of producing output");
        }
        return Err(error).context("Media Foundation hardware encode failed");
    }
    // SAFETY: the slot was initialized above and remains owned by this function.
    let sample = unsafe { ManuallyDrop::take(&mut output[0].pSample) }
        .context("hardware MFT returned no H.264 sample")?;
    // SAFETY: discard any events returned by the transform while retaining correct COM release.
    let _events = unsafe { ManuallyDrop::take(&mut output[0].pEvents) };
    let contiguous = unsafe {
        sample
            .ConvertToContiguousBuffer()
            .context("cannot flatten H.264 output buffers")?
    };
    let length = unsafe { contiguous.GetCurrentLength()? } as usize;
    if length == 0 || length > active.output_buffer_size as usize {
        bail!("hardware MFT returned an invalid H.264 output length");
    }
    let mut source = ptr::null_mut();
    unsafe {
        contiguous.Lock(&mut source, None, None)?;
    }
    let mut bytes = active.recycled_outputs.pop().unwrap_or_default();
    bytes.clear();
    bytes.extend_from_slice(unsafe { slice::from_raw_parts(source, length) });
    unsafe {
        contiguous.Unlock()?;
    }
    active.buffered_inputs = active.buffered_inputs.saturating_sub(1);
    Ok(bytes)
}

fn release_output_slots(output: &mut [MFT_OUTPUT_DATA_BUFFER]) {
    for slot in output {
        // SAFETY: each ManuallyDrop field is initialized exactly once by this module.
        unsafe {
            let _ = ManuallyDrop::take(&mut slot.pSample);
            let _ = ManuallyDrop::take(&mut slot.pEvents);
        }
    }
}

fn validate_annex_b(bytes: &[u8]) -> Result<()> {
    if bytes.starts_with(&[0, 0, 1]) || bytes.starts_with(&[0, 0, 0, 1]) {
        Ok(())
    } else {
        bail!("hardware MFT produced output without Annex-B start codes")
    }
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_H264_REF_FRAMES, parse_h264_ref_frames, quality_speed, validate_annex_b};
    use crate::config::LatencyMode;

    #[test]
    fn closed_event_waiter_releases_buffered_and_late_results() {
        use super::{MFCreateAsyncResult, MediaFoundationRuntime, MftEventWaiter};
        use std::sync::Arc;

        let _runtime = MediaFoundationRuntime::start().expect("MF runtime");
        for explicit_close in [false, true] {
            let waiter = MftEventWaiter::new();
            let slot = Arc::downgrade(&waiter.slot);
            let callback = waiter.callback.clone();
            // MF results retain their callback, forming a cycle while stored in its slot.
            let buffered = unsafe { MFCreateAsyncResult(None, &callback, None).unwrap() };
            unsafe { callback.Invoke(&buffered).unwrap() };
            drop(buffered);
            assert!(waiter.slot.0.lock().unwrap().result.is_some());

            if explicit_close {
                waiter.close();
                let guard = waiter.slot.0.lock().unwrap();
                assert!(guard.closed);
                assert!(guard.result.is_none());
            }
            drop(waiter);

            // Model a callback already queued when the encoder shuts down.
            let late = unsafe { MFCreateAsyncResult(None, &callback, None).unwrap() };
            unsafe { callback.Invoke(&late).unwrap() };
            drop(late);
            drop(callback);
            assert!(
                slot.upgrade().is_none(),
                "callback retained an async result"
            );
        }
    }

    #[test]
    fn validates_only_annex_b_access_units() {
        assert!(validate_annex_b(&[0, 0, 0, 1, 0x67]).is_ok());
        assert!(validate_annex_b(&[0, 0, 1, 0x65]).is_ok());
        assert!(validate_annex_b(&[0, 0, 0, 2, 0x65]).is_err());
    }

    #[test]
    fn parses_bounded_h264_reference_override() {
        assert_eq!(parse_h264_ref_frames(None), DEFAULT_H264_REF_FRAMES);
        assert_eq!(parse_h264_ref_frames(Some("1")), 1);
        assert_eq!(parse_h264_ref_frames(Some("16")), 16);
        assert_eq!(parse_h264_ref_frames(Some("0")), DEFAULT_H264_REF_FRAMES);
        assert_eq!(parse_h264_ref_frames(Some("17")), DEFAULT_H264_REF_FRAMES);
        assert_eq!(parse_h264_ref_frames(Some("bad")), DEFAULT_H264_REF_FRAMES);
    }

    #[test]
    fn gpu_input_invalidates_sparse_cpu_pixels() {
        use crate::display::{ImageBuffer, Rgba, RgbaImage};
        use crate::media::PixelFormat;

        let Ok(runtime) = super::MediaFoundationRuntime::start() else {
            return;
        };
        let Ok(device) = crate::windows_gpu::GpuDevice::create() else {
            return;
        };
        let gpu = crate::windows_gpu::GpuTexture::new(device, 64, 64).unwrap();
        // No hardware MFT is required. A failed GPU submission must also
        // invalidate the CPU cache before capture returns to CPU input.
        let mut encoder = super::WindowsEncoder {
            h264_high: false,
            _runtime: runtime,
            codec: crate::codec::VideoCodec::H264,
            active: None,
            bitrate_kbps: 4_000,
            max_fps: 30,
            latency_mode: LatencyMode::Balanced,
            reconfigure: false,
            force_keyframe: false,
            timestamp: 0,
            nv12_scratch: Vec::new(),
            nv12_scratch_valid: false,
            gpu: None,
            gpu_retry: crate::windows_gpu::GpuRetry::default(),
        };
        let before = RgbaImage::from_pixel(64, 64, Rgba([0, 0, 0, 255]));
        let before = ImageBuffer::from_raw(64, 64, before.as_raw()).unwrap();
        let unchanged_mb = [1; 16];
        let nv12_len = 64 * 64 * 3 / 2;
        encoder
            .prepare_sparse_nv12(&before, PixelFormat::Rgba, &unchanged_mb, nv12_len)
            .unwrap();
        assert!(encoder.nv12_scratch_valid);

        // Even a rejected GPU submission must invalidate the old CPU pixels.
        let _ = encoder.encode_gpu_frame(&gpu, 64, 64);
        assert!(!encoder.nv12_scratch_valid);

        // The next CPU frame has no damage relative to the GPU frame, but its
        // pixels differ from the CPU image cached before GPU input.
        let after = RgbaImage::from_pixel(64, 64, Rgba([255, 255, 255, 255]));
        let after = ImageBuffer::from_raw(64, 64, after.as_raw()).unwrap();
        let mut expected = vec![0; nv12_len];
        crate::nv12::pixels_to_nv12_slice(after.as_raw(), 64, 64, PixelFormat::Rgba, &mut expected)
            .unwrap();
        assert_ne!(encoder.nv12_scratch, expected);
        encoder
            .prepare_sparse_nv12(&after, PixelFormat::Rgba, &unchanged_mb, nv12_len)
            .unwrap();
        assert_eq!(encoder.nv12_scratch, expected);
    }

    #[test]
    fn dxgi_nv12_surface_can_feed_a_media_foundation_sample() {
        use super::{MediaFoundationRuntime, create_dxgi_input_sample};
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
        use windows::core::Interface;

        let Ok(_runtime) = MediaFoundationRuntime::start() else {
            return;
        };
        let Ok(device) = crate::windows_gpu::GpuDevice::create() else {
            return;
        };
        let Ok(surface) = device.create_texture(
            64,
            64,
            DXGI_FORMAT_NV12,
            super::D3D11_BIND_RENDER_TARGET.0 as u32,
        ) else {
            return;
        };
        assert!(crate::windows_gpu::texture_is_unshared(&surface));
        let sample = create_dxgi_input_sample(&surface, 123, 456).expect("DXGI sample");
        assert!(!crate::windows_gpu::texture_is_unshared(&surface));
        unsafe {
            assert_eq!(sample.GetSampleTime().unwrap(), 123);
            assert_eq!(sample.GetSampleDuration().unwrap(), 456);
            assert_eq!(sample.GetBufferCount().unwrap(), 1);
        }
        let buffer = unsafe { sample.GetBufferByIndex(0).unwrap() };
        assert!(
            buffer
                .cast::<super::IMF2DBuffer>()
                .and_then(|buffer2d| unsafe { buffer2d.GetContiguousLength() })
                .is_ok_and(|length| length >= 64 * 64 * 3 / 2)
        );
        let mut raw_texture = std::ptr::null_mut();
        unsafe {
            buffer
                .cast::<super::IMFDXGIBuffer>()
                .unwrap()
                .GetResource(&super::ID3D11Texture2D::IID, &mut raw_texture)
                .unwrap();
        }
        // SAFETY: GetResource returned an owned texture reference.
        let encoder_texture = unsafe { super::ID3D11Texture2D::from_raw(raw_texture) };
        // Model a vendor that retains the buffer independently of the sample.
        drop(sample);
        assert!(!crate::windows_gpu::texture_is_unshared(&surface));
        drop(buffer);
        assert!(!crate::windows_gpu::texture_is_unshared(&surface));
        drop(encoder_texture);
        assert!(crate::windows_gpu::texture_is_unshared(&surface));
    }

    #[test]
    fn quality_mode_requests_higher_encoder_complexity() {
        assert!(quality_speed(LatencyMode::Quality) > quality_speed(LatencyMode::Balanced));
        assert!(quality_speed(LatencyMode::Balanced) > quality_speed(LatencyMode::Responsiveness));
        assert_eq!(quality_speed(LatencyMode::Quality), 85);
    }

    #[test]
    fn av1_output_media_type_and_zero_copy_nv12_colorimetry_metadata() {
        use super::*;
        let _runtime = MediaFoundationRuntime::start().expect("MF runtime");
        let (subtype, profile) = output_format(VideoCodec::Av1, false);
        assert_eq!(subtype, MFVideoFormat_AV1);
        assert_eq!(profile, eAVEncAV1VProfile_Main_420_8.0 as u32);

        let output =
            create_encoder_output_type(&subtype, profile, 2560, 1440, 60, 20_000_000).unwrap();
        tag_video_color_metadata(&output);
        unsafe {
            assert_eq!(output.GetGUID(&MF_MT_SUBTYPE).unwrap(), MFVideoFormat_AV1);
            assert_eq!(output.GetUINT32(&MF_MT_COMPRESSED).unwrap(), 1);
            assert_eq!(
                output.GetUINT32(&MF_MT_MPEG2_PROFILE).unwrap(),
                eAVEncAV1VProfile_Main_420_8.0 as u32
            );
            assert_eq!(
                output.GetUINT32(&MF_MT_YUV_MATRIX).unwrap(),
                MFVideoTransferMatrix_BT601.0 as u32
            );
            assert_eq!(
                output.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).unwrap(),
                MFNominalRange_16_235.0 as u32
            );
            assert_eq!(
                output.GetUINT32(&MF_MT_VIDEO_PRIMARIES).unwrap(),
                MFVideoPrimaries_BT709.0 as u32
            );
            assert_eq!(
                output.GetUINT32(&MF_MT_TRANSFER_FUNCTION).unwrap(),
                MFVideoTransFunc_sRGB.0 as u32
            );
        }

        // Strict AV1 MFTs that reject color-tagged NV12 input fall back cleanly to untagged NV12.
        let tagged_input = create_video_type(&MFVideoFormat_NV12, 2560, 1440, 60, None).unwrap();
        tag_video_color_metadata(&tagged_input);
        let mut attempts = 0_u32;
        set_stream_type_with_fallback(
            &tagged_input,
            || create_video_type(&MFVideoFormat_NV12, 2560, 1440, 60, None),
            |media_type| {
                attempts += 1;
                if unsafe { media_type.GetUINT32(&MF_MT_YUV_MATRIX).is_ok() } {
                    Err(windows::core::Error::from(MF_E_INVALIDMEDIATYPE))
                } else {
                    Ok(())
                }
            },
            "NV12 input",
        )
        .unwrap();
        assert_eq!(attempts, 2);
    }

    #[test]
    fn av1_repair_caches_in_band_sequence_header_for_forced_idr_without_mft_blob() {
        use super::*;
        let seq_obu = [0x0a, 0x03, 0xaa, 0xbb, 0xcc];
        let mut opening_idr = vec![0x12, 0x00];
        opening_idr.extend_from_slice(&seq_obu);
        opening_idr.extend_from_slice(&[0x32, 0x02, 0x10, 0x00]);

        let mut cached = None;
        let mut mft_blob_queries = 0_u32;
        assert_eq!(
            repair_access_unit_headers(VideoCodec::Av1, &mut opening_idr, &mut cached, || {
                mft_blob_queries += 1;
                None
            }),
            Some(true),
        );
        assert_eq!(cached.as_deref(), Some(seq_obu.as_slice()));
        assert_eq!(mft_blob_queries, 0);

        // Subsequent forced IDR omits OBU_SEQUENCE_HEADER and MFT exposes no MF_MT_MPEG_SEQUENCE_HEADER.
        let mut forced_idr = vec![0x12, 0x00, 0x32, 0x02, 0x10, 0x00];
        assert_eq!(
            repair_access_unit_headers(VideoCodec::Av1, &mut forced_idr, &mut cached, || {
                mft_blob_queries += 1;
                None
            }),
            Some(true),
        );
        assert_eq!(mft_blob_queries, 0);
        assert_eq!(&forced_idr[0..2], &[0x12, 0x00]);
        assert_eq!(&forced_idr[2..7], &seq_obu);
        assert!(crate::codec::validate_initial_access_unit(VideoCodec::Av1, &forced_idr).is_ok());

        // Delta frame returns Some(false) and matches codec::is_keyframe.
        let mut delta = vec![0x12, 0x00, 0x32, 0x02, 0x20, 0x00];
        assert_eq!(
            repair_access_unit_headers(VideoCodec::Av1, &mut delta, &mut cached, || None),
            Some(false),
        );
        assert!(!crate::codec::is_keyframe(VideoCodec::Av1, &delta));

        // Unrepaired bare IDR (no cached header and no MFT blob) returns Some(false).
        let mut unrepaired_idr = vec![0x12, 0x00, 0x32, 0x02, 0x10, 0x00];
        let mut empty_cache = None;
        assert_eq!(
            repair_access_unit_headers(
                VideoCodec::Av1,
                &mut unrepaired_idr,
                &mut empty_cache,
                || None,
            ),
            Some(false),
        );
        assert!(!crate::codec::is_keyframe(VideoCodec::Av1, &unrepaired_idr));

        // Malformed AV1 AU returns Some(false) matching codec::is_keyframe.
        let mut malformed = vec![0x80, 0x00];
        assert_eq!(
            repair_access_unit_headers(VideoCodec::Av1, &mut malformed, &mut cached, || None),
            Some(false),
        );

        // Also verify av1C blob extraction when the opening keyframe itself omitted sequence header.
        let mut av1c_blob = vec![0x81, 0x04, 0x0c, 0x00];
        av1c_blob.extend_from_slice(&seq_obu);
        let mut cached_from_blob = None;
        let mut bare_idr = vec![0x32, 0x02, 0x10, 0x00];
        assert_eq!(
            repair_access_unit_headers(
                VideoCodec::Av1,
                &mut bare_idr,
                &mut cached_from_blob,
                || extract_sequence_header_blob(VideoCodec::Av1, &av1c_blob),
            ),
            Some(true),
        );
        assert_eq!(cached_from_blob.as_deref(), Some(seq_obu.as_slice()));
        assert!(crate::codec::validate_initial_access_unit(VideoCodec::Av1, &bare_idr).is_ok());
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features media windows_encoder::tests::benchmark_av1_producer_keyframe_classification -- --ignored --nocapture"]
    fn benchmark_av1_producer_keyframe_classification() {
        use super::*;
        use std::time::Instant;

        fn push_obu(out: &mut Vec<u8>, obu_type: u8, payload: &[u8]) {
            out.push((obu_type << 3) | 0x02);
            let mut size = payload.len();
            loop {
                let mut b = (size & 0x7f) as u8;
                size >>= 7;
                if size != 0 {
                    b |= 0x80;
                }
                out.push(b);
                if size == 0 {
                    break;
                }
            }
            out.extend_from_slice(payload);
        }

        let seq_payload = [
            0x02, 0x00, 0x00, 0x05, 0x5d, 0xa7, 0xfb, 0x8d, 0x5f, 0x30, 0x08,
        ];
        let meta_payload = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        let mut rng = 0x243f_6a88_u32;
        let mut make_av1 = |payload_kb: usize, keyframe: bool, tiles: usize| -> Vec<u8> {
            let mut au = Vec::with_capacity(payload_kb * 1024 + 256);
            push_obu(&mut au, 2, &[]);
            if keyframe {
                push_obu(&mut au, 1, &seq_payload);
            }
            push_obu(&mut au, 5, &meta_payload);
            let frame_hdr = if keyframe {
                [0x00, 0x11, 0x22, 0x33]
            } else {
                [0x20, 0x11, 0x22, 0x33]
            };
            push_obu(&mut au, 3, &frame_hdr);
            let tile_len = (payload_kb * 1024) / tiles.max(1);
            for _ in 0..tiles {
                let tile: Vec<u8> = (0..tile_len)
                    .map(|_| {
                        rng ^= rng << 13;
                        rng ^= rng >> 17;
                        rng ^= rng << 5;
                        rng as u8
                    })
                    .collect();
                push_obu(&mut au, 4, &tile);
            }
            au
        };

        let cases = [
            ("1080p60 AV1 delta    ( 36 KB,  4 tiles)", 36, false, 4),
            ("1080p60 AV1 keyframe (180 KB,  8 tiles)", 180, true, 8),
            ("4K60    AV1 delta    ( 96 KB,  8 tiles)", 96, false, 8),
            ("4K60    AV1 keyframe (450 KB, 16 tiles)", 450, true, 16),
        ];

        for (label, kb, keyframe, tiles) in cases {
            let mut au = make_av1(kb, keyframe, tiles);
            let mut cached = Some(vec![
                0x0a, 0x0b, 0x02, 0x00, 0x00, 0x05, 0x5d, 0xa7, 0xfb, 0x8d, 0x5f, 0x30, 0x08,
            ]);
            let samples = 200usize;
            let batch = 512usize;

            let mut old_ns = Vec::with_capacity(samples);
            let mut mf_new_ns = Vec::with_capacity(samples);
            for _ in 0..samples {
                let t = Instant::now();
                for _ in 0..batch {
                    let _ =
                        repair_access_unit_headers(VideoCodec::Av1, &mut au, &mut cached, || None);
                    let is_idr = crate::codec::is_keyframe(VideoCodec::Av1, &au);
                    std::hint::black_box(is_idr);
                }
                old_ns.push(t.elapsed().as_nanos() as f64 / batch as f64);

                let t = Instant::now();
                for _ in 0..batch {
                    let known =
                        repair_access_unit_headers(VideoCodec::Av1, &mut au, &mut cached, || None);
                    let is_idr =
                        known.unwrap_or_else(|| crate::codec::is_keyframe(VideoCodec::Av1, &au));
                    std::hint::black_box(is_idr);
                }
                mf_new_ns.push(t.elapsed().as_nanos() as f64 / batch as f64);
            }
            old_ns.sort_by(|a, b| a.total_cmp(b));
            mf_new_ns.sort_by(|a, b| a.total_cmp(b));
            let o_p50 = old_ns[samples / 2];
            let n_p50 = mf_new_ns[samples / 2];
            println!(
                "AV1_CLASSIFY {label} | old(2-pass) P50={o_p50:6.1}ns | new(1-pass MF) P50={n_p50:6.1}ns | speedup={:.2}x",
                o_p50 / n_p50.max(0.1),
            );
        }
    }

    #[test]
    fn icodecapi_modifiable_accepts_s_ok_and_e_notimpl_but_rejects_s_false() {
        use super::*;
        assert!(is_modifiable_hresult(S_OK));
        assert!(is_modifiable_hresult(E_NOTIMPL));
        assert!(!is_modifiable_hresult(windows::Win32::Foundation::S_FALSE));
        assert!(!is_modifiable_hresult(windows::Win32::Foundation::E_FAIL));
    }

    #[test]
    fn retained_pool_preserves_transform_until_watchdog_then_bounds_retry() {
        use crate::windows_encode_state::SurfacePool;
        use crate::windows_gpu::{GpuPoolPressure, GpuRetry};
        use std::{
            rc::Rc,
            time::{Duration, Instant},
        };
        let start = Instant::now();
        let mut pool = SurfacePool::new(1);
        let held = pool
            .acquire(
                |entry: &Rc<()>| Rc::strong_count(entry) == 1,
                || Ok::<_, anyhow::Error>(Rc::new(())),
            )
            .unwrap()
            .unwrap();
        let mut pressure = GpuPoolPressure::default();
        let mut retry = GpuRetry::default();
        // Multiple frames may arrive while the MFT retains its last input.
        for ms in [0, 16, 33, 100, 499] {
            assert!(
                pool.acquire(
                    |entry| Rc::strong_count(entry) == 1,
                    || Ok::<_, anyhow::Error>(Rc::new(()))
                )
                .unwrap()
                .is_none()
            );
            assert!(pressure.can_wait(start + Duration::from_millis(ms)));
        }
        drop(held);
        assert!(
            pool.acquire(
                |entry| Rc::strong_count(entry) == 1,
                || Ok::<_, anyhow::Error>(Rc::new(()))
            )
            .unwrap()
            .is_some()
        );
        pressure.reset();
        assert!(pressure.can_wait(start + Duration::from_secs(2)));
        assert!(!pressure.can_wait(start + Duration::from_millis(2500)));
        retry.note_failure(start + Duration::from_millis(2500));
        assert!(!retry.cooled(start + Duration::from_secs(3)));
        assert!(retry.cooled(start + Duration::from_millis(3500)));
        retry.note_failure(start + Duration::from_millis(3500));
        assert!(!retry.cooled(start + Duration::from_secs(5)));
        retry.note_success();
        assert_eq!(retry.failures(), 0);
    }

    #[test]
    fn gpu_failure_backoff_is_bounded_and_recovers() {
        use crate::windows_gpu::gpu_retry_backoff;
        use std::time::Duration;

        assert_eq!(gpu_retry_backoff(0), Duration::from_secs(1));
        assert_eq!(gpu_retry_backoff(1), Duration::from_secs(2));
        assert_eq!(gpu_retry_backoff(5), Duration::from_secs(32));
        assert_eq!(gpu_retry_backoff(6), Duration::from_secs(60));
        assert_eq!(gpu_retry_backoff(30), Duration::from_secs(60));
    }

    #[test]
    fn gpu_retry_backs_off_and_recovers_instead_of_disabling_permanently() {
        use crate::windows_gpu::GpuRetry;
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let mut retry = GpuRetry::default();
        assert!(retry.cooled(start));

        // A failure arms a bounded cooldown instead of permanent disablement.
        retry.note_attempt();
        retry.note_failure(start);
        assert_eq!(retry.failures(), 1);
        assert!(!retry.cooled(start));
        assert!(retry.cooled(start + Duration::from_secs(2)));

        // During the cooldown no new failure is recorded, so a transient
        // hiccup cannot escalate by merely being polled every frame.
        assert_eq!(retry.failures(), 1);

        // After the cooldown the path is retried; repeated failure escalates.
        let probe = start + Duration::from_secs(2);
        retry.note_attempt();
        retry.note_failure(probe);
        assert_eq!(retry.failures(), 2);
        assert!(!retry.cooled(probe + Duration::from_secs(1)));
        assert!(retry.cooled(probe + Duration::from_secs(3)));

        // Success clears the slate; recovery is immediate and complete.
        retry.note_attempt();
        retry.note_success();
        assert_eq!(retry.failures(), 0);
        assert!(retry.cooled(probe));

        // A device rebuild invalidates earlier failure evidence.
        retry.note_failure(probe);
        retry.reset();
        assert_eq!(retry.failures(), 0);
        assert!(retry.cooled(probe));
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn pooled_mf_sample_reuses_when_unshared_and_allocates_when_retained() {
        use super::{MediaFoundationRuntime, acquire_input_sample, acquire_output_sample};
        use windows::core::Interface;

        let _mf = MediaFoundationRuntime::start().expect("MFStartup");
        let mut pool = Vec::new();
        let len = 1920 * 1080 * 3 / 2;

        let first = acquire_input_sample(&mut pool, len, 0, 166_666, |buf| {
            buf[0] = 0xAA;
            Ok(())
        })
        .unwrap();
        let first_ptr = first.as_raw();
        assert_eq!(pool.len(), 1);

        // Dropping `first` makes the pooled sample exclusively owned again.
        drop(first);
        let reused = acquire_input_sample(&mut pool, len, 166_666, 166_666, |buf| {
            buf[0] = 0xBB;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            reused.as_raw(),
            first_ptr,
            "unshared sample should be reused"
        );
        assert_eq!(pool.len(), 1);

        // Retaining `reused` (simulating an in-flight MFT input) forces a second slot.
        let second = acquire_input_sample(&mut pool, len, 333_332, 166_666, |buf| {
            buf[0] = 0xCC;
            Ok(())
        })
        .unwrap();
        assert_ne!(
            second.as_raw(),
            first_ptr,
            "retained sample must not be overwritten"
        );
        assert_eq!(pool.len(), 2);

        // Retaining only the underlying IMFMediaBuffer must also prevent reuse.
        let retained_buffer = unsafe { second.GetBufferByIndex(0).unwrap() };
        let second_ptr = second.as_raw();
        drop(reused);
        drop(second);
        let third = acquire_input_sample(&mut pool, len, 499_998, 166_666, |buf| {
            buf[0] = 0xDD;
            Ok(())
        })
        .unwrap();
        assert_eq!(third.as_raw(), first_ptr, "first slot is free and reused");
        let fourth = acquire_input_sample(&mut pool, len, 666_664, 166_666, |buf| {
            buf[0] = 0xEE;
            Ok(())
        })
        .unwrap();
        assert_ne!(
            fourth.as_raw(),
            second_ptr,
            "slot with retained IMFMediaBuffer must not be reused"
        );
        drop(retained_buffer);
        drop(third);
        drop(fourth);

        // Output sample caching reuses the exact same IMFSample when unshared.
        let mut cached_out = None;
        let out1 = acquire_output_sample(&mut cached_out, 1024 * 1024).unwrap();
        let out1_ptr = out1.as_raw();
        drop(out1);
        let out2 = acquire_output_sample(&mut cached_out, 1024 * 1024).unwrap();
        assert_eq!(out2.as_raw(), out1_ptr);
        drop(out2);
        drop(cached_out);
        drop(pool);
    }

    #[test]
    #[cfg(target_os = "windows")]
    #[ignore = "timing benchmark: run with --release -- --ignored --nocapture"]
    fn benchmark_mf_input_sample_pooling() {
        use super::{
            MAX_POOLED_INPUT_SAMPLES, MediaFoundationRuntime, acquire_input_sample,
            create_input_sample,
        };
        use std::hint::black_box;
        use std::time::Instant;

        let _mf = MediaFoundationRuntime::start().expect("MFStartup");
        for (label, width, height) in [("1080p60", 1920usize, 1080usize), ("4K60", 3840, 2160)] {
            let nv12_len = width * height * 3 / 2;
            let src = vec![0x7Au8; nv12_len];
            let frames = 120usize;

            // Old path: fresh MFCreateMemoryBuffer + MFCreateSample per frame
            let t0 = Instant::now();
            for i in 0..frames {
                let sample = create_input_sample(nv12_len, (i as i64) * 166_666, 166_666, |out| {
                    out.copy_from_slice(&src);
                    Ok(())
                })
                .unwrap();
                black_box(sample);
            }
            let old_ms = t0.elapsed().as_secs_f64() * 1000.0;

            // New path: pooled warm IMFSample + IMFMediaBuffer
            let mut pool = Vec::with_capacity(MAX_POOLED_INPUT_SAMPLES);
            // Warm up 1 frame
            let _ = acquire_input_sample(&mut pool, nv12_len, 0, 166_666, |out| {
                out.copy_from_slice(&src);
                Ok(())
            })
            .unwrap();
            let t1 = Instant::now();
            for i in 0..frames {
                let sample = acquire_input_sample(
                    &mut pool,
                    nv12_len,
                    (i as i64) * 166_666,
                    166_666,
                    |out| {
                        out.copy_from_slice(&src);
                        Ok(())
                    },
                )
                .unwrap();
                black_box(sample);
            }
            let new_ms = t1.elapsed().as_secs_f64() * 1000.0;
            drop(pool);

            println!(
                "[mf-sample-pool] {label} ({:.2} MB NV12 x {frames} frames): old={old_ms:.2}ms ({:.2}ms/frame) new={new_ms:.2}ms ({:.2}ms/frame) speedup={:.2}x saved={:.2}ms/frame",
                nv12_len as f64 / (1024.0 * 1024.0),
                old_ms / frames as f64,
                new_ms / frames as f64,
                old_ms / new_ms,
                (old_ms - new_ms) / frames as f64,
            );
        }
    }
}
