//! Windows-only, opt-in marker benchmark. The CLI owns the window and report.
//! The live agent never opens a listener or runs a second capture session.
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeMap,
    io::Write,
    path::PathBuf,
    ptr::null_mut,
    sync::atomic::{AtomicU32, AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::*, Graphics::Gdi::*, System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
    },
    core::w,
};

const CLASS: *const u16 = w!("NanoctlGamingMarkerV1");
const RUN: *const u16 = w!("NanoctlGamingRun");
const INPUT: u32 = WM_APP + 1;
const RESULT: u32 = WM_APP + 2;
const ENCODE: u32 = WM_APP + 3;
const SEND: u32 = WM_APP + 4;
const ARRIVAL: u32 = WM_APP + 6;
const READY: u32 = WM_APP + 5;
static WORD: AtomicU32 = AtomicU32::new(0);

#[derive(Default)]
pub(crate) struct Probe {
    window: AtomicUsize,
    run: AtomicU32,
    session: std::sync::OnceLock<u64>,
}

impl Probe {
    // Only the updated viewer sets this flag. The normal RTT echo stays intact.
    fn ping(&self, flags: u8, data: &[u8]) -> Option<u16> {
        if flags == 0xb0 && data.len() == 8 {
            let hwnd = unsafe { FindWindowW(CLASS, std::ptr::null()) };
            let run = if hwnd.is_null() {
                0
            } else {
                unsafe { GetPropW(hwnd, RUN) as usize as u16 }
            };
            self.window.store(hwnd as usize, Ordering::Relaxed);
            self.run.store(run.into(), Ordering::Release);
            if run != 0 {
                // Never use the UDP token as an identifier outside the agent.
                let session = self
                    .session
                    .get_or_init(|| uuid::Uuid::new_v4().as_u128() as u64);
                self.post(READY, 0, *session);
                return Some(run);
            }
        }
        None
    }

    pub fn reply<'a>(&self, flags: u8, data: &'a [u8]) -> Option<(u8, std::borrow::Cow<'a, [u8]>)> {
        if flags == 0xb1 {
            self.result(data);
            return None;
        }
        if let Some(run) = self.ping(flags, data) {
            let mut reply = Vec::with_capacity(10);
            reply.extend_from_slice(data);
            reply.extend_from_slice(&run.to_le_bytes());
            return Some((0xb0, reply.into()));
        }
        Some((0, data.into()))
    }

    fn result(&self, data: &[u8]) {
        // Run, sample, video sequence and six cumulative times in 100 µs ticks.
        if let Ok(bytes) = <&[u8; 19]>::try_from(data)
            && u32::from(u16::from_le_bytes([bytes[0], bytes[1]]))
                == self.run.load(Ordering::Acquire)
        {
            let seq = u32::from_le_bytes(bytes[3..7].try_into().unwrap());
            self.post(
                ARRIVAL,
                u64::from(bytes[2]),
                u32::from_le_bytes(bytes[7..11].try_into().unwrap()).into(),
            );
            self.post(
                RESULT,
                (u64::from(seq) << 8) | u64::from(bytes[2]),
                u64::from_le_bytes(bytes[11..].try_into().unwrap()),
            );
        }
    }

    pub fn input(&self, id: u8) {
        if id != 0 {
            self.post(INPUT, id.into(), 0);
        }
    }

    #[cfg(feature = "media")]
    pub fn encode(&self, frame: u32, age: Duration, encode: Duration) {
        if self.run.load(Ordering::Relaxed) == 0 {
            return;
        }
        self.post(ENCODE, frame.into(), pack(micros(age), micros(encode)));
    }

    #[cfg(feature = "media")]
    pub fn sent(&self, frame: u32, seq: u32, elapsed: Duration) {
        if self.run.load(Ordering::Relaxed) == 0 {
            return;
        }
        self.post(SEND, seq.into(), pack(frame, micros(elapsed)));
    }

    fn post(&self, event: u32, key: u64, value: u64) {
        let run = self.run.load(Ordering::Acquire);
        if run == 0 {
            return;
        }
        let hwnd = self.window.load(Ordering::Relaxed) as HWND;
        // A terminated CLI may have left a stale window handle.
        if !hwnd.is_null() && unsafe { GetPropW(hwnd, RUN) as usize } == run as usize {
            unsafe {
                PostMessageW(
                    hwnd,
                    event,
                    ((u64::from(run) << 40) | key) as usize,
                    value as isize,
                );
            }
        }
    }
}

#[cfg(feature = "media")]
fn micros(d: Duration) -> u32 {
    d.as_micros().min(u32::MAX as u128) as u32
}
#[cfg(feature = "media")]
fn pack(a: u32, b: u32) -> u64 {
    (u64::from(a) << 32) | u64::from(b)
}

// The high 16 bits identify this run. The next eight identify a real input.
// A checksum and contrast threshold reject unmarked or damaged frames.
fn word(run: u16, id: u8) -> u32 {
    (u32::from(run) << 16)
        | (u32::from(id) << 8)
        | u32::from((run >> 8) as u8 ^ run as u8 ^ id ^ 0xa5)
}

unsafe extern "system" fn marker(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_NCHITTEST => HTTRANSPARENT as LRESULT,
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                let mut r = RECT::default();
                GetClientRect(hwnd, &mut r);
                let width = r.right;
                let bits = WORD.load(Ordering::Relaxed);
                for i in 0..32 {
                    r.left = i * width / 32;
                    r.right = (i + 1) * width / 32;
                    let brush = if bits & (1 << (31 - i)) == 0 {
                        BLACK_BRUSH
                    } else {
                        WHITE_BRUSH
                    };
                    FillRect(dc, &r, GetStockObject(brush));
                }
                EndPaint(hwnd, &paint);
                0
            }
            WM_CLOSE => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

struct Overlay(HWND);
impl Overlay {
    fn paint(&self, bits: u32) {
        WORD.store(bits, Ordering::Relaxed);
        unsafe {
            InvalidateRect(self.0, std::ptr::null(), 0);
            UpdateWindow(self.0);
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            RemovePropW(self.0, RUN);
            DestroyWindow(self.0);
        }
    }
}

fn overlay(run: u16) -> Result<Overlay> {
    unsafe {
        ensure!(
            FindWindowW(CLASS, std::ptr::null()).is_null(),
            "A gaming benchmark is already running."
        );
        let instance = GetModuleHandleW(std::ptr::null());
        let class = WNDCLASSW {
            lpfnWndProc: Some(marker),
            hInstance: instance,
            lpszClassName: CLASS,
            ..Default::default()
        };
        ensure!(
            RegisterClassW(&class) != 0,
            "Cannot register benchmark window"
        );
        WORD.store(word(run, 0), Ordering::Relaxed);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            CLASS,
            CLASS,
            WS_POPUP,
            0,
            0,
            GetSystemMetrics(SM_CXSCREEN) / 4,
            GetSystemMetrics(SM_CYSCREEN) / 32,
            null_mut(),
            null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        let window = Overlay(hwnd);
        ensure!(
            SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) != 0
                && SetPropW(hwnd, RUN, run as usize as HANDLE) != 0
                && SetTimer(hwnd, 1, 100, None) != 0,
            "Cannot start benchmark marker"
        );
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Ok(window)
    }
}

#[derive(Default)]
struct Trace {
    inputs: BTreeMap<u8, u64>,
    arrivals: BTreeMap<u8, [u16; 2]>,
    reports: BTreeMap<u8, (u32, [u16; 6])>,
    encoded: BTreeMap<u32, (u32, u32)>,
    sent: BTreeMap<u32, (u32, u32)>,
}

impl Trace {
    fn record(&mut self, msg: &MSG, run: u16, elapsed: Duration, paint: impl FnOnce(u32)) {
        let key = msg.wParam as u64;
        if key >> 40 != u64::from(run) {
            return;
        }
        let id = key as u8;
        let data = msg.lParam as u64;
        let pair = ((data >> 32) as u32, data as u32);
        match msg.message {
            INPUT if id != 0 && !self.inputs.contains_key(&id) => {
                self.inputs.insert(id, elapsed.as_millis() as u64);
                paint(word(run, id));
            }
            ARRIVAL if self.inputs.contains_key(&id) => {
                self.arrivals.insert(id, [data as u16, (data >> 16) as u16]);
            }
            RESULT => {
                let Some([first, complete]) = self.arrivals.remove(&id) else {
                    return;
                };
                let times = [
                    first,
                    complete,
                    data as u16,
                    (data >> 16) as u16,
                    (data >> 32) as u16,
                    (data >> 48) as u16,
                ];
                if times.is_sorted() && times[5] > 0 && times[5] <= 5000 {
                    self.reports.entry(id).or_insert(((key >> 8) as u32, times));
                }
            }
            ENCODE => {
                self.encoded.insert(key as u32, pair);
            }
            SEND => {
                self.sent.insert(key as u32, pair);
            }
            _ => {}
        }
    }

    fn rows(&self) -> Vec<serde_json::Value> {
        self.inputs
            .iter()
            .map(|(id, at)| {
                let report = self.reports.get(id);
                let sent = report.and_then(|(seq, _)| self.sent.get(seq));
                let encoded = sent.and_then(|(frame, _)| self.encoded.get(frame));
                serde_json::json!({
                    "id": id, "at": at, "seq": report.map(|r| r.0),
                    "ticks": report.map(|r| r.1), "ageUs": encoded.map(|e| e.0),
                    "encodeUs": encoded.map(|e| e.1), "sendUs": sent.map(|s| s.1)
                })
            })
            .collect()
    }
}

pub fn run(seconds: u64, game: Option<String>, output: Option<PathBuf>) -> Result<()> {
    ensure!(usize::BITS == 64, "Use a 64-bit Windows host.");
    let run = (uuid::Uuid::new_v4().as_u128() as u16).max(1);
    let output = output.unwrap_or_else(|| PathBuf::from(format!("nanoctl-gaming-{run:04x}.html")));
    ensure!(!output.exists(), "{} already exists", output.display());
    let temp = tempfile::tempdir()?;
    let csv = temp.path().join("game.csv");
    let mut present = None;
    let window = overlay(run)?;
    let mut trace = Trace::default();
    let waiting = Instant::now();
    let duration = Duration::from_secs(seconds);
    let mut start: Option<Instant> = None;
    let mut session = None;
    let mut mixed = false;
    let mut finished = false;
    println!(
        "Waiting up to 60 seconds for an iPhone viewer. Stream the primary display and use the phone controls or a paired controller."
    );
    loop {
        let mut msg = MSG::default();
        let status = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if status < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if status == 0 {
            break;
        }
        if msg.hwnd == window.0 && msg.message == READY && msg.wParam as u64 >> 40 == u64::from(run)
        {
            if let Some(first) = session {
                if first != msg.lParam {
                    mixed = true;
                    break;
                }
                continue;
            }
            session = Some(msg.lParam);
            if let Some(name) = &game {
                ensure!(
                    name.to_ascii_lowercase().ends_with(".exe") && !name.starts_with('-'),
                    "Specify the game executable name, such as Game.exe."
                );
                present = Some(
                    std::process::Command::new("PresentMon.exe")
                        .args([
                            "--process_name",
                            name,
                            "--v1_metrics",
                            "--timed",
                            &seconds.to_string(),
                            "--terminate_after_timed",
                            "--output_file",
                        ])
                        .arg(&csv)
                        .spawn()
                        .context("Install PresentMon.exe on PATH or omit --game")?,
                );
            }
            start = Some(Instant::now());
            println!(
                "Recording for {seconds} seconds. Keep the striped marker visible in the top left."
            );
        }
        if let Some(start) = start {
            let elapsed = start.elapsed();
            if elapsed >= duration + Duration::from_millis(600) {
                finished = true;
                break;
            }
            if msg.hwnd == window.0
                && (elapsed < duration || matches!(msg.message, ARRIVAL | RESULT))
            {
                trace.record(&msg, run, elapsed, |bits| window.paint(bits));
            }
        } else if waiting.elapsed() > Duration::from_secs(60) {
            bail!(
                "No compatible viewer connected. Update the running agent and iPhone app and connect over UDP."
            );
        }
        unsafe {
            DispatchMessageW(&msg);
        }
    }
    drop(window);
    let mut game_csv = None;
    if let Some(mut child) = present {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait()? {
                if status.success()
                    && std::fs::metadata(&csv).is_ok_and(|m| m.len() <= 32 * 1024 * 1024)
                {
                    game_csv = std::fs::read_to_string(&csv).ok();
                }
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    ensure!(
        !mixed,
        "Viewer session changed. Run again with one connected viewer."
    );
    ensure!(
        finished,
        "Benchmark interrupted. Run it again for a full recording."
    );
    let missing = game.is_some() && game_csv.as_ref().is_none_or(|v| v.lines().count() < 2);
    let video: Vec<_> = trace
        .sent
        .iter()
        .map(|(seq, (frame, send))| {
            let encoded = trace.encoded.get(frame);
            (seq, encoded.map(|e| e.0), encoded.map(|e| e.1), send)
        })
        .collect();
    let data = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"), "labs": crate::labs::active(), "seconds": seconds,
        "game": game, "csv": game_csv, "frames": video.len(), "samples": trace.rows(),
        "videoColumns": ["seq", "captureToEncodeUs", "encodeUs", "sendUs"],
        "video": video
    });
    // A process name or CSV cell must never close the embedded JSON element.
    let html =
        include_str!("gaming.html").replace("__TRACE__", &data.to_string().replace('<', "\\u003c"));
    let mut file = tempfile::NamedTempFile::new_in(
        output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new(".")),
    )?;
    file.write_all(html.as_bytes())?;
    file.persist_noclobber(&output)?;
    println!(
        "{} of {} markers presented. Open {}",
        trace.reports.len(),
        trace.inputs.len(),
        output.display()
    );
    ensure!(
        !trace.inputs.is_empty(),
        "No input arrived from the iPhone. Keep moving or tapping on the iPhone while the game runs."
    );
    ensure!(
        !trace.reports.is_empty(),
        "The iPhone sent input but did not find the marker in the video. Use borderless mode on the primary display and update the iPhone app. If it still fails, look for bench.marker_missed in the iPhone log."
    );
    ensure!(
        !missing,
        "PresentMon did not record game frames. Check the process name and permissions."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_and_waterfall_match_the_viewer_wire_format() {
        // 0x1234, input 7. The same vector is painted into NV12 in the iOS tests.
        assert_eq!(word(0x1234, 7), 0x12340784);
        let mut trace = Trace::default();

        let mut deliver = |event, key: u64, data: u64| {
            let msg = MSG {
                message: event,
                wParam: ((0x1234_u64 << 40) | key) as usize,
                lParam: data as isize,
                ..Default::default()
            };
            trace.record(&msg, 0x1234, Duration::from_millis(850), |bits| {
                assert_eq!(bits, 0x12340784)
            });
        };
        // Input 7 appeared in UDP frame 99, produced by encode attempt 112.
        deliver(INPUT, 7, 0);
        deliver(ENCODE, 112, (4200 << 32) | 2700);
        deliver(SEND, 99, (112 << 32) | 850);
        deliver(ARRIVAL, 7, 120 | (150 << 16));
        deliver(
            RESULT,
            (99 << 8) | 7,
            153 | (194 << 16) | (201 << 32) | (270 << 48),
        );
        let rows = trace.rows();
        assert_eq!(
            rows[0]["ticks"],
            serde_json::json!([120, 150, 153, 194, 201, 270])
        );
        assert_eq!(rows[0]["encodeUs"], 2700);
        assert_eq!(rows[0]["sendUs"], 850);
    }
}
