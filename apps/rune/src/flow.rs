use crate::{State, ease};
use Page::*;

const LOCK_MORPH: f32 = 1.7;
const PAD_MORPH: f32 = 0.95;
const PANEL_SWAP: f32 = 0.23 + 0.7; // Finish the text entrance before fading it out.

#[derive(Default, Clone, Copy)]
pub enum Preview {
    #[default]
    Setup,
    Live,
    Missing,
    SignedOut,
    ExistingHost,
    AlreadyEnabled(f32),
}

impl Preview {
    // Only the demo supplies these completion times. The animation never
    // treats the end of a timer as proof that the operation succeeded.
    fn result(self, page: Page) -> Option<(f32, Page)> {
        Some(match (self, page) {
            (Self::Live, _) => return None,
            (Self::ExistingHost, Checking) => (0., Enabled),
            (Self::AlreadyEnabled(delay), Checking) => (delay, Enabled),
            (_, Installing) => (2.8, Fresh),
            (_, Checking) => (2.5, Https),
            (_, Enable) => (2.6, Certificate),
            (_, Certificate) => (2.4, Locked),
            (_, Adding) => (3., Ready),
            (_, Finding) => (2.4, Empty),
            (_, Browser) => (2.8, SignedIn),
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Welcome,
    Probe,
    Starting,
    StartError,
    Removing,
    RemoveError,
    DriverHelp,
    Found,
    Download,
    Login,
    HostError,
    NetworkError,
    Changed,
    Confirm,
    Verified,
    Blocked,
    CertError,
    SwitchHelp,
    DnsHelp,
    Missing,
    Installing,
    Fresh,
    SignedOut,
    Account,
    Warn,
    Browser,
    SignedIn,
    Checking,
    Https,
    Enable,
    Certificate,
    Locked,
    Enabled,
    DriverPresent,
    Controller,
    Adding,
    Ready,
    Startup,
    Sunrise,
    Finding,
    Empty,
}
impl Page {
    pub fn busy(self) -> bool {
        matches!(
            self,
            Starting
                | Removing
                | Probe
                | Installing
                | Browser
                | Checking
                | Enable
                | Certificate
                | Adding
                | Finding
        )
    }
    pub fn account(self) -> bool {
        matches!(self, Account | SignedIn | Empty)
    }
}

#[derive(Clone, Copy)]
pub struct Return {
    zoom: f32,
    lock: f32,
    pad: f32,
    power: f32,
}
impl Return {
    fn unlock_at(self) -> f32 {
        0.32 * self.power + 0.36 * self.pad
    }
}

#[derive(Clone, Default)]
pub struct Flow {
    pub page: Page,
    pub preview: Preview,
    pub previous: Page,
    pub base: Page,
    pub laptop: bool,
    pub identity: Option<crate::protocol::Account>,
    pub hosts: Vec<String>,
    pub selected: usize,
    pub confirm_remove: bool,
    pub copied: bool,
    pub driver_present: bool,
    pub switched: bool,
    pub startup_off: bool,
    switched_at: f32,
    switch_from: [f32; 3],
    pub time: f32,
    pub changed: f32,
    pub zoom_start: f32,
    pub lock_start: Option<f32>,
    pub closed: Option<f32>,
    pub pad_start: Option<f32>,
    pub done: Option<f32>,
    pub missed_at: Option<f32>,
    pub clear_at: Option<f32>,
    pub wave: f32,
    pub exit: Option<Return>,
    pub power_start: Option<f32>,
}
impl Flow {
    // Freeze decorative motion and show the final pose of the current page.
    // Operation deadlines stay on the original clock.
    pub fn still(&self) -> Self {
        let mut pose = self.clone();
        pose.time = 7.;
        pose.zoom_start = 0.;
        pose.changed = 0.;
        pose.switched_at = 0.;
        pose.wave = 0.;
        pose.done = None;
        for start in [
            &mut pose.lock_start,
            &mut pose.closed,
            &mut pose.pad_start,
            &mut pose.power_start,
            &mut pose.missed_at,
            &mut pose.clear_at,
        ]
        .into_iter()
        .flatten()
        {
            *start = 0.;
        }
        pose
    }

    pub fn age(&self) -> f32 {
        self.time - self.changed
    }
    pub fn since(&self, start: Option<f32>) -> f32 {
        start.map_or(0., |t| (self.time - t).max(0.))
    }
    pub fn zoom(&self) -> f32 {
        if let Some(exit) = self.exit {
            exit.zoom * (1. - (self.age() - exit.unlock_at()).max(0.) / 1.5).max(0.)
        } else if self.page == Welcome {
            0.
        } else {
            ((self.time - self.zoom_start) / 2.3).min(1.)
        }
    }
    pub fn lock(&self) -> f32 {
        if let Some(exit) = self.exit {
            exit.lock * (1. - self.unlock_age() / 0.9).max(0.)
        } else {
            (self.since(self.lock_start) / LOCK_MORPH).min(1.)
        }
    }
    pub fn pad(&self) -> f32 {
        if let Some(exit) = self.exit {
            exit.pad * (1. - ease((self.age() - exit.power * 0.32) / (exit.pad * 0.36).max(0.001)))
        } else {
            ease(self.since(self.pad_start) / PAD_MORPH)
        }
    }
    pub fn unlock_age(&self) -> f32 {
        self.exit
            .map_or(0., |exit| (self.age() - exit.unlock_at()).max(0.))
    }
    pub fn power(&self) -> f32 {
        if let Some(exit) = self.exit {
            exit.power * (1. - ease(self.age() / (exit.power * 0.32).max(0.001)))
        } else {
            ease(self.since(self.power_start) / 0.9)
        }
    }
    pub fn go(&mut self, page: Page) {
        self.go_at(page, self.time);
    }

    fn go_at(&mut self, page: Page, at: f32) {
        self.previous = self.page;
        self.page = page;
        self.changed = at;
        self.done = None;
        match page {
            Probe | Account | Missing | SignedOut if self.previous == Welcome => {
                self.zoom_start = at;
                self.done = (page == Account).then_some(at + 1.75);
            }
            Warn => self.base = self.previous,
            Empty => {
                if self.previous == Finding {
                    self.missed_at = Some(at);
                }
                self.clear_at = None;
            }
            Finding | Browser | SwitchHelp if self.missed_at.is_some() => {
                self.clear_at.get_or_insert(at + 0.23);
            }
            Checking => {
                self.lock_start.get_or_insert(at);
            }
            Verified | Locked | Enabled => {
                self.closed = Some(at);
                self.done = Some(at);
            }
            Controller | DriverPresent => {
                self.pad_start = Some(at);
                if page == DriverPresent {
                    self.done = Some(at + 1.);
                }
            }
            Fresh | SignedIn | Ready => self.done = Some(at),
            Startup => {
                self.switched_at = at - 1.;
                self.power_start = Some(at);
            }
            _ => {}
        }
    }
    pub fn restart(&mut self) {
        *self = Self {
            preview: self.preview,
            time: self.time,
            ..Self::default()
        };
    }
    pub fn back(&mut self) {
        if self.exit.is_none() {
            self.clear_at.get_or_insert(self.time);
            self.exit = Some(Return {
                zoom: self.zoom(),
                lock: self.lock(),
                pad: self.pad(),
                power: self.power(),
            });
            self.changed = self.time;
            self.done = None;
        }
    }
    // A second click can reverse the switch before its spring has settled.
    pub fn switch_pose(&self) -> [f32; 3] {
        let age = self.time - self.switched_at;
        let t = (age / 0.28).clamp(0., 1.);
        let spring = rune::Easing::cubic(0.3, 1.4, 0.5, 1.).eval(t);
        let tint = rune::Easing::cubic(0.25, 0.1, 0.25, 1.).eval((age / 0.25).clamp(0., 1.));
        let target = if self.startup_off { 0. } else { 1. };
        let progress = [spring, tint, t];
        std::array::from_fn(|i| self.switch_from[i] + (target - self.switch_from[i]) * progress[i])
    }
    pub fn toggle(&mut self) {
        if self.page != Startup || self.exit.is_some() {
            return;
        }
        self.switch_from = self.switch_pose();
        self.startup_off = !self.startup_off;
        self.switched_at = self.time;
    }
    // The operation runs concurrently with its entrance. Slow results incur
    // no extra delay. An early result only waits for unfinished motion.
    pub fn minimum_duration(&self) -> f32 {
        let minimum = match self.page {
            Checking => self.changed + LOCK_MORPH,
            Adding => self.pad_start.unwrap_or(self.changed) + PAD_MORPH,
            _ => self.changed + PANEL_SWAP,
        };
        minimum - self.changed
    }

    pub fn tick(&mut self, now: f32) -> bool {
        let dt = (now - self.time).max(0.);
        self.time = now;
        let busy = (self.page.busy() && self.exit.is_none()) as u8 as f32;
        self.wave += (busy - self.wave) * (1. - (-dt / 0.13).exp());

        if self.exit.is_some() {
            if self.unlock_age() >= 1.96 {
                self.restart();
            }
            return true;
        }
        if self.page == Sunrise {
            return self.age() < 6.2;
        }
        // A late frame must not push the following transition back by another frame.
        while let Some((delay, next)) = self.preview.result(self.page) {
            let deadline = self.changed + delay.max(self.minimum_duration());
            if now < deadline {
                break;
            }
            if next == SignedIn && self.previous == Warn {
                self.switched = !self.switched;
            }
            self.go_at(next, deadline);
        }
        self.lock_start.is_none()
            || self.page.busy()
            || self.done.is_some_and(|at| now < at + 1.1)
            || self.age() < 1.15
            || self.time - self.switched_at < 0.3
    }
}

impl State {
    pub fn activate(&mut self, label: &str) {
        let f = &mut self.flow;
        let welcome = matches!(label, "Set up this computer" | "Connect to my computer");
        let zoom = f.zoom();
        if f.exit.is_some() {
            if !welcome || f.unlock_age() < 1.05 {
                return;
            }
            f.restart();
        }
        if label == "Cancel" && f.confirm_remove {
            f.confirm_remove = false;
            return;
        }
        if label == "Reset" && f.confirm_remove {
            f.confirm_remove = false;
            f.go(Removing);
            f.previous = Removing;
            f.zoom_start = f.time - 3.;
            self.check = Some(crate::setup::Check::start(Removing, None, false));
            return;
        }
        if matches!(f.preview, Preview::Live) && f.page != Welcome {
            let next = match (f.page, label) {
                (_, "Back") => {
                    f.back();
                    return;
                }
                (Account | Empty | Found, "Switch account") => Warn,
                (Warn, "Cancel") => f.base,
                (Found, "Next") => {
                    f.selected = (f.selected + 1) % f.hosts.len();
                    return;
                }
                (Account, "Continue") if f.laptop => {
                    #[cfg(target_os = "macos")]
                    if !rune::is_headless() {
                        if let (Ok(address), Some(wake)) =
                            (std::env::var("NANOCTL_RUNE_HOST"), self.wake.clone())
                        {
                            self.stream = Some(crate::stream::Stream::connect(&address, wake));
                            return;
                        }
                    }
                    Finding
                }
                (Empty, "Try again") => Finding,
                (Locked, "Continue") if f.driver_present => DriverPresent,
                (Locked, "Continue") => Controller,
                (Controller, "Get driver") => DriverHelp,
                (DriverHelp, "Check again") => Adding,
                (Controller | DriverHelp, "Not now") | (Ready | DriverPresent, "Continue") => {
                    Startup
                }
                (Startup, "Continue") | (StartError, "Retry") => Starting,
                (RemoveError, "Retry") => Removing,
                (Warn, "Switch") => SwitchHelp,

                (Account, "Continue") => Checking,
                (Https, "Open Tailscale") => DnsHelp,
                (Confirm | CertError, "Get certificate") if !rune::is_headless() => Certificate,
                (_, "Try again" | "Check again") if f.lock_start.is_some() => Checking,
                (_, "Try again" | "Check again") => Probe,
                _ => return,
            };
            f.go(next);
            if matches!(
                next,
                Probe | Checking | Certificate | Starting | Adding | Finding | Removing
            ) {
                let identity = if matches!(next, Certificate | Starting)
                    || (cfg!(feature = "prealpha") && next == Checking)
                {
                    f.identity.clone()
                } else {
                    None
                };
                self.check = Some(crate::setup::Check::start(next, identity, !f.startup_off));
            }
            return;
        }
        match (f.page, label) {
            (Welcome, _) if welcome => {
                f.laptop = label == "Connect to my computer";
                f.go(match f.preview {
                    Preview::Live => {
                        self.check = Some(crate::setup::Check::start(Probe, None, false));
                        Probe
                    }
                    Preview::Missing => Missing,
                    Preview::SignedOut => SignedOut,
                    _ => Account,
                });
                f.zoom_start -= zoom * 2.3;
            }
            (Missing, "Install Tailscale") => f.go(Installing),
            (Fresh | SignedOut, "Sign in") => {
                f.base = f.page;
                f.go(Browser);
            }
            (_, "Back") => f.back(),
            (_, "Switch account") => f.go(Warn),
            (Warn, "Switch") => f.go(Browser),
            (Warn | Browser, "Cancel") => {
                let base = f.base;
                f.go(base);
                f.done = None;
            }
            (Account | SignedIn, "Continue") | (Empty, "Try again") => {
                if f.laptop {
                    #[cfg(target_os = "macos")]
                    if !rune::is_headless() {
                        if let (Ok(address), Some(wake)) =
                            (std::env::var("NANOCTL_RUNE_HOST"), self.wake.clone())
                        {
                            self.stream = Some(crate::stream::Stream::connect(&address, wake));
                            return;
                        }
                    }
                    f.go(Finding);
                } else {
                    f.go(Checking);
                }
            }
            (Https, "Open Tailscale") => f.go(Enable),
            (Enable, "Cancel") => f.go(Https),
            (Locked | Enabled, "Continue") => f.go(match f.preview {
                Preview::ExistingHost => DriverPresent,
                _ => Controller,
            }),
            (Controller, "Add it") => f.go(Adding),
            (Controller, "Not now") | (Ready | DriverPresent, "Continue") => f.go(Startup),
            (Startup, "Continue") => f.go(Sunrise),
            _ => {}
        }
    }
}
