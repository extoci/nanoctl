//! One connection to another computer: finds its port, runs the shared session code and hands
//! every decoded picture straight to the window.
use rune::{NativeSurface, Waker};
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};

pub fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Runtime::new().unwrap())
}

#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
#[derive(Debug)]
pub enum Update {
    /// The other computer answered and says what it is.
    Host {
        os: String,
        /// Its screens, as id and name.
        displays: Vec<(String, String)>,
        sound: bool,
    },
    /// A picture arrived after a connect or a dropout.
    Showing,
    /// The connection dropped and is being retried.
    Dropped(String),
    /// It is over.
    Ended(String),
    Clipboard(String),
    Stats(String),
}

/// What the user picked. It is sent again after every reconnect.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Choices {
    pub sound: bool,
    pub quality: Quality,
    /// Whether text copied on the other computer lands on this one's clipboard.
    pub copy_back: bool,
    #[serde(skip)]
    pub display: Option<String>,
}

impl Default for Choices {
    fn default() -> Self {
        Self {
            sound: true,
            quality: Quality::Best,
            copy_back: false,
            display: None,
        }
    }
}

/// The phone app's presets.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub enum Quality {
    Best,
    Fast,
    Light,
}

#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
impl Quality {
    fn caps(self) -> (Option<u32>, Option<u32>) {
        match self {
            Self::Best => (None, None),
            Self::Fast => (None, Some(20_000)),
            Self::Light => (Some(60), Some(10_000)),
        }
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
    }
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
        let work = run(
            address.to_owned(),
            Out { updates, wake },
            surface.clone(),
            size.clone(),
            link.clone(),
            closed.clone(),
            choices.clone(),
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
        #[cfg(any(target_os = "macos", windows))]
        if let Some(link) = self.link.get() {
            apply(link, &choices);
        }
        *self.choices.lock().unwrap() = choices;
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
fn apply(link: &Link, choices: &Choices) {
    use crate::protocol::{encode_audio, encode_display, encode_quality};
    link.send_input_slice(&encode_audio(choices.sound));
    let (fps, kbps) = choices.quality.caps();
    link.send_control(
        String::from_utf8(encode_quality(fps, kbps, None, None)).unwrap_or_default(),
    );
    if let Some(bytes) = choices.display.as_deref().and_then(encode_display) {
        link.send_input_slice(&bytes);
    }
}

/// Add the port to an address without one. The pre-alpha wins over the published app when a
/// computer runs both.
#[cfg(any(target_os = "macos", windows))]
async fn with_port(address: &str) -> Result<String, String> {
    use tokio::{net::TcpStream, time::timeout};
    let bare = address.trim_start_matches("https://").trim_end_matches('/');
    if bare
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok())
    {
        return Ok(bare.into());
    }
    let open = |port: u16| async move {
        let limit = std::time::Duration::from_secs(5);
        match timeout(limit, TcpStream::connect((bare, port))).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err("timed out".into()),
        }
    };
    let (test, published) = tokio::join!(open(17337), open(7337));
    match (test, published) {
        (Ok(()), _) => Ok(format!("{bare}:17337")),
        (_, Ok(())) => Ok(format!("{bare}:7337")),
        (Err(error), _) => Err(error),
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
    let (events, incoming) = async_channel::bounded(32);
    let handle = session::run(endpoint, events, HostSettings::default()).await;
    let _ = link.set(handle.clone());
    // The viewer may have been closed while this was starting, before it could see the link.
    if closed.load(Ordering::SeqCst) {
        return handle.disconnect();
    }
    let mut id = 0;
    let mut showing = false;
    while let Ok(event) = incoming.recv().await {
        let AppEvent::Session { event, .. } = event else {
            continue;
        };
        match event {
            Event::Frame { frame, .. } => {
                id += 1;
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
            Event::Host(host) => out.send(Update::Host {
                displays: host
                    .display_list()
                    .iter()
                    .map(|display| (display.id.clone(), display.name.clone()))
                    .collect(),
                sound: host.audio_available(),
                os: host.platform.unwrap_or_default(),
            }),
            Event::InputReady => apply(&handle, &choices.lock().unwrap()),
            Event::Closed {
                reason,
                reconnecting,
                ..
            } => {
                showing = false;
                if !reconnecting {
                    return out.send(Update::Ended(reason));
                }
                out.send(Update::Dropped(reason));
            }
            Event::ClipboardText(text) => out.send(Update::Clipboard(text)),
            Event::Stats(stats) => out.send(Update::Stats(format!(
                "{} fps · {:.1} Mbps · {} · {}",
                stats.fps,
                f64::from(stats.bitrate_kbps) / 1000.,
                stats
                    .rtt_ms
                    .map_or("–".into(), |ms| format!("{ms} ms")),
                stats.codec,
            ))),
            Event::Progress(_) | Event::Log(_) | Event::AudioOutputs(..) => {}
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
    });
    out.send(Update::Showing);
    if let Some(reason) = address.strip_prefix("dropped:") {
        out.send(Update::Dropped(reason.into()));
    }
}
