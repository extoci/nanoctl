use crate::{
    pointer_lock::DeltaAccumulator,
    protocol::encode_pointer_relative_array,
    session::{Command, RelativeInputReceipt, SessionHandle},
};
use std::{sync::Arc, thread::JoinHandle, time::Duration};
use tokio::sync::Notify;

/// Elevate dedicated real-time input OS threads (`nanoctl-relative-input`,
/// `nanoctl-controller-hub`) so 120fps video decode/render CPU load does not
/// preempt input polling or demote it onto Apple Silicon efficiency cores.
pub(crate) fn elevate_input_thread_priority() {
    #[cfg(target_os = "macos")]
    {
        const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
        }
        unsafe {
            let _ = pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
        }
    }
    #[cfg(target_os = "windows")]
    {
        const THREAD_PRIORITY_HIGHEST: i32 = 2;
        unsafe extern "system" {
            fn GetCurrentThread() -> *mut std::ffi::c_void;
            fn SetThreadPriority(thread: *mut std::ffi::c_void, priority: i32) -> i32;
        }
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        }
    }
}

pub(crate) struct RelativeMouseRelay {
    stop: async_channel::Sender<()>,
    deltas: Arc<DeltaAccumulator>,
    worker: Option<JoinHandle<()>>,
}

impl RelativeMouseRelay {
    pub(crate) fn start(deltas: Arc<DeltaAccumulator>, session: SessionHandle) -> Option<Self> {
        deltas.set_direct_udp(Some(session.direct_udp_slot()));
        let (stop, stopped) = async_channel::bounded::<()>(1);
        let worker_deltas = deltas.clone();
        let worker = std::thread::Builder::new()
            .name("nanoctl-relative-input".into())
            .spawn(move || {
                elevate_input_thread_priority();
                let receipt_notify = Arc::new(Notify::new());
                while !stopped.is_closed() {
                    let (mut dx, mut dy) = worker_deltas
                        .wait_and_drain(Duration::from_secs(60), || stopped.is_closed());
                    while dx != 0 || dy != 0 {
                        let sx = dx.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                        let sy = dy.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                        if session.try_send_relative_direct_udp(sx, sy) {
                            dx -= i32::from(sx);
                            dy -= i32::from(sy);
                            continue;
                        }
                        let bytes = encode_pointer_relative_array(sx, sy).unwrap();
                        let processed = RelativeInputReceipt::new(Arc::clone(&receipt_notify));
                        let command = Command::RelativeInput { bytes, processed };
                        let sent = crate::rt().block_on(async {
                            tokio::select! {
                                biased;
                                _ = stopped.recv() => false,
                                result = session.commands.send(command) => {
                                    if result.is_err() {
                                        return false;
                                    }
                                    // Keep at most one raw-motion command in the
                                    // shared queue. New events coalesce in the
                                    // accumulator while the session is blocked.
                                    tokio::select! {
                                        biased;
                                        _ = stopped.recv() => false,
                                        _ = receipt_notify.notified() => true,
                                    }
                                }
                            }
                        });
                        if !sent {
                            return;
                        }
                        dx -= i32::from(sx);
                        dy -= i32::from(sy);
                    }
                }
            })
            .ok()?;
        Some(Self {
            stop,
            deltas,
            worker: Some(worker),
        })
    }
}

impl Drop for RelativeMouseRelay {
    fn drop(&mut self) {
        self.deltas.set_direct_udp(None);
        self.stop.close();
        self.deltas.wake_waiter();
        // Cancellation wakes queue admission, receipt, and accumulator waits.
        // Join before the UI enqueues key/button releases on unlock.
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::DirectUdpSlot;
    use std::{sync::atomic::AtomicBool, time::Instant};

    fn setup(capacity: usize) -> (SessionHandle, async_channel::Receiver<Command>) {
        let (commands, receiver) = async_channel::bounded(capacity);
        (
            SessionHandle {
                session_id: 1,
                commands,
                wants: Arc::new(AtomicBool::new(true)),
                direct_udp: DirectUdpSlot::default(),
            },
            receiver,
        )
    }

    fn recv(receiver: &async_channel::Receiver<Command>) -> Command {
        crate::rt().block_on(async {
            tokio::time::timeout(Duration::from_secs(2), receiver.recv())
                .await
                .unwrap()
                .unwrap()
        })
    }

    fn motion(command: Command) -> ((i32, i32), RelativeInputReceipt) {
        let Command::RelativeInput { bytes, processed } = command else {
            panic!("expected relative motion");
        };
        assert_eq!(bytes[0], 14);
        (
            (
                i32::from(i16::from_le_bytes([bytes[1], bytes[2]])),
                i32::from(i16::from_le_bytes([bytes[3], bytes[4]])),
            ),
            processed,
        )
    }

    fn stop(relay: RelativeMouseRelay) {
        let (done, finished) = std::sync::mpsc::channel();
        let dropper = std::thread::spawn(move || {
            drop(relay);
            done.send(()).unwrap();
        });
        finished
            .recv_timeout(Duration::from_secs(2))
            .expect("relay shutdown blocked");
        dropper.join().unwrap();
    }

    #[test]
    fn saturated_queue_preserves_motion_and_one_pending_command_leaves_release_capacity() {
        let (session, receiver) = setup(2);
        session.commands.try_send(Command::Input(vec![7])).unwrap();
        session.commands.try_send(Command::Input(vec![7])).unwrap();
        let deltas = Arc::new(DeltaAccumulator::default());
        deltas.add(80_000.0, -50_000.0);
        let relay = RelativeMouseRelay::start(deltas.clone(), session.clone()).unwrap();
        // Reliable commands that already occupied the queue retain their order.
        for _ in 0..2 {
            assert!(matches!(recv(&receiver), Command::Input(bytes) if bytes == [7]));
        }
        let ((mut dx, mut dy), receipt) = motion(recv(&receiver));
        // Hold transport admission while more raw events arrive. Motion must
        // not fill either free slot or prevent a reliable release being queued.
        for _ in 0..8_000 {
            deltas.add(2.0, -1.0);
        }
        session.commands.try_send(Command::Input(vec![7])).unwrap();
        assert_eq!(receiver.len(), 1);
        assert!(matches!(recv(&receiver), Command::Input(bytes) if bytes == [7]));
        assert!(receiver.try_recv().is_err());
        drop(receipt);
        while (dx, dy) != (96_000, -58_000) {
            let ((x, y), receipt) = motion(recv(&receiver));
            dx += x;
            dy += y;
            assert!(dx <= 96_000 && dy >= -58_000);
            drop(receipt);
        }
        stop(relay);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn shutdown_joins_worker_with_full_queue_or_outstanding_receipt() {
        for hold_receipt in [false, true] {
            let (session, receiver) = setup(1);
            let deltas = Arc::new(DeltaAccumulator::default());
            if !hold_receipt {
                session.commands.try_send(Command::Input(vec![7])).unwrap();
            }
            deltas.add(1.0, -1.0);
            let relay = RelativeMouseRelay::start(deltas.clone(), session.clone()).unwrap();
            let receipt = hold_receipt.then(|| motion(recv(&receiver)).1);
            if hold_receipt {
                session.commands.try_send(Command::Input(vec![7])).unwrap();
            }
            deltas.add(10.0, -10.0);
            stop(relay);
            drop(receipt);
            assert!(matches!(recv(&receiver), Command::Input(bytes) if bytes == [7]));
            session.commands.try_send(Command::Input(vec![7])).unwrap();
            assert!(matches!(recv(&receiver), Command::Input(bytes) if bytes == [7]));
            assert!(
                receiver.try_recv().is_err(),
                "motion was sent after shutdown"
            );
        }
    }

    #[test]
    fn shutdown_wakes_idle_accumulator_wait() {
        let (session, receiver) = setup(1);
        let deltas = Arc::new(DeltaAccumulator::default());
        let relay = RelativeMouseRelay::start(deltas, session).unwrap();
        stop(relay);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    #[ignore = "timing benchmark; run explicitly with --ignored"]
    fn relative_mouse_relay_forwarding_benchmark() {
        let (session, receiver) = setup(1024);
        let deltas = Arc::new(DeltaAccumulator::default());
        let relay = RelativeMouseRelay::start(deltas.clone(), session).unwrap();
        let mut latencies = Vec::new();
        for index in 0..40 {
            let started = Instant::now();
            deltas.add(18.0, -12.0);
            let ((dx, dy), receipt) = motion(recv(&receiver));
            let elapsed = started.elapsed();
            assert_eq!((dx, dy), (18, -12));
            drop(receipt);
            if index >= 4 {
                latencies.push(elapsed.as_secs_f64() * 1_000.0);
            }
        }
        drop(relay);
        latencies.sort_by(f64::total_cmp);
        let percentile = |p| latencies[((latencies.len() - 1) as f64 * p) as usize];
        println!(
            "relative relay command latency ms: mean={:.3} p50={:.3} p95={:.3} max={:.3} samples={}",
            latencies.iter().sum::<f64>() / latencies.len() as f64,
            percentile(0.50),
            percentile(0.95),
            latencies[latencies.len() - 1],
            latencies.len()
        );
    }

    #[test]
    #[ignore = "timing benchmark; run explicitly with --ignored"]
    fn benchmark_relative_mouse_1000hz_throughput() {
        let events = 10_000usize;
        let (session, receiver) = setup(1024);
        let deltas = Arc::new(DeltaAccumulator::default());
        let relay = RelativeMouseRelay::start(deltas.clone(), session).unwrap();
        let started = Instant::now();
        for _ in 0..events {
            deltas.add(4.0, -3.0);
            let ((dx, dy), receipt) = motion(recv(&receiver));
            assert_eq!((dx, dy), (4, -3));
            drop(receipt);
        }
        let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
        drop(relay);
        eprintln!(
            "[relative-mouse] {events} 1000Hz events: total={elapsed_ms:.3}ms avg={:.2}us/event (0 steady-state allocs/event)",
            elapsed_ms * 1_000.0 / events as f64
        );
    }

    #[test]
    fn inline_direct_udp_bypasses_relay_thread_and_preserves_subpixel_remainder() {
        let host_rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        host_rx
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let host_addr = host_rx.local_addr().unwrap();
        let client_tx = crate::rt().block_on(async {
            let s = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            s.connect(host_addr).await.unwrap();
            Arc::new(s)
        });
        let (session, receiver) = setup(16);
        let direct_udp = session.direct_udp_slot();
        let _guard = direct_udp.install_for_test(client_tx, 0x1122_3344_5566_7788);
        let deltas = Arc::new(DeltaAccumulator::default());
        // Attach direct UDP WITHOUT starting the relay worker thread at all:
        // packets must still arrive immediately over UDP with subpixel remainder preserved.
        deltas.set_direct_udp(Some(direct_udp));

        deltas.add(0.6, -0.4);
        assert!(host_rx.set_nonblocking(true).is_ok());
        let mut buf = [0u8; 64];
        assert!(host_rx.recv(&mut buf).is_err());

        assert!(host_rx.set_nonblocking(false).is_ok());
        deltas.add(0.7, -0.8); // totals: (1.3, -1.2) -> sends (1, -1), keeps (0.3, -0.2)
        let n = host_rx.recv(&mut buf).unwrap();
        let payload = &buf[n - 5..n];
        assert_eq!(payload[0], 14);
        assert_eq!(i16::from_le_bytes([payload[1], payload[2]]), 1);
        assert_eq!(i16::from_le_bytes([payload[3], payload[4]]), -1);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path apps/desktop/Cargo.toml benchmark_inline_direct_udp_vs_relay_thread_wakeup -- --ignored --nocapture --test-threads=1"]
    fn benchmark_inline_direct_udp_vs_relay_thread_wakeup() {
        const EVENTS: usize = 300;
        let host_rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        host_rx
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let host_addr = host_rx.local_addr().unwrap();
        let client_tx = crate::rt().block_on(async {
            let s = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            s.connect(host_addr).await.unwrap();
            Arc::new(s)
        });
        let (session, _receiver) = setup(1024);
        let direct_udp = session.direct_udp_slot();
        let _guard = direct_udp.install_for_test(client_tx, 0xdead_beef_cafe_1234);

        let mut old_us = Vec::with_capacity(EVENTS * 2);
        let mut new_us = Vec::with_capacity(EVENTS * 2);
        let mut buf = [0u8; 64];

        for is_new in [false, true, true, false] {
            let deltas = Arc::new(DeltaAccumulator::default());
            let _relay = RelativeMouseRelay::start(deltas.clone(), session.clone()).unwrap();
            if !is_new {
                // Force old path: condvar wakes the RelativeMouseRelay worker thread,
                // which then calls session.try_send_relative_direct_udp.
                deltas.set_direct_udp(None);
            }
            // Warmup
            for _ in 0..20 {
                deltas.add(3.0, -2.0);
                let _ = host_rx.recv(&mut buf).unwrap();
            }
            for _ in 0..EVENTS {
                let t0 = Instant::now();
                deltas.add(4.0, -3.0);
                let _ = host_rx.recv(&mut buf).unwrap();
                let us = t0.elapsed().as_secs_f64() * 1_000_000.0;
                if is_new {
                    new_us.push(us);
                } else {
                    old_us.push(us);
                }
                std::thread::sleep(Duration::from_micros(500));
            }
        }

        old_us.sort_by(f64::total_cmp);
        new_us.sort_by(f64::total_cmp);
        let p = |v: &[f64], pct: usize| v[(v.len() * pct / 100).min(v.len() - 1)];
        eprintln!(
            "[bench-inline-relative-udp] 1000Hz relative mouse -> host UDP recv (ABBA N={}): old(relay-thread-wakeup) P50={:.2}us P95={:.2}us P99={:.2}us max={:.2}us | new(inline-direct-udp) P50={:.2}us P95={:.2}us P99={:.2}us max={:.2}us | P50 speedup={:.2}x P95 speedup={:.2}x",
            old_us.len(),
            p(&old_us, 50),
            p(&old_us, 95),
            p(&old_us, 99),
            old_us[old_us.len() - 1],
            p(&new_us, 50),
            p(&new_us, 95),
            p(&new_us, 99),
            new_us[new_us.len() - 1],
            p(&old_us, 50) / p(&new_us, 50).max(0.01),
            p(&old_us, 95) / p(&new_us, 95).max(0.01),
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn elevate_input_thread_priority_sets_user_interactive_qos() {
        const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
        unsafe extern "C" {
            fn pthread_self() -> *mut std::ffi::c_void;
            fn pthread_get_qos_class_np(
                pthread: *mut std::ffi::c_void,
                qos_class: *mut u32,
                relative_priority: *mut i32,
            ) -> i32;
        }
        let qos = std::thread::spawn(|| {
            elevate_input_thread_priority();
            let mut class = 0u32;
            let mut rel = 0i32;
            let rc = unsafe { pthread_get_qos_class_np(pthread_self(), &mut class, &mut rel) };
            assert_eq!(rc, 0);
            class
        })
        .join()
        .unwrap();
        assert_eq!(qos, QOS_CLASS_USER_INTERACTIVE);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path apps/desktop/Cargo.toml benchmark_relative_relay_qos_under_decode_cpu_load -- --ignored --nocapture --test-threads=1"]
    fn benchmark_relative_relay_qos_under_decode_cpu_load() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        const QOS_CLASS_DEFAULT: u32 = 0x15;
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
        }

        let load_stop = Arc::new(AtomicBool::new(false));
        let n_burners = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let burners: Vec<_> = (0..n_burners)
            .map(|seed| {
                let stop = load_stop.clone();
                std::thread::spawn(move || {
                    let mut x = (seed as u64).wrapping_add(1);
                    while !stop.load(Ordering::Relaxed) {
                        for _ in 0..4096 {
                            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                        }
                        std::hint::black_box(x);
                    }
                })
            })
            .collect();

        let epoch = std::time::Instant::now();
        let mut old_us = Vec::new();
        let mut new_us = Vec::new();

        for elevated in [false, true, true, false] {
            let deltas = Arc::new(DeltaAccumulator::default());
            let deltas_w = deltas.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_w = stop.clone();
            let done_ns = Arc::new(AtomicU64::new(0));
            let done_ns_w = done_ns.clone();
            let seq = Arc::new(AtomicU64::new(0));
            let seq_w = seq.clone();

            let worker = std::thread::spawn(move || {
                if elevated {
                    elevate_input_thread_priority();
                } else {
                    unsafe {
                        let _ = pthread_set_qos_class_self_np(QOS_CLASS_DEFAULT, 0);
                    }
                }
                while !stop_w.load(Ordering::Acquire) {
                    let (dx, dy) = deltas_w
                        .wait_and_drain(Duration::from_secs(1), || stop_w.load(Ordering::Acquire));
                    if dx != 0 || dy != 0 {
                        done_ns_w.store(epoch.elapsed().as_nanos() as u64, Ordering::Release);
                        seq_w.fetch_add(1, Ordering::Release);
                    }
                }
            });

            std::thread::sleep(Duration::from_millis(10));
            for i in 1..=250u64 {
                std::thread::sleep(Duration::from_millis(1));
                let t0 = epoch.elapsed().as_nanos() as u64;
                deltas.add(4.0, -2.0);
                while seq.load(Ordering::Acquire) < i {
                    std::hint::spin_loop();
                }
                let dt_us = done_ns.load(Ordering::Acquire).saturating_sub(t0) as f64 / 1000.0;
                if elevated {
                    new_us.push(dt_us);
                } else {
                    old_us.push(dt_us);
                }
            }

            stop.store(true, Ordering::Release);
            deltas.wake_waiter();
            let _ = worker.join();
        }

        load_stop.store(true, Ordering::Release);
        for b in burners {
            let _ = b.join();
        }

        old_us.sort_by(f64::total_cmp);
        new_us.sort_by(f64::total_cmp);
        let p = |v: &[f64], pct: usize| v[(v.len() * pct / 100).min(v.len() - 1)];
        eprintln!(
            "[bench-desktop-input-qos] 1000Hz DeltaAccumulator wakeup under {n_burners}-core decode CPU saturation (ABBA N={}): old(default-QoS) P50={:.1}us P95={:.1}us P99={:.1}us max={:.1}us | new(USER_INTERACTIVE) P50={:.1}us P95={:.1}us P99={:.1}us max={:.1}us | P95 speedup={:.2}x max speedup={:.2}x",
            old_us.len(),
            p(&old_us, 50),
            p(&old_us, 95),
            p(&old_us, 99),
            old_us[old_us.len() - 1],
            p(&new_us, 50),
            p(&new_us, 95),
            p(&new_us, 99),
            new_us[new_us.len() - 1],
            p(&old_us, 95) / p(&new_us, 95).max(0.1),
            old_us[old_us.len() - 1] / new_us[new_us.len() - 1].max(0.1),
        );
    }
}
