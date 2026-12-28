//! The home screen: this computer, the user's other ones, and a field for any other address.
use crate::{
    stream::Choices,
    Flow, Page, State, ease,
    protocol::Endpoint,
    setup::Check,
    setup_protocol::{Account, Computer, Status},
    viewer::{Target, Viewer},
};
use rune::{
    Color, Cursor, Easing, El, Path, Shape, TextEdit, TextStyle, Tx, canvas, col, el, row, text,
    text_input,
};
use serde::{Deserialize, Serialize};
use std::sync::mpsc;

/// How often to look for computers again while the home screen is open.
const REFRESH: f32 = 30.;
/// More computers than this turn the tiles into a list.
const TILES: usize = 3;
const LIFT: f32 = 0.35;

fn white() -> Color {
    Color::srgb(0xf5f5f4)
}
fn soft() -> Color {
    Color::srgb(0xb9b8b5)
}
fn muted() -> Color {
    Color::srgb(0xa9a8a5)
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Saved {
    account: Option<Account>,
    /// Computers that have answered before, so they stay visible while offline.
    computers: Vec<Computer>,
    /// Addresses the user typed.
    addresses: Vec<Added>,
    /// How the last connection was set up.
    #[serde(default)]
    choices: Choices,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Added {
    address: String,
    /// Known once the computer has answered.
    name: String,
    os: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    This { shared: bool },
    Found { online: bool },
    Added,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub key: String,
    pub name: String,
    pub os: String,
    pub address: String,
    pub kind: Kind,
}

impl Entry {
    fn reachable(&self) -> bool {
        matches!(self.kind, Kind::Found { online: true } | Kind::Added)
    }
    fn this(&self) -> bool {
        matches!(self.kind, Kind::This { .. })
    }
}

#[derive(Default)]
pub struct Home {
    saved: Saved,
    online: Vec<String>,
    search: Option<mpsc::Receiver<Option<Status>>>,
    searched_at: Option<f32>,
    /// The host starts quietly on later launches. Only a failure is worth showing.
    start: Option<mpsc::Receiver<Option<Status>>>,
    /// Whether this computer is set up to be reached.
    pub shared: bool,
    pub address: TextEdit,
    pub error: Option<String>,
    pub menu: bool,
    pub entered: f32,
    pub moved: f32,
    hover: Option<String>,
    left: Option<(String, f32)>,
    hovered_at: f32,
}

/// Where the tiles go. The first launch shrinks its sunrise into the same spot.
#[derive(Clone, Copy, Debug)]
pub struct Desk {
    pub width: f32,
    pub height: f32,
    pub top: f32,
    left: f32,
    gap: f32,
    pub compact: bool,
    list: bool,
}

impl Desk {
    pub fn new(w: f32, h: f32, computers: usize) -> Self {
        let compact = w <= 520.;
        if computers > TILES {
            return Self {
                width: 76.,
                height: 43.,
                top: 119.,
                left: if compact { 16. } else { 40. },
                gap: 0.,
                compact,
                list: true,
            };
        }
        // One computer alone still leaves room for the next one.
        let n = computers.max(2) as f32;
        let gap = if compact { 12. } else { 26. };
        let width =
            ((w - gap * (n - 1.) - if compact { 28. } else { 56. }) / n).clamp(40., 200.);
        let height = width * 9. / 16.;
        Self {
            width,
            height,
            top: h / 2.
                - height / 2.
                - if compact { 2. } else { 12. }
                - ((500. - h) / 2.).max(0.),
            left: (w - n * width - (n - 1.) * gap) / 2.,
            gap,
            compact,
            list: false,
        }
    }
    pub fn tile(&self, i: usize) -> [f32; 4] {
        let i = i as f32;
        let (x, y) = if self.list {
            (self.left, self.top + i * 62.)
        } else {
            (self.left + i * (self.width + self.gap), self.top)
        };
        [x, y, self.width, self.height]
    }
    pub fn radius(&self) -> f32 {
        if self.list { 7. } else { 12. }
    }
    pub fn icon(&self) -> f32 {
        if self.list {
            20.
        } else {
            (self.height - 2.) * 0.4
        }
    }
}

fn unit(t: f32) -> f32 {
    t.clamp(0., 1.)
}

/// `office-pc.example.ts.net:7337` without the port.
fn host(address: &str) -> &str {
    let address = address.trim_start_matches("https://");
    match address.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => address,
    }
}

/// Turn what the user typed into `name` or `name:port`, or say what to change.
fn tidy(typed: &str, account: Option<&Account>, known: &[Computer]) -> Result<String, String> {
    let typed = typed.trim().trim_end_matches('/');
    let bad = || "That doesn’t look like an address. Try a name like office-pc.".to_owned();
    if typed.is_empty() {
        return Err("Type the name of a computer first.".into());
    }
    if typed.starts_with("http://") {
        return Err("Use https. nanoctl only makes secure connections.".into());
    }
    let endpoint = Endpoint::parse(typed, false).map_err(|_| bad())?;
    let bare = typed.trim_start_matches("https://");
    let port = bare
        .rsplit_once(':')
        .map(|(_, port)| port)
        .filter(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
    let mut name = endpoint.base.host_str().ok_or_else(bad)?.to_owned();
    if name.parse::<std::net::Ipv4Addr>().is_ok() || name.starts_with('[') {
        name = known
            .iter()
            .find(|c| c.ip == name)
            .map(|c| c.dns.clone())
            .ok_or("Use the computer’s Tailscale name instead of numbers.")?;
    } else if !name.contains('.') {
        // A short name only works together with the rest of this tailnet's name.
        if let Some((_, tailnet)) = account.and_then(|a| a.dns.split_once('.')) {
            name = format!("{name}.{tailnet}");
        }
    }
    Ok(match port {
        Some(port) => format!("{name}:{port}"),
        None => name,
    })
}

impl Home {
    /// Restore the last session. Returns whether onboarding is already done.
    #[cfg(feature = "prealpha")]
    pub fn restore(&mut self, f: &mut Flow) -> bool {
        self.saved = crate::prealpha::load("home.json")
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        if let Some((account, on)) = crate::prealpha::installed() {
            self.shared = true;
            f.startup_off = !on;
            f.identity = Some(account.clone());
            self.start = Some(Check::run(Page::Starting, Some(account), on));
            return true;
        }
        f.identity = self.saved.account.clone();
        f.identity.is_some()
    }

    pub fn keep(&mut self, choices: Choices) {
        self.saved.choices = choices;
        self.save();
    }

    fn save(&self) {
        #[cfg(feature = "prealpha")]
        if !rune::is_headless()
            && let Ok(data) = serde_json::to_vec(&self.saved)
        {
            std::thread::spawn(move || {
                let _ = crate::prealpha::save("home.json", &data);
            });
        }
    }

    /// Open for the first time with what setup already knows.
    pub fn begin(&mut self, account: Option<Account>, computers: Vec<Computer>, now: f32) {
        if let Some(account) = account {
            if computers.is_empty() {
                self.saved.account = Some(account);
                self.save();
            } else {
                self.found(account, computers);
            }
        }
        self.enter(now);
    }

    pub fn enter(&mut self, now: f32) {
        self.entered = now;
        self.searched_at = None;
    }

    /// Take in a search result. A computer stays listed until it leaves the account.
    pub fn found(&mut self, account: Account, computers: Vec<Computer>) {
        if self.saved.account.as_ref() != Some(&account) {
            self.saved.computers.clear();
        }
        self.saved.account = Some(account);
        let known = std::mem::take(&mut self.saved.computers);
        self.online = computers
            .iter()
            .filter(|c| c.url.is_some())
            .map(|c| c.dns.clone())
            .collect();
        self.saved.computers = computers
            .into_iter()
            .filter_map(|c| {
                if c.url.is_some() {
                    return Some(c);
                }
                known.iter().find(|k| k.dns == c.dns).cloned()
            })
            .collect();
        self.save();
    }

    pub fn entries(&self, f: &Flow) -> Vec<Entry> {
        let dns = f.identity.as_ref().map(|a| a.dns.as_str());
        let mut list = vec![Entry {
            key: "this".into(),
            name: dns
                .and_then(|dns| dns.split('.').next())
                .unwrap_or(if matches!(f.preview, crate::flow::Preview::Live) {
                    "This computer"
                } else {
                    "Office PC"
                })
                .into(),
            os: if cfg!(target_os = "macos") {
                "macOS"
            } else {
                "windows"
            }
            .into(),
            address: String::new(),
            kind: Kind::This {
                shared: self.shared,
            },
        }];
        let mut others: Vec<_> = self
            .saved
            .computers
            .iter()
            .map(|c| Entry {
                key: c.dns.clone(),
                name: c.name.clone(),
                os: c.os.clone(),
                address: c.url.clone().unwrap_or_else(|| c.dns.clone()),
                kind: Kind::Found {
                    online: self.online.contains(&c.dns),
                },
            })
            .collect();
        others.sort_by_key(|c| !c.reachable());
        list.extend(others);
        for Added { address, name, os } in &self.saved.addresses {
            if self.saved.computers.iter().any(|c| c.dns == host(address)) {
                continue;
            }
            list.push(Entry {
                key: address.clone(),
                name: name.clone(),
                os: os.clone(),
                address: address.clone(),
                kind: Kind::Added,
            });
        }
        list
    }

    fn remember(&mut self, address: &str) {
        self.saved.addresses.retain(|a| a.address != address);
        self.saved.addresses.insert(
            0,
            Added {
                address: address.into(),
                name: host(address).split('.').next().unwrap_or(address).into(),
                os: String::new(),
            },
        );
        self.saved.addresses.truncate(8);
        self.save();
    }

    pub fn forget(&mut self, address: &str) {
        self.saved.addresses.retain(|a| a.address != address);
        self.save();
    }

    /// An added computer answered, so its tile can show the right system.
    pub fn learn(&mut self, key: &str, os: &str) {
        if let Some(added) = self.saved.addresses.iter_mut().find(|a| a.address == key)
            && added.os != os
        {
            added.os = os.into();
            self.save();
        }
    }

    pub fn tick(&mut self, f: &mut Flow, now: f32, idle: bool) -> bool {
        let mut changed = false;
        if let Some(reply) = self.start.as_ref().and_then(answer) {
            self.start = None;
            changed = true;
            if !matches!(reply, Some(Status::Started)) {
                self.shared = false;
                self.error =
                    Some("Sharing didn’t start. Check that Tailscale is on, then set it up again.".into());
            }
        }
        if let Some(reply) = self.search.as_ref().and_then(answer) {
            self.search = None;
            self.searched_at = Some(now);
            if let Some(Status::Hosts(account, computers)) = reply {
                changed = true;
                if f.identity.is_none() {
                    f.identity = Some(account.clone());
                }
                self.found(account, computers);
            }
        }
        if idle
            && self.search.is_none()
            && !rune::is_headless()
            && self.searched_at.is_none_or(|at| now - at > REFRESH)
        {
            self.search = Some(Check::run(Page::Finding, None, false));
        }
        changed
    }

    /// Seconds until the next search is due.
    pub fn wait(&self, now: f32) -> f32 {
        if self.search.is_some() || self.start.is_some() {
            return 0.15;
        }
        self.searched_at
            .map_or(0.15, |at| (at + REFRESH - now).clamp(0.15, REFRESH))
    }

    pub fn moving(&self, now: f32) -> bool {
        now - self.entered < 1.1
            || now - self.hovered_at < LIFT + 0.05
            || now - self.moved < LIFT + 0.05
    }

    fn lift(&self, key: &str, now: f32) -> f32 {
        let since = |at: f32| ease(unit((now - at) / LIFT));
        if self.hover.as_deref() == Some(key) {
            since(self.hovered_at)
        } else {
            match &self.left {
                Some((left, at)) if left == key => 1. - since(*at),
                _ => 0.,
            }
        }
    }

    fn hovering(&mut self, key: &str, on: bool, now: f32) {
        if on {
            self.hover = Some(key.into());
            self.hovered_at = now;
        } else if self.hover.as_deref() == Some(key) {
            self.hover = None;
            self.left = Some((key.into(), now));
            self.moved = now;
        }
    }
}

fn answer(reply: &mpsc::Receiver<Option<Status>>) -> Option<Option<Status>> {
    match reply.try_recv() {
        Ok(status) => Some(status),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => Some(None),
    }
}

/// The rectangle a computer's tile sits in, for the way in and out of its desktop.
pub fn spot(s: &State, key: &str, w: f32, h: f32) -> ([f32; 4], f32, f32) {
    let list = s.home.entries(&s.flow);
    let desk = Desk::new(w, h, list.len());
    let i = list.iter().position(|e| e.key == key).unwrap_or(0);
    let mut tile = desk.tile(i);
    tile[1] = tile[1].min(h - tile[3] - 20.);
    (tile, desk.radius(), desk.icon())
}

pub fn connect(s: &mut State, entry: &Entry, now: f32) {
    if s.viewer.is_some() || !entry.reachable() {
        return;
    }
    s.home.menu = false;
    s.home.error = None;
    s.viewer = Some(Viewer::open(
        Target {
            key: entry.key.clone(),
            name: entry.name.clone(),
            os: entry.os.clone(),
            address: entry.address.clone(),
        },
        now,
        s.wake.clone(),
        s.home.saved.choices.clone(),
    ));
}

fn submit(s: &mut State, tx: &mut Tx) {
    let now = tx.clock() as f32;
    match tidy(
        &s.home.address.text,
        s.flow.identity.as_ref(),
        &s.home.saved.computers,
    ) {
        Ok(address) => {
            s.home.address = TextEdit::default();
            // A computer that is already on the desk keeps its own tile.
            let known = s
                .home
                .entries(&s.flow)
                .into_iter()
                .find(|e| !e.this() && host(&e.address) == host(&address));
            let own = s.flow.identity.as_ref().is_some_and(|a| a.dns == host(&address));
            if own {
                s.home.error = Some("That’s the computer you’re on right now.".into());
                return;
            }
            let entry = match known {
                Some(mut entry) => {
                    entry.address = address;
                    entry.kind = Kind::Added;
                    entry
                }
                None => {
                    s.home.remember(&address);
                    s.home
                        .entries(&s.flow)
                        .into_iter()
                        .find(|e| e.key == address)
                        .expect("the address was just added")
                }
            };
            connect(s, &entry, now);
        }
        Err(message) => s.home.error = Some(message),
    }
}

pub fn icon(os: &str, size: f32, ink: Color) -> El {
    let shape = match os.to_ascii_lowercase().as_str() {
        "windows" => {
            // The mark fills 22 of its 24 points, as it does when the sunrise lands on it.
            let r = size * 11. / 24.;
            let mark = canvas(crate::finish::panes(r, 1., ink))
                .size(2. * r, 2. * r)
                .absolute(size / 24., size / 24.);
            return el().size(size, size).child(mark);
        }
        "macos" | "darwin" => {
            let path = Path::from_svg(
                "M12.152 6.896c-.948 0-2.415-1.078-3.96-1.04-2.04.027-3.91 1.183-4.961 3.014-2.117 3.675-.546 9.103 1.519 12.09 1.013 1.454 2.208 3.09 3.792 3.039 1.52-.065 2.09-.987 3.935-.987 1.831 0 2.35.987 3.96.948 1.637-.026 2.676-1.48 3.676-2.948 1.156-1.688 1.636-3.325 1.662-3.415-.039-.013-3.182-1.221-3.22-4.857-.026-3.04 2.48-4.494 2.597-4.559-1.429-2.09-3.623-2.324-4.39-2.376-2-.156-3.675 1.09-4.61 1.09zM15.53 3.83c.843-1.012 1.4-2.427 1.245-3.83-1.207.052-2.662.805-3.532 1.818-.78.896-1.454 2.338-1.273 3.714 1.338.104 2.715-.688 3.559-1.701",
            );
            // Drawn on its own 24 point grid, then scaled about the middle.
            let mark = canvas(Shape::new().fill_path(&path, ink))
                .size(24., 24.)
                .absolute((size - 24.) / 2., (size - 24.) / 2.)
                .scale(size / 24.);
            return el().size(size, size).child(mark);
        }
        // A plain screen for a computer that has not said what it runs yet.
        _ => {
            let k = size / 24.;
            Shape::new()
                .rounded_rect([1. * k, 3. * k, 22. * k, 14. * k], 2.5 * k, ink)
                .rounded_rect([8. * k, 19. * k, 8. * k, 2. * k], k, ink)
        }
    };
    canvas(shape).size(size, size)
}

fn status(entry: &Entry) -> (String, Option<Color>) {
    match entry.kind {
        Kind::This { shared: true } => ("This computer".into(), None),
        Kind::This { shared: false } => ("This computer · Not shared".into(), None),
        Kind::Found { online: true } => ("Online".into(), Some(Color::srgb(0x38c987))),
        Kind::Found { online: false } => ("Offline".into(), Some(Color::srgb(0x6d6c69))),
        Kind::Added => ("Added by you".into(), None),
    }
}

fn caption(copy: String, dot: Option<Color>, size: f32, width: f32) -> El {
    let mut line = row().center_y().gap(6.);
    if let Some(dot) = dot {
        line = line.child(el().size(7., 7.).radius(3.5).fill(dot));
    }
    line.child(
        text(copy)
            .max_w(width)
            .max_lines(1)
            .font(TextStyle::new(size, 400.).tracking(-0.14))
            .color(muted()),
    )
}

fn reveal(entered: f32, order: usize) -> (f32, f32) {
    let enter = Easing::cubic(0.2, 0.7, 0.2, 1.);
    let age = entered - 0.08 * order as f32;
    (
        enter.eval(unit(age / 0.6)),
        14. * (1. - enter.eval(unit(age / 0.7))),
    )
}

/// `age` counts from the moment the screen appears. `skip_mark` leaves this computer's tile to the
/// sunrise, which is still flying into it.
pub fn render(mut root: El, w: f32, h: f32, s: &State, age: f32, skip_mark: bool) -> El {
    let f = &s.flow;
    let list = s.home.entries(f);
    let desk = Desk::new(w, h, list.len());
    root = if desk.list {
        rows(root, w, h, &list, desk, age, skip_mark)
    } else {
        tiles(root, w, s, &list, desk, age, skip_mark)
    };
    let (fade, _) = reveal(age, 0);
    root = root.child(
        text("nanoctl")
            .key("brand")
            .font(TextStyle::new(14., 400.).mono())
            .color(white())
            .absolute(20., 14.)
            .opacity(fade),
    );
    let (fade, slide) = reveal(age, list.len().min(4) + 2);
    root = root.child(field(w, s).absolute(0., h - 62. + slide).opacity(fade));
    if let Some(error) = &s.home.error {
        root = root.child(
            el().key("home-error")
                .w(w)
                .center()
                .absolute(0., h - 88.)
                .child(
                    text(error.clone())
                        .max_w(w - 40.)
                        .max_lines(1)
                        .help_when_truncated(error.clone())
                        .font(TextStyle::new(13., 400.))
                        .color(Color::srgb(0xffb4a8)),
                ),
        );
    }
    root = root.child(gear(w, fade));
    if s.home.menu {
        root = root.child(menu(w, h, s));
    }
    root
}

#[allow(clippy::too_many_arguments)]
fn tiles(
    mut root: El,
    w: f32,
    s: &State,
    list: &[Entry],
    desk: Desk,
    age: f32,
    skip_mark: bool,
) -> El {
    let now = s.flow.time;
    let Desk {
        width,
        height,
        top,
        compact,
        ..
    } = desk;
    let (name_size, sub_size) = if compact { (13., 12.) } else { (16., 14.) };
    let (fade, slide) = reveal(age, 0);
    root = root.child(
        el().key("title")
            .w(w)
            .center()
            .absolute(0., top - if compact { 66. } else { 84. } + slide)
            .opacity(fade)
            .child(
                text("Your computers")
                    .font(TextStyle::new(32., 400.).tracking(-1.15))
                    .color(white()),
            ),
    );
    for (i, entry) in list.iter().enumerate() {
        let [x, y, ..] = desk.tile(i);
        let (fade, slide) = reveal(age, i + 1);
        let live = entry.reachable();
        let this = entry.this();
        let lift = if live { s.home.lift(&entry.key, now) } else { 0. };
        let bright = this || live;
        let (copy, dot) = status(entry);
        let mut tile = el()
            .key(format!("pc-{}", entry.key))
            .size(width, height + 66.)
            .absolute(x, y + slide)
            .opacity(fade)
            .child(
                el().w(width)
                    .center()
                    .absolute(0., height + 18.)
                    .child(
                        text(entry.name.clone())
                            .max_w(width)
                            .max_lines(1)
                            .help_when_truncated(entry.name.clone())
                            .font(TextStyle::new(name_size, 500.).tracking(-0.14))
                            .color(if bright { white() } else { soft() }),
                    ),
            )
            .child(
                el().w(width)
                    .center()
                    .absolute(0., height + 42.)
                    .child(caption(copy, dot, sub_size, width)),
            );
        if !(this && skip_mark) {
            tile = tile.child(
                el().size(width, height)
                    .absolute(0., -5. * lift)
                    .center()
                    .radius(12.)
                    .fill(Color::srgb(0x0b0b0b))
                    .border(1., Color::srgb(0x2c2c2b).mix(Color::srgb(0x8b8a87), lift))
                    .child(icon(&entry.os, desk.icon(), white()).opacity(if bright {
                        1.
                    } else {
                        0.3
                    })),
            );
        }
        if live {
            tile = pressable(tile, entry, true);
        }
        root = root.child(tile);
    }
    let hint = top + height + if compact { 87. } else { 107. };
    if list.len() == 1 {
        let [x, y, ..] = desk.tile(1);
        let (fade, slide) = reveal(age, 2);
        root = root.child(
            el().key("placeholder")
                .size(width, height + 66.)
                .absolute(x, y + slide)
                .opacity(fade)
                .child(canvas(dashes(width, height)).size(width, height).absolute(0., 0.))
                .child(
                    el().w(width).center().absolute(0., height + 18.).child(
                        text("Your next one")
                            .font(TextStyle::new(name_size, 500.).tracking(-0.14))
                            .color(soft()),
                    ),
                )
                .child(
                    el().w(width)
                        .center()
                        .absolute(0., height + 42.)
                        .child(caption("Not added yet".into(), None, sub_size, width)),
                ),
        );
    }
    let copy = if list.len() > 1 {
        "Click a computer to connect."
    } else if w >= 620. {
        "Install nanoctl on another computer connected to your Tailnet and it’ll show up here."
    } else {
        "Install nanoctl on another computer connected to\nyour Tailnet and it’ll show up here."
    };
    let (fade, slide) = reveal(age, list.len() + 2);
    for (i, line) in copy.lines().enumerate() {
        root = root.child(
            el().key(if i == 0 { "hint" } else { "hint2" })
                .w(w)
                .center()
                .absolute(0., hint + 20. * i as f32 + slide)
                .opacity(fade)
                .child(
                    text(line)
                        .font(TextStyle::new(14., 400.).tracking(-0.14))
                        .color(muted()),
                ),
        );
    }
    root
}

#[allow(clippy::too_many_arguments)]
fn rows(
    root: El,
    w: f32,
    h: f32,
    list: &[Entry],
    desk: Desk,
    age: f32,
    skip_mark: bool,
) -> El {
    let (fade, slide) = reveal(age, 0);
    let wide = w - 2. * desk.left;
    let mut body = col().w(wide);
    for (i, entry) in list.iter().enumerate() {
        let (fade, slide) = reveal(age, (i + 1).min(8));
        let bright = entry.this() || entry.reachable();
        let (mut copy, dot) = status(entry);
        let system = match entry.os.to_ascii_lowercase().as_str() {
            "windows" => " · Windows",
            "macos" | "darwin" => " · macOS",
            _ => "",
        };
        if !entry.this() {
            copy.push_str(system);
        }
        let thumb = if entry.this() && skip_mark {
            el().size(76., 43.)
        } else {
            el().size(76., 43.)
                .center()
                .radius(7.)
                .fill(Color::srgb(0x0b0b0b))
                .border(1., Color::srgb(0x2c2c2b))
                .child(icon(&entry.os, desk.icon(), white()).opacity(if bright { 1. } else { 0.3 }))
        };
        let mut line = row()
            .key(format!("pc-{}", entry.key))
            .w(wide)
            .h(61.)
            .center_y()
            .gap(14.)
            .opacity(fade)
            .child(thumb)
            .child(
                col()
                    .gap(3.)
                    .grow(1.)
                    .child(
                        text(entry.name.clone())
                            .max_w(wide - 220.)
                            .max_lines(1)
                            .help_when_truncated(entry.name.clone())
                            .font(TextStyle::new(15., 500.).tracking(-0.14))
                            .color(if bright { white() } else { soft() }),
                    )
                    .child(caption(copy, dot, 13., wide - 220.)),
            );
        if entry.reachable() {
            line = line.child(pressable(small("Connect", true), entry, false));
        }
        if i > 0 {
            body = body.child(el().size(wide, 1.).fill(Color::srgb(0x222221)).opacity(fade));
        }
        body = body.child(el().child(line).pt(slide));
    }
    root.child(
        el().key("title")
            .absolute(desk.left, 64. + slide)
            .opacity(fade)
            .child(
                text("Your computers")
                    .font(TextStyle::new(32., 400.).tracking(-1.15))
                    .color(white()),
            ),
    )
    .child(
        el().key("computers")
            .size(wide, (h - 110. - 96.).max(61.))
            .absolute(desk.left, 110.)
            .scroll(rune::ScrollSpec::default())
            .child(body),
    )
}

fn pressable(base: El, entry: &Entry, lifts: bool) -> El {
    let press = entry.clone();
    let mut this = base
        .role("button")
        .label(format!("Connect to {}", entry.name))
        .cursor(Cursor::Pointer)
        .focusable(true)
        .focus_ring(2., 2., Color::srgb(0x8fcaff))
        .on_press(move |s: &mut State, tx: &mut Tx| {
            let now = tx.clock() as f32;
            s.flow.time = now;
            connect(s, &press, now);
        });
    if lifts {
        let key = entry.key.clone();
        this = this.on_hover_change(move |s: &mut State, on, tx: &mut Tx| {
            let now = tx.clock() as f32;
            s.flow.time = now;
            s.home.hovering(&key, on, now);
        });
    }
    if entry.kind == Kind::Added {
        let address = entry.address.clone();
        this = this.on_secondary_press(move |s: &mut State, _, _: &mut Tx| s.home.forget(&address));
    }
    this
}

/// A compact button that is as wide as its label.
pub fn small(label: &'static str, primary: bool) -> El {
    el().h(34.)
        .px(16.)
        .center()
        .radius(8.)
        .fill(if primary {
            Color::WHITE
        } else {
            Color::srgba(0xffffff1f)
        })
        .hover_fill(if primary {
            Color::srgb(0xe6e5e3)
        } else {
            Color::srgba(0xffffff2e)
        })
        .press_scale(0.975)
        .role("button")
        .label(label)
        .focusable(true)
        .focus_ring(2., 2., Color::srgb(0x8fcaff))
        .child(
            text(label)
                .font(TextStyle::new(14., 500.).tracking(-0.14))
                .color(Color::srgb(if primary { 0x16110e } else { 0xf5f5f4 })),
        )
}

fn dashes(width: f32, height: f32) -> Shape {
    let path = Path::new().polygon(rune::shape::rounded_rect_points(
        [1., 1., width - 2., height - 2.],
        [12.; 4],
    ));
    let border = path.transformed_sampler([0.; 2], [1.; 2]);
    let count = (border.length() / 7.).round() as usize;
    let mut outline = Shape::new();
    for i in 0..count {
        let at = |offset: f32| {
            border
                .sample_at((i as f32 + offset) * border.length() / count as f32)
                .unwrap()
                .point
        };
        outline = outline.stroke([at(0.), at(0.5)], 1., Color::srgb(0x4a4947));
    }
    outline
}

fn field(w: f32, s: &State) -> El {
    let wide = (w - 40.).min(400.);
    let mut line = row()
        .key("address-row")
        .size(wide, 42.)
        .center_y()
        .pl(14.)
        .pr(4.)
        .gap(8.)
        .radius(10.)
        .fill(Color::srgb(0x141413))
        .border(1., Color::srgb(0x2c2c2b))
        .hover_border(Color::srgb(0x4a4947))
        .child(
            text_input(
                &s.home.address,
                TextStyle::new(14., 400.).tracking(-0.14).lh(20.),
            )
            .key("address")
            .label("Computer address")
            .single_line()
            .grow(1.)
            .color(white())
            .placeholder("Or type a computer’s address", Color::srgb(0x8b8a87))
            .on_edit(|s: &mut State| &mut s.home.address)
            .on_input_change(|s: &mut State, _: &mut Tx| s.home.error = None)
            .on_submit(submit),
        );
    if !s.home.address.text.trim().is_empty() {
        line = line.child(small("Connect", true).key("address-go").on_press(submit));
    }
    el().key("address-bar").w(w).center().child(line)
}

fn gear(w: f32, fade: f32) -> El {
    let ink = muted();
    let mut shape = Shape::new();
    // Two sliders read as settings at this size, where a cog turns to mush.
    for (y, knob) in [(5., 11.), (11., 5.)] {
        shape = shape
            .rounded_rect([0., y - 0.75, 16., 1.5], 0.75, ink)
            .rounded_rect([knob - 2.5, y - 2.5, 5., 5.], 2.5, white());
    }
    el().key("settings")
        .size(34., 30.)
        .absolute(w - 48., 8.)
        .center()
        .radius(8.)
        .opacity(fade)
        .hover_fill(Color::srgba(0xffffff1a))
        .cursor(Cursor::Pointer)
        .role("button")
        .label("Settings")
        .focusable(true)
        .focus_ring(2., 2., Color::srgb(0x8fcaff))
        .child(canvas(shape).size(16., 16.))
        .on_press(|s: &mut State| s.home.menu = !s.home.menu)
}

fn item(key: &'static str, copy: &str) -> El {
    row()
        .key(key)
        .w(236.)
        .h(38.)
        .px(12.)
        .center_y()
        .radius(7.)
        .hover_fill(Color::srgba(0xffffff14))
        .cursor(Cursor::Pointer)
        .role("button")
        .label(copy.to_owned())
        .focusable(true)
        .focus_ring(2., -2., Color::srgb(0x8fcaff))
        .child(
            text(copy.to_owned())
                .font(TextStyle::new(14., 400.).tracking(-0.14))
                .color(white()),
        )
}

fn menu(w: f32, h: f32, s: &State) -> El {
    let f = &s.flow;
    let mut list = col()
        .key("menu")
        .padding(6.)
        .radius(12.)
        .fill(Color::srgb(0x1a1a19))
        .border(1., Color::srgb(0x33332f))
        .absolute(w - 262., 44.);
    if s.home.shared {
        let on = !f.startup_off;
        list = list
            .child(
                item("menu-startup", "Start when I sign in")
                    .role("switch")
                    .checked(on)
                    .child(el().grow(1.))
                    .child(
                        el().size(34., 20.)
                            .radius(10.)
                            .fill(if on { Color::WHITE } else { Color::srgb(0x4a4947) })
                            .child(
                                el().size(16., 16.)
                                    .radius(8.)
                                    .absolute(if on { 16. } else { 2. }, 2.)
                                    .fill(if on { Color::srgb(0x16110e) } else { white() }),
                            ),
                    )
                    .on_press(|s: &mut State| {
                        s.flow.startup_off = !s.flow.startup_off;
                        if let Some(account) = s.flow.identity.clone() {
                            s.home.start = Some(Check::run(
                                Page::Starting,
                                Some(account),
                                !s.flow.startup_off,
                            ));
                        }
                    }),
            )
            .child(
                item(
                    "menu-copy",
                    if f.copied {
                        "Copied"
                    } else {
                        "Copy this computer’s address"
                    },
                )
                .on_press(|s: &mut State, tx: &mut Tx| {
                    if let Some(account) = &s.flow.identity {
                        tx.copy(address(account));
                        s.flow.copied = true;
                    }
                }),
            );
    }
    list = list.child(
        item(
            "menu-setup",
            if s.home.shared {
                "Run setup again"
            } else {
                "Set up this computer"
            },
        )
        .on_press(|s: &mut State| {
            s.home.menu = false;
            s.flow.restart();
        }),
    );
    if cfg!(feature = "prealpha") {
        list = list.child(item("menu-reset", "Reset everything").on_press(|s: &mut State| {
            s.home.menu = false;
            s.flow.confirm_remove = true;
        }));
    }
    el().key("menu-back")
        .size(w, h)
        .absolute(0., 0.)
        .on_press(|s: &mut State| {
            s.home.menu = false;
            s.flow.copied = false;
        })
        .child(list)
}

fn address(account: &Account) -> String {
    #[cfg(feature = "prealpha")]
    return format!(
        "https://{}:{}",
        account.dns,
        crate::setup_protocol::TEST_PORT
    );
    #[cfg(not(feature = "prealpha"))]
    format!("https://{}:7337", account.dns)
}

/// Sample computers for headless checks of the design.
pub fn sample(home: &mut Home, names: &[(&str, &str, bool)]) {
    let tail = "example.ts.net";
    let computers: Vec<_> = names
        .iter()
        .map(|(name, os, _)| Computer {
            name: (*name).into(),
            dns: format!("{name}.{tail}"),
            os: (*os).into(),
            ip: "100.64.0.7".into(),
            url: Some(format!("https://{name}.{tail}:17337")),
        })
        .collect();
    let account = Account {
        login: "alex@example.com".into(),
        dns: format!("office-pc.{tail}"),
    };
    home.found(account, computers);
    home.online = names
        .iter()
        .filter(|(.., on)| *on)
        .map(|(name, ..)| format!("{name}.{tail}"))
        .collect();
    home.shared = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Account {
        Account {
            login: "me@example.com".into(),
            dns: "desk.example.ts.net".into(),
        }
    }
    fn computer(name: &str, on: bool) -> Computer {
        let dns = format!("{name}.example.ts.net");
        Computer {
            name: name.into(),
            os: "windows".into(),
            ip: "100.64.0.7".into(),
            url: on.then(|| format!("https://{dns}:17337")),
            dns,
        }
    }

    #[test]
    fn typed_addresses_become_names_the_certificate_covers() {
        let me = account();
        let known = [computer("office", true)];
        let tidy = |typed| tidy(typed, Some(&me), &known);
        assert_eq!(tidy("office").unwrap(), "office.example.ts.net");
        assert_eq!(tidy(" Office:7337 ").unwrap(), "office.example.ts.net:7337");
        assert_eq!(
            tidy("https://pc.other.ts.net/").unwrap(),
            "pc.other.ts.net"
        );
        assert_eq!(
            tidy("https://pc.other.ts.net:443").unwrap(),
            "pc.other.ts.net:443"
        );
        assert_eq!(tidy("100.64.0.7").unwrap(), "office.example.ts.net");
        for bad in ["", "  ", "http://office", "100.64.0.9", "a b", "x/path", "a?b"] {
            assert!(tidy(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_known_computer_stays_listed_while_offline() {
        let mut home = Home::default();
        let f = Flow::default();
        home.found(
            account(),
            vec![computer("office", true), computer("phone", false)],
        );
        let names = |home: &Home| {
            home.entries(&f)
                .into_iter()
                .skip(1)
                .map(|e| (e.name, e.kind))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&home),
            [("office".into(), Kind::Found { online: true })]
        );
        home.found(account(), vec![computer("office", false)]);
        assert_eq!(
            names(&home),
            [("office".into(), Kind::Found { online: false })]
        );
        // Another account must never see the first one's computers.
        let mut other = account();
        other.login = "other@example.com".into();
        home.found(other, vec![computer("office", false)]);
        assert!(names(&home).is_empty());
    }

    #[test]
    fn an_added_address_does_not_repeat_a_computer() {
        let mut home = Home::default();
        home.remember("office.example.ts.net:7337");
        assert_eq!(home.entries(&Flow::default()).len(), 2);
        home.found(account(), vec![computer("office", true)]);
        let list = home.entries(&Flow::default());
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].kind, Kind::Found { online: true });
    }

    #[test]
    fn four_computers_turn_the_tiles_into_a_list() {
        assert!(!Desk::new(710., 528., 3).list);
        assert!(Desk::new(710., 528., 4).list);
        for n in 1..=3 {
            let desk = Desk::new(400., 460., n);
            let last = desk.tile(n.max(2) - 1);
            assert!(desk.tile(0)[0] >= 0. && last[0] + last[2] <= 400.);
        }
    }
}
