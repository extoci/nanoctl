//! ScreenCaptureKit display capture into the encoder's latest-frame slot.

use super::{DirtyRect, LatestFrame, PixelFormat};
use anyhow::{Context, Result, ensure};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::{
    AllocAnyThread, DefinedClass, define_class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{AnyObject, ProtocolObject},
    sel,
};
use objc2_core_foundation::CGRect;
use objc2_core_graphics::{CGDisplayCopyDisplayMode, CGDisplayMode};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetDataSize,
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString, NSValue,
};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCFrameStatus, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamFrameInfoDirtyRects, SCStreamFrameInfoStatus, SCStreamOutput,
    SCStreamOutputType,
};
use std::{
    ptr::NonNull,
    sync::{Arc, Weak, atomic::Ordering, mpsc},
    time::Duration,
};

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "NanoctlScreenCaptureOutput"]
    #[ivars = Weak<LatestFrame>]
    struct ScreenOutput;

    unsafe impl NSObjectProtocol for ScreenOutput {}

    unsafe impl SCStreamOutput for ScreenOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn stream_did_output_sample_buffer(
            &self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType,
        ) {
            if kind == SCStreamOutputType::Screen
                && let Some(latest) = self.ivars().upgrade()
                && !latest.stopped.load(Ordering::Acquire)
            {
                match copy_frame(sample, &latest) {
                    Some(ScreenSample::Unchanged) => {
                        latest
                            .stats
                            .unchanged_capture_skips
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    Some(ScreenSample::Frame(frame, dirty_rects))
                        if !latest.stopped.load(Ordering::Acquire) =>
                    {
                        let backend_changed = dirty_rects.as_ref().map(|rects| !rects.is_empty());
                        latest.replace_hint(frame, PixelFormat::Bgra, backend_changed, 0, dirty_rects);
                    }
                    _ => {}
                }
            }
        }
    }

    unsafe impl SCStreamDelegate for ScreenOutput {
        #[unsafe(method(stream:didStopWithError:))]
        unsafe fn stream_did_stop(&self, _stream: &SCStream, err: &NSError) {
            tracing::warn!(%err, "ScreenCaptureKit stream stopped");
            if let Some(latest) = self.ivars().upgrade() {
                let _slot = latest.slot.lock();
                latest.finished.store(true, Ordering::Release);
                latest.ready.notify_one();
            }
        }
    }
);

fn frame_attachments(
    sample: &CMSampleBuffer,
) -> Option<Retained<NSDictionary<NSString, AnyObject>>> {
    // ScreenCaptureKit attaches one CFDictionary to the sample. CFArray and
    // CFDictionary are toll-free bridged to NSArray and NSDictionary.
    unsafe {
        let attachments = sample.sample_attachments_array(false)?;
        let array = &*std::ptr::from_ref(&*attachments)
            .cast::<NSArray<NSDictionary<NSString, AnyObject>>>();
        if array.count() == 0 {
            return None;
        }
        Some(array.objectAtIndex(0))
    }
}

fn frame_status(sample: &CMSampleBuffer) -> Option<SCFrameStatus> {
    // SAFETY: this is a process-lifetime framework constant.
    let status = frame_attachments(sample)?.objectForKey(unsafe { SCStreamFrameInfoStatus })?;
    let status = status.downcast::<NSNumber>().ok()?;
    Some(SCFrameStatus(status.integerValue()))
}

fn number_rect_component(dictionary: &NSDictionary<NSString, AnyObject>, key: &str) -> Option<f64> {
    let key = NSString::from_str(key);
    dictionary
        .objectForKey(&key)?
        .downcast::<NSNumber>()
        .ok()
        .map(|number| number.as_f64())
}

fn rect_from_dictionary(dictionary: &NSDictionary<NSString, AnyObject>) -> Option<CGRect> {
    let x = number_rect_component(dictionary, "X")?;
    let y = number_rect_component(dictionary, "Y")?;
    let width = number_rect_component(dictionary, "Width")?;
    let height = number_rect_component(dictionary, "Height")?;
    Some(CGRect::new(
        objc2_core_foundation::CGPoint::new(x, y),
        objc2_core_foundation::CGSize::new(width, height),
    ))
}

fn clip_dirty_rect(rect: CGRect, width: u32, height: u32) -> Option<DirtyRect> {
    if !rect.origin.x.is_finite()
        || !rect.origin.y.is_finite()
        || !rect.size.width.is_finite()
        || !rect.size.height.is_finite()
        || rect.size.width <= 0.0
        || rect.size.height <= 0.0
    {
        return None;
    }
    let left = rect.origin.x.floor().clamp(0.0, f64::from(width)) as u32;
    let top = rect.origin.y.floor().clamp(0.0, f64::from(height)) as u32;
    let right = (rect.origin.x + rect.size.width)
        .ceil()
        .clamp(0.0, f64::from(width)) as u32;
    let bottom = (rect.origin.y + rect.size.height)
        .ceil()
        .clamp(0.0, f64::from(height)) as u32;
    (right > left && bottom > top).then_some(DirtyRect {
        left,
        top,
        right,
        bottom,
    })
}

fn dirty_rects(sample: &CMSampleBuffer, width: u32, height: u32) -> Option<Vec<DirtyRect>> {
    // SAFETY: this is a process-lifetime framework constant.
    let object = frame_attachments(sample)?.objectForKey(unsafe { SCStreamFrameInfoDirtyRects })?;
    let values = object.downcast::<NSArray<AnyObject>>().ok()?;
    let mut rects = Vec::with_capacity(values.count());
    for index in 0..values.count() {
        let object = values.objectAtIndex(index);
        let rect = match object.downcast::<NSValue>() {
            Ok(value) => {
                if !value.contains_encoding::<CGRect>() {
                    return None;
                }
                // SAFETY: the encoding check above proves this NSValue carries a CGRect.
                unsafe { value.get::<CGRect>() }
            }
            Err(object) => {
                let Ok(dictionary) = object.downcast::<NSDictionary>() else {
                    return None;
                };
                // NSDictionary's key/value types are compile-time only; the rectangle
                // representation uses string keys and number values as parsed below.
                let dictionary = unsafe {
                    Retained::cast_unchecked::<NSDictionary<NSString, AnyObject>>(dictionary)
                };
                rect_from_dictionary(&dictionary)?
            }
        };
        if let Some(rect) = clip_dirty_rect(rect, width, height) {
            rects.push(rect);
        }
    }
    Some(rects)
}

enum ScreenSample {
    Unchanged,
    Frame(xcap::Frame, Option<Vec<DirtyRect>>),
}

fn copy_frame(sample: &CMSampleBuffer, latest: &LatestFrame) -> Option<ScreenSample> {
    if !matches!(
        frame_status(sample)?,
        SCFrameStatus::Complete | SCFrameStatus::Started
    ) {
        return None;
    }
    // The callback owns the sample for this call. Read only while its buffer is locked.
    unsafe {
        let pixels = CMSampleBuffer::image_buffer(sample)?;
        if CVPixelBufferGetPixelFormatType(&pixels) != kCVPixelFormatType_32BGRA {
            return None;
        }
        let width = CVPixelBufferGetWidth(&pixels).try_into().ok()?;
        let height = CVPixelBufferGetHeight(&pixels).try_into().ok()?;
        let dirty = dirty_rects(sample, width, height).unwrap_or_else(|| {
            vec![DirtyRect {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            }]
        });
        // ScreenCaptureKit reports empty rectangle geometry for frames whose
        // pixels did not change. Once a same-sized frame exists, copying those
        // pixels again would only burn memory bandwidth: the producer already
        // reuses the prior frame for pacing and keepalives.
        let previous = latest.last_frame_with_dimensions(width, height);
        if dirty.is_empty() && previous.is_some() {
            return Some(ScreenSample::Unchanged);
        }
        let access = CVPixelBufferLockFlags::ReadOnly;
        if CVPixelBufferLockBaseAddress(&pixels, access) != 0 {
            return None;
        }
        let stride = CVPixelBufferGetBytesPerRow(&pixels);
        let mut unchanged = false;
        let frame = (|| {
            let base = NonNull::new(CVPixelBufferGetBaseAddress(&pixels))?;
            // SCK sometimes reports small redraw rectangles even when their
            // pixels are bit-identical (notably around menu-bar/system UI).
            // Verify only sparse damage before paying for a full-frame copy;
            // large damage is overwhelmingly real motion and goes straight to
            // the copy path.
            if let Some(previous) = previous.as_ref()
                && sparse_dirty_area(&dirty, width, height)
                && dirty_regions_match(
                    &previous.frame,
                    stride,
                    base.as_ptr().cast::<u8>(),
                    CVPixelBufferGetDataSize(&pixels),
                    &dirty,
                )
            {
                unchanged = true;
                return None;
            }
            copy_bgra(
                width,
                height,
                stride,
                base.as_ptr().cast::<u8>(),
                CVPixelBufferGetDataSize(&pixels),
            )
        })();
        CVPixelBufferUnlockBaseAddress(&pixels, access);
        if unchanged {
            return Some(ScreenSample::Unchanged);
        }
        frame.map(|frame| ScreenSample::Frame(frame, Some(dirty)))
    }
}

fn sparse_dirty_area(rects: &[DirtyRect], width: u32, height: u32) -> bool {
    let frame_area = u64::from(width) * u64::from(height);
    let dirty_area = rects.iter().fold(0_u64, |sum, rect| {
        sum + u64::from(rect.right - rect.left) * u64::from(rect.bottom - rect.top)
    });
    dirty_area > 0 && dirty_area * 20 < frame_area
}

// SAFETY: The supplied size must describe a live allocation at base, with all
// visible pixels initialized. Row padding does not need to be initialized.
unsafe fn dirty_regions_match(
    previous: &xcap::Frame,
    stride: usize,
    base: *const u8,
    size: usize,
    rects: &[DirtyRect],
) -> bool {
    let width = previous.width as usize;
    let height = previous.height as usize;
    let row_bytes = width * 4;
    if row_bytes == 0 || height == 0 || stride < row_bytes {
        return false;
    }
    let Some(visible_end) = stride
        .checked_mul(height - 1)
        .and_then(|size| size.checked_add(row_bytes))
    else {
        return false;
    };
    if visible_end > size || visible_end > isize::MAX as usize {
        return false;
    }
    rects.iter().all(|rect| {
        let left = rect.left as usize;
        let right = rect.right as usize;
        if right > width || rect.bottom as usize > height || left >= right {
            return false;
        }
        (rect.top..rect.bottom).all(|row| {
            let row = row as usize;
            let offset = left * 4;
            let len = (right - left) * 4;
            unsafe {
                let current = std::slice::from_raw_parts(base.add(row * stride + offset), len);
                let old = &previous.raw[row * row_bytes + offset..row * row_bytes + offset + len];
                current == old
            }
        })
    })
}

// SAFETY: The supplied size must describe a live allocation at base, with all
// visible pixels initialized. Row padding does not need to be initialized.
unsafe fn copy_bgra(
    width: u32,
    height: u32,
    stride: usize,
    base: *const u8,
    size: usize,
) -> Option<xcap::Frame> {
    let row_bytes = (width as usize).checked_mul(4)?;
    let height_usize = height as usize;
    if row_bytes == 0 || height_usize == 0 || stride < row_bytes {
        return None;
    }
    let visible_end = stride
        .checked_mul(height_usize - 1)?
        .checked_add(row_bytes)?;
    if visible_end > size || visible_end > isize::MAX as usize {
        return None;
    }
    let mut raw = Vec::with_capacity(row_bytes * height_usize);
    if row_bytes == stride {
        raw.extend_from_slice(unsafe { std::slice::from_raw_parts(base, visible_end) });
    } else {
        for row in 0..height_usize {
            raw.extend_from_slice(unsafe {
                std::slice::from_raw_parts(base.add(row * stride), row_bytes)
            });
        }
    }
    Some(xcap::Frame::new(width, height, raw))
}

pub(super) struct ScreenRecorder {
    stream: Retained<SCStream>,
    _output: Retained<ScreenOutput>,
    _queue: DispatchRetained<DispatchQueue>,
}

impl ScreenRecorder {
    pub(super) fn supported() -> bool {
        // Keep click highlights on macOS 14, where only AVCapture can draw them.
        autoreleasepool(|_| unsafe {
            SCStreamConfiguration::new().respondsToSelector(sel!(setShowMouseClicks:))
        })
    }

    pub(super) fn start(display_id: u32, latest: &Arc<LatestFrame>) -> Result<Self> {
        autoreleasepool(|_| {
            let display = find_display(display_id)?;
            let mode =
                CGDisplayCopyDisplayMode(display_id).context("display mode is unavailable")?;
            let width = CGDisplayMode::pixel_width(Some(&mode));
            let height = CGDisplayMode::pixel_height(Some(&mode));
            ensure!(width > 0 && height > 0, "invalid display dimensions");

            // All ObjC objects stay alive through these calls; the callback only
            // shares the thread-safe latest-frame slot with the capture worker.
            let recorder = unsafe {
                let filter = SCContentFilter::initWithDisplay_excludingWindows(
                    SCContentFilter::alloc(),
                    &display.0,
                    &NSArray::new(),
                );
                let config = SCStreamConfiguration::new();
                config.setWidth(width);
                config.setHeight(height);
                config.setPixelFormat(kCVPixelFormatType_32BGRA);
                // Deliver at the display's refresh rate (ProMotion and high-refresh external
                // displays); the encode pacer applies quality.max_fps.
                config.setMinimumFrameInterval(CMTime::new(1, 240));
                config.setQueueDepth(3);
                config.setShowsCursor(true);
                config.setShowMouseClicks(true);
                let this = ScreenOutput::alloc().set_ivars(Arc::downgrade(latest));
                let output: Retained<ScreenOutput> = msg_send![super(this), init];
                let queue = DispatchQueue::new("nanoctl.capture.screen", DispatchQueueAttr::SERIAL);
                let stream = SCStream::initWithFilter_configuration_delegate(
                    SCStream::alloc(),
                    &filter,
                    &config,
                    Some(ProtocolObject::from_ref(&*output)),
                );
                stream
                    .addStreamOutput_type_sampleHandlerQueue_error(
                        ProtocolObject::from_ref(&*output),
                        SCStreamOutputType::Screen,
                        Some(&queue),
                    )
                    .map_err(|err| anyhow::anyhow!("{err}"))?;
                Self {
                    stream,
                    _output: output,
                    _queue: queue,
                }
            };
            completion(|done| unsafe {
                recorder
                    .stream
                    .startCaptureWithCompletionHandler(Some(done))
            })
            .context("starting ScreenCaptureKit")?;
            let slot = latest
                .slot
                .lock()
                .map_err(|_| anyhow::anyhow!("display capture queue was poisoned"))?;
            let (slot, _) = latest
                .ready
                .wait_timeout_while(slot, CAPTURE_TIMEOUT, |frame| {
                    frame.is_none() && !latest.finished.load(Ordering::Acquire)
                })
                .map_err(|_| anyhow::anyhow!("display capture queue was poisoned"))?;
            ensure!(
                slot.is_some(),
                "ScreenCaptureKit did not deliver an initial frame"
            );
            drop(slot);
            Ok(recorder)
        })
    }
}

impl Drop for ScreenRecorder {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            // Keep the stream, output and queue alive until stop completes.
            if let Err(error) = completion(|done| unsafe {
                self.stream.stopCaptureWithCompletionHandler(Some(done));
            }) {
                tracing::debug!(%error, "stopping ScreenCaptureKit");
            }
        });
    }
}

struct ShareableDisplay(Retained<SCDisplay>);

// SAFETY: SCDisplay is an immutable display descriptor. Only the retained
// descriptor is sent; the shareable-content arrays stay on Apple's callback.
unsafe impl Send for ShareableDisplay {}

fn find_display(display_id: u32) -> Result<ShareableDisplay> {
    let (ready, result) = mpsc::channel();
    let handler = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            // Both parameters are valid for the lifetime of this callback.
            let display = unsafe { content.as_ref() }
                .ok_or_else(|| error_message(error))
                .and_then(|content| {
                    // Read the immutable shareable-content snapshot to locate this display.
                    unsafe {
                        let displays = content.displays();
                        (0..displays.count())
                            .map(|i| displays.objectAtIndex(i))
                            .find(|display| display.displayID() == display_id)
                            .map(ShareableDisplay)
                            .ok_or_else(|| "ScreenCaptureKit display is unavailable".to_owned())
                    }
                });
            let _ = ready.send(display);
        },
    );
    // ScreenCaptureKit copies the completion block and owns both callback arguments.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(false, true, &handler);
    }
    result
        .recv_timeout(CAPTURE_TIMEOUT)
        .context("ScreenCaptureKit display lookup timed out")?
        .map_err(anyhow::Error::msg)
}

fn error_message(error: *mut NSError) -> String {
    // The completion handler owns this error until it returns.
    unsafe { error.as_ref() }
        .map(ToString::to_string)
        .unwrap_or_else(|| "ScreenCaptureKit returned no result".to_owned())
}

fn completion(call: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>)) -> Result<()> {
    let (ready, result) = mpsc::channel();
    let handler = RcBlock::new(move |error: *mut NSError| {
        let _ = ready.send(if error.is_null() {
            Ok(())
        } else {
            Err(error_message(error))
        });
    });
    call(&handler);
    result
        .recv_timeout(CAPTURE_TIMEOUT)
        .context("ScreenCaptureKit operation timed out")?
        .map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests {
    use super::{CGRect, copy_bgra, dirty_regions_match, sparse_dirty_area};

    fn convert(width: u32, height: u32, stride: usize, pixels: &[u8]) -> Option<xcap::Frame> {
        unsafe { copy_bgra(width, height, stride, pixels.as_ptr(), pixels.len()) }
    }

    #[test]
    fn copies_bgra_rows_without_padding_or_swizzling() {
        let bgra = [1, 2, 3, 4, 0xaa, 5, 6, 7, 8, 0xbb];
        assert_eq!(
            convert(1, 2, 5, &bgra).unwrap().raw,
            [1, 2, 3, 4, 5, 6, 7, 8]
        );
    }

    #[test]
    fn rejects_incomplete_pixel_buffers() {
        assert!(convert(1, 2, 4, &[0; 7]).is_none());
        assert!(convert(1, 2, 3, &[0; 8]).is_none());
    }

    #[test]
    fn dirty_region_compare_ignores_unchanged_pixels_outside_damage() {
        let width = 2;
        let height = 2;
        let stride = 10;
        let mut current = vec![0_u8; stride * height];
        let mut previous_raw = vec![0_u8; width * height * 4];
        for row in 0..height {
            for pixel in 0..width {
                let value = (row * width + pixel + 1) as u8;
                current[row * stride + pixel * 4] = value;
                previous_raw[(row * width + pixel) * 4] = value;
            }
        }
        let previous = xcap::Frame::new(width as u32, height as u32, previous_raw);
        let dirty = super::DirtyRect {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        };
        assert!(unsafe {
            dirty_regions_match(&previous, stride, current.as_ptr(), current.len(), &[dirty])
        });
        current[4] = 99; // outside the dirty x-range, but inside the first row
        assert!(unsafe {
            dirty_regions_match(&previous, stride, current.as_ptr(), current.len(), &[dirty])
        });
        current[0] = 99;
        assert!(!unsafe {
            dirty_regions_match(&previous, stride, current.as_ptr(), current.len(), &[dirty])
        });
    }

    #[test]
    fn sparse_dirty_area_threshold_only_covers_small_damage() {
        let rect = super::DirtyRect {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        };
        assert!(sparse_dirty_area(&[rect], 100, 100));
        assert!(!sparse_dirty_area(&[rect], 8, 8));
        assert!(!sparse_dirty_area(
            &[super::DirtyRect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            }],
            100,
            100
        ));
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release macos_capture::tests::copy_benchmark -- --ignored --nocapture"]
    fn copy_benchmark() {
        let (width, height) = (1920_u32, 1080_u32);
        let stride = width as usize * 4;
        let mut pixels = vec![0_u8; stride * height as usize];
        for (index, byte) in pixels.iter_mut().enumerate() {
            *byte = (index.wrapping_mul(31) % 251) as u8;
        }
        let iterations = 100;
        let started = std::time::Instant::now();
        for _ in 0..iterations {
            std::hint::black_box(convert(width, height, stride, &pixels).unwrap());
        }
        eprintln!(
            "1080p BGRA capture copy: {:.3}ms/frame",
            started.elapsed().as_secs_f64() * 1e3 / iterations as f64
        );
    }

    #[test]
    fn clips_fractional_and_empty_dirty_rects() {
        let rect = CGRect::new(
            objc2_core_foundation::CGPoint::new(-1.2, 15.1),
            objc2_core_foundation::CGSize::new(20.4, 0.0),
        );
        assert_eq!(super::clip_dirty_rect(rect, 64, 32), None);
        let rect = CGRect::new(
            objc2_core_foundation::CGPoint::new(-1.2, 15.1),
            objc2_core_foundation::CGSize::new(20.4, 9.8),
        );
        assert_eq!(
            super::clip_dirty_rect(rect, 64, 32),
            Some(super::DirtyRect {
                left: 0,
                top: 15,
                right: 20,
                bottom: 25,
            })
        );
    }
}
