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
        write_packet: unsafe extern "C" fn(*mut c_void, *const u8, usize),
        user: *mut c_void,
    ) -> c_int;
}

unsafe extern "C" fn write_packet(user: *mut c_void, bytes: *const u8, len: usize) {
    // SAFETY: encode lends the Vec exclusively until the synchronous callback returns.
    // SVT owns the packet and the shim releases it after this copy.
    unsafe {
        (*user.cast::<Vec<u8>>()).extend_from_slice(std::slice::from_raw_parts(bytes, len));
    }
}

/// Full HD and larger use the encoder's realtime mode, which also changes bitrate without a keyframe.
fn realtime(dimensions: (u32, u32)) -> bool {
    u64::from(dimensions.0) * u64::from(dimensions.1) >= 1920 * 1080
}

fn preset(dimensions: (u32, u32)) -> c_int {
    if realtime(dimensions) { 9 } else { 8 }
}

struct Active {
    handle: NonNull<c_void>,
    dimensions: (u32, u32),
    bitrate_kbps: u32,
}

impl Active {
    fn new(dimensions: (u32, u32), bitrate_kbps: u32, max_fps: u16) -> Result<Self> {
        let (width, height) = dimensions;
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            bail!("SVT-AV1 dimensions must be non-zero and even");
        }
        // SAFETY: Open takes only numbers. A successful one transfers ownership of one opaque encoder to us.
        let handle = unsafe {
            nano_svt_av1_open(
                width.try_into().context("SVT-AV1 width overflows")?,
                height.try_into().context("SVT-AV1 height overflows")?,
                bitrate_kbps
                    .try_into()
                    .context("SVT-AV1 bitrate overflows")?,
                max_fps.into(),
                preset(dimensions),
                realtime(dimensions).into(),
            )
        };
        Ok(Self {
            handle: NonNull::new(handle).context("SVT-AV1 could not initialize")?,
            dimensions,
            bitrate_kbps,
        })
    }

    fn try_retarget(&mut self, target_kbps: u32) {
        // SAFETY: the handle is a live encoder; the shim queues the retarget
        // onto the next input frame. The caller bounds kbps to u32::MAX / 1000.
        if unsafe { nano_svt_av1_set_bitrate(self.handle.as_ptr(), target_kbps as c_int) } == 0 {
            self.bitrate_kbps = target_kbps;
        }
    }

    fn encode(
        &mut self,
        yuv: &I420Frame,
        pts: i64,
        keyframe: bool,
        bytes: &mut Vec<u8>,
    ) -> Result<()> {
        if yuv.dimensions() != (self.dimensions.0 as usize, self.dimensions.1 as usize) {
            bail!("I420 buffer does not match SVT-AV1 dimensions");
        }
        // SAFETY: SVT copies the tightly packed planes synchronously. The shim
        // invokes write_packet before returning and retains no Rust pointers.
        let length = unsafe {
            nano_svt_av1_encode(
                self.handle.as_ptr(),
                yuv.y().as_ptr(),
                yuv.u().as_ptr(),
                yuv.v().as_ptr(),
                pts,
                keyframe.into(),
                write_packet,
                std::ptr::from_mut(bytes).cast(),
            )
        };
        if length <= 0 || bytes.len() != length as usize {
            bail!("SVT-AV1 failed to produce an immediate temporal unit: {length}");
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

/// Software AV1, for computers without a hardware AV1 encoder.
pub struct SvtAv1Encoder {
    active: Active,
    bitrate_kbps: u32,
    max_fps: u16,
    force_idr: bool,
    pts: i64,
    yuv: Option<I420Frame>,
    recycled: Vec<u8>,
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
            recycled: Vec::new(),
            color_convert_ns: 0,
        })
    }
}

impl FrameEncoder for SvtAv1Encoder {
    fn recycle_output_buffer(&mut self, mut buf: Vec<u8>) {
        if buf.capacity() <= 4 * 1024 * 1024 && buf.capacity() > self.recycled.capacity() {
            buf.clear();
            self.recycled = buf;
        }
    }

    fn force_keyframe(&mut self) {
        self.force_idr = true;
    }

    fn set_bitrate(&mut self, target_kbps: u32) -> Result<()> {
        if target_kbps == self.bitrate_kbps {
            return Ok(());
        }
        if target_kbps == 0 || target_kbps > u32::MAX / 1_000 {
            bail!("SVT-AV1 bitrate {target_kbps} kbps is outside the encodable range");
        }
        // Non-RTC encoders keep their old rate until the next frame supplies
        // the dimensions for a replacement.
        self.active.try_retarget(target_kbps);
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
        let dimensions = image.dimensions();
        if self.active.dimensions != dimensions {
            self.yuv = None;
        }
        // Rebuild once with the final size and bitrate.
        if self.active.dimensions != dimensions || self.active.bitrate_kbps != self.bitrate_kbps {
            self.active = Active::new(dimensions, self.bitrate_kbps, self.max_fps)?;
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
        let mut bytes = std::mem::take(&mut self.recycled);
        self.active.encode(yuv, self.pts, keyframe, &mut bytes)?;
        self.pts += 1;
        Ok(EncodedFrame {
            bytes,
            width: dimensions.0,
            height: dimensions.1,
        })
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

    // SVT 4.2 can stall or crash when the test runner initializes multiple
    // native encoders with different configurations at once.
    static NATIVE_ENCODER: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
        let _guard = NATIVE_ENCODER.lock().unwrap();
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
        let _guard = NATIVE_ENCODER.lock().unwrap();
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
            .expect("bitrate retarget must succeed");
        let rgba = moving_frame(width, height, 7);
        let image = crate::display::RgbaFrame::from_raw(width, height, &rgba).unwrap();
        let encoded = encoder
            .encode(&image)
            .expect("post-retarget encode must succeed");
        let info = crate::codec::inspect_av1_access_unit(&encoded.bytes).expect("unit parses");
        assert_eq!(info.coded_keyframe, !realtime((width, height)));
    }

    #[test]
    fn retarget_coalesces_with_resize_and_can_be_cancelled_before_encode() {
        let _guard = NATIVE_ENCODER.lock().unwrap();
        let Ok(mut encoder) = SvtAv1Encoder::new(500, 60, (64, 64)) else {
            return;
        };
        let pixels = moving_frame(64, 64, 0);
        let image = RgbaFrame::from_raw(64, 64, &pixels).unwrap();
        encoder.encode(&image).unwrap();
        let original = encoder.active.handle;
        encoder.set_bitrate(800).unwrap();
        assert_eq!(encoder.active.handle, original);
        encoder.set_bitrate(500).unwrap();
        let unchanged = encoder.encode(&image).unwrap();
        assert_eq!(encoder.active.handle, original);
        assert!(
            !crate::codec::inspect_av1_access_unit(&unchanged.bytes)
                .unwrap()
                .coded_keyframe
        );

        encoder.set_bitrate(900).unwrap();
        encoder.set_bitrate(2_000).unwrap();
        assert!(encoder.set_bitrate(u32::MAX).is_err());
        assert_eq!(encoder.active.handle, original);
        let pixels = moving_frame(128, 128, 1);
        let image = RgbaFrame::from_raw(128, 128, &pixels).unwrap();
        let resized = encoder.encode(&image).unwrap();
        assert_eq!(encoder.active.dimensions, (128, 128));
        assert_eq!(encoder.active.bitrate_kbps, 2_000);
        assert!(
            crate::codec::inspect_av1_access_unit(&resized.bytes)
                .unwrap()
                .coded_keyframe
        );
        let next = encoder.encode(&image).unwrap();
        assert!(
            !crate::codec::inspect_av1_access_unit(&next.bytes)
                .unwrap()
                .coded_keyframe
        );
    }

    #[test]
    fn full_hd_retarget_preserves_the_reference_chain_in_rtc_mode() {
        let _guard = NATIVE_ENCODER.lock().unwrap();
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
        encoder.set_bitrate(800).unwrap();
        encoder.set_bitrate(1200).unwrap();
        assert!(encoder.set_bitrate(u32::MAX / 1000 + 1).is_err());
        assert_eq!(encoder.bitrate_kbps, 1200);
        let rgba = moving_frame(width, height, 4);
        let image = crate::display::RgbaFrame::from_raw(width, height, &rgba).unwrap();
        let encoded = encoder
            .encode(&image)
            .expect("post-retarget encode must succeed");
        let info = crate::codec::inspect_av1_access_unit(&encoded.bytes).expect("unit parses");
        assert_eq!(info.coded_keyframe, !realtime((width, height)));
        encoder.force_keyframe();
        encoder.set_bitrate(900).unwrap();
        let requested = encoder.encode(&image).unwrap();
        assert!(
            crate::codec::inspect_av1_access_unit(&requested.bytes)
                .unwrap()
                .coded_keyframe
        );
    }
}
