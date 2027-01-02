#![cfg_attr(windows, windows_subsystem = "windows")]
// On Linux only the interface runs, for working on it. Everything behind it is unused there.
#![cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]

mod art;
// Only the Mac can draw a picture at a chosen moment.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod at_once;
#[cfg(any(target_os = "macos", windows))]
mod controller_hub;
#[cfg(any(target_os = "macos", windows, test))]
mod direct;
#[cfg(any(target_os = "macos", windows, test))]
#[path = "../../../crates/nanoctl-agent/src/direct_wire.rs"]
mod direct_wire;
#[cfg(any(target_os = "macos", windows))]
mod dualsense;
mod finish;
mod flow;
mod haptics;
mod helper;
mod home;
// Shared with the host, which uses the rest of it.
#[allow(dead_code)]
#[path = "../../../crates/nanoctl-agent/src/log_file.rs"]
mod log_file;
#[cfg(any(windows, test))]
mod low_delay;
#[cfg(target_os = "macos")]
mod move_macos;
mod panel;
mod protocol;
mod recorder;
mod refresh;
mod settings;
mod setup;
#[path = "../../../crates/nanoctl-agent/src/setup_protocol.rs"]
mod setup_protocol;
mod store;
mod stream;
// Shared with the host, which uses the rest of it.
#[allow(dead_code)]
#[path = "../../../crates/nanoctl-agent/src/timeline.rs"]
mod timeline;
mod update;
// Shared with the host, which uses the rest of it.
#[allow(dead_code)]
#[path = "../../../crates/nanoctl-agent/src/update_progress.rs"]
mod update_progress;
#[cfg(any(windows, target_os = "macos"))]
#[path = "../../../crates/nanoctl-agent/src/usage.rs"]
mod usage;
mod viewer;

// Connecting, decoding, sound and input. Linux builds the interface only, for headless checks.
macro_rules! native {
    ($($(#[$on:meta])* $name:ident;)*) => {$(
        $(#[$on])*
        #[cfg(any(target_os = "macos", windows))]
                mod $name;
    )*};
}
native! {
    audio;
    audio_startup;
    control_writer;
    #[cfg_attr(target_os = "macos", path = "decoder_macos.rs")]
    #[cfg_attr(windows, path = "decoder_windows.rs")]
    decoder;
    #[cfg(windows)]
    game_mouse;
    gamepad;
    haptics_player;
    #[allow(non_snake_case)]
    pointer_lock;
    relative_mouse_relay;
    session;
    #[cfg(windows)]
    xinput_pads;
}
#[cfg(any(target_os = "macos", windows))]
use stream::rt;

use rune::{App, AppSpec, Color, Cx, El, PointerDispatch, TextStyle, Tx, col, el, row, text};

use flow::{Flow, Page};

#[derive(Default)]
struct State {
    wake: Option<rune::Waker>,
    viewer: Option<viewer::Viewer>,
    viewport: std::cell::Cell<Option<(u32, u32)>>,
    home: home::Home,
    settings: settings::Settings,
    update: update::Update,
    launched: bool,
    check: Option<setup::Check>,
    morph: art::Morph,
    flow: Flow,
}

static WINDOW: std::sync::OnceLock<rune::AppHandle<State>> = std::sync::OnceLock::new();

/// Draws the window, without waiting for the next refresh when `at_once`. `shown` hears when that
/// was on the screen, or `None` if it never was.
#[cfg(target_os = "macos")]
fn draw(at_once: bool, shown: Option<impl FnOnce(Option<std::time::Instant>) + Send + 'static>) {
    let Some(window) = WINDOW.get() else {
        return;
    };
    window.update_if(move |_, tx| {
        if at_once {
            tx.request_urgent_frame();
        }
        if let Some(shown) = shown {
            tx.after_presented(move |_: &mut State, outcome, _| {
                shown(match outcome {
                    rune::PresentedOutcome::Presented(at) => at,
                    rune::PresentedOutcome::Discarded => None,
                });
            });
        }
        true
    });
}

fn ease(t: f32) -> f32 {
    let t = t.clamp(0., 1.);
    if t < 0.5 {
        8. * t.powi(4)
    } else {
        1. - 8. * (1. - t).powi(4)
    }
}

#[cfg(windows)]
fn set_window_icon() {
    use windows_sys::Win32::{System::LibraryLoader::GetModuleHandleW, UI::WindowsAndMessaging::*};
    unsafe {
        // This runs on Rune's UI thread after it creates the top-level window.
        let hwnd = windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow();
        if hwnd.is_null() {
            return;
        }
        let module = GetModuleHandleW(std::ptr::null());
        for (kind, metric) in [(ICON_SMALL, SM_CXSMICON), (ICON_BIG, SM_CXICON)] {
            let size = GetSystemMetrics(metric);
            let icon = LoadImageW(module, 1usize as _, IMAGE_ICON, size, size, LR_SHARED);
            if !icon.is_null() {
                SendMessageW(hwnd, WM_SETICON, kind as usize, icon as isize);
            }
        }
    }
}

fn poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    let now = now as f32;
    if !s.launched {
        s.launched = true;
        #[cfg(windows)]
        if !rune::is_headless() {
            set_window_icon();
        }
        if !rune::is_headless()
            && matches!(s.flow.preview, flow::Preview::Live)
            && s.flow.page == Page::Welcome
            && s.home.restore(&mut s.flow, now)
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
            if !s.home.shared {
                s.home.shared_now(s.flow.startup_off);
            }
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
    changed |= update::poll(s, now, tx);
    changed |= viewer::poll(s, now, tx);
    if moving {
        tx.instant();
        tx.wake_after(std::time::Duration::ZERO);
    }
    moving || changed
}

/// Keys that no text field wanted. While connected, they belong to the other computer.
fn key(s: &mut State, key: &rune::KeyEvent, tx: &mut Tx) -> bool {
    let settings = key.is_command(',') && s.flow.page == Page::Home && s.viewer.is_none();
    if settings {
        settings::open(s, tx);
    }
    settings
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let (w, h) = cx.window_size();
    s.viewport.set(stream::viewport(w, h, cx.env().scale));
    let root = el().key("window").size(w, h).fill(Color::BLACK);
    let still = cx.system_reduced_motion().then(|| s.flow.still());
    let f = still.as_ref().unwrap_or(&s.flow);
    if f.page == Page::Home {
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
    }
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

fn open(s: &mut State, address: &str, controls: bool) {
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
    open(s, "", true);
    if let Some(viewer) = &mut s.viewer {
        viewer.unfold(part);
    }
}

fn main() {
    #[cfg(target_os = "macos")]
    if !move_macos::settled() {
        return;
    }
    let spec = AppSpec {
        setup: Some(|s: &mut State, wake| s.wake = Some(wake)),
        min_size: Some((400., 460.)),
        poll: Some(poll),
        on_key: Some(key),
        fonts: &[
            include_bytes!("../assets/fonts/Geist-Regular.ttf"),
            include_bytes!("../assets/fonts/Geist-Medium.ttf"),
            include_bytes!("../assets/fonts/GeistMono-Regular.ttf"),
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
            ("updating", |s| {
                sample(s, &[("gaming-rig", "windows", true)]);
                s.settings.sample(false);
                s.update
                    .sample(update_progress::Step::Downloading { percent: 65 });
            }),
            ("update-failed", |s| {
                sample(s, &[("gaming-rig", "windows", true)]);
                s.settings.sample(false);
                s.update.sample(update_progress::Step::Failed {
                    error: "the nanoctl agent did not become ready within 90s.".into(),
                });
            }),
            ("sharing-off", |s| {
                sample(s, &[("gaming-rig", "windows", true)]);
                s.settings.sample(false);
                (s.home.shared, s.home.set_up) = (false, true);
            }),
            ("advanced", |s| {
                sample(s, &[("gaming-rig", "windows", true)]);
                s.settings.sample_advanced();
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
            ("connecting", |s| open(s, "never:", false)),
            ("connected", |s| open(s, "", false)),
            ("controls", |s| open(s, "", true)),
            ("reconnecting", |s| open(s, "dropped:timed out", false)),
            ("taken-over", |s| {
                open(s, "ended:replaced by Pixel 9", false)
            }),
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
    let _ = WINDOW.set(app.handle());
    #[cfg(target_os = "macos")]
    let app = app.chrome(rune::Chrome {
        full_size_content: false,
        ..rune::Chrome::DEFAULT
    });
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
