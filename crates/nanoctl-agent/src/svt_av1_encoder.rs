use std::ffi::{c_int, c_void};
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
        realtime: c_int,
        bt709: c_int,
        library: *const c_void,
    ) -> *mut c_void;
    fn nano_svt_av1_close(context: *mut c_void);
    fn nano_svt_av1_set_bitrate(context: *mut c_void, kbps: c_int) -> c_int;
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

fn full_hd_or_larger(dimensions: (u32, u32)) -> bool {
    u64::from(dimensions.0) * u64::from(dimensions.1) >= 1920 * 1080
}

fn realtime(dimensions: (u32, u32)) -> bool {
    match std::env::var("NANOCTL_SVT_AV1_RTC").as_deref() {
        Ok("0") => false,
        Ok("1") => true,
        _ => full_hd_or_larger(dimensions),
    }
}

fn resolution_preset(dimensions: (u32, u32), realtime: bool) -> c_int {
    // Spend part of RTC's speedup on the next higher quality preset.
    if !full_hd_or_larger(dimensions) {
        8
    } else if realtime {
        9
    } else {
        10
    }
}

/// Only delta frames contribute to the estimate. A preset switch costs a
/// keyframe, so require substantially more evidence for a quality upgrade.
struct AdaptivePreset {
    current: c_int,
    floor: c_int,
    overloaded: u16,
    budget_ns: f64,
    ema_ns: f64,
    over: u16,
    under: u16,
    enabled: bool,
}

impl AdaptivePreset {
    fn configured(dimensions: (u32, u32), max_fps: u16) -> Self {
        let pinned = std::env::var("NANOCTL_SVT_AV1_PRESET")
            .ok()
            .and_then(|value| value.parse::<c_int>().ok())
            .filter(|preset| (0..=13).contains(preset));
        let rtc = realtime(dimensions);
        let initial = pinned.unwrap_or_else(|| resolution_preset(dimensions, rtc));
        let enabled =
            pinned.is_none() && std::env::var("NANOCTL_SVT_AV1_ADAPTIVE").as_deref() == Ok("1");
        Self::new(initial, max_fps, enabled, rtc)
    }

    fn new(current: c_int, max_fps: u16, enabled: bool, rtc: bool) -> Self {
        Self {
            current,
            // SVT 4 clamps RTC presets below 7 to 7. A redundant rebuild
            // would send another keyframe with no gain in quality.
            floor: if rtc { 7 } else { 6 },
            overloaded: 0,
            budget_ns: 700_000_000.0 / f64::from(max_fps.max(1)),
            ema_ns: 0.0,
            over: 0,
            under: 0,
            enabled,
        }
    }

    fn switched(&mut self, preset: c_int) {
        if preset > self.current {
            self.overloaded |= 1 << self.current;
        }
        self.current = preset;
        self.ema_ns = 0.0;
    }

    fn has_headroom(&self) -> bool {
        if self.current <= self.floor {
            return false;
        }
        let retry = self.overloaded & (1 << (self.current - 1)) != 0;
        self.ema_ns < self.budget_ns * if retry { 0.25 } else { 0.5 }
    }

    fn observe(&mut self, encode_ns: u64) -> Option<c_int> {
        if !self.enabled {
            return None;
        }
        self.ema_ns = if self.ema_ns == 0.0 {
            encode_ns as f64
        } else {
            self.ema_ns.mul_add(0.95, encode_ns as f64 * 0.05)
        };
        if self.current < 12 && self.ema_ns > self.budget_ns {
            self.under = 0;
            self.over += 1;
            if self.over == 45 {
                self.over = 0;
                return Some(self.current + 1);
            }
        } else if self.has_headroom() {
            self.over = 0;
            self.under += 1;
            if self.under == 300 {
                self.under = 0;
                return Some(self.current - 1);
            }
        } else {
            self.over = 0;
            self.under = 0;
        }
        None
    }
}

struct Active {
    handle: NonNull<c_void>,
    dimensions: (u32, u32),
    bt709: bool,
}

impl Active {
    fn new(
        dimensions: (u32, u32),
        bitrate_kbps: u32,
        max_fps: u16,
        preset: c_int,
        bt709: bool,
    ) -> Result<Self> {
        let (width, height) = dimensions;
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            bail!("SVT-AV1 dimensions must be non-zero and even");
        }
        let library = std::env::var_os("NANOCTL_SVT_AV1_LIBRARY").filter(|path| !path.is_empty());
        #[cfg(windows)]
        let library = library.map(|path| {
            use std::os::windows::ffi::OsStrExt;
            path.encode_wide().chain([0]).collect::<Vec<_>>()
        });
        #[cfg(unix)]
        let library = library.map(|path| {
            use std::os::unix::ffi::OsStringExt;
            let mut bytes = path.into_vec();
            bytes.push(0);
            bytes
        });
        // SAFETY: The native, NUL-terminated path stays alive through open.
        // A successful open transfers ownership of one opaque encoder to us.
        let handle = unsafe {
            nano_svt_av1_open(
                width.try_into().context("SVT-AV1 width overflows")?,
                height.try_into().context("SVT-AV1 height overflows")?,
                bitrate_kbps
                    .try_into()
                    .context("SVT-AV1 bitrate overflows")?,
                max_fps.into(),
                preset,
                realtime(dimensions).into(),
                bt709.into(),
                library
                    .as_ref()
                    .map_or(std::ptr::null(), |path| path.as_ptr().cast()),
            )
        };
        Ok(Self {
            handle: NonNull::new(handle).context(if library.is_some() {
                "cannot load or initialize SVT-AV1 with NANOCTL_SVT_AV1_LIBRARY"
            } else {
                "system libSvtAv1Enc is missing, ABI-incompatible, or could not initialize"
            })?,
            dimensions,
            bt709,
        })
    }

    fn set_bitrate(&mut self, target_kbps: u32) -> Result<()> {
        let kbps = target_kbps
            .try_into()
            .context("SVT-AV1 bitrate overflows")?;
        // SAFETY: the handle is a live encoder; the shim queues the retarget
        // onto the next input frame.
        if unsafe { nano_svt_av1_set_bitrate(self.handle.as_ptr(), kbps) } != 0 {
            bail!("SVT-AV1 rejected the bitrate retarget");
        }
        Ok(())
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
    adaptive: AdaptivePreset,
    bitrate_kbps: u32,
    max_fps: u16,
    force_idr: bool,
    pts: i64,
    yuv: Option<I420Frame>,
    color_convert_ns: u64,
    #[cfg(target_os = "macos")]
    direct_nv12: bool,
}

impl SvtAv1Encoder {
    pub fn new(bitrate_kbps: u32, max_fps: u16, dimensions: (u32, u32)) -> Result<Self> {
        let adaptive = AdaptivePreset::configured(dimensions, max_fps);
        Ok(Self {
            active: Active::new(dimensions, bitrate_kbps, max_fps, adaptive.current, false)?,
            adaptive,
            bitrate_kbps,
            max_fps,
            force_idr: true,
            pts: 0,
            yuv: None,
            color_convert_ns: 0,
            #[cfg(target_os = "macos")]
            direct_nv12: std::env::var("NANOCTL_SVT_AV1_DIRECT_NV12").as_deref() == Ok("1"),
        })
    }

    fn encode_planes(
        &mut self,
        dimensions: (u32, u32),
        bt709: bool,
        fill: impl FnOnce(&mut I420Frame) -> Result<()>,
    ) -> Result<EncodedFrame> {
        // The sequence header describes the matrix. ScreenCaptureKit supplies
        // BT.709 while the existing CPU conversion uses BT.601 coefficients.
        if self.active.dimensions != dimensions || self.active.bt709 != bt709 {
            let adaptive = AdaptivePreset::configured(dimensions, self.max_fps);
            self.active = Active::new(
                dimensions,
                self.bitrate_kbps,
                self.max_fps,
                adaptive.current,
                bt709,
            )?;
            self.adaptive = adaptive;
            self.yuv = None;
            self.force_idr = true;
        }
        let color_started = Instant::now();
        if self.yuv.is_none() {
            self.yuv = Some(I420Frame::new(
                dimensions.0 as usize,
                dimensions.1 as usize,
            )?);
        }
        let yuv = self.yuv.as_mut().context("I420 buffer is unavailable")?;
        fill(yuv)?;
        self.color_convert_ns += color_started.elapsed().as_nanos() as u64;

        let keyframe = std::mem::take(&mut self.force_idr);
        let started = (self.adaptive.enabled && !keyframe).then(Instant::now);
        let bytes = self.active.encode(yuv, self.pts, keyframe)?;
        self.pts += 1;
        if let Some(started) = started
            && let Some(preset) = self.adaptive.observe(started.elapsed().as_nanos() as u64)
        {
            // Always deliver this frame, even if the optional switch fails.
            match Active::new(dimensions, self.bitrate_kbps, self.max_fps, preset, bt709) {
                Ok(next) => {
                    self.active = next;
                    self.adaptive.switched(preset);
                    self.force_idr = true;
                    tracing::debug!(preset, "SVT-AV1 adaptive preset switch");
                }
                Err(error) => {
                    self.adaptive.enabled = false;
                    tracing::warn!(%error, preset, "keeping current SVT-AV1 preset");
                }
            }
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
        if target_kbps == self.bitrate_kbps {
            return Ok(());
        }
        // Retarget in place through the per-frame rate-change event: the
        // reference chain survives, so no keyframe is forced and no encode
        // gap appears. Measured on the loopback harness, every reconstructed
        // retarget cost a keyframe within 300ms plus encode gaps up to 370ms —
        // the worst possible time for both, exactly when the controller is
        // trying to shed rate. Reconstruction remains for dimension, color
        // and preset changes, which the event mechanism does not cover here.
        match self.active.set_bitrate(target_kbps) {
            Ok(()) => {}
            // Non-RTC configurations (sub-1080p) cannot retarget in place:
            // reconstruct, accepting the forced keyframe the reconfigure
            // exists to avoid.
            Err(_) => {
                self.active = Active::new(
                    self.active.dimensions,
                    target_kbps,
                    self.max_fps,
                    self.adaptive.current,
                    self.active.bt709,
                )?;
                self.bitrate_kbps = target_kbps;
                self.force_idr = true;
                return Ok(());
            }
        }
        self.bitrate_kbps = target_kbps;
        Ok(())
    }

    fn color_convert_ns(&self) -> u64 {
        self.color_convert_ns
    }

    fn encode_format(
        &mut self,
        image: &RgbaFrame<'_>,
        format: PixelFormat,
    ) -> Result<EncodedFrame> {
        self.encode_planes(image.dimensions(), false, |yuv| {
            yuv.read_pixels(image.as_raw(), format)
        })
    }

    #[cfg(target_os = "macos")]
    fn encode_native_macos(
        &mut self,
        frame: &super::NativeVideoFrame,
    ) -> Result<Option<EncodedFrame>> {
        // Direct capture uses a different color matrix and can change rate allocation.
        if !self.direct_nv12 {
            return Ok(None);
        }
        self.encode_planes(frame.dimensions(), true, |yuv| frame.copy_nv12_into(yuv))
            .map(Some)
    }

    fn encode(&mut self, image: &RgbaFrame<'_>) -> Result<EncodedFrame> {
        self.encode_format(image, PixelFormat::Rgba)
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
        assert_eq!(resolution_preset((1280, 720), false), 8);
        assert_eq!(resolution_preset((1920, 1080), false), 10);
        assert_eq!(resolution_preset((1920, 1080), true), 9);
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
        assert!(encoder.set_bitrate(0).is_err());
        let previous = encoder.color_convert_ns();
        let rgba = moving_frame(width, height, 6);
        let image = crate::display::RgbaFrame::from_raw(width, height, &rgba).unwrap();
        encoder
            .encode(&image)
            .expect("old configuration still works");
        assert!(encoder.color_convert_ns() > previous);
        encoder
            .set_bitrate(1200)
            .expect("bitrate reinit must succeed");
        let rgba = moving_frame(width, height, 7);
        let image = crate::display::RgbaFrame::from_raw(width, height, &rgba).unwrap();
        let encoded = encoder
            .encode(&image)
            .expect("post-reinit encode must succeed");
        let info = crate::codec::inspect_av1_access_unit(&encoded.bytes).expect("unit parses");
        assert!(
            info.coded_keyframe,
            "sub-1080p reconstruction fallback must restart with a keyframe"
        );
    }

    #[test]
    fn rtc_bitrate_retarget_avoids_the_keyframe() {
        // 1080p selects the RTC configuration where the per-frame rate-change
        // event is supported: the retarget must not cost a keyframe.
        let (width, height) = (1920, 1080);
        let mut encoder = match SvtAv1Encoder::new(500, 60, (width, height)) {
            Ok(encoder) => encoder,
            Err(_) => return,
        };
        for frame in 0..4u32 {
            let rgba = moving_frame(width, height, frame);
            let image = crate::display::RgbaFrame::from_raw(width, height, &rgba).unwrap();
            encoder.encode(&image).expect("encode must succeed");
        }
        encoder
            .set_bitrate(1200)
            .expect("retarget must succeed");
        let rgba = moving_frame(width, height, 4);
        let image = crate::display::RgbaFrame::from_raw(width, height, &rgba).unwrap();
        let encoded = encoder
            .encode(&image)
            .expect("post-retarget encode must succeed");
        let info = crate::codec::inspect_av1_access_unit(&encoded.bytes).expect("unit parses");
        assert!(
            !info.coded_keyframe,
            "RTC in-place retarget must keep the reference chain: no keyframe"
        );
    }

    #[test]
    fn adaptive_preset_steps_up_fast_under_sustained_overload() {
        let mut adaptive = AdaptivePreset::new(10, 60, true, true);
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
        let mut adaptive = AdaptivePreset::new(10, 60, true, true);
        // Mostly-fast frames with a periodic slow spike (scene cut, keyframe
        // noise): the EMA stays under budget, so only a quality upgrade is possible.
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
        let mut adaptive = AdaptivePreset::new(10, 60, true, true);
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
        let mut adaptive = AdaptivePreset::new(10, 60, true, true);
        // budget 11.67ms; under-threshold is 50% = 5.83ms. 5ms qualifies.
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
        let mut adaptive = AdaptivePreset::new(12, 60, true, true);
        for _ in 0..200 {
            assert_ne!(
                adaptive.observe(20_000_000),
                Some(13),
                "never exceeds ceil 12"
            );
        }
        let mut disabled = AdaptivePreset::new(10, 60, false, true);
        for _ in 0..400 {
            assert_eq!(
                disabled.observe(20_000_000),
                None,
                "disabled never switches"
            );
        }
        for (rtc, floor) in [(true, 7), (false, 6)] {
            let mut controller = AdaptivePreset::new(8, 60, true, rtc);
            for _ in 0..1000 {
                if let Some(next) = controller.observe(1_000_000) {
                    controller.switched(next);
                }
            }
            assert_eq!(controller.current, floor);
        }
    }

    #[test]
    fn adaptive_preset_requires_extra_headroom_to_retry_an_overloaded_preset() {
        let mut controller = AdaptivePreset::new(8, 60, true, true);
        for (cost, frames, expected) in [
            (5_000_000, 300, 7),
            (13_000_000, 45, 8),
            (5_000_000, 900, 8),
            (2_000_000, 400, 7),
        ] {
            for _ in 0..frames {
                if let Some(next) = controller.observe(cost) {
                    controller.switched(next);
                }
            }
            assert_eq!(controller.current, expected);
        }
    }

    #[test]
    fn bitrate_change_preserves_selected_preset_and_keyframes_skip_feedback() {
        let Ok(mut encoder) = SvtAv1Encoder::new(500, 60, (64, 64)) else {
            return;
        };
        encoder.adaptive = AdaptivePreset::new(10, 60, true, true);
        encoder.set_bitrate(600).unwrap();
        assert_eq!(encoder.adaptive.current, 10);
        let rgba = moving_frame(64, 64, 1);
        let image = RgbaFrame::from_raw(64, 64, &rgba).unwrap();
        let encoded = encoder.encode(&image).unwrap();
        assert!(
            crate::codec::inspect_av1_access_unit(&encoded.bytes)
                .unwrap()
                .coded_keyframe
        );
        assert_eq!(encoder.adaptive.ema_ns, 0.0);
        encoder.encode(&image).unwrap();
        assert!(encoder.adaptive.ema_ns > 0.0);
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features svt-av1 bitrate_retarget_cost -- --ignored --nocapture"]
    fn bitrate_retarget_cost() {
        // Measure the retarget call and the following frame separately. In-place
        // reconfiguration makes both cheap; the reconstruction they replaced
        // cost the rebuild plus a forced keyframe encode.
        // Generate input outside both timed sections.
        let (width, height) = (1920, 1080);
        let mut scene = crate::bench_content::GamingScene::new(width as usize, height as usize, 1);
        let mut encoder = SvtAv1Encoder::new(15000, 60, (width, height))
            .expect("benchmark requires the SVT-AV1 runtime");
        for target in [8000, 4000, 15000] {
            for _ in 0..30 {
                let image = RgbaFrame::from_raw(width, height, scene.next_frame()).unwrap();
                encoder.encode(&image).expect("warmup encode must succeed");
            }
            let image = RgbaFrame::from_raw(width, height, scene.next_frame()).unwrap();
            let retarget_started = Instant::now();
            encoder.set_bitrate(target).expect("retarget must succeed");
            let retarget_elapsed = retarget_started.elapsed();
            let first_started = Instant::now();
            let encoded = encoder
                .encode(&image)
                .expect("post-retarget encode must succeed");
            let first_elapsed = first_started.elapsed();
            let info = crate::codec::inspect_av1_access_unit(&encoded.bytes).expect("unit parses");
            assert!(
                !info.coded_keyframe,
                "in-place retarget must not force a keyframe at {target} kbps"
            );
            eprintln!(
                "retarget to {target} kbps: reconfigure {retarget_elapsed:?}, first encode {first_elapsed:?}, frame {} bytes",
                encoded.bytes.len()
            );
        }
    }

    #[ignore = "timing benchmark: cargo test --release --features svt-av1 retarget_frequency_ratio -- --ignored --nocapture"]
    #[test]
    fn retarget_frequency_ratio() {
        let envu32 = |name, default| {
            std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
        };
        let (width, height) = (envu32("RT_W", 1920), envu32("RT_H", 1080));
        let low = envu32("RT_LOW", 8000);
        let high = envu32("RT_HIGH", 3200);
        let drop_mod = envu32("RT_DROP_MOD", 0); // if N>0, skip every Nth frame (encode clock keeps time)
        let mut scene = crate::bench_content::GamingScene::new(width as usize, height as usize, 1);
        let mut encoder = SvtAv1Encoder::new(15000, 60, (width, height))
            .expect("benchmark requires the SVT-AV1 runtime");
        let mut total_bytes = 0usize;
        let mut weighted_target_kbits = 0f64;
        let mut target = low;
        for frame in 0..300u32 {
            if frame > 0 && frame % 15 == 0 {
                target = if target == low { high } else { low };
                encoder.set_bitrate(target).expect("retarget must succeed");
            }
            if drop_mod > 0 && frame % drop_mod == 0 {
                // A dropped capture never reaches the encoder; the bit budget
                // for it is simply unspent, exactly like the live pacer.
                weighted_target_kbits += f64::from(target) / 60.0;
                continue;
            }
            // When compensation is enabled, the retarget presented to the
            // encoder is scaled by the frame-drop ratio: the library rations
            // bits per encoded frame at bandwidth/configured-fps, so reaching
            // the per-second target at half the frame rate needs double the
            // configured bandwidth.
            let compensate = std::env::var("RT_COMPENSATE").as_deref() == Ok("1");
            let cap = std::env::var("RT_CAP").ok().and_then(|v| v.parse().ok()).unwrap_or(drop_mod);
            let presented = if compensate && drop_mod > 0 {
                target * cap.min(drop_mod)
            } else {
                target
            };
            if presented != target || frame == 0 {
                encoder.set_bitrate(presented).expect("compensated retarget must succeed");
            }
            let image = RgbaFrame::from_raw(width, height, scene.next_frame()).unwrap();
            let encoded = encoder.encode(&image).expect("encode must succeed");
            total_bytes += encoded.bytes.len();
            weighted_target_kbits += f64::from(target) / 60.0;
        }
        let delivered_kbits = total_bytes as f64 * 8.0 / 1000.0;
        eprintln!(
            "continuous-retarget ratio {}x{} low={} high={} drop_mod={}: delivered {:.0} vs target {:.0} = {:.2}",
            width, height, low, high, drop_mod,
            delivered_kbits,
            weighted_target_kbits,
            delivered_kbits / weighted_target_kbits
        );
    }

    #[ignore = "quality benchmark: cargo test --release --features svt-av1 rtc_quality_dump -- --ignored --nocapture"]
    #[test]
    fn rtc_quality_dump() {
        let (width, height) = (1600u32, 1200u32);
        let frames = 90u32;
        let dump = std::env::var("RT_DUMP").unwrap_or_else(|_| "/tmp/rtcq".into());
        std::fs::create_dir_all(&dump).unwrap();
        let mut scene_src = crate::bench_content::GamingScene::new(width as usize, height as usize, 1);
        let raw: Vec<Vec<u8>> = (0..frames).map(|_| scene_src.next_frame().to_vec()).collect();
        let mut out = std::fs::File::create(format!("{dump}/source.rgba")).unwrap();
        use std::io::Write;
        for f in &raw { out.write_all(f).unwrap(); }
        drop(out);
        for (kbps, rtc, preset) in [(10000u32, 0u32, 8u32), (10000, 1, 8), (25000, 0, 8), (25000, 1, 8)] {
            {
                // SAFETY: single-threaded ignored benchmark; no other thread reads these.
                unsafe {
                    std::env::set_var("NANOCTL_SVT_AV1_RTC", if rtc == 1 { "1" } else { "0" });
                    std::env::set_var("NANOCTL_SVT_AV1_PRESET", preset.to_string());
                    std::env::remove_var("NANOCTL_SVT_AV1_ADAPTIVE");
                }
                let mut encoder = SvtAv1Encoder::new(kbps, 60, (width, height))
                    .expect("benchmark requires the SVT-AV1 runtime");
                let mut ivf = std::fs::File::create(format!("{dump}/rtc{rtc}p{preset}-{kbps}.ivf")).unwrap();
                let mut hdr = Vec::new();
                hdr.extend_from_slice(b"DKIF");
                hdr.extend_from_slice(&0u16.to_le_bytes());
                hdr.extend_from_slice(&32u16.to_le_bytes());
                hdr.extend_from_slice(b"AV01");
                hdr.extend_from_slice(&(width as u16).to_le_bytes());
                hdr.extend_from_slice(&(height as u16).to_le_bytes());
                hdr.extend_from_slice(&60u32.to_le_bytes());
                hdr.extend_from_slice(&1u32.to_le_bytes());
                hdr.extend_from_slice(&frames.to_le_bytes());
                hdr.extend_from_slice(&0u32.to_le_bytes());
                ivf.write_all(&hdr).unwrap();
                let started = std::time::Instant::now();
                for (i, frame) in raw.iter().enumerate() {
                    let image = RgbaFrame::from_raw(width, height, frame.as_slice()).unwrap();
                    let encoded = encoder.encode(&image).expect("encode must succeed");
                    ivf.write_all(&(encoded.bytes.len() as u32).to_le_bytes()).unwrap();
                    ivf.write_all(&(i as u64).to_le_bytes()).unwrap();
                    ivf.write_all(&encoded.bytes).unwrap();
                }
                let per_frame = started.elapsed() / frames;
                eprintln!("dumped rtc{rtc}p{preset}-{kbps}.ivf encode_mean {per_frame:?}");
            }
        }
    }

    /// Reviewer-shaped replay harness: scripted rate sequences through the
    /// production encoder with real set_bitrate, ivf-dumped and inspected per
    /// frame. cargo test --release --features svt-av1 replay_harness -- --ignored --nocapture
    #[ignore = "replay harness"]
    #[test]
    fn replay_harness() {
        use std::io::Write;
        let envu32 = |name, default| {
            std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
        };
        let (width, height) = (1920u32, 1080u32);
        let frames = envu32("RH_FRAMES", 600);
        let scenario = std::env::var("RH_SCENARIO").unwrap_or_else(|_| "hunting".into());
        let dump = std::env::var("RH_DUMP").unwrap_or_else(|_| "/tmp/replay".into());
        std::fs::create_dir_all(&dump).unwrap();
        for scene_kind in [crate::bench_content::SceneKind::Gaming, crate::bench_content::SceneKind::TextScroll] {
            let scene_name = format!("{scene_kind:?}").to_lowercase();
            let mut scene = crate::bench_content::BenchScene::new(scene_kind, width as usize, height as usize, 1);
            let initial = 4000u32;
            let mut encoder = SvtAv1Encoder::new(initial, 60, (width, height))
                .expect("benchmark requires the SVT-AV1 runtime");
            let rate_at = |frame: u32| -> u32 {
                match scenario.as_str() {
                    // reviewer shape: single drop at frame 3
                    "drop" => if frame < 3 { 4000 } else { 500 },
                    // oscillating hunting: retarget every 15 frames (live cadence)
                    _ => if frame < 3 { 4000 } else if (frame / 15) % 2 == 0 { 2000 } else { 3500 },
                }
            };
            let mut last_rate = 0u32;
            let mut ivf = std::fs::File::create(format!("{dump}/{scene_name}-{scenario}.ivf")).unwrap();
            let mut hdr = Vec::new();
            hdr.extend_from_slice(b"DKIF");
            hdr.extend_from_slice(&0u16.to_le_bytes());
            hdr.extend_from_slice(&32u16.to_le_bytes());
            hdr.extend_from_slice(b"AV01");
            hdr.extend_from_slice(&(width as u16).to_le_bytes());
            hdr.extend_from_slice(&(height as u16).to_le_bytes());
            hdr.extend_from_slice(&60u32.to_le_bytes());
            hdr.extend_from_slice(&1u32.to_le_bytes());
            hdr.extend_from_slice(&(frames as u32).to_le_bytes());
            hdr.extend_from_slice(&0u32.to_le_bytes());
            ivf.write_all(&hdr).unwrap();
            let mut total_bytes = 0usize;
            let mut backlog_bytes = 0.0f64;
            let mut max_backlog_ms = 0.0f64;
            for frame in 0..frames {
                let rate = rate_at(frame);
                if rate != last_rate {
                    encoder.set_bitrate(rate).expect("retarget");
                    last_rate = rate;
                }
                let image = RgbaFrame::from_raw(width, height, scene.next_frame()).unwrap();
                let encoded = encoder.encode(&image).expect("encode");
                ivf.write_all(&(encoded.bytes.len() as u32).to_le_bytes()).unwrap();
                ivf.write_all(&(frame as u64).to_le_bytes()).unwrap();
                ivf.write_all(&encoded.bytes).unwrap();
                total_bytes += encoded.bytes.len();
                // FIFO queue sim at the current rate: byte budget per frame period
                let budget = f64::from(rate) * 1000.0 / 8.0 / 60.0;
                backlog_bytes = (backlog_bytes + encoded.bytes.len() as f64 - budget).max(0.0);
                let backlog_ms = backlog_bytes * 8.0 / (f64::from(rate) * 1000.0 / 1000.0);
                max_backlog_ms = max_backlog_ms.max(backlog_ms);
            }
            eprintln!(
                "replay {} {}: total_bytes={} max_backlog_ms={:.0} end_backlog_ms={:.0}",
                scene_name, scenario, total_bytes, max_backlog_ms,
                backlog_bytes * 8.0 / (f64::from(last_rate) * 1000.0 / 1000.0)
            );
        }
    }
}
