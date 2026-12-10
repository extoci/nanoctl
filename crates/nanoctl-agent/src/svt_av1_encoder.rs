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
        realtime: c_int,
        library: *const c_char,
    ) -> *mut c_void;
    fn nano_svt_av1_close(context: *mut c_void);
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

fn default_preset(dimensions: (u32, u32)) -> c_int {
    if let Ok(value) = std::env::var("NANOCTL_SVT_AV1_PRESET")
        && let Ok(preset) = value.parse::<i32>()
        && (0..=13).contains(&preset)
    {
        return preset;
    }
    resolution_preset(dimensions, realtime(dimensions))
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
                realtime(dimensions).into(),
                std::ptr::null::<c_char>(),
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
}

impl SvtAv1Encoder {
    pub fn new(bitrate_kbps: u32, max_fps: u16, dimensions: (u32, u32)) -> Result<Self> {
        Ok(Self {
            active: Active::new(dimensions, bitrate_kbps, max_fps)?,
            bitrate_kbps,
            max_fps,
            force_idr: true,
            pts: 0,
            yuv: None,
            color_convert_ns: 0,
        })
    }

    fn encode_inner(&mut self, image: &RgbaFrame<'_>, format: PixelFormat) -> Result<EncodedFrame> {
        let dimensions = (image.width(), image.height());
        if self.active.dimensions != dimensions {
            self.active = Active::new(dimensions, self.bitrate_kbps, self.max_fps)?;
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
        yuv.read_pixels(image.as_raw(), format)?;
        self.color_convert_ns += color_started.elapsed().as_nanos() as u64;

        let keyframe = std::mem::take(&mut self.force_idr);
        let bytes = self.active.encode(yuv, self.pts, keyframe)?;
        self.pts += 1;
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
        // Construct first so a rejected configuration leaves the stream usable.
        self.active = Active::new(self.active.dimensions, target_kbps, self.max_fps)?;
        self.bitrate_kbps = target_kbps;
        self.force_idr = true;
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
        assert!(info.coded_keyframe, "reinit must restart with a keyframe");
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
