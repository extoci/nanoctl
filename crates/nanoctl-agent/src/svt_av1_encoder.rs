use std::ffi::{c_char, c_int, c_void};
use std::ptr::NonNull;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use openh264::formats::YUVSource;

use super::{EncodedFrame, FrameEncoder, I420Frame, PixelFormat, RgbaFrame};

unsafe extern "C" {
    fn nano_svt_av1_open(
        width: c_int,
        height: c_int,
        kbps: c_int,
        fps: c_int,
        preset: c_int,
        library: *const c_char,
    ) -> *mut c_void;
    fn nano_svt_av1_close(context: *mut c_void);
    fn nano_svt_av1_bitrate(context: *mut c_void, kbps: c_int) -> c_int;
    fn nano_svt_av1_reconfigure(context: *mut c_void, kbps: c_int, preset: c_int) -> c_int;
    fn nano_svt_av1_encode(
        context: *mut c_void,
        y: *const u8,
        u: *const u8,
        v: *const u8,
        pts: i64,
        keyframe: c_int,
        bytes: *mut *const u8,
    ) -> c_int;
}

fn default_preset(dimensions: (u32, u32)) -> c_int {
    if let Ok(value) = std::env::var("NANOCTL_SVT_AV1_PRESET")
        && let Ok(preset) = value.parse::<i32>()
    {
        return preset;
    }
    // Preset 10 is the measured realtime point for low-delay 1080p60 software
    // encoding on an eight-core-class host; smaller frames can afford preset 8.
    if u64::from(dimensions.0) * u64::from(dimensions.1) >= 1920 * 1080 {
        10
    } else {
        8
    }
}

/// Encode-time-driven preset adaptation. The static resolution-based preset
/// guess cannot know the host's CPU power, and the software encoder is
/// precisely the fallback for hosts without modern GPUs — older, weaker
/// machines with the widest variance. The controller measures wall encode
/// time per frame and walks the preset toward the slowest (best-quality) one
/// that still fits 70% of the frame interval: overload steps are fast
/// because dropped frames are the worst outcome; quality steps are slow and
/// need sustained headroom because every switch costs a forced keyframe.
struct AdaptivePreset {
    current: c_int,
    floor: c_int,
    ceil: c_int,
    budget_ns: u64,
    ema_ns: f64,
    over: u32,
    under: u32,
    since_switch: u32,
    enabled: bool,
    /// Bitmask of presets this controller has stepped *up* from. Re-entering
    /// one of them downward requires dramatic headroom, because the up-step
    /// already proved the machine could not sustain that preset on real
    /// content. Without this memory a host whose per-preset cost ratio
    /// straddles the budget oscillates quality forever (measured cost ratio
    /// p8 -> p6 is ~3-4x, wide enough to straddle a 0.5-only threshold).
    up_from: u32,
}

impl AdaptivePreset {
    fn new(initial: c_int, max_fps: u16, enabled: bool) -> Self {
        let interval_ns = 1_000_000_000_u64 / u64::from(max_fps.max(1));
        Self {
            current: initial,
            floor: 6,
            ceil: 12,
            budget_ns: interval_ns * 7 / 10,
            ema_ns: 0.0,
            over: 0,
            under: 0,
            since_switch: 0,
            enabled,
            up_from: 0,
        }
    }

    /// Feeds one encode wall time; returns the new preset when a switch is due.
    fn observe(&mut self, encode_ns: u64) -> Option<c_int> {
        if !self.enabled {
            return None;
        }
        self.ema_ns = if self.ema_ns == 0.0 {
            encode_ns as f64
        } else {
            self.ema_ns.mul_add(0.95, encode_ns as f64 * 0.05)
        };
        self.since_switch += 1;
        let budget = self.budget_ns as f64;
        if self.ema_ns > budget {
            self.over += 1;
            self.under = 0;
        } else if self.ema_ns < budget * self.under_threshold() {
            // Strict headroom gate: the next-slower preset costs roughly 1.4x
            // per step, so 0.5 means the stepped-down encoder is predicted to
            // use at most ~70% of the frame budget. The margin is deliberate:
            // encode time rises with content difficulty, and a down-step that
            // only fits easy content would drop frames the moment the scene
            // gets hard. Quality upgrades should only happen when headroom is
            // unambiguous; overload protection reacts at 100% regardless.
            self.under += 1;
            self.over = 0;
        } else {
            self.over = 0;
            self.under = 0;
        }
        if self.over >= 45 && self.current < self.ceil && self.since_switch >= 45 {
            if (0..31).contains(&self.current) {
                self.up_from |= 1 << self.current;
            }
            self.current += 1;
            self.since_switch = 0;
            self.over = 0;
            self.under = 0;
            return Some(self.current);
        }
        if self.under >= 300 && self.current > self.floor && self.since_switch >= 300 {
            self.current -= 1;
            self.since_switch = 0;
            self.over = 0;
            self.under = 0;
            return Some(self.current);
        }
        None
    }

    /// Headroom ratio a frame must beat to count toward a down-step. First
    /// visits to a slower preset need 0.5; re-entering a preset this machine
    /// already failed to sustain needs 0.25 so a borderline host settles one
    /// step higher instead of oscillating.
    fn under_threshold(&self) -> f64 {
        let target = self.current - 1;
        if (0..31).contains(&target) && self.up_from & (1 << target) != 0 {
            0.25
        } else {
            0.5
        }
    }
}

struct Active {
    handle: NonNull<c_void>,
    dimensions: (u32, u32),
}

impl Active {
    fn new(dimensions: (u32, u32), bitrate_kbps: u32, max_fps: u16) -> Result<Self> {
        let (width, height) = dimensions;
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            bail!("SVT-AV1 dimensions must be non-zero and even");
        }
        // Deployment override: Windows library search covers the executable
        // directory but not PATH, and some installations stage the shared
        // library elsewhere. NUL-terminated on the spot; the pointer only
        // needs to outlive the open call.
        let library = std::env::var("NANOCTL_SVT_AV1_LIBRARY")
            .ok()
            .filter(|value| !value.is_empty())
            .and_then(|value| std::ffi::CString::new(value).ok());
        let library_ptr = library
            .as_ref()
            .map_or(std::ptr::null(), |value| value.as_ptr());
        // SAFETY: Only scalar parameters enter the shim. A successful open transfers
        // ownership of one opaque encoder to us.
        let handle = unsafe {
            nano_svt_av1_open(
                width.try_into().context("SVT-AV1 width overflows")?,
                height.try_into().context("SVT-AV1 height overflows")?,
                bitrate_kbps
                    .try_into()
                    .context("SVT-AV1 bitrate overflows")?,
                max_fps.into(),
                default_preset(dimensions),
                library_ptr,
            )
        };
        Ok(Self {
            handle: NonNull::new(handle).context(
                "system libSvtAv1Enc is missing, ABI-incompatible, or could not initialize",
            )?,
            dimensions,
        })
    }

    fn encode(&mut self, yuv: &I420Frame, pts: i64, keyframe: bool) -> Result<Vec<u8>> {
        if yuv.dimensions() != (self.dimensions.0 as usize, self.dimensions.1 as usize) {
            bail!("I420 buffer does not match SVT-AV1 dimensions");
        }
        let mut bytes = std::ptr::null();
        // SAFETY: All three planes match this encoder's dimensions and remain alive during
        // the synchronous call. The shim copies input; output remains valid until its next
        // call, so it is copied into an owned Vec before returning.
        let length = unsafe {
            nano_svt_av1_encode(
                self.handle.as_ptr(),
                yuv.y().as_ptr(),
                yuv.u().as_ptr(),
                yuv.v().as_ptr(),
                pts,
                keyframe.into(),
                &mut bytes,
            )
        };
        if length <= 0 || bytes.is_null() {
            bail!("SVT-AV1 failed to produce an immediate temporal unit: {length}");
        }
        // SAFETY: The shim returns length bytes in its own reused buffer; copy them before
        // another encode can invalidate the pointer.
        Ok(unsafe { std::slice::from_raw_parts(bytes, length as usize) }.to_vec())
    }

    fn apply_bitrate(&mut self, kbps: u32) -> Result<()> {
        // SAFETY: The handle is exclusively borrowed and the shim consumes one scalar.
        let result = unsafe {
            nano_svt_av1_bitrate(
                self.handle.as_ptr(),
                kbps.try_into().context("SVT-AV1 bitrate overflows")?,
            )
        };
        if result < 0 {
            bail!("SVT-AV1 bitrate reinit failed: {result}");
        }
        Ok(())
    }

    fn apply_reconfigure(&mut self, kbps: u32, preset: c_int) -> Result<()> {
        // SAFETY: The handle is exclusively borrowed and the shim consumes scalars.
        let result = unsafe {
            nano_svt_av1_reconfigure(
                self.handle.as_ptr(),
                kbps.try_into().context("SVT-AV1 bitrate overflows")?,
                preset,
            )
        };
        if result < 0 {
            bail!("SVT-AV1 preset reinit failed: {result}");
        }
        Ok(())
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        // SAFETY: This is the sole owner; close releases the encoder before its library.
        unsafe { nano_svt_av1_close(self.handle.as_ptr()) };
    }
}

/// Software AV1 encoder backed by a runtime-loaded libSvtAv1Enc. The shim
/// degrades gracefully when the library is absent, so binaries can compile
/// this in without a hard dependency: hosts with AV1 hardware encoders still
/// prefer those, and hosts without them withdraw AV1 exactly as before.
pub struct SvtAv1Encoder {
    active: Active,
    bitrate_kbps: u32,
    max_fps: u16,
    force_idr: bool,
    pts: i64,
    yuv: Option<I420Frame>,
    color_convert_ns: u64,
    adaptive: AdaptivePreset,
}

impl SvtAv1Encoder {
    pub fn new(bitrate_kbps: u32, max_fps: u16, dimensions: (u32, u32)) -> Result<Self> {
        let initial = default_preset(dimensions);
        // An explicit preset pin means the user owns the speed/quality
        // tradeoff; adaptation would override their intent.
        let pinned = std::env::var("NANOCTL_SVT_AV1_PRESET").is_ok();
        let adaptive_off = std::env::var("NANOCTL_SVT_AV1_ADAPTIVE").is_ok_and(|v| v == "0");
        Ok(Self {
            active: Active::new(dimensions, bitrate_kbps, max_fps)?,
            bitrate_kbps,
            max_fps,
            force_idr: true,
            pts: 0,
            yuv: None,
            color_convert_ns: 0,
            adaptive: AdaptivePreset::new(initial, max_fps, !pinned && !adaptive_off),
        })
    }

    fn ensure_dimensions(&mut self, dimensions: (u32, u32)) -> Result<()> {
        if self.active.dimensions != dimensions {
            self.active = Active::new(dimensions, self.bitrate_kbps, self.max_fps)?;
            self.yuv = None;
            self.force_idr = true;
            let pinned = std::env::var("NANOCTL_SVT_AV1_PRESET").is_ok();
            let adaptive_off = std::env::var("NANOCTL_SVT_AV1_ADAPTIVE").is_ok_and(|v| v == "0");
            self.adaptive =
                AdaptivePreset::new(default_preset(dimensions), self.max_fps, !pinned && !adaptive_off);
        }
        if self.yuv.is_none() {
            self.yuv = Some(I420Frame::new(
                dimensions.0 as usize,
                dimensions.1 as usize,
            )?);
        }
        Ok(())
    }

    fn encode_inner(&mut self, image: &RgbaFrame<'_>, format: PixelFormat) -> Result<EncodedFrame> {
        let dimensions = (image.width(), image.height());
        self.ensure_dimensions(dimensions)?;
        let color_started = Instant::now();
        let yuv = self.yuv.as_mut().context("I420 buffer is unavailable")?;
        yuv.read_pixels(image.as_raw(), format)?;
        self.color_convert_ns = color_started.elapsed().as_nanos() as u64;

        self.finish_encode()
    }

    /// Shared tail once the persistent I420 image is filled by whichever input
    /// path ran: RGBA conversion or a direct native-plane copy.
    fn finish_encode(&mut self) -> Result<EncodedFrame> {
        let dimensions = self.active.dimensions;
        let keyframe = std::mem::take(&mut self.force_idr);
        let encode_started = Instant::now();
        let yuv = self.yuv.as_ref().context("I420 buffer is unavailable")?;
        let bytes = self.active.encode(yuv, self.pts, keyframe)?;
        let encode_ns = encode_started.elapsed().as_nanos() as u64;
        self.pts += 1;
        if keyframe {
            // Intra-only keyframes cost 3-6x a delta frame; feeding them into
            // the adaptation signal would false-trigger speed steps.
        } else if let Some(preset) = self.adaptive.observe(encode_ns) {
            // debug rather than info: media-bench writes machine-readable
            // JSON to stdout, and per-run adaptation events are diagnostic
            // detail, not operational signal.
            tracing::debug!(
                preset,
                encode_ms = encode_ns / 1_000_000,
                "SVT-AV1 adaptive preset switch"
            );
            self.active.apply_reconfigure(self.bitrate_kbps, preset)?;
            self.force_idr = true;
        }
        Ok(EncodedFrame {
            bytes,
            width: dimensions.0,
            height: dimensions.1,
        })
    }
}

impl FrameEncoder for SvtAv1Encoder {
    fn force_keyframe(&mut self) {
        self.force_idr = true;
    }

    fn set_bitrate(&mut self, target_kbps: u32) -> Result<()> {
        self.active.apply_bitrate(target_kbps)?;
        self.bitrate_kbps = target_kbps;
        // The shim reinitialises the encoder for a bitrate change; the first
        // frame out of a fresh encoder must be a keyframe or the reference
        // chain the decoder holds is meaningless.
        self.force_idr = true;
        Ok(())
    }

    /// Zero-copy capture path: the macOS capture is already NV12, and I420
    /// shares its luma plane exactly. Copying planes directly costs a fraction
    /// of the NV12 -> BGRA -> I420 roundtrip the CPU fallback otherwise pays
    /// twice per frame — measured preprocessing dominates the software encode
    /// pipeline at ~3ms/frame on an M4 Pro at 1600x1200.
    fn encode_native_macos(
        &mut self,
        frame: &super::NativeVideoFrame,
    ) -> Result<Option<EncodedFrame>> {
        let dimensions = frame.dimensions();
        self.ensure_dimensions(dimensions)?;
        let color_started = Instant::now();
        let yuv = self.yuv.as_mut().context("I420 buffer is unavailable")?;
        frame.copy_nv12_into(yuv)?;
        self.color_convert_ns = color_started.elapsed().as_nanos() as u64;
        Ok(Some(self.finish_encode()?))
    }

    fn color_convert_ns(&self) -> u64 {
        self.color_convert_ns
    }

    fn encode_format(
        &mut self,
        image: &RgbaFrame<'_>,
        format: PixelFormat,
    ) -> Result<EncodedFrame> {
        self.encode_inner(image, format)
    }

    fn encode(&mut self, image: &RgbaFrame<'_>) -> Result<EncodedFrame> {
        self.encode_inner(image, PixelFormat::Rgba)
    }

    fn software_backend(&self) -> (&'static str, &'static str) {
        ("SVT-AV1", "software-svt-av1")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_scales_with_resolution() {
        assert_eq!(default_preset((64, 64)), 8);
        assert_eq!(default_preset((1920, 1080)), 10);
    }

    fn moving_frame(width: u32, height: u32, frame: u32) -> Vec<u8> {
        let mut rgba = vec![0u8; width as usize * height as usize * 4];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let offset = (y * width as usize + x) * 4;
                rgba[offset] = ((x + frame as usize) % 256) as u8;
                rgba[offset + 1] = ((y * 3 + frame as usize * 5) % 256) as u8;
                rgba[offset + 2] = ((x * y / 4 + frame as usize) % 256) as u8;
                rgba[offset + 3] = 255;
            }
        }
        rgba
    }

    /// Encodes real frames when libSvtAv1Enc is installed; skips cleanly where
    /// it is not, so machines without the library still run the test suite.
    #[test]
    fn encodes_parseable_temporal_units_with_forced_keyframes() {
        let (width, height) = (64, 64);
        let mut encoder = match SvtAv1Encoder::new(500, 60, (width, height)) {
            Ok(encoder) => encoder,
            Err(_) => return,
        };
        let mut outputs = Vec::new();
        for frame in 0..12u32 {
            if frame == 6 {
                encoder.force_keyframe();
            }
            let rgba = moving_frame(width, height, frame);
            let image = crate::display::RgbaFrame::from_raw(width, height, &rgba).unwrap();
            let encoded = encoder.encode(&image).expect("encode must succeed");
            outputs.push(encoded.bytes);
        }
        assert_eq!(outputs.len(), 12);
        let first = crate::codec::inspect_av1_access_unit(&outputs[0]).expect("first unit parses");
        assert!(first.coded_keyframe, "first frame must be a keyframe");
        assert!(
            first.sequence_header.is_some(),
            "first unit must carry the sequence header"
        );
        let sixth = crate::codec::inspect_av1_access_unit(&outputs[6]).expect("forced unit parses");
        assert!(sixth.coded_keyframe, "forced keyframe must be coded as one");
        for (index, bytes) in outputs.iter().enumerate() {
            let info = crate::codec::inspect_av1_access_unit(bytes)
                .unwrap_or_else(|error| panic!("temporal unit {index} must parse: {error}"));
            assert!(info.frames >= 1, "temporal unit {index} must code a frame");
        }
        crate::codec::is_keyframe(crate::codec::VideoCodec::Av1, &outputs[0]);
        assert!(crate::codec::is_keyframe(
            crate::codec::VideoCodec::Av1,
            &outputs[0]
        ));
        assert!(!crate::codec::is_keyframe(
            crate::codec::VideoCodec::Av1,
            &outputs[1]
        ));
    }

    #[test]
    fn bitrate_retarget_keeps_encoding() {
        let (width, height) = (64, 64);
        let mut encoder = match SvtAv1Encoder::new(500, 60, (width, height)) {
            Ok(encoder) => encoder,
            Err(_) => return,
        };
        for frame in 0..6u32 {
            let rgba = moving_frame(width, height, frame);
            let image = crate::display::RgbaFrame::from_raw(width, height, &rgba).unwrap();
            encoder.encode(&image).expect("encode must succeed");
        }
        encoder
            .set_bitrate(1200)
            .expect("bitrate reinit must succeed");
        let rgba = moving_frame(width, height, 7);
        let image = crate::display::RgbaFrame::from_raw(width, height, &rgba).unwrap();
        let encoded = encoder
            .encode(&image)
            .expect("post-reinit encode must succeed");
        let info = crate::codec::inspect_av1_access_unit(&encoded.bytes).expect("unit parses");
        assert!(info.coded_keyframe, "reinit must restart with a keyframe");
    }

    #[test]
    fn adaptive_preset_steps_up_fast_under_sustained_overload() {
        let mut adaptive = AdaptivePreset::new(10, 60, true);
        // budget at 60fps: 16.67ms * 0.7 = 11.67ms. 13ms encode times are over.
        let mut switched = None;
        for _ in 0..45 {
            if let Some(preset) = adaptive.observe(13_000_000) {
                switched = Some(preset);
            }
        }
        assert_eq!(
            switched,
            Some(11),
            "must step up after 45 sustained over-budget frames"
        );
    }

    #[test]
    fn adaptive_preset_does_not_react_to_brief_spikes() {
        let mut adaptive = AdaptivePreset::new(10, 60, true);
        // Mostly-fast frames with a periodic slow spike (scene cut, keyframe
        // noise): the EMA stays under budget, so nothing may ever switch.
        for frame in 0..600u32 {
            let encode_ns = if frame % 30 == 0 {
                13_000_000
            } else {
                5_000_000
            };
            if let Some(preset) = adaptive.observe(encode_ns) {
                assert!(
                    preset <= 10,
                    "brief spikes must never trigger a speed step: got {preset}"
                );
            }
        }
    }

    #[test]
    fn adaptive_preset_switches_up_when_most_frames_are_slow() {
        let mut adaptive = AdaptivePreset::new(10, 60, true);
        // 29 of 30 frames over budget: even with occasional fast frames the
        // EMA stays over and adaptation must eventually fire.
        let mut switched = None;
        for frame in 0..600u32 {
            let encode_ns = if frame % 30 == 0 {
                5_000_000
            } else {
                13_000_000
            };
            if let Some(preset) = adaptive.observe(encode_ns) {
                switched = Some(preset);
                break;
            }
        }
        assert_eq!(
            switched,
            Some(11),
            "sustained overload must adapt even with occasional fast frames"
        );
    }

    #[test]
    fn adaptive_preset_steps_down_only_with_sustained_headroom() {
        let mut adaptive = AdaptivePreset::new(10, 60, true);
        // budget 11.67ms; under-threshold is 55% = 6.4ms. 5ms qualifies.
        for _ in 0..299 {
            assert_eq!(
                adaptive.observe(5_000_000),
                None,
                "must not step down early"
            );
        }
        let switched = adaptive.observe(5_000_000);
        assert_eq!(
            switched,
            Some(9),
            "must step down after 300 sustained headroom frames"
        );
    }

    #[test]
    fn adaptive_preset_respects_bounds_and_disabled() {
        let mut adaptive = AdaptivePreset::new(12, 60, true);
        for _ in 0..200 {
            assert_ne!(
                adaptive.observe(20_000_000),
                Some(13),
                "never exceeds ceil 12"
            );
        }
        let mut disabled = AdaptivePreset::new(10, 60, false);
        for _ in 0..400 {
            assert_eq!(
                disabled.observe(20_000_000),
                None,
                "disabled never switches"
            );
        }
        let mut floored = AdaptivePreset::new(6, 60, true);
        for _ in 0..400 {
            assert_eq!(floored.observe(1_000_000), None, "never goes below floor 6");
        }
    }

    #[test]
    fn adaptive_preset_does_not_oscillate_after_forced_up_step() {
        // Borderline host: preset 7 fits easily (5ms, under half the 11.67ms
        // budget) but preset 6 does not (13ms, over budget). Without memory of
        // the forced up-step the controller would bounce 7 -> 6 -> 7 forever;
        // after the first rescue it must demand dramatic headroom before
        // re-entering 6, so the host settles at 7.
        let mut adaptive = AdaptivePreset::new(7, 60, true);
        // Settle at 7 with headroom, accumulate the 300 under-frames.
        let mut switch = None;
        for _ in 0..400 {
            if let Some(preset) = adaptive.observe(5_000_000) {
                switch = Some(preset);
                break;
            }
        }
        assert_eq!(switch, Some(6), "first down-step fires at 0.5 threshold");
        // Preset 6 is over budget; the controller must rescue back up fast.
        let mut switch = None;
        for _ in 0..200 {
            if let Some(preset) = adaptive.observe(13_000_000) {
                switch = Some(preset);
                break;
            }
        }
        assert_eq!(switch, Some(7), "forced up-step rescues the overload");
        // Same 5ms headroom as before: 45% of budget, which no longer counts
        // as headroom toward re-entering 6 (0.25 required). Must never switch.
        for _ in 0..900 {
            assert_eq!(
                adaptive.observe(5_000_000),
                None,
                "no re-entry into a preset the host already failed"
            );
        }
        // Dramatic headroom (2ms = 17% of budget) does re-enter eventually.
        let mut reentered = false;
        for _ in 0..400 {
            if adaptive.observe(2_000_000) == Some(6) {
                reentered = true;
                break;
            }
        }
        assert!(reentered, "dramatic headroom still earns the quality step");
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features svt-av1 bitrate_retarget_cost -- --ignored --nocapture"]
    fn bitrate_retarget_cost() {
        // Congestion control retargets bitrate mid-stream, and SVT-AV1 has no
        // dynamic reconfiguration: every retarget is a full encoder teardown
        // and recreate on the encode thread. This measures what that costs at
        // realistic dimensions so the transport's adaptation policy can be
        // weighed against real numbers instead of guesses.
        let (width, height) = (1920, 1080);
        let mut encoder = match SvtAv1Encoder::new(15000, 60, (width, height)) {
            Ok(encoder) => encoder,
            Err(_) => return,
        };
        for frame in 0..10u32 {
            let rgba = moving_frame(width, height, frame);
            let image = crate::display::RgbaFrame::from_raw(width, height, &rgba).unwrap();
            encoder.encode(&image).expect("warmup encode must succeed");
        }
        for target in [8000u32, 4000, 15000] {
            let retarget_started = std::time::Instant::now();
            encoder.set_bitrate(target).expect("retarget must succeed");
            let retarget_elapsed = retarget_started.elapsed();
            let rgba = moving_frame(width, height, 11);
            let image = crate::display::RgbaFrame::from_raw(width, height, &rgba).unwrap();
            let first_started = std::time::Instant::now();
            encoder
                .encode(&image)
                .expect("post-retarget encode must succeed");
            let first_elapsed = first_started.elapsed();
            eprintln!(
                "retarget to {target} kbps: reinit {:?}, first post-retarget encode {:?}",
                retarget_elapsed, first_elapsed
            );
        }
    }
}
