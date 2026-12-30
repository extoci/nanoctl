//! Keeps the app current: looks for a release, installs it on request, and reopens once the
//! program on disk has changed. A background update of the host replaces the app as well.
use crate::{
    State,
    helper::{self, Job},
    update_progress::{self, Step},
};
use rune::Tx;
use std::{
    path::PathBuf,
    time::{Duration, SystemTime},
};

const AGAIN: f32 = 6. * 3600.;
/// A failed check is usually a computer that has just woken up without a network.
const RETRY: f32 = 15. * 60.;
/// The longest step waits 90 seconds for the host. Without news for this long, it has died.
const PATIENCE: f32 = 5. * 60.;

#[derive(Default)]
pub struct Update {
    program: Option<(PathBuf, SystemTime)>,
    looked_at: f32,
    next_check: f32,
    asking: Option<Job<Option<Option<String>>>>,
    starting: Option<Job<bool>>,
    /// The release that can be installed.
    pub ready: Option<String>,
    /// When it last got further.
    since: Option<f32>,
    step: Option<Step>,
    /// Why the last attempt failed.
    pub failed: Option<String>,
}

impl Update {
    pub fn busy(&self) -> bool {
        self.since.is_some()
    }
    pub fn checking(&self) -> bool {
        self.asking.is_some()
    }
    pub fn track_changed(&mut self) {
        // A check already in flight belongs to the old track.
        self.asking = None;
        self.ready = None;
        self.check();
    }
    pub fn check(&mut self) {
        if self.asking.is_none() && !self.busy() {
            self.failed = None;
            self.asking = Some(Job::run(|| {
                serde_json::from_str(&helper::ask(&["update", "--check"], &[])?).ok()
            }));
        }
    }
    pub fn sample(&mut self, step: Step) {
        self.ready = Some("3.1.0-alpha.3".into());
        self.since = Some(0.);
        self.follow(Some(step), 0.);
    }
    /// What the button says while it runs.
    pub fn label(&self) -> String {
        match &self.step {
            Some(Step::Downloading { percent }) => format!("Downloading {percent}%"),
            Some(Step::Checking) => "Checking…".into(),
            Some(Step::Installing) => "Installing…".into(),
            Some(Step::Starting | Step::Done) => "Restarting…".into(),
            _ => "Updating…".into(),
        }
    }
    pub fn about(&self, connected: bool) -> &'static str {
        match &self.step {
            Some(Step::Downloading { .. }) => "Downloading the new version.",
            Some(Step::Checking) => "Making sure the download is complete.",
            Some(Step::Installing) => "Replacing nanoctl. Sharing stops for a moment.",
            Some(Step::Starting) => "Starting the new version. This can take a minute.",
            Some(Step::Done) if connected => "Installed. nanoctl reopens when you disconnect.",
            Some(Step::Done) => "Installed. Reopening nanoctl.",
            _ => "Looking for the newest version.",
        }
    }
    fn stop(&mut self, error: Option<String>) {
        (self.since, self.step, self.starting) = (None, None, None);
        self.failed = error;
    }
    /// Take in what the installer wrote. Returns whether anything changed.
    fn follow(&mut self, step: Option<Step>, now: f32) -> bool {
        if !self.busy() || step.is_none() || step == self.step {
            return false;
        }
        if let Some(Step::Failed { error }) = step {
            self.stop(Some(error));
        } else {
            (self.step, self.since) = (step, Some(now));
        }
        true
    }
    fn overdue(&self, now: f32) -> bool {
        self.since.is_some_and(|at| now - at > PATIENCE)
    }
}

fn changed_at(path: &PathBuf) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// Whether another version is on disk now. A file that is missing is still being replaced.
fn replaced(started: SystemTime, now: Option<SystemTime>) -> bool {
    now.is_some_and(|now| now != started)
}

pub fn install(s: &mut State, tx: &mut Tx) {
    let u = &mut s.update;
    if u.busy() || u.ready.is_none() {
        return;
    }
    u.failed = None;
    // What an earlier update left behind says nothing about this one.
    update_progress::clear();
    u.step = None;
    u.since = Some(tx.clock() as f32);
    u.starting = Some(Job::run(|| helper::ask(&["update"], &[]).is_some()));
    tx.wake_after(Duration::ZERO);
}

pub fn poll(s: &mut State, now: f32, tx: &mut Tx) -> bool {
    if rune::is_headless() || !matches!(s.flow.preview, crate::flow::Preview::Live) {
        return false;
    }
    let u = &mut s.update;
    let mut changed = false;
    if u.program.is_none() {
        u.program = std::env::current_exe()
            .ok()
            .and_then(|path| changed_at(&path).map(|at| (path, at)));
        u.next_check = now + 3.;
        #[cfg(target_os = "macos")]
        std::thread::spawn(|| helper::ask(&["refresh"], &[]));
    }
    if now >= u.next_check {
        u.next_check = now + RETRY;
        u.check();
    }
    if let Some(reply) = u.asking.as_ref().and_then(Job::poll) {
        u.asking = None;
        changed = true;
        if let Some(found) = reply {
            u.ready = found;
            u.next_check = now + AGAIN;
        }
    }
    if u.busy() {
        changed |= u.follow(update_progress::read(), now);
    }
    if let Some(started) = u.starting.as_ref().and_then(Job::poll) {
        u.starting = None;
        if !started {
            u.stop(Some("The update could not start.".into()));
            changed = true;
        }
    }
    if u.overdue(now) {
        u.stop(Some("The update stopped responding.".into()));
        changed = true;
    }
    // Finished without another program on disk: there was nothing newer after all.
    if matches!(u.step, Some(Step::Done))
        && u.since.is_some_and(|at| now - at > 10.)
        && let Some((path, started)) = &u.program
        && changed_at(path) == Some(*started)
    {
        u.stop(None);
        u.ready = None;
        u.check();
        changed = true;
    }
    if now - u.looked_at > 2. {
        u.looked_at = now;
        // Never take a connection away. The new version waits until it has ended.
        if s.viewer.is_none()
            && let Some((path, started)) = &u.program
            && replaced(*started, changed_at(path))
            && std::process::Command::new(path).spawn().is_ok()
        {
            std::process::exit(0);
        }
    }
    tx.wake_after(Duration::from_secs(if u.busy() || u.checking() {
        1
    } else {
        5
    }));
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_another_program_on_disk_reopens_the_app() {
        let old = SystemTime::UNIX_EPOCH;
        let new = old + Duration::from_secs(60);
        assert!(!replaced(old, Some(old)));
        assert!(!replaced(old, None));
        // Rolling back puts an older file in place, which counts as well.
        assert!(replaced(old, Some(new)) && replaced(new, Some(old)));
    }

    #[test]
    fn an_update_that_never_finishes_can_be_tried_again() {
        let mut u = Update {
            since: Some(10.),
            ..Update::default()
        };
        assert!(u.busy() && !u.overdue(100.));
        assert!(u.overdue(10. + PATIENCE + 1.));
        // A slow download is not stuck while it moves.
        assert!(u.follow(Some(Step::Downloading { percent: 40 }), 200.));
        assert!(!u.overdue(200. + PATIENCE));
        assert_eq!(u.label(), "Downloading 40%");
        assert!(!u.follow(Some(Step::Downloading { percent: 40 }), 300.));
        u.since = None;
        assert!(!u.overdue(1e6));
    }

    #[test]
    fn a_failed_update_says_why_and_can_be_tried_again() {
        let mut u = Update {
            since: Some(10.),
            ..Update::default()
        };
        let error = "The disk is full.".to_owned();
        let failed = Some(Step::Failed {
            error: error.clone(),
        });
        assert!(u.follow(failed.clone(), 20.));
        assert!(!u.busy() && u.failed == Some(error));
        // The old message stays on disk and must not come back.
        assert!(!u.follow(failed, 21.));
    }
}
