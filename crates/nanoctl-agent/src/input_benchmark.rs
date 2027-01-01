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

// Counters cover measured key/click phases only. Warmup and teardown cannot
// satisfy a workload gate. Keep this independent of Win32 for negative controls.
#[cfg_attr(not(all(target_os = "windows", feature = "media")), allow(dead_code))]
mod workload {
    use super::*;
    #[derive(Default)]
    pub(super) struct Sends(std::sync::Mutex<[u64; 3]>);

    impl Sends {
        pub fn snapshot(&self) -> [u64; 3] {
            *self.0.lock().unwrap()
        }
        pub fn record(&self, delivered: bool) {
            let mut counts = self.0.lock().unwrap();
            counts[0] += 1;
            counts[if delivered { 1 } else { 2 }] += 1;
        }
    }

    #[derive(Debug, Serialize)]
    pub(super) struct Phase {
        pub seconds: f64,
        pub configured_hz: f64,
        pub minimum_applied_hz: f64,
        pub attempted: u64,
        pub delivered: u64,
        pub failed: u64,
        pub applied: u64,
        pub applied_hz: f64,
        pub complete: bool,
    }

    impl Phase {
        pub fn measured(
            start: [u64; 3],
            end: [u64; 3],
            applied: u64,
            elapsed: Duration,
            configured_hz: f64,
        ) -> Self {
            let [attempted, delivered, failed] = std::array::from_fn(|i| end[i] - start[i]);
            let seconds = elapsed.as_secs_f64();
            let minimum_applied_hz = configured_hz * 0.8;
            let applied_hz = applied as f64 / seconds;
            Self {
                seconds,
                configured_hz,
                minimum_applied_hz,
                attempted,
                delivered,
                failed,
                applied,
                applied_hz,
                complete: seconds > 0.0
                    && attempted > 0
                    && attempted == delivered + failed
                    && failed == 0
                    && applied > 0
                    && applied <= delivered + 1
                    && applied_hz >= minimum_applied_hz,
            }
        }
    }

    // Only the benchmark's positive LX/LY analog reports qualify. Lifecycle,
    // extended, and neutral release records are not workload updates.
    pub(super) fn gamepad_updates(contents: &str) -> u64 {
        contents
            .lines()
            .filter(|line| {
                let fields: Vec<_> = line.split_whitespace().collect();
                fields.len() == 8
                    && fields[0] == "0"
                    && fields.iter().all(|v| v.parse::<i32>().is_ok())
                    && fields[4]
                        .parse::<i32>()
                        .is_ok_and(|v| (4000..=24000).contains(&v))
                    && fields[5]
                        .parse::<i32>()
                        .is_ok_and(|v| (4000..=24000).contains(&v))
            })
            .count() as u64
    }

    pub(super) fn fresh_gamepad_log(path: &std::path::Path) -> anyhow::Result<()> {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        Ok(())
    }

    pub(super) fn gamepad_since(path: &std::path::Path, start: &str) -> anyhow::Result<u64> {
        let current = std::fs::read_to_string(path)?;
        anyhow::ensure!(
            current.starts_with(start),
            "gamepad log was replaced or truncated"
        );
        Ok(gamepad_updates(&current[start.len()..]))
    }
}

const DEADLINE: Duration = Duration::from_secs(3);

// Keep correlation independent of Win32 so packet and timeout handling can be
// tested without injecting input. This module is used only by the benchmark.
#[cfg_attr(not(all(target_os = "windows", feature = "media")), allow(dead_code))]
mod raw_input_probe {
    use std::time::{Duration, Instant};

    #[derive(Clone, Copy)]
    pub(super) enum Packet {
        Other,
        Mouse {
            relative: bool,
            buttons: u16,
            wheel_delta: i16,
            delta: (i32, i32),
            // Raw vertical/horizontal wheel deltas in Windows wheel units.
            wheel: (i32, i32),
        },
    }

    struct Pending {
        delta: (i16, i16),
        started: Instant,
        timeout: Duration,
        latency: Option<Duration>,
    }

    pub(super) struct RawInputProbe {
        next_sample: i16,
        pending: Option<Pending>,
        aborted: bool,
    }

    impl RawInputProbe {
        pub(super) const fn new() -> Self {
            Self {
                next_sample: 0,
                pending: None,
                aborted: false,
            }
        }

        pub(super) fn begin(&mut self, started: Instant, timeout: Duration) -> Option<(i16, i16)> {
            if self.aborted || self.pending.is_some() {
                return None;
            }
            // Never reuse a delta, including across idle/video scenarios. These
            // values cannot match the background aim stream, which is +/-18.
            // Production SendInput carries these deltas without a custom marker.
            let delta = (
                1024_i16.checked_add(self.next_sample)?,
                (-2048_i16).checked_sub(self.next_sample)?,
            );
            self.next_sample = self.next_sample.checked_add(1)?;
            self.pending = Some(Pending {
                delta,
                started,
                timeout,
                latency: None,
            });
            Some(delta)
        }

        pub(super) fn observe(&mut self, packet: Packet, received: Instant) {
            let Packet::Mouse {
                relative: true,
                buttons: 0,
                delta,
                ..
            } = packet
            else {
                return;
            };
            if let Some(pending) = &mut self.pending
                && delta == (i32::from(pending.delta.0), i32::from(pending.delta.1))
                && let Some(latency) = received.checked_duration_since(pending.started)
                && latency < pending.timeout
                && pending.latency.is_none()
            {
                pending.latency = Some(latency);
            }
        }

        pub(super) fn ready(&self) -> bool {
            self.pending.as_ref().is_some_and(|p| p.latency.is_some())
        }

        pub(super) fn finish(&mut self) -> Option<Duration> {
            let latency = self.pending.take().and_then(|p| p.latency);
            // A timeout ends this run. There is no sleep-based queue barrier and
            // no next sample that a delayed injection could accidentally satisfy.
            self.aborted |= latency.is_none();
            latency
        }
    }

    struct WheelPending {
        raw_delta: i16,
        started: Instant,
        timeout: Duration,
        latency: Option<Duration>,
    }

    pub(super) struct WheelInputProbe {
        next_sample: i16,
        pending: Option<WheelPending>,
        aborted: bool,
    }

    impl WheelInputProbe {
        pub(super) const fn new() -> Self {
            Self {
                next_sample: 0,
                pending: None,
                aborted: false,
            }
        }

        /// Returns a unique wire pixel delta and the raw vertical wheel delta
        /// expected from the host. Magnitudes are never a multiple of one
        /// hardware notch (120 raw units), so physical wheel input cannot
        /// accidentally satisfy a probe.
        pub(super) fn begin_vertical(
            &mut self,
            started: Instant,
            timeout: Duration,
        ) -> Option<(f64, i16)> {
            if self.aborted || self.pending.is_some() {
                return None;
            }
            let sample = self.next_sample;
            let magnitude = 125.0 + f64::from(sample / 2) * 10.0;
            let pixels = if sample % 2 == 0 {
                magnitude
            } else {
                -magnitude
            };
            let units = (pixels * 1.2).round() as i32;
            // Vertical SendInput uses positive wheel data for up, while the
            // wire format uses positive deltas down.
            let raw_delta = i16::try_from(-units).ok()?;
            self.next_sample = self.next_sample.checked_add(1)?;
            self.pending = Some(WheelPending {
                raw_delta,
                started,
                timeout,
                latency: None,
            });
            Some((pixels, raw_delta))
        }

        pub(super) fn observe(&mut self, packet: Packet, received: Instant) {
            let Packet::Mouse {
                buttons,
                wheel_delta,
                ..
            } = packet
            else {
                return;
            };
            // RI_MOUSE_WHEEL. Horizontal wheel input uses a different flag and
            // cannot complete this vertical probe.
            if buttons & 0x0400 == 0 {
                return;
            }
            if let Some(pending) = &mut self.pending
                && wheel_delta == pending.raw_delta
                && let Some(latency) = received.checked_duration_since(pending.started)
                && latency < pending.timeout
                && pending.latency.is_none()
            {
                pending.latency = Some(latency);
            }
        }

        pub(super) fn ready(&self) -> bool {
            self.pending.as_ref().is_some_and(|p| p.latency.is_some())
        }

        pub(super) fn finish(&mut self) -> Option<Duration> {
            let latency = self.pending.take().and_then(|p| p.latency);
            self.aborted |= latency.is_none();
            latency
        }
    }
}

// Wheel probes are independent from relative-motion probes so a wheel packet
// carrying no movement can still be correlated exactly by its raw wheel delta.
#[cfg_attr(not(all(target_os = "windows", feature = "media")), allow(dead_code))]
mod wheel_input_probe {
    use std::time::{Duration, Instant};

    struct Pending {
        units: i32,
        started: Instant,
        timeout: Duration,
        latency: Option<Duration>,
    }

    pub(super) struct WheelInputProbe {
        pending: Option<Pending>,
        aborted: bool,
    }

    impl WheelInputProbe {
        pub(super) const fn new() -> Self {
            Self {
                pending: None,
                aborted: false,
            }
        }

        pub(super) fn begin(&mut self, started: Instant, timeout: Duration, units: i32) -> bool {
            if self.aborted || self.pending.is_some() {
                return false;
            }
            self.pending = Some(Pending {
                units,
                started,
                timeout,
                latency: None,
            });
            true
        }

        pub(super) fn observe(&mut self, wheel: (i32, i32), buttons: u16, received: Instant) {
            if buttons & 0x0400 == 0 || buttons & 0x0800 != 0 {
                return;
            }
            if let Some(pending) = &mut self.pending
                && wheel.0 == pending.units
                && let Some(latency) = received.checked_duration_since(pending.started)
                && latency < pending.timeout
                && pending.latency.is_none()
            {
                pending.latency = Some(latency);
            }
        }

        pub(super) fn ready(&self) -> bool {
            self.pending.as_ref().is_some_and(|p| p.latency.is_some())
        }

        pub(super) fn finish(&mut self) -> Option<Duration> {
            let latency = self.pending.take().and_then(|p| p.latency);
            self.aborted |= latency.is_none();
            latency
        }
    }
}

#[cfg(feature = "udp")]
mod udp_load {
    use super::*;
    use crate::udp_transport::{PacketKind, UdpVideoSink, decode_packet, encode_packet};
    use bytes::Bytes;
    use std::net::SocketAddr;

    pub(super) async fn connect(
        client: &tokio::net::UdpSocket,
        media_host: SocketAddr,
        input_port: Option<u16>,
        token: u64,
    ) -> anyhow::Result<SocketAddr> {
        let input_host = SocketAddr::new(media_host.ip(), input_port.unwrap_or(media_host.port()));
        anyhow::ensure!(input_host.port() != 0, "input port must be nonzero");
        client
            .send_to(&encode_packet(PacketKind::Hello, 0, token, &[]), media_host)
            .await?;
        let mut buf = [0; 256];
        let (size, from) = tokio::time::timeout(DEADLINE, client.recv_from(&mut buf)).await??;
        let (header, _) = decode_packet(&buf[..size])
            .ok_or_else(|| anyhow::anyhow!("invalid media handshake"))?;
        anyhow::ensure!(
            from == media_host && header.kind == PacketKind::HelloAck && header.token == token,
            "media handshake identity mismatch"
        );
        Ok(input_host)
    }

    pub(super) async fn send_fragment(
        sink: &UdpVideoSink,
        message: &Bytes,
        key: bool,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            sink.send_video(message, key).await?,
            "video peer is not registered"
        );
        Ok(())
    }

    #[derive(Default)]
    #[cfg_attr(not(all(target_os = "windows", feature = "media")), allow(dead_code))]
    pub(super) struct Traffic {
        pub(super) sent: std::sync::atomic::AtomicU64,
        pub(super) received: std::sync::atomic::AtomicU64,
        pub(super) failed: std::sync::atomic::AtomicBool,
    }

    #[derive(Serialize)]
    pub(super) struct Delivery {
        sent_bytes: u64,
        received_bytes: u64,
        elapsed_seconds: f64,
    }

    #[cfg_attr(not(all(target_os = "windows", feature = "media")), allow(dead_code))]
    impl Traffic {
        pub(super) fn snapshot(&self) -> (std::time::Instant, u64, u64) {
            use std::sync::atomic::Ordering::Acquire;
            (
                std::time::Instant::now(),
                self.sent.load(Acquire),
                self.received.load(Acquire),
            )
        }

        pub(super) fn finish(
            &self,
            before: (std::time::Instant, u64, u64),
        ) -> anyhow::Result<Delivery> {
            use std::sync::atomic::Ordering::Acquire;
            let sent_bytes = self.sent.load(Acquire).saturating_sub(before.1);
            let received_bytes = self.received.load(Acquire).saturating_sub(before.2);
            anyhow::ensure!(!self.failed.load(Acquire), "video workload send failed");
            anyhow::ensure!(
                sent_bytes > 0 && received_bytes > 0,
                "video workload was not delivered during probe phase"
            );
            Ok(Delivery {
                sent_bytes,
                received_bytes,
                elapsed_seconds: before.0.elapsed().as_secs_f64(),
            })
        }
    }
}

#[cfg(all(target_os = "windows", feature = "media"))]
mod windows {
    use super::super::*;
    use super::raw_input_probe::{Packet as RawPacket, RawInputProbe, WheelInputProbe};
    use super::wheel_input_probe::WheelInputProbe as QueuedWheelInputProbe;
    use super::*;
    use ::windows::Win32::Foundation::{
        HANDLE, HWND, LPARAM, LRESULT, RECT, WAIT_FAILED, WAIT_OBJECT_0, WPARAM,
    };
    use ::windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use ::windows::Win32::System::Threading::WaitForSingleObject;
    use ::windows::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, MOUSE_MOVE_RELATIVE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
        RID_INPUT, RIDEV_INPUTSINK, RIM_TYPEMOUSE, RegisterRawInputDevices,
    };
    use ::windows::Win32::UI::WindowsAndMessaging::{
        ClipCursor, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG,
        MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostQuitMessage,
        QS_ALLINPUT, RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, WM_CLOSE,
        WM_DESTROY, WM_INPUT, WM_QUIT, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP,
    };
    use std::os::windows::io::AsRawHandle;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    const VK_LBUTTON: i32 = 0x01;
    const VK_W: i32 = 0x57;
    const VK_A: i32 = 0x41;
    const VK_S: i32 = 0x53;
    const VK_D: i32 = 0x44;
    const SM_CXSCREEN: i32 = 0;
    const SM_CYSCREEN: i32 = 1;
    static RAW_INPUT_PROBE: Mutex<RawInputProbe> = Mutex::new(RawInputProbe::new());
    static WHEEL_INPUT_PROBE: Mutex<WheelInputProbe> = Mutex::new(WheelInputProbe::new());
    static QUEUED_WHEEL_INPUT_PROBE: Mutex<QueuedWheelInputProbe> =
        Mutex::new(QueuedWheelInputProbe::new());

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
        isolated_relative_raw_input_udp_ms: Vec<f64>,
        wheel_host_queue_ms: Vec<f64>,
        gamepad_reports: u64,
        gamepad_phases: std::collections::BTreeMap<String, workload::Phase>,

        wheel_udp_ms: Vec<f64>,
        sequenced_wheel_udp_ms: Vec<f64>,
        video_delivery: std::collections::BTreeMap<&'static str, super::udp_load::Delivery>,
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

    fn encode_gamepad_full(sequence: u8, lx: i16, ly: i16) -> Vec<u8> {
        let mut out = vec![2, sequence, 1, 0, 0, 0, 0];
        for axis in [lx, ly, 0, 0] {
            out.extend_from_slice(&axis.to_le_bytes());
        }
        out.push(0);
        out
    }

    fn encode_gamepad_sparse_axes(sequence: u8, lx: i16, ly: i16) -> Vec<u8> {
        assert!(lx != 0 && ly != 0, "sparse gamepad axes omit zero fields");
        let mut out = vec![12, sequence, 1, 8 | 16];
        out.extend_from_slice(&lx.to_le_bytes());
        out.extend_from_slice(&ly.to_le_bytes());
        out
    }

    fn encode_sequenced(sequence: u32, inner: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(inner.len() + 5);
        out.push(20);
        out.extend_from_slice(&sequence.to_le_bytes());
        out.extend_from_slice(inner);
        out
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

    fn compact_f64(value: f64) -> Vec<u8> {
        let mut bytes = value.to_be_bytes().to_vec();
        while bytes.last() == Some(&0) {
            bytes.pop();
        }
        bytes
    }

    fn encode_wheel_relative(dx: f64, dy: f64) -> Vec<u8> {
        let xb = compact_f64(dx);
        let yb = compact_f64(dy);
        let mut out = vec![4, 0, 0, 0, 0, (xb.len() | (yb.len() << 4)) as u8];
        out.extend(xb);
        out.extend(yb);
        out.push(0x40);
        out
    }

    fn cursor_pos() -> Point {
        let mut point = Point::default();
        unsafe { GetCursorPos(&mut point) };
        point
    }

    fn read_raw_packet(lparam: LPARAM) -> RawPacket {
        // RAWINPUT provides the required alignment. A fixed buffer is enough
        // for a mouse packet; larger HID packets fail the read and are ignored.
        let mut packet = RAWINPUT::default();
        let mut size = size_of::<RAWINPUT>() as u32;
        let copied = unsafe {
            GetRawInputData(
                HRAWINPUT(lparam.0 as *mut std::ffi::c_void),
                RID_INPUT,
                Some((&mut packet as *mut RAWINPUT).cast()),
                &mut size,
                size_of::<RAWINPUTHEADER>() as u32,
            )
        };
        if copied == u32::MAX
            || copied != size_of::<RAWINPUT>() as u32
            || packet.header.dwSize != copied
            || packet.header.dwType != RIM_TYPEMOUSE.0
        {
            return RawPacket::Other;
        }
        // Read the union only after checking its type and complete mouse size.
        let mouse = unsafe { packet.data.mouse };
        let buttons = unsafe { mouse.Anonymous.Anonymous.usButtonFlags };
        let button_data = unsafe { mouse.Anonymous.Anonymous.usButtonData } as i16 as i32;
        RawPacket::Mouse {
            relative: mouse.usFlags == MOUSE_MOVE_RELATIVE,
            buttons: unsafe { mouse.Anonymous.Anonymous.usButtonFlags },
            wheel_delta: unsafe { mouse.Anonymous.Anonymous.usButtonData } as i16,
            delta: (mouse.lLastX, mouse.lLastY),
            wheel: (
                if buttons & 0x0400 != 0 {
                    button_data
                } else {
                    0
                },
                if buttons & 0x0800 != 0 {
                    button_data
                } else {
                    0
                },
            ),
        }
    }

    unsafe extern "system" fn benchmark_window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == WM_INPUT {
            let packet = read_raw_packet(lparam);
            let received = Instant::now();
            RAW_INPUT_PROBE.lock().unwrap().observe(packet, received);
            WHEEL_INPUT_PROBE.lock().unwrap().observe(packet, received);
            if let RawPacket::Mouse { buttons, wheel, .. } = packet {
                QUEUED_WHEEL_INPUT_PROBE
                    .lock()
                    .unwrap()
                    .observe(wheel, buttons, received);
            }
        }
        if message == WM_CLOSE || message == WM_DESTROY {
            // The owner destroys the window after its message loop exits.
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }

    const WINDOW_DEADLINE: Duration = Duration::from_secs(5);

    fn pump_window_messages(shutdown: &AtomicBool) -> windows_core::Result<()> {
        let mut message = MSG::default();
        while !shutdown.load(AtomicOrdering::Acquire) {
            if unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                if message.message == WM_QUIT {
                    break;
                }
                unsafe {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            } else {
                // The timeout observes shutdown even when the message queue is
                // full or no close message can be posted. Idle waits do not spin.
                let result = unsafe {
                    MsgWaitForMultipleObjectsEx(None, 50, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                };
                if result == WAIT_FAILED {
                    return Err(windows_core::Error::from_thread());
                }
            }
        }
        Ok(())
    }

    struct OwnerWindow(HWND);

    impl Drop for OwnerWindow {
        fn drop(&mut self) {
            if let Err(error) = unsafe { DestroyWindow(self.0) } {
                eprintln!("cannot destroy benchmark window: {error}");
            }
        }
    }

    /// A small no-activate window gives injected clicks a stable, lightweight
    /// recipient instead of accidentally activating whatever happened to be
    /// under the cursor on the benchmark machine. Clipping the cursor models a
    /// pointer-locked game and keeps relative aim inside that recipient.
    struct BenchmarkWindow {
        clip: RECT,
        center: Point,
        shutdown: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl BenchmarkWindow {
        fn start() -> anyhow::Result<Self> {
            let (ready, created) = std::sync::mpsc::channel::<Result<(RECT, Point), String>>();
            let shutdown = Arc::new(AtomicBool::new(false));
            let stopped = shutdown.clone();
            let thread = std::thread::Builder::new()
                .name("nanoctl-input-bench-window".into())
                .spawn(move || {
                    let created_window = unsafe {
                        (|| -> windows_core::Result<(HWND, RECT, Point)> {
                            let instance = GetModuleHandleW(None)?;
                            let class_name = ::windows::core::w!("nanoctl-input-benchmark-window");
                            let class = WNDCLASSW {
                                lpfnWndProc: Some(benchmark_window_proc),
                                hInstance: instance.into(),
                                lpszClassName: class_name,
                                ..Default::default()
                            };
                            // The class can already exist when scenarios run twice in one process.
                            let _ = RegisterClassW(&class);
                            let (screen_width, screen_height) = primary_size();
                            let width = 400.min(screen_width.max(1));
                            let height = 300.min(screen_height.max(1));
                            let left = ((screen_width - width) / 2).max(0);
                            let top = ((screen_height - height) / 2).max(0);
                            let hwnd = CreateWindowExW(
                                WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                                class_name,
                                ::windows::core::w!("nanoctl input benchmark"),
                                WS_POPUP,
                                left,
                                top,
                                width,
                                height,
                                None,
                                None,
                                Some(instance.into()),
                                None,
                            )?;
                            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                            let clip = RECT {
                                left,
                                top,
                                right: left + width,
                                bottom: top + height,
                            };
                            let center = Point {
                                x: left + width / 2,
                                y: top + height / 2,
                            };
                            Ok((hwnd, clip, center))
                        })()
                    };
                    match created_window {
                        Ok((hwnd, clip, center)) => {
                            let _window = OwnerWindow(hwnd);
                            let raw_mouse = RAWINPUTDEVICE {
                                usUsagePage: 0x01,
                                usUsage: 0x02,
                                dwFlags: RIDEV_INPUTSINK,
                                hwndTarget: hwnd,
                            };
                            if let Err(error) = unsafe {
                                RegisterRawInputDevices(
                                    &[raw_mouse],
                                    size_of::<RAWINPUTDEVICE>() as u32,
                                )
                            } {
                                let _ = ready.send(Err(error.to_string()));
                                return;
                            }
                            if ready.send(Ok((clip, center))).is_ok()
                                && let Err(error) = pump_window_messages(&stopped)
                            {
                                eprintln!("benchmark window message wait failed: {error}");
                            }
                        }
                        Err(error) => {
                            let _ = ready.send(Err(error.to_string()));
                        }
                    }
                })?;
            // Own the thread before waiting for startup. Every error path must
            // signal shutdown and join it, including startup timeout.
            let mut owner = Self {
                clip: RECT::default(),
                center: Point::default(),
                shutdown,
                thread: Some(thread),
            };
            let (clip, center) = created
                .recv_timeout(WINDOW_DEADLINE)
                .map_err(|error| anyhow::anyhow!("benchmark window thread stopped: {error}"))?
                .map_err(|error| {
                    anyhow::anyhow!("cannot create benchmark input window: {error}")
                })?;
            owner.clip = clip;
            owner.center = center;
            Ok(owner)
        }
    }

    impl Drop for BenchmarkWindow {
        fn drop(&mut self) {
            self.shutdown.store(true, AtomicOrdering::Release);
            if let Some(thread) = self.thread.take() {
                let result = unsafe {
                    WaitForSingleObject(
                        HANDLE(thread.as_raw_handle()),
                        WINDOW_DEADLINE.as_millis() as u32,
                    )
                };
                if result != WAIT_OBJECT_0 {
                    // A stuck native call cannot be cancelled safely. Do not
                    // detach a thread that still owns a visible window.
                    eprintln!("benchmark window shutdown failed: {result:?}");
                    std::process::abort();
                }
                if thread.join().is_err() {
                    eprintln!("benchmark window thread panicked");
                }
            }
        }
    }

    /// Revocation takes the input-controller lock, so no in-flight or queued
    /// injection can move the pointer after the original position is restored.
    struct ScenarioGuard {
        cursor: Point,
        window: Option<BenchmarkWindow>,
        clip_cursor: bool,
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
                window: None,
                clip_cursor: false,
                session: None,
                tasks: Vec::new(),
            })
        }

        async fn stop(&mut self) -> anyhow::Result<()> {
            let mut failure = None;
            for task in self.tasks.drain(..) {
                task.abort();
                match tokio::time::timeout(DEADLINE, task).await {
                    Ok(Err(error)) if !error.is_cancelled() => {
                        failure = Some(anyhow::anyhow!("benchmark load panicked: {error}"))
                    }
                    Err(error) => failure = Some(error.into()),
                    _ => {}
                }
            }
            if let Some(session) = self.session.take() {
                tokio::time::timeout(DEADLINE * 2, session.close()).await?;
            }
            failure.map_or(Ok(()), Err)
        }
    }

    impl Drop for ScenarioGuard {
        fn drop(&mut self) {
            for task in &self.tasks {
                task.abort();
            }
            // UdpHostSession::drop revokes input and aborts its workers.
            drop(self.session.take());
            if self.clip_cursor {
                let _ = unsafe { ClipCursor(None) };
            }
            if unsafe { SetCursorPos(self.cursor.x, self.cursor.y) } == 0 {
                eprintln!("cannot restore cursor position");
            }
            // Restore input state before any wait for the window owner.
            drop(self.window.take());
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
        RawMouse,
        Wheel,
        RawWheel,
    }

    impl Probe {
        fn ready(self) -> bool {
            match self {
                Self::Cursor(target) => {
                    let point = cursor_pos();
                    (point.x - target.x).abs() <= 2 && (point.y - target.y).abs() <= 2
                }
                Self::Key { vk, down } => key_down(vk) == down,
                Self::RawMouse => RAW_INPUT_PROBE.lock().unwrap().ready(),
                Self::Wheel => WHEEL_INPUT_PROBE.lock().unwrap().ready(),
                Self::RawWheel => QUEUED_WHEEL_INPUT_PROBE.lock().unwrap().ready(),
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
        traffic: Arc<super::udp_load::Traffic>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut seq = 0_u32;
            while !stop.load(AtomicOrdering::Acquire) {
                let frame_started = Instant::now();
                let (key, messages, payload) = gaming_frame(seq);
                seq = seq.wrapping_add(1);
                sink.start_video_frame(payload, 25_000, key);
                for message in &messages {
                    if super::udp_load::send_fragment(&sink, message, key)
                        .await
                        .is_err()
                    {
                        traffic.failed.store(true, AtomicOrdering::Release);
                        return;
                    }
                    traffic
                        .sent
                        .fetch_add(message.len() as u64, AtomicOrdering::Release);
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
        video: Option<(SocketAddr, u64, Arc<super::udp_load::Traffic>)>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut buf = vec![0_u8; 2048];
            while !stop.load(AtomicOrdering::Acquire) {
                let Ok((size, from)) = client.recv_from(&mut buf).await else {
                    break;
                };
                if let Some((host, token, traffic)) = &video
                    && from == *host
                    && let Some((header, payload)) = decode_packet(&buf[..size])
                    && header.kind == PacketKind::Video
                    && header.token == *token
                {
                    traffic
                        .received
                        .fetch_add(payload.len() as u64, AtomicOrdering::Release);
                }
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

    async fn measure_relative_raw_input(
        observer: &InputObserver,
        client: &tokio::net::UdpSocket,
        host: SocketAddr,
        token: u64,
        samples: usize,
    ) -> anyhow::Result<Measurements> {
        let mut latencies = Measurements::default();
        for _ in 0..samples {
            let started = Instant::now();
            let timeout = Duration::from_millis(100);
            let (dx, dy) = RAW_INPUT_PROBE
                .lock()
                .unwrap()
                .begin(started, timeout)
                .ok_or_else(|| anyhow::anyhow!("raw-input probe aborted or exhausted"))?;
            let payload = encode_relative_move(dx, dy);
            let packet = encode_packet(PacketKind::Input, 0, token, &payload);
            client.send_to(&packet, host).await?;
            let _ = observer.measure(Probe::RawMouse, started, timeout).await;
            // Use the window's receipt time, not the observer's next poll. Stop
            // on the first timeout rather than attributing a late packet to a
            // later sample. No production routing or injection override is used.
            let latency = RAW_INPUT_PROBE.lock().unwrap().finish().ok_or_else(|| {
                anyhow::anyhow!("relative raw-input probe timed out; benchmark aborted")
            })?;
            latencies.record(Some(latency));
        }
        Ok(latencies)
    }

    async fn measure_one_wheel_udp(
        observer: &InputObserver,
        client: &tokio::net::UdpSocket,
        host: SocketAddr,
        token: u64,
        sequenced: bool,
        sequence: &mut u32,
    ) -> anyhow::Result<Duration> {
        let started = Instant::now();
        let timeout = Duration::from_millis(100);
        let (pixels, _) = WHEEL_INPUT_PROBE
            .lock()
            .unwrap()
            .begin_vertical(started, timeout)
            .ok_or_else(|| anyhow::anyhow!("wheel probe aborted or exhausted"))?;
        let inner = encode_wheel_relative(0.0, pixels);
        let payload = if sequenced {
            let payload = encode_sequenced(*sequence, &inner);
            *sequence = sequence.wrapping_add(1);
            payload
        } else {
            inner
        };
        let packet = encode_packet(PacketKind::Input, 0, token, &payload);
        client.send_to(&packet, host).await?;
        let _ = observer.measure(Probe::Wheel, started, timeout).await;
        WHEEL_INPUT_PROBE
            .lock()
            .unwrap()
            .finish()
            .ok_or_else(|| anyhow::anyhow!("wheel probe timed out; benchmark aborted"))
    }

    async fn measure_wheel_udp_interleaved(
        observer: &InputObserver,
        client: &tokio::net::UdpSocket,
        host: SocketAddr,
        token: u64,
        samples: usize,
    ) -> anyhow::Result<(Measurements, Measurements)> {
        let mut direct = Measurements::default();
        let mut sequenced = Measurements::default();
        let mut sequence = 0_u32;
        for index in 0..samples {
            // Adjacent pairs share the same OS/video noise environment, while
            // alternating order prevents warmup or degradation over the block
            // from being attributed to either wire form.
            if index % 2 == 0 {
                direct.record(Some(
                    measure_one_wheel_udp(observer, client, host, token, false, &mut sequence)
                        .await?,
                ));
                sequenced.record(Some(
                    measure_one_wheel_udp(observer, client, host, token, true, &mut sequence)
                        .await?,
                ));
            } else {
                sequenced.record(Some(
                    measure_one_wheel_udp(observer, client, host, token, true, &mut sequence)
                        .await?,
                ));
                direct.record(Some(
                    measure_one_wheel_udp(observer, client, host, token, false, &mut sequence)
                        .await?,
                ));
            }
        }
        Ok((direct, sequenced))
    }

    async fn measure_wheel(
        observer: &InputObserver,
        client: &tokio::net::UdpSocket,
        host: SocketAddr,
        token: u64,
        index: usize,
    ) -> anyhow::Result<Duration> {
        // Distinct small smooth-scroll deltas produce distinct raw wheel units.
        // Windows vertical raw input is up-positive, opposite the viewer's
        // down-positive pixel delta, so the expected raw sign is negative.
        let pixels = 25.0 + f64::from((index % 16) as u32) * 5.0;
        let viewer_units = (pixels * 1.2).round() as i32;
        let expected_raw_units = -viewer_units;
        let payload = encode_wheel_relative(0.0, pixels);
        let started = Instant::now();
        let timeout = Duration::from_millis(100);
        anyhow::ensure!(
            QUEUED_WHEEL_INPUT_PROBE
                .lock()
                .unwrap()
                .begin(started, timeout, expected_raw_units),
            "wheel raw-input probe aborted"
        );
        let packet = encode_packet(PacketKind::Input, 0, token, &payload);
        client.send_to(&packet, host).await?;
        let _ = observer.measure(Probe::RawWheel, started, timeout).await;
        QUEUED_WHEEL_INPUT_PROBE
            .lock()
            .unwrap()
            .finish()
            .ok_or_else(|| anyhow::anyhow!("wheel raw-input probe timed out; benchmark aborted"))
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
        // The default synthetic-video scenario also needs production priority.
        let _streaming_priority = video_load.then(crate::media::StreamingPriorityGuard::acquire);
        let mut guard = ScenarioGuard::new()?;
        guard.window = Some(BenchmarkWindow::start()?);
        let window = guard.window.as_ref().unwrap();
        unsafe {
            ClipCursor(Some(&window.clip))?;
            guard.clip_cursor = true;
            anyhow::ensure!(
                SetCursorPos(window.center.x, window.center.y) != 0,
                "cannot center cursor in benchmark window"
            );
        }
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
        let media_host = host;
        let input_port = std::env::var("NANOCTL_INPUT_BENCH_INPUT_PORT")
            .ok()
            .map(|port| port.parse::<u16>())
            .transpose()?;
        let host =
            super::udp_load::connect(&client, media_host, input_port, session_token(session))
                .await?;

        let stop = Arc::new(AtomicBool::new(false));
        let traffic = Arc::new(super::udp_load::Traffic::default());
        let drain = spawn_udp_drain(
            client.clone(),
            stop.clone(),
            Some((media_host, session_token(session), traffic.clone())),
        );
        let video = video_load.then(|| {
            spawn_gaming_video_load(session.test_sink.clone(), stop.clone(), traffic.clone())
        });
        let mut video_delivery = std::collections::BTreeMap::new();

        // Background mouse motion is part of the gaming workload: discrete WASD and
        // click events must not queue behind a 120 Hz aim stream.
        let motion_client = client.clone();
        let motion_stop = stop.clone();
        let motion_pause = Arc::new(AtomicBool::new(false));
        let motion_paused = motion_pause.clone();
        let token = session_token(session);
        let absolute_motion = std::env::var_os("NANOCTL_INPUT_BENCH_ABSOLUTE_MOTION").is_some();
        let motion = tokio::spawn(async move {
            let mut index = 0_u32;
            while !motion_stop.load(AtomicOrdering::Acquire) {
                let phase = f64::from(index) * 0.06;
                let x = 0.5 + phase.sin() * 0.2;
                let y = 0.5 + phase.cos() * 0.2;
                let dx = (-phase.sin() * 18.0).round() as i16;
                let dy = (phase.cos() * 18.0).round() as i16;
                if !motion_paused.load(AtomicOrdering::Acquire) {
                    let payload = if absolute_motion {
                        encode_absolute_move(x, y)
                    } else {
                        encode_relative_move(dx, dy)
                    };
                    let packet = encode_packet(PacketKind::Input, 0, token, &payload);
                    let _ = motion_client.send_to(&packet, host).await;
                    index = index.wrapping_add(1);
                }
                tokio::time::sleep(Duration::from_micros(8_333)).await;
            }
        });

        let gamepad_reports = std::env::var_os("NANOCTL_INPUT_BENCH_GAMEPAD").map(|_| {
            std::env::var_os("NANOCTL_DEV_GAMEPAD_REPORTS")
                .map(std::path::PathBuf::from)
                .expect("NANOCTL_INPUT_BENCH_GAMEPAD requires NANOCTL_DEV_GAMEPAD_REPORTS")
        });
        if let Some(path) = &gamepad_reports {
            workload::fresh_gamepad_log(path)?;
        }
        let gamepad_sends = Arc::new(workload::Sends::default());
        if gamepad_reports.is_some() {
            let sends = gamepad_sends.clone();
            let gamepad_client = client.clone();
            let gamepad_stop = stop.clone();
            let gamepad_host = host;
            let gamepad_token = token;
            let gamepad = tokio::spawn(async move {
                let mut sequence = 0_u8;
                let mut phase = 0.0_f64;
                let mut first = true;
                while !gamepad_stop.load(AtomicOrdering::Acquire) {
                    phase += 0.06;
                    // Stay away from zero because sparse reports omit unchanged
                    // zero-valued fields by wire-format design.
                    let lx = (14_000.0 + phase.sin() * 10_000.0).round() as i16;
                    let ly = (14_000.0 + phase.cos() * 10_000.0).round() as i16;
                    let payload = if first {
                        encode_gamepad_full(sequence, lx, ly)
                    } else {
                        encode_gamepad_sparse_axes(sequence, lx, ly)
                    };
                    first = false;
                    sequence = sequence.wrapping_add(1);
                    let packet = encode_packet(PacketKind::Input, 0, gamepad_token, &payload);
                    sends.record(gamepad_client.send_to(&packet, gamepad_host).await.is_ok());
                    tokio::time::sleep(Duration::from_micros(8_333)).await;
                }
            });
            guard.tasks.push(gamepad);
        }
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
        // Absolute probes target the whole primary display. Re-clip and recenter
        // before the pointer-lock motion stream and click measurements resume.
        unsafe { ClipCursor(None)? };
        let before_video = traffic.snapshot();
        let pointer = measure_pointer_udp(&observer, &client, host, token, 96).await;
        if video_load {
            video_delivery.insert("pointer", traffic.finish(before_video)?);
        }
        let window = guard.window.as_ref().unwrap();
        unsafe {
            ClipCursor(Some(&window.clip))?;
            SetCursorPos(window.center.x, window.center.y);
        }
        // These are isolated relative-delivery probes. Aim remains paused;
        // synthetic video continues when enabled. Unique deltas reject queued
        // aim and absolute input without treating a sleep as a queue barrier.
        let before_video = traffic.snapshot();
        let relative_raw = measure_relative_raw_input(&observer, &client, host, token, 96).await?;
        if video_load {
            video_delivery.insert("relative", traffic.finish(before_video)?);
        }
        motion_pause.store(false, AtomicOrdering::Release);
        // Measure game-mode scroll at the active aim rate. The direct form is
        // the pre-change fire-and-forget datagram; the sequenced form isolates
        // the speculative copy now used for critical weapon-cycle input.
        let mut gamepad_phases = std::collections::BTreeMap::new();
        let gamepad_start = gamepad_reports
            .as_ref()
            .map(std::fs::read_to_string)
            .transpose()?;
        let sends_start = gamepad_sends.snapshot();
        let phase_started = Instant::now();
        let before_video = traffic.snapshot();
        let (wheel, sequenced_wheel) =
            measure_wheel_udp_interleaved(&observer, &client, host, token, 64).await?;
        if video_load {
            video_delivery.insert("wheel_udp", traffic.finish(before_video)?);
        }
        let phase_elapsed = phase_started.elapsed();
        let sends_end = gamepad_sends.snapshot();
        if let (Some(path), Some(start)) = (&gamepad_reports, &gamepad_start) {
            gamepad_phases.insert(
                "wheel_udp".into(),
                workload::Phase::measured(
                    sends_start,
                    sends_end,
                    workload::gamepad_since(path, start)?,
                    phase_elapsed,
                    120.0,
                ),
            );
        }
        let keys = [
            (VK_W, "KeyW", "w"),
            (VK_A, "KeyA", "a"),
            (VK_S, "KeyS", "s"),
            (VK_D, "KeyD", "d"),
        ];
        let mut key_downs = Measurements::default();
        let mut key_ups = Measurements::default();
        let gamepad_start = gamepad_reports
            .as_ref()
            .map(std::fs::read_to_string)
            .transpose()?;
        let sends_start = gamepad_sends.snapshot();
        let phase_started = Instant::now();
        let before_video = traffic.snapshot();
        for index in 0..48 {
            let (vk, code, key) = keys[index % keys.len()];
            let (down, up) = measure_key(&observer, session, code, key, vk).await?;
            key_downs.record(Some(down));
            key_ups.record(Some(up));
        }
        if video_load {
            video_delivery.insert("keys", traffic.finish(before_video)?);
        }
        if let (Some(path), Some(start)) = (&gamepad_reports, &gamepad_start) {
            gamepad_phases.insert(
                "keys".into(),
                workload::Phase::measured(
                    sends_start,
                    gamepad_sends.snapshot(),
                    workload::gamepad_since(path, start)?,
                    phase_started.elapsed(),
                    120.0,
                ),
            );
        }
        let gamepad_start = gamepad_reports
            .as_ref()
            .map(std::fs::read_to_string)
            .transpose()?;
        let sends_start = gamepad_sends.snapshot();
        let phase_started = Instant::now();
        let before_video = traffic.snapshot();
        let mut mouse_downs = Measurements::default();
        let mut mouse_ups = Measurements::default();
        for _ in 0..32 {
            let (down, up) = measure_click(&observer, session, true).await?;
            mouse_downs.record(Some(down));
            mouse_ups.record(Some(up));
        }
        if video_load {
            video_delivery.insert("clicks", traffic.finish(before_video)?);
        }
        if let (Some(path), Some(start)) = (&gamepad_reports, &gamepad_start) {
            gamepad_phases.insert(
                "clicks".into(),
                workload::Phase::measured(
                    sends_start,
                    gamepad_sends.snapshot(),
                    workload::gamepad_since(path, start)?,
                    phase_started.elapsed(),
                    120.0,
                ),
            );
        }
        let gamepad_start = gamepad_reports
            .as_ref()
            .map(std::fs::read_to_string)
            .transpose()?;
        let sends_start = gamepad_sends.snapshot();
        let phase_started = Instant::now();
        let before_video = traffic.snapshot();
        let mut wheels = Measurements::default();
        // Keep the measured window long enough to observe the concurrent load.
        let mut wheel_tick = tokio::time::interval(Duration::from_secs_f64(1.0 / 60.0));
        wheel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        for index in 0..32 {
            wheel_tick.tick().await;
            wheels.record(Some(
                measure_wheel(&observer, &client, host, token, index).await?,
            ));
        }

        if video_load {
            video_delivery.insert("wheels", traffic.finish(before_video)?);
        }
        if let (Some(path), Some(start)) = (&gamepad_reports, &gamepad_start) {
            gamepad_phases.insert(
                "wheels".into(),
                workload::Phase::measured(
                    sends_start,
                    gamepad_sends.snapshot(),
                    workload::gamepad_since(path, start)?,
                    phase_started.elapsed(),
                    120.0,
                ),
            );
        }
        stop.store(true, AtomicOrdering::Release);
        guard.stop().await?;
        let gamepad_report_count = gamepad_phases.values().map(|phase| phase.applied).sum();
        anyhow::ensure!(
            gamepad_phases.values().all(|phase| phase.complete),
            "gamepad load incomplete during measured phases: {gamepad_phases:?}"
        );

        for (name, measurements) in [
            ("pointer_udp", &pointer),
            ("isolated_relative_raw_input_udp", &relative_raw),
            ("wheel_udp", &wheel),
            ("sequenced_wheel_udp", &sequenced_wheel),
            ("key_down_host_queue", &key_downs),
            ("key_up_host_queue", &key_ups),
            ("mouse_down_host_queue", &mouse_downs),
            ("mouse_up_host_queue", &mouse_ups),
            ("wheel_host_queue", &wheels),
        ] {
            summaries.insert(format!("{label}.{name}"), measurements.summary()?);
        }

        scenarios.insert(
            label.to_owned(),
            ScenarioReport {
                video_delivery,
                pointer_udp_ms: pointer
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
                isolated_relative_raw_input_udp_ms: relative_raw
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
                wheel_udp_ms: wheel
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
                sequenced_wheel_udp_ms: sequenced_wheel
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
                wheel_host_queue_ms: wheels
                    .samples
                    .iter()
                    .map(|d| d.as_secs_f64() * 1_000.0)
                    .collect(),
                gamepad_reports: gamepad_report_count,
                gamepad_phases,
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
        let cancelled = async {
            let path = std::env::var_os("NANOCTL_INPUT_BENCH_CANCEL");
            loop {
                if path
                    .as_ref()
                    .is_some_and(|path| std::path::Path::new(path).exists())
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::select! {
            _ = cancelled => panic!("input benchmark cancelled by cleanup owner"),
            _ = async {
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
            } => {}
        }
        let report = BenchmarkReport {
            schema_version: 4,
            workload: "WASD taps and left clicks during 120 Hz circular aim; isolated absolute and correlated relative UDP motion with aim paused",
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
