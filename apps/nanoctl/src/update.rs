//! Keeps the app current: looks for a release, installs it on request, and reopens once the
//! program on disk has changed. A background update of the host replaces the app as well.
use crate::{
    State,
    helper::{self, Job},
};
use rune::Tx;
use std::{
    path::PathBuf,
    time::{Duration, SystemTime},
};

const AGAIN: f32 = 6. * 3600.;
/// A failed check is usually a computer that has just woken up without a network.
const RETRY: f32 = 15. * 60.;
/// Downloading, replacing and starting the host. Past this it will not finish any more.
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
    since: Option<f32>,
    pub failed: bool,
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
            self.failed = false;
            self.asking = Some(Job::run(|| {
                serde_json::from_str(&helper::ask(&["update", "--check"], &[])?).ok()
            }));
        }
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
    u.failed = false;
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
    if let Some(started) = u.starting.as_ref().and_then(Job::poll) {
        u.starting = None;
        if !started {
            (u.since, u.failed) = (None, true);
            changed = true;
        }
    }
    if u.overdue(now) {
        (u.since, u.failed) = (None, true);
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
        u.since = None;
        assert!(!u.overdue(1e6));
    }
}
