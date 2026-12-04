//! Windows loopback input-latency benchmark using realistic gaming-shaped input
//! and video traffic. This is intentionally an ignored test: it moves the real
//! cursor and injects real keys/buttons on the host running it.
//!
//! Run with:
//! `cargo test --release --features media input_benchmark -- --ignored --nocapture --test-threads=1`

use serde::Serialize;
use std::time::Duration;

#[derive(Clone, Debug, Serialize)]
struct Summary {
    attempted: usize,
    succeeded: usize,
    timed_out: usize,
    mean_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
}

#[derive(Default)]
struct Measurements {
    attempted: usize,
    samples: Vec<Duration>,
}

impl Measurements {
    fn record(&mut self, latency: Option<Duration>) {
        self.attempted += 1;
        if let Some(latency) = latency {
            self.samples.push(latency);
        }
    }

    fn summary(&self) -> anyhow::Result<Summary> {
        // Missing more than 10% of probes makes latency percentiles misleading.
        anyhow::ensure!(!self.samples.is_empty(), "input probe produced no samples");
        anyhow::ensure!(
            self.samples.len() >= self.attempted - self.attempted / 10,
            "insufficient input probe coverage: {}/{} succeeded",
            self.samples.len(),
            self.attempted
        );
        let mut samples_ms: Vec<f64> = self
            .samples
            .iter()
            .map(|sample| sample.as_secs_f64() * 1_000.0)
            .collect();
        samples_ms.sort_by(f64::total_cmp);
        let pick = |p: f64| samples_ms[((samples_ms.len() - 1) as f64 * p).ceil() as usize];
        Ok(Summary {
            attempted: self.attempted,
            succeeded: samples_ms.len(),
            timed_out: self.attempted - samples_ms.len(),
            mean_ms: samples_ms.iter().sum::<f64>() / samples_ms.len() as f64,
            p50_ms: pick(0.50),
            p95_ms: pick(0.95),
            p99_ms: pick(0.99),
            max_ms: samples_ms[samples_ms.len() - 1],
        })
    }
}

#[cfg(all(target_os = "windows", feature = "media"))]
mod windows {
    use super::super::*;
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    const VK_LBUTTON: i32 = 0x01;
    const VK_W: i32 = 0x57;
    const VK_A: i32 = 0x41;
    const VK_S: i32 = 0x53;
    const VK_D: i32 = 0x44;
    const SM_CXSCREEN: i32 = 0;
    const SM_CYSCREEN: i32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetCursorPos(point: *mut Point) -> i32;
        fn SetCursorPos(x: i32, y: i32) -> i32;
        fn GetAsyncKeyState(key: i32) -> i16;
        fn GetSystemMetrics(index: i32) -> i32;
    }

    #[derive(Serialize)]
    struct ScenarioReport {
        pointer_udp_ms: Vec<f64>,
        key_down_host_queue_ms: Vec<f64>,
        key_up_host_queue_ms: Vec<f64>,
        mouse_down_host_queue_ms: Vec<f64>,
        mouse_up_host_queue_ms: Vec<f64>,
    }

    #[derive(Serialize)]
    struct BenchmarkReport {
        schema_version: u32,
        workload: &'static str,
        video: &'static str,
        summaries: std::collections::BTreeMap<String, Summary>,
        scenarios: std::collections::BTreeMap<String, ScenarioReport>,
    }

    fn encode_absolute_move(x: f64, y: f64) -> Vec<u8> {
        let x = (x.clamp(0.0, 1.0) * 65535.0).round() as u16;
        let y = (y.clamp(0.0, 1.0) * 65535.0).round() as u16;
        vec![1, x as u8, (x >> 8) as u8, y as u8, (y >> 8) as u8]
    }

    fn encode_relative_move(dx: i16, dy: i16) -> Vec<u8> {
        let x = dx.to_le_bytes();
        let y = dy.to_le_bytes();
        vec![14, x[0], x[1], y[0], y[1]]
    }

    fn encode_key_ex(code: &str, key: &str, down: bool) -> Vec<u8> {
        let code = code.as_bytes();
        let key = key.as_bytes();
        assert!(code.len() <= 255 && key.len() <= 255);
        let mut out = vec![13, u8::from(!down), code.len() as u8, key.len() as u8];
        out.extend_from_slice(code);
        out.extend_from_slice(key);
        out
    }

    fn encode_mouse_button(down: bool, x: f64, y: f64, at_current: bool) -> Vec<u8> {
        let xu = (x.clamp(0.0, 1.0) * 65535.0).round() as u16;
        let yu = (y.clamp(0.0, 1.0) * 65535.0).round() as u16;
        vec![
            3,
            if down { 0 } else { 0x80 } | (u8::from(at_current) * 0x40),
            xu as u8,
            (xu >> 8) as u8,
            yu as u8,
            (yu >> 8) as u8,
        ]
    }

    fn cursor_pos() -> Point {
        let mut point = Point::default();
        unsafe { GetCursorPos(&mut point) };
        point
    }

    /// Revocation takes the input-controller lock, so no in-flight or queued
    /// injection can move the pointer after the original position is restored.
    struct ScenarioGuard {
        cursor: Point,
        session: Option<UdpHostSession>,
        tasks: Vec<tokio::task::JoinHandle<()>>,
    }

    impl ScenarioGuard {
        fn new() -> anyhow::Result<Self> {
            let mut cursor = Point::default();
            anyhow::ensure!(
                unsafe { GetCursorPos(&mut cursor) } != 0,
                "cannot save cursor position"
            );
            Ok(Self {
                cursor,
                session: None,
                tasks: Vec::new(),
            })
        }

        async fn stop(&mut self) {
            for task in self.tasks.drain(..) {
                task.abort();
                let _ = task.await;
            }
            if let Some(session) = self.session.take() {
                session.close().await;
            }
        }
    }

    impl Drop for ScenarioGuard {
        fn drop(&mut self) {
            for task in &self.tasks {
                task.abort();
            }
            // UdpHostSession::drop revokes input and aborts its workers.
            drop(self.session.take());
            if unsafe { SetCursorPos(self.cursor.x, self.cursor.y) } == 0 {
                eprintln!("cannot restore cursor position");
            }
        }
    }

    fn key_down(vk: i32) -> bool {
        (unsafe { GetAsyncKeyState(vk) } & -32768) != 0
    }

    fn primary_size() -> (i32, i32) {
        unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
    }

    fn expected_pointer(x: f64, y: f64) -> Point {
        let (width, height) = primary_size();
        Point {
            x: (x * f64::from(width - 1)).round() as i32,
            y: (y * f64::from(height - 1)).round() as i32,
        }
    }

    #[derive(Clone, Copy)]
    enum Probe {
        Cursor(Point),
        Key { vk: i32, down: bool },
    }

    impl Probe {
        fn ready(self) -> bool {
            match self {
                Self::Cursor(target) => {
                    let point = cursor_pos();
                    (point.x - target.x).abs() <= 2 && (point.y - target.y).abs() <= 2
                }
                Self::Key { vk, down } => key_down(vk) == down,
            }
        }
    }

    /// OS-state observer isolated from the Tokio runtime being measured. Without
    /// this thread the benchmark would mostly measure observer-task scheduling
    /// whenever synthetic video traffic keeps runtime workers busy.
    struct InputObserver {
        probes: std::sync::mpsc::Sender<(
            Probe,
            Instant,
            Duration,
            tokio::sync::oneshot::Sender<Option<Duration>>,
        )>,
    }

    impl InputObserver {
        fn start() -> Self {
            let (probes, receiver) = std::sync::mpsc::channel::<(
                Probe,
                Instant,
                Duration,
                tokio::sync::oneshot::Sender<Option<Duration>>,
            )>();
            std::thread::Builder::new()
                .name("nanoctl-input-bench-observer".into())
                .spawn(move || {
                    loop {
                        let next = receiver.try_recv();
                        let Ok((probe, started, timeout, response)) = next else {
                            if matches!(next, Err(std::sync::mpsc::TryRecvError::Disconnected)) {
                                break;
                            }
                            std::hint::spin_loop();
                            continue;
                        };
                        let result = loop {
                            if probe.ready() {
                                break Some(started.elapsed());
                            }
                            if started.elapsed() >= timeout {
                                break None;
                            }
                            std::hint::spin_loop();
                        };
                        let _ = response.send(result);
                    }
                })
                .unwrap();
            Self { probes }
        }

        async fn measure(
            &self,
            probe: Probe,
            started: Instant,
            timeout: Duration,
        ) -> Option<Duration> {
            let (response, result) = tokio::sync::oneshot::channel();
            self.probes.send((probe, started, timeout, response)).ok()?;
            result.await.ok().flatten()
        }
    }

    fn make_video_fragment(seq: u32, key: bool, part: u16, parts: u16, payload: usize) -> Bytes {
        let mut message = Vec::with_capacity(payload + 9);
        message.extend_from_slice(&seq.to_le_bytes());
        message.push(2 | u8::from(key));
        message.extend_from_slice(&part.to_le_bytes());
        message.extend_from_slice(&parts.to_le_bytes());
        for index in 0..payload {
            message.push(
                (index.wrapping_mul(31) ^ usize::from(part).wrapping_mul(17) ^ seq as usize) as u8,
            );
        }
        Bytes::from(message)
    }

    fn gaming_frame(seq: u32) -> (bool, Vec<Bytes>, usize) {
        let key = seq.is_multiple_of(120);
        let payload = if key {
            120_000 + (seq as usize * 13_007) % 130_000
        } else {
            20_000 + (seq as usize * 7_919) % 20_000
        };
        let parts = payload.div_ceil(UDP_VIDEO_CHUNK) as u16;
        let mut remaining = payload;
        let mut messages = Vec::with_capacity(usize::from(parts));
        for part in 0..parts {
            let chunk = remaining.min(UDP_VIDEO_CHUNK);
            remaining -= chunk;
            messages.push(make_video_fragment(seq, key, part, parts, chunk));
        }
        (key, messages, payload)
    }

    fn spawn_gaming_video_load(
        sink: Arc<UdpVideoSink>,
        stop: Arc<AtomicBool>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut seq = 0_u32;
            while !stop.load(AtomicOrdering::Acquire) {
                let frame_started = Instant::now();
                let (key, messages, payload) = gaming_frame(seq);
                seq = seq.wrapping_add(1);
                sink.start_video_frame(payload, 25_000, key);
                for message in &messages {
                    if sink.send_video(message, key).await.is_err() {
                        return;
                    }
                }
                sink.finish_video_frame();
                // The pacer already smooths datagrams to a realistic bitrate; this
                // cap preserves the 60 fps frame cadence of a game instead of
                // collapsing all frames into one continuous burst.
                let frame_interval = Duration::from_micros(16_666);
                if frame_started.elapsed() < frame_interval {
                    tokio::time::sleep(frame_interval - frame_started.elapsed()).await;
                }
            }
        })
    }

    fn spawn_udp_drain(
        client: Arc<tokio::net::UdpSocket>,
        stop: Arc<AtomicBool>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut buf = vec![0_u8; 2048];
            while !stop.load(AtomicOrdering::Acquire) {
                let _ = client.recv_from(&mut buf).await;
            }
        })
    }

    async fn measure_pointer_udp(
        observer: &InputObserver,
        client: &tokio::net::UdpSocket,
        host: SocketAddr,
        token: u64,
        samples: usize,
    ) -> Measurements {
        let positions = [(0.22, 0.28), (0.78, 0.72), (0.76, 0.25), (0.24, 0.75)];
        let mut latencies = Measurements::default();
        for index in 0..samples {
            let (x, y) = positions[index % positions.len()];
            let target = expected_pointer(x, y);
            let payload = encode_absolute_move(x, y);
            let packet = encode_packet(PacketKind::Input, 0, token, &payload);
            let started = Instant::now();
            client.send_to(&packet, host).await.unwrap();
            latencies.record(
                observer
                    .measure(Probe::Cursor(target), started, Duration::from_millis(100))
                    .await,
            );
        }
        latencies
    }

    async fn measure_key(
        observer: &InputObserver,
        session: &UdpHostSession,
        code: &str,
        key: &str,
        vk: i32,
    ) -> anyhow::Result<(Duration, Duration)> {
        let down = encode_key_ex(code, key, true);
        let started = Instant::now();
        session.handle_reliable_control(&down).await;
        let down_latency = observer
            .measure(
                Probe::Key { vk, down: true },
                started,
                Duration::from_millis(100),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(35)).await;
        let up = encode_key_ex(code, key, false);
        let started = Instant::now();
        session.handle_reliable_control(&up).await;
        let up_latency = observer
            .measure(
                Probe::Key { vk, down: false },
                started,
                Duration::from_millis(100),
            )
            .await;
        // Never leave the probe before sending the release. A failed press may
        // still be queued; aborting the scenario revokes it before another probe.
        let up_latency = up_latency.ok_or_else(|| {
            anyhow::anyhow!("input release timed out; neutral OS state unconfirmed")
        })?;
        let down_latency = down_latency
            .ok_or_else(|| anyhow::anyhow!("input press timed out; scenario aborted"))?;
        Ok((down_latency, up_latency))
    }

    async fn measure_click(
        observer: &InputObserver,
        session: &UdpHostSession,
        at_current: bool,
    ) -> anyhow::Result<(Duration, Duration)> {
        let down = encode_mouse_button(true, 0.5, 0.5, at_current);
        let started = Instant::now();
        session.handle_reliable_control(&down).await;
        let down_latency = observer
            .measure(
                Probe::Key {
                    vk: VK_LBUTTON,
                    down: true,
                },
                started,
                Duration::from_millis(100),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(35)).await;
        let up = encode_mouse_button(false, 0.5, 0.5, at_current);
        let started = Instant::now();
        session.handle_reliable_control(&up).await;
        let up_latency = observer
            .measure(
                Probe::Key {
                    vk: VK_LBUTTON,
                    down: false,
                },
                started,
                Duration::from_millis(100),
            )
            .await;
        // Never leave the probe before sending the release. A failed press may
        // still be queued; aborting the scenario revokes it before another probe.
        let up_latency = up_latency.ok_or_else(|| {
            anyhow::anyhow!("input release timed out; neutral OS state unconfirmed")
        })?;
        let down_latency = down_latency
            .ok_or_else(|| anyhow::anyhow!("input press timed out; scenario aborted"))?;
        Ok((down_latency, up_latency))
    }

    async fn run_scenario(
        label: &str,
        video_load: bool,
        scenarios: &mut std::collections::BTreeMap<String, ScenarioReport>,
        summaries: &mut std::collections::BTreeMap<String, Summary>,
    ) -> anyhow::Result<()> {
        let mut guard = ScenarioGuard::new()?;
        let session = UdpHostSession::start(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &["h264".into()],
            false,
            true,
            false,
            None,
            tokio::sync::mpsc::channel(8).0,
        )
        .await
        .unwrap();
        anyhow::ensure!(session.input.is_some(), "input injection unavailable");
        guard.session = Some(session);
        let session = guard.session.as_ref().unwrap();
        let client = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let host = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), session.port());
        client
            .send_to(
                &encode_packet(PacketKind::Hello, 0, session_token(session), &[]),
                host,
            )
            .await
            .unwrap();
        let mut buf = [0_u8; 256];
        tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buf))
            .await
            .expect("hello ack")
            .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let drain = spawn_udp_drain(client.clone(), stop.clone());
        let video =
            video_load.then(|| spawn_gaming_video_load(session.test_sink.clone(), stop.clone()));

        // Background mouse motion is part of the gaming workload: discrete WASD and
        // click events must not queue behind a 120 Hz aim stream.
        let motion_client = client.clone();
        let motion_stop = stop.clone();
        let motion_pause = Arc::new(AtomicBool::new(false));
        let motion_paused = motion_pause.clone();
        let token = session_token(session);
        let motion = tokio::spawn(async move {
            let mut index = 0_u32;
            while !motion_stop.load(AtomicOrdering::Acquire) {
                let phase = f64::from(index) * 0.06;
                let dx = (-phase.sin() * 18.0).round() as i16;
                let dy = (phase.cos() * 18.0).round() as i16;
                if !motion_paused.load(AtomicOrdering::Acquire) {
                    let payload = encode_relative_move(dx, dy);
                    let packet = encode_packet(PacketKind::Input, 0, token, &payload);
                    let _ = motion_client.send_to(&packet, host).await;
                    index = index.wrapping_add(1);
                }
                tokio::time::sleep(Duration::from_micros(8_333)).await;
            }
        });

        guard.tasks.push(motion);
        guard.tasks.push(drain);
        if let Some(video) = video {
            guard.tasks.push(video);
        }
        let session = guard.session.as_ref().unwrap();
        let observer = InputObserver::start();
        // Warm up workers and the input controller before measuring. Clicks use the
        // pointer-lock/at-current form because this scenario models game input.
        for _ in 0..8 {
            measure_click(&observer, session, true).await?;
        }
        // Individual absolute-motion probes would be overwritten by the continuous
        // aim stream by design (that lane intentionally keeps only the newest
        // position). Pause the stream briefly so pointer probes measure transport
        // and injection latency rather than coalescing drops; keys and clicks below
        // still run against the active 120 Hz stream.
        motion_pause.store(true, AtomicOrdering::Release);
        tokio::time::sleep(Duration::from_millis(20)).await;
        let pointer = measure_pointer_udp(&observer, &client, host, token, 96).await;
        motion_pause.store(false, AtomicOrdering::Release);
        let keys = [
            (VK_W, "KeyW", "w"),
            (VK_A, "KeyA", "a"),
            (VK_S, "KeyS", "s"),
            (VK_D, "KeyD", "d"),
        ];
        let mut key_downs = Measurements::default();
        let mut key_ups = Measurements::default();
        for index in 0..48 {
            let (vk, code, key) = keys[index % keys.len()];
            let (down, up) = measure_key(&observer, session, code, key, vk).await?;
            key_downs.record(Some(down));
            key_ups.record(Some(up));
        }
        let mut mouse_downs = Measurements::default();
        let mut mouse_ups = Measurements::default();
        for _ in 0..32 {
            let (down, up) = measure_click(&observer, session, true).await?;
            mouse_downs.record(Some(down));
            mouse_ups.record(Some(up));
        }

        stop.store(true, AtomicOrdering::Release);
        guard.stop().await;

        for (name, measurements) in [
            ("pointer_udp", &pointer),
            ("key_down_host_queue", &key_downs),
            ("key_up_host_queue", &key_ups),
            ("mouse_down_host_queue", &mouse_downs),
            ("mouse_up_host_queue", &mouse_ups),
        ] {
            summaries.insert(format!("{label}.{name}"), measurements.summary()?);
        }

        scenarios.insert(
            label.to_owned(),
            ScenarioReport {
                pointer_udp_ms: pointer
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
                key_down_host_queue_ms: key_downs
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
                key_up_host_queue_ms: key_ups
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
                mouse_down_host_queue_ms: mouse_downs
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
                mouse_up_host_queue_ms: mouse_ups
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
            },
        );
        Ok(())
    }

    fn session_token(session: &UdpHostSession) -> u64 {
        u64::from_str_radix(&session.token_hex(), 16).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "benchmark moves the real cursor and injects real input"]
    async fn windows_gaming_input_latency_benchmark() {
        let mut scenarios = std::collections::BTreeMap::new();
        let mut summaries = std::collections::BTreeMap::new();
        run_scenario("idle", false, &mut scenarios, &mut summaries)
            .await
            .unwrap();
        run_scenario(
            "gaming_video_1080p60_25mbps_motion120hz",
            true,
            &mut scenarios,
            &mut summaries,
        )
        .await
        .unwrap();
        let report = BenchmarkReport {
            schema_version: 2,
            workload: "WASD taps, left clicks, absolute mouse motion; continuous 120 Hz circular aim",
            video: "synthetic 1080p60 gaming-sized H.264 UDP frames at 25 Mbps when enabled",
            summaries,
            scenarios,
        };
        let json = serde_json::to_string_pretty(&report).unwrap();
        println!("input-latency-benchmark {json}");
        if let Some(path) = std::env::var_os("NANOCTL_INPUT_BENCH_OUT") {
            std::fs::write(&path, &json).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_and_insufficient_probe_coverage() {
        let mut measurements = Measurements::default();
        assert!(measurements.summary().is_err());
        for _ in 0..10 {
            measurements.record(None);
        }
        assert!(measurements.summary().is_err());
        for _ in 0..80 {
            measurements.record(Some(Duration::from_millis(1)));
        }
        assert!(measurements.summary().is_err());
        for _ in 0..10 {
            measurements.record(Some(Duration::from_millis(1)));
        }
        let summary = measurements.summary().unwrap();
        assert_eq!(
            (summary.attempted, summary.succeeded, summary.timed_out),
            (100, 90, 10)
        );
        assert_eq!(summary.mean_ms, 1.0);
    }

    #[test]
    fn summarizes_successes_without_counting_timeouts_as_zero_latency() {
        let mut measurements = Measurements::default();
        for ms in 1..=9 {
            measurements.record(Some(Duration::from_millis(ms)));
        }
        measurements.record(None);
        let summary = measurements.summary().unwrap();
        assert_eq!(
            (summary.attempted, summary.succeeded, summary.timed_out),
            (10, 9, 1)
        );
        assert_eq!(summary.mean_ms, 5.0);
        assert_eq!(summary.p50_ms, 5.0);
        assert_eq!(summary.p95_ms, 9.0);
        assert_eq!(summary.p99_ms, 9.0);
        assert_eq!(summary.max_ms, 9.0);
    }
}
