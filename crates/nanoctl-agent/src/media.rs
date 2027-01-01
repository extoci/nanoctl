//! Cross-platform capture and baseline H.264 encoding.
//!
//! Platform release builds enable the `media` feature. The queue between this producer and UDP
//! is deliberately capacity one: a remote desktop should drop an obsolete frame under load rather
//! than preserve it and grow latency.

use crate::display::{Frame, ImageBuffer, Monitor};
use anyhow::{Context, Result, anyhow, bail};
use openh264::OpenH264API;
use openh264::decoder::Decoder;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, MatrixCoefficients,
    QpRange, RateControlMode, UsageType, VuiConfig,
};
use openh264::formats::YUVSource;
use openh264_sys2::{
    ENCODER_OPTION_BITRATE, ENCODER_OPTION_GET_STATISTICS, ENCODER_OPTION_MAX_BITRATE,
    SBitrateInfo, SEncoderStatistics, SPATIAL_LAYER_0, SPATIAL_LAYER_ALL,
};

use bytes::Bytes;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{
    Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError,
    atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
#[path = "linux_damage.rs"]
mod linux_damage;

#[cfg(windows)]
#[path = "av2_encoder.rs"]
pub(crate) mod av2_encoder;

#[cfg(feature = "svt-av1")]
#[path = "svt_av1_encoder.rs"]
mod svt_av1_encoder;
#[cfg(feature = "x264")]
#[path = "x264_encoder.rs"]
mod x264_encoder;

#[cfg(target_os = "linux")]
#[path = "media_trace.rs"]
pub(crate) mod trace;

#[cfg(target_os = "macos")]
#[path = "macos_capture.rs"]
mod macos_capture;

#[cfg(target_os = "windows")]
#[path = "composed_flip.rs"]
mod composed_flip;

#[cfg(target_os = "windows")]
#[path = "dxgi_readback.rs"]
mod dxgi_readback;

#[cfg(target_os = "windows")]
#[path = "media_dxgi.rs"]
mod media_dxgi;

use crate::adaptive::{DamagePacer, IDLE_KEEPALIVE, PaceAction, RateController, frame_changed};
use crate::codec::{VideoCodec, is_keyframe};
use crate::config::QualityConfig;
use crate::config::{EncoderPreference, LatencyMode};

#[path = "media_resize.rs"]
mod resize;

#[path = "resolution_scaler.rs"]
mod resolution_scaler;

#[path = "native_encoder_owner.rs"]
mod native_encoder_owner;

#[cfg(test)]
#[path = "encoder_probe_tests.rs"]
mod encoder_probe_tests;

const VIDEO_DELIVERY_FAILURE_GRACE: Duration = Duration::from_secs(15);
const VIDEO_SAMPLE_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
const FORCED_IDR_COOLDOWN: Duration = Duration::from_millis(300);
const ROAM_FORCED_IDR_INTERVAL: Duration = Duration::from_secs(1);
const PERIODIC_IDR_INTERVAL: Duration = Duration::from_secs(20);

// Video heartbeats share the compact sequence/flags packet header.
const VIDEO_FLAG_HEARTBEAT: u8 = 8;

#[cfg(target_os = "macos")]
#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferGetIOSurface(buffer: *const std::ffi::c_void) -> *const std::ffi::c_void;
}

/// A retained ScreenCaptureKit pixel buffer that can be submitted to VideoToolbox
/// without copying its pixels through CPU memory.
#[cfg(target_os = "macos")]
#[derive(Clone)]
pub(crate) struct NativeVideoFrame {
    pixels: objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>,
    width: u32,
    height: u32,
}

// VideoToolbox and CoreVideo pixel buffers are safe to share for read-only encoding;
// the retained object keeps the IOSurface allocation alive on every pipeline thread.
#[cfg(target_os = "macos")]
unsafe impl Send for NativeVideoFrame {}
#[cfg(target_os = "macos")]
unsafe impl Sync for NativeVideoFrame {}

#[cfg(target_os = "macos")]
impl NativeVideoFrame {
    pub(crate) fn new(
        pixels: objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>,
    ) -> Option<Self> {
        use objc2_core_video::{
            CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        };

        if CVPixelBufferGetPixelFormatType(&pixels)
            != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        {
            return None;
        }
        // ScreenCaptureKit writes into an output IOSurface. Require that backing store here
        // so an unexpected CPU-backed buffer never silently reintroduces the copy path.
        if unsafe {
            CVPixelBufferGetIOSurface(std::ptr::from_ref(&*pixels).cast::<std::ffi::c_void>())
        }
        .is_null()
        {
            return None;
        }
        Some(Self {
            width: CVPixelBufferGetWidth(&pixels).try_into().ok()?,
            height: CVPixelBufferGetHeight(&pixels).try_into().ok()?,
            pixels,
        })
    }

    pub(crate) fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub(crate) fn vt_pixel_buffer(&self) -> videotoolbox::ffi::CVPixelBufferRef {
        std::ptr::from_ref(&*self.pixels).cast_mut() as videotoolbox::ffi::CVPixelBufferRef
    }

    /// CPU fallback for scaling, quality probing, or a non-VideoToolbox encoder. The
    /// production unscaled hardware path must not call this: it is intentionally a copy.
    pub(crate) fn to_bgra_frame(&self) -> Result<Frame> {
        let mut raw = vec![0_u8; self.width as usize * self.height as usize * 4];
        self.with_nv12(|image| {
            yuv::yuv_nv12_to_bgra(
                image,
                &mut raw,
                self.width * 4,
                yuv::YuvRange::Limited,
                yuv::YuvStandardMatrix::Bt709,
                yuv::YuvConversionMode::Balanced,
            )
            .map_err(|error| anyhow!("captured NV12 to BGRA conversion failed: {error}"))
        })?;
        Ok(Frame::new(self.width, self.height, raw))
    }

    #[cfg(feature = "svt-av1")]
    fn copy_nv12_into(&self, yuv: &mut I420Frame) -> Result<()> {
        let width = yuv.width;
        let height = yuv.height;
        if (width, height) != (self.width as usize, self.height as usize) {
            bail!("I420 destination dimensions do not match the captured frame");
        }
        self.with_nv12(|image| {
            let (luma, chroma) = yuv.bytes.split_at_mut(width * height);
            let (u, v) = chroma.split_at_mut(width * height / 4);
            for (src, dst) in image
                .y_plane
                .chunks_exact(image.y_stride as usize)
                .zip(luma.chunks_exact_mut(width))
            {
                dst.copy_from_slice(&src[..width]);
            }
            for (row, src) in image
                .uv_plane
                .chunks_exact(image.uv_stride as usize)
                .take(height / 2)
                .enumerate()
            {
                let start = row * (width / 2);
                let u_row = &mut u[start..start + width / 2];
                let v_row = &mut v[start..start + width / 2];
                for col in 0..width / 2 {
                    u_row[col] = src[2 * col];
                    v_row[col] = src[2 * col + 1];
                }
            }
            Ok(())
        })
    }

    fn with_nv12(
        &self,
        read: impl FnOnce(&yuv::YuvBiPlanarImage<'_, u8>) -> Result<()>,
    ) -> Result<()> {
        use objc2_core_video::{
            CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
            CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPlaneCount,
            CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
        };

        struct ReadLock<'a>(&'a objc2_core_video::CVPixelBuffer);
        impl Drop for ReadLock<'_> {
            fn drop(&mut self) {
                // SAFETY: created only after a successful read lock on this buffer.
                unsafe { CVPixelBufferUnlockBaseAddress(self.0, CVPixelBufferLockFlags::ReadOnly) };
            }
        }

        let width = self.width as usize;
        let height = self.height as usize;
        if CVPixelBufferGetPlaneCount(&self.pixels) != 2 {
            bail!("expected two captured NV12 planes");
        }
        let access = CVPixelBufferLockFlags::ReadOnly;
        if unsafe { CVPixelBufferLockBaseAddress(&self.pixels, access) } != 0 {
            bail!("cannot lock captured NV12 pixel buffer");
        }
        let _lock = ReadLock(&self.pixels);
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&self.pixels, 0);
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&self.pixels, 1);
        let y_height = CVPixelBufferGetHeightOfPlane(&self.pixels, 0);
        let uv_height = CVPixelBufferGetHeightOfPlane(&self.pixels, 1);
        let y_base = CVPixelBufferGetBaseAddressOfPlane(&self.pixels, 0);
        let uv_base = CVPixelBufferGetBaseAddressOfPlane(&self.pixels, 1);
        if y_base.is_null()
            || uv_base.is_null()
            || y_stride < width
            || uv_stride < width.div_ceil(2) * 2
            || y_height < height
            || uv_height < height.div_ceil(2)
        {
            bail!("captured NV12 planes are incomplete");
        }
        let y_stride = u32::try_from(y_stride).context("NV12 luma stride too large")?;
        let uv_stride = u32::try_from(uv_stride).context("NV12 chroma stride too large")?;
        // SAFETY: the locked planes cover the validated rows, and the callback
        // cannot retain a reference to either slice after the lock drops.
        let y_plane =
            unsafe { std::slice::from_raw_parts(y_base.cast::<u8>(), y_stride as usize * height) };
        let uv_plane = unsafe {
            std::slice::from_raw_parts(
                uv_base.cast::<u8>(),
                uv_stride as usize * height.div_ceil(2),
            )
        };
        let image = yuv::YuvBiPlanarImage {
            y_plane,
            y_stride,
            uv_plane,
            uv_stride,
            width: self.width,
            height: self.height,
        };
        read(&image)
    }
}

#[cfg(target_os = "windows")]
pub(crate) type NativeVideoFrame = Arc<dxgi_readback::MappedFrame>;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[derive(Clone)]
pub(crate) struct NativeVideoFrame;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
impl NativeVideoFrame {
    fn to_bgra_frame(&self) -> Result<Frame> {
        bail!("native capture frames are unavailable on this platform")
    }
}

#[cfg(test)]
fn video_data_messages(seq: u32, is_keyframe: bool, data: &[u8]) -> Vec<Bytes> {
    let chunk = crate::udp_transport::UDP_VIDEO_CHUNK;
    video_data_messages_with_chunk(seq, is_keyframe, data, chunk)
}

#[cfg(test)]
fn video_data_messages_with_chunk(
    seq: u32,
    is_keyframe: bool,
    data: &[u8],
    chunk: usize,
) -> Vec<Bytes> {
    let fragmenter = crate::udp_transport::VideoFragmenter::new(seq, is_keyframe, data, chunk);
    let parts = fragmenter.parts();
    let mut storage = bytes::BytesMut::with_capacity(fragmenter.total_message_bytes());
    let mut messages = Vec::with_capacity(usize::from(parts));
    let mut scratch = Vec::with_capacity(fragmenter.header_len_for_part(0) + chunk);
    for part in 0..parts {
        fragmenter.write_part_into(part, &mut scratch);
        storage.extend_from_slice(&scratch);
        messages.push(storage.split().freeze());
    }
    messages
}

fn video_heartbeat_message(next_seq: u32) -> Bytes {
    let mut msg = Vec::with_capacity(5);
    msg.extend_from_slice(&next_seq.to_le_bytes());
    msg.push(VIDEO_FLAG_HEARTBEAT);
    Bytes::from(msg)
}

#[derive(Default)]
struct SendRateWindow {
    writes: VecDeque<(Instant, usize)>,
}

impl SendRateWindow {
    fn kbps(&mut self, now: Instant) -> f64 {
        while self
            .writes
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > Duration::from_secs(2))
        {
            self.writes.pop_front();
        }
        self.writes.iter().map(|(_, bytes)| *bytes).sum::<usize>() as f64 * 8.0 / 2000.0
    }
}

#[derive(Default)]
pub struct PipelineStats {
    #[cfg(windows)]
    pub cursor_area: Mutex<Option<(i32, i32, u32, u32)>>,
    pub software_av1: AtomicBool,
    send_window: Mutex<SendRateWindow>,
    pub send_kbps: AtomicU32,
    #[cfg(target_os = "linux")]
    pub capture_parked: AtomicBool,
    #[cfg(target_os = "linux")]
    pub damage_enabled: AtomicBool,
    #[cfg(target_os = "linux")]
    pub damage_resumes: AtomicU64,
    #[cfg(target_os = "linux")]
    pub first_change_samples: AtomicU64,
    #[cfg(target_os = "linux")]
    pub first_change_last_ns: AtomicU64,
    #[cfg(target_os = "linux")]
    pub first_change_max_ns: AtomicU64,
    #[cfg(target_os = "linux")]
    pub first_change_capture_ready_ns: AtomicU64,
    #[cfg(target_os = "linux")]
    pub first_change_encode_ns: AtomicU64,
    #[cfg(target_os = "linux")]
    damage_started: Mutex<Option<Instant>>,
    pub frames_captured: AtomicU64,
    pub frames_encoded: AtomicU64,
    pub changed_encodes: AtomicU64,
    pub unchanged_encodes: AtomicU64,
    pub skipped_unchanged: AtomicU64,
    pub keepalives: AtomicU64,
    pub bytes_sent: AtomicU64,
    /// First and last complete video frame sent by this pipeline. Heartbeats,
    /// partial sends and repairs do not extend the healthy delivery window.
    pub video_delivery: Mutex<Option<(Instant, Instant)>>,
    pub target_kbps: AtomicU32,
    pub target_fps: AtomicU16,
    pub encoded_width: AtomicU32,
    pub encoded_height: AtomicU32,
    pub fresh_frames: AtomicU64,
    pub compare_ns: AtomicU64,
    pub capture_wait_ns: AtomicU64,
    pub preprocess_ns: AtomicU64,
    pub backend_ns: AtomicU64,
    pub color_convert_ns: AtomicU64,
    pub capture_ns: AtomicU64,
    /// Screen updates Windows reported, including those it merged before capture
    /// took them. Far above `frames_captured` means capture is losing frames.
    /// Zero on other platforms.
    desktop_updates: AtomicU64,
    #[cfg(target_os = "windows")]
    dxgi_gpu_copy_bytes: AtomicU64,
    #[cfg(target_os = "windows")]
    dxgi_replay_bytes_skipped: AtomicU64,
    #[cfg(target_os = "windows")]
    dxgi_spare_reuses: AtomicU64,
    #[cfg(target_os = "windows")]
    dxgi_mapped_frames: AtomicU64,
    #[cfg(target_os = "windows")]
    dxgi_gpu_full_frame_bytes: AtomicU64,
    pub send_ns: AtomicU64,
    pub sample_writes: AtomicU64,
    pub encode_attempts: AtomicU64,
    pub empty_encodes: AtomicU64,
    /// Frames submitted to VideoToolbox as their original capture IOSurface.
    pub native_zero_copy_encodes: AtomicU64,
    /// Native captures materialized to CPU pixels for scaling, probing, or software encode.
    pub native_cpu_fallbacks: AtomicU64,
    shared_cpu_submissions: AtomicU64,
    pub pacer_skips: AtomicU64,
    /// Schedule changes made for the viewer's screen.
    pub frame_shifts: AtomicU64,
    pub backpressure_skips: AtomicU64,
    pub udp_backpressure_events: AtomicU64,
    pub last_idr_wire_bytes: AtomicU32,
    pub queue_ns: AtomicU64,
    #[cfg(target_os = "linux")]
    pub producer_tid: AtomicU32,
}

impl PipelineStats {
    /// Sample on the control tick, even if video production itself is stuck.
    pub fn sample_timeline(&self, timeline: &crate::timeline::Session) {
        let usage = crate::usage::sample();
        let counters = [
            (
                "frames_captured",
                Some(self.frames_captured.load(Ordering::Relaxed)),
            ),
            (
                "desktop_updates",
                Some(self.desktop_updates.load(Ordering::Relaxed)),
            ),
            (
                "capture_us",
                Some(self.capture_ns.load(Ordering::Relaxed) / 1_000),
            ),
            (
                "skipped_unchanged",
                Some(self.skipped_unchanged.load(Ordering::Relaxed)),
            ),
            (
                "encode_attempts",
                Some(self.encode_attempts.load(Ordering::Relaxed)),
            ),
            (
                "frames_encoded",
                Some(self.frames_encoded.load(Ordering::Relaxed)),
            ),
            ("bytes_sent", Some(self.bytes_sent.load(Ordering::Relaxed))),
            (
                "backpressure_skips",
                Some(self.backpressure_skips.load(Ordering::Relaxed)),
            ),
            (
                "udp_backpressure_events",
                Some(self.udp_backpressure_events.load(Ordering::Relaxed)),
            ),
            (
                "frame_shifts",
                Some(self.frame_shifts.load(Ordering::Relaxed)),
            ),
            (
                "target_fps",
                Some(u64::from(self.target_fps.load(Ordering::Relaxed))),
            ),
            (
                "target_kbps",
                Some(u64::from(self.target_kbps.load(Ordering::Relaxed))),
            ),
            (
                "encoded_width",
                Some(u64::from(self.encoded_width.load(Ordering::Relaxed))),
            ),
            (
                "encoded_height",
                Some(u64::from(self.encoded_height.load(Ordering::Relaxed))),
            ),
            ("cpu_ms", usage.cpu_ms),
            ("computer_cpu_ms", usage.computer_cpu_ms),
            ("cpu_cores", crate::usage::cores()),
            ("memory_mb", usage.memory_mb),
        ];
        let row = timeline.sample("host.video", &counters);
        if crate::flight_recorder::enabled() {
            crate::flight_recorder::record_json(
                "session",
                "session.sample",
                serde_json::json!({"sample": row}),
            );
        }
    }

    fn log(&self) {
        tracing::info!(
            desktop_updates = self.desktop_updates.load(Ordering::Relaxed),
            frames_captured = self.frames_captured.load(Ordering::Relaxed),
            frames_encoded = self.frames_encoded.load(Ordering::Relaxed),
            skipped_unchanged = self.skipped_unchanged.load(Ordering::Relaxed),
            keepalives = self.keepalives.load(Ordering::Relaxed),
            bytes_sent = self.bytes_sent.load(Ordering::Relaxed),
            send_kbps = self.send_kbps.load(Ordering::Relaxed),
            target_kbps = self.target_kbps.load(Ordering::Relaxed),
            target_fps = self.target_fps.load(Ordering::Relaxed),
            encoded_width = self.encoded_width.load(Ordering::Relaxed),
            encoded_height = self.encoded_height.load(Ordering::Relaxed),
            capture_ns = self.capture_ns.load(Ordering::Relaxed),
            compare_ns = self.compare_ns.load(Ordering::Relaxed),
            preprocess_ns = self.preprocess_ns.load(Ordering::Relaxed),
            color_convert_ns = self.color_convert_ns.load(Ordering::Relaxed),
            backend_ns = self.backend_ns.load(Ordering::Relaxed),
            encode_attempts = self.encode_attempts.load(Ordering::Relaxed),
            empty_encodes = self.empty_encodes.load(Ordering::Relaxed),
            capture_wait_ns = self.capture_wait_ns.load(Ordering::Relaxed),
            send_ns = self.send_ns.load(Ordering::Relaxed),
            sample_writes = self.sample_writes.load(Ordering::Relaxed),
            fresh_frames = self.fresh_frames.load(Ordering::Relaxed),
            pacer_skips = self.pacer_skips.load(Ordering::Relaxed),
            backpressure_skips = self.backpressure_skips.load(Ordering::Relaxed),
            udp_backpressure_events = self.udp_backpressure_events.load(Ordering::Relaxed),
            queue_ns = self.queue_ns.load(Ordering::Relaxed),
            "video pipeline statistics"
        );
        crate::diagnostics::event_lazy("host.video.pipelineRollup", || {
            let frames_encoded = self.frames_encoded.load(Ordering::Relaxed).max(1) as f64;
            let frames_captured = self.frames_captured.load(Ordering::Relaxed).max(1) as f64;
            let encode_attempts = self.encode_attempts.load(Ordering::Relaxed).max(1) as f64;
            serde_json::json!({
                "desktopUpdates": self.desktop_updates.load(Ordering::Relaxed),
                "framesCaptured": self.frames_captured.load(Ordering::Relaxed),
                "framesEncoded": self.frames_encoded.load(Ordering::Relaxed),
                "changedEncodes": self.changed_encodes.load(Ordering::Relaxed),
                "unchangedEncodes": self.unchanged_encodes.load(Ordering::Relaxed),
                "skippedUnchanged": self.skipped_unchanged.load(Ordering::Relaxed),
                "keepalives": self.keepalives.load(Ordering::Relaxed),
                "bytesSent": self.bytes_sent.load(Ordering::Relaxed),
                "sendKbps": self.send_kbps.load(Ordering::Relaxed),
                "targetKbps": self.target_kbps.load(Ordering::Relaxed),
                "targetFps": self.target_fps.load(Ordering::Relaxed),
                "encodedWidth": self.encoded_width.load(Ordering::Relaxed),
                "encodedHeight": self.encoded_height.load(Ordering::Relaxed),
                "freshFrames": self.fresh_frames.load(Ordering::Relaxed),
                "encodeAttempts": self.encode_attempts.load(Ordering::Relaxed),
                "emptyEncodes": self.empty_encodes.load(Ordering::Relaxed),
                "pacerSkips": self.pacer_skips.load(Ordering::Relaxed),
                "backpressureSkips": self.backpressure_skips.load(Ordering::Relaxed),
                "udpBackpressureEvents": self.udp_backpressure_events.load(Ordering::Relaxed),
                "sampleWrites": self.sample_writes.load(Ordering::Relaxed),
                "lastIdrWireBytes": self.last_idr_wire_bytes.load(Ordering::Relaxed),
                "captureNsTotal": self.capture_ns.load(Ordering::Relaxed),
                "captureWaitMsAvg": self.capture_wait_ns.load(Ordering::Relaxed) as f64 / frames_captured / 1e6,
                "compareMsAvg": self.compare_ns.load(Ordering::Relaxed) as f64 / frames_captured / 1e6,
                "preprocessMsAvg": self.preprocess_ns.load(Ordering::Relaxed) as f64 / encode_attempts / 1e6,
                "backendMsAvg": self.backend_ns.load(Ordering::Relaxed) as f64 / encode_attempts / 1e6,
                "colorConvertMsAvg": self.color_convert_ns.load(Ordering::Relaxed) as f64 / encode_attempts / 1e6,
                "captureToEncodeQueueMsAvg": self.queue_ns.load(Ordering::Relaxed) as f64 / encode_attempts / 1e6,
                "sendMsAvg": self.send_ns.load(Ordering::Relaxed) as f64 / frames_encoded / 1e6,
            })
        });
    }
}

struct EncodeScale(u32);

impl EncodeScale {
    fn new(kbps: u32) -> Self {
        Self(if kbps < 600 {
            4
        } else if kbps < 1500 {
            2
        } else {
            1
        })
    }

    fn update(&mut self, kbps: u32) -> bool {
        let previous = self.0;
        self.0 = match self.0 {
            1 if kbps < 1500 => Self::new(kbps).0,
            2 if kbps < 600 => 4,
            4 if kbps >= 800 => {
                if kbps >= 1800 {
                    1
                } else {
                    2
                }
            }
            2 if kbps >= 1800 => 1,
            _ => self.0,
        };
        self.0 != previous
    }

    /// A delayed report for the last burst can arrive after the picture stops
    /// changing. Wait for live feedback before reducing the size of a still frame.
    fn apply_feedback(&mut self, idle: bool, kbps: u32, width: u32, height: u32) -> bool {
        if idle && Self::new(kbps).0 > self.0 {
            return false;
        }
        self.changed_limits(kbps, width, height)
    }

    /// Update the divisor and report whether the clamped encode size
    /// actually changed — a divisor flip that the floor absorbs needs
    /// no keyframe and no encoder resize.
    fn changed_limits(&mut self, kbps: u32, width: u32, height: u32) -> bool {
        let before = self.limits(width, height);
        self.update(kbps);
        self.limits(width, height) != before
    }

    fn limits(&self, width: u32, height: u32) -> (u32, u32) {
        // Low-bitrate links cannot carry enough bits per 1080p pixel: keeping
        // the source resolution there turns motion into macroblock loss and
        // reference-chain churn. The divisor is already bitrate-gated with
        // hysteresis, so use it directly and never upscale tiny sources.
        let divisor = self.0.max(1);
        ((width / divisor).max(2), (height / divisor).max(2))
    }
}

fn viewport_rate_scale(pixel_ratio: f64) -> f64 {
    if !pixel_ratio.is_finite() || pixel_ratio >= 1.0 {
        return 1.0;
    }
    // Bitrate needs fall off more slowly than pixel count: the smaller encode has
    // less redundant area and needs more bits per output pixel to remain transparent
    // at the physical size the viewer actually renders. The 0.8 exponent was
    // measured indistinguishable from sqrt scaling at the viewport while using
    // 22-34% fewer bytes.
    pixel_ratio.max(0.0).powf(0.8)
}

fn viewport_scaled_rate(bitrate_kbps: u32, ceiling_kbps: u32, pixel_ratio: f64) -> (u32, u32) {
    let rate_scale = viewport_rate_scale(pixel_ratio);
    if rate_scale >= 1.0 {
        return (bitrate_kbps, ceiling_kbps);
    }
    (
        (f64::from(bitrate_kbps) * rate_scale).round().max(1.0) as u32,
        (f64::from(ceiling_kbps) * rate_scale).round().max(1.0) as u32,
    )
}

#[derive(Debug)]
struct VideoDeliveryUnavailable;

impl std::fmt::Display for VideoDeliveryUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("video sample delivery remained unavailable")
    }
}

impl std::error::Error for VideoDeliveryUnavailable {}

pub(crate) fn is_video_delivery_unavailable(error: &anyhow::Error) -> bool {
    error.is::<VideoDeliveryUnavailable>()
}

fn delivery_failure_grace_elapsed(
    failed: bool,
    failed_since: &mut Option<Instant>,
    now: Instant,
) -> bool {
    if !failed {
        *failed_since = None;
        return false;
    }
    let started = failed_since.get_or_insert(now);
    now.duration_since(*started) >= VIDEO_DELIVERY_FAILURE_GRACE
}

async fn await_video_delivery<F>(delivery: F, timeout: Duration) -> Result<()>
where
    F: Future<Output = Result<()>>,
{
    tokio::time::timeout(timeout, delivery)
        .await
        .context("video sample delivery timed out")?
}

/// Registers the calling thread with MMCSS "Pro Audio" so the multimedia
/// scheduler grants it low-latency timeslices - the same trick Sunshine uses
/// for capture/encode threads on Windows. Returns a guard reverting on drop.
#[cfg(windows)]
pub(crate) fn register_mmcss() -> Option<MmcssGuard> {
    use windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
    let mut index = 0u32;
    let handle =
        unsafe { AvSetMmThreadCharacteristicsW(windows::core::w!("Pro Audio"), &mut index) }.ok();
    let handle = handle?;
    Some(MmcssGuard(handle))
}

#[cfg(windows)]
pub(crate) struct MmcssGuard(windows::Win32::Foundation::HANDLE);

// The MMCSS handle is an opaque scheduler registration token. Ownership can
// move with the callback/stream that registered it; only Drop consumes it.
#[cfg(windows)]
unsafe impl Send for MmcssGuard {}

#[cfg(windows)]
impl Drop for MmcssGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::System::Threading::AvRevertMmThreadCharacteristics(self.0);
        }
    }
}

/// Raises the Windows scheduler timer resolution to 1ms only while a media
/// session is actively streaming, so an idle agent does not force 1,000 Hz
/// system-wide timer interrupts.
#[cfg(windows)]
struct TimerResolutionGuard(bool);

#[cfg(windows)]
impl TimerResolutionGuard {
    fn acquire() -> Self {
        let acquired = unsafe { windows::Win32::Media::timeBeginPeriod(1) } == 0;
        if !acquired {
            tracing::warn!("Windows high-resolution timer request failed");
        }
        Self(acquired)
    }
}

#[cfg(windows)]
impl Drop for TimerResolutionGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { windows::Win32::Media::timeEndPeriod(1) };
        }
    }
}

/// Keeps Windows awake while an active stream exists. Without this, a host
/// whose display power-save fires mid-session can stop producing meaningful
/// frames exactly when the remote user is still watching.
#[cfg(windows)]
struct DisplayWakeGuard;

#[cfg(windows)]
impl DisplayWakeGuard {
    fn acquire() -> Self {
        use windows::Win32::System::Power::{
            ES_CONTINUOUS, ES_DISPLAY_REQUIRED, SetThreadExecutionState,
        };
        unsafe {
            let _ = SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED);
        }
        Self
    }
}

#[cfg(windows)]
impl Drop for DisplayWakeGuard {
    fn drop(&mut self) {
        use windows::Win32::System::Power::{ES_CONTINUOUS, SetThreadExecutionState};
        unsafe {
            let _ = SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

/// Sunshine gives streaming latency-sensitive scheduling while a session is
/// active: the compositor uses MMCSS and this process runs at high priority.
/// Keep a small reference count here rather than assuming exclusive ownership:
/// concurrent media producers must not let the first stream teardown demote
/// the process while another stream is still active.
#[cfg(windows)]
static STREAMING_PRIORITY_STATE: std::sync::Mutex<(usize, Option<u32>, bool)> =
    std::sync::Mutex::new((0, None, false));

/// Windows Wi-Fi scanning otherwise adds exactly the kind of jitter a game
/// stream feels. Sunshine enables the documented media-streaming mode on each
/// connected WLAN interface while streaming. Load wlanapi dynamically because
/// Windows Server often does not install the Wireless LAN Service at all; a
/// hard import would make the whole agent fail to start on wired hosts.
#[cfg(windows)]
type WlanOpen = unsafe extern "system" fn(
    u32,
    *const core::ffi::c_void,
    *mut u32,
    *mut windows::Win32::Foundation::HANDLE,
) -> u32;
#[cfg(windows)]
type WlanClose =
    unsafe extern "system" fn(windows::Win32::Foundation::HANDLE, *const core::ffi::c_void) -> u32;
#[cfg(windows)]
type WlanEnum = unsafe extern "system" fn(
    windows::Win32::Foundation::HANDLE,
    *const core::ffi::c_void,
    *mut *mut windows::Win32::NetworkManagement::WiFi::WLAN_INTERFACE_INFO_LIST,
) -> u32;
#[cfg(windows)]
type WlanFree = unsafe extern "system" fn(*const core::ffi::c_void);
#[cfg(windows)]
type WlanSet = unsafe extern "system" fn(
    windows::Win32::Foundation::HANDLE,
    *const windows::core::GUID,
    windows::Win32::NetworkManagement::WiFi::WLAN_INTF_OPCODE,
    u32,
    *const core::ffi::c_void,
    *const core::ffi::c_void,
) -> u32;

#[cfg(windows)]
struct WlanStreamingGuard {
    handle: windows::Win32::Foundation::HANDLE,
    close: WlanClose,
    _library: libloading::Library,
}

#[cfg(windows)]
impl WlanStreamingGuard {
    fn acquire() -> Option<Self> {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::NetworkManagement::WiFi::{
            WLAN_INTERFACE_INFO_LIST, wlan_interface_state_connected,
            wlan_intf_opcode_media_streaming_mode,
        };
        unsafe {
            let library = libloading::Library::new("wlanapi.dll").ok()?;
            let open = *library.get::<WlanOpen>(b"WlanOpenHandle").ok()?;
            let close = *library.get::<WlanClose>(b"WlanCloseHandle").ok()?;
            let enumerate = *library.get::<WlanEnum>(b"WlanEnumInterfaces").ok()?;
            let free = *library.get::<WlanFree>(b"WlanFreeMemory").ok()?;
            let set = *library.get::<WlanSet>(b"WlanSetInterface").ok()?;
            let mut negotiated = 0u32;
            let mut handle = HANDLE::default();
            if open(2, core::ptr::null(), &mut negotiated, &mut handle) != 0 {
                return None;
            }
            let mut list = std::ptr::null_mut::<WLAN_INTERFACE_INFO_LIST>();
            if enumerate(handle, core::ptr::null(), &mut list) == 0 && !list.is_null() {
                let count = (*list).dwNumberOfItems as usize;
                let interfaces = std::slice::from_raw_parts((*list).InterfaceInfo.as_ptr(), count);
                let enabled = 1i32;
                for interface in interfaces {
                    if interface.isState != wlan_interface_state_connected {
                        continue;
                    }
                    let status = set(
                        handle,
                        &interface.InterfaceGuid,
                        wlan_intf_opcode_media_streaming_mode,
                        4,
                        &enabled as *const i32 as _,
                        core::ptr::null(),
                    );
                    if status != 0 {
                        tracing::warn!(status, "Windows Wi-Fi media-streaming mode failed");
                    }
                }
                free(list as _);
            }
            Some(Self {
                handle,
                close,
                _library: library,
            })
        }
    }
}

#[cfg(windows)]
impl Drop for WlanStreamingGuard {
    fn drop(&mut self) {
        unsafe {
            (self.close)(self.handle, core::ptr::null());
        }
    }
}

#[cfg(windows)]
pub(crate) struct StreamingPriorityGuard;

#[cfg(windows)]
impl StreamingPriorityGuard {
    pub(crate) fn acquire() -> Self {
        use windows::Win32::System::Threading::{
            GetCurrentProcess, GetPriorityClass, HIGH_PRIORITY_CLASS, REALTIME_PRIORITY_CLASS,
            SetPriorityClass,
        };
        let mut state = STREAMING_PRIORITY_STATE.lock().unwrap();
        state.0 += 1;
        if state.0 == 1 {
            match unsafe { windows::Win32::Graphics::Dwm::DwmEnableMMCSS(true) } {
                Ok(()) => state.2 = true,
                Err(error) => tracing::warn!(?error, "Windows DWM MMCSS scheduling boost failed"),
            }
            unsafe {
                let process = GetCurrentProcess();
                let previous = GetPriorityClass(process);
                if previous == 0 {
                    tracing::warn!("Windows streaming process priority query failed");
                } else if previous != HIGH_PRIORITY_CLASS.0 && previous != REALTIME_PRIORITY_CLASS.0
                {
                    match SetPriorityClass(process, HIGH_PRIORITY_CLASS) {
                        Ok(()) => state.1 = Some(previous),
                        Err(error) => {
                            tracing::warn!(
                                ?error,
                                "Windows streaming process priority boost failed"
                            )
                        }
                    }
                }
            }
        }
        Self
    }
}

#[cfg(windows)]
impl Drop for StreamingPriorityGuard {
    fn drop(&mut self) {
        use windows::Win32::System::Threading::{
            GetCurrentProcess, GetPriorityClass, HIGH_PRIORITY_CLASS, SetPriorityClass,
        };
        let mut state = STREAMING_PRIORITY_STATE.lock().unwrap();
        if state.0 > 0 {
            state.0 -= 1;
        }
        if state.0 != 0 {
            return;
        }
        if state.2 {
            state.2 = false;
            if let Err(error) = unsafe { windows::Win32::Graphics::Dwm::DwmEnableMMCSS(false) } {
                tracing::warn!(?error, "Windows DWM MMCSS scheduling restore failed");
            }
        }
        if let Some(previous) = state.1.take() {
            unsafe {
                let process = GetCurrentProcess();
                if GetPriorityClass(process) == HIGH_PRIORITY_CLASS.0
                    && let Err(error) = SetPriorityClass(
                        process,
                        windows::Win32::System::Threading::PROCESS_CREATION_FLAGS(previous),
                    )
                {
                    tracing::warn!(?error, "Windows streaming process priority restore failed");
                }
            }
        }
    }
}

/// Stash of pixel buffers released by fully-dropped `CapturedFrame`s, each
/// tagged with the emit generation it last carried.
type RecycledFrames = Arc<Mutex<Vec<(u64, Vec<u8>)>>>;

/// A backend-reported rectangle whose pixels may differ from the previously
/// encoded desktop. Coordinates are clipped, exclusive-end source pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DirtyRect {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

fn compact_dirty_rects(rects: &mut Vec<DirtyRect>) {
    if rects.len() <= 16 {
        return;
    }
    let left = rects.iter().map(|rect| rect.left).min().unwrap_or(0);
    let top = rects.iter().map(|rect| rect.top).min().unwrap_or(0);
    let right = rects.iter().map(|rect| rect.right).max().unwrap_or(0);
    let bottom = rects.iter().map(|rect| rect.bottom).max().unwrap_or(0);
    if rects.len() <= 256 {
        // Keep the 16-rectangle bound without joining distant HUD updates.
        // Assign by top-left corner, but include the entire rectangle even
        // when it crosses a cell boundary.
        let cell_width = right.saturating_sub(left).div_ceil(4).max(1);
        let cell_height = bottom.saturating_sub(top).div_ceil(4).max(1);
        let mut cells: [Option<DirtyRect>; 16] = [None; 16];
        for &rect in rects.iter() {
            let x = ((rect.left - left) / cell_width).min(3);
            let y = ((rect.top - top) / cell_height).min(3);
            let cell = cells[(4 * y + x) as usize].get_or_insert(rect);
            cell.left = cell.left.min(rect.left);
            cell.top = cell.top.min(rect.top);
            cell.right = cell.right.max(rect.right);
            cell.bottom = cell.bottom.max(rect.bottom);
        }
        // A large rectangle can overlap several cells. Keep a single
        // bounding box if grouping would process at least as many pixels.
        let grouped_area: u64 = cells
            .iter()
            .flatten()
            .map(|r| u64::from(r.right - r.left) * u64::from(r.bottom - r.top))
            .sum();
        if grouped_area < u64::from(right - left) * u64::from(bottom - top) {
            rects.clear();
            rects.extend(cells.into_iter().flatten());
            return;
        }
    }
    *rects = vec![DirtyRect {
        left,
        top,
        right,
        bottom,
    }];
}

/// A recovery request can arrive between captures. Never block UDP input
/// on capture work. A busy queue retains the normal bounded wait.
#[derive(Default)]
pub(crate) struct RecoveryWake(Mutex<std::sync::Weak<LatestFrame>>);

impl RecoveryWake {
    fn bind(&self, queue: &Arc<LatestFrame>) {
        *self.0.lock().unwrap() = Arc::downgrade(queue);
    }

    pub(crate) fn notify(&self) {
        if let Ok(target) = self.0.try_lock()
            && let Some(queue) = target.upgrade()
            && let Ok(_slot) = queue.slot.try_lock()
        {
            queue.ready.notify_one();
        }
    }
}

#[derive(Default)]
struct LatestFrame {
    slot: Mutex<Option<Arc<CapturedFrame>>>,
    last: Mutex<Option<Arc<CapturedFrame>>>,
    replace_gate: Mutex<()>,
    ready: Condvar,
    stopped: AtomicBool,
    finished: AtomicBool,
    /// Stop copying to shared textures after a switch to a CPU-only encoder.
    #[cfg(target_os = "windows")]
    gpu_capture_disabled: AtomicBool,
    #[cfg(target_os = "windows")]
    gate: crate::capture_gate::CaptureGate,
    stats: Arc<PipelineStats>,
    /// Pixel buffers released by fully-dropped `CapturedFrame`s, tagged with
    /// the emit generation they last carried. The capture thread reuses them
    /// so per-frame `Frame` emission does not clone the full frame.
    recycled: RecycledFrames,
    #[cfg(test)]
    replace_lock_ns: AtomicU64,
    #[cfg(test)]
    replace_lock_max_ns: AtomicU64,
    #[cfg(test)]
    replace_lock_samples: AtomicU64,
}

#[derive(Clone)]
struct CapturedFrame {
    frame: Frame,
    /// A macOS pixel buffer or a Windows read-only staging texture.
    /// The frame carries dimensions but no owned pixels in either case.
    native: Option<NativeVideoFrame>,
    /// Unscaled display content dimensions when the capture backend scaled this
    /// frame in hardware. `None` means `frame` dimensions are the content dimensions.
    content_dimensions: Option<(u32, u32)>,
    format: PixelFormat,
    captured_at: Instant,
    /// `Some(true)`/`Some(false)` when the capture backend itself knows whether
    /// the pixels changed (e.g. DXGI dirty rects) — the expensive full-frame
    /// memcmp is then skipped. `None` falls back to byte comparison.
    backend_changed: Option<bool>,
    /// Monotonic emit counter from the capture backend (0 = unknown).
    emit_gen: u64,
    /// Dirty regions reported since the preceding capture emission, including
    /// any unseen frame this one replaced in the capture slot. `None` means
    /// the backend cannot prove which macroblocks are unchanged.
    dirty_rects: Option<Arc<Vec<DirtyRect>>>,
    /// GPU-resident BGRA pixels when DXGI capture is feeding a hardware
    /// encoder directly. CPU fallback consumers read this texture back lazily.
    #[cfg(target_os = "windows")]
    gpu: Option<GpuFrameRef>,
    /// Sink this frame returns its pixel buffer to on drop, when it came from
    /// a recycling backend.
    recycle: Option<RecycledFrames>,
}

impl Drop for CapturedFrame {
    fn drop(&mut self) {
        let Some(recycle) = &self.recycle else {
            return;
        };
        if let Ok(mut stash) = recycle.lock()
            && stash.len() < 3
        {
            stash.push((self.emit_gen, std::mem::take(&mut self.frame.raw)));
        }
    }
}

impl CapturedFrame {
    fn cpu_pixels(&self) -> &[u8] {
        #[cfg(target_os = "windows")]
        if let Some(mapped) = &self.native {
            return mapped.pixels();
        }
        &self.frame.raw
    }

    fn cpu_view<'a>(&'a self, fallback: Option<&'a Frame>) -> Result<RgbaFrame<'a>> {
        if let Some(frame) = fallback {
            return rgba_view(frame);
        }
        RgbaFrame::from_raw(self.frame.width, self.frame.height, self.cpu_pixels())
            .context("display capture returned invalid CPU pixels")
    }

    fn content_dimensions(&self) -> (u32, u32) {
        self.content_dimensions
            .unwrap_or((self.frame.width, self.frame.height))
    }

    fn differs_from(&self, previous: &Self) -> bool {
        if self.frame.width != previous.frame.width
            || self.frame.height != previous.frame.height
            || self.format != previous.format
        {
            return true;
        }
        if let Some(changed) = self.backend_changed {
            return changed;
        }
        if self.native.is_some() || previous.native.is_some() {
            // Native pixel buffers are opaque to the CPU differ. Without a backend
            // damage answer, conservatively encode rather than dropping real motion.
            return true;
        }
        frame_changed(&previous.frame.raw, &self.frame.raw)
    }
}

impl LatestFrame {
    fn replace(&self, frame: Frame) -> bool {
        self.replace_hint(frame, PixelFormat::Rgba, None, 0, None)
    }

    /// Drains the recycled pixel-buffer stash — (emit generation, buffer)
    /// pairs released by fully-dropped `CapturedFrame`s.
    #[cfg(any(target_os = "windows", test))]
    fn take_recycled(&self) -> Vec<(u64, Vec<u8>)> {
        self.recycled
            .lock()
            .map(|mut stash| std::mem::take(&mut *stash))
            .unwrap_or_default()
    }

    fn replace_hint(
        &self,
        frame: Frame,
        format: PixelFormat,
        backend_changed: Option<bool>,
        emit_gen: u64,
        dirty_rects: Option<Vec<DirtyRect>>,
    ) -> bool {
        self.replace_impl(frame, format, backend_changed, emit_gen, dirty_rects, None)
    }

    #[cfg(target_os = "macos")]
    fn replace_native(
        &self,
        frame: Frame,
        native: NativeVideoFrame,
        backend_changed: Option<bool>,
        dirty_rects: Option<Vec<DirtyRect>>,
        content_dimensions: Option<(u32, u32)>,
        captured_at: Instant,
    ) -> bool {
        self.replace_impl_at(
            frame,
            PixelFormat::Bgra,
            backend_changed,
            0,
            dirty_rects,
            Some(native),
            content_dimensions,
            captured_at,
        )
    }

    fn replace_impl(
        &self,
        frame: Frame,
        format: PixelFormat,
        backend_changed: Option<bool>,
        emit_gen: u64,
        dirty_rects: Option<Vec<DirtyRect>>,
        native: Option<NativeVideoFrame>,
    ) -> bool {
        self.replace_impl_at(
            frame,
            format,
            backend_changed,
            emit_gen,
            dirty_rects,
            native,
            None,
            Instant::now(),
            #[cfg(target_os = "windows")]
            None,
        )
    }

    #[cfg(target_os = "windows")]
    #[allow(clippy::too_many_arguments)]
    fn replace_hint_gpu(
        &self,
        frame: Frame,
        format: PixelFormat,
        backend_changed: Option<bool>,
        emit_gen: u64,
        dirty_rects: Option<Vec<DirtyRect>>,
        gpu: Option<GpuFrameRef>,
        mapped: Option<NativeVideoFrame>,
    ) -> bool {
        self.replace_impl_at(
            frame,
            format,
            backend_changed,
            emit_gen,
            dirty_rects,
            mapped,
            None,
            Instant::now(),
            gpu,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn replace_impl_at(
        &self,
        frame: Frame,
        format: PixelFormat,
        backend_changed: Option<bool>,
        emit_gen: u64,
        dirty_rects: Option<Vec<DirtyRect>>,
        native: Option<NativeVideoFrame>,
        content_dimensions: Option<(u32, u32)>,
        captured_at: Instant,
        #[cfg(target_os = "windows")] gpu: Option<GpuFrameRef>,
    ) -> bool {
        // Producers are serialized, but the consumer-facing slot is only held
        // while reading or publishing frame references. Dirty-rect compaction and the
        // CapturedFrame allocation happen outside that critical section so a
        // 60-120fps encoder thread is never queued behind capture-side damage
        // bookkeeping.
        let Ok(_replace_guard) = self.replace_gate.lock() else {
            return false;
        };
        let previous_dirty = match self.slot.lock() {
            Ok(slot) => slot.as_ref().and_then(|previous| {
                (previous.frame.width == frame.width && previous.frame.height == frame.height)
                    .then(|| previous.dirty_rects.clone())
                    .flatten()
            }),
            Err(_) => return false,
        };
        let dirty_rects = dirty_rects.map(|mut rects| {
            // Frames dropped while the encoder was busy still contributed pixels
            // to this full-frame emission, so their damage must stay in the hint.
            if let Some(previous) = previous_dirty {
                rects.extend(previous.iter().copied());
            }
            compact_dirty_rects(&mut rects);
            Arc::new(rects)
        });
        let recycle = (emit_gen > 0 && !frame.raw.is_empty()).then(|| self.recycled.clone());
        let captured = Arc::new(CapturedFrame {
            frame,
            native,
            content_dimensions,
            format,
            captured_at,
            backend_changed,
            emit_gen,
            dirty_rects,
            #[cfg(target_os = "windows")]
            gpu,
            recycle,
        });
        let Ok(mut slot) = self.slot.lock() else {
            return false;
        };
        #[cfg(test)]
        let lock_started = Instant::now();
        // Match take's lock order: slot, then last. Publish the cached frame before
        // releasing slot so a fresh take cannot be followed by an older repeat.
        if let Ok(mut last) = self.last.lock() {
            *last = Some(captured.clone());
        }
        *slot = Some(captured);
        #[cfg(test)]
        {
            let elapsed = lock_started.elapsed().as_nanos() as u64;
            self.replace_lock_ns.fetch_add(elapsed, Ordering::Relaxed);
            self.replace_lock_max_ns
                .fetch_max(elapsed, Ordering::Relaxed);
            self.replace_lock_samples.fetch_add(1, Ordering::Relaxed);
        }
        drop(slot);
        self.stats.frames_captured.fetch_add(1, Ordering::Relaxed);
        self.ready.notify_one();
        true
    }

    fn take(&self, timeout: Duration) -> Result<(Arc<CapturedFrame>, bool)> {
        let slot = self
            .slot
            .lock()
            .map_err(|_| anyhow!("display capture queue was poisoned"))?;
        if self.finished.load(Ordering::Acquire) {
            bail!("display capture stopped");
        }
        if slot.is_none()
            && let Some(last) = self
                .last
                .lock()
                .map_err(|_| anyhow!("display capture queue was poisoned"))?
                .clone()
        {
            return Ok((last, false));
        }
        let (mut slot, timeout) = self
            .ready
            .wait_timeout_while(slot, timeout, |frame| {
                frame.is_none() && !self.finished.load(Ordering::Acquire)
            })
            .map_err(|_| anyhow!("display capture queue was poisoned"))?;
        if timeout.timed_out() && slot.is_none() {
            return self
                .last
                .lock()
                .map_err(|_| anyhow!("display capture queue was poisoned"))?
                .clone()
                .map(|last| (last, false))
                .context("display capture stopped without a frame");
        }
        slot.take()
            .map(|frame| (frame, true))
            .context("display capture stopped without a frame")
    }

    #[cfg(test)]
    fn take_until_stopped(
        &self,
        timeout: Duration,
        stopped: &AtomicBool,
    ) -> Result<Option<Arc<CapturedFrame>>> {
        self.take_until_recovery(timeout, stopped, || false)
    }

    fn take_until_recovery(
        &self,
        timeout: Duration,
        stopped: &AtomicBool,
        pending: impl Fn() -> bool,
    ) -> Result<Option<Arc<CapturedFrame>>> {
        let deadline = Instant::now() + timeout;
        let mut slot = self
            .slot
            .lock()
            .map_err(|_| anyhow!("display capture queue was poisoned"))?;
        loop {
            if let Some(frame) = slot.take() {
                return Ok(Some(frame));
            }
            if stopped.load(Ordering::Acquire) {
                return Ok(None);
            }
            if self.finished.load(Ordering::Acquire) {
                bail!("display capture stopped");
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || pending() {
                return Ok(None);
            }
            let (next_slot, _) = self
                .ready
                .wait_timeout(slot, remaining.min(Duration::from_millis(100)))
                .map_err(|_| anyhow!("display capture queue was poisoned"))?;
            slot = next_slot;
        }
    }
}

pub struct CaptureEncoder {
    // Keeping the recorder alive preserves one native capture session instead of rebuilding the
    // OS capture pipeline for every frame.
    recorder: Option<CaptureRecorder>,
    forwarder: Option<std::thread::JoinHandle<()>>,
    latest_frame: Arc<LatestFrame>,
    display_id: String,
    encoder: EncoderBackend,
    /// In-process decode-and-compare probe used by `media-smoke` to report PSNR.
    psnr: Option<PsnrProbe>,
    resizer: resize::RgbaResizer,
    constant_mb_scratch: Vec<u8>,
    #[cfg(target_os = "windows")]
    gpu_recovery: crate::windows_encode_state::DeviceRecovery<
        windows::Win32::Graphics::Direct3D11::ID3D11Device,
    >,
}

enum CaptureRecorder {
    #[cfg(target_os = "linux")]
    Xcap(xcap::VideoRecorder),
    #[cfg(target_os = "macos")]
    ScreenCaptureKit(macos_capture::ScreenRecorder),
}

impl CaptureRecorder {
    fn stop(self) {
        match self {
            #[cfg(target_os = "linux")]
            Self::Xcap(recorder) => {
                let _ = recorder.stop();
            }
            #[cfg(target_os = "macos")]
            Self::ScreenCaptureKit(recorder) => drop(recorder),
        }
    }

    #[cfg(target_os = "macos")]
    fn set_screen_output_dimensions(&mut self, width: u32, height: u32) -> Result<bool> {
        let Self::ScreenCaptureKit(recorder) = self;
        recorder.set_output_dimensions(width, height)
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn prewarm_capture_display_lookup() {
    macos_capture::prewarm_shareable_content_lookup();
}

pub(crate) use crate::pixel_format::PixelFormat;

#[cfg(target_os = "windows")]
pub(crate) type GpuFrameRef = Arc<crate::windows_gpu::GpuTexture>;
pub(crate) type RgbaFrame<'a> = crate::display::RgbaFrame<'a>;

#[derive(Clone)]
enum CpuPixels {
    Capture(Arc<CapturedFrame>),
    Buffer(Arc<Vec<u8>>),
}

#[derive(Clone)]
pub(crate) struct SharedCpuFrame {
    pixels: CpuPixels,
    dimensions: (u32, u32),
}

impl SharedCpuFrame {
    fn view(&self) -> Result<RgbaFrame<'_>> {
        let bytes = match &self.pixels {
            CpuPixels::Capture(capture) => capture.cpu_pixels(),
            CpuPixels::Buffer(buffer) => buffer.as_slice(),
        };
        RgbaFrame::from_raw(self.dimensions.0, self.dimensions.1, bytes)
            .context("invalid shared CPU frame")
    }
}

pub(crate) trait FrameEncoder {
    fn force_keyframe(&mut self);
    fn set_bitrate(&mut self, target_kbps: u32) -> Result<()>;
    /// Whether the current bitrate target is below the session ceiling because
    /// network probing has not proved more egress. Encoders with expensive
    /// compression knobs use this to avoid mistaking a network cap for content
    /// that needs a faster, less efficient parameter tier.
    fn set_network_constrained(&mut self, _constrained: bool) {}
    fn color_convert_ns(&self) -> u64 {
        0
    }
    /// How coarsely the last frame was compressed, on the codec's own scale.
    /// Lower is sharper. `None` when the encoder doesn't say.
    fn average_qp(&self) -> Option<u32> {
        None
    }
    /// Returns a spent encoded-frame buffer from the writer so the encoder can
    /// reuse its warm allocation instead of calling the OS heap on every frame.
    fn recycle_output_buffer(&mut self, _buf: Vec<u8>) {}
    fn encode(&mut self, image: &RgbaFrame<'_>) -> Result<EncodedFrame>;
    /// Encodes a frame whose packed channel order is `format`. Encoders without
    /// native support pay a correctness-preserving swizzle here; hot Windows
    /// backends override this to consume native DXGI BGRA directly.
    fn encode_format(
        &mut self,
        image: &RgbaFrame<'_>,
        format: PixelFormat,
    ) -> Result<EncodedFrame> {
        if format == PixelFormat::Rgba {
            return self.encode(image);
        }
        let mut rgba = Vec::with_capacity(image.as_raw().len());
        for pixel in image.as_raw().chunks_exact(4) {
            rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
        let converted = RgbaFrame::from_raw(image.width(), image.height(), rgba.as_slice())
            .context("invalid BGRA frame dimensions")?;
        self.encode(&converted)
    }
    /// Encodes with a per-macroblock `1 = provably constant, 0 = inspect`
    /// hint map in row-major 16x16 macroblock order. Encoders without a fast
    /// constant-block path ignore it.
    fn encode_format_with_constant_mb(
        &mut self,
        image: &RgbaFrame<'_>,
        format: PixelFormat,
        _constant_mb: Option<&[u8]>,
    ) -> Result<EncodedFrame> {
        self.encode_format(image, format)
    }
    fn encode_shared_cpu(
        &mut self,
        frame: &SharedCpuFrame,
        format: PixelFormat,
        constant_mb: Option<&[u8]>,
    ) -> Result<EncodedFrame> {
        self.encode_format_with_constant_mb(&frame.view()?, format, constant_mb)
    }
    /// Attempts a platform-native zero-copy encode. `Ok(None)` means this backend
    /// only accepts CPU pixels and the caller should materialize its fallback frame.
    #[cfg(target_os = "macos")]
    fn encode_native_macos(&mut self, _frame: &NativeVideoFrame) -> Result<Option<EncodedFrame>> {
        Ok(None)
    }
    /// Includes temporary CPU-upload fallback while GPU input can recover.
    #[cfg(target_os = "windows")]
    fn supports_d3d11(&self) -> bool {
        false
    }
    /// Encodes a GPU-resident BGRA texture without a CPU readback when the
    /// backend supports it. `Ok(None)` means the active backend has no
    /// GPU-direct input path and the caller should use its CPU fallback.
    #[cfg(target_os = "windows")]
    fn encode_d3d11(
        &mut self,
        _gpu: &crate::windows_gpu::GpuTexture,
        _target_width: u32,
        _target_height: u32,
    ) -> Result<Option<EncodedFrame>> {
        Ok(None)
    }
    #[cfg(target_os = "windows")]
    fn encode_shared_d3d11(
        &mut self,
        gpu: &GpuFrameRef,
        width: u32,
        height: u32,
    ) -> Result<Option<EncodedFrame>> {
        self.encode_d3d11(gpu, width, height)
    }
    #[cfg(target_os = "windows")]
    fn device_lost(&mut self) {
        self.force_keyframe();
    }
    /// (tier, switches) for encoders with content-driven parameter negotiation.
    fn adapt_state(&self) -> Option<(u8, u32)> {
        None
    }
    /// Number of input/output frames currently buffered inside the encoder.
    fn buffered_frames(&self) -> usize {
        0
    }
    /// Waits briefly for a frame that was submitted earlier. Never submits
    /// input. `None` means that the frame may need more input to come out.
    fn finish_buffered(&mut self) -> Result<Option<EncodedFrame>> {
        Ok(None)
    }
    /// Equivalent to `is_keyframe` for the last non-empty output, when known.
    fn last_frame_is_keyframe(&self) -> Option<bool> {
        None
    }

    fn software_backend(&self) -> (&'static str, &'static str) {
        ("OpenH264", "software-openh264")
    }
}

#[derive(Clone, Copy)]
struct EncoderSettings {
    codec: VideoCodec,
    h264_high: bool,
    h264_cabac: bool,
    /// The `full-color` Lab is on and the viewer shows 4:4:4. Only NVENC on Windows uses it.
    #[cfg_attr(not(windows), allow(dead_code))]
    full_color: bool,
    bitrate_kbps: u32,
    max_fps: u16,
    latency_mode: LatencyMode,
}

type OpenEncoder = fn(EncoderSettings, (u32, u32)) -> Result<Box<dyn FrameEncoder>>;

struct HardwareBackend {
    id: &'static str,
    name: &'static str,
    codecs: &'static [VideoCodec],
    open: OpenEncoder,
}

macro_rules! hardware_backend {
    ($id:literal, $name:literal, $encoder:path, codecs: [$($codec:ident),+]) => {
        HardwareBackend {
            id: $id,
            name: $name,
            codecs: &[$(VideoCodec::$codec),+],
            open: |settings, dimensions| {
                Ok(Box::new(<$encoder>::with_codec(
                    settings.codec,
                    settings.h264_high,
                    settings.bitrate_kbps,
                    settings.max_fps,
                    settings.latency_mode,
                    dimensions,
                )?))
            },
        }
    };
    ($id:literal, $name:literal, $encoder:path) => {
        HardwareBackend {
            id: $id,
            name: $name,
            codecs: &[VideoCodec::H264],
            open: |settings, dimensions| {
                Ok(Box::new(<$encoder>::new(
                    settings.bitrate_kbps,
                    settings.max_fps,
                    settings.latency_mode,
                    dimensions,
                )?))
            },
        }
    };
}

const HARDWARE_BACKENDS: &[HardwareBackend] = &[
    #[cfg(target_os = "linux")]
    hardware_backend!("vaapi", "VA-API", crate::linux_encoder::LinuxEncoder),
    #[cfg(target_os = "linux")]
    hardware_backend!(
        "nvenc",
        "NVENC",
        crate::nvenc_encoder::NvencEncoder,
        codecs: [H264, Hevc, Av1]
    ),
    #[cfg(target_os = "macos")]
    hardware_backend!(
        "videotoolbox",
        "VideoToolbox",
        crate::macos_encoder::MacOsEncoder,
        codecs: [H264, Hevc]
    ),
    #[cfg(target_os = "windows")]
    HardwareBackend {
        id: "nvenc",
        name: "NVIDIA NVENC (D3D11)",
        codecs: &[VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1],
        open: |settings, dimensions| {
            Ok(Box::new(
                crate::windows_nvenc::WindowsNvencEncoder::with_codec(
                    settings.codec,
                    settings.h264_high,
                    settings.bitrate_kbps,
                    settings.max_fps,
                    settings.latency_mode,
                    dimensions,
                    settings.full_color,
                )?,
            ))
        },
    },
    #[cfg(target_os = "windows")]
    hardware_backend!(
        "media-foundation",
        "Media Foundation hardware MFT",
        crate::windows_encoder::WindowsEncoder,
        codecs: [H264, Hevc, Av1]
    ),
];

struct ActiveEncoder {
    hardware: Option<&'static HardwareBackend>,
    encoder: Box<dyn FrameEncoder>,
    needs_initial_idr: bool,
}

struct EncoderBackend {
    active: Option<ActiveEncoder>,
    remaining_hardware: &'static [HardwareBackend],
    preference: EncoderPreference,
    settings: EncoderSettings,
    dimensions: (u32, u32),
    network_constrained: bool,
}

/// CABAC is lossless entropy coding, but on dense gameplay its serial encode cost is
/// measurable. Enable it only after sparse content proves both low bit density and
/// large encode headroom, then demote quickly if dense motion returns.
#[derive(Default)]
struct OpenH264CabacPolicy {
    enabled: bool,
    encode_ewma_ns: f64,
    bytes_ewma: f64,
    ease_frames: u32,
    stress_frames: u32,
    cooldown: u32,
    switches: u32,
}

impl OpenH264CabacPolicy {
    const PROMOTE_FRAMES: u32 = 30;
    // Dense motion must persist for half a second before paying for another IDR.
    const DEMOTE_FRAMES: u32 = 30;
    const SWITCH_COOLDOWN: u32 = 60;
    const EWMA_ALPHA: f64 = 0.2;
    // Measured 5px/frame scrolling is ~0.044 bits/pixel at 960x720 while
    // continuous Skydiver gameplay is ~0.20. CABAC saves 32% in the sparse
    // case but costs encode time without a 20% win in the dense case.
    const TRIVIAL_BITS_PER_PIXEL: f64 = 0.10;
    // Bit density alone stops being a content signal once rate control binds:
    // dense 1080p video at a few Mbps also has low bits/pixel. Sparse content
    // leaves most of the per-frame bitrate budget unused, while dense content
    // presses against it.
    const TRIVIAL_RATE_OCCUPANCY: f64 = 0.65;

    fn observe(
        &mut self,
        encode_ns: u64,
        au_bytes: usize,
        budget_ns: f64,
        pixel_count: f64,
        rate_budget_bytes: f64,
        keyframe: bool,
    ) -> Option<bool> {
        self.cooldown = self.cooldown.saturating_add(1);
        if keyframe || au_bytes == 0 {
            return None;
        }
        let encode = encode_ns as f64;
        let bytes = au_bytes as f64;
        if self.bytes_ewma == 0.0 {
            self.encode_ewma_ns = encode;
            self.bytes_ewma = bytes;
        } else {
            self.encode_ewma_ns += (encode - self.encode_ewma_ns) * Self::EWMA_ALPHA;
            self.bytes_ewma += (bytes - self.bytes_ewma) * Self::EWMA_ALPHA;
        }
        let sparse_bytes = |bytes: f64| {
            bytes * 8.0 / pixel_count < Self::TRIVIAL_BITS_PER_PIXEL
                && bytes < rate_budget_bytes * Self::TRIVIAL_RATE_OCCUPANCY
        };
        let trivial_content = sparse_bytes(self.bytes_ewma);
        let trivial_frame = sparse_bytes(bytes);
        if self.enabled {
            if !trivial_frame || !trivial_content || self.encode_ewma_ns > 0.55 * budget_ns {
                self.ease_frames = 0;
                self.stress_frames = self.stress_frames.saturating_add(1);
                if self.stress_frames >= Self::DEMOTE_FRAMES {
                    return Some(false);
                }
            } else {
                self.stress_frames = 0;
            }
            return None;
        }
        if trivial_content && self.encode_ewma_ns < 0.30 * budget_ns {
            self.stress_frames = 0;
            self.ease_frames = self.ease_frames.saturating_add(1);
            if self.ease_frames >= Self::PROMOTE_FRAMES
                && (self.switches == 0 || self.cooldown >= Self::SWITCH_COOLDOWN)
            {
                return Some(true);
            }
        } else {
            self.ease_frames = 0;
            self.stress_frames = 0;
        }
        None
    }

    fn committed(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.ease_frames = 0;
        self.stress_frames = 0;
        self.cooldown = 0;
        self.switches += 1;
    }

    fn failed(&mut self) {
        self.ease_frames = 0;
        self.stress_frames = 0;
        self.cooldown = 0;
    }
}

struct SoftwareEncoder {
    encoder: Encoder,
    bitrate_kbps: u32,
    max_fps: u16,
    latency_mode: LatencyMode,
    h264_cabac: bool,
    cabac_policy: OpenH264CabacPolicy,
    expect_keyframe: bool,
    dimensions: Option<(u32, u32)>,
    yuv: Option<I420Frame>,
    color_convert_ns: u64,
    #[cfg(test)]
    cabac_encode_time_override_ns: Option<u64>,
}

struct I420Frame {
    width: usize,
    height: usize,
    bytes: Vec<u8>,
}

// The scrolling-frame benchmark supports a lower crossover on Apple Silicon.
const I420_PARALLEL_PIXEL_THRESHOLD: usize =
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        960 * 540
    } else {
        1_920 * 1_080
    };
const I420_MAX_CONVERT_THREADS: usize = 4;
static I420_BAND_POOL: OnceLock<I420BandPool> = OnceLock::new();

struct I420BandJob {
    rgba: *const [u8],
    luma: *mut [u8],
    u: *mut [u8],
    v: *mut [u8],
    width: usize,
    height: usize,
    format: PixelFormat,
    #[cfg(test)]
    panic: bool,
}

// SAFETY: I420BandPool::convert creates jobs from disjoint, even-row slices. Its
// I420BandFrame guard waits for every job before those slices can expire or be reused.
unsafe impl Send for I420BandJob {}

impl I420BandJob {
    // SAFETY: The caller must keep these buffers live and exclusively reserve
    // the output band until this method returns. Each job is consumed only once.
    unsafe fn convert(self) -> Result<()> {
        // SAFETY: These pointers retain the original slices' lengths. The output
        // bands are disjoint, and I420BandFrame keeps their buffers live until completion.
        let (rgba, luma, u, v) =
            unsafe { (&*self.rgba, &mut *self.luma, &mut *self.u, &mut *self.v) };
        convert_i420_band(rgba, luma, u, v, self.width, self.height, self.format)
    }
}

#[derive(Default)]
struct I420BandState {
    jobs: [Option<I420BandJob>; I420_MAX_CONVERT_THREADS - 1],
    pending: usize,
    error: Option<anyhow::Error>,
}

#[derive(Default)]
struct I420BandWorkers {
    state: Mutex<I420BandState>,
    ready: Condvar,
    done: Condvar,
}

struct I420BandPool {
    caller: Mutex<()>,
    shared: Arc<I420BandWorkers>,
    workers: usize,
}

impl I420BandPool {
    fn new() -> Self {
        let threads = std::thread::available_parallelism()
            .map_or(1, |count| count.get().min(I420_MAX_CONVERT_THREADS));
        Self::with_threads(threads)
    }

    fn with_threads(threads: usize) -> Self {
        Self::with_spawner(threads, spawn_i420_worker)
    }

    fn with_spawner(
        threads: usize,
        mut spawn: impl FnMut(Arc<I420BandWorkers>, usize) -> std::io::Result<()>,
    ) -> Self {
        let mut pool = Self {
            caller: Mutex::new(()),
            shared: Arc::default(),
            workers: 0,
        };
        for index in 0..threads.clamp(1, I420_MAX_CONVERT_THREADS) - 1 {
            if spawn(Arc::clone(&pool.shared), index).is_err() {
                // Keep any workers already started, or fall back to the caller.
                break;
            }
            pool.workers += 1;
        }
        pool
    }

    fn convert(&self, rgba: &[u8], output: &mut I420Frame, format: PixelFormat) -> Result<()> {
        let (width, height) = (output.width, output.height);
        if self.workers == 0 {
            return output.read_pixels_rect(rgba, format, 0, 0, width, height);
        }
        let pixels = width * height;
        let (luma, chroma) = output.bytes.split_at_mut(pixels);
        let (u, v) = chroma.split_at_mut(pixels / 4);
        // Serialize frames so no call can overwrite another call's jobs/results.
        // Keep this guard alive through conversion and every error/unwind path.
        let mut frame = I420BandFrame {
            shared: &self.shared,
            _caller: self.caller.lock().unwrap_or_else(PoisonError::into_inner),
            complete: false,
        };
        let pairs_per_band = (height / 2).div_ceil(self.workers + 1);
        let mut bands = rgba
            .chunks(pairs_per_band * 2 * width * 4)
            .zip(luma.chunks_mut(pairs_per_band * 2 * width))
            .zip(u.chunks_mut(pairs_per_band * width / 2))
            .zip(v.chunks_mut(pairs_per_band * width / 2));
        let (((first_rgba, first_luma), first_u), first_v) = bands.next().expect("non-empty frame");
        let mut jobs = [const { None }; I420_MAX_CONVERT_THREADS - 1];
        let mut pending = 0;
        for (index, (((rgba, luma), u), v)) in bands.enumerate() {
            jobs[index] = Some(I420BandJob {
                rgba: rgba as *const [u8],
                luma: luma as *mut [u8],
                u: u as *mut [u8],
                v: v as *mut [u8],
                width,
                height: luma.len() / width,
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
        let first_height = first_luma.len() / width;
        let result = convert_i420_band(
            first_rgba,
            first_luma,
            first_u,
            first_v,
            width,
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

struct I420BandFrame<'a> {
    shared: &'a I420BandWorkers,
    _caller: MutexGuard<'a, ()>,
    complete: bool,
}

impl I420BandFrame<'_> {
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

impl Drop for I420BandFrame<'_> {
    fn drop(&mut self) {
        if !self.complete {
            drop(self.wait());
        }
    }
}

fn spawn_i420_worker(shared: Arc<I420BandWorkers>, index: usize) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name(format!("i420-band-{index}"))
        .spawn(move || i420_band_worker(&shared, index))
        .map(drop)
}

fn i420_band_worker(shared: &I420BandWorkers, index: usize) {
    loop {
        let job = {
            let state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            let mut state = shared
                .ready
                .wait_while(state, |state| state.jobs[index].is_none())
                .unwrap_or_else(PoisonError::into_inner);
            state.jobs[index].take().expect("worker has a job")
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(test)]
            if job.panic {
                panic!("injected I420 worker panic");
            }
            // SAFETY: The publishing caller holds I420BandFrame until all jobs finish.
            unsafe { job.convert() }
        }))
        .unwrap_or_else(|payload| {
            // A custom panic payload could panic again in Drop. Do not let it
            // kill a persistent worker and strand this or a later frame.
            std::mem::forget(payload);
            Err(anyhow::anyhow!("I420 worker panicked"))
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

fn convert_i420_band(
    pixels_in: &[u8],
    y: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    band_height: usize,
    format: PixelFormat,
) -> Result<()> {
    let chroma_stride = width / 2;
    let mut planar = yuv::YuvPlanarImageMut {
        y_plane: yuv::BufferStoreMut::Borrowed(y),
        y_stride: width as u32,
        u_plane: yuv::BufferStoreMut::Borrowed(u),
        u_stride: chroma_stride as u32,
        v_plane: yuv::BufferStoreMut::Borrowed(v),
        v_stride: chroma_stride as u32,
        width: width as u32,
        height: band_height as u32,
    };
    let stride = (width * 4) as u32;
    let result = match format {
        PixelFormat::Rgba => yuv::rgba_to_yuv420(
            &mut planar,
            pixels_in,
            stride,
            yuv::YuvRange::Limited,
            yuv::YuvStandardMatrix::Bt601,
            yuv::YuvConversionMode::Balanced,
        ),
        PixelFormat::Bgra => yuv::bgra_to_yuv420(
            &mut planar,
            pixels_in,
            stride,
            yuv::YuvRange::Limited,
            yuv::YuvStandardMatrix::Bt601,
            yuv::YuvConversionMode::Balanced,
        ),
    };
    result.map_err(|error| anyhow!("pixel input to I420 conversion failed: {error}"))?;
    Ok(())
}

impl I420Frame {
    fn new(width: usize, height: usize) -> Result<Self> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            bail!("I420 dimensions must be non-zero and even");
        }
        let pixels = width
            .checked_mul(height)
            .context("I420 dimensions overflow")?;
        let length = pixels
            .checked_add(pixels / 2)
            .context("I420 size overflows")?;
        Ok(Self {
            width,
            height,
            bytes: vec![0; length],
        })
    }

    #[cfg(test)]
    fn read_rgba(&mut self, rgba: &[u8]) -> Result<()> {
        self.read_pixels(rgba, PixelFormat::Rgba)
    }

    fn read_pixels(&mut self, pixels_in: &[u8], format: PixelFormat) -> Result<()> {
        let pixels = self.width * self.height;
        if Some(pixels_in.len()) != pixels.checked_mul(4) {
            bail!("pixel buffer does not match I420 dimensions");
        }
        if pixels < I420_PARALLEL_PIXEL_THRESHOLD || self.height < 64 {
            return self.read_pixels_rect(pixels_in, format, 0, 0, self.width, self.height);
        }
        // Persistent workers split on even rows so each 2x2 chroma block stays
        // in one band. Dispatch uses a fixed array and allocates no frame jobs.
        I420_BAND_POOL
            .get_or_init(I420BandPool::new)
            .convert(pixels_in, self, format)
    }

    /// Converts one even-aligned rectangle while preserving the rest of the
    /// persistent I420 image. H.264 4:2:0 chroma is computed independently
    /// per 2x2 pixel block, so this is bit-identical to a full-frame conversion
    /// when every changed pixel is inside the rectangle set.
    fn read_pixels_rect(
        &mut self,
        pixels_in: &[u8],
        format: PixelFormat,
        left: usize,
        top: usize,
        right: usize,
        bottom: usize,
    ) -> Result<()> {
        let pixels = self.width * self.height;
        if Some(pixels_in.len()) != pixels.checked_mul(4) {
            bail!("pixel buffer does not match I420 dimensions");
        }
        if !left.is_multiple_of(2)
            || !top.is_multiple_of(2)
            || !right.is_multiple_of(2)
            || !bottom.is_multiple_of(2)
            || right > self.width
            || bottom > self.height
            || left >= right
            || top >= bottom
        {
            bail!("invalid partial I420 conversion rectangle");
        }
        // `yuv` walks stride-sized rows and therefore needs the padding after
        // the final row to exist in the slice, even though it converts only
        // `right - left` pixels. For a rectangle ending at the bottom edge
        // that padding is outside the frame unless the slice starts at the
        // left edge. Convert the preceding rows at their original width so
        // tall damage strips only widen for their final two rows.
        let top = if bottom == self.height && left != 0 && bottom - top > 2 {
            self.read_pixels_rect(pixels_in, format, left, top, right, bottom - 2)?;
            bottom - 2
        } else {
            top
        };
        let left = if bottom == self.height { 0 } else { left };
        let (y, uv) = self.bytes.split_at_mut(pixels);
        let (u, v) = uv.split_at_mut(pixels / 4);
        let width = right - left;
        let height = bottom - top;
        let chroma_left = left / 2;
        let chroma_top = top / 2;
        let chroma_stride = self.width / 2;
        let y_offset = top * self.width + left;
        let chroma_offset = chroma_top * chroma_stride + chroma_left;
        let input_offset = (top * self.width + left) * 4;
        // `yuv` iterates whole stride-sized rows. Cap each slice at the end of
        // the rectangle's last row; passing the rest of the frame silently
        // converts those trailing rows too and erases the partial-conversion
        // win. Row padding itself is present but not converted because the
        // explicit rectangle width is narrower than the stride.
        let y_len = height * self.width;
        let chroma_height = height / 2;
        let chroma_len = chroma_height * chroma_stride;
        let mut planar = yuv::YuvPlanarImageMut {
            y_plane: yuv::BufferStoreMut::Borrowed(&mut y[y_offset..y_offset + y_len]),
            y_stride: self.width as u32,
            u_plane: yuv::BufferStoreMut::Borrowed(
                &mut u[chroma_offset..chroma_offset + chroma_len],
            ),
            u_stride: chroma_stride as u32,
            v_plane: yuv::BufferStoreMut::Borrowed(
                &mut v[chroma_offset..chroma_offset + chroma_len],
            ),
            v_stride: chroma_stride as u32,
            width: width as u32,
            height: height as u32,
        };
        let stride = (self.width * 4) as u32;
        let input_len = height * self.width * 4;
        let input = &pixels_in[input_offset..input_offset + input_len];
        let result = match format {
            PixelFormat::Rgba => yuv::rgba_to_yuv420(
                &mut planar,
                input,
                stride,
                yuv::YuvRange::Limited,
                yuv::YuvStandardMatrix::Bt601,
                yuv::YuvConversionMode::Balanced,
            ),
            PixelFormat::Bgra => yuv::bgra_to_yuv420(
                &mut planar,
                input,
                stride,
                yuv::YuvRange::Limited,
                yuv::YuvStandardMatrix::Bt601,
                yuv::YuvConversionMode::Balanced,
            ),
        };
        result.map_err(|error| anyhow!("pixel input to I420 conversion failed: {error}"))?;
        Ok(())
    }

    /// Converts only macroblocks marked dirty (`0`) in a row-major 16x16
    /// constant map. Fragmented or large damage falls back to the exact
    /// full-frame path; an empty damage set is a conversion no-op.
    fn read_pixels_constant_mb(
        &mut self,
        pixels_in: &[u8],
        format: PixelFormat,
        constant_mb: &[u8],
    ) -> Result<()> {
        let mb_width = self.width.div_ceil(16);
        let mb_height = self.height.div_ceil(16);
        if constant_mb.len() != mb_width * mb_height {
            bail!("constant macroblock map does not match I420 dimensions");
        }
        let dirty = constant_mb.iter().filter(|value| **value == 0).count();
        if dirty == 0 {
            return Ok(());
        }
        if dirty * 10 >= constant_mb.len() * 3 {
            return self.read_pixels(pixels_in, format);
        }
        // Sparse desktop damage usually forms one scrolling band or a few
        // vertical runs. Keep those on the stack; highly fragmented damage is
        // cheaper as one full-frame conversion than dozens of strided uploads.
        let mut rects = [(0_usize, 0_usize, 0_usize, 0_usize); 32];
        let mut rect_count = 0_usize;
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
                if let Some(rect) = rects[..rect_count]
                    .iter_mut()
                    .find(|rect| rect.0 == start && rect.1 == x && rect.3 == mb_y)
                {
                    rect.3 = mb_y + 1;
                } else {
                    if rect_count == rects.len() {
                        return self.read_pixels(pixels_in, format);
                    }
                    rects[rect_count] = (start, x, mb_y, mb_y + 1);
                    rect_count += 1;
                }
            }
        }
        for (x0, x1, y0, y1) in rects[..rect_count].iter().copied() {
            self.read_pixels_rect(
                pixels_in,
                format,
                (x0 * 16).min(self.width),
                (y0 * 16).min(self.height),
                (x1 * 16).min(self.width),
                (y1 * 16).min(self.height),
            )?;
        }
        Ok(())
    }
}

impl YUVSource for I420Frame {
    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }
    fn strides(&self) -> (usize, usize, usize) {
        (self.width, self.width / 2, self.width / 2)
    }
    fn y(&self) -> &[u8] {
        &self.bytes[..self.width * self.height]
    }
    fn u(&self) -> &[u8] {
        &self.bytes[self.width * self.height..self.width * self.height * 5 / 4]
    }
    fn v(&self) -> &[u8] {
        &self.bytes[self.width * self.height * 5 / 4..]
    }
}

/// Decode-and-compare probe for `media-smoke`: each encoded access unit goes back through
/// OpenH264's decoder and the result is compared (Y+U+V PSNR, dB) against the exact I420
/// the encoder consumed. Opt-in so production sessions pay nothing.
struct PsnrProbe {
    decoder: Decoder,
    scratch: Option<I420Frame>,
    pub decoded: u64,
    pub samples: Vec<f64>,
}

impl PsnrProbe {
    fn new() -> Result<Self> {
        Ok(Self {
            decoder: Decoder::new().context("H.264 decoder is unavailable")?,
            scratch: None,
            decoded: 0,
            samples: Vec::new(),
        })
    }

    fn observe(&mut self, image: &RgbaFrame<'_>, format: PixelFormat, access_unit: &[u8]) {
        if let Err(error) = self.observe_inner(image, format, access_unit) {
            tracing::debug!(%error, "psnr probe skipped a frame");
        }
    }

    fn observe_inner(
        &mut self,
        image: &RgbaFrame<'_>,
        format: PixelFormat,
        access_unit: &[u8],
    ) -> Result<()> {
        let dimensions = (image.width() as usize, image.height() as usize);
        if self
            .scratch
            .as_ref()
            .is_none_or(|frame| (frame.width, frame.height) != dimensions)
        {
            self.scratch = Some(I420Frame::new(dimensions.0, dimensions.1)?);
        }
        let source = self
            .scratch
            .as_mut()
            .context("I420 buffer is unavailable")?;
        source.read_pixels(image.as_raw(), format)?;
        let Some(decoded) = self
            .decoder
            .decode(access_unit)
            .context("H.264 decode failed")?
        else {
            return Ok(());
        };
        if decoded.dimensions() != dimensions {
            return Ok(());
        }
        self.decoded += 1;
        self.samples.push(i420_psnr(source, &decoded));
        Ok(())
    }
}

fn plane_mse(
    source: &[u8],
    source_stride: usize,
    decoded: &[u8],
    decoded_stride: usize,
    width: usize,
    height: usize,
) -> f64 {
    let mut sum = 0f64;
    for row in 0..height {
        let source_row = &source[row * source_stride..row * source_stride + width];
        let decoded_row = &decoded[row * decoded_stride..row * decoded_stride + width];
        for (&a, &b) in source_row.iter().zip(decoded_row.iter()) {
            let d = f64::from(a) - f64::from(b);
            sum += d * d;
        }
    }
    sum
}

/// PSNR (dB) over all three I420 planes; identical frames report the 99dB cap.
fn i420_psnr(source: &I420Frame, decoded: &impl YUVSource) -> f64 {
    let (width, height) = source.dimensions();
    let (sy, su, sv) = decoded.strides();
    let pixels = (width * height) as f64;
    let mse_sum = plane_mse(source.y(), width, decoded.y(), sy, width, height)
        + plane_mse(
            source.u(),
            width / 2,
            decoded.u(),
            su,
            width / 2,
            height / 2,
        )
        + plane_mse(
            source.v(),
            width / 2,
            decoded.v(),
            sv,
            width / 2,
            height / 2,
        );
    let mse = mse_sum / (pixels * 1.5);
    if mse <= 0.0 {
        99.0
    } else {
        10.0 * (255.0_f64 * 255.0 / mse).log10()
    }
}

impl CaptureEncoder {
    #[allow(clippy::too_many_arguments)]
    pub fn primary(
        max_bitrate_kbps: u32,
        max_fps: u16,
        max_width: u32,
        max_height: u32,
        latency_mode: LatencyMode,
        encoder_preference: EncoderPreference,
        codec: VideoCodec,
        h264_high: bool,
        h264_cabac: bool,
        full_color: bool,
        stats: Arc<PipelineStats>,
    ) -> Result<Self> {
        let monitors = Monitor::all().context("screen capture is unavailable")?;
        let monitor = monitors
            .iter()
            .find(|monitor| monitor.is_primary().unwrap_or(false))
            .or_else(|| monitors.first())
            .cloned()
            .context("no display is available")?;
        let (initial_width, initial_height) = fit_dimensions(
            monitor
                .width()
                .context("cannot read primary display width")?,
            monitor
                .height()
                .context("cannot read primary display height")?,
            max_width,
            max_height,
        );
        let settings = EncoderSettings {
            codec,
            h264_high,
            h264_cabac,
            full_color,
            bitrate_kbps: max_bitrate_kbps,
            max_fps,
            latency_mode,
        };
        #[cfg(target_os = "macos")]
        let (encoder, started_capture) = {
            if !macos_capture::ScreenRecorder::supported() {
                bail!("ScreenCaptureKit display capture is unavailable on this macOS version");
            }
            let latest_frame = Arc::new(LatestFrame {
                stats,
                ..Default::default()
            });
            let (recorder, capture_start) = macos_capture::ScreenRecorder::start(
                monitor.id()?,
                &latest_frame,
                Some((max_width, max_height)),
            )
            .context("ScreenCaptureKit display capture failed")?;
            // ScreenCaptureKit startup is asynchronous. Build the encoder while the
            // stream start completion and first frame are in flight, then preserve the
            // same validation gates before reporting capture startup success.
            let encoder = EncoderBackend::new_for_codec(
                settings,
                encoder_preference,
                (initial_width, initial_height),
            );
            let capture_started = capture_start.wait().context("starting ScreenCaptureKit");
            let encoder = encoder?;
            capture_started?;
            recorder.wait_initial_frame(&latest_frame)?;
            let capture = (
                Some(CaptureRecorder::ScreenCaptureKit(recorder)),
                latest_frame,
                None,
            );
            (encoder, capture)
        };
        #[cfg(not(target_os = "macos"))]
        let (encoder, started_capture) = {
            let encoder = EncoderBackend::new_for_codec(
                settings,
                encoder_preference,
                (initial_width, initial_height),
            )?;
            let capture = start_capture(&monitor, stats, Some((max_width, max_height)), &encoder)?;
            (encoder, capture)
        };
        let display_id = monitor
            .id()
            .context("cannot read primary display identifier")?
            .to_string();
        let (recorder, latest_frame, forwarder) = started_capture;
        #[cfg(windows)]
        set_cursor_area(&latest_frame.stats, &monitor);
        Ok(Self {
            recorder,
            forwarder,
            latest_frame,
            display_id,
            encoder,
            psnr: None,
            resizer: resize::RgbaResizer::default(),
            constant_mb_scratch: Vec::new(),
            #[cfg(target_os = "windows")]
            gpu_recovery: Default::default(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn from_injected(
        source_width: u32,
        source_height: u32,
        latest_frame: Arc<LatestFrame>,
        max_bitrate_kbps: u32,
        max_fps: u16,
        max_width: u32,
        max_height: u32,
        latency_mode: LatencyMode,
        encoder_preference: EncoderPreference,
        codec: VideoCodec,
        h264_high: bool,
        h264_cabac: bool,
        full_color: bool,
    ) -> Result<Self> {
        let (initial_width, initial_height) =
            fit_dimensions(source_width, source_height, max_width, max_height);
        let encoder = EncoderBackend::new_for_codec(
            EncoderSettings {
                codec,
                h264_high,
                h264_cabac,
                full_color,
                bitrate_kbps: max_bitrate_kbps,
                max_fps,
                latency_mode,
            },
            encoder_preference,
            (initial_width, initial_height),
        )?;
        Ok(Self {
            recorder: None,
            forwarder: None,
            latest_frame,
            display_id: "injected".to_owned(),
            encoder,
            psnr: None,
            resizer: resize::RgbaResizer::default(),
            constant_mb_scratch: Vec::new(),
            #[cfg(target_os = "windows")]
            gpu_recovery: Default::default(),
        })
    }

    fn select_display(&mut self, display_id: &str) -> crate::server::DisplaySelectionResult {
        let accepted = match self.try_select_display(display_id) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(display_id, %error, "display switch rejected; retaining current capture");
                false
            }
        };
        crate::server::DisplaySelectionResult {
            requested_id: display_id.to_owned(),
            selected_id: self.current_display_id().to_owned(),
            accepted,
        }
    }

    fn try_select_display(&mut self, display_id: &str) -> Result<()> {
        if display_id == self.display_id {
            return Ok(());
        }
        if display_id.len() > 128 {
            bail!("display identifier is too long");
        }
        let monitor = Monitor::all()
            .context("cannot enumerate displays for capture")?
            .into_iter()
            .find(|monitor| monitor.id().is_ok_and(|id| id.to_string() == display_id))
            .context("selected display is unavailable")?;
        // Start the replacement while the current recorder is still valid. If the new display
        // cannot be opened, the caller keeps the current stream instead of losing video merely
        // because a display-selection request was invalid or temporarily unavailable.
        let (recorder, latest_frame, forwarder) = start_capture(
            &monitor,
            self.latest_frame.stats.clone(),
            None,
            &self.encoder,
        )?;
        self.latest_frame.stopped.store(true, Ordering::Release);
        if let Some(old_recorder) = self.recorder.take() {
            old_recorder.stop();
        }
        if let Some(old_forwarder) = self.forwarder.take() {
            let _ = old_forwarder.join();
        }
        self.recorder = recorder;
        self.forwarder = forwarder;
        self.latest_frame = latest_frame;
        #[cfg(windows)]
        set_cursor_area(&self.latest_frame.stats, &monitor);
        self.display_id = display_id.to_owned();
        self.encoder.force_keyframe();
        Ok(())
    }

    fn current_display_id(&self) -> &str {
        &self.display_id
    }

    fn adapt_state(&self) -> Option<(u8, u32)> {
        self.encoder.adapt_state()
    }

    pub fn enable_psnr_probe(&mut self) -> Result<()> {
        self.psnr = Some(PsnrProbe::new()?);
        Ok(())
    }

    pub fn psnr_report(&self) -> Option<(u64, &[f64])> {
        self.psnr
            .as_ref()
            .map(|probe| (probe.decoded, probe.samples.as_slice()))
    }

    pub fn apply_bitrate_estimate(
        &mut self,
        estimate_kbps: u32,
        ceiling_kbps: u32,
    ) -> Result<bool> {
        self.encoder
            .apply_bitrate_estimate(estimate_kbps, ceiling_kbps)
    }

    fn next_access_unit_with_timings(
        &mut self,
        max_width: u32,
        max_height: u32,
    ) -> Result<(EncodedFrame, TimingSample, bool)> {
        let (captured, fresh) = self.latest_frame.take(Duration::from_secs(5))?;
        let damage = if fresh {
            captured.dirty_rects.as_deref().map(Vec::as_slice)
        } else {
            // Timed-out smoke re-encodes repeat the exact pixels of the prior
            // encode, so every macroblock is provably constant.
            Some(&[][..])
        };
        let (encoded, timing) =
            self.encode_captured_frame_with_damage(&captured, max_width, max_height, damage)?;
        Ok((encoded, timing, fresh))
    }

    #[cfg(target_os = "windows")]
    fn update_gpu_capture_policy(&self) {
        if !self.encoder.supports_gpu_capture() {
            self.latest_frame
                .gpu_capture_disabled
                .store(true, Ordering::Release);
        }
    }

    #[cfg(test)]
    fn encode_captured_frame(
        &mut self,
        captured: &Arc<CapturedFrame>,
        max_width: u32,
        max_height: u32,
    ) -> Result<(EncodedFrame, TimingSample)> {
        self.encode_captured_frame_with_damage(
            captured,
            max_width,
            max_height,
            captured.dirty_rects.as_deref().map(Vec::as_slice),
        )
    }

    fn encode_captured_frame_with_damage(
        &mut self,
        captured: &Arc<CapturedFrame>,
        max_width: u32,
        max_height: u32,
        dirty_rects: Option<&[DirtyRect]>,
    ) -> Result<(EncodedFrame, TimingSample)> {
        #[cfg(target_os = "windows")]
        if let Some(gpu) = captured.gpu.as_deref()
            && !self.gpu_recovery.accepts(gpu.device().device())
        {
            return Ok(Self::dropped_gpu_frame(captured, max_width, max_height));
        }
        let result = self.encode_captured_frame_inner(captured, max_width, max_height, dirty_rects);
        #[cfg(target_os = "windows")]
        if let Err(error) = &result
            && error.is::<crate::windows_gpu::TextureUnavailable>()
        {
            // A busy texture cannot safely be read back for CPU fallback either.
            return Ok(Self::dropped_gpu_frame(captured, max_width, max_height));
        }
        #[cfg(target_os = "windows")]
        if let Err(error) = &result
            && crate::windows_gpu::is_device_lost(
                error,
                captured.gpu.as_deref().map(|gpu| gpu.device().as_ref()),
            )
        {
            tracing::warn!(%error, "GPU device lost; resetting encoder and dropping stale frames");
            // Hold the old COM device so its identity cannot be reused while we
            // reject cached frames. The Windows encoder binds the replacement
            // capture device on its next input and creates a new MFT session.
            if let Some(gpu) = captured.gpu.as_deref()
                && gpu.device().check_health().is_err()
            {
                self.gpu_recovery.record_loss(gpu.device().device().clone());
            }
            if let Some(active) = self.encoder.active.as_mut() {
                active.needs_initial_idr = true;
                active.encoder.device_lost();
            }
            return Ok(Self::dropped_gpu_frame(captured, max_width, max_height));
        }
        result
    }

    #[cfg(target_os = "windows")]
    fn dropped_gpu_frame(
        captured: &CapturedFrame,
        max_width: u32,
        max_height: u32,
    ) -> (EncodedFrame, TimingSample) {
        let (width, height) = captured.content_dimensions();
        let (width, height) = fit_dimensions(width, height, max_width, max_height);
        (
            EncodedFrame {
                bytes: Vec::new(),
                width,
                height,
            },
            TimingSample {
                capture_to_encode: captured.captured_at.elapsed(),
                encode: Duration::ZERO,
                queue: Duration::ZERO,
            },
        )
    }

    fn encode_captured_frame_inner(
        &mut self,
        captured: &Arc<CapturedFrame>,
        max_width: u32,
        max_height: u32,
        dirty_rects: Option<&[DirtyRect]>,
    ) -> Result<(EncodedFrame, TimingSample)> {
        let CapturedFrame {
            frame,
            format,
            captured_at,
            ..
        } = captured.as_ref();
        #[cfg(target_os = "linux")]
        let trace_started = trace::now();
        let preprocess_started = Instant::now();
        self.latest_frame.stats.queue_ns.fetch_add(
            preprocess_started
                .saturating_duration_since(*captured_at)
                .as_nanos() as u64,
            Ordering::Relaxed,
        );
        let source_width = frame.width;
        let source_height = frame.height;
        let (content_width, content_height) = captured.content_dimensions();
        let (target_width, target_height) =
            fit_dimensions(content_width, content_height, max_width, max_height);
        if target_width == 0
            || target_height == 0
            || target_width % 2 != 0
            || target_height % 2 != 0
        {
            bail!("captured display dimensions must be non-zero and even");
        }

        #[cfg(target_os = "macos")]
        if captured.native.is_some()
            && let Some(recorder) = self.recorder.as_mut()
            && let Err(error) = recorder.set_screen_output_dimensions(target_width, target_height)
        {
            tracing::debug!(%error, "ScreenCaptureKit resize update failed; using CPU fallback");
        }

        #[cfg(target_os = "macos")]
        if target_width == source_width
            && target_height == source_height
            && let Some(native) = captured.native.as_ref()
        {
            let encode_started = Instant::now();
            let color_before = self.encoder.color_convert_ns();
            if let Some(encoded) = self.encoder.encode_native_macos(native)? {
                let encoded_at = Instant::now();
                if let Some(probe) = self.psnr.as_mut() {
                    let source_frame = native.to_bgra_frame()?;
                    let source = rgba_view(&source_frame)?;
                    probe.observe(&source, PixelFormat::Bgra, &encoded.bytes);
                }
                self.latest_frame.stats.preprocess_ns.fetch_add(
                    encode_started.duration_since(preprocess_started).as_nanos() as u64,
                    Ordering::Relaxed,
                );
                self.latest_frame
                    .stats
                    .encode_attempts
                    .fetch_add(1, Ordering::Relaxed);
                self.latest_frame.stats.backend_ns.fetch_add(
                    encoded_at.duration_since(encode_started).as_nanos() as u64,
                    Ordering::Relaxed,
                );
                if self.encoder.selected_hardware().is_some() {
                    self.latest_frame
                        .stats
                        .native_zero_copy_encodes
                        .fetch_add(1, Ordering::Relaxed);
                } else {
                    self.latest_frame.stats.color_convert_ns.fetch_add(
                        self.encoder.color_convert_ns().saturating_sub(color_before),
                        Ordering::Relaxed,
                    );
                }
                if encoded.bytes.is_empty() {
                    self.latest_frame
                        .stats
                        .empty_encodes
                        .fetch_add(1, Ordering::Relaxed);
                }
                return Ok((
                    encoded,
                    TimingSample {
                        capture_to_encode: encoded_at.saturating_duration_since(*captured_at),
                        encode: encoded_at.saturating_duration_since(encode_started),
                        queue: preprocess_started.saturating_duration_since(*captured_at),
                    },
                ));
            }
        }

        #[cfg(target_os = "windows")]
        if self.psnr.is_none()
            && !self
                .latest_frame
                .gpu_capture_disabled
                .load(Ordering::Acquire)
            && let Some(gpu) = captured.gpu.as_ref()
        {
            let encode_started = Instant::now();
            self.latest_frame.stats.preprocess_ns.fetch_add(
                encode_started.duration_since(preprocess_started).as_nanos() as u64,
                Ordering::Relaxed,
            );
            self.latest_frame
                .stats
                .encode_attempts
                .fetch_add(1, Ordering::Relaxed);
            let color_before = self.encoder.color_convert_ns();
            let direct = self
                .encoder
                .encode_d3d11(gpu, target_width, target_height)?;
            if direct.is_none() {
                // Keep GPU input available while a hardware backend retries.
                self.update_gpu_capture_policy();
                self.latest_frame
                    .stats
                    .native_cpu_fallbacks
                    .fetch_add(1, Ordering::Relaxed);
            }
            if let Some(encoded) = direct {
                let encoded_at = Instant::now();
                self.latest_frame.stats.backend_ns.fetch_add(
                    encoded_at.duration_since(encode_started).as_nanos() as u64,
                    Ordering::Relaxed,
                );
                self.latest_frame.stats.color_convert_ns.fetch_add(
                    self.encoder.color_convert_ns().saturating_sub(color_before),
                    Ordering::Relaxed,
                );
                self.latest_frame
                    .stats
                    .native_zero_copy_encodes
                    .fetch_add(1, Ordering::Relaxed);
                if encoded.bytes.is_empty() {
                    self.latest_frame
                        .stats
                        .empty_encodes
                        .fetch_add(1, Ordering::Relaxed);
                }
                return Ok((
                    encoded,
                    TimingSample {
                        capture_to_encode: encoded_at.saturating_duration_since(*captured_at),
                        encode: encoded_at.saturating_duration_since(encode_started),
                        queue: preprocess_started.saturating_duration_since(*captured_at),
                    },
                ));
            }
        }

        let mut fallback = None;
        #[cfg(not(target_os = "windows"))]
        if frame.raw.is_empty()
            && let Some(native) = captured.native.as_ref()
        {
            self.latest_frame
                .stats
                .native_cpu_fallbacks
                .fetch_add(1, Ordering::Relaxed);
            fallback = Some(native.to_bgra_frame()?);
        }
        #[cfg(target_os = "windows")]
        if frame.raw.is_empty()
            && let Some(gpu) = captured.gpu.as_deref()
        {
            fallback = Some(Frame::new(frame.width, frame.height, gpu.read_pixels()?));
        }
        let dimensions = (target_width, target_height);
        let scaled = dimensions != (source_width, source_height);
        let share = self.encoder.selected_hardware().is_some();
        let shared = if share {
            let pixels = if scaled {
                let source = captured.cpu_view(fallback.as_ref())?;
                CpuPixels::Buffer(self.resizer.resize_shared(
                    source.as_raw(),
                    source_width,
                    source_height,
                    target_width,
                    target_height,
                )?)
            } else if let Some(materialized) = fallback.take() {
                CpuPixels::Buffer(Arc::new(materialized.raw))
            } else {
                CpuPixels::Capture(captured.clone())
            };
            Some(SharedCpuFrame { pixels, dimensions })
        } else {
            None
        };
        let image = if let Some(input) = &shared {
            input.view()?
        } else {
            let source = captured.cpu_view(fallback.as_ref())?;
            if scaled {
                let resized = self.resizer.resize_into(
                    source.as_raw(),
                    source_width,
                    source_height,
                    target_width,
                    target_height,
                )?;
                ImageBuffer::from_raw(target_width, target_height, resized)
                    .context("resized capture returned an invalid RGBA frame")?
            } else {
                source
            }
        };
        let (width, height) = image.dimensions();
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
            bail!("captured display dimensions must be non-zero and even");
        }
        #[cfg(target_os = "windows")]
        {
            static DUMP_PATH: OnceLock<Option<String>> = OnceLock::new();
            static DUMPED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let dump_path = DUMP_PATH.get_or_init(|| {
                std::env::var("NANOCTL_DUMP_FRAME")
                    .ok()
                    .filter(|path| !path.is_empty())
            });
            if let Some(path) = dump_path.as_deref() {
                let n = DUMPED.fetch_add(1, Ordering::Relaxed);
                if n < 3 {
                    let p = path.replace(".png", &format!("{n}.png"));
                    if *format == PixelFormat::Bgra {
                        let mut rgba = image.as_raw().to_vec();
                        for pixel in rgba.chunks_exact_mut(4) {
                            pixel.swap(0, 2);
                        }
                        let _ = write_rgba_png(&p, width, height, &rgba);
                    } else {
                        let _ = write_rgba_png(&p, width, height, image.as_raw());
                    }
                }
            }
        }
        let encode_started = Instant::now();
        self.latest_frame.stats.preprocess_ns.fetch_add(
            encode_started.duration_since(preprocess_started).as_nanos() as u64,
            Ordering::Relaxed,
        );
        self.latest_frame
            .stats
            .encode_attempts
            .fetch_add(1, Ordering::Relaxed);
        let color_before = self.encoder.color_convert_ns();
        let capture_was_scaled = captured.content_dimensions() != (source_width, source_height);
        let use_constant_mb = target_width == source_width
            && target_height == source_height
            && constant_mb_map_into(
                &mut self.constant_mb_scratch,
                // Keep sparse CPU uploads in one coordinate space. Capture-side
                // scaling uses a conservative full upload instead.
                if capture_was_scaled {
                    None
                } else {
                    dirty_rects
                },
                source_width,
                source_height,
                target_width,
                target_height,
            );
        let constant_mb = use_constant_mb.then_some(self.constant_mb_scratch.as_slice());
        if shared.is_some() {
            self.latest_frame
                .stats
                .shared_cpu_submissions
                .fetch_add(1, Ordering::Relaxed);
        }
        let encoded = self.encoder.encode_cpu_inner(
            image.dimensions(),
            |encoder| match &shared {
                Some(input) => encoder.encode_shared_cpu(input, *format, constant_mb),
                None => encoder.encode_format_with_constant_mb(&image, *format, constant_mb),
            },
            #[cfg(target_os = "windows")]
            captured.gpu.as_deref().map(|gpu| gpu.device().as_ref()),
        )?;
        let encoded_at = Instant::now();
        if let Some(probe) = self.psnr.as_mut() {
            probe.observe(&image, *format, &encoded.bytes);
        }
        #[cfg(target_os = "windows")]
        self.update_gpu_capture_policy();
        #[cfg(target_os = "linux")]
        trace::encoded(frame, &encoded.bytes, trace_started, trace::now());
        self.latest_frame.stats.backend_ns.fetch_add(
            encoded_at.duration_since(encode_started).as_nanos() as u64,
            Ordering::Relaxed,
        );
        self.latest_frame.stats.color_convert_ns.fetch_add(
            self.encoder.color_convert_ns().saturating_sub(color_before),
            Ordering::Relaxed,
        );
        if encoded.bytes.is_empty() {
            self.latest_frame
                .stats
                .empty_encodes
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok((
            encoded,
            TimingSample {
                capture_to_encode: encoded_at.saturating_duration_since(*captured_at),
                encode: encoded_at.saturating_duration_since(encode_started),
                queue: preprocess_started.saturating_duration_since(*captured_at),
            },
        ))
    }
}

impl CaptureEncoder {
    fn color_convert_ns(&self) -> u64 {
        self.encoder.color_convert_ns()
    }
}

impl EncoderBackend {
    fn adapt_state(&self) -> Option<(u8, u32)> {
        self.active
            .as_ref()
            .and_then(|active| active.encoder.adapt_state())
    }

    fn color_convert_ns(&self) -> u64 {
        self.active
            .as_ref()
            .map_or(0, |active| active.encoder.color_convert_ns())
    }

    fn average_qp(&self) -> Option<u32> {
        self.active.as_ref()?.encoder.average_qp()
    }

    fn new(
        preference: EncoderPreference,
        bitrate_kbps: u32,
        max_fps: u16,
        latency_mode: LatencyMode,
        probe_dimensions: (u32, u32),
    ) -> Result<Self> {
        Self::new_for_codec(
            EncoderSettings {
                codec: VideoCodec::H264,
                h264_high: false,
                h264_cabac: false,
                full_color: false,
                bitrate_kbps,
                max_fps,
                latency_mode,
            },
            preference,
            probe_dimensions,
        )
    }

    fn new_for_codec(
        settings: EncoderSettings,
        preference: EncoderPreference,
        probe_dimensions: (u32, u32),
    ) -> Result<Self> {
        Self::with_hardware(preference, settings, probe_dimensions, HARDWARE_BACKENDS)
    }

    fn with_hardware(
        preference: EncoderPreference,
        settings: EncoderSettings,
        dimensions: (u32, u32),
        hardware: &'static [HardwareBackend],
    ) -> Result<Self> {
        let mut backend = Self {
            active: None,
            remaining_hardware: if matches!(preference, EncoderPreference::Software)
                && matches!(settings.codec, VideoCodec::H264 | VideoCodec::Av1)
            {
                &[]
            } else {
                hardware
            },
            preference,
            settings,
            dimensions,
            network_constrained: false,
        };
        backend.activate_next(None)?;
        Ok(backend)
    }

    fn activate_next(&mut self, mut last_error: Option<anyhow::Error>) -> Result<()> {
        if last_error.is_some() {
            invalidate_encoder_probe_cache();
        }
        #[cfg(windows)]
        if self.settings.codec == VideoCodec::Av2 && last_error.is_none() {
            self.active = Some(ActiveEncoder {
                hardware: None,
                encoder: Box::new(av2_encoder::Encoder::new(self.settings)?),
                needs_initial_idr: true,
            });
            return Ok(());
        }
        // Some drivers support only one active hardware session.
        self.active.take();
        while let Some((hardware, remaining)) = self.remaining_hardware.split_first() {
            self.remaining_hardware = remaining;
            if !hardware.codecs.contains(&self.settings.codec) {
                continue;
            }
            match self.open_hardware(hardware) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    tracing::debug!(backend = hardware.name, error = %error, "hardware encoder unavailable");
                    invalidate_encoder_probe_cache();
                    last_error = Some(error.context(hardware.name));
                }
            }
        }
        let codec = self.settings.codec;
        #[cfg(feature = "svt-av1")]
        if codec == VideoCodec::Av1 && !matches!(self.preference, EncoderPreference::Hardware) {
            match svt_av1_encoder::SvtAv1Encoder::new(
                self.settings.bitrate_kbps,
                self.settings.max_fps,
                self.dimensions,
            ) {
                Ok(mut encoder) => {
                    encoder.set_network_constrained(self.network_constrained);
                    self.active = Some(ActiveEncoder {
                        hardware: None,
                        encoder: Box::new(encoder),
                        needs_initial_idr: true,
                    });
                    return Ok(());
                }
                Err(error) => {
                    tracing::debug!(%error, "SVT-AV1 unavailable; withdrawing AV1");
                    last_error = Some(error.context("software-svt-av1"));
                }
            }
        }
        if codec != VideoCodec::H264 {
            // All allowed backends failed. Fall back at the next negotiation.
            crate::codec::withdraw_host_codec(codec);
            return Err(last_error
                .unwrap_or_else(|| anyhow!("no native {} encoder was compiled", codec.label())))
            .context(format!("no usable {} encoder remains", codec.label()));
        }
        if matches!(self.preference, EncoderPreference::Hardware) {
            return Err(
                last_error.unwrap_or_else(|| anyhow!("no native hardware encoder was compiled"))
            )
            .context("hardware H.264 was required but no usable backend remains");
        }
        if let Some(error) = last_error {
            tracing::debug!(%error, "no usable hardware encoder; using software encoding");
        }
        let mut encoder = Self::software_encoder(
            force_openh264(std::env::var("NANOCTL_SOFTWARE_ENCODER").ok().as_deref())?,
            self.settings,
            self.dimensions,
        )?;
        encoder.set_network_constrained(self.network_constrained);
        self.active = Some(ActiveEncoder {
            hardware: None,
            encoder,
            needs_initial_idr: true,
        });
        Ok(())
    }

    fn open_hardware(&mut self, hardware: &'static HardwareBackend) -> Result<()> {
        let settings = self.settings;
        let dimensions = self.dimensions;
        let mut encoder = native_encoder_owner::NativeOwner::open(hardware.id, move || {
            (hardware.open)(settings, dimensions)
        })?;
        encoder.set_network_constrained(self.network_constrained);
        self.active = Some(ActiveEncoder {
            hardware: Some(hardware),
            encoder: Box::new(encoder),
            needs_initial_idr: true,
        });
        Ok(())
    }

    /// Encoders fix their frame budget when they open, so a new limit needs a new one. Stays on
    /// the same backend and keeps the old limit if the hardware can't do more.
    fn set_max_fps(&mut self, max_fps: u16) -> Result<()> {
        let old = self.settings.max_fps;
        if max_fps == old {
            return Ok(());
        }
        let hardware = self.active.take().and_then(|active| active.hardware);
        self.settings.max_fps = max_fps;
        let Some(hardware) = hardware else {
            return self.activate_next(None);
        };
        let Err(error) = self.open_hardware(hardware) else {
            return Ok(());
        };
        tracing::warn!(backend = hardware.name, max_fps, %error, "encoder refused the frame rate; keeping the old one");
        self.settings.max_fps = old;
        self.open_hardware(hardware)
            .or_else(|error| self.activate_next(Some(error.context(hardware.name))))
    }

    fn force_keyframe(&mut self) {
        if let Some(active) = &mut self.active {
            active.encoder.force_keyframe();
        }
    }

    fn recycle_output_buffer(&mut self, buf: Vec<u8>) {
        if let Some(active) = &mut self.active {
            active.encoder.recycle_output_buffer(buf);
        }
    }

    fn software_encoder(
        force_openh264: bool,
        settings: EncoderSettings,
        dimensions: (u32, u32),
    ) -> Result<Box<dyn FrameEncoder>> {
        #[cfg(feature = "x264")]
        if !force_openh264 {
            match x264_encoder::X264Encoder::new(
                settings.bitrate_kbps,
                settings.max_fps,
                settings.latency_mode,
                dimensions,
            ) {
                Ok(encoder) => {
                    return Ok(Box::new(x264_encoder::ResilientX264::Native(Box::new(
                        encoder,
                    ))));
                }
                Err(error) => tracing::warn!(%error, "x264 unavailable; using OpenH264"),
            }
        }
        #[cfg(not(feature = "x264"))]
        let _ = (force_openh264, dimensions);
        Ok(Box::new(SoftwareEncoder::new(
            settings.bitrate_kbps,
            settings.max_fps,
            settings.latency_mode,
            settings.h264_cabac,
        )?))
    }

    #[cfg(test)]
    fn software_selected(
        force_openh264: bool,
        bitrate_kbps: u32,
        max_fps: u16,
        latency_mode: LatencyMode,
        dimensions: (u32, u32),
    ) -> Result<Self> {
        let settings = EncoderSettings {
            codec: VideoCodec::H264,
            h264_high: false,
            h264_cabac: false,
            full_color: false,
            bitrate_kbps,
            max_fps,
            latency_mode,
        };
        Ok(Self {
            active: Some(ActiveEncoder {
                hardware: None,
                encoder: Self::software_encoder(force_openh264, settings, dimensions)?,
                needs_initial_idr: true,
            }),
            remaining_hardware: &[],
            preference: EncoderPreference::Software,
            settings,
            dimensions,
            network_constrained: false,
        })
    }

    fn apply_bitrate_estimate(&mut self, estimate_kbps: u32, ceiling_kbps: u32) -> Result<bool> {
        let network_constrained = estimate_kbps < ceiling_kbps;
        if self.network_constrained != network_constrained {
            self.network_constrained = network_constrained;
            if let Some(active) = self.active.as_mut() {
                active.encoder.set_network_constrained(network_constrained);
            }
        }
        let Some(target_kbps) = bitrate_target(
            self.settings.bitrate_kbps,
            estimate_kbps,
            250.min(ceiling_kbps),
            ceiling_kbps,
        ) else {
            return Ok(false);
        };
        let active = self.active.as_mut().context("no active video encoder")?;
        self.settings.bitrate_kbps = target_kbps;
        if crate::flight_recorder::enabled() {
            crate::flight_recorder::record_json(
                "video",
                "video.reconfig",
                serde_json::json!({
                    "kind": "bitrate",
                    "target_kbps": target_kbps,
                    "ceiling_kbps": ceiling_kbps,
                    "network_constrained": self.network_constrained,
                }),
            );
        }
        if let Err(error) = active.encoder.set_bitrate(target_kbps) {
            let Some(hardware) = active.hardware else {
                return Err(error);
            };
            tracing::warn!(backend = hardware.name, %error, "hardware bitrate change failed; switching encoder backend");
            if crate::flight_recorder::enabled() {
                crate::flight_recorder::record_json(
                    "video",
                    "video.reconfig",
                    serde_json::json!({
                        "kind": "encoder_fallback",
                        "failed_backend": hardware.name,
                    }),
                );
            }
            self.activate_next(Some(error.context(hardware.name)))?;
        }
        Ok(true)
    }

    #[cfg(test)]
    fn encode(
        &mut self,
        image: &ImageBuffer<impl std::ops::Deref<Target = [u8]>>,
    ) -> Result<EncodedFrame> {
        self.encode_format(image, PixelFormat::Rgba)
    }

    #[cfg(test)]
    fn encode_format(
        &mut self,
        image: &ImageBuffer<impl std::ops::Deref<Target = [u8]>>,
        format: PixelFormat,
    ) -> Result<EncodedFrame> {
        self.encode_format_with_constant_mb(image, format, None)
    }

    #[cfg(test)]
    fn encode_format_with_constant_mb(
        &mut self,
        image: &ImageBuffer<impl std::ops::Deref<Target = [u8]>>,
        format: PixelFormat,
        constant_mb: Option<&[u8]>,
    ) -> Result<EncodedFrame> {
        self.encode_format_with_constant_mb_inner(
            image,
            format,
            constant_mb,
            #[cfg(target_os = "windows")]
            None,
        )
    }

    #[cfg(test)]
    fn encode_format_with_constant_mb_inner(
        &mut self,
        image: &ImageBuffer<impl std::ops::Deref<Target = [u8]>>,
        format: PixelFormat,
        constant_mb: Option<&[u8]>,
        #[cfg(target_os = "windows")] gpu_device: Option<&crate::windows_gpu::GpuDevice>,
    ) -> Result<EncodedFrame> {
        let view = ImageBuffer::from_raw(image.width(), image.height(), image.as_raw())
            .context("invalid RGBA frame")?;
        self.encode_cpu_inner(
            view.dimensions(),
            |encoder| encoder.encode_format_with_constant_mb(&view, format, constant_mb),
            #[cfg(target_os = "windows")]
            gpu_device,
        )
    }

    fn encode_cpu_inner(
        &mut self,
        dimensions: (u32, u32),
        mut encode: impl FnMut(&mut dyn FrameEncoder) -> Result<EncodedFrame>,
        #[cfg(target_os = "windows")] gpu_device: Option<&crate::windows_gpu::GpuDevice>,
    ) -> Result<EncodedFrame> {
        if self.dimensions != dimensions
            && let Some(active) = &mut self.active
        {
            active.needs_initial_idr = true;
        }
        self.dimensions = dimensions;
        loop {
            let active = self.active.as_mut().context("no active video encoder")?;
            let encoded = encode(active.encoder.as_mut()).and_then(|frame| {
                if active.needs_initial_idr && !frame.bytes.is_empty() {
                    crate::codec::validate_initial_access_unit(self.settings.codec, &frame.bytes)?;
                    active.needs_initial_idr = false;
                }
                Ok(frame)
            });
            match encoded {
                Ok(frame) => return Ok(frame),
                Err(error) => {
                    #[cfg(target_os = "windows")]
                    if crate::windows_gpu::is_device_lost(&error, gpu_device) {
                        return Err(error);
                    }
                    let Some(hardware) = active.hardware else {
                        return Err(error);
                    };
                    tracing::warn!(backend = hardware.name, %error, "hardware encode failed; switching encoder backend");
                    self.activate_next(Some(error.context(hardware.name)))?;
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn encode_native_macos(&mut self, native: &NativeVideoFrame) -> Result<Option<EncodedFrame>> {
        let dimensions = native.dimensions();
        if self.dimensions != dimensions
            && let Some(active) = &mut self.active
        {
            active.needs_initial_idr = true;
        }
        self.dimensions = dimensions;
        loop {
            let active = self.active.as_mut().context("no active video encoder")?;
            let encoded = active
                .encoder
                .encode_native_macos(native)
                .and_then(|frame| {
                    if let Some(frame) = frame {
                        if active.needs_initial_idr {
                            crate::codec::validate_initial_access_unit(
                                self.settings.codec,
                                &frame.bytes,
                            )?;
                            active.needs_initial_idr = false;
                        }
                        Ok(Some(frame))
                    } else {
                        Ok(None)
                    }
                });
            match encoded {
                Ok(frame) => return Ok(frame),
                Err(error) => {
                    let Some(hardware) = active.hardware else {
                        return Err(error);
                    };
                    tracing::warn!(backend = hardware.name, %error, "hardware zero-copy encode failed; switching encoder backend");
                    self.activate_next(Some(error.context(hardware.name)))?;
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn encode_d3d11(
        &mut self,
        gpu: &GpuFrameRef,
        target_width: u32,
        target_height: u32,
    ) -> Result<Option<EncodedFrame>> {
        let active = self.active.as_mut().context("no active video encoder")?;
        let encoded = active
            .encoder
            .encode_shared_d3d11(gpu, target_width, target_height)
            .and_then(|frame| {
                if let Some(frame) = frame {
                    if active.needs_initial_idr && !frame.bytes.is_empty() {
                        crate::codec::validate_initial_access_unit(
                            self.settings.codec,
                            &frame.bytes,
                        )?;
                        active.needs_initial_idr = false;
                    }
                    Ok(Some(frame))
                } else {
                    Ok(None)
                }
            });
        match encoded {
            Ok(frame) => Ok(frame),
            Err(error) => {
                // A TDR is temporary. Keep the hardware backend selected
                // and let capture recover before binding a new device.
                if crate::windows_gpu::is_device_lost(&error, Some(gpu.device())) {
                    return Err(error);
                }
                let Some(hardware) = active.hardware else {
                    return Err(error);
                };
                // Keep the hardware backend selected and fall back to CPU-uploaded
                // hardware encode rather than disqualifying the only hardware
                // encoder for AV1/HEVC. If CPU-uploaded encode also fails, the
                // CPU path will advance to the next backend.
                tracing::warn!(
                    backend = hardware.name,
                    %error,
                    "GPU-direct hardware encode failed; falling back to CPU-uploaded hardware encode"
                );
                Ok(None)
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn supports_gpu_capture(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.hardware.is_some() && active.encoder.supports_d3d11())
    }

    fn selected_hardware(&self) -> Option<&'static HardwareBackend> {
        self.active.as_ref().and_then(|active| active.hardware)
    }

    fn buffered_frames(&self) -> usize {
        self.active
            .as_ref()
            .map_or(0, |active| active.encoder.buffered_frames())
    }

    /// The next submission reports a persistent encoder failure and selects
    /// another backend, so a failure here only costs the buffered frame.
    fn finish_buffered(&mut self) -> Option<EncodedFrame> {
        let codec = self.settings.codec;
        let active = self.active.as_mut()?;
        let finished = active.encoder.finish_buffered().and_then(|frame| {
            if active.needs_initial_idr
                && let Some(frame) = &frame
            {
                crate::codec::validate_initial_access_unit(codec, &frame.bytes)?;
                active.needs_initial_idr = false;
            }
            Ok(frame)
        });
        finished.unwrap_or_else(|error| {
            tracing::warn!(%error, "a buffered frame was lost");
            active.encoder.force_keyframe();
            None
        })
    }

    fn last_frame_is_keyframe(&self) -> Option<bool> {
        self.active
            .as_ref()
            .and_then(|active| active.encoder.last_frame_is_keyframe())
    }

    fn name(&self) -> &'static str {
        self.selected_hardware()
            .map_or_else(|| self.software_backend().0, |hardware| hardware.name)
    }

    fn id(&self) -> &'static str {
        self.selected_hardware()
            .map_or_else(|| self.software_backend().1, |hardware| hardware.id)
    }

    fn software_backend(&self) -> (&'static str, &'static str) {
        self.active
            .as_ref()
            .map_or(("OpenH264", "software-openh264"), |active| {
                active.encoder.software_backend()
            })
    }
}

fn force_openh264(value: Option<&str>) -> Result<bool> {
    match value {
        None | Some("auto") => Ok(false),
        Some("openh264") => Ok(true),
        Some(_) => bail!("NANOCTL_SOFTWARE_ENCODER must be auto or openh264"),
    }
}

#[cfg(test)]
mod software_selection_tests {
    use super::*;

    #[test]
    fn runtime_override_accepts_auto_or_openh264_and_rejects_empty_or_unknown() {
        assert!(!force_openh264(None).unwrap());
        assert!(!force_openh264(Some("auto")).unwrap());
        assert!(force_openh264(Some("openh264")).unwrap());
        for value in ["", "x264", "OpenH264", "other"] {
            assert!(force_openh264(Some(value)).is_err());
        }
    }

    #[test]
    fn explicit_openh264_override_always_selects_openh264() {
        let backend =
            EncoderBackend::software_selected(true, 4_000, 60, LatencyMode::Balanced, (64, 64))
                .unwrap();
        assert_eq!(backend.name(), "OpenH264");
    }

    #[test]
    fn preferred_software_matches_the_feature_and_init_failure_falls_back() {
        let backend =
            EncoderBackend::software_selected(false, 4_000, 60, LatencyMode::Balanced, (64, 64))
                .unwrap();
        assert_eq!(
            backend.name(),
            if cfg!(feature = "x264") {
                "x264"
            } else {
                "OpenH264"
            }
        );
        let mut backend =
            EncoderBackend::software_selected(false, 4_000, 60, LatencyMode::Balanced, (0, 0))
                .unwrap();
        assert_eq!(backend.name(), "OpenH264");
        let image = crate::display::RgbaImage::from_pixel(
            64,
            64,
            crate::display::Rgba([64, 128, 192, 255]),
        );
        assert!(
            !backend
                .encode_format(&image, PixelFormat::Rgba)
                .unwrap()
                .bytes
                .is_empty()
        );
    }
}

impl SoftwareEncoder {
    fn new(
        bitrate_kbps: u32,
        max_fps: u16,
        latency_mode: LatencyMode,
        h264_cabac: bool,
    ) -> Result<Self> {
        Ok(Self {
            encoder: create_encoder(bitrate_kbps, max_fps, latency_mode)?,
            bitrate_kbps,
            max_fps,
            latency_mode,
            h264_cabac,
            cabac_policy: OpenH264CabacPolicy::default(),
            expect_keyframe: true,
            dimensions: None,
            yuv: None,
            color_convert_ns: 0,
            #[cfg(test)]
            cabac_encode_time_override_ns: None,
        })
    }
}

impl FrameEncoder for SoftwareEncoder {
    fn force_keyframe(&mut self) {
        self.expect_keyframe = true;
        self.encoder.force_intra_frame();
    }

    fn color_convert_ns(&self) -> u64 {
        self.color_convert_ns
    }

    fn set_bitrate(&mut self, target_kbps: u32) -> Result<()> {
        if self.dimensions.is_some() {
            let mut bitrate = SBitrateInfo {
                iLayer: SPATIAL_LAYER_0,
                iBitrate: target_kbps
                    .max(self.bitrate_kbps)
                    .saturating_mul(1_000)
                    .min(i32::MAX as u32) as i32,
            };
            // SAFETY: The initialized encoder consumes this matching option structure
            // synchronously. Keep the layer maximum above the new target before raising it.
            let result = unsafe {
                self.encoder.raw_api().set_option(
                    ENCODER_OPTION_MAX_BITRATE,
                    std::ptr::from_mut(&mut bitrate).cast(),
                )
            };
            if result != 0 {
                bail!("OpenH264 maximum bitrate update failed: {result}");
            }
            let mut bitrate = SBitrateInfo {
                iLayer: SPATIAL_LAYER_ALL,
                iBitrate: target_kbps.saturating_mul(1_000).min(i32::MAX as u32) as i32,
            };
            // SAFETY: The encoder is initialized, and SetOption consumes this correctly typed
            // bitrate structure synchronously without changing dimensions or buffer ownership.
            let result = unsafe {
                self.encoder.raw_api().set_option(
                    ENCODER_OPTION_BITRATE,
                    std::ptr::from_mut(&mut bitrate).cast(),
                )
            };
            if result != 0 {
                bail!("OpenH264 bitrate update failed: {result}");
            }
        }
        self.bitrate_kbps = target_kbps;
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
        self.encode_format_with_constant_mb(image, format, None)
    }

    fn encode_format_with_constant_mb(
        &mut self,
        image: &RgbaFrame<'_>,
        format: PixelFormat,
        constant_mb: Option<&[u8]>,
    ) -> Result<EncodedFrame> {
        let dimensions = (image.width(), image.height());
        if self.dimensions != Some(dimensions) {
            // OpenH264 does not promise dynamic resolution changes. Recreate the software
            // encoder at a display handoff just as the hardware backends do, guaranteeing a
            // fresh parameter set and an IDR for the new frame size.
            self.encoder = create_encoder(self.bitrate_kbps, self.max_fps, self.latency_mode)?;
            self.yuv = None;
            self.dimensions = Some(dimensions);
            self.expect_keyframe = true;
            self.cabac_policy = OpenH264CabacPolicy::default();
        }
        let dimensions = (dimensions.0 as usize, dimensions.1 as usize);
        let color_started = Instant::now();
        if self
            .yuv
            .as_ref()
            .is_none_or(|frame| frame.dimensions() != dimensions)
        {
            self.yuv = Some(I420Frame::new(dimensions.0, dimensions.1)?);
        }
        let yuv = self.yuv.as_mut().context("I420 buffer is unavailable")?;
        if let Some(constant_mb) = constant_mb {
            yuv.read_pixels_constant_mb(image.as_raw(), format, constant_mb)?;
        } else {
            yuv.read_pixels(image.as_raw(), format)?;
        }
        let color_elapsed = color_started.elapsed();
        self.color_convert_ns += color_elapsed.as_nanos() as u64;
        let encode_started = Instant::now();
        let bytes = self
            .encoder
            .encode(yuv)
            .context("H.264 encode failed")?
            .to_vec();
        let encode_ns = encode_started.elapsed().as_nanos() as u64;
        if self.h264_cabac {
            #[cfg(test)]
            let policy_encode_ns = self.cabac_encode_time_override_ns.unwrap_or(encode_ns);
            #[cfg(not(test))]
            let policy_encode_ns = encode_ns;
            let keyframe = self.expect_keyframe;
            self.expect_keyframe = false;
            let budget_ns = 1_000_000_000.0 / f64::from(self.max_fps.max(1));
            let pixel_count = dimensions
                .0
                .checked_mul(dimensions.1)
                .map_or(1.0, |pixels| pixels as f64);
            let rate_budget_bytes = f64::from(self.bitrate_kbps.max(1)) * 1_000.0
                / 8.0
                / f64::from(self.max_fps.max(1));
            if let Some(enabled) = self.cabac_policy.observe(
                policy_encode_ns,
                bytes.len(),
                budget_ns,
                pixel_count,
                rate_budget_bytes,
                keyframe,
            ) {
                match set_openh264_cabac(&mut self.encoder, enabled) {
                    Ok(()) => {
                        self.expect_keyframe = true;
                        self.cabac_policy.committed(enabled);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "OpenH264 CABAC reconfiguration failed");
                        self.cabac_policy.failed();
                    }
                }
            }
        }
        if tracing::enabled!(target: "nanoctl::encoder", tracing::Level::DEBUG)
            && let Ok(statistics) = encoder_statistics(&mut self.encoder)
        {
            tracing::debug!(target: "nanoctl::encoder",
                frame = statistics.uiInputFrameCount,
                qp = statistics.uiAverageFrameQP,
                target_kbps = self.bitrate_kbps,
                bytes = bytes.len(),
                skipped = statistics.uiSkippedFrameCount,
                idr = statistics.uiIDRSentNum,
                convert_us = color_elapsed.as_micros(),
                native_us = color_started.elapsed().saturating_sub(color_elapsed).as_micros(),
                "software encoder frame"
            );
        }
        Ok(EncodedFrame {
            bytes,
            width: image.width(),
            height: image.height(),
        })
    }
}

fn encoder_statistics(encoder: &mut Encoder) -> Result<SEncoderStatistics> {
    let mut statistics = SEncoderStatistics::default();
    // SAFETY: The initialized encoder writes the matching statistics structure synchronously.
    let result = unsafe {
        encoder.raw_api().get_option(
            ENCODER_OPTION_GET_STATISTICS,
            std::ptr::from_mut(&mut statistics).cast(),
        )
    };
    if result != 0 {
        bail!("OpenH264 statistics query failed: {result}");
    }
    Ok(statistics)
}

fn rgba_view(frame: &Frame) -> Result<RgbaFrame<'_>> {
    ImageBuffer::from_raw(frame.width, frame.height, frame.raw.as_slice())
        .context("display capture returned an invalid RGBA frame")
}

type StartedCapture = (
    Option<CaptureRecorder>,
    Arc<LatestFrame>,
    Option<std::thread::JoinHandle<()>>,
);

fn start_capture(
    monitor: &Monitor,
    stats: Arc<PipelineStats>,
    max_dimensions: Option<(u32, u32)>,
    #[cfg_attr(not(target_os = "windows"), allow(unused_variables))] encoder: &EncoderBackend,
) -> Result<StartedCapture> {
    let _ = max_dimensions;
    #[cfg(target_os = "windows")]
    {
        if !std::env::var("NANOCTL_DXGI_CAPTURE").is_ok_and(|v| v == "0" || v == "false") {
            // Encoders fall back to CPU pixels if GPU input fails. The variable
            // lets a host compare both paths or avoid a broken driver.
            let gpu_capture = encoder.supports_gpu_capture()
                && !std::env::var("NANOCTL_GPU_CAPTURE").is_ok_and(|v| v == "0" || v == "false");
            match media_dxgi::start(monitor, stats.clone(), gpu_capture) {
                Ok((latest, thread)) => return Ok((None, latest, Some(thread))),
                Err(error) => {
                    tracing::debug!(%error, "DXGI duplication unavailable; falling back to GDI capture")
                }
            }
        }
        start_windows_gdi_capture(monitor, stats)
    }
    #[cfg(target_os = "linux")]
    match linux_damage::start(monitor, stats.clone()) {
        Ok((latest, thread)) => return Ok((None, latest, Some(thread))),
        Err(error) => tracing::debug!(%error, "XDamage unavailable; retaining continuous capture"),
    }
    #[cfg(target_os = "linux")]
    {
        stats.damage_enabled.store(false, Ordering::Relaxed);
        stats.capture_parked.store(false, Ordering::Relaxed);
    }
    #[cfg(target_os = "macos")]
    {
        if !macos_capture::ScreenRecorder::supported() {
            bail!("ScreenCaptureKit display capture is unavailable on this macOS version");
        }
        let latest_frame = Arc::new(LatestFrame {
            stats,
            ..Default::default()
        });
        let (recorder, capture_started) =
            macos_capture::ScreenRecorder::start(monitor.id()?, &latest_frame, max_dimensions)
                .context("ScreenCaptureKit display capture failed")?;
        capture_started
            .wait()
            .context("starting ScreenCaptureKit")?;
        recorder.wait_initial_frame(&latest_frame)?;
        tracing::debug!("using ScreenCaptureKit for display capture");
        Ok((
            Some(CaptureRecorder::ScreenCaptureKit(recorder)),
            latest_frame,
            None,
        ))
    }
    #[cfg(target_os = "linux")]
    {
        let (recorder, native_frames) = monitor
            .video_recorder()
            .context("continuous display capture is unavailable")?;
        let latest_frame = Arc::new(LatestFrame {
            stats,
            ..Default::default()
        });
        let forwarding_slot = Arc::downgrade(&latest_frame);
        let forwarder = std::thread::Builder::new()
            .name("nanoctl-capture".to_owned())
            .spawn(move || {
                while let Some(latest_frame) = forwarding_slot.upgrade() {
                    if latest_frame.stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let frame = match native_frames.recv_timeout(Duration::from_millis(100)) {
                        Ok(frame) => frame,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    // Replacement, rather than append, makes this queue exactly one frame deep.
                    if !latest_frame.replace(frame.into()) {
                        break;
                    }
                }
                if let Some(latest_frame) = forwarding_slot.upgrade() {
                    latest_frame.finished.store(true, Ordering::Release);
                    latest_frame.ready.notify_one();
                }
            })
            .context("capture forwarding thread could not start")?;
        if let Err(error) = recorder.start() {
            latest_frame.stopped.store(true, Ordering::Release);
            let _ = recorder.stop();
            let _ = forwarder.join();
            return Err(error).context("continuous display capture could not start");
        }
        Ok((
            Some(CaptureRecorder::Xcap(recorder)),
            latest_frame,
            Some(forwarder),
        ))
    }
}

#[cfg(windows)]
fn set_cursor_area(stats: &PipelineStats, monitor: &Monitor) {
    *stats.cursor_area.lock().unwrap() = (|| {
        Some((
            monitor.x().ok()?,
            monitor.y().ok()?,
            monitor.width().ok()?,
            monitor.height().ok()?,
        ))
    })();
}

#[cfg(target_os = "windows")]
fn start_windows_gdi_capture(
    monitor: &Monitor,
    stats: Arc<PipelineStats>,
) -> Result<StartedCapture> {
    let x = monitor.x()?;
    let y = monitor.y()?;
    let width = monitor.width()?;
    let height = monitor.height()?;
    let freq = monitor.frequency().unwrap_or(60.0).clamp(30.0, 120.0);
    let interval = Duration::from_secs_f32(1.0 / freq);
    // Validate GDI capture works on this thread before spawning so errors surface immediately.
    let mut initial_buf = Vec::new();
    let probe = crate::display::GdiCapture::new(x, y, width, height)
        .context("GDI display capture is unavailable")?;
    probe
        .capture_bgra(&mut initial_buf)
        .context("GDI initial frame capture failed")?;
    drop(probe);

    let latest_frame = Arc::new(LatestFrame {
        stats,
        ..Default::default()
    });
    latest_frame.replace_hint(
        Frame::new(width, height, initial_buf),
        PixelFormat::Bgra,
        None,
        0,
        None,
    );
    let slot = Arc::downgrade(&latest_frame);
    let thread = std::thread::Builder::new()
        .name("nanoctl-gdi-capture".to_owned())
        .spawn(move || {
            let _mmcss = register_mmcss();
            let Ok(capture) = crate::display::GdiCapture::new(x, y, width, height) else {
                if let Some(latest) = slot.upgrade() {
                    latest.finished.store(true, Ordering::Release);
                    latest.ready.notify_one();
                }
                return;
            };
            while let Some(latest) = slot.upgrade() {
                if latest.stopped.load(Ordering::Acquire) {
                    break;
                }
                let tick = Instant::now();
                let mut raw = Vec::new();
                if capture.capture_bgra(&mut raw).is_err() {
                    break;
                }
                if !latest.replace_hint(
                    Frame::new(width, height, raw),
                    PixelFormat::Bgra,
                    None,
                    0,
                    None,
                ) {
                    break;
                }
                if let Some(remaining) = interval.checked_sub(tick.elapsed()) {
                    std::thread::sleep(remaining);
                }
            }
            if let Some(latest) = slot.upgrade() {
                latest.finished.store(true, Ordering::Release);
                latest.ready.notify_one();
            }
        })
        .context("GDI capture thread could not start")?;
    Ok((None, latest_frame, Some(thread)))
}

#[cfg(target_os = "windows")]
fn write_rgba_png(path: &str, width: u32, height: u32, rgba: &[u8]) -> std::io::Result<()> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & (0u32.wrapping_sub(crc & 1)));
            }
        }
        !crc
    }

    fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    let row_bytes = (width as usize) * 4;
    if rgba.len() != row_bytes * (height as usize) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid RGBA buffer length",
        ));
    }

    // Build uncompressed zlib stream (RFC 1950 + stored DEFLATE blocks) over PNG scanlines.
    let mut raw_scanlines = Vec::with_capacity((row_bytes + 1) * (height as usize));
    for row in rgba.chunks_exact(row_bytes) {
        raw_scanlines.push(0); // filter type 0 (None)
        raw_scanlines.extend_from_slice(row);
    }
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in &raw_scanlines {
        s1 = (s1 + u32::from(b)) % 65_521;
        s2 = (s2 + s1) % 65_521;
    }
    let adler32 = (s2 << 16) | s1;

    let mut zlib =
        Vec::with_capacity(raw_scanlines.len() + (raw_scanlines.len() / 65_535 + 1) * 5 + 6);
    zlib.extend_from_slice(&[0x78, 0x01]);
    let mut offset = 0usize;
    while offset < raw_scanlines.len() {
        let len = (raw_scanlines.len() - offset).min(65_535);
        let is_final = u8::from(offset + len == raw_scanlines.len());
        zlib.push(is_final);
        let len16 = len as u16;
        zlib.extend_from_slice(&len16.to_le_bytes());
        zlib.extend_from_slice(&(!len16).to_le_bytes());
        zlib.extend_from_slice(&raw_scanlines[offset..offset + len]);
        offset += len;
    }
    zlib.extend_from_slice(&adler32.to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // RGBA
    write_chunk(&mut png, b"IHDR", &ihdr);
    write_chunk(&mut png, b"IDAT", &zlib);
    write_chunk(&mut png, b"IEND", &[]);
    std::fs::write(path, png)
}

// Slice-parallel OpenH264: encode latency dominates the software path, and
// frame latency matters more than the last few percent of compression here.
fn encode_threads() -> u16 {
    std::env::var("NANOCTL_ENCODE_THREADS")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .filter(|n| (1..=16).contains(n))
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get().min(4) as u16)
                .unwrap_or(2)
        })
}

/// Picks a slice cap that still engages OpenH264's slice-parallel encoder but
/// avoids turning large keyframes into dozens/hundreds of tiny NAL units.
/// Apple decoder stacks handle ordinary multi-slice frames, but very high
/// slice counts are rejected; targeting roughly one slice per encode thread
/// for an average frame keeps both sides inside their sweet spot.
fn openh264_slice_len(bitrate_kbps: u32, max_fps: u16, threads: u16) -> u32 {
    let frame_bytes = u64::from(bitrate_kbps) * 125 / u64::from(max_fps.max(1));
    (frame_bytes / u64::from(threads.max(1))).clamp(2_048, 16_384) as u32
}

/// Prepare an initialized native context before committing an entropy/profile change.
/// OpenH264's SVC parameter update can destroy its context before reinitialization fails,
/// so the active context must stay untouched until the replacement is ready.
fn set_openh264_cabac(encoder: &mut Encoder, enabled: bool) -> Result<()> {
    let mut params = openh264_sys2::SEncParamExt::default();
    // SAFETY: GetOption synchronously writes this matching parameter structure for an initialized encoder.
    let result = unsafe {
        encoder.raw_api().get_option(
            openh264_sys2::ENCODER_OPTION_SVC_ENCODE_PARAM_EXT,
            std::ptr::from_mut(&mut params).cast(),
        )
    };
    if result != 0 {
        bail!("OpenH264 parameter read failed before CABAC switch: {result}");
    }
    // GetOption returns the validated slice payload limit, with native header allowances
    // already removed. Feed the configured NAL limit back into validation on every switch.
    params.sSpatialLayers[0]
        .sSliceArgument
        .uiSliceSizeConstraint = params.uiMaxNalSize;
    params.iEntropyCodingModeFlag = if enabled { 1 } else { 0 };
    params.sSpatialLayers[0].uiProfileIdc = if enabled {
        openh264_sys2::PRO_MAIN
    } else {
        openh264_sys2::PRO_BASELINE
    };
    replace_openh264_params(encoder, params)
}

fn replace_openh264_params(
    encoder: &mut Encoder,
    mut params: openh264_sys2::SEncParamExt,
) -> Result<()> {
    // The Rust wrapper exposes SetOption only for initialized encoders. Initialize a
    // small temporary context, then apply the active encoder's complete parameters.
    let mut replacement = Encoder::with_api_config(
        OpenH264API::from_source(),
        EncoderConfig::new().num_threads(1),
    )
    .context("OpenH264 CABAC replacement is unavailable")?;
    replacement
        .encode(&I420Frame::new(16, 16)?)
        .context("OpenH264 CABAC replacement initialization failed")?;
    // SAFETY: SetOption synchronously consumes the matching parameter structure. Only
    // the replacement can lose its native context on failure; the active encoder is intact.
    let result = unsafe {
        replacement.raw_api().set_option(
            openh264_sys2::ENCODER_OPTION_SVC_ENCODE_PARAM_EXT,
            std::ptr::from_mut(&mut params).cast(),
        )
    };
    if result != 0 {
        bail!("OpenH264 CABAC parameter update failed: {result}");
    }
    // SAFETY: The replacement now has the active encoder's dimensions and I420 format.
    // Keep the active wrapper's cached dimensions/configuration so its next encode does
    // not overwrite these parameters with the temporary 16x16 initialization settings.
    // No encoded bitstream can be borrowed across this exclusive access. The next encode
    // overwrites its bitstream info, and dropping replacement releases the old context.
    unsafe {
        std::mem::swap(encoder.raw_api(), replacement.raw_api());
    }
    encoder.force_intra_frame();
    Ok(())
}

fn create_encoder(bitrate_kbps: u32, max_fps: u16, latency_mode: LatencyMode) -> Result<Encoder> {
    let (complexity, skip_frames, qp_min) = match latency_mode {
        // Responsiveness caps QP at 26: below ~47dB PSNR the bits are invisible on easy
        // scenes anyway, and the floor only binds there — a ~40% bitstream cut on
        // low-motion desktops at no perceptible quality cost (measured in NOTES.md).
        LatencyMode::Responsiveness => (Complexity::Low, true, 26),
        LatencyMode::Balanced => (Complexity::Medium, true, 14),
        LatencyMode::Quality => (Complexity::High, false, 14),
    };
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(bitrate_kbps.saturating_mul(1_000)))
        .max_frame_rate(FrameRate::from_hz(max_fps as f32))
        // Unrepairable IDRs already force a keyframe through the RTCP loss
        // path, so periodic IDRs are pure overhead.
        .intra_frame_period(IntraFramePeriod::from_num_frames(u32::MAX))
        .usage_type(UsageType::CameraVideoRealTime)
        .vui(
            VuiConfig::srgb()
                .full_range(false)
                .matrix_coefficients(MatrixCoefficients::Smpte170M),
        )
        .rate_control_mode(RateControlMode::Bitrate)
        // A zero minimum is OpenH264's sentinel for its lossy 26–35 screen default.
        .qp(QpRange::new(qp_min, 51))
        .complexity(complexity)
        .skip_frames(skip_frames)
        .scene_change_detect(false)
        // Slice-parallel encode: OpenH264 only uses encoder threads when the
        // frame is cut into slices. Scale the cap with the frame-bitrate budget
        // rather than using MTU-sized slices; a fixed tiny cap turns large
        // keyframes into hundreds of slices, which VideoToolbox rejects.
        .max_slice_len(openh264_slice_len(bitrate_kbps, max_fps, encode_threads()))
        .num_threads(encode_threads());
    Encoder::with_api_config(OpenH264API::from_source(), config)
        .context("H.264 encoder is unavailable")
}

// A probe's native object is constructed, used and dropped inside this worker.
// Return metadata only, after drop has completed. Any probe warm-up must run in
// this closure too, before drop and under the same deadline and admission.
fn probe_native_encoder(
    hardware: &'static HardwareBackend,
    settings: EncoderSettings,
) -> Result<EncoderProbe> {
    native_encoder_owner::probe(hardware.id, move || {
        let mut encoder = (hardware.open)(settings, (1_280, 720))?;
        if settings.codec != VideoCodec::H264 {
            warm_encoder_probe(encoder.as_mut(), settings.codec)?;
        }
        drop(encoder);
        Ok((hardware.id, hardware.name))
    })
}

const ENCODER_PROBE_MAX_SUBMISSIONS: usize = 8;
const ENCODER_PROBE_BUDGET: Duration = Duration::from_secs(2);

fn warm_encoder_probe(encoder: &mut dyn FrameEncoder, codec: VideoCodec) -> Result<()> {
    let pixels = vec![0_u8; 1_280 * 720 * 4];
    let frame = RgbaFrame::from_raw(1_280, 720, pixels.as_slice())
        .context("invalid encoder probe frame dimensions")?;
    let started = Instant::now();
    encoder.force_keyframe();
    for _ in 0..ENCODER_PROBE_MAX_SUBMISSIONS {
        if started.elapsed() >= ENCODER_PROBE_BUDGET {
            break;
        }
        // Use the native encoder directly. A nested owner would wait on this
        // probe's admission. The outer owner deadline also bounds a stuck encode.
        let encoded = encoder.encode(&frame)?;
        if started.elapsed() >= ENCODER_PROBE_BUDGET {
            break;
        }
        if !encoded.bytes.is_empty() {
            return crate::codec::validate_initial_access_unit(codec, &encoded.bytes);
        }
    }
    bail!("encoder probe produced no validated access unit within its budget")
}

pub fn probe_encoder(preference: EncoderPreference) -> Result<EncoderProbe> {
    probe_encoder_with(preference, HARDWARE_BACKENDS, probe_native_encoder)
}

fn probe_encoder_with(
    preference: EncoderPreference,
    hardware_backends: &'static [HardwareBackend],
    mut probe_native: impl FnMut(&'static HardwareBackend, EncoderSettings) -> Result<EncoderProbe>,
) -> Result<EncoderProbe> {
    let settings = EncoderSettings {
        codec: VideoCodec::H264,
        h264_high: false,
        h264_cabac: false,
        full_color: false,
        bitrate_kbps: 1_000,
        max_fps: 30,
        latency_mode: LatencyMode::Balanced,
    };
    if !matches!(preference, EncoderPreference::Software) {
        let mut last_error = None;
        for hardware in hardware_backends {
            if !hardware.codecs.contains(&settings.codec) {
                continue;
            }
            match probe_native(hardware, settings) {
                Ok(probe) => return Ok(probe),
                Err(error) => {
                    invalidate_encoder_probe_cache();
                    last_error = Some(error.context(hardware.name));
                }
            }
        }
        if matches!(preference, EncoderPreference::Hardware) {
            return Err(
                last_error.unwrap_or_else(|| anyhow!("no native hardware encoder was compiled"))
            );
        }
    }
    // Auto must still validate software after native timeout or failed admission.
    // Software never takes a native reservation or waits for native drop.
    let encoder = EncoderBackend::new(
        EncoderPreference::Software,
        1_000,
        30,
        LatencyMode::Balanced,
        (1_280, 720),
    )?;
    Ok((encoder.id(), encoder.name()))
}

pub type EncoderProbe = (&'static str, &'static str);

#[derive(Default)]
struct EncoderProbeEntries {
    generation: u64,
    probes: HashMap<EncoderPreference, EncoderProbe>,
}

struct EncoderProbeCache {
    entries: Mutex<EncoderProbeEntries>,
    probe_lock: Mutex<()>,
}

impl EncoderProbeCache {
    fn new() -> Self {
        Self {
            entries: Mutex::new(EncoderProbeEntries::default()),
            probe_lock: Mutex::new(()),
        }
    }

    fn entries(&self) -> MutexGuard<'_, EncoderProbeEntries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn probe(
        &self,
        preference: EncoderPreference,
        probe: impl FnOnce() -> Result<EncoderProbe>,
    ) -> Result<EncoderProbe> {
        if let Some(probed) = self.entries().probes.get(&preference).copied() {
            return Ok(probed);
        }
        let _probe_guard = if matches!(preference, EncoderPreference::Software) {
            None
        } else {
            Some(
                self.probe_lock
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            )
        };
        let generation = {
            let entries = self.entries();
            if let Some(probed) = entries.probes.get(&preference).copied() {
                return Ok(probed);
            }
            entries.generation
        };
        let probed = probe()?;
        let mut entries = self.entries();
        // Native activation failures invalidate this cache too. A successful
        // software fallback after such a failure is returned to this caller,
        // but the next request must retry hardware. Never lock probe_lock in
        // invalidate: native probing calls it while this probe is in flight.
        if entries.generation == generation {
            entries.probes.insert(preference, probed);
        }
        Ok(probed)
    }

    fn invalidate(&self) {
        let mut entries = self.entries();
        entries.generation = entries.generation.wrapping_add(1);
        entries.probes.clear();
    }
}

static ENCODER_PROBE_CACHE: OnceLock<EncoderProbeCache> = OnceLock::new();

fn encoder_probe_cache() -> &'static EncoderProbeCache {
    ENCODER_PROBE_CACHE.get_or_init(EncoderProbeCache::new)
}

/// Successful H.264 backend validation reused across connection setup. Failures are
/// deliberately not cached: a driver or device may recover, and the next capability
/// request validates it again. `invalidate_encoder_probe_cache` drops successes when
/// any hardware backend open fails. In-flight probes from the old generation cannot
/// refill the cache, including successful software fallback after hardware failure.
pub fn cached_encoder_probe(preference: EncoderPreference) -> Result<EncoderProbe> {
    encoder_probe_cache().probe(preference, || probe_encoder(preference))
}

pub fn invalidate_encoder_probe_cache() {
    encoder_probe_cache().invalidate();
}

#[cfg(test)]
pub fn seed_encoder_probe(preference: EncoderPreference, probe: EncoderProbe) {
    let mut entries = encoder_probe_cache().entries();
    entries.probes.insert(preference, probe);
}

/// Waits for lazy codec probing without blocking a Tokio worker or queueing work once ready.
pub async fn ensure_codecs_probed_async(preference: EncoderPreference) {
    static READY: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    READY
        .get_or_init(|| async move {
            tokio::task::spawn_blocking(move || ensure_codecs_probed(preference))
                .await
                .expect("codec probe task failed");
        })
        .await;
}

/// Probes advanced codecs once per process; later calls reuse the recorded host codec set.
pub fn ensure_codecs_probed(preference: EncoderPreference) {
    static PROBED: std::sync::Once = std::sync::Once::new();
    PROBED.call_once(|| {
        probe_codecs(preference);
    });
}

#[cfg(feature = "svt-av1")]
fn should_probe_svt(
    encoder: EncoderPreference,
    codec: crate::config::CodecPreference,
    available: &[VideoCodec],
) -> bool {
    // A host without hardware HEVC or AV1 may still have fast hardware H.264.
    // Only replace that default when the operator asks for AV1.
    matches!(codec, crate::config::CodecPreference::Av1)
        && encoder != EncoderPreference::Hardware
        && !available.contains(&VideoCodec::Av1)
}

#[cfg(feature = "svt-av1")]
pub(crate) fn probe_software_av1() -> Result<()> {
    native_encoder_owner::probe("svt-av1", || {
        let mut encoder = svt_av1_encoder::SvtAv1Encoder::new(1_000, 30, (1_280, 720))?;
        warm_encoder_probe(&mut encoder, VideoCodec::Av1)
    })
}

/// Warms each advanced codec with a validated initial access unit on its native owner.
/// H.264 is always included because a software fallback backs it.
pub fn probe_codecs(preference: EncoderPreference) -> Vec<VideoCodec> {
    let mut codecs = Vec::new();
    if std::env::var_os("NANOCTL_TEST_AV1_IVF").is_some() {
        codecs.push(VideoCodec::Av1);
    }
    if !matches!(preference, EncoderPreference::Software) {
        for codec in [VideoCodec::Av1, VideoCodec::Hevc] {
            let settings = EncoderSettings {
                codec,
                h264_high: false,
                h264_cabac: false,
                full_color: false,
                bitrate_kbps: 1_000,
                max_fps: 30,
                latency_mode: LatencyMode::Balanced,
            };
            let probed = HARDWARE_BACKENDS.iter()
                .filter(|hardware| hardware.codecs.contains(&codec))
                .find_map(|hardware| match probe_native_encoder(hardware, settings) {
                    Ok(probe) => Some(Ok(probe)),
                    Err(error) => {
                        invalidate_encoder_probe_cache();
                        tracing::debug!(backend = hardware.id, codec = codec.id(), %error, "hardware encoder unavailable");
                        None
                    }
                })
                .unwrap_or_else(|| Err(anyhow!("no usable native encoder for {}", codec.id())));
            match probed {
                Ok((backend, _name)) => {
                    tracing::info!(codec = codec.id(), backend, "hardware encoder available");
                    if !codecs.contains(&codec) {
                        codecs.push(codec);
                    }
                }
                Err(error) => {
                    tracing::debug!(codec = codec.id(), %error, "hardware encoder unavailable")
                }
            }
        }
    }
    #[cfg(feature = "svt-av1")]
    if should_probe_svt(preference, crate::codec::host_preference(), &codecs) {
        let probe = probe_software_av1();
        match probe {
            Ok(()) => {
                tracing::info!(
                    codec = "av1",
                    backend = "svt-av1",
                    "software encoder available"
                );
                codecs.insert(0, VideoCodec::Av1);
            }
            Err(error) => tracing::debug!(%error, "SVT-AV1 software encoder unavailable"),
        }
    }
    codecs.push(VideoCodec::H264);
    crate::codec::set_host_codecs(&codecs);
    codecs
}

pub(crate) fn bitrate_target(current: u32, estimate: u32, floor: u32, ceiling: u32) -> Option<u32> {
    let target = estimate.clamp(floor, ceiling);
    (target != current).then_some(target)
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn avcc_to_annex_b(
    access_unit: &[u8],
    nal_length_size: usize,
    parameter_sets: &[&[u8]],
) -> Result<Vec<u8>> {
    if !(1..=4).contains(&nal_length_size) {
        bail!("AVCC NAL length field must contain between 1 and 4 bytes");
    }
    let parameter_bytes = parameter_sets
        .iter()
        .try_fold(0_usize, |total, parameter_set| {
            if parameter_set.is_empty() || parameter_set.len() > 64 * 1024 {
                return None;
            }
            total.checked_add(4)?.checked_add(parameter_set.len())
        });
    let parameter_bytes = parameter_bytes.context("H.264 parameter sets are invalid")?;
    let capacity = parameter_bytes
        .checked_add(access_unit.len())
        .context("H.264 access unit is too large")?;
    let mut annex_b = Vec::with_capacity(capacity);
    for parameter_set in parameter_sets {
        annex_b.extend_from_slice(&[0, 0, 0, 1]);
        annex_b.extend_from_slice(parameter_set);
    }
    let mut offset = 0_usize;
    while offset < access_unit.len() {
        let length_end = offset
            .checked_add(nal_length_size)
            .context("AVCC offset overflow")?;
        let encoded_length = access_unit
            .get(offset..length_end)
            .context("AVCC access unit ends inside a NAL length field")?;
        let nal_length = encoded_length
            .iter()
            .fold(0_usize, |value, byte| (value << 8) | usize::from(*byte));
        if nal_length == 0 {
            bail!("AVCC access unit contains an empty NAL unit");
        }
        let nal_end = length_end
            .checked_add(nal_length)
            .context("AVCC NAL length overflow")?;
        let nal = access_unit
            .get(length_end..nal_end)
            .context("AVCC NAL length exceeds the access unit")?;
        annex_b.extend_from_slice(&[0, 0, 0, 1]);
        annex_b.extend_from_slice(nal);
        offset = nal_end;
    }
    if offset == 0 {
        bail!("AVCC access unit is empty");
    }
    Ok(annex_b)
}

impl Drop for CaptureEncoder {
    fn drop(&mut self) {
        self.latest_frame.stopped.store(true, Ordering::Release);
        if let Some(recorder) = self.recorder.take() {
            recorder.stop();
        }
        if let Some(forwarder) = self.forwarder.take() {
            let _ = forwarder.join();
        }
    }
}

pub struct EncodedFrame {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

struct QueuedEncodedFrame {
    frame: EncodedFrame,
    // Encode identity travels with the frame even when transport drops earlier frames.
    frame_id: Option<u32>,
    is_keyframe: bool,
}

const MAX_RECYCLED_ENCODED_BUFFERS: usize = 2;
const MAX_RECYCLED_ENCODED_CAPACITY: usize = 4 * 1024 * 1024;

/// A bounded handoff that always retains the newest encoded frame. A full FIFO is the wrong
/// shape for remote desktop video: keeping an obsolete frame adds latency and can discard the
/// IDR requested for recovery.
struct EncodedFrameSlot {
    codec: VideoCodec,
    frame: Mutex<Option<QueuedEncodedFrame>>,
    drained: Condvar,
    recycled: Mutex<Vec<Vec<u8>>>,
    occupied: AtomicBool,
    ready: tokio::sync::Notify,
    closed: AtomicBool,
    dropped: AtomicU16,
}

impl EncodedFrameSlot {
    #[cfg(test)]
    fn new() -> Self {
        Self::with_codec(VideoCodec::H264)
    }

    fn with_codec(codec: VideoCodec) -> Self {
        Self {
            codec,
            frame: Mutex::new(None),
            drained: Condvar::new(),
            recycled: Mutex::new(Vec::with_capacity(MAX_RECYCLED_ENCODED_BUFFERS)),
            occupied: AtomicBool::new(false),
            ready: tokio::sync::Notify::new(),
            closed: AtomicBool::new(false),
            dropped: AtomicU16::new(0),
        }
    }

    fn recycle_buffer(&self, mut buf: Vec<u8>) {
        if buf.capacity() == 0 || buf.capacity() > MAX_RECYCLED_ENCODED_CAPACITY {
            return;
        }
        buf.clear();
        if let Ok(mut pool) = self.recycled.lock()
            && pool.len() < MAX_RECYCLED_ENCODED_BUFFERS
        {
            pool.push(buf);
        }
    }

    fn take_recycled_buffer(&self) -> Option<Vec<u8>> {
        self.recycled.lock().ok()?.pop()
    }

    fn is_occupied(&self) -> bool {
        self.occupied.load(Ordering::Acquire)
    }

    fn wait_for_writer(&self, timeout: Duration) -> bool {
        // Recheck under the same mutex used by take_with_id. A drain
        // between the occupied check and registration must not be lost.
        let slot = self.frame.lock().unwrap_or_else(PoisonError::into_inner);
        let (_slot, result) = self
            .drained
            .wait_timeout_while(slot, timeout, |frame| frame.is_some())
            .unwrap_or_else(PoisonError::into_inner);
        !result.timed_out()
    }

    fn replace(&self, frame: EncodedFrame) -> bool {
        self.replace_with_id(frame, None)
    }

    fn replace_with_id(&self, frame: EncodedFrame, frame_id: Option<u32>) -> bool {
        let incoming_is_keyframe = is_keyframe(self.codec, &frame.bytes);
        self.replace_with_keyframe(frame, frame_id, incoming_is_keyframe)
    }

    fn replace_with_keyframe(
        &self,
        frame: EncodedFrame,
        frame_id: Option<u32>,
        incoming_is_keyframe: bool,
    ) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        let Ok(mut slot) = self.frame.lock() else {
            return false;
        };
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        // Never overwrite a recovery keyframe with a delta frame. The consumer may be briefly
        // backpressured while Chromium requests an IDR; dropping that IDR would leave the peer
        // waiting for the next periodic keyframe and turn a transient loss into visible outage.
        if slot
            .as_ref()
            .is_some_and(|current| current.is_keyframe && !incoming_is_keyframe)
        {
            self.record_drop();
            record_handoff_drop(&frame, frame_id, "handoff_recovery_keyframe");
            drop(slot);
            self.recycle_buffer(frame.bytes);
            return true;
        }
        let overwritten = slot.replace(QueuedEncodedFrame {
            frame,
            frame_id,
            is_keyframe: incoming_is_keyframe,
        });
        self.occupied.store(true, Ordering::Release);
        drop(slot);
        if let Some(previous) = overwritten {
            self.record_drop();
            record_handoff_drop(&previous.frame, previous.frame_id, "handoff_overwritten");
            self.recycle_buffer(previous.frame.bytes);
        }
        self.ready.notify_one();
        true
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.ready.notify_waiters();
    }

    fn record_drop(&self) {
        let _ = self
            .dropped
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                Some(count.saturating_add(1))
            });
    }

    #[cfg(test)]
    async fn take(&self) -> Option<(EncodedFrame, u16)> {
        self.take_with_id()
            .await
            .map(|(queued, dropped)| (queued.frame, dropped))
    }

    async fn take_with_id(&self) -> Option<(QueuedEncodedFrame, u16)> {
        loop {
            // Register the notification before checking the condition. Notify is not a counting
            // semaphore, so creating the future afterwards has a close/notify lost-wakeup race.
            let notified = self.ready.notified();
            match self.frame.lock() {
                Ok(mut slot) => {
                    if let Some(frame) = slot.take() {
                        self.occupied.store(false, Ordering::Release);
                        let dropped = self.dropped.swap(0, Ordering::AcqRel);
                        drop(slot);
                        self.drained.notify_one();
                        return Some((frame, dropped));
                    }
                }
                Err(_) => {
                    self.closed.store(true, Ordering::Release);
                    return None;
                }
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            notified.await;
        }
    }
}

async fn take_encoded_when_connected(
    encoded_slot: &EncodedFrameSlot,
    connection_state: &mut tokio::sync::watch::Receiver<crate::udp_transport::ConnectionState>,
) -> Option<(QueuedEncodedFrame, u16)> {
    use crate::udp_transport::ConnectionState;

    loop {
        // Register before checking closure so producer failure cannot be lost.
        // While connecting, observe slot changes without taking the startup frame.
        let producer_changed = encoded_slot.ready.notified();
        let state = *connection_state.borrow();
        let connected = state == ConnectionState::Connected;
        if state == ConnectionState::Closed
            || (!connected && encoded_slot.closed.load(Ordering::Acquire))
        {
            return None;
        }
        tokio::select! {
            changed = connection_state.changed() => {
                if changed.is_err() {
                    return None;
                }
            }
            _ = producer_changed, if !connected => {}
            frame = encoded_slot.take_with_id(), if connected => {
                return frame;
            }
        }
    }
}

fn record_handoff_drop(frame: &EncodedFrame, frame_id: Option<u32>, reason: &'static str) {
    if crate::flight_recorder::enabled() {
        crate::flight_recorder::record_video_drop(crate::flight_recorder::VideoDropMeta {
            frame_id,
            reason,
            queue_depth: 1,
            width: frame.width,
            height: frame.height,
        });
    }
}

struct EncodedFrameProducer(Arc<EncodedFrameSlot>);

impl Drop for EncodedFrameProducer {
    fn drop(&mut self) {
        self.0.close();
    }
}

struct Av1Fixture {
    frames: Vec<EncodedFrame>,
    frame_duration: Duration,
}

/// Loads a looping AV1 IVF stream for the loopback harness. macOS has no AV1
/// encoder backend, while Apple clients need the same wire path validated
/// end to end. The fixture is deliberately fed at the encoded-frame boundary
/// so UDP packetization, loss repair, recovery logic and client decode are
/// all still real.
fn av1_fixture_from_env() -> Result<Option<Av1Fixture>> {
    let Some(path) = std::env::var_os("NANOCTL_TEST_AV1_IVF") else {
        return Ok(None);
    };
    let bytes = std::fs::read(&path)
        .with_context(|| format!("read AV1 IVF fixture {}", path.to_string_lossy()))?;
    if bytes.len() < 32 || &bytes[0..4] != b"DKIF" || &bytes[8..12] != b"AV01" {
        bail!("AV1 fixture is not an AV01 IVF stream");
    }
    let width = u16::from_le_bytes(bytes[12..14].try_into()?) as u32;
    let height = u16::from_le_bytes(bytes[14..16].try_into()?) as u32;
    let denominator = u32::from_le_bytes(bytes[16..20].try_into()?);
    let numerator = u32::from_le_bytes(bytes[20..24].try_into()?).max(1);
    if denominator == 0 {
        bail!("AV1 IVF fixture has a zero timebase denominator");
    }
    let frame_duration = Duration::from_secs_f64(f64::from(numerator) / f64::from(denominator));
    let mut offset = 32_usize;
    let mut frames = Vec::new();
    while offset + 12 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[offset..offset + 4].try_into()?) as usize;
        offset += 12;
        let end = offset
            .checked_add(size)
            .context("AV1 IVF frame size overflow")?;
        let payload = bytes
            .get(offset..end)
            .context("AV1 IVF frame is truncated")?;
        if !payload.is_empty() {
            frames.push(EncodedFrame {
                bytes: payload.to_vec(),
                width,
                height,
            });
        }
        offset = end;
    }
    if frames.len() < 2 {
        bail!("AV1 IVF fixture contains fewer than two frames");
    }
    crate::codec::validate_initial_access_unit(VideoCodec::Av1, &frames[0].bytes)
        .context("AV1 IVF fixture does not start with a decodable keyframe")?;
    if !frames
        .iter()
        .skip(1)
        .any(|frame| is_keyframe(VideoCodec::Av1, &frame.bytes))
    {
        bail!("AV1 IVF fixture must contain periodic keyframes for recovery");
    }
    Ok(Some(Av1Fixture {
        frames,
        frame_duration,
    }))
}

fn produce_av1_fixture(
    slot: &EncodedFrameSlot,
    stopped: &AtomicBool,
    stats: &PipelineStats,
    fixture: Av1Fixture,
) -> Result<()> {
    tracing::warn!(
        frames = fixture.frames.len(),
        width = fixture.frames[0].width,
        height = fixture.frames[0].height,
        "test AV1 IVF fixture video source enabled"
    );
    let mut index = 0_usize;
    let mut next_frame_at = std::time::Instant::now();
    while !stopped.load(Ordering::Acquire) {
        // The normal capacity-one slot intentionally replaces obsolete camera-like
        // frames. Fixture deltas must not be replaced: every skipped delta breaks
        // the reference chain. Wait for the writer instead and let the fixture's
        // frequent keyframes provide recovery after genuine transport loss.
        while slot.is_occupied() && !stopped.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
        if stopped.load(Ordering::Acquire) {
            break;
        }
        let source = &fixture.frames[index];
        stats.encoded_width.store(source.width, Ordering::Relaxed);
        stats.encoded_height.store(source.height, Ordering::Relaxed);
        stats.frames_encoded.fetch_add(1, Ordering::Relaxed);
        if !slot.replace(EncodedFrame {
            bytes: source.bytes.clone(),
            width: source.width,
            height: source.height,
        }) {
            break;
        }
        index = (index + 1) % fixture.frames.len();
        next_frame_at += fixture.frame_duration;
        let delay = next_frame_at.saturating_duration_since(std::time::Instant::now());
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }
    Ok(())
}

#[derive(Default)]
struct ReferenceRecovery {
    #[cfg_attr(not(test), allow(dead_code))]
    codec: VideoCodec,
    pending: bool,
}

impl ReferenceRecovery {
    #[cfg(test)]
    fn admit(
        &mut self,
        bytes: &[u8],
        dropped: u16,
        requests: &tokio::sync::watch::Sender<u64>,
    ) -> bool {
        self.admit_known(is_keyframe(self.codec, bytes), dropped, requests)
    }

    fn admit_known(
        &mut self,
        is_idr: bool,
        dropped: u16,
        requests: &tokio::sync::watch::Sender<u64>,
    ) -> bool {
        if dropped > 0 {
            self.pending = true;
            requests.send_modify(|generation| *generation = generation.wrapping_add(1));
            tracing::warn!(dropped, "encoded reference frame discarded; requesting IDR");
        }
        if !self.pending {
            return true;
        }
        if !is_idr {
            return false;
        }
        // A drop beside an already queued IDR can affect frames encoded after that IDR.
        self.pending = dropped > 0;
        true
    }
}

struct TimingSample {
    capture_to_encode: Duration,
    encode: Duration,
    queue: Duration,
}

#[derive(Default)]
struct TimingSamples {
    capture_to_encode_micros: Vec<u64>,
    encode_micros: Vec<u64>,
    queue_micros: Vec<u64>,
}

const MAX_TIMING_SAMPLES: usize = 524_288;

impl TimingSamples {
    fn observe(&mut self, sample: TimingSample, fresh: bool) {
        if fresh && self.capture_to_encode_micros.len() < MAX_TIMING_SAMPLES {
            self.capture_to_encode_micros.push(
                sample
                    .capture_to_encode
                    .as_micros()
                    .min(u128::from(u64::MAX)) as u64,
            );
        }
        if self.encode_micros.len() < MAX_TIMING_SAMPLES {
            self.encode_micros
                .push(sample.encode.as_micros().min(u128::from(u64::MAX)) as u64);
        }
        if fresh && self.queue_micros.len() < MAX_TIMING_SAMPLES {
            self.queue_micros
                .push(sample.queue.as_micros().min(u128::from(u64::MAX)) as u64);
        }
    }

    fn percentiles(&mut self) -> TimingPercentiles {
        self.capture_to_encode_micros.sort_unstable();
        self.encode_micros.sort_unstable();
        self.queue_micros.sort_unstable();
        TimingPercentiles {
            capture_to_encode_p50_milliseconds: percentile_milliseconds(
                &self.capture_to_encode_micros,
                0.50,
            ),
            capture_to_encode_p95_milliseconds: percentile_milliseconds(
                &self.capture_to_encode_micros,
                0.95,
            ),
            encode_p50_milliseconds: percentile_milliseconds(&self.encode_micros, 0.50),
            encode_p95_milliseconds: percentile_milliseconds(&self.encode_micros, 0.95),
            queue_p50_milliseconds: percentile_milliseconds(&self.queue_micros, 0.50),
        }
    }
}

struct TimingPercentiles {
    capture_to_encode_p50_milliseconds: f64,
    capture_to_encode_p95_milliseconds: f64,
    encode_p50_milliseconds: f64,
    encode_p95_milliseconds: f64,
    queue_p50_milliseconds: f64,
}

fn percentile_f64(samples: &[f64], percentile: f64) -> f64 {
    let Some(last) = samples.len().checked_sub(1) else {
        return 0.0;
    };
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let index = ((last as f64) * percentile).round() as usize;
    sorted[index.min(last)]
}

fn percentile_milliseconds(samples: &[u64], percentile: f64) -> f64 {
    let Some(last) = samples.len().checked_sub(1) else {
        return 0.0;
    };
    let index = ((last as f64) * percentile).round() as usize;
    samples[index.min(last)] as f64 / 1_000.0
}

/// Per-second smoke telemetry so transient stalls, adaptation swings and
/// slow-start effects are visible in JSON instead of hiding in aggregates.
#[derive(Debug, serde::Serialize)]
pub struct SmokeSecond {
    pub second: u64,
    pub frames: u64,
    pub bytes: u64,
    pub encode_sum_milliseconds: f64,
    pub encode_max_milliseconds: f64,
    /// Adaptive x264 tier at the end of this second (None for other backends).
    pub x264_tier: Option<u8>,
}

#[derive(Debug, serde::Serialize)]
pub struct MediaSmokeReport {
    pub schema_version: u8,
    pub passed: bool,
    pub agent_version: &'static str,
    pub target_os: &'static str,
    pub target_arch: &'static str,
    pub started_unix_seconds: u64,
    pub backend: &'static str,
    pub requested_seconds: u64,
    pub requested_fps: u16,
    pub requested_max_bitrate_kbps: u32,
    pub requested_max_width: u32,
    pub requested_max_height: u32,
    pub elapsed_milliseconds: u128,
    pub frames: u64,
    pub frames_per_second: f64,
    pub encoded_bytes: u64,
    pub average_bitrate_kbps: f64,
    /// Time from native capture delivery to the completed encoded access unit.
    pub capture_to_encode_p50_milliseconds: f64,
    pub capture_to_encode_p95_milliseconds: f64,
    pub encode_p50_milliseconds: f64,
    pub encode_p95_milliseconds: f64,
    pub queue_p50_milliseconds: f64,
    /// Y+U+V PSNR (dB) of each decoded access unit vs its I420 source; None when the
    /// probe was off. p05 is the worst tail — the number a marketing claim must survive.
    pub psnr_p50_db: Option<f64>,
    pub psnr_p05_db: Option<f64>,
    pub psnr_decoded_frames: u64,
    /// Pulls that delivered a newly captured frame (vs a cached one) —
    /// detects capture-pipeline stalls that flat AU sizes alone hide.
    pub fresh_frames: u64,
    /// Access-unit size percentiles (bytes) — exposes stale/delta collapse
    /// that the bitrate average hides.
    pub au_p50_bytes: u64,
    pub au_max_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub idr_frames: u64,
    pub sps_units: u64,
    pub pps_units: u64,
    /// Per-second buckets: frames, bytes, and encode mean/max for that second.
    /// Ordered by `second`; trailing partial second included.
    pub per_second: Vec<SmokeSecond>,
    /// GPU scheduling class Windows reported during the run.
    #[cfg(target_os = "windows")]
    pub gpu_scheduling_class: &'static str,
    /// Logical BGRA bytes requested from D3D11 and the equivalent full copies.
    /// These exclude conversion and do not measure physical VRAM traffic.
    #[cfg(target_os = "windows")]
    pub dxgi_gpu_copy_bytes: u64,
    #[cfg(target_os = "windows")]
    pub dxgi_gpu_full_frame_bytes: u64,
    /// Logged CPU patch bytes covered by the current DXGI update.
    #[cfg(target_os = "windows")]
    pub dxgi_replay_bytes_skipped: u64,
    /// Full CPU readbacks that used a spare instead of allocating a buffer.
    #[cfg(target_os = "windows")]
    pub dxgi_spare_reuses: u64,
    /// Full updates handed off as mapped BGRA textures instead of CPU copies.
    #[cfg(target_os = "windows")]
    pub dxgi_mapped_frames: u64,
    /// CPU time for readback or GPU copy submission per emitted frame.
    pub capture_copy_mean_milliseconds: f64,
    /// Mean RGBA→I420 conversion time per encoded frame (inside encode time).
    pub color_convert_mean_milliseconds: f64,
    /// Frames submitted to the encoder without CPU pixel copies.
    pub native_zero_copy_encodes: u64,
    /// Native frames that required CPU materialization before encode.
    pub native_cpu_fallbacks: u64,
    /// CPU frames passed by reference to the native encoder worker.
    pub shared_cpu_submissions: u64,
    /// Final adaptive-negotiation tier and cumulative tier switches (x264 only).
    pub x264_adapt_tier: Option<u8>,
    pub x264_adapt_switches: u32,
}

impl MediaSmokeReport {
    pub fn print(&self) {
        println!(
            "media-smoke={} version={} target={}-{} backend={} frames={} fps={:.2} bitrate_kbps={:.2} \
             capture_to_encode_p95_ms={:.2} encode_p95_ms={:.2} dimensions={}x{} idr={} sps={} pps={}",
            if self.passed { "pass" } else { "fail" },
            self.agent_version,
            self.target_os,
            self.target_arch,
            self.backend,
            self.frames,
            self.frames_per_second,
            self.average_bitrate_kbps,
            self.capture_to_encode_p95_milliseconds,
            self.encode_p95_milliseconds,
            self.width,
            self.height,
            self.idr_frames,
            self.sps_units,
            self.pps_units
        );
        if let (Some(p50), Some(p05)) = (self.psnr_p50_db, self.psnr_p05_db) {
            println!(
                "media-smoke psnr_p50_db={:.2} psnr_p05_db={:.2} psnr_frames={}",
                p50, p05, self.psnr_decoded_frames
            );
        }
    }
}

/// `quality.max_fps = 0` follows the primary display's refresh rate, so 120, 144 and 240 Hz
/// monitors stream at their native rate; 60 when the platform does not report one.
pub fn effective_max_fps(configured: u16) -> u16 {
    if configured != 0 {
        return configured;
    }
    Monitor::all()
        .ok()
        .and_then(|monitors| {
            let monitor = monitors
                .iter()
                .find(|monitor| monitor.is_primary().unwrap_or(false))
                .or_else(|| monitors.first())?;
            monitor.frequency().ok()
        })
        .and_then(refresh_to_fps)
        .unwrap_or(60)
}

fn refresh_to_fps(hz: f32) -> Option<u16> {
    // Display-following tops out at 120: no client decodes faster, and pacing
    // an encoder at 240fps on a 240Hz monitor quadrupled encode cost for zero
    // benefit — on a constrained link the overload alone collapsed the stream.
    (hz.is_finite() && hz >= 23.5).then(|| (hz.round() as u16).clamp(24, 120))
}

pub fn run_smoke(
    quality: &QualityConfig,
    seconds: u64,
    measure_psnr: bool,
) -> Result<MediaSmokeReport> {
    let quality = &QualityConfig {
        max_fps: effective_max_fps(quality.max_fps),
        ..quality.clone()
    };
    if !(1..=3_600).contains(&seconds) {
        bail!("media smoke duration must be between 1 and 3600 seconds");
    }
    #[cfg(windows)]
    let _gpu_priority = crate::windows_gpu_priority::GpuPriorityGuard::acquire();
    let mut encoder = CaptureEncoder::primary(
        quality.max_bitrate_kbps,
        quality.max_fps,
        quality.max_width,
        quality.max_height,
        quality.latency_mode,
        quality.encoder,
        VideoCodec::H264,
        std::env::var_os("NANOCTL_SMOKE_H264_HIGH").is_some(),
        std::env::var_os("NANOCTL_SMOKE_H264_HIGH").is_some(),
        false,
        Arc::default(),
    )?;
    if measure_psnr {
        encoder.enable_psnr_probe()?;
    }
    let started_unix_seconds = crate::update::unix_time_now()?;
    let started = Instant::now();
    let deadline = started + Duration::from_secs(seconds);
    let frame_interval = Duration::from_secs_f64(1.0 / f64::from(quality.max_fps));
    let mut next_frame = started;
    let mut frames = 0_u64;
    let mut encoded_bytes = 0_u64;
    let mut idr_frames = 0_u64;
    let mut sps_units = 0_u64;
    let mut pps_units = 0_u64;
    let mut dimensions = (0_u32, 0_u32);
    let mut fresh_frames = 0_u64;
    let mut au_sizes: Vec<u64> = Vec::new();
    let mut timing_samples = TimingSamples::default();
    let mut per_second: Vec<SmokeSecond> = Vec::new();
    let mut sec_index = started.elapsed().as_secs();
    let mut sec_frames = 0_u64;
    let mut sec_bytes = 0_u64;
    let mut sec_encode_micros = 0_u128;
    let mut sec_encode_max_micros = 0_u128;
    while Instant::now() < deadline {
        let now = Instant::now();
        if now < next_frame {
            std::thread::sleep(next_frame - now);
        }
        next_frame = Instant::now() + frame_interval;
        let (frame, timing, fresh) =
            encoder.next_access_unit_with_timings(quality.max_width, quality.max_height)?;
        if fresh {
            fresh_frames += 1;
        }
        sec_encode_micros += timing.encode.as_micros();
        sec_encode_max_micros = sec_encode_max_micros.max(timing.encode.as_micros());
        timing_samples.observe(timing, fresh);
        let second = started.elapsed().as_secs();
        if second != sec_index {
            per_second.push(SmokeSecond {
                second: sec_index,
                frames: sec_frames,
                bytes: sec_bytes,
                encode_sum_milliseconds: sec_encode_micros as f64 / 1_000.0,
                encode_max_milliseconds: sec_encode_max_micros as f64 / 1_000.0,
                x264_tier: encoder.adapt_state().map(|(tier, _)| tier),
            });
            sec_index = second;
            sec_frames = 0;
            sec_bytes = 0;
            sec_encode_micros = 0;
            sec_encode_max_micros = 0;
        }
        if frame.bytes.is_empty() {
            continue;
        }
        sec_bytes += frame.bytes.len() as u64;
        let nal_types = annex_b_nal_types(&frame.bytes)?;
        if nal_types.contains(&5) {
            idr_frames += 1;
        }
        sps_units += nal_types.iter().filter(|&&kind| kind == 7).count() as u64;
        pps_units += nal_types.iter().filter(|&&kind| kind == 8).count() as u64;
        encoded_bytes = encoded_bytes
            .checked_add(frame.bytes.len() as u64)
            .context("encoded byte counter overflow")?;
        if au_sizes.len() < MAX_TIMING_SAMPLES {
            au_sizes.push(frame.bytes.len() as u64);
        }
        frames += 1;
        sec_frames += 1;
        if dimensions == (0, 0) {
            dimensions = (frame.width, frame.height);
        }
    }
    if sec_frames > 0 || sec_encode_micros > 0 {
        per_second.push(SmokeSecond {
            second: sec_index,
            frames: sec_frames,
            bytes: sec_bytes,
            encode_sum_milliseconds: sec_encode_micros as f64 / 1_000.0,
            encode_max_milliseconds: sec_encode_max_micros as f64 / 1_000.0,
            x264_tier: encoder.adapt_state().map(|(tier, _)| tier),
        });
    }
    let elapsed = started.elapsed();
    let elapsed_seconds = elapsed.as_secs_f64().max(f64::EPSILON);
    let frames_per_second = frames as f64 / elapsed_seconds;
    let average_bitrate_kbps = encoded_bytes as f64 * 8.0 / elapsed_seconds / 1_000.0;
    let minimum_frames = (seconds as f64 * f64::from(quality.max_fps) * 0.75).floor() as u64;
    let passed = frames >= minimum_frames
        && encoded_bytes > 0
        && idr_frames > 0
        && sps_units > 0
        && pps_units > 0;
    // Auto mode may switch from a native encoder to OpenH264 after the first real frame. Report
    // the backend that completed the smoke test, not merely the one that initialized.
    let backend = encoder.encoder.name();
    let adapt_state = encoder.adapt_state();
    let psnr = encoder
        .psnr_report()
        .map(|(decoded, samples)| (decoded, samples.to_vec()));
    let timing = timing_samples.percentiles();
    Ok(MediaSmokeReport {
        schema_version: 1,
        passed,
        agent_version: env!("CARGO_PKG_VERSION"),
        target_os: std::env::consts::OS,
        target_arch: std::env::consts::ARCH,
        started_unix_seconds,
        backend,
        requested_seconds: seconds,
        requested_fps: quality.max_fps,
        requested_max_bitrate_kbps: quality.max_bitrate_kbps,
        requested_max_width: quality.max_width,
        requested_max_height: quality.max_height,
        elapsed_milliseconds: elapsed.as_millis(),
        frames,
        frames_per_second,
        encoded_bytes,
        average_bitrate_kbps,
        capture_to_encode_p50_milliseconds: timing.capture_to_encode_p50_milliseconds,
        capture_to_encode_p95_milliseconds: timing.capture_to_encode_p95_milliseconds,
        encode_p50_milliseconds: timing.encode_p50_milliseconds,
        encode_p95_milliseconds: timing.encode_p95_milliseconds,
        queue_p50_milliseconds: timing.queue_p50_milliseconds,
        psnr_p50_db: psnr
            .as_ref()
            .and_then(|(d, s)| (*d > 0).then(|| percentile_f64(s, 0.50))),
        psnr_p05_db: psnr
            .as_ref()
            .and_then(|(d, s)| (*d > 0).then(|| percentile_f64(s, 0.05))),
        psnr_decoded_frames: psnr.map_or(0, |(d, _)| d),
        fresh_frames,
        au_p50_bytes: percentile_f64(
            &au_sizes.iter().map(|size| *size as f64).collect::<Vec<_>>(),
            0.50,
        ) as u64,
        au_max_bytes: au_sizes.iter().copied().max().unwrap_or(0),
        width: dimensions.0,
        height: dimensions.1,
        idr_frames,
        sps_units,
        pps_units,
        per_second,
        #[cfg(target_os = "windows")]
        gpu_scheduling_class: crate::windows_gpu_priority::class_name(),
        #[cfg(target_os = "windows")]
        dxgi_spare_reuses: encoder
            .latest_frame
            .stats
            .dxgi_spare_reuses
            .load(Ordering::Relaxed),
        #[cfg(target_os = "windows")]
        dxgi_mapped_frames: encoder
            .latest_frame
            .stats
            .dxgi_mapped_frames
            .load(Ordering::Relaxed),
        #[cfg(target_os = "windows")]
        dxgi_replay_bytes_skipped: encoder
            .latest_frame
            .stats
            .dxgi_replay_bytes_skipped
            .load(Ordering::Relaxed),
        #[cfg(target_os = "windows")]
        dxgi_gpu_copy_bytes: encoder
            .latest_frame
            .stats
            .dxgi_gpu_copy_bytes
            .load(Ordering::Relaxed),
        #[cfg(target_os = "windows")]
        dxgi_gpu_full_frame_bytes: encoder
            .latest_frame
            .stats
            .dxgi_gpu_full_frame_bytes
            .load(Ordering::Relaxed),
        capture_copy_mean_milliseconds: {
            let captures = encoder
                .latest_frame
                .stats
                .frames_captured
                .load(Ordering::Relaxed);
            if captures > 0 {
                encoder
                    .latest_frame
                    .stats
                    .capture_ns
                    .load(Ordering::Relaxed) as f64
                    / captures as f64
                    / 1_000_000.0
            } else {
                0.0
            }
        },
        color_convert_mean_milliseconds: if frames > 0 {
            encoder.color_convert_ns() as f64 / frames as f64 / 1_000_000.0
        } else {
            0.0
        },
        native_zero_copy_encodes: encoder
            .latest_frame
            .stats
            .native_zero_copy_encodes
            .load(Ordering::Relaxed),
        shared_cpu_submissions: encoder
            .latest_frame
            .stats
            .shared_cpu_submissions
            .load(Ordering::Relaxed),
        native_cpu_fallbacks: encoder
            .latest_frame
            .stats
            .native_cpu_fallbacks
            .load(Ordering::Relaxed),
        x264_adapt_tier: adapt_state.map(|(tier, _)| tier),
        x264_adapt_switches: adapt_state.map_or(0, |(_, switches)| switches),
    })
}

#[derive(Debug, serde::Serialize)]
pub struct MediaBenchReport {
    pub schema_version: u8,
    pub agent_version: &'static str,
    pub target_os: &'static str,
    pub target_arch: &'static str,
    pub codec: String,
    pub backend: &'static str,
    pub content: &'static str,
    pub seed: u64,
    pub width: u32,
    pub height: u32,
    pub requested_seconds: u64,
    pub requested_fps: u16,
    pub requested_bitrate_kbps: u32,
    pub elapsed_milliseconds: u128,
    /// Includes input frames skipped by rate control.
    pub generated_frames: u64,
    pub frames: u64,
    pub frames_per_second: f64,
    pub encoded_bytes: u64,
    pub average_bitrate_kbps: f64,
    /// Wall-clock encode time per frame: the throughput ceiling for this codec
    /// and backend on this machine. p99 is the frame budget worst case.
    pub encode_p50_milliseconds: f64,
    pub encode_p95_milliseconds: f64,
    pub encode_p99_milliseconds: f64,
    /// Content generation time per frame. Must stay far below encode time or
    /// the harness is measuring the generator instead of the encoder.
    pub generate_p50_milliseconds: f64,
    pub generate_max_milliseconds: f64,
    pub color_convert_mean_milliseconds: f64,
    pub keyframes: u64,
    pub au_p50_bytes: u64,
    pub au_max_bytes: u64,
    pub fresh_frames: u64,
    /// Optional Y+U+V PSNR where the in-process decoder supports the codec
    /// (H.264 only); AV1 quality analysis happens offline from the bitstream.
    pub psnr_p50_db: Option<f64>,
    pub psnr_p05_db: Option<f64>,
}

/// Encodes deterministic gaming-realistic synthetic content through the real
/// capture/convert/encode pipeline. Unlike media-smoke this does not depend on
/// what the host desktop happens to show, so codec and backend comparisons are
/// reproducible across machines and runs.
#[allow(clippy::too_many_arguments)]
pub fn run_bench(
    quality: &QualityConfig,
    codec: VideoCodec,
    seconds: u64,
    width: u32,
    height: u32,
    seed: u64,
    bitstream_out: Option<&std::path::Path>,
    source_out: Option<&std::path::Path>,
    max_frames: Option<u64>,
    measure_psnr: bool,
    scene_kind: crate::bench_content::SceneKind,
) -> Result<MediaBenchReport> {
    if !(1..=600).contains(&seconds) {
        bail!("media bench duration must be between 1 and 600 seconds");
    }
    if width == 0
        || height == 0
        || width > 7680
        || height > 4320
        || !width.is_multiple_of(2)
        || !height.is_multiple_of(2)
    {
        bail!("media bench dimensions must be non-zero, even and at most 7680x4320");
    }
    if max_frames == Some(0) {
        bail!("media bench requires at least one frame");
    }
    if measure_psnr && codec != VideoCodec::H264 {
        bail!("media bench PSNR requires H.264");
    }
    let fps = effective_max_fps(quality.max_fps);
    let stats = Arc::new(PipelineStats::default());
    let latest_frame = Arc::new(LatestFrame {
        stats: stats.clone(),
        ..Default::default()
    });
    let mut encoder = CaptureEncoder::from_injected(
        width,
        height,
        latest_frame,
        quality.max_bitrate_kbps,
        fps,
        width,
        height,
        quality.latency_mode,
        quality.encoder,
        codec,
        false,
        false,
        false,
    )?;
    if measure_psnr {
        encoder.enable_psnr_probe()?;
    }
    let mut scene =
        crate::bench_content::BenchScene::new(scene_kind, width as usize, height as usize, seed);
    let mut bitstream = match bitstream_out {
        Some(path) => Some(
            std::fs::File::create(path)
                .with_context(|| format!("cannot write bitstream {}", path.display()))?,
        ),
        None => None,
    };
    let mut source_dump = match source_out {
        Some(path) => Some(
            std::fs::File::create(path)
                .with_context(|| format!("cannot write source frames {}", path.display()))?,
        ),
        None => None,
    };
    let started = Instant::now();
    let deadline = started + Duration::from_secs(seconds);
    let mut frames = 0_u64;
    let mut encoded_bytes = 0_u64;
    let mut keyframes = 0_u64;
    let mut fresh_frames = 0_u64;
    let mut au_sizes: Vec<u64> = Vec::new();
    let mut encode_micros: Vec<u64> = Vec::new();
    let mut generate_micros: Vec<u64> = Vec::new();
    let mut iterations = 0_u64;
    while match max_frames {
        Some(count) => iterations < count,
        None => Instant::now() < deadline,
    } {
        iterations += 1;
        let generate_started = Instant::now();
        let rgba = scene.next_frame().to_vec();
        let generate_elapsed = generate_started.elapsed();
        if let Some(dump) = &mut source_dump {
            use std::io::Write as _;
            dump.write_all(&rgba)?;
        }
        if generate_micros.len() < MAX_TIMING_SAMPLES {
            generate_micros.push(generate_elapsed.as_micros().min(u128::from(u64::MAX)) as u64);
        }
        if !encoder
            .latest_frame
            .replace(Frame::new(width, height, rgba))
        {
            bail!("injected capture stopped accepting frames");
        }
        let (frame, timing, fresh) = encoder.next_access_unit_with_timings(width, height)?;
        if fresh {
            fresh_frames += 1;
        }
        if encode_micros.len() < MAX_TIMING_SAMPLES {
            encode_micros.push(timing.encode.as_micros().min(u128::from(u64::MAX)) as u64);
        }
        if frame.bytes.is_empty() {
            continue;
        }
        if crate::codec::is_keyframe(codec, &frame.bytes) {
            keyframes += 1;
        }
        if let Some(out) = bitstream.as_mut() {
            use std::io::Write;
            out.write_all(&frame.bytes)
                .context("cannot write encoded bitstream")?;
        }
        encoded_bytes += frame.bytes.len() as u64;
        if au_sizes.len() < MAX_TIMING_SAMPLES {
            au_sizes.push(frame.bytes.len() as u64);
        }
        encoder.encoder.recycle_output_buffer(frame.bytes);
        frames += 1;
    }
    let elapsed = started.elapsed();
    if frames == 0 {
        bail!("media bench produced no encoded frames");
    }
    // The benchmark is unpaced. Skipped frames still advance the playback clock.
    let playback_seconds = iterations as f64 / f64::from(fps);
    let elapsed_seconds = elapsed.as_secs_f64().max(f64::EPSILON);
    let backend = encoder.encoder.name();
    let psnr = encoder
        .psnr_report()
        .map(|(decoded, samples)| (decoded, samples.to_vec()));
    let encode_ms: Vec<f64> = encode_micros.iter().map(|v| *v as f64 / 1_000.0).collect();
    let generate_ms: Vec<f64> = generate_micros
        .iter()
        .map(|v| *v as f64 / 1_000.0)
        .collect();
    Ok(MediaBenchReport {
        schema_version: 1,
        agent_version: env!("CARGO_PKG_VERSION"),
        target_os: std::env::consts::OS,
        target_arch: std::env::consts::ARCH,
        codec: codec.label().to_owned(),
        backend,
        content: match scene_kind {
            crate::bench_content::SceneKind::Gaming => "gaming-synthetic-v1",
            crate::bench_content::SceneKind::TextScroll => "text-scroll-synthetic-v1",
        },
        seed,
        width,
        height,
        requested_seconds: seconds,
        requested_fps: fps,
        requested_bitrate_kbps: quality.max_bitrate_kbps,
        elapsed_milliseconds: elapsed.as_millis(),
        generated_frames: iterations,
        frames,
        frames_per_second: frames as f64 / elapsed_seconds,
        encoded_bytes,
        average_bitrate_kbps: encoded_bytes as f64 * 8.0 / playback_seconds / 1_000.0,
        encode_p50_milliseconds: percentile_f64(&encode_ms, 0.50),
        encode_p95_milliseconds: percentile_f64(&encode_ms, 0.95),
        encode_p99_milliseconds: percentile_f64(&encode_ms, 0.99),
        generate_p50_milliseconds: percentile_f64(&generate_ms, 0.50),
        generate_max_milliseconds: generate_ms.iter().copied().fold(0.0, f64::max),
        color_convert_mean_milliseconds: encoder.color_convert_ns() as f64
            / iterations as f64
            / 1_000_000.0,
        keyframes,
        au_p50_bytes: percentile_f64(
            &au_sizes.iter().map(|size| *size as f64).collect::<Vec<_>>(),
            0.50,
        ) as u64,
        au_max_bytes: au_sizes.iter().copied().max().unwrap_or(0),
        fresh_frames,
        psnr_p50_db: psnr
            .as_ref()
            .and_then(|(d, s)| (*d > 0).then(|| percentile_f64(s, 0.50))),
        psnr_p05_db: psnr
            .as_ref()
            .and_then(|(d, s)| (*d > 0).then(|| percentile_f64(s, 0.05))),
    })
}

pub(crate) fn annex_b_nal_types(bytes: &[u8]) -> Result<Vec<u8>> {
    Ok(crate::codec::annex_b_nal_headers(bytes)?
        .into_iter()
        .map(|header| header & 0x1f)
        .collect())
}

#[derive(Clone, Copy)]
pub struct VideoQuality {
    pub max_bitrate_kbps: u32,
    pub max_fps: u16,
    pub max_width: u32,
    pub max_height: u32,
    pub latency_mode: LatencyMode,
    pub encoder_preference: EncoderPreference,
    pub codec: VideoCodec,
    pub h264_high: bool,
    pub h264_cabac: bool,
    pub full_color: bool,
}

/// Owns both halves of the capture pipeline so shutdown can wait for the blocking worker to
/// release native capture and encoder resources before a replacement session starts.
pub(crate) struct VideoPipeline {
    task: tokio::task::JoinHandle<Result<()>>,
    stop: tokio::sync::watch::Sender<bool>,
    stopped: Arc<AtomicBool>,
    pub stats: Arc<PipelineStats>,
}

impl VideoPipeline {
    pub(crate) async fn stop(self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.stop.send(true);
        // Do not abort this task. It owns a spawn_blocking capture/Media Foundation worker, and
        // Tokio cannot cancel a blocking thread after it has entered native code. Awaiting the
        // task is what makes close→reopen release the old native capture and encoder resources
        // before the next session starts.
        if let Err(error) = self.finish().await {
            tracing::warn!(error = %error, "video pipeline stopped with an error");
        }
    }

    pub(crate) async fn finish(self) -> Result<()> {
        let result = self
            .task
            .await
            .context("video pipeline task stopped unexpectedly")
            .and_then(|result| result);
        self.stats.log();
        result
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    #[cfg(test)]
    fn test_worker(finished: Arc<AtomicBool>) -> Self {
        let stopped = Arc::new(AtomicBool::new(false));
        let (stop, mut stop_rx) = tokio::sync::watch::channel(false);
        let worker_stopped = stopped.clone();
        let task = tokio::spawn(async move {
            let worker = tokio::task::spawn_blocking(move || {
                while !worker_stopped.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                finished.store(true, Ordering::Release);
            });
            let _ = stop_rx.changed().await;
            worker
                .await
                .context("test capture worker stopped unexpectedly")?;
            Ok(())
        });
        Self {
            task,
            stop,
            stopped,
            stats: Arc::default(),
        }
    }
}

pub(crate) async fn release_session_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if let Err(error) = tokio::task::spawn_blocking(|| {
        let started = Instant::now();
        // glibc releases only free pages; live allocations in other sessions remain valid.
        let trimmed = unsafe { libc::malloc_trim(0) };
        tracing::debug!(
            trim_us = started.elapsed().as_micros(),
            trimmed,
            "session allocator trimmed"
        );
    })
    .await
    {
        tracing::warn!(%error, "session allocator cleanup failed");
    }
}

/// Captures a single frame and encodes it as an IDR into the replay window so
/// a viewer's very first attach is served a stream tail immediately instead
/// of waiting for the new pipeline's first keyframe (~100ms cold). Runs on a
/// blocking thread; a no-op once any stream has warmed the window.
#[cfg(feature = "media")]
#[allow(clippy::too_many_arguments)]
pub fn spawn_video(
    video_stream: Arc<crate::udp_transport::VideoStream>,
    keyframe_requests: tokio::sync::watch::Receiver<u64>,
    link_feedback: tokio::sync::watch::Receiver<crate::udp_transport::LinkFeedback>,
    video_network: tokio::sync::watch::Sender<Option<crate::adaptive::VideoNetworkSample>>,
    viewer_limits: tokio::sync::watch::Receiver<crate::adaptive::ViewerLimits>,
    display_selection: tokio::sync::watch::Receiver<String>,
    display_selection_feedback: tokio::sync::watch::Sender<
        Option<crate::server::DisplaySelectionResult>,
    >,
    connection_state: tokio::sync::watch::Receiver<crate::udp_transport::ConnectionState>,
    quality: VideoQuality,
) -> VideoPipeline {
    spawn_video_inner(
        video_stream,
        keyframe_requests,
        link_feedback,
        video_network,
        viewer_limits,
        display_selection,
        display_selection_feedback,
        connection_state,
        quality,
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_video_inner(
    video_stream: Arc<crate::udp_transport::VideoStream>,
    keyframe_requests: tokio::sync::watch::Receiver<u64>,
    link_feedback: tokio::sync::watch::Receiver<crate::udp_transport::LinkFeedback>,
    video_network: tokio::sync::watch::Sender<Option<crate::adaptive::VideoNetworkSample>>,
    viewer_limits: tokio::sync::watch::Receiver<crate::adaptive::ViewerLimits>,
    display_selection: tokio::sync::watch::Receiver<String>,
    display_selection_feedback: tokio::sync::watch::Sender<
        Option<crate::server::DisplaySelectionResult>,
    >,
    connection_state: tokio::sync::watch::Receiver<crate::udp_transport::ConnectionState>,
    quality: VideoQuality,
) -> VideoPipeline {
    let stopped = Arc::new(AtomicBool::new(false));
    let injected_source: Option<(u32, u32, Arc<LatestFrame>)> = None;
    let stats = Arc::new(PipelineStats::default());
    let controller = RateController::new(quality.max_bitrate_kbps, quality.max_fps);
    let initial = controller.decision();
    stats
        .target_kbps
        .store(initial.bitrate_kbps, Ordering::Relaxed);
    stats.target_fps.store(initial.fps, Ordering::Relaxed);
    let writer_stats = stats.clone();
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let worker_stopped = stopped.clone();
    let task = tokio::spawn(async move {
        let encoded_slot = Arc::new(EncodedFrameSlot::with_codec(quality.codec));
        let (delivery_recovery, mut delivery_recovery_requests) =
            tokio::sync::watch::channel(0_u64);
        let producer_slot = EncodedFrameProducer(encoded_slot.clone());
        let producer_stopped = worker_stopped.clone();
        let producer_stats = writer_stats.clone();
        let producer_stream = video_stream.clone();
        let producer = tokio::task::spawn_blocking(move || -> Result<()> {
            #[cfg(windows)]
            let _timer_resolution = TimerResolutionGuard::acquire();
            #[cfg(windows)]
            let _mmcss = register_mmcss();
            #[cfg(windows)]
            let _display_wake = DisplayWakeGuard::acquire();
            #[cfg(windows)]
            let _priority = StreamingPriorityGuard::acquire();
            #[cfg(windows)]
            let _gpu_priority = crate::windows_gpu_priority::GpuPriorityGuard::acquire();
            #[cfg(windows)]
            let _wlan = WlanStreamingGuard::acquire();
            let producer_slot = producer_slot;
            #[cfg(target_os = "linux")]
            producer_stats.producer_tid.store(
                std::fs::read_link("/proc/thread-self")
                    .ok()
                    .and_then(|path| path.file_name()?.to_str()?.parse().ok())
                    .unwrap_or_default(),
                Ordering::Relaxed,
            );
            (|| -> Result<()> {
                let mut keyframe_requests = keyframe_requests;
                let mut seen_roam_keyframes = producer_stream
                    .roam_keyframe_requests
                    .load(Ordering::Acquire);
                let mut last_roam_forced_idr = None;
                let mut link_feedback = link_feedback;
                let mut last_feedback_at = None;
                let mut viewer_limits = viewer_limits;
                // A control channel can send viewport limits before this producer
                // subscribes. watch::subscribe starts at the current version, so
                // has_changed alone would silently lose that already-current
                // value; initialize from it explicitly before building the encoder.
                let mut recording = crate::flight_recorder::enabled();
                let startup_limits = viewer_limits.borrow_and_update().during(recording);
                let startup_dimensions =
                    startup_limits.resolve_dimensions(quality.max_width, quality.max_height);
                let (startup_ceiling, startup_fps_limit) =
                    startup_limits.resolve(quality.max_bitrate_kbps, quality.max_fps);
                let mut controller = controller;
                let startup = controller.set_limits(startup_ceiling, startup_fps_limit);
                if quality.codec == VideoCodec::Av1
                    && let Some(fixture) = av1_fixture_from_env()?
                {
                    return produce_av1_fixture(
                        &producer_slot.0,
                        &producer_stopped,
                        &producer_stats,
                        fixture,
                    );
                }
                let mut encoder = match injected_source {
                    Some((source_width, source_height, latest_frame)) => {
                        CaptureEncoder::from_injected(
                            source_width,
                            source_height,
                            latest_frame,
                            startup.bitrate_kbps,
                            startup_fps_limit,
                            startup_dimensions.0,
                            startup_dimensions.1,
                            quality.latency_mode,
                            quality.encoder_preference,
                            quality.codec,
                            quality.h264_high,
                            quality.h264_cabac,
                            quality.full_color,
                        )?
                    }
                    None => CaptureEncoder::primary(
                        startup.bitrate_kbps,
                        startup_fps_limit,
                        startup_dimensions.0,
                        startup_dimensions.1,
                        quality.latency_mode,
                        quality.encoder_preference,
                        quality.codec,
                        quality.h264_high,
                        quality.h264_cabac,
                        quality.full_color,
                        producer_stats.clone(),
                    )?,
                };
                let recovery_wake = &producer_stream.recovery_wake;
                recovery_wake.bind(&encoder.latest_frame);
                let mut bitrate_ceiling = startup_ceiling;
                let mut bypassing = startup_limits.unlimited;
                let mut display_selection = display_selection;
                let display_selection_feedback = display_selection_feedback;
                let mut fps = startup.fps;
                #[cfg(windows)]
                let display_sync = crate::labs::active().contains(crate::labs::DISPLAY_SYNC);
                #[cfg(windows)]
                let on_demand = crate::labs::active().contains(crate::labs::CAPTURE_ON_DEMAND);
                #[cfg(not(windows))]
                let mut pacer = DamagePacer::new(fps);
                #[cfg(windows)]
                let mut pacer = DamagePacer::new(fps).steady(display_sync);
                let mut scale = EncodeScale::new(startup.bitrate_kbps);
                // Keep fixed-size benchmarks and normal sessions independent of CPU load.
                let mut compute_scale = (std::env::var("NANOCTL_ADAPTIVE_RESOLUTION").as_deref()
                    == Ok("1"))
                .then(|| resolution_scaler::ResolutionScaler::new(fps));
                let mut last: Option<Arc<CapturedFrame>> = None;
                let mut last_encoded: Option<Arc<CapturedFrame>> = None;
                let mut pending_drain_frames: usize = 0;
                // The encoder returned an earlier frame and still works on the
                // newest one. Collect it now instead of with the next change.
                let mut finish_buffered = false;
                // Damage for captures the pacer dropped still has to reach the
                // next encoded frame; x264's constant-macroblock hints must be
                // relative to the last frame the decoder actually saw.
                let mut damage_since_encode: Option<Vec<DirtyRect>> = None;
                let mut forced_keyframe = false;
                let mut last_forced_idr: Option<Instant> = None;
                let mut udp_backpressure_seen = 0_u64;
                // Explicit requests are the low-latency repair path. A bounded
                // periodic IDR remains the last-resort safety net only for
                // transports without the reliable IDR lane; when that lane is
                // attached, every repair keyframe is already loss-proof and
                // periodic intra refreshes are pure bandwidth overhead.
                let mut last_idr_at = Instant::now();
                let mut viewer_dimensions = startup_dimensions;
                producer_stats
                    .target_kbps
                    .store(startup.bitrate_kbps, Ordering::Relaxed);
                producer_stats
                    .target_fps
                    .store(startup.fps, Ordering::Relaxed);
                let mut viewport_bitrate_scale = 1.0;
                let mut waiting_since = Instant::now();
                let mut waiting_for_writer = false;
                let mut next_frame_id = 0_u32;
                loop {
                    if producer_stopped.load(Ordering::Acquire) {
                        break;
                    }
                    if encoder
                        .forwarder
                        .as_ref()
                        .is_some_and(|thread| thread.is_finished())
                    {
                        bail!("display capture forwarding thread stopped");
                    }
                    #[cfg(windows)]
                    if on_demand {
                        encoder.latest_frame.gate.want(pacer.accepts_from());
                    }
                    // Surface pending keyframe/recovery requests before
                    // blocking on the next capture so an attach or recovery
                    // IDR encodes the frame already in hand instead of
                    // waiting out the pacer deadline (up to 50ms).
                    if keyframe_requests.has_changed().unwrap_or(false) {
                        keyframe_requests.borrow_and_update();
                        forced_keyframe = true;
                    }
                    let roam_keyframes = producer_stream
                        .roam_keyframe_requests
                        .load(Ordering::Acquire);
                    if roam_keyframes != seen_roam_keyframes {
                        seen_roam_keyframes = roam_keyframes;
                        forced_keyframe = true;
                        let now = Instant::now();
                        if last_roam_forced_idr.is_none_or(|at| {
                            now.saturating_duration_since(at) >= ROAM_FORCED_IDR_INTERVAL
                        }) {
                            last_roam_forced_idr = Some(now);
                            last_forced_idr = None;
                        }
                    }
                    if delivery_recovery_requests.has_changed().unwrap_or(false) {
                        delivery_recovery_requests.borrow_and_update();
                        forced_keyframe = true;
                    }
                    if last_idr_at.elapsed() >= PERIODIC_IDR_INTERVAL {
                        forced_keyframe = true;
                    }
                    let now = Instant::now();
                    // Keep the 16 ms cap even with recovery wakes. A busy
                    // capture queue can prevent an immediate notification.
                    let keyframe_ready = forced_keyframe
                        && last_forced_idr.is_none_or(|at| {
                            now.saturating_duration_since(at) >= FORCED_IDR_COOLDOWN
                        });
                    let wait_started = Instant::now();
                    let wait = if producer_slot.0.is_occupied() {
                        if waiting_for_writer {
                            // A changed capture is waiting. Wake on drain, then
                            // take newer pixels before consulting the pacer.
                            producer_slot.0.wait_for_writer(Duration::from_millis(4));
                            Duration::ZERO
                        } else {
                            // Keep listening for fresh captures after submission.
                            Duration::from_millis(1)
                        }
                    } else if (keyframe_ready || finish_buffered) && last.is_some() {
                        Duration::ZERO
                    } else if last.is_some() {
                        pacer.next_deadline(now).saturating_duration_since(now)
                    } else {
                        Duration::from_millis(50)
                    }
                    .min(Duration::from_millis(16));
                    let fresh = encoder.latest_frame.take_until_recovery(
                        wait,
                        &producer_stopped,
                        || {
                            last.is_some()
                                && (keyframe_requests.has_changed().unwrap_or(false)
                                    || delivery_recovery_requests.has_changed().unwrap_or(false))
                        },
                    )?;
                    let capture_wait = wait_started.elapsed();
                    producer_stats
                        .capture_wait_ns
                        .fetch_add(capture_wait.as_nanos() as u64, Ordering::Relaxed);
                    if producer_stopped.load(Ordering::Acquire) {
                        break;
                    }
                    if keyframe_requests.has_changed().unwrap_or(false) {
                        keyframe_requests.borrow_and_update();
                        forced_keyframe = true;
                    }
                    let roam_keyframes = producer_stream
                        .roam_keyframe_requests
                        .load(Ordering::Acquire);
                    if roam_keyframes != seen_roam_keyframes {
                        seen_roam_keyframes = roam_keyframes;
                        forced_keyframe = true;
                        let now = Instant::now();
                        if last_roam_forced_idr.is_none_or(|at| {
                            now.saturating_duration_since(at) >= ROAM_FORCED_IDR_INTERVAL
                        }) {
                            last_roam_forced_idr = Some(now);
                            last_forced_idr = None;
                        }
                    }
                    if delivery_recovery_requests.has_changed().unwrap_or(false) {
                        delivery_recovery_requests.borrow_and_update();
                        forced_keyframe = true;
                    }
                    if last_idr_at.elapsed() >= PERIODIC_IDR_INTERVAL {
                        forced_keyframe = true;
                    }
                    let now = Instant::now();
                    let overhead = producer_stream.udp_sink.take_video_overhead_bytes();
                    if overhead > 0 {
                        producer_stats
                            .bytes_sent
                            .fetch_add(overhead, Ordering::Relaxed);
                        producer_stats
                            .send_window
                            .lock()
                            .unwrap()
                            .writes
                            .push_back((now, overhead as usize));
                    }
                    let send_kbps = producer_stats.send_window.lock().unwrap().kbps(now);
                    producer_stats
                        .send_kbps
                        .store(send_kbps as u32, Ordering::Relaxed);
                    controller.update_sender(send_kbps, pacer.idle(), now);
                    let udp_backpressure = producer_stats
                        .udp_backpressure_events
                        .load(Ordering::Relaxed);
                    if udp_backpressure != udp_backpressure_seen {
                        udp_backpressure_seen = udp_backpressure;
                        if let Some(decision) = controller.note_local_backpressure(now) {
                            let (target_kbps, target_ceiling) = viewport_scaled_rate(
                                decision.bitrate_kbps,
                                bitrate_ceiling,
                                viewport_bitrate_scale,
                            );
                            encoder.apply_bitrate_estimate(target_kbps, target_ceiling)?;
                            fps = decision.fps;
                            pacer.set_fps(fps);
                            forced_keyframe |= scale.apply_feedback(
                                pacer.idle(),
                                decision.bitrate_kbps,
                                quality.max_width,
                                quality.max_height,
                            );
                            producer_stats
                                .target_kbps
                                .store(target_kbps, Ordering::Relaxed);
                            producer_stats.target_fps.store(fps, Ordering::Relaxed);
                        }
                    }
                    if link_feedback.has_changed().unwrap_or(false) {
                        let reports = link_feedback
                            .borrow_and_update()
                            .reports_after(last_feedback_at);
                        for sample in reports.into_iter().flatten() {
                            last_feedback_at = Some(sample.at);
                            if let Some(decision) = controller.observe(sample) {
                                let (target_kbps, target_ceiling) = viewport_scaled_rate(
                                    decision.bitrate_kbps,
                                    bitrate_ceiling,
                                    viewport_bitrate_scale,
                                );
                                encoder.apply_bitrate_estimate(target_kbps, target_ceiling)?;
                                fps = decision.fps;
                                pacer.set_fps(fps);
                                forced_keyframe |= scale.apply_feedback(
                                    pacer.idle(),
                                    decision.bitrate_kbps,
                                    quality.max_width,
                                    quality.max_height,
                                );
                                producer_stats
                                    .target_kbps
                                    .store(target_kbps, Ordering::Relaxed);
                                producer_stats.target_fps.store(fps, Ordering::Relaxed);
                            }
                            let video_decision = controller.decision();
                            let _ = video_network.send(Some(crate::adaptive::VideoNetworkSample {
                                video_kbps: video_decision.bitrate_kbps,
                                constrained: controller.network_constrained(),
                                at: now,
                            }));
                        }
                    }
                    let was_recording =
                        std::mem::replace(&mut recording, crate::flight_recorder::enabled());
                    if viewer_limits.has_changed().unwrap_or(false)
                        || was_recording != recording && viewer_limits.borrow().unlimited
                    {
                        let limits = viewer_limits.borrow_and_update().during(recording);
                        let dimensions =
                            limits.resolve_dimensions(quality.max_width, quality.max_height);
                        forced_keyframe |= dimensions != viewer_dimensions;
                        viewer_dimensions = dimensions;
                        let (ceiling, max_fps) =
                            limits.resolve(quality.max_bitrate_kbps, quality.max_fps);
                        let decision = controller.set_limits(ceiling, max_fps);
                        // Only raising the limit needs a new encoder. Lowering it is the pacer's job.
                        if limits.unlimited || bypassing {
                            encoder
                                .encoder
                                .set_max_fps(max_fps.max(startup_fps_limit))?;
                            forced_keyframe = true;
                        }
                        bypassing = limits.unlimited;
                        bitrate_ceiling = ceiling;
                        let (target_kbps, target_ceiling) = viewport_scaled_rate(
                            decision.bitrate_kbps,
                            bitrate_ceiling,
                            viewport_bitrate_scale,
                        );
                        encoder.apply_bitrate_estimate(target_kbps, target_ceiling)?;
                        fps = decision.fps;
                        pacer.set_fps(fps);
                        forced_keyframe |= scale.changed_limits(
                            decision.bitrate_kbps,
                            quality.max_width,
                            quality.max_height,
                        );
                        producer_stats
                            .target_kbps
                            .store(target_kbps, Ordering::Relaxed);
                        producer_stats.target_fps.store(fps, Ordering::Relaxed);
                    }
                    let mut switched = false;
                    if display_selection.has_changed().unwrap_or(false) {
                        let display_id = display_selection.borrow_and_update().clone();
                        if !display_id.is_empty() {
                            let result = encoder.select_display(&display_id);
                            if result.accepted {
                                recovery_wake.bind(&encoder.latest_frame);
                                last = None;
                                last_encoded = None;
                                finish_buffered = false;
                                damage_since_encode = None;
                                pacer = DamagePacer::new(fps);
                                #[cfg(windows)]
                                {
                                    pacer = pacer.steady(display_sync);
                                }
                                if let Some(scaler) = &mut compute_scale {
                                    *scaler = resolution_scaler::ResolutionScaler::new(fps);
                                }
                                forced_keyframe = true;
                                waiting_since = Instant::now();
                                switched = true;
                            }
                            // Both the viewer and input geometry follow the actual capture target.
                            display_selection_feedback.send_replace(Some(result));
                        }
                    }
                    let mut changed = false;
                    if !switched && let Some(fresh) = fresh {
                        producer_stats.fresh_frames.fetch_add(1, Ordering::Relaxed);
                        if let Some(dirty) = fresh.dirty_rects.as_deref() {
                            let damage = damage_since_encode.get_or_insert_with(Vec::new);
                            damage.extend(dirty.iter().copied());
                            compact_dirty_rects(damage);
                        } else {
                            damage_since_encode = None;
                        }
                        let compare_started = Instant::now();
                        changed = last_encoded
                            .as_ref()
                            .is_none_or(|previous| fresh.differs_from(previous));
                        producer_stats.compare_ns.fetch_add(
                            compare_started.elapsed().as_nanos() as u64,
                            Ordering::Relaxed,
                        );
                        if !changed {
                            producer_stats
                                .skipped_unchanged
                                .fetch_add(1, Ordering::Relaxed);
                            if crate::flight_recorder::enabled() {
                                crate::flight_recorder::record_video_drop(
                                    crate::flight_recorder::VideoDropMeta {
                                        frame_id: None,
                                        reason: "unchanged",
                                        queue_depth: u32::from(producer_slot.0.is_occupied()),
                                        width: fresh.frame.width,
                                        height: fresh.frame.height,
                                    },
                                );
                            }
                        }
                        last = Some(fresh);
                    }
                    let Some(captured) = last.as_ref() else {
                        if waiting_since.elapsed() >= Duration::from_secs(5) {
                            bail!("display capture stopped without a frame");
                        }
                        continue;
                    };
                    if producer_slot.0.is_occupied() {
                        // The latest pixels and accumulated damage are already in hand.
                        // A timeout after the writer drains brings no new change flag.
                        if changed {
                            pacer.defer_change(Instant::now());
                            waiting_for_writer = true;
                        }
                        // Drop before encoding, not after. Overwriting an
                        // unsent delta would advance the encoder reference
                        // chain without delivering that reference to the
                        // viewer, forcing an otherwise avoidable IDR.
                        producer_stats
                            .backpressure_skips
                            .fetch_add(1, Ordering::Relaxed);
                        if crate::flight_recorder::enabled() {
                            crate::flight_recorder::record_video_drop(
                                crate::flight_recorder::VideoDropMeta {
                                    frame_id: None,
                                    reason: "backpressure",
                                    queue_depth: 1,
                                    width: captured.frame.width,
                                    height: captured.frame.height,
                                },
                            );
                        }
                        continue;
                    }
                    waiting_for_writer = false;
                    // Forced IDRs must be rate-limited: each one costs
                    // 50-200KB on the wire, so honoring every request or
                    // recovery notice turns congestion into a keyframe storm
                    // that deepens the congestion. A request that arrives during
                    // the cooldown remains pending instead of being discarded;
                    // the producer wakes at least every 16ms and performs it as
                    // soon as the cooldown expires.
                    let now = Instant::now();
                    let force_now = forced_keyframe
                        && last_forced_idr.is_none_or(|at| {
                            now.saturating_duration_since(at) >= FORCED_IDR_COOLDOWN
                        });
                    if force_now {
                        encoder.encoder.force_keyframe();
                        last_forced_idr = Some(now);
                        forced_keyframe = false;
                    }
                    if pending_drain_frames > 0 && !changed && !force_now {
                        let finish_only = std::mem::take(&mut finish_buffered);
                        let finish_started = Instant::now();
                        if let Some(mut frame) = encoder.encoder.finish_buffered() {
                            let is_idr =
                                encoder.encoder.last_frame_is_keyframe().unwrap_or_else(|| {
                                    crate::codec::prepare_access_unit(
                                        quality.codec,
                                        &mut frame.bytes,
                                    )
                                });
                            if is_idr {
                                last_idr_at = Instant::now();
                            }
                            pending_drain_frames = encoder.encoder.buffered_frames();
                            finish_buffered = pending_drain_frames > 0;
                            let frame_id = next_frame_id;
                            next_frame_id = next_frame_id.wrapping_add(1);
                            let wait = finish_started.elapsed();
                            #[cfg(windows)]
                            if let Some(source) = &last_encoded {
                                producer_stream.udp_sink.gaming.encode(
                                    frame_id,
                                    source.captured_at.elapsed(),
                                    wait,
                                );
                            }
                            if crate::flight_recorder::enabled() {
                                crate::flight_recorder::record_json_with_frame(
                                    "video",
                                    "video.finish_buffered",
                                    frame_id,
                                    serde_json::json!({
                                        "wait_us": wait.as_micros() as u64,
                                        "is_keyframe": is_idr,
                                        "encoded_bytes": frame.bytes.len(),
                                        "still_buffered": pending_drain_frames,
                                    }),
                                );
                            }
                            producer_stats
                                .frames_encoded
                                .fetch_add(1, Ordering::Relaxed);
                            if !producer_slot
                                .0
                                .replace_with_keyframe(frame, Some(frame_id), is_idr)
                            {
                                break;
                            }
                            continue;
                        }
                        if finish_only {
                            // Keep the normal schedule for submitting it again.
                            continue;
                        }
                    }
                    #[cfg(windows)]
                    if display_sync {
                        let shift = producer_stream.frame_shift_us.swap(0, Ordering::Relaxed);
                        if shift != 0 {
                            pacer.shift(shift);
                            producer_stats.frame_shifts.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    let encode_demand = changed || pending_drain_frames > 0;
                    let keepalive = pacer.idle() && !encode_demand && !force_now;
                    #[cfg(target_os = "windows")]
                    let action = pacer.on_capture_frame(Instant::now(), encode_demand, force_now);
                    #[cfg(not(target_os = "windows"))]
                    let action = pacer.on_frame(Instant::now(), encode_demand, force_now);
                    if action == PaceAction::Skip {
                        producer_stats.pacer_skips.fetch_add(1, Ordering::Relaxed);
                        if crate::flight_recorder::enabled() {
                            crate::flight_recorder::record_video_drop(
                                crate::flight_recorder::VideoDropMeta {
                                    frame_id: None,
                                    reason: "pacer_skip",
                                    queue_depth: u32::from(producer_slot.0.is_occupied()),
                                    width: captured.frame.width,
                                    height: captured.frame.height,
                                },
                            );
                        }
                        continue;
                    }
                    #[cfg(windows)]
                    if on_demand {
                        // Encoding blocks this thread. Let capture plan the next frame now.
                        encoder.latest_frame.gate.want(pacer.accepts_from());
                    }
                    // Idle liveness is a five-byte sequence watermark emitted
                    // by the UDP writer. Encoding the unchanged desktop again only
                    // pays for loss detection, not new image data.
                    if keepalive {
                        producer_stats.keepalives.fetch_add(1, Ordering::Relaxed);
                        if crate::flight_recorder::enabled() {
                            crate::flight_recorder::record_video_drop(
                                crate::flight_recorder::VideoDropMeta {
                                    frame_id: None,
                                    reason: "idle_keepalive",
                                    queue_depth: u32::from(producer_slot.0.is_occupied()),
                                    width: captured.frame.width,
                                    height: captured.frame.height,
                                },
                            );
                        }
                        continue;
                    }
                    let (scale_width, scale_height) =
                        scale.limits(quality.max_width, quality.max_height);
                    let max_width = scale_width.min(viewer_dimensions.0);
                    let max_height = scale_height.min(viewer_dimensions.1);
                    let (content_width, content_height) = captured.content_dimensions();
                    let caps = (max_width, max_height);
                    let (max_width, max_height) = compute_scale.as_ref().map_or(caps, |scaler| {
                        scaler.limits((content_width, content_height), caps)
                    });
                    let (viewer_fit_width, viewer_fit_height) = fit_dimensions(
                        content_width,
                        content_height,
                        viewer_dimensions.0,
                        viewer_dimensions.1,
                    );
                    let viewport_scale = (f64::from(viewer_fit_width)
                        * f64::from(viewer_fit_height)
                        / (f64::from(content_width) * f64::from(content_height)))
                    .min(1.0);
                    if (viewport_scale - viewport_bitrate_scale).abs() >= 0.005 {
                        viewport_bitrate_scale = viewport_scale;
                        controller.set_rate_scale(viewport_rate_scale(viewport_bitrate_scale));
                        let decision = controller.decision();
                        let (target_kbps, target_ceiling) = viewport_scaled_rate(
                            decision.bitrate_kbps,
                            bitrate_ceiling,
                            viewport_bitrate_scale,
                        );
                        encoder.apply_bitrate_estimate(target_kbps, target_ceiling)?;
                        producer_stats
                            .target_kbps
                            .store(target_kbps, Ordering::Relaxed);
                    }
                    let frame_id = next_frame_id;
                    next_frame_id = next_frame_id.wrapping_add(1);
                    let recording = crate::flight_recorder::enabled();
                    let color_before_ns = if recording {
                        encoder.color_convert_ns()
                    } else {
                        0
                    };
                    let encode_submit_mono_us = if recording {
                        crate::flight_recorder::mono_us()
                    } else {
                        0
                    };
                    while let Some(buf) = producer_slot.0.take_recycled_buffer() {
                        encoder.encoder.recycle_output_buffer(buf);
                    }
                    let buffered_before = encoder.encoder.buffered_frames();
                    let (mut frame, timing) = encoder.encode_captured_frame_with_damage(
                        captured,
                        max_width,
                        max_height,
                        damage_since_encode.as_deref(),
                    )?;
                    let encode_complete_mono_us = if recording {
                        crate::flight_recorder::mono_us()
                    } else {
                        0
                    };
                    // Media Foundation already inspected and stripped the output
                    // while repairing its cached sequence headers.
                    if quality.codec == VideoCodec::Av1 && !frame.bytes.is_empty() {
                        producer_stats.software_av1.store(
                            encoder.encoder.id() == "software-svt-av1",
                            Ordering::Relaxed,
                        );
                    }
                    let frame_is_idr = !frame.bytes.is_empty()
                        && encoder.encoder.last_frame_is_keyframe().unwrap_or_else(|| {
                            crate::codec::prepare_access_unit(quality.codec, &mut frame.bytes)
                        });
                    if frame.bytes.is_empty() {
                        let buffered = encoder.encoder.buffered_frames();
                        // The encoder holds this frame, so later captures must be
                        // compared with it. A frame dropped before submission does
                        // not raise the count.
                        if buffered > buffered_before {
                            last_encoded = Some(captured.clone());
                        }
                        finish_buffered = false;
                        pending_drain_frames = pending_drain_frames.max(buffered);
                        if crate::flight_recorder::enabled() {
                            crate::flight_recorder::record_video_drop(
                                crate::flight_recorder::VideoDropMeta {
                                    frame_id: Some(frame_id),
                                    reason: "empty_encoded",
                                    queue_depth: u32::from(producer_slot.0.is_occupied()),
                                    width: captured.frame.width,
                                    height: captured.frame.height,
                                },
                            );
                        }
                        continue;
                    }
                    if frame_is_idr {
                        last_idr_at = Instant::now();
                    } else if changed && let Some(scaler) = &mut compute_scale {
                        scaler.set_fps(fps);
                        // Measure preprocessing and encoding, excluding time spent waiting in the queue.
                        scaler.observe(timing.capture_to_encode.saturating_sub(timing.queue));
                    }
                    #[cfg(windows)]
                    producer_stream.udp_sink.gaming.encode(
                        frame_id,
                        timing.capture_to_encode,
                        timing.encode,
                    );
                    if recording {
                        let resize_nv12_us = encoder
                            .color_convert_ns()
                            .saturating_sub(color_before_ns)
                            .saturating_div(1_000)
                            .min(u32::MAX as u64)
                            as u32;
                        let capture_mono_us = encode_complete_mono_us.saturating_sub(
                            timing.capture_to_encode.as_micros().min(u64::MAX as u128) as u64,
                        );
                        crate::flight_recorder::record_video_frame(
                            crate::flight_recorder::VideoFrameMeta {
                                frame_id,
                                capture_mono_us,
                                dirty: changed,
                                resize_nv12_us,
                                encode_submit_mono_us,
                                encode_complete_mono_us,
                                encode_us: timing.encode.as_micros().min(u32::MAX as u128) as u32,
                                queue_us: timing.queue.as_micros().min(u32::MAX as u128) as u32,
                                capture_wait_us: capture_wait.as_micros().min(u32::MAX as u128)
                                    as u32,
                                codec: quality.codec.id(),
                                profile: encoder.encoder.id(),
                                is_keyframe: frame_is_idr,
                                encoded_bytes: frame.bytes.len() as u32,
                                average_qp: encoder.encoder.average_qp(),
                                target_kbps: producer_stats.target_kbps.load(Ordering::Relaxed),
                                target_fps: controller.decision().fps,
                                width: frame.width,
                                height: frame.height,
                                queue_depth: u32::from(producer_slot.0.is_occupied()),
                            },
                        );
                    }
                    if let Some(damage) = damage_since_encode.as_mut() {
                        damage.clear();
                    }
                    // `changed` already ran this exact comparison for fresh
                    // frames; only re-compare for keepalive/pace re-encodes.
                    let same_capture = last_encoded
                        .as_ref()
                        .is_some_and(|previous| Arc::ptr_eq(captured, previous));
                    let changed_output = changed
                        || (!same_capture
                            && last_encoded
                                .as_ref()
                                .is_none_or(|previous| captured.differs_from(previous)));
                    if changed_output {
                        pending_drain_frames = encoder.encoder.buffered_frames();
                    } else {
                        pending_drain_frames = pending_drain_frames.saturating_sub(1);
                    }
                    if changed_output {
                        #[cfg(target_os = "linux")]
                        if let Some(started) = producer_stats.damage_started.lock().unwrap().take()
                        {
                            let elapsed = started.elapsed().as_nanos() as u64;
                            producer_stats.first_change_capture_ready_ns.store(
                                captured
                                    .captured_at
                                    .saturating_duration_since(started)
                                    .as_nanos() as u64,
                                Ordering::Relaxed,
                            );
                            producer_stats
                                .first_change_encode_ns
                                .store(timing.encode.as_nanos() as u64, Ordering::Relaxed);
                            producer_stats
                                .first_change_samples
                                .fetch_add(1, Ordering::Relaxed);
                            producer_stats
                                .first_change_last_ns
                                .store(elapsed, Ordering::Relaxed);
                            producer_stats
                                .first_change_max_ns
                                .fetch_max(elapsed, Ordering::Relaxed);
                        }
                        producer_stats
                            .changed_encodes
                            .fetch_add(1, Ordering::Relaxed);
                    } else {
                        producer_stats
                            .unchanged_encodes
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    last_encoded = Some(captured.clone());
                    // Only a changed frame is worth collecting early. A repeat of a
                    // still screen can stay inside, and must not keep this loop awake.
                    finish_buffered = pending_drain_frames > 0;
                    producer_stats
                        .encoded_width
                        .store(frame.width, Ordering::Relaxed);
                    producer_stats
                        .encoded_height
                        .store(frame.height, Ordering::Relaxed);
                    producer_stats
                        .frames_encoded
                        .fetch_add(1, Ordering::Relaxed);
                    if keepalive {
                        producer_stats.keepalives.fetch_add(1, Ordering::Relaxed);
                    }
                    if !producer_slot
                        .0
                        .replace_with_keyframe(frame, Some(frame_id), frame_is_idr)
                    {
                        break;
                    }
                }
                Ok(())
            })()
        });
        let mut stats_tick = tokio::time::interval(Duration::from_secs(
            if crate::flight_recorder::enabled()
                || tracing::enabled!(
                    target: "nanoctl::encoder", tracing::Level::DEBUG
                )
            {
                1
            } else {
                10
            },
        ));
        stats_tick.tick().await;
        let mut seq = 0_u32;
        let mut stop_rx = stop_rx;
        let mut connection_state = connection_state;
        let mut reference_recovery = ReferenceRecovery {
            codec: quality.codec,
            pending: false,
        };
        let mut heartbeat = tokio::time::interval(IDLE_KEEPALIVE);
        let mut last_activity = Instant::now();
        let mut failed_since = None;
        let mut write_result = Ok(());
        'writer: loop {
            tokio::select! {
                _ = stats_tick.tick() => writer_stats.log(),
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() { break; }
                }
                _ = heartbeat.tick() => {
                    if last_activity.elapsed() < IDLE_KEEPALIVE { continue; }
                    if let Err(error) = video_stream
                        .udp_sink
                        .send_video(&video_heartbeat_message(seq), false)
                        .await
                    {
                        tracing::debug!(%error, "UDP heartbeat failed");
                    }
                    last_activity = Instant::now();
                }
                frame = take_encoded_when_connected(&encoded_slot, &mut connection_state) => {
                    let Some((queued, dropped)) = frame else { break; };
                    let QueuedEncodedFrame {
                        frame,
                        frame_id,
                        is_keyframe: is_idr,
                    } = queued;
                    video_stream.udp_sink.note_encoded_video_frame();
                    if !reference_recovery.admit_known(is_idr, dropped, &delivery_recovery) {
                        if crate::flight_recorder::enabled() {
                            crate::flight_recorder::record_video_drop(
                                crate::flight_recorder::VideoDropMeta {
                                    frame_id,
                                    reason: "reference_recovery",
                                    queue_depth: dropped as u32,
                                    width: frame.width,
                                    height: frame.height,
                                },
                            );
                        }
                        encoded_slot.recycle_buffer(frame.bytes);
                        continue;
                    }
                    if video_stream.needs_keyframe.load(Ordering::Acquire) && !is_idr {
                        if crate::flight_recorder::enabled() {
                            crate::flight_recorder::record_video_drop(
                                crate::flight_recorder::VideoDropMeta {
                                    frame_id,
                                    reason: "waiting_keyframe",
                                    queue_depth: 0,
                                    width: frame.width,
                                    height: frame.height,
                                },
                            );
                        }
                        encoded_slot.recycle_buffer(frame.bytes);
                        continue;
                    }
                    let sink = &video_stream.udp_sink;
                    let udp_seq = seq;
                    let fragmenter = crate::udp_transport::VideoFragmenter::new(
                        seq,
                        is_idr,
                        &frame.bytes,
                        crate::udp_transport::UDP_VIDEO_CHUNK,
                    );
                    let parts = fragmenter.parts();
                    seq = seq.wrapping_add(1);
                    let sent_at = Instant::now();
                    let mut sent = 0_u64;
                    let pacing_kbps = writer_stats.target_kbps.load(Ordering::Relaxed);
                    let wire_bytes = fragmenter.wire_bytes();
                    sink.start_video_frame(wire_bytes, pacing_kbps, is_idr);
                    let delivery = async {
                        let Some(frame_sent) = sink
                            .send_video_fragmenter(&fragmenter)
                            .await?
                        else {
                            bail!("UDP peer is unavailable");
                        };
                        sent = frame_sent;
                        let now = Instant::now();
                        let mut delivery = writer_stats.video_delivery.lock().unwrap();
                        let (first, _) = delivery.unwrap_or((now, now));
                        *delivery = Some((first, now));
                        Ok(())
                    };
                    let result = tokio::select! {
                        biased;
                        _ = stop_rx.changed() => None,
                        result = await_video_delivery(delivery, VIDEO_SAMPLE_WRITE_TIMEOUT) => Some(result),
                    };
                    sink.finish_video_frame();
                    encoded_slot.recycle_buffer(frame.bytes);
                    let Some(result) = result else { break 'writer; };
                    let failed = result.is_err();
                    #[cfg(windows)]
                    if !failed && let Some(id) = frame_id {
                        sink.gaming.sent(id, udp_seq, sent_at.elapsed());
                    }
                    if crate::flight_recorder::enabled() && let Some(frame_id) = frame_id {
                        crate::flight_recorder::record_json_with_frame(
                            "video", "video.transport", frame_id,
                            serde_json::json!({"udp_seq": udp_seq, "parts": parts,
                                "bytes_sent": sent, "failed": failed,
                                "send_us": sent_at.elapsed().as_micros().min(u64::MAX as u128) as u64}),
                        );
                    }
                    if let Err(error) = result {
                        tracing::warn!(%error, "UDP video send failed");
                    }
                    writer_stats.send_ns.fetch_add(sent_at.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    writer_stats.sample_writes.fetch_add(1, Ordering::Relaxed);
                    if sent > 0 {
                        writer_stats.bytes_sent.fetch_add(sent, Ordering::Relaxed);
                        writer_stats.send_window.lock().unwrap().writes.push_back((Instant::now(), sent as usize));
                        last_activity = Instant::now();
                    }
                    if failed {
                        video_stream.needs_keyframe.store(true, Ordering::Release);
                        delivery_recovery.send_modify(|n| *n = n.wrapping_add(1));
                        video_stream.wake_for_recovery();
                    } else if is_idr {
                        video_stream.needs_keyframe.store(false, Ordering::Release);
                    }
                    if delivery_failure_grace_elapsed(failed, &mut failed_since, Instant::now()) {
                        write_result = Err(anyhow!(VideoDeliveryUnavailable));
                        break;
                    }
                }
            }
        }
        worker_stopped.store(true, Ordering::Release);
        let producer_result = producer
            .await
            .context("video capture worker stopped unexpectedly")?;
        producer_result?;
        write_result?;
        Ok(())
    });
    VideoPipeline {
        task,
        stop,
        stopped,
        stats,
    }
}

/// Converts clipped source-space dirty rectangles into x264's row-major
/// 16x16 macroblock hints for the resized encode dimensions. The four-pixel
/// source margin covers scaler/chroma phase bleed; overlap outside a reported
/// dirty region stays marked constant. 1 means provably constant, 0 means
/// x264 must run normal analysis.
fn constant_mb_map_into(
    scratch: &mut Vec<u8>,
    dirty_rects: Option<&[DirtyRect]>,
    source_width: u32,
    source_height: u32,
    target_width: u32,
    target_height: u32,
) -> bool {
    let Some(dirty_rects) = dirty_rects else {
        scratch.clear();
        return false;
    };
    if source_width == 0 || source_height == 0 || target_width == 0 || target_height == 0 {
        scratch.clear();
        return false;
    }
    let mb_width = target_width.div_ceil(16);
    let mb_height = target_height.div_ceil(16);
    scratch.clear();
    scratch.resize((mb_width * mb_height) as usize, 1_u8);
    let map = scratch.as_mut_slice();
    for rect in dirty_rects {
        let left = rect.left.saturating_sub(4).min(source_width) as u64;
        let right = (rect.right as u64 + 4).min(u64::from(source_width));
        let top = rect.top.saturating_sub(4).min(source_height) as u64;
        let bottom = (rect.bottom as u64 + 4).min(u64::from(source_height));
        if right <= left || bottom <= top {
            continue;
        }
        let source_width = u64::from(source_width);
        let source_height = u64::from(source_height);
        let target_width = u64::from(target_width);
        let target_height = u64::from(target_height);
        let x0 = ((left * target_width / source_width) as u32 / 16).min(mb_width);
        let x1 = ((right * target_width).div_ceil(source_width) as u32)
            .div_ceil(16)
            .min(mb_width);
        let y0 = ((top * target_height / source_height) as u32 / 16).min(mb_height);
        let y1 = ((bottom * target_height).div_ceil(source_height) as u32)
            .div_ceil(16)
            .min(mb_height);
        for y in y0..y1 {
            let row = y as usize * mb_width as usize;
            for x in x0..x1 {
                map[row + x as usize] = 0;
            }
        }
    }
    true
}

#[cfg(test)]
fn constant_mb_map(
    dirty_rects: Option<&[DirtyRect]>,
    source_width: u32,
    source_height: u32,
    target_width: u32,
    target_height: u32,
) -> Option<Vec<u8>> {
    let mut map = Vec::new();
    constant_mb_map_into(
        &mut map,
        dirty_rects,
        source_width,
        source_height,
        target_width,
        target_height,
    )
    .then_some(map)
}

fn fit_dimensions(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let scale = (f64::from(max_width) / f64::from(width))
        .min(f64::from(max_height) / f64::from(height))
        .min(1.0);
    let fitted_width = ((f64::from(width) * scale).floor() as u32).max(2) & !1;
    let fitted_height = ((f64::from(height) * scale).floor() as u32).max(2) & !1;
    (fitted_width, fitted_height)
}

#[cfg(test)]
mod tests {
    use super::{
        EncodedFrame, EncodedFrameSlot, EncoderBackend, EncoderProbeCache, EncoderSettings,
        FrameEncoder, HARDWARE_BACKENDS, HardwareBackend, LatestFrame, PixelFormat,
        ReferenceRecovery, SoftwareEncoder, TimingSample, TimingSamples,
        VIDEO_DELIVERY_FAILURE_GRACE, annex_b_nal_types, avcc_to_annex_b, await_video_delivery,
        bitrate_target, delivery_failure_grace_elapsed, fit_dimensions, video_data_messages,
        video_heartbeat_message, viewport_scaled_rate,
    };
    const VIDEO_CHUNK: usize = crate::udp_transport::UDP_VIDEO_CHUNK;
    use crate::codec::VideoCodec;
    use crate::config::{EncoderPreference, LatencyMode};
    use openh264::formats::{RgbSliceU8, YUVBuffer, YUVSource};
    use proptest::prelude::*;

    #[test]
    fn encoder_probe_cache_reuses_success_and_explicit_invalidation_reprobes() {
        let cache = EncoderProbeCache::new();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let probe = || {
            calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            Ok(("hardware-test", "test backend"))
        };
        assert_eq!(
            cache.probe(EncoderPreference::Auto, probe).unwrap(),
            ("hardware-test", "test backend")
        );
        assert_eq!(
            cache.probe(EncoderPreference::Auto, probe).unwrap(),
            ("hardware-test", "test backend")
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::Acquire), 1);
        cache.invalidate();
        assert_eq!(
            cache.probe(EncoderPreference::Auto, probe).unwrap(),
            ("hardware-test", "test backend")
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::Acquire), 2);
    }

    #[test]
    fn encoder_probe_cache_invalidation_during_probe_rejects_stale_fill() {
        use std::sync::{Arc, Barrier};
        let cache = Arc::new(EncoderProbeCache::new());
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = {
            let (cache, entered, release) = (cache.clone(), entered.clone(), release.clone());
            std::thread::spawn(move || {
                cache
                    .probe(EncoderPreference::Auto, || {
                        entered.wait();
                        release.wait();
                        Ok(("old-device", "old device"))
                    })
                    .unwrap()
            })
        };
        entered.wait();
        cache.invalidate();
        release.wait();
        assert_eq!(worker.join().unwrap().0, "old-device");
        assert!(cache.entries().probes.is_empty());
        assert_eq!(
            cache
                .probe(EncoderPreference::Auto, || Ok(("new-device", "new device")))
                .unwrap()
                .0,
            "new-device"
        );
    }

    #[test]
    fn encoder_probe_cache_retries_hardware_after_degraded_auto_success() {
        let cache = EncoderProbeCache::new();
        let degraded = cache
            .probe(EncoderPreference::Auto, || {
                // Same callback as a native hardware-open failure during probing.
                // It must neither deadlock nor cache the eventual software success.
                cache.invalidate();
                Ok(("software-openh264", "OpenH264"))
            })
            .unwrap();
        assert_eq!(degraded.0, "software-openh264");
        assert!(cache.entries().probes.is_empty());
        let recovered = cache
            .probe(EncoderPreference::Auto, || Ok(("hardware", "recovered")))
            .unwrap();
        assert_eq!(recovered.0, "hardware");
        assert_eq!(
            cache
                .probe(EncoderPreference::Auto, || panic!(
                    "clean success must be cached"
                ))
                .unwrap(),
            recovered
        );
        // An explicit software selection is clean and remains cacheable.
        cache
            .probe(EncoderPreference::Software, || {
                Ok(("software-openh264", "OpenH264"))
            })
            .unwrap();
        cache
            .probe(EncoderPreference::Software, || {
                panic!("software success must be cached")
            })
            .unwrap();
    }

    #[test]
    fn encoder_probe_cache_serializes_concurrent_misses() {
        use std::sync::{
            Arc, Barrier,
            atomic::{AtomicUsize, Ordering},
        };
        let cache = Arc::new(EncoderProbeCache::new());
        let start = Arc::new(Barrier::new(8));
        let calls = Arc::new(AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let (cache, start, calls) = (cache.clone(), start.clone(), calls.clone());
                scope.spawn(move || {
                    start.wait();
                    cache
                        .probe(EncoderPreference::Auto, || {
                            calls.fetch_add(1, Ordering::Relaxed);
                            Ok(("hardware", "test backend"))
                        })
                        .unwrap();
                });
            }
        });
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn encoder_probe_auto_validates_software_after_native_timeout_without_waiting_for_drop() {
        use super::native_encoder_owner::{Admission, probe_with};
        use std::sync::{Arc, mpsc};

        let cache = Arc::new(EncoderProbeCache::new());
        let invalidated = cache.clone();
        let admission = Admission::new(move || invalidated.invalidate());
        let (release, stalled) = mpsc::channel();
        let mut stalled = Some(stalled);
        let probed = cache
            .probe(EncoderPreference::Auto, || {
                super::probe_encoder_with(
                    EncoderPreference::Auto,
                    &[FAILING_HARDWARE],
                    |hardware, _| {
                        let stalled = stalled.take().unwrap();
                        probe_with(
                            admission.clone(),
                            hardware.id,
                            Duration::from_millis(50),
                            move || {
                                stalled.recv_timeout(Duration::from_secs(5)).unwrap();
                                Ok((hardware.id, hardware.name))
                            },
                        )
                    },
                )
            })
            .unwrap();
        assert_eq!(probed.0, preferred_software_id());
        assert!(cache.entries().probes.is_empty());
        // A direct software probe does not enter admission, even while the old
        // worker still owns the native backend.
        let software =
            super::probe_encoder_with(EncoderPreference::Software, &[FAILING_HARDWARE], |_, _| {
                panic!("software entered native admission")
            })
            .unwrap();
        assert_eq!(software, probed);
        release.send(()).unwrap();
    }

    #[test]
    fn encoder_probe_explicit_software_does_not_wait_for_native_cache_miss() {
        use std::sync::{Arc, mpsc};

        let cache = Arc::new(EncoderProbeCache::new());
        let (entered, entered_rx) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        let native_cache = cache.clone();
        let native = std::thread::spawn(move || {
            native_cache.probe(EncoderPreference::Auto, || {
                entered.send(()).unwrap();
                stalled.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(("native", "native"))
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (done, done_rx) = mpsc::channel();
        let software_cache = cache.clone();
        let software = std::thread::spawn(move || {
            done.send(software_cache.probe(EncoderPreference::Software, || {
                Ok(("software-openh264", "OpenH264"))
            }))
            .unwrap();
        });
        let result = done_rx.recv_timeout(Duration::from_secs(1));
        release.send(()).unwrap();
        native.join().unwrap().unwrap();
        software.join().unwrap();
        assert_eq!(result.unwrap().unwrap().0, "software-openh264");
    }

    #[test]
    fn encoder_probe_warmup_encodes_a_real_software_access_unit() {
        let mut encoder = SoftwareEncoder::new(1_000, 30, LatencyMode::Balanced, false).unwrap();
        super::warm_encoder_probe(&mut encoder, VideoCodec::H264).unwrap();
    }

    #[test]
    fn video_wire_messages_use_compact_optional_headers() {
        let delta = video_data_messages(1, false, &[7; 10]);
        assert_eq!(delta.len(), 1);
        assert_eq!(delta[0].len(), 15);
        assert_eq!(&delta[0][..5], &[1, 0, 0, 0, 0]);

        let timestamped = video_data_messages(16, false, &[7; 10]);
        assert_eq!(timestamped[0][4], 4);
        assert_eq!(timestamped[0].len(), 23);

        let keyframe = video_data_messages(32, true, &vec![9; 100_000]);
        let expected_parts = 100_000_usize.div_ceil(VIDEO_CHUNK);
        assert_eq!(keyframe.len(), expected_parts);
        assert_eq!(keyframe[0][4], 7);
        assert_eq!(
            &keyframe[0][5..9],
            &[0, 0, expected_parts as u8, (expected_parts >> 8) as u8]
        );
        assert_eq!(keyframe[0].len(), 17 + VIDEO_CHUNK);
        assert_eq!(keyframe[1][4], 3);
        assert_eq!(keyframe[expected_parts - 1][4], 7);
        assert_eq!(
            keyframe[expected_parts - 1].len(),
            17 + (100_000 - (expected_parts - 1) * VIDEO_CHUNK)
        );

        let fragmented_delta = video_data_messages(33, false, &vec![8; 10_000]);
        assert_eq!(fragmented_delta.len(), 10_000_usize.div_ceil(VIDEO_CHUNK));
        assert_eq!(fragmented_delta[0].len(), 9 + VIDEO_CHUNK);

        let heartbeat = video_heartbeat_message(0x0102_0304);
        assert_eq!(&heartbeat[..], &[4, 3, 2, 1, 8]);
    }

    #[test]
    fn viewport_bitrate_scaling_preserves_more_bits_per_pixel() {
        assert_eq!(viewport_scaled_rate(12_000, 12_000, 1.0), (12_000, 12_000));
        // 1080p in a 720p viewport has 4/9 of the pixels. The measured 0.8
        // exponent still gives the smaller encode more bits per visible pixel
        // than a linear pixel-ratio cut.
        assert_eq!(
            viewport_scaled_rate(12_000, 12_000, 4.0 / 9.0),
            (6_272, 6_272)
        );
    }
    use crate::display::{Frame, ImageBuffer, Rgba, RgbaImage};
    use std::time::{Duration, Instant};

    #[test]
    fn send_rate_window_counts_successful_payloads_and_expires_idle_bytes() {
        let now = Instant::now();
        let mut window = super::SendRateWindow::default();
        assert_eq!(window.kbps(now), 0.0);
        window.writes.push_back((now, 125_000));
        window
            .writes
            .push_back((now + Duration::from_secs(1), 125_000));
        assert_eq!(window.kbps(now + Duration::from_secs(1)), 1_000.0);
        assert_eq!(window.kbps(now + Duration::from_millis(2001)), 500.0);
        assert_eq!(window.kbps(now + Duration::from_secs(4)), 0.0);
        assert!(window.writes.is_empty());
    }

    #[tokio::test]
    async fn stopping_a_video_pipeline_waits_for_the_blocking_capture_worker() {
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pipeline = super::VideoPipeline::test_worker(finished.clone());
        assert_eq!(
            pipeline
                .stats
                .frames_encoded
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );

        pipeline.stop().await;

        assert!(finished.load(std::sync::atomic::Ordering::Acquire));
    }

    #[tokio::test]
    async fn capture_worker_panic_closes_the_encoded_frame_slot() {
        let slot = std::sync::Arc::new(super::EncodedFrameSlot::new());
        let producer = super::EncodedFrameProducer(slot.clone());
        let worker = tokio::task::spawn_blocking(move || {
            let _producer = producer;
            panic!("injected capture worker panic");
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), slot.take())
                .await
                .expect("slot should close after capture worker stops")
                .is_none()
        );
        assert!(worker.await.unwrap_err().is_panic());
    }

    #[tokio::test]
    async fn session_memory_cleanup_preserves_live_buffers_and_is_repeatable() {
        super::release_session_memory().await;
        let pixels = vec![37_u8; 4 * 1024 * 1024];
        super::release_session_memory().await;
        assert!(pixels.iter().all(|byte| *byte == 37));
        drop(pixels);
        super::release_session_memory().await;
    }

    #[test]
    fn idle_feedback_preserves_detail_until_motion_confirms_the_cut() {
        let mut scale = super::EncodeScale::new(8_000);
        assert!(!scale.apply_feedback(true, 500, 2560, 1440));
        assert_eq!(scale.limits(2560, 1440), (2560, 1440));
        assert!(scale.apply_feedback(false, 500, 2560, 1440));
        assert_eq!(scale.limits(2560, 1440), (640, 360));
        assert!(scale.apply_feedback(true, 8_000, 2560, 1440));
        assert_eq!(scale.limits(2560, 1440), (2560, 1440));
    }

    #[test]
    fn encode_scale_bounds_low_rate_keyframes_and_has_recovery_hysteresis() {
        let mut scale = super::EncodeScale::new(2_000);
        assert_eq!(scale.limits(1920, 1080), (1920, 1080));
        assert!(scale.update(1_400));
        assert_eq!(scale.limits(1920, 1080), (960, 540));
        assert!(!scale.update(1_700));
        assert!(scale.update(500));
        assert_eq!(scale.limits(1920, 1080), (480, 270));
        assert_eq!(scale.limits(3840, 2160), (960, 540));
        assert_eq!(scale.limits(1280, 720), (320, 180));
        assert!(!scale.update(700));
        assert!(scale.update(900));
        assert!(scale.update(1_900));
        assert_eq!(scale.limits(1920, 1080), (1920, 1080));
        assert_eq!(super::EncodeScale::new(0).limits(0, 1), (2, 2));
    }

    #[test]
    fn recovery_checks_pending_requests_without_discarding_a_fresh_capture() {
        let queue = std::sync::Arc::new(LatestFrame::default());
        let wake = super::RecoveryWake::default();
        wake.bind(&queue);
        let stopped = std::sync::atomic::AtomicBool::new(false);
        let (requests, mut receiver) = tokio::sync::watch::channel(0_u64);

        // A notification can race with the producer entering the wait.
        let guard = queue.slot.lock().unwrap();
        requests.send_replace(1);
        wake.notify();
        drop(guard);
        let wait = Duration::from_secs(1);
        let checked = std::cell::Cell::new(false);
        let pending = || {
            assert!(!checked.replace(true));
            receiver.has_changed().unwrap()
        };
        assert!(
            queue
                .take_until_recovery(wait, &stopped, pending)
                .unwrap()
                .is_none()
        );
        assert!(queue.replace(Frame::new(1, 1, vec![1, 0, 0, 255])));
        assert!(
            queue
                .take_until_recovery(wait, &stopped, pending)
                .unwrap()
                .is_some()
        );
        assert!(checked.get());
        assert_eq!(*receiver.borrow_and_update(), 1);
    }

    #[test]
    fn fresh_capture_wait_does_not_return_cached_frames() {
        let queue = LatestFrame::default();
        let stopped = std::sync::atomic::AtomicBool::new(false);
        assert!(
            queue
                .take_until_stopped(Duration::ZERO, &stopped)
                .unwrap()
                .is_none()
        );
        assert!(queue.replace(Frame::new(1, 1, vec![1, 0, 0, 255])));
        assert!(
            queue
                .take_until_stopped(Duration::ZERO, &stopped)
                .unwrap()
                .is_some()
        );
        assert!(
            queue
                .take_until_stopped(Duration::ZERO, &stopped)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            queue
                .stats
                .frames_captured
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert!(!queue.take(Duration::ZERO).unwrap().1);
        queue
            .finished
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(queue.take_until_stopped(Duration::ZERO, &stopped).is_err());
        stopped.store(true, std::sync::atomic::Ordering::Release);
        assert!(
            queue
                .take_until_stopped(Duration::ZERO, &stopped)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn software_quality_floor_still_honors_a_congestion_bitrate_cut() {
        let mut encoder = SoftwareEncoder::new(4_000, 60, LatencyMode::Balanced, false).unwrap();
        let mut image = RgbaImage::new(128, 64);
        let mut seed = 1_u32;
        let mut before_bytes = 0;
        let mut after_bytes = 0;
        for frame in 0..40 {
            for pixel in image.pixels_mut() {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *pixel = Rgba([
                    (seed >> 24) as u8,
                    (seed >> 16) as u8,
                    (seed >> 8) as u8,
                    255,
                ]);
            }
            if frame == 10 {
                encoder.set_bitrate(250).unwrap();
            }
            let view =
                super::RgbaFrame::from_raw(image.width(), image.height(), image.as_raw()).unwrap();
            let encoded = encoder.encode(&view).unwrap();
            if frame < 10 {
                before_bytes += encoded.bytes.len();
            } else if frame >= 20 {
                after_bytes += encoded.bytes.len();
            }
        }
        assert_eq!(encoder.bitrate_kbps, 250);
        assert!(before_bytes > 0);
        assert!(
            after_bytes < before_bytes / 2,
            "congested twenty-frame output {after_bytes}, clean ten-frame output {before_bytes}"
        );
    }

    #[test]
    fn software_bitrate_changes_at_runtime_without_forcing_an_idr() {
        let pixels = RgbaImage::from_pixel(64, 64, Rgba([32, 96, 160, 255]));
        let image = ImageBuffer::from_raw(64, 64, pixels.as_raw()).unwrap();
        let mut encoder = SoftwareEncoder::new(1_000, 30, LatencyMode::Quality, false).unwrap();
        encoder.set_bitrate(1_100).unwrap();
        let first = encoder.encode(&image).unwrap();
        assert!(annex_b_nal_types(&first.bytes).unwrap().contains(&5));
        for target in [900, 2_000, 1_200] {
            encoder.set_bitrate(target).unwrap();
            let mut bitrate = openh264_sys2::SBitrateInfo {
                iLayer: openh264_sys2::SPATIAL_LAYER_ALL,
                iBitrate: 0,
            };
            // SAFETY: GetOption writes the requested bitrate into this matching native structure.
            let result = unsafe {
                encoder.encoder.raw_api().get_option(
                    openh264_sys2::ENCODER_OPTION_BITRATE,
                    std::ptr::from_mut(&mut bitrate).cast(),
                )
            };
            assert_eq!(result, 0);
            assert_eq!(bitrate.iBitrate, target as i32 * 1_000);
            let next = encoder.encode(&image).unwrap();
            let types = annex_b_nal_types(&next.bytes).unwrap();
            assert!(
                types.contains(&1),
                "types={types:?} bytes={}",
                next.bytes.len()
            );
            assert!(!types.contains(&5));
        }
    }

    #[test]
    fn captured_rgba_view_borrows_pixels_and_validates_layout() {
        let frame = Frame::new(2, 2, vec![128; 16]);
        let view = super::rgba_view(&frame).unwrap();
        assert_eq!(view.as_raw().as_ptr(), frame.raw.as_ptr());
        assert_eq!(view.dimensions(), (2, 2));
        assert_eq!(view.get_pixel(1, 1).0, [128; 4]);
        assert!(super::rgba_view(&Frame::new(2, 2, vec![0; 15])).is_err());
        assert_eq!(
            super::rgba_view(&Frame::new(0, 0, vec![])).unwrap().len(),
            0
        );
    }

    #[test]
    fn captured_frame_comparison_checks_pixels_and_dimensions_not_timestamps() {
        let now = Instant::now();
        let previous = super::CapturedFrame {
            frame: Frame::new(2, 2, vec![0; 16]),
            native: None,
            content_dimensions: None,
            format: PixelFormat::Rgba,
            captured_at: now,
            backend_changed: None,
            emit_gen: 0,
            dirty_rects: None,
            #[cfg(target_os = "windows")]
            gpu: None,
            recycle: None,
        };
        let mut next = previous.clone();
        next.captured_at += Duration::from_secs(1);
        assert!(!next.differs_from(&previous));
        next.format = PixelFormat::Bgra;
        assert!(next.differs_from(&previous));
        next.format = PixelFormat::Rgba;
        next.frame.raw[15] = 1;
        assert!(next.differs_from(&previous));
        next.frame.raw.clear();
        assert!(next.differs_from(&previous));
        next.frame.raw = previous.frame.raw.clone();
        next.frame.width = 4;
        next.frame.height = 1;
        assert!(next.differs_from(&previous));
        next.frame.raw.clear();
        next.frame.width = 0;
        next.frame.height = 0;
        assert!(!next.differs_from(&next));
    }

    fn reference_rgba<const ROUND: u32>(frame: &mut super::I420Frame, rgba: &[u8]) {
        let pixels = frame.width * frame.height;
        let (y, uv) = frame.bytes.split_at_mut(pixels);
        let (u, v) = uv.split_at_mut(pixels / 4);
        for (pixel, y) in rgba.chunks_exact(4).zip(y) {
            *y = (((66 * u32::from(pixel[0])
                + 129 * u32::from(pixel[1])
                + 25 * u32::from(pixel[2])
                + ROUND)
                >> 8)
                + 16) as u8;
        }
        for ((rows, u), v) in rgba
            .chunks_exact(frame.width * 8)
            .zip(u.chunks_exact_mut(frame.width / 2))
            .zip(v.chunks_exact_mut(frame.width / 2))
        {
            let (top, bottom) = rows.split_at(frame.width * 4);
            for (((top, bottom), u), v) in top
                .chunks_exact(8)
                .zip(bottom.chunks_exact(8))
                .zip(u)
                .zip(v)
            {
                let average = |channel| {
                    (i16::from(top[channel])
                        + i16::from(top[channel + 4])
                        + i16::from(bottom[channel])
                        + i16::from(bottom[channel + 4])
                        + 2)
                        / 4
                };
                let (r, g, b) = (average(0), average(1), average(2));
                *u = (((-38 * r + 112 * b - 74 * g + ROUND as i16) >> 8) + 128) as u8;
                *v = (((112 * r - 18 * b - 94 * g + ROUND as i16) >> 8) + 128) as u8;
            }
        }
    }

    fn persistent_i420_test_pool() -> &'static super::I420BandPool {
        static POOL: super::OnceLock<super::I420BandPool> = super::OnceLock::new();
        let pool =
            POOL.get_or_init(|| super::I420BandPool::with_threads(super::I420_MAX_CONVERT_THREADS));
        // Force every worker to run even when the test host exposes one CPU.
        assert_eq!(pool.workers, super::I420_MAX_CONVERT_THREADS - 1);
        pool
    }

    #[test]
    fn i420_persistent_pool_handles_repeated_frames_and_concurrent_callers() {
        let pool = persistent_i420_test_pool();
        let start = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            for caller in 0..3 {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for frame in 0..6 {
                        let (width, height) =
                            [(1_280, 720), (1_922, 1_082), (18, 66)][(caller + frame) % 3];
                        let format = if (caller + frame) % 2 == 0 {
                            PixelFormat::Rgba
                        } else {
                            PixelFormat::Bgra
                        };
                        let input: Vec<u8> = (0..width * height * 4)
                            .map(|byte| (byte * 71 + byte / 997 + caller * 13 + frame * 29) as u8)
                            .collect();
                        let mut expected = super::I420Frame::new(width, height).unwrap();
                        expected
                            .read_pixels_rect(&input, format, 0, 0, width, height)
                            .unwrap();
                        let mut output = super::I420Frame::new(width, height).unwrap();
                        output.bytes.fill(0xa5);
                        pool.convert(&input, &mut output, format).unwrap();
                        assert_eq!(
                            output.bytes, expected.bytes,
                            "caller {caller}, frame {frame}"
                        );
                    }
                });
            }
        });
    }

    #[test]
    fn i420_persistent_pool_keeps_started_workers_or_falls_back_to_serial() {
        for available_workers in [0, 1] {
            let mut attempts = 0;
            let pool = super::I420BandPool::with_spawner(
                super::I420_MAX_CONVERT_THREADS,
                |shared, index| {
                    attempts += 1;
                    if index == available_workers {
                        Err(std::io::Error::other("injected thread creation failure"))
                    } else {
                        super::spawn_i420_worker(shared, index)
                    }
                },
            );
            assert_eq!(pool.workers, available_workers);
            let (width, height) = (1_280, 720);
            let mut input = i420_benchmark_scene(width, height);
            let mut output = super::I420Frame::new(width, height).unwrap();
            let mut expected = super::I420Frame::new(width, height).unwrap();
            for frame in 0..3 {
                scroll_i420_benchmark_scene(&mut input, width, height, 0, 5 * (frame + 1));
                for format in [PixelFormat::Rgba, PixelFormat::Bgra] {
                    pool.convert(&input, &mut output, format).unwrap();
                    expected
                        .read_pixels_rect(&input, format, 0, 0, width, height)
                        .unwrap();
                    assert_eq!(output.bytes, expected.bytes);
                }
            }
            assert_eq!(attempts, available_workers + 1);
        }
    }

    #[test]
    fn i420_persistent_pool_finishes_jobs_on_worker_and_caller_panics() {
        let pool = persistent_i420_test_pool();
        let (width, height) = (1_280, 720);
        let pixels = width * height;
        let input = i420_benchmark_scene(width, height);
        let mut output = super::I420Frame::new(width, height).unwrap();
        let mut expected = super::I420Frame::new(width, height).unwrap();
        expected
            .read_pixels_rect(&input, PixelFormat::Bgra, 0, 0, width, height)
            .unwrap();
        for worker_panics in [true, false] {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut frame = super::I420BandFrame {
                    shared: &pool.shared,
                    _caller: pool
                        .caller
                        .lock()
                        .unwrap_or_else(super::PoisonError::into_inner),
                    complete: false,
                };
                let (luma, chroma) = output.bytes.split_at_mut(pixels);
                let (u, v) = chroma.split_at_mut(pixels / 4);
                {
                    let mut state = pool.shared.state.lock().unwrap();
                    state.jobs[0] = Some(super::I420BandJob {
                        rgba: input.as_slice() as *const [u8],
                        luma: luma as *mut [u8],
                        u: u as *mut [u8],
                        v: v as *mut [u8],
                        width,
                        height,
                        format: PixelFormat::Bgra,
                        panic: worker_panics,
                    });
                    state.pending = 1;
                }
                pool.shared.ready.notify_all();
                if worker_panics {
                    assert_eq!(frame.wait().unwrap().to_string(), "I420 worker panicked");
                } else {
                    panic!("injected I420 caller panic");
                }
            }));
            assert_eq!(result.is_err(), !worker_panics);
            if !worker_panics {
                // Unwinding must wait for every borrowed output byte to be written.
                assert_eq!(output.bytes, expected.bytes);
            }
            output.bytes.fill(0xa5);
            pool.convert(&input, &mut output, PixelFormat::Bgra)
                .unwrap();
            assert_eq!(output.bytes, expected.bytes);
        }
    }

    #[test]
    fn i420_parallel_bands_and_tall_bottom_strip_are_bit_exact() {
        for (width, height) in [(1_280_usize, 720_usize), (1_920, 1_080), (2_560, 1_440)] {
            let mut state = 0x2545_f491_u32;
            let input: Vec<u8> = (0..width * height * 4)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    state as u8
                })
                .collect();
            for format in [PixelFormat::Rgba, PixelFormat::Bgra] {
                let mut single = super::I420Frame::new(width, height).unwrap();
                single
                    .read_pixels_rect(&input, format, 0, 0, width, height)
                    .unwrap();
                let mut parallel = super::I420Frame::new(width, height).unwrap();
                parallel.read_pixels(&input, format).unwrap();
                assert_eq!(parallel.bytes, single.bytes);
                persistent_i420_test_pool()
                    .convert(&input, &mut parallel, format)
                    .unwrap();
                assert_eq!(parallel.bytes, single.bytes, "{width}x{height} {format:?}");
            }
        }
        // Tall bottom-edge scrolling strip must match full-frame conversion bit-for-bit.
        let (width, height) = (1_920_usize, 1_080_usize);
        let mut state = 0x9e37_79b9_u32;
        let before: Vec<u8> = (0..width * height * 4)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        let mut after = before.clone();
        for y in 0..height {
            for x in 1760..1920 {
                let off = (y * width + x) * 4;
                after[off] = after[off].wrapping_add(73);
                after[off + 1] = after[off + 1].wrapping_add(29);
                after[off + 2] = after[off + 2].wrapping_add(11);
            }
        }
        let mut sparse = super::I420Frame::new(width, height).unwrap();
        sparse.read_pixels(&before, PixelFormat::Bgra).unwrap();
        sparse
            .read_pixels_rect(&after, PixelFormat::Bgra, 1760, 0, 1920, height)
            .unwrap();
        let mut full = super::I420Frame::new(width, height).unwrap();
        full.read_pixels(&after, PixelFormat::Bgra).unwrap();
        assert_eq!(sparse.bytes, full.bytes);
    }

    // A scrolling document with glyphs, alternating UI rows, colored badges,
    // and textured thumbnails. Coordinates belong to the document, not the viewport.
    fn i420_benchmark_pixel(x: usize, y: usize) -> [u8; 4] {
        const GLYPHS: [[u8; 7]; 8] = [
            [14, 17, 17, 31, 17, 17, 17], // A
            [30, 17, 17, 30, 17, 17, 30], // B
            [15, 16, 16, 16, 16, 16, 15], // C
            [31, 16, 16, 30, 16, 16, 31], // E
            [17, 17, 17, 31, 17, 17, 17], // H
            [16, 16, 16, 16, 16, 16, 31], // L
            [14, 17, 17, 17, 17, 17, 14], // O
            [31, 4, 4, 4, 4, 4, 4],       // T
        ];
        let row = y / 48;
        let (cell_x, cell_y) = (x % 320, y % 48);
        if cell_y == 47 {
            return [180, 184, 190, 255];
        }
        if cell_x < 48 {
            let texture = ((x * 17 + y * 31 + (x ^ y) * 7) % 96) as u8;
            return [40 + texture, 60 + texture, 100 + texture, 255];
        }
        if cell_x > 272 && (12..36).contains(&cell_y) {
            return [190, (row * 37 % 150) as u8, 36, 255];
        }
        let (text_x, text_y) = (cell_x.saturating_sub(60), cell_y.saturating_sub(12));
        if (60..260).contains(&cell_x) && (12..26).contains(&cell_y) {
            let glyph = &GLYPHS[(text_x / 12 + row * 3 + x / 320) % GLYPHS.len()];
            if text_x % 12 < 10 && glyph[text_y / 2] & (1 << (4 - text_x % 12 / 2)) != 0 {
                return [24, 28, 32, 255];
            }
        }
        let background = if row.is_multiple_of(2) { 248 } else { 224 };
        [background, background, background, 255]
    }

    fn i420_benchmark_scene(width: usize, height: usize) -> Vec<u8> {
        let mut input = vec![0; width * height * 4];
        for (y, row) in input.chunks_exact_mut(width * 4).enumerate() {
            for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
                pixel.copy_from_slice(&i420_benchmark_pixel(x, y));
            }
        }
        input
    }

    fn scroll_i420_benchmark_scene(
        input: &mut [u8],
        width: usize,
        height: usize,
        left: usize,
        scroll: usize,
    ) {
        // Shift the viewport by five pixels. Only the requested column changes.
        for y in 0..height - 5 {
            let start = ((y + 5) * width + left) * 4;
            let end = (y + 6) * width * 4;
            input.copy_within(start..end, (y * width + left) * 4);
        }
        for y in height - 5..height {
            for x in left..width {
                let offset = (y * width + x) * 4;
                input[offset..offset + 4].copy_from_slice(&i420_benchmark_pixel(x, y + scroll));
            }
        }
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features media media::tests::benchmark_i420_realistic -- --ignored --nocapture --test-threads=1"]
    fn benchmark_i420_realistic() {
        let pool = super::I420_BAND_POOL.get_or_init(super::I420BandPool::new);
        println!("I420 conversion threads: {}", pool.workers + 1);
        for (label, width, height) in [
            ("360p ", 640, 360),
            ("540p ", 960, 540),
            ("720p ", 1_280_usize, 720_usize),
            ("1200p", 1_600, 1_200),
            ("1080p", 1_920_usize, 1_080_usize),
            ("1440p", 2_560_usize, 1_440_usize),
            ("4K   ", 3_840_usize, 2_160_usize),
        ] {
            let mut input = i420_benchmark_scene(width, height);
            let mut single = super::I420Frame::new(width, height).unwrap();
            let mut parallel = super::I420Frame::new(width, height).unwrap();
            let iters = 80;
            let warmup = 8;
            let mut samples = [Vec::with_capacity(iters), Vec::with_capacity(iters)];
            for frame in 0..warmup + iters {
                scroll_i420_benchmark_scene(&mut input, width, height, 0, 5 * (frame + 1));
                // Alternate order to distribute cache and scheduling bias. Both
                // conversions see the exact same frame before the next scroll.
                for position in 0..2 {
                    let variant = (frame + position) % 2;
                    let started = Instant::now();
                    if variant == 0 {
                        single
                            .read_pixels_rect(&input, PixelFormat::Bgra, 0, 0, width, height)
                            .unwrap();
                        std::hint::black_box(&single.bytes);
                    } else {
                        // Measure the pool even below the current dispatch threshold.
                        pool.convert(&input, &mut parallel, PixelFormat::Bgra)
                            .unwrap();
                        std::hint::black_box(&parallel.bytes);
                    }
                    let elapsed = started.elapsed().as_secs_f64() * 1_000.0;
                    if frame >= warmup {
                        samples[variant].push(elapsed);
                    }
                }
                assert_eq!(parallel.bytes, single.bytes, "{label}, frame {frame}");
            }
            let [mut single_ms, mut par_ms] = samples;
            single_ms.sort_by(f64::total_cmp);
            par_ms.sort_by(f64::total_cmp);
            println!(
                "{label} scrolling BGRA->I420 | single-SIMD P50={:.3}ms P95={:.3}ms | persistent SIMD P50={:.3}ms P95={:.3}ms ({:.2}x)",
                single_ms[iters / 2],
                single_ms[(iters * 95) / 100],
                par_ms[iters / 2],
                par_ms[(iters * 95) / 100],
                single_ms[iters / 2] / par_ms[iters / 2],
            );
        }
        // Tall bottom-edge right-hand scrolling column (160x1080) on 1080p.
        // The old path widens this rectangle to the full frame. Start both
        // persistent outputs with the same image and verify every changed frame.
        let (width, height) = (1_920_usize, 1_080_usize);
        let mut input = i420_benchmark_scene(width, height);
        let mut strip = super::I420Frame::new(width, height).unwrap();
        let mut wide = super::I420Frame::new(width, height).unwrap();
        strip.read_pixels(&input, PixelFormat::Bgra).unwrap();
        wide.read_pixels(&input, PixelFormat::Bgra).unwrap();
        let iters = 80;
        let warmup = 8;
        let mut samples = [Vec::with_capacity(iters), Vec::with_capacity(iters)];
        for frame in 0..warmup + iters {
            scroll_i420_benchmark_scene(&mut input, width, height, 1760, 5 * (frame + 1));
            for position in 0..2 {
                let variant = (frame + position) % 2;
                let started = Instant::now();
                if variant == 0 {
                    wide.read_pixels_rect(&input, PixelFormat::Bgra, 0, 0, width, height)
                        .unwrap();
                    std::hint::black_box(&wide.bytes);
                } else {
                    strip
                        .read_pixels_rect(&input, PixelFormat::Bgra, 1760, 0, width, height)
                        .unwrap();
                    std::hint::black_box(&strip.bytes);
                }
                let elapsed = started.elapsed().as_secs_f64() * 1_000.0;
                if frame >= warmup {
                    samples[variant].push(elapsed);
                }
            }
            assert_eq!(strip.bytes, wide.bytes, "scrolling strip, frame {frame}");
        }
        let [mut wide_ms, mut strip_ms] = samples;
        strip_ms.sort_by(f64::total_cmp);
        wide_ms.sort_by(f64::total_cmp);
        println!(
            "1080p right-edge 160x1080 scrolling strip | old full-width P50={:.3}ms P95={:.3}ms | split-bottom P50={:.3}ms P95={:.3}ms ({:.2}x)",
            wide_ms[iters / 2],
            wide_ms[(iters * 95) / 100],
            strip_ms[iters / 2],
            strip_ms[(iters * 95) / 100],
            wide_ms[iters / 2] / strip_ms[iters / 2],
        );
    }

    fn percentile_sorted(samples: &[u64], percentile: f64) -> f64 {
        super::percentile_milliseconds(samples, percentile)
    }

    fn sort_timing_samples(samples: &mut [u64]) -> (f64, f64, f64) {
        samples.sort_unstable();
        (
            percentile_sorted(samples, 0.50),
            percentile_sorted(samples, 0.95),
            percentile_sorted(samples, 0.99),
        )
    }

    fn gaming_benchmark_pixel(x: usize, y: usize, _width: usize, height: usize) -> [u8; 4] {
        // Textured terrain, sky gradients, HUD chrome, particles, and high-frequency
        // detail. The xor/noise terms keep the scene closer to gameplay than a flat
        // test pattern while remaining deterministic across platforms.
        let horizon = height * 3 / 5;
        let noise = (x as u32)
            .wrapping_mul(747_796_405)
            .wrapping_add((y as u32).wrapping_mul(2_891_235_339))
            .rotate_left(13);
        if y < 16 || y + 24 >= height {
            let bezel = if (x / 12).is_multiple_of(2) { 18 } else { 28 };
            return [bezel, bezel + 2, bezel + 5, 255];
        }
        if y < horizon {
            let gradient = (y * 90 / horizon.max(1)) as u8;
            let cloud = ((x / 37 + y / 19) % 23) as u8;
            return [
                28 + gradient / 3 + noise as u8 % 5,
                62 + gradient / 2 + cloud / 3,
                112 + gradient + cloud,
                255,
            ];
        }
        let block_x = x / 32;
        let block_y = (y - horizon) / 32;
        let ore = (block_x.wrapping_mul(17) ^ block_y.wrapping_mul(31) ^ noise as usize)
            .is_multiple_of(29);
        let edge = x % 32 < 2 || (y - horizon) % 32 < 2;
        if ore {
            [184, 116 + (noise as u8 % 48), 32, 255]
        } else if edge {
            [31, 38 + (noise as u8 % 11), 25, 255]
        } else {
            [
                48 + (noise as u8 % 38),
                72 + ((noise >> 8) as u8 % 44),
                39 + ((noise >> 16) as u8 % 29),
                255,
            ]
        }
    }

    fn gaming_benchmark_scene(width: usize, height: usize) -> Vec<u8> {
        let mut input = vec![0; width * height * 4];
        for (y, row) in input.chunks_exact_mut(width * 4).enumerate() {
            for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
                pixel.copy_from_slice(&gaming_benchmark_pixel(x, y, width, height));
            }
        }
        input
    }

    fn pan_gaming_benchmark_scene(input: &mut [u8], width: usize, height: usize, frame: usize) {
        const PAN: usize = 4;
        for (y, row) in input.chunks_exact_mut(width * 4).enumerate() {
            row.copy_within(PAN * 4.., 0);
            for x in width - PAN..width {
                let world_x = x + frame * PAN;
                let offset = x * 4;
                row[offset..offset + 4]
                    .copy_from_slice(&gaming_benchmark_pixel(world_x, y, width, height));
            }
        }
        // Moving tracers and a small animated reticle add localized sub-pixel-like
        // detail on top of the full-camera pan.
        let tracer_y = height / 3 + (frame * 7) % (height / 4).max(1);
        for x in (frame * 19) % width..((frame * 19) % width + 96).min(width) {
            for y in tracer_y..(tracer_y + 3).min(height) {
                let offset = (y * width + x) * 4;
                input[offset..offset + 4].copy_from_slice(&[245, 180 + (x % 45) as u8, 42, 255]);
            }
        }
        let center_x = width as isize / 2 + (frame % 9) as isize - 4;
        let center_y = height as isize / 2 + (frame % 7) as isize - 3;
        for dy in -8isize..=8 {
            for dx in -8isize..=8 {
                if dx.abs().max(dy.abs()) != 8 {
                    continue;
                }
                let x = center_x + dx;
                let y = center_y + dy;
                if x >= 0 && y >= 0 && (x as usize) < width && (y as usize) < height {
                    let offset = (y as usize * width + x as usize) * 4;
                    input[offset..offset + 4].copy_from_slice(&[240, 245, 255, 255]);
                }
            }
        }
    }

    fn benchmark_captured_frame(
        width: usize,
        height: usize,
        raw: Vec<u8>,
        dirty: super::DirtyRect,
    ) -> super::CapturedFrame {
        super::CapturedFrame {
            frame: Frame::new(width as u32, height as u32, raw),
            native: None,
            content_dimensions: None,
            format: PixelFormat::Bgra,
            captured_at: Instant::now(),
            backend_changed: Some(true),
            emit_gen: 0,
            dirty_rects: Some(std::sync::Arc::new(vec![dirty])),
            #[cfg(target_os = "windows")]
            gpu: None,
            recycle: None,
        }
    }

    #[test]
    #[ignore = "measures CPU frame handoff only, without codec work"]
    fn benchmark_native_cpu_handoff() {
        use super::native_encoder_owner::{Admission, NativeOwner};
        use crate::bench_content::{BenchScene, SceneKind};
        use std::sync::Arc;

        struct Sink;
        impl FrameEncoder for Sink {
            fn force_keyframe(&mut self) {}
            fn set_bitrate(&mut self, _: u32) -> anyhow::Result<()> {
                Ok(())
            }
            fn encode(&mut self, frame: &super::RgbaFrame<'_>) -> anyhow::Result<EncodedFrame> {
                let pixels = std::hint::black_box(frame.as_raw());
                let n = pixels.len();
                Ok(EncodedFrame {
                    bytes: vec![pixels[0], pixels[n / 2], pixels[n - 2]],
                    width: frame.width(),
                    height: frame.height(),
                })
            }
        }

        let mut owner = NativeOwner::open_with(
            Admission::new(|| {}),
            "handoff",
            Duration::from_secs(5),
            || Ok(Box::new(Sink)),
        )
        .unwrap();
        for (kind, width, height) in [
            (SceneKind::Gaming, 1920, 1080),
            (SceneKind::TextScroll, 3840, 2160),
        ] {
            let mut scene = BenchScene::new(kind, width, height, 7);
            let dimensions = (width as u32, height as u32);
            let full = super::DirtyRect {
                left: 0,
                top: 0,
                right: dimensions.0,
                bottom: dimensions.1,
            };
            let frames: Vec<_> = (0..4)
                .map(|_| super::SharedCpuFrame {
                    pixels: super::CpuPixels::Capture(Arc::new(benchmark_captured_frame(
                        width,
                        height,
                        scene.next_frame().to_vec(),
                        full,
                    ))),
                    dimensions,
                })
                .collect();
            drop(scene);
            let mut copied = Vec::new();
            let mut shared = Vec::new();
            for i in 0..68 {
                let frame = &frames[i % frames.len()];
                let view = frame.view().unwrap();
                for share in [i % 2 == 0, i % 2 != 0] {
                    let start = Instant::now();
                    let output = if share {
                        owner.encode_shared_cpu(frame, PixelFormat::Rgba, None)
                    } else {
                        owner.encode(&view)
                    }
                    .unwrap();
                    let elapsed = start.elapsed().as_secs_f64() * 1e6;
                    std::hint::black_box(output);
                    if i >= 4 {
                        if share {
                            shared.push(elapsed);
                        } else {
                            copied.push(elapsed);
                        }
                    }
                }
            }
            for (mode, mut samples) in [("copied", copied), ("shared", shared)] {
                samples.sort_by(f64::total_cmp);
                println!(
                    "{kind:?} {width}x{height} {mode} p50={:.1}us p95={:.1}us",
                    samples[samples.len() / 2],
                    samples[samples.len() * 95 / 100]
                );
            }
        }
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features media media::tests::benchmark_capture_encode_hot_path -- --ignored --nocapture --test-threads=1"]
    fn benchmark_capture_encode_hot_path() {
        for (label, width, height, bitrate) in [
            ("1080p60", 1_920_usize, 1_080_usize, 12_000),
            ("1440p60", 2_560_usize, 1_440_usize, 20_000),
        ] {
            for workload in ["gaming-pan", "fast-scroll"] {
                let latest = std::sync::Arc::new(super::LatestFrame::default());
                let mut encoder = super::CaptureEncoder::from_injected(
                    width as u32,
                    height as u32,
                    latest,
                    bitrate,
                    60,
                    width as u32,
                    height as u32,
                    LatencyMode::Responsiveness,
                    EncoderPreference::Software,
                    VideoCodec::H264,
                    false,
                    false,
                    false,
                )
                .unwrap();
                let full_damage = super::DirtyRect {
                    left: 0,
                    top: 0,
                    right: width as u32,
                    bottom: height as u32,
                };
                let raw = if workload == "gaming-pan" {
                    gaming_benchmark_scene(width, height)
                } else {
                    i420_benchmark_scene(width, height)
                };
                let mut captured =
                    std::sync::Arc::new(benchmark_captured_frame(width, height, raw, full_damage));
                const WARMUP: usize = 8;
                const FRAMES: usize = 60;
                let mut capture_to_encode = Vec::with_capacity(FRAMES);
                let mut encode = Vec::with_capacity(FRAMES);
                let mut queue = Vec::with_capacity(FRAMES);
                let mut output_bytes = 0usize;
                let mut allocation_before = (0, 0);
                for frame in 0..WARMUP + FRAMES {
                    let current = std::sync::Arc::get_mut(&mut captured).unwrap();
                    if workload == "gaming-pan" {
                        pan_gaming_benchmark_scene(
                            &mut current.frame.raw,
                            width,
                            height,
                            frame + 1,
                        );
                    } else {
                        scroll_i420_benchmark_scene(
                            &mut current.frame.raw,
                            width,
                            height,
                            0,
                            5 * (frame + 1),
                        );
                    }
                    current.captured_at = Instant::now();
                    if frame == WARMUP {
                        allocation_before = crate::test_alloc::allocation_snapshot();
                    }
                    let (encoded, timing) = encoder
                        .encode_captured_frame(&captured, width as u32, height as u32)
                        .unwrap();
                    output_bytes += encoded.bytes.len();
                    std::hint::black_box(encoded.bytes.as_ptr());
                    if frame >= WARMUP {
                        capture_to_encode.push(timing.capture_to_encode.as_micros() as u64);
                        encode.push(timing.encode.as_micros() as u64);
                        queue.push(timing.queue.as_micros() as u64);
                    }
                }
                let (after_events, after_bytes) = crate::test_alloc::allocation_snapshot();
                let allocations = after_events - allocation_before.0;
                let allocated_bytes = after_bytes - allocation_before.1;
                let (c2e50, c2e95, c2e99) = sort_timing_samples(&mut capture_to_encode);
                let (e50, e95, e99) = sort_timing_samples(&mut encode);
                let (q50, q95, q99) = sort_timing_samples(&mut queue);
                println!(
                    "{label} {workload} capture->encode P50={c2e50:.3}ms P95={c2e95:.3}ms P99={c2e99:.3}ms | encode P50={e50:.3} P95={e95:.3} P99={e99:.3}ms | queue P50={q50:.3} P95={q95:.3} P99={q99:.3}ms | allocations={:.2}/frame ({:.1}KiB/frame) | output={output_bytes}B",
                    allocations as f64 / FRAMES as f64,
                    allocated_bytes as f64 / FRAMES as f64 / 1024.0,
                );
            }
        }
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features media media::tests::benchmark_latest_frame_locks -- --ignored --nocapture --test-threads=1"]
    fn benchmark_latest_frame_locks() {
        for (label, width, height) in [
            ("1080p", 1_920_usize, 1_080_usize),
            ("1440p", 2_560_usize, 1_440_usize),
        ] {
            const FRAMES: u64 = 180;
            let latest = std::sync::Arc::new(super::LatestFrame::default());
            let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let consumer_latest = latest.clone();
            let consumer_stopped = stopped.clone();
            let consumer = std::thread::spawn(move || {
                while !consumer_stopped.load(std::sync::atomic::Ordering::Acquire) {
                    drop(
                        consumer_latest
                            .take_until_stopped(Duration::from_millis(20), &consumer_stopped),
                    );
                }
            });
            let producer_latest = latest.clone();
            let producer = std::thread::spawn(move || {
                let mut wall = Vec::with_capacity(FRAMES as usize);
                for frame in 0..FRAMES {
                    let mut recycled = producer_latest.take_recycled();
                    let mut raw = recycled
                        .pop()
                        .map(|(_, raw)| raw)
                        .unwrap_or_else(|| vec![0; width * height * 4]);
                    // Cheap deterministic whole-frame movement; enough to keep the
                    // emission realistic without making scene generation the measured operation.
                    for y in (0..height).step_by(7) {
                        for x in (0..width).step_by(11) {
                            let offset = (y * width + x) * 4;
                            raw[offset] = raw[offset].wrapping_add(3);
                            raw[offset + 1] = raw[offset + 1].wrapping_add(5);
                            raw[offset + 2] = raw[offset + 2].wrapping_add(7);
                        }
                    }
                    let dirty = vec![super::DirtyRect {
                        left: 0,
                        top: 0,
                        right: width as u32,
                        bottom: height as u32,
                    }];
                    let started = Instant::now();
                    assert!(producer_latest.replace_hint(
                        Frame::new(width as u32, height as u32, raw),
                        PixelFormat::Bgra,
                        Some(true),
                        frame + 1,
                        Some(dirty),
                    ));
                    wall.push(started.elapsed().as_micros() as u64);
                }
                wall
            });
            let mut wall = producer.join().unwrap();
            stopped.store(true, std::sync::atomic::Ordering::Release);
            consumer.join().unwrap();
            wall.sort_unstable();
            let samples = latest
                .replace_lock_samples
                .load(std::sync::atomic::Ordering::Relaxed);
            let total_ns = latest
                .replace_lock_ns
                .load(std::sync::atomic::Ordering::Relaxed);
            let max_ns = latest
                .replace_lock_max_ns
                .load(std::sync::atomic::Ordering::Relaxed);
            println!(
                "{label} LatestFrame contended replace wall P50={:.3}ms P95={:.3}ms P99={:.3}ms | critical-section mean={:.3}ms max={:.3}ms across {} samples",
                percentile_sorted(&wall, 0.50),
                percentile_sorted(&wall, 0.95),
                percentile_sorted(&wall, 0.99),
                total_ns as f64 / samples.max(1) as f64 / 1_000_000.0,
                max_ns as f64 / 1_000_000.0,
                samples,
            );
        }
    }

    #[test]
    #[ignore = "isolated 720p conversion timing; run release, single test thread"]
    fn benchmark_rgba_conversion_720p() {
        use std::hint::black_box;
        let rgba: Vec<_> = (0..1280 * 720 * 4)
            .map(|i| (i * 71 + i / 997) as u8)
            .collect();
        let mut frame = super::I420Frame::new(1280, 720).unwrap();
        let mut samples = [Vec::new(), Vec::new(), Vec::new()];
        for batch in 0..9 {
            for position in 0..3 {
                let variant = (batch + position) % 3;
                let started = Instant::now();
                for _ in 0..50 {
                    let frame = black_box(&mut frame);
                    let rgba = black_box(&rgba);
                    match variant {
                        0 => reference_rgba::<0>(frame, rgba),
                        1 => reference_rgba::<128>(frame, rgba),
                        _ => frame.read_rgba(rgba).unwrap(),
                    }
                    black_box(&frame.bytes);
                }
                samples[variant].push(started.elapsed().as_nanos() / 50);
            }
        }
        for (name, mut samples) in [
            "truncating-reference",
            "rounded-reference",
            "production-rounded",
        ]
        .into_iter()
        .zip(samples)
        {
            samples.sort_unstable();
            println!(
                "{name}: ns/frame median={} min={} max={}",
                samples[4], samples[0], samples[8]
            );
        }
    }

    #[test]
    fn direct_rgba_conversion_rejects_empty_and_short_buffers_without_mutation() {
        let mut frame = super::I420Frame::new(2, 2).unwrap();
        frame.read_rgba(&[255; 16]).unwrap();
        let before = frame.bytes.clone();
        assert!(frame.read_rgba(&[]).is_err());
        assert!(frame.read_rgba(&[0; 15]).is_err());
        assert_eq!(frame.bytes, before);
    }

    #[test]
    fn direct_rgba_conversion_checks_truncated_and_rounded_kernels() {
        let mut seed = 0x12345678_u32;
        for (width, height) in [(2, 2), (4, 6), (32, 18), (64, 64)] {
            let mut converted = super::I420Frame::new(width, height).unwrap();
            let allocation = converted.bytes.as_ptr();
            for solid in [Some(0), Some(255), None] {
                let rgba: Vec<_> = (0..width * height * 4)
                    .map(|_| {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        solid.unwrap_or((seed >> 24) as u8)
                    })
                    .collect();
                let packed: Vec<_> = rgba
                    .chunks_exact(4)
                    .flat_map(|pixel| pixel[..3].iter().copied())
                    .collect();
                let reference =
                    YUVBuffer::from_rgb8_source(RgbSliceU8::new(&packed, (width, height)));
                let mut expected = super::I420Frame::new(width, height).unwrap();
                reference_rgba::<0>(&mut expected, &rgba);
                assert_eq!(expected.y(), reference.y());
                assert_eq!(expected.u(), reference.u());
                assert_eq!(expected.v(), reference.v());
                reference_rgba::<128>(&mut expected, &rgba);
                converted.read_rgba(&rgba).unwrap();
                assert_eq!(converted.bytes.as_ptr(), allocation);
                assert_eq!(converted.strides(), reference.strides());
                // SIMD conversion may round within 1 LSB of the scalar kernel.
                let max_delta = converted
                    .bytes
                    .iter()
                    .zip(expected.bytes.iter())
                    .map(|(a, b)| a.abs_diff(*b))
                    .max()
                    .unwrap_or(0);
                assert!(max_delta <= 1, "max channel delta {max_delta}");
            }
        }
    }

    #[test]
    fn direct_bgra_conversion_matches_swizzled_rgba_input() {
        let mut seed = 0x8765_4321_u32;
        let bgra: Vec<_> = (0..32 * 18 * 4)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect();
        let mut rgba = bgra.clone();
        for pixel in rgba.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        let mut from_bgra = super::I420Frame::new(32, 18).unwrap();
        let mut expected = super::I420Frame::new(32, 18).unwrap();
        from_bgra.read_pixels(&bgra, PixelFormat::Bgra).unwrap();
        expected.read_rgba(&rgba).unwrap();
        let max_delta = from_bgra
            .bytes
            .iter()
            .zip(expected.bytes.iter())
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(max_delta <= 1, "max channel delta {max_delta}");
    }

    #[test]
    fn direct_rgba_conversion_rejects_invalid_layouts() {
        for (width, height) in [(0, 0), (1, 2), (2, 3), (usize::MAX - 1, 2)] {
            assert!(super::I420Frame::new(width, height).is_err());
        }
        let mut converted = super::I420Frame::new(2, 2).unwrap();
        for length in [0, 15, 17] {
            assert!(converted.read_rgba(&vec![0; length]).is_err());
        }
        converted.read_rgba(&[0; 16]).unwrap();
        let original = converted.bytes.clone();
        converted
            .read_rgba(&[0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255])
            .unwrap();
        assert_eq!(converted.bytes, original);
    }

    #[test]
    fn display_switch_reports_actual_capture_after_success_and_rejection() {
        let mut encoder = super::CaptureEncoder {
            recorder: None,
            forwarder: None,
            latest_frame: std::sync::Arc::default(),
            display_id: "current".into(),
            encoder: EncoderBackend::new(
                EncoderPreference::Software,
                1_000,
                30,
                LatencyMode::Quality,
                (64, 64),
            )
            .unwrap(),
            psnr: None,
            resizer: super::resize::RgbaResizer::default(),
            constant_mb_scratch: Vec::new(),
            #[cfg(target_os = "windows")]
            gpu_recovery: Default::default(),
        };
        // This valid-length ID cannot match any platform's numeric monitor IDs.
        let rejected = encoder.select_display("unavailable-display");
        assert!(!rejected.accepted);
        assert_eq!(rejected.requested_id, "unavailable-display");
        assert_eq!(rejected.selected_id, "current");
        assert_eq!(encoder.current_display_id(), "current");
        let accepted = encoder.select_display("current");
        assert!(accepted.accepted);
        assert_eq!(accepted.selected_id, "current");
    }

    #[test]
    fn idle_reencodes_accept_old_capture_timestamps_but_reject_invalid_pixels() {
        let mut encoder = super::CaptureEncoder {
            recorder: None,
            forwarder: None,
            latest_frame: std::sync::Arc::default(),
            display_id: String::new(),
            encoder: EncoderBackend::new(
                EncoderPreference::Software,
                1_000,
                30,
                LatencyMode::Quality,
                (64, 64),
            )
            .unwrap(),
            psnr: None,
            resizer: super::resize::RgbaResizer::default(),
            constant_mb_scratch: Vec::new(),
            #[cfg(target_os = "windows")]
            gpu_recovery: Default::default(),
        };
        let mut captured = std::sync::Arc::new(super::CapturedFrame {
            frame: Frame::new(64, 64, vec![128; 64 * 64 * 4]),
            native: None,
            content_dimensions: None,
            format: PixelFormat::Rgba,
            captured_at: Instant::now() - Duration::from_secs(10),
            backend_changed: None,
            emit_gen: 0,
            dirty_rects: None,
            #[cfg(target_os = "windows")]
            gpu: None,
            recycle: None,
        });
        let (frame, _) = encoder.encode_captured_frame(&captured, 64, 64).unwrap();
        assert!(!frame.bytes.is_empty());
        encoder.encoder.force_keyframe();
        let (forced, _) = encoder.encode_captured_frame(&captured, 64, 64).unwrap();
        assert!(!forced.bytes.is_empty());
        let (resized, _) = encoder.encode_captured_frame(&captured, 32, 32).unwrap();
        assert_eq!((resized.width, resized.height), (32, 32));
        assert!(!resized.bytes.is_empty());
        assert_eq!(
            encoder
                .latest_frame
                .stats
                .frames_captured
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        std::sync::Arc::get_mut(&mut captured)
            .unwrap()
            .frame
            .raw
            .clear();
        assert!(encoder.encode_captured_frame(&captured, 64, 64).is_err());
    }

    #[cfg(target_os = "macos")]
    fn encode_until_zero_copy(
        encoder: &mut super::CaptureEncoder,
        stats: &std::sync::Arc<super::PipelineStats>,
        max_width: u32,
        max_height: u32,
    ) -> super::EncodedFrame {
        let before = stats
            .native_zero_copy_encodes
            .load(std::sync::atomic::Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let (frame, _, fresh) = encoder
                .next_access_unit_with_timings(max_width, max_height)
                .unwrap();
            let zero_copies = stats
                .native_zero_copy_encodes
                .load(std::sync::atomic::Ordering::Relaxed);
            if fresh && zero_copies > before {
                return frame;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("ScreenCaptureKit did not resume zero-copy encode after resizing");
    }

    /// Exercises both downscale and upscale reconfiguration of the real capture stream.
    /// Ignored by default because it requires screen-capture permission and visible motion.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "integration benchmark/validation for the real display capture"]
    fn macos_capture_dynamic_resize_resumes_zero_copy() {
        let stats = std::sync::Arc::new(super::PipelineStats::default());
        let mut encoder = super::CaptureEncoder::primary(
            100_000,
            60,
            800,
            600,
            LatencyMode::Responsiveness,
            EncoderPreference::Hardware,
            VideoCodec::H264,
            true,
            false,
            false,
            stats.clone(),
        )
        .unwrap();
        let small = encode_until_zero_copy(&mut encoder, &stats, 800, 600);
        assert!(small.width <= 800 && small.height <= 600);
        let large = encode_until_zero_copy(&mut encoder, &stats, 7680, 4320);
        assert!(large.width > small.width || large.height > small.height);
        let resized_small = encode_until_zero_copy(&mut encoder, &stats, 800, 600);
        assert_eq!(
            (resized_small.width, resized_small.height),
            (small.width, small.height)
        );
    }

    #[test]
    fn grouped_damage_preserves_changes_across_skipped_captures() {
        let mut original = Vec::new();
        let mut grouped = Vec::new();
        for offset in [0, 7, 18] {
            for x in [0, 1770] {
                for y in [0, 980] {
                    for digit in 0..6 {
                        let left = x + digit * 20 + offset;
                        let rect = super::DirtyRect {
                            left,
                            top: y,
                            right: left + 18,
                            bottom: y + 32,
                        };
                        original.push(rect);
                        grouped.push(rect);
                    }
                }
            }
            super::compact_dirty_rects(&mut grouped);
            assert!(grouped.len() <= 16);
        }
        let map = |rects: &[super::DirtyRect]| {
            super::constant_mb_map(Some(rects), 1920, 1080, 1920, 1080).unwrap()
        };
        let actual = map(&grouped);
        for (&before, &after) in map(&original).iter().zip(&actual) {
            assert!(before != 0 || after == 0);
        }
        assert_eq!(actual[34 * 120 + 60], 1, "center must remain unchanged");
    }

    #[test]
    fn constant_macroblock_maps_mark_only_expanded_dirty_regions() {
        let rect = super::DirtyRect {
            left: 20,
            top: 20,
            right: 28,
            bottom: 28,
        };
        let map = super::constant_mb_map(Some(&[rect]), 64, 64, 64, 64).unwrap();
        assert_eq!(map.len(), 16);
        assert_eq!(map[1 + 4], 0);
        assert_eq!(map.iter().filter(|value| **value == 0).count(), 1);

        let scaled = super::constant_mb_map(
            Some(&[super::DirtyRect {
                left: 32,
                top: 32,
                right: 48,
                bottom: 48,
            }]),
            64,
            64,
            32,
            32,
        )
        .unwrap();
        assert_eq!(scaled.len(), 4);
        assert_eq!(scaled, [0, 0, 0, 0]);

        let empty = super::constant_mb_map(Some(&[]), 64, 64, 64, 64).unwrap();
        assert!(empty.iter().all(|value| *value == 1));
        assert!(super::constant_mb_map(None, 64, 64, 64, 64).is_none());
    }

    #[test]
    fn replaced_captures_accumulate_dirty_hints() {
        let latest = super::LatestFrame::default();
        let first = super::DirtyRect {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        };
        let second = super::DirtyRect {
            left: 1,
            top: 1,
            right: 2,
            bottom: 2,
        };
        assert!(latest.replace_hint(
            Frame::new(2, 2, vec![0; 16]),
            PixelFormat::Rgba,
            Some(true),
            0,
            Some(vec![first]),
        ));
        assert!(latest.replace_hint(
            Frame::new(2, 2, vec![1; 16]),
            PixelFormat::Rgba,
            Some(true),
            0,
            Some(vec![second]),
        ));
        let (frame, fresh) = latest.take(Duration::from_millis(1)).unwrap();
        assert!(fresh);
        let dirty = frame.dirty_rects.as_deref().unwrap().as_slice();
        assert_eq!(dirty.len(), 2);
        assert!(dirty.contains(&first));
        assert!(dirty.contains(&second));
    }

    #[test]
    fn partial_i420_conversion_is_bit_identical_when_damage_is_covered() {
        let mut before = Vec::with_capacity(64 * 64 * 4);
        for index in 0..64 * 64 {
            before.extend_from_slice(&[
                (index % 251) as u8,
                (index % 241) as u8,
                (index % 229) as u8,
                255,
            ]);
        }
        let mut after = before.clone();
        for y in 20..32 {
            for x in 20..28 {
                let offset = (y * 64 + x) * 4;
                after[offset..offset + 4].copy_from_slice(&[250, 5, 120, 255]);
            }
        }
        // Include damage in a bottom-edge macroblock which does not start at
        // the left edge. That shape needs leftward widening because the `yuv`
        // row iterator requires stride padding after the frame's final row.
        for y in 48..64 {
            for x in 48..64 {
                let offset = (y * 64 + x) * 4;
                after[offset..offset + 4].copy_from_slice(&[20, 240, 90, 255]);
            }
        }
        let mut full_before = super::I420Frame::new(64, 64).unwrap();
        full_before.read_pixels(&before, PixelFormat::Rgba).unwrap();
        let mut full_after = super::I420Frame::new(64, 64).unwrap();
        full_after.read_pixels(&after, PixelFormat::Rgba).unwrap();
        let mut partial = super::I420Frame::new(64, 64).unwrap();
        partial.bytes = full_before.bytes.clone();
        let mut map = vec![1_u8; 16];
        map[1 + 4] = 0;
        map[3 + 3 * 4] = 0;
        partial
            .read_pixels_constant_mb(&after, PixelFormat::Rgba, &map)
            .unwrap();
        assert_eq!(partial.bytes, full_after.bytes);

        let mut idle = super::I420Frame::new(64, 64).unwrap();
        idle.bytes = full_before.bytes.clone();
        idle.read_pixels_constant_mb(&after, PixelFormat::Rgba, &[1_u8; 16])
            .unwrap();
        assert_eq!(idle.bytes, full_before.bytes);
    }

    #[test]
    fn transient_delivery_failure_does_not_restart_native_media() {
        let started = Instant::now();
        let mut failed_since = None;

        assert!(!delivery_failure_grace_elapsed(
            true,
            &mut failed_since,
            started,
        ));
        assert!(!delivery_failure_grace_elapsed(
            true,
            &mut failed_since,
            started + VIDEO_DELIVERY_FAILURE_GRACE - Duration::from_millis(1),
        ));
        assert!(!delivery_failure_grace_elapsed(
            false,
            &mut failed_since,
            started + VIDEO_DELIVERY_FAILURE_GRACE,
        ));
        assert!(failed_since.is_none());
        assert!(!delivery_failure_grace_elapsed(
            true,
            &mut failed_since,
            started + VIDEO_DELIVERY_FAILURE_GRACE,
        ));
    }

    #[test]
    fn permanent_delivery_failure_is_terminal_after_grace() {
        let started = Instant::now();
        let mut failed_since = None;

        assert!(!delivery_failure_grace_elapsed(
            true,
            &mut failed_since,
            started,
        ));
        assert!(delivery_failure_grace_elapsed(
            true,
            &mut failed_since,
            started + VIDEO_DELIVERY_FAILURE_GRACE,
        ));
    }

    #[tokio::test]
    async fn stalled_delivery_is_bounded() {
        let error = await_video_delivery(
            std::future::pending::<anyhow::Result<()>>(),
            Duration::from_millis(1),
        )
        .await
        .expect_err("a stalled sample write must time out");

        assert!(error.to_string().contains("delivery timed out"));
    }

    #[tokio::test]
    async fn writer_wakes_blocked_encoder_without_overwriting_references() {
        let slot = std::sync::Arc::new(EncodedFrameSlot::new());
        let producer = slot.clone();
        let task = tokio::task::spawn_blocking(move || {
            for id in 0..64 {
                let frame = EncodedFrame {
                    width: 2,
                    height: 2,
                    bytes: vec![1],
                };
                assert!(producer.replace_with_keyframe(frame, Some(id), id == 0));
                assert!(producer.wait_for_writer(std::time::Duration::from_secs(2)));
                assert!(!producer.is_occupied());
            }
        });
        for id in 0..64 {
            let (queued, drops) =
                tokio::time::timeout(std::time::Duration::from_secs(3), slot.take_with_id())
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(queued.frame_id, Some(id));
            assert_eq!(drops, 0);
        }
        task.await.unwrap();
    }

    #[tokio::test]
    async fn encoded_frame_slot_replaces_stale_frames() {
        let slot = EncodedFrameSlot::new();
        assert!(!slot.is_occupied());
        assert!(slot.replace_with_id(
            EncodedFrame {
                bytes: vec![1],
                width: 2,
                height: 2,
            },
            Some(41),
        ));
        assert!(slot.is_occupied());
        assert!(slot.replace_with_id(
            EncodedFrame {
                bytes: vec![2],
                width: 2,
                height: 2,
            },
            Some(42),
        ));

        let (queued, dropped) = slot.take_with_id().await.expect("newest frame");
        assert_eq!(queued.frame.bytes, vec![2]);
        assert_eq!(queued.frame_id, Some(42));
        assert_eq!(dropped, 1);
        assert!(!slot.is_occupied());
        slot.close();
        assert!(slot.take().await.is_none());
    }

    #[tokio::test]
    async fn encoded_frame_slot_recycles_buffers_within_bounds() {
        let slot = EncodedFrameSlot::with_codec(VideoCodec::Av1);
        let mut first = Vec::with_capacity(64 * 1024);
        first.extend_from_slice(&[0x12, 0x00, 0x32, 0x00]);
        let first_ptr = first.as_ptr();

        // Overwriting a queued frame recycles its buffer automatically.
        assert!(slot.replace(EncodedFrame {
            bytes: first,
            width: 1920,
            height: 1080,
        }));
        assert!(slot.replace(EncodedFrame {
            bytes: vec![0x32, 0x01, 0x00],
            width: 1920,
            height: 1080,
        }));
        let recycled = slot
            .take_recycled_buffer()
            .expect("overwritten frame buffer should be recycled");
        assert!(recycled.is_empty());
        assert_eq!(recycled.as_ptr(), first_ptr);
        assert!(recycled.capacity() >= 64 * 1024);

        // Writer-side recycling returns the same allocation and enforces the pool & capacity caps.
        let (frame, _) = slot.take().await.expect("queued frame");
        let second_ptr = frame.bytes.as_ptr();
        slot.recycle_buffer(frame.bytes);
        slot.recycle_buffer(recycled);
        slot.recycle_buffer(Vec::with_capacity(128 * 1024));
        slot.recycle_buffer(Vec::with_capacity(
            super::MAX_RECYCLED_ENCODED_CAPACITY + 4096,
        ));

        let mut popped = Vec::new();
        while let Some(buf) = slot.take_recycled_buffer() {
            popped.push(buf);
        }
        assert_eq!(popped.len(), super::MAX_RECYCLED_ENCODED_BUFFERS);
        assert!(popped.iter().any(|b| b.as_ptr() == second_ptr));
    }

    #[test]
    #[ignore = "manual release benchmark for EncodedFrameSlot output-buffer recycling"]
    fn benchmark_encoded_frame_buffer_recycling() {
        let workloads = [
            ("1080p60_av1_delta_36KB", 36 * 1024usize),
            ("1080p60_av1_keyframe_180KB", 180 * 1024usize),
            ("4k60_av1_delta_96KB", 96 * 1024usize),
            ("4k60_av1_keyframe_450KB", 450 * 1024usize),
            ("4k60_av1_heavy_keyframe_900KB", 900 * 1024usize),
        ];
        let iters = 1500usize;
        for (name, len) in workloads {
            let source: Vec<u8> = (0..len)
                .map(|i| ((i.wrapping_mul(131) ^ (i >> 3)) & 0xFF) as u8)
                .collect();

            // Fresh allocation every frame (`slice.to_vec()` + writer drop).
            let mut fresh_ns = Vec::with_capacity(iters);
            let mut checksum_fresh = 0u64;
            for _ in 0..iters {
                let start = Instant::now();
                let owned = std::hint::black_box(source.as_slice()).to_vec();
                checksum_fresh =
                    checksum_fresh.wrapping_add(owned[0] as u64 + owned[len - 1] as u64);
                drop(std::hint::black_box(owned));
                fresh_ns.push(start.elapsed().as_nanos() as u64);
            }

            // Recycled `EncodedFrameSlot` buffer (warm `Vec<u8>` returned from writer).
            let slot = EncodedFrameSlot::with_codec(VideoCodec::Av1);
            let mut warm = Vec::with_capacity(len);
            warm.extend_from_slice(&source);
            slot.recycle_buffer(warm);
            let mut recycled_ns = Vec::with_capacity(iters);
            let mut checksum_recycled = 0u64;
            for _ in 0..iters {
                let start = Instant::now();
                let mut owned = slot.take_recycled_buffer().unwrap_or_default();
                owned.clear();
                owned.extend_from_slice(std::hint::black_box(source.as_slice()));
                checksum_recycled =
                    checksum_recycled.wrapping_add(owned[0] as u64 + owned[len - 1] as u64);
                slot.recycle_buffer(std::hint::black_box(owned));
                recycled_ns.push(start.elapsed().as_nanos() as u64);
            }
            assert_eq!(checksum_fresh, checksum_recycled);

            fresh_ns.sort_unstable();
            recycled_ns.sort_unstable();
            let f_p50 = fresh_ns[iters / 2] as f64 / 1000.0;
            let f_p95 = fresh_ns[(iters * 95) / 100] as f64 / 1000.0;
            let r_p50 = recycled_ns[iters / 2] as f64 / 1000.0;
            let r_p95 = recycled_ns[(iters * 95) / 100] as f64 / 1000.0;
            eprintln!(
                "ENCODED_RECYCLE {name}: fresh p50={f_p50:.2}us p95={f_p95:.2}us | recycled p50={r_p50:.2}us p95={r_p95:.2}us | speedup={:.2}x (p95 {:.2}x)",
                f_p50 / r_p50.max(0.001),
                f_p95 / r_p95.max(0.001),
            );
        }
    }

    #[tokio::test]
    async fn encoded_frame_slot_never_replaces_a_recovery_keyframe_with_delta() {
        let slot = EncodedFrameSlot::new();
        assert!(slot.replace(EncodedFrame {
            bytes: vec![0, 0, 0, 1, 0x65],
            width: 2,
            height: 2,
        }));
        assert!(slot.replace(EncodedFrame {
            bytes: vec![0, 0, 0, 1, 0x41],
            width: 2,
            height: 2,
        }));

        assert_eq!(
            slot.take().await.expect("recovery frame").0.bytes,
            vec![0, 0, 0, 1, 0x65]
        );
    }

    #[tokio::test]
    async fn encoded_frame_waits_for_udp_connection_without_dropping() {
        let slot = std::sync::Arc::new(EncodedFrameSlot::new());
        let (state, receiver) =
            tokio::sync::watch::channel(crate::udp_transport::ConnectionState::Connecting);
        let consumer = {
            let slot = slot.clone();
            tokio::spawn(async move {
                let mut receiver = receiver;
                super::take_encoded_when_connected(&slot, &mut receiver).await
            })
        };
        assert!(slot.replace_with_id(
            EncodedFrame {
                bytes: vec![0, 0, 0, 1, 0x65],
                width: 2,
                height: 2,
            },
            Some(7),
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!consumer.is_finished());

        state
            .send(crate::udp_transport::ConnectionState::Connected)
            .unwrap();
        let (queued, dropped) = tokio::time::timeout(Duration::from_secs(1), consumer)
            .await
            .expect("connected consumer should finish")
            .unwrap()
            .expect("queued startup frame");
        assert_eq!(queued.frame.bytes, vec![0, 0, 0, 1, 0x65]);
        assert_eq!(queued.frame_id, Some(7));
        assert_eq!(dropped, 0);
    }

    #[tokio::test]
    async fn encoded_frame_gate_wakes_on_connection_close() {
        let slot = EncodedFrameSlot::new();
        let (state, receiver) =
            tokio::sync::watch::channel(crate::udp_transport::ConnectionState::Connecting);
        let consumer = tokio::spawn(async move {
            let mut receiver = receiver;
            super::take_encoded_when_connected(&slot, &mut receiver).await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        state
            .send(crate::udp_transport::ConnectionState::Closed)
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), consumer)
                .await
                .expect("closed consumer should finish")
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn encoded_frame_gate_wakes_on_producer_failure_while_connecting() {
        use std::{future::Future, task::Poll};

        for retain_frame in [false, true] {
            for close_before_wait in [false, true] {
                let slot = std::sync::Arc::new(EncodedFrameSlot::new());
                let producer = super::EncodedFrameProducer(slot.clone());
                let (state, mut receiver) =
                    tokio::sync::watch::channel(crate::udp_transport::ConnectionState::Connecting);
                if retain_frame {
                    assert!(slot.replace_with_id(
                        EncodedFrame {
                            bytes: vec![0, 0, 0, 1, 0x65],
                            width: 2,
                            height: 2,
                        },
                        Some(7),
                    ));
                }
                let mut producer = Some(producer);
                if close_before_wait {
                    drop(producer.take());
                }
                let mut waiting =
                    Box::pin(super::take_encoded_when_connected(&slot, &mut receiver));
                if !close_before_wait {
                    // Poll once so producer failure happens after the gate starts waiting.
                    assert!(
                        std::future::poll_fn(|cx| {
                            Poll::Ready(waiting.as_mut().poll(cx).is_pending())
                        })
                        .await
                    );
                    drop(producer.take());
                }
                assert!(
                    tokio::time::timeout(Duration::from_secs(1), waiting)
                        .await
                        .expect(
                            "producer failure must wake the writer before the handshake completes"
                        )
                        .is_none()
                );
                assert!(*state.borrow() == crate::udp_transport::ConnectionState::Connecting);
                assert_eq!(slot.is_occupied(), retain_frame);
                if retain_frame {
                    let (queued, dropped) = slot.take_with_id().await.expect("retained frame");
                    assert_eq!(queued.frame_id, Some(7));
                    assert_eq!(dropped, 0);
                }
            }
        }
    }

    #[tokio::test]
    async fn encoded_frame_slot_close_wakes_a_waiting_consumer() {
        let slot = std::sync::Arc::new(EncodedFrameSlot::new());
        let consumer = {
            let slot = slot.clone();
            tokio::spawn(async move { slot.take().await })
        };
        slot.close();
        let result = tokio::time::timeout(Duration::from_secs(1), consumer)
            .await
            .expect("consumer must wake after close")
            .expect("consumer task must finish");
        assert!(result.is_none());
    }

    #[test]
    fn local_reference_loss_suppresses_deltas_until_a_clean_idr() {
        let (requests, mut observed) = tokio::sync::watch::channel(0_u64);
        let mut recovery = super::ReferenceRecovery::default();
        let delta = [0, 0, 0, 1, 0x41];
        let idr = [0, 0, 0, 1, 0x65];
        assert!(recovery.admit(&delta, 0, &requests));
        assert!(!observed.has_changed().unwrap());
        assert!(!recovery.admit(&delta, 1, &requests));
        assert!(observed.has_changed().unwrap());
        assert_eq!(*observed.borrow_and_update(), 1);
        assert!(!recovery.admit(&delta, 0, &requests));
        assert!(!observed.has_changed().unwrap());
        assert!(recovery.admit(&idr, 0, &requests));
        assert!(recovery.admit(&delta, 0, &requests));
    }

    #[test]
    fn dropping_a_delta_beside_a_queued_idr_still_requires_a_later_idr() {
        let (requests, _) = tokio::sync::watch::channel(0_u64);
        let mut recovery = super::ReferenceRecovery::default();
        let idr = [0, 0, 1, 0x65];
        let delta = [0, 0, 1, 0x41];
        assert!(recovery.admit(&idr, 1, &requests));
        assert!(!recovery.admit(&delta, 0, &requests));
        assert!(recovery.admit(&idr, 0, &requests));
        assert!(recovery.admit(&delta, 0, &requests));
    }

    #[test]
    fn local_reference_recovery_handles_empty_truncated_and_closed_signals() {
        let (requests, observed) = tokio::sync::watch::channel(u64::MAX);
        drop(observed);
        let mut recovery = super::ReferenceRecovery::default();
        assert!(!recovery.admit(&[], u16::MAX, &requests));
        assert_eq!(*requests.borrow(), 0);
        assert!(!recovery.admit(&[0, 0, 1], 0, &requests));
        assert!(recovery.admit(&[0, 0, 1, 0x65], 0, &requests));
    }

    #[test]
    fn preserves_aspect_ratio_and_even_dimensions() {
        assert_eq!(fit_dimensions(3840, 2160, 1920, 1080), (1920, 1080));
        let (width, height) = fit_dimensions(1921, 1081, 1920, 1080);
        assert_eq!(width % 2, 0);
        assert_eq!(height % 2, 0);
    }

    #[test]
    fn capture_queue_replaces_obsolete_frames() {
        let queue = LatestFrame::default();
        assert!(queue.replace(Frame::new(1, 1, vec![1, 0, 0, 255])));
        assert!(queue.replace(Frame::new(1, 1, vec![2, 0, 0, 255])));
        let (frame, fresh) = queue.take(Duration::from_millis(1)).unwrap();
        assert_eq!(frame.frame.raw[0], 2);
        assert!(fresh);
    }

    #[test]
    fn media_smoke_does_not_measure_cached_frame_age_as_capture_latency() {
        let mut timings = TimingSamples::default();
        for (fresh, age) in [
            (true, Duration::from_millis(20)),
            (false, Duration::from_secs(3)),
        ] {
            timings.observe(
                TimingSample {
                    capture_to_encode: age,
                    encode: Duration::from_millis(4),
                    queue: Duration::ZERO,
                },
                fresh,
            );
        }
        assert_eq!(timings.capture_to_encode_micros, [20_000]);
        assert_eq!(timings.encode_micros, [4_000, 4_000]);
    }

    #[test]
    fn backend_bitrate_targets_are_clamped_without_additional_hysteresis() {
        assert_eq!(bitrate_target(4_000, 3_500, 250, 8_000), Some(3_500));
        assert_eq!(bitrate_target(4_000, 4_000, 250, 8_000), None);
        assert_eq!(bitrate_target(4_000, 3_000, 250, 8_000), Some(3_000));
        assert_eq!(bitrate_target(3_000, 5_000, 250, 8_000), Some(5_000));
        assert_eq!(bitrate_target(4_000, 100, 250, 8_000), Some(250));
        assert_eq!(bitrate_target(4_000, 20_000, 250, 8_000), Some(8_000));
    }

    #[test]
    fn openh264_slice_len_targets_encode_threads_without_tiny_slices() {
        assert_eq!(super::openh264_slice_len(8_000, 60, 4), 4_166);
        assert_eq!(super::openh264_slice_len(24_000, 60, 4), 12_500);
        assert_eq!(super::openh264_slice_len(100, 60, 4), 2_048);
        assert_eq!(super::openh264_slice_len(900_000, 60, 1), 16_384);
    }

    #[test]
    fn display_refresh_rates_map_to_frame_rate_caps() {
        assert_eq!(super::refresh_to_fps(59.94), Some(60));
        assert_eq!(super::refresh_to_fps(143.9), Some(120));
        assert_eq!(super::refresh_to_fps(360.0), Some(120));
        assert_eq!(super::refresh_to_fps(0.0), None);
        assert_eq!(super::refresh_to_fps(f32::NAN), None);
        assert_eq!(super::effective_max_fps(90), 90);
    }

    const TEST_SETTINGS: EncoderSettings = EncoderSettings {
        codec: crate::codec::VideoCodec::H264,
        h264_high: false,
        h264_cabac: false,
        full_color: false,
        bitrate_kbps: 4_000,
        max_fps: 30,
        latency_mode: LatencyMode::Balanced,
    };

    #[cfg(target_os = "windows")]
    #[test]
    fn gpu_capture_stops_for_permanent_cpu_backends_but_keeps_retry_input() {
        struct RetryHardware;
        impl FrameEncoder for RetryHardware {
            fn force_keyframe(&mut self) {}
            fn set_bitrate(&mut self, _: u32) -> anyhow::Result<()> {
                Ok(())
            }
            fn supports_d3d11(&self) -> bool {
                true
            }
            fn encode(&mut self, _: &super::RgbaFrame<'_>) -> anyhow::Result<EncodedFrame> {
                unreachable!()
            }
        }
        let mut capture = super::CaptureEncoder {
            recorder: None,
            forwarder: None,
            latest_frame: Default::default(),
            display_id: String::new(),
            encoder: EncoderBackend {
                active: Some(super::ActiveEncoder {
                    hardware: Some(&FAILING_HARDWARE),
                    encoder: Box::new(RetryHardware),
                    needs_initial_idr: true,
                }),
                remaining_hardware: &[],
                preference: EncoderPreference::Auto,
                settings: TEST_SETTINGS,
                dimensions: (64, 64),
                network_constrained: false,
            },
            psnr: None,
            resizer: Default::default(),
            constant_mb_scratch: Vec::new(),
            gpu_recovery: Default::default(),
        };
        capture.update_gpu_capture_policy();
        assert!(
            !capture
                .latest_frame
                .gpu_capture_disabled
                .load(std::sync::atomic::Ordering::Acquire)
        );
        // A hardware-to-software switch disables GPU capture even if the old
        // encoder supported recoverable GPU input.
        capture.encoder.active.as_mut().unwrap().hardware = None;
        capture.update_gpu_capture_policy();
        assert!(
            capture
                .latest_frame
                .gpu_capture_disabled
                .load(std::sync::atomic::Ordering::Acquire)
        );
        // Hardware with only CPU input must also stop GPU capture.
        capture.encoder.active.as_mut().unwrap().hardware = Some(&FAILING_HARDWARE);
        capture.encoder.active.as_mut().unwrap().encoder = Box::new(FakeHardware {
            frames_left: 1,
            missing_headers: false,
        });
        assert!(!capture.encoder.supports_gpu_capture());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn device_loss_recovers_hardware_after_capture_switches_to_cpu() {
        use windows::Win32::Graphics::Dxgi::{
            DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
        };

        struct RecoveringHardware {
            loss: Option<windows::core::HRESULT>,
            keyframe_requested: bool,
        }

        impl FrameEncoder for RecoveringHardware {
            fn force_keyframe(&mut self) {
                self.keyframe_requested = true;
            }

            fn device_lost(&mut self) {
                self.loss = None;
                self.force_keyframe();
            }

            fn set_bitrate(&mut self, _: u32) -> anyhow::Result<()> {
                Ok(())
            }

            fn encode(&mut self, image: &super::RgbaFrame<'_>) -> anyhow::Result<EncodedFrame> {
                if let Some(code) = self.loss {
                    return Err(
                        anyhow::Error::from(windows::core::Error::from_hresult(code))
                            .context("hardware encode failed"),
                    );
                }
                assert!(self.keyframe_requested);
                Ok(EncodedFrame {
                    bytes: vec![0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1],
                    width: image.width(),
                    height: image.height(),
                })
            }
        }

        let captured = std::sync::Arc::new(super::CapturedFrame {
            frame: Frame::new(64, 64, vec![128; 64 * 64 * 4]),
            native: None,
            content_dimensions: None,
            format: PixelFormat::Rgba,
            captured_at: Instant::now(),
            backend_changed: None,
            emit_gen: 0,
            dirty_rects: None,
            gpu: None,
            recycle: None,
        });
        for preference in [EncoderPreference::Auto, EncoderPreference::Hardware] {
            for code in [
                DXGI_ERROR_DEVICE_REMOVED,
                DXGI_ERROR_DEVICE_RESET,
                DXGI_ERROR_DEVICE_HUNG,
            ] {
                let mut encoder = super::CaptureEncoder {
                    recorder: None,
                    forwarder: None,
                    latest_frame: std::sync::Arc::default(),
                    display_id: String::new(),
                    encoder: EncoderBackend {
                        active: Some(super::ActiveEncoder {
                            hardware: Some(&FAILING_HARDWARE),
                            encoder: Box::new(RecoveringHardware {
                                loss: Some(code),
                                keyframe_requested: false,
                            }),
                            needs_initial_idr: false,
                        }),
                        remaining_hardware: &[ALTERNATE],
                        preference,
                        settings: TEST_SETTINGS,
                        dimensions: (64, 64),
                        network_constrained: false,
                    },
                    psnr: None,
                    resizer: super::resize::RgbaResizer::default(),
                    constant_mb_scratch: Vec::new(),
                    gpu_recovery: Default::default(),
                };
                encoder
                    .latest_frame
                    .gpu_capture_disabled
                    .store(true, std::sync::atomic::Ordering::Release);
                let (dropped, _) = encoder.encode_captured_frame(&captured, 64, 64).unwrap();
                assert!(dropped.bytes.is_empty());
                assert!(encoder.encoder.active.as_ref().unwrap().needs_initial_idr);
                let (recovered, _) = encoder.encode_captured_frame(&captured, 64, 64).unwrap();
                assert!(!recovered.bytes.is_empty());
                assert!(!encoder.encoder.active.as_ref().unwrap().needs_initial_idr);
                assert_eq!(encoder.encoder.id(), FAILING_HARDWARE.id);
                assert_eq!(encoder.encoder.remaining_hardware.len(), 1);
            }
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn device_loss_preserves_hardware_for_direct_and_readback_input() {
        use windows::Win32::Graphics::Dxgi::{
            DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
        };
        use windows::core::HRESULT;

        struct LostDevice(HRESULT);

        impl FrameEncoder for LostDevice {
            fn force_keyframe(&mut self) {}
            fn set_bitrate(&mut self, _: u32) -> anyhow::Result<()> {
                Ok(())
            }
            fn encode(&mut self, _: &super::RgbaFrame<'_>) -> anyhow::Result<EncodedFrame> {
                Err(windows::core::Error::from_hresult(self.0).into())
            }
            fn encode_d3d11(
                &mut self,
                _: &crate::windows_gpu::GpuTexture,
                _: u32,
                _: u32,
            ) -> anyhow::Result<Option<EncodedFrame>> {
                Err(windows::core::Error::from_hresult(self.0).into())
            }
        }

        let Ok(device) = crate::windows_gpu::GpuDevice::create() else {
            return;
        };
        let gpu = crate::windows_gpu::GpuTexture::new(device.clone(), 64, 64).unwrap();
        let image = crate::display::RgbaImage::from_pixel(64, 64, crate::display::Rgba([0; 4]));
        for code in [
            DXGI_ERROR_DEVICE_REMOVED,
            DXGI_ERROR_DEVICE_RESET,
            DXGI_ERROR_DEVICE_HUNG,
        ] {
            let mut backend = EncoderBackend {
                active: Some(super::ActiveEncoder {
                    hardware: Some(&FAILING_HARDWARE),
                    encoder: Box::new(LostDevice(code)),
                    needs_initial_idr: true,
                }),
                remaining_hardware: &[ALTERNATE],
                preference: EncoderPreference::Auto,
                settings: TEST_SETTINGS,
                dimensions: (64, 64),
                network_constrained: false,
            };
            assert!(backend.encode_d3d11(&gpu, 64, 64).is_err());
            assert_eq!(backend.id(), FAILING_HARDWARE.id);
            assert!(backend.active.as_ref().unwrap().needs_initial_idr);
            assert!(
                backend
                    .encode_format_with_constant_mb_inner(
                        &image,
                        PixelFormat::Rgba,
                        None,
                        Some(&device),
                    )
                    .is_err()
            );
            assert_eq!(backend.id(), FAILING_HARDWARE.id);
            assert_eq!(backend.remaining_hardware.len(), 1);
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn gpu_direct_failure_falls_back_to_cpu_on_same_hardware_backend() {
        let direct_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cpu_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        struct FailingDirectHardware {
            direct_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
            cpu_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        }

        impl FrameEncoder for FailingDirectHardware {
            fn supports_d3d11(&self) -> bool {
                true
            }
            fn force_keyframe(&mut self) {}
            fn set_bitrate(&mut self, _: u32) -> anyhow::Result<()> {
                Ok(())
            }
            fn encode(&mut self, _: &super::RgbaFrame<'_>) -> anyhow::Result<EncodedFrame> {
                self.cpu_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(EncodedFrame {
                    bytes: vec![
                        0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65,
                    ],
                    width: 64,
                    height: 64,
                })
            }
            fn encode_d3d11(
                &mut self,
                _: &crate::windows_gpu::GpuTexture,
                _: u32,
                _: u32,
            ) -> anyhow::Result<Option<EncodedFrame>> {
                self.direct_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                anyhow::bail!("hardware MFT produced no output before the watchdog deadline")
            }
        }

        let Ok(device) = crate::windows_gpu::GpuDevice::create() else {
            return;
        };
        let gpu = crate::windows_gpu::GpuTexture::new(device, 64, 64).unwrap();
        let captured = std::sync::Arc::new(super::CapturedFrame {
            frame: Frame::new(64, 64, Vec::new()),
            native: None,
            content_dimensions: None,
            format: PixelFormat::Bgra,
            captured_at: Instant::now(),
            backend_changed: None,
            emit_gen: 0,
            dirty_rects: None,
            gpu: Some(gpu),
            recycle: None,
        });
        let mut encoder = super::CaptureEncoder {
            recorder: None,
            forwarder: None,
            latest_frame: std::sync::Arc::default(),
            display_id: String::new(),
            encoder: EncoderBackend {
                active: Some(super::ActiveEncoder {
                    hardware: Some(&FAILING_HARDWARE),
                    encoder: Box::new(FailingDirectHardware {
                        direct_calls: direct_calls.clone(),
                        cpu_calls: cpu_calls.clone(),
                    }),
                    needs_initial_idr: true,
                }),
                remaining_hardware: &[ALTERNATE],
                preference: EncoderPreference::Auto,
                settings: TEST_SETTINGS,
                dimensions: (64, 64),
                network_constrained: false,
            },
            psnr: None,
            resizer: super::resize::RgbaResizer::default(),
            constant_mb_scratch: Vec::new(),
            gpu_recovery: Default::default(),
        };

        let (first, _) = encoder.encode_captured_frame(&captured, 64, 64).unwrap();
        assert!(!first.bytes.is_empty());
        // The capture side must NOT permanently disable GPU frames: doing so
        // made a single transient encode error a session-wide CPU readback
        // regression. The real encoder gates re-entry behind a bounded backoff.
        assert!(
            !encoder
                .latest_frame
                .gpu_capture_disabled
                .load(std::sync::atomic::Ordering::Acquire)
        );
        assert_eq!(direct_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(cpu_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(encoder.encoder.id(), FAILING_HARDWARE.id);
        assert_eq!(encoder.encoder.remaining_hardware.len(), 1);

        // Re-encoding the same cached GPU frame (e.g. idle recovery keyframe)
        // still falls back to CPU bytes on this failing mock. GPU-direct input
        // is re-offered each frame so a recovered encoder can accept it again;
        // retry pacing is the encoder's responsibility, not capture's.
        let (second, _) = encoder.encode_captured_frame(&captured, 64, 64).unwrap();
        assert!(!second.bytes.is_empty());
        assert_eq!(direct_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(cpu_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(encoder.encoder.id(), FAILING_HARDWARE.id);
    }

    #[test]
    fn adaptive_hardware_receives_bitrate_updates_and_borrowed_pixels() {
        struct AdaptiveHardware {
            bitrate_kbps: u32,
            pixels: usize,
            network_constrained: std::sync::Arc<std::sync::atomic::AtomicBool>,
        }

        impl FrameEncoder for AdaptiveHardware {
            fn force_keyframe(&mut self) {}

            fn set_bitrate(&mut self, target_kbps: u32) -> anyhow::Result<()> {
                self.bitrate_kbps = target_kbps;
                Ok(())
            }

            fn set_network_constrained(&mut self, constrained: bool) {
                self.network_constrained
                    .store(constrained, std::sync::atomic::Ordering::Relaxed);
            }

            fn encode(&mut self, image: &super::RgbaFrame<'_>) -> anyhow::Result<EncodedFrame> {
                assert_eq!(self.pixels, image.as_raw().as_ptr() as usize);
                assert_eq!(self.bitrate_kbps, u32::from(image.get_pixel(0, 0)[0]) * 100);
                Ok(EncodedFrame {
                    bytes: vec![0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1],
                    width: image.width(),
                    height: image.height(),
                })
            }
        }

        let mut image = RgbaImage::from_pixel(64, 64, Rgba([40, 96, 160, 255]));
        let hardware_constrained = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut encoder = EncoderBackend {
            active: Some(super::ActiveEncoder {
                hardware: Some(&FAILING_HARDWARE),
                encoder: Box::new(AdaptiveHardware {
                    bitrate_kbps: TEST_SETTINGS.bitrate_kbps,
                    pixels: image.as_raw().as_ptr() as usize,
                    network_constrained: hardware_constrained.clone(),
                }),
                needs_initial_idr: true,
            }),
            remaining_hardware: &[],
            preference: EncoderPreference::Auto,
            settings: TEST_SETTINGS,
            dimensions: image.dimensions(),
            network_constrained: false,
        };
        encoder.encode(&image).unwrap();
        for (target, constrained) in [(2_000, true), (6_000, true), (8_000, false)] {
            assert!(encoder.apply_bitrate_estimate(target, 8_000).unwrap());
            assert_eq!(encoder.network_constrained, constrained);
            assert_eq!(
                hardware_constrained.load(std::sync::atomic::Ordering::Relaxed),
                constrained
            );
            image.get_pixel_mut(0, 0)[0] = (target / 100) as u8;
            encoder.encode(&image).unwrap();
            assert_eq!(encoder.id(), "first");
        }
    }

    struct FakeHardware {
        frames_left: usize,
        missing_headers: bool,
    }

    impl FrameEncoder for FakeHardware {
        fn force_keyframe(&mut self) {}

        fn set_bitrate(&mut self, _target_kbps: u32) -> anyhow::Result<()> {
            anyhow::bail!("simulated bitrate rejection")
        }

        fn encode(&mut self, image: &super::RgbaFrame<'_>) -> anyhow::Result<EncodedFrame> {
            anyhow::ensure!(self.frames_left > 0, "simulated device loss");
            self.frames_left -= 1;
            Ok(EncodedFrame {
                bytes: if self.missing_headers {
                    vec![0, 0, 1, 0x41, 1]
                } else {
                    vec![0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1]
                },
                width: image.width(),
                height: image.height(),
            })
        }
    }

    const FAILING_HARDWARE: HardwareBackend = HardwareBackend {
        id: "first",
        name: "First native backend",
        codecs: &[crate::codec::VideoCodec::H264],
        open: |_, _| {
            Ok(Box::new(FakeHardware {
                frames_left: 1,
                missing_headers: false,
            }))
        },
    };
    const ALTERNATE: HardwareBackend = HardwareBackend {
        id: "second",
        name: "Second native backend",
        codecs: &[crate::codec::VideoCodec::H264],
        open: |_, _| {
            Ok(Box::new(FakeHardware {
                frames_left: 1,
                missing_headers: false,
            }))
        },
    };

    fn annex_b_nal_payloads(bytes: &[u8]) -> Vec<(u8, &[u8])> {
        let mut starts = Vec::new();
        let mut offset = 0usize;
        while offset + 3 < bytes.len() {
            let start_len = if bytes[offset..].starts_with(&[0, 0, 0, 1]) {
                4
            } else if bytes[offset..].starts_with(&[0, 0, 1]) {
                3
            } else {
                offset += 1;
                continue;
            };
            starts.push((offset, start_len));
            offset += start_len;
        }
        starts
            .iter()
            .enumerate()
            .filter_map(|(index, &(start, start_len))| {
                let payload_start = start + start_len;
                let end = starts.get(index + 1).map_or(bytes.len(), |(next, _)| *next);
                let payload = bytes.get(payload_start..end)?;
                let (&header, payload) = payload.split_first()?;
                Some((header & 0x1f, payload))
            })
            .collect()
    }

    fn rbsp(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len());
        let mut zeros = 0;
        for &byte in payload {
            if zeros >= 2 && byte == 3 {
                zeros = 0;
                continue;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            out.push(byte);
        }
        out
    }

    struct BitReader<'a> {
        bytes: &'a [u8],
        bit: usize,
    }

    impl BitReader<'_> {
        fn read_bit(&mut self) -> Option<bool> {
            let byte = *self.bytes.get(self.bit / 8)?;
            let value = byte & (1 << (7 - (self.bit % 8))) != 0;
            self.bit += 1;
            Some(value)
        }

        fn read_ue(&mut self) -> Option<u32> {
            let mut zeros = 0u32;
            while !self.read_bit()? {
                zeros += 1;
                if zeros > 31 {
                    return None;
                }
            }
            let mut suffix = 0u32;
            for _ in 0..zeros {
                suffix = (suffix << 1) | u32::from(self.read_bit()?);
            }
            Some((1 << zeros) - 1 + suffix)
        }
    }

    fn h264_pps_entropy_coding_enabled(access_unit: &[u8]) -> Option<bool> {
        let (_, pps) = annex_b_nal_payloads(access_unit)
            .into_iter()
            .find(|(nal_type, _)| *nal_type == 8)?;
        let rbsp = rbsp(pps);
        let mut bits = BitReader {
            bytes: &rbsp,
            bit: 0,
        };
        bits.read_ue()?;
        bits.read_ue()?;
        bits.read_bit()
    }

    fn h264_sps_profile(access_unit: &[u8]) -> Option<u8> {
        let (_, sps) = annex_b_nal_payloads(access_unit)
            .into_iter()
            .find(|(nal_type, _)| *nal_type == 7)?;
        rbsp(sps).first().copied()
    }

    fn assert_decodable_idr(frame: &EncodedFrame) {
        let types = annex_b_nal_types(&frame.bytes).expect("Annex-B output");
        assert!([5, 7, 8].iter().all(|nal| types.contains(nal)));
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let decoded = decoder.decode(&frame.bytes).unwrap().expect("decoded IDR");
        use openh264::formats::YUVSource;
        assert_eq!(
            decoded.dimensions(),
            (frame.width as usize, frame.height as usize)
        );
    }

    #[test]
    fn unavailable_hardware_falls_back_only_in_auto() {
        const MISSING: &[HardwareBackend] = &[HardwareBackend {
            id: "missing",
            name: "Unavailable native backend",
            codecs: &[crate::codec::VideoCodec::H264],
            open: |_, _| anyhow::bail!("simulated missing driver"),
        }];
        let open = |preference| {
            EncoderBackend::with_hardware(preference, TEST_SETTINGS, (64, 64), MISSING)
        };
        assert_eq!(
            open(EncoderPreference::Auto).unwrap().id(),
            preferred_software_id()
        );
        assert!(open(EncoderPreference::Hardware).is_err());
        const NEVER_OPEN: &[HardwareBackend] = &[HardwareBackend {
            id: "never",
            name: "Forbidden native backend",
            codecs: &[crate::codec::VideoCodec::H264],
            open: |_, _| panic!("software mode probed a hardware driver"),
        }];
        let software = EncoderBackend::with_hardware(
            EncoderPreference::Software,
            TEST_SETTINGS,
            (64, 64),
            NEVER_OPEN,
        )
        .unwrap();
        assert_eq!(software.id(), preferred_software_id());
    }

    #[test]
    fn active_hardware_failure_reencodes_same_frame_without_reprobing() {
        let image = RgbaImage::from_pixel(64, 64, Rgba([32, 96, 160, 255]));
        let mut encoder = EncoderBackend::with_hardware(
            EncoderPreference::Auto,
            TEST_SETTINGS,
            image.dimensions(),
            &[FAILING_HARDWARE],
        )
        .unwrap();
        encoder.encode(&image).unwrap();
        assert_eq!(encoder.id(), "first");
        assert_decodable_idr(&encoder.encode(&image).unwrap());
        assert_eq!(encoder.id(), preferred_software_id());
        encoder.encode(&image).unwrap();
        assert_eq!(encoder.id(), preferred_software_id());
    }

    #[test]
    fn live_native_timeout_reencodes_same_frame_after_a_successful_probe() {
        use super::native_encoder_owner::{Admission, NativeOwner, probe_with};
        use std::sync::mpsc;

        struct StalledEncoder(mpsc::Receiver<()>);
        impl FrameEncoder for StalledEncoder {
            fn force_keyframe(&mut self) {}
            fn set_bitrate(&mut self, _: u32) -> anyhow::Result<()> {
                Ok(())
            }
            fn encode(&mut self, _: &super::RgbaFrame<'_>) -> anyhow::Result<EncodedFrame> {
                self.0.recv_timeout(Duration::from_secs(5)).unwrap();
                anyhow::bail!("late native failure")
            }
        }

        {
            let admission = Admission::new(|| {});
            probe_with(admission.clone(), "native", Duration::from_secs(5), || {
                Ok(("native", "native"))
            })
            .unwrap();
            let (release, stalled) = mpsc::channel();
            // Thread startup is setup. Only the deliberately stalled operation uses
            // the short deadline; setup retains the production construction budget.
            let owner = NativeOwner::open_with(
                admission,
                "native",
                super::native_encoder_owner::NATIVE_TIMEOUT,
                move || Ok(Box::new(StalledEncoder(stalled))),
            )
            .unwrap()
            .with_test_operation_timeout(Duration::from_millis(50));
            let full = super::DirtyRect {
                left: 0,
                top: 0,
                right: 64,
                bottom: 64,
            };
            let captured = std::sync::Arc::new(benchmark_captured_frame(
                64,
                64,
                [32, 96, 160, 255].repeat(64 * 64),
                full,
            ));
            let encoder = EncoderBackend {
                active: Some(super::ActiveEncoder {
                    hardware: Some(&FAILING_HARDWARE),
                    encoder: Box::new(owner),
                    needs_initial_idr: true,
                }),
                remaining_hardware: &[],
                preference: EncoderPreference::Auto,
                settings: TEST_SETTINGS,
                dimensions: (64, 64),
                network_constrained: true,
            };
            // The native call still owns the original input when software re-encodes
            // the same frame. Fallback must preserve the session settings.
            let mut capture = super::CaptureEncoder {
                recorder: None,
                forwarder: None,
                latest_frame: std::sync::Arc::default(),
                display_id: String::new(),
                encoder,
                psnr: None,
                resizer: super::resize::RgbaResizer::default(),
                constant_mb_scratch: Vec::new(),
                #[cfg(target_os = "windows")]
                gpu_recovery: Default::default(),
            };
            let (encoded, _) = capture.encode_captured_frame(&captured, 64, 64).unwrap();
            assert_eq!(
                capture
                    .latest_frame
                    .stats
                    .shared_cpu_submissions
                    .load(std::sync::atomic::Ordering::Relaxed),
                1
            );
            assert_decodable_idr(&encoded);
            assert_eq!((encoded.width, encoded.height), (64, 64));
            assert_eq!(capture.encoder.id(), preferred_software_id());
            assert!(capture.encoder.network_constrained);
            release.send(()).unwrap();
        }
    }

    #[test]
    fn live_native_drop_timeout_allows_software_at_current_bitrate() {
        use super::native_encoder_owner::{Admission, NativeOwner};
        use std::sync::mpsc;

        struct StalledDrop(mpsc::Receiver<()>);
        impl FrameEncoder for StalledDrop {
            fn force_keyframe(&mut self) {}
            fn set_bitrate(&mut self, _: u32) -> anyhow::Result<()> {
                anyhow::bail!("native reconfiguration failed")
            }
            fn encode(&mut self, _: &super::RgbaFrame<'_>) -> anyhow::Result<EncodedFrame> {
                unreachable!()
            }
        }
        impl Drop for StalledDrop {
            fn drop(&mut self) {
                self.0.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }

        let (release, stalled) = mpsc::channel();
        // Thread startup is setup. Only the deliberately stalled operation uses
        // the short deadline; setup retains the production construction budget.
        let owner = NativeOwner::open_with(
            Admission::new(|| {}),
            "native",
            super::native_encoder_owner::NATIVE_TIMEOUT,
            move || Ok(Box::new(StalledDrop(stalled))),
        )
        .unwrap()
        .with_test_operation_timeout(Duration::from_millis(50));
        let image = RgbaImage::from_pixel(64, 64, Rgba([32, 96, 160, 255]));
        let mut encoder = EncoderBackend {
            active: Some(super::ActiveEncoder {
                hardware: Some(&FAILING_HARDWARE),
                encoder: Box::new(owner),
                needs_initial_idr: true,
            }),
            remaining_hardware: &[],
            preference: EncoderPreference::Auto,
            settings: TEST_SETTINGS,
            dimensions: image.dimensions(),
            network_constrained: false,
        };
        assert!(encoder.apply_bitrate_estimate(2_000, 4_000).unwrap());
        assert_eq!(encoder.settings.bitrate_kbps, 2_000);
        assert_eq!(encoder.id(), preferred_software_id());
        assert_decodable_idr(&encoder.encode(&image).unwrap());
        release.send(()).unwrap();
    }

    #[test]
    fn hardware_mode_tries_another_native_backend_but_never_software() {
        let image = RgbaImage::from_pixel(64, 64, Rgba([32, 96, 160, 255]));
        let mut encoder = EncoderBackend::with_hardware(
            EncoderPreference::Hardware,
            TEST_SETTINGS,
            image.dimensions(),
            &[FAILING_HARDWARE, ALTERNATE],
        )
        .unwrap();
        encoder.encode(&image).unwrap();
        encoder.encode(&image).unwrap();
        assert_eq!(encoder.id(), "second");
        assert!(encoder.encode(&image).is_err());
    }

    #[test]
    fn auto_recovers_from_missing_initial_headers_or_native_bitrate_failure() {
        const NO_HEADERS: &[HardwareBackend] = &[HardwareBackend {
            id: "no-headers",
            name: "Native backend without headers",
            codecs: &[crate::codec::VideoCodec::H264],
            open: |_, _| {
                Ok(Box::new(FakeHardware {
                    frames_left: 1,
                    missing_headers: true,
                }))
            },
        }];
        let image = RgbaImage::from_pixel(64, 64, Rgba([32, 96, 160, 255]));
        let open = |backends| {
            EncoderBackend::with_hardware(
                EncoderPreference::Auto,
                TEST_SETTINGS,
                image.dimensions(),
                backends,
            )
            .unwrap()
        };
        let mut no_headers = open(NO_HEADERS);
        assert_decodable_idr(&no_headers.encode(&image).unwrap());
        assert_eq!(no_headers.id(), preferred_software_id());
        let mut retune_failed = open(&[FAILING_HARDWARE]);
        retune_failed.encode(&image).unwrap();
        assert!(retune_failed.apply_bitrate_estimate(2_000, 4_000).unwrap());
        assert_eq!(retune_failed.settings.bitrate_kbps, 2_000);
        assert_eq!(retune_failed.id(), preferred_software_id());
        assert_decodable_idr(&retune_failed.encode(&image).unwrap());
    }

    #[test]
    fn auto_encodes_a_decodable_idr_at_start_and_after_resize() {
        let mut encoder = EncoderBackend::new(
            EncoderPreference::Auto,
            4_000,
            30,
            LatencyMode::Balanced,
            (1_920, 1_080),
        )
        .expect("auto encoder");
        for (width, height) in [(1_920, 1_080), (1_280, 720)] {
            let image = RgbaImage::from_pixel(width, height, Rgba([32, 96, 160, 255]));
            let frame = encoder
                .encode(&image)
                .expect("auto encoder must encode or fall back");
            assert_eq!((frame.width, frame.height), (width, height));
            assert_decodable_idr(&frame);
            eprintln!("{} encoded {width}x{height}", encoder.name());
        }
    }

    fn preferred_software_id() -> &'static str {
        if cfg!(feature = "x264") {
            "software-x264"
        } else {
            "software-openh264"
        }
    }

    #[test]
    #[ignore = "opt-in encode-only performance measurement"]
    fn benchmark_encoder() {
        let requested =
            std::env::var("NANOCTL_BENCH_ENCODER").unwrap_or("software-openh264".into());
        let dimensions = (1_920, 1_080);
        let mut encoder = if requested == "software-openh264" {
            EncoderBackend::software_selected(
                true,
                TEST_SETTINGS.bitrate_kbps,
                TEST_SETTINGS.max_fps,
                TEST_SETTINGS.latency_mode,
                dimensions,
            )
        } else {
            let index = HARDWARE_BACKENDS
                .iter()
                .position(|candidate| candidate.id == requested)
                .expect("unknown encoder ID on this platform");
            EncoderBackend::with_hardware(
                EncoderPreference::Hardware,
                TEST_SETTINGS,
                dimensions,
                &HARDWARE_BACKENDS[index..=index],
            )
        }
        .expect("requested encoder unavailable");
        let mut image = RgbaImage::from_fn(dimensions.0, dimensions.1, |x, y| {
            if (x / 48 + y / 48) % 2 == 0 {
                Rgba([46, 51, 56, 255])
            } else {
                Rgba([24, 30, 36, 255])
            }
        });
        assert_decodable_idr(&encoder.encode(&image).unwrap());
        const WARMUP: u32 = 9;
        const FRAMES: u32 = 180;
        let mut encode_micros = Vec::new();
        let mut output_frames = 0;
        for index in 0..WARMUP + FRAMES {
            let x = (index * 8) % (dimensions.0 - 256);
            for y in 420..548 {
                for column in x..x + 16 {
                    image.put_pixel(column, y, Rgba([(index % 255) as u8, 96, 160, 255]));
                }
            }
            let started = Instant::now();
            let frame = encoder.encode(&image).expect("encode benchmark frame");
            let elapsed = started.elapsed();
            if index >= WARMUP {
                encode_micros.push(elapsed.as_micros() as u64);
                output_frames += u32::from(!frame.bytes.is_empty());
            }
        }
        encode_micros.sort_unstable();
        assert!(output_frames > 0);
        println!(
            "backend={} input={}x{} measured={} output={} p50_ms={:.2} p95_ms={:.2}",
            encoder.id(),
            dimensions.0,
            dimensions.1,
            FRAMES,
            output_frames,
            super::percentile_milliseconds(&encode_micros, 0.50),
            super::percentile_milliseconds(&encode_micros, 0.95),
        );
    }

    #[test]
    #[ignore = "benchmark"]
    fn bench_openh264_cabac_gameplay() {
        use super::{I420Frame, encode_threads, i420_psnr, openh264_slice_len};
        use openh264::decoder::Decoder;
        use openh264::encoder::{
            BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod,
            MatrixCoefficients, QpRange, RateControlMode, UsageType, VuiConfig,
        };
        use openh264::{OpenH264API, Timestamp};
        use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
        use std::time::Instant;

        fn bench_file(path: &std::path::Path, label: &str) {
            const FRAMES: usize = 180;
            let mut file = std::fs::File::open(path).unwrap();
            let mut header_reader = BufReader::new(&file);
            let mut header = String::new();
            header_reader.read_line(&mut header).unwrap();
            let width: usize = header
                .split_whitespace()
                .find_map(|part| part.strip_prefix('W'))
                .unwrap()
                .parse()
                .unwrap();
            let height: usize = header
                .split_whitespace()
                .find_map(|part| part.strip_prefix('H'))
                .unwrap()
                .parse()
                .unwrap();
            let header_len = header.len() as u64;
            let bitrate_kbps = std::env::var("NANOCTL_BENCH_BITRATE_KBPS")
                .ok()
                .and_then(|value| value.parse::<u32>().ok())
                .unwrap_or(100_000);
            let bitrate_bps = bitrate_kbps.saturating_mul(1_000);
            for mode in ["cavlc", "cabac", "adaptive"] {
                file.seek(SeekFrom::Start(header_len)).unwrap();
                let mut input = BufReader::new(&file);
                let build_encoder = || {
                    let config = EncoderConfig::new()
                        .bitrate(BitRate::from_bps(bitrate_bps))
                        .max_frame_rate(FrameRate::from_hz(60.0))
                        .intra_frame_period(IntraFramePeriod::from_num_frames(u32::MAX))
                        .usage_type(UsageType::CameraVideoRealTime)
                        .vui(
                            VuiConfig::srgb()
                                .full_range(false)
                                .matrix_coefficients(MatrixCoefficients::Smpte170M),
                        )
                        .rate_control_mode(RateControlMode::Bitrate)
                        .qp(QpRange::new(26, 51))
                        .complexity(Complexity::Low)
                        .skip_frames(true)
                        .scene_change_detect(false)
                        .max_slice_len(openh264_slice_len(bitrate_kbps, 60, encode_threads()))
                        .num_threads(encode_threads());
                    Encoder::with_api_config(OpenH264API::from_source(), config).unwrap()
                };
                let adaptive = mode == "adaptive";
                let mut encoder = build_encoder();
                let mut force_cabac = mode == "cabac";
                let mut policy = super::OpenH264CabacPolicy::default();
                let mut expect_keyframe = true;
                let mut switches = 0usize;
                let mut decoder = Decoder::new().unwrap();
                let mut bytes = 0usize;
                let mut encode_ns = 0u128;
                let mut decode_ns = 0u128;
                let mut psnr_sum = 0.0;
                let mut psnr_count = 0usize;
                let mut cavlc_delta_bytes = 0usize;
                let mut cavlc_delta_frames = 0usize;
                let mut cabac_delta_bytes = 0usize;
                let mut cabac_delta_frames = 0usize;
                for frame_index in 0..FRAMES {
                    let mut frame_header = [0u8; 6];
                    input.read_exact(&mut frame_header).unwrap();
                    assert_eq!(&frame_header[..5], b"FRAME");
                    let mut frame = I420Frame::new(width, height).unwrap();
                    input.read_exact(&mut frame.bytes).unwrap();
                    let entropy_before_encode = policy.enabled || (!force_cabac && mode == "cabac");
                    let delta_before_encode = if adaptive {
                        !expect_keyframe
                    } else {
                        frame_index > 0
                    };
                    let started = Instant::now();
                    let access_unit = encoder
                        .encode_at(
                            &frame,
                            Timestamp::from_millis(frame_index as u64 * 1_000 / 60),
                        )
                        .unwrap()
                        .to_vec();
                    let frame_encode_ns = started.elapsed().as_nanos();
                    encode_ns += frame_encode_ns;
                    bytes += access_unit.len();
                    if frame_index == 0 {
                        println!(
                            "{label} {mode} initial profile={:?} entropy={:?}",
                            h264_sps_profile(&access_unit),
                            h264_pps_entropy_coding_enabled(&access_unit)
                        );
                    }
                    if delta_before_encode {
                        if entropy_before_encode {
                            cabac_delta_bytes += access_unit.len();
                            cabac_delta_frames += 1;
                        } else {
                            cavlc_delta_bytes += access_unit.len();
                            cavlc_delta_frames += 1;
                        }
                    }
                    if force_cabac && frame_encode_ns > 0 {
                        super::set_openh264_cabac(&mut encoder, true).unwrap();
                        force_cabac = false;
                    }
                    if adaptive {
                        let keyframe = expect_keyframe;
                        expect_keyframe = false;
                        let budget_ns = 1_000_000_000.0 / 60.0;
                        let pixel_count = (width * height) as f64;
                        let rate_budget_bytes = f64::from(bitrate_kbps) * 1_000.0 / 8.0 / 60.0;
                        if let Some(enabled) = policy.observe(
                            frame_encode_ns as u64,
                            access_unit.len(),
                            budget_ns,
                            pixel_count,
                            rate_budget_bytes,
                            keyframe,
                        ) {
                            super::set_openh264_cabac(&mut encoder, enabled).unwrap();
                            expect_keyframe = true;
                            policy.committed(enabled);
                            switches += 1;
                        }
                    }
                    let decode_started = Instant::now();
                    let decoded = decoder.decode(&access_unit).unwrap();
                    decode_ns += decode_started.elapsed().as_nanos();
                    if let Some(decoded) = decoded {
                        psnr_sum += i420_psnr(&frame, &decoded);
                        psnr_count += 1;
                    }
                }
                println!(
                    "{label} {mode}: {bytes} bytes, encode mean {:.2}ms, decode mean {:.2}ms, PSNR mean {:.3}, switches {switches}, delta avg cavlc {:.0}B/{cavlc_delta_frames}f cabac {:.0}B/{cabac_delta_frames}f",
                    encode_ns as f64 / FRAMES as f64 / 1_000_000.0,
                    decode_ns as f64 / FRAMES as f64 / 1_000_000.0,
                    psnr_sum / psnr_count.max(1) as f64,
                    cavlc_delta_bytes as f64 / cavlc_delta_frames.max(1) as f64,
                    cabac_delta_bytes as f64 / cabac_delta_frames.max(1) as f64,
                );
            }
        }

        for (label, variable) in [
            ("gameplay", "NANOCTL_BENCH_GAMEPLAY_Y4M"),
            ("scroll", "NANOCTL_BENCH_SCROLL_Y4M"),
        ] {
            if let Some(path) = std::env::var_os(variable) {
                bench_file(std::path::Path::new(&path), label);
            } else {
                eprintln!("skipping {label}: set {variable}");
            }
        }
    }

    #[test]
    fn software_encoder_reports_the_last_encoded_frame_statistics() {
        let mut encoder = super::create_encoder(4_000, 60, LatencyMode::Balanced).unwrap();
        assert!(super::encoder_statistics(&mut encoder).is_err());
        let frame = super::I420Frame::new(32, 32).unwrap();
        for count in 1..=3 {
            assert!(!encoder.encode(&frame).unwrap().to_vec().is_empty());
            let statistics = super::encoder_statistics(&mut encoder).unwrap();
            assert_eq!(statistics.uiInputFrameCount, count);
            assert_eq!((statistics.uiWidth, statistics.uiHeight), (32, 32));
            assert!(statistics.uiAverageFrameQP <= 51);
        }
    }

    #[test]
    fn software_encoder_does_not_schedule_periodic_idrs() {
        let mut encoder = super::create_encoder(4_000, 30, LatencyMode::Balanced).unwrap();
        let mut frame = super::I420Frame::new(32, 32).unwrap();
        frame.read_rgba(&[128; 32 * 32 * 4]).unwrap();
        let mut idrs = 0;
        for _ in 0..=30 * 30 {
            let bytes = encoder.encode(&frame).unwrap().to_vec();
            if !bytes.is_empty() && super::annex_b_nal_types(&bytes).unwrap().contains(&5) {
                idrs += 1;
            }
        }
        assert_eq!(idrs, 1);
    }

    #[test]
    fn openh264_cabac_policy_promotes_only_sparse_low_cost_content() {
        let budget = 1_000_000_000.0 / 60.0;
        let pixels = 960.0 * 720.0;
        let mut policy = super::OpenH264CabacPolicy::default();
        for _ in 0..29 {
            assert_eq!(
                policy.observe(3_000_000, 3_000, budget, pixels, 8_333.0, false),
                None
            );
        }
        assert_eq!(
            policy.observe(3_000_000, 3_000, budget, pixels, 8_333.0, false),
            Some(true)
        );
        policy.committed(true);

        let mut dense = super::OpenH264CabacPolicy::default();
        for _ in 0..120 {
            assert_eq!(
                dense.observe(8_000_000, 18_000, budget, pixels, 8_333.0, false),
                None
            );
        }

        // At constrained real-world bitrates even dense video has low bits/pixel.
        // Occupying most of the rate budget must therefore veto promotion on its own.
        let constrained_pixels = 1_920.0 * 1_080.0;
        let mut constrained_dense = super::OpenH264CabacPolicy::default();
        for _ in 0..120 {
            assert_eq!(
                constrained_dense.observe(
                    5_000_000,
                    6_000,
                    budget,
                    constrained_pixels,
                    8_333.0,
                    false,
                ),
                None
            );
        }
    }

    #[test]
    fn openh264_cabac_policy_demotes_when_dense_motion_returns() {
        let budget = 1_000_000_000.0 / 60.0;
        let pixels = 960.0 * 720.0;
        let mut policy = super::OpenH264CabacPolicy::default();
        for _ in 0..29 {
            policy.observe(3_000_000, 3_000, budget, pixels, 8_333.0, false);
        }
        assert_eq!(
            policy.observe(3_000_000, 3_000, budget, pixels, 8_333.0, false),
            Some(true)
        );
        policy.committed(true);
        let mut demote_at = None;
        for frame in 1..=40 {
            if policy.observe(9_000_000, 18_000, budget, pixels, 8_333.0, false) == Some(false) {
                demote_at = Some(frame);
                break;
            }
        }
        assert_eq!(demote_at, Some(30));
    }

    #[test]
    fn software_encoder_switches_cabac_with_main_profile() {
        let mut encoder = super::create_encoder(4_000, 60, LatencyMode::Balanced).unwrap();
        let mut frame = super::I420Frame::new(16, 16).unwrap();
        frame.read_rgba(&[128; 16 * 16 * 4]).unwrap();
        encoder.encode(&frame).unwrap();
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let assert_decodable_idr = |decoder: &mut openh264::decoder::Decoder,
                                    encoder: &mut super::Encoder,
                                    frame: &super::I420Frame| {
            let access_unit = encoder.encode(frame).unwrap().to_vec();
            let types = super::tests::annex_b_nal_types(&access_unit).unwrap();
            assert!([5, 7, 8].iter().all(|nal| types.contains(nal)));
            assert!(decoder.decode(&access_unit).unwrap().is_some());
            access_unit
        };
        let read_params = |encoder: &mut super::Encoder| {
            let mut params = openh264_sys2::SEncParamExt::default();
            // SAFETY: GetOption synchronously writes the matching initialized parameter structure.
            let result = unsafe {
                encoder.raw_api().get_option(
                    openh264_sys2::ENCODER_OPTION_SVC_ENCODE_PARAM_EXT,
                    std::ptr::from_mut(&mut params).cast(),
                )
            };
            assert_eq!(result, 0);
            params
        };
        let params = read_params(&mut encoder);
        assert_eq!(params.iEntropyCodingModeFlag, 0);
        assert_eq!(
            params.sSpatialLayers[0].uiProfileIdc,
            openh264_sys2::PRO_BASELINE
        );
        super::set_openh264_cabac(&mut encoder, true).unwrap();
        let cabac_idr = assert_decodable_idr(&mut decoder, &mut encoder, &frame);
        assert_eq!(h264_sps_profile(&cabac_idr), Some(77));
        assert_eq!(h264_pps_entropy_coding_enabled(&cabac_idr), Some(true));
        let params = read_params(&mut encoder);
        assert_eq!(params.iEntropyCodingModeFlag, 1);
        assert_eq!(
            params.sSpatialLayers[0].uiProfileIdc,
            openh264_sys2::PRO_MAIN
        );
        super::set_openh264_cabac(&mut encoder, false).unwrap();
        let cavlc_idr = assert_decodable_idr(&mut decoder, &mut encoder, &frame);
        assert_eq!(h264_sps_profile(&cavlc_idr), Some(66));
        assert_eq!(h264_pps_entropy_coding_enabled(&cavlc_idr), Some(false));
        let params = read_params(&mut encoder);
        assert_eq!(params.iEntropyCodingModeFlag, 0);
        assert_eq!(
            params.sSpatialLayers[0].uiProfileIdc,
            openh264_sys2::PRO_BASELINE
        );
    }

    #[test]
    fn software_encoder_preserves_slice_limit_across_repeated_cabac_switches() {
        let mut encoder = super::create_encoder(1_000, 60, LatencyMode::Balanced).unwrap();
        let mut frame = super::I420Frame::new(64, 64).unwrap();
        frame.read_rgba(&[128; 64 * 64 * 4]).unwrap();
        encoder.encode(&frame).unwrap();
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let mut initial_slice_limit = None;
        for switch in 0..128 {
            let enabled = switch % 2 == 0;
            super::set_openh264_cabac(&mut encoder, enabled).unwrap();
            let access_unit = encoder.encode(&frame).unwrap().to_vec();
            assert_eq!(h264_pps_entropy_coding_enabled(&access_unit), Some(enabled));
            assert!(decoder.decode(&access_unit).unwrap().is_some());
            let mut params = openh264_sys2::SEncParamExt::default();
            // SAFETY: GetOption synchronously writes the matching initialized parameter structure.
            let result = unsafe {
                encoder.raw_api().get_option(
                    openh264_sys2::ENCODER_OPTION_SVC_ENCODE_PARAM_EXT,
                    std::ptr::from_mut(&mut params).cast(),
                )
            };
            assert_eq!(result, 0);
            let slice_limit = params.sSpatialLayers[0]
                .sSliceArgument
                .uiSliceSizeConstraint;
            assert_eq!(*initial_slice_limit.get_or_insert(slice_limit), slice_limit);
            assert_eq!(params.uiMaxNalSize, 2_048);
        }
    }

    #[test]
    fn software_encoder_keeps_working_after_cabac_reinitialization_fails() {
        let mut encoder = SoftwareEncoder::new(1_000, 60, LatencyMode::Balanced, true).unwrap();
        let image = crate::display::RgbaImage::from_pixel(
            64,
            64,
            crate::display::Rgba([64, 128, 192, 255]),
        );
        let view = super::RgbaFrame::from_raw(64, 64, image.as_raw()).unwrap();
        encoder.encode(&view).unwrap();
        let mut params = openh264_sys2::SEncParamExt::default();
        // SAFETY: GetOption synchronously writes the matching initialized parameter structure.
        let result = unsafe {
            encoder.encoder.raw_api().get_option(
                openh264_sys2::ENCODER_OPTION_SVC_ENCODE_PARAM_EXT,
                std::ptr::from_mut(&mut params).cast(),
            )
        };
        assert_eq!(result, 0);
        params.iEntropyCodingModeFlag = 1;
        params.sSpatialLayers[0].uiProfileIdc = openh264_sys2::PRO_MAIN;
        // Native validation accepts 410, subtracts 20, then destroys the context to
        // reinitialize it. The second validation rejects the remaining 390 bytes.
        params.sSpatialLayers[0]
            .sSliceArgument
            .uiSliceSizeConstraint = 410;
        assert!(super::replace_openh264_params(&mut encoder.encoder, params).is_err());
        encoder.set_bitrate(1_500).unwrap();
        encoder.force_keyframe();
        let access_unit = encoder.encode(&view).unwrap().bytes;
        assert_eq!(h264_sps_profile(&access_unit), Some(66));
        assert_eq!(h264_pps_entropy_coding_enabled(&access_unit), Some(false));
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        assert!(decoder.decode(&access_unit).unwrap().is_some());
        assert!(super::encoder_statistics(&mut encoder.encoder).is_ok());
        super::set_openh264_cabac(&mut encoder.encoder, true).unwrap();
        let access_unit = encoder.encode(&view).unwrap().bytes;
        assert_eq!(h264_pps_entropy_coding_enabled(&access_unit), Some(true));
        assert!(decoder.decode(&access_unit).unwrap().is_some());
    }

    #[test]
    fn software_encoder_promotes_cabac_after_a_sparse_low_cost_window() {
        let mut encoder = SoftwareEncoder::new(4_000, 60, LatencyMode::Balanced, true).unwrap();
        encoder.cabac_encode_time_override_ns = Some(1_000_000);
        let mut image = RgbaImage::new(256, 128);
        let mut seed = 1_u32;
        for pixel in image.pixels_mut() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *pixel = Rgba([
                (seed >> 24) as u8,
                (seed >> 16) as u8,
                (seed >> 8) as u8,
                255,
            ]);
        }
        for frame_index in 0..33_u32 {
            if frame_index > 0 {
                // A small moving block is enough motion to produce delta frames while
                // remaining far below the sparse-content bit-density threshold.
                for y in 0..16 {
                    for x in 0..16 {
                        image.put_pixel(x, y, Rgba([frame_index as u8, x as u8, y as u8, 255]));
                    }
                }
            }
            let view =
                super::RgbaFrame::from_raw(image.width(), image.height(), image.as_raw()).unwrap();
            encoder.encode(&view).unwrap();
        }
        let mut params = openh264_sys2::SEncParamExt::default();
        // SAFETY: GetOption synchronously writes the matching initialized parameter structure.
        let result = unsafe {
            encoder.encoder.raw_api().get_option(
                openh264_sys2::ENCODER_OPTION_SVC_ENCODE_PARAM_EXT,
                std::ptr::from_mut(&mut params).cast(),
            )
        };
        assert_eq!(result, 0);
        assert_eq!(params.iEntropyCodingModeFlag, 1);
        assert_eq!(
            params.sSpatialLayers[0].uiProfileIdc,
            openh264_sys2::PRO_MAIN
        );
    }

    #[test]
    fn software_encoder_signals_the_limited_bt601_matrix_of_its_srgb_input() {
        for mode in [
            LatencyMode::Responsiveness,
            LatencyMode::Balanced,
            LatencyMode::Quality,
        ] {
            let mut encoder = super::create_encoder(4_000, 60, mode).unwrap();
            let mut frame = super::I420Frame::new(16, 16).unwrap();
            frame.read_rgba(&[128; 16 * 16 * 4]).unwrap();
            encoder.encode(&frame).unwrap();
            let mut params = openh264_sys2::SEncParamExt::default();
            // SAFETY: GetOption synchronously writes the matching initialized parameter structure.
            let result = unsafe {
                encoder.raw_api().get_option(
                    openh264_sys2::ENCODER_OPTION_SVC_ENCODE_PARAM_EXT,
                    std::ptr::from_mut(&mut params).cast(),
                )
            };
            assert_eq!(result, 0);
            // Responsiveness floors QP at 26 to stop paying for invisible quality on
            // easy scenes; the fidelity modes keep the full range.
            let expected_min_qp = match mode {
                LatencyMode::Responsiveness => 26,
                _ => 14,
            };
            assert_eq!((params.iMinQp, params.iMaxQp), (expected_min_qp, 51));
            assert_eq!(params.iRCMode, openh264_sys2::RC_BITRATE_MODE);
            assert_eq!(params.iUsageType, openh264_sys2::CAMERA_VIDEO_REAL_TIME);
            let layer = &params.sSpatialLayers[0];
            assert!(layer.bVideoSignalTypePresent);
            assert!(layer.bColorDescriptionPresent);
            assert!(!layer.bFullRange);
            assert_eq!(layer.uiColorPrimaries, 1);
            assert_eq!(layer.uiTransferCharacteristics, 13);
            assert_eq!(layer.uiColorMatrix, 6);
        }
    }

    #[test]
    fn converts_avcc_access_units_and_parameter_sets_to_annex_b() {
        let avcc = [0, 0, 0, 3, 0x65, 1, 2, 0, 0, 0, 2, 0x41, 3];
        let annex_b = avcc_to_annex_b(&avcc, 4, &[&[0x67, 4], &[0x68, 5]]).unwrap();
        assert_eq!(
            annex_b,
            [
                0, 0, 0, 1, 0x67, 4, 0, 0, 0, 1, 0x68, 5, 0, 0, 0, 1, 0x65, 1, 2, 0, 0, 0, 1, 0x41,
                3,
            ]
        );
    }

    #[test]
    fn rejects_truncated_or_empty_avcc_nals() {
        assert!(avcc_to_annex_b(&[0, 0, 0], 4, &[]).is_err());
        assert!(avcc_to_annex_b(&[0, 0, 0, 0], 4, &[]).is_err());
        assert!(avcc_to_annex_b(&[0, 0, 0, 4, 0x65], 4, &[]).is_err());
        assert!(avcc_to_annex_b(&[1, 0x65], 0, &[]).is_err());
    }

    #[test]
    fn indexes_annex_b_parameter_sets_and_frames() {
        let types =
            annex_b_nal_types(&[0, 0, 0, 1, 0x67, 4, 0, 0, 1, 0x68, 5, 0, 0, 0, 1, 0x65, 6])
                .unwrap();
        assert_eq!(types, [7, 8, 5]);
        assert!(annex_b_nal_types(&[0, 0, 0, 2, 0x65]).is_err());
        assert!(annex_b_nal_types(&[0, 0, 0, 1]).is_err());
    }

    fn encoded_test_frame(keyframe: bool, tag: u8) -> EncodedFrame {
        let bytes = if keyframe {
            vec![
                0, 0, 0, 1, 0x67, tag, 0, 0, 0, 1, 0x68, tag, 0, 0, 0, 1, 0x65, tag,
            ]
        } else {
            vec![0, 0, 0, 1, 0x41, tag]
        };
        EncodedFrame {
            bytes,
            width: 16,
            height: 16,
        }
    }

    proptest! {
        #[test]
        fn encoded_slot_never_lets_a_delta_evict_an_unsent_recovery_keyframe(
            operations in proptest::collection::vec(any::<bool>(), 0..64),
        ) {
            let slot = EncodedFrameSlot::with_codec(VideoCodec::H264);
            for (index, keyframe) in operations.iter().enumerate() {
                prop_assert!(slot.replace(encoded_test_frame(*keyframe, index as u8)));
            }
            let current = slot.frame.lock().unwrap().take();
            prop_assert_eq!(current.is_some(), !operations.is_empty());
            if let Some(frame) = current {
                prop_assert_eq!(
                    crate::codec::is_keyframe(VideoCodec::H264, &frame.frame.bytes),
                    operations.iter().any(|keyframe| *keyframe)
                );
            }
        }

        #[test]
        fn reference_recovery_suppresses_deltas_until_a_clean_keyframe(
            operations in proptest::collection::vec((any::<bool>(), 0_u16..4), 1..64),
        ) {
            let (requests, generation) = tokio::sync::watch::channel(0_u64);
            let mut recovery = ReferenceRecovery {
                codec: VideoCodec::H264,
                pending: false,
            };
            for (index, (keyframe, dropped)) in operations.iter().enumerate() {
                let frame = encoded_test_frame(*keyframe, index as u8);
                let was_pending = recovery.pending;
                let before_generation = *generation.borrow();
                let admitted = recovery.admit(&frame.bytes, *dropped, &requests);
                let expected_generation = if *dropped > 0 {
                    before_generation + 1
                } else {
                    before_generation
                };
                prop_assert_eq!(*generation.borrow(), expected_generation);
                prop_assert_eq!(admitted, *keyframe || (!was_pending && *dropped == 0));
                let expected_pending = if was_pending {
                    if *keyframe { *dropped > 0 } else { true }
                } else {
                    *dropped > 0
                };
                prop_assert_eq!(recovery.pending, expected_pending);
            }
        }
    }
}
