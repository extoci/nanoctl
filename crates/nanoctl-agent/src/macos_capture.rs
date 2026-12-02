//! ScreenCaptureKit display capture into the encoder's latest-frame slot.

use super::{DirtyRect, LatestFrame, NativeVideoFrame};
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
use objc2_core_graphics::{
    CGDisplayCopyDisplayMode, CGDisplayMode, kCGColorSpaceSRGB,
    kCGDisplayStreamYCbCrMatrix_ITU_R_709_2,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString, NSValue,
};
use objc2_screen_capture_kit::{
    SCCaptureResolutionType, SCContentFilter, SCDisplay, SCFrameStatus, SCShareableContent,
    SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamFrameInfoDirtyRects,
    SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType,
};
use std::{
    sync::{Arc, Mutex, Weak, atomic::Ordering, mpsc},
    time::Duration,
};

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);
const DISPLAY_LOOKUP_ATTEMPTS: usize = 2;
const DISPLAY_LOOKUP_RETRY_DELAY: Duration = Duration::from_millis(50);
const CAPTURE_QUEUE_DEPTH: isize = 8;

struct ScreenOutputState {
    latest: Weak<LatestFrame>,
    content_dimensions: (u32, u32),
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "NanoctlScreenCaptureOutput"]
    #[ivars = ScreenOutputState]
    struct ScreenOutput;

    unsafe impl NSObjectProtocol for ScreenOutput {}

    unsafe impl SCStreamOutput for ScreenOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn stream_did_output_sample_buffer(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            let callback_started = std::time::Instant::now();
            if kind == SCStreamOutputType::Screen
                && let Some(latest) = self.ivars().latest.upgrade()
                && !latest.stopped.load(Ordering::Acquire)
                && let Some((frame, native, dirty_rects)) = native_frame(sample)
                && !latest.stopped.load(Ordering::Acquire)
            {
                let backend_changed = dirty_rects.as_ref().map(|rects| !rects.is_empty());
                latest.replace_native(
                    frame,
                    native,
                    backend_changed,
                    dirty_rects,
                    Some(self.ivars().content_dimensions),
                    callback_started,
                );
                latest.stats.capture_ns.fetch_add(
                    callback_started.elapsed().as_nanos() as u64,
                    Ordering::Relaxed,
                );
            }
        }
    }

    unsafe impl SCStreamDelegate for ScreenOutput {
        #[unsafe(method(stream:didStopWithError:))]
        unsafe fn stream_did_stop(&self, _stream: &SCStream, err: &NSError) {
            tracing::warn!(%err, "ScreenCaptureKit stream stopped");
            if let Some(latest) = self.ivars().latest.upgrade() {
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

fn native_frame(
    sample: &CMSampleBuffer,
) -> Option<(
    crate::display::Frame,
    NativeVideoFrame,
    Option<Vec<DirtyRect>>,
)> {
    if !matches!(
        frame_status(sample)?,
        SCFrameStatus::Complete | SCFrameStatus::Started
    ) {
        return None;
    }
    // Retaining the CVPixelBuffer transfers ownership of the completed IOSurface
    // frame to the encoder pipeline. No pixel bytes are read in this callback.
    let pixels = unsafe { CMSampleBuffer::image_buffer(sample)? };
    let native = NativeVideoFrame::new(pixels)?;
    let (width, height) = native.dimensions();
    let dirty = dirty_rects(sample, width, height).unwrap_or_else(|| {
        vec![DirtyRect {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        }]
    });
    Some((
        crate::display::Frame::new(width, height, Vec::new()),
        native,
        Some(dirty),
    ))
}

pub(super) struct ScreenRecorder {
    stream: Retained<SCStream>,
    native_dimensions: (u32, u32),
    output_dimensions: Arc<Mutex<OutputDimensions>>,
    _output: Retained<ScreenOutput>,
    _queue: DispatchRetained<DispatchQueue>,
}

struct OutputDimensions {
    applied: (u32, u32),
    pending: Option<(u32, u32)>,
}

impl OutputDimensions {
    fn request(&mut self, dimensions: (u32, u32)) -> bool {
        // Keep only one configuration update in flight so completions cannot apply
        // an older target after a newer one. The next frame requests the latest size.
        if self.pending.is_some() || self.applied == dimensions {
            return false;
        }
        self.pending = Some(dimensions);
        true
    }

    fn complete(&mut self, succeeded: bool) {
        if let Some(dimensions) = self.pending.take()
            && succeeded
        {
            self.applied = dimensions;
        }
    }
}

fn stream_configuration(width: u32, height: u32) -> Retained<SCStreamConfiguration> {
    // SAFETY: the configuration is a freshly owned object, all values are valid, and
    // framework constants used here are process-lifetime objects. ScreenCaptureKit
    // configurations are mutable only until handed to the stream/update call.
    unsafe {
        let config = SCStreamConfiguration::new();
        config.setWidth(width as usize);
        config.setHeight(height as usize);
        // ScreenCaptureKit performs color conversion and scaling while compositing
        // into its output IOSurface. NV12 is VideoToolbox's native 4:2:0 input, so
        // the agent never copies or converts these pixels on the CPU.
        config.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
        config.setColorMatrix(kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);
        // Normalize wide-gamut displays (Display P3) to sRGB before the BT.709
        // YCbCr conversion so encoded colors do not oversaturate.
        if config.respondsToSelector(sel!(setColorSpaceName:)) {
            let _: () = msg_send![&config, setColorSpaceName: kCGColorSpaceSRGB];
        }
        config.setPreservesAspectRatio(true);
        if config.respondsToSelector(sel!(setCaptureResolution:)) {
            config.setCaptureResolution(SCCaptureResolutionType::Best);
        }
        // Deliver at the display's refresh rate (ProMotion and high-refresh external
        // displays); the encode pacer applies quality.max_fps.
        config.setMinimumFrameInterval(CMTime::new(1, 240));
        config.setQueueDepth(CAPTURE_QUEUE_DEPTH);
        config.setShowsCursor(true);
        config.setShowMouseClicks(true);
        config
    }
}

impl ScreenRecorder {
    pub(super) fn supported() -> bool {
        // Keep click highlights on macOS 14, where only AVCapture can draw them.
        autoreleasepool(|_| unsafe {
            SCStreamConfiguration::new().respondsToSelector(sel!(setShowMouseClicks:))
        })
    }

    pub(super) fn start(
        display_id: u32,
        latest: &Arc<LatestFrame>,
        target_dimensions: Option<(u32, u32)>,
    ) -> Result<Self> {
        autoreleasepool(|_| {
            let display = find_display(display_id)?;
            let mode =
                CGDisplayCopyDisplayMode(display_id).context("display mode is unavailable")?;
            let native_width = CGDisplayMode::pixel_width(Some(&mode)) as u32;
            let native_height = CGDisplayMode::pixel_height(Some(&mode)) as u32;
            ensure!(
                native_width > 0 && native_height > 0,
                "invalid display dimensions"
            );
            let output_dimensions = target_dimensions.map_or(
                (native_width, native_height),
                |(max_width, max_height)| {
                    super::fit_dimensions(native_width, native_height, max_width, max_height)
                },
            );

            // All ObjC objects stay alive through these calls; the callback only
            // shares the thread-safe latest-frame slot with the capture worker.
            let recorder = unsafe {
                let filter = SCContentFilter::initWithDisplay_excludingWindows(
                    SCContentFilter::alloc(),
                    &display.0,
                    &NSArray::new(),
                );
                let config = stream_configuration(output_dimensions.0, output_dimensions.1);
                let this = ScreenOutput::alloc().set_ivars(ScreenOutputState {
                    latest: Arc::downgrade(latest),
                    content_dimensions: (native_width, native_height),
                });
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
                    native_dimensions: (native_width, native_height),
                    output_dimensions: Arc::new(Mutex::new(OutputDimensions {
                        applied: output_dimensions,
                        pending: None,
                    })),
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

    /// Reconfigures ScreenCaptureKit scaling when the encoder's dynamic size target
    /// changes. Frames already in flight keep their old dimensions and use the CPU
    /// fallback; subsequent frames resume the direct IOSurface encode path.
    pub(super) fn set_output_dimensions(&mut self, width: u32, height: u32) -> Result<bool> {
        if !self
            .output_dimensions
            .lock()
            .map_err(|_| anyhow::anyhow!("ScreenCaptureKit resize state was poisoned"))?
            .request((width, height))
        {
            return Ok(false);
        }
        let config = stream_configuration(width, height);
        // Resize reconfiguration is asynchronous. Do not stall the encode thread behind
        // the capture compositor; transitional frames use the CPU fallback until the new
        // IOSurface size arrives.
        let output_dimensions = Arc::clone(&self.output_dimensions);
        let done = RcBlock::new(move |error: *mut NSError| {
            // ScreenCaptureKit owns this block until completion. It must not borrow
            // the recorder, which may already have been dropped on another thread.
            output_dimensions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .complete(error.is_null());
            if !error.is_null() {
                tracing::warn!(
                    error = error_message(error),
                    "ScreenCaptureKit resize update failed"
                );
            }
        });
        unsafe {
            self.stream
                .updateConfiguration_completionHandler(&config, Some(&done));
        }
        tracing::debug!(
            width,
            height,
            native_width = self.native_dimensions.0,
            native_height = self.native_dimensions.1,
            "requested ScreenCaptureKit output dimensions"
        );
        Ok(true)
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
    retry_display_lookup(DISPLAY_LOOKUP_ATTEMPTS, DISPLAY_LOOKUP_RETRY_DELAY, || {
        find_display_once(display_id)
    })
}

fn retry_display_lookup<T>(
    attempts: usize,
    retry_delay: Duration,
    mut lookup: impl FnMut() -> Result<T>,
) -> Result<T> {
    let attempts = attempts.max(1);
    let mut last_err = None;
    for attempt in 0..attempts {
        match lookup() {
            Ok(value) => return Ok(value),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < attempts && !retry_delay.is_zero() {
                    std::thread::sleep(retry_delay);
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("ScreenCaptureKit display lookup failed")))
}

fn find_display_once(display_id: u32) -> Result<ShareableDisplay> {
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
    use super::CGRect;

    #[test]
    fn failed_resize_retries_without_changing_applied_dimensions() {
        let mut dimensions = super::OutputDimensions {
            applied: (1920, 1080),
            pending: None,
        };
        assert!(dimensions.request((1280, 720)));
        assert!(!dimensions.request((1280, 720)));
        dimensions.complete(false);
        assert_eq!(dimensions.applied, (1920, 1080));
        assert!(dimensions.request((1280, 720)));
        dimensions.complete(true);
        assert_eq!(dimensions.applied, (1280, 720));
        assert!(!dimensions.request((1280, 720)));
    }

    #[test]
    fn resize_target_can_revert_while_an_update_is_pending() {
        let mut dimensions = super::OutputDimensions {
            applied: (1920, 1080),
            pending: None,
        };
        assert!(dimensions.request((1280, 720)));
        assert!(!dimensions.request((1920, 1080)));
        dimensions.complete(true);
        // The latest requested target wins after the previous update completes,
        // even if an old frame already has the desired dimensions.
        assert!(dimensions.request((1920, 1080)));
        dimensions.complete(true);
        assert_eq!(dimensions.applied, (1920, 1080));
        assert_eq!(dimensions.pending, None);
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

    #[test]
    fn retry_display_lookup_recovers_after_transient_miss() {
        let mut attempts = 0;
        let result = super::retry_display_lookup(2, std::time::Duration::ZERO, || {
            attempts += 1;
            if attempts == 1 {
                anyhow::bail!("transient miss");
            }
            Ok(42_u32)
        });
        assert_eq!(result.unwrap(), 42);
        assert_eq!(attempts, 2);
    }

    #[test]
    fn retry_display_lookup_returns_last_error_when_exhausted() {
        let mut attempts = 0;
        let err = super::retry_display_lookup::<u32>(2, std::time::Duration::ZERO, || {
            attempts += 1;
            anyhow::bail!("miss #{attempts}");
        })
        .unwrap_err();
        assert_eq!(attempts, 2);
        assert!(err.to_string().contains("miss #2"));
    }
}
