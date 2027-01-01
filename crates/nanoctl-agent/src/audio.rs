use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[cfg(any(target_os = "linux", target_os = "windows"))]
use anyhow::Context;
use anyhow::Result;
use tokio::sync::{mpsc, watch};

const SAMPLES: usize = 960 * 2;
// One 20 ms Opus frame per datagram. Audio has a smaller header than video,
// so the same payload fits every path that carries video, even on VBR peaks.
const MAX_OPUS_BYTES: usize = crate::udp_transport::UDP_VIDEO_CHUNK;
const MAX_AUDIO_KBPS: u32 = MAX_OPUS_BYTES as u32 * 8 / 20;

// Keep only one 20 ms frame waiting at each handoff. Consumers normally wait
// for producers, so these slots exist to absorb scheduling jitter; when the
// pipeline cannot keep up, stale PCM is discarded instead of accumulating.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows", test))]
pub(crate) const PCM_QUEUE_CAPACITY: usize = 1;
const ENCODED_QUEUE_CAPACITY: usize = 1;

#[derive(Debug)]
struct PcmQueueState {
    frames: VecDeque<Vec<i16>>,
    spare: Vec<Vec<i16>>,
}

#[derive(Debug)]
struct PcmQueueInner {
    state: Mutex<PcmQueueState>,
    frame_ready: Condvar,
    capacity: usize,
    max_spare: usize,
    open: AtomicBool,
    receiver_open: AtomicBool,
}

impl PcmQueueInner {
    fn lock_state(&self) -> MutexGuard<'_, PcmQueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn return_spare(&self, mut frame: Vec<i16>) {
        if frame.capacity() < SAMPLES {
            return;
        }
        frame.clear();
        let mut state = self.lock_state();
        if state.spare.len() < self.max_spare {
            state.spare.push(frame);
        }
    }
}

/// Bounded synchronous PCM handoff used on realtime capture callbacks. When
/// the encoder falls behind, the oldest complete frame is discarded so recovery
/// resumes with fresh audio instead of draining a stale backlog.
#[derive(Debug)]
pub(crate) struct PcmSender {
    inner: Arc<PcmQueueInner>,
}

impl PcmSender {
    /// Returns a pre-allocated PCM buffer with capacity for one 20 ms stereo
    /// frame (`SAMPLES`), reusing recycled buffers from the consumer to avoid
    /// steady-state heap allocations on realtime capture callbacks.
    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn take_buffer(&self) -> Vec<i16> {
        let mut state = self.inner.lock_state();
        if let Some(mut buf) = state.spare.pop() {
            buf.clear();
            return buf;
        }
        drop(state);
        Vec::with_capacity(SAMPLES)
    }

    pub(crate) fn send_drop_oldest(&self, frame: Vec<i16>) -> bool {
        if self.is_closed() || !self.inner.open.load(Ordering::Acquire) {
            return false;
        }
        {
            let mut state = self.inner.lock_state();
            if state.frames.len() == self.inner.capacity
                && let Some(mut evicted) = state.frames.pop_front()
                && evicted.capacity() >= SAMPLES
                && state.spare.len() < self.inner.max_spare
            {
                evicted.clear();
                state.spare.push(evicted);
            }
            state.frames.push_back(frame);
        }
        self.inner.frame_ready.notify_one();
        true
    }

    pub(crate) fn close(&self) {
        self.inner.open.store(false, Ordering::Release);
        // Pair with the receiver's mutex-protected open check so its wait cannot
        // miss this notification.
        drop(self.inner.lock_state());
        self.inner.frame_ready.notify_all();
    }

    fn is_closed(&self) -> bool {
        !self.inner.receiver_open.load(Ordering::Acquire)
    }
}

impl Drop for PcmSender {
    fn drop(&mut self) {
        self.close();
    }
}

pub(crate) struct PcmReceiver {
    inner: Arc<PcmQueueInner>,
}

impl PcmReceiver {
    pub(crate) fn blocking_recv(&self) -> Option<Vec<i16>> {
        let mut state = self.inner.lock_state();
        loop {
            if let Some(frame) = state.frames.pop_front() {
                return Some(frame);
            }
            if !self.inner.open.load(Ordering::Acquire) {
                return None;
            }
            state = self
                .inner
                .frame_ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Returns a consumed PCM frame buffer back to the channel's spare pool so
    /// capture callbacks can reuse it without reallocating.
    pub(crate) fn recycle(&self, frame: Vec<i16>) {
        self.inner.return_spare(frame);
    }
}

impl Drop for PcmReceiver {
    fn drop(&mut self) {
        self.inner.receiver_open.store(false, Ordering::Release);
    }
}

pub(crate) fn pcm_channel(capacity: usize) -> (PcmSender, PcmReceiver) {
    let capacity = capacity.max(1);
    let max_spare = capacity + 2;
    let inner = Arc::new(PcmQueueInner {
        state: Mutex::new(PcmQueueState {
            frames: VecDeque::with_capacity(capacity),
            spare: Vec::with_capacity(max_spare),
        }),
        frame_ready: Condvar::new(),
        capacity,
        max_spare,
        open: AtomicBool::new(true),
        receiver_open: AtomicBool::new(true),
    });
    (
        PcmSender {
            inner: Arc::clone(&inner),
        },
        PcmReceiver { inner },
    )
}

#[cfg(not(target_os = "windows"))]
pub fn available() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::process::{Command, Stdio};
        let probe = |program: &str, argument: &str| {
            Command::new(program)
                .arg(argument)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        };
        probe("parec", "--version") && probe("pactl", "info")
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos_audio::supported()
    }
}

#[cfg(target_os = "windows")]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioOutput {
    pub id: String,
    name: String,
    pub is_default: bool,
}

#[cfg(target_os = "windows")]
pub fn outputs() -> Vec<AudioOutput> {
    let Some(worker) = windows_worker() else {
        return Vec::new();
    };
    let (ready, result) = std::sync::mpsc::sync_channel(1);
    if worker.commands.send(WindowsCommand::Probe(ready)).is_err() {
        return Vec::new();
    }
    result.recv().unwrap_or_default()
}

#[cfg(target_os = "windows")]
fn effective_output<'a>(outputs: &'a [AudioOutput], selected: Option<&str>) -> Option<&'a str> {
    outputs
        .iter()
        .find(|output| selected.map_or(output.is_default, |id| id == output.id))
        .map(|output| output.id.as_str())
}

#[cfg(target_os = "windows")]
#[derive(Default)]
pub struct OutputSelection {
    pub outputs: Vec<AudioOutput>,
    pub selected: Option<String>,
}

#[cfg(target_os = "windows")]
impl OutputSelection {
    pub fn refresh(&mut self, outputs: Vec<AudioOutput>) {
        self.outputs = outputs;
        if self.selected.is_some() && self.effective().is_none() {
            self.selected = None;
        }
    }

    pub fn select(&mut self, requested: Option<&str>) {
        if requested.is_none() || effective_output(&self.outputs, requested).is_some() {
            self.selected = requested.map(str::to_owned);
        }
    }

    pub fn effective(&self) -> Option<String> {
        effective_output(&self.outputs, self.selected.as_deref()).map(str::to_owned)
    }
}

fn encoder() -> Result<opus::Encoder> {
    encoder_with_bitrate(MAX_AUDIO_KBPS)
}

fn encoder_with_bitrate(kbps: u32) -> Result<opus::Encoder> {
    let mut encoder =
        opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::LowDelay)?;
    encoder.set_bitrate(opus::Bitrate::Bits(kbps.saturating_mul(1_000) as i32))?;
    // Keep DTX off over direct UDP: skipping silence packets creates sequence
    // gaps that look like packet loss to low-latency receivers and trigger
    // playout stalls/resets. Without DTX, Opus compresses digital silence into
    // tiny frames.
    encoder.set_dtx(false)?;
    Ok(encoder)
}

/// Keep stereo at full quality unless video feedback shows congestion.
/// Opus can change rate in-band without resetting the decoder.
#[derive(Debug)]
struct AdaptiveAudioBitrate {
    bitrate_kbps: u32,
    raise_since: Option<Instant>,
}

impl Default for AdaptiveAudioBitrate {
    fn default() -> Self {
        Self {
            bitrate_kbps: MAX_AUDIO_KBPS,
            raise_since: None,
        }
    }
}

impl AdaptiveAudioBitrate {
    const RAISE_DELAY: Duration = Duration::from_secs(5);

    fn target(sample: crate::adaptive::VideoNetworkSample) -> u32 {
        if !sample.constrained {
            return MAX_AUDIO_KBPS;
        }
        match sample.video_kbps {
            // At 10 Mbps the full audio packet takes less than 5% of the link.
            10_000.. => MAX_AUDIO_KBPS,
            2_500.. => 128,
            1_500.. => 96,
            700.. => 64,
            _ => 48,
        }
    }

    fn observe(&mut self, sample: crate::adaptive::VideoNetworkSample) -> u32 {
        let target = Self::target(sample);
        if target < self.bitrate_kbps {
            self.bitrate_kbps = target;
            self.raise_since = None;
        } else if target > self.bitrate_kbps {
            let since = *self.raise_since.get_or_insert(sample.at);
            if sample.at.duration_since(since) >= Self::RAISE_DELAY {
                self.bitrate_kbps = target;
                self.raise_since = None;
            }
        } else {
            self.raise_since = None;
        }
        self.bitrate_kbps
    }
}

#[cfg(any(target_os = "linux", test))]
#[derive(Default)]
struct PcmFramer {
    bytes: Vec<u8>,
}

#[cfg(any(target_os = "linux", test))]
impl PcmFramer {
    fn push(&mut self, bytes: &[u8]) -> Vec<Vec<i16>> {
        self.bytes.extend_from_slice(bytes);
        let complete = self.bytes.len() / (SAMPLES * 2) * (SAMPLES * 2);
        let frames = self.bytes[..complete]
            .chunks_exact(SAMPLES * 2)
            .map(|frame| {
                frame
                    .chunks_exact(2)
                    .map(|sample| i16::from_le_bytes([sample[0], sample[1]]))
                    .collect()
            })
            .collect();
        self.bytes.drain(..complete);
        frames
    }
}

#[cfg(any(target_os = "macos", test))]
pub(crate) struct FloatPcmFramer {
    pending: Vec<i16>,
}

#[cfg(any(target_os = "macos", test))]
impl Default for FloatPcmFramer {
    fn default() -> Self {
        Self {
            pending: Vec::with_capacity(SAMPLES * 2),
        }
    }
}

#[cfg(any(target_os = "macos", test))]
impl FloatPcmFramer {
    #[inline]
    fn float_to_i16(sample: f32) -> i16 {
        if sample.is_nan() {
            return 0;
        }
        (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16
    }

    pub(crate) fn push_interleaved(&mut self, samples: &[f32], channels: usize) -> Vec<Vec<i16>> {
        if channels == 0 {
            return Vec::new();
        }
        self.pending.reserve(samples.len() / channels * 2);
        for input in samples.chunks_exact(channels) {
            let left = input[0];
            let right = if channels == 1 { left } else { input[1] };
            self.pending.push(Self::float_to_i16(left));
            self.pending.push(Self::float_to_i16(right));
        }
        self.take_frames()
    }

    pub(crate) fn push_planar(&mut self, planes: &[&[f32]]) -> Vec<Vec<i16>> {
        let Some(&left) = planes.first() else {
            return Vec::new();
        };
        let right = planes.get(1).copied().unwrap_or(left);
        let frames = left.len().min(right.len());
        self.pending.reserve(frames * 2);
        for index in 0..frames {
            self.pending.push(Self::float_to_i16(left[index]));
            self.pending.push(Self::float_to_i16(right[index]));
        }
        self.take_frames()
    }

    fn take_frames(&mut self) -> Vec<Vec<i16>> {
        let count = self.pending.len() / SAMPLES;
        let mut frames = Vec::with_capacity(count);
        for _ in 0..count {
            frames.push(self.pending.drain(..SAMPLES).collect());
        }
        frames
    }
}

#[cfg(target_os = "linux")]
fn capture_command() -> tokio::process::Command {
    let mut command = tokio::process::Command::new("parec");
    command.args([
        "--device=@DEFAULT_MONITOR@",
        "--raw",
        "--format=s16le",
        "--rate=48000",
        "--channels=2",
        "--latency-msec=10",
    ]);
    command
}

#[cfg(target_os = "linux")]
struct Capture {
    child: tokio::process::Child,
    reader: tokio::task::JoinHandle<()>,
}

#[cfg(target_os = "linux")]
impl Drop for Capture {
    fn drop(&mut self) {
        self.reader.abort();
        let _ = self.child.start_kill();
    }
}

#[cfg(target_os = "linux")]
fn capture() -> Result<(Capture, PcmReceiver)> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    let mut child = capture_command()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("starting parec")?;
    let mut stdout = child.stdout.take().context("parec stdout")?;
    let (sender, receiver) = pcm_channel(PCM_QUEUE_CAPACITY);
    let reader = tokio::spawn(async move {
        let mut bytes = [0; SAMPLES * 2];
        let mut framer = PcmFramer::default();
        while let Ok(count) = stdout.read(&mut bytes).await {
            if count == 0 {
                break;
            }
            for frame in framer.push(&bytes[..count]) {
                if sender.is_closed() {
                    return;
                }
                let _ = sender.send_drop_oldest(frame);
            }
        }
    });
    Ok((Capture { child, reader }, receiver))
}

#[cfg(target_os = "windows")]
struct Capture {
    commands: std::sync::mpsc::Sender<WindowsCommand>,
    id: u64,
    failed: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(target_os = "windows")]
impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.commands.send(WindowsCommand::Stop(self.id));
    }
}

#[cfg(target_os = "windows")]
#[derive(Debug)]
enum WindowsCommand {
    Probe(std::sync::mpsc::SyncSender<Vec<AudioOutput>>),
    Start {
        output: u64,
        pcm: PcmSender,
        failed: tokio::sync::oneshot::Sender<()>,
        ready: std::sync::mpsc::SyncSender<std::result::Result<u64, String>>,
    },
    Stop(u64),
}

#[cfg(target_os = "windows")]
struct WindowsWorker {
    commands: std::sync::mpsc::Sender<WindowsCommand>,
}

#[cfg(target_os = "windows")]
fn windows_worker() -> Option<&'static WindowsWorker> {
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

    static WORKER: std::sync::OnceLock<Option<WindowsWorker>> = std::sync::OnceLock::new();
    WORKER
        .get_or_init(|| {
            let (commands, requests) = std::sync::mpsc::channel();
            let (ready, started) = std::sync::mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name("audio-loopback".into())
                .spawn(move || {
                    // SAFETY: this thread owns its MTA and all CPAL objects created below.
                    if let Err(error) =
                        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()
                    {
                        tracing::warn!(%error, "cannot initialize Windows audio COM apartment");
                        return;
                    }
                    struct Apartment;
                    impl Drop for Apartment {
                        fn drop(&mut self) {
                            // SAFETY: paired with successful initialization on this thread.
                            unsafe { CoUninitialize() };
                        }
                    }
                    let _apartment = Apartment;
                    if ready.send(()).is_err() {
                        return;
                    }
                    let mut streams = std::collections::HashMap::new();
                    let mut next_id = 0_u64;
                    let mut endpoints = WindowsOutputs::default();
                    while let Ok(command) = requests.recv() {
                        match command {
                            WindowsCommand::Probe(ready) => {
                                let _ = ready.send(endpoints.refresh().unwrap_or_else(|error| {
                                    tracing::debug!(%error, "cannot enumerate Windows audio outputs");
                                    Vec::new()
                                }));
                            }
                            WindowsCommand::Start { output, pcm, failed, ready } => {
                                let result = endpoints
                                    .devices
                                    .iter()
                                    .find(|(id, _)| *id == output)
                                    .map(|(_, device)| device)
                                    .context("selected Windows audio output is unavailable")
                                    .and_then(|device| windows_capture(device, pcm, failed))
                                    .map(|stream| {
                                    let id = next_id;
                                    next_id += 1;
                                    streams.insert(id, stream);
                                    id
                                });
                                if let Err(error) =
                                    ready.send(result.map_err(|error| error.to_string()))
                                    && let Ok(id) = error.0
                                {
                                    streams.remove(&id);
                                }
                            }
                            WindowsCommand::Stop(id) => {
                                streams.remove(&id);
                            }
                        }
                    }
                })
                .ok()?;
            started.recv().ok()?;
            Some(WindowsWorker { commands })
        })
        .as_ref()
}

#[cfg(target_os = "windows")]
#[derive(Default)]
struct WindowsOutputs {
    devices: Vec<(u64, cpal::Device)>,
    next_id: u64,
}

#[cfg(target_os = "windows")]
impl WindowsOutputs {
    fn refresh(&mut self) -> Result<Vec<AudioOutput>> {
        use cpal::traits::{DeviceTrait, HostTrait};

        let host = cpal::host_from_id(cpal::HostId::Wasapi)?;
        let default_id = host
            .default_output_device()
            .and_then(|device| device.id().ok());
        let mut devices = Vec::new();
        for device in host.output_devices()? {
            let device_id = device.id().ok();
            let id = self
                .devices
                .iter()
                .find_map(|(id, previous)| {
                    (device_id.is_some() && previous.id().ok() == device_id).then_some(*id)
                })
                .unwrap_or_else(|| {
                    self.next_id += 1;
                    self.next_id
                });
            devices.push((id, device));
        }
        devices.sort_unstable_by_key(|(id, _)| *id);
        let outputs = devices
            .iter()
            .map(|(id, device)| AudioOutput {
                id: id.to_string(),
                name: device
                    .description()
                    .map(|desc| desc.name().to_owned())
                    .unwrap_or_else(|_| format!("Output {id}")),
                is_default: default_id.is_some() && device.id().ok() == default_id,
            })
            .collect();
        self.devices = devices;
        Ok(outputs)
    }
}

#[cfg(target_os = "windows")]
fn capture(output: &str) -> Result<(Capture, PcmReceiver)> {
    let worker = windows_worker().context("cannot initialize audio worker")?;
    let (pcm, receiver) = pcm_channel(PCM_QUEUE_CAPACITY);
    let (ready, started) = std::sync::mpsc::sync_channel(1);
    let (failed, failure) = tokio::sync::oneshot::channel();
    worker.commands.send(WindowsCommand::Start {
        output: output.parse()?,
        pcm,
        failed,
        ready,
    })?;
    let id = started.recv()?.map_err(anyhow::Error::msg)?;
    Ok((
        Capture {
            commands: worker.commands.clone(),
            id,
            failed: failure,
        },
        receiver,
    ))
}

#[cfg(target_os = "windows")]
fn windows_capture(
    device: &cpal::Device,
    sender: PcmSender,
    failed: tokio::sync::oneshot::Sender<()>,
) -> Result<cpal::Stream> {
    use cpal::traits::{DeviceTrait, StreamTrait};
    let config = device
        .default_output_config()
        .context("reading Windows output mix format")?;
    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => windows_stream::<f32>(device, config.into(), sender, failed),
        cpal::SampleFormat::I16 => windows_stream::<i16>(device, config.into(), sender, failed),
        cpal::SampleFormat::U16 => windows_stream::<u16>(device, config.into(), sender, failed),
        cpal::SampleFormat::U8 => windows_stream::<u8>(device, config.into(), sender, failed),
        cpal::SampleFormat::I32 => windows_stream::<i32>(device, config.into(), sender, failed),
        cpal::SampleFormat::I64 => windows_stream::<i64>(device, config.into(), sender, failed),
        format => anyhow::bail!("unsupported loopback format {format:?}"),
    }?;
    stream.play()?;
    Ok(stream)
}

#[cfg(any(target_os = "windows", test))]
struct StereoResampler {
    source_rate: u64,
    phase: f64,
    prev: [f32; 2],
    has_prev: bool,
}

#[cfg(any(target_os = "windows", test))]
impl StereoResampler {
    const TARGET_RATE: u64 = 48_000;

    fn new(source_rate: u64) -> Self {
        Self {
            source_rate: source_rate.max(1),
            phase: 0.0,
            prev: [0.0; 2],
            has_prev: false,
        }
    }

    #[inline]
    fn to_i16(sample: f32) -> i16 {
        (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16
    }

    /// Resamples one interleaved stereo input sample `[left, right]` into 48 kHz
    /// stereo `i16` samples appended to `out`, using linear interpolation when
    /// `source_rate != 48_000` and zero-overhead passthrough when `source_rate == 48_000`.
    #[inline]
    fn push_stereo(&mut self, curr: [f32; 2], out: &mut Vec<i16>) {
        if self.source_rate == Self::TARGET_RATE {
            out.push(Self::to_i16(curr[0]));
            out.push(Self::to_i16(curr[1]));
            return;
        }
        if !self.has_prev {
            self.prev = curr;
            self.has_prev = true;
            return;
        }
        let step = self.source_rate as f64 / Self::TARGET_RATE as f64;
        while self.phase < 1.0 {
            let t = self.phase as f32;
            let l = self.prev[0] + (curr[0] - self.prev[0]) * t;
            let r = self.prev[1] + (curr[1] - self.prev[1]) * t;
            out.push(Self::to_i16(l));
            out.push(Self::to_i16(r));
            self.phase += step;
        }
        self.phase -= 1.0;
        self.prev = curr;
    }
}

// Keep framing separate from the device callback so capacity and sample order
// can be checked without a WASAPI device.
#[cfg(test)]
fn take_pcm_frame(accumulator: &mut Vec<i16>) -> Option<Vec<i16>> {
    if accumulator.len() < SAMPLES {
        return None;
    }
    let mut frame = Vec::with_capacity(SAMPLES);
    frame.extend_from_slice(&accumulator[..SAMPLES]);
    let remaining = accumulator.len() - SAMPLES;
    accumulator.copy_within(SAMPLES.., 0);
    accumulator.truncate(remaining);
    Some(frame)
}

/// Zero-allocation frame extraction for realtime capture callbacks.
/// When `accumulator.len() == SAMPLES` (the 48 kHz passthrough fast path),
/// swaps the accumulator buffer with a recycled buffer in O(1) with zero copies.
#[cfg(any(target_os = "windows", test))]
fn take_pcm_frame_pooled(
    accumulator: &mut Vec<i16>,
    mut take_spare: impl FnMut() -> Vec<i16>,
) -> Option<Vec<i16>> {
    if accumulator.len() < SAMPLES {
        return None;
    }
    let mut spare = take_spare();
    if accumulator.len() == SAMPLES && spare.capacity() >= SAMPLES {
        spare.clear();
        std::mem::swap(accumulator, &mut spare);
        return Some(spare);
    }
    spare.clear();
    spare.extend_from_slice(&accumulator[..SAMPLES]);
    let remaining = accumulator.len() - SAMPLES;
    accumulator.copy_within(SAMPLES.., 0);
    accumulator.truncate(remaining);
    Some(spare)
}

#[cfg(target_os = "windows")]
fn windows_stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    sender: PcmSender,
    failed: tokio::sync::oneshot::Sender<()>,
) -> Result<cpal::Stream>
where
    T: cpal::SizedSample + cpal::Sample,
    f32: cpal::FromSample<T>,
{
    use cpal::traits::DeviceTrait;
    let channels = usize::from(config.channels);
    let mut resampler = StereoResampler::new(u64::from(config.sample_rate));
    let mut frame = Vec::with_capacity(SAMPLES);
    let mut failed = Some(failed);
    let mut mmcss = None;
    Ok(device.build_input_stream(
        config,
        move |data: &[T], _| {
            // WASAPI invokes this callback on its realtime capture thread. Register
            // that thread with MMCSS once rather than the control thread that built
            // the stream; the guard reverts when the stream is dropped.
            if mmcss.is_none() {
                mmcss = crate::media::register_mmcss();
            }
            for input in data.chunks_exact(channels) {
                let left: f32 = input[0].to_sample();
                let right: f32 = input[1.min(channels - 1)].to_sample();
                resampler.push_stereo([left, right], &mut frame);
                while let Some(ready) = take_pcm_frame_pooled(&mut frame, || sender.take_buffer()) {
                    let _ = sender.send_drop_oldest(ready);
                }
            }
        },
        move |error| {
            // WASAPI loopback emits Xrun (DATA_DISCONTINUITY) periodically when output
            // audio is silent or momentarily starved and continues capture; treat it as
            // transient instead of tearing down and restarting the stream every 2s.
            if error.kind() == cpal::ErrorKind::Xrun {
                tracing::debug!(%error, "loopback capture discontinuity");
                return;
            }
            tracing::warn!(%error, "loopback capture failed");
            if let Some(failed) = failed.take() {
                let _ = failed.send(());
            }
        },
        None,
    )?)
}

#[cfg(target_os = "macos")]
async fn capture() -> Result<(crate::macos_audio::AudioCapture, PcmReceiver)> {
    crate::macos_audio::capture().await
}

struct AudioClock {
    sequence: std::sync::atomic::AtomicU32,
    started: std::time::Instant,
}

impl Default for AudioClock {
    fn default() -> Self {
        Self {
            sequence: std::sync::atomic::AtomicU32::new(0),
            started: std::time::Instant::now(),
        }
    }
}

const ENCODED_POOL_CAPACITY: usize = 4;

struct EncodedAudio {
    sequence: u32,
    timestamp: u32,
    data: Vec<u8>,
    pool: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Drop for EncodedAudio {
    fn drop(&mut self) {
        if self.data.capacity() == 0 {
            return;
        }
        let mut buf = std::mem::take(&mut self.data);
        buf.clear();
        let mut pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
        if pool.len() < ENCODED_POOL_CAPACITY {
            pool.push(buf);
        }
    }
}

fn encode_audio(
    pcm: PcmReceiver,
    enabled: watch::Receiver<bool>,
    video_network: watch::Receiver<Option<crate::adaptive::VideoNetworkSample>>,
    clock: Arc<AudioClock>,
) -> Result<mpsc::Receiver<EncodedAudio>> {
    let mut encoder = encoder()?;
    let (encoded, packets) = mpsc::channel(ENCODED_QUEUE_CAPACITY);
    let encode_enabled = enabled.clone();
    let encoded_pool: Arc<Mutex<Vec<Vec<u8>>>> =
        Arc::new(Mutex::new(Vec::with_capacity(ENCODED_POOL_CAPACITY)));
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "windows")]
        let _mmcss = crate::media::register_mmcss();
        let mut output = [0; MAX_OPUS_BYTES];
        let mut adaptive = AdaptiveAudioBitrate::default();
        let mut encoder_kbps = adaptive.bitrate_kbps;
        while let Some(frame) = pcm.blocking_recv() {
            if encoded.is_closed() {
                pcm.recycle(frame);
                break;
            }
            let sequence = clock
                .sequence
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let timestamp = (clock.started.elapsed().as_micros() * 48 / 1_000) as u32;
            if frame.len() != SAMPLES {
                pcm.recycle(frame);
                continue;
            }
            if !*encode_enabled.borrow() {
                pcm.recycle(frame);
                crate::flight_recorder::record_audio_packet(
                    crate::flight_recorder::AudioPacketMeta {
                        seq: sequence,
                        timestamp,
                        encode_us: 0,
                        encoded_bytes: 0,
                        bitrate_kbps: encoder_kbps,
                        queue_depth: ENCODED_QUEUE_CAPACITY.saturating_sub(encoded.capacity())
                            as u32,
                        dropped: true,
                        drop_reason: Some("muted"),
                    },
                );
                continue;
            }
            if let Some(sample) = *video_network.borrow() {
                let target = adaptive.observe(sample);
                if target != encoder_kbps {
                    match encoder.set_bitrate(opus::Bitrate::Bits(target as i32 * 1_000)) {
                        Ok(()) => {
                            encoder_kbps = target;
                            crate::flight_recorder::record_json(
                                "audio",
                                "audio.reconfig",
                                serde_json::json!({ "bitrate_kbps": target }),
                            );
                        }
                        Err(error) => tracing::warn!(%error, target, "Opus bitrate update failed"),
                    }
                }
            }
            let encode_started = Instant::now();
            let encode_result = encoder.encode(&frame, &mut output);
            pcm.recycle(frame);
            match encode_result {
                Ok(size) => {
                    let encode_us =
                        encode_started.elapsed().as_micros().min(u32::MAX as u128) as u32;
                    let queue_depth =
                        ENCODED_QUEUE_CAPACITY.saturating_sub(encoded.capacity()) as u32;
                    let mut data = {
                        let mut pool = encoded_pool.lock().unwrap_or_else(PoisonError::into_inner);
                        pool.pop()
                            .unwrap_or_else(|| Vec::with_capacity(MAX_OPUS_BYTES))
                    };
                    data.clear();
                    data.extend_from_slice(&output[..size]);
                    let dropped = encoded
                        .try_send(EncodedAudio {
                            sequence,
                            timestamp,
                            data,
                            pool: Arc::clone(&encoded_pool),
                        })
                        .is_err();
                    crate::flight_recorder::record_audio_packet(
                        crate::flight_recorder::AudioPacketMeta {
                            seq: sequence,
                            timestamp,
                            encode_us,
                            encoded_bytes: size as u32,
                            bitrate_kbps: encoder_kbps,
                            queue_depth,
                            dropped,
                            drop_reason: dropped.then_some("queue_full"),
                        },
                    );
                }
                Err(error) => {
                    crate::flight_recorder::record_audio_packet(
                        crate::flight_recorder::AudioPacketMeta {
                            seq: sequence,
                            timestamp,
                            encode_us: encode_started.elapsed().as_micros().min(u32::MAX as u128)
                                as u32,
                            encoded_bytes: 0,
                            bitrate_kbps: encoder_kbps,
                            queue_depth: ENCODED_QUEUE_CAPACITY.saturating_sub(encoded.capacity())
                                as u32,
                            dropped: true,
                            drop_reason: Some("encode_error"),
                        },
                    );
                    tracing::warn!(%error, "Opus encode failed");
                    break;
                }
            }
        }
    });
    Ok(packets)
}

#[cfg(any(target_os = "macos", test))]
async fn wait_for_video_start(
    mut video_started: watch::Receiver<bool>,
    shutdown: &mut watch::Receiver<bool>,
    fallback: Duration,
) -> bool {
    if *shutdown.borrow() {
        return false;
    }
    let started = async {
        while !*video_started.borrow_and_update() {
            if video_started.changed().await.is_err() {
                return false;
            }
        }
        true
    };
    tokio::select! {
        biased;
        _ = shutdown.changed() => false,
        result = tokio::time::timeout(fallback, started) => result.unwrap_or(true),
    }
}

pub async fn run_udp(
    sink: Arc<crate::udp_transport::UdpVideoSink>,
    mut connection_state: watch::Receiver<crate::udp_transport::ConnectionState>,
    mut shutdown: watch::Receiver<bool>,
    output: watch::Receiver<Option<String>>,
    enabled: watch::Receiver<bool>,
    video_network: watch::Receiver<Option<crate::adaptive::VideoNetworkSample>>,
) {
    let clock = Arc::new(AudioClock::default());
    if *shutdown.borrow() {
        return;
    }
    while *connection_state.borrow() != crate::udp_transport::ConnectionState::Connected {
        tokio::select! {
            _ = shutdown.changed() => return,
            res = connection_state.changed() => if res.is_err() { return; },
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = output;
    // ScreenCaptureKit stream creation interferes with concurrent video capture
    // startup on macOS. Video is the connection-latency critical path and startup
    // audio is rarely audible content, so wait for the video pipeline to produce
    // its first frame before creating the audio capture stream. The timeout keeps
    // audio working when video encode fails entirely.
    #[cfg(target_os = "macos")]
    {
        if !wait_for_video_start(
            sink.video_started(),
            &mut shutdown,
            Duration::from_millis(2500),
        )
        .await
        {
            return;
        }
    }
    #[cfg(target_os = "macos")]
    let captured = tokio::select! {
        _ = shutdown.changed() => return,
        result = capture() => result,
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let captured = capture();
    #[cfg(not(target_os = "windows"))]
    match captured {
        Ok((_capture, pcm)) => {
            tokio::select! {
                _ = shutdown.changed() => {},
                _ = stream_udp(&sink, pcm, enabled.clone(), video_network.clone(), clock.clone()) => {},
            }
        }
        Err(error) => tracing::warn!(%error, "UDP system audio stopped"),
    }

    #[cfg(target_os = "windows")]
    let mut output = output;
    #[cfg(target_os = "windows")]
    loop {
        let selected = output.borrow_and_update().clone();
        if let Some(selected) = selected {
            match capture(&selected) {
                Ok((mut capture, pcm)) => {
                    tokio::select! {
                        _ = shutdown.changed() => return,
                        result = output.changed() => {
                            if result.is_err() { return; }
                            continue;
                        },
                        _ = stream_udp(&sink, pcm, enabled.clone(), video_network.clone(), clock.clone()) => {},
                        _ = &mut capture.failed => {},
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "cannot start Windows loopback capture for UDP")
                }
            }
            tokio::select! {
                _ = shutdown.changed() => return,
                result = output.changed() => if result.is_err() { return; },
                _ = tokio::time::sleep(Duration::from_secs(2)) => {},
            }
        } else {
            tokio::select! {
                _ = shutdown.changed() => return,
                result = output.changed() => if result.is_err() { return; },
            }
        }
    }
}

async fn stream_udp(
    sink: &crate::udp_transport::UdpVideoSink,
    pcm: PcmReceiver,
    enabled: watch::Receiver<bool>,
    video_network: watch::Receiver<Option<crate::adaptive::VideoNetworkSample>>,
    clock: Arc<AudioClock>,
) {
    let mut packets = match encode_audio(pcm, enabled.clone(), video_network, clock) {
        Ok(packets) => packets,
        Err(error) => {
            tracing::warn!(%error, "UDP Opus encoder init failed");
            return;
        }
    };
    while let Some(packet) = packets.recv().await {
        // Sequence and capture time remain monotonic across mute, dropped
        // encode work, and output-device changes within the UDP session.
        if *enabled.borrow() && !packet.data.is_empty() {
            let _ = sink
                .send_audio(packet.sequence, packet.timestamp, &packet.data)
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn video_start_gate_honors_progress_fallback_and_shutdown() {
        let (video, rx) = watch::channel(false);
        let (stop, mut shutdown) = watch::channel(false);
        let gate = wait_for_video_start(rx.clone(), &mut shutdown, Duration::from_secs(30));
        tokio::pin!(gate);
        // No real video progress, including heartbeat-only startup, keeps waiting.
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut gate)
                .await
                .is_err()
        );
        video.send_replace(true);
        assert!(gate.await);
        video.send_replace(false);
        assert!(wait_for_video_start(rx.clone(), &mut stop.subscribe(), Duration::ZERO).await);
        stop.send_replace(true);
        assert!(!wait_for_video_start(rx.clone(), &mut stop.subscribe(), Duration::ZERO).await);
        stop.send_replace(false);
        let mut shutdown = stop.subscribe();
        let gate = wait_for_video_start(rx, &mut shutdown, Duration::from_secs(30));
        tokio::pin!(gate);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut gate)
                .await
                .is_err()
        );
        stop.send_replace(true);
        assert!(!gate.await);
    }

    #[tokio::test]
    async fn udp_audio_clock_survives_capture_restart() {
        let clock = Arc::new(AudioClock::default());
        let (_, enabled) = watch::channel(true);
        let (_, network) = watch::channel(None);
        let mut previous = None;
        for _ in 0..2 {
            let (capture, pcm) = pcm_channel(2);
            let mut packets =
                encode_audio(pcm, enabled.clone(), network.clone(), clock.clone()).unwrap();
            // A real stereo PCM frame, with distinct left/right signals.
            let samples = (0..960)
                .flat_map(|i| {
                    let left = ((i as f32 * 0.0576).sin() * 8_000.0) as i16;
                    let right = ((i as f32 * 0.0864).sin() * 6_000.0) as i16;
                    [left, right]
                })
                .collect();
            assert!(capture.send_drop_oldest(samples));
            drop(capture);
            let packet = packets.recv().await.unwrap();
            assert!(packet.data.len() > 2);
            if let Some((seq, timestamp)) = previous {
                assert!(
                    packet.sequence > seq,
                    "output switches must not reset audio sequence"
                );
                assert!(packet.timestamp >= timestamp);
            }
            previous = Some((packet.sequence, packet.timestamp));
        }
    }

    #[tokio::test]
    async fn sustained_silence_encoder_output_stays_continuous_without_dtx() {
        const SILENCE_FRAMES: usize = 50;

        // Prove that this is long enough to expose the regression: libopus
        // waits through the first 200 ms (10 frames) of inactivity, then emits
        // one-byte DTX updates when DTX is enabled.
        let silence = vec![0_i16; SAMPLES];
        let mut regression_control = encoder().unwrap();
        regression_control.set_dtx(true).unwrap();
        let mut output = [0; MAX_OPUS_BYTES];
        let dtx_sizes: Vec<usize> = (0..SILENCE_FRAMES)
            .map(|_| regression_control.encode(&silence, &mut output).unwrap())
            .collect();
        assert!(
            dtx_sizes[..10].iter().all(|&size| size > 2),
            "the first 200 ms should remain before the DTX threshold; sizes: {dtx_sizes:?}"
        );
        assert!(
            dtx_sizes[10..].iter().any(|&size| size <= 2),
            "control encoder must enter DTX within {SILENCE_FRAMES} frames; sizes: {dtx_sizes:?}"
        );

        let clock = Arc::new(AudioClock::default());
        let (_, enabled) = watch::channel(true);
        let (_, network) = watch::channel(None);
        let (capture, pcm) = pcm_channel(PCM_QUEUE_CAPACITY);
        let mut packets = encode_audio(pcm, enabled, network, clock).unwrap();

        let mut sequences = Vec::new();
        for frame in 0..SILENCE_FRAMES {
            assert!(capture.send_drop_oldest(silence.clone()));
            let packet = packets.recv().await.unwrap();
            let len = packet.data.len();
            assert!(
                len > 2,
                "silence frame {frame} used DTX despite set_dtx(false): {len} bytes"
            );
            sequences.push(packet.sequence);
        }
        assert_eq!(
            sequences,
            (0..SILENCE_FRAMES)
                .map(|frame| frame as u32)
                .collect::<Vec<u32>>()
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_worker_probes_from_multiple_calling_threads() {
        let worker = windows_worker().expect("audio worker initializes COM");
        let expected = outputs();
        let probes: Vec<_> = (0..16).map(|_| std::thread::spawn(outputs)).collect();
        for probe in probes {
            assert_eq!(probe.join().unwrap(), expected);
        }
        worker
            .commands
            .send(WindowsCommand::Stop(u64::MAX))
            .unwrap();
        if expected.is_empty() {
            assert!(capture(&u64::MAX.to_string()).is_err());
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn selection_follows_default_unless_an_active_output_is_pinned() {
        let output = |id: &str, is_default| AudioOutput {
            id: id.into(),
            name: id.into(),
            is_default,
        };
        let mut selection = OutputSelection::default();
        assert_eq!(selection.effective(), None);
        selection.refresh(vec![output("speakers", false), output("headphones", false)]);
        assert_eq!(selection.effective(), None);
        selection.select(Some("headphones"));
        selection.select(Some("invalid"));
        assert_eq!(selection.effective().as_deref(), Some("headphones"));
        selection.refresh(vec![output("speakers", true), output("headphones", false)]);
        assert_eq!(selection.effective().as_deref(), Some("headphones"));
        selection.select(None);
        assert_eq!(selection.effective().as_deref(), Some("speakers"));
        selection.refresh(vec![output("speakers", false), output("headphones", true)]);
        assert_eq!(selection.effective().as_deref(), Some("headphones"));
        selection.select(Some("speakers"));
        selection.refresh(vec![output("headphones", true)]);
        assert_eq!(selection.selected, None);
        assert_eq!(selection.effective().as_deref(), Some("headphones"));
    }

    #[test]
    fn frames_arbitrary_pcm_chunks_without_losing_bytes() {
        let samples: Vec<i16> = (0..SAMPLES * 3 + 5).map(|index| index as i16).collect();
        let bytes: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let mut framer = PcmFramer::default();
        assert!(framer.push(&[]).is_empty());
        let frames: Vec<Vec<i16>> = bytes
            .chunks(137)
            .flat_map(|chunk| framer.push(chunk))
            .collect();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames.concat(), samples[..SAMPLES * 3]);
        assert_eq!(framer.bytes.len(), 10);
    }

    #[test]
    fn float_pcm_interleaved_conversion_preserves_stereo_order_across_capture_chunks() {
        let capture_chunks = [1_usize, 479, 1024, 373, 1000];
        let stereo_frames = 960 * 3 + 100;
        let mut input = Vec::with_capacity(stereo_frames * 2);
        for index in 0..stereo_frames {
            let left = ((index % 317) as f32 / 317.0) * 1.6 - 0.8;
            let right = ((index % 211) as f32 / 211.0) * -1.2 + 0.6;
            input.extend([left, right]);
        }

        let mut framer = FloatPcmFramer::default();
        let mut frames = Vec::new();
        let mut offset_frames = 0;
        for chunk_frames in capture_chunks.into_iter().cycle() {
            if offset_frames == stereo_frames {
                break;
            }
            let end_frames = (offset_frames + chunk_frames).min(stereo_frames);
            frames.extend(framer.push_interleaved(&input[offset_frames * 2..end_frames * 2], 2));
            offset_frames = end_frames;
        }

        assert_eq!(frames.len(), 3);
        assert!(frames.iter().all(|frame| frame.len() == SAMPLES));
        let expected: Vec<i16> = input[..SAMPLES * 3]
            .iter()
            .map(|sample| FloatPcmFramer::float_to_i16(*sample))
            .collect();
        assert_eq!(frames.concat(), expected);
        assert_eq!(framer.pending.len(), 200);
    }

    #[test]
    fn float_pcm_planar_conversion_interleaves_distinct_channels() {
        let left: Vec<f32> = (0..960).map(|index| index as f32 / 959.0 - 0.5).collect();
        let right: Vec<f32> = (0..960).map(|index| 0.5 - index as f32 / 959.0).collect();
        let mut framer = FloatPcmFramer::default();
        assert!(
            framer
                .push_planar(&[&left[..317], &right[..317]])
                .is_empty()
        );
        let frames = framer.push_planar(&[&left[317..], &right[317..]]);
        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        assert_eq!(frame.len(), SAMPLES);
        for index in [0, 316, 317, 959] {
            assert_eq!(frame[index * 2], FloatPcmFramer::float_to_i16(left[index]));
            assert_eq!(
                frame[index * 2 + 1],
                FloatPcmFramer::float_to_i16(right[index])
            );
        }
    }

    #[test]
    fn float_pcm_clips_and_sanitizes_non_finite_samples() {
        assert_eq!(FloatPcmFramer::float_to_i16(f32::NAN), 0);
        assert_eq!(FloatPcmFramer::float_to_i16(2.0), i16::MAX);
        assert_eq!(FloatPcmFramer::float_to_i16(-2.0), -i16::MAX);
        assert_eq!(FloatPcmFramer::float_to_i16(f32::INFINITY), i16::MAX);
        assert_eq!(FloatPcmFramer::float_to_i16(f32::NEG_INFINITY), -i16::MAX);
    }

    #[test]
    fn pcm_channel_backpressure_drops_oldest_and_closes_cleanly() {
        let (sender, receiver) = pcm_channel(2);
        assert!(sender.send_drop_oldest(vec![1]));
        assert!(sender.send_drop_oldest(vec![2]));
        assert!(sender.send_drop_oldest(vec![3]));
        assert_eq!(receiver.blocking_recv(), Some(vec![2]));
        assert_eq!(receiver.blocking_recv(), Some(vec![3]));
        sender.close();
        assert_eq!(receiver.blocking_recv(), None);
    }

    #[test]
    fn pcm_to_opus_framing_preserves_complete_frames() {
        check_pcm_to_opus_framing(|_, _, _, _| {});
    }

    /// Conversion plus framing plus real Opus encode on loud, wideband,
    /// game-like stereo noise in 10 ms capture callbacks.
    #[test]
    #[ignore = "benchmark"]
    fn benchmark_pcm_to_opus_framing_latency_and_throughput() {
        check_pcm_to_opus_framing(|planar, elapsed, opus_frames, payload_bytes| {
            let audio_duration = Duration::from_millis((opus_frames * 20) as u64);
            let per_opus_frame = elapsed / opus_frames as u32;
            let realtime = audio_duration.as_secs_f64() / elapsed.as_secs_f64();
            eprintln!(
                "[bench] {} PCM->Opus: {opus_frames} frames in {:.2?}; \
                 avg {:.2?}/20ms frame, {realtime:.1}x realtime, payload {:.1} kbps",
                if planar { "planar" } else { "interleaved" },
                elapsed,
                per_opus_frame,
                payload_bytes as f64 * 8.0 / audio_duration.as_secs_f64() / 1000.0,
            );
            assert!(
                per_opus_frame < Duration::from_millis(10),
                "PCM-to-Opus pipeline is too slow: {per_opus_frame:.2?}/frame"
            );
            assert!(
                realtime > 2.0,
                "PCM-to-Opus pipeline is only {realtime:.1}x realtime"
            );
        });
    }

    fn check_pcm_to_opus_framing(measure: impl Fn(bool, Duration, usize, usize)) {
        const CALLBACKS: usize = 500; // five seconds of audio in 10 ms callbacks
        const CALLBACK_FRAMES: usize = 480;

        // Generate the loud, wideband game-like source outside the timed region:
        // the benchmark measures capture-buffer conversion, Opus framing and encoding,
        // not synthesis of the test signal.
        let mut state = 1_u32;
        let mut interleaved_chunks = Vec::with_capacity(CALLBACKS);
        let mut planar_chunks = Vec::with_capacity(CALLBACKS);
        for callback in 0..CALLBACKS {
            let mut interleaved = Vec::with_capacity(CALLBACK_FRAMES * 2);
            let mut left = Vec::with_capacity(CALLBACK_FRAMES);
            let mut right = Vec::with_capacity(CALLBACK_FRAMES);
            for index in 0..CALLBACK_FRAMES {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = ((state >> 16) as i16) as f32 / i16::MAX as f32 * 0.35;
                let t = (callback * CALLBACK_FRAMES + index) as f32 / 48_000.0;
                let tone = (t * 220.0 * std::f32::consts::TAU).sin() * 0.35
                    + (t * 1_700.0 * std::f32::consts::TAU).sin() * 0.2;
                let l = (noise + tone).clamp(-1.0, 1.0);
                let r = (noise * 0.8 + tone * 0.9).clamp(-1.0, 1.0);
                interleaved.extend([l, r]);
                left.push(l);
                right.push(r);
            }
            interleaved_chunks.push(interleaved);
            planar_chunks.push((left, right));
        }

        for planar in [false, true] {
            let mut framer = FloatPcmFramer::default();
            let mut encoder = encoder().unwrap();
            let mut encoded = [0_u8; MAX_OPUS_BYTES];
            let mut opus_frames = 0_usize;
            let mut payload_bytes = 0_usize;
            let started = Instant::now();

            for index in 0..CALLBACKS {
                let frames = if planar {
                    let (left, right) = &planar_chunks[index];
                    framer.push_planar(&[left.as_slice(), right.as_slice()])
                } else {
                    framer.push_interleaved(&interleaved_chunks[index], 2)
                };
                for frame in frames {
                    payload_bytes += encoder.encode(&frame, &mut encoded).unwrap();
                    opus_frames += 1;
                }
            }

            assert_eq!(opus_frames, CALLBACKS / 2);
            assert!(framer.pending.is_empty());
            assert!(payload_bytes > 0);
            measure(planar, started.elapsed(), opus_frames, payload_bytes);
        }
    }

    #[test]
    fn adaptive_audio_bitrate_drops_fast_and_recovers_only_after_headroom() {
        let start = Instant::now();
        let sample = |video_kbps, seconds| crate::adaptive::VideoNetworkSample {
            video_kbps,
            constrained: true,
            at: start + Duration::from_secs(seconds),
        };
        let mut adaptive = AdaptiveAudioBitrate::default();
        assert_eq!(adaptive.observe(sample(100_000, 0)), MAX_AUDIO_KBPS);
        assert_eq!(adaptive.observe(sample(4_000, 0)), 128);
        let mut unconstrained = sample(100, 1);
        unconstrained.constrained = false;
        assert_eq!(adaptive.observe(unconstrained), 128);
        assert_eq!(adaptive.observe(sample(800, 1)), 64);
        assert_eq!(adaptive.observe(sample(4_000, 2)), 64);
        assert_eq!(adaptive.observe(sample(4_000, 6)), 64);
        assert_eq!(adaptive.observe(sample(4_000, 7)), 128);
        unconstrained.at = start + Duration::from_secs(8);
        assert_eq!(adaptive.observe(unconstrained), 128);
        unconstrained.at += AdaptiveAudioBitrate::RAISE_DELAY;
        assert_eq!(adaptive.observe(unconstrained), MAX_AUDIO_KBPS);
    }

    /// Payload and IPv6 wire rate for adaptive Opus bitrate tiers on loud,
    /// wideband game-like audio. Run with `--ignored --nocapture`.
    #[test]
    #[ignore = "benchmark"]
    fn bench_adaptive_audio_wire_bytes() {
        const OVERHEAD: usize = 40 + 8 + crate::udp_transport::UDP_HEADER_LEN + 8;
        const SECONDS: usize = 20;
        let frames = SECONDS * 50;
        // A revving engine under bursts of gunfire on alternating sides.
        // Generate the same stereo scene once for every encoder setting.
        let mut state = 1_u32;
        let mut noise = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) as i16 as f64
        };
        let scene: Vec<i16> = (0..frames * SAMPLES / 2)
            .flat_map(|i| {
                let t = i as f64 / 48_000.0;
                let rev = t % 2.0;
                let engine = 4_000.0 * (std::f64::consts::TAU * rev * (80.0 + 40.0 * rev)).sin();
                let burst = if rev < 0.6 {
                    (-35.0 * (rev % 0.1)).exp()
                } else {
                    0.0
                };
                let shot = noise() * burst * 0.7;
                let near = (engine + shot + noise() * 0.12) as i16;
                let far = (engine + shot * 0.3 + noise() * 0.12) as i16;
                if t % 4.0 < 2.0 {
                    [near, far]
                } else {
                    [far, near]
                }
            })
            .collect();
        let mut output = [0; MAX_OPUS_BYTES];
        for kbps in [MAX_AUDIO_KBPS, 128, 96, 64, 48] {
            let mut encoder = encoder_with_bitrate(kbps).unwrap();
            let mut decoder = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
            let mut decoded = [0; SAMPLES];
            let mut payload = 0;
            let mut peak = 0;
            for frame in scene.chunks_exact(SAMPLES) {
                let size = encoder.encode(frame, &mut output).unwrap();
                assert_eq!(
                    decoder
                        .decode(&output[..size], &mut decoded, false)
                        .unwrap(),
                    SAMPLES / 2
                );
                peak = peak.max(size);
                payload += size;
            }
            let wire = payload + frames * OVERHEAD;
            println!(
                "{kbps}kbps target: payload {:.1} kbps, wire {:.1} kbps, peak {} bytes",
                payload as f64 * 8.0 / SECONDS as f64 / 1000.0,
                wire as f64 * 8.0 / SECONDS as f64 / 1000.0,
                peak + OVERHEAD,
            );
        }
    }

    #[test]
    fn encodes_silence_as_opus() {
        let mut output = [0; MAX_OPUS_BYTES];
        assert!(
            encoder()
                .unwrap()
                .encode(&[0; SAMPLES], &mut output)
                .unwrap()
                > 0
        );
        assert!(encoder().unwrap().encode(&[0; 7], &mut output).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn command_captures_default_sink_not_microphone() {
        let command = capture_command();
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(command.as_std().get_program(), "parec");
        assert_eq!(
            args,
            [
                "--device=@DEFAULT_MONITOR@",
                "--raw",
                "--format=s16le",
                "--rate=48000",
                "--channels=2",
                "--latency-msec=10"
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires PulseAudio and a tone playing on the default sink"]
    async fn manual_pulse_opus() {
        assert!(available());
        let (capture, pcm) = capture().unwrap();
        let pid = capture.child.id().unwrap();
        let mut encoder = encoder().unwrap();
        let mut output = [0; MAX_OPUS_BYTES];
        let mut frames = 0;
        let mut energy = 0_u64;
        while frames < 50 {
            let frame = pcm.blocking_recv().unwrap();
            energy += frame
                .iter()
                .map(|sample| i64::from(*sample).pow(2) as u64)
                .sum::<u64>();
            assert!(encoder.encode(&frame, &mut output).unwrap() > 0);
            frames += 1;
        }
        drop(capture);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
        assert!(energy > 0, "play a tone on the default sink");
        println!(
            "PulseAudio capture: {frames} Opus frames (20ms stereo 48kHz), PCM energy={energy}; parec child stopped"
        );
    }

    #[test]
    fn pcm_accumulator_retains_capacity_and_stereo_order_across_sample_rates() {
        for source_rate in [44_100, 48_000, 96_000] {
            let mut resampler = StereoResampler::new(source_rate);
            let mut accumulator = Vec::with_capacity(SAMPLES + 4);
            let capacity = accumulator.capacity();
            let allocation = accumulator.as_ptr();
            let mut frames = 0;
            let mut sample_count = 0;
            // One second of distinct stereo channels, in 10 ms capture callbacks.
            for _ in 0..100 {
                for _ in 0..source_rate / 100 {
                    let before = accumulator.len();
                    resampler.push_stereo([0.25, -0.5], &mut accumulator);
                    sample_count += accumulator.len() - before;
                    while let Some(frame) = take_pcm_frame(&mut accumulator) {
                        assert_eq!(frame.len(), SAMPLES);
                        assert!(frame.chunks_exact(2).all(|pair| {
                            pair == [StereoResampler::to_i16(0.25), StereoResampler::to_i16(-0.5)]
                        }));
                        assert_eq!(accumulator.capacity(), capacity);
                        assert_eq!(accumulator.as_ptr(), allocation);
                        frames += 1;
                    }
                }
            }
            assert!(frames >= 49);
            assert_eq!(frames * SAMPLES + accumulator.len(), sample_count);
            assert!(accumulator.len() < SAMPLES);
        }
    }

    #[test]
    fn stereo_resampler_passthrough_at_48khz_is_bit_exact() {
        let mut resampler = StereoResampler::new(48_000);
        let mut out = Vec::new();
        for i in 0..960 {
            let l = ((i as f32) / 960.0 * 2.0 - 1.0).clamp(-1.0, 1.0);
            let r = -l;
            resampler.push_stereo([l, r], &mut out);
        }
        assert_eq!(out.len(), SAMPLES);
        assert_eq!(out[0], -i16::MAX);
        assert_eq!(out[1], i16::MAX);
    }

    #[test]
    fn benchmark_linear_resampler_snr_vs_nearest_neighbor_on_44_1khz_and_96khz() {
        // Measure SNR on a 1 kHz stereo tone resampled from 44.1 kHz -> 48 kHz
        // and 96 kHz -> 48 kHz, comparing the old sample-hold phase accumulator
        // against linear interpolation.
        fn snr_db(actual: &[i16], freq_hz: f64) -> f64 {
            let mut signal_power = 0.0_f64;
            let mut noise_power = 0.0_f64;
            // Skip first/last 16 samples for startup boundary.
            let frames = actual.len() / 2;
            for i in 16..frames.saturating_sub(16) {
                let t = i as f64 / 48_000.0;
                let expected =
                    (2.0 * std::f64::consts::PI * freq_hz * t).sin() * 0.8 * f64::from(i16::MAX);
                let got = f64::from(actual[i * 2]);
                signal_power += expected * expected;
                let err = got - expected;
                noise_power += err * err;
            }
            10.0 * (signal_power / noise_power.max(1e-12)).log10()
        }

        for &source_rate in &[44_100_u64, 96_000_u64] {
            let freq_hz = 1_000.0_f64;
            let num_in = (source_rate / 10) as usize; // 100 ms
            let mut linear = StereoResampler::new(source_rate);
            let mut linear_out = Vec::new();
            let mut nn_phase = 0_u64;
            let mut nn_out = Vec::new();

            for n in 0..num_in {
                let t = n as f64 / source_rate as f64;
                let s = ((2.0 * std::f64::consts::PI * freq_hz * t).sin() * 0.8) as f32;
                linear.push_stereo([s, s], &mut linear_out);

                nn_phase += 48_000;
                while nn_phase >= source_rate {
                    nn_phase -= source_rate;
                    let q = (s.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
                    nn_out.push(q);
                    nn_out.push(q);
                }
            }

            let linear_snr = snr_db(&linear_out, freq_hz);
            let nn_snr = snr_db(&nn_out, freq_hz);
            eprintln!(
                "[bench] WASAPI resampler {source_rate}Hz -> 48000Hz (1kHz tone): \
                 nearest-neighbor SNR={nn_snr:.1} dB vs linear SNR={linear_snr:.1} dB \
                 (gain={:+.1} dB)",
                linear_snr - nn_snr
            );
            assert!(
                linear_snr > 50.0,
                "expected linear resampler SNR > 50 dB at {source_rate}Hz, got {linear_snr:.1} dB"
            );
            assert!(
                linear_snr > nn_snr + 15.0,
                "expected linear resampler to beat nearest-neighbor by > 15 dB at {source_rate}Hz \
                 (linear={linear_snr:.1} dB, nn={nn_snr:.1} dB)"
            );
        }
    }

    #[test]
    fn pcm_channel_and_pooled_framing_reuse_buffers_without_allocating() {
        let (sender, receiver) = pcm_channel(PCM_QUEUE_CAPACITY);
        let mut accumulator = Vec::with_capacity(SAMPLES);

        // Warm up two buffers (accumulator + one in flight).
        accumulator.resize(SAMPLES, 1234);
        let first = take_pcm_frame_pooled(&mut accumulator, || sender.take_buffer()).unwrap();
        let ptr_a = first.as_ptr();
        let ptr_b = accumulator.as_ptr();
        assert!(sender.send_drop_oldest(first));
        let received = receiver.blocking_recv().unwrap();
        assert_eq!(received.as_ptr(), ptr_a);
        receiver.recycle(received);

        // Steady-state 48 kHz passthrough swaps between the exact same two heap allocations.
        for iter in 0..500 {
            accumulator.resize(SAMPLES, iter as i16);
            let ready = take_pcm_frame_pooled(&mut accumulator, || sender.take_buffer()).unwrap();
            assert!(ready.as_ptr() == ptr_a || ready.as_ptr() == ptr_b);
            assert!(sender.send_drop_oldest(ready));
            let got = receiver.blocking_recv().unwrap();
            assert_eq!(got[0], iter as i16);
            receiver.recycle(got);
        }

        // Drop-oldest overflow also recycles evicted buffers back into the spare pool.
        let mut buf1 = sender.take_buffer();
        buf1.resize(SAMPLES, 1);
        let evicted_ptr = buf1.as_ptr();
        assert!(sender.send_drop_oldest(buf1));
        let mut buf2 = sender.take_buffer();
        buf2.resize(SAMPLES, 2);
        assert!(sender.send_drop_oldest(buf2));
        let recycled = sender.take_buffer();
        assert_eq!(recycled.as_ptr(), evicted_ptr);
    }

    #[tokio::test]
    async fn encoded_audio_recycles_packet_buffers_in_steady_state() {
        let clock = Arc::new(AudioClock::default());
        let (_, enabled) = watch::channel(true);
        let (_, network) = watch::channel(None);
        let (sender, pcm) = pcm_channel(2);
        let mut packets = encode_audio(pcm, enabled, network, clock).unwrap();

        let mut seen_ptrs = std::collections::HashSet::new();
        for i in 0..20 {
            let mut frame = sender.take_buffer();
            frame.resize(SAMPLES, (i * 100) as i16);
            assert!(sender.send_drop_oldest(frame));
            let pkt = packets.recv().await.unwrap();
            seen_ptrs.insert(pkt.data.as_ptr() as usize);
            drop(pkt);
        }
        assert!(
            seen_ptrs.len() <= ENCODED_POOL_CAPACITY,
            "expected encoded packets to reuse <= {ENCODED_POOL_CAPACITY} buffers, saw {}",
            seen_ptrs.len()
        );
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media benchmark_pcm_handoff_pooling -- --ignored --nocapture --test-threads=1"]
    fn benchmark_pcm_handoff_pooling() {
        let frames = 50_000usize; // 1,000 seconds of 48 kHz 20 ms game audio
        let input = vec![1234i16; SAMPLES];

        // Baseline: allocate Vec<i16> per frame + drain
        let (tx_base, rx_base) = pcm_channel(2);
        let mut acc_base = Vec::with_capacity(SAMPLES);
        let t_base = Instant::now();
        let mut base_sum = 0i64;
        for _ in 0..frames {
            acc_base.extend_from_slice(&input);
            let frame = take_pcm_frame(&mut acc_base).unwrap();
            assert!(tx_base.send_drop_oldest(frame));
            let got = rx_base.blocking_recv().unwrap();
            base_sum += i64::from(std::hint::black_box(got[0]));
        }
        let base_ms = t_base.elapsed().as_secs_f64() * 1000.0;

        // Candidate: O(1) pooled swap + recycle
        let (tx_pool, rx_pool) = pcm_channel(2);
        let mut acc_pool = Vec::with_capacity(SAMPLES);
        let t_pool = Instant::now();
        let mut pool_sum = 0i64;
        for _ in 0..frames {
            acc_pool.extend_from_slice(&input);
            let frame = take_pcm_frame_pooled(&mut acc_pool, || tx_pool.take_buffer()).unwrap();
            assert!(tx_pool.send_drop_oldest(frame));
            let got = rx_pool.blocking_recv().unwrap();
            pool_sum += i64::from(std::hint::black_box(got[0]));
            rx_pool.recycle(got);
        }
        let pool_ms = t_pool.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(base_sum, pool_sum);

        eprintln!(
            "[audio-pool] 50k 20ms stereo PCM frames: alloc+copy={base_ms:.3}ms pooled_swap={pool_ms:.3}ms speedup={:.2}x",
            base_ms / pool_ms.max(1e-6)
        );
    }
}
