//! ScreenCaptureKit system-audio capture.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send, sel};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, kAudioFormatFlagIsBigEndian, kAudioFormatFlagIsFloat,
    kAudioFormatFlagIsNonInterleaved, kAudioFormatLinearPCM,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    CMAudioFormatDescriptionGetStreamBasicDescription, CMBlockBuffer, CMSampleBuffer, CMTime,
    kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamOutput, SCStreamOutputType,
};
use tokio::sync::oneshot;

use crate::audio::{FloatPcmFramer, PCM_QUEUE_CAPACITY, PcmReceiver, PcmSender, pcm_channel};

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_AUDIO_BUFFER_LIST_BYTES: usize = 1 << 20;

struct AudioOutputState {
    sender: PcmSender,
    framer: Mutex<FloatPcmFramer>,
    failure_logged: AtomicBool,
}

impl AudioOutputState {
    fn lock_framer(&self) -> MutexGuard<'_, FloatPcmFramer> {
        self.framer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn fail_once(&self, error: anyhow::Error) {
        if !self.failure_logged.swap(true, Ordering::AcqRel) {
            tracing::warn!(%error, "ScreenCaptureKit audio capture failed");
        }
        self.sender.close();
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "NanoctlScreenAudioOutput"]
    #[ivars = AudioOutputState]
    struct AudioOutput;

    unsafe impl NSObjectProtocol for AudioOutput {}

    unsafe impl SCStreamOutput for AudioOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn stream_did_output_sample_buffer(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            if kind != SCStreamOutputType::Audio {
                return;
            }
            let state = self.ivars();
            if state.failure_logged.load(Ordering::Acquire) {
                return;
            }
            let mut framer = state.lock_framer();
            if let Err(error) = unsafe { append_sample_buffer(sample, &mut framer, &state.sender) }
            {
                drop(framer);
                state.fail_once(error);
            }
        }
    }

    unsafe impl SCStreamDelegate for AudioOutput {
        #[unsafe(method(stream:didStopWithError:))]
        unsafe fn stream_did_stop(&self, _stream: &SCStream, err: &NSError) {
            tracing::warn!(%err, "ScreenCaptureKit audio stream stopped");
            self.ivars().sender.close();
        }
    }
);

fn validate_format(
    sample: &CMSampleBuffer,
) -> Result<objc2_core_audio_types::AudioStreamBasicDescription> {
    let description =
        unsafe { sample.format_description() }.context("audio sample has no format description")?;
    let asbd = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&description) };
    ensure!(
        !asbd.is_null(),
        "audio format description has no stream description"
    );
    let asbd = unsafe { *asbd };
    ensure!(
        asbd.mFormatID == kAudioFormatLinearPCM,
        "ScreenCaptureKit audio is not linear PCM (format {:#x})",
        asbd.mFormatID
    );
    ensure!(
        asbd.mFormatFlags & kAudioFormatFlagIsFloat != 0,
        "ScreenCaptureKit audio is not float PCM (flags {:#x})",
        asbd.mFormatFlags
    );
    ensure!(
        asbd.mFormatFlags & kAudioFormatFlagIsBigEndian == 0,
        "big-endian ScreenCaptureKit audio is unsupported"
    );
    ensure!(
        asbd.mBitsPerChannel == 32,
        "ScreenCaptureKit audio is not float32 ({} bits/channel)",
        asbd.mBitsPerChannel
    );
    ensure!(
        (asbd.mSampleRate - 48_000.0).abs() < 0.5,
        "ScreenCaptureKit audio sample rate is {}, not 48000",
        asbd.mSampleRate
    );
    ensure!(
        asbd.mChannelsPerFrame > 0 && asbd.mChannelsPerFrame <= 8,
        "unsupported ScreenCaptureKit channel count {}",
        asbd.mChannelsPerFrame
    );
    Ok(asbd)
}

unsafe fn copy_audio_buffer_list(
    sample: &CMSampleBuffer,
    callback: impl FnOnce(&[AudioBuffer]) -> Result<()>,
) -> Result<()> {
    let mut needed = 0_usize;
    let status = unsafe {
        sample.audio_buffer_list_with_retained_block_buffer(
            &mut needed,
            std::ptr::null_mut(),
            0,
            None,
            None,
            0,
            std::ptr::null_mut(),
        )
    };
    ensure!(
        status == 0,
        "querying ScreenCaptureKit audio buffer list failed with OSStatus {status}"
    );
    let header_bytes = std::mem::offset_of!(AudioBufferList, mBuffers);
    ensure!(
        needed >= header_bytes + std::mem::size_of::<AudioBuffer>()
            && needed <= MAX_AUDIO_BUFFER_LIST_BYTES,
        "invalid ScreenCaptureKit audio buffer list size {needed}"
    );

    // Vec<u64> gives the AudioBufferList pointer its required pointer alignment.
    let mut storage = vec![0_u64; needed.div_ceil(std::mem::size_of::<u64>())];
    let list = storage.as_mut_ptr().cast::<AudioBufferList>();
    let mut block_buffer = std::ptr::null_mut::<CMBlockBuffer>();
    let status = unsafe {
        sample.audio_buffer_list_with_retained_block_buffer(
            std::ptr::null_mut(),
            list,
            needed,
            None,
            None,
            kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            &mut block_buffer,
        )
    };
    ensure!(
        status == 0,
        "reading ScreenCaptureKit audio buffer list failed with OSStatus {status}"
    );
    let block_buffer = NonNull::new(block_buffer)
        .map(|ptr| unsafe { CFRetained::from_raw(ptr) })
        .context("ScreenCaptureKit returned no retained audio block buffer")?;

    let buffer_count = unsafe { (*list).mNumberBuffers } as usize;
    let max_buffers = (needed - header_bytes) / std::mem::size_of::<AudioBuffer>();
    ensure!(
        buffer_count > 0 && buffer_count <= max_buffers,
        "invalid ScreenCaptureKit audio buffer count {buffer_count}"
    );
    let buffers = unsafe { std::slice::from_raw_parts((*list).mBuffers.as_ptr(), buffer_count) };
    let result = callback(buffers);
    drop(block_buffer);
    result
}

unsafe fn buffer_f32_samples(buffer: &AudioBuffer) -> Result<&[f32]> {
    let byte_len = buffer.mDataByteSize as usize;
    if byte_len == 0 {
        return Ok(&[]);
    }
    ensure!(!buffer.mData.is_null(), "audio buffer has null sample data");
    ensure!(
        byte_len.is_multiple_of(std::mem::size_of::<f32>()),
        "audio buffer byte length {byte_len} is not float32-aligned"
    );
    ensure!(
        (buffer.mData as usize).is_multiple_of(std::mem::align_of::<f32>()),
        "audio buffer sample data is not float32-aligned"
    );
    Ok(unsafe {
        std::slice::from_raw_parts(
            buffer.mData.cast::<f32>(),
            byte_len / std::mem::size_of::<f32>(),
        )
    })
}

unsafe fn append_sample_buffer(
    sample: &CMSampleBuffer,
    framer: &mut FloatPcmFramer,
    sender: &PcmSender,
) -> Result<()> {
    if !unsafe { sample.data_is_ready() } {
        return Ok(());
    }
    let asbd = validate_format(sample)?;
    let channels = asbd.mChannelsPerFrame as usize;
    let planar = asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0;
    unsafe {
        copy_audio_buffer_list(sample, |buffers| {
            let frames = if planar {
                ensure!(
                    buffers.len() >= channels,
                    "planar audio has {} buffers for {channels} channels",
                    buffers.len()
                );
                let mut planes = Vec::with_capacity(channels);
                for buffer in &buffers[..channels] {
                    ensure!(
                        buffer.mNumberChannels == 1,
                        "planar audio buffer has {} channels",
                        buffer.mNumberChannels
                    );
                    planes.push(buffer_f32_samples(buffer)?);
                }
                framer.push_planar(&planes)
            } else {
                let buffer = &buffers[0];
                let buffer_channels = buffer.mNumberChannels as usize;
                ensure!(
                    buffer_channels == channels,
                    "interleaved audio buffer has {buffer_channels} channels, expected {channels}"
                );
                let samples = buffer_f32_samples(buffer)?;
                framer.push_interleaved(samples, channels)
            };
            for frame in frames {
                let _ = sender.send_drop_oldest(frame);
            }
            Ok(())
        })
    }
}

/// Dropping the sender requests shutdown without waiting for ScreenCaptureKit.
/// The owner thread also cleans up if startup is cancelled before it completes.
pub(crate) struct AudioCapture {
    _shutdown: oneshot::Sender<()>,
}

impl AudioCapture {
    async fn start_with<T: 'static>(
        start: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<Self> {
        let (shutdown, stopped) = oneshot::channel();
        let capture = Self {
            _shutdown: shutdown,
        };
        let (ready, started) = oneshot::channel();
        std::thread::Builder::new()
            .name("audio-screencapturekit".into())
            .spawn(move || match start() {
                Ok(stream) => {
                    if ready.send(Ok(())).is_ok() {
                        let _ = stopped.blocking_recv();
                    }
                    // The stream never crosses threads, including on startup failure
                    // or cancellation. Its destructor may wait for Apple's callback.
                    drop(stream);
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            })
            .context("spawning ScreenCaptureKit audio owner")?;
        started
            .await
            .context("ScreenCaptureKit audio owner stopped during startup")??;
        Ok(capture)
    }
}

struct StreamCapture {
    stream: Retained<SCStream>,
    _output: Retained<AudioOutput>,
    _queue: DispatchRetained<DispatchQueue>,
}

fn stream_configuration() -> Retained<SCStreamConfiguration> {
    unsafe {
        let config = SCStreamConfiguration::new();
        config.setWidth(64);
        config.setHeight(64);
        config.setMinimumFrameInterval(CMTime::new(1, 1));
        config.setShowsCursor(false);
        config.setCapturesAudio(true);
        config.setExcludesCurrentProcessAudio(true);
        config.setSampleRate(48_000);
        config.setChannelCount(2);
        config
    }
}

impl StreamCapture {
    fn start(sender: PcmSender) -> Result<Self> {
        ensure!(
            supported(),
            "ScreenCaptureKit system audio is unsupported on this macOS version"
        );
        autoreleasepool(|_| {
            let display = any_display()?;
            let capture = unsafe {
                let filter = SCContentFilter::initWithDisplay_excludingWindows(
                    SCContentFilter::alloc(),
                    &display.0,
                    &NSArray::new(),
                );
                let config = stream_configuration();

                let this = AudioOutput::alloc().set_ivars(AudioOutputState {
                    sender,
                    framer: Mutex::new(FloatPcmFramer::default()),
                    failure_logged: AtomicBool::new(false),
                });
                let output: Retained<AudioOutput> = msg_send![super(this), init];
                let queue = DispatchQueue::new("nanoctl.capture.audio", DispatchQueueAttr::SERIAL);
                let stream = SCStream::initWithFilter_configuration_delegate(
                    SCStream::alloc(),
                    &filter,
                    &config,
                    Some(ProtocolObject::from_ref(&*output)),
                );
                for kind in [SCStreamOutputType::Audio, SCStreamOutputType::Screen] {
                    stream
                        .addStreamOutput_type_sampleHandlerQueue_error(
                            ProtocolObject::from_ref(&*output),
                            kind,
                            Some(&queue),
                        )
                        .map_err(|err| anyhow::anyhow!("{err}"))?;
                }
                Self {
                    stream,
                    _output: output,
                    _queue: queue,
                }
            };
            completion(|done| unsafe {
                capture.stream.startCaptureWithCompletionHandler(Some(done));
            })
            .context("starting ScreenCaptureKit audio")?;
            Ok(capture)
        })
    }
}

impl Drop for StreamCapture {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            if let Err(error) = completion(|done| unsafe {
                self.stream.stopCaptureWithCompletionHandler(Some(done));
            }) {
                tracing::debug!(%error, "stopping ScreenCaptureKit audio");
            }
        });
    }
}

pub(crate) async fn capture() -> Result<(AudioCapture, PcmReceiver)> {
    let (sender, receiver) = pcm_channel(PCM_QUEUE_CAPACITY);
    let capture = AudioCapture::start_with(move || StreamCapture::start(sender)).await?;
    Ok((capture, receiver))
}

pub(crate) fn supported() -> bool {
    autoreleasepool(|_| unsafe {
        let config = SCStreamConfiguration::new();
        config.respondsToSelector(sel!(setCapturesAudio:))
            && config.respondsToSelector(sel!(setExcludesCurrentProcessAudio:))
            && config.respondsToSelector(sel!(setSampleRate:))
            && config.respondsToSelector(sel!(setChannelCount:))
    })
}

struct ShareableDisplay(Retained<SCDisplay>);

// SAFETY: SCDisplay is an immutable display descriptor. Only the retained
// descriptor is sent; shareable-content arrays stay on Apple's callback.
unsafe impl Send for ShareableDisplay {}

fn any_display() -> Result<ShareableDisplay> {
    let (ready, result) = mpsc::channel();
    let handler = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            let display = unsafe { content.as_ref() }
                .ok_or_else(|| error_message(error))
                .and_then(|content| unsafe {
                    let displays = content.displays();
                    if displays.count() == 0 {
                        Err("ScreenCaptureKit found no displays".to_owned())
                    } else {
                        Ok(ShareableDisplay(displays.objectAtIndex(0)))
                    }
                });
            let _ = ready.send(display);
        },
    );
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(false, true, &handler);
    }
    result
        .recv_timeout(CAPTURE_TIMEOUT)
        .context("ScreenCaptureKit display lookup timed out")?
        .map_err(anyhow::Error::msg)
}

fn error_message(error: *mut NSError) -> String {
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
    use super::*;

    // A non-Send stand-in for SCStream whose destructor waits for an explicit
    // release. Channel ordering checks the lifecycle without speed thresholds.
    struct ThreadBoundCapture {
        _not_send: std::rc::Rc<()>,
        owner: std::thread::ThreadId,
        stopping: Option<oneshot::Sender<std::thread::ThreadId>>,
        finish_stop: mpsc::Receiver<()>,
        stopped: Option<oneshot::Sender<()>>,
    }

    impl Drop for ThreadBoundCapture {
        fn drop(&mut self) {
            let thread = std::thread::current().id();
            assert_eq!(thread, self.owner);
            let _ = self.stopping.take().unwrap().send(thread);
            self.finish_stop.recv().unwrap();
            let _ = self.stopped.take().unwrap().send(());
        }
    }

    async fn check_capture_lifecycle(cancel_startup: bool) {
        let runtime_thread = std::thread::current().id();
        let (starting, started) = oneshot::channel();
        let (finish_start, start_allowed) = mpsc::channel();
        let (stopping, stop_started) = oneshot::channel();
        let (finish_stop, stop_allowed) = mpsc::channel();
        let (stopped, stop_finished) = oneshot::channel();
        let startup = tokio::spawn(AudioCapture::start_with(move || {
            let owner = std::thread::current().id();
            let _ = starting.send(owner);
            start_allowed.recv()?;
            Ok(ThreadBoundCapture {
                _not_send: std::rc::Rc::new(()),
                owner,
                stopping: Some(stopping),
                finish_stop: stop_allowed,
                stopped: Some(stopped),
            })
        }));

        // The current-thread runtime must remain free while startup waits.
        let owner = started.await.unwrap();
        assert_ne!(owner, runtime_thread);
        if cancel_startup {
            startup.abort();
            assert!(matches!(startup.await, Err(error) if error.is_cancelled()));
            finish_start.send(()).unwrap();
        } else {
            finish_start.send(()).unwrap();
            let capture = startup.await.unwrap().unwrap();
            drop(capture);
        }
        // Drop must return before teardown can finish on the owner thread.
        assert_eq!(stop_started.await.unwrap(), owner);
        finish_stop.send(()).unwrap();
        stop_finished.await.unwrap();
    }

    #[tokio::test]
    async fn capture_startup_and_shutdown_do_not_block_the_runtime() {
        check_capture_lifecycle(false).await;
    }

    #[tokio::test]
    async fn cancelled_startup_tears_down_on_the_owner_thread() {
        check_capture_lifecycle(true).await;
    }

    #[test]
    fn stream_configuration_requests_exact_opus_input_format() {
        if !supported() {
            return;
        }
        let config = stream_configuration();
        unsafe {
            assert_eq!(config.minimumFrameInterval(), CMTime::new(1, 1));
            assert_eq!(config.width(), 64);
            assert_eq!(config.height(), 64);
            assert!(config.capturesAudio());
            assert!(config.excludesCurrentProcessAudio());
            assert_eq!(config.sampleRate(), 48_000);
            assert_eq!(config.channelCount(), 2);
        }
    }

    #[tokio::test]
    #[ignore = "requires Screen Recording permission and system audio output"]
    async fn manual_screen_capture_audio_delivers_exact_opus_frames() {
        let (capture, receiver) = capture().await.expect("start ScreenCaptureKit audio");
        let (done, frames) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut captured = Vec::new();
            for _ in 0..25 {
                captured.push(receiver.blocking_recv());
            }
            let _ = done.send(captured);
        });
        let _player = std::process::Command::new("afplay")
            .arg("/System/Library/Sounds/Pop.aiff")
            .spawn();
        let received = frames.recv_timeout(Duration::from_secs(5));
        drop(capture);
        let captured = received.expect("timed out waiting for ScreenCaptureKit audio");
        assert!(captured.iter().all(Option::is_some));
        assert!(
            captured
                .iter()
                .flatten()
                .all(|frame| frame.len() == 960 * 2)
        );
        let energy: u64 = captured
            .iter()
            .flatten()
            .flatten()
            .map(|sample| i64::from(*sample).pow(2) as u64)
            .sum();
        assert!(energy > 0, "captured only digital silence");
    }
}
