use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use apple_cf::cf::{CFArray, CFNumber};
use apple_cf::iosurface::IOSurface;
use objc2_core_video::{
    CVAttachmentMode, CVBuffer, kCVImageBufferColorPrimaries_ITU_R_709_2,
    kCVImageBufferColorPrimariesKey, kCVImageBufferTransferFunction_sRGB,
    kCVImageBufferTransferFunctionKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2,
    kCVImageBufferYCbCrMatrixKey,
};
use videotoolbox::ffi;
use videotoolbox::session::Codec;

use crate::codec::VideoCodec;
use crate::config::LatencyMode;
use crate::media::{EncodedFrame, FrameEncoder, PixelFormat, avcc_to_annex_b};

const BGRA: u32 = u32::from_be_bytes(*b"BGRA");
const PTS_TIMESCALE: i32 = 1_000_000_000;
const MAX_KEYFRAME_MISSES: u8 = 3;

struct PresentationClock {
    started: Instant,
    last: Option<i64>,
}

impl PresentationClock {
    fn new(started: Instant) -> Self {
        Self {
            started,
            last: None,
        }
    }

    fn timestamp(&mut self, now: Instant) -> (i64, i32) {
        // Frame count cannot represent idle gaps or changes in capture pacing. With
        // reordering disabled, these timestamps also clock the data-rate window.
        let elapsed = now
            .duration_since(self.started)
            .as_nanos()
            .min(i64::MAX as u128) as i64;
        let value = self
            .last
            .map_or(elapsed, |last| elapsed.max(last.saturating_add(1)));
        self.last = Some(value);
        (value, PTS_TIMESCALE)
    }
}

#[derive(Default)]
struct KeyframeRecovery {
    pending: bool,
    misses: u8,
}

impl KeyframeRecovery {
    fn request(&mut self) {
        // Repeated requests must not reset the fallback budget.
        self.pending = true;
    }

    fn session_restarted(&mut self) {
        self.pending = true;
        self.misses = 0;
    }

    fn needs_restart(&self) -> bool {
        self.pending && self.misses >= MAX_KEYFRAME_MISSES
    }

    fn output(&mut self, codec: VideoCodec, encoded: VtEncoded) -> Result<Vec<u8>> {
        if self.pending {
            self.misses = self.misses.saturating_add(1);
        }
        if encoded.data.is_empty() {
            return Ok(Vec::new());
        }
        let keyframe = encoded.keyframe;
        let nal_length_size = encoded.nal_length_size;
        let bytes = if !keyframe && nal_length_size == 4 {
            avcc4_to_annex_b_in_place(encoded.data)?
        } else {
            let parameter_refs = if keyframe {
                encoded
                    .parameter_sets
                    .iter()
                    .map(Vec::as_slice)
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            avcc_to_annex_b(&encoded.data, nal_length_size, &parameter_refs)?
        };
        if keyframe {
            crate::codec::validate_initial_access_unit(codec, &bytes)?;
            self.pending = false;
            self.misses = 0;
        }
        Ok(bytes)
    }
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        description: *mut c_void,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> i32;
    fn CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
        description: *mut c_void,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> i32;
}

pub struct MacOsEncoder {
    session: Option<VtSession>,
    surface: Option<IOSurface>,
    dimensions: (u32, u32),
    codec: VideoCodec,
    h264_high: bool,
    bitrate_kbps: u32,
    max_fps: u16,
    latency_mode: LatencyMode,
    clock: PresentationClock,
    restart_session: bool,
    keyframe: KeyframeRecovery,
    surface_valid: bool,
}

impl MacOsEncoder {
    pub fn with_codec(
        codec: VideoCodec,
        h264_high: bool,
        bitrate_kbps: u32,
        max_fps: u16,
        latency_mode: LatencyMode,
        dimensions: (u32, u32),
    ) -> Result<Self> {
        ensure!(
            matches!(codec, VideoCodec::H264 | VideoCodec::Hevc),
            "VideoToolbox backend only encodes H.264 and HEVC"
        );
        let mut encoder = Self {
            session: None,
            surface: None,
            dimensions: (0, 0),
            codec,
            h264_high,
            bitrate_kbps,
            max_fps,
            latency_mode,
            clock: PresentationClock::new(Instant::now()),
            restart_session: true,
            keyframe: KeyframeRecovery::default(),
            surface_valid: false,
        };
        encoder.recreate_session(dimensions)?;
        Ok(encoder)
    }

    fn recreate_session(&mut self, (width, height): (u32, u32)) -> Result<()> {
        // Release the old session before asking for another hardware encoder slot.
        self.session.take();
        self.session = Some(VtSession::create(
            width,
            height,
            self.codec,
            self.h264_high,
            self.bitrate_kbps,
            self.max_fps,
            self.latency_mode,
        )?);
        if self.dimensions != (width, height) || self.surface.is_none() {
            self.surface = Some(
                IOSurface::create(width as usize, height as usize, BGRA, 4)
                    .context("cannot allocate VideoToolbox IOSurface")?,
            );
        }
        self.dimensions = (width, height);
        self.surface_valid = false;
        self.keyframe.session_restarted();
        self.restart_session = false;
        Ok(())
    }

    fn encode_pixels(
        &mut self,
        image: &crate::media::RgbaFrame<'_>,
        format: PixelFormat,
        constant_mb: Option<&[u8]>,
    ) -> Result<EncodedFrame> {
        let dimensions = image.dimensions();
        if dimensions.0 == 0
            || dimensions.1 == 0
            || !dimensions.0.is_multiple_of(2)
            || !dimensions.1.is_multiple_of(2)
        {
            bail!("VideoToolbox input dimensions must be non-zero and even");
        }
        if self.restart_session || self.dimensions != dimensions {
            self.recreate_session(dimensions)?;
        }
        let surface = self
            .surface
            .clone()
            .context("VideoToolbox surface is unavailable")?;
        let sparse = constant_mb.filter(|map| self.surface_valid && sparse_constant_mb(map));
        copy_pixels_to_bgra_surface(image, format, &surface, sparse)?;
        self.surface_valid = true;
        let pixel_buffer = wrap_iosurface(&surface)?;
        let result = self.encode_pixel_buffer(pixel_buffer, dimensions);
        // SAFETY: the pixel buffer was created by CVPixelBufferCreateWithIOSurface.
        unsafe { ffi::CFRelease(pixel_buffer.cast()) };
        result
    }

    fn encode_pixel_buffer(
        &mut self,
        pixel_buffer: ffi::CVPixelBufferRef,
        dimensions: (u32, u32),
    ) -> Result<EncodedFrame> {
        if dimensions.0 == 0
            || dimensions.1 == 0
            || !dimensions.0.is_multiple_of(2)
            || !dimensions.1.is_multiple_of(2)
        {
            bail!("VideoToolbox input dimensions must be non-zero and even");
        }
        if self.restart_session || self.dimensions != dimensions {
            self.recreate_session(dimensions)?;
        }
        let force_keyframe = self.keyframe.pending;
        let presentation_time = self.clock.timestamp(Instant::now());
        let encoded = match self
            .session
            .as_ref()
            .context("VideoToolbox session is unavailable")?
            .encode_pixel_buffer(pixel_buffer, presentation_time, force_keyframe)
        {
            Ok(encoded) => encoded,
            Err(error) if force_keyframe => {
                // Very old or non-hardware encoder implementations can reject per-frame
                // keyframe options. Restarting preserves recovery semantics for them.
                tracing::debug!(%error, "per-frame VideoToolbox keyframe failed; recreating session");
                self.recreate_session(dimensions)?;
                let presentation_time = self.clock.timestamp(Instant::now());
                self.session
                    .as_ref()
                    .context("VideoToolbox session is unavailable")?
                    .encode_pixel_buffer(pixel_buffer, presentation_time, false)
                    .map_err(|restart_error| {
                        restart_error
                            .context("VideoToolbox encode failed after keyframe session restart")
                    })?
            }
            Err(error) => return Err(error.context("VideoToolbox encode failed")),
        };
        let bytes = self.keyframe.output(self.codec, encoded);
        // VideoToolbox can accept ForceKeyFrame yet drop the frame or emit a delta.
        // Keep requesting recovery, then start a fresh GOP after a bounded retry.
        self.restart_session |= self.keyframe.needs_restart();
        Ok(EncodedFrame {
            bytes: bytes?,
            width: dimensions.0,
            height: dimensions.1,
        })
    }
}

impl FrameEncoder for MacOsEncoder {
    fn force_keyframe(&mut self) {
        self.keyframe.request();
    }

    fn set_bitrate(&mut self, target_kbps: u32) -> Result<()> {
        self.bitrate_kbps = target_kbps;
        let Some(session) = self.session.as_ref() else {
            self.restart_session = true;
            return Ok(());
        };
        if session.set_bitrate(target_kbps).is_err() {
            self.restart_session = true;
        }
        Ok(())
    }

    fn encode(&mut self, image: &crate::media::RgbaFrame<'_>) -> Result<EncodedFrame> {
        self.encode_pixels(image, PixelFormat::Rgba, None)
    }

    fn encode_format(
        &mut self,
        image: &crate::media::RgbaFrame<'_>,
        format: PixelFormat,
    ) -> Result<EncodedFrame> {
        self.encode_pixels(image, format, None)
    }

    fn encode_format_with_constant_mb(
        &mut self,
        image: &crate::media::RgbaFrame<'_>,
        format: PixelFormat,
        constant_mb: Option<&[u8]>,
    ) -> Result<EncodedFrame> {
        self.encode_pixels(image, format, constant_mb)
    }

    fn encode_native_macos(
        &mut self,
        frame: &crate::media::NativeVideoFrame,
    ) -> Result<Option<EncodedFrame>> {
        // Direct submission does not update the reusable BGRA CPU-input surface. Force
        // the next CPU fallback to perform a full upload instead of applying only the
        // damage accumulated since that fallback surface was last written.
        self.surface_valid = false;
        Ok(Some(self.encode_pixel_buffer(
            frame.vt_pixel_buffer(),
            frame.dimensions(),
        )?))
    }
}

struct VtEncoded {
    data: Vec<u8>,
    parameter_sets: Vec<Vec<u8>>,
    nal_length_size: usize,
    keyframe: bool,
}

struct EncoderState {
    codec: VideoCodec,
    out_tx: Mutex<mpsc::Sender<Result<VtEncoded, String>>>,
}

struct VtSession {
    session: ffi::VTCompressionSessionRef,
    callback_ref_con: *mut c_void,
    codec: VideoCodec,
    out_rx: mpsc::Receiver<Result<VtEncoded, String>>,
}

// SAFETY: VideoToolbox compression sessions are thread-safe for client use, and this
// implementation submits frames from one encoder caller while Apple's callback only sends
// copied results through a thread-safe channel.
unsafe impl Send for VtSession {}

impl VtSession {
    fn create(
        width: u32,
        height: u32,
        codec: VideoCodec,
        h264_high: bool,
        bitrate_kbps: u32,
        max_fps: u16,
        latency_mode: LatencyMode,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(EncoderState {
            codec,
            out_tx: Mutex::new(tx),
        });
        let callback_ref_con = Arc::into_raw(state).cast::<c_void>().cast_mut();
        let encoder_spec = encoder_specification();
        if encoder_spec.is_null() {
            // SAFETY: this is the Arc allocation created above and not yet shared with VideoToolbox.
            unsafe { drop(Arc::from_raw(callback_ref_con.cast::<EncoderState>())) };
            bail!("cannot allocate VideoToolbox encoder specification");
        }
        let mut session: ffi::VTCompressionSessionRef = ptr::null_mut();
        // SAFETY: all pointers are valid for this call, the callback has the exact C signature,
        // and `callback_ref_con` is an Arc allocation kept alive for the session lifetime.
        let status = unsafe {
            ffi::VTCompressionSessionCreate(
                ffi::kCFAllocatorDefault,
                width as i32,
                height as i32,
                vt_codec(codec).as_cm_codec_type(),
                encoder_spec,
                ptr::null(),
                ffi::kCFAllocatorDefault,
                Some(encode_callback),
                callback_ref_con,
                &mut session,
            )
        };
        // SAFETY: the dictionary was created above and VideoToolbox copies session creation input.
        unsafe { ffi::CFRelease(encoder_spec.cast()) };
        if status != 0 || session.is_null() {
            // SAFETY: this is the Arc passed above; creation failed before VideoToolbox could own it.
            unsafe { drop(Arc::from_raw(callback_ref_con.cast::<EncoderState>())) };
            bail!("cannot create VideoToolbox compression session ({status})");
        }
        let session = Self {
            session,
            callback_ref_con,
            codec,
            out_rx: rx,
        };
        session.configure(bitrate_kbps, max_fps, latency_mode, codec, h264_high)?;
        // SAFETY: this is a valid compression session created above.
        let status = unsafe { ffi::VTCompressionSessionPrepareToEncodeFrames(session.session) };
        if status != 0 {
            bail!("cannot prepare VideoToolbox compression session ({status})");
        }
        // Encoder creation required hardware acceleration, so a live session is hardware-backed.
        Ok(session)
    }

    fn configure(
        &self,
        bitrate_kbps: u32,
        max_fps: u16,
        latency_mode: LatencyMode,
        codec: VideoCodec,
        h264_high: bool,
    ) -> Result<()> {
        self.set_bool(unsafe { ffi::kVTCompressionPropertyKey_RealTime }, true)?;
        self.set_bool(
            unsafe { ffi::kVTCompressionPropertyKey_AllowFrameReordering },
            false,
        )?;
        // Frame reordering is already disabled; keeping the encoder's output
        // delay at zero prevents a rate-control lookahead buffer from adding
        // capture-to-bitstream latency. Older encoder plug-ins can reject this
        // newer property, so retain realtime encoding without it there.
        if let Err(err) = self.set_number(
            unsafe { ffi::kVTCompressionPropertyKey_MaxFrameDelayCount },
            0.0,
        ) {
            tracing::debug!(%err, "VideoToolbox did not accept MaxFrameDelayCount=0");
        }

        self.set_number(
            unsafe { ffi::kVTCompressionPropertyKey_AverageBitRate },
            rate_control_bitrate(codec, bitrate_kbps) * 1_000.0,
        )?;
        self.set_number(
            unsafe { ffi::kVTCompressionPropertyKey_ExpectedFrameRate },
            f64::from(max_fps),
        )?;
        self.set_number(
            unsafe { ffi::kVTCompressionPropertyKey_MaxKeyFrameInterval },
            f64::from(i32::MAX),
        )?;
        // Speed-first encoding measurably increased wire bytes in the production-path
        // benchmark without improving p50/p99 encode time on Apple Silicon.
        self.set_bool(
            unsafe { ffi::kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality },
            false,
        )?;
        let quality = match latency_mode {
            LatencyMode::Responsiveness => 0.45,
            LatencyMode::Balanced => 0.65,
            LatencyMode::Quality => 0.85,
        };
        self.set_number(unsafe { ffi::kVTCompressionPropertyKey_Quality }, quality)?;
        let window_seconds = data_rate_window_seconds();
        let window_bytes =
            CFNumber::from_f64(rate_control_bitrate(codec, bitrate_kbps) * 125.0 * window_seconds);
        let seconds = CFNumber::from_f64(window_seconds);
        let limits = CFArray::from_values(&[&window_bytes, &seconds]);
        // SAFETY: key and CFArray value are valid for this call.
        unsafe {
            self.set_property(
                ffi::kVTCompressionPropertyKey_DataRateLimits,
                limits.as_ptr().cast(),
            )
        }?;
        // ScreenCaptureKit supplies nonlinear sRGB pixels. sRGB uses BT.709 primaries
        // but a different transfer function. Use BT.709 for the RGB-to-YCbCr matrix.
        // SAFETY: all keys and CVImageBuffer constants are process-lifetime CFStrings.
        unsafe {
            self.set_property(
                ffi::kVTCompressionPropertyKey_ColorPrimaries,
                ptr::from_ref(kCVImageBufferColorPrimaries_ITU_R_709_2).cast(),
            )?;
            self.set_property(
                ffi::kVTCompressionPropertyKey_TransferFunction,
                ptr::from_ref(kCVImageBufferTransferFunction_sRGB).cast(),
            )?;
            self.set_property(
                ffi::kVTCompressionPropertyKey_YCbCrMatrix,
                ptr::from_ref(kCVImageBufferYCbCrMatrix_ITU_R_709_2).cast(),
            )?;
        }
        if codec == VideoCodec::H264
            && let Err(err) =
                self.set_bool(unsafe { ffi::kVTCompressionPropertyKey_EnableLTR }, false)
        {
            tracing::debug!(%err, "VideoToolbox did not accept EnableLTR=false");
        }
        let profile = match codec {
            VideoCodec::H264 if h264_high => unsafe {
                ffi::kVTProfileLevel_H264_ConstrainedHigh_AutoLevel
            },
            VideoCodec::H264 => unsafe { ffi::kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel },
            VideoCodec::Hevc => unsafe { ffi::kVTProfileLevel_HEVC_Main_AutoLevel },
            VideoCodec::Av1 => unreachable!(),
        };
        // SAFETY: the profile constant is a process-lifetime CFString accepted by VideoToolbox.
        unsafe { self.set_property(ffi::kVTCompressionPropertyKey_ProfileLevel, profile.cast()) }
    }

    fn encode_pixel_buffer(
        &self,
        pixel_buffer: ffi::CVPixelBufferRef,
        presentation_time: (i64, i32),
        force_keyframe: bool,
    ) -> Result<VtEncoded> {
        let pts = ffi::CMTime::new(presentation_time.0, presentation_time.1);
        // The next captured frame may arrive after an idle gap or a pacing change.
        // Its duration is unknown at submission time.
        let duration = ffi::CMTime::INVALID;
        let options = force_keyframe.then(keyframe_options).flatten();
        if force_keyframe && options.is_none() {
            bail!("cannot allocate VideoToolbox keyframe options");
        }
        // SAFETY: the session, pixel buffer and optional frame-options dictionary are valid
        // for this call; the dictionary stays alive until encoding completion below. The
        // caller keeps the pixel buffer alive until this synchronous encode returns.
        let status = unsafe {
            ffi::VTCompressionSessionEncodeFrame(
                self.session,
                pixel_buffer,
                pts,
                duration,
                options.unwrap_or(ptr::null()),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if status != 0 {
            if let Some(options) = options {
                // SAFETY: created in keyframe_options and still owned here.
                unsafe { ffi::CFRelease(options.cast()) };
            }
            bail!("VideoToolbox rejected an encode frame ({status})");
        }
        // CompleteFrames blocks until pending callbacks finish. Keep this synchronous
        // so the caller can reuse the IOSurface after return. It has no timeout.
        // SAFETY: this is a live compression session; invalid timestamp means all pending frames.
        let complete_status =
            unsafe { ffi::VTCompressionSessionCompleteFrames(self.session, ffi::CMTime::INVALID) };
        if let Some(options) = options {
            // SAFETY: created in keyframe_options and still owned here.
            unsafe { ffi::CFRelease(options.cast()) };
        }
        if complete_status != 0 {
            bail!("VideoToolbox could not complete frames ({complete_status})");
        }
        // Completion already ran the callback. A missing result is an error, not
        // something another channel wait can recover from or put a deadline on.
        self.out_rx
            .try_recv()
            .context("VideoToolbox completed encoding without a callback result")?
            .map_err(anyhow::Error::msg)
    }

    fn set_bitrate(&self, target_kbps: u32) -> Result<()> {
        self.set_number(
            unsafe { ffi::kVTCompressionPropertyKey_AverageBitRate },
            rate_control_bitrate(self.codec, target_kbps) * 1_000.0,
        )?;
        let window_seconds = data_rate_window_seconds();
        let window_bytes = CFNumber::from_f64(
            rate_control_bitrate(self.codec, target_kbps) * 125.0 * window_seconds,
        );
        let seconds = CFNumber::from_f64(window_seconds);
        let limits = CFArray::from_values(&[&window_bytes, &seconds]);
        // SAFETY: key and CFArray value are valid for this call.
        unsafe {
            self.set_property(
                ffi::kVTCompressionPropertyKey_DataRateLimits,
                limits.as_ptr().cast(),
            )
        }
    }

    fn set_bool(&self, key: ffi::CFStringRef, value: bool) -> Result<()> {
        let value = unsafe {
            if value {
                ffi::kCFBooleanTrue
            } else {
                ffi::kCFBooleanFalse
            }
        };
        // SAFETY: key and value are process-lifetime CoreFoundation objects.
        unsafe { self.set_property(key, value.cast()) }
    }

    fn set_number(&self, key: ffi::CFStringRef, value: f64) -> Result<()> {
        let number = CFNumber::from_f64(value);
        // SAFETY: key and number are valid CoreFoundation objects for this call.
        unsafe { self.set_property(key, number.as_ptr().cast()) }
    }

    /// # Safety
    /// `key` and `value` must be valid CoreFoundation objects accepted by this compression session.
    unsafe fn set_property(&self, key: ffi::CFStringRef, value: ffi::CFTypeRef) -> Result<()> {
        // SAFETY: upheld by the caller.
        let status = unsafe { ffi::VTSessionSetProperty(self.session, key, value) };
        if status != 0 {
            bail!(
                "VideoToolbox rejected encoder property {} ({status})",
                cf_string_description(key)
            );
        }
        Ok(())
    }
}

impl Drop for VtSession {
    fn drop(&mut self) {
        if !self.session.is_null() {
            // SAFETY: this session is still owned here. Invalidate then release it once.
            unsafe {
                ffi::VTCompressionSessionInvalidate(self.session);
                ffi::CFRelease(self.session.cast());
                drop(Arc::from_raw(self.callback_ref_con.cast::<EncoderState>()));
            }
        }
    }
}

fn cf_string_description(string: ffi::CFStringRef) -> String {
    let mut bytes = [0_i8; 256];
    // SAFETY: string is a framework-owned CFString and bytes is a valid 256-byte buffer.
    let ok = unsafe {
        ffi::CFStringGetCString(
            string,
            bytes.as_mut_ptr(),
            bytes.len() as isize,
            ffi::kCFStringEncodingUTF8,
        )
    };
    if ok {
        // SAFETY: CFStringGetCString NUL-terminates on success.
        unsafe { std::ffi::CStr::from_ptr(bytes.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    } else {
        format!("{string:?}")
    }
}

fn vt_codec(codec: VideoCodec) -> Codec {
    match codec {
        VideoCodec::H264 => Codec::H264,
        VideoCodec::Hevc => Codec::HEVC,
        VideoCodec::Av1 => unreachable!(),
    }
}

fn cf_dictionary(pairs: &[(ffi::CFStringRef, ffi::CFTypeRef)]) -> ffi::CFMutableDictionaryRef {
    // SAFETY: Apple's callbacks constants are process-lifetime structs. The binding exposes
    // them as opaque statics, so their addresses are the pointer values expected by CF.
    let dictionary = unsafe {
        ffi::CFDictionaryCreateMutable(
            ffi::kCFAllocatorDefault,
            pairs.len() as isize,
            (&raw const ffi::kCFTypeDictionaryKeyCallBacks).cast::<c_void>(),
            (&raw const ffi::kCFTypeDictionaryValueCallBacks).cast::<c_void>(),
        )
    };
    if dictionary.is_null() {
        return ptr::null_mut();
    }
    for (key, value) in pairs {
        // SAFETY: dictionary is valid and both objects outlive this insertion; CF retains them.
        unsafe {
            ffi::CFDictionarySetValue(
                dictionary,
                key.cast::<c_void>(),
                value.cast::<c_void>().cast_mut(),
            )
        };
    }
    dictionary
}

fn cf_boolean(value: bool) -> ffi::CFTypeRef {
    unsafe {
        if value {
            ffi::kCFBooleanTrue
        } else {
            ffi::kCFBooleanFalse
        }
    }
    .cast()
}

fn rate_control_bitrate(codec: VideoCodec, target_kbps: u32) -> f64 {
    // VideoToolbox's HEVC encoder has substantial quality headroom over H.264 at
    // the same numeric target in bandwidth-constrained operation. Give HEVC a
    // reduced rate-control target so part of that efficiency becomes bandwidth savings.
    const HEVC_RATE_CONTROL_SCALE: f64 = 0.7;
    let scale = if codec == VideoCodec::Hevc {
        HEVC_RATE_CONTROL_SCALE
    } else {
        1.0
    };
    f64::from(target_kbps) * scale
}

fn data_rate_window_seconds() -> f64 {
    // A one-second hard window prevents the large bitrate overshoot otherwise permitted
    // around keyframes and scene changes. At low bitrates this intentionally drops some
    // frames during a downward bitrate transition rather than exceeding the network cap.
    1.0
}

fn encoder_specification() -> ffi::CFDictionaryRef {
    let require_hardware = cf_boolean(true);
    cf_dictionary(&[(
        unsafe { ffi::kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder },
        require_hardware,
    )])
    .cast()
}

fn keyframe_options() -> Option<ffi::CFDictionaryRef> {
    let dictionary = cf_dictionary(&[(
        unsafe { ffi::kVTEncodeFrameOptionKey_ForceKeyFrame },
        cf_boolean(true),
    )]);
    (!dictionary.is_null()).then(|| dictionary.cast_const().cast())
}

fn wrap_iosurface(surface: &IOSurface) -> Result<ffi::CVPixelBufferRef> {
    let mut pixel_buffer: ffi::CVPixelBufferRef = ptr::null_mut();
    // SAFETY: both pointers are valid for this CoreVideo call and the IOSurface outlives the
    // created pixel buffer because encoding completes synchronously before this function's caller returns.
    let status = unsafe {
        ffi::CVPixelBufferCreateWithIOSurface(
            ffi::kCFAllocatorDefault,
            surface.as_ptr().cast::<c_void>(),
            ptr::null(),
            &mut pixel_buffer,
        )
    };
    if status != 0 || pixel_buffer.is_null() {
        bail!("cannot wrap VideoToolbox IOSurface ({status})");
    }
    // Raw BGRA bytes carry no color metadata from ScreenCaptureKit. Describe the
    // input as sRGB as well as tagging the compressed output, so VideoToolbox's
    // conversion uses the same primaries, transfer function and YCbCr matrix.
    // SAFETY: CVPixelBuffer is a CVBuffer. The new buffer is valid and all keys
    // and values are process-lifetime CFStrings of the types CoreVideo expects.
    unsafe {
        let buffer = &*pixel_buffer.cast::<CVBuffer>();
        for (key, value) in [
            (
                kCVImageBufferColorPrimariesKey,
                kCVImageBufferColorPrimaries_ITU_R_709_2,
            ),
            (
                kCVImageBufferTransferFunctionKey,
                kCVImageBufferTransferFunction_sRGB,
            ),
            (
                kCVImageBufferYCbCrMatrixKey,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            ),
        ] {
            buffer.set_attachment(key, value, CVAttachmentMode::ShouldPropagate);
        }
    }
    Ok(pixel_buffer)
}

unsafe extern "C" fn encode_callback(
    output_callback_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: ffi::OSStatus,
    _info_flags: ffi::VTEncodeInfoFlags,
    sample_buffer: ffi::CMSampleBufferRef,
) {
    let result = std::panic::catch_unwind(|| {
        if output_callback_ref_con.is_null() {
            return;
        }
        // Borrow the Arc without consuming the session-owned reference.
        let state_ptr = output_callback_ref_con.cast::<EncoderState>();
        let state = unsafe { Arc::from_raw(state_ptr) };
        let state_clone = state.clone();
        std::mem::forget(state);

        let result = if status != 0 {
            Err(format!("VideoToolbox encoder callback failed ({status})"))
        } else if sample_buffer.is_null() {
            Ok(VtEncoded {
                data: Vec::new(),
                parameter_sets: Vec::new(),
                nal_length_size: 4,
                keyframe: false,
            })
        } else {
            copy_encoded_sample(sample_buffer, state_clone.codec)
        };
        if let Ok(tx) = state_clone.out_tx.lock() {
            let _ = tx.send(result);
        }
    });
    if result.is_err() {
        // Rust panics cannot cross this C boundary. There is no safe way to recover the
        // callback payload here; the synchronous encoder caller will find no result after completion.
    }
}

fn copy_encoded_sample(
    sample_buffer: ffi::CMSampleBufferRef,
    codec: VideoCodec,
) -> Result<VtEncoded, String> {
    // SAFETY: VideoToolbox owns this sample for the duration of the callback.
    let block_buffer = unsafe { ffi::CMSampleBufferGetDataBuffer(sample_buffer) };
    if block_buffer.is_null() {
        return Err("VideoToolbox sample has no compressed data buffer".into());
    }
    // SAFETY: block_buffer is valid for the callback duration.
    let len = unsafe { ffi::CMBlockBufferGetDataLength(block_buffer) };
    if len == 0 || len > 128 * 1024 * 1024 {
        return Err(format!(
            "VideoToolbox compressed data length is invalid ({len})"
        ));
    }
    let mut data = vec![0_u8; len];
    // SAFETY: destination is exactly len bytes and source is valid for the callback duration.
    let copy_status = unsafe {
        ffi::CMBlockBufferCopyDataBytes(block_buffer, 0, len, data.as_mut_ptr().cast::<c_void>())
    };
    if copy_status != 0 {
        return Err(format!(
            "VideoToolbox compressed data copy failed ({copy_status})"
        ));
    }
    // SAFETY: sample_buffer is valid for the callback duration.
    let description = unsafe { ffi::CMSampleBufferGetFormatDescription(sample_buffer) };
    if description.is_null() {
        return Err("VideoToolbox sample has no format description".into());
    }
    let (_, nal_length_size) = parameter_set_info(description.cast_mut().cast(), codec)?;
    let keyframe = access_unit_has_irap(codec, &data, nal_length_size);
    let parameter_sets = if keyframe {
        parameter_sets(description.cast_mut().cast(), codec)?.0
    } else {
        Vec::new()
    };
    Ok(VtEncoded {
        data,
        parameter_sets,
        nal_length_size,
        keyframe,
    })
}

fn parameter_set_info(
    description: *mut c_void,
    codec: VideoCodec,
) -> Result<(usize, usize), String> {
    let parameter_set_at_index = match codec {
        VideoCodec::H264 => CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
        VideoCodec::Hevc => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
        VideoCodec::Av1 => unreachable!(),
    };
    let mut first = ptr::null();
    let mut first_size = 0_usize;
    let mut count = 0_usize;
    let mut nal_length_size = 0_i32;
    // SAFETY: the format description owns returned parameter memory for the callback duration.
    let status = unsafe {
        parameter_set_at_index(
            description,
            0,
            &mut first,
            &mut first_size,
            &mut count,
            &mut nal_length_size,
        )
    };
    if status != 0 || first.is_null() || first_size == 0 || !(1..=4).contains(&nal_length_size) {
        return Err(format!(
            "VideoToolbox format description is invalid ({status})"
        ));
    }
    if count == 0 || count > 16 {
        return Err("VideoToolbox returned an invalid parameter-set count".into());
    }
    Ok((count, nal_length_size as usize))
}

fn parameter_sets(
    description: *mut c_void,
    codec: VideoCodec,
) -> Result<(Vec<Vec<u8>>, usize), String> {
    let parameter_set_at_index = match codec {
        VideoCodec::H264 => CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
        VideoCodec::Hevc => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
        VideoCodec::Av1 => unreachable!(),
    };
    let (count, nal_length_size) = parameter_set_info(description, codec)?;
    let mut parameter_sets = Vec::with_capacity(count);
    for index in 0..count {
        let mut pointer = ptr::null();
        let mut size = 0_usize;
        // SAFETY: as above; memory is copied before the callback returns.
        let status = unsafe {
            parameter_set_at_index(
                description,
                index,
                &mut pointer,
                &mut size,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if status != 0 || pointer.is_null() || size == 0 || size > 64 * 1024 {
            return Err(format!(
                "VideoToolbox parameter set {index} is invalid ({status})"
            ));
        }
        // SAFETY: pointer/size were validated and the format description is alive here.
        parameter_sets.push(unsafe { std::slice::from_raw_parts(pointer, size) }.to_vec());
    }
    Ok((parameter_sets, nal_length_size))
}

fn avcc4_to_annex_b_in_place(mut access_unit: Vec<u8>) -> Result<Vec<u8>> {
    if access_unit.is_empty() {
        bail!("AVCC access unit is empty");
    }
    let mut offset = 0_usize;
    while offset < access_unit.len() {
        let length_end = offset.checked_add(4).context("AVCC offset overflow")?;
        let encoded_length = access_unit
            .get(offset..length_end)
            .context("AVCC access unit ends inside a NAL length field")?
            .iter()
            .fold(0_usize, |value, byte| (value << 8) | usize::from(*byte));
        if encoded_length == 0 {
            bail!("AVCC access unit contains an empty NAL unit");
        }
        access_unit[offset..length_end].copy_from_slice(&[0, 0, 0, 1]);
        let nal_end = length_end
            .checked_add(encoded_length)
            .context("AVCC NAL length overflow")?;
        if nal_end > access_unit.len() {
            bail!("AVCC NAL length exceeds the access unit");
        }
        offset = nal_end;
    }
    Ok(access_unit)
}

fn access_unit_has_irap(codec: VideoCodec, access_unit: &[u8], nal_length_size: usize) -> bool {
    let mut offset = 0_usize;
    while offset + nal_length_size < access_unit.len() {
        let mut nal_length = 0_usize;
        for byte in &access_unit[offset..offset + nal_length_size] {
            nal_length = (nal_length << 8) | usize::from(*byte);
        }
        offset += nal_length_size;
        let Some(header) = access_unit.get(offset).copied() else {
            return false;
        };
        let keyframe = match codec {
            VideoCodec::H264 => header & 0x1f == 5,
            VideoCodec::Hevc => (16..=21).contains(&((header >> 1) & 0x3f)),
            VideoCodec::Av1 => false,
        };
        if keyframe {
            return true;
        }
        offset = offset.saturating_add(nal_length);
    }
    false
}

fn sparse_constant_mb(constant_mb: &[u8]) -> bool {
    let dirty = constant_mb.iter().filter(|value| **value == 0).count();
    dirty * 10 < constant_mb.len() * 3
}

fn copy_pixel_run(source: &[u8], destination: &mut [u8], format: PixelFormat) {
    if format == PixelFormat::Bgra {
        destination.copy_from_slice(source);
    } else {
        for (source, destination) in source.chunks_exact(4).zip(destination.chunks_exact_mut(4)) {
            destination.copy_from_slice(&[source[2], source[1], source[0], source[3]]);
        }
    }
}

#[derive(Clone, Copy)]
struct CopyRect {
    left: usize,
    right: usize,
    top: usize,
    bottom: usize,
}

fn copy_surface_rect(
    image: &crate::display::ImageBuffer<impl std::ops::Deref<Target = [u8]>>,
    format: PixelFormat,
    destination: &mut [u8],
    bytes_per_row: usize,
    rect: CopyRect,
) {
    let width = image.width() as usize;
    let run_bytes = (rect.right - rect.left) * 4;
    for y in rect.top..rect.bottom {
        let source_start = (y * width + rect.left) * 4;
        let destination_start = y * bytes_per_row + rect.left * 4;
        copy_pixel_run(
            &image.as_raw()[source_start..source_start + run_bytes],
            &mut destination[destination_start..destination_start + run_bytes],
            format,
        );
    }
}

fn copy_pixels_to_bgra_surface(
    image: &crate::display::ImageBuffer<impl std::ops::Deref<Target = [u8]>>,
    format: PixelFormat,
    surface: &IOSurface,
    constant_mb: Option<&[u8]>,
) -> Result<()> {
    let width = image.width() as usize;
    let height = image.height() as usize;
    let width_bytes = width * 4;
    let mut guard = surface
        .lock_read_write()
        .map_err(|status| anyhow::anyhow!("IOSurface lock failed: {status}"))?;
    let bytes_per_row = guard.bytes_per_row();
    if bytes_per_row < width_bytes {
        bail!("IOSurface row is smaller than the captured image");
    }
    let destination = guard.as_slice_mut().context("IOSurface is not writable")?;
    let Some(constant_mb) = constant_mb else {
        copy_surface_rect(
            image,
            format,
            destination,
            bytes_per_row,
            CopyRect {
                left: 0,
                right: width,
                top: 0,
                bottom: height,
            },
        );
        return Ok(());
    };
    let mb_width = width.div_ceil(16);
    let mb_height = height.div_ceil(16);
    if constant_mb.len() != mb_width * mb_height {
        bail!("constant macroblock map does not match VideoToolbox dimensions");
    }
    // Merge vertically adjacent runs with the same horizontal extent. This is
    // the common cursor/text-caret shape and avoids hundreds of tiny row copies.
    let mut rects: Vec<CopyRect> = Vec::new();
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
                .find(|rect| rect.left == start && rect.right == x && rect.bottom == mb_y)
            {
                rect.bottom = mb_y + 1;
            } else {
                rects.push(CopyRect {
                    left: start,
                    right: x,
                    top: mb_y,
                    bottom: mb_y + 1,
                });
            }
        }
    }
    for rect in rects {
        copy_surface_rect(
            image,
            format,
            destination,
            bytes_per_row,
            CopyRect {
                left: (rect.left * 16).min(width),
                right: (rect.right * 16).min(width),
                top: (rect.top * 16).min(height),
                bottom: (rect.bottom * 16).min(height),
            },
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presentation_clock_includes_idle_gaps() {
        use std::time::Duration;

        let started = Instant::now();
        let mut clock = PresentationClock::new(started);
        assert_eq!(clock.timestamp(started), (0, PTS_TIMESCALE));
        let before_idle = clock.timestamp(started + Duration::from_millis(16));
        let resumed = clock.timestamp(started + Duration::from_secs(10));
        // Old bytes must age out of the one-second rate window even when no
        // unchanged frames were submitted during the idle interval.
        assert_eq!(resumed.0 - before_idle.0, 9_984_000_000);
        assert_eq!(resumed.1, PTS_TIMESCALE);
    }

    #[test]
    fn presentation_clock_tracks_variable_pacing() {
        use std::time::Duration;

        let started = Instant::now();
        let mut clock = PresentationClock::new(started);
        // Capture shifts between 30, 120 and 10 fps. A burst must not advance
        // the rate window by nominal frame intervals and allow excess bytes.
        for elapsed_us in [0, 33_333, 41_666, 49_999, 50_000, 50_001, 150_001] {
            let pts = clock.timestamp(started + Duration::from_micros(elapsed_us));
            assert_eq!(pts, (elapsed_us as i64 * 1_000, PTS_TIMESCALE));
        }
    }

    #[test]
    fn presentation_clock_is_strictly_increasing_at_clock_resolution() {
        let started = Instant::now();
        let mut clock = PresentationClock::new(started);
        assert_eq!(clock.timestamp(started).0, 0);
        assert_eq!(clock.timestamp(started).0, 1);
    }

    #[test]
    fn wrapped_bgra_surface_has_srgb_color_attachments() {
        let surface = IOSurface::create(64, 64, BGRA, 4).unwrap();
        let pixel_buffer = wrap_iosurface(&surface).unwrap();
        // SAFETY: wrap_iosurface returned an owned CVPixelBuffer, which is a CVBuffer.
        let buffer = unsafe {
            objc2_core_foundation::CFRetained::from_raw(
                std::ptr::NonNull::new(pixel_buffer.cast::<CVBuffer>()).unwrap(),
            )
        };
        // SAFETY: these are framework-owned CFStrings.
        let colors = unsafe {
            [
                (
                    kCVImageBufferColorPrimariesKey,
                    kCVImageBufferColorPrimaries_ITU_R_709_2,
                ),
                (
                    kCVImageBufferTransferFunctionKey,
                    kCVImageBufferTransferFunction_sRGB,
                ),
                (
                    kCVImageBufferYCbCrMatrixKey,
                    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                ),
            ]
        };
        for (key, expected) in colors {
            let mut mode = CVAttachmentMode::ShouldNotPropagate;
            // SAFETY: mode points to a live attachment-mode value.
            let value = unsafe { buffer.attachment(key, &mut mode) }.unwrap();
            let expected: &objc2_core_foundation::CFType = expected;
            assert_eq!(&*value, expected);
            assert_eq!(mode, CVAttachmentMode::ShouldPropagate);
        }
    }

    fn copied_f64_property(session: &VtSession, key: ffi::CFStringRef) -> Option<f64> {
        let mut value: ffi::CFTypeRef = ptr::null();
        // SAFETY: the session and key are valid, and value receives an owned CFTypeRef.
        let status = unsafe {
            ffi::VTSessionCopyProperty(
                session.session,
                key,
                ffi::kCFAllocatorDefault,
                ptr::from_mut(&mut value).cast(),
            )
        };
        if status != 0 || value.is_null() {
            return None;
        }
        let mut number = 0_f64;
        // SAFETY: value is a CFNumber returned by VTSessionCopyProperty and number is writable.
        let valid = unsafe {
            ffi::CFNumberGetValue(
                value.cast(),
                ffi::kCFNumberFloat64Type,
                ptr::from_mut(&mut number).cast(),
            )
        };
        // SAFETY: VTSessionCopyProperty returned this owned object.
        unsafe { ffi::CFRelease(value) };
        valid.then_some(number)
    }

    #[test]
    fn hardware_encoder_accepts_srgb_colorimetry_and_encodes_keyframe() {
        for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            let mut encoder = match MacOsEncoder::with_codec(
                codec,
                true,
                4_000,
                60,
                LatencyMode::Balanced,
                (64, 64),
            ) {
                Ok(encoder) => encoder,
                // Virtualized CI runners may lack hardware VideoToolbox acceleration.
                Err(error)
                    if error
                        .to_string()
                        .starts_with("cannot create VideoToolbox compression session") =>
                {
                    continue;
                }
                Err(error) => panic!("cannot configure {codec:?} encoder: {error:#}"),
            };
            // SAFETY: keys and expected values are framework-owned CFStrings.
            let colors = unsafe {
                [
                    (
                        ffi::kVTCompressionPropertyKey_ColorPrimaries,
                        kCVImageBufferColorPrimaries_ITU_R_709_2,
                    ),
                    (
                        ffi::kVTCompressionPropertyKey_TransferFunction,
                        kCVImageBufferTransferFunction_sRGB,
                    ),
                    (
                        ffi::kVTCompressionPropertyKey_YCbCrMatrix,
                        kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                    ),
                ]
            };
            for (key, expected) in colors {
                let mut value: ffi::CFStringRef = ptr::null();
                // SAFETY: the session and key are valid, and value receives an owned CFString.
                let status = unsafe {
                    ffi::VTSessionCopyProperty(
                        encoder.session.as_ref().unwrap().session,
                        key,
                        ffi::kCFAllocatorDefault,
                        ptr::from_mut(&mut value).cast(),
                    )
                };
                assert_eq!(status, 0);
                assert!(!value.is_null());
                let actual = cf_string_description(value);
                // SAFETY: VTSessionCopyProperty returned this owned CFString.
                unsafe { ffi::CFRelease(value.cast()) };
                assert_eq!(
                    actual,
                    cf_string_description(ptr::from_ref(expected).cast())
                );
            }
            let session = encoder.session.as_ref().unwrap();
            assert_eq!(
                copied_f64_property(session, unsafe {
                    ffi::kVTCompressionPropertyKey_ExpectedFrameRate
                }),
                Some(60.0)
            );
            if let Some(max_frame_delay) = copied_f64_property(session, unsafe {
                ffi::kVTCompressionPropertyKey_MaxFrameDelayCount
            }) {
                assert_eq!(max_frame_delay, 0.0);
            }
            let pixels = vec![0x7f_u8; 64 * 64 * 4];
            let image = crate::media::RgbaFrame::from_raw(64, 64, &pixels).unwrap();
            let encoded = encoder.encode_format(&image, PixelFormat::Bgra).unwrap();
            assert!(!encoded.bytes.is_empty());
            assert!(crate::codec::is_keyframe(codec, &encoded.bytes));
            crate::codec::validate_initial_access_unit(codec, &encoded.bytes).unwrap();
        }
    }

    fn encoded_nals(codec: VideoCodec, nals: &[&[u8]], parameter_sets: &[&[u8]]) -> VtEncoded {
        let mut data = Vec::new();
        for nal in nals {
            data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            data.extend_from_slice(nal);
        }
        VtEncoded {
            keyframe: access_unit_has_irap(codec, &data, 4),
            data,
            parameter_sets: parameter_sets.iter().map(|set| set.to_vec()).collect(),
            nal_length_size: 4,
        }
    }

    #[test]
    fn keyframe_request_survives_dropped_and_delta_outputs_until_valid_irap() {
        for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            let (delta, irap, parameters): (&[u8], &[u8], Vec<&[u8]>) = match codec {
                VideoCodec::H264 => (&[0x41, 0], &[0x65, 0], vec![&[0x67, 0], &[0x68, 0]]),
                VideoCodec::Hevc => (
                    &[2, 1, 0],
                    &[38, 1, 0],
                    vec![&[64, 1, 0], &[66, 1, 0], &[68, 1, 0]],
                ),
                VideoCodec::Av1 => unreachable!(),
            };
            let mut recovery = KeyframeRecovery::default();
            recovery.request();
            assert!(
                recovery
                    .output(codec, encoded_nals(codec, &[], &[]))
                    .unwrap()
                    .is_empty()
            );
            assert!(recovery.pending, "a dropped frame consumed the request");
            recovery
                .output(codec, encoded_nals(codec, &[delta], &[]))
                .unwrap();
            assert!(recovery.pending, "a delta frame consumed the request");
            assert!(!recovery.needs_restart());

            // An IRAP without its required parameter sets cannot fulfill recovery.
            assert!(
                recovery
                    .output(codec, encoded_nals(codec, &[irap], &[]))
                    .is_err()
            );
            assert!(recovery.pending);
            assert!(recovery.needs_restart());
            recovery.session_restarted();
            assert!(recovery.pending);
            assert!(!recovery.needs_restart());

            let bytes = recovery
                .output(codec, encoded_nals(codec, &[irap], &parameters))
                .unwrap();
            crate::codec::validate_initial_access_unit(codec, &bytes).unwrap();
            assert!(!recovery.pending);
            assert_eq!(recovery.misses, 0);
        }
    }

    #[test]
    fn repeated_keyframe_requests_cannot_postpone_restart() {
        let mut recovery = KeyframeRecovery::default();
        for attempt in 1..=MAX_KEYFRAME_MISSES {
            recovery.request();
            recovery
                .output(VideoCodec::Hevc, encoded_nals(VideoCodec::Hevc, &[], &[]))
                .unwrap();
            assert!(recovery.pending);
            assert_eq!(recovery.needs_restart(), attempt == MAX_KEYFRAME_MISSES);
        }
    }

    #[test]
    fn avcc4_annex_b_conversion_rewrites_length_prefixes_in_place() {
        let input = vec![0, 0, 0, 2, 0x41, 0xaa, 0, 0, 0, 1, 0x42];
        let output = avcc4_to_annex_b_in_place(input).unwrap();
        assert_eq!(output, vec![0, 0, 0, 1, 0x41, 0xaa, 0, 0, 0, 1, 0x42]);
        assert!(avcc4_to_annex_b_in_place(vec![0, 0, 0, 2, 0x41]).is_err());
    }

    #[test]
    fn detects_length_prefixed_irap_frames() {
        assert!(access_unit_has_irap(
            VideoCodec::H264,
            &[0, 0, 0, 2, 0x65, 0],
            4
        ));
        assert!(!access_unit_has_irap(
            VideoCodec::H264,
            &[0, 0, 0, 2, 0x41, 0],
            4
        ));
        assert!(access_unit_has_irap(
            VideoCodec::Hevc,
            &[0, 0, 0, 3, 34, 1, 0],
            4
        ));
        assert!(!access_unit_has_irap(
            VideoCodec::Hevc,
            &[0, 0, 0, 3, 2, 1, 0],
            4
        ));
    }
    fn surface_pixel(surface: &IOSurface, x: usize, y: usize) -> [u8; 4] {
        let guard = surface.lock_read_only().unwrap();
        let start = y * guard.bytes_per_row() + x * 4;
        guard.as_slice()[start..start + 4].try_into().unwrap()
    }

    #[test]
    fn sparse_surface_copy_updates_dirty_macroblocks_and_preserves_constant_pixels() {
        let (width, height) = (48_usize, 32_usize);
        let mut before = vec![0_u8; width * height * 4];
        for (index, byte) in before.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        let mut after = before.clone();
        // Inside macroblock (1, 1): must be copied.
        let inside = (20 * width + 20) * 4;
        after[inside..inside + 4].copy_from_slice(&[10, 20, 30, 255]);
        // Inside macroblock (0, 0), which the map marks constant: must not be copied.
        let outside = 0;
        after[outside..outside + 4].copy_from_slice(&[99, 88, 77, 255]);
        let surface = IOSurface::create(width, height, BGRA, 4).unwrap();
        let before_image =
            crate::display::ImageBuffer::from_raw(width as u32, height as u32, before.clone())
                .unwrap();
        copy_pixels_to_bgra_surface(&before_image, PixelFormat::Bgra, &surface, None).unwrap();
        let after_image =
            crate::display::ImageBuffer::from_raw(width as u32, height as u32, after).unwrap();
        let mut map = vec![1_u8; width.div_ceil(16) * height.div_ceil(16)];
        map[width.div_ceil(16) + 1] = 0;
        copy_pixels_to_bgra_surface(&after_image, PixelFormat::Bgra, &surface, Some(&map)).unwrap();
        assert_eq!(surface_pixel(&surface, 20, 20), [10, 20, 30, 255]);
        assert_eq!(surface_pixel(&surface, 0, 0), before[0..4]);
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release macos_encoder::tests::surface_copy_benchmark -- --ignored --nocapture"]
    fn surface_copy_benchmark() {
        let (width, height) = (1920_usize, 1080_usize);
        let mut pixels = vec![0_u8; width * height * 4];
        for (index, byte) in pixels.iter_mut().enumerate() {
            *byte = (index.wrapping_mul(31) % 251) as u8;
        }
        let image =
            crate::display::ImageBuffer::from_raw(width as u32, height as u32, pixels).unwrap();
        let surface = IOSurface::create(width, height, BGRA, 4).unwrap();
        let iterations = 100;
        let full_started = Instant::now();
        for _ in 0..iterations {
            copy_pixels_to_bgra_surface(&image, PixelFormat::Bgra, &surface, None).unwrap();
        }
        let full = full_started.elapsed();
        let mb_width = width.div_ceil(16);
        let mb_height = height.div_ceil(16);
        let mut map = vec![1_u8; mb_width * mb_height];
        // One cursor-sized macroblock, similar to the dominant desktop-update case.
        map[mb_width + 1] = 0;
        let sparse_started = Instant::now();
        for _ in 0..iterations {
            copy_pixels_to_bgra_surface(&image, PixelFormat::Bgra, &surface, Some(&map)).unwrap();
        }
        let sparse = sparse_started.elapsed();
        eprintln!(
            "1080p IOSurface upload: full {:.3}ms/frame, sparse {:.3}ms/frame ({:.1}x less)",
            full.as_secs_f64() * 1e3 / iterations as f64,
            sparse.as_secs_f64() * 1e3 / iterations as f64,
            full.as_secs_f64() / sparse.as_secs_f64()
        );
    }

    fn process_cpu_ns() -> u64 {
        // SAFETY: `usage` is a valid writable rusage structure for this process query.
        let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
        // SAFETY: as above.
        let status = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
        assert_eq!(status, 0);
        let user =
            usage.ru_utime.tv_sec as u64 * 1_000_000_000 + usage.ru_utime.tv_usec as u64 * 1_000;
        let system =
            usage.ru_stime.tv_sec as u64 * 1_000_000_000 + usage.ru_stime.tv_usec as u64 * 1_000;
        user + system
    }

    fn create_nv12_surface(width: usize, height: usize) -> IOSurface {
        use apple_cf::iosurface::PlaneProperties;
        let row_bytes = (width + 15) & !15;
        let y_size = row_bytes * height;
        let uv_size = row_bytes * height.div_ceil(2);
        let planes = [
            PlaneProperties {
                width,
                height,
                bytes_per_row: row_bytes,
                bytes_per_element: 1,
                offset: 0,
                size: y_size,
            },
            PlaneProperties {
                width: width / 2,
                height: height.div_ceil(2),
                bytes_per_row: row_bytes,
                bytes_per_element: 2,
                offset: y_size,
                size: uv_size,
            },
        ];
        IOSurface::create_with_properties(
            width,
            height,
            u32::from_be_bytes(*b"420v"),
            1,
            row_bytes,
            y_size + uv_size,
            Some(&planes),
        )
        .expect("cannot allocate NV12 IOSurface")
    }

    fn fill_nv12_surface(surface: &IOSurface, width: usize, height: usize, data: &[u8]) {
        let y_size = width * height;
        let uv_size = width * height.div_ceil(2);
        assert_eq!(data.len(), y_size + uv_size);
        let mut guard = surface.lock_read_write().unwrap();
        for (plane, plane_height, source) in [
            (0, height, &data[..y_size]),
            (1, height.div_ceil(2), &data[y_size..]),
        ] {
            let destination = guard.base_address_of_plane_mut(plane).unwrap();
            let destination_stride = surface.bytes_per_row_of_plane(plane);
            for row in 0..plane_height {
                let source = &source[row * width..(row + 1) * width];
                // SAFETY: the plane base and stride come from this locked surface; each
                // row copies exactly the tightly packed source row into that plane row.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        source.as_ptr(),
                        destination.add(row * destination_stride),
                        width,
                    );
                }
            }
        }
    }

    fn native_from_nv12_surface(surface: &IOSurface) -> crate::media::NativeVideoFrame {
        let pixel_buffer = wrap_iosurface(surface).unwrap();
        // SAFETY: wrap_iosurface returns a retained CVPixelBuffer object. from_raw takes
        // ownership of that retain so the benchmark does not leak one object per frame.
        let pixels = unsafe {
            objc2_core_foundation::CFRetained::from_raw(
                std::ptr::NonNull::new(pixel_buffer.cast::<objc2_core_video::CVPixelBuffer>())
                    .unwrap(),
            )
        };
        crate::media::NativeVideoFrame::new(pixels).expect("NV12 IOSurface pixel buffer")
    }

    /// Compares the old CPU BGRA submission path with direct NV12 IOSurface submission
    /// using identical real-video frames. Generate inputs with ffmpeg as tightly packed
    /// `.bgra` and `.nv12` files, then run with NANOCTL_ZERO_COPY_BENCH_PREFIX.
    #[test]
    #[ignore = "real-video zero-copy benchmark; requires generated raw inputs"]
    fn benchmark_zero_copy_nv12_submission() {
        use std::io::Read;
        let Some(prefix) = std::env::var_os("NANOCTL_ZERO_COPY_BENCH_PREFIX") else {
            eprintln!("NANOCTL_ZERO_COPY_BENCH_PREFIX is not set");
            return;
        };
        let prefix = std::path::PathBuf::from(prefix);
        let width = std::env::var("NANOCTL_ZERO_COPY_BENCH_WIDTH")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(1920);
        let height = std::env::var("NANOCTL_ZERO_COPY_BENCH_HEIGHT")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(1080);
        let frame_count = std::env::var("NANOCTL_ZERO_COPY_BENCH_FRAMES")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(60);
        let input_fps = std::env::var("NANOCTL_ZERO_COPY_BENCH_FPS")
            .ok()
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or(60.0);
        let frame_interval = std::time::Duration::from_secs_f64(1.0 / input_fps);
        let mut reports = Vec::new();
        for mode in ["cpu-bgra", "native-nv12"] {
            let mut next_due = Instant::now();
            let path = prefix.with_extension(if mode == "cpu-bgra" { "bgra" } else { "nv12" });
            let frame_len = if mode == "cpu-bgra" {
                width * height * 4
            } else {
                width * height * 3 / 2
            };
            let mut input = std::fs::File::open(&path).unwrap();
            let mut encoder = MacOsEncoder::with_codec(
                VideoCodec::H264,
                true,
                100_000,
                60,
                LatencyMode::Responsiveness,
                (width as u32, height as u32),
            )
            .unwrap();
            let nv12_surface = create_nv12_surface(width, height);
            let mut wall_ns = 0_u64;
            let mut cpu_ns = 0_u64;
            let mut encoded_bytes = 0_u64;
            for _ in 0..frame_count {
                let mut data = vec![0_u8; frame_len];
                input.read_exact(&mut data).unwrap();
                // VideoToolbox rate control consumes the presentation clock. Pace
                // submissions like capture instead of letting the faster path compress
                // an unrealistically small bitrate window.
                if let Some(remaining) = next_due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(remaining);
                }
                next_due += frame_interval;
                let (wall_elapsed, cpu_elapsed, encoded) = if mode == "cpu-bgra" {
                    let image = crate::display::ImageBuffer::from_raw(
                        width as u32,
                        height as u32,
                        data.as_slice(),
                    )
                    .unwrap();
                    let wall_started = Instant::now();
                    let cpu_started = process_cpu_ns();
                    let encoded = encoder.encode_format(&image, PixelFormat::Bgra).unwrap();
                    (
                        wall_started.elapsed(),
                        process_cpu_ns() - cpu_started,
                        encoded,
                    )
                } else {
                    fill_nv12_surface(&nv12_surface, width, height, &data);
                    let native = native_from_nv12_surface(&nv12_surface);
                    let wall_started = Instant::now();
                    let cpu_started = process_cpu_ns();
                    let encoded = encoder.encode_native_macos(&native).unwrap().unwrap();
                    (
                        wall_started.elapsed(),
                        process_cpu_ns() - cpu_started,
                        encoded,
                    )
                };
                cpu_ns += cpu_elapsed;
                wall_ns += wall_elapsed.as_nanos() as u64;
                encoded_bytes += encoded.bytes.len() as u64;
            }
            reports.push(serde_json::json!({
                "mode": mode,
                "width": width,
                "height": height,
                "frames": frame_count,
                "input_fps": input_fps,
                "wall_ms_per_frame": wall_ns as f64 / frame_count as f64 / 1e6,
                "cpu_ms_per_frame": cpu_ns as f64 / frame_count as f64 / 1e6,
                "encoded_bytes": encoded_bytes,
            }));
        }
        println!("{}", serde_json::to_string_pretty(&reports).unwrap());
    }

    /// Generates production-encoder benchmark streams when NANOCTL_VT_BENCH_DIR is set.
    /// Ignored by default: run explicitly on Apple Silicon, then decode the streams with
    /// ffmpeg's videotoolbox hwaccel and compare them with the raw BGRA references.
    #[test]
    #[ignore]
    fn benchmark_production_videotoolbox_encoder() {
        let Some(directory) = std::env::var_os("NANOCTL_VT_BENCH_DIR") else {
            eprintln!("NANOCTL_VT_BENCH_DIR is not set");
            return;
        };
        let directory = std::path::PathBuf::from(directory);
        std::fs::create_dir_all(&directory).unwrap();
        let width = 1920;
        let height = 1080;
        let scenarios = [
            ("idle", Scenario::Idle),
            ("short_scroll", Scenario::ShortScroll),
            ("sustained_scroll", Scenario::SustainedScroll),
            ("dense_motion", Scenario::DenseMotion),
            ("keyframe_burst", Scenario::KeyframeBurst),
        ];
        let mut reports = Vec::new();
        use std::io::Write;
        for (scenario_name, scenario) in scenarios {
            let frames = (0..60)
                .map(|index| synthetic_bgra_frame(width, height, index, scenario))
                .collect::<Vec<_>>();
            let reference_path = directory.join(format!("{scenario_name}.bgra"));
            let mut reference = std::fs::File::create(&reference_path).unwrap();
            for pixels in &frames {
                reference.write_all(pixels).unwrap();
            }
            drop(reference);
            let reference_file = reference_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            for codec in [VideoCodec::H264, VideoCodec::Hevc] {
                for bitrate in [100_000, 4_000] {
                    reports.push(run_encoder_benchmark(
                        &directory,
                        codec,
                        bitrate,
                        scenario_name,
                        scenario,
                        width,
                        height,
                        &frames,
                        &reference_file,
                    ));
                }
            }
        }
        reports.push(run_dynamic_encoder_benchmark(&directory, width, height));
        std::fs::write(
            directory.join("encoder-benchmark.json"),
            serde_json::to_string_pretty(&reports).unwrap(),
        )
        .unwrap();
        let mut keyframe_reports = Vec::new();
        for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            for bitrate in [100_000, 4_000] {
                for restart in [false, true] {
                    keyframe_reports.push(run_keyframe_mechanism_benchmark(
                        codec, bitrate, restart, width, height,
                    ));
                }
            }
        }
        std::fs::write(
            directory.join("keyframe-mechanism-benchmark.json"),
            serde_json::to_string_pretty(&keyframe_reports).unwrap(),
        )
        .unwrap();
    }

    #[derive(Clone, Copy)]
    enum Scenario {
        Idle,
        ShortScroll,
        SustainedScroll,
        DenseMotion,
        KeyframeBurst,
        Dynamic,
    }

    #[derive(serde::Serialize)]
    struct EncoderBenchmark {
        codec: String,
        bitrate_kbps: u32,
        scenario: String,
        frames: usize,
        access_units: usize,
        access_unit_indices: Vec<usize>,
        wire_bytes: u64,
        keyframes: usize,
        keyframe_bytes: u64,
        encode_p50_ms: f64,
        encode_p99_ms: f64,
        stream_file: String,
        reference_file: String,
    }

    #[allow(clippy::too_many_arguments)]
    fn run_encoder_benchmark(
        directory: &std::path::Path,
        codec: VideoCodec,
        bitrate_kbps: u32,
        scenario_name: &str,
        scenario: Scenario,
        width: u32,
        height: u32,
        frames: &[Vec<u8>],
        reference_file: &str,
    ) -> EncoderBenchmark {
        let stem = format!("{}-{}-{scenario_name}", codec.id(), bitrate_kbps);
        let stream_path = directory.join(format!(
            "{stem}.{}",
            if codec == VideoCodec::Hevc {
                "hevc"
            } else {
                "h264"
            }
        ));
        let mut stream = std::fs::File::create(&stream_path).unwrap();
        let mut encoder = MacOsEncoder::with_codec(
            codec,
            codec == VideoCodec::H264,
            bitrate_kbps,
            60,
            LatencyMode::Responsiveness,
            (width, height),
        )
        .unwrap();
        let mut encode_us = Vec::new();
        let mut wire_bytes = 0_u64;
        let mut keyframes = 0_usize;
        let mut keyframe_bytes = 0_u64;
        use std::io::Write;
        let benchmark_started = std::time::Instant::now();
        let mut access_units = 0_usize;
        let mut access_unit_indices = Vec::new();
        for (index, pixels) in frames.iter().enumerate() {
            let presentation_at = benchmark_started
                + std::time::Duration::from_nanos((index as u64) * 1_000_000_000 / 60);
            let now = std::time::Instant::now();
            if now < presentation_at {
                std::thread::sleep(presentation_at - now);
            }
            let image =
                crate::media::RgbaFrame::from_raw(width, height, pixels.as_slice()).unwrap();
            if matches_scenario(scenario, Scenario::KeyframeBurst) && index % 30 == 29 {
                encoder.force_keyframe();
                encoder.force_keyframe();
            }
            let started = std::time::Instant::now();
            let encoded = encoder
                .encode_format(&image, PixelFormat::Bgra)
                .unwrap_or_else(|error| {
                    panic!("{codec:?} {scenario_name} frame {index}: {error:#}")
                });
            encode_us.push(started.elapsed().as_micros() as f64 / 1000.0);
            if !encoded.bytes.is_empty() {
                access_units += 1;
                access_unit_indices.push(index);
                if crate::codec::is_keyframe(codec, &encoded.bytes) {
                    keyframes += 1;
                    keyframe_bytes += encoded.bytes.len() as u64;
                    crate::codec::validate_initial_access_unit(codec, &encoded.bytes).unwrap();
                }
                wire_bytes += encoded.bytes.len() as u64;
                stream.write_all(&encoded.bytes).unwrap();
            }
        }
        if matches_scenario(scenario, Scenario::KeyframeBurst) {
            assert!(keyframes >= 3, "forced keyframes were not emitted");
        }
        encode_us.sort_by(f64::total_cmp);
        EncoderBenchmark {
            codec: codec.id().into(),
            bitrate_kbps,
            scenario: scenario_name.into(),
            frames: encode_us.len(),
            access_units,
            access_unit_indices,
            wire_bytes,
            keyframes,
            keyframe_bytes,
            encode_p50_ms: percentile(&encode_us, 0.50),
            encode_p99_ms: percentile(&encode_us, 0.99),
            stream_file: stream_path.file_name().unwrap().to_string_lossy().into(),
            reference_file: reference_file.to_owned(),
        }
    }

    fn run_dynamic_encoder_benchmark(
        directory: &std::path::Path,
        width: u32,
        height: u32,
    ) -> EncoderBenchmark {
        let codec = VideoCodec::Hevc;
        let bitrate_kbps = 100_000;
        let stream_path = directory.join("hevc-dynamic.hevc");
        let reference_path = directory.join("hevc-dynamic.bgra");
        let mut stream = std::fs::File::create(&stream_path).unwrap();
        let mut reference = std::fs::File::create(&reference_path).unwrap();
        let mut encoder = MacOsEncoder::with_codec(
            codec,
            false,
            bitrate_kbps,
            60,
            LatencyMode::Responsiveness,
            (width, height),
        )
        .unwrap();
        let mut encode_us = Vec::new();
        let mut wire_bytes = 0_u64;
        let mut keyframes = 0_usize;
        let mut keyframe_bytes = 0_u64;
        use std::io::Write;
        let benchmark_started = std::time::Instant::now();
        let mut access_units = 0_usize;
        let mut access_unit_indices = Vec::new();
        let mut resize_output_pending = false;
        for index in 0..150 {
            let presentation_at = benchmark_started
                + std::time::Duration::from_nanos((index as u64) * 1_000_000_000 / 60);
            let now = std::time::Instant::now();
            if now < presentation_at {
                std::thread::sleep(presentation_at - now);
            }
            let (frame_width, frame_height) = if index >= 100 {
                (1280, 720)
            } else {
                (width, height)
            };
            let pixels = synthetic_bgra_frame(frame_width, frame_height, index, Scenario::Dynamic);
            let image =
                crate::media::RgbaFrame::from_raw(frame_width, frame_height, pixels.as_slice())
                    .unwrap();
            reference.write_all(&pixels).unwrap();
            if index == 50 {
                encoder.set_bitrate(4_000).unwrap();
            }
            if index == 75 || index == 76 {
                encoder.force_keyframe();
            }
            if index == 100 {
                resize_output_pending = true;
            }
            let started = std::time::Instant::now();
            let encoded = encoder.encode_format(&image, PixelFormat::Bgra).unwrap();
            encode_us.push(started.elapsed().as_micros() as f64 / 1000.0);
            if index == 75 || index == 76 {
                assert!(
                    crate::codec::is_keyframe(codec, &encoded.bytes),
                    "forced keyframe {index} was not emitted"
                );
                crate::codec::validate_initial_access_unit(codec, &encoded.bytes).unwrap();
            }
            if !encoded.bytes.is_empty() {
                if resize_output_pending {
                    assert_eq!((encoded.width, encoded.height), (1280, 720));
                    crate::codec::validate_initial_access_unit(codec, &encoded.bytes)
                        .expect("first output after resize must start a fresh GOP");
                    resize_output_pending = false;
                }
                access_units += 1;
                access_unit_indices.push(index);
                if crate::codec::is_keyframe(codec, &encoded.bytes) {
                    keyframes += 1;
                    keyframe_bytes += encoded.bytes.len() as u64;
                    crate::codec::validate_initial_access_unit(codec, &encoded.bytes).unwrap();
                }
                wire_bytes += encoded.bytes.len() as u64;
                stream.write_all(&encoded.bytes).unwrap();
            }
        }
        assert!(!resize_output_pending, "no output was emitted after resize");
        encode_us.sort_by(f64::total_cmp);
        EncoderBenchmark {
            codec: codec.id().into(),
            bitrate_kbps,
            scenario: "dynamic_bitrate_resolution_keyframes".into(),
            frames: encode_us.len(),
            access_units,
            access_unit_indices,
            wire_bytes,
            keyframes,
            keyframe_bytes,
            encode_p50_ms: percentile(&encode_us, 0.50),
            encode_p99_ms: percentile(&encode_us, 0.99),
            stream_file: stream_path.file_name().unwrap().to_string_lossy().into(),
            reference_file: reference_path.file_name().unwrap().to_string_lossy().into(),
        }
    }

    #[derive(serde::Serialize)]
    struct KeyframeMechanismBenchmark {
        codec: String,
        bitrate_kbps: u32,
        mechanism: &'static str,
        forced_keyframe_encode_ms: f64,
        forced_keyframe_bytes: usize,
        following_encode_ms: f64,
        following_frame_bytes: usize,
        nonkey_average_bytes: f64,
        wire_bytes: u64,
    }

    fn run_keyframe_mechanism_benchmark(
        codec: VideoCodec,
        bitrate_kbps: u32,
        restart: bool,
        width: u32,
        height: u32,
    ) -> KeyframeMechanismBenchmark {
        let frames = (0..90)
            .map(|index| synthetic_bgra_frame(width, height, index, Scenario::SustainedScroll))
            .collect::<Vec<_>>();
        let mut encoder = MacOsEncoder::with_codec(
            codec,
            codec == VideoCodec::H264,
            bitrate_kbps,
            60,
            LatencyMode::Responsiveness,
            (width, height),
        )
        .unwrap();
        let benchmark_started = std::time::Instant::now();
        let mut forced_keyframe_encode_ms = Vec::new();
        let mut forced_keyframe_bytes = Vec::new();
        let mut following_encode_ms = 0.0;
        let mut following_frame_bytes = 0_usize;
        let mut nonkey_bytes = 0_u64;
        let mut nonkey_frames = 0_u64;
        let mut wire_bytes = 0_u64;
        for (index, pixels) in frames.iter().enumerate() {
            let presentation_at = benchmark_started
                + std::time::Duration::from_nanos((index as u64) * 1_000_000_000 / 60);
            let now = std::time::Instant::now();
            if now < presentation_at {
                std::thread::sleep(presentation_at - now);
            }
            let image =
                crate::media::RgbaFrame::from_raw(width, height, pixels.as_slice()).unwrap();
            if matches!(index, 20 | 40 | 60 | 80) {
                if restart {
                    // This is the old production behavior: the next encode destroyed and
                    // recreated the whole compression session before submitting the frame.
                    encoder.restart_session = true;
                } else {
                    encoder.force_keyframe();
                }
            }
            let started = std::time::Instant::now();
            let encoded = encoder.encode_format(&image, PixelFormat::Bgra).unwrap();
            let encode_ms = started.elapsed().as_micros() as f64 / 1000.0;
            wire_bytes += encoded.bytes.len() as u64;
            if matches!(index, 20 | 40 | 60 | 80) {
                forced_keyframe_encode_ms.push(encode_ms);
                forced_keyframe_bytes.push(encoded.bytes.len());
                assert!(
                    !encoded.bytes.is_empty() && crate::codec::is_keyframe(codec, &encoded.bytes),
                    "forced keyframe mechanism did not emit a keyframe"
                );
            } else if index == 31 {
                following_encode_ms = encode_ms;
                following_frame_bytes = encoded.bytes.len();
            } else if index > 1 && !crate::codec::is_keyframe(codec, &encoded.bytes) {
                nonkey_bytes += encoded.bytes.len() as u64;
                nonkey_frames += 1;
            }
        }
        forced_keyframe_encode_ms.sort_by(f64::total_cmp);
        let forced_keyframe_total_bytes: usize = forced_keyframe_bytes.iter().sum();
        KeyframeMechanismBenchmark {
            codec: codec.id().into(),
            bitrate_kbps,
            mechanism: if restart {
                "session_restart"
            } else {
                "per_frame_option"
            },
            forced_keyframe_encode_ms: percentile(&forced_keyframe_encode_ms, 0.50),
            forced_keyframe_bytes: forced_keyframe_total_bytes / forced_keyframe_bytes.len().max(1),
            following_encode_ms,
            following_frame_bytes,
            nonkey_average_bytes: nonkey_bytes as f64 / nonkey_frames.max(1) as f64,
            wire_bytes,
        }
    }

    fn percentile(sorted: &[f64], fraction: f64) -> f64 {
        sorted[((sorted.len() as f64 * fraction).ceil() as usize).saturating_sub(1)]
    }

    fn synthetic_bgra_frame(width: u32, height: u32, index: usize, scenario: Scenario) -> Vec<u8> {
        let width = width as usize;
        let height = height as usize;
        let mut pixels = vec![0_u8; width * height * 4];
        let scroll = match scenario {
            Scenario::Idle => 0,
            Scenario::ShortScroll => index.min(45) * 9,
            Scenario::SustainedScroll | Scenario::KeyframeBurst | Scenario::Dynamic => index * 11,
            Scenario::DenseMotion => 0,
        };
        for y in 0..height {
            let source_y = y + scroll;
            for x in 0..width {
                let offset = (y * width + x) * 4;
                let text_cell = ((x / 8) + (source_y / 12) * 173) % 29;
                let text_row = source_y % 12;
                let text_col = x % 8;
                let glyph_on = text_row > 1
                    && text_row < 10
                    && text_col > 0
                    && text_col < 7
                    && (((text_cell as u32)
                        .wrapping_mul(1103515245)
                        .wrapping_add((text_row * 31 + text_col * 17) as u32))
                        & 7)
                        < 3;
                let desktop = if (source_y / 18) % 2 == 0 { 218 } else { 204 };
                let mut blue = desktop;
                let mut green = desktop;
                let mut red = desktop;
                if glyph_on {
                    blue = 32;
                    green = 34;
                    red = 38;
                }
                if matches_scenario(scenario, Scenario::DenseMotion) {
                    // Dense full-frame motion of a fixed, detailed scene: unlike per-frame random
                    // noise this remains motion-compensable while stressing prediction everywhere.
                    let nx = x.wrapping_add(index * 5) as u32;
                    let ny = y.wrapping_add(index * 3) as u32;
                    let hash = nx
                        .wrapping_mul(1664525)
                        .wrapping_add(ny.wrapping_mul(1013904223))
                        .rotate_left(ny & 7);
                    let large_shape = ((nx / 96).wrapping_add(ny / 72) & 1) as u8 * 88;
                    blue = (hash >> 24) as u8 / 3 + large_shape / 2;
                    green = ((hash >> 12) as u8).saturating_add(large_shape / 3) / 2;
                    red = ((hash >> 4) as u8).saturating_add(large_shape) / 2;
                    let moving_x = ((index * 19) % (width + 320)) as i32 - 160;
                    let moving_y = ((index * 13) % (height + 240)) as i32 - 120;
                    if (x as i32 - moving_x).abs() < 160 && (y as i32 - moving_y).abs() < 120 {
                        blue = 235;
                        green = 90 + ((x + y) % 80) as u8;
                        red = 36;
                    }
                }
                pixels[offset] = blue;
                pixels[offset + 1] = green;
                pixels[offset + 2] = red;
                pixels[offset + 3] = 255;
            }
        }
        pixels
    }

    fn matches_scenario(left: Scenario, right: Scenario) -> bool {
        std::mem::discriminant(&left) == std::mem::discriminant(&right)
    }
}
