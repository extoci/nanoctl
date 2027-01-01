//! One connection to another computer: finds its port, runs the shared session code and hands
//! every decoded picture straight to the window.
#[cfg(target_os = "macos")]
use crate::at_once::{Plan, REPORT_EVERY};
use crate::{at_once::AtOnce, helper, recorder};
use rune::{NativeSurface, Waker, native_surface::FrameTiming};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

pub fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Runtime::new().unwrap())
}

#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
#[derive(Debug)]
pub enum Update {
    Cursor(Option<[f32; 2]>, Option<crate::protocol::CursorImage>),
    ActiveCodec(&'static str),
    EncoderNotice(Option<&'static str>),
    /// The other computer answered and says what it is.
    Host {
        os: String,
        /// Its screens, as id and name.
        displays: Vec<(String, String)>,
        sound: bool,
        /// Whether its clipboard takes pictures too.
        images: bool,
        /// Whether it can log everything while connected.
        records: bool,
        /// Whether it can ignore the limits while it does.
        bypasses: bool,
        /// Whether it takes a mouse's back and forward buttons.
        side_buttons: bool,
        /// Whether the other computer has the AV2 Lab on and this one can decode it.
        av2: bool,
        /// Whether it hands out what it recorded.
        shares: bool,
    },
    /// Where the other computer can play its sound, as id and name, and the one it uses.
    Outputs(Vec<(String, String)>, Option<String>),
    Log(Log),
    /// A picture arrived after a connect or a dropout.
    Showing,
    /// The connection dropped and is being retried.
    Dropped(String),
    /// It is over.
    Ended(String),
    Clipboard(String),
    /// It copied a picture, which the helper has to fetch.
    ClipboardImage,
    Stats(String),
    Timing(String),
}

/// How far "log everything" has come.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Log {
    #[default]
    Off,
    Starting,
    On,
    Saving,
    Saved,
    Failed,
}

/// What the user picked. It is sent again after every reconnect.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Choices {
    pub sound: bool,
    /// Whether text copied on the other computer lands on this one's clipboard.
    pub copy_back: bool,
    pub show_stats: bool,
    /// Whether a desktop opens full screen.
    pub full_screen: bool,
    /// Whether the left Ctrl key is Command on a Mac.
    pub ctrl_is_cmd: bool,
    pub cmd_is_ctrl: bool,
    /// In percent.
    pub pointer_speed: u32,
    pub scroll_speed: u32,
    /// The kind of controller each slot pretends to be. 0 lets the other computer decide.
    pub pads: [u8; 4],
    /// Remembered for each computer on its own.
    #[serde(skip)]
    pub picture: Picture,
    #[serde(skip)]
    pub display: Option<String>,
    /// `Some(None)` is the other computer's own default.
    #[serde(skip)]
    pub output: Option<Option<String>>,
    #[serde(skip)]
    pub log: bool,
}

impl Default for Choices {
    fn default() -> Self {
        Self {
            sound: true,
            copy_back: false,
            show_stats: false,
            full_screen: false,
            ctrl_is_cmd: true,
            cmd_is_ctrl: true,
            pointer_speed: 100,
            scroll_speed: 100,
            pads: [0; 4],
            picture: Picture::default(),
            display: None,
            output: None,
            log: false,
        }
    }
}

/// Per-computer limits. The current window size stays local to this session.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Picture {
    pub fps: Option<u32>,
    #[serde(skip)]
    pub display_fps: Option<u32>,
    pub kbps: Option<u32>,
    pub codec: Option<String>,
    pub resolution: Option<(u32, u32)>,
    pub full_resolution: bool,
    #[serde(skip)]
    pub viewport: Option<(u32, u32)>,
    /// Ask for everything the other computer can do, whatever this screen shows. Only for
    /// stress tests, so it ends with the recording.
    #[serde(skip)]
    pub unlimited: bool,
}

pub const PRESETS: [(&str, &str, Option<u32>); 2] = [
    ("Quality", "Match display", None),
    ("Balanced", "Up to 60 fps", Some(60)),
];

/// Convert view points to even video dimensions. Ignore minimized windows.
pub fn viewport(w: f32, h: f32, scale: f32) -> Option<(u32, u32)> {
    let even = |points: f32| ((points * scale * 0.5).ceil() as u32).saturating_mul(2);
    let (w, h) = (even(w), even(h));
    (w >= 320 && h >= 240).then_some((w, h))
}

impl Picture {
    pub fn frame_limit(&self) -> Option<u32> {
        self.fps.or(self.display_fps)
    }

    pub fn dimensions(&self) -> Option<(u32, u32)> {
        if self.full_resolution {
            None
        } else {
            self.resolution.or(self.viewport)
        }
    }

    #[cfg(any(target_os = "macos", windows, test))]
    fn quality(&self) -> Vec<u8> {
        let (width, height) = self.dimensions().unzip();
        crate::protocol::encode_quality(
            self.frame_limit(),
            self.kbps,
            width,
            height,
            self.unlimited,
        )
    }

    pub fn preset(&self) -> &'static str {
        if self.full_resolution || self.resolution.is_some() || self.kbps.is_some() {
            return "Custom";
        }
        PRESETS
            .iter()
            .find(|(_, _, fps)| *fps == self.fps)
            .map_or("Custom", |(name, ..)| name)
    }
}

/// A controller plugged into this computer.
pub struct Pad {
    pub slot: usize,
    pub name: String,
    pub battery: Option<u8>,
    pub charging: bool,
}

pub fn pads() -> Vec<Pad> {
    #[cfg(any(target_os = "macos", windows))]
    return crate::gamepad::pads()
        .into_iter()
        .enumerate()
        .filter_map(|(slot, pad)| {
            pad.map(|pad| Pad {
                slot,
                name: pad.name,
                battery: pad.battery,
                charging: pad.charging,
            })
        })
        .collect();
    #[cfg(not(any(target_os = "macos", windows)))]
    vec![Pad {
        slot: 0,
        name: "DualSense Wireless Controller".into(),
        battery: Some(80),
        charging: false,
    }]
}

/// Time from decoder input to the render completion callback, excluding display scanout.
#[derive(Default)]
struct Here {
    pushed: Mutex<VecDeque<Pushed>>,
    committed: AtomicU64,
    draws: Mutex<Draws>,
    /// How long each new picture waited for the screen, in microseconds.
    waits: Mutex<Vec<u32>>,
    /// How long pictures took from arriving to being on the screen, in microseconds.
    to_screen: Mutex<Vec<u32>>,
    /// How many pictures the window still has to report on.
    reports: AtomicU64,
    /// Decides when to draw, while that Lab is on.
    at_once: Mutex<Option<AtOnce>>,
}

#[derive(Clone, Copy)]
struct Pushed {
    id: u64,
    seq: u32,
    arrived: Instant,
    pushed: Instant,
    drawn: bool,
}

/// How long before a refresh frames should be ready. Enough to absorb normal network jitter.
const READY_AHEAD_US: f64 = 5_000.;

/// How much later the host should send, in microseconds, so that pictures are ready shortly
/// before this screen refreshes. Negative means sooner. `None` when the waits show no steady
/// rhythm to adjust, like a game below the screen's rate.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn frame_shift(waits: &[u32], refresh_hz: u32, drawing: Option<Duration>) -> Option<i64> {
    use std::f64::consts::TAU;
    if waits.len() < 30 || refresh_hz == 0 {
        return None;
    }
    let period = 1e6 / f64::from(refresh_hz);
    // A wait just above zero is next to one just below a full refresh, so average on a circle.
    let (x, y) = waits.iter().fold((0., 0.), |(x, y), &wait| {
        let (sin, cos) = (f64::from(wait) / period * TAU).sin_cos();
        (x + cos, y + sin)
    });
    if x.hypot(y) / (waits.len() as f64) < 0.3 {
        return None;
    }
    let wait = (y.atan2(x) / TAU).rem_euclid(1.) * period;
    let ahead = match drawing {
        // Pictures drawn at once need their drawing to fit in as well.
        Some(drawing) => drawing.as_micros() as f64 + period * 0.15,
        None => READY_AHEAD_US.min(period * 0.3),
    };
    let mut early = wait - ahead;
    if early > period / 2. {
        early -= period;
    }
    // Correct half of it. The next report shows what is left.
    (early.abs() > 500.).then(|| (early / 2.).clamp(-1_500., 1_500.) as i64)
}

struct Draws {
    started: Instant,
    first_ms: Option<u64>,
    last: Option<(u64, Instant)>,
    sum: u64,
    count: u64,
    gaps: VecDeque<u64>,
}

impl Default for Draws {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            first_ms: None,
            last: None,
            sum: 0,
            count: 0,
            gaps: VecDeque::new(),
        }
    }
}

impl Draws {
    // Redraws and late completions are not new pictures.
    fn record(&mut self, id: u64, done: Instant, total_us: u64) -> bool {
        if let Some((previous, at)) = self.last {
            if id <= previous || done < at {
                return false;
            }
            if self.gaps.len() == 240 {
                self.gaps.pop_front();
            }
            self.gaps.push_back((done - at).as_micros() as u64);
        } else {
            if done < self.started {
                return false;
            }
            self.first_ms = Some((done - self.started).as_millis() as u64);
        }
        self.last = Some((id, done));
        self.sum += total_us;
        self.count += 1;
        true
    }

    fn sample(&mut self) -> (Option<u64>, Option<u64>, Option<u64>) {
        let mean = (self.count > 0).then(|| (self.sum / self.count + 500) / 1000);
        self.sum = 0;
        self.count = 0;
        let n = self.gaps.len();
        let p95 = (n >= 20).then(|| {
            let mut gaps = [0; 240];
            for (dst, src) in gaps.iter_mut().zip(&self.gaps) {
                *dst = *src;
            }
            *gaps[..n].select_nth_unstable((95 * n).div_ceil(100) - 1).1
        });
        (mean, self.first_ms, p95)
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Here {
    fn push(&self, id: u64, seq: u32, arrived: Instant) {
        let mut pushed = self.pushed.lock().unwrap();
        if pushed.len() == 64 {
            pushed.pop_front();
        }
        pushed.push_back(Pushed {
            id,
            seq,
            arrived,
            pushed: Instant::now(),
            drawn: false,
        });
    }

    /// Draws the picture `id` that was just pushed.
    #[cfg(target_os = "macos")]
    fn draw(self: &Arc<Self>, id: u64, at_once: bool) {
        // A hidden window draws nothing, so its reports would pile up.
        let report = id.is_multiple_of(REPORT_EVERY) && self.reports.load(Ordering::Relaxed) < 8;
        let shown = report.then(|| {
            self.reports.fetch_add(1, Ordering::Relaxed);
            let here = self.clone();
            move |at: Option<Instant>| {
                here.reports.fetch_sub(1, Ordering::Relaxed);
                if let Some(at) = at {
                    here.shown(id, at);
                }
            }
        });
        crate::draw(at_once, shown);
        recorder::note("video.draw", || json!({"picture": id, "at_once": at_once}));
    }

    /// The window put picture `id` on the screen at `at`, unless a newer one took its place.
    fn shown(&self, id: u64, at: Instant) {
        let found = {
            let pushed = self.pushed.lock().unwrap();
            pushed.iter().find(|p| p.id == id && p.drawn).copied()
        };
        let Some(frame) = found else {
            return;
        };
        let us = |since| at.saturating_duration_since(since).as_micros() as u64;
        let add = |list: &Mutex<Vec<u32>>, us: u64| {
            let mut list = list.lock().unwrap();
            if list.len() < 512 {
                list.push(us as u32);
            }
        };
        let total = us(frame.arrived);
        add(&self.to_screen, total);
        if let Some(rule) = &mut *self.at_once.lock().unwrap() {
            rule.shown(id, at);
            add(&self.waits, us(frame.pushed));
        }
        recorder::note("video.on_screen", || {
            json!({"frame_id": frame.seq, "picture": id, "arrival_to_screen_us": total,
                "decoded_to_screen_us": us(frame.pushed)})
        });
    }

    fn drew(&self, timing: &FrameTiming) {
        let us = |d: Duration| d.as_micros() as u64;
        let found = {
            let mut pushed = self.pushed.lock().unwrap();
            pushed
                .iter_mut()
                .find(|p| p.id == timing.frame_id)
                .map(|p| {
                    p.drawn = true;
                    *p
                })
        };
        let Some(Pushed {
            id,
            seq,
            arrived,
            pushed,
            ..
        }) = found
        else {
            return;
        };
        let Some(done) = timing.completed_at else {
            let repeat = self.committed.fetch_max(id, Ordering::Relaxed) >= id;
            let at_once = {
                let mut rule = self.at_once.lock().unwrap();
                if let Some(rule) = &mut *rule {
                    rule.drew(id, repeat, timing.submitted_at);
                }
                rule.is_some()
            };
            if repeat {
                return;
            }
            let wait = us(timing.submitted_at.saturating_duration_since(pushed));
            if !at_once {
                let mut waits = self.waits.lock().unwrap();
                if waits.len() < 512 {
                    waits.push(wait as u32);
                }
            }
            recorder::note(
                "video.render_commit",
                || json!({"frame_id": seq, "mailbox_latency_us": wait}),
            );
            return;
        };
        let total = us(done.saturating_duration_since(arrived));
        if !self.draws.lock().unwrap().record(id, done, total) {
            return;
        }
        recorder::note("video.render_complete", || {
            json!({"frame_id": seq, "arrival_to_drawn_us": total,
                "present_latency_us": us(done.saturating_duration_since(timing.submitted_at))})
        });
    }
}

#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub struct Stream {
    pub surface: NativeSurface,
    updates: mpsc::Receiver<Update>,
    size: Arc<AtomicU64>,
    link: Arc<OnceLock<Link>>,
    closed: Arc<AtomicBool>,
    choices: Arc<Mutex<Choices>>,
    /// Its https address, once a port has answered.
    base: Arc<OnceLock<String>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        self.task.abort();
        #[cfg(any(target_os = "macos", windows))]
        if let Some(link) = self.link.get() {
            link.disconnect();
        }
        // The other computer keeps recording for a minute after we leave, so our half still fits.
        if let Some(base) = self.base.get().cloned()
            && let Some(recording) = recorder::take()
        {
            std::thread::spawn(move || upload(&base, recording));
        }
    }
}

/// Send this computer's half of a finished recording.
fn upload(base: &str, recording: recorder::Recording) -> bool {
    recording.finish().is_some_and(|(id, files)| {
        let id = id.to_string();
        let files: Vec<_> = files.iter().map(|file| file.to_string_lossy()).collect();
        let mut args = vec!["send-recording", base, &id];
        args.extend(files.iter().map(|file| &**file));
        helper::ask(&args, &[]).is_some()
    })
}

/// Lets the connection talk back to the window from any thread.
#[derive(Clone)]
struct Out {
    updates: mpsc::Sender<Update>,
    wake: Option<Waker>,
}

impl Out {
    fn send(&self, update: Update) {
        let _ = self.updates.send(update);
        if let Some(wake) = &self.wake {
            wake();
        }
    }
}

impl Stream {
    pub fn connect(address: &str, wake: Option<Waker>, choices: Choices) -> Self {
        let surface = NativeSurface::new();
        if let Some(wake) = &wake {
            surface.set_waker(wake.clone());
        }
        let (updates, receiver) = mpsc::channel();
        let size = Arc::<AtomicU64>::default();
        let link = Arc::<OnceLock<Link>>::default();
        let closed = Arc::<AtomicBool>::default();
        let choices = Arc::new(Mutex::new(choices));
        let base = Arc::<OnceLock<String>>::default();
        let here = Arc::<Here>::default();
        surface.set_observer(Arc::new({
            let here = here.clone();
            move |timing| here.drew(&timing)
        }));
        let work = run(
            address.to_owned(),
            Out { updates, wake },
            surface.clone(),
            size.clone(),
            link.clone(),
            closed.clone(),
            choices.clone(),
            base.clone(),
            here,
        );
        #[cfg(any(target_os = "macos", windows))]
        let task = rt().spawn(work);
        // Headless checks run on their own clock, so the stand-in must finish right away.
        #[cfg(not(any(target_os = "macos", windows)))]
        let task = {
            rt().block_on(work);
            rt().spawn(async {})
        };
        Self {
            surface,
            updates: receiver,
            size,
            link,
            closed,
            choices,
            base,
            task,
        }
    }

    pub fn next(&self) -> Option<Update> {
        self.updates.try_recv().ok()
    }

    /// Size of the picture on screen, once there is one.
    pub fn size(&self) -> Option<(f32, f32)> {
        let size = self.size.load(Ordering::Relaxed);
        (size != 0).then_some(((size >> 32) as f32, size as u32 as f32))
    }

    pub fn send(&self, input: &[u8]) {
        #[cfg(any(target_os = "macos", windows))]
        if let Some(link) = self.link.get() {
            link.send_input_slice(input);
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        let _ = input;
    }

    pub fn choose(&self, choices: Choices) {
        let old = std::mem::replace(&mut *self.choices.lock().unwrap(), choices.clone());
        #[cfg(any(target_os = "macos", windows))]
        if let Some(link) = self.link.get() {
            apply(link, &choices, Some(&old));
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        drop(old);
    }

    /// The https address, to ask for a report.
    pub fn base(&self) -> Option<String> {
        self.base.get().cloned()
    }

    pub fn send_clipboard(&self, text: String) {
        #[cfg(any(target_os = "macos", windows))]
        if let Some(link) = self.link.get() {
            link.send_clipboard(text);
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        drop(text);
    }

    #[cfg(any(target_os = "macos", windows))]
    pub fn link(&self) -> Option<&Link> {
        self.link.get()
    }
}

#[cfg(any(target_os = "macos", windows))]
type Link = crate::session::SessionHandle;
#[cfg(not(any(target_os = "macos", windows)))]
type Link = ();

#[cfg(any(target_os = "macos", windows))]
fn apply(link: &Link, new: &Choices, old: Option<&Choices>) {
    use crate::protocol::{encode_audio, encode_display};
    // After a reconnect everything is sent. Later only what changed.
    let changed = |same: fn(&Choices, &Choices) -> bool| old.is_none_or(|old| !same(new, old));
    crate::pointer_lock::SPEED.store(new.pointer_speed, Ordering::Relaxed);
    for (slot, kind) in crate::gamepad::EMULATION.iter().zip(new.pads) {
        slot.store(kind, Ordering::Relaxed);
    }
    if changed(|a, b| a.sound == b.sound) {
        link.send_input_slice(&encode_audio(new.sound));
    }
    if changed(|a, b| a.picture == b.picture) {
        let quality = new.picture.quality();
        link.send_control(String::from_utf8(quality).unwrap_or_default());
    }
    if changed(|a, b| a.display == b.display)
        && let Some(bytes) = new.display.as_deref().and_then(encode_display)
    {
        link.send_input_slice(&bytes);
    }
    if changed(|a, b| a.output == b.output)
        && let Some(output) = &new.output
    {
        link.choose_audio_output(output.clone());
    }
    if old.is_some_and(|old| old.log != new.log) {
        link.send_recording(Some(new.log));
    }
}

/// How long to keep knocking. A computer that just woke up needs a while to answer.
#[cfg(any(target_os = "macos", windows, test))]
const KNOCK: Duration = Duration::from_secs(20);

/// Probe the same endpoint we will use for signaling, including custom ports.
#[cfg(any(target_os = "macos", windows, test))]
async fn reachable(address: &str) -> Result<crate::protocol::Endpoint, String> {
    use tokio::net::{TcpStream, lookup_host};
    let endpoint = crate::protocol::Endpoint::parse(address, false).map_err(|e| e.to_string())?;
    let host = endpoint
        .base
        .host_str()
        .ok_or("Missing host")?
        .trim_matches(['[', ']'])
        .to_owned();
    let port = endpoint
        .base
        .port_or_known_default()
        .ok_or("Missing port")?;
    let deadline = tokio::time::Instant::now() + KNOCK;
    let mut failure = "dns: lookup timed out".to_string();
    while tokio::time::Instant::now() < deadline {
        let attempt = deadline.min(tokio::time::Instant::now() + Duration::from_secs(5));
        let addresses = tokio::time::timeout_at(attempt, lookup_host((host.as_str(), port))).await;
        failure = match addresses {
            Ok(Ok(addrs)) => {
                let addresses: Vec<_> = addrs.collect();
                if addresses.is_empty() {
                    "dns: no addresses".into()
                } else {
                    match tokio::time::timeout_at(attempt, TcpStream::connect(&addresses[..])).await
                    {
                        Ok(Ok(_)) => return Ok(endpoint),
                        Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                            "connection refused".into()
                        }
                        Ok(Err(e)) => e.to_string(),
                        Err(_) => "timed out".into(),
                    }
                }
            }
            Ok(Err(e)) => format!("dns: {e}"),
            Err(_) => "dns: lookup timed out".into(),
        };
        tokio::time::sleep_until(
            deadline.min(tokio::time::Instant::now() + Duration::from_secs(1)),
        )
        .await;
    }
    Err(failure)
}

#[cfg(any(target_os = "macos", windows))]
async fn run(
    address: String,
    out: Out,
    surface: NativeSurface,
    size: Arc<AtomicU64>,
    link: Arc<OnceLock<Link>>,
    closed: Arc<AtomicBool>,
    choices: Arc<Mutex<Choices>>,
    base: Arc<OnceLock<String>>,
    here: Arc<Here>,
) {
    use crate::{
        protocol::{HostSettings, Route},
        session::{self, AppEvent, Event},
    };
    let endpoint = match reachable(&address).await {
        Ok(endpoint) => endpoint,
        Err(error) => return out.send(Update::Ended(error)),
    };
    let _ = base.set(endpoint.key());
    let settings = {
        let choices = choices.lock().unwrap();
        HostSettings {
            codec: choices.picture.codec.clone(),
            max_fps: choices.picture.frame_limit(),
            ..HostSettings::default()
        }
    };
    let (events, incoming) = async_channel::bounded(32);
    let handle = session::run(endpoint, events, settings).await;
    let _ = link.set(handle.clone());
    // The viewer may have been closed while this was starting, before it could see the link.
    if closed.load(Ordering::SeqCst) {
        return handle.disconnect();
    }
    let mut id = 0;
    let mut showing = false;
    #[cfg(windows)]
    let mut backend = "";
    #[cfg(not(windows))]
    let backend = "";
    let mut next_probe = None;
    let mut display_sync = false;
    let mut last_route = None;
    let mut records = false;
    let mut timeline = None;
    let mut host_notes = serde_json::Value::Null;
    // A picture that waits for its refresh, and the one draw that replaces the surface's own.
    #[cfg(target_os = "macos")]
    let mut held: Option<(Instant, u64, crate::decoder::SendFrame)> = None;
    #[cfg(target_os = "macos")]
    let mut draws_by_handle = false;
    loop {
        #[cfg(target_os = "macos")]
        let event = if let Some(until) = held.as_ref().map(|held| held.0) {
            match tokio::time::timeout_at(until.into(), incoming.recv()).await {
                Ok(event) => event,
                Err(_) => {
                    let (_, id, frame) = held.take().unwrap();
                    let now = (here.at_once.lock().unwrap().as_mut())
                        .is_some_and(|rule| rule.due(id) == Plan::Now);
                    if let Err(error) = push(&surface, &frame, id) {
                        handle.disconnect();
                        return out.send(Update::Ended(error));
                    }
                    here.draw(id, now);
                    continue;
                }
            }
        } else {
            incoming.recv().await
        };
        #[cfg(not(target_os = "macos"))]
        let event = incoming.recv().await;
        let Ok(event) = event else {
            break;
        };
        let AppEvent::Session { event, .. } = event else {
            continue;
        };
        match event {
            Event::Frame { frame, .. } => {
                id += 1;
                #[cfg(windows)]
                {
                    let timing = frame.1;
                    backend = if timing.hardware { " GPU" } else { " CPU" };
                    here.push(id, timing.seq, timing.arrived);
                    recorder::note("video.decode_complete", || {
                        json!({"frame_id": timing.seq, "bytes": timing.bytes,
                            "keyframe": timing.key, "held": timing.held,
                            "hardware": timing.hardware, "decode_us": timing
                                .decoded
                                .saturating_duration_since(timing.arrived)
                                .as_micros() as u64})
                    });
                }
                #[cfg(target_os = "macos")]
                if let Some(timing) = frame.1 {
                    here.push(id, timing.seq, timing.arrived);
                    recorder::note("video.decode_complete", || {
                        json!({"frame_id": timing.seq, "bytes": timing.bytes,
                            "keyframe": timing.key, "decode_us": timing.decoded
                                .saturating_duration_since(timing.arrived).as_micros() as u64})
                    });
                }
                // Draws through the window's handle have to come from one place only, or the
                // surface's own wake-up draws the same picture twice.
                #[cfg(target_os = "macos")]
                let plan = {
                    held = None;
                    let plan = (here.at_once.lock().unwrap().as_mut())
                        .map(|rule| rule.arrived(id, Instant::now()));
                    let by_handle = plan.is_some() || recorder::on();
                    if by_handle != draws_by_handle {
                        draws_by_handle = by_handle;
                        surface.set_waker(match (&out.wake, by_handle) {
                            (Some(wake), false) => wake.clone(),
                            _ => Arc::new(|| {}),
                        });
                    }
                    plan
                };
                #[cfg(target_os = "macos")]
                if let Some(Plan::Hold(until)) = plan {
                    held = Some((until, id, frame));
                    continue;
                }
                match push(&surface, &frame, id) {
                    Ok(Some((w, h))) => {
                        let next = u64::from(w) << 32 | u64::from(h);
                        if size.load(Ordering::Relaxed) != next {
                            size.store(next, Ordering::Relaxed);
                            recorder::note("video.resolution", || json!({"width": w, "height": h}));
                        }
                    }
                    Ok(None) => continue,
                    Err(error) => {
                        handle.disconnect();
                        return out.send(Update::Ended(error));
                    }
                }
                #[cfg(target_os = "macos")]
                if draws_by_handle {
                    here.draw(id, plan == Some(Plan::Now));
                }
                if !showing {
                    showing = true;
                    out.send(Update::Showing);
                }
            }
            Event::Timeline(session) => timeline = Some(session),
            Event::Host(host) => {
                next_probe = host.capabilities.route.then(Instant::now);
                last_route = None;
                // Windows viewers draw at once, so only the Mac has a refresh to aim for.
                display_sync = cfg!(target_os = "macos")
                    && host
                        .capabilities
                        .labs
                        .iter()
                        .any(|lab| lab == "display-sync");
                *here.at_once.lock().unwrap() = (cfg!(target_os = "macos")
                    && host
                        .capabilities
                        .labs
                        .iter()
                        .any(|lab| lab == "draw-at-once"))
                .then(|| AtOnce::new(choices.lock().unwrap().picture.display_fps));
                records = host.capabilities.liveRecording == Some(true);
                recorder::remember("The other computer answered");
                host_notes = json!({"platform": host.platform, "version": host.version,
                    "codecs": host.capabilities.codecs});
                out.send(Update::Host {
                    records,
                    bypasses: host.capabilities.bypassLimits == Some(true),
                    side_buttons: host.capabilities.mouseSideButtons == Some(true),
                    av2: host.capabilities.labs.iter().any(|lab| lab == "av2-vulkan")
                        && crate::decoder::av2_installed(),
                    shares: host.capabilities.savedRecordings == Some(true),
                    displays: host
                        .display_list()
                        .iter()
                        .map(|display| (display.id.clone(), display.name.clone()))
                        .collect(),
                    sound: host.audio_available(),
                    images: host
                        .capabilities
                        .labs
                        .iter()
                        .any(|lab| lab == "advanced-clipboard"),
                    os: host.platform.unwrap_or_default(),
                })
            }
            Event::InputReady => {
                let choices = choices.lock().unwrap();
                apply(&handle, &choices, None);
                // Asking makes the other computer say when it records, whoever started that.
                if records {
                    handle.send_recording(choices.log.then_some(true));
                }
            }
            Event::Recording(Some(id)) => {
                let started = recorder::begin(id);
                recorder::note("session.host", || host_notes.clone());
                out.send(Update::Log(if started.is_ok() {
                    Log::On
                } else {
                    Log::Failed
                }));
            }
            // It can also say this right before it hears that we want one.
            Event::Recording(None) => {
                if let Some(base) = base.get().cloned()
                    && let Some(recording) = recorder::take()
                {
                    out.send(Update::Log(Log::Saving));
                    let out = out.clone();
                    std::thread::spawn(move || {
                        let sent = upload(&base, recording);
                        out.send(Update::Log(if sent { Log::Saved } else { Log::Failed }));
                    });
                }
            }
            Event::Closed {
                reason,
                reconnecting,
                ..
            } => {
                showing = false;
                *here.draws.lock().unwrap() = Draws::default();
                here.pushed.lock().unwrap().clear();
                here.waits.lock().unwrap().clear();
                here.to_screen.lock().unwrap().clear();
                recorder::remember(format!("Connection ended: {reason}"));
                if !reconnecting {
                    return out.send(Update::Ended(reason));
                }
                out.send(Update::Dropped(reason));
            }
            Event::ClipboardText(text) => out.send(Update::Clipboard(text)),
            Event::ClipboardImage => out.send(Update::ClipboardImage),
            Event::Cursor(pos, image) => out.send(Update::Cursor(pos, image)),
            Event::ActiveCodec(codec) => out.send(Update::ActiveCodec(codec)),
            Event::EncoderNotice(notice) => out.send(Update::EncoderNotice(notice)),
            Event::Route(route) => last_route = Some((Instant::now(), route)),
            Event::Stats(stats) => {
                let now = Instant::now();
                if next_probe.is_some_and(|due| now >= due)
                    && (recorder::on() || choices.lock().unwrap().show_stats)
                {
                    handle.send_control(r#"{"type":"route"}"#.into());
                    next_probe = Some(now + Duration::from_secs(10));
                }
                // Hosts can lose sight of the path when the network changes.
                let route = last_route
                    .filter(|(at, _)| now.duration_since(*at) < Duration::from_secs(20))
                    .map(|(_, route)| route);
                let path = match route {
                    Some(Route::Local) => " · Local",
                    Some(Route::Direct) => " · Direct",
                    Some(Route::Relay) => " · Relay",
                    None => "",
                };
                let mean = |list: &[u32]| {
                    (!list.is_empty()).then(|| {
                        list.iter().map(|&us| u64::from(us)).sum::<u64>() / list.len() as u64
                    })
                };
                let drawing = here.at_once.lock().unwrap().as_mut().map(|rule| {
                    rule.on_screen(choices.lock().unwrap().picture.display_fps);
                    rule.lead()
                });
                let waits = std::mem::take(&mut *here.waits.lock().unwrap());
                let to_screen = std::mem::take(&mut *here.to_screen.lock().unwrap());
                if display_sync
                    && let Some(hz) = choices.lock().unwrap().picture.display_fps
                    && let Some(micros) = frame_shift(&waits, hz, drawing)
                {
                    handle
                        .send_control(json!({"type": "frame-shift", "micros": micros}).to_string());
                    recorder::note("video.frame_shift", || json!({"micros": micros}));
                }
                let (drawn, (here, first_ms, gap_us)) = {
                    let mut draws = here.draws.lock().unwrap();
                    (draws.count, draws.sample())
                };
                if let Some(first) = first_ms {
                    let mut line = format!("First draw {first} ms");
                    if let Some(gap) = gap_us {
                        line.push_str(&format!(" · Frame gap p95 {:.1} ms", gap as f64 / 1000.));
                    }
                    out.send(Update::Timing(line));
                }
                let dimensions = size.load(Ordering::Relaxed);
                let usage = crate::usage::sample();
                let sample = timeline.as_ref().map(|session| {
                    session.sample(
                        "viewer.video",
                        &[
                            ("fed", Some(stats.fed as u64)),
                            ("decoded", Some(id)),
                            ("drawn_in_window", Some(drawn)),
                            ("frame_gap_p95_us", gap_us),
                            ("refresh_wait_us", mean(&waits)),
                            ("arrival_to_screen_us", mean(&to_screen)),
                            ("drawing_us", drawing.map(|lead| lead.as_micros() as u64)),
                            ("keyframe_requests", Some(stats.keyframe_requests as u64)),
                            ("kbps", Some(u64::from(stats.bitrate_kbps))),
                            ("rtt_ms", stats.rtt_ms),
                            (
                                "loss_ppm",
                                Some((stats.packet_loss_percent * 10_000.) as u64),
                            ),
                            ("width", Some(dimensions >> 32)),
                            ("height", Some(dimensions & 0xffff_ffff)),
                            ("cpu_ms", usage.cpu_ms),
                            ("computer_cpu_ms", usage.computer_cpu_ms),
                            ("cpu_cores", crate::usage::cores()),
                            ("memory_mb", usage.memory_mb),
                        ],
                    )
                });
                if let Some(sample) = sample {
                    recorder::note("session.sample", || json!({ "sample": sample }));
                }
                recorder::note("stream.stats", || {
                    json!({"width": dimensions >> 32, "height": dimensions as u32,
                        "route": route, "fps": stats.fps, "kbps": stats.bitrate_kbps, "here_ms": here, "first_draw_ms": first_ms, "frame_gap_p95_us": gap_us,
                        "loss_percent": stats.packet_loss_percent, "codec": stats.codec})
                });
                if let Some(rtt) = stats.rtt_ms {
                    recorder::note("udp.rtt_sample", || json!({"rtt_ms": rtt}));
                }
                let ms = |ms: Option<u64>| ms.map_or("–".into(), |ms| format!("{ms} ms"));
                let resolution = if dimensions == 0 {
                    String::new()
                } else {
                    format!("{}×{} ", dimensions >> 32, dimensions as u32)
                };
                let draw = here.map_or(String::new(), |n| format!(" · draw {n} ms"));
                out.send(Update::Stats(format!(
                    "{resolution}{} fps · {}{backend} · {:.1} Mbps · RTT {} · {:.1}% loss{draw}{path}",
                    stats.fps,
                    stats.codec,
                    f64::from(stats.bitrate_kbps) / 1000.,
                    ms(stats.rtt_ms),
                    stats.packet_loss_percent,
                )));
            }
            Event::AudioOutputs(outputs, chosen) => out.send(Update::Outputs(
                outputs.into_iter().map(|o| (o.id, o.name)).collect(),
                chosen,
            )),
            Event::Progress(what) => recorder::remember(what),
            Event::Log(what) => recorder::remember(what),
        }
    }
}

#[cfg(target_os = "macos")]
fn push(
    surface: &NativeSurface,
    frame: &crate::decoder::SendFrame,
    id: u64,
) -> Result<Option<(u32, u32)>, String> {
    use core_foundation::base::TCFType;
    let size = (frame.0.get_width() as u32, frame.0.get_height() as u32);
    // SAFETY: VideoToolbox has finished decoding. SendFrame owns this immutable buffer until Rune
    // takes its own retain.
    unsafe {
        rune::native_surface::macos::PixelBuffer::from_raw(frame.0.as_concrete_TypeRef().cast())
    }
    .and_then(|buffer| surface.push(buffer, id))?;
    Ok(Some(size))
}

#[cfg(windows)]
fn push(
    surface: &NativeSurface,
    frame: &crate::decoder::SendFrame,
    id: u64,
) -> Result<Option<(u32, u32)>, String> {
    use crate::decoder::Picture;
    match frame.take() {
        Some(Picture::Shared(texture)) => {
            let [w, h] = texture.size();
            surface.push_shared(texture, id)?;
            Ok(Some((w, h)))
        }
        Some(Picture::Bytes(bytes)) => {
            let size = (bytes.width, bytes.height);
            surface.push_bytes(bytes, id)?;
            Ok(Some(size))
        }
        None => Ok(None),
    }
}

/// A stand-in for headless checks of the interface: a drawn desktop, or the failure named by the
/// address.
#[cfg(not(any(target_os = "macos", windows)))]
async fn run(
    address: String,
    out: Out,
    surface: NativeSurface,
    size: Arc<AtomicU64>,
    _link: Arc<OnceLock<Link>>,
    _closed: Arc<AtomicBool>,
    _choices: Arc<Mutex<Choices>>,
    base: Arc<OnceLock<String>>,
    _here: Arc<Here>,
) {
    use rune::{
        ColorInfo,
        native_surface::{ByteFrame, Format},
    };
    if let Some(reason) = address.strip_prefix("ended:") {
        return out.send(Update::Ended(reason.into()));
    }
    if address == "never:" {
        return;
    }
    let _ = base.set("https://gaming-rig.example.ts.net:7337".into());
    let (w, h) = (1280u32, 720u32);
    let pixels = (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .flat_map(|(x, y)| {
            if y > h - 48 {
                [30, 26, 24, 255]
            } else {
                [(x / 8) as u8, (y / 6) as u8 / 2 + 40, 60, 255]
            }
        })
        .collect();
    let frame = ByteFrame::new(
        w,
        h,
        Format::Bgra,
        ColorInfo::default(),
        [pixels, Vec::new()],
    );
    if let Err(error) = surface.push_bytes(frame, 1) {
        return out.send(Update::Ended(error));
    }
    size.store(u64::from(w) << 32 | u64::from(h), Ordering::Relaxed);
    out.send(Update::Host {
        os: "windows".into(),
        displays: vec![
            ("1".into(), "Main screen".into()),
            ("2".into(), "Second screen".into()),
        ],
        sound: true,
        images: true,
        records: true,
        bypasses: true,
        side_buttons: true,
        av2: true,
        shares: true,
    });
    out.send(Update::Outputs(
        vec![
            ("a".into(), "Speakers (Realtek Audio)".into()),
            ("b".into(), "Headphones".into()),
        ],
        Some("a".into()),
    ));
    out.send(Update::Stats(
        "1920×1080 60 fps · HEVC GPU · 18.4 Mbps · RTT 4 ms · 0.0% loss · draw 9 ms".into(),
    ));
    out.send(Update::Showing);
    if let Some(reason) = address.strip_prefix("dropped:") {
        out.send(Update::Dropped(reason.into()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redraws_and_late_completions_do_not_inflate_draw_time() {
        let mut draws = Draws::default();
        let first = draws.started + Duration::from_millis(450);
        assert!(draws.record(1, first, 6000));
        assert!(draws.record(2, first + Duration::from_millis(8), 10000));
        assert!(!draws.record(1, first, 500000));
        assert!(!draws.record(2, first, 600000));
        assert_eq!(draws.sample(), (Some(8), Some(450), None));
        assert_eq!(draws.sample().0, None);
        for id in 3..=21 {
            assert!(draws.record(id, first + Duration::from_millis(8 * (id - 1)), 8000));
        }
        assert_eq!(draws.sample().2, Some(8000));
    }

    #[test]
    fn frames_settle_just_before_the_refresh() {
        for hz in [60, 120] {
            let period = 1e6 / f64::from(hz);
            let target = READY_AHEAD_US.min(period * 0.3);
            for start in 0..16 {
                // Sending later shortens the wait. Jitter moves some waits across a refresh.
                let mut wait = period * f64::from(start) / 16.;
                for _ in 0..30 {
                    let waits: Vec<u32> = (0..60)
                        .map(|i| {
                            let jitter = f64::from(i * 7 % 13 - 6) * period / 60.;
                            (wait + jitter).rem_euclid(period) as u32
                        })
                        .collect();
                    let shift = frame_shift(&waits, hz, None).unwrap_or(0);
                    wait = (wait - shift as f64).rem_euclid(period);
                }
                assert!((wait - target).abs() < 700., "{hz} Hz from {start}: {wait}");
            }
        }
    }

    #[test]
    fn frames_without_a_rhythm_are_left_alone() {
        let spread: Vec<u32> = (0..60).map(|i| i * 16_667 / 60).collect();
        assert_eq!(frame_shift(&spread, 60, None), None);
        assert_eq!(frame_shift(&[9_000; 29], 60, None), None);
        assert_eq!(frame_shift(&[9_000; 60], 0, None), None);
    }

    #[tokio::test]
    async fn a_custom_port_can_come_online_during_connection() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let address = addr.to_string();
        let attempt = reachable(&address);
        tokio::pin!(attempt);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut attempt)
                .await
                .is_err()
        );
        let _listener = TcpListener::bind(addr).await.unwrap();
        let endpoint = tokio::time::timeout(Duration::from_secs(5), attempt)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(endpoint.socket.port_or_known_default(), Some(addr.port()));
    }

    #[test]
    fn fit_uses_backing_pixels_and_never_saves_a_window_size() {
        let mut p = Picture {
            viewport: viewport(1280., 800., 2.),
            ..Picture::default()
        };
        assert_eq!(p.dimensions(), Some((2560, 1600)));
        assert_eq!(viewport(1001., 701., 1.25), Some((1252, 878)));
        assert_eq!(viewport(0., 0., 2.), None);
        let saved: Picture = serde_json::from_slice(&serde_json::to_vec(&p).unwrap()).unwrap();
        assert_eq!(saved.viewport, None);
        p.resolution = Some((1920, 1080));
        assert_eq!(p.dimensions(), p.resolution);
        p.resolution = None;
        p.full_resolution = true;
        assert_eq!(p.dimensions(), None);
    }

    #[test]
    fn display_rate_follows_the_monitor_unless_overridden() {
        let mut p = Picture {
            display_fps: Some(120),
            ..Picture::default()
        };
        let wire = |p: &Picture| serde_json::from_slice::<serde_json::Value>(&p.quality()).unwrap();
        assert_eq!(wire(&p)["maxFps"], 120);
        p.fps = Some(60);
        p.display_fps = Some(144);
        assert_eq!(wire(&p)["maxFps"], 60);
        p.fps = None;
        assert_eq!(wire(&p)["maxFps"], 144);
        let saved: Picture = serde_json::from_slice(&serde_json::to_vec(&p).unwrap()).unwrap();
        assert_eq!(saved.frame_limit(), None);
    }

    #[test]
    fn clearing_the_size_limit_preserves_the_frame_limit() {
        let mut picture = Picture {
            fps: Some(60),
            resolution: Some((1920, 1080)),
            ..Picture::default()
        };
        let wire = |p: &Picture| serde_json::from_slice::<serde_json::Value>(&p.quality()).unwrap();
        assert_eq!(
            wire(&picture),
            json!({"type":"quality","maxFps":60,"maxWidth":1920,"maxHeight":1080})
        );
        picture.resolution = None;
        assert_eq!(wire(&picture), json!({"type":"quality","maxFps":60}));
    }

    #[test]
    fn settings_from_the_last_version_still_load() {
        let old: Choices =
            serde_json::from_str(r#"{"sound":false,"quality":"Fast","copy_back":true}"#).unwrap();
        assert!(!old.sound && old.copy_back && old.ctrl_is_cmd);
        assert_eq!(old.scroll_speed, 100);
        assert_eq!(old.picture.preset(), "Quality");
        let mine = Picture {
            fps: Some(30),
            ..Picture::default()
        };
        assert_eq!(mine.preset(), "Custom");
    }
}
