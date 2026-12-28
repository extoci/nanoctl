#![cfg_attr(all(windows, feature = "prealpha"), windows_subsystem = "windows")]

mod art;
mod stream;
mod viewer;

// The shipping desktop app's session, input and audio code, compiled unchanged.
macro_rules! desktop {
    ($($(#[$on:meta])* $name:ident = $path:literal;)*) => {$(
        $(#[$on])*
        #[allow(dead_code, non_snake_case, unused_imports)]
        #[path = $path]
        mod $name;
    )*};
}
desktop! {
    #[cfg(any(target_os = "macos", windows))] audio = "../../desktop/src/audio.rs";
    #[cfg(any(target_os = "macos", windows))] audio_startup = "../../desktop/src/audio_startup.rs";
    #[cfg(any(target_os = "macos", windows))] control_writer = "../../desktop/src/control_writer.rs";
    #[cfg(any(target_os = "macos", windows))] controller_hub = "../../desktop/src/controller_hub.rs";
    #[cfg(target_os = "macos")] decoder = "../../desktop/src/decoder.rs";
    #[cfg(windows)] decoder = "decoder_windows.rs";
    #[cfg(any(target_os = "macos", windows))] dualsense = "../../desktop/src/dualsense.rs";
    #[cfg(windows)] game_mouse = "../../desktop/src/game_mouse.rs";
    #[cfg(any(target_os = "macos", windows))] gamepad = "../../desktop/src/gamepad.rs";
    #[cfg(any(target_os = "macos", windows))] pointer_lock = "../../desktop/src/pointer_lock.rs";
    protocol = "../../desktop/src/protocol.rs";
    #[cfg(any(target_os = "macos", windows))] relative_mouse_relay = "../../desktop/src/relative_mouse_relay.rs";
    #[cfg(any(target_os = "macos", windows))] session = "../../desktop/src/session.rs";
    #[cfg(windows)] xinput_pads = "../../desktop/src/xinput_pads.rs";
}
#[cfg(any(target_os = "macos", windows))]
use stream::rt;

use rune::{App, AppSpec, Color, Cx, El, PointerDispatch, TextStyle, Tx, col, el, row, text};

mod finish;
mod flow;
mod helper;
mod home;
#[cfg_attr(not(windows), allow(dead_code))]
mod low_delay;
mod panel;
#[cfg(feature = "prealpha")]
mod prealpha;
#[path = "../../../crates/nanoctl-agent/src/setup_protocol.rs"]
mod setup_protocol;
mod recorder;
mod settings;
mod setup;
use flow::{Flow, Page};

#[derive(Default)]
struct State {
    wake: Option<rune::Waker>,
    viewer: Option<viewer::Viewer>,
    home: home::Home,
    settings: settings::Settings,
    #[cfg(feature = "prealpha")]
    launched: bool,
    check: Option<setup::Check>,
    morph: art::Morph,
    flow: Flow,
}

fn ease(t: f32) -> f32 {
    let t = t.clamp(0., 1.);
    if t < 0.5 {
        8. * t.powi(4)
    } else {
        1. - 8. * (1. - t).powi(4)
    }
}

fn poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    let now = now as f32;
    #[cfg(feature = "prealpha")]
    if !s.launched {
        s.launched = true;
        if !rune::is_headless()
            && matches!(s.flow.preview, flow::Preview::Live)
            && s.flow.page == Page::Welcome
            && s.home.restore(&mut s.flow)
        {
            // Setup is done, so later launches open on the computers.
            s.flow.page = Page::Home;
            s.home.enter(now);
        }
    }
    let mut moving = s.flow.tick(now);
    if let Some(check) = &s.check {
        if check.poll(&mut s.flow) {
            s.check = None;
        }
        moving = true;
    }
    let mut changed = false;
    if matches!(s.flow.page, Page::Sunrise | Page::Home) {
        // The sunrise shrinks into a tile. New computers may not move it halfway.
        let landing = s.flow.page == Page::Sunrise && s.flow.age() > 4.;
        if !landing {
            let idle = s.viewer.is_none() && matches!(s.flow.preview, flow::Preview::Live);
            changed = s.home.tick(&mut s.flow, now, idle);
        }
        if s.flow.page == Page::Sunrise {
            s.home.shared = true;
            if s.flow.age() >= finish::LANDED {
                s.flow.go(Page::Home);
                s.home.entered = now - 2.;
            }
        } else if s.flow.previous == Page::Finding || s.flow.previous == Page::Empty {
            // Arriving from a search, once.
            s.flow.previous = Page::Home;
            let found = std::mem::take(&mut s.flow.hosts);
            s.home.begin(s.flow.identity.clone(), found, now);
        }
        if s.flow.page == Page::Home && s.viewer.is_none() {
            tx.wake_after(std::time::Duration::from_secs_f32(s.home.wait(now)));
            moving |= s.home.moving(now);
        }
    }
    changed |= settings::poll(s, now, tx);
    changed |= viewer::poll(s, now, tx);
    if moving {
        tx.instant();
        tx.wake_after(std::time::Duration::ZERO);
    }
    moving || changed
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let (w, h) = cx.window_size();
    let root = el().key("window").size(w, h).fill(Color::BLACK);
    let still = cx.system_reduced_motion().then(|| s.flow.still());
    let f = still.as_ref().unwrap_or(&s.flow);
    let body = if f.page == Page::Home {
        let mut behind = s.viewer.as_ref().map_or(1., |v| v.home(s.flow.time));
        if s.settings.out(s.flow.time) >= 1. {
            behind = 0.;
        }
        let root = if behind > 0. {
            let screen = el().key("home").size(w, h).absolute(0., 0.).opacity(behind);
            root.child(home::render(
                screen,
                w,
                h,
                s,
                s.flow.time - s.home.entered,
                false,
            ))
        } else {
            root
        };
        let root = settings::render(root, w, h, s);
        viewer::render(root, w, h, s)
    } else if f.page == Page::Sunrise {
        finish::render(root, w, h, f, s)
    } else {
        let root = root
            .child(art::computers(w, h, f.zoom(), f.laptop))
            .child(art::symbols(w, h, f, &s.morph));
        panel::render(root, w, h, f, still.is_some())
    };
    #[cfg(feature = "prealpha")]
    if matches!(f.preview, flow::Preview::Live) && !rune::is_headless() {
        return prealpha::controls(body, w, h, f);
    }
    body
}

fn sample(s: &mut State, others: &[(&str, &str, bool)]) {
    home::sample(&mut s.home, others);
    s.flow.identity = Some(setup_protocol::Account {
        login: "alex@example.com".into(),
        dns: "office-pc.example.ts.net".into(),
    });
    s.flow.page = Page::Home;
    s.flow.previous = Page::Home;
}

fn preview_check(s: &mut State, delay: f32) {
    s.flow.preview = flow::Preview::AlreadyEnabled(delay);
    s.activate("Set up this computer");
}

fn desktop(s: &mut State, address: &str, controls: bool) {
    sample(s, &[("gaming-rig", "windows", true)]);
    let target = viewer::Target {
        key: "gaming-rig.example.ts.net".into(),
        name: "gaming-rig".into(),
        os: "windows".into(),
        address: address.into(),
        offline: false,
    };
    let mut viewer = viewer::Viewer::open(target, 0., None, stream::Choices::default());
    if controls {
        viewer.show_panel(true, 2.);
    }
    s.viewer = Some(viewer);
}

fn unfolded(s: &mut State, part: viewer::Part) {
    desktop(s, "", true);
    if let Some(viewer) = &mut s.viewer {
        viewer.unfold(part);
    }
}

fn main() {
    #[cfg(all(feature = "prealpha", windows))]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--remove-host")) {
        let removed = prealpha::manage(Page::Removing, None, false).is_ok();
        std::process::exit(i32::from(!removed));
    }
    let spec = AppSpec {
        setup: Some(|s: &mut State, wake| s.wake = Some(wake)),
        min_size: Some((400., 460.)),
        poll: Some(poll),
        fonts: &[
            include_bytes!("../fonts/Geist-Regular.ttf"),
            include_bytes!("../fonts/Geist-Medium.ttf"),
            include_bytes!("../fonts/GeistMono-Regular.ttf"),
        ],
        families: ("Geist", "Geist Mono"),
        scenes: &[
            ("live", |s| s.flow.preview = flow::Preview::Live),
            ("preview", |s| s.flow.preview = flow::Preview::Setup),
            ("startup", |s| {
                s.flow.preview = flow::Preview::Setup;
                s.flow.zoom_start = -3.;
                s.flow.lock_start = Some(-3.);
                s.flow.closed = Some(-2.);
                s.flow.pad_start = Some(-1.);
                s.flow.page = Page::Ready;
                s.flow.go(Page::Startup);
            }),
            ("existing", |s| s.flow.preview = flow::Preview::ExistingHost),
            ("install", |s| s.flow.preview = flow::Preview::Missing),
            ("signed-out", |s| s.flow.preview = flow::Preview::SignedOut),
            ("setup", |s| {
                s.flow.preview = flow::Preview::Setup;
                s.activate("Set up this computer");
            }),
            ("instant", |s| preview_check(s, 0.)),
            ("midway", |s| preview_check(s, 0.85)),
            ("slow", |s| preview_check(s, 4.)),
            ("connect", |s| s.activate("Connect to my computer")),
            ("home", |s| sample(s, &[])),
            ("home-two", |s| {
                sample(s, &[("gaming-rig", "windows", true)]);
            }),
            ("home-three", |s| {
                let list = [("gaming-rig", "windows", true), ("macbook", "macOS", false)];
                sample(s, &list);
            }),
            ("home-list", |s| {
                let list = [
                    ("gaming-rig", "windows", true),
                    ("macbook", "macOS", true),
                    ("studio", "macOS", false),
                    ("server", "windows", false),
                ];
                sample(s, &list);
            }),
            ("settings", |s| {
                sample(s, &[("gaming-rig", "windows", true)]);
                s.settings.sample(false);
            }),
            ("labs", |s| {
                sample(s, &[("gaming-rig", "windows", true)]);
                s.settings.sample(true);
            }),
            ("controls-picture", |s| unfolded(s, viewer::Part::Picture)),
            ("controls-mouse", |s| unfolded(s, viewer::Part::Mouse)),
            ("controls-output", |s| unfolded(s, viewer::Part::Output)),
            ("controls-pads", |s| unfolded(s, viewer::Part::Pads)),
            ("controls-keys", |s| unfolded(s, viewer::Part::Keys)),
            ("controls-logs", |s| unfolded(s, viewer::Part::Logs)),
            ("connecting", |s| desktop(s, "never:", false)),
            ("connected", |s| desktop(s, "", false)),
            ("controls", |s| desktop(s, "", true)),
            ("reconnecting", |s| desktop(s, "dropped:timed out", false)),
            ("taken-over", |s| desktop(s, "ended:replaced by Pixel 9", false)),
        ],
        ..AppSpec::new(
            "nanoctl",
            (710., 528.),
            || {
                let mut s = State::default();
                if !rune::is_headless() {
                    s.flow.preview = flow::Preview::Live;
                }
                s
            },
            view,
        )
    };
    let app = App::new(spec);
    // Show the newest picture at every refresh. The default lines up to two more behind it.
    #[cfg(windows)]
    let app = {
        // Rune's own pacing for this mode waits for a display clock. Where that clock doesn't
        // tick, the window freezes on its first picture.
        // SAFETY: nothing else runs yet that could read the environment.
        unsafe { std::env::set_var("RUNE_WIN32_COMPOSITOR_CLOCK", "0") };
        app.present_mode(rune::gpu::PresentMode::Mailbox)
    };
    app.pointer_dispatch(PointerDispatch::Immediate)
        .on_window_event(viewer::on_window_event)
        .run();
}
