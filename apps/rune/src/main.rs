#![cfg_attr(all(windows, feature = "prealpha"), windows_subsystem = "windows")]

#[cfg(target_os = "macos")]
mod stream;
#[cfg(target_os = "macos")]
use stream::rt;
mod art;
#[cfg(target_os = "macos")]
#[allow(dead_code, non_snake_case)]
#[path = "../../desktop/src/audio.rs"]
mod audio;
#[cfg(target_os = "macos")]
#[allow(dead_code, non_snake_case)]
#[path = "../../desktop/src/audio_startup.rs"]
mod audio_startup;
#[cfg(target_os = "macos")]
#[allow(dead_code, non_snake_case)]
#[path = "../../desktop/src/control_writer.rs"]
mod control_writer;
#[cfg(target_os = "macos")]
#[allow(dead_code, non_snake_case)]
#[path = "../../desktop/src/controller_hub.rs"]
mod controller_hub;
#[cfg(target_os = "macos")]
#[allow(dead_code, non_snake_case)]
#[path = "../../desktop/src/decoder.rs"]
mod decoder;
#[cfg(target_os = "macos")]
#[allow(dead_code, non_snake_case)]
#[path = "../../desktop/src/dualsense.rs"]
mod dualsense;
#[cfg(target_os = "macos")]
#[allow(dead_code, non_snake_case)]
#[path = "../../desktop/src/gamepad.rs"]
mod gamepad;
#[cfg(target_os = "macos")]
#[allow(dead_code, non_snake_case)]
#[path = "../../desktop/src/pointer_lock.rs"]
mod pointer_lock;
#[cfg(target_os = "macos")]
#[allow(dead_code, non_snake_case)]
#[path = "../../desktop/src/protocol.rs"]
mod protocol;
#[cfg(target_os = "macos")]
#[allow(dead_code, non_snake_case)]
#[path = "../../desktop/src/relative_mouse_relay.rs"]
mod relative_mouse_relay;
#[cfg(target_os = "macos")]
#[allow(dead_code, non_snake_case)]
#[path = "../../desktop/src/session.rs"]
mod session;

use rune::{AppSpec, Color, Cx, El, TextStyle, Tx, col, el, row, text};

mod finish;
mod flow;
mod panel;
#[cfg(feature = "prealpha")]
mod prealpha;
#[path = "../../../crates/nanoctl-agent/src/setup_protocol.rs"]
mod protocol;
mod setup;
use flow::{Flow, Page};

#[derive(Default)]
struct State {
    #[cfg(target_os = "macos")]
    stream: Option<stream::Stream>,
    #[cfg(target_os = "macos")]
    wake: Option<rune::Waker>,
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
    #[cfg(target_os = "macos")]
    if let Some(stream) = &mut s.stream {
        return stream.poll();
    }
    #[cfg(feature = "prealpha")]
    if !s.launched {
        s.launched = true;
        if !rune::is_headless()
            && matches!(s.flow.preview, flow::Preview::Live)
            && s.flow.page == Page::Welcome
        {
            prealpha::resume(s);
        }
    }
    let mut moving = s.flow.tick(now as f32);
    if let Some(check) = &s.check {
        if check.poll(&mut s.flow) {
            s.check = None;
        }
        moving = true;
    }
    if moving {
        tx.instant();
        tx.wake_after(std::time::Duration::ZERO);
    }
    moving
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let (w, h) = cx.window_size();
    let root = el().key("window").size(w, h).fill(Color::BLACK);
    #[cfg(target_os = "macos")]
    if let Some(stream) = &s.stream {
        return root
            .child(
                el().size(w, h)
                    .absolute(0., 0.)
                    .native_surface(&stream.surface, rune::SurfaceFit::Fit),
            )
            .child(
                text(stream.status.as_str())
                    .color(Color::WHITE)
                    .absolute(24., 24.),
            )
            .child(panel::button("Disconnect", false, false).absolute((w - 168.) / 2., h - 62.));
    }
    let still = cx.system_reduced_motion().then(|| s.flow.still());
    let f = still.as_ref().unwrap_or(&s.flow);
    let body = if f.page == Page::Sunrise {
        finish::render(root, w, h, f, &s.morph)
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

fn preview_check(s: &mut State, delay: f32) {
    s.flow.preview = flow::Preview::AlreadyEnabled(delay);
    s.activate("Set up this computer");
}

fn main() {
    #[cfg(all(feature = "prealpha", windows))]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--remove-host")) {
        let removed = prealpha::manage(Page::Removing, None, false).is_ok();
        std::process::exit(i32::from(!removed));
    }
    rune::run(AppSpec {
        #[cfg(target_os = "macos")]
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
    });
}
