//! Another computer's desktop, inside this window.
//!
//! Its tile grows until it fills the window, the icon breathes while connecting, and the picture
//! fades in over it. Leaving plays the same way back.
use crate::{
    State,
    helper::{self, Job},
    home,
    protocol::{
        encode_key, encode_pointer_button_array, encode_pointer_button_relative_array,
        encode_pointer_move_array, encode_release, encode_wheel_relative_stack, encode_wheel_stack,
    },
    recorder,
    stream::{self, Choices, Log, PRESETS, Stream, Update},
};
use rune::{
    Color, Cursor, Easing, El, LogicalKey, PhysicalKey, PointerButton, RawKeyEvent, Shape,
    SurfaceFit, TextStyle, Tx, Waker, WheelDelta, WindowEvent, canvas, col, el, row, text,
};
use std::{cell::Cell, collections::BTreeMap};

const GROW: f32 = 0.9;
const FADE: f32 = 0.7;
const LEAVE_FADE: f32 = 0.45;
/// The controls sit beside the desktop, never on it.
const PANEL: f32 = 256.;
const SLIDE: f32 = 0.32;
/// The handle that opens them: a sliver at the middle of the right edge.
const HANDLE: (f32, f32) = (18., 64.);
/// A computer that has never answered gets this long before the failure is shown.
const PATIENCE: f32 = 20.;
/// Long enough that the user wonders whether anything is happening.
const SLOW: f32 = 5.;
/// How long a computer may take to say that it is recording.
const ANSWER: f32 = 6.;
const WIDE: f32 = PANEL - 32.;
/// The host repeats held keys itself. This only tells it the key is still down.
const HOLD_ALIVE: f32 = 1.;
/// How long a paste waits for its picture before it goes without one.
const IMAGE_WAIT: f32 = 10.;
/// Give the clipboard a head start on the paste that uses it.
const PASTE_WAIT: f32 = 0.08;
const PIXELS_PER_NOTCH: f64 = 100.;

#[derive(Clone, Debug)]
pub struct Target {
    pub key: String,
    pub name: String,
    pub os: String,
    pub address: String,
    /// It did not answer the last time we looked.
    pub offline: bool,
}

/// The part of the controls that is unfolded. One at a time keeps the list short.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Part {
    Picture,
    Screen,
    Mouse,
    Output,
    Pads,
    Keys,
    Logs,
}

#[derive(Clone, Debug, PartialEq)]
enum Stage {
    Connecting,
    /// The desktop is on screen, or fading in.
    Live {
        at: f32,
    },
    /// The picture froze and the connection is being retried.
    Retrying,
    /// Nothing more happens until the user decides.
    Stopped {
        at: f32,
        trouble: Trouble,
    },
    Leaving {
        at: f32,
        faded: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
struct Trouble {
    title: String,
    detail: &'static str,
    again: &'static str,
}

pub struct Viewer {
    target: Target,
    opened: f32,
    stage: Stage,
    stream: Option<Stream>,
    wake: Option<Waker>,
    /// Whether a desktop has been on screen since it opened.
    seen: bool,
    dropped: Option<String>,
    input: Input,
    pointer: (f32, f32),
    /// Whether the controls are open, and when that last changed.
    panel: bool,
    panel_at: f32,
    choices: Choices,
    /// Text the other computer copied, on its way to this clipboard.
    copied: Option<String>,
    displays: Vec<(String, String)>,
    has_sound: bool,
    outputs: Vec<(String, String)>,
    output: Option<String>,
    part: Option<Part>,
    /// Whether the pointer was last seen over the controls. The cursor changes on the way.
    over: Option<bool>,
    records: bool,
    bypasses: bool,
    /// Whether the other computer takes a mouse's back and forward buttons.
    side_buttons: bool,
    av2: bool,
    /// Whether it hands out what it recorded.
    shares: bool,
    log: (Log, f32),
    report: Option<Job<Option<String>>>,
    fetch: Option<Job<Option<String>>>,
    /// A button that just did its work, and when.
    did: Option<(&'static str, f32)>,
    /// Still has to go full screen on its own.
    enlarge: bool,
    /// The size last drawn, to place the pointer on the picture.
    window: Cell<(f32, f32)>,
    resize: Resize,
    remote_cursor: Option<Option<[f32; 2]>>,
    cursor_image: Option<(rune::Pixels, [f32; 2], f32, f32)>,
    active_codec: Option<&'static str>,
    wheel_remainder: (f64, f64),
    heading: Heading,
    stats: Option<String>,
    timing: Option<String>,
    encoder_notice: Option<(&'static str, f32)>,
    full_screen: bool,
    sent_clipboard: Option<String>,
    images: bool,
    /// A picture on its way to the other computer, and whether the button asked for it.
    push: Option<(Job<bool>, bool)>,
    pull: Option<Job<bool>>,
    #[cfg(any(target_os = "macos", windows))]
    game: Game,
}

/// Keep drawing locally during a drag. A new encode size forces a keyframe.
#[derive(Default)]
struct Resize(Option<f64>);

impl Resize {
    fn schedule(&mut self, now: f64) -> f64 {
        let due = now + 0.25;
        self.0 = Some(due);
        due
    }

    fn settled(&mut self, now: f64) -> bool {
        self.0.take_if(|due| now >= *due).is_some()
    }
}

/// Everything the other computer believes is held down.
#[derive(Default)]
struct Input {
    keys: BTreeMap<String, (String, String, f32)>,
    buttons: [bool; 5],
    /// A paste waiting for its clipboard, and when to send it anyway.
    paste: Option<(f32, Vec<Vec<u8>>)>,
}

impl Input {
    #[cfg(test)]
    fn key(
        &mut self,
        code: &str,
        key: &str,
        down: bool,
        repeat: bool,
        now: f32,
    ) -> Option<Vec<u8>> {
        self.mapped_key(code, (code, key), down, repeat, now)
    }

    fn mapped_key(
        &mut self,
        physical: &str,
        (code, key): (&str, &str),
        down: bool,
        repeat: bool,
        now: f32,
    ) -> Option<Vec<u8>> {
        if !down {
            // Release what was pressed, even if a modifier changed the letter since.
            let (code, key, _) = self.keys.remove(physical)?;
            if self.keys.values().any(|(held, _, _)| held == &code) {
                return None;
            }
            return encode_key(false, false, &code, &key);
        }
        if let Some((code, key, sent)) = self.keys.get_mut(physical) {
            if repeat && now - *sent < HOLD_ALIVE {
                return None;
            }
            *sent = now;
            return encode_key(true, repeat, code, key);
        }
        // A repeat of a key pressed before this window had focus belongs to something else.
        if repeat {
            return None;
        }
        let bytes = encode_key(true, false, code, key)?;
        let held = self.keys.values().any(|(held, _, _)| held == code);
        self.keys
            .insert(physical.into(), (code.into(), key.into(), now));
        (!held).then_some(bytes)
    }

    fn release(&mut self) -> Vec<Vec<u8>> {
        self.paste = None;
        self.buttons = [false; 5];
        let mut out: Vec<_> = std::mem::take(&mut self.keys)
            .into_values()
            .filter_map(|(code, key, _)| encode_key(false, false, &code, &key))
            .collect();
        out.push(encode_release());
        out
    }
}

/// Game mouse mode: the pointer is captured and only its motion is sent.
#[cfg(any(target_os = "macos", windows))]
#[derive(Default)]
struct Game {
    lock: crate::pointer_lock::PointerLock,
    relay: Option<crate::relative_mouse_relay::RelativeMouseRelay>,
}

/// The W3C name of a key, which is what the host expects.
fn code(key: &PhysicalKey) -> Option<String> {
    let PhysicalKey::Code(code) = key else {
        return None;
    };
    Some(match format!("{code:?}").as_str() {
        "SuperLeft" => "MetaLeft".into(),
        "SuperRight" => "MetaRight".into(),
        other => other.into(),
    })
}

fn name(event: &RawKeyEvent, code: &str) -> String {
    match &event.logical_key {
        LogicalKey::Character(text) => text.clone(),
        LogicalKey::Named(name) if name == "Super" => "Meta".into(),
        LogicalKey::Named(name) if name == "Space" => " ".into(),
        LogicalKey::Named(name) => name.clone(),
        LogicalKey::Dead(_) => "Dead".into(),
        _ => code.into(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Shortcut {
    Disconnect,
    FullScreen,
    Panel,
    Stats,
    GameMouse,
    Release,
}

/// The published app's shortcuts. Anything else goes to the other computer.
fn shortcut(event: &RawKeyEvent, code: &str) -> Option<Shortcut> {
    if code == "F11" {
        return Some(Shortcut::FullScreen);
    }
    let m = event.mods;
    if !(m.ctrl && m.alt && m.shift) || m.logo {
        return None;
    }
    Some(match code {
        "KeyR" => Shortcut::Release,
        "KeyQ" => Shortcut::Disconnect,
        "KeyF" => Shortcut::FullScreen,
        "KeyS" => Shortcut::Stats,
        "KeyG" => Shortcut::GameMouse,
        "KeyH" => Shortcut::Panel,
        _ => return None,
    })
}

/// Say what went wrong in words that suggest what to do.
fn explain(reason: &str, name: &str) -> Trouble {
    let lower = reason.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    let trouble = |title: String, detail, again| Trouble {
        title,
        detail,
        again,
    };
    if let Some(device) = reason.strip_prefix("replaced by ") {
        return trouble(
            format!("{device} took over"),
            "Only one device can be connected at a time.",
            "Take it back",
        );
    }
    if has(&["replaced", "another viewer"]) {
        return trouble(
            "Another device took over".into(),
            "Only one device can be connected at a time.",
            "Take it back",
        );
    }
    if has(&["viewer-ended"]) {
        return trouble(
            format!("{name} disconnected you"),
            "Someone chose Disconnect on that computer.",
            "Reconnect",
        );
    }
    if has(&["resolve", "no such host", "host is known", "dns"]) {
        return trouble(
            format!("Can’t find {name}"),
            "Check the address, and that Tailscale is on.",
            "Try again",
        );
    }
    if has(&["connection refused"]) {
        return trouble(
            format!("{name} refused the connection"),
            "Check that sharing is on and the port is correct.",
            "Try again",
        );
    }
    if has(&[
        "network is unreachable",
        "no route to host",
        "network unreachable",
    ]) {
        return trouble(
            format!("No network path to {name}"),
            "Check your network connection and Tailscale on this computer.",
            "Try again",
        );
    }
    if has(&["certificate", "tls", "handshake alert"]) {
        return trouble(
            format!("Can’t connect to {name} safely"),
            "Its certificate doesn’t match. Set up nanoctl there again.",
            "Try again",
        );
    }
    if has(&["authentication", "401", "403", "forbidden", "unauthorized"]) {
        return trouble(
            format!("{name} said no"),
            "Check which Tailscale account has access to this computer.",
            "Try again",
        );
    }
    if has(&["codec", "decod", "graphics", "texture"]) {
        return trouble(
            "Can’t show the picture".into(),
            "This computer couldn’t read the video it received.",
            "Try again",
        );
    }
    if has(&["shutdown"]) {
        return trouble(
            format!("nanoctl closed on {name}"),
            "Open it there, then try again.",
            "Try again",
        );
    }
    trouble(
        format!("Can’t reach {name}"),
        "Check that it’s awake and nanoctl is running there.",
        "Try again",
    )
}

/// Places a point on a picture that keeps its shape in the middle of `room`. Beyond 0 to 1 is
/// the black beside it.
fn on_video((x, y): (f32, f32), room: (f32, f32), video: (f32, f32)) -> (f32, f32) {
    let scale = (room.0 / video.0).min(room.1 / video.1).max(f32::EPSILON);
    let at = |p: f32, room: f32, video: f32| (p - (room - video * scale) / 2.) / (video * scale);
    (at(x, room.0, video.0), at(y, room.1, video.1))
}

fn unit(t: f32) -> f32 {
    t.clamp(0., 1.)
}

impl Viewer {
    pub fn open(target: Target, now: f32, wake: Option<Waker>, choices: Choices) -> Self {
        let stream = Some(Stream::connect(
            &target.address,
            wake.clone(),
            choices.clone(),
        ));
        Self {
            enlarge: choices.full_screen,
            target,
            opened: now,
            stage: Stage::Connecting,
            stream,
            wake,
            seen: false,
            dropped: None,
            input: Input::default(),
            pointer: (0., 0.),
            panel: false,
            panel_at: f32::MIN,
            choices,
            copied: None,
            displays: Vec::new(),
            has_sound: false,
            outputs: Vec::new(),
            output: None,
            part: None,
            over: None,
            records: false,
            bypasses: false,
            side_buttons: false,
            av2: false,
            shares: false,
            log: (Log::Off, now),
            report: None,
            fetch: None,
            did: None,
            window: Cell::default(),
            resize: Resize::default(),
            remote_cursor: None,
            cursor_image: None,
            active_codec: None,
            wheel_remainder: (0., 0.),
            heading: Heading::default(),
            stats: None,
            timing: None,
            encoder_notice: None,
            full_screen: false,
            sent_clipboard: None,
            images: false,
            push: None,
            pull: None,
            #[cfg(any(target_os = "macos", windows))]
            game: Game::default(),
        }
    }

    fn again(&mut self, now: f32) {
        self.release();
        self.stream = Some(Stream::connect(
            &self.target.address,
            self.wake.clone(),
            self.choices.clone(),
        ));
        // The tile is already full size, so only the wait starts over.
        self.opened = now - GROW;
        self.remote_cursor = None;
        self.cursor_image = None;
        self.active_codec = None;
        self.wheel_remainder = (0., 0.);
        self.encoder_notice = None;
        self.stage = Stage::Connecting;
        self.timing = None;
        self.seen = false;
        self.dropped = None;
        self.over = None;
    }

    fn mac(&self) -> bool {
        matches!(
            self.target.os.to_ascii_lowercase().as_str(),
            "macos" | "darwin"
        )
    }

    fn map_command(&self) -> bool {
        cfg!(target_os = "macos")
            && self.choices.cmd_is_ctrl
            && self.target.os.eq_ignore_ascii_case("windows")
    }

    pub fn unfold(&mut self, part: Part) {
        self.part = Some(part);
    }

    fn leave(&mut self, now: f32) {
        if matches!(self.stage, Stage::Leaving { .. }) {
            return;
        }
        self.release();
        self.show_panel(false, now);
        let faded = !matches!(self.stage, Stage::Live { .. } | Stage::Retrying);
        // Turning back halfway starts from the size it has reached.
        let grown = unit((now - self.opened) / GROW);
        let at = if faded {
            now - GROW * (1. - grown)
        } else {
            now
        };
        self.stage = Stage::Leaving { at, faded };
        if faded {
            self.stream = None;
        }
    }

    fn live(&self) -> bool {
        matches!(self.stage, Stage::Live { .. })
    }

    /// The desktop has started to appear. A fast answer still waits for the tile to finish.
    fn arrived(&self, now: f32) -> bool {
        matches!(self.stage, Stage::Live { at } if now >= at)
    }

    fn send(&self, bytes: &[u8]) {
        if let Some(stream) = &self.stream {
            stream.send(bytes);
        }
    }

    fn release(&mut self) {
        self.game_mouse(false);
        for bytes in self.input.release() {
            self.send(&bytes);
        }
    }

    fn locked(&self) -> bool {
        #[cfg(any(target_os = "macos", windows))]
        return self.game.lock.is_active();
        #[cfg(not(any(target_os = "macos", windows)))]
        false
    }

    fn game_mouse(&mut self, on: bool) {
        #[cfg(any(target_os = "macos", windows))]
        {
            if on == self.game.lock.is_active() {
                return;
            }
            if on {
                let Some(link) = self.stream.as_ref().and_then(Stream::link).cloned() else {
                    return;
                };
                for bytes in self.input.release() {
                    link.send_input_slice(&bytes);
                }
                self.game.lock.lock(Some(&link), self.side_buttons);
                if self.game.lock.is_active() {
                    self.game.relay = self.game.lock.shared_deltas().and_then(|deltas| {
                        crate::relative_mouse_relay::RelativeMouseRelay::start(deltas, link)
                    });
                    self.panel = false;
                }
            } else {
                self.game.relay = None;
                let down = self.game.lock.unlock();
                for (button, down) in down.into_iter().enumerate() {
                    if down {
                        self.send(&encode_pointer_button_relative_array(false, button as u8));
                    }
                }
            }
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        let _ = on;
    }

    /// Where the pointer is on the other desktop, from 0 to 1.
    fn place(&self, at: (f32, f32)) -> (f64, f64) {
        let size = self.stream.as_ref().and_then(Stream::size);
        let (x, y) = size.map_or((0.5, 0.5), |video| {
            on_video(at, (self.width(), self.window.get().1), video)
        });
        (f64::from(unit(x)), f64::from(unit(y)))
    }

    /// Whether the pointer is on the picture and not on the black beside it.
    fn over_picture(&self) -> bool {
        let Some(video) = self.stream.as_ref().and_then(Stream::size) else {
            return false;
        };
        let (x, y) = on_video(self.pointer, (self.width(), self.window.get().1), video);
        (0. ..=1.).contains(&x) && (0. ..=1.).contains(&y)
    }

    /// How far the controls are out, from 0 to 1.
    fn out(&self, now: f32) -> f32 {
        let t = Easing::cubic(0.32, 0.72, 0., 1.).eval(unit((now - self.panel_at) / SLIDE));
        if self.panel { t } else { 1. - t }
    }

    pub fn show_panel(&mut self, on: bool, now: f32) {
        if on != self.panel {
            self.panel = on;
            self.panel_at = now;
        }
    }

    /// The width the desktop has to itself once the controls have settled.
    fn width(&self) -> f32 {
        let w = self.window.get().0;
        if self.panel { (w - PANEL).max(1.) } else { w }
    }

    /// The controls and their handle take the pointer from the other desktop.
    fn over_controls(&self) -> bool {
        let (x, y) = self.pointer;
        let (edge, h) = (self.width(), self.window.get().1);
        x >= edge || (x >= edge - HANDLE.0 && (y - h / 2.).abs() <= HANDLE.1 / 2.)
    }

    fn choose(&mut self, choices: Choices) {
        if let Some(stream) = &self.stream {
            stream.choose(choices.clone());
        }
        self.choices = choices;
    }

    pub fn tick(&mut self, now: f32) -> bool {
        let mut changed = false;
        while let Some(update) = self.stream.as_ref().and_then(Stream::next) {
            changed = true;
            match update {
                Update::Host {
                    os,
                    displays,
                    sound,
                    images,
                    records,
                    bypasses,
                    side_buttons,
                    av2,
                    shares,
                } => {
                    self.records = records;
                    self.bypasses = bypasses;
                    self.side_buttons = side_buttons;
                    self.images = images;
                    self.av2 = av2;
                    self.shares = shares;
                    self.target.os = os;
                    self.displays = displays;
                    self.has_sound = sound;
                }
                Update::Showing => {
                    self.seen = true;
                    self.dropped = None;
                    match self.stage {
                        Stage::Connecting => {
                            let at = now.max(self.opened + GROW + 0.1);
                            self.stage = Stage::Live { at };
                        }
                        Stage::Retrying => self.stage = Stage::Live { at: now - FADE },
                        _ => {}
                    }
                }
                Update::Dropped(reason) => {
                    self.timing = None;
                    self.release();
                    if self.live() {
                        self.stage = Stage::Retrying;
                    }
                    self.dropped = Some(reason);
                }
                Update::Ended(reason) => self.stop(&reason, now),
                Update::Cursor(pos, image) => {
                    use base64::Engine;
                    if let Some(img) = image {
                        if !(1..=128).contains(&img.width)
                            || !(1..=128).contains(&img.height)
                            || img.rgba.len() > 88_000
                            || img.hot[0] >= img.width
                            || img.hot[1] >= img.height
                        {
                            continue;
                        }
                        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(img.rgba)
                        else {
                            continue;
                        };
                        if bytes.len() != (img.width * img.height * 4) as usize {
                            continue;
                        }
                        let pixels = rune::Pixels::new();
                        pixels.set(img.width, img.height, bytes);
                        self.cursor_image = Some((
                            pixels,
                            img.hot.map(|n| n as f32),
                            img.width as f32,
                            img.height as f32,
                        ));
                    }
                    if pos.is_none() || self.cursor_image.is_some() {
                        self.remote_cursor = Some(pos);
                    }
                }
                Update::ActiveCodec(codec) => self.active_codec = Some(codec),
                Update::EncoderNotice(notice) => {
                    self.encoder_notice = notice.map(|text| (text, now + 5.));
                }
                Update::Timing(line) => self.timing = Some(line),
                Update::Stats(line) => self.stats = Some(line),
                Update::Outputs(outputs, chosen) => {
                    self.outputs = outputs;
                    self.output = chosen;
                }
                Update::Log(log) => {
                    // The other computer can also start this by itself.
                    self.choices.log = log == Log::On;
                    self.choices.picture.unlimited &= log == Log::On;
                    self.log = (log, now);
                }
                Update::ClipboardImage => {
                    if self.choices.copy_back {
                        // The next paste must not think the old text is still there.
                        self.sent_clipboard = None;
                        self.pull = self.image_job("pull-image");
                    }
                }
                Update::Clipboard(text) => {
                    if self.choices.copy_back {
                        self.copied = Some(text);
                    }
                }
            }
        }
        if self.stage == Stage::Connecting
            && !self.seen
            && now - self.opened > PATIENCE
            && let Some(reason) = self.dropped.take()
        {
            self.stop(&reason, now);
            changed = true;
        }
        if self.log.0 == Log::Starting && now - self.log.1 > ANSWER {
            self.choices.log = false;
            self.log = (Log::Failed, now);
            changed = true;
        }
        if let Some(report) = self.report.as_ref().and_then(Job::poll) {
            self.report = None;
            changed = true;
            // Our own half is worth having even when the other computer keeps quiet.
            let theirs = report.unwrap_or_else(|| "The other computer sent no report.".into());
            self.copied = Some(format!("{}\n\n# Host\n\n{theirs}", self.ours()));
            self.did = Some(("report", now));
        }
        if let Some(path) = self.fetch.as_ref().and_then(Job::poll) {
            self.fetch = None;
            changed = true;
            let what = match path.as_deref().map(str::trim) {
                None => "fetch-failed",
                Some("") => "fetch-none",
                Some(path) => {
                    crate::settings::show_file(path.as_ref());
                    "fetch"
                }
            };
            self.did = Some((what, now));
        }
        if let Some((_, until)) = &mut self.encoder_notice
            && *until > 0.
            && now >= *until
        {
            *until = 0.;
            changed = true;
        }
        if self.did.is_some_and(|(_, at)| now - at > 2.) {
            self.did = None;
            changed = true;
        }
        if self.pull.as_ref().is_some_and(|job| job.poll().is_some()) {
            self.pull = None;
        }
        if let Some((job, button)) = &self.push
            && let Some(sent) = job.poll()
        {
            if *button {
                self.did = Some((if sent { "clipboard" } else { "no-clipboard" }, now));
            }
            self.push = None;
            changed = true;
            self.paste_now();
        }
        if let Some((at, _)) = &self.input.paste
            && now >= *at
        {
            self.paste_now();
        }
        changed
    }

    fn ours(&self) -> String {
        recorder::report(&format!(
            "Connected to: {}\nStream: {}\nSettings: {:?}",
            self.target.os,
            self.stats.as_deref().unwrap_or("no numbers yet"),
            self.choices,
        ))
    }

    fn stop(&mut self, reason: &str, now: f32) {
        if matches!(self.stage, Stage::Leaving { .. } | Stage::Stopped { .. }) {
            return;
        }
        self.release();
        self.show_panel(false, now);
        self.stream = None;
        self.stage = Stage::Stopped {
            // Let the tile finish growing before it turns into a message.
            at: now.max(self.opened + GROW),
            trouble: explain(reason, &self.target.name),
        };
    }

    fn image_job(&self, what: &'static str) -> Option<Job<bool>> {
        let base = self.stream.as_ref().and_then(Stream::base)?;
        Some(Job::run(move || helper::ask(&[what, &base], &[]).is_some()))
    }

    fn paste_now(&mut self) {
        if let Some((_, keys)) = self.input.paste.take() {
            for key in keys {
                self.send(&key);
            }
        }
    }

    /// Whether something on screen is still moving on its own.
    pub fn moving(&self, now: f32) -> bool {
        if now < self.panel_at + SLIDE + 0.05 {
            return true;
        }
        match self.stage {
            Stage::Connecting | Stage::Retrying | Stage::Leaving { .. } => true,
            Stage::Live { at } => now < at + FADE + 0.05,
            Stage::Stopped { at, .. } => now < at + 0.8,
        }
    }

    /// Seconds until something has to happen without any input.
    pub fn wait(&self, now: f32) -> Option<f32> {
        let paste = self.input.paste.as_ref().map(|(at, _)| (at - now).max(0.));
        let watching = self.report.is_some()
            || self.fetch.is_some()
            || self.pull.is_some()
            || self.did.is_some()
            || matches!(self.log.0, Log::Starting | Log::Saving);
        let until = self
            .encoder_notice
            .map(|(_, at)| at - now)
            .filter(|delay| *delay > 0.);
        // Paste as soon as the picture is there.
        let pushing = self.push.is_some().then_some(0.02);
        pushing.or(paste).or(watching.then_some(0.2)).or(until)
    }

    pub fn done(&self, now: f32) -> bool {
        matches!(self.stage, Stage::Leaving { at, faded }
            if now - at > GROW + if faded { 0. } else { LEAVE_FADE })
    }

    /// How large the tile is: 0 on the desk, 1 filling the window.
    fn grown(&self, now: f32) -> f32 {
        let curve = Easing::cubic(0.65, 0., 0.15, 1.);
        match self.stage {
            Stage::Leaving { at, faded } => {
                let at = if faded { at } else { at + LEAVE_FADE };
                1. - curve.eval(unit((now - at) / GROW))
            }
            _ => curve.eval(unit((now - self.opened) / GROW)),
        }
    }

    /// How much of the home screen is visible behind.
    pub fn home(&self, now: f32) -> f32 {
        match self.stage {
            Stage::Leaving { at, faded } => {
                let at = at + if faded { 0. } else { LEAVE_FADE };
                unit((now - at - 0.3) / 0.6)
            }
            _ => 1. - unit((now - self.opened) / 0.3),
        }
    }
}

fn act(s: &mut State, tx: &mut Tx, what: Shortcut) {
    let now = tx.clock() as f32;
    s.flow.time = now;
    let Some(v) = &mut s.viewer else { return };
    match what {
        Shortcut::Release => v.release(),
        Shortcut::Disconnect => {
            v.leave(now);
            if std::mem::take(&mut v.full_screen) {
                tx.set_full_screen(false);
            }
            // The tile it shrinks back into may have changed since.
            s.home.enter(now - 2.);
        }
        Shortcut::FullScreen => {
            v.full_screen = !v.full_screen;
            tx.set_full_screen(v.full_screen);
        }
        Shortcut::Panel => {
            v.game_mouse(false);
            let on = !v.panel;
            v.show_panel(on, now);
        }
        Shortcut::Stats => pick(s, |choices| choices.show_stats = !choices.show_stats),
        Shortcut::GameMouse => {
            let on = !v.locked();
            v.game_mouse(on);
        }
    }
    tx.wake_after(std::time::Duration::ZERO);
}

pub fn poll(s: &mut State, now: f32, tx: &mut Tx) -> bool {
    let Some(v) = &mut s.viewer else {
        return false;
    };
    let mut changed = v.tick(now);
    if v.resize.settled(tx.clock()) {
        // Use the full window. Opening the temporary sidebar should not
        // change encoder dimensions twice.
        if let Some(size) = s.viewport.get() {
            let picture = &mut v.choices.picture;
            let previous = (picture.dimensions(), picture.frame_limit());
            picture.viewport = Some(size);
            picture.display_fps = crate::refresh::fps().or(picture.display_fps);
            if previous != (picture.dimensions(), picture.frame_limit())
                && let Some(stream) = &v.stream
            {
                stream.choose(v.choices.clone());
            }
        }
    } else if let Some(due) = v.resize.0 {
        tx.wake_at(due);
    }
    if let Some(text) = v.copied.take() {
        // It is there already, so a paste has no need to send it.
        v.sent_clipboard = Some(text.clone());
        tx.copy(text);
    }
    let os = v.target.os.clone();
    if changed && !os.is_empty() {
        s.home.learn(&v.target.key, &os);
    }
    if v.enlarge && v.arrived(now) {
        v.enlarge = false;
        v.full_screen = true;
        tx.set_full_screen(true);
    }
    if v.done(now) {
        s.viewer = None;
        return true;
    }
    if v.moving(now) {
        changed = true;
        tx.instant();
        tx.wake_after(std::time::Duration::ZERO);
    } else if let Some(wait) = v.wait(now) {
        tx.wake_after(std::time::Duration::from_secs_f32(wait));
        changed = true;
    }
    changed
}

/// Where a trackpad scroll is going. Fingers never move perfectly straight, and macOS hides that
/// inside its own scroll views. Windows would also scroll sideways, or not at all where it can't.
#[derive(Default)]
struct Heading {
    across: f64,
    along: f64,
    at: f64,
}

impl Heading {
    fn straighten(&mut self, dx: f64, dy: f64, now: f64) -> (f64, f64) {
        if now - self.at > 0.25 {
            (self.across, self.along) = (0., 0.);
        }
        self.at = now;
        // The last few events decide, so a scroll can still turn a corner.
        self.across = self.across * 0.85 + dx.abs();
        self.along = self.along * 0.85 + dy.abs();
        let (x, y) = (self.across, self.along);
        let starting = x + y < 8.;
        if x < y * 0.6 || starting && x < y * 2. {
            (0., dy)
        } else if y < x * 0.6 || starting {
            (dx, 0.)
        } else {
            // Clearly diagonal, such as moving around a map.
            (dx, dy)
        }
    }
}

/// Input goes to the other computer straight from the window, before any layout or drawing.
pub fn on_window_event(s: &mut State, event: &WindowEvent, tx: &mut Tx) -> bool {
    let now = tx.clock() as f32;
    let Some(v) = &mut s.viewer else {
        if let WindowEvent::Key(key) = event
            && key.pressed
            && code(&key.physical_key).as_deref() == Some("Escape")
        {
            return crate::settings::back(s, now, tx);
        }
        return false;
    };
    if matches!(
        event,
        WindowEvent::Resized { .. }
            | WindowEvent::ScaleFactorChanged { .. }
            | WindowEvent::ScreenChanged
            | WindowEvent::Moved { .. }
            | WindowEvent::Focused(true)
    ) {
        let due = v.resize.schedule(tx.clock());
        tx.wake_at(due);
        return false;
    }
    if let WindowEvent::Focused(focused) = event {
        if !focused {
            v.release();
        }
        return false;
    }
    if !v.arrived(now) && v.stage != Stage::Retrying {
        return false;
    }
    // The frozen picture can't be clicked, but the way out can.
    if v.stage == Stage::Retrying && !matches!(event, WindowEvent::Key(_)) {
        return false;
    }
    match event {
        WindowEvent::Key(key) => {
            let Some(code) = code(&key.physical_key) else {
                return false;
            };
            // Alt+F4 closes this window, as in every other app.
            if code == "F4" && key.mods.alt {
                return false;
            }
            if let Some(what) = shortcut(key, &code) {
                if key.pressed && !key.repeat {
                    if !matches!(what, Shortcut::GameMouse | Shortcut::Release) {
                        v.release();
                    }
                    act(s, tx, what);
                }
                return true;
            }
            let name = name(key, &code);
            let mapped = if code == "ControlLeft" && v.choices.ctrl_is_cmd && v.mac() {
                ("MetaLeft", "Meta")
            } else if code == "MetaLeft" && v.map_command() {
                ("ControlLeft", "Control")
            } else {
                (code.as_str(), name.as_str())
            };
            // Only transfer text for a shortcut that actually pastes on the host.
            let modifier = if v.mac() { "Meta" } else { "Control" };
            let paste = code == "KeyV"
                && !key.mods.alt
                && v.input
                    .keys
                    .values()
                    .any(|(held, _, _)| held.starts_with(modifier));
            if paste && key.pressed && !key.repeat && v.live() {
                paste_to(tx);
            }
            let bytes = v
                .input
                .mapped_key(&code, mapped, key.pressed, key.repeat, now);
            if let Some(bytes) = bytes {
                if paste && key.pressed && !key.repeat {
                    v.input.paste = Some((now + PASTE_WAIT, vec![bytes]));
                    tx.wake_after(std::time::Duration::from_secs_f32(PASTE_WAIT));
                } else if v.push.is_some()
                    && let Some((_, keys)) = &mut v.input.paste
                {
                    // Letting go of the shortcut must not paste before the picture is there.
                    keys.push(bytes);
                } else {
                    // Nothing may overtake a paste that is still waiting.
                    v.paste_now();
                    v.send(&bytes);
                }
            }
            #[cfg(any(target_os = "macos", windows))]
            v.game.lock.ui_handled_input();
            tx.live_only();
            true
        }
        WindowEvent::PointerMoved { x, y, .. } => {
            v.pointer = (*x, *y);
            if v.locked() {
                tx.live_only();
                return true;
            }
            // A drag that began on the desktop keeps going over the controls.
            let over = v.over_controls() && !v.input.buttons.contains(&true);
            // The window has to see the way across, or the cursor keeps its last shape.
            let crossed = v.over.replace(over) != Some(over);
            if over {
                return false;
            }
            let (x, y) = v.place(v.pointer);
            v.send(&encode_pointer_move_array(x, y));
            if crossed {
                return false;
            }
            tx.live_only();
            true
        }
        WindowEvent::PointerButton {
            button,
            pressed,
            position,
            ..
        } => {
            if let Some(at) = position {
                v.pointer = *at;
            }
            let button = match button {
                PointerButton::Primary => 0u8,
                PointerButton::Middle => 1,
                PointerButton::Secondary => 2,
                PointerButton::Back if v.side_buttons => 3,
                PointerButton::Forward if v.side_buttons => 4,
                _ => return true,
            };
            #[cfg(any(target_os = "macos", windows))]
            if v.game.lock.sends_buttons() {
                v.game.lock.ui_reached_click(button, *pressed);
                tx.live_only();
                return true;
            }
            let held = &mut v.input.buttons[usize::from(button)];
            if *pressed {
                if v.over_controls() {
                    return false;
                }
                if !v.locked() && !v.over_picture() {
                    return true;
                }
                v.input.buttons[usize::from(button)] = true;
            } else if !std::mem::take(held) {
                // Its press went to the controls.
                return false;
            }
            let (x, y) = v.place(v.pointer);
            if v.locked() {
                v.send(&encode_pointer_button_relative_array(*pressed, button));
            } else {
                v.send(&encode_pointer_button_array(*pressed, button, x, y));
            }
            tx.live_only();
            true
        }
        WindowEvent::Wheel { delta, .. } => {
            if v.over_controls() && !v.locked() {
                return false;
            }
            // Positive deltas move content down or right, the opposite of scrolling down.
            let (dx, dy) = match delta {
                WheelDelta::Lines { dx, dy } => (
                    -f64::from(*dx) * PIXELS_PER_NOTCH,
                    -f64::from(*dy) * PIXELS_PER_NOTCH,
                ),
                WheelDelta::Points { dx, dy } => (-f64::from(*dx), -f64::from(*dy)),
                _ => return true,
            };
            if !dx.is_finite() || !dy.is_finite() || (dx == 0. && dy == 0.) {
                return true;
            }
            let (dx, dy) = if matches!(delta, WheelDelta::Points { .. }) {
                v.heading.straighten(dx, dy, tx.clock())
            } else {
                (dx, dy)
            };
            if dx == 0. && dy == 0. {
                return true;
            }
            let speed = f64::from(v.choices.scroll_speed) / 100.;
            let limit = |d: f64| (d * speed).clamp(-2400., 2400.);
            let (mut dx, mut dy) = (limit(dx), limit(dy));
            if matches!(delta, WheelDelta::Points { .. })
                && v.target.os.eq_ignore_ascii_case("windows")
            {
                // Rune sends logical points. Match the size of the displayed desktop, then
                // carry the fractional part of each Windows wheel unit across events.
                let scale = v
                    .stream
                    .as_ref()
                    .and_then(Stream::size)
                    .map_or(1., |(w, h)| {
                        f64::from((w / v.width()).max(h / v.window.get().1).clamp(1., 4.))
                    });
                let units = |points: f64, carry: &mut f64| {
                    let raw = (points * scale * 1.2 + *carry).clamp(-2400., 2400.);
                    *carry = raw - raw.round();
                    raw.round() / 1.2
                };
                dx = units(dx, &mut v.wheel_remainder.0);
                dy = units(dy, &mut v.wheel_remainder.1);
                if dx == 0. && dy == 0. {
                    return true;
                }
            }
            let (bytes, len) = if v.locked() {
                encode_wheel_relative_stack(dx, dy)
            } else {
                let (x, y) = v.place(v.pointer);
                encode_wheel_stack(x, y, dx, dy)
            };
            v.send(&bytes[..len]);
            #[cfg(any(target_os = "macos", windows))]
            v.game.lock.ui_handled_input();
            tx.live_only();
            true
        }
        _ => false,
    }
}

/// The clipboard only leaves this computer when the user pastes into the other one.
fn paste_to(tx: &mut Tx) {
    tx.read_clipboard(|s: &mut State, clipboard, tx| {
        let Some(v) = &mut s.viewer else { return };
        let text = clipboard.text();
        if !text.is_empty()
            && v.sent_clipboard.as_deref() != Some(text)
            && let Some(stream) = &v.stream
        {
            stream.send_clipboard(text.to_owned());
            v.sent_clipboard = Some(text.to_owned());
        } else if text.is_empty()
            && v.images
            && v.input.paste.is_some()
            && let Some(job) = v.image_job("push-image")
        {
            if let Some((at, _)) = &mut v.input.paste {
                *at = tx.clock() as f32 + IMAGE_WAIT;
            }
            v.push = Some((job, false));
            v.sent_clipboard = None;
            tx.wake_after(std::time::Duration::ZERO);
        }
    });
}

pub fn render(mut root: El, w: f32, h: f32, s: &State) -> El {
    let Some(v) = &s.viewer else { return root };
    v.window.set((w, h));
    let now = s.flow.time;
    let grown = v.grown(now);
    let ([tx, ty, tw, th], radius, mark) = home::spot(s, &v.target.key, w, h);
    let mix = |a: f32, b: f32| a + (b - a) * grown;
    let out = v.out(now);
    let room = w - PANEL * out;
    let cover = match v.stage {
        Stage::Live { at } => 1. - unit((now - at) / FADE),
        Stage::Leaving { at, faded: false } => unit((now - at) / LEAVE_FADE),
        Stage::Retrying => 0.,
        _ => 1.,
    };
    if cover < 1.
        && let Some(stream) = &v.stream
    {
        root = root.child(
            el().key("desktop")
                .size(room, h)
                .absolute(0., 0.)
                .fill(Color::BLACK)
                .native_surface(&stream.surface, SurfaceFit::Fit)
                .hit()
                // Older Windows hosts send no cursor. Keep local feedback for them.
                .cursor(
                    if (v.mac() || v.remote_cursor.is_some()) && v.arrived(now) {
                        Cursor::Hidden
                    } else {
                        Cursor::Default
                    },
                ),
        );
        if let Some(Some([x, y])) = v.remote_cursor
            && let Some((pixels, hot, cw, ch)) = &v.cursor_image
            && let Some((vw, vh)) = stream.size()
            && v.arrived(now)
            && (0. ..=1.).contains(&x)
            && (0. ..=1.).contains(&y)
        {
            let fit = (room / vw).min(h / vh);
            let scale = fit.clamp(0.55, 1.5);
            root = root.child(
                el().key("remote-cursor")
                    .pixels(pixels)
                    .size(cw * scale, ch * scale)
                    .absolute(
                        room * 0.5 + (x - 0.5) * vw * fit - hot[0] * scale,
                        h * 0.5 + (y - 0.5) * vh * fit - hot[1] * scale,
                    ),
            );
        }
        if v.stage == Stage::Retrying {
            root = root.child(
                el().key("dim")
                    .size(room, h)
                    .absolute(0., 0.)
                    .fill(Color::BLACK.alpha(0.55)),
            );
        }
    }
    let stopped = match &v.stage {
        Stage::Stopped { at, .. } => unit((now - at) / 0.4),
        _ => 0.,
    };
    if cover > 0. {
        let icon = mix(mark, 76.);
        // A slow breath from the moment the tile is full size.
        let breath = match v.stage {
            Stage::Connecting | Stage::Live { .. } if grown >= 1. => {
                let t = (now - v.opened - GROW).max(0.) / 1.5;
                0.675 + 0.325 * (t * std::f32::consts::TAU).cos()
            }
            _ => 1.,
        };
        root = root.child(
            el().key("tile-full")
                .size(mix(tw, w), mix(th, h))
                .absolute(mix(tx, 0.), mix(ty, 0.))
                .center()
                .radius(mix(radius, 0.))
                .fill(Color::srgb(0x0b0b0b))
                .border(1., Color::srgb(0x2c2c2b).alpha(1. - grown))
                .opacity(cover)
                .child(
                    home::icon(&v.target.os, icon, Color::srgb(0xf5f5f4))
                        .opacity(breath * (1. - stopped)),
                ),
        );
    }
    if let Stage::Stopped { trouble, .. } = &v.stage {
        root = root.child(message(w, h, trouble).opacity(stopped));
    }
    let waiting = matches!(v.stage, Stage::Connecting | Stage::Live { .. }) && !v.arrived(now);
    if waiting || v.stage == Stage::Retrying {
        let (copy, enter, top) = if waiting {
            let since = now - v.opened - GROW;
            let fade = match v.stage {
                Stage::Live { at } => unit((at - now) / 0.2),
                _ => 1.,
            };
            let copy = if now - v.opened > SLOW {
                "Still trying to reach"
            } else if v.target.offline {
                "Trying to reach"
            } else {
                "Connecting to"
            };
            (copy, unit(since / 0.35).min(fade), h / 2. + 64.)
        } else {
            ("Reconnecting to", 1., h / 2. - 42.)
        };
        root = root.child(
            waiting_for(room, format!("{copy} {}", v.target.name), waiting, top).opacity(enter),
        );
    }
    if v.arrived(now) || v.stage == Stage::Retrying {
        if !v.locked() {
            root = root.child(handle(room, h, v));
        }
        if out > 0. {
            root = root.child(panel(w - PANEL * out, h, v));
        }
    }
    if v.live()
        && room >= 320.
        && let Some((notice, until)) = v.encoder_notice
        && now < until
    {
        root = root.child(
            el().key("encoder-notice")
                .absolute(14., 14.)
                .px(10.)
                .h(30.)
                .center()
                .radius(7.)
                .fill(Color::srgba(0x0b0c10e6))
                .child(line(notice, 13., 400., 0xffd18a)),
        );
    }
    if v.choices.show_stats
        && room >= 380.
        && v.live()
        && let Some(stats) = &v.stats
    {
        let narrow = room < 720.;
        let label = if narrow {
            stats.replacen(" · RTT", "\nRTT", 1)
        } else {
            stats.clone()
        };
        let height = if narrow { 44. } else { 26. };
        root = root.child(
            el().key("stats")
                .absolute(14., h - height - 14.)
                .px(10.)
                .h(height)
                .center()
                .radius(7.)
                .fill(Color::srgba(0x0b0c10e6))
                .child(
                    text(label)
                        .font(TextStyle::new(12., 400.).mono())
                        .color(Color::srgb(0xcfd3de)),
                ),
        );
    }
    root
}

fn message(w: f32, h: f32, trouble: &Trouble) -> El {
    el().key("trouble")
        .size(w, h)
        .absolute(0., 0.)
        .center()
        .child(
            col()
                .center()
                .gap(10.)
                .child(
                    text(trouble.title.clone())
                        .max_w(w - 48.)
                        .max_lines(2)
                        .font(TextStyle::new(28., 400.).tracking(-0.9))
                        .color(Color::WHITE),
                )
                .child(
                    text(trouble.detail)
                        .max_w(w - 48.)
                        .font(TextStyle::new(15., 400.).tracking(-0.14))
                        .color(Color::srgb(0xa9a8a5)),
                )
                .child(
                    row()
                        .pt(14.)
                        .gap(10.)
                        .child(home::small("Back", false).key("trouble-back").on_press(
                            |s: &mut State, tx: &mut Tx| act(s, tx, Shortcut::Disconnect),
                        ))
                        .child(
                            home::small(trouble.again, true)
                                .key("trouble-again")
                                .on_press(|s: &mut State, tx: &mut Tx| {
                                    let now = tx.clock() as f32;
                                    s.flow.time = now;
                                    if let Some(v) = &mut s.viewer {
                                        v.again(now);
                                    }
                                }),
                        ),
                ),
        )
}

fn line(copy: impl Into<String>, size: f32, weight: f32, color: u32) -> El {
    text(copy.into())
        .max_lines(1)
        .font(TextStyle::new(size, weight).tracking(-0.14))
        .color(Color::srgb(color))
}

/// Who it is waiting for, and the way out.
fn waiting_for(w: f32, copy: String, connecting: bool, top: f32) -> El {
    el().key("waiting").w(w).absolute(0., top).center().child(
        col()
            .center()
            .gap(18.)
            .child(line(copy, 16., 400., 0xf5f5f4).max_w((w - 48.).max(1.)))
            .child(
                home::small(if connecting { "Cancel" } else { "Disconnect" }, false)
                    .key("waiting-out")
                    .on_press(|s: &mut State, tx: &mut Tx| act(s, tx, Shortcut::Disconnect)),
            ),
    )
}

fn handle(edge: f32, h: f32, v: &Viewer) -> El {
    let (w, tall) = HANDLE;
    let mark = if v.panel {
        [[7., 26.], [12., 32.], [7., 38.]]
    } else {
        [[12., 26.], [7., 32.], [12., 38.]]
    };
    let chevron = Shape::new()
        .stroke([mark[0], mark[1]], 1.75, Color::WHITE)
        .stroke([mark[1], mark[2]], 1.75, Color::WHITE);
    el().key("handle")
        // Its square side is tucked under the controls, or past the edge of the window.
        .size(w + 9., tall)
        .absolute(edge - w, (h - tall) / 2.)
        .radius(9.)
        .fill(Color::srgba(0x0b0c1099))
        .hover_fill(Color::srgb(0x3a3937))
        .cursor(Cursor::Pointer)
        .role("button")
        .label(if v.panel {
            "Hide controls"
        } else {
            "Show controls"
        })
        .child(canvas(chevron).size(w, tall).opacity(0.85))
        .on_press(|s: &mut State, tx: &mut Tx| act(s, tx, Shortcut::Panel))
}

/// Everything there is to change while connected.
fn panel(x: f32, h: f32, v: &Viewer) -> El {
    let mut body = col()
        .w(WIDE)
        .child(
            line(v.target.name.clone(), 20., 400., 0xf5f5f4)
                .max_w(WIDE)
                .help_when_truncated(v.target.name.clone()),
        )
        .child(el().h(14.))
        .child(switch("Full screen", v.full_screen, |s, tx| {
            act(s, tx, Shortcut::FullScreen)
        }));
    if v.has_sound {
        body = body.child(switch("Sound", v.choices.sound, |s, _| {
            pick(s, |choices| choices.sound = !choices.sound)
        }));
    }
    body = body
        .child(switch("Show stats", v.choices.show_stats, |s, tx| {
            act(s, tx, Shortcut::Stats)
        }))
        .child(switch(
            "Copy to this computer",
            v.choices.copy_back,
            |s, _| pick(s, |choices| choices.copy_back = !choices.copy_back),
        ))
        .child(action(
            "clipboard",
            if v.push.as_ref().is_some_and(|(_, button)| *button) {
                "Sending…"
            } else if did(v, "clipboard") {
                "Sent"
            } else if did(v, "no-clipboard") && v.images {
                "Nothing to send yet"
            } else if did(v, "no-clipboard") {
                "No text copied yet"
            } else {
                "Send my clipboard"
            },
            |_, tx| {
                send_clipboard(tx);
            },
        ))
        .child(el().h(8.));

    let part = |part: Part, title, value: String, inside: fn(&Viewer) -> El| {
        let open = v.part == Some(part);
        let head = fold(title, value, open, part);
        let mut whole = col().w(WIDE).key(title).child(head);
        if open {
            whole = whole.child(el().pb(12.).child(inside(v)));
        }
        whole
    };
    body = body.child(part(
        Part::Picture,
        "Picture",
        v.choices.picture.preset().into(),
        picture,
    ));
    let current = |list: &[(String, String)], id: Option<&String>| {
        let found = id.and_then(|id| list.iter().find(|item| item.0 == *id));
        found.map_or(String::new(), |item| item.1.clone())
    };
    if v.displays.len() > 1 {
        let id = v
            .choices
            .display
            .as_ref()
            .or(v.displays.first().map(|d| &d.0));
        body = body.child(part(
            Part::Screen,
            "Screen",
            current(&v.displays, id),
            screens,
        ));
    }
    let mouse = if v.locked() { "Game" } else { "Desktop" };
    body = body.child(part(
        Part::Mouse,
        "Mouse and scroll",
        mouse.into(),
        mouse_part,
    ));
    if !v.outputs.is_empty() {
        let name = current(&v.outputs, v.output.as_ref());
        body = body.child(part(Part::Output, "Plays on", name, outputs));
    }
    let count = stream::pads().len();
    let value = if count == 0 {
        "None".into()
    } else {
        count.to_string()
    };
    body = body.child(part(Part::Pads, "Controllers", value, pads));
    body = body.child(part(Part::Keys, "Special keys", String::new(), keys));
    let value = match v.log.0 {
        Log::On => "Recording",
        Log::Saving => "Saving",
        _ => "",
    };
    body = body.child(part(Part::Logs, "Logs", value.into(), logs));

    el().key("panel")
        .size(PANEL, h)
        .absolute(x, 0.)
        .fill(Color::srgb(0x141413))
        .child(
            col()
                .key("panel-body")
                .size(PANEL, (h - 74.).max(1.))
                .absolute(0., 0.)
                .scroll(rune::ScrollSpec::default())
                .child(col().px(16.).pt(22.).pb(16.).child(body)),
        )
        .child(
            home::small("Disconnect", true)
                .key("disconnect")
                .size(WIDE, 42.)
                .absolute(16., h - 58.)
                .on_press(|s: &mut State, tx: &mut Tx| act(s, tx, Shortcut::Disconnect)),
        )
}

fn picture(v: &Viewer) -> El {
    let p = &v.choices.picture;
    let mut body = col().w(WIDE).gap(2.);
    if let Some((notice, _)) = v.encoder_notice {
        body = body.child(hint(notice));
    }
    for (name, about, fps) in PRESETS {
        body = body.child(option(name, about, p.preset() == name).on_press(
            move |s: &mut State, _: &mut Tx| {
                pick(s, |choices| {
                    choices.picture.full_resolution = false;
                    choices.picture.resolution = None;
                    choices.picture.fps = fps;
                    choices.picture.kbps = None;
                })
            },
        ));
    }
    const SIZES: [Option<(u32, u32)>; 5] = [
        None,
        Some((3840, 2160)),
        Some((2560, 1440)),
        Some((1920, 1080)),
        Some((1280, 720)),
    ];
    body = body.child(heading("Maximum resolution")).child(segments(
        "resolution",
        &["Fit", "4K", "1440", "1080", "720", "Max"],
        if p.full_resolution {
            Some(SIZES.len())
        } else {
            SIZES.iter().position(|size| *size == p.resolution)
        },
        |s, i, _| {
            pick(s, |choices| {
                choices.picture.full_resolution = i == SIZES.len();
                choices.picture.resolution = SIZES.get(i).copied().flatten();
            })
        },
    ));
    const FPS: [Option<u32>; 5] = [None, Some(240), Some(120), Some(60), Some(30)];
    const KBPS: [Option<u32>; 4] = [None, Some(20_000), Some(10_000), Some(5_000)];
    const CODEC: [&str; 4] = ["av1", "hevc", "h264", "av2"];
    let formats: &[&str] = if v.av2 || p.codec.as_deref() == Some("av2") {
        &["AV1", "HEVC", "H.264", "AV2 Lab"]
    } else {
        &["AV1", "HEVC", "H.264"]
    };
    body.child(heading("Frames per second"))
        .child(segments(
            "fps",
            &["Display", "240", "120", "60", "30"],
            FPS.iter().position(|fps| *fps == p.fps),
            |s, i, _| pick(s, |choices| choices.picture.fps = FPS[i]),
        ))
        .child(heading("Megabits per second"))
        .child(segments(
            "kbps",
            &["Max", "20", "10", "5"],
            KBPS.iter().position(|kbps| *kbps == p.kbps),
            |s, i, _| pick(s, |choices| choices.picture.kbps = KBPS[i]),
        ))
        .child(heading("Video format"))
        .child(segments(
            "codec",
            formats,
            CODEC
                .iter()
                .position(|codec| *codec == v.active_codec.or(p.codec.as_deref()).unwrap_or("av1")),
            |s, i, tx| {
                let codec = Some(CODEC[i].to_owned());
                let now = tx.clock() as f32;
                let Some(v) = &s.viewer else { return };
                if v.choices.picture.codec == codec && v.active_codec == codec.as_deref() {
                    return;
                }
                pick(s, |choices| choices.picture.codec = codec);
                // The format is settled while connecting, so this connects again.
                s.flow.time = now;
                if let Some(v) = &mut s.viewer {
                    v.again(now);
                }
            },
        ))
        .child(hint(
            "Changing the format reconnects. AV1 can use the host CPU if hardware encoding fails.",
        ))
}

fn screens(v: &Viewer) -> El {
    let mut body = col().w(WIDE).gap(2.);
    for (i, (id, name)) in v.displays.iter().enumerate() {
        let on = v
            .choices
            .display
            .as_ref()
            .map_or(i == 0, |chosen| chosen == id);
        let id = id.clone();
        body = body.child(option(name, "", on).key(format!("screen-{i}")).on_press(
            move |s: &mut State, _: &mut Tx| {
                let id = id.clone();
                pick(s, |choices| choices.display = Some(id))
            },
        ));
    }
    body
}

fn outputs(v: &Viewer) -> El {
    let mut body = col().w(WIDE).gap(2.);
    let ids = std::iter::once((None, "System default"))
        .chain(v.outputs.iter().map(|(id, name)| (Some(id), name.as_str())));
    for (i, (id, name)) in ids.enumerate() {
        let on = v.output.as_ref() == id;
        let id = id.cloned();
        body = body.child(option(name, "", on).key(format!("output-{i}")).on_press(
            move |s: &mut State, _: &mut Tx| {
                let id = id.clone();
                if let Some(v) = &mut s.viewer {
                    v.output = id.clone();
                }
                pick(s, |choices| choices.output = Some(id))
            },
        ));
    }
    body.child(hint("Where that computer plays its own sound."))
}

pub const SPEEDS: [u32; 5] = [50, 75, 100, 125, 150];

fn mouse_part(v: &Viewer) -> El {
    let speed = |now: u32| SPEEDS.iter().position(|s| *s == now);
    let mut body = col()
        .w(WIDE)
        .child(segments(
            "mouse",
            &["Desktop", "Game"],
            Some(usize::from(v.locked())),
            |s, i, tx| {
                if s.viewer.as_ref().is_some_and(|v| v.locked() != (i == 1)) {
                    act(s, tx, Shortcut::GameMouse)
                }
            },
        ))
        .child(hint(
            "Game holds the mouse. Ctrl Alt Shift G gives it back.",
        ))
        .child(heading("Scroll speed, percent"))
        .child(segments(
            "scroll",
            &["50", "75", "100", "125", "150"],
            speed(v.choices.scroll_speed),
            |s, i, _| pick(s, |choices| choices.scroll_speed = SPEEDS[i]),
        ))
        .child(heading("Game mouse speed, percent"))
        .child(segments(
            "pointer",
            &["50", "75", "100", "125", "150"],
            speed(v.choices.pointer_speed),
            |s, i, _| pick(s, |choices| choices.pointer_speed = SPEEDS[i]),
        ));
    if v.mac() {
        body = body
            .child(el().h(8.))
            .child(switch(
                "Ctrl works as Cmd",
                v.choices.ctrl_is_cmd,
                |s, _| {
                    if let Some(v) = &mut s.viewer {
                        v.release();
                    }
                    pick(s, |choices| choices.ctrl_is_cmd = !choices.ctrl_is_cmd)
                },
            ))
            .child(hint("The right Ctrl key stays Ctrl."));
    } else if cfg!(target_os = "macos") && v.target.os.eq_ignore_ascii_case("windows") {
        body = body
            .child(switch(
                "Cmd works as Ctrl",
                v.choices.cmd_is_ctrl,
                |s, _| {
                    if let Some(v) = &mut s.viewer {
                        v.release();
                    }
                    pick(s, |choices| choices.cmd_is_ctrl = !choices.cmd_is_ctrl)
                },
            ))
            .child(hint("Right Cmd sends the Windows key."));
    }
    body
}

fn pads(v: &Viewer) -> El {
    let pads = stream::pads();
    if pads.is_empty() {
        return hint("Plug one in or pair it. It works right away.");
    }
    let mut body = col().w(WIDE);
    for pad in pads {
        let slot = pad.slot;
        let battery = pad.battery.map_or(String::new(), |percent| {
            format!("{percent}%{}", if pad.charging { ", charging" } else { "" })
        });
        body = body
            .child(
                row()
                    .w(WIDE)
                    .h(30.)
                    .center_y()
                    .gap(8.)
                    .child(
                        line(pad.name.clone(), 14., 500., 0xf5f5f4)
                            .max_w(WIDE - 90.)
                            .help_when_truncated(pad.name),
                    )
                    .child(el().grow(1.))
                    .child(line(battery, 13., 400., 0x8b8a87)),
            )
            .child(heading("The other computer sees"));
        // Auto follows the real controller as closely as that computer can.
        for (kind, name) in [
            (0, "Match controller"),
            (3, "DualSense"),
            (2, "DualShock 4"),
            (1, "Xbox 360"),
        ] {
            body = body.child(
                option(name, "", v.choices.pads[slot] == kind)
                    .key(format!("pad-{slot}-{kind}"))
                    .on_press(move |s: &mut State, _: &mut Tx| {
                        pick(s, |choices| choices.pads[slot] = kind)
                    }),
            );
        }
    }
    body
}

fn keys(v: &Viewer) -> El {
    let mut body = col().w(WIDE).gap(2.);
    // The system keeps these for itself, so they can't be typed across.
    if v.mac() {
        body = body
            .child(action("spotlight", "Spotlight", |s, _| {
                chord(s, &[("MetaLeft", "Meta"), ("Space", " ")])
            }))
            .child(action("switch", "Switch app", |s, _| {
                chord(s, &[("MetaLeft", "Meta"), ("Tab", "Tab")])
            }))
            .child(action("quit", "Force Quit", |s, _| {
                chord(
                    s,
                    &[
                        ("MetaLeft", "Meta"),
                        ("AltLeft", "Alt"),
                        ("Escape", "Escape"),
                    ],
                )
            }));
    } else {
        body = body
            .child(action("start", "Start menu", |s, _| {
                chord(s, &[("MetaLeft", "Meta")])
            }))
            .child(action("switch", "Switch app", |s, _| {
                chord(s, &[("AltLeft", "Alt"), ("Tab", "Tab")])
            }))
            .child(action("tasks", "Task Manager", |s, _| {
                chord(
                    s,
                    &[
                        ("ControlLeft", "Control"),
                        ("ShiftLeft", "Shift"),
                        ("Escape", "Escape"),
                    ],
                )
            }));
    }
    body.child(action("let-go", "Release keys and mouse", |s, tx| {
        act(s, tx, Shortcut::Release)
    }))
    .child(hint("Ctrl+Alt+Shift+R"))
}

fn logs(v: &Viewer) -> El {
    let mut body = col().w(WIDE);
    let name = &v.target.name;
    if let Some(timing) = &v.timing {
        body = body.child(hint(timing.clone()));
    }
    if v.records {
        body = body.child(switch(
            "Log everything",
            matches!(v.log.0, Log::Starting | Log::On),
            |s, tx| {
                let now = tx.clock() as f32;
                let Some(v) = &mut s.viewer else { return };
                if v.log.0 == Log::Saving {
                    return;
                }
                let on = !matches!(v.log.0, Log::Starting | Log::On);
                let mut choices = v.choices.clone();
                choices.log = on;
                v.log = (if on { Log::Starting } else { Log::Saving }, now);
                v.choose(choices);
            },
        ));
        let copy = match v.log.0 {
            Log::Off => "Includes device names, logins and IPs. Share privately.".into(),
            Log::Starting => "Starting…".into(),
            Log::On => "Recording both computers. Turn it off to save.".into(),
            Log::Saving => "Saving…".into(),
            Log::Saved if v.shares => format!("Saved on {name}."),
            Log::Saved => format!("Saved on {name}, in nanoctl’s logs/dumps folder."),
            Log::Failed => "That didn’t work. Try once more.".into(),
        };
        body = body.child(hint(copy));
        if v.bypasses && v.log.0 == Log::On {
            body = body
                .child(switch(
                    "Bypass limits",
                    v.choices.picture.unlimited,
                    |s, _| {
                        let Some(v) = &mut s.viewer else { return };
                        let mut choices = v.choices.clone();
                        choices.picture.unlimited ^= true;
                        v.choose(choices);
                    },
                ))
                .child(hint(
                    "Full size, up to 240 fps and 300 Mbps, until the recording ends.",
                ));
        }
    } else {
        body = body.child(hint(format!("Update nanoctl on {name} to log everything.")));
    }
    if v.shares && matches!(v.log.0, Log::Off | Log::Saved | Log::Failed) {
        body = body.child(el().h(6.)).child(action(
            "fetch",
            if v.fetch.is_some() {
                "Downloading…"
            } else if did(v, "fetch") {
                "In your Downloads"
            } else if did(v, "fetch-none") {
                "Nothing recorded yet"
            } else if did(v, "fetch-failed") {
                "Couldn’t download it"
            } else {
                "Download last recording"
            },
            |s, tx| {
                let Some(v) = &mut s.viewer else { return };
                if v.fetch.is_none() {
                    let base = v.stream.as_ref().and_then(Stream::base);
                    v.fetch = Some(Job::run(move || {
                        let folders = directories::UserDirs::new()?;
                        let folder = folders.download_dir()?.to_str()?;
                        helper::ask(&["fetch-recording", &base?, folder], &[])
                    }));
                    tx.wake_after(std::time::Duration::ZERO);
                }
            },
        ));
    }
    body.child(el().h(6.)).child(action(
        "report",
        if v.report.is_some() {
            "Collecting…"
        } else if did(v, "report") {
            "Copied"
        } else {
            "Copy debug report"
        },
        |s, tx| {
            let Some(v) = &mut s.viewer else { return };
            if v.report.is_none() {
                let base = v.stream.as_ref().and_then(Stream::base);
                v.report = Some(Job::run(move || helper::ask(&["report", &base?], &[])));
                tx.wake_after(std::time::Duration::ZERO);
            }
        },
    ))
}

fn did(v: &Viewer, what: &str) -> bool {
    v.did.is_some_and(|(done, _)| done == what)
}

fn done(s: &mut State, tx: &mut Tx, what: &'static str) {
    if let Some(v) = &mut s.viewer {
        v.did = Some((what, tx.clock() as f32));
    }
    tx.wake_after(std::time::Duration::ZERO);
}

/// Sends it even when nothing is pasted, like the phone's button.
fn send_clipboard(tx: &mut Tx) {
    tx.read_clipboard(|s: &mut State, clipboard, tx| {
        let Some(v) = &mut s.viewer else { return };
        let text = clipboard.text();
        let mut sent = false;
        if !text.is_empty()
            && let Some(stream) = &v.stream
        {
            stream.send_clipboard(text.to_owned());
            v.sent_clipboard = Some(text.to_owned());
            sent = true;
        } else if v.images
            && v.push.is_none()
            && let Some(job) = v.image_job("push-image")
        {
            v.push = Some((job, true));
            v.sent_clipboard = None;
            tx.wake_after(std::time::Duration::ZERO);
            return;
        }
        done(s, tx, if sent { "clipboard" } else { "no-clipboard" });
    });
}

fn heading(copy: &'static str) -> El {
    el().pt(14.).pb(6.).child(line(copy, 13., 400., 0x8b8a87))
}

fn hint(copy: impl Into<String>) -> El {
    el().w(WIDE).pt(4.).child(
        text(copy.into())
            .max_w(WIDE)
            .font(TextStyle::new(12., 400.).lh(17.))
            .wrap()
            .color(Color::srgb(0x8b8a87)),
    )
}

/// The title of a part, with what is set inside it.
fn fold(title: &'static str, value: String, open: bool, part: Part) -> El {
    let ink = Color::srgb(0x8b8a87);
    let chevron = if open {
        Shape::new()
            .stroke([[2., 4.], [6., 8.]], 1.5, ink)
            .stroke([[6., 8.], [10., 4.]], 1.5, ink)
    } else {
        Shape::new()
            .stroke([[4., 2.], [8., 6.]], 1.5, ink)
            .stroke([[8., 6.], [4., 10.]], 1.5, ink)
    };
    row()
        .key(format!("part-{title}"))
        .size(WIDE, 40.)
        .center_y()
        .gap(8.)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(title)
        .child(line(title, 15., 400., 0xf5f5f4).grow(1.))
        .child(line(value, 13., 400., 0x8b8a87).max_w(100.))
        .child(canvas(chevron).size(12., 12.))
        .on_press(move |s: &mut State, _: &mut Tx| {
            if let Some(v) = &mut s.viewer {
                v.part = if v.part == Some(part) {
                    None
                } else {
                    Some(part)
                };
            }
        })
}

/// One of several, with a few words about it.
fn option(label: &str, about: &'static str, on: bool) -> El {
    row()
        .key(label.to_owned())
        .size(WIDE, 34.)
        .px(12.)
        .gap(8.)
        .center_y()
        .radius(7.)
        .fill(if on {
            Color::srgb(0x3a3937)
        } else {
            Color::srgba(0xffffff00)
        })
        .hover_fill(Color::srgb(if on { 0x3a3937 } else { 0x292928 }))
        .cursor(Cursor::Pointer)
        .role("radio")
        .checked(on)
        .label(label.to_owned())
        .child(line(label, 14., 500., if on { 0xf5f5f4 } else { 0xb9b8b5 }).max_w(WIDE - 24.))
        .child(el().grow(1.))
        .child(line(about, 12., 400., 0x8b8a87))
}

/// A few short choices next to each other.
pub fn segments(
    key: &'static str,
    labels: &[&'static str],
    on: Option<usize>,
    press: fn(&mut State, usize, &mut Tx),
) -> El {
    // Leave room for "Display" alongside the short numeric rates.
    let extra = if key == "fps" { 20. } else { 0. };
    let wide = (WIDE - 6. - extra) / labels.len() as f32;
    row()
        .key(key)
        .w(WIDE)
        .px(3.)
        .py(3.)
        .radius(9.)
        .fill(Color::srgb(0x1f1f1e))
        .children(labels.iter().enumerate().map(|(i, label)| {
            let on = on == Some(i);
            el().key(*label)
                .size(if i == 0 { wide + extra } else { wide }, 28.)
                .center()
                .radius(7.)
                .fill(if on {
                    Color::srgb(0x3a3937)
                } else {
                    Color::srgba(0xffffff00)
                })
                .hover_fill(Color::srgb(if on { 0x3a3937 } else { 0x292928 }))
                .cursor(Cursor::Pointer)
                .role("radio")
                .checked(on)
                .label(*label)
                .child(line(
                    *label,
                    13.,
                    500.,
                    if on { 0xf5f5f4 } else { 0xa9a8a5 },
                ))
                .on_press(move |s: &mut State, tx: &mut Tx| press(s, i, tx))
        }))
}

/// Something that happens once.
fn action(key: &'static str, label: &'static str, press: fn(&mut State, &mut Tx)) -> El {
    el().key(key)
        .size(WIDE, 34.)
        .center()
        .radius(8.)
        .fill(Color::srgba(0xffffff14))
        .hover_fill(Color::srgba(0xffffff26))
        .press_scale(0.98)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(label)
        .child(line(label, 14., 500., 0xf5f5f4))
        .on_press(press)
}

fn switch(label: &'static str, on: bool, press: fn(&mut State, &mut Tx)) -> El {
    row()
        .key(label)
        .size(WIDE, 40.)
        .center_y()
        .cursor(Cursor::Pointer)
        .role("switch")
        .checked(on)
        .label(label)
        .child(line(label, 15., 400., 0xf5f5f4).grow(1.))
        .child(knob(on))
        .on_press(press)
}

pub fn knob(on: bool) -> El {
    el().size(36., 22.)
        .radius(11.)
        .fill(Color::srgb(if on { 0xf5f5f4 } else { 0x3a3937 }))
        .child(
            el().size(16., 16.)
                .radius(8.)
                .absolute(if on { 17. } else { 3. }, 3.)
                .fill(Color::srgb(if on { 0x16110e } else { 0xa9a8a5 })),
        )
}

fn pick(s: &mut State, change: impl FnOnce(&mut Choices)) {
    if let Some(v) = &mut s.viewer {
        let mut choices = v.choices.clone();
        change(&mut choices);
        v.choose(choices.clone());
        s.home.keep(Some(&v.target.key), choices);
    }
}

/// Press keys together on the other computer, then let go in reverse.
fn chord(s: &mut State, keys: &[(&str, &str)]) {
    let Some(v) = &mut s.viewer else { return };
    for (down, key) in keys
        .iter()
        .map(|key| (true, key))
        .chain(keys.iter().rev().map(|key| (false, key)))
    {
        if let Some(bytes) = encode_key(down, false, key.0, key.1) {
            v.send(&bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slightly_angled_scrolls_go_straight() {
        let scroll = |dx: f64, dy: f64| {
            let mut heading = Heading::default();
            (0..40).fold((0., 0.), |(x, y), i| {
                let step = heading.straighten(dx, dy, 1. + f64::from(i) / 120.);
                (x + step.0, y + step.1)
            })
        };
        // 25 degrees off is still a straight scroll, and none of it is lost.
        assert_eq!(scroll(2., 4.), (0., 160.));
        assert_eq!(scroll(4., -2.), (160., 0.));
        // A real diagonal stays one.
        let (x, y) = scroll(4., 4.);
        assert!(x > 140. && y == 160.);
        // A sideways wobble as the fingers land does not decide the whole scroll.
        let mut heading = Heading::default();
        assert_eq!(heading.straighten(1., 1., 1.), (0., 1.));
        assert_eq!(heading.straighten(1., 6., 1.01), (0., 6.));
        // Turning a corner works without lifting the fingers.
        let turned = (0..20).map(|i| heading.straighten(6., 0., 1.02 + f64::from(i) / 120.));
        assert_eq!(turned.last(), Some((6., 0.)));
    }

    #[test]
    fn continuous_resize_commits_once_after_the_last_event() {
        let mut resize = Resize::default();
        for step in 0..=100 {
            let now = f64::from(step) / 100.;
            resize.schedule(now);
            assert!(!resize.settled(now));
        }
        assert!(!resize.settled(1.24));
        assert!(resize.settled(1.25));
        assert!(!resize.settled(2.));
    }

    #[test]
    fn a_key_is_released_as_it_was_pressed() {
        let mut input = Input::default();
        let down = input.key("KeyA", "A", true, false, 0.).unwrap();
        assert_eq!(down, encode_key(true, false, "KeyA", "A").unwrap());
        // Shift came up first, so Windows now reports a small letter.
        let up = input.key("KeyA", "a", false, false, 0.1).unwrap();
        assert_eq!(up, encode_key(false, false, "KeyA", "A").unwrap());
        assert!(input.key("KeyA", "a", false, false, 0.2).is_none());
    }

    #[test]
    fn repeats_only_keep_the_key_alive() {
        let mut input = Input::default();
        input.key("KeyV", "v", true, false, 0.);
        assert!(input.key("KeyV", "v", true, true, 0.5).is_none());
        assert!(input.key("KeyV", "v", true, true, 1.1).is_some());
        assert!(input.key("KeyV", "v", true, true, 1.2).is_none());
        // Held while another window had focus.
        assert!(input.key("KeyB", "b", true, true, 1.3).is_none());
    }

    #[test]
    fn command_and_control_can_hold_the_same_remote_key() {
        let mut input = Input::default();
        let ctrl = ("ControlLeft", "Control");
        assert!(
            input
                .mapped_key("MetaLeft", ctrl, true, false, 0.)
                .is_some()
        );
        assert!(
            input
                .key("ControlLeft", "Control", true, false, 0.1)
                .is_none()
        );
        assert!(input.key("MetaLeft", "Meta", false, false, 0.2).is_none());
        assert_eq!(
            input.key("ControlLeft", "Control", false, false, 0.3),
            encode_key(false, false, "ControlLeft", "Control")
        );
    }

    #[test]
    fn losing_focus_lets_go_of_everything() {
        let mut input = Input::default();
        input.key("ControlLeft", "Control", true, false, 0.);
        input.key("KeyV", "v", true, false, 0.);
        input.buttons[0] = true;
        let out = input.release();
        assert_eq!(out.len(), 3);
        assert_eq!(out.last(), Some(&encode_release()));
        assert!(input.keys.is_empty() && input.buttons == [false; 5]);
    }

    #[test]
    fn the_black_beside_the_picture_is_not_the_desktop() {
        let place = |x, y| on_video((x, y), (710., 528.), (1280., 720.));
        let (x, y) = place(355., 264.);
        assert!((x - 0.5).abs() < 1e-4 && (y - 0.5).abs() < 1e-4);
        assert!(place(355., 10.).1 < 0. && place(355., 520.).1 > 1.);
        assert!(on_video((10., 264.), (1000., 528.), (720., 720.)).0 < 0.);
    }

    #[test]
    fn failures_say_who_and_what_next() {
        let t = explain("replaced by Pixel 9", "office");
        assert_eq!(t.title, "Pixel 9 took over");
        assert_eq!(t.again, "Take it back");
        assert_eq!(explain("replaced", "office").again, "Take it back");
        assert_eq!(
            explain("failed to lookup address information: dns error", "office").title,
            "Can’t find office"
        );
        assert_eq!(
            explain("connection refused", "office").title,
            "office refused the connection"
        );
        assert_eq!(explain("timed out", "office").title, "Can’t reach office");
    }
}
