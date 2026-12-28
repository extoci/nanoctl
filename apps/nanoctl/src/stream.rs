//! One connection to another computer: finds its port, runs the shared session code and hands
//! every decoded picture straight to the window.
use crate::{helper, recorder};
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
    EncoderNotice(Option<&'static str>),
    /// The other computer answered and says what it is.
    Host {
        os: String,
        /// Its screens, as id and name.
        displays: Vec<(String, String)>,
        sound: bool,
        /// Whether it can log everything while connected.
        records: bool,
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
    Stats(String),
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

/// Limits on the stream. `None` leaves it to the other computer.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Picture {
    pub fps: Option<u32>,
    pub kbps: Option<u32>,
    pub codec: Option<String>,
}

/// The phone app's presets.
pub const PRESETS: [(&str, Option<u32>, Option<u32>); 3] = [
    ("Quality", None, None),
    ("Performance", None, Some(20_000)),
    ("Balanced", Some(60), Some(10_000)),
];

impl Picture {
    pub fn preset(&self) -> &'static str {
        PRESETS
            .iter()
            .find(|(_, fps, kbps)| (*fps, *kbps) == (self.fps, self.kbps))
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

/// How long pictures spend on this computer, from the network to the screen.
#[derive(Default)]
struct Here {
    pushed: Mutex<VecDeque<(u64, u32, Instant, Instant)>>,
    drawn: AtomicU64,
    /// Sum and count since the last look, in microseconds.
    sum: Mutex<(u64, u64)>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Here {
    fn push(&self, id: u64, seq: u32, arrived: Instant) {
        let mut pushed = self.pushed.lock().unwrap();
        if pushed.len() == 64 {
            pushed.pop_front();
        }
        pushed.push_back((id, seq, arrived, Instant::now()));
    }

    fn drew(&self, timing: &FrameTiming) {
        let us = |d: Duration| d.as_micros() as u64;
        let found = {
            let pushed = self.pushed.lock().unwrap();
            pushed.iter().find(|p| p.0 == timing.frame_id).copied()
        };
        let Some((id, seq, arrived, pushed)) = found else {
            return;
        };
        let Some(done) = timing.completed_at else {
            recorder::note("video.render_commit", || {
                json!({"frame_id": seq, "mailbox_latency_us":
                    us(timing.submitted_at.saturating_duration_since(pushed))})
            });
            return;
        };
        // The same picture is drawn again whenever something else on screen changes.
        if self.drawn.swap(id, Ordering::Relaxed) == id {
            return;
        }
        let total = us(done.saturating_duration_since(arrived));
        let mut sum = self.sum.lock().unwrap();
        *sum = (sum.0 + total, sum.1 + 1);
        drop(sum);
        recorder::note("video.render_complete", || {
            json!({"frame_id": seq, "arrival_to_drawn_us": total,
                "present_latency_us": us(done.saturating_duration_since(timing.submitted_at))})
        });
    }

    fn take_ms(&self) -> Option<u64> {
        let (sum, count) = std::mem::take(&mut *self.sum.lock().unwrap());
        (count > 0).then(|| (sum / count + 500) / 1000)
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
        if recorder::active().is_some()
            && let Some(base) = self.base.get().cloned()
        {
            std::thread::spawn(move || upload(&base));
        }
    }
}

/// Send this computer's half of a finished recording.
fn upload(base: &str) -> bool {
    recorder::end().is_some_and(|(id, file)| {
        helper::ask(
            &[
                "send-recording",
                base,
                &id.to_string(),
                &file.to_string_lossy(),
            ],
            &[],
        )
        .is_some()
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
    use crate::protocol::{encode_audio, encode_display, encode_quality};
    // After a reconnect everything is sent. Later only what changed.
    let changed = |same: fn(&Choices, &Choices) -> bool| old.is_none_or(|old| !same(new, old));
    crate::pointer_lock::SPEED.store(new.pointer_speed, Ordering::Relaxed);
    for (slot, kind) in crate::gamepad::EMULATION.iter().zip(new.pads) {
        slot.store(kind, Ordering::Relaxed);
    }
    if changed(|a, b| a.sound == b.sound) {
        link.send_input_slice(&encode_audio(new.sound));
    }
    if changed(|a, b| (a.picture.fps, a.picture.kbps) == (b.picture.fps, b.picture.kbps)) {
        let quality = encode_quality(new.picture.fps, new.picture.kbps, None, None);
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
#[cfg(any(target_os = "macos", windows))]
const KNOCK: Duration = Duration::from_secs(20);

#[cfg(any(target_os = "macos", windows))]
const PORT: u16 = 7337;

/// Wait until a computer answers, and add the port to an address without one.
#[cfg(any(target_os = "macos", windows))]
async fn with_port(address: &str) -> Result<String, String> {
    use tokio::{
        net::{TcpStream, lookup_host},
        time::{sleep, timeout},
    };
    let bare = address.trim_start_matches("https://").trim_end_matches('/');
    if bare
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok())
    {
        return Ok(bare.into());
    }
    let open = |port: u16| async move {
        match timeout(Duration::from_secs(5), TcpStream::connect((bare, port))).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err("timed out".into()),
        }
    };
    let started = Instant::now();
    loop {
        // A name that nobody knows will not turn up by waiting.
        let _ = lookup_host((bare, PORT))
            .await
            .map_err(|error| format!("dns: {error}"))?;
        match open(PORT).await {
            Ok(()) => return Ok(format!("{bare}:{PORT}")),
            Err(error) if started.elapsed() >= KNOCK => return Err(error),
            _ => sleep(Duration::from_secs(1)).await,
        }
    }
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
        protocol::{Endpoint, HostSettings},
        session::{self, AppEvent, Event},
    };
    let endpoint = match with_port(&address).await {
        Ok(address) => Endpoint::parse(&address, false).map_err(|error| error.to_string()),
        Err(error) => Err(error),
    };
    let endpoint = match endpoint {
        Ok(endpoint) => endpoint,
        Err(error) => return out.send(Update::Ended(error)),
    };
    let _ = base.set(endpoint.key());
    let settings = HostSettings {
        codec: choices.lock().unwrap().picture.codec.clone(),
        ..HostSettings::default()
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
    let mut records = false;
    let mut host_notes = serde_json::Value::Null;
    while let Ok(event) = incoming.recv().await {
        let AppEvent::Session { event, .. } = event else {
            continue;
        };
        match event {
            Event::Frame { frame, .. } => {
                id += 1;
                #[cfg(windows)]
                {
                    let timing = frame.1;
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
                match push(&surface, &frame, id) {
                    Ok(Some((w, h))) => {
                        size.store(u64::from(w) << 32 | u64::from(h), Ordering::Relaxed);
                    }
                    Ok(None) => continue,
                    Err(error) => {
                        handle.disconnect();
                        return out.send(Update::Ended(error));
                    }
                }
                if !showing {
                    showing = true;
                    out.send(Update::Showing);
                }
            }
            Event::Host(host) => {
                records = host.capabilities.liveRecording == Some(true);
                recorder::remember("The other computer answered");
                host_notes = json!({"platform": host.platform, "version": host.version,
                    "codecs": host.capabilities.codecs});
                out.send(Update::Host {
                    records,
                    displays: host
                        .display_list()
                        .iter()
                        .map(|display| (display.id.clone(), display.name.clone()))
                        .collect(),
                    sound: host.audio_available(),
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
                if recorder::active().is_some()
                    && let Some(base) = base.get().cloned()
                {
                    out.send(Update::Log(Log::Saving));
                    let out = out.clone();
                    std::thread::spawn(move || {
                        let sent = upload(&base);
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
                recorder::remember(format!("Connection ended: {reason}"));
                if !reconnecting {
                    return out.send(Update::Ended(reason));
                }
                out.send(Update::Dropped(reason));
            }
            Event::ClipboardText(text) => out.send(Update::Clipboard(text)),
            Event::EncoderNotice(notice) => out.send(Update::EncoderNotice(notice)),
            Event::Stats(stats) => {
                let here = here.take_ms();
                recorder::note("stream.stats", || {
                    json!({"fps": stats.fps, "kbps": stats.bitrate_kbps, "here_ms": here,
                        "loss_percent": stats.packet_loss_percent, "codec": stats.codec})
                });
                if let Some(rtt) = stats.rtt_ms {
                    recorder::note("udp.rtt_sample", || json!({"rtt_ms": rtt}));
                }
                let ms = |ms: Option<u64>| ms.map_or("–".into(), |ms| format!("{ms} ms"));
                out.send(Update::Stats(format!(
                    "{} fps · {:.1} Mbps · network {} · this PC {} · {}",
                    stats.fps,
                    f64::from(stats.bitrate_kbps) / 1000.,
                    ms(stats.rtt_ms),
                    ms(here),
                    stats.codec,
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
        records: true,
    });
    out.send(Update::Outputs(
        vec![
            ("a".into(), "Speakers (Realtek Audio)".into()),
            ("b".into(), "Headphones".into()),
        ],
        Some("a".into()),
    ));
    out.send(Update::Stats(
        "60 fps · 18.4 Mbps · network 4 ms · this PC 9 ms · HEVC".into(),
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
