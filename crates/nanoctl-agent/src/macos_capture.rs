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
    CGDisplayCopyDisplayMode, CGDisplayMode, CGPreflightScreenCaptureAccess, kCGColorSpaceSRGB,
    kCGDisplayStreamYCbCrMatrix_ITU_R_709_2,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString, NSValue,
    ns_string,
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
// Keep the production depth until a live SCStream on a physical display validates
// a smaller pool with all retained frames and VideoToolbox references.
const CAPTURE_QUEUE_DEPTH: isize = 8;

fn capture_queue_depth() -> isize {
    #[cfg(test)]
    if let Some(depth) = std::env::var("NANOCTL_MACOS_CAPTURE_QUEUE_DEPTH")
        .ok()
        .and_then(|value| parse_capture_queue_depth(&value))
    {
        return depth;
    }
    CAPTURE_QUEUE_DEPTH
}

#[cfg(test)]
fn parse_capture_queue_depth(value: &str) -> Option<isize> {
    value.parse().ok().filter(|depth| (3..=8).contains(depth))
}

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

fn frame_status(attachments: &NSDictionary<NSString, AnyObject>) -> Option<SCFrameStatus> {
    // SAFETY: this is a process-lifetime framework constant.
    let status = attachments.objectForKey(unsafe { SCStreamFrameInfoStatus })?;
    let status = status.downcast::<NSNumber>().ok()?;
    Some(SCFrameStatus(status.integerValue()))
}

fn number_rect_component(
    dictionary: &NSDictionary<NSString, AnyObject>,
    key: &'static NSString,
) -> Option<f64> {
    dictionary
        .objectForKey(key)?
        .downcast::<NSNumber>()
        .ok()
        .map(|number| number.as_f64())
}

fn rect_from_dictionary(dictionary: &NSDictionary<NSString, AnyObject>) -> Option<CGRect> {
    let x = number_rect_component(dictionary, ns_string!("X"))?;
    let y = number_rect_component(dictionary, ns_string!("Y"))?;
    let width = number_rect_component(dictionary, ns_string!("Width"))?;
    let height = number_rect_component(dictionary, ns_string!("Height"))?;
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

fn dirty_rects(
    attachments: &NSDictionary<NSString, AnyObject>,
    width: u32,
    height: u32,
) -> Option<Vec<DirtyRect>> {
    // SAFETY: this is a process-lifetime framework constant.
    let object = attachments.objectForKey(unsafe { SCStreamFrameInfoDirtyRects })?;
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
    let attachments = frame_attachments(sample)?;
    if !matches!(
        frame_status(&attachments)?,
        SCFrameStatus::Complete | SCFrameStatus::Started
    ) {
        return None;
    }
    // Retaining the CVPixelBuffer transfers ownership of the completed IOSurface
    // frame to the encoder pipeline. No pixel bytes are read in this callback.
    let pixels = unsafe { CMSampleBuffer::image_buffer(sample)? };
    let native = NativeVideoFrame::new(pixels)?;
    let (width, height) = native.dimensions();
    let dirty = dirty_rects(&attachments, width, height).unwrap_or_else(|| {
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
        config.setQueueDepth(capture_queue_depth());
        config.setShowsCursor(true);
        config.setShowMouseClicks(true);
        config
    }
}

/// Starts at most one shareable-content warmup after capture access is granted.
/// This requests display metadata without creating a stream or reading pixels.
/// Completion can overlap a viewer connection or outlast the callback timeout.
pub(super) fn prewarm_shareable_content_lookup() {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    // Preflight only checks access. Permission requests belong to session startup.
    if !CGPreflightScreenCaptureAccess() || STARTED.swap(true, std::sync::atomic::Ordering::AcqRel)
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("capture-content-prewarm".to_owned())
        .spawn(|| {
            // Access can change while this thread waits to run.
            if !CGPreflightScreenCaptureAccess() {
                return;
            }
            let display_id = objc2_core_graphics::CGMainDisplayID();
            if let Err(error) = find_display_once(display_id) {
                tracing::debug!(%error, "ScreenCaptureKit shareable-content prewarm failed");
            }
        });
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
    ) -> Result<(Self, CaptureCompletion)> {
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
            let started = CaptureCompletion::new(|done| unsafe {
                recorder
                    .stream
                    .startCaptureWithCompletionHandler(Some(done))
            });
            Ok((recorder, started))
        })
    }

    pub(super) fn wait_initial_frame(&self, latest: &Arc<LatestFrame>) -> Result<()> {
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
        Ok(())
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

pub(super) struct CaptureCompletion {
    result: mpsc::Receiver<std::result::Result<(), String>>,
    _handler: RcBlock<dyn Fn(*mut NSError)>,
}

impl CaptureCompletion {
    fn new(call: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>)) -> Self {
        let (ready, result) = mpsc::channel();
        let handler = RcBlock::new(move |error: *mut NSError| {
            let _ = ready.send(if error.is_null() {
                Ok(())
            } else {
                Err(error_message(error))
            });
        });
        call(&handler);
        Self {
            result,
            _handler: handler,
        }
    }

    pub(super) fn wait(self) -> Result<()> {
        self.result
            .recv_timeout(CAPTURE_TIMEOUT)
            .context("ScreenCaptureKit operation timed out")?
            .map_err(anyhow::Error::msg)
    }
}

fn completion(call: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>)) -> Result<()> {
    CaptureCompletion::new(call).wait()
}

#[cfg(test)]
mod tests {
    use super::CGRect;

    #[test]
    #[ignore = "opt-in ScreenCaptureKit lookup latency measurement"]
    fn benchmark_shareable_content_lookup() {
        for index in 0..4 {
            let started = std::time::Instant::now();
            let result = super::find_display_once(objc2_core_graphics::CGMainDisplayID());
            println!(
                "shareable-content lookup index={index} ms={:.3} ok={}",
                started.elapsed().as_secs_f64() * 1000.0,
                result.is_ok()
            );
        }
    }

    #[test]
    fn capture_queue_depth_accepts_only_documented_range() {
        for depth in 3..=8 {
            assert_eq!(
                super::parse_capture_queue_depth(&depth.to_string()),
                Some(depth)
            );
        }
        for value in [
            "-1",
            "0",
            "1",
            "2",
            "9",
            "16",
            "",
            "invalid",
            "3.5",
            "99999999999999999999",
        ] {
            assert_eq!(super::parse_capture_queue_depth(value), None, "{value}");
        }
        assert_eq!(super::CAPTURE_QUEUE_DEPTH, 8);
    }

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

    #[derive(Clone, Copy)]
    enum BenchScene {
        Scroll,
        Gaming,
    }

    impl BenchScene {
        fn name(self) -> &'static str {
            match self {
                Self::Scroll => "scrolling-text",
                Self::Gaming => "gaming-motion",
            }
        }
    }

    #[derive(serde::Serialize)]
    struct InjectedEncodeCaseReport {
        scene: String,
        width: u32,
        height: u32,
        fps: u16,
        callback_queue_capacity: usize,
        produced_frames: usize,
        encoded_frames: usize,
        unique_frames_encoded: usize,
        dropped_frames: usize,
        callback_queue_dropped_frames: usize,
        latest_slot_dropped_frames: usize,
        stale_encoded_frames: usize,
        empty_encoded_frames: usize,
        callback_to_bitstream_p50_ms: f64,
        callback_to_bitstream_p95_ms: f64,
        callback_to_bitstream_p99_ms: f64,
        encode_p50_ms: f64,
        encode_p95_ms: f64,
        encode_p99_ms: f64,
        queue_p50_ms: f64,
        queue_p95_ms: f64,
        queue_p99_ms: f64,
        callback_queue_p50_ms: f64,
        callback_queue_p95_ms: f64,
        callback_queue_p99_ms: f64,
        callback_process_p50_ms: f64,
        callback_process_p95_ms: f64,
        callback_process_p99_ms: f64,
        elapsed_ms: f64,
        bitrate_kbps: f64,
        encoded_bytes: u64,
        psnr_average_db: Option<f64>,
        psnr_min_db: Option<f64>,
        stream_file: String,
        reference_file: String,
    }

    #[test]
    #[ignore = "injected encode-path benchmark: cargo test --release --features media macos_capture::tests::benchmark_injected_encode_path -- --ignored --nocapture --test-threads=1"]
    fn benchmark_injected_encode_path() {
        // This injects independent IOSurfaces through a Rust callback queue. It
        // measures the encode path, not SCStream pool capacity or starvation.
        let directory_override = std::env::var_os("NANOCTL_MACOS_BENCH_DIR");
        let temporary_directory = directory_override
            .is_none()
            .then(|| tempfile::tempdir().unwrap());
        let directory = directory_override
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| temporary_directory.as_ref().unwrap().path().to_path_buf());
        std::fs::create_dir_all(&directory).unwrap();
        let frame_count = std::env::var("NANOCTL_MACOS_BENCH_FRAMES")
            .ok()
            .and_then(|value| value.parse::<usize>().ok());
        let filter = std::env::var("NANOCTL_MACOS_BENCH_FILTER").ok();
        let mut reports = Vec::new();
        for (width, height, bitrate_kbps) in [(1_920, 1_080, 30_000), (2_560, 1_440, 45_000)] {
            for fps in [60_u16, 120] {
                for scene in [BenchScene::Scroll, BenchScene::Gaming] {
                    let label = format!("{}-{}x{}-{}", scene.name(), width, height, fps);
                    if filter
                        .as_deref()
                        .is_some_and(|filter| !label.contains(filter))
                    {
                        continue;
                    }
                    let frames = frame_count.unwrap_or(usize::from(fps) * 2);
                    reports.push(run_injected_encode_case(
                        &directory,
                        scene,
                        width,
                        height,
                        fps,
                        bitrate_kbps,
                        frames,
                    ));
                }
            }
        }
        let json = serde_json::to_string_pretty(&reports).unwrap();
        std::fs::write(directory.join("injected-encode-path.json"), &json).unwrap();
        println!("{json}");
    }

    fn run_injected_encode_case(
        directory: &std::path::Path,
        scene: BenchScene,
        width: u32,
        height: u32,
        fps: u16,
        bitrate_kbps: u32,
        frame_count: usize,
    ) -> InjectedEncodeCaseReport {
        use std::io::Write;
        use std::sync::atomic::AtomicBool;

        const POOL_FRAMES: usize = 60;
        let label = format!("{}-{}x{}-{}", scene.name(), width, height, fps);
        eprintln!("building {label} injected encode-path NV12 frame pool");
        let (natives, references) = build_nv12_frame_pool(scene, width, height, POOL_FRAMES);
        let source_indices = natives
            .iter()
            .enumerate()
            .map(|(index, native)| (native.vt_pixel_buffer() as usize, index))
            .collect::<std::collections::HashMap<_, _>>();
        let latest = std::sync::Arc::new(super::super::LatestFrame::default());
        let mut encoder = super::super::CaptureEncoder::from_injected(
            width,
            height,
            latest.clone(),
            bitrate_kbps,
            fps,
            width,
            height,
            crate::config::LatencyMode::Responsiveness,
            crate::config::EncoderPreference::Hardware,
            crate::codec::VideoCodec::H264,
            true,
            true,
            false,
        )
        .unwrap();
        struct InjectedFrame {
            native: super::super::NativeVideoFrame,
            emit_gen: u64,
            produced_at: std::time::Instant,
        }

        let callback_queue_capacity = super::capture_queue_depth() as usize;
        let (injected_tx, injected_rx) = std::sync::mpsc::sync_channel(callback_queue_capacity);
        let (callback_tx, callback_rx) = std::sync::mpsc::channel();
        let callback_queue_dropped = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let producer_dropped = callback_queue_dropped.clone();
        let producer_natives = natives.clone();
        let producer = std::thread::spawn(move || {
            let interval = std::time::Duration::from_secs_f64(1.0 / f64::from(fps));
            let started = std::time::Instant::now();
            for index in 0..frame_count {
                let due = started + interval.mul_f64(index as f64);
                let now = std::time::Instant::now();
                if now < due {
                    std::thread::sleep(due - now);
                }
                let emission = InjectedFrame {
                    native: producer_natives[index % producer_natives.len()].clone(),
                    emit_gen: index as u64 + 1,
                    produced_at: std::time::Instant::now(),
                };
                match injected_tx.try_send(emission) {
                    Ok(()) => {}
                    Err(std::sync::mpsc::TrySendError::Full(_)) => {
                        producer_dropped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break,
                }
            }
        });
        let injection_done = std::sync::Arc::new(AtomicBool::new(false));
        let callback_done = injection_done.clone();
        let callback_latest = latest.clone();
        let callback = std::thread::spawn(move || {
            while let Ok(emission) = injected_rx.recv() {
                let callback_started = std::time::Instant::now();
                let queue_delay = callback_started.saturating_duration_since(emission.produced_at);
                callback_latest.replace_impl_at(
                    super::super::Frame::new(width, height, Vec::new()),
                    super::super::PixelFormat::Bgra,
                    Some(true),
                    emission.emit_gen,
                    Some(vec![super::super::DirtyRect {
                        left: 0,
                        top: 0,
                        right: width,
                        bottom: height,
                    }]),
                    Some(emission.native),
                    Some((width, height)),
                    callback_started,
                );
                let _ = callback_tx.send((
                    queue_delay.as_micros() as f64 / 1_000.0,
                    callback_started.elapsed().as_micros() as f64 / 1_000.0,
                ));
            }
            callback_done.store(true, std::sync::atomic::Ordering::Release);
        });

        let stream_path = directory.join(format!("{label}.h264"));
        let reference_path = directory.join(format!("{label}-reference.nv12"));
        let mut stream = std::fs::File::create(&stream_path).unwrap();
        let stopped = AtomicBool::new(false);
        let mut pacer = crate::adaptive::DamagePacer::new(fps);
        let mut pending: Option<std::sync::Arc<super::super::CapturedFrame>> = None;
        let mut last_encoded: Option<std::sync::Arc<super::super::CapturedFrame>> = None;
        let mut capture_to_encode = Vec::new();
        let mut encode = Vec::new();
        let mut queue = Vec::new();
        let mut encoded_indices = Vec::new();
        let mut reference_pool_indices: Vec<usize> = Vec::with_capacity(frame_count);
        let mut stale_encoded = 0_usize;
        let mut empty_encoded = 0_usize;
        let mut encoded_bytes = 0_u64;
        let started = std::time::Instant::now();
        loop {
            let now = std::time::Instant::now();
            let wait = if pending.is_some() {
                pacer.next_deadline(now).saturating_duration_since(now)
            } else {
                std::time::Duration::from_millis(50)
            }
            .min(std::time::Duration::from_millis(16));
            let fresh = latest.take_until_stopped(wait, &stopped).unwrap();
            let mut changed = false;
            if let Some(frame) = fresh {
                changed = last_encoded
                    .as_ref()
                    .is_none_or(|previous| frame.differs_from(previous));
                pending = Some(frame);
            }
            if injection_done.load(std::sync::atomic::Ordering::Acquire) {
                let pending_encoded = pending.as_ref().is_some_and(|frame| {
                    last_encoded
                        .as_ref()
                        .is_some_and(|previous| std::sync::Arc::ptr_eq(frame, previous))
                });
                if pending.is_none() || pending_encoded {
                    break;
                }
            }
            let Some(captured) = pending.clone() else {
                continue;
            };
            if crate::adaptive::PaceAction::Skip
                == pacer.on_frame(std::time::Instant::now(), changed, false)
            {
                continue;
            }
            let native = captured.native.as_ref().expect("benchmark native frame");
            let pool_index = source_indices[&(native.vt_pixel_buffer() as usize)];
            let logical_index = captured.emit_gen as usize - 1;
            let (encoded, timing) = encoder
                .encode_captured_frame(&captured, width, height)
                .unwrap();
            capture_to_encode.push(timing.capture_to_encode.as_micros() as f64 / 1_000.0);
            encode.push(timing.encode.as_micros() as f64 / 1_000.0);
            queue.push(timing.queue.as_micros() as f64 / 1_000.0);
            encoded_indices.push(logical_index);
            if encoded.bytes.is_empty() {
                empty_encoded += 1;
            } else {
                stream.write_all(&encoded.bytes).unwrap();
                reference_pool_indices.push(pool_index);
                encoded_bytes += encoded.bytes.len() as u64;
            }
            // Match production retention while the next frame is captured and encoded.
            last_encoded = Some(captured.clone());
            if injection_done.load(std::sync::atomic::Ordering::Acquire)
                && encoded_indices.last().copied() == Some(logical_index)
                && pending
                    .as_ref()
                    .is_some_and(|frame| frame.emit_gen as usize - 1 == logical_index)
            {
                break;
            }
            if started.elapsed() > std::time::Duration::from_secs(20) {
                panic!("{label} benchmark consumer did not drain");
            }
        }
        producer.join().unwrap();
        callback.join().unwrap();
        let elapsed_seconds = started.elapsed().as_secs_f64();
        let elapsed_ms = elapsed_seconds * 1e3;
        let callback_metrics = callback_rx.try_iter().collect::<Vec<_>>();
        let mut callback_queue = callback_metrics
            .iter()
            .map(|(queue, _)| *queue)
            .collect::<Vec<_>>();
        let mut callback_process = callback_metrics
            .iter()
            .map(|(_, process)| *process)
            .collect::<Vec<_>>();
        callback_queue.sort_by(f64::total_cmp);
        callback_process.sort_by(f64::total_cmp);
        stream.flush().unwrap();
        // Write raw references after timing ends so disk I/O cannot delay frame takes.
        let mut reference =
            std::io::BufWriter::new(std::fs::File::create(&reference_path).unwrap());
        for pool_index in reference_pool_indices {
            reference.write_all(&references[pool_index]).unwrap();
        }
        reference.flush().unwrap();

        capture_to_encode.sort_by(f64::total_cmp);
        encode.sort_by(f64::total_cmp);
        queue.sort_by(f64::total_cmp);
        let unique = encoded_indices
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        let encoded_frames = encoded_indices.len();
        let dropped_frames = frame_count.saturating_sub(unique);
        let callback_queue_dropped_frames =
            callback_queue_dropped.load(std::sync::atomic::Ordering::Relaxed);
        let latest_slot_dropped_frames =
            dropped_frames.saturating_sub(callback_queue_dropped_frames);
        stale_encoded += encoded_frames.saturating_sub(unique);
        let (psnr_average_db, psnr_min_db) =
            measure_psnr(&reference_path, &stream_path, width, height);
        InjectedEncodeCaseReport {
            scene: scene.name().into(),
            width,
            height,
            fps,
            callback_queue_capacity,
            produced_frames: frame_count,
            encoded_frames,
            unique_frames_encoded: unique,
            dropped_frames,
            callback_queue_dropped_frames,
            latest_slot_dropped_frames,
            stale_encoded_frames: stale_encoded,
            empty_encoded_frames: empty_encoded,
            callback_to_bitstream_p50_ms: percentile(&capture_to_encode, 0.50),
            callback_to_bitstream_p95_ms: percentile(&capture_to_encode, 0.95),
            callback_to_bitstream_p99_ms: percentile(&capture_to_encode, 0.99),
            encode_p50_ms: percentile(&encode, 0.50),
            encode_p95_ms: percentile(&encode, 0.95),
            encode_p99_ms: percentile(&encode, 0.99),
            queue_p50_ms: percentile(&queue, 0.50),
            queue_p95_ms: percentile(&queue, 0.95),
            queue_p99_ms: percentile(&queue, 0.99),
            callback_queue_p50_ms: percentile_or_zero(&callback_queue, 0.50),
            callback_queue_p95_ms: percentile_or_zero(&callback_queue, 0.95),
            callback_queue_p99_ms: percentile_or_zero(&callback_queue, 0.99),
            callback_process_p50_ms: percentile_or_zero(&callback_process, 0.50),
            callback_process_p95_ms: percentile_or_zero(&callback_process, 0.95),
            callback_process_p99_ms: percentile_or_zero(&callback_process, 0.99),
            elapsed_ms,
            bitrate_kbps: encoded_bytes as f64 * 8.0 / elapsed_seconds / 1_000.0,
            encoded_bytes,
            psnr_average_db,
            psnr_min_db,
            stream_file: stream_path.file_name().unwrap().to_string_lossy().into(),
            reference_file: reference_path.file_name().unwrap().to_string_lossy().into(),
        }
    }

    fn percentile(sorted: &[f64], fraction: f64) -> f64 {
        sorted[((sorted.len() as f64 * fraction).ceil() as usize).saturating_sub(1)]
    }

    fn percentile_or_zero(sorted: &[f64], fraction: f64) -> f64 {
        if sorted.is_empty() {
            0.0
        } else {
            percentile(sorted, fraction)
        }
    }

    fn measure_psnr(
        reference: &std::path::Path,
        stream: &std::path::Path,
        width: u32,
        height: u32,
    ) -> (Option<f64>, Option<f64>) {
        let size = format!("{width}x{height}");
        let output = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "nv12",
                "-s",
                &size,
                "-i",
            ])
            .arg(reference)
            .args(["-i"])
            .arg(stream)
            .args(["-lavfi", "psnr", "-f", "null", "-"])
            .output();
        let Ok(output) = output else {
            return (None, None);
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut average = None;
        let mut minimum = None;
        for token in stderr.split_whitespace() {
            if let Some(value) = token.strip_prefix("average:") {
                average = value.parse::<f64>().ok().or(average);
            }
            if let Some(value) = token.strip_prefix("min:") {
                minimum = value.parse::<f64>().ok().or(minimum);
            }
        }
        if average.is_none() {
            eprintln!("ffmpeg PSNR failed or produced no summary: {stderr}");
        }
        (average, minimum)
    }

    #[cfg(feature = "svt-av1")]
    #[test]
    fn direct_i420_copy_preserves_padded_rows_and_chroma_order() {
        use super::super::I420Frame;
        let (width, height) = (318, 178);
        let surface = create_nv12_surface(width, height);
        let pixels = width * height;
        let input: Vec<u8> = (0..pixels * 3 / 2).map(|i| (i % 251) as u8).collect();
        fill_nv12_surface(&surface, width, height, &input);
        let frame = native_from_nv12_surface(&surface);
        let mut wrong = I420Frame::new(width + 2, height).unwrap();
        assert!(frame.copy_nv12_into(&mut wrong).is_err());
        let mut output = I420Frame::new(width, height).unwrap();
        frame.copy_nv12_into(&mut output).unwrap();
        let (luma, chroma) = output.bytes.split_at(pixels);
        assert_eq!(luma, &input[..pixels]);
        let (u, v) = chroma.split_at(pixels / 4);
        for (i, pair) in input[pixels..].chunks_exact(2).enumerate() {
            assert_eq!([u[i], v[i]], pair);
        }
        assert!(frame.to_bgra_frame().is_ok());
    }

    fn build_nv12_frame_pool(
        scene: BenchScene,
        width: u32,
        height: u32,
        frames: usize,
    ) -> (Vec<super::super::NativeVideoFrame>, Vec<Vec<u8>>) {
        let mut natives = Vec::with_capacity(frames);
        let mut references = Vec::with_capacity(frames);
        for index in 0..frames {
            let bgra = synthetic_bgra_frame(scene, width, height, index, frames);
            let mut nv12 = yuv::YuvBiPlanarImageMut::<u8>::alloc(
                width,
                height,
                yuv::YuvChromaSubsampling::Yuv420,
            );
            yuv::bgra_to_yuv_nv12(
                &mut nv12,
                &bgra,
                width * 4,
                yuv::YuvRange::Limited,
                yuv::YuvStandardMatrix::Bt709,
                yuv::YuvConversionMode::Balanced,
            )
            .unwrap();
            let mut packed = Vec::with_capacity(width as usize * height as usize * 3 / 2);
            packed.extend_from_slice(nv12.y_plane.borrow());
            packed.extend_from_slice(nv12.uv_plane.borrow());
            let surface = create_nv12_surface(width as usize, height as usize);
            fill_nv12_surface(&surface, width as usize, height as usize, &packed);
            natives.push(native_from_nv12_surface(&surface));
            references.push(packed);
        }
        (natives, references)
    }

    fn synthetic_bgra_frame(
        scene: BenchScene,
        width: u32,
        height: u32,
        index: usize,
        cycle: usize,
    ) -> Vec<u8> {
        let width = width as usize;
        let height = height as usize;
        let mut pixels = vec![0_u8; width * height * 4];
        let scroll_period = 216_usize;
        let scroll = match scene {
            BenchScene::Scroll => index * scroll_period / cycle,
            BenchScene::Gaming => 0,
        };
        let phase = index as f64 / cycle as f64 * std::f64::consts::TAU;
        let camera_x = (phase.cos() * 0.5 + 0.5) * 640.0;
        let camera_y = (phase.sin() * 0.5 + 0.5) * 360.0;
        for y in 0..height {
            let source_y = y + scroll;
            for x in 0..width {
                let offset = (y * width + x) * 4;
                let (mut blue, mut green, mut red) = if matches!(scene, BenchScene::Scroll) {
                    let periodic_y = source_y % scroll_period;
                    let text_cell = ((x / 9) + (periodic_y / 12) * 173) % 37;
                    let text_row = periodic_y % 12;
                    let text_col = x % 9;
                    let glyph_on = text_row > 1
                        && text_row < 10
                        && text_col > 0
                        && text_col < 7
                        && (((text_cell as u32)
                            .wrapping_mul(1103515245)
                            .wrapping_add((text_row * 31 + text_col * 17) as u32))
                            & 7)
                            < 3;
                    let editor_panel = x > width / 12 && x < width * 11 / 12 && y > height / 14;
                    let line_shade = if (periodic_y / 18).is_multiple_of(2) {
                        222
                    } else {
                        207
                    };
                    let mut b = if editor_panel { line_shade } else { 174 };
                    let mut g = if editor_panel { line_shade } else { 178 };
                    let mut r = if editor_panel { line_shade } else { 184 };
                    if glyph_on && editor_panel {
                        let syntax = text_cell % 5;
                        b = [38, 160, 72, 210, 44][syntax];
                        g = [42, 92, 172, 112, 164][syntax];
                        r = [46, 48, 220, 70, 190][syntax];
                    }
                    if x >= width * 11 / 12 + 8 && x < width * 11 / 12 + 16 {
                        b = 116;
                        g = 118;
                        r = 122;
                    }
                    if x < 18 && editor_panel {
                        b = 148;
                        g = 150;
                        r = 154;
                    }
                    (b, g, r)
                } else {
                    let world_x = x as f64 + camera_x;
                    let world_y = y as f64 + camera_y;
                    let nx = world_x as u32;
                    let ny = world_y as u32;
                    let hash = nx
                        .wrapping_mul(1664525)
                        .wrapping_add(ny.wrapping_mul(1013904223))
                        .rotate_left(ny & 7);
                    let terrain = ((nx / 128).wrapping_add(ny / 96) & 1) as u8 * 72;
                    let detail = ((hash >> 20) as u8) / 4;
                    let mut b = 42 + detail / 3 + terrain / 4;
                    let mut g = 74 + detail / 2 + terrain / 3;
                    let mut r = 32 + detail / 4 + terrain / 5;
                    if ((nx / 32) ^ (ny / 32)) & 1 == 0 {
                        b = b.saturating_add(18);
                        g = g.saturating_add(14);
                        r = r.saturating_add(8);
                    }
                    let player_x = width as f64 * (0.5 + 0.32 * phase.sin());
                    let player_y = height as f64 * (0.5 + 0.24 * phase.cos());
                    let dx = x as f64 - player_x;
                    let dy = y as f64 - player_y;
                    if dx.abs() < width as f64 / 12.0 && dy.abs() < height as f64 / 9.0 {
                        let edge =
                            dx.abs() > width as f64 / 14.0 || dy.abs() > height as f64 / 10.0;
                        b = if edge { 250 } else { 190 };
                        g = if edge { 210 } else { 70 + ((x + y) % 90) as u8 };
                        r = if edge { 80 } else { 28 };
                    }
                    if y < height / 14 {
                        b = 30;
                        g = 32;
                        r = 36;
                        if x > width / 24 && x < width / 3 {
                            let pulse = ((index * 17 + x) % 97) as u8;
                            b = 150 + pulse / 4;
                            g = 60;
                            r = 42;
                        }
                    }
                    (b, g, r)
                };
                if matches!(scene, BenchScene::Scroll) {
                    let cursor_x = width / 4 + ((index * 13) % (width / 2));
                    let cursor_y = height / 5 + ((index * 7) % (height / 2));
                    if x == cursor_x && (cursor_y..cursor_y + 14).contains(&y) {
                        blue = 30;
                        green = 30;
                        red = 30;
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

    fn create_nv12_surface(width: usize, height: usize) -> apple_cf::iosurface::IOSurface {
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
        apple_cf::iosurface::IOSurface::create_with_properties(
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

    fn fill_nv12_surface(
        surface: &apple_cf::iosurface::IOSurface,
        width: usize,
        height: usize,
        data: &[u8],
    ) {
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

    fn native_from_nv12_surface(
        surface: &apple_cf::iosurface::IOSurface,
    ) -> super::super::NativeVideoFrame {
        let mut pixel_buffer: videotoolbox::ffi::CVPixelBufferRef = std::ptr::null_mut();
        let status = unsafe {
            videotoolbox::ffi::CVPixelBufferCreateWithIOSurface(
                videotoolbox::ffi::kCFAllocatorDefault,
                surface.as_ptr().cast::<std::ffi::c_void>(),
                std::ptr::null(),
                &mut pixel_buffer,
            )
        };
        assert_eq!(status, 0, "cannot wrap NV12 IOSurface");
        let pixels = unsafe {
            objc2_core_foundation::CFRetained::from_raw(
                std::ptr::NonNull::new(pixel_buffer.cast::<objc2_core_video::CVPixelBuffer>())
                    .unwrap(),
            )
        };
        super::super::NativeVideoFrame::new(pixels).expect("NV12 IOSurface pixel buffer")
    }
}
