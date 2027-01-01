//! Changes to host options take effect together, with at most one restart.
use super::{Page, State, Tx, group, muted, toggle, white, words};
use crate::{
    helper::{self, Job},
    setup_protocol::{Advanced, EncoderPreference, LatencyMode},
    update::Update,
};
use rune::{Color, Cursor, El, col, el, row};
use std::time::Duration;

#[derive(Default)]
pub(super) struct Editor {
    saved: Option<Advanced>,
    draft: Option<Advanced>,
    job: Option<Job<Option<Advanced>>>,
    message: Option<&'static str>,
}

impl super::Settings {
    pub fn sample_advanced(&mut self) {
        self.sample(false);
        self.page = Page::Advanced;
        let prefs = Advanced {
            alpha: true,
            explicit_track: true,
            auto_update: true,
            host: crate::setup_protocol::HostOptions {
                remote_input: true,
                clipboard: true,
                system_audio: true,
                direct_connection: false,
                encoder: EncoderPreference::Auto,
                latency_mode: LatencyMode::Responsiveness,
                max_fps: 0,
                max_bitrate_kbps: 100_000,
                resolution: (3840, 2160),
            },
        };
        self.advanced.saved = Some(prefs);
        self.advanced.draft = Some(prefs);
    }
}

impl Editor {
    pub(super) fn busy(&self) -> bool {
        self.job.is_some()
    }
    pub(super) fn changed(&self) -> bool {
        self.saved != self.draft
    }

    pub(super) fn notice(&self, s: &State) -> &'static str {
        if self.busy() {
            "Applying…"
        } else if s.update.busy() {
            "Wait for the update to finish."
        } else if s.home.shared && self.saved.map(|v| v.host) != self.draft.map(|v| v.host) {
            "Applying restarts sharing and disconnects viewers."
        } else {
            "Changes take effect when you apply."
        }
    }

    pub(super) fn poll(&mut self, update: &mut Update) -> bool {
        let Some(reply) = self.job.as_ref().and_then(Job::poll) else {
            return false;
        };
        self.job = None;
        if self.changed() {
            if self.saved.map(|v| v.alpha) != self.draft.map(|v| v.alpha) {
                update.track_changed();
            }
            self.message = Some(if reply.is_some() {
                "Saved."
            } else {
                "Could not confirm changes. Reopen Advanced to check the saved settings and sharing."
            });
        } else if reply.is_none() {
            self.message = Some("Could not read settings. Check config.toml and reopen Advanced.");
        }
        self.saved = reply;
        self.draft = reply;
        true
    }
}

pub(super) fn open(s: &mut State, tx: &mut Tx) {
    let now = tx.clock() as f32;
    s.flow.time = now;
    let t = &mut s.settings;
    (t.page, t.turned) = (Page::Advanced, now);
    if !t.advanced.busy() {
        t.advanced = Editor::default();
        t.advanced.job = Some(Job::run(|| {
            serde_json::from_str(&helper::ask(&["advanced"], &[])?).ok()
        }));
    }
    tx.wake_after(Duration::ZERO);
}

pub(super) fn apply(s: &mut State, tx: &mut Tx) {
    let editor = &mut s.settings.advanced;
    if editor.busy() || !editor.changed() || s.update.busy() || s.home.changing() {
        return;
    }
    let (Some(old), Some(new)) = (editor.saved, editor.draft) else {
        return;
    };
    editor.job = Some(Job::run(move || {
        let input = serde_json::to_vec(&(old, new)).ok()?;
        serde_json::from_str(&helper::ask(&["advanced", "--apply"], &input)?).ok()
    }));
    tx.wake_after(Duration::ZERO);
}

fn edit(s: &mut State, change: impl FnOnce(&mut Advanced)) {
    let editor = &mut s.settings.advanced;
    if !editor.busy()
        && let Some(draft) = &mut editor.draft
    {
        change(draft);
        editor.message = None;
    }
}

fn choice<T: Copy + Eq + 'static>(
    wide: f32,
    title: &'static str,
    detail: &str,
    value: T,
    options: &'static [(&'static str, T)],
    set: fn(&mut Advanced, T),
) -> El {
    let width = wide - 32.;
    let mut field = col()
        .key(title)
        .w(wide)
        .px(16.)
        .py(12.)
        .gap(6.)
        .child(words(title, 15., 500., white()));
    if !detail.is_empty() {
        field = field.child(words(detail, 13., 400., muted()).max_w(width));
    }
    field.child(
        row()
            .w(width)
            .px(3.)
            .py(3.)
            .radius(9.)
            .fill(Color::srgb(0x1f1f1e))
            .children(options.iter().map(|&(label, option)| {
                let on = value == option;
                el().key(label)
                    .size((width - 6.) / options.len() as f32, 30.)
                    .center()
                    .radius(7.)
                    .role("radio")
                    .label(label)
                    .checked(on)
                    .focusable(true)
                    .focus_ring(2., -2., Color::srgb(0x8fcaff))
                    .cursor(Cursor::Pointer)
                    .fill(Color::srgba(if on { 0x3a3937ff } else { 0 }))
                    .hover_fill(Color::srgb(if on { 0x3a3937 } else { 0x292928 }))
                    .child(words(label, 13., 500., if on { white() } else { muted() }))
                    .on_press(move |s: &mut State| edit(s, |v| set(v, option)))
            })),
    )
}

pub(super) fn body(wide: f32, s: &State) -> El {
    use EncoderPreference::*;
    use LatencyMode::*;
    let editor = &s.settings.advanced;
    let mut page = col().w(wide).gap(22.);
    if let Some(message) = editor.message {
        page = page.child(words(message, 14., 400., white()).max_w(wide));
    }
    let Some(v) = editor.draft else {
        return if editor.busy() {
            page.child(words("Loading…", 14., 400., muted()))
        } else {
            page
        };
    };
    let h = v.host;
    let updates = vec![
        choice(
            wide,
            "Update track",
            if !v.explicit_track {
                "Following the installed version. Select a track to keep it across releases."
            } else if v.alpha {
                "Get alpha builds and newer stable releases."
            } else {
                "Get stable releases only. Your current version stays installed until a newer release is available."
            },
            v.alpha,
            &[("Stable", false), ("Alpha", true)],
            |v, x| {
                v.alpha = x;
                v.explicit_track = true;
            },
        ),
        #[cfg(windows)]
        toggle(
            "auto-update",
            wide,
            "Install updates at sign-in",
            "Check for updates when sharing starts.",
            v.auto_update,
            |s, _| edit(s, |v| v.auto_update = !v.auto_update),
        ),
    ];
    page = page.child(group(wide, "Updates", updates));
    let mut access = vec![toggle(
        "remote-input",
        wide,
        "Allow remote control",
        "Turn off for view-only sessions. This also blocks clipboard sharing.",
        h.remote_input,
        |s, _| edit(s, |v| v.host.remote_input = !v.host.remote_input),
    )];
    if h.remote_input {
        access.push(toggle(
            "clipboard",
            wide,
            "Share clipboard text",
            "Allow viewers to copy and paste text.",
            h.clipboard,
            |s, _| edit(s, |v| v.host.clipboard = !v.host.clipboard),
        ));
    }
    access.push(toggle(
        "system-audio",
        wide,
        "Share system audio",
        "Let viewers hear sound from this computer.",
        h.system_audio,
        |s, _| edit(s, |v| v.host.system_audio = !v.host.system_audio),
    ));
    access.push(toggle("direct", wide, "Allow direct connections",
        "Let other devices try a faster encrypted path when Tailscale uses a relay. This contacts a public STUN server. Tailscale access rules do not filter this path.", h.direct_connection,
        |s, _| edit(s, |v| v.host.direct_connection = !v.host.direct_connection)));
    page = page.child(group(wide, "When others connect to this computer", access));
    let fps = if h.max_fps == 0 {
        "Use this display’s refresh rate.".into()
    } else {
        format!("{} fps", h.max_fps)
    };
    page.child(group(
        wide,
        "Video from this computer",
        vec![
            choice(
                wide,
                "Encoder",
                match h.encoder {
                    Auto => "Prefer hardware. Use software if needed.",
                    Hardware => "Connections can fail without a compatible hardware encoder.",
                    Software => "Use the CPU. High resolutions can slow this computer.",
                },
                h.encoder,
                &[
                    ("Prefer GPU", Auto),
                    ("GPU only", Hardware),
                    ("CPU only", Software),
                ],
                |v, x| v.host.encoder = x,
            ),
            choice(
                wide,
                "Encoding priority",
                "Higher quality can increase delay.",
                h.latency_mode,
                &[
                    ("Low delay", Responsiveness),
                    ("Balanced", Balanced),
                    ("Quality", Quality),
                ],
                |v, x| v.host.latency_mode = x,
            ),
            choice(
                wide,
                "Maximum frame rate",
                &fps,
                h.max_fps,
                &[
                    ("Display", 0),
                    ("30", 30),
                    ("60", 60),
                    ("120", 120),
                    ("144", 144),
                    ("240", 240),
                ],
                |v, x| v.host.max_fps = x,
            ),
            choice(
                wide,
                "Maximum bitrate",
                &format!("{} Mbps", f64::from(h.max_bitrate_kbps) / 1000.),
                h.max_bitrate_kbps,
                &[
                    ("5", 5000),
                    ("10", 10000),
                    ("20", 20000),
                    ("50", 50000),
                    ("100", 100000),
                ],
                |v, x| v.host.max_bitrate_kbps = x,
            ),
            choice(
                wide,
                "Maximum resolution",
                &format!("{} × {}", h.resolution.0, h.resolution.1),
                h.resolution,
                &[
                    ("720p", (1280, 720)),
                    ("1080p", (1920, 1080)),
                    ("1440p", (2560, 1440)),
                    ("4K", (3840, 2160)),
                    ("8K", (7680, 4320)),
                ],
                |v, x| v.host.resolution = x,
            ),
        ],
    ))
}
