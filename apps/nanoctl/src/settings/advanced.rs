//! Settings most people never need. Nothing is saved until Apply.
use super::{Page, State, Tx, group, muted, white, words};
use crate::{
    helper::{self, Job},
    setup_protocol::Advanced,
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

    pub(super) fn notice(&self, update: &Update) -> &'static str {
        if self.busy() {
            "Applying…"
        } else if update.busy() {
            "Wait for the update to finish."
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
                "Could not confirm changes. Reopen Advanced to check the saved settings."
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
    let updates = vec![choice(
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
    )];
    page.child(group(wide, "Updates", updates))
}
