//! The settings page: this computer, how connections open, Labs, logs and starting over.
use crate::{
    Flow, State, ease,
    helper::{self, Job, Recorder},
    home, recorder,
    setup_protocol::Lab,
    stream::Choices,
    viewer::{self, SPEEDS},
};
use rune::{Color, Cursor, El, Shape, TextStyle, Tx, canvas, col, el, row, text};
use std::{collections::BTreeSet, path::PathBuf, time::Duration};

mod advanced;

#[derive(Default, PartialEq, Clone, Copy)]
enum Page {
    #[default]
    Main,
    Advanced,
    Labs,
}

/// How tall the bar with Apply is.
const FOOT: f32 = 68.;
const MOVE: f32 = 0.28;

#[derive(Default)]
pub struct Settings {
    pub open: bool,
    /// When it last opened or closed.
    at: f32,
    page: Page,
    advanced: advanced::Editor,
    turned: f32,
    labs: Vec<Lab>,
    /// What is switched on here but not yet on the host.
    picked: BTreeSet<String>,
    asking: Option<Job<Option<Vec<Lab>>>>,
    applying: bool,
    trouble: Option<&'static str>,
    recorder: Option<Recorder>,
    saving: Option<Job<Option<PathBuf>>>,
    log: LogState,
    report: Option<Job<Option<String>>>,
    /// A button that just did its work, and when.
    did: Option<(&'static str, f32)>,
}

#[derive(Default, PartialEq)]
enum LogState {
    #[default]
    Off,
    On,
    Saving,
    Saved(PathBuf),
    Failed,
}

fn white() -> Color {
    Color::srgb(0xf5f5f4)
}
fn muted() -> Color {
    Color::srgb(0xa9a8a5)
}

impl Settings {
    pub fn out(&self, now: f32) -> f32 {
        let t = ease((now - self.at) / MOVE);
        if self.open { t } else { 1. - t }
    }
    fn applied(&self) -> BTreeSet<String> {
        self.labs
            .iter()
            .filter(|lab| lab.on)
            .map(|lab| lab.id.clone())
            .collect()
    }
    fn busy(&self) -> bool {
        self.advanced.busy()
            || self.asking.is_some()
            || self.saving.is_some()
            || self.report.is_some()
    }
    fn did(&self, what: &str) -> bool {
        self.did.is_some_and(|(done, _)| done == what)
    }
    pub fn sample(&mut self, labs_page: bool) {
        self.open = true;
        self.at = -1.;
        self.turned = -1.;
        self.page = if labs_page { Page::Labs } else { Page::Main };
        let lab = |id: &str, title: &str, description: &str, tradeoff: &str, on| Lab {
            id: id.into(),
            title: title.into(),
            description: description.into(),
            tradeoff: tradeoff.into(),
            on,
        };
        self.labs = vec![
            lab(
                "gamepad-feedback",
                "Send controller feedback sooner",
                "Send rumble and lightbar updates when Windows reports them instead of waiting for the next 10 ms check.",
                "Frequent feedback can wake the host more often.",
                true,
            ),
            lab(
                "early-repair",
                "Retry a missing video packet sooner",
                "Allow one early retry per frame when the viewer still needs a single packet.",
                "A delayed repair can cause one extra packet to be sent.",
                false,
            ),
            lab(
                "lan-frame-credit",
                "Send large frames sooner on fast local networks",
                "Use more saved bandwidth for high-bitrate video when delivery is clean and round-trip time is at most 8 ms.",
                "Larger bursts can fill a slow Wi-Fi queue and delay other traffic.",
                false,
            ),
        ];
        self.picked = self.applied();
        self.picked.insert("early-repair".into());
    }
}

fn labs(input: Option<Vec<String>>) -> Option<Vec<Lab>> {
    let answer = match input {
        Some(ids) => helper::ask(&["labs", "--choose"], &serde_json::to_vec(&ids).ok()?),
        None => helper::ask(&["labs"], &[]),
    };
    serde_json::from_str(&answer?).ok()
}

pub fn open(s: &mut State, tx: &mut Tx) {
    let now = tx.clock() as f32;
    s.flow.time = now;
    let t = &mut s.settings;
    if t.open {
        return;
    }
    (t.open, t.at, t.page, t.trouble) = (true, now, Page::Main, None);
    if !rune::is_headless() {
        // Sharing can also be changed outside the app.
        s.home.ask();
        if s.home.shared && t.asking.is_none() {
            t.asking = Some(Job::run(|| labs(None)));
        }
    }
    tx.wake_after(Duration::ZERO);
}

/// One step back. Returns whether there was anything to go back from.
pub fn back(s: &mut State, now: f32, tx: &mut Tx) -> bool {
    let t = &mut s.settings;
    if !t.open {
        return false;
    }
    if t.advanced.busy() && t.advanced.changed() {
        return true;
    }
    s.flow.time = now;
    if t.page != Page::Main {
        (t.page, t.turned) = (Page::Main, now);
    } else {
        (t.open, t.at) = (false, now);
    }
    tx.wake_after(Duration::ZERO);
    true
}

pub fn poll(s: &mut State, now: f32, tx: &mut Tx) -> bool {
    let t = &mut s.settings;
    let mut changed = t.advanced.poll(&mut s.update);
    if let Some(answer) = t.asking.as_ref().and_then(Job::poll) {
        t.asking = None;
        changed = true;
        match answer {
            Some(list) => {
                t.labs = list;
                t.picked = t.applied();
                if t.applying {
                    t.did = Some(("labs", now));
                }
            }
            None if t.applying => {
                t.trouble = Some("That didn’t work. Sharing may need a restart from setup.");
            }
            None => t.trouble = Some("Labs didn’t load. Close settings and open them again."),
        }
        t.applying = false;
    }
    if let Some(answer) = t.saving.as_ref().and_then(Job::poll) {
        t.saving = None;
        t.log = answer.map_or(LogState::Failed, LogState::Saved);
        changed = true;
    }
    if let Some(answer) = t.report.as_ref().and_then(Job::poll) {
        t.report = None;
        let theirs = answer.unwrap_or_else(|| "This computer’s host sent no report.".into());
        tx.copy(format!("{}\n\n# Host\n\n{theirs}", recorder::report("")));
        t.did = Some(("report", now));
        changed = true;
    }
    if t.did.is_some_and(|(_, at)| now - at > 2.) {
        t.did = None;
        changed = true;
    }
    if now - t.at < MOVE + 0.05 || now - t.turned < MOVE + 0.05 {
        tx.instant();
        tx.wake_after(Duration::ZERO);
        changed = true;
    } else if t.busy() || t.did.is_some() {
        tx.wake_after(Duration::from_millis(150));
    }
    changed
}

fn apply_labs(s: &mut State, tx: &mut Tx) {
    let t = &mut s.settings;
    if t.asking.is_some() {
        return;
    }
    let ids: Vec<_> = t.picked.iter().cloned().collect();
    (t.applying, t.trouble) = (true, None);
    t.asking = Some(Job::run(move || {
        let list = labs(Some(ids))?;
        Some(list)
    }));
    tx.wake_after(Duration::ZERO);
}

fn log_everything(s: &mut State, tx: &mut Tx) {
    let t = &mut s.settings;
    if t.log == LogState::Saving {
        return;
    }
    if let Some(recorder) = t.recorder.take() {
        t.log = LogState::Saving;
        t.saving = Some(Job::run(move || recorder.stop()));
    } else {
        t.recorder = Recorder::start();
        t.log = if t.recorder.is_some() {
            LogState::On
        } else {
            LogState::Failed
        };
    }
    tx.wake_after(Duration::ZERO);
}

pub fn show_file(path: &std::path::Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Explorer reads its own command line, so the quotes must arrive as written.
        let _ = std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn();
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("/usr/bin/open")
        .arg("-R")
        .arg(path)
        .spawn();
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = path;
}

fn change(s: &mut State, change: impl FnOnce(&mut Choices)) {
    let mut choices = s.home.choices().clone();
    change(&mut choices);
    s.home.keep(None, choices);
}

fn words(copy: impl Into<String>, size: f32, weight: f32, color: Color) -> El {
    text(copy.into())
        .font(TextStyle::new(size, weight).tracking(-0.14).lh(size * 1.4))
        .wrap()
        .color(color)
}

/// What a row says, with what it does on the right.
fn entry(key: &'static str, wide: f32, title: &str, about: &str, control: El, room: f32) -> El {
    let wide_text = wide - 32. - room - 16.;
    let mut copy = col()
        .gap(2.)
        .w(wide_text)
        .child(words(title, 15., 500., white()).max_w(wide_text));
    if !about.is_empty() {
        copy = copy.child(words(about, 13., 400., muted()).max_w(wide_text));
    }
    row()
        .key(key)
        .w(wide)
        .px(16.)
        .py(12.)
        .gap(16.)
        .center_y()
        .child(copy)
        .child(row().w(room).center_y().child(el().grow(1.)).child(control))
}

fn toggle(
    key: &'static str,
    wide: f32,
    title: &'static str,
    about: &str,
    on: bool,
    press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    entry(key, wide, title, about, viewer::knob(on), 36.)
        .role("switch")
        .checked(on)
        .label(title)
        .cursor(Cursor::Pointer)
        .hover_fill(Color::srgba(0xffffff08))
        .focusable(true)
        .focus_ring(2., -2., Color::srgb(0x8fcaff))
        .on_press(press)
}

fn group(wide: f32, title: &str, rows: Vec<El>) -> El {
    let mut card = col()
        .w(wide)
        .radius(12.)
        .clip_rounded(12.)
        .fill(Color::srgb(0x141413))
        .border(1., Color::srgb(0x262625));
    for (i, row) in rows.into_iter().enumerate() {
        if i > 0 {
            card = card.child(
                el().w(wide)
                    .px(16.)
                    .child(el().size(wide - 32., 1.).fill(Color::srgb(0x262625))),
            );
        }
        card = card.child(row);
    }
    col()
        .w(wide)
        .gap(8.)
        .child(
            el().px(4.)
                .child(words(title, 13., 500., Color::srgb(0x8b8a87))),
        )
        .child(card)
}

fn chevron(left: bool, size: f32) -> El {
    let (tip, back) = if left { (4., 8.) } else { (8., 4.) };
    let k = size / 12.;
    let at = |x: f32, y: f32| [x * k, y * k];
    canvas(
        Shape::new()
            .stroke([at(back, 2.), at(tip, 6.)], 1.75, white())
            .stroke([at(tip, 6.), at(back, 10.)], 1.75, white()),
    )
    .size(size, size)
}

pub fn render(root: El, w: f32, h: f32, s: &State) -> El {
    let t = &s.settings;
    let now = s.flow.time;
    let out = t.out(now);
    if out <= 0. {
        return root;
    }
    let wide = (w - 40.).min(560.);
    let turned = ease((now - t.turned) / MOVE);
    let (title, list, body) = match t.page {
        Page::Labs => ("Labs", "labs-list", labs_body(wide, s)),
        Page::Advanced => ("Advanced", "advanced-list", advanced::body(wide, s)),
        Page::Main => ("Settings", "settings-list", main_body(wide, s)),
    };
    let slide =
        18. * (1. - out) + if t.page != Page::Main { 1. } else { -1. } * 18. * (1. - turned);
    let advanced = t.page == Page::Advanced;
    let applied = t.page == Page::Labs && t.did("labs");
    let changed = (t.page == Page::Labs && (t.applying || t.picked != t.applied()))
        || (advanced && t.advanced.changed());
    let failed = t.page == Page::Labs && !t.applying && t.trouble.is_some();
    let foot = if changed || applied { FOOT } else { 0. };
    // The footer's room stays in the list, so its rows keep their place when it goes.
    let spare = if t.page == Page::Main {
        0.
    } else {
        FOOT - foot
    };
    let mut page = el()
        .key("settings-page")
        .size(w, h)
        .absolute(0., 0.)
        .fill(Color::BLACK)
        .opacity(out)
        // Nothing underneath may be clicked.
        .on_press(|_: &mut State| {})
        .child(
            row()
                .key("settings-head")
                .absolute(12., 10.)
                .center_y()
                .gap(6.)
                .child(
                    el().key("settings-back")
                        .size(36., 36.)
                        .center()
                        .radius(8.)
                        .hover_fill(Color::srgba(0xffffff1a))
                        .cursor(Cursor::Pointer)
                        .role("button")
                        .label("Back")
                        .focusable(true)
                        .focus_ring(2., 2., Color::srgb(0x8fcaff))
                        .child(chevron(true, 14.))
                        .on_press(|s: &mut State, tx: &mut Tx| {
                            let now = tx.clock() as f32;
                            back(s, now, tx);
                        }),
                )
                .child(words(title, 17., 500., white())),
        )
        .child(
            col()
                .key(list)
                .size(w, (h - 56. - foot).max(1.))
                .absolute(0., 56.)
                .scroll(rune::ScrollSpec::default())
                .child(
                    col()
                        .w(w)
                        .pl((w - wide) / 2.)
                        .pt(10. + slide.max(0.))
                        .pb(36. + spare)
                        .opacity(turned)
                        .child(body),
                ),
        );
    if foot > 0. {
        page = page.child(
            row()
                .key("settings-foot")
                .size(w, foot)
                .absolute(0., h - foot)
                .center()
                .gap(16.)
                .fill(Color::srgb(0x141413))
                .child(
                    words(
                        if advanced {
                            t.advanced.notice(s)
                        } else if t.applying {
                            "Restarting sharing…"
                        } else if !changed {
                            "Applied."
                        } else if let Some(trouble) = t.trouble {
                            trouble
                        } else {
                            "Sharing restarts for a few seconds."
                        },
                        14.,
                        400.,
                        if failed {
                            Color::srgb(0xffb4a8)
                        } else {
                            muted()
                        },
                    )
                    .max_w(wide - 130.),
                )
                .children(changed.then(|| {
                    if advanced {
                        home::small("Apply", true)
                            .key("advanced-apply")
                            .disabled(t.advanced.busy() || s.update.busy() || s.home.changing())
                            .on_press(advanced::apply)
                    } else {
                        home::small("Apply", true)
                            .key("labs-apply")
                            .disabled(t.applying)
                            .on_press(apply_labs)
                    }
                })),
        );
    }
    root.child(page)
}

fn main_body(wide: f32, s: &State) -> El {
    let t = &s.settings;
    let f: &Flow = &s.flow;
    let mut page = col().w(wide).gap(26.);

    let mut this = Vec::new();
    if s.home.shared {
        this.push(toggle(
            "set-startup",
            wide,
            "Start when I sign in",
            "So you can reach this computer without opening nanoctl.",
            !f.startup_off,
            |s, tx| {
                if s.home.changing() {
                    return;
                }
                tx.wake_after(Duration::ZERO);
                s.flow.startup_off = !s.flow.startup_off;
                s.home.share(Some(!s.flow.startup_off));
            },
        ));
        if let Some(account) = &f.identity {
            this.push(entry(
                "set-address",
                wide,
                "Address",
                &home::address(account),
                home::small(if t.did("address") { "Copied" } else { "Copy" }, false)
                    .key("copy-address")
                    .on_press(|s: &mut State, tx: &mut Tx| {
                        if let Some(account) = &s.flow.identity {
                            tx.copy(home::address(account));
                            s.settings.did = Some(("address", tx.clock() as f32));
                            tx.wake_after(Duration::ZERO);
                        }
                    }),
                84.,
            ));
        }
    } else if s.home.set_up {
        let changing = s.home.changing();
        let about = match (&s.home.error, changing) {
            (_, true) => "Starting nanoctl.",
            (Some(error), _) => error,
            _ => "Sharing is off.",
        };
        this.push(entry(
            "set-share",
            wide,
            "Reach this computer from others",
            about,
            home::small(if changing { "Turning on…" } else { "Turn on" }, true)
                .key("share")
                .disabled(changing)
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.home.share(Some(!s.flow.startup_off));
                    tx.wake_after(Duration::ZERO);
                }),
            110.,
        ));
    } else {
        this.push(entry(
            "set-share",
            wide,
            "Reach this computer from others",
            "It isn’t shared yet.",
            home::small("Set up", true)
                .key("share")
                .on_press(start_setup),
            84.,
        ));
    }
    if let Some(account) = &f.identity {
        this.push(entry(
            "set-account",
            wide,
            "Tailscale account",
            &account.login,
            el(),
            1.,
        ));
    }
    page = page.child(group(wide, "This computer", this));

    let c = s.home.choices();
    let speed =
        |key: &'static str, title: &str, now: u32, press: fn(&mut State, usize, &mut Tx)| {
            let on = SPEEDS.iter().position(|s| *s == now);
            let labels = ["50", "75", "100", "125", "150"];
            if wide < 500. {
                col()
                    .key(key)
                    .w(wide)
                    .px(16.)
                    .py(12.)
                    .gap(8.)
                    .child(words(title, 15., 500., white()))
                    .child(viewer::segments(key, &labels, on, press))
            } else {
                entry(
                    key,
                    wide,
                    title,
                    "Percent",
                    viewer::segments(key, &labels, on, press),
                    224.,
                )
            }
        };
    page = page.child(group(
        wide,
        "When you connect",
        vec![
            toggle(
                "set-full",
                wide,
                "Open full screen",
                "F11 leaves it.",
                c.full_screen,
                |s, _| change(s, |c| c.full_screen = !c.full_screen),
            ),
            toggle("set-sound", wide, "Play sound", "", c.sound, |s, _| {
                change(s, |c| c.sound = !c.sound)
            }),
            toggle(
                "set-copy",
                wide,
                "Copy to this computer",
                "Text you copy over there is ready to paste here.",
                c.copy_back,
                |s, _| change(s, |c| c.copy_back = !c.copy_back),
            ),
            toggle(
                "set-cmd",
                wide,
                "Ctrl works as Cmd on a Mac",
                "Ctrl C copies, Ctrl V pastes. The right Ctrl key stays Ctrl.",
                c.ctrl_is_cmd,
                |s, _| change(s, |c| c.ctrl_is_cmd = !c.ctrl_is_cmd),
            ),
            #[cfg(target_os = "macos")]
            toggle(
                "set-command",
                wide,
                "Cmd works as Ctrl on Windows",
                "Use left Cmd for Windows shortcuts.",
                c.cmd_is_ctrl,
                |s, _| change(s, |c| c.cmd_is_ctrl = !c.cmd_is_ctrl),
            ),
            toggle("set-stats", wide, "Show stats", "", c.show_stats, |s, _| {
                change(s, |c| c.show_stats = !c.show_stats)
            }),
            speed("set-scroll", "Scroll speed", c.scroll_speed, |s, i, _| {
                change(s, |c| c.scroll_speed = SPEEDS[i])
            }),
            speed(
                "set-pointer",
                "Game mouse speed",
                c.pointer_speed,
                |s, i, _| change(s, |c| c.pointer_speed = SPEEDS[i]),
            ),
        ],
    ));

    let mut options = vec![
        entry(
            "set-advanced",
            wide,
            "Advanced",
            "Update track, remote access and video limits.",
            chevron(false, 12.),
            12.,
        )
        .role("button")
        .label("Advanced")
        .cursor(Cursor::Pointer)
        .hover_fill(Color::srgba(0xffffff08))
        .focusable(true)
        .focus_ring(2., -2., Color::srgb(0x8fcaff))
        .on_press(advanced::open),
    ];
    if s.home.shared {
        let on = t.labs.iter().filter(|lab| lab.on).count();
        let about = match (t.trouble, on) {
            (Some(trouble), _) if t.labs.is_empty() => trouble.to_owned(),
            (_, 0) => "Try what we’re still testing.".into(),
            (_, n) => format!("{n} on"),
        };
        options.push(
            entry("set-labs", wide, "Labs", &about, chevron(false, 12.), 12.)
                .role("button")
                .label("Labs")
                .cursor(Cursor::Pointer)
                .hover_fill(Color::srgba(0xffffff08))
                .focusable(true)
                .focus_ring(2., -2., Color::srgb(0x8fcaff))
                .on_press(|s: &mut State, tx: &mut Tx| {
                    let now = tx.clock() as f32;
                    s.flow.time = now;
                    (s.settings.page, s.settings.turned) = (Page::Labs, now);
                    tx.wake_after(Duration::ZERO);
                }),
        );
    }
    page = page.child(group(wide, "More", options));

    let mut logs = Vec::new();
    if s.home.shared {
        let about = match &t.log {
            LogState::Off => {
                "Detailed session recording. Includes names, logins and IPs. Share privately."
            }
            LogState::On => "Recording. Turn it off to save the file.",
            LogState::Saving => "Saving…",
            LogState::Saved(_) => {
                "Saved. It has names and addresses in it, so don’t post it publicly."
            }
            LogState::Failed => "That didn’t work. Check that sharing is on.",
        };
        logs.push(toggle(
            "set-log",
            wide,
            "Log everything",
            about,
            t.log == LogState::On,
            log_everything,
        ));
        if let LogState::Saved(path) = &t.log {
            let path = path.clone();
            let name = path
                .file_name()
                .map_or(String::new(), |name| name.to_string_lossy().into_owned());
            logs.push(entry(
                "set-file",
                wide,
                "Last recording",
                &name,
                home::small("Show file", false)
                    .key("show-file")
                    .on_press(move |_: &mut State, _: &mut Tx| show_file(&path)),
                100.,
            ));
        }
    }
    let label = if t.report.is_some() {
        "Collecting…"
    } else if t.did("report") {
        "Copied"
    } else {
        "Copy"
    };
    logs.push(entry(
        "set-report",
        wide,
        "Debug report",
        "Recent activity and performance. May include names and IPs.",
        home::small(label, false)
            .key("copy-report")
            .on_press(|s: &mut State, tx: &mut Tx| {
                if s.settings.report.is_none() {
                    s.settings.report = Some(Job::run(|| helper::ask(&["report"], &[])));
                    tx.wake_after(Duration::ZERO);
                }
            }),
        110.,
    ));
    page = page.child(group(wide, "Logs", logs));

    let mut over = Vec::new();
    if s.home.shared || s.home.set_up {
        over.push(entry(
            "set-again",
            wide,
            "Run setup again",
            "Your settings stay.",
            home::small("Start", false)
                .key("setup-again")
                .on_press(start_setup),
            84.,
        ));
    }
    if s.home.shared {
        over.push(entry(
            "set-stop",
            wide,
            "Stop sharing",
            "Nobody can connect to this computer until you share it again.",
            home::small(
                if s.home.changing() {
                    "Working…"
                } else {
                    "Stop"
                },
                false,
            )
            .key("stop-sharing")
            .disabled(s.home.changing())
            .on_press(|s: &mut State, tx: &mut Tx| {
                s.home.share(None);
                tx.wake_after(Duration::ZERO);
            }),
            100.,
        ));
    }
    if !over.is_empty() {
        page = page.child(group(wide, "Sharing", over));
    }
    page.child(group(wide, "nanoctl", vec![version(wide, s)]))
}

fn version(wide: f32, s: &State) -> El {
    let u = &s.update;
    let about = match &u.ready {
        _ if u.busy() => u.about(s.viewer.is_some()).into(),
        _ if u.failed.is_some() => {
            format!("Update failed: {}", u.failed.as_deref().unwrap_or_default())
        }
        Some(version) => format!("Version {version} is ready."),
        None if u.checking() => "Looking for updates…".into(),
        None => "Checks for updates by itself.".to_owned(),
    };
    let button = if u.busy() {
        home::small(u.label(), false).key("updating").disabled(true)
    } else if u.ready.is_some() {
        home::small("Update", true)
            .key("update")
            .on_press(crate::update::install)
    } else {
        home::small("Check", false)
            .key("check-update")
            .on_press(|s: &mut State, tx: &mut Tx| {
                s.update.check();
                tx.wake_after(Duration::ZERO);
            })
    };
    let title = format!("Version {}", env!("CARGO_PKG_VERSION"));
    entry("set-version", wide, &title, &about, button, 150.)
}

fn start_setup(s: &mut State, _: &mut Tx) {
    s.settings.open = false;
    s.flow.restart();
}

fn labs_body(wide: f32, s: &State) -> El {
    let t = &s.settings;
    let mut page = col().w(wide).gap(18.).child(
        words(
            "Experiments for when someone connects to this computer. Each one says what it can cost you. An update turns them all off.",
            14.,
            400.,
            muted(),
        )
        .max_w(wide),
    );
    if t.labs.is_empty() {
        if let Some(trouble) = t.trouble {
            return page.child(words(trouble, 14., 400., Color::srgb(0xffb4a8)).max_w(wide));
        }
        let copy = if t.asking.is_some() {
            "Loading…"
        } else {
            "Nothing to try right now."
        };
        return page.child(words(copy, 14., 400., muted()));
    }
    let mut card = col()
        .w(wide)
        .radius(12.)
        .clip_rounded(12.)
        .fill(Color::srgb(0x141413))
        .border(1., Color::srgb(0x262625));
    for (i, lab) in t.labs.iter().enumerate() {
        if i > 0 {
            card = card.child(
                el().w(wide)
                    .px(16.)
                    .child(el().size(wide - 32., 1.).fill(Color::srgb(0x262625))),
            );
        }
        let on = t.picked.contains(&lab.id);
        let id = lab.id.clone();
        let room = wide - 32. - 36. - 16.;
        card = card.child(
            row()
                .key(format!("lab-{}", lab.id))
                .w(wide)
                .px(16.)
                .py(14.)
                .gap(16.)
                .role("switch")
                .checked(on)
                .label(lab.title.clone())
                .cursor(Cursor::Pointer)
                .hover_fill(Color::srgba(0xffffff08))
                .focusable(true)
                .focus_ring(2., -2., Color::srgb(0x8fcaff))
                .child(
                    col()
                        .w(room)
                        .gap(4.)
                        .child(words(lab.title.clone(), 15., 500., white()).max_w(room))
                        .child(words(lab.description.clone(), 13., 400., muted()).max_w(room))
                        .child(
                            words(lab.tradeoff.clone(), 13., 400., Color::srgb(0xc9a46a))
                                .max_w(room),
                        ),
                )
                .child(viewer::knob(on))
                .on_press(move |s: &mut State, _: &mut Tx| {
                    if s.settings.applying {
                        return;
                    }
                    if !s.settings.picked.remove(&id) {
                        s.settings.picked.insert(id.clone());
                    }
                }),
        );
    }
    page.child(card)
}
