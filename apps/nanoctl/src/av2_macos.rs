//! AV2 Lab on a Mac. dav2d decodes in the worker that ships inside the app.
use super::{SendFrame, Timing};
use anyhow::{Context, Result, anyhow, ensure};
use core_foundation::{
    base::{CFType, TCFType},
    boolean::CFBoolean,
    dictionary::CFDictionary,
    number::CFNumber,
    string::CFString,
};
use core_video::{
    buffer::CVBufferSetAttachment,
    image_buffer::{kCVImageBufferYCbCrMatrix_ITU_R_601_4, kCVImageBufferYCbCrMatrixKey},
    pixel_buffer::{
        CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferLockBaseAddress,
        CVPixelBufferUnlockBaseAddress, kCVPixelBufferHeightKey,
        kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
        kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey,
        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    },
    pixel_buffer_pool::CVPixelBufferPool,
};
use std::{io::Read, sync::mpsc, time::Instant};

#[path = "../../../labs/av2/pipe.rs"]
mod pipe;
pub use pipe::installed;

/// Pictures waiting for the worker. More than this and it is too slow for the stream.
const BACKLOG: usize = 4;

struct Packet {
    unit: Vec<u8>,
    seq: u32,
    key: bool,
    arrived: Instant,
}

pub struct Worker {
    queue: mpsc::SyncSender<Packet>,
    needs_key: bool,
}

impl Worker {
    pub fn new(out: mpsc::Sender<Result<SendFrame, String>>) -> Self {
        let (queue, packets) = mpsc::sync_channel(BACKLOG);
        std::thread::Builder::new()
            .name("av2-decode".into())
            .spawn(move || {
                if let Err(error) = work(packets, &out) {
                    let _ = out.send(Err(format!("AV2 decoder failed. {error:#}")));
                }
            })
            .expect("start the AV2 thread");
        Self {
            queue,
            needs_key: true,
        }
    }

    pub fn decode(&mut self, unit: &[u8], key: bool, seq: u32) -> Result<()> {
        if self.needs_key && !key {
            return Ok(());
        }
        let packet = Packet {
            unit: unit.to_vec(),
            seq,
            key,
            arrived: Instant::now(),
        };
        match self.queue.try_send(packet) {
            Ok(()) => {
                self.needs_key = false;
                Ok(())
            }
            Err(mpsc::TrySendError::Full(_)) => {
                // Later pictures build on the one that did not fit.
                self.needs_key = true;
                Err(anyhow!("Video decoding fell behind"))
            }
            Err(mpsc::TrySendError::Disconnected(_)) => Err(anyhow!("Video decoding stopped")),
        }
    }
}

fn work(
    packets: mpsc::Receiver<Packet>,
    out: &mpsc::Sender<Result<SendFrame, String>>,
) -> Result<()> {
    let mut worker = pipe::Pipe::spawn("decode")?;
    let mut pool = None;
    for packet in packets {
        // The host puts a keyframe flag in front of every unit.
        let Some((&flag, unit)) = packet.unit.split_first() else {
            continue;
        };
        ensure!(
            flag <= 1 && !unit.is_empty() && unit.len() <= 32 * 1024 * 1024,
            "invalid AV2 unit"
        );
        worker.start(3, &[unit.len() as u32], unit)?;
        let size = (worker.number()?, worker.number()?);
        ensure!(
            (16..=8192).contains(&size.0)
                && (16..=8192).contains(&size.1)
                && (size.0 | size.1) & 1 == 0,
            "invalid AV2 dimensions"
        );
        if pool.as_ref().is_none_or(|(old, _)| *old != size) {
            pool = Some((size, buffers(size)?));
        }
        let (_, buffers) = pool.as_ref().context("no picture buffers")?;
        let picture = buffers
            .create_pixel_buffer()
            .map_err(|status| anyhow!("no picture buffer ({status})"))?;
        fill(&picture, size, &mut worker.output)?;
        worker.finish()?;
        let timing = Timing {
            seq: packet.seq,
            arrived: packet.arrived,
            decoded: Instant::now(),
            bytes: packet.unit.len(),
            key: packet.key,
        };
        if out.send(Ok(SendFrame(picture, Some(timing)))).is_err() {
            break;
        }
    }
    Ok(())
}

/// Reusable pictures that the window can draw without a copy.
fn buffers((width, height): (u32, u32)) -> Result<CVPixelBufferPool> {
    let surface: CFDictionary<CFString, CFType> = CFDictionary::from_CFType_pairs(&[]);
    let attributes = unsafe {
        let number = |value: u32| CFNumber::from(value as i32).as_CFType();
        CFDictionary::from_CFType_pairs(&[
            (
                CFString::wrap_under_get_rule(kCVPixelBufferPixelFormatTypeKey),
                number(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
            ),
            (
                CFString::wrap_under_get_rule(kCVPixelBufferWidthKey),
                number(width),
            ),
            (
                CFString::wrap_under_get_rule(kCVPixelBufferHeightKey),
                number(height),
            ),
            (
                CFString::wrap_under_get_rule(kCVPixelBufferIOSurfacePropertiesKey),
                surface.as_CFType(),
            ),
            (
                CFString::wrap_under_get_rule(kCVPixelBufferMetalCompatibilityKey),
                CFBoolean::true_value().as_CFType(),
            ),
        ])
    };
    CVPixelBufferPool::new(None, Some(&attributes))
        .map_err(|status| anyhow!("no picture buffers ({status})"))
}

fn fill(picture: &CVPixelBuffer, (width, height): (u32, u32), from: &mut impl Read) -> Result<()> {
    let raw = picture.as_concrete_TypeRef();
    // The host feeds limited-range BT.601 to the encoder.
    unsafe {
        CVBufferSetAttachment(
            raw.cast(),
            kCVImageBufferYCbCrMatrixKey,
            kCVImageBufferYCbCrMatrix_ITU_R_601_4.cast(),
            1, // kCVAttachmentMode_ShouldPropagate
        );
    }
    let status = unsafe { CVPixelBufferLockBaseAddress(raw, 0) };
    ensure!(status == 0, "cannot write the picture ({status})");
    let result = (0..2).try_for_each(|plane| {
        // Both planes are `width` bytes wide: the second holds two half-width colors.
        let (width, rows) = (width as usize, height as usize >> plane);
        let stride = picture.get_bytes_per_row_of_plane(plane);
        let base = unsafe { CVPixelBufferGetBaseAddressOfPlane(raw, plane) }.cast::<u8>();
        ensure!(
            !base.is_null()
                && stride >= width
                && picture.get_height_of_plane(plane) >= rows
                && picture.get_width_of_plane(plane) >= width >> plane,
            "unexpected picture layout"
        );
        for row in 0..rows {
            // SAFETY: the plane is locked, and the check above keeps every row inside it.
            let bytes = unsafe { std::slice::from_raw_parts_mut(base.add(row * stride), width) };
            from.read_exact(bytes)?;
        }
        Ok(())
    });
    unsafe { CVPixelBufferUnlockBaseAddress(raw, 0) };
    result
}
