use super::{EncodedFrame, EncoderSettings, FrameEncoder, I420Frame, PixelFormat, RgbaFrame};
use anyhow::{Result, ensure};
use std::io::Read;

#[path = "../../../labs/av2/pipe.rs"]
mod pipe;

pub(crate) fn available() -> bool {
    crate::labs::active().contains(crate::labs::AV2) && pipe::installed()
}

pub(super) struct Encoder {
    worker: Option<pipe::Pipe>,
    pixels: I420Frame,
    settings: EncoderSettings,
    key: bool,
}

impl Encoder {
    pub(super) fn new(settings: EncoderSettings) -> Result<Self> {
        ensure!(available(), "AV2 Lab unavailable");
        Ok(Self {
            worker: None,
            pixels: I420Frame::new(2, 2)?,
            settings,
            key: true,
        })
    }
}

impl FrameEncoder for Encoder {
    fn force_keyframe(&mut self) {
        self.key = true;
    }
    fn set_bitrate(&mut self, kbps: u32) -> Result<()> {
        self.settings.bitrate_kbps = kbps;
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
        let (width, height) = image.dimensions();
        ensure!(
            (16..=8192).contains(&width) && (16..=8192).contains(&height),
            "unsupported AV2 dimensions"
        );
        let kbps = self.settings.bitrate_kbps;
        let resize = self.worker.is_none()
            || (self.pixels.width, self.pixels.height) != (width as usize, height as usize);
        if resize {
            self.worker = None;
            self.pixels = I420Frame::new(width as usize, height as usize)?;
            let mut worker = pipe::Pipe::spawn("encode")?;
            worker.start(
                15,
                &[width, height, u32::from(self.settings.max_fps), kbps],
                &[],
            )?;
            self.worker = Some(worker);
            self.key = true;
        }
        self.pixels.read_pixels(image.as_raw(), format)?;
        let worker = self.worker.as_mut().unwrap();
        worker.start(
            if resize { 15 } else { 3 },
            &[kbps, u32::from(self.key)],
            &self.pixels.bytes,
        )?;
        let length = worker.number()? as usize;
        ensure!(
            (1..=32 * 1024 * 1024).contains(&length),
            "invalid AV2 packet size"
        );
        // Preserve the encoder's random-access flag through the generic frame queue.
        let mut bytes = vec![0; length + 1];
        worker.output.read_exact(&mut bytes)?;
        worker.finish()?;
        ensure!(
            bytes[0] <= 1 && (!self.key || bytes[0] == 1),
            "missing AV2 keyframe"
        );
        self.key = false;
        Ok(EncodedFrame {
            bytes,
            width,
            height,
        })
    }
    fn software_backend(&self) -> (&'static str, &'static str) {
        ("AV2 Vulkan", "av2-vulkan")
    }
}
