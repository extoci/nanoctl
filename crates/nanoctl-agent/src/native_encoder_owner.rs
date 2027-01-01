//! Native encoders never leave their owner thread. A deadline abandons the caller's
//! handle, not the native object. Admission stays reserved until native drop returns.

use super::{EncodedFrame, FrameEncoder, PixelFormat, RgbaFrame, SharedCpuFrame};
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

pub(super) const NATIVE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_NATIVE_WORKERS: usize = 4;

#[derive(Default)]
struct Slots {
    workers: HashMap<&'static str, Arc<Worker>>,
}

pub(super) struct Admission {
    slots: Mutex<Slots>,
    changed: Condvar,
    invalidate: Box<dyn Fn() + Send + Sync>,
}

struct Worker {
    probe: bool,
    failed: std::sync::atomic::AtomicBool,
}

#[derive(Clone)]
struct WorkerHandle {
    admission: Arc<Admission>,
    id: &'static str,
    worker: Arc<Worker>,
}

struct Reservation(WorkerHandle);

impl Admission {
    pub(super) fn new(invalidate: impl Fn() + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            slots: Mutex::new(Slots::default()),
            changed: Condvar::new(),
            invalidate: Box::new(invalidate),
        })
    }

    fn reserve(
        self: &Arc<Self>,
        id: &'static str,
        probe: bool,
        timeout: Duration,
    ) -> Result<Reservation> {
        let started = Instant::now();
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            // A timed-out worker still owns its native session. Never start another
            // worker for this backend, including a different codec or frame size.
            if let Some(worker) = slots.workers.get(id)
                && worker.failed()
            {
                bail!("native encoder {id} still has an outstanding owner");
            }
            // Serialize probes through native drop, including direct doctor calls.
            // A failed probe blocks its own backend only. Other APIs can still run.
            let probing = slots.workers.values().any(|w| w.probe && !w.failed());
            if !probing && !slots.workers.contains_key(id) {
                if slots.workers.len() >= MAX_NATIVE_WORKERS {
                    bail!("native encoder worker limit reached");
                }
                let worker = Arc::new(Worker {
                    probe,
                    failed: std::sync::atomic::AtomicBool::new(false),
                });
                slots.workers.insert(id, worker.clone());
                return Ok(Reservation(WorkerHandle {
                    admission: self.clone(),
                    id,
                    worker,
                }));
            }
            let Some(remaining) = timeout.checked_sub(started.elapsed()) else {
                bail!("native encoder admission timed out");
            };
            let (next, _) = self
                .changed
                .wait_timeout(slots, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slots = next;
        }
    }
}

impl Worker {
    fn failed(&self) -> bool {
        self.failed.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl WorkerHandle {
    fn fail(&self) {
        let slots = self
            .admission
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slots
            .workers
            .get(self.id)
            .is_some_and(|w| Arc::ptr_eq(w, &self.worker))
            && !self
                .worker
                .failed
                .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            // Keep the cache's generation check valid for both cached and in-flight
            // successes. No cache miss lock is needed by this callback.
            (self.admission.invalidate)();
            self.admission.changed.notify_all();
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let handle = &self.0;
        let mut slots = handle
            .admission
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slots.workers.remove(handle.id);
        if handle.worker.failed() {
            // Late completion restores admission. Discard cached software fallback
            // so the next request can retry this backend.
            (handle.admission.invalidate)();
        }
        handle.admission.changed.notify_all();
    }
}

fn shared_admission() -> Arc<Admission> {
    static ADMISSION: OnceLock<Arc<Admission>> = OnceLock::new();
    ADMISSION
        .get_or_init(|| Admission::new(super::invalidate_encoder_probe_cache))
        .clone()
}

/// Only Send results cross the thread boundary. The closure must construct, use,
/// and drop all native objects before returning, including any warm-up work.
pub(super) fn probe<T: Send + 'static>(
    id: &'static str,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    probe_with(shared_admission(), id, NATIVE_TIMEOUT, work)
}

pub(super) fn probe_with<T: Send + 'static>(
    admission: Arc<Admission>,
    id: &'static str,
    timeout: Duration,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let owner = admission.reserve(id, true, timeout)?;
    let reservation = owner.0.clone();
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("nanoctl-native-probe".into())
        .spawn(move || {
            let result = work();
            drop(owner);
            let _ = tx.send(result);
        })
        .context("native encoder probe thread could not start")?;
    let result = receive(&rx, timeout);
    if result.is_err() {
        reservation.fail();
    }
    result?
}

fn receive<T>(rx: &mpsc::Receiver<T>, timeout: Duration) -> Result<T> {
    match rx.recv_timeout(timeout) {
        Ok(value) => Ok(value),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            bail!("native encoder operation timed out after {timeout:?}")
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => bail!("native encoder owner exited"),
    }
}

#[derive(Default)]
struct Status {
    last_frame_is_keyframe: Option<bool>,
    color_convert_ns: u64,
    average_qp: Option<u32>,
    adapt_state: Option<(u8, u32)>,
    buffered_frames: usize,
    #[cfg(target_os = "windows")]
    supports_d3d11: bool,
}

impl Status {
    fn read(encoder: &dyn FrameEncoder) -> Self {
        Self {
            last_frame_is_keyframe: encoder.last_frame_is_keyframe(),
            color_convert_ns: encoder.color_convert_ns(),
            average_qp: encoder.average_qp(),
            adapt_state: encoder.adapt_state(),
            buffered_frames: encoder.buffered_frames(),
            #[cfg(target_os = "windows")]
            supports_d3d11: encoder.supports_d3d11(),
        }
    }
}

// Only one request can be outstanding. Keep both channel rings for the
// session and move each frame through them without allocating a closure.
enum Input {
    Shared(SharedCpuFrame, PixelFormat, bool),
    Packed(Vec<u8>, (u32, u32), PixelFormat, bool),
    #[cfg(windows)]
    Gpu(super::GpuFrameRef, u32, u32),
    #[cfg(target_os = "macos")]
    Mac(super::NativeVideoFrame),
}

struct FrameJob {
    input: Input,
    hints: Vec<u8>,
    #[cfg(any(windows, test))]
    recycled: [Option<Vec<u8>>; super::MAX_RECYCLED_ENCODED_BUFFERS],
}

struct Reply {
    result: Result<Option<EncodedFrame>>,
    status: Status,
    hints: Vec<u8>,
    pixels: Option<Vec<u8>>,
}

impl FrameJob {
    fn run(self, encoder: &mut dyn FrameEncoder) -> Reply {
        #[cfg(any(windows, test))]
        for buf in self.recycled.into_iter().flatten() {
            encoder.recycle_output_buffer(buf);
        }
        let mut pixels = None;
        // Release shared inputs before notifying the producer so capture and
        // resize pools can immediately reuse the surface or pixel allocation.
        let result = match self.input {
            Input::Shared(frame, format, has_hints) => encoder
                .encode_shared_cpu(&frame, format, has_hints.then_some(self.hints.as_slice()))
                .map(Some),
            Input::Packed(data, (width, height), format, has_hints) => {
                let result = RgbaFrame::from_raw(width, height, data.as_slice())
                    .context("invalid native encoder input")
                    .and_then(|frame| {
                        encoder.encode_format_with_constant_mb(
                            &frame,
                            format,
                            has_hints.then_some(self.hints.as_slice()),
                        )
                    });
                pixels = Some(data);
                result.map(Some)
            }
            #[cfg(windows)]
            Input::Gpu(frame, width, height) => encoder.encode_d3d11(&frame, width, height),
            #[cfg(target_os = "macos")]
            Input::Mac(frame) => encoder.encode_native_macos(&frame),
        };
        Reply {
            result,
            status: Status::read(encoder),
            hints: self.hints,
            pixels,
        }
    }
}

type Control = Box<dyn FnOnce(&mut dyn FrameEncoder) + Send>;

enum Command {
    Control(Control),
    Frame(FrameJob),
}

pub(super) struct NativeOwner {
    commands: Option<mpsc::SyncSender<Command>>,
    replies: mpsc::Receiver<Reply>,
    finished: mpsc::Receiver<()>,
    reservation: WorkerHandle,
    status: Status,
    timeout: Duration,
    pixels: Vec<u8>,
    constant_mb: Vec<u8>,
    // Only Windows backends consume recycled allocations. Piggyback them on
    // the next command so recycling doesn't add a worker round trip.
    #[cfg(any(windows, test))]
    recycled_outputs: [Option<Vec<u8>>; super::MAX_RECYCLED_ENCODED_BUFFERS],
}

impl NativeOwner {
    pub(super) fn open(
        id: &'static str,
        open: impl FnOnce() -> Result<Box<dyn FrameEncoder>> + Send + 'static,
    ) -> Result<Self> {
        Self::open_with(shared_admission(), id, NATIVE_TIMEOUT, open)
    }

    pub(super) fn open_with(
        admission: Arc<Admission>,
        id: &'static str,
        timeout: Duration,
        open: impl FnOnce() -> Result<Box<dyn FrameEncoder>> + Send + 'static,
    ) -> Result<Self> {
        let owner = admission.reserve(id, false, timeout)?;
        let reservation = owner.0.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (commands, requests) = mpsc::sync_channel::<Command>(1);
        let (reply_tx, replies) = mpsc::sync_channel(1);
        let (finished_tx, finished) = mpsc::channel();
        std::thread::Builder::new()
            .name("nanoctl-native-encoder".into())
            .spawn(move || {
                // The reservation must outlive the encoder even during unwinding.
                let reservation = owner;
                #[cfg(windows)]
                let mmcss = super::register_mmcss();
                match open() {
                    Ok(mut encoder) => {
                        if ready_tx.send(Ok(Status::read(&*encoder))).is_ok() {
                            while let Ok(command) = requests.recv() {
                                match command {
                                    Command::Control(call) => call(&mut *encoder),
                                    Command::Frame(job) => {
                                        if reply_tx.send(job.run(&mut *encoder)).is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        drop(encoder);
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                    }
                }
                #[cfg(windows)]
                drop(mmcss);
                drop(reservation);
                let _ = finished_tx.send(());
            })
            .context("native encoder owner thread could not start")?;
        let mut proxy = Self {
            commands: Some(commands),
            replies,
            finished,
            reservation,
            status: Status::default(),
            timeout,
            pixels: Vec::new(),
            constant_mb: Vec::new(),
            #[cfg(any(windows, test))]
            recycled_outputs: Default::default(),
        };
        match proxy.wait(&ready_rx) {
            Ok(status) => {
                proxy.status = status;
                Ok(proxy)
            }
            Err(error) => Err(error),
        }
    }

    #[cfg(test)]
    pub(super) fn with_test_operation_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn wait<T>(&mut self, rx: &mpsc::Receiver<Result<T>>) -> Result<T> {
        match receive(rx, self.timeout) {
            Ok(result) => result,
            Err(error) => {
                self.reservation.fail();
                self.commands.take();
                Err(error)
            }
        }
    }

    fn submit(&mut self, input: Input, hints: Option<&[u8]>) -> Result<Option<EncodedFrame>> {
        self.constant_mb.clear();
        if let Some(map) = hints {
            self.constant_mb.extend_from_slice(map);
        }
        self.commands
            .as_ref()
            .context("native encoder owner is unavailable")?
            .try_send(Command::Frame(FrameJob {
                input,
                hints: std::mem::take(&mut self.constant_mb),
                #[cfg(any(windows, test))]
                recycled: std::mem::take(&mut self.recycled_outputs),
            }))
            .map_err(|_| anyhow::anyhow!("native encoder owner cannot accept work"))?;
        let reply = receive(&self.replies, self.timeout).inspect_err(|_| {
            // A late reply can never be consumed by a later frame.
            self.reservation.fail();
            self.commands.take();
        })?;
        self.status = reply.status;
        self.constant_mb = reply.hints;
        if let Some(pixels) = reply.pixels {
            self.pixels = pixels;
        }
        reply.result
    }

    fn call<T: Send + 'static>(
        &mut self,
        call: impl FnOnce(&mut dyn FrameEncoder) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let commands = self
            .commands
            .as_ref()
            .context("native encoder owner is unavailable")?;
        let (tx, rx) = mpsc::channel();
        #[cfg(any(windows, test))]
        let recycled = std::mem::take(&mut self.recycled_outputs);
        commands
            .try_send(Command::Control(Box::new(move |encoder| {
                #[cfg(any(windows, test))]
                for buf in recycled.into_iter().flatten() {
                    encoder.recycle_output_buffer(buf);
                }
                let result = call(encoder);
                let _ = tx.send(Ok((result, Status::read(encoder))));
            })))
            .map_err(|_| anyhow::anyhow!("native encoder owner cannot accept work"))?;
        let (result, status) = self.wait(&rx)?;
        self.status = status;
        result
    }
}

impl Drop for NativeOwner {
    fn drop(&mut self) {
        self.commands.take();
        if !self.reservation.worker.failed() && receive(&self.finished, self.timeout).is_err() {
            self.reservation.fail();
        }
    }
}

impl FrameEncoder for NativeOwner {
    fn last_frame_is_keyframe(&self) -> Option<bool> {
        self.status.last_frame_is_keyframe
    }

    fn force_keyframe(&mut self) {
        let _ = self.call(|encoder| {
            encoder.force_keyframe();
            Ok(())
        });
    }

    fn set_bitrate(&mut self, target: u32) -> Result<()> {
        self.call(move |encoder| encoder.set_bitrate(target))
    }

    fn set_network_constrained(&mut self, constrained: bool) {
        let _ = self.call(move |encoder| {
            encoder.set_network_constrained(constrained);
            Ok(())
        });
    }

    fn color_convert_ns(&self) -> u64 {
        self.status.color_convert_ns
    }
    fn average_qp(&self) -> Option<u32> {
        self.status.average_qp
    }
    fn adapt_state(&self) -> Option<(u8, u32)> {
        self.status.adapt_state
    }
    fn buffered_frames(&self) -> usize {
        self.status.buffered_frames
    }

    fn finish_buffered(&mut self) -> Result<Option<EncodedFrame>> {
        if self.status.buffered_frames == 0 {
            return Ok(None);
        }
        self.call(|encoder| encoder.finish_buffered())
    }

    #[cfg(any(windows, test))]
    fn recycle_output_buffer(&mut self, mut buf: Vec<u8>) {
        if buf.capacity() == 0 || buf.capacity() > super::MAX_RECYCLED_ENCODED_CAPACITY {
            return;
        }
        buf.clear();
        if let Some(slot) = self.recycled_outputs.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(buf);
        }
    }

    fn encode(&mut self, frame: &RgbaFrame<'_>) -> Result<EncodedFrame> {
        self.encode_format_with_constant_mb(frame, PixelFormat::Rgba, None)
    }

    fn encode_format(
        &mut self,
        frame: &RgbaFrame<'_>,
        format: PixelFormat,
    ) -> Result<EncodedFrame> {
        self.encode_format_with_constant_mb(frame, format, None)
    }

    fn encode_format_with_constant_mb(
        &mut self,
        frame: &RgbaFrame<'_>,
        format: PixelFormat,
        constant_mb: Option<&[u8]>,
    ) -> Result<EncodedFrame> {
        // The owner may outlive this call after a timeout, so it must own the input.
        let mut pixels = std::mem::take(&mut self.pixels);
        pixels.clear();
        pixels.extend_from_slice(frame.as_raw());
        self.submit(
            Input::Packed(pixels, frame.dimensions(), format, constant_mb.is_some()),
            constant_mb,
        )?
        .context("native encoder returned no CPU frame")
    }

    fn encode_shared_cpu(
        &mut self,
        frame: &SharedCpuFrame,
        format: PixelFormat,
        constant_mb: Option<&[u8]>,
    ) -> Result<EncodedFrame> {
        self.submit(
            Input::Shared(frame.clone(), format, constant_mb.is_some()),
            constant_mb,
        )?
        .context("native encoder returned no CPU frame")
    }

    #[cfg(target_os = "macos")]
    fn encode_native_macos(
        &mut self,
        frame: &super::NativeVideoFrame,
    ) -> Result<Option<EncodedFrame>> {
        self.submit(Input::Mac(frame.clone()), None)
    }

    #[cfg(target_os = "windows")]
    fn supports_d3d11(&self) -> bool {
        self.status.supports_d3d11
    }

    #[cfg(target_os = "windows")]
    fn encode_shared_d3d11(
        &mut self,
        gpu: &super::GpuFrameRef,
        width: u32,
        height: u32,
    ) -> Result<Option<EncodedFrame>> {
        self.submit(Input::Gpu(gpu.clone(), width, height), None)
    }

    #[cfg(target_os = "windows")]
    fn device_lost(&mut self) {
        let _ = self.call(|encoder| {
            encoder.device_lost();
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;
    use std::thread::{self, ThreadId};

    const WAIT: Duration = Duration::from_secs(5);
    const DEADLINE: Duration = Duration::from_millis(50);

    // Rc makes the encoder !Send. Only its factory and owned input cross threads.
    struct AffineEncoder {
        classification: Option<bool>,
        owner: ThreadId,
        _local: Rc<()>,
        events: mpsc::Sender<&'static str>,
        encode_release: Option<mpsc::Receiver<()>>,
        drop_release: Option<mpsc::Receiver<()>>,
    }

    impl AffineEncoder {
        fn new(events: mpsc::Sender<&'static str>) -> Self {
            events.send("open").unwrap();
            Self {
                classification: None,
                owner: thread::current().id(),
                _local: Rc::new(()),
                events,
                encode_release: None,
                drop_release: None,
            }
        }

        fn event(&self, event: &'static str) {
            assert_eq!(self.owner, thread::current().id());
            self.events.send(event).unwrap();
        }
    }

    impl FrameEncoder for AffineEncoder {
        fn last_frame_is_keyframe(&self) -> Option<bool> {
            self.classification
        }
        fn force_keyframe(&mut self) {
            self.event("keyframe");
        }
        fn set_bitrate(&mut self, _: u32) -> Result<()> {
            self.event("bitrate");
            Ok(())
        }
        fn set_network_constrained(&mut self, _: bool) {
            self.event("network");
        }
        fn encode(&mut self, frame: &RgbaFrame<'_>) -> Result<EncodedFrame> {
            self.event("encode");
            self.classification = Some(self.classification.is_none());
            if let Some(release) = self.encode_release.take() {
                release.recv_timeout(WAIT).unwrap();
            }
            Ok(EncodedFrame {
                bytes: frame.as_raw().to_vec(),
                width: frame.width(),
                height: frame.height(),
            })
        }
    }

    impl Drop for AffineEncoder {
        fn drop(&mut self) {
            self.event("drop");
            if let Some(release) = self.drop_release.take() {
                release.recv_timeout(WAIT).unwrap();
            }
        }
    }

    fn wait_empty(admission: &Admission) {
        let slots = admission.slots.lock().unwrap();
        let (slots, timeout) = admission
            .changed
            .wait_timeout_while(slots, WAIT, |slots| !slots.workers.is_empty())
            .unwrap();
        assert!(!timeout.timed_out(), "native owner did not exit");
        assert!(slots.workers.is_empty());
    }

    #[test]
    fn native_owner_constructs_uses_and_drops_non_send_encoder_on_one_thread() {
        let admission = Admission::new(|| {});
        let (events, rx) = mpsc::channel();
        let mut owner = NativeOwner::open_with(admission.clone(), "native", WAIT, move || {
            Ok(Box::new(AffineEncoder::new(events)))
        })
        .unwrap();
        owner.force_keyframe();
        owner.set_bitrate(2_000).unwrap();
        owner.set_network_constrained(true);
        let pixels = [17; 16 * 16 * 4];
        let frame = RgbaFrame::from_raw(16, 16, pixels.as_slice()).unwrap();
        assert_eq!(owner.last_frame_is_keyframe(), None);
        assert_eq!(owner.encode(&frame).unwrap().bytes, pixels);
        assert_eq!(owner.last_frame_is_keyframe(), Some(true));
        assert_eq!(owner.encode(&frame).unwrap().bytes, pixels);
        assert_eq!(owner.last_frame_is_keyframe(), Some(false));
        drop(owner);
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [
                "open", "keyframe", "bitrate", "network", "encode", "encode", "drop"
            ]
        );
        wait_empty(&admission);
    }

    #[test]
    fn native_admission_has_a_fixed_total_worker_limit() {
        let admission = Admission::new(|| {});
        let mut reservations = Vec::new();
        for id in ["one", "two", "three", "four"] {
            reservations.push(admission.reserve(id, false, WAIT).unwrap());
        }
        assert!(admission.reserve("five", false, WAIT).is_err());
        drop(reservations.pop());
        assert!(admission.reserve("five", false, WAIT).is_ok());
        drop(reservations);
        wait_empty(&admission);
    }

    #[test]
    fn native_owner_bounds_real_size_open_and_recovers_after_late_drop() {
        let admission = Admission::new(|| {});
        let (release, stalled) = mpsc::channel();
        let (events, rx) = mpsc::channel();
        let result = NativeOwner::open_with(admission.clone(), "native", DEADLINE, move || {
            // This models a live open at the capture dimensions, after a probe
            // at a different size succeeded. No native object crosses threads.
            stalled.recv_timeout(WAIT).unwrap();
            Ok(Box::new(AffineEncoder::new(events)))
        });
        assert!(result.is_err());
        assert!(
            probe_with::<()>(admission.clone(), "native", WAIT, || panic!(
                "started a second native worker"
            ))
            .is_err()
        );
        assert_eq!(
            probe_with(admission.clone(), "other-api", WAIT, || Ok(42)).unwrap(),
            42
        );
        release.send(()).unwrap();
        wait_empty(&admission);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), ["open", "drop"]);
        assert!(probe_with(admission, "native", WAIT, || Ok(())).is_ok());
    }

    #[test]
    fn native_owner_bounds_encode_and_retains_owned_input_until_late_completion() {
        let admission = Admission::new(|| {});
        let (events, rx) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        let mut owner = NativeOwner::open_with(admission.clone(), "native", WAIT, move || {
            let mut encoder = AffineEncoder::new(events);
            encoder.encode_release = Some(stalled);
            Ok(Box::new(encoder))
        })
        .unwrap();
        owner.timeout = DEADLINE;
        let pixels = vec![19; 16 * 16 * 4];
        let frame = RgbaFrame::from_raw(16, 16, pixels.as_slice()).unwrap();
        assert!(owner.encode(&frame).is_err());
        drop(pixels);
        assert!(owner.set_bitrate(2_000).is_err());
        // Dropping the failed handle must not wait for the stuck encode.
        drop(owner);
        assert!(admission.slots.lock().unwrap().workers["native"].failed());
        release.send(()).unwrap();
        wait_empty(&admission);
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            ["open", "encode", "drop"]
        );
    }

    #[test]
    fn timed_out_owner_keeps_the_original_cpu_buffer_until_encode_finishes() {
        let admission = Admission::new(|| {});
        let (events, rx) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        let mut owner = NativeOwner::open_with(admission.clone(), "native", WAIT, move || {
            let mut encoder = AffineEncoder::new(events);
            encoder.encode_release = Some(stalled);
            Ok(Box::new(encoder))
        })
        .unwrap();
        owner.timeout = DEADLINE;
        let pixels = Arc::new(vec![19; 16 * 16 * 4]);
        let weak = Arc::downgrade(&pixels);
        let frame = SharedCpuFrame {
            pixels: super::super::CpuPixels::Buffer(pixels),
            dimensions: (16, 16),
        };
        assert!(
            owner
                .encode_shared_cpu(&frame, PixelFormat::Rgba, None)
                .is_err()
        );
        drop(frame);
        drop(owner);
        assert!(weak.upgrade().is_some());
        release.send(()).unwrap();
        wait_empty(&admission);
        assert!(weak.upgrade().is_none());
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            ["open", "encode", "drop"]
        );
    }

    #[test]
    fn native_owner_drop_timeout_keeps_admission_reserved_until_drop_returns() {
        let admission = Admission::new(|| {});
        let (events, rx) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        let mut owner = NativeOwner::open_with(admission.clone(), "native", WAIT, move || {
            let mut encoder = AffineEncoder::new(events);
            encoder.drop_release = Some(stalled);
            Ok(Box::new(encoder))
        })
        .unwrap();
        owner.timeout = DEADLINE;
        drop(owner);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), ["open", "drop"]);
        assert!(admission.slots.lock().unwrap().workers["native"].failed());
        assert!(
            NativeOwner::open_with(admission.clone(), "native", WAIT, || panic!(
                "drop still owns the session"
            ))
            .is_err()
        );
        release.send(()).unwrap();
        wait_empty(&admission);
    }

    #[test]
    fn native_probes_and_live_open_share_admission_without_spawning_waiters() {
        let admission = Admission::new(|| {});
        let (entered, entered_rx) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        let first = admission.clone();
        let probe = thread::spawn(move || {
            probe_with(first, "native", DEADLINE, move || {
                entered.send(()).unwrap();
                stalled.recv_timeout(WAIT).unwrap();
                Ok(())
            })
        });
        entered_rx.recv_timeout(WAIT).unwrap();
        let start = Arc::new(std::sync::Barrier::new(9));
        thread::scope(|scope| {
            for index in 0..8 {
                let admission = admission.clone();
                let start = start.clone();
                scope.spawn(move || {
                    start.wait();
                    if index % 2 == 0 {
                        assert!(
                            probe_with::<()>(admission, "native", WAIT, || panic!(
                                "concurrent probe entered"
                            ))
                            .is_err()
                        );
                    } else {
                        assert!(
                            NativeOwner::open_with(admission, "native", WAIT, || panic!(
                                "concurrent live open entered"
                            ))
                            .is_err()
                        );
                    }
                });
            }
            start.wait();
        });
        assert!(probe.join().unwrap().is_err());
        assert_eq!(admission.slots.lock().unwrap().workers.len(), 1);
        release.send(()).unwrap();
        wait_empty(&admission);
    }

    #[test]
    fn native_probe_timeout_invalidates_cached_and_inflight_successes_then_recovers() {
        use super::super::EncoderProbeCache;
        use crate::config::EncoderPreference;

        let cache = Arc::new(EncoderProbeCache::new());
        cache
            .probe(EncoderPreference::Auto, || Ok(("native", "native")))
            .unwrap();
        let changed_cache = cache.clone();
        let admission = Admission::new(move || changed_cache.invalidate());
        let (release, stalled) = mpsc::channel();
        let generation = cache.entries().generation;
        let failed = probe_with(admission.clone(), "native", DEADLINE, move || {
            stalled.recv_timeout(WAIT).unwrap();
            Ok(())
        });
        assert!(failed.is_err());
        assert!(cache.entries().generation > generation);
        assert!(cache.entries().probes.is_empty());

        let (entered, entered_rx) = mpsc::channel();
        let (fill, filling) = mpsc::channel();
        let inflight_cache = cache.clone();
        let inflight = thread::spawn(move || {
            inflight_cache.probe(EncoderPreference::Auto, || {
                entered.send(()).unwrap();
                filling.recv_timeout(WAIT).unwrap();
                Ok(("software-openh264", "OpenH264"))
            })
        });
        entered_rx.recv_timeout(WAIT).unwrap();
        release.send(()).unwrap();
        wait_empty(&admission);
        fill.send(()).unwrap();
        assert_eq!(inflight.join().unwrap().unwrap().0, "software-openh264");
        assert!(cache.entries().probes.is_empty());
        assert_eq!(
            cache
                .probe(EncoderPreference::Auto, || {
                    probe_with(admission, "native", WAIT, || Ok(("recovered", "native")))
                })
                .unwrap()
                .0,
            "recovered"
        );
    }

    #[test]
    fn native_probe_admission_lasts_through_affine_drop_and_releases_on_panic() {
        let admission = Admission::new(|| {});
        let (events, rx) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        assert!(
            probe_with(admission.clone(), "native", DEADLINE, move || {
                let mut encoder = AffineEncoder::new(events);
                encoder.drop_release = Some(stalled);
                drop(encoder);
                Ok(())
            })
            .is_err()
        );
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), ["open", "drop"]);
        assert!(
            probe_with::<()>(admission.clone(), "native", WAIT, || panic!(
                "drop still running"
            ))
            .is_err()
        );
        release.send(()).unwrap();
        wait_empty(&admission);
        let panic = probe_with::<()>(admission.clone(), "native", WAIT, || {
            panic!("native factory panic")
        });
        assert!(panic.is_err());
        wait_empty(&admission);
        assert!(probe_with(admission, "native", WAIT, || Ok(())).is_ok());
    }

    #[test]
    fn healthy_probes_serialize_through_native_drop_before_admitting_another_api() {
        let admission = Admission::new(|| {});
        let (events, rx) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        let probing_admission = admission.clone();
        let probe = thread::spawn(move || {
            probe_with(probing_admission, "native", WAIT, move || {
                let mut encoder = AffineEncoder::new(events);
                encoder.drop_release = Some(stalled);
                drop(encoder);
                Ok(())
            })
        });
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), "open");
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), "drop");
        assert!(!admission.slots.lock().unwrap().workers["native"].failed());
        assert!(
            admission
                .reserve("other-api", true, Duration::ZERO)
                .is_err()
        );
        assert!(
            admission
                .reserve("other-api", false, Duration::ZERO)
                .is_err()
        );
        release.send(()).unwrap();
        probe.join().unwrap().unwrap();
        assert!(probe_with(admission, "other-api", WAIT, || Ok(())).is_ok());
    }

    #[test]
    fn cached_probe_invalidation_during_native_drop_releases_admission_waiters() {
        use super::super::EncoderProbeCache;
        use crate::config::EncoderPreference;

        struct NativeSession {
            owner: ThreadId,
            cache: Arc<EncoderProbeCache>,
            dropping: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
            _local: Rc<()>,
        }
        impl Drop for NativeSession {
            fn drop(&mut self) {
                assert_eq!(self.owner, thread::current().id());
                self.cache.invalidate();
                self.dropping.send(()).unwrap();
                self.release.recv_timeout(WAIT).unwrap();
            }
        }

        let cache = Arc::new(EncoderProbeCache::new());
        let changed = cache.clone();
        let admission = Admission::new(move || changed.invalidate());
        let (dropping, dropping_rx) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        let worker_cache = cache.clone();
        let worker_admission = admission.clone();
        let worker = thread::spawn(move || {
            worker_cache.probe(EncoderPreference::Auto, || {
                let session_cache = worker_cache.clone();
                probe_with(worker_admission, "native", WAIT, move || {
                    let _session = NativeSession {
                        owner: thread::current().id(),
                        cache: session_cache,
                        dropping,
                        release: stalled,
                        _local: Rc::new(()),
                    };
                    Ok(("native", "native"))
                })
            })
        });
        dropping_rx.recv_timeout(WAIT).unwrap();
        assert!(cache.entries().probes.is_empty());
        assert_eq!(
            cache
                .probe(EncoderPreference::Software, || {
                    Ok(("software-openh264", "OpenH264"))
                })
                .unwrap()
                .0,
            "software-openh264"
        );
        assert!(
            admission
                .reserve("other-api", true, Duration::ZERO)
                .is_err()
        );
        let (waiting, waiting_rx) = mpsc::channel();
        let (acquired, acquired_rx) = mpsc::channel();
        let waiter_admission = admission.clone();
        let waiter = thread::spawn(move || {
            waiting.send(()).unwrap();
            probe_with(waiter_admission, "other-api", WAIT, move || {
                acquired.send(()).unwrap();
                Ok(())
            })
        });
        waiting_rx.recv_timeout(WAIT).unwrap();
        assert!(acquired_rx.recv_timeout(Duration::from_millis(20)).is_err());
        release.send(()).unwrap();
        worker.join().unwrap().unwrap();
        acquired_rx.recv_timeout(WAIT).unwrap();
        waiter.join().unwrap().unwrap();
        assert!(
            !cache
                .entries()
                .probes
                .contains_key(&EncoderPreference::Auto)
        );
        assert_eq!(
            cache
                .probe(EncoderPreference::Auto, || {
                    probe_with(admission.clone(), "native", WAIT, || {
                        Ok(("recovered", "native"))
                    })
                })
                .unwrap()
                .0,
            "recovered"
        );
        wait_empty(&admission);
    }

    #[test]
    fn recoverable_native_open_error_does_not_disable_future_attempts() {
        let admission = Admission::new(|| {});
        assert!(
            NativeOwner::open_with(admission.clone(), "native", WAIT, || {
                bail!("recoverable native open failure")
            })
            .is_err()
        );
        wait_empty(&admission);
        assert!(probe_with(admission, "native", WAIT, || Ok(())).is_ok());
    }

    #[derive(Clone, Copy, Debug)]
    enum GpuInput {
        Shared,
        NotShareable,
        IsolationFailed,
        CaptureAlias,
    }

    fn readback_and_capture_after_gpu_timeout(input: GpuInput) {
        use crate::windows_encode_state::isolated_gpu_device;

        // Model the D3D11 immediate-context mutexes without requiring a GPU or
        // hardware MFT. The owner uses the production device-selection policy;
        // readback and subsequent capture both need capture's original context.
        type Device = Mutex<Vec<u8>>;
        struct GpuEncoder {
            thread: ThreadId,
            _local: Rc<()>,
            capture: Arc<Device>,
            encoder: Arc<Device>,
            cpu_upload: Arc<Device>,
            input: GpuInput,
            entered: mpsc::Sender<bool>,
            release: mpsc::Receiver<()>,
        }

        impl Drop for GpuEncoder {
            fn drop(&mut self) {
                assert_eq!(self.thread, thread::current().id());
            }
        }

        impl FrameEncoder for GpuEncoder {
            fn force_keyframe(&mut self) {}
            fn set_bitrate(&mut self, _: u32) -> Result<()> {
                Ok(())
            }
            fn encode(&mut self, frame: &RgbaFrame<'_>) -> Result<EncodedFrame> {
                assert_eq!(self.thread, thread::current().id());
                let isolated = isolated_gpu_device(
                    &self.capture,
                    !matches!(self.input, GpuInput::NotShareable),
                    || match self.input {
                        GpuInput::NotShareable => panic!("non-shareable input attempted GPU setup"),
                        GpuInput::IsolationFailed => bail!("independent device creation failed"),
                        GpuInput::CaptureAlias => Ok(self.capture.clone()),
                        GpuInput::Shared => Ok(self.encoder.clone()),
                    },
                );
                let direct = isolated.is_ok();
                // This mirrors WindowsEncoder's ordinary GPU-error fallback to
                // CPU upload. A stalled CPU MFT also must not own capture's lock.
                let device = isolated.unwrap_or_else(|_| self.cpu_upload.clone());
                let _context = device.lock().unwrap();
                self.entered.send(direct).unwrap();
                self.release.recv_timeout(WAIT * 2).unwrap();
                Ok(EncodedFrame {
                    bytes: frame.as_raw().to_vec(),
                    width: frame.width(),
                    height: frame.height(),
                })
            }
        }

        let admission = Admission::new(|| {});
        let capture = Arc::new(Mutex::new(vec![37; 16 * 16 * 4]));
        let held_frame = capture.clone();
        let (entered, entered_rx) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        let mut owner = NativeOwner::open_with(admission.clone(), "native", WAIT, move || {
            Ok(Box::new(GpuEncoder {
                thread: thread::current().id(),
                _local: Rc::new(()),
                capture: held_frame,
                encoder: Arc::new(Mutex::new(Vec::new())),
                cpu_upload: Arc::new(Mutex::new(Vec::new())),
                input,
                entered,
                release: stalled,
            }))
        })
        .unwrap();
        owner.timeout = DEADLINE;
        let pixels = [0; 16 * 16 * 4];
        let frame = RgbaFrame::from_raw(16, 16, pixels.as_slice()).unwrap();
        let error = owner.encode(&frame).err().expect("owner did not time out");
        assert!(error.to_string().contains("operation timed out"));
        let direct = entered_rx.recv_timeout(WAIT).unwrap();
        assert!(admission.slots.lock().unwrap().workers["native"].failed());

        let (recovered, recovered_rx) = mpsc::channel();
        let recovery = thread::spawn(move || {
            let readback = capture.lock().unwrap().clone();
            // A later capture-copy/readback must also finish before the old
            // owner returns. Avoid testing just a single bypassed readback.
            capture.lock().unwrap().fill(53);
            let next_capture = capture.lock().unwrap().clone();
            recovered.send((readback, next_capture)).unwrap();
        });
        let result = recovered_rx.recv_timeout(WAIT);
        // Release and join even on failure, so this test leaves no blocked
        // native owner or capture worker behind.
        release.send(()).unwrap();
        recovery.join().unwrap();
        drop(owner);
        wait_empty(&admission);
        let (readback, next_capture) = result.expect("capture reused the stalled owner's context");
        assert_eq!(direct, matches!(input, GpuInput::Shared));
        assert!(readback.iter().all(|byte| *byte == 37));
        assert!(next_capture.iter().all(|byte| *byte == 53));
    }

    #[test]
    fn isolated_gpu_owner_timeout_keeps_readback_and_later_capture_running() {
        readback_and_capture_after_gpu_timeout(GpuInput::Shared);
    }

    #[test]
    fn nonshareable_gpu_input_keeps_readback_and_later_capture_running() {
        readback_and_capture_after_gpu_timeout(GpuInput::NotShareable);
    }

    #[test]
    fn gpu_device_creation_failure_keeps_readback_and_later_capture_running() {
        readback_and_capture_after_gpu_timeout(GpuInput::IsolationFailed);
    }

    #[test]
    fn capture_device_alias_keeps_readback_and_later_capture_running() {
        readback_and_capture_after_gpu_timeout(GpuInput::CaptureAlias);
    }

    #[test]
    fn a_buffered_frame_is_collected_without_new_input() {
        /// Returns each frame one submission late, like a pipelined encoder.
        #[derive(Default)]
        struct Pipelined {
            submitted: u8,
            inside: std::collections::VecDeque<u8>,
            finish_calls: Arc<std::sync::atomic::AtomicUsize>,
        }

        impl Pipelined {
            fn output(&mut self) -> EncodedFrame {
                EncodedFrame {
                    bytes: self.inside.pop_front().into_iter().collect(),
                    width: 4,
                    height: 4,
                }
            }
        }

        impl FrameEncoder for Pipelined {
            fn force_keyframe(&mut self) {}
            fn set_bitrate(&mut self, _: u32) -> Result<()> {
                Ok(())
            }
            fn encode(&mut self, _: &RgbaFrame<'_>) -> Result<EncodedFrame> {
                self.submitted += 1;
                self.inside.push_back(self.submitted);
                if self.submitted == 1 {
                    return Ok(EncodedFrame {
                        bytes: Vec::new(),
                        width: 4,
                        height: 4,
                    });
                }
                Ok(self.output())
            }
            fn buffered_frames(&self) -> usize {
                self.inside.len()
            }
            fn finish_buffered(&mut self) -> Result<Option<EncodedFrame>> {
                self.finish_calls
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(Some(self.output()))
            }
        }

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_calls = calls.clone();
        let admission = Admission::new(|| {});
        let mut owner = NativeOwner::open_with(admission.clone(), "pipelined", WAIT, move || {
            Ok(Box::new(Pipelined {
                finish_calls: worker_calls,
                ..Default::default()
            }))
        })
        .unwrap();
        let pixels = [0; 64];
        let view = RgbaFrame::from_raw(4, 4, &pixels[..]).unwrap();

        // Nothing is inside, so the worker is not asked.
        assert!(owner.finish_buffered().unwrap().is_none());
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(owner.encode(&view).unwrap().bytes.is_empty());
        assert_eq!(owner.encode(&view).unwrap().bytes, [1]);
        assert_eq!(owner.buffered_frames(), 1);
        // The newest frame comes out now, not with the next change.
        assert_eq!(owner.finish_buffered().unwrap().unwrap().bytes, [2]);
        assert_eq!(owner.buffered_frames(), 0);
        assert!(owner.finish_buffered().unwrap().is_none());
        drop(owner);
        wait_empty(&admission);
    }

    #[test]
    fn recycle_output_buffer_forwards_to_inner_encoder_on_next_encode_and_bounds_capacity() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct RecyclingEncoder {
            recycled: Vec<Vec<u8>>,
            received_formats: Arc<Mutex<Vec<PixelFormat>>>,
            reused_count: Arc<AtomicUsize>,
        }

        impl FrameEncoder for RecyclingEncoder {
            fn force_keyframe(&mut self) {}
            fn set_bitrate(&mut self, _: u32) -> Result<()> {
                Ok(())
            }
            fn recycle_output_buffer(&mut self, mut buf: Vec<u8>) {
                buf.clear();
                self.recycled.push(buf);
            }
            fn encode(&mut self, image: &RgbaFrame<'_>) -> Result<EncodedFrame> {
                self.encode_format(image, PixelFormat::Rgba)
            }
            fn encode_format(
                &mut self,
                image: &RgbaFrame<'_>,
                format: PixelFormat,
            ) -> Result<EncodedFrame> {
                self.received_formats.lock().unwrap().push(format);
                let mut bytes = if let Some(buf) = self.recycled.pop() {
                    self.reused_count.fetch_add(1, Ordering::Relaxed);
                    buf
                } else {
                    Vec::with_capacity(64 * 1024)
                };
                bytes.resize(32 * 1024, 0xAB);
                Ok(EncodedFrame {
                    bytes,
                    width: image.width(),
                    height: image.height(),
                })
            }
        }

        let admission = Admission::new(|| {});
        let formats = Arc::new(Mutex::new(Vec::new()));
        let reused_count = Arc::new(AtomicUsize::new(0));
        let formats_clone = formats.clone();
        let reused_clone = reused_count.clone();
        let mut owner =
            NativeOwner::open_with(admission.clone(), "recycle-test", WAIT, move || {
                Ok(Box::new(RecyclingEncoder {
                    recycled: Vec::new(),
                    received_formats: formats_clone,
                    reused_count: reused_clone,
                }))
            })
            .unwrap();

        let pixels = vec![0u8; 4 * 4 * 4];
        let view = RgbaFrame::from_raw(4, 4, &pixels).unwrap();

        // First encode allocates a fresh buffer; encode_format(Bgra) must not swizzle to Rgba.
        let first = owner.encode_format(&view, PixelFormat::Bgra).unwrap();
        let first_ptr = first.bytes.as_ptr() as usize;
        assert_eq!(reused_count.load(Ordering::Relaxed), 0);

        // Return the buffer, plus an oversized buffer (> 4 MiB) that must be dropped.
        owner.recycle_output_buffer(first.bytes);
        owner.recycle_output_buffer(Vec::with_capacity(
            super::super::MAX_RECYCLED_ENCODED_CAPACITY + 1,
        ));
        owner.recycle_output_buffer(Vec::new());
        assert_eq!(owner.recycled_outputs.iter().flatten().count(), 1);

        // Second encode must reuse the exact allocation from the first encode.
        let second = owner.encode_format(&view, PixelFormat::Bgra).unwrap();
        assert_eq!(reused_count.load(Ordering::Relaxed), 1);
        assert_eq!(second.bytes.as_ptr() as usize, first_ptr);
        assert_eq!(second.bytes, vec![0xAB; 32 * 1024]);
        assert!(owner.recycled_outputs.iter().all(Option::is_none));
        assert_eq!(
            *formats.lock().unwrap(),
            vec![PixelFormat::Bgra, PixelFormat::Bgra]
        );

        owner.recycle_output_buffer(second.bytes);
        owner.recycle_output_buffer(Vec::with_capacity(64 * 1024));
        owner.recycle_output_buffer(Vec::with_capacity(128 * 1024));
        owner.set_bitrate(5_000).unwrap();
        assert!(owner.recycled_outputs.iter().all(Option::is_none));
        for _ in 0..3 {
            owner.encode(&view).unwrap();
        }
        assert_eq!(reused_count.load(Ordering::Relaxed), 3);

        drop(owner);
        wait_empty(&admission);
    }

    #[test]
    #[ignore = "local benchmark measuring NativeOwner recycled vs unrecycled output buffers"]
    fn benchmark_native_owner_output_buffer_recycling() {
        struct MockHwEncoder {
            recycled: Vec<Vec<u8>>,
            payload: Vec<u8>,
        }

        impl FrameEncoder for MockHwEncoder {
            fn force_keyframe(&mut self) {}
            fn set_bitrate(&mut self, _: u32) -> Result<()> {
                Ok(())
            }
            fn recycle_output_buffer(&mut self, mut buf: Vec<u8>) {
                buf.clear();
                self.recycled.push(buf);
            }
            fn encode(&mut self, image: &RgbaFrame<'_>) -> Result<EncodedFrame> {
                let mut bytes = self.recycled.pop().unwrap_or_default();
                bytes.clear();
                bytes.extend_from_slice(&self.payload);
                Ok(EncodedFrame {
                    bytes,
                    width: image.width(),
                    height: image.height(),
                })
            }
        }

        let pixels = vec![0u8; 16 * 16 * 4];
        let view = RgbaFrame::from_raw(16, 16, &pixels).unwrap();

        for (label, frame_bytes, iters) in [
            ("1080p60 AV1/HEVC delta (64 KB)", 64 * 1024usize, 400usize),
            ("1440p60 AV1/HEVC keyframe (256 KB)", 256 * 1024, 300),
            ("4K60 AV1/HEVC keyframe (768 KB)", 768 * 1024, 200),
        ] {
            let admission = Admission::new(|| {});
            let payload = vec![0x5Au8; frame_bytes];
            let mut owner =
                NativeOwner::open_with(admission.clone(), "bench-recycle", WAIT, move || {
                    Ok(Box::new(MockHwEncoder {
                        recycled: Vec::new(),
                        payload,
                    }))
                })
                .unwrap();

            // Warmup
            for _ in 0..10 {
                let f = owner.encode(&view).unwrap();
                owner.recycle_output_buffer(f.bytes);
            }

            let mut unrecycled = Vec::with_capacity(iters);
            let mut recycled = Vec::with_capacity(iters);
            let mut warm = owner.encode(&view).unwrap().bytes;
            for i in 0..iters {
                for reuse in [i % 2 == 0, i % 2 != 0] {
                    let start = Instant::now();
                    if reuse {
                        owner.recycle_output_buffer(std::mem::take(&mut warm));
                    }
                    let bytes = owner.encode(&view).unwrap().bytes;
                    let elapsed = start.elapsed().as_secs_f64() * 1e6;
                    assert_eq!(bytes.len(), frame_bytes);
                    if reuse {
                        recycled.push(elapsed);
                        warm = bytes;
                    } else {
                        unrecycled.push(elapsed);
                    }
                }
            }
            unrecycled.sort_by(|a, b| a.total_cmp(b));
            recycled.sort_by(|a, b| a.total_cmp(b));
            let u_p50 = unrecycled[unrecycled.len() / 2];
            let u_p95 = unrecycled[(unrecycled.len() * 95) / 100];
            let r_p50 = recycled[recycled.len() / 2];
            let r_p95 = recycled[(recycled.len() * 95) / 100];
            println!(
                "NATIVE_OWNER_RECYCLE {:36} | before p50={u_p50:6.1}us p95={u_p95:6.1}us | after p50={r_p50:6.1}us p95={r_p95:6.1}us | speedup p50={:.2}x p95={:.2}x",
                label,
                u_p50 / r_p50,
                u_p95 / r_p95,
            );
            drop(owner);
            wait_empty(&admission);
        }
    }
}
